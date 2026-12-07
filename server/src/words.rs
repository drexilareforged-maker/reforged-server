// The cuss filter (server 0.7.0, 2026-12-05, the user: "We need a cuss filter same with usernames"):
// - chat lines (the Reforged chat, private chats, a lobby's chat) and lobby names show a caught word as stars;
// - a new account's name with one is refused (src/safety.rs name_allowed).
// The words: src/words.txt (built in) and <data>/words_blocked.txt (the admin's own; read on every use, so no restart).
// A word is caught written plainly, with letters as numbers or signs (sh1t, a$$, f.u.c.k), or stretched (fuuuck).
use std::path::Path;

const BUILT_IN: &str = include_str!("words.txt");

pub struct Words {
    /// caught anywhere inside a word
    anywhere: Vec<String>,
    /// caught only as a whole word
    whole: Vec<String>,
}

fn parse(text: &str, into: &mut Words) {
    for l in text.lines() {
        let l = l.trim().to_ascii_lowercase();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (whole, w) = match l.strip_prefix('=') {
            Some(w) => (true, w.to_string()),
            None => (false, l.clone()),
        };
        let w: String = w.chars().filter(|c| c.is_ascii_alphabetic()).collect();
        if w.len() < 2 {
            continue;
        }
        if whole {
            into.whole.push(w);
        } else {
            into.anywhere.push(w);
        }
    }
}

/// The built-in words and the admin's
pub fn words(data: &Path) -> Words {
    let mut w = built_in();
    if let Ok(t) = std::fs::read_to_string(data.join("words_blocked.txt")) {
        parse(&t, &mut w);
    }
    w
}

pub fn built_in() -> Words {
    let mut w = Words { anywhere: Vec::new(), whole: Vec::new() };
    parse(BUILT_IN, &mut w);
    w
}

/// A letter as the filter reads it: small, and numbers or signs standing for letters read as those
fn leet(c: char) -> Option<char> {
    let c = c.to_ascii_lowercase();
    Some(match c {
        'a'..='z' => c,
        '0' => 'o',
        '1' | '!' | '|' => 'i',
        '3' => 'e',
        '4' | '@' => 'a',
        '5' | '$' => 's',
        '7' | '+' => 't',
        '8' => 'b',
        _ => return None,
    })
}

fn letters(s: &str) -> String {
    s.chars().filter_map(leet).collect()
}

/// The same letter at most `n` times in a row ("fuuuck" -> "fuck" with 1, "fuuck" with 2)
fn collapse(s: &str, n: usize) -> String {
    let mut out = String::with_capacity(s.len());
    let (mut last, mut run) = ('\0', 0);
    for c in s.chars() {
        run = if c == last { run + 1 } else { 1 };
        last = c;
        if run <= n {
            out.push(c);
        }
    }
    out
}

fn doubled(w: &str) -> bool {
    w.as_bytes().windows(2).any(|p| p[0] == p[1])
}

/// Signs that are part of a word as the filter reads it (letters written as signs, and dots or dashes between letters)
fn in_word(c: char) -> bool {
    c.is_alphanumeric() || "@$!|+*._-'".contains(c)
}

/// Signs trimmed off a word's ends before it is read ("shit!" is "shit"; "a$$" keeps its signs)
fn end_sign(c: char) -> bool {
    ".!_-'*|+".contains(c)
}

impl Words {
    fn whole_hit(&self, t: &str) -> bool {
        if t.is_empty() {
            return false;
        }
        let (c1, c2) = (collapse(t, 1), collapse(t, 2));
        self.whole.iter().any(|w| t == w || c2 == *w || (!doubled(w) && c1 == *w))
    }

    /// A word's letters (as `letters` reads them) are caught
    fn hit(&self, t: &str) -> bool {
        if t.is_empty() {
            return false;
        }
        let (c1, c2) = (collapse(t, 1), collapse(t, 2));
        self.anywhere.iter().any(|w| t.contains(w.as_str()) || c2.contains(w.as_str()) || (!doubled(w) && c1.contains(w.as_str()))) || self.whole_hit(t)
    }

    /// One word of a line, its ends trimmed: caught as a whole, or a part of it between dots or dashes caught as a
    /// whole word ("ass-hat")
    fn word_hit(&self, core: &str) -> bool {
        if self.hit(&letters(core)) {
            return true;
        }
        core.split(|c: char| !(c.is_alphanumeric() || "@$!|+".contains(c))).any(|p| self.whole_hit(&letters(p)))
    }

    /// A chat line with its caught words as stars (one star a letter)
    pub fn mask(&self, text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < chars.len() {
            if !in_word(chars[i]) {
                out.push(chars[i]);
                i += 1;
                continue;
            }
            let mut j = i;
            while j < chars.len() && in_word(chars[j]) {
                j += 1;
            }
            let (mut a, mut b) = (i, j);
            while a < b && end_sign(chars[a]) {
                a += 1;
            }
            while b > a && end_sign(chars[b - 1]) {
                b -= 1;
            }
            let core: String = chars[a..b].iter().collect();
            out.extend(chars[i..a].iter());
            if a < b && self.word_hit(&core) {
                out.extend(std::iter::repeat('*').take(b - a));
            } else {
                out.push_str(&core);
            }
            out.extend(chars[b..j].iter());
            i = j;
        }
        out
    }

    /// A player's name holds a caught word: as a whole, or in one of its parts (split at signs, and at a capital
    /// after a small letter: "BigAss" is "Big" and "Ass")
    pub fn bad_name(&self, name: &str) -> bool {
        if self.hit(&letters(name)) {
            return true;
        }
        let mut parts: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut prev_small = false;
        for c in name.chars() {
            if !(c.is_alphanumeric() || "@$!|+".contains(c)) {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
                prev_small = false;
                continue;
            }
            if c.is_uppercase() && prev_small && !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            prev_small = c.is_lowercase();
            cur.push(c);
        }
        if !cur.is_empty() {
            parts.push(cur);
        }
        parts.iter().any(|p| self.hit(&letters(p)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_starred() {
        let w = built_in();
        assert_eq!(w.mask("what the fuck is this"), "what the **** is this");
        assert_eq!(w.mask("Sh1t happens!"), "**** happens!");
        assert_eq!(w.mask("you a$$"), "you ***");
        assert_eq!(w.mask("f.u.c.k off"), "******* off");
        assert_eq!(w.mask("FUUUUCK"), "*******");
        assert_eq!(w.mask("total bullshit."), "total ********.");
        assert_eq!(w.mask("an ass-hat"), "an *******");
        // (words that only look like them stay)
        let fine = "the class passed the assassin's cocktail at the therapist's in Dickens, then hello";
        assert_eq!(w.mask(fine), fine);
        assert_eq!(w.mask("gg wp, 3 mass extractors at 12:30!"), "gg wp, 3 mass extractors at 12:30!");
        assert_eq!(w.mask(""), "");
        assert_eq!(w.mask("ünïcödé ok"), "ünïcödé ok");
    }

    #[test]
    fn names_checked() {
        let w = built_in();
        for bad in ["FuckFace", "xX_Sh1t_Xx", "BigAss", "big_ass", "Biiitch", "a55hole", "Kys99"] {
            assert!(w.bad_name(bad), "{} should be refused", bad);
        }
        for good in ["Cassandra", "Assassin", "Dickens", "Titan", "Hancock", "Commander", "Classic", "Therapist", "Bassist"] {
            assert!(!w.bad_name(good), "{} should be allowed", good);
        }
    }

    #[test]
    fn admin_words() {
        let mut w = built_in();
        parse("# a comment\nzork\n=blip\n", &mut w);
        assert_eq!(w.mask("a zorkish blip but blipping"), "a ******* **** but blipping");
        assert!(w.bad_name("TheZorker") && w.bad_name("Blip") && !w.bad_name("Blipper"));
    }
}
