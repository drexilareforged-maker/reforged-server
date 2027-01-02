// A campaign mission's lobby (src/mission.rs) end to end on this PC (plain HTTP on 127.0.0.1, a scratch data folder): who sees it in the
// list and who may join, the setup the launchers get, the start refused, and the finished game's record, never rated.
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

struct Server {
    base: String,
    data: PathBuf,
}

fn start(name: &str) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-mission-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let (tx, rx) = std::sync::mpsc::channel();
    let d = data.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let cfg = sc64_server::Config { data: d, http: "127.0.0.1:0".parse().unwrap(), relay: "127.0.0.1:0".parse().unwrap(), plain: true, live_delay: Some(Duration::from_secs(1)) };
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

fn users(s: &Server, names: &[&str]) -> Vec<String> {
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(names.len(), "test");
    names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let (st, v) = call("POST", &format!("{}/api/v1/signup", s.base), None, Some(json!({"invite": codes[i], "name": n, "password": format!("{}-secret-pass", n)})));
            assert_eq!(st, 200, "{}", v);
            v["token"].as_str().unwrap().to_string()
        })
        .collect()
}

fn post(s: &Server, path: &str, who: &str, body: Value) -> (u16, Value) {
    call("POST", &format!("{}/api/v1/{}", s.base, path), Some(who), Some(body))
}

fn get(s: &Server, path: &str, who: &str) -> Value {
    call("GET", &format!("{}/api/v1/{}", s.base, path), Some(who), None).1
}

fn host(s: &Server, who: &str, more: Value) -> (u16, Value) {
    let mut b = json!({ "name": "Together", "map": "X1CA_001", "max_players": 2, "version": "ui-110", "mode": 2, "faction": 2, "campaign": true, "launcher": "0.23.22", "setup": { "options": { "Difficulty": "3" } } });
    b.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    post(s, "lobbies", who, b)
}

#[test]
fn a_mission_for_two() {
    let s = start("two");
    let u = users(&s, &["Alice", "Bob", "Carol"]);
    let (a, b, c) = (u[0].as_str(), u[1].as_str(), u[2].as_str());
    assert!(host(&s, a, json!({ "map": "SCMP_009" })).1.to_string().contains("Pick a mission."));
    let (st, v) = host(&s, a, json!({}));
    assert_eq!(st, 200, "{}", v);
    let (id, code) = (v["lobby"]["id"].as_u64().unwrap(), v["lobby"]["code"].as_str().unwrap().to_string());
    assert_eq!((v["lobby"]["campaign"].clone(), v["lobby"]["cheats"].clone()), (json!(true), json!(false)));
    assert_eq!(v["lobby"]["setup"]["options"], json!({ "ReforgedCoop": "shared", "ReforgedMode": "reforged", "Difficulty": "3" }));

    // the list: only for a launcher that asks for them; the answer says that the server has them
    let old = get(&s, "lobbies?auto=1", b);
    assert!(old["lobbies"].as_array().unwrap().is_empty() && old["campaign"] == json!(true));
    let row = get(&s, "lobbies?auto=1&campaign=1", b)["lobbies"][0].clone();
    assert_eq!((row["id"].clone(), row["campaign"].clone(), row["difficulty"].clone(), row["open"].clone(), row["max_players"].clone()), (json!(id), json!(true), json!("3"), json!(1), json!(2)));

    // an older launcher (it names no version, or its own) is told, by id and by code
    for old in [json!({ "id": id, "client": 2, "version": "ui-109" }), json!({ "code": code, "client": 2, "version": "ui-110" }), json!({ "code": code, "client": 2, "version": "ui-110", "launcher": "0.23.21" }), json!({ "id": id })] {
        let (st, v) = post(&s, "lobbies/join", b, old);
        assert!(st == 400 && v["error"] == json!("This lobby needs a newer launcher."), "{} {}", st, v);
    }
    let (st, v) = post(&s, "lobbies/join", b, json!({ "code": code, "client": 2, "version": "ui-109", "faction": 3, "launcher": "0.23.22" }));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(v["lobby"]["setup"]["slots"][1]["faction"], json!(2));
    assert!(post(&s, "lobbies/join", c, json!({ "id": id, "client": 2, "version": "ui-110", "launcher": "0.23.22" })).1["error"] == json!("That lobby is full."));

    // the start: refused while Bob's game is older, by name
    let at = |x: &str| format!("lobbies/{}/{}", id, x);
    assert_eq!(post(&s, &at("me"), b, json!({ "ready": true })).0, 200);
    let rev = get(&s, &at("events?after=0&wait=0"), a)["lobby"]["setup"]["rev"].clone();
    let (st, v) = post(&s, &at("launch"), a, json!({ "rev": rev }));
    assert!(st == 400 && v["error"] == json!("Bob has game version ui-109: a mission together needs ui-110 or newer."), "{} {}", st, v);
    post(&s, &at("leave"), b, json!({}));
    assert_eq!(post(&s, "lobbies/join", b, json!({ "code": code, "client": 2, "version": "ui-110", "launcher": "0.23.22" })).0, 200);
    post(&s, &at("me"), b, json!({ "ready": true }));
    let l = get(&s, &at("events?after=0&wait=0"), a)["lobby"].clone();
    let (st, v) = post(&s, &at("launch"), a, json!({ "rev": l["setup"]["rev"] }));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(post(&s, &at("launched"), a, json!({})).0, 200);

    // won together, by both players' reports: in the records, never rated
    let game = l["game"].as_str().unwrap();
    for who in [a, b] {
        assert_eq!(post(&s, &format!("games/{}/result", game), who, json!({ "results": [{ "army": 1, "result": "victory", "seq": 1 }], "beats": 20000 })).0, 200);
    }
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    let g = db.game_by_key(game).unwrap();
    assert_eq!((g.status.as_str(), g.rated, g.why.as_str()), ("done", false, "A campaign mission."));
    assert_eq!(get(&s, "me", b)["rated"], json!(0));
    let _ = std::fs::remove_dir_all(&s.data);
}

// (TODO 340) An army each and a higher unit limit: the lobby as made and changed, each player's own faction, a launcher of today
// let in and named, the start, and the record: never rated either
#[test]
fn a_mission_with_an_army_each() {
    let s = start("each");
    let u = users(&s, &["Alice", "Bob", "Carol"]);
    let (a, b, c) = (u[0].as_str(), u[1].as_str(), u[2].as_str());
    let (st, v) = host(&s, a, json!({ "version": "ui-114", "launcher": "0.23.25", "max_players": 3, "setup": { "options": { "Difficulty": "1", "ReforgedCoop": "on", "ReforgedCampaignUnits": "1500" } } }));
    assert_eq!(st, 200, "{}", v);
    let id = v["lobby"]["id"].as_u64().unwrap();
    let at = |x: &str| format!("lobbies/{}/{}", id, x);
    assert_eq!(v["lobby"]["setup"]["options"], json!({ "ReforgedCoop": "on", "ReforgedMode": "reforged", "Difficulty": "1", "ReforgedCampaignUnits": "1500" }));
    let list = get(&s, "lobbies?auto=1&campaign=1", b);
    assert_eq!((list["campaign_each"].clone(), list["lobbies"][0]["army_each"].clone(), list["lobbies"][0]["units"].clone()), (json!(true), json!(true), json!("1500")));
    assert_eq!(post(&s, &at("setup"), a, json!({ "options": { "ReforgedCampaignUnits": "1000" } })).0, 200);

    assert_eq!(post(&s, "lobbies/join", b, json!({ "id": id, "client": 2, "version": "ui-114", "faction": 3, "launcher": "0.23.25" })).0, 200);
    assert_eq!(post(&s, "lobbies/join", c, json!({ "id": id, "client": 2, "version": "ui-114", "faction": 1, "launcher": "0.23.24" })).0, 200);
    let (st, v) = post(&s, &at("me"), b, json!({ "faction": 1 }));
    assert_eq!((st, v["lobby"]["setup"]["slots"].as_array().unwrap().iter().map(|x| x["faction"].as_u64().unwrap()).collect::<Vec<_>>()), (200, vec![2, 1, 1]));
    for who in [b, c] {
        assert_eq!(post(&s, &at("me"), who, json!({ "ready": true })).0, 200);
    }
    let launch = || post(&s, &at("launch"), a, json!({ "rev": get(&s, &at("events?after=0&wait=0"), a)["lobby"]["setup"]["rev"] }));
    let (st, v) = launch();
    assert!(st == 400 && v["error"] == json!("Carol's launcher is 0.23.24: an army each needs 0.23.25 or newer."), "{} {}", st, v);
    post(&s, &at("leave"), c, json!({}));
    let game = get(&s, &at("events?after=0&wait=0"), a)["lobby"]["game"].as_str().unwrap().to_string();
    let (st, v) = launch();
    assert_eq!(st, 200, "{}", v);
    assert_eq!(post(&s, &at("launched"), a, json!({})).0, 200);
    for who in [a, b] {
        assert_eq!(post(&s, &format!("games/{}/result", game), who, json!({ "results": [{ "army": 1, "result": "victory", "seq": 1 }, { "army": 2, "result": "victory", "seq": 2 }], "beats": 20000 })).0, 200);
    }
    let g = sc64_server::db::Db::open(&s.data).unwrap().game_by_key(&game).unwrap();
    assert_eq!((g.status.as_str(), g.rated, g.why.as_str()), ("done", false, "A campaign mission."));
    let _ = std::fs::remove_dir_all(&s.data);
}

#[test]
fn a_mission_nobody_reported_has_no_result() {
    let s = start("none");
    users(&s, &["Alice"]);
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    let army = |n: i64| sc64_server::records::Army { army: n, user_id: Some(1), name: "Alice".into(), ai: String::new(), team: 1, faction: 1 };
    let id = db.game_start("ab", "t", "X1CA_002", &[army(1), army(2)], 0, false, false).unwrap();
    assert!(sc64_server::games::settle(&db, id, false, false).is_none());
    assert!(sc64_server::games::settle(&db, id, false, true).is_some());
    let g = db.game(id).unwrap();
    assert_eq!((g.status.as_str(), g.rated, g.why.as_str()), ("no result", false, "A campaign mission."));
    let _ = std::fs::remove_dir_all(&s.data);
}
