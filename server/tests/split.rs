// Server 0.9.6: a game that no single relay reaches everybody of (remote.rs choose_split, bridge.rs). The real server
// program and the real remote relay program ("moscow") as processes on this PC, and stand-in launchers that do what
// launcher/online/src/link.rs does (0.23.17): bind at their relays, take packets only from a relay's address, and, on
// the remote relay with the main one as no fallback ("held"), send through both while the remote relay is silent or a player's
// packets came through the main one lately. A blocked route is one that nothing is ever sent on and whatever comes is
// dropped from. The payloads are of the sealed packets' sizes; what is in them is checked byte by byte.
//   - nine players, three reach only Moscow, three only the main relay, three both: every ordered pair, once each, no loss,
//     no second copy; a rejoin on each side; Moscow stopped and started again; the server's sockets before, during, after
//   - a start that is cancelled: no leg left, the log's line with its counts, launch-stats.log as it was, and a new start
//   - a remote-side member that reaches the main relay after all: when Moscow is lost, for it or for all, it plays on
//     through the main relay, and goes back afterwards
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::BufRead;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const KEY_HEX: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
/// A sealed game packet's sizes: a small one, and the largest the game sends (under 1,400 bytes) with the seal's own bytes
const SIZES: [usize; 2] = [60, 1430];

// --- the two programs ---

/// A program under test; stopped (this process alone) when dropped
struct Proc {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Proc {
    fn start(args: &[&str]) -> Proc {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sc64-server")).args(args).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let (out, l) = (child.stdout.take().unwrap(), lines.clone());
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                l.lock().unwrap().push(line);
            }
        });
        Proc { child, lines }
    }

    fn line(&self, part: &str) -> Option<String> {
        self.lines.lock().unwrap().iter().rev().find(|l| l.contains(part)).cloned()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The UDP sockets a process has open now
fn udp_sockets(pid: u32) -> usize {
    if cfg!(windows) {
        let out = Command::new("netstat").args(["-ano", "-p", "UDP"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.trim_start().starts_with("UDP") && l.split_whitespace().last() == Some(&pid.to_string())).count()
    } else {
        // (every socket of the process whose inode is in the kernel's UDP list)
        let udp = std::fs::read_to_string("/proc/net/udp").unwrap();
        let inodes: Vec<String> = udp.lines().skip(1).filter_map(|l| l.split_whitespace().nth(9).map(|i| format!("socket:[{}]", i))).collect();
        std::fs::read_dir(format!("/proc/{}/fd", pid)).unwrap().flatten().filter_map(|e| std::fs::read_link(e.path()).ok()).filter(|p| inodes.iter().any(|i| p.to_string_lossy() == *i)).count()
    }
}

struct World {
    base: String,
    data: PathBuf,
    main: SocketAddr,
    moscow: SocketAddr,
    server: Proc,
    node: Option<Proc>,
}

impl World {
    fn start(name: &str) -> World {
        let data = std::env::temp_dir().join(format!("sc64-split-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        let moscow = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        std::fs::write(data.join("relay-moscow.key"), KEY_HEX).unwrap();
        std::fs::write(data.join("relays.json"), json!({ "relays": [{ "id": "moscow", "addr": moscow.to_string(), "key_file": "relay-moscow.key" }] }).to_string()).unwrap();
        let server = Proc::start(&["serve", "--plain", "--http", "127.0.0.1:0", "--relay", "127.0.0.1:0", "--data", data.to_str().unwrap()]);
        let mut said = String::new();
        wait_for("the server listens", 30, || {
            said = server.line("the relay on UDP").unwrap_or_default();
            !said.is_empty()
        });
        let after = |k: &str| said.split(k).nth(1).unwrap().split([' ', ',']).next().unwrap().to_string();
        let mut w = World { base: format!("http://{}", after("the API on ")), main: after("relay on UDP ").parse().unwrap(), data, moscow, server, node: None };
        w.moscow_up();
        w
    }

    fn moscow_up(&mut self) {
        let key = self.data.join("relay-moscow.key");
        self.node = Some(Proc::start(&["relay", "--listen", &self.moscow.to_string(), "--main", &self.base, "--id", "moscow", "--key-file", key.to_str().unwrap(), "--workers", "1"]));
        let n = self.node.as_ref().unwrap();
        wait_for("Moscow is in sync", 20, || n.line("in sync with the main server").is_some());
        // (offered at once: the sync itself brings the lobbies' view up to date)
        assert_eq!(self.call("GET", "/api/v1/info", None, None)["relays"][0]["id"], "moscow");
    }

    fn moscow_down(&mut self) {
        self.node = None;
    }

    fn call(&self, method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> Value {
        let mut r = ureq::request(method, &format!("{}{}", self.base, path));
        if let Some(t) = token {
            r = r.set("Authorization", &format!("Bearer {}", t));
        }
        let res = match body {
            Some(b) => r.send_json(b),
            None => r.call(),
        };
        match res {
            Ok(r) => r.into_json().unwrap_or(Value::Null),
            Err(ureq::Error::Status(c, r)) => panic!("{} {}: {} {}", method, path, c, r.into_string().unwrap_or_default()),
            Err(e) => panic!("{} {}: {}", method, path, e),
        }
    }

    fn sockets(&self) -> usize {
        udp_sockets(self.server.child.id())
    }

    fn wait_sockets(&self, what: &str, n: usize) {
        wait_for(&format!("{}: {} UDP sockets", what, n), 15, || self.sockets() == n);
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.node = None;
        let _ = self.server.child.kill();
        let _ = self.server.child.wait();
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out: {}", what);
}

// --- a stand-in launcher ---

struct Line {
    sock: UdpSocket,
    /// [0] the relay in use; [1] the main relay, when [0] is the remote one (held)
    routes: Vec<(SocketAddr, Vec<u8>)>,
    main: SocketAddr,
    /// what this player's network lets through: to and from the main relay, and Moscow
    reach_main: AtomicBool,
    reach_moscow: AtomicBool,
    started: Instant,
    heard: AtomicU64,
    main_heard: AtomicU64,
    both: AtomicBool,
    bound: AtomicBool,
    /// (from, payload) as they came, and whether through the main relay
    got: Mutex<Vec<(i64, Vec<u8>, bool)>>,
    stop: AtomicBool,
}

impl Line {
    fn ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64 + 1
    }

    fn reaches(&self, a: SocketAddr) -> bool {
        if a == self.main { &self.reach_main } else { &self.reach_moscow }.load(Ordering::Relaxed)
    }

    fn put(&self, i: usize, pkt: &[u8]) {
        if self.reaches(self.routes[i].0) {
            let _ = self.sock.send_to(pkt, self.routes[i].0);
        }
    }

    fn keep_bound(&self) {
        let mut last: Vec<Option<Instant>> = vec![None; self.routes.len()];
        let held = self.routes.len() > 1;
        while !self.stop.load(Ordering::Relaxed) {
            for i in 0..self.routes.len() {
                let steady = if i == 0 && held { 2000 } else { 5000 };
                let every = if i == 0 && !self.bound.load(Ordering::Relaxed) { 500 } else { steady };
                if last[i].map_or(true, |t| t.elapsed() >= Duration::from_millis(every)) {
                    self.put(i, &[&b"S6\x01"[..], &self.routes[i].1].concat());
                    last[i] = Some(Instant::now());
                }
            }
            if held {
                let (now, main) = (self.ms(), self.main_heard.load(Ordering::Relaxed));
                self.both.store(now - self.heard.load(Ordering::Relaxed).min(now) >= 8000 || (main > 0 && now - main.min(now) < 10_000), Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // (waits without a time limit: Windows now and then loses a datagram that comes just as a limited wait ends, 175 of 4,000
    // aimed at that moment between two plain sockets here, 2026-12-28; `hang_up` wakes it)
    fn listen(&self) {
        let mut buf = [0u8; 2048];
        while !self.stop.load(Ordering::Relaxed) {
            let Ok((n, from)) = self.sock.recv_from(&mut buf) else { continue };
            let Some(i) = self.routes.iter().position(|r| r.0 == from) else { continue };
            if !self.reaches(from) || n < 3 || &buf[..2] != b"S6" {
                continue;
            }
            if i == 0 {
                self.heard.store(self.ms(), Ordering::Relaxed);
            }
            match buf[2] {
                2 if i == 0 => self.bound.store(true, Ordering::Relaxed),
                4 if n >= 7 => {
                    if i == 1 {
                        self.main_heard.store(self.ms(), Ordering::Relaxed);
                    }
                    let peer = u32::from_le_bytes(buf[3..7].try_into().unwrap()) as i64;
                    self.got.lock().unwrap().push((peer, buf[7..n].to_vec(), from == self.main));
                }
                _ => {}
            }
        }
    }
}

struct Player {
    id: i64,
    token: String,
    /// its ticket at the main relay
    ticket: Vec<u8>,
    reach_main: bool,
    reach_moscow: bool,
    line: Option<Arc<Line>>,
}

impl Player {
    fn stats(&self) -> Value {
        let mut s = json!({ "cpu": 1000, "launcher": "0.23.17", "relay_proto": 1, "relay_pings": { "moscow": if self.reach_moscow { json!(40) } else { Value::Null } } });
        if self.reach_main {
            s["ping"] = json!(50);
        } else {
            s["main_relay"] = json!("unreachable");
        }
        s
    }

    fn hang_up(&mut self) {
        if let Some(l) = self.line.take() {
            l.stop.store(true, Ordering::Relaxed);
            let _ = l.sock.send_to(b"end", l.sock.local_addr().unwrap());
        }
    }

    /// Starts its link as the server's document says (session.rs relay_plan)
    fn connect(&mut self, w: &World, lobby: u64) {
        self.hang_up();
        let doc = w.call("GET", &format!("/api/v1/lobbies/{}/relay", lobby), Some(&self.token), None);
        assert_eq!(doc["sealed"], true);
        let mut routes = vec![(w.main, self.ticket.clone())];
        if let Some(a) = doc["relay"]["addr"].as_str() {
            assert_eq!(doc["relay"]["main_fallback"], false);
            routes.insert(0, (a.parse().unwrap(), unhex(&doc["relay"]["ticket"])));
        }
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let line = Arc::new(Line { sock, routes, main: w.main, reach_main: self.reach_main.into(), reach_moscow: self.reach_moscow.into(), started: Instant::now(), heard: 0.into(), main_heard: 0.into(), both: false.into(), bound: false.into(), got: Mutex::default(), stop: false.into() });
        let (a, b) = (line.clone(), line.clone());
        std::thread::spawn(move || a.keep_bound());
        std::thread::spawn(move || b.listen());
        self.line = Some(line);
    }

    fn line(&self) -> &Line {
        self.line.as_ref().unwrap()
    }

    fn send(&self, to: i64, payload: &[u8]) {
        let l = self.line();
        for i in 0..l.routes.len() {
            if i == 0 || l.both.load(Ordering::Relaxed) {
                l.put(i, &[&b"S6\x03"[..], &l.routes[i].1, &(to as u32).to_le_bytes(), payload].concat());
            }
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.hang_up();
    }
}

fn unhex(v: &Value) -> Vec<u8> {
    sc64_server::db::unhex(v.as_str().unwrap()).unwrap()
}

/// Players by what their networks let through: (the main relay, Moscow)
fn players(w: &World, tag: &str, nets: &[(bool, bool)]) -> Vec<Player> {
    let codes = sc64_server::db::Db::open(&w.data).unwrap().make_invites(nets.len(), "test");
    nets.iter()
        .zip(codes)
        .enumerate()
        .map(|(i, (net, code))| {
            let name = format!("Splittest{}x{}", tag, i);
            let v = w.call("POST", "/api/v1/signup", None, Some(json!({ "invite": code, "name": name, "password": format!("{}-secret", name) })));
            Player { id: v["user"]["id"].as_i64().unwrap(), token: v["token"].as_str().unwrap().into(), ticket: vec![], reach_main: net.0, reach_moscow: net.1, line: None }
        })
        .collect()
}

/// A lobby of the first player's with all of them in it, their pings told
fn open(w: &World, p: &mut [Player]) -> u64 {
    let slots: Vec<Value> = (0..p.len()).map(|i| if i == 0 { json!({ "kind": "human", "faction": 1, "team": 0 }) } else { json!({ "kind": "open" }) }).collect();
    let made = w.call("POST", "/api/v1/lobbies", Some(&p[0].token), Some(json!({ "name": "Split game", "map": "SCMP_009", "max_players": p.len(), "version": "ui-84", "mode": 2, "setup": { "options": {}, "mods": [], "slots": slots } })));
    let id = made["lobby"]["id"].as_u64().unwrap();
    p[0].ticket = unhex(&made["ticket"]);
    for x in &mut p[1..] {
        x.ticket = unhex(&w.call("POST", "/api/v1/lobbies/join", Some(&x.token), Some(json!({ "id": id, "client": 2, "version": "ui-84", "faction": 2 })))["ticket"]);
    }
    for x in p.iter() {
        w.call("POST", &format!("/api/v1/lobbies/{}/me", id), Some(&x.token), Some(json!({ "stats": x.stats() })));
    }
    id
}

/// Everyone Ready, the first launches, and every launcher connects
fn launch(w: &World, p: &mut [Player], id: u64) {
    for x in &p[1..] {
        w.call("POST", &format!("/api/v1/lobbies/{}/me", id), Some(&x.token), Some(json!({ "ready": true })));
    }
    let ev = w.call("GET", &format!("/api/v1/lobbies/{}/events?after=0&wait=0", id), Some(&p[0].token), None);
    w.call("POST", &format!("/api/v1/lobbies/{}/launch", id), Some(&p[0].token), Some(json!({ "rev": ev["lobby"]["setup"]["rev"] })));
    for x in p.iter_mut() {
        x.connect(w, id);
    }
}

// --- who hears whom ---

static NONCE: AtomicU64 = AtomicU64::new(1);

fn payload(nonce: u64, size: usize) -> Vec<u8> {
    let mut v = nonce.to_le_bytes().to_vec();
    v.extend((8..size).map(|i| (nonce as usize * 31 + i * 7) as u8));
    v
}

type Pairs = Vec<(usize, usize)>;

fn every_pair(n: usize) -> Pairs {
    (0..n).flat_map(|a| (0..n).filter(move |b| *b != a).map(move |b| (a, b))).collect()
}

/// Sends every size over each pair once and waits up to `ms` for all of it. The pairs whose packets did not all come (as
/// they were sent, from the right sender), and how many second copies there were.
fn exchange(p: &[Player], pairs: &Pairs, ms: u64) -> (Pairs, usize) {
    for x in p {
        x.line().got.lock().unwrap().clear();
    }
    let mut sent: HashMap<(usize, i64, Vec<u8>), usize> = HashMap::new();
    for (i, &(a, b)) in pairs.iter().enumerate() {
        for size in SIZES {
            let pay = payload(NONCE.fetch_add(1, Ordering::Relaxed), size);
            p[a].send(p[b].id, &pay);
            sent.insert((b, p[a].id, pay), i);
        }
        // (not all 144 of nine players at once: 107 KB, more than a Windows socket's 64 KB buffer holds)
        if i % 8 == 7 {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let until = Instant::now() + Duration::from_millis(ms);
    loop {
        let mut came: HashMap<(usize, i64, Vec<u8>), usize> = HashMap::new();
        for (b, x) in p.iter().enumerate() {
            for (from, pay, _) in x.line().got.lock().unwrap().iter() {
                *came.entry((b, *from, pay.clone())).or_default() += 1;
            }
        }
        let mut missing: Pairs = sent.iter().filter(|(k, _)| !came.contains_key(k)).map(|(_, i)| pairs[*i]).collect();
        if missing.is_empty() || Instant::now() > until {
            missing.sort();
            missing.dedup();
            return (missing, came.values().map(|n| n - 1).sum());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Tries until every one of the pairs exchanges (a game sends on and on)
fn settle(what: &str, p: &[Player], pairs: &Pairs, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    let mut left = pairs.clone();
    while !left.is_empty() {
        assert!(Instant::now() < until, "{}: these pairs do not exchange: {:?}", what, left);
        left = exchange(p, pairs, 150).0;
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Every pair, twenty times over, each packet once: none lost, none twice
fn all_exact(what: &str, p: &[Player]) {
    for _ in 0..20 {
        assert_eq!(exchange(p, &every_pair(p.len()), 3000), (vec![], 0), "{}", what);
    }
}

const MAIN_ONLY: (bool, bool) = (true, false);
const MOSCOW_ONLY: (bool, bool) = (false, true);
const BOTH: (bool, bool) = (true, true);

#[test]
fn nine_players_that_no_single_relay_reaches() {
    let mut w = World::start("nine");
    let idle = w.sockets();
    assert!(idle >= 1, "the main relay's own socket is seen: {}", idle);
    let mut p = players(&w, "n", &[MAIN_ONLY, MOSCOW_ONLY, BOTH, MAIN_ONLY, MOSCOW_ONLY, BOTH, MAIN_ONLY, MOSCOW_ONLY, BOTH]);
    let id = open(&w, &mut p);
    launch(&w, &mut p, id);
    wait_for("the log's line", 5, || w.server.line(" relay: ").is_some());
    let said = w.server.line(" relay: ").unwrap();
    assert!(said.contains(&format!("lobby {} relay: main + moscow (split: 6 on main, 3 on moscow), sealed (no single relay reaches every member; pings: main 6/9, moscow 6/9)", id)), "{}", said);
    assert!(p.iter().all(|x| x.line().routes.len() == if x.reach_main { 1 } else { 2 }), "Moscow for the three alone");
    settle("the start", &p, &every_pair(9), 15);
    all_exact("after the start", &p);
    w.wait_sockets("a leg for each of the six", idle + 6);
    w.call("POST", &format!("/api/v1/lobbies/{}/launched", id), Some(&p[0].token), None);

    // one of each side drops out, and comes back
    for i in [3, 4] {
        p[i].hang_up();
        w.call("POST", &format!("/api/v1/lobbies/{}/leave", id), Some(&p[i].token), None);
        w.wait_sockets("one gone", idle + if i == 3 { 5 } else { 6 });
        let v = w.call("POST", &format!("/api/v1/lobbies/{}/rejoin", id), Some(&p[i].token), Some(json!({ "version": "ui-84", "relay_proto": 1 })));
        p[i].ticket = unhex(&v["ticket"]);
        p[i].connect(&w, id);
        settle("after a rejoin", &p, &every_pair(9), 15);
        all_exact("after a rejoin", &p);
        w.wait_sockets("all back", idle + 6);
    }

    // Moscow stops: the main side plays on among itself; it starts again: everybody
    w.moscow_down();
    let main_side: Pairs = every_pair(9).into_iter().filter(|&(a, b)| p[a].reach_main && p[b].reach_main).collect();
    assert_eq!(main_side.len(), 30);
    for _ in 0..5 {
        assert_eq!(exchange(&p, &main_side, 3000), (vec![], 0), "Moscow down");
    }
    let (missing, _) = exchange(&p, &every_pair(9), 500);
    assert_eq!(missing.len(), 72 - 30, "nothing crosses without Moscow");
    w.moscow_up();
    settle("Moscow is back", &p, &every_pair(9), 20);
    // (the held launchers stop sending both ways once Moscow has answered them again)
    wait_for("one way again", 15, || p.iter().all(|x| !x.line().both.load(Ordering::Relaxed)));
    all_exact("Moscow is back", &p);
    assert_eq!(w.sockets(), idle + 6);

    // the last one out closes the lobby
    for x in &mut p {
        x.hang_up();
        w.call("POST", &format!("/api/v1/lobbies/{}/leave", id), Some(&x.token), None);
    }
    w.wait_sockets("after the game", idle);
}

#[test]
fn a_cancelled_start_leaves_nothing_and_the_next_one_works() {
    let w = World::start("cancel");
    let idle = w.sockets();
    let mut p = players(&w, "c", &[MAIN_ONLY, MOSCOW_ONLY, MAIN_ONLY]);
    let id = open(&w, &mut p);
    launch(&w, &mut p, id);
    settle("the start", &p, &every_pair(3), 15);
    w.wait_sockets("two legs", idle + 2);
    let old = p[1].line().routes[0].1.clone();
    w.call("POST", &format!("/api/v1/lobbies/{}/cancel", id), Some(&p[1].token), Some(json!({ "why": "Bob's game closed before the battle." })));
    w.wait_sockets("cancelled", idle);
    let want = format!("lobby {} start ended (game closed): 2 of 3 member(s) bound at the main relay, 2 of 2 leg(s) bound at the remote relay, 2 sent game packets through the main relay", id);
    wait_for("the counts in the log", 5, || w.server.line("start ended").is_some());
    assert!(w.server.line("start ended").unwrap().contains(&want), "{:?}", w.server.line("start ended"));
    let file = std::fs::read_to_string(w.data.join("launch-stats.log")).unwrap();
    assert!(file.lines().count() == 1 && file.contains(" class=game_closed ") && !file.contains("leg"), "{}", file);
    launch(&w, &mut p, id);
    assert_ne!(p[1].line().routes[0].1, old, "new tickets");
    settle("the next start", &p, &every_pair(3), 15);
    all_exact("the next start", &p);
    w.wait_sockets("two legs again", idle + 2);
    // the host's leaving closes the lobby
    w.call("POST", &format!("/api/v1/lobbies/{}/leave", id), Some(&p[0].token), None);
    w.wait_sockets("closed", idle);
}

#[test]
fn a_remote_side_member_that_reaches_the_main_relay_too_is_answered_there_when_moscow_is_lost() {
    let mut w = World::start("lost");
    let mut p = players(&w, "l", &[MAIN_ONLY, MOSCOW_ONLY, MOSCOW_ONLY]);
    let id = open(&w, &mut p);
    // (its launcher's eight pings were all lost, but the way is there)
    p[2].reach_main = true;
    launch(&w, &mut p, id);
    settle("the start", &p, &every_pair(3), 15);
    // (until the first leg is up it was answered through the main relay, so it sends both ways for the 10 s after)
    std::thread::sleep(Duration::from_millis(200));
    wait_for("Moscow alone", 15, || !p[2].line().both.load(Ordering::Relaxed));
    all_exact("the start", &p);
    let through_main = |p: &[Player]| p[2].line().got.lock().unwrap().iter().filter(|(from, _, main)| *from == p[0].id && *main).count();
    assert_eq!(through_main(&p), 0, "through Moscow while it works");
    let two: Pairs = vec![(0, 2), (2, 0)];
    let back = |p: &[Player], what: &str| {
        settle(what, p, &every_pair(3), 20);
        // (it keeps sending both ways for 10 s after the last packet through the main relay, and there must be a last one)
        let until = Instant::now() + Duration::from_secs(30);
        while p[2].line().both.load(Ordering::Relaxed) {
            assert!(Instant::now() < until, "{}: it never goes back to Moscow alone", what);
            exchange(p, &every_pair(3), 100);
            std::thread::sleep(Duration::from_millis(50)); // (a game's pace: the relays cap a ticket's bytes a second)
        }
        all_exact(what, p);
        assert_eq!(through_main(p), 0, "{}", what);
    };
    // Moscow lost for this member alone: the legs are up all the time
    p[2].line().reach_moscow.store(false, Ordering::Relaxed);
    settle("its way to Moscow lost", &p, &two, 20);
    p[2].line().reach_moscow.store(true, Ordering::Relaxed);
    back(&p, "its way to Moscow back");
    // Moscow lost for all
    w.moscow_down();
    settle("Moscow lost", &p, &two, 20);
    w.moscow_up();
    back(&p, "Moscow back");
}

// (the reviewer's three)

#[test]
fn moscow_down_at_the_launch_and_back_later() {
    let mut w = World::start("rvdown");
    let mut p = players(&w, "rd", &[MAIN_ONLY, MOSCOW_ONLY, BOTH, MOSCOW_ONLY]);
    let id = open(&w, &mut p);
    w.moscow_down();
    launch(&w, &mut p, id);
    assert!(w.server.line(" relay: ").unwrap().contains("split"));
    std::thread::sleep(Duration::from_secs(12));
    w.moscow_up();
    settle("Moscow came late", &p, &every_pair(4), 20);
}

#[test]
fn forty_starts_and_cancels_leak_nothing() {
    let w = World::start("rvchurn");
    let idle = w.sockets();
    let mut p = players(&w, "rc", &[MAIN_ONLY, MOSCOW_ONLY, MAIN_ONLY, BOTH]);
    let id = open(&w, &mut p);
    for i in 0..40u64 {
        launch(&w, &mut p, id);
        std::thread::sleep(Duration::from_millis(i % 7 * 5));
        w.call("POST", &format!("/api/v1/lobbies/{}/cancel", id), Some(&p[1].token), Some(json!({ "why": "x" })));
    }
    w.wait_sockets("after 40 cancels", idle);
    launch(&w, &mut p, id);
    settle("a start after 40 cancels", &p, &every_pair(4), 15);
    w.call("POST", &format!("/api/v1/lobbies/{}/launched", id), Some(&p[0].token), None);
    // out and in again, faster than the bridge's beat, both sides
    for _ in 0..20 {
        for i in [1, 2] {
            w.call("POST", &format!("/api/v1/lobbies/{}/leave", id), Some(&p[i].token), None);
            let v = w.call("POST", &format!("/api/v1/lobbies/{}/rejoin", id), Some(&p[i].token), Some(json!({ "version": "ui-84", "relay_proto": 1 })));
            p[i].ticket = unhex(&v["ticket"]);
        }
    }
    for i in [1, 2] { p[i].connect(&w, id); }
    settle("after 20 rejoins", &p, &every_pair(4), 15);
    w.wait_sockets("three legs", idle + 3);
    for x in &mut p { x.hang_up(); w.call("POST", &format!("/api/v1/lobbies/{}/leave", id), Some(&x.token), None); }
    w.wait_sockets("over", idle);
}

/// B reaches the main relay, and sends to Moscow, but nothing comes back to it from there (one way broken)
#[test]
fn a_member_whose_way_back_from_moscow_is_broken_is_answered_at_the_main_relay() {
    let w = World::start("rvoneway");
    let mut p = players(&w, "ro", &[MAIN_ONLY, MOSCOW_ONLY]);
    let id = open(&w, &mut p);
    p[1].reach_main = true;
    launch(&w, &mut p, id);
    settle("the start", &p, &every_pair(2), 15);
    // what comes from Moscow is dropped, what goes there arrives: send by hand on Moscow's route
    let l = p[1].line.clone().unwrap();
    l.reach_moscow.store(false, Ordering::Relaxed);
    let l2 = l.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let a = p[0].id as u32;
    std::thread::spawn(move || while !s2.load(Ordering::Relaxed) {
        let _ = l2.sock.send_to(&[&b"S6\x03"[..], &l2.routes[0].1, &a.to_le_bytes(), &[1u8; 60]].concat(), l2.routes[0].0);
        std::thread::sleep(Duration::from_millis(100));
    });
    let until = Instant::now() + Duration::from_secs(25);
    let mut ok = false;
    while Instant::now() < until && !ok {
        exchange(&p, &vec![(1, 0)], 100);
        ok = exchange(&p, &vec![(0, 1)], 150).0.is_empty();
    }
    stop.store(true, Ordering::Relaxed);
    assert!(ok, "A never reaches B, although B is bound at the main relay and sends there");
}
