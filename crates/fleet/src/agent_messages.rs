//! Messages one agent sends another, and the notices an agent gets about
//! agents it started, with who sent them.
//!
//! Paseo marks such a prompt on its way to the provider and shows a peer's
//! message as a synthetic `agent_message` tool call carrying
//! `agentMessage: {event, sender: {id, serverId?, title?}, text}`
//! (server/agent/agent-messages, protocol/agent-message.ts); from 0.19 a
//! notice is a plain call named for its event (`agent_finished`, …) with
//! its sender on the label, where before it was an `agent_message` call
//! too. Both are read ([`AgentMessage::from_call`]). From 0.19 the
//! mark is a trailing `<paseo-message … length="N"/>` after the text; from
//! 0.12 to 0.18 it was a `<paseo-system …>` envelope around it. Older
//! daemons send no sender: a message arrives as a plain prompt, and
//! 0.10/0.11 hide their notices. A history replayed from the provider keeps
//! the marks, so they are read back here, in either form, as Paseo shows
//! them (`envelope.ts`, `parseAgentMessages`, at v0.19.1).

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentEvent {
    Message,
    Finished,
    Errored,
    PermissionRequired,
    Closed,
}

impl AgentEvent {
    pub fn parse(event: &str) -> Option<Self> {
        Some(match event {
            "message" => Self::Message,
            "finished" => Self::Finished,
            "errored" => Self::Errored,
            "permission-required" => Self::PermissionRequired,
            "closed" => Self::Closed,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Finished => "finished",
            Self::Errored => "errored",
            Self::PermissionRequired => "permission-required",
            Self::Closed => "closed",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentMessage {
    pub event: AgentEvent,
    pub sender_id: String,
    /// The sender's title when it was sent; the fleet may know a newer one.
    pub sender_title: Option<String>,
    pub text: String,
}

impl AgentMessage {
    /// A tool call's `agentMessage`.
    pub fn from_wire(value: &Value) -> Option<Self> {
        let sender = &value["sender"];
        Some(Self {
            event: AgentEvent::parse(value["event"].as_str()?)?,
            sender_id: sender["id"]
                .as_str()
                .filter(|id| !id.is_empty())?
                .to_string(),
            sender_title: sender["title"]
                .as_str()
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_string),
            text: value["text"].as_str().unwrap_or_default().to_string(),
        })
    }

    /// What a timeline tool call stands for: a peer's message, or a notice
    /// in either form, the `agent_message` call with its `agentMessage`
    /// event that Burrow and Paseo wrote before 0.19, or 0.19's own call
    /// named for its event (`agent_finished`, …) with the sender on its
    /// label (`envelope.ts:51-57`, `:328-341` at v0.19.1). The label is the
    /// sender's title, or its id when it has none; it stands for both.
    pub fn from_call(item: &Value) -> Option<Self> {
        if let Some(message) = Self::from_wire(&item["agentMessage"]) {
            return Some(message);
        }
        let event = match item["name"].as_str()? {
            "agent_finished" => AgentEvent::Finished,
            "agent_errored" => AgentEvent::Errored,
            "agent_needs_permission" => AgentEvent::PermissionRequired,
            "agent_closed" => AgentEvent::Closed,
            _ => return None,
        };
        let detail = &item["detail"];
        let label = (detail["label"].as_str())
            .map(str::trim)
            .filter(|label| !label.is_empty())?;
        Some(Self {
            event,
            sender_id: label.to_string(),
            sender_title: Some(label.to_string()),
            text: detail["text"].as_str().unwrap_or_default().to_string(),
        })
    }

    /// A notice about an agent rather than a message from one.
    pub fn is_notice(&self) -> bool {
        self.event != AgentEvent::Message
    }

    /// What the sender last said, from a notice's `<agent-response>`.
    pub fn response(&self) -> Option<&str> {
        let start = self.text.find("<agent-response>\n")? + "<agent-response>\n".len();
        let rest = &self.text[start..];
        let body = rest.split("\n</agent-response>").next().unwrap_or(rest);
        Some(body.trim()).filter(|body| !body.is_empty())
    }
}

/// The prompt a tool call stands for when it is none the agent made: what an
/// agent, a notice, a schedule or a change request put to it. Whose it is,
/// and its text.
pub fn prompt_in_call(item: &Value) -> Option<(&'static str, String)> {
    if let Some(message) = AgentMessage::from_call(item) {
        let from = if message.is_notice() {
            "notice"
        } else {
            "agent"
        };
        return Some((from, message.text));
    }
    // By the id Paseo gives them: an agent's own tool may have the name.
    let call_id = item["callId"].as_str()?;
    let from = if call_id.starts_with("paseo-system:") {
        "schedule"
    } else if call_id.starts_with("paseo-change-request:") {
        "change_request"
    } else {
        return None;
    };
    Some((from, item["detail"]["text"].as_str()?.to_string()))
}

/// What a user message holding one marked message stands for: the tool
/// call Paseo shows for an agent's message or notice, or the plain prompt a
/// human sent, unmarked. None for any other prompt, and for one holding
/// several messages ([`project_user_messages`] reads those).
pub fn project_user_message(item: &Value) -> Option<Value> {
    let mut items = project_user_messages(item)?;
    (items.len() == 1).then(|| items.remove(0))
}

/// What a user message made entirely of marked messages stands for, one
/// item per message, in order (Paseo's `projectAgentMessages`): a batch of
/// several prompts reaches the provider as one. None for any other prompt;
/// prose around the marks stays the user's text.
pub fn project_user_messages(item: &Value) -> Option<Vec<Value>> {
    let text = item["text"].as_str()?;
    if let Some(messages) = parse_marked(text).or_else(|| parse_envelopes(text)) {
        return Some(messages.iter().map(|m| m.project(item)).collect());
    }
    // Before 0.11.1 a notice was untagged, and the daemon hid it.
    let message = parse_legacy_notice(text)?;
    let id = item["messageId"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("{:016x}", content_hash(text)));
    Some(vec![tool_item(&id, &message, None)])
}

/// The tool call Paseo 0.19.1 projects an agent's message or notice as
/// (`projectAgentMessage`, `envelope.ts:301-363`): a peer's message is an
/// `agent_message` call with its `agentMessage`; a notice is a plain call
/// named for its event, the sender's title (or id) on its label.
fn tool_item(id: &str, message: &AgentMessage, server_id: Option<&str>) -> Value {
    let call_id = format!("paseo-agent-message:{id}");
    let notice = match message.event {
        AgentEvent::Message => None,
        AgentEvent::Finished => Some("agent_finished"),
        AgentEvent::Errored => Some("agent_errored"),
        AgentEvent::PermissionRequired => Some("agent_needs_permission"),
        AgentEvent::Closed => Some("agent_closed"),
    };
    if let Some(name) = notice {
        let label = (message.sender_title.as_deref()).unwrap_or(&message.sender_id);
        return json!({
            "type": "tool_call",
            "callId": call_id,
            "name": name,
            "status": "completed",
            "error": null,
            "detail": { "type": "plain_text", "label": label, "text": message.text, "icon": "bot" },
        });
    }
    let mut sender = json!({ "id": message.sender_id });
    if let Some(server_id) = server_id {
        sender["serverId"] = json!(server_id);
    }
    if let Some(title) = &message.sender_title {
        sender["title"] = json!(title);
    }
    json!({
        "type": "tool_call",
        "callId": call_id,
        "name": "agent_message",
        "status": "completed",
        "error": null,
        "detail": { "type": "plain_text", "text": message.text, "icon": "bot" },
        "agentMessage": { "event": message.event.as_str(), "sender": sender, "text": message.text },
    })
}

/// One marked message: who it is from, its id, and its text.
struct Marked {
    id: String,
    source: Source,
    text: String,
}

enum Source {
    /// A human's prompt that was marked to keep its own row (or because it
    /// held marker syntax).
    Person,
    Agent {
        message: AgentMessage,
        server_id: Option<String>,
    },
    /// A schedule's firing (0.19's `kind="schedule"`).
    Schedule,
    ChangeRequest {
        url: String,
    },
}

impl Marked {
    /// The item Paseo's `projectAgentMessage` makes of it.
    fn project(&self, item: &Value) -> Value {
        let id = &self.id;
        match &self.source {
            Source::Person => {
                let mut item = item.clone();
                item["text"] = json!(self.text);
                item["clientMessageId"] = json!(id);
                item
            }
            Source::Agent { message, server_id } => tool_item(id, message, server_id.as_deref()),
            Source::Schedule => json!({
                "type": "tool_call",
                "callId": format!("paseo-system:{id}"),
                "name": "heartbeat",
                "status": "completed",
                "error": null,
                "detail": { "type": "plain_text", "text": self.text, "icon": "sparkles" },
            }),
            Source::ChangeRequest { url } => json!({
                "type": "tool_call",
                "callId": format!("paseo-change-request:{id}"),
                "name": "change_request_update",
                "status": "completed",
                "error": null,
                "detail": { "type": "plain_text", "label": url, "text": self.text },
            }),
        }
    }
}

type Attributes<'a> = Vec<(&'a str, String)>;

/// ` name="value"` pairs, at least one, each after whitespace, names in
/// `[a-z-]`, values unescaped and free of `"`, `<` and `>`, none twice
/// (Paseo's marker and envelope patterns with `parseAttributes`). None for
/// anything else.
fn parse_attributes(mut head: &str) -> Option<Attributes<'_>> {
    let mut attributes: Attributes = Vec::new();
    while !head.is_empty() {
        let trimmed = head.trim_start();
        if trimmed.len() == head.len() {
            return None;
        }
        let (name, after) = trimmed.split_once("=\"")?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
            return None;
        }
        let (value, after) = after.split_once('"')?;
        if attributes.iter().any(|(seen, _)| *seen == name) {
            return None;
        }
        attributes.push((name, unescape(value)?));
        head = after;
    }
    (!attributes.is_empty()).then_some(attributes)
}

fn get<'a>(attributes: &'a Attributes, key: &str) -> Option<&'a str> {
    (attributes.iter())
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.as_str())
}

/// The message `attributes` describe, with `text` (Paseo's `toMessage`).
fn to_message(attributes: &Attributes, text: String) -> Option<Marked> {
    let id = get(attributes, "message-id").filter(|id| !id.is_empty())?;
    let present = |key: &str| get(attributes, key).filter(|value| !value.is_empty());
    let source = match get(attributes, "kind")? {
        "user-message" => {
            if get(attributes, "source-agent-id").is_some() || get(attributes, "event").is_some() {
                return None;
            }
            Source::Person
        }
        "schedule" => Source::Schedule,
        "change-request-update" => {
            let url = get(attributes, "source-url")?;
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return None;
            }
            Source::ChangeRequest {
                url: url.to_string(),
            }
        }
        kind @ ("agent-message" | "agent-notification") => {
            let event = match kind {
                "agent-message" => AgentEvent::Message,
                _ => AgentEvent::parse(get(attributes, "event")?)
                    .filter(|event| *event != AgentEvent::Message)?,
            };
            // Paseo's schema refuses an empty title or server id outright.
            let optional = |key: &str| match get(attributes, key) {
                Some("") => Err(()),
                other => Ok(other.map(str::to_string)),
            };
            Source::Agent {
                message: AgentMessage {
                    event,
                    sender_id: present("source-agent-id")?.to_string(),
                    sender_title: optional("source-agent-title").ok()?,
                    text: text.clone(),
                },
                server_id: optional("source-server-id").ok()?,
            }
        }
        _ => return None,
    };
    Some(Marked {
        id: id.to_string(),
        source,
        text,
    })
}

/// Paseo 0.19's form: each message is its text, a blank line, and
/// `<paseo-message … length="N"/>`, `N` counting the text in UTF-16 units.
/// Read from the end, each marker claiming the `N` units before it; the
/// messages of a batch are joined by newlines (`parseMarkedMessages`,
/// `envelope.ts:159-182` at v0.19.1). None unless the whole text is such
/// messages.
fn parse_marked(text: &str) -> Option<Vec<Marked>> {
    const MARKER_START: &str = "\n\n<paseo-message ";
    let mut messages = Vec::new();
    let mut rest = text.trim_end_matches('\n');
    while !rest.is_empty() {
        let start = rest.rfind(MARKER_START)?;
        let marker = rest[start + 2..]
            .strip_prefix("<paseo-message")?
            .strip_suffix("/>")?;
        let attributes = parse_attributes(marker)?;
        let length = get(&attributes, "length")?;
        if length.is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let body_start = utf16_back(&rest[..start], length.parse().ok()?)?;
        let message = to_message(&attributes, rest[body_start..start].to_string())?;
        messages.push(message);
        rest = &rest[..body_start];
        // Providers replay the text blocks of a batch with one or two
        // newlines between them.
        let previous = rest.trim_end_matches('\n');
        if previous.len() == rest.len() && !rest.is_empty() {
            return None;
        }
        rest = previous;
    }
    messages.reverse();
    (!messages.is_empty()).then_some(messages)
}

/// The byte offset in `text` that leaves `units` UTF-16 units after it, if
/// one falls on a character's edge.
fn utf16_back(text: &str, units: usize) -> Option<usize> {
    let mut left = units;
    let mut at = text.len();
    for (index, c) in text.char_indices().rev() {
        if left == 0 {
            break;
        }
        left = left.checked_sub(c.len_utf16())?;
        at = index;
    }
    (left == 0).then_some(at)
}

/// The form of Paseo 0.12 to 0.18, which Paseo 0.19 still reads from old
/// transcripts (`COMPAT(leadingPaseoSystemEnvelope)`, `envelope.ts:184-214`
/// at v0.19.1): one or more
/// `<paseo-system version="1" kind=… message-id=…>\n{body}\n</paseo-system>`,
/// the body escaped, joined by newlines. A bare `<paseo-system>` (a
/// schedule's firing then) is no message the fleet shows.
fn parse_envelopes(text: &str) -> Option<Vec<Marked>> {
    let mut messages = Vec::new();
    let mut rest = text;
    loop {
        let end = rest.find("</paseo-system>")? + "</paseo-system>".len();
        messages.push(parse_envelope(&rest[..end])?);
        let after = &rest[end..];
        if after.is_empty() {
            return Some(messages);
        }
        let next = after.trim_start_matches('\n');
        if next.len() == after.len() || !next.starts_with("<paseo-system ") {
            return None;
        }
        rest = next;
    }
}

/// One envelope, as strictly as Paseo's own `parseLegacyEnvelope` reads it.
fn parse_envelope(text: &str) -> Option<Marked> {
    let rest = text.strip_prefix("<paseo-system")?;
    let (head, rest) = rest.split_once(">\n")?;
    let body = rest.strip_suffix("\n</paseo-system>")?;
    let mut attributes = parse_attributes(head)?;
    if get(&attributes, "version") != Some("1") {
        return None;
    }
    // #10864 sent a child's interim "ended its turn" notice with the
    // neutral "message" event, which clients showed as a message from it.
    if get(&attributes, "kind") == Some("agent-notification")
        && get(&attributes, "event") == Some("message")
        && let Some(kind) = attributes.iter_mut().find(|(name, _)| *name == "kind")
    {
        kind.1 = "agent-message".into();
    }
    to_message(&attributes, unescape(body)?)
}

/// XML entities back to text; None for a raw `<`, `>` or a stray `&`,
/// which an envelope never holds.
fn unescape(value: &str) -> Option<String> {
    if value.contains(['<', '>']) {
        return None;
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let (entity, len) = [
            ("&amp;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
            ("&quot;", '"'),
            ("&apos;", '\''),
        ]
        .into_iter()
        .find_map(|(name, ch)| rest.starts_with(name).then_some((ch, name.len())))?;
        out.push(entity);
        rest = &rest[len..];
    }
    out.push_str(rest);
    Some(out)
}

/// `<paseo-system>\nAgent {id} ({title}) {reason}.\n…\n</paseo-system>`: the
/// untagged notice of 0.10 and 0.11.0. Other untagged envelopes, such as a
/// schedule firing, are not an agent's.
fn parse_legacy_notice(text: &str) -> Option<AgentMessage> {
    let body = text
        .strip_prefix("<paseo-system>\n")?
        .strip_suffix("\n</paseo-system>")?;
    let line = body.lines().next()?.strip_prefix("Agent ")?;
    let (id, rest) = line.split_once(" (")?;
    let (event, title) = [
        (") finished.", AgentEvent::Finished),
        (") errored.", AgentEvent::Errored),
        (") needs permission.", AgentEvent::PermissionRequired),
        (") was closed.", AgentEvent::Closed),
        (") was canceled.", AgentEvent::Errored),
    ]
    .into_iter()
    .find_map(|(suffix, event)| rest.strip_suffix(suffix).map(|title| (event, title)))?;
    if id.is_empty() || id.contains(char::is_whitespace) {
        return None;
    }
    Some(AgentMessage {
        event,
        sender_id: id.to_string(),
        sender_title: Some(title.trim().to_string()).filter(|t| !t.is_empty()),
        text: body.to_string(),
    })
}

fn content_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_wire_sender() {
        let message = AgentMessage::from_wire(&json!({
            "event": "finished", "sender": {"id": "agt_1", "title": "  Check totals "},
            "text": "Agent agt_1 (Check totals) finished.\n\n<agent-response>\nAll match.\nTwo fixes.\n</agent-response>"
        }))
        .unwrap();
        assert_eq!(message.event, AgentEvent::Finished);
        assert_eq!(message.sender_title.as_deref(), Some("Check totals"));
        assert!(message.is_notice());
        assert_eq!(message.response(), Some("All match.\nTwo fixes."));
        assert!(
            AgentMessage::from_wire(&json!({"event": "message", "sender": {}, "text": ""}))
                .is_none()
        );
        assert!(
            AgentMessage::from_wire(&json!({"event": "shouted", "sender": {"id": "a"}})).is_none()
        );
    }

    #[test]
    fn envelopes_become_what_paseo_shows() {
        let tagged = json!({"type": "user_message", "messageId": "u1", "text":
            "<paseo-system version=\"1\" kind=\"agent-message\" source-agent-id=\"agt_9\" message-id=\"m1\" source-agent-title=\"Plan &amp; review\">\nUse &lt;b&gt; tags\n</paseo-system>"});
        let tool = project_user_message(&tagged).unwrap();
        assert_eq!(tool["type"], "tool_call");
        assert_eq!(tool["callId"], "paseo-agent-message:m1");
        assert_eq!(
            tool["agentMessage"],
            json!({"event": "message", "sender": {"id": "agt_9", "title": "Plan & review"}, "text": "Use <b> tags"})
        );

        let notice = json!({"type": "user_message", "text":
            "<paseo-system version=\"1\" kind=\"agent-notification\" source-agent-id=\"agt_9\" message-id=\"m2\" event=\"permission-required\">\nAgent agt_9 (x) needs permission.\n</paseo-system>"});
        assert_eq!(
            project_user_message(&notice).unwrap()["name"],
            "agent_needs_permission"
        );

        // A human's prompt that was quoted on its way in comes back as typed.
        let human = json!({"type": "user_message", "text":
            "<paseo-system version=\"1\" kind=\"user-message\" message-id=\"c1\">\n&lt;paseo-system&gt; is a tag\n</paseo-system>"});
        let user = project_user_message(&human).unwrap();
        assert_eq!(user["type"], "user_message");
        assert_eq!(user["text"], "<paseo-system> is a tag");
        assert_eq!(user["clientMessageId"], "c1");
    }

    #[test]
    fn anything_else_stays_a_prompt() {
        for text in [
            "Review the parser change",
            // A raw `<` cannot be in an envelope's body.
            "<paseo-system version=\"1\" kind=\"agent-message\" source-agent-id=\"a\" message-id=\"m\">\n1 < 2\n</paseo-system>",
            "<paseo-system version=\"2\" kind=\"agent-message\" source-agent-id=\"a\" message-id=\"m\">\nhi\n</paseo-system>",
            "<paseo-system version=\"1\" kind=\"agent-message\" message-id=\"m\">\nno sender\n</paseo-system>",
            "<paseo-system version=\"1\" version=\"1\" kind=\"user-message\" message-id=\"m\">\ntwice\n</paseo-system>",
            // A schedule firing is no agent's notice.
            "<paseo-system>\nScheduled run \"nightly\" fired.\n</paseo-system>",
        ] {
            assert_eq!(
                project_user_message(&json!({"type": "user_message", "text": text})),
                None,
                "{text}"
            );
        }
    }

    /// Paseo 0.19.1's `formatAgentMessage` output, as `envelope.test.ts`
    /// reads it back: the text is raw, the marker's attributes escaped.
    #[test]
    fn trailing_markers_become_what_paseo_shows() {
        let marked = json!({"type": "user_message", "messageId": "u1", "text":
            "Use <b> tags \u{1F600}\n\n<paseo-message kind=\"agent-message\" message-id=\"m1\" \
             source-agent-id=\"agt_9\" source-server-id=\"srv\" \
             source-agent-title=\"Plan &amp; review\" length=\"15\"/>"});
        let tool = project_user_message(&marked).unwrap();
        assert_eq!(tool["callId"], "paseo-agent-message:m1");
        assert_eq!(tool["name"], "agent_message");
        assert_eq!(
            tool["agentMessage"],
            json!({"event": "message", "text": "Use <b> tags \u{1F600}",
                   "sender": {"id": "agt_9", "serverId": "srv", "title": "Plan & review"}})
        );

        let notice = json!({"type": "user_message", "text":
            "Agent w1 (x) finished.\n\n<paseo-message kind=\"agent-notification\" \
             message-id=\"n1\" source-agent-id=\"w1\" event=\"finished\" length=\"22\"/>\n"});
        let tool = project_user_message(&notice).unwrap();
        // Grok's M4 review, finding 2: Paseo 0.19.1's notice row.
        assert_eq!(
            tool,
            json!({"type": "tool_call", "callId": "paseo-agent-message:n1",
                   "name": "agent_finished", "status": "completed", "error": null,
                   "detail": {"type": "plain_text", "label": "w1",
                              "text": "Agent w1 (x) finished.", "icon": "bot"}})
        );
        let read = AgentMessage::from_call(&tool).unwrap();
        assert_eq!(read.event, AgentEvent::Finished);
        assert_eq!(read.sender_title.as_deref(), Some("w1"));
        assert_eq!(read.text, "Agent w1 (x) finished.");

        let human = json!({"type": "user_message", "messageId": "u3", "text":
            "<paseo-system> is a tag\n\n<paseo-message kind=\"user-message\" \
             message-id=\"c1\" length=\"23\"/>"});
        let user = project_user_message(&human).unwrap();
        assert_eq!(user["type"], "user_message");
        assert_eq!(user["text"], "<paseo-system> is a tag");
        assert_eq!(user["clientMessageId"], "c1");
        assert_eq!(user["messageId"], "u3");

        let schedule = json!({"type": "user_message", "text":
            "Schedule fired.\n\n<paseo-message kind=\"schedule\" message-id=\"r1\" length=\"15\"/>"});
        let tool = project_user_message(&schedule).unwrap();
        assert_eq!(tool["callId"], "paseo-system:r1");
        assert_eq!(tool["name"], "heartbeat");
        assert_eq!(tool["detail"]["text"], "Schedule fired.");

        let change = json!({"type": "user_message", "text":
            "CI passed\n\n<paseo-message kind=\"change-request-update\" message-id=\"c9\" \
             source-url=\"https://example.com/pr/1\" length=\"9\"/>"});
        let tool = project_user_message(&change).unwrap();
        assert_eq!(tool["callId"], "paseo-change-request:c9");
        assert_eq!(tool["detail"]["label"], "https://example.com/pr/1");
    }

    /// A batch reaches the provider as one prompt: each of its messages is
    /// its own item, in order.
    #[test]
    fn a_batch_of_marked_messages_is_one_item_each() {
        let batch = json!({"type": "user_message", "text":
            "first\n\n<paseo-message kind=\"agent-message\" message-id=\"m1\" \
             source-agent-id=\"a\" length=\"5\"/>\n\
             two\nlines\n\n<paseo-message kind=\"user-message\" message-id=\"p1\" length=\"9\"/>"});
        let items = project_user_messages(&batch).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["callId"], "paseo-agent-message:m1");
        assert_eq!(items[0]["agentMessage"]["text"], "first");
        assert_eq!(items[1]["type"], "user_message");
        assert_eq!(items[1]["text"], "two\nlines");
        assert_eq!(
            project_user_message(&batch),
            None,
            "one item stands for one message"
        );
    }

    #[test]
    fn text_that_is_not_all_marked_messages_stays_a_prompt() {
        let marker = "<paseo-message kind=\"agent-message\" message-id=\"m\" \
                      source-agent-id=\"a\" length=\"2\"/>";
        for text in [
            // Prose before the message.
            format!("intro hi\n\n{marker}"),
            // A length past the start.
            "hi\n\n<paseo-message kind=\"agent-message\" message-id=\"m\" \
             source-agent-id=\"a\" length=\"9\"/>"
                .to_string(),
            // Not a number.
            "hi\n\n<paseo-message kind=\"agent-message\" message-id=\"m\" \
             source-agent-id=\"a\" length=\"two\"/>"
                .to_string(),
            // Text after the marker.
            format!("hi\n\n{marker} and more"),
            // A marker inside a person's prose, not after a blank line.
            format!("hi {marker}"),
            // A length that splits a character.
            "\u{1F600}\n\n<paseo-message kind=\"agent-message\" message-id=\"m\" \
             source-agent-id=\"a\" length=\"1\"/>"
                .to_string(),
            // An empty title is refused, as Paseo's schema refuses it.
            "hi\n\n<paseo-message kind=\"agent-message\" message-id=\"m\" \
             source-agent-id=\"a\" source-agent-title=\"\" length=\"2\"/>"
                .to_string(),
            // A person's marker naming a sender.
            "hi\n\n<paseo-message kind=\"user-message\" message-id=\"m\" \
             source-agent-id=\"a\" length=\"2\"/>"
                .to_string(),
        ] {
            assert_eq!(
                project_user_messages(&json!({"type": "user_message", "text": text})),
                None,
                "{text}"
            );
        }
    }

    /// Paseo 0.19.1 still reads the envelopes of 0.12 to 0.18 from old
    /// transcripts, several in a row included.
    #[test]
    fn older_envelopes_are_still_read() {
        let pair = json!({"type": "user_message", "text":
            "<paseo-system version=\"1\" kind=\"agent-message\" source-agent-id=\"a\" message-id=\"m1\">\nfirst\n</paseo-system>\n\n\
             <paseo-system version=\"1\" kind=\"user-message\" message-id=\"p1\">\nsecond &amp; last\n</paseo-system>"});
        let items = project_user_messages(&pair).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["agentMessage"]["text"], "first");
        assert_eq!(items[1]["text"], "second & last");

        // #10864: an interim notice sent with the "message" event.
        let interim = json!({"type": "user_message", "text":
            "<paseo-system version=\"1\" kind=\"agent-notification\" source-agent-id=\"w\" message-id=\"n\" event=\"message\">\nended its turn\n</paseo-system>"});
        let tool = project_user_message(&interim).unwrap();
        assert_eq!(tool["agentMessage"]["event"], "message");
    }

    #[test]
    fn untagged_notices_of_older_daemons_are_read() {
        let item = json!({"type": "user_message", "messageId": "u7", "text":
            "<paseo-system>\nAgent agt_3 (Fix (flaky) tests) was canceled.\n</paseo-system>"});
        let tool = project_user_message(&item).unwrap();
        assert_eq!(tool["callId"], "paseo-agent-message:u7");
        assert_eq!(tool["name"], "agent_errored");
        assert_eq!(tool["detail"]["label"], "Fix (flaky) tests");
    }

    /// Both forms of a notice row: the `agent_message` call with its event
    /// that Burrow and Paseo wrote before 0.19, and 0.19's call named for
    /// the event, its sender on the label.
    #[test]
    fn a_notice_row_is_read_in_either_form() {
        let old = json!({"type": "tool_call", "name": "agent_message",
            "agentMessage": {"event": "closed", "sender": {"id": "c1", "title": "Child"},
                             "text": "gone"}});
        let new = json!({"type": "tool_call", "name": "agent_closed",
            "detail": {"type": "plain_text", "label": "Child", "text": "gone", "icon": "bot"}});
        for row in [old, new] {
            let read = AgentMessage::from_call(&row).unwrap();
            assert_eq!(read.event, AgentEvent::Closed, "{row}");
            assert_eq!(read.sender_title.as_deref(), Some("Child"), "{row}");
            assert_eq!(read.text, "gone", "{row}");
        }
        let other = json!({"type": "tool_call", "name": "Bash", "detail": {"label": "ls"}});
        assert_eq!(AgentMessage::from_call(&other), None);
    }
}
