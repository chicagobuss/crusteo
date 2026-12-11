//! Find, through the Reef (docs/reef/search.md): `fleet_search` and
//! `fleet_ask` for agents, `burrow search` and `burrow ask` for people.
//! Burrow holds no Reef address or token: it asks over the connection the
//! Reef keeps to it, the one routing uses ([`burrow_protocol::routing::op::FIND`]),
//! and the Reef answers from its search core as it answers `/api/search`
//! and `/api/ask`, deleted agents and limits included, while routing is on.
//!
//! Search is for exact strings, ids and paths, and answers in well under a
//! second; ask is for a question, and can take a minute. An ask the Reef
//! streams comes back as its last whole answer.

use std::sync::Arc;
use std::time::Duration;

use burrow_protocol::routing::{FIND_RESPONSE, code, op};
use serde_json::{Map, Value, json};

use crate::daemon::Daemon;

/// What Find says with no Reef to ask.
pub const NO_REEF: &str = "Find needs Reef; this host isn't connected to one.";

/// How long a search may take: the Reef answers one from its built-in index
/// when a backend is slow, within seconds.
const SEARCH_WITHIN: Duration = Duration::from_secs(30);
/// How long an ask may take: the Reef's own limit is two minutes by default
/// (`ask_timeout_ms`), waiting its turn included.
const ASK_WITHIN: Duration = Duration::from_secs(600);

/// The tools' names.
pub const SEARCH_TOOL: &str = "fleet_search";
pub const ASK_TOOL: &str = "fleet_ask";

/// The kinds of record Find knows (`fleet-event/1`'s).
pub const KINDS: &[&str] = &["prompt", "reply", "tool_call", "todo", "error", "notice"];

/// `search` or `ask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Search,
    Ask,
}

impl Verb {
    pub fn as_str(self) -> &'static str {
        match self {
            Verb::Search => "search",
            Verb::Ask => "ask",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "search" => Some(Verb::Search),
            "ask" => Some(Verb::Ask),
            _ => None,
        }
    }

    fn within(self) -> Duration {
        match self {
            Verb::Search => SEARCH_WITHIN,
            Verb::Ask => ASK_WITHIN,
        }
    }
}

/// The filters a request takes, flat in the tools' arguments and the CLI's
/// flags, and under `filters` in the request Reef reads.
const FILTERS: &[&str] = &["host", "workspace", "label", "kind", "since", "until"];

/// A tool's or the CLI's flat arguments as the request Reef reads
/// (`{q, filters, limit, cursor, backend}`); what is wrong with them, in
/// words the caller can act on. A filter may also come under `filters`.
/// `since` and `until` take a time (`2026-11-15T00:00:00Z`) or how long ago
/// (`90m`, `12h`, `3d`, `2w`).
pub fn request(verb: Verb, args: &Value) -> Result<Value, String> {
    let text = |value: &Value, name: &str| -> Result<Option<String>, String> {
        match value {
            Value::Null => Ok(None),
            Value::String(text) if text.trim().is_empty() => Ok(None),
            Value::String(text) => Ok(Some(text.trim().to_string())),
            _ => Err(format!("{name} must be a string")),
        }
    };
    let q = text(&args["q"], "q")?.ok_or("q is required: what to look for")?;
    let mut filters = Map::new();
    for name in FILTERS {
        let given = match &args[*name] {
            Value::Null => &args["filters"][*name],
            given => given,
        };
        let Some(value) = text(given, name)? else {
            continue;
        };
        let value = match *name {
            "since" | "until" => when(&value).map_err(|why| format!("{name}: {why}"))?,
            "kind" if !KINDS.contains(&value.as_str()) => {
                return Err(format!("kind must be one of {}", KINDS.join(", ")));
            }
            _ => value,
        };
        filters.insert(name.to_string(), value.into());
    }
    let mut body = json!({ "q": q });
    if !filters.is_empty() {
        body["filters"] = Value::Object(filters);
    }
    match &args["limit"] {
        Value::Null => {}
        limit => {
            let limit = (limit.as_u64())
                .filter(|n| (1..=200).contains(n))
                .ok_or("limit must be a whole number from 1 to 200")?;
            body["limit"] = limit.into();
        }
    }
    if verb == Verb::Search
        && let Some(cursor) = text(&args["cursor"], "cursor")?
    {
        body["cursor"] = cursor.into();
    }
    if let Some(backend) = text(&args["backend"], "backend")? {
        body["backend"] = backend.into();
    }
    Ok(body)
}

/// A time as Reef reads it: UTC ISO 8601 (converting any offset), or how
/// long ago as one.
fn when(given: &str) -> Result<String, String> {
    if let Some(ms) = crate::clock::parse_iso_ms(given) {
        if given.ends_with(['Z', 'z']) {
            return Ok(given.to_string());
        }
        let utc = crate::clock::iso_from_ms(ms);
        return (!utc.is_empty())
            .then_some(utc)
            .ok_or_else(|| format!("{given} is out of range"));
    }
    let bad = || {
        format!(
            "must be a time such as 2026-11-15T00:00:00Z, or how long ago such as 3d (got {given:?})"
        )
    };
    let unit = given.chars().last().ok_or_else(bad)?;
    let count: i64 = given[..given.len() - unit.len_utf8()]
        .trim()
        .parse()
        .map_err(|_| bad())?;
    let minutes: i64 = match unit {
        'm' => 1,
        'h' => 60,
        'd' => 24 * 60,
        'w' => 7 * 24 * 60,
        _ => return Err(bad()),
    };
    if count < 0 {
        return Err(bad());
    }
    let ago = count
        .checked_mul(minutes)
        .and_then(|m| m.checked_mul(60_000))
        .and_then(|ms| crate::clock::now_ms().checked_sub(ms))
        .filter(|ms| *ms >= 0)
        .map(crate::clock::iso_from_ms)
        .filter(|s| !s.is_empty());
    ago.ok_or_else(|| {
        format!("{given} is out of range; use a smaller duration or an ISO 8601 time")
    })
}

/// Asks the Reef `verb` with `request` (as [`request`] makes it); Find's
/// response, or why there is none.
pub async fn find(daemon: &Daemon, verb: Verb, request: Value) -> Result<Value, String> {
    if !daemon.router.has_reef() {
        return Err(NO_REEF.into());
    }
    let args = json!({ "verb": verb.as_str(), "request": request });
    match daemon.router.ask_find(op::FIND, args, verb.within()).await {
        Ok(answer) if answer.is_object() => Ok(answer),
        Ok(_) => Err("The Reef's answer to Find was not one.".into()),
        // Routing off has a structured refusal code; runtime refusals stay
        // `Find through Reef`.
        Err(refused) if refused.code == code::OFF => Err(format!(
            "This host's Reef does not offer Find ({}).",
            refused.error
        )),
        Err(refused) if refused.code == code::INVALID => Err(refused.error),
        Err(refused) if !daemon.router.has_reef() => Err(format!("{NO_REEF} ({})", refused.error)),
        Err(refused) => Err(format!("Find through Reef: {}", refused.error)),
    }
}

/// Whether a routing-enabled Reef offers Find.
pub fn offered(daemon: &Daemon) -> bool {
    daemon.router.find_offer().is_some()
}

/// Whether the Reef offers Ask: a backend that answers questions.
pub fn ask_offered(daemon: &Daemon) -> bool {
    daemon
        .router
        .find_offer()
        .is_some_and(|find| find["ask"] == true)
}

/// Runs `fleet_search` or `fleet_ask` with its arguments.
pub async fn tool(daemon: &Daemon, name: &str, args: &Value) -> Result<Value, String> {
    let verb = match name {
        ASK_TOOL => Verb::Ask,
        _ => Verb::Search,
    };
    let request = request(verb, args)?;
    find(daemon, verb, request).await
}

/// The tools Find adds to the agent tools: `fleet_search` always, and
/// `fleet_ask` when the Reef offers Ask.
pub fn tools(ask: bool) -> Vec<Value> {
    let filters = json!({
        "host": {"type": "string", "description": "Only this host's agents, by its name in the fleet."},
        "workspace": {"type": "string", "description": "Only agents in this workspace, by its title or id."},
        "label": {"type": "string", "description": "Only agents with this label."},
        "kind": {"type": "string", "enum": KINDS,
                 "description": "Only records of this kind: a prompt sent, a reply, a tool call, a todo list, an error or a notice."},
        "since": {"type": "string", "description": "Only from this time on: 2026-11-15T00:00:00Z, or how long ago, such as 3d or 12h."},
        "until": {"type": "string", "description": "Only up to this time, written as since is."},
        "backend": {"type": "string", "description": "A search backend of the Reef's by name, or builtin; left out, the Reef's default."},
    });
    let mut search = filters.clone();
    search["q"] = json!({"type": "string", "minLength": 1,
        "description": "What to look for: words that must all appear, the last also as the start of a word."});
    search["limit"] = json!({"type": "integer", "minimum": 1, "maximum": 200,
        "description": "The most hits to return (default 50)."});
    search["cursor"] = json!({"type": "string",
        "description": "next_cursor from the answer before, for the next page."});
    let mut tools = vec![json!({
        "name": SEARCH_TOOL,
        "title": "Search the fleet",
        "description": "Search every host's agent history through Reef: what agents said, the tools they ran and the prompts they were sent, newest first by default. Use it for exact strings, ids and paths (an error message, a commit hash, src/main.rs); for a question in prose use fleet_ask when it is offered. Answers fast. Each hit names its host and agent_id, with the turn and a snippet; note says when the answer is partial.",
        "inputSchema": {"type": "object", "properties": search, "required": ["q"],
                        "additionalProperties": false},
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
    })];
    if ask {
        let mut asked = filters;
        asked["q"] = json!({"type": "string", "minLength": 1,
            "description": "The question, in prose."});
        asked["limit"] = json!({"type": "integer", "minimum": 1, "maximum": 200,
            "description": "The most hits to return with the answer (default 50)."});
        tools.push(json!({
            "name": ASK_TOOL,
            "title": "Ask the fleet",
            "description": "Ask a question about the fleet's agent history through Reef, answered in prose with the agents and hits it rests on. Use it for questions (\"which agent drafted the release checklist, and where did it leave it?\"), not for exact strings, ids or paths: use fleet_search for those. Slow: it can take a minute. Each agent and hit names its host and agent_id; note says when the answer is partial.",
            "inputSchema": {"type": "object", "properties": asked, "required": ["q"],
                            "additionalProperties": false},
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
        }));
    }
    tools
}

/// A client of this Burrow asks Find
/// ([`burrow_protocol::routing::FIND_REQUEST`]).
pub fn for_client(daemon: &Arc<Daemon>, message: &Value, late: &crate::agent_requests::Late) {
    let request_id = message["requestId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let verb = message["verb"].as_str().and_then(Verb::parse);
    let request = message["request"].clone();
    let (daemon, late) = (daemon.clone(), late.clone());
    tokio::spawn(async move {
        let work = async {
            match verb {
                None => Err("verb must be search or ask".to_string()),
                Some(verb) => match self::request(verb, &request) {
                    Ok(request) => find(&daemon, verb, request).await,
                    Err(error) => Err(error),
                },
            }
        };
        let outcome = tokio::select! {
            outcome = work => outcome,
            () = late.closed() => return,
        };
        let payload = match outcome {
            Ok(result) => json!({"requestId": request_id, "ok": true, "result": result}),
            Err(error) => json!({"requestId": request_id, "ok": false, "error": error}),
        };
        let _ = late.send(burrow_protocol::envelope::session(FIND_RESPONSE, payload));
    });
}

/// Find's response as `burrow search` and `burrow ask` print it: the answer,
/// the agents it names, the hits, and the note.
pub fn render(answer: &Value) -> String {
    let mut out = String::new();
    if let Some(text) = answer["answer"].as_str().filter(|t| !t.trim().is_empty()) {
        out.push_str(text.trim_end());
        out.push_str("\n\n");
    }
    let agents = answer["agents"].as_array().filter(|a| !a.is_empty());
    if let Some(agents) = agents {
        out.push_str("Agents:\n");
        for agent in agents {
            let mut line = format!("  {}", whose(agent));
            if let Some(reason) = agent["reason"].as_str().filter(|r| !r.is_empty()) {
                line.push_str(&format!("  {reason}"));
            }
            out.push_str(&line);
            out.push('\n');
        }
        out.push('\n');
    }
    let hits = answer["hits"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if hits.is_empty() {
        out.push_str("No hits.\n");
    } else {
        for hit in hits {
            let at = hit["at"].as_str().unwrap_or_default();
            let at = at.get(..16).unwrap_or(at).replace('T', " ");
            let mut head = format!("{at}  {}", whose(hit));
            if let Some(kind) = hit["kind"].as_str() {
                head.push_str(&format!("  {kind}"));
            }
            if let Some(turn) = hit["turn_id"].as_str() {
                head.push_str(&format!("  turn {turn}"));
            }
            out.push_str(&head);
            out.push('\n');
            if let Some(snippet) = hit["snippet"].as_str() {
                let snippet = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
                out.push_str(&format!("    {snippet}\n"));
            }
        }
    }
    if let Some(cursor) = answer["next_cursor"].as_str() {
        out.push_str(&format!("More: --cursor {cursor}\n"));
    }
    if let Some(note) = answer["note"].as_str().filter(|n| !n.is_empty()) {
        out.push_str(&format!("Note: {note}\n"));
    }
    out
}

/// `host/agent`, with the agent's and workspace's titles when given.
fn whose(item: &Value) -> String {
    let host = item["host"].as_str().unwrap_or("?");
    let agent = item["agent_id"].as_str().unwrap_or("?");
    let short: String = agent.chars().take(8).collect();
    let mut whose = format!("{host}/{short}");
    let title = item["title"].as_str().filter(|t| !t.is_empty());
    let workspace = item["workspace"].as_str().filter(|w| !w.is_empty());
    match (title, workspace) {
        (Some(title), Some(workspace)) => whose.push_str(&format!(" \"{title}\" in {workspace}")),
        (Some(title), None) => whose.push_str(&format!(" \"{title}\"")),
        (None, Some(workspace)) => whose.push_str(&format!(" in {workspace}")),
        (None, None) => {}
    }
    whose
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_arguments_become_reefs_request() {
        let made = request(
            Verb::Search,
            &json!({"q": " permission denied ", "host": "devbox", "kind": "tool_call",
                    "since": "2026-11-15T00:00:00Z", "limit": 20, "cursor": "c2",
                    "backend": "kw", "workspace": ""}),
        )
        .unwrap();
        assert_eq!(
            made,
            json!({"q": "permission denied",
                   "filters": {"host": "devbox", "kind": "tool_call",
                               "since": "2026-11-15T00:00:00Z"},
                   "limit": 20, "cursor": "c2", "backend": "kw"})
        );
        // An ask has one page; filters may come nested.
        let asked = request(
            Verb::Ask,
            &json!({"q": "who drafted it?", "cursor": "c2", "filters": {"label": "billing"}}),
        )
        .unwrap();
        assert_eq!(
            asked,
            json!({"q": "who drafted it?", "filters": {"label": "billing"}})
        );
    }

    #[test]
    fn what_is_wrong_is_said() {
        let wrong = |args: Value| request(Verb::Search, &args).unwrap_err();
        assert!(wrong(json!({})).contains("q is required"));
        assert!(wrong(json!({"q": "  "})).contains("q is required"));
        assert!(wrong(json!({"q": "x", "kind": "thought"})).contains("kind must be one of"));
        assert!(wrong(json!({"q": "x", "limit": 0})).contains("limit"));
        assert!(wrong(json!({"q": "x", "limit": 201})).contains("limit"));
        assert!(wrong(json!({"q": "x", "since": "yesterday"})).contains("since:"));
        assert!(wrong(json!({"q": "x", "since": "9999999d"})).contains("out of range"));
        assert!(wrong(json!({"q": "x", "host": 3})).contains("host must be a string"));
    }

    #[test]
    fn how_long_ago_is_a_time() {
        let ms = |text: &str| crate::clock::parse_iso_ms(&when(text).unwrap()).unwrap();
        let now = crate::clock::now_ms();
        let day = 24 * 60 * 60 * 1000;
        assert!((now - 3 * day - ms("3d")).abs() < 60_000);
        assert!((now - 90 * 60_000 - ms("90m")).abs() < 60_000);
        assert!((now - 14 * day - ms("2w")).abs() < 60_000);
        assert_eq!(
            when("2026-11-15T00:00:00Z").as_deref(),
            Ok("2026-11-15T00:00:00Z")
        );
        // Non-Z offsets are converted to UTC so backends and Reef agree.
        assert_eq!(
            when("2026-11-15T10:00:00-06:00").as_deref(),
            Ok("2026-11-15T16:00:00.000Z")
        );
        assert_eq!(
            when("2026-11-15T10:00:00+02:00").as_deref(),
            Ok("2026-11-15T08:00:00.000Z")
        );
        assert!(when("3y").is_err());
        assert!(when("d").is_err());
        assert!(when("9999999d").unwrap_err().contains("out of range"));
        assert!(when("-5d").is_err());
    }

    #[test]
    fn ask_is_listed_only_when_offered() {
        let names = |tools: Vec<Value>| -> Vec<String> {
            tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(names(tools(false)), [SEARCH_TOOL]);
        assert_eq!(names(tools(true)), [SEARCH_TOOL, ASK_TOOL]);
        for tool in tools(true) {
            let parsed: Result<rmcp::model::Tool, _> = serde_json::from_value(tool);
            assert!(parsed.is_ok(), "{parsed:?}");
        }
    }

    #[test]
    fn an_answer_prints_answer_agents_hits_and_note() {
        let printed = render(&json!({
            "answer": "The checklist was drafted on devbox.",
            "agents": [{"host": "devbox", "agent_id": "59a186c3aa", "reason": "drafted it",
                        "title": "Ship"}],
            "hits": [{"host": "devbox", "agent_id": "59a186c3aa", "kind": "reply",
                      "turn_id": "t-12", "at": "2026-11-22T18:04:12Z",
                      "snippet": "…drafted the\nrelease checklist…", "workspace": "crusteo"}],
            "next_cursor": "c2",
            "note": "kw did not answer in time; showing Reef's built-in index",
        }));
        assert_eq!(
            printed,
            "The checklist was drafted on devbox.\n\n\
             Agents:\n  devbox/59a186c3 \"Ship\"  drafted it\n\n\
             2026-11-22 18:04  devbox/59a186c3 in crusteo  reply  turn t-12\n\
             \x20   …drafted the release checklist…\n\
             More: --cursor c2\n\
             Note: kw did not answer in time; showing Reef's built-in index\n"
        );
        assert_eq!(render(&json!({"hits": []})), "No hits.\n");
    }
}
