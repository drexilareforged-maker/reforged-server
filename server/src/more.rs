// Server 0.4.0 (requested: ratings, player profiles and match history, replay search and live replays, a
// map vault of community maps whose authors allow it, a warning before maintenance, chat mute,
// report and ban, and a status page). The launchers' API, as api.rs (a token in "Authorization: Bearer"):
//   GET  /api/v1/status                    (no sign-in) the server's state: players online, lobbies, games, versions
//   GET  /status                           (no sign-in) the same as a page for a browser
//   GET  /api/v1/players?q=&limit=         the best rated players, or names starting with q
//   GET  /api/v1/players/{name}            a player's page: rating, record, factions, their last games
//   GET  /api/v1/games?player=&limit=      the newest online games, or a player's (the match history)
//   POST /api/v1/games/{game}/result {results: [{army, result, seq, name}], beats}
//                                          (a player of it) what their game was told of each army; games.rs settles
//   GET  /api/v1/live                      the games under way that can be watched (live::DELAY behind)
//   POST /api/v1/live/{game}?offset=N[&end=1]   (a player of it) the next bytes of their game's replay file
//   GET  /api/v1/live/{game}?from=N        bytes of its replay from N, as far as the delay allows (X-Live-Total,
//                                          X-Live-Ended)
//   GET  /api/v1/maps?q=                   the map vault: approved maps, and your own waiting ones
//   POST /api/v1/maps?folder=&name=&author=&players=&size=&version=&description=&permission=author|allowed&note=&licence=&terms=1&rights=1
//                                          a map's folder as a zip (vault.rs checks it); it waits for an admin. (0.7.7)
//                                          terms=1 and rights=1 are required, and mods go the same way: src/community.rs
//   GET  /api/v1/maps/{id}/file   GET|POST /api/v1/maps/{id}/preview (a PNG, the uploader's)
//   POST /api/v1/reports {name, reason}    a player reported, with the lobby's last chat lines (0.7.3: routed in
//                                          problems.rs, which also takes the launcher's problem reports on that path)
//   Admins (users.admin; `sc64-server admin NAME on`):
//   GET  /api/v1/admin/reports[?all=1]     POST /api/v1/admin/reports/{id}/done
//   POST /api/v1/admin/mute {name, hours}  POST /api/v1/admin/ban {name, days, reason}   POST /api/v1/admin/unban {name}
//   POST /api/v1/admin/notice {text, minutes} or {clear: true}   the notice before maintenance, to everyone
//   POST /api/v1/admin/maps/{id} {status: approved|rejected|pending, review}
//   GET  /api/v1/admin/launch-stats[?days=N]   (0.8.2) how online starts ended: counts by class, the archives named, the
//        game builds and launcher versions in them (launchlog.rs; N days back, 30 unless said, 0 for all)
use crate::api::{auth, bad, clean, ApiError, Res};
use crate::db::now;
use crate::records::Army;
use crate::App;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const LIVE_CHUNK: usize = 8 * 1024 * 1024;
pub const REPORTS_PER_DAY: i64 = 10;

pub fn routes(r: Router<Arc<App>>) -> Router<Arc<App>> {
    r.route("/api/v1/status", get(status))
        .route("/status", get(status_page))
        .route("/api/v1/players", get(players))
        .route("/api/v1/players/{name}", get(player))
        .route("/api/v1/games", get(games))
        .route("/api/v1/games/{game}/result", post(game_result))
        .route("/api/v1/live", get(live_list))
        .route("/api/v1/live/{game}", get(live_get).post(live_post))
        .route("/api/v1/maps", get(maps).post(map_upload).layer(DefaultBodyLimit::disable()))
        .route("/api/v1/maps/{id}/file", get(map_file))
        .route("/api/v1/maps/{id}/preview", get(map_preview).post(map_preview_upload))
        // (0.7.3: POST /api/v1/reports is routed in problems.rs, which also takes the launcher's problem reports there,
        //  and hands a player's report, {name, reason}, to report_player below)
        .route("/api/v1/admin/reports", get(admin_reports))
        .route("/api/v1/admin/reports/{id}/done", post(admin_report_done))
        .route("/api/v1/admin/launch-stats", get(admin_launch_stats))
        .route("/api/v1/admin/mute", post(admin_mute))
        .route("/api/v1/admin/ban", post(admin_ban))
        .route("/api/v1/admin/unban", post(admin_unban))
        .route("/api/v1/admin/notice", post(admin_notice))
        .route("/api/v1/admin/maps/{id}", post(admin_map))
}

/// (0.9.8) The account an admin named, by the name it has now or one it had before
pub(crate) fn named(app: &App, name: &str) -> Result<crate::db::User, ApiError> {
    let name = name.trim();
    let u = app.db.lock().unwrap().user_id(name).ok_or_else(|| not_found("No player has that name."))?;
    if !u.name.eq_ignore_ascii_case(name) {
        println!("sc64-server: {} is called {} now", name, u.name);
    }
    Ok(u)
}

fn forbidden(msg: &str) -> ApiError {
    ApiError(StatusCode::FORBIDDEN, msg.into())
}

fn not_found(msg: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, msg.into())
}

fn bytes_response(content_type: &str, bytes: Vec<u8>, extra: &[(&str, String)]) -> Response {
    let mut r = (StatusCode::OK, Body::from(bytes)).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, content_type.parse().unwrap());
    for (k, v) in extra {
        if let (Ok(k), Ok(v)) = (header::HeaderName::from_bytes(k.as_bytes()), v.parse()) {
            r.headers_mut().insert(k, v);
        }
    }
    r
}

// --- the notice before maintenance: <data>/notice.json, written by `sc64-server notice` or an admin ---

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Notice {
    pub text: String,
    /// When the maintenance begins (seconds since 1970); 0: no time given
    #[serde(default)]
    pub at: i64,
    pub set: i64,
}

impl Notice {
    /// Shown until five minutes after its time; one without a time for six hours
    pub fn active(&self) -> bool {
        if self.at > 0 {
            now() < self.at + 300
        } else {
            now() < self.set + 6 * 3600
        }
    }

    /// The text players see: "Server maintenance in 10 minutes: ..."
    pub fn line(&self) -> String {
        if self.at > 0 {
            let left = self.at - now();
            if left > 60 {
                format!("Server maintenance in {} minutes: {}", (left + 59) / 60, self.text)
            } else if left > 0 {
                format!("Server maintenance in less than a minute: {}", self.text)
            } else {
                format!("Server maintenance now: {}", self.text)
            }
        } else {
            self.text.clone()
        }
    }
}

pub fn notice_file(data: &std::path::Path) -> std::path::PathBuf {
    data.join("notice.json")
}

/// The notice written (None: taken away). The running server reads it within five seconds.
pub fn write_notice(data: &std::path::Path, n: Option<&Notice>) -> Result<(), String> {
    let f = notice_file(data);
    match n {
        Some(n) => std::fs::write(&f, serde_json::to_string_pretty(n).unwrap()).map_err(|e| format!("{}: {}", f.display(), e)),
        None => match std::fs::remove_file(&f) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {}", f.display(), e)),
            _ => Ok(()),
        },
    }
}

/// notice.json read again; a new one is said in every open lobby at once.
pub fn reload_notice(app: &App) {
    let n: Option<Notice> = std::fs::read_to_string(notice_file(&app.data)).ok().and_then(|t| serde_json::from_str(&t).ok());
    let mut kept = app.notice.lock().unwrap();
    if *kept == n {
        return;
    }
    *kept = n.clone();
    drop(kept);
    if let Some(n) = n.filter(Notice::active) {
        println!("sc64-server: the notice: {}", n.line());
        let mut l = app.lobbies.lock().unwrap();
        for lobby in l.map.values_mut().filter(|x| !x.closed) {
            lobby.push_text("notice", None, Some(n.line()));
        }
    }
}

pub fn notice_json(app: &App) -> Value {
    match app.notice.lock().unwrap().clone().filter(Notice::active) {
        Some(n) => json!({ "text": n.text, "line": n.line(), "at": n.at, "in_seconds": if n.at > 0 { (n.at - now()).max(0) } else { -1 } }),
        None => Value::Null,
    }
}

// --- the lobby's players' ratings (api.rs's answers carry them) ---

/// Each member of a lobby's detail given their rating (and the lobby list's host theirs).
/// (U1, 2026-12-11: and its mean and uncertainty, rounded, as a player's profile shows them: the host's launcher
/// balances two teams by both)
pub fn rate_lobby(app: &App, v: &mut Value) {
    if v.is_null() {
        return;
    }
    let db = app.db.lock().unwrap();
    if let Some(list) = v.get_mut("members").and_then(Value::as_array_mut) {
        for m in list {
            if let Some(id) = m["id"].as_i64() {
                let (r, rated) = db.rating(id);
                m["rating"] = json!(r.shown());
                m["rated"] = json!(rated);
                m["mu"] = json!(r.mu.round());
                m["sigma"] = json!(r.sigma.round());
                // (0.9.4) the flag they chose to show, if any
                if let Some(c) = db.country(id).filter(|c| !c.is_empty()) {
                    m["country"] = json!(c);
                }
                db.put_look(id, m);
            }
        }
    }
}

/// (0.7.1) Each lobby's average rating: of the players in its starts (`seats`, the list's order), as their ratings show;
/// none when nobody sits in one
pub fn rate_average(app: &App, list: &mut [Value], seats: &[Vec<i64>]) {
    let db = app.db.lock().unwrap();
    for (x, ids) in list.iter_mut().zip(seats) {
        if ids.is_empty() {
            continue;
        }
        let sum: i64 = ids.iter().map(|u| db.rating(*u).0.shown() as i64).sum();
        x["rating"] = json!((sum as f64 / ids.len() as f64).round() as i64);
        x["rated_players"] = json!(ids.iter().filter(|u| db.rating(**u).1 > 0).count());
    }
}

pub fn rate_list(app: &App, list: &mut [Value]) {
    let db = app.db.lock().unwrap();
    for x in list {
        if let Some(u) = x["host"].as_str().and_then(|h| db.user_id(h)) {
            let (r, rated) = db.rating(u.id);
            x["host_rating"] = json!(r.shown());
            x["host_rated"] = json!(rated);
            if let Some(c) = db.country(u.id).filter(|c| !c.is_empty()) {
                x["host_country"] = json!(c);
            }
        }
    }
}

// --- the match history: a game recorded as it begins, settled from its players' reports ---

/// The host's game began the battle (api.rs launched): the game and its armies as the lobby set them.
pub fn record_game_start(app: &App, lobby_id: u64) {
    let (game, name, map, armies, mods, resumed, cheats) = {
        let l = app.lobbies.lock().unwrap();
        let Some(lobby) = l.map.get(&lobby_id) else { return };
        let Some(s) = &lobby.setup else { return };
        let names: HashMap<i64, String> = lobby.launch_members.iter().map(|u| (u.id, u.name.clone())).collect();
        let armies: Vec<Army> = s
            .slots
            .iter()
            .filter(|x| matches!(x.kind, crate::setup::Kind::Player | crate::setup::Kind::Ai))
            .enumerate()
            .map(|(i, x)| {
                let user = if x.kind == crate::setup::Kind::Player { x.user } else { None };
                let ai = if x.kind == crate::setup::Kind::Ai { x.ai.clone() } else if user.is_none() { "reforged".to_string() } else { String::new() };
                let name = user.and_then(|u| names.get(&u).cloned()).unwrap_or_else(|| if x.seat_name.is_empty() { format!("AI: {}", ai) } else { x.seat_name.clone() });
                Army { army: i as i64 + 1, user_id: user, name, ai, team: x.team as i64, faction: x.faction as i64 }
            })
            .collect();
        (lobby.game.clone(), lobby.name.clone(), s.map.clone(), armies, s.mods.len() as i64, s.is_resume(), s.cheats())
    };
    if let Some(id) = app.db.lock().unwrap().game_start(&game, &name, &map, &armies, mods, resumed, cheats) {
        println!("sc64-server: game {} ({}) began: {} armies", id, name, armies.len());
    }
}

#[derive(Deserialize)]
struct ResultReport {
    results: Value,
    #[serde(default)]
    beats: i64,
}

async fn game_result(State(app): State<Arc<App>>, headers: HeaderMap, Path(game): Path<String>, Json(b): Json<ResultReport>) -> Res {
    let user = auth(&app, &headers)?;
    if b.results.to_string().len() > 16 * 1024 {
        return Err(bad("That report is too large."));
    }
    let db = app.db.lock().unwrap();
    let g = db.game_by_key(&game).ok_or_else(|| not_found("No such online game."))?;
    if !db.game_armies(g.id).iter().any(|(a, ..)| a.user_id == Some(user.id)) {
        return Err(forbidden("You didn't play in that game."));
    }
    db.add_game_report(g.id, user.id, &b.results, b.beats.max(0));
    if let Some(line) = crate::games::settle(&db, g.id, false, false) {
        println!("sc64-server: {}", line);
    }
    let g = db.game(g.id).unwrap();
    Ok(Json(json!({ "status": g.status, "rated": g.rated, "why": g.why })))
}

// (0.7.3) Only the games the caller played in (with ?player=, the ones both played in); admins see all. Without a
// sign-in an empty list, not an error (a launcher not updated yet shows an empty list).
async fn games(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    if crate::api::token_of(&headers).is_none() {
        return Ok(Json(json!({ "games": [] })));
    }
    let me = auth(&app, &headers)?;
    let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(50).clamp(1, 200);
    let db = app.db.lock().unwrap();
    let who = match q.get("player").filter(|p| !p.is_empty()) {
        Some(p) => Some(db.user_id(p).ok_or_else(|| not_found("No player has that name."))?.id),
        None => None,
    };
    let admin = db.is_admin(me.id);
    Ok(Json(json!({ "games": db.games_seen(me.id, admin, who, limit) })))
}

async fn players(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    auth(&app, &headers)?;
    let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(100).clamp(1, 200);
    let search = clean(q.get("q").map(String::as_str).unwrap_or(""), 20);
    Ok(Json(json!({ "players": app.db.lock().unwrap().leaderboard(&search, limit) })))
}

async fn player(State(app): State<Arc<App>>, headers: HeaderMap, Path(name): Path<String>) -> Res {
    let me = auth(&app, &headers)?;
    let db = app.db.lock().unwrap();
    let mut p = db.profile(&name).ok_or_else(|| not_found("No player has that name."))?;
    let id = p["id"].as_i64().unwrap_or(0);
    if !(db.is_admin(me.id) || id == me.id) {
        for k in ["muted_until", "banned"] {
            p.as_object_mut().unwrap().remove(k);
        }
        // (the boards end at their hundredth place: the exact number of rounds is for the player alone)
        for e in p["emblems"].as_array_mut().into_iter().flatten().filter(|e| e["kind"] == "rounds") {
            e.as_object_mut().unwrap().remove("n");
        }
    }
    // (0.7.3) their last games: only those the caller played in too (their own page: all theirs; admins: all)
    p["recent"] = json!(db.games_seen(me.id, db.is_admin(me.id), Some(id), 20));
    p["you"] = json!(id == me.id);
    drop(db);
    p["online"] = json!(app.seen.lock().unwrap().get(&id).map_or(false, |t| t.0.elapsed() < Duration::from_secs(120)));
    p["in_lobby"] = json!(app.lobbies.lock().unwrap().lobby_of(id).is_some());
    Ok(Json(p))
}

// --- live replays ---

/// (0.8.1) May `user` watch game `game` live? Everyone signed in may, unless an account seated in that game has turned
/// "Share my online replays with everyone" off: then only that game's own players (and the admins). The seated accounts
/// are the game's record, and the lobby it was launched from while it still stands. Worked out at each call.
pub fn live_allowed(app: &App, game: &str, user: i64) -> bool {
    let mut seated: Vec<i64> = {
        let l = app.lobbies.lock().unwrap();
        l.map.values().find(|x| x.game == game).map(|x| x.launch_members.iter().map(|m| m.id).collect()).unwrap_or_default()
    };
    let db = app.db.lock().unwrap();
    seated.extend(db.game_players(game));
    !db.any_not_sharing(&seated) || seated.contains(&user) || db.is_admin(user)
}

async fn live_list(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    let (mut list, delay) = {
        let l = app.live.lock().unwrap();
        (l.list(), l.delay.as_secs())
    };
    // (0.8.1) a game with a player who doesn't share isn't in the list, except for its own players
    list.retain(|g| g["game"].as_str().map_or(false, |game| live_allowed(&app, game, user.id)));
    Ok(Json(json!({ "live": list, "delay": delay })))
}

async fn live_post(State(app): State<Arc<App>>, headers: HeaderMap, Path(game): Path<String>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Res {
    let user = auth(&app, &headers)?;
    if body.len() > LIVE_CHUNK {
        return Err(bad("Send a live replay in smaller parts."));
    }
    let offset: usize = q.get("offset").and_then(|s| s.parse().ok()).ok_or_else(|| bad("Say where the bytes start (offset)."))?;
    let end = q.get("end").map_or(false, |v| v == "1");
    // (a player of a game under way: its lobby, with them in it when it started)
    let about = {
        let l = app.lobbies.lock().unwrap();
        let lobby = l.map.values().find(|x| x.game == game).ok_or_else(|| not_found("That game isn't under way."))?;
        if !lobby.launch_members.iter().any(|m| m.id == user.id) {
            return Err(forbidden("You aren't in that game."));
        }
        let map = lobby.setup.as_ref().map(|s| s.map.clone()).unwrap_or_else(|| lobby.map.clone());
        (lobby.name.clone(), map, lobby.launch_members.iter().map(|m| m.name.clone()).collect::<Vec<_>>())
    };
    if offset == 0 && body.len() >= 32 && !body.windows(17).take(64).any(|w| w == b"Supreme Commander") {
        return Err(bad("That isn't a Forged Alliance replay."));
    }
    // (0.9.9, TODO 300) a battle whose own recording says that cheats were on never counts for the ratings, whatever its
    // lobby said: any player's first part, or the stream's head once it is whole
    let own = offset == 0 && sc64_replay::header(&body).map_or(false, |h| crate::live::with_cheats(&h));
    let (n, cheated) = {
        let mut l = app.live.lock().unwrap();
        let n = l.append(&game, user.id, offset, &body, end, move || about).map_err(bad)?;
        (n, own || l.cheated(&game))
    };
    if cheated && app.db.lock().unwrap().game_had_cheats(&game) {
        println!("sc64-server: game {}: its recording says cheats were on, its lobby did not: not rated", game);
    }
    Ok(Json(json!({ "have": n })))
}

async fn live_get(State(app): State<Arc<App>>, headers: HeaderMap, Path(game): Path<String>, Query(q): Query<HashMap<String, String>>) -> Result<Response, ApiError> {
    let user = auth(&app, &headers)?;
    let from: usize = q.get("from").and_then(|s| s.parse().ok()).unwrap_or(0);
    // (0.8.1) a game that isn't to be shared is answered as one that isn't there
    if !live_allowed(&app, &game, user.id) {
        return Err(not_found("That game isn't live (it may have ended a while ago: its replay is in the vault)."));
    }
    // (0.5.0: a player of that battle coming back into it gets all of it, with no delay: they were in it)
    let rejoining = q.get("rejoin").map_or(false, |v| v == "1") && app.lobbies.lock().unwrap().was_in_game(&game, user.id);
    let l = app.live.lock().unwrap();
    let (mut avail, mut done) = l.available(&game).ok_or_else(|| not_found("That game isn't live (it may have ended a while ago: its replay is in the vault)."))?;
    let s = &l.streams[&game];
    if rejoining {
        avail = s.data.len();
        done = s.ended.is_some();
    }
    let to = avail.min(from.saturating_add(LIVE_CHUNK));
    let bytes = if from < to { s.data[from..to].to_vec() } else { Vec::new() };
    let ended = done && to >= avail;
    Ok(bytes_response("application/octet-stream", bytes, &[("x-live-total", avail.to_string()), ("x-live-ended", (ended as u8).to_string()), ("x-live-next", to.max(from).to_string()),
        ("x-live-sender", s.sender.to_string())]))
}

// --- the map vault ---

async fn maps(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    let db = app.db.lock().unwrap();
    let admin = db.is_admin(user.id);
    let list = db.maps(user.id, admin, q.get("q").map(String::as_str).unwrap_or(""));
    Ok(Json(json!({ "maps": list, "admin": admin })))
}

async fn map_upload(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Body) -> Res {
    // (0.7.7) one upload path for maps and mods, with the terms and the right-to-share claim (src/community.rs)
    crate::community::upload(app, headers, q, body, "map").await
}

fn map_for(app: &App, user_id: i64, id: i64) -> Result<Value, ApiError> {
    let db = app.db.lock().unwrap();
    let m = db.map(id).ok_or_else(|| not_found("No such map in the vault."))?;
    if m["status"] != "approved" && m["uploader_id"].as_i64() != Some(user_id) && !db.is_admin(user_id) {
        return Err(not_found("No such map in the vault."));
    }
    Ok(m)
}

async fn map_file(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Result<Response, ApiError> {
    let user = auth(&app, &headers)?;
    let m = map_for(&app, user.id, id)?;
    // (0.7.8) sent from the disk as it goes, not read whole into memory first (an item may be 512 MB)
    let r = file_response(
        &app.data.join("maps").join(format!("{}.zip", id)),
        "application/zip",
        &[("content-disposition", format!("attachment; filename=\"{}.zip\"", m["folder"].as_str().unwrap_or("map")))],
    )
    .await
    .ok_or_else(|| not_found("That map's file is missing."))?;
    app.db.lock().unwrap().map_downloaded(id);
    Ok(r)
}

/// (0.7.8) A file as the answer, streamed from the disk (a 512 MB item never sits in memory); None: it can't be opened
pub async fn file_response(path: &std::path::Path, content_type: &str, extra: &[(&str, String)]) -> Option<Response> {
    let file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    let mut r = (StatusCode::OK, Body::from_stream(tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024))).into_response();
    r.headers_mut().insert(header::CONTENT_TYPE, content_type.parse().ok()?);
    r.headers_mut().insert(header::CONTENT_LENGTH, len.into());
    for (k, v) in extra {
        if let (Ok(k), Ok(v)) = (header::HeaderName::from_bytes(k.as_bytes()), v.parse()) {
            r.headers_mut().insert(k, v);
        }
    }
    Some(r)
}

async fn map_preview(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Result<Response, ApiError> {
    let user = auth(&app, &headers)?;
    map_for(&app, user.id, id)?;
    let bytes = std::fs::read(app.data.join("maps").join(format!("{}.png", id))).map_err(|_| not_found("That map has no preview."))?;
    Ok(bytes_response("image/png", bytes, &[]))
}

async fn map_preview_upload(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, body: Bytes) -> Res {
    let user = auth(&app, &headers)?;
    let m = map_for(&app, user.id, id)?;
    if m["uploader_id"].as_i64() != Some(user.id) {
        return Err(forbidden("Only the map's uploader sends its preview."));
    }
    if body.len() > 2 * 1024 * 1024 || !body.starts_with(b"\x89PNG") {
        return Err(bad("A preview is a PNG of 2 MB at most."));
    }
    std::fs::write(app.data.join("maps").join(format!("{}.png", id)), &body).map_err(|e| bad(e.to_string()))?;
    app.db.lock().unwrap().set_map_preview(id);
    Ok(Json(json!({ "ok": true })))
}

// --- reports, and the admins' tools ---

#[derive(Deserialize)]
struct Report {
    name: String,
    reason: String,
}

/// A signed-in player's report of another player (POST /api/v1/reports {name, reason}; problems.rs routes the path)
pub(crate) fn report_player(app: &App, headers: &HeaderMap, body: Value) -> Res {
    let user = auth(app, headers)?;
    let b: Report = serde_json::from_value(body).map_err(|_| bad("Name the player and say what happened."))?;
    let reason = clean(&b.reason, 500);
    if reason.len() < 3 {
        return Err(bad("Say what happened."));
    }
    let about = app.db.lock().unwrap().user_id(b.name.trim()).ok_or_else(|| not_found("No player has that name."))?;
    if about.id == user.id {
        return Err(bad("That's you."));
    }
    // (what was said lately in the lobby the reporter is in, or the one the reported player is in)
    let (context, chat) = {
        let l = app.lobbies.lock().unwrap();
        let lobby = l.lobby_of(user.id).or_else(|| l.lobby_of(about.id)).and_then(|id| l.map.get(&id));
        match lobby {
            Some(x) => {
                let lines: Vec<String> = x.events.iter().filter(|e| e.kind == "chat").rev().take(30).collect::<Vec<_>>().into_iter().rev()
                    .map(|e| format!("{}: {}", e.user.as_ref().map(|u| u.name.as_str()).unwrap_or("?"), e.text.as_deref().unwrap_or(""))).collect();
                (format!("lobby {} ({})", x.id, x.name), lines.join("\n"))
            }
            None => (String::new(), String::new()),
        }
    };
    let db = app.db.lock().unwrap();
    if db.reports_today(user.id) >= REPORTS_PER_DAY {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "That's the day's limit of reports for your account.".into()));
    }
    let id = db.add_report(user.id, about.id, &reason, &context, &chat);
    println!("sc64-server: {} reported {} (report {})", user.name, about.name, id);
    Ok(Json(json!({ "id": id })))
}

pub(crate) fn admin(app: &App, headers: &HeaderMap) -> Result<crate::db::User, ApiError> {
    let user = auth(app, headers)?;
    if !app.db.lock().unwrap().is_admin(user.id) {
        return Err(forbidden("That's for the server's admins."));
    }
    Ok(user)
}

async fn admin_reports(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    admin(&app, &headers)?;
    Ok(Json(json!({ "reports": app.db.lock().unwrap().reports(q.get("all").map_or(false, |v| v == "1")) })))
}

async fn admin_launch_stats(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    admin(&app, &headers)?;
    let days: i64 = q.get("days").and_then(|d| d.parse().ok()).unwrap_or(30).clamp(0, 3650);
    let since = if days == 0 { 0 } else { now() - days * 86_400 };
    let mut v = crate::launchlog::stats(&app.data.join(crate::launchlog::FILE), since);
    v["days"] = json!(days);
    Ok(Json(v))
}

async fn admin_report_done(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Res {
    admin(&app, &headers)?;
    if !app.db.lock().unwrap().report_done(id) {
        return Err(not_found("No such report."));
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct Mute {
    name: String,
    #[serde(default)]
    hours: i64,
}

async fn admin_mute(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Mute>) -> Res {
    let who = admin(&app, &headers)?;
    let target = named(&app, &b.name)?;
    app.db.lock().unwrap().mute(&target.name, b.hours.clamp(0, 24 * 365));
    println!("sc64-server: {} muted {} for {} hours", who.name, target.name, b.hours);
    Ok(Json(json!({ "ok": true, "name": target.name })))
}

#[derive(Deserialize)]
struct Ban {
    name: String,
    #[serde(default)]
    days: i64,
    #[serde(default)]
    reason: String,
}

async fn admin_ban(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Ban>) -> Res {
    let who = admin(&app, &headers)?;
    let target = named(&app, &b.name)?;
    let name = &target.name;
    if target.id == who.id {
        return Err(bad("That's you."));
    }
    app.db.lock().unwrap().ban(name, b.days.clamp(0, 3650), &clean(&b.reason, 300));
    // (out of any lobby at once)
    {
        let mut l = app.lobbies.lock().unwrap();
        if let Some(id) = l.lobby_of(target.id) {
            l.leave(id, target.id);
        }
    }
    println!("sc64-server: {} banned {} ({})", who.name, name, if b.days > 0 { format!("{} days", b.days) } else { "for good".into() });
    Ok(Json(json!({ "ok": true, "name": name })))
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

async fn admin_unban(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Named>) -> Res {
    admin(&app, &headers)?;
    let target = named(&app, &b.name)?;
    app.db.lock().unwrap().set_banned(&target.name, false);
    Ok(Json(json!({ "ok": true, "name": target.name })))
}

#[derive(Deserialize)]
struct NoticeIn {
    #[serde(default)]
    text: String,
    #[serde(default)]
    minutes: i64,
    #[serde(default)]
    clear: bool,
}

async fn admin_notice(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<NoticeIn>) -> Res {
    admin(&app, &headers)?;
    if b.clear {
        write_notice(&app.data, None).map_err(bad)?;
    } else {
        let text = clean(&b.text, 300);
        if text.is_empty() {
            return Err(bad("Say what's happening."));
        }
        let n = Notice { text, at: if b.minutes > 0 { now() + b.minutes * 60 } else { 0 }, set: now() };
        write_notice(&app.data, Some(&n)).map_err(bad)?;
    }
    reload_notice(&app);
    Ok(Json(json!({ "notice": notice_json(&app) })))
}

#[derive(Deserialize)]
struct Review {
    status: String,
    #[serde(default)]
    review: String,
}

async fn admin_map(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<Review>) -> Res {
    let who = admin(&app, &headers)?;
    if !["approved", "rejected", "pending"].contains(&b.status.as_str()) {
        return Err(bad("A map is approved, rejected or pending."));
    }
    {
        let db = app.db.lock().unwrap();
        match db.map(id) {
            None => return Err(not_found("No such map in the vault.")),
            // (0.7.7) what a report took out, or its uploader withdrew, comes back only through the report tools
            Some(m) if ["hidden", "removed", "withdrawn"].contains(&m["status"].as_str().unwrap_or("")) => {
                return Err(bad("That one was taken out or withdrawn: restore it with the vault report tools (admin/vault/{id}/action)."));
            }
            Some(_) => {}
        }
        if !db.set_map_status(id, &b.status, &clean(&b.review, 300)) {
            return Err(not_found("No such map in the vault."));
        }
    }
    println!("sc64-server: {} set map {} {}", who.name, id, b.status);
    Ok(Json(json!({ "ok": true })))
}

// --- the status page ---

pub fn status_json(app: &App) -> Value {
    let counts = app.db.lock().unwrap().counts();
    let (mut lobbies, mut in_lobbies, mut running, mut in_games) = (0, 0, 0, 0);
    {
        let l = app.lobbies.lock().unwrap();
        for x in l.map.values().filter(|x| !x.closed) {
            if x.in_game {
                running += 1;
                in_games += x.members.len();
            } else {
                lobbies += 1;
                in_lobbies += x.members.len();
            }
        }
    }
    let online = app.seen.lock().unwrap().values().filter(|t| t.0.elapsed() < Duration::from_secs(120)).count();
    let live = app.live.lock().unwrap().list().len();
    let manifest: Value = std::fs::read_to_string(app.data.join("files").join("manifest.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let (forwarded, dropped) = {
        let s = app.relay_stats.lock().unwrap();
        (s.forwarded, s.dropped)
    };
    json!({
        "server": "SupCom 64", "version": env!("CARGO_PKG_VERSION"), "up_seconds": app.started.elapsed().as_secs(), "time": now(),
        "online": online, "lobbies": lobbies, "in_lobbies": in_lobbies, "games_running": running, "in_games": in_games, "live": live,
        "counts": counts, "launcher": manifest["launcher"]["version"], "game": manifest["game"]["version"],
        "relay": { "forwarded": forwarded, "dropped": dropped }, "notice": notice_json(app),
    })
}

async fn status(State(app): State<Arc<App>>) -> Res {
    Ok(Json(status_json(&app)))
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

async fn status_page(State(app): State<Arc<App>>) -> Html<String> {
    let s = status_json(&app);
    let n = |v: &Value| v.as_i64().map(|x| x.to_string()).unwrap_or_else(|| "?".into());
    let up = s["up_seconds"].as_u64().unwrap_or(0);
    let up = if up >= 86400 { format!("{} days {} hours", up / 86400, up % 86400 / 3600) } else { format!("{} hours {} minutes", up / 3600, up % 3600 / 60) };
    let notice = s["notice"]["line"].as_str().map(|t| format!("<div class=\"notice\">{}</div>", esc(t))).unwrap_or_default();
    let row = |k: &str, v: String| format!("<tr><th>{}</th><td>{}</td></tr>", k, esc(&v));
    let c = &s["counts"];
    Html(format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">
<meta http-equiv=\"refresh\" content=\"30\"><title>Supreme Commander Reforged · server status</title>
<style>body{{font:15px system-ui,sans-serif;background:#0b0f17;color:#dfe7f2;margin:0;padding:32px}}h1{{font-size:20px;letter-spacing:.08em;text-transform:uppercase;color:#7fd7ff}}
.up{{display:inline-block;padding:3px 10px;border-radius:3px;background:#173d2a;color:#7dffb2;font-weight:600}}table{{border-collapse:collapse;margin-top:18px;min-width:340px}}
th{{text-align:left;font-weight:500;color:#8fa1b8;padding:6px 24px 6px 0}}td{{padding:6px 0;font-variant-numeric:tabular-nums}}.notice{{margin-top:16px;padding:10px 14px;background:#3d3417;color:#ffe08a;border-left:3px solid #ffd24a}}
p{{color:#6f7f95;font-size:12.5px;margin-top:22px}}</style></head><body>
<h1>Supreme Commander Reforged · server</h1><span class=\"up\">Up</span>{}
<table>{}{}{}{}{}{}{}{}{}{}</table>
<p>An unofficial fan project. This page updates itself every 30 seconds. Server {} · up {}.</p></body></html>",
        notice,
        row("Players online", n(&s["online"])),
        row("In lobbies", format!("{} in {} lobb{}", n(&s["in_lobbies"]), n(&s["lobbies"]), if s["lobbies"] == 1 { "y" } else { "ies" })),
        row("In battle", format!("{} in {} game{}", n(&s["in_games"]), n(&s["games_running"]), if s["games_running"] == 1 { "" } else { "s" })),
        row("Live replays", n(&s["live"])),
        row("Games played", format!("{} ({} today, {} rated)", n(&c["games"]), n(&c["games_today"]), n(&c["rated_games"]))),
        row("Accounts", n(&c["accounts"])),
        row("Replays in the vault", n(&c["replays"])),
        row("Maps in the vault", n(&c["maps"])),
        row("Launcher", s["launcher"].as_str().unwrap_or("?").to_string()),
        row("Game build", s["game"].as_str().unwrap_or("?").to_string()),
        esc(s["version"].as_str().unwrap_or("")),
        up,
    ))
}

// --- once a minute, and once at the start ---

/// The games no longer running settled, and live streams done with let go.
/// The earned emblems, from the records as they are now (emblems.rs)
pub fn refresh_emblems(app: &App) {
    if let Err(e) = app.db.lock().unwrap().refresh_emblems() {
        println!("sc64-server: the emblems stay as they were: {}", e);
    }
}

pub fn sweep_minute(app: &App) {
    let running: BTreeSet<String> = app.lobbies.lock().unwrap().map.values().filter(|l| l.in_game && !l.closed && !l.members.is_empty()).map(|l| l.game.clone()).collect();
    for line in crate::games::sweep(&app.db.lock().unwrap(), &running) {
        println!("sc64-server: {}", line);
    }
    app.live.lock().unwrap().sweep();
    app.seen.lock().unwrap().retain(|_, t| t.0.elapsed() < Duration::from_secs(3600));
}

/// The vault's replays put in by a server before 0.4.0 given their length (read from their files once).
pub fn backfill_replay_lengths(app: &App) {
    let db = app.db.lock().unwrap();
    let ids = db.replays_without_beats();
    let mut done = 0;
    for id in ids {
        if let Ok(bytes) = std::fs::read(app.data.join("replays").join(format!("{}.SCFAReplay", id))) {
            if let Ok(h) = sc64_replay::header(&bytes) {
                let beats = sc64_replay::stream(&bytes, h.stream_offset).beats as i64;
                if beats > 0 {
                    db.set_replay_beats(id, beats);
                    done += 1;
                }
            }
        }
    }
    if done > 0 {
        println!("sc64-server: {} older replays given their length", done);
    }
}

/// (0.9.2) What a replay's file says for the list, as it is kept: its mods by name and its build. A file that can't be
/// read: "{}", so that it isn't read again at every start.
pub fn about_text(bytes: &[u8]) -> String {
    match sc64_replay::header(bytes) {
        Ok(h) => json!({ "mods": sc64_replay::mod_names(&h.mods), "build": sc64_replay::build_of(&h.scenario) }).to_string(),
        Err(_) => "{}".into(),
    }
}

/// (0.9.2) The vault's older replays and mods read once for what the lists now say (a replay's mods, a mod's kind), on a
/// thread of its own, one file at a time and the database held only to write, so that a start isn't kept waiting.
pub fn backfill_lists(app: std::sync::Arc<App>) {
    std::thread::spawn(move || {
        use std::io::Read;
        let (replays, mods) = {
            let db = app.db.lock().unwrap();
            (db.replays_without_about(), db.mods_without_kind())
        };
        let (mut r_done, mut m_done) = (0, 0);
        for id in replays {
            let mut head = Vec::new();
            let Ok(f) = std::fs::File::open(app.data.join("replays").join(format!("{}.SCFAReplay", id))) else { continue };
            if f.take(4 * 1024 * 1024).read_to_end(&mut head).is_ok() {
                let text = about_text(&head);
                app.db.lock().unwrap().set_replay_about(id, &text);
                r_done += 1;
            }
        }
        for (id, folder) in mods {
            if let Some(text) = crate::zipfile::read_one(&app.data.join("maps").join(format!("{}.zip", id)), &format!("{}/mod_info.lua", folder)) {
                let ui = crate::community::says_ui_only(&crate::community::parse_mod_info(&text));
                app.db.lock().unwrap().set_ui_only(id, ui);
                m_done += 1;
            }
        }
        if r_done + m_done > 0 {
            println!("sc64-server: {} older replays given their mods, {} older mods their kind", r_done, m_done);
        }
    });
}

/// A signed-in call: who is online, and (every five minutes at most) their last visit kept.
pub fn heard_from(app: &App, user_id: i64) {
    let first_in_a_while = {
        let mut seen = app.seen.lock().unwrap();
        let now = Instant::now();
        let mut due = false;
        let e = seen.entry(user_id).or_insert_with(|| {
            due = true;
            (now, now)
        });
        e.0 = now;
        if !due && e.1.elapsed() > Duration::from_secs(300) {
            e.1 = now;
            due = true;
        }
        due
    };
    if first_in_a_while {
        app.db.lock().unwrap().touch(user_id);
    }
}
