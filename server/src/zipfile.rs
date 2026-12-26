// A zip read from a FILE, never whole into memory (server 0.7.8, 2026-12-19). An admin may add items of up to 512 MB
// (a player's stay at 64 MB); the VPS has 1 GB of memory, so the upload is written to disk as it comes and checked from
// the disk: the directory at the zip's end is read (a few KB), then each file is unpacked through a small buffer into
// the content hash, one at a time. The hash is the one src/safety.rs `hash_files` makes of the same files unpacked in
// memory (SHA-256 over each file's name, a zero byte, its length as 8 bytes little-endian and its bytes, sorted by name,
// folders left out): a test holds the two together.
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// One entry of a zip's central directory
#[derive(Clone, Debug)]
pub struct Entry {
    /// The name as the zip has it, with `/` for `\`
    pub name: String,
    pub method: u16,
    pub csize: u64,
    pub usize_: u64,
    pub local: u64,
}

impl Entry {
    pub fn is_folder(&self) -> bool {
        self.name.ends_with('/')
    }
}

/// The central directory is read whole; no honest zip of at most 65,535 files has one near this large
const MAX_DIRECTORY: u64 = 16 * 1024 * 1024;

fn damaged() -> String {
    "The zip is damaged.".to_string()
}

/// The entries of the zip in `f` (`len` bytes long). Errors are the messages the in-memory readers give. A zip that
/// needs ZIP64 (over 65,535 files, or a size over 4 GB) isn't read.
pub fn entries(f: &mut File, len: u64) -> Result<Vec<Entry>, String> {
    if len < 22 {
        return Err("That isn't a zip file.".into());
    }
    let mut sig = [0u8; 4];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    f.read_exact(&mut sig).map_err(|_| "That isn't a zip file.".to_string())?;
    if &sig != b"PK\x03\x04" {
        return Err("That isn't a zip file.".into());
    }
    let tail_from = len.saturating_sub(22 + 65535);
    let mut tail = vec![0u8; (len - tail_from) as usize];
    f.seek(SeekFrom::Start(tail_from)).map_err(|e| e.to_string())?;
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;
    let eocd = (0..=tail.len() - 22).rev().find(|&i| &tail[i..i + 4] == b"PK\x05\x06").ok_or("The zip has no directory at its end.")?;
    let u16at = |d: &[u8], i: usize| u16::from_le_bytes([d[i], d[i + 1]]) as usize;
    let u32at = |d: &[u8], i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]) as u64;
    let count = u16at(&tail, eocd + 10);
    let dir_size = u32at(&tail, eocd + 12);
    let dir_at = u32at(&tail, eocd + 16);
    if count == 0xFFFF || dir_size == 0xFFFF_FFFF || dir_at == 0xFFFF_FFFF {
        return Err("The zip needs ZIP64, which this server doesn't read: zip it again in the usual way.".into());
    }
    if dir_size > MAX_DIRECTORY || dir_at + dir_size > len {
        return Err("The zip's directory is damaged.".into());
    }
    let mut d = vec![0u8; dir_size as usize];
    f.seek(SeekFrom::Start(dir_at)).map_err(|e| e.to_string())?;
    f.read_exact(&mut d).map_err(|_| "The zip's directory is damaged.".to_string())?;
    let mut p = 0usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if p + 46 > d.len() || &d[p..p + 4] != b"PK\x01\x02" {
            return Err("The zip's directory is damaged.".into());
        }
        let (n, extra, comment) = (u16at(&d, p + 28), u16at(&d, p + 30), u16at(&d, p + 32));
        if p + 46 + n > d.len() {
            return Err("The zip's directory is damaged.".into());
        }
        let (csize, usize_, local) = (u32at(&d, p + 20), u32at(&d, p + 24), u32at(&d, p + 42));
        if csize == 0xFFFF_FFFF || usize_ == 0xFFFF_FFFF || local == 0xFFFF_FFFF {
            return Err("The zip needs ZIP64, which this server doesn't read: zip it again in the usual way.".into());
        }
        out.push(Entry {
            name: String::from_utf8_lossy(&d[p + 46..p + 46 + n]).replace('\\', "/"),
            method: u16at(&d, p + 10) as u16,
            csize,
            usize_,
            local,
        });
        p += 46 + n + extra + comment;
    }
    Ok(out)
}

/// The entry's file unpacked, its bytes passed to `sink` piece by piece. Fails when the zip's own sizes lie (the
/// unpacked length isn't the one the directory states), or the entry isn't stored or deflated.
pub fn unpack_entry(f: &mut File, file_len: u64, e: &Entry, sink: &mut dyn FnMut(&[u8])) -> Result<(), String> {
    if e.local + 30 > file_len {
        return Err(damaged());
    }
    let mut head = [0u8; 30];
    f.seek(SeekFrom::Start(e.local)).map_err(|er| er.to_string())?;
    f.read_exact(&mut head).map_err(|_| damaged())?;
    if &head[..4] != b"PK\x03\x04" {
        return Err(damaged());
    }
    let start = e.local + 30 + u16::from_le_bytes([head[26], head[27]]) as u64 + u16::from_le_bytes([head[28], head[29]]) as u64;
    if start + e.csize > file_len {
        return Err(damaged());
    }
    f.seek(SeekFrom::Start(start)).map_err(|er| er.to_string())?;
    let raw = std::io::BufReader::with_capacity(256 * 1024, Read::take(&mut *f, e.csize));
    let mut buf = vec![0u8; 256 * 1024];
    let mut done: u64 = 0;
    let mut pump = |r: &mut dyn Read| -> Result<(), String> {
        loop {
            let n = r.read(&mut buf).map_err(|_| damaged())?;
            if n == 0 {
                return Ok(());
            }
            done += n as u64;
            if done > e.usize_ {
                return Err(damaged());
            }
            sink(&buf[..n]);
        }
    };
    match e.method {
        0 => pump(&mut { raw })?,
        8 => pump(&mut flate2::read::DeflateDecoder::new(raw))?,
        _ => return Err("The zip packs a file in a way this server doesn't read.".into()),
    }
    if done != e.usize_ {
        return Err(damaged());
    }
    Ok(())
}

/// What the server needs to know of an upload's zip, found in one pass over the file
#[derive(Debug)]
pub struct Looked {
    /// Every name in the directory, folders too
    pub names: Vec<String>,
    /// The files (folders left out)
    pub files: usize,
    /// Their unpacked bytes together
    pub unpacked: u64,
    /// The content hash (the same as safety::hash_files)
    pub content: String,
    /// The text of the entry named `want` (lower case compare), at most 1 MB of it
    pub wanted: Option<String>,
}

/// Names and sizes first (a cheap check `check` of the names before any file is unpacked), then every file unpacked
/// into the content hash. `max_unpacked`: the unpacked sizes together, at most ("a zip bomb" is refused).
pub fn look(f: &mut File, len: u64, max_unpacked: u64, want: Option<&str>, check: &dyn Fn(&[Entry]) -> Result<(), String>) -> Result<Looked, String> {
    let all = entries(f, len)?;
    check(&all)?;
    let mut files: Vec<&Entry> = all.iter().filter(|e| !e.is_folder()).collect();
    let mut total: u64 = 0;
    for e in &files {
        total += e.usize_;
        if total > max_unpacked {
            return Err("The zip unpacks too large.".into());
        }
    }
    // (the same order as safety::hash_files: by name; equal names keep the zip's order)
    files.sort_by(|a, b| a.name.cmp(&b.name));
    let mut h = Sha256::new();
    let mut wanted: Option<Vec<u8>> = None;
    for e in &files {
        h.update(e.name.as_bytes());
        h.update([0u8]);
        h.update(e.usize_.to_le_bytes());
        let keep = want.map_or(false, |w| wanted.is_none() && e.name.to_ascii_lowercase() == w);
        let mut got: Vec<u8> = Vec::new();
        unpack_entry(f, len, e, &mut |b| {
            h.update(b);
            if keep && got.len() < 1024 * 1024 {
                got.extend_from_slice(&b[..b.len().min(1024 * 1024 - got.len())]);
            }
        })?;
        if keep {
            wanted = Some(got);
        }
    }
    Ok(Looked {
        names: all.iter().map(|e| e.name.clone()).collect(),
        files: files.len(),
        unpacked: total,
        content: h.finalize().iter().map(|b| format!("{:02x}", b)).collect(),
        wanted: wanted.map(|b| String::from_utf8_lossy(&b).into_owned()),
    })
}

/// (0.9.2) One small text file of a zip (1 MB at most), its name in any case; None when it isn't there or can't be read.
pub fn read_one(path: &std::path::Path, name: &str) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let all = entries(&mut f, len).ok()?;
    let e = all.iter().find(|e| e.name.eq_ignore_ascii_case(name) && e.usize_ <= 1024 * 1024)?;
    let mut got: Vec<u8> = Vec::new();
    unpack_entry(&mut f, len, e, &mut |b| got.extend_from_slice(b)).ok()?;
    Some(String::from_utf8_lossy(&got).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    // (a zip: each file stored or deflated, the directory at the end)
    fn zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut d = Vec::new();
        let mut dir = Vec::new();
        for (n, body, deflate) in files {
            let packed = if *deflate {
                let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(body).unwrap();
                e.finish().unwrap()
            } else {
                body.to_vec()
            };
            let method: u16 = if *deflate { 8 } else { 0 };
            let off = d.len() as u32;
            d.extend_from_slice(b"PK\x03\x04");
            d.extend_from_slice(&[20, 0, 0, 0]);
            d.extend_from_slice(&method.to_le_bytes());
            d.extend_from_slice(&[0u8; 8]);
            d.extend_from_slice(&(packed.len() as u32).to_le_bytes());
            d.extend_from_slice(&(body.len() as u32).to_le_bytes());
            d.extend_from_slice(&(n.len() as u16).to_le_bytes());
            d.extend_from_slice(&[0, 0]);
            d.extend_from_slice(n.as_bytes());
            d.extend_from_slice(&packed);
            dir.extend_from_slice(b"PK\x01\x02");
            dir.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
            dir.extend_from_slice(&method.to_le_bytes());
            dir.extend_from_slice(&[0u8; 8]);
            dir.extend_from_slice(&(packed.len() as u32).to_le_bytes());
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

    fn on_disk(name: &str, d: &[u8]) -> (File, u64, std::path::PathBuf) {
        let p = std::env::temp_dir().join(format!("sc64-zipfile-test-{}-{}.zip", name, std::process::id()));
        std::fs::write(&p, d).unwrap();
        (File::open(&p).unwrap(), d.len() as u64, p)
    }

    #[test]
    fn the_hash_is_the_in_memory_one_and_folders_stay_out() {
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let z = zip(&[("M/", b"", false), ("M/z.scmap", &big, true), ("M/a_scenario.lua", b"ScenarioInfo = {}", false), ("M/mod_info.lua", b"uid = \"u\"\n", true), ("M/empty.txt", b"", false)]);
        let (mut f, len, p) = on_disk("hash", &z);
        let got = look(&mut f, len, 1 << 30, Some("m/mod_info.lua"), &|_| Ok(())).unwrap();
        let files = crate::safety::unpack_zip(&z).unwrap();
        assert_eq!(got.content, crate::safety::hash_files(&files));
        assert_eq!((got.files, got.names.len(), got.unpacked), (4, 5, files.iter().map(|(_, b)| b.len() as u64).sum()));
        assert_eq!(got.wanted.as_deref(), Some("uid = \"u\"\n"));
        assert_eq!(crate::safety::content_hash(&z).unwrap(), got.content);
        drop(f);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn what_is_refused() {
        let z = zip(&[("M/a.lua", b"hello", false)]);
        // too large unpacked
        let (mut f, len, p) = on_disk("big", &z);
        assert!(look(&mut f, len, 4, None, &|_| Ok(())).unwrap_err().contains("too large"));
        // the caller's own check of the names runs before any file is read
        assert_eq!(look(&mut f, len, 1 << 30, None, &|_| Err("no".into())).unwrap_err(), "no");
        drop(f);
        let _ = std::fs::remove_file(p);
        // not a zip, or cut short
        let (mut f, len, p) = on_disk("notzip", b"this is not a zip at all, nope nope");
        assert!(entries(&mut f, len).is_err());
        drop(f);
        let _ = std::fs::remove_file(p);
        let (mut f, len, p) = on_disk("cut", &z[..z.len() - 10]);
        assert!(entries(&mut f, len).is_err());
        drop(f);
        let _ = std::fs::remove_file(p);
        // a stated size that isn't the real one (a lie that would overrun)
        let mut lie = zip(&[("M/a.lua", b"hello", true)]);
        let dir = lie.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
        lie[dir + 24] = 99; // the directory says 99 bytes unpacked
        let (mut f, len, p) = on_disk("lie", &lie);
        assert!(look(&mut f, len, 1 << 30, None, &|_| Ok(())).unwrap_err().contains("damaged"));
        drop(f);
        let _ = std::fs::remove_file(p);
        // a method it doesn't read
        let mut odd = zip(&[("M/a.lua", b"hello", false)]);
        let dir = odd.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
        odd[dir + 10] = 12;
        let (mut f, len, p) = on_disk("odd", &odd);
        assert!(look(&mut f, len, 1 << 30, None, &|_| Ok(())).unwrap_err().contains("way this server doesn't read"));
        drop(f);
        let _ = std::fs::remove_file(p);
    }
}
