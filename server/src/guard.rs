// The API's connections (0.7.5, 2026-12-11). Every connection to the API's port comes through here before the router.
// Server 0.7.4 ran out of open files: one remote address kept opening connections that sent a TLS hello and then
// nothing, nothing closed them, and once a thousand were open no one could connect (sign-in, lobbies, online games,
// updates). Now, whatever the firewall in front does:
//   - at most `per_address` connections at once from one address; more are closed as soon as they are taken (this
//     machine's own address is not counted: the web server here passes the launchers' second route on to us);
//   - the TLS handshake done within `handshake`;
//   - the first request's head in within `first_request` of the connection (a connection that never asks, or asks a
//     byte at a time, is closed);
//   - at most `idle` without a byte either way: between requests, or while a request waits on the other side. The
//     launchers' long polls wait 25 s at most (lobby and chat events) and downloads move all the time, so they go on
//     as before; HTTP/1.1 also has hyper's own limit for a request head after the first (the same `idle`);
//   - an accept that fails (out of open files and the like) is said once a minute, tried again after a short pause
//     that grows to a second, and never ends the server.
use axum::extract::ConnectInfo;
use axum::Router;
use axum_server::accept::Accept;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use hyper::body::Incoming;
use hyper::Request;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

/// The TLS handshake's time at most
pub const HANDSHAKE: Duration = Duration::from_secs(10);
/// From the connection to its first request's head, at most
pub const FIRST_REQUEST: Duration = Duration::from_secs(15);
/// Without a byte either way, at most (more than the longest long poll, 25 s)
pub const IDLE: Duration = Duration::from_secs(60);
/// Connections at once from one address, at most
pub const PER_ADDRESS: usize = 64;
/// A failed accept: the first pause, and the longest
const PAUSE_FIRST: Duration = Duration::from_millis(50);
const PAUSE_MOST: Duration = Duration::from_secs(1);
/// How often a repeated problem is said in the log
pub const SAY_EVERY: Duration = Duration::from_secs(60);
/// After `idle`, the time a connection gets to finish on its own before it is dropped
const CLOSE_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct Limits {
    pub handshake: Duration,
    pub first_request: Duration,
    pub idle: Duration,
    pub per_address: usize,
    /// This machine's own addresses (127.0.0.1, ::1) not held to `per_address`: the web server on it passes the
    /// launchers' second route on to the API, all from 127.0.0.1
    pub loopback_free: bool,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { handshake: HANDSHAKE, first_request: FIRST_REQUEST, idle: IDLE, per_address: PER_ADDRESS, loopback_free: true }
    }
}

/// The open connections by address (and those turned away)
#[derive(Default)]
pub struct Connections {
    open: Mutex<HashMap<IpAddr, usize>>,
    refused: AtomicU64,
}

impl Connections {
    /// All open connections
    pub fn open(&self) -> usize {
        self.open.lock().unwrap().values().sum()
    }
    /// Those from one address
    pub fn open_from(&self, ip: IpAddr) -> usize {
        self.open.lock().unwrap().get(&ip.to_canonical()).copied().unwrap_or(0)
    }
    /// Connections closed at once for being over the limit, since the start
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
    /// A place for one more connection from `ip`, unless it has `most` open already
    pub fn take(self: &Arc<Self>, ip: IpAddr, most: usize) -> Option<Slot> {
        let ip = ip.to_canonical();
        let mut open = self.open.lock().unwrap();
        let n = open.entry(ip).or_insert(0);
        if *n >= most {
            if *n == 0 {
                open.remove(&ip);
            }
            drop(open);
            self.refused.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        *n += 1;
        Some(Slot { table: self.clone(), ip })
    }
}

/// One open connection's place; given back when the connection ends, however it ends
pub struct Slot {
    table: Arc<Connections>,
    ip: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.table.open.lock().unwrap();
        if let Some(n) = open.get_mut(&self.ip) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                open.remove(&self.ip);
            }
        }
    }
}

/// A problem said at most once every `every`, with how many times it happened since it was last said
pub struct Throttle {
    every: Duration,
    said: Option<Instant>,
    count: u64,
}

impl Throttle {
    pub fn new(every: Duration) -> Throttle {
        Throttle { every, said: None, count: 0 }
    }
    /// One more time; Some(times since it was last said) when it is time to say it
    pub fn note(&mut self, now: Instant) -> Option<u64> {
        self.count += 1;
        if self.said.map_or(true, |t| now.duration_since(t) >= self.every) {
            self.said = Some(now);
            let n = self.count;
            self.count = 0;
            Some(n)
        } else {
            None
        }
    }
}

/// An error that belongs to one connection or one packet only (it went away before it was taken, or Windows' report of
/// an earlier send that found no one): go on at once. Anything else (out of open files, of memory, of buffers) is
/// the machine's and waits a little before the next try.
pub fn passing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused | io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

/// The pause after a failed accept: short at first, twice as long each time to `PAUSE_MOST`, short again after a success
pub struct Pause(Duration);

impl Default for Pause {
    fn default() -> Pause {
        Pause(PAUSE_FIRST)
    }
}

impl Pause {
    pub fn next(&mut self) -> Duration {
        let d = self.0;
        self.0 = (self.0 * 2).min(PAUSE_MOST);
        d
    }
    pub fn reset(&mut self) {
        self.0 = PAUSE_FIRST;
    }
}

/// Where connections come from: the API's port (a test puts failures in between)
pub trait Listen: Send + 'static {
    fn take(&mut self) -> impl Future<Output = io::Result<(TcpStream, SocketAddr)>> + Send;
}

impl Listen for TcpListener {
    fn take(&mut self) -> impl Future<Output = io::Result<(TcpStream, SocketAddr)>> + Send {
        self.accept()
    }
}

/// Serves the router on every connection `listener` gives, over TLS when `tls` is given, under `limits`. Runs for good.
pub async fn serve<L: Listen>(mut listener: L, router: Router, tls: Option<RustlsConfig>, limits: Limits, table: Arc<Connections>) {
    let mut builder = Builder::new(TokioExecutor::new());
    builder.http1().timer(TokioTimer::new()).header_read_timeout(limits.idle);
    builder.http2().timer(TokioTimer::new());
    let builder = Arc::new(builder);
    let acceptor = tls.map(|c| RustlsAcceptor::new(c).handshake_timeout(limits.handshake));
    let limits = Arc::new(limits);
    let (mut failed, mut refused, mut pause) = (Throttle::new(SAY_EVERY), Throttle::new(SAY_EVERY), Pause::default());
    loop {
        let (tcp, peer) = match listener.take().await {
            Ok(x) => {
                pause.reset();
                x
            }
            Err(e) if passing(&e) => continue,
            Err(e) => {
                if let Some(n) = failed.note(Instant::now()) {
                    eprintln!("sc64-server: the API couldn't take a connection ({}), {} time(s) since this was last said; still serving, trying again", e, n);
                }
                tokio::time::sleep(pause.next()).await;
                continue;
            }
        };
        let ip = peer.ip().to_canonical();
        let most = if limits.loopback_free && ip.is_loopback() { usize::MAX } else { limits.per_address };
        let Some(slot) = table.take(ip, most) else {
            // (closed at once with a reset: no file kept for it, nothing left waiting on either side)
            let _ = tcp.set_zero_linger();
            drop(tcp);
            if let Some(n) = refused.note(Instant::now()) {
                println!("sc64-server: {} connection(s) turned away since this was last said: over {} at once from one address", n, limits.per_address);
            }
            continue;
        };
        let (builder, router, acceptor, limits) = (builder.clone(), router.clone(), acceptor.clone(), limits.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let opened = tokio::time::Instant::now();
            match acceptor {
                Some(acceptor) => {
                    // (the acceptor has the same limit inside; this one holds whatever it does)
                    if let Ok(Ok((tls, ()))) = tokio::time::timeout(limits.handshake, acceptor.accept(tcp, ())).await {
                        connection(tls, peer, opened, &builder, router, &limits).await;
                    }
                }
                None => connection(tcp, peer, opened, &builder, router, &limits).await,
            }
        });
    }
}

/// When the connection last moved a byte, and whether a request has come
struct Seen {
    opened: tokio::time::Instant,
    /// milliseconds from `opened`
    moved: AtomicU64,
    asked: AtomicBool,
}

impl Seen {
    fn touch(&self) {
        self.moved.store(self.opened.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    fn last(&self) -> tokio::time::Instant {
        self.opened + Duration::from_millis(self.moved.load(Ordering::Relaxed))
    }
}

/// The stream, marking every byte it moves
struct Watched<S> {
    inner: S,
    seen: Arc<Seen>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let r = Pin::new(&mut this.inner).poll_read(cx, buf);
        if matches!(r, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            this.seen.touch();
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.inner).poll_write(cx, buf);
        if matches!(r, Poll::Ready(Ok(n)) if n > 0) {
            this.seen.touch();
        }
        r
    }
    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        if matches!(r, Poll::Ready(Ok(n)) if n > 0) {
            this.seen.touch();
        }
        r
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// One connection's HTTP (1.1 or 2), until it ends or a limit closes it
async fn connection<S>(io: S, peer: SocketAddr, opened: tokio::time::Instant, builder: &Builder<TokioExecutor>, router: Router, limits: &Limits)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let seen = Arc::new(Seen { opened, moved: AtomicU64::new(0), asked: AtomicBool::new(false) });
    let service = {
        let seen = seen.clone();
        hyper::service::service_fn(move |mut req: Request<Incoming>| {
            seen.asked.store(true, Ordering::Relaxed);
            // (the handlers that limit by address read it as before)
            req.extensions_mut().insert(ConnectInfo(peer));
            let mut router = router.clone();
            tower_service::Service::call(&mut router, req)
        })
    };
    let conn = builder.serve_connection_with_upgrades(TokioIo::new(Watched { inner: io, seen: seen.clone() }), service);
    tokio::pin!(conn);
    loop {
        let asked = seen.asked.load(Ordering::Relaxed);
        let quiet_until = seen.last() + limits.idle;
        let until = if asked { quiet_until } else { quiet_until.min(opened + limits.first_request) };
        tokio::select! {
            _ = conn.as_mut() => return,
            _ = tokio::time::sleep_until(until) => {
                let now = tokio::time::Instant::now();
                if !seen.asked.load(Ordering::Relaxed) && now >= opened + limits.first_request {
                    return;  // (no request in time: dropped, closed)
                }
                if now >= seen.last() + limits.idle {
                    // (quiet too long: HTTP/2 is told to go away, HTTP/1.1 between requests closes at once)
                    conn.as_mut().graceful_shutdown();
                    let _ = tokio::time::timeout(CLOSE_GRACE, conn.as_mut()).await;
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn said_once_a_minute_with_the_count() {
        let mut t = Throttle::new(SAY_EVERY);
        let t0 = Instant::now();
        assert_eq!(t.note(t0), Some(1), "the first time is said at once");
        let mut said = 0;
        for i in 1..1000u64 {
            if t.note(t0 + Duration::from_millis(i * 50)).is_some() {
                said += 1;
            }
        }
        assert_eq!(said, 0, "999 more in 50 s: nothing said");
        assert_eq!(t.note(t0 + SAY_EVERY), Some(1000), "a minute on: said, with all 1,000 since");
        assert_eq!(t.note(t0 + SAY_EVERY + Duration::from_secs(1)), None);
    }

    #[test]
    fn pause_grows_to_a_second_and_starts_again() {
        let mut p = Pause::default();
        let got: Vec<u64> = (0..8).map(|_| p.next().as_millis() as u64).collect();
        assert_eq!(got, vec![50, 100, 200, 400, 800, 1000, 1000, 1000]);
        p.reset();
        assert_eq!(p.next(), Duration::from_millis(50));
    }

    #[test]
    fn which_failures_pass() {
        for k in [io::ErrorKind::ConnectionAborted, io::ErrorKind::ConnectionReset, io::ErrorKind::Interrupted] {
            assert!(passing(&io::Error::from(k)), "{:?}", k);
        }
        // (out of open files: EMFILE / ENFILE are no kind of their own)
        assert!(!passing(&io::Error::other("Too many open files (os error 24)")));
        assert!(!passing(&io::Error::from(io::ErrorKind::OutOfMemory)));
    }

    #[test]
    fn places_per_address() {
        let table = Arc::new(Connections::default());
        let (a, b): (IpAddr, IpAddr) = ("192.0.2.1".parse().unwrap(), "192.0.2.2".parse().unwrap());
        let held: Vec<Slot> = (0..3).map(|_| table.take(a, 3).unwrap()).collect();
        assert!(table.take(a, 3).is_none(), "a fourth from the same address");
        assert_eq!(table.refused(), 1);
        let other = table.take(b, 3).expect("another address has its own");
        assert_eq!((table.open_from(a), table.open_from(b), table.open()), (3, 1, 4));
        // (an IPv4 address seen as IPv6 is the same address)
        assert!(table.take("::ffff:192.0.2.1".parse().unwrap(), 3).is_none());
        drop(held);
        drop(other);
        assert_eq!(table.open(), 0, "given back when they end");
        assert!(table.open.lock().unwrap().is_empty(), "nothing kept for addresses gone");
        assert!(table.take(a, 3).is_some());
    }
}
