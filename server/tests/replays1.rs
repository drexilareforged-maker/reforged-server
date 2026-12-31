// Server 0.8.1 (replays1): the online games' replays are public to every signed-in player, and so is watching live,
// unless an account seated in the game has turned "Share my online replays with everyone" off; the replays stored
// before 0.8.1 become public 72 hours after the migration; hand uploads stay private; the settings endpoint and its
// limits; the vault's online listing (search, dates, paging). End to end on this PC (plain HTTP on 127.0.0.1, a
// scratch data folder each).
use rusqlite::params;
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

struct Server {
    base: String,
    data: PathBuf,
}

fn start_in(data: PathBuf) -> Server {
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

fn start(name: &str) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-server-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    start_in(data)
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

fn call_bytes(method: &str, url: &str, token: &str, body: &[u8]) -> (u16, Value) {
    match ureq::request(method, url).set("Authorization", &format!("Bearer {}", token)).send_bytes(body) {
        Ok(r) => (r.status(), r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("{}", e),
    }
}

/// (status, bytes) of a GET with no JSON expected
fn get_raw(url: &str, token: &str) -> (u16, Vec<u8>) {
    match ureq::get(url).set("Authorization", &format!("Bearer {}", token)).call() {
        Ok(r) => {
            let st = r.status();
            let mut out = Vec::new();
            r.into_reader().read_to_end(&mut out).unwrap();
            (st, out)
        }
        Err(ureq::Error::Status(code, _)) => (code, Vec::new()),
        Err(e) => panic!("{}", e),
    }
}

/// A replay as our engine writes one: two armies, `beats` beats
fn replay(beats: u32) -> Vec<u8> {
    let s = |t: &str| {
        let mut v = vec![1u8];
        v.extend_from_slice(t.as_bytes());
        v.push(0);
        v
    };
    let mut d = Vec::new();
    d.extend_from_slice(b"Supreme Commander v1.50.3840\0\r\n\0Replay v1.9\r\n/maps/SCMP_009/SCMP_009.scmap\0\r\n\x1a\0");
    // (0.9.2: one mod by name, and the build as the engine marks it, the last entry of the scenario)
    let n1 = [0u8, 0, 0, 0x80, 0x3f];
    let mods: Vec<u8> = [&[4u8][..], &n1, &[4u8], &s("name"), &s("Test Mod"), &[5u8, 5]].concat();
    let scen: Vec<u8> = [&[4u8][..], &s("ReforgedBuild"), &s("ui-95"), &[5u8]].concat();
    for blob in [mods, scen] {
        d.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        d.extend_from_slice(&blob);
    }
    d.push(0);
    d.push(0);
    d.push(1);
    let mut a = vec![4u8];
    a.extend(s("PlayerName"));
    a.extend(s("Alice"));
    a.push(5);
    d.extend_from_slice(&(a.len() as u32).to_le_bytes());
    d.extend_from_slice(&a);
    d.push(255);
    d.extend_from_slice(&7u32.to_le_bytes());
    for _ in 0..beats {
        d.extend_from_slice(&[0, 7, 0, 1, 0, 0, 0]);
    }
    d
}

struct Who {
    token: String,
    id: i64,
}

fn signup(s: &Server, code: &str, name: &str) -> Who {
    let (st, v) = call("POST", &format!("{}/api/v1/signup", s.base), None, Some(json!({"invite": code, "name": name, "password": format!("{}-secret", name)})));
    assert_eq!(st, 200, "{}", v);
    Who { token: v["token"].as_str().unwrap().to_string(), id: v["user"]["id"].as_i64().unwrap() }
}

/// Alice, Bob, Dave (strangers to each other until a game) and Carol (an admin)
fn four(s: &Server) -> (Who, Who, Who, Who) {
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(4, "test");
    let w = (signup(s, &codes[0], "Alice"), signup(s, &codes[1], "Bob"), signup(s, &codes[2], "Carol"), signup(s, &codes[3], "Dave"));
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin("Carol", true));
    (w.0, w.1, w.3, w.2)
}

/// A 1v1 of the launcher, launched: the game's id
fn duel(s: &Server, host: &Who, guest: &Who) -> (u64, String) {
    let api = |p: &str| format!("{}{}", s.base, p);
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&host.token), Some(json!({"name": "Duel", "map": "SCMP_009", "max_players": 2, "version": "v", "mode": 2,
        "setup": { "options": {}, "mods": [], "slots": [{ "kind": "human", "faction": 1, "team": 0 }, { "kind": "open" }] }})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&guest.token), Some(json!({"id": id, "client": 2, "version": "v", "faction": 2})));
    assert_eq!(st, 200, "{}", j);
    call("POST", &api(&format!("/api/v1/lobbies/{}/me", id)), Some(&guest.token), Some(json!({"ready": true})));
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&host.token), None);
    let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
    let (st, v) = call("POST", &api(&format!("/api/v1/lobbies/{}/launch", id)), Some(&host.token), Some(json!({"rev": rev})));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/launched", id)), Some(&host.token), None).0, 200);
    (id, ev["lobby"]["game"].as_str().unwrap().to_string())
}

fn ids(v: &Value) -> Vec<i64> {
    v["replays"].as_array().unwrap().iter().map(|r| r["id"].as_i64().unwrap()).collect()
}

fn online(s: &Server, who: &Who, query: &str) -> Value {
    let (st, v) = call("GET", &format!("{}/api/v1/replays?scope=online{}", s.base, query), Some(&who.token), None);
    assert_eq!(st, 200, "{}", v);
    v
}

fn file_status(s: &Server, who: &Who, id: i64) -> u16 {
    get_raw(&format!("{}/api/v1/replays/{}/file", s.base, id), &who.token).0
}

fn share(s: &Server, who: &Who, on: bool) {
    let (st, v) = call("PUT", &format!("{}/api/v1/me/settings", s.base), Some(&who.token), Some(json!({"share_replays": on})));
    assert_eq!((st, v["share_replays"].as_bool()), (200, Some(on)), "{}", v);
}

#[test]
fn a_new_online_replay_is_public_unless_a_seated_player_opted_out() {
    let s = start("replays1-public");
    let api = |p: &str| format!("{}{}", s.base, p);
    let (alice, bob, dave, carol) = four(&s);
    let (lobby, game) = duel(&s, &alice, &bob);

    // the live watching, first: a stranger sees the game under way (3 minutes behind in the real server, 1 s here)
    let rep = replay(40);
    let (st, v) = call_bytes("POST", &api(&format!("/api/v1/live/{}?offset=0", game)), &alice.token, &rep[..60]);
    assert_eq!((st, v["have"].as_u64()), (200, Some(60)), "{}", v);
    let live_games = |who: &Who| -> usize { call("GET", &api("/api/v1/live"), Some(&who.token), None).1["live"].as_array().unwrap().len() };
    let live_status = |who: &Who| get_raw(&api(&format!("/api/v1/live/{}?from=0", game)), &who.token).0;
    assert_eq!((live_games(&dave), live_status(&dave)), (1, 200), "a stranger watches by default");
    share(&s, &bob, false);
    assert_eq!((live_games(&dave), live_status(&dave)), (0, 404), "a seated player who opted out: the stranger's list is empty and the game 'isn't there'");
    assert_eq!(call("GET", &api("/api/v1/live"), Some(&dave.token), None).0, 200, "the list itself is not an error");
    assert_eq!((live_games(&alice), live_status(&alice)), (1, 200), "its own players still watch (and the other seated player too)");
    assert_eq!((live_games(&bob), live_status(&bob)), (1, 200), "the one who opted out too");
    assert_eq!((live_games(&carol), live_status(&carol)), (1, 200), "an admin too");
    share(&s, &bob, true);
    assert_eq!((live_games(&dave), live_status(&dave)), (1, 200), "opting in again shows it again");
    // (a stranger who is not seated opting out hides nothing)
    share(&s, &dave, false);
    assert_eq!((live_games(&carol), live_status(&dave)), (1, 200));
    share(&s, &dave, true);
    call_bytes("POST", &api(&format!("/api/v1/live/{}?offset=60&end=1", game)), &alice.token, &rep[60..]);

    // the replay of the game, from one of its players
    let (st, up) = call_bytes("POST", &api(&format!("/api/v1/replays?game={}", game)), &alice.token, &replay(300));
    assert_eq!(st, 200, "{}", up);
    let rid = up["id"].as_i64().unwrap();
    // an old launcher (no scope): what it always saw: a stranger sees nothing in the plain list
    let (_, plain) = call("GET", &api("/api/v1/replays"), Some(&dave.token), None);
    assert_eq!(ids(&plain), Vec::<i64>::new(), "the plain list is the player's own, as before: {}", plain);
    assert_eq!(ids(&call("GET", &api("/api/v1/replays"), Some(&bob.token), None).1), vec![rid], "Bob, seated, sees it in the plain list");
    // the new list: public to a stranger, who can take the file
    let seen = online(&s, &dave, "");
    assert_eq!(ids(&seen), vec![rid], "{}", seen);
    assert_eq!((seen["replays"][0]["public"].as_bool(), seen["replays"][0]["mine"].as_bool(), seen["more"].as_bool()), (Some(true), Some(false), Some(false)));
    // (0.9.2) who played with what rating (both new: the same), the mods, the build
    let row = &seen["replays"][0];
    assert_eq!((row["mods"].clone(), row["build"].as_str()), (json!(["Test Mod"]), Some("ui-95")), "{}", row);
    let seats: Vec<(&str, bool)> = row["seats"].as_array().unwrap().iter().map(|x| (x["name"].as_str().unwrap(), x["rating"].is_i64())).collect();
    assert_eq!(seats, vec![("Alice", true), ("Bob", true)], "{}", row);
    // (0.9.4) and each seat's faction, how it ended and their flag (none said here)
    for x in row["seats"].as_array().unwrap() {
        assert!(x["faction"].is_i64() && x["result"].is_string() && x["country"] == "", "{}", x);
    }
    assert!(row["started"].as_i64().unwrap() > 0 && row.get("ended").is_some(), "{}", row);
    // (0.9.4) the window on one replay: its options, mods and armies, for whoever may take the file
    let (st, a) = call("GET", &api(&format!("/api/v1/replays/{}/about", rid)), Some(&dave.token), None);
    assert_eq!((st, a["build"].as_str(), a["mods"][0]["name"].as_str(), a.get("minutes")), (200, Some("ui-95"), Some("Test Mod"), None), "{}", a);
    assert!(a.get("options").is_some() && a["players"][0]["name"] == "Alice", "{}", a);
    assert_eq!(call("GET", &api("/api/v1/replays/999999/about"), Some(&dave.token), None).0, 404);
    assert_eq!(call("GET", &api(&format!("/api/v1/replays/{}/about", rid)), None, None).0, 401);
    // (rows an older server left unread are read from their files at the next start)
    {
        let c = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c.execute("UPDATE replays SET about = ''", []).unwrap();
        assert!(online(&s, &dave, "")["replays"][0]["mods"].is_null());
        let again = start_in(s.data.clone());
        let t = std::time::Instant::now();
        while online(&again, &dave, "")["replays"][0]["mods"].is_null() && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(online(&again, &dave, "")["replays"][0]["mods"], json!(["Test Mod"]));
    }
    assert_eq!(file_status(&s, &dave, rid), 200, "a stranger downloads it");
    assert_eq!(online(&s, &bob, "")["replays"][0]["mine"].as_bool(), Some(true), "a seated player's own");
    // opting out later hides the earlier game: from a stranger, not from its players or an admin
    share(&s, &bob, false);
    assert_eq!(ids(&online(&s, &dave, "")), Vec::<i64>::new());
    assert_eq!(file_status(&s, &dave, rid), 404, "answered as a replay that isn't there");
    assert_eq!(ids(&online(&s, &bob, "")), vec![rid], "its own players keep it");
    assert_eq!(ids(&online(&s, &alice, "")), vec![rid]);
    assert_eq!(file_status(&s, &alice, rid), 200);
    assert_eq!(file_status(&s, &bob, rid), 200);
    assert_eq!(ids(&online(&s, &carol, "")), vec![rid], "an admin sees all");
    assert_eq!(file_status(&s, &carol, rid), 200);
    let own = online(&s, &alice, "");
    assert_eq!(own["replays"][0]["public"].as_bool(), Some(false), "and is told it is not public: {}", own);
    // opting in again shows it again (the uploader's choice counts too)
    share(&s, &bob, true);
    assert_eq!((ids(&online(&s, &dave, "")), file_status(&s, &dave, rid)), (vec![rid], 200));
    share(&s, &alice, false);
    assert_eq!((ids(&online(&s, &dave, "")), file_status(&s, &dave, rid)), (Vec::<i64>::new(), 404), "the uploader opted out");
    share(&s, &alice, true);
    assert_eq!(file_status(&s, &dave, rid), 200);

    // a hand upload stays private to its uploader, whatever it holds
    let (st, hand) = call_bytes("POST", &api("/api/v1/replays?title=mine&map=SCMP_009&players=Alice"), &alice.token, &replay(100));
    assert_eq!(st, 200, "{}", hand);
    let hid = hand["id"].as_i64().unwrap();
    assert_eq!((file_status(&s, &dave, hid), file_status(&s, &bob, hid), file_status(&s, &alice, hid), file_status(&s, &carol, hid)), (404, 404, 200, 200));
    assert_eq!(ids(&online(&s, &dave, "")), vec![rid], "not in the online list");
    assert_eq!(ids(&online(&s, &alice, "")), vec![rid], "not even in their own online list: it is not an online game");
    assert_eq!(ids(&call("GET", &api("/api/v1/replays"), Some(&alice.token), None).1).len(), 2, "but in their plain list");
    call("POST", &lob(&s, lobby, "leave"), Some(&alice.token), None);
    call("POST", &lob(&s, lobby, "leave"), Some(&bob.token), None);
}

fn lob(s: &Server, id: u64, what: &str) -> String {
    format!("{}/api/v1/lobbies/{}/{}", s.base, id, what)
}

/// Rows put in as a server before 0.8.1 kept them: an online game with its seated accounts and replay (no public_from
/// yet: the columns are taken out afterwards), by SQL.
fn seed_game(c: &rusqlite::Connection, key: &str, map: &str, seated: &[(i64, &str)], created: i64, minutes: i64, data: &PathBuf, hand: bool) -> i64 {
    let names: Vec<&str> = seated.iter().map(|x| x.1).collect();
    let title = format!("Game {}: {}", key, names.join(", "));
    let players = names.join(",");
    let game = if hand { None } else { Some(key.to_string()) };
    if !hand {
        c.execute("INSERT INTO games (game, name, map, started, ended, status) VALUES (?1, ?2, ?3, ?4, ?4, 'done')", params![key, format!("Game {}", key), map, created]).unwrap();
        let gid = c.last_insert_rowid();
        for (i, (uid, name)) in seated.iter().enumerate() {
            c.execute("INSERT INTO game_armies (game_id, army, user_id, name) VALUES (?1, ?2, ?3, ?4)", params![gid, i as i64 + 1, uid, name]).unwrap();
        }
    }
    c.execute(
        "INSERT INTO replays (user_id, title, map, players, size, sha256, created, game, beats) VALUES (?1, ?2, ?3, ?4, 100, ?5, ?6, ?7, ?8)",
        params![seated[0].0, title, map, players, format!("sha-{}", key), created, game, minutes * 600],
    )
    .unwrap();
    let id = c.last_insert_rowid();
    for (uid, _) in seated {
        c.execute("INSERT OR IGNORE INTO replay_access (replay_id, user_id) VALUES (?1, ?2)", params![id, uid]).unwrap();
    }
    std::fs::create_dir_all(data.join("replays")).unwrap();
    std::fs::write(data.join("replays").join(format!("{}.SCFAReplay", id)), replay(50)).unwrap();
    id
}

#[test]
fn the_replays_stored_before_become_public_72_hours_after_the_migration() {
    let s1 = start("replays1-old");
    let (alice, bob, dave, carol) = four(&s1);
    let t0 = sc64_server::db::now();
    let c = rusqlite::Connection::open(s1.data.join("sc64.db")).unwrap();
    let old_game = seed_game(&c, "g-old", "SCMP_009", &[(alice.id, "Alice"), (bob.id, "Bob")], t0 - 86400, 10, &s1.data, false);
    let old_hand = seed_game(&c, "h-old", "SCMP_010", &[(alice.id, "Alice")], t0 - 86400, 10, &s1.data, true);
    let opted = seed_game(&c, "g-optout", "SCMP_011", &[(alice.id, "Alice"), (bob.id, "Bob")], t0 - 3600, 10, &s1.data, false);
    // a database as 0.8.0 left it: no public_from, no share_replays
    c.execute_batch("ALTER TABLE replays DROP COLUMN public_from; ALTER TABLE users DROP COLUMN share_replays; ALTER TABLE games DROP COLUMN cheats;").unwrap();
    drop(c);

    // the new server's first start migrates it
    let s = start_in(s1.data.clone());
    let t1 = sc64_server::db::now();
    let c = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    let from = |id: i64| -> Option<i64> { c.query_row("SELECT public_from FROM replays WHERE id = ?1", params![id], |r| r.get(0)).unwrap() };
    let f = from(old_game).unwrap();
    assert!(f >= t0 + 72 * 3600 && f <= t1 + 72 * 3600 + 5, "public 72 hours after the migration: {} vs {}", f, t0 + 72 * 3600);
    assert_eq!(from(opted), Some(f), "the same moment for every old online game");
    assert_eq!(from(old_hand), None, "an old hand upload (no game) never becomes public");
    let (games, cheats): (i64, i64) = c.query_row("SELECT COUNT(*), SUM(cheats) FROM games", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(games > 0 && cheats == 0, "(0.9.9) the games of before had no cheats: {} of {}", cheats, games);
    let _ = carol;

    // before: private to its players; a stranger sees nothing, takes nothing
    assert_eq!(ids(&online(&s, &dave, "")), Vec::<i64>::new(), "before the 72 hours the old games are private");
    assert_eq!(file_status(&s, &dave, old_game), 404);
    assert_eq!(ids(&online(&s, &alice, "")).len(), 2, "its players see them");
    assert_eq!(file_status(&s, &bob, old_game), 200);
    // a moment before and at the time, by the library with the clock given
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    assert!(!db.replay_public_at(old_game, f - 1));
    assert!(db.replay_public_at(old_game, f));
    assert!(db.replay_public_at(old_game, f + 86400 * 400));
    // an opted-out player's old game stays private after the 72 hours
    drop(db);
    share(&s, &bob, false);
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    assert!(!db.replay_public_at(old_game, f + 86400 * 400), "opted out: private for good");
    assert!(!db.replay_public_at(opted, f + 86400 * 400));
    drop(db);
    share(&s, &bob, true);
    // after: the clock is the server's own, so the stored time is moved back by three days (and a bit) as a test's stand-in
    let c2 = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    c2.execute("UPDATE replays SET public_from = public_from - ?1 WHERE public_from IS NOT NULL", params![72 * 3600 + 10]).unwrap();
    assert_eq!(ids(&online(&s, &dave, "")).len(), 2, "after the 72 hours the old online games are public: {}", online(&s, &dave, ""));
    assert_eq!(file_status(&s, &dave, old_game), 200);
    share(&s, &bob, false);
    assert_eq!(ids(&online(&s, &dave, "")).len(), 0, "an opted-out player's old games stay private after the 72 hours");
    assert_eq!(file_status(&s, &dave, old_game), 404);
    share(&s, &bob, true);
    // the hand upload stays private for ever: here the row of a hand upload (no game key) has no public_from
    let hand = call_bytes("POST", &format!("{}/api/v1/replays?title=hand&map=SCMP_009&players=Alice", s.base), &alice.token, &replay(70)).1["id"].as_i64().unwrap();
    let hf: Option<i64> = c2.query_row("SELECT public_from FROM replays WHERE id = ?1", params![hand], |r| r.get(0)).unwrap();
    assert_eq!(hf, None, "a hand upload is never public");
    assert_eq!(file_status(&s, &dave, hand), 404);
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    assert!(!db.replay_public_at(hand, t1 + 86400 * 4000));
    // a second start does not move the time again
    drop(db);
    let before: Vec<Option<i64>> = [old_game, opted].iter().map(|i| from(*i)).collect();
    let _ = sc64_server::db::Db::open(&s.data).unwrap();
    let after: Vec<Option<i64>> = [old_game, opted].iter().map(|i| from(*i)).collect();
    assert_eq!(before, after, "the migration runs once");
    // and the rollback: a 0.8.0 server's statements still work on it (its columns are all there; the new ones are extra)
    assert!(c2.query_row("SELECT id, user_id, title, map, players, size, sha256, created, game, beats FROM replays LIMIT 1", [], |r| r.get::<_, i64>(0)).is_ok());
    c2.execute("INSERT INTO replays (user_id, title, map, players, size, sha256, created, game) VALUES (1, 't', 'm', 'p', 1, 'x', 1, NULL)", []).unwrap();
    c2.execute("INSERT INTO users (name, pass, created, invite) VALUES ('Zed', 'x', 1, NULL)", []).unwrap();
}

#[test]
fn the_old_game_seeded_with_a_hand_upload_has_no_time() {
    // (the same migration, the hand upload among old rows)
    let s1 = start("replays1-old-hand");
    let (alice, _bob, _dave, _carol) = four(&s1);
    let t0 = sc64_server::db::now();
    let c = rusqlite::Connection::open(s1.data.join("sc64.db")).unwrap();
    let hand = seed_game(&c, "h1", "SCMP_010", &[(alice.id, "Alice")], t0 - 86400, 10, &s1.data, true);
    c.execute_batch("ALTER TABLE replays DROP COLUMN public_from; ALTER TABLE users DROP COLUMN share_replays;").unwrap();
    drop(c);
    let s = start_in(s1.data.clone());
    let c = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    let f: Option<i64> = c.query_row("SELECT public_from FROM replays WHERE id = ?1", params![hand], |r| r.get(0)).unwrap();
    assert_eq!(f, None, "an old hand upload stays private");
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    assert!(!db.replay_public_at(hand, t0 + 86400 * 4000));
}

#[test]
fn the_settings_and_their_limits() {
    let s = start("replays1-settings");
    let api = |p: &str| format!("{}{}", s.base, p);
    let (alice, bob, _dave, _carol) = four(&s);
    assert_eq!(call("GET", &api("/api/v1/me/settings"), None, None).0, 401, "signed in only");
    assert_eq!(call("PUT", &api("/api/v1/me/settings"), None, Some(json!({"share_replays": false}))).0, 401);
    let (st, v) = call("GET", &api("/api/v1/me/settings"), Some(&alice.token), None);
    assert_eq!((st, v["share_replays"].as_bool()), (200, Some(true)), "on by default");
    share(&s, &alice, false);
    assert_eq!(call("GET", &api("/api/v1/me/settings"), Some(&alice.token), None).1["share_replays"].as_bool(), Some(false));
    assert_eq!(call("GET", &api("/api/v1/me/settings"), Some(&bob.token), None).1["share_replays"].as_bool(), Some(true), "each account its own");
    let (st, v) = call("POST", &api("/api/v1/me/settings"), Some(&alice.token), Some(json!({"share_replays": true})));
    assert_eq!((st, v["share_replays"].as_bool()), (200, Some(true)), "POST works too, for a client with no PUT");
    assert_eq!(call("PUT", &api("/api/v1/me/settings"), Some(&alice.token), Some(json!({"share": 1}))).0, 422, "a body without the field is refused");
    assert_eq!(call("GET", &api("/api/v1/me/settings"), Some(&alice.token), None).1["share_replays"].as_bool(), Some(true), "nothing changed by it");
    // the limits: 20 changes in ten minutes (4 used), 120 reads
    let mut refused_at = 0;
    for i in 0..30 {
        let (st, _) = call("PUT", &api("/api/v1/me/settings"), Some(&alice.token), Some(json!({"share_replays": i % 2 == 0})));
        if st == 429 {
            refused_at = i;
            break;
        }
    }
    assert!(refused_at > 10 && refused_at < 20, "the 21st change in ten minutes is refused: refused at {}", refused_at);
    assert_eq!(call("PUT", &api("/api/v1/me/settings"), Some(&bob.token), Some(json!({"share_replays": false}))).0, 200, "another account is not held by it");
    let mut read_refused = 0;
    for i in 0..130 {
        if call("GET", &api("/api/v1/me/settings"), Some(&bob.token), None).0 == 429 {
            read_refused = i;
            break;
        }
    }
    assert!(read_refused > 100 && read_refused < 125, "reads are limited too: refused at {}", read_refused);
}

#[test]
fn the_online_list_searched_dated_and_paged() {
    let s = start("replays1-list");
    let api = |p: &str| format!("{}{}", s.base, p);
    let (alice, bob, dave, carol) = four(&s);
    let t0 = sc64_server::db::now();
    let c = rusqlite::Connection::open(s.data.join("sc64.db")).unwrap();
    // seven online games, newest last: on three maps, Alice in all, Bob in the odd ones; one game of Bob's with a player who opted out
    let mut made = Vec::new();
    for i in 0..7i64 {
        let map = ["SCMP_009", "Seton", "Crater"][(i % 3) as usize];
        let seated: Vec<(i64, &str)> = if i % 2 == 0 { vec![(alice.id, "Alice"), (bob.id, "Bob")] } else { vec![(alice.id, "Alice")] };
        let id = seed_game(&c, &format!("k{}", i), map, &seated, t0 - 86400 * (7 - i), 5 + i, &s.data, false);
        c.execute("UPDATE replays SET public_from = created WHERE id = ?1", params![id]).unwrap();
        made.push(id);
    }
    // (a replay older than the others and one with the days apart for the date filter are the same rows)
    // newest first, paged by 3
    let p1 = online(&s, &dave, "&limit=3");
    assert_eq!((ids(&p1), p1["more"].as_bool()), (vec![made[6], made[5], made[4]], Some(true)), "{}", p1);
    let p2 = online(&s, &dave, "&limit=3&offset=3");
    assert_eq!((ids(&p2), p2["more"].as_bool()), (vec![made[3], made[2], made[1]], Some(true)));
    let p3 = online(&s, &dave, "&limit=3&offset=6");
    assert_eq!((ids(&p3), p3["more"].as_bool()), (vec![made[0]], Some(false)), "the last page says there is no more");
    assert_eq!(ids(&online(&s, &dave, "&limit=3&offset=70")), Vec::<i64>::new());
    // by map, player and words
    assert_eq!(ids(&online(&s, &dave, "&map=Seton")), vec![made[4], made[1]]);
    assert_eq!(ids(&online(&s, &dave, "&player=Bob")), vec![made[6], made[4], made[2], made[0]], "a player's name");
    assert_eq!(ids(&online(&s, &dave, "&q=k5")), vec![made[5]], "words search the title, players and map");
    assert_eq!(ids(&online(&s, &dave, "&q=nothing-like-it")), Vec::<i64>::new());
    assert_eq!(ids(&online(&s, &dave, "&q=crater&min_minutes=9")), vec![made[5]], "words, and a minimum length");
    // by date: created t0-86400*(7-i): game 3 is 4 days back
    let day = |d: i64| t0 - 86400 * d;
    assert_eq!(ids(&online(&s, &dave, &format!("&since={}&until={}", day(5) - 10, day(3) - 10))), vec![made[3], made[2]], "between two dates");
    assert_eq!(ids(&online(&s, &dave, &format!("&since={}", day(2) - 10))), vec![made[6], made[5]], "from a date");
    assert_eq!(ids(&online(&s, &dave, &format!("&until={}", day(6) - 10))), vec![made[0]], "until a date");
    // Bob opts out: his games leave the stranger's list (4 of the 7) and the paging closes up
    share(&s, &bob, false);
    assert_eq!(ids(&online(&s, &dave, "")), vec![made[5], made[3], made[1]]);
    assert_eq!(ids(&online(&s, &dave, "&limit=2&offset=2")), vec![made[1]]);
    assert_eq!(ids(&online(&s, &bob, "")).len(), 7, "his own list is whole");
    assert_eq!(ids(&online(&s, &carol, "")).len(), 7, "an admin's too");
    // the plain list is unchanged: only a player's own; no scope, no paging fields beyond more
    assert_eq!(ids(&call("GET", &api("/api/v1/replays"), Some(&dave.token), None).1).len(), 0);
    let (_, plain) = call("GET", &api("/api/v1/replays?limit=2"), Some(&alice.token), None);
    assert_eq!((ids(&plain), plain["more"].as_bool()), (vec![made[6], made[5]], Some(true)), "newest first by id, as before");
    // not signed in: an empty list, not an error
    assert_eq!(call("GET", &api("/api/v1/replays?scope=online"), None, None), (200, json!({"replays": []})));
}
