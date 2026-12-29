// (server 0.9.3, 2026-12-27) Lobbies that start by themselves. The server keeps some standing in the lobby list, one of each
// listed in auto-lobbies.json (beside the data; read again when it changes; no file: none), and nobody is their host: the
// map, options and starts are the list's. When every start is taken, or the players voted to begin with fewer, everyone has
// READY_FOR to press Ready; who doesn't is moved out, and the lobby waits for others. With everyone Ready the game starts
// after COUNTDOWN. A game under way leaves the list and a new lobby takes its place. Players can vote one of them out.
//   { "lobbies": [ { "key": "setons", "name": "Seton's Clutch 4v4", "map": "SCMP_009", "spots": 8,
//                    "setup": { "options": {...}, "mods": [], "slots": [ { "kind": "open", "team": 1 }, ... ] } } ] }
// In the game one of the players' PCs has the host's part, as always: the server picks it at the start (Lobby::host is 0 till then).
// A launcher that doesn't know these lobbies is not shown them (api.rs list, `auto=1`).
use crate::db::User;
use crate::lobby::{Lobbies, Lobby, NewLobby, MODE_LAUNCHER};
use crate::remote::{Choice, Decision, BRIDGE_MS};
use crate::setup::Kind;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

pub const READY_FOR: Duration = Duration::from_secs(60);
pub const COUNTDOWN: Duration = Duration::from_secs(8);
/// One voted out may not come back into the same lobby for this long (Lobbies::kicked keeps it).
pub const VOTED_OUT: &str = "The other players voted you out of this lobby.";
pub const NOT_READY: &str = "You didn't press Ready in time.";
const MOST: usize = 12;

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub key: String,
    pub name: String,
    pub map: String,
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
    /// When it starts: everyone is Ready
    pub go: Option<Instant>,
    /// Who votes to begin with the players there are, and who votes whom out
    pub start: HashSet<i64>,
    pub out: HashMap<i64, HashSet<i64>>,
}

/// The list's file, checked: what doesn't check out is left out and told.
pub fn plans(text: &str) -> Result<Vec<Plan>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let mut out: Vec<Plan> = Vec::new();
    for x in v.get("lobbies").and_then(Value::as_array).ok_or("no list of lobbies")?.iter().take(MOST) {
        let s = |k: &str| x.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let spots = x.get("spots").and_then(Value::as_u64).unwrap_or(0) as u32;
        let p = Plan { key: s("key"), name: s("name").chars().take(40).collect(), map: s("map"), spots, setup: x.get("setup").cloned().unwrap_or(Value::Null) };
        if p.key.is_empty() || p.name.is_empty() || !crate::setup::valid_map(&p.map) || !(2..=crate::setup::MAX_SPOTS as u32).contains(&spots) || !p.setup.is_object() || out.iter().any(|o| o.key == p.key) {
            return Err(format!("the lobby \"{}\" doesn't check out", p.key));
        }
        out.push(p);
    }
    Ok(out)
}

fn seated(l: &Lobby) -> Vec<i64> {
    l.seated()
}

/// How many votes begin a game with fewer players: more than half of those in starts, two at least.
fn need_start(l: &Lobby) -> usize {
    (seated(l).len() / 2 + 1).max(2)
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
    json!({
        "key": a.key, "ready_in": if a.go.is_some() { None } else { left(a.since, READY_FOR) }, "go_in": a.go.map(|t| t.saturating_duration_since(now).as_secs()),
        "start": a.start, "need_start": need_start(l), "out": a.out.iter().map(|(k, v)| json!({ "user": k, "votes": v })).collect::<Vec<_>>(), "need_out": need_out(l),
    })
}

/// A member's vote: { "start": true | false } or { "out": user, "on": true | false }. Ok: who is voted out by it, if anyone.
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
        let new = NewLobby { name: p.name.clone(), map: p.map.clone(), locked: false, max_players: p.spots, version: String::new(), mode: MODE_LAUNCHER, setup: Some(p.setup.clone()), faction: 0, resume: None };
        ls.create_auto(new, &p.key);
    }
    let mut slow: Vec<(u64, i64)> = Vec::new();
    let mut go: Vec<u64> = Vec::new();
    for l in ls.map.values_mut().filter(|l| l.auto.is_some() && !l.closed && !l.in_game && !l.starting) {
        let need = need_start(l);
        let armies = l.setup.as_ref().map_or(0, |s| s.armies());
        let sit = seated(l);
        let ready = l.members.iter().all(|m| m.ready);
        let late: Vec<i64> = l.members.iter().filter(|m| !m.ready).map(|m| m.user.id).collect();
        let is_full = full(l);
        let a = l.auto.as_mut().unwrap();
        a.start.retain(|u| sit.contains(u));
        let can = !sit.is_empty() && (is_full || (armies >= 2 && a.start.len() >= need));
        let mut told: Option<&str> = None;
        if !can {
            if a.since.is_some() {
                told = Some("waits");
            }
            a.since = None;
            a.go = None;
        } else if let Some(since) = a.since {
            match (ready, a.go) {
                (true, None) => {
                    a.go = Some(now + COUNTDOWN);
                    told = Some("counts");
                }
                (true, Some(t)) if now >= t => go.push(l.id),
                (false, Some(_)) => {
                    // (someone took their Ready back: they have the whole time again)
                    a.go = None;
                    a.since = Some(now);
                    told = Some("ready");
                }
                (false, None) if now.saturating_duration_since(since) >= READY_FOR => slow.extend(late.iter().map(|u| (l.id, *u))),
                _ => {}
            }
        } else {
            a.since = Some(now);
            told = Some("ready");
        }
        if let Some(t) = told {
            l.push_text("auto", None, Some(t.to_string()));
        }
    }
    for (id, user) in slow {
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
        let p = plans(LIST).unwrap();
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
        assert!(plans("{}").is_err());
        assert!(plans(r#"{ "lobbies": [ { "key": "a", "name": "A", "map": "../x", "spots": 4, "setup": {} } ] }"#).is_err());
        assert_eq!(plans(r#"{ "lobbies": [] }"#).unwrap().len(), 0);
    }
}
