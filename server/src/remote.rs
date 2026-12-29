// (server 0.9.0) The second relay. A remote relay (src/relaynode.rs, `sc64-server relay ...`, for example in Moscow) carries
// the games' UDP traffic for the lobbies the main server assigns to it. It holds no accounts, no database and no player
// data: it knows only which ticket belongs to which lobby member, and it learns that from the main server over HTTPS
// (POST /api/v1/relay/sync, signed with HMAC-SHA256 under the relay's own secret key, within a time window, each call once).
// This file is the main server's side and what both sides share:
//   - the list of remote relays (<data>/relays.json), their health (a relay that has not synced for DOWN_AFTER is down) and
//     the one switch that turns them off
//   - the sync's signature and its checks (bad signature, old time, replayed call)
//   - the choice of relay for a game, from every member's measured ping to each relay (a pure function: `choose`)
//   - a game's keys: the traffic of a game is sealed by the launchers (ChaCha20-Poly1305), one key for each ordered pair of
//     players, so that neither relay can read or forge it. The keys reach the launchers over HTTPS only (GET
//     /api/v1/lobbies/{id}/relay), and the relays never see them.
//   - a remote relay's own tickets: a remote relay gets tickets of its own for a game, never the main relay's, so a stolen
//     remote ticket is no use at the main relay (where the fallback goes).
//   - (relay3) a remote relay's API forward: the launchers that cannot reach this server's API reach it through a relay
//     (src/relayapi.rs), which puts each launcher's own address in front of its connection (a PROXY v2 header, signed with the
//     relay's key: src/proxyproto.rs). src/guard.rs reads such a header only from the address of a relay listed here
//     ("api_from", or the IP of its "addr"), while "api" is on (it is unless set false).
use crate::lobby::Lobbies;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

/// What a launcher says (stats.relay_proto) when it speaks the sealed format and can use a remote relay (the next launcher after 0.23.6 and
/// later; an older launcher sends nothing, and its game stays on the main relay in the plain format).
pub const PROTO: u64 = 1;
/// A signed call's time may differ from this server's clock by this many seconds at most, and the same call is taken once.
pub const SYNC_WINDOW: i64 = 30;
/// A relay that has not synced for this long is down: no game is given to it.
pub const DOWN_AFTER: Duration = Duration::from_secs(15);
/// A remote relay must beat the main relay by this many ms (of the game's worst path) to be chosen.
pub const DEFAULT_MARGIN_MS: u32 = 30;
pub const CONF_FILE: &str = "relays.json";
pub const STATUS_FILE: &str = "relays-status.json";
const MAC_LABEL: &[u8] = b"sc64-relay-sync\n";

#[derive(Clone, Debug)]
pub struct RelayConf {
    pub id: String,
    /// "ip:port", as the launchers reach it
    pub addr: String,
    pub key: [u8; 32],
    /// (relay3) the address its API forward's connections come from: "api_from", or the IP of `addr`
    pub api_from: std::net::IpAddr,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub enabled: bool,
    pub margin_ms: u32,
    /// "force": true: every game of new launchers goes to the best remote relay that is up, whatever the pings say (to try a relay
    /// with a few friends, and the tests on this PC, where every relay is as near as the main one)
    pub force: bool,
    /// (relay3) the relays' API forward taken (their PROXY headers read): on unless "api": false. Apart from `enabled` (the
    /// games' relays), so that the games can be taken off a relay while its launchers still reach the API through it.
    pub api: bool,
    pub relays: Vec<RelayConf>,
}

impl Default for Config {
    fn default() -> Config {
        Config { enabled: false, margin_ms: DEFAULT_MARGIN_MS, force: false, api: true, relays: Vec::new() }
    }
}

fn plain_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 16 && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

pub fn unhex32(s: &str) -> Option<[u8; 32]> {
    crate::db::unhex(s.trim()).and_then(|b| b.try_into().ok())
}

/// <data>/relays.json: { "enabled": true, "margin_ms": 30, "api": true, "relays": [{ "id": "moscow", "addr": "203.0.113.5:16503", "key_file": "relay-moscow.key" }] }
/// (relay3) A relay whose API forward's connections come from another address than its UDP one: "api_from": "203.0.113.6".
/// A key file holds 64 hex digits (32 random bytes; tools/relay.ps1 -Key makes it); a relative path is inside <data>.
/// No file: no remote relays. Err: what is wrong (the caller keeps what it had).
pub fn load_config(data: &Path) -> Result<Config, String> {
    let text = match std::fs::read_to_string(data.join(CONF_FILE)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(format!("{}: {}", CONF_FILE, e)),
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {}", CONF_FILE, e))?;
    let mut c = Config { enabled: v["enabled"].as_bool().unwrap_or(true), margin_ms: v["margin_ms"].as_u64().map(|m| m.min(1000) as u32).unwrap_or(DEFAULT_MARGIN_MS), force: v["force"].as_bool().unwrap_or(false), api: v["api"].as_bool().unwrap_or(true), relays: Vec::new() };
    for r in v["relays"].as_array().cloned().unwrap_or_default() {
        let id = r["id"].as_str().unwrap_or("").to_string();
        if !plain_id(&id) {
            return Err(format!("{}: a relay's id is 1 to 16 of a-z 0-9 - _", CONF_FILE));
        }
        let addr = r["addr"].as_str().unwrap_or("").to_string();
        if !addr.parse::<std::net::SocketAddrV4>().is_ok() {
            return Err(format!("{}: relay {}: the address is ip:port (IPv4)", CONF_FILE, id));
        }
        let kf = r["key_file"].as_str().unwrap_or("");
        let path = if Path::new(kf).is_absolute() { Path::new(kf).to_path_buf() } else { data.join(kf) };
        let key = std::fs::read_to_string(&path).ok().and_then(|t| unhex32(&t)).ok_or_else(|| format!("{}: relay {}: its key file {} is missing or not 64 hex digits", CONF_FILE, id, kf))?;
        if c.relays.iter().any(|x| x.id == id) {
            return Err(format!("{}: relay {} is listed twice", CONF_FILE, id));
        }
        let api_from = match r["api_from"].as_str() {
            Some(a) => a.trim().parse::<std::net::IpAddr>().map_err(|_| format!("{}: relay {}: api_from is an IP address", CONF_FILE, id))?,
            None => addr.parse::<std::net::SocketAddrV4>().map(|a| std::net::IpAddr::V4(*a.ip())).map_err(|e| e.to_string())?,
        };
        c.relays.push(RelayConf { id, addr, key, api_from });
    }
    Ok(c)
}

// --- the sync's signature ---

/// HMAC-SHA256 over the label, the relay's id, the time and the body: what a sync carries in X-Relay-Mac (hex).
pub fn mac(key: &[u8; 32], id: &str, time: i64, body: &[u8]) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("any key length");
    m.update(MAC_LABEL);
    m.update(id.as_bytes());
    m.update(b"\n");
    m.update(time.to_string().as_bytes());
    m.update(b"\n");
    m.update(body);
    m.finalize().into_bytes().to_vec()
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SyncError {
    Unknown,
    BadMac,
    Stale,
    Replay,
}

impl SyncError {
    pub fn message(self) -> &'static str {
        match self {
            SyncError::Unknown | SyncError::BadMac => "That call isn't signed by a relay of this server.",
            SyncError::Stale => "That call's time is too far from this server's clock: the relay's clock or the call is off.",
            SyncError::Replay => "That exact call was made before.",
        }
    }
}

#[derive(Default)]
pub struct Health {
    pub last_sync: Option<Instant>,
    pub syncs: u64,
    /// the list the relay holds now (its hash)
    pub have: String,
    /// what the relay told of itself with its last sync (packets, binds, workers; no player data)
    pub stats: Value,
}

#[derive(Default)]
pub struct Remote {
    pub conf: Config,
    pub conf_err: Option<String>,
    pub health: HashMap<String, Health>,
    seen: VecDeque<(Instant, Vec<u8>)>,
}

/// What the lobbies need to know to give a game a relay: whether remote relays are on, which are up, the margin.
#[derive(Clone, Debug, Default)]
pub struct RelayPolicy {
    pub enabled: bool,
    pub margin_ms: u32,
    pub force: bool,
    pub relays: Vec<PolicyRelay>,
}

#[derive(Clone, Debug)]
pub struct PolicyRelay {
    pub id: String,
    pub addr: String,
    pub healthy: bool,
    /// when it counts as down if no sync comes before (the policy is refreshed only every few seconds)
    pub until: Option<Instant>,
}

impl Remote {
    pub fn reload(&mut self, data: &Path) {
        match load_config(data) {
            Ok(c) => {
                self.conf = c;
                self.conf_err = None;
            }
            Err(e) => {
                if self.conf_err.as_deref() != Some(&e) {
                    eprintln!("sc64-server: {} (the remote relays stay as they were)", e);
                }
                self.conf_err = Some(e);
            }
        }
    }

    pub fn healthy(&self, id: &str, now: Instant) -> bool {
        self.health.get(id).and_then(|h| h.last_sync).map_or(false, |t| now.duration_since(t) < DOWN_AFTER)
    }

    pub fn policy(&self, now: Instant) -> RelayPolicy {
        RelayPolicy {
            enabled: self.conf.enabled,
            margin_ms: self.conf.margin_ms,
            force: self.conf.force,
            relays: self.conf.relays.iter().map(|r| PolicyRelay { id: r.id.clone(), addr: r.addr.clone(), healthy: self.healthy(&r.id, now), until: self.health.get(&r.id).and_then(|h| h.last_sync).map(|t| t + DOWN_AFTER) }).collect(),
        }
    }

    /// A sync call's checks, in this order: a relay of ours, its signature, its time, never seen before. The call is
    /// remembered only when it passes. `unix` is this server's clock now.
    pub fn check_sync(&mut self, id: &str, time: i64, mac_hex: &str, body: &[u8], unix: i64, now: Instant) -> Result<(), SyncError> {
        let conf = self.conf.relays.iter().find(|r| r.id == id).ok_or(SyncError::Unknown)?;
        let given = crate::db::unhex(mac_hex).ok_or(SyncError::BadMac)?;
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&conf.key).expect("any key length");
        m.update(MAC_LABEL);
        m.update(id.as_bytes());
        m.update(b"\n");
        m.update(time.to_string().as_bytes());
        m.update(b"\n");
        m.update(body);
        m.verify_slice(&given).map_err(|_| SyncError::BadMac)?;
        if (unix - time).abs() > SYNC_WINDOW {
            return Err(SyncError::Stale);
        }
        while self.seen.front().map_or(false, |(t, _)| now.duration_since(*t) > Duration::from_secs(2 * SYNC_WINDOW as u64 + 5)) {
            self.seen.pop_front();
        }
        if self.seen.iter().any(|(_, m)| *m == given) {
            return Err(SyncError::Replay);
        }
        self.seen.push_back((now, given));
        Ok(())
    }

    pub fn note_sync(&mut self, id: &str, have: String, stats: Value, now: Instant) {
        let h = self.health.entry(id.to_string()).or_default();
        let was_down = h.last_sync.map_or(true, |t| now.duration_since(t) >= DOWN_AFTER);
        h.last_sync = Some(now);
        h.syncs += 1;
        h.have = have;
        h.stats = stats;
        if was_down {
            println!("sc64-server: remote relay {} is up", id);
        }
    }

    /// The relays a launcher may measure and be given: those that are up, when remote relays are on (GET /api/v1/info)
    pub fn public(&self, now: Instant) -> Value {
        if !self.conf.enabled {
            return json!([]);
        }
        json!(self.conf.relays.iter().filter(|r| self.healthy(&r.id, now)).map(|r| json!({ "id": r.id, "addr": r.addr })).collect::<Vec<_>>())
    }

    /// (relay3) The addresses whose PROXY headers src/guard.rs reads, with the keys of the relays there (none while "api" is off)
    pub fn api_relays(&self) -> HashMap<std::net::IpAddr, Vec<[u8; 32]>> {
        let mut out: HashMap<std::net::IpAddr, Vec<[u8; 32]>> = HashMap::new();
        if self.conf.api {
            for r in &self.conf.relays {
                out.entry(r.api_from).or_default().push(r.key);
            }
        }
        out
    }

    /// <data>/relays-status.json, for `sc64-server relays`
    pub fn status_json(&self, now: Instant, unix: i64) -> Value {
        json!({
            "written": unix, "enabled": self.conf.enabled, "margin_ms": self.conf.margin_ms, "force": self.conf.force, "api": self.conf.api, "config_error": self.conf_err,
            "relays": self.conf.relays.iter().map(|r| {
                let h = self.health.get(&r.id);
                json!({ "id": r.id, "addr": r.addr, "healthy": self.healthy(&r.id, now), "syncs": h.map_or(0, |h| h.syncs),
                        "last_sync_secs": h.and_then(|h| h.last_sync).map(|t| now.duration_since(t).as_secs()), "stats": h.map(|h| h.stats.clone()).unwrap_or(Value::Null) })
            }).collect::<Vec<_>>(),
        })
    }
}

/// Every few seconds (the server's beat): the relay list read again, the lobbies told which relays are on and up, the status
/// file written for `sc64-server relays`.
pub fn refresh(app: &crate::App) {
    let now = Instant::now();
    let (policy, mut status, api) = {
        let mut r = app.remote.lock().unwrap();
        r.reload(&app.data);
        (r.policy(now), r.status_json(now, crate::db::now()), r.api_relays())
    };
    app.lobbies.lock().unwrap().policy = policy;
    // (relay3) the API forward: which addresses may carry a launcher's address, and how many connections came that way
    app.connections.set_relays(api);
    status["api_carried"] = json!(app.connections.carried());
    status["api_refused"] = json!(app.connections.proxy_refused());
    let path = app.data.join(STATUS_FILE);
    let tmp = app.data.join(format!("{}.tmp", STATUS_FILE));
    if std::fs::write(&tmp, status.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// `sc64-server relays`: the list, the switch and each relay's health, from the config and the running server's status file.
pub fn report(data: &Path) -> String {
    let mut out = String::new();
    let conf = load_config(data);
    let status: Value = std::fs::read_to_string(data.join(STATUS_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let age = status["written"].as_i64().map(|w| crate::db::now() - w);
    match &conf {
        Err(e) => out.push_str(&format!("the relay list is wrong: {}\n", e)),
        Ok(c) => {
            if c.force {
                out.push_str(&format!("remote relays: {}, FORCED (every game of new launchers goes to a remote relay that is up, whatever the pings)\n", if c.enabled { "ON" } else { "OFF" }));
            } else {
                out.push_str(&format!("remote relays: {} (a game picks one only when it beats the main relay by more than {} ms)\n", if c.enabled { "ON" } else { "OFF" }, c.margin_ms));
            }
            if c.relays.is_empty() {
                out.push_str(&format!("none listed in {}\n", CONF_FILE));
            }
            // (relay3)
            out.push_str(&format!("the relays' API forward: {} (launchers that cannot reach this server reach its API through a relay)\n", if c.api { "ON" } else { "OFF" }));
        }
    }
    let live = age.map_or(false, |a| a < 30);
    if !live {
        out.push_str("the server is not running (or has not written its status lately): health below is unknown\n");
    } else if let (Some(n), Some(bad)) = (status["api_carried"].as_u64(), status["api_refused"].as_u64()) {
        out.push_str(&format!("API connections through relays since the server started: {} (refused for a bad header: {})\n", n, bad));
    }
    if let Ok(c) = &conf {
        for r in &c.relays {
            let s = status["relays"].as_array().and_then(|a| a.iter().find(|x| x["id"] == r.id.as_str()));
            let health = match (live, s) {
                (true, Some(s)) if s["healthy"] == true => format!("UP, synced {} s ago, {} syncs", s["last_sync_secs"], s["syncs"]),
                (true, Some(s)) => format!("DOWN ({})", if s["last_sync_secs"].is_null() { "never synced".to_string() } else { format!("last sync {} s ago", s["last_sync_secs"]) }),
                _ => "unknown".to_string(),
            };
            out.push_str(&format!("  {}  {}  {}{}\n", r.id, r.addr, health, if c.api { format!("  (API forward from {})", r.api_from) } else { String::new() }));
            if let Some(st) = s.filter(|_| live).map(|s| &s["stats"]).filter(|s| s.is_object()) {
                out.push_str(&format!("      its own counts: {}\n", st));
            }
        }
    }
    out
}

/// `sc64-server relays on|off`: the one setting
pub fn set_enabled(data: &Path, on: bool) -> Result<(), String> {
    set_flag(data, "enabled", on)
}

/// (relay3) `sc64-server relays api on|off`: the relays' API forward
pub fn set_api(data: &Path, on: bool) -> Result<(), String> {
    set_flag(data, "api", on)
}

fn set_flag(data: &Path, key: &str, on: bool) -> Result<(), String> {
    let path = data.join(CONF_FILE);
    let mut v: Value = std::fs::read_to_string(&path).map_err(|e| format!("{}: {}", CONF_FILE, e)).and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))?;
    v[key] = json!(on);
    std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default()).map_err(|e| e.to_string())
}

// --- the choice of a game's relay ---

/// What the server knows of one member for the choice: whether its launcher speaks relay protocol PROTO, and its trips
/// (ms, the middle of eight) to the main relay and to each remote relay, as its launcher measured them.
#[derive(Clone, Debug, Default)]
pub struct PingInfo {
    pub capable: bool,
    pub main: Option<u32>,
    pub relays: HashMap<String, u32>,
    /// (relay3) its launcher said the main relay did not answer it at all (stats.main_relay "unreachable": none of its eight
    /// pings came back), not merely that it has no ping yet: a network that blocks the main server
    pub main_unreachable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Main,
    Remote(String),
    /// (0.9.6) No single relay reaches everybody: the members at these places (in the list given) use the main relay, all the
    /// others this remote one, and src/bridge.rs joins the two. Only `choose_split` says so, never `choose`.
    Split { relay: String, main_side: Vec<usize> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub choice: Choice,
    /// every member's launcher speaks the sealed format: the game's traffic is sealed on either relay
    pub sealed: bool,
    pub why: &'static str,
    /// (relay3) the members (their places in the list given to `choose`) that said they cannot reach the chosen relay: the
    /// main relay chosen although they cannot reach it, because no remote relay that every member reaches is up
    pub unreached: Vec<usize>,
    /// (relay3) some member said it cannot reach the main relay: on a remote relay, the main relay is no fallback for everyone
    /// (the launchers then send through both while the remote relay is silent, and go back to it alone when it answers)
    pub main_blocked: bool,
}

/// How slow a game's worst path is: the sum of the two largest pings (two players at the far ends of a relay; with one
/// member, its own). A game's pace follows its slowest pair, not its average member.
pub fn worst_pair(pings: &[u32]) -> u32 {
    let mut p = pings.to_vec();
    p.sort_unstable_by(|a, b| b.cmp(a));
    p.iter().take(2).sum()
}

/// The relay for a game. Main unless: remote relays are on, every member's launcher is new enough, some remote relay is up
/// and every member has a ping to it, every member has a ping to the main relay, and the best such relay's worst path beats
/// the main relay's by more than the margin. The game's traffic is sealed whenever every member's launcher can.
/// (relay3) A member that cannot reach the main relay at all (its launcher says so, or it has no ping to it) while every
/// member reaches a healthy remote relay: the best such remote relay, whatever the pings and the margin say (a player in a
/// country that blocks the main server plays with anyone). No remote relay that every member reaches: the main relay, and
/// `unreached` names the members who said they cannot reach it (the log and their launchers say so).
pub fn choose(policy: &RelayPolicy, members: &[PingInfo], now: Instant) -> Decision {
    let sealed = !members.is_empty() && members.iter().all(|m| m.capable);
    let blocked: Vec<usize> = members.iter().enumerate().filter(|(_, m)| m.main_unreachable).map(|(i, _)| i).collect();
    let main_blocked = !blocked.is_empty();
    let main = |why| Decision { choice: Choice::Main, sealed, why, unreached: blocked.clone(), main_blocked };
    let remote = |id: &str, why| Decision { choice: Choice::Remote(id.to_string()), sealed, why, unreached: Vec::new(), main_blocked };
    if !policy.enabled || policy.relays.is_empty() {
        return main("remote relays are off");
    }
    if !sealed {
        return main("a launcher is too old");
    }
    if members.len() < 2 {
        return main("one member");
    }
    // (relay3) a member with no ping to the main relay may not reach it at all (a country that blocks it): a remote relay every
    // member reached is then the better choice (the fallback to the main relay stays)
    let main_worst = members.iter().map(|m| m.main.filter(|_| !m.main_unreachable)).collect::<Option<Vec<u32>>>().map(|p| worst_pair(&p));
    let mut best: Option<(u32, &str)> = None;
    let mut any_up = false;
    for r in policy.relays.iter().filter(|r| r.healthy && r.until.map_or(true, |u| now < u)) {
        any_up = true;
        let Some(pings) = members.iter().map(|m| m.relays.get(&r.id).copied()).collect::<Option<Vec<u32>>>() else { continue };
        let w = worst_pair(&pings);
        if best.map_or(true, |(b, _)| w < b) {
            best = Some((w, r.id.as_str()));
        }
    }
    match (best, main_worst) {
        (Some((_, id)), _) if !blocked.is_empty() => remote(id, "a member cannot reach the main relay"),
        (Some((_, id)), _) if policy.force => remote(id, "forced by the relay list"),
        (Some((_, id)), None) => remote(id, "a member has no ping to the main relay"),
        (Some((w, id)), Some(m)) if w + policy.margin_ms < m => remote(id, "a remote relay is clearly faster"),
        (Some(_), _) => main("no remote relay is clearly faster"),
        (None, _) if !blocked.is_empty() && any_up => main("a member cannot reach the main relay, and no remote relay reaches every member"),
        (None, _) if !blocked.is_empty() => main("a member cannot reach the main relay, and no remote relay is up"),
        (None, None) => main("a member has no ping to the main relay"),
        (None, _) if any_up => main("a member has no ping to the remote relay"),
        (None, _) => main("no remote relay is up"),
    }
}

/// (0.9.6) The way between the main relay and a remote one, about (ms there and back; main to Moscow measured on 2026-12-28: 122)
pub const BRIDGE_MS: u32 = 120;
/// (0.9.6) From this many members on, nobody who is far nearer to a remote relay (by BRIDGE_MS less the margin, 90 ms: a player in
/// Russia, not one in Germany; no pair's way over the bridge is then longer than theirs through the main relay by more than the
/// margin) plays through the main one, although they have a ping to it. Measured in the live log of 2026-12-23 to 28, starts with three members or more: main relay 2 went well, 14
/// failed (four of them with a main ping from everybody); Moscow 82 and 7. With two members the main relay did well (29 of 29).
pub const NEAR_FROM: usize = 3;

/// (0.9.6) The relay for a game that begins. As `choose` says when it says a remote relay, or the main one with nobody blocked
/// from it and nobody far nearer to a remote one (NEAR_FROM). Otherwise the remote relay for it is the healthy one the most
/// blocked members have a ping to (as many: the most of those near it, then the lowest worst pair of both; still the same: the
/// first listed). If every member has a ping to it and its worst path is not longer than the main relay's by more than the
/// margin, all play there (one player's nearness makes nobody else's way long). If not, the game is split: those blocked from
/// the main relay, those without a ping to it and those far nearer to the remote relay
/// use the remote one, everybody else the main one, and src/bridge.rs joins the two. A blocked member without a ping to the
/// remote relay stays on the main side and is named in `unreached`. `room`: how many legs (one for each main-side member) may
/// still be opened; a game that needs more is not split.
pub fn choose_split(policy: &RelayPolicy, members: &[PingInfo], now: Instant, room: usize) -> Decision {
    let one = choose(policy, members, now);
    if one.choice != Choice::Main || !one.sealed || !policy.enabled || members.len() < 2 {
        return one;
    }
    // (the way to the main relay as the launcher measured it; a ping kept from before it said "unreachable" is none)
    let main = |m: &PingInfo| m.main.filter(|_| !m.main_unreachable);
    // (a member who said "unreachable" and has no ping to the remote relay either goes to its side all the same: the main relay
    // is lost for them as measured, and a launcher on the remote side also sends through the main relay while the remote one is
    // silent, one on the main side never the other way round. Both pings missing was seen live on 2026-12-28 in a game that worked)
    let remote_side = |m: &PingInfo, id: &str| m.relays.get(id).map_or(m.main_unreachable, |&r| main(m).map_or(true, |x| members.len() >= NEAR_FROM && r + BRIDGE_MS.saturating_sub(policy.margin_ms) <= x));
    let mut best: Option<(usize, usize, u32, &str)> = None;
    for r in policy.relays.iter().filter(|r| r.healthy && r.until.map_or(true, |u| now < u)) {
        let theirs: Vec<&PingInfo> = members.iter().filter(|m| remote_side(m, &r.id)).collect();
        let blocked = theirs.iter().filter(|m| m.main_unreachable && m.relays.contains_key(&r.id)).count();
        let known: Vec<u32> = theirs.iter().filter_map(|m| m.relays.get(&r.id).copied()).collect();  // (one nobody has a ping to wins no tie)
        let (n, w) = (known.len(), worst_pair(&known));
        if !theirs.is_empty() && best.map_or(true, |(bb, bn, bw, _)| (blocked, n) > (bb, bn) || ((blocked, n) == (bb, bn) && w < bw)) {
            best = Some((blocked, n, w, r.id.as_str()));
        }
    }
    let Some((_, _, _, id)) = best else { return one };
    // (nobody is blocked where both are known: `choose` had taken a remote relay every member reaches)
    let worst = |p: Vec<Option<u32>>| p.into_iter().collect::<Option<Vec<u32>>>().map(|p| worst_pair(&p));
    if let (Some(there), Some(here)) = (worst(members.iter().map(|m| m.relays.get(id).copied()).collect()), worst(members.iter().map(main).collect())) {
        if there <= here + policy.margin_ms {
            return Decision { choice: Choice::Remote(id.to_string()), why: "a member is far nearer to a remote relay", unreached: Vec::new(), ..one };
        }
    }
    let main_side: Vec<usize> = (0..members.len()).filter(|&i| !remote_side(&members[i], id)).collect();
    // (named still, as a warning only: those who measured a way to neither)
    let unreached: Vec<usize> = one.unreached.iter().copied().filter(|&i| !members[i].relays.contains_key(id)).collect();
    if main_side.is_empty() {
        return Decision { choice: Choice::Remote(id.to_string()), why: "nobody is on the main relay's side", unreached, ..one };
    }
    if main_side.len() > room {
        return Decision { why: "no single relay suits every member, and the bridge to the remote relay is full", ..one };
    }
    Decision { choice: Choice::Split { relay: id.to_string(), main_side }, why: if one.main_blocked { "no single relay reaches every member" } else { "a member is far nearer to a remote relay, and it does not suit every member" }, unreached, ..one }
}

// --- a game's relay, tickets and keys ---

/// (0.9.6) A split game's two sides: who uses the main relay (everyone else the remote one), and the remote relay's address
/// (at the launch: src/bridge.rs opens the main side's legs to it)
#[derive(Clone, Debug)]
pub struct Split {
    pub main_side: Vec<i64>,
    pub addr: std::net::SocketAddrV4,
}

/// One game's relay: which, whether its traffic is sealed, a remote relay's tickets (one for each member) and the keys (one
/// for each ordered pair of members, with a generation that goes up when a member comes back and the pair gets a new key).
#[derive(Clone, Debug)]
pub struct GameRelay {
    pub remote: Option<String>,
    pub sealed: bool,
    pub tickets: HashMap<i64, [u8; 16]>,
    pub keys: HashMap<(i64, i64), (u8, [u8; 32])>,
    /// (relay3) the members who said they cannot reach this game's relay (Decision.unreached)
    pub unreached: Vec<i64>,
    /// (relay3) some member cannot reach the main relay (Decision.main_blocked)
    pub main_blocked: bool,
    /// (0.9.6) set when the game is split; `remote` and `tickets` are then those of a game on that remote relay, for ALL
    /// members (the main side's tickets are used by their legs, src/bridge.rs)
    pub split: Option<Split>,
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut b);
    b
}

impl GameRelay {
    pub fn new(d: &Decision, users: &[i64]) -> GameRelay {
        let remote = match &d.choice {
            Choice::Remote(id) | Choice::Split { relay: id, .. } => Some(id.clone()),
            Choice::Main => None,
        };
        let unreached = d.unreached.iter().filter_map(|&i| users.get(i).copied()).collect();
        let mut g = GameRelay { remote, sealed: d.sealed, tickets: HashMap::new(), keys: HashMap::new(), unreached, main_blocked: d.main_blocked, split: None };
        for &u in users {
            if g.remote.is_some() {
                g.tickets.insert(u, random());
            }
            if g.sealed {
                for &v in users {
                    if u != v {
                        g.keys.insert((u, v), (1, random()));
                    }
                }
            }
        }
        g
    }

    /// (0.9.6) The game of a decision, with the remote relay's address (needed for a split game only)
    pub fn begin(d: &Decision, users: &[i64], addr: Option<std::net::SocketAddrV4>) -> GameRelay {
        let mut g = GameRelay::new(d, users);
        if let (Choice::Split { main_side, .. }, Some(addr)) = (&d.choice, addr) {
            g.split = Some(Split { main_side: main_side.iter().filter_map(|&i| users.get(i).copied()).collect(), addr });
        }
        g
    }

    /// (0.9.6) `user` uses the main relay although the game has a remote one: a split game's main side
    pub fn on_main_side(&self, user: i64) -> bool {
        self.split.as_ref().map_or(false, |s| s.main_side.contains(&user))
    }

    /// `user` comes back into the battle: every key between them and the others is new (a new generation), so that no
    /// number is used twice under one key by a launcher that started over.
    pub fn rekey(&mut self, user: i64) {
        for ((from, to), (gen, key)) in self.keys.iter_mut() {
            if *from == user || *to == user {
                *gen = gen.wrapping_add(1).max(1);
                *key = random();
            }
        }
    }

    /// What `user`'s launcher is given: the relay (remote ones only; none: the main relay it knows), whether the traffic is
    /// sealed, and the keys it sends and receives with, by the peer's id.
    pub fn doc(&self, user: i64, game: &str, relay_addr: Option<&str>) -> Value {
        let mut v = json!({ "proto": PROTO, "game": game, "sealed": self.sealed, "relay": Value::Null });
        // (relay3) how many members said they cannot reach this game's relay, and whether this one is among them (its launcher says so)
        if !self.unreached.is_empty() {
            v["unreached"] = json!(self.unreached.len());
            v["you_unreached"] = json!(self.unreached.contains(&user));
        }
        // (0.9.6) a split game's main side is told of no remote relay: its launcher then uses the main relay alone, sealed
        let relay_addr = relay_addr.filter(|_| !self.on_main_side(user));
        if let (Some(id), Some(addr), Some(t)) = (&self.remote, relay_addr, self.tickets.get(&user)) {
            v["relay"] = json!({ "id": id, "addr": addr, "ticket": crate::db::hex(t) });
            // (relay3) a member cannot reach the main relay: it is no fallback for the whole game (the launchers then send
            // through both relays while the remote one is silent, and go back to it alone when it answers; a launcher before
            // relay3 ignores this and falls back for good after 8 s, as relay2 made it)
            // (0.9.6: nor for the remote side of a split game, whoever is blocked: its sides stay as they are)
            if self.main_blocked || self.split.is_some() {
                v["relay"]["main_fallback"] = json!(false);
            }
        }
        if self.sealed {
            let (mut send, mut recv) = (serde_json::Map::new(), serde_json::Map::new());
            for (&(from, to), (gen, key)) in &self.keys {
                if from == user {
                    send.insert(to.to_string(), json!({ "gen": gen, "key": crate::db::hex(key) }));
                } else if to == user {
                    recv.insert(from.to_string(), json!({ "gen": gen, "key": crate::db::hex(key) }));
                }
            }
            v["send"] = Value::Object(send);
            v["recv"] = Value::Object(recv);
        }
        v
    }
}

/// The remote relay `relay_id`'s tickets now: (ticket, lobby, member) for each member now in a lobby whose game it carries,
/// in a fixed order, and a hash of the list (a relay says the hash it holds and is told only when it differs).
pub fn tickets_for(l: &Lobbies, relay_id: &str) -> (Vec<([u8; 16], u64, i64)>, String) {
    let mut out = Vec::new();
    for lobby in l.map.values().filter(|x| !x.closed) {
        let Some(g) = lobby.game_relay.as_ref().filter(|g| g.remote.as_deref() == Some(relay_id)) else { continue };
        for m in &lobby.members {
            if let Some(t) = g.tickets.get(&m.user.id) {
                out.push((*t, lobby.id, m.user.id));
            }
        }
    }
    out.sort();
    let mut h = Sha256::new();
    for (t, l, u) in &out {
        h.update(t);
        h.update(l.to_le_bytes());
        h.update(u.to_le_bytes());
    }
    (out, crate::db::hex(&h.finalize()[..8]))
}

// --- the member's ping fields, as its launcher sends them ---

/// stats.relay_pings: { "<relay id>": ms } with at most 8 entries of plain ids and sane times
pub fn clean_pings(v: &Value) -> HashMap<String, u32> {
    let mut out = HashMap::new();
    if let Some(o) = v.as_object() {
        for (k, x) in o.iter().take(8) {
            if let (true, Some(ms)) = (plain_id(k), x.as_u64()) {
                out.insert(k.clone(), ms.min(10_000) as u32);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conf(ids: &[&str]) -> Remote {
        let mut r = Remote::default();
        r.conf = Config { enabled: true, margin_ms: 30, force: false, api: true, relays: ids.iter().map(|i| RelayConf { id: i.to_string(), addr: "203.0.113.5:16501".into(), key: [7u8; 32], api_from: "203.0.113.5".parse().unwrap() }).collect() };
        r
    }

    fn call(r: &mut Remote, key: &[u8; 32], id: &str, time: i64, body: &[u8], unix: i64, now: Instant) -> Result<(), SyncError> {
        let m = crate::db::hex(&mac(key, id, time, body));
        r.check_sync(id, time, &m, body, unix, now)
    }

    #[test]
    fn sync_auth_accepts_a_good_call_once_and_refuses_the_rest() {
        let mut r = conf(&["moscow"]);
        let now = Instant::now();
        let body = br#"{"have":""}"#;
        assert_eq!(call(&mut r, &[7u8; 32], "moscow", 1000, body, 1000, now), Ok(()));
        // the same call again: a replay
        assert_eq!(call(&mut r, &[7u8; 32], "moscow", 1000, body, 1001, now), Err(SyncError::Replay));
        // another call a second later is fine
        assert_eq!(call(&mut r, &[7u8; 32], "moscow", 1001, body, 1001, now), Ok(()));
        // a wrong key, a changed body, a changed time, a changed id, a made-up id
        assert_eq!(call(&mut r, &[8u8; 32], "moscow", 1002, body, 1002, now), Err(SyncError::BadMac));
        let m = crate::db::hex(&mac(&[7u8; 32], "moscow", 1002, body));
        assert_eq!(r.check_sync("moscow", 1002, &m, br#"{"have":"x"}"#, 1002, now), Err(SyncError::BadMac));
        assert_eq!(r.check_sync("moscow", 1003, &m, body, 1003, now), Err(SyncError::BadMac));
        assert_eq!(r.check_sync("other", 1002, &m, body, 1002, now), Err(SyncError::Unknown));
        assert_eq!(r.check_sync("moscow", 1002, "not hex", body, 1002, now), Err(SyncError::BadMac));
        // a good signature with an old time (or one from the future) is refused, and is not remembered
        assert_eq!(call(&mut r, &[7u8; 32], "moscow", 900, body, 1000, now), Err(SyncError::Stale));
        assert_eq!(call(&mut r, &[7u8; 32], "moscow", 1100, body, 1000, now), Err(SyncError::Stale));
        assert_eq!(call(&mut r, &[7u8; 32], "moscow", 1000 - SYNC_WINDOW, body, 1000, now), Ok(()));
        // after the window the remembered calls are let go (and the call's time is old by then anyway)
        let later = now + Duration::from_secs(2 * SYNC_WINDOW as u64 + 10);
        assert_eq!(call(&mut r, &[7u8; 32], "moscow", 1000, body, 1000, later), Ok(()));
    }

    #[test]
    fn a_relay_is_down_after_fifteen_seconds_without_a_sync() {
        let mut r = conf(&["moscow", "berlin"]);
        let now = Instant::now();
        assert!(!r.healthy("moscow", now), "never synced: down");
        r.note_sync("moscow", "x".into(), Value::Null, now);
        assert!(r.healthy("moscow", now + Duration::from_secs(14)));
        assert!(!r.healthy("moscow", now + Duration::from_secs(16)));
        let p = r.policy(now + Duration::from_secs(1));
        assert!(p.relays.iter().find(|x| x.id == "moscow").unwrap().healthy);
        assert!(!p.relays.iter().find(|x| x.id == "berlin").unwrap().healthy);
    }

    fn pol(up: bool) -> RelayPolicy {
        RelayPolicy { enabled: true, margin_ms: 30, force: false, relays: vec![PolicyRelay { id: "moscow".into(), addr: "203.0.113.5:16501".into(), healthy: up, until: None }] }
    }

    fn member(capable: bool, main: u32, moscow: Option<u32>) -> PingInfo {
        PingInfo { capable, main: Some(main), relays: moscow.map(|m| ("moscow".to_string(), m)).into_iter().collect(), main_unreachable: false }
    }

    #[test]
    fn the_relay_choice_rules() {
        let remote = Decision { choice: Choice::Remote("moscow".into()), sealed: true, why: "", unreached: Vec::new(), main_blocked: false };
        // two players in Russia: main is far (150 ms), Moscow near (25 ms)
        let ru = [member(true, 150, Some(25)), member(true, 160, Some(30))];
        assert_eq!(choose(&pol(true), &ru, Instant::now()).choice, remote.choice);
        assert!(choose(&pol(true), &ru, Instant::now()).sealed);
        // the one switch
        let mut off = pol(true);
        off.enabled = false;
        let d = choose(&off, &ru, Instant::now());
        assert_eq!((d.choice, d.sealed), (Choice::Main, true), "off: the main relay, still sealed");
        // the relay is down
        assert_eq!(choose(&pol(false), &ru, Instant::now()).choice, Choice::Main);
        // the version gate: one old launcher: main, plain
        let mixed = [member(true, 150, Some(25)), member(false, 160, Some(30))];
        let d = choose(&pol(true), &mixed, Instant::now());
        assert_eq!((d.choice, d.sealed), (Choice::Main, false));
        // not a clear margin: 200 against 200, and 170 + 30 = 200 is not below 200
        let near = [member(true, 100, Some(100)), member(true, 100, Some(100))];
        assert_eq!(choose(&pol(true), &near, Instant::now()).choice, Choice::Main);
        let edge2 = [member(true, 100, Some(85)), member(true, 100, Some(85))];
        assert_eq!(choose(&pol(true), &edge2, Instant::now()).choice, Choice::Main, "170 + 30 = 200 is not below 200");
        let better = [member(true, 100, Some(84)), member(true, 100, Some(84))];
        assert_eq!(choose(&pol(true), &better, Instant::now()).choice, remote.choice, "168 + 30 < 200");
        // a member that has no ping to Moscow (or none to the main relay): main
        let gap = [member(true, 150, Some(25)), member(true, 160, None)];
        assert_eq!(choose(&pol(true), &gap, Instant::now()).choice, Choice::Main);
        // (relay3) a member with no ping to the main relay (blocked there) but one to Moscow: Moscow; with none to either: main
        let nomain = [member(true, 150, Some(25)), PingInfo { capable: true, main: None, relays: [("moscow".to_string(), 30)].into(), main_unreachable: false }];
        assert_eq!(choose(&pol(true), &nomain, Instant::now()).choice, remote.choice);
        assert_eq!(choose(&pol(false), &nomain, Instant::now()).choice, Choice::Main, "Moscow down");
        let none = [member(true, 150, Some(25)), PingInfo { capable: true, main: None, relays: HashMap::new(), main_unreachable: false }];
        assert_eq!(choose(&pol(true), &none, Instant::now()).choice, Choice::Main);
        // forced: the pings no longer matter (but a member without a ping to the relay, or an old launcher, still keeps the game on main)
        let mut forced = pol(true);
        forced.force = true;
        assert_eq!(choose(&forced, &near, Instant::now()).choice, remote.choice);
        assert_eq!(choose(&forced, &mixed, Instant::now()).choice, Choice::Main);
        assert_eq!(choose(&forced, &gap, Instant::now()).choice, Choice::Main);
        // the policy is refreshed every few seconds: a relay whose sync is older than DOWN_AFTER by now counts as down
        let mut late = pol(true);
        late.relays[0].until = Some(Instant::now() + Duration::from_secs(1));
        assert_eq!(choose(&late, &ru, Instant::now()).choice, remote.choice);
        assert_eq!(choose(&late, &ru, Instant::now() + Duration::from_secs(2)).choice, Choice::Main);
        // a game of players far from Moscow and near the main relay: main (45 against 290)
        let west = [member(true, 20, Some(140)), member(true, 25, Some(150))];
        assert_eq!(choose(&pol(true), &west, Instant::now()).choice, Choice::Main);
        // a mixed game: the worst pair decides, not the average: main 160 + 150 = 310, Moscow 140 + 30 = 170 (a clear gain)
        let mix = [member(true, 20, Some(140)), member(true, 150, Some(25)), member(true, 160, Some(30))];
        assert_eq!(choose(&pol(true), &mix, Instant::now()).choice, remote.choice);
        // and when the far player makes Moscow the worse path for the pair that counts: main 20 + 25 + ... = 45 + ... still main
        let mix2 = [member(true, 20, Some(200)), member(true, 40, Some(190)), member(true, 160, Some(30))];
        assert_eq!(choose(&pol(true), &mix2, Instant::now()).choice, Choice::Main, "main 160 + 40 = 200; Moscow 200 + 190 = 390");
    }

    // (relay3) A member whose launcher says the main relay does not answer it (a network that blocks the main server)
    fn blocked(moscow: Option<u32>) -> PingInfo {
        PingInfo { capable: true, main: None, relays: moscow.map(|m| ("moscow".to_string(), m)).into_iter().collect(), main_unreachable: true }
    }

    #[test]
    fn a_member_who_cannot_reach_the_main_relay() {
        let now = Instant::now();
        // a player in Russia whose ISP blocks the main server, with an American near the main relay: Moscow, whatever the
        // pings say (main 20 + nothing; Moscow 140 + 30, which would never beat the main relay by the margin)
        let us_ru = [member(true, 20, Some(140)), blocked(Some(30))];
        let d = choose(&pol(true), &us_ru, now);
        assert_eq!((d.choice.clone(), d.sealed, d.why, d.unreached.len()), (Choice::Remote("moscow".into()), true, "a member cannot reach the main relay", 0));
        // a stale main ping kept from before does not count once the launcher says the main relay is unreachable
        let mut stale = blocked(Some(30));
        stale.main = Some(25);
        assert_eq!(choose(&pol(true), &[member(true, 20, Some(140)), stale], now).choice, Choice::Remote("moscow".into()));
        // three players, two of them blocked: Moscow
        assert_eq!(choose(&pol(true), &[member(true, 20, Some(140)), blocked(Some(30)), blocked(Some(40))], now).choice, Choice::Remote("moscow".into()));
        // the remote relay down: the main relay, and the blocked member is named as unreached
        let d = choose(&pol(false), &us_ru, now);
        assert_eq!((d.choice.clone(), d.why, d.unreached.clone()), (Choice::Main, "a member cannot reach the main relay, and no remote relay is up", vec![1]));
        // the American cannot reach Moscow either (no ping to it): no relay every member reaches: main, the blocked one named
        let d = choose(&pol(true), &[member(true, 20, None), blocked(Some(30))], now);
        assert_eq!((d.choice.clone(), d.why, d.unreached.clone()), (Choice::Main, "a member cannot reach the main relay, and no remote relay reaches every member", vec![1]));
        // the blocked member reaches no relay at all
        let d = choose(&pol(true), &[member(true, 20, Some(140)), blocked(None)], now);
        assert_eq!((d.choice.clone(), d.unreached.clone()), (Choice::Main, vec![1]));
        // remote relays off, or an old launcher in the game (no sealed format: no remote relay): main, named
        let mut off = pol(true);
        off.enabled = false;
        assert_eq!(choose(&off, &us_ru, now).unreached, vec![1]);
        let d = choose(&pol(true), &[member(false, 20, Some(140)), blocked(Some(30))], now);
        assert_eq!((d.choice.clone(), d.why, d.unreached.clone()), (Choice::Main, "a launcher is too old", vec![1]));
        // nobody blocked: nothing named, the old rules (main here: 45 against 170 + 30)
        let d = choose(&pol(true), &[member(true, 20, Some(140)), member(true, 25, Some(30))], now);
        assert_eq!((d.choice, d.unreached.len()), (Choice::Main, 0));
        // the game's relay document: the count, and whether this member is one of them; none when nobody is
        let g = GameRelay::new(&choose(&pol(false), &us_ru, now), &[7, 8]);
        assert_eq!(g.unreached, vec![8]);
        assert_eq!((g.doc(7, "g", None)["unreached"].as_u64(), g.doc(7, "g", None)["you_unreached"].as_bool()), (Some(1), Some(false)));
        assert_eq!(g.doc(8, "g", None)["you_unreached"].as_bool(), Some(true));
        let g = GameRelay::new(&choose(&pol(true), &us_ru, now), &[7, 8]);
        assert!(g.doc(7, "g", Some("203.0.113.5:16501"))["unreached"].is_null());
        // on the remote relay with a member who cannot reach the main relay: the main relay is no fallback for the game
        assert_eq!(g.doc(7, "g", Some("203.0.113.5:16501"))["relay"]["main_fallback"], json!(false));
        let ru = [member(true, 150, Some(25)), member(true, 160, Some(30))];
        let g = GameRelay::new(&choose(&pol(true), &ru, now), &[7, 8]);
        assert!(g.doc(7, "g", Some("203.0.113.5:16501"))["relay"]["main_fallback"].is_null(), "everyone reaches the main relay: as relay2");
    }

    // (0.9.6) three members or more: nobody far nearer to a remote relay plays through the main one
    #[test]
    fn nobody_near_a_remote_relay_plays_through_the_main_one() {
        let now = Instant::now();
        let m = |main, moscow| who(Some(main), false, &[("moscow", moscow)]);
        let far = "a member is far nearer to a remote relay";
        // two in the USA, two in Russia, everybody with a ping to both (choose: main 150 + 145, Moscow 130 + 135: not clearly faster)
        let g = [m(20, 130), m(25, 135), m(150, 12), m(145, 25)];
        assert_eq!(choose(&pol(true), &g, now).why, "no remote relay is clearly faster");
        let d = choose_split(&pol(true), &g, now, 16);
        assert_eq!((d.choice, d.why, d.unreached.len(), d.main_blocked), (Choice::Remote("moscow".into()), far, 0, false));
        // one of them has no ping to Moscow: split, each on the nearer side
        let g = [m(20, 130), who(Some(25), false, &[]), m(150, 12), m(145, 25)];
        assert_eq!(choose_split(&pol(true), &g, now, 16).choice, split("moscow", &[0, 1]));
        // five in the USA and one in Russia, who all reach both: split; the five keep their way, Moscow would make it 260
        let g = [m(20, 130), m(20, 130), m(20, 130), m(20, 130), m(20, 130), m(150, 25)];
        assert_eq!(choose_split(&pol(true), &g, now, 16).choice, split("moscow", &[0, 1, 2, 3, 4]));
        // one in Germany, a little nearer to Moscow: all stay (89 ms nearer; the next line 90)
        assert_eq!(choose_split(&pol(true), &[m(20, 130), m(20, 130), m(110, 21)], now, 16).choice, Choice::Main);
        assert_eq!(choose_split(&pol(true), &[m(20, 130), m(20, 130), m(110, 20)], now, 16).choice, split("moscow", &[0, 1]));
        // everybody reaches Moscow, but two of them very slowly: split
        let g = [m(20, 230), m(25, 235), m(150, 12)];
        let d = choose_split(&pol(true), &g, now, 16);
        assert_eq!((d.choice, d.main_blocked), (split("moscow", &[0, 1]), false));
        // with two members as before; with nobody far nearer, or Moscow down, or an old launcher too
        assert_eq!(choose_split(&pol(true), &[m(20, 130), m(125, 20)], now, 16).choice, Choice::Main);
        assert_eq!(choose_split(&pol(true), &[m(20, 130), m(60, 90), m(90, 60)], now, 16).choice, Choice::Main);
        let g = [m(20, 130), m(25, 135), m(150, 12), m(145, 25)];
        assert_eq!(choose_split(&pol(false), &g, now, 16).choice, Choice::Main);
        let mut old = g.to_vec();
        old[0].capable = false;
        assert_eq!(choose_split(&pol(true), &old, now, 16).why, "a launcher is too old");
        // the remote side of such a split has no fallback to the main relay either
        let d = choose_split(&pol(true), &[m(20, 230), m(25, 235), m(150, 12)], now, 16);
        let g = GameRelay::begin(&d, &[7, 8, 9], Some("203.0.113.5:16503".parse().unwrap()));
        assert_eq!(g.doc(9, "g", Some("203.0.113.5:16503"))["relay"]["main_fallback"], json!(false));
        assert!(g.doc(7, "g", Some("203.0.113.5:16503"))["relay"].is_null());
    }

    // (0.9.6) the split: every branch of `choose_split`

    /// A member with these trips: main (None: no ping), whether it said "unreachable", and to each relay
    fn who(main: Option<u32>, unreachable: bool, relays: &[(&str, u32)]) -> PingInfo {
        PingInfo { capable: true, main, relays: relays.iter().map(|(k, v)| (k.to_string(), *v)).collect(), main_unreachable: unreachable }
    }

    fn two(first: bool, second: bool) -> RelayPolicy {
        let r = |id: &str, healthy| PolicyRelay { id: id.into(), addr: "203.0.113.5:16503".into(), healthy, until: None };
        RelayPolicy { enabled: true, margin_ms: 30, force: false, relays: vec![r("moscow", first), r("berlin", second)] }
    }

    fn split(relay: &str, main_side: &[usize]) -> Choice {
        Choice::Split { relay: relay.into(), main_side: main_side.to_vec() }
    }

    #[test]
    fn a_game_no_single_relay_reaches_is_split() {
        let now = Instant::now();
        let m = |x| who(Some(x), false, &[]);
        let b = |x| who(None, true, &[("moscow", x)]);
        // 0 and 3 reach only main, 1 and 4 only Moscow, 2 both: 2 stays on the main side
        let nine = [m(20), b(30), who(Some(90), false, &[("moscow", 60)]), m(40), b(35)];
        let d = choose_split(&pol(true), &nine, now, 16);
        assert_eq!(d, Decision { choice: split("moscow", &[0, 2, 3]), sealed: true, why: "no single relay reaches every member", unreached: vec![], main_blocked: true });
        // a blocked member without a ping to it either: on the remote side too (its launcher sends through both while Moscow is
        // silent; on the main side it would only have the relay it said does not answer)
        let d = choose_split(&pol(true), &[m(20), b(30), who(None, true, &[])], now, 16);
        assert_eq!((d.choice, d.unreached), (split("moscow", &[0]), vec![2]));
        // nobody left for the main side: a game on the remote relay, not a split
        let d = choose_split(&pol(true), &[b(20), b(30), who(None, true, &[])], now, 16);
        assert_eq!((d.choice, d.unreached, d.main_blocked), (Choice::Remote("moscow".into()), vec![2], true));
        // no main ping, not said unreachable: with a ping to Moscow on the remote side, with none on the main side
        let d = choose_split(&pol(true), &[m(20), b(30), who(None, false, &[("moscow", 9)]), who(None, false, &[])], now, 16);
        assert_eq!((d.choice, d.unreached), (split("moscow", &[0, 3]), vec![]));
        // a main ping kept from before the launcher said "unreachable" does not hold it on the main side
        let d = choose_split(&pol(true), &[m(20), who(Some(5), true, &[("moscow", 30)])], now, 16);
        assert_eq!(d.choice, split("moscow", &[0]));
        // the legs: as many as the main side has members, or no split
        assert_eq!(choose_split(&pol(true), &nine, now, 3).choice, split("moscow", &[0, 2, 3]));
        let d = choose_split(&pol(true), &nine, now, 2);
        assert_eq!((d.choice, d.unreached), (Choice::Main, vec![1, 4]));
    }

    #[test]
    fn a_split_takes_the_remote_relay_most_blocked_members_reach() {
        let now = Instant::now();
        let x = |r: &[(&str, u32)]| who(None, true, r);
        let main = who(Some(20), false, &[]);
        // two reach berlin, one moscow, whatever the pings
        let g = [main.clone(), x(&[("moscow", 5), ("berlin", 200)]), x(&[("berlin", 300)])];
        assert_eq!(choose_split(&two(true, true), &g, now, 16).choice, split("berlin", &[0]));
        // berlin down: moscow, also for the one without a ping to it, who is named
        let d = choose_split(&two(true, false), &g, now, 16);
        assert_eq!((d.choice, d.unreached), (split("moscow", &[0]), vec![2]));
        // as many: the lower worst pair; the same: the first listed
        let g = [main.clone(), x(&[("moscow", 50), ("berlin", 40)]), x(&[("moscow", 50), ("berlin", 59)])];
        assert_eq!(choose_split(&two(true, true), &g, now, 16).choice, split("berlin", &[0]));
        let g = [main, x(&[("moscow", 50), ("berlin", 50)])];
        assert_eq!(choose_split(&two(true, true), &g, now, 16).choice, split("moscow", &[0]));
    }

    #[test]
    fn everything_else_is_as_choose_says() {
        let now = Instant::now();
        let m = who(Some(20), false, &[]);
        let b = who(None, true, &[("moscow", 30)]);
        let same = |p: &RelayPolicy, g: &[PingInfo]| {
            let d = choose_split(p, g, now, 16);
            assert_eq!(d, choose(p, g, now));
            d.choice
        };
        // one relay reaches everybody
        assert_eq!(same(&pol(true), &[who(Some(20), false, &[("moscow", 140)]), b.clone()]), Choice::Remote("moscow".into()));
        // nobody said "unreachable", and the one without a main ping has none to Moscow either
        assert_eq!(same(&pol(true), &[m.clone(), who(None, false, &[])]), Choice::Main);
        // (with one to Moscow: split, for a member with no ping to the main relay may not reach it; seen live on 2026-12-28)
        assert_eq!(choose_split(&pol(true), &[m.clone(), who(None, false, &[("moscow", 30)])], now, 16).choice, split("moscow", &[0]));
        assert_eq!(same(&pol(true), &[m.clone(), m.clone()]), Choice::Main);
        // Moscow down, or its last sync too old by now
        assert_eq!(same(&pol(false), &[m.clone(), b.clone()]), Choice::Main);
        let mut late = pol(true);
        late.relays[0].until = Some(now);
        assert_eq!(same(&late, &[m.clone(), b.clone()]), Choice::Main);
        // (a blocked member with no ping to Moscow either: split all the same, seen live on 2026-12-28)
        assert_eq!(choose_split(&pol(true), &[who(Some(20), false, &[("moscow", 9)]), who(None, true, &[])], now, 16).choice, split("moscow", &[0]));
        // an old launcher; switched off; one member; none
        assert_eq!(same(&pol(true), &[member(false, 20, None), b.clone()]), Choice::Main);
        let mut off = pol(true);
        off.enabled = false;
        assert_eq!(same(&off, &[m, b.clone()]), Choice::Main);
        assert_eq!(same(&pol(true), &[b]), Choice::Main);
        assert_eq!(same(&pol(true), &[]), Choice::Main);
    }

    #[test]
    fn a_split_games_documents() {
        let g = [who(Some(20), false, &[]), who(None, true, &[("moscow", 30)]), who(None, true, &[])];
        let d = choose_split(&pol(true), &g, Instant::now(), 16);
        let g = GameRelay::begin(&d, &[7, 8, 9], Some("203.0.113.5:16501".parse().unwrap()));
        assert_eq!((g.tickets.len(), g.remote.as_deref()), (3, Some("moscow")), "a ticket for all of them");
        assert!(g.on_main_side(7) && !g.on_main_side(8) && !g.on_main_side(9));
        let doc = |u| g.doc(u, "g", Some("203.0.113.5:16501"));
        let (a, b, c) = (doc(7), doc(8), doc(9));
        assert!(a["relay"].is_null() && a["sealed"] == true && c["relay"]["id"] == "moscow" && c["relay"]["main_fallback"] == false);
        assert_eq!(b["relay"], json!({ "id": "moscow", "addr": "203.0.113.5:16501", "ticket": crate::db::hex(&g.tickets[&8]), "main_fallback": false }));
        assert_eq!((a["send"]["8"].clone(), b["send"]["7"].clone()), (b["recv"]["7"].clone(), a["recv"]["8"].clone()), "sealed across");
        assert!(a["unreached"] == 1 && a["you_unreached"] == false && b["you_unreached"] == false && c["you_unreached"] == true);
        assert!(!a.to_string().contains(&crate::db::hex(&g.tickets[&7])), "the main side is not told its remote ticket");
    }

    #[test]
    fn a_games_keys_and_tickets() {
        let d = Decision { choice: Choice::Remote("moscow".into()), sealed: true, why: "", unreached: Vec::new(), main_blocked: false };
        let mut g = GameRelay::new(&d, &[1, 2, 3]);
        assert_eq!(g.tickets.len(), 3);
        assert_eq!(g.keys.len(), 6, "an ordered pair each");
        // what 1 sends to 2 is what 2 receives from 1, and a different key than 2 to 1
        let (d1, d2) = (g.doc(1, "g", Some("203.0.113.5:16501")), g.doc(2, "g", Some("203.0.113.5:16501")));
        assert_eq!(d1["send"]["2"], d2["recv"]["1"]);
        assert_ne!(d1["send"]["2"]["key"], d1["recv"]["2"]["key"]);
        assert_ne!(d1["send"]["2"]["key"], d1["send"]["3"]["key"]);
        assert_eq!(d1["relay"]["id"], "moscow");
        assert_ne!(d1["relay"]["ticket"], d2["relay"]["ticket"]);
        // a game on the main relay: sealed keys, no relay entry
        let m = GameRelay::new(&Decision { choice: Choice::Main, sealed: true, why: "", unreached: Vec::new(), main_blocked: false }, &[1, 2]);
        assert!(m.doc(1, "g", None)["relay"].is_null() && m.doc(1, "g", None)["send"]["2"]["gen"] == 1);
        // a plain game: no keys
        let p = GameRelay::new(&Decision { choice: Choice::Main, sealed: false, why: "", unreached: Vec::new(), main_blocked: false }, &[1, 2]);
        assert!(p.doc(1, "g", None).get("send").is_none() && p.doc(1, "g", None)["sealed"] == false);
        // 3 comes back: its pairs are new (generation 2), the pair 1-2 is not
        let before = (g.doc(1, "g", None)["send"]["2"].clone(), g.doc(1, "g", None)["send"]["3"].clone());
        g.rekey(3);
        let after = (g.doc(1, "g", None)["send"]["2"].clone(), g.doc(1, "g", None)["send"]["3"].clone());
        assert_eq!(before.0, after.0);
        assert_ne!(before.1["key"], after.1["key"]);
        assert_eq!(after.1["gen"], 2);
    }

    #[test]
    fn pings_from_a_launcher_are_cleaned() {
        let c = clean_pings(&json!({ "moscow": 41, "Bad Id": 5, "x": -3, "y": 99999, "z": "q" }));
        assert_eq!(c.len(), 2);
        assert_eq!(c["moscow"], 41);
        assert_eq!(c["y"], 10_000);
    }

    #[test]
    fn the_config_file() {
        let dir = std::env::temp_dir().join(format!("sc64-relays-conf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!load_config(&dir).unwrap().enabled, "no file: no remote relays");
        std::fs::write(dir.join("k.key"), "ab".repeat(32)).unwrap();
        std::fs::write(dir.join(CONF_FILE), r#"{"relays":[{"id":"moscow","addr":"203.0.113.5:16501","key_file":"k.key"}]}"#).unwrap();
        let c = load_config(&dir).unwrap();
        assert!(c.enabled && c.relays.len() == 1 && c.relays[0].key[0] == 0xab && c.margin_ms == 30);
        std::fs::write(dir.join(CONF_FILE), r#"{"enabled":false,"margin_ms":50,"relays":[]}"#).unwrap();
        let c = load_config(&dir).unwrap();
        assert!(!c.enabled && c.margin_ms == 50);
        std::fs::write(dir.join(CONF_FILE), r#"{"relays":[{"id":"Moscow","addr":"203.0.113.5:16501","key_file":"k.key"}]}"#).unwrap();
        assert!(load_config(&dir).is_err());
        std::fs::write(dir.join(CONF_FILE), r#"{"relays":[{"id":"m","addr":"203.0.113.5:16501","key_file":"missing.key"}]}"#).unwrap();
        assert!(load_config(&dir).is_err());
        // (relay3) the API forward: on unless said, from the relay's own IP unless api_from names another; off: no address read
        std::fs::write(dir.join(CONF_FILE), r#"{"relays":[{"id":"a","addr":"203.0.113.5:16501","key_file":"k.key"},{"id":"b","addr":"203.0.113.7:16501","key_file":"k.key","api_from":"203.0.113.8"}]}"#).unwrap();
        let mut r = Remote::default();
        r.reload(&dir);
        assert!(r.conf.api);
        let m = r.api_relays();
        assert_eq!(m.len(), 2);
        assert!(m.contains_key(&"203.0.113.5".parse().unwrap()) && m.contains_key(&"203.0.113.8".parse().unwrap()) && !m.contains_key(&"203.0.113.7".parse().unwrap()));
        set_api(&dir, false).unwrap();
        r.reload(&dir);
        assert!(!r.conf.api && r.api_relays().is_empty());
        std::fs::write(dir.join(CONF_FILE), r#"{"relays":[{"id":"a","addr":"203.0.113.5:16501","key_file":"k.key","api_from":"nope"}]}"#).unwrap();
        assert!(load_config(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
