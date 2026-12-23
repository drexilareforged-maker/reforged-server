// Server 0.8.2 (gamecode4): how online starts end. Each start of a launcher's lobby (the host's Launch) ends in one
// anonymous line of <data>/launch-stats.log (and the journal): ok, or the class of the reason (code, player left, lobby
// closed, ...), the archives a "game code" refusal names, the game builds and launcher versions in it. The admin reads the
// counts (GET /api/v1/admin/launch-stats, `sc64-server launch-stats`). End to end on this PC (plain HTTP on 127.0.0.1).
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

struct Server {
    base: String,
    data: PathBuf,
}

fn start(name: &str) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-server-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let (tx, rx) = std::sync::mpsc::channel();
    let d = data.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let cfg = sc64_server::Config { data: d, http: "127.0.0.1:0".parse().unwrap(), relay: "127.0.0.1:0".parse().unwrap(), plain: true, live_delay: None };
            let r = sc64_server::start(cfg).await.unwrap();
            tx.send(r.http).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let http = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    Server { base: format!("http://{}", http), data }
}

fn call(method: &str, url: &str, token: Option<&str>, body: Option<Value>) -> (u16, Value) {
    let mut r = ureq::request(method, url);
    if let Some(t) = token {
        r = r.set("Authorization", &format!("Bearer {}", t));
    }
    let res = match body {
        Some(b) => r.send_json(b),
        None => r.call(),
    };
    match res {
        Ok(resp) => (resp.status(), resp.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("{} {}: {}", method, url, e),
    }
}

fn lines(s: &Server) -> Vec<String> {
    std::fs::read_to_string(s.data.join("launch-stats.log")).unwrap_or_default().lines().map(String::from).collect()
}

/// A 1v1 lobby of the launcher, launched by the host (not yet launched into the battle): its id
fn launch(s: &Server, host: &str, guest: &str, host_build: &str, guest_build: &str, host_launcher: &str, guest_launcher: &str) -> u64 {
    let api = |p: &str| format!("{}{}", s.base, p);
    let (st, made) = call("POST", &api("/api/v1/lobbies"), Some(host), Some(json!({"name": "Duel", "map": "SCMP_009", "max_players": 2, "version": host_build, "mode": 2,
        "setup": { "options": {}, "mods": [], "slots": [{ "kind": "human", "faction": 1, "team": 0 }, { "kind": "open" }] }})));
    assert_eq!(st, 200, "{}", made);
    let id = made["lobby"]["id"].as_u64().unwrap();
    let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(guest), Some(json!({"id": id, "client": 2, "version": guest_build, "faction": 2})));
    assert_eq!(st, 200, "{}", j);
    // (a launcher says its version with its ping and PC speed, once, when it has entered a lobby; an older one does not)
    for (who, v) in [(host, host_launcher), (guest, guest_launcher)] {
        if !v.is_empty() {
            assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/me", id)), Some(who), Some(json!({ "stats": { "cpu": 1000, "ping": 20, "launcher": v } }))).0, 200);
        }
    }
    call("POST", &api(&format!("/api/v1/lobbies/{}/me", id)), Some(guest), Some(json!({"ready": true})));
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(host), None);
    let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
    // (a different build in the lobby stops the launch: these starts use the same build for the host's check)
    let (st, v) = call("POST", &api(&format!("/api/v1/lobbies/{}/launch", id)), Some(host), Some(json!({"rev": rev})));
    assert_eq!(st, 200, "{}", v);
    id
}

#[test]
fn every_start_ends_in_one_anonymous_line_and_the_admin_reads_the_counts() {
    let s = start("launchstats");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(3, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (st, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        assert_eq!(st, 200, "{}", v);
        v["token"].as_str().unwrap().to_string()
    };
    let (hostess, alice, carol) = (signup(0, "Hostessname"), signup(1, "Alicename"), signup(2, "Carolname"));
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin("Carolname", true));
    assert!(lines(&s).is_empty());

    // 1. a start that reaches the battle: ok
    let id = launch(&s, &hostess, &alice, "ui-75", "ui-75", "0.23.2", "0.23.0");
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/launched", id)), Some(&hostess), None).0, 200);
    // a second "launched" does not make a second line
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/launched", id)), Some(&hostess), None).0, 200);
    let l = lines(&s);
    assert_eq!(l.len(), 1, "{:?}", l);
    assert!(l[0].contains(" class=ok ") && l[0].contains(" game=ui-75 ") && l[0].contains(" launcher=0.23.2,0.23.0 ") && l[0].contains(" players=2 "), "{}", l[0]);

    // 2. the host's game refuses the other's game code: the class, the archives (not the player's name), once even when both cancel
    let id = launch(&s, &hostess, &alice, "ui-75", "ui-75", "0.23.2", "0.23.2");
    let why = "Alicename's game differs from the host's: the game code [gamedata/lua.scd differs; extra: gamedata/01_UnitCap_Incr.. +2 / gamedata/lua.scd отличается; лишнее: gamedata/01_UnitCap_Incr.. +2]. Delete the mod's .scd from gamedata.";
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/cancel", id)), Some(&hostess), Some(json!({ "why": why }))).0, 200);
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/cancel", id)), Some(&alice), Some(json!({ "why": "Alicename's game closed before the battle." }))).0, 200);
    let l = lines(&s);
    assert_eq!(l.len(), 2, "{:?}", l);
    assert!(l[1].contains(" class=code archives=gamedata/lua.scd:changed,gamedata/01_UnitCap_Incr..:extra more=2 game=ui-75 launcher=0.23.2 players=2 "), "{}", l[1]);

    // 3. the same lobby launches again and the guest leaves: player left
    let (st, _) = call("POST", &api(&format!("/api/v1/lobbies/{}/me", id)), Some(&alice), Some(json!({"ready": true})));
    assert_eq!(st, 200);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id)), Some(&hostess), None);
    let rev = ev["lobby"]["setup"]["rev"].as_u64().unwrap();
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/launch", id)), Some(&hostess), Some(json!({"rev": rev}))).0, 200);
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/leave", id)), Some(&alice), None).0, 200);
    let l = lines(&s);
    assert_eq!(l.len(), 3, "{:?}", l);
    assert!(l[2].contains(" class=player_left ") && l[2].contains(" players=2 "), "{}", l[2]);

    // 4. the host leaves while the games start: lobby closed (a launcher that sent no version: "?")
    let id = launch(&s, &hostess, &alice, "ui-75", "ui-75", "", "");
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/leave", id)), Some(&hostess), None).0, 200);
    let l = lines(&s);
    assert_eq!(l.len(), 4, "{:?}", l);
    assert!(l[3].contains(" class=lobby_closed ") && l[3].contains(" launcher=? "), "{}", l[3]);

    // 5. a start that is cancelled for a missing map, one for a mod, one with a text nobody foresaw
    for (why, class) in [("Alicename doesn't have this map.", "map"), ("Alicename doesn't have the mod Total Mayhem.", "mod"), ("Something new happened to Alicename.", "other")] {
        let id = launch(&s, &hostess, &alice, "ui-75", "ui-75", "0.23.2", "0.23.2");
        assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/cancel", id)), Some(&alice), Some(json!({ "why": why }))).0, 200);
        assert!(lines(&s).last().unwrap().contains(&format!(" class={} ", class)), "{:?}", lines(&s));
    }

    // 6. (fix-online3) a game that closed: the launcher's own words for why; an older launcher's text alone; words not known
    let said = "Alicename's game closed before the battle. It crashed (0xC0000005).";
    for (body, end) in [
        (json!({ "why": said, "reason": "crash", "stage": "connect", "exit": -1073741819, "ran": 9 }), " reason=crash stage=connect exit=0xC0000005 ran=9"),
        (json!({ "why": "Alicename's game closed before the battle." }), ""),
        (json!({ "why": said, "reason": "Alicename did it", "stage": 5, "exit": "Alicename", "ran": null }), ""),
        (json!({ "why": said, "reason": "window", "stage": "Alicename", "exit": 0 }), " reason=window stage=? exit=0"),
    ] {
        let id = launch(&s, &hostess, &alice, "ui-75", "ui-75", "0.23.2", "0.23.2");
        assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/cancel", id)), Some(&alice), Some(body)).0, 200);
        let l = lines(&s).last().unwrap().clone();
        assert!(l.contains(" class=game_closed "), "{}", l);
        let after = l.split_once(" secs=").unwrap().1.split_once(' ').map(|x| format!(" {}", x.1)).unwrap_or_default();
        assert_eq!(after, end, "{}", l);
    }

    // no name, no account number, no text of a reason is in the file
    let all = std::fs::read_to_string(s.data.join("launch-stats.log")).unwrap();
    for secret in ["Hostessname", "Alicename", "Carolname", "Total Mayhem", "Delete the mod", "127.0.0.1"] {
        assert!(!all.contains(secret), "{} in {}", secret, all);
    }
    assert_eq!(all.lines().count(), 11);

    // the admin reads the counts; a player may not
    assert_eq!(call("GET", &api("/api/v1/admin/launch-stats"), Some(&alice), None).0, 403);
    assert_eq!(call("GET", &api("/api/v1/admin/launch-stats"), None, None).0, 401);
    let (st, v) = call("GET", &api("/api/v1/admin/launch-stats?days=7"), Some(&carol), None);
    assert_eq!(st, 200, "{}", v);
    assert_eq!((v["total"].as_u64(), v["ok"].as_u64(), v["failed"].as_u64(), v["days"].as_i64()), (Some(11), Some(1), Some(10), Some(7)));
    assert_eq!(v["classes"], json!({"ok": 1, "code": 1, "player left": 1, "lobby closed": 1, "map": 1, "mod": 1, "other": 1, "game closed": 4}));
    assert_eq!(v["closed"], json!({"crash at connect": 1, "window at ?": 1, "not said": 2}));
    assert_eq!(v["archives"], json!({"gamedata/lua.scd:changed": 1, "gamedata/01_UnitCap_Incr..:extra": 1}));
    assert_eq!(v["games"], json!({"ui-75": 11}));
    assert_eq!(v["launchers"]["0.23.2"], 9);
    assert_eq!(v["launchers"]["0.23.2,0.23.0"], 1);
    assert_eq!(v["mixed_launchers"], 1);

    // the command line reads the same file
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_sc64-server")).args(["launch-stats", "--days", "7", "--data"]).arg(&s.data).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{}", text);
    assert!(text.contains("11 starts: 1 began a battle (9%), 10 did not"), "{}", text);
    assert!(text.contains("gamedata/lua.scd:changed") && text.contains("code") && text.contains("player left"), "{}", text);
}
