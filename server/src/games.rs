// How an online game ended (server 0.4.0, 2026-12-01): every player's launcher reports what its game was told of each
// army (the game's GameResult: victory, defeat or draw, in the order they came), and the server settles the game from
// those reports: its result for the match history and, when it counts, the players' ratings.
//   A report is complete when every army has a result and someone won or all drew (a player who left early sends one
//   that isn't). Complete reports that disagree on who won: "disputed", nothing rated.
//   Rated: players only (no AI), two sides at least, no sim mods, no cheats, not a resumed save, three minutes of game at least,
//   and two players' launchers agreeing on the result (one alone can't rate a game it reports: it waits ten minutes
//   for another, then the game is kept unrated).
//   Ranks: the winning side first; the others by when their last army fell (later is better); a draw ranks all equal.
//   A campaign mission (mission.rs) is never rated: its players are one side, the first army's, and that army's end is everybody's.
//   Teams by the lobby's team numbers, team 0 being each army on its own (free for all).
use crate::db::{now, Db};
use crate::ratings::{rate, Rating};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// How long a game waits after its first complete report for another before it is settled without it
pub const SECOND_REPORT_WAIT: i64 = 600;
/// A game nobody reports on is given up after this long
pub const GIVE_UP_AFTER: i64 = 12 * 3600;
pub const MIN_RATED_BEATS: i64 = 1800;

/// A report's results by army: (result word, its order)
fn results_of(report: &Value) -> BTreeMap<i64, (String, i64)> {
    let mut out = BTreeMap::new();
    for (k, r) in report.as_array().cloned().unwrap_or_default().iter().enumerate() {
        let army = r["army"].as_i64().unwrap_or(0);
        let word = r["result"].as_str().unwrap_or("").split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        if army > 0 && ["victory", "defeat", "draw"].contains(&word.as_str()) {
            out.entry(army).or_insert((word, r["seq"].as_i64().unwrap_or(k as i64)));
        }
    }
    out
}

/// Settle game `id` if its reports allow. `force_single`: one player's complete report is enough (no second came);
/// `force`: the game is over for everyone, so it is settled as well as its reports allow, with no result if none is
/// complete. A line for the log when it was settled.
pub fn settle(db: &Db, id: i64, force_single: bool, force: bool) -> Option<String> {
    let force_single = force_single || force;
    let g = db.game(id)?;
    if g.status != "playing" {
        return None;
    }
    let armies = db.game_armies(id);
    let reports = db.game_reports(id);
    let beats = reports.iter().map(|r| r.2).max().unwrap_or(0);
    if crate::mission::is_mission(&g.map) {
        let end = reports.iter().find_map(|r| results_of(&r.1).remove(&1)).map(|(w, _)| w);
        if end.is_none() && !force {
            return None;
        }
        let results: Vec<(i64, String)> = end.iter().flat_map(|w| armies.iter().map(move |(a, ..)| (a.army, w.clone()))).collect();
        db.finish_game(id, if end.is_some() { "done" } else { "no result" }, false, "A campaign mission.", beats, &results, &[]);
        return Some(format!("game {} ({}): a campaign mission, {}", id, g.name, end.as_deref().unwrap_or("no result")));
    }
    let complete: Vec<(i64, BTreeMap<i64, (String, i64)>)> = reports
        .iter()
        .map(|(user, results, _, _)| (*user, results_of(results)))
        .filter(|(_, m)| armies.iter().all(|(a, ..)| m.contains_key(&a.army)) && m.values().any(|(w, _)| w == "victory" || w == "draw"))
        .collect();
    if complete.is_empty() {
        if force {
            let why = if reports.is_empty() { "No player's launcher reported how it ended." } else { "It ended before a side won." };
            // (the results some report gave, kept: who was defeated)
            let partial: Vec<(i64, String)> = reports.first().map(|r| results_of(&r.1).into_iter().map(|(a, (w, _))| (a, w)).collect()).unwrap_or_default();
            db.finish_game(id, "no result", false, why, beats, &partial, &[]);
            return Some(format!("game {} ({}): no result: {}", id, g.name, why));
        }
        return None;
    }
    let winners = |m: &BTreeMap<i64, (String, i64)>| -> BTreeSet<(i64, String)> { m.iter().filter(|(_, (w, _))| w != "defeat").map(|(a, (w, _))| (*a, w.clone())).collect() };
    let first = &complete[0].1;
    if complete.iter().any(|(_, m)| winners(m) != winners(first)) {
        let results: Vec<(i64, String)> = Vec::new();
        db.finish_game(id, "disputed", false, "The players' games disagree on who won.", beats, &results, &[]);
        return Some(format!("game {} ({}): disputed", id, g.name));
    }
    let results: Vec<(i64, String)> = first.iter().map(|(a, (w, _))| (*a, w.clone())).collect();
    // Whether it counts for the ratings
    let humans = armies.iter().filter(|(a, ..)| a.user_id.is_some()).count();
    let ais = armies.len() - humans;
    let team_of = |army: i64, team: i64| if team > 0 { team } else { 100 + army };
    let sides: BTreeSet<i64> = armies.iter().map(|(a, ..)| team_of(a.army, a.team)).collect();
    let reporters: BTreeSet<i64> = complete.iter().map(|(u, _)| *u).collect();
    let mut why = String::new();
    if ais > 0 {
        why = "An AI played.".into();
    } else if humans < 2 || sides.len() < 2 {
        why = "It needs two sides of players.".into();
    } else if g.mods > 0 {
        why = "Sim mods were on.".into();
    } else if g.cheats {
        why = "Cheats were on.".into();
    } else if g.resumed {
        why = "A saved game resumed.".into();
    } else if beats < MIN_RATED_BEATS {
        why = "It lasted less than three minutes.".into();
    } else if reporters.len() < 2 {
        if !force_single {
            return None; // (wait for a second player's launcher)
        }
        why = "Only one player's launcher reported the result.".into();
    }
    let mut ratings = Vec::new();
    if why.is_empty() {
        // the sides, in their places
        let mut by_side: BTreeMap<i64, Vec<(i64, i64)>> = BTreeMap::new(); // side -> [(army, user)]
        for (a, ..) in &armies {
            by_side.entry(team_of(a.army, a.team)).or_default().push((a.army, a.user_id.unwrap()));
        }
        let side_list: Vec<(i64, Vec<(i64, i64)>)> = by_side.into_iter().collect();
        let draw = first.values().all(|(w, _)| w == "draw");
        let won = |s: &Vec<(i64, i64)>| s.iter().any(|(a, _)| first.get(a).map_or(false, |(w, _)| w == "victory"));
        let fell = |s: &Vec<(i64, i64)>| s.iter().filter_map(|(a, _)| first.get(a).map(|(_, k)| *k)).max().unwrap_or(0);
        let mut losers: Vec<usize> = (0..side_list.len()).filter(|&i| !draw && !won(&side_list[i].1)).collect();
        losers.sort_by_key(|&i| std::cmp::Reverse(fell(&side_list[i].1)));
        let mut ranks = vec![0usize; side_list.len()];
        for (place, &i) in losers.iter().enumerate() {
            ranks[i] = place + 1;
        }
        let before: Vec<Vec<Rating>> = side_list.iter().map(|(_, s)| s.iter().map(|(_, u)| db.rating(*u).0).collect()).collect();
        let after = rate(&before, &ranks);
        for (k, (_, s)) in side_list.iter().enumerate() {
            for (j, (army, user)) in s.iter().enumerate() {
                ratings.push((*army, *user, before[k][j], after[k][j]));
            }
        }
    }
    let rated = why.is_empty();
    db.finish_game(id, "done", rated, &why, beats, &results, &ratings);
    let _ = now();
    Some(format!("game {} ({}): done{}", id, g.name, if rated { ", rated".to_string() } else { format!(", not rated: {}", why) }))
}

/// The games waiting for their end, settled as they can be: a complete report alone after SECOND_REPORT_WAIT; a game
/// no longer running (`running`: the games whose lobby still has players in them) two minutes after its last report
/// (its players' launchers report before they leave); any game after GIVE_UP_AFTER.
pub fn sweep(db: &Db, running: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for (id, started, last) in db.open_games() {
        let Some(g) = db.game(id) else { continue };
        let single = last > 0 && now() - last > SECOND_REPORT_WAIT;
        let over = (!running.contains(&g.game) && now() - last.max(started) > 120) || now() - started > GIVE_UP_AFTER;
        if let Some(line) = settle(db, id, single, over) {
            out.push(line);
        }
    }
    out
}
