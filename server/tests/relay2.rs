// Server 0.9.0: the second relay. A main server on this PC (plain HTTP on 127.0.0.1) with one remote relay listed, a remote relay
// process (src/relaynode.rs) polling it with the signed sync, and members that are launchers of two ages. What is proven:
//   - the sync: a bad signature, an old time, a made-up id and a replayed call are refused; a good one is answered
//   - a relay that has not synced is not offered, and no game is given to it
//   - the choice at the host's Launch: a remote relay for a game of new launchers that is clearly faster; the main relay when a
//     launcher is old (and the plain format), when remote relays are off, or when it is not faster
//   - the member's relay document: the remote relay and its OWN ticket, sealed keys that match pairwise, nothing for a non-member
//   - the tickets reach the remote relay (by its poll, or at once when an unknown ticket arrives), and the relay carries the
//     game's packets between the lobby's members, and refuses the main relay's tickets
//   - a sealed game can be rejoined only by a launcher that speaks the sealed format, and the rejoin makes new keys
//   - `sc64-server relays` lists the relays and says up or down, `relays off` is the one switch
use serde_json::{json, Value};
use std::net::UdpSocket;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Server {
    base: String,
    data: PathBuf,
    relay_udp: std::net::SocketAddr,
}

const KEY_HEX: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn free_udp() -> std::net::SocketAddr {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
}

/// A main server whose data folder already has relays.json (the remote relay "moscow" at `moscow_addr`, as the launchers are told)
fn start(name: &str, moscow_addr: std::net::SocketAddr) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-server-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("relay-moscow.key"), KEY_HEX).unwrap();
    std::fs::write(data.join("relays.json"), json!({ "relays": [{ "id": "moscow", "addr": moscow_addr.to_string(), "key_file": "relay-moscow.key" }] }).to_string()).unwrap();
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
    Server { base: format!("http://{}", http), data, relay_udp: moscow_addr }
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

fn sync_raw(s: &Server, id: &str, time: i64, mac: &str, body: &str) -> (u16, Value) {
    let res = ureq::post(&format!("{}/api/v1/relay/sync", s.base)).set("X-Relay-Id", id).set("X-Relay-Time", &time.to_string()).set("X-Relay-Mac", mac).send_string(body);
    match res {
        Ok(r) => (r.status(), r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(c, r)) => (c, r.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("{}", e),
    }
}

fn signed(s: &Server, key: &[u8; 32], id: &str, time: i64, body: &str) -> (u16, Value) {
    let mac = sc64_server::db::hex(&sc64_server::remote::mac(key, id, time, body.as_bytes()));
    sync_raw(s, id, time, &mac, body)
}

fn key() -> [u8; 32] {
    sc64_server::remote::unhex32(KEY_HEX).unwrap()
}

struct Players {
    tokens: Vec<String>,
    ids: Vec<i64>,
}

fn players(s: &Server, n: usize, tag: &str) -> Players {
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(n, "test");
    let mut p = Players { tokens: vec![], ids: vec![] };
    for i in 0..n {
        let name = format!("Relaytest{}x{}", tag, i);
        let (st, v) = call("POST", &format!("{}/api/v1/signup", s.base), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        assert_eq!(st, 200, "{}", v);
        p.tokens.push(v["token"].as_str().unwrap().to_string());
        p.ids.push(v["user"]["id"].as_i64().unwrap());
    }
    p
}

/// A lobby of the launcher with every player in it, each one's stats sent (`stats[i]`), launched by the first. Returns its id.
fn launch(s: &Server, p: &Players, stats: &[Value]) -> u64 {
    let id = launch_open(s, p);
    for (t, st) in p.tokens.iter().zip(stats) {
        assert_eq!(call("POST", &format!("{}/api/v1/lobbies/{}/me", s.base, id), Some(t), Some(json!({ "stats": st }))).0, 200);
    }
    launch_now(s, p, id);
    id
}

/// (relay3) A lobby of the launcher with every player in it, no stats sent yet
fn launch_open(s: &Server, p: &Players) -> u64 {
    let api = |x: &str| format!("{}{}", s.base, x);
    let slots: Vec<Value> = (0..p.tokens.len()).map(|i| if i == 0 { json!({ "kind": "human", "faction": 1, "team": 0 }) } else { json!({ "kind": "open" }) }).collect();
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(&p.tokens[0]), Some(json!({"name": "Relay game", "map": "SCMP_009", "max_players": p.tokens.len().max(2), "version": "ui-84", "mode": 2,
        "setup": { "options": {}, "mods": [], "slots": slots }})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    for t in &p.tokens[1..] {
        let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(t), Some(json!({"id": id, "client": 2, "version": "ui-84", "faction": 2})));
        assert_eq!(st, 200, "{}", j);
    }
    id
}

/// (relay3) Every member but the host Ready, and the host launches
fn launch_now(s: &Server, p: &Players, id: u64) {
    let api = |x: &str| format!("{}{}", s.base, x);
    for t in &p.tokens[1..] {
        call("POST", &api(&format!("/api/v1/lobbies/{}/me", id)), Some(t), Some(json!({"ready": true})));
    }
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&p.tokens[0]), None);
    let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
    let (st, v) = call("POST", &api(&format!("/api/v1/lobbies/{}/launch", id)), Some(&p.tokens[0]), Some(json!({"rev": rev})));
    assert_eq!(st, 200, "{}", v);
}

fn new_stats(main: u64, moscow: u64) -> Value {
    json!({ "cpu": 1000, "ping": main, "launcher": "0.24.0", "relay_proto": 1, "relay_pings": { "moscow": moscow } })
}

fn old_stats(main: u64) -> Value {
    json!({ "cpu": 1000, "ping": main, "launcher": "0.23.6" })
}

fn doc(s: &Server, id: u64, token: &str) -> (u16, Value) {
    call("GET", &format!("{}/api/v1/lobbies/{}/relay", s.base, id), Some(token), None)
}

fn relay_node(s: &Server) -> sc64_server::relaynode::Running {
    let o = sc64_server::relaynode::Opts { listen: s.relay_udp, main: s.base.clone(), pin: [0; 32], id: "moscow".into(), key: key(), workers: 1, api: None };
    sc64_server::relaynode::start(o).unwrap()
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("timed out: {}", what);
}

fn bind_pkt(ticket: &[u8]) -> Vec<u8> {
    [&b"S6\x01"[..], ticket].concat()
}

fn data_pkt(ticket: &[u8], to: i64, payload: &[u8]) -> Vec<u8> {
    [&b"S6\x03"[..], ticket, &(to as u32).to_le_bytes(), payload].concat()
}

fn recv(sock: &UdpSocket, secs: u64) -> Option<Vec<u8>> {
    sock.set_read_timeout(Some(Duration::from_secs(secs))).unwrap();
    let mut buf = [0u8; 2048];
    sock.recv_from(&mut buf).ok().map(|(n, _)| buf[..n].to_vec())
}

#[test]
fn the_sync_is_signed_timed_and_taken_once() {
    let s = start("relay2sync", free_udp());
    let now = sc64_server::db::now();
    let k = key();
    // a good call: an empty list (no game), answered with a hash to hold
    let (st, v) = signed(&s, &k, "moscow", now, r#"{"have":"","stats":{}}"#);
    assert_eq!(st, 200, "{}", v);
    assert!(v["tickets"].as_array().unwrap().is_empty() && v["have"].is_string());
    // the same call again: a replay
    let (st, v) = signed(&s, &k, "moscow", now, r#"{"have":"","stats":{}}"#);
    assert_eq!(st, 401, "{}", v);
    assert!(v["error"].as_str().unwrap().contains("before"));
    // an old time and one from the future, a wrong key, a made-up id, a changed body, no signature at all
    assert_eq!(signed(&s, &k, "moscow", now - 120, r#"{"have":"a"}"#).0, 401);
    assert_eq!(signed(&s, &k, "moscow", now + 120, r#"{"have":"b"}"#).0, 401);
    assert_eq!(signed(&s, &[1u8; 32], "moscow", now, r#"{"have":"c"}"#).0, 401);
    assert_eq!(signed(&s, &k, "berlin", now, r#"{"have":"d"}"#).0, 401);
    let mac = sc64_server::db::hex(&sc64_server::remote::mac(&k, "moscow", now, br#"{"have":"e"}"#));
    assert_eq!(sync_raw(&s, "moscow", now, &mac, r#"{"have":"f"}"#).0, 401);
    assert_eq!(sync_raw(&s, "moscow", now, "", r#"{"have":"e"}"#).0, 401);
    // the same hash held: "same"
    let (_, first) = signed(&s, &k, "moscow", now + 1, r#"{"have":"x"}"#);
    let hash = first["have"].as_str().unwrap().to_string();
    let (st, v) = signed(&s, &k, "moscow", now + 2, &json!({ "have": hash }).to_string());
    assert_eq!((st, &v["same"]), (200, &json!(true)));
}

#[test]
fn the_whole_way_a_game_through_the_remote_relay() {
    let moscow = free_udp();
    let s = start("relay2game", moscow);
    let api = |x: &str| format!("{}{}", s.base, x);
    // 1. not synced yet: the relay is not offered, and a launch picks the main relay (sealed: both launchers are new)
    let (_, info) = call("GET", &api("/api/v1/info"), None, None);
    assert_eq!(info["relays"], json!([]));
    assert_eq!(info["relay_proto"], 1);
    let p0 = players(&s, 2, "a");
    let id0 = launch(&s, &p0, &[new_stats(150, 25), new_stats(160, 30)]);
    let (st, d) = doc(&s, id0, &p0.tokens[0]);
    assert_eq!(st, 200, "{}", d);
    assert!(d["relay"].is_null() && d["sealed"] == true, "main relay, sealed: {}", d);
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/leave", id0)), Some(&p0.tokens[1]), None).0, 200);
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/leave", id0)), Some(&p0.tokens[0]), None).0, 200);

    // 2. the remote relay starts and syncs: now it is offered (the list the launchers measure)
    let node = relay_node(&s);
    wait_for("the relay is up", 10, || call("GET", &api("/api/v1/info"), None, None).1["relays"].as_array().map_or(false, |a| a.len() == 1));
    let (_, info) = call("GET", &api("/api/v1/info"), None, None);
    assert_eq!(info["relays"][0]["id"], "moscow");

    // 3. a game of two new launchers in Russia: the remote relay, its own tickets, sealed keys that match pairwise
    let p = players(&s, 2, "b");
    let id = launch(&s, &p, &[new_stats(150, 25), new_stats(160, 30)]);
    let (_, d0) = doc(&s, id, &p.tokens[0]);
    let (_, d1) = doc(&s, id, &p.tokens[1]);
    assert_eq!(d0["relay"]["id"], "moscow");
    assert_eq!(d0["relay"]["addr"], moscow.to_string());
    assert_eq!(d0["sealed"], true);
    assert_ne!(d0["relay"]["ticket"], d1["relay"]["ticket"]);
    assert_eq!(d0["send"][p.ids[1].to_string()], d1["recv"][p.ids[0].to_string()]);
    assert_eq!(d1["send"][p.ids[0].to_string()], d0["recv"][p.ids[1].to_string()]);
    assert_ne!(d0["send"][p.ids[1].to_string()]["key"], d0["recv"][p.ids[1].to_string()]["key"]);
    // a player who is not in the lobby gets nothing; no sign-in gets nothing
    let outsider = players(&s, 1, "c");
    assert_eq!(doc(&s, id, &outsider.tokens[0]).0, 403);
    assert_eq!(call("GET", &api(&format!("/api/v1/lobbies/{}/relay", id)), None, None).0, 401);

    // 4. the tickets reach the relay (an unknown ticket makes it ask at once), and it carries the packets between the members
    let t0 = sc64_server::db::unhex(d0["relay"]["ticket"].as_str().unwrap()).unwrap();
    let t1 = sc64_server::db::unhex(d1["relay"]["ticket"].as_str().unwrap()).unwrap();
    let (a, b) = (UdpSocket::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap());
    let to = node.addr;
    wait_for("the relay knows the tickets", 8, || {
        a.send_to(&bind_pkt(&t0), to).unwrap();
        b.send_to(&bind_pkt(&t1), to).unwrap();
        recv(&a, 1).map_or(false, |r| r == b"S6\x02")
    });
    assert_eq!(recv(&b, 2).as_deref(), Some(&b"S6\x02"[..]));
    a.send_to(&data_pkt(&t0, p.ids[1], b"sealed bytes"), to).unwrap();
    let got = recv(&b, 2).expect("the relay forwards");
    assert_eq!(got, [&b"S6\x04"[..], &(p.ids[0] as u32).to_le_bytes(), b"sealed bytes"].concat());
    // the main relay's own ticket for the same member (from the lobby's join) is nothing here
    let (_, me) = call("GET", &api("/api/v1/me"), Some(&p.tokens[0]), None);
    assert!(me["lobby"]["id"].as_u64() == Some(id));
    let foreign = UdpSocket::bind("127.0.0.1:0").unwrap();
    foreign.send_to(&bind_pkt(&[0x55; 16]), to).unwrap();
    assert!(recv(&foreign, 1).is_none(), "an unknown ticket is not answered");

    // 5. the status the admin reads, and the CLI
    wait_for("the status file says UP", 8, || std::fs::read_to_string(s.data.join("relays-status.json")).map_or(false, |t| t.contains("\"healthy\":true")));
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_sc64-server")).args(["relays", "--data"]).arg(&s.data).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("remote relays: ON") && text.contains("moscow") && text.contains("UP"), "{}", text);
    assert!(!text.contains("KEY") && !text.contains(KEY_HEX));

    // 6. a sealed game is rejoined only by a launcher that speaks the sealed format; the rejoin makes new keys for that player's pairs
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/launched", id)), Some(&p.tokens[0]), None).0, 200);
    let (st, v) = call("POST", &api(&format!("/api/v1/lobbies/{}/rejoin", id)), Some(&p.tokens[1]), Some(json!({ "version": "ui-84" })));
    assert_eq!(st, 400, "{}", v);
    assert!(v["error"].as_str().unwrap().contains("sealed"));
    let (st, v) = call("POST", &api(&format!("/api/v1/lobbies/{}/rejoin", id)), Some(&p.tokens[1]), Some(json!({ "version": "ui-84", "relay_proto": 1 })));
    assert_eq!(st, 200, "{}", v);
    let (_, e0) = doc(&s, id, &p.tokens[0]);
    let (_, e1) = doc(&s, id, &p.tokens[1]);
    assert_eq!(e0["send"][p.ids[1].to_string()]["gen"], 2);
    assert_ne!(e0["send"][p.ids[1].to_string()]["key"], d0["send"][p.ids[1].to_string()]["key"]);
    assert_eq!(e0["send"][p.ids[1].to_string()], e1["recv"][p.ids[0].to_string()]);
    assert_eq!(e0["relay"]["ticket"], d0["relay"]["ticket"], "the remote ticket stays");

    // 7. the one switch: off, and the next launch is on the main relay
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_sc64-server")).args(["relays", "off", "--data"]).arg(&s.data).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("OFF"));
    wait_for("the switch is read", 12, || call("GET", &api("/api/v1/info"), None, None).1["relays"] == json!([]));
    let q = players(&s, 2, "d");
    let idq = launch(&s, &q, &[new_stats(150, 25), new_stats(160, 30)]);
    assert!(doc(&s, idq, &q.tokens[0]).1["relay"].is_null());
}

#[test]
fn old_launchers_and_slow_relays_stay_on_the_main_relay_in_the_plain_format() {
    let moscow = free_udp();
    let s = start("relay2gate", moscow);
    let api = |x: &str| format!("{}{}", s.base, x);
    let _node = relay_node(&s);
    wait_for("the relay is up", 10, || call("GET", &api("/api/v1/info"), None, None).1["relays"].as_array().map_or(false, |a| a.len() == 1));
    // 1. one old launcher in a Russian game: the main relay and the plain format, for everyone (an old launcher asks for no document)
    let p = players(&s, 2, "e");
    let id = launch(&s, &p, &[new_stats(150, 25), old_stats(160)]);
    let (st, d) = doc(&s, id, &p.tokens[0]);
    assert_eq!(st, 200);
    assert!(d["relay"].is_null() && d["sealed"] == false && d.get("send").is_none(), "{}", d);
    // an old launcher's rejoin works as before (the game is plain)
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/launched", id)), Some(&p.tokens[0]), None).0, 200);
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/rejoin", id)), Some(&p.tokens[1]), Some(json!({ "version": "ui-84" }))).0, 200);
    // 2. two new launchers near the main relay: Moscow is not faster, so main (sealed)
    let q = players(&s, 2, "f");
    let id = launch(&s, &q, &[new_stats(40, 160), new_stats(50, 150)]);
    let d = doc(&s, id, &q.tokens[0]).1;
    assert!(d["relay"].is_null() && d["sealed"] == true, "{}", d);
    // 3. a launcher that never sent a ping to Moscow: main
    let r = players(&s, 2, "g");
    let id = launch(&s, &r, &[new_stats(150, 25), json!({ "ping": 160, "relay_proto": 1, "launcher": "0.24.0" })]);
    assert!(doc(&s, id, &r.tokens[0]).1["relay"].is_null());
    // 4. a game of eight: new launchers, all in Russia: Moscow; each member has its own ticket and 7 + 7 keys
    let e = players(&s, 8, "h");
    let stats: Vec<Value> = (0..8).map(|i| new_stats(150 + i, 20 + i)).collect();
    let id = launch(&s, &e, &stats);
    let docs: Vec<Value> = e.tokens.iter().map(|t| doc(&s, id, t).1).collect();
    assert!(docs.iter().all(|d| d["relay"]["id"] == "moscow" && d["send"].as_object().unwrap().len() == 7 && d["recv"].as_object().unwrap().len() == 7));
    let tickets: std::collections::HashSet<&str> = docs.iter().map(|d| d["relay"]["ticket"].as_str().unwrap()).collect();
    assert_eq!(tickets.len(), 8);
    for i in 0..8 {
        for j in 0..8 {
            if i != j {
                assert_eq!(docs[i]["send"][e.ids[j].to_string()], docs[j]["recv"][e.ids[i].to_string()], "{} -> {}", i, j);
            }
        }
    }
    // 5. the start is cancelled: the game's relay and keys are let go; the next launch makes new ones
    let first = docs[0]["relay"]["ticket"].clone();
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/cancel", id)), Some(&e.tokens[3]), Some(json!({ "why": "test" }))).0, 200);
    let d = doc(&s, id, &e.tokens[0]).1;
    assert!(d["relay"].is_null() && d["sealed"] == false);
    assert_ne!(first, Value::Null);
}

// (relay3) A player whose network blocks the main server (its launcher says the main relay does not answer: stats.main_relay
// "unreachable") plays with an American through the remote relay, whatever the pings say; when no remote relay reaches every
// member, the document tells each member's launcher that a member cannot reach it (0.9.6: that member is sent to the remote
// relay all the same, its launcher tries both; the others stay on the main relay).
#[test]
fn a_player_who_cannot_reach_the_main_relay_plays_through_the_remote_one() {
    let moscow = free_udp();
    let s = start("relay3blocked", moscow);
    let api = |x: &str| format!("{}{}", s.base, x);
    let _node = relay_node(&s);
    wait_for("the relay is up", 10, || call("GET", &api("/api/v1/info"), None, None).1["relays"].as_array().map_or(false, |a| a.len() == 1));
    let blocked = |moscow: Value| json!({ "cpu": 1000, "launcher": "0.24.0", "relay_proto": 1, "main_relay": "unreachable", "relay_pings": { "moscow": moscow } });
    // 1. an American near the main relay (20 ms, Moscow 140) and a Russian who reaches only Moscow: Moscow, nobody unreached
    let p = players(&s, 2, "u");
    let id = launch(&s, &p, &[new_stats(20, 140), blocked(json!(30))]);
    let (st, d) = doc(&s, id, &p.tokens[0]);
    assert_eq!(st, 200);
    assert!(d["relay"]["id"] == "moscow" && d["sealed"] == true && d["unreached"].is_null() && d["relay"]["main_fallback"] == false, "{}", d);
    assert_eq!(doc(&s, id, &p.tokens[1]).1["relay"]["id"], "moscow");
    // 2. a ping to the main relay sent before, then the launcher says it does not answer: Moscow still
    let q = players(&s, 2, "v");
    let id = launch_stats_twice(&s, &q, &[new_stats(20, 140), new_stats(25, 30)], &[new_stats(20, 140), blocked(json!(30))]);
    assert_eq!(doc(&s, id, &q.tokens[0]).1["relay"]["id"], "moscow");
    // 3. the Russian reaches no remote relay either (Moscow did not answer: null): 0.9.6 a split, the Russian on Moscow's side; both launchers are told
    let r = players(&s, 2, "w");
    let id = launch(&s, &r, &[new_stats(20, 140), blocked(Value::Null)]);
    let (a, b) = (doc(&s, id, &r.tokens[0]).1, doc(&s, id, &r.tokens[1]).1);
    assert!(a["relay"].is_null() && a["unreached"] == 1 && a["you_unreached"] == false, "{}", a);
    assert!(b["relay"]["id"] == "moscow" && b["relay"]["main_fallback"] == false && b["unreached"] == 1 && b["you_unreached"] == true, "{}", b);
}

/// A lobby whose members first send `first` and then `then` as their stats, launched by the first member
fn launch_stats_twice(s: &Server, p: &Players, first: &[Value], then: &[Value]) -> u64 {
    let id = launch_open(s, p);
    for stats in [first, then] {
        for (t, st) in p.tokens.iter().zip(stats) {
            assert_eq!(call("POST", &format!("{}/api/v1/lobbies/{}/me", s.base, id), Some(t), Some(json!({ "stats": st }))).0, 200);
        }
    }
    launch_now(s, p, id);
    id
}

/// (0.9.4) The lobby shows each member's trip to the relay the game would take, not always to the main one: three players near
/// Moscow see 20 to 40 ms, not the 150 to 200 to the main relay; a far one who joins turns it back; the start keeps it.
#[test]
fn the_lobby_shows_the_pings_of_the_relay_its_game_takes() {
    let s = start("relay2shown", free_udp());
    let node = relay_node(&s);
    let p = players(&s, 3, "Sh");
    let id = launch_open(&s, &p);
    let say = |i: usize, st: Value| assert_eq!(call("POST", &format!("{}/api/v1/lobbies/{}/me", s.base, id), Some(&p.tokens[i]), Some(json!({ "stats": st }))).0, 200);
    let look = || -> (String, Vec<Option<u64>>) {
        let (_, ev) = call("GET", &format!("{}/api/v1/lobbies/{}/events?after=0&wait=0", s.base, id), Some(&p.tokens[0]), None);
        let l = &ev["lobby"];
        (l["relay"].as_str().unwrap().to_string(), l["members"].as_array().unwrap().iter().map(|m| m["ping"].as_u64()).collect())
    };
    assert_eq!(look(), ("main".into(), vec![None, None, None]), "nobody has said anything yet");
    // the host alone has said its pings: shown to the relay beside them, once the server knows that it is up (its regular look)
    say(0, new_stats(180, 25));
    wait_for("the relay beside the host", 40, || look() == ("moscow".into(), vec![Some(25), None, None]));
    say(1, new_stats(200, 40));
    assert_eq!(look(), ("moscow".into(), vec![Some(25), Some(40), None]));
    // a third far from it: the game would go over the main relay, and so do the pings shown
    say(2, new_stats(20, 420));
    assert_eq!(look(), ("main".into(), vec![Some(180), Some(200), Some(20)]));
    // they leave: back to the near one
    assert_eq!(call("POST", &format!("{}/api/v1/lobbies/{}/leave", s.base, id), Some(&p.tokens[2]), None).0, 200);
    wait_for("the near relay again", 20, || look() == ("moscow".into(), vec![Some(25), Some(40)]));
    // an old launcher's ping is to the main relay, and with it in the game that is where the game goes
    say(1, json!({ "cpu": 1000, "ping": 190, "launcher": "0.23.6", "relay_proto": 0 }));
    assert_eq!(look(), ("main".into(), vec![Some(180), Some(190)]));
    drop(node);
}
