// A launcher lobby's setup (step 6 task E; requested: the multiplayer lobby in the launcher, not in the
// game, working as the Skirmish page does). The server holds it; every member's launcher shows it as its Skirmish
// page shows a battle, and the host's game is started with it once every player is Ready.
//   map, its start positions (one slot each), the game options, the sim mods, and each slot: a player (a member of
//   the lobby), an AI, open or closed, with its faction (0 random, 1-4), team (0 free for all, 1-4) and colour (1-20,
//   the original game's ten and Reforged's ten, as the launcher lists them; 10 from server 0.3.1, 19 before 2026-12-01,
//   a longer list). Members without a slot watch: the observers.
// Changes come by field, not as a whole setup, so that two at once (the host picks a map while a player picks a
// faction) don't undo each other. The host's: the map, options, mods, the slots' kinds and AIs, any slot's team, two
// slots swapped (U1, 2026-12-11: the armies placed anew in one change, every open start closed or every closed one
// opened; the server says only the host may: lobby.rs host_change). A player's own: an open start, observer, their faction, team and colour. `rev` counts the changes:
// the host's Launch names the one it saw, so that a change at the same moment isn't launched unseen.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

/// (U3, 2026-12-11) The spawn values (the game option TeamSpawn, the launcher's data.js) whose starts the host's launcher
/// draws when it launches (Setup::draw); "fixed", the default, and any other value keep the starts as the lobby set them.
pub const DRAWN_SPAWNS: [&str; 8] =
    ["autobalance", "random", "balanced", "balanced_flex", "random_reveal", "balanced_reveal", "balanced_mirror_reveal", "balanced_flex_reveal"];

pub const MAX_SPOTS: usize = 16;
pub const COLORS: u32 = 20;
pub const FACTIONS: u32 = 4;
pub const TEAMS: u32 = 4;
/// The launcher's order for new armies' colours (launcher/ui/app.js DEFAULT_COLORS). Black, 7, is last: the launchers from 0.23.16 on do
/// not offer it (TODO 192), and it is given only when the 19 others are taken. A player who asks for it (an older launcher) still gets it.
pub const DEFAULT_COLORS: [u32; COLORS as usize] = [3, 1, 2, 4, 10, 9, 5, 8, 6, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 7];
const MAX_OPTIONS: usize = 120;
const MAX_MODS: usize = 32;
const MAX_MODS_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Open,
    Closed,
    Player,
    Ai,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Slot {
    pub spot: u32,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<i64>,
    #[serde(default)]
    pub ai: String,
    #[serde(default)]
    pub faction: u32,
    #[serde(default)]
    pub team: u32,
    #[serde(default)]
    pub color: u32,
    /// A resumed game's seat (task F): whose army it was in the save (their account and name). `user` is whoever sits
    /// there now; nobody: the AI plays it once the game goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_of: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub seat_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct Setup {
    pub map: String,
    pub options: Map<String, Value>,
    pub mods: Vec<Value>,
    pub slots: Vec<Slot>,
    pub observers: Vec<i64>,
    pub rev: u64,
    /// A saved online game resumed (task F): what the host's launcher says of the save ({ name, sha256, bytes, build,
    /// saved, ... }); its seats are the slots. Nothing of the setup changes then but who sits where.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Value>,
}

impl Slot {
    pub fn open(spot: u32) -> Slot {
        Slot { spot, kind: Kind::Open, user: None, ai: String::new(), faction: 0, team: 0, color: 0, seat_of: None, seat_name: String::new() }
    }
}

pub fn valid_map(map: &str) -> bool {
    !map.trim().is_empty() && map.chars().count() <= 100 && !map.contains(['/', '\\', ':']) && !map.contains("..") && !map.chars().any(|c| c.is_control())
}

fn valid_key(k: &str) -> bool {
    !k.is_empty() && k.len() <= 64 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn num(v: &Value, what: &str, max: u32) -> Result<u32, String> {
    let n = v.as_u64().ok_or_else(|| format!("{} must be a number.", what))?;
    if n > max as u64 {
        return Err(format!("No such {}.", what));
    }
    Ok(n as u32)
}

fn option_value(v: &Value) -> Result<Value, String> {
    match v {
        Value::String(s) if s.chars().count() <= 400 => Ok(v.clone()),  // (400: a list of unit restrictions)
        Value::Number(_) | Value::Bool(_) => Ok(v.clone()),
        _ => Err("A game option's value is a short text, a number or true/false.".into()),
    }
}

// (U4, 2026-12-11) The Unit Manager's list, RestrictedCategories: preset names, unit ids and upgrade names joined by
// commas ("T4,GUNSHIPST3,uel0201"), each 1 to 40 letters, digits or underscores, at most MAX_RESTRICTIONS of them (the
// per-unit grid can name a few hundred units). The game itself takes only the names it knows.
pub const MAX_RESTRICTIONS: usize = 400;

fn restriction_list(v: &Value) -> Result<(), String> {
    let s = v.as_str().ok_or("The unit restrictions are a list of names.")?;
    let names: Vec<&str> = s.split(',').filter(|n| !n.is_empty()).collect();
    if names.len() > MAX_RESTRICTIONS || s.len() > MAX_RESTRICTIONS * 41 {
        return Err("Too many unit restrictions.".into());
    }
    if names.iter().any(|n| n.len() > 40 || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) {
        return Err("No such unit restriction.".into());
    }
    Ok(())
}

fn mods_list(v: &Value) -> Result<Vec<Value>, String> {
    let list = v.as_array().ok_or("The mods are a list.")?;
    if list.len() > MAX_MODS || serde_json::to_string(v).map(|s| s.len()).unwrap_or(usize::MAX) > MAX_MODS_BYTES {
        return Err("Too many mods.".into());
    }
    for m in list {
        let uid = m.get("uid").and_then(Value::as_str).unwrap_or("");
        if uid.is_empty() || uid.len() > 100 {
            return Err("Each mod needs its uid.".into());
        }
    }
    Ok(list.clone())
}

impl Setup {
    /// A new lobby's setup: the host's Skirmish page as it was (`given`: { map, spots, options, mods, slots: [{ kind
    /// "human" | "ai" | "open" | "closed", ai, faction, team, color }] }), the host in its "human" slot, or watching
    /// when none is theirs. What doesn't check out is left at its default.
    pub fn new(map: &str, spots: u32, host: i64, host_faction: u32, given: Option<&Value>) -> Setup {
        let spots = (spots as usize).clamp(2, MAX_SPOTS);
        let mut s = Setup { map: map.to_string(), ..Default::default() };
        s.slots = (1..=spots as u32).map(|spot| Slot::open(spot)).collect();
        let g = given.cloned().unwrap_or(Value::Null);
        for (k, v) in g.get("options").and_then(Value::as_object).cloned().unwrap_or_default() {
            // (0.9.9) a new lobby never begins with cheats: the host switches them on in it, before everyone's eyes
            // (nor does one become a campaign mission's by its options: mission.rs)
            if k == "CheatsEnabled" || k == "ReforgedCoop" {
                continue;
            }
            let mut one = Map::new();
            one.insert(k, v);
            let _ = s.set_options(&one);
        }
        if let Some(m) = g.get("mods") {
            if let Ok(m) = mods_list(m) {
                s.mods = m;
            }
        }
        let mut host_placed = false;
        for (i, x) in g.get("slots").and_then(Value::as_array).cloned().unwrap_or_default().iter().enumerate().take(spots) {
            let kind = x.get("kind").and_then(Value::as_str).unwrap_or("open");
            let faction = x.get("faction").and_then(Value::as_u64).filter(|f| *f <= FACTIONS as u64).unwrap_or(0) as u32;
            let team = x.get("team").and_then(Value::as_u64).filter(|t| *t <= TEAMS as u64).unwrap_or(0) as u32;
            let color = x.get("color").and_then(Value::as_u64).filter(|c| *c >= 1 && *c <= COLORS as u64).unwrap_or(0) as u32;
            let slot = &mut s.slots[i];
            slot.team = team;
            match kind {
                "human" | "player" if !host_placed => {
                    host_placed = true;
                    slot.kind = Kind::Player;
                    slot.user = Some(host);
                    slot.faction = faction;
                }
                "ai" => {
                    let ai = x.get("ai").and_then(Value::as_str).unwrap_or("");
                    if valid_key(ai) {
                        slot.kind = Kind::Ai;
                        slot.ai = ai.to_string();
                        slot.faction = faction;
                    }
                }
                "closed" => slot.kind = Kind::Closed,
                _ => {}
            }
            let army = matches!(s.slots[i].kind, Kind::Player | Kind::Ai);
            if army && color != 0 && !s.slots.iter().any(|o| o.spot != (i as u32 + 1) && o.color == color) {
                s.slots[i].color = color;
            }
        }
        if !host_placed && given.is_none() {
            s.slots[0].kind = Kind::Player;
            s.slots[0].user = Some(host);
            s.slots[0].faction = host_faction.min(FACTIONS);
        } else if !host_placed {
            s.observers.push(host);
        }
        s.unique_colors();
        s
    }

    /// A saved online game's lobby (task F): `resume` is the host's launcher's word on the save ({ name, sha256, bytes,
    /// build, map, seats: [{ spot, kind "player" | "ai", user, name, ai, faction, team, color }], options, mods }). Its
    /// seats are the slots, each player's kept for them (`seat_of`); the host sits in theirs, if they had one.
    pub fn resumed(host: i64, resume: &Value) -> Result<Setup, String> {
        let map = resume.get("map").and_then(Value::as_str).unwrap_or("");
        if !valid_map(map) {
            return Err("The saved game names no map.".into());
        }
        let mut s = Setup { map: map.to_string(), resume: Some(resume.clone()), ..Default::default() };
        for (k, v) in resume.get("options").and_then(Value::as_object).cloned().unwrap_or_default() {
            let mut one = Map::new();
            one.insert(k, v);
            let _ = s.set_options(&one);
        }
        if let Some(m) = resume.get("mods") {
            s.mods = mods_list(m)?;
        }
        let seats = resume.get("seats").and_then(Value::as_array).ok_or("The saved game has no seats.")?;
        if seats.is_empty() || seats.len() > MAX_SPOTS {
            return Err("The saved game's seats don't check out.".into());
        }
        for x in seats {
            let spot = x.get("spot").and_then(Value::as_u64).filter(|s| *s >= 1 && *s <= MAX_SPOTS as u64).ok_or("A seat has no start.")? as u32;
            let small = |k: &str, max: u32| x.get(k).and_then(Value::as_u64).filter(|v| *v <= max as u64).unwrap_or(0) as u32;
            let mut slot = Slot { faction: small("faction", FACTIONS), team: small("team", TEAMS), color: small("color", COLORS), ..Slot::open(spot) };
            match x.get("kind").and_then(Value::as_str).unwrap_or("") {
                "player" => {
                    slot.kind = Kind::Player;
                    slot.seat_of = x.get("user").and_then(Value::as_i64);
                    slot.seat_name = x.get("name").and_then(Value::as_str).unwrap_or("Player").chars().take(40).collect();
                }
                "ai" => {
                    slot.kind = Kind::Ai;
                    let ai = x.get("ai").and_then(Value::as_str).unwrap_or("");
                    slot.ai = if valid_key(ai) { ai.to_string() } else { String::new() };
                }
                _ => return Err("A seat is neither a player's nor an AI's.".into()),
            }
            if s.slots.iter().any(|o| o.spot == spot) {
                return Err("Two seats at one start.".into());
            }
            s.slots.push(slot);
        }
        s.slots.sort_by_key(|x| x.spot);
        // (0.7.1: a save's seats with one colour twice, or none, shown and started with the first free ones)
        s.unique_colors();
        if s.campaign() {
            s.check_saved_mission()?;
        }
        s.add_member(host, 0);
        Ok(s)
    }

    /// (0.9.9, TODO 300) Whether the game would be played with cheats. The one word on it: the lobby list, the lobby's
    /// members and their launchers (which start the game with its switch) all have it from here.
    pub fn cheats(&self) -> bool {
        self.options.get("CheatsEnabled").and_then(Value::as_str) == Some("true")
    }

    pub fn is_resume(&self) -> bool {
        self.resume.is_some()
    }

    pub fn slot_of(&self, user: i64) -> Option<usize> {
        self.slots.iter().position(|s| s.kind == Kind::Player && s.user == Some(user))
    }

    /// The armies the game would have: players and AIs.
    pub fn armies(&self) -> usize {
        self.slots.iter().filter(|s| matches!(s.kind, Kind::Player | Kind::Ai)).count()
    }

    fn color_taken(&self, color: u32, except: Option<usize>) -> bool {
        self.slots.iter().enumerate().any(|(i, s)| Some(i) != except && matches!(s.kind, Kind::Player | Kind::Ai) && s.color == color)
    }

    fn free_color(&self) -> u32 {
        DEFAULT_COLORS.iter().copied().find(|c| !self.color_taken(*c, None)).unwrap_or(1)
    }

    /// (0.7.1) Every army's colour its own (requested: no two armies may share a colour; a taken
    /// colour is locked out): an army whose colour is none, past the list, or an earlier start's takes the first colour
    /// no army holds. The changes below keep this by themselves; this repairs a setup that arrives otherwise (a skirmish
    /// setup, a saved game's seats) and is run after every change, so that no path lets two through.
    pub fn unique_colors(&mut self) {
        let army = |s: &Slot| matches!(s.kind, Kind::Player | Kind::Ai);
        let mut used: Vec<u32> = Vec::new();
        for i in 0..self.slots.len() {
            if !army(&self.slots[i]) {
                continue;
            }
            let c = self.slots[i].color;
            if (1..=COLORS).contains(&c) && !used.contains(&c) {
                used.push(c);
                continue;
            }
            let later: Vec<u32> = self.slots[i + 1..].iter().filter(|s| army(s)).map(|s| s.color).collect();
            let order = || DEFAULT_COLORS.iter().copied();
            let c = order().find(|c| !used.contains(c) && !later.contains(c)).or_else(|| order().find(|c| !used.contains(c))).unwrap_or(1);
            self.slots[i].color = c;
            used.push(c);
        }
    }

    fn to_observers(&mut self, user: i64) {
        if !self.observers.contains(&user) {
            self.observers.push(user);
        }
    }

    /// A new member: the first open start, else among the observers.
    pub fn add_member(&mut self, user: i64, faction: u32) {
        if self.slot_of(user).is_some() || self.observers.contains(&user) {
            return;
        }
        // (a resumed game: their own seat if they had one and it's free, else they watch until they take an empty one)
        if self.is_resume() {
            match self.slots.iter_mut().find(|s| s.kind == Kind::Player && s.seat_of == Some(user) && s.user.is_none()) {
                Some(s) => s.user = Some(user),
                None => self.observers.push(user),
            }
            self.rev += 1;
            return;
        }
        let color = self.free_color();
        // (a mission's players share its one army, or pick as its own rule says: mission.rs)
        let faction = if self.campaign() { self.mission_faction(faction) } else { faction.min(FACTIONS) };
        match self.slots.iter_mut().find(|s| s.kind == Kind::Open) {
            Some(s) => {
                s.kind = Kind::Player;
                s.user = Some(user);
                s.faction = faction;
                s.color = color;
            }
            None => self.observers.push(user),
        }
        self.unique_colors();
        self.rev += 1;
    }

    /// (0.9.3) A new member of a lobby of the server's (auto.rs): an open start of the team with the fewest players.
    pub fn add_member_evenly(&mut self, user: i64, faction: u32) {
        let players = |t: u32| self.slots.iter().filter(|s| s.team == t && matches!(s.kind, Kind::Player | Kind::Ai)).count();
        let best = (0..self.slots.len()).filter(|i| self.slots[*i].kind == Kind::Open).min_by_key(|i| players(self.slots[*i].team));
        self.add_member(user, faction);
        if let (Some(b), Some(i)) = (best, self.slot_of(user)) {
            if b != i {
                let spot = self.slots[b].spot;
                let _ = self.member_change(user, &serde_json::json!({ "slot": spot }));
            }
        }
    }

    /// (0.9.3) The teams of a lobby whose starts have theirs: a player who changes starts changes teams.
    pub fn teams_by_start(&mut self, teams: &[u32]) {
        for (s, t) in self.slots.iter_mut().zip(teams) {
            s.team = *t;
        }
    }

    /// A member gone: their start is open again.
    pub fn remove_member(&mut self, user: i64) {
        if let Some(i) = self.slot_of(user) {
            // (a resumed game's seat stays the save's: empty, the AI's once the game goes on)
            if !self.is_resume() {
                self.slots[i].kind = Kind::Open;
            }
            self.slots[i].user = None;
        }
        self.observers.retain(|u| *u != user);
        self.rev += 1;
    }

    // (all of them checked first: either every one is set, or none)
    fn set_options(&mut self, o: &Map<String, Value>) -> Result<(), String> {
        for (k, v) in o {
            if !valid_key(k) {
                return Err("No such game option.".into());
            }
            if k == "RestrictedCategories" && !v.is_null() {
                restriction_list(v)?;  // (U4, above: longer than other options' texts, and only names)
            } else if !v.is_null() {
                option_value(v)?;
            }
            // (0.9.9, TODO 300) Cheats: "true" or "false" and nothing else, so that what the lobby says of them (cheats())
            // and what the games make of the option can never differ. Which lobbies may have them: lobby.rs host_change.
            if k == "CheatsEnabled" && !v.is_null() && !matches!(v.as_str(), Some("true" | "false")) {
                return Err("Cheats are on or off.".into());
            }
        }
        let new_keys = o.iter().filter(|(k, v)| !v.is_null() && !self.options.contains_key(*k)).count();
        if self.options.len() + new_keys > MAX_OPTIONS {
            return Err("Too many game options.".into());
        }
        for (k, v) in o {
            if v.is_null() {
                self.options.remove(k);
            } else {
                self.options.insert(k.clone(), v.clone());
            }
        }
        Ok(())
    }

    fn slot_index(&self, v: &Value) -> Result<usize, String> {
        let spot = v.as_u64().ok_or("Which start?")? as usize;
        if spot == 0 || spot > self.slots.len() {
            return Err("The map has no such start.".into());
        }
        Ok(spot - 1)
    }

    // The slots as an "arrange" list places them ([[spot, from, team], ...]: each `spot` gets what was in start `from`, on
    // `team`; the `from`s are the `spot`s in another order), checked whole first. Nothing is changed here.
    fn arranged(&self, list: &Value) -> Result<Vec<Slot>, String> {
        let list = list.as_array().filter(|l| !l.is_empty() && l.len() <= self.slots.len()).ok_or("Arrange which starts?")?;
        let mut moves = Vec::with_capacity(list.len());
        for x in list {
            let x = x.as_array().filter(|x| x.len() == 3).ok_or("Each start is [start, from, team].")?;
            moves.push((self.slot_index(&x[0])?, self.slot_index(&x[1])?, num(&x[2], "team", TEAMS)?));
        }
        let mut to: Vec<usize> = moves.iter().map(|m| m.0).collect();
        let mut from: Vec<usize> = moves.iter().map(|m| m.1).collect();
        to.sort_unstable();
        from.sort_unstable();
        if to.windows(2).any(|w| w[0] == w[1]) || to != from {
            return Err("Each start once, and the armies only among them.".into());
        }
        let mut slots = self.slots.clone();
        for (t, f, team) in moves {
            slots[t] = Slot { spot: self.slots[t].spot, team, ..self.slots[f].clone() };
        }
        Ok(slots)
    }

    /// (U3) The spawn value (TeamSpawn) whose starts are drawn when the host launches, or None (Fixed, the default).
    pub fn spawn_drawn(&self) -> Option<&str> {
        self.options.get("TeamSpawn").and_then(Value::as_str).filter(|v| DRAWN_SPAWNS.contains(v))
    }

    /// (U3) Whether the map is drawn when the host launches (the lobby's own option LobbyRandomMap, never the game's).
    pub fn map_drawn(&self) -> bool {
        self.options.get("LobbyRandomMap").and_then(Value::as_str).map_or(false, |v| v != "off")
    }

    /// (U3, 2026-12-11) The host's draw at launch (lobby.rs draw): the armies placed in the starts the spawn value drew, and
    /// with LobbyRandomMap the map drawn too, in one change. `op`:
    ///   { "arrange": [[spot, from, team], ...] }   as the host's "arrange" (every start once, the armies only among them)
    ///   { "map": folder, "spots": n, "place": [[spot, from, team], ...] }   another map: each army (every one of them,
    ///       once: `from` is its start now) to start `spot` of the new map's n; the other starts open
    /// What the spawn value allows: Random keeps every army's team (only the starts change); Autobalance and the Balanced
    /// values make two teams, 1 and 2, of equal size (one apart with an odd number). The map only with LobbyRandomMap.
    /// Checked whole first: either all of it is done, or nothing.
    pub fn draw(&mut self, op: &Value) -> Result<(), String> {
        if self.is_resume() {
            return Err("A resumed game keeps its save's starts.".into());
        }
        let spawn = self.spawn_drawn().map(str::to_string);
        let (map, slots) = if let Some(map) = op.get("map") {
            if !self.map_drawn() {
                return Err("This game's map isn't drawn at launch.".into());
            }
            let map = map.as_str().filter(|m| valid_map(m)).ok_or("Pick a map.")?.to_string();
            let spots = op.get("spots").and_then(Value::as_u64).ok_or("How many starts has that map?")? as usize;
            if !(2..=MAX_SPOTS).contains(&spots) || spots < self.armies() {
                return Err("That map has too few starts for the armies.".into());
            }
            let list = op.get("place").and_then(Value::as_array).ok_or("Place the armies.")?;
            let armies: Vec<usize> = (0..self.slots.len()).filter(|&i| matches!(self.slots[i].kind, Kind::Player | Kind::Ai)).collect();
            if list.len() != armies.len() {
                return Err("Every army once.".into());
            }
            let mut slots: Vec<Slot> = (1..=spots as u32).map(Slot::open).collect();
            let mut used_to = vec![false; spots];
            let mut used_from = vec![false; self.slots.len()];
            for x in list {
                let x = x.as_array().filter(|x| x.len() == 3).ok_or("Each start is [start, from, team].")?;
                let t = x[0].as_u64().filter(|t| *t >= 1 && *t as usize <= spots).ok_or("The map has no such start.")? as usize - 1;
                let f = self.slot_index(&x[1])?;
                let team = num(&x[2], "team", TEAMS)?;
                if used_to[t] || used_from[f] || !armies.contains(&f) {
                    return Err("Every army once, one to a start.".into());
                }
                used_to[t] = true;
                used_from[f] = true;
                slots[t] = Slot { spot: t as u32 + 1, team, ..self.slots[f].clone() };
            }
            (Some(map), slots)
        } else if let Some(list) = op.get("arrange") {
            if spawn.is_none() {
                return Err("This game's starts aren't drawn at launch.".into());
            }
            (None, self.arranged(list)?)
        } else {
            return Err("That isn't a draw the lobby knows.".into());
        };
        // what the spawn value allows of the armies' teams: each one's own (Random, Fixed), or two equal ones (the balanced)
        let teams_now: HashMap<(Option<i64>, String, u32), u32> = self.slots.iter().filter(|x| matches!(x.kind, Kind::Player | Kind::Ai))
            .map(|x| ((x.user, x.ai.clone(), x.color), x.team)).collect();
        let armies: Vec<&Slot> = slots.iter().filter(|x| matches!(x.kind, Kind::Player | Kind::Ai)).collect();
        match spawn.as_deref() {
            Some(v) if v == "autobalance" || v.starts_with("balanced") => {
                let one = armies.iter().filter(|x| x.team == 1).count();
                let two = armies.iter().filter(|x| x.team == 2).count();
                if one + two != armies.len() || one.abs_diff(two) > 1 {
                    return Err("A balanced draw makes two teams of equal size.".into());
                }
            }
            _ => {
                if armies.iter().any(|x| teams_now.get(&(x.user, x.ai.clone(), x.color)) != Some(&x.team)) {
                    return Err("This draw keeps every army's team.".into());
                }
            }
        }
        if let Some(map) = map {
            self.map = map;
        }
        self.slots = slots;
        self.unique_colors();
        self.rev += 1;
        Ok(())
    }

    /// The host's change, one of:
    ///   { "map": folder, "spots": n }                          another map (its starts: players beyond them watch)
    ///   { "options": { key: value | null } }                    game options set (null: back to the default)
    ///   { "mods": [ { uid, info } ] }                           the sim mods
    ///   { "slot": n, "kind": "open"|"closed"|"ai", "ai": key, "faction": f, "team": t, "color": c }
    ///       a start set: its kind (a player there goes to the observers), an AI's kind, faction and colour, any
    ///       start's team
    ///   { "swap": [a, b] }                                      two starts' armies swapped
    ///   { "arrange": [[spot, from, team], ...] }                (U1) the armies placed anew in one change: each `spot`
    ///       gets what was in start `from`, on `team`; the `from`s are the `spot`s in another order (the launcher's
    ///       balance by rating, a move to another start)
    ///   { "starts": "close" | "open" }                          (U1) every open start closed, or every closed one opened
    pub fn host_change(&mut self, op: &Value) -> Result<(), String> {
        if self.is_resume() {
            return Err("A resumed game keeps its save's map, options and armies: only who sits where changes.".into());
        }
        if self.campaign() {
            return self.mission_change(op);
        }
        if op.pointer("/options/ReforgedCoop").is_some() {
            return Err("A campaign mission has a lobby of its own.".into());
        }
        if let Some(map) = op.get("map") {
            let map = map.as_str().unwrap_or("");
            if !valid_map(map) {
                return Err("Pick a map.".into());
            }
            let spots = op.get("spots").and_then(Value::as_u64).unwrap_or(self.slots.len() as u64) as usize;
            let spots = spots.clamp(2, MAX_SPOTS);
            self.map = map.to_string();
            while self.slots.len() > spots {
                let s = self.slots.pop().unwrap();
                if let (Kind::Player, Some(u)) = (s.kind, s.user) {
                    self.to_observers(u);
                }
            }
            while self.slots.len() < spots {
                let spot = self.slots.len() as u32 + 1;
                self.slots.push(Slot::open(spot));
            }
        } else if let Some(o) = op.get("options") {
            self.set_options(o.as_object().ok_or("The options are a table.")?)?;
        } else if let Some(m) = op.get("mods") {
            self.mods = mods_list(m)?;
        } else if let Some(pair) = op.get("swap") {
            let pair = pair.as_array().filter(|p| p.len() == 2).ok_or("Swap which two starts?")?;
            let (a, b) = (self.slot_index(&pair[0])?, self.slot_index(&pair[1])?);
            if a != b {
                let (sa, sb) = (self.slots[a].clone(), self.slots[b].clone());
                self.slots[a] = Slot { spot: sa.spot, ..sb };
                self.slots[b] = Slot { spot: sb.spot, ..sa };
            }
        } else if let Some(list) = op.get("arrange") {
            // (all of it checked first: either every start is placed anew, or none)
            self.slots = self.arranged(list)?;
        } else if let Some(what) = op.get("starts") {
            let (from, to) = match what.as_str().unwrap_or("") {
                "close" => (Kind::Open, Kind::Closed),
                "open" => (Kind::Closed, Kind::Open),
                _ => return Err("Close the open starts, or open the closed ones.".into()),
            };
            for s in self.slots.iter_mut().filter(|s| s.kind == from) {
                s.kind = to;
            }
        } else if let Some(spot) = op.get("slot") {
            let i = self.slot_index(spot)?;
            if let Some(kind) = op.get("kind") {
                let kind = kind.as_str().unwrap_or("");
                let ai = op.get("ai").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| self.slots[i].ai.clone());
                let new_kind = match kind {
                    "open" => Kind::Open,
                    "closed" => Kind::Closed,
                    "ai" if valid_key(&ai) => Kind::Ai,
                    "ai" => return Err("Which AI?".into()),
                    _ => return Err("A start is open, closed or an AI: players pick their own.".into()),
                };
                if let (Kind::Player, Some(u)) = (self.slots[i].kind, self.slots[i].user) {
                    self.to_observers(u);
                }
                let was_army = matches!(self.slots[i].kind, Kind::Player | Kind::Ai);
                let s = &mut self.slots[i];
                s.kind = new_kind;
                s.user = None;
                s.ai = if new_kind == Kind::Ai { ai } else { String::new() };
                if new_kind == Kind::Ai && (!was_army || s.color == 0) {
                    s.color = 0;
                    let c = self.free_color();
                    self.slots[i].color = c;
                }
            }
            let is_ai = self.slots[i].kind == Kind::Ai;
            if let Some(ai) = op.get("ai").filter(|_| is_ai && op.get("kind").is_none()) {
                let ai = ai.as_str().unwrap_or("");
                if !valid_key(ai) {
                    return Err("Which AI?".into());
                }
                self.slots[i].ai = ai.to_string();
            }
            if let Some(t) = op.get("team") {
                self.slots[i].team = num(t, "team", TEAMS)?;
            }
            // (a player's faction and colour are their own: only an AI's are the host's)
            if let Some(f) = op.get("faction") {
                if !is_ai {
                    return Err("Players pick their own faction.".into());
                }
                self.slots[i].faction = num(f, "faction", FACTIONS)?;
            }
            if let Some(c) = op.get("color") {
                if !is_ai {
                    return Err("Players pick their own colour.".into());
                }
                let c = num(c, "colour", COLORS)?;
                if c == 0 || self.color_taken(c, Some(i)) {
                    return Err("Another army has that colour.".into());
                }
                self.slots[i].color = c;
            }
        } else {
            return Err("That isn't a change the lobby knows.".into());
        }
        self.unique_colors();
        self.rev += 1;
        Ok(())
    }

    /// A member's change to their own place, one of:
    ///   { "slot": n }         an open start taken (from another start or from the observers)
    ///   { "observe": true }   watch instead (the start is open again)
    ///   { "faction": f }, { "team": t }, { "color": c }   their army's
    pub fn member_change(&mut self, user: i64, op: &Value) -> Result<(), String> {
        if self.campaign() {
            return self.mission_member_change(user, op);
        }
        // A resumed game: a member takes an empty player's seat (their own, or one whose player isn't here) or leaves
        // theirs to watch; the army itself (faction, team, colour) is the save's.
        if self.is_resume() {
            if let Some(spot) = op.get("slot") {
                let to = self.slot_index(spot)?;
                if self.slots[to].kind != Kind::Player || self.slots[to].user.is_some() {
                    return Err("That seat isn't free.".into());
                }
                if let Some(f) = self.slot_of(user) {
                    self.slots[f].user = None;
                }
                self.observers.retain(|u| *u != user);
                self.slots[to].user = Some(user);
            } else if op.get("observe").and_then(Value::as_bool) == Some(true) {
                if let Some(f) = self.slot_of(user) {
                    self.slots[f].user = None;
                }
                self.to_observers(user);
            } else {
                return Err("A resumed game's armies are the save's.".into());
            }
            self.rev += 1;
            return Ok(());
        }
        if let Some(spot) = op.get("slot") {
            let to = self.slot_index(spot)?;
            if self.slots[to].kind != Kind::Open {
                return Err("That start isn't open.".into());
            }
            let from = self.slot_of(user);
            let (faction, team, mut color) = match from {
                Some(f) => (self.slots[f].faction, self.slots[f].team, self.slots[f].color),
                None => (0, self.slots[to].team, 0),
            };
            if let Some(f) = from {
                self.slots[f].kind = Kind::Open;
                self.slots[f].user = None;
            }
            self.observers.retain(|u| *u != user);
            if color == 0 || self.color_taken(color, Some(to)) {
                color = self.free_color();
            }
            self.slots[to] = Slot { kind: Kind::Player, user: Some(user), ai: String::new(), faction, team, color, ..Slot::open(self.slots[to].spot) };
        } else if op.get("observe").and_then(Value::as_bool) == Some(true) {
            if let Some(f) = self.slot_of(user) {
                self.slots[f].kind = Kind::Open;
                self.slots[f].user = None;
            }
            self.to_observers(user);
        } else {
            let i = self.slot_of(user).ok_or("Take a start first.")?;
            let mut changed = false;
            if let Some(f) = op.get("faction") {
                self.slots[i].faction = num(f, "faction", FACTIONS)?;
                changed = true;
            }
            if let Some(t) = op.get("team") {
                self.slots[i].team = num(t, "team", TEAMS)?;
                changed = true;
            }
            if let Some(c) = op.get("color") {
                let c = num(c, "colour", COLORS)?;
                if c == 0 || self.color_taken(c, Some(i)) {
                    return Err("Another army has that colour.".into());
                }
                self.slots[i].color = c;
                changed = true;
            }
            if !changed {
                return Err("That isn't a change the lobby knows.".into());
            }
        }
        self.unique_colors();
        self.rev += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn skirmish() -> Value {
        json!({ "options": { "UnitCap": "2000", "Bad key!": "x" }, "mods": [{ "uid": "a-mod" }],
                "slots": [{ "kind": "human", "faction": 2, "team": 1, "color": 3 }, { "kind": "ai", "ai": "reforged", "faction": 3, "team": 2, "color": 3 }, { "kind": "open" }] })
    }

    #[test]
    fn from_the_hosts_skirmish() {
        let s = Setup::new("SCMP_009", 4, 7, 1, Some(&skirmish()));
        assert_eq!(s.slots.len(), 4);
        assert_eq!((s.slots[0].kind, s.slots[0].user, s.slots[0].faction, s.slots[0].team, s.slots[0].color), (Kind::Player, Some(7), 2, 1, 3));
        // (the AI asked for the host's colour: it gets the first free one)
        assert_eq!((s.slots[1].kind, s.slots[1].ai.as_str(), s.slots[1].faction), (Kind::Ai, "reforged", 3));
        assert_ne!(s.slots[1].color, 3);
        assert_eq!(s.options.get("UnitCap"), Some(&json!("2000")));
        assert!(!s.options.contains_key("Bad key!"));
        assert_eq!(s.armies(), 2);
        // spectating on Skirmish: the host watches
        let s = Setup::new("SCMP_009", 2, 7, 1, Some(&json!({ "slots": [{ "kind": "ai", "ai": "reforged" }, { "kind": "ai", "ai": "rush" }] })));
        assert_eq!(s.observers, vec![7]);
        // nothing given: the host in the first start
        let s = Setup::new("SCMP_009", 2, 7, 3, None);
        assert_eq!((s.slots[0].user, s.slots[0].faction), (Some(7), 3));
    }

    #[test]
    fn members_come_and_go() {
        let mut s = Setup::new("SCMP_009", 3, 7, 1, Some(&skirmish()));
        s.add_member(8, 4);
        assert_eq!((s.slots[2].user, s.slots[2].faction), (Some(8), 4));
        let colors: Vec<u32> = s.slots.iter().map(|x| x.color).collect();
        assert!(colors[2] != colors[0] && colors[2] != colors[1]);
        s.add_member(9, 1);
        assert_eq!(s.observers, vec![9]);
        s.remove_member(8);
        assert_eq!(s.slots[2].kind, Kind::Open);
        assert!(s.member_change(9, &json!({ "slot": 3 })).is_ok());
        assert_eq!(s.slots[2].user, Some(9));
        assert!(s.observers.is_empty());
        assert!(s.member_change(9, &json!({ "slot": 1 })).is_err(), "the host's start isn't open");
        assert!(s.member_change(9, &json!({ "color": s.slots[0].color })).is_err(), "colours are one army's each");
        assert!(s.member_change(9, &json!({ "faction": 9 })).is_err());
        assert!(s.member_change(9, &json!({ "faction": 2, })).is_ok());
        assert!(s.member_change(9, &json!({ "observe": true })).is_ok());
        assert_eq!((s.slots[2].kind, s.observers.clone()), (Kind::Open, vec![9]));
        assert!(s.member_change(9, &json!({ "team": 2 })).is_err(), "an observer has no army");
    }

    // (TODO 192) black, 7, is given last; whoever has it, or asks for it from an older launcher, keeps it
    #[test]
    fn black_is_last() {
        let mut all = DEFAULT_COLORS.to_vec();
        assert_eq!(all.last(), Some(&7));
        all.sort();
        assert_eq!(all, (1..=COLORS).collect::<Vec<_>>(), "every colour once");
        let mut s = Setup::new("SCMP_009", 16, 7, 1, None);
        for spot in 2..=16 {
            let _ = s.host_change(&json!({ "slot": spot, "kind": "ai", "ai": "rush" }));
        }
        assert_eq!(s.armies(), 16);
        assert!(s.slots.iter().all(|x| x.color != 7), "{:?}", s.slots.iter().map(|x| x.color).collect::<Vec<_>>());
        assert!(s.member_change(7, &json!({ "color": 7 })).is_ok());
        assert_eq!(s.slots[s.slot_of(7).unwrap()].color, 7);
        let given = json!({ "slots": [{ "kind": "human", "color": 7 }, { "kind": "ai", "ai": "rush", "color": 7 }] });
        let s = Setup::new("SCMP_009", 4, 7, 1, Some(&given));
        assert_eq!(s.slots[0].color, 7);
        assert_ne!(s.slots[1].color, 7);
    }

    // (0.7.1: a colour another army holds is locked out)
    #[test]
    fn one_colour_one_army() {
        let distinct = |s: &Setup| {
            let c: Vec<u32> = s.slots.iter().filter(|x| matches!(x.kind, Kind::Player | Kind::Ai)).map(|x| x.color).collect();
            c.iter().all(|x| (1..=COLORS).contains(x)) && c.iter().enumerate().all(|(i, x)| !c[..i].contains(x))
        };
        // a skirmish setup with one colour four times: the first keeps it, the others take free ones
        let given = json!({ "slots": [{ "kind": "human", "color": 5 }, { "kind": "ai", "ai": "rush", "color": 5 }, { "kind": "ai", "ai": "tech", "color": 5 }, { "kind": "ai", "ai": "easy", "color": 99 }] });
        let s = Setup::new("SCMP_009", 4, 7, 1, Some(&given));
        assert_eq!(s.slots[0].color, 5);
        assert!(distinct(&s), "{:?}", s.slots.iter().map(|x| x.color).collect::<Vec<_>>());
        // a saved game's seats with one colour twice, and one with none
        let resume = json!({ "map": "SCMP_009", "seats": [
            { "spot": 1, "kind": "player", "user": 7, "name": "Alice", "color": 3 },
            { "spot": 2, "kind": "player", "user": 8, "name": "Bob", "color": 3 },
            { "spot": 3, "kind": "ai", "ai": "rush" }] });
        let s = Setup::resumed(7, &resume).unwrap();
        assert_eq!(s.slots[0].color, 3);
        assert!(distinct(&s), "{:?}", s.slots.iter().map(|x| x.color).collect::<Vec<_>>());
        // every change keeps them apart: an AI put in, a start taken, two swapped
        let mut s = Setup::new("SCMP_009", 6, 7, 1, Some(&given));
        for (i, c) in [(1usize, 4u32), (2, 9)] {
            s.slots[i].color = c;
        }
        s.slots[4].color = s.slots[0].color;  // (an open start holding a colour that is taken)
        assert!(s.host_change(&json!({ "slot": 5, "kind": "ai", "ai": "turtle" })).is_ok());
        assert!(distinct(&s));
        s.add_member(8, 2);
        assert!(distinct(&s));
        assert!(s.host_change(&json!({ "swap": [1, 6] })).is_ok());
        assert!(distinct(&s));
        let host_colour = s.slots[s.slot_of(7).unwrap()].color;
        assert!(s.member_change(8, &json!({ "color": host_colour })).is_err(), "a taken colour is refused");
        assert!(distinct(&s));
    }

    #[test]
    fn the_hosts_changes() {
        let mut s = Setup::new("SCMP_009", 4, 7, 1, Some(&skirmish()));
        s.add_member(8, 2);
        let rev = s.rev;
        assert!(s.host_change(&json!({ "slot": 4, "kind": "ai", "ai": "rush" })).is_ok());
        assert!(s.rev > rev);
        assert_eq!((s.slots[3].kind, s.slots[3].ai.as_str()), (Kind::Ai, "rush"));
        assert!(s.host_change(&json!({ "slot": 3, "faction": 1 })).is_err(), "a player's faction is theirs");
        assert!(s.host_change(&json!({ "slot": 3, "team": 2 })).is_ok());
        assert!(s.host_change(&json!({ "slot": 4, "faction": 4, "color": s.slots[2].color })).is_err());
        assert!(s.host_change(&json!({ "swap": [1, 3] })).is_ok());
        assert_eq!((s.slots[0].user, s.slots[2].user, s.slots[0].spot, s.slots[2].spot), (Some(8), Some(7), 1, 3));
        assert!(s.host_change(&json!({ "slot": 1, "kind": "closed" })).is_ok());
        assert_eq!(s.observers, vec![8], "a player whose start is closed watches");
        assert!(s.host_change(&json!({ "options": { "UnitCap": "4000", "Victory": null } })).is_ok());
        assert_eq!(s.options.get("UnitCap"), Some(&json!("4000")));
        assert!(s.host_change(&json!({ "options": { "UnitCap": { "a": 1 } } })).is_err());
        // (0.9.9) cheats: on or off, and nothing else
        for odd in [json!(true), json!("True"), json!("on"), json!(1)] {
            assert!(s.host_change(&json!({ "options": { "CheatsEnabled": odd } })).is_err());
            assert!(!s.cheats());
        }
        assert!(s.host_change(&json!({ "options": { "CheatsEnabled": "true" } })).is_ok() && s.cheats());
        assert!(s.host_change(&json!({ "options": { "CheatsEnabled": null } })).is_ok() && !s.cheats());
        assert!(s.host_change(&json!({ "options": { "CheatsEnabled": "false", "SC64AITakeover": "teammate" } })).is_ok());
        assert_eq!(s.options.get("SC64AITakeover"), Some(&json!("teammate")));
        assert!(s.host_change(&json!({ "map": "SCMP_001", "spots": 2 })).is_ok());
        assert_eq!((s.map.as_str(), s.slots.len()), ("SCMP_001", 2));
        assert!(s.host_change(&json!({ "map": "../x", "spots": 2 })).is_err());
        assert!(s.host_change(&json!({ "map": "SCMP_009", "spots": 6 })).is_ok());
        assert_eq!(s.slots.len(), 6);
        assert!(s.host_change(&json!({ "slot": 2, "kind": "player" })).is_err());
        assert!(s.host_change(&json!({ "nothing": 1 })).is_err());
    }

    // (U1, 2026-12-11) the armies placed anew in one change; every open start closed, or every closed one opened
    #[test]
    fn arranged_and_starts_closed() {
        let mut s = Setup::new("SCMP_009", 6, 7, 1, Some(&skirmish()));
        s.add_member(8, 2);
        s.add_member(9, 3);
        // starts 1 (the host), 2 (an AI), 3 (8), 4 (9), 5 and 6 open
        let who = |s: &Setup| s.slots.iter().map(|x| (x.kind, x.user, x.team)).collect::<Vec<_>>();
        let colour_of = |s: &Setup, u: i64| s.slots[s.slot_of(u).unwrap()].color;
        let c8 = colour_of(&s, 8);
        let rev = s.rev;
        assert!(s.host_change(&json!({ "arrange": [[1, 1, 1], [2, 3, 2], [3, 2, 1], [4, 4, 2]] })).is_ok());
        assert!(s.rev > rev);
        assert_eq!(who(&s)[..4], [(Kind::Player, Some(7), 1), (Kind::Player, Some(8), 2), (Kind::Ai, None, 1), (Kind::Player, Some(9), 2)]);
        assert_eq!((s.slots[1].spot, s.slots[2].spot, colour_of(&s, 8)), (2, 3, c8), "the starts keep their numbers, the armies their colours");
        assert_eq!((s.slots[2].ai.as_str(), s.slots[1].faction), ("reforged", 2));
        // a move to an open start: a cycle of two
        assert!(s.host_change(&json!({ "arrange": [[5, 4, 2], [4, 5, 0]] })).is_ok());
        assert_eq!((s.slots[4].user, s.slots[3].kind), (Some(9), Kind::Open));
        let before = who(&s);
        for bad in [json!({ "arrange": [[1, 2, 1], [2, 2, 1]] }), json!({ "arrange": [[1, 2, 1]] }), json!({ "arrange": [[1, 1, 9]] }),
                    json!({ "arrange": [[7, 1, 1], [1, 7, 1]] }), json!({ "arrange": [] }), json!({ "arrange": [[1, 1]] }), json!({ "arrange": "x" })] {
            assert!(s.host_change(&bad).is_err(), "{}", bad);
            assert_eq!(who(&s), before, "a refused change changes nothing: {}", bad);
        }
        assert!(s.host_change(&json!({ "starts": "close" })).is_ok());
        assert!(s.slots.iter().all(|x| x.kind != Kind::Open));
        assert_eq!(s.slots.iter().filter(|x| x.kind == Kind::Closed).count(), 2);
        assert!(s.host_change(&json!({ "starts": "open" })).is_ok());
        assert_eq!((s.slots[3].kind, s.slots[5].kind), (Kind::Open, Kind::Open));
        assert!(s.host_change(&json!({ "starts": "shut" })).is_err());
        // a resumed game's armies are the save's
        let resume = json!({ "map": "SCMP_009", "seats": [{ "spot": 1, "kind": "player", "user": 7, "name": "A" }, { "spot": 2, "kind": "ai", "ai": "rush" }] });
        let mut r = Setup::resumed(7, &resume).unwrap();
        assert!(r.host_change(&json!({ "arrange": [[1, 2, 1], [2, 1, 2]] })).is_err());
        assert!(r.host_change(&json!({ "starts": "close" })).is_err());
    }

    // (U3, 2026-12-11) the host's draw at launch: only with a drawn spawn value or map, and only what that value allows
    #[test]
    fn drawn_at_launch() {
        let mut s = Setup::new("SCMP_009", 6, 7, 1, Some(&skirmish()));
        s.add_member(8, 2);
        s.add_member(9, 3);
        // starts 1 (the host, team 1), 2 (an AI, team 2), 3 (8), 4 (9), 5 and 6 open
        let who = |s: &Setup| s.slots.iter().map(|x| (x.kind, x.user, x.team)).collect::<Vec<_>>();
        let before = who(&s);
        let shuffle = json!({ "arrange": [[1, 4, 0], [4, 1, 1], [5, 2, 2], [2, 5, 0]] });
        // Fixed (the default): nothing is drawn
        assert!(s.draw(&shuffle).is_err());
        assert_eq!(who(&s), before);
        // Random: the starts change, every army's team stays its own
        s.options.insert("TeamSpawn".into(), json!("random"));
        let rev = s.rev;
        assert!(s.draw(&shuffle).is_ok());
        assert!(s.rev > rev);
        assert_eq!((s.slots[0].user, s.slots[3].user, s.slots[4].kind, s.slots[4].team, s.slots[1].kind), (Some(9), Some(7), Kind::Ai, 2, Kind::Open));
        let before = who(&s);
        assert!(s.draw(&json!({ "arrange": [[1, 4, 2], [4, 1, 1]] })).is_err(), "Random keeps the teams");
        assert_eq!(who(&s), before);
        // Balanced: two teams of equal size, 1 and 2
        s.options.insert("TeamSpawn".into(), json!("balanced_reveal"));
        assert!(s.draw(&json!({ "arrange": [[1, 1, 1], [3, 3, 1], [4, 4, 2], [5, 5, 2]] })).is_ok());
        assert_eq!(s.slots.iter().filter(|x| x.team == 1 && matches!(x.kind, Kind::Player | Kind::Ai)).count(), 2);
        let before = who(&s);
        for bad in [json!({ "arrange": [[1, 1, 1], [3, 3, 1], [4, 4, 1], [5, 5, 2]] }), json!({ "arrange": [[1, 1, 3], [3, 3, 3], [4, 4, 2], [5, 5, 2]] }),
                    json!({ "arrange": [[1, 3, 1], [3, 3, 1]] }), json!({ "map": "SCMP_001", "spots": 4, "place": [] }), json!({ "nothing": 1 })] {
            assert!(s.draw(&bad).is_err(), "{}", bad);
            assert_eq!(who(&s), before, "a refused draw changes nothing: {}", bad);
        }
        // the map drawn too (LobbyRandomMap): every army once, to the new map's starts; the rest open
        s.options.insert("LobbyRandomMap".into(), json!("official"));
        let armies: Vec<u32> = s.slots.iter().filter(|x| matches!(x.kind, Kind::Player | Kind::Ai)).map(|x| x.spot).collect();
        assert_eq!(armies.len(), 4);
        let place = |to: [u32; 4], teams: [u32; 4]| json!({ "map": "SCMP_003", "spots": 4, "place": (0..4).map(|k| json!([to[k], armies[k], teams[k]])).collect::<Vec<_>>() });
        assert!(s.draw(&json!({ "map": "SCMP_003", "spots": 3, "place": [] })).is_err(), "too few starts");
        assert!(s.draw(&place([1, 1, 2, 3], [1, 1, 2, 2])).is_err(), "one army to a start");
        assert!(s.draw(&place([1, 2, 3, 4], [1, 1, 1, 2])).is_err(), "balanced: equal teams");
        assert!(s.draw(&place([4, 3, 2, 1], [1, 2, 1, 2])).is_ok());
        assert_eq!((s.map.as_str(), s.slots.len()), ("SCMP_003", 4));
        assert!(s.slots.iter().all(|x| matches!(x.kind, Kind::Player | Kind::Ai)));
        assert!(s.slot_of(7).is_some() && s.slot_of(8).is_some() && s.slot_of(9).is_some());
        // a fixed game with a drawn map keeps the teams; no map drawn: a map is refused
        s.options.insert("TeamSpawn".into(), json!("fixed"));
        let teams: Vec<u32> = s.slots.iter().map(|x| x.team).collect();
        let armies: Vec<u32> = s.slots.iter().map(|x| x.spot).collect();
        let keep = json!({ "map": "SCMP_009", "spots": 6, "place": (0..4).map(|k| json!([armies[k], armies[k], teams[k]])).collect::<Vec<_>>() });
        assert!(s.draw(&json!({ "map": "SCMP_009", "spots": 6, "place": (0..4).map(|k| json!([armies[k], armies[k], 3])).collect::<Vec<_>>() })).is_err());
        assert!(s.draw(&keep).is_ok());
        assert_eq!((s.slots.len(), s.slots[4].kind), (6, Kind::Open));
        s.options.insert("LobbyRandomMap".into(), json!("off"));
        assert!(s.draw(&keep).is_err());
        assert!(s.draw(&shuffle).is_err(), "Fixed and no map drawn: nothing to draw");
    }
}
