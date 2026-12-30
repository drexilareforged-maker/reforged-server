// (0.9.8, TODO 293) An account's new name end to end on this PC (plain HTTP, a scratch data folder): the rules, once in 30
// days, the old name kept for its account, signing in with it, not while in a lobby, a game or the queue, what follows the
// account and what stays as it was, the page's "formerly", the admins' commands with an old name.
use rusqlite::{params, Connection};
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
            tx.send(sc64_server::start(cfg).await.unwrap().http).unwrap();
            std::future::pending::<()>().await;
        });
    });
    Server { base: format!("http://{}", rx.recv_timeout(Duration::from_secs(20)).unwrap()), data }
}

impl Server {
    fn call(&self, method: &str, path: &str, token: &str, body: Value) -> (u16, Value) {
        let mut r = ureq::request(method, &format!("{}/api/v1/{}", self.base, path));
        if !token.is_empty() {
            r = r.set("Authorization", &format!("Bearer {}", token));
        }
        match if body.is_null() { r.call() } else { r.send_json(body) } {
            Ok(a) => (a.status(), a.into_json().unwrap_or(Value::Null)),
            Err(ureq::Error::Status(code, a)) => (code, a.into_json().unwrap_or(Value::Null)),
            Err(e) => panic!("{} {}: {}", method, path, e),
        }
    }
    fn get(&self, path: &str, token: &str) -> Value {
        let (st, v) = self.call("GET", path, token, Value::Null);
        assert_eq!(st, 200, "{}: {}", path, v);
        v
    }
    fn post(&self, path: &str, token: &str, body: Value) -> Value {
        let (st, v) = self.call("POST", path, token, body);
        assert_eq!(st, 200, "{}: {}", path, v);
        v
    }
    fn sign(&self, how: &str, name: &str) -> (u16, Value) {
        self.call("POST", how, "", json!({ "name": name, "password": "secret-secret" }))
    }
    fn account(&self, name: &str) -> (String, i64) {
        let (st, v) = self.sign("signup", name);
        assert_eq!(st, 200, "{}", v);
        (v["token"].as_str().unwrap().into(), v["user"]["id"].as_i64().unwrap())
    }
    fn rename(&self, token: &str, name: &str) -> (u16, Value) {
        self.call("POST", "me/name", token, json!({ "name": name, "password": "secret-secret" }))
    }
    /// The changes of every account moved `days` back
    fn days_pass(&self, days: i64) {
        let c = Connection::open(self.data.join("sc64.db")).unwrap();
        c.execute("UPDATE old_names SET at = at - ?1", params![days * 86_400]).unwrap();
    }
}

fn why(v: &(u16, Value)) -> (u16, String) {
    (v.0, v.1["error"].as_str().unwrap_or("").to_string())
}

fn open_signup(s: &Server) {
    std::fs::write(s.data.join("open_signup"), "").unwrap();
}

#[test]
fn rules_and_thirty_days() {
    let s = start("name-rules");
    open_signup(&s);
    let ((alice, id), (bob, _)) = (s.account("Alice"), s.account("Bob"));
    assert_eq!(s.get("me", &alice)["name_from"], 0, "the first change at any time");
    // refused: no sign-in, a wrong password, the names sign-up refuses, a taken one in any case, the one it has
    assert_eq!(s.rename("nobody", "Anna").0, 401);
    assert_eq!(why(&s.call("POST", "me/name", &alice, json!({ "name": "Anna", "password": "wrong-wrong" }))), (401, "That isn't your password now.".into()));
    for n in ["ab", "a name", "Анна", "a-name-of-more-than-twenty"] {
        assert_eq!(why(&s.rename(&alice, n)), (400, "A name is 3 to 20 letters, digits, _ or -.".into()), "{}", n);
    }
    assert!(why(&s.rename(&alice, "admin")).1.contains("kept for the server"));
    assert_eq!(why(&s.rename(&alice, "bOB")), (400, "That name is taken.".into()));
    assert_eq!(why(&s.rename(&alice, "Alice")), (400, "That's your name already.".into()));
    assert_eq!(s.get("me", &alice)["name_from"], 0, "a refused one doesn't count");
    // changed: the same account, still signed in
    let (st, v) = s.rename(&alice, " Anna ");
    assert_eq!((st, v["user"]["name"].as_str(), v["user"]["id"].as_i64()), (200, Some("Anna"), Some(id)), "{}", v);
    let now = sc64_server::db::now();
    let from = v["name_from"].as_i64().unwrap();
    assert!((from - now - 30 * 86_400).abs() < 10);
    let me = s.get("me", &alice);
    assert_eq!((me["user"]["name"].as_str(), me["name_from"].as_i64()), (Some("Anna"), Some(from)));
    // not again for 30 days, not even another case; the answer names the day
    let (st, e) = why(&s.rename(&alice, "ANNA"));
    assert!(st == 400 && e.starts_with("A name can be changed once in 30 days. You can change yours again from 20") && e.ends_with(" UTC."), "{}", e);
    s.days_pass(29);
    assert_eq!(s.rename(&alice, "Anna2").0, 400);
    s.days_pass(1);
    // the old name is nobody else's, in any case; a change of case alone counts
    assert_eq!(why(&s.rename(&bob, "ALICE")), (400, "That name is taken.".into()));
    assert_eq!(why(&s.sign("signup", "alice")), (400, "That name is taken.".into()));
    assert_eq!(s.rename(&alice, "ANNA").0, 200);
    assert_eq!(s.rename(&alice, "Alice").0, 400);
    s.days_pass(30);
    // its owner takes it back, and the one given up then is kept too, for good
    assert_eq!(s.rename(&alice, "Alice").0, 200);
    s.days_pass(5000);
    assert_eq!(s.rename(&bob, "anna").0, 400);
    assert_eq!(s.sign("signin", "alice").0, 200);
}

#[test]
fn signing_in_with_the_old_name() {
    let s = start("name-signin");
    open_signup(&s);
    let (alice, _) = s.account("Alice");
    assert_eq!(s.rename(&alice, "Anna").0, 200);
    let bad = |n: &str| why(&s.call("POST", "signin", "", json!({ "name": n, "password": "wrong-wrong" })));
    assert_eq!(bad("Alice"), bad("NoSuchName"), "without the password it's an unknown name");
    assert_eq!(why(&s.sign("signin", "Alice")), (403, "This account's name was changed: it is Anna now. Sign in with that name.".into()));
    assert_eq!(s.sign("signin", "Anna").0, 200);
    // a reset code made for the old name, and used with it
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    let code = db.reset_code(&db.user_id("Alice").unwrap().name).unwrap();
    let v = s.post("password/reset", "", json!({ "name": "Alice", "code": code, "new": "another-secret" }));
    assert_eq!(v["user"]["name"], "Anna");
}

#[test]
fn not_in_a_lobby_a_game_or_the_queue() {
    let s = start("name-lobby");
    open_signup(&s);
    let ((alice, _), (bob, _)) = (s.account("Alice"), s.account("Bob"));
    let host = || s.post("lobbies", &alice, json!({ "name": "L", "map": "SCMP_009", "max_players": 4, "version": "v", "mode": 2 }))["lobby"]["id"].as_u64().unwrap();
    s.post("queue", &bob, json!({ "join": true, "version": "v" }));
    assert_eq!(why(&s.rename(&bob, "Bill")), (400, "Leave the 1v1 queue first, then change your name.".into()));
    s.post("queue", &bob, json!({ "join": false }));
    let id = host();
    s.post("lobbies/join", &bob, json!({ "id": id, "client": 2, "version": "v" }));
    for t in [&alice, &bob] {
        assert_eq!(why(&s.rename(t, "Bill")), (400, "Leave your lobby first, then change your name.".into()));
    }
    s.post(&format!("lobbies/{}/launched", id), &alice, json!({}));
    assert_eq!(why(&s.rename(&bob, "Bill")), (400, "You're in a game: change your name after it.".into()));
    // out of the battle, which goes on: it can be gone back into
    s.post(&format!("lobbies/{}/leave", id), &bob, json!({}));
    assert_eq!(s.get("rejoin", &bob)["battles"].as_array().unwrap().len(), 1);
    assert!(why(&s.rename(&bob, "Bill")).1.starts_with("Your battle is still under way"));
    // over
    s.post(&format!("lobbies/{}/leave", id), &alice, json!({}));
    assert_eq!(s.rename(&bob, "Bill").0, 200);
    // the finished game keeps the name of then; the account finds it under the new one and the old one
    for n in ["Bill", "Bob"] {
        let g = s.get(&format!("games?player={}", n), &bob);
        assert!(g["games"][0]["armies"].to_string().contains("\"Bob\""), "{}", g);
    }
    // the next lobby has the new name
    let l = s.post("lobbies/join", &bob, json!({ "id": host(), "client": 2, "version": "v" }));
    assert!(l["lobby"]["members"].as_array().unwrap().iter().any(|m| m["name"] == "Bill"), "{}", l);
    assert_eq!(l["you"]["name"], "Bill");
}

#[test]
fn what_follows_and_what_stays() {
    let s = start("name-follows");
    open_signup(&s);
    let ((alice, _), (bob, bob_id), (carol, _)) = (s.account("Alice"), s.account("Bob"), s.account("Carol"));
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    assert!(db.set_admin("Carol", true));
    s.post("friends", &alice, json!({ "name": "Bob" }));
    let room = s.post("chat/rooms", &alice, json!({ "names": ["Bob"] }))["room"].clone();
    let room = room["id"].as_i64().or(room.as_i64()).unwrap();
    let say = |text: &str| s.post("chat/rooms/0/messages", &bob, json!({ "text": text }));
    say("before");
    db.add_replay(bob_id, "Mine", "SCMP_009", "Bob, Alice", 10, "aa", None).unwrap();
    std::thread::sleep(Duration::from_millis(1100)); // (the times are whole seconds)
    assert_eq!(s.rename(&bob, "Bill").0, 200);
    say("after");
    let lines: Vec<(String, String)> = s.get("chat/rooms/0/messages", &alice)["lines"].as_array().unwrap().iter().map(|l| (l["name"].as_str().unwrap().into(), l["text"].as_str().unwrap().into())).collect();
    assert_eq!(lines, [("Bob".to_string(), "before".to_string()), ("Bill".into(), "after".into())], "a line keeps the name of then");
    let rooms = s.get("chat", &alice);
    let private = rooms["rooms"].as_array().unwrap().iter().find(|r| r["id"] == room).unwrap();
    assert!(private["members"].to_string().contains("\"Bill\""), "{}", private);
    assert_eq!(s.get("friends", &alice)["friends"][0]["name"], "Bill");
    let r = db.replays(1).remove(0);
    assert_eq!((r.uploader.as_str(), r.players.as_str()), ("Bill", "Bob, Alice"));
    // his page, by either name, says the one before for 60 days
    for n in ["Bill", "bob"] {
        let p = s.get(&format!("players/{}", n), &alice);
        assert_eq!((p["name"].as_str(), p["id"].as_i64(), &p["formerly"]), (Some("Bill"), Some(bob_id), &json!(["Bob"])));
    }
    s.days_pass(59);
    assert_eq!(s.get("players/Bill", &alice)["formerly"], json!(["Bob"]));
    s.days_pass(1);
    assert_eq!(s.get("players/Bill", &alice)["formerly"], json!([]));
    assert_eq!(s.get("players/Alice", &bob)["formerly"], json!([]));
    // a block, a report, a friend by the old name reach the account
    assert_eq!(s.post("chat/block", &alice, json!({ "name": "Bob", "block": true }))["name"], "Bill");
    assert_eq!(s.get("chat", &alice)["blocked"], json!(["Bill"]));
    s.post("reports", &alice, json!({ "name": "Bob", "reason": "a test of it" }));
    assert_eq!(s.get("admin/reports", &carol)["reports"][0]["about"], "Bill");
    // an admin's calls with the old name
    assert_eq!(s.post("admin/mute", &carol, json!({ "name": "Bob", "hours": 1 }))["name"], "Bill");
    assert_eq!(s.call("POST", "chat/rooms/0/messages", &bob, json!({ "text": "muted" })).0, 403);
    assert_eq!(s.post("admin/reset", &carol, json!({ "name": "Bob" }))["name"], "Bill");
    assert_eq!(s.post("admin/ban", &carol, json!({ "name": "Bob", "days": 1 }))["name"], "Bill");
    assert_eq!(s.call("GET", "me", &bob, Value::Null).0, 401, "signed out by the ban");
    assert_eq!(s.sign("signin", "Bill").0, 403);
    assert_eq!(s.post("admin/unban", &carol, json!({ "name": "Bob" }))["name"], "Bill");
    assert_eq!(s.sign("signin", "Bill").0, 200);
    assert_eq!(s.call("POST", "admin/ban", &carol, json!({ "name": "Nobody", "days": 1 })).0, 404);
}

#[test]
fn the_command_line_finds_an_old_name() {
    let data = std::env::temp_dir().join(format!("sc64-server-test-name-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let mut db = sc64_server::db::Db::open(&data).unwrap();
    let id = db.signup(None, "Rob", "x").unwrap().id;
    db.rename(id, "Bill").unwrap();
    let run = |args: &[&str]| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_sc64-server")).args(args).arg("--data").arg(&data).output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).replace("\r\n", "\n"))
    };
    let said = "Rob is called Bill now\n";
    assert_eq!(run(&["ban", "Rob"]), (true, format!("{}banned Bill\n", said)));
    assert!(db.user_by_name("Bill").unwrap().2.is_some());
    assert_eq!(run(&["unban", "rob"]), (true, "rob is called Bill now\nunbanned Bill\n".into()));
    assert!(db.user_by_name("Bill").unwrap().2.is_none());
    assert_eq!(run(&["mute", "Rob", "--hours", "2"]), (true, format!("{}muted for 2 hours: Bill\n", said)));
    assert!(db.muted_until(id) > 0);
    assert_eq!(run(&["admin", "Rob", "on"]), (true, format!("{}Bill is an admin\n", said)));
    assert!(db.is_admin(id));
    let (ok, out) = run(&["reset-code", "Rob"]);
    assert!(ok && out.starts_with(&format!("{}Bill sets a new password", said)), "{}", out);
    assert_eq!(run(&["ban", "BILL"]), (true, "banned BILL\n".into()), "the name it has now: as before");
    assert!(!run(&["ban", "Nobody"]).0);
}
