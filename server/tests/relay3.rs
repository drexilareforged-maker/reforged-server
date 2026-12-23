// Server 0.9.0, relay3: the launchers' API through a remote relay. A main server on this PC with one remote relay listed (its
// address 127.0.0.1, as a relay on this PC connects from), open sign-up, and a remote relay process (src/relaynode.rs) with its API
// forward (src/relayapi.rs). What is proven:
//   - a launcher's connection through the relay reaches the main server's API (plain here; with TLS, the MAIN server's certificate
//     comes through untouched and the launcher's pin holds)
//   - the main server counts each launcher under its own address: two launchers (127.0.0.2 and 127.0.0.3) through one relay have
//     a sign-up limit each; an X-Forwarded-For header through the relay names nothing
//   - a PROXY header from an address that is no listed relay is not read (the request fails, no account is made); from the
//     relay's address, a header that is unsigned, signed with another key, or too old closes the connection; a handmade header
//     with the right key carries its address (two addresses counted apart)
//   - the relay's own sync from the same address, with no header, still works
//   - the relay's limits: per address, a connection that sends nothing, quiet connections
//   - "api": false in relays.json: the relay's headers are refused within a few seconds
//   - GET /api/v1/probe answers 32 KiB
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const KEY_HEX: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn key() -> [u8; 32] {
    sc64_server::remote::unhex32(KEY_HEX).unwrap()
}

struct Main {
    http: SocketAddr,
    data: PathBuf,
    fingerprint: String,
    connections: std::sync::Arc<sc64_server::guard::Connections>,
}

fn free_udp() -> SocketAddr {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
}

fn start(name: &str, relay_udp: SocketAddr, plain: bool) -> Main {
    let data = std::env::temp_dir().join(format!("sc64-server-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("relay-moscow.key"), KEY_HEX).unwrap();
    std::fs::write(data.join("relays.json"), json!({ "relays": [{ "id": "moscow", "addr": relay_udp.to_string(), "key_file": "relay-moscow.key" }] }).to_string()).unwrap();
    std::fs::write(data.join("open_signup"), "").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let d = data.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let cfg = sc64_server::Config { data: d, http: "127.0.0.1:0".parse().unwrap(), relay: "127.0.0.1:0".parse().unwrap(), plain, live_delay: None };
            let r = sc64_server::start(cfg).await.unwrap();
            tx.send((r.http, r.fingerprint, r.connections)).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let (http, fingerprint, connections) = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    Main { http, data, fingerprint, connections }
}

fn relay(m: &Main, udp: SocketAddr, tune: impl FnOnce(&mut sc64_server::relayapi::ApiOpts)) -> sc64_server::relaynode::Running {
    let mut api = sc64_server::relayapi::ApiOpts::new("127.0.0.1:0".parse().unwrap(), m.http, key());
    tune(&mut api);
    let o = sc64_server::relaynode::Opts { listen: udp, main: format!("http://{}", m.http), pin: [0; 32], id: "moscow".into(), key: key(), workers: 1, api: Some(api) };
    sc64_server::relaynode::start(o).unwrap()
}

/// A TCP connection from `from` (an address of this PC's loopback: 127.0.0.1, .2, .3 ...)
fn connect_from(from: &str, to: SocketAddr) -> TcpStream {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    s.bind(&format!("{}:0", from).parse::<SocketAddr>().unwrap().into()).unwrap();
    s.connect_timeout(&to.into(), Duration::from_secs(5)).unwrap();
    let t: TcpStream = s.into();
    t.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    t
}

/// One HTTP/1.1 request over `t` (with `ahead` written first): Some((status, JSON)), None when the connection closed with no answer
fn http(mut t: TcpStream, ahead: &[u8], method: &str, path: &str, extra: &str, body: Option<&Value>) -> Option<(u16, Value)> {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!("{} {} HTTP/1.1\r\nHost: sc64\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}\r\n{}", method, path, body.len(), extra, body);
    let mut all = ahead.to_vec();
    all.extend_from_slice(req.as_bytes());
    if t.write_all(&all).is_err() {
        return None;
    }
    let mut out = Vec::new();
    let _ = t.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out).to_string();
    let status = text.split_whitespace().nth(1)?.parse::<u16>().ok()?;
    let json = text.split_once("\r\n\r\n").map(|x| x.1).and_then(|b| serde_json::from_str(b).ok()).unwrap_or(Value::Null);
    Some((status, json))
}

fn signup(t: TcpStream, ahead: &[u8], name: &str, extra: &str) -> Option<u16> {
    http(t, ahead, "POST", "/api/v1/signup", extra, Some(&json!({ "invite": "", "name": name, "password": format!("{}-secret-pw", name) }))).map(|x| x.0)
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

#[test]
fn launchers_through_the_relay_are_counted_under_their_own_addresses() {
    let udp = free_udp();
    let m = start("relay3limit", udp, true);
    let r = relay(&m, udp, |_| {});
    let api = r.api_addr.unwrap();
    // (the relay's own sync, from the same address and with no header, still works)
    wait_for("the relay's first sync", 10, || r.core.tickets() == 0 && std::fs::read_to_string(m.data.join("relays-status.json")).map_or(false, |t| t.contains("\"healthy\":true")));

    // two launchers through one relay: three accounts a day each
    for i in 0..3 {
        assert_eq!(signup(connect_from("127.0.0.2", api), b"", &format!("Viarelaytwo{}", i), ""), Some(200), "launcher .2, account {}", i);
    }
    assert_eq!(signup(connect_from("127.0.0.2", api), b"", "Viarelaytwo3", ""), Some(429), "a fourth from .2 today");
    // (an X-Forwarded-For header through the relay names no other address)
    assert_eq!(signup(connect_from("127.0.0.2", api), b"", "Viarelaytwo4", "X-Forwarded-For: 203.0.113.50\r\n"), Some(429));
    for i in 0..3 {
        assert_eq!(signup(connect_from("127.0.0.3", api), b"", &format!("Viarelaythree{}", i), ""), Some(200), "launcher .3 is counted apart");
    }
    assert!(m.connections.carried() >= 8, "{}", m.connections.carried());

    // handmade headers from the relay's address (127.0.0.1) with the relay's key: two addresses, counted apart
    let head = |src: &str, k: &[u8; 32], time: i64| sc64_server::proxyproto::encode(src.parse().unwrap(), m.http, k, time);
    let now = sc64_server::db::now();
    for i in 0..3 {
        assert_eq!(signup(connect_from("127.0.0.1", m.http), &head("198.51.100.7:40000", &key(), now), &format!("Handmadeseven{}", i), ""), Some(200));
    }
    assert_eq!(signup(connect_from("127.0.0.1", m.http), &head("198.51.100.7:40001", &key(), now), "Handmadeseven3", ""), Some(429));
    assert_eq!(signup(connect_from("127.0.0.1", m.http), &head("198.51.100.8:40000", &key(), now), "Handmadeeight0", ""), Some(200));

    // from the relay's address: a header signed with another key, too old, or unsigned closes the connection (no answer)
    let refused = m.connections.proxy_refused();
    assert_eq!(signup(connect_from("127.0.0.1", m.http), &head("198.51.100.9:1", &[9u8; 32], now), "Forgedkey0", ""), None);
    assert_eq!(signup(connect_from("127.0.0.1", m.http), &head("198.51.100.9:1", &key(), now - 120), "Oldheader0", ""), None);
    let mut unsigned = head("198.51.100.9:1", &key(), now)[..16 + 12].to_vec();
    unsigned[14..16].copy_from_slice(&12u16.to_be_bytes());
    assert_eq!(signup(connect_from("127.0.0.1", m.http), &unsigned, "Unsigned0", ""), None);
    assert_eq!(m.connections.proxy_refused(), refused + 3);
    // a connection from the relay's address that closes before a whole header (none, or a part of one) is closed and not
    // counted as a bad header (a port check, a launcher gone)
    drop(connect_from("127.0.0.1", m.http));
    {
        let mut part = connect_from("127.0.0.1", m.http);
        let _ = part.write_all(&head("198.51.100.9:1", &key(), now)[..20]);
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(m.connections.proxy_refused(), refused + 3);

    // from an address that is no relay (127.0.0.2 straight to the main server): a good header is not read; the request fails
    let carried = m.connections.carried();
    let got = signup(connect_from("127.0.0.2", m.http), &head("198.51.100.10:1", &key(), now), "Notarelay0", "");
    assert!(got.map_or(true, |s| s == 400), "not taken: {:?}", got);
    assert_eq!(m.connections.carried(), carried, "no header read from a non-relay");
    let db = sc64_server::db::Db::open(&m.data).unwrap();
    for n in ["Notarelay0", "Forgedkey0", "Oldheader0", "Unsigned0", "Viarelaytwo3", "Viarelaytwo4", "Handmadeseven3"] {
        assert!(db.user_by_name(n).is_none(), "{} was made", n);
    }
    assert!(db.user_by_name("Viarelaythree2").is_some() && db.user_by_name("Handmadeeight0").is_some());
    // (straight from .2, with no header: its own address, the direct way as before)
    assert_eq!(http(connect_from("127.0.0.2", m.http), b"", "GET", "/api/v1/info", "", None).map(|x| x.0), Some(200));

    // the probe
    let mut t = connect_from("127.0.0.2", api);
    t.write_all(b"GET /api/v1/probe HTTP/1.1\r\nHost: sc64\r\nConnection: close\r\n\r\n").unwrap();
    let mut out = Vec::new();
    t.read_to_end(&mut out).unwrap();
    let body = out.windows(4).position(|w| w == b"\r\n\r\n").map(|i| out.len() - i - 4).unwrap();
    assert_eq!(body, sc64_server::api::PROBE_BYTES);

    // "api": false: the relay's headers are no longer read (within the server's beat, 5 s)
    sc64_server::remote::set_api(&m.data, false).unwrap();
    // (plain HTTP here: the header is then bytes of a request, refused with 400; over TLS the handshake fails)
    wait_for("the API forward turned off", 12, || matches!(signup(connect_from("127.0.0.2", api), b"", "Afteroff0", ""), None | Some(400)));
    let _ = std::fs::remove_dir_all(&m.data);
}

#[test]
fn the_main_servers_certificate_comes_through_the_relay() {
    let udp = free_udp();
    let m = start("relay3tls", udp, false);
    let r = relay(&m, udp, |_| {});
    let api = r.api_addr.unwrap();
    let pin: [u8; 32] = sc64_server::db::unhex(&m.fingerprint).unwrap().try_into().unwrap();
    // the launcher's pin of the MAIN server's certificate, through the relay's address
    let agent = sc64_server::relaynode::agent("https://x", pin).unwrap();
    let v: Value = agent.get(&format!("https://{}/api/v1/info", api)).call().unwrap().into_json().unwrap();
    assert_eq!(v["relay_proto"], 1);
    // another pin: refused (the relay cannot stand in for the main server)
    let wrong = sc64_server::relaynode::agent("https://x", [1u8; 32]).unwrap();
    assert!(wrong.get(&format!("https://{}/api/v1/info", api)).call().is_err());
    // a PROXY header from a non-relay to the TLS port: TLS refuses it
    let head = sc64_server::proxyproto::encode("198.51.100.7:1".parse().unwrap(), m.http, &key(), sc64_server::db::now());
    let mut t = connect_from("127.0.0.2", m.http);
    t.write_all(&head).unwrap();
    t.write_all(b"\x16\x03\x01\x00\x05hello").unwrap();
    let mut out = Vec::new();
    let _ = t.read_to_end(&mut out);
    assert!(!out.windows(8).any(|w| w == b"HTTP/1.1"), "no answer");
    let _ = std::fs::remove_dir_all(&m.data);
}

#[test]
fn the_relays_limits() {
    let udp = free_udp();
    let m = start("relay3caps", udp, true);
    let r = relay(&m, udp, |a| {
        a.per_address = 2;
        a.first = Duration::from_secs(1);
        a.idle = Duration::from_secs(2);
    });
    let api = r.api_addr.unwrap();
    let counts = r.core.api.get().unwrap().clone();
    // a connection that sends nothing never reaches the main server: closed after `first`
    let before = m.connections.carried();
    let mut silent = connect_from("127.0.0.4", api);
    let t0 = Instant::now();
    let mut b = [0u8; 1];
    assert_eq!(silent.read(&mut b).unwrap_or(0), 0);
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
    assert_eq!(m.connections.carried(), before);
    assert_eq!(counts.silent.load(std::sync::atomic::Ordering::Relaxed), 1);
    // two at once from one address; the third is turned away at once
    let mut held: Vec<TcpStream> = (0..2).map(|_| connect_from("127.0.0.5", api)).collect();
    for h in &mut held {
        h.write_all(b"GET /api/v1/info HTTP/1.1\r\nHost: sc64\r\n\r\n").unwrap();
        let mut buf = [0u8; 512];
        assert!(h.read(&mut buf).unwrap() > 0, "answered");
    }
    let third = signup(connect_from("127.0.0.5", api), b"", "Capped0", "");
    assert_eq!(third, None, "a third from .5");
    assert!(counts.refused.load(std::sync::atomic::Ordering::Relaxed) >= 1);
    assert_eq!(http(connect_from("127.0.0.6", api), b"", "GET", "/api/v1/info", "", None).map(|x| x.0), Some(200), "another address has its own");
    // quiet for `idle`: closed (the two held are kept-alive and quiet)
    let t0 = Instant::now();
    let mut buf = [0u8; 16];
    assert_eq!(held[0].read(&mut buf).unwrap_or(0), 0);
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    wait_for("the places given back", 5, || counts.open.load(std::sync::atomic::Ordering::Relaxed) == 0);
    assert_eq!(http(connect_from("127.0.0.5", api), b"", "GET", "/api/v1/info", "", None).map(|x| x.0), Some(200), ".5 again after its two closed");
    let _ = std::fs::remove_dir_all(&m.data);
}
