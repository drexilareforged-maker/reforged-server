// Safety for open sign-up (server 0.6.0; all of it requested before sign-up opened without invite
// codes). Switches are files in the data folder, so an admin turns them on or off without a restart (sc64-server
// signup open|invite, shared-files approved|open):
//   <data>/open_signup         present: anyone may make an account (an invite code is still taken when given)
//   <data>/shared_files_open   present: a lobby passes on any map or mod its host has (as before 0.6.0); absent, the
//                              default: only maps from the vault (the vault's own copy) and mods an admin approved
//   <data>/names_blocked.txt   words (one a line, any case) no new account name may contain; the admin's own list
//   <data>/approved_mods.txt   the mods a lobby may pass on: "<content hash>  <name>" a line (sc64-server approve-mod)
//   <data>/mod_requests/       the last few mods a host tried to pass on that weren't approved, for an admin to look
//                              at (<content hash>.zip; sc64-server mod-requests lists them)
// A mod is known by its content, not its zip: the SHA-256 of every file's name and unpacked bytes, sorted by name, so
// the same mod zipped on another computer (other times in the zip) is the same mod, and no file can be changed
// without the hash changing.
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

/// New accounts from one address in a day, at most
pub const SIGNUPS_PER_DAY: usize = 3;
/// Mods kept for an admin to look at
pub const MOD_REQUESTS_KEPT: usize = 10;
/// A zip's unpacked size, at most (a "zip bomb" is refused)
const MAX_UNPACKED: u64 = 512 * 1024 * 1024;
/// Replays kept: this many days, and this many a player at most (the newest)
pub const REPLAY_DAYS: i64 = 90;
pub const REPLAYS_PER_PLAYER: i64 = 200;

/// Names nobody may take (they look like the server's own voice)
const RESERVED: &[&str] = &["admin", "administrator", "moderator", "mod", "server", "system", "reforged", "support", "staff", "official", "root", "owner", "dev", "developer"];

pub fn open_signup(data: &Path) -> bool {
    data.join("open_signup").is_file()
}

/// (0.7.7) Whether players may upload maps and mods to the vault (<data>/vault_uploads_open: `sc64-server vault-uploads on`).
/// Off, only admins add items (with the original's author, licence and a link to its source); the lists and downloads work as ever.
pub fn vault_uploads_open(data: &Path) -> bool {
    data.join("vault_uploads_open").is_file()
}

pub fn shared_files_open(data: &Path) -> bool {
    data.join("shared_files_open").is_file()
}

/// Err: why a new account may not take this name (a reserved name, or one with a blocked word in it)
pub fn name_allowed(data: &Path, name: &str) -> Result<(), String> {
    let low = name.to_ascii_lowercase();
    let bare: String = low.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if RESERVED.iter().any(|r| bare == *r) {
        return Err("That name is kept for the server. Pick another.".into());
    }
    // (0.7.0: the cuss filter's words, src/words.rs, in a name as a whole or in its parts)
    if crate::words::words(data).bad_name(name) {
        return Err("That name isn't allowed. Pick another.".into());
    }
    if let Ok(text) = std::fs::read_to_string(data.join("names_blocked.txt")) {
        for w in text.lines().map(|l| l.trim().to_ascii_lowercase()).filter(|w| !w.is_empty() && !w.starts_with('#')) {
            let wb: String = w.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            if !wb.is_empty() && bare.contains(&wb) {
                return Err("That name isn't allowed. Pick another.".into());
            }
        }
    }
    Ok(())
}

/// One more account made from `ip`; false when it already made SIGNUPS_PER_DAY in the last day
pub fn signup_allowed(made: &mut HashMap<String, Vec<Instant>>, ip: &str) -> bool {
    let now = Instant::now();
    made.retain(|_, v| {
        v.retain(|t| now.duration_since(*t) < Duration::from_secs(86_400));
        !v.is_empty()
    });
    made.get(ip).map(|v| v.len()).unwrap_or(0) < SIGNUPS_PER_DAY
}

pub fn signup_made(made: &mut HashMap<String, Vec<Instant>>, ip: &str) {
    made.entry(ip.to_string()).or_default().push(Instant::now());
}

/// (0.7.7) A zip's files unpacked: (name with / separators, bytes), folders left out, in the zip's order; the sizes capped
pub fn unpack_zip(d: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    if d.len() < 22 || &d[..4] != b"PK\x03\x04" {
        return Err("That isn't a zip file.".into());
    }
    let from = d.len().saturating_sub(22 + 65535);
    let eocd = (from..=d.len() - 22).rev().find(|&i| &d[i..i + 4] == b"PK\x05\x06").ok_or("The zip has no directory at its end.")?;
    let u16at = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]) as usize;
    let u32at = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]) as usize;
    let damaged = || "The zip is damaged.".to_string();
    let count = u16at(eocd + 10);
    let mut p = u32at(eocd + 16);
    let mut files: Vec<(String, Vec<u8>)> = Vec::with_capacity(count);
    let mut total: u64 = 0;
    for _ in 0..count {
        if p + 46 > d.len() || &d[p..p + 4] != b"PK\x01\x02" {
            return Err(damaged());
        }
        let method = u16at(p + 10);
        let (csize, usize_) = (u32at(p + 20), u32at(p + 24));
        let (n, extra, comment) = (u16at(p + 28), u16at(p + 30), u16at(p + 32));
        let local = u32at(p + 42);
        if p + 46 + n > d.len() {
            return Err(damaged());
        }
        let name = String::from_utf8_lossy(&d[p + 46..p + 46 + n]).replace('\\', "/");
        p += 46 + n + extra + comment;
        if name.ends_with('/') {
            continue;
        }
        if local + 30 > d.len() || &d[local..local + 4] != b"PK\x03\x04" {
            return Err(damaged());
        }
        let start = local + 30 + u16at(local + 26) + u16at(local + 28);
        if start + csize > d.len() {
            return Err(damaged());
        }
        total += usize_ as u64;
        if total > MAX_UNPACKED {
            return Err("The zip unpacks too large.".into());
        }
        let raw = &d[start..start + csize];
        let bytes = match method {
            0 => raw.to_vec(),
            8 => {
                let mut out = Vec::with_capacity(usize_.min(64 * 1024 * 1024));
                flate2::read::DeflateDecoder::new(raw).take(MAX_UNPACKED).read_to_end(&mut out).map_err(|_| damaged())?;
                if out.len() != usize_ {
                    return Err(damaged());
                }
                out
            }
            _ => return Err("The zip packs a file in a way this server doesn't read.".into()),
        };
        files.push((name, bytes));
    }
    Ok(files)
}

/// A zip's content hash: SHA-256 over each file's name and unpacked bytes, sorted by name (folders left out)
pub fn content_hash(d: &[u8]) -> Result<String, String> {
    Ok(hash_files(&unpack_zip(d)?))
}

/// (0.7.7) The same hash of files already unpacked (name, bytes)
pub fn hash_files(files: &[(String, Vec<u8>)]) -> String {
    let mut sorted: Vec<&(String, Vec<u8>)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = Sha256::new();
    for (name, bytes) in sorted {
        h.update(name.as_bytes());
        h.update([0u8]);
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    }
    h.finalize().iter().map(|b| format!("{:02x}", b)).collect()
}

/// The approved mods' content hashes
pub fn approved_mods(data: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(data.join("approved_mods.txt"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') {
                return None;
            }
            let mut it = l.splitn(2, char::is_whitespace);
            let hash = it.next()?.to_ascii_lowercase();
            Some((hash, it.next().unwrap_or("").trim().to_string()))
        })
        .collect()
}

pub fn mod_approved(data: &Path, hash: &str) -> bool {
    approved_mods(data).iter().any(|(h, _)| h == hash)
}

pub fn approve_mod(data: &Path, hash: &str, name: &str) -> Result<(), String> {
    if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("A content hash is 64 hex digits.".into());
    }
    if mod_approved(data, &hash.to_ascii_lowercase()) {
        return Ok(());
    }
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(data.join("approved_mods.txt")).map_err(|e| e.to_string())?;
    writeln!(f, "{}  {}", hash.to_ascii_lowercase(), name.replace(['\r', '\n'], " ")).map_err(|e| e.to_string())
}

/// A mod a host tried to pass on that isn't approved: kept (the newest MOD_REQUESTS_KEPT) for an admin to look at
pub fn keep_mod_request(data: &Path, hash: &str, name: &str, zip: &[u8]) {
    let dir = data.join("mod_requests");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = std::fs::write(dir.join(format!("{}.zip", hash)), zip);
    let _ = std::fs::write(dir.join(format!("{}.txt", hash)), name);
    let mut zips: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(&dir)
        .map(|r| {
            r.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().map(|x| x == "zip").unwrap_or(false))
                .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                .collect()
        })
        .unwrap_or_default();
    zips.sort();
    while zips.len() > MOD_REQUESTS_KEPT {
        let (_, p) = zips.remove(0);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(p.with_extension("txt"));
    }
}

/// The waiting mods: (content hash, name, bytes)
pub fn mod_requests(data: &Path) -> Vec<(String, String, u64)> {
    let dir = data.join("mod_requests");
    let mut out = Vec::new();
    if let Ok(r) = std::fs::read_dir(&dir) {
        for e in r.filter_map(|e| e.ok()) {
            let p = e.path();
            if p.extension().map(|x| x == "zip").unwrap_or(false) {
                let hash = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let name = std::fs::read_to_string(p.with_extension("txt")).unwrap_or_default();
                out.push((hash, name, e.metadata().map(|m| m.len()).unwrap_or(0)));
            }
        }
    }
    out.sort();
    out
}

/// The vault's own zip of an approved map in this folder, when there is one
pub fn vault_map_zip(db: &rusqlite::Connection, data: &Path, folder: &str) -> Option<Vec<u8>> {
    std::fs::read(vault_map_zip_path(db, data, folder)?).ok()
}

/// (0.7.8) Where that zip is kept (a vault map may be 512 MB now: a caller looks at its size before it reads it)
pub fn vault_map_zip_path(db: &rusqlite::Connection, data: &Path, folder: &str) -> Option<std::path::PathBuf> {
    let id: i64 = db
        .query_row("SELECT id FROM maps WHERE kind = 'map' AND folder = ?1 AND status = 'approved' ORDER BY version DESC, id DESC LIMIT 1", [folder], |r| r.get(0))
        .ok()?;
    Some(data.join("maps").join(format!("{}.zip", id)))
}

/// (0.7.7) An approved mod of the vault with this content hash: a lobby may pass it on as it may an approved_mods.txt one
pub fn vault_mod_approved(db: &rusqlite::Connection, hash: &str) -> bool {
    !hash.is_empty() && db.query_row("SELECT COUNT(*) FROM maps WHERE kind = 'mod' AND status = 'approved' AND content = ?1", [hash], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0
}

/// (0.7.7) The vault took this out after a report (hidden or removed): its content hash, or (no hash given: a map) its folder with no
/// approved copy left. A lobby never passes such files on.
pub fn vault_taken_out(db: &rusqlite::Connection, kind: &str, folder: &str, hash: Option<&str>) -> bool {
    let count = |sql: &str, p: &[&dyn rusqlite::ToSql]| db.query_row(sql, p, |r| r.get::<_, i64>(0)).unwrap_or(0);
    if let Some(h) = hash {
        return count("SELECT COUNT(*) FROM maps WHERE content = ?1 AND content != '' AND status IN ('hidden', 'removed')", &[&h]) > 0;
    }
    count("SELECT COUNT(*) FROM maps WHERE kind = ?1 AND folder = ?2 AND status IN ('hidden', 'removed')", &[&kind, &folder]) > 0
        && count("SELECT COUNT(*) FROM maps WHERE kind = ?1 AND folder = ?2 AND status = 'approved'", &[&kind, &folder]) == 0
}

/// Old replays let go: older than REPLAY_DAYS, or past a player's REPLAYS_PER_PLAYER newest. Returns how many.
pub fn prune_replays(db: &rusqlite::Connection, data: &Path) -> usize {
    let cutoff = crate::db::now() - REPLAY_DAYS * 86_400;
    let mut ids: Vec<i64> = Vec::new();
    if let Ok(mut st) = db.prepare("SELECT id FROM replays WHERE created < ?1 AND id NOT IN (SELECT replay_id FROM rsurv_runs WHERE keep = 1 AND replay_id IS NOT NULL UNION SELECT replay_id FROM camp_runs WHERE keep = 1 AND replay_id IS NOT NULL)") {
        if let Ok(rows) = st.query_map([cutoff], |r| r.get::<_, i64>(0)) {
            ids.extend(rows.filter_map(|r| r.ok()));
        }
    }
    if let Ok(mut st) = db.prepare(
        "SELECT id FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY user_id ORDER BY created DESC, id DESC) AS n FROM replays) WHERE n > ?1 AND id NOT IN (SELECT replay_id FROM rsurv_runs WHERE keep = 1 AND replay_id IS NOT NULL UNION SELECT replay_id FROM camp_runs WHERE keep = 1 AND replay_id IS NOT NULL)",
    ) {
        if let Ok(rows) = st.query_map([REPLAYS_PER_PLAYER], |r| r.get::<_, i64>(0)) {
            ids.extend(rows.filter_map(|r| r.ok()));
        }
    }
    ids.sort();
    ids.dedup();
    for id in &ids {
        let _ = db.execute("DELETE FROM replays WHERE id = ?1", [id]);
        let _ = db.execute("DELETE FROM replay_access WHERE replay_id = ?1", [id]);
        let _ = std::fs::remove_file(data.join("replays").join(format!("{}.SCFAReplay", id)));
    }
    ids.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let d = std::env::temp_dir().join(format!("sc64-safety-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(name_allowed(&d, "Admin").is_err());
        assert!(name_allowed(&d, "S_y_s_t_e_m").is_err());
        assert!(name_allowed(&d, "Alice").is_ok());
        std::fs::write(d.join("names_blocked.txt"), "# words\nbadword\n").unwrap();
        assert!(name_allowed(&d, "xxBadWordxx").is_err());
        assert!(name_allowed(&d, "Bob").is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn signups_capped() {
        let mut m = HashMap::new();
        for _ in 0..SIGNUPS_PER_DAY {
            assert!(signup_allowed(&mut m, "1.2.3.4"));
            signup_made(&mut m, "1.2.3.4");
        }
        assert!(!signup_allowed(&mut m, "1.2.3.4"));
        assert!(signup_allowed(&mut m, "5.6.7.8"));
    }

    // a zip by hand: stored files, then the same files deflated and in another order: the same content hash
    fn zip(files: &[(&str, &[u8])], deflate: bool) -> Vec<u8> {
        use std::io::Write;
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in files {
            let packed = if deflate {
                let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            } else {
                data.to_vec()
            };
            let off = out.len() as u32;
            let method: u16 = if deflate { 8 } else { 0 };
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&[20, 0, 0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 8]);
            out.extend_from_slice(&(packed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&packed);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 8]);
            central.extend_from_slice(&(packed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 12]);
            central.extend_from_slice(&off.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    #[test]
    fn content_hash_ignores_packing_and_order() {
        let a = zip(&[("m/mod_info.lua", b"name = 'x'"), ("m/a.lua", b"print(1)")], false);
        let b = zip(&[("m/a.lua", b"print(1)"), ("m/mod_info.lua", b"name = 'x'")], true);
        let c = zip(&[("m/a.lua", b"print(2)"), ("m/mod_info.lua", b"name = 'x'")], true);
        assert_eq!(content_hash(&a).unwrap(), content_hash(&b).unwrap());
        assert_ne!(content_hash(&a).unwrap(), content_hash(&c).unwrap());
    }
}
