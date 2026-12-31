// The SupCom 64 server (step 6, 2026-11-30). See api.rs for the launchers' API and relay.rs for the games' traffic.
// 0.4.0 (2026-12-01): more.rs (players, ratings, the match history, live replays, the map vault, reports and admins,
// the notice before maintenance, the status page), with records.rs, games.rs, ratings.rs, live.rs and vault.rs.
pub mod api;
pub mod auto;
pub mod bridge;
pub mod chat;
pub mod community;
pub mod db;
pub mod downloads;
pub mod emblems;
pub mod games;
pub mod guard;
pub mod launchlog;
pub mod live;
pub mod lobby;
pub mod mission;
pub mod more;
pub mod problems;
pub mod proxyproto;
pub mod ratings;
pub mod records;
pub mod relay;
pub mod relayapi;
pub mod relaynode;
pub mod remote;
pub mod safety;
pub mod setup;
pub mod social;
pub mod survival;
pub mod campaign;
pub mod vault;
pub mod words;
pub mod zipfile;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct App {
    pub db: Mutex<db::Db>,
    pub lobbies: Arc<Mutex<lobby::Lobbies>>,
    pub data: PathBuf,
    pub relay_port: u16,
    pub tries: Mutex<HashMap<String, Vec<Instant>>>,
    /// (0.6.0) New accounts made from each address in the last day (src/safety.rs)
    pub signups: Mutex<HashMap<String, Vec<Instant>>>,
    pub relay_stats: Arc<Mutex<relay::Stats>>,
    /// Who was heard from when (signed-in calls): the players online, for the status page
    pub seen: Mutex<HashMap<i64, (Instant, Instant)>>,
    pub live: Mutex<live::Live>,
    pub started: Instant,
    /// The notice before maintenance (<data>/notice.json), as last read
    pub notice: Mutex<Option<more::Notice>>,
    /// (0.5.0) The 1v1 queue
    pub queue: Mutex<social::Queue>,
    /// (0.7.0) The chat's newest line, watched by the launchers' long polls (src/chat.rs)
    pub chat_tx: tokio::sync::watch::Sender<i64>,
    /// (0.7.0) Each player's chat lines in the last minute (at most 5 in 10 seconds, 20 a minute)
    pub chat_sent: Mutex<HashMap<i64, Vec<Instant>>>,
    /// (0.7.3) The launchers' problem reports from each address in the last hour (src/problems.rs; memory only)
    pub problem_limits: Mutex<problems::Limits>,
    /// (0.8.0) Reforged Survival's limits (src/survival.rs; memory only)
    pub rsurv_limits: Mutex<survival::Limits>,
    /// (0.9.0) The remote relays and their health (src/remote.rs)
    pub remote: Mutex<remote::Remote>,
    /// (0.9.0, relay3) The API's open connections (src/guard.rs), and the remote relays whose API forward it takes
    pub connections: Arc<guard::Connections>,
}

pub fn hash_password(password: &str) -> String {
    use argon2::password_hash::{rand_core::OsRng, PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    argon2::Argon2::default().hash_password(password.as_bytes(), &salt).map(|h| h.to_string()).unwrap_or_default()
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    PasswordHash::new(hash).map(|h| argon2::Argon2::default().verify_password(password.as_bytes(), &h).is_ok()).unwrap_or(false)
}

/// The server's own certificate (<data>/tls): made on its first start, kept after. The launcher pins its SHA-256
/// (no domain name or certificate authority needed). Returns (cert PEM, key PEM, SHA-256 of the cert's DER, hex).
pub fn tls_identity(data: &Path) -> Result<(Vec<u8>, Vec<u8>, String), String> {
    let dir = data.join("tls");
    let (cert, key, sha) = (dir.join("cert.pem"), dir.join("key.pem"), dir.join("cert.sha256"));
    if !(cert.is_file() && key.is_file() && sha.is_file()) {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let made = rcgen::generate_simple_self_signed(vec!["sc64-server".to_string()]).map_err(|e| e.to_string())?;
        let fingerprint = db::hex(&<sha2::Sha256 as sha2::Digest>::digest(made.cert.der()));
        std::fs::write(&cert, made.cert.pem()).map_err(|e| e.to_string())?;
        std::fs::write(&key, made.key_pair.serialize_pem()).map_err(|e| e.to_string())?;
        std::fs::write(&sha, &fingerprint).map_err(|e| e.to_string())?;
        println!("sc64-server: made a new certificate in {}", dir.display());
    }
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {}", p.display(), e));
    Ok((read(&cert)?, read(&key)?, String::from_utf8_lossy(&read(&sha)?).trim().to_string()))
}

pub struct Config {
    pub data: PathBuf,
    pub http: SocketAddr,
    pub relay: SocketAddr,
    /// Plain HTTP instead of HTTPS (tests on this PC only).
    pub plain: bool,
    /// How far behind live replays are (None: live::DELAY)
    pub live_delay: Option<Duration>,
}

pub struct Running {
    pub http: SocketAddr,
    pub relay: SocketAddr,
    pub fingerprint: String,
    /// (0.7.5) The API's open connections by address (src/guard.rs)
    pub connections: Arc<guard::Connections>,
}

/// Starts the server on the current Tokio runtime and returns where it listens; it runs until the runtime ends.
pub async fn start(cfg: Config) -> Result<Running, String> {
    start_with(cfg, guard::Limits::default()).await
}

/// The same, with the API's connections held to `limits` (src/guard.rs: handshake, first request, idle, per address)
pub async fn start_with(cfg: Config, limits: guard::Limits) -> Result<Running, String> {
    let db = db::Db::open(&cfg.data)?;
    // (0.7.8) an upload cut off by a restart or a crash leaves its part file in the vault's folder; none is in progress now
    if let Ok(dir) = std::fs::read_dir(cfg.data.join("maps")) {
        for e in dir.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("upload-") && n.ends_with(".part") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let relay_socket = Arc::new(tokio::net::UdpSocket::bind(cfg.relay).await.map_err(|e| format!("the relay's port {}: {}", cfg.relay, e))?);
    let relay_addr = relay_socket.local_addr().map_err(|e| e.to_string())?;
    let mut lobbies = lobby::Lobbies::default();
    // (0.8.2) how online starts end, one anonymous line each (launchlog.rs)
    lobbies.launch_log.path = Some(cfg.data.join(launchlog::FILE));
    let lobbies = Arc::new(Mutex::new(lobbies));
    let stats = Arc::new(Mutex::new(relay::Stats::default()));
    // (0.7.5) every connection through src/guard.rs, plain or TLS: time limits, a limit per address, failed accepts
    // waited out; (relay3) made before the App, which tells it the remote relays' addresses
    let connections = Arc::new(guard::Connections::default());
    let mut live = live::Live::default();
    if let Some(d) = cfg.live_delay {
        live.delay = d;
    }
    let app = Arc::new(App {
        db: Mutex::new(db),
        lobbies: lobbies.clone(),
        data: cfg.data.clone(),
        relay_port: relay_addr.port(),
        tries: Mutex::new(HashMap::new()),
        signups: Mutex::new(HashMap::new()),
        relay_stats: stats.clone(),
        seen: Mutex::new(HashMap::new()),
        live: Mutex::new(live),
        started: Instant::now(),
        notice: Mutex::new(None),
        queue: Mutex::new(social::Queue::default()),
        chat_tx: tokio::sync::watch::channel(0i64).0,
        chat_sent: Mutex::new(HashMap::new()),
        problem_limits: Mutex::new(problems::Limits::default()),
        rsurv_limits: Mutex::new(survival::Limits::default()),
        remote: Mutex::new(remote::Remote::default()),
        connections: connections.clone(),
    });
    // (0.9.0) the remote relays: read now, so that the first Launch knows them, and again every few seconds
    remote::refresh(&app);
    more::refresh_emblems(&app);
    more::backfill_replay_lengths(&app);
    more::backfill_lists(app.clone());  // (0.9.2)
    // (0.6.0) old replays let go, at the start and every six hours (src/safety.rs); (0.7.3) and the problem reports
    // older than problems::KEEP_DAYS days (so at least once a day)
    {
        let app = app.clone();
        tokio::spawn(async move {
            loop {
                let (n, lines) = {
                    let db = app.db.lock().unwrap();
                    // (0.8.0) the top of the survival boards keep their replays: marked before the pruning
                    survival::refresh_keep(&db.conn, survival::TOP);
                    campaign::refresh_keep(&db.conn, campaign::TOP);
                    (safety::prune_replays(&db.conn, &app.data), chat::prune(&db.conn))
                };
                if lines > 0 {
                    println!("sc64-server: {} old chat lines let go", lines);
                }
                if n > 0 {
                    println!("sc64-server: {} old replays let go", n);
                }
                let reports = problems::sweep(&app.data, db::now().div_euclid(86_400));
                if reports > 0 {
                    println!("sc64-server: {} problem reports older than {} days let go", reports, problems::KEEP_DAYS);
                }
                tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
            }
        });
    }
    // (0.9.6) the legs of split games, to the remote relay and back
    tokio::spawn(bridge::run(relay_socket.clone(), lobbies.clone(), stats.clone()));
    tokio::spawn(relay::run(relay_socket, lobbies.clone(), stats));
    {
        let app = app.clone();
        tokio::spawn(async move {
            let mut beat = 0u64;
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                beat += 1;
                app.lobbies.lock().unwrap().sweep();
                remote::refresh(&app);
                more::reload_notice(&app);
                social::match_queue(&app);
                if beat % 12 == 0 {
                    more::sweep_minute(&app);
                }
                if beat % 120 == 0 {
                    more::refresh_emblems(&app);  // (ten minutes)
                }
            }
        });
    }
    {
        // (0.9.3) the lobbies that start by themselves (auto.rs), once a second; their list read again when its file changes
        let app = app.clone();
        tokio::spawn(async move {
            let path = app.data.join("auto-lobbies.json");
            let (mut plans, mut seen) = (Vec::new(), None);
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let stamp = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                if stamp != seen {
                    seen = stamp;
                    // (0.9.8: a file that can't be read or is no list changes nothing; one taken away ends them)
                    let read = std::fs::read_to_string(&path);
                    match read.map_err(|e| e.to_string()).and_then(|t| auto::plans(&t, &plans)) {
                        Ok((list, wrong)) => {
                            wrong.iter().for_each(|w| println!("sc64-server: auto-lobbies.json: {}", w));
                            plans = list;
                        }
                        Err(_) if stamp.is_none() => plans = Vec::new(),
                        Err(e) => println!("sc64-server: auto-lobbies.json not taken, the lobbies stay as they were: {}", e),
                    }
                    println!("sc64-server: {} lobbies start by themselves", plans.len());
                }
                auto::beat(&mut app.lobbies.lock().unwrap(), &plans, std::time::Instant::now());
            }
        });
    }
    let router = api::router(app);
    let listener = std::net::TcpListener::bind(cfg.http).map_err(|e| format!("the API's port {}: {}", cfg.http, e))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let http_addr = listener.local_addr().map_err(|e| e.to_string())?;
    let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
    let (tls, fingerprint) = if cfg.plain {
        (None, String::new())
    } else {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (cert, key, fingerprint) = tls_identity(&cfg.data)?;
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem(cert, key).await.map_err(|e| format!("the certificate: {}", e))?;
        (Some(tls), fingerprint)
    };
    tokio::spawn(guard::serve(listener, router, tls, limits, connections.clone()));
    Ok(Running { http: http_addr, relay: relay_addr, fingerprint, connections })
}
