//! A Forged Alliance replay (.SCFAReplay): its header (what the game was: the map, the mods, the lobby's options,
//! every army's player options, the seed) and its command stream (messages `{u8 type, u16 length with the header,
//! payload}`, an Advance, type 0, closing each beat). The same layout our engine reads
//! (fork/fa-remaster/src/src/sim/replay.cpp ReadReplayHeader, command_stream.cpp).
//!
//! The header's Lua values (the engine's serialized form: 0 float, 1 string, 2 nil, 3 bool, 4 table start ... 5 table
//! end) come back as JSON: a table is an object whose keys are its keys as text (`1`, `2`, ... for a list; `list`
//! gives those in order).
use serde_json::{json, Map, Value};

#[derive(Clone, Debug, Default)]
pub struct Header {
    /// "Supreme Commander v1.50.3840"
    pub version: String,
    /// "Replay v1.9"
    pub replay_version: String,
    /// "/maps/SCMP_009/SCMP_009.scmap"
    pub map: String,
    /// The game's mods (GameMods as the launch had them): a list of tables with a uid
    pub mods: Value,
    /// The scenario info: Options (the lobby's), ScenarioFile, ...
    pub scenario: Value,
    /// The command sources: each player's name
    pub sources: Vec<String>,
    pub cheats: bool,
    /// Each army's player options (PlayerName, Faction, Team, StartSpot, Human, AIPersonality, ArmyColor, ...)
    pub armies: Vec<Value>,
    pub seed: u32,
    /// Where the command stream starts
    pub stream_offset: usize,
}

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn need(&self, n: usize) -> Result<(), String> {
        if self.p + n > self.d.len() {
            Err(format!("the replay ends at byte {} (truncated)", self.d.len()))
        } else {
            Ok(())
        }
    }
    fn cstr(&mut self) -> Result<String, String> {
        let end = self.d[self.p.min(self.d.len())..].iter().position(|&b| b == 0).ok_or_else(|| format!("no end to the text at byte {}", self.p))?;
        let s = String::from_utf8_lossy(&self.d[self.p..self.p + end]).into_owned();
        self.p += end + 1;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, String> {
        self.need(4)?;
        let v = u32::from_le_bytes([self.d[self.p], self.d[self.p + 1], self.d[self.p + 2], self.d[self.p + 3]]);
        self.p += 4;
        Ok(v)
    }
    fn u8(&mut self) -> Result<u8, String> {
        self.need(1)?;
        self.p += 1;
        Ok(self.d[self.p - 1])
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        self.need(n)?;
        self.p += n;
        Ok(&self.d[self.p - n..self.p])
    }
}

fn key_text(k: &Value) -> Option<String> {
    match k {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        }),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn value(r: &mut Reader, depth: usize) -> Result<Value, String> {
    if depth > 64 {
        return Err("a Lua table nested too deep".into());
    }
    match r.u8()? {
        0 => {
            let b = r.bytes(4)?;
            let f = f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64;
            Ok(if f.is_finite() { json!(f) } else { Value::Null })
        }
        1 => Ok(Value::String(r.cstr()?)),
        2 => Ok(Value::Null),
        3 => Ok(Value::Bool(r.u8()? != 0)),
        4 => {
            let mut m = Map::new();
            loop {
                r.need(1)?;
                if r.d[r.p] == 5 {
                    r.p += 1;
                    break;
                }
                let k = value(r, depth + 1)?;
                let v = value(r, depth + 1)?;
                if let Some(k) = key_text(&k) {
                    if !v.is_null() {
                        m.insert(k, v);
                    }
                }
            }
            Ok(Value::Object(m))
        }
        t => Err(format!("an unknown Lua value kind {} at byte {}", t, r.p - 1)),
    }
}

/// One serialized Lua value (the header's mods, scenario or an army's options).
pub fn lua_value(blob: &[u8]) -> Result<Value, String> {
    let mut r = Reader { d: blob, p: 0 };
    value(&mut r, 0)
}

/// A Lua list (an object keyed 1, 2, ...) in its order; anything else: empty.
pub fn list(v: &Value) -> Vec<Value> {
    let Some(m) = v.as_object() else { return Vec::new() };
    let mut out = Vec::new();
    for i in 1..=m.len() {
        match m.get(&i.to_string()) {
            Some(x) => out.push(x.clone()),
            None => break,
        }
    }
    out
}

/// The replay's header. Err: why it isn't one.
pub fn header(data: &[u8]) -> Result<Header, String> {
    let mut r = Reader { d: data, p: 0 };
    let mut h = Header { version: r.cstr()?, ..Default::default() };
    if !h.version.starts_with("Supreme Commander") {
        return Err("not a Forged Alliance replay".into());
    }
    r.cstr()?; // "\r\n"
    let vm = r.cstr()?; // "Replay v1.9\r\n/maps/x/x.scmap"
    let nl = vm.find("\r\n").ok_or("the replay's version line is not one")?;
    h.replay_version = vm[..nl].to_string();
    h.map = vm[nl + 2..].to_string();
    r.cstr()?; // "\r\n\x1a"
    let n = r.u32()? as usize;
    h.mods = lua_value(r.bytes(n)?)?;
    let n = r.u32()? as usize;
    h.scenario = lua_value(r.bytes(n)?)?;
    let ns = r.u8()?;
    for _ in 0..ns {
        h.sources.push(r.cstr()?);
        r.u32()?; // (the pauses that source may ask for)
    }
    h.cheats = r.u8()? != 0;
    let na = r.u8()?;
    for _ in 0..na {
        let n = r.u32()? as usize;
        h.armies.push(lua_value(r.bytes(n)?)?);
        while r.u8()? != 255 {} // (the command sources that may command it)
    }
    h.seed = r.u32()?;
    h.stream_offset = r.p;
    Ok(h)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stream {
    /// The beats recorded (each Advance's count): ten a second of game time
    pub beats: u32,
    /// The byte after the last whole message: what a player of a growing replay may take
    pub whole: usize,
    /// The messages read
    pub messages: u32,
}

/// The command stream from `from` (the header's stream_offset): its beats, and where its last whole message ends.
pub fn stream(data: &[u8], from: usize) -> Stream {
    let mut s = Stream { whole: from.min(data.len()), ..Default::default() };
    let mut p = from;
    while p + 3 <= data.len() {
        let len = (data[p + 1] as usize | (data[p + 2] as usize) << 8).max(3);
        if p + len > data.len() {
            break;
        }
        if data[p] == 0 && len >= 7 {
            s.beats += u32::from_le_bytes([data[p + 3], data[p + 4], data[p + 5], data[p + 6]]);
        }
        p += len;
        s.messages += 1;
        s.whole = p;
    }
    s
}

/// (2026-12-26) What a list says of a replay besides its name, from its header alone (the first part of the file will do):
/// { map, build, players: [...], mods: ["name", ...] }. `build`: the Reforged build it was played on ("ui-95"), "" when
/// it doesn't say (an older one, or another program's).
pub fn about(data: &[u8]) -> Result<Value, String> {
    let h = header(data)?;
    Ok(json!({
        "map": map_folder(&h.map), "build": build_of(&h.scenario),
        "players": h.armies.iter().filter(|a| a.get("Civilian").and_then(Value::as_bool) != Some(true)).map(army_summary).collect::<Vec<_>>(),
        "mods": mod_names(&h.mods),
    }))
}

/// The build the engine wrote into the replay (ReforgedBuild, sim/replay.cpp WithBuildMark): a short plain word, or "".
pub fn build_of(scenario: &Value) -> String {
    scenario.get("ReforgedBuild").and_then(Value::as_str)
        .filter(|b| b.len() <= 24 && b.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')).unwrap_or("").to_string()
}

/// The mods the game brings itself and turns on by itself: M28AI, when an army plays it. Built in, so a replay's list leaves them out: nobody
/// has to have one, or can turn it on (the launcher's window.M28 has the same uid).
const BUILT_IN: [&str; 1] = ["7b0d2c54-1f7e-4c1b-9a35-m28reforged332"];

fn mods_in(mods: &Value) -> Vec<Value> {
    list(mods).into_iter().filter(|m| !m["uid"].as_str().is_some_and(|u| BUILT_IN.contains(&u))).collect()
}

/// The names of the replay's mods, 40 at most, each cut to 60 letters.
pub fn mod_names(mods: &Value) -> Vec<String> {
    mods_in(mods).iter().filter_map(|m| m["name"].as_str()).map(|n| n.trim().chars().filter(|c| !c.is_control()).take(60).collect::<String>())
        .filter(|n| !n.is_empty()).take(40).collect()
}

fn mod_list(mods: &Value) -> Vec<Value> {
    mods_in(mods).iter().map(|m| json!({ "uid": m["uid"], "name": m["name"], "version": m["version"], "ui_only": m["ui_only"] == true, "content": m["content"] })).collect()
}

/// (TODO 245) The replay's mods, from its header alone: [{ uid, name, version, ui_only, content }]; content: the hash of the
/// mod's files, when the launcher that started the battle wrote it there.
pub fn mods_of(data: &[u8]) -> Result<Vec<Value>, String> {
    Ok(mod_list(&header(data)?.mods))
}

/// A short account of a replay for lists: { map (its folder), players: [{ name, faction, team, ai, human }], options,
/// mods: [{ uid, name, version, ui_only }], beats, minutes }.
pub fn summary(data: &[u8]) -> Result<Value, String> {
    let h = header(data)?;
    let st = stream(data, h.stream_offset);
    Ok(json!({
        "map": map_folder(&h.map), "build": build_of(&h.scenario), "players": h.armies.iter().map(army_summary).collect::<Vec<_>>(),
        "options": h.scenario.get("Options").cloned().unwrap_or(Value::Null),
        "mods": mod_list(&h.mods),
        "beats": st.beats, "minutes": (st.beats as f64 / 600.0 * 10.0).round() / 10.0,
    }))
}

fn army_summary(a: &Value) -> Value {
    let num = |k: &str| a.get(k).and_then(Value::as_f64).unwrap_or(0.0).round() as i64;
    json!({
        "name": a.get("PlayerName").and_then(Value::as_str).unwrap_or(""),
        "faction": num("Faction"), "team": num("Team"), "spot": num("StartSpot"), "color": num("PlayerColor").max(num("ArmyColor")),
        "human": a.get("Human").and_then(Value::as_bool).unwrap_or(false),
        "ai": a.get("AIPersonality").and_then(Value::as_str).unwrap_or(""),
    })
}

/// "/maps/SCMP_009/SCMP_009.scmap" -> "SCMP_009"
pub fn map_folder(map: &str) -> String {
    let parts: Vec<&str> = map.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [.., folder, file] if file.to_ascii_lowercase().ends_with(".scmap") || file.to_ascii_lowercase().ends_with(".lua") => folder.to_string(),
        [.., last] => last.to_string(),
        [] => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lua_str(s: &str) -> Vec<u8> {
        let mut v = vec![1u8];
        v.extend_from_slice(s.as_bytes());
        v.push(0);
        v
    }
    fn lua_num(f: f32) -> Vec<u8> {
        let mut v = vec![0u8];
        v.extend_from_slice(&f.to_le_bytes());
        v
    }
    fn table(pairs: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
        let mut v = vec![4u8];
        for (k, x) in pairs {
            v.extend_from_slice(k);
            v.extend_from_slice(x);
        }
        v.push(5);
        v
    }

    /// A replay as our engine writes one: two armies, three beats, then half a message (a growing file's end)
    pub fn sample() -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(b"Supreme Commander v1.50.3840\0\r\n\0Replay v1.9\r\n/maps/SCMP_009/SCMP_009.scmap\0\r\n\x1a\0");
        let mods = table(&[(lua_num(1.0), table(&[(lua_str("uid"), lua_str("a-mod")), (lua_str("name"), lua_str("A mod"))]))]);
        d.extend_from_slice(&(mods.len() as u32).to_le_bytes());
        d.extend_from_slice(&mods);
        let scen = table(&[(lua_str("Options"), table(&[(lua_str("UnitCap"), lua_str("1000"))]))]);
        d.extend_from_slice(&(scen.len() as u32).to_le_bytes());
        d.extend_from_slice(&scen);
        d.push(2);
        for s in ["Alice", "Bob"] {
            d.extend_from_slice(s.as_bytes());
            d.push(0);
            d.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        d.push(0); // cheats
        d.push(2);
        for (i, name) in ["Alice", "Bob"].iter().enumerate() {
            let a = table(&[(lua_str("PlayerName"), lua_str(name)), (lua_str("Faction"), lua_num(i as f32 + 1.0)), (lua_str("Team"), lua_num(1.0)),
                            (lua_str("Human"), vec![3, 1])]);
            d.extend_from_slice(&(a.len() as u32).to_le_bytes());
            d.extend_from_slice(&a);
            d.push(i as u8);
            d.push(255);
        }
        d.extend_from_slice(&1234u32.to_le_bytes());
        for _ in 0..3 {
            d.extend_from_slice(&[22, 3, 0]); // (a message with no payload)
            d.extend_from_slice(&[0, 7, 0, 1, 0, 0, 0]); // Advance(1)
        }
        d.extend_from_slice(&[22, 9, 0, 1]); // (half of one)
        d
    }

    #[test]
    fn a_built_in_mod_is_no_mod_of_the_list() {
        let m = json!({ "1": { "uid": "a-mod", "name": "A mod" }, "2": { "uid": BUILT_IN[0], "name": "M28AI" }, "3": { "uid": "fnewm028-1", "name": "M28AI" } });
        assert_eq!(mod_names(&m), ["A mod", "M28AI"]); // (a player's own copy stays: whoever watches needs it)
        assert_eq!(mod_list(&m).iter().map(|x| x["uid"].as_str().unwrap()).collect::<Vec<_>>(), ["a-mod", "fnewm028-1"]);
    }

    #[test]
    fn reads_a_replay() {
        let d = sample();
        let h = header(&d).unwrap();
        assert_eq!(h.map, "/maps/SCMP_009/SCMP_009.scmap");
        assert_eq!(h.sources, vec!["Alice", "Bob"]);
        assert_eq!(h.armies.len(), 2);
        assert_eq!(h.armies[1]["PlayerName"], "Bob");
        assert_eq!(h.armies[1]["Faction"], 2.0);
        assert_eq!(h.seed, 1234);
        assert_eq!(list(&h.mods)[0]["uid"], "a-mod");
        assert_eq!(h.scenario["Options"]["UnitCap"], "1000");
        let st = stream(&d, h.stream_offset);
        assert_eq!(st.beats, 3);
        assert_eq!(st.messages, 6);
        assert_eq!(st.whole, d.len() - 4, "the half message is left out");
        let s = summary(&d).unwrap();
        assert_eq!(s["map"], "SCMP_009");
        assert_eq!(s["players"][0]["name"], "Alice");
        assert_eq!(s["players"][0]["human"], true);
        let a = about(&d).unwrap();
        assert_eq!((&a["mods"], &a["build"], &a["map"]), (&json!(["A mod"]), &json!(""), &json!("SCMP_009")));
        assert_eq!(build_of(&json!({ "ReforgedBuild": "ui-95" })), "ui-95");
        assert_eq!(build_of(&json!({ "ReforgedBuild": "<b>x" })), "");
    }

    #[test]
    fn not_a_replay() {
        assert!(header(b"PK\x03\x04 a zip").is_err());
        assert!(header(&sample()[..40]).is_err());
        assert_eq!(map_folder("/maps/X1MP_001/X1MP_001_scenario.lua"), "X1MP_001");
    }
}
