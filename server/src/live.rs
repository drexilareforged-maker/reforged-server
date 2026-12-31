// Live replays (server 0.4.0, 2026-12-01): a game under way watched by anyone signed in, a few minutes behind (so that
// watching can't tell a player what the other side is doing now). A player's launcher sends its game's replay file as
// it grows (the game writes every beat's orders as it goes); the server keeps the bytes in memory with when each part
// came, and hands a watcher's launcher only what came longer ago than the delay. One player's file is the stream; if
// that player leaves early, another player's launcher takes it over where it was, when its file starts with the same
// bytes (a player's replay of the game is the game's, every player's alike but for the order in its head: `shared`).
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// A live game's stream, at most
pub const MAX_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_STREAMS: usize = 64;
/// The default delay; `sc64-server serve --live-delay <seconds>` sets another
pub const DELAY: Duration = Duration::from_secs(180);
/// A game that has ended stays in the list this long after its delay, so that its last part can be watched
pub const LISTED_AFTER: Duration = Duration::from_secs(120);
/// Another player may take a stream over once its sender has been quiet this long
const TAKEOVER: Duration = Duration::from_secs(30);

pub struct Stream {
    pub game: String,
    pub name: String,
    pub map: String,
    pub players: Vec<String>,
    pub sender: i64,
    pub data: Vec<u8>,
    /// (bytes so far, when they had come)
    marks: Vec<(usize, Instant)>,
    pub started: Instant,
    pub last: Instant,
    pub ended: Option<Instant>,
    /// (0.9.9, TODO 300) whether its head says that cheats were on; None: the head is not whole yet
    cheats: Option<bool>,
}

/// (0.9.9, TODO 300) Whether a replay was played with cheats: the battle's own word, in its head and in its options. The
/// lobby's word (setup.rs cheats()) is what its players agreed on; games started by hand with the switch on every PC
/// would have none, and are not to count for the ratings either (games.rs).
pub fn with_cheats(h: &sc64_replay::Header) -> bool {
    h.cheats || h.scenario.get("Options").and_then(|o| o.get("CheatsEnabled")).and_then(|v| v.as_str()) == Some("true")
}

pub struct Live {
    pub streams: HashMap<String, Stream>,
    pub delay: Duration,
}

/// How far two players' replays of one game are the same. Byte by byte; but each player's game writes the tables in the
/// replay's head (the lobby's options) in an order of its own, so two heads that say the same in the same length count
/// as one. (0.9.2, [headorder]: without that a takeover cut the stream back to the first option the two wrote at
/// another place, about 1,200 bytes: listed as watchable with a head nobody can open, and everything after it new, so
/// that watchers stood still for the length of the delay.)
fn shared(a: &[u8], b: &[u8]) -> usize {
    let same = |x: &[u8], y: &[u8]| x.iter().zip(y.iter()).take_while(|(p, q)| p == q).count();
    let plain = same(a, b);
    if plain == a.len().min(b.len()) {
        return plain;
    }
    match (sc64_replay::header(a), sc64_replay::header(b)) {
        (Ok(x), Ok(y))
            if plain < x.stream_offset
                && x.stream_offset == y.stream_offset
                && (&x.version, &x.replay_version, &x.map, &x.mods, &x.scenario) == (&y.version, &y.replay_version, &y.map, &y.mods, &y.scenario)
                && (&x.sources, x.cheats, &x.armies, x.seed) == (&y.sources, y.cheats, &y.armies, y.seed) =>
        {
            x.stream_offset + same(&a[x.stream_offset..], &b[y.stream_offset..])
        }
        _ => plain,
    }
}

/// `n`, or 0 when the first `n` bytes of a replay do not hold its whole head yet: nothing a watcher could open.
fn opens(data: &[u8], n: usize) -> usize {
    const START: &[u8] = b"Supreme Commander";
    let d = &data[..n];
    let k = n.min(START.len());
    if d[..k] == START[..k] && sc64_replay::header(d).is_err() { 0 } else { n }
}

impl Default for Live {
    fn default() -> Self {
        Live { streams: HashMap::new(), delay: DELAY }
    }
}

impl Live {
    /// Bytes of game `game`'s replay from player `user`, starting at `offset` of their file; `end`: their game has
    /// ended. `about`: the game's name, map and players (from its lobby), for a new stream. Ok: the stream's length
    /// now. Err: why not, for the launcher (with the offset to send from when it skipped ahead).
    pub fn append(&mut self, game: &str, user: i64, offset: usize, bytes: &[u8], end: bool, about: impl FnOnce() -> (String, String, Vec<String>)) -> Result<usize, String> {
        let now = Instant::now();
        if !self.streams.contains_key(game) {
            if offset != 0 {
                return Err("send from 0".into());
            }
            if self.streams.len() >= MAX_STREAMS {
                return Err("too many live games right now".into());
            }
            let (name, map, players) = about();
            self.streams.insert(
                game.to_string(),
                Stream { game: game.to_string(), name, map, players, sender: user, data: Vec::new(), marks: Vec::new(), started: now, last: now, ended: None, cheats: None },
            );
        }
        let s = self.streams.get_mut(game).unwrap();
        if s.sender != user {
            // (another player's file: taken over when its sender has gone quiet, or its game has ended while this
            // player's goes on. 0.5.0: a player who leaves plays on alone in their own game for a moment, so their
            // file's last beats are not the battle's: the new sender sends its file from the start, and the stream
            // is theirs from the first byte where the two differ.)
            let quiet = now.duration_since(s.last) > TAKEOVER;
            if !(quiet || s.ended.is_some()) {
                return Ok(s.data.len()); // (not this player's to send: told where it stands, nothing kept)
            }
            if offset != 0 {
                return Err("send from 0".into());
            }
            let common = shared(&s.data, bytes);
            // (0.9.2, [livemarks]: what the two share had come when the first part reaching that far came. That part's
            // mark was dropped when it went past `common`, and until the delay was over again a new watcher was told
            // that the game can't be watched yet.)
            let shared_since = s.marks.iter().find(|(n, _)| *n >= common).map(|(_, t)| *t);
            s.data.truncate(common);
            s.cheats = None; // (read again: the head may be the new sender's)
            s.marks.retain(|(n, _)| *n < common);
            if let Some(t) = shared_since.filter(|_| common > 0) {
                s.marks.push((common, t));
            }
            s.sender = user;
            s.ended = None;
        }
        if offset > s.data.len() {
            return Err(format!("send from {}", s.data.len()));
        }
        let new = &bytes[(s.data.len() - offset).min(bytes.len())..];
        if s.data.len() + new.len() > MAX_BYTES {
            return Err("this game's live replay is too large".into());
        }
        if !new.is_empty() {
            s.data.extend_from_slice(new);
            s.marks.push((s.data.len(), now));
        }
        if s.cheats.is_none() {
            s.cheats = sc64_replay::header(&s.data).ok().map(|h| with_cheats(&h));
        }
        s.last = now;
        if end {
            s.ended = Some(now);
        }
        Ok(s.data.len())
    }

    /// (0.9.9) Whether game `game`'s stream says that cheats were on
    pub fn cheated(&self, game: &str) -> bool {
        self.streams.get(game).map_or(false, |s| s.cheats == Some(true))
    }

    /// How much of the stream a watcher may have now: what came before the delay; all of it once the game has ended
    /// that long ago.
    pub fn available(&self, game: &str) -> Option<(usize, bool)> {
        let s = self.streams.get(game)?;
        let now = Instant::now();
        let ended_long_ago = s.ended.map_or(false, |t| now.duration_since(t) >= self.delay);
        if ended_long_ago {
            return Some((opens(&s.data, s.data.len()), true));
        }
        let n = s.marks.iter().rev().find(|(_, t)| now.duration_since(*t) >= self.delay).map(|(n, _)| *n).unwrap_or(0);
        Some((opens(&s.data, n), false))
    }

    /// The live games for the list: those that have bytes a watcher may have, or will soon (an ended one until its last
    /// part has been there LISTED_AFTER).
    pub fn list(&self) -> Vec<serde_json::Value> {
        let now = Instant::now();
        let mut v: Vec<&Stream> = self.streams.values().filter(|s| s.ended.map_or(true, |t| now.duration_since(t) < self.delay + LISTED_AFTER)).collect();
        v.sort_by_key(|s| std::cmp::Reverse(s.started));
        v.iter()
            .map(|s| {
                let (avail, _) = self.available(&s.game).unwrap_or((0, false));
                serde_json::json!({
                    "game": s.game, "name": s.name, "map": s.map, "players": s.players, "seconds": now.duration_since(s.started).as_secs(),
                    "delay": self.delay.as_secs(), "watchable": avail > 0, "ended": s.ended.is_some(),
                })
            })
            .collect()
    }

    /// Streams done with: ended (and watched out) a quarter of an hour ago, or silent for ten minutes.
    pub fn sweep(&mut self) {
        let now = Instant::now();
        let delay = self.delay;
        self.streams.retain(|_, s| match s.ended {
            Some(t) => now.duration_since(t) < delay + Duration::from_secs(900),
            None => now.duration_since(s.last) < Duration::from_secs(600) + delay,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn about() -> (String, String, Vec<String>) {
        ("A game".into(), "SCMP_009".into(), vec!["Alice".into(), "Bob".into()])
    }

    #[test]
    fn a_leaver_s_stream_taken_over_from_where_the_games_differ() {
        let mut l = Live { delay: Duration::from_millis(1), ..Default::default() };
        let about = || ("g".to_string(), "m".to_string(), vec![]);
        // (Bob sends first; then his game plays on alone after leaving: its last bytes are not the battle's)
        assert_eq!(l.append("g", 2, 0, b"HEADERabcdeBOB-ALONE", true, about), Ok(20));
        // (Alice's goes on: her next part is refused until she sends her file from the start)
        assert_eq!(l.append("g", 1, 20, b"more", false, about), Err("send from 0".to_string()));
        assert_eq!(l.append("g", 1, 0, b"HEADERabcdefghij", false, about), Ok(16));
        assert_eq!(&l.streams["g"].data[..], b"HEADERabcdefghij");
        assert!(l.streams["g"].ended.is_none(), "the battle goes on");
        // (and Bob's posts are hers now to ignore)
        assert_eq!(l.append("g", 2, 20, b"x", false, about), Ok(16));
    }

    #[test]
    fn a_stream_behind_its_delay() {
        let mut l = Live { delay: Duration::from_millis(200), ..Default::default() };
        assert!(l.append("g", 1, 5, b"xx", false, about).is_err(), "a new stream starts at 0");
        assert_eq!(l.append("g", 1, 0, b"hello", false, about).unwrap(), 5);
        assert_eq!(l.append("g", 1, 3, b"lo world", false, about).unwrap(), 11, "what it had is not kept twice");
        assert_eq!(l.available("g"), Some((0, false)), "nothing before the delay");
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(l.available("g"), Some((11, false)));
        assert_eq!(l.append("g", 2, 0, b"other", false, about).unwrap(), 11, "another player's bytes are not taken while the sender sends");
        assert_eq!(&l.streams["g"].data, b"hello world");
        assert!(l.append("g", 1, 20, b"!", false, about).unwrap_err().contains("send from 11"));
        assert_eq!(l.list()[0]["players"][1], "Bob");
        assert_eq!(l.list()[0]["watchable"], true);
        l.append("g", 1, 11, b"!", true, about).unwrap();
        assert_eq!(l.available("g"), Some((11, false)), "the end, too, waits out the delay");
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(l.available("g"), Some((12, true)));
        assert_eq!((l.list()[0]["ended"].as_bool(), l.list()[0]["watchable"].as_bool()), (Some(true), Some(true)), "an ended game stays listed a while, all of it there");
    }

    #[test]
    fn a_takeover_keeps_when_the_shared_part_came() {
        let mut l = Live { delay: Duration::from_millis(200), ..Default::default() };
        l.append("g", 1, 0, b"HEADER", false, about).unwrap();
        l.append("g", 1, 6, b"abcdefgh", true, about).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(l.available("g"), Some((14, true)));
        // (the other player's game goes on; their file so far is the same up to its tenth byte)
        assert_eq!(l.append("g", 2, 0, b"HEADERabcdXY", false, about), Ok(12));
        assert_eq!(l.available("g"), Some((10, false)), "the shared part came long ago: watchers keep it");
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(l.available("g"), Some((12, false)));
        // (nothing shared: nothing to watch before its delay)
        l.streams.get_mut("g").unwrap().ended = Some(Instant::now());
        assert_eq!(l.append("g", 1, 0, b"other", false, about), Ok(5));
        assert_eq!(l.available("g"), Some((0, false)));
    }

    // A replay's head with these options, in this order, then `stream`
    fn replay(options: &[(&str, &str)], stream: &[u8]) -> Vec<u8> {
        let mut table = vec![4u8];
        for (k, v) in options {
            for t in [k, v] {
                table.push(1);
                table.extend(t.as_bytes());
                table.push(0);
            }
        }
        table.push(5);
        let mut d = b"Supreme Commander v1.50.3839\0\r\n\0Replay v1.9\r\n/maps/x/x.scmap\0\r\n\x1a\0".to_vec();
        d.extend(2u32.to_le_bytes());
        d.extend([4, 5]);
        d.extend((table.len() as u32).to_le_bytes());
        d.extend(&table);
        d.extend([0, 0, 0]);
        d.extend(777u32.to_le_bytes());
        d.extend(stream);
        d
    }

    #[test]
    fn two_players_heads_in_another_order_are_one_game() {
        let a = replay(&[("UnitCap", "1000"), ("Share", "all"), ("Speed", "normal")], b"beats-ALONE");
        let b = replay(&[("Share", "all"), ("Speed", "normal"), ("UnitCap", "1000")], b"beats and more");
        let head = sc64_replay::header(&a).unwrap().stream_offset;
        assert_eq!(a[head..], b"beats-ALONE"[..]);
        assert!(a.iter().zip(&b).take_while(|(x, y)| x == y).count() < head, "the two files differ in their heads");
        assert_eq!(shared(&a, &b), head + 5);
        let mut l = Live { delay: Duration::from_millis(200), ..Default::default() };
        l.append("g", 1, 0, &a, true, about).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(l.append("g", 2, 0, &b, false, about), Ok(b.len()));
        // (what the two share is still there for watchers at once, under the head they already have)
        assert_eq!(l.available("g"), Some((head + 5, false)));
        assert_eq!(l.streams["g"].data[..head], a[..head]);
        assert_eq!(l.streams["g"].data[head..], b[head..]);
        // (another game's option: not the same head)
        let c = replay(&[("Share", "all"), ("Speed", "normal"), ("UnitCap", "1500")], b"beats and more");
        assert!(shared(&a, &c) < head);
    }

    #[test]
    fn a_head_not_whole_yet_is_not_watchable() {
        let a = replay(&[("Share", "all")], b"beats");
        let head = a.len() - 5;
        let mut l = Live { delay: Duration::ZERO, ..Default::default() };
        l.append("g", 1, 0, &a[..head - 1], false, about).unwrap();
        assert_eq!((l.available("g"), l.list()[0]["watchable"].as_bool()), (Some((0, false)), Some(false)));
        l.append("g", 1, head - 1, &a[head - 1..], false, about).unwrap();
        assert_eq!((l.available("g"), l.list()[0]["watchable"].as_bool()), (Some((a.len(), false)), Some(true)));
    }

    // (0.9.9, TODO 300) the head's word on cheats, also when it comes in parts and when another player takes over
    #[test]
    fn a_stream_says_that_cheats_were_on() {
        // a head as the game writes it: the scenario with its Options in it; `mark`: the head's own byte
        let head = |cheats: &str, mark: u8| {
            let mut table = vec![4u8, 1];
            table.extend(b"Options\0\x04\x01CheatsEnabled\0\x01");
            table.extend(cheats.as_bytes());
            table.extend(b"\0\x05\x05");
            let mut d = b"Supreme Commander v1.50.3839\0\r\n\0Replay v1.9\r\n/maps/x/x.scmap\0\r\n\x1a\0".to_vec();
            d.extend(2u32.to_le_bytes());
            d.extend([4, 5]);
            d.extend((table.len() as u32).to_le_bytes());
            d.extend(&table);
            d.extend([0, mark, 0]);
            d.extend(777u32.to_le_bytes());
            d.extend(b"beats");
            d
        };
        let (on, off) = (head("true", 0), head("false", 0));
        assert_eq!(sc64_replay::header(&on).unwrap().scenario["Options"]["CheatsEnabled"], "true");
        let mut l = Live { delay: Duration::ZERO, ..Default::default() };
        l.append("g", 1, 0, &on[..60], false, about).unwrap();
        assert!(!l.cheated("g"), "not known yet");
        l.append("g", 1, 60, &on[60..], false, about).unwrap();
        assert!(l.cheated("g") && !l.cheated("another"));
        l.append("h", 1, 0, &off, true, about).unwrap();
        assert!(!l.cheated("h"));
        l.append("h", 2, 0, &on, false, about).unwrap();
        assert!(l.cheated("h"), "the one who takes over sends the head anew");
        assert!(with_cheats(&sc64_replay::header(&head("false", 1)).unwrap()), "the head's own mark is enough");
        assert!(!with_cheats(&sc64_replay::header(&off).unwrap()));
    }

    // Real recordings, when a folder of them is named: SC64_CHEAT_REPLAYS=<folder>, files on-*.SCFAReplay and off-*.SCFAReplay
    #[test]
    fn real_recordings_say_it_too() {
        let Ok(dir) = std::env::var("SC64_CHEAT_REPLAYS") else { return };
        let mut seen = (0, 0);
        for f in std::fs::read_dir(dir).unwrap().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let h = sc64_replay::header(&std::fs::read(f.path()).unwrap()).unwrap();
            assert_eq!(with_cheats(&h), name.starts_with("on-"), "{}", name);
            if name.starts_with("on-") { seen.0 += 1 } else { seen.1 += 1 }
        }
        println!("recordings with cheats {}, without {}", seen.0, seen.1);
        assert!(seen.0 > 0 && seen.1 > 0);
    }

    #[test]
    fn a_stream_taken_over() {
        let mut l = Live { delay: Duration::from_millis(1), ..Default::default() };
        l.append("g", 1, 0, b"abcdef", false, about).unwrap();
        l.streams.get_mut("g").unwrap().last -= Duration::from_secs(31);
        // (0.5.0: a quiet sender's stream is taken over by another player's file sent from the start; it keeps what the
        // two share and is theirs from where they differ)
        assert_eq!(l.append("g", 2, 4, b"efgh", false, about), Err("send from 0".to_string()), "a takeover starts at 0");
        assert_eq!(l.append("g", 2, 0, b"abcdefgh", false, about).unwrap(), 8, "the same bytes: theirs from now on");
        assert_eq!(l.streams["g"].sender, 2);
        assert_eq!(&l.streams["g"].data, b"abcdefgh");
        assert_eq!(l.append("g", 1, 8, b"zz", false, about).unwrap(), 8, "the old sender is not heard any more");
    }
}
