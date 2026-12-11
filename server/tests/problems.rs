// Server 0.7.3 end to end on this PC (plain HTTP on 127.0.0.1, a scratch data folder): the launchers' problem reports
// (POST /api/v1/reports {id, code, created, text, parts}): kept by day with no address, the 512 KB limit, 10 an address an
// hour and 300 a day from everyone, the same id twice, the 30-day sweep at the start, the admins' list; the address rule
// (X-Forwarded-For counts from 127.0.0.1 only, as Caddy passes reforgedalliance.com's routes on); and the routes Caddy
// passes on (status, updates, files) answering the same with the proxy's headers. A player's report of another player
// on the same path is checked here too.
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sc64_server::problems::{day_name, reports_dir, KEEP_DAYS, MAX_BYTES, PER_ADDRESS_HOUR, PER_DAY_ALL};

struct Server {
    base: String,
    data: PathBuf,
}

/// A server on a fresh data folder; `seed` writes into the folder first (before the start's sweep)
fn start(name: &str, seed: impl FnOnce(&Path)) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-server-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    seed(&data);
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

fn today() -> i64 {
    sc64_server::db::now().div_euclid(86_400)
}

/// (status, JSON body) of a POST; an error status is an answer too
fn post(url: &str, xff: Option<&str>, token: Option<&str>, body: &[u8]) -> (u16, Value) {
    let mut r = ureq::post(url).set("Content-Type", "application/json");
    if let Some(x) = xff {
        r = r.set("X-Forwarded-For", x);
    }
    if let Some(t) = token {
        r = r.set("Authorization", &format!("Bearer {}", t));
    }
    match r.send_bytes(body) {
        Ok(resp) => (resp.status(), resp.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("POST {}: {}", url, e),
    }
}

fn get(url: &str, xff: Option<&str>, token: Option<&str>) -> (u16, Value) {
    let mut r = ureq::get(url);
    if let Some(x) = xff {
        r = r.set("X-Forwarded-For", x);
    }
    if let Some(t) = token {
        r = r.set("Authorization", &format!("Bearer {}", t));
    }
    match r.call() {
        Ok(resp) => (resp.status(), resp.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("GET {}: {}", url, e),
    }
}

fn report(id: &str, code: &str, text: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({ "id": id, "code": code, "created": "2026-12-10T18:00:00Z", "text": text,
                                "parts": { "logs": true, "hardware": true, "account": false } }))
    .unwrap()
}

const SAMPLE: &str = "Reforged report R-TEST-0001\nCode: RF-202 Reforged server out of reach\nWindows: Windows 11 Pro 10.0.26100, UI language ru-RU\n\
                      What happened:\nPlay stays grey, the launcher says the game is not installed\nNetwork: TCP 207.148.13.142:16500 timed out after 5000 ms\n";

fn signup(s: &Server, invite: &str, name: &str) -> String {
    let (st, v) = post(&format!("{}/api/v1/signup", s.base), None, None, &serde_json::to_vec(&json!({ "invite": invite, "name": name, "password": format!("{}-secret!", name) })).unwrap());
    assert_eq!(st, 200, "{}", v);
    v["token"].as_str().unwrap().to_string()
}

#[test]
fn problem_reports_kept_by_day_without_the_address() {
    let s = start("problems", |_| {});
    let url = format!("{}/api/v1/reports", s.base);
    let dir = reports_dir(&s.data).join(day_name(today()));

    // a report: kept as reports/<today>/<id>.json with the time received, the route, and no address
    let (st, v) = post(&url, None, None, &report("R-TEST-0001", "RF-202", SAMPLE));
    assert_eq!((st, v["ok"].as_bool(), v["id"].as_str()), (200, Some(true), Some("R-TEST-0001")), "{}", v);
    let file = dir.join("R-TEST-0001.json");
    let kept_bytes = std::fs::read(&file).expect("kept by the day it came");
    let kept: Value = serde_json::from_slice(&kept_bytes).unwrap();
    assert_eq!((kept["id"].as_str(), kept["code"].as_str(), kept["text"].as_str()), (Some("R-TEST-0001"), Some("RF-202"), Some(SAMPLE)));
    assert_eq!(kept["created"], "2026-12-10T18:00:00Z");
    assert_eq!(kept["parts"], json!({ "logs": true, "hardware": true, "account": false }));
    assert_eq!(kept["route"], "direct");
    let t = kept["received_unix"].as_i64().unwrap();
    assert!((sc64_server::db::now() - t).abs() < 60);
    assert_eq!(kept["received"].as_str().unwrap(), sc64_server::problems::iso(t));
    assert!(kept["received"].as_str().unwrap().starts_with(&day_name(today())) && kept["received"].as_str().unwrap().ends_with('Z'));
    let as_text = String::from_utf8_lossy(&kept_bytes);
    assert!(!as_text.contains("127.0.0.1"), "no address kept: {}", as_text);
    assert!(!dir.join("R-TEST-0001.part").exists());

    // the same id again (a retry on the second route): answered as received, nothing changed, not counted
    let (st, v) = post(&url, None, None, &report("R-TEST-0001", "RF-900", "something else"));
    assert_eq!((st, v["duplicate"].as_bool()), (200, Some(true)), "{}", v);
    assert_eq!(std::fs::read(&file).unwrap(), kept_bytes);

    // through the proxy (a connection from 127.0.0.1 with X-Forwarded-For): the route says so, the address isn't kept
    let (st, _) = post(&url, Some("198.51.100.23"), None, &report("R-TEST-0002", "RF-203", SAMPLE));
    assert_eq!(st, 200);
    let via = std::fs::read_to_string(dir.join("R-TEST-0002.json")).unwrap();
    assert!(via.contains("\"route\": \"site\"") && !via.contains("198.51.100.23"), "{}", via);

    // what isn't a report
    for (body, why) in [
        (report("R-test-0003", "RF-202", SAMPLE), "a lower-case id"),
        (report("R-TEST-003", "RF-202", SAMPLE), "a short id"),
        (report("R-../.-0003", "RF-202", SAMPLE), "a path for an id"),
        (report("R-TEST-0003", "RF-2", SAMPLE), "a short code"),
        (report("R-TEST-0003", "", SAMPLE), "no code"),
        (report("R-TEST-0003", "RF-202", "  "), "no text"),
        (b"not json".to_vec(), "not JSON"),
        (serde_json::to_vec(&json!({ "id": "R-TEST-0003", "code": "RF-202", "text": 5 })).unwrap(), "text that isn't text"),
    ] {
        let (st, v) = post(&url, None, None, &body);
        assert_eq!(st, 400, "{}: {}", why, v);
        assert!(v["error"].is_string(), "{}: {}", why, v);
    }
    assert!(!dir.join("R-TEST-0003.json").exists());

    // 512 KB at most: a report just under it is taken, one over it is 413 with a reason, one past the read limit too
    let under = "a".repeat(MAX_BYTES - 400);
    let (st, v) = post(&url, None, None, &report("R-SIZE-0001", "RF-900", &under));
    assert_eq!(st, 200, "{}", v);
    let over = "a".repeat(600 * 1024);
    let (st, v) = post(&url, None, None, &report("R-SIZE-0002", "RF-900", &over));
    assert_eq!(st, 413, "{}", v);
    assert!(v["error"].as_str().unwrap().contains("512 KB"), "{}", v);
    let huge = "a".repeat(3 * 1024 * 1024);
    match ureq::post(&url).set("Content-Type", "application/json").send_bytes(&report("R-SIZE-0003", "RF-900", &huge)) {
        Err(ureq::Error::Status(413, _)) | Err(ureq::Error::Transport(_)) => {}
        other => panic!("a 3 MB report: {:?}", other.map(|r| r.status())),
    }
    assert!(!dir.join("R-SIZE-0002.json").exists() && !dir.join("R-SIZE-0003.json").exists());

    // the same path still takes a signed-in player's report of another player (0.4.0)
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(2, "test");
    let bob = signup(&s, &codes[0], "Bob");
    signup(&s, &codes[1], "Dave");
    let (st, v) = post(&url, None, Some(&bob), &serde_json::to_vec(&json!({ "name": "Dave", "reason": "said rude things" })).unwrap());
    assert!(st == 200 && v["id"].is_i64(), "{} {}", st, v);
    let (st, _) = post(&url, None, None, &serde_json::to_vec(&json!({ "name": "Dave", "reason": "said rude things" })).unwrap());
    assert_eq!(st, 401, "a player's report needs a sign-in");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3, "R-TEST-0001, R-TEST-0002, R-SIZE-0001: {:?}", std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>());
    let _ = std::fs::remove_dir_all(&s.data);
}

#[test]
fn problem_reports_limited_by_address_and_day() {
    let s = start("problem-limits", |_| {});
    let url = format!("{}/api/v1/reports", s.base);

    // 10 an hour from one address, as Caddy names it (this test's connections come from 127.0.0.1, as Caddy's do)
    for n in 0..PER_ADDRESS_HOUR {
        let (st, v) = post(&url, Some("203.0.113.5"), None, &report(&format!("R-IPA{}-0000", n), "RF-202", SAMPLE));
        assert_eq!(st, 200, "report {}: {}", n, v);
    }
    let (st, v) = post(&url, Some("203.0.113.5"), None, &report("R-IPA9-9999", "RF-202", SAMPLE));
    assert_eq!(st, 429, "the 11th in the hour: {}", v);
    // what a player puts ahead of the proxy's own address changes nothing
    let (st, _) = post(&url, Some("10.9.9.9, 203.0.113.5"), None, &report("R-IPA9-9998", "RF-202", SAMPLE));
    assert_eq!(st, 429);
    // another address has its own ten; so has the connection itself without the header; an IPv6 home counts by its /64
    assert_eq!(post(&url, Some("203.0.113.6"), None, &report("R-IPB0-0000", "RF-202", SAMPLE)).0, 200);
    assert_eq!(post(&url, None, None, &report("R-IPC0-0000", "RF-202", SAMPLE)).0, 200);
    for n in 0..PER_ADDRESS_HOUR {
        assert_eq!(post(&url, Some(&format!("2001:db8:7:7::{:x}", n + 1)), None, &report(&format!("R-IP6{}-0000", n), "RF-202", SAMPLE)).0, 200);
    }
    assert_eq!(post(&url, Some("2001:db8:7:7::ffff"), None, &report("R-IP6X-0000", "RF-202", SAMPLE)).0, 429, "the same /64");
    // a refused report isn't kept
    assert!(sc64_server::problems::find(&s.data, "R-IPA9-9999").is_none());

    // 300 a day from everyone: the day's folder filled up to it, then the next is refused from a fresh address
    let dir = reports_dir(&s.data).join(day_name(today()));
    let have = sc64_server::problems::count_day(&s.data, today());
    assert_eq!(have, PER_ADDRESS_HOUR * 2 + 2);
    for n in have..PER_DAY_ALL {
        std::fs::write(dir.join(format!("R-FILL-{:04}.json", n)), "{}").unwrap();
    }
    let (st, v) = post(&url, Some("192.0.2.77"), None, &report("R-DAY0-0001", "RF-202", SAMPLE));
    assert_eq!(st, 429, "{}", v);
    assert!(v["error"].as_str().unwrap().contains("today"), "{}", v);
    std::fs::remove_file(dir.join(format!("R-FILL-{:04}.json", PER_DAY_ALL - 1))).unwrap();
    assert_eq!(post(&url, Some("192.0.2.77"), None, &report("R-DAY0-0001", "RF-202", SAMPLE)).0, 200, "one place free again");

    // the admins' list: admins only; since a day or a time
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(2, "test");
    let carol = signup(&s, &codes[0], "Carol");
    let bob = signup(&s, &codes[1], "Bob");
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin("Carol", true));
    let list = format!("{}/api/v1/admin/problem-reports", s.base);
    assert_eq!(get(&list, None, None).0, 401);
    assert_eq!(get(&list, None, Some(&bob)).0, 403);
    let (st, v) = get(&format!("{}?since={}&limit=300", list, day_name(today())), None, Some(&carol));
    assert_eq!(st, 200, "{}", v);
    let got: Vec<&str> = v["reports"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(got.len(), PER_ADDRESS_HOUR * 2 + 3, "the real ones (the filler files hold no report): {:?}", got);
    assert!(got.contains(&"R-IPA0-0000") && got.contains(&"R-DAY0-0001"));
    let (_, v) = get(&format!("{}?since={}", list, sc64_server::db::now() + 60), None, Some(&carol));
    assert_eq!(v["reports"].as_array().unwrap().len(), 0);
    let (_, v) = get(&format!("{}?since={}&limit=5", list, day_name(today())), None, Some(&carol));
    assert_eq!((v["reports"].as_array().unwrap().len(), v["more"].as_bool()), (5, Some(true)));
    assert_eq!(get(&format!("{}?since=yesterday", list), None, Some(&carol)).0, 400);
    let _ = std::fs::remove_dir_all(&s.data);
}

#[test]
fn old_reports_let_go_at_the_start() {
    let t = today();
    let s = start("problem-sweep", |data| {
        for (day, id) in [(t - KEEP_DAYS - 10, "R-OLD0-0001"), (t - KEEP_DAYS - 1, "R-OLD0-0002"), (t - KEEP_DAYS, "R-KEEP-0001"), (t - 1, "R-KEEP-0002")] {
            sc64_server::problems::store(data, day, id, &json!({ "id": id })).unwrap();
        }
    });
    // (the sweep runs in the server's first round, just after the start)
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while sc64_server::problems::find(&s.data, "R-OLD0-0002").is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(sc64_server::problems::find(&s.data, "R-OLD0-0001").is_none() && sc64_server::problems::find(&s.data, "R-OLD0-0002").is_none(), "older than 30 days: gone");
    assert!(sc64_server::problems::find(&s.data, "R-KEEP-0001").is_some() && sc64_server::problems::find(&s.data, "R-KEEP-0002").is_some(), "30 days kept");
    assert!(!reports_dir(&s.data).join(day_name(t - KEEP_DAYS - 10)).exists());
    let _ = std::fs::remove_dir_all(&s.data);
}

// The routes Caddy passes on answer the same with the proxy's headers as without
#[test]
fn the_proxied_routes_answer_the_same() {
    let manifest = json!({ "launcher": { "version": "0.18.3", "file": "Reforged-Setup-0.18.3.exe" }, "game": { "version": "ui-55", "file": "game-ui-55.zip" } });
    let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (m, p) = (manifest.clone(), payload.clone());
    let s = start("problem-proxy", move |data| {
        std::fs::create_dir_all(data.join("files")).unwrap();
        std::fs::write(data.join("files").join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
        std::fs::write(data.join("files").join("game-ui-55.zip"), &p).unwrap();
    });
    let proxy = Some("198.51.100.40");
    let (a, b) = (get(&format!("{}/api/v1/updates", s.base), None, None), get(&format!("{}/api/v1/updates", s.base), proxy, None));
    assert_eq!((a.0, &a.1), (200, &manifest));
    assert_eq!(a, b);
    let (a, b) = (get(&format!("{}/api/v1/status", s.base), None, None), get(&format!("{}/api/v1/status", s.base), proxy, None));
    assert_eq!((a.0, b.0), (200, 200));
    // ([0.7.4] the server's own version, not a pinned one: the 0.7.4 bump failed this check on its old "0.7.3")
    assert_eq!((a.1["version"].as_str(), b.1["version"].as_str()), (Some(env!("CARGO_PKG_VERSION")), Some(env!("CARGO_PKG_VERSION"))));
    assert_eq!(b.1["game"], "ui-55");
    for xff in [None, proxy] {
        let mut r = ureq::get(&format!("{}/files/game-ui-55.zip", s.base));
        if let Some(x) = xff {
            r = r.set("X-Forwarded-For", x);
        }
        let resp = r.call().unwrap();
        assert_eq!(resp.header("content-length"), Some("300000"));
        let mut got = Vec::new();
        resp.into_reader().read_to_end(&mut got).unwrap();
        assert!(got == payload, "the file's bytes");
    }
    assert_eq!(ureq::get(&format!("{}/files/manifest.json", s.base)).set("X-Forwarded-For", "198.51.100.40").call().err().map(|e| match e { ureq::Error::Status(c, _) => c, _ => 0 }), Some(404));
    let _ = std::fs::remove_dir_all(&s.data);
}
