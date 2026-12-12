// (U1, 2026-12-11) The launcher lobby's host tools end to end on this PC (plain HTTP, a scratch data folder): every one of
// them refused to a member who isn't the host (a player and a watcher alike), with nothing changed; the host's own
// work: two starts swapped, the armies placed anew in one change, every open start closed and opened again, a team set,
// a member sent away with a reason that only they are told; the members' mean and uncertainty for the balance; the
// option "Observers: not allowed" holding the launch while anyone watches.
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

struct Server {
    base: String,
    data: PathBuf,
}

fn start(name: &str) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-server-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let (tx, rx) = std::sync::mpsc::channel();
    let d = data.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let cfg = sc64_server::Config { data: d, http: "127.0.0.1:0".parse().unwrap(), relay: "127.0.0.1:0".parse().unwrap(), plain: true, live_delay: None };
            let r = sc64_server::start(cfg).await.unwrap();
            tx.send(r.http).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let http = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    Server { base: format!("http://{}", http), data }
}

fn call(method: &str, url: &str, token: Option<&str>, body: Option<Value>) -> (u16, Value) {
    let mut r = ureq::request(method, url);
    if let Some(t) = token {
        r = r.set("Authorization", &format!("Bearer {}", t));
    }
    let res = match body {
        Some(b) => r.send_json(b),
        None => r.call(),
    };
    match res {
        Ok(resp) => (resp.status(), resp.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("{} {}: {}", method, url, e),
    }
}

#[test]
fn only_the_host_uses_the_host_tools() {
    let s = start("host-tools");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(4, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        (v["token"].as_str().unwrap().to_string(), v["user"]["id"].as_i64().unwrap())
    };
    let ((alice, alice_id), (bob, bob_id), (carol, carol_id), (dave, dave_id)) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"), signup(3, "Dave"));
    let lob = |id: u64, what: &str| api(&format!("/api/v1/lobbies/{}/{}", id, what));
    let events = |id: u64, token: &str| call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(token), None);

    // Alice hosts: herself in start 1, an AI in 2, starts 3 to 5 open; Bob and Carol take 3 and 4, Dave watches
    let given = json!({ "options": {}, "mods": [], "slots": [{ "kind": "human", "team": 1 }, { "kind": "ai", "ai": "reforged", "team": 2 }, { "kind": "open" }, { "kind": "open" }, { "kind": "open" }] });
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Tools", "map": "SCMP_009", "max_players": 5, "version": "v", "mode": 2, "setup": given})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    for t in [&bob, &carol] {
        assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(t), Some(json!({"id": id, "client": 2, "version": "v"}))).0, 200);
    }
    assert_eq!(call("POST", &lob(id, "me"), Some(&bob), Some(json!({"slot": 3}))).0, 400, "start 3 is Bob's already");
    let (_, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&dave), Some(json!({"id": id, "client": 2, "version": "v"})));
    assert_eq!(call("POST", &lob(id, "me"), Some(&dave), Some(json!({"observe": true}))).0, 200, "{}", j);
    let setup_now = || events(id, &alice).1["lobby"]["setup"].clone();
    let st0 = setup_now();
    assert_eq!((st0["slots"][2]["user"].as_i64(), st0["slots"][3]["user"].as_i64(), st0["observers"][0].as_i64()), (Some(bob_id), Some(carol_id), Some(dave_id)));

    // every host tool, from Bob (a player) and from Dave (a watcher): refused, nothing changed, nobody sent away
    let tools = [
        json!({ "swap": [1, 3] }),
        json!({ "swap": [3, 5] }),
        json!({ "arrange": [[1, 3, 1], [3, 1, 2]] }),
        json!({ "arrange": [[3, 5, 1], [5, 3, 0]] }),
        json!({ "starts": "close" }),
        json!({ "starts": "open" }),
        json!({ "slot": 4, "team": 2 }),
        json!({ "slot": 5, "kind": "closed" }),
        json!({ "slot": 2, "kind": "ai", "ai": "rush" }),
        json!({ "options": { "LobbyObservers": "none" } }),
    ];
    for (who, token) in [("Bob", &bob), ("Dave", &dave)] {
        for op in &tools {
            let (st, e) = call("POST", &lob(id, "setup"), Some(token), Some(op.clone()));
            assert!(st == 400 && e["error"].as_str().unwrap_or("").contains("Only the host"), "{} sent {}: {} {}", who, op, st, e);
        }
        for (target, reason) in [(carol_id, "Go away"), (alice_id, ""), (dave_id, "x")] {
            let (st, e) = call("POST", &lob(id, "kick"), Some(token), Some(json!({"user": target, "reason": reason})));
            assert_eq!(st, 400, "{} kicked {}: {}", who, target, e);
        }
    }
    let st1 = setup_now();
    assert_eq!(st1, st0, "the refused tools changed nothing");
    assert_eq!(events(id, &carol).0, 200, "Carol is still in");

    // the host's own: a swap, the armies placed anew, the open starts closed and opened, a team
    let (st, v) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "swap": [3, 5] })));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(v["lobby"]["setup"]["slots"][4]["user"].as_i64(), Some(bob_id));
    let (st, v) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "arrange": [[1, 1, 1], [2, 4, 1], [4, 5, 2], [5, 2, 2]] })));
    assert_eq!(st, 200, "{}", v);
    let slots = v["lobby"]["setup"]["slots"].as_array().unwrap().clone();
    let at = |k: usize| (slots[k]["kind"].as_str().unwrap().to_string(), slots[k]["user"].as_i64(), slots[k]["team"].as_u64().unwrap());
    assert_eq!(at(1), ("player".to_string(), Some(carol_id), 1));
    assert_eq!(at(3), ("player".to_string(), Some(bob_id), 2));
    assert_eq!(at(4), ("ai".to_string(), None, 2));
    assert_eq!(call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "starts": "close" }))).1["lobby"]["setup"]["slots"][2]["kind"].as_str(), Some("closed"));
    assert_eq!(call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "starts": "open" }))).1["lobby"]["setup"]["slots"][2]["kind"].as_str(), Some("open"));
    assert_eq!(call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "slot": 4, "team": 1 }))).0, 200);
    let (st, e) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "arrange": [[1, 2, 1], [2, 2, 1]] })));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("Each start once"), "{}", e);

    // the members' mean and uncertainty, beside the rating
    let (_, ev) = events(id, &alice);
    for m in ev["lobby"]["members"].as_array().unwrap() {
        assert_eq!((m["mu"].as_f64(), m["sigma"].as_f64(), m["rating"].as_i64()), (Some(1500.0), Some(500.0), Some(0)), "{}", m);
    }

    // "Observers: not allowed": the launch waits while Dave watches
    assert_eq!(call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "LobbyObservers": "none" } }))).0, 200);
    for t in [&bob, &carol] {
        call("POST", &lob(id, "me"), Some(t), Some(json!({"ready": true})));
    }
    let rev = events(id, &alice).1["lobby"]["setup"]["rev"].as_u64().unwrap();
    let (st, e) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("Dave is watching, and this game allows no observers"), "{}", e);

    // the host sends Dave away with a reason: Dave alone is told it; the others see that he was removed
    let (st, v) = call("POST", &lob(id, "kick"), Some(&alice), Some(json!({"user": dave_id, "reason": "  No observers in this one, sorry\u{7}  "})));
    assert_eq!(st, 200, "{}", v);
    let (st, e) = events(id, &dave);
    assert_eq!(st, 403);
    assert_eq!(e["error"].as_str(), Some("You aren't in that lobby: the host removed you. Their reason: No observers in this one, sorry"));
    let (_, ev) = events(id, &bob);
    let kicked = ev["events"].as_array().unwrap().iter().find(|e| e["kind"] == "kicked").cloned().unwrap();
    assert_eq!((kicked["user"]["name"].as_str(), kicked.get("text")), (Some("Dave"), None), "the reason is Dave's alone");
    let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
    let (st, v) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev})));
    assert_eq!(st, 200, "nobody watches now: {}", v);
    call("POST", &lob(id, "cancel"), Some(&bob), Some(json!({"why": "test"})));

    // a kick without a reason (a launcher before U1); joining again clears it
    assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(&dave), Some(json!({"id": id, "client": 2, "version": "v"}))).0, 200);
    assert_eq!(events(id, &dave).0, 200, "back in");
    assert_eq!(call("POST", &lob(id, "kick"), Some(&alice), Some(json!({"user": dave_id}))).0, 200);
    assert_eq!(events(id, &dave).1["error"].as_str(), Some("You aren't in that lobby: the host removed you."));
    // one who simply left is told as before
    call("POST", &lob(id, "leave"), Some(&carol), None);
    assert_eq!(events(id, &carol).1["error"].as_str(), Some("You aren't in that lobby."));
    let _ = std::fs::remove_dir_all(&s.data);
}
