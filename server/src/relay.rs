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
// (0.9.6) In a split game (remote.rs choose_split) a packet from a member of the main side to one of the remote side goes on
// through the sender's leg to the remote relay (bridge.rs); what comes back that way leaves from this relay's socket.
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
/// (0.9.6) A split game's remote-side member whose game packets came here this lately, and none through a leg, has lost its
/// way through the remote relay (its launcher then sends through the main one): it is answered here
const MOVED_FOR: Duration = Duration::from_secs(3);
/// (0.9.6) A remote-side member whose game packets have come here without a pause for this long, and this long after the last
/// one it was answered with here, hears nothing from the remote relay, although its own packets may arrive there: its launcher
/// sends through both relays only while the remote one is silent, or for 10 s after a packet from here (link.rs hold_step)
const DEAF_AFTER: Duration = Duration::from_secs(15);
/// A ticket's traffic at most, bytes a second (a large game sends a few tens of KB a second per peer).
pub const MAX_RATE: usize = 512 * 1024;

#[derive(Default)]
pub struct Stats {
    pub forwarded: u64,
    pub dropped: u64,
}

/// What a member's packet needs done
enum To {
    /// a BIND: answered
    Bound,
    Addr(std::net::SocketAddr),
    /// (0.9.6) through the sender's leg, for this member
    Leg(Arc<crate::bridge::Leg>, u32),
    /// (0.9.6) both ways: the seal drops the second copy
    Both(Arc<crate::bridge::Leg>, u32, std::net::SocketAddr),
    Nowhere,
}

/// (0.9.6) Where a packet from `sender` to `to` goes: to where `to` last bound here, or, across a split game, through the
/// sender's leg; when that way is not up but `to` is bound here, directly. To one that hears nothing from the remote relay
/// (DEAF_AFTER): both ways, for as long as its game packets keep coming here. (They do so while it is answered here, so it stays
/// that way even if the remote relay is heard again: some bytes, and no gap.)
fn way(legs: &crate::bridge::Legs, lobby: &mut crate::lobby::Lobby, sender: i64, to: i64, now: Instant) -> To {
    let across = lobby.game_relay.as_ref().map_or(false, |g| g.on_main_side(sender) && !g.on_main_side(to));
    let Some(m) = lobby.members.iter_mut().find(|m| m.user.id == to && to != sender) else { return To::Nowhere };
    let Some(addr) = m.relay_addr else {
        return if across { legs.get(lobby.id, sender).map_or(To::Nowhere, |leg| To::Leg(leg, to as u32)) } else { To::Nowhere };
    };
    let leg = if across { legs.get(lobby.id, sender) } else { None };
    let Some(leg) = leg else {
        m.answered_at_main = Some(now);
        return To::Addr(addr);
    };
    let lately = |t: Option<Instant>| t.map_or(false, |t| now.saturating_duration_since(t) < MOVED_FOR);
    let moved = lately(m.data_at_main) && !lately(m.heard_by_leg);
    if moved || !leg.up() {
        m.answered_at_main = Some(now);
        return To::Addr(addr);
    }
    if !lately(m.data_at_main) {
        m.deaf = false;
    } else if !m.deaf {
        let long = |t: Option<Instant>| t.map_or(true, |t| now.saturating_duration_since(t) >= DEAF_AFTER);
        m.deaf = long(m.data_since) && long(m.answered_at_main);
    }
    if m.deaf {
        m.answered_at_main = Some(now);
        return To::Both(leg, to as u32, addr);
    }
    To::Leg(leg, to as u32)
}

/// A game packet from `sender`, as a launcher gets it
fn from_packet(out: &mut Vec<u8>, sender: i64, payload: &[u8]) {
    out.clear();
    out.extend_from_slice(MAGIC);
    out.push(FROM);
    out.extend_from_slice(&(sender as u32).to_le_bytes());
    out.extend_from_slice(payload);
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
        let (sender, target) = {
            let mut l = lobbies.lock().unwrap();
            let l = &mut *l;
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
                me.relay_at = Some(now);
                if kind == DATA {
                    if me.data_at_main.map_or(true, |t| now.saturating_duration_since(t) >= MOVED_FOR) {
                        me.data_since = Some(now);  // (after a pause, or the first)
                    }
                    me.data_at_main = Some(now);
                }
            }
            let to = match kind {
                BIND => To::Bound,
                DATA if n >= 23 && n - 23 <= MAX_PAYLOAD => {
                    let to = u32::from_le_bytes([pkt[19], pkt[20], pkt[21], pkt[22]]) as i64;
                    way(&l.legs, lobby, user_id, to, now)
                }
                _ => continue,
            };
            (user_id, to)
        };
        let (target, second) = match target {
            To::Both(leg, to, addr) => (To::Leg(leg, to), Some(addr)),
            t => (t, None),
        };
        if let Some(addr) = second {
            from_packet(&mut out, sender, &pkt[23..]);
            let _ = socket.send_to(&out, addr).await;
        }
        match target {
            To::Bound => {
                let _ = socket.send_to(&[MAGIC[0], MAGIC[1], BOUND], from).await;
            }
            To::Addr(addr) => {
                from_packet(&mut out, sender, &pkt[23..]);
                if socket.send_to(&out, addr).await.is_ok() {
                    stats.lock().unwrap().forwarded += 1;
                }
            }
            To::Leg(leg, to) => {
                let sent = leg.forward(to, &pkt[23..], &mut out);
                let mut s = stats.lock().unwrap();
                if sent {
                    s.forwarded += 1;
                } else {
                    s.dropped += 1;
                }
            }
            To::Both(..) | To::Nowhere => {
                stats.lock().unwrap().dropped += 1;
            }
        }
    }
}
