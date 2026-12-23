// (server 0.9.0, relay3) The PROXY protocol, version 2 (HAProxy's, the binary form), as a remote relay uses it to forward the
// launchers' API connections to the main server (src/relayapi.rs). A launcher whose route to the main server is blocked reaches
// the main server's API through the relay: the relay passes the connection on byte for byte (the TLS inside is the launcher's
// own with the MAIN server: the relay never sees what is in it), and in front of the first byte it puts this header, which
// carries the launcher's own address. The main server (src/guard.rs) reads a header ONLY on a connection from the address of a
// remote relay it lists in relays.json; from anyone else the bytes go to TLS as they are (and fail there): nobody else can name
// an address for themselves.
// The header also carries a signature: a TLV of our own (type 0xE5) with the time and HMAC-SHA256 under the relay's own key (the
// key its sync is signed with) over the header's addresses and that time. Why, when the address is checked already: the relay
// is a volunteer's rented box; if its address went to someone else (the rent not paid, a new box) while relays.json still names
// it, the new holder could otherwise name any address for its sign-ups. With the key it cannot. A header without a good
// signature from a listed address is refused (the connection closed).
//   signature (12) | 0x21 (v2, PROXY) or 0x20 (v2, LOCAL) | 0x11 (TCP over IPv4) or 0x21 (TCP over IPv6) | length (u16 BE) |
//   source address, destination address, source port, destination port | TLVs: type (1) length (u16 BE) value
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

pub const SIG: [u8; 12] = [0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A];
/// The TLV of our own (0xE0..=0xEF are for applications): the time (i64 BE) and the HMAC-SHA256 (32)
pub const TLV_AUTH: u8 = 0xE5;
/// The most a header may be after its first 16 bytes (ours is 12 + 43 for IPv4, 36 + 43 for IPv6)
pub const MAX_REST: usize = 512;
/// A header's time may differ from this server's clock by this many seconds at most
pub const WINDOW: i64 = 30;
const LABEL: &[u8] = b"sc64-relay-proxy\n";

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ProxyError {
    /// not a PROXY v2 header, or a part of it that is wrong
    Malformed,
    /// longer than MAX_REST
    TooLong,
    /// no signature, a wrong one, or one under no key of the relays at that address
    BadMac,
    /// the signature's time is too far from the clock
    Stale,
}

/// What a header says: Some(the launcher's address), or None (LOCAL: the relay's own connection, its own address counts)
#[derive(Debug, PartialEq, Eq)]
pub struct Parsed {
    pub source: Option<SocketAddr>,
    addresses: Vec<u8>,
    auth: Option<(i64, [u8; 32])>,
}

fn mac(key: &[u8; 32], addresses: &[u8], time: i64) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("any key length");
    m.update(LABEL);
    m.update(addresses);
    m.update(&time.to_be_bytes());
    m.finalize().into_bytes().into()
}

/// An IPv4 address written as IPv6 (::ffff:a.b.c.d) as itself
fn canonical(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}

fn v6(ip: IpAddr) -> Ipv6Addr {
    match ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
        IpAddr::V6(v6) => v6,
    }
}

/// The header a relay puts in front of a launcher's connection: `source` the launcher, `dest` the relay's own address it
/// came to; signed with `key` at `time` (seconds since 1970).
pub fn encode(source: SocketAddr, dest: SocketAddr, key: &[u8; 32], time: i64) -> Vec<u8> {
    let (s, d) = (canonical(source), canonical(dest));
    let mut addresses = Vec::with_capacity(36);
    let family = match (s.ip(), d.ip()) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            addresses.extend_from_slice(&a.octets());
            addresses.extend_from_slice(&b.octets());
            0x11
        }
        (a, b) => {
            addresses.extend_from_slice(&v6(a).octets());
            addresses.extend_from_slice(&v6(b).octets());
            0x21
        }
    };
    addresses.extend_from_slice(&s.port().to_be_bytes());
    addresses.extend_from_slice(&d.port().to_be_bytes());
    let m = mac(key, &addresses, time);
    let rest = addresses.len() + 3 + 40;
    let mut out = Vec::with_capacity(16 + rest);
    out.extend_from_slice(&SIG);
    out.push(0x21);
    out.push(family);
    out.extend_from_slice(&(rest as u16).to_be_bytes());
    out.extend_from_slice(&addresses);
    out.push(TLV_AUTH);
    out.extend_from_slice(&40u16.to_be_bytes());
    out.extend_from_slice(&time.to_be_bytes());
    out.extend_from_slice(&m);
    out
}

/// How long the whole header is, from its first 16 bytes: Err when they are not a PROXY v2 header's start
pub fn header_len(first16: &[u8]) -> Result<usize, ProxyError> {
    if first16.len() < 16 || first16[..12] != SIG || first16[12] >> 4 != 2 {
        return Err(ProxyError::Malformed);
    }
    let rest = u16::from_be_bytes([first16[14], first16[15]]) as usize;
    if rest > MAX_REST {
        return Err(ProxyError::TooLong);
    }
    Ok(16 + rest)
}

/// A whole header (exactly `header_len` bytes)
pub fn parse(h: &[u8]) -> Result<Parsed, ProxyError> {
    let total = header_len(h)?;
    if h.len() != total {
        return Err(ProxyError::Malformed);
    }
    let rest = &h[16..];
    match h[12] & 0x0f {
        // LOCAL: the relay's own connection (a health check); the addresses, if any, are not used
        0x0 => return Ok(Parsed { source: None, addresses: Vec::new(), auth: None }),
        0x1 => {}
        _ => return Err(ProxyError::Malformed),
    }
    let n = match h[13] {
        0x11 => 12,
        0x21 => 36,
        // (UDP, unix sockets, unspecified: never ours)
        _ => return Err(ProxyError::Malformed),
    };
    if rest.len() < n {
        return Err(ProxyError::Malformed);
    }
    let addresses = rest[..n].to_vec();
    let source = if n == 12 {
        SocketAddr::new(IpAddr::from([rest[0], rest[1], rest[2], rest[3]]), u16::from_be_bytes([rest[8], rest[9]]))
    } else {
        let mut a = [0u8; 16];
        a.copy_from_slice(&rest[..16]);
        canonical(SocketAddr::new(IpAddr::from(a), u16::from_be_bytes([rest[32], rest[33]])))
    };
    let mut auth = None;
    let mut t = &rest[n..];
    while !t.is_empty() {
        if t.len() < 3 {
            return Err(ProxyError::Malformed);
        }
        let (kind, len) = (t[0], u16::from_be_bytes([t[1], t[2]]) as usize);
        if t.len() < 3 + len {
            return Err(ProxyError::Malformed);
        }
        let v = &t[3..3 + len];
        if kind == TLV_AUTH {
            if len != 40 || auth.is_some() {
                return Err(ProxyError::Malformed);
            }
            let mut m = [0u8; 32];
            m.copy_from_slice(&v[8..]);
            auth = Some((i64::from_be_bytes(v[..8].try_into().unwrap()), m));
        }
        t = &t[3 + len..];
    }
    Ok(Parsed { source: Some(source), addresses, auth })
}

/// The launcher's address a header carries, once its signature is checked against `keys` (those of the relays listed at the
/// connection's address) at the clock `now`: Ok(None) for a LOCAL header (the relay's own connection).
pub fn verify(p: &Parsed, keys: &[[u8; 32]], now: i64) -> Result<Option<SocketAddr>, ProxyError> {
    let Some(source) = p.source else { return Ok(None) };
    let (time, given) = p.auth.ok_or(ProxyError::BadMac)?;
    let good = keys.iter().any(|k| {
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(k).expect("any key length");
        m.update(LABEL);
        m.update(&p.addresses);
        m.update(&time.to_be_bytes());
        m.verify_slice(&given).is_ok()
    });
    if !good {
        return Err(ProxyError::BadMac);
    }
    if (now - time).abs() > WINDOW {
        return Err(ProxyError::Stale);
    }
    Ok(Some(source))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_header_carries_the_address_and_its_signature() {
        let key = [7u8; 32];
        for (src, dst) in [("198.51.100.7:50123", "203.0.113.5:16500"), ("[2001:db8::7]:50123", "[2001:db8::1]:16500"), ("198.51.100.7:1", "[::ffff:203.0.113.5]:16500")] {
            let h = encode(a(src), a(dst), &key, 1000);
            assert_eq!(header_len(&h[..16]), Ok(h.len()));
            let p = parse(&h).unwrap();
            assert_eq!(p.source, Some(canonical(a(src))));
            assert_eq!(verify(&p, &[[1u8; 32], key], 1000), Ok(Some(canonical(a(src)))), "one of the keys at that address is enough");
            assert_eq!(verify(&p, &[key], 1000 + WINDOW), Ok(Some(canonical(a(src)))));
            assert_eq!(verify(&p, &[key], 1000 + WINDOW + 1), Err(ProxyError::Stale));
            assert_eq!(verify(&p, &[[8u8; 32]], 1000), Err(ProxyError::BadMac), "another relay's key");
            assert_eq!(verify(&p, &[], 1000), Err(ProxyError::BadMac));
        }
        assert_eq!(encode(a("198.51.100.7:1"), a("203.0.113.5:2"), &key, 0).len(), 16 + 12 + 43);
    }

    #[test]
    fn a_changed_address_or_time_breaks_the_signature() {
        let key = [7u8; 32];
        let h = encode(a("198.51.100.7:50123"), a("203.0.113.5:16500"), &key, 1000);
        // the source address's last byte (198.51.100.7 -> .8)
        let mut x = h.clone();
        x[16 + 3] = 8;
        let p = parse(&x).unwrap();
        assert_eq!(p.source, Some(a("198.51.100.8:50123")));
        assert_eq!(verify(&p, &[key], 1000), Err(ProxyError::BadMac));
        // the time in the TLV
        let mut y = h.clone();
        let at = 16 + 12 + 3 + 7;
        y[at] ^= 1;
        assert_eq!(verify(&parse(&y).unwrap(), &[key], 1000), Err(ProxyError::BadMac));
        // no signature at all: a plain PROXY v2 header such as any proxy writes
        let mut z = h[..16 + 12].to_vec();
        z[14..16].copy_from_slice(&12u16.to_be_bytes());
        let p = parse(&z).unwrap();
        assert_eq!(p.source, Some(a("198.51.100.7:50123")));
        assert_eq!(verify(&p, &[key], 1000), Err(ProxyError::BadMac));
    }

    #[test]
    fn wrong_headers_are_refused() {
        let key = [7u8; 32];
        let h = encode(a("198.51.100.7:50123"), a("203.0.113.5:16500"), &key, 1000);
        assert_eq!(header_len(b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03abcdef"), Err(ProxyError::Malformed), "a TLS hello is no header");
        assert_eq!(header_len(b"GET / HTTP/1.1\r\nHo"), Err(ProxyError::Malformed));
        let mut long = h.clone();
        long[14..16].copy_from_slice(&600u16.to_be_bytes());
        assert_eq!(header_len(&long[..16]), Err(ProxyError::TooLong));
        let mut v1 = h.clone();
        v1[12] = 0x11;
        assert_eq!(header_len(&v1[..16]), Err(ProxyError::Malformed), "version 1 in the binary form");
        let mut udp = h.clone();
        udp[13] = 0x12;
        assert_eq!(parse(&udp), Err(ProxyError::Malformed));
        assert_eq!(parse(&h[..h.len() - 1]), Err(ProxyError::Malformed), "cut short");
        let mut tlv = h.clone();
        tlv[16 + 12 + 2] = 41;
        assert_eq!(parse(&tlv), Err(ProxyError::Malformed), "a TLV longer than the header");
        // LOCAL: the relay's own connection
        let mut local = SIG.to_vec();
        local.extend_from_slice(&[0x20, 0x00, 0, 0]);
        let p = parse(&local).unwrap();
        assert_eq!(verify(&p, &[key], 1000), Ok(None));
    }
}
