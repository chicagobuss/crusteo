//! What a client asks for, and how the built-in index reads it: in search
//! mode, every word, the last one as a prefix since it is still being typed;
//! in question mode (for an ask with no backend to answer it), any of the
//! words that carry meaning, best first.

use serde_json::{Map, Value};

/// The most hits one answer holds.
pub const LIMIT_MAX: usize = 200;
const LIMIT_DEFAULT: usize = 50;
const MAX_STRICT_TERMS: usize = 64;
const MAX_QUESTION_WORDS: usize = 32;
const MAX_SNIPPET_WORDS: usize = 16;
const MAX_SNIPPET_SCAN: usize = 32 * 1024;

/// A request to `/api/search` or `/api/ask`.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub q: String,
    pub filters: Filters,
    pub limit: usize,
    pub cursor: Option<String>,
    /// The backend a client picked, by name.
    pub backend: Option<String>,
    /// The body as it came, which a backend is sent without `backend`.
    pub body: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Filters {
    pub host: Option<String>,
    /// A workspace's title or id.
    pub workspace: Option<String>,
    pub label: Option<String>,
    pub kind: Option<String>,
    /// Milliseconds since the epoch.
    pub since: Option<i64>,
    pub until: Option<i64>,
}

impl Request {
    /// A request's body, or what is wrong with it, for a `400`.
    pub fn parse(body: &Value) -> Result<Self, String> {
        let Some(fields) = body.as_object() else {
            return Err("The body is not a JSON object".into());
        };
        let q = match &fields.get("q") {
            Some(Value::String(q)) => q.clone(),
            _ => return Err("\"q\" is missing, or not a string".into()),
        };
        let text = |value: Option<&Value>, name: &str| -> Result<Option<String>, String> {
            match value {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) if text.is_empty() => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(format!("\"{name}\" is not a string")),
            }
        };
        let time = |value: Option<&Value>, name: &str| -> Result<Option<i64>, String> {
            match text(value, name)? {
                None => Ok(None),
                Some(at) => parse_rfc3339(&at).map(Some).ok_or_else(|| {
                    format!("\"{name}\" is not a time such as 2026-11-15T00:00:00Z")
                }),
            }
        };
        let filters = match fields.get("filters") {
            None | Some(Value::Null) => Filters::default(),
            Some(Value::Object(f)) => Filters {
                host: text(f.get("host"), "filters.host")?,
                workspace: text(f.get("workspace"), "filters.workspace")?,
                label: text(f.get("label"), "filters.label")?,
                kind: text(f.get("kind"), "filters.kind")?,
                since: time(f.get("since"), "filters.since")?,
                until: time(f.get("until"), "filters.until")?,
            },
            Some(_) => return Err("\"filters\" is not an object".into()),
        };
        let limit = match fields.get("limit") {
            None | Some(Value::Null) => LIMIT_DEFAULT,
            Some(limit) => {
                let limit = limit.as_u64().ok_or("\"limit\" is not a whole number")?;
                (limit as usize).clamp(1, LIMIT_MAX)
            }
        };
        Ok(Self {
            q,
            filters,
            limit,
            cursor: text(fields.get("cursor"), "cursor")?,
            backend: text(fields.get("backend"), "backend")?,
            body: fields.clone(),
        })
    }

    /// The body a backend is sent: the client's, without `backend`, with
    /// its `limit` kept within [`LIMIT_MAX`] and its cursor as the backend
    /// gave it, without the name Reef puts in front.
    pub fn forwarded(&self) -> Vec<u8> {
        let mut body = self.body.clone();
        body.remove("backend");
        if body.contains_key("limit") {
            body.insert("limit".into(), Value::from(self.limit));
        }
        if let Some(cursor) = &self.cursor {
            body.insert("cursor".into(), Value::from(cursor.clone()));
        }
        serde_json::to_vec(&body).expect("JSON")
    }
}

/// Parses an RFC 3339 timestamp with `Z` or `±HH:MM` offset into UTC epoch
/// milliseconds.
pub(crate) fn parse_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = text.get(range)?;
        if !slice.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        slice.parse::<i64>().ok()
    };
    let (y, mo, d) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let (h, mi, s) = (digits(11..13)?, digits(14..16)?, digits(17..19)?);
    if !(1..=12).contains(&mo)
        || !(0..=23).contains(&h)
        || !(0..=59).contains(&mi)
        || !(0..=59).contains(&s)
    {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let max_day = match mo {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=max_day).contains(&d) {
        return None;
    }
    let mut pos = 19;
    let millis = if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == start {
            return None;
        }
        let frac = &text[start..pos.min(start + 3)];
        format!("{frac:0<3}").parse::<i64>().ok()?
    } else {
        0
    };
    let offset_ms = match bytes.get(pos) {
        Some(b'Z' | b'z') if bytes.len() == pos + 1 => 0,
        Some(b'+' | b'-') if bytes.len() == pos + 6 && bytes[pos + 3] == b':' => {
            let sign = if bytes[pos] == b'-' { -1 } else { 1 };
            let oh = digits(pos + 1..pos + 3)?;
            let om = digits(pos + 4..pos + 6)?;
            if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
                return None;
            }
            sign * (oh * 3600 + om * 60) * 1000
        }
        _ => return None,
    };
    let y_adj = if mo <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    ((days * 86_400 + h * 3600 + mi * 60 + s) * 1000 + millis).checked_sub(offset_ms)
}

/// The words of a query: runs of letters, digits and `_`, as the index's
/// tokenizer splits text, lower case.
pub fn words(q: &str) -> Vec<String> {
    q.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The FTS5 query for search mode: each term the user typed as a phrase,
/// all of them, the last also as a prefix. A term with punctuation in it,
/// such as `src/main.rs` or `permission-denied`, is a phrase of its words.
/// None when nothing in `q` can match.
pub fn strict(q: &str) -> Option<String> {
    let terms: Vec<Vec<String>> = q
        .split_whitespace()
        .map(words)
        .filter(|words| !words.is_empty())
        .take(MAX_STRICT_TERMS)
        .collect();
    let last = terms.len().checked_sub(1)?;
    let ends_typing = !q.ends_with(char::is_whitespace);
    let parts: Vec<String> = (terms.iter().enumerate())
        .map(|(index, words)| {
            let phrase = format!("\"{}\"", words.join(" "));
            // A one-letter prefix matches too much to be worth it.
            let tail = words.last().map_or(0, |word| word.chars().count());
            if index == last && ends_typing && tail >= 2 {
                typing(words, &phrase)
            } else {
                phrase
            }
        })
        .collect();
    Some(parts.join(" AND "))
}

/// The word still being typed, as a prefix. The index keeps words stemmed
/// (`building` as `build`), and a half-typed word is stemmed as it is, so
/// `buildi*` would find nothing until the word is done. So a word of five
/// letters or more is also looked for as its stem may be: itself cut by up
/// to four letters, as whole words, down to four letters.
fn typing(words: &[String], phrase: &str) -> String {
    let [word] = words else {
        return format!("{phrase}*");
    };
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 5 {
        return format!("{phrase}*");
    }
    let shorter = (chars.len().saturating_sub(4).max(4)..chars.len())
        .rev()
        .map(|end| format!("\"{}\"", chars[..end].iter().collect::<String>()));
    let any: Vec<String> = std::iter::once(format!("{phrase}*"))
        .chain(shorter)
        .collect();
    format!("({})", any.join(" OR "))
}

/// The FTS5 query for question mode: the words that carry meaning, any of
/// them. None when there are none.
pub fn question(q: &str) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    let words: Vec<String> = (words(q).into_iter())
        .filter(|word| word.chars().count() > 1 && !STOP.contains(&word.as_str()))
        .filter(|word| seen.insert(word.clone()))
        .take(MAX_QUESTION_WORDS)
        .map(|word| format!("\"{word}\""))
        .collect();
    (!words.is_empty()).then(|| words.join(" OR "))
}

/// Words a question is full of that say nothing about what it is after.
const STOP: &[&str] = &[
    "a",
    "about",
    "after",
    "again",
    "all",
    "also",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "been",
    "before",
    "being",
    "between",
    "both",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "done",
    "for",
    "from",
    "get",
    "got",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "him",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "just",
    "me",
    "more",
    "most",
    "my",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "out",
    "over",
    "own",
    "same",
    "she",
    "should",
    "so",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "them",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "would",
    "you",
    "your",
    "latest",
    "last",
    "tell",
    "show",
    "find",
    "anything",
    "something",
    "thing",
    "things",
    "know",
    "said",
    "say",
];

/// How much of a record a hit shows, in bytes, about the match.
const SNIPPET: usize = 200;
const BEFORE: usize = 60;

/// Up to [`MAX_SNIPPET_WORDS`] unique lower-cased words from `q`, bounded so
/// huge queries do not turn snippet creation into quadratic CPU work.
pub fn snippet_words(q: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    words(q)
        .into_iter()
        .filter(|word| seen.insert(word.clone()))
        .take(MAX_SNIPPET_WORDS)
        .collect()
}

/// Where in `body` the first of `words` (lower case) is, as a byte offset
/// into `body` itself, at a character's start. Lower case can change a
/// character's length, so the lowered text is matched with a map back to
/// where each of its bytes came from, never with its own offsets.
pub fn first_match(body: &str, words: &[String]) -> Option<usize> {
    if words.is_empty() {
        return None;
    }
    let mut limit = body.len().min(MAX_SNIPPET_SCAN);
    while !body.is_char_boundary(limit) {
        limit -= 1;
    }
    let body = &body[..limit];
    let mut lower = String::with_capacity(body.len());
    let mut from = Vec::with_capacity(body.len());
    for (at, c) in body.char_indices() {
        for low in c.to_lowercase() {
            lower.push(low);
            from.resize(lower.len(), at);
        }
    }
    (words.iter())
        .take(MAX_SNIPPET_WORDS)
        .filter(|word| !word.is_empty())
        .filter_map(|word| lower.find(word.as_str()))
        .min()
        .map(|at| from[at])
}

/// The part of `body` a hit shows: around the first place one of `words` is,
/// else its start; `…` where it was cut.
pub fn snippet_for(body: &str, words: &[String]) -> String {
    let at = first_match(body, words).unwrap_or(0);
    let mut start = at.saturating_sub(BEFORE);
    while !body.is_char_boundary(start) {
        start -= 1;
    }
    // Not mid-word, when a space is near: just past it, however wide it is.
    if start > 0
        && let Some((space, c)) = body[start..at]
            .char_indices()
            .find(|(_, c)| c.is_whitespace())
    {
        start += space + c.len_utf8();
    }
    let mut end = (start + SNIPPET).min(body.len());
    while !body.is_char_boundary(end) {
        end += 1;
    }
    let mut text = body[start..end].trim().to_string();
    if start > 0 {
        text.insert(0, '…');
    }
    if end < body.len() {
        text.push('…');
    }
    text
}

/// The part of `body` a hit shows: around the first place one of the
/// query's words is, else its start; `…` where it was cut. What is between
/// the `…` is the body's own text, unchanged.
pub fn snippet(body: &str, q: &str) -> String {
    snippet_for(body, &snippet_words(q))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_request_is_read_with_its_defaults() {
        let request = Request::parse(&json!({ "q": "permission denied", "backend": "kw",
            "filters": { "host": "devbox", "kind": "tool_call", "since": "2026-11-15T00:00:00Z",
                         "until": null } }))
        .unwrap();
        assert_eq!(request.limit, 50);
        assert_eq!(request.filters.host.as_deref(), Some("devbox"));
        assert_eq!(
            request.filters.since,
            fleet::clock::parse_iso("2026-11-15T00:00:00Z")
        );
        assert_eq!(request.filters.until, None);
        assert_eq!(request.backend.as_deref(), Some("kw"));
        let forwarded: Value = serde_json::from_slice(&request.forwarded()).unwrap();
        assert_eq!(forwarded["q"], "permission denied");
        assert!(forwarded.get("backend").is_none());
        assert_eq!(forwarded["filters"]["kind"], "tool_call");
        assert_eq!(
            Request::parse(&json!({ "q": "x", "limit": 5000 }))
                .unwrap()
                .limit,
            200
        );
        for bad in [
            json!([]),
            json!({}),
            json!({ "q": 1 }),
            json!({ "q": "x", "filters": [] }),
            json!({ "q": "x", "filters": { "since": "yesterday" } }),
            json!({ "q": "x", "filters": { "since": "2026-11-15T00:00:00" } }),
            json!({ "q": "x", "filters": { "since": "2026-11-15T00:00:00+25:00" } }),
            json!({ "q": "x", "limit": "ten" }),
        ] {
            assert!(Request::parse(&bad).is_err(), "{bad}");
        }
        let offset = Request::parse(&json!({
            "q": "x",
            "filters": { "since": "2026-11-15T10:00:00-06:00", "until": "2026-11-15T10:00:00+05:30" }
        }))
        .unwrap();
        assert_eq!(offset.filters.since, parse_rfc3339("2026-11-15T16:00:00Z"));
        assert_eq!(offset.filters.until, parse_rfc3339("2026-11-15T04:30:00Z"));
    }

    #[test]
    fn search_mode_wants_every_word_and_the_last_as_a_prefix() {
        assert_eq!(
            strict("permission den").as_deref(),
            Some(r#""permission" AND "den"*"#)
        );
        // A finished word is not a prefix; a path is a phrase of its parts.
        assert_eq!(
            strict("src/main.rs fix ").as_deref(),
            Some(r#""src main rs" AND "fix""#)
        );
        // Quotes and FTS5's own syntax are words like any other.
        assert_eq!(
            strict(r#"NEAR("a" OR bc*"#).as_deref(),
            Some(r#""near a" AND "or" AND "bc"*"#)
        );
        assert_eq!(strict("fix a").as_deref(), Some(r#""fix" AND "a""#));
        assert_eq!(strict("  ?! "), None);
        // A longer word being typed may be past its stem.
        assert_eq!(
            strict("buildi").as_deref(),
            Some(r#"("buildi"* OR "build" OR "buil")"#)
        );
        assert_eq!(
            strict("run_tests").as_deref(),
            Some(r#"("run_tests"* OR "run_test" OR "run_tes" OR "run_te" OR "run_t")"#)
        );
    }

    #[test]
    fn question_mode_keeps_the_words_that_carry_meaning() {
        assert_eq!(
            question("What's the latest on the release checklist?").as_deref(),
            Some(r#""release" OR "checklist""#)
        );
        assert_eq!(question("what is it?"), None);
    }

    #[test]
    fn a_snippet_is_the_bodys_own_text_about_the_match() {
        let body = format!(
            "{} the build failed: permission denied {}",
            "x ".repeat(100),
            "y ".repeat(200)
        );
        let snippet = snippet(&body, "Permission");
        assert!(
            snippet.starts_with('…') && snippet.ends_with('…'),
            "{snippet}"
        );
        assert!(snippet.contains("permission denied"));
        assert!(body.contains(snippet.trim_matches('…')));
        assert_eq!(super::snippet("short one", "zzz"), "short one");
        // Not cut inside a character.
        let wide = "é".repeat(300);
        assert!(super::snippet(&wide, "é").ends_with('…'));
        // A wide space before the match, and lower case that changes lengths.
        let spaced = format!("{}\u{a0}permission", "a".repeat(100));
        assert!(super::snippet(&spaced, "permission").contains("permission"));
        let folded = format!("ẞ{}éneedleİ", " ".repeat(70));
        assert!(super::snippet(&folded, "needle").contains("needle"));
    }

    /// Bodies and queries of every awkward kind of character: never a
    /// panic, and the snippet is always the body's own text.
    #[test]
    fn snippets_never_split_a_character_whatever_the_text() {
        const PARTS: &[&str] = &[
            "a", "Z", " ", "\u{a0}", "\u{2003}", "\u{3000}", "\n", "é", "ẞ", "İ", "K", "ﬃ", "😀",
            "needle", "NEEDLE", "_", "ß", "Σ", "ς", "日本",
        ];
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        for _ in 0..3000 {
            let length = next(120);
            let body: String = (0..length).map(|_| PARTS[next(PARTS.len())]).collect();
            let q: String = (0..next(3) + 1).map(|_| PARTS[next(PARTS.len())]).collect();
            let shown = super::snippet(&body, &q);
            for part in shown.split('…').filter(|part| !part.is_empty()) {
                assert!(body.contains(part), "{body:?} {q:?} {shown:?}");
            }
        }
    }

    #[test]
    fn giant_queries_and_bodies_stay_bounded_when_making_snippets() {
        let q: String = (0..10_000).map(|i| format!("w{i} ")).collect();
        let body = format!("{} needle {}", "a ".repeat(64 * 1024), "b ".repeat(100));
        let started = std::time::Instant::now();
        let shown = snippet(&body, &q);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(!shown.is_empty());
        for part in shown.split('…').filter(|part| !part.is_empty()) {
            assert!(body.contains(part));
        }
    }
}
