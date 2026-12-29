// (server 0.8.2, gamecode4, 2026-12-21) Why online starts end the way they do. A launcher's lobby (mode 2) is "starting"
// from the host's Launch until the host's game begins the battle ("launched"); most do, about one in five before 0.8.2
// did not, and the reason lived only in the lobby's memory (the cancel text said it to the players, then it was gone).
// Each start now ends in ONE line: ok, or why not. The line is printed (the journal) and appended to
// <data>/launch-stats.log, which `sc64-server launch-stats` and GET /api/v1/admin/launch-stats read.
//
// Anonymous: no player name, account id or address. What is in a line: the time, the class of the reason, the archives
// that differ (class "code": archive names such as gamedata/lua.scd, the file names of a mod copied into the game's
// folder), the game builds and launcher versions of the lobby's members (the distinct ones), how many were in the start
// and how many seconds it lasted. The reason's text itself is never kept: it names players.
//
// Classes: ok | code | program | scripts | map | mod | player left | lobby closed | timeout | connect | game closed | other
//   code, program, scripts: the host's game says another player's game differs from its own in that part of the
//     version check (identity.cpp: the game code, the program, our scripts)
//   map, mod: a player lacks the map, or a sim mod, or has another copy
//   player left: a player left the lobby or its launcher left the start; lobby closed: the host left or the lobby closed
//   timeout: a player's launcher went silent during the start, or the start was still going after START_TIMEOUT
//   connect: the games could not connect to each other, to their launchers, or the launcher to the server's start check
//   game closed: a game closed before the battle began; other: any other text
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// A start that is still going after this long is counted as a timeout (once; it is left to go on)
pub const START_TIMEOUT: Duration = Duration::from_secs(300);
pub const FILE: &str = "launch-stats.log";

/// One finished start
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchEnd {
    pub class: &'static str,
    /// class "code": "gamedata/lua.scd:changed", "gamedata/x.scd:extra", "gamedata/y.scd:missing"
    pub archives: Vec<String>,
    /// how many more the game's text did not name ("+2")
    pub more: u32,
    pub games: Vec<String>,
    pub launchers: Vec<String>,
    pub players: usize,
    pub secs: u64,
    /// class "game closed", from a launcher after 0.23.7: why the game closed
    pub closed: Option<GameClosed>,
}

/// (fix-online3, TODO 70, 2026-12-23) Why a player's game closed before the battle, as their launcher read it from the
/// game's exit code and its log (launcher/online closed.rs): words of these lists and numbers only, so nothing about a
/// person can come in here.
#[derive(Clone, Debug, PartialEq)]
pub struct GameClosed {
    pub reason: &'static str,
    pub stage: &'static str,
    pub exit: Option<i32>,
    pub ran: Option<u64>,
}

const REASONS: [&str; 11] = ["window", "menu", "crash", "card", "menus", "map", "blocked", "hung", "killed", "error", "unknown"];
const STAGES: [&str; 5] = ["start", "check", "connect", "ready", "launch"];

impl GameClosed {
    /// From what a launcher sent; None when it sent no reason (0.23.7 and before) or one not known here
    pub fn said(reason: Option<&str>, stage: Option<&str>, exit: Option<i64>, ran: Option<u64>) -> Option<GameClosed> {
        let reason = REASONS.iter().copied().find(|r| Some(*r) == reason)?;
        let stage = STAGES.iter().copied().find(|s| Some(*s) == stage).unwrap_or("?");
        Some(GameClosed { reason, stage, exit: exit.and_then(|e| i32::try_from(e).ok()), ran: ran.map(|r| r.min(86400)) })
    }
}

/// A version as one safe word: letters, digits and ._+- only, 24 characters at most; "?" when there is none
pub fn word(s: &str) -> String {
    let t: String = s.trim().chars().take(24).map(|c| if c.is_ascii_alphanumeric() || "._+-".contains(c) { c } else { '_' }).collect();
    if t.is_empty() {
        "?".into()
    } else {
        t
    }
}

/// The distinct values, in order, each as a word
pub fn distinct<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        let w = word(v);
        if !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

/// "2026-12-21T12:00:00Z" for the seconds since 1970
pub fn iso(t: i64) -> String {
    let (days, secs) = (t.div_euclid(86400), t.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, secs / 3600, secs % 3600 / 60, secs % 60)
}

impl LaunchEnd {
    /// The one line, without the time prefix: "class=code archives=gamedata/lua.scd:changed more=2 game=ui-75 ..."
    pub fn line(&self, at: i64) -> String {
        let class = self.class.replace(' ', "_");
        let mut s = format!("t={} at={} class={}", at, iso(at), class);
        if !self.archives.is_empty() {
            s.push_str(&format!(" archives={}", self.archives.join(",")));
        }
        if self.more > 0 {
            s.push_str(&format!(" more={}", self.more));
        }
        s.push_str(&format!(" game={} launcher={} players={} secs={}", self.games.join(","), self.launchers.join(","), self.players, self.secs));
        if let Some(c) = &self.closed {
            s.push_str(&format!(" reason={} stage={}", c.reason, c.stage));
            if let Some(e) = c.exit {
                s.push_str(&if e < 0 { format!(" exit=0x{:08X}", e as u32) } else { format!(" exit={}", e) });
            }
            if let Some(r) = c.ran {
                s.push_str(&format!(" ran={}", r));
            }
        }
        s
    }
}

/// The part of a cancel text after "differs from the host's:", up to the end of its sentence (a "." outside the [..]
/// that holds the archives' names), and that bracket's content
fn differs_part(text: &str) -> Option<(String, Option<String>)> {
    // (ui-87: "The host's game differs from everyone else's: ..." when only the host's is another)
    let at = ["differs from the host's:", "differs from everyone else's:"].iter().filter_map(|m| text.find(m).map(|i| i + m.len())).min()?;
    let rest = &text[at..];
    let mut depth = 0i32;
    let mut end = rest.len();
    let chars: Vec<(usize, char)> = rest.char_indices().collect();
    for (k, &(i, c)) in chars.iter().enumerate() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            '.' if depth <= 0 && chars.get(k + 1).map_or(true, |&(_, n)| n == ' ') => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let seg = rest[..end].trim().to_string();
    let bracket = seg.find('[').and_then(|a| seg.rfind(']').filter(|b| *b > a).map(|b| seg[a + 1..b].to_string()));
    Some((seg, bracket))
}

/// "gamedata/lua.scd differs; extra: gamedata/a.scd / ...Russian..." -> the archives named (English part), "+N" more
fn archives_of(detail: &str) -> (Vec<String>, u32) {
    let en = detail.split(" / ").next().unwrap_or("");
    let (en, more) = match en.rfind(" +") {
        Some(i) if en[i + 2..].len() > 0 && en[i + 2..].bytes().all(|b| b.is_ascii_digit()) => (&en[..i], en[i + 2..].parse().unwrap_or(0)),
        _ => (en, 0),
    };
    let mut out: Vec<String> = Vec::new();
    for item in en.split("; ") {
        let item = item.trim();
        let (kind, name) = if let Some(n) = item.strip_suffix(" differs") {
            ("changed", n)
        } else if let Some(n) = item.strip_prefix("extra: ") {
            ("extra", n)
        } else if let Some(n) = item.strip_prefix("missing: ") {
            ("missing", n)
        } else {
            continue;
        };
        let name: String = name.trim().chars().take(40).map(|c| if c.is_ascii_alphanumeric() || "._-/".contains(c) { c } else { '_' }).collect();
        if name.is_empty() {
            continue;
        }
        let entry = format!("{}:{}", name, kind);
        if !out.contains(&entry) && out.len() < 8 {
            out.push(entry);
        }
    }
    (out, more)
}

/// The class of a cancel text (what a member's launcher or game said), the archives it names (class "code") and how many
/// more. The text is read here and thrown away: it names players.
pub fn classify(text: &str) -> (&'static str, Vec<String>, u32) {
    if let Some((seg, bracket)) = differs_part(text) {
        let class = if seg.contains("the game code") {
            "code"
        } else if seg.contains("the program") {
            "program"
        } else if seg.contains("our scripts") {
            "scripts"
        } else {
            "other"
        };
        if class == "code" {
            if let Some(b) = bracket {
                let (names, more) = archives_of(&b);
                return (class, names, more);
            }
        }
        return (class, Vec::new(), 0);
    }
    let t = text.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| t.contains(n));
    let class = if has(&["left before the battle", " left the start", " left, so the game"]) {
        "player left"
    } else if has(&["closed before the battle"]) {
        "game closed"
    } else if has(&["this map"]) {
        "map"
    } else if has(&["the mod ", "version of the mod"]) {
        "mod"
    } else if has(&["didn't connect", "couldn't reach", "refused by the host", "network port", "start check", "took too long"]) {
        "connect"
    } else if has(&["timed out", "timeout"]) {
        "timeout"
    } else {
        "other"
    };
    (class, Vec::new(), 0)
}

/// Where the lines go: printed, and appended to a file when there is a path (a test's, or <data>/launch-stats.log)
#[derive(Default)]
pub struct LaunchLog {
    pub path: Option<PathBuf>,
    /// the last lines written, newest last (for tests and for the admin's quick look)
    pub recent: Vec<String>,
    /// (0.9.6) the last lines of `write_reach`, newest last (for tests)
    pub reach: Vec<String>,
}

/// (0.9.6) How far a start that ended badly had come with its relays: its members, those whose launcher was heard at the main
/// relay since the start began, and the bridge's legs (src/bridge.rs) with those the remote relay had answered
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    pub members: usize,
    pub at_main: usize,
    /// ... and whose game's packets came there
    pub sent: usize,
    pub legs: usize,
    pub legs_bound: usize,
}

impl LaunchLog {
    pub fn write(&mut self, e: &LaunchEnd) {
        self.write_at(e, crate::db::now());
    }

    /// (0.9.6) After a start's line, when it did not begin a battle: counts only, no names. A line of its own, printed and not
    /// in the file, so that whatever reads launch-stats.log finds it as it was.
    pub fn write_reach(&mut self, lobby: u64, e: &LaunchEnd, r: Reach) {
        if e.class == "ok" {
            return;
        }
        let line = format!("lobby {} start ended ({}): {} of {} member(s) bound at the main relay, {} of {} leg(s) bound at the remote relay, {} sent game packets through the main relay", lobby, e.class, r.at_main, r.members, r.legs_bound, r.legs, r.sent);
        println!("sc64-server: {}", line);
        self.reach.push(line);
        if self.reach.len() > 100 {
            self.reach.drain(..50);
        }
    }

    pub fn write_at(&mut self, e: &LaunchEnd, at: i64) {
        let line = e.line(at);
        println!("sc64-server: launch-end {}", line);
        if let Some(p) = &self.path {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{}", line);
            }
        }
        self.recent.push(line);
        if self.recent.len() > 100 {
            self.recent.drain(..50);
        }
    }
}

/// The counts from the lines at `path` that are not older than `since` (seconds since 1970; 0: all). A line that does not
/// parse is skipped.
pub fn stats(path: &std::path::Path, since: i64) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let (mut total, mut ok, mut mixed_games, mut mixed_launchers) = (0u64, 0u64, 0u64, 0u64);
    let mut classes: BTreeMap<String, u64> = BTreeMap::new();
    let mut archives: BTreeMap<String, u64> = BTreeMap::new();
    let mut closed: BTreeMap<String, u64> = BTreeMap::new();
    let mut games: BTreeMap<String, u64> = BTreeMap::new();
    let mut launchers: BTreeMap<String, u64> = BTreeMap::new();
    let (mut first, mut last) = (i64::MAX, 0i64);
    for line in text.lines() {
        let kv: BTreeMap<&str, &str> = line.split(' ').filter_map(|p| p.split_once('=')).collect();
        let (Some(t), Some(class)) = (kv.get("t").and_then(|t| t.parse::<i64>().ok()), kv.get("class")) else { continue };
        if t < since {
            continue;
        }
        first = first.min(t);
        last = last.max(t);
        total += 1;
        *classes.entry(class.replace('_', " ")).or_default() += 1;
        if *class == "ok" {
            ok += 1;
        }
        if *class == "game_closed" {
            // (a line from before the reasons, or from an older launcher: "not said")
            *closed.entry(kv.get("reason").map_or("not said".into(), |r| format!("{} at {}", r, kv.get("stage").unwrap_or(&"?")))).or_default() += 1;
        }
        for a in kv.get("archives").map(|a| a.split(',')).into_iter().flatten().filter(|a| !a.is_empty()) {
            *archives.entry(a.to_string()).or_default() += 1;
        }
        if let Some(g) = kv.get("game") {
            *games.entry(g.to_string()).or_default() += 1;
            if g.contains(',') {
                mixed_games += 1;
            }
        }
        if let Some(l) = kv.get("launcher") {
            *launchers.entry(l.to_string()).or_default() += 1;
            if l.contains(',') {
                mixed_launchers += 1;
            }
        }
    }
    json!({
        "total": total, "ok": ok, "failed": total - ok, "classes": classes, "closed": closed, "archives": archives, "games": games, "launchers": launchers,
        "mixed_games": mixed_games, "mixed_launchers": mixed_launchers,
        "first": if total > 0 { json!(first) } else { Value::Null }, "last": if total > 0 { json!(last) } else { Value::Null },
    })
}

/// The counts as lines for a person (the CLI's)
pub fn report(v: &Value) -> String {
    let n = |k: &str| v[k].as_u64().unwrap_or(0);
    let mut s = String::new();
    let (total, ok) = (n("total"), n("ok"));
    if total == 0 {
        return "no online starts recorded in that time\n".into();
    }
    s.push_str(&format!("{} starts: {} began a battle ({}%), {} did not\n", total, ok, ok * 100 / total, total - ok));
    let section = |s: &mut String, title: &str, key: &str, skip_ok: bool| {
        if let Some(o) = v[key].as_object() {
            let mut rows: Vec<(&String, u64)> = o.iter().filter(|(k, _)| !(skip_ok && *k == "ok")).map(|(k, c)| (k, c.as_u64().unwrap_or(0))).collect();
            rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            if !rows.is_empty() {
                s.push_str(&format!("{}:\n", title));
                for (k, c) in rows {
                    s.push_str(&format!("  {:>5}  {}\n", c, k));
                }
            }
        }
    };
    section(&mut s, "why not (class)", "classes", true);
    section(&mut s, "why a game closed, and how far it had come", "closed", false);
    section(&mut s, "archives named (class code)", "archives", false);
    section(&mut s, "game builds in the starts", "games", false);
    section(&mut s, "launcher versions in the starts", "launchers", false);
    s.push_str(&format!("starts with different game builds in them: {}; with different launcher versions: {}\n", n("mixed_games"), n("mixed_launchers")));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_s_own_case_names_its_archives() {
        let t = "PlayerNameTwenty20ch's game differs from the host's: the game code [gamedata/lua.scd differs; extra: gamedata/01_UnitCap_Incr.. +2 / gamedata/lua.scd отличается; лишнее: gamedata/01_UnitCap_Incr.. +2]. Everyone needs the same version.";
        let (class, names, more) = classify(t);
        assert_eq!(class, "code");
        assert_eq!(names, vec!["gamedata/lua.scd:changed".to_string(), "gamedata/01_UnitCap_Incr..:extra".to_string()]);
        assert_eq!(more, 2);
    }

    #[test]
    fn program_scripts_and_both() {
        assert_eq!(classify("Nine's game differs from the host's: the program. Everyone needs the same version.").0, "program");
        assert_eq!(classify("Nine's game differs from the host's: our scripts. Everyone needs the same version.").0, "scripts");
        // the code is the one a person can act on: named first when several differ
        assert_eq!(classify("Nine's game differs from the host's: the program and the game code. Delete the mod's .scd from gamedata.").0, "code");
        // the tail (the fix) and a later problem do not change the class
        assert_eq!(classify("A's game differs from the host's: the program. Ten's copy of this map differs from the host's.").0, "program");
        // a player's name that says "the game code" is not the reason
        assert_eq!(classify("the game code's game differs from the host's: the program. x").0, "program");
    }

    #[test]
    fn other_classes() {
        assert_eq!(classify("The host doesn't have this map.").0, "map");
        assert_eq!(classify("Bob doesn't have the mod Total Mayhem.").0, "mod");
        assert_eq!(classify("Bob's copy of the mod Total Mayhem differs from the host's.").0, "mod");
        assert_eq!(classify("Bob left, so the game didn't start.").0, "player left");
        assert_eq!(classify("Bob left the start.").0, "player left");
        assert_eq!(classify("Bob left before the battle.").0, "player left");
        assert_eq!(classify("Bob's game closed before the battle.").0, "game closed");
        assert_eq!(classify("Bob's game didn't connect to its launcher.").0, "connect");
        assert_eq!(classify("Bob's game couldn't reach the host's (timeout).").0, "connect");
        assert_eq!(classify("Bob, Cy's games didn't connect in time.").0, "connect");
        assert_eq!(classify("Bob's launcher could not reach the server's start check after several tries").0, "connect");
        assert_eq!(classify("The game couldn't start.").0, "other");
        assert_eq!(classify("").0, "other");
    }

    #[test]
    fn the_line_has_no_text_of_the_reason() {
        let e = LaunchEnd { class: "player left", archives: vec![], more: 0, games: vec!["ui-75".into(), "ui-74".into()], launchers: vec!["0.23.2".into(), "?".into()], players: 3, secs: 41, closed: None };
        let l = e.line(1_766_318_400);
        assert_eq!(l, "t=1766318400 at=2025-12-21T12:00:00Z class=player_left game=ui-75,ui-74 launcher=0.23.2,? players=3 secs=41");
        let e = LaunchEnd { class: "game closed", closed: GameClosed::said(Some("crash"), Some("ready"), Some(-1073741819), Some(17)), ..e };
        assert!(e.line(0).ends_with(" class=game_closed game=ui-75,ui-74 launcher=0.23.2,? players=3 secs=41 reason=crash stage=ready exit=0xC0000005 ran=17"), "{}", e.line(0));
        // only the known words come in
        assert_eq!(GameClosed::said(Some("Bob crash"), Some("ready"), None, None), None);
        assert_eq!(GameClosed::said(None, Some("ready"), Some(1), None), None);
        assert_eq!(GameClosed::said(Some("window"), Some("Bob"), Some(1 << 40), None), Some(GameClosed { reason: "window", stage: "?", exit: None, ran: None }));
        assert_eq!(word("ui 75;x"), "ui_75_x");
        assert_eq!(word(""), "?");
    }
}
