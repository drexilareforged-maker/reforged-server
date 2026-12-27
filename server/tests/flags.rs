// Server 0.9.4: the flag a player chooses to show beside their name. It is the player's own word (never worked out from their
// address), two letters or none; nobody has one until they say so; the lobby, the lobby list, the player's page and the
// leaderboard carry it. The settings call takes the replays' choice and the flag together or one at a time.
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
fn a_player_chooses_a_flag_and_the_lobby_shows_it() {
    let s = start("flags");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(2, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        v["token"].as_str().unwrap().to_string()
    };
    let (host, alice) = (signup(0, "Hostess"), signup(1, "Alice"));
    let set = |t: &str, b: Value| call("PUT", &api("/api/v1/me/settings"), Some(t), Some(b));
    // nobody has said anything: null, so that a launcher asks once
    let (st, v) = call("GET", &api("/api/v1/me/settings"), Some(&host), None);
    assert_eq!((st, v["share_replays"].as_bool(), v["country"].is_null() && v.get("country").is_some()), (200, Some(true), true), "{}", v);
    let (st, l) = call("POST", &api("/api/v1/lobbies"), Some(&host), Some(json!({"name": "Flags", "map": "Fields", "max_players": 4, "version": "v", "mode": 2,
        "setup": { "options": {}, "mods": [], "slots": [{ "kind": "human", "faction": 1, "team": 0 }, { "kind": "open" }] }})));
    assert_eq!(st, 200, "{}", l);
    let id = l["lobby"]["id"].as_u64().unwrap();
    assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(&alice), Some(json!({"id": id, "client": 2, "version": "v"}))).0, 200);
    let flag = |name: &str| -> Option<String> {
        let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&host), None);
        ev["lobby"]["members"].as_array().unwrap().iter().find(|x| x["name"] == name).unwrap().get("country").map(|c| c.as_str().unwrap().to_string())
    };
    assert_eq!((flag("Hostess"), flag("Alice")), (None, None));
    // one says Germany, the other none at all
    let (st, v) = set(&host, json!({"country": "DE"}));
    assert_eq!((st, v["country"].as_str(), v["share_replays"].as_bool()), (200, Some("de"), Some(true)), "{}", v);
    let (st, v) = set(&alice, json!({"country": ""}));
    assert_eq!((st, v["country"].as_str()), (200, Some("")), "{}", v);
    assert_eq!((flag("Hostess"), flag("Alice")), (Some("de".into()), None));
    // the list and the player's page
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&alice), None);
    assert_eq!(list["lobbies"][0]["host_country"], "de", "{}", list);
    assert_eq!(call("GET", &api("/api/v1/players/Hostess"), Some(&alice), None).1["country"], "de");
    // the games list's view of one game, and a friend's list of friends
    let (_, g) = call("GET", &api(&format!("/api/v1/lobbies/{}/view", id)), Some(&alice), None);
    let seat = |n: &str| g["lobby"]["slots"].as_array().unwrap().iter().find(|x| x["name"] == n).unwrap().get("country").cloned();
    assert_eq!((seat("Hostess"), seat("Alice")), (Some(json!("de")), None), "{}", g);
    assert_eq!(call("POST", &api("/api/v1/friends"), Some(&alice), Some(json!({"name": "Hostess", "add": true}))).0, 200);
    assert_eq!(call("GET", &api("/api/v1/friends"), Some(&alice), None).1["friends"][0]["country"], "de");
    // each setting alone leaves the other as it was; what is no country is refused, and nothing named is too
    let (_, v) = set(&host, json!({"share_replays": false}));
    assert_eq!((v["share_replays"].as_bool(), v["country"].as_str()), (Some(false), Some("de")));
    let (_, v) = set(&host, json!({"country": "fr"}));
    assert_eq!((v["share_replays"].as_bool(), v["country"].as_str()), (Some(false), Some("fr")));
    for bad in ["deu", "d", "d1", "<b", "\u{e9}a"] {
        assert_eq!(set(&host, json!({"country": bad})).0, 400, "{}", bad);
    }
    assert_eq!(set(&host, json!({})).0, 422);
    assert_eq!(flag("Hostess"), Some("fr".into()));
}
