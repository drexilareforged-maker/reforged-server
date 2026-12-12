// The relay: the games' traffic between the players of a lobby, through the server, so that nobody opens a router
// port. Every datagram starts with "S6" and a kind byte:
//   1 BIND   [ticket 16]                       a launcher's relay socket says where it is (and keeps its NAT open);
//                                              answered with 2 BOUND
//   3 DATA   [ticket 16][to u32 LE][payload]   a game packet for member `to` of the ticket's lobby
//   4 FROM   [from u32 LE][payload]            (server -> launcher) a game packet from member `from`
//   5 PING   [nonce 8]                         anyone (0.4.0: the launcher's connection test); answered with
//   6 PONG   [nonce 8]                         the same nonce, at most PINGS_PER_SECOND an address
// A ticket is the one its member got from the HTTPS API when it joined; the relay passes packets only between members
// of the same lobby, to the address each one last bound from, and caps each ticket's traffic.
use crate::lobby::Lobbies;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

pub const MAGIC: &[u8; 2] = b"S6";
pub const BIND: u8 = 1;
pub const BOUND: u8 = 2;
pub const DATA: u8 = 3;
pub const FROM: u8 = 4;
pub const PING: u8 = 5;
pub const PONG: u8 = 6;
pub const PINGS_PER_SECOND: u32 = 50;
/// A game packet's size at most (the game's own are under 1,400 bytes).
pub const MAX_PAYLOAD: usize = 1500;
/// A ticket's traffic at most, bytes a second (a large game sends a few tens of KB a second per peer).
pub const MAX_RATE: usize = 512 * 1024;

#[derive(Default)]
pub struct Stats {
    pub forwarded: u64,
    pub dropped: u64,
}

pub async fn run(socket: Arc<UdpSocket>, lobbies: Arc<Mutex<Lobbies>>, stats: Arc<Mutex<Stats>>) {
    let mut buf = vec![0u8; 2048];
    let mut out = Vec::with_capacity(2048);
    // per ticket: (window start, bytes in it)
    let mut rates: HashMap<[u8; 16], (Instant, usize)> = HashMap::new();
    let mut last_prune = Instant::now();
    // per address: (window start, pings in it)
    let mut pings: HashMap<std::net::IpAddr, (Instant, u32)> = HashMap::new();
    // (0.7.5) a receive that fails for the machine's sake (out of memory or buffers) is said once a minute and waited
    // out a little, never a busy loop (src/guard.rs)
    let (mut failed, mut pause) = (crate::guard::Throttle::new(crate::guard::SAY_EVERY), crate::guard::Pause::default());
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(x) => {
                pause.reset();
                x
            }
            // (Windows reports an ICMP "port unreachable" from an earlier send as an error here: go on at once)
            Err(e) if crate::guard::passing(&e) => continue,
            Err(e) => {
                if let Some(n) = failed.note(Instant::now()) {
                    eprintln!("sc64-server: the relay couldn't receive ({}), {} time(s) since this was last said; still relaying", e, n);
                }
                tokio::time::sleep(pause.next()).await;
                continue;
            }
        };
        let pkt = &buf[..n];
        if n == 11 && &pkt[..2] == MAGIC && pkt[2] == PING {
            let now = Instant::now();
            if pings.len() > 10_000 {
                pings.retain(|_, p| now.duration_since(p.0) < Duration::from_secs(2));
            }
            let p = pings.entry(from.ip()).or_insert((now, 0));
            if now.duration_since(p.0) >= Duration::from_secs(1) {
                *p = (now, 0);
            }
            p.1 += 1;
            if p.1 <= PINGS_PER_SECOND {
                let mut pong = [0u8; 11];
                pong[..2].copy_from_slice(MAGIC);
                pong[2] = PONG;
                pong[3..].copy_from_slice(&pkt[3..11]);
                let _ = socket.send_to(&pong, from).await;
            }
            continue;
        }
        if n < 19 || &pkt[..2] != MAGIC {
            continue;
        }
        let mut ticket = [0u8; 16];
        ticket.copy_from_slice(&pkt[3..19]);
        let kind = pkt[2];
        let now = Instant::now();
        if now.duration_since(last_prune) > Duration::from_secs(30) {
            rates.retain(|_, r| now.duration_since(r.0) < Duration::from_secs(5));
            last_prune = now;
        }
        let target = {
            let mut l = lobbies.lock().unwrap();
            let Some(&(lobby_id, user_id)) = l.tickets.get(&ticket) else {
                stats.lock().unwrap().dropped += 1;
                continue;
            };
            // (0.7.5: counted only for a ticket the server gave out, so made-up tickets never grow the table)
            let rate = rates.entry(ticket).or_insert((now, 0));
            if now.duration_since(rate.0) >= Duration::from_secs(1) {
                *rate = (now, 0);
            }
            rate.1 += n;
            if rate.1 > MAX_RATE {
                stats.lock().unwrap().dropped += 1;
                continue;
            }
            let Some(lobby) = l.map.get_mut(&lobby_id) else { continue };
            if let Some(me) = lobby.members.iter_mut().find(|m| m.user.id == user_id) {
                me.relay_addr = Some(from);
                me.last_seen = now;
            }
            match kind {
                BIND => None,
                DATA if n >= 23 && n - 23 <= MAX_PAYLOAD => {
                    let to = u32::from_le_bytes([pkt[19], pkt[20], pkt[21], pkt[22]]) as i64;
                    lobby.members.iter().find(|m| m.user.id == to && to != user_id).and_then(|m| m.relay_addr).map(|addr| (addr, user_id))
                }
                _ => continue,
            }
        };
        match (kind, target) {
            (BIND, _) => {
                let _ = socket.send_to(&[MAGIC[0], MAGIC[1], BOUND], from).await;
            }
            (_, Some((addr, sender))) => {
                out.clear();
                out.extend_from_slice(MAGIC);
                out.push(FROM);
                out.extend_from_slice(&(sender as u32).to_le_bytes());
                out.extend_from_slice(&pkt[23..]);
                if socket.send_to(&out, addr).await.is_ok() {
                    stats.lock().unwrap().forwarded += 1;
                }
            }
            _ => {
                stats.lock().unwrap().dropped += 1;
            }
        }
    }
}
