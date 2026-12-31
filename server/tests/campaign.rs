// The boards for campaign missions by time (src/campaign.rs), end to end on this PC (plain HTTP on 127.0.0.1, a scratch data folder): what the
// server refuses, the boards per mission, difficulty and span, the sum over the campaign, and an administrator's check and removal.
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

struct Server {
    base: String,
    data: PathBuf,
}

fn start(name: &str) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-campaign-test-{}-{}", name, std::process::id()));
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

fn post_bytes(url: &str, token: &str, body: &[u8]) -> (u16, Value) {
    match ureq::post(url).set("Authorization", &format!("Bearer {}", token)).send_bytes(body) {
        Ok(r) => (r.status(), r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("{}", e),
    }
}

fn get_status_bytes(url: &str, token: &str) -> (u16, Vec<u8>) {
    match ureq::get(url).set("Authorization", &format!("Bearer {}", token)).call() {
        Ok(r) => {
            let mut out = Vec::new();
            let st = r.status();
            r.into_reader().read_to_end(&mut out).unwrap();
            (st, out)
        }
        Err(ureq::Error::Status(code, _)) => (code, Vec::new()),
        Err(e) => panic!("{}", e),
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

// --- a replay as the engine writes one (the same layout as shared/sc64-replay's own sample) ---
fn lua_str(s: &str) -> Vec<u8> {
    let mut v = vec![1u8];
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}
fn table(pairs: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut v = vec![4u8];
    for (k, x) in pairs {
        v.extend_from_slice(k);
        v.extend_from_slice(x);
    }
    v.push(5);
    v
}

struct R {
    map: &'static str,
    difficulty: f32,
    vanilla: bool,
    cheats: bool,
    mods: Vec<&'static str>,
    players: u8,
    coop: bool,
    beats: u32,
    nonce: u32,
}

const BRANCH: &str = "6AAFE20A-E851-11DB-B8BE-ECC755D89593";
const M: [&str; 6] = ["X1CA_001", "X1CA_002", "X1CA_003", "X1CA_004", "X1CA_005", "X1CA_006"];

fn number(n: f32) -> Vec<u8> {
    let mut k = vec![0u8];
    k.extend_from_slice(&n.to_le_bytes());
    k
}

/// A mission's replay as the game records one (looked up in a real one: the campaign's own balance mod is always in it)
fn replay(r: &R) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(format!("Supreme Commander v1.50.3840\0\r\n\0Replay v1.9\r\n/maps/{0}/{0}.scmap\0\r\n\x1a\0", r.map).as_bytes());
    let entries: Vec<(Vec<u8>, Vec<u8>)> = r.mods.iter().enumerate().map(|(i, uid)| (number(i as f32 + 1.0), table(&[(lua_str("uid"), lua_str(uid)), (lua_str("ui_only"), vec![3, 0])]))).collect();
    let mods = table(&entries);
    d.extend_from_slice(&(mods.len() as u32).to_le_bytes());
    d.extend_from_slice(&mods);
    let mut pairs = vec![(lua_str("Difficulty"), number(r.difficulty)), (lua_str("GameSpeed"), lua_str("normal"))];
    if r.vanilla {
        pairs.push((lua_str("ReforgedMode"), lua_str("vanilla")));
    }
    if r.coop {
        pairs.push((lua_str("ReforgedCoop"), lua_str("shared")));
    }
    let scen = table(&[(lua_str("Options"), table(&pairs)), (lua_str("type"), lua_str("campaign"))]);
    d.extend_from_slice(&(scen.len() as u32).to_le_bytes());
    d.extend_from_slice(&scen);
    d.push(r.players);
    for i in 0..r.players {
        d.extend_from_slice(format!("Commander{}\0", i).as_bytes());
        d.extend_from_slice(&u32::MAX.to_le_bytes());
    }
    d.push(r.cheats as u8);
    d.push(1);
    let a = table(&[(lua_str("PlayerName"), lua_str("Commander")), (lua_str("Human"), vec![3, 1])]);
    d.extend_from_slice(&(a.len() as u32).to_le_bytes());
    d.extend_from_slice(&a);
    d.push(0);
    d.push(255);
    d.extend_from_slice(&r.nonce.to_le_bytes());
    for _ in 0..r.beats {
        d.extend_from_slice(&[0, 7, 0, 1, 0, 0, 0]);
    }
    d
}

fn good(map: &'static str, difficulty: i64, seconds: i64, nonce: u32) -> R {
    R { map, difficulty: difficulty as f32, vanilla: false, cheats: false, mods: vec![BRANCH], players: 1, coop: false, beats: seconds as u32 * 10 + 60, nonce }
}

fn send(s: &Server, token: &str, query: &str, r: &R) -> (u16, Value) {
    post_bytes(&format!("{}/api/v1/campaign/results?{}", s.base, query), token, &replay(r))
}

fn query(mission: &str, difficulty: i64, seconds: i64) -> String {
    format!("mission={}&difficulty={}&seconds={}&secondary=1&loaded=0&faction=uef&build=ui-111", mission, difficulty, seconds)
}

fn run(s: &Server, token: &str, m: usize, difficulty: i64, seconds: i64, nonce: u32) -> i64 {
    let (st, v) = send(s, token, &query(M[m], difficulty, seconds), &good(M[m], difficulty, seconds, nonce));
    assert_eq!(st, 200, "{}", v);
    v["id"].as_i64().unwrap()
}

fn board(s: &Server, token: &str, mission: &str, difficulty: i64, scope: &str) -> Value {
    let (st, v) = call("GET", &format!("{}/api/v1/campaign/board?mission={}&difficulty={}&scope={}", s.base, mission, difficulty, scope), Some(token), None);
    assert_eq!(st, 200, "{}", v);
    v
}

fn places(v: &Value) -> Vec<(String, i64)> {
    v["entries"].as_array().unwrap().iter().map(|e| (e["name"].as_str().unwrap().to_string(), e["seconds"].as_i64().unwrap())).collect()
}

fn list(l: &[(&str, i64)]) -> Vec<(String, i64)> {
    l.iter().map(|(n, s)| (n.to_string(), *s)).collect()
}

#[test]
fn what_cannot_be_is_refused() {
    let s = start("refuse");
    let t = users(&s, &["Alice", "Bob"]);
    let q = query(M[1], 2, 900);
    let no = |q: &str, r: R, want: &str| {
        // (the limit is 20 results an hour for an account: the two take turns)
        let (st, v) = send(&s, &t[(r.nonce % 2) as usize], q, &r);
        assert!(st == 400 && v["error"].as_str().unwrap_or("").contains(want), "{}: {} {}", want, st, v);
    };
    assert_eq!(post_bytes(&format!("{}/api/v1/campaign/results?{}", s.base, q), "nobody", b"x").0, 401);
    no(&q, R { map: "X1CA_003", ..good(M[1], 2, 900, 1) }, "isn't of this mission");
    no(&q, good(M[1], 3, 900, 2), "another difficulty");
    no(&q, R { vanilla: true, ..good(M[1], 2, 900, 3) }, "played in Reforged");
    no(&q, R { cheats: true, ..good(M[1], 2, 900, 4) }, "cheats");
    no(&q, R { mods: vec![BRANCH, "some-mod"], ..good(M[1], 2, 900, 5) }, "mods on");
    no(&q, R { players: 2, ..good(M[1], 2, 900, 6) }, "played alone");
    no(&q, R { coop: true, ..good(M[1], 2, 900, 16) }, "played alone");
    no(&q, good(M[1], 2, 600, 7), "shorter than");
    no(&query(M[1], 2, 299), good(M[1], 2, 900, 8), "less time than");
    no(&query("X1CA_TUT", 2, 900), good(M[1], 2, 900, 9), "isn't a mission");
    no(&query(M[1], 4, 900), good(M[1], 2, 900, 10), "difficulty");
    no(&query(M[1], 0, 900), good(M[1], 2, 900, 11), "difficulty");
    no(&q.replace("ui-111", "ui-90"), good(M[1], 2, 900, 12), "game build");
    std::fs::create_dir_all(s.data.join("files")).unwrap();
    std::fs::write(s.data.join("files").join("manifest.json"), r#"{"game": {"version": "ui-110"}}"#).unwrap();
    no(&q, good(M[1], 2, 900, 13), "game build");
    assert_eq!(post_bytes(&format!("{}/api/v1/campaign/results?{}", s.base, q.replace("ui-111", "ui-110")), &t[0], b"not a replay").0, 400);
    // nothing of all that is on a board or in the vault; the run itself goes through, once
    assert_eq!(board(&s, &t[0], M[1], 2, "all")["total"], 0);
    let q = q.replace("ui-111", "ui-110");
    let r = good(M[1], 2, 900, 14);
    let (st, v) = send(&s, &t[0], &q, &r);
    assert_eq!((st, v["rank_today"].as_i64(), v["rank_month"].as_i64(), v["rank_all"].as_i64(), v["best_all"].as_bool()), (200, Some(1), Some(1), Some(1), Some(true)), "{}", v);
    assert_eq!(send(&s, &t[0], &q, &r).0, 409, "the same replay again");
    assert_eq!(send(&s, &t[1], &q, &r).0, 409, "or by another player");
    assert_eq!(board(&s, &t[0], M[1], 2, "all")["total"], 1);
}

#[test]
fn boards_by_mission_span_and_sum() {
    let s = start("boards");
    let t = users(&s, &["Alice", "Bob", "Cleo"]);
    let mut n = 100;
    let mut go = |who: usize, m: usize, d: i64, sec: i64| {
        n += 1;
        run(&s, &t[who], m, d, sec, n)
    };
    go(0, 0, 2, 1500);
    go(0, 0, 2, 1200);
    go(0, 0, 2, 1400);
    let first = go(1, 0, 2, 1200); // (the same time, sent later: behind)
    let slow = go(2, 0, 2, 2000);
    go(2, 0, 3, 2500);
    let b = board(&s, &t[2], M[0], 2, "all");
    assert_eq!(places(&b), list(&[("Alice", 1200), ("Bob", 1200), ("Cleo", 2000)]), "each player's best");
    assert_eq!((b["mine"]["rank"].as_i64(), b["total"].as_i64(), b["missions"].as_i64(), b["of"].as_i64()), (Some(3), Some(3), Some(1), Some(6)));
    assert_eq!((b["entries"][0]["secondary"].as_bool(), b["entries"][0]["loaded"].as_bool(), b["entries"][0]["check"].as_str()), (Some(true), Some(false), Some("pending")));
    assert_eq!(places(&board(&s, &t[0], M[0], 3, "all")), list(&[("Cleo", 2500)]), "a board for each difficulty");
    assert_eq!(places(&board(&s, &t[0], M[0], 1, "all")), vec![]);
    // the spans: Alice's best a day back, Bob's 40 days back
    let conn = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute("UPDATE camp_runs SET created = created - 40 * 86400 WHERE id = ?1", [first]).unwrap();
    conn.execute("UPDATE camp_runs SET created = created - 86400 WHERE seconds = 1200 AND id <> ?1", [first]).unwrap();
    assert_eq!(places(&board(&s, &t[0], M[0], 2, "today")), list(&[("Alice", 1400), ("Cleo", 2000)]));
    let month = places(&board(&s, &t[0], M[0], 2, "month"));
    let day: i64 = conn.query_row("SELECT CAST(strftime('%d', 'now') AS INTEGER)", [], |r| r.get(0)).unwrap();
    assert_eq!(month, list(&[("Alice", if day == 1 { 1400 } else { 1200 }), ("Cleo", 2000)]), "the month began on its first day");
    assert_eq!(places(&board(&s, &t[0], M[0], 2, "all"))[0].1, 1200);
    // the sum: only for who has all six, on one difficulty
    for m in 1..5 {
        go(0, m, 2, 1000);
        go(1, m, 2, 900);
    }
    go(0, 5, 3, 1000);
    go(0, 5, 2, 1000);
    let b = board(&s, &t[1], "sum", 2, "all");
    assert_eq!((places(&b), b["mine"].is_null(), b["missions"].as_i64()), (list(&[("Alice", 6200)]), true, Some(5)), "Bob has five");
    go(1, 5, 2, 900);
    assert_eq!(places(&board(&s, &t[1], "sum", 2, "all")), list(&[("Bob", 5700), ("Alice", 6200)]));
    assert_eq!(places(&board(&s, &t[1], "sum", 2, "today")), list(&[("Alice", 6400)]), "Bob's first mission is not of today");
    assert_eq!(places(&board(&s, &t[1], "sum", 3, "all")), vec![]);
    // a player's own times, the replays, and a stranger's slower replay
    let (_, v) = call("GET", &format!("{}/api/v1/campaign/me", s.base), Some(&t[0]), None);
    assert_eq!((v["best"].as_array().unwrap().len(), v["best"][0]["seconds"].as_i64()), (7, Some(1200)), "{}", v);
    assert_eq!(get_status_bytes(&format!("{}/api/v1/campaign/runs/{}/replay", s.base, slow), &t[0]).0, 200, "on a board: anyone signed in");
    assert_eq!(get_status_bytes(&format!("{}/api/v1/campaign/runs/2/replay", s.base), &t[1]).0, 200);
    assert_eq!(get_status_bytes(&format!("{}/api/v1/campaign/runs/1/replay", s.base), &t[1]).0, 404, "not on a board");
    assert_eq!(get_status_bytes(&format!("{}/api/v1/campaign/runs/1/replay", s.base), &t[0]).0, 200, "one's own");
    // wrong questions
    for q in ["mission=X1CA_009&difficulty=1", "mission=X1CA_001&difficulty=5", "mission=X1CA_001&difficulty=1&scope=year", "mission=X1CA_001"] {
        assert_eq!(call("GET", &format!("{}/api/v1/campaign/board?{}", s.base, q), Some(&t[0]), None).0, 400, "{}", q);
    }
    assert_eq!(call("GET", &format!("{}/api/v1/campaign/board?mission=sum&difficulty=1", s.base), None, None).0, 401);
}

#[test]
fn an_administrator_checks_and_removes() {
    let s = start("admin");
    let t = users(&s, &["Alice", "Bob", "Rita"]);
    let fast = run(&s, &t[0], 0, 1, 400, 1);
    run(&s, &t[0], 0, 1, 1000, 2);
    let bob = run(&s, &t[1], 0, 1, 700, 3);
    let verify = |who: usize, body: Value| call("POST", &format!("{}/api/v1/campaign/admin/verify", s.base), Some(&t[who]), Some(body));
    assert_ne!(verify(0, json!({"run": bob, "outcome": "remove"})).0, 200, "a player may not");
    assert_ne!(call("GET", &format!("{}/api/v1/campaign/admin/pending", s.base), Some(&t[0]), None).0, 200);
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    assert!(db.set_admin("Rita", true));
    let (st, v) = call("GET", &format!("{}/api/v1/campaign/admin/pending", s.base), Some(&t[2]), None);
    assert_eq!((st, v["runs"].as_array().unwrap().len(), v["counts"]["pending"].as_i64()), (200, 2, Some(3)), "the ones on a board: {}", v);
    let (st, v) = verify(2, json!({"run": fast, "outcome": "remove", "note": "made up"}));
    assert_eq!((st, v["status"].as_str()), (200, Some("rejected")), "{}", v);
    assert_eq!(places(&board(&s, &t[0], M[0], 1, "all")), list(&[("Bob", 700), ("Alice", 1000)]), "the player's next best takes its place");
    let facts = json!({"mission": M[0], "difficulty": 1, "won": true, "seconds": 700, "build": "ui-111", "stable": true});
    assert_eq!(verify(2, json!({"run": bob, "outcome": "played", "facts": facts})).1["status"], "verified");
    assert_eq!(board(&s, &t[0], M[0], 1, "all")["entries"][0]["verified"], true);
    assert_eq!(verify(2, json!({"run": fast, "outcome": "reset"})).1["status"], "pending");
    assert_eq!(places(&board(&s, &t[0], M[0], 1, "all"))[0].1, 400);
    assert_eq!(verify(2, json!({"run": 999, "outcome": "remove"})).0, 404);
    assert_eq!(verify(2, json!({"run": fast, "outcome": "maybe"})).0, 400);
}
