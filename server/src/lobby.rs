// The lobbies, kept in memory while their players are in them. A host makes one, open (in the lobby list) or locked
// (joined only with its code). Each member has a relay ticket: the key its launcher's packets carry through the relay
// (relay.rs), so the relay knows whose they are. Every change is an event, numbered per lobby; the launchers ask for
// the events after the last one they saw (a long poll that also tells the server they are still there).
// Two kinds of lobby (task E, 2026-11-30):
//   mode 1, the game's own lobby (launchers 0.3.x): the server only connects the players; slots, options and chat
//     are in the lobby screen inside the game.
//   mode 2, the launcher's lobby: the server holds the setup (setup.rs), each member's Ready and game build, and the
//     chat. The host's Launch starts every member's game with it; a game that finds a problem before the battle
//     cancels the start, and everyone is back in the lobby.
// A launcher of one kind can't join a lobby of the other: it is told to update.
use crate::auto::{self, Auto};
use crate::bridge;
use crate::db::{random_code, User};
use crate::launchlog::{self, LaunchEnd, LaunchLog, Reach};
use crate::mission;
use crate::remote::{self, GameRelay, PingInfo, RelayPolicy};
use crate::setup::{Kind, Setup};
use rand::Rng;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// A member not heard from for this long has left (its launcher asks for events every 25 s at most).
pub const MEMBER_TIMEOUT: Duration = Duration::from_secs(60);
pub const MAX_PLAYERS: u32 = 16;
pub const CODE_LEN: usize = 6;
pub const MODE_GAME: u32 = 1;
pub const MODE_LAUNCHER: u32 = 2;
const CHAT_LEN: usize = 300;
/// (U1) A kick's reason at most, and how long a member sent away is told why when their launcher asks
pub const KICK_REASON_LEN: usize = 120;
const KICK_KEPT: Duration = Duration::from_secs(300);

pub struct Member {
    pub user: User,
    pub ticket: [u8; 16],
    pub last_seen: Instant,
    /// Where its relay packets come from (its launcher's relay socket, as the server sees it), once it has bound.
    pub relay_addr: Option<SocketAddr>,
    /// Its game build (its launcher's releases/play/VERSION.json), and whether it has pressed Ready (mode 2).
    pub version: String,
    pub ready: bool,
    /// Its chat lines lately, for a limit.
    pub said: Vec<Instant>,
    /// (server 0.5.0) Its trips to the relay in ms and its PC's speed (a score its launcher measures), for the lobby
    pub ping: Option<u32>,
    pub cpu: Option<u32>,
    /// (TODO 340) It watches the mission's briefing now (its launcher says so: stats.briefing)
    pub briefing: bool,
    /// (server 0.7.9) What its launcher says this PC lacks for the lobby: the map and the sim mods (by name), and how it
    /// is getting them ("vault", "host", or not at all); shown to everyone, so the lobby says WHO is missing what
    pub need: Option<Need>,
    /// (0.9.8, auto.rs ready_by) When it came in, whether its launcher has ever said a "need", and when it last had all again
    pub joined: Instant,
    pub says_need: bool,
    pub had_at: Option<Instant>,
    /// (server 0.8.2) Its launcher's version, as its launcher says it with its ping and PC speed ({ "stats": { "launcher" } },
    /// once after it enters a lobby; "" from an older launcher)
    pub launcher: String,
    /// (server 0.9.0) Whether its launcher speaks the sealed relay format (stats.relay_proto, remote.rs PROTO) and its trips
    /// (ms) to each remote relay (stats.relay_pings), measured by its launcher; its trip to the main relay is `ping`
    pub relay_proto: u64,
    pub relay_pings: HashMap<String, u32>,
    /// (relay3) its launcher said the main relay does not answer it (stats.main_relay "unreachable"); a later ping clears it
    pub main_unreachable: bool,
    /// (0.9.6) When its launcher's packets last came to the main relay: any, and a game packet; and when a leg last brought a
    /// game packet of its from the remote relay (a split game: src/bridge.rs)
    pub relay_at: Option<Instant>,
    pub data_at_main: Option<Instant>,
    /// ... since when its game packets have come there without a pause, when it was last sent one from there, and whether it
    /// seems to hear nothing from the remote relay (relay.rs way)
    pub data_since: Option<Instant>,
    pub answered_at_main: Option<Instant>,
    pub deaf: bool,
    pub heard_by_leg: Option<Instant>,
}

/// What a member lacks (from its launcher's { "need": { map, mods, how, pct } }); all of it bounded
#[derive(Clone, Debug, PartialEq)]
pub struct Need {
    pub map: bool,
    pub mods: Vec<String>,
    pub how: String,
    pub pct: Option<u8>,
}

impl Need {
    /// The part a launcher sent, made safe: at most 8 mod names of 60 characters, "how" one of a few words, no control
    /// characters; None when nothing is lacking
    pub fn from_op(v: &Value) -> Option<Need> {
        let clean = |s: &str, n: usize| s.chars().filter(|c| !c.is_control()).take(n).collect::<String>().trim().to_string();
        let map = v.get("map").and_then(Value::as_bool).unwrap_or(false);
        let mods: Vec<String> = v.get("mods").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(|s| clean(s, 60)).filter(|s| !s.is_empty()).take(8).collect()).unwrap_or_default();
        if !map && mods.is_empty() {
            return None;
        }
        let how = match v.get("how").and_then(Value::as_str) {
            Some("vault") => "vault",
            Some("host") => "host",
            // (0.9.8: a generated map: this PC makes it, or could not)
            Some("make") => "make",
            Some("failed") => "failed",
            _ => "",
        }
        .to_string();
        let pct = v.get("pct").and_then(Value::as_u64).map(|p| p.min(100) as u8);
        Some(Need { map, mods, how, pct })
    }

    pub fn json(&self) -> Value {
        let mut v = json!({ "map": self.map, "mods": self.mods, "how": self.how });
        if let Some(p) = self.pct {
            v["pct"] = json!(p);
        }
        v
    }
}

impl Member {
    fn ping_info(&self) -> PingInfo {
        PingInfo { capable: self.relay_proto >= remote::PROTO, main: self.ping, relays: self.relay_pings.clone(), main_unreachable: self.main_unreachable }
    }

    fn new(user: User, ticket: [u8; 16], version: String) -> Member {
        Member { user, ticket, last_seen: Instant::now(), relay_addr: None, version, ready: false, said: Vec::new(), ping: None, cpu: None, briefing: false, need: None, joined: Instant::now(), says_need: false, had_at: None, launcher: String::new(), relay_proto: 0, relay_pings: HashMap::new(), main_unreachable: false, relay_at: None, data_at_main: None, data_since: None, answered_at_main: None, deaf: false, heard_by_leg: None }
    }
}

#[derive(Clone, serde::Serialize)]
pub struct Event {
    pub seq: u64,
    pub kind: String,
    pub user: Option<User>,
    /// A chat line, or why a start was cancelled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

pub struct Lobby {
    pub id: u64,
    pub name: String,
    pub host: i64,
    pub map: String,
    pub locked: bool,
    pub code: String,
    pub max_players: u32,
    pub version: String,
    pub in_game: bool,
    pub closed: bool,
    pub closed_at: Option<Instant>,
    /// This game's own id (random): the vault keeps one replay under it.
    pub game: String,
    /// Who was in it when the game started: they may put its replay in the vault.
    pub launch_members: Vec<User>,
    pub members: Vec<Member>,
    pub events: Vec<Event>,
    pub next_seq: u64,
    pub created: Instant,
    /// (0.7.1) When the host's game began the battle: the lobby list shows how long it has been played.
    pub launched_at: Option<Instant>,
    pub changed: tokio::sync::watch::Sender<u64>,
    /// MODE_GAME or MODE_LAUNCHER; the setup (MODE_LAUNCHER); the host pressed Launch and the games are starting.
    pub mode: u32,
    pub setup: Option<Setup>,
    pub starting: bool,
    /// A resumed game's saved game (task F), as the host sent it: every member's launcher fetches it before the launch.
    pub save_file: Option<std::sync::Arc<Vec<u8>>>,
    /// (server 0.5.0) A lobby the 1v1 queue made: rated, its two players matched by the server
    pub queue: bool,
    /// (server 0.5.0) The map and mods its members lack, as the host's launcher sent them: (kind, name) -> the zip
    pub files: HashMap<(String, String), std::sync::Arc<Vec<u8>>>,
    /// (server 0.8.2) The start under way (from the host's Launch): when it began, and each member's (game build, launcher
    /// version) then. None once it has ended in a line of launch-stats.log (launchlog.rs), so a start is told once.
    pub start_at: Option<Instant>,
    pub start_info: Vec<(String, String)>,
    /// (server 0.9.0) The relay this game's traffic goes through, chosen at the host's Launch (remote.rs choose), its tickets
    /// at a remote relay and its sealing keys
    pub game_relay: Option<GameRelay>,
    /// (server 0.9.4) The relay its game would take if it began now (None: the main one): what the members' pings are shown to
    pub likely: Option<String>,
    /// (0.9.7) and whether it would be split between the main relay and a remote one
    pub likely_split: bool,
    /// (server 0.9.3) A lobby the server keeps, which starts by itself (auto.rs): its host is 0, nobody, until it starts
    pub auto: Option<Auto>,
}

/// (U1, 2026-12-11) The lobby option "Observers" (key LobbyObservers, the launcher's data.js; a lobby's own, never in the
/// game's options): "none" lets nobody watch the battle, anything else (the default) lets them.
pub fn observers_allowed(s: &Setup) -> bool {
    s.options.get("LobbyObservers").and_then(Value::as_str) != Some("none")
}

/// (0.9.9, TODO 300) The first launcher that shows a lobby's cheats and starts its game with them. An older one drops the
/// option: its game would play without cheats, and part from the others.
pub const CHEATS_LAUNCHER: (u32, u32, u32) = (0, 23, 22);

/// Whether a launcher of that version (as it says it: "0.23.22") knows a lobby's cheats; one that has not said it: no
pub fn knows_cheats(launcher: &str) -> bool {
    launcher_is(launcher, CHEATS_LAUNCHER)
}

/// Whether a launcher's version, as it says it, is `least` or newer; one that has not said it: no
pub fn launcher_is(launcher: &str, least: (u32, u32, u32)) -> bool {
    let mut parts = launcher.split('.').map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten(), parts.next().flatten(), parts.next()) {
        (Some(a), Some(b), Some(c), None) => (a, b, c) >= least,
        _ => false,
    }
}

impl Lobby {
    fn push(&mut self, kind: &str, user: Option<User>) {
        self.push_text(kind, user, None);
    }

    pub fn push_text(&mut self, kind: &str, user: Option<User>, text: Option<String>) {
        self.next_seq += 1;
        self.events.push(Event { seq: self.next_seq, kind: kind.to_string(), user, text });
        if self.events.len() > 500 {
            self.events.drain(..250);
        }
        let _ = self.changed.send(self.next_seq);
    }

    pub fn host_name(&self) -> String {
        self.members.iter().find(|m| m.user.id == self.host).map(|m| m.user.name.clone()).unwrap_or_default()
    }

    /// What the lobby list shows of it.
    /// (0.7.1, additions a launcher before 0.17 ignores: "age" seconds since it was made, "armies" its players and AIs in
    /// starts, "ais", "open" starts free, "watching" members without a start, "playing_for" seconds since the battle
    /// began and "game" its id (the live list's key), while one is under way)
    pub fn summary(&self) -> Value {
        let map = self.setup.as_ref().map(|s| s.map.clone()).unwrap_or_else(|| self.map.clone());
        let max = self.setup.as_ref().map(|s| s.slots.len() as u32).unwrap_or(self.max_players);
        let mut v = json!({
            "id": self.id, "name": self.name, "host": self.host_name(), "map": map, "players": self.members.len(),
            "max_players": max, "version": self.version, "in_game": self.in_game || self.starting, "locked": self.locked,
            "mode": self.mode, "resume": self.setup.as_ref().map_or(false, |s| s.is_resume()), "mods": self.setup.as_ref().map_or(0, |s| s.mods.len()),
            "queue": self.queue,
            // (0.9.9: always there, true or false; a launcher offers the option only where it is)
            "cheats": self.setup.as_ref().map_or(false, |s| s.cheats()),
            // (0.9.9, TODO 265: a campaign mission's lobby, mission.rs)
            "campaign": self.campaign(),
            "age": self.created.elapsed().as_secs(),
        });
        if let Some(s) = &self.setup {
            let count = |k: Kind| s.slots.iter().filter(|x| x.kind == k).count();
            v["armies"] = json!(s.armies());
            v["ais"] = json!(count(Kind::Ai));
            // (a resumed game's empty seat is free too: anyone may take it)
            v["open"] = json!(if s.is_resume() { s.slots.iter().filter(|x| x.kind == Kind::Player && x.user.is_none()).count() } else { count(Kind::Open) });
            v["watching"] = json!(s.observers.len());
            if s.campaign() {
                v["difficulty"] = s.options.get("Difficulty").cloned().unwrap_or(Value::Null);
                // (TODO 340: an army each or one together, and the unit limit. That they are said at all tells a launcher that
                // this server lets the host choose them)
                v["army_each"] = json!(s.army_each());
                v["units"] = json!(s.mission_units());
            }
        }
        if self.auto.is_some() {
            v["auto"] = json!(true);
        }
        if self.in_game {
            v["playing_for"] = json!(self.launched_at.map_or(0, |t| t.elapsed().as_secs()));
            v["game"] = json!(self.game);
        }
        v
    }

    /// (0.9.9, TODO 265) Whether it is a campaign mission's lobby (mission.rs)
    pub fn campaign(&self) -> bool {
        self.setup.as_ref().map_or(false, |s| s.campaign())
    }

    /// What its mission asks of everybody's launcher and game; None: no mission's lobby
    fn mission_needs(&self) -> Option<mission::Needs> {
        self.setup.as_ref().filter(|s| s.campaign()).map(|s| s.needs())
    }

    /// The players in starts (their accounts): the list's average rating is theirs.
    pub fn seated(&self) -> Vec<i64> {
        self.setup.as_ref().map(|s| s.slots.iter().filter(|x| x.kind == Kind::Player).filter_map(|x| x.user).collect()).unwrap_or_default()
    }

    /// (0.7.1) What a player looking at the lobby list sees of one open lobby before joining it: the list's part, and each
    /// start as the lobby holds it (who, faction, team, colour; a player by name, an AI by its key), who watches, the
    /// game options and the mods by name. Not its code or anyone's ticket. The API adds each player's rating.
    pub fn view(&self) -> Value {
        let mut v = self.summary();
        let name_of = |id: i64| self.members.iter().find(|m| m.user.id == id).map(|m| m.user.name.clone());
        v["host_id"] = json!(self.host);
        if let Some(s) = &self.setup {
            v["slots"] = json!(s
                .slots
                .iter()
                .map(|x| {
                    let mut o = json!({ "spot": x.spot, "kind": x.kind, "faction": x.faction, "team": x.team, "color": x.color });
                    if x.kind == Kind::Player {
                        o["user"] = json!(x.user);
                        o["name"] = json!(x.user.and_then(name_of).unwrap_or_else(|| x.seat_name.clone()));
                    }
                    if x.kind == Kind::Ai {
                        o["ai"] = json!(x.ai);
                    }
                    o
                })
                .collect::<Vec<_>>());
            v["observers"] = json!(s.observers.iter().filter_map(|u| name_of(*u)).collect::<Vec<_>>());
            v["options"] = json!(s.options);
            v["mods"] = json!(s
                .mods
                .iter()
                .map(|m| {
                    let info = m.get("info").cloned().unwrap_or(Value::Null);
                    json!({ "uid": m.get("uid").cloned().unwrap_or(Value::Null), "name": info.get("name").cloned().unwrap_or(Value::Null),
                            "version": info.get("version").cloned().unwrap_or(Value::Null) })
                })
                .collect::<Vec<_>>());
        }
        v
    }

    /// What its members see: the list's part, its code, and everyone in it (with the setup, each one's Ready and
    /// game build, in a launcher's lobby).
    pub fn detail(&self) -> Value {
        let mut v = self.summary();
        v["code"] = json!(self.code);
        v["game"] = json!(self.game);
        v["host_id"] = json!(self.host);
        // (server 0.7.9: a launcher sends { "need": ... } only to a server that says it takes it; an older one would read it as a change of place)
        v["need_ok"] = json!(true);
        // (0.9.4: "ping" is the trip to the relay the game goes through, or would now; before, always to the main one, which showed
        // 200 ms to players whose game then ran over a relay beside them. "relay": which one that is)
        let relay = self.game_relay.as_ref().map_or(self.likely.as_ref(), |g| g.remote.as_ref());
        v["relay"] = json!(relay.map_or("main", String::as_str));
        // (0.9.7: the game goes over both relays, joined, or would now: the launcher's lobby says so)
        v["relay_split"] = json!(self.game_relay.as_ref().map_or(self.likely_split, |g| g.split.is_some()));
        v["members"] = json!(self.members.iter().map(|m| {
            // (0.9.6: in a split game, the relay of that member's side)
            let relay = relay.filter(|_| !self.game_relay.as_ref().map_or(false, |g| g.on_main_side(m.user.id)));
            let ping = relay.map_or(m.ping, |r| m.relay_pings.get(r).copied());
            let mut o = json!({"id": m.user.id, "name": m.user.name, "version": m.version,
                "ready": m.ready || m.user.id == self.host, "ping": ping, "cpu": m.cpu});
            if let Some(n) = &m.need {
                o["need"] = n.json();
            }
            // (TODO 51: a launcher that said its ping but not the sealed format, before 0.23.7: with it in the game no remote
            // relay can be used, for anybody. The lobby names it before the start.)
            if m.relay_proto < remote::PROTO && (m.ping.is_some() || m.cpu.is_some()) {
                o["old_launcher"] = json!(true);
            }
            // (0.9.9: with cheats on, whose launcher keeps the game from starting: launch_problems)
            if self.setup.as_ref().map_or(false, |s| s.cheats()) && !knows_cheats(&m.launcher) {
                o["cheats_old"] = json!(true);
            }
            // (and in a mission's lobby: whose launcher, whose game)
            if let Some(needs) = self.mission_needs() {
                if !needs.launcher(&m.launcher) {
                    o["campaign_old"] = json!(true);
                }
                if !needs.game(&m.version) {
                    o["build_old"] = json!(true);
                }
            }
            if m.briefing {
                o["briefing"] = json!(true);
            }
            o
        }).collect::<Vec<_>>());
        v["files"] = json!(self.files.keys().map(|(k, n)| json!({ "kind": k, "name": n })).collect::<Vec<_>>());
        v["seq"] = json!(self.next_seq);
        if self.auto.is_some() {
            v["auto"] = auto::json(self);
        }
        if let Some(s) = &self.setup {
            v["setup"] = json!(s);
            v["starting"] = json!(self.starting);
            if s.is_resume() {
                v["save_ready"] = json!(self.save_file.is_some());
            }
        }
        v
    }

    fn member_mut(&mut self, user_id: i64) -> Option<&mut Member> {
        self.members.iter_mut().find(|m| m.user.id == user_id)
    }

    fn unready_all(&mut self) {
        for m in &mut self.members {
            m.ready = false;
        }
    }

    // What stops the host's Launch now, in a sentence each (empty: nothing)
    pub fn launch_problems(&self) -> Vec<String> {
        let Some(s) = &self.setup else { return vec!["This lobby's setup is in the game.".into()] };
        let mut out = if s.campaign() { mission::problems(self, s) } else { Vec::new() };
        if s.armies() < 2 && !s.campaign() {
            out.push("A battle needs two armies at least: add a player or an AI.".to_string());
        }
        if s.is_resume() && self.save_file.is_none() {
            out.push("The saved game hasn't reached the server yet: wait a moment.".to_string());
        }
        for m in &self.members {
            if m.user.id != self.host && !m.ready {
                out.push(format!("{} isn't Ready.", m.user.name));
            }
            if m.user.id != self.host && !self.version.is_empty() && m.version != self.version && self.mission_needs().map_or(true, |n| n.game(&m.version)) {
                out.push(format!("{} has game version {}, the host {}: both need the same.", m.user.name, if m.version.is_empty() { "unknown" } else { &m.version }, self.version));
            }
            // (U1, 2026-12-11) the host's "Observers: not allowed": nobody may watch, the host neither
            if !observers_allowed(s) && s.observers.contains(&m.user.id) {
                out.push(format!("{} is watching, and this game allows no observers.", m.user.name));
            }
            // (0.9.9) everyone, the host and who watches too: each plays the whole game on their own PC
            if s.cheats() && !knows_cheats(&m.launcher) {
                let has = if m.launcher.is_empty() { "of an unknown version".to_string() } else { m.launcher.clone() };
                let (a, b, c) = CHEATS_LAUNCHER;
                out.push(format!("Cheats are on, and {}'s launcher is {}: it needs {}.{}.{} or newer.", m.user.name, has, a, b, c));
            }
        }
        out
    }

    pub fn member(&self, user_id: i64) -> Option<&Member> {
        self.members.iter().find(|m| m.user.id == user_id)
    }

    /// (0.8.2) The start under way ends: its line for launch-stats.log, once (None when no start was under way or its
    /// line was made already)
    fn end_start(&mut self, class: &'static str, archives: Vec<String>, more: u32) -> Option<LaunchEnd> {
        let at = self.start_at.take()?;
        let games = launchlog::distinct(self.start_info.iter().map(|(g, _)| g.as_str()));
        let launchers = launchlog::distinct(self.start_info.iter().map(|(_, l)| l.as_str()));
        Some(LaunchEnd { class, archives, more, games, launchers, players: self.launch_members.len(), secs: at.elapsed().as_secs(), closed: None })
    }
}

#[derive(Default)]
pub struct Lobbies {
    next_id: u64,
    pub map: HashMap<u64, Lobby>,
    /// relay ticket -> (lobby, member)
    pub tickets: HashMap<[u8; 16], (u64, i64)>,
    /// (U1, 2026-12-11) (lobby, member) the host sent away lately -> the host's reason (maybe none) and when: the next
    /// time that member's launcher asks for the lobby's events it is told why (api.rs events). Kept 5 minutes.
    pub kicked: HashMap<(u64, i64), (String, Instant)>,
    /// (0.8.2) Where the ends of starts are written (launchlog.rs)
    pub launch_log: LaunchLog,
    /// (0.9.0) Which remote relays are on and up now (refreshed every few seconds from remote.rs), for the choice at a Launch
    pub policy: RelayPolicy,
    /// (0.9.6) The split games' sockets to the remote relays (bridge.rs keeps them as the lobbies say)
    pub legs: std::sync::Arc<bridge::Legs>,
}

pub struct NewLobby {
    pub name: String,
    pub map: String,
    pub locked: bool,
    pub max_players: u32,
    pub version: String,
    /// MODE_LAUNCHER: with the host's Skirmish setup to start from (setup.rs Setup::new) and their faction; or a saved
    /// online game to resume (Setup::resumed, checked before).
    pub mode: u32,
    pub setup: Option<Value>,
    pub faction: u32,
    pub resume: Option<Value>,
}

impl Lobbies {
    /// The lobby a user is in, if any.
    pub fn lobby_of(&self, user_id: i64) -> Option<u64> {
        self.map.values().find(|l| !l.closed && l.member(user_id).is_some()).map(|l| l.id)
    }

    fn new_ticket(&mut self, lobby: u64, user: i64) -> [u8; 16] {
        loop {
            let t: [u8; 16] = rand::thread_rng().gen();
            if !self.tickets.contains_key(&t) {
                self.tickets.insert(t, (lobby, user));
                return t;
            }
        }
    }

    fn unique_code(&self) -> String {
        loop {
            let code = random_code(CODE_LEN);
            if !self.map.values().any(|l| !l.closed && l.code == code) {
                return code;
            }
        }
    }

    /// A new lobby with `host` in it (who first leaves any other).
    pub fn create(&mut self, host: User, new: NewLobby) -> (u64, [u8; 16]) {
        self.leave_any(host.id);
        self.next_id += 1;
        let id = self.next_id;
        let code = self.unique_code();
        let ticket = self.new_ticket(id, host.id);
        let (changed, _) = tokio::sync::watch::channel(0);
        let max_players = new.max_players.clamp(2, MAX_PLAYERS);
        let mode = if new.mode == MODE_LAUNCHER { MODE_LAUNCHER } else { MODE_GAME };
        let setup = (mode == MODE_LAUNCHER).then(|| match new.resume.as_ref().and_then(|r| Setup::resumed(host.id, r).ok()) {
            Some(s) => s,
            None => Setup::new(&new.map, max_players, host.id, new.faction, new.setup.as_ref()),
        });
        let mut lobby = Lobby {
            id,
            name: new.name,
            host: host.id,
            map: new.map,
            locked: new.locked,
            code,
            max_players,
            version: new.version.clone(),
            in_game: false,
            closed: false,
            closed_at: None,
            game: crate::db::hex(&rand::thread_rng().gen::<[u8; 8]>()),
            launch_members: Vec::new(),
            members: vec![Member::new(host.clone(), ticket, new.version)],
            events: Vec::new(),
            next_seq: 0,
            created: Instant::now(),
            launched_at: None,
            changed,
            mode,
            setup,
            starting: false,
            save_file: None,
            queue: false,
            files: HashMap::new(),
            start_at: None,
            start_info: Vec::new(),
            game_relay: None,
            likely: None,
            likely_split: false,
            auto: None,
        };
        lobby.push("joined", Some(host));
        self.map.insert(id, lobby);
        (id, ticket)
    }

    /// (0.9.9, TODO 265) A new lobby for a campaign mission (mission.rs), `host` leading. Err: why not.
    pub fn create_mission(&mut self, host: User, new: NewLobby) -> Result<(u64, [u8; 16]), String> {
        let setup = Setup::mission(&new.map, new.max_players, host.id, new.faction, new.setup.as_ref())?;
        let (id, ticket) = self.create(host, NewLobby { mode: MODE_LAUNCHER, setup: None, resume: None, ..new });
        self.map.get_mut(&id).unwrap().setup = Some(setup);
        Ok((id, ticket))
    }

    /// (0.9.3) A lobby of the server's own, empty and without a host (auto.rs).
    pub fn create_auto(&mut self, new: NewLobby, key: &str) -> u64 {
        let (id, ticket) = self.create(auto::nobody(), new);
        self.tickets.remove(&ticket);
        let l = self.map.get_mut(&id).unwrap();
        l.members.clear();
        l.events.clear();
        if let Some(s) = &mut l.setup {
            s.remove_member(0);
        }
        let teams = l.setup.as_ref().map(|s| s.slots.iter().map(|x| x.team).collect()).unwrap_or_default();
        l.auto = Some(Auto { key: key.to_string(), teams, ..Default::default() });
        id
    }

    /// The lobby to join: by its code (any lobby), or by its id (open ones only). Err: why not, for the player.
    pub fn find(&self, id: Option<u64>, code: Option<&str>) -> Result<u64, String> {
        let found = match (id, code) {
            (_, Some(code)) => {
                let code = code.trim().to_ascii_uppercase();
                self.map.values().find(|l| !l.closed && l.code == code).ok_or("No lobby has that code. Check it with the host.")?
            }
            (Some(id), None) => {
                let l = self.map.get(&id).filter(|l| !l.closed).ok_or("That lobby has closed.")?;
                if l.locked {
                    return Err("That lobby is locked: it needs its code.".into());
                }
                l
            }
            (None, None) => return Err("Pick a lobby, or give its code.".into()),
        };
        Ok(found.id)
    }

    /// `user` into lobby `id`, from a launcher of `client`'s kind (MODE_GAME or MODE_LAUNCHER) with game build
    /// `version`, and the faction it starts with in a launcher's lobby. Ok: its relay ticket. Err: why not.
    pub fn join(&mut self, id: u64, user: User, client: u32, version: &str, faction: u32) -> Result<[u8; 16], String> {
        if let Some(l) = self.map.get(&id) {
            if let Some(m) = l.member(user.id) {
                return Ok(m.ticket);  // (already in: the same ticket)
            }
            if l.closed {
                return Err("That lobby has closed.".into());
            }
            if l.in_game || l.starting {
                return Err("That game has started already.".into());
            }
            if l.mode == MODE_LAUNCHER && client != MODE_LAUNCHER {
                return Err("That lobby is set up in the launcher, which yours is too old for: update your launcher (the Continue button), then join.".into());
            }
            if l.mode != MODE_LAUNCHER && client == MODE_LAUNCHER {
                return Err("That lobby was opened by an older launcher: its host needs to update theirs.".into());
            }
            // (a launcher's lobby: armies up to the map's starts, the rest watch, up to 16 in all)
            let full = if l.mode == MODE_LAUNCHER { l.members.len() as u32 >= MAX_PLAYERS } else { l.members.len() as u32 >= l.max_players };
            if full {
                return Err("That lobby is full.".into());
            }
            // (0.9.9) a mission has no watchers: who joins has a place in it
            if let Some(s) = l.setup.as_ref().filter(|s| s.campaign()) {
                s.mission_takes(user.id)?;
            }
            // (0.9.3) a lobby of the server's: one game version in it, the first player's; not one its players voted out
            if l.auto.is_some() {
                if !l.members.is_empty() && !l.version.is_empty() && l.version != version {
                    return Err(format!("The players in that lobby have game version {}, yours is {}: both need the same.", l.version, if version.is_empty() { "unknown" } else { version }));
                }
                if self.kicked_from(id, user.id).as_deref() == Some(auto::VOTED_OUT) {
                    return Err("The players there voted you out: try again in a few minutes.".into());
                }
            }
        } else {
            return Err("That lobby has closed.".into());
        }
        self.leave_any(user.id);
        self.kicked.remove(&(id, user.id));
        let ticket = self.new_ticket(id, user.id);
        let l = self.map.get_mut(&id).unwrap();
        if l.auto.is_some() && l.members.is_empty() {
            l.version = version.to_string();
        }
        l.members.push(Member::new(user.clone(), ticket, version.to_string()));
        if let Some(s) = &mut l.setup {
            if let Some(a) = &l.auto {
                s.add_member_evenly(user.id, faction);
                s.teams_by_start(&a.teams);
            } else {
                s.add_member(user.id, faction);
            }
        }
        l.push("joined", Some(user));
        Ok(ticket)
    }

    /// `user` out of lobby `id`. Before the game starts, the host leaving closes it. Once the game runs it stays for
    /// the players still in it (the relay carries their game on), and closes with the last of them. A player who
    /// leaves while the games start (a launcher's lobby) cancels the start.
    pub fn leave(&mut self, id: u64, user_id: i64) {
        self.leave_saying(id, user_id, "left", false);
    }

    /// (0.9.6) How many of a lobby's members have been heard at the main relay since its start began, and its legs
    fn reach(&self, id: u64) -> Reach {
        let Some(l) = self.map.get(&id) else { return Reach::default() };
        let Some(at) = l.start_at else { return Reach::default() };
        let (legs, legs_bound) = self.legs.count(id);
        let since = |f: fn(&Member) -> Option<Instant>| l.members.iter().filter(|m| f(m).map_or(false, |t| t >= at)).count();
        Reach { members: l.members.len(), at_main: since(|m| m.relay_at), sent: since(|m| m.data_at_main), legs, legs_bound }
    }

    /// (0.8.2) `lost`: its launcher went silent (sweep), not a leaving: the line of a start it cancels says "timeout"
    fn leave_saying(&mut self, id: u64, user_id: i64, kind: &str, lost: bool) {
        let reach = self.reach(id);
        let Some(l) = self.map.get_mut(&id) else { return };
        let Some(at) = l.members.iter().position(|m| m.user.id == user_id) else { return };
        let m = l.members.remove(at);
        self.tickets.remove(&m.ticket);
        if !l.in_game {
            if let Some(s) = &mut l.setup {
                s.remove_member(user_id);
            }
        }
        let name = m.user.name.clone();
        l.push(kind, Some(m.user));
        let mut ended = None;
        auto::left(l, user_id);
        if let Some(a) = l.auto.as_mut().filter(|_| m.need.as_ref().map_or(false, |n| n.how == "failed")) {
            a.doubted = true;
        }
        let own = l.auto.is_some() && !l.in_game;  // (0.9.3: the server's own lobby stays, whoever leaves it)
        if own && l.members.is_empty() {
            // (2026-12-28, a player: two empty lobbies still said "Build ui-100" three updates later, and every newer launcher warned
            // before joining. An empty one has no version: the next player brings theirs, see join)
            l.version.clear();
        }
        if l.starting && !l.in_game && (user_id != l.host || own) {
            if own {
                l.host = 0;
            }
            l.game_relay = None;  // (0.9.6: of every lobby; before, one with a host went on showing the relay of the start that ended)
            l.starting = false;
            l.unready_all();
            l.push_text("cancelled", None, Some(format!("{} left, so the game didn't start.", name)));
            ended = l.end_start(if lost { "timeout" } else { "player left" }, Vec::new(), 0);
        }
        let closes = !own && ((user_id == l.host && !l.in_game) || l.members.is_empty());
        if let Some(e) = ended {
            self.launch_log.write(&e);
            self.launch_log.write_reach(id, &e, reach);
        }
        self.legs.look();
        if closes {
            self.close_with(id, reach);
        }
    }

    // The lobby `id` as `user` may change it: a member's, a launcher's lobby, not started
    fn open_setup(&mut self, id: u64, user_id: i64) -> Result<&mut Lobby, String> {
        let l = self.map.get_mut(&id).filter(|l| !l.closed).ok_or("That lobby has closed.")?;
        if l.member(user_id).is_none() {
            return Err("You aren't in that lobby.".into());
        }
        if l.setup.is_none() {
            return Err("This lobby is set up in the game.".into());
        }
        if l.starting || l.in_game {
            return Err("The game is starting: wait for it.".into());
        }
        Ok(l)
    }

    /// The host's change to the setup (setup.rs host_change). Everyone else is un-Ready: they see the new setup.
    pub fn host_change(&mut self, id: u64, user_id: i64, op: &Value) -> Result<(), String> {
        let l = self.open_setup(id, user_id)?;
        if l.host != user_id {
            return Err("Only the host changes that.".into());
        }
        // (0.9.9, TODO 300) a lobby the server made has no cheats: the 1v1 queue's is rated, and nobody hosts one that
        // starts by itself
        if (l.queue || l.auto.is_some()) && op.pointer("/options/CheatsEnabled").map_or(false, |v| v.as_str() != Some("false") && !v.is_null()) {
            return Err("This lobby can't have cheats.".into());
        }
        l.setup.as_mut().unwrap().host_change(op)?;
        l.unready_all();
        l.push("setup", None);
        Ok(())
    }

    /// A member's change to their own place (setup.rs member_change), or { "ready": bool }. A change of place makes
    /// them un-Ready.
    pub fn member_change(&mut self, id: u64, user_id: i64, op: &Value) -> Result<(), String> {
        // (server 0.5.0: a member's ping and PC speed, at any time; the first of them told to the lobby)
        if let Some(stats) = op.get("stats") {
            let l = self.map.get_mut(&id).filter(|l| !l.closed).ok_or("That lobby has closed.")?;
            let m = l.member_mut(user_id).ok_or("You aren't in that lobby.")?;
            let first = m.ping.is_none() && m.cpu.is_none();
            m.ping = stats.get("ping").and_then(Value::as_u64).map(|x| x.min(10_000) as u32).or(m.ping);
            m.cpu = stats.get("cpu").and_then(Value::as_u64).map(|x| x.min(1_000_000) as u32).or(m.cpu);
            if let Some(v) = stats.get("launcher").and_then(Value::as_str) {
                m.launcher = launchlog::word(v);
            }
            // (0.9.0) the sealed relay format and the trips to the remote relays; a launcher before it sends neither
            if let Some(p) = stats.get("relay_proto").and_then(Value::as_u64) {
                m.relay_proto = p;
            }
            if let Some(p) = stats.get("relay_pings") {
                m.relay_pings = remote::clean_pings(p);
            }
            // (relay3) none of its pings to the main relay came back: a network that blocks it (the choice then takes a remote
            // relay that every member reaches); a ping that came back says the opposite
            if stats.get("main_relay").and_then(Value::as_str) == Some("unreachable") {
                m.main_unreachable = true;
                m.ping = None;
            } else if stats.get("ping").and_then(Value::as_u64).is_some() {
                m.main_unreachable = false;
            }
            // (TODO 340) told to the lobby when it changes
            let briefing = stats.get("briefing").and_then(Value::as_bool).unwrap_or(m.briefing);
            let news = briefing != m.briefing;
            m.briefing = briefing;
            if first || news {
                let user = m.user.clone();
                l.push("stats", Some(user));
            }
            self.look_relay(id);
            return Ok(());
        }
        // (server 0.7.9: what this member lacks, at any time; told to the lobby when it changes)
        if let Some(need) = op.get("need") {
            let l = self.map.get_mut(&id).filter(|l| !l.closed).ok_or("That lobby has closed.")?;
            let m = l.member_mut(user_id).ok_or("You aren't in that lobby.")?;
            let now = Need::from_op(need);
            m.says_need = true;
            if m.need != now {
                if now.is_none() {
                    m.had_at = Some(Instant::now());
                }
                m.need = now;
                let user = m.user.clone();
                l.push("need", Some(user));
            }
            return Ok(());
        }
        let l = self.open_setup(id, user_id)?;
        if let Some(ready) = op.get("ready").and_then(Value::as_bool) {
            let m = l.member_mut(user_id).unwrap();
            if m.ready != ready {
                m.ready = ready;
                let user = m.user.clone();
                l.push(if ready { "ready" } else { "unready" }, Some(user));
            }
            return Ok(());
        }
        if l.auto.is_some() && op.get("team").is_some() {
            return Err("The teams are set in this lobby: take a start of the other team.".into());
        }
        l.setup.as_mut().unwrap().member_change(user_id, op)?;
        if let Some(a) = &l.auto {
            l.setup.as_mut().unwrap().teams_by_start(&a.teams);
        }
        let m = l.member_mut(user_id).unwrap();
        m.ready = false;
        let user = m.user.clone();
        l.push("setup", Some(user));
        Ok(())
    }

    /// A chat line from a member: 300 characters at most, 5 in 10 seconds.
    pub fn chat(&mut self, id: u64, user_id: i64, text: &str) -> Result<(), String> {
        let l = self.map.get_mut(&id).filter(|l| !l.closed).ok_or("That lobby has closed.")?;
        let text: String = text.chars().filter(|c| !c.is_control()).take(CHAT_LEN).collect::<String>().trim().to_string();
        if text.is_empty() {
            return Ok(());
        }
        let m = l.member_mut(user_id).ok_or("You aren't in that lobby.")?;
        let now = Instant::now();
        m.said.retain(|t| now.duration_since(*t) < Duration::from_secs(10));
        if m.said.len() >= 5 {
            return Err("Slow down a little.".into());
        }
        m.said.push(now);
        let user = m.user.clone();
        l.push_text("chat", Some(user), Some(text));
        Ok(())
    }

    /// The host's Launch: the setup it saw (`rev`) is the one now, every other member Ready with the host's game
    /// build, two armies at least. Then the lobby leaves the list and every member's launcher starts its game.
    pub fn launch(&mut self, id: u64, user_id: i64, rev: u64) -> Result<(), String> {
        let l = self.open_setup(id, user_id)?;
        if l.host != user_id {
            return Err("Only the host launches the game.".into());
        }
        if l.setup.as_ref().unwrap().rev != rev {
            return Err("The setup changed just now: look at it again, then launch.".into());
        }
        let problems = l.launch_problems();
        if !problems.is_empty() {
            return Err(problems.join(" "));
        }
        self.begin(id);
        Ok(())
    }

    /// (0.9.3) The server's own lobby starts (auto.rs beat): one of its players has the host's part from here on.
    pub fn begin_auto(&mut self, id: u64) {
        // (0.9.6) the host by the relay this game takes (begin chooses it the same way)
        let Some((relays, _)) = self.decide(id) else { return };
        let Some(l) = self.map.get_mut(&id).filter(|l| !l.closed && !l.starting && !l.in_game) else { return };
        let Some(host) = auto::pick_host(l, &relays) else { return };
        l.host = host;
        if let Some(a) = &mut l.auto {
            *a = Auto { key: std::mem::take(&mut a.key), teams: std::mem::take(&mut a.teams), generate: a.generate.take(), map_at: a.map_at, ..Default::default() };
        }
        println!("sc64-server: lobby {} starts by itself, {} players", id, l.members.len());
        self.begin(id);
    }

    /// (0.9.3) A member sent away by the lobby itself (not Ready in time, or voted out), told why.
    pub fn send_away(&mut self, id: u64, user_id: i64, why: &str, now: Instant) {
        if self.map.get(&id).map_or(true, |l| l.closed || l.member(user_id).is_none()) {
            return;
        }
        self.kicked.insert((id, user_id), (why.to_string(), now));
        self.leave_saying(id, user_id, "kicked", false);
    }

    /// (0.9.3) A member's vote in a lobby of the server's (auto.rs vote).
    pub fn vote(&mut self, id: u64, user_id: i64, op: &Value) -> Result<(), String> {
        let l = self.open_setup(id, user_id)?;
        if let Some(out) = auto::vote(l, user_id, op)? {
            self.send_away(id, out, auto::VOTED_OUT, Instant::now());
        }
        Ok(())
    }

    /// (0.9.4) The relay a lobby's game would take if it began now, from the members who have said their pings (one alone: as if
    /// it played another like itself); told to the members when it changes
    fn look_relay(&mut self, id: u64) {
        let Some(l) = self.map.get_mut(&id).filter(|l| !l.closed && !l.starting && !l.in_game) else { return };
        let mut infos: Vec<PingInfo> = l.members.iter().filter(|m| m.ping.is_some() || m.main_unreachable || !m.relay_pings.is_empty()).map(Member::ping_info).collect();
        if infos.len() == 1 {
            infos.push(infos[0].clone());
        }
        let (now, split) = match remote::choose_split(&self.policy, &infos, Instant::now(), bridge::MAX_LEGS).choice {
            remote::Choice::Remote(r) => (Some(r), false),
            remote::Choice::Split { .. } => (None, true),
            remote::Choice::Main => (None, false),
        };
        if l.likely != now || l.likely_split != split {
            (l.likely, l.likely_split) = (now, split);
            l.push("stats", None);
        }
    }

    // (0.9.6) The relay for a game of lobby `id` that begins now, and for a split one the remote relay's address
    fn decide(&self, id: u64) -> Option<(remote::Decision, Option<std::net::SocketAddrV4>)> {
        let infos: Vec<PingInfo> = self.map.get(&id)?.members.iter().map(Member::ping_info).collect();
        // legs still free, over all games
        let room = bridge::MAX_LEGS.saturating_sub(bridge::reserved(self));
        let decision = remote::choose_split(&self.policy, &infos, Instant::now(), room);
        let addr = match &decision.choice {
            remote::Choice::Split { relay, .. } => self.policy.relays.iter().find(|r| &r.id == relay).and_then(|r| r.addr.parse().ok()),
            _ => None,
        };
        if addr.is_none() && matches!(decision.choice, remote::Choice::Split { .. }) {
            return Some((remote::choose(&self.policy, &infos, Instant::now()), None));  // (an address relays.json does not let in)
        }
        Some((decision, addr))
    }

    // The start itself: the relay chosen, and every member's launcher told
    fn begin(&mut self, id: u64) {
        let Some((decision, addr)) = self.decide(id) else { return };
        let Some(l) = self.map.get_mut(&id) else { return };
        l.starting = true;
        l.launch_members = l.members.iter().map(|m| m.user.clone()).collect();
        l.start_at = Some(Instant::now());
        l.start_info = l.members.iter().map(|m| (m.version.clone(), m.launcher.clone())).collect();
        // (0.9.0) the relay for this game and its keys: before the launch event, so that the launchers find them when they ask
        let users: Vec<i64> = l.members.iter().map(|m| m.user.id).collect();
        l.game_relay = Some(GameRelay::begin(&decision, &users, addr));
        // (relay3) and how many members said they cannot reach it (no names in the log)
        let unreached = if decision.unreached.is_empty() { String::new() } else { format!("; {} member(s) cannot reach it", decision.unreached.len()) };
        let which = match &decision.choice {
            remote::Choice::Main => "main".to_string(),
            remote::Choice::Remote(r) => r.clone(),
            remote::Choice::Split { relay, main_side } => format!("main + {} (split: {} on main, {} on {})", relay, main_side.len(), users.len() - main_side.len(), relay),
        };
        // (0.9.6) and who measured a way to which relay, as counts: which side forced the choice
        let mut pinged = format!("; pings: main {}/{}", l.members.iter().filter(|m| m.ping.is_some() && !m.main_unreachable).count(), users.len());
        for r in &self.policy.relays {
            pinged += &format!(", {} {}/{}", r.id, l.members.iter().filter(|m| m.relay_pings.contains_key(&r.id)).count(), users.len());
        }
        println!("sc64-server: lobby {} relay: {}{} ({}{}{})", id, which, if decision.sealed { ", sealed" } else { ", plain" }, decision.why, unreached, pinged);
        l.push("launch", None);
        self.legs.look();
    }

    /// (U3, 2026-12-11) The host's draw, the first half of a Launch whose starts (the spawn value) or map (LobbyRandomMap)
    /// are drawn: the host's launcher draws them from the setup it saw (`rev`) and sends them (setup.rs draw); the host
    /// then launches with the setup they make. Only the host, only when nothing else stops the launch, and members stay
    /// Ready: they agreed to the draw with the option. Told to the members as "drawn".
    pub fn draw(&mut self, id: u64, user_id: i64, rev: u64, op: &Value) -> Result<(), String> {
        let l = self.open_setup(id, user_id)?;
        if l.host != user_id {
            return Err("Only the host draws the starts.".into());
        }
        if l.setup.as_ref().unwrap().rev != rev {
            return Err("The setup changed just now: look at it again, then launch.".into());
        }
        let problems = l.launch_problems();
        if !problems.is_empty() {
            return Err(problems.join(" "));
        }
        l.setup.as_mut().unwrap().draw(op)?;
        l.push("drawn", None);
        Ok(())
    }

    /// A start that can't go on (a member's game found a problem, as another version or a missing map): everyone is
    /// back in the lobby, un-Ready, told why.
    pub fn cancel(&mut self, id: u64, user_id: i64, why: &str, closed: Option<launchlog::GameClosed>) -> Result<(), String> {
        let reach = self.reach(id);
        let l = self.map.get_mut(&id).filter(|l| !l.closed).ok_or("That lobby has closed.")?;
        let who = l.member(user_id).map(|m| m.user.clone()).ok_or("You aren't in that lobby.")?;
        if !l.starting || l.in_game {
            return Ok(());
        }
        l.starting = false;
        l.game_relay = None;
        if l.auto.is_some() {
            l.host = 0;
        }
        if let Some(a) = &mut l.auto {
            a.doubted = true;  // (0.9.8: a generated map whose game did not start is not kept for the next players)
        }
        l.unready_all();
        let why: String = why.chars().filter(|c| !c.is_control()).take(CHAT_LEN).collect();
        // (0.8.2) the reason's class and the archives it names go to launch-stats.log; its text (it names players) does not
        let (class, archives, more) = launchlog::classify(&why);
        let mut ended = l.end_start(class, archives, more);
        if let Some(e) = &mut ended {
            e.closed = closed.filter(|_| class == "game closed");
        }
        l.push_text("cancelled", Some(who), Some(if why.trim().is_empty() { "The game couldn't start.".into() } else { why }));
        if let Some(e) = ended {
            self.launch_log.write(&e);
            self.launch_log.write_reach(id, &e, reach);
        }
        self.legs.look();
        Ok(())
    }

    /// The host sends a member away, with a reason or none (U1, 2026-12-11: told to that member alone, api.rs events;
    /// 120 characters at most, the cuss filter's already).
    pub fn kick(&mut self, id: u64, host_id: i64, user_id: i64, reason: &str) -> Result<(), String> {
        let l = self.map.get(&id).filter(|l| !l.closed).ok_or("That lobby has closed.")?;
        if l.host != host_id {
            return Err("Only the host does that.".into());
        }
        if user_id == host_id || l.member(user_id).is_none() {
            return Err("No such player here.".into());
        }
        if l.starting || l.in_game {
            return Err("The game is starting: wait for it.".into());
        }
        let reason: String = reason.chars().filter(|c| !c.is_control()).take(KICK_REASON_LEN).collect::<String>().trim().to_string();
        self.kicked.insert((id, user_id), (reason, Instant::now()));
        self.leave_saying(id, user_id, "kicked", false);
        Ok(())
    }

    /// (U1) Whether `user_id` was sent away from lobby `id` lately, and the host's reason (empty: none given).
    pub fn kicked_from(&self, id: u64, user_id: i64) -> Option<String> {
        self.kicked.get(&(id, user_id)).map(|(r, _)| r.clone())
    }

    fn leave_any(&mut self, user_id: i64) {
        if let Some(id) = self.lobby_of(user_id) {
            self.leave(id, user_id);
        }
    }

    pub fn close(&mut self, id: u64) {
        self.close_with(id, self.reach(id));
    }

    // (`reach`: as it was before the host's leaving that closes it)
    fn close_with(&mut self, id: u64, reach: Reach) {
        let Some(l) = self.map.get_mut(&id) else { return };
        if l.closed {
            return;
        }
        l.closed = true;
        l.closed_at = Some(Instant::now());
        for m in l.members.drain(..) {
            self.tickets.remove(&m.ticket);
        }
        l.push("closed", None);
        // (0.8.2) closed while the games were starting
        let ended = l.end_start("lobby closed", Vec::new(), 0);
        if let Some(e) = ended {
            self.launch_log.write(&e);
            self.launch_log.write_reach(id, &e, reach);
        }
        self.legs.look();
    }

    /// The host's game started the battle: the lobby leaves the list, and nobody more may join.
    pub fn launched(&mut self, id: u64) {
        let mut ended = None;
        if let Some(l) = self.map.get_mut(&id) {
            if !l.in_game {
                // (0.8.2) the start's line, with the players who began it (the members now may be fewer)
                ended = l.end_start("ok", Vec::new(), 0);
                l.in_game = true;
                l.launched_at = Some(Instant::now());
                l.starting = false;
                l.launch_members = l.members.iter().map(|m| m.user.clone()).collect();
                l.push("launched", None);
            }
        }
        if let Some(e) = ended {
            self.launch_log.write(&e);
        }
    }


    /// A member was heard from.
    pub fn seen(&mut self, id: u64, user_id: i64) {
        if let Some(m) = self.map.get_mut(&id).and_then(|l| l.members.iter_mut().find(|m| m.user.id == user_id)) {
            m.last_seen = Instant::now();
        }
    }

    /// Members not heard from leave; closed lobbies go once their last events could have been read.
    pub fn sweep(&mut self) {
        let now = Instant::now();
        let mut gone = Vec::new();
        for l in self.map.values() {
            for m in &l.members {
                if now.duration_since(m.last_seen) > MEMBER_TIMEOUT {
                    gone.push((l.id, m.user.id));
                }
            }
        }
        for (id, user) in gone {
            self.leave_saying(id, user, "left", true);
        }
        // (0.9.4) who came and went, and a relay that came up or went down, may change the relay a game would take
        for id in self.map.keys().copied().collect::<Vec<_>>() {
            self.look_relay(id);
        }
        // (0.8.2) a start still going after launchlog::START_TIMEOUT is counted once, as a timeout, and left to go on
        let slow: Vec<u64> = self.map.values().filter(|l| l.starting && !l.in_game && l.start_at.map_or(false, |t| now.duration_since(t) > launchlog::START_TIMEOUT)).map(|l| l.id).collect();
        for id in slow {
            let reach = self.reach(id);
            if let Some(e) = self.map.get_mut(&id).and_then(|l| l.end_start("timeout", Vec::new(), 0)) {
                self.launch_log.write(&e);
                self.launch_log.write_reach(id, &e, reach);
            }
        }
        self.kicked.retain(|_, (_, at)| now.duration_since(*at) < KICK_KEPT);
        // (a closed lobby is kept a minute, so that its players' launchers hear it closed)
        self.map.retain(|_, l| l.closed_at.map_or(true, |t| now.duration_since(t) < Duration::from_secs(60)));
    }

    /// The lobby list: open lobbies, newest first (games under way too, marked, but never locked ones).
    pub fn list(&self) -> Vec<Value> {
        self.list_seated().into_iter().map(|(v, _)| v).collect()
    }

    /// (0.7.1) The list, each with the players in its starts (for their average rating, read once this lock is let go)
    pub fn list_seated(&self) -> Vec<(Value, Vec<i64>)> {
        let mut v: Vec<&Lobby> = self.map.values().filter(|l| !l.closed && !l.locked).collect();
        v.sort_by(|a, b| b.id.cmp(&a.id));
        v.iter().map(|l| (l.summary(), l.seated())).collect()
    }

    /// (0.7.1) One lobby as the list's details pane shows it (Lobby::view), and the players in its starts: an open one,
    /// or a locked one to its own members. Err: why not.
    pub fn view_of(&self, id: u64, user_id: i64) -> Result<(Value, Vec<i64>), String> {
        match self.map.get(&id) {
            Some(l) if !l.closed && (!l.locked || l.member(user_id).is_some()) => Ok((l.view(), l.seated())),
            _ => Err("That game is no longer open.".into()),
        }
    }

    /// (0.5.0) The battles under way that `user_id` was in when they began and has left since: they may come back.
    pub fn rejoinable(&self, user_id: i64) -> Vec<Value> {
        self.map
            .values()
            .filter(|l| !l.closed && l.in_game && l.launch_members.iter().any(|u| u.id == user_id) && l.member(user_id).is_none())
            .map(|l| {
                let mut s = l.summary();
                s["game"] = json!(l.game);
                s["rejoin"] = json!(true);
                s
            })
            .collect()
    }

    /// (0.5.0) `user` back into the battle under way in lobby `id`, which they were in when it began: a member again
    /// with a new relay ticket (the same one when they are still a member), and every member told ("rejoin"), whose
    /// launchers then connect their games to them. Ok: (the ticket, the game's id). Err: why not.
    pub fn rejoin(&mut self, id: u64, user: User, version: &str, relay_proto: u64, launcher: &str) -> Result<([u8; 16], String), String> {
        let Some(l) = self.map.get(&id) else { return Err("That battle has ended.".into()) };
        if l.closed || !l.in_game {
            return Err("That battle isn't under way any more.".into());
        }
        if !l.launch_members.iter().any(|u| u.id == user.id) {
            return Err("You weren't in that battle when it began.".into());
        }
        // (0.9.0) a game whose traffic is sealed can be rejoined only by a launcher that speaks the sealed format
        if l.game_relay.as_ref().map_or(false, |g| g.sealed) && relay_proto < remote::PROTO {
            return Err("This battle's traffic is sealed, which your launcher is too old for: update your launcher (the Continue button), then come back.".into());
        }
        // (0.9.9) and one with cheats only by a launcher that tells its game so
        if l.setup.as_ref().map_or(false, |s| s.cheats()) && !knows_cheats(launcher) {
            return Err("This battle has cheats on, which your launcher is too old for: update your launcher (the Continue button), then come back.".into());
        }
        if l.mission_needs().map_or(false, |n| !n.launcher(launcher)) {
            return Err(mission::OLD_LAUNCHER.into());
        }
        let game = l.game.clone();
        let ticket = match l.member(user.id) {
            Some(m) => m.ticket,
            None => {
                if let Some(other) = self.lobby_of(user.id) {
                    if other != id {
                        self.leave(other, user.id);
                    }
                }
                let t = self.new_ticket(id, user.id);
                let l = self.map.get_mut(&id).unwrap();
                l.members.push(Member::new(user.clone(), t, version.to_string()));
                t
            }
        };
        let l = self.map.get_mut(&id).unwrap();
        // (0.9.0) new keys for every pair with the one who comes back; the others fetch them when they hear "rejoin"
        if let Some(g) = l.game_relay.as_mut() {
            g.rekey(user.id);
        }
        l.push("rejoin", Some(user));
        self.legs.look();
        Ok((ticket, game))
    }

    /// (0.5.0) Whether `user_id` was in the battle `game` (under way, or just ended) when it began.
    pub fn was_in_game(&self, game: &str, user_id: i64) -> bool {
        self.map.values().any(|l| l.game == game && l.launch_members.iter().any(|u| u.id == user_id))
    }
}

#[cfg(test)]
mod cheats_tests {
    use super::*;

    fn user(id: i64) -> User {
        User { id, name: format!("P{}", id) }
    }

    fn lobby(ls: &mut Lobbies, setup: Option<Value>, resume: Option<Value>) -> u64 {
        ls.create(user(1), NewLobby { name: "t".into(), map: "SCMP_009".into(), locked: false, max_players: 2, version: "ui-110".into(), mode: MODE_LAUNCHER, setup, faction: 1, resume }).0
    }

    fn on(v: &str) -> Value {
        json!({ "options": { "CheatsEnabled": v } })
    }

    fn problems(ls: &Lobbies, id: u64) -> String {
        ls.map[&id].launch_problems().join(" ")
    }

    #[test]
    fn versions() {
        for (v, knows) in [("0.23.22", true), ("0.23.23", true), ("0.24.0", true), ("1.0.0", true), ("0.23.21", false), ("0.9.99", false), ("", false), ("?", false), ("0.23", false), ("0.23.22.1", false), ("0.23.x", false)] {
            assert_eq!(knows_cheats(v), knows, "{}", v);
        }
    }

    #[test]
    fn the_host_switches_cheats_on_for_all_to_see() {
        let mut ls = Lobbies::default();
        // (a host's setup that has them already begins without them all the same)
        let id = lobby(&mut ls, Some(json!({ "options": { "CheatsEnabled": "true", "UnitCap": "500" }, "slots": [{ "kind": "human" }, { "kind": "open" }] })), None);
        assert_eq!(ls.map[&id].setup.as_ref().unwrap().options.get("UnitCap"), Some(&json!("500")));
        assert_eq!((ls.map[&id].summary()["cheats"].clone(), ls.map[&id].detail()["cheats"].clone()), (json!(false), json!(false)));
        ls.join(id, user(2), MODE_LAUNCHER, "ui-110", 1).unwrap();
        ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        assert_eq!(problems(&ls, id), "", "no cheats: no launcher is too old");
        assert!(ls.host_change(id, 2, &on("true")).is_err(), "a member may not");
        assert!(ls.member_change(id, 2, &on("true")).is_err() && !ls.map[&id].setup.as_ref().unwrap().cheats());
        assert!(ls.map[&id].member(2).unwrap().ready);

        ls.host_change(id, 1, &on("true")).unwrap();
        for v in [ls.map[&id].summary(), ls.map[&id].detail(), ls.map[&id].view()] {
            assert_eq!(v["cheats"], json!(true));
        }
        assert!(!ls.map[&id].member(2).unwrap().ready, "everyone un-Ready");
        ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        // both launchers unknown, then one of them old, then none
        assert!(ls.map[&id].detail()["members"].as_array().unwrap().iter().all(|m| m["cheats_old"] == json!(true)));
        let said = problems(&ls, id);
        assert!(said.contains("P1's launcher is of an unknown version") && said.contains("P2's launcher is of an unknown version"), "{}", said);
        ls.member_change(id, 1, &json!({ "stats": { "launcher": "0.23.22" } })).unwrap();
        ls.member_change(id, 2, &json!({ "stats": { "launcher": "0.23.21" } })).unwrap();
        assert_eq!(problems(&ls, id), "Cheats are on, and P2's launcher is 0.23.21: it needs 0.23.22 or newer.");
        let rev = ls.map[&id].setup.as_ref().unwrap().rev;
        assert!(ls.launch(id, 1, rev).is_err());
        ls.member_change(id, 2, &json!({ "stats": { "launcher": "0.23.22" } })).unwrap();
        assert_eq!(problems(&ls, id), "");
        assert!(ls.map[&id].detail()["members"].as_array().unwrap().iter().all(|m| m["cheats_old"].is_null()));

        // off again: un-Ready again
        ls.host_change(id, 1, &on("false")).unwrap();
        assert!(!ls.map[&id].member(2).unwrap().ready && ls.map[&id].detail()["cheats"] == json!(false));

        // launched with them: nothing changes any more, and a player comes back only with a launcher that knows them
        ls.host_change(id, 1, &on("true")).unwrap();
        ls.member_change(id, 2, &json!({ "ready": true })).unwrap();
        let rev = ls.map[&id].setup.as_ref().unwrap().rev;
        ls.launch(id, 1, rev).unwrap();
        assert!(ls.host_change(id, 1, &on("false")).is_err());
        ls.launched(id);
        ls.leave(id, 2);
        assert!(ls.rejoin(id, user(2), "ui-110", 1, "").unwrap_err().contains("cheats"));
        assert!(ls.rejoin(id, user(2), "ui-110", 1, "0.23.21").is_err());
        assert!(ls.rejoin(id, user(2), "ui-110", 1, "0.23.22").is_ok());
    }

    #[test]
    fn not_in_a_lobby_the_server_made() {
        let mut ls = Lobbies::default();
        let id = lobby(&mut ls, None, None);
        ls.map.get_mut(&id).unwrap().queue = true;
        assert!(ls.host_change(id, 1, &on("true")).is_err(), "the 1v1 queue's");
        assert!(ls.host_change(id, 1, &on("false")).is_ok());
        ls.map.get_mut(&id).unwrap().queue = false;
        ls.map.get_mut(&id).unwrap().auto = Some(Auto::default());
        assert!(ls.host_change(id, 1, &on("true")).is_err(), "one that starts by itself, even for who has its host's part");
        // ... whose own list cannot ask for them either
        let auto = ls.create_auto(NewLobby { name: "a".into(), map: "SCMP_009".into(), locked: false, max_players: 2, version: String::new(), mode: MODE_LAUNCHER, setup: Some(on("true")), faction: 0, resume: None }, "a");
        assert!(!ls.map[&auto].setup.as_ref().unwrap().cheats());
    }

    // A saved game that was played with cheats goes on with them, and its lobby says so; the host cannot change that
    #[test]
    fn a_resumed_game_keeps_its_own() {
        let mut ls = Lobbies::default();
        let save = |c: &str| json!({ "map": "SCMP_009", "options": { "CheatsEnabled": c }, "seats": [{ "spot": 1, "kind": "player", "user": 1, "name": "P1" }, { "spot": 2, "kind": "ai", "ai": "rush" }] });
        let id = lobby(&mut ls, None, Some(save("true")));
        assert_eq!(ls.map[&id].summary()["cheats"], json!(true));
        assert!(ls.host_change(id, 1, &on("false")).is_err());
        assert!(problems(&ls, id).contains("P1's launcher"), "an old launcher is named here too");
        let id = lobby(&mut ls, None, Some(save("false")));
        assert_eq!(ls.map[&id].summary()["cheats"], json!(false));
        assert!(ls.host_change(id, 1, &on("true")).is_err());
    }
}

#[cfg(test)]
mod launch_end_tests {
    use super::*;

    fn lobby_starting() -> (Lobbies, u64) {
        let mut ls = Lobbies::default();
        let u = |id: i64, name: &str| User { id, name: name.into() };
        let new = NewLobby { name: "t".into(), map: "SCMP_009".into(), locked: false, max_players: 2, version: "ui-75".into(), mode: MODE_LAUNCHER, setup: None, faction: 1, resume: None };
        let (id, _) = ls.create(u(1, "Host"), new);
        ls.join(id, u(2, "Guest"), MODE_LAUNCHER, "ui-75", 2).unwrap();
        let l = ls.map.get_mut(&id).unwrap();
        l.starting = true;
        l.start_at = Some(Instant::now());
        l.start_info = vec![("ui-75".into(), "0.23.2".into()), ("ui-75".into(), "".into())];
        l.launch_members = l.members.iter().map(|m| m.user.clone()).collect();
        (ls, id)
    }

    #[test]
    fn a_start_that_goes_on_too_long_is_counted_once_as_a_timeout() {
        let (mut ls, id) = lobby_starting();
        ls.sweep();
        assert!(ls.launch_log.recent.is_empty());
        ls.map.get_mut(&id).unwrap().start_at = Some(Instant::now() - launchlog::START_TIMEOUT - Duration::from_secs(1));
        ls.sweep();
        ls.sweep();
        assert_eq!(ls.launch_log.recent.len(), 1, "{:?}", ls.launch_log.recent);
        assert!(ls.launch_log.recent[0].contains(" class=timeout game=ui-75 launcher=0.23.2,? players=2 secs=301"), "{}", ls.launch_log.recent[0]);
        // the start was left to go on: its end later is not counted again
        ls.launched(id);
        assert_eq!(ls.launch_log.recent.len(), 1);
    }

    #[test]
    fn a_launcher_gone_silent_during_a_start_is_a_timeout_not_a_leaving() {
        let (mut ls, id) = lobby_starting();
        ls.map.get_mut(&id).unwrap().member_mut(2).unwrap().last_seen = Instant::now() - MEMBER_TIMEOUT - Duration::from_secs(5);
        ls.sweep();
        assert_eq!(ls.launch_log.recent.len(), 1, "{:?}", ls.launch_log.recent);
        assert!(ls.launch_log.recent[0].contains(" class=timeout "), "{}", ls.launch_log.recent[0]);
        assert!(!ls.map.get(&id).unwrap().starting);
    }
}
