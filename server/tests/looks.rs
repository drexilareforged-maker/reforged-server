// Avatars and emblems (emblems.rs): what a player may set, where it is told, and that nobody who set nothing is told of.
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
fn an_avatar_and_an_emblem_go_where_the_name_goes() {
    let s = start("looks");
    let db = || sc64_server::db::Db::open(&s.data).unwrap();
    let codes = db().make_invites(2, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        v["token"].as_str().unwrap().to_string()
    };
    let (host, alice) = (signup(0, "Hostess"), signup(1, "Alice"));
    let set = |t: &str, b: Value| call("PUT", &api("/api/v1/me/settings"), Some(t), Some(b));
    let get = |t: &str, p: &str| call("GET", &api(p), Some(t), None).1;
    let v = get(&host, "/api/v1/me/settings");
    assert_eq!((v["avatar"].as_str(), v["emblem"].as_str(), v["emblems"].as_array().map(|a| a.len())), (Some(""), Some(""), Some(0)), "{}", v);
    // only the set's own names, and only an emblem one has
    for bad in ["Fox", "fox ", "../x", "<img>", "dragon"] {
        assert_eq!(set(&host, json!({"avatar": bad})).0, 400, "{}", bad);
    }
    assert_eq!(set(&host, json!({"emblem": "early"})).0, 400);
    let (st, v) = set(&host, json!({"avatar": "fox"}));
    assert_eq!((st, v["avatar"].as_str(), v["country"].is_null()), (200, Some("fox"), true), "{}", v);
    // given as the command does it, while the server runs
    let id = db().user_id("Hostess").unwrap().id;
    assert_eq!((db().give_emblem(id, "early", true), db().give_emblem(id, "early", true)), (Ok(true), Ok(false)));
    assert!(db().give_emblem(id, "games", true).is_err());
    let page = get(&alice, "/api/v1/players/Hostess");
    assert_eq!((page["avatar"].as_str(), page.get("emblem"), page["emblems"][0]["kind"].as_str()), (Some("fox"), None, Some("early")), "had, but not chosen: {}", page);
    assert_eq!(set(&host, json!({"emblem": "early"})).0, 200);
    // everywhere the flag goes, and the chat
    let is = |v: &Value| (v["avatar"].as_str(), v["emblem"].as_str()) == (Some("fox"), Some("early:1"));
    let none = |v: &Value| v.get("avatar").is_none() && v.get("emblem").is_none();
    assert!(is(&get(&alice, "/api/v1/players/Hostess")) && none(&get(&host, "/api/v1/players/Alice")));
    let list = get(&alice, "/api/v1/players?q=Host");
    assert!(is(&list["players"][0]), "{}", list);
    let (_, l) = call("POST", &api("/api/v1/lobbies"), Some(&host), Some(json!({"name": "Looks", "map": "Fields", "max_players": 4, "version": "v", "mode": 2,
        "setup": { "options": {}, "mods": [], "slots": [{ "kind": "human", "faction": 1, "team": 0 }, { "kind": "open" }] }})));
    let lobby = l["lobby"]["id"].as_u64().unwrap();
    assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(&alice), Some(json!({"id": lobby, "client": 2, "version": "v"}))).0, 200);
    let ev = get(&host, &format!("/api/v1/lobbies/{}/events?after=0&wait=0", lobby));
    let member = |n: &str| ev["lobby"]["members"].as_array().unwrap().iter().find(|x| x["name"] == n).unwrap().clone();
    assert!(is(&member("Hostess")) && none(&member("Alice")), "{}", ev);
    let g = get(&alice, &format!("/api/v1/lobbies/{}/view", lobby));
    assert!(is(g["lobby"]["slots"].as_array().unwrap().iter().find(|x| x["name"] == "Hostess").unwrap()), "{}", g);
    assert_eq!(call("POST", &api("/api/v1/friends"), Some(&alice), Some(json!({"name": "Hostess", "add": true}))).0, 200);
    assert!(is(&get(&alice, "/api/v1/friends")["friends"][0]));
    assert_eq!(call("POST", &api("/api/v1/chat/rooms/0/messages"), Some(&host), Some(json!({"text": "hello"}))).0, 200);
    let h = get(&alice, "/api/v1/chat/rooms/0/messages");
    assert!(is(h["lines"].as_array().unwrap().last().unwrap()), "{}", h);
    let o = get(&alice, "/api/v1/chat?v=2");
    let on = o["online"].as_array().unwrap();
    assert!(is(on.iter().find(|x| x["name"] == "Hostess").unwrap()) && none(on.iter().find(|x| x["name"] == "Alice").unwrap()), "{}", o);
    // taken away: gone from beside the name at once; none is an answer too
    assert_eq!(db().give_emblem(id, "early", false), Ok(true));
    assert!(get(&alice, "/api/v1/players/Hostess").get("emblem").is_none());
    assert_eq!((set(&host, json!({"avatar": "", "emblem": ""})).0, none(&get(&alice, "/api/v1/players/Hostess"))), (200, true));
}
