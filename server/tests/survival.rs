// Reforged Survival on the server (src/survival.rs, 0.8.0), end to end on this PC (plain HTTP on 127.0.0.1, a scratch data
// folder): the week's seed the server sets, a Ranked result with its replay and the rules that refuse one, the boards
// (weekly and all time; rounds, then shorter time, then score), the top's replays kept, names only, and the limits.
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

struct Server {
    base: String,
    data: PathBuf,
}

fn start(name: &str) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-survival-test-{}-{}", name, std::process::id()));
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
    on: &'static str,
    mode: &'static str,
    seed: i64,
    cheats: bool,
    beats: u32,
    nonce: u32,
    extra: Option<(&'static str, &'static str)>,
}

fn replay(r: &R) -> Vec<u8> {
    replay_with_mods(r, &[])
}

/// The same with game mods in its header: (uid, ui_only or None for a header that does not say)
fn replay_with_mods(r: &R, game_mods: &[(&str, Option<bool>)]) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(format!("Supreme Commander v1.50.3840\0\r\n\0Replay v1.9\r\n/maps/{0}/{0}.scmap\0\r\n\x1a\0", r.map).as_bytes());
    let entries: Vec<(Vec<u8>, Vec<u8>)> = game_mods
        .iter()
        .enumerate()
        .map(|(i, (uid, ui))| {
            let mut fields = vec![(lua_str("uid"), lua_str(uid)), (lua_str("name"), lua_str("A mod"))];
            if let Some(b) = ui {
                fields.push((lua_str("ui_only"), vec![3, *b as u8]));
            }
            ({ let mut k = vec![0u8]; k.extend_from_slice(&((i + 1) as f32).to_le_bytes()); k }, table(&fields))
        })
        .collect();
    let mods = table(&entries);
    d.extend_from_slice(&(mods.len() as u32).to_le_bytes());
    d.extend_from_slice(&mods);
    let mut pairs = vec![
        (lua_str("ReforgedRSurvival"), lua_str(r.on)),
        (lua_str("ReforgedRSurvivalMode"), lua_str(r.mode)),
        (lua_str("ReforgedRSurvivalSeed"), lua_str(&r.seed.to_string())),
        (lua_str("CheatsEnabled"), lua_str(if r.cheats { "true" } else { "false" })),
    ];
    if let Some((k, v)) = r.extra {
        pairs.push((lua_str(k), lua_str(v)));
    }
    let opts = table(&pairs);
    let scen = table(&[(lua_str("Options"), opts)]);
    d.extend_from_slice(&(scen.len() as u32).to_le_bytes());
    d.extend_from_slice(&scen);
    d.push(1);
    d.extend_from_slice(b"Commander\0");
    d.extend_from_slice(&u32::MAX.to_le_bytes());
    d.push(r.cheats as u8);
    d.push(1);
    let a = table(&[(lua_str("PlayerName"), lua_str("Commander")), (lua_str("Human"), vec![3, 1])]);
    d.extend_from_slice(&(a.len() as u32).to_le_bytes());
    d.extend_from_slice(&a);
    d.push(0);
    d.push(255);
    d.extend_from_slice(&r.nonce.to_le_bytes()); // (the game's seed: makes every file different)
    for _ in 0..r.beats {
        d.extend_from_slice(&[0, 7, 0, 1, 0, 0, 0]); // Advance(1)
    }
    d
}

fn good(seed: i64, beats: u32, nonce: u32) -> Vec<u8> {
    replay(&R { map: "reforged_survival_crater.v0001", on: "on", mode: "ranked", seed, cheats: false, beats, nonce, extra: None })
}

fn week_seed(s: &Server, token: &str) -> (i64, i64) {
    let (st, v) = call("GET", &format!("{}/api/v1/survival/seed", s.base), Some(token), None);
    assert_eq!(st, 200, "{}", v);
    (v["week"].as_i64().unwrap(), v["seed"].as_i64().unwrap())
}

fn send(s: &Server, token: &str, query: &str, body: &[u8]) -> (u16, Value) {
    post_bytes(&format!("{}/api/v1/survival/results?{}", s.base, query), token, body)
}

fn run(s: &Server, token: &str, seed: i64, rounds: i64, seconds: i64, score: i64, nonce: u32) -> (u16, Value) {
    send(s, token, &format!("mode=ranked&seed={}&rounds={}&seconds={}&score={}&build=ui-76", seed, rounds, seconds, score), &good(seed, seconds as u32 * 10 + 20, nonce))
}

#[test]
fn the_week_and_its_seed_are_the_servers() {
    let s = start("seed");
    let t = users(&s, &["Alice"]);
    let (st, _) = call("GET", &format!("{}/api/v1/survival/seed", s.base), None, None);
    assert_eq!(st, 401, "a sign-in is needed");
    let (st, v) = call("GET", &format!("{}/api/v1/survival/seed", s.base), Some(&t[0]), None);
    assert_eq!(st, 200, "{}", v);
    let (week, seed) = (v["week"].as_i64().unwrap(), v["seed"].as_i64().unwrap());
    assert!((1_000_000..16_000_000).contains(&seed), "7 digits: {}", seed);
    let (starts, ends, now) = (v["starts"].as_i64().unwrap(), v["ends"].as_i64().unwrap(), v["now"].as_i64().unwrap());
    assert_eq!(ends - starts, 7 * 86_400);
    assert!(starts <= now && now < ends, "now is in the week");
    assert_eq!((starts / 86_400 + 3).rem_euclid(7), 0, "the week starts on a Monday (UTC)");
    assert_eq!(week, sc64_server::survival::week_of(now));
    // the same seed on every ask, for every player, and after a restart's re-read of the database
    let t2 = users(&s, &["Bob"]);
    assert_eq!(week_seed(&s, &t[0]), (week, seed));
    assert_eq!(week_seed(&s, &t2[0]), (week, seed));
    // an earlier week gets its own, once, and keeps it
    let conn = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    let a = sc64_server::survival::week_seed(&conn, week - 1);
    assert_eq!(a, sc64_server::survival::week_seed(&conn, week - 1));
    assert!((1_000_000..16_000_000).contains(&a));
}

#[test]
fn a_ranked_result_with_its_replay_and_the_rules_that_refuse_one() {
    let s = start("results");
    let t = users(&s, &["Alice", "Bob"]);
    let (week, seed) = week_seed(&s, &t[0]);
    // no sign-in
    let (st, _) = call("POST", &format!("{}/api/v1/survival/results?mode=ranked", s.base), None, None);
    assert_eq!(st, 401);
    // Practice is not counted; neither is another seed
    let (st, e) = send(&s, &t[0], &format!("mode=easy&seed={}&rounds=0&seconds=100&score=10", seed), &good(seed, 1100, 1));
    assert_eq!(st, 400, "{}", e);
    assert!(e["error"].as_str().unwrap().contains("Ranked"), "{}", e);
    let (st, e) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed + 1), &good(seed + 1, 1100, 2));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("this week's seed"), "{} {}", st, e);
    // numbers: missing, too large
    let (st, _) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100", seed), &good(seed, 1100, 3));
    assert_eq!(st, 400, "no score");
    let (st, _) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=9999999&seconds=100&score=1", seed), &good(seed, 1100, 4));
    assert_eq!(st, 400, "rounds out of range");
    // the replay must be the run's
    let (st, e) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed), b"not a replay at all");
    assert!(st == 400 && e["error"].as_str().unwrap().contains("Forged Alliance"), "{} {}", st, e);
    let other_map = replay(&R { map: "SCMP_009", on: "on", mode: "ranked", seed, cheats: false, beats: 1100, nonce: 5, extra: None });
    let (st, e) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed), &other_map);
    assert!(st == 400 && e["error"].as_str().unwrap().contains("Reforged Survival game"), "{} {}", st, e);
    let off = replay(&R { map: "reforged_survival_crater.v0001", on: "off", mode: "ranked", seed, cheats: false, beats: 1100, nonce: 6, extra: None });
    assert_eq!(send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed), &off).0, 400, "the mode off");
    let practice = replay(&R { map: "reforged_survival_crater.v0001", on: "on", mode: "hard", seed, cheats: false, beats: 1100, nonce: 7, extra: None });
    assert_eq!(send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed), &practice).0, 400, "a Practice game's replay");
    let other_seed = replay(&R { map: "reforged_survival_crater.v0001", on: "on", mode: "ranked", seed: seed + 5, cheats: false, beats: 1100, nonce: 8, extra: None });
    assert_eq!(send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed), &other_seed).0, 400, "the replay's seed is another");
    let cheats = replay(&R { map: "reforged_survival_crater.v0001", on: "on", mode: "ranked", seed, cheats: true, beats: 1100, nonce: 9, extra: None });
    let (st, e) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed), &cheats);
    assert!(st == 400 && e["error"].as_str().unwrap().contains("cheats"), "{} {}", st, e);
    let (st, e) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=500&score=10", seed), &good(seed, 1100, 10));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("shorter"), "more seconds than the replay holds: {} {}", st, e);
    let timed = replay(&R { map: "reforged_survival_crater.v0001", on: "on", mode: "ranked", seed, cheats: false, beats: 1100, nonce: 12, extra: Some(("ReforgedRSurvivalTimes", "20,10,15,10")) });
    let (st, e) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed), &timed);
    assert!(st == 400 && e["error"].as_str().unwrap().contains("test options"), "{} {}", st, e);
    let (st, e) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=30&seconds=100&score=10", seed), &good(seed, 1100, 13));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("less time"), "30 rounds in 100 seconds: {} {}", st, e);
    // a good one
    let rep = good(seed, 1100, 11);
    let (st, ok) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=1234&build=ui-76", seed), &rep);
    assert_eq!(st, 200, "{}", ok);
    assert_eq!((ok["week"].as_i64(), ok["rank_week"].as_i64(), ok["rank_all"].as_i64(), ok["best_week"].as_bool()), (Some(week), Some(1), Some(1), Some(true)), "{}", ok);
    // the same file again: one replay is one run; another player's copy of it too
    let (st, e) = send(&s, &t[0], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=99999", seed), &rep);
    assert_eq!(st, 409, "{}", e);
    let (st, _) = send(&s, &t[1], &format!("mode=ranked&seed={}&rounds=0&seconds=100&score=99999", seed), &rep);
    assert_eq!(st, 409, "another player's copy");
    // its replay is in the vault, its player's
    let (_, list) = call("GET", &format!("{}/api/v1/replays", s.base), Some(&t[0]), None);
    let r0 = &list["replays"][0];
    assert_eq!((r0["map"].as_str(), r0["uploader"].as_str()), (Some("reforged_survival_crater.v0001"), Some("Alice")), "{}", list);
    assert_eq!(call("GET", &format!("{}/api/v1/replays", s.base), Some(&t[1]), None).1["replays"].as_array().unwrap().len(), 0);
}

#[test]
fn a_sim_mod_in_the_replay_refuses_the_run_and_a_ui_mod_does_not() {
    let s = start("mods");
    let t = users(&s, &["Alice"]);
    let (_, seed) = week_seed(&s, &t[0]);
    let q = format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed);
    let base = |nonce: u32| R { map: "reforged_survival_crater.v0001", on: "on", mode: "ranked", seed, cheats: false, beats: 1100, nonce, extra: None };
    // a sim mod (the header says nothing of UI-only, or says false)
    let (st, e) = send(&s, &t[0], &q, &replay_with_mods(&base(31), &[("sim-mod", None)]));
    assert!(st == 400 && e["error"].as_str().unwrap() == "That replay's game had mods on.", "{} {}", st, e);
    let (st, e) = send(&s, &t[0], &q, &replay_with_mods(&base(32), &[("sim-mod", Some(false))]));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("mods on"), "{} {}", st, e);
    // a UI mod beside a sim mod is still a sim mod
    let (st, e) = send(&s, &t[0], &q, &replay_with_mods(&base(33), &[("ui-mod", Some(true)), ("sim-mod", Some(false))]));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("mods on"), "{} {}", st, e);
    // nothing was kept
    assert_eq!(call("GET", &format!("{}/api/v1/replays", s.base), Some(&t[0]), None).1["replays"].as_array().unwrap().len(), 0);
    // UI-only mods change nothing in the game: counted
    let (st, ok) = send(&s, &t[0], &q, &replay_with_mods(&base(34), &[("ui-mod", Some(true))]));
    assert_eq!(st, 200, "{}", ok);
}

#[test]
fn a_run_that_paused_is_refused_and_one_that_never_did_is_counted() {
    let s = start("pause");
    let t = users(&s, &["Alice"]);
    let (_, seed) = week_seed(&s, &t[0]);
    let q = format!("mode=ranked&seed={}&rounds=0&seconds=100&score=10", seed);
    let run = |nonce: u32| replay(&R { map: "reforged_survival_crater.v0001", on: "on", mode: "ranked", seed, cheats: false, beats: 1100, nonce, extra: None });
    // a pause request (message 4, no payload) in the middle of the stream, and one at its very end
    let mut paused = run(41);
    let at = paused.len() - 7 * 500;
    paused.splice(at..at, [4u8, 3, 0]);
    let (st, e) = send(&s, &t[0], &q, &paused);
    assert!(st == 400 && e["error"].as_str().unwrap() == "That run was paused. A Ranked Reforged Survival run can't be paused.", "{} {}", st, e);
    let mut late = run(42);
    late.extend_from_slice(&[4, 3, 0]);
    let (st, e) = send(&s, &t[0], &q, &late);
    assert!(st == 400 && e["error"].as_str().unwrap().contains("was paused"), "{} {}", st, e);
    // a resume or a single step alone (messages 5 and 6) is not a pause request; a half message at the end is left out
    let mut other = run(43);
    other.extend_from_slice(&[5, 3, 0, 6, 3, 0, 4, 9, 0, 1]);
    let (st, ok) = send(&s, &t[0], &q, &other);
    assert_eq!(st, 200, "{}", ok);
    // nothing was kept of the two that paused
    assert_eq!(call("GET", &format!("{}/api/v1/replays", s.base), Some(&t[0]), None).1["replays"].as_array().unwrap().len(), 1);
}

#[test]
fn the_boards_rank_rounds_then_shorter_time_then_score() {
    let s = start("boards");
    let t = users(&s, &["Alice", "Bob", "Carol", "Dave", "Erin"]);
    let (week, seed) = week_seed(&s, &t[0]);
    let mut n = 100;
    let mut go = |who: usize, rounds, seconds, score| {
        n += 1;
        let (st, v) = run(&s, &t[who], seed, rounds, seconds, score, n);
        assert_eq!(st, 200, "{}", v);
        v
    };
    go(0, 7, 900, 5000); // Alice: a weaker run first, then her best
    let a = go(0, 10, 1500, 8000);
    assert_eq!((a["rank_week"].as_i64(), a["best_week"].as_bool()), (Some(1), Some(true)));
    let b = go(1, 10, 1400, 7000); // Bob: the same rounds in less time: above Alice
    assert_eq!((b["rank_week"].as_i64(), b["best_week"].as_bool()), (Some(1), Some(true)));
    go(2, 10, 1400, 9000); // Carol: the same rounds and time with more score: above Bob
    go(3, 12, 3000, 100); // Dave: more rounds beats anything
    let w = go(0, 6, 800, 1); // a worse run of Alice's does not change her place
    assert_eq!((w["rank_week"].as_i64(), w["best_week"].as_bool()), (Some(4), Some(false)), "{}", w);
    go(4, 3, 400, 10);
    let (st, b) = call("GET", &format!("{}/api/v1/survival/board?scope=week", s.base), Some(&t[0]), None);
    assert_eq!(st, 200, "{}", b);
    let names: Vec<&str> = b["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["Dave", "Carol", "Bob", "Alice", "Erin"], "{}", b);
    assert_eq!((b["total"].as_i64(), b["week"].as_i64(), b["seed"].as_i64()), (Some(5), Some(week), Some(seed)));
    let e0 = &b["entries"][0];
    assert_eq!((e0["rank"].as_i64(), e0["rounds"].as_i64(), e0["seconds"].as_i64(), e0["score"].as_i64(), e0["build"].as_str()), (Some(1), Some(12), Some(3000), Some(100), Some("ui-76")));
    // nothing personal: an entry holds only these fields
    let mut keys: Vec<&String> = e0.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, vec!["build", "check", "created", "name", "rank", "replay", "rounds", "run", "score", "seconds", "verified", "week"], "no address, no id of the account");
    assert_eq!(b["mine"]["name"].as_str(), Some("Alice"));
    assert_eq!(b["mine"]["rank"].as_i64(), Some(4));
    // the limit, and the caller's own place beyond it
    let (_, b2) = call("GET", &format!("{}/api/v1/survival/board?scope=week&limit=2", s.base), Some(&t[0]), None);
    assert_eq!(b2["entries"].as_array().unwrap().len(), 2);
    assert_eq!(b2["mine"]["rank"].as_i64(), Some(4), "{}", b2);
    // all time = the same players' bests; another week is empty
    let (_, all) = call("GET", &format!("{}/api/v1/survival/board?scope=all", s.base), Some(&t[1]), None);
    assert_eq!(all["entries"].as_array().unwrap().len(), 5);
    assert_eq!(all["scope"].as_str(), Some("all"));
    assert_eq!(all["mine"]["rank"].as_i64(), Some(3));
    let (_, old) = call("GET", &format!("{}/api/v1/survival/board?scope=week&week={}", s.base, week - 1), Some(&t[1]), None);
    assert_eq!((old["entries"].as_array().unwrap().len(), old["mine"].is_null()), (0, true));
    assert_eq!(call("GET", &format!("{}/api/v1/survival/board?scope=week&week={}", s.base, week + 5), Some(&t[1]), None).0, 400, "a week that hasn't come");
    assert_eq!(call("GET", &format!("{}/api/v1/survival/board?scope=nonsense", s.base), Some(&t[1]), None).0, 400);
    assert_eq!(call("GET", &format!("{}/api/v1/survival/board", s.base), None, None).0, 401);
    // me
    let (_, me) = call("GET", &format!("{}/api/v1/survival/me", s.base), Some(&t[0]), None);
    assert_eq!((me["name"].as_str(), me["best_week"]["rounds"].as_i64(), me["best_all"]["rank"].as_i64(), me["recent"].as_array().map(|a| a.len())), (Some("Alice"), Some(10), Some(4), Some(3)), "{}", me);
    // a banned player leaves the boards
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_banned("Dave", true));
    let (_, b3) = call("GET", &format!("{}/api/v1/survival/board?scope=week", s.base), Some(&t[0]), None);
    assert_eq!(b3["entries"][0]["name"].as_str(), Some("Carol"), "{}", b3);
}

#[test]
fn the_top_keep_their_replays() {
    let s = start("keep");
    let t = users(&s, &["Alice", "Bob", "Carol"]);
    let (_, seed) = week_seed(&s, &t[0]);
    let ids: Vec<i64> = [(0usize, 9i64, 1u32), (1, 6, 2), (2, 2, 3)].iter().map(|&(who, rounds, nonce)| {
        let (st, v) = run(&s, &t[who], seed, rounds, 1000, 10, nonce);
        assert_eq!(st, 200, "{}", v);
        v["id"].as_i64().unwrap()
    }).collect();
    // the board holds three; a top of two keeps Alice's and Bob's, not Carol's
    let conn = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    sc64_server::survival::refresh_keep(&conn, 2);
    let kept: Vec<i64> = ids.iter().map(|id| conn.query_row("SELECT keep FROM rsurv_runs WHERE id = ?1", [id], |r| r.get(0)).unwrap()).collect();
    assert_eq!(kept, vec![1, 1, 0]);
    // every replay is old now; the vault's pruning lets go of Carol's only
    conn.execute("UPDATE replays SET created = 1000", []).unwrap();
    let n = sc64_server::safety::prune_replays(&conn, &s.data);
    assert_eq!(n, 1, "only the one outside the top");
    let files = |id: i64| s.data.join("replays").join(format!("{}.SCFAReplay", conn.query_row("SELECT replay_id FROM rsurv_runs WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).unwrap()));
    assert!(files(ids[0]).is_file() && files(ids[1]).is_file());
    assert!(!files(ids[2]).exists());
    // who may fetch a run's replay: anyone signed in for a kept one, only its player for the others
    let (st, bytes) = get_status_bytes(&format!("{}/api/v1/survival/runs/{}/replay", s.base, ids[0]), &t[2]);
    assert_eq!(st, 200);
    assert_eq!(bytes, good(seed, 10020, 1));
    assert_eq!(get_status_bytes(&format!("{}/api/v1/survival/runs/{}/replay", s.base, ids[2]), &t[0]).0, 404, "not kept, not hers");
    assert_eq!(get_status_bytes(&format!("{}/api/v1/survival/runs/{}/replay", s.base, ids[2]), &t[2]).0, 404, "hers, but let go");
    assert_eq!(get_status_bytes(&format!("{}/api/v1/survival/runs/9999/replay", s.base), &t[0]).0, 404);
    assert_eq!(get_status_bytes(&format!("{}/api/v1/survival/runs/{}/replay", s.base, ids[0]), "").0, 401);
    // with the real top of 100 nothing here is lost
    sc64_server::survival::refresh_keep(&conn, sc64_server::survival::TOP);
    let all: i64 = conn.query_row("SELECT COUNT(*) FROM rsurv_runs WHERE keep = 1", [], |r| r.get(0)).unwrap();
    assert_eq!(all, 3);
}

#[test]
fn the_limits_answer_429() {
    let s = start("limits");
    let t = users(&s, &["Alice", "Bob"]);
    let (_, seed) = week_seed(&s, &t[0]);
    // results: 20 an hour for an account (a refused one counts too)
    for i in 0..sc64_server::survival::RESULTS_PER_HOUR {
        let (st, _) = send(&s, &t[0], &format!("mode=easy&seed={}&rounds=0&seconds=1&score=1", seed), b"x");
        assert_eq!(st, 400, "call {}", i);
    }
    let (st, e) = send(&s, &t[0], &format!("mode=easy&seed={}&rounds=0&seconds=1&score=1", seed), b"x");
    assert_eq!(st, 429, "{}", e);
    // another account of the same address is still let in (its own 20), until the address's 60
    let (st, _) = send(&s, &t[1], &format!("mode=easy&seed={}&rounds=0&seconds=1&score=1", seed), b"x");
    assert_eq!(st, 400);
    // reads: 60 a minute for an account
    let mut last = 0;
    for _ in 0..=sc64_server::survival::READS_PER_MINUTE {
        last = call("GET", &format!("{}/api/v1/survival/board", s.base), Some(&t[1]), None).0;
    }
    assert_eq!(last, 429, "the 61st read of the minute");
    assert_eq!(call("GET", &format!("{}/api/v1/survival/seed", s.base), Some(&t[0]), None).0, 200, "another account's reads are its own");
}

// --- the replay check (0.8.4): the checker is an admin; the server compares what it found with the claim ---

fn made_admin(s: &Server, name: &str) {
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin(name, true));
}

fn facts(seed: i64, rounds: i64, score: i64, cleared: &[(i64, i64, i64)], dead: Option<i64>, replay_seconds: i64, build: &str) -> Value {
    json!({ "seed": seed, "mode": "ranked", "rounds": rounds, "score": score, "cleared": cleared, "dead_seconds": dead, "replay_seconds": replay_seconds, "build": build, "stable": true })
}

fn verify(s: &Server, token: &str, run: i64, facts: Value) -> (u16, Value) {
    call("POST", &format!("{}/api/v1/survival/admin/verify", s.base), Some(token), Some(json!({ "run": run, "outcome": "played", "facts": facts, "engine": "test0001" })))
}

#[test]
fn the_checker_verifies_a_claim_and_a_faked_one_leaves_the_board() {
    let s = start("check");
    let t = users(&s, &["Alice", "Bob", "Carol", "Checker"]);
    made_admin(&s, "Checker");
    let (_, seed) = week_seed(&s, &t[0]);
    // three runs: Alice's honest (3 rounds), Bob's claim of 30 rounds in a game that held 3, Carol's honest one (2 rounds)
    let a = run(&s, &t[0], seed, 3, 800, 9000, 1).1["id"].as_i64().unwrap();
    let b = run(&s, &t[1], seed, 30, 7000, 99999, 2).1["id"].as_i64().unwrap();
    let c = run(&s, &t[2], seed, 2, 600, 4000, 3).1["id"].as_i64().unwrap();
    let board = |tok: &str, q: &str| call("GET", &format!("{}/api/v1/survival/board?scope=week{}", s.base, q), Some(tok), None).1;
    // before any check: every run is on the board, unchecked (the old launchers' scores are never lost)
    let b0 = board(&t[0], "");
    let names: Vec<&str> = b0["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["Bob", "Alice", "Carol"], "{}", b0);
    assert!(b0["entries"].as_array().unwrap().iter().all(|e| e["verified"] == json!(false) && e["check"] == json!("pending")), "{}", b0);
    assert_eq!(board(&t[0], "&verified=1")["entries"].as_array().unwrap().len(), 0, "nothing is checked yet");
    // only an admin may look or say
    assert_eq!(call("GET", &format!("{}/api/v1/survival/admin/pending", s.base), Some(&t[0]), None).0, 403);
    assert_eq!(call("GET", &format!("{}/api/v1/survival/admin/pending", s.base), None, None).0, 401);
    assert_eq!(verify(&s, &t[0], a, facts(seed, 3, 9000, &[(1, 300, 1620), (2, 520, 4000), (3, 760, 9000)], None, 810, "ui-76")).0, 403, "a player cannot verify even their own");
    // the pending list: the top boards' runs (kept), best first, with the counts
    let (st, p) = call("GET", &format!("{}/api/v1/survival/admin/pending", s.base), Some(&t[3]), None);
    assert_eq!(st, 200, "{}", p);
    let ids: Vec<i64> = p["runs"].as_array().unwrap().iter().map(|r| r["run"].as_i64().unwrap()).collect();
    assert_eq!(ids, vec![b, a, c], "{}", p);
    assert_eq!(p["counts"]["pending"].as_i64(), Some(3));
    assert_eq!(p["runs"][0]["name"].as_str(), Some("Bob"));
    // the replay of a pending run can be fetched by the admin (kept or not)
    let (st, bytes) = get_status_bytes(&format!("{}/api/v1/survival/runs/{}/replay", s.base, a), &t[3]);
    assert_eq!((st, bytes.is_empty()), (200, false));
    // Alice: the replay shows what she says
    let (st, v) = verify(&s, &t[3], a, facts(seed, 3, 9000, &[(1, 300, 1620), (2, 520, 4000), (3, 760, 9000)], None, 810, "ui-76"));
    assert_eq!((st, v["status"].as_str(), v["verified"].as_bool()), (200, Some("verified"), Some(true)), "{}", v);
    // Bob: 30 rounds claimed, the replay holds 3: refused
    let (st, v) = verify(&s, &t[3], b, facts(seed, 3, 9000, &[(1, 300, 1620), (2, 520, 4000), (3, 760, 9000)], None, 7010, "ui-76"));
    assert_eq!((st, v["status"].as_str()), (200, Some("rejected")), "{}", v);
    assert!(v["note"].as_str().unwrap().contains("30 rounds"), "{}", v);
    // Carol: not checkable (the checker's program could not play her replay): waits, stays on the board unchecked
    let (st, v) = call("POST", &format!("{}/api/v1/survival/admin/verify", s.base), Some(&t[3]), Some(json!({ "run": c, "outcome": "failed", "note": "the program ended at once" })));
    assert_eq!((st, v["status"].as_str()), (200, Some("unchecked")), "{}", v);
    let (_, u) = call("GET", &format!("{}/api/v1/survival/admin/pending?state=unchecked&all=1", s.base), Some(&t[3]), None);
    let ids: Vec<i64> = u["runs"].as_array().unwrap().iter().map(|r| r["run"].as_i64().unwrap()).collect();
    assert_eq!(ids, vec![c], "the runs that could not be decided are listed for a person: {}", u);
    // the board now: Bob is off it for good, Alice is checked, Carol is marked
    let b1 = board(&t[0], "");
    let rows: Vec<(String, String, bool)> = b1["entries"].as_array().unwrap().iter().map(|e| (e["name"].as_str().unwrap().to_string(), e["check"].as_str().unwrap().to_string(), e["verified"].as_bool().unwrap())).collect();
    assert_eq!(rows, vec![("Alice".into(), "verified".into(), true), ("Carol".into(), "unchecked".into(), false)], "{}", b1);
    assert_eq!(b1["total"].as_i64(), Some(2));
    assert!(board(&t[1], "")["mine"].is_null(), "Bob has no place on the board");
    assert_eq!(board(&t[0], "&verified=1")["entries"].as_array().unwrap().len(), 1, "only Alice is proven");
    let all = call("GET", &format!("{}/api/v1/survival/board?scope=all", s.base), Some(&t[0]), None).1;
    assert_eq!(all["entries"].as_array().unwrap().len(), 2, "the all-time board too: {}", all);
    // Bob sees his run's verdict
    let me = call("GET", &format!("{}/api/v1/survival/me", s.base), Some(&t[1]), None).1;
    assert_eq!(me["recent"][0]["check"].as_str(), Some("rejected"), "{}", me);
    assert!(me["best_week"].is_null(), "{}", me);
    // the pending list shrinks, the counts say it
    let (_, p2) = call("GET", &format!("{}/api/v1/survival/admin/pending?all=1", s.base), Some(&t[3]), None);
    assert_eq!(p2["runs"].as_array().unwrap().len(), 0, "{}", p2);
    assert_eq!((p2["counts"]["verified"].as_i64(), p2["counts"]["rejected"].as_i64(), p2["counts"]["unchecked"].as_i64()), (Some(1), Some(1), Some(1)));
    // a rejected run's replay is not kept for good (it is no board's top); a person can put a run back to pending
    let conn = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    let keep: i64 = conn.query_row("SELECT keep FROM rsurv_runs WHERE id = ?1", [b], |r| r.get(0)).unwrap();
    assert_eq!(keep, 0);
    let (st, v) = call("POST", &format!("{}/api/v1/survival/admin/verify", s.base), Some(&t[3]), Some(json!({ "run": c, "outcome": "reset" })));
    assert_eq!((st, v["status"].as_str()), (200, Some("pending")), "{}", v);
    // bad calls
    assert_eq!(call("POST", &format!("{}/api/v1/survival/admin/verify", s.base), Some(&t[3]), Some(json!({ "run": 9999, "outcome": "reset" }))).0, 404);
    assert_eq!(call("POST", &format!("{}/api/v1/survival/admin/verify", s.base), Some(&t[3]), Some(json!({ "run": a, "outcome": "maybe" }))).0, 400);
    assert_eq!(call("POST", &format!("{}/api/v1/survival/admin/verify", s.base), Some(&t[3]), Some(json!({ "run": a, "outcome": "played", "facts": {"seed": 1} }))).0, 400);
}

#[test]
fn a_replay_of_another_seed_or_a_death_that_does_not_fit_is_rejected_and_a_build_difference_is_not_a_verdict() {
    let s = start("check2");
    let t = users(&s, &["Alice", "Bob", "Carol", "Checker"]);
    made_admin(&s, "Checker");
    let (_, seed) = week_seed(&s, &t[0]);
    let a = run(&s, &t[0], seed, 1, 311, 1620, 21).1["id"].as_i64().unwrap();
    let b = run(&s, &t[1], seed, 1, 250, 1620, 22).1["id"].as_i64().unwrap(); // says it died at 250 s
    let c = run(&s, &t[2], seed, 9, 2000, 50000, 23).1["id"].as_i64().unwrap();
    // the replay of Alice's run was played on another week's seed
    let (_, v) = verify(&s, &t[3], a, facts(seed + 1, 1, 1620, &[(1, 309, 1620)], Some(311), 314, "ui-76"));
    assert_eq!(v["status"].as_str(), Some("rejected"), "{}", v);
    assert!(v["note"].as_str().unwrap().contains("seed"), "{}", v);
    // Bob's: the replay's commander died at 311 s, he says 250
    let (_, v) = verify(&s, &t[3], b, facts(seed, 1, 1620, &[(1, 309, 1620)], Some(311), 314, "ui-76"));
    assert_eq!(v["status"].as_str(), Some("rejected"), "{}", v);
    // Carol's: another build than the checker's: no verdict, the run stays on the board, marked
    let (_, v) = verify(&s, &t[3], c, facts(seed, 2, 3000, &[(1, 309, 1620), (2, 600, 3000)], None, 2100, "ui-90"));
    assert_eq!(v["status"].as_str(), Some("unchecked"), "{}", v);
    assert!(v["note"].as_str().unwrap().contains("build"), "{}", v);
    let board = call("GET", &format!("{}/api/v1/survival/board?scope=week", s.base), Some(&t[0]), None).1;
    let names: Vec<&str> = board["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["Carol"], "{}", board);
}

// --- the wave tables (game build ui-110): a week is on the old waves or on the new ones, for ever ---

/// The keys of an answer
fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn get(s: &Server, token: &str, path: &str) -> (u16, Value) {
    call("GET", &format!("{}/api/v1/survival/{}", s.base, path), Some(token), None)
}

/// This week on table 2, as it is from the Monday on that the setting names
fn on_table_2(s: &Server, week: i64) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    conn.execute("INSERT OR REPLACE INTO rsurv_settings (key, value) VALUES ('rsurv_table2_from', ?1)", [week]).unwrap();
    conn.execute("UPDATE rsurv_weeks SET tbl = 2 WHERE week = ?1", [week]).unwrap();
    conn
}

/// A run on table 2 as the new launcher sends it; `option`: what the replay's game was set to
fn run2(s: &Server, token: &str, seed: i64, rounds: i64, seconds: i64, score: i64, nonce: u32, said: &str, option: Option<&'static str>) -> (u16, Value) {
    let body = replay(&R { map: "reforged_survival_crater.v0002", on: "on", mode: "ranked", seed, cheats: false, beats: seconds as u32 * 10 + 20, nonce, extra: option.map(|o| ("ReforgedRSurvivalTable", o)) });
    send(s, token, &format!("mode=ranked&seed={}&rounds={}&seconds={}&score={}&build=ui-110{}", seed, rounds, seconds, score, said), &body)
}

#[test]
fn while_no_week_is_set_everything_answers_as_before_the_tables() {
    let s = start("table-unset");
    let t = users(&s, &["Alice"]);
    let (_, seed) = week_seed(&s, &t[0]);
    assert_eq!(run(&s, &t[0], seed, 3, 800, 900, 1).0, 200);
    // the old launcher's questions and the new one's: the same answers, with the fields they had
    for ask in ["", "?tables=2"] {
        assert_eq!(keys(&get(&s, &t[0], &format!("seed{}", ask)).1), ["ends", "now", "previous_open", "seed", "starts", "week"]);
        assert_eq!(keys(&get(&s, &t[0], &format!("board{}", ask)).1), ["entries", "mine", "scope", "seed", "total", "week"]);
    }
    let all = get(&s, &t[0], "board?scope=all").1;
    assert_eq!(keys(&all), ["entries", "mine", "scope", "seed", "total", "week"]);
    assert!(all["week"].is_null() && all["seed"].is_null() && all["total"] == json!(1), "{}", all);
    assert_eq!(keys(&get(&s, &t[0], "me").1), ["best_all", "best_week", "name", "recent", "week"]);
    // the new launcher's result says its table; one on the new waves is not this week's
    assert_eq!(run2(&s, &t[0], seed, 3, 800, 900, 2, "&table=1", Some("1")).0, 200);
    assert_eq!(run2(&s, &t[0], seed, 3, 800, 900, 3, "&table=1", None).0, 200);
    for (n, said, option) in [(4, "&table=2", Some("2")), (5, "&table=1", Some("2")), (6, "", Some("2")), (7, "&table=2", None)] {
        let (st, e) = run2(&s, &t[0], seed, 3, 800, 900, n, said, option);
        assert!(st == 400 && e["error"] == json!(sc64_server::survival::OTHER_WAVES), "{} {:?}: {} {}", said, option, st, e);
    }
}

#[test]
fn a_week_to_come_is_told_and_changes_nothing_yet() {
    let s = start("table-next");
    let t = users(&s, &["Alice"]);
    let (week, seed) = week_seed(&s, &t[0]);
    let conn = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    let now = get(&s, &t[0], "seed").1["now"].as_i64().unwrap();
    assert!(sc64_server::survival::set_table2_from(&conn, Some(week), now).is_err());
    sc64_server::survival::set_table2_from(&conn, Some(week + 1), now).unwrap();
    let (st, v) = get(&s, &t[0], "seed");
    assert_eq!((st, v["seed"].as_i64(), v["table"].as_i64(), v["table_from"].as_i64(), v["min_build"].is_null()), (200, Some(seed), Some(1), Some(week + 1), true), "{}", v);
    // an old launcher goes on as ever
    assert_eq!(run(&s, &t[0], seed, 3, 800, 900, 1).0, 200);
    assert_eq!(get(&s, &t[0], "board").1["total"], json!(1));
}

#[test]
fn in_a_week_of_table_2_an_old_launcher_is_told_to_update_and_a_new_one_plays() {
    let s = start("table-two");
    let t = users(&s, &["Alice", "Bob", "Carol"]);
    let (week, seed) = week_seed(&s, &t[0]);
    // a run of the old waves from an earlier week stays on the old waves' all-time board
    let conn = on_table_2(&s, week);
    let old_seed = sc64_server::survival::week_seed(&conn, week - 1);
    conn.execute("INSERT INTO rsurv_runs (user_id, week, rounds, seconds, score, mode, seed, build, replay_id, created) SELECT id, ?1, 40, 9000, 1, 'ranked', ?2, 'ui-109', 0, 1 FROM users WHERE name = 'Carol'", [week - 1, old_seed]).unwrap();
    std::fs::create_dir_all(s.data.join("replays")).unwrap();
    std::fs::write(s.data.join("replays").join("0.SCFAReplay"), b"(hers)").unwrap();
    let need = json!(sc64_server::survival::NEED_UPDATE);
    // the old launcher: the plain sentence wherever this week is concerned, before a run and after one
    for ask in ["seed", "board", "board?scope=week"] {
        let (st, e) = get(&s, &t[0], ask);
        assert!(st == 400 && e["error"] == need, "{}: {} {}", ask, st, e);
    }
    let (st, e) = run(&s, &t[0], seed, 3, 800, 900, 1);
    assert!(st == 400 && e["error"] == need, "{} {}", st, e);
    // (its other questions are still answered: last week's board, and the all-time board it knows)
    assert_eq!(get(&s, &t[0], &format!("board?week={}", week - 1)).1["entries"][0]["name"], json!("Carol"));
    assert_eq!(get(&s, &t[0], "board?scope=all").1["entries"][0]["name"], json!("Carol"));
    assert_eq!(get(&s, &t[0], "me").0, 200);
    // the new one
    let v = get(&s, &t[0], "seed?tables=2").1;
    assert_eq!((v["seed"].as_i64(), v["table"].as_i64(), v["min_build"].as_i64()), (Some(seed), Some(2), Some(110)), "{}", v);
    for (n, said, option) in [(2, "&table=1", Some("1")), (3, "&table=2", Some("1")), (4, "&table=2", None), (5, "&table=1", Some("2"))] {
        let (st, e) = run2(&s, &t[0], seed, 3, 800, 900, n, said, option);
        assert!(st == 400 && e["error"] == json!(sc64_server::survival::OTHER_WAVES), "{} {:?}: {} {}", said, option, st, e);
    }
    // round 3 is not over before 440 seconds here (390 on the old waves)
    let (st, e) = run2(&s, &t[0], seed, 3, 439, 900, 6, "&table=2", Some("2"));
    assert_eq!(st, 400, "{}", e);
    // rounds, then the LONGER time, then score
    let mut n = 10;
    let mut go = |who: usize, rounds, seconds, score| {
        n += 1;
        let (st, v) = run2(&s, &t[who], seed, rounds, seconds, score, n, "&table=2", Some("2"));
        assert_eq!(st, 200, "{}", v);
        v
    };
    go(0, 5, 900, 5000);
    let v = go(0, 5, 950, 10);
    assert_eq!((v["best_week"].as_bool(), v["rank_week"].as_i64()), (Some(true), Some(1)), "a longer life is Alice's better run: {}", v);
    go(1, 5, 1000, 10);
    go(2, 5, 1000, 20);
    let names = |v: &Value| v["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let b = get(&s, &t[0], "board?tables=2").1;
    assert_eq!((names(&b), b["table"].as_i64()), (vec!["Carol".into(), "Bob".into(), "Alice".into()], Some(2)), "{}", b);
    assert_eq!(b["mine"]["seconds"], json!(950));
    // the all-time boards never mix
    let all = |q: &str| get(&s, &t[2], &format!("board?scope=all&tables=2{}", q)).1;
    assert_eq!((names(&all("")), all("")["table"].as_i64()), (names(&b), Some(2)));
    assert_eq!((names(&all("&table=1")), all("&table=1")["entries"][0]["rounds"].as_i64()), (vec!["Carol".to_string()], Some(40)));
    assert_eq!(get(&s, &t[2], "board?scope=all&table=3").0, 400);
    let me = get(&s, &t[2], "me").1;
    assert_eq!((me["best_all"]["rounds"].as_i64(), me["best_all_old"]["rounds"].as_i64()), (Some(5), Some(40)), "{}", me);
    // the kept replays: the top of each all-time board (a top of one: Carol's old and Carol's new; the weeks add theirs)
    sc64_server::survival::refresh_keep(&conn, 1);
    let kept: Vec<(i64, i64)> = conn.prepare("SELECT tbl, seconds FROM rsurv_runs WHERE keep = 1 ORDER BY tbl").unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    assert_eq!(kept, [(1, 9000), (2, 1000)]);
    // the checker: the pending list names the table, and the verdict follows it
    made_admin(&s, "Bob");
    let p = get(&s, &t[1], "admin/pending?all=1").1;
    let of = |who: &str, sec: i64| p["runs"].as_array().unwrap().iter().find(|r| r["name"] == json!(who) && r["seconds"] == json!(sec)).unwrap_or_else(|| panic!("{} {}: {}", who, sec, p)).clone();
    let (a, c) = (of("Alice", 950), of("Carol", 1000));
    assert_eq!((a["table"].as_i64(), of("Carol", 9000)["table"].is_null()), (Some(2), true));
    let f = |table: Value, dead: i64| {
        let mut f = facts(seed, 5, 10, &[(1, 300, 1), (2, 400, 2), (3, 500, 3), (4, 600, 4), (5, 700, 10)], Some(dead), 1010, "ui-110");
        f["table"] = table;
        f
    };
    let id = |r: &Value| r["run"].as_i64().unwrap();
    assert_eq!(verify(&s, &t[1], id(&a), f(Value::Null, 950)).1["status"], json!("unchecked"), "a checker that says no table decides nothing");
    assert_eq!(verify(&s, &t[1], id(&a), f(json!(2), 950)).1["status"], json!("verified"));
    let v = verify(&s, &t[1], id(&c), f(json!(2), 940)).1;
    assert!(v["status"] == json!("rejected") && v["note"].as_str().unwrap().contains("died at 940"), "{}", v);
    assert_eq!(names(&get(&s, &t[0], "board?tables=2").1), vec!["Bob".to_string(), "Alice".to_string()]);
}

/// Every table's rows, on the columns named (or on all it has): what a migration may not change
fn rows(conn: &rusqlite::Connection, columns: Option<&Vec<(String, Vec<String>)>>) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let list = |sql: &str, k: usize| -> Vec<String> { conn.prepare(sql).unwrap().query_map([], |r| r.get(k)).unwrap().map(Result::unwrap).collect() };
    let cols = columns.cloned().unwrap_or_else(|| {
        let tables = list("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name", 0);
        tables.into_iter().map(|t| { let c = list(&format!("PRAGMA table_info(\"{}\")", t), 1); (t, c) }).collect()
    });
    let mut out = Vec::new();
    for (t, c) in &cols {
        let sql = format!("SELECT {} FROM \"{}\" ORDER BY rowid", c.iter().map(|c| format!("quote(\"{}\")", c)).collect::<Vec<_>>().join("||','||"), t);
        out.extend(list(&sql, 0).into_iter().map(|r| format!("{}: {}", t, r)));
    }
    (cols, out)
}

#[test]
fn a_database_of_0_9_8_keeps_its_rows_and_gets_the_wave_tables() {
    let dir = std::env::temp_dir().join(format!("sc64-survival-098-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let raw = || rusqlite::Connection::open(dir.join("sc64.db")).unwrap();
    raw().execute_batch(include_str!("data/db-0.9.8.sql")).unwrap();
    let (cols, before) = rows(&raw(), None);
    assert!(before.iter().filter(|r| r.starts_with("rsurv_runs: ")).count() == 3 && before.iter().filter(|r| r.starts_with("rsurv_weeks: ")).count() == 2, "{:?}", before);
    assert!(!cols.iter().any(|(_, c)| c.contains(&"tbl".to_string())));
    // opened twice, as at two starts
    for _ in 0..2 {
        drop(sc64_server::db::Db::open(&dir).unwrap());
        assert_eq!(rows(&raw(), Some(&cols)).1, before, "every old row, in every table, as it was");
        let conn = raw();
        let old: Vec<i64> = conn.prepare("SELECT tbl FROM rsurv_runs UNION ALL SELECT tbl FROM rsurv_weeks").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!((old, sc64_server::survival::table2_from(&conn)), (vec![1; 5], None));
    }
    // (going back: the code of 0.9.8 names its columns, so its own way of writing a run still works on it, on table 1)
    let conn = raw();
    conn.execute("INSERT INTO rsurv_runs (user_id, week, rounds, seconds, score, mode, seed, build, replay_id, created) VALUES (1, 2973, 1, 300, 1, 'ranked', 1, 'ui-76', 9, 9)", []).unwrap();
    assert_eq!(conn.query_row("SELECT tbl FROM rsurv_runs WHERE replay_id = 9", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    // the board of its week: Alice alone (Bob's run was rejected), the shorter time first
    let (top, _, n) = sc64_server::survival::board_of(&conn, sc64_server::survival::Board::Week(2973), 100, None);
    assert_eq!((top[0].seconds, top[0].rounds, n), (790, 3, 1));
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}
