//! `search.json` in Reef's data dir: which backend answers Find's search
//! and which its ask, and how much the built-in index keeps. Read when Reef
//! starts. With no file, Find searches the built-in index and offers no Ask.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use super::http::{Headers, Url};
use crate::record::config::Begin;

pub const FILE: &str = "search.json";
/// The most asks one backend may be given at once.
pub const ASK_CONCURRENCY_MAX: usize = 64;
/// The built-in index's name, as `default` and a request's `backend` give
/// it. No configured backend may take it.
pub const BUILTIN: &str = "builtin";

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The backend `search` goes to when a request names none.
    #[serde(default = "builtin")]
    pub default: String,
    /// The backend `ask` goes to when a request names none: one with
    /// `ask: true`. Left out, the first such backend by name.
    #[serde(default)]
    pub ask_default: Option<String>,
    #[serde(default)]
    pub backends: BTreeMap<String, Backend>,
    #[serde(default)]
    pub index: IndexConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default: builtin(),
            ask_default: None,
            backends: BTreeMap::new(),
            index: IndexConfig::default(),
        }
    }
}

/// A search backend: a service that answers `POST <url>/search`, and
/// `POST <url>/ask` when `ask` is set.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Backend {
    pub url: String,
    /// It answers questions: Reef offers Ask.
    #[serde(default)]
    pub ask: bool,
    /// Asks it is given at once; more wait in Reef.
    #[serde(default = "one")]
    pub ask_concurrency: usize,
    /// How long a search waits for its answer, and between the lines of
    /// one that streams, before Reef answers from its built-in index.
    #[serde(default = "search_wait")]
    pub timeout_ms: u64,
    /// How long an ask may take, waiting its turn included.
    #[serde(default = "ask_wait")]
    pub ask_timeout_ms: u64,
    /// The environment variable holding a token sent as `Authorization:
    /// Bearer`, as a recording sink's `token_env`.
    #[serde(default)]
    pub token_env: Option<String>,
    /// Headers sent with each request, such as a key. Never logged.
    #[serde(default)]
    pub headers: Headers,
}

/// The built-in index: what it takes from the recorder, and how much it keeps.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IndexConfig {
    /// Off, Reef keeps no index: a search that has no backend finds nothing.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Where it begins on an agent it has not seen. Always at its end, so
    /// what happens from now is searchable at once; with `start` (the
    /// default) its history, as far back as the daemon holds it, is read
    /// too, slowly, behind ([`super::backfill`]).
    #[serde(default = "from_start")]
    pub from: Begin,
    /// Entries in each page of history the backfill reads.
    #[serde(default = "backfill_page")]
    pub backfill_page: u32,
    /// The pause after each page of history, on each host.
    #[serde(default = "backfill_pause")]
    pub backfill_pause_ms: u64,
    /// The kinds of record indexed.
    #[serde(default = "default_kinds")]
    pub kinds: Vec<String>,
    /// Records older than this many days are dropped.
    #[serde(default = "ninety")]
    pub max_days: u32,
    /// The most the index may hold, as pages in use, not file size.
    #[serde(default = "a_gibibyte")]
    pub max_bytes: u64,
    /// A record's searchable text is cut to this many bytes.
    #[serde(default = "body_max")]
    pub max_body: usize,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            from: from_start(),
            backfill_page: backfill_page(),
            backfill_pause_ms: backfill_pause(),
            kinds: default_kinds(),
            max_days: ninety(),
            max_bytes: a_gibibyte(),
            max_body: body_max(),
        }
    }
}

fn builtin() -> String {
    BUILTIN.into()
}

fn one() -> usize {
    1
}

fn yes() -> bool {
    true
}

fn search_wait() -> u64 {
    2_000
}

fn ask_wait() -> u64 {
    120_000
}

fn from_start() -> Begin {
    Begin::Start
}

fn backfill_page() -> u32 {
    super::backfill::PAGE
}

fn backfill_pause() -> u64 {
    super::backfill::PAUSE.as_millis() as u64
}

/// What someone would look for: what was asked, said, run and reported.
/// Thoughts are left out, as are turn summaries, which repeat a prompt and
/// a reply already in.
fn default_kinds() -> Vec<String> {
    ["prompt", "reply", "tool_call", "todo", "error", "notice"]
        .map(String::from)
        .into()
}

fn ninety() -> u32 {
    90
}

fn a_gibibyte() -> u64 {
    1 << 30
}

fn body_max() -> usize {
    32 * 1024
}

/// A backend's or proxy target's name: letters, digits, `-` and `_`.
pub fn check_name(name: &str) -> Result<(), String> {
    let valid =
        !name.is_empty() && (name.chars()).all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    if valid {
        Ok(())
    } else {
        Err(format!("name {name:?}: letters, digits, - and _ only"))
    }
}

impl Config {
    /// No backends and no index: what a Reef with nowhere to keep one runs
    /// with, such as one in a test.
    pub fn off() -> Self {
        let mut config = Self::default();
        config.index.enabled = false;
        config
    }

    /// The config at `path`; none when the file is missing.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("{}: {err}", path.display())),
        };
        // As for hosts.json: Windows editors save a byte-order mark.
        let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        let config: Self =
            serde_json::from_slice(json).map_err(|err| format!("{}: {err}", path.display()))?;
        config
            .check()
            .map_err(|err| format!("{}: {err}", path.display()))?;
        Ok(Some(config))
    }

    pub fn check(&self) -> Result<(), String> {
        for (name, backend) in &self.backends {
            check_name(name).map_err(|err| format!("backend {err}"))?;
            if name == BUILTIN {
                return Err(format!(
                    "a backend may not be called {BUILTIN:?}: that is Reef's own index"
                ));
            }
            Url::parse(&backend.url).map_err(|err| format!("backend {name:?}: url {err}"))?;
            if !(1..=ASK_CONCURRENCY_MAX).contains(&backend.ask_concurrency) {
                return Err(format!(
                    "backend {name:?}: ask_concurrency is between 1 and {ASK_CONCURRENCY_MAX}"
                ));
            }
            if backend.token_env.as_deref().is_some_and(str::is_empty) {
                return Err(format!("backend {name:?}: an empty token_env"));
            }
        }
        if self.default != BUILTIN && !self.backends.contains_key(&self.default) {
            return Err(format!("default: no backend called {:?}", self.default));
        }
        if let Some(ask) = &self.ask_default {
            match self.backends.get(ask) {
                Some(backend) if backend.ask => {}
                Some(_) => return Err(format!("ask_default: {ask:?} has no \"ask\": true")),
                None => return Err(format!("ask_default: no backend called {ask:?}")),
            }
        }
        if !(1024..=1024 * 1024).contains(&self.index.max_body) {
            return Err("index.max_body: between 1024 and 1048576 bytes".into());
        }
        if self.index.max_days == 0 {
            return Err("index.max_days: at least 1".into());
        }
        if !(1..=1000).contains(&self.index.backfill_page) {
            return Err("index.backfill_page: between 1 and 1000".into());
        }
        Ok(())
    }

    /// The backend `ask` goes to when a request names none.
    pub fn ask_default(&self) -> Option<&str> {
        self.ask_default.as_deref().or_else(|| {
            (self.backends.iter())
                .find(|(_, backend)| backend.ask)
                .map(|(name, _)| name.as_str())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config, String> {
        let config: Config = serde_json::from_str(text).map_err(|err| err.to_string())?;
        config.check()?;
        Ok(config)
    }

    #[test]
    fn backends_with_the_defaults_filled_in() {
        let config = parse(
            r#"{ "default": "kw", "backends": {
                "kw": { "url": "http://127.0.0.1:8791" },
                "deep": { "url": "https://search.example/reef", "ask": true,
                          "ask_concurrency": 2, "headers": { "X-Key": "k" } } } }"#,
        )
        .unwrap();
        let kw = &config.backends["kw"];
        assert_eq!((kw.timeout_ms, kw.ask_timeout_ms), (2_000, 120_000));
        assert!(!kw.ask && kw.ask_concurrency == 1);
        assert_eq!(config.ask_default(), Some("deep"));
        assert!(config.index.enabled);
        assert_eq!(config.index.from, Begin::Start);
        assert_eq!(config.index.max_days, 90);
        assert_eq!(config.index.max_bytes, 1 << 30);
        assert!(!config.index.kinds.contains(&"turn_finished".to_string()));
        // No file is the built-in index alone.
        assert_eq!(Config::default().ask_default(), None);
        assert_eq!(Config::default().default, BUILTIN);
    }

    #[test]
    fn a_broken_config_says_what_is_wrong() {
        let bad = |text: &str, problem: &str| {
            let err = parse(text).unwrap_err();
            assert!(err.contains(problem), "{text}: {err}");
        };
        bad(r#"{ "default": "nope" }"#, "no backend called");
        bad(
            r#"{ "backends": { "builtin": { "url": "http://a.test" } } }"#,
            "Reef's own index",
        );
        bad(
            r#"{ "backends": { "a b": { "url": "http://a.test" } } }"#,
            "letters",
        );
        bad(
            r#"{ "backends": { "a": { "url": "http://u:p@a.test" } } }"#,
            "user or password",
        );
        bad(
            r#"{ "ask_default": "a", "backends": { "a": { "url": "http://a.test" } } }"#,
            "no \"ask\"",
        );
        bad(
            r#"{ "backends": { "a": { "url": "http://a.test", "ask_concurrency": 0 } } }"#,
            "between 1 and 64",
        );
        bad(
            r#"{ "backends": { "a": { "url": "http://a.test", "ask_concurrency": 4294967296 } } }"#,
            "between 1 and 64",
        );
        bad(r#"{ "index": { "max_body": 10 } }"#, "max_body");
        bad(r#"{ "defualt": "builtin" }"#, "unknown field");
    }
}
