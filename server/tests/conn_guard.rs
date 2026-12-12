// The API's connection limits (0.7.5, src/guard.rs) on this PC: the server over TLS on 127.0.0.1 only, in a scratch
// data folder. Slow clients are made here: a TLS hello and nothing more, nothing at all, a finished handshake and
// nothing, a request head a line at a time, a connection left open after a request. Ordinary requests (sign-up,
// sign-in, the status page, the chat's long polls) must still go through, and the slow ones must be closed within
// their limit, no sooner.
use sc64_server::guard::{Connections, Limits, Listen};
use serde_json::{json, Value};
use sha2::Digest;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

struct Server {
    http: SocketAddr,
    data: PathBuf,
    pin: Vec<u8>,
    conns: Arc<Connections>,
}

fn start(name: &str, limits: Limits) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-server-test-guard-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let (tx, rx) = std::sync::mpsc::channel();
    let d = data.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let cfg = sc64_server::Config { data: d, http: "127.0.0.1:0".parse().unwrap(), relay: "127.0.0.1:0".parse().unwrap(), plain: false, live_delay: None };
            let r = sc64_server::start_with(cfg, limits).await.unwrap();
            tx.send((r.http, r.fingerprint, r.connections)).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let (http, fingerprint, conns) = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    Server { http, data, pin: sc64_server::db::unhex(&fingerprint).unwrap(), conns }
}

// The launcher's way: the server's own certificate, pinned by its SHA-256
#[derive(Debug)]
struct Pinned {
    sha256: Vec<u8>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if sha2::Sha256::digest(end_entity.as_ref()).as_slice() == self.sha256.as_slice() {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("not the test server's certificate".into()))
        }
    }
    fn verify_tls12_signature(&self, message: &[u8], cert: &rustls::pki_types::CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, message: &[u8], cert: &rustls::pki_types::CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_client(s: &Server) -> rustls::ClientConnection {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { sha256: s.pin.clone(), provider }))
        .with_no_client_auth();
    rustls::ClientConnection::new(Arc::new(config), rustls::pki_types::ServerName::try_from("sc64-server".to_string()).unwrap()).unwrap()
}

/// A connection from `src` (another loopback address) or from 127.0.0.1
fn connect_from(src: Option<IpAddr>, to: SocketAddr) -> io::Result<TcpStream> {
    let Some(ip) = src else { return TcpStream::connect(to) };
    let rt = tokio::runtime::Builder::new_current_thread().enable_io().build()?;
    let t = rt.block_on(async {
        let s = tokio::net::TcpSocket::new_v4()?;
        s.bind(SocketAddr::new(ip, 0))?;
        s.connect(to).await
    })?;
    let t = t.into_std()?;
    t.set_nonblocking(false)?;
    Ok(t)
}

// --- the slow clients ---

/// Sends the TLS hello, then nothing
fn hello_only(s: &Server) -> TcpStream {
    let mut tcp = TcpStream::connect(s.http).unwrap();
    let mut c = tls_client(s);
    c.write_tls(&mut tcp).unwrap();
    tcp
}

/// Finishes the TLS handshake, then nothing
fn handshaken(s: &Server) -> Tls {
    let mut tcp = TcpStream::connect(s.http).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut c = tls_client(s);
    while c.is_handshaking() {
        c.complete_io(&mut tcp).unwrap();
    }
    rustls::StreamOwned::new(c, tcp)
}

/// For each socket, how long after its opening the server closed it (None: still open when `within` ran out)
fn closed_after(socks: &mut [(TcpStream, Instant)], within: Duration) -> Vec<Option<Duration>> {
    for (t, _) in socks.iter() {
        t.set_nonblocking(true).unwrap();
    }
    let began = Instant::now();
    let mut out = vec![None; socks.len()];
    let mut buf = [0u8; 4096];
    while began.elapsed() < within && out.iter().any(|o| o.is_none()) {
        for (i, (t, opened)) in socks.iter_mut().enumerate() {
            while out[i].is_none() {
                match t.read(&mut buf) {
                    Ok(0) => out[i] = Some(opened.elapsed()),
                    Ok(_) => continue,  // (the server's TLS answer or its session tickets)
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => out[i] = Some(opened.elapsed()),  // (a reset)
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    out
}

fn spread(times: &[Option<Duration>]) -> (usize, Duration, Duration) {
    let closed: Vec<Duration> = times.iter().flatten().copied().collect();
    (closed.len(), closed.iter().min().copied().unwrap_or_default(), closed.iter().max().copied().unwrap_or_default())
}

fn wait_for(what: &str, within: Duration, mut ok: impl FnMut() -> bool) {
    let began = Instant::now();
    while !ok() {
        assert!(began.elapsed() < within, "{} not within {:?}", what, within);
        std::thread::sleep(Duration::from_millis(20));
    }
}

// --- ordinary requests ---

fn find(buf: &[u8], what: &[u8]) -> Option<usize> {
    buf.windows(what.len()).position(|w| w == what)
}

/// One request on an open stream: (status, JSON body); `close` asks the server to close after it
fn send(st: &mut Tls, method: &str, path: &str, token: Option<&str>, body: Option<Value>, close: bool) -> io::Result<(u16, Value)> {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut req = format!("{} {} HTTP/1.1\r\nHost: sc64-server\r\nContent-Length: {}\r\n", method, path, body.len());
    if !body.is_empty() {
        req += "Content-Type: application/json\r\n";
    }
    if let Some(t) = token {
        req += &format!("Authorization: Bearer {}\r\n", t);
    }
    if close {
        req += "Connection: close\r\n";
    }
    req += "\r\n";
    req += &body;
    st.write_all(req.as_bytes())?;
    st.flush()?;
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
    let head_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i + 4;
        }
        let n = st.read(&mut chunk)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse().ok())).unwrap_or(0);
    while buf.len() < head_end + len {
        let n = st.read(&mut chunk)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok((status, serde_json::from_slice(&buf[head_end..head_end + len]).unwrap_or(Value::Null)))
}

/// A request on a new connection of its own, from `src` (None: 127.0.0.1)
fn https(s: &Server, src: Option<IpAddr>, method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> io::Result<(u16, Value)> {
    let tcp = connect_from(src, s.http)?;
    tcp.set_read_timeout(Some(Duration::from_secs(40)))?;
    let mut st = rustls::StreamOwned::new(tls_client(s), tcp);
    send(&mut st, method, path, token, body, true)
}

fn signup(s: &Server, name: &str) -> String {
    let code = sc64_server::db::Db::open(&s.data).unwrap().make_invites(1, "test").remove(0);
    let (st, v) = https(s, None, "POST", "/api/v1/signup", None, Some(json!({ "invite": code, "name": name, "password": format!("{}-secret", name) }))).unwrap();
    assert_eq!(st, 200, "{}", v);
    v["token"].as_str().unwrap().to_string()
}

const SECOND: Duration = Duration::from_secs(1);
const HALF: Duration = Duration::from_millis(500);

// 200 connections from one address that never finish the TLS handshake (100 send the hello only, 100 send nothing),
// with the limits the live server runs: all are held at first (this machine's own address has no per-address limit,
// for the web server's proxy), sign-up, sign-in and the status page go through meanwhile, and every one of the 200 is
// closed at the handshake limit (10 s), none sooner.
#[test]
fn stale_handshakes_closed_at_the_limit_and_others_served() {
    let s = start("stale", Limits::default());
    let mut socks: Vec<(TcpStream, Instant)> = Vec::new();
    for i in 0..200 {
        let opened = Instant::now();
        socks.push((if i % 2 == 0 { hello_only(&s) } else { TcpStream::connect(s.http).unwrap() }, opened));
    }
    wait_for("200 open", 5 * SECOND, || s.conns.open() == 200);
    let lp: IpAddr = "127.0.0.1".parse().unwrap();
    assert_eq!(s.conns.open_from(lp), 200, "127.0.0.1 is not held to the per-address limit by default");

    let token = signup(&s, "Probe01");
    let (st, v) = https(&s, None, "POST", "/api/v1/signin", None, Some(json!({ "name": "Probe01", "password": "Probe01-secret" }))).unwrap();
    assert_eq!((st, v["token"].is_string()), (200, true), "sign-in while 200 are stuck: {}", v);
    let (st, v) = https(&s, None, "GET", "/api/v1/status", Some(&token), None).unwrap();
    assert_eq!(st, 200, "the status page while 200 are stuck: {}", v);
    assert!(s.conns.open() >= 200, "the stale ones were still open while those went through");
    let served = socks[199].1.elapsed();
    assert!(served < sc64_server::guard::HANDSHAKE, "served before any stale one timed out ({:?})", served);

    let times = closed_after(&mut socks, sc64_server::guard::HANDSHAKE + 4 * SECOND);
    let (closed, first, last) = spread(&times);
    println!("200 stale handshakes: {} closed, after {:?} to {:?}", closed, first, last);
    assert_eq!(closed, 200, "every stale connection closed");
    assert!(first >= sc64_server::guard::HANDSHAKE - HALF, "none before the limit: {:?}", first);
    assert!(last <= sc64_server::guard::HANDSHAKE + 3 * HALF, "all by the limit: {:?}", last);
    wait_for("none left on the server", 2 * SECOND, || s.conns.open() == 0);
    let _ = std::fs::remove_dir_all(&s.data);
}

// A finished TLS handshake followed by silence, or by a request head sent a line at a time and never ended: closed at
// the first-request limit (15 s), none sooner, trickled bytes or not. A new request still goes through.
#[test]
fn no_request_in_time_closed_at_the_first_request_limit() {
    let s = start("first", Limits::default());
    let mut socks: Vec<(TcpStream, Instant)> = Vec::new();
    for _ in 0..20 {
        let opened = Instant::now();
        let st = handshaken(&s);
        socks.push((st.sock, opened));
    }
    let slow = std::thread::spawn({
        let mut st = handshaken(&s);
        move || {
            let opened = Instant::now();
            st.sock.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
            let _ = st.write_all(b"GET /api/v1/status HTTP/1.1\r\nHost: sc64-server\r\n");
            let mut buf = [0u8; 256];
            let mut last_line = Instant::now();
            loop {
                if opened.elapsed() > 30 * SECOND {
                    return None;
                }
                if last_line.elapsed() >= 2 * SECOND {
                    let _ = st.write_all(b"X-Slow: 1\r\n");
                    last_line = Instant::now();
                }
                match st.read(&mut buf) {
                    Ok(0) => return Some(opened.elapsed()),
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                    Err(_) => return Some(opened.elapsed()),
                }
            }
        }
    });
    wait_for("21 open", 5 * SECOND, || s.conns.open() == 21);
    let (st, _) = https(&s, None, "GET", "/api/v1/info", None, None).unwrap();
    assert_eq!(st, 200, "an ordinary request meanwhile");

    let times = closed_after(&mut socks, sc64_server::guard::FIRST_REQUEST + 4 * SECOND);
    let (closed, first, last) = spread(&times);
    let slow = slow.join().unwrap();
    println!("20 silent after the handshake: {} closed, after {:?} to {:?}; the head a line at a time: {:?}", closed, first, last, slow);
    assert_eq!(closed, 20);
    assert!(first >= sc64_server::guard::FIRST_REQUEST - HALF && last <= sc64_server::guard::FIRST_REQUEST + 3 * HALF, "{:?} to {:?}", first, last);
    let slow = slow.expect("the head a line at a time was closed");
    assert!(slow >= sc64_server::guard::FIRST_REQUEST - HALF && slow <= sc64_server::guard::FIRST_REQUEST + 3 * HALF, "{:?}", slow);
    wait_for("none left on the server", 2 * SECOND, || s.conns.open() == 0);
    let (st, _) = https(&s, None, "GET", "/api/v1/info", None, None).unwrap();
    assert_eq!(st, 200, "and after");
    let _ = std::fs::remove_dir_all(&s.data);
}

// Keep-alive: a connection left open after its request is closed at the idle limit (60 s), none sooner, while the
// launcher's long polls (the chat's events, 25 s without a byte, twice on one connection) go on as before.
#[test]
fn idle_keep_alive_closed_and_long_polls_kept() {
    let s = start("idle", Limits::default());
    let token = signup(&s, "Probe02");

    // the long polls, on one connection of their own
    let polls = std::thread::spawn({
        let mut st = rustls::StreamOwned::new(tls_client(&s), TcpStream::connect(s.http).unwrap());
        st.sock.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
        let token = token.clone();
        move || {
            let (code, v) = send(&mut st, "GET", "/api/v1/chat/events", Some(&token), None, false).unwrap();
            assert_eq!(code, 200, "{}", v);
            let seq = v["seq"].as_i64().unwrap();
            let mut waited = Vec::new();
            for _ in 0..2 {
                let t = Instant::now();
                let (code, v) = send(&mut st, "GET", &format!("/api/v1/chat/events?after={}&wait=25", seq), Some(&token), None, false).unwrap();
                assert_eq!(code, 200, "a 25 s long poll on the same connection: {}", v);
                waited.push(t.elapsed());
            }
            waited
        }
    });

    // a request, then the connection left open
    let mut st = rustls::StreamOwned::new(tls_client(&s), TcpStream::connect(s.http).unwrap());
    st.sock.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
    let (code, _) = send(&mut st, "GET", "/api/v1/status", Some(&token), None, false).unwrap();
    assert_eq!(code, 200);
    let answered = Instant::now();
    let mut socks = vec![(st.sock, answered)];
    let times = closed_after(&mut socks, sc64_server::guard::IDLE + 5 * SECOND);
    let waited = polls.join().unwrap();
    println!("idle keep-alive closed after {:?}; two long polls on one connection took {:?}", times[0], waited);
    let idle = times[0].expect("the idle connection was closed");
    assert!(idle >= sc64_server::guard::IDLE - HALF && idle <= sc64_server::guard::IDLE + 3 * HALF, "{:?}", idle);
    for w in waited {
        assert!(w >= Duration::from_secs(24), "the long poll really waited: {:?}", w);
    }
    let _ = std::fs::remove_dir_all(&s.data);
}

// At most 64 connections at once from one address (this test holds 127.0.0.1 to it too): of 200, 64 are kept and 136
// are turned away at once with a reset (no file kept for them). Another address is served meanwhile; 127.0.0.1 is
// served again once its connections end.
#[test]
fn per_address_limit_turns_the_rest_away_at_once() {
    let s = start("cap", Limits { loopback_free: false, ..Limits::default() });
    let lp: IpAddr = "127.0.0.1".parse().unwrap();
    let mut socks: Vec<(TcpStream, Instant)> = Vec::new();
    for _ in 0..200 {
        let opened = Instant::now();
        socks.push((TcpStream::connect(s.http).unwrap(), opened));
    }
    wait_for("200 taken", 5 * SECOND, || s.conns.open_from(lp) + s.conns.refused() as usize == 200);
    assert_eq!((s.conns.open_from(lp), s.conns.refused()), (64, 136));
    let times = closed_after(&mut socks, 2 * SECOND);
    let (closed, _, last) = spread(&times);
    println!("200 from one address: {} turned away (the last {:?} after opening), {} kept", closed, last, 200 - closed);
    assert_eq!(closed, 136, "the rest turned away");
    assert!(last < SECOND, "at once: {:?}", last);

    let other: IpAddr = "127.0.0.2".parse().unwrap();
    let (st, _) = https(&s, Some(other), "GET", "/api/v1/info", None, None).expect("another address is served");
    assert_eq!(st, 200);
    assert!(https(&s, None, "GET", "/api/v1/info", None, None).is_err(), "a 65th from the full address is turned away");

    drop(socks);
    wait_for("the address's connections ended", 3 * SECOND, || s.conns.open_from(lp) == 0);
    let (st, _) = https(&s, None, "GET", "/api/v1/info", None, None).expect("served again");
    assert_eq!(st, 200);
    let _ = std::fs::remove_dir_all(&s.data);
}

// Accept failing (out of open files, as on the live server) for 2 s: no busy loop (a handful of tries, the pause
// growing to a second), the server goes on, and a connection that waited in the port's queue meanwhile is answered.
struct Failing {
    inner: tokio::net::TcpListener,
    until: Instant,
    tries: Arc<AtomicUsize>,
}

impl Listen for Failing {
    fn take(&mut self) -> impl Future<Output = io::Result<(tokio::net::TcpStream, SocketAddr)>> + Send {
        let failing = Instant::now() < self.until;
        if failing {
            self.tries.fetch_add(1, Ordering::SeqCst);
        }
        let inner = &self.inner;
        async move {
            if failing {
                Err(io::Error::other("Too many open files (os error 24)"))
            } else {
                inner.accept().await
            }
        }
    }
}

#[test]
fn failed_accepts_waited_out_and_serving_goes_on() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let tries = Arc::new(AtomicUsize::new(0));
    let window = 2 * SECOND;
    let (addr, began) = rt.block_on(async {
        let inner = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = inner.local_addr().unwrap();
        let began = Instant::now();
        let router = axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
        let failing = Failing { inner, until: began + window, tries: tries.clone() };
        tokio::spawn(sc64_server::guard::serve(failing, router, None, Limits::default(), Arc::new(Connections::default())));
        (addr, began)
    });
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(10 * SECOND)).unwrap();
    tcp.write_all(b"GET /ping HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let mut answer = String::new();
    tcp.read_to_string(&mut answer).unwrap();
    let answered = began.elapsed();
    let n = tries.load(Ordering::SeqCst);
    println!("accept failing for {:?}: {} tries, answered after {:?}", window, n, answered);
    assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with("pong"), "{}", answer);
    assert!((3..=12).contains(&n), "a few tries, not a busy loop: {}", n);
    assert!(answered >= window && answered < window + 3 * HALF, "answered soon after: {:?}", answered);
}
