// The server's records added in 0.4.0 (2026-12-01): online games and how they ended (the match history, the
// ratings), players' reports of one another, the map vault, timed bans and mutes, admins. In the same SQLite file as
// db.rs; an older database gains the new columns and tables on its first start (migrate), and keeps everything it had.
use crate::db::{now, Db, User};
use crate::ratings::Rating;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS games (
    id INTEGER PRIMARY KEY,
    game TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    map TEXT NOT NULL,
    started INTEGER NOT NULL,
    ended INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'playing',
    rated INTEGER NOT NULL DEFAULT 0,
    why TEXT NOT NULL DEFAULT '',
    beats INTEGER NOT NULL DEFAULT 0,
    mods INTEGER NOT NULL DEFAULT 0,
    resumed INTEGER NOT NULL DEFAULT 0,
    replay_id INTEGER
);
CREATE TABLE IF NOT EXISTS game_armies (
    game_id INTEGER NOT NULL,
    army INTEGER NOT NULL,
    user_id INTEGER,
    name TEXT NOT NULL,
    ai TEXT NOT NULL DEFAULT '',
    team INTEGER NOT NULL DEFAULT 0,
    faction INTEGER NOT NULL DEFAULT 0,
    result TEXT NOT NULL DEFAULT '',
    before INTEGER,
    after INTEGER,
    PRIMARY KEY (game_id, army)
);
CREATE INDEX IF NOT EXISTS game_armies_user ON game_armies (user_id);
CREATE TABLE IF NOT EXISTS game_reports (
    game_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    results TEXT NOT NULL,
    beats INTEGER NOT NULL DEFAULT 0,
    at INTEGER NOT NULL,
    PRIMARY KEY (game_id, user_id)
);
CREATE TABLE IF NOT EXISTS reports (
    id INTEGER PRIMARY KEY,
    by_user INTEGER NOT NULL,
    about_user INTEGER NOT NULL,
    reason TEXT NOT NULL,
    context TEXT NOT NULL DEFAULT '',
    chat TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    done INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS replay_access (
    replay_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    PRIMARY KEY (replay_id, user_id)
);
CREATE TABLE IF NOT EXISTS friends (
    user_id INTEGER NOT NULL,
    friend_id INTEGER NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (user_id, friend_id)
);
CREATE TABLE IF NOT EXISTS crashes (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL,
    build TEXT NOT NULL DEFAULT '',
    launcher TEXT NOT NULL DEFAULT '',
    note TEXT NOT NULL DEFAULT '',
    size INTEGER NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS maps (
    id INTEGER PRIMARY KEY,
    folder TEXT NOT NULL,
    name TEXT NOT NULL,
    author TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    players INTEGER NOT NULL DEFAULT 0,
    size TEXT NOT NULL DEFAULT '',
    version INTEGER NOT NULL DEFAULT 1,
    uploader INTEGER NOT NULL,
    permission TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    bytes INTEGER NOT NULL,
    sha256 TEXT NOT NULL UNIQUE,
    created INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    review TEXT NOT NULL DEFAULT '',
    downloads INTEGER NOT NULL DEFAULT 0,
    preview INTEGER NOT NULL DEFAULT 0
);
-- (0.7.7) the vault's reports of a map or mod (any account may report; a copyright notice carries the DMCA-style statements)
CREATE TABLE IF NOT EXISTS vault_reports (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL,
    reporter INTEGER NOT NULL,
    reason TEXT NOT NULL,
    details TEXT NOT NULL DEFAULT '',
    work TEXT NOT NULL DEFAULT '',
    contact TEXT NOT NULL DEFAULT '',
    signature TEXT NOT NULL DEFAULT '',
    good_faith INTEGER NOT NULL DEFAULT 0,
    authorised INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    outcome TEXT NOT NULL DEFAULT '',
    resolved_by INTEGER NOT NULL DEFAULT 0,
    resolved_at INTEGER NOT NULL DEFAULT 0,
    admin_note TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS vault_reports_item ON vault_reports (item_id);
-- (0.7.7) an uploader's counter-notice to one report
CREATE TABLE IF NOT EXISTS vault_counters (
    id INTEGER PRIMARY KEY,
    report_id INTEGER NOT NULL UNIQUE,
    item_id INTEGER NOT NULL,
    uploader INTEGER NOT NULL,
    body TEXT NOT NULL,
    name TEXT NOT NULL,
    contact TEXT NOT NULL,
    good_faith INTEGER NOT NULL DEFAULT 0,
    accurate INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL
);
";

/// (0.8.1) How long after the 0.8.1 migration the online games' replays already stored become public: three days
pub const PUBLIC_AFTER: i64 = 72 * 3600;

/// (0.8.1) What a search asks of the replay vault (api.rs `GET /api/v1/replays`)
#[derive(Default)]
pub struct ReplayFilter<'a> {
    pub q: &'a str,
    pub player: &'a str,
    pub map: &'a str,
    pub days: i64,
    pub min_minutes: f64,
    pub limit: i64,
    pub offset: i64,
    pub online: bool,
    pub since: i64,
    pub until: i64,
}

/// (0.8.1) SQL: replay `r` is public at the time `now_param` (a bound parameter): an online game's, from its public_from,
/// the game recorded with its seated accounts, and none of those accounts has turned sharing off. A game with no seated
/// account recorded is not public.
pub fn public_sql(now_param: &str) -> String {
    format!(
        "(r.game IS NOT NULL AND r.public_from IS NOT NULL AND r.public_from <= {now}
          AND EXISTS (SELECT 1 FROM games pg JOIN game_armies px ON px.game_id = pg.id WHERE pg.game = r.game AND px.user_id IS NOT NULL)
          AND NOT EXISTS (SELECT 1 FROM games pg JOIN game_armies px ON px.game_id = pg.id JOIN users pu ON pu.id = px.user_id
                          WHERE pg.game = r.game AND pu.share_replays = 0))",
        now = now_param
    )
}

pub(crate) fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let mut st = match conn.prepare(&format!("PRAGMA table_info({})", table)) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let names: Vec<String> = st.query_map([], |r| r.get::<_, String>(1)).map(|i| i.filter_map(Result::ok).collect()).unwrap_or_default();
    names.iter().any(|n| n.eq_ignore_ascii_case(column))
}

/// The columns and tables of 0.4.0, added to a database made by an older server.
pub fn migrate(conn: &Connection) -> Result<(), String> {
    let add = |table: &str, column: &str, decl: &str| -> Result<(), String> {
        if !has_column(conn, table, column) {
            conn.execute_batch(&format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, decl)).map_err(|e| format!("cannot add {}.{}: {}", table, column, e))?;
        }
        Ok(())
    };
    add("users", "admin", "INTEGER NOT NULL DEFAULT 0")?;
    add("users", "muted_until", "INTEGER NOT NULL DEFAULT 0")?;
    add("users", "ban_until", "INTEGER NOT NULL DEFAULT 0")?;
    add("users", "ban_reason", "TEXT NOT NULL DEFAULT ''")?;
    add("users", "mu", &format!("REAL NOT NULL DEFAULT {}", crate::ratings::MU))?;
    add("users", "sigma", &format!("REAL NOT NULL DEFAULT {}", crate::ratings::SIGMA))?;
    add("users", "rated", "INTEGER NOT NULL DEFAULT 0")?;
    add("users", "last_seen", "INTEGER NOT NULL DEFAULT 0")?;
    add("replays", "beats", "INTEGER NOT NULL DEFAULT 0")?;
    // (0.8.1) an account's choice to share its online games' replays (and live watching) with every signed-in player
    add("users", "share_replays", "INTEGER NOT NULL DEFAULT 1")?;
    // (0.8.1) when an online game's replay becomes public (NULL: never: a hand upload, a survival run). The replays
    // already stored become public PUBLIC_AFTER after this migration; new ones from their upload (db.rs add_replay).
    // One transaction, so a start cut off in the middle does it all again.
    if !has_column(conn, "replays", "public_from") {
        conn.execute_batch(&format!(
            "BEGIN; ALTER TABLE replays ADD COLUMN public_from INTEGER; UPDATE replays SET public_from = {} WHERE game IS NOT NULL; COMMIT;",
            now() + PUBLIC_AFTER
        ))
        .map_err(|e| format!("cannot add replays.public_from: {}", e))?;
    }
    // (0.9.4) the country whose flag a player chose to show: two letters, '' for none, NULL while they have not said
    add("users", "country", "TEXT")?;
    add("users", "reset_hash", "TEXT NOT NULL DEFAULT ''")?;
    add("users", "reset_until", "INTEGER NOT NULL DEFAULT 0")?;
    conn.execute_batch(SCHEMA).map_err(|e| format!("cannot set up the tables: {}", e))?;
    // (0.7.7) the vault takes mods too, and records the upload terms, the uploader's licence choice and what a report did
    add("maps", "kind", "TEXT NOT NULL DEFAULT 'map'")?;
    add("maps", "uid", "TEXT NOT NULL DEFAULT ''")?;
    add("maps", "content", "TEXT NOT NULL DEFAULT ''")?;
    add("maps", "unpacked", "INTEGER NOT NULL DEFAULT 0")?;
    add("maps", "files", "INTEGER NOT NULL DEFAULT 0")?;
    add("maps", "terms_version", "TEXT NOT NULL DEFAULT ''")?;
    add("maps", "terms_at", "INTEGER NOT NULL DEFAULT 0")?;
    add("maps", "licence", "TEXT NOT NULL DEFAULT ''")?;
    add("maps", "hidden_from", "TEXT NOT NULL DEFAULT ''")?;
    add("maps", "status_at", "INTEGER NOT NULL DEFAULT 0")?;
    add("maps", "version_text", "TEXT NOT NULL DEFAULT ''")?;
    // (the admins' own additions, credited: the original author, the licence the original is under, a link to the source)
    add("maps", "orig_author", "TEXT NOT NULL DEFAULT ''")?;
    add("maps", "licence_name", "TEXT NOT NULL DEFAULT ''")?;
    add("maps", "source_url", "TEXT NOT NULL DEFAULT ''")?;
    // (0.9.2) a mod that changes only the interface (1), one that changes the game (0), not known yet (-1)
    add("maps", "ui_only", "INTEGER NOT NULL DEFAULT -1")?;
    // (0.9.2) a replay's mods by name and the build it was played on, as JSON ('': not read yet), and what each player's
    // rating was as the game began (NULL for games before 0.9.2: the rated ones have `before`)
    add("replays", "about", "TEXT NOT NULL DEFAULT ''")?;
    add("game_armies", "at_start", "INTEGER")?;
    // (0.9.9, TODO 300) an online game with cheats on: never rated (games.rs); the games before had none
    add("games", "cheats", "INTEGER NOT NULL DEFAULT 0")?;
    // lookups by content hash, by mod uid and by folder
    conn.execute_batch("CREATE INDEX IF NOT EXISTS maps_content ON maps (content); CREATE INDEX IF NOT EXISTS maps_uid ON maps (uid); CREATE INDEX IF NOT EXISTS maps_folder ON maps (folder);")
        .map_err(|e| format!("cannot index the vault: {}", e))?;
    conn.execute_batch(SCHEMA).map_err(|e| format!("cannot set up the new tables: {}", e))?;
    Ok(())
}

/// (0.7.7) What the vault is told of a new map or mod
pub struct NewItem<'a> {
    pub kind: &'a str,
    pub folder: &'a str,
    pub name: &'a str,
    pub author: &'a str,
    pub description: &'a str,
    pub players: i64,
    pub size: &'a str,
    pub version: i64,
    /// A mod's version as its mod_info.lua writes it ("1.2"); a map's is empty
    pub version_text: &'a str,
    pub uploader: i64,
    pub permission: &'a str,
    pub note: &'a str,
    pub bytes: i64,
    pub sha256: &'a str,
    pub uid: &'a str,
    pub content: &'a str,
    pub unpacked: i64,
    pub files: i64,
    pub terms_version: &'a str,
    pub licence: &'a str,
    /// An admin's own addition: the original's author, the licence it is under (its name) and a link to its source; empty otherwise
    pub orig_author: &'a str,
    pub licence_name: &'a str,
    pub source_url: &'a str,
    /// "approved" for an admin's addition (the admin is the one who looks), else "pending"
    pub status: &'a str,
}

/// Text searched for with LIKE: its own % _ and \ taken as themselves (the queries say ESCAPE '\\').
fn like_escaped(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// What a banned player is told at sign-in; None when the account isn't banned now.
pub fn ban_text(forever: bool, until: i64, reason: &str) -> Option<String> {
    let why = if reason.trim().is_empty() { String::new() } else { format!(" Reason: {}", reason.trim()) };
    if forever {
        Some(format!("This account is banned.{}", why))
    } else if until > now() {
        let days = ((until - now()) as f64 / 86400.0).ceil() as i64;
        Some(format!("This account is banned for {} more day{}.{}", days, if days == 1 { "" } else { "s" }, why))
    } else {
        None
    }
}

/// One army of an online game as it was launched: its place in the game (1, 2, ...), the player's account (None for
/// an AI), the name it played under, the AI's key, its team (0: free for all) and faction (0: random).
#[derive(Clone, Debug)]
pub struct Army {
    pub army: i64,
    pub user_id: Option<i64>,
    pub name: String,
    pub ai: String,
    pub team: i64,
    pub faction: i64,
}

#[derive(Clone, Debug)]
pub struct GameRow {
    pub id: i64,
    pub game: String,
    pub name: String,
    pub map: String,
    pub started: i64,
    pub ended: i64,
    pub status: String,
    pub rated: bool,
    pub why: String,
    pub beats: i64,
    pub mods: i64,
    pub resumed: bool,
    pub replay_id: Option<i64>,
    pub cheats: bool,
}

fn game_row(r: &rusqlite::Row) -> rusqlite::Result<GameRow> {
    Ok(GameRow {
        id: r.get(0)?, game: r.get(1)?, name: r.get(2)?, map: r.get(3)?, started: r.get(4)?, ended: r.get(5)?, status: r.get(6)?,
        rated: r.get::<_, i64>(7)? != 0, why: r.get(8)?, beats: r.get(9)?, mods: r.get(10)?, resumed: r.get::<_, i64>(11)? != 0, replay_id: r.get(12)?, cheats: r.get::<_, i64>(13)? != 0,
    })
}

const GAME_COLS: &str = "id, game, name, map, started, ended, status, rated, why, beats, mods, resumed, replay_id, cheats";

/// (the time of a game's start or end, as the launcher shows it: seconds since 1970)
fn armies_json(armies: &[(Army, String, Option<i64>, Option<i64>)]) -> Value {
    json!(armies
        .iter()
        .map(|(a, result, before, after)| json!({ "army": a.army, "user": a.user_id, "name": a.name, "ai": a.ai, "team": a.team, "faction": a.faction,
            "result": result, "before": before, "after": after }))
        .collect::<Vec<_>>())
}

impl Db {
    // --- moderation ---

    /// A ban for `days` (0: for good) with its reason, shown at sign-in; the account is signed out everywhere.
    pub fn ban(&self, name: &str, days: i64, reason: &str) -> bool {
        let n = if days <= 0 {
            self.conn.execute("UPDATE users SET banned = 1, ban_reason = ?1 WHERE name = ?2", params![reason, name]).unwrap_or(0)
        } else {
            self.conn.execute("UPDATE users SET ban_until = ?1, ban_reason = ?2 WHERE name = ?3", params![now() + days * 86400, reason, name]).unwrap_or(0)
        };
        if n > 0 {
            let _ = self.conn.execute("DELETE FROM tokens WHERE user_id = (SELECT id FROM users WHERE name = ?1)", params![name]);
        }
        n > 0
    }

    /// No chat in lobbies for `hours` (0: the mute ends).
    pub fn mute(&self, name: &str, hours: i64) -> bool {
        let until = if hours <= 0 { 0 } else { now() + hours * 3600 };
        self.conn.execute("UPDATE users SET muted_until = ?1 WHERE name = ?2", params![until, name]).unwrap_or(0) > 0
    }

    /// Until when the account may not chat (0 or a past time: it may).
    pub fn muted_until(&self, user_id: i64) -> i64 {
        self.conn.query_row("SELECT muted_until FROM users WHERE id = ?1", params![user_id], |r| r.get(0)).unwrap_or(0)
    }

    pub fn set_admin(&self, name: &str, on: bool) -> bool {
        self.conn.execute("UPDATE users SET admin = ?1 WHERE name = ?2", params![on as i64, name]).unwrap_or(0) > 0
    }

    pub fn is_admin(&self, user_id: i64) -> bool {
        self.conn.query_row("SELECT admin FROM users WHERE id = ?1", params![user_id], |r| r.get::<_, i64>(0)).unwrap_or(0) != 0
    }

    /// The account with this name, or (0.9.8) the one that had it before: its id and its name now
    pub fn user_id(&self, name: &str) -> Option<User> {
        let sql = "SELECT id, name FROM users WHERE id = COALESCE((SELECT id FROM users WHERE name = ?1), (SELECT user_id FROM old_names WHERE name = ?1))";
        self.conn.query_row(sql, params![name], |r| Ok(User { id: r.get(0)?, name: r.get(1)? })).optional().ok().flatten()
    }

    pub fn touch(&self, user_id: i64) {
        let _ = self.conn.execute("UPDATE users SET last_seen = ?1 WHERE id = ?2", params![now(), user_id]);
    }

    /// A player's report of another, with what was said in the lobby lately.
    pub fn add_report(&self, by: i64, about: i64, reason: &str, context: &str, chat: &str) -> i64 {
        let _ = self.conn.execute("INSERT INTO reports (by_user, about_user, reason, context, chat, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                                  params![by, about, reason, context, chat, now()]);
        self.conn.last_insert_rowid()
    }

    pub fn reports_today(&self, by: i64) -> i64 {
        self.conn.query_row("SELECT COUNT(*) FROM reports WHERE by_user = ?1 AND created > ?2", params![by, now() - 86400], |r| r.get(0)).unwrap_or(0)
    }

    /// The reports, newest first: the open ones, or every one.
    pub fn reports(&self, all: bool) -> Vec<Value> {
        let mut st = self
            .conn
            .prepare(&format!(
                "SELECT r.id, b.name, a.name, r.reason, r.context, r.chat, r.created, r.done FROM reports r JOIN users b ON b.id = r.by_user JOIN users a ON a.id = r.about_user {} ORDER BY r.id DESC LIMIT 200",
                if all { "" } else { "WHERE r.done = 0" }
            ))
            .unwrap();
        st.query_map([], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "by": r.get::<_, String>(1)?, "about": r.get::<_, String>(2)?, "reason": r.get::<_, String>(3)?,
                       "context": r.get::<_, String>(4)?, "chat": r.get::<_, String>(5)?, "created": r.get::<_, i64>(6)?, "done": r.get::<_, i64>(7)? != 0 }))
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    pub fn report_done(&self, id: i64) -> bool {
        self.conn.execute("UPDATE reports SET done = 1 WHERE id = ?1", params![id]).unwrap_or(0) > 0
    }

    // --- ratings ---

    /// (rating, rated games)
    pub fn rating(&self, user_id: i64) -> (Rating, i64) {
        self.conn
            .query_row("SELECT mu, sigma, rated FROM users WHERE id = ?1", params![user_id], |r| Ok((Rating { mu: r.get(0)?, sigma: r.get(1)? }, r.get(2)?)))
            .unwrap_or((Rating::default(), 0))
    }

    fn set_rating(&self, user_id: i64, r: Rating) {
        let _ = self.conn.execute("UPDATE users SET mu = ?1, sigma = ?2, rated = rated + 1 WHERE id = ?3", params![r.mu, r.sigma, user_id]);
    }

    /// The best rated players (or those whose name starts with `q`): { name, rating, rated, games, wins }.
    pub fn leaderboard(&self, q: &str, limit: i64) -> Vec<Value> {
        let like = format!("{}%", like_escaped(q));
        let mut st = self
            .conn
            .prepare(
                "SELECT u.id, u.name, u.mu, u.sigma, u.rated,
                   (SELECT COUNT(*) FROM game_armies x JOIN games g ON g.id = x.game_id WHERE x.user_id = u.id AND g.status = 'done'),
                   (SELECT COUNT(*) FROM game_armies x JOIN games g ON g.id = x.game_id WHERE x.user_id = u.id AND g.status = 'done' AND x.result = 'victory'),
                   u.last_seen, COALESCE(u.country, '')
                 FROM users u WHERE u.banned = 0 AND (?1 = '%' AND u.rated > 0 OR ?1 != '%' AND u.name LIKE ?1 ESCAPE '\\')
                 ORDER BY (u.mu - 3 * u.sigma) DESC, u.name LIMIT ?2",
            )
            .unwrap();
        st.query_map(params![like, limit], |r| {
            let rating = Rating { mu: r.get(2)?, sigma: r.get(3)? };
            let mut v = json!({ "id": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?, "rating": rating.shown(), "rated": r.get::<_, i64>(4)?,
                       "games": r.get::<_, i64>(5)?, "wins": r.get::<_, i64>(6)?, "last_seen": r.get::<_, i64>(7)?, "country": r.get::<_, String>(8)? });
            self.put_look(r.get(0)?, &mut v);
            Ok(v)
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    /// A player's page: their rating, their record, the factions they play, when they joined and were last here.
    pub fn profile(&self, name: &str) -> Option<Value> {
        let user = self.user_id(name)?;
        let (id, name, created, last_seen, mu, sigma, rated, admin, muted_until, banned, ban_until): (i64, String, i64, i64, f64, f64, i64, i64, i64, i64, i64) = self
            .conn
            .query_row(
                "SELECT id, name, created, last_seen, mu, sigma, rated, admin, muted_until, banned, ban_until FROM users WHERE id = ?1",
                params![user.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        let count = |extra: &str| -> i64 {
            self.conn
                .query_row(&format!("SELECT COUNT(*) FROM game_armies x JOIN games g ON g.id = x.game_id WHERE x.user_id = ?1 AND g.status = 'done' {}", extra), params![id], |r| r.get(0))
                .unwrap_or(0)
        };
        let mut factions = json!({});
        let mut st = self.conn.prepare("SELECT x.faction, COUNT(*) FROM game_armies x JOIN games g ON g.id = x.game_id WHERE x.user_id = ?1 AND g.status != 'playing' GROUP BY x.faction").unwrap();
        for (f, n) in st.query_map(params![id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap().filter_map(Result::ok) {
            factions[f.to_string()] = json!(n);
        }
        let rating = Rating { mu, sigma };
        let mut page = json!({
            "id": id, "name": name, "emblems": self.emblems(id), "formerly": self.formerly(&user), "created": created, "last_seen": last_seen, "rating": rating.shown(), "mu": mu.round(), "sigma": sigma.round(), "rated": rated,
            "games": count(""), "wins": count("AND x.result = 'victory'"), "losses": count("AND x.result = 'defeat'"), "draws": count("AND x.result = 'draw'"),
            "rated_wins": count("AND g.rated = 1 AND x.result = 'victory'"), "factions": factions, "admin": admin != 0,
            "country": self.country(id).unwrap_or_default(), "muted": muted_until > now(), "muted_until": muted_until, "banned": banned != 0 || ban_until > now(),
        });
        self.put_look(id, &mut page);
        Some(page)
    }

    // --- online games: the match history ---

    /// An online game as it began (the host's game said so): its armies as the lobby set them. The same game again
    /// (a second "launched") changes nothing.
    pub fn game_start(&self, game: &str, name: &str, map: &str, armies: &[Army], mods: i64, resumed: bool, cheats: bool) -> Option<i64> {
        let n = self
            .conn
            .execute("INSERT OR IGNORE INTO games (game, name, map, started, mods, resumed, cheats) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)", params![game, name, map, now(), mods, resumed as i64, cheats as i64])
            .unwrap_or(0);
        if n == 0 {
            return None;
        }
        let id = self.conn.last_insert_rowid();
        for a in armies {
            let _ = self.conn.execute(
                "INSERT INTO game_armies (game_id, army, user_id, name, ai, team, faction, at_start) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![id, a.army, a.user_id, a.name, a.ai, a.team, a.faction, a.user_id.map(|u| self.rating(u).0.shown())],
            );
        }
        Some(id)
    }

    pub fn game_by_key(&self, game: &str) -> Option<GameRow> {
        self.conn.query_row(&format!("SELECT {} FROM games WHERE game = ?1", GAME_COLS), params![game], game_row).optional().ok().flatten()
    }

    pub fn game(&self, id: i64) -> Option<GameRow> {
        self.conn.query_row(&format!("SELECT {} FROM games WHERE id = ?1", GAME_COLS), params![id], game_row).optional().ok().flatten()
    }

    pub fn game_armies(&self, game_id: i64) -> Vec<(Army, String, Option<i64>, Option<i64>)> {
        let mut st = self.conn.prepare("SELECT army, user_id, name, ai, team, faction, result, before, after FROM game_armies WHERE game_id = ?1 ORDER BY army").unwrap();
        st.query_map(params![game_id], |r| {
            Ok((Army { army: r.get(0)?, user_id: r.get(1)?, name: r.get(2)?, ai: r.get(3)?, team: r.get(4)?, faction: r.get(5)? }, r.get(6)?, r.get(7)?, r.get(8)?))
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    /// A player's launcher's account of how the game went: each army's result as its game was told, in order.
    pub fn add_game_report(&self, game_id: i64, user_id: i64, results: &Value, beats: i64) {
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO game_reports (game_id, user_id, results, beats, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![game_id, user_id, results.to_string(), beats, now()],
        );
        let _ = self.conn.execute("UPDATE games SET ended = MAX(ended, ?1) WHERE id = ?2", params![now(), game_id]);
    }

    /// (user, results, beats, when)
    pub fn game_reports(&self, game_id: i64) -> Vec<(i64, Value, i64, i64)> {
        let mut st = self.conn.prepare("SELECT user_id, results, beats, at FROM game_reports WHERE game_id = ?1 ORDER BY at").unwrap();
        st.query_map(params![game_id], |r| Ok((r.get(0)?, serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or(Value::Null), r.get(2)?, r.get(3)?)))
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    }

    /// The games still waiting for their end: (id, started, the newest report's time or 0)
    pub fn open_games(&self) -> Vec<(i64, i64, i64)> {
        let mut st = self.conn.prepare("SELECT g.id, g.started, COALESCE((SELECT MAX(at) FROM game_reports r WHERE r.game_id = g.id), 0) FROM games g WHERE g.status = 'playing'").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().filter_map(Result::ok).collect()
    }

    /// The game's end written: its status ("done", "no result", "disputed"), whether it was rated and why not, each
    /// army's result, and the ratings it moved (each player's shown rating before and after).
    pub fn finish_game(&self, id: i64, status: &str, rated: bool, why: &str, beats: i64, results: &[(i64, String)], ratings: &[(i64, i64, Rating, Rating)]) {
        let _ = self.conn.execute(
            "UPDATE games SET status = ?1, rated = ?2, why = ?3, beats = MAX(beats, ?4), ended = CASE WHEN ended = 0 THEN ?5 ELSE ended END WHERE id = ?6",
            params![status, rated as i64, why, beats, now(), id],
        );
        for (army, result) in results {
            let _ = self.conn.execute("UPDATE game_armies SET result = ?1 WHERE game_id = ?2 AND army = ?3", params![result, id, army]);
        }
        for (army, user, before, after) in ratings {
            let _ = self.conn.execute("UPDATE game_armies SET before = ?1, after = ?2 WHERE game_id = ?3 AND army = ?4", params![before.shown(), after.shown(), id, army]);
            self.set_rating(*user, *after);
        }
    }

    /// (0.9.9, TODO 300) A game's own recording says that cheats were on: it is not rated when it is settled. True: that
    /// was news (its lobby had said nothing of them).
    pub fn game_had_cheats(&self, game: &str) -> bool {
        self.conn.execute("UPDATE games SET cheats = 1 WHERE game = ?1 AND cheats = 0", params![game]).map_or(false, |n| n > 0)
    }

    pub fn link_replay(&self, game: &str, replay_id: i64) {
        let _ = self.conn.execute("UPDATE games SET replay_id = ?1 WHERE game = ?2", params![replay_id, game]);
    }

    fn game_json(&self, g: &GameRow) -> Value {
        let list = self.game_armies(g.id);
        let mut armies = armies_json(&list);
        for (v, (a, ..)) in armies.as_array_mut().into_iter().flatten().zip(&list) {
            if let Some(u) = a.user_id {
                self.put_look(u, v);
            }
        }
        json!({ "id": g.id, "name": g.name, "map": g.map, "started": g.started, "ended": g.ended, "status": g.status, "rated": g.rated, "why": g.why,
                "minutes": (g.beats as f64 / 60.0).round() / 10.0, "mods": g.mods, "resumed": g.resumed, "cheats": g.cheats, "replay": g.replay_id,
                "armies": armies })
    }

    /// (0.7.3) The online games a player may see (requested: "You should only be able to see the games
    /// you've be actually a part of"): an admin sees every game (or `player`'s, when named); anyone else only games
    /// they played in themself, and with `player` (another player) only the games both played in.
    pub fn games_seen(&self, viewer: i64, admin: bool, player: Option<i64>, limit: i64) -> Vec<Value> {
        if admin {
            return self.games(player, limit);
        }
        match player {
            Some(p) if p != viewer => {
                let sql = format!(
                    "SELECT {} FROM games WHERE id IN (SELECT game_id FROM game_armies WHERE user_id = ?1)
                       AND id IN (SELECT game_id FROM game_armies WHERE user_id = ?2) ORDER BY id DESC LIMIT ?3",
                    GAME_COLS
                );
                let mut st = self.conn.prepare(&sql).unwrap();
                let rows: Vec<GameRow> = st.query_map(params![viewer, p, limit], game_row).unwrap().filter_map(Result::ok).collect();
                rows.iter().map(|g| self.game_json(g)).collect()
            }
            _ => self.games(Some(viewer), limit),
        }
    }

    /// (0.7.3) Whether `viewer` may see a replay of the vault: its uploader, a player it was shared with at upload (an
    /// online game's seated accounts), or a player of the online game it is. Admins see every replay (the caller asks).
    /// This is the private right; `replay_public` is the one every signed-in player has (0.8.1).
    pub fn may_see_replay(&self, replay_id: i64, viewer: i64) -> bool {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM replays r WHERE r.id = ?1 AND (r.user_id = ?2
                   OR EXISTS (SELECT 1 FROM replay_access a WHERE a.replay_id = r.id AND a.user_id = ?2)
                   OR (r.game IS NOT NULL AND EXISTS (SELECT 1 FROM games g JOIN game_armies x ON x.game_id = g.id WHERE g.game = r.game AND x.user_id = ?2)))",
                params![replay_id, viewer],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0
    }

    /// (0.8.1) Whether a replay is public now: an online game's, past its public_from, and none of the accounts seated in
    /// that game has turned sharing off. Worked out at each read, so a later opt-out (or opt-in) counts for earlier games.
    pub fn replay_public(&self, replay_id: i64) -> bool {
        self.replay_public_at(replay_id, now())
    }

    pub fn replay_public_at(&self, replay_id: i64, at: i64) -> bool {
        self.conn
            .query_row(&format!("SELECT COUNT(*) FROM replays r WHERE r.id = ?1 AND {}", public_sql("?2")), params![replay_id, at], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            > 0
    }

    /// (0.8.1) Whether `viewer` may take a replay: the private right, or public
    pub fn can_take_replay(&self, replay_id: i64, viewer: i64) -> bool {
        self.may_see_replay(replay_id, viewer) || self.replay_public(replay_id)
    }

    /// (0.8.1) An account's sharing choice (default: on)
    pub fn share_replays(&self, user_id: i64) -> bool {
        self.conn.query_row("SELECT share_replays FROM users WHERE id = ?1", params![user_id], |r| r.get::<_, i64>(0)).map(|v| v != 0).unwrap_or(true)
    }

    /// (0.9.4) The flag a player chose to show (never told from their address): None while they have not said, "" for none
    pub fn country(&self, user_id: i64) -> Option<String> {
        self.conn.query_row("SELECT country FROM users WHERE id = ?1", params![user_id], |r| r.get::<_, Option<String>>(0)).ok().flatten()
    }

    /// Two letters of a country, or "" for no flag; anything else is refused
    pub fn set_country(&self, user_id: i64, country: &str) -> bool {
        let c = country.trim().to_ascii_lowercase();
        if !(c.is_empty() || (c.len() == 2 && c.bytes().all(|b| b.is_ascii_lowercase()))) {
            return false;
        }
        self.conn.execute("UPDATE users SET country = ?1 WHERE id = ?2", params![c, user_id]).is_ok()
    }

    pub fn set_share_replays(&self, user_id: i64, on: bool) {
        let _ = self.conn.execute("UPDATE users SET share_replays = ?1 WHERE id = ?2", params![on as i64, user_id]);
    }

    /// (0.8.1) Whether any of these accounts has sharing off (live watching: the game's seated players)
    pub fn any_not_sharing(&self, users: &[i64]) -> bool {
        users.iter().any(|u| !self.share_replays(*u))
    }

    /// (0.7.3) The players a replay is shared with besides its uploader (an online game's seated accounts)
    pub fn share_replay(&self, replay_id: i64, users: &[i64]) {
        for u in users {
            let _ = self.conn.execute("INSERT OR IGNORE INTO replay_access (replay_id, user_id) VALUES (?1, ?2)", params![replay_id, u]);
        }
    }

    /// The seated accounts of a recorded online game (by its key)
    pub fn game_players(&self, game: &str) -> Vec<i64> {
        let mut st = self.conn.prepare("SELECT x.user_id FROM game_armies x JOIN games g ON g.id = x.game_id WHERE g.game = ?1 AND x.user_id IS NOT NULL").unwrap();
        st.query_map(params![game], |r| r.get::<_, i64>(0)).unwrap().filter_map(Result::ok).collect()
    }

    /// The newest online games, or a player's: each with its armies and how it ended (unfiltered: games_seen is
    /// what a player is shown).
    pub fn games(&self, user_id: Option<i64>, limit: i64) -> Vec<Value> {
        let sql = match user_id {
            Some(_) => format!("SELECT {} FROM games WHERE id IN (SELECT game_id FROM game_armies WHERE user_id = ?1) ORDER BY id DESC LIMIT ?2", GAME_COLS),
            None => format!("SELECT {} FROM games WHERE ?1 = ?1 ORDER BY id DESC LIMIT ?2", GAME_COLS),
        };
        let mut st = self.conn.prepare(&sql).unwrap();
        let rows: Vec<GameRow> = st.query_map(params![user_id.unwrap_or(0), limit], game_row).unwrap().filter_map(Result::ok).collect();
        rows.iter().map(|g| self.game_json(g)).collect()
    }

    // --- the replay vault: searched ---

    pub fn set_replay_beats(&self, id: i64, beats: i64) {
        let _ = self.conn.execute("UPDATE replays SET beats = ?1 WHERE id = ?2", params![beats, id]);
    }

    /// (0.9.2) What its file says of a replay: its mods and its build ({"mods": [...], "build": "ui-95"})
    pub fn set_replay_about(&self, id: i64, about: &str) {
        let _ = self.conn.execute("UPDATE replays SET about = ?1 WHERE id = ?2", params![about, id]);
    }

    /// (0.9.2) The replays and the mods whose files an older server had not read for that: the newest first
    pub fn replays_without_about(&self) -> Vec<i64> {
        let mut st = self.conn.prepare("SELECT id FROM replays WHERE about = '' ORDER BY id DESC").unwrap();
        st.query_map([], |r| r.get(0)).unwrap().filter_map(Result::ok).collect()
    }
    pub fn mods_without_kind(&self) -> Vec<(i64, String)> {
        let mut st = self.conn.prepare("SELECT id, folder FROM maps WHERE kind = 'mod' AND ui_only < 0 ORDER BY id DESC").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().filter_map(Result::ok).collect()
    }
    pub fn set_ui_only(&self, id: i64, ui_only: bool) {
        let _ = self.conn.execute("UPDATE maps SET ui_only = ?1 WHERE id = ?2", params![ui_only as i64, id]);
    }

    /// (0.9.2) Who played an online game, for the replay list: each seat's name, AI, team and rating as the game began
    fn seats_of(&self, game_id: i64) -> Value {
        // (0.9.4: and each seat's faction, how it ended for them and the flag they show, for the replay cards)
        let mut st = self
            .conn
            .prepare("SELECT x.name, x.ai, x.team, COALESCE(x.before, x.at_start), x.faction, x.result, COALESCE(u.country, ''), COALESCE(u.id, 0) FROM game_armies x LEFT JOIN users u ON u.id = x.user_id WHERE x.game_id = ?1 ORDER BY x.army")
            .unwrap();
        let seats: Vec<Value> = st
            .query_map(params![game_id], |r| {
                let mut v = json!({ "name": r.get::<_, String>(0)?, "ai": r.get::<_, String>(1)?, "team": r.get::<_, i64>(2)?, "rating": r.get::<_, Option<i64>>(3)?,
                           "faction": r.get::<_, i64>(4)?, "result": r.get::<_, String>(5)?, "country": r.get::<_, String>(6)? });
                self.put_look(r.get(7)?, &mut v);
                Ok(v)
            })
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        json!(seats)
    }

    /// The replays with no length known yet (made by a server before 0.4.0): (id)
    pub fn replays_without_beats(&self) -> Vec<i64> {
        let mut st = self.conn.prepare("SELECT id FROM replays WHERE beats = 0").unwrap();
        st.query_map([], |r| r.get(0)).unwrap().filter_map(Result::ok).collect()
    }

    /// The vault searched: words in its title or players (`q`), a player, a map, played in the last `days`, at least
    /// `min_minutes` long. Newest first, with its game (rated, the result) when it was an online one of the launcher's.
    /// (0.7.3) `viewer`: only the replays that player may see (may_see_replay); None (an admin) every replay.
    #[allow(clippy::too_many_arguments)]
    pub fn search_replays(&self, viewer: Option<i64>, q: &str, player: &str, map: &str, days: i64, min_minutes: f64, limit: i64) -> Vec<Value> {
        self.search_replays_page(viewer, &ReplayFilter { q, player, map, days, min_minutes, limit, ..ReplayFilter::default() }, now())
    }

    /// (0.8.1) The same, paged and with the public online games: `f.online` asks for the online games' replays only, the
    /// viewer's own and the public ones (an admin: every one); `since` and `until` (unix seconds, 0: none) bound the
    /// time a replay was made; `offset` skips that many. Each row says whether it is the viewer's own ("mine") and
    /// whether it is public ("public"). `at`: the time it is asked at.
    pub fn search_replays_page(&self, viewer: Option<i64>, f: &ReplayFilter, at: i64) -> Vec<Value> {
        let like = |s: &str| format!("%{}%", like_escaped(s.trim()));
        let mine = "(r.user_id = ?8
                        OR EXISTS (SELECT 1 FROM replay_access a WHERE a.replay_id = r.id AND a.user_id = ?8)
                        OR (r.game IS NOT NULL AND EXISTS (SELECT 1 FROM games g2 JOIN game_armies x ON x.game_id = g2.id WHERE g2.game = r.game AND x.user_id = ?8)))";
        let public = public_sql("?9");
        let order = if f.online { "r.created DESC, r.id DESC" } else { "r.id DESC" };
        let sql = format!(
            "SELECT r.id, r.title, r.map, r.players, u.name, r.size, r.created, r.beats, r.game, g.id, g.rated, g.status, ({mine}) AS mine, ({public}) AS public, r.about, g.started, g.ended
             FROM replays r JOIN users u ON u.id = r.user_id LEFT JOIN games g ON g.game = r.game
             WHERE (?1 = '%%' OR r.title LIKE ?1 ESCAPE '\\' OR r.players LIKE ?1 ESCAPE '\\' OR r.map LIKE ?1 ESCAPE '\\')
               AND (?2 = '%%' OR (',' || r.players || ',') LIKE ?2 ESCAPE '\\' OR r.title LIKE ?2 ESCAPE '\\')
               AND (?3 = '%%' OR r.map LIKE ?3 ESCAPE '\\')
               AND (?4 <= 0 OR r.created > ?5)
               AND r.beats >= ?6
               AND (?11 = 0 OR r.game IS NOT NULL)
               AND (?12 <= 0 OR r.created >= ?12)
               AND (?13 <= 0 OR r.created < ?13)
               AND (?8 = 0 OR {mine} OR (?11 = 1 AND {public}))
             ORDER BY {order} LIMIT ?7 OFFSET ?10",
            mine = mine, public = public, order = order
        );
        let mut st = self.conn.prepare(&sql).unwrap();
        let since = at - f.days * 86400;
        let min_beats = (f.min_minutes * 600.0) as i64;
        let mut out: Vec<Value> = st.query_map(
            params![like(f.q), like(f.player), like(f.map), f.days, since, min_beats, f.limit, viewer.unwrap_or(0), at, f.offset.max(0), f.online as i64, f.since, f.until],
            |r| {
                let beats: i64 = r.get(7)?;
                let about: Value = serde_json::from_str(&r.get::<_, String>(14)?).unwrap_or(Value::Null);
                Ok(json!({ "started": r.get::<_, Option<i64>>(15)?, "ended": r.get::<_, Option<i64>>(16)?, "mods": about["mods"], "build": about["build"], "id": r.get::<_, i64>(0)?, "title": r.get::<_, String>(1)?, "map": r.get::<_, String>(2)?, "players": r.get::<_, String>(3)?,
                           "uploader": r.get::<_, String>(4)?, "size": r.get::<_, i64>(5)?, "created": r.get::<_, i64>(6)?, "beats": beats,
                           "minutes": (beats as f64 / 60.0).round() / 10.0, "game": r.get::<_, Option<i64>>(9)?, "rated": r.get::<_, Option<i64>>(10)?.map(|x| x != 0),
                           "status": r.get::<_, Option<String>>(11)?, "mine": viewer.is_some() && r.get::<_, i64>(12)? != 0, "public": r.get::<_, i64>(13)? != 0 }))
            },
        )
        .unwrap()
        .filter_map(Result::ok)
        .collect();
        for v in out.iter_mut() {
            if let Some(g) = v["game"].as_i64() {
                v["seats"] = self.seats_of(g);
            }
        }
        out
    }

    // --- the map vault ---

    /// (0.7.7) A map or mod put in the vault, waiting for an admin, with the terms its uploader accepted
    pub fn add_item(&self, n: &NewItem) -> Result<i64, String> {
        if let Some(id) = self.conn.query_row("SELECT id FROM maps WHERE sha256 = ?1", params![n.sha256], |r| r.get::<_, i64>(0)).optional().map_err(|e| e.to_string())? {
            return Err(format!("That exact {} is in the vault already (#{}).", n.kind, id));
        }
        // the same files, zipped another way, after a report took them out: not again
        if !n.content.is_empty() {
            if let Some(id) = self.conn.query_row("SELECT id FROM maps WHERE content = ?1 AND status IN ('hidden', 'removed')", params![n.content], |r| r.get::<_, i64>(0)).optional().map_err(|e| e.to_string())? {
                return Err(format!("These files were taken out of the vault after a report (#{}), so they can't be shared again as they are.", id));
            }
        }
        if n.kind == "mod" {
            if let Some(id) = self.conn.query_row("SELECT id FROM maps WHERE kind = 'mod' AND uid = ?1 AND version_text = ?2 AND status IN ('pending', 'approved', 'hidden')",
                                                  params![n.uid, n.version_text], |r| r.get::<_, i64>(0)).optional().map_err(|e| e.to_string())? {
                return Err(format!("A mod with that uid and version is in the vault already (#{}): raise the version in its mod_info.lua to share a changed copy.", id));
            }
        }
        let t = now();
        self.conn
            .execute(
                "INSERT INTO maps (folder, name, author, description, players, size, version, uploader, permission, note, bytes, sha256, created,
                                   kind, uid, content, unpacked, files, terms_version, terms_at, licence, status_at, version_text, orig_author, licence_name, source_url, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
                params![n.folder, n.name, n.author, n.description, n.players, n.size, n.version, n.uploader, n.permission, n.note, n.bytes, n.sha256, t,
                        n.kind, n.uid, n.content, n.unpacked, n.files, n.terms_version, t, n.licence, t, n.version_text, n.orig_author, n.licence_name, n.source_url, n.status],
            )
            .map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn maps_today(&self, uploader: i64) -> i64 {
        self.conn.query_row("SELECT COUNT(*) FROM maps WHERE uploader = ?1 AND created > ?2", params![uploader, now() - 86400], |r| r.get(0)).unwrap_or(0)
    }

    pub(crate) fn map_of_row(r: &rusqlite::Row) -> rusqlite::Result<Value> {
        Ok(json!({
            "id": r.get::<_, i64>(0)?, "folder": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?, "author": r.get::<_, String>(3)?,
            "description": r.get::<_, String>(4)?, "players": r.get::<_, i64>(5)?, "size": r.get::<_, String>(6)?, "version": r.get::<_, i64>(7)?,
            "uploader": r.get::<_, String>(8)?, "permission": r.get::<_, String>(9)?, "note": r.get::<_, String>(10)?, "bytes": r.get::<_, i64>(11)?,
            "sha256": r.get::<_, String>(12)?, "created": r.get::<_, i64>(13)?, "status": r.get::<_, String>(14)?, "review": r.get::<_, String>(15)?,
            "downloads": r.get::<_, i64>(16)?, "preview": r.get::<_, i64>(17)? != 0, "uploader_id": r.get::<_, i64>(18)?,
            "kind": r.get::<_, String>(19)?, "uid": r.get::<_, String>(20)?, "content": r.get::<_, String>(21)?, "unpacked": r.get::<_, i64>(22)?,
            "files": r.get::<_, i64>(23)?, "licence": r.get::<_, String>(24)?, "terms_version": r.get::<_, String>(25)?, "terms_at": r.get::<_, i64>(26)?,
            "hidden_from": r.get::<_, String>(27)?, "version_text": r.get::<_, String>(28)?,
            "orig_author": r.get::<_, String>(29)?, "licence_name": r.get::<_, String>(30)?, "source_url": r.get::<_, String>(31)?,
            // (0.7.8) an admin's own addition with nothing to credit (credit=none): made here, by the team; the launcher says so
            "made_here": r.get::<_, i64>(32)? != 0 && r.get::<_, String>(29)?.is_empty() && r.get::<_, String>(31)?.is_empty(),
            // (0.9.2) a mod's kind: true: the interface only, false: it changes the game, null: a map, or not known
            "ui_only": match r.get::<_, i64>(33)? { 0 => json!(false), 1 => json!(true), _ => Value::Null },
        }))
    }

    pub(crate) const MAP_COLS: &'static str =
        "m.id, m.folder, m.name, m.author, m.description, m.players, m.size, m.version, u.name, m.permission, m.note, m.bytes, m.sha256, m.created, m.status, m.review, m.downloads, m.preview, m.uploader,
         m.kind, m.uid, m.content, m.unpacked, m.files, m.licence, m.terms_version, m.terms_at, m.hidden_from, m.version_text, m.orig_author, m.licence_name, m.source_url, u.admin, m.ui_only";

    /// The vault's maps for `viewer`: the approved ones, and their own still waiting (every one for an admin, `all`).
    /// `q`: words in the name, author or folder.
    pub fn maps(&self, viewer: i64, all: bool, q: &str) -> Vec<Value> {
        self.items(viewer, all, q, "map")
    }

    /// (0.7.7) The same for `kind` "map" or "mod" ("" for both)
    pub fn items(&self, viewer: i64, all: bool, q: &str, kind: &str) -> Vec<Value> {
        let like = format!("%{}%", like_escaped(q.trim()));
        let mut st = self
            .conn
            .prepare(&format!(
                "SELECT {} FROM maps m JOIN users u ON u.id = m.uploader WHERE (m.status = 'approved' OR m.uploader = ?1 OR ?2 = 1) AND (?4 = '' OR m.kind = ?4)
                   AND (m.name LIKE ?3 ESCAPE '\\' OR m.author LIKE ?3 ESCAPE '\\' OR m.folder LIKE ?3 ESCAPE '\\') ORDER BY m.status = 'approved', m.id DESC LIMIT 500",
                Self::MAP_COLS
            ))
            .unwrap();
        st.query_map(params![viewer, all as i64, like, kind], Self::map_of_row).unwrap().filter_map(Result::ok).collect()
    }

    pub fn map(&self, id: i64) -> Option<Value> {
        self.conn
            .query_row(&format!("SELECT {} FROM maps m JOIN users u ON u.id = m.uploader WHERE m.id = ?1", Self::MAP_COLS), params![id], Self::map_of_row)
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_map_status(&self, id: i64, status: &str, review: &str) -> bool {
        self.conn.execute("UPDATE maps SET status = ?1, review = ?2, status_at = ?4 WHERE id = ?3", params![status, review, id, now()]).unwrap_or(0) > 0
    }

    pub fn map_downloaded(&self, id: i64) {
        let _ = self.conn.execute("UPDATE maps SET downloads = downloads + 1 WHERE id = ?1", params![id]);
    }

    pub fn set_map_preview(&self, id: i64) {
        let _ = self.conn.execute("UPDATE maps SET preview = 1 WHERE id = ?1", params![id]);
    }

    // --- the status page's counts ---

    pub fn counts(&self) -> Value {
        let one = |sql: &str| -> i64 { self.conn.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
        let day = now() - 86400;
        json!({
            "accounts": one("SELECT COUNT(*) FROM users WHERE banned = 0"),
            "games": one("SELECT COUNT(*) FROM games"),
            "games_today": self.conn.query_row("SELECT COUNT(*) FROM games WHERE started > ?1", params![day], |r| r.get::<_, i64>(0)).unwrap_or(0),
            "rated_games": one("SELECT COUNT(*) FROM games WHERE rated = 1"),
            "replays": one("SELECT COUNT(*) FROM replays"),
            "maps": one("SELECT COUNT(*) FROM maps WHERE status = 'approved' AND kind = 'map'"),
            "mods": one("SELECT COUNT(*) FROM maps WHERE status = 'approved' AND kind = 'mod'"),
            "vault_reports_open": one("SELECT COUNT(*) FROM vault_reports WHERE outcome = ''"),
            "maps_waiting": one("SELECT COUNT(*) FROM maps WHERE status = 'pending'"),
            "reports_open": one("SELECT COUNT(*) FROM reports WHERE done = 0"),
        })
    }
}
