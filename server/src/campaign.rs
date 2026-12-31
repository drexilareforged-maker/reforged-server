// The boards for campaign missions by time (r110-profile, 2026-12-30): per mission and difficulty, and a sum over the campaign for
// those who finished all of its missions; today, this month and overall. Made as the Reforged Survival boards are (survival.rs).
// Signed-in calls only.
//   POST /api/v1/campaign/results?mission=X1CA_002&difficulty=2&seconds=N&secondary=0|1|none&loaded=0|1&faction=uef&build=ui-N   the
//        replay file as the body. A mission won with its main objectives done, by one player, without cheats and without sim mods, in a
//        Reforged game. The server refuses what cannot be: another mission or difficulty than the replay's, a time longer than the
//        replay, a time under the mission's floor (FLOORS), a build it does not know (known_build), a replay sent before.
//        -> {id, replay, rank_today, rank_month, rank_all, best_all, total_all}
//   GET  /api/v1/campaign/board?mission=X1CA_002|sum&difficulty=1|2|3&scope=today|month|all&limit=N    each player's best time, shortest
//        first (equal: the earlier one first), the caller's own place ("mine") even when it is further down. "sum": the best times of all
//        six missions added up, for the players who finished all six in that span; "missions": how many of the six the caller has.
//        Days and months are UTC's.
//   GET  /api/v1/campaign/me                    the caller's best time of each mission and difficulty, and the last runs
//   GET  /api/v1/campaign/runs/{id}/replay      a run's replay: for the runs on a board's top, one's own, and administrators
//   GET  /api/v1/campaign/admin/pending?limit=N&all=0|1    administrators: the runs not checked yet
//   POST /api/v1/campaign/admin/verify          administrators: {run, outcome: played|failed|remove|reset, facts, note, engine}
//        played: a trusted PC played the replay (the server cannot: it does not have the game's files) and says what it showed (judge);
//        remove: the entry is taken off the boards; reset: back to not checked.
// A save: allowed. A save is the mission's orders from its first tick and the game plays them again when it is loaded, so the replay and the
// time cover the whole mission from the start; it cannot be told from the replay either, so refusing it would only hit the players who say so.
// It is kept with the run and the boards show it.
// What the server cannot see without playing the replay: whether the mission was won, and at which second. A run is "not checked" until
// the replay has been played, as on the Survival boards.
use crate::api::{auth, bad, client_ip, ip_key, ApiError, Res};
use crate::db::now;
use crate::survival::{int_of, num, option_text, sim_mods, status_name, too_many, NOT_CHECKED, REJECTED, UNCHECKABLE, VERIFIED};
use crate::App;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// The missions, and the least seconds each can take. A FLOOR IS NOT A MEASURED BEST TIME: it is set low on purpose (every mission has three or
/// four parts, each opened by its own cinematic and transmissions), so that it never refuses a real run; it only stops the plainly made-up.
pub const FLOORS: [(&str, i64); 6] = [("X1CA_001", 300), ("X1CA_002", 300), ("X1CA_003", 300), ("X1CA_004", 300), ("X1CA_005", 300), ("X1CA_006", 300)];
/// The first game build that writes a mission's result
pub const FIRST_BUILD: i64 = 110;
/// The original's own balance for its campaign, a mod every mission's replay names
const CAMPAIGN_BRANCH: &str = "6AAFE20A-E851-11DB-B8BE-ECC755D89593";
pub const TOP: i64 = 100;
const MAX_SECONDS: i64 = 7 * 86_400;
const RESULTS_PER_HOUR: usize = 20;
const RESULTS_PER_HOUR_ADDRESS: usize = 60;
const READS_PER_MINUTE: usize = 60;

pub fn routes(r: Router<Arc<App>>) -> Router<Arc<App>> {
    r.route("/api/v1/campaign/results", post(submit))
        .route("/api/v1/campaign/board", get(board))
        .route("/api/v1/campaign/me", get(me))
        .route("/api/v1/campaign/runs/{id}/replay", get(run_replay))
        .route("/api/v1/campaign/admin/pending", get(admin_pending))
        .route("/api/v1/campaign/admin/verify", post(admin_verify))
}

pub fn migrate(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS camp_runs (
            id INTEGER PRIMARY KEY,
            user_id INTEGER NOT NULL,
            mission TEXT NOT NULL,
            difficulty INTEGER NOT NULL,
            seconds INTEGER NOT NULL,
            secondary INTEGER,
            loaded INTEGER NOT NULL DEFAULT 0,
            faction TEXT NOT NULL DEFAULT '',
            build TEXT NOT NULL,
            replay_id INTEGER,
            created INTEGER NOT NULL,
            keep INTEGER NOT NULL DEFAULT 0,
            status INTEGER NOT NULL DEFAULT 0,
            checked_at INTEGER NOT NULL DEFAULT 0,
            check_note TEXT NOT NULL DEFAULT '',
            check_engine TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS camp_runs_board ON camp_runs (mission, difficulty, seconds);
        CREATE INDEX IF NOT EXISTS camp_runs_user ON camp_runs (user_id, mission, difficulty);",
    )
    .map_err(|e| format!("cannot set up the campaign boards: {}", e))
}

fn read_limit(app: &App, user: i64) -> Result<(), ApiError> {
    if app.rsurv_limits.lock().unwrap().allow(&format!("camp:{}", user), READS_PER_MINUTE, Duration::from_secs(60)) {
        Ok(())
    } else {
        Err(too_many("reads"))
    }
}

pub fn mission_of(text: &str) -> Option<&'static str> {
    FLOORS.iter().map(|f| f.0).find(|m| m.eq_ignore_ascii_case(text.trim()))
}

/// Is `build` one the server knows: "ui-N", from the first that writes results to the newest the update manifest offers (no manifest: any later one)
pub fn known_build(build: &str, newest: Option<&str>) -> bool {
    let n = |b: &str| b.trim().strip_prefix("ui-").and_then(|v| v.split('.').next().and_then(|x| x.parse::<i64>().ok()));
    let plain = build.len() <= 16 && build.strip_prefix("ui-").is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'));
    plain && n(build).is_some_and(|b| b >= FIRST_BUILD && newest.and_then(n).is_none_or(|top| b <= top))
}

/// Is this replay the mission it is sent for. Ok: its beats. Err: why not, for the player.
pub fn check_replay(body: &[u8], mission: &str, difficulty: i64, seconds: i64) -> Result<i64, String> {
    let h = sc64_replay::header(body).map_err(|_| "That isn't a Forged Alliance replay.".to_string())?;
    if !sc64_replay::map_folder(&h.map).eq_ignore_ascii_case(mission) {
        return Err("That replay isn't of this mission.".into());
    }
    let opts = h.scenario.get("Options").cloned().unwrap_or(Value::Null);
    if option_text(opts.get("Difficulty")) != difficulty.to_string() {
        return Err("That replay's mission was played on another difficulty.".into());
    }
    if option_text(opts.get("ReforgedMode")) == "vanilla" {
        return Err("Only missions played in Reforged are counted.".into());
    }
    // (a mission begun with partners stays one, also when a single player goes on from its save)
    if h.sources.len() > 1 || !matches!(option_text(opts.get("ReforgedCoop")).as_str(), "" | "off") {
        return Err("Only missions played alone are counted.".into());
    }
    if h.cheats || option_text(opts.get("CheatsEnabled")) == "true" {
        return Err("That replay's game had cheats on.".into());
    }
    if sim_mods(&h.mods, CAMPAIGN_BRANCH) {
        return Err("That replay's game had mods on.".into());
    }
    let beats = sc64_replay::stream(body, h.stream_offset).beats as i64;
    if seconds > beats / 10 + 5 {
        return Err("That replay is shorter than the time you claim.".into());
    }
    Ok(beats)
}

fn newest_build(app: &App) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(app.data.join("files").join("manifest.json")).ok()?).ok()?;
    v["game"]["version"].as_str().map(str::to_string)
}

async fn submit(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Res {
    let user = auth(&app, &headers)?;
    {
        let mut l = app.rsurv_limits.lock().unwrap();
        if !l.allow(&format!("campres:{}", user.id), RESULTS_PER_HOUR, Duration::from_secs(3600))
            || !l.allow(&format!("campresip:{}", ip_key(client_ip(peer, &headers))), RESULTS_PER_HOUR_ADDRESS, Duration::from_secs(3600))
        {
            return Err(too_many("results"));
        }
    }
    let text = |k: &str| q.get(k).map(|s| s.trim().to_string()).unwrap_or_default();
    let mission = mission_of(&text("mission")).ok_or_else(|| bad("That isn't a mission of the campaign."))?;
    let (difficulty, seconds) = (num(&q, "difficulty", 3)?, num(&q, "seconds", MAX_SECONDS)?);
    if difficulty < 1 {
        return Err(bad("difficulty is out of range."));
    }
    let secondary: Option<i64> = match text("secondary").as_str() {
        "1" => Some(1),
        "0" => Some(0),
        _ => None,
    };
    let loaded = text("loaded") == "1";
    let faction = Some(text("faction").to_ascii_lowercase()).filter(|f| ["uef", "aeon", "cybran", "seraphim"].contains(&f.as_str())).unwrap_or_default();
    let build = crate::api::clean(&text("build"), 40);
    if !known_build(&build, newest_build(&app).as_deref()) {
        return Err(bad("The server doesn't know that game build."));
    }
    if seconds < FLOORS.iter().find(|f| f.0 == mission).map(|f| f.1).unwrap_or(0) {
        return Err(bad("That's less time than that mission takes."));
    }
    if body.len() > crate::api::MAX_REPLAY {
        return Err(bad("That replay is too large."));
    }
    let beats = check_replay(&body, mission, difficulty, seconds).map_err(bad)?;
    if app.db.lock().unwrap().replays_today(user.id) >= crate::api::REPLAYS_PER_DAY {
        return Err(too_many("replays a day"));
    }
    let sha = crate::db::hex(&Sha256::digest(&body));
    let title = format!("Campaign mission {}, {}", mission, ["easy", "normal", "hard"][difficulty as usize - 1]);
    let fault = |e: String| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e);
    let db = app.db.lock().unwrap();
    let (replay_id, new) = db.add_replay(user.id, &title, mission, &user.name, body.len() as i64, &sha, None).map_err(bad)?;
    if !new {
        // (one replay is one run, and only its own player's)
        let used: i64 = db.conn.query_row("SELECT COUNT(*) FROM camp_runs WHERE replay_id = ?1", params![replay_id], |r| r.get(0)).unwrap_or(0);
        let mine = db.replay(replay_id).map(|r| r.uploader == user.name).unwrap_or(false);
        if used > 0 || !mine {
            return Err(ApiError(StatusCode::CONFLICT, "That replay has been sent already.".into()));
        }
    }
    db.share_replay(replay_id, &[user.id]);
    if new {
        db.set_replay_beats(replay_id, beats);
        let dir = app.data.join("replays");
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(format!("{}.SCFAReplay", replay_id)), &body)) {
            db.drop_replay(replay_id);
            return Err(fault(format!("The replay could not be kept: {}", e)));
        }
    }
    let t = now();
    db.conn
        .execute(
            "INSERT INTO camp_runs (user_id, mission, difficulty, seconds, secondary, loaded, faction, build, replay_id, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![user.id, mission, difficulty, seconds, secondary, loaded, faction, build, replay_id, t],
        )
        .map_err(|e| fault(e.to_string()))?;
    let run = db.conn.last_insert_rowid();
    refresh_keep(&db.conn, TOP);
    let mine = |scope: &str| board_of(&db.conn, mission, difficulty, since(&db.conn, scope, t), 1, Some(user.id)).1;
    let all = mine("all");
    let sum = sum_of(&db.conn, difficulty, 0, 1, Some(user.id)).1;
    println!("sc64-server: {} sent a campaign run: {} difficulty {}, {} s", user.name, mission, difficulty, seconds);
    Ok(Json(json!({
        "id": run, "replay": replay_id, "rank_today": mine("today").map(|e| e.rank), "rank_month": mine("month").map(|e| e.rank), "rank_all": all.as_ref().map(|e| e.rank),
        "best_all": all.as_ref().map(|e| e.run == run).unwrap_or(false), "total_all": sum.map(|e| e.rank),
    })))
}

// --- the boards ---

pub struct Entry {
    pub rank: i64,
    /// 0 on the sum's board
    pub run: i64,
    pub user: i64,
    pub name: String,
    pub seconds: i64,
    pub secondary: Option<i64>,
    pub loaded: bool,
    pub faction: String,
    pub build: String,
    pub created: i64,
    pub kept: bool,
    pub status: i64,
}

impl Entry {
    fn json(&self) -> Value {
        let mut v = json!({ "rank": self.rank, "name": self.name, "seconds": self.seconds, "loaded": self.loaded, "created": self.created, "verified": self.status == VERIFIED });
        if self.run > 0 {
            v["run"] = json!(self.run);
            v["secondary"] = json!(self.secondary.map(|s| s != 0));
            v["faction"] = json!(self.faction);
            v["build"] = json!(self.build);
            v["replay"] = json!(self.kept);
            v["check"] = json!(status_name(self.status));
        }
        v
    }
}

/// The first second of the day or month (UTC) that `t` is in; 0 for all time
pub fn since(conn: &Connection, scope: &str, t: i64) -> i64 {
    match scope {
        "today" => t - t.rem_euclid(86_400),
        "month" => conn.query_row("SELECT CAST(strftime('%s', ?1, 'unixepoch', 'start of month') AS INTEGER)", params![t], |r| r.get(0)).unwrap_or(t),
        _ => 0,
    }
}

type Board = (Vec<Entry>, Option<Entry>, i64);

fn rows_of(conn: &Connection, sql: &str, p: &[&dyn rusqlite::ToSql], limit: i64, me: Option<i64>) -> Board {
    let row = |r: &rusqlite::Row| -> rusqlite::Result<Entry> {
        Ok(Entry {
            rank: r.get(0)?, run: r.get(1)?, user: r.get(2)?, name: r.get(3)?, seconds: r.get(4)?, secondary: r.get(5)?, loaded: r.get::<_, i64>(6)? != 0,
            faction: r.get(7)?, build: r.get(8)?, created: r.get(9)?, kept: r.get::<_, i64>(10)? != 0, status: r.get(11)?,
        })
    };
    let top = conn
        .prepare(&format!("{} ORDER BY rank LIMIT {}", sql, limit))
        .and_then(|mut st| st.query_map(p, row).map(|rows| rows.filter_map(Result::ok).collect()))
        .unwrap_or_default();
    let mine = me.and_then(|u| conn.query_row(&format!("{} WHERE user_id = {}", sql, u), p, row).optional().ok().flatten());
    let total = conn.query_row(&format!("SELECT COUNT(*) FROM ({})", sql), p, |r| r.get(0)).unwrap_or(0);
    (top, mine, total)
}

/// A mission's board: each player's best run since `from`. (the first `limit`, the caller's own, how many players)
pub fn board_of(conn: &Connection, mission: &str, difficulty: i64, from: i64, limit: i64, me: Option<i64>) -> Board {
    let sql = format!(
        "WITH best AS (
            SELECT r.*, u.name, ROW_NUMBER() OVER (PARTITION BY r.user_id ORDER BY r.seconds, r.id) AS n FROM camp_runs r JOIN users u ON u.id = r.user_id
            WHERE r.mission = ?1 AND r.difficulty = ?2 AND r.created >= ?3 AND r.status <> {REJECTED} AND u.banned = 0),
         ranked AS (SELECT *, ROW_NUMBER() OVER (ORDER BY seconds, id) AS rank FROM best WHERE n = 1)
         SELECT rank, id, user_id, name, seconds, secondary, loaded, faction, build, created, keep, status FROM ranked"
    );
    rows_of(conn, &sql, &[&mission, &difficulty, &from], limit, me)
}

/// The sum's board: the best times of all missions added up, for the players who finished every one since `from`. A sum counts as checked
/// when all its runs are, and says "loaded" when one of them was; its date is the last of them.
pub fn sum_of(conn: &Connection, difficulty: i64, from: i64, limit: i64, me: Option<i64>) -> Board {
    let sql = format!(
        "WITH best AS (
            SELECT r.*, u.name, ROW_NUMBER() OVER (PARTITION BY r.user_id, r.mission ORDER BY r.seconds, r.id) AS n FROM camp_runs r JOIN users u ON u.id = r.user_id
            WHERE r.difficulty = ?1 AND r.created >= ?2 AND r.status <> {REJECTED} AND u.banned = 0),
         sums AS (SELECT user_id, name, SUM(seconds) AS seconds, MAX(loaded) AS loaded, MAX(created) AS created, MAX(id) AS last,
                         CASE WHEN SUM(status = {VERIFIED}) = COUNT(*) THEN {VERIFIED} ELSE {NOT_CHECKED} END AS status
                  FROM best WHERE n = 1 GROUP BY user_id HAVING COUNT(*) = {missions}),
         ranked AS (SELECT *, ROW_NUMBER() OVER (ORDER BY seconds, last) AS rank FROM sums)
         SELECT rank, 0, user_id, name, seconds, NULL, loaded, '', '', created, 0, status FROM ranked",
        missions = FLOORS.len()
    );
    rows_of(conn, &sql, &[&difficulty, &from], limit, me)
}

/// Marks the runs whose replays are kept: the first `top` of every board shown now (safety.rs prune_replays lets the others age out)
pub fn refresh_keep(conn: &Connection, top: i64) {
    let t = now();
    let _ = conn.execute("UPDATE camp_runs SET keep = 0 WHERE keep <> 0", []);
    for scope in ["today", "month", "all"] {
        let _ = conn.execute(
            &format!(
                "UPDATE camp_runs SET keep = 1 WHERE id IN (
                    SELECT id FROM (
                        SELECT id, ROW_NUMBER() OVER (PARTITION BY mission, difficulty ORDER BY seconds, id) AS rank FROM (
                            SELECT r.*, ROW_NUMBER() OVER (PARTITION BY r.user_id, r.mission, r.difficulty ORDER BY r.seconds, r.id) AS n
                            FROM camp_runs r JOIN users u ON u.id = r.user_id WHERE u.banned = 0 AND r.status <> {REJECTED} AND r.created >= ?1) WHERE n = 1) WHERE rank <= ?2)"
            ),
            params![since(conn, scope, t), top],
        );
    }
}

async fn board(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    read_limit(&app, user.id)?;
    let scope = q.get("scope").map(String::as_str).unwrap_or("all");
    if !["today", "month", "all"].contains(&scope) {
        return Err(bad("scope is today, month or all."));
    }
    let difficulty = q.get("difficulty").and_then(|d| d.parse::<i64>().ok()).filter(|d| (1..=3).contains(d)).ok_or_else(|| bad("difficulty is 1, 2 or 3."))?;
    let limit = q.get("limit").and_then(|l| l.parse::<i64>().ok()).unwrap_or(TOP).clamp(1, TOP);
    let what = q.get("mission").map(String::as_str).unwrap_or("sum");
    let db = app.db.lock().unwrap();
    let from = since(&db.conn, scope, now());
    let (name, (top, mine, total)) = if what == "sum" {
        ("sum", sum_of(&db.conn, difficulty, from, limit, Some(user.id)))
    } else {
        let m = mission_of(what).ok_or_else(|| bad("That isn't a mission of the campaign."))?;
        (m, board_of(&db.conn, m, difficulty, from, limit, Some(user.id)))
    };
    let missions: i64 = db
        .conn
        .query_row("SELECT COUNT(DISTINCT mission) FROM camp_runs WHERE user_id = ?1 AND difficulty = ?2 AND created >= ?3 AND status <> ?4", params![user.id, difficulty, from, REJECTED], |r| r.get(0))
        .unwrap_or(0);
    Ok(Json(json!({ "mission": name, "difficulty": difficulty, "scope": scope, "total": total, "entries": top.iter().map(Entry::json).collect::<Vec<_>>(),
                    "mine": mine.as_ref().map(Entry::json), "missions": missions, "of": FLOORS.len() })))
}

async fn me(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    read_limit(&app, user.id)?;
    let db = app.db.lock().unwrap();
    let list = |sql: &str| -> Vec<Value> {
        db.conn
            .prepare(sql)
            .and_then(|mut st| {
                st.query_map(params![user.id], |r| {
                    let status: i64 = r.get(6)?;
                    Ok(json!({ "run": r.get::<_, i64>(0)?, "mission": r.get::<_, String>(1)?, "difficulty": r.get::<_, i64>(2)?, "seconds": r.get::<_, i64>(3)?,
                               "loaded": r.get::<_, i64>(4)? != 0, "created": r.get::<_, i64>(5)?, "verified": status == VERIFIED, "check": status_name(status), "check_note": r.get::<_, String>(7)? }))
                })
                .map(|rows| rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default()
    };
    let cols = "id, mission, difficulty, seconds, loaded, created, status, check_note";
    let best = list(&format!(
        "SELECT {cols} FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY mission, difficulty ORDER BY seconds, id) AS n FROM camp_runs WHERE user_id = ?1 AND status <> {REJECTED}) WHERE n = 1 ORDER BY mission, difficulty"
    ));
    let recent = list(&format!("SELECT {cols} FROM camp_runs WHERE user_id = ?1 ORDER BY id DESC LIMIT 20"));
    Ok(Json(json!({ "name": user.name, "best": best, "recent": recent })))
}

async fn run_replay(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Result<Response, ApiError> {
    let user = auth(&app, &headers)?;
    read_limit(&app, user.id)?;
    let replay = {
        let db = app.db.lock().unwrap();
        let row: Option<(i64, i64, Option<i64>)> =
            db.conn.query_row("SELECT user_id, keep, replay_id FROM camp_runs WHERE id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().ok().flatten();
        match row {
            Some((owner, keep, Some(replay))) if keep != 0 || owner == user.id || db.is_admin(user.id) => replay,
            _ => return Err(ApiError(StatusCode::NOT_FOUND, "No such replay.".into())),
        }
    };
    let bytes = std::fs::read(app.data.join("replays").join(format!("{}.SCFAReplay", replay))).map_err(|_| ApiError(StatusCode::NOT_FOUND, "That replay's file has been let go.".into()))?;
    Ok((
        [(header::CONTENT_TYPE, "application/octet-stream".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"campaign-run-{}.SCFAReplay\"", id))],
        Body::from(bytes),
    )
        .into_response())
}

// --- the check, and an administrator's removal ---

/// What a trusted PC's play of the replay showed (the game's own result line, campaign_result.lua, with replay=1)
#[derive(Debug, Clone, PartialEq)]
pub struct Facts {
    pub mission: String,
    pub difficulty: i64,
    pub won: bool,
    pub seconds: i64,
    /// the game build that played it, and whether it came out the same twice
    pub build: String,
    pub stable: bool,
}

/// The claim against what the replay showed: (status, why). A time no better than the replay's is let stand; as in survival.rs, a refusal by another
/// build's program, or by plays that differ, is no verdict and waits for a person.
pub fn judge(mission: &str, difficulty: i64, seconds: i64, build: &str, f: &Facts) -> (i64, String) {
    let mut why: Vec<String> = Vec::new();
    if !f.mission.eq_ignore_ascii_case(mission) || f.difficulty != difficulty {
        why.push(format!("the replay is {} on difficulty {}", f.mission, f.difficulty));
    }
    if !f.won {
        why.push("the mission is not won in the replay".into());
    } else if seconds < f.seconds - 2 {
        why.push(format!("the run says {} seconds, the replay's mission ends at {}", seconds, f.seconds));
    }
    if why.is_empty() {
        return (VERIFIED, format!("the replay shows the mission won at {} seconds", f.seconds));
    }
    let why = why.join("; ");
    if !f.stable {
        (UNCHECKABLE, format!("the checker's two plays of the replay differed: {}", why))
    } else if !build.eq_ignore_ascii_case(&f.build) {
        (UNCHECKABLE, format!("the replay is of build {:?}, the checker plays {:?}: {}", build, f.build, why))
    } else {
        (REJECTED, why)
    }
}

impl crate::db::Db {
    /// A campaign run's state set by hand or by the checker. False: no such run
    pub fn set_camp_run(&self, run: i64, status: i64, note: &str, engine: &str) -> bool {
        let n = self
            .conn
            .execute("UPDATE camp_runs SET status = ?1, checked_at = ?2, check_note = ?3, check_engine = ?4 WHERE id = ?5", params![status, if status == NOT_CHECKED { 0 } else { now() }, note, engine, run])
            .unwrap_or(0);
        refresh_keep(&self.conn, TOP);
        n > 0
    }

    /// The newest runs, for an administrator's list: (id, name, mission, difficulty, seconds, loaded, build, state, note, created)
    #[allow(clippy::type_complexity)]
    pub fn camp_runs(&self, limit: i64) -> Vec<(i64, String, String, i64, i64, bool, String, &'static str, String, i64)> {
        self.conn
            .prepare("SELECT r.id, u.name, r.mission, r.difficulty, r.seconds, r.loaded, r.build, r.status, r.check_note, r.created FROM camp_runs r JOIN users u ON u.id = r.user_id ORDER BY r.id DESC LIMIT ?1")
            .and_then(|mut st| {
                st.query_map(params![limit], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get::<_, i64>(5)? != 0, r.get(6)?, status_name(r.get(7)?), r.get(8)?, r.get(9)?))
                })
                .map(|rows| rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default()
    }
}

async fn admin_pending(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    crate::more::admin(&app, &headers)?;
    let limit = q.get("limit").and_then(|l| l.parse::<usize>().ok()).unwrap_or(20).clamp(1, 500);
    let all = q.get("all").map(|a| a == "1").unwrap_or(false);
    let db = app.db.lock().unwrap();
    let sql = format!(
        "SELECT r.id, u.name, r.mission, r.difficulty, r.seconds, r.build, r.created, r.keep, r.replay_id FROM camp_runs r JOIN users u ON u.id = r.user_id
         WHERE r.status = {NOT_CHECKED} AND u.banned = 0 AND r.replay_id IS NOT NULL {} ORDER BY r.keep DESC, r.id",
        if all { "" } else { "AND r.keep = 1" }
    );
    let runs: Vec<Value> = db
        .conn
        .prepare(&sql)
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(json!({ "run": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?, "mission": r.get::<_, String>(2)?, "difficulty": r.get::<_, i64>(3)?, "seconds": r.get::<_, i64>(4)?,
                           "build": r.get::<_, String>(5)?, "created": r.get::<_, i64>(6)?, "keep": r.get::<_, i64>(7)? != 0, "replay": r.get::<_, i64>(8)? }))
            })
            .map(|rows| rows.filter_map(Result::ok).filter(|v| app.data.join("replays").join(format!("{}.SCFAReplay", v["replay"])).is_file()).take(limit).collect())
        })
        .unwrap_or_default();
    let count = |s: i64| -> i64 { db.conn.query_row("SELECT COUNT(*) FROM camp_runs WHERE status = ?1", params![s], |r| r.get(0)).unwrap_or(0) };
    Ok(Json(json!({ "runs": runs, "counts": { "pending": count(NOT_CHECKED), "verified": count(VERIFIED), "rejected": count(REJECTED), "unchecked": count(UNCHECKABLE) } })))
}

async fn admin_verify(State(app): State<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Res {
    let admin = crate::more::admin(&app, &headers)?;
    let run = int_of(&body, "run").ok_or_else(|| bad("run is a whole number."))?;
    let said = |k: &str, n: usize| crate::api::clean(body.get(k).and_then(Value::as_str).unwrap_or(""), n);
    let db = app.db.lock().unwrap();
    let row: Option<(String, i64, i64, String)> = db
        .conn
        .query_row("SELECT mission, difficulty, seconds, build FROM camp_runs WHERE id = ?1", params![run], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()
        .ok()
        .flatten();
    let Some((mission, difficulty, seconds, build)) = row else { return Err(ApiError(StatusCode::NOT_FOUND, "No such run.".into())) };
    let (status, note) = match said("outcome", 20).as_str() {
        "played" => {
            let f = body.get("facts").cloned().unwrap_or(Value::Null);
            let whole = |k: &str| int_of(&f, k).ok_or_else(|| bad(format!("{} is a whole number.", k)));
            let word = |k: &str| crate::api::clean(f.get(k).and_then(Value::as_str).unwrap_or(""), 40);
            let flag = |k: &str| f.get(k).and_then(Value::as_bool).unwrap_or(false);
            let facts = Facts { mission: word("mission"), difficulty: whole("difficulty")?, won: flag("won"), seconds: whole("seconds")?, build: word("build"), stable: flag("stable") };
            judge(&mission, difficulty, seconds, &build, &facts)
        }
        "failed" => (UNCHECKABLE, format!("the checker could not play it: {}", said("note", 300))),
        "remove" => (REJECTED, Some(said("note", 300)).filter(|n| !n.is_empty()).unwrap_or_else(|| "removed by an administrator".into())),
        "reset" => (NOT_CHECKED, String::new()),
        _ => return Err(bad("outcome is played, failed, remove or reset.")),
    };
    db.set_camp_run(run, status, &note, &said("engine", 40));
    println!("sc64-server: {} marked a campaign run (run {}, {}, {} s): {} ({})", admin.name, run, mission, seconds, status_name(status), note);
    Ok(Json(json!({ "run": run, "status": status_name(status), "verified": status == VERIFIED, "note": note })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_the_server_does_not_know_is_refused() {
        for (b, newest, want) in [
            ("ui-110", Some("ui-111"), true), ("ui-111", Some("ui-111"), true), ("ui-112", Some("ui-111"), false), ("ui-109", Some("ui-111"), false), ("ui-110.1", Some("ui-110"), true),
            ("ui-200", None, true), ("", None, false), ("ui-", None, false), ("dev", Some("ui-111"), false), ("ui-110x", None, false), ("110", None, false),
        ] {
            assert_eq!(known_build(b, newest), want, "{:?} with {:?}", b, newest);
        }
    }

    #[test]
    fn the_replay_decides() {
        let f = Facts { mission: "X1CA_002".into(), difficulty: 2, won: true, seconds: 1500, build: "ui-111".into(), stable: true };
        let j = |s: i64, b: &str, f: &Facts| judge("X1CA_002", 2, s, b, f).0;
        assert_eq!(j(1500, "ui-111", &f), VERIFIED);
        assert_eq!(j(1499, "ui-111", &f), VERIFIED, "a beat's slack");
        assert_eq!(j(1600, "ui-111", &f), VERIFIED, "worse than the replay harms nobody");
        assert_eq!(j(900, "ui-111", &f), REJECTED, "a better time than the replay's");
        assert_eq!(j(900, "ui-110", &f), UNCHECKABLE, "played by another build");
        assert_eq!(j(1500, "ui-111", &Facts { won: false, ..f.clone() }), REJECTED, "not won");
        assert_eq!(j(1500, "ui-111", &Facts { difficulty: 1, ..f.clone() }), REJECTED, "another difficulty");
        assert_eq!(j(900, "ui-111", &Facts { stable: false, ..f.clone() }), UNCHECKABLE);
    }

    #[test]
    fn days_and_months_are_utc() {
        let conn = Connection::open_in_memory().unwrap();
        let t = 1_798_641_000; // 2026-12-30 14:30 UTC
        assert_eq!(since(&conn, "today", t), 1_798_588_800);
        assert_eq!(since(&conn, "month", t), 1_796_083_200); // 2026-12-01
        assert_eq!(since(&conn, "all", t), 0);
    }
}
