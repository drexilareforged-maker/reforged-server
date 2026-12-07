// Ratings (server 0.4.0, 2026-12-01): each player's skill as a mean and an uncertainty, moved by every rated game.
// Weng and Lin's Bayesian approximation for online ranking, its Bradley-Terry model with every pair of teams
// compared ("A Bayesian Approximation Method for Online Ranking", JMLR 12, 2011; the method OpenSkill implements),
// written here from the paper. It rates teams of any size and games of any number of teams (free for all as one team
// each), and a draw. The rating players see is the cautious one, mean minus three uncertainties: a new player shows
// 0 and climbs as their games make the server surer.
pub const MU: f64 = 1500.0;
pub const SIGMA: f64 = 500.0;
/// The spread of one game's performance around a player's skill
pub const BETA: f64 = SIGMA / 2.0;
/// The uncertainty a game adds back before it counts, so that a rating can still move after many games
pub const TAU: f64 = SIGMA / 100.0;
/// The smallest share an uncertainty keeps in one game
const KAPPA: f64 = 0.0001;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rating {
    pub mu: f64,
    pub sigma: f64,
}

impl Default for Rating {
    fn default() -> Self {
        Rating { mu: MU, sigma: SIGMA }
    }
}

impl Rating {
    /// What players see: mean minus three uncertainties, rounded
    pub fn shown(&self) -> i64 {
        (self.mu - 3.0 * self.sigma).round() as i64
    }
}

/// One game: `teams[i]` its players' ratings, `ranks[i]` that team's place (0 the winner; equal places a draw).
/// Returns every player's rating after it, in the same shape.
pub fn rate(teams: &[Vec<Rating>], ranks: &[usize]) -> Vec<Vec<Rating>> {
    assert_eq!(teams.len(), ranks.len());
    // (each player's uncertainty grows a little before the game, the paper's dynamic factor)
    let teams: Vec<Vec<Rating>> = teams.iter().map(|t| t.iter().map(|r| Rating { mu: r.mu, sigma: (r.sigma * r.sigma + TAU * TAU).sqrt() }).collect()).collect();
    let mu: Vec<f64> = teams.iter().map(|t| t.iter().map(|r| r.mu).sum()).collect();
    let var: Vec<f64> = teams.iter().map(|t| t.iter().map(|r| r.sigma * r.sigma).sum()).collect();
    let n = teams.len();
    let mut omega = vec![0.0; n];
    let mut delta = vec![0.0; n];
    for i in 0..n {
        for q in 0..n {
            if q == i {
                continue;
            }
            let c = (var[i] + var[q] + 2.0 * BETA * BETA).sqrt();
            let p = 1.0 / (1.0 + ((mu[q] - mu[i]) / c).exp());
            let s = if ranks[i] < ranks[q] { 1.0 } else if ranks[i] == ranks[q] { 0.5 } else { 0.0 };
            let gamma = var[i].sqrt() / c;
            omega[i] += var[i] / c * (s - p);
            delta[i] += gamma * var[i] / (c * c) * p * (1.0 - p);
        }
    }
    teams
        .iter()
        .enumerate()
        .map(|(i, t)| {
            t.iter()
                .map(|r| {
                    let share = r.sigma * r.sigma / var[i];
                    let mu = r.mu + share * omega[i];
                    let sigma = (r.sigma * r.sigma * (1.0 - share * delta[i]).max(KAPPA)).sqrt();
                    Rating { mu, sigma }
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_against_one() {
        let out = rate(&[vec![Rating::default()], vec![Rating::default()]], &[0, 1]);
        let (w, l) = (out[0][0], out[1][0]);
        assert!(w.mu > MU && l.mu < MU, "the winner up, the loser down: {:?} {:?}", w, l);
        assert!(((w.mu - MU) - (MU - l.mu)).abs() < 1e-9, "by the same amount");
        assert!(w.sigma < SIGMA + 1.0 && l.sigma < SIGMA + 1.0, "surer of both");
        assert!(w.shown() > l.shown());
    }

    #[test]
    fn a_draw_between_equals_moves_nobody() {
        let out = rate(&[vec![Rating::default()], vec![Rating::default()]], &[0, 0]);
        assert!((out[0][0].mu - MU).abs() < 1e-9 && (out[1][0].mu - MU).abs() < 1e-9);
    }

    #[test]
    fn the_upset_moves_more() {
        let strong = Rating { mu: 2000.0, sigma: 100.0 };
        let weak = Rating { mu: 1200.0, sigma: 100.0 };
        let expected = rate(&[vec![strong], vec![weak]], &[0, 1]);
        let upset = rate(&[vec![strong], vec![weak]], &[1, 0]);
        assert!((upset[1][0].mu - weak.mu) > (expected[0][0].mu - strong.mu) * 5.0, "an upset teaches more than the expected result");
    }

    #[test]
    fn teams_and_free_for_all() {
        let d = Rating::default();
        let out = rate(&[vec![d, d], vec![d, d]], &[0, 1]);
        assert!(out[0].iter().all(|r| r.mu > MU) && out[1].iter().all(|r| r.mu < MU));
        let ffa = rate(&[vec![d], vec![d], vec![d]], &[0, 1, 2]);
        assert!(ffa[0][0].mu > ffa[1][0].mu && ffa[1][0].mu > ffa[2][0].mu);
        assert!((ffa[1][0].mu - MU).abs() < 1e-6, "the middle place of three equals stays");
    }

    #[test]
    fn a_new_player_shows_zero_and_climbs() {
        assert_eq!(Rating::default().shown(), 0);
        let mut me = Rating::default();
        for _ in 0..10 {
            me = rate(&[vec![me], vec![Rating::default()]], &[0, 1])[0][0];
        }
        assert!(me.shown() > 500, "ten wins: {:?} shows {}", me, me.shown());
    }
}
