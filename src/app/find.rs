//! Find through Reef: in reef mode, Reef is a find source like an
//! extension's, first among them. Search asks `POST /api/search` and waits
//! for Reef's backend and the fallback Reef runs when that backend is
//! quiet, Ask `POST /api/ask` (as long as an ask takes),
//! both with the device token; answers are read a line at a time as they
//! stream, and dropping them drops the request, so Reef can stop its backend.
//! Whether Reef offers Ask is what its `/api/settings` says, read with the
//! rest of Reef's state.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::gpui::{App, SharedString};
use serde_json::{Value, json};

use crate::app::Core;
use crate::app::reef::ReefLink;
use crate::extensions::{Answers, Excerpt, FindSource, Found};

/// How long a search waits for its first answer, and for all of it.
/// Reef gives its backend two seconds, then answers from its own index.
/// Both of those happen after the request is sent.
const SEARCH_FIRST: Duration = Duration::from_secs(4);
const SEARCH_ALL: Duration = Duration::from_secs(8);
/// How long an ask may take: past Reef's own default for its backends.
const ASK_ALL: Duration = Duration::from_secs(150);

/// Reef, as a find source.
#[derive(Debug)]
pub struct ReefFind {
    link: ReefLink,
    /// Reef offers Ask: a backend of its answers questions.
    asks: AtomicBool,
}

impl ReefFind {
    pub fn new(link: ReefLink) -> Self {
        Self {
            link,
            asks: AtomicBool::new(false),
        }
    }

    /// What Reef's `/api/settings` says Find has: whether it offers Ask.
    pub fn offer(&self, settings: &Value) {
        let asks = settings["search"]["ask"].as_bool().unwrap_or(false);
        self.asks.store(asks, Ordering::Relaxed);
    }

    fn call(&self, path: &str, body: Value, first: Duration, all: Duration) -> Answers {
        let url = match http_lines::Url::parse(self.link.url.trim()) {
            Ok(url) => url,
            Err(err) => return Answers::once(Err(format!("Reef's address {err}"))),
        };
        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        if let Some(token) = &self.link.token {
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
        }
        let call = http_lines::Call {
            target: url.target(path),
            url,
            method: "POST".into(),
            headers,
            body: body.to_string().into_bytes(),
            first,
            between: first,
            total: all,
        };
        Answers::lines(http_lines::lines(call), found)
    }
}

impl FindSource for ReefFind {
    fn name(&self) -> SharedString {
        "Reef".into()
    }

    fn search(&self, query: &str) -> Answers {
        let body = json!({ "q": query, "limit": 50 });
        self.call("/api/search", body, SEARCH_FIRST, SEARCH_ALL)
    }

    fn asks(&self) -> bool {
        self.asks.load(Ordering::Relaxed)
    }

    fn ask(&self, query: &str) -> Option<Answers> {
        let body = json!({ "q": query, "limit": 50 });
        Some(self.call("/api/ask", body, ASK_ALL, ASK_ALL))
    }
}

/// One of Reef's answers, as Find takes it: its hits as excerpts, then the
/// agents it names that no hit is of, with why.
pub fn found(bytes: &[u8]) -> Result<Found, String> {
    let answer: Value =
        serde_json::from_slice(bytes).map_err(|err| format!("Reef's answer: {err}"))?;
    let text = |value: &Value| value.as_str().map(str::to_string);
    let mut excerpts: Vec<Excerpt> = (answer["hits"].as_array().into_iter().flatten())
        .filter_map(|hit| {
            Some(Excerpt {
                host: text(&hit["host"]).map(fleet::HostId::new),
                agent: text(&hit["agent_id"])?,
                text: text(&hit["snippet"]).unwrap_or_default(),
                record: text(&hit["record_id"]),
                kind: text(&hit["kind"]),
                at: text(&hit["at"]),
                title: text(&hit["title"]),
                workspace: text(&hit["workspace"]),
            })
        })
        .collect();
    for agent in answer["agents"].as_array().into_iter().flatten() {
        let (Some(host), Some(id)) = (text(&agent["host"]), text(&agent["agent_id"])) else {
            continue;
        };
        let host = fleet::HostId::new(host);
        if excerpts
            .iter()
            .any(|e| e.agent == id && e.host.as_ref() == Some(&host))
        {
            continue;
        }
        excerpts.push(Excerpt {
            host: Some(host),
            agent: id,
            text: text(&agent["reason"]).unwrap_or_default(),
            title: text(&agent["title"]),
            ..Default::default()
        });
    }
    Ok(Found {
        excerpts,
        answer: text(&answer["answer"]),
        note: text(&answer["note"]),
    })
}

/// Every find source, Reef's first in reef mode, then extensions'.
pub fn sources(core: &Core, cx: &App) -> Vec<Arc<dyn FindSource>> {
    let mut sources: Vec<Arc<dyn FindSource>> = Vec::new();
    if let Some(reef) = core
        .store
        .read(cx)
        .reef
        .as_ref()
        .and_then(|r| r.find.clone())
    {
        sources.push(reef);
    }
    sources.extend(core.extensions.read(cx).find.iter().cloned());
    sources
}

/// The source Ask goes to: the first that answers questions now. None while
/// a filter keeps agents off: an answer is free text, and could be about
/// them.
pub fn asker(core: &Core, cx: &App) -> Option<Arc<dyn FindSource>> {
    if core.store.read(cx).filter().is_some() {
        return None;
    }
    sources(core, cx).into_iter().find(|source| source.asks())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reefs_answer_is_read_as_excerpts_an_answer_and_a_note() {
        let answer = json!({
            "answer": "The suite hangs on a fixture.",
            "agents": [ { "host": "box", "agent_id": "a1", "reason": "ran it" },
                        { "host": "box", "agent_id": "a2", "reason": "fixed it" } ],
            "hits": [ { "record_id": "box/a1/e1/42", "host": "box", "agent_id": "a1",
                        "kind": "reply", "at": "2026-11-22T18:04:12Z", "snippet": "hangs" },
                      { "snippet": "whose?" } ],
            "note": "kw did not answer in time; showing Reef's built-in index",
        });
        let found = found(answer.to_string().as_bytes()).unwrap();
        assert_eq!(
            found.answer.as_deref(),
            Some("The suite hangs on a fixture.")
        );
        assert!(found.note.unwrap().contains("built-in index"));
        assert_eq!(found.excerpts.len(), 2, "a hit, and the agent no hit is of");
        let hit = &found.excerpts[0];
        assert_eq!(hit.host, Some(fleet::HostId::new("box")));
        let entry = hit.entry().unwrap();
        assert_eq!(entry.epoch, "e1");
        assert_eq!(entry.seq, 42);
        assert_eq!(entry.at, "2026-11-22T18:04:12Z");
        assert_eq!(found.excerpts[1].agent, "a2");
        assert_eq!(found.excerpts[1].text, "fixed it");
        assert!(super::found(b"not json").is_err());
    }

    #[test]
    fn a_search_waits_for_reefs_backend_and_its_fallback() {
        assert!(
            SEARCH_FIRST >= Duration::from_secs(4),
            "two seconds for the backend and time for the fallback after it"
        );
        assert!(SEARCH_ALL >= SEARCH_FIRST);
    }
}
