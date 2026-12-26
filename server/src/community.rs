// The community vault for maps AND mods (server 0.7.7, 2026-12-19: upload with a claim of the
// right to share it, takedown reports, a notice in a lobby that offers the vault's copy of what it uses). The items sit
// in the `maps` table (records.rs): `kind` is 'map' or 'mod'. The old /api/v1/maps lists maps only, so a launcher from
// before 0.7.7 never sees a mod. (0.7.8: an admin's addition may be 512 MB, a player's stays 64 MB; an upload is written
// to disk as it comes and checked from there, a download is sent from the disk: the server's memory stays small.)
//   GET  /api/v1/mods?q=                     the vault's mods (approved ones, and your own)
//   POST /api/v1/mods?folder=&licence=&terms=1&rights=1&permission=author|allowed&note=&author=&description=
//                                            a mod's folder as a zip (its mod_info.lua names it: uid, name, version, author)
//   GET  /api/v1/mods/{id}/file
//   POST /api/v1/maps?...&licence=&terms=1&rights=1      (more.rs routes it here) the same for a map
//   GET  /api/v1/vault/terms                 the terms' version and the address for copyright notices
//   GET  /api/v1/vault/lookup?kind=&folder=  or  kind=mod&uid=&version=&content=
//                                            {item, hidden}: the approved item that fits, or hidden: true when one that
//                                            fits was taken out after a report (a lobby's notice uses this)
//   GET  /api/v1/vault/mine                  your items, with the reports on them (a copyright notice's text included)
//   POST /api/v1/vault/{id}/report {reason, details, work, contact, signature, good_faith, authorised}
//   POST /api/v1/vault/{id}/counter {report_id, body, name, contact, good_faith, accurate}   (its uploader)
//   POST /api/v1/vault/{id}/withdraw         (its uploader)
//   Admins:
//   GET  /api/v1/admin/vault/reports[?all=1]
//   POST /api/v1/admin/vault/{id}/action {action: restore|hide|remove, note}
use crate::api::{auth, bad, clean, ApiError, Res};
use crate::db::{hex, now, Db, User};
use crate::records::NewItem;
use crate::App;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

/// The upload terms' version a launcher must send as terms= (the text: launcher/ui/legal/vault-terms-N.md)
pub const TERMS_VERSION: &str = "1";
/// Where copyright notices go until the project names a designated agent
pub const NOTICE_EMAIL: &str = "drexila.reforged@gmail.com";
pub const LICENCES: [&str; 3] = ["", "cc-by-sa-4.0", "cc-by-nc-sa-4.0"];
pub const REASONS: [&str; 6] = ["copyright", "game_files", "harmful", "offensive", "broken", "other"];
/// These hide the item at once, until an admin has looked
const HIDE_AT_ONCE: [&str; 3] = ["copyright", "game_files", "harmful"];
/// A file in a map or mod that is a program: refused (the game's maps and mods are Lua, art and sound)
const PROGRAMS: [&str; 14] = ["exe", "dll", "bat", "cmd", "com", "msi", "scr", "ps1", "vbs", "vbe", "jar", "lnk", "sys", "pif"];

pub fn routes(r: Router<Arc<App>>) -> Router<Arc<App>> {
    r.route("/api/v1/mods", get(mods).post(mod_upload).layer(DefaultBodyLimit::disable()))
        .route("/api/v1/mods/{id}/file", get(mod_file))
        .route("/api/v1/vault/terms", get(terms))
        .route("/api/v1/vault/lookup", get(lookup))
        .route("/api/v1/vault/mine", get(mine))
        .route("/api/v1/vault/{id}/report", post(report))
        .route("/api/v1/vault/{id}/counter", post(counter))
        .route("/api/v1/vault/{id}/withdraw", post(withdraw))
        .route("/api/v1/admin/vault/reports", get(admin_reports))
        .route("/api/v1/admin/vault/{id}/action", post(admin_action))
}

fn not_found(msg: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, msg.into())
}

fn forbidden(msg: &str) -> ApiError {
    ApiError(StatusCode::FORBIDDEN, msg.into())
}

// --- mod_info.lua: the few plain assignments a mod's list entry needs ---

/// (0.9.2) Whether a mod_info.lua says that the mod changes only the interface (`ui_only = true`; a line without it: no)
pub fn says_ui_only(m: &HashMap<String, String>) -> bool {
    m.get("ui_only").map_or(false, |v| v.trim_end_matches([',', ';']).trim().eq_ignore_ascii_case("true"))
}

/// The top-level `key = value` lines of a mod_info.lua with a string (either quote, or [[long]]) or a plain word or
/// number for a value. Anything cleverer is left unread (the fields are then empty, and the upload says so).
pub fn parse_mod_info(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let text = text.trim_start_matches('\u{feff}');
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;
        if line.starts_with("--") {
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else { continue };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let v = rest.trim();
        let value = if let Some(body) = v.strip_prefix("[[") {
            // a long string, possibly over several lines
            let mut acc = String::new();
            let mut cur = body.to_string();
            loop {
                if let Some(end) = cur.find("]]") {
                    acc.push_str(&cur[..end]);
                    break;
                }
                acc.push_str(&cur);
                acc.push(' ');
                if i >= lines.len() {
                    break;
                }
                cur = lines[i].to_string();
                i += 1;
            }
            acc
        } else if v.starts_with('"') || v.starts_with('\'') {
            let q = v.chars().next().unwrap();
            let mut s = String::new();
            let mut esc = false;
            for c in v[1..].chars() {
                if esc {
                    s.push(c);
                    esc = false;
                } else if c == '\\' {
                    esc = true;
                } else if c == q {
                    break;
                } else {
                    s.push(c);
                }
            }
            s
        } else {
            v.split(|c: char| c == ',' || c.is_whitespace()).next().unwrap_or("").to_string()
        };
        out.entry(key.to_ascii_lowercase()).or_insert(value);
    }
    out
}

/// A mod's version as text: "1", "1.2" (a number or a string in its mod_info); the whole part as the integer
fn version_of(v: &str) -> (String, i64) {
    let t = clean(v, 20);
    let text = if t.is_empty() { "1".to_string() } else { t };
    let whole = text.split('.').next().unwrap_or("1").trim().parse::<i64>().unwrap_or(1).max(1);
    (text, whole)
}

/// A mod's folder as the launcher can unpack it by name: letters, digits and . _ -, 64 at most, no leading dot
fn plain_mod_folder(f: &str) -> bool {
    !f.is_empty() && f.len() <= 64 && !f.starts_with('.') && !f.contains("..") && f.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn valid_uid(u: &str) -> bool {
    (1..=64).contains(&u.len()) && u.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

// --- upload ---

/// A map or mod put in the vault. `kind` "map" or "mod"; `q` the query; the zip in `body`.
pub async fn upload(app: Arc<App>, headers: HeaderMap, q: HashMap<String, String>, body: Body, kind: &str) -> Res {
    // (0.7.8) A refusal before the body is read (not open yet, the terms, a name) is still answered after the body has come, as
    // it was when the whole body was read first: a launcher still sending would otherwise meet a closed connection and report
    // "can't be reached" in place of the server's words. At most what a player may send is read and dropped.
    let mut slot = Some(body);
    let r = upload_checked(app, headers, q, &mut slot, kind).await;
    if matches!(&r, Err(ApiError(code, _)) if *code != StatusCode::PAYLOAD_TOO_LARGE) {
        if let Some(rest) = slot.take() {
            drain(rest, crate::vault::MAX_ZIP as u64 + 4096).await;
        }
    }
    r
}

/// The request's body read and thrown away, up to `most` bytes
async fn drain(mut body: Body, most: u64) {
    use hyper::body::Body as _;
    let mut seen: u64 = 0;
    while seen <= most {
        match std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await {
            Some(Ok(frame)) => seen += frame.data_ref().map_or(0, |d| d.len() as u64),
            _ => return,
        }
    }
}

async fn upload_checked(app: Arc<App>, headers: HeaderMap, q: HashMap<String, String>, slot: &mut Option<Body>, kind: &str) -> Res {
    let user = auth(&app, &headers)?;
    let get = |k: &str, max: usize| clean(q.get(k).map(String::as_str).unwrap_or(""), max);
    let word = if kind == "mod" { "mod" } else { "map" };
    // (0.7.7: players' uploads are a switch, off until the project turns them on; an admin may always add, and an admin's
    // addition needs no second look)
    let admin = app.db.lock().unwrap().is_admin(user.id);
    if !admin && !crate::safety::vault_uploads_open(&app.data) {
        return Err(ApiError(StatusCode::FORBIDDEN, "Uploads to the vault are not open yet.".into()));
    }
    // the terms and the claim of the right, accepted in the launcher for this upload
    match q.get("terms").map(String::as_str) {
        None | Some("") => return Err(bad("Sharing now needs the vault's terms and your word that you may share this: update your launcher to the newest version.")),
        Some(v) if v != TERMS_VERSION => return Err(bad(format!("The vault's terms have changed (they are version {} now): update your launcher.", TERMS_VERSION))),
        _ => {}
    }
    if q.get("rights").map(String::as_str) != Some("1") {
        return Err(bad(format!("Tick that you made this {} or have the right to share it.", word)));
    }
    let licence = get("licence", 30);
    if !LICENCES.contains(&licence.as_str()) {
        return Err(bad("The licence is none, cc-by-sa-4.0 or cc-by-nc-sa-4.0."));
    }
    let folder = get("folder", 60);
    if !crate::vault::valid_folder(&folder) {
        return Err(bad(format!("A {}'s folder name is letters, digits, spaces, _ - and .", word)));
    }
    if kind == "map" && crate::vault::an_original_map(&folder) {
        return Err(bad("That's one of the original game's maps: every player has those already, and they aren't ours to pass on."));
    }
    let (orig_author, licence_name, source_url) = (get("orig_author", 80), get("licence_name", 80), get("source_url", 300));
    if !source_url.is_empty() && !((source_url.starts_with("https://") || source_url.starts_with("http://")) && !source_url.contains(' ') && source_url.len() > 10) {
        return Err(bad("The link to the source is a web address (https://...)."));
    }
    if admin && (orig_author.is_empty() || licence_name.is_empty() || source_url.is_empty()) && q.get("credit").map(String::as_str) != Some("none") {
        return Err(bad("An addition by an admin names the original's author, its licence and a link to its source (or says credit=none for a map made here)."));
    }
    let permission = get("permission", 20);
    let note = get("note", 300);
    if permission != "author" && permission != "allowed" {
        return Err(bad(format!("Say whether you made this {} or its author allows sharing it.", word)));
    }
    if permission == "allowed" && note.len() < 4 {
        return Err(bad("Say where its author allows sharing it (a link, or their words)."));
    }
    // (0.7.8) an admin's addition may be 512 MB, a player's stays 64 MB. The size is known from the request's head when
    // it states one, so a refusal costs nothing; a body that states none (or lies) is counted as it comes.
    let limit = crate::vault::zip_limit(admin);
    let too_large = || ApiError(StatusCode::PAYLOAD_TOO_LARGE, format!("That {} is too large for the vault ({} MB at most).", word, limit >> 20));
    if headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()).map_or(false, |n| n > limit as u64) {
        return Err(too_large());
    }
    if kind == "mod" && !plain_mod_folder(&folder) {
        return Err(bad("A mod's folder name is letters, digits and . _ - only (no spaces): the launcher unpacks a downloaded mod into a folder of that name."));
    }
    // (0.7.8) the upload goes to a file in the vault's folder as it comes (never whole in memory: the server has 1 GB), is
    // checked from that file, and becomes the item's file by a rename. Whatever goes wrong, the part file is removed.
    let dir = app.data.join("maps");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("The {} couldn't be kept: {}", word, e)));
    }
    let mut part = PartFile { path: dir.join(format!("upload-{}.part", hex(&rand::random::<[u8; 8]>()))), keep: false };
    let (bytes, sha) = receive(slot.take().unwrap_or_default(), &part.path, limit).await.map_err(|e| match e {
        Received::TooLarge => too_large(),
        Received::Cut => bad("The upload broke off before it was whole."),
        Received::Disk(m) => ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("The {} couldn't be kept: {}", word, m)),
    })?;
    let looked = {
        let (path, folder, kind_s) = (part.path.clone(), folder.clone(), kind.to_string());
        let want = (kind == "mod").then(|| format!("{}/mod_info.lua", folder.to_ascii_lowercase()));
        let max_unpacked = if admin { crate::vault::MAX_UNPACKED_ADMIN } else { crate::vault::MAX_UNPACKED };
        tokio::task::spawn_blocking(move || -> Result<crate::zipfile::Looked, String> {
            let mut f = std::fs::File::open(&path).map_err(|e| e.to_string())?;
            let check = |entries: &[crate::zipfile::Entry]| -> Result<(), String> {
                let names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
                if kind_s == "mod" {
                    crate::social::check_mod_names(&names, &folder)?;
                } else {
                    crate::vault::check_map_names(&names, &folder)?;
                }
                for n in entries.iter().filter(|e| !e.is_folder()).map(|e| &e.name) {
                    // (a mod's files inside its folder spelled exactly as the folder is: the launcher unpacks by that name)
                    if kind_s == "mod" && !n.starts_with(&format!("{}/", folder)) {
                        return Err(format!("The zip holds {}, which isn't inside the folder {} (spelled just so).", n, folder));
                    }
                    if let Some(ext) = n.rsplit('.').next() {
                        if n.contains('.') && PROGRAMS.contains(&ext.to_ascii_lowercase().as_str()) {
                            return Err(format!("The zip holds {}: a program. Maps and mods hold no programs.", n));
                        }
                    }
                }
                Ok(())
            };
            crate::zipfile::look(&mut f, bytes, max_unpacked, want.as_deref(), &check)
        })
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "The zip couldn't be checked.".into()))?
        .map_err(bad)?
    };
    let (content, unpacked) = (looked.content.clone(), looked.unpacked as i64);
    let (mut name, mut author, mut description, mut uid, mut version_text, mut version) =
        (get("name", 80), get("author", 60), get("description", 1000), String::new(), String::new(), num(&q, "version").max(1));
    let mut ui_only = false;
    if kind == "mod" {
        let m = parse_mod_info(looked.wanted.as_deref().unwrap_or(""));
        let from = |k: &str, max: usize| clean(m.get(k).map(String::as_str).unwrap_or(""), max);
        uid = from("uid", 64);
        if !valid_uid(&uid) {
            return Err(bad("The mod's mod_info.lua has no uid (letters, digits and dashes): it can't be listed without one."));
        }
        let n = from("name", 80);
        if !n.is_empty() {
            name = n;
        }
        let a = from("author", 60);
        if !a.is_empty() {
            author = a;
        }
        let d = from("description", 1000);
        if !d.is_empty() {
            description = d;
        }
        ui_only = says_ui_only(&m);
        let v = version_of(m.get("version").map(String::as_str).unwrap_or(""));
        version_text = v.0;
        version = v.1;
    }
    if author.is_empty() {
        return Err(bad(format!("Name the {}'s author.", word)));
    }
    let id = {
        let db = app.db.lock().unwrap();
        if !admin && db.maps_today(user.id) >= crate::vault::MAPS_PER_DAY {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, format!("That's the day's limit of maps and mods for your account.")));
        }
        let item = NewItem {
            kind,
            folder: &folder,
            name: if name.is_empty() { &folder } else { &name },
            author: &author,
            description: &description,
            players: num(&q, "players").clamp(0, 16),
            size: &get("size", 20),
            version,
            version_text: &version_text,
            uploader: user.id,
            permission: &permission,
            note: &note,
            bytes: bytes as i64,
            sha256: &sha,
            uid: &uid,
            content: &content,
            unpacked,
            files: looked.files as i64,
            terms_version: TERMS_VERSION,
            licence: &licence,
            orig_author: &orig_author,
            licence_name: &licence_name,
            source_url: &source_url,
            status: if admin { "approved" } else { "pending" },
        };
        let id = db.add_item(&item).map_err(bad)?;
        if kind == "mod" {
            db.set_ui_only(id, ui_only);
        }
        id
    };
    if let Err(e) = std::fs::rename(&part.path, dir.join(format!("{}.zip", id))) {
        let _ = app.db.lock().unwrap().set_map_status(id, "rejected", "not kept: the server couldn't write it");
        return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("The {} couldn't be kept: {}", word, e)));
    }
    part.keep = true;
    println!("sc64-server: {} put {} {} ({}, {} files, {} bytes, terms {}, licence {}) in the vault: {}", user.name, word, id, folder, looked.files, bytes, TERMS_VERSION,
             if licence.is_empty() { "none" } else { &licence }, if admin { "approved (an admin's addition)" } else { "waits for an admin" });
    Ok(Json(json!({ "id": id, "status": if admin { "approved" } else { "pending" }, "kind": kind, "content": content })))
}

fn num(q: &HashMap<String, String>, k: &str) -> i64 {
    q.get(k).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0)
}

async fn mod_upload(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Body) -> Res {
    upload(app, headers, q, body, "mod").await
}

/// An upload on its way to disk: removed unless it was kept (a refusal, a broken connection, a cancelled request)
struct PartFile {
    path: std::path::PathBuf,
    keep: bool,
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

enum Received {
    TooLarge,
    Cut,
    Disk(String),
}

/// (0.7.8) The request's body written to `path` as it arrives, at most `limit` bytes of it; returns its length and SHA-256.
/// Memory held: the piece in hand and a 1 MB write buffer.
async fn receive(body: Body, path: &std::path::Path, limit: usize) -> Result<(u64, String), Received> {
    use hyper::body::Body as _;
    use tokio::io::AsyncWriteExt;
    let file = tokio::fs::File::create(path).await.map_err(|e| Received::Disk(e.to_string()))?;
    let mut out = tokio::io::BufWriter::with_capacity(1024 * 1024, file);
    let mut body = body;
    let mut h = Sha256::new();
    let mut total: u64 = 0;
    loop {
        match std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await {
            None => break,
            Some(Err(_)) => return Err(Received::Cut),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    total += data.len() as u64;
                    if total > limit as u64 {
                        return Err(Received::TooLarge);
                    }
                    h.update(&data);
                    out.write_all(&data).await.map_err(|e| Received::Disk(e.to_string()))?;
                }
            }
        }
    }
    out.flush().await.map_err(|e| Received::Disk(e.to_string()))?;
    Ok((total, hex(&h.finalize())))
}

async fn mods(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    let user = auth(&app, &headers)?;
    let db = app.db.lock().unwrap();
    let admin = db.is_admin(user.id);
    let list = db.items(user.id, admin, q.get("q").map(String::as_str).unwrap_or(""), "mod");
    Ok(Json(json!({ "mods": list, "admin": admin })))
}

async fn mod_file(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Result<Response, ApiError> {
    let user = auth(&app, &headers)?;
    let m = visible_item(&app, user.id, id, Some("mod"))?;
    // (0.7.8) sent from the disk as it goes, not read whole into memory first (an item may be 512 MB)
    let disposition = format!("attachment; filename=\"{}.zip\"", m["folder"].as_str().unwrap_or("mod"));
    let r = crate::more::file_response(&app.data.join("maps").join(format!("{}.zip", id)), "application/zip", &[("content-disposition", disposition)])
        .await
        .ok_or_else(|| not_found("That mod's file is missing."))?;
    app.db.lock().unwrap().map_downloaded(id);
    Ok(r)
}

/// An item `viewer` may see (approved, or their own, or any for an admin); `kind` when given must match
pub fn visible_item(app: &App, viewer: i64, id: i64, kind: Option<&str>) -> Result<Value, ApiError> {
    let db = app.db.lock().unwrap();
    let m = db.map(id).ok_or_else(|| not_found("No such item in the vault."))?;
    if m["status"] != "approved" && m["uploader_id"].as_i64() != Some(viewer) && !db.is_admin(viewer) {
        return Err(not_found("No such item in the vault."));
    }
    if kind.map_or(false, |k| m["kind"] != k) {
        return Err(not_found("No such item in the vault."));
    }
    Ok(m)
}

async fn terms(State(app): State<Arc<App>>) -> Res {
    Ok(Json(json!({ "version": TERMS_VERSION, "email": NOTICE_EMAIL, "uploads": crate::safety::vault_uploads_open(&app.data), "licences": LICENCES, "reasons": REASONS })))
}

// --- lookup ---

async fn lookup(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    auth(&app, &headers)?;
    let kind = q.get("kind").map(String::as_str).unwrap_or("map");
    if kind != "map" && kind != "mod" {
        return Err(bad("A map or a mod."));
    }
    let get = |k: &str| clean(q.get(k).map(String::as_str).unwrap_or(""), 100);
    let (folder, uid, version, content) = (get("folder"), get("uid"), get("version"), get("content").to_ascii_lowercase());
    if folder.is_empty() && uid.is_empty() && content.is_empty() {
        return Err(bad("Say a folder, a uid or a content hash."));
    }
    let db = app.db.lock().unwrap();
    Ok(Json(db.vault_lookup(kind, &folder, &uid, &version, &content)))
}

impl Db {
    /// The approved item that fits, or `hidden` when one that fits was taken out (hidden or removed) and none is approved.
    /// By content hash when given; else a mod by uid (and version when given); else by folder (a map's newest version).
    pub fn vault_lookup(&self, kind: &str, folder: &str, uid: &str, version: &str, content: &str) -> Value {
        let (key, val): (&str, &str) = if !content.is_empty() {
            ("content", content)
        } else if kind == "mod" && !uid.is_empty() {
            ("uid", uid)
        } else {
            ("folder", folder)
        };
        let sql = |status: &str| {
            format!(
                "SELECT {} FROM maps m JOIN users u ON u.id = m.uploader WHERE m.kind = ?1 AND m.{} = ?2 AND m.status {} AND (?3 = '' OR m.version_text = ?3 OR CAST(m.version AS TEXT) = ?3) ORDER BY m.version DESC, m.id DESC LIMIT 1",
                Self::MAP_COLS,
                key,
                status
            )
        };
        // (a content hash names its version already)
        let version = if content.is_empty() { version } else { "" };
        let find = |status: &str| self.conn.query_row(&sql(status), params![kind, val, version], Self::map_of_row).optional().ok().flatten();
        if let Some(item) = find("= 'approved'") {
            return json!({ "item": item, "hidden": false });
        }
        if find("IN ('hidden', 'removed')").is_some() {
            return json!({ "item": null, "hidden": true });
        }
        json!({ "item": null, "hidden": false })
    }

    pub fn vault_reports_today(&self, by: i64) -> i64 {
        self.conn.query_row("SELECT COUNT(*) FROM vault_reports WHERE reporter = ?1 AND created > ?2", params![by, now() - 86400], |r| r.get(0)).unwrap_or(0)
    }

    fn vault_open_by(&self, item: i64, by: i64, reason: &str) -> bool {
        self.conn
            .query_row("SELECT COUNT(*) FROM vault_reports WHERE item_id = ?1 AND reporter = ?2 AND reason = ?3 AND outcome = ''", params![item, by, reason], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            > 0
    }

    /// Sets an item's state; `from` is remembered as hidden_from when it is being hidden or removed
    pub fn vault_set_status(&self, id: i64, status: &str, hidden_from: Option<&str>, review: &str) -> bool {
        let t = now();
        match hidden_from {
            Some(h) => self.conn.execute("UPDATE maps SET status = ?1, hidden_from = ?2, review = ?3, status_at = ?4 WHERE id = ?5", params![status, h, review, t, id]),
            None => self.conn.execute("UPDATE maps SET status = ?1, review = ?2, status_at = ?3 WHERE id = ?4", params![status, review, t, id]),
        }
        .unwrap_or(0)
            > 0
    }

    /// Open reports of an item closed with `outcome`; returns whether one of them was a copyright report
    pub fn vault_close_reports(&self, item: i64, outcome: &str, by: i64, note: &str) -> (usize, bool) {
        let copyright = self
            .conn
            .query_row("SELECT COUNT(*) FROM vault_reports WHERE item_id = ?1 AND outcome = '' AND reason = 'copyright'", params![item], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            > 0;
        let n = self
            .conn
            .execute("UPDATE vault_reports SET outcome = ?1, resolved_by = ?2, resolved_at = ?3, admin_note = ?4 WHERE item_id = ?5 AND outcome = ''", params![outcome, by, now(), note, item])
            .unwrap_or(0);
        (n, copyright)
    }

    /// An uploader's strikes: the distinct items of theirs removed on a copyright report
    pub fn vault_strikes(&self, uploader: i64) -> i64 {
        self.conn
            .query_row(
                "SELECT COUNT(DISTINCT r.item_id) FROM vault_reports r JOIN maps m ON m.id = r.item_id WHERE m.uploader = ?1 AND r.reason = 'copyright' AND r.outcome = 'removed'",
                params![uploader],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    /// The reports of one item. `for_uploader`: no reporter's account, and the notice's text only for a copyright report.
    pub fn vault_reports_of(&self, item: i64, for_uploader: bool) -> Vec<Value> {
        let mut st = self
            .conn
            .prepare(
                "SELECT r.id, r.reason, r.details, r.work, r.contact, r.signature, r.good_faith, r.authorised, r.created, r.outcome, r.resolved_at, r.admin_note, u.name,
                        (SELECT COUNT(*) FROM vault_counters c WHERE c.report_id = r.id)
                 FROM vault_reports r JOIN users u ON u.id = r.reporter WHERE r.item_id = ?1 ORDER BY r.id",
            )
            .unwrap();
        st.query_map(params![item], |r| {
            let reason: String = r.get(1)?;
            let mut v = json!({ "id": r.get::<_, i64>(0)?, "reason": reason, "created": r.get::<_, i64>(8)?, "outcome": r.get::<_, String>(9)?,
                                "resolved_at": r.get::<_, i64>(10)?, "counter": r.get::<_, i64>(13)? > 0 });
            if !for_uploader || reason == "copyright" {
                v["details"] = json!(r.get::<_, String>(2)?);
                v["work"] = json!(r.get::<_, String>(3)?);
                v["contact"] = json!(r.get::<_, String>(4)?);
                v["signature"] = json!(r.get::<_, String>(5)?);
            }
            if !for_uploader {
                v["good_faith"] = json!(r.get::<_, i64>(6)? != 0);
                v["authorised"] = json!(r.get::<_, i64>(7)? != 0);
                v["reporter"] = json!(r.get::<_, String>(12)?);
                v["admin_note"] = json!(r.get::<_, String>(11)?);
            }
            Ok(v)
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    fn vault_counter_of(&self, report: i64) -> Option<Value> {
        self.conn
            .query_row("SELECT body, name, contact, good_faith, accurate, created FROM vault_counters WHERE report_id = ?1", params![report], |r| {
                Ok(json!({ "body": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "contact": r.get::<_, String>(2)?,
                           "good_faith": r.get::<_, i64>(3)? != 0, "accurate": r.get::<_, i64>(4)? != 0, "created": r.get::<_, i64>(5)? }))
            })
            .optional()
            .ok()
            .flatten()
    }
}

// --- reports ---

#[derive(Deserialize)]
struct ReportBody {
    reason: String,
    #[serde(default)]
    details: String,
    #[serde(default)]
    work: String,
    #[serde(default)]
    contact: String,
    #[serde(default)]
    signature: String,
    #[serde(default)]
    good_faith: bool,
    #[serde(default)]
    authorised: bool,
}

/// Takes an item's files out of every lobby that is passing them on
pub fn drop_from_lobbies(app: &App, kind: &str, folder: &str) {
    let mut l = app.lobbies.lock().unwrap();
    for lobby in l.map.values_mut() {
        lobby.files.remove(&(kind.to_string(), folder.to_string()));
    }
}

fn looks_like_email(s: &str) -> bool {
    let s = s.trim();
    s.len() >= 5 && s.len() <= 120 && !s.contains(char::is_whitespace) && s.split('@').count() == 2 && s.split('@').nth(1).map_or(false, |d| d.contains('.') && !d.starts_with('.') && !d.ends_with('.')) && !s.starts_with('@')
}

async fn report(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<ReportBody>) -> Res {
    let user = auth(&app, &headers)?;
    let reason = b.reason.trim().to_string();
    if !REASONS.contains(&reason.as_str()) {
        return Err(bad("Say why: copyright, game_files, harmful, offensive, broken or other."));
    }
    let (details, work, contact, signature) = (clean(&b.details, 2000), clean(&b.work, 500), clean(&b.contact, 120), clean(&b.signature, 100));
    if reason == "copyright" {
        if work.len() < 3 {
            return Err(bad("Say which work you say is copied: its name, and where its original is."));
        }
        if !looks_like_email(&contact) {
            return Err(bad("A copyright notice needs your e-mail address, so the uploader and the admins can answer."));
        }
        if signature.chars().count() < 3 {
            return Err(bad("Type your full name as your signature."));
        }
        if !b.good_faith || !b.authorised {
            return Err(bad("Tick both statements: your good-faith belief, and that the notice is accurate and you are the owner or act for them."));
        }
    } else if reason == "other" && details.chars().count() < 4 {
        return Err(bad("Say what is wrong."));
    }
    let (m, hide, was) = {
        let db = app.db.lock().unwrap();
        let m = db.map(id).ok_or_else(|| not_found("No such item in the vault."))?;
        let admin = db.is_admin(user.id);
        let status = m["status"].as_str().unwrap_or("").to_string();
        if status != "approved" && status != "hidden" && !admin {
            return Err(not_found("No such item in the vault."));
        }
        if m["uploader_id"].as_i64() == Some(user.id) {
            return Err(bad("That's your own upload: use Withdraw to take it out."));
        }
        if db.vault_reports_today(user.id) >= crate::more::REPORTS_PER_DAY {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "That's the day's limit of reports for your account.".into()));
        }
        if db.vault_open_by(id, user.id, &reason) {
            return Err(ApiError(StatusCode::CONFLICT, "You reported this already: an admin will look at it.".into()));
        }
        db.conn
            .execute(
                "INSERT INTO vault_reports (item_id, reporter, reason, details, work, contact, signature, good_faith, authorised, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![id, user.id, reason, details, work, contact, signature, b.good_faith as i64, b.authorised as i64, now()],
            )
            .map_err(|e| bad(e.to_string()))?;
        let rid = db.conn.last_insert_rowid();
        let hide = HIDE_AT_ONCE.contains(&reason.as_str()) && (status == "approved" || status == "pending");
        if hide {
            db.vault_set_status(id, "hidden", Some(&status), &format!("hidden after a {} report", reason.replace('_', " ")));
        }
        (m, hide, rid)
    };
    if hide {
        drop_from_lobbies(&app, m["kind"].as_str().unwrap_or("map"), m["folder"].as_str().unwrap_or(""));
    }
    println!("sc64-server: {} reported {} {} ({}): report {}{}", user.name, m["kind"].as_str().unwrap_or("map"), id, reason, was, if hide { ", hidden at once" } else { "" });
    Ok(Json(json!({ "ok": true, "report": was, "hidden": hide })))
}

#[derive(Deserialize)]
struct CounterBody {
    report_id: i64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    contact: String,
    #[serde(default)]
    good_faith: bool,
    #[serde(default)]
    accurate: bool,
}

async fn counter(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<CounterBody>) -> Res {
    let user = auth(&app, &headers)?;
    let (text, name, contact) = (clean(&b.body, 3000), clean(&b.name, 100), clean(&b.contact, 120));
    let db = app.db.lock().unwrap();
    let m = db.map(id).ok_or_else(|| not_found("No such item in the vault."))?;
    if m["uploader_id"].as_i64() != Some(user.id) {
        return Err(forbidden("Only the uploader sends a counter-notice."));
    }
    let rep: Option<(String, String)> = db
        .conn
        .query_row("SELECT reason, outcome FROM vault_reports WHERE id = ?1 AND item_id = ?2", params![b.report_id, id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(|e| bad(e.to_string()))?;
    let Some((reason, outcome)) = rep else { return Err(not_found("No such report on that item.")) };
    if reason != "copyright" {
        return Err(bad("A counter-notice answers a copyright notice."));
    }
    if !outcome.is_empty() {
        return Err(bad("An admin has decided on that report already."));
    }
    if text.chars().count() < 10 {
        return Err(bad("Say why the notice is mistaken (a few words at least)."));
    }
    if name.chars().count() < 3 || contact.len() < 5 {
        return Err(bad("Give your name and a way to reach you (an e-mail address)."));
    }
    if !b.good_faith || !b.accurate {
        return Err(bad("Tick both statements: your good-faith belief, and that what you say is accurate."));
    }
    if db.vault_counter_of(b.report_id).is_some() {
        return Err(ApiError(StatusCode::CONFLICT, "You sent a counter-notice for that report already.".into()));
    }
    db.conn
        .execute(
            "INSERT INTO vault_counters (report_id, item_id, uploader, body, name, contact, good_faith, accurate, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![b.report_id, id, user.id, text, name, contact, b.good_faith as i64, b.accurate as i64, now()],
        )
        .map_err(|e| bad(e.to_string()))?;
    println!("sc64-server: {} sent a counter-notice on report {} of item {}", user.name, b.report_id, id);
    Ok(Json(json!({ "ok": true })))
}

async fn withdraw(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>) -> Res {
    let user = auth(&app, &headers)?;
    let m = {
        let db = app.db.lock().unwrap();
        let m = db.map(id).ok_or_else(|| not_found("No such item in the vault."))?;
        if m["uploader_id"].as_i64() != Some(user.id) {
            return Err(forbidden("Only the uploader withdraws it."));
        }
        let status = m["status"].as_str().unwrap_or("");
        if status == "withdrawn" || status == "removed" {
            return Err(bad("It is out of the vault already."));
        }
        db.vault_set_status(id, "withdrawn", Some(status), "withdrawn by the uploader");
        m
    };
    drop_from_lobbies(&app, m["kind"].as_str().unwrap_or("map"), m["folder"].as_str().unwrap_or(""));
    println!("sc64-server: {} withdrew {} {}", user.name, m["kind"].as_str().unwrap_or("map"), id);
    Ok(Json(json!({ "ok": true })))
}

async fn mine(State(app): State<Arc<App>>, headers: HeaderMap) -> Res {
    let user = auth(&app, &headers)?;
    let db = app.db.lock().unwrap();
    let mut st = db
        .conn
        .prepare("SELECT id FROM maps WHERE uploader = ?1 ORDER BY id DESC LIMIT 200")
        .map_err(|e| bad(e.to_string()))?;
    let ids: Vec<i64> = st.query_map(params![user.id], |r| r.get(0)).map_err(|e| bad(e.to_string()))?.filter_map(Result::ok).collect();
    let mut out = Vec::new();
    for id in ids {
        if let Some(mut m) = db.map(id) {
            let mut reports = db.vault_reports_of(id, true);
            for r in reports.iter_mut() {
                if let Some(c) = db.vault_counter_of(r["id"].as_i64().unwrap_or(0)) {
                    r["counter_body"] = c["body"].clone();
                }
            }
            m["reports"] = json!(reports);
            out.push(m);
        }
    }
    Ok(Json(json!({ "items": out, "terms_version": TERMS_VERSION, "admin": db.is_admin(user.id) })))
}

// --- admins ---

async fn admin_reports(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    crate::more::admin(&app, &headers)?;
    let all = q.get("all").map_or(false, |v| v == "1");
    let db = app.db.lock().unwrap();
    let mut st = db
        .conn
        .prepare(&format!("SELECT DISTINCT item_id FROM vault_reports {} ORDER BY item_id DESC LIMIT 200", if all { "" } else { "WHERE outcome = ''" }))
        .map_err(|e| bad(e.to_string()))?;
    let ids: Vec<i64> = st.query_map([], |r| r.get(0)).map_err(|e| bad(e.to_string()))?.filter_map(Result::ok).collect();
    let mut out = Vec::new();
    for id in ids {
        if let Some(mut m) = db.map(id) {
            let mut reports = db.vault_reports_of(id, false);
            for r in reports.iter_mut() {
                if let Some(c) = db.vault_counter_of(r["id"].as_i64().unwrap_or(0)) {
                    r["counter"] = c;
                }
            }
            m["reports"] = json!(reports);
            m["strikes"] = json!(db.vault_strikes(m["uploader_id"].as_i64().unwrap_or(0)));
            out.push(m);
        }
    }
    Ok(Json(json!({ "items": out })))
}

#[derive(Deserialize)]
struct Action {
    action: String,
    #[serde(default)]
    note: String,
}

async fn admin_action(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<Action>) -> Res {
    let who: User = crate::more::admin(&app, &headers)?;
    let note = clean(&b.note, 300);
    let (m, strike, hidden_now) = {
        let db = app.db.lock().unwrap();
        let m = db.map(id).ok_or_else(|| not_found("No such item in the vault."))?;
        let status = m["status"].as_str().unwrap_or("").to_string();
        let hidden_from = m["hidden_from"].as_str().unwrap_or("").to_string();
        let mut strike = false;
        let mut hidden_now = false;
        match b.action.as_str() {
            "restore" => {
                // back to what it was before it was taken out (a pending one stays pending, for the usual review)
                let back = if hidden_from == "pending" { "pending" } else { "approved" };
                let was_out = status == "hidden" || status == "removed" || status == "withdrawn";
                if was_out {
                    db.vault_set_status(id, back, Some(""), &if note.is_empty() { "restored".to_string() } else { note.clone() });
                }
                db.vault_close_reports(id, if was_out { "restored" } else { "dismissed" }, who.id, &note);
            }
            "hide" => {
                if status != "approved" && status != "pending" {
                    return Err(bad("Only an approved or waiting item can be hidden."));
                }
                db.vault_set_status(id, "hidden", Some(&status), &if note.is_empty() { "hidden by an admin".to_string() } else { note.clone() });
                hidden_now = true;
            }
            "remove" => {
                if status == "removed" {
                    return Err(bad("It is removed already."));
                }
                db.vault_set_status(id, "removed", Some(if status == "hidden" || status == "withdrawn" { hidden_from.as_str() } else { status.as_str() }), &if note.is_empty() { "removed by an admin".to_string() } else { note.clone() });
                strike = db.vault_close_reports(id, "removed", who.id, &note).1;
                hidden_now = true;
            }
            _ => return Err(bad("restore, hide or remove.")),
        }
        (m, strike, hidden_now)
    };
    if hidden_now {
        drop_from_lobbies(&app, m["kind"].as_str().unwrap_or("map"), m["folder"].as_str().unwrap_or(""));
    }
    let strikes = app.db.lock().unwrap().vault_strikes(m["uploader_id"].as_i64().unwrap_or(0));
    println!("sc64-server: {} {} item {} ({}){}", who.name, b.action, id, m["folder"].as_str().unwrap_or(""), if strike { ": a copyright strike" } else { "" });
    Ok(Json(json!({ "ok": true, "strike": strike, "strikes": strikes })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mod_info_read() {
        let m = parse_mod_info("\u{feff}-- a mod\nname = \"My Mod\"\nuid = 'abc-123'\nversion = 1.2\nauthor = \"Someone\" -- me\ndescription = [[One\nTwo]]\nui_only = true,\nicon = \"/x.png\"\n");
        assert_eq!(m["name"], "My Mod");
        assert_eq!(m["uid"], "abc-123");
        assert_eq!(m["version"], "1.2");
        assert_eq!(m["author"], "Someone");
        assert_eq!(m["description"], "One Two");
        assert_eq!(m["ui_only"], "true");
        assert!(says_ui_only(&m) && !says_ui_only(&parse_mod_info("ui_only = false")) && !says_ui_only(&parse_mod_info("name = 'x'")));
        assert_eq!(version_of("1.2"), ("1.2".to_string(), 1));
        assert_eq!(version_of("12"), ("12".to_string(), 12));
        assert_eq!(version_of(""), ("1".to_string(), 1));
        assert!(valid_uid("e0ea6a95-5a8c-4d3b-8a32-3a24ba97e7a1") && !valid_uid("a b") && !valid_uid(""));
        assert!(looks_like_email("a@b.example") && !looks_like_email("a@b") && !looks_like_email("a b@c.example") && !looks_like_email("@b.example"));
    }
}
