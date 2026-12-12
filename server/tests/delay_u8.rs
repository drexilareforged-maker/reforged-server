// (U8, 2026-12-11) The lobby's Disconnection Delay (a game option the launcher sends, DisconnectionDelay: tournament, quick,
// regular), end to end on this PC (plain HTTP, a scratch data folder): the host's alone to set; a player's and a watcher's
// change refused with nothing changed. The server takes it as any host option (the game reads it in the connectivity window).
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
fn only_the_host_sets_the_disconnection_delay() {
    let s = start("delay-u8");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(3, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        v["token"].as_str().unwrap().to_string()
    };
    let (alice, bob, dave) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Dave"));
    let lob = |id: u64, what: &str| api(&format!("/api/v1/lobbies/{}/{}", id, what));
    let events = |id: u64, token: &str| call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(token), None);

    // Alice hosts, with the option set from the start; Bob plays, Dave watches
    let given = json!({ "options": { "DisconnectionDelay": "regular" }, "mods": [], "slots": [{ "kind": "human", "team": 1 }, { "kind": "open" }, { "kind": "open" }] });
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Delay", "map": "SCMP_009", "max_players": 3, "version": "v", "mode": 2, "setup": given})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    for t in [&bob, &dave] {
        assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(t), Some(json!({"id": id, "client": 2, "version": "v"}))).0, 200);
    }
    assert_eq!(call("POST", &lob(id, "me"), Some(&dave), Some(json!({"observe": true}))).0, 200);
    let setup_now = || events(id, &alice).1["lobby"]["setup"].clone();
    assert_eq!(setup_now()["options"]["DisconnectionDelay"], json!("regular"));

    // a player's and a watcher's change: refused, nothing changed
    let before = setup_now();
    for token in [&bob, &dave] {
        for v in [json!("tournament"), json!("quick"), Value::Null] {
            let (st, e) = call("POST", &lob(id, "setup"), Some(token), Some(json!({ "options": { "DisconnectionDelay": v.clone() } })));
            assert!(st == 400 && e["error"].as_str().unwrap_or("").contains("Only the host"), "{}: {} {}", v, st, e);
        }
    }
    assert_eq!(setup_now(), before, "the refused changes changed nothing");

    // the host's: each of the three, then back
    for v in ["tournament", "quick", "regular"] {
        let (st, e) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "DisconnectionDelay": v } })));
        assert_eq!(st, 200, "{}: {}", v, e);
        assert_eq!(setup_now()["options"]["DisconnectionDelay"], json!(v));
    }
    let _ = std::fs::remove_dir_all(&s.data);
}
