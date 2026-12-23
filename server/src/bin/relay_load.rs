// relay_load: a load generator for the relays (a tool for tests; not installed on any server). It makes accounts and lobbies of
// simulated games on a TEST main server (its data folder is read and written directly; its API is called as launchers call it:
// join, stats, ready, launch), takes each member's remote-relay ticket from the game's relay document, binds one UDP socket per
// member at the remote relay, and has every member send `--pps` packets of `--size` bytes a second to each of the others for
// `--secs` seconds. It counts what arrives, and the time each packet took there and back (this PC's clock at both ends).
//   relay_load --api http://127.0.0.1:16600 --data <test main's data folder> --games 10 [--players 8] [--pps 20] [--size 120] [--secs 10]
//              [--threads 2] [--tag x] [--relay-addr ip:port]     (the address the members bind at: the relay document's, unless said)
use serde_json::{json, Value};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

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
        Err(e) => {
            eprintln!("{} {}: {}", method, url, e);
            std::process::exit(1)
        }
    }
}

struct Member {
    id: i64,
    ticket: Vec<u8>,
    sock: UdpSocket,
}

struct Game {
    members: Vec<Member>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |n: &str| args.iter().position(|a| a == n).and_then(|i| args.get(i + 1).cloned());
    let num = |n: &str, d: u64| opt(n).map(|s| s.parse::<u64>().unwrap_or_else(|_| panic!("{}", n))).unwrap_or(d);
    let (api, data) = (opt("--api").expect("--api"), std::path::PathBuf::from(opt("--data").expect("--data")));
    let (games, players, pps, size, secs, threads) = (num("--games", 1) as usize, num("--players", 8) as usize, num("--pps", 20), num("--size", 120) as usize, num("--secs", 10), num("--threads", 2) as usize);
    let tag = opt("--tag").unwrap_or_else(|| "a".into());
    let size = size.max(24);
    let mut db = sc64_server::db::Db::open(&data).unwrap_or_else(|e| panic!("{}", e));
    let codes = db.make_invites(games * players, "load");
    let url = |p: &str| format!("{}{}", api, p);
    let mut all: Vec<Game> = Vec::new();
    let mut relay_addr: Option<SocketAddr> = opt("--relay-addr").and_then(|a| a.parse().ok());
    for g in 0..games {
        let mut tokens = Vec::new();
        let mut ids = Vec::new();
        for i in 0..players {
            let name = format!("Ld{}g{}p{}", tag, g, i);
            let user = db.signup(Some(&codes[g * players + i]), &name, "not-a-real-hash").unwrap_or_else(|e| panic!("signup {}: {}", name, e));
            tokens.push(db.new_token(user.id));
            ids.push(user.id);
        }
        let slots: Vec<Value> = (0..players).map(|i| if i == 0 { json!({ "kind": "human", "faction": 1, "team": 0 }) } else { json!({ "kind": "open" }) }).collect();
        let (st, made) = call("POST", &url("/api/v1/lobbies"), Some(&tokens[0]), Some(json!({ "name": "Load", "map": "SCMP_009", "max_players": players.max(2), "version": "ui-84", "mode": 2,
            "setup": { "options": {}, "mods": [], "slots": slots } })));
        assert_eq!(st, 200, "{}", made);
        let id = made["lobby"]["id"].as_u64().unwrap();
        for t in &tokens[1..] {
            assert_eq!(call("POST", &url("/api/v1/lobbies/join"), Some(t), Some(json!({ "id": id, "client": 2, "version": "ui-84", "faction": 2 }))).0, 200);
        }
        for t in &tokens {
            let stats = json!({ "cpu": 1000, "ping": 150, "launcher": "load", "relay_proto": 1, "relay_pings": { opt("--relay-id").unwrap_or_else(|| "moscow".into()): 20 } });
            assert_eq!(call("POST", &url(&format!("/api/v1/lobbies/{}/me", id)), Some(t), Some(json!({ "stats": stats }))).0, 200);
        }
        for t in &tokens[1..] {
            call("POST", &url(&format!("/api/v1/lobbies/{}/me", id)), Some(t), Some(json!({ "ready": true })));
        }
        let (_, ev) = call("GET", &url(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&tokens[0]), None);
        let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
        assert_eq!(call("POST", &url(&format!("/api/v1/lobbies/{}/launch", id)), Some(&tokens[0]), Some(json!({ "rev": rev }))).0, 200);
        let mut members = Vec::new();
        for (t, uid) in tokens.iter().zip(&ids) {
            let (st, d) = call("GET", &url(&format!("/api/v1/lobbies/{}/relay", id)), Some(t), None);
            assert_eq!(st, 200, "{}", d);
            if d["relay"].is_null() {
                eprintln!("the game went to the main relay, not a remote one (is `force` set in relays.json, and the relay up?)");
                std::process::exit(2);
            }
            if relay_addr.is_none() {
                relay_addr = d["relay"]["addr"].as_str().and_then(|a| a.parse().ok());
            }
            let sock = UdpSocket::bind("0.0.0.0:0").unwrap();
            sock.set_nonblocking(true).unwrap();
            members.push(Member { id: *uid, ticket: sc64_server::db::unhex(d["relay"]["ticket"].as_str().unwrap()).unwrap(), sock });
        }
        all.push(Game { members });
    }
    let relay = relay_addr.expect("the relay's address");
    println!("{} games of {} players made; relay {}; {} packets/s each to each other player, {} bytes, {} s, {} sender threads", games, players, relay, pps, size, secs, threads);
    // bind everyone (the first time may wait for the relay's table to hold the tickets: it asks the main server at once)
    for g in &all {
        for m in &g.members {
            let bind = [&b"S6\x01"[..], &m.ticket].concat();
            let until = Instant::now() + Duration::from_secs(8);
            let mut buf = [0u8; 64];
            loop {
                m.sock.send_to(&bind, relay).unwrap();
                std::thread::sleep(Duration::from_millis(30));
                if matches!(m.sock.recv_from(&mut buf), Ok((3, _))) {
                    break;
                }
                if Instant::now() > until {
                    eprintln!("a member could not bind: the relay does not know its ticket");
                    std::process::exit(3);
                }
            }
        }
    }
    println!("all bound");
    // the senders: each owns a share of the games
    let t0 = Instant::now();
    let tick = Duration::from_secs_f64(1.0 / pps as f64);
    let total_ticks = secs * pps;
    let chunks: Vec<Vec<Game>> = {
        let mut v: Vec<Vec<Game>> = (0..threads.max(1)).map(|_| Vec::new()).collect();
        for (i, g) in all.into_iter().enumerate() {
            let n = v.len();
            v[i % n].push(g);
        }
        v
    };
    let handles: Vec<_> = chunks
        .into_iter()
        .map(|mine| {
            std::thread::spawn(move || {
                let (mut sent, mut got, mut lat) = (0u64, 0u64, Vec::<u32>::new());
                let mut buf = [0u8; 2048];
                let mut payload = vec![0u8; size];
                for k in 0..total_ticks {
                    let due = t0 + tick * k as u32;
                    while Instant::now() < due {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    for g in &mine {
                        for m in &g.members {
                            for peer in &g.members {
                                if peer.id == m.id {
                                    continue;
                                }
                                payload[..8].copy_from_slice(&(t0.elapsed().as_micros() as u64).to_le_bytes());
                                let pkt = [&b"S6\x03"[..], &m.ticket, &(peer.id as u32).to_le_bytes(), &payload].concat();
                                if m.sock.send_to(&pkt, relay).is_ok() {
                                    sent += 1;
                                }
                            }
                        }
                        for m in &g.members {
                            while let Ok((n, _)) = m.sock.recv_from(&mut buf) {
                                if n >= 7 + 8 && buf[2] == 4 {
                                    got += 1;
                                    let sent_us = u64::from_le_bytes(buf[7..15].try_into().unwrap());
                                    lat.push(((t0.elapsed().as_micros() as u64).saturating_sub(sent_us) / 100) as u32);
                                }
                            }
                        }
                    }
                }
                // (what is still on its way)
                let end = Instant::now() + Duration::from_millis(1500);
                while Instant::now() < end {
                    for g in &mine {
                        for m in &g.members {
                            while let Ok((n, _)) = m.sock.recv_from(&mut buf) {
                                if n >= 7 + 8 && buf[2] == 4 {
                                    got += 1;
                                    let sent_us = u64::from_le_bytes(buf[7..15].try_into().unwrap());
                                    lat.push(((t0.elapsed().as_micros() as u64).saturating_sub(sent_us) / 100) as u32);
                                }
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                (sent, got, lat)
            })
        })
        .collect();
    let (mut sent, mut got, mut lat) = (0u64, 0u64, Vec::<u32>::new());
    for h in handles {
        let (s, g, l) = h.join().unwrap();
        sent += s;
        got += g;
        lat.extend(l);
    }
    lat.sort_unstable();
    let pct = |p: f64| lat.get(((lat.len() as f64 - 1.0) * p) as usize).map_or(0.0, |v| *v as f64 / 10.0);
    println!(
        "RESULT games={} players={} pps={} size={} secs={} sent={} received={} delivered={:.2}% relay_packets_per_s={:.0} wire_bytes_per_s={:.0} latency_ms p50={:.2} p99={:.2} max={:.2}",
        games, players, pps, size, secs, sent, got, got as f64 * 100.0 / sent.max(1) as f64, sent as f64 / secs as f64, sent as f64 * (size + 23) as f64 / secs as f64, pct(0.5), pct(0.99), pct(1.0)
    );
}
