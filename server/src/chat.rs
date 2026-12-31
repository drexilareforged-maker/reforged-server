// The chat (server 0.7.0; requested: a Chat page with the Reforged chat open
// to everyone, private chats with anyone, friend or not, to which several
// people can be invited, and a word filter as for player names):
//   GET  /api/v1/chat                                  the rooms this player is in (room 0, the Reforged chat, is
//                                                      everyone's), who is online now, whom they've blocked, the seq
//   GET  /api/v1/chat/events?after=SEQ&wait=25         new lines in their rooms, waited for (a long poll, as a lobby's);
//                                                      without `after`, the seq to start from
//   GET  /api/v1/chat/rooms/{id}/messages?before=&limit=   a room's lines, oldest first (a private chat's from when this
//                                                      player came into it)
//   POST /api/v1/chat/rooms/{id}/messages {text}      a line said; the cuss filter stars words (src/words.rs)
//   POST /api/v1/chat/rooms {names: [..]}             a private chat with any players, friends or not; with one other
//                                                      player, the chat the two already have, if there is one
//   POST /api/v1/chat/rooms/{id}/invite {name}        one more player into a private chat (any member may)
//   POST /api/v1/chat/rooms/{id}/leave                out of a private chat (the last one out ends it)
//   POST /api/v1/chat/rooms/{id}/read {to}            read up to a line (the unread counts)
//   POST /api/v1/chat/block {name, block}             a player blocked: their lines are hidden from this one, and they
//                                                      can't bring this one into a chat
// Two public rooms (server 0.7.6, 2026-12-12, players' report PR-14: everyone wrote in one room, mostly Russian):
//   room 0  "Русский" (lang ru): the old Reforged chat, with all its history, so a launcher 0.19.0 and older, which knows
//                       only room 0, is in this one
//   room -1 "English"  (lang en): new
// A launcher that asks `GET /api/v1/chat?v=2` is told of both (each with its `lang`); the waited-for lines of the English
// room come only to one that says `en=1` in /events, and room 0's stop for one that says `ru=0` (a launcher's own choice
// of rooms, kept on its side; with neither said, as an old launcher's calls, just room 0). Saying, history, mutes, blocks,
// the word filter and the pace limit work the same in both.
// Kept: each public room's newest 1,000 lines; a private chat's lines for 90 days (prune, every six hours). A muted
// player (an admin's mute) can't say anything until it ends; at most 5 lines in 10 seconds and 20 in a minute.
use crate::api::{auth, bad, clean, ApiError, Res};
use crate::db::now;
use crate::App;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const GLOBAL: i64 = 0;
pub const GLOBAL_NAME: &str = "Reforged chat";
/// (server 0.7.6) the English room's number; the old room, 0, is the Russian one
pub const ENGLISH: i64 = -1;
pub const RU_NAME: &str = "Русский";
pub const EN_NAME: &str = "English";

/// One of the public rooms (open to every signed-in player, never left)
pub fn is_public(room: i64) -> bool {
    room == GLOBAL || room == ENGLISH
}
pub const GLOBAL_KEEP: i64 = 1000;
pub const PRIVATE_DAYS: i64 = 90;
pub const LINE_MAX: usize = 500;
pub const MEMBERS_MAX: i64 = 20;
pub const ROOMS_MAX: i64 = 50;
pub const ROOMS_PER_HOUR: i64 = 10;
pub const BLOCKS_MAX: i64 = 500;
pub const ONLINE_SHOWN: usize = 300;
const BATCH: i64 = 200;
const ONLINE: Duration = Duration::from_secs(120);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS chat_rooms (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL DEFAULT '',
    created_by INTEGER NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS chat_members (
    room_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    joined INTEGER NOT NULL,
    from_id INTEGER NOT NULL DEFAULT 0,
    read_to INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (room_id, user_id)
);
CREATE INDEX IF NOT EXISTS chat_members_user ON chat_members (user_id);
CREATE TABLE IF NOT EXISTS chat_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    room_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    text TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_messages_room ON chat_messages (room_id, id);
CREATE TABLE IF NOT EXISTS chat_blocks (
    user_id INTEGER NOT NULL,
    blocked_id INTEGER NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (user_id, blocked_id)
);
";

/// The chat's tables, made in a database that lacks them (an older server's keeps everything it had)
pub fn migrate(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(SCHEMA).map_err(|e| format!("cannot set up the chat's tables: {}", e))
}

pub fn routes(r: Router<Arc<App>>) -> Router<Arc<App>> {
    r.route("/api/v1/chat", get(overview))
        .route("/api/v1/chat/events", get(events))
        .route("/api/v1/chat/rooms", post(create))
        .route("/api/v1/chat/rooms/{id}/messages", get(history).post(say))
        .route("/api/v1/chat/rooms/{id}/invite", post(invite))
        .route("/api/v1/chat/rooms/{id}/leave", post(leave))
        .route("/api/v1/chat/rooms/{id}/read", post(read))
        .route("/api/v1/chat/block", post(block))
}

// --- the records ---

// (0.9.8: a line keeps the name its writer had when they said it: the first name given up after it, else the one now)
const LINE_COLS: &str = "m.id, m.room_id, m.user_id,
    COALESCE((SELECT o.name FROM old_names o WHERE o.user_id = m.user_id AND o.at > m.at ORDER BY o.at LIMIT 1), u.name), m.text, m.at,
    COALESCE(u.avatar, ''), COALESCE((SELECT e.kind || ':' || e.step FROM user_emblems e WHERE e.user_id = u.id AND e.kind = u.emblem), '')";

fn line_of(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let user: i64 = r.get(2)?;
    let mut v = json!({ "id": r.get::<_, i64>(0)?, "room": r.get::<_, i64>(1)?, "user": user, "name": r.get::<_, Option<String>>(3)?.unwrap_or_default(),
               "text": r.get::<_, String>(4)?, "at": r.get::<_, i64>(5)?, "info": user == 0 });
    for (k, col) in [("avatar", 6), ("emblem", 7)] {
        let s: String = r.get(col)?;
        if !s.is_empty() {
            v[k] = json!(s);
        }
    }
    Ok(v)
}

/// The newest line's number (the events' seq); it only grows, lines let go or not
pub fn seq(conn: &Connection) -> i64 {
    conn.query_row("SELECT seq FROM sqlite_sequence WHERE name = 'chat_messages'", [], |r| r.get(0)).optional().ok().flatten().unwrap_or(0)
}

/// The lines after `after` in the rooms `me` is in, but those of players they've blocked
fn lines_since(conn: &Connection, me: i64, after: i64, ru: bool, en: bool) -> Vec<Value> {
    // (the public rooms this launcher asked for: room 0 unless it said ru=0, the English room only when it said en=1)
    let sql = format!(
        "SELECT {} FROM chat_messages m LEFT JOIN users u ON u.id = m.user_id WHERE m.id > ?1
           AND ((m.room_id = 0 AND ?4) OR (m.room_id = -1 AND ?5) OR (m.room_id > 0 AND EXISTS (SELECT 1 FROM chat_members c WHERE c.room_id = m.room_id AND c.user_id = ?2 AND m.id > c.from_id)))
           AND m.user_id NOT IN (SELECT blocked_id FROM chat_blocks WHERE user_id = ?2) ORDER BY m.id LIMIT ?3",
        LINE_COLS
    );
    let mut st = conn.prepare(&sql).unwrap();
    st.query_map(params![after, me, BATCH, ru, en], line_of).map(|i| i.filter_map(Result::ok).collect()).unwrap_or_default()
}

fn is_member(conn: &Connection, room: i64, user: i64) -> bool {
    is_public(room) || conn.query_row("SELECT 1 FROM chat_members WHERE room_id = ?1 AND user_id = ?2", params![room, user], |_| Ok(())).optional().ok().flatten().is_some()
}

fn members(conn: &Connection, room: i64) -> Vec<(i64, String)> {
    let mut st = conn.prepare("SELECT u.id, u.name FROM chat_members c JOIN users u ON u.id = c.user_id WHERE c.room_id = ?1 ORDER BY c.joined, u.name").unwrap();
    st.query_map(params![room], |r| Ok((r.get(0)?, r.get(1)?))).map(|i| i.filter_map(Result::ok).collect()).unwrap_or_default()
}

fn count(conn: &Connection, sql: &str, p: impl rusqlite::Params) -> i64 {
    conn.query_row(sql, p, |r| r.get(0)).unwrap_or(0)
}

/// `who` has blocked `of`
fn blocks(conn: &Connection, who: i64, of: i64) -> bool {
    count(conn, "SELECT COUNT(*) FROM chat_blocks WHERE user_id = ?1 AND blocked_id = ?2", params![who, of]) > 0
}

/// The private chat that is just these two, if they have one
fn pair_room(conn: &Connection, a: i64, b: i64) -> Option<i64> {
    conn.query_row(
        "SELECT x.room_id FROM chat_members x JOIN chat_members y ON y.room_id = x.room_id AND y.user_id = ?2
          WHERE x.user_id = ?1 AND (SELECT COUNT(*) FROM chat_members z WHERE z.room_id = x.room_id) = 2 LIMIT 1",
        params![a, b],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// A line kept and its room's members told (a `user` of 0: the server's, as "Ann left the chat")
fn add_line(app: &App, room: i64, user: i64, text: &str) -> Value {
    let line = {
        let db = app.db.lock().unwrap();
        let _ = db.conn.execute("INSERT INTO chat_messages (room_id, user_id, text, at) VALUES (?1, ?2, ?3, ?4)", params![room, user, text, now()]);
        let id = db.conn.last_insert_rowid();
        db.conn.query_row(&format!("SELECT {} FROM chat_messages m LEFT JOIN users u ON u.id = m.user_id WHERE m.id = ?1", LINE_COLS), params![id], line_of).unwrap_or(Value::Null)
    };
    if let Some(id) = line["id"].as_i64() {
        app.chat_tx.send_replace(id);
    }
    line
}

/// The lines of old let go: the Reforged chat keeps its newest GLOBAL_KEEP, private chats PRIVATE_DAYS of theirs
pub fn prune(conn: &Connection) -> usize {
    let mut a = 0;
    for room in [GLOBAL, ENGLISH] {
        a += conn
            .execute("DELETE FROM chat_messages WHERE room_id = ?2 AND id <= (SELECT id FROM chat_messages WHERE room_id = ?2 ORDER BY id DESC LIMIT 1 OFFSET ?1)", params![GLOBAL_KEEP, room])
            .unwrap_or(0);
    }
    let b = conn.execute("DELETE FROM chat_messages WHERE room_id > 0 AND at < ?1", params![now() - PRIVATE_DAYS * 86_400]).unwrap_or(0);
    let _ = conn.execute("DELETE FROM chat_rooms WHERE id NOT IN (SELECT room_id FROM chat_members)", []);
    a + b
}

/// The players heard from in the last two minutes (a launcher that is open asks for chat lines every 25 seconds)
fn online_now(app: &App) -> HashSet<i64> {
    app.seen.lock().unwrap().iter().filter(|(_, t)| t.0.elapsed() < ONLINE).map(|(id, _)| *id).collect()
}

fn names(list: &[(i64, String)]) -> String {
    match list.len() {
        0 => String::new(),
        1 => list[0].1.clone(),
        n => format!("{} and {}", list[..n - 1].iter().map(|x| x.1.as_str()).collect::<Vec<_>>().join(", "), list[n - 1].1),
    }
}

fn not_found(why: impl Into<String>) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, why.into())
}

fn not_in() -> ApiError {
    ApiError(StatusCode::FORBIDDEN, "You aren't in that chat.".into())
}

fn muted(app: &App, user: i64) -> Result<(), ApiError> {
    let until = app.db.lock().unwrap().muted_until(user);
    if until > now() {
        let hours = ((until - now()) as f64 / 3600.0).ceil() as i64;
        return Err(ApiError(StatusCode::FORBIDDEN, format!("You're muted for {} more hour{}: you can't chat until then.", hours, if hours == 1 { "" } else { "s" })));
    }
    Ok(())
}

/// At most 5 lines in 10 seconds and 20 in a minute; true when this one is one too many
fn too_fast(app: &App, user: i64) -> bool {
    let mut sent = app.chat_sent.lock().unwrap();
    let t = Instant::now();
    if sent.len() > 1000 {
        sent.retain(|_, v| v.last().map_or(false, |x| t.duration_since(*x) < Duration::from_secs(60)));
    }
    let v = sent.entry(user).or_default();
    v.retain(|x| t.duration_since(*x) < Duration::from_secs(60));
    if v.len() >= 20 || v.iter().filter(|x| t.duration_since(**x) < Duration::from_secs(10)).count() >= 5 {
        return true;
    }
    v.push(t);
    false
}

impl crate::db::Db {
    /// (`prune` on this database: the tests, and the server's six-hourly sweep)
    pub fn chat_prune(&self) -> usize {
        prune(&self.conn)
    }
}

// --- the calls ---

async fn overview(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    // (a launcher that says v=2 is told of both public rooms; an older one's call gets room 0 as before)
    let two = q.get("v").and_then(|s| s.parse::<i64>().ok()).unwrap_or(1) >= 2;
    let online = online_now(&app);
    let db = app.db.lock().unwrap();
    let person = |id: i64, mut v: Value| {
        db.put_look(id, &mut v);
        v
    };
    let c = &db.conn;
    let mut st = c
        .prepare(
            "SELECT r.id, r.name, m.read_to, COALESCE((SELECT MAX(at) FROM chat_messages WHERE room_id = r.id), r.created),
                    COALESCE((SELECT MAX(id) FROM chat_messages WHERE room_id = r.id), 0) FROM chat_members m JOIN chat_rooms r ON r.id = m.room_id WHERE m.user_id = ?1",
        )
        .unwrap();
    let mut mine: Vec<(i64, String, i64, i64, i64)> =
        st.query_map(params![user.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).map(|i| i.filter_map(Result::ok).collect()).unwrap_or_default();
    mine.sort_by(|a, b| b.4.cmp(&a.4));  // (the chat with the newest line first)
    let mut rooms = if two {
        vec![json!({ "id": GLOBAL, "kind": "global", "lang": "ru", "name": RU_NAME }), json!({ "id": ENGLISH, "kind": "global", "lang": "en", "name": EN_NAME })]
    } else {
        vec![json!({ "id": GLOBAL, "kind": "global", "name": GLOBAL_NAME })]
    };
    for (id, name, read_to, last, _) in mine {
        let unread = count(
            c,
            "SELECT COUNT(*) FROM chat_messages WHERE room_id = ?1 AND id > ?2 AND user_id NOT IN (0, ?3) AND user_id NOT IN (SELECT blocked_id FROM chat_blocks WHERE user_id = ?3)",
            params![id, read_to, user.id],
        );
        let who: Vec<Value> = members(c, id).into_iter().map(|(m, n)| person(m, json!({ "id": m, "name": n, "online": online.contains(&m) }))).collect();
        rooms.push(json!({ "id": id, "kind": "private", "name": name, "members": who, "unread": unread, "last": last }));
    }
    let mut on: Vec<(i64, String)> = Vec::new();
    if !online.is_empty() {
        let ids: Vec<String> = online.iter().map(|i| i.to_string()).collect();
        let mut st = c.prepare(&format!("SELECT id, name FROM users WHERE id IN ({}) AND banned = 0 ORDER BY name COLLATE NOCASE", ids.join(","))).unwrap();
        on = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map(|i| i.filter_map(Result::ok).collect()).unwrap_or_default();
    }
    let total = on.len();
    on.truncate(ONLINE_SHOWN);
    let mut st = c.prepare("SELECT u.name FROM chat_blocks b JOIN users u ON u.id = b.blocked_id WHERE b.user_id = ?1 ORDER BY u.name COLLATE NOCASE").unwrap();
    let blocked: Vec<String> = st.query_map(params![user.id], |r| r.get(0)).map(|i| i.filter_map(Result::ok).collect()).unwrap_or_default();
    Ok(Json(json!({
        "seq": seq(c), "me": { "id": user.id, "name": user.name }, "rooms": rooms,
        "online": on.into_iter().map(|(id, name)| person(id, json!({ "id": id, "name": name }))).collect::<Vec<_>>(), "online_count": total, "blocked": blocked,
    })))
}

async fn events(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    // (no `after`: a launcher that has nothing yet; it starts from now)
    let Some(after) = q.get("after").and_then(|s| s.parse::<i64>().ok()) else {
        return Ok(Json(json!({ "seq": seq(&app.db.lock().unwrap().conn), "lines": [] })));
    };
    let wait = q.get("wait").and_then(|s| s.parse::<u64>().ok()).unwrap_or(25).min(25);
    // (the public rooms asked for: Русский unless `ru=0`, English only with `en=1`; an old launcher says neither)
    let flag = |k: &str, d: bool| q.get(k).map_or(d, |v| v == "1" || v == "true");
    let (ru, en) = (flag("ru", true), flag("en", false));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait);
    loop {
        // (watched before the lines are read: a line said in between wakes this)
        let mut rx = app.chat_tx.subscribe();
        let (lines, seq) = {
            let db = app.db.lock().unwrap();
            let seq = seq(&db.conn);
            (if after >= 0 && after < seq { lines_since(&db.conn, user.id, after, ru, en) } else { Vec::new() }, seq)
        };
        // (a launcher past the server's newest, as after a restore from a backup, starts again from now)
        if after < 0 || after > seq {
            return Ok(Json(json!({ "seq": seq, "lines": [], "resync": after > seq })));
        }
        if !lines.is_empty() || tokio::time::Instant::now() >= deadline {
            let next = if lines.len() as i64 >= BATCH { lines.last().and_then(|l| l["id"].as_i64()).unwrap_or(seq) } else { seq };
            return Ok(Json(json!({ "seq": next, "lines": lines })));
        }
        let _ = tokio::time::timeout_at(deadline, rx.changed()).await;
    }
}

async fn history(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    let before: i64 = q.get("before").and_then(|s| s.parse().ok()).filter(|b: &i64| *b > 0).unwrap_or(i64::MAX);
    let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(60).clamp(1, BATCH);
    let db = app.db.lock().unwrap();
    let c = &db.conn;
    if !is_member(c, id, user.id) {
        return Err(not_in());
    }
    // (a private chat's lines from when this player came into it: the newest line then, any chat's, is where it starts)
    let from: i64 = if is_public(id) { 0 } else { count(c, "SELECT from_id FROM chat_members WHERE room_id = ?1 AND user_id = ?2", params![id, user.id]) };
    let sql = format!(
        "SELECT {} FROM chat_messages m LEFT JOIN users u ON u.id = m.user_id WHERE m.room_id = ?1 AND m.id < ?2 AND m.id > ?3
           AND m.user_id NOT IN (SELECT blocked_id FROM chat_blocks WHERE user_id = ?4) ORDER BY m.id DESC LIMIT ?5",
        LINE_COLS
    );
    let mut st = c.prepare(&sql).unwrap();
    let mut lines: Vec<Value> = st.query_map(params![id, before, from, user.id, limit], line_of).map(|i| i.filter_map(Result::ok).collect()).unwrap_or_default();
    let more = lines.len() as i64 == limit;
    lines.reverse();
    Ok(Json(json!({ "lines": lines, "more": more })))
}

#[derive(Deserialize)]
struct Say {
    text: String,
}

async fn say(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<Say>) -> Res {
    let user = auth(&app, &headers)?;
    let text = clean(&b.text, LINE_MAX);
    if text.is_empty() {
        return Err(bad("Type something first."));
    }
    muted(&app, user.id)?;
    if !is_member(&app.db.lock().unwrap().conn, id, user.id) {
        return Err(not_in());
    }
    if too_fast(&app, user.id) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Slow down a little: a few seconds between lines.".into()));
    }
    let text = crate::words::words(&app.data).mask(&text);
    let line = add_line(&app, id, user.id, &text);
    Ok(Json(json!({ "line": line })))
}

#[derive(Deserialize)]
struct Create {
    names: Vec<String>,
    #[serde(default)]
    name: String,
}

async fn create(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Create>) -> Res {
    let user = auth(&app, &headers)?;
    muted(&app, user.id)?;
    let (room, others) = {
        let db = app.db.lock().unwrap();
        let c = &db.conn;
        let mut others: Vec<(i64, String)> = Vec::new();
        for n in b.names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()).take(MEMBERS_MAX as usize + 1) {
            let u = db.user_id(n).ok_or_else(|| not_found(format!("No player is named {}.", clean(n, 30))))?;
            if u.id == user.id || others.iter().any(|x| x.0 == u.id) {
                continue;
            }
            if blocks(c, u.id, user.id) {
                return Err(bad(format!("{} isn't taking chats from you.", u.name)));
            }
            if count(c, "SELECT COUNT(*) FROM chat_members WHERE user_id = ?1", params![u.id]) >= ROOMS_MAX {
                return Err(bad(format!("{} is in as many chats as there can be.", u.name)));
            }
            others.push((u.id, u.name));
        }
        if others.is_empty() {
            return Err(bad("Name at least one other player."));
        }
        if others.len() as i64 + 1 > MEMBERS_MAX {
            return Err(bad(format!("A chat holds {} players at most.", MEMBERS_MAX)));
        }
        if others.len() == 1 {
            if let Some(r) = pair_room(c, user.id, others[0].0) {
                return Ok(Json(json!({ "room": r, "existing": true })));
            }
        }
        if count(c, "SELECT COUNT(*) FROM chat_members WHERE user_id = ?1", params![user.id]) >= ROOMS_MAX {
            return Err(bad(format!("You're in {} chats: leave one first.", ROOMS_MAX)));
        }
        if count(c, "SELECT COUNT(*) FROM chat_rooms WHERE created_by = ?1 AND created > ?2", params![user.id, now() - 3600]) >= ROOMS_PER_HOUR {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, format!("That's {} new chats this hour: try again a little later.", ROOMS_PER_HOUR)));
        }
        let name = crate::words::words(&app.data).mask(&clean(&b.name, 40));
        let (t, from) = (now(), seq(c));
        c.execute("INSERT INTO chat_rooms (name, created_by, created) VALUES (?1, ?2, ?3)", params![name, user.id, t]).map_err(|e| bad(e.to_string()))?;
        let room = c.last_insert_rowid();
        for id in std::iter::once(user.id).chain(others.iter().map(|x| x.0)) {
            let _ = c.execute("INSERT OR IGNORE INTO chat_members (room_id, user_id, joined, from_id) VALUES (?1, ?2, ?3, ?4)", params![room, id, t, from]);
        }
        (room, others)
    };
    add_line(&app, room, 0, &format!("{} started this chat with {}", user.name, names(&others)));
    println!("sc64-server: {} started chat {} with {} other(s)", user.name, room, others.len());
    Ok(Json(json!({ "room": room, "existing": false })))
}

#[derive(Deserialize)]
struct Invite {
    name: String,
}

async fn invite(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<Invite>) -> Res {
    let user = auth(&app, &headers)?;
    if is_public(id) {
        return Err(bad("Everyone is in the Reforged chat already."));
    }
    muted(&app, user.id)?;
    let who = {
        let db = app.db.lock().unwrap();
        let c = &db.conn;
        if !is_member(c, id, user.id) {
            return Err(not_in());
        }
        let u = db.user_id(b.name.trim()).ok_or_else(|| not_found("No player has that name."))?;
        if is_member(c, id, u.id) {
            return Err(bad(format!("{} is in this chat already.", u.name)));
        }
        if blocks(c, u.id, user.id) {
            return Err(bad(format!("{} isn't taking chats from you.", u.name)));
        }
        if count(c, "SELECT COUNT(*) FROM chat_members WHERE room_id = ?1", params![id]) >= MEMBERS_MAX {
            return Err(bad(format!("A chat holds {} players at most.", MEMBERS_MAX)));
        }
        if count(c, "SELECT COUNT(*) FROM chat_members WHERE user_id = ?1", params![u.id]) >= ROOMS_MAX {
            return Err(bad(format!("{} is in as many chats as there can be.", u.name)));
        }
        let _ = c.execute("INSERT INTO chat_members (room_id, user_id, joined, from_id) VALUES (?1, ?2, ?3, ?4)", params![id, u.id, now(), seq(c)]);
        u
    };
    add_line(&app, id, 0, &format!("{} brought {} into the chat", user.name, who.name));
    Ok(Json(json!({ "ok": true, "name": who.name })))
}

async fn leave(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Res {
    let user = auth(&app, &headers)?;
    if is_public(id) {
        return Err(bad("The Reforged chat is everyone's: it can't be left."));
    }
    let left = {
        let db = app.db.lock().unwrap();
        let c = &db.conn;
        if c.execute("DELETE FROM chat_members WHERE room_id = ?1 AND user_id = ?2", params![id, user.id]).unwrap_or(0) == 0 {
            return Err(not_in());
        }
        let left = count(c, "SELECT COUNT(*) FROM chat_members WHERE room_id = ?1", params![id]);
        if left == 0 {
            let _ = c.execute("DELETE FROM chat_messages WHERE room_id = ?1", params![id]);
            let _ = c.execute("DELETE FROM chat_rooms WHERE id = ?1", params![id]);
        }
        left
    };
    if left > 0 {
        add_line(&app, id, 0, &format!("{} left the chat", user.name));
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct Read {
    to: i64,
}

async fn read(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<Read>) -> Res {
    let user = auth(&app, &headers)?;
    let _ = app.db.lock().unwrap().conn.execute("UPDATE chat_members SET read_to = MAX(read_to, ?3) WHERE room_id = ?1 AND user_id = ?2", params![id, user.id, b.to]);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct Block {
    name: String,
    #[serde(default = "yes")]
    block: bool,
}

fn yes() -> bool {
    true
}

async fn block(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Block>) -> Res {
    let user = auth(&app, &headers)?;
    let db = app.db.lock().unwrap();
    let c = &db.conn;
    let u = db.user_id(b.name.trim()).ok_or_else(|| not_found("No player has that name."))?;
    if u.id == user.id {
        return Err(bad("That's you."));
    }
    if b.block {
        if count(c, "SELECT COUNT(*) FROM chat_blocks WHERE user_id = ?1", params![user.id]) >= BLOCKS_MAX {
            return Err(bad("That's as many players as the list blocks."));
        }
        let _ = c.execute("INSERT OR IGNORE INTO chat_blocks (user_id, blocked_id, created) VALUES (?1, ?2, ?3)", params![user.id, u.id, now()]);
    } else {
        let _ = c.execute("DELETE FROM chat_blocks WHERE user_id = ?1 AND blocked_id = ?2", params![user.id, u.id]);
    }
    Ok(Json(json!({ "ok": true, "name": u.name, "blocked": b.block })))
}
