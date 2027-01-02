// (0.9.9, TODO 265) A campaign mission for two to four players: a lobby of its own kind, "campaign": true in the lobby list and in
// the lobby. Its players share one army, the mission's; the host leads it (they skip the films, and theirs is the army's faction).
//   (TODO 340) Or an army each, allied (option ReforgedCoop "on" instead of "shared"): then everyone picks their own faction, and the
// host's is the mission's. And a unit limit for each army over the campaign's own 500 (option ReforgedCampaignUnits; not in the setup at
// 500, so such a lobby is to the letter what it was before). Both need a newer launcher and game (`needs`), everybody's.
// So its setup is another than a battle's: the mission, the difficulty, those two, the army's faction and the number of places, all of them the
// host's, and nothing else: no AIs, teams, colours, starts, watchers, mods, unit restrictions or cheats. The game makes the rest of
// the mission's setup by itself (ui/data/reforged/coop_setup.lua). Never rated, and not on the boards by time (campaign.rs).
//   Made with { "campaign": true } (api.rs create), never by changing another lobby. An older launcher would start the game wrongly:
// it does not see these lobbies in the list (?campaign=1), and is turned away at the door by code (OLD_LAUNCHER). A player whose
// game is older than the first that can play them is named, and the start refused (lobby.rs launch_problems).
use crate::lobby::Lobby;
use crate::setup::{Kind, Setup, Slot};
use serde_json::{json, Map, Value};

pub const MISSIONS: [&str; 6] = ["X1CA_001", "X1CA_002", "X1CA_003", "X1CA_004", "X1CA_005", "X1CA_006"];
pub const MIN_PLAYERS: usize = 2;
pub const MAX_PLAYERS: usize = 4;
/// The army's factions: UEF, Aeon, Cybran (the campaign has no Seraphim commander)
const FACTIONS: u64 = 3;

/// The first launcher that has the Campaign tab, and the first game build that plays a mission together (ui-110)
pub const LAUNCHER: (u32, u32, u32) = (0, 23, 22);
pub const BUILD: u32 = 110;
/// (TODO 340) ... and the first that know an army each and a higher unit limit
pub const EACH_LAUNCHER: (u32, u32, u32) = (0, 23, 25);
pub const EACH_BUILD: u32 = 114;
/// The unit limits to choose from; the first is the campaign's own
const UNITS: [&str; 4] = ["500", "750", "1000", "1500"];
pub const OLD_LAUNCHER: &str = "This lobby needs a newer launcher.";

pub fn is_mission(map: &str) -> bool {
    MISSIONS.contains(&map)
}

/// Whether a launcher of that version ("0.23.22") knows these lobbies at all; one that has not said it: no
pub fn knows(launcher: &str) -> bool {
    crate::lobby::launcher_is(launcher, LAUNCHER)
}

/// What one mission's setup asks of everybody's launcher and game, and what for
pub struct Needs {
    launcher: (u32, u32, u32),
    build: u32,
    what: &'static str,
}

impl Needs {
    /// Whether a launcher of that version is new enough; one that has not said it: no
    pub fn launcher(&self, launcher: &str) -> bool {
        crate::lobby::launcher_is(launcher, self.launcher)
    }

    /// Whether a game of that build ("ui-110", "ui-110-test.2") is; an unknown one: no
    pub fn game(&self, build: &str) -> bool {
        let digits: String = build.strip_prefix("ui-").unwrap_or("").chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u32>().map_or(false, |n| n >= self.build)
    }
}

fn one_of(v: &Value, list: &[&str]) -> Option<String> {
    let d = v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string()))?;
    list.contains(&d.as_str()).then_some(d)
}

fn difficulty(v: &Value) -> Option<String> {
    one_of(v, &["1", "2", "3"])
}

impl Setup {
    /// Whether this is a campaign mission's: the option the game itself goes by, which no other lobby can have
    /// (setup.rs Setup::new, host_change). A saved mission's lobby has it from the save.
    pub fn campaign(&self) -> bool {
        matches!(self.options.get("ReforgedCoop").and_then(Value::as_str), Some("shared" | "on"))
    }

    /// (TODO 340) A mission where each player has an army, and so a faction, of their own
    pub fn army_each(&self) -> bool {
        self.options.get("ReforgedCoop").and_then(Value::as_str) == Some("on")
    }

    /// A mission's unit limit for each army
    pub fn mission_units(&self) -> String {
        self.options.get("ReforgedCampaignUnits").and_then(|v| one_of(v, &UNITS)).unwrap_or_else(|| UNITS[0].into())
    }

    /// What this mission asks of everybody's launcher and game
    pub fn needs(&self) -> Needs {
        let higher = self.mission_units() != UNITS[0];
        if self.army_each() || higher {
            Needs { launcher: EACH_LAUNCHER, build: EACH_BUILD, what: if self.army_each() { "an army each" } else { "a higher unit limit" } }
        } else {
            Needs { launcher: LAUNCHER, build: BUILD, what: "a mission together" }
        }
    }

    /// The faction a mission's new player gets: with an army each the one they ask for, else the host's
    pub fn mission_faction(&self, asked: u32) -> u32 {
        if self.army_each() && (1..=FACTIONS as u32).contains(&asked) { asked } else { self.slots[0].faction }
    }

    fn set_units(&mut self, units: String) {
        if units == UNITS[0] {
            self.options.remove("ReforgedCampaignUnits");
        } else {
            self.options.insert("ReforgedCampaignUnits".into(), json!(units));
        }
    }

    /// A new lobby's: `given` is the launcher's { options: { Difficulty, ReforgedCoop, ReforgedCampaignUnits } }; what doesn't check out is left at its default.
    pub fn mission(map: &str, players: u32, host: i64, faction: u32, given: Option<&Value>) -> Result<Setup, String> {
        if !is_mission(map) {
            return Err("Pick a mission.".into());
        }
        let level = given.and_then(|g| g.pointer("/options/Difficulty")).and_then(difficulty).unwrap_or_else(|| "2".into());
        let option = |k: &str, list: &[&str]| given.and_then(|g| g.get("options")).and_then(|o| o.get(k)).and_then(|v| one_of(v, list));
        let way = option("ReforgedCoop", &["shared", "on"]).unwrap_or_else(|| "shared".into());
        let mut options = Map::new();
        for (k, v) in [("ReforgedCoop", way.as_str()), ("ReforgedMode", "reforged"), ("Difficulty", level.as_str())] {
            options.insert(k.into(), json!(v));
        }
        let mut s = Setup { map: map.into(), options, ..Default::default() };
        let faction = if (1..=FACTIONS as u32).contains(&faction) { faction } else { 1 };
        s.slots = (1..=(players as usize).clamp(MIN_PLAYERS, MAX_PLAYERS) as u32).map(|n| Slot { team: 1, faction, ..Slot::open(n) }).collect();
        s.slots[0].kind = Kind::Player;
        s.slots[0].user = Some(host);
        if let Some(units) = option("ReforgedCampaignUnits", &UNITS) {
            s.set_units(units);
        }
        s.unique_colors();
        Ok(s)
    }

    /// What a saved mission's seats have to be, for Setup::resumed
    pub fn check_saved_mission(&self) -> Result<(), String> {
        let players = self.slots.iter().filter(|s| s.kind == Kind::Player).count();
        if !is_mission(&self.map) || players != self.slots.len() || !(MIN_PLAYERS..=MAX_PLAYERS).contains(&players) || !self.mods.is_empty() {
            return Err("That saved mission can't be resumed together.".into());
        }
        Ok(())
    }

    /// The host's change, one of: { "map": mission }, { "options": { one of Difficulty "1" | "2" | "3", ReforgedCoop "shared" | "on",
    /// ReforgedCampaignUnits "500" | "750" | "1000" | "1500" } }, { "faction": 1..3 } (the army's; with an army each the host's own),
    /// { "seats": 2..4 }. (A battle's map change also names its "spots": they mean nothing here.)
    pub fn mission_change(&mut self, op: &Value) -> Result<(), String> {
        let op = op.as_object().ok_or("That isn't a change the lobby knows.")?;
        if let Some(map) = op.get("map") {
            let map = map.as_str().filter(|m| is_mission(m)).ok_or("Pick a mission.")?;
            self.map = map.into();
        } else if let Some(o) = op.get("options") {
            let (k, v) = o.as_object().filter(|o| o.len() == 1).and_then(|o| o.iter().next()).ok_or("A mission has no such setting.")?;
            match k.as_str() {
                "Difficulty" => {
                    let level = difficulty(v).ok_or("The difficulty is 1, 2 or 3.")?;
                    self.options.insert(k.clone(), json!(level));
                }
                "ReforgedCoop" => {
                    let way = one_of(v, &["shared", "on"]).ok_or("The players have one army together, or one each.")?;
                    self.options.insert(k.clone(), json!(way));
                    if !self.army_each() {
                        // (one army again: the host's faction for all)
                        let f = self.slots[0].faction;
                        self.slots.iter_mut().for_each(|s| s.faction = f);
                    }
                }
                "ReforgedCampaignUnits" => self.set_units(one_of(v, &UNITS).ok_or("The unit limit is 500, 750, 1000 or 1500.")?),
                _ => return Err("A mission has no such setting.".into()),
            }
        } else if let Some(f) = op.get("faction") {
            let f = f.as_u64().filter(|f| (1..=FACTIONS).contains(f)).ok_or("No such faction.")? as u32;
            let all = !self.army_each();
            self.slots.iter_mut().enumerate().filter(|(i, _)| all || *i == 0).for_each(|(_, s)| s.faction = f);
        } else if let Some(n) = op.get("seats") {
            let n = n.as_u64().filter(|n| (MIN_PLAYERS as u64..=MAX_PLAYERS as u64).contains(n)).ok_or("A mission takes two to four players.")? as usize;
            let seated: Vec<Slot> = self.slots.iter().filter(|s| s.kind == Kind::Player).cloned().collect();
            if seated.len() > n {
                return Err("More players than that are here.".into());
            }
            // (the places in the order they came: one left empty in the middle goes, not the player behind it)
            let empty = Slot { team: 1, faction: self.slots[0].faction, ..Slot::open(0) };
            self.slots = seated.into_iter().chain(std::iter::repeat(empty)).take(n).enumerate().map(|(i, s)| Slot { spot: i as u32 + 1, ..s }).collect();
        } else {
            return Err("A mission has no such setting.".into());
        }
        self.rev += 1;
        Ok(())
    }

    /// A player's own change: with an army each their faction, { "faction": 1..3 }, the host's too
    pub fn mission_member_change(&mut self, user: i64, op: &Value) -> Result<(), String> {
        if self.is_resume() {
            return Err("A resumed game's armies are the save's.".into());
        }
        if !self.army_each() {
            return Err("A mission's players share one army: the host sets it up.".into());
        }
        let f = op.get("faction").ok_or("A mission has no such setting.")?;
        let f = f.as_u64().filter(|f| (1..=FACTIONS).contains(f)).ok_or("No such faction.")? as u32;
        let i = self.slot_of(user).ok_or("You have no place in this mission.")?;
        self.slots[i].faction = f;
        self.rev += 1;
        Ok(())
    }

    /// Whether `user` has a place here: a free one, or, in a saved mission, theirs in the save
    pub fn mission_takes(&self, user: i64) -> Result<(), String> {
        if self.is_resume() {
            return if self.slots.iter().any(|s| s.seat_of == Some(user) && s.user.is_none()) { Ok(()) } else { Err("That saved mission goes on with the players who began it.".into()) };
        }
        if self.slots.iter().any(|s| s.kind == Kind::Open) { Ok(()) } else { Err("That lobby is full.".into()) }
    }
}

/// What stops the start of a mission, besides what stops any game's (lobby.rs launch_problems)
pub fn problems(l: &Lobby, s: &Setup) -> Vec<String> {
    let mut out = Vec::new();
    if s.is_resume() {
        // (the game goes on with everybody who began it; with somebody missing it is untried)
        for x in s.slots.iter().filter(|x| x.kind == Kind::Player && x.user.is_none()) {
            out.push(format!("{} isn't here: a saved mission goes on with the players who began it.", x.seat_name));
        }
    } else if s.armies() < MIN_PLAYERS {
        out.push("A mission together needs two players at least.".to_string());
    }
    let needs = s.needs();
    for m in &l.members {
        if !needs.launcher(&m.launcher) {
            let has = if m.launcher.is_empty() { "of an unknown version".to_string() } else { m.launcher.clone() };
            let (a, b, c) = needs.launcher;
            out.push(format!("{}'s launcher is {}: {} needs {}.{}.{} or newer.", m.user.name, has, needs.what, a, b, c));
        }
        if !needs.game(&m.version) {
            out.push(format!("{} has game version {}: {} needs ui-{} or newer.", m.user.name, if m.version.is_empty() { "unknown" } else { &m.version }, needs.what, needs.build));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::User;
    use crate::lobby::{Lobbies, NewLobby, MODE_LAUNCHER};

    fn user(id: i64) -> User {
        User { id, name: format!("P{}", id) }
    }

    fn new(map: &str, seats: u32, setup: Option<Value>, resume: Option<Value>) -> NewLobby {
        NewLobby { name: "t".into(), map: map.into(), locked: false, max_players: seats, version: "ui-110".into(), mode: MODE_LAUNCHER, setup, faction: 2, resume }
    }

    fn lobby(ls: &mut Lobbies, seats: u32) -> u64 {
        let id = ls.create_mission(user(1), new("X1CA_001", seats, None, None)).unwrap().0;
        ls.member_change(id, 1, &json!({ "stats": { "launcher": "0.23.22" } })).unwrap();
        id
    }

    fn problems(ls: &Lobbies, id: u64) -> String {
        ls.map[&id].launch_problems().join(" ")
    }

    #[test]
    fn versions() {
        for (b, ok) in [("ui-110", true), ("ui-110-test.2", true), ("ui-111", true), ("ui-109", false), ("ui-9", false), ("ui-", false), ("", false), ("110", false), ("dev", false)] {
            assert_eq!(Setup::mission("X1CA_001", 2, 1, 1, None).unwrap().needs().game(b), ok, "{}", b);
        }
        assert!(knows("0.23.22") && knows("0.24.0") && !knows("0.23.21") && !knows("") && !knows("?"));
    }

    #[test]
    fn a_new_one_is_as_agreed() {
        let given = json!({ "options": { "Difficulty": "3", "CheatsEnabled": "true", "UnitCap": "2000", "LobbyObservers": "all" }, "mods": [{ "uid": "x" }], "slots": [{ "kind": "ai", "ai": "rush" }] });
        let s = Setup::mission("X1CA_002", 9, 1, 2, Some(&given)).unwrap();
        assert_eq!(Value::Object(s.options.clone()), json!({ "ReforgedCoop": "shared", "ReforgedMode": "reforged", "Difficulty": "3" }));
        assert!(s.campaign() && !s.cheats() && s.mods.is_empty() && s.observers.is_empty());
        assert_eq!(s.slots.len(), 4);
        assert!(s.slots.iter().all(|x| x.team == 1 && x.faction == 2) && s.slots[0].user == Some(1) && s.slots[1..].iter().all(|x| x.kind == Kind::Open));
        assert_eq!(Setup::mission("X1CA_001", 0, 1, 4, Some(&json!({ "options": { "Difficulty": "9" } }))).unwrap().options["Difficulty"], json!("2"));
        assert!(Setup::mission("SCMP_009", 2, 1, 1, None).is_err() && Setup::mission("X1CA_007", 2, 1, 1, None).is_err());
    }

    #[test]
    fn nobody_makes_one_of_an_ordinary_lobby() {
        let s = Setup::new("X1CA_001", 2, 1, 1, Some(&json!({ "options": { "ReforgedCoop": "shared", "Difficulty": "2" }, "slots": [{ "kind": "human" }] })));
        assert!(!s.campaign());
        let mut s = Setup::new("SCMP_009", 2, 1, 1, None);
        for v in ["shared", "on"] {
            assert!(s.host_change(&json!({ "options": { "ReforgedCoop": v } })).is_err());
        }
        assert!(!s.campaign());
    }

    #[test]
    fn the_host_changes_the_mission_and_nothing_else() {
        let mut ls = Lobbies::default();
        let id = lobby(&mut ls, 3);
        ls.join(id, user(2), MODE_LAUNCHER, "ui-110", 3).unwrap();
        ls.join(id, user(3), MODE_LAUNCHER, "ui-110", 1).unwrap();
        for v in [ls.map[&id].summary(), ls.map[&id].detail(), ls.map[&id].view()] {
            assert_eq!((v["campaign"].clone(), v["difficulty"].clone(), v["open"].clone()), (json!(true), json!("2"), json!(0)));
        }
        assert_eq!(ls.join(id, user(4), MODE_LAUNCHER, "ui-110", 1).unwrap_err(), "That lobby is full.", "nobody watches");
        for op in [json!({ "map": "SCMP_009", "spots": 2 }), json!({ "options": { "CheatsEnabled": "true" } }), json!({ "options": { "Difficulty": "1", "UnitCap": "500" } }), json!({ "options": { "Difficulty": "4" } }),
                   json!({ "options": { "ReforgedCoop": null } }), json!({ "options": { "ReforgedCoop": "off" } }), json!({ "options": { "ReforgedCampaignUnits": "2000" } }), json!({ "options": { "ReforgedCampaignUnits": null } }), json!({ "options": { "ReforgedCoop": "on", "ReforgedCampaignUnits": "750" } }), json!({ "options": {} }), json!({ "mods": [] }), json!({ "slot": 2, "kind": "ai", "ai": "rush" }), json!({ "slot": 2, "team": 2 }), json!({ "swap": [1, 2] }),
                   json!({ "arrange": [[1, 2, 1], [2, 1, 1]] }), json!({ "starts": "close" }), json!({ "seats": 5 }), json!({ "seats": 1 }), json!({ "seats": 2 }), json!({ "faction": 4 }), json!({ "faction": 0 }), json!([1])] {
            assert!(ls.host_change(id, 1, &op).is_err(), "{}", op);
        }
        for op in [json!({ "slot": 1 }), json!({ "observe": true }), json!({ "faction": 1 }), json!({ "team": 2 }), json!({ "color": 5 })] {
            assert!(ls.member_change(id, 2, &op).is_err() && ls.member_change(id, 1, &op).is_err(), "{}", op);
        }
        ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        ls.host_change(id, 1, &json!({ "map": "X1CA_004" })).unwrap();
        assert!(!ls.map[&id].member(2).unwrap().ready, "a changed mission is read again");
        ls.host_change(id, 1, &json!({ "options": { "Difficulty": "1" } })).unwrap();
        ls.host_change(id, 1, &json!({ "faction": 3 })).unwrap();
        assert!(ls.host_change(id, 2, &json!({ "faction": 1 })).is_err(), "the host's alone");
        // the second leaves: the third moves up when the places become two
        ls.leave(id, 2);
        ls.host_change(id, 1, &json!({ "seats": 2 })).unwrap();
        let s = ls.map[&id].setup.as_ref().unwrap();
        assert_eq!((s.map.as_str(), s.options["Difficulty"].clone()), ("X1CA_004", json!("1")));
        assert_eq!(s.slots.iter().map(|x| (x.spot, x.user, x.team, x.faction)).collect::<Vec<_>>(), vec![(1, Some(1), 1, 3), (2, Some(3), 1, 3)]);
        ls.host_change(id, 1, &json!({ "seats": 4 })).unwrap();
        ls.join(id, user(2), MODE_LAUNCHER, "ui-110", 1).unwrap();
        let s = ls.map[&id].setup.as_ref().unwrap();
        assert_eq!((s.slots[2].user, s.slots[2].faction, s.slots[2].team, s.slots[3].kind), (Some(2), 3, 1, Kind::Open), "the army's faction, not the comer's");
    }

    #[test]
    fn who_is_too_old_is_named() {
        let mut ls = Lobbies::default();
        let id = lobby(&mut ls, 2);
        assert_eq!(problems(&ls, id), "A mission together needs two players at least.");
        ls.join(id, user(2), MODE_LAUNCHER, "ui-109", 1).unwrap();
        ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        ls.member_change(id, 2, &json!({ "stats": { "launcher": "0.23.21" } })).unwrap();
        assert_eq!(problems(&ls, id), "P2's launcher is 0.23.21: a mission together needs 0.23.22 or newer. P2 has game version ui-109: a mission together needs ui-110 or newer.");
        let m = ls.map[&id].detail()["members"][1].clone();
        assert_eq!((m["campaign_old"].clone(), m["build_old"].clone()), (json!(true), json!(true)));
        let rev = ls.map[&id].setup.as_ref().unwrap().rev;
        assert!(ls.launch(id, 1, rev).is_err());
        ls.leave(id, 2);
        ls.join(id, user(3), MODE_LAUNCHER, "ui-110", 1).unwrap();
        ls.member_change(id, 3, &json!({ "stats": { "launcher": "0.23.22" } })).unwrap();
        ls.member_change(id, 3, &json!({ "ready": true })).unwrap();
        assert_eq!(problems(&ls, id), "");
        ls.launch(id, 1, rev + 2).unwrap();
        ls.launched(id);
        // back into it only with a launcher that knows it
        ls.leave(id, 3);
        assert_eq!(ls.rejoin(id, user(3), "ui-110", 1, "0.23.21").unwrap_err(), OLD_LAUNCHER);
        assert!(ls.rejoin(id, user(3), "ui-110", 1, "0.23.22").is_ok());
    }

    // (TODO 340) An army each: everyone's own faction, and the host's the mission's
    #[test]
    fn an_army_each_has_factions_of_its_own() {
        let mut ls = Lobbies::default();
        let id = lobby(&mut ls, 3);  // (the host's faction: 2)
        ls.join(id, user(2), MODE_LAUNCHER, "ui-114", 3).unwrap();
        ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        let of = |ls: &Lobbies| ls.map[&id].setup.as_ref().unwrap().slots.iter().map(|x| x.faction).collect::<Vec<_>>();
        assert_eq!(of(&ls), vec![2, 2, 2]);
        assert!(ls.host_change(id, 2, &json!({ "options": { "ReforgedCoop": "on" } })).is_err(), "the host's alone");
        ls.host_change(id, 1, &json!({ "options": { "ReforgedCoop": "on" } })).unwrap();
        assert!(!ls.map[&id].member(2).unwrap().ready);
        for v in [ls.map[&id].summary(), ls.map[&id].detail(), ls.map[&id].view()] {
            assert_eq!((v["campaign"].clone(), v["army_each"].clone(), v["units"].clone()), (json!(true), json!(true), json!("500")));
        }
        ls.member_change(id, 2, &json!({ "faction": 1 })).unwrap();
        ls.member_change(id, 1, &json!({ "faction": 3 })).unwrap();
        ls.join(id, user(3), MODE_LAUNCHER, "ui-114", 2).unwrap();
        assert_eq!(of(&ls), vec![3, 1, 2], "a comer gets the one they ask for");
        for op in [json!({ "faction": 4 }), json!({ "faction": 0 }), json!({ "faction": "1" }), json!({ "team": 2 }), json!({ "color": 5 }), json!({ "slot": 1 }), json!({ "observe": true })] {
            assert!(ls.member_change(id, 2, &op).is_err(), "{}", op);
        }
        ls.leave(id, 3);
        ls.join(id, user(3), MODE_LAUNCHER, "ui-114", 4).unwrap();
        assert_eq!(of(&ls), vec![3, 1, 3], "no Seraphim: the host's");
        ls.host_change(id, 1, &json!({ "faction": 2 })).unwrap();
        assert_eq!(of(&ls), vec![2, 1, 3], "the host's own alone");
        ls.host_change(id, 1, &json!({ "options": { "ReforgedCoop": "shared" } })).unwrap();
        assert_eq!(of(&ls), vec![2, 2, 2]);
        assert!(ls.member_change(id, 2, &json!({ "faction": 1 })).is_err());
    }

    #[test]
    fn an_army_each_and_a_higher_limit_need_newer_ones() {
        let on = json!({ "options": { "ReforgedCoop": "on", "ReforgedCampaignUnits": "1000" } });
        let s = Setup::mission("X1CA_002", 2, 1, 1, Some(&on)).unwrap();
        assert_eq!(Value::Object(s.options.clone()), json!({ "ReforgedCoop": "on", "ReforgedMode": "reforged", "Difficulty": "2", "ReforgedCampaignUnits": "1000" }));
        let odd = json!({ "options": { "ReforgedCoop": "off", "ReforgedCampaignUnits": "9999" } });
        assert_eq!(Value::Object(Setup::mission("X1CA_002", 2, 1, 1, Some(&odd)).unwrap().options), json!({ "ReforgedCoop": "shared", "ReforgedMode": "reforged", "Difficulty": "2" }));
        let mut ls = Lobbies::default();
        let id = lobby(&mut ls, 2);
        ls.join(id, user(2), MODE_LAUNCHER, "ui-110", 1).unwrap();
        ls.member_change(id, 2, &json!({ "stats": { "launcher": "0.23.24" } })).unwrap();
        let ready = |ls: &mut Lobbies| ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        ready(&mut ls);
        assert_eq!(problems(&ls, id), "", "as today's launchers play it");
        ls.host_change(id, 1, &json!({ "options": { "ReforgedCampaignUnits": "750" } })).unwrap();
        ready(&mut ls);
        let said = problems(&ls, id);
        assert!(said.contains("P2's launcher is 0.23.24: a higher unit limit needs 0.23.25 or newer. P2 has game version ui-110: a higher unit limit needs ui-114 or newer."), "{}", said);
        assert!(said.contains("P1 has game version ui-110"), "the host's too: {}", said);
        let m = ls.map[&id].detail()["members"][1].clone();
        assert_eq!((m["campaign_old"].clone(), m["build_old"].clone()), (json!(true), json!(true)));
        let rev = ls.map[&id].setup.as_ref().unwrap().rev;
        assert!(ls.launch(id, 1, rev).is_err());
        ls.host_change(id, 1, &json!({ "options": { "ReforgedCampaignUnits": "500" } })).unwrap();
        ready(&mut ls);
        assert_eq!((problems(&ls, id), ls.map[&id].setup.as_ref().unwrap().options.contains_key("ReforgedCampaignUnits")), (String::new(), false));
        ls.host_change(id, 1, &json!({ "options": { "ReforgedCoop": "on" } })).unwrap();
        assert!(problems(&ls, id).contains("P2's launcher is 0.23.24: an army each needs 0.23.25 or newer."));
        // everybody new enough: it starts, and is come back into with as new a launcher
        let mut ls = Lobbies::default();
        let id = ls.create_mission(user(1), NewLobby { version: "ui-114".into(), ..new("X1CA_002", 2, Some(on), None) }).unwrap().0;
        ls.join(id, user(2), MODE_LAUNCHER, "ui-114", 3).unwrap();
        for u in [1, 2] {
            ls.member_change(id, u, &json!({ "stats": { "launcher": "0.23.25" } })).unwrap();
        }
        ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        assert_eq!(problems(&ls, id), "");
        let rev = ls.map[&id].setup.as_ref().unwrap().rev;
        ls.launch(id, 1, rev).unwrap();
        ls.launched(id);
        ls.leave(id, 2);
        assert_eq!(ls.rejoin(id, user(2), "ui-114", 1, "0.23.24").unwrap_err(), OLD_LAUNCHER);
        assert!(ls.rejoin(id, user(2), "ui-114", 1, "0.23.25").is_ok());
    }

    // (TODO 340) Who watches the briefing: a member's launcher says so with its stats, and the lobby is told when it changes
    #[test]
    fn who_watches_the_briefing_is_shown() {
        let mut ls = Lobbies::default();
        let id = lobby(&mut ls, 2);
        ls.join(id, user(2), MODE_LAUNCHER, "ui-114", 1).unwrap();
        ls.member_change(id, 2, &json!({ "stats": { "ping": 20, "cpu": 9 } })).unwrap();
        ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        let (said, rev) = (ls.map[&id].next_seq, ls.map[&id].setup.as_ref().unwrap().rev);
        for (b, n) in [(true, 1), (true, 1), (false, 2)] {
            ls.member_change(id, 2, &json!({ "stats": { "briefing": b } })).unwrap();
            let m = ls.map[&id].detail()["members"][1].clone();
            assert_eq!((m["briefing"] == json!(true), m["ping"].clone(), m["ready"].clone(), ls.map[&id].next_seq - said), (b, json!(20), json!(true), n));
        }
        assert_eq!(ls.map[&id].setup.as_ref().unwrap().rev, rev);
    }

    #[test]
    fn a_saved_mission_with_an_army_each() {
        let save = json!({ "map": "X1CA_003", "options": { "ReforgedCoop": "on", "Difficulty": "3", "ReforgedCampaignUnits": "750" }, "mods": [],
            "seats": [{ "spot": 1, "kind": "player", "user": 1, "name": "P1", "team": 1, "faction": 1 }, { "spot": 2, "kind": "player", "user": 2, "name": "P2", "team": 1, "faction": 3 }] });
        let mut ls = Lobbies::default();
        let id = ls.create(user(1), new("X1CA_003", 2, None, Some(save))).0;
        ls.join(id, user(2), MODE_LAUNCHER, "ui-110", 1).unwrap();
        let s = ls.map[&id].setup.as_ref().unwrap();
        assert!(s.campaign() && s.army_each());
        assert_eq!((s.slots[1].user, s.slots[1].faction), (Some(2), 3));
        assert!(problems(&ls, id).contains("an army each needs ui-114"));
        assert!(ls.member_change(id, 2, &json!({ "faction": 1 })).is_err());
    }

    #[test]
    fn a_saved_mission_goes_on_with_its_players() {
        let save = |seats: Value| json!({ "map": "X1CA_003", "options": { "ReforgedCoop": "shared", "Difficulty": "3" }, "mods": [], "seats": seats });
        let two = save(json!([{ "spot": 1, "kind": "player", "user": 1, "name": "P1", "team": 1 }, { "spot": 2, "kind": "player", "user": 2, "name": "P2", "team": 1 }]));
        assert!(Setup::resumed(1, &save(json!([{ "spot": 1, "kind": "player", "user": 1, "name": "P1" }, { "spot": 2, "kind": "ai", "ai": "rush" }]))).is_err());
        let mut ls = Lobbies::default();
        let id = ls.create(user(1), new("X1CA_003", 2, None, Some(two))).0;
        assert_eq!(ls.map[&id].summary()["campaign"], json!(true));
        assert!(problems(&ls, id).contains("P2 isn't here: a saved mission goes on with the players who began it."));
        assert!(ls.join(id, user(3), MODE_LAUNCHER, "ui-110", 1).unwrap_err().contains("the players who began it"));
        ls.join(id, user(2), MODE_LAUNCHER, "ui-110", 1).unwrap();
        assert_eq!(ls.map[&id].setup.as_ref().unwrap().slots[1].user, Some(2));
        assert!(ls.member_change(id, 2, &json!({ "observe": true })).is_err() && ls.host_change(id, 1, &json!({ "map": "X1CA_001" })).is_err());
    }
}
