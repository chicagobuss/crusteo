//! What a prompt is made of: the text its provider gets, followed by Paseo's
//! `<paseo-message …/>` marker where it is not its user's (Paseo 0.19.1's
//! `agent-messages/envelope.ts`, `formatAgentMessage`), the item its
//! timeline gets, and how the prompts of one batch become one provider
//! prompt.
//!
//! The marker follows the text, so the prompt's first character stays the
//! sender's (a provider reads a slash command there), and the text is not
//! escaped: the marker's `length` (in UTF-16 units, as JavaScript counts)
//! says how much of what precedes it is the message. Before 0.19 the text
//! went inside a leading `<paseo-system>` envelope; Paseo still reads that
//! form back from old transcripts, and so does the fleet.

use burrow_provider::Image;
use serde_json::{Value, json};

use super::inbox::{Prompt, Sender};
use crate::daemon::Daemon;

/// The id an outside sender's messages carry: no agent has it, so nothing
/// is ever told about the turn it starts.
pub const OUTSIDE_PREFIX: &str = "external:";

/// A prompt's content, ready to start a turn or join one. The inbox only
/// carries it.
#[derive(Clone, Debug)]
pub(super) struct Body {
    /// What the provider gets when the prompt goes alone
    /// (`prepareAgentMessage`).
    pub(super) prompt: String,
    /// What it gets when the prompt shares a provider prompt with others,
    /// where that differs: a person's text with a marker of its own
    /// (`envelopeMessage`). Under Paseo 0.19.1 a person's direct prompt
    /// runs alone, but a person's queued prompts still share a batch
    /// (`delivery.ts:299-309`, `envelopeEntry`, `formatBatch`).
    pub(super) shared: Option<String>,
    /// What the timeline gets.
    pub(super) user_message: Value,
    pub(super) images: Vec<Image>,
    /// The images as kept in `<home>/attachments`, `[{path, mimeType}]`:
    /// what the agent's saved queue names them by.
    pub(super) kept: Vec<Value>,
    /// As sent, to name an unnamed agent by.
    pub(super) text: String,
    /// Whether it may name the agent (a user's or agent's prompt may; a
    /// schedule's prompt or a notice does not).
    pub(super) names: bool,
    /// When the inbox took it (the saved queue's `enqueuedAt`).
    pub(super) enqueued_at: String,
    /// What its send carried, as one number: a retry of the send under its
    /// message id, after a restart too, is told from another send reusing
    /// the id (the saved queue's `fingerprint`).
    pub(super) fingerprint: u64,
    /// The host of the agent that sent it, when not this one
    /// (`sourceAgentServerId`).
    pub(super) server_id: Option<String>,
    /// The agent's last timeline row when a Stop handed it back after an
    /// attempt that wrote its row: rows of it up to there are that
    /// attempt's (the saved queue's `attemptedUpto`).
    pub(super) attempted_upto: Option<u64>,
}

impl Body {
    /// The body of the prompt `message_id`, with `text` as sent by `from`;
    /// an agent's from the host `server`, when it is not this one.
    pub(super) fn new(
        daemon: &Daemon,
        from: &Sender,
        server: Option<&str>,
        message_id: &str,
        text: &str,
    ) -> Body {
        // A notice about an agent on another host names that host, and is
        // not titled after an agent of this one with the same id (Codex's
        // M6 review 30). A notice names its child's host and title as
        // Paseo's do, this host's too (`finish-subscriptions/index.ts:
        // 333-339`; Codex's M6b review 30).
        let own = daemon.config.server_id.as_str();
        let server = match from {
            Sender::Agent(_) => server,
            Sender::Notice { .. } => server.or(Some(own)),
            _ => None,
        };
        let (prompt, user_message) = match from {
            Sender::Agent(sender) => {
                let title = server.is_none().then(|| title_of(daemon, sender)).flatten();
                envelope(sender, server, title, message_id, text, None)
            }
            Sender::Outside(name) => envelope(
                &format!("{OUTSIDE_PREFIX}{name}"),
                None,
                Some(name.to_string()),
                message_id,
                text,
                None,
            ),
            Sender::Notice {
                child,
                event,
                title,
            } => {
                let title = (title.clone())
                    .map(|title| title.trim().to_string())
                    .filter(|title| !title.is_empty());
                envelope(child, server, title, message_id, text, Some(event))
            }
            Sender::System => from_system(message_id, text),
            // A person's text goes as typed, unless it holds marker syntax
            // (`prepareAgentMessage`, `envelope.ts:232-251` at v0.19.1).
            Sender::Person => (
                if reserved(text) {
                    from_person(message_id, text)
                } else {
                    text.to_string()
                },
                json!({"type": "user_message", "text": text,
                       "messageId": message_id, "clientMessageId": message_id}),
            ),
        };
        Body {
            prompt,
            // Sharing a prompt with other messages, a person's text needs
            // its own marker to stay a separate row with its own identity
            // (`delivery.ts:299-309` at v0.19.1).
            shared: matches!(from, Sender::Person).then(|| from_person(message_id, text)),
            user_message,
            images: Vec::new(),
            kept: Vec::new(),
            text: text.to_string(),
            names: matches!(from, Sender::Person | Sender::Agent(_) | Sender::Outside(_)),
            enqueued_at: crate::clock::now_iso(),
            fingerprint: 0,
            server_id: server.map(str::to_string),
            attempted_upto: None,
        }
    }

    /// Its images, kept as `kept` (`[{path, mimeType}]`): a person's are
    /// shown in its timeline row, as Burrow keeps them for every client.
    pub(super) fn with_images(
        mut self,
        from: &Sender,
        images: Vec<Image>,
        kept: Vec<Value>,
    ) -> Body {
        self.images = images;
        if !kept.is_empty() && matches!(from, Sender::Person) {
            self.user_message["images"] = kept.clone().into();
        }
        self.kept = kept;
        self
    }
}

/// One provider prompt of `prompts`, in order: a prompt alone goes as it
/// is; several are joined, each with its marker, as Paseo's `formatBatch`
/// and `combine` (`delivery.ts:291-310` at v0.19.1), with every prompt's
/// images after the text.
pub(super) fn combine(prompts: &[Prompt<Body>]) -> (String, Vec<Image>) {
    let images = (prompts.iter())
        .flat_map(|prompt| prompt.body.images.iter().cloned())
        .collect();
    let text = match prompts {
        [alone] => alone.body.prompt.clone(),
        several => {
            let parts: Vec<&str> = (several.iter())
                .map(|prompt| (prompt.body.shared.as_deref()).unwrap_or(&prompt.body.prompt))
                .collect();
            parts.join("\n\n")
        }
    };
    (text, images)
}

/// The title of this host's agent `agent`, if it has one. A sender on
/// another host is not looked up: an agent of this host may go by its id
/// (`session.ts:10220-10226` at v0.19.1).
fn title_of(daemon: &Daemon, agent: &str) -> Option<String> {
    let title = daemon.read(|store| store.find_agent(agent)?.title.clone());
    (title.map(|title| title.trim().to_string())).filter(|title| !title.is_empty())
}

/// A prompt another agent sent: the provider gets it with a marker naming
/// the sender, so the agent knows it is not from its user, and the timeline
/// has it as an `agent_message` call from the sender, which clients show as
/// "From ...". With an `event`, it is a notice about the sender
/// (`agent-notification`), shown as "worker finished". Returns the
/// provider's text and the timeline item, for sender id `sender` on the
/// host `server` (none: this one) going by `title`.
fn envelope(
    sender: &str,
    server: Option<&str>,
    title: Option<String>,
    message_id: &str,
    text: &str,
    event: Option<&str>,
) -> (String, Value) {
    let kind = match event {
        Some(_) => "agent-notification",
        None => "agent-message",
    };
    let mut attributes = vec![("source-agent-id", sender)];
    if let Some(server) = server {
        attributes.push(("source-server-id", server));
    }
    if let Some(title) = &title {
        attributes.push(("source-agent-title", title));
    }
    if let Some(event) = event {
        attributes.push(("event", event));
    }
    let marked = mark(kind, message_id, &attributes, text);
    let call_id = format!("paseo-agent-message:{message_id}");
    // A notice is a plain tool call named for its event, the sender on its
    // label, as Paseo 0.19.1 projects one (`envelope.ts:51-57`, `:328-341`);
    // only a peer's message carries `agentMessage`, for the "Sent by"
    // bubble (`:342-361`).
    if let Some(event) = event {
        let label = title.unwrap_or_else(|| sender.to_string());
        let item = json!({
            "type": "tool_call",
            "callId": call_id,
            "name": notice_tool(event),
            "status": "completed",
            "error": null,
            "detail": { "type": "plain_text", "label": label, "text": text, "icon": "bot" },
        });
        return (marked, item);
    }
    let mut from = json!({ "id": sender });
    if let Some(server) = server {
        from["serverId"] = server.into();
    }
    if let Some(title) = title {
        from["title"] = title.into();
    }
    let item = json!({
        "type": "tool_call",
        "callId": call_id,
        "agentMessage": { "event": "message", "sender": from, "text": text },
        "name": "agent_message",
        "status": "completed",
        "error": null,
        "detail": { "type": "plain_text", "text": text, "icon": "bot" },
    });
    (marked, item)
}

/// The tool a notice of `event` is recorded as (`NOTIFICATION_TOOL_NAMES`,
/// `envelope.ts:51-57` at v0.19.1).
fn notice_tool(event: &str) -> &'static str {
    match event {
        "finished" => "agent_finished",
        "permission-required" => "agent_needs_permission",
        "closed" => "agent_closed",
        _ => "agent_errored",
    }
}

/// A person's text with the marker it gets when it shares a provider prompt
/// or holds marker syntax (Paseo's `formatAgentMessage` with no source:
/// `kind="user-message"`).
fn from_person(message_id: &str, text: &str) -> String {
    mark("user-message", message_id, &[], text)
}

/// A daemon's own prompt (a schedule's firing), marked as Paseo's
/// `formatSystemNotificationPrompt` marks one (`kind="schedule"`), and its
/// timeline item, a `heartbeat` call named by the marker's message id, as
/// Paseo's `projectAgentMessage` makes it (`envelope.ts:310-318` at
/// v0.19.1; before 0.19 the call was named by the envelope's hash). The
/// item also carries the prompt's `messageId`, so a restart finds whether
/// it was sent.
fn from_system(message_id: &str, body: &str) -> (String, Value) {
    let marked = mark("schedule", message_id, &[], body);
    let item = json!({
        "type": "tool_call",
        "callId": format!("paseo-system:{message_id}"),
        "messageId": message_id,
        "name": "heartbeat",
        "status": "completed",
        "error": null,
        "detail": { "type": "plain_text", "text": body, "icon": "sparkles" },
    });
    (marked, item)
}

/// `text` followed by its `<paseo-message …/>` marker, as Paseo's
/// `formatAgentMessage` writes it (`envelope.ts:104-129` at v0.19.1):
/// `kind`, `message-id`, then `attributes` (in Paseo's order), then
/// `length`. Leading whitespace is dropped, because providers trim a prompt
/// they replay, which would leave the body short of `length`.
fn mark(kind: &str, message_id: &str, attributes: &[(&str, &str)], text: &str) -> String {
    let text = text.trim_start_matches(js_space);
    let length = text.encode_utf16().count().to_string();
    let mut marker = String::new();
    let all = [("kind", kind), ("message-id", message_id)]
        .into_iter()
        .chain(attributes.iter().copied())
        .chain([("length", length.as_str())]);
    for (name, value) in all {
        marker.push_str(&format!(" {name}=\"{}\"", escape_xml(value)));
    }
    format!("{text}\n\n<paseo-message{marker}/>")
}

/// Whitespace as JavaScript's `trimStart` takes it: Unicode's, less U+0085,
/// plus the byte order mark.
fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

/// Whether a person's text holds marker syntax, Paseo's `RESERVED_SYNTAX`
/// (`/<paseo-(?:message|system)\b/`, `envelope.ts:67` at v0.19.1): such a
/// prompt gets a marker of its own, so it replays as the person's text.
fn reserved(text: &str) -> bool {
    ["<paseo-message", "<paseo-system"].iter().any(|tag| {
        text.match_indices(tag).any(|(at, _)| {
            let next = text[at + tag.len()..].chars().next();
            !next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// As Paseo escapes a marker's attributes.
fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(id: &str, from: Sender, prompt: &str, shared: Option<&str>) -> Prompt<Body> {
        Prompt {
            id: id.into(),
            from,
            body: Body {
                prompt: prompt.into(),
                shared: shared.map(str::to_string),
                user_message: json!({}),
                images: vec![Image {
                    data: id.into(),
                    mime_type: "image/png".into(),
                }],
                kept: Vec::new(),
                text: prompt.into(),
                names: true,
                enqueued_at: String::new(),
                fingerprint: 0,
                server_id: None,
                attempted_upto: None,
            },
            mode: None,
            unarchive: true,
            alone: false,
            switch: None,
        }
    }

    /// Gemini's M4 review, finding 6: a sender on another host
    /// (`sourceAgentServerId`) is named by its host too, in the marker
    /// (`source-server-id`) and the timeline's `sender.serverId`, as Paseo
    /// 0.19.1 writes them (`envelope.ts:110-113`, `:349-353`).
    #[test]
    fn a_sender_on_another_host_is_named_with_its_host() {
        let (marked, item) = envelope("agt_9", Some("srv-b"), None, "m1", "hi", None);
        assert_eq!(
            marked,
            "hi\n\n<paseo-message kind=\"agent-message\" message-id=\"m1\" \
             source-agent-id=\"agt_9\" source-server-id=\"srv-b\" length=\"2\"/>"
        );
        assert_eq!(
            item["agentMessage"]["sender"],
            json!({"id": "agt_9", "serverId": "srv-b"})
        );
    }

    /// Codex's M6 review 30: a notice about an agent on another host names
    /// that host, and is not titled after an agent of this host that has
    /// the same id.
    #[tokio::test]
    async fn a_notice_about_an_agent_elsewhere_names_its_host() {
        let daemon = Daemon::new(crate::daemon::Config::ephemeral());
        let local = crate::seed::agent("w1", "/tmp/x", None, "A local agent");
        daemon.apply(|store| ((), store.upsert_agent(local)));
        let from = Sender::Notice {
            child: "w1".into(),
            event: "finished".into(),
            title: None,
        };
        let text = "Agent w1 (Builder) finished.";
        let body = Body::new(&daemon, &from, Some("srv-b"), "n1", text);
        let host = "source-server-id=\"srv-b\"";
        assert!(body.prompt.contains(host), "{}", body.prompt);
        assert!(!body.prompt.contains("A local agent"), "{}", body.prompt);
        assert_eq!(body.user_message["detail"]["label"], "w1");
        assert_eq!(body.server_id.as_deref(), Some("srv-b"));
    }

    /// Codex's M6b review 30: a notice carries its child's title and host
    /// as Paseo's source does (`finish-subscriptions/index.ts:333-339`):
    /// a remote child's title as its Reef gave it, and this host's id for a
    /// child of this host.
    #[tokio::test]
    async fn a_notice_names_its_childs_title_and_host() {
        let daemon = Daemon::new(crate::daemon::Config::ephemeral());
        let own = daemon.config.server_id.clone();
        let notice = |title: &str| Sender::Notice {
            child: "w1".into(),
            event: "finished".into(),
            title: Some(title.into()),
        };
        let remote = Body::new(&daemon, &notice("Builder"), Some("srv-b"), "n1", "done");
        let marked = "source-server-id=\"srv-b\" source-agent-title=\"Builder\"";
        assert!(remote.prompt.contains(marked), "{}", remote.prompt);
        assert_eq!(remote.user_message["detail"]["label"], "Builder");
        let local = Body::new(&daemon, &notice("Worker"), None, "n2", "done");
        let marked = format!("source-server-id=\"{own}\" source-agent-title=\"Worker\"");
        assert!(local.prompt.contains(&marked), "{}", local.prompt);
        assert_eq!(local.server_id.as_deref(), Some(own.as_str()));
    }

    #[test]
    fn a_prompt_alone_goes_as_it_is_and_several_go_each_with_its_marker() {
        let person = |text: &str| {
            let shared = from_person("p1", text);
            prompt("p1", Sender::Person, text, Some(&shared))
        };
        let (text, images) = combine(&[person("fix <it>")]);
        assert_eq!(text, "fix <it>", "a person's prompt alone is untouched");
        assert_eq!(images.len(), 1);

        let report = prompt("m1", Sender::Agent("a".into()), "<report/>", None);
        let (text, images) = combine(&[report, person("fix <it> & \"go\"")]);
        assert_eq!(
            text,
            "<report/>\n\nfix <it> & \"go\"\n\n\
             <paseo-message kind=\"user-message\" message-id=\"p1\" length=\"15\"/>"
        );
        let order: Vec<&str> = images.iter().map(|image| image.data.as_str()).collect();
        assert_eq!(order, ["m1", "p1"], "each prompt's images, in order");
    }

    /// `envelope.test.ts` at v0.19.1: the text first, unescaped, then the
    /// marker, its attributes escaped, `length` in UTF-16 units.
    #[test]
    fn an_agents_message_is_its_text_and_a_trailing_marker() {
        let (marked, item) = envelope(
            "agt_9",
            None,
            Some("Plan & \"ship\"".into()),
            "m1",
            "  Check the <ledger> \u{1F600}",
            None,
        );
        assert_eq!(
            marked,
            "Check the <ledger> \u{1F600}\n\n<paseo-message kind=\"agent-message\" \
             message-id=\"m1\" source-agent-id=\"agt_9\" \
             source-agent-title=\"Plan &amp; &quot;ship&quot;\" length=\"21\"/>"
        );
        assert_eq!(item["callId"], "paseo-agent-message:m1");
        assert_eq!(item["agentMessage"]["sender"]["title"], "Plan & \"ship\"");

        let finished = "Agent w1 finished.";
        let (notice, item) = envelope("w1", None, None, "n1", finished, Some("finished"));
        assert_eq!(
            notice,
            "Agent w1 finished.\n\n<paseo-message kind=\"agent-notification\" \
             message-id=\"n1\" source-agent-id=\"w1\" event=\"finished\" length=\"18\"/>"
        );
        // Grok's M4 review, finding 2: a notice is Paseo 0.19.1's
        // `agent_finished` call, its sender on the label, no `agentMessage`.
        assert_eq!(
            item,
            json!({"type": "tool_call", "callId": "paseo-agent-message:n1",
                   "name": "agent_finished", "status": "completed", "error": null,
                   "detail": {"type": "plain_text", "label": "w1",
                              "text": "Agent w1 finished.", "icon": "bot"}})
        );
        let titled = envelope("w1", None, Some("Worker".into()), "n2", "x", Some("closed"));
        assert_eq!(titled.1["name"], "agent_closed");
        assert_eq!(titled.1["detail"]["label"], "Worker");
    }

    #[test]
    fn a_schedule_is_marked_and_named_by_its_message_id() {
        let (marked, item) = from_system("run-1", "Schedule \"nightly\" fired.");
        assert_eq!(
            marked,
            "Schedule \"nightly\" fired.\n\n\
             <paseo-message kind=\"schedule\" message-id=\"run-1\" length=\"25\"/>"
        );
        assert_eq!(item["callId"], "paseo-system:run-1");
        assert_eq!(item["name"], "heartbeat");
    }

    /// `prepareAgentMessage`: a person's text alone is marked only when it
    /// holds marker syntax.
    #[test]
    fn a_persons_text_is_marked_only_when_it_holds_marker_syntax() {
        assert!(reserved("see <paseo-message kind=\"x\"/>"));
        assert!(reserved("<paseo-system>"));
        assert!(reserved("ends with <paseo-system"));
        assert!(!reserved("<paseo-systems> and <paseo-message_x>"));
        assert!(!reserved("plain"));
        assert_eq!(
            from_person("c1", "<paseo-system> is a tag"),
            "<paseo-system> is a tag\n\n\
             <paseo-message kind=\"user-message\" message-id=\"c1\" length=\"23\"/>"
        );
    }
}
