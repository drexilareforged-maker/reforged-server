// The server's lasting records, in one SQLite file (<data>/sc64.db): accounts, invite codes, sign-in tokens and the
// replay vault's index (the replays' files sit beside it in <data>/replays). Lobbies are not here: they live only
// while their players are in them (lobby.rs).
use rand::Rng;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::Path;

pub const TOKEN_DAYS: i64 = 30;
/// (0.9.8) A name is changed once in this time at most (the first change at any time)
pub const NAME_EVERY: i64 = 30 * 86_400;
/// (0.9.8) A player's page says "formerly" for this long after a change
pub const FORMERLY: i64 = 60 * 86_400;

#[derive(Clone, Debug, serde::Serialize)]
pub struct User {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Replay {
    pub id: i64,
    pub title: String,
    pub map: String,
    pub players: String,
    pub uploader: String,
    pub size: i64,
    pub sha256: String,
    pub created: i64,
}

pub struct Db {
    pub(crate) conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    pass TEXT NOT NULL,
    created INTEGER NOT NULL,
    banned INTEGER NOT NULL DEFAULT 0,
    invite TEXT
);
CREATE TABLE IF NOT EXISTS invites (
    code TEXT PRIMARY KEY,
    created INTEGER NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    used_by INTEGER,
    used_at INTEGER
);
CREATE TABLE IF NOT EXISTS tokens (
    hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL,
    created INTEGER NOT NULL,
    expires INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS replays (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL,
    title TEXT NOT NULL,
    map TEXT NOT NULL,
    players TEXT NOT NULL,
    size INTEGER NOT NULL,
    sha256 TEXT NOT NULL UNIQUE,
    created INTEGER NOT NULL,
    game TEXT UNIQUE
);
-- (0.9.8) the names accounts had before, and until when: kept for their account for good, nobody else takes one
CREATE TABLE IF NOT EXISTS old_names (
    user_id INTEGER NOT NULL,
    name TEXT NOT NULL COLLATE NOCASE,
    at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS old_names_name ON old_names (name);
CREATE INDEX IF NOT EXISTS old_names_user ON old_names (user_id, at);
";

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn sha256_hex(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

// (codes people type: no 0/O, 1/I/L)
pub const CODE_LETTERS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

pub fn random_code(len: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..len).map(|_| CODE_LETTERS[rng.gen_range(0..CODE_LETTERS.len())] as char).collect()
}

/// A name players see: 3 to 20 letters, digits, `_` or `-`.
pub fn valid_name(name: &str) -> bool {
    (3..=20).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl Db {
    pub fn open(dir: &Path) -> Result<Db, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {}", dir.display(), e))?;
        let conn = Connection::open(dir.join("sc64.db")).map_err(|e| format!("cannot open the database: {}", e))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;").map_err(|e| e.to_string())?;
        conn.execute_batch(SCHEMA).map_err(|e| format!("cannot set up the database: {}", e))?;
        crate::records::migrate(&conn)?;
        crate::chat::migrate(&conn)?;
        crate::survival::migrate(&conn)?;
        crate::campaign::migrate(&conn)?;
        crate::emblems::migrate(&conn)?;
        Ok(Db { conn })
    }

    /// Every account's name, oldest first (0.7.0: `sc64-server bad-names`)
    pub fn user_names(&self) -> Vec<String> {
        let mut st = self.conn.prepare("SELECT name FROM users ORDER BY id").unwrap();
        st.query_map([], |r| r.get(0)).unwrap().filter_map(Result::ok).collect()
    }

    /// `n` new invite codes (XXXX-XXXX), each good for one account.
    pub fn make_invites(&self, n: usize, note: &str) -> Vec<String> {
        let mut out = Vec::new();
        while out.len() < n {
            let code = format!("{}-{}", random_code(4), random_code(4));
            if self.conn.execute("INSERT OR IGNORE INTO invites (code, created, note) VALUES (?1, ?2, ?3)", params![code, now(), note]).unwrap_or(0) == 1 {
                out.push(code);
            }
        }
        out
    }

    /// The invite codes: (code, note, used by whom).
    pub fn invites(&self) -> Vec<(String, String, Option<String>)> {
        let mut st = self.conn.prepare("SELECT i.code, i.note, u.name FROM invites i LEFT JOIN users u ON u.id = i.used_by ORDER BY i.created").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().filter_map(Result::ok).collect()
    }

    /// A new account, its invite used up. Err: the reason, for the player.
    /// (0.6.0: `invite` None when sign-up is open and none was given; the account's invite is then NULL)
    pub fn signup(&mut self, invite: Option<&str>, name: &str, pass_hash: &str) -> Result<User, String> {
        let invite: Option<String> = invite.map(|i| i.trim().to_ascii_uppercase());
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        if let Some(invite) = &invite {
            let used: Option<Option<i64>> =
                tx.query_row("SELECT used_by FROM invites WHERE code = ?1", params![invite], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
            match used {
                None => return Err("That invite code doesn't exist.".into()),
                Some(Some(_)) => return Err("That invite code has been used already.".into()),
                Some(None) => {}
            }
        }
        let taken: Option<i64> = tx.query_row("SELECT id FROM users WHERE name = ?1", params![name], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
        let kept: Option<i64> = tx.query_row("SELECT user_id FROM old_names WHERE name = ?1", params![name], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
        if taken.is_some() || kept.is_some() {
            return Err("That name is taken.".into());
        }
        tx.execute("INSERT INTO users (name, pass, created, invite) VALUES (?1, ?2, ?3, ?4)", params![name, pass_hash, now(), invite])
            .map_err(|e| e.to_string())?;
        let id = tx.last_insert_rowid();
        if let Some(invite) = &invite {
            tx.execute("UPDATE invites SET used_by = ?1, used_at = ?2 WHERE code = ?3", params![id, now(), invite]).map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(User { id, name: name.to_string() })
    }

    /// (0.9.8) When the account may change its name again (unix seconds); 0: now
    pub fn name_from(&self, user_id: i64) -> i64 {
        let last: Option<i64> = self.conn.query_row("SELECT MAX(at) FROM old_names WHERE user_id = ?1", params![user_id], |r| r.get(0)).unwrap_or(None);
        last.map(|t| t + NAME_EVERY).filter(|t| *t > now()).unwrap_or(0)
    }

    /// (0.9.8) The account's name changed; the one before stays kept for it (the caller has checked valid_name and
    /// safety::name_allowed). Err: the reason, for the player.
    pub fn rename(&mut self, user_id: i64, name: &str) -> Result<User, String> {
        let from = self.name_from(user_id);
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        let had: String = tx.query_row("SELECT name FROM users WHERE id = ?1", params![user_id], |r| r.get(0)).map_err(|e| e.to_string())?;
        if had == name {
            return Err("That's your name already.".into());
        }
        if from > 0 {
            let day: String = tx.query_row("SELECT strftime('%Y-%m-%d %H:%M', ?1, 'unixepoch')", params![from], |r| r.get(0)).map_err(|e| e.to_string())?;
            return Err(format!("A name can be changed once in 30 days. You can change yours again from {} UTC.", day));
        }
        let others: i64 = tx
            .query_row("SELECT (SELECT COUNT(*) FROM users WHERE name = ?1 AND id != ?2) + (SELECT COUNT(*) FROM old_names WHERE name = ?1 AND user_id != ?2)", params![name, user_id], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if others > 0 {
            return Err("That name is taken.".into());
        }
        tx.execute("INSERT INTO old_names (user_id, name, at) VALUES (?1, ?2, ?3)", params![user_id, had, now()]).map_err(|e| e.to_string())?;
        tx.execute("UPDATE users SET name = ?1 WHERE id = ?2", params![name, user_id]).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(User { id: user_id, name: name.to_string() })
    }

    /// (0.9.8) The other names the account had in the last FORMERLY seconds, the newest first
    pub fn formerly(&self, user: &User) -> Vec<String> {
        let mut st = self.conn.prepare("SELECT name FROM old_names WHERE user_id = ?1 AND at > ?2 ORDER BY at DESC").unwrap();
        let mut out: Vec<String> = Vec::new();
        for n in st.query_map(params![user.id, now() - FORMERLY], |r| r.get::<_, String>(0)).unwrap().filter_map(Result::ok) {
            if !n.eq_ignore_ascii_case(&user.name) && !out.iter().any(|o| o.eq_ignore_ascii_case(&n)) {
                out.push(n);
            }
        }
        out
    }

    /// The account by name: (user, its password hash, why it may not sign in: a ban, for the player; None: it may).
    pub fn user_by_name(&self, name: &str) -> Option<(User, String, Option<String>)> {
        self.conn
            .query_row("SELECT id, name, pass, banned, ban_until, ban_reason FROM users WHERE name = ?1", params![name], |r| {
                let (banned, until, reason): (i64, i64, String) = (r.get(3)?, r.get(4)?, r.get(5)?);
                let why = crate::records::ban_text(banned != 0, until, &reason);
                Ok((User { id: r.get(0)?, name: r.get(1)? }, r.get::<_, String>(2)?, why))
            })
            .optional()
            .ok()
            .flatten()
    }

    /// A new sign-in token for the account. Only its hash is kept.
    pub fn new_token(&self, user_id: i64) -> String {
        let token = hex(&rand::thread_rng().gen::<[u8; 32]>());
        let _ = self.conn.execute(
            "INSERT INTO tokens (hash, user_id, created, expires) VALUES (?1, ?2, ?3, ?4)",
            params![sha256_hex(&token), user_id, now(), now() + TOKEN_DAYS * 86400],
        );
        let _ = self.conn.execute("DELETE FROM tokens WHERE expires < ?1", params![now()]);
        token
    }

    /// The account a token signs in, unless it has expired or the account is banned.
    pub fn user_by_token(&self, token: &str) -> Option<User> {
        self.conn
            .query_row(
                "SELECT u.id, u.name FROM tokens t JOIN users u ON u.id = t.user_id WHERE t.hash = ?1 AND t.expires > ?2 AND u.banned = 0 AND u.ban_until <= ?2",
                params![sha256_hex(token), now()],
                |r| Ok(User { id: r.get(0)?, name: r.get(1)? }),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn drop_token(&self, token: &str) {
        let _ = self.conn.execute("DELETE FROM tokens WHERE hash = ?1", params![sha256_hex(token)]);
    }

    /// Every account: (user, banned, created).
    pub fn users(&self) -> Vec<(User, bool, i64)> {
        let mut st = self.conn.prepare("SELECT id, name, banned, created FROM users ORDER BY id").unwrap();
        st.query_map([], |r| Ok((User { id: r.get(0)? , name: r.get(1)? }, r.get::<_, i64>(2)? != 0, r.get(3)?)))
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    }

    /// Ban (for good) or unban by name; a ban also signs the account out everywhere. False: no such account. An unban
    /// also ends a ban for some days (records.rs ban).
    pub fn set_banned(&self, name: &str, banned: bool) -> bool {
        let n = if banned {
            self.conn.execute("UPDATE users SET banned = 1 WHERE name = ?1", params![name]).unwrap_or(0)
        } else {
            self.conn.execute("UPDATE users SET banned = 0, ban_until = 0, ban_reason = '' WHERE name = ?1", params![name]).unwrap_or(0)
        };
        if n > 0 && banned {
            let _ = self.conn.execute("DELETE FROM tokens WHERE user_id = (SELECT id FROM users WHERE name = ?1)", params![name]);
        }
        n > 0
    }

    /// A replay put in the vault: Ok(its id, whether this file is to be kept as that replay's). An exact copy
    /// already there gives that one's id. `game` (an online game's own id): one replay a game, every player's
    /// launcher sends its own, and the longest is kept (the player who stayed to the end).
    pub fn add_replay(&self, user_id: i64, title: &str, map: &str, players: &str, size: i64, sha256: &str, game: Option<&str>) -> Result<(i64, bool), String> {
        if let Some(id) = self.conn.query_row("SELECT id FROM replays WHERE sha256 = ?1", params![sha256], |r| r.get(0)).optional().map_err(|e| e.to_string())? {
            return Ok((id, false));
        }
        if let Some(game) = game {
            let had: Option<(i64, i64)> =
                self.conn.query_row("SELECT id, size FROM replays WHERE game = ?1", params![game], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(|e| e.to_string())?;
            if let Some((id, had_size)) = had {
                if size <= had_size {
                    return Ok((id, false));
                }
                self.conn
                    .execute("UPDATE replays SET user_id = ?1, size = ?2, sha256 = ?3, created = ?4 WHERE id = ?5", params![user_id, size, sha256, now(), id])
                    .map_err(|e| e.to_string())?;
                return Ok((id, true));
            }
        }
        self.conn
            .execute(
                "INSERT INTO replays (user_id, title, map, players, size, sha256, created, game, public_from) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                // (0.8.1) an online game's replay is public from its upload; a hand upload never is
                params![user_id, title, map, players, size, sha256, now(), game, game.map(|_| now())],
            )
            .map_err(|e| e.to_string())?;
        Ok((self.conn.last_insert_rowid(), true))
    }

    pub fn drop_replay(&self, id: i64) {
        let _ = self.conn.execute("DELETE FROM replays WHERE id = ?1", params![id]);
    }

    /// The vault's newest replays, `limit` at most.
    pub fn replays(&self, limit: i64) -> Vec<Replay> {
        let mut st = self
            .conn
            .prepare("SELECT r.id, r.title, r.map, r.players, u.name, r.size, r.sha256, r.created FROM replays r JOIN users u ON u.id = r.user_id ORDER BY r.id DESC LIMIT ?1")
            .unwrap();
        st.query_map(params![limit], |r| {
            Ok(Replay { id: r.get(0)?, title: r.get(1)?, map: r.get(2)?, players: r.get(3)?, uploader: r.get(4)?, size: r.get(5)?, sha256: r.get(6)?, created: r.get(7)? })
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    pub fn replay(&self, id: i64) -> Option<Replay> {
        self.conn
            .query_row(
                "SELECT r.id, r.title, r.map, r.players, u.name, r.size, r.sha256, r.created FROM replays r JOIN users u ON u.id = r.user_id WHERE r.id = ?1",
                params![id],
                |r| Ok(Replay { id: r.get(0)?, title: r.get(1)?, map: r.get(2)?, players: r.get(3)?, uploader: r.get(4)?, size: r.get(5)?, sha256: r.get(6)?, created: r.get(7)? }),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// How many replays an account put in the vault today (the upload limit).
    pub fn replays_today(&self, user_id: i64) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM replays WHERE user_id = ?1 AND created > ?2", params![user_id, now() - 86400], |r| r.get(0))
            .unwrap_or(0)
    }
}
