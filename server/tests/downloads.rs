// Server 0.7.3 end to end on this PC (plain HTTP on 127.0.0.1, a scratch data folder): the download counters. A GET of
// /files/<name> counts once a day for <name> (no Range, or a Range from the first byte); the rest of a download
// (Range from byte N > 0), a HEAD, a missing file and manifest.json don't count. The day's file holds the file names and
// numbers only (no address, no user agent). GET /api/v1/admin/downloads is the admins'.
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sc64_server::problems::day_name;

struct Server {
    base: String,
    data: PathBuf,
}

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

fn status_of(r: Result<ureq::Response, ureq::Error>) -> u16 {
    match r {
        Ok(resp) => {
            let s = resp.status();
            let mut sink = Vec::new();
            let _ = resp.into_reader().read_to_end(&mut sink);
            s
        }
        Err(ureq::Error::Status(c, _)) => c,
        Err(e) => panic!("{}", e),
    }
}

fn get_json(url: &str, token: Option<&str>) -> (u16, Value) {
    let mut r = ureq::get(url);
    if let Some(t) = token {
        r = r.set("Authorization", &format!("Bearer {}", t));
    }
    match r.call() {
        Ok(resp) => (resp.status(), resp.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("GET {}: {}", url, e),
    }
}

fn signup(s: &Server, invite: &str, name: &str) -> String {
    let body = serde_json::to_vec(&json!({ "invite": invite, "name": name, "password": format!("{}-secret!", name) })).unwrap();
    let resp = ureq::post(&format!("{}/api/v1/signup", s.base)).set("Content-Type", "application/json").send_bytes(&body).unwrap();
    let v: Value = resp.into_json().unwrap();
    v["token"].as_str().unwrap().to_string()
}

#[test]
fn downloads_counted_per_file_per_day_and_nothing_else() {
    let s = start("downloads", |data| {
        std::fs::create_dir_all(data.join("files")).unwrap();
        std::fs::write(data.join("files").join("manifest.json"), b"{}").unwrap();
        std::fs::write(data.join("files").join("game-ui-55.zip"), vec![7u8; 200_000]).unwrap();
        std::fs::write(data.join("files").join("Reforged-0.18.3-setup.exe"), vec![9u8; 50_000]).unwrap();
    });
    let file = |n: &str| format!("{}/files/{}", s.base, n);
    // counted: a plain GET (twice), a GET from the first byte, a GET through the proxy's address header
    assert_eq!(status_of(ureq::get(&file("game-ui-55.zip")).call()), 200);
    assert_eq!(status_of(ureq::get(&file("game-ui-55.zip")).call()), 200);
    assert_eq!(status_of(ureq::get(&file("game-ui-55.zip")).set("Range", "bytes=0-").call()), 206);
    assert_eq!(status_of(ureq::get(&file("Reforged-0.18.3-setup.exe")).set("X-Forwarded-For", "198.51.100.40").call()), 200);
    // not counted: the rest of a download, a HEAD, a file that isn't there, the manifest
    assert_eq!(status_of(ureq::get(&file("game-ui-55.zip")).set("Range", "bytes=100000-").call()), 206);
    assert_eq!(status_of(ureq::head(&file("game-ui-55.zip")).call()), 200);
    assert_eq!(status_of(ureq::get(&file("nothing.zip")).call()), 404);
    assert_eq!(status_of(ureq::get(&file("manifest.json")).call()), 404);

    let day_file = s.data.join("downloads").join(format!("{}.json", day_name(today())));
    let kept: Value = serde_json::from_slice(&std::fs::read(&day_file).expect("the day's file")).unwrap();
    assert_eq!(kept, json!({ "game-ui-55.zip": 3, "Reforged-0.18.3-setup.exe": 1 }), "file names and numbers, nothing else");
    let text = std::fs::read_to_string(&day_file).unwrap();
    assert!(!text.contains("198.51.100.40") && !text.contains("127.0.0.1") && !text.to_lowercase().contains("ureq"), "{}", text);
    let names: Vec<String> = std::fs::read_dir(s.data.join("downloads")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, vec![format!("{}.json", day_name(today()))]);

    // the admins' list
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(2, "test");
    let carol = signup(&s, &codes[0], "Carol");
    let bob = signup(&s, &codes[1], "Bob");
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin("Carol", true));
    let list = format!("{}/api/v1/admin/downloads", s.base);
    assert_eq!(get_json(&list, None).0, 401);
    assert_eq!(get_json(&list, Some(&bob)).0, 403);
    let (st, v) = get_json(&format!("{}?days=7", list), Some(&carol));
    assert_eq!(st, 200, "{}", v);
    assert_eq!(v["days"][0]["day"], json!(day_name(today())));
    assert_eq!(v["days"][0]["total"], json!(4));
    assert_eq!(v["files"]["game-ui-55.zip"], json!(3));
    let _ = std::fs::remove_dir_all(&s.data);
}

// (0.9.10) a download that broke off goes on where it stopped: what the launchers ask since 0.18.3
#[test]
fn the_rest_of_a_download() {
    let whole: Vec<u8> = (0..700_001u32).map(|i| (i * 31 % 251) as u8).collect();
    let w = whole.clone();
    let s = start("range", move |data| {
        std::fs::create_dir_all(data.join("files")).unwrap();
        std::fs::write(data.join("files").join("game-ui-55.zip"), &w).unwrap();
        std::fs::write(data.join("files").join("empty.zip"), b"").unwrap();
    });
    let url = format!("{}/files/game-ui-55.zip", s.base);
    let get = |range: &str, if_range: bool| {
        let mut r = ureq::get(&url).set("Range", range);
        if if_range {
            r = r.set("If-Range", "\"x\"");
        }
        let r = r.call().unwrap();
        let (code, cr, len) = (r.status(), r.header("Content-Range").unwrap_or("").to_string(), r.header("Content-Length").unwrap().parse::<usize>().unwrap());
        let mut b = Vec::new();
        r.into_reader().read_to_end(&mut b).unwrap();
        assert_eq!(b.len(), len, "{}", range);
        (code, cr, b)
    };
    for (range, a, b) in [("bytes=300000-", 300_000, 700_001), ("bytes=0-", 0, 700_001), ("bytes=700000-", 700_000, 700_001), ("bytes=10-19", 10, 20), ("bytes=699990-9999999", 699_990, 700_001), ("bytes=-500", 699_501, 700_001)] {
        let (code, cr, got) = get(range, false);
        assert_eq!((code, cr), (206, format!("bytes {}-{}/700001", a, b - 1)), "{}", range);
        assert!(got == whole[a..b], "{}: other bytes", range);
    }
    // not understood, several parts, or asked against a mark this server doesn't give: the whole file, as before
    for (range, mark) in [("bytes=0-9,20-29", false), ("lines=3-", false), ("bytes=9-3", false), ("bytes=-", false), ("bytes=+5-", false), ("bytes=300000-", true)] {
        let (code, cr, got) = get(range, mark);
        assert_eq!((code, cr.as_str()), (200, ""), "{}", range);
        assert!(got == whole, "{}", range);
    }
    // outside the file: 416 with its length (the launcher then starts again)
    for range in ["bytes=700001-", "bytes=99999999999-", "bytes=-0"] {
        match ureq::get(&url).set("Range", range).call() {
            Err(ureq::Error::Status(416, r)) => assert_eq!(r.header("Content-Range"), Some("bytes */700001"), "{}", range),
            r => panic!("{}: {:?}", range, r),
        }
    }
    assert_eq!(status_of(ureq::get(&format!("{}/files/empty.zip", s.base)).call()), 200);
    assert_eq!(status_of(ureq::get(&format!("{}/files/empty.zip", s.base)).set("Range", "bytes=0-").call()), 416);
    let h = ureq::head(&url).set("Range", "bytes=5-").call().unwrap();
    assert_eq!((h.status(), h.header("Content-Length")), (200, Some("700001")));
    let _ = std::fs::remove_dir_all(&s.data);
}
