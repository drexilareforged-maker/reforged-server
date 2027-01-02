// Server 0.7.3 (2026-12-10): how many times each published file is downloaded, per day (UTC). Nothing about who:
// no address, no user agent, no time of day; only a number per file name per day.
//   A GET /files/<name> that is answered with the file counts once for <name>, unless it asks for a part of the file
//   that doesn't start at its first byte (a "Range: bytes=N-" with N > 0 is the rest of a download already counted).
//   Kept as <data>/downloads/YYYY-MM-DD.json, {"<file name>": count, ...}, written as each download starts.
//   GET /api/v1/admin/downloads?days=N   (admins) the last N days (1-366, 30 when not given), newest first:
//        {"days": [{"day": "2026-12-10", "files": {"<name>": count}, "total": n}], "files": {"<name>": n over the days}}
// tools/downloads.ps1 prints these with the website's installer downloads and GitHub's counts.
use crate::api::Res;
use crate::problems::day_name;
use crate::App;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// One writer at a time for the day's file (a count is read, added to and written back)
static WRITE: Mutex<()> = Mutex::new(());

pub fn routes(r: Router<Arc<App>>) -> Router<Arc<App>> {
    r.route("/api/v1/admin/downloads", get(admin_list))
}

pub fn dir(data: &Path) -> PathBuf {
    data.join("downloads")
}

/// Whether a request for a file counts as a download: no Range, or a Range that starts at the file's first byte
pub fn counts(headers: &HeaderMap) -> bool {
    match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(r) => {
            let r = r.trim();
            let spec = r.strip_prefix("bytes=").unwrap_or(r).trim_start();
            // the first range of the list: "0-", "0-1023"; a suffix range ("-500", the file's end) or "N-" with N > 0
            // is a part after the start
            let first = spec.split(',').next().unwrap_or("").trim();
            match first.split_once('-') {
                Some((from, _)) => from.trim().parse::<u64>().map_or(false, |n| n == 0),
                None => false,
            }
        }
    }
}

/// (0.9.10) Which part of a file of `len` bytes a request asks for
#[derive(Debug, PartialEq)]
pub enum Part {
    /// no Range, or one this server does not read (several parts, another unit): the whole file
    Whole,
    /// the first byte and how many
    Some(u64, u64),
    /// a Range that lies outside the file: 416
    Outside,
}

/// (0.9.10) The rest of a download that broke off ("Range: bytes=N-"; the launchers ask so since 0.18.3, and were given
/// the whole file again until now). An If-Range asks for the same file as before, which this server can't confirm: whole.
pub fn part(headers: &HeaderMap, len: u64) -> Part {
    let Some(r) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else { return Part::Whole };
    if headers.contains_key(header::IF_RANGE) {
        return Part::Whole;
    }
    let Some((from, to)) = r.trim().strip_prefix("bytes=").filter(|s| !s.contains(',')).and_then(|s| s.split_once('-')) else { return Part::Whole };
    let num = |s: &str| -> Option<u64> { let s = s.trim(); if s.bytes().all(|b| b.is_ascii_digit()) { s.parse().ok() } else { None } };
    let (first, last) = match (from.trim().is_empty(), to.trim().is_empty()) {
        (true, true) => return Part::Whole,
        // ("-500": the last 500 bytes)
        (true, false) => match num(to) {
            Some(0) => return Part::Outside,
            Some(n) => (len.saturating_sub(n), len.saturating_sub(1)),
            None => return Part::Whole,
        },
        (false, true) => match num(from) {
            Some(a) => (a, len.saturating_sub(1)),
            None => return Part::Whole,
        },
        (false, false) => match (num(from), num(to)) {
            (Some(a), Some(b)) if a <= b => (a, b.min(len.saturating_sub(1))),
            _ => return Part::Whole,
        },
    };
    if first >= len { Part::Outside } else { Part::Some(first, last - first + 1) }
}

/// The file's day count, read (an unreadable or missing file is an empty day)
fn read_day(path: &Path) -> BTreeMap<String, u64> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<BTreeMap<String, u64>>(&t).ok())
        .unwrap_or_default()
}

/// One download of `name` today (UTC). A failure to write is said in the log and otherwise ignored: a download is
/// never refused for its count.
pub fn count(data: &Path, name: &str) {
    count_on(data, name, crate::db::now().div_euclid(86_400));
}

pub fn count_on(data: &Path, name: &str, day: i64) {
    let _g = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let d = dir(data);
    if let Err(e) = std::fs::create_dir_all(&d) {
        println!("sc64-server: downloads: {}", e);
        return;
    }
    let path = d.join(format!("{}.json", day_name(day)));
    let mut m = read_day(&path);
    *m.entry(name.to_string()).or_insert(0) += 1;
    let tmp = d.join(format!(".{}.tmp", day_name(day)));
    let text = serde_json::to_string_pretty(&m).unwrap_or_else(|_| "{}".into());
    if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)) {
        println!("sc64-server: downloads: {}", e);
    }
}

/// The last `days` days' counts, newest first (days without a file are left out)
pub fn last_days(data: &Path, days: i64) -> Value {
    let today = crate::db::now().div_euclid(86_400);
    let mut list = Vec::new();
    let mut all: BTreeMap<String, u64> = BTreeMap::new();
    for d in (0..days).map(|i| today - i) {
        let path = dir(data).join(format!("{}.json", day_name(d)));
        if !path.exists() {
            continue;
        }
        let m = read_day(&path);
        let mut files = Map::new();
        let mut total = 0u64;
        for (k, v) in &m {
            files.insert(k.clone(), json!(v));
            total += v;
            *all.entry(k.clone()).or_insert(0) += v;
        }
        list.push(json!({ "day": day_name(d), "files": files, "total": total }));
    }
    json!({ "days": list, "files": all })
}

async fn admin_list(State(app): State<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Res {
    crate::more::admin(&app, &headers)?;
    let days = q.get("days").and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(30).clamp(1, 366);
    Ok(Json(last_days(&app.data, days)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(range: Option<&str>) -> HeaderMap {
        let mut m = HeaderMap::new();
        if let Some(r) = range {
            m.insert(header::RANGE, r.parse().unwrap());
        }
        m
    }

    #[test]
    fn what_counts() {
        assert!(counts(&h(None)));
        assert!(counts(&h(Some("bytes=0-"))));
        assert!(counts(&h(Some("bytes=0-1023"))));
        assert!(counts(&h(Some("bytes=0-99, 200-299"))));
        assert!(!counts(&h(Some("bytes=1024-"))));
        assert!(!counts(&h(Some("bytes=-500"))));
        assert!(!counts(&h(Some("bytes=abc"))));
    }

    #[test]
    fn a_day_file() {
        let data = std::env::temp_dir().join(format!("sc64-downloads-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let day = crate::db::now().div_euclid(86_400);
        count_on(&data, "a.zip", day);
        count_on(&data, "a.zip", day);
        count_on(&data, "b.exe", day);
        count_on(&data, "a.zip", day - 1);
        let m = read_day(&dir(&data).join(format!("{}.json", day_name(day))));
        assert_eq!(m.get("a.zip"), Some(&2));
        assert_eq!(m.get("b.exe"), Some(&1));
        let v = last_days(&data, 7);
        assert_eq!(v["days"].as_array().unwrap().len(), 2);
        assert_eq!(v["days"][0]["day"], json!(day_name(day)));
        assert_eq!(v["days"][0]["total"], json!(3));
        assert_eq!(v["files"]["a.zip"], json!(3));
        assert_eq!(last_days(&data, 1)["days"].as_array().unwrap().len(), 1);
        // nothing else is in the folder: one file a day, no temporary file left
        let names: Vec<String> = std::fs::read_dir(dir(&data)).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names.len(), 2, "{:?}", names);
        let _ = std::fs::remove_dir_all(&data);
    }
}
