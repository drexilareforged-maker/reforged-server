// (server 0.9.3, 2026-12-27) Lobbies that start by themselves. The server keeps some standing in the lobby list, one of each
// listed in auto-lobbies.json (beside the data; read again when it changes; no file: none), and nobody is their host: the
// map, options and starts are the list's. When every start is taken, or the players voted to begin with fewer, everyone has
// READY_FOR to press Ready; who doesn't is moved out, and the lobby waits for others. With everyone Ready the game starts
// after COUNTDOWN. A game under way leaves the list and a new lobby takes its place. Players can vote one of them out.
//   { "lobbies": [ { "key": "setons", "name": "Seton's Clutch 4v4", "map": "SCMP_009", "spots": 8,
//                    "setup": { "options": {...}, "mods": [], "slots": [ { "kind": "open", "team": 1 }, ... ] } } ] }
// In the game one of the players' PCs has the host's part, as always: the server picks it at the start (Lobby::host is 0 till then).
// A launcher that doesn't know these lobbies is not shown them (api.rs list, `auto=1`).
// (0.9.8, TODO 254) In place of "map" a lobby may have a NEW map each game, made on every player's PC from its name:
//     "generate": { "version": "1.23.0", "options": ["ayeaf7ymaaaaaqca", ...] }
// The options are the last part of a generated map's name, written by the generator itself (neroxis-generator --parse ...); one
// of the list is drawn for each lobby, with a new random seed (Generate). Who is still making the map, or fetching a map or mod,
// when the time to press Ready begins gets longer (until), and a map that can't be made is replaced (another_map).
// (0.9.9, TODO 307) Its players can vote for another map: more than half of those in starts, and MAP_REST after the last one was drawn.
// A server before 0.9.8 drops its whole list over such an entry: give it a list without one.
use crate::db::User;
use crate::lobby::{Lobbies, Lobby, NewLobby, MODE_LAUNCHER};
use crate::remote::{Choice, Decision, BRIDGE_MS};
use crate::setup::Kind;
use rand::Rng;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

pub const READY_FOR: Duration = Duration::from_secs(60);
pub const COUNTDOWN: Duration = Duration::from_secs(8);
/// One voted out may not come back into the same lobby for this long (Lobbies::kicked keeps it).
pub const VOTED_OUT: &str = "The other players voted you out of this lobby.";
pub const NOT_READY: &str = "You didn't press Ready in time.";
const MOST: usize = 12;
/// (0.9.8) Whose launcher says it is still getting the map or a mod has this long for it, from when it could begin (its joining, a
/// new map); then READY_FOR. A launcher that can't say so of a map it makes (before 0.23.21) has MAKE_UNSAID in all.
pub const GET_MOST: Duration = Duration::from_secs(300);
pub const MAKE_UNSAID: Duration = Duration::from_secs(180);
/// So many maps in a row that nobody in a lobby could make, then no more: the fault is their PCs'
const OTHER_MAPS: u32 = 3;
/// (0.9.9) The players' votes bring another map only so long after the last one: every one of their PCs makes each map
pub const MAP_REST: Duration = Duration::from_secs(20);
/// The one map generator the launchers have (launcher/content/mapgen-1.23.0.json)
const GENERATOR: &str = "1.23.0";
/// Its biomes whose every texture the original game has (mapgen.rs SAFE_BIOMES), by their number in a name: Desert, Frithen, Mars,
/// Moonlight, Stones, Syrtis, Wonder, Crystalline. A name that leaves the biome to chance gets one of the other five in 5 of 13.
const BIOMES: [u8; 8] = [1, 3, 4, 5, 7, 9, 11, 12];

/// (0.9.8) Maps made anew for each lobby
#[derive(Clone, Debug, PartialEq)]
pub struct Generate {
    pub options: Vec<String>,
}

fn b32(bytes: &[u8]) -> String {
    let (mut out, mut bits, mut n) = (String::new(), 0u32, 0);
    let letter = |v: u32| char::from(b"abcdefghijklmnopqrstuvwxyz234567"[(v & 31) as usize]);
    for b in bytes {
        bits = (bits << 8) | u32::from(*b);
        n += 8;
        while n >= 5 {
            n -= 5;
            out.push(letter(bits >> n));
        }
        bits &= (1 << n) - 1;
    }
    if n > 0 {
        out.push(letter(bits << (5 - n)));
    }
    out
}

fn b32_read(s: &str) -> Option<Vec<u8>> {
    let (mut out, mut bits, mut n) = (Vec::new(), 0u32, 0);
    for c in s.bytes() {
        bits = (bits << 5) | u32::from(match c {
            b'a'..=b'z' => c - b'a',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        });
        n += 5;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
            bits &= (1 << n) - 1;
        }
    }
    // (the way the generator writes them, and no other: the name must be the same on every PC)
    (b32(&out) == s).then_some(out)
}

impl Generate {
    /// Err: what is wrong with it. The options are [starts, size / 64, teams, symmetry, biome, terrain, props, resources, reclaim density,
    /// resource density]: starts as many as the lobby's, teams that share them, 5 to 20 km, a biome the game has.
    fn read(v: &Value, spots: u32) -> Result<Generate, String> {
        if v.get("version").and_then(Value::as_str) != Some(GENERATOR) {
            return Err(format!("the launchers have map generator {} only", GENERATOR));
        }
        let options: Vec<String> = match v.get("options") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a.iter().map(|x| x.as_str().unwrap_or("").to_string()).collect(),
            _ => Vec::new(),
        };
        if options.is_empty() || options.len() > 200 {
            return Err("no options for its maps".into());
        }
        for o in &options {
            let b = b32_read(o).filter(|b| b.len() == 10).ok_or(format!("\"{}\" isn't the options of a custom style", o))?;
            if u32::from(b[0]) != spots {
                return Err(format!("\"{}\" makes {} starts, the lobby has {}", o, b[0], spots));
            }
            if b[2] == 1 || (b[2] > 1 && spots % u32::from(b[2]) != 0) || !(4..=16).contains(&b[1]) {
                return Err(format!("\"{}\" has teams or a size no map is made with", o));
            }
            if !BIOMES.contains(&b[4]) {
                return Err(format!("\"{}\" has a biome the original game lacks", o));
            }
        }
        Ok(Generate { options })
    }

    /// A new map's name: 8 random bytes are its seed
    fn name(&self) -> String {
        let mut r = rand::thread_rng();
        format!("neroxis_map_generator_{}_{}_{}", GENERATOR, b32(&r.gen::<[u8; 8]>()), self.options[r.gen_range(0..self.options.len())])
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub key: String,
    pub name: String,
    /// (empty: a new one for each lobby, `generate`)
    pub map: String,
    pub generate: Option<Generate>,
    pub spots: u32,
    pub setup: Value,
}

/// A lobby's own part of this, while it waits
#[derive(Clone, Debug, Default)]
pub struct Auto {
    pub key: String,
    /// Each start's team, as the list has it
    pub teams: Vec<u32>,
    /// Since when it could begin (every start taken, or the vote passed): the time to press Ready runs
    pub since: Option<Instant>,
    /// (0.9.8) ... and when it runs out
    pub until: Option<Instant>,
    /// When it starts: everyone is Ready
    pub go: Option<Instant>,
    /// Who votes to begin with the players there are, and who votes whom out
    pub start: HashSet<i64>,
    /// (0.9.9) Who votes for another generated map
    pub map: HashSet<i64>,
    pub out: HashMap<i64, HashSet<i64>>,
    /// (0.9.8) Its map is made from its name: how the next is drawn, since when this one is the lobby's, how many before it nobody
    /// could make, and whether someone failed with this one (the next players, once the lobby is empty, get another)
    pub generate: Option<Generate>,
    pub map_at: Option<Instant>,
    pub others: u32,
    pub doubted: bool,
}

/// The list's file, checked; and what of it doesn't check out, in words. (0.9.8) A lobby that doesn't is left out alone, and one of its
/// key that runs already (`running`) goes on as it was. Err: it is no list at all.
pub fn plans(text: &str, running: &[Plan]) -> Result<(Vec<Plan>, Vec<String>), String> {
    let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let (mut out, mut wrong): (Vec<Plan>, Vec<String>) = (Vec::new(), Vec::new());
    let list = v.get("lobbies").and_then(Value::as_array).ok_or("no list of lobbies")?;
    if list.len() > MOST {
        wrong.push(format!("only the first {} lobbies are taken", MOST));
    }
    for x in list.iter().take(MOST) {
        let s = |k: &str| x.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let spots = x.get("spots").and_then(Value::as_u64).unwrap_or(0) as u32;
        let mut p = Plan { key: s("key"), name: s("name").chars().take(40).collect(), map: s("map"), generate: None, spots, setup: x.get("setup").cloned().unwrap_or(Value::Null) };
        let made = x.get("generate").map(|g| Generate::read(g, spots));
        let why = if p.key.is_empty() || p.name.is_empty() {
            "it needs a key and a name".to_string()
        } else if out.iter().any(|o| o.key == p.key) {
            wrong.push(format!("the lobby \"{}\" is in it twice: the first is taken", p.key));
            continue;
        } else if !(2..=crate::setup::MAX_SPOTS as u32).contains(&spots) || !p.setup.is_object() {
            "its spots or its setup are wrong".to_string()
        } else if made.is_some() && !p.map.is_empty() {
            "it has a map and \"generate\": one of them".to_string()
        } else if let Some(Err(e)) = &made {
            e.clone()
        } else if made.is_none() && !crate::setup::valid_map(&p.map) {
            "no such map".to_string()
        } else {
            p.generate = made.and_then(Result::ok);
            out.push(p);
            continue;
        };
        let before = running.iter().find(|r| !p.key.is_empty() && r.key == p.key);
        wrong.push(format!("the lobby \"{}\" doesn't check out: {}{}", p.key, why, if before.is_some() { " (it goes on as it was)" } else { "" }));
        out.extend(before.cloned());
    }
    Ok((out, wrong))
}

/// (0.9.8) By when everyone must be Ready, of a lobby that could begin since `since`: later for one who is still getting what the
/// lobby needs. A launcher says when it lacks something ("need") and when it has it; one that can't make the map ("failed") gets no
/// longer. One before 0.23.21 says nothing of a map that is made here, so its player gets a while from joining.
fn ready_by(l: &Lobby, since: Instant) -> Instant {
    let a = l.auto.as_ref();
    let made = a.and_then(|a| a.generate.as_ref().and(a.map_at));
    l.members.iter().filter(|m| !m.ready).fold(since + READY_FOR, |t, m| {
        let from = made.map_or(m.joined, |at| at.max(m.joined));
        let more = match &m.need {
            Some(n) if n.how == "failed" => return t,
            Some(_) => from + GET_MOST,
            None if made.is_some() && !m.says_need => from + MAKE_UNSAID,
            None => m.had_at.map_or(t, |h| h.min(from + GET_MOST) + READY_FOR),
        };
        t.max(more)
    })
}

/// (0.9.8) Another map in place of one that can't be made, or (0.9.9, `voted`) that its players don't want: everyone's launcher makes it
/// as it did the first
fn another_map(l: &mut Lobby, now: Instant, voted: bool) {
    let Some(name) = l.auto.as_ref().and_then(|a| a.generate.as_ref()).map(Generate::name) else { return };
    println!("sc64-server: lobby {}: {}, another one: {}", l.id, if voted { "its players voted for another map" } else { "its map couldn't be made" }, name);
    l.map = name.clone();
    if let Some(s) = &mut l.setup {
        s.map = name;
        s.rev += 1;
    }
    for m in &mut l.members {
        (m.ready, m.need, m.had_at) = (false, None, None);
    }
    let a = l.auto.as_mut().unwrap();
    (a.map_at, a.doubted, a.since, a.until, a.go) = (Some(now), false, None, None, None);
    a.map.clear();
    // ("mapvote": the launchers before 0.23.22 pass over it, where "newmap" would tell them the map couldn't be made)
    l.push_text(if voted { "mapvote" } else { "newmap" }, None, None);
}

fn seated(l: &Lobby) -> Vec<i64> {
    l.seated()
}

/// How many votes begin a game with fewer players: more than half of those in starts, two at least.
fn need_start(l: &Lobby) -> usize {
    (seated(l).len() / 2 + 1).max(2)
}

/// (0.9.9) How many votes bring another map: more than half of those in starts (one alone there decides).
fn need_map(l: &Lobby) -> usize {
    seated(l).len() / 2 + 1
}

/// How many vote one out: more than half of the others, two at least.
fn need_out(l: &Lobby) -> usize {
    (l.members.len().saturating_sub(1) / 2 + 1).max(2)
}

fn full(l: &Lobby) -> bool {
    l.setup.as_ref().map_or(false, |s| s.armies() >= 2 && !s.slots.iter().any(|x| x.kind == Kind::Open))
}

/// What the lobby tells its members and the list of this.
pub fn json(l: &Lobby) -> Value {
    let Some(a) = &l.auto else { return Value::Null };
    let now = Instant::now();
    let left = |t: Option<Instant>, d: Duration| t.map(|t| (t + d).saturating_duration_since(now).as_secs());
    let mut v = json!({
        "key": a.key, "ready_in": if a.go.is_some() { None } else { left(a.until, Duration::ZERO) }, "go_in": a.go.map(|t| t.saturating_duration_since(now).as_secs()),
        "start": a.start, "need_start": need_start(l), "out": a.out.iter().map(|(k, v)| json!({ "user": k, "votes": v })).collect::<Vec<_>>(), "need_out": need_out(l),
    });
    // (0.9.9: only where the map is made from its name)
    if a.generate.is_some() {
        v["map"] = json!(a.map);
        v["need_map"] = json!(need_map(l));
    }
    v
}

/// A member's vote: { "start": true | false }, (0.9.9) { "map": true | false } for another generated map (beat draws it) or { "out": user, "on": true | false }. Ok: who is voted out by it, if anyone.
pub fn vote(l: &mut Lobby, user: i64, op: &Value) -> Result<Option<i64>, String> {
    if l.auto.is_none() {
        return Err("This lobby has a host: they decide.".into());
    }
    let (in_start, who) = (seated(l).contains(&user), l.member(user).map(|m| m.user.clone()));
    let need = need_out(l);
    if let Some(on) = op.get("start").and_then(Value::as_bool) {
        if on && !in_start {
            return Err("Take a start first.".into());
        }
        let a = l.auto.as_mut().unwrap();
        let changed = if on { a.start.insert(user) } else { a.start.remove(&user) };
        if changed {
            l.push_text("vote", who, None);
        }
        return Ok(None);
    }
    if let Some(on) = op.get("map").and_then(Value::as_bool) {
        if l.auto.as_ref().map_or(true, |a| a.generate.is_none()) {
            return Err("This lobby's map stays the same.".into());
        }
        if on && !in_start {
            return Err("Take a start first.".into());
        }
        let a = l.auto.as_mut().unwrap();
        let changed = if on { a.map.insert(user) } else { a.map.remove(&user) };
        if changed {
            l.push_text("vote", who, None);
        }
        return Ok(None);
    }
    let target = op.get("out").and_then(Value::as_i64).ok_or("That isn't a vote the lobby knows.")?;
    if target == user || l.member(target).is_none() {
        return Err("No such player here.".into());
    }
    let on = op.get("on").and_then(Value::as_bool).unwrap_or(true);
    let a = l.auto.as_mut().unwrap();
    let votes = a.out.entry(target).or_default();
    let changed = if on { votes.insert(user) } else { votes.remove(&user) };
    let passed = votes.len() >= need;
    if votes.is_empty() {
        a.out.remove(&target);
    }
    if changed {
        l.push_text("vote", who, None);
    }
    Ok(passed.then_some(target))
}

/// Someone left: their votes, and those on them, go.
pub fn left(l: &mut Lobby, user: i64) {
    if let Some(a) = &mut l.auto {
        a.start.remove(&user);
        a.map.remove(&user);
        a.out.remove(&user);
        a.out.retain(|_, v| {
            v.remove(&user);
            !v.is_empty()
        });
    }
}

/// Every second (lib.rs): the lobbies the list asks for made and kept, each one's clock, and the starts.
pub fn beat(ls: &mut Lobbies, plans: &[Plan], now: Instant) {
    // one waiting lobby of each plan; an empty one no longer asked for goes
    let waiting: HashMap<String, u64> = ls.map.values().filter(|l| !l.closed && !l.in_game).filter_map(|l| l.auto.as_ref().map(|a| (a.key.clone(), l.id))).collect();
    for (key, id) in &waiting {
        if !plans.iter().any(|p| p.key == *key) && ls.map.get(id).map_or(false, |l| l.members.is_empty()) {
            ls.close(*id);
        }
    }
    for p in plans.iter().filter(|p| !waiting.contains_key(&p.key)) {
        let map = p.generate.as_ref().map_or_else(|| p.map.clone(), Generate::name);
        let new = NewLobby { name: p.name.clone(), map, locked: false, max_players: p.spots, version: String::new(), mode: MODE_LAUNCHER, setup: Some(p.setup.clone()), faction: 0, resume: None };
        let id = ls.create_auto(new, &p.key);
        if let Some(a) = ls.map.get_mut(&id).and_then(|l| l.auto.as_mut()) {
            (a.generate, a.map_at) = (p.generate.clone(), Some(now));
        }
    }
    let mut slow: Vec<(u64, i64)> = Vec::new();
    let mut go: Vec<u64> = Vec::new();
    let mut clock: Vec<u64> = Vec::new();
    for l in ls.map.values_mut().filter(|l| l.auto.is_some() && !l.closed && !l.in_game && !l.starting) {
        // (0.9.8) nobody there can make its map, or someone failed with it and all have left: another one
        let failed = |m: &crate::lobby::Member| m.need.as_ref().map_or(false, |n| n.how == "failed");
        if let Some(a) = l.auto.as_mut().filter(|a| a.generate.is_some()) {
            if l.members.is_empty() {
                a.others = 0;
            }
            if if l.members.is_empty() { a.doubted } else { a.others < OTHER_MAPS && l.members.iter().all(failed) } {
                a.others += 1;
                another_map(l, now, false);
            }
        }
        // (0.9.9) its players want another one; not once everyone is Ready and the seconds to the start run
        let (sit, need) = (seated(l), need_map(l));
        if let Some(a) = l.auto.as_mut().filter(|a| a.generate.is_some() && a.go.is_none()) {
            a.map.retain(|u| sit.contains(u));
            if !sit.is_empty() && a.map.len() >= need && a.map_at.map_or(true, |t| now >= t + MAP_REST) {
                another_map(l, now, true);
            }
        }
        let need = need_start(l);
        let armies = l.setup.as_ref().map_or(0, |s| s.armies());
        let sit = seated(l);
        let ready = l.members.iter().all(|m| m.ready);
        let late: Vec<i64> = l.members.iter().filter(|m| !m.ready).map(|m| m.user.id).collect();
        let is_full = full(l);
        let by = l.auto.as_ref().and_then(|a| a.since).map(|s| ready_by(l, s));
        let a = l.auto.as_mut().unwrap();
        // (0.9.8: the clock can get longer at once; shorter, it leaves READY_FOR from now at the most, and no jump to its end)
        if let (Some(by), Some(was)) = (by, a.until) {
            let to = if by > was { by } else { by.max(was.min(now + READY_FOR)) };
            if to != was {
                a.until = Some(to);
                clock.push(l.id);
            }
        }
        a.start.retain(|u| sit.contains(u));
        let can = !sit.is_empty() && (is_full || (armies >= 2 && a.start.len() >= need));
        let mut told: Option<&str> = None;
        if !can {
            if a.since.is_some() {
                told = Some("waits");
            }
            (a.since, a.until, a.go) = (None, None, None);
        } else if a.since.is_some() {
            match (ready, a.go) {
                (true, None) => {
                    a.go = Some(now + COUNTDOWN);
                    told = Some("counts");
                }
                (true, Some(t)) if now >= t => go.push(l.id),
                (false, Some(_)) => {
                    // (someone took their Ready back: they have the whole time again)
                    a.go = None;
                    (a.since, a.until) = (Some(now), Some(now + READY_FOR));
                    told = Some("ready");
                }
                (false, None) if a.until.map_or(false, |t| now >= t) => slow.extend(late.iter().map(|u| (l.id, *u))),
                _ => {}
            }
        } else {
            (a.since, a.until) = (Some(now), Some(now + READY_FOR));
            told = Some("ready");
        }
        if let Some(t) = told {
            l.push_text("auto", None, Some(t.to_string()));
        }
    }
    // (the members' launchers ask again and see the clock: an event of a kind the ones before 0.23.21 pass over)
    for id in clock {
        if let Some(l) = ls.map.get_mut(&id) {
            l.push_text("clock", None, None);
        }
    }
    for (id, user) in slow {
        if let Some(a) = ls.map.get_mut(&id).and_then(|l| l.auto.as_mut()) {
            a.doubted = true;
        }
        ls.send_away(id, user, NOT_READY, now);
    }
    for id in go {
        ls.begin_auto(id);
    }
}

/// A member's trip that nobody knows
const UNKNOWN_MS: u64 = 10_000;

/// Who has the host's part in the game: the player in a start with the shortest way to all the others together, through the
/// relays THIS game takes (`d`); the first of them when that is the same. (0.9.6: before, always the one nearest to the main
/// relay: a player beside it, among others who all play through a relay far away, became the host although theirs was the
/// longest way of all. In the battle every PC sends its orders to every other and none through the host; but at the start the
/// others find each other through the host's game.)
pub fn pick_host(l: &Lobby, d: &Decision) -> Option<i64> {
    // (on the main relay?, the trip to their relay)
    let way = |user: i64| {
        let Some((i, m)) = l.members.iter().enumerate().find(|(_, m)| m.user.id == user) else { return (true, UNKNOWN_MS) };
        let (on_main, relay) = match &d.choice {
            Choice::Main => (true, ""),
            Choice::Remote(r) => (false, r.as_str()),
            Choice::Split { relay, main_side } => (main_side.contains(&i), relay.as_str()),
        };
        let trip = if on_main { m.ping.filter(|_| !m.main_unreachable) } else { m.relay_pings.get(relay).copied() };
        (on_main, trip.map_or(UNKNOWN_MS, u64::from))
    };
    // (the ones who watch count among the others: they too find everybody through the host)
    let all: Vec<(i64, (bool, u64))> = l.members.iter().map(|m| (m.user.id, way(m.user.id))).collect();
    let cost = |user: i64| {
        let (side, trip) = way(user);
        all.iter().filter(|(u, _)| *u != user).map(|(_, (s, t))| trip + t + if *s != side { u64::from(BRIDGE_MS) } else { 0 }).sum::<u64>()
    };
    seated(l).into_iter().min_by_key(|u| cost(*u))
}

/// The host shown of a lobby that has none
pub fn nobody() -> User {
    User { id: 0, name: String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"{ "lobbies": [ { "key": "winter", "name": "Winter Duel 2v2", "map": "SCMP_013", "spots": 4, "setup": { "options": { "Victory": "demoralization" }, "mods": [],
        "slots": [ { "kind": "open", "team": 1 }, { "kind": "open", "team": 1 }, { "kind": "open", "team": 2 }, { "kind": "open", "team": 2 } ] } } ] }"#;

    fn u(id: i64) -> User {
        User { id, name: format!("P{}", id) }
    }
    fn made() -> (Lobbies, Vec<Plan>, u64, Instant) {
        let p = plans(LIST, &[]).unwrap().0;
        let (mut ls, now) = (Lobbies::default(), Instant::now());
        beat(&mut ls, &p, now);
        let id = *ls.map.keys().next().unwrap();
        (ls, p, id, now)
    }
    fn at(now: Instant, s: u64) -> Instant {
        now + Duration::from_secs(s)
    }
    fn ready(ls: &mut Lobbies, id: u64, who: &[i64]) {
        for w in who {
            ls.member_change(id, *w, &json!({ "ready": true })).unwrap();
        }
    }

    #[test]
    fn one_stands_empty_and_stays_when_its_players_leave() {
        let (mut ls, p, id, now) = made();
        assert_eq!(ls.map.len(), 1);
        assert!(ls.map[&id].members.is_empty() && ls.map[&id].host == 0);
        beat(&mut ls, &p, at(now, 1));
        assert_eq!(ls.map.len(), 1, "one of each, not one a second");
        ls.join(id, u(1), MODE_LAUNCHER, "ui-99", 1).unwrap();
        ls.leave(id, 1);
        ls.sweep();
        assert!(!ls.map[&id].closed);
        assert_eq!(ls.map[&id].version, "", "an empty lobby shows no version: nobody is warned of an old one");
        // (an emptied lobby takes the next player's game version)
        ls.join(id, u(2), MODE_LAUNCHER, "ui-100", 1).unwrap();
        assert_eq!(ls.map[&id].version, "ui-100");
        assert!(ls.join(id, u(3), MODE_LAUNCHER, "ui-99", 1).unwrap_err().contains("ui-100"));
        // taken off the list: it goes once it is empty
        beat(&mut ls, &[], at(now, 2));
        assert!(!ls.map[&id].closed);
        ls.leave(id, 2);
        beat(&mut ls, &[], at(now, 3));
        assert!(ls.map[&id].closed);
    }

    #[test]
    fn players_are_spread_over_the_teams() {
        let (mut ls, _, id, _) = made();
        for i in 1..=4 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
        }
        let s = ls.map[&id].setup.as_ref().unwrap();
        let team = |i: i64| s.slots[s.slot_of(i).unwrap()].team;
        assert_ne!(team(1), team(2));
        assert_ne!(team(3), team(4));
        // and keep the team of the start they sit in
        assert!(ls.member_change(id, 1, &json!({ "team": 3 })).is_err());
        assert!(ls.member_change(id, 1, &json!({ "faction": 2 })).is_ok());
    }

    #[test]
    fn full_and_ready_it_counts_down_and_starts_and_another_takes_its_place() {
        let (mut ls, p, id, now) = made();
        for i in 1..=4 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
        }
        ls.map.get_mut(&id).unwrap().members[2].ping = Some(20);
        beat(&mut ls, &p, at(now, 1));
        assert!(ls.map[&id].auto.as_ref().unwrap().since.is_some());
        ready(&mut ls, id, &[1, 2, 3, 4]);
        beat(&mut ls, &p, at(now, 2));
        assert!(!ls.map[&id].starting);
        beat(&mut ls, &p, at(now, 9));
        assert!(!ls.map[&id].starting);
        beat(&mut ls, &p, at(now, 10));
        let l = &ls.map[&id];
        assert!(l.starting);
        assert_eq!(l.host, 3, "the quickest way to the relay");
        assert_eq!(l.events.last().unwrap().kind, "launch");
        assert_eq!(l.launch_members.len(), 4);
        // while it starts there is no second one; once it is under way there is
        beat(&mut ls, &p, at(now, 11));
        assert_eq!(ls.map.len(), 1);
        ls.launched(id);
        beat(&mut ls, &p, at(now, 12));
        assert_eq!(ls.map.values().filter(|l| !l.in_game).count(), 1);
    }

    // One player beside the main relay and three beside Moscow: the game goes through Moscow, and its host is the one nearest to
    // Moscow, not the one nearest to a relay the game does not use. With Moscow down it is the one nearest to the main relay.
    #[test]
    fn the_host_is_the_nearest_to_the_relay_the_game_takes() {
        use crate::remote::{PolicyRelay, RelayPolicy};
        let start = |up: bool, pings: [(i64, Value, Value); 4]| {
            let (mut ls, p, id, now) = made();
            ls.policy = RelayPolicy { enabled: true, margin_ms: 30, force: false, relays: vec![PolicyRelay { id: "moscow".into(), addr: "203.0.113.5:16503".into(), healthy: up, until: None }] };
            for (i, main, moscow) in pings {
                ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
                ls.member_change(id, i, &json!({ "stats": { "ping": main, "relay_proto": 1, "relay_pings": { "moscow": moscow } } })).unwrap();
            }
            beat(&mut ls, &p, at(now, 1));
            ready(&mut ls, id, &[1, 2, 3, 4]);
            beat(&mut ls, &p, at(now, 2));
            beat(&mut ls, &p, at(now, 10));
            let l = &ls.map[&id];
            assert!(l.starting);
            let g = l.game_relay.as_ref().unwrap();
            (l.host, g.remote.clone(), g.split.is_some())
        };
        let n = Value::Null;
        let one = || [(1, json!(20), json!(130)), (2, json!(150), json!(25)), (3, json!(145), json!(12)), (4, json!(160), json!(30))];
        assert_eq!(start(true, one()), (3, Some("moscow".to_string()), false));
        assert_eq!(start(false, one()), (1, None, false));
        // split: one who reaches only the main relay, three who play through Moscow: the host is one of the three, their nearest
        assert_eq!(start(true, [(1, json!(5), n.clone()), (2, json!(150), json!(25)), (3, json!(145), json!(12)), (4, json!(160), json!(30))]), (3, Some("moscow".to_string()), true));
        // and the other way round
        assert_eq!(start(true, [(1, json!(20), n.clone()), (2, json!(30), n.clone()), (3, json!(25), n), (4, json!(160), json!(5))]), (1, Some("moscow".to_string()), true));
    }

    #[test]
    fn a_start_that_fails_leaves_the_lobby_without_a_host_again() {
        let (mut ls, p, id, now) = made();
        for i in 1..=4 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
        }
        beat(&mut ls, &p, at(now, 1));
        ready(&mut ls, id, &[1, 2, 3, 4]);
        beat(&mut ls, &p, at(now, 2));
        beat(&mut ls, &p, at(now, 10));
        ls.cancel(id, 2, "The map is missing.", None).unwrap();
        let l = &ls.map[&id];
        assert!(!l.starting && l.host == 0 && l.members.iter().all(|m| !m.ready));
        // and the one whose PC had the host's part may leave during a start without closing it for the others
        beat(&mut ls, &p, at(now, 11));
        ready(&mut ls, id, &[1, 2, 3, 4]);
        beat(&mut ls, &p, at(now, 12));
        beat(&mut ls, &p, at(now, 21));
        let host = ls.map[&id].host;
        assert!(ls.map[&id].starting && host != 0);
        ls.leave(id, host);
        let l = &ls.map[&id];
        assert!(!l.closed && !l.starting && l.host == 0 && l.members.len() == 3);
    }

    #[test]
    fn who_is_not_ready_in_time_is_moved_out_and_told_why() {
        let (mut ls, p, id, now) = made();
        for i in 1..=4 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
        }
        beat(&mut ls, &p, at(now, 1));
        ready(&mut ls, id, &[1, 2, 3]);
        beat(&mut ls, &p, at(now, 60));
        assert_eq!(ls.map[&id].members.len(), 4);
        beat(&mut ls, &p, at(now, 61));
        assert_eq!(ls.map[&id].members.len(), 3);
        assert_eq!(ls.kicked_from(id, 4).as_deref(), Some(NOT_READY));
        // the others stay Ready and wait for a fourth; the one moved out may come back
        beat(&mut ls, &p, at(now, 62));
        assert!(ls.map[&id].auto.as_ref().unwrap().since.is_none());
        assert!(ls.map[&id].members.iter().all(|m| m.ready));
        ls.join(id, u(4), MODE_LAUNCHER, "ui-99", 1).unwrap();
    }

    #[test]
    fn a_ready_taken_back_stops_the_countdown() {
        let (mut ls, p, id, now) = made();
        for i in 1..=4 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
        }
        beat(&mut ls, &p, at(now, 1));
        ready(&mut ls, id, &[1, 2, 3, 4]);
        beat(&mut ls, &p, at(now, 50));
        ls.member_change(id, 2, &json!({ "ready": false })).unwrap();
        beat(&mut ls, &p, at(now, 59));
        assert!(!ls.map[&id].starting);
        beat(&mut ls, &p, at(now, 70));
        assert_eq!(ls.map[&id].members.len(), 4, "the whole time again");
    }

    #[test]
    fn a_vote_begins_with_fewer() {
        let (mut ls, p, id, now) = made();
        for i in 1..=3 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
        }
        ready(&mut ls, id, &[1, 2, 3]);
        beat(&mut ls, &p, at(now, 1));
        assert!(ls.map[&id].auto.as_ref().unwrap().since.is_none());
        ls.vote(id, 1, &json!({ "start": true })).unwrap();
        beat(&mut ls, &p, at(now, 2));
        assert!(ls.map[&id].auto.as_ref().unwrap().since.is_none(), "one of three is not enough");
        ls.vote(id, 2, &json!({ "start": true })).unwrap();
        beat(&mut ls, &p, at(now, 3));
        beat(&mut ls, &p, at(now, 4));
        beat(&mut ls, &p, at(now, 12));
        assert!(ls.map[&id].starting);
    }

    #[test]
    fn a_vote_moves_one_out_and_keeps_them_out() {
        let (mut ls, _, id, _) = made();
        for i in 1..=4 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
        }
        assert!(ls.vote(id, 1, &json!({ "out": 1 })).is_err());
        ls.vote(id, 1, &json!({ "out": 4 })).unwrap();
        ls.vote(id, 1, &json!({ "out": 4 })).unwrap();
        assert_eq!(ls.map[&id].members.len(), 4, "one player votes once");
        ls.vote(id, 2, &json!({ "out": 4 })).unwrap();
        assert_eq!(ls.map[&id].members.len(), 3);
        assert_eq!(ls.kicked_from(id, 4).as_deref(), Some(VOTED_OUT));
        assert!(ls.join(id, u(4), MODE_LAUNCHER, "ui-99", 1).is_err());
        // votes go with who gave them
        ls.vote(id, 1, &json!({ "out": 3 })).unwrap();
        ls.leave(id, 1);
        assert!(ls.map[&id].auto.as_ref().unwrap().out.is_empty());
    }

    #[test]
    fn nobody_has_a_hosts_rights_there_and_a_hosted_lobby_has_no_votes() {
        let (mut ls, _, id, _) = made();
        ls.join(id, u(1), MODE_LAUNCHER, "ui-99", 1).unwrap();
        ls.join(id, u(2), MODE_LAUNCHER, "ui-99", 1).unwrap();
        assert!(ls.host_change(id, 1, &json!({ "map": "SCMP_009" })).is_err());
        assert!(ls.launch(id, 1, ls.map[&id].setup.as_ref().unwrap().rev).is_err());
        assert!(ls.kick(id, 1, 2, "").is_err());
        let new = NewLobby { name: "t".into(), map: "SCMP_009".into(), locked: false, max_players: 2, version: "ui-99".into(), mode: MODE_LAUNCHER, setup: None, faction: 1, resume: None };
        let (h, _) = ls.create(u(5), new);
        ls.join(h, u(6), MODE_LAUNCHER, "ui-99", 1).unwrap();
        assert!(ls.vote(h, 6, &json!({ "out": 5 })).is_err());
    }

    #[test]
    fn a_list_that_does_not_check_out_is_refused() {
        assert!(plans("{}", &[]).is_err());
        assert!(plans("{ \"lobbies\": [", &[]).is_err());
        assert_eq!(plans(r#"{ "lobbies": [] }"#, &[]).unwrap(), (vec![], vec![]));
    }

    // (0.9.8, TODO 254)
    const MADE: &str = r#"{ "key": "new", "name": "3 vs 3: a new generated map", "spots": 6, "generate": { "version": "1.23.0", "options": ["ayeaf7ymaaaaaqca", "ayeaf7ylbmaaaqca"] }, "setup": { "options": {},
        "slots": [ { "team": 1 }, { "team": 2 }, { "team": 1 }, { "team": 2 }, { "team": 1 }, { "team": 2 } ] } }"#;
    fn list(l: &[&str]) -> String {
        format!("{{ \"lobbies\": [ {} ] }}", l.join(", "))
    }
    fn made_map() -> (Lobbies, Vec<Plan>, u64, Instant) {
        let p = plans(&list(&[MADE]), &[]).unwrap().0;
        let (mut ls, now) = (Lobbies::default(), Instant::now());
        beat(&mut ls, &p, now);
        let id = *ls.map.keys().next().unwrap();
        (ls, p, id, now)
    }
    fn need(ls: &mut Lobbies, id: u64, u: i64, how: &str) {
        ls.member_change(id, u, &json!({ "need": { "map": how != "", "how": how } })).unwrap();
    }
    fn map(ls: &Lobbies, id: u64) -> String {
        ls.map[&id].setup.as_ref().unwrap().map.clone()
    }
    fn ready_in(l: &Lobby, now: Instant) -> u64 {
        l.auto.as_ref().unwrap().until.unwrap().duration_since(now).as_secs()
    }

    #[test]
    fn one_bad_lobby_is_left_out_alone_and_one_that_runs_goes_on() {
        let good = r#"{ "key": "a", "name": "A", "map": "SCMP_009", "spots": 4, "setup": {} }"#;
        let bad = |x: &str| {
            let (p, wrong) = plans(&list(&[x, good]), &[]).unwrap();
            assert_eq!((p.len(), p[0].key.as_str(), wrong.len()), (1, "a", 1), "{}", x);
            wrong[0].clone()
        };
        bad(r#"{ "key": "b", "name": "B", "map": "../x", "spots": 4, "setup": {} }"#);
        bad(r#"{ "key": "b", "name": "B", "spots": 4, "setup": {} }"#);
        bad(r#"{ "key": "b", "name": "B", "map": "SCMP_009", "spots": 40, "setup": {} }"#);
        for (what, to, said) in [("1.23.0", "1.24.0", "1.23.0 only"), ("ayeaf7ymaaaaaqca", "ayeae", "options"), ("ayeaf7ymaaaaaqca", "AYEAF7YMAAAAAQCA", "options"), ("ayeaf7ymaaaaaqca", "../../x", "options"),
                                 ("ayeaf7ymaaaaaqca", "ayeaf7yaaaaaaqca", "biome"), ("\"spots\": 6", "\"spots\": 8", "6 starts"), ("\"spots\"", "\"map\": \"SCMP_009\", \"spots\"", "one of them")] {
            assert!(MADE.contains(what));
            let why = bad(&MADE.replace(what, to));
            assert!(why.contains(said), "{}: {}", to, why);
        }
        assert!(plans(&list(&[good, good]), &[]).unwrap().1[0].contains("twice"));
        // the one of that key that runs is kept, as it was
        let running = plans(&list(&[MADE]), &[]).unwrap().0;
        let (p, wrong) = plans(&list(&[&MADE.replace("ayeaf7ymaaaaaqca", "x"), good]), &running).unwrap();
        assert_eq!((p.len(), &p[0], wrong.len()), (2, &running[0], 1));
        // one string in place of a list
        assert_eq!(plans(&list(&[&MADE.replace(r#"["ayeaf7ymaaaaaqca", "ayeaf7ylbmaaaqca"]"#, r#""ayeaf7ymaaaaaqca""#)]), &[]).unwrap().0[0].generate.as_ref().unwrap().options.len(), 1);
    }

    // (what the generator itself wrote for these seeds and choices: neroxis-generator 1.23.0 --parse, 2026-12-30)
    #[test]
    fn names_are_written_as_the_generator_writes_them() {
        assert_eq!(b32(&12345u64.to_be_bytes()), "aaaaaaaaaayds");
        assert_eq!(b32(&[6, 8, 2, 255, 4, 0, 0, 0, 64, 64]), OPT_MARS);
        assert_eq!(b32_read(OPT_MARS).unwrap(), [6, 8, 2, 255, 4, 0, 0, 0, 64, 64]);
        assert!(b32_read("ayeaf7ymaaaaaqcb").is_some() && b32_read("aicaf").is_none(), "a last letter with bits that belong to nothing");
        for _ in 0..200 {
            let n = Generate { options: vec![OPT_MARS.into()] }.name();
            let p: Vec<&str> = n.split('_').collect();
            assert_eq!((p.len(), p[3], p[4].len(), p[5]), (6, "1.23.0", 13, OPT_MARS));
            assert!(crate::setup::valid_map(&n) && b32_read(p[4]).unwrap().len() == 8);
        }
    }
    const OPT_MARS: &str = "ayeaf7yeaaaaaqca";

    #[test]
    fn a_new_map_each_game_and_the_same_while_it_waits() {
        let (mut ls, p, id, now) = made_map();
        let first = map(&ls, id);
        assert!(first.starts_with("neroxis_map_generator_1.23.0_") && (first.ends_with("_ayeaf7ymaaaaaqca") || first.ends_with("_ayeaf7ylbmaaaqca")));
        assert_eq!(ls.map[&id].summary()["map"], first.as_str());
        for i in 1..=6 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-109", 1).unwrap();
        }
        ls.leave(id, 6);
        beat(&mut ls, &p, at(now, 1));
        ls.join(id, u(6), MODE_LAUNCHER, "ui-109", 1).unwrap();
        ready(&mut ls, id, &[1, 2, 3, 4, 5, 6]);
        beat(&mut ls, &p, at(now, 2));
        beat(&mut ls, &p, at(now, 3));
        assert_eq!(map(&ls, id), first);
        beat(&mut ls, &p, at(now, 12));
        assert!(ls.map[&id].starting);
        // a start called off: the same map for the same players
        ls.cancel(id, 2, "The game was closed.", None).unwrap();
        beat(&mut ls, &p, at(now, 13));
        assert_eq!(map(&ls, id), first);
        ready(&mut ls, id, &[1, 2, 3, 4, 5, 6]);
        beat(&mut ls, &p, at(now, 14));
        beat(&mut ls, &p, at(now, 15));
        beat(&mut ls, &p, at(now, 24));
        ls.launched(id);
        beat(&mut ls, &p, at(now, 25));
        let next = ls.map.values().find(|l| !l.in_game).unwrap();
        assert_ne!(next.setup.as_ref().unwrap().map, first);
        assert_eq!(next.setup.as_ref().unwrap().slots.iter().map(|s| s.team).collect::<Vec<_>>(), [1, 2, 1, 2, 1, 2]);
    }

    #[test]
    fn who_is_still_making_the_map_has_longer_and_is_not_sent_away() {
        let (mut ls, p, id, _) = made_map();
        for i in 1..=6 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-109", 1).unwrap();
            need(&mut ls, id, i, "make");
        }
        for i in 1..=5 {
            need(&mut ls, id, i, "");
        }
        ready(&mut ls, id, &[1, 2, 3, 4, 5]);
        let now = Instant::now();
        beat(&mut ls, &p, now);
        beat(&mut ls, &p, at(now, 1));
        assert!((298..=300).contains(&ready_in(&ls.map[&id], now)), "{}", ready_in(&ls.map[&id], now));
        assert_eq!(ls.map[&id].events.last().unwrap().kind, "clock");
        beat(&mut ls, &p, at(now, 200));
        assert_eq!(ls.map[&id].members.len(), 6);
        // the map is there: a minute from then (`had_at` is the real clock: 0 here), and the clock never jumps to its end
        need(&mut ls, id, 6, "");
        beat(&mut ls, &p, at(now, 201));
        assert_eq!(ready_in(&ls.map[&id], now), 261);
        beat(&mut ls, &p, at(now, 260));
        assert_eq!(ls.map[&id].members.len(), 6);
        beat(&mut ls, &p, at(now, 261));
        assert_eq!(ls.map[&id].members.len(), 5);
        // one who makes it for ever: five minutes and not more
        ls.join(id, u(6), MODE_LAUNCHER, "ui-109", 1).unwrap();
        need(&mut ls, id, 6, "make");
        beat(&mut ls, &p, at(now, 262));
        beat(&mut ls, &p, at(now, 263));
        beat(&mut ls, &p, at(now, 299));
        assert_eq!(ls.map[&id].members.len(), 6);
        beat(&mut ls, &p, at(now, 323));
        assert_eq!(ls.map[&id].members.len(), 5);
    }

    #[test]
    fn a_launcher_that_says_nothing_of_the_map_it_makes_gets_a_while() {
        let (mut ls, p, id, _) = made_map();
        for i in 1..=6 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-109", 1).unwrap();
        }
        need(&mut ls, id, 1, "");
        ready(&mut ls, id, &[1, 2, 3, 4, 5]);
        let now = Instant::now();
        beat(&mut ls, &p, now);
        beat(&mut ls, &p, at(now, 1));
        assert!((178..=180).contains(&ready_in(&ls.map[&id], now)));
        beat(&mut ls, &p, at(now, 170));
        assert_eq!(ls.map[&id].members.len(), 6);
        beat(&mut ls, &p, at(now, 181));
        assert_eq!(ls.map[&id].members.len(), 5);
        assert_eq!(ls.kicked_from(id, 6).as_deref(), Some(NOT_READY));
        // a map of the game's own: a minute, as ever, and longer for one who fetches it from the vault
        let (mut ls, p, id, _) = made();
        for i in 1..=4 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-108", 1).unwrap();
        }
        let now = Instant::now();
        beat(&mut ls, &p, now);
        beat(&mut ls, &p, at(now, 1));
        assert_eq!(ready_in(&ls.map[&id], now), 60);
        need(&mut ls, id, 3, "vault");
        beat(&mut ls, &p, at(now, 2));
        assert!(ready_in(&ls.map[&id], now) >= 298);
    }

    #[test]
    fn a_map_nobody_can_make_is_replaced() {
        let (mut ls, p, id, now) = made_map();
        let mut maps = vec![map(&ls, id)];
        ls.join(id, u(1), MODE_LAUNCHER, "ui-109", 1).unwrap();
        ls.join(id, u(2), MODE_LAUNCHER, "ui-109", 1).unwrap();
        for round in 0..6 {
            need(&mut ls, id, 1, "make");
            need(&mut ls, id, 2, "failed");
            beat(&mut ls, &p, at(now, round));
            assert_eq!(&map(&ls, id), maps.last().unwrap(), "one of two failed");
            need(&mut ls, id, 1, "failed");
            beat(&mut ls, &p, at(now, round));
            if &map(&ls, id) != maps.last().unwrap() {
                maps.push(map(&ls, id));
                assert_eq!(ls.map[&id].events.last().unwrap().kind, "newmap");
            }
        }
        assert_eq!(maps.len(), 4, "three others, then no more");
        // the next players find another one
        ls.leave(id, 1);
        ls.leave(id, 2);
        beat(&mut ls, &p, at(now, 9));
        assert!(!maps.contains(&map(&ls, id)));
        let same = map(&ls, id);
        beat(&mut ls, &p, at(now, 10));
        ls.join(id, u(3), MODE_LAUNCHER, "ui-109", 1).unwrap();
        ls.leave(id, 3);
        beat(&mut ls, &p, at(now, 11));
        assert_eq!(map(&ls, id), same, "nothing was wrong with this one");
    }

    #[test]
    fn a_vote_brings_another_map() {
        let (mut ls, p, id, now) = made_map();
        let vote = |ls: &mut Lobbies, u: i64, on: bool| ls.vote(id, u, &json!({ "map": on }));
        let first = map(&ls, id);
        for i in 1..=5 {
            ls.join(id, u(i), MODE_LAUNCHER, "ui-110", 1).unwrap();
        }
        ready(&mut ls, id, &[1, 2, 3]);
        // more than half of five: three
        vote(&mut ls, 1, true).unwrap();
        vote(&mut ls, 2, true).unwrap();
        vote(&mut ls, 2, true).unwrap();
        let j = json(&ls.map[&id]);
        assert_eq!((j["map"].as_array().unwrap().len(), j["need_map"].as_u64()), (2, Some(3)));
        beat(&mut ls, &p, at(now, 30));
        assert_eq!(map(&ls, id), first, "two of five");
        vote(&mut ls, 3, true).unwrap();
        vote(&mut ls, 1, false).unwrap();
        beat(&mut ls, &p, at(now, 31));
        assert_eq!(map(&ls, id), first, "one took it back");
        vote(&mut ls, 1, true).unwrap();
        beat(&mut ls, &p, at(now, 32));
        let second = map(&ls, id);
        assert_ne!(second, first);
        let l = &ls.map[&id];
        assert_eq!(l.events.last().unwrap().kind, "mapvote");
        assert!(l.members.iter().all(|m| !m.ready) && l.auto.as_ref().unwrap().map.is_empty(), "nobody is Ready for a map they haven't seen, and the votes are used up");
        // not one after the other: the next only after a rest, by itself
        for i in 1..=3 {
            vote(&mut ls, i, true).unwrap();
        }
        beat(&mut ls, &p, at(now, 40));
        assert_eq!(map(&ls, id), second);
        beat(&mut ls, &p, at(now, 53));
        let third = map(&ls, id);
        assert_ne!(third, second);
        // one who leaves takes the vote along, and the others may then be enough or not
        vote(&mut ls, 1, true).unwrap();
        vote(&mut ls, 2, true).unwrap();
        ls.leave(id, 1);
        beat(&mut ls, &p, at(now, 90));
        assert_eq!(map(&ls, id), third, "one of four");
        // everyone Ready: the start's seconds run, and no vote takes the map away under them
        ls.join(id, u(1), MODE_LAUNCHER, "ui-110", 1).unwrap();
        ls.join(id, u(6), MODE_LAUNCHER, "ui-110", 1).unwrap();
        ready(&mut ls, id, &[1, 2, 3, 4, 5, 6]);
        beat(&mut ls, &p, at(now, 91));
        beat(&mut ls, &p, at(now, 92));
        for i in 3..=6 {
            vote(&mut ls, i, true).unwrap();
        }
        beat(&mut ls, &p, at(now, 93));
        assert_eq!(map(&ls, id), third);
        beat(&mut ls, &p, at(now, 101));
        assert!(ls.map[&id].starting);
        // a map of the game's own: no such vote, and the lobby says nothing of one
        let (mut ls, _, id, _) = made();
        ls.join(id, u(1), MODE_LAUNCHER, "ui-110", 1).unwrap();
        assert!(ls.vote(id, 1, &json!({ "map": true })).is_err());
        assert!(json(&ls.map[&id])["map"].is_null());
    }

    // The lists to be used, as files: SC64_AUTO_LIST=<file>;<file> cargo test --release the_lists -- --ignored --nocapture
    #[test]
    #[ignore]
    fn the_lists_check_out() {
        for f in std::env::var("SC64_AUTO_LIST").unwrap().split(';') {
            let (p, wrong) = plans(&std::fs::read_to_string(f).unwrap(), &[]).unwrap();
            assert!(wrong.is_empty(), "{:?}", wrong);
            let mut ls = Lobbies::default();
            beat(&mut ls, &p, Instant::now());
            assert_eq!(ls.map.len(), p.len());
            for l in ls.map.values() {
                let s = l.setup.as_ref().unwrap();
                println!("LIST {} | {} | {} | {} | teams {:?} | {}", f, l.auto.as_ref().unwrap().key, l.name, s.map, s.slots.iter().map(|x| x.team).collect::<Vec<_>>(), json!(s.options));
            }
        }
    }
}
