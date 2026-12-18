//! Paseo's forgiving text search (`packages/protocol/src/search/text-match.ts`
//! at v0.21.5, with typos allowed), as its host filters archives with it. Its
//! app ranks the archive it holds with the same rules, so a row it shows as
//! someone types must be one the host finds too.
//!
//! Only the class of a match is kept, not Paseo's score: nothing here orders
//! by position.

/// How closely a query matched (`MatchClass`), closest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchClass {
    /// Every token starts a word.
    Word,
    /// Some token is only inside a word.
    InsideWord,
    /// Some token is scattered across a word, or misspelled.
    Scattered,
}

/// `textFieldsMatchClass`: the class of the query's loosest token, or `None`
/// when some token matches no field.
pub fn match_class(query: &str, fields: &[&str]) -> Option<MatchClass> {
    let fields: Vec<Vec<char>> = (fields.iter())
        .map(|field| field.to_lowercase().chars().collect())
        .collect();
    let mut loosest = MatchClass::Word;
    for token in query.to_lowercase().split_whitespace() {
        let token: Vec<char> = token.chars().collect();
        let best = (fields.iter())
            .filter_map(|field| token_class(&token, field))
            .min()?;
        loosest = loosest.max(best);
    }
    Some(loosest)
}

/// Paseo's words are `[a-z0-9]+` whatever the language.
fn in_word(c: &char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

fn token_class(token: &[char], text: &[char]) -> Option<MatchClass> {
    let mut found = (text.windows(token.len()).enumerate())
        .filter(|(_, window)| *window == token)
        .map(|(at, _)| at)
        .peekable();
    if found.peek().is_some() {
        let starts_word = found.any(|at| at == 0 || !in_word(&text[at - 1]));
        return Some(match starts_word {
            true => MatchClass::Word,
            false => MatchClass::InsideWord,
        });
    }
    let scattered = (text.split(|c| c.is_whitespace())).any(|word| {
        let mut letters = word.iter();
        token.iter().all(|c| letters.any(|letter| letter == c))
    });
    (scattered || misspelled(token, text)).then_some(MatchClass::Scattered)
}

/// `scoreFuzzyMatch` with `fuzzyPolicyForToken`: a word, or the start of one,
/// within a typo or two. A token of four letters gets only a swap of
/// neighbours: one free letter would turn "main" into "mail" and "rain".
fn misspelled(token: &[char], text: &[char]) -> bool {
    let edits = match token.len() {
        0..=3 => return false,
        4..=7 => 1,
        _ => 2,
    };
    (text.split(|c| !in_word(c))).any(|word| {
        [word.len(), token.len(), token.len() + edits]
            .into_iter()
            .map(|len| &word[..len.min(word.len())])
            // Too far by length alone; a search runs under the store's lock.
            .filter(|start| start.len().abs_diff(token.len()) <= edits)
            .any(|start| match token.len() {
                4 => swapped(token, start),
                _ => edit_distance(token, start) <= edits,
            })
    })
}

/// Whether the two differ by one swap of neighbouring characters.
fn swapped(a: &[char], b: &[char]) -> bool {
    let Some(at) = a.iter().zip(b).position(|(a, b)| a != b) else {
        return false;
    };
    a.len() == b.len()
        && at + 1 < a.len()
        && a[at] == b[at + 1]
        && a[at + 1] == b[at]
        && a[at + 2..] == b[at + 2..]
}

/// Damerau-Levenshtein distance, a swap of neighbours being one edit.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut before: Vec<usize> = Vec::new();
    let mut above: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let mut cost = (row[j - 1] + 1)
                .min(above[j] + 1)
                .min(above[j - 1] + usize::from(a[i - 1] != b[j - 1]));
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                cost = cost.min(before[j - 2] + 1);
            }
            row.push(cost);
        }
        before = std::mem::replace(&mut above, row);
    }
    above[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    use MatchClass::{InsideWord, Scattered, Word};

    /// `text-match.test.ts`, by class: its tiers 0-3 are a word's start, 4
    /// is inside one, 5 (in order within a word) and 6 (a typo) are
    /// scattered.
    #[test]
    fn it_matches_as_paseo_does() {
        let one = |query: &str, text: &str| match_class(query, &[text]);
        assert_eq!(one("", "anything"), Some(Word));
        assert_eq!(one("PI", "pi"), Some(Word));
        assert_eq!(one("pi", "feat/pi-direct-sdk"), Some(Word));
        assert_eq!(one("par", "a/party"), Some(Word));
        assert_eq!(one("202", "#202 feat"), Some(Word));
        assert_eq!(one("art", "party"), Some(InsideWord));
        assert_eq!(one("ab", "xxab x-ab-y"), Some(Word), "the closest counts");
        assert_eq!(one("trmnl", "Fix terminal resizing"), Some(Scattered));
        assert_eq!(one("pasbab", "paseo-babysit"), Some(Scattered));
        assert_eq!(one("xyz", "feat/pi-direct-sdk"), None);
        assert_eq!(one("terminal", "term inal"), None);
    }

    #[test]
    fn typos_are_forgiven_by_length() {
        let one = |query: &str, text: &str| match_class(query, &[text]);
        assert_eq!(one("bulling", "add stripe billing"), Some(Scattered));
        assert_eq!(
            one("confug", "revamp configuration editor"),
            Some(Scattered)
        );
        assert_eq!(one("stipe", "stripe"), Some(Scattered));
        // Two edits, which five letters do not get.
        assert_eq!(one("stpie", "add stripe billing"), None);
        assert_eq!(one("configruatoin", "configuration"), Some(Scattered));
        assert_eq!(one("zzzzzz", "add stripe billing"), None);
        // Four letters: a swap, and nothing else.
        assert_eq!(one("mian", "switch to main"), Some(Scattered));
        assert_eq!(one("mian", "feat/mainline-fix"), Some(Scattered));
        for near_miss in ["mial", "rain", "maid"] {
            assert_eq!(one(near_miss, "switch to main"), None, "{near_miss}");
        }
        assert_eq!(one("ip", "pi"), None, "three letters or fewer are exact");
    }

    #[test]
    fn every_token_must_match_some_field_and_the_loosest_decides() {
        let fields = ["add stripe billing", "main"];
        assert_eq!(match_class("stripe main", &fields), Some(Word));
        assert_eq!(match_class("stripe rosetta", &fields), None);
        assert_eq!(match_class("fix auth", &["fix", "oauth"]), Some(InsideWord));
        assert_eq!(match_class("fix lgn", &["fix", "login"]), Some(Scattered));
    }
}
