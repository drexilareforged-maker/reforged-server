// (server 0.9.6) The bridge between the main relay and a remote one, for a SPLIT game: some members reach only the main relay,
// some only the remote one (Moscow), so no single relay reaches everybody (remote.rs `choose_split`). The members on the
// main side use the main relay alone, those on the remote side the remote relay, each as in any game; this file joins the two.
//
// For every main-side member of a split game this server holds one UDP socket, the member's LEG, connected to the remote
// relay and bound there with THAT MEMBER'S remote ticket. The remote relay so believes that the member sits here, and needs no
// change for it:
//   main-side A -> remote-side B: A's DATA (main ticket) comes to the main relay (relay.rs), which sends it on through A's
//     leg as DATA with A's remote ticket; the remote relay hands it to B as FROM A.
//   B -> A: the remote relay hands B's DATA to A's leg as FROM B; it goes on, as it is, from the main relay's own socket to
//     where A's launcher last bound (a launcher drops packets from any other address).
//
// Which legs there are is not kept by hand: `wanted` reads it from the lobbies (a split game that is starting or under way,
// its main-side members who are in it now, their remote tickets), and `run` opens and closes sockets until the table is
// that, at once when the lobbies say that something changed (Legs::look) and once a second anyway. So a lobby that closes, a
// start that is cancelled and a member who leaves cannot leave a socket behind, and one who comes back gets a leg again.
//
// Locks: the lobbies first, then the table; never the table and then the lobbies, and neither across an await.
use crate::lobby::Lobbies;
use crate::relay::{Stats, BIND, BOUND, DATA, FROM, MAGIC, MAX_PAYLOAD};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

/// Legs at most, over all games (each a socket and a small task: this server has one CPU and 1 GB). A game that would need
/// more than are left is not split: it goes as it did before 0.9.6.
pub const MAX_LEGS: usize = 256;
/// A leg binds this often until the remote relay answers (and again when it has gone quiet), then this often
pub const BIND_FAST: Duration = Duration::from_millis(500);
pub const BIND_STEADY: Duration = Duration::from_secs(2);
/// A leg not heard from for this long is not up (it is answered every BIND_STEADY). Below the launchers' own 8 s.
pub const UP_FOR: Duration = Duration::from_secs(6);

/// (lobby, member)
pub type Key = (u64, i64);

/// What a leg is made from: the member's ticket at the remote relay, and that relay's address
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub ticket: [u8; 16],
    pub remote: SocketAddrV4,
}

pub struct Leg {
    pub want: Want,
    sock: UdpSocket,
    made: Instant,
    /// milliseconds after `made` when the remote relay was last heard from, plus one (0: never)
    heard: AtomicU64,
}

impl Leg {
    // (a relay on this PC, the tests': this PC's loopback only, so that no firewall asks)
    fn open(want: Want) -> std::io::Result<Leg> {
        let ip = if want.remote.ip().is_loopback() { Ipv4Addr::LOCALHOST } else { Ipv4Addr::UNSPECIFIED };
        let s = std::net::UdpSocket::bind((ip, 0))?;
        s.connect(want.remote)?;
        s.set_nonblocking(true)?;
        Ok(Leg { want, sock: UdpSocket::from_std(s)?, made: Instant::now(), heard: AtomicU64::new(0) })
    }

    fn note_heard(&self) {
        self.heard.store(self.made.elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
    }

    /// The remote relay answers this leg now
    pub fn up(&self) -> bool {
        match self.heard.load(Ordering::Relaxed) {
            0 => false,
            h => self.made.elapsed().saturating_sub(Duration::from_millis(h - 1)) < UP_FOR,
        }
    }

    /// The remote relay has answered it at least once: BOUND, or a packet for its member (it then knows this leg's ticket)
    pub fn was_bound(&self) -> bool {
        self.heard.load(Ordering::Relaxed) != 0
    }

    // (a connected socket gives an earlier send's "port unreachable" as this send's error, and does not send: once more then)
    fn send(&self, pkt: &[u8]) -> bool {
        match self.sock.try_send(pkt) {
            Err(e) if e.kind() != std::io::ErrorKind::WouldBlock && crate::guard::passing(&e) => self.sock.try_send(pkt).is_ok(),
            r => r.is_ok(),
        }
    }

    /// The leg's member's game packet for `to`; `out` is the caller's buffer. Never waits: a full socket drops the packet.
    pub fn forward(&self, to: u32, payload: &[u8], out: &mut Vec<u8>) -> bool {
        out.clear();
        out.extend_from_slice(MAGIC);
        out.push(DATA);
        out.extend_from_slice(&self.want.ticket);
        out.extend_from_slice(&to.to_le_bytes());
        out.extend_from_slice(payload);
        self.send(out)
    }
}

struct Held {
    leg: Arc<Leg>,
    task: tokio::task::AbortHandle,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The legs open now. The lobbies hold it too (Lobbies::legs), to say when something changed and to count for the log.
#[derive(Default)]
pub struct Legs {
    table: Mutex<HashMap<Key, Held>>,
    changed: tokio::sync::Notify,
}

impl Legs {
    /// Something about the lobbies' games changed: `run` compares now, not at its next second
    pub fn look(&self) {
        self.changed.notify_one();
    }

    pub fn get(&self, lobby: u64, user: i64) -> Option<Arc<Leg>> {
        self.table.lock().unwrap().get(&(lobby, user)).map(|h| h.leg.clone())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.table.lock().unwrap().len()
    }

    /// How many legs lobby `lobby` has, and how many of them the remote relay has answered
    pub fn count(&self, lobby: u64) -> (usize, usize) {
        let t = self.table.lock().unwrap();
        let mine = t.iter().filter(|(k, _)| k.0 == lobby);
        mine.fold((0, 0), |(all, bound), (_, h)| (all + 1, bound + h.leg.was_bound() as usize))
    }
}

/// The legs of the split games now, with those of members who left and may come back (so that `wanted` never passes MAX_LEGS)
pub fn reserved(l: &Lobbies) -> usize {
    l.map.values().filter(|x| !x.closed && (x.starting || x.in_game)).filter_map(|x| x.game_relay.as_ref()?.split.as_ref()).map(|s| s.main_side.len()).sum()
}

/// The legs there should be now
pub fn wanted(l: &Lobbies) -> HashMap<Key, Want> {
    let mut out = HashMap::new();
    for lobby in l.map.values().filter(|x| !x.closed && (x.starting || x.in_game)) {
        let Some(g) = &lobby.game_relay else { continue };
        let Some(s) = &g.split else { continue };
        for m in lobby.members.iter().filter(|m| s.main_side.contains(&m.user.id)) {
            if let Some(ticket) = g.tickets.get(&m.user.id) {
                out.insert((lobby.id, m.user.id), Want { ticket: *ticket, remote: s.addr });
            }
        }
    }
    out
}

/// Keeps the table as `wanted` says, for as long as the server runs. `main` is the main relay's own socket.
pub async fn run(main: Arc<UdpSocket>, lobbies: Arc<Mutex<Lobbies>>, stats: Arc<Mutex<Stats>>) {
    let legs = lobbies.lock().unwrap().legs.clone();
    let mut failed = crate::guard::Throttle::new(crate::guard::SAY_EVERY);
    loop {
        let want = wanted(&lobbies.lock().unwrap());
        {
            let mut t = legs.table.lock().unwrap();
            t.retain(|k, h| want.get(k) == Some(&h.leg.want) && !h.task.is_finished());
            for (key, w) in want {
                if t.contains_key(&key) {
                    continue;
                }
                match Leg::open(w) {
                    Ok(leg) => {
                        let leg = Arc::new(leg);
                        let task = tokio::spawn(carry(leg.clone(), key, main.clone(), lobbies.clone(), stats.clone())).abort_handle();
                        t.insert(key, Held { leg, task });
                    }
                    // (out of files or memory: tried again in a second)
                    Err(e) => {
                        if let Some(n) = failed.note(Instant::now()) {
                            eprintln!("sc64-server: the bridge couldn't open a socket ({}), {} time(s) since this was last said; trying again", e, n);
                        }
                    }
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), legs.changed.notified()).await;
    }
}

/// One leg: its binds, and what the remote relay brings for its member
async fn carry(leg: Arc<Leg>, (lobby_id, user_id): Key, main: Arc<UdpSocket>, lobbies: Arc<Mutex<Lobbies>>, stats: Arc<Mutex<Stats>>) {
    let mut bind = Vec::with_capacity(19);
    bind.extend_from_slice(MAGIC);
    bind.push(BIND);
    bind.extend_from_slice(&leg.want.ticket);
    let mut buf = vec![0u8; 2048];
    let mut pause = crate::guard::Pause::default();
    let timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(timer);
    loop {
        let n = tokio::select! {
            _ = &mut timer => {
                let _ = leg.sock.send(&bind).await;
                timer.as_mut().reset(tokio::time::Instant::now() + if leg.up() { BIND_STEADY } else { BIND_FAST });
                continue;
            }
            r = leg.sock.recv(&mut buf) => match r {
                Ok(n) => n,
                Err(e) if crate::guard::passing(&e) => continue,
                Err(_) => {
                    tokio::time::sleep(pause.next()).await;
                    continue;
                }
            }
        };
        pause.reset();
        let pkt = &buf[..n];
        if n < 3 || &pkt[..2] != MAGIC {
            continue;
        }
        match pkt[2] {
            BOUND => leg.note_heard(),
            FROM if n >= 7 && n - 7 <= MAX_PAYLOAD => {
                leg.note_heard();
                let from = u32::from_le_bytes([pkt[3], pkt[4], pkt[5], pkt[6]]) as i64;
                let addr = {
                    let mut l = lobbies.lock().unwrap();
                    let Some(lobby) = l.map.get_mut(&lobby_id) else { continue };
                    if let Some(m) = lobby.members.iter_mut().find(|m| m.user.id == from) {
                        let now = Instant::now();
                        m.heard_by_leg = Some(now);
                        // (it plays: not swept away as silent, as one heard at the main relay is not. Its launcher's calls go
                        // through the remote relay's API forward, which has had long outages)
                        m.last_seen = now;
                    }
                    lobby.member(user_id).and_then(|m| m.relay_addr)
                };
                let sent = match addr {
                    Some(a) => main.send_to(pkt, a as SocketAddr).await.is_ok(),
                    None => false,
                };
                let mut s = stats.lock().unwrap();
                if sent {
                    s.forwarded += 1;
                } else {
                    s.dropped += 1;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::User;
    use crate::lobby::{NewLobby, MODE_LAUNCHER};
    use crate::remote::{PolicyRelay, RelayPolicy};
    use serde_json::json;

    /// A stand-in for the remote relay: a socket the legs bind at
    struct Far(UdpSocket);

    impl Far {
        async fn new() -> Far {
            Far(UdpSocket::bind("127.0.0.1:0").await.unwrap())
        }
        fn addr(&self) -> SocketAddrV4 {
            match self.0.local_addr().unwrap() {
                SocketAddr::V4(a) => a,
                _ => unreachable!(),
            }
        }
        async fn next(&self) -> (Vec<u8>, SocketAddr) {
            let mut b = [0u8; 2048];
            let (n, from) = tokio::time::timeout(Duration::from_secs(5), self.0.recv_from(&mut b)).await.expect("a packet").unwrap();
            (b[..n].to_vec(), from)
        }
    }

    fn u(id: i64) -> User {
        User { id, name: format!("P{}", id) }
    }

    /// Members 1 and 2 reach only the main relay, 3 only the remote one, all Ready, not launched
    fn lobby(far: SocketAddrV4) -> (Lobbies, u64) {
        let mut ls = Lobbies::default();
        ls.policy = RelayPolicy { enabled: true, margin_ms: 30, force: false, relays: vec![PolicyRelay { id: "moscow".into(), addr: far.to_string(), healthy: true, until: None }] };
        let id = more(&mut ls, 1);
        (ls, id)
    }

    fn more(ls: &mut Lobbies, first: i64) -> u64 {
        let new = NewLobby { name: "t".into(), map: "SCMP_009".into(), locked: false, max_players: 4, version: "ui-1".into(), mode: MODE_LAUNCHER, setup: None, faction: 1, resume: None };
        let (id, _) = ls.create(u(first), new);
        for i in 1..3 {
            ls.join(id, u(first + i), MODE_LAUNCHER, "ui-1", 1).unwrap();
        }
        for i in 0..2 {
            ls.member_change(id, first + i, &json!({ "stats": { "ping": 30, "relay_proto": 1 } })).unwrap();
        }
        ls.member_change(id, first + 2, &json!({ "stats": { "main_relay": "unreachable", "relay_proto": 1, "relay_pings": { "moscow": 20 } } })).unwrap();
        id
    }

    fn launch(ls: &mut Lobbies, id: u64) {
        let (host, all): (i64, Vec<i64>) = (ls.map[&id].host, ls.map[&id].members.iter().map(|m| m.user.id).collect());
        for m in all.into_iter().filter(|m| *m != host) {
            ls.member_change(id, m, &json!({ "ready": true })).unwrap();
        }
        let rev = ls.map[&id].setup.as_ref().unwrap().rev;
        ls.launch(id, host, rev).unwrap();
    }

    async fn until(what: &str, mut f: impl FnMut() -> bool) {
        for _ in 0..200 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out: {}", what);
    }

    async fn started(ls: Lobbies) -> (Arc<Mutex<Lobbies>>, Arc<Legs>, Arc<UdpSocket>) {
        let legs = ls.legs.clone();
        let ls = Arc::new(Mutex::new(ls));
        let main = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        tokio::spawn(run(main.clone(), ls.clone(), Default::default()));
        (ls, legs, main)
    }

    #[tokio::test]
    async fn legs_come_and_go_with_their_game() {
        let far = Far::new().await;
        let (ls, id) = lobby(far.addr());
        assert!(wanted(&ls).is_empty() && reserved(&ls) == 0, "nothing before the launch");
        let (ls, legs, main) = started(ls).await;
        launch(&mut ls.lock().unwrap(), id);
        until("two legs", || legs.len() == 2).await;
        assert!(legs.get(id, 1).is_some() && legs.get(id, 2).is_some() && legs.get(id, 3).is_none());
        assert_eq!(legs.count(id), (2, 0));
        // each binds with its own member's ticket at once, and twice a second until it is answered
        let tickets = ls.lock().unwrap().map[&id].game_relay.as_ref().unwrap().tickets.clone();
        let t0 = Instant::now();
        let mut from = HashMap::new();
        let mut binds = 0;
        while from.len() < 2 || binds < 4 {
            let (p, a) = far.next().await;
            let who = *tickets.iter().find(|(_, t)| p == [&b"S6\x01"[..], &t[..]].concat()).expect("a member's ticket").0;
            from.insert(who, a);
            binds += 1;
        }
        assert!(from.contains_key(&1) && from.contains_key(&2) && t0.elapsed() < Duration::from_secs(3));
        assert!(!legs.get(id, 1).unwrap().up());
        far.0.send_to(b"S6\x02", from[&1]).await.unwrap();
        until("the leg is up", || legs.get(id, 1).unwrap().up()).await;
        assert_eq!(legs.count(id), (2, 1));
        // what the remote relay brings for 1 goes on from the main relay's socket to where 1 bound, unchanged
        let one = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        {
            let mut ls = ls.lock().unwrap();
            let l = ls.map.get_mut(&id).unwrap();
            l.members[0].relay_addr = Some(one.local_addr().unwrap());
            l.members[2].last_seen = Instant::now() - crate::lobby::MEMBER_TIMEOUT - Duration::from_secs(5);
        }
        let pkt = [&b"S6\x04"[..], &3u32.to_le_bytes(), &[7u8; 1400]].concat();
        far.0.send_to(&pkt, from[&1]).await.unwrap();
        let mut b = [0u8; 2048];
        let (n, a) = tokio::time::timeout(Duration::from_secs(5), one.recv_from(&mut b)).await.unwrap().unwrap();
        assert!(b[..n] == pkt[..] && a == main.local_addr().unwrap());
        ls.lock().unwrap().sweep();
        assert_eq!(ls.lock().unwrap().map[&id].members.len(), 3, "3's launcher is not heard from, but its game is");
        // a member of the main side leaves the battle and comes back: the leg closes, and one with the same ticket opens
        ls.lock().unwrap().launched(id);
        let old = Arc::downgrade(&legs.get(id, 2).unwrap());
        ls.lock().unwrap().leave(id, 2);
        until("the leg closed", || legs.len() == 1 && old.upgrade().is_none()).await;
        assert_eq!(reserved(&ls.lock().unwrap()), 2, "kept free for the one who may come back");
        ls.lock().unwrap().rejoin(id, u(2), "ui-1", 1, "").unwrap();
        until("the leg is back", || legs.len() == 2).await;
        assert_eq!(legs.get(id, 2).unwrap().want.ticket, tickets[&2]);
        // another ticket: another leg
        ls.lock().unwrap().map.get_mut(&id).unwrap().game_relay.as_mut().unwrap().tickets.insert(2, [9; 16]);
        legs.look();
        until("the leg made again", || legs.get(id, 2).map_or(false, |l| l.want.ticket == [9; 16])).await;
        // the lobby closes with the last of them
        let old = Arc::downgrade(&legs.get(id, 1).unwrap());
        for m in 1..4 {
            ls.lock().unwrap().leave(id, m);
        }
        until("no leg left", || legs.len() == 0 && old.upgrade().is_none()).await;
    }

    #[tokio::test]
    async fn a_start_that_is_cancelled_or_left_closes_its_legs_and_says_how_far_it_came() {
        let far = Far::new().await;
        let (ls, id) = lobby(far.addr());
        let (ls, legs, _main) = started(ls).await;
        launch(&mut ls.lock().unwrap(), id);
        until("two legs", || legs.len() == 2).await;
        ls.lock().unwrap().map.get_mut(&id).unwrap().members[0].relay_at = Some(Instant::now());
        ls.lock().unwrap().cancel(id, 3, "test", None).unwrap();
        assert_eq!(ls.lock().unwrap().launch_log.reach, [format!("lobby {} start ended (other): 1 of 3 member(s) bound at the main relay, 0 of 2 leg(s) bound at the remote relay, 0 sent game packets through the main relay", id)]);
        until("cancelled: none", || legs.len() == 0).await;
        // again, and a member leaves the start; what was heard before this start does not count
        launch(&mut ls.lock().unwrap(), id);
        until("two legs", || legs.len() == 2).await;
        ls.lock().unwrap().leave(id, 3);
        assert_eq!(ls.lock().unwrap().launch_log.reach[1], format!("lobby {} start ended (player left): 0 of 3 member(s) bound at the main relay, 0 of 2 leg(s) bound at the remote relay, 0 sent game packets through the main relay", id));
        until("left: none", || legs.len() == 0).await;
        assert!(ls.lock().unwrap().map[&id].game_relay.is_none(), "the split went with its start");
        // the host leaves a start: the lobby closes, counted with the host in it
        let id = more(&mut ls.lock().unwrap(), 11);
        launch(&mut ls.lock().unwrap(), id);
        until("two legs", || legs.len() == 2).await;
        ls.lock().unwrap().leave(id, 11);
        assert!(ls.lock().unwrap().launch_log.reach[2].contains("(lobby closed): 0 of 3 member(s)"));
        until("closed: none", || legs.len() == 0).await;
        // the file's lines are as they were
        assert!(ls.lock().unwrap().launch_log.recent.iter().all(|l| l.contains(" players=3 secs=") && !l.contains("leg")));
    }

    #[test]
    fn past_the_limit_a_game_is_not_split() {
        let (mut ls, id) = lobby("127.0.0.1:9".parse().unwrap());
        let full = more(&mut ls, 11);
        launch(&mut ls, full);
        ls.map.get_mut(&full).unwrap().game_relay.as_mut().unwrap().split.as_mut().unwrap().main_side = (0..MAX_LEGS as i64 - 1).collect();
        launch(&mut ls, id);
        let g = ls.map[&id].game_relay.as_ref().unwrap();
        assert!(g.split.is_none() && g.remote.is_none() && g.unreached == [3], "one leg free, two needed: the main relay as before 0.9.6");
    }
}
