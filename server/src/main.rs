// sc64-server: the SupCom 64 server, and its admin commands.
//   sc64-server serve   [--data <dir>] [--http 0.0.0.0:16500] [--relay 0.0.0.0:16501] [--plain] [--live-delay SECONDS]
//                       [--per-address N]   (0.7.5) the API's connections at once from one address (64 unless said)
//   sc64-server relay   --listen 0.0.0.0:16503 --main https://<main>:16500 --main-cert <pem> --id moscow --key-file <file> [--workers N]
//                       (0.9.0) a remote relay: carries the games the main server assigns to it, holds no accounts or data
//                       [--api-listen 0.0.0.0:16502 [--api-main HOST:PORT] [--api-max N]]   (relay3) and forwards the launchers'
//                       API connections to the main server (TLS passed through; their addresses in a signed PROXY v2 header)
//   sc64-server relays  [on|off] [--data <dir>]                        (0.9.0) the remote relays, their health, the one switch
//   sc64-server relays api on|off [--data <dir>]                       (relay3) the relays' API forward taken or not
//   sc64-server invite  [count] [--note <text>] [--data <dir>]     new invite codes, one account each
//   sc64-server invites [--data <dir>]                              the codes, and who used them
//   sc64-server users   [--data <dir>]
//   sc64-server ban <name> [--days N] [--reason TEXT] / unban <name> [--data <dir>]   (no --days: for good)
//   sc64-server mute <name> [--hours N] / unmute <name>               no chat in lobbies (24 hours unless said)
//   sc64-server admin <name> on|off                                    the launcher's admin tools for that account
//   sc64-server reports [--all]  /  report-done <id>                  players' reports of one another
//   sc64-server maps [--all]  /  approve-map <id> / reject-map <id> [--note TEXT]   the map vault's waiting maps
//   sc64-server notice <text> [--minutes N]  /  notice --clear         the notice before maintenance, to everyone
//   sc64-server games [--limit N]                                      the newest online games and their results
//   sc64-server launch-stats [--days N]                                (0.8.2) how online starts ended: counts by class (30 days unless said, 0 = all)
//   sc64-server reset-code <name>                                      a one-time code (a day) the player sets a new password with
//   sc64-server crashes  /  crash <id>                                 players' crash reports, and one report's log
//   sc64-server survival-table2 [next|WEEK|off]                        Reforged Survival's Ranked weeks: from which one the new waves are played (no word: show)
//   sc64-server keygen <key file>       a new update-signing key (keep it on your own PC); prints its public half
//   sc64-server sign <key file> launcher|game <version> <file> [--notes <text>]
//                                       the file's entry for the update manifest (its SHA-256, size and signature)
//   sc64-server sign-mod <key file> <zip> --folder F --uid U --version V --url URL --content HASH --unpacked N
//                                       (0.7.2, the mod vault) a vault mod's signature for the update manifest's "mods"
//                                       (tools/vault_pack.py makes the rest of its entry; the launcher checks it:
//                                       launcher/online/src/vault.rs)
use ed25519_dalek::{Signer, SigningKey};
use sc64_server::db::{hex, unhex, Db};
use std::path::PathBuf;

fn usage() -> ! {
    eprintln!(
        "usage: sc64-server serve [--data DIR] [--http ADDR] [--relay ADDR] [--plain] [--live-delay SECONDS] [--per-address N]\n       \
         sc64-server relay --listen ADDR --main URL --main-cert PEM --id ID --key-file FILE [--workers N] [--api-listen ADDR [--api-main HOST:PORT] [--api-max N]]   (a remote relay)\n       \
         sc64-server relays [on|off | api on|off] [--data DIR]\n       \
         sc64-server invite [COUNT] [--note TEXT] | invites | users | ban NAME [--days N] [--reason T] | unban NAME   [--data DIR]\n       \
         sc64-server mute NAME [--hours N] | unmute NAME | admin NAME on|off | reports [--all] | report-done ID   [--data DIR]\n       \
         sc64-server maps [--all] | approve-map ID | reject-map ID [--note T] | notice TEXT [--minutes N] | notice --clear | games | launch-stats [--days N]   [--data DIR]\n       \
         sc64-server signup open|invite | vault-uploads on|off | shared-files approved|open | approve-mod ZIP|HASH [--name T] | mod-requests | bad-names   [--data DIR]
                sc64-server emblem NAME give|take early|contributor|tester | emblems [NAME]   [--data DIR]
                sc64-server campaign-runs [--limit N] | campaign-remove RUN [--note TEXT] | campaign-restore RUN   [--data DIR]
                sc64-server survival-table2 [next|WEEK|off]   [--data DIR]
                sc64-server keygen KEYFILE | sign KEYFILE launcher|game VERSION FILE [--notes TEXT]
                sc64-server sign-mod KEYFILE ZIP --folder F --uid U --version V --url URL --content HASH --unpacked N"
    );
    std::process::exit(2)
}

fn no_account(name: &str) -> ! {
    eprintln!("no account named {}", name);
    std::process::exit(1)
}

/// (0.9.8) The name the account called `name` has now; one it had before is found too, and said
fn now_called(db: &Db, name: &str) -> String {
    match db.user_id(name) {
        Some(u) if !u.name.eq_ignore_ascii_case(name) => {
            println!("{} is called {} now", name, u.name);
            u.name
        }
        _ => name.to_string(),
    }
}

fn fail(e: &str) -> ! {
    eprintln!("sc64-server: {}", e);
    std::process::exit(1)
}

/// A time as UTC, "2026-12-01 21:40 UTC" (the admin commands' lists)
fn stamp(t: i64) -> String {
    let (days, secs) = (t.div_euclid(86400), t.rem_euclid(86400));
    // (the civil date from the days since 1970: Howard Hinnant's days_from_civil, backwards)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02} {:02}:{:02} UTC", y, m, d, secs / 3600, secs % 3600 / 60)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned());
    let has = |name: &str| args.iter().any(|a| a == name);
    // (the words that are not options, nor an option's value)
    let mut words = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i].starts_with("--") {
            i += if matches!(args[i].as_str(), "--plain" | "--all" | "--clear") { 1 } else { 2 };
        } else {
            words.push(args[i].clone());
            i += 1;
        }
    }
    let data = PathBuf::from(opt("--data").unwrap_or_else(|| "sc64-data".into()));
    let open = || Db::open(&data).unwrap_or_else(|e| {
        eprintln!("sc64-server: {}", e);
        std::process::exit(1)
    });
    match words.first().map(String::as_str).unwrap_or("") {
        "serve" => {
            let parse = |name: &str, d: &str| opt(name).unwrap_or_else(|| d.into()).parse().unwrap_or_else(|_| usage());
            let live_delay = opt("--live-delay").map(|s| std::time::Duration::from_secs(s.parse().unwrap_or_else(|_| usage())));
            let cfg = sc64_server::Config { data: data.clone(), http: parse("--http", "0.0.0.0:16500"), relay: parse("--relay", "0.0.0.0:16501"), plain: has("--plain"), live_delay };
            // (0.7.5) the API's connections: time limits and at most this many at once from one address (src/guard.rs)
            let per_address = opt("--per-address").map(|s| s.parse::<usize>().ok().filter(|n| *n > 0).unwrap_or_else(|| usage())).unwrap_or(sc64_server::guard::PER_ADDRESS);
            let limits = sc64_server::guard::Limits { per_address, ..Default::default() };
            let rt = tokio::runtime::Runtime::new().expect("a Tokio runtime");
            rt.block_on(async {
                match sc64_server::start_with(cfg, limits).await {
                    Ok(r) => {
                        println!("sc64-server: the API on {} ({}), the relay on UDP {}, data in {}", r.http, if r.fingerprint.is_empty() { "plain HTTP" } else { "HTTPS" }, r.relay, data.display());
                        if !r.fingerprint.is_empty() {
                            println!("sc64-server: certificate SHA-256 {} (the launcher pins it)", r.fingerprint);
                        }
                    }
                    Err(e) => {
                        eprintln!("sc64-server: {}", e);
                        std::process::exit(1);
                    }
                }
                let _ = tokio::signal::ctrl_c().await;
                println!("sc64-server: stopped");
            });
        }
        // (0.9.0) a remote relay: no data folder, no database; its secret key and the main server's certificate are all it is given
        "relay" => {
            let need = |name: &str| opt(name).unwrap_or_else(|| usage());
            // (the certificate is needed for an https main server; a main server on this machine over plain http, the tests', needs none)
            let main = need("--main");
            let pin = if main.starts_with("https://") {
                let pem = std::fs::read(need("--main-cert")).unwrap_or_else(|e| fail(&format!("--main-cert: {}", e)));
                sc64_server::relaynode::pin_of_pem(&pem).unwrap_or_else(|e| fail(&e))
            } else {
                [0u8; 32]
            };
            let key = std::fs::read_to_string(need("--key-file")).ok().and_then(|t| sc64_server::remote::unhex32(&t)).unwrap_or_else(|| fail("--key-file: missing, or not 64 hex digits"));
            let workers = opt("--workers").map(|s| s.parse::<usize>().unwrap_or_else(|_| usage())).unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()).min(4));
            // (relay3) the API forward: to the main server's API port (that of --main unless --api-main names another)
            let api = opt("--api-listen").map(|l| {
                let listen = l.parse().unwrap_or_else(|_| usage());
                let to = match opt("--api-main") {
                    Some(m) => sc64_server::relayapi::main_addr(&format!("tcp://{}", m)).unwrap_or_else(|e| fail(&e)),
                    None => sc64_server::relayapi::main_addr(&main).unwrap_or_else(|e| fail(&e)),
                };
                let mut a = sc64_server::relayapi::ApiOpts::new(listen, to, key);
                if let Some(n) = opt("--api-max") {
                    a.max = n.parse::<usize>().ok().filter(|n| *n > 0).unwrap_or_else(|| usage());
                }
                a
            });
            let o = sc64_server::relaynode::Opts { listen: need("--listen").parse().unwrap_or_else(|_| usage()), main, pin, id: need("--id"), key, workers, api };
            if let Err(e) = sc64_server::relaynode::run(o) {
                fail(&e);
            }
        }
        "relays" => match words.get(1).map(String::as_str) {
            Some("api") => match words.get(2).map(String::as_str) {
                Some(w @ ("on" | "off")) => {
                    sc64_server::remote::set_api(&data, w == "on").unwrap_or_else(|e| fail(&e));
                    println!("the relays' API forward is {} (read within a few seconds; connections already open go on)", w.to_uppercase());
                }
                _ => usage(),
            },
            Some(w @ ("on" | "off")) => {
                sc64_server::remote::set_enabled(&data, w == "on").unwrap_or_else(|e| fail(&e));
                println!("remote relays are {} (the server reads the list every few seconds; games already launched keep their relay)", w.to_uppercase());
            }
            _ => print!("{}", sc64_server::remote::report(&data)),
        },
        "invite" => {
            let n = words.get(1).and_then(|s| s.parse().ok()).unwrap_or(1usize).clamp(1, 100);
            for code in open().make_invites(n, &opt("--note").unwrap_or_default()) {
                println!("{}", code);
            }
        }
        "invites" => {
            for (code, note, by) in open().invites() {
                println!("{}  {}  {}", code, by.map(|b| format!("used by {}", b)).unwrap_or_else(|| "unused".into()), note);
            }
        }
        "users" => {
            for (u, banned, _) in open().users() {
                println!("{:>5}  {}{}", u.id, u.name, if banned { "  (banned)" } else { "" });
            }
        }
        cmd @ ("ban" | "unban") => {
            let db = open();
            let name = &now_called(&db, words.get(1).unwrap_or_else(|| usage()));
            let days: i64 = opt("--days").map(|s| s.parse().unwrap_or_else(|_| usage())).unwrap_or(0);
            let done = if cmd == "ban" { db.ban(name, days, &opt("--reason").unwrap_or_default()) } else { db.set_banned(name, false) };
            if done {
                println!("{} {}{}", if cmd == "ban" { "banned" } else { "unbanned" }, name, if cmd == "ban" && days > 0 { format!(" for {} days", days) } else { String::new() });
            } else {
                no_account(name);
            }
        }
        cmd @ ("mute" | "unmute") => {
            let db = open();
            let name = &now_called(&db, words.get(1).unwrap_or_else(|| usage()));
            let hours: i64 = if cmd == "unmute" { 0 } else { opt("--hours").map(|s| s.parse().unwrap_or_else(|_| usage())).unwrap_or(24) };
            if db.mute(name, hours) {
                println!("{} {}", if hours > 0 { format!("muted for {} hours:", hours) } else { "unmuted:".into() }, name);
            } else {
                no_account(name);
            }
        }
        "admin" => {
            let (Some(name), Some(on)) = (words.get(1), words.get(2)) else { usage() };
            let db = open();
            let name = &now_called(&db, name);
            if db.set_admin(name, on == "on") {
                println!("{} is {}an admin", name, if on == "on" { "" } else { "no longer " });
            } else {
                no_account(name);
            }
        }
        // (emblems.rs) the emblems an administrator gives, and who has what
        "emblem" => {
            let (Some(name), Some(how @ ("give" | "take")), Some(kind)) = (words.get(1), words.get(2).map(String::as_str), words.get(3)) else { usage() };
            let db = open();
            let Some(u) = db.user_id(name) else { no_account(name) };
            now_called(&db, name);
            match db.give_emblem(u.id, kind, how == "give") {
                Ok(new) => println!("{} {} the emblem {}{}", u.name, if how == "give" { "has" } else { "does not have" }, kind, if new { "" } else { " (as before)" }),
                Err(e) => fail(&e),
            }
        }
        "emblems" => {
            let db = open();
            match words.get(1) {
                Some(name) => {
                    let Some(u) = db.user_id(name) else { no_account(name) };
                    for e in db.emblems(u.id) {
                        println!("{}  {} step {} ({})  since {}", u.name, e["kind"].as_str().unwrap_or(""), e["step"], e["n"], stamp(e["since"].as_i64().unwrap_or(0)));
                    }
                }
                None => {
                    for (name, kind, since) in db.emblems_given() {
                        println!("{}  {}  since {}", kind, name, stamp(since));
                    }
                }
            }
        }
        // (campaign.rs) the boards for campaign missions by time: the newest runs; one taken off the boards, or put back as not checked
        "campaign-runs" => {
            for (id, name, mission, difficulty, seconds, loaded, build, state, note, created) in open().camp_runs(opt("--limit").and_then(|n| n.parse().ok()).unwrap_or(50)) {
                println!("#{}  {}  {}  {} difficulty {}  {} s{}  {}  {}{}", id, stamp(created), name, mission, difficulty, seconds, if loaded { " (from a save)" } else { "" }, build, state,
                         if note.is_empty() { String::new() } else { format!(": {}", note) });
            }
        }
        // (survival.rs) the first Ranked week on the new waves (wave table 2): shown, set to the coming Monday's or a later week, or taken back
        "survival-table2" => {
            use sc64_server::survival::week_start;
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let (this, table, from) = open().survival_table2(words.get(1).map(String::as_str), t).unwrap_or_else(|e| fail(&e));
            println!("this week: {} (from {}), wave table {}", this, stamp(week_start(this)), table);
            match from {
                Some(w) => println!("wave table 2 from week {} (from {})", w, stamp(week_start(w))),
                None => println!("no week is set for wave table 2: Ranked stays on table 1"),
            }
        }
        "campaign-remove" | "campaign-restore" => {
            let Some(id) = words.get(1).and_then(|n| n.parse::<i64>().ok()) else { usage() };
            let remove = words[0] == "campaign-remove";
            let note = if remove { opt("--note").unwrap_or_else(|| "removed by an administrator".into()) } else { String::new() };
            if !open().set_camp_run(id, if remove { sc64_server::survival::REJECTED } else { sc64_server::survival::NOT_CHECKED }, &note, "") {
                fail("no such run (see campaign-runs)");
            }
            println!("run {} {}", id, if remove { "is off the boards" } else { "is back on the boards, not checked" });
        }
        "reports" => {
            for r in open().reports(has("--all")) {
                println!("#{}  {}  {} reported {}: {}{}", r["id"], stamp(r["created"].as_i64().unwrap_or(0)), r["by"].as_str().unwrap_or(""), r["about"].as_str().unwrap_or(""),
                         r["reason"].as_str().unwrap_or(""), if r["done"] == true { "  (done)" } else { "" });
                if !r["context"].as_str().unwrap_or("").is_empty() {
                    println!("      in {}", r["context"].as_str().unwrap_or(""));
                }
                for line in r["chat"].as_str().unwrap_or("").lines() {
                    println!("      | {}", line);
                }
            }
        }
        "report-done" => {
            let id = words.get(1).and_then(|s| s.parse().ok()).unwrap_or_else(|| usage());
            if !open().report_done(id) {
                eprintln!("no report #{}", id);
                std::process::exit(1);
            }
            println!("report #{} done", id);
        }
        "maps" => {
            let db = open();
            for m in db.items(0, true, "", "") {
                if !has("--all") && m["status"] != "pending" {
                    continue;
                }
                println!("#{}  {} {}  {} ({}) by {}, sent by {}  [{}]  {}: {}  {} KB", m["id"], m["kind"].as_str().unwrap_or("map"), m["status"].as_str().unwrap_or(""), m["name"].as_str().unwrap_or(""),
                         m["folder"].as_str().unwrap_or(""), m["author"].as_str().unwrap_or(""), m["uploader"].as_str().unwrap_or(""), stamp(m["created"].as_i64().unwrap_or(0)),
                         if m["permission"] == "author" { "made it themselves" } else { "the author allows it" }, m["note"].as_str().unwrap_or(""), m["bytes"].as_i64().unwrap_or(0) / 1024);
            }
        }
        cmd @ ("approve-map" | "reject-map") => {
            let id = words.get(1).and_then(|s| s.parse().ok()).unwrap_or_else(|| usage());
            let status = if cmd == "approve-map" { "approved" } else { "rejected" };
            if !open().set_map_status(id, status, &opt("--note").unwrap_or_default()) {
                eprintln!("no map #{}", id);
                std::process::exit(1);
            }
            println!("map #{} {}", id, status);
        }
        // (0.6.0) the safety switches and the mods a lobby may pass on (src/safety.rs)
        "signup" => {
            let marker = data.join("open_signup");
            match words.get(1).map(String::as_str) {
                Some("open") => {
                    std::fs::write(&marker, "").unwrap_or_else(|e| fail(&e.to_string()));
                    println!("sign-up is open: no invite code needed (at most {} new accounts an address a day)", sc64_server::safety::SIGNUPS_PER_DAY);
                }
                Some("invite") => {
                    let _ = std::fs::remove_file(&marker);
                    println!("sign-up needs an invite code");
                }
                _ => println!("sign-up is {}", if sc64_server::safety::open_signup(&data) { "open" } else { "by invite code" }),
            }
        }
        "vault-uploads" => {
            let marker = data.join("vault_uploads_open");
            match words.get(1).map(String::as_str) {
                Some("on") => {
                    std::fs::write(&marker, "").unwrap_or_else(|e| fail(&e.to_string()));
                    println!("players may upload maps and mods to the vault (an admin looks at each before others see it)");
                }
                Some("off") => {
                    let _ = std::fs::remove_file(&marker);
                    println!("the vault takes additions from admins only (players can still list and download)");
                }
                _ => println!("the vault takes additions from {}", if sc64_server::safety::vault_uploads_open(&data) { "players and admins" } else { "admins only" }),
            }
        }
        "shared-files" => {
            let marker = data.join("shared_files_open");
            match words.get(1).map(String::as_str) {
                Some("open") => {
                    std::fs::write(&marker, "").unwrap_or_else(|e| fail(&e.to_string()));
                    println!("lobbies pass on any map or mod their host has (scripts that run on the joiners' computers)");
                }
                Some("approved") => {
                    let _ = std::fs::remove_file(&marker);
                    println!("lobbies pass on maps from the vault and approved mods only");
                }
                _ => println!("lobbies pass on {}", if sc64_server::safety::shared_files_open(&data) { "any map or mod" } else { "vault maps and approved mods only" }),
            }
        }
        "approve-mod" => {
            let what = words.get(1).cloned().unwrap_or_else(|| usage());
            let (hash, name) = if std::path::Path::new(&what).is_file() {
                let zip = std::fs::read(&what).unwrap_or_else(|e| fail(&e.to_string()));
                let h = sc64_server::safety::content_hash(&zip).unwrap_or_else(|e| fail(&e));
                (h, std::path::Path::new(&what).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default())
            } else {
                let name = sc64_server::safety::mod_requests(&data).into_iter().find(|r| r.0 == what.to_ascii_lowercase()).map(|r| r.1).unwrap_or_default();
                (what.to_ascii_lowercase(), name)
            };
            let name = opt("--name").unwrap_or(name);
            sc64_server::safety::approve_mod(&data, &hash, &name).unwrap_or_else(|e| fail(&e));
            let _ = std::fs::remove_file(data.join("mod_requests").join(format!("{}.zip", hash)));
            let _ = std::fs::remove_file(data.join("mod_requests").join(format!("{}.txt", hash)));
            println!("approved: {}  {}", hash, name);
        }
        "bad-names" => {
            // (0.7.0: the accounts made before the cuss filter whose names it would refuse; an admin bans or keeps them)
            let db = open();
            let w = sc64_server::words::words(&data);
            let names = db.user_names();
            let caught: Vec<&String> = names.iter().filter(|n| w.bad_name(n)).collect();
            println!("{} of {} names would be refused now{}", caught.len(), names.len(), if caught.is_empty() { "" } else { ":" });
            for n in caught {
                println!("  {}", n);
            }
        }
        "mod-requests" => {
            let list = sc64_server::safety::mod_requests(&data);
            if list.is_empty() {
                println!("no mod is waiting");
            }
            for (hash, name, bytes) in list {
                println!("{}  {}  {} bytes  (the zip: {})", hash, name, bytes, data.join("mod_requests").join(format!("{}.zip", hash)).display());
            }
        }
        "notice" => {
            if has("--clear") {
                sc64_server::more::write_notice(&data, None).unwrap_or_else(|e| fail(&e));
                println!("the notice is taken away (the server stops showing it within 5 seconds)");
            } else {
                let text = words.get(1).cloned().unwrap_or_else(|| usage());
                let minutes: i64 = opt("--minutes").map(|s| s.parse().unwrap_or_else(|_| usage())).unwrap_or(0);
                let now = sc64_server::db::now();
                let n = sc64_server::more::Notice { text, at: if minutes > 0 { now + minutes * 60 } else { 0 }, set: now };
                sc64_server::more::write_notice(&data, Some(&n)).unwrap_or_else(|e| fail(&e));
                println!("the notice is set (every launcher shows it within a minute): {}", n.line());
            }
        }
        "reset-code" => {
            let db = open();
            let name = &now_called(&db, words.get(1).unwrap_or_else(|| usage()));
            match db.reset_code(name) {
                Some(code) => println!("{} sets a new password with the code {} (good for a day, once): the launcher's sign-in, Forgot your password?", name, code),
                None => no_account(name),
            }
        }
        "crashes" => {
            for c in open().crashes() {
                println!("#{}  {}  {}  game {}  launcher {}  {} KB  {}", c["id"], stamp(c["created"].as_i64().unwrap_or(0)), c["by"].as_str().unwrap_or(""),
                         c["build"].as_str().unwrap_or(""), c["launcher"].as_str().unwrap_or(""), c["size"].as_i64().unwrap_or(0) / 1024, c["note"].as_str().unwrap_or(""));
            }
        }
        "crash" => {
            let id: i64 = words.get(1).and_then(|s| s.parse().ok()).unwrap_or_else(|| usage());
            match std::fs::read_to_string(data.join("crashes").join(format!("{}.txt", id))) {
                Ok(t) => print!("{}", t),
                Err(_) => fail(&format!("no crash report #{}", id)),
            }
        }
        "games" => {
            let limit = opt("--limit").and_then(|s| s.parse().ok()).unwrap_or(20);
            for g in open().games(None, limit) {
                let armies: Vec<String> = g["armies"].as_array().cloned().unwrap_or_default().iter()
                    .map(|a| format!("{}{}", a["name"].as_str().unwrap_or(""), if a["result"].as_str().unwrap_or("").is_empty() { String::new() } else { format!(" ({})", a["result"].as_str().unwrap_or("")) }))
                    .collect();
                println!("#{}  {}  {} on {}  {}  {}{}  {}", g["id"], stamp(g["started"].as_i64().unwrap_or(0)), g["name"].as_str().unwrap_or(""), g["map"].as_str().unwrap_or(""),
                         g["status"].as_str().unwrap_or(""), if g["rated"] == true { "rated" } else { "unrated" },
                         if g["why"].as_str().unwrap_or("").is_empty() { String::new() } else { format!(" ({})", g["why"].as_str().unwrap_or("")) }, armies.join(", "));
            }
        }
        "launch-stats" => {
            let days: i64 = opt("--days").and_then(|s| s.parse().ok()).unwrap_or(30).clamp(0, 3650);
            let since = if days == 0 { 0 } else { sc64_server::db::now() - days * 86_400 };
            let v = sc64_server::launchlog::stats(&data.join(sc64_server::launchlog::FILE), since);
            print!("{}", sc64_server::launchlog::report(&v));
        }
        "keygen" => {
            let path = PathBuf::from(words.get(1).unwrap_or_else(|| usage()));
            if path.exists() {
                eprintln!("{} exists: not written over", path.display());
                std::process::exit(1);
            }
            let key = SigningKey::generate(&mut rand::rngs::OsRng);
            std::fs::write(&path, hex(&key.to_bytes())).expect("the key file");
            println!("public key {}", hex(&key.verifying_key().to_bytes()));
        }
        "sign" => {
            // The update manifest's entry for a file: its size, SHA-256 and the key's signature over the statement
            // "sc64-update\n<kind>\n<version>\n<sha256>\n<bytes>" (the launcher checks it: launcher/online update.rs)
            let (Some(keyfile), Some(kind), Some(version), Some(file)) = (words.get(1), words.get(2), words.get(3), words.get(4)) else { usage() };
            if kind != "launcher" && kind != "game" {
                usage();
            }
            let bytes = unhex(std::fs::read_to_string(keyfile).expect("the key file").trim()).filter(|b| b.len() == 32).expect("a 32-byte key in hex");
            let key = SigningKey::from_bytes(&bytes.try_into().unwrap());
            let content = std::fs::read(file).expect("the file to sign");
            let sha = hex(&<sha2::Sha256 as sha2::Digest>::digest(&content));
            let statement = format!("sc64-update\n{}\n{}\n{}\n{}", kind, version, sha, content.len());
            let name = std::path::Path::new(file).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            println!(
                "{}",
                serde_json::json!({ "version": version, "file": name, "sha256": sha, "bytes": content.len(), "sig": hex(&key.sign(statement.as_bytes()).to_bytes()),
                                    "notes": opt("--notes").unwrap_or_default() })
            );
        }
        "sign-mod" => {
            // (0.7.2, 2026-12-09 night: the mod vault) A vault mod's entry for the update manifest's "mods": the zip's
            // SHA-256 and size (read here, as `sign` reads a file) and the key's signature over the statement
            // "sc64-vault-mod\n<folder>\n<uid>\n<version>\n<sha256>\n<bytes>\n<content>\n<unpacked>\n<url>" (the
            // launcher checks it: launcher/online/src/vault.rs). The content hash and the unpacked size are given (the
            // vault tool, tools/vault_pack.py, works them out from the mod's folder and the zip).
            let (Some(keyfile), Some(file)) = (words.get(1), words.get(2)) else { usage() };
            let need = |name: &str| opt(name).unwrap_or_else(|| usage());
            let (folder, uid, version, url, content) = (need("--folder"), need("--uid"), need("--version"), need("--url"), need("--content").to_ascii_lowercase());
            let unpacked: u64 = need("--unpacked").parse().unwrap_or_else(|_| usage());
            let plain = |s: &str, max: usize| !s.is_empty() && s.len() <= max && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
            if !plain(&folder, 64) || folder.starts_with('.') || folder.contains("..") || !plain(&uid, 80) || !plain(&version, 20) {
                fail("the folder, uid and version are plain names (letters, digits, ._-)");
            }
            if !url.starts_with("https://") || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
                fail("the address is an https one");
            }
            if content.len() != 64 || !content.chars().all(|c| c.is_ascii_hexdigit()) || unpacked == 0 {
                fail("the content hash is 64 hex digits and the unpacked size more than 0");
            }
            let bytes = unhex(std::fs::read_to_string(keyfile).expect("the key file").trim()).filter(|b| b.len() == 32).expect("a 32-byte key in hex");
            let key = SigningKey::from_bytes(&bytes.try_into().unwrap());
            let zip = std::fs::read(file).expect("the zip to sign");
            let sha = hex(&<sha2::Sha256 as sha2::Digest>::digest(&zip));
            let statement = format!("sc64-vault-mod\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}", folder, uid, version, sha, zip.len(), content, unpacked, url);
            let name = std::path::Path::new(file).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            println!(
                "{}",
                serde_json::json!({ "folder": folder, "uid": uid, "version": version, "url": url, "file": name, "sha256": sha, "bytes": zip.len(),
                                    "content": content, "unpacked": unpacked, "sig": hex(&key.sign(statement.as_bytes()).to_bytes()) })
            );
        }
        _ => usage(),
    }
}
