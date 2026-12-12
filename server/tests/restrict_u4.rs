// (U4, 2026-12-11) The Unit Manager's list in an online lobby (RestrictedCategories), end to end on this PC (plain HTTP,
// a scratch data folder): the host's alone to set, a player's and a watcher's change refused with nothing changed; a
// list far longer than other options' texts is taken, but only names (letters, digits, underscores), at most 400.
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
fn only_the_host_restricts_units() {
    let s = start("restrict-u4");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(3, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        v["token"].as_str().unwrap().to_string()
    };
    let (alice, bob, dave) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Dave"));
    let lob = |id: u64, what: &str| api(&format!("/api/v1/lobbies/{}/{}", id, what));
    let events = |id: u64, token: &str| call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(token), None);

    // Alice hosts; Bob plays, Dave watches
    let given = json!({ "options": {}, "mods": [], "slots": [{ "kind": "human", "team": 1 }, { "kind": "open" }, { "kind": "open" }] });
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Units", "map": "SCMP_009", "max_players": 3, "version": "v", "mode": 2, "setup": given})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    for t in [&bob, &dave] {
        assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(t), Some(json!({"id": id, "client": 2, "version": "v"}))).0, 200);
    }
    assert_eq!(call("POST", &lob(id, "me"), Some(&dave), Some(json!({"observe": true}))).0, 200);
    let setup_now = || events(id, &alice).1["lobby"]["setup"].clone();

    // a long list (93 presets' worth of names and 150 units by id: far over the 400 characters of other options): the host's
    let mut names: Vec<String> = (0..93).map(|i| format!("PRESET{}", i)).collect();
    names.extend((0..150).map(|i| format!("uel{:04}", i)));
    let long = names.join(",");
    assert!(long.len() > 400);
    let (st, v) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "RestrictedCategories": long } })));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(setup_now()["options"]["RestrictedCategories"], json!(long));

    // a player's and a watcher's change: refused, nothing changed
    let before = setup_now();
    for token in [&bob, &dave] {
        for op in [json!({ "options": { "RestrictedCategories": "T4" } }), json!({ "options": { "RestrictedCategories": null } })] {
            let (st, e) = call("POST", &lob(id, "setup"), Some(token), Some(op.clone()));
            assert!(st == 400 && e["error"].as_str().unwrap_or("").contains("Only the host"), "{}: {} {}", op, st, e);
        }
    }
    assert_eq!(setup_now(), before, "the refused changes changed nothing");

    // the host's, but not names: refused; too many: refused; the old 400-character limit stays for other options
    for bad in ["T4,uel0201;DROP", "T4, uel0201", "ok,{x}", "T4,ABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNO"] {
        let (st, e) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "RestrictedCategories": bad } })));
        assert!(st == 400 && e["error"].as_str().unwrap_or("").contains("No such unit restriction"), "{}: {} {}", bad, st, e);
    }
    let too_many = (0..401).map(|i| format!("u{}", i)).collect::<Vec<_>>().join(",");
    let (st, e) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "RestrictedCategories": too_many } })));
    assert!(st == 400 && e["error"].as_str().unwrap_or("").contains("Too many unit restrictions"), "{} {}", st, e);
    let (st, _) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "RestrictedCategories": 5 } })));
    assert_eq!(st, 400, "a number is not a list");
    let (st, _) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "Victory": "x".repeat(401) } })));
    assert_eq!(st, 400, "other options keep their limit");
    assert_eq!(setup_now()["options"]["RestrictedCategories"], json!(long), "the refused ones changed nothing");

    // the host clears it
    assert_eq!(call("POST", &lob(id, "setup"), Some(&alice), Some(json!({ "options": { "RestrictedCategories": null } }))).0, 200);
    assert!(setup_now()["options"].get("RestrictedCategories").is_none());
    let _ = std::fs::remove_dir_all(&s.data);
}
