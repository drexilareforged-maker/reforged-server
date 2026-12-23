// (server 0.9.0, relay3) A remote relay's API forward: `sc64-server relay ... --api-listen 0.0.0.0:16502`. A launcher whose route
// to the main server's API is blocked or throttled (some countries' networks) tries its mirrors (launcher/online.json "mirrors"),
// one of which is this. Each TCP connection that comes here goes on to the main server's API port, byte for byte, both ways: the
// TLS inside is the launcher's own with the main server, under the main server's certificate, which the launcher pins as it
// always does. This relay never sees what is in it (no account, no token, no password), and cannot change it unnoticed.
// In front of the first byte it puts a PROXY v2 header with the launcher's address, signed with this relay's key
// (src/proxyproto.rs), so that the main server counts each launcher under its own address (the sign-up limit, the sign-in tries,
// the limit of connections per address) and not all of them under this relay's.
// Limits here: at most `max` connections at once, and `per_address` from one address; the launcher's first bytes within
// `first` (a connection that sends nothing never reaches the main server); none moved either way for `idle` closes it. The log
// has counts only (once a minute, with the relay's line): no player's address is written anywhere.
use crate::guard::Connections;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

pub const MAX: usize = 2000;
pub const PER_ADDRESS: usize = 64;
/// The launcher's first bytes (its TLS hello) within this
pub const FIRST: Duration = Duration::from_secs(10);
/// The main server reached within this
pub const CONNECT: Duration = Duration::from_secs(5);
/// Nothing moved either way for this long: closed (more than the launchers' long polls, 25 s, and the main server's own 60 s)
pub const IDLE: Duration = Duration::from_secs(90);

#[derive(Clone, Debug)]
pub struct ApiOpts {
    pub listen: SocketAddr,
    /// the main server's API (ip:port)
    pub main: SocketAddr,
    pub key: [u8; 32],
    pub max: usize,
    pub per_address: usize,
    pub first: Duration,
    pub idle: Duration,
}

impl ApiOpts {
    pub fn new(listen: SocketAddr, main: SocketAddr, key: [u8; 32]) -> ApiOpts {
        ApiOpts { listen, main, key, max: MAX, per_address: PER_ADDRESS, first: FIRST, idle: IDLE }
    }
}

/// Counts (no addresses)
#[derive(Default)]
pub struct ApiCounts {
    pub open: AtomicU64,
    pub total: AtomicU64,
    /// over `max` or `per_address`
    pub refused: AtomicU64,
    /// the main server not reached
    pub main_failed: AtomicU64,
    /// nothing came from the launcher in time
    pub silent: AtomicU64,
    pub bytes_up: AtomicU64,
    pub bytes_down: AtomicU64,
}

impl ApiCounts {
    pub fn json(&self) -> serde_json::Value {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        serde_json::json!({ "open": g(&self.open), "total": g(&self.total), "refused": g(&self.refused), "main_failed": g(&self.main_failed),
                            "silent": g(&self.silent), "bytes_up": g(&self.bytes_up), "bytes_down": g(&self.bytes_down) })
    }
}

/// The main server's API address from its URL ("https://host:port"): resolved once, IPv4 first
pub fn main_addr(url: &str) -> Result<SocketAddr, String> {
    use std::net::ToSocketAddrs;
    let rest = url.split("://").nth(1).ok_or("the main server's address is scheme://host:port")?;
    let hostport = rest.split('/').next().unwrap_or("");
    let with_port = if hostport.rsplit(':').next().map_or(false, |p| p.parse::<u16>().is_ok()) && !hostport.ends_with(']') {
        hostport.to_string()
    } else {
        format!("{}:{}", hostport, if url.starts_with("https://") { 443 } else { 80 })
    };
    let addrs: Vec<SocketAddr> = with_port.to_socket_addrs().map_err(|e| format!("the main server's address {}: {}", with_port, e))?.collect();
    addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).copied().ok_or_else(|| format!("the main server's address {}: no address", with_port))
}

/// The stream, its last byte's time kept (ms since `t0`)
struct Touch<S> {
    inner: S,
    t0: tokio::time::Instant,
    last: Arc<AtomicU64>,
}

impl<S> Touch<S> {
    fn touch(&self) {
        self.last.store(self.t0.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Touch<S> {
    fn poll_read(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            this.touch();
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Touch<S> {
    fn poll_write(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let r = std::pin::Pin::new(&mut this.inner).poll_write(cx, buf);
        if matches!(r, std::task::Poll::Ready(Ok(n)) if n > 0) {
            this.touch();
        }
        r
    }
    fn poll_flush(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }
    fn poll_shutdown(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// One launcher's connection, to its end
async fn forward(mut client: TcpStream, peer: SocketAddr, o: Arc<ApiOpts>, counts: Arc<ApiCounts>) {
    let _ = client.set_nodelay(true);
    let mut first = vec![0u8; 16 * 1024];
    let n = match tokio::time::timeout(o.first, client.read(&mut first)).await {
        Ok(Ok(n)) if n > 0 => n,
        _ => {
            counts.silent.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let mut up = match tokio::time::timeout(CONNECT, TcpStream::connect(o.main)).await {
        Ok(Ok(s)) => s,
        _ => {
            counts.main_failed.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let _ = up.set_nodelay(true);
    let here = client.local_addr().unwrap_or(o.listen);
    let mut head = crate::proxyproto::encode(peer, here, &o.key, crate::db::now());
    head.extend_from_slice(&first[..n]);
    drop(first);
    if up.write_all(&head).await.is_err() {
        counts.main_failed.fetch_add(1, Ordering::Relaxed);
        return;
    }
    counts.bytes_up.fetch_add(n as u64, Ordering::Relaxed);
    let t0 = tokio::time::Instant::now();
    let last = Arc::new(AtomicU64::new(0));
    let mut a = Touch { inner: client, t0, last: last.clone() };
    let mut b = Touch { inner: up, t0, last: last.clone() };
    let copy = tokio::io::copy_bidirectional(&mut a, &mut b);
    tokio::pin!(copy);
    loop {
        let until = t0 + Duration::from_millis(last.load(Ordering::Relaxed)) + o.idle;
        tokio::select! {
            r = copy.as_mut() => {
                if let Ok((u, d)) = r {
                    counts.bytes_up.fetch_add(u, Ordering::Relaxed);
                    counts.bytes_down.fetch_add(d, Ordering::Relaxed);
                }
                return;
            }
            _ = tokio::time::sleep_until(until) => {
                if tokio::time::Instant::now() >= t0 + Duration::from_millis(last.load(Ordering::Relaxed)) + o.idle {
                    return;  // (quiet too long: both closed)
                }
            }
        }
    }
}

async fn serve(listener: TcpListener, o: Arc<ApiOpts>, counts: Arc<ApiCounts>) {
    let table = Arc::new(Connections::default());
    let total = Arc::new(tokio::sync::Semaphore::new(o.max));
    let mut pause = crate::guard::Pause::default();
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(x) => {
                pause.reset();
                x
            }
            Err(e) if crate::guard::passing(&e) => continue,
            Err(_) => {
                tokio::time::sleep(pause.next()).await;
                continue;
            }
        };
        let (Ok(place), Some(slot)) = (total.clone().try_acquire_owned(), table.take(peer.ip(), o.per_address)) else {
            let _ = tcp.set_zero_linger();
            counts.refused.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        counts.total.fetch_add(1, Ordering::Relaxed);
        counts.open.fetch_add(1, Ordering::Relaxed);
        let (o, counts) = (o.clone(), counts.clone());
        tokio::spawn(async move {
            let (_place, _slot) = (place, slot);
            forward(tcp, peer, o, counts.clone()).await;
            counts.open.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

/// Listens (now: the port's error comes back at once) and forwards on a thread of its own; returns where it listens.
pub fn start(o: ApiOpts) -> Result<(SocketAddr, Arc<ApiCounts>), String> {
    let std_listener = std::net::TcpListener::bind(o.listen).map_err(|e| format!("the API forward's port {}: {}", o.listen, e))?;
    std_listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let addr = std_listener.local_addr().map_err(|e| e.to_string())?;
    let counts = Arc::new(ApiCounts::default());
    let c = counts.clone();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("relay-api").enable_all().build().map_err(|e| e.to_string())?;
    std::thread::Builder::new()
        .name("relay-api".into())
        .spawn(move || {
            rt.block_on(async move {
                match TcpListener::from_std(std_listener) {
                    Ok(l) => serve(l, Arc::new(o), c).await,
                    Err(e) => eprintln!("sc64-server relay: the API forward: {}", e),
                }
            })
        })
        .map_err(|e| e.to_string())?;
    Ok((addr, counts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_main_servers_address_from_its_url() {
        assert_eq!(main_addr("https://127.0.0.1:16500").unwrap(), "127.0.0.1:16500".parse().unwrap());
        assert_eq!(main_addr("http://127.0.0.1:9/").unwrap(), "127.0.0.1:9".parse().unwrap());
        assert_eq!(main_addr("https://127.0.0.1").unwrap().port(), 443);
        assert!(main_addr("127.0.0.1:16500").is_err());
    }
}
