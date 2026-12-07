// Server 0.5.0 end to end on this PC (plain HTTP, a scratch data folder): passwords changed and reset with an admin's
// code, a crash report, friends and where they are, the 1v1 queue's match, a lobby member's ping and PC speed, and a
// lobby's map passed from the host's launcher to a member who lacks it.
use serde_json::{json, Value};
use std::io::Read;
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

fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut d = Vec::new();
    let mut dir = Vec::new();
    for (n, body) in files {
        let off = d.len() as u32;
        d.extend_from_slice(b"PK\x03\x04");
        d.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        d.extend_from_slice(&(body.len() as u32).to_le_bytes());
        d.extend_from_slice(&(body.len() as u32).to_le_bytes());
        d.extend_from_slice(&(n.len() as u16).to_le_bytes());
        d.extend_from_slice(&[0, 0]);
        d.extend_from_slice(n.as_bytes());
        d.extend_from_slice(body);
        dir.extend_from_slice(b"PK\x01\x02");
        dir.extend_from_slice(&[0u8; 24]);
        dir.extend_from_slice(&(n.len() as u16).to_le_bytes());
        dir.extend_from_slice(&[0u8; 12]);
        dir.extend_from_slice(&off.to_le_bytes());
        dir.extend_from_slice(n.as_bytes());
    }
    let at = d.len() as u32;
    d.extend_from_slice(&dir);
    d.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    d.extend_from_slice(&(files.len() as u16).to_le_bytes());
    d.extend_from_slice(&(files.len() as u16).to_le_bytes());
    d.extend_from_slice(&(dir.len() as u32).to_le_bytes());
    d.extend_from_slice(&at.to_le_bytes());
    d.extend_from_slice(&[0, 0]);
    d
}

#[test]
fn passwords_crashes_friends_queue_files() {
    let s = start("social");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(4, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| {
        let (_, v) = call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
        (v["token"].as_str().unwrap().to_string(), v["user"]["id"].as_i64().unwrap())
    };
    let ((alice, _), (bob, bob_id), (carol, _)) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"));
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin("Carol", true));

    // --- passwords ---
    assert_eq!(call("POST", &api("/api/v1/password"), Some(&alice), Some(json!({"old": "wrong-one", "new": "a-new-secret"}))).0, 401);
    assert_eq!(call("POST", &api("/api/v1/password"), Some(&alice), Some(json!({"old": "Alice-secret", "new": "short"}))).0, 400);
    assert_eq!(call("POST", &api("/api/v1/password"), Some(&alice), Some(json!({"old": "Alice-secret", "new": "a-new-secret"}))).0, 200);
    assert_eq!(call("POST", &api("/api/v1/signin"), None, Some(json!({"name": "Alice", "password": "a-new-secret"}))).0, 200);
    assert_eq!(call("POST", &api("/api/v1/admin/reset"), Some(&bob), Some(json!({"name": "Alice"}))).0, 403, "admins only");
    let (st, r) = call("POST", &api("/api/v1/admin/reset"), Some(&carol), Some(json!({"name": "Alice"})));
    assert_eq!(st, 200, "{}", r);
    let code = r["code"].as_str().unwrap().to_string();
    assert_eq!(call("POST", &api("/api/v1/password/reset"), None, Some(json!({"name": "Alice", "code": "NOPE-NOPE", "new": "another-secret"}))).0, 401);
    let (st, r) = call("POST", &api("/api/v1/password/reset"), None, Some(json!({"name": "alice", "code": code.to_lowercase(), "new": "another-secret"})));
    assert_eq!(st, 200, "{}", r);
    let alice = r["token"].as_str().unwrap().to_string();
    assert_eq!(call("POST", &api("/api/v1/password/reset"), None, Some(json!({"name": "Alice", "code": code, "new": "third-secret!"}))).0, 401, "a code works once");
    assert_eq!(call("POST", &api("/api/v1/signin"), None, Some(json!({"name": "Alice", "password": "another-secret"}))).0, 200);
    let cli_code = sc64_server::db::Db::open(&s.data).unwrap().reset_code("Bob").unwrap();
    assert_eq!(cli_code.len(), 9);

    // --- a crash report ---
    let (st, r) = call("POST", &api("/api/v1/crash"), Some(&bob), Some(json!({"text": "info: the game\nerror: it crashed", "build": "ui-35", "launcher": "0.13.0", "note": "at the start"})));
    assert_eq!(st, 200, "{}", r);
    assert_eq!(call("GET", &api("/api/v1/admin/crashes"), Some(&bob), None).0, 403);
    let (_, list) = call("GET", &api("/api/v1/admin/crashes"), Some(&carol), None);
    assert_eq!((list["crashes"][0]["by"].as_str(), list["crashes"][0]["build"].as_str()), (Some("Bob"), Some("ui-35")));
    let text = ureq::get(&api(&format!("/api/v1/admin/crashes/{}", r["id"]))).set("Authorization", &format!("Bearer {}", carol)).call().unwrap().into_string().unwrap();
    assert!(text.contains("it crashed"));

    // --- friends: where they are; their lobby first in the list ---
    assert_eq!(call("POST", &api("/api/v1/friends"), Some(&alice), Some(json!({"name": "Alice"}))).0, 400);
    assert_eq!(call("POST", &api("/api/v1/friends"), Some(&alice), Some(json!({"name": "Bob"}))).0, 200);
    let (_, l1) = call("POST", &api("/api/v1/lobbies"), Some(&carol), Some(json!({"name": "Carol's", "map": "SCMP_009", "max_players": 4, "version": "v", "mode": 2})));
    let (_, l2) = call("POST", &api("/api/v1/lobbies"), Some(&bob), Some(json!({"name": "Bob's", "map": "SCMP_009", "max_players": 4, "version": "v", "mode": 2})));
    let (_, f) = call("GET", &api("/api/v1/friends"), Some(&alice), None);
    assert_eq!((f["friends"][0]["name"].as_str(), f["friends"][0]["online"].as_bool(), f["friends"][0]["lobby"]["name"].as_str()), (Some("Bob"), Some(true), Some("Bob's")));
    let (_, list) = call("GET", &api("/api/v1/lobbies"), Some(&alice), None);
    assert_eq!((list["lobbies"][0]["name"].as_str(), list["lobbies"][0]["friend"].as_bool()), (Some("Bob's"), Some(true)), "a friend's game first");
    assert_eq!(list["lobbies"][1]["friend"].as_bool(), Some(false));

    // --- a member's ping and PC speed; the lobby's map passed on ---
    let id2 = l2["lobby"]["id"].as_u64().unwrap();
    call("POST", &api(&format!("/api/v1/lobbies/{}/leave", l1["lobby"]["id"])), Some(&carol), None);
    let (st, j) = call("POST", &api("/api/v1/lobbies/join"), Some(&alice), Some(json!({"id": id2, "client": 2, "version": "v"})));
    assert_eq!(st, 200, "{}", j);
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/me", id2)), Some(&alice), Some(json!({"stats": {"ping": 42, "cpu": 1234}}))).0, 200);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id2)), Some(&bob), None);
    let me = ev["lobby"]["members"].as_array().unwrap().iter().find(|m| m["name"] == "Alice").unwrap().clone();
    assert_eq!((me["ping"].as_u64(), me["cpu"].as_u64()), (Some(42), Some(1234)));
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/want", id2)), Some(&alice), Some(json!({"kind": "map", "name": "SCMP_009"}))).0, 400, "every player has the original's maps");
    assert_eq!(call("POST", &api(&format!("/api/v1/lobbies/{}/want", id2)), Some(&alice), Some(json!({"kind": "map", "name": "Fields"}))).1["there"], false);
    let (_, ev) = call("GET", &api(&format!("/api/v1/lobbies/{}/events?after=0&wait=0", id2)), Some(&bob), None);
    let want = ev["events"].as_array().unwrap().iter().find(|e| e["kind"] == "want").unwrap().clone();
    assert_eq!(serde_json::from_str::<Value>(want["text"].as_str().unwrap()).unwrap()["name"], "Fields");
    let map = zip(&[("Fields/Fields.scmap", b"m"), ("Fields/Fields_scenario.lua", b"s")]);
    let up = |token: &str, body: &[u8]| match ureq::post(&api(&format!("/api/v1/lobbies/{}/files?kind=map&name=Fields", id2))).set("Authorization", &format!("Bearer {}", token)).send_bytes(body) {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(c, _)) => c,
        Err(e) => panic!("{}", e),
    };
    assert_eq!(up(&bob, b"PK\x03\x04 not a zip"), 400);
    // (0.6.0) by default a lobby passes on only the vault's approved maps and approved mods (src/safety.rs)
    assert_eq!(up(&bob, &map), 400, "a map that isn't in the vault");
    let mod_zip = zip(&[("Tweaks/mod_info.lua", b"name = 'Tweaks'"), ("Tweaks/hook.lua", b"x = 1")]);
    let up_mod = |token: &str, body: &[u8]| match ureq::post(&api(&format!("/api/v1/lobbies/{}/files?kind=mod&name=Tweaks", id2))).set("Authorization", &format!("Bearer {}", token)).send_bytes(body) {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(c, _)) => c,
        Err(e) => panic!("{}", e),
    };
    assert_eq!(up_mod(&bob, &mod_zip), 400, "a mod nobody approved");
    let waiting = sc64_server::safety::mod_requests(&s.data);
    assert_eq!(waiting.len(), 1, "kept for an admin");
    sc64_server::safety::approve_mod(&s.data, &waiting[0].0, "Tweaks").unwrap();
    assert_eq!(up_mod(&bob, &mod_zip), 200, "approved");
    // the admin's switch: any map again
    std::fs::write(s.data.join("shared_files_open"), "").unwrap();
    assert_eq!(up(&bob, &map), 200);
    let mut got = Vec::new();
    ureq::get(&api(&format!("/api/v1/lobbies/{}/files?kind=map&name=Fields", id2))).set("Authorization", &format!("Bearer {}", alice)).call().unwrap().into_reader().read_to_end(&mut got).unwrap();
    assert_eq!(got, map);
    assert_eq!(call("GET", &api(&format!("/api/v1/lobbies/{}/files?kind=map&name=Fields", id2)), Some(&carol), None).0, 403, "members only");
    call("POST", &api(&format!("/api/v1/lobbies/{}/leave", id2)), Some(&alice), None);
    call("POST", &api(&format!("/api/v1/lobbies/{}/leave", id2)), Some(&bob), None);

    // --- the 1v1 queue: two players, a lobby of their own ---
    assert_eq!(call("POST", &api("/api/v1/queue"), Some(&alice), Some(json!({"join": true, "faction": 2, "version": "v"}))).1["queued"], true);
    assert_eq!(call("GET", &api("/api/v1/queue"), Some(&alice), None).1["queued"], true);
    call("POST", &api("/api/v1/queue"), Some(&bob), Some(json!({"join": true, "faction": 3, "version": "v"})));
    let mut matched = Value::Null;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(250));
        let (_, q) = call("GET", &api("/api/v1/queue"), Some(&bob), None);
        if q["matched"] == true {
            matched = q;
            break;
        }
    }
    assert_eq!(matched["matched"], true, "matched within 10 s");
    let lobby = &matched["lobby"];
    assert_eq!((lobby["queue"].as_bool(), lobby["locked"].as_bool(), lobby["members"].as_array().unwrap().len()), (Some(true), Some(true), 2));
    assert!(sc64_server::social::QUEUE_MAPS.contains(&lobby["setup"]["map"].as_str().unwrap()));
    let bob_slot = lobby["setup"]["slots"].as_array().unwrap().iter().find(|x| x["user"].as_i64() == Some(bob_id)).unwrap().clone();
    assert_eq!((bob_slot["team"].as_u64(), bob_slot["faction"].as_u64()), (Some(2), Some(3)));
    assert!(lobby["members"].as_array().unwrap().iter().all(|m| m["ready"] == true), "both Ready");
    assert!(matched["ticket"].as_str().unwrap().len() == 32);
    let (_, q) = call("GET", &api("/api/v1/queue"), Some(&alice), None);
    assert_eq!(q["lobby"]["id"], lobby["id"], "the other player is told the same lobby");

    // --- (0.6.0) open sign-up: no invite, reserved names refused, three new accounts an address a day ---
    let (_, info) = call("GET", &api("/api/v1/info"), None, None);
    assert_eq!(info["invite_only"].as_bool(), Some(true));
    assert_eq!(call("POST", &api("/api/v1/signup"), None, Some(json!({"name": "Dave", "password": "dave-secret!"}))).0, 400, "an invite is needed");
    std::fs::write(s.data.join("open_signup"), "").unwrap();
    let (_, info) = call("GET", &api("/api/v1/info"), None, None);
    assert_eq!(info["invite_only"].as_bool(), Some(false));
    assert_eq!(call("POST", &api("/api/v1/signup"), None, Some(json!({"name": "Admin", "password": "admin-secret!"}))).0, 400, "a reserved name");
    for n in ["Dave", "Erin", "Frank"] {
        let (st, r) = call("POST", &api("/api/v1/signup"), None, Some(json!({"name": n, "password": "a-good-secret"})));
        assert_eq!(st, 200, "{} {}", n, r);
    }
    assert_eq!(call("POST", &api("/api/v1/signup"), None, Some(json!({"name": "Gina", "password": "a-good-secret"}))).0, 429, "three a day from one address");
    let _ = std::fs::remove_dir_all(&s.data);
}
