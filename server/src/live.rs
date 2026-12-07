// Live replays (server 0.4.0, 2026-12-01): a game under way watched by anyone signed in, a few minutes behind (so that
// watching can't tell a player what the other side is doing now). A player's launcher sends its game's replay file as
// it grows (the game writes every beat's orders as it goes); the server keeps the bytes in memory with when each part
// came, and hands a watcher's launcher only what came longer ago than the delay. One player's file is the stream; if
// that player leaves early, another player's launcher takes it over where it was, when its file starts with the same
// bytes (a player's replay of the game is the game's, every player's alike).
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
}

pub struct Live {
    pub streams: HashMap<String, Stream>,
    pub delay: Duration,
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
                Stream { game: game.to_string(), name, map, players, sender: user, data: Vec::new(), marks: Vec::new(), started: now, last: now, ended: None },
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
            let common = s.data.iter().zip(bytes.iter()).take_while(|(a, b)| a == b).count();
            s.data.truncate(common);
            s.marks.retain(|(n, _)| *n <= common);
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
        s.last = now;
        if end {
            s.ended = Some(now);
        }
        Ok(s.data.len())
    }

    /// How much of the stream a watcher may have now: what came before the delay; all of it once the game has ended
    /// that long ago.
    pub fn available(&self, game: &str) -> Option<(usize, bool)> {
        let s = self.streams.get(game)?;
        let now = Instant::now();
        let ended_long_ago = s.ended.map_or(false, |t| now.duration_since(t) >= self.delay);
        if ended_long_ago {
            return Some((s.data.len(), true));
        }
        let n = s.marks.iter().rev().find(|(_, t)| now.duration_since(*t) >= self.delay).map(|(n, _)| *n).unwrap_or(0);
        Some((n, false))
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
