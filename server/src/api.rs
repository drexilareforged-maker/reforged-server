// The HTTPS API the launchers use (JSON; a token from sign-in in "Authorization: Bearer <token>"):
//   GET  /api/v1/info                       the server's name, its relay port, whether sign-up needs an invite
//   POST /api/v1/signup   {invite, name, password}       -> {token, user}
//   POST /api/v1/signin   {name, password}               -> {token, user}
//   POST /api/v1/signout
//   POST /api/v1/me/name  {name, password}               -> {user, name_from}   (0.9.8) a new name, once in 30 days
//   GET  /api/v1/me                                      -> {user, lobby, name_from: when the name may change again, 0 now}
//   GET  /api/v1/lobbies                                 the lobby list: open lobbies only
//   GET  /api/v1/lobbies/{id}/view                       (0.7.1) one open lobby's starts, options and mods, before joining
//   POST /api/v1/lobbies  {name, map, locked, max_players, version}   -> {lobby (with its code), ticket}
//        with mode 2 (a launcher's lobby, task E): also {mode: 2, setup: the host's Skirmish setup, faction}
//   POST /api/v1/lobbies/join   {id} or {code}, and {client: 2, version, faction} from a launcher of mode 2
//                                                        -> {lobby, ticket}
//   POST /api/v1/lobbies/{id}/leave
//   POST /api/v1/lobbies/{id}/launched                   (the host) the game started: off the list, nobody more joins
//   A launcher's lobby (mode 2; lobby.rs, setup.rs):
//   POST /api/v1/lobbies/{id}/setup   a change          (the host) the map, options, mods, a start, a swap
//   POST /api/v1/lobbies/{id}/me      a change          a member's own start, faction, team, colour; {ready: bool}
//   POST /api/v1/lobbies/{id}/chat    {text}
//   POST /api/v1/lobbies/{id}/launch  {rev}             (the host) every member's launcher starts its game
//   POST /api/v1/lobbies/{id}/cancel  {why}             a member's game can't start the battle: back to the lobby
//   POST /api/v1/lobbies/{id}/kick    {user, reason?}   (the host; U1: the reason told to the one sent away)
//   POST /api/v1/lobbies/{id}/vote    {start: bool}, {map: bool} (0.9.9) or {out: user, on: bool}   (0.9.3) in a lobby that starts by itself (auto.rs)
//   A saved online game resumed (task F): POST /api/v1/lobbies with {mode: 2, resume: {name, sha256, bytes, map, seats,
//   ...}}; then
//   POST /api/v1/lobbies/{id}/save    the save's bytes  (the host) its SHA-256 must be the resume's
//   GET  /api/v1/lobbies/{id}/save                      (a member) the save, fetched before the launch
//   GET  /api/v1/lobbies/{id}/events?after=N&wait=S      the events after N, waiting up to S seconds (at most 25) for one
//   GET  /api/v1/replays?limit=N                         the vault's newest replays
//        (0.8.1) &scope=online&offset=N&since=T&until=T   the online games' replays: the caller's own and the public ones
//   GET  /api/v1/replays/{id}/about                      (0.9.4) what its file says: options, mods, armies
//   GET/PUT /api/v1/me/settings {share_replays, country, avatar, emblem}  (0.8.1) the account's choice to share its online games' replays;
//                                                        (0.9.4) the flag it shows: two letters, "" none, null not said yet
//        and live watching with every signed-in player (on by default)
//   POST /api/v1/replays?title=..&map=..&players=..      a replay file as the body (an FA replay, 32 MB at most);
//        or ?game=<a lobby's game id>                    an online game's, from one of its players: one kept a game
//   GET  /api/v1/replays/{id}/file
//   GET  /api/v1/updates                                 the newest launcher and game build (<data>/files/manifest.json)
//   (0.8.0) /api/v1/survival/*: the Reforged Survival mode's weekly seed, results and boards (src/survival.rs)
//   /api/v1/campaign/*: the boards for campaign missions by time (src/campaign.rs)
//   GET  /files/{name}                                   a file the manifest names (<data>/files/<name>); (0.7.3) each
//        download counted per file per day, nothing else (downloads.rs)
// (0.7.3) /api/v1/status, /api/v1/updates, /api/v1/reports (problems.rs) and /files/* are also reached through
// https://reforgedalliance.com: Caddy on this machine passes them on from 127.0.0.1 with X-Forwarded-For; client_ip below
// is the address every limit counts.
use crate::db::{hex, valid_name, User};
use crate::lobby::NewLobby;
use crate::App;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const MAX_REPLAY: usize = 32 * 1024 * 1024;
pub const REPLAYS_PER_DAY: i64 = 50;

pub struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

pub fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

pub type Res = Result<Json<Value>, ApiError>;

pub fn router(app: Arc<App>) -> Router {
    let r = Router::new()
        .route("/api/v1/info", get(info))
        // (relay3) the launchers' route check: a fixed answer of PROBE_BYTES
        .route("/api/v1/probe", get(probe))
        .route("/api/v1/signup", post(signup))
        .route("/api/v1/signin", post(signin))
        .route("/api/v1/signout", post(signout))
        .route("/api/v1/me", get(me))
        .route("/api/v1/me/name", post(change_name))
        .route("/api/v1/lobbies", get(list).post(create))
        .route("/api/v1/lobbies/join", post(join))
        .route("/api/v1/lobbies/{id}/leave", post(leave))
        .route("/api/v1/lobbies/{id}/rejoin", post(rejoin))
        .route("/api/v1/rejoin", get(rejoinable))
        .route("/api/v1/lobbies/{id}/launched", post(launched))
        .route("/api/v1/lobbies/{id}/setup", post(setup_change))
        .route("/api/v1/lobbies/{id}/me", post(member_change))
        .route("/api/v1/lobbies/{id}/chat", post(chat))
        .route("/api/v1/lobbies/{id}/launch", post(launch))
        .route("/api/v1/lobbies/{id}/draw", post(draw))
        .route("/api/v1/lobbies/{id}/cancel", post(cancel))
        .route("/api/v1/lobbies/{id}/kick", post(kick))
        .route("/api/v1/lobbies/{id}/vote", post(vote))
        .route("/api/v1/lobbies/{id}/save", get(lobby_save).post(lobby_save_upload))
        .route("/api/v1/lobbies/{id}/events", get(events))
        .route("/api/v1/lobbies/{id}/relay", get(game_relay))
        .route("/api/v1/relay/sync", post(relay_sync))
        .route("/api/v1/lobbies/{id}/view", get(lobby_view))
        .route("/api/v1/replays", get(replays).post(upload_replay))
        .route("/api/v1/replays/{id}/file", get(replay_file))
        .route("/api/v1/replays/{id}/about", get(replay_about))
        .route("/api/v1/me/settings", get(my_settings).put(set_my_settings).post(set_my_settings))
        .route("/api/v1/updates", get(updates))
        .route("/files/{name}", get(file));
    crate::campaign::routes(crate::survival::routes(crate::community::routes(crate::downloads::routes(crate::problems::routes(crate::chat::routes(crate::social::routes(crate::more::routes(r))))))))
        .layer(DefaultBodyLimit::max(MAX_REPLAY + 4096))
        .with_state(app)
}

pub fn token_of(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    v.strip_prefix("Bearer ").map(|t| t.trim().to_string())
}

pub fn auth(app: &App, headers: &HeaderMap) -> Result<User, ApiError> {
    let token = token_of(headers).ok_or_else(|| ApiError(StatusCode::UNAUTHORIZED, "Sign in first.".into()))?;
    let user = app.db.lock().unwrap().user_by_token(&token).ok_or_else(|| ApiError(StatusCode::UNAUTHORIZED, "Your sign-in has expired: sign in again.".into()))?;
    crate::more::heard_from(app, user.id);
    Ok(user)
}

/// (0.7.3) The address a request comes from, for the limits: the connection's own, or for a connection from 127.0.0.1
/// (Caddy on this machine, the second route through https://reforgedalliance.com) the address Caddy put in
/// X-Forwarded-For. The header is ignored from any other connection, so nobody names their own address.
pub fn client_ip(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    forwarded_for(peer, headers).unwrap_or_else(|| canonical(peer.ip()))
}

/// For a connection from 127.0.0.1 only: the last address in its last X-Forwarded-For header (the one the proxy itself
/// added; anything a player sent ahead of it is further left). None from anywhere else, or without a readable address.
pub fn forwarded_for(peer: SocketAddr, headers: &HeaderMap) -> Option<IpAddr> {
    if canonical(peer.ip()) != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return None;
    }
    let last = headers.get_all("x-forwarded-for").iter().last()?.to_str().ok()?;
    last.rsplit(',').next()?.trim().parse::<IpAddr>().ok().map(canonical)
}

/// An IPv4 address written as IPv6 (::ffff:a.b.c.d) as itself
pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// The key a limit counts under: an IPv4 address, or an IPv6 address's /64 (one home's network)
pub fn ip_key(ip: IpAddr) -> String {
    match canonical(ip) {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
    }
}

/// Sign-in and sign-up tries per address: 20 in 10 minutes.
pub fn too_many_tries(app: &App, ip: IpAddr) -> bool {
    let mut tries = app.tries.lock().unwrap();
    let now = Instant::now();
    tries.retain(|_, v: &mut Vec<Instant>| {
        v.retain(|t| now.duration_since(*t) < Duration::from_secs(600));
        !v.is_empty()
    });
    let v = tries.entry(ip_key(ip)).or_default();
    v.push(now);
    v.len() > 20
}

/// (relay3) The size of /api/v1/probe's answer. A launcher checks its route to this server with it at its start: more than the
/// 16 to 20 KB after which some networks stall a connection to a foreign server they throttle (the TLS handshake and a small
/// answer pass, a bigger one never ends), so that a route stalled that way is found in seconds and a mirror is tried.
pub const PROBE_BYTES: usize = 32 * 1024;

async fn probe() -> impl axum::response::IntoResponse {
    ([(header::CONTENT_TYPE, "application/octet-stream"), (header::CACHE_CONTROL, "no-store")], vec![0u8; PROBE_BYTES])
}

async fn info(State(app): State<Arc<App>>) -> Res {
    Ok(Json(json!({ "server": "SupCom 64", "version": env!("CARGO_PKG_VERSION"), "relay_port": app.relay_port, "invite_only": !crate::safety::open_signup(&app.data),
                    "notice": crate::more::notice_json(&app), "live_delay": app.live.lock().unwrap().delay.as_secs(),
                    "relay_proto": crate::remote::PROTO, "relays": app.remote.lock().unwrap().public(Instant::now()) })))
}

// (0.9.0) What this member's launcher needs for its game's traffic: which relay (a remote one's address and this member's ticket
// there; none: the main relay), whether the traffic is sealed, and the keys it seals what it sends and opens what it gets
// with. Over HTTPS to a member only. An older launcher never asks, and an older server has no such route (the launcher then
// uses the main relay and the plain format, as before).
async fn game_relay(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>) -> Res {
    let user = auth(&app, &headers)?;
    let l = app.lobbies.lock().unwrap();
    let lobby = l.map.get(&id).filter(|l| !l.closed).ok_or_else(|| bad("That lobby has closed."))?;
    if lobby.member(user.id).is_none() {
        return Err(ApiError(StatusCode::FORBIDDEN, "You aren't in that lobby.".into()));
    }
    let addr = lobby.game_relay.as_ref().and_then(|g| g.remote.as_ref()).and_then(|r| app.remote.lock().unwrap().conf.relays.iter().find(|x| &x.id == r).map(|x| x.addr.clone()));
    let doc = match &lobby.game_relay {
        Some(g) => g.doc(user.id, &lobby.game, addr.as_deref()),
        None => json!({ "proto": crate::remote::PROTO, "game": lobby.game, "sealed": false, "relay": null }),
    };
    Ok(Json(doc))
}

// (0.9.0) A remote relay's poll (src/remote.rs): headers X-Relay-Id, X-Relay-Time (unix seconds) and X-Relay-Mac (HMAC-SHA256
// over the label, id, time and body, hex); body { "have": "<hash of the list it holds>", "stats": {..} }. Answer: { "time",
// "same": true } when the relay holds the current list, else { "time", "have": hash, "tickets": [[ticket hex, lobby, member]] }.
async fn relay_sync(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Res {
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let (id, mac) = (h("x-relay-id"), h("x-relay-mac"));
    let time: i64 = h("x-relay-time").parse().unwrap_or(0);
    let (unix, now) = (crate::db::now(), Instant::now());
    if let Err(e) = app.remote.lock().unwrap().check_sync(&id, time, &mac, &body, unix, now) {
        return Err(ApiError(StatusCode::UNAUTHORIZED, e.message().into()));
    }
    let b: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (list, hash) = crate::remote::tickets_for(&app.lobbies.lock().unwrap(), &id);
    {
        // (the lobbies' view of which relays are up is brought up to date at once, not at the next beat)
        let mut r = app.remote.lock().unwrap();
        r.note_sync(&id, b["have"].as_str().unwrap_or("").to_string(), b["stats"].clone(), now);
        let policy = r.policy(now);
        drop(r);
        app.lobbies.lock().unwrap().policy = policy;
    }
    if b["have"].as_str() == Some(hash.as_str()) {
        return Ok(Json(json!({ "time": unix, "same": true })));
    }
    let tickets: Vec<Value> = list.iter().map(|(t, l, u)| json!([crate::db::hex(t), l, u])).collect();
    Ok(Json(json!({ "time": unix, "have": hash, "tickets": tickets })))
}

#[derive(Deserialize)]
struct SignUp {
    #[serde(default)]
    invite: String,
    name: String,
    password: String,
}

async fn signup(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(b): Json<SignUp>) -> Res {
    let ip = client_ip(peer, &headers);
    if too_many_tries(&app, ip) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many tries: wait a few minutes.".into()));
    }
    let name = b.name.trim().to_string();
    if !valid_name(&name) {
        return Err(bad("A name is 3 to 20 letters, digits, _ or -."));
    }
    crate::safety::name_allowed(&app.data, &name).map_err(bad)?;
    if b.password.len() < 8 || b.password.len() > 200 {
        return Err(bad("A password is 8 characters at least."));
    }
    let password = b.password.clone();
    let hash = tokio::task::spawn_blocking(move || crate::hash_password(&password)).await.map_err(|e| bad(e.to_string()))?;
    // (0.6.0) open sign-up (<data>/open_signup): no invite needed, at most SIGNUPS_PER_DAY accounts an address a day
    let open = crate::safety::open_signup(&app.data);
    let ipkey = ip_key(ip);
    if open && b.invite.trim().is_empty() && !crate::safety::signup_allowed(&mut app.signups.lock().unwrap(), &ipkey) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many new accounts from here today: try again tomorrow.".into()));
    }
    if !open && b.invite.trim().is_empty() {
        return Err(bad("Sign-up needs an invite code from a friend for now."));
    }
    let invite = if open && b.invite.trim().is_empty() { None } else { Some(b.invite.as_str()) };
    let user = app.db.lock().unwrap().signup(invite, &name, &hash).map_err(bad)?;
    if invite.is_none() {
        crate::safety::signup_made(&mut app.signups.lock().unwrap(), &ipkey);
    }
    let token = app.db.lock().unwrap().new_token(user.id);
    println!("sc64-server: new account {} ({})", user.name, user.id);
    Ok(Json(json!({ "token": token, "user": user })))
}

#[derive(Deserialize)]
struct SignIn {
    name: String,
    password: String,
}

async fn signin(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(b): Json<SignIn>) -> Res {
    if too_many_tries(&app, client_ip(peer, &headers)) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many tries: wait a few minutes.".into()));
    }
    // (0.9.8) a name its account gave up signs nobody in; who knows the password is told the name it has now
    let (found, renamed) = {
        let db = app.db.lock().unwrap();
        match db.user_by_name(b.name.trim()) {
            Some(f) => (Some(f), false),
            None => (db.user_id(b.name.trim()).and_then(|u| db.user_by_name(&u.name)), true),
        }
    };
    let wrong = || ApiError(StatusCode::UNAUTHORIZED, "That name and password don't match.".into());
    let Some((user, hash, banned_why)) = found else {
        // (the same time as a real check, so a wrong name isn't told apart by its answer's speed)
        let _ = tokio::task::spawn_blocking(|| crate::hash_password("not a password")).await;
        return Err(wrong());
    };
    let password = b.password.clone();
    let ok = tokio::task::spawn_blocking(move || crate::verify_password(&password, &hash)).await.unwrap_or(false);
    if !ok {
        return Err(wrong());
    }
    if renamed {
        return Err(ApiError(StatusCode::FORBIDDEN, format!("This account's name was changed: it is {} now. Sign in with that name.", user.name)));
    }
    if let Some(why) = banned_why {
        return Err(ApiError(StatusCode::FORBIDDEN, why));
    }
    let token = app.db.lock().unwrap().new_token(user.id);
    Ok(Json(json!({ "token": token, "user": user })))
}

async fn signout(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    if let Some(t) = token_of(&headers) {
        app.db.lock().unwrap().drop_token(&t);
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct NameChange {
    name: String,
    password: String,
}

// (0.9.8, TODO 293) A signed-in account's new name. Not while other players' games or lobbies hold the one it has.
async fn change_name(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, Json(b): Json<NameChange>) -> Res {
    let user = auth(&app, &headers)?;
    if too_many_tries(&app, client_ip(peer, &headers)) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many tries: wait a few minutes.".into()));
    }
    let hash = app.db.lock().unwrap().password_hash(user.id).unwrap_or_default();
    if !tokio::task::spawn_blocking(move || crate::verify_password(&b.password, &hash)).await.unwrap_or(false) {
        return Err(ApiError(StatusCode::UNAUTHORIZED, "That isn't your password now.".into()));
    }
    let name = b.name.trim();
    if !valid_name(name) {
        return Err(bad("A name is 3 to 20 letters, digits, _ or -."));
    }
    crate::safety::name_allowed(&app.data, name).map_err(bad)?;
    if app.queue.lock().unwrap().list.iter().any(|q| q.user.id == user.id && q.matched.is_none()) {
        return Err(bad("Leave the 1v1 queue first, then change your name."));
    }
    {
        let l = app.lobbies.lock().unwrap();
        if let Some(x) = l.lobby_of(user.id).and_then(|id| l.map.get(&id)) {
            return Err(bad(if x.in_game || x.starting { "You're in a game: change your name after it." } else { "Leave your lobby first, then change your name." }));
        }
        if !l.rejoinable(user.id).is_empty() {
            return Err(bad("Your battle is still under way and you can go back into it: change your name after it."));
        }
    }
    let (new, from) = {
        let mut db = app.db.lock().unwrap();
        let new = db.rename(user.id, name).map_err(bad)?;
        (new, db.name_from(user.id))
    };
    println!("sc64-server: {} is called {} now ({})", user.name, new.name, new.id);
    Ok(Json(json!({ "user": new, "name_from": from })))
}

async fn me(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    let mut lobby = {
        let l = app.lobbies.lock().unwrap();
        l.lobby_of(user.id).and_then(|id| l.map.get(&id)).map(|l| l.detail()).unwrap_or(Value::Null)
    };
    crate::more::rate_lobby(&app, &mut lobby);
    let (admin, muted, rating, name_from) = {
        let db = app.db.lock().unwrap();
        (db.is_admin(user.id), db.muted_until(user.id), db.rating(user.id), db.name_from(user.id))
    };
    Ok(Json(json!({ "user": user, "lobby": lobby, "admin": admin, "muted_until": muted, "rating": rating.0.shown(), "rated": rating.1, "name_from": name_from,
                    "avatar": app.db.lock().unwrap().look(user.id).0, "notice": crate::more::notice_json(&app) })))
}

async fn list(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    // (0.9.3: the lobbies that start by themselves only for a launcher that asks for them, `auto=1`: one before 0.23.13 doesn't know them)
    let auto = q.get("auto").map_or(false, |v| v == "1");
    let mut seated = app.lobbies.lock().unwrap().list_seated();
    // (0.9.9: and the campaign missions' lobbies likewise, `campaign=1`; mission.rs)
    let campaign = q.get("campaign").map_or(false, |v| v == "1");
    seated.retain(|(v, _)| (auto || v["auto"] != true) && (campaign || v["campaign"] != true));
    let (mut list, seats): (Vec<Value>, Vec<Vec<i64>>) = seated.into_iter().unzip();
    crate::more::rate_list(&app, &mut list);
    // (0.7.1) the average rating of the players in its starts, for the list's cards and its sort
    crate::more::rate_average(&app, &mut list, &seats);
    // (0.5.0: a friend's lobby marked, and first)
    let friends: std::collections::HashSet<String> = app.db.lock().unwrap().friends(user.id).into_iter().map(|f| f.1.to_ascii_lowercase()).collect();
    for x in list.iter_mut() {
        let f = x["host"].as_str().map_or(false, |h| friends.contains(&h.to_ascii_lowercase()));
        x["friend"] = json!(f);
    }
    list.sort_by_key(|x| x["friend"] != true);
    // ("campaign": this server has such lobbies; an older one doesn't say it, and a launcher then offers none. TODO 340: likewise
    // "campaign_each": their host may choose an army each and a higher unit limit)
    Ok(Json(json!({ "lobbies": list, "campaign": true, "campaign_each": true })))
}

// (0.7.1) One open lobby as the launcher's games list shows it before joining (lobby.rs Lobby::view): each player's rating
// added, and whether the asker's friends are in it
async fn lobby_view(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>) -> Res {
    let user = auth(&app, &headers)?;
    let (mut v, seats) = app.lobbies.lock().unwrap().view_of(id, user.id).map_err(|e| ApiError(StatusCode::NOT_FOUND, e))?;
    let friends: std::collections::HashSet<String> = app.db.lock().unwrap().friends(user.id).into_iter().map(|f| f.1.to_ascii_lowercase()).collect();
    {
        let db = app.db.lock().unwrap();
        if let Some(slots) = v.get_mut("slots").and_then(Value::as_array_mut) {
            for x in slots {
                if let Some(u) = x["user"].as_i64() {
                    let (r, rated) = db.rating(u);
                    x["rating"] = json!(r.shown());
                    x["rated"] = json!(rated);
                    if let Some(c) = db.country(u).filter(|c| !c.is_empty()) {
                        x["country"] = json!(c);
                    }
                    db.put_look(u, x);
                }
                let f = x["name"].as_str().map_or(false, |n| friends.contains(&n.to_ascii_lowercase()));
                x["friend"] = json!(f);
            }
        }
        if let Some(h) = v["host"].as_str().and_then(|h| db.user_id(h)) {
            let (r, rated) = db.rating(h.id);
            v["host_rating"] = json!(r.shown());
            v["host_rated"] = json!(rated);
        }
    }
    let mut one = [v];
    crate::more::rate_average(&app, &mut one, &[seats]);
    let [v] = one;
    Ok(Json(json!({ "lobby": v })))
}

#[derive(Deserialize)]
struct Create {
    name: String,
    map: String,
    #[serde(default)]
    locked: bool,
    #[serde(default = "eight")]
    max_players: u32,
    #[serde(default)]
    version: String,
    #[serde(default)]
    mode: u32,
    #[serde(default)]
    setup: Option<Value>,
    #[serde(default = "uef")]
    faction: u32,
    #[serde(default)]
    resume: Option<Value>,
    /// (0.9.9, TODO 265) a campaign mission's lobby (mission.rs), and the launcher's version, as in Join
    #[serde(default)]
    campaign: bool,
    #[serde(default)]
    launcher: String,
}

fn eight() -> u32 {
    8
}

fn uef() -> u32 {
    1
}

pub fn clean(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect::<String>().trim().to_string()
}

async fn create(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Create>) -> Res {
    let user = auth(&app, &headers)?;
    let name = crate::words::words(&app.data).mask(&clean(&b.name, 40));
    let name = if name.is_empty() { format!("{}'s game", user.name) } else { name };
    let map = clean(&b.map, 100);
    if b.mode == crate::lobby::MODE_LAUNCHER && !crate::setup::valid_map(&map) {
        return Err(bad("Pick a map first."));
    }
    // (the host's Skirmish setup, as a launcher sends it: 64 KB at most)
    if b.setup.as_ref().map_or(false, |s| serde_json::to_string(s).map(|t| t.len()).unwrap_or(usize::MAX) > 64 * 1024) {
        return Err(bad("That setup is too large."));
    }
    // (a saved game to resume: its seats checked here, so that the lobby is made only from one that checks out)
    if let Some(r) = &b.resume {
        if b.mode != crate::lobby::MODE_LAUNCHER || serde_json::to_string(r).map(|t| t.len()).unwrap_or(usize::MAX) > 64 * 1024 {
            return Err(bad("That saved game can't be resumed here."));
        }
        let sha = r.get("sha256").and_then(Value::as_str).unwrap_or("");
        if sha.len() != 64 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(bad("The saved game has no SHA-256."));
        }
        crate::setup::Setup::resumed(user.id, r).map_err(bad)?;
    }
    let new = NewLobby { name, map, locked: b.locked, max_players: b.max_players, version: clean(&b.version, 80), mode: b.mode, setup: b.setup, faction: b.faction,
                         resume: b.resume };
    let mut l = app.lobbies.lock().unwrap();
    let (id, ticket) = if b.campaign && new.resume.is_none() { l.create_mission(user.clone(), new).map_err(bad)? } else { l.create(user.clone(), new) };
    said_launcher(&mut l, id, user.id, &b.launcher);
    let lobby = l.map.get(&id).unwrap();
    println!("sc64-server: {} hosts lobby {} ({}{}{})", user.name, id, if lobby.locked { "locked, code " } else { "open" }, if lobby.locked { lobby.code.as_str() } else { "" },
             if lobby.mode == crate::lobby::MODE_LAUNCHER { ", the launcher's lobby" } else { "" });
    let mut detail = lobby.detail();
    drop(l);
    crate::more::rate_lobby(&app, &mut detail);
    Ok(Json(json!({ "lobby": detail, "ticket": hex(&ticket), "you": user })))
}

#[derive(Deserialize)]
struct Join {
    id: Option<u64>,
    code: Option<String>,
    #[serde(default)]
    client: u32,
    #[serde(default)]
    version: String,
    #[serde(default = "uef")]
    faction: u32,
    /// (0.9.9) the launcher's version: a campaign mission's lobby takes only one that knows it
    #[serde(default)]
    launcher: String,
}

// (0.9.9) A launcher that names its version when it comes in is known at once, not only with its first "stats"
fn said_launcher(l: &mut crate::lobby::Lobbies, id: u64, user: i64, launcher: &str) {
    if let Some(m) = l.map.get_mut(&id).and_then(|l| l.members.iter_mut().find(|m| m.user.id == user)).filter(|_| !launcher.is_empty()) {
        m.launcher = crate::launchlog::word(launcher);
    }
}

async fn join(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<Join>) -> Res {
    let user = auth(&app, &headers)?;
    let mut l = app.lobbies.lock().unwrap();
    let id = l.find(b.id, b.code.as_deref()).map_err(bad)?;
    let client = if b.client == crate::lobby::MODE_LAUNCHER { crate::lobby::MODE_LAUNCHER } else { crate::lobby::MODE_GAME };
    if l.map.get(&id).map_or(false, |l| l.campaign()) && !crate::mission::knows(&b.launcher) {
        return Err(bad(crate::mission::OLD_LAUNCHER));
    }
    let ticket = l.join(id, user.clone(), client, &clean(&b.version, 80), b.faction).map_err(bad)?;
    said_launcher(&mut l, id, user.id, &b.launcher);
    let mut detail = l.map.get(&id).unwrap().detail();
    drop(l);
    crate::more::rate_lobby(&app, &mut detail);
    Ok(Json(json!({ "lobby": detail, "ticket": hex(&ticket), "you": user })))
}

// (0.5.0) Coming back into a battle under way: the ones this player may come back to, and coming back
async fn rejoinable(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    let list = app.lobbies.lock().unwrap().rejoinable(user.id);
    Ok(Json(json!({ "battles": list })))
}

#[derive(Deserialize)]
struct Rejoin {
    #[serde(default)]
    version: String,
    /// (0.9.0) the sealed relay format's version, from a launcher that speaks it
    #[serde(default)]
    relay_proto: u64,
    /// (0.9.9) the launcher's version: a battle with cheats needs one that knows them
    #[serde(default)]
    launcher: String,
}

async fn rejoin(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(b): Json<Rejoin>) -> Res {
    let user = auth(&app, &headers)?;
    let mut l = app.lobbies.lock().unwrap();
    let (ticket, game) = l.rejoin(id, user.clone(), &clean(&b.version, 80), b.relay_proto, &crate::launchlog::word(&b.launcher)).map_err(bad)?;
    let mut detail = l.map.get(&id).unwrap().detail();
    drop(l);
    crate::more::rate_lobby(&app, &mut detail);
    println!("sc64-server: {} rejoins the battle of lobby {}", user.name, id);
    Ok(Json(json!({ "lobby": detail, "ticket": hex(&ticket), "you": user, "game": game })))
}

// The launcher's lobby (mode 2): each answers with the lobby as its members see it now

fn lobby_now(app: &App, id: u64) -> Value {
    let mut v = app.lobbies.lock().unwrap().map.get(&id).map(|l| l.detail()).unwrap_or(Value::Null);
    crate::more::rate_lobby(app, &mut v);
    v
}

async fn setup_change(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(op): Json<Value>) -> Res {
    let user = auth(&app, &headers)?;
    app.lobbies.lock().unwrap().host_change(id, user.id, &op).map_err(bad)?;
    Ok(Json(json!({ "lobby": lobby_now(&app, id) })))
}

async fn member_change(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(op): Json<Value>) -> Res {
    let user = auth(&app, &headers)?;
    app.lobbies.lock().unwrap().member_change(id, user.id, &op).map_err(bad)?;
    Ok(Json(json!({ "lobby": lobby_now(&app, id) })))
}

#[derive(Deserialize)]
struct Chat {
    text: String,
}

async fn chat(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(b): Json<Chat>) -> Res {
    let user = auth(&app, &headers)?;
    let muted = app.db.lock().unwrap().muted_until(user.id);
    if muted > crate::db::now() {
        let hours = ((muted - crate::db::now()) as f64 / 3600.0).ceil() as i64;
        return Err(ApiError(StatusCode::FORBIDDEN, format!("You're muted for {} more hour{}: you can't chat until then.", hours, if hours == 1 { "" } else { "s" })));
    }
    let text = crate::words::words(&app.data).mask(&b.text);  // (0.7.0: the cuss filter)
    app.lobbies.lock().unwrap().chat(id, user.id, &text).map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct Launch {
    rev: u64,
}

async fn launch(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(b): Json<Launch>) -> Res {
    let user = auth(&app, &headers)?;
    app.lobbies.lock().unwrap().launch(id, user.id, b.rev).map_err(bad)?;
    println!("sc64-server: {} launches lobby {}", user.name, id);
    Ok(Json(json!({ "lobby": lobby_now(&app, id) })))
}

// (U3, 2026-12-11) The host's draw of the starts or the map, just before its Launch (lobby.rs draw): { rev, ...the draw }
async fn draw(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(op): Json<Value>) -> Res {
    let user = auth(&app, &headers)?;
    let rev = op.get("rev").and_then(Value::as_u64).ok_or_else(|| bad("Which setup?"))?;
    app.lobbies.lock().unwrap().draw(id, user.id, rev, &op).map_err(bad)?;
    Ok(Json(json!({ "lobby": lobby_now(&app, id) })))
}

#[derive(Deserialize)]
struct Cancel {
    #[serde(default)]
    why: String,
    /// (fix-online3) a launcher after 0.23.7 whose own game closed: why, how far it had come, its exit code and its
    /// seconds (launchlog.rs GameClosed; whatever isn't one of its words or a number is left out)
    #[serde(default)]
    reason: Value,
    #[serde(default)]
    stage: Value,
    #[serde(default)]
    exit: Value,
    #[serde(default)]
    ran: Value,
}

async fn cancel(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(b): Json<Cancel>) -> Res {
    let user = auth(&app, &headers)?;
    let closed = crate::launchlog::GameClosed::said(b.reason.as_str(), b.stage.as_str(), b.exit.as_i64(), b.ran.as_u64());
    app.lobbies.lock().unwrap().cancel(id, user.id, &b.why, closed).map_err(bad)?;
    Ok(Json(json!({ "lobby": lobby_now(&app, id) })))
}

#[derive(Deserialize)]
struct Kick {
    user: i64,
    /// (U1, 2026-12-11) the host's reason, told to the member sent away (none from a launcher before it)
    #[serde(default)]
    reason: String,
}

async fn kick(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(b): Json<Kick>) -> Res {
    let user = auth(&app, &headers)?;
    let reason = crate::words::words(&app.data).mask(&b.reason);  // (the cuss filter, as on the chat)
    app.lobbies.lock().unwrap().kick(id, user.id, b.user, &reason).map_err(bad)?;
    Ok(Json(json!({ "lobby": lobby_now(&app, id) })))
}

// (0.9.3) A vote in a lobby that starts by itself: begin with fewer players, or one of them out
async fn vote(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Json(op): Json<Value>) -> Res {
    let user = auth(&app, &headers)?;
    app.lobbies.lock().unwrap().vote(id, user.id, &op).map_err(bad)?;
    Ok(Json(json!({ "lobby": lobby_now(&app, id) })))
}

async fn leave(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>) -> Res {
    let user = auth(&app, &headers)?;
    app.lobbies.lock().unwrap().leave(id, user.id);
    Ok(Json(json!({ "ok": true })))
}

async fn launched(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>) -> Res {
    let user = auth(&app, &headers)?;
    {
        let mut l = app.lobbies.lock().unwrap();
        match l.map.get(&id) {
            Some(lobby) if lobby.host == user.id => l.launched(id),
            Some(_) => return Err(ApiError(StatusCode::FORBIDDEN, "Only the host starts the game.".into())),
            None => return Err(bad("That lobby has closed.")),
        }
    }
    crate::more::record_game_start(&app, id);
    Ok(Json(json!({ "ok": true })))
}

async fn events(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    let after: u64 = q.get("after").and_then(|s| s.parse().ok()).unwrap_or(0);
    let wait = q.get("wait").and_then(|s| s.parse::<u64>().ok()).unwrap_or(25).min(25);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait);
    loop {
        let mut rx = {
            let mut l = app.lobbies.lock().unwrap();
            l.seen(id, user.id);
            let Some(lobby) = l.map.get(&id) else {
                return Ok(Json(json!({ "events": [{ "seq": after + 1, "kind": "closed", "user": null }], "lobby": null, "closed": true })));
            };
            if lobby.member(user.id).is_none() && !lobby.closed {
                // (U1, 2026-12-11) one the host sent away is told so, with the host's reason; the words a launcher
                // before it looks for ("aren't in that lobby") stay first
                let why = match l.kicked_from(id, user.id) {
                    Some(r) if r == crate::auto::VOTED_OUT || r == crate::auto::NOT_READY => format!("You aren't in that lobby: {}", r),
                    Some(r) if r.is_empty() => "You aren't in that lobby: the host removed you.".to_string(),
                    Some(r) => format!("You aren't in that lobby: the host removed you. Their reason: {}", r),
                    None => "You aren't in that lobby.".to_string(),
                };
                return Err(ApiError(StatusCode::FORBIDDEN, why));
            }
            let new: Vec<_> = lobby.events.iter().filter(|e| e.seq > after).cloned().collect();
            if !new.is_empty() || tokio::time::Instant::now() >= deadline {
                let (mut detail, closed) = (lobby.detail(), lobby.closed);
                drop(l);
                crate::more::rate_lobby(&app, &mut detail);
                return Ok(Json(json!({ "events": new, "lobby": detail, "closed": closed })));
            }
            lobby.changed.subscribe()
        };
        let _ = tokio::time::timeout_at(deadline, rx.changed()).await;
    }
}

// A resumed game's saved game: the host's, kept with the lobby (memory only) while it lasts
async fn lobby_save_upload(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>, body: Bytes) -> Res {
    let user = auth(&app, &headers)?;
    if body.len() > MAX_REPLAY {
        return Err(bad("That saved game is too large."));
    }
    let sha = hex(&Sha256::digest(&body));
    let mut l = app.lobbies.lock().unwrap();
    let lobby = l.map.get_mut(&id).filter(|l| !l.closed).ok_or_else(|| bad("That lobby has closed."))?;
    if lobby.host != user.id {
        return Err(ApiError(StatusCode::FORBIDDEN, "Only the host sends the saved game.".into()));
    }
    let want = lobby.setup.as_ref().and_then(|s| s.resume.as_ref()).and_then(|r| r.get("sha256")).and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    if want.is_empty() {
        return Err(bad("This lobby resumes no saved game."));
    }
    if sha != want {
        return Err(bad("That isn't the saved game this lobby resumes."));
    }
    lobby.save_file = Some(Arc::new(body.to_vec()));
    let detail = lobby.detail();
    println!("sc64-server: {} sent lobby {}'s saved game ({} bytes)", user.name, id, body.len());
    Ok(Json(json!({ "lobby": detail })))
}

async fn lobby_save(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<u64>) -> Result<Response, ApiError> {
    let user = auth(&app, &headers)?;
    let bytes = {
        let l = app.lobbies.lock().unwrap();
        let lobby = l.map.get(&id).filter(|l| !l.closed).ok_or_else(|| bad("That lobby has closed."))?;
        if lobby.member(user.id).is_none() {
            return Err(ApiError(StatusCode::FORBIDDEN, "You aren't in that lobby.".into()));
        }
        lobby.save_file.clone().ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "The saved game hasn't reached the server yet.".into()))?
    };
    Ok(([(header::CONTENT_TYPE, "application/octet-stream".to_string())], Body::from(bytes.as_ref().clone())).into_response())
}

// (0.7.3) Only the replays the caller may see (their own online games', and the ones they put in); admins see all.
// (0.8.1) With `scope=online`: the online games' replays, the caller's own and the public ones (an online game's replay
// is public from its upload, or for the ones stored before 0.8.1 three days after that migration, unless a player seated
// in that game has turned sharing off); paged by `offset`, between `since` and `until` (unix seconds); "more" says there
// is another page. Without a scope: what it always was.
// Without a sign-in an empty list, not an error.
async fn replays(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    if token_of(&headers).is_none() {
        return Ok(Json(json!({ "replays": [] })));
    }
    let me = auth(&app, &headers)?;
    let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(50).clamp(1, 500);
    let s = |k: &str| clean(q.get(k).map(String::as_str).unwrap_or(""), 80);
    let num = |k: &str| q.get(k).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let days = num("days");
    let min = q.get("min_minutes").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
    let (qs, ps, ms) = (s("q"), s("player"), s("map"));
    let f = crate::records::ReplayFilter {
        q: &qs, player: &ps, map: &ms, days, min_minutes: min, limit: limit + 1, offset: num("offset").clamp(0, 1_000_000),
        online: q.get("scope").map_or(false, |v| v == "online"), since: num("since"), until: num("until"),
    };
    let db = app.db.lock().unwrap();
    let viewer = if db.is_admin(me.id) { None } else { Some(me.id) };
    let mut list = db.search_replays_page(viewer, &f, crate::db::now());
    let more = list.len() as i64 > limit;
    list.truncate(limit as usize);
    Ok(Json(json!({ "replays": list, "more": more })))
}

/// (0.8.1) Calls an account may make in ten minutes at most, counted under `key` (the sign-in limit's way)
pub fn too_many(app: &App, key: &str, most: usize) -> bool {
    let mut tries = app.tries.lock().unwrap();
    let now = Instant::now();
    tries.retain(|_, v: &mut Vec<Instant>| {
        v.retain(|t| now.duration_since(*t) < Duration::from_secs(600));
        !v.is_empty()
    });
    let v = tries.entry(key.to_string()).or_default();
    v.push(now);
    v.len() > most
}

// (0.8.1) The account's own settings: for now whether its online games' replays are shared with everyone (and watched
// live by everyone). On by default; off keeps them to the game's own players.
async fn my_settings(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    if too_many(&app, &format!("settings-get:{}", user.id), 120) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many tries: wait a few minutes.".into()));
    }
    let db = app.db.lock().unwrap();
    Ok(Json(settings_json(&db, user.id)))
}

/// (`emblems`: those the account has, for the page the player chooses one on; an older server names neither)
fn settings_json(db: &crate::db::Db, id: i64) -> Value {
    json!({ "share_replays": db.share_replays(id), "country": db.country(id), "avatar": db.look(id).0, "emblem": db.emblem_choice(id), "emblems": db.emblems(id) })
}

#[derive(Deserialize)]
struct MySettings {
    share_replays: Option<bool>,
    country: Option<String>,
    avatar: Option<String>,
    emblem: Option<String>,
}

async fn set_my_settings(State(app): State<Arc<App>>, headers: HeaderMap, Json(b): Json<MySettings>) -> Res {
    let user = auth(&app, &headers)?;
    if too_many(&app, &format!("settings-set:{}", user.id), 20) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many tries: wait a few minutes.".into()));
    }
    // (0.9.4: one or more; what is not named stays)
    if b.share_replays.is_none() && b.country.is_none() && b.avatar.is_none() && b.emblem.is_none() {
        return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "No setting named.".into()));
    }
    let db = app.db.lock().unwrap();
    if let Some(c) = &b.country {
        if !db.set_country(user.id, c) {
            return Err(bad("A country is two letters, or none."));
        }
    }
    if let Some(a) = &b.avatar {
        if !db.set_avatar(user.id, a) {
            return Err(bad("There is no such avatar."));
        }
    }
    if let Some(e) = &b.emblem {
        if !db.set_emblem(user.id, e) {
            return Err(bad("You don't have that emblem."));
        }
    }
    if let Some(on) = b.share_replays {
        db.set_share_replays(user.id, on);
    }
    Ok(Json(settings_json(&db, user.id)))
}

async fn upload_replay(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Res {
    let user = auth(&app, &headers)?;
    if body.len() > MAX_REPLAY {
        return Err(bad("That replay is too large."));
    }
    // (only Forged Alliance replays: they begin with the game's version line)
    if !body.windows(17).take(64).any(|w| w == b"Supreme Commander") {
        return Err(bad("That isn't a Forged Alliance replay."));
    }
    if app.db.lock().unwrap().replays_today(user.id) >= REPLAYS_PER_DAY {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "That's the day's limit of replays for your account.".into()));
    }
    let get = |k: &str, max: usize| clean(q.get(k).map(String::as_str).unwrap_or(""), max);
    let (mut title, mut map, mut players, mut game) = (get("title", 80), get("map", 80), get("players", 300), None);
    let mut seated: Vec<i64> = Vec::new();
    // An online game's replay (?game=<its id>): from a player who was in it when it started; its name, map and
    // players are the lobby's own, and the vault keeps one replay for the game.
    if let Some(g) = q.get("game").filter(|g| !g.is_empty()) {
        let l = app.lobbies.lock().unwrap();
        if let Some(lobby) = l.map.values().find(|l| &l.game == g) {
            seated = lobby.launch_members.iter().map(|m| m.id).collect();
            if !lobby.launch_members.iter().any(|m| m.id == user.id) {
                return Err(ApiError(StatusCode::FORBIDDEN, "You weren't in that game when it started.".into()));
            }
            let mut names: Vec<&str> = lobby.launch_members.iter().map(|m| m.name.as_str()).collect();
            names.sort();
            title = format!("{}: {}", lobby.name, names.join(", ")).chars().take(120).collect();
            map = lobby.setup.as_ref().map(|s| s.map.clone()).unwrap_or_else(|| lobby.map.clone());
            players = names.join(",");
            game = Some(g.clone());
        }
    }
    let sha = hex(&Sha256::digest(&body));
    let (id, new) = app.db.lock().unwrap().add_replay(user.id, &title, &map, &players, body.len() as i64, &sha, game.as_deref()).map_err(bad)?;
    {
        // (0.7.3) who may see it: the uploader (also of an exact copy already there), and an online game's players
        let db = app.db.lock().unwrap();
        if let Some(g) = &game {
            let recorded = db.game_players(g);
            if !recorded.is_empty() {
                seated = recorded;
            }
        } else {
            seated.clear();
        }
        seated.push(user.id);
        db.share_replay(id, &seated);
    }
    if new {
        // (its length, for the vault's search; the online game it was, for the match history)
        let head = sc64_replay::header(&body);
        let beats = head.as_ref().map(|h| sc64_replay::stream(&body, h.stream_offset).beats as i64).unwrap_or(0);
        let cheated = head.map_or(false, |h| crate::live::with_cheats(&h));  // (0.9.9, TODO 300)
        let db = app.db.lock().unwrap();
        db.set_replay_beats(id, beats);
        db.set_replay_about(id, &crate::more::about_text(&body));  // (0.9.2) its mods and its build
        if let Some(g) = &game {
            db.link_replay(g, id);
            if cheated && db.game_had_cheats(g) {
                println!("sc64-server: game {}: its replay {} says cheats were on, its lobby did not", g, id);
            }
        }
    }
    if new {
        let dir = app.data.join("replays");
        let write = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(format!("{}.SCFAReplay", id)), &body));
        if let Err(e) = write {
            app.db.lock().unwrap().drop_replay(id);
            return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("The replay could not be kept: {}", e)));
        }
        println!("sc64-server: {} put replay {} in the vault ({} bytes)", user.name, id, body.len());
    }
    Ok(Json(json!({ "id": id, "new": new })))
}

async fn replay_file(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Result<Response, ApiError> {
    let me = auth(&app, &headers)?;
    // (0.7.3) a replay the caller may not see is answered as one that isn't there
    let r = {
        let db = app.db.lock().unwrap();
        // (0.8.1) or one that is public
        if !(db.is_admin(me.id) || db.can_take_replay(id, me.id)) {
            return Err(ApiError(StatusCode::NOT_FOUND, "No such replay.".into()));
        }
        db.replay(id).ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "No such replay.".into()))?
    };
    let bytes = std::fs::read(app.data.join("replays").join(format!("{}.SCFAReplay", r.id)))
        .map_err(|_| ApiError(StatusCode::NOT_FOUND, "That replay's file is missing.".into()))?;
    Ok((
        [(header::CONTENT_TYPE, "application/octet-stream".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"vault-{}.SCFAReplay\"", r.id))],
        Body::from(bytes),
    )
        .into_response())
}

/// (0.9.4) What a replay's file says of its game, for the launcher's window on one replay: its options, the mods with their
/// versions, each army's start and colour. For whoever may take the file; its first part is read, not the whole of it.
async fn replay_about(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Res {
    let me = auth(&app, &headers)?;
    if too_many(&app, &format!("replay-about:{}", me.id), 240) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "Too many tries: wait a few minutes.".into()));
    }
    let none = || ApiError(StatusCode::NOT_FOUND, "No such replay.".into());
    {
        let db = app.db.lock().unwrap();
        if !(db.is_admin(me.id) || db.can_take_replay(id, me.id)) {
            return Err(none());
        }
    }
    let mut head = Vec::new();
    let file = std::fs::File::open(app.data.join("replays").join(format!("{}.SCFAReplay", id))).map_err(|_| none())?;
    std::io::Read::read_to_end(&mut std::io::Read::take(file, 4 * 1024 * 1024), &mut head).map_err(|_| none())?;
    let mut v = sc64_replay::summary(&head).map_err(|_| bad("That replay can't be read."))?;
    // (the length counted here is the first part's alone: the list has the whole one's)
    if let Some(o) = v.as_object_mut() {
        o.remove("beats");
        o.remove("minutes");
    }
    v["id"] = json!(id);
    Ok(Json(v))
}

async fn updates(State(app): State<Arc<App>>) -> Res {
    let text = std::fs::read_to_string(app.data.join("files").join("manifest.json")).unwrap_or_else(|_| "{}".into());
    let v: Value = serde_json::from_str(&text).map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("manifest.json: {}", e)))?;
    Ok(Json(v))
}

async fn file(State(app): State<Arc<App>>, Path(name): Path<String>, method: axum::http::Method, headers: HeaderMap) -> Result<Response, ApiError> {
    if name.is_empty() || name.starts_with('.') || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) || name == "manifest.json" {
        return Err(ApiError(StatusCode::NOT_FOUND, "No such file.".into()));
    }
    let path = app.data.join("files").join(&name);
    let mut file = tokio::fs::File::open(&path).await.map_err(|_| ApiError(StatusCode::NOT_FOUND, "No such file.".into()))?;
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    // (0.9.10) the rest of a download that broke off: only the part asked for
    let part = if method == axum::http::Method::GET { crate::downloads::part(&headers, len) } else { crate::downloads::Part::Whole };
    if part == crate::downloads::Part::Outside {
        return Ok((StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, format!("bytes */{}", len))]).into_response());
    }
    // (0.7.3) counted: a GET from the file's start (downloads.rs); the count is the day's number, nothing about who
    if method == axum::http::Method::GET && crate::downloads::counts(&headers) {
        crate::downloads::count(&app.data, &name);
    }
    // (sent in pieces, not read whole: a game build is tens of MB)
    if let crate::downloads::Part::Some(first, n) = part {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        file.seek(std::io::SeekFrom::Start(first)).await.map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{}: {}", name, e)))?;
        let body = Body::from_stream(tokio_util::io::ReaderStream::with_capacity(file.take(n), 256 * 1024));
        let heads = [(header::CONTENT_TYPE, "application/octet-stream".to_string()), (header::CONTENT_LENGTH, n.to_string()),
            (header::CONTENT_RANGE, format!("bytes {}-{}/{}", first, first + n - 1, len)), (header::ACCEPT_RANGES, "bytes".to_string())];
        return Ok((StatusCode::PARTIAL_CONTENT, heads, body).into_response());
    }
    let body = Body::from_stream(tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024));
    Ok(([(header::CONTENT_TYPE, "application/octet-stream".to_string()), (header::CONTENT_LENGTH, len.to_string()), (header::ACCEPT_RANGES, "bytes".to_string())], body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xff(values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("x-forwarded-for", v.parse().unwrap());
        }
        h
    }

    // (0.7.3) X-Forwarded-For counts from 127.0.0.1 only (Caddy on the same machine), and only its last address
    #[test]
    fn the_proxy_address_rule() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let peer = |s: &str| s.parse::<SocketAddr>().unwrap();
        let caddy = peer("127.0.0.1:50000");
        // from anywhere else the header is ignored: nobody names their own address
        assert_eq!(client_ip(peer("198.51.100.7:4000"), &xff(&["203.0.113.9"])), ip("198.51.100.7"));
        assert_eq!(client_ip(peer("10.0.0.5:4000"), &xff(&["127.0.0.1"])), ip("10.0.0.5"));
        assert_eq!(forwarded_for(peer("198.51.100.7:4000"), &xff(&["203.0.113.9"])), None);
        assert_eq!(client_ip(peer("[::1]:4000"), &xff(&["203.0.113.9"])), ip("::1"), "::1 isn't 127.0.0.1");
        // from 127.0.0.1: the address the proxy added (the last), whatever a player put ahead of it
        assert_eq!(client_ip(caddy, &xff(&["203.0.113.9"])), ip("203.0.113.9"));
        assert_eq!(client_ip(caddy, &xff(&["1.1.1.1, 203.0.113.9"])), ip("203.0.113.9"));
        assert_eq!(client_ip(caddy, &xff(&["1.1.1.1", "203.0.113.9"])), ip("203.0.113.9"));
        assert_eq!(client_ip(peer("[::ffff:127.0.0.1]:50000"), &xff(&["203.0.113.9"])), ip("203.0.113.9"), "127.0.0.1 written as IPv6");
        assert_eq!(client_ip(caddy, &xff(&["2001:db8:1:2:3:4:5:6"])), ip("2001:db8:1:2:3:4:5:6"));
        // without a readable address: the connection's own
        assert_eq!(client_ip(caddy, &HeaderMap::new()), ip("127.0.0.1"));
        assert_eq!(client_ip(caddy, &xff(&["not an address"])), ip("127.0.0.1"));
        assert_eq!(client_ip(caddy, &xff(&["203.0.113.9, "])), ip("127.0.0.1"));
        assert_eq!(client_ip(peer("198.51.100.7:4000"), &HeaderMap::new()), ip("198.51.100.7"));
        // the limits' keys: IPv4 as itself, IPv6 by its /64
        assert_eq!(ip_key(ip("203.0.113.9")), "203.0.113.9");
        assert_eq!(ip_key(ip("::ffff:203.0.113.9")), "203.0.113.9");
        assert_eq!(ip_key(ip("2001:db8:1:2:3:4:5:6")), ip_key(ip("2001:db8:1:2:ffff::1")));
        assert_eq!(ip_key(ip("2001:db8:1:2:3:4:5:6")), "2001:db8:1:2::/64");
    }
}
