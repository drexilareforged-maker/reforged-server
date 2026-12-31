// Server 0.5.0 (requested: the launcher and online features of the list not built yet):
//   POST /api/v1/password {old, new}                 a signed-in player changes their password
//   POST /api/v1/password/reset {name, code, new}    a password set anew with a one-time code from an admin
//                                                    (`sc64-server reset-code NAME`, or the launcher's admin tools)
//   POST /api/v1/crash {text, build, launcher, note} a crashed game's log, sent by its player (the launcher takes the
//                                                    player's own names out of it first, and shows what it sends)
//   GET  /api/v1/friends   POST /api/v1/friends {name, add}   the player's friends: online, in which lobby or game
//   GET|POST /api/v1/queue {join, faction}           the 1v1 queue: two players of near ratings matched in a lobby of
//                                                    their own (a locked one, rated, on a two-player map of the game's)
//   POST /api/v1/lobbies/{id}/want {kind, name}      a member lacks the lobby's map or a mod: the host's launcher is told
//   GET|POST /api/v1/lobbies/{id}/files?kind=&name=  the host's launcher sends it (a zip of its folder); members fetch it
//   Admins: POST /api/v1/admin/reset {name} -> {code}; GET /api/v1/admin/crashes; GET /api/v1/admin/crashes/{id}
use crate::api::{auth, bad, clean, client_ip, too_many_tries, ApiError, Res};
use crate::db::{hex, now, random_code, Db, User};
use crate::App;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const CRASH_MAX: usize = 512 * 1024;
pub const CRASHES_PER_DAY: i64 = 5;
pub const LOBBY_FILE_MAX: usize = 64 * 1024 * 1024;
pub const LOBBY_FILES: usize = 6;
pub const FRIENDS_MAX: i64 = 200;
/// The 1v1 queue's maps: the original game's two-player maps (every player has them)
pub const QUEUE_MAPS: [&str; 7] = ["SCMP_012", "SCMP_013", "SCMP_016", "SCMP_019", "SCMP_023", "X1MP_001", "X1MP_002"];

pub fn routes(r: Router<Arc<App>>) -> Router<Arc<App>> {
    r.route("/api/v1/password", post(password))
        .route("/api/v1/password/reset", post(password_reset))
        .route("/api/v1/crash", post(crash))
        .route("/api/v1/friends", get(friends).post(friend_change))
        .route("/api/v1/queue", get(queue_state).post(queue_change))
        .route("/api/v1/lobbies/{id}/want", post(want))
        .route("/api/v1/lobbies/{id}/files", get(lobby_file).post(lobby_file_upload).layer(DefaultBodyLimit::max(LOBBY_FILE_MAX + 4096)))
        .route("/api/v1/admin/reset", post(admin_reset))
        .route("/api/v1/admin/crashes", get(admin_crashes))
        .route("/api/v1/admin/crashes/{id}", get(admin_crash))
}

fn sha(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

// --- the records ---

impl Db {
    pub fn set_password(&self, user_id: i64, hash: &str) {
        let _ = self.conn.execute("UPDATE users SET pass = ?1, reset_hash = '', reset_until = 0 WHERE id = ?2", params![hash, user_id]);
    }

    pub fn password_hash(&self, user_id: i64) -> Option<String> {
        self.conn.query_row("SELECT pass FROM users WHERE id = ?1", params![user_id], |r| r.get(0)).optional().ok().flatten()
    }

    /// A one-time reset code for the account (good for a day); None: no such account.
    pub fn reset_code(&self, name: &str) -> Option<String> {
        let code = format!("{}-{}", random_code(4), random_code(4));
        let n = self.conn.execute("UPDATE users SET reset_hash = ?1, reset_until = ?2 WHERE name = ?3", params![sha(&code), now() + 86400, name]).unwrap_or(0);
        (n > 0).then_some(code)
    }

    /// The account a reset code is for, if it's good now
    pub fn reset_user(&self, name: &str, code: &str) -> Option<User> {
        self.conn
            .query_row(
                "SELECT id, name FROM users WHERE name = ?1 AND reset_hash = ?2 AND reset_hash != '' AND reset_until > ?3",
                params![name, sha(&code.trim().to_ascii_uppercase()), now()],
                |r| Ok(User { id: r.get(0)?, name: r.get(1)? }),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn drop_tokens(&self, user_id: i64) {
        let _ = self.conn.execute("DELETE FROM tokens WHERE user_id = ?1", params![user_id]);
    }

    pub fn add_crash(&self, user_id: i64, build: &str, launcher: &str, note: &str, size: i64) -> i64 {
        let _ = self.conn.execute("INSERT INTO crashes (user_id, build, launcher, note, size, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                                  params![user_id, build, launcher, note, size, now()]);
        self.conn.last_insert_rowid()
    }

    pub fn crashes_today(&self, user_id: i64) -> i64 {
        self.conn.query_row("SELECT COUNT(*) FROM crashes WHERE user_id = ?1 AND created > ?2", params![user_id, now() - 86400], |r| r.get(0)).unwrap_or(0)
    }

    pub fn crashes(&self) -> Vec<Value> {
        let mut st = self.conn.prepare("SELECT c.id, u.name, c.build, c.launcher, c.note, c.size, c.created FROM crashes c JOIN users u ON u.id = c.user_id ORDER BY c.id DESC LIMIT 200").unwrap();
        st.query_map([], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "by": r.get::<_, String>(1)?, "build": r.get::<_, String>(2)?, "launcher": r.get::<_, String>(3)?,
                       "note": r.get::<_, String>(4)?, "size": r.get::<_, i64>(5)?, "created": r.get::<_, i64>(6)? }))
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    pub fn set_friend(&self, user_id: i64, friend_id: i64, add: bool) {
        if add {
            let _ = self.conn.execute("INSERT OR IGNORE INTO friends (user_id, friend_id, created) VALUES (?1, ?2, ?3)", params![user_id, friend_id, now()]);
        } else {
            let _ = self.conn.execute("DELETE FROM friends WHERE user_id = ?1 AND friend_id = ?2", params![user_id, friend_id]);
        }
    }

    pub fn friend_count(&self, user_id: i64) -> i64 {
        self.conn.query_row("SELECT COUNT(*) FROM friends WHERE user_id = ?1", params![user_id], |r| r.get(0)).unwrap_or(0)
    }

    /// (id, name, last seen) of a player's friends
    pub fn friends(&self, user_id: i64) -> Vec<(i64, String, i64)> {
        let mut st = self.conn.prepare("SELECT u.id, u.name, u.last_seen FROM friends f JOIN users u ON u.id = f.friend_id WHERE f.user_id = ?1 ORDER BY u.name").unwrap();
        st.query_map(params![user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().filter_map(Result::ok).collect()
    }
}

// --- passwords ---

#[derive(Deserialize)]
struct PasswordChange {
    old: String,
    new: String,
}

fn good_password(p: &str) -> Result<(), ApiError> {
    if p.len() < 8 || p.len() > 200 {
        return Err(bad("A password is 8 characters at least."));
    }
    Ok(())
}

async fn password(State(app): State<Arc<App>>, headers: HeaderMap, ConnectInfo(peer): ConnectInfo<SocketAddr>, Json(b): Json<PasswordChange>) -> Res {
    let user = auth(&app, &headers)?;
    if too_many_tries(&app, client_ip(peer, &headers)) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many tries: wait a few minutes.".into()));
    }
    good_password(&b.new)?;
    let hash = app.db.lock().unwrap().password_hash(user.id).unwrap_or_default();
    let old = b.old.clone();
    if !tokio::task::spawn_blocking(move || crate::verify_password(&old, &hash)).await.unwrap_or(false) {
        return Err(ApiError(StatusCode::UNAUTHORIZED, "That isn't your password now.".into()));
    }
    let new = b.new.clone();
    let hash = tokio::task::spawn_blocking(move || crate::hash_password(&new)).await.map_err(|e| bad(e.to_string()))?;
    app.db.lock().unwrap().set_password(user.id, &hash);
    println!("sc64-server: {} changed their password", user.name);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct PasswordReset {
    name: String,
    code: String,
    new: String,
}

async fn password_reset(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(b): Json<PasswordReset>) -> Res {
    if too_many_tries(&app, client_ip(peer, &headers)) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many tries: wait a few minutes.".into()));
    }
    good_password(&b.new)?;
    // (0.9.8: with the name before a change too: the code is the account's; the answer says its name now)
    let user = {
        let db = app.db.lock().unwrap();
        db.user_id(b.name.trim()).and_then(|u| db.reset_user(&u.name, &b.code))
    }
    .ok_or_else(|| ApiError(StatusCode::UNAUTHORIZED, "That name and reset code don't match (a code is good for a day, once).".into()))?;
    let new = b.new.clone();
    let hash = tokio::task::spawn_blocking(move || crate::hash_password(&new)).await.map_err(|e| bad(e.to_string()))?;
    let token = {
        let db = app.db.lock().unwrap();
        db.set_password(user.id, &hash);
        db.drop_tokens(user.id);
        db.new_token(user.id)
    };
    println!("sc64-server: {} set a new password with a reset code", user.name);
    Ok(Json(json!({ "token": token, "user": user })))
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

fn admin(app: &App, headers: &HeaderMap) -> Result<User, ApiError> {
    let user = auth(app, headers)?;
    if !app.db.lock().unwrap().is_admin(user.id) {
        return Err(ApiError(StatusCode::FORBIDDEN, "That's for the server's admins.".into()));
    }
    Ok(user)
}

async fn admin_reset(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Named>) -> Res {
    let who = admin(&app, &headers)?;
    let target = crate::more::named(&app, &b.name)?;
    let code = app.db.lock().unwrap().reset_code(&target.name).ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "No player has that name.".into()))?;
    println!("sc64-server: {} made a reset code for {}", who.name, target.name);
    Ok(Json(json!({ "code": code, "for_hours": 24, "name": target.name })))
}

// --- crash reports ---

#[derive(Deserialize)]
struct Crash {
    text: String,
    #[serde(default)]
    build: String,
    #[serde(default)]
    launcher: String,
    #[serde(default)]
    note: String,
}

async fn crash(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Crash>) -> Res {
    let user = auth(&app, &headers)?;
    if b.text.len() > CRASH_MAX {
        return Err(bad("That log is too large."));
    }
    if b.text.trim().is_empty() {
        return Err(bad("The log is empty."));
    }
    let id = {
        let db = app.db.lock().unwrap();
        if db.crashes_today(user.id) >= CRASHES_PER_DAY {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "That's the day's limit of crash reports for your account: thank you!".into()));
        }
        db.add_crash(user.id, &clean(&b.build, 40), &clean(&b.launcher, 40), &clean(&b.note, 500), b.text.len() as i64)
    };
    let dir = app.data.join("crashes");
    std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(format!("{}.txt", id)), &b.text)).map_err(|e| bad(format!("The report couldn't be kept: {}", e)))?;
    println!("sc64-server: {} sent crash report {} ({} bytes)", user.name, id, b.text.len());
    Ok(Json(json!({ "id": id })))
}

async fn admin_crashes(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    admin(&app, &headers)?;
    Ok(Json(json!({ "crashes": app.db.lock().unwrap().crashes() })))
}

async fn admin_crash(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Result<Response, ApiError> {
    admin(&app, &headers)?;
    let text = std::fs::read_to_string(app.data.join("crashes").join(format!("{}.txt", id))).map_err(|_| ApiError(StatusCode::NOT_FOUND, "No such report.".into()))?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

// --- friends ---

/// A player as their friends see them: online, in which lobby (one that may be joined: its id and whether it's
/// locked, never its code) or game
pub fn presence(app: &App, user_id: i64) -> Value {
    let online = app.seen.lock().unwrap().get(&user_id).map_or(false, |t| t.0.elapsed() < Duration::from_secs(120));
    let l = app.lobbies.lock().unwrap();
    let lobby = l.lobby_of(user_id).and_then(|id| l.map.get(&id)).map(|x| json!({ "id": x.id, "name": x.name, "locked": x.locked, "in_game": x.in_game || x.starting,
        "players": x.members.len(), "map": x.setup.as_ref().map(|s| s.map.clone()).unwrap_or_else(|| x.map.clone()), "queue": x.queue }));
    json!({ "online": online || lobby.is_some(), "lobby": lobby })
}

async fn friends(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    let list = app.db.lock().unwrap().friends(user.id);
    let out: Vec<Value> = list
        .into_iter()
        .map(|(id, name, last_seen)| {
            let (r, rated) = app.db.lock().unwrap().rating(id);
            let country = app.db.lock().unwrap().country(id).filter(|c| !c.is_empty());
            let mut v = presence(&app, id);
            v["id"] = json!(id);
            v["name"] = json!(name);
            v["last_seen"] = json!(last_seen);
            v["rating"] = json!(r.shown());
            v["rated"] = json!(rated);
            if let Some(c) = country {
                v["country"] = json!(c);
            }
            app.db.lock().unwrap().put_look(id, &mut v);
            v
        })
        .collect();
    Ok(Json(json!({ "friends": out })))
}

#[derive(Deserialize)]
struct FriendChange {
    name: String,
    #[serde(default = "yes")]
    add: bool,
}

fn yes() -> bool {
    true
}

async fn friend_change(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<FriendChange>) -> Res {
    let user = auth(&app, &headers)?;
    let db = app.db.lock().unwrap();
    let friend = db.user_id(b.name.trim()).ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "No player has that name.".into()))?;
    if friend.id == user.id {
        return Err(bad("That's you."));
    }
    if b.add && db.friend_count(user.id) >= FRIENDS_MAX {
        return Err(bad("That's as many friends as the list keeps."));
    }
    db.set_friend(user.id, friend.id, b.add);
    Ok(Json(json!({ "ok": true, "name": friend.name, "friend": b.add })))
}

/// The ids of a player's friends (the lobby list puts their games first)
pub fn friend_ids(app: &App, user_id: i64) -> Vec<i64> {
    app.db.lock().unwrap().friends(user_id).into_iter().map(|f| f.0).collect()
}

// --- the 1v1 queue ---

pub struct Queued {
    pub user: User,
    pub rating: i64,
    pub since: Instant,
    pub faction: u32,
    pub version: String,
    /// Matched: (the lobby's detail as made, this player's relay ticket)
    pub matched: Option<(Value, [u8; 16])>,
    pub matched_at: Option<Instant>,
}

#[derive(Default)]
pub struct Queue {
    pub list: Vec<Queued>,
}

/// How far apart two ratings may be after `waited`: 200 at first, 100 more each 30 seconds
fn window(waited: Duration) -> i64 {
    200 + 100 * (waited.as_secs() as i64 / 30)
}

/// Pairs made (every 5 s): the longest waiting first, each with the nearest rating within both players' windows and
/// the same game build. Each pair gets a lobby of its own: locked, its host the first, both seated, both Ready.
pub fn match_queue(app: &App) {
    let mut q = app.queue.lock().unwrap();
    q.list.retain(|x| x.matched_at.map_or(true, |t| t.elapsed() < Duration::from_secs(90)));
    let mut order: Vec<usize> = (0..q.list.len()).filter(|&i| q.list[i].matched.is_none()).collect();
    order.sort_by_key(|&i| q.list[i].since);
    let mut taken = vec![false; q.list.len()];
    let mut pairs = Vec::new();
    for &i in &order {
        if taken[i] {
            continue;
        }
        let a = &q.list[i];
        let best = order
            .iter()
            .copied()
            .filter(|&j| j != i && !taken[j] && q.list[j].version == a.version)
            .filter(|&j| {
                let d = (q.list[j].rating - a.rating).abs();
                d <= window(a.since.elapsed()) && d <= window(q.list[j].since.elapsed())
            })
            .min_by_key(|&j| (q.list[j].rating - a.rating).abs());
        if let Some(j) = best {
            taken[i] = true;
            taken[j] = true;
            pairs.push((i, j));
        }
    }
    for (i, j) in pairs {
        let (a, b) = (&q.list[i], &q.list[j]);
        let map = QUEUE_MAPS[rand::random::<usize>() % QUEUE_MAPS.len()];
        let setup = json!({ "options": { "GameSpeed": "normal", "Victory": "demoralization" }, "mods": [],
            "slots": [{ "kind": "human", "faction": a.faction, "team": 1, "color": 3 }, { "kind": "open", "team": 2, "color": 1 }] });
        let made = {
            let mut l = app.lobbies.lock().unwrap();
            let new = crate::lobby::NewLobby { name: format!("Ranked 1v1: {} vs {}", a.user.name, b.user.name), map: map.to_string(), locked: true, max_players: 2,
                version: a.version.clone(), mode: crate::lobby::MODE_LAUNCHER, setup: Some(setup), faction: a.faction, resume: None };
            let (id, ticket_a) = l.create(a.user.clone(), new);
            let ticket_b = l.join(id, b.user.clone(), crate::lobby::MODE_LAUNCHER, &b.version, b.faction);
            match ticket_b {
                Ok(tb) => {
                    let lobby = l.map.get_mut(&id).unwrap();
                    lobby.queue = true;
                    if let Some(m) = lobby.members.iter_mut().find(|m| m.user.id == b.user.id) {
                        m.ready = true;
                    }
                    Some((lobby.detail(), ticket_a, tb, id))
                }
                Err(_) => None,
            }
        };
        if let Some((detail, ta, tb, id)) = made {
            println!("sc64-server: the 1v1 queue matched {} ({}) and {} ({}) in lobby {} on {}", a.user.name, a.rating, b.user.name, b.rating, id, map);
            let now = Instant::now();
            q.list[i].matched = Some((detail.clone(), ta));
            q.list[i].matched_at = Some(now);
            q.list[j].matched = Some((detail, tb));
            q.list[j].matched_at = Some(now);
        }
    }
}

#[derive(Deserialize)]
struct QueueChange {
    join: bool,
    #[serde(default = "one")]
    faction: u32,
    #[serde(default)]
    version: String,
}

fn one() -> u32 {
    1
}

async fn queue_change(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<QueueChange>) -> Res {
    let user = auth(&app, &headers)?;
    let mut q = app.queue.lock().unwrap();
    q.list.retain(|x| x.user.id != user.id);
    if b.join {
        if app.lobbies.lock().unwrap().lobby_of(user.id).is_some() {
            return Err(bad("Leave your lobby first."));
        }
        let rating = app.db.lock().unwrap().rating(user.id).0.shown();
        q.list.push(Queued { user: user.clone(), rating, since: Instant::now(), faction: b.faction.clamp(0, 4), version: clean(&b.version, 80), matched: None, matched_at: None });
        println!("sc64-server: {} joined the 1v1 queue ({})", user.name, rating);
    }
    let n = q.list.iter().filter(|x| x.matched.is_none()).count();
    Ok(Json(json!({ "queued": b.join, "in_queue": n })))
}

async fn queue_state(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    let (n, mine) = {
        let q = app.queue.lock().unwrap();
        let n = q.list.iter().filter(|x| x.matched.is_none()).count();
        (n, q.list.iter().find(|x| x.user.id == user.id).map(|x| (x.matched.clone(), x.since)))
    };
    match mine {
        Some((Some((mut lobby, ticket)), _)) => {
            // (the lobby as it is now, if it still is)
            if let Some(id) = lobby["id"].as_u64() {
                if let Some(now) = app.lobbies.lock().unwrap().map.get(&id).filter(|l| !l.closed).map(|l| l.detail()) {
                    lobby = now;
                }
            }
            crate::more::rate_lobby(&app, &mut lobby);
            Ok(Json(json!({ "matched": true, "lobby": lobby, "ticket": hex(&ticket), "you": user })))
        }
        Some((None, since)) => Ok(Json(json!({ "queued": true, "seconds": since.elapsed().as_secs(), "in_queue": n, "window": window(since.elapsed()) }))),
        None => Ok(Json(json!({ "queued": false, "in_queue": n }))),
    }
}

// --- the lobby's map and mods, from the host's launcher to members who lack them ---

#[derive(Deserialize)]
struct Want {
    kind: String,
    name: String,
}

fn file_key(kind: &str, name: &str) -> Result<(String, String), ApiError> {
    if kind != "map" && kind != "mod" {
        return Err(bad("A map or a mod."));
    }
    let name = name.trim();
    if !crate::vault::valid_folder(name) {
        return Err(bad("That isn't a folder's name."));
    }
    if kind == "map" && crate::vault::an_original_map(name) {
        return Err(bad("That's one of the original game's maps: every player has it in their own game."));
    }
    Ok((kind.to_string(), name.to_string()))
}

async fn want(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(b): Json<Want>) -> Res {
    let user = auth(&app, &headers)?;
    let key = file_key(&b.kind, &b.name)?;
    let mut l = app.lobbies.lock().unwrap();
    let lobby = l.map.get_mut(&id).filter(|x| !x.closed).ok_or_else(|| bad("That lobby has closed."))?;
    if lobby.member(user.id).is_none() {
        return Err(ApiError(StatusCode::FORBIDDEN, "You aren't in that lobby.".into()));
    }
    let have = lobby.files.contains_key(&key);
    if !have {
        lobby.push_text("want", Some(user), Some(json!({ "kind": key.0, "name": key.1 }).to_string()));
    }
    Ok(Json(json!({ "there": have })))
}

async fn lobby_file_upload(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Res {
    let user = auth(&app, &headers)?;
    let key = file_key(q.get("kind").map(String::as_str).unwrap_or(""), q.get("name").map(String::as_str).unwrap_or(""))?;
    if body.len() > LOBBY_FILE_MAX {
        return Err(bad("That's too large to pass on (64 MB at most)."));
    }
    let files = if key.0 == "map" { crate::vault::check_map_zip(&body, &key.1) } else { check_mod_zip(&body, &key.1) };
    files.map_err(bad)?;
    // (0.6.0) what a lobby passes on to the players who join (src/safety.rs): unless <data>/shared_files_open, a map
    // only as the vault's own copy of an approved map in that folder, a mod only when an admin approved its content
    // (an unapproved one is kept for an admin to look at). A map or mod is scripts that run on every joiner's computer.
    let mut body: Vec<u8> = body.to_vec();
    if !crate::safety::shared_files_open(&app.data) {
        if key.0 == "map" {
            let vault = {
                let db = app.db.lock().unwrap();
                crate::safety::vault_map_zip_path(&db.conn, &app.data, &key.1)
            };
            match vault {
                Some(path) => {
                    // (0.7.8) an admin's addition may be far over 64 MB: a lobby holds its files in memory, so it passes on
                    // only what it always did; the players get a larger map from the vault itself
                    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > LOBBY_FILE_MAX as u64 {
                        return Err(bad("That map is larger than a lobby passes on (64 MB): players get it from the vault."));
                    }
                    body = std::fs::read(&path).map_err(|_| bad("The vault's copy of that map couldn't be read."))?;
                }
                None => {
                    // (0.7.7) one a report took out of the vault says so
                    if crate::safety::vault_taken_out(&app.db.lock().unwrap().conn, "map", &key.1, None) {
                        return Err(bad("That map was taken out of the vault after a report, so a lobby can't pass it on."));
                    }
                    return Err(bad("Only maps from the map vault are passed on in a lobby: upload this one to the vault first, and an admin looks at it."));
                }
            }
        } else {
            let hash = crate::safety::content_hash(&body).map_err(bad)?;
            // (0.7.7) a mod passes on when an admin approved it (approved_mods.txt) or the vault holds it approved; never
            // one the vault took out after a report, whatever the list says
            let (vault_ok, taken_out) = {
                let db = app.db.lock().unwrap();
                (crate::safety::vault_mod_approved(&db.conn, &hash), crate::safety::vault_taken_out(&db.conn, "mod", &key.1, Some(&hash)))
            };
            if taken_out {
                return Err(bad("That mod was taken out of the vault after a report, so a lobby can't pass it on."));
            }
            if !vault_ok && !crate::safety::mod_approved(&app.data, &hash) {
                crate::safety::keep_mod_request(&app.data, &hash, &key.1, &body);
                println!("sc64-server: {} asked to pass on the mod {} (content {}), not approved: kept for an admin", user.name, key.1, &hash[..12]);
                return Err(bad("That mod isn't approved for passing on yet: an admin has been asked to look at it."));
            }
        }
    }
    let mut l = app.lobbies.lock().unwrap();
    let lobby = l.map.get_mut(&id).filter(|x| !x.closed).ok_or_else(|| bad("That lobby has closed."))?;
    if lobby.member(user.id).is_none() {
        return Err(ApiError(StatusCode::FORBIDDEN, "You aren't in that lobby.".into()));
    }
    if lobby.files.len() >= LOBBY_FILES && !lobby.files.contains_key(&key) {
        return Err(bad("This lobby passes on as many files as it can."));
    }
    let bytes = body.len();
    lobby.files.insert(key.clone(), Arc::new(body));
    lobby.push_text("file", Some(user.clone()), Some(json!({ "kind": key.0, "name": key.1 }).to_string()));
    println!("sc64-server: {} passed on the {} {} in lobby {} ({} bytes)", user.name, key.0, key.1, id, bytes);
    Ok(Json(json!({ "ok": true })))
}

/// A mod's zip: every file inside its folder, a mod_info.lua at its top
pub fn check_mod_zip(d: &[u8], folder: &str) -> Result<usize, String> {
    check_mod_names(&crate::vault::zip_names(d)?, folder)
}

/// (0.7.8) The same check on the names alone (an upload's zip is read from the disk: src/zipfile.rs)
pub fn check_mod_names(names: &[String], folder: &str) -> Result<usize, String> {
    let prefix = format!("{}/", folder.to_ascii_lowercase());
    let mut info = false;
    for n in names {
        let l = n.replace('\\', "/").to_ascii_lowercase();
        if l.starts_with('/') || l.contains("../") || l.contains(':') || !l.starts_with(&prefix) {
            return Err(format!("The zip holds {}, which isn't inside the mod's folder {}.", n, folder));
        }
        info |= l == format!("{}mod_info.lua", prefix);
    }
    if !info {
        return Err(format!("The zip has no {}/mod_info.lua.", folder));
    }
    Ok(names.len())
}

async fn lobby_file(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Query(q): Query<HashMap<String, String>>) -> Result<Response, ApiError> {
    let user = auth(&app, &headers)?;
    let key = (q.get("kind").cloned().unwrap_or_default(), q.get("name").cloned().unwrap_or_default());
    let bytes = {
        let l = app.lobbies.lock().unwrap();
        let lobby = l.map.get(&id).filter(|x| !x.closed).ok_or_else(|| bad("That lobby has closed."))?;
        if lobby.member(user.id).is_none() {
            return Err(ApiError(StatusCode::FORBIDDEN, "You aren't in that lobby.".into()));
        }
        lobby.files.get(&key).cloned().ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "The host's launcher hasn't sent it yet.".into()))?
    };
    Ok(([(header::CONTENT_TYPE, "application/zip".to_string())], Body::from(bytes.as_ref().clone())).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_widen() {
        assert_eq!(window(Duration::from_secs(0)), 200);
        assert_eq!(window(Duration::from_secs(65)), 400);
    }
}
