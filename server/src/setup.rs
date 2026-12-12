// A launcher lobby's setup (step 6 task E; requested: the multiplayer lobby in the launcher, not in the
// game, working as the Skirmish page does). The server holds it; every member's launcher shows it as its Skirmish
// page shows a battle, and the host's game is started with it once every player is Ready.
//   map, its start positions (one slot each), the game options, the sim mods, and each slot: a player (a member of
//   the lobby), an AI, open or closed, with its faction (0 random, 1-4), team (0 free for all, 1-4) and colour (1-20,
//   the original game's ten and Reforged's ten, as the launcher lists them; 10 from server 0.3.1, 19 before 2026-12-01,
//   a longer list). Members without a slot watch: the observers.
// Changes come by field, not as a whole setup, so that two at once (the host picks a map while a player picks a
// faction) don't undo each other. The host's: the map, options, mods, the slots' kinds and AIs, any slot's team, two
// slots swapped. A player's own: an open start, observer, their faction, team and colour. `rev` counts the changes:
// the host's Launch names the one it saw, so that a change at the same moment isn't launched unseen.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const MAX_SPOTS: usize = 16;
pub const COLORS: u32 = 20;
pub const FACTIONS: u32 = 4;
pub const TEAMS: u32 = 4;
/// The launcher's order for new armies' colours (launcher/ui/app.js DEFAULT_COLORS), then the rest.
pub const DEFAULT_COLORS: [u32; 10] = [3, 1, 2, 4, 10, 9, 5, 8, 6, 7];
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
        s.add_member(host, 0);
        Ok(s)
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
        DEFAULT_COLORS.iter().copied().chain(1..=COLORS).find(|c| !self.color_taken(*c, None)).unwrap_or(1)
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
            let order = || DEFAULT_COLORS.iter().copied().chain(1..=COLORS);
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
        match self.slots.iter_mut().find(|s| s.kind == Kind::Open) {
            Some(s) => {
                s.kind = Kind::Player;
                s.user = Some(user);
                s.faction = faction.min(FACTIONS);
                s.color = color;
            }
            None => self.observers.push(user),
        }
        self.unique_colors();
        self.rev += 1;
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
            if !v.is_null() {
                option_value(v)?;
            }
            // (2026-12-10) An online game never has cheats: the launcher's Cheats option is the Skirmish page's alone
            // (its data.js CheatsEnabled, skirmishOnly, which no lobby sends), so only a hand-made request could set it;
            // the engine would otherwise start every player's game with the cheat tools on.
            if k == "CheatsEnabled" && !v.is_null() && v.as_str() != Some("false") {
                return Err("Cheats are for Skirmish games only.".into());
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

    /// The host's change, one of:
    ///   { "map": folder, "spots": n }                          another map (its starts: players beyond them watch)
    ///   { "options": { key: value | null } }                    game options set (null: back to the default)
    ///   { "mods": [ { uid, info } ] }                           the sim mods
    ///   { "slot": n, "kind": "open"|"closed"|"ai", "ai": key, "faction": f, "team": t, "color": c }
    ///       a start set: its kind (a player there goes to the observers), an AI's kind, faction and colour, any
    ///       start's team
    ///   { "swap": [a, b] }                                      two starts' armies swapped
    pub fn host_change(&mut self, op: &Value) -> Result<(), String> {
        if self.is_resume() {
            return Err("A resumed game keeps its save's map, options and armies: only who sits where changes.".into());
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
        assert!(s.host_change(&json!({ "options": { "CheatsEnabled": "true" } })).is_err(), "no cheats online");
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
}
