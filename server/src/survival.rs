// Server 0.8.0 (2026-12-20, builder rsurv1): Reforged Survival, the single-player wave mode (work/reforgedsurvival/PLAN.md).
// The server sets the week's seed, takes a Ranked run's result with its replay, and keeps the boards. Signed-in calls
// only (a Bearer token, like the rest of the API).
//   GET  /api/v1/survival/seed                the week's seed: {week, seed, starts, ends, now, previous_open}
//        The week runs Monday 00:00 UTC to the next Monday; its seed is made by the server at the first request of
//        the week (random, 7 digits so that the game's option text and a replay's number kinds both keep it exactly)
//        and never changes. The launcher passes it to the game (ReforgedRSurvivalSeed) for a Ranked run.
//   POST /api/v1/survival/results?mode=ranked&seed=N&rounds=N&seconds=N&score=N&build=TEXT    the replay file as the body
//        Only a Ranked run played on the server's seed of this week (or of the week before, for the first GRACE seconds of a
//        week: a game started before the change) is counted; the replay must be the run's own: a Forged Alliance replay
//        whose map is a Reforged Survival map, whose options say the mode is on, Ranked, with that seed and without
//        cheats nor test options, and that holds at least the seconds claimed (and the seconds are at least what the
//        rounds' build times add up to). One replay is one run (409 for a copy); every replay is also
//        put in the vault (api.rs upload_replay's folder), visible to its player.
//        -> {id, week, rank_week, rank_all, best_week, best_all, replay}
//   GET  /api/v1/survival/board?scope=week|all&week=N&limit=N    the board: each player's best run, by rounds (more
//        first), then seconds (fewer first), then score (more first), then the earlier run; at most TOP entries; with
//        the caller's own place ("mine") even when it is further down. Names are the accounts' names, nothing else.
//   GET  /api/v1/survival/me                  the caller's best this week and of all time, and the last runs
//   GET  /api/v1/survival/runs/{id}/replay    a run's replay: for the runs on a board's top TOP (kept for good) and
//        for one's own
//   The check (0.8.4, 2026-12-22, builder leaderproof): the server cannot play a replay (the game's own files are not on it, and
//   must not be), so a trusted PC does: tools/survival_check.py, run by the owner, asks for the runs not checked yet, plays each
//   replay headless with the game's own program, reads what the SIM wrote (rounds cleared, score, seconds, the seed) and posts
//   it back. The server compares it with the claim (judge) and keeps the answer on the run: status 0 not checked, 1 verified,
//   2 rejected (the claim is better than the replay proves: off the boards for good), 3 could not be checked (another game
//   build, a replay that does not play, a play that differs from the second one: waits for a person).
//   GET  /api/v1/survival/admin/pending?limit=N&all=0|1[&state=unchecked]   admins only: runs not checked yet (or, state=unchecked, the
//        ones the checker could not decide), the top boards' (kept) ones first
//   POST /api/v1/survival/admin/verify                      admins only: {run, outcome: played|failed|reset, ...} (see verify)
//   The boards still show unchecked runs (old launchers' scores are never lost), each with "verified": false; a rejected run is
//   on no board. GET board takes verified=1 for the checked runs only.
// The wave tables (2026-12-30, game build ui-110): the mode has two, 1 = the waves as they were to ui-109, 2 = the running clock. A board never
//   mixes them. A week has one table for ever (rsurv_weeks.tbl, written when the week's seed is made): 2 from the week in the setting
//   `rsurv_table2_from` on (`sc64-server survival-table2 next|WEEK|off`; unset: never, and then every answer is as it was before tables).
//   GET seed: + table, table_from, and in a week of table 2 min_build. GET board: + table; scope=all takes table=1|2 (default: this week's).
//   GET me: + table, best_all_old in a week of table 2. POST results takes table=N (missing: 1); it and the replay's own option must be the week's.
//   A launcher that knows tables says `tables=2` when it asks for the seed or the board. One that does not is told to update in a week of
//   table 2 (NEED_UPDATE), so that nobody plays a long run that cannot be counted.
//   On table 2 every round comes at the same second for everyone: more rounds, then MORE seconds, then more score.
// Limits: results 20 an hour and 100 a day for an account, 60 an hour for an address; reads 60 a minute for an
// account. (429). The replays of the TOP of every week's board and of the all-time board are not let go by the vault's
// pruning (safety.rs prune_replays); the others age out like any replay.
use crate::api::{auth, bad, client_ip, ip_key, ApiError, Res};
use crate::db::now;
use crate::App;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rand::Rng;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A week in seconds; weeks start on a Monday 00:00 UTC (1970-01-01 was a Thursday: day 4 is the first Monday)
pub const WEEK: i64 = 7 * 86_400;
const SHIFT: i64 = 4 * 86_400;
/// For this long after a week changes, a run on the week before's seed is still counted for that week
pub const GRACE: i64 = 3 * 3600;
/// The board's length, and how many of each board keep their replays
pub const TOP: i64 = 100;
pub const RESULTS_PER_HOUR: usize = 20;
pub const RESULTS_PER_DAY: i64 = 100;
pub const RESULTS_PER_HOUR_ADDRESS: usize = 60;
pub const READS_PER_MINUTE: usize = 60;
const MAX_ROUNDS: i64 = 100_000;
const MAX_SECONDS: i64 = 7 * 86_400;
const MAX_SCORE: i64 = 1_000_000_000_000;

/// The week a time is in (weeks since the first Monday of 1970)
pub fn week_of(t: i64) -> i64 {
    (t - SHIFT).div_euclid(WEEK)
}

/// The first second of a week
pub fn week_start(week: i64) -> i64 {
    week * WEEK + SHIFT
}

/// The wave tables this server knows, the game build the second needs, and what a launcher that knows only the first is told
pub const TABLE_NEW: i64 = 2;
pub const TABLE_NEW_BUILD: i64 = 110;
pub const NEED_UPDATE: &str = "This week's Ranked is played on new waves. Update the launcher and the game first (game build ui-110 or later).";
pub const OTHER_WAVES: &str = "That run was played on other waves than this week's.";
const TABLE2_FROM: &str = "rsurv_table2_from";

pub fn routes(r: Router<Arc<App>>) -> Router<Arc<App>> {
    r.route("/api/v1/survival/seed", get(seed))
        .route("/api/v1/survival/results", post(submit))
        .route("/api/v1/survival/board", get(board))
        .route("/api/v1/survival/me", get(me))
        .route("/api/v1/survival/runs/{id}/replay", get(run_replay))
        .route("/api/v1/survival/admin/pending", get(admin_pending))
        .route("/api/v1/survival/admin/verify", post(admin_verify))
}

/// A run's check: not done yet / the replay proves the claim / it does not / it could not be done (waits for a person)
pub const NOT_CHECKED: i64 = 0;
pub const VERIFIED: i64 = 1;
pub const REJECTED: i64 = 2;
pub const UNCHECKABLE: i64 = 3;

pub fn status_name(status: i64) -> &'static str {
    match status {
        VERIFIED => "verified",
        REJECTED => "rejected",
        UNCHECKABLE => "unchecked",
        _ => "pending",
    }
}

pub fn migrate(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS rsurv_weeks (
            week INTEGER PRIMARY KEY,
            seed INTEGER NOT NULL,
            created INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS rsurv_runs (
            id INTEGER PRIMARY KEY,
            user_id INTEGER NOT NULL,
            week INTEGER NOT NULL,
            rounds INTEGER NOT NULL,
            seconds INTEGER NOT NULL,
            score INTEGER NOT NULL,
            mode TEXT NOT NULL,
            seed INTEGER NOT NULL,
            build TEXT NOT NULL,
            replay_id INTEGER,
            created INTEGER NOT NULL,
            keep INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS rsurv_settings (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS rsurv_runs_user ON rsurv_runs (user_id, week);
        CREATE INDEX IF NOT EXISTS rsurv_runs_week ON rsurv_runs (week, rounds DESC);",
    )
    .map_err(|e| format!("cannot set up the survival tables: {}", e))?;
    // (0.8.4) the replay check: what the checker found (see "the check" below). Every run made before this has status 0 = not
    // checked yet; none is lost or changed.
    let has = |table: &str, col: &str| -> bool {
        conn.prepare(&format!("PRAGMA table_info({})", table))
            .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(1)).map(|i| i.filter_map(Result::ok).collect::<Vec<String>>()))
            .map(|names| names.iter().any(|n| n.eq_ignore_ascii_case(col)))
            .unwrap_or(false)
    };
    for (col, decl) in [
        ("status", "INTEGER NOT NULL DEFAULT 0"),
        ("checked_at", "INTEGER NOT NULL DEFAULT 0"),
        ("check_rounds", "INTEGER"),
        ("check_seconds", "INTEGER"),
        ("check_score", "INTEGER"),
        ("check_note", "TEXT NOT NULL DEFAULT ''"),
        ("check_engine", "TEXT NOT NULL DEFAULT ''"),
    ] {
        if !has("rsurv_runs", col) {
            conn.execute_batch(&format!("ALTER TABLE rsurv_runs ADD COLUMN {} {}", col, decl)).map_err(|e| format!("cannot add rsurv_runs.{}: {}", col, e))?;
        }
    }
    // (the wave tables: every week and every run from before is of table 1)
    for table in ["rsurv_weeks", "rsurv_runs"] {
        if !has(table, "tbl") {
            conn.execute_batch(&format!("ALTER TABLE {} ADD COLUMN tbl INTEGER NOT NULL DEFAULT 1", table)).map_err(|e| format!("cannot add {}.tbl: {}", table, e))?;
        }
    }
    conn.execute_batch("CREATE INDEX IF NOT EXISTS rsurv_runs_status ON rsurv_runs (status, keep);").map_err(|e| format!("cannot index rsurv_runs.status: {}", e))
}

// --- the limits (memory only) ---

#[derive(Default)]
pub struct Limits {
    hits: HashMap<String, Vec<Instant>>,
}

impl Limits {
    /// Counts one more hit under `key` unless it has `max` in the last `window`; false: over the limit
    pub fn allow(&mut self, key: &str, max: usize, window: Duration) -> bool {
        let t = Instant::now();
        if self.hits.len() > 20_000 {
            self.hits.retain(|_, v| v.last().map(|l| t.duration_since(*l) < Duration::from_secs(3600)).unwrap_or(false));
        }
        let v = self.hits.entry(key.to_string()).or_default();
        v.retain(|h| t.duration_since(*h) < window);
        if v.len() >= max {
            return false;
        }
        v.push(t);
        true
    }
}

pub(crate) fn too_many(what: &str) -> ApiError {
    ApiError(StatusCode::TOO_MANY_REQUESTS, format!("That's the limit of {} for now: try again later.", what))
}

fn read_limit(app: &App, user: i64) -> Result<(), ApiError> {
    if app.rsurv_limits.lock().unwrap().allow(&format!("read:{}", user), READS_PER_MINUTE, Duration::from_secs(60)) {
        Ok(())
    } else {
        Err(too_many("reads"))
    }
}

// --- the weeks' seeds ---

/// The week's seed, made at the first ask: 7 digits (1,000,000 to 15,999,999: exact as text and as a 32-bit float)
pub fn week_seed(conn: &Connection, week: i64) -> i64 {
    let read = || conn.query_row("SELECT seed FROM rsurv_weeks WHERE week = ?1", params![week], |r| r.get::<_, i64>(0)).optional().ok().flatten();
    if let Some(s) = read() {
        return s;
    }
    let seed = rand::thread_rng().gen_range(1_000_000i64..16_000_000);
    let tbl = if table2_from(conn).is_some_and(|from| week >= from) { TABLE_NEW } else { 1 };
    let _ = conn.execute("INSERT OR IGNORE INTO rsurv_weeks (week, seed, created, tbl) VALUES (?1, ?2, ?3, ?4)", params![week, seed, now(), tbl]);
    read().unwrap_or(seed)
}

/// The first week of table 2, if one is set
pub fn table2_from(conn: &Connection) -> Option<i64> {
    conn.query_row("SELECT value FROM rsurv_settings WHERE key = ?1", params![TABLE2_FROM], |r| r.get(0)).optional().ok().flatten()
}

/// Sets it (None: never). A week that has its seed keeps its table, so the first one must be a week to come at time `t`.
pub fn set_table2_from(conn: &Connection, from: Option<i64>, t: i64) -> Result<(), String> {
    match from {
        Some(w) if w <= week_of(t) => return Err(format!("week {} has begun already: a week never changes its waves (the next one is {})", w, week_of(t) + 1)),
        Some(w) => conn.execute("INSERT INTO rsurv_settings (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value", params![TABLE2_FROM, w]),
        None => conn.execute("DELETE FROM rsurv_settings WHERE key = ?1", params![TABLE2_FROM]),
    }
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// The wave table a week is played on (its row is made if it has none)
pub fn week_table(conn: &Connection, week: i64) -> i64 {
    week_seed(conn, week);
    conn.query_row("SELECT tbl FROM rsurv_weeks WHERE week = ?1", params![week], |r| r.get(0)).unwrap_or(1)
}

/// (the admin command) The first week of table 2 set by a word: next, off, or a week's number. The state after it, or without a word:
/// (this week, its table, the first week of table 2)
impl crate::db::Db {
    pub fn survival_table2(&self, word: Option<&str>, t: i64) -> Result<(i64, i64, Option<i64>), String> {
        let this = week_of(t);
        match word {
            None => {}
            Some("off") => set_table2_from(&self.conn, None, t)?,
            Some("next") => set_table2_from(&self.conn, Some(this + 1), t)?,
            Some(w) => set_table2_from(&self.conn, Some(w.parse().map_err(|_| format!("next, off or a week's number, not {}", w))?), t)?,
        }
        Ok((this, week_table(&self.conn, this), table2_from(&self.conn)))
    }
}

/// Are the tables spoken of at all? (Not while there is only the first and no week is set for the second.)
fn tables_told(conn: &Connection, this_table: i64) -> bool {
    this_table != 1 || table2_from(conn).is_some()
}

/// Does the asking launcher know the wave tables up to `table`?
fn knows(q: &HashMap<String, String>, table: i64) -> bool {
    table <= q.get("tables").and_then(|t| t.trim().parse().ok()).unwrap_or(1)
}

/// The week a seed counts for at time `t`: this week's own, or (for the first GRACE seconds of a week) the week before's
pub fn week_for_seed(conn: &Connection, t: i64, seed: i64) -> Option<i64> {
    let this = week_of(t);
    if week_seed(conn, this) == seed {
        Some(this)
    } else if t < week_start(this) + GRACE && week_seed(conn, this - 1) == seed {
        Some(this - 1)
    } else {
        None
    }
}

async fn seed(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    read_limit(&app, user.id)?;
    let t = now();
    let week = week_of(t);
    let db = app.db.lock().unwrap();
    let (seed, table) = (week_seed(&db.conn, week), week_table(&db.conn, week));
    if !knows(&q, table) {
        return Err(bad(NEED_UPDATE));
    }
    let mut out = json!({ "week": week, "seed": seed, "starts": week_start(week), "ends": week_start(week + 1), "now": t,
                          "previous_open": t < week_start(week) + GRACE });
    if tables_told(&db.conn, table) {
        out["table"] = json!(table);
        out["table_from"] = json!(table2_from(&db.conn));
        if table == TABLE_NEW {
            out["min_build"] = json!(TABLE_NEW_BUILD);
        }
    }
    Ok(Json(out))
}

// --- a result ---

pub(crate) fn num(q: &HashMap<String, String>, k: &str, max: i64) -> Result<i64, ApiError> {
    let v = q.get(k).and_then(|s| s.trim().parse::<i64>().ok()).ok_or_else(|| bad(format!("{} is a whole number.", k)))?;
    if !(0..=max).contains(&v) {
        return Err(bad(format!("{} is out of range.", k)));
    }
    Ok(v)
}

/// A game option as text (a lobby option is text; a number too): "1234567"
pub(crate) fn option_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// Does a replay's header name a sim mod? (One can make a run worthless: units that cannot die, free mass. The header's mods are the game's sim
/// mods; one that says it is UI-only changes nothing in the game and may stay. A header that does not say counts as a sim mod.)
/// `own`: the uid of a mod that belongs to the game itself ("": none).
pub(crate) fn sim_mods(mods: &Value, own: &str) -> bool {
    let is_own = |m: &Value| !own.is_empty() && m.get("uid").and_then(Value::as_str).is_some_and(|u| u.eq_ignore_ascii_case(own));
    let is_sim_mod = |m: &Value| m.get("ui_only").and_then(Value::as_bool) != Some(true) && !is_own(m);
    match mods {
        Value::Object(m) => m.values().any(is_sim_mod),
        Value::Array(a) => a.iter().any(is_sim_mod),
        _ => false,
    }
}

/// The shortest time in which `rounds` rounds can be survived. Table 1: the build phases alone, 4 minutes in round 1 and 75 seconds in every later
/// one. Table 2: a round counts at the earliest while its own wave lives, and two waves are never less than 100 seconds apart in Ranked.
pub fn least_seconds(table: i64, rounds: i64) -> i64 {
    if rounds < 1 {
        0
    } else {
        240 + (if table == TABLE_NEW { 100 } else { 75 }) * (rounds - 1)
    }
}

/// Is this replay the run it is sent for: a Reforged Survival game, the mode on, Ranked, on this seed and wave table, no cheats, no sim mods, with
/// the claimed time inside it. Ok: (the map's folder, its beats). Err: why not, for the player.
pub fn check_replay(body: &[u8], seed: i64, seconds: i64, table: i64) -> Result<(String, i64), String> {
    let h = sc64_replay::header(body).map_err(|_| "That isn't a Forged Alliance replay.".to_string())?;
    let folder = sc64_replay::map_folder(&h.map);
    if !folder.to_ascii_lowercase().starts_with("reforged_survival") {
        return Err("That replay isn't a Reforged Survival game.".into());
    }
    let opts = h.scenario.get("Options").cloned().unwrap_or(Value::Null);
    if option_text(opts.get("ReforgedRSurvival")) != "on" {
        return Err("That replay's game didn't have the Reforged Survival mode on.".into());
    }
    let mode = option_text(opts.get("ReforgedRSurvivalMode"));
    if !(mode.is_empty() || mode == "ranked") {
        return Err("That replay's game wasn't Ranked.".into());
    }
    if option_text(opts.get("ReforgedRSurvivalSeed")) != seed.to_string() {
        return Err("That replay's game wasn't played on the week's seed.".into());
    }
    // (a game that does not say is on table 1: a launcher or a game build that knows no other)
    let played = option_text(opts.get("ReforgedRSurvivalTable"));
    if (if played.is_empty() { "1" } else { played.as_str() }) != table.to_string() {
        return Err(OTHER_WAVES.into());
    }
    if h.cheats || option_text(opts.get("CheatsEnabled")) == "true" {
        return Err("That replay's game had cheats on.".into());
    }
    if sim_mods(&h.mods, "") {
        return Err("That replay's game had mods on.".into());
    }
    // (the mode's test options shorten the times or start late: never in a counted run)
    for k in ["ReforgedRSurvivalTimes", "ReforgedRSurvivalStartRound", "ReforgedRSurvivalStraggle"] {
        if !option_text(opts.get(k)).is_empty() {
            return Err("That replay's game used the mode's test options.".into());
        }
    }
    let beats = sc64_replay::stream(body, h.stream_offset).beats as i64;
    if seconds > beats / 10 + 5 {
        return Err("That replay is shorter than the time you claim.".into());
    }
    // (a Ranked run cannot be paused: the game refuses every way of asking, so the replay's command stream holds no pause request.
    // Game builds before ui-81 let a Ranked run pause; a run of theirs that did is refused here, one that never did is counted.)
    if pause_requests(body, h.stream_offset) > 0 {
        return Err("That run was paused. A Ranked Reforged Survival run can't be paused.".into());
    }
    Ok((folder, beats))
}

/// How many times the replay's command stream asks for a pause (message 4, RequestPause; a message is its type, its length as 16 bits
/// including these three bytes, its payload: the same walk as sc64_replay::stream, which counts only the beats).
fn pause_requests(data: &[u8], from: usize) -> u32 {
    let (mut p, mut n) = (from, 0u32);
    while p + 3 <= data.len() {
        let len = (data[p + 1] as usize | (data[p + 2] as usize) << 8).max(3);
        if p + len > data.len() {
            break;
        }
        if data[p] == 4 {
            n += 1;
        }
        p += len;
    }
    n
}

async fn submit(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Res {
    let user = auth(&app, &headers)?;
    {
        let mut l = app.rsurv_limits.lock().unwrap();
        if !l.allow(&format!("res:{}", user.id), RESULTS_PER_HOUR, Duration::from_secs(3600))
            || !l.allow(&format!("resip:{}", ip_key(client_ip(peer, &headers))), RESULTS_PER_HOUR_ADDRESS, Duration::from_secs(3600))
        {
            return Err(too_many("results"));
        }
    }
    let t = now();
    if app.db.lock().unwrap().conn.query_row("SELECT COUNT(*) FROM rsurv_runs WHERE user_id = ?1 AND created > ?2", params![user.id, t - 86_400], |r| r.get::<_, i64>(0)).unwrap_or(0)
        >= RESULTS_PER_DAY
    {
        return Err(too_many("results a day"));
    }
    let mode = q.get("mode").map(|m| m.trim().to_ascii_lowercase()).unwrap_or_default();
    if mode != "ranked" {
        return Err(bad("Only Ranked runs are counted."));
    }
    let (seed, rounds, seconds, score) = (num(&q, "seed", i64::MAX / 2)?, num(&q, "rounds", MAX_ROUNDS)?, num(&q, "seconds", MAX_SECONDS)?, num(&q, "score", MAX_SCORE)?);
    let build = crate::api::clean(q.get("build").map(String::as_str).unwrap_or(""), 40);
    // (which week's seed it is: this week's, or the one before's in the first hours of a week)
    let (week, table) = {
        let db = app.db.lock().unwrap();
        let week = week_for_seed(&db.conn, t, seed).ok_or_else(|| bad("That isn't this week's seed."))?;
        (week, week_table(&db.conn, week))
    };
    // (the wave table the run says: none is a launcher that knows only the first)
    let said = if q.contains_key("table") { num(&q, "table", 99)? } else { 1 };
    if said != table {
        return Err(bad(if q.contains_key("table") { OTHER_WAVES } else { NEED_UPDATE }));
    }
    if body.len() > crate::api::MAX_REPLAY {
        return Err(bad("That replay is too large."));
    }
    if seconds < least_seconds(table, rounds) {
        return Err(bad("That's less time than that many rounds take."));
    }
    let (map, _beats) = check_replay(&body, seed, seconds, table).map_err(bad)?;
    if app.db.lock().unwrap().replays_today(user.id) >= crate::api::REPLAYS_PER_DAY {
        return Err(too_many("replays a day"));
    }
    let sha = crate::db::hex(&Sha256::digest(&body));
    let title = format!("Reforged Survival, week {}: {} rounds", week, rounds);
    let (replay_id, new) = {
        let db = app.db.lock().unwrap();
        let (id, new) = db.add_replay(user.id, &title, &map, &user.name, body.len() as i64, &sha, None).map_err(bad)?;
        if !new {
            // (a copy of a file already in the vault: one replay is one run, and only its own player's)
            let used: i64 = db.conn.query_row("SELECT COUNT(*) FROM rsurv_runs WHERE replay_id = ?1", params![id], |r| r.get(0)).unwrap_or(0);
            let mine = db.replay(id).map(|r| r.uploader == user.name).unwrap_or(false);
            if used > 0 || !mine {
                return Err(ApiError(StatusCode::CONFLICT, "That replay has been sent already.".into()));
            }
        }
        db.share_replay(id, &[user.id]);
        (id, new)
    };
    if new {
        let beats = sc64_replay::header(&body).map(|h| sc64_replay::stream(&body, h.stream_offset).beats as i64).unwrap_or(0);
        app.db.lock().unwrap().set_replay_beats(replay_id, beats);
        let dir = app.data.join("replays");
        let write = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(format!("{}.SCFAReplay", replay_id)), &body));
        if let Err(e) = write {
            app.db.lock().unwrap().drop_replay(replay_id);
            return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("The replay could not be kept: {}", e)));
        }
    }
    let db = app.db.lock().unwrap();
    db.conn
        .execute(
            "INSERT INTO rsurv_runs (user_id, week, rounds, seconds, score, mode, seed, build, replay_id, created, tbl) VALUES (?1, ?2, ?3, ?4, ?5, 'ranked', ?6, ?7, ?8, ?9, ?10)",
            params![user.id, week, rounds, seconds, score, seed, build, replay_id, t, table],
        )
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let run = db.conn.last_insert_rowid();
    refresh_keep(&db.conn, TOP);
    let (_, week_mine, _) = board_of(&db.conn, Board::Week(week), 1, Some(user.id));
    let (_, all_mine, _) = board_of(&db.conn, Board::All(table), 1, Some(user.id));
    let rank = |e: &Option<Entry>| e.as_ref().map(|e| e.rank);
    println!("sc64-server: {} sent a Reforged Survival run: {} rounds, {} s (week {})", user.name, rounds, seconds, week);
    Ok(Json(json!({
        "id": run, "week": week, "replay": replay_id,
        "rank_week": rank(&week_mine), "rank_all": rank(&all_mine),
        "best_week": week_mine.as_ref().map(|e| e.run == run).unwrap_or(false), "best_all": all_mine.as_ref().map(|e| e.run == run).unwrap_or(false),
    })))
}

// --- the boards ---

pub struct Entry {
    pub status: i64,
    pub rank: i64,
    pub run: i64,
    pub user: i64,
    pub name: String,
    pub rounds: i64,
    pub seconds: i64,
    pub score: i64,
    pub build: String,
    pub created: i64,
    pub week: i64,
    pub kept: bool,
}

impl Entry {
    fn json(&self) -> Value {
        json!({ "rank": self.rank, "run": self.run, "name": self.name, "rounds": self.rounds, "seconds": self.seconds, "score": self.score,
                "build": self.build, "created": self.created, "week": self.week, "replay": self.kept,
                "verified": self.status == VERIFIED, "check": status_name(self.status) })
    }
}

/// Which board: a week's (all its runs are of the week's wave table), or the all-time one of a wave table
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Board {
    Week(i64),
    All(i64),
}

/// The order of runs, written with the table's name or alias in front of each column (the time: the shorter first on wave table 1, the longer
/// first on table 2, where the rounds come by the clock and more time is a longer life; runs of two tables are never compared)
fn order(t: &str) -> String {
    format!("{t}.rounds DESC, CASE WHEN {t}.tbl = 2 THEN -{t}.seconds ELSE {t}.seconds END ASC, {t}.score DESC, {t}.id ASC", t = t)
}

/// A board: each player's best run, ranked. (the first `limit` entries, the caller's own
/// entry wherever it is, and how many players are on the board)
pub fn board_of(conn: &Connection, which: Board, limit: i64, me: Option<i64>) -> (Vec<Entry>, Option<Entry>, i64) {
    board_of_checked(conn, which, limit, me, false)
}

/// The same; `verified_only`: only the runs the replay check proved. A rejected run is on no board (its player's best is then
/// their best of the others).
pub fn board_of_checked(conn: &Connection, which: Board, limit: i64, me: Option<i64>, verified_only: bool) -> (Vec<Entry>, Option<Entry>, i64) {
    let (of, key) = match which {
        Board::Week(week) => ("r.week = ?1", week),
        Board::All(table) => ("r.tbl = ?1", table),
    };
    let only = if verified_only { format!("r.status = {}", VERIFIED) } else { format!("r.status <> {}", REJECTED) };
    let sql = format!(
        "WITH best AS (
            SELECT r.*, ROW_NUMBER() OVER (PARTITION BY r.user_id ORDER BY {r}) AS n FROM rsurv_runs r WHERE {of} AND {only}),
         ranked AS (
            SELECT b.id, b.user_id, u.name, b.rounds, b.seconds, b.score, b.build, b.created, b.week, b.keep, b.status,
                   ROW_NUMBER() OVER (ORDER BY {b}) AS rank
            FROM best b JOIN users u ON u.id = b.user_id WHERE b.n = 1 AND u.banned = 0)
         SELECT rank, id, user_id, name, rounds, seconds, score, build, created, week, keep, status FROM ranked",
        r = order("r"),
        b = order("b"),
        of = of,
        only = only
    );
    let row = |r: &rusqlite::Row| -> rusqlite::Result<Entry> {
        Ok(Entry {
            rank: r.get(0)?, run: r.get(1)?, user: r.get(2)?, name: r.get(3)?, rounds: r.get(4)?, seconds: r.get(5)?, score: r.get(6)?,
            build: r.get(7)?, created: r.get(8)?, week: r.get(9)?, kept: r.get::<_, i64>(10)? != 0, status: r.get(11)?,
        })
    };
    let top: Vec<Entry> = conn
        .prepare(&format!("{} ORDER BY rank LIMIT ?2", sql))
        .and_then(|mut st| st.query_map(params![key, limit], row).map(|rows| rows.filter_map(Result::ok).collect()))
        .unwrap_or_default();
    let mine = me.and_then(|u| conn.query_row(&format!("{} WHERE user_id = ?2", sql), params![key, u], row).optional().ok().flatten());
    let total = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM (SELECT r.user_id FROM rsurv_runs r JOIN users u ON u.id = r.user_id WHERE {} AND u.banned = 0 AND {} GROUP BY r.user_id)", of, only),
            params![key],
            |r| r.get(0),
        )
        .unwrap_or(0);
    (top, mine, total)
}

/// Marks the runs whose replays are kept for good: the best run of each of the first `top` players of every week's board
/// and of the all-time board of each wave table
pub fn refresh_keep(conn: &Connection, top: i64) {
    let (r, b) = (order("r"), order("b"));
    let _ = conn.execute("UPDATE rsurv_runs SET keep = 0 WHERE keep <> 0", []);
    let _ = conn.execute(
        &format!(
            "UPDATE rsurv_runs SET keep = 1 WHERE id IN (
                SELECT id FROM (
                    SELECT b.id, ROW_NUMBER() OVER (PARTITION BY b.tbl ORDER BY {b}) AS rank
                    FROM (SELECT r.*, ROW_NUMBER() OVER (PARTITION BY r.user_id, r.tbl ORDER BY {r}) AS n
                          FROM rsurv_runs r JOIN users u ON u.id = r.user_id WHERE u.banned = 0 AND r.status <> 2) b WHERE b.n = 1) WHERE rank <= ?1)
             OR id IN (
                SELECT id FROM (
                    SELECT b.id, ROW_NUMBER() OVER (PARTITION BY b.week ORDER BY {b}) AS rank
                    FROM (SELECT r.*, ROW_NUMBER() OVER (PARTITION BY r.user_id, r.week ORDER BY {r}) AS n
                          FROM rsurv_runs r JOIN users u ON u.id = r.user_id WHERE u.banned = 0 AND r.status <> 2) b WHERE b.n = 1) WHERE rank <= ?1)",
            r = r,
            b = b
        ),
        params![top],
    );
}

async fn board(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    read_limit(&app, user.id)?;
    let this = week_of(now());
    let scope = q.get("scope").map(String::as_str).unwrap_or("week");
    let week = match scope {
        "all" => None,
        "week" => Some(match q.get("week") {
            Some(w) => w.trim().parse::<i64>().ok().filter(|w| (0..=this).contains(w)).ok_or_else(|| bad("That isn't a week."))?,
            None => this,
        }),
        _ => return Err(bad("scope is week or all.")),
    };
    let limit = q.get("limit").and_then(|l| l.parse::<i64>().ok()).unwrap_or(TOP).clamp(1, TOP);
    let db = app.db.lock().unwrap();
    let only_checked = q.get("verified").map(|v| v == "1").unwrap_or(false);
    let this_table = week_table(&db.conn, this);
    let table = match week {
        Some(w) => week_table(&db.conn, w),
        None => match q.get("table") {
            Some(t) => t.trim().parse::<i64>().ok().filter(|t| (1..=TABLE_NEW).contains(t)).ok_or_else(|| bad("That isn't a wave table."))?,
            // (one that knows only the first is shown the first)
            None => if knows(&q, this_table) { this_table } else { 1 },
        },
    };
    // (a launcher that cannot play this week is told so where it shows this week's board)
    if week == Some(this) && !knows(&q, table) {
        return Err(bad(NEED_UPDATE));
    }
    let (top, mine, total) = board_of_checked(&db.conn, week.map(Board::Week).unwrap_or(Board::All(table)), limit, Some(user.id), only_checked);
    let mut out = json!({
        "scope": if week.is_none() { "all" } else { "week" }, "week": week, "seed": week.map(|w| week_seed(&db.conn, w)),
        "total": total, "entries": top.iter().map(Entry::json).collect::<Vec<_>>(), "mine": mine.as_ref().map(Entry::json),
    });
    if tables_told(&db.conn, this_table) {
        out["table"] = json!(table);
    }
    Ok(Json(out))
}

async fn me(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    read_limit(&app, user.id)?;
    let week = week_of(now());
    let db = app.db.lock().unwrap();
    let table = week_table(&db.conn, week);
    let (_, best_week, _) = board_of(&db.conn, Board::Week(week), 1, Some(user.id));
    let (_, best_all, _) = board_of(&db.conn, Board::All(table), 1, Some(user.id));
    let recent: Vec<Value> = db
        .conn
        .prepare("SELECT id, week, rounds, seconds, score, build, created, keep, status, check_note FROM rsurv_runs WHERE user_id = ?1 ORDER BY id DESC LIMIT 20")
        .and_then(|mut st| {
            st.query_map(params![user.id], |r| {
                Ok(json!({ "run": r.get::<_, i64>(0)?, "week": r.get::<_, i64>(1)?, "rounds": r.get::<_, i64>(2)?, "seconds": r.get::<_, i64>(3)?,
                           "score": r.get::<_, i64>(4)?, "build": r.get::<_, String>(5)?, "created": r.get::<_, i64>(6)?, "replay": r.get::<_, i64>(7)? != 0,
                           "verified": r.get::<_, i64>(8)? == VERIFIED, "check": status_name(r.get::<_, i64>(8)?), "check_note": r.get::<_, String>(9)? }))
            })
            .map(|rows| rows.filter_map(Result::ok).collect())
        })
        .unwrap_or_default();
    let mut out = json!({
        "name": user.name, "week": week, "best_week": best_week.as_ref().map(Entry::json), "best_all": best_all.as_ref().map(Entry::json), "recent": recent,
    });
    if tables_told(&db.conn, table) {
        out["table"] = json!(table);
        if table != 1 {
            out["best_all_old"] = json!(board_of(&db.conn, Board::All(1), 1, Some(user.id)).1.as_ref().map(Entry::json));
        }
    }
    Ok(Json(out))
}

async fn run_replay(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Result<Response, ApiError> {
    let user = auth(&app, &headers)?;
    read_limit(&app, user.id)?;
    let replay = {
        let db = app.db.lock().unwrap();
        let row: Option<(i64, i64, Option<i64>)> =
            db.conn.query_row("SELECT user_id, keep, replay_id FROM rsurv_runs WHERE id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().ok().flatten();
        match row {
            Some((owner, keep, Some(replay))) if keep != 0 || owner == user.id || db.is_admin(user.id) => replay,
            _ => return Err(ApiError(StatusCode::NOT_FOUND, "No such replay.".into())),
        }
    };
    let bytes = std::fs::read(app.data.join("replays").join(format!("{}.SCFAReplay", replay)))
        .map_err(|_| ApiError(StatusCode::NOT_FOUND, "That replay's file has been let go.".into()))?;
    Ok((
        [(header::CONTENT_TYPE, "application/octet-stream".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"survival-run-{}.SCFAReplay\"", id))],
        Body::from(bytes),
    )
        .into_response())
}

// --- the check (0.8.4) ---

/// What a run claims (the launcher's numbers, from the game's own result line)
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub rounds: i64,
    pub seconds: i64,
    pub score: i64,
    pub seed: i64,
    pub table: i64,
    pub build: String,
}

/// What the checker's play of the replay showed (read from the lines the game's sim writes: "Reforged Survival: round N cleared
/// at tick T ... score S", "ended: ...", and the interface's "Reforged Survival result: ... seconds=..")
#[derive(Debug, Clone, PartialEq)]
pub struct Facts {
    /// the seed and the mode the replay's own game ran on
    pub seed: i64,
    pub mode: String,
    /// the wave table the replay's game ran on (None: a checker that does not say)
    pub table: Option<i64>,
    /// rounds cleared by the end of the replay
    pub rounds: i64,
    /// the score at the end of the replay
    pub score: i64,
    /// the game second of each round's clearing: (round, seconds, score)
    pub cleared: Vec<(i64, i64, i64)>,
    /// the commander died in the replay: the seconds of the death (the sim's own number)
    pub dead_seconds: Option<i64>,
    /// the replay's own length in seconds
    pub replay_seconds: i64,
    /// the game build the checker's program is ("ui-83"), and whether its two plays came out the same
    pub build: String,
    pub stable: bool,
}

/// Seconds of slack in the clear time of a round (the interface's second is the sim's tick, a few ticks after the mode's start)
const SLACK: i64 = 3;

/// The claim against what the replay shows. (status, why). A claim is refused when it is BETTER than the replay proves (more rounds, more
/// score, a better time than the replay's, another seed or wave table); one that is worse is let stand (nobody gains by it). A refusal
/// from a program of another game build than the run's, or from a play that was not the same twice, is not a verdict: the sim of
/// another build may not play the replay as it was played, so the run waits for a person (UNCHECKABLE).
pub fn judge(c: &Claim, f: &Facts) -> (i64, String) {
    let mut why: Vec<String> = Vec::new();
    if f.seed != c.seed {
        why.push(format!("the replay's game ran on seed {}, the run says {}", f.seed, c.seed));
    }
    if f.mode != "ranked" {
        why.push(format!("the replay's game was {}, not Ranked", f.mode));
    }
    if let Some(t) = f.table.filter(|t| *t != c.table) {
        why.push(format!("the replay's game ran on wave table {}, the run says {}", t, c.table));
    }
    if c.rounds > f.rounds {
        why.push(format!("the run says {} rounds, the replay holds {}", c.rounds, f.rounds));
    } else {
        // (what the replay proves for the rounds the run says: the score and the time at that round's clearing)
        let at = if c.rounds == 0 { Some((0, 0)) } else { f.cleared.iter().find(|x| x.0 == c.rounds).map(|x| (x.1, x.2)) };
        match at {
            None => why.push(format!("the replay has no record of round {} being cleared", c.rounds)),
            Some((sec, score)) => {
                if c.score > score {
                    why.push(format!("the run says a score of {}, the replay holds {} at round {}", c.score, score, c.rounds));
                }
                // (a run that ends in the replay by the commander's death has exactly that second; a run that left has any second
                // from the clearing of its last round to the replay's end)
                let least = match f.dead_seconds {
                    Some(d) if c.rounds == f.rounds => d - 2,
                    _ => sec - SLACK,
                };
                // (on table 2 a longer life is the better one: the time may not be MORE than the replay's, below; less is let stand)
                if c.table != TABLE_NEW && c.seconds < least {
                    why.push(format!("the run says {} seconds, the replay needs {}", c.seconds, least));
                }
            }
        }
    }
    if let Some(d) = f.dead_seconds.filter(|d| c.table == TABLE_NEW && c.seconds > d + 2) {
        why.push(format!("the run says {} seconds, the commander died at {}", c.seconds, d));
    }
    if c.seconds > f.replay_seconds + 5 {
        why.push(format!("the run says {} seconds, the replay is {} long", c.seconds, f.replay_seconds));
    }
    if f.table.is_none() && c.table != 1 {
        return (UNCHECKABLE, "the checker does not say which waves the replay was played on: it needs the newer tools/survival_check.py".into());
    }
    if why.is_empty() {
        return (VERIFIED, format!("the replay shows {} rounds, score {}", f.rounds, f.score));
    }
    let why = why.join("; ");
    if !f.stable {
        return (UNCHECKABLE, format!("the checker's two plays of the replay differed: {}", why));
    }
    if c.build.is_empty() || !c.build.eq_ignore_ascii_case(&f.build) {
        return (UNCHECKABLE, format!("the replay is of build {:?}, the checker plays {:?}: {}", c.build, f.build, why));
    }
    (REJECTED, why)
}

fn admin_only(app: &App, headers: &HeaderMap) -> Result<crate::db::User, ApiError> {
    crate::more::admin(app, headers)
}

async fn admin_pending(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    admin_only(&app, &headers)?;
    let limit = q.get("limit").and_then(|l| l.parse::<i64>().ok()).unwrap_or(20).clamp(1, 500);
    let all = q.get("all").map(|a| a == "1").unwrap_or(false);
    // (state=unchecked: the runs the checker could not decide, for a person to look at; the default: the ones not looked at yet)
    let want = if q.get("state").map(String::as_str) == Some("unchecked") { UNCHECKABLE } else { NOT_CHECKED };
    let db = app.db.lock().unwrap();
    let sql = format!(
        "SELECT r.id, u.name, r.week, r.seed, r.rounds, r.seconds, r.score, r.build, r.created, r.keep, r.replay_id, r.tbl
         FROM rsurv_runs r JOIN users u ON u.id = r.user_id
         WHERE r.status = {} AND u.banned = 0 AND r.replay_id IS NOT NULL {}
         ORDER BY r.keep DESC, r.rounds DESC, r.id ASC",
        want,
        if all { "" } else { "AND r.keep = 1" }
    );
    let mut runs: Vec<Value> = Vec::new();
    if let Ok(mut st) = db.conn.prepare(&sql) {
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?,
                r.get::<_, String>(7)?, r.get::<_, i64>(8)?, r.get::<_, i64>(9)?, r.get::<_, i64>(10)?, r.get::<_, i64>(11)?,
            ))
        });
        for (id, name, week, seed, rounds, seconds, score, build, created, keep, replay, table) in rows.map(|i| i.filter_map(Result::ok).collect::<Vec<_>>()).unwrap_or_default() {
            // (a replay already let go cannot be played: it is left out, and stays unchecked)
            let file = app.data.join("replays").join(format!("{}.SCFAReplay", replay));
            if !file.is_file() {
                continue;
            }
            let mut run = json!({ "run": id, "name": name, "week": week, "seed": seed, "rounds": rounds, "seconds": seconds, "score": score,
                              "build": build, "created": created, "keep": keep != 0, "replay": replay });
            if table != 1 {
                run["table"] = json!(table);
            }
            runs.push(run);
            if runs.len() as i64 >= limit {
                break;
            }
        }
    }
    let count = |status: i64| -> i64 { db.conn.query_row("SELECT COUNT(*) FROM rsurv_runs WHERE status = ?1", params![status], |r| r.get(0)).unwrap_or(0) };
    Ok(Json(json!({
        "runs": runs,
        "counts": { "pending": count(NOT_CHECKED), "verified": count(VERIFIED), "rejected": count(REJECTED), "unchecked": count(UNCHECKABLE) },
    })))
}

pub(crate) fn int_of(v: &Value, k: &str) -> Option<i64> {
    match v.get(k) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// The facts of a checker's play from its JSON ({seed, mode, rounds, score, cleared: [[round, seconds, score], ..], dead_seconds, replay_seconds, build, stable})
fn facts_of(v: &Value) -> Result<Facts, String> {
    let need = |k: &str| int_of(v, k).ok_or_else(|| format!("{} is a whole number", k));
    let mut cleared = Vec::new();
    for c in v.get("cleared").and_then(Value::as_array).ok_or("cleared is a list")? {
        let a = c.as_array().filter(|a| a.len() == 3).ok_or("cleared holds [round, seconds, score]")?;
        let n = |i: usize| a[i].as_i64().ok_or_else(|| "cleared holds whole numbers".to_string());
        cleared.push((n(0)?, n(1)?, n(2)?));
    }
    Ok(Facts {
        seed: need("seed")?,
        table: int_of(v, "table"),
        mode: v.get("mode").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase(),
        rounds: need("rounds")?,
        score: need("score")?,
        cleared,
        dead_seconds: int_of(v, "dead_seconds"),
        replay_seconds: need("replay_seconds")?,
        build: crate::api::clean(v.get("build").and_then(Value::as_str).unwrap_or(""), 40),
        stable: v.get("stable").and_then(Value::as_bool).unwrap_or(false),
    })
}

async fn admin_verify(State(app): State<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Res {
    let admin = admin_only(&app, &headers)?;
    let run = int_of(&body, "run").ok_or_else(|| bad("run is a whole number."))?;
    let outcome = body.get("outcome").and_then(Value::as_str).unwrap_or("");
    let engine = crate::api::clean(body.get("engine").and_then(Value::as_str).unwrap_or(""), 40);
    let db = app.db.lock().unwrap();
    let row: Option<(i64, i64, i64, i64, i64, String, String, i64)> = db
        .conn
        .query_row(
            "SELECT r.rounds, r.seconds, r.score, r.seed, r.week, r.build, u.name, r.tbl FROM rsurv_runs r JOIN users u ON u.id = r.user_id WHERE r.id = ?1",
            params![run],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
        )
        .optional()
        .ok()
        .flatten();
    let Some((rounds, seconds, score, seed, week, build, name, table)) = row else { return Err(ApiError(StatusCode::NOT_FOUND, "No such run.".into())) };
    let claim = Claim { rounds, seconds, score, seed, table, build };
    let (status, note, c_rounds, c_seconds, c_score) = match outcome {
        "played" => {
            let facts = facts_of(&body.get("facts").cloned().unwrap_or(Value::Null)).map_err(bad)?;
            let (s, n) = judge(&claim, &facts);
            (s, n, Some(facts.rounds), facts.dead_seconds.or(Some(facts.replay_seconds)), Some(facts.score))
        }
        "failed" => (UNCHECKABLE, format!("the checker could not play it: {}", crate::api::clean(body.get("note").and_then(Value::as_str).unwrap_or(""), 300)), None, None, None),
        "reset" => (NOT_CHECKED, String::new(), None, None, None),
        _ => return Err(bad("outcome is played, failed or reset.")),
    };
    db.conn
        .execute(
            "UPDATE rsurv_runs SET status = ?1, checked_at = ?2, check_rounds = ?3, check_seconds = ?4, check_score = ?5, check_note = ?6, check_engine = ?7 WHERE id = ?8",
            params![status, if status == NOT_CHECKED { 0 } else { now() }, c_rounds, c_seconds, c_score, note, engine, run],
        )
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    refresh_keep(&db.conn, TOP);
    println!("sc64-server: {} marked a Reforged Survival run (run {}, {}, week {}, {} rounds claimed): {} ({})", admin.name, run, name, week, rounds, status_name(status), note);
    Ok(Json(json!({ "run": run, "status": status_name(status), "verified": status == VERIFIED, "note": note })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weeks_start_on_monday() {
        // 2026-12-21 00:00 UTC is a Monday
        let monday = 1_797_811_200i64;
        assert_eq!((monday / 86_400 + 3).rem_euclid(7), 0, "the sample is a Monday");
        assert_eq!(week_start(week_of(monday)), monday);
        assert_eq!(week_of(monday - 1) + 1, week_of(monday));
        assert_eq!(week_of(monday + WEEK - 1), week_of(monday));
        assert_eq!(week_start(week_of(monday + 3 * 86_400 + 77)), monday);
        assert_eq!(week_start(week_of(0)) % 86_400, 0);
    }

    #[test]
    fn a_week_before_seed_counts_only_in_the_first_hours() {
        let d = std::env::temp_dir().join(format!("sc64-survival-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let db = crate::db::Db::open(&d).unwrap();
        let monday = 1_797_811_200i64;
        let (this, before) = (week_of(monday), week_of(monday) - 1);
        let (s_this, s_before) = (week_seed(&db.conn, this), week_seed(&db.conn, before));
        assert_ne!(s_this, s_before, "(7 digits at random: a clash is one in nine million)");
        assert_eq!(week_for_seed(&db.conn, monday + 60, s_this), Some(this));
        assert_eq!(week_for_seed(&db.conn, monday + 60, s_before), Some(before), "a game started before the change");
        assert_eq!(week_for_seed(&db.conn, monday + GRACE - 1, s_before), Some(before));
        assert_eq!(week_for_seed(&db.conn, monday + GRACE, s_before), None, "the grace is over");
        assert_eq!(week_for_seed(&db.conn, monday + 3 * 86_400, s_this), Some(this));
        assert_eq!(week_for_seed(&db.conn, monday + 3 * 86_400, 4_242_424), None);
        drop(db);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn claim(rounds: i64, seconds: i64, score: i64) -> Claim {
        Claim { rounds, seconds, score, seed: 4_242_424, table: 1, build: "ui-83".into() }
    }

    /// A replay that cleared round 1 at 309 s (score 1620) and died at 311 s
    fn facts_dead() -> Facts {
        Facts { seed: 4_242_424, mode: "ranked".into(), table: None, rounds: 1, score: 1620, cleared: vec![(1, 309, 1620)], dead_seconds: Some(311), replay_seconds: 314, build: "ui-83".into(), stable: true }
    }

    /// A replay of a player who left after clearing three rounds (no death in it)
    fn facts_left() -> Facts {
        Facts {
            seed: 4_242_424, mode: "ranked".into(), table: None, rounds: 3, score: 9000, cleared: vec![(1, 300, 1620), (2, 520, 4000), (3, 760, 9000)], dead_seconds: None, replay_seconds: 800,
            build: "ui-83".into(), stable: true,
        }
    }

    #[test]
    fn a_claim_the_replay_proves_is_verified() {
        assert_eq!(judge(&claim(1, 311, 1620), &facts_dead()).0, VERIFIED, "a death, to the second");
        assert_eq!(judge(&claim(1, 312, 1620), &facts_dead()).0, VERIFIED, "a second slower is no better");
        assert_eq!(judge(&claim(3, 790, 9000), &facts_left()).0, VERIFIED, "a player who left, some seconds after the third round");
        assert_eq!(judge(&claim(3, 757, 9000), &facts_left()).0, VERIFIED, "(slack of the mode's start)");
        assert_eq!(judge(&claim(2, 600, 4000), &facts_left()).0, VERIFIED, "less than the replay proves is let stand");
        assert_eq!(judge(&claim(0, 100, 0), &facts_left()).0, VERIFIED, "no round cleared");
    }

    #[test]
    fn a_claim_better_than_the_replay_is_rejected() {
        let (s, why) = judge(&claim(30, 3000, 9000), &facts_left());
        assert_eq!(s, REJECTED, "{}", why);
        assert!(why.contains("30 rounds") && why.contains("holds 3"), "{}", why);
        assert_eq!(judge(&claim(4, 800, 9000), &facts_left()).0, REJECTED, "one round more");
        assert_eq!(judge(&claim(3, 790, 9001), &facts_left()).0, REJECTED, "a score more");
        assert_eq!(judge(&claim(3, 500, 9000), &facts_left()).0, REJECTED, "less time than round 3 took");
        assert_eq!(judge(&claim(1, 250, 1620), &facts_dead()).0, REJECTED, "a death's second claimed earlier");
        assert_eq!(judge(&claim(1, 311, 2000), &facts_dead()).0, REJECTED, "more score at round 1");
        assert_eq!(judge(&claim(3, 900, 9000), &facts_left()).0, REJECTED, "more time than the replay is long");
        let mut other = facts_left();
        other.seed = 7_777_777;
        assert_eq!(judge(&claim(3, 790, 9000), &other).0, REJECTED, "another seed");
        let mut practice = facts_left();
        practice.mode = "hard".into();
        assert_eq!(judge(&claim(3, 790, 9000), &practice).0, REJECTED, "not Ranked");
    }

    #[test]
    fn on_table_2_a_longer_time_is_the_better_claim() {
        // a replay on table 2: three rounds, dead at 790 s
        let f = Facts { table: Some(2), dead_seconds: Some(790), ..facts_left() };
        let c = |rounds, seconds, table| Claim { table, ..claim(rounds, seconds, if rounds == 3 { 9000 } else { 4000 }) };
        assert_eq!(judge(&c(3, 790, 2), &f).0, VERIFIED, "to the second");
        assert_eq!(judge(&c(3, 792, 2), &f).0, VERIFIED, "(slack)");
        assert_eq!(judge(&c(3, 600, 2), &f).0, VERIFIED, "less time is worse here: let stand");
        let (s, why) = judge(&c(3, 797, 2), &f);
        assert!(s == REJECTED && why.contains("died at 790"), "{} {}", s, why);
        assert_eq!(judge(&c(2, 797, 2), &f).0, REJECTED, "with fewer rounds too");
        assert_eq!(judge(&c(4, 790, 2), &f).0, REJECTED, "a round more");
        // a player who left: to the replay's end, no longer
        let left = Facts { dead_seconds: None, ..f.clone() };
        assert_eq!(judge(&c(3, 805, 2), &left).0, VERIFIED);
        assert_eq!(judge(&c(3, 806, 2), &left).0, REJECTED);
        // the other table, either way round; an old checker proves nothing about table 2, and all it did about table 1
        let (s, why) = judge(&c(3, 790, 1), &f);
        assert!(s == REJECTED && why.contains("wave table 2"), "{} {}", s, why);
        assert_eq!(judge(&c(3, 790, 2), &Facts { table: Some(1), ..f.clone() }).0, REJECTED);
        assert_eq!(judge(&c(3, 790, 2), &Facts { table: None, ..f.clone() }).0, UNCHECKABLE);
        assert_eq!(judge(&c(3, 790, 1), &Facts { table: Some(1), ..f.clone() }).0, VERIFIED);
        assert_eq!((least_seconds(1, 3), least_seconds(2, 3), least_seconds(2, 1), least_seconds(2, 0)), (390, 440, 240, 0));
    }

    #[test]
    fn a_play_that_proves_nothing_waits_for_a_person() {
        // (a mismatch from another game build's program, or from two plays that differ, is not a verdict)
        let mut f = facts_left();
        f.build = "ui-84".into();
        let (s, why) = judge(&claim(30, 3000, 9000), &f);
        assert_eq!(s, UNCHECKABLE, "{}", why);
        let mut unstable = facts_left();
        unstable.stable = false;
        assert_eq!(judge(&claim(30, 3000, 9000), &unstable).0, UNCHECKABLE);
        let mut c = claim(30, 3000, 9000);
        c.build = String::new();
        assert_eq!(judge(&c, &facts_left()).0, UNCHECKABLE, "a run with no build named cannot be refused by another build's play");
        // (but a claim the replay proves is verified whatever the build)
        assert_eq!(judge(&claim(3, 790, 9000), &f).0, VERIFIED);
    }

    #[test]
    fn runs_from_before_the_check_keep_their_place() {
        // a 0.8.3 database: the table without the check's columns, with a run in it
        let d = std::env::temp_dir().join(format!("sc64-survival-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let conn = Connection::open(d.join("old.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE rsurv_runs (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, week INTEGER NOT NULL, rounds INTEGER NOT NULL, seconds INTEGER NOT NULL,
             score INTEGER NOT NULL, mode TEXT NOT NULL, seed INTEGER NOT NULL, build TEXT NOT NULL, replay_id INTEGER, created INTEGER NOT NULL, keep INTEGER NOT NULL DEFAULT 0);
             INSERT INTO rsurv_runs (user_id, week, rounds, seconds, score, mode, seed, build, replay_id, created, keep) VALUES (1, 2972, 12, 3000, 500, 'ranked', 5551234, 'ui-80', 7, 1000, 1);",
        )
        .unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap(); // (twice: nothing to do the second time)
        let (rounds, status, note): (i64, i64, String) = conn.query_row("SELECT rounds, status, check_note FROM rsurv_runs WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((rounds, status, note.as_str()), (12, NOT_CHECKED, ""), "the old run is there, not checked yet");
        drop(conn);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_week_never_changes_its_table() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let monday = 1_797_811_200i64;
        let this = week_of(monday);
        assert_eq!((week_table(&conn, this), table2_from(&conn)), (1, None), "unset: never");
        assert!(set_table2_from(&conn, Some(this), monday).is_err(), "the week under way ends as it began");
        set_table2_from(&conn, Some(this + 1), monday).unwrap();
        assert_eq!((week_table(&conn, this), week_table(&conn, this - 1), week_table(&conn, this + 1), week_table(&conn, this + 9)), (1, 1, 2, 2));
        // taken back: the weeks that have their seed keep their table, the later ones are of table 1 again
        set_table2_from(&conn, None, monday + WEEK).unwrap();
        assert_eq!((week_table(&conn, this + 1), week_table(&conn, this + 2)), (2, 1));
    }

    #[test]
    fn limits_count_a_window() {
        let mut l = Limits::default();
        assert!(l.allow("a", 2, Duration::from_secs(60)));
        assert!(l.allow("a", 2, Duration::from_secs(60)));
        assert!(!l.allow("a", 2, Duration::from_secs(60)));
        assert!(l.allow("b", 2, Duration::from_secs(60)), "another key");
        assert!(l.allow("a", 2, Duration::from_millis(0)), "an empty window");
    }
}
