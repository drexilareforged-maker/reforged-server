// Server 0.7.7 end to end on this PC (plain HTTP on 127.0.0.1, a scratch data folder): the community vault for maps AND
// mods: the upload terms and the claim of the right to share, mods read from their mod_info.lua, the lookup, reports
// that hide at once, the uploader's counter-notice, admins' restore / hide / remove with copyright strikes, withdrawal,
// the lobby's file rules, and an older database's migration.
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

fn call_bytes(method: &str, url: &str, token: &str, body: &[u8]) -> (u16, Value) {
    match ureq::request(method, url).set("Authorization", &format!("Bearer {}", token)).send_bytes(body) {
        Ok(r) => (r.status(), r.into_json().unwrap_or(Value::Null)),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json().unwrap_or(Value::Null)),
        Err(e) => panic!("{}", e),
    }
}

fn get_file(url: &str, token: &str) -> Result<Vec<u8>, u16> {
    match ureq::get(url).set("Authorization", &format!("Bearer {}", token)).call() {
        Ok(r) => {
            let mut out = Vec::new();
            r.into_reader().read_to_end(&mut out).unwrap();
            Ok(out)
        }
        Err(ureq::Error::Status(c, _)) => Err(c),
        Err(e) => panic!("{}", e),
    }
}

/// A zip of `files` (stored), as the launcher's tar.exe makes one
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

fn map_zip(folder: &str, tag: &str) -> Vec<u8> {
    let (scm, scn, sav) = (format!("{}/{}.scmap", folder, folder), format!("{}/{}_scenario.lua", folder, folder), format!("{}/{}_save.lua", folder, folder));
    zip(&[(&scm, tag.as_bytes()), (&scn, b"ScenarioInfo = {}"), (&sav, b"Scenario = {}")])
}

fn mod_zip(folder: &str, uid: &str, version: &str, tag: &str) -> Vec<u8> {
    let info = format!("name = \"{} Mod\"\nuid = \"{}\"\nversion = {}\nauthor = \"Alice\"\ndescription = \"does {}\"\nui_only = false\n", folder, uid, version, tag);
    let hook = format!("{}/hook/lua/x.lua", folder);
    zip(&[(&format!("{}/mod_info.lua", folder), info.as_bytes()), (&hook, tag.as_bytes())])
}

struct Env {
    s: Server,
    alice: String,
    bob: String,
    carol: String,
    dave: String,
}

impl Env {
    fn api(&self, p: &str) -> String {
        format!("{}{}", self.s.base, p)
    }
    fn up(&self, token: &str, kind: &str, folder: &str, extra: &str, body: &[u8]) -> (u16, Value) {
        call_bytes("POST", &self.api(&format!("/api/v1/{}?folder={}&author=Alice&permission=author{}", kind, folder.replace(' ', "%20"), extra)), token, body)
    }
    /// An upload with the terms and the rights ticked
    fn up_ok(&self, token: &str, kind: &str, folder: &str, body: &[u8]) -> i64 {
        let (st, j) = self.up(token, kind, folder, "&terms=1&rights=1", body);
        assert_eq!(st, 200, "{}", j);
        j["id"].as_i64().unwrap()
    }
    fn approve(&self, id: i64) {
        assert_eq!(call("POST", &self.api(&format!("/api/v1/admin/maps/{}", id)), Some(&self.carol), Some(json!({"status": "approved"}))).0, 200);
    }
    fn status_of(&self, kind: &str, id: i64) -> String {
        let (_, l) = call("GET", &self.api(&format!("/api/v1/{}", kind)), Some(&self.carol), None);
        l[kind].as_array().unwrap().iter().find(|m| m["id"].as_i64() == Some(id)).map(|m| m["status"].as_str().unwrap().to_string()).unwrap_or_default()
    }
}

fn env(name: &str) -> Env {
    env_with(name, true)
}

/// `uploads`: whether players' uploads are switched on (the server's default is off)
fn env_with(name: &str, uploads: bool) -> Env {
    let s = start(name);
    if uploads {
        std::fs::write(s.data.join("vault_uploads_open"), "").unwrap();
    }
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(4, "test");
    let signup = |i: usize, n: &str| {
        let (st, v) = call("POST", &format!("{}/api/v1/signup", s.base), None, Some(json!({"invite": codes[i], "name": n, "password": format!("{}-secret", n)})));
        assert_eq!(st, 200, "{}", v);
        v["token"].as_str().unwrap().to_string()
    };
    let (alice, bob, carol, dave) = (signup(0, "Alice"), signup(1, "Bob"), signup(2, "Carol"), signup(3, "Dave"));
    assert!(sc64_server::db::Db::open(&s.data).unwrap().set_admin("Carol", true));
    Env { s, alice, bob, carol, dave }
}

#[test]
fn upload_needs_terms_and_rights_mods_read_their_info() {
    let e = env("v2up");
    let map = map_zip("Test Fields", "m1");
    // the terms and the claim: without them 400, and an old launcher is told to update
    let (st, j) = e.up(&e.alice, "maps", "Test Fields", "", &map);
    assert_eq!(st, 400);
    assert!(j["error"].as_str().unwrap().contains("update your launcher"), "{}", j);
    assert_eq!(e.up(&e.alice, "maps", "Test Fields", "&terms=2&rights=1", &map).0, 400, "another terms version");
    let (st, j) = e.up(&e.alice, "maps", "Test Fields", "&terms=1", &map);
    assert_eq!(st, 400, "rights missing: {}", j);
    assert_eq!(e.up(&e.alice, "maps", "Test Fields", "&terms=1&rights=0", &map).0, 400);
    assert_eq!(e.up(&e.alice, "maps", "Test Fields", "&terms=1&rights=1&licence=gpl", &map).0, 400, "a licence that isn't offered");
    let (st, t) = call("GET", &e.api("/api/v1/vault/terms"), Some(&e.alice), None);
    assert_eq!((st, t["version"].as_str(), t["email"].as_str()), (200, Some("1"), Some(sc64_server::community::NOTICE_EMAIL)));
    // accepted: the record keeps the terms version, the time and the licence
    let (st, j) = e.up(&e.alice, "maps", "Test Fields", "&terms=1&rights=1&licence=cc-by-sa-4.0", &map);
    assert_eq!((st, j["status"].as_str(), j["kind"].as_str()), (200, Some("pending"), Some("map")), "{}", j);
    let map_id = j["id"].as_i64().unwrap();
    let (_, mine) = call("GET", &e.api("/api/v1/maps"), Some(&e.alice), None);
    let m = &mine["maps"][0];
    assert_eq!((m["licence"].as_str(), m["terms_version"].as_str(), m["kind"].as_str()), (Some("cc-by-sa-4.0"), Some("1"), Some("map")));
    assert!(m["terms_at"].as_i64().unwrap() > 1_700_000_000);
    assert_eq!(m["content"].as_str().unwrap().len(), 64);
    // refused: a program inside, an original map's name, the same map twice
    let evil = zip(&[("Bad Map/Bad Map.scmap", b"m"), ("Bad Map/Bad Map_scenario.lua", b"s"), ("Bad Map/run.EXE", b"MZ")]);
    let (st, j) = e.up(&e.alice, "maps", "Bad Map", "&terms=1&rights=1", &evil);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("program"), "{}", j);
    assert_eq!(e.up(&e.alice, "maps", "SCMP_009", "&terms=1&rights=1", &map).0, 400);
    assert_eq!(e.up(&e.alice, "maps", "Test Fields", "&terms=1&rights=1", &map).0, 400);

    // a mod: its list entry comes from its own mod_info.lua
    let m1 = mod_zip("Cool_Mod", "11111111-aaaa-bbbb-cccc-000000000001", "1.2", "one");
    let (st, j) = e.up(&e.alice, "mods", "Cool_Mod", "&terms=1&rights=1", &m1);
    assert_eq!((st, j["kind"].as_str()), (200, Some("mod")), "{}", j);
    let mod_id = j["id"].as_i64().unwrap();
    let (_, list) = call("GET", &e.api("/api/v1/mods"), Some(&e.alice), None);
    let it = &list["mods"][0];
    assert_eq!((it["uid"].as_str(), it["name"].as_str(), it["version_text"].as_str(), it["kind"].as_str()), (Some("11111111-aaaa-bbbb-cccc-000000000001"), Some("Cool_Mod Mod"), Some("1.2"), Some("mod")), "{}", it);
    assert_eq!(it["description"].as_str(), Some("does one"));
    assert_eq!(it["ui_only"].as_bool(), Some(false), "(0.9.2) it changes the game: {}", it);
    assert_eq!(call("GET", &e.api("/api/v1/mods"), Some(&e.bob), None).1["mods"].as_array().unwrap().len(), 0, "waits for an admin");
    // the same uid and version again (other files): refused; a new version: taken
    let m1b = mod_zip("Cool_Mod", "11111111-aaaa-bbbb-cccc-000000000001", "1.2", "two");
    let (st, j) = e.up(&e.alice, "mods", "Cool_Mod", "&terms=1&rights=1", &m1b);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("raise the version"), "{}", j);
    let m2 = mod_zip("Cool_Mod", "11111111-aaaa-bbbb-cccc-000000000001", "1.3", "two");
    assert_eq!(e.up(&e.alice, "mods", "Cool_Mod", "&terms=1&rights=1", &m2).0, 200);
    // no uid: refused. A mod without the terms: refused.
    let nouid = zip(&[("No_Uid/mod_info.lua", b"name = \"x\"\nversion = 1\n"), ("No_Uid/a.lua", b"x")]);
    assert_eq!(e.up(&e.alice, "mods", "No_Uid", "&terms=1&rights=1", &nouid).0, 400);
    assert_eq!(e.up(&e.alice, "mods", "Cool_Mod", "", &m1).0, 400);
    // a mod's folder has no spaces (the launcher unpacks a download into a folder of that name), and its files are inside it spelled so
    let spaced = zip(&[("Space Mod/mod_info.lua", b"uid = \"u-9\"\nname = \"s\"\nversion = 1\n"), ("Space Mod/a.lua", b"x")]);
    let (st, j) = e.up(&e.alice, "mods", "Space Mod", "&terms=1&rights=1", &spaced);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("no spaces"), "{}", j);
    let wrong_case = zip(&[("cool_case/mod_info.lua", b"uid = \"u-8\"\nname = \"s\"\nversion = 1\n"), ("cool_case/a.lua", b"x")]);
    assert_eq!(e.up(&e.alice, "mods", "Cool_Case", "&terms=1&rights=1", &wrong_case).0, 400, "the folder spelled another way");
    let withexe = zip(&[("Exe_Mod/mod_info.lua", b"uid = \"u-1\"\nname = \"e\"\nversion = 1\n"), ("Exe_Mod/hook.dll", b"MZ")]);
    assert_eq!(e.up(&e.alice, "mods", "Exe_Mod", "&terms=1&rights=1", &withexe).0, 400, "a dll");
    // the old maps list never shows a mod; approving shows it to others and downloads
    let (_, maps) = call("GET", &e.api("/api/v1/maps"), Some(&e.alice), None);
    assert_eq!(maps["maps"].as_array().unwrap().len(), 1);
    e.approve(mod_id);
    assert_eq!(call("GET", &e.api("/api/v1/mods"), Some(&e.bob), None).1["mods"].as_array().unwrap().len(), 1);
    assert_eq!(get_file(&e.api(&format!("/api/v1/mods/{}/file", mod_id)), &e.bob).unwrap(), m1);
    assert_eq!(get_file(&e.api(&format!("/api/v1/mods/{}/file", map_id)), &e.alice), Err(404), "a map isn't a mod");
    let (_, c) = call("GET", &e.api("/api/v1/status"), None, None);
    assert_eq!(c["counts"]["mods"].as_i64(), Some(1));
}

#[test]
fn lookup_by_folder_uid_and_content() {
    let e = env("v2look");
    let map = map_zip("Lookup Map", "l1");
    let mid = e.up_ok(&e.alice, "maps", "Lookup Map", &map);
    let m = mod_zip("Look_Mod", "22222222-aaaa-bbbb-cccc-000000000002", "3", "look");
    let did = e.up_ok(&e.alice, "mods", "Look_Mod", &m);
    let look = |q: &str| call("GET", &e.api(&format!("/api/v1/vault/lookup?{}", q)), Some(&e.bob), None).1;
    assert_eq!(look("kind=map&folder=Lookup%20Map")["item"], Value::Null, "waiting items aren't offered");
    e.approve(mid);
    e.approve(did);
    assert_eq!(look("kind=map&folder=Lookup%20Map")["item"]["id"].as_i64(), Some(mid));
    assert_eq!(look("kind=mod&uid=22222222-aaaa-bbbb-cccc-000000000002")["item"]["id"].as_i64(), Some(did));
    assert_eq!(look("kind=mod&uid=22222222-aaaa-bbbb-cccc-000000000002&version=3")["item"]["id"].as_i64(), Some(did));
    assert_eq!(look("kind=mod&uid=22222222-aaaa-bbbb-cccc-000000000002&version=4")["item"], Value::Null);
    let hash = e.item_content(did);
    assert_eq!(look(&format!("kind=mod&content={}", hash))["item"]["id"].as_i64(), Some(did));
    assert_eq!(look("kind=map&folder=Nothing%20Here")["hidden"], false);
    assert_eq!(call("GET", &e.api("/api/v1/vault/lookup?kind=map"), Some(&e.bob), None).0, 400);
    assert_eq!(call("GET", &e.api("/api/v1/vault/lookup?kind=zip&folder=x"), Some(&e.bob), None).0, 400);
    assert_eq!(call("GET", &e.api("/api/v1/vault/lookup?kind=map&folder=x"), None, None).0, 401);
    // hidden after a report: no item, but the lookup says it was taken out
    let (st, r) = call("POST", &e.api(&format!("/api/v1/vault/{}/report", did)), Some(&e.dave), Some(json!({"reason": "harmful", "details": "it wipes saved games"})));
    assert_eq!((st, r["hidden"].as_bool()), (200, Some(true)), "{}", r);
    let h = look("kind=mod&uid=22222222-aaaa-bbbb-cccc-000000000002");
    assert_eq!((h["item"].clone(), h["hidden"].as_bool()), (Value::Null, Some(true)));
    assert_eq!(look(&format!("kind=mod&content={}", hash))["hidden"], true);
}

impl Env {
    fn item_content(&self, id: i64) -> String {
        let (_, l) = call("GET", &self.api("/api/v1/mods"), Some(&self.carol), None);
        l["mods"].as_array().unwrap().iter().find(|m| m["id"].as_i64() == Some(id)).unwrap()["content"].as_str().unwrap().to_string()
    }
}

#[test]
fn reports_hide_counter_notices_and_strikes() {
    let e = env("v2rep");
    let a = e.up_ok(&e.alice, "maps", "Report Map", &map_zip("Report Map", "r1"));
    e.approve(a);
    let copyright = |who: &str, id: i64| {
        call("POST", &e.api(&format!("/api/v1/vault/{}/report", id)), Some(who), Some(json!({"reason": "copyright", "work": "Original Map by Someone", "contact": "owner@example.org",
            "signature": "Some One", "good_faith": true, "authorised": true, "details": "my map"})))
    };
    let rep = |who: &str, id: i64, body: Value| call("POST", &e.api(&format!("/api/v1/vault/{}/report", id)), Some(who), Some(body));
    // refused: no account, the uploader's own, a reason that isn't one, the notice's missing parts
    assert_eq!(call("POST", &e.api(&format!("/api/v1/vault/{}/report", a)), None, Some(json!({"reason": "broken"}))).0, 401);
    assert_eq!(rep(&e.alice, a, json!({"reason": "broken"})).0, 400, "its own uploader");
    assert_eq!(rep(&e.bob, a, json!({"reason": "spam"})).0, 400);
    assert_eq!(rep(&e.bob, a, json!({"reason": "copyright", "details": "x"})).0, 400, "no notice");
    assert_eq!(rep(&e.bob, a, json!({"reason": "copyright", "work": "W", "contact": "not an address", "signature": "Bob B", "good_faith": true, "authorised": true})).0, 400, "work too short / address");
    assert_eq!(rep(&e.bob, a, json!({"reason": "copyright", "work": "Original Map", "contact": "b@example.org", "signature": "Bob B", "good_faith": true, "authorised": false})).0, 400, "statements");
    assert_eq!(rep(&e.bob, a, json!({"reason": "other"})).0, 400, "other needs words");
    assert_eq!(e.status_of("maps", a), "approved", "nothing refused changed it");
    // a report that doesn't hide: broken
    let (st, j) = rep(&e.bob, a, json!({"reason": "broken", "details": "crashes on load"}));
    assert_eq!((st, j["hidden"].as_bool()), (200, Some(false)), "{}", j);
    assert_eq!(rep(&e.bob, a, json!({"reason": "broken"})).0, 409, "the same twice");
    assert_eq!(e.status_of("maps", a), "approved");
    // copyright hides at once, the uploader sees the notice, nobody else downloads it
    let (st, j) = copyright(&e.dave, a);
    assert_eq!((st, j["hidden"].as_bool()), (200, Some(true)), "{}", j);
    let rid = j["report"].as_i64().unwrap();
    assert_eq!(e.status_of("maps", a), "hidden");
    assert_eq!(call("GET", &e.api("/api/v1/maps"), Some(&e.bob), None).1["maps"].as_array().unwrap().len(), 0, "gone from the list");
    assert_eq!(get_file(&e.api(&format!("/api/v1/maps/{}/file", a)), &e.bob), Err(404));
    assert!(get_file(&e.api(&format!("/api/v1/maps/{}/file", a)), &e.alice).is_ok(), "its uploader may still get it");
    let (_, mine) = call("GET", &e.api("/api/v1/vault/mine"), Some(&e.alice), None);
    let it = &mine["items"][0];
    assert_eq!((it["status"].as_str(), it["hidden_from"].as_str()), (Some("hidden"), Some("approved")));
    let cr = it["reports"].as_array().unwrap().iter().find(|r| r["reason"] == "copyright").unwrap();
    assert_eq!((cr["signature"].as_str(), cr["contact"].as_str(), cr["work"].as_str()), (Some("Some One"), Some("owner@example.org"), Some("Original Map by Someone")), "the uploader gets the notice");
    assert!(cr.get("reporter").is_none(), "no account name");
    let broken = it["reports"].as_array().unwrap().iter().find(|r| r["reason"] == "broken").unwrap();
    assert!(broken.get("details").is_none() && broken.get("contact").is_none(), "other reports are only named: {}", broken);
    // the counter-notice: the uploader only, a copyright report only, once
    let counter = |who: &str, rid: i64| call("POST", &e.api(&format!("/api/v1/vault/{}/counter", a)), Some(who), Some(json!({"report_id": rid, "body": "I made this map myself", "name": "Alice A", "contact": "alice@example.org", "good_faith": true, "accurate": true})));
    assert_eq!(counter(&e.bob, rid).0, 403);
    let broken_id = broken["id"].as_i64().unwrap();
    assert_eq!(counter(&e.alice, broken_id).0, 400, "only a copyright notice has a counter-notice");
    assert_eq!(call("POST", &e.api(&format!("/api/v1/vault/{}/counter", a)), Some(&e.alice), Some(json!({"report_id": rid, "body": "short", "name": "Al", "contact": "a", "good_faith": true, "accurate": true}))).0, 400);
    assert_eq!(call("POST", &e.api(&format!("/api/v1/vault/{}/counter", a)), Some(&e.alice), Some(json!({"report_id": rid, "body": "I made this map myself", "name": "Alice A", "contact": "alice@example.org", "good_faith": false, "accurate": true}))).0, 400);
    assert_eq!(counter(&e.alice, rid).0, 200);
    assert_eq!(counter(&e.alice, rid).0, 409);
    // admins only
    assert_eq!(call("GET", &e.api("/api/v1/admin/vault/reports"), Some(&e.bob), None).0, 403);
    assert_eq!(call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", a)), Some(&e.bob), Some(json!({"action": "restore"}))).0, 403);
    let (_, open) = call("GET", &e.api("/api/v1/admin/vault/reports"), Some(&e.carol), None);
    let ai = &open["items"][0];
    assert_eq!((ai["id"].as_i64(), ai["strikes"].as_i64()), (Some(a), Some(0)));
    let cr = ai["reports"].as_array().unwrap().iter().find(|r| r["reason"] == "copyright").unwrap();
    assert_eq!((cr["reporter"].as_str(), cr["counter"]["name"].as_str()), (Some("Dave"), Some("Alice A")), "the admin sees both sides");
    // the old admin call can't undo a report's hiding
    assert_eq!(call("POST", &e.api(&format!("/api/v1/admin/maps/{}", a)), Some(&e.carol), Some(json!({"status": "approved"}))).0, 400);
    // restored: back to approved, the reports closed without a strike
    let (st, j) = call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", a)), Some(&e.carol), Some(json!({"action": "restore", "note": "the uploader made it"})));
    assert_eq!((st, j["strike"].as_bool(), j["strikes"].as_i64()), (200, Some(false), Some(0)), "{}", j);
    assert_eq!(e.status_of("maps", a), "approved");
    assert_eq!(call("GET", &e.api("/api/v1/maps"), Some(&e.bob), None).1["maps"].as_array().unwrap().len(), 1);
    let (_, open) = call("GET", &e.api("/api/v1/admin/vault/reports"), Some(&e.carol), None);
    assert_eq!(open["items"].as_array().unwrap().len(), 0, "no open report is left");
    // reported again by another account and removed: a strike
    let (st, j) = copyright(&e.bob, a);
    assert_eq!((st, j["hidden"].as_bool()), (200, Some(true)));
    let (st, j) = call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", a)), Some(&e.carol), Some(json!({"action": "remove"})));
    assert_eq!((st, j["strike"].as_bool(), j["strikes"].as_i64()), (200, Some(true), Some(1)), "{}", j);
    assert_eq!(e.status_of("maps", a), "removed");
    assert_eq!(call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", a)), Some(&e.carol), Some(json!({"action": "remove"}))).0, 400, "twice");
    // the same files can't come back; a changed copy can
    let (st, j) = e.up(&e.alice, "maps", "Report Map", "&terms=1&rights=1", &map_zip("Report Map", "r1"));
    assert!(st == 400 && j["error"].as_str().unwrap().contains("in the vault already"), "{}", j);
    // a second item removed on a copyright report: two strikes (distinct items); a harmful one removed: still two
    let b = e.up_ok(&e.alice, "maps", "Second Map", &map_zip("Second Map", "r2"));
    e.approve(b);
    copyright(&e.dave, b);
    let (_, j) = call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", b)), Some(&e.carol), Some(json!({"action": "remove"})));
    assert_eq!(j["strikes"].as_i64(), Some(2));
    let c = e.up_ok(&e.alice, "maps", "Third Map", &map_zip("Third Map", "r3"));
    e.approve(c);
    assert_eq!(rep(&e.bob, c, json!({"reason": "harmful", "details": "bad script"})).0, 200);
    let (_, j) = call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", c)), Some(&e.carol), Some(json!({"action": "remove"})));
    assert_eq!((j["strike"].as_bool(), j["strikes"].as_i64()), (Some(false), Some(2)), "only a copyright removal is a strike");
    // hide / restore by an admin on an item no report touched; a dismissed report
    let d = e.up_ok(&e.alice, "maps", "Fourth Map", &map_zip("Fourth Map", "r4"));
    e.approve(d);
    assert_eq!(rep(&e.bob, d, json!({"reason": "offensive", "details": "rude name"})).0, 200);
    assert_eq!(e.status_of("maps", d), "approved");
    let (st, _) = call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", d)), Some(&e.carol), Some(json!({"action": "hide"})));
    assert_eq!(st, 200);
    assert_eq!(e.status_of("maps", d), "hidden");
    call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", d)), Some(&e.carol), Some(json!({"action": "restore"})));
    assert_eq!(e.status_of("maps", d), "approved");
    assert_eq!(call("POST", &e.api(&format!("/api/v1/admin/vault/{}/action", d)), Some(&e.carol), Some(json!({"action": "melt"}))).0, 400);
    assert_eq!(call("POST", &e.api("/api/v1/admin/vault/99999/action"), Some(&e.carol), Some(json!({"action": "hide"}))).0, 404);
}

#[test]
fn report_limit_per_account_a_day() {
    let e = env("v2lim");
    let db = sc64_server::db::Db::open(&e.s.data).unwrap();
    let alice_id = db.user_id("Alice").unwrap().id;
    let mut ids = Vec::new();
    for i in 0..12 {
        let (folder, sha, content) = (format!("Limit {}", i), format!("{:064}", i + 1), format!("{:064}", 1000 + i));
        let id = db
            .add_item(&sc64_server::records::NewItem {
                kind: "map", folder: &folder, name: &folder, author: "Alice", description: "", players: 2, size: "5x5", version: 1, version_text: "", uploader: alice_id, permission: "author", note: "",
                bytes: 10, sha256: &sha, uid: "", content: &content, unpacked: 10, files: 3, terms_version: "1", licence: "",
                orig_author: "", licence_name: "", source_url: "", status: "pending",
            })
            .unwrap();
        assert!(db.set_map_status(id, "approved", ""));
        ids.push(id);
    }
    let mut codes = Vec::new();
    for id in &ids {
        let (st, _) = call("POST", &e.api(&format!("/api/v1/vault/{}/report", id)), Some(&e.bob), Some(json!({"reason": "broken", "details": "x"})));
        codes.push(st);
    }
    assert_eq!(codes.iter().filter(|c| **c == 200).count(), 10, "{:?}", codes);
    assert_eq!(&codes[10..], &[429, 429]);
}

#[test]
fn withdraw_and_the_lobby_rules() {
    let e = env("v2lobby");
    let api = |p: &str| e.api(p);
    // a lobby: Bob hosts, Dave joins
    let (_, l) = call("POST", &api("/api/v1/lobbies"), Some(&e.bob), Some(json!({"name": "Files", "map": "SCMP_009", "max_players": 4, "version": "v", "mode": 2})));
    let lid = l["lobby"]["id"].as_u64().unwrap();
    assert_eq!(call("POST", &api("/api/v1/lobbies/join"), Some(&e.dave), Some(json!({"id": lid, "client": 2, "version": "v"}))).0, 200);
    let lobby_up = |kind: &str, name: &str, body: &[u8]| call_bytes("POST", &api(&format!("/api/v1/lobbies/{}/files?kind={}&name={}", lid, kind, name.replace(' ', "%20"))), &e.bob, body);
    let lobby_get = |kind: &str, name: &str| get_file(&api(&format!("/api/v1/lobbies/{}/files?kind={}&name={}", lid, kind, name.replace(' ', "%20"))), &e.dave);

    let map = map_zip("Lobby Map", "lm");
    let m = mod_zip("Lobby_Mod", "33333333-aaaa-bbbb-cccc-000000000003", "1", "lm");
    // before an admin approves: refused (shared files are closed by default)
    assert_eq!(lobby_up("mod", "Lobby_Mod", &m).0, 400);
    let mid = e.up_ok(&e.alice, "maps", "Lobby Map", &map);
    let did = e.up_ok(&e.alice, "mods", "Lobby_Mod", &m);
    assert_eq!(lobby_up("mod", "Lobby_Mod", &m).0, 400, "a waiting mod isn't passed on");
    e.approve(mid);
    e.approve(did);
    // an approved vault mod is passed on as an approved_mods.txt one is; the map as the vault's own copy
    assert_eq!(lobby_up("mod", "Lobby_Mod", &m).0, 200);
    assert_eq!(lobby_up("map", "Lobby Map", &map).0, 200);
    assert_eq!(lobby_get("mod", "Lobby_Mod").unwrap(), m);
    assert_eq!(lobby_get("map", "Lobby Map").unwrap(), map);
    // a report that hides drops the files from the lobby at once, and nothing passes on again
    let (st, _) = call("POST", &api(&format!("/api/v1/vault/{}/report", did)), Some(&e.dave), Some(json!({"reason": "game_files", "details": "has the game's models"})));
    assert_eq!(st, 200);
    assert_eq!(lobby_get("mod", "Lobby_Mod"), Err(404), "dropped from the lobby");
    assert!(lobby_get("map", "Lobby Map").is_ok(), "the other item stays");
    let (st, j) = lobby_up("mod", "Lobby_Mod", &m);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("taken out"), "{}", j);
    // not even when an admin put its hash on the approved list
    let hash = sc64_server::safety::content_hash(&m).unwrap();
    sc64_server::safety::approve_mod(&e.s.data, &hash, "Lobby_Mod").unwrap();
    assert_eq!(lobby_up("mod", "Lobby_Mod", &m).0, 400, "taken out beats the list");
    // withdrawing a map drops it too, and only its uploader may
    assert_eq!(call("POST", &api(&format!("/api/v1/vault/{}/withdraw", mid)), Some(&e.bob), None).0, 403);
    assert_eq!(call("POST", &api(&format!("/api/v1/vault/{}/withdraw", mid)), Some(&e.alice), None).0, 200);
    assert_eq!(lobby_get("map", "Lobby Map"), Err(404));
    let (st, j) = lobby_up("map", "Lobby Map", &map);
    assert!(st == 400, "{}", j);
    assert_eq!(call("POST", &api(&format!("/api/v1/vault/{}/withdraw", mid)), Some(&e.alice), None).0, 400, "twice");
}

#[test]
fn an_older_database_migrates() {
    let dir = std::env::temp_dir().join(format!("sc64-server-test-v2mig-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    {
        // a database as 0.7.6 left it: the maps table without the new columns and the report tables, one approved map in it
        drop(sc64_server::db::Db::open(&dir).unwrap());
        let conn = rusqlite::Connection::open(dir.join("sc64.db")).unwrap();
        conn.execute_batch(
            "DROP TABLE maps; DROP TABLE vault_reports; DROP TABLE vault_counters;
             INSERT INTO users (id, name, pass, created) VALUES (1, 'Old', 'x', 1);
             CREATE TABLE maps (id INTEGER PRIMARY KEY, folder TEXT NOT NULL, name TEXT NOT NULL, author TEXT NOT NULL, description TEXT NOT NULL DEFAULT '', players INTEGER NOT NULL DEFAULT 0,
               size TEXT NOT NULL DEFAULT '', version INTEGER NOT NULL DEFAULT 1, uploader INTEGER NOT NULL, permission TEXT NOT NULL, note TEXT NOT NULL DEFAULT '', bytes INTEGER NOT NULL,
               sha256 TEXT NOT NULL UNIQUE, created INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', review TEXT NOT NULL DEFAULT '', downloads INTEGER NOT NULL DEFAULT 0, preview INTEGER NOT NULL DEFAULT 0);
             INSERT INTO maps (folder, name, author, uploader, permission, bytes, sha256, created, status) VALUES ('Old Map', 'Old Map', 'Someone', 1, 'author', 5, 'abc', 100, 'approved');",
        )
        .unwrap();
        assert!(conn.prepare("SELECT kind FROM maps").is_err(), "the old table has no kind");
        sc64_server::records::migrate(&conn).unwrap();
        // twice is fine
        sc64_server::records::migrate(&conn).unwrap();
        let (kind, status, terms, licence): (String, String, String, String) =
            conn.query_row("SELECT kind, status, terms_version, licence FROM maps", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!((kind.as_str(), status.as_str(), terms.as_str(), licence.as_str()), ("map", "approved", "", ""), "old rows stay maps");
        let credit: (String, String, String) = conn.query_row("SELECT orig_author, licence_name, source_url FROM maps", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(credit, (String::new(), String::new(), String::new()), "the credit columns are there, empty");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM vault_reports", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }
    // and the server opens it and lists the old map
    let db = sc64_server::db::Db::open(&dir).unwrap();
    let maps = db.maps(0, true, "");
    assert_eq!((maps.len(), maps[0]["folder"].as_str(), maps[0]["kind"].as_str()), (1, Some("Old Map"), Some("map")));
    assert_eq!(db.counts()["maps"].as_i64(), Some(1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn uploads_are_off_until_switched_on_and_admins_add_with_credit() {
    let e = env_with("v2off", false);
    let map = map_zip("Credit Map", "c1");
    // off (the default): a player is told so, whatever the terms; the lists and the terms answer as ever
    let (st, j) = e.up(&e.alice, "maps", "Credit Map", "&terms=1&rights=1", &map);
    assert_eq!(st, 403, "{}", j);
    assert!(j["error"].as_str().unwrap().contains("not open yet"), "{}", j);
    let m = mod_zip("Credit_Mod", "22222222-aaaa-bbbb-cccc-000000000002", "1.0", "c");
    assert_eq!(e.up(&e.alice, "mods", "Credit_Mod", "&terms=1&rights=1", &m).0, 403);
    let (st, t) = call("GET", &e.api("/api/v1/vault/terms"), Some(&e.alice), None);
    assert_eq!((st, t["uploads"].as_bool()), (200, Some(false)));
    assert_eq!(call("GET", &e.api("/api/v1/maps"), Some(&e.alice), None).0, 200);
    // an admin adds: it needs the original's author, licence and source (or credit=none for a map made here)
    let (st, j) = e.up(&e.carol, "maps", "Credit Map", "&terms=1&rights=1", &map);
    assert!(st == 400 && j["error"].as_str().unwrap().contains("licence"), "{}", j);
    let (st, j) = e.up(&e.carol, "maps", "Credit Map", "&terms=1&rights=1&orig_author=Someone&licence_name=MIT&source_url=not%20a%20link", &map);
    assert_eq!(st, 400, "a link that is no web address: {}", j);
    let credit = "&orig_author=Some%20One&licence_name=CC%20BY-SA%204.0&source_url=https://example.org/their-map";
    let (st, j) = e.up(&e.carol, "maps", "Credit Map", &format!("&terms=1&rights=1{}", credit), &map);
    assert_eq!((st, j["status"].as_str()), (200, Some("approved")), "an admin's addition is approved at once: {}", j);
    // the list shows the credit to every player
    let (_, l) = call("GET", &e.api("/api/v1/maps"), Some(&e.bob), None);
    let it = &l["maps"][0];
    assert_eq!((it["orig_author"].as_str(), it["licence_name"].as_str(), it["source_url"].as_str(), it["status"].as_str()),
               (Some("Some One"), Some("CC BY-SA 4.0"), Some("https://example.org/their-map"), Some("approved")), "{}", it);
    // a map made here: credit=none
    let own = map_zip("Own Map", "o1");
    let (st, j) = e.up(&e.carol, "maps", "Own Map", "&terms=1&rights=1&credit=none", &own);
    assert_eq!((st, j["status"].as_str()), (200, Some("approved")), "{}", j);
    // a mod too, and it downloads for a player
    let (st, j) = e.up(&e.carol, "mods", "Credit_Mod", &format!("&terms=1&rights=1{}", credit), &m);
    assert_eq!(st, 200, "{}", j);
    let mid = j["id"].as_i64().unwrap();
    let (_, l) = call("GET", &e.api("/api/v1/mods"), Some(&e.bob), None);
    assert_eq!(l["mods"][0]["source_url"].as_str(), Some("https://example.org/their-map"), "{}", l);
    assert!(get_file(&e.api(&format!("/api/v1/mods/{}/file", mid)), &e.bob).is_ok());
    // turned on: a player may upload (and waits for an admin as before)
    std::fs::write(e.s.data.join("vault_uploads_open"), "").unwrap();
    let (st, t) = call("GET", &e.api("/api/v1/vault/terms"), Some(&e.alice), None);
    assert_eq!((st, t["uploads"].as_bool()), (200, Some(true)));
    let (st, j) = e.up(&e.alice, "maps", "Player Map", "&terms=1&rights=1", &map_zip("Player Map", "p1"));
    assert_eq!((st, j["status"].as_str()), (200, Some("pending")), "{}", j);
    // and the database of an older server migrates with the credit columns (an_older_database_migrates)
}
