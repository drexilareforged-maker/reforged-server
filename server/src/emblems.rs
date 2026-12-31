// Avatars and emblems (2026-12-30, TODO 304).
//   An avatar is picked by the player out of a fixed set of the launcher's own pictures (launcher/ui/avatars.js); the server keeps only
//   its name (AVATARS: a name outside the list is refused, so it can carry no message). None: the launcher shows what it always did.
//   An emblem is given, never picked. Two sources, both in user_emblems:
//     - the server, from facts it already shows (`refresh`, at the start and every ten minutes, all accounts in one go): online games
//       played; a place among the first three of the rating list, of an ended week's Survival board, of the all-time Survival board;
//       Survival rounds; own maps and mods in the vault. One that no longer holds (a place lost) goes by itself.
//     - an administrator: `sc64-server emblem NAME give|take early|contributor|tester`. GIVEN ones are never touched by `refresh`.
//   One emblem of those an account has may stand beside its name (users.emblem: the player's choice, "" for none).
// What others are told: `avatar` and `emblem` ("games:2": the kind and its step) wherever a player's flag already goes, and all emblems
// on the player's page. Every fact behind an emblem is on that page, on a board or in the vault already: nothing new is shown.
use crate::db::{now, Db};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub const AVATARS: [&str; 24] = [
    "chevron", "star", "bastion", "crosshair", "hexcore", "orbit", "wave", "prism", // shapes and ranks
    "fox", "wolf", "owl", "raven", "bear", "shark", "beetle", "octopus", // animals
    "walker", "tank", "drone", "gunship", "submarine", "radar", "reactor", "rocket", // machines
];
/// Those only an administrator gives
pub const GIVEN: [&str; 3] = ["early", "contributor", "tester"];
/// The steps of the emblems that have them: the step is how many of these are reached
pub const GAMES: [i64; 3] = [10, 50, 200];
pub const ROUNDS: [i64; 3] = [10, 20, 30];
/// A place in the rating list counts from this many rated games (one lucky game is no place)
pub const RATED_FOR_PLACE: i64 = 10;

pub fn migrate(conn: &Connection) -> Result<(), String> {
    for (col, decl) in [("avatar", "TEXT NOT NULL DEFAULT ''"), ("emblem", "TEXT NOT NULL DEFAULT ''")] {
        if !crate::records::has_column(conn, "users", col) {
            conn.execute_batch(&format!("ALTER TABLE users ADD COLUMN {} {}", col, decl)).map_err(|e| format!("cannot add users.{}: {}", col, e))?;
        }
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS user_emblems (
            user_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            step INTEGER NOT NULL DEFAULT 0,
            n INTEGER NOT NULL DEFAULT 0,
            since INTEGER NOT NULL,
            PRIMARY KEY (user_id, kind)
        );",
    )
    .map_err(|e| format!("cannot set up the emblems: {}", e))
}

fn step_of(n: i64, steps: &[i64]) -> i64 {
    steps.iter().filter(|s| n >= **s).count() as i64
}

/// What the server's own records say: (account, kind, step, number)
fn earned(conn: &Connection) -> Result<Vec<(i64, &'static str, i64, i64)>, rusqlite::Error> {
    let mut out = Vec::new();
    let pairs = |sql: &str| -> Result<Vec<(i64, i64)>, rusqlite::Error> { conn.prepare(sql)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect() };
    for (u, n) in pairs("SELECT x.user_id, COUNT(*) FROM game_armies x JOIN games g ON g.id = x.game_id WHERE x.user_id IS NOT NULL AND g.status = 'done' GROUP BY x.user_id")? {
        out.push((u, "games", step_of(n, &GAMES), n));
    }
    // (the rating list's own order, records.rs leaderboard)
    let places = pairs(&format!("SELECT id, rated FROM users WHERE banned = 0 AND rated > 0 ORDER BY (mu - 3 * sigma) DESC, name LIMIT {}", 3))?;
    for (i, (u, rated)) in places.into_iter().enumerate() {
        if rated >= RATED_FOR_PLACE {
            out.push((u, "rating", 3 - i as i64, i as i64 + 1));
        }
    }
    for (u, n) in pairs(&format!("SELECT user_id, MAX(rounds) FROM rsurv_runs WHERE status <> {} GROUP BY user_id", crate::survival::REJECTED))? {
        out.push((u, "rounds", step_of(n, &ROUNDS), n));
    }
    // (the all-time board of each wave table: a player's better place)
    let mut top: std::collections::BTreeMap<i64, i64> = Default::default();
    for table in 1..=crate::survival::TABLE_NEW {
        for e in crate::survival::board_of(conn, crate::survival::Board::All(table), 3, None).0 {
            top.entry(e.user).and_modify(|r| *r = (*r).min(e.rank)).or_insert(e.rank);
        }
    }
    out.extend(top.into_iter().map(|(u, r)| (u, "survival", 4 - r, r)));
    // (the ended weeks: the best place ever, a week still running proves nothing)
    let weeks: Vec<i64> = conn.prepare("SELECT DISTINCT week FROM rsurv_runs WHERE week < ?1")?.query_map([crate::survival::week_of(now())], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut best: std::collections::HashMap<i64, i64> = Default::default();
    for w in weeks {
        for e in crate::survival::board_of(conn, crate::survival::Board::Week(w), 3, None).0 {
            best.entry(e.user).and_modify(|r| *r = (*r).min(e.rank)).or_insert(e.rank);
        }
    }
    out.extend(best.into_iter().map(|(u, r)| (u, "week", 4 - r, r)));
    // (their own work: what an administrator or a friend added for its maker counts for nobody)
    for (kind, id) in [("map", "maps"), ("mod", "mods")] {
        for (u, n) in pairs(&format!(
            "SELECT uploader, COUNT(DISTINCT folder) FROM maps WHERE status = 'approved' AND kind = '{}' AND permission = 'author' AND orig_author = '' GROUP BY uploader",
            kind
        ))? {
            out.push((u, id, 1, n));
        }
    }
    out.retain(|x| x.2 > 0);
    Ok(out)
}

impl Db {
    /// The earned emblems worked out again; `since` stays while the step does. Nothing is changed when a question fails.
    pub fn refresh_emblems(&mut self) -> Result<usize, String> {
        let list = earned(&self.conn).map_err(|e| e.to_string())?;
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        let t = now();
        let run = || -> Result<(), rusqlite::Error> {
            tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS emblems_now (user_id INTEGER, kind TEXT, PRIMARY KEY (user_id, kind)); DELETE FROM emblems_now;")?;
            for (u, kind, step, n) in &list {
                tx.execute(
                    "INSERT INTO user_emblems (user_id, kind, step, n, since) VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (user_id, kind) DO UPDATE SET n = excluded.n, since = CASE WHEN step = excluded.step THEN since ELSE excluded.since END, step = excluded.step",
                    params![u, kind, step, n, t],
                )?;
                tx.execute("INSERT OR IGNORE INTO emblems_now VALUES (?1, ?2)", params![u, kind])?;
            }
            tx.execute(
                "DELETE FROM user_emblems WHERE kind NOT IN (?1, ?2, ?3) AND NOT EXISTS (SELECT 1 FROM emblems_now w WHERE w.user_id = user_emblems.user_id AND w.kind = user_emblems.kind)",
                params![GIVEN[0], GIVEN[1], GIVEN[2]],
            )?;
            Ok(())
        };
        run().map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(list.len())
    }

    /// An administrator gives or takes one of GIVEN. Ok(false): it was so already.
    pub fn give_emblem(&self, user_id: i64, kind: &str, on: bool) -> Result<bool, String> {
        if !GIVEN.contains(&kind) {
            return Err(format!("An administrator gives {} only; the others come by themselves.", GIVEN.join(", ")));
        }
        let n = if on {
            self.conn.execute("INSERT OR IGNORE INTO user_emblems (user_id, kind, step, n, since) VALUES (?1, ?2, 1, 0, ?3)", params![user_id, kind, now()])
        } else {
            self.conn.execute("DELETE FROM user_emblems WHERE user_id = ?1 AND kind = ?2", params![user_id, kind])
        };
        n.map(|n| n > 0).map_err(|e| e.to_string())
    }

    /// Everything an account has: [{kind, step, n, since}], the given ones first
    pub fn emblems(&self, user_id: i64) -> Vec<Value> {
        self.conn
            .prepare("SELECT kind, step, n, since FROM user_emblems WHERE user_id = ?1 ORDER BY kind NOT IN ('early', 'contributor', 'tester'), since, kind")
            .and_then(|mut st| {
                st.query_map(params![user_id], |r| Ok(json!({ "kind": r.get::<_, String>(0)?, "step": r.get::<_, i64>(1)?, "n": r.get::<_, i64>(2)?, "since": r.get::<_, i64>(3)? })))
                    .map(|i| i.filter_map(Result::ok).collect())
            })
            .unwrap_or_default()
    }

    /// Who has one of GIVEN: (name, kind, since)
    pub fn emblems_given(&self) -> Vec<(String, String, i64)> {
        self.conn
            .prepare("SELECT u.name, e.kind, e.since FROM user_emblems e JOIN users u ON u.id = e.user_id WHERE e.kind IN ('early', 'contributor', 'tester') ORDER BY e.kind, u.name")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map(|i| i.filter_map(Result::ok).collect()))
            .unwrap_or_default()
    }

    /// The avatar and the emblem beside a name: ("" for none). An emblem chosen once and lost since is not shown.
    pub fn look(&self, user_id: i64) -> (String, String) {
        self.conn
            .query_row(
                "SELECT u.avatar, COALESCE((SELECT e.kind || ':' || e.step FROM user_emblems e WHERE e.user_id = u.id AND e.kind = u.emblem), '') FROM users u WHERE u.id = ?1",
                params![user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// `v` (a player in an answer) given their avatar and emblem; nothing is added for who has none
    pub fn put_look(&self, user_id: i64, v: &mut Value) {
        let (avatar, emblem) = self.look(user_id);
        if !avatar.is_empty() {
            v["avatar"] = json!(avatar);
        }
        if !emblem.is_empty() {
            v["emblem"] = json!(emblem);
        }
    }

    /// The kind of emblem the player chose ("" for none), whether they have it now or not
    pub fn emblem_choice(&self, user_id: i64) -> String {
        self.conn.query_row("SELECT emblem FROM users WHERE id = ?1", params![user_id], |r| r.get(0)).unwrap_or_default()
    }

    /// One of AVATARS, or "" for none; anything else is refused
    pub fn set_avatar(&self, user_id: i64, avatar: &str) -> bool {
        (avatar.is_empty() || AVATARS.contains(&avatar)) && self.conn.execute("UPDATE users SET avatar = ?1 WHERE id = ?2", params![avatar, user_id]).is_ok()
    }

    /// One the account has, or "" for none; anything else is refused
    pub fn set_emblem(&self, user_id: i64, kind: &str) -> bool {
        let has = kind.is_empty()
            || self.conn.query_row("SELECT COUNT(*) FROM user_emblems WHERE user_id = ?1 AND kind = ?2", params![user_id, kind], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0;
        has && self.conn.execute("UPDATE users SET emblem = ?1 WHERE id = ?2", params![kind, user_id]).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(name: &str) -> (Db, std::path::PathBuf) {
        let d = std::env::temp_dir().join(format!("sc64-emblems-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        (Db::open(&d).unwrap(), d)
    }

    fn has(db: &Db, u: i64) -> Vec<(String, i64, i64)> {
        let mut v: Vec<_> = db.emblems(u).iter().map(|e| (e["kind"].as_str().unwrap().to_string(), e["step"].as_i64().unwrap(), e["n"].as_i64().unwrap())).collect();
        v.sort();
        v
    }

    #[test]
    fn the_server_gives_what_its_records_say_and_takes_it_back() {
        let (mut db, d) = open("earned");
        let u: Vec<i64> = ["Ann", "Bob", "Cid", "Dan"].iter().map(|n| db.signup(None, n, "x").unwrap().id).collect();
        let games = |db: &Db, user: i64, n: i64, status: &str| {
            for i in 0..n {
                db.conn.execute("INSERT INTO games (game, name, map, started, status) VALUES (?1, 'g', 'm', 1, ?2)", params![format!("{}-{}-{}", user, status, i), status]).unwrap();
                db.conn.execute("INSERT INTO game_armies (game_id, army, user_id, name) VALUES (?1, 1, ?2, 'x')", params![db.conn.last_insert_rowid(), user]).unwrap();
            }
        };
        games(&db, u[0], 9, "done");
        games(&db, u[0], 5, "no result"); // (not counted, as on the player's page)
        games(&db, u[1], 50, "done");
        db.refresh_emblems().unwrap();
        assert_eq!(has(&db, u[0]), vec![], "nine games are not ten");
        assert_eq!(has(&db, u[1]), vec![("games".into(), 2, 50)]);
        games(&db, u[0], 1, "done-not");
        db.conn.execute("UPDATE games SET status = 'done' WHERE status = 'done-not'", []).unwrap();
        // the rating list: places one to three, from ten rated games on
        for (i, rated) in [(0, 10), (1, 9), (2, 30), (3, 40)] {
            db.conn.execute("UPDATE users SET mu = ?1, sigma = 50, rated = ?2 WHERE id = ?3", params![2000 - i as i64 * 100, rated, u[i]]).unwrap();
        }
        // Survival: this week's board gives no place yet, last week's does, a rejected run nothing
        let week = crate::survival::week_of(now());
        let run = |db: &Db, user: i64, week: i64, rounds: i64, status: i64| {
            db.conn.execute("INSERT INTO rsurv_runs (user_id, week, rounds, seconds, score, mode, seed, build, created, status) VALUES (?1, ?2, ?3, 9000, 1, 'ranked', 1, 'ui-1', 1, ?4)", params![user, week, rounds, status]).unwrap();
        };
        run(&db, u[3], week, 25, 0);
        run(&db, u[2], week - 1, 12, 1);
        run(&db, u[1], week - 1, 99, crate::survival::REJECTED);
        // the vault: own approved work alone
        for (i, (user, status, permission, orig, kind)) in
            [(2, "approved", "author", "", "map"), (2, "approved", "author", "", "map"), (3, "approved", "author", "Somebody", "map"), (3, "pending", "author", "", "mod"), (3, "approved", "allowed", "", "mod")].iter().enumerate()
        {
            db.conn.execute("INSERT INTO maps (folder, name, author, uploader, permission, bytes, sha256, created, status, orig_author, kind) VALUES (?1, 'n', 'a', ?2, ?3, 1, ?1, 1, ?4, ?5, ?6)",
                params![format!("f{}", i), u[*user], permission, status, orig, kind]).unwrap();
        }
        db.refresh_emblems().unwrap();
        assert_eq!(has(&db, u[0]), vec![("games".into(), 1, 10), ("rating".into(), 3, 1)]);
        assert_eq!(has(&db, u[1]), vec![("games".into(), 2, 50)], "second in the list, with nine rated games; the rejected run gives nothing");
        assert_eq!(has(&db, u[2]), vec![("maps".into(), 1, 2), ("rating".into(), 1, 3), ("rounds".into(), 1, 12), ("survival".into(), 2, 2), ("week".into(), 3, 1)]);
        assert_eq!(has(&db, u[3]), vec![("rounds".into(), 2, 25), ("survival".into(), 3, 1)]);
        // a place lost goes, with it the picture beside the name; what an administrator gave stays
        assert!(db.set_emblem(u[0], "rating") && db.give_emblem(u[0], "tester", true).unwrap());
        assert_eq!(db.look(u[0]).1, "rating:3");
        db.conn.execute("UPDATE users SET mu = 100 WHERE id = ?1", [u[0]]).unwrap();
        db.refresh_emblems().unwrap();
        assert_eq!(has(&db, u[0]), vec![("games".into(), 1, 10), ("tester".into(), 1, 0)]);
        assert_eq!((db.look(u[0]).1.as_str(), db.emblem_choice(u[0]).as_str()), ("", "rating"));
        assert!(db.give_emblem(u[0], "rating", true).is_err(), "an administrator gives no place");
        drop(db);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_big_server_is_worked_out_quickly() {
        let (mut db, d) = open("many");
        db.conn.execute_batch(
            "BEGIN; WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 5000) INSERT INTO users (id, name, pass, created, rated, mu) SELECT i, 'user' || i, '', 1, 20, 1000 + i FROM c;
             WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 50000) INSERT INTO games (id, game, name, map, started, status) SELECT i, 'g' || i, 'g', 'm', 1, 'done' FROM c;
             INSERT INTO game_armies (game_id, army, user_id, name) SELECT id, 1, id % 5000 + 1, 'x' FROM games; INSERT INTO game_armies (game_id, army, user_id, name) SELECT id, 2, id % 77 + 1, 'x' FROM games;
             INSERT INTO rsurv_runs (user_id, week, rounds, seconds, score, mode, seed, build, created) SELECT id % 5000 + 1, 2900 + id % 50, id % 40, 9000, 1, 'ranked', 1, 'ui-1', 1 FROM games WHERE id <= 10000; COMMIT;",
        ).unwrap();
        let t = std::time::Instant::now();
        let n = db.refresh_emblems().unwrap();
        println!("{} emblems of 5000 accounts, 50000 games, 10000 runs in {:?}", n, t.elapsed());
        assert!(n >= 5000 && t.elapsed().as_secs() < 20);
        drop(db);
        let _ = std::fs::remove_dir_all(&d);
    }
}
