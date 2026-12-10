// Server 0.7.3 (2026-12-10, launcher 0.18.3's Report button: work/launcher-0183/SPEC.md sections 3-5). A player's
// problem report, sent by the launcher with no sign-in (the player who can't reach the server or sign in is the one who
// needs it most), and only after the player has seen every line of it and pressed Send:
//   POST /api/v1/reports {id, code, created, text, parts}
//        id "R-XXXX-XXXX" (capital letters and digits), code "RF-NNN"; 512 KB at most (413); 10 an address an hour and
//        300 a day from everyone (429). Kept as <data>/reports/YYYY-MM-DD/<id>.json (the day it was received, UTC) with
//        the time received and the route it came by, never the address; one log line, "report <id> (<code>) received",
//        with no address and no text. The same id sent again (a retry on the second route) is answered as received and
//        changes nothing. Let go after KEEP_DAYS days (sweep, from lib.rs's six-hourly round).
//        The same path still takes 0.4.0's report of a player, {name, reason}, signed in (more.rs report_player).
//   GET  /api/v1/admin/problem-reports?since=&limit=   (admins) the problem reports received since a time (seconds
//        since 1970) or a day (YYYY-MM-DD), oldest first; the last 7 days when no since is given. (Not
//        /api/v1/admin/reports: that is the players' reports of one another, launcher 0.18's Players page.)
// The address a limit counts (api.rs client_ip): the connection's own, or, for a connection from 127.0.0.1 (Caddy on
// this machine passes https://reforgedalliance.com's /api/v1/status, /api/v1/updates, /api/v1/reports and /files/* on
// to the API), the last address in its X-Forwarded-For. The header from anywhere else is ignored.
use crate::api::{bad, canonical, forwarded_for, ip_key, ApiError, Res};
use crate::App;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A report's body, at most (larger: 413)
pub const MAX_BYTES: usize = 512 * 1024;
/// What the route reads before it stops (Caddy's request_body max_size on 443 is the same): a body up to this is read
/// whole and answered 413 with a reason, so the answer reaches the sender instead of a cut connection
pub const READ_LIMIT: usize = 1024 * 1024;
/// Reports from one address in an hour, at most
pub const PER_ADDRESS_HOUR: usize = 10;
/// Reports from everyone in a day (UTC), at most
pub const PER_DAY_ALL: usize = 300;
/// Days a report is kept
pub const KEEP_DAYS: i64 = 30;
/// The admins' list: reports in one answer at most, and their bytes
const LIST_MAX: usize = 300;
const LIST_BYTES: usize = 16 * 1024 * 1024;
const HOUR: Duration = Duration::from_secs(3600);

pub fn routes(r: Router<Arc<App>>) -> Router<Arc<App>> {
    r.route("/api/v1/reports", post(post_report).layer(DefaultBodyLimit::max(READ_LIMIT)))
        .route("/api/v1/admin/problem-reports", get(admin_list))
}

// --- the days (UTC) ---

/// The civil date of a day number (days since 1970-01-01): Howard Hinnant's civil_from_days
pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

/// The day number of a civil date (days_from_civil)
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// "2026-12-10"
pub fn day_name(days: i64) -> String {
    let (y, m, d) = civil(days);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

/// "2026-12-10" back to its day number; None for anything else (a folder that isn't a day, "2026-02-30")
pub fn parse_day(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' || !s.chars().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) {
        return None;
    }
    let (y, m, d) = (s[0..4].parse::<i64>().ok()?, s[5..7].parse::<u32>().ok()?, s[8..10].parse::<u32>().ok()?);
    let days = days_from_civil(y, m, d);
    (civil(days) == (y, m, d)).then_some(days)
}

/// A time as ISO 8601 UTC, "2026-12-10T18:20:05Z"
pub fn iso(t: i64) -> String {
    let (s, days) = (t.rem_euclid(86_400), t.div_euclid(86_400));
    format!("{}T{:02}:{:02}:{:02}Z", day_name(days), s / 3600, s % 3600 / 60, s % 60)
}

// --- what a report is ---

/// "R-" and two groups of four capital letters or digits: "R-7KQ2-M9XD"
pub fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 11
        && b.starts_with(b"R-")
        && b[6] == b'-'
        && b.iter().enumerate().all(|(i, c)| matches!(i, 0 | 1 | 6) || c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// "RF-" and three digits: "RF-202"
pub fn valid_code(code: &str) -> bool {
    let b = code.as_bytes();
    b.len() == 6 && b.starts_with(b"RF-") && b[3..].iter().all(u8::is_ascii_digit)
}

pub fn reports_dir(data: &Path) -> PathBuf {
    data.join("reports")
}

/// The day folders there: (day number, folder), oldest first; anything not named as a day is left alone
fn day_folders(data: &Path) -> Vec<(i64, PathBuf)> {
    let mut out: Vec<(i64, PathBuf)> = std::fs::read_dir(reports_dir(data))
        .map(|r| {
            r.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter_map(|e| Some((parse_day(&e.file_name().to_string_lossy())?, e.path())))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn reports_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|r| {
            r.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().map_or(false, |x| x == "json") && p.file_stem().map_or(false, |s| valid_id(&s.to_string_lossy())))
                .collect()
        })
        .unwrap_or_default()
}

/// The file of a report kept already under this id, any day
pub fn find(data: &Path, id: &str) -> Option<PathBuf> {
    day_folders(data).into_iter().map(|(_, d)| d.join(format!("{}.json", id))).find(|p| p.is_file())
}

/// Reports received on a day
pub fn count_day(data: &Path, day: i64) -> usize {
    reports_in(&reports_dir(data).join(day_name(day))).len()
}

/// The reports from one address in the last hour (memory only: no address is written anywhere)
#[derive(Default)]
pub struct Limits {
    hits: HashMap<String, Vec<Instant>>,
}

impl Limits {
    /// Whether one more report from `key` fits in its hour
    pub fn allowed(&mut self, key: &str, now: Instant) -> bool {
        self.hits.retain(|_, v| {
            v.retain(|t| now.saturating_duration_since(*t) < HOUR);
            !v.is_empty()
        });
        self.hits.get(key).map_or(0, Vec::len) < PER_ADDRESS_HOUR
    }

    pub fn record(&mut self, key: &str, now: Instant) {
        self.hits.entry(key.to_string()).or_default().push(now);
    }
}

fn too_many(msg: &str) -> ApiError {
    ApiError(StatusCode::TOO_MANY_REQUESTS, msg.into())
}

async fn post_report(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, body: Result<Bytes, BytesRejection>) -> Res {
    let body = body.map_err(|e| if e.status() == StatusCode::PAYLOAD_TOO_LARGE { too_large() } else { bad(e.body_text()) })?;
    if body.len() > MAX_BYTES {
        return Err(too_large());
    }
    let v: Value = serde_json::from_slice(&body).map_err(|_| bad("That isn't a report (JSON)."))?;
    // (0.4.0: a signed-in player's report of another player, {name, reason}, on the same path)
    if v.get("code").is_none() && v.get("reason").is_some() {
        return crate::more::report_player(&app, &headers, v);
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
    let (id, code) = (s("id").to_string(), s("code").to_string());
    if !valid_id(&id) {
        return Err(bad("A report's id is R-XXXX-XXXX (capital letters and digits)."));
    }
    if !valid_code(&code) {
        return Err(bad("A report's code is RF-NNN."));
    }
    let Some(text) = v.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) else {
        return Err(bad("The report has no text."));
    };
    // (the launcher's own time: a string or a number, kept as sent; anything else dropped)
    let created = match v.get("created") {
        Some(Value::String(c)) => Value::String(c.chars().filter(|c| !c.is_control()).take(64).collect()),
        Some(n @ Value::Number(_)) => n.clone(),
        _ => Value::Null,
    };
    let parts = v.get("parts").cloned().unwrap_or(Value::Null);
    // (the address the hour's limit counts, api.rs client_ip; and which way it came: through reforgedalliance.com
    //  (Caddy, 443) or to the API's own port. The address itself is never kept)
    let fwd = forwarded_for(peer, &headers);
    let key = ip_key(fwd.unwrap_or_else(|| canonical(peer.ip())));
    let route = if fwd.is_some() { "site" } else { "direct" };
    let now = crate::db::now();
    let today = now.div_euclid(86_400);
    // (the check and the write under one lock: two of the same id at once keep one)
    let mut limits = app.problem_limits.lock().unwrap();
    if find(&app.data, &id).is_some() {
        return Ok(Json(json!({ "ok": true, "id": id, "duplicate": true })));
    }
    let at = Instant::now();
    if !limits.allowed(&key, at) {
        return Err(too_many("Too many reports from here in the last hour: wait a while, or save the report to a file and send it to us."));
    }
    if count_day(&app.data, today) >= PER_DAY_ALL {
        return Err(too_many("The server has taken all the reports it can today: save the report to a file and send it to us."));
    }
    let mut kept = Map::new();
    kept.insert("id".into(), json!(id));
    kept.insert("code".into(), json!(code));
    kept.insert("created".into(), created);
    kept.insert("received".into(), json!(iso(now)));
    kept.insert("received_unix".into(), json!(now));
    kept.insert("route".into(), json!(route));
    kept.insert("server".into(), json!(env!("CARGO_PKG_VERSION")));
    kept.insert("text".into(), json!(text));
    kept.insert("parts".into(), parts);
    store(&app.data, today, &id, &Value::Object(kept)).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("The report could not be kept: {}", e)))?;
    limits.record(&key, at);
    drop(limits);
    println!("sc64-server: report {} ({}) received", id, code);
    Ok(Json(json!({ "ok": true, "id": id })))
}

fn too_large() -> ApiError {
    ApiError(StatusCode::PAYLOAD_TOO_LARGE, format!("That report is too large ({} KB at most): untick the logs and send it again, or save it to a file.", MAX_BYTES / 1024))
}

/// A report written whole: to a part file first, then renamed, so nothing reads half of one
pub fn store(data: &Path, day: i64, id: &str, report: &Value) -> Result<PathBuf, String> {
    let top = reports_dir(data);
    let dir = top.join(day_name(day));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        // (reports name a player's computer: the server's own user only)
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&top, std::fs::Permissions::from_mode(0o700));
    }
    let (part, file) = (dir.join(format!("{}.part", id)), dir.join(format!("{}.json", id)));
    std::fs::write(&part, serde_json::to_vec_pretty(report).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&part, &file).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        e.to_string()
    })?;
    Ok(file)
}

/// The day folders older than KEEP_DAYS before `today` let go; returns how many reports went with them
pub fn sweep(data: &Path, today: i64) -> usize {
    let mut gone = 0;
    for (day, dir) in day_folders(data) {
        if day < today - KEEP_DAYS {
            let n = reports_in(&dir).len();
            if std::fs::remove_dir_all(&dir).is_ok() {
                gone += n;
            }
        }
    }
    gone
}

async fn admin_list(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    crate::more::admin(&app, &headers)?;
    let since = match q.get("since").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(s) => parse_day(s).map(|d| d * 86_400).or_else(|| s.parse::<i64>().ok()).ok_or_else(|| bad("since is a day (YYYY-MM-DD) or seconds since 1970."))?,
        None => crate::db::now() - 7 * 86_400,
    };
    let limit = q.get("limit").and_then(|s| s.parse::<usize>().ok()).unwrap_or(100).clamp(1, LIST_MAX);
    let mut found: Vec<(i64, String, Value, usize)> = Vec::new();
    for (_, dir) in day_folders(&app.data).into_iter().filter(|(d, _)| (d + 1) * 86_400 > since) {
        for p in reports_in(&dir) {
            let Ok(bytes) = std::fs::read(&p) else { continue };
            let Ok(r) = serde_json::from_slice::<Value>(&bytes) else { continue };
            let t = r["received_unix"].as_i64().unwrap_or(0);
            if t >= since {
                found.push((t, r["id"].as_str().unwrap_or("").to_string(), r, bytes.len()));
            }
        }
    }
    found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let total = found.len();
    let (mut list, mut bytes) = (Vec::new(), 0usize);
    for (_, _, r, n) in found {
        if list.len() >= limit || (bytes + n > LIST_BYTES && !list.is_empty()) {
            break;
        }
        bytes += n;
        list.push(r);
    }
    Ok(Json(json!({ "more": list.len() < total, "reports": list })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days() {
        assert_eq!(day_name(0), "1970-01-01");
        assert_eq!(parse_day("2026-12-10"), Some(days_from_civil(2026, 12, 10)));
        assert_eq!(day_name(parse_day("2024-02-29").unwrap()), "2024-02-29");
        assert_eq!(parse_day("2026-02-30"), None);
        assert_eq!(parse_day("2026-1-10"), None);
        assert_eq!(parse_day("../../etc"), None);
        assert_eq!(iso(1_797_000_000), "2026-12-11T14:40:00Z");
        for d in [-1000, 0, 59, 60, 365, 20_432, 30_000] {
            assert_eq!(parse_day(&day_name(d)), Some(d));
        }
    }

    #[test]
    fn ids_and_codes() {
        assert!(valid_id("R-7KQ2-M9XD"));
        assert!(valid_id("R-0000-ZZZZ"));
        for bad in ["R-7kq2-M9XD", "R-7KQ2M9XD", "R-7KQ2-M9X", "R-7KQ2-M9XDD", "X-7KQ2-M9XD", "R-../.-abcd", "R-7KQ2/M9XD", "R-7KQ2-M9X\u{e9}"] {
            assert!(!valid_id(bad), "{}", bad);
        }
        assert!(valid_code("RF-202") && valid_code("RF-900"));
        for bad in ["RF-20", "RF-2020", "rf-202", "RF-2O2", "XX-202"] {
            assert!(!valid_code(bad), "{}", bad);
        }
    }

    #[test]
    fn an_address_has_ten_an_hour() {
        let mut l = Limits::default();
        let t0 = Instant::now();
        for _ in 0..PER_ADDRESS_HOUR {
            assert!(l.allowed("203.0.113.5", t0));
            l.record("203.0.113.5", t0);
        }
        assert!(!l.allowed("203.0.113.5", t0 + Duration::from_secs(60)));
        assert!(l.allowed("203.0.113.6", t0 + Duration::from_secs(60)), "another address has its own");
        assert!(l.allowed("203.0.113.5", t0 + HOUR + Duration::from_secs(1)), "an hour later again");
    }

    #[test]
    fn the_sweep_lets_old_days_go() {
        let d = std::env::temp_dir().join(format!("sc64-problems-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let today = parse_day("2026-12-10").unwrap();
        for (day, id) in [(today, "R-AAAA-0001"), (today - KEEP_DAYS, "R-AAAA-0002"), (today - KEEP_DAYS - 1, "R-AAAA-0003"), (today - 90, "R-AAAA-0004")] {
            store(&d, day, id, &json!({ "id": id })).unwrap();
        }
        std::fs::create_dir_all(reports_dir(&d).join("keep-me")).unwrap();
        assert_eq!(sweep(&d, today), 2);
        assert!(find(&d, "R-AAAA-0001").is_some() && find(&d, "R-AAAA-0002").is_some(), "30 days are kept");
        assert!(find(&d, "R-AAAA-0003").is_none() && find(&d, "R-AAAA-0004").is_none());
        assert!(!reports_dir(&d).join("2026-09-11").exists());
        assert!(reports_dir(&d).join("keep-me").is_dir(), "a folder that isn't a day is left alone");
        assert_eq!(sweep(&d, today), 0);
        let _ = std::fs::remove_dir_all(&d);
    }
}
