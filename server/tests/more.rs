// Server 0.4.0 end to end on this PC (plain HTTP on 127.0.0.1, a scratch data folder): an online game recorded at its
// launch and settled from its players' reports (the ratings, the match history, the player pages), a live replay
// behind its delay, the replay vault's search, the map vault and its admin, reports, mutes, bans, the notice before
// maintenance, the status page and the relay's ping.
use serde_json::{json, Value};
use std::io::Read;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::time::Duration;

struct Server {
    base: String,
    relay: SocketAddr,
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
            let cfg = sc64_server::Config { data: d, http: "127.0.0.1:0".parse().unwrap(), relay: "127.0.0.1:0".parse().unwrap(), plain: true, live_delay: Some(Duration::from_secs(1)) };
            let r = sc64_server::start(cfg).await.unwrap();
            tx.send((r.http, r.relay)).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let (http, relay) = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    Server { base: format!("http://{}", http), relay, data }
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

/// (bytes, the x-live-total and x-live-ended headers)
fn get_bytes(url: &str, token: &str) -> (Vec<u8>, String, String) {
    let r = ureq::get(url).set("Authorization", &format!("Bearer {}", token)).call().unwrap();
    let (total, ended) = (r.header("x-live-total").unwrap_or("").to_string(), r.header("x-live-ended").unwrap_or("").to_string());
    let mut out = Vec::new();
    r.into_reader().read_to_end(&mut out).unwrap();
    (out, total, ended)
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
    for blob in [vec![4u8, 5], vec![4u8, 5]] {
        d.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        d.extend_from_slice(&blob);
    }
    d.push(0); // (no sources)
    d.push(0); // cheats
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

/// A zip of `files` (stored), as the launcher's tar.exe makes one
fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut d = Vec::new();
    let mut dir = Vec::new();
    for (n, body) in files {
        let off = d.len() as u32;
        d.extend_from_slice(b"PK\x03\x04");
        d.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        d.extend_from_slice(&(body.len() as u32).to_le_bytes());
        d.extend_from_slice(&(body.len() as u32).to_le_bytes());
        d.extend_from_slice(&(n.len() as u16).to_le_bytes());
        d.extend_from_slice(&[0, 0]);
        d.extend_from_slice(n.as_bytes());
        d.extend_from_slice(body);
        dir.extend_from_slice(b"PK\x01\x02");
        dir.extend_from_slice(&[0u8; 24]);
        dir.extend_from_slice(&(n.len() as u16).to_le_bytes());
        dir.extend_from_slice(&[0u8; 12]);
        dir.extend_from_slice(&off.to_le_bytes());
        dir.extend_from_slice(n.as_bytes());
    }
    let at = d.len() as u32;
    d.extend_from_slice(&dir);
    d.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    d.extend_from_slice(&(files.len() as u16).to_le_bytes());
    d.extend_from_slice(&(files.len() as u16).to_le_bytes());
    d.extend_from_slice(&(dir.len() as u32).to_le_bytes());
    d.extend_from_slice(&at.to_le_bytes());
    d.extend_from_slice(&[0, 0]);
    d
}

#[test]
fn ratings_history_live_vault_moderation() {
    let s = start("more");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(4, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        (v["token"].as_str().unwrap().to_string(), v["user"]["id"].as_i64().unwrap())
    };
    let ((alice, alice_id), (bob, bob_id), (carol, _), (dave, _)) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"), signup(3, "Dave"));
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin("Carol", true));
    let lob = |id: u64, what: &str| api(&format!("/api/v1/lobbies/{}/{}", id, what));

    // --- a 1v1: launched, recorded, both players report Alice's win: rated ---
    let one_v_one = |host: &str, guest: &str, slots: Value| -> (u64, String) {
        let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(host), Some(json!({"name": "Duel", "map": "SCMP_009", "max_players": 2, "version": "v", "mode": 2,
            "setup": { "options": {}, "mods": [], "slots": slots }})));
        assert_eq!(st, 200, "{}", made);
        let id = made["lobby"]["id"].as_u64().unwrap();
        if !guest.is_empty() {
            let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(guest), Some(json!({"id": id, "client": 2, "version": "v", "faction": 2})));
            assert_eq!(st, 200, "{}", j);
            call("POST", &lob(id, "me"), Some(guest), Some(json!({"ready": true})));
        }
        let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(host), None);
        assert_eq!(ev["lobby"]["members"][0]["rating"].as_i64(), Some(ev["lobby"]["members"][0]["rating"].as_i64().unwrap_or(-1)), "members carry their rating");
        let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
        let (st, v) = call("POST", &lob(id, "launch"), Some(host), Some(json!({"rev": rev})));
        assert_eq!(st, 200, "{}", v);
        assert_eq!(call("POST", &lob(id, "launched"), Some(host), None).0, 200);
        (id, ev["lobby"]["game"].as_str().unwrap().to_string())
    };
    let (duel, game) = one_v_one(&alice, &bob, json!([{ "kind": "human", "faction": 1, "team": 0 }, { "kind": "open" }]));
    // (0.7.3) a game is seen by its players (and the admins), not by everyone
    let (_, none) = call("GET", &api("/api/v1/games"), Some(&dave), None);
    assert_eq!(none["games"].as_array().unwrap().len(), 0, "a stranger sees none of their games: {}", none);
    let (_, admin_view) = call("GET", &api("/api/v1/games"), Some(&carol), None);
    assert_eq!(admin_view["games"].as_array().unwrap().len(), 1, "an admin sees every game");
    let (_, games) = call("GET", &api("/api/v1/games"), Some(&alice), None);
    let g = &games["games"][0];
    assert_eq!((g["status"].as_str(), g["armies"].as_array().unwrap().len()), (Some("playing"), 2));
    assert_eq!((g["armies"][0]["user"].as_i64(), g["armies"][1]["user"].as_i64()), (Some(alice_id), Some(bob_id)));

    // the live replay: a player's file as it grows, a watcher a second behind
    let rep = replay(3);
    let (st, v) = call_bytes("POST", &api(&format!("/api/v1/live/{}?offset=0", game)), &alice, &rep[..60]);
    assert_eq!((st, v["have"].as_u64()), (200, Some(60)), "{}", v);
    let (st, _) = call_bytes("POST", &api(&format!("/api/v1/live/{}?offset=0", game)), &dave, &rep);
    assert_eq!(st, 403, "only its players send it");
    let (_, live) = call("GET", &api("/api/v1/live"), Some(&dave), None);
    assert_eq!((live["live"][0]["game"].as_str(), live["live"][0]["watchable"].as_bool()), (Some(game.as_str()), Some(false)));
    std::thread::sleep(Duration::from_millis(1100));
    // (0.9.2, [headorder]: 60 bytes are not its whole head: nothing a watcher could open, so nothing is given yet)
    let head = sc64_replay::header(&rep).unwrap().stream_offset;
    assert!(60 < head && head < rep.len());
    let (bytes, total, ended) = get_bytes(&api(&format!("/api/v1/live/{}?from=0", game)), &dave);
    assert_eq!((bytes.as_slice(), total.as_str(), ended.as_str()), (&rep[..0], "0", "0"));
    let (_, live) = call("GET", &api("/api/v1/live"), Some(&dave), None);
    assert_eq!(live["live"][0]["watchable"].as_bool(), Some(false));
    call_bytes("POST", &api(&format!("/api/v1/live/{}?offset=60", game)), &alice, &rep[60..head]);
    std::thread::sleep(Duration::from_millis(1100));
    let (bytes, total, ended) = get_bytes(&api(&format!("/api/v1/live/{}?from=0", game)), &dave);
    assert_eq!((bytes.as_slice(), total, ended.as_str()), (&rep[..head], head.to_string(), "0"));
    let (_, live) = call("GET", &api("/api/v1/live"), Some(&dave), None);
    assert_eq!(live["live"][0]["watchable"].as_bool(), Some(true));
    call_bytes("POST", &api(&format!("/api/v1/live/{}?offset={}&end=1", game, head)), &alice, &rep[head..]);
    std::thread::sleep(Duration::from_millis(1100));
    let (bytes, _, ended) = get_bytes(&api(&format!("/api/v1/live/{}?from={}", game, head)), &dave);
    assert_eq!((bytes.as_slice(), ended.as_str()), (&rep[head..], "1"));

    // the result: one report waits for the other; a stranger's is refused
    let results = json!([{ "army": 2, "result": "defeat", "seq": 1, "name": "Bob" }, { "army": 1, "result": "victory", "seq": 2, "name": "Alice" }]);
    let (st, r) = call("POST", &api(&format!("/api/v1/games/{}/result", game)), Some(&bob), Some(json!({"results": results, "beats": 3000})));
    assert_eq!((st, r["status"].as_str()), (200, Some("playing")), "{}", r);
    assert_eq!(call("POST", &api(&format!("/api/v1/games/{}/result", game)), Some(&dave), Some(json!({"results": results}))).0, 403);
    let (_, r) = call("POST", &api(&format!("/api/v1/games/{}/result", game)), Some(&alice), Some(json!({"results": results, "beats": 3001})));
    assert_eq!((r["status"].as_str(), r["rated"].as_bool()), (Some("done"), Some(true)), "{}", r);
    let (_, pa) = call("GET", &api("/api/v1/players/Alice"), Some(&bob), None);
    let (_, pb) = call("GET", &api("/api/v1/players/Bob"), Some(&bob), None);
    assert!(pa["rating"].as_i64().unwrap() > 0 && pb["rating"].as_i64().unwrap() < 0, "{} {}", pa["rating"], pb["rating"]);
    assert_eq!((pa["games"].as_i64(), pa["wins"].as_i64(), pb["losses"].as_i64(), pa["rated"].as_i64()), (Some(1), Some(1), Some(1), Some(1)));
    assert_eq!(pa["recent"][0]["armies"][0]["after"].as_i64(), pa["rating"].as_i64());
    assert_eq!(pa["recent"][0]["armies"][0]["before"].as_i64(), Some(0));
    assert!(pa.get("banned").is_none(), "what only admins see isn't sent to others");
    let (_, board) = call("GET", &api("/api/v1/players"), Some(&dave), None);
    let names: Vec<&str> = board["players"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["Alice", "Bob"], "the rated players, best first");
    let (_, found) = call("GET", &api("/api/v1/players?q=da"), Some(&dave), None);
    assert_eq!(found["players"][0]["name"].as_str(), Some("Dave"), "a name searched");

    // its replay in the vault: linked to the game, its length known, found by the search
    let (st, up) = call_bytes("POST", &api(&format!("/api/v1/replays?game={}", game)), &alice, &replay(9000));
    assert_eq!(st, 200, "{}", up);
    // (0.7.3) found by the game's players (Bob didn't send it: he sees it as its player), not by a stranger
    let (_, found) = call("GET", &api("/api/v1/replays?player=Bob"), Some(&bob), None);
    assert_eq!((found["replays"][0]["minutes"].as_f64(), found["replays"][0]["rated"].as_bool()), (Some(15.0), Some(true)), "{}", found);
    assert_eq!(call("GET", &api("/api/v1/replays?player=Dave"), Some(&bob), None).1["replays"].as_array().unwrap().len(), 0);
    assert_eq!(call("GET", &api("/api/v1/replays?min_minutes=20"), Some(&bob), None).1["replays"].as_array().unwrap().len(), 0);
    assert_eq!(call("GET", &api("/api/v1/replays?map=SCMP_009&days=1"), Some(&bob), None).1["replays"].as_array().unwrap().len(), 1);
    for q in ["", "?player=Bob", "?map=SCMP_009&days=1", "?q=Duel"] {
        assert_eq!(call("GET", &api(&format!("/api/v1/replays{}", q)), Some(&dave), None).1["replays"].as_array().unwrap().len(), 0, "a stranger, {}", q);
    }
    let rid = up["id"].as_i64().unwrap();
    assert_eq!(call("GET", &api(&format!("/api/v1/replays/{}/file", rid)), Some(&dave), None).0, 200, "(0.8.1) an online game's replay is public: a stranger gets the file");
    assert_eq!(call("GET", &api(&format!("/api/v1/replays/{}/file", rid)), Some(&bob), None).0, 200, "a player of the game does");
    assert_eq!(call("GET", &api(&format!("/api/v1/replays/{}/file", rid)), Some(&carol), None).0, 200, "an admin does");
    assert_eq!(call("GET", &api("/api/v1/replays"), Some(&carol), None).1["replays"].as_array().unwrap().len(), 1, "an admin sees every replay");
    assert_eq!(call("GET", &api("/api/v1/players/Bob"), Some(&alice), None).1["recent"][0]["replay"], up["id"]);
    let (_, pd) = call("GET", &api("/api/v1/players/Bob"), Some(&dave), None);
    assert_eq!((pd["recent"].as_array().unwrap().len(), pd["games"].as_i64()), (0, Some(1)), "no games together; the record's totals stay: {}", pd);
    call("POST", &lob(duel, "leave"), Some(&alice), None);
    call("POST", &lob(duel, "leave"), Some(&bob), None);

    // a game with an AI: recorded and settled, never rated
    let (ai_lobby, ai_game) = one_v_one(&dave, "", json!([{ "kind": "human", "faction": 1, "team": 1 }, { "kind": "ai", "ai": "reforged", "faction": 3, "team": 2 }]));
    let (_, r) = call("POST", &api(&format!("/api/v1/games/{}/result", ai_game)), Some(&dave),
                      Some(json!({"results": [{ "army": 2, "result": "defeat", "seq": 1 }, { "army": 1, "result": "victory", "seq": 2 }], "beats": 5000})));
    assert_eq!((r["status"].as_str(), r["rated"].as_bool(), r["why"].as_str()), (Some("done"), Some(false), Some("An AI played.")));
    call("POST", &lob(ai_lobby, "leave"), Some(&dave), None);

    // (0.7.3) the match history: each player's own games; with ?player=, the games both played in
    let count = |token: Option<&str>, q: &str| -> usize {
        let (st, v) = call("GET", &api(&format!("/api/v1/games{}", q)), token, None);
        assert_eq!(st, 200, "{} {}", q, v);
        v["games"].as_array().unwrap().len()
    };
    assert_eq!(count(Some(&dave), ""), 1, "Dave's own game");
    assert_eq!(count(Some(&dave), "?player=Dave"), 1, "his own name: all his games");
    assert_eq!(count(Some(&dave), "?player=Alice"), 0, "none together");
    assert_eq!(count(Some(&alice), "?player=Bob"), 1, "the duel, together");
    assert_eq!(count(Some(&bob), "?player=Dave"), 0);
    assert_eq!(count(Some(&carol), ""), 2, "an admin: every game");
    assert_eq!(count(Some(&carol), "?player=Dave"), 1, "an admin: Dave's");
    assert_eq!(count(None, ""), 0, "no sign-in: an empty list, not an error");
    assert_eq!(call("GET", &api("/api/v1/players/Dave"), Some(&dave), None).1["recent"].as_array().unwrap().len(), 1, "his own page: his games");
    assert_eq!(call("GET", &api("/api/v1/players/Dave"), Some(&alice), None).1["recent"].as_array().unwrap().len(), 0);
    assert_eq!(call("GET", &api("/api/v1/players/Dave"), Some(&carol), None).1["recent"].as_array().unwrap().len(), 1, "an admin sees his games");

    // --- the map vault: waits for an admin; the original game's maps refused ---
    std::fs::write(s.data.join("vault_uploads_open"), "").unwrap();   // (0.7.7: players' uploads are a switch, off by default)
    let map = zip(&[("Test Fields/", b""), ("Test Fields/Test Fields.scmap", b"map bytes"), ("Test Fields/Test Fields_scenario.lua", b"ScenarioInfo = {}")]);
    let up = |token: &str, folder: &str, permission: &str, note: &str, body: &[u8]| {
        call_bytes("POST", &api(&format!("/api/v1/maps?folder={}&name=Test%20Fields&author=Alice&players=2&size=5x5&permission={}&note={}&terms=1&rights=1", folder.replace(' ', "%20"), permission, note)), token, body)
    };
    assert_eq!(up(&alice, "SCMP_009", "author", "", &map).0, 400, "an original map");
    assert_eq!(up(&alice, "Test Fields", "allowed", "", &map).0, 400, "leave given, but not said where");
    assert_eq!(up(&alice, "Test Fields", "author", "", b"PK\x03\x04 not a zip").0, 400);
    let (st, m) = up(&alice, "Test Fields", "author", "", &map);
    assert_eq!((st, m["status"].as_str()), (200, Some("pending")), "{}", m);
    let map_id = m["id"].as_i64().unwrap();
    assert_eq!(up(&alice, "Test Fields", "author", "", &map).0, 400, "the same map twice");
    assert_eq!(call("GET", &api("/api/v1/maps"), Some(&bob), None).1["maps"].as_array().unwrap().len(), 0, "not shown before an admin approves it");
    assert_eq!(call("GET", &api("/api/v1/maps"), Some(&alice), None).1["maps"][0]["status"].as_str(), Some("pending"), "its uploader sees it waiting");
    assert_eq!(call("POST", &api(&format!("/api/v1/admin/maps/{}", map_id)), Some(&bob), Some(json!({"status": "approved"}))).0, 403);
    assert_eq!(call("POST", &api(&format!("/api/v1/admin/maps/{}", map_id)), Some(&carol), Some(json!({"status": "approved"}))).0, 200);
    let (_, list) = call("GET", &api("/api/v1/maps?q=fields"), Some(&bob), None);
    assert_eq!((list["maps"][0]["folder"].as_str(), list["maps"][0]["permission"].as_str()), (Some("Test Fields"), Some("author")));
    let file = ureq::get(&api(&format!("/api/v1/maps/{}/file", map_id))).set("Authorization", &format!("Bearer {}", bob)).call().unwrap();
    let mut got = Vec::new();
    file.into_reader().read_to_end(&mut got).unwrap();
    assert_eq!(got, map);
    assert_eq!(call_bytes("POST", &api(&format!("/api/v1/maps/{}/preview", map_id)), &bob, b"\x89PNG fake").0, 403, "only its uploader");
    assert_eq!(call_bytes("POST", &api(&format!("/api/v1/maps/{}/preview", map_id)), &alice, b"\x89PNG fake").0, 200);
    assert_eq!(call("GET", &api("/api/v1/maps"), Some(&bob), None).1["maps"][0]["downloads"].as_i64(), Some(1));

    // --- reports, mutes, bans ---
    let (st, rp) = call("POST", &api("/api/v1/reports"), Some(&bob), Some(json!({"name": "Dave", "reason": "said rude things"})));
    assert_eq!(st, 200, "{}", rp);
    assert_eq!(call("POST", &api("/api/v1/reports"), Some(&bob), Some(json!({"name": "Bob", "reason": "me"}))).0, 400);
    assert_eq!(call("GET", &api("/api/v1/admin/reports"), Some(&bob), None).0, 403);
    let (_, reps) = call("GET", &api("/api/v1/admin/reports"), Some(&carol), None);
    assert_eq!((reps["reports"][0]["by"].as_str(), reps["reports"][0]["about"].as_str()), (Some("Bob"), Some("Dave")));
    assert_eq!(call("POST", &api(&format!("/api/v1/admin/reports/{}/done", rp["id"])), Some(&carol), None).0, 200);
    assert_eq!(call("GET", &api("/api/v1/admin/reports"), Some(&carol), None).1["reports"].as_array().unwrap().len(), 0);

    let (_, chat_lobby) = call("POST", &api("/api/v1/lobbies"), Some(&bob), Some(json!({"name": "Chat", "map": "SCMP_009", "max_players": 2, "version": "v", "mode": 2})));
    let cl = chat_lobby["lobby"]["id"].as_u64().unwrap();
    assert_eq!(call("POST", &api("/api/v1/admin/mute"), Some(&carol), Some(json!({"name": "Bob", "hours": 2}))).0, 200);
    let (st, e) = call("POST", &lob(cl, "chat"), Some(&bob), Some(json!({"text": "hello"})));
    assert!(st == 403 && e["error"].as_str().unwrap().contains("muted for 2 more hours"), "{}", e);
    call("POST", &api("/api/v1/admin/mute"), Some(&carol), Some(json!({"name": "Bob", "hours": 0})));
    assert_eq!(call("POST", &lob(cl, "chat"), Some(&bob), Some(json!({"text": "hello"}))).0, 200);

    assert_eq!(call("POST", &api("/api/v1/admin/ban"), Some(&carol), Some(json!({"name": "Dave", "days": 2, "reason": "cheating"}))).0, 200);
    assert_eq!(call("GET", &api("/api/v1/me"), Some(&dave), None).0, 401, "signed out everywhere");
    let (st, e) = call("POST", &api("/api/v1/signin"), None, Some(json!({"name": "Dave", "password": "Dave-secret"})));
    assert!(st == 403 && e["error"].as_str().unwrap().contains("2 more days") && e["error"].as_str().unwrap().contains("cheating"), "{}", e);
    call("POST", &api("/api/v1/admin/unban"), Some(&carol), Some(json!({"name": "Dave"})));
    assert_eq!(call("POST", &api("/api/v1/signin"), None, Some(json!({"name": "Dave", "password": "Dave-secret"}))).0, 200);

    // --- the notice before maintenance: in /info, and said in every open lobby ---
    let (st, n) = call("POST", &api("/api/v1/admin/notice"), Some(&carol), Some(json!({"text": "A new server version", "minutes": 10})));
    assert_eq!(st, 200, "{}", n);
    let (_, info) = call("GET", &api("/api/v1/info"), None, None);
    assert!(info["notice"]["line"].as_str().unwrap().starts_with("Server maintenance in 10 minutes"), "{}", info);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", cl)), Some(&bob), None);
    assert!(ev["events"].as_array().unwrap().iter().any(|e| e["kind"] == "notice"), "{}", ev);
    call("POST", &api("/api/v1/admin/notice"), Some(&carol), Some(json!({"clear": true})));
    assert!(call("GET", &api("/api/v1/info"), None, None).1["notice"].is_null());

    // --- the status page, with no sign-in ---
    let (st, status) = call("GET", &api("/api/v1/status"), None, None);
    assert_eq!(st, 200);
    assert!(status["online"].as_i64().unwrap() >= 3 && status["counts"]["games"].as_i64() == Some(2) && status["lobbies"].as_i64() == Some(1), "{}", status);
    let page = ureq::get(&api("/status")).call().unwrap().into_string().unwrap();
    assert!(page.contains("Players online") && page.contains("Supreme Commander Reforged"));

    // --- the relay's ping, for the launcher's connection test ---
    let u = UdpSocket::bind("127.0.0.1:0").unwrap();
    u.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    u.send_to(b"S6\x05nonce-12", s.relay).unwrap();
    let mut buf = [0u8; 64];
    let (n, _) = u.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"S6\x06nonce-12");

    // the admin commands' own view of the games
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    assert_eq!(db.games(None, 10).len(), 2);
    let _ = std::fs::remove_dir_all(&s.data);
}

/// A game settled once its players have gone: a lone complete report after the wait, nothing reported at all
#[test]
fn games_settled_by_the_sweep() {
    let s = start("sweep");
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    let codes = db.make_invites(2, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let mut ids = Vec::new();
    for (i, n) in ["Erin", "Frank"].iter().enumerate() {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": n, "password": "a-good-secret"})));
        ids.push(v["user"]["id"].as_i64().unwrap());
    }
    use sc64_server::records::Army;
    let armies = |a: i64, b: i64| vec![Army { army: 1, user_id: Some(a), name: "Erin".into(), ai: String::new(), team: 0, faction: 1 },
                                       Army { army: 2, user_id: Some(b), name: "Frank".into(), ai: String::new(), team: 0, faction: 2 }];
    let one = db.game_start("g-one", "One", "SCMP_009", &armies(ids[0], ids[1]), 0, false, false).unwrap();
    let none = db.game_start("g-none", "None", "SCMP_009", &armies(ids[0], ids[1]), 0, false, false).unwrap();
    assert!(db.game_start("g-one", "One", "SCMP_009", &armies(ids[0], ids[1]), 0, false, false).is_none(), "a second launched changes nothing");
    db.add_game_report(one, ids[0], &json!([{ "army": 1, "result": "victory", "seq": 2 }, { "army": 2, "result": "defeat", "seq": 1 }]), 4000);
    assert!(sc64_server::games::settle(&db, one, false, false).is_none(), "waits for the other player's");
    let line = sc64_server::games::settle(&db, one, true, false).unwrap();
    assert!(line.contains("not rated: Only one player's launcher reported the result."), "{}", line);
    // (0.9.9) a game with cheats: both players' launchers agree on its end, and it is not rated all the same
    let cheats = db.game_start("g-cheats", "Cheats", "SCMP_009", &armies(ids[0], ids[1]), 0, false, true).unwrap();
    let before = (db.rating(ids[0]).0.shown(), db.rating(ids[1]).0.shown());
    let won = json!([{ "army": 1, "result": "victory", "seq": 2 }, { "army": 2, "result": "defeat", "seq": 1 }]);
    db.add_game_report(cheats, ids[0], &won, 4000);
    db.add_game_report(cheats, ids[1], &won, 4000);
    let line = sc64_server::games::settle(&db, cheats, false, false).unwrap();
    assert!(line.contains("not rated: Cheats were on."), "{}", line);
    let g = db.game(cheats).unwrap();
    assert!(g.cheats && !g.rated && !db.game(one).unwrap().cheats);
    assert_eq!(before, (db.rating(ids[0]).0.shown(), db.rating(ids[1]).0.shown()));
    // (0.9.9, TODO 300) the same from a lobby that said nothing of cheats, when the battle's own recording says them
    let told = db.game_start("g-told", "Told", "SCMP_009", &armies(ids[0], ids[1]), 0, false, false).unwrap();
    assert!(db.game_had_cheats("g-told") && !db.game_had_cheats("g-told") && !db.game_had_cheats("no-such-game"));
    db.add_game_report(told, ids[0], &won, 4000);
    db.add_game_report(told, ids[1], &won, 4000);
    assert!(sc64_server::games::settle(&db, told, false, false).unwrap().contains("not rated: Cheats were on."));
    assert_eq!(before, (db.rating(ids[0]).0.shown(), db.rating(ids[1]).0.shown()));
    let running = std::collections::BTreeSet::from(["g-none".to_string()]);
    assert!(sc64_server::games::sweep(&db, &running).is_empty(), "a game still being played is left alone");
    assert!(sc64_server::games::settle(&db, none, false, true).unwrap().contains("no result"));
    assert_eq!(db.game(none).unwrap().status, "no result");
    let _ = std::fs::remove_dir_all(&s.data);
}
