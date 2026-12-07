// Server 0.7.0 end to end on this PC (plain HTTP, a scratch data folder): the Reforged chat, private chats of two or
// more (friends or not), lines waited for, unread counts, the cuss filter (lines and names), blocks, mutes, leaving,
// and the pace limit.
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{Duration, Instant};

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

fn texts(v: &Value) -> Vec<String> {
    v["lines"].as_array().unwrap().iter().map(|l| l["text"].as_str().unwrap().to_string()).collect()
}

#[test]
fn chat_end_to_end() {
    let s = start("chat");
    let codes = sc64_server::db::Db::open(&s.data).unwrap().make_invites(6, "test");
    let api = |p: &str| format!("{}{}", s.base, p);
    let signup = |i: usize, name: &str| call("POST", &api("/api/v1/signup"), None, Some(json!({"invite": codes[i], "name": name, "password": format!("{}-secret", name)})));
    let token = |r: (u16, Value)| r.1["token"].as_str().unwrap_or_else(|| panic!("no token: {}", r.1)).to_string();

    // --- names: the cuss filter refuses them, and the code isn't spent ---
    let (st, r) = signup(0, "BigAss");
    assert_eq!(st, 400, "{}", r);
    assert!(r["error"].as_str().unwrap().contains("isn't allowed"), "{}", r);
    assert_eq!(signup(0, "Sh1tLord").0, 400);
    let (ann, ben, cy, dee) = (token(signup(0, "Ann")), token(signup(1, "Ben")), token(signup(2, "Cyd")), token(signup(3, "Dee")));

    // --- the Reforged chat: everyone's, the filter stars words ---
    let (st, o) = call("GET", &api("/api/v1/chat"), Some(&ben), None);
    assert_eq!(st, 200, "{}", o);
    assert_eq!((o["rooms"][0]["id"].as_i64(), o["rooms"][0]["kind"].as_str()), (Some(0), Some("global")));
    assert!(o["online"].as_array().unwrap().iter().any(|p| p["name"] == "Ben"), "{}", o);
    let s0 = o["seq"].as_i64().unwrap();
    let (st, r) = call("POST", &api("/api/v1/chat/rooms/0/messages"), Some(&ann), Some(json!({"text": "hello, what the fuck"})));
    assert_eq!(st, 200, "{}", r);
    assert_eq!(r["line"]["text"], "hello, what the ****");
    assert_eq!(r["line"]["name"], "Ann");
    let (_, e) = call("GET", &api(&format!("/api/v1/chat/events?after={}&wait=5", s0)), Some(&ben), None);
    assert_eq!(texts(&e), vec!["hello, what the ****"]);
    let s1 = e["seq"].as_i64().unwrap();
    assert!(s1 > s0);
    assert_eq!(call("POST", &api("/api/v1/chat/rooms/0/messages"), Some(&ann), Some(json!({"text": "   "}))).0, 400);

    // --- a line waited for: the long poll wakes when it is said ---
    let url = api(&format!("/api/v1/chat/events?after={}&wait=20", s1));
    let ben2 = ben.clone();
    let waiting = std::thread::spawn(move || {
        let t = Instant::now();
        (call("GET", &url, Some(&ben2), None).1, t.elapsed())
    });
    std::thread::sleep(Duration::from_millis(400));
    call("POST", &api("/api/v1/chat/rooms/0/messages"), Some(&cy), Some(json!({"text": "gg"})));
    let (e, took) = waiting.join().unwrap();
    assert_eq!(texts(&e), vec!["gg"], "{} after {:?}", e, took);
    assert!(took < Duration::from_secs(5), "woke after {:?}", took);
    let (_, h) = call("GET", &api("/api/v1/chat/rooms/0/messages"), Some(&dee), None);
    assert_eq!(texts(&h), vec!["hello, what the ****", "gg"]);

    // --- private chats: two (the same one again), and a group of three ---
    let (st, r) = call("POST", &api("/api/v1/chat/rooms"), Some(&ann), Some(json!({"names": ["Ben"]})));
    assert_eq!(st, 200, "{}", r);
    let pair = r["room"].as_i64().unwrap();
    let (_, r) = call("POST", &api("/api/v1/chat/rooms"), Some(&ben), Some(json!({"names": ["ann"]})));
    assert_eq!((r["room"].as_i64(), r["existing"].as_bool()), (Some(pair), Some(true)), "the two's own chat again");
    assert_eq!(call("POST", &api("/api/v1/chat/rooms"), Some(&ann), Some(json!({"names": ["Nobody"]}))).0, 404);
    assert_eq!(call("POST", &api("/api/v1/chat/rooms"), Some(&ann), Some(json!({"names": ["Ann"]}))).0, 400);
    let (_, r) = call("POST", &api("/api/v1/chat/rooms"), Some(&ann), Some(json!({"names": ["Ben", "Cyd"]})));
    let group = r["room"].as_i64().unwrap();
    assert_ne!(group, pair);
    let (_, o) = call("GET", &api("/api/v1/chat"), Some(&ben), None);
    let g = o["rooms"].as_array().unwrap().iter().find(|x| x["id"].as_i64() == Some(group)).unwrap().clone();
    assert_eq!(g["members"].as_array().unwrap().len(), 3);
    assert_eq!(g["unread"], 0, "the server's own line isn't counted");
    let ref_seq = o["seq"].as_i64().unwrap();
    call("POST", &api(&format!("/api/v1/chat/rooms/{}/messages", group)), Some(&ann), Some(json!({"text": "hi all"})));
    let (_, o) = call("GET", &api("/api/v1/chat"), Some(&ben), None);
    let g = o["rooms"].as_array().unwrap().iter().find(|x| x["id"].as_i64() == Some(group)).unwrap().clone();
    assert_eq!(g["unread"], 1);
    assert_eq!(o["rooms"][1]["id"].as_i64(), Some(group), "the chat with the newest line first");
    call("POST", &api(&format!("/api/v1/chat/rooms/{}/read", group)), Some(&ben), Some(json!({"to": o["seq"]})));
    let (_, o) = call("GET", &api("/api/v1/chat"), Some(&ben), None);
    assert_eq!(o["rooms"][1]["unread"], 0);
    let (_, h) = call("GET", &api(&format!("/api/v1/chat/rooms/{}/messages", group)), Some(&cy), None);
    assert_eq!(texts(&h), vec!["Ann started this chat with Ben and Cyd", "hi all"]);

    // --- outsiders: neither read nor said, nor told; then brought in, from then on ---
    assert_eq!(call("GET", &api(&format!("/api/v1/chat/rooms/{}/messages", group)), Some(&dee), None).0, 403);
    assert_eq!(call("POST", &api(&format!("/api/v1/chat/rooms/{}/messages", group)), Some(&dee), Some(json!({"text": "hey"}))).0, 403);
    let (_, e) = call("GET", &api(&format!("/api/v1/chat/events?after={}&wait=0", ref_seq)), Some(&dee), None);
    assert!(texts(&e).is_empty(), "{}", e);
    let (st, r) = call("POST", &api(&format!("/api/v1/chat/rooms/{}/invite", group)), Some(&cy), Some(json!({"name": "Dee"})));
    assert_eq!(st, 200, "{}", r);
    assert_eq!(call("POST", &api(&format!("/api/v1/chat/rooms/{}/invite", group)), Some(&cy), Some(json!({"name": "Dee"}))).0, 400, "in it already");
    let (_, e) = call("GET", &api(&format!("/api/v1/chat/events?after={}&wait=0", ref_seq)), Some(&dee), None);
    assert_eq!(texts(&e), vec!["Cyd brought Dee into the chat"]);
    let (_, h) = call("GET", &api(&format!("/api/v1/chat/rooms/{}/messages", group)), Some(&dee), None);
    assert_eq!(texts(&h), vec!["Cyd brought Dee into the chat"], "not the lines from before");
    assert_eq!(call("POST", &api("/api/v1/chat/rooms/0/invite"), Some(&cy), Some(json!({"name": "Dee"}))).0, 400);

    // --- blocks: the blocked player's lines hidden, and no new chats with them ---
    let (st, r) = call("POST", &api("/api/v1/chat/block"), Some(&ben), Some(json!({"name": "Ann"})));
    assert_eq!(st, 200, "{}", r);
    let (_, o) = call("GET", &api("/api/v1/chat"), Some(&ben), None);
    assert_eq!(o["blocked"], json!(["Ann"]));
    let before = o["seq"].as_i64().unwrap();
    call("POST", &api("/api/v1/chat/rooms/0/messages"), Some(&ann), Some(json!({"text": "can you see me"})));
    let (_, e) = call("GET", &api(&format!("/api/v1/chat/events?after={}&wait=0", before)), Some(&ben), None);
    assert!(texts(&e).is_empty(), "{}", e);
    let (_, e) = call("GET", &api(&format!("/api/v1/chat/events?after={}&wait=0", before)), Some(&cy), None);
    assert_eq!(texts(&e), vec!["can you see me"]);
    let (st, r) = call("POST", &api("/api/v1/chat/rooms"), Some(&ann), Some(json!({"names": ["Ben"]})));
    assert_eq!(st, 400, "{}", r);
    assert!(r["error"].as_str().unwrap().contains("isn't taking chats"), "{}", r);
    let (_, r) = call("POST", &api("/api/v1/chat/rooms"), Some(&dee), Some(json!({"names": ["Ann"]})));
    let da = r["room"].as_i64().unwrap();
    assert_eq!(call("POST", &api(&format!("/api/v1/chat/rooms/{}/invite", da)), Some(&ann), Some(json!({"name": "Ben"}))).0, 400);
    call("POST", &api("/api/v1/chat/block"), Some(&ben), Some(json!({"name": "Ann", "block": false})));
    let (_, o) = call("GET", &api("/api/v1/chat"), Some(&ben), None);
    assert_eq!(o["blocked"], json!([]));

    // --- leaving: told to the rest; the last one out ends it; the Reforged chat can't be left ---
    assert_eq!(call("POST", &api(&format!("/api/v1/chat/rooms/{}/leave", group)), Some(&cy), None).0, 200);
    let (_, h) = call("GET", &api(&format!("/api/v1/chat/rooms/{}/messages", group)), Some(&ann), None);
    assert_eq!(texts(&h).last().map(String::as_str), Some("Cyd left the chat"));
    assert_eq!(call("GET", &api(&format!("/api/v1/chat/rooms/{}/messages", group)), Some(&cy), None).0, 403);
    assert_eq!(call("POST", &api("/api/v1/chat/rooms/0/leave"), Some(&cy), None).0, 400);
    call("POST", &api(&format!("/api/v1/chat/rooms/{}/leave", da)), Some(&dee), None);
    call("POST", &api(&format!("/api/v1/chat/rooms/{}/leave", da)), Some(&ann), None);
    assert_eq!(call("GET", &api(&format!("/api/v1/chat/rooms/{}/messages", da)), Some(&ann), None).0, 403);

    // --- a mute, and the pace limit ---
    assert!(sc64_server::db::Db::open(&s.data).unwrap().mute("Dee", 2));
    let (st, r) = call("POST", &api("/api/v1/chat/rooms/0/messages"), Some(&dee), Some(json!({"text": "hi"})));
    assert_eq!(st, 403, "{}", r);
    assert!(r["error"].as_str().unwrap().contains("muted"), "{}", r);
    for i in 0..5 {
        assert_eq!(call("POST", &api("/api/v1/chat/rooms/0/messages"), Some(&ben), Some(json!({"text": format!("line {}", i)}))).0, 200, "line {}", i);
    }
    let (st, r) = call("POST", &api("/api/v1/chat/rooms/0/messages"), Some(&ben), Some(json!({"text": "one too many"})));
    assert_eq!(st, 429, "{}", r);

    // --- a launcher with nothing yet starts from now ---
    let (_, e) = call("GET", &api("/api/v1/chat/events"), Some(&ann), None);
    assert!(e["seq"].as_i64().unwrap() > 0 && texts(&e).is_empty());
    let (_, e) = call("GET", &api("/api/v1/chat/events?after=999999"), Some(&ann), None);
    assert_eq!(e["resync"], true);

    // --- old lines let go: nothing yet ---
    let db = sc64_server::db::Db::open(&s.data).unwrap();
    assert_eq!(db.chat_prune(), 0);
}
