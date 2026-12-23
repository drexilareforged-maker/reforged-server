// (server 0.9.0) A remote relay: `sc64-server relay --listen 0.0.0.0:16503 --main https://<main>:16500 --main-cert <pem> --id moscow
// --key-file /etc/sc64/relay.key [--workers N]`. The main server's relay (relay.rs) carries a game through the main server's
// lobbies; this one carries it from a different place (nearer the players) and holds NOTHING of its own: no accounts, no
// database, no player data, no files but its key. Everything it knows is a table of tickets, each with the lobby and the member
// it belongs to, which it polls from the main server (remote.rs: POST /api/v1/relay/sync every 3 s, signed with HMAC-SHA256
// under this relay's own secret, over HTTPS with the main server's certificate pinned). The packets are the same as the main
// relay's (relay.rs): 1 BIND, 3 DATA, 4 FROM, 5 PING and 6 PONG, with the same ticket protocol, so a launcher uses either the
// same way. A ticket here is one the main server made for THIS relay for that game (never the main relay's), and a ticket the
// table doesn't hold is dropped (and, at most once a second, makes the relay ask the main server again: a game that has just
// launched needs no wait for the next poll). What it carries is sealed by the launchers (the keys never come here), so it
// can drop or delay a packet but not read or forge one.
// One UDP socket per worker thread, all on the same port (SO_REUSEPORT on Linux: the kernel gives each sender one worker), the
// table shared read-mostly. The log has counts only: no player's address at all.
// (relay3) With --api-listen it also forwards the launchers' API connections to the main server (src/relayapi.rs: TLS passed
// through untouched, the launcher's address in a signed PROXY v2 header in front), for launchers that cannot reach it directly.
use crate::relay::{BIND, BOUND, DATA, FROM, MAGIC, MAX_PAYLOAD, MAX_RATE, PING, PINGS_PER_SECOND, PONG};
use crate::remote;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

/// How often the relay polls the main server, and the least time between two polls the arrival of an unknown ticket makes
pub const POLL_EVERY: Duration = Duration::from_secs(3);
pub const KICK_EVERY: Duration = Duration::from_secs(1);
/// The table's size at most (a main server never sends more than this: a lobby has 16 members)
const MAX_TICKETS: usize = 50_000;

pub struct Opts {
    pub listen: SocketAddr,
    /// "https://host:port" (or "http://127.0.0.1:port" for a main server on the same machine, the tests')
    pub main: String,
    /// the main server's certificate's SHA-256
    pub pin: [u8; 32],
    pub id: String,
    pub key: [u8; 32],
    pub workers: usize,
    /// (relay3) the API forward: where it listens and where the main server's API is (None: no API forward)
    pub api: Option<crate::relayapi::ApiOpts>,
}

struct Entry {
    lobby: u64,
    user: i64,
    /// where this member's launcher last sent from (IPv4 and port; 0: not yet)
    addr: AtomicU64,
    rate: Mutex<(Instant, usize)>,
}

const BOUND_FLAG: u64 = 1 << 48;

fn enc(a: SocketAddrV4) -> u64 {
    BOUND_FLAG | ((u32::from(*a.ip()) as u64) << 16) | a.port() as u64
}

fn dec(v: u64) -> Option<SocketAddrV4> {
    (v & BOUND_FLAG != 0).then(|| SocketAddrV4::new(std::net::Ipv4Addr::from(((v >> 16) & 0xffff_ffff) as u32), (v & 0xffff) as u16))
}

#[derive(Default)]
struct Table {
    by_ticket: HashMap<[u8; 16], Arc<Entry>>,
    by_member: HashMap<(u64, i64), Arc<Entry>>,
}

/// What a packet needs done (the workers' I/O is outside `Core::handle`, which is why it can be tested without sockets)
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Drop,
    /// send `out` to this address
    Send(SocketAddrV4),
}

#[derive(Default)]
pub struct Counts {
    pub forwarded: AtomicU64,
    pub dropped: AtomicU64,
    pub unknown: AtomicU64,
    pub binds: AtomicU64,
    pub pings: AtomicU64,
    /// the game packets' bytes taken in (DATA, whole datagrams) and sent on (FROM, whole datagrams): for bytes a second a player
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
}

pub struct Core {
    table: RwLock<Table>,
    pub counts: Counts,
    kick: (Mutex<Option<Instant>>, Condvar),
    workers: usize,
    /// (relay3) the API forward's counts, when it runs
    pub api: std::sync::OnceLock<Arc<crate::relayapi::ApiCounts>>,
}

pub type Pings = HashMap<IpAddr, (Instant, u32)>;

impl Core {
    pub fn new(workers: usize) -> Core {
        Core { table: RwLock::new(Table::default()), counts: Counts::default(), kick: (Mutex::new(None), Condvar::new()), workers, api: std::sync::OnceLock::new() }
    }

    /// The main server's list now: tickets that are in it stay with the address they were bound from, others go, new ones come.
    pub fn set_tickets(&self, list: &[([u8; 16], u64, i64)]) {
        let list = &list[..list.len().min(MAX_TICKETS)];
        let old = self.table.read().unwrap();
        let mut t = Table::default();
        for &(ticket, lobby, user) in list {
            let e = match old.by_ticket.get(&ticket) {
                Some(e) if e.lobby == lobby && e.user == user => e.clone(),
                _ => Arc::new(Entry { lobby, user, addr: AtomicU64::new(0), rate: Mutex::new((Instant::now(), 0)) }),
            };
            t.by_member.insert((lobby, user), e.clone());
            t.by_ticket.insert(ticket, e);
        }
        drop(old);
        *self.table.write().unwrap() = t;
    }

    pub fn tickets(&self) -> usize {
        self.table.read().unwrap().by_ticket.len()
    }

    /// Asks the sync thread to poll now (a ticket the table doesn't hold arrived), at most once in KICK_EVERY
    fn kick_sync(&self, now: Instant) {
        let mut k = self.kick.0.lock().unwrap();
        if k.map_or(true, |t| now.duration_since(t) >= KICK_EVERY) {
            *k = Some(now);
            self.kick.1.notify_one();
        }
    }

    /// One datagram from `from`. The reply or the forwarded packet is written into `out`, and where it goes is returned.
    pub fn handle(&self, pkt: &[u8], from: SocketAddrV4, now: Instant, pings: &mut Pings, out: &mut Vec<u8>) -> Action {
        let n = pkt.len();
        out.clear();
        if n == 11 && &pkt[..2] == MAGIC && pkt[2] == PING {
            if pings.len() > 10_000 {
                pings.retain(|_, p| now.duration_since(p.0) < Duration::from_secs(2));
            }
            let p = pings.entry(IpAddr::V4(*from.ip())).or_insert((now, 0));
            if now.duration_since(p.0) >= Duration::from_secs(1) {
                *p = (now, 0);
            }
            p.1 += 1;
            if p.1 > PINGS_PER_SECOND {
                return Action::Drop;
            }
            out.extend_from_slice(MAGIC);
            out.push(PONG);
            out.extend_from_slice(&pkt[3..11]);
            self.counts.pings.fetch_add(1, Ordering::Relaxed);
            return Action::Send(from);
        }
        if n < 19 || &pkt[..2] != MAGIC {
            return Action::Drop;
        }
        let kind = pkt[2];
        let mut ticket = [0u8; 16];
        ticket.copy_from_slice(&pkt[3..19]);
        let t = self.table.read().unwrap();
        let Some(e) = t.by_ticket.get(&ticket) else {
            drop(t);
            self.counts.unknown.fetch_add(1, Ordering::Relaxed);
            self.kick_sync(now);
            return Action::Drop;
        };
        {
            let mut r = e.rate.lock().unwrap();
            if now.duration_since(r.0) >= Duration::from_secs(1) {
                *r = (now, 0);
            }
            r.1 += n;
            if r.1 > MAX_RATE {
                self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                return Action::Drop;
            }
        }
        e.addr.store(enc(from), Ordering::Relaxed);
        match kind {
            BIND => {
                self.counts.binds.fetch_add(1, Ordering::Relaxed);
                out.extend_from_slice(&[MAGIC[0], MAGIC[1], BOUND]);
                Action::Send(from)
            }
            DATA if n >= 23 && n - 23 <= MAX_PAYLOAD => {
                let to = u32::from_le_bytes([pkt[19], pkt[20], pkt[21], pkt[22]]) as i64;
                let target = if to == e.user { None } else { t.by_member.get(&(e.lobby, to)).and_then(|x| dec(x.addr.load(Ordering::Relaxed))) };
                let sender = e.user as u32;
                drop(t);
                match target {
                    Some(addr) => {
                        out.extend_from_slice(MAGIC);
                        out.push(FROM);
                        out.extend_from_slice(&sender.to_le_bytes());
                        out.extend_from_slice(&pkt[23..]);
                        self.counts.forwarded.fetch_add(1, Ordering::Relaxed);
                        self.counts.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
                        self.counts.bytes_out.fetch_add(out.len() as u64, Ordering::Relaxed);
                        Action::Send(addr)
                    }
                    None => {
                        self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                        Action::Drop
                    }
                }
            }
            _ => Action::Drop,
        }
    }

    fn stats_json(&self) -> Value {
        let c = &self.counts;
        let mut v = json!({ "forwarded": c.forwarded.load(Ordering::Relaxed), "dropped": c.dropped.load(Ordering::Relaxed), "unknown": c.unknown.load(Ordering::Relaxed),
                "binds": c.binds.load(Ordering::Relaxed), "pings": c.pings.load(Ordering::Relaxed), "bytes_in": c.bytes_in.load(Ordering::Relaxed),
                "bytes_out": c.bytes_out.load(Ordering::Relaxed), "tickets": self.tickets(), "workers": self.workers });
        if let Some(a) = self.api.get() {
            v["api"] = a.json();
        }
        v
    }
}

/// The SHA-256 of the first certificate in a PEM file (what the main server's launchers pin too)
pub fn pin_of_pem(pem: &[u8]) -> Result<[u8; 32], String> {
    use rustls::pki_types::pem::PemObject;
    use sha2::Digest;
    let cert = rustls::pki_types::CertificateDer::from_pem_slice(pem).map_err(|e| format!("no certificate in that file: {}", e))?;
    Ok(sha2::Sha256::digest(cert.as_ref()).into())
}

#[derive(Debug)]
struct Pinned {
    sha256: [u8; 32],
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
        use sha2::Digest;
        if sha2::Sha256::digest(end_entity.as_ref()).as_slice() == self.sha256.as_slice() {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("this isn't the main server this relay was given (its certificate differs)".into()))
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

pub fn agent(main: &str, pin: [u8; 32]) -> Result<ureq::Agent, String> {
    let mut b = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(5)).timeout_read(Duration::from_secs(10)).timeout_write(Duration::from_secs(10));
    if main.starts_with("https://") {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned { sha256: pin, provider }))
            .with_no_client_auth();
        b = b.tls_config(Arc::new(config));
    } else if !main.starts_with("http://127.0.0.1") && !main.starts_with("http://localhost") {
        return Err("the main server must be reached over HTTPS".into());
    }
    Ok(b.build())
}

/// One poll: what to send and what came back. Ok(Some(list, hash)) the new list; Ok(None) the same as held.
fn sync_once(agent: &ureq::Agent, o: &Opts, core: &Core, have: &str) -> Result<Option<(Vec<([u8; 16], u64, i64)>, String)>, String> {
    let body = json!({ "have": have, "stats": core.stats_json() }).to_string();
    let time = crate::db::now();
    let mac = crate::db::hex(&remote::mac(&o.key, &o.id, time, body.as_bytes()));
    let url = format!("{}/api/v1/relay/sync", o.main.trim_end_matches('/'));
    let res = agent.post(&url).set("X-Relay-Id", &o.id).set("X-Relay-Time", &time.to_string()).set("X-Relay-Mac", &mac).set("Content-Type", "application/json").send_string(&body);
    let v: Value = match res {
        Ok(r) => r.into_json().map_err(|e| format!("the main server's answer: {}", e))?,
        Err(ureq::Error::Status(code, r)) => {
            let why = r.into_json::<Value>().ok().and_then(|v| v["error"].as_str().map(String::from)).unwrap_or_default();
            return Err(format!("the main server refused the sync ({}): {}", code, why));
        }
        Err(e) => return Err(format!("the main server could not be reached: {}", e)),
    };
    if let Some(t) = v["time"].as_i64() {
        if (t - crate::db::now()).abs() > 10 {
            eprintln!("sc64-server relay: this machine's clock differs from the main server's by {} s (calls are refused past {} s)", (t - crate::db::now()).abs(), remote::SYNC_WINDOW);
        }
    }
    if v["same"] == true {
        return Ok(None);
    }
    let mut list = Vec::new();
    for t in v["tickets"].as_array().ok_or("the main server's answer has no tickets")? {
        let ticket: [u8; 16] = t[0].as_str().and_then(crate::db::unhex).and_then(|b| b.try_into().ok()).ok_or("a ticket that isn't 16 bytes")?;
        list.push((ticket, t[1].as_u64().ok_or("a ticket without a lobby")?, t[2].as_i64().ok_or("a ticket without a member")?));
    }
    Ok(Some((list, v["have"].as_str().unwrap_or("").to_string())))
}

fn sync_loop(core: Arc<Core>, o: Arc<Opts>) {
    let agent = match agent(&o.main, o.pin) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("sc64-server relay: {}", e);
            std::process::exit(1);
        }
    };
    let (mut have, mut up, mut said) = (String::new(), false, None::<Instant>);
    loop {
        match sync_once(&agent, &o, &core, &have) {
            Ok(r) => {
                if !up {
                    println!("sc64-server relay {}: in sync with the main server", o.id);
                    up = true;
                }
                if let Some((list, hash)) = r {
                    core.set_tickets(&list);
                    have = hash;
                }
            }
            Err(e) => {
                // (said at most every 30 s; the tickets held stay in use, so games under way go on while the main server restarts)
                up = false;
                if said.map_or(true, |t| t.elapsed() > Duration::from_secs(30)) {
                    eprintln!("sc64-server relay {}: {} (the tickets held stay in use)", o.id, e);
                    said = Some(Instant::now());
                }
            }
        }
        let (lock, cv) = &core.kick;
        let _ = cv.wait_timeout(lock.lock().unwrap(), POLL_EVERY).unwrap();
    }
}

fn open_socket(listen: SocketAddr, share: bool) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(listen), Type::DGRAM, Some(Protocol::UDP))?;
    #[cfg(unix)]
    if share {
        s.set_reuse_port(true)?;
    }
    #[cfg(not(unix))]
    let _ = share;
    let _ = s.set_recv_buffer_size(4 << 20);
    let _ = s.set_send_buffer_size(4 << 20);
    s.bind(&listen.into())?;
    Ok(s.into())
}

fn worker(core: Arc<Core>, socket: UdpSocket) {
    let mut buf = vec![0u8; 2048];
    let mut out = Vec::with_capacity(2048);
    let mut pings = Pings::new();
    loop {
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(x) => x,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::Interrupted) => continue,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let SocketAddr::V4(from) = from else { continue };
        if let Action::Send(to) = core.handle(&buf[..n], from, Instant::now(), &mut pings, &mut out) {
            let _ = socket.send_to(&out, SocketAddr::V4(to));
        }
    }
}

pub struct Running {
    pub core: Arc<Core>,
    pub addr: SocketAddr,
    /// (relay3) where the API forward listens
    pub api_addr: Option<SocketAddr>,
}

/// Opens the sockets and starts the worker and sync threads; returns at once.
pub fn start(o: Opts) -> Result<Running, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let workers = o.workers.clamp(1, 16);
    // (workers share a port only where the kernel splits the senders among them: Linux; elsewhere one)
    let workers = if cfg!(unix) { workers } else { 1 };
    let core = Arc::new(Core::new(workers));
    let mut addr = o.listen;
    let mut sockets = Vec::new();
    for i in 0..workers {
        let s = open_socket(if i == 0 { o.listen } else { addr }, workers > 1).map_err(|e| format!("the relay's port {}: {}", o.listen, e))?;
        if i == 0 {
            addr = s.local_addr().map_err(|e| e.to_string())?;
        }
        sockets.push(s);
    }
    for (i, s) in sockets.into_iter().enumerate() {
        let c = core.clone();
        std::thread::Builder::new().name(format!("relay-{}", i)).spawn(move || worker(c, s)).map_err(|e| e.to_string())?;
    }
    // (relay3) the API forward, when asked for
    let api_addr = match &o.api {
        Some(a) => {
            let (at, counts) = crate::relayapi::start(a.clone())?;
            let _ = core.api.set(counts);
            Some(at)
        }
        None => None,
    };
    let o = Arc::new(o);
    {
        let (c, o) = (core.clone(), o.clone());
        std::thread::Builder::new().name("relay-sync".into()).spawn(move || sync_loop(c, o)).map_err(|e| e.to_string())?;
    }
    println!("sc64-server relay {}: carrying games on UDP {} with {} worker(s); polling {}", o.id, addr, workers, o.main);
    if let (Some(at), Some(a)) = (api_addr, &o.api) {
        println!("sc64-server relay {}: forwarding the API on TCP {} to the main server's {} (at most {} at once, {} from one address)", o.id, at, a.main, a.max, a.per_address);
    }
    Ok(Running { core, addr, api_addr })
}

/// `sc64-server relay`: runs until it is stopped. A line of counts a minute (no addresses).
pub fn run(o: Opts) -> Result<(), String> {
    let id = o.id.clone();
    let r = start(o)?;
    let mut last = (0u64, 0u64);
    loop {
        std::thread::sleep(Duration::from_secs(60));
        let c = &r.core.counts;
        let (f, d) = (c.forwarded.load(Ordering::Relaxed), c.dropped.load(Ordering::Relaxed));
        let api = r.core.api.get().map(|a| format!("; API connections: {} open, {} in all, {} refused (over the limits), {} the main server not reached", a.open.load(Ordering::Relaxed), a.total.load(Ordering::Relaxed), a.refused.load(Ordering::Relaxed), a.main_failed.load(Ordering::Relaxed))).unwrap_or_default();
        println!("sc64-server relay {}: {} tickets; in the last minute {} packets forwarded, {} dropped ({} from tickets it doesn't hold, in all){}", id, r.core.tickets(), f - last.0, d - last.1, c.unknown.load(Ordering::Relaxed), api);
        last = (f, d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(std::net::Ipv4Addr::new(198, 51, 100, 7), port)
    }

    fn data(ticket: [u8; 16], to: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![b'S', b'6', DATA];
        p.extend_from_slice(&ticket);
        p.extend_from_slice(&to.to_le_bytes());
        p.extend_from_slice(payload);
        p
    }

    fn bind(ticket: [u8; 16]) -> Vec<u8> {
        let mut p = vec![b'S', b'6', BIND];
        p.extend_from_slice(&ticket);
        p
    }

    fn core() -> (Core, Pings, Vec<u8>) {
        let c = Core::new(1);
        // lobby 5: members 1, 2, 3; lobby 6: member 9
        c.set_tickets(&[([1; 16], 5, 1), ([2; 16], 5, 2), ([3; 16], 5, 3), ([9; 16], 6, 9)]);
        (c, Pings::new(), Vec::new())
    }

    #[test]
    fn a_bound_member_gets_what_a_member_of_its_lobby_sends() {
        let (c, mut p, mut out) = core();
        let now = Instant::now();
        assert_eq!(c.handle(&bind([1; 16]), a(1001), now, &mut p, &mut out), Action::Send(a(1001)));
        assert_eq!(out, vec![b'S', b'6', BOUND]);
        // member 2 sends to 1: 1 is bound, so it is forwarded as FROM 2
        c.handle(&bind([2; 16]), a(1002), now, &mut p, &mut out);
        assert_eq!(c.handle(&data([2; 16], 1, b"hello"), a(1002), now, &mut p, &mut out), Action::Send(a(1001)));
        assert_eq!(out, [&[b'S', b'6', FROM][..], &2u32.to_le_bytes(), b"hello"].concat());
        // to a member that never bound, to itself, to a member of another lobby, to nobody: dropped
        assert_eq!(c.handle(&data([2; 16], 3, b"x"), a(1002), now, &mut p, &mut out), Action::Drop);
        assert_eq!(c.handle(&data([2; 16], 2, b"x"), a(1002), now, &mut p, &mut out), Action::Drop);
        c.handle(&bind([9; 16]), a(1009), now, &mut p, &mut out);
        assert_eq!(c.handle(&data([2; 16], 9, b"x"), a(1002), now, &mut p, &mut out), Action::Drop, "another lobby's member");
        assert_eq!(c.handle(&data([2; 16], 77, b"x"), a(1002), now, &mut p, &mut out), Action::Drop);
    }

    #[test]
    fn an_unknown_or_foreign_ticket_is_refused_and_a_known_one_follows_the_list() {
        let (c, mut p, mut out) = core();
        let now = Instant::now();
        // a ticket the main server never gave this relay (for instance the main relay's own ticket for the same member)
        assert_eq!(c.handle(&bind([0xaa; 16]), a(1), now, &mut p, &mut out), Action::Drop);
        assert_eq!(c.handle(&data([0xaa; 16], 1, b"x"), a(1), now, &mut p, &mut out), Action::Drop);
        assert_eq!(c.counts.unknown.load(Ordering::Relaxed), 2);
        // a packet that is not ours, too short, or with a kind that does not exist
        assert_eq!(c.handle(b"hello there, this is not a game packet", a(1), now, &mut p, &mut out), Action::Drop);
        assert_eq!(c.handle(&bind([1; 16])[..18], a(1), now, &mut p, &mut out), Action::Drop);
        let mut odd = bind([1; 16]);
        odd[2] = 9;
        assert_eq!(c.handle(&odd, a(1), now, &mut p, &mut out), Action::Drop);
        // the list changes: member 1 stays (and stays bound), 2 goes, 4 comes
        c.handle(&bind([1; 16]), a(1001), now, &mut p, &mut out);
        c.set_tickets(&[([1; 16], 5, 1), ([4; 16], 5, 4)]);
        assert_eq!(c.tickets(), 2);
        assert_eq!(c.handle(&bind([2; 16]), a(1002), now, &mut p, &mut out), Action::Drop, "a ticket the list dropped");
        c.handle(&bind([4; 16]), a(1004), now, &mut p, &mut out);
        assert_eq!(c.handle(&data([4; 16], 1, b"y"), a(1004), now, &mut p, &mut out), Action::Send(a(1001)), "1 kept its bound address");
        // the same ticket now for another lobby's member: a different entry, not bound
        c.set_tickets(&[([1; 16], 7, 1), ([4; 16], 5, 4)]);
        assert_eq!(c.handle(&data([4; 16], 1, b"y"), a(1004), now, &mut p, &mut out), Action::Drop);
    }

    #[test]
    fn rates_and_pings_are_capped() {
        let (c, mut p, mut out) = core();
        let now = Instant::now();
        c.handle(&bind([1; 16]), a(1001), now, &mut p, &mut out);
        c.handle(&bind([2; 16]), a(1002), now, &mut p, &mut out);
        let big = vec![0u8; 1400];
        let sent = (0..1000).filter(|_| c.handle(&data([2; 16], 1, &big), a(1002), now, &mut p, &mut out) != Action::Drop).count();
        assert!(sent > 300 && sent < 400, "{} packets of 1,423 bytes pass in a second: {} KB cap", sent, MAX_RATE / 1024);
        // a second later it passes again
        assert_ne!(c.handle(&data([2; 16], 1, &big), a(1002), now + Duration::from_millis(1100), &mut p, &mut out), Action::Drop);
        // a payload larger than the cap is dropped
        assert_eq!(c.handle(&data([2; 16], 1, &vec![0u8; MAX_PAYLOAD + 1]), a(1002), now + Duration::from_secs(5), &mut p, &mut out), Action::Drop);
        // pings: answered, at most 50 a second an address
        let mut ping = vec![b'S', b'6', PING];
        ping.extend_from_slice(&[7u8; 8]);
        let ok = (0..80).filter(|_| c.handle(&ping, a(5), now, &mut p, &mut out) != Action::Drop).count();
        assert_eq!(ok, PINGS_PER_SECOND as usize);
        assert_eq!(c.handle(&ping, a(5), now + Duration::from_secs(2), &mut p, &mut out), Action::Send(a(5)));
        assert_eq!(out[2], PONG);
    }

    #[test]
    fn a_pem_certificate_gives_its_der_hash() {
        let made = rcgen::generate_simple_self_signed(vec!["sc64-server".to_string()]).unwrap();
        let want: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(made.cert.der()).into();
        assert_eq!(pin_of_pem(made.cert.pem().as_bytes()).unwrap(), want);
        assert!(pin_of_pem(b"not a certificate").is_err());
    }
}
