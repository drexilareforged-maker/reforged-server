// Review of choose_split / pick_host (2026-12-28): what changes against `choose`, and by how much
use sc64_server::auto;
use sc64_server::bridge::MAX_LEGS;
use sc64_server::db::User;
use sc64_server::lobby::{Lobbies, MODE_LAUNCHER};
use sc64_server::remote::*;
use serde_json::json;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const BRIDGE: u32 = 120;

fn pol() -> RelayPolicy {
    RelayPolicy { enabled: true, margin_ms: 30, force: false, relays: vec![PolicyRelay { id: "moscow".into(), addr: "203.0.113.5:16503".into(), healthy: true, until: None }] }
}
fn m(main: Option<u32>, moscow: Option<u32>) -> PingInfo {
    PingInfo { capable: true, main, relays: moscow.map(|x| ("moscow".to_string(), x)).into_iter().collect::<HashMap<_, _>>(), main_unreachable: false }
}
/// each member's (side, trip) under a choice; None: unknown
fn ways(c: &Choice, g: &[PingInfo]) -> Option<Vec<(bool, u32)>> {
    g.iter().enumerate().map(|(i, m)| {
        let on_main = match c { Choice::Main => true, Choice::Remote(_) => false, Choice::Split { main_side, .. } => main_side.contains(&i) };
        Some((on_main, if on_main { m.main? } else { *m.relays.get("moscow")? }))
    }).collect()
}
fn worst(c: &Choice, g: &[PingInfo]) -> Option<u32> {
    let w = ways(c, g)?;
    let mut out = 0;
    for i in 0..w.len() { for j in 0..i { out = out.max(w[i].1 + w[j].1 + if w[i].0 != w[j].0 { BRIDGE } else { 0 }); } }
    Some(out)
}

#[test]
fn one_member_35_ms_nearer_to_moscow_does_not_double_everybodys_ping() {
    // five Americans and one German, all of whom reach both
    let mut g = vec![m(Some(20), Some(130)); 5];
    g.push(m(Some(110), Some(75)));
    let now = Instant::now();
    let (old, new) = (choose(&pol(), &g, now).choice, choose_split(&pol(), &g, now, MAX_LEGS).choice);
    let (a, b) = (worst(&old, &g).unwrap(), worst(&new, &g).unwrap());
    assert!(b <= a + 30, "{:?} worst pair {} ms -> {:?} {} ms", old, a, new, b);
}

#[test]
fn a_split_is_not_longer_than_what_it_replaces() {
    // Australia, Germany, USA: Moscow's worst pair 460, so a split
    let g = [m(Some(290), Some(330)), m(Some(100), Some(60)), m(Some(20), Some(130))];
    let now = Instant::now();
    let (old, new) = (choose(&pol(), &g, now).choice, choose_split(&pol(), &g, now, MAX_LEGS).choice);
    let (a, b) = (worst(&old, &g).unwrap(), worst(&new, &g).unwrap());
    assert!(b <= a + 30, "{:?} worst pair {} ms -> {:?} {} ms", old, a, new, b);
}

struct R(u64);
impl R { fn n(&mut self, k: u64) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 % k } }

// Not a pass/fail of the rule: the invariants, and how often and how far the game gets longer
#[test]
fn random_games_hold_the_invariants() {
    let now = Instant::now();
    let mut r = R(0x9e3779b97f4a7c15);
    let (mut changed, mut longer, mut max_longer, mut over470) = (0, 0, (0, vec![]), 0);
    for _ in 0..300_000 {
        let n = r.n(11) as usize;
        let g: Vec<PingInfo> = (0..n).map(|_| {
            let mut x = m((r.n(12) != 0).then(|| r.n(300) as u32), (r.n(8) != 0).then(|| r.n(300) as u32));
            if r.n(12) == 0 { x.main_unreachable = true; if r.n(2) == 0 { x.main = None; } }
            if r.n(60) == 0 { x.capable = false; }
            x
        }).collect();
        let mut p = pol();
        p.force = r.n(10) == 0;
        p.enabled = r.n(20) != 0;
        p.relays[0].healthy = r.n(10) != 0;
        let room = r.n(14) as usize;
        let (a, b) = (choose(&p, &g, now), choose_split(&p, &g, now, room));
        assert_eq!(b, choose_split(&p, &g, now, room));
        if a.choice != Choice::Main || !p.enabled || !p.relays[0].healthy || !a.sealed { assert_eq!(a, b); }
        if n == 2 && g.iter().all(|m| m.main.is_some() && !m.main_unreachable) { assert_eq!(a.choice, b.choice); }
        match &b.choice {
            Choice::Remote(_) => assert!(g.iter().all(|m| m.relays.contains_key("moscow") || m.main_unreachable)),
            Choice::Split { main_side, .. } => {
                assert!(main_side.len() <= room && main_side.len() < n && main_side.windows(2).all(|w| w[0] < w[1]));
                assert!(!main_side.is_empty() && (0..n).all(|i| if main_side.contains(&i) { !g[i].main_unreachable } else { g[i].relays.contains_key("moscow") || g[i].main_unreachable }));
                assert!((0..n).all(|i| b.unreached.contains(&i) == (g[i].main_unreachable && !g[i].relays.contains_key("moscow"))));
            }
            Choice::Main => {}
        }
        if a.choice != b.choice && g.iter().all(|m| !m.main_unreachable) {
            if let (Some(x), Some(y)) = (worst(&a.choice, &g), worst(&b.choice, &g)) {
                changed += 1;
                if y > x { longer += 1; if y - x > max_longer.0 { max_longer = (y - x, g.iter().map(|m| (m.main, m.relays.get("moscow").copied())).collect()); } }
                if y > 470 && x <= 470 { over470 += 1; }
            }
        }
    }
    println!("changed with everybody's main ping known: {}; worst pair longer in {}; most {:?}; from within 470 to over it {}", changed, longer, max_longer, over470);
}

fn u(id: i64) -> User { User { id, name: format!("P{}", id) } }

// Two in starts and one who watches: the host is the nearer of the two (the watcher too finds the others through the host)
#[test]
fn the_host_counts_the_watchers_too() {
    let list = r#"{ "lobbies": [ { "key": "duel", "name": "Duel", "map": "SCMP_013", "spots": 2, "setup": { "options": {}, "mods": [], "slots": [ { "kind": "open", "team": 1 }, { "kind": "open", "team": 2 } ] } } ] }"#;
    let p = auto::plans(list, &[]).unwrap().0;
    let (mut ls, now) = (Lobbies::default(), Instant::now());
    ls.policy = pol();
    auto::beat(&mut ls, &p, now);
    let id = *ls.map.keys().next().unwrap();
    for (i, main, moscow) in [(1, 160, 140), (2, 150, 10), (3, 150, 20)] {
        ls.join(id, u(i), MODE_LAUNCHER, "ui-99", 1).unwrap();
        ls.member_change(id, i, &json!({ "stats": { "ping": main, "relay_proto": 1, "relay_pings": { "moscow": moscow } } })).unwrap();
    }
    assert_eq!(ls.map[&id].seated(), [1, 2]);
    auto::beat(&mut ls, &p, now + Duration::from_secs(1));
    for i in 1..4 { ls.member_change(id, i, &json!({ "ready": true })).unwrap(); }
    auto::beat(&mut ls, &p, now + Duration::from_secs(2));
    auto::beat(&mut ls, &p, now + Duration::from_secs(11));
    let l = &ls.map[&id];
    assert!(l.starting && l.game_relay.as_ref().unwrap().remote.as_deref() == Some("moscow"));
    assert_eq!(l.host, 2, "the host is 140 ms from the relay, the other player 10");
}

// The lobby page: before the start, a lobby whose game will be split
#[test]
fn the_page_of_a_game_that_will_be_split() {
    let mut ls = Lobbies::default();
    ls.policy = pol();
    let new = sc64_server::lobby::NewLobby { name: "t".into(), map: "SCMP_009".into(), locked: false, max_players: 4, version: "ui-1".into(), mode: MODE_LAUNCHER, setup: None, faction: 1, resume: None };
    let (id, _) = ls.create(u(1), new);
    for i in 2..4 { ls.join(id, u(i), MODE_LAUNCHER, "ui-1", 1).unwrap(); }
    ls.member_change(id, 1, &json!({ "stats": { "ping": 20, "relay_proto": 1 } })).unwrap();
    ls.member_change(id, 2, &json!({ "stats": { "ping": 25, "relay_proto": 1 } })).unwrap();
    ls.member_change(id, 3, &json!({ "stats": { "ping": 150, "relay_proto": 1, "relay_pings": { "moscow": 12 } } })).unwrap();
    let show = |ls: &Lobbies| { let d = ls.map[&id].detail(); (d["relay"].clone(), d["members"].as_array().unwrap().iter().map(|m| m["ping"].clone()).collect::<Vec<_>>()) };
    println!("before: {:?}", show(&ls));
    for i in 2..4 { ls.member_change(id, i, &json!({ "ready": true })).unwrap(); }
    let rev = ls.map[&id].setup.as_ref().unwrap().rev;
    ls.launch(id, 1, rev).unwrap();
    println!("starting: {:?}, split {}", show(&ls), ls.map[&id].game_relay.as_ref().unwrap().split.is_some());
}

// A player leaves a start (a lobby with a host): the page goes on showing the relay of the start that ended
#[test]
fn after_a_start_somebody_left_the_page_shows_the_relay_a_game_would_take_now() {
    let mut ls = Lobbies::default();
    ls.policy = pol();
    let new = sc64_server::lobby::NewLobby { name: "t".into(), map: "SCMP_009".into(), locked: false, max_players: 4, version: "ui-1".into(), mode: MODE_LAUNCHER, setup: None, faction: 1, resume: None };
    let (id, _) = ls.create(u(1), new);
    for i in 2..5 { ls.join(id, u(i), MODE_LAUNCHER, "ui-1", 1).unwrap(); }
    for (i, main, moscow) in [(1, 20, 130), (2, 25, 135), (3, 30, 135), (4, 150, 12)] {
        ls.member_change(id, i, &json!({ "stats": { "ping": main, "relay_proto": 1, "relay_pings": { "moscow": moscow } } })).unwrap();
    }
    for i in 2..5 { ls.member_change(id, i, &json!({ "ready": true })).unwrap(); }
    let rev = ls.map[&id].setup.as_ref().unwrap().rev;
    ls.launch(id, 1, rev).unwrap();
    assert_eq!(ls.map[&id].detail()["relay"], "moscow");
    ls.leave(id, 4);
    ls.sweep();
    assert_eq!(ls.map[&id].likely, None);
    assert_eq!(ls.map[&id].detail()["relay"], "main");
}

// (0.9.7) The lobby says that its game goes over both relays, before the start and after it, and its members are told when that changes
#[test]
fn the_page_says_whether_the_game_is_split() {
    let mut ls = Lobbies::default();
    ls.policy = pol();
    let new = sc64_server::lobby::NewLobby { name: "t".into(), map: "SCMP_009".into(), locked: false, max_players: 4, version: "ui-1".into(), mode: MODE_LAUNCHER, setup: None, faction: 1, resume: None };
    let (id, _) = ls.create(u(1), new);
    for i in 2..4 { ls.join(id, u(i), MODE_LAUNCHER, "ui-1", 1).unwrap(); }
    let trip = |ls: &mut Lobbies, i: i64, main: u32, moscow: u32| ls.member_change(id, i, &json!({ "stats": { "ping": main, "relay_proto": 1, "relay_pings": { "moscow": moscow } } })).unwrap();
    for i in 1..3 { trip(&mut ls, i, 20, 130); }
    assert_eq!(ls.map[&id].detail()["relay_split"], json!(false));
    // the third reaches Moscow only, the two others the main relay only: joined; `likely` stays None, and still they are told
    let before = ls.map[&id].detail()["seq"].as_u64().unwrap();
    for i in 1..3 { ls.member_change(id, i, &json!({ "stats": { "ping": 20, "relay_proto": 1, "relay_pings": {} } })).unwrap(); }
    ls.member_change(id, 3, &json!({ "stats": { "ping": null, "main_unreachable": true, "relay_proto": 1, "relay_pings": { "moscow": 12 } } })).unwrap();
    let d = ls.map[&id].detail();
    assert_eq!((&d["relay"], &d["relay_split"]), (&json!("main"), &json!(true)), "{}", d);
    assert!(d["seq"].as_u64().unwrap() > before);
    for i in 2..4 { ls.member_change(id, i, &json!({ "ready": true })).unwrap(); }
    let rev = ls.map[&id].setup.as_ref().unwrap().rev;
    ls.launch(id, 1, rev).unwrap();
    let d = ls.map[&id].detail();
    assert_eq!((&d["relay"], &d["relay_split"]), (&json!("moscow"), &json!(true)), "{}", d);
    // one who leaves the start: the page shows what a game would take now
    ls.leave(id, 3);
    ls.sweep();
    assert_eq!(ls.map[&id].detail()["relay_split"], json!(false));
}
