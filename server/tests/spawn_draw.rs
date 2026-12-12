// (U3, 2026-12-11) The host's draw at launch end to end on this PC (plain HTTP, a scratch data folder): the spawn value
// (TeamSpawn) and the random map (LobbyRandomMap) are the host's to set; the draw is refused to a member who isn't the
// host (a player and a watcher alike) with nothing changed, refused while the launch would be, refused for a setup that
// changed since, and refused when the spawn value doesn't allow it. The host's draw keeps the members Ready, is told as
// "drawn", and the launch then goes with the drawn setup.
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
fn only_the_host_draws_the_starts() {
    let s = start("spawn-draw");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(4, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        (v["token"].as_str().unwrap().to_string(), v["user"]["id"].as_i64().unwrap())
    };
    let ((alice, alice_id), (bob, bob_id), (carol, carol_id), (dave, _)) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"), signup(3, "Dave"));
    let lob = |id: u64, what: &str| api(&format!("/api/v1/lobbies/{}/{}", id, what));
    let events = |id: u64, token: &str| call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(token), None);

    // Alice hosts: herself in start 1 (team 1), an AI in 2 (team 2), 3 to 5 open; Bob and Carol take 3 and 4, Dave watches
    let given = json!({ "options": {}, "mods": [], "slots": [{ "kind": "human", "team": 1 }, { "kind": "ai", "ai": "reforged", "team": 2 }, { "kind": "open" }, { "kind": "open" }, { "kind": "open" }] });
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Draw", "map": "SCMP_009", "max_players": 5, "version": "v", "mode": 2, "setup": given})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    for t in [&bob, &carol, &dave] {
        assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(t), Some(json!({"id": id, "client": 2, "version": "v"}))).0, 200);
    }
    assert_eq!(call("POST", &lob(id, "me"), Some(&dave), Some(json!({"observe": true}))).0, 200);
    let setup_now = || events(id, &alice).1["lobby"]["setup"].clone();

    // the spawn value and the random map are the host's: Bob's and Dave's are refused
    for token in [&bob, &dave] {
        for op in [json!({ "options": { "TeamSpawn": "balanced" } }), json!({ "options": { "LobbyRandomMap": "official" } })] {
            let (st, e) = call("POST", &lob(id, "setup"), Some(token), Some(op.clone()));
            assert!(st == 400 && e["error"].as_str().unwrap_or("").contains("Only the host"), "{}: {} {}", op, st, e);
        }
    }
    assert!(setup_now()["options"].get("TeamSpawn").is_none());

    // Fixed (the default): the host has nothing to draw
    for t in [&bob, &carol, &dave] {
        call("POST", &lob(id, "me"), Some(t), Some(json!({"ready": true})));
    }
    let rev = setup_now()["rev"].as_u64().unwrap();
    let swap = json!({ "rev": rev, "arrange": [[1, 3, 0], [3, 1, 1]] });
    let (st, e) = call("POST", &lob(id, "draw"), Some(&alice), Some(swap));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("aren't drawn"), "{}", e);

    // Balanced (revealed), set by the host: everyone un-Ready, as for any change of the host's
    assert_eq!(call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "TeamSpawn": "balanced_reveal" } }))).0, 200);
    let draw = |rev: u64| json!({ "rev": rev, "arrange": [[1, 1, 1], [2, 2, 2], [3, 4, 1], [4, 3, 2]] });
    let rev = setup_now()["rev"].as_u64().unwrap();
    let (st, e) = call("POST", &lob(id, "draw"), Some(&alice), Some(draw(rev)));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("isn't Ready"), "nothing is drawn while the launch would be refused: {}", e);
    for t in [&bob, &carol, &dave] {
        call("POST", &lob(id, "me"), Some(t), Some(json!({"ready": true})));
    }
    let before = setup_now();
    let rev = before["rev"].as_u64().unwrap();
    // a player's and a watcher's draw: refused, nothing changed, nobody un-Ready
    for token in [&bob, &dave] {
        let (st, e) = call("POST", &lob(id, "draw"), Some(token), Some(draw(rev)));
        assert!(st == 400 && e["error"].as_str().unwrap_or("").contains("Only the host"), "{} {}", st, e);
    }
    assert_eq!(setup_now(), before, "the refused draws changed nothing");
    // the host's, for a setup that changed since: refused
    let (st, e) = call("POST", &lob(id, "draw"), Some(&alice), Some(draw(rev - 1)));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("changed just now"), "{}", e);
    // the host's, against what the value allows (three on one team): refused
    let (st, e) = call("POST", &lob(id, "draw"), Some(&alice), Some(json!({ "rev": rev, "arrange": [[1, 1, 1], [2, 2, 1], [3, 4, 1], [4, 3, 2]] })));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("two teams of equal size"), "{}", e);
    assert_eq!(setup_now(), before);

    // the host's draw: done, told as "drawn", the members still Ready; then the launch goes with it
    let (st, v) = call("POST", &lob(id, "draw"), Some(&alice), Some(draw(rev)));
    assert_eq!(st, 200, "{}", v);
    let l = &v["lobby"];
    let slots = l["setup"]["slots"].as_array().unwrap();
    let at = |k: usize| (slots[k]["user"].as_i64(), slots[k]["team"].as_u64().unwrap());
    assert_eq!((at(0), at(2), at(3)), ((Some(alice_id), 1), (Some(carol_id), 1), (Some(bob_id), 2)));
    assert!(l["members"].as_array().unwrap().iter().all(|m| m["ready"] == json!(true)), "{}", l["members"]);
    let (_, ev) = events(id, &bob);
    assert!(ev["events"].as_array().unwrap().iter().any(|e| e["kind"] == "drawn"));
    let rev2 = l["setup"]["rev"].as_u64().unwrap();
    assert!(rev2 > rev);
    let (st, e) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("changed just now"), "the setup before the draw can't launch: {}", e);
    let (st, v) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev2})));
    assert_eq!(st, 200, "{}", v);
    // (no draw while the game starts)
    let (st, _) = call("POST", &lob(id, "draw"), Some(&alice), Some(draw(rev2)));
    assert_eq!(st, 400);
    call("POST", &lob(id, "cancel"), Some(&bob), Some(json!({"why": "test"})));

    // the map drawn at launch: the host's option; a player's draw of a map refused; the host's: map and starts in one change
    assert_eq!(call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "LobbyRandomMap": "official", "TeamSpawn": "random" } }))).0, 200);
    for t in [&bob, &carol, &dave] {
        call("POST", &lob(id, "me"), Some(t), Some(json!({"ready": true})));
    }
    let st0 = setup_now();
    let rev = st0["rev"].as_u64().unwrap();
    let teams: Vec<u64> = (0..4).map(|k| st0["slots"][k]["team"].as_u64().unwrap()).collect();
    let map_draw = json!({ "rev": rev, "map": "SCMP_013", "spots": 4, "place": [[4, 1, teams[0]], [3, 2, teams[1]], [2, 3, teams[2]], [1, 4, teams[3]]] });
    let (st, e) = call("POST", &lob(id, "draw"), Some(&bob), Some(map_draw.clone()));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("Only the host"), "{}", e);
    assert_eq!(setup_now(), st0);
    let (st, v) = call("POST", &lob(id, "draw"), Some(&alice), Some(map_draw));
    assert_eq!(st, 200, "{}", v);
    let s2 = &v["lobby"]["setup"];
    assert_eq!((s2["map"].as_str(), s2["slots"].as_array().unwrap().len()), (Some("SCMP_013"), 4));
    assert_eq!((s2["slots"][3]["user"].as_i64(), s2["slots"][0]["user"].as_i64()), (Some(alice_id), Some(bob_id)));
    let _ = std::fs::remove_dir_all(&s.data);
}
