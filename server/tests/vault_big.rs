// Server 0.7.8: an admin's addition to the vault may be 512 MB, a player's stays 64 MB, and neither is held whole in
// memory: the upload is written to the data folder as it comes and checked from there (src/zipfile.rs), a download is
// sent from the disk. Plain HTTP on 127.0.0.1, a scratch data folder.
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

struct Server {
    base: String,
    http: std::net::SocketAddr,
    data: PathBuf,
}

fn start(name: &str) -> Server {
    start_seeded(name, |_| {})
}

/// `seed` puts files in the data folder before the server opens it
fn start_seeded(name: &str, seed: impl FnOnce(&std::path::Path)) -> Server {
    let data = std::env::temp_dir().join(format!("sc64-server-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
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
    Server { base: format!("http://{}", http), http, data }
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

/// 0 for a status of none: the server closed the connection on a body it had refused (what a refusal looks like to a
/// client that is still sending)
fn post_bytes(url: &str, token: &str, body: &[u8]) -> (u16, Value) {
    match ureq::post(url).set("Authorization", &format!("Bearer {}", token)).send_bytes(body) {
        Ok(r) => (r.status(), r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Transport(_)) => (0, Value::Null),
    }
}

fn post_stream(url: &str, token: &str, n: u64) -> (u16, Value) {
    match ureq::post(url).set("Authorization", &format!("Bearer {}", token)).send(std::io::repeat(0).take(n)) {
        Ok(r) => (r.status(), r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Transport(_)) => (0, Value::Null),
    }
}

/// A zip of stored files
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
        dir.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        dir.extend_from_slice(&(body.len() as u32).to_le_bytes());
        dir.extend_from_slice(&(body.len() as u32).to_le_bytes());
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

/// A map whose map file is `mb` megabytes (patterned: it is not all zeros)
fn map_zip(folder: &str, mb: usize) -> Vec<u8> {
    let scm: Vec<u8> = (0..mb * 1024 * 1024).map(|i| (i % 253) as u8).collect();
    zip(&[(&format!("{}/{}.scmap", folder, folder), &scm), (&format!("{}/{}_scenario.lua", folder, folder), b"ScenarioInfo = {}"), (&format!("{}/{}_save.lua", folder, folder), b"Scenario = {}")])
}

struct Env {
    s: Server,
    alice: String,
    bob: String,
    carol: String,
}

impl Env {
    fn api(&self, p: &str) -> String {
        format!("{}{}", self.s.base, p)
    }
    fn url(&self, kind: &str, folder: &str, extra: &str) -> String {
        self.api(&format!("/api/v1/{}?folder={}&author=Alice&permission=author&terms=1&rights=1{}", kind, folder.replace(' ', "%20"), extra))
    }
    /// The part files of uploads left in the vault's folder
    fn parts(&self) -> usize {
        std::fs::read_dir(self.s.data.join("maps")).map(|r| r.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".part")).count()).unwrap_or(0)
    }
}

const CREDIT: &str = "&orig_author=Some%20One&licence_name=CC%20BY-SA%204.0&source_url=https://example.org/their-map";

fn env(name: &str) -> Env {
    let s = start(name);
    std::fs::write(s.data.join("vault_uploads_open"), "").unwrap();
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(3, "test");
    let signup = |i: usize, n: &str| {
        let (st, v) = call("POST", &format!("{}/api/v1/signup", s.base), None, Some(json!({"invite": codes[i], "name": n, "password": format!("{}-secret", n)})));
        assert_eq!(st, 200, "{}", v);
        v["token"].as_str().unwrap().to_string()
    };
    let (alice, bob, carol) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"));
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin("Carol", true));
    Env { s, alice, bob, carol }
}

fn download(url: &str, token: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let r = ureq::get(url).set("Authorization", &format!("Bearer {}", token)).call().unwrap();
    assert_eq!(r.header("Content-Length").and_then(|v| v.parse::<usize>().ok()), Some(r.header("Content-Length").unwrap().parse().unwrap()));
    r.into_reader().read_to_end(&mut out).unwrap();
    out
}

#[test]
fn a_player_has_64_mb_an_admin_has_512_mb() {
    let e = env("vbig");
    // 66 MB: over a player's limit, under an admin's
    let big = map_zip("Big Map", 66);
    assert!(big.len() > sc64_server::vault::MAX_ZIP && big.len() < sc64_server::vault::MAX_ZIP_ADMIN);
    // a player: refused with 413 (or, the body being sent while the refusal comes, a closed connection); nothing kept
    let (st, j) = post_bytes(&e.url("maps", "Big Map", ""), &e.alice, &big);
    assert!(st == 413 || st == 0, "{} {}", st, j);
    if st == 413 {
        assert!(j["error"].as_str().unwrap().contains("64 MB at most"), "{}", j);
    }
    // the same with no length stated (chunked): counted as it comes, refused at 64 MB
    let (st, j) = post_stream(&e.url("maps", "Big Map", ""), &e.alice, 70 * 1024 * 1024);
    assert!(st == 413 || st == 0, "{} {}", st, j);
    assert_eq!(call("GET", &e.api("/api/v1/maps"), Some(&e.carol), None).1["maps"].as_array().unwrap().len(), 0, "nothing was put in the vault");
    assert_eq!(e.parts(), 0, "no part file is left");
    // a player's map under the limit is taken as before (waits for an admin)
    let small = map_zip("Small Map", 2);
    let (st, j) = post_bytes(&e.url("maps", "Small Map", ""), &e.alice, &small);
    assert_eq!((st, j["status"].as_str()), (200, Some("pending")), "{}", j);
    // an admin: the 66 MB map is taken, approved at once, kept as is and sent back whole
    let (st, j) = post_bytes(&e.url("maps", "Big Map", CREDIT), &e.carol, &big);
    assert_eq!((st, j["status"].as_str()), (200, Some("approved")), "{}", j);
    let id = j["id"].as_i64().unwrap();
    assert_eq!(e.parts(), 0);
    assert_eq!(std::fs::metadata(e.s.data.join("maps").join(format!("{}.zip", id))).unwrap().len() as usize, big.len());
    let (_, l) = call("GET", &e.api("/api/v1/maps"), Some(&e.bob), None);
    let it = l["maps"].as_array().unwrap().iter().find(|m| m["id"].as_i64() == Some(id)).unwrap().clone();
    assert_eq!((it["bytes"].as_i64(), it["files"].as_i64(), it["unpacked"].as_i64()), (Some(big.len() as i64), Some(3), Some(66 * 1024 * 1024 + 17 + 13)), "{}", it);
    use sha2::Digest;
    let want: String = sha2::Sha256::digest(&big).iter().map(|b| format!("{:02x}", b)).collect();
    assert_eq!(it["sha256"].as_str(), Some(want.as_str()));
    assert_eq!(download(&e.api(&format!("/api/v1/maps/{}/file", id)), &e.bob) == big, true, "the download is the upload");
    // a lobby does not pass on a vault map over 64 MB (it holds its files in memory): the host is told so
    let (_, lob) = call("POST", &e.api("/api/v1/lobbies"), Some(&e.bob), Some(json!({"name": "Files", "map": "SCMP_009", "max_players": 4, "version": "v", "mode": 2})));
    let lid = lob["lobby"]["id"].as_u64().unwrap();
    let tiny = map_zip("Big Map", 0);
    let (st, j) = post_bytes(&e.api(&format!("/api/v1/lobbies/{}/files?kind=map&name=Big%20Map", lid)), &e.bob, &tiny);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("larger than a lobby"), "{} {}", st, j);
    // the admin's limit: 512 MB. A request that states more is refused before its body is read ...
    let mut c = std::net::TcpStream::connect(e.s.http).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    write!(c, "POST /api/v1/maps?folder=Huge&author=A&permission=author&terms=1&rights=1{} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", CREDIT, e.carol, 512u64 * 1024 * 1024 + 1).unwrap();
    let mut said = String::new();
    let _ = c.read_to_string(&mut said);
    assert!(said.starts_with("HTTP/1.1 413"), "{}", said);
    assert!(said.contains("512 MB at most"), "{}", said);
    // ... and one that states nothing is counted as it comes
    let (st, j) = post_stream(&e.url("maps", "Huge", CREDIT), &e.carol, 512 * 1024 * 1024 + 1);
    eprintln!("chunked 512 MB + 1 byte by an admin: {} {}", st, j);
    assert!(st == 413 || st == 0, "{} {}", st, j);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.parts(), 0, "no part file is left");
    assert_eq!(call("GET", &e.api("/api/v1/maps"), Some(&e.carol), None).1["maps"].as_array().unwrap().len(), 2);
}

#[test]
fn a_refused_upload_leaves_nothing_behind() {
    let e = env("vbig2");
    let (st, j) = post_bytes(&e.url("maps", "Not A Zip", ""), &e.alice, &vec![7u8; 100_000]);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("isn't a zip"), "{} {}", st, j);
    let (st, j) = post_bytes(&e.url("maps", "Not A Zip", ""), &e.alice, b"");
    assert_eq!(st, 400, "{}", j);
    // a program inside, a map file missing: refused from the file on disk
    let evil = zip(&[("Bad Map/Bad Map.scmap", b"m"), ("Bad Map/Bad Map_scenario.lua", b"s"), ("Bad Map/run.EXE", b"MZ")]);
    let (st, j) = post_bytes(&e.url("maps", "Bad Map", ""), &e.alice, &evil);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("program"), "{} {}", st, j);
    let noscm = zip(&[("No Map/No Map_scenario.lua", b"s")]);
    assert_eq!(post_bytes(&e.url("maps", "No Map", ""), &e.alice, &noscm).0, 400);
    // a zip that lies about a file's size
    let mut lie = zip(&[("Lie Map/Lie Map.scmap", b"map file"), ("Lie Map/Lie Map_scenario.lua", b"s")]);
    let dir = lie.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
    let first = lie.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    assert!(dir > first);
    lie[first + 24] = 99;
    let (st, j) = post_bytes(&e.url("maps", "Lie Map", ""), &e.alice, &lie);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("damaged"), "{} {}", st, j);
    assert_eq!(e.parts(), 0);
    assert_eq!(call("GET", &e.api("/api/v1/maps"), Some(&e.carol), None).1["maps"].as_array().unwrap().len(), 0);
    let _ = &e.bob;
}

#[test]
fn an_admins_own_map_says_it_was_made_here() {
    let e = env("vmade");
    let map = map_zip("Own Map", 1);
    let (st, j) = post_bytes(&e.url("maps", "Own Map", "&credit=none"), &e.carol, &map);
    assert_eq!((st, j["status"].as_str()), (200, Some("approved")), "{}", j);
    let (st, j) = post_bytes(&e.url("maps", "Credited Map", CREDIT), &e.carol, &map_zip("Credited Map", 1));
    assert_eq!(st, 200, "{}", j);
    // a player's own, once approved, is not "made here" (its uploader is no admin)
    let (st, j) = post_bytes(&e.url("maps", "Players Map", ""), &e.alice, &map_zip("Players Map", 1));
    assert_eq!(st, 200, "{}", j);
    assert_eq!(call("POST", &e.api(&format!("/api/v1/admin/maps/{}", j["id"])), Some(&e.carol), Some(json!({"status": "approved"}))).0, 200);
    let (_, l) = call("GET", &e.api("/api/v1/maps"), Some(&e.bob), None);
    let made = |name: &str| l["maps"].as_array().unwrap().iter().find(|m| m["folder"].as_str() == Some(name)).unwrap()["made_here"].as_bool();
    assert_eq!((made("Own Map"), made("Credited Map"), made("Players Map")), (Some(true), Some(false), Some(false)));
}

#[test]
fn a_part_file_left_by_a_crash_is_removed_at_the_start() {
    let s = start_seeded("vpart", |d| {
        std::fs::create_dir_all(d.join("maps")).unwrap();
        std::fs::write(d.join("maps").join("upload-0123456789abcdef.part"), b"half an upload").unwrap();
        std::fs::write(d.join("maps").join("7.zip"), b"an item's file").unwrap();
    });
    assert!(!s.data.join("maps").join("upload-0123456789abcdef.part").exists());
    assert!(s.data.join("maps").join("7.zip").exists(), "an item's file stays");
}

#[test]
fn a_refusal_before_the_body_is_read_still_reaches_a_launcher_that_is_sending() {
    let e = env("vearly");
    let body = map_zip("Early Map", 20);
    // no terms: an old launcher is told to update, whatever the size of what it sends (as before 0.7.8)
    let (st, j) = post_bytes(&e.api("/api/v1/maps?folder=Early%20Map&author=A&permission=author"), &e.alice, &body);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("update your launcher"), "{} {}", st, j);
    // uploads off: a player is told so
    std::fs::remove_file(e.s.data.join("vault_uploads_open")).unwrap();
    let (st, j) = post_bytes(&e.url("maps", "Early Map", ""), &e.alice, &body);
    assert!(st == 403 && j["error"].as_str().unwrap().contains("not open yet"), "{} {}", st, j);
    // no account: refused, with the answer read (no transport error)
    let (st, _) = post_bytes(&e.url("maps", "Early Map", ""), "not-a-token", &body);
    assert_eq!(st, 401);
    assert_eq!(e.parts(), 0);
}
