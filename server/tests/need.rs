// Server 0.7.9 (lobby8): what a lobby member lacks (the map, sim mods) is told to the whole lobby, so it says WHO is
// missing what. A launcher sends { "need": { map, mods, how, pct } } to /lobbies/{id}/me at any time; the lobby's members
// list carries it back as "need" until the member sends an empty one; a launcher that never sends it (every older one)
// has none; whatever comes is bounded.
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
fn a_member_says_what_it_lacks_and_everyone_sees_it() {
    let s = start("need");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(3, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        v["token"].as_str().unwrap().to_string()
    };
    let (host, alice, bob) = (signup(0, "Hostess"), signup(1, "Alice"), signup(2, "Bob"));
    let (st, l) = call("POST", &api("/api/v1/lobbies"), Some(&host), Some(json!({"name": "Need", "map": "Fields", "max_players": 4, "version": "v", "mode": 2})));
    assert_eq!(st, 200, "{}", l);
    let id = l["lobby"]["id"].as_u64().unwrap();
    for t in [&alice, &bob] {
        assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(t), Some(json!({"id": id, "client": 2, "version": "v"}))).0, 200);
    }
    let members = |who: &str| -> Vec<Value> {
        let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(who), None);
        ev["lobby"]["members"].as_array().unwrap().clone()
    };
    let of = |m: &[Value], name: &str| m.iter().find(|x| x["name"] == name).unwrap().clone();
    // the lobby says it takes "need" (a launcher sends it only then: an older server would read it as a change of place)
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&host), None);
    assert_eq!(ev["lobby"]["need_ok"], true);
    // nobody has said anything: no "need" key at all (what an older launcher's lobby looks like)
    let m = members(&host);
    assert!(of(&m, "Alice").get("need").is_none() && of(&m, "Bob").get("need").is_none());
    // Alice lacks the map and one mod, and is fetching the map from the vault
    let me = |t: &str, body: Value| call("POST", &api(&format!("/api/v1/lobbies/{}/me", id)), Some(t), Some(json!({ "need": body }))).0;
    assert_eq!(me(&alice, json!({"map": true, "mods": ["Total Mayhem"], "how": "vault", "pct": 40})), 200);
    let m = members(&host);
    let a = of(&m, "Alice");
    assert_eq!((a["need"]["map"].as_bool(), a["need"]["mods"][0].as_str(), a["need"]["how"].as_str(), a["need"]["pct"].as_u64()), (Some(true), Some("Total Mayhem"), Some("vault"), Some(40)));
    assert!(of(&m, "Bob").get("need").is_none(), "only Alice lacks anything");
    // the other members see it too
    assert_eq!(of(&members(&bob), "Alice")["need"]["map"], true);
    // a change is an event (the launchers refresh on it); the same again is not
    let seq = |who: &str| call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(who), None).1["lobby"]["seq"].as_u64().unwrap();
    let before = seq(&host);
    assert_eq!(me(&alice, json!({"map": true, "mods": ["Total Mayhem"], "how": "vault", "pct": 40})), 200);
    assert_eq!(seq(&host), before, "nothing changed: no event");
    assert_eq!(me(&alice, json!({"map": true, "mods": ["Total Mayhem"], "how": "vault", "pct": 60})), 200);
    assert!(seq(&host) > before, "progress is a change");
    // bounds: nine mods keep eight, long names are cut, control characters go, "how" is one of two words, pct is at most 100
    let long = "x".repeat(200);
    let nine: Vec<String> = (0..9).map(|i| format!("Mod {}\u{7}", i)).collect();
    assert_eq!(me(&bob, json!({"map": false, "mods": nine, "how": "somewhere else", "pct": 900})), 200);
    let b = of(&members(&host), "Bob");
    assert_eq!(b["need"]["mods"].as_array().unwrap().len(), 8);
    assert_eq!(b["need"]["mods"][0], "Mod 0");
    assert_eq!((b["need"]["how"].as_str(), b["need"]["pct"].as_u64()), (Some(""), Some(100)));
    assert_eq!(me(&bob, json!({"map": false, "mods": [long], "how": "host"})), 200);
    assert_eq!(of(&members(&host), "Bob")["need"]["mods"][0].as_str().unwrap().chars().count(), 60);
    // nothing lacking (or nonsense): the key goes away again
    assert_eq!(me(&alice, json!({"map": false, "mods": []})), 200);
    assert_eq!(me(&bob, json!({"map": 3, "mods": "all"})), 200);
    let m = members(&host);
    assert!(of(&m, "Alice").get("need").is_none() && of(&m, "Bob").get("need").is_none());
    // a stranger cannot say it for the lobby
    let (outsider_codes, _) = (sc64_server::db::Db::open(&s.data).unwrap().make_invites(1, "test2"), 0);
    let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": outsider_codes[0], "name": "Mallory", "password": "Mallory-secret"})));
    let mallory = v["token"].as_str().unwrap().to_string();
    assert_ne!(me(&mallory, json!({"map": true})), 200, "not a member of that lobby");
}
