// The server end to end on this PC (plain HTTP on 127.0.0.1, a scratch data folder): accounts and invites, open and
// locked lobbies, the lobby list, events, the relay, the replay vault and the update files.
use serde_json::{json, Value};
use std::io::Read;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant};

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

// (status, body) of a request; errors are answers too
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

fn token_of(v: &Value) -> String {
    v["token"].as_str().unwrap().to_string()
}

fn ticket_of(v: &Value) -> Vec<u8> {
    sc64_server::db::unhex(v["ticket"].as_str().unwrap()).unwrap()
}

fn relay_socket(server: &Server, ticket: &[u8]) -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut bind = b"S6\x01".to_vec();
    bind.extend_from_slice(ticket);
    s.send_to(&bind, server.relay).unwrap();
    let mut buf = [0u8; 64];
    let (n, _) = s.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"S6\x02", "bound");
    s
}

fn send_data(s: &UdpSocket, server: &Server, ticket: &[u8], to: i64, payload: &[u8]) {
    let mut p = b"S6\x03".to_vec();
    p.extend_from_slice(ticket);
    p.extend_from_slice(&(to as u32).to_le_bytes());
    p.extend_from_slice(payload);
    s.send_to(&p, server.relay).unwrap();
}

fn recv_from_relay(s: &UdpSocket) -> Option<(i64, Vec<u8>)> {
    let mut buf = [0u8; 2048];
    let (n, _) = s.recv_from(&mut buf).ok()?;
    if n < 7 || &buf[..3] != b"S6\x04" {
        return None;
    }
    Some((u32::from_le_bytes([buf[3], buf[4], buf[5], buf[6]]) as i64, buf[7..n].to_vec()))
}

#[test]
fn accounts_lobbies_relay_vault() {
    let s = start("main");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(4, "test");
    let api = |p: &str| format!("{}{}", s.base, p);

    // accounts: an invite each; a used invite, a taken name, a bad password refused
    let (st, info) = call("GET", &api("/api/v1/info"), None, None);
    assert_eq!((st, info["invite_only"].as_bool()), (200, Some(true)));
    assert_eq!(info["relay_port"].as_u64(), Some(s.relay.port() as u64));
    let (st, a) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[0], "name": "Alice", "password": "alice-secret"})));
    assert_eq!(st, 200, "{}", a);
    let alice = token_of(&a);
    let alice_id = a["user"]["id"].as_i64().unwrap();
    let (st, e) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[0], "name": "Mallory", "password": "mallory-secret"})));
    assert_eq!(st, 400);
    assert!(e["error"].as_str().unwrap().contains("used already"), "{}", e);
    let (st, e) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[1], "name": "alice", "password": "another-secret"})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("taken"), "names are told apart without case: {}", e);
    let (st, _) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[1], "name": "Bob", "password": "short"})));
    assert_eq!(st, 400, "a password under 8 characters");
    let (st, _) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": "NOPE-NOPE", "name": "Bob", "password": "bob-secret!"})));
    assert_eq!(st, 400, "an invite that doesn't exist");
    let (_, b) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[1].to_lowercase(), "name": "Bob", "password": "bob-secret!"})));
    let bob = token_of(&b);
    let (_, c) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[2], "name": "Carol", "password": "carol-secret"})));
    let carol = token_of(&c);
    let carol_id = c["user"]["id"].as_i64().unwrap();
    let (st, _) = call("POST", &api("/api/v1/signin"), None, Some(json!({"name": "Alice", "password": "wrong-password"})));
    assert_eq!(st, 401);
    let (st, again) = call("POST", &api("/api/v1/signin"), None, Some(json!({"name": "alice", "password": "alice-secret"})));
    assert_eq!((st, again["user"]["name"].as_str()), (200, Some("Alice")));
    let (st, _) = call("GET", &api("/api/v1/lobbies"), None, None);
    assert_eq!(st, 401, "the list needs a sign-in");
    let (st, _) = call("GET", &api("/api/v1/lobbies"), Some("not-a-token"), None);
    assert_eq!(st, 401);

    // an open lobby: in the list, joined from it
    let (st, open) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Alice's game", "map": "SCMP_009", "max_players": 4, "version": "ui-16"})));
    assert_eq!(st, 200, "{}", open);
    let open_id = open["lobby"]["id"].as_u64().unwrap();
    assert_eq!(open["lobby"]["locked"].as_bool(), Some(false));
    assert_eq!(open["lobby"]["code"].as_str().unwrap().len(), 6);
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&bob), None);
    let listed = list["lobbies"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0]["name"].as_str(), listed[0]["host"].as_str(), listed[0]["players"].as_u64()), (Some("Alice's game"), Some("Alice"), Some(1)));
    assert!(listed[0].get("code").is_none(), "the list never shows codes");
    let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&bob), Some(json!({"id": open_id})));
    assert_eq!(st, 200, "{}", j);
    assert_eq!(j["lobby"]["members"].as_array().unwrap().len(), 2);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", open_id)), Some(&alice), None);
    let kinds: Vec<String> = ev["events"].as_array().unwrap().iter().map(|e| format!("{} {}", e["kind"].as_str().unwrap(), e["user"]["name"].as_str().unwrap_or(""))).collect();
    assert_eq!(kinds, vec!["joined Alice", "joined Bob"]);
    let (st, _) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?wait=0", open_id)), Some(&carol), None);
    assert_eq!(st, 403, "events are for its members");

    // a long poll answers as soon as something happens
    let seq = ev["lobby"]["seq"].as_u64().unwrap();
    let url = api(&format!("/api/v1/lobbies/{}/events?after={}&wait=20", open_id, seq));
    let a2 = alice.clone();
    let waiting = std::thread::spawn(move || {
        let t = Instant::now();
        let (_, v) = call("GET", &url, Some(&a2), None);
        (t.elapsed(), v)
    });
    std::thread::sleep(Duration::from_millis(500));
    call("POST", &api(&format!("/api/v1/lobbies/{}/leave", open_id)), Some(&bob), None);
    let (took, v) = waiting.join().unwrap();
    assert!(took < Duration::from_secs(5), "the poll waited {:?}", took);
    assert_eq!(v["events"][0]["kind"].as_str(), Some("left"));

    // a locked lobby: never in the list; joined only by its code. Hosting it closes the host's first lobby.
    let (_, locked) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Private", "map": "SCMP_007", "locked": true, "max_players": 2})));
    let locked_id = locked["lobby"]["id"].as_u64().unwrap();
    let code = locked["lobby"]["code"].as_str().unwrap().to_string();
    let alice_ticket = ticket_of(&locked);
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&bob), None);
    assert_eq!(list["lobbies"].as_array().unwrap().len(), 0, "the first lobby closed, the locked one isn't listed: {}", list);
    let (st, e) = call("POST", &api("/api/v1/lobbies/join"), Some(&carol), Some(json!({"id": locked_id})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("locked"), "{}", e);
    let (st, _) = call("POST", &api("/api/v1/lobbies/join"), Some(&carol), Some(json!({"code": "ZZZZZZ"})));
    assert_eq!(st, 400, "a wrong code");
    let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&carol), Some(json!({"code": code.to_lowercase()})));
    assert_eq!(st, 200, "{}", j);
    let carol_ticket = ticket_of(&j);
    let (st, e) = call("POST", &api("/api/v1/lobbies/join"), Some(&bob), Some(json!({"code": code})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("full"), "two players at most: {}", e);

    // the relay: packets between the lobby's members only
    let ra = relay_socket(&s, &alice_ticket);
    let rc = relay_socket(&s, &carol_ticket);
    send_data(&ra, &s, &alice_ticket, carol_id, b"hello carol");
    assert_eq!(recv_from_relay(&rc), Some((alice_id, b"hello carol".to_vec())));
    send_data(&rc, &s, &carol_ticket, alice_id, b"hello alice");
    assert_eq!(recv_from_relay(&ra), Some((carol_id, b"hello alice".to_vec())));
    let mut forged = carol_ticket.clone();
    forged[0] ^= 0xff;
    send_data(&rc, &s, &forged, alice_id, b"forged");
    ra.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    assert_eq!(recv_from_relay(&ra), None, "an unknown ticket is dropped");
    send_data(&ra, &s, &alice_ticket, alice_id + 1000, b"nobody");
    send_data(&ra, &s, &alice_ticket, alice_id, b"myself");
    rc.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    assert_eq!(recv_from_relay(&rc), None, "nothing for members not in the lobby, nor to oneself");

    // the game starts: only the host says so
    let (st, _) = call("POST", &api(&format!("/api/v1/lobbies/{}/launched", locked_id)), Some(&carol), None);
    assert_eq!(st, 403);
    let (st, _) = call("POST", &api(&format!("/api/v1/lobbies/{}/launched", locked_id)), Some(&alice), None);
    assert_eq!(st, 200);
    let (_, me) = call("GET", &api("/api/v1/me"), Some(&carol), None);
    assert_eq!(me["lobby"]["in_game"].as_bool(), Some(true));

    // an online game's replay: one for the game, from its players only, the longest kept, named by the lobby
    let game = me["lobby"]["game"].as_str().unwrap().to_string();
    let mut short = b"Supreme Commander v1.50.3840\r\n\x00".to_vec();
    short.extend((0..2000u32).map(|i| (i % 249) as u8));
    let mut long = short.clone();
    long.extend((0..3000u32).map(|i| (i % 247) as u8));
    let (st, first) = call_bytes("POST", &api(&format!("/api/v1/replays?game={}", game)), &alice, &short);
    assert_eq!((st, first["new"].as_bool()), (200, Some(true)), "{}", first);
    let game_replay = first["id"].as_i64().unwrap();
    let (_, second) = call_bytes("POST", &api(&format!("/api/v1/replays?game={}", game)), &carol, &long);
    assert_eq!((second["id"].as_i64(), second["new"].as_bool()), (Some(game_replay), Some(true)), "the longer copy takes its place: {}", second);
    let (_, third) = call_bytes("POST", &api(&format!("/api/v1/replays?game={}", game)), &alice, &short[..1500]);
    assert_eq!((third["id"].as_i64(), third["new"].as_bool()), (Some(game_replay), Some(false)), "a shorter one doesn't: {}", third);
    let (st, e) = call_bytes("POST", &api(&format!("/api/v1/replays?game={}", game)), &bob, &long[..4000]);
    assert!(st == 403 && e["error"].as_str().unwrap().contains("weren't in that game"), "{}", e);
    // (0.7.3) seen by the game's players only (Alice's copy was replaced by Carol's: she still sees it); a stranger
    // gets an empty list and no file
    let (_, list) = call("GET", &api("/api/v1/replays"), Some(&bob), None);
    assert_eq!(list["replays"].as_array().unwrap().len(), 0, "a stranger sees none of their replays: {}", list);
    assert_eq!(call("GET", &api(&format!("/api/v1/replays/{}/file", game_replay)), Some(&bob), None).0, 404);
    let (_, list) = call("GET", &api("/api/v1/replays"), Some(&alice), None);
    assert_eq!(list["replays"].as_array().unwrap().len(), 1);
    let g0 = &list["replays"][0];
    assert_eq!((g0["title"].as_str(), g0["map"].as_str(), g0["players"].as_str(), g0["uploader"].as_str(), g0["size"].as_u64()),
               (Some("Private: Alice, Carol"), Some("SCMP_007"), Some("Alice,Carol"), Some("Carol"), Some(long.len() as u64)));
    assert_eq!(get_bytes(&api(&format!("/api/v1/replays/{}/file", game_replay)), &alice), long);
    assert_eq!(get_bytes(&api(&format!("/api/v1/replays/{}/file", game_replay)), &carol), long);
    let (st, nobody) = call("GET", &api("/api/v1/replays"), None, None);
    assert_eq!((st, nobody["replays"].as_array().map(|a| a.len())), (200, Some(0)), "no sign-in: an empty list, not an error");

    // the vault: FA replays only; listed and fetched back
    let (st, _) = call_bytes("POST", &api("/api/v1/replays?title=x"), &alice, b"not a replay at all");
    assert_eq!(st, 400);
    let mut replay = b"Supreme Commander v1.50.3840\r\n\x00".to_vec();
    replay.extend((0..5000u32).map(|i| (i % 251) as u8));
    let (st, up) = call_bytes("POST", &api("/api/v1/replays?title=Alice%20vs%20Carol&map=SCMP_007&players=Alice,Carol"), &alice, &replay);
    assert_eq!(st, 200, "{}", up);
    let id = up["id"].as_i64().unwrap();
    // (0.7.3) a replay put in by hand: its uploader's only (the names in players= grant nothing); one who puts in the
    // same file sees it too
    let (_, list) = call("GET", &api("/api/v1/replays"), Some(&carol), None);
    assert_eq!(list["replays"].as_array().unwrap().len(), 1, "before Carol puts the same file in: only the game's: {}", list);
    let (_, again) = call_bytes("POST", &api("/api/v1/replays?title=again"), &carol, &replay);
    assert_eq!((again["id"].as_i64(), again["new"].as_bool()), (Some(id), Some(false)), "the same file once");
    let (_, list) = call("GET", &api("/api/v1/replays"), Some(&carol), None);
    let r0 = &list["replays"][0];
    assert_eq!((r0["title"].as_str(), r0["map"].as_str(), r0["uploader"].as_str()), (Some("Alice vs Carol"), Some("SCMP_007"), Some("Alice")));
    let back = get_bytes(&api(&format!("/api/v1/replays/{}/file", id)), &carol);
    assert_eq!(back, replay);
    let mut named = b"Supreme Commander v1.50.3840\r\n\x00".to_vec();
    named.extend((0..4000u32).map(|i| (i % 239) as u8));
    let (st, up2) = call_bytes("POST", &api("/api/v1/replays?title=Alice%20vs%20Bob&map=SCMP_009&players=Alice,Bob"), &alice, &named);
    assert_eq!(st, 200, "{}", up2);
    assert_eq!(call("GET", &api("/api/v1/replays?player=Bob"), Some(&bob), None).1["replays"].as_array().unwrap().len(), 0, "named in players=, not shared");
    assert_eq!(call("GET", &api(&format!("/api/v1/replays/{}/file", up2["id"].as_i64().unwrap())), Some(&bob), None).0, 404);
    assert_eq!(call("GET", &api("/api/v1/replays"), Some(&alice), None).1["replays"].as_array().unwrap().len(), 3, "the uploader sees all of hers");

    // the host leaves a game under way: the lobby stays for the player still in it, and the relay with it; it
    // closes with the last player
    call("POST", &api(&format!("/api/v1/lobbies/{}/leave", locked_id)), Some(&alice), None);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", locked_id)), Some(&carol), None);
    assert_eq!(ev["closed"].as_bool(), Some(false), "{}", ev);
    assert_eq!(ev["events"].as_array().unwrap().last().unwrap()["kind"].as_str(), Some("left"));
    assert_eq!(ev["lobby"]["members"].as_array().unwrap().len(), 1);
    call("POST", &api(&format!("/api/v1/lobbies/{}/leave", locked_id)), Some(&carol), None);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", locked_id)), Some(&carol), None);
    assert_eq!(ev["closed"].as_bool(), Some(true), "{}", ev);

    // before the game starts, the host leaving closes the lobby for everyone in it
    let (_, pre) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Closing", "map": "SCMP_009"})));
    let pre_id = pre["lobby"]["id"].as_u64().unwrap();
    call("POST", &api("/api/v1/lobbies/join"), Some(&carol), Some(json!({"id": pre_id})));
    call("POST", &api(&format!("/api/v1/lobbies/{}/leave", pre_id)), Some(&alice), None);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", pre_id)), Some(&carol), None);
    assert_eq!(ev["closed"].as_bool(), Some(true), "{}", ev);

    // the update files
    let files = s.data.join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("manifest.json"), r#"{"launcher": {"version": "0.2.0", "file": "SupCom64-0.2.0.exe"}}"#).unwrap();
    std::fs::write(files.join("SupCom64-0.2.0.exe"), b"installer bytes").unwrap();
    let (_, m) = call("GET", &api("/api/v1/updates"), None, None);
    assert_eq!(m["launcher"]["version"].as_str(), Some("0.2.0"));
    assert_eq!(get_bytes(&api("/files/SupCom64-0.2.0.exe"), ""), b"installer bytes");
    let (st, _) = call("GET", &api("/files/manifest.json"), None, None);
    assert_eq!(st, 404);
    let (st, _) = call("GET", &api("/files/..%2Fsc64.db"), None, None);
    assert_eq!(st, 404, "nothing outside the files folder");

    // bans sign the account out
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_banned("Bob", true));
    let (st, _) = call("GET", &api("/api/v1/me"), Some(&bob), None);
    assert_eq!(st, 401);
    let (st, e) = call("POST", &api("/api/v1/signin"), None, Some(json!({"name": "Bob", "password": "bob-secret!"})));
    assert!(st == 403 && e["error"].as_str().unwrap().contains("banned"), "{}", e);
    let _ = std::fs::remove_dir_all(&s.data);
}

// The launcher's lobby (task E, 2026-11-30): the setup on the server, changes by field, Ready, chat, Launch, a
// cancelled start, kicks, and the two kinds of lobby kept apart
#[test]
fn launcher_lobby() {
    let s = start("setup");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(4, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        (token_of(&v), v["user"]["id"].as_i64().unwrap())
    };
    let ((alice, alice_id), (bob, bob_id), (carol, carol_id), (dave, _)) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"), signup(3, "Dave"));
    let lob = |id: u64, what: &str| api(&format!("/api/v1/lobbies/{}/{}", id, what));

    // the host's Skirmish setup: Alice in start 1, an AI in 2, 3 and 4 open
    let skirmish = json!({ "options": { "UnitCap": "2000" }, "mods": [],
        "slots": [{ "kind": "human", "faction": 2, "team": 1, "color": 12 }, { "kind": "ai", "ai": "m28ai", "faction": 3, "team": 2, "color": 1 }, { "kind": "open" }, { "kind": "open" }] });
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Launcher lobby", "map": "SCMP_009", "max_players": 4, "version": "ui-30", "mode": 2, "setup": skirmish})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    let setup = &made["lobby"]["setup"];
    assert_eq!(setup["slots"].as_array().unwrap().len(), 4);
    assert_eq!((setup["slots"][0]["kind"].as_str(), setup["slots"][0]["user"].as_i64(), setup["slots"][1]["ai"].as_str()), (Some("player"), Some(alice_id), Some("m28ai")));
    assert_eq!(setup["options"]["UnitCap"].as_str(), Some("2000"));
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&bob), None);
    assert_eq!((list["lobbies"][0]["mode"].as_u64(), list["lobbies"][0]["max_players"].as_u64()), (Some(2), Some(4)));

    // an old launcher can't join it; a new one can't join an old lobby
    let (st, e) = call("POST", &api("/api/v1/lobbies/join"), Some(&bob), Some(json!({"id": id})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("update your launcher"), "{}", e);
    let (_, old) = call("POST", &api("/api/v1/lobbies"), Some(&dave), Some(json!({"name": "Old", "map": "SCMP_009"})));
    let (st, e) = call("POST", &api("/api/v1/lobbies/join"), Some(&bob), Some(json!({"id": old["lobby"]["id"], "client": 2})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("older launcher"), "{}", e);
    call("POST", &lob(old["lobby"]["id"].as_u64().unwrap(), "leave"), Some(&dave), None);

    // Bob joins: the first open start, his faction, a colour nobody has
    let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&bob), Some(json!({"id": id, "client": 2, "version": "ui-30", "faction": 4})));
    assert_eq!(st, 200, "{}", j);
    let slots = j["lobby"]["setup"]["slots"].as_array().unwrap().clone();
    assert_eq!((slots[2]["user"].as_i64(), slots[2]["faction"].as_u64()), (Some(bob_id), Some(4)));
    assert!(slots[2]["color"] != slots[0]["color"] && slots[2]["color"] != slots[1]["color"]);
    let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&carol), Some(json!({"code": made["lobby"]["code"], "client": 2, "version": "ui-29"})));
    assert_eq!(st, 200, "{}", j);
    assert_eq!(j["lobby"]["setup"]["slots"][3]["user"].as_i64(), Some(carol_id));

    // their own changes; the host's; and who may make which
    let (st, e) = call("POST", &lob(id, "setup"), Some(&bob), Some(json!({"options": {"UnitCap": "8000"}})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("Only the host"), "{}", e);
    let (st, _) = call("POST", &lob(id, "me"), Some(&bob), Some(json!({"faction": 1, })));
    assert_eq!(st, 200);
    let (st, e) = call("POST", &lob(id, "me"), Some(&bob), Some(json!({"color": slots[0]["color"]})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("colour"), "{}", e);
    let (st, e) = call("POST", &lob(id, "me"), Some(&dave), Some(json!({"ready": true})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("aren't in"), "{}", e);
    let (st, v) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({"slot": 2, "team": 1})));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(v["lobby"]["setup"]["slots"][1]["team"].as_u64(), Some(1));

    // Ready; a change by the host makes everyone un-Ready
    call("POST", &lob(id, "me"), Some(&bob), Some(json!({"ready": true})));
    call("POST", &lob(id, "me"), Some(&carol), Some(json!({"ready": true})));
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&bob), None);
    let ready: Vec<bool> = ev["lobby"]["members"].as_array().unwrap().iter().map(|m| m["ready"].as_bool().unwrap()).collect();
    assert_eq!(ready, vec![true, true, true], "the host is always Ready");
    let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
    call("POST", &lob(id, "setup"), Some(&alice), Some(json!({"options": {"UnitCap": "4000"}})));
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&bob), None);
    assert!(ev["lobby"]["members"].as_array().unwrap().iter().skip(1).all(|m| m["ready"].as_bool() == Some(false)));
    let new_rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
    assert!(new_rev > rev);

    // chat, with a limit
    let (st, _) = call("POST", &lob(id, "chat"), Some(&carol), Some(json!({"text": "  gl hf  "})));
    assert_eq!(st, 200);
    for _ in 0..4 {
        call("POST", &lob(id, "chat"), Some(&carol), Some(json!({"text": "spam"})));
    }
    let (st, _) = call("POST", &lob(id, "chat"), Some(&carol), Some(json!({"text": "more"})));
    assert_eq!(st, 400, "5 lines in 10 seconds at most");

    // Launch: refused for what's missing, a setup it didn't see, or by anyone but the host
    let (st, e) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": new_rev})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("Bob isn't Ready") && e["error"].as_str().unwrap().contains("Carol has game version ui-29"), "{}", e);
    call("POST", &lob(id, "me"), Some(&carol), Some(json!({"observe": true})));
    let (_, carol_was) = call("POST", &api("/api/v1/lobbies/join"), Some(&carol), Some(json!({"id": id, "client": 2, "version": "ui-29"})));
    assert_eq!(carol_was["lobby"]["setup"]["observers"][0].as_i64(), Some(carol_id), "joining again changes nothing");
    let (st, _) = call("POST", &lob(id, "kick"), Some(&bob), Some(json!({"user": carol_id})));
    assert_eq!(st, 400);
    let (st, v) = call("POST", &lob(id, "kick"), Some(&alice), Some(json!({"user": carol_id})));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(v["lobby"]["members"].as_array().unwrap().len(), 2);
    call("POST", &lob(id, "me"), Some(&bob), Some(json!({"ready": true})));
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&alice), None);
    let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
    let (st, e) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev - 1})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("changed"), "{}", e);
    let (st, _) = call("POST", &lob(id, "launch"), Some(&bob), Some(json!({"rev": rev})));
    assert_eq!(st, 400);
    let (st, v) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev})));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(v["lobby"]["starting"].as_bool(), Some(true));
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&dave), None);
    assert_eq!(list["lobbies"][0]["in_game"].as_bool(), Some(true), "a starting game is shown as under way");
    let (st, _) = call("POST", &lob(id, "me"), Some(&bob), Some(json!({"faction": 2})));
    assert_eq!(st, 400, "no changes while the games start");
    let (st, e) = call("POST", &api("/api/v1/lobbies/join"), Some(&dave), Some(json!({"id": id, "client": 2})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("started"), "{}", e);

    // a member's game can't start the battle: back to the lobby, un-Ready, told why
    let (st, _) = call("POST", &lob(id, "cancel"), Some(&bob), Some(json!({"why": "Bob doesn't have this map."})));
    assert_eq!(st, 200);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&alice), None);
    let last = ev["events"].as_array().unwrap().last().unwrap().clone();
    assert_eq!((last["kind"].as_str(), last["text"].as_str()), (Some("cancelled"), Some("Bob doesn't have this map.")));
    assert_eq!(ev["lobby"]["starting"].as_bool(), Some(false));
    let chats: Vec<&str> = ev["events"].as_array().unwrap().iter().filter(|e| e["kind"] == "chat").map(|e| e["text"].as_str().unwrap()).collect();
    assert_eq!(chats.first(), Some(&"gl hf"));

    // launched again; the host's game says the battle began; a player leaving now doesn't stop it
    call("POST", &lob(id, "me"), Some(&bob), Some(json!({"ready": true})));
    let rev = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&alice), None).1["lobby"]["setup"]["rev"].as_u64().unwrap();
    assert_eq!(call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev}))).0, 200);
    assert_eq!(call("POST", &lob(id, "launched"), Some(&alice), None).0, 200);
    let (_, me) = call("GET", &api("/api/v1/me"), Some(&bob), None);
    assert_eq!((me["lobby"]["in_game"].as_bool(), me["lobby"]["starting"].as_bool()), (Some(true), Some(false)));
    // (a player who leaves while games start cancels it: tested through a fresh lobby)
    let (_, l2) = call("POST", &api("/api/v1/lobbies"), Some(&dave), Some(json!({"name": "Second", "map": "SCMP_009", "max_players": 2, "version": "v", "mode": 2})));
    let id2 = l2["lobby"]["id"].as_u64().unwrap();
    call("POST", &api("/api/v1/lobbies/join"), Some(&carol), Some(json!({"id": id2, "client": 2, "version": "v"})));
    call("POST", &lob(id2, "me"), Some(&carol), Some(json!({"ready": true})));
    let rev2 = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id2)), Some(&dave), None).1["lobby"]["setup"]["rev"].as_u64().unwrap();
    assert_eq!(call("POST", &lob(id2, "launch"), Some(&dave), Some(json!({"rev": rev2}))).0, 200);
    call("POST", &lob(id2, "leave"), Some(&carol), None);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id2)), Some(&dave), None);
    assert_eq!((ev["lobby"]["starting"].as_bool(), ev["events"].as_array().unwrap().last().unwrap()["kind"].as_str()), (Some(false), Some("cancelled")));
    let _ = std::fs::remove_dir_all(&s.data);
}

// A saved online game resumed (task F, 2026-11-30): its seats kept for their players, taken by another when empty,
// nothing else changes; the save's bytes from the host to the members; the launch only with them on the server
#[test]
fn resumed_lobby() {
    let s = start("resume");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(3, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        (token_of(&v), v["user"]["id"].as_i64().unwrap())
    };
    let ((alice, alice_id), (bob, bob_id), (carol, carol_id)) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"));
    let lob = |id: u64, what: &str| api(&format!("/api/v1/lobbies/{}/{}", id, what));
    let mut save = b"Supreme Commander v1.50.3840\r\n\x00".to_vec();
    save.extend((0..4000u32).map(|i| (i % 251) as u8));
    let sha = sc64_server::db::hex(&<sha2::Sha256 as sha2::Digest>::digest(&save));
    let resume = json!({ "name": "Friday night, tick 1200", "sha256": sha, "bytes": save.len(), "map": "SCMP_009", "build": "ui-24",
        "options": { "UnitCap": "1000" }, "mods": [],
        "seats": [{ "spot": 1, "kind": "player", "user": alice_id, "name": "Alice", "faction": 1, "team": 1, "color": 12 },
                  { "spot": 2, "kind": "ai", "ai": "rush", "faction": 3, "team": 2, "color": 1 },
                  { "spot": 3, "kind": "player", "user": bob_id, "name": "Bob", "faction": 4, "team": 0, "color": 8 }] });
    let (st, e) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Resume", "map": "SCMP_009", "mode": 2, "version": "ui-24",
        "resume": { "map": "SCMP_009", "seats": [] }})));
    assert_eq!(st, 400, "a resume without its SHA-256 or seats: {}", e);
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Resume", "map": "SCMP_009", "mode": 2, "version": "ui-24", "resume": resume})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    let slots = made["lobby"]["setup"]["slots"].as_array().unwrap().clone();
    assert_eq!(slots.len(), 3, "the save's armies, no open starts");
    assert_eq!((slots[0]["user"].as_i64(), slots[0]["seat_of"].as_i64(), slots[2]["user"].as_i64(), slots[2]["seat_name"].as_str()),
               (Some(alice_id), Some(alice_id), None, Some("Bob")));
    assert_eq!(made["lobby"]["save_ready"].as_bool(), Some(false));
    // Carol first: no seat of hers, so she watches; Bob back: his own seat
    call("POST", &api("/api/v1/lobbies/join"), Some(&carol), Some(json!({"id": id, "client": 2, "version": "ui-24"})));
    let (_, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&bob), Some(json!({"id": id, "client": 2, "version": "ui-24"})));
    let setup = &j["lobby"]["setup"];
    assert_eq!((setup["slots"][2]["user"].as_i64(), setup["observers"][0].as_i64()), (Some(bob_id), Some(carol_id)));
    // nothing but seats changes
    let (st, e) = call("POST", &lob(id, "setup"), Some(&alice), Some(json!({"options": {"UnitCap": "4000"}})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("keeps its save"), "{}", e);
    let (st, _) = call("POST", &lob(id, "me"), Some(&bob), Some(json!({"faction": 1})));
    assert_eq!(st, 400, "a resumed army's faction is the save's");
    let (st, e) = call("POST", &lob(id, "me"), Some(&carol), Some(json!({"slot": 3})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("isn't free"), "{}", e);
    let (st, _) = call("POST", &lob(id, "me"), Some(&carol), Some(json!({"slot": 2})));
    assert_eq!(st, 400, "an AI's seat stays the AI's");
    call("POST", &lob(id, "me"), Some(&bob), Some(json!({"observe": true})));
    let (st, v) = call("POST", &lob(id, "me"), Some(&carol), Some(json!({"slot": 3})));
    assert_eq!(st, 200, "{}", v);
    assert_eq!((v["lobby"]["setup"]["slots"][2]["user"].as_i64(), v["lobby"]["setup"]["slots"][2]["seat_of"].as_i64()), (Some(carol_id), Some(bob_id)),
               "Carol plays Bob's army; the seat stays his");
    // the save: the host's only, the right one; then the members fetch it; the launch waits for it
    call("POST", &lob(id, "me"), Some(&bob), Some(json!({"ready": true})));
    call("POST", &lob(id, "me"), Some(&carol), Some(json!({"ready": true})));
    let rev = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&alice), None).1["lobby"]["setup"]["rev"].as_u64().unwrap();
    let (st, e) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev})));
    assert!(st == 400 && e["error"].as_str().unwrap().contains("hasn't reached the server"), "{}", e);
    let (st, _) = call_bytes("POST", &lob(id, "save"), &bob, &save);
    assert_eq!(st, 403, "only the host sends it");
    let (st, e) = call_bytes("POST", &lob(id, "save"), &alice, &save[..3000]);
    assert!(st == 400 && e["error"].as_str().unwrap().contains("isn't the saved game"), "{}", e);
    let (st, v) = call_bytes("POST", &lob(id, "save"), &alice, &save);
    assert_eq!((st, v["lobby"]["save_ready"].as_bool()), (200, Some(true)), "{}", v);
    assert_eq!(get_bytes(&lob(id, "save"), &carol), save);
    let (st, _) = call("POST", &lob(id, "launch"), Some(&alice), Some(json!({"rev": rev})));
    assert_eq!(st, 200);
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&bob), None);
    assert_eq!(list["lobbies"][0]["resume"].as_bool(), Some(true));
    let _ = std::fs::remove_dir_all(&s.data);
}

fn call_bytes(method: &str, url: &str, token: &str, body: &[u8]) -> (u16, Value) {
    match ureq::request(method, url).set("Authorization", &format!("Bearer {}", token)).send_bytes(body) {
        Ok(r) => (r.status(), r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("{}", e),
    }
}

fn get_bytes(url: &str, token: &str) -> Vec<u8> {
    let mut r = ureq::get(url);
    if !token.is_empty() {
        r = r.set("Authorization", &format!("Bearer {}", token));
    }
    let mut out = Vec::new();
    r.call().unwrap().into_reader().read_to_end(&mut out).unwrap();
    out
}

#[test]
fn https_certificate_kept() {
    let data = std::env::temp_dir().join(format!("sc64-server-test-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let (_, _, first) = sc64_server::tls_identity(&data).unwrap();
    let (_, _, second) = sc64_server::tls_identity(&data).unwrap();
    assert_eq!(first.len(), 64);
    assert_eq!(first, second, "made once, then kept");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let r = rt.block_on(sc64_server::start(sc64_server::Config { data: data.clone(), http: "127.0.0.1:0".parse().unwrap(), relay: "127.0.0.1:0".parse().unwrap(), plain: false, live_delay: None })).unwrap();
    assert_eq!(r.fingerprint, first);
    drop(rt);
    let _ = std::fs::remove_dir_all(&data);
}

// (0.7.1) What the launcher's games list (0.17) shows of each open lobby: its starts filled and open, how long it has
// been open, its players' average rating; one lobby's details before joining; the battle's time once it is under way.
#[test]
fn games_list_cards_and_view() {
    let s = start("cards");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(3, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        token_of(&v)
    };
    let (alice, bob, carol) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"));
    let lob = |id: u64, what: &str| api(&format!("/api/v1/lobbies/{}/{}", id, what));
    let skirmish = json!({ "options": { "UnitCap": "2000" }, "mods": [{ "uid": "m-1", "info": { "name": "A mod", "version": 2, "location": "/mods/a" } }],
        "slots": [{ "kind": "human", "faction": 2, "team": 1, "color": 3 }, { "kind": "ai", "ai": "rush", "faction": 3, "team": 2, "color": 3 }, { "kind": "open" }, { "kind": "open" }] });
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&alice), Some(json!({"name": "Cards", "map": "SCMP_009", "max_players": 4, "version": "ui-48", "mode": 2, "setup": skirmish})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    let (_, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&bob), Some(json!({"id": id, "client": 2, "version": "ui-48", "faction": 4})));
    assert!(j["lobby"]["setup"].is_object(), "{}", j);
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&carol), None);
    let g = &list["lobbies"][0];
    assert_eq!((g["armies"].as_u64(), g["ais"].as_u64(), g["open"].as_u64(), g["watching"].as_u64(), g["players"].as_u64(), g["max_players"].as_u64()),
               (Some(3), Some(1), Some(1), Some(0), Some(2), Some(4)), "{}", g);
    assert!(g["age"].as_u64().is_some() && g["playing_for"].is_null() && g["game"].is_null(), "{}", g);
    assert!(g["rating"].as_i64().is_some(), "the seated players' average: {}", g);
    // the details pane's view: each start, the AI by its key, the options, the mods by name; never the code
    let (st, v) = call("GET", &lob(id, "view"), Some(&carol), None);
    assert_eq!(st, 200, "{}", v);
    let l = &v["lobby"];
    assert_eq!((l["slots"][0]["name"].as_str(), l["slots"][1]["ai"].as_str(), l["slots"][2]["name"].as_str(), l["slots"][3]["kind"].as_str()),
               (Some("Alice"), Some("rush"), Some("Bob"), Some("open")), "{}", l);
    assert!(l["slots"][0]["rating"].as_i64().is_some() && l["slots"][1]["rating"].is_null());
    assert_ne!(l["slots"][0]["color"], l["slots"][1]["color"], "the AI asked for the host's colour: it has another");
    assert_eq!((l["options"]["UnitCap"].as_str(), l["mods"][0]["name"].as_str()), (Some("2000"), Some("A mod")));
    assert!(l["code"].is_null() && l["members"].is_null(), "no code, no tickets: {}", l);
    let (st, _) = call("GET", &lob(id + 100, "view"), Some(&carol), None);
    assert_eq!(st, 404);
    let (st, _) = call("GET", &lob(id, "view"), None, None);
    assert_eq!(st, 401, "signed in only");
    // a locked lobby: its own members only
    let (_, locked) = call("POST", &api("/api/v1/lobbies"), Some(&carol), Some(json!({"name": "Locked", "map": "SCMP_009", "locked": true, "version": "ui-48", "mode": 2})));
    let lid = locked["lobby"]["id"].as_u64().unwrap();
    assert_eq!(call("GET", &lob(lid, "view"), Some(&bob), None).0, 404);
    assert_eq!(call("GET", &lob(lid, "view"), Some(&carol), None).0, 200);
    // the battle under way: how long, and its game's id (the live list's key)
    let (st, _) = call("POST", &lob(id, "launched"), Some(&alice), None);
    assert_eq!(st, 200);
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&carol), None);
    let g = list["lobbies"].as_array().unwrap().iter().find(|x| x["id"].as_u64() == Some(id)).unwrap().clone();
    assert_eq!(g["in_game"].as_bool(), Some(true));
    assert!(g["playing_for"].as_u64().is_some() && g["game"].as_str().map_or(false, |x| x.len() == 16), "{}", g);
    let _ = std::fs::remove_dir_all(&s.data);
}
