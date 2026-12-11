//! What a chat's new provider is told when it switches providers: the tail
//! of the conversation as text, prepended to the first prompt it gets.
//!
//! A port of Paseo 0.19.1's `provider-switch/handoff-context.ts` and the
//! parts of `activity-curator.ts` (`curateProjectedActivityEntries`),
//! `tool-call-display.ts` (`buildToolCallDisplayModel`),
//! `paseo-tool-presentation/` (`buildPaseoToolDisplay`, the catalog's labels
//! and context, `toSummaryText`, `legacyAgentNotificationToolCall`),
//! `tool-name-normalization.ts` and `timeline-turn.ts` that it uses, so the
//! new CLI reads what Paseo's would (owner, 2026-12-04: "we don't want to
//! make our own solution to this"). Paths below are under
//! `packages/server/src/server/agent/` or `packages/protocol/src/` at
//! `v0.19.1`.
//!
//! Paseo measures and cuts text in UTF-16 code units; this counts and cuts
//! `char`s, which agree on everything but text outside the Basic
//! Multilingual Plane, and never splits a character.

use serde_json::{Value, json};

/// `HANDOFF_TAIL_LIMIT`: the most projected rows the new provider is told.
pub const TAIL_LIMIT: usize = 80;
/// `MAX_HANDOFF_CONTEXT_CHARS` (`MAX_FORK_CONTEXT_CHARS`).
pub const MAX_CHARS: usize = 100_000;
const MAX_METADATA_CHARS: usize = 1_000;
const OMITTED: &str = "[Earlier chat history omitted]\n";
const TRUNCATED: &str = "\n[Message truncated]\n";
/// `activity-curator.ts`.
const MAX_TOOL_SUMMARY_CHARS: usize = 200;
/// `paseo-tool-presentation/summary-text.ts`.
const MAX_SUMMARY_CHARS: usize = 120;
const SUMMARY_SCAN_CHARS: usize = MAX_SUMMARY_CHARS * 4;

/// `ProviderSwitchContextSummary`: what the handoff carried, for the
/// `provider_switch` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub included_items: usize,
    pub truncated: bool,
    pub char_count: usize,
    pub budget_chars: usize,
    /// `tail_window_limit`, `char_budget`.
    pub omitted_reasons: Vec<&'static str>,
}

impl Summary {
    pub fn to_json(&self) -> Value {
        let mut summary = json!({
            "includedItems": self.included_items,
            "truncated": self.truncated,
            "charCount": self.char_count,
            "budgetChars": self.budget_chars,
        });
        if !self.omitted_reasons.is_empty() {
            summary["omittedReasons"] = json!(self.omitted_reasons);
        }
        summary
    }
}

/// `ProviderSwitchHandoffResult`: the text, None when there was nothing
/// before the switch, and its summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    pub text: Option<String>,
    pub summary: Summary,
}

impl Handoff {
    /// The text as Paseo's prompt attachment (`contextKind: chat_history`).
    pub fn attachment(&self) -> Option<Value> {
        self.text.as_ref().map(|text| {
            json!({
                "type": "text",
                "mimeType": "text/plain",
                "contextKind": "chat_history",
                "title": "Chat history",
                "text": text,
            })
        })
    }
}

/// What a switch tells the new provider (`buildProviderSwitchHandoff`).
/// `items` are the projected timeline items of the chat's active history,
/// oldest first; `has_older` says history before them was left out.
pub struct Input<'a> {
    pub items: &'a [Value],
    pub has_older: bool,
    pub from: &'a str,
    pub to: &'a str,
    pub title: Option<&'a str>,
    pub cwd: Option<&'a str>,
    /// `budgetChars`; [`MAX_CHARS`] when None.
    pub budget: Option<usize>,
}

/// `buildProviderSwitchHandoff` (`provider-switch/handoff-context.ts:99-176`).
pub fn build(input: Input) -> Handoff {
    let budget = input.budget.unwrap_or(MAX_CHARS);
    let over_tail = input.items.len() > TAIL_LIMIT;
    let tail = &input.items[input.items.len().saturating_sub(TAIL_LIMIT)..];
    let has_older = input.has_older || over_tail;
    let entries = curate(tail);
    if entries.is_empty() && !has_older {
        return Handoff {
            text: None,
            summary: Summary {
                included_items: 0,
                truncated: false,
                char_count: 0,
                budget_chars: budget,
                omitted_reasons: Vec::new(),
            },
        };
    }
    let wrap = |body: &str| wrap(body, input.from, input.to, input.title, input.cwd);
    let body_budget = budget.saturating_sub(chars(&wrap("")));
    let (body, included, cut) = if entries.is_empty() {
        (OMITTED.trim_end().to_string(), 0, false)
    } else {
        fit(&entries, body_budget, has_older)
    };
    let mut omitted_reasons = Vec::new();
    if has_older {
        omitted_reasons.push("tail_window_limit");
    }
    if cut {
        omitted_reasons.push("char_budget");
    }
    let text = wrap(&body);
    Handoff {
        summary: Summary {
            included_items: included,
            truncated: !omitted_reasons.is_empty(),
            char_count: chars(&text),
            budget_chars: budget,
            omitted_reasons,
        },
        text: Some(text),
    }
}

/// `wrapHandoffContextText` (`:38-53`).
fn wrap(body: &str, from: &str, to: &str, title: Option<&str>, cwd: Option<&str>) -> String {
    let mut header = vec![format!(
        "Chat history from this Paseo conversation before switching from {from} to {to}."
    )];
    if let Some(title) = metadata(title) {
        header.push(format!("Conversation: {title}"));
    }
    if let Some(cwd) = metadata(cwd) {
        header.push(format!("Directory: {cwd}"));
    }
    format!(
        "<chat-history-summary>\n{}\n\n{body}\n</chat-history-summary>",
        header.join("\n")
    )
}

/// `trimMetadata` (`:33-36`).
fn metadata(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    (!trimmed.is_empty()).then(|| take(trimmed, MAX_METADATA_CHARS))
}

/// `fitHandoffEntries` (`:55-97`): the newest entries that fit `budget`,
/// the one that does not fit cut in its middle when none does. Returns
/// the body, how many entries it holds, and whether the budget cut it.
fn fit(entries: &[String], budget: usize, has_older: bool) -> (String, usize, bool) {
    let prefix = if has_older { OMITTED } else { "" };
    let full = entries.join("\n");
    if chars(prefix) + chars(&full) <= budget {
        return (format!("{prefix}{full}"), entries.len(), false);
    }
    let mut selected: Vec<String> = Vec::new();
    let mut remaining = budget.saturating_sub(chars(OMITTED));
    for text in entries.iter().rev() {
        let size = chars(text) + usize::from(!selected.is_empty());
        if size > remaining {
            if selected.is_empty() && remaining > 0 {
                if remaining > chars(TRUNCATED) + 2 {
                    let available = remaining - chars(TRUNCATED);
                    let head = available.div_ceil(2);
                    selected.push(format!(
                        "{}{TRUNCATED}{}",
                        take(text, head),
                        take_last(text, available - head)
                    ));
                } else {
                    selected.push(take(text, remaining));
                }
            }
            break;
        }
        selected.push(text.clone());
        remaining -= size;
    }
    selected.reverse();
    let included = selected.len();
    (format!("{OMITTED}{}", selected.join("\n")), included, true)
}

/// `curateProjectedActivityEntries` with the handoff's options
/// (`maxItems: 0`, `labelAssistantMessages`, the kinds user message,
/// assistant message, tool call and provider switch, no external tool
/// input): one line or block of text per entry (`activity-curator.ts:154-206`).
fn curate(items: &[Value]) -> Vec<String> {
    let mut entries = Vec::new();
    for item in items {
        match item["type"].as_str() {
            Some("user_message") => {
                entries.push(format!("[User] {}", text(&item["text"]).trim()));
            }
            Some("assistant_message") => {
                let text = text(&item["text"]).trim();
                if !text.is_empty() {
                    entries.push(format!("[Assistant] {text}"));
                }
            }
            Some("tool_call") => tool_call_entries(&mut entries, item),
            Some("provider_switch") => entries.push(format!(
                "[Switched provider: {} -> {}]",
                text(&item["fromProvider"]),
                text(&item["toProvider"])
            )),
            _ => {}
        }
    }
    entries
}

/// `appendToolCallEntries` (`activity-curator.ts:135-152`).
fn tool_call_entries(entries: &mut Vec<String>, item: &Value) {
    let message = &item["agentMessage"];
    if message.is_object() && message["event"] == "message" {
        let sender = &message["sender"];
        let name = string(&sender["title"]).unwrap_or_else(|| text(&sender["id"]).to_string());
        entries.push(format!("[Message received] {name}"));
        body(entries, text(&message["text"]));
        return;
    }
    // `legacyAgentNotificationToolCall`: a notice recorded as an
    // `agent_message` call reads as the plain call Paseo now records.
    let call = match legacy_notice(message) {
        Some((name, detail)) => {
            let mut call = item.clone();
            call["name"] = name.into();
            call["detail"] = detail;
            call
        }
        None => item.clone(),
    };
    entries.push(tool_call_entry(&call));
    if is_turn_trigger(&call) && call["detail"]["type"] == "plain_text" {
        body(entries, text(&call["detail"]["text"]));
    }
}

/// `appendBody`.
fn body(entries: &mut Vec<String>, text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        entries.push(text.to_string());
    }
}

/// `legacyAgentNotificationToolCall` (`paseo-tool-presentation/agent-message.ts`).
fn legacy_notice(message: &Value) -> Option<(&'static str, Value)> {
    let name = match message["event"].as_str()? {
        "finished" => "agent_finished",
        "errored" => "agent_errored",
        "permission-required" => "agent_needs_permission",
        "closed" => "agent_closed",
        _ => return None,
    };
    let sender = &message["sender"];
    let label = string(&sender["title"]).unwrap_or_else(|| text(&sender["id"]).to_string());
    Some((
        name,
        json!({"type": "plain_text", "label": label, "text": message["text"], "icon": "bot"}),
    ))
}

/// `isTimelineTurnTrigger` (`timeline-turn.ts`).
fn is_turn_trigger(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("user_message" | "provider_switch") => true,
        Some("tool_call") => matches!(
            item["name"].as_str(),
            Some(
                "heartbeat"
                    | "agent_message"
                    | "agent_finished"
                    | "agent_errored"
                    | "agent_needs_permission"
                    | "agent_closed"
            )
        ),
        _ => false,
    }
}

/// `formatToolCallEntry` without external tool input
/// (`activity-curator.ts:106-128`): `[Name] summary`.
fn tool_call_entry(call: &Value) -> String {
    let (name, summary) = display(call);
    match summary.as_deref().and_then(tool_summary) {
        Some(summary) => format!("[{name}] {summary}"),
        None => format!("[{name}]"),
    }
}

/// `formatToolSummary`: whitespace collapsed, at most 200 characters.
fn tool_summary(summary: &str) -> Option<String> {
    let normalized = collapse(summary);
    if normalized.is_empty() {
        return None;
    }
    if chars(&normalized) <= MAX_TOOL_SUMMARY_CHARS {
        return Some(normalized);
    }
    Some(format!(
        "{}...",
        take(&normalized, MAX_TOOL_SUMMARY_CHARS - 3)
    ))
}

/// `buildToolCallDisplayModel` (`tool-call-display.ts:149-176`), without a
/// working directory or target title, as the handoff calls it: the call's
/// display name and summary.
fn display(call: &Value) -> (String, Option<String>) {
    let name = text(&call["name"]);
    let detail = &call["detail"];
    if let Some(paseo) = paseo_display(name, detail) {
        return paseo;
    }
    let (canonical_name, canonical_summary) = canonical(detail);
    let (override_name, override_summary) = unknown_override(name, detail, &call["metadata"]);
    let display_name = override_name
        .or(canonical_name)
        .unwrap_or_else(|| humanize_tool_name(name));
    (display_name, override_summary.or(canonical_summary))
}

/// `buildCanonicalDetailDisplay` (`tool-call-display.ts:79-125`).
fn canonical(detail: &Value) -> (Option<String>, Option<String>) {
    let named = |name: &str, summary: &Value| (Some(name.to_string()), string(summary));
    match detail["type"].as_str() {
        Some("shell") => named("Shell", &detail["command"]),
        Some("read") => named("Read", &detail["filePath"]),
        Some("edit") => named("Edit", &detail["filePath"]),
        Some("write") => named("Write", &detail["filePath"]),
        Some("search") => named("Search", &detail["query"]),
        Some("fetch") => named("Fetch", &detail["url"]),
        Some("worktree_setup") => named("Worktree setup", &detail["branchName"]),
        Some("sub_agent") => (
            Some(string(&detail["subAgentType"]).unwrap_or_else(|| "Task".into())),
            string(&detail["description"]),
        ),
        Some("plain_text") => (None, string(&detail["label"])),
        Some("plan") => (Some("Plan".into()), None),
        _ => (None, None),
    }
}

/// `buildUnknownDetailOverride` (`tool-call-display.ts:127-147`).
fn unknown_override(
    name: &str,
    detail: &Value,
    metadata: &Value,
) -> (Option<String>, Option<String>) {
    let lower = name.trim().to_lowercase();
    let unknown = detail["type"] == "unknown";
    if unknown && lower == "task" {
        return (Some("Task".into()), string(&metadata["subAgentActivity"]));
    }
    if unknown && lower == "thinking" {
        return (Some("Thinking".into()), None);
    }
    if lower == "terminal" {
        let label = match detail["type"] == "plain_text" {
            true => string(&detail["label"]),
            false => None,
        };
        return (Some("Terminal".into()), label);
    }
    (None, None)
}

/// `humanizeToolName` (`tool-call-display.ts:33-49`).
fn humanize_tool_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return name.to_string();
    }
    if trimmed.contains([':', '.', '/']) || trimmed.contains("__") {
        return trimmed.to_string();
    }
    let words: Vec<&str> = trimmed
        .split(['.', '_', '-', ' '])
        .filter(|word| !word.is_empty())
        .collect();
    capitalize(&words.join(" ").to_lowercase())
}

/// `buildPaseoToolDisplay` (`paseo-tool-presentation/index.ts:30-42`): a
/// call to one of Paseo's own tools, by the catalog's label and context.
fn paseo_display(name: &str, detail: &Value) -> Option<(String, Option<String>)> {
    if detail["type"] != "unknown" {
        return None;
    }
    let leaf = paseo_leaf_name(name)?;
    let Some((label, context)) = catalog(&leaf) else {
        return Some((humanize_leaf_name(&leaf), None));
    };
    let input = match &detail["input"] {
        Value::Object(_) => detail["input"].clone(),
        _ => json!({}),
    };
    let target = string(&input["agentId"]);
    let summary = context.and_then(|context| format_context(context.read(&input, target)));
    Some((label.to_string(), summary))
}

/// `paseoLeafName` (`index.ts:60-66`).
fn paseo_leaf_name(name: &str) -> Option<String> {
    if let Some(leaf) = leaf_of_paseo_tool(name) {
        return Some(leaf);
    }
    let normalized = name.trim().to_lowercase();
    (normalized.starts_with("paseo_") && !normalized.starts_with("paseo__"))
        .then(|| normalized["paseo_".len()..].to_string())
}

/// `isPaseoToolName` and `getPaseoToolLeafName`
/// (`tool-name-normalization.ts:42-83`): `mcp__paseo__create_agent`,
/// `paseo.create_agent` → `create_agent`.
fn leaf_of_paseo_tool(name: &str) -> Option<String> {
    let normalized = name.trim().to_lowercase();
    // `isSpeakToolName`: its last `[a-z0-9]+` token is `speak`.
    let last_token = normalized
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .rfind(|token| !token.is_empty());
    if last_token == Some("speak") {
        return None;
    }
    let paseo = |segment: &str| segment == "paseo" || segment.starts_with("paseo_");
    if normalized.contains("__") {
        let segments: Vec<&str> = normalized.split("__").filter(|s| !s.is_empty()).collect();
        return (segments.len() >= 3 && segments[0] == "mcp" && paseo(segments[1]))
            .then(|| segments[2..].join("__"));
    }
    if normalized.contains('.') {
        let mut segments = normalized.split('.');
        let first = segments.next()?;
        return paseo(first).then(|| segments.collect::<Vec<_>>().join("."));
    }
    None
}

/// `humanizeLeafName` (`index.ts:92-98`).
fn humanize_leaf_name(leaf: &str) -> String {
    // A run of separators is one space, as `/[._-]+/g` makes it.
    let sentence = leaf
        .split(['.', '_', '-'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_lowercase();
    capitalize(&sentence)
}

/// A catalog entry's context: what it reads from the call's input
/// (`paseo-tool-presentation/catalog.ts:94-127`).
#[derive(Clone, Copy)]
enum Context {
    /// `field(...)`: the first key present.
    Field(&'static [&'static str]),
    /// `targetAgent()`.
    Target,
    /// `fieldOrTargetAgent(key)`.
    FieldOrTarget(&'static str),
    /// `workspaceContext()`.
    Workspace,
    /// `viewportContext()`.
    Viewport,
}

impl Context {
    fn read(self, input: &Value, target: Option<String>) -> Value {
        match self {
            Context::Field(keys) => (keys.iter())
                .map(|key| &input[*key])
                .find(|value| present(value))
                .cloned()
                .unwrap_or(Value::Null),
            Context::Target => target.map_or(Value::Null, Value::from),
            Context::FieldOrTarget(key) => match present(&input[key]) {
                true => input[key].clone(),
                false => target.map_or(Value::Null, Value::from),
            },
            Context::Workspace => {
                let base = input["path"].as_str().and_then(|path| {
                    path.split(['\\', '/'])
                        .rfind(|segment| !segment.is_empty())
                        .map(|segment| Value::from(segment.to_string()))
                });
                [
                    input["title"].clone(),
                    input["branchName"].clone(),
                    input["branch"].clone(),
                    base.unwrap_or(Value::Null),
                ]
                .into_iter()
                .find(present)
                .unwrap_or(Value::Null)
            }
            Context::Viewport => match (input["width"].as_f64(), input["height"].as_f64()) {
                (Some(width), Some(height)) => format!("{width}×{height}").into(),
                _ => Value::Null,
            },
        }
    }
}

/// `isPresent` (`catalog.ts:118-122`).
fn present(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Number(_) => true,
        _ => false,
    }
}

/// `formatContext` (`index.ts:80-90`).
fn format_context(value: Value) -> Option<String> {
    match value {
        Value::String(text) => summary_text(&text),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(items) => {
            let head = summary_text(items.first()?.as_str()?)?;
            match items.len() - 1 {
                0 => Some(head),
                rest => Some(format!("{head} +{rest}")),
            }
        }
        _ => None,
    }
}

/// `toSummaryText` (`summary-text.ts`): whitespace collapsed, at most 120
/// characters, an ellipsis when cut.
fn summary_text(value: &str) -> Option<String> {
    let partial = chars(value) > SUMMARY_SCAN_CHARS;
    let collapsed = collapse(&take(value, SUMMARY_SCAN_CHARS));
    if collapsed.is_empty() {
        return None;
    }
    if chars(&collapsed) <= MAX_SUMMARY_CHARS && !partial {
        return Some(collapsed);
    }
    let kept = take(&collapsed, MAX_SUMMARY_CHARS - 1);
    Some(format!("{}…", kept.trim_end()))
}

/// The catalog's label and context for Paseo's tool `leaf`
/// (`catalog.ts:142-424`).
fn catalog(leaf: &str) -> Option<(&'static str, Option<Context>)> {
    use Context::*;
    let field = |keys: &'static [&'static str]| Some(Field(keys));
    Some(match leaf {
        "create_agent" => ("Create agent", field(&["title", "initialPrompt"])),
        "send_agent_prompt" => ("Send message", field(&["prompt"])),
        "get_agent_status" => ("Check agent", Some(Target)),
        "get_agent_activity" => ("Read agent activity", Some(Target)),
        "list_agents" => ("List agents", None),
        "update_agent" => ("Update agent", Some(FieldOrTarget("name"))),
        "set_agent_mode" => ("Set agent mode", field(&["modeId"])),
        "cancel_agent" => ("Cancel agent", Some(Target)),
        "archive_agent" => ("Archive agent", Some(Target)),
        "kill_agent" => ("Kill agent", Some(Target)),
        "list_pending_permissions" => ("List permissions", None),
        "respond_to_permission" => ("Respond to permission", Some(Target)),
        "create_workspace" => ("Create workspace", Some(Workspace)),
        "list_hosts" => ("List hosts", None),
        "list_workspaces" => ("List workspaces", None),
        "rename_workspace" => ("Rename workspace", field(&["title"])),
        "update_workspace" => ("Update workspace", field(&["title", "workspaceId"])),
        "archive_workspace" => ("Archive workspace", field(&["workspaceId"])),
        "list_workspace_scripts" => ("List scripts", None),
        "start_workspace_script" => ("Start script", field(&["scriptName"])),
        "stop_workspace_script" => ("Stop script", field(&["scriptName"])),
        "create_terminal" => ("Create terminal", field(&["name", "command"])),
        "list_terminals" => ("List terminals", None),
        "capture_terminal" => ("Read terminal", field(&["terminalId"])),
        "send_terminal_keys" => ("Send keys", field(&["keys"])),
        "kill_terminal" => ("Kill terminal", field(&["terminalId"])),
        "subscribe_change_request" => ("Watch change request", field(&["url"])),
        "unsubscribe_change_request" => ("Stop watching change request", field(&["url"])),
        "change_request_update" => ("Change request update", None),
        "create_schedule" => ("Create schedule", field(&["name", "cron"])),
        "create_heartbeat" => ("Create heartbeat", field(&["name", "cron"])),
        "update_schedule" => ("Update schedule", field(&["name", "id"])),
        "list_schedules" => ("List schedules", None),
        "inspect_schedule" => ("Inspect schedule", field(&["id"])),
        "schedule_logs" => ("Read schedule logs", field(&["id"])),
        "run_schedule_once" => ("Run schedule", field(&["id"])),
        "pause_schedule" => ("Pause schedule", field(&["id"])),
        "resume_schedule" => ("Resume schedule", field(&["id"])),
        "delete_schedule" => ("Delete schedule", field(&["id"])),
        "delete_heartbeat" => ("Delete heartbeat", field(&["id"])),
        "list_providers" => ("List providers", None),
        "list_models" => ("List models", field(&["provider"])),
        "list_profiles" => ("List profiles", None),
        "inspect_provider" => ("Inspect provider", field(&["provider"])),
        "browser_list_hosts" => ("List browser hosts", None),
        "browser_list_tabs" => ("List browser tabs", None),
        "browser_new_tab" => ("Open browser tab", field(&["url"])),
        "browser_close_tab" => ("Close browser tab", field(&["browserId"])),
        "browser_navigate" => ("Navigate", field(&["url"])),
        "browser_back" => ("Go back", None),
        "browser_forward" => ("Go forward", None),
        "browser_reload" => ("Reload page", None),
        "browser_snapshot" => ("Snapshot page", None),
        "browser_screenshot" => ("Take screenshot", None),
        "browser_click" => ("Click element", field(&["ref"])),
        "browser_hover" => ("Hover element", field(&["ref"])),
        "browser_drag" => ("Drag element", field(&["sourceRef"])),
        "browser_fill" => ("Fill field", field(&["ref"])),
        "browser_select" => ("Select option", field(&["value", "ref"])),
        "browser_type" => ("Type text", field(&["text"])),
        "browser_keypress" => ("Press key", field(&["key"])),
        "browser_upload" => ("Upload files", field(&["filePaths"])),
        "browser_wait" => ("Wait for page", field(&["text", "url"])),
        "browser_scroll" => ("Scroll page", None),
        "browser_resize" => ("Resize browser", Some(Viewport)),
        "browser_logs" => ("Read browser logs", None),
        "browser_evaluate" => ("Run JavaScript", field(&["function"])),
        _ => return None,
    })
}

/// A JSON string, or "" (Paseo's templates print a missing field as such).
fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// `readString`: a string that is not empty.
fn string(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// `.replace(/\s+/g, " ").trim()`.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

/// The first `n` characters.
fn take(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// The last `n` characters.
fn take_last(text: &str, n: usize) -> String {
    let skip = chars(text).saturating_sub(n);
    text.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    //! `provider-switch/handoff-context.test.ts@v0.19.1`, case by case, and
    //! how tool calls read.
    use super::*;

    fn input(items: &[Value]) -> Input<'_> {
        Input {
            items,
            has_older: false,
            from: "claude",
            to: "codex",
            title: None,
            cwd: None,
            budget: None,
        }
    }

    /// "returns a null attachment and zero summary when there is no prior
    /// active history".
    #[test]
    fn no_history_is_no_text() {
        let handoff = build(Input {
            title: Some("Refactor auth"),
            cwd: Some("/repo"),
            ..input(&[])
        });
        assert_eq!(handoff.text, None);
        assert_eq!(handoff.attachment(), None);
        assert_eq!(
            handoff.summary.to_json(),
            json!({"includedItems": 0, "truncated": false, "charCount": 0,
                   "budgetChars": 100_000})
        );
    }

    /// "curates user messages, assistant messages, tool calls, and prior
    /// provider switches while omitting reasoning and errors".
    #[test]
    fn it_carries_prompts_replies_tools_and_switches_not_thoughts_or_errors() {
        let items = [
            json!({"type": "user_message", "text": "Fix the bug", "messageId": "m1"}),
            json!({"type": "reasoning", "text": "Internal chain of thought"}),
            json!({"type": "tool_call", "callId": "c1", "name": "read_file",
                   "status": "completed", "error": null,
                   "detail": {"type": "read", "filePath": "src/app.ts"}}),
            json!({"type": "assistant_message", "text": "I found the issue in src/app.ts."}),
            json!({"type": "error", "message": "Transient warning"}),
            json!({"type": "provider_switch", "fromProvider": "claude",
                   "toProvider": "opencode", "fromModel": "sonnet", "toModel": "gemini",
                   "fromSessionId": "s1", "toSessionId": "s2",
                   "context": {"includedItems": 2, "truncated": false, "charCount": 100,
                               "budgetChars": 100_000}}),
        ];
        let handoff = build(Input {
            from: "opencode",
            title: Some("Bug fix"),
            cwd: Some("/repo"),
            ..input(&items)
        });
        let attachment = handoff.attachment().unwrap();
        assert_eq!(attachment["type"], "text");
        assert_eq!(attachment["mimeType"], "text/plain");
        assert_eq!(attachment["contextKind"], "chat_history");
        let text = handoff.text.as_deref().unwrap();
        assert_eq!(
            text,
            "<chat-history-summary>\n\
             Chat history from this Paseo conversation before switching from opencode to codex.\n\
             Conversation: Bug fix\n\
             Directory: /repo\n\n\
             [User] Fix the bug\n\
             [Read] src/app.ts\n\
             [Assistant] I found the issue in src/app.ts.\n\
             [Switched provider: claude -> opencode]\n\
             </chat-history-summary>"
        );
        assert_eq!(handoff.summary.included_items, 4);
        assert!(!handoff.summary.truncated);
        assert!(handoff.summary.omitted_reasons.is_empty());
        assert_eq!(handoff.summary.char_count, chars(text));
    }

    /// "marks tail_window_limit when hasOlder is true and char_budget when
    /// history exceeds budgetChars".
    #[test]
    fn older_history_and_a_small_budget_are_both_said() {
        let items = [
            json!({"type": "user_message", "text": "First prompt in window"}),
            json!({"type": "assistant_message", "text": "x".repeat(500)}),
            json!({"type": "user_message", "text": "Most recent prompt"}),
        ];
        let handoff = build(Input {
            has_older: true,
            budget: Some(350),
            ..input(&items)
        });
        let text = handoff.text.unwrap();
        assert!(chars(&text) <= 350, "{text}");
        assert!(text.contains("[Earlier chat history omitted]"));
        assert!(text.contains("[User] Most recent prompt"));
        assert!(handoff.summary.truncated);
        assert_eq!(
            handoff.summary.omitted_reasons,
            ["tail_window_limit", "char_budget"]
        );
        assert_eq!(handoff.summary.included_items, 1);
    }

    /// "caps included items to HANDOFF_TAIL_LIMIT when a single turn exceeds
    /// 80 rows".
    #[test]
    fn at_most_the_last_eighty_rows() {
        let items: Vec<Value> = (1..=85)
            .map(|step| json!({"type": "assistant_message", "text": format!("Step {step}")}))
            .collect();
        let handoff = build(input(&items));
        let text = handoff.text.unwrap();
        assert_eq!(handoff.summary.included_items, 80);
        assert!(handoff.summary.truncated);
        assert_eq!(handoff.summary.omitted_reasons, ["tail_window_limit"]);
        assert!(text.contains("[Earlier chat history omitted]"));
        assert!(text.contains("Step 85"));
        assert!(!text.contains("Step 1\n"));
    }

    /// One entry too big for the whole budget is cut in its middle.
    #[test]
    fn a_reply_bigger_than_the_budget_keeps_its_ends() {
        let reply = format!("{}{}", "a".repeat(400), "z".repeat(400));
        let items = [json!({"type": "assistant_message", "text": reply})];
        let handoff = build(Input {
            budget: Some(400),
            ..input(&items)
        });
        let text = handoff.text.unwrap();
        assert!(chars(&text) <= 400, "{}", chars(&text));
        assert!(text.contains("[Assistant] aaa"));
        assert!(text.contains("\n[Message truncated]\n"));
        assert!(text.contains("zzz\n</chat-history-summary>"));
        assert_eq!(handoff.summary.omitted_reasons, ["char_budget"]);
    }

    /// Tool calls read as Paseo's chat shows them: Paseo's own tools by the
    /// catalog's label and context, others by their detail, an agent's
    /// message with who sent it and its text.
    #[test]
    fn tool_calls_read_as_paseo_shows_them() {
        let call = |name: &str, detail: Value| {
            json!({"type": "tool_call", "name": name, "status": "completed",
                   "error": null, "detail": detail})
        };
        let items = [
            call(
                "Bash",
                json!({"type": "shell", "command": "cargo   test\n-q"}),
            ),
            call(
                "mcp__paseo__send_agent_prompt",
                json!({"type": "unknown", "input": {"agentId": "a1", "prompt": "Please review"}}),
            ),
            call(
                "paseo.archive_agent",
                json!({"type": "unknown", "input": {"agentId": "a1"}}),
            ),
            call("mcp__paseo__brand_new_tool", json!({"type": "unknown"})),
            call(
                "web_search",
                json!({"type": "unknown", "input": {"q": "x"}}),
            ),
            call(
                "Task",
                json!({"type": "sub_agent", "subAgentType": "Explore",
                       "description": "Find the parser"}),
            ),
            json!({"type": "tool_call", "name": "agent_message", "status": "completed",
                   "agentMessage": {"event": "message", "sender": {"id": "a2", "title": "Reviewer"},
                                    "text": "Looks good"},
                   "detail": {"type": "plain_text", "text": "Looks good"}}),
            json!({"type": "tool_call", "name": "agent_message", "status": "completed",
                   "agentMessage": {"event": "finished", "sender": {"id": "a3"},
                                    "text": "Done: 3 files"},
                   "detail": {"type": "plain_text", "text": "Done: 3 files"}}),
            call(
                "heartbeat",
                json!({"type": "plain_text", "text": "Check the queue", "icon": "sparkles"}),
            ),
        ];
        let entries = curate(&items);
        assert_eq!(
            entries,
            [
                "[Shell] cargo test -q",
                "[Send message] Please review",
                "[Archive agent] a1",
                "[Brand new tool]",
                "[Web search]",
                "[Explore] Find the parser",
                "[Message received] Reviewer",
                "Looks good",
                "[Agent finished] a3",
                "Done: 3 files",
                "[Heartbeat]",
                "Check the queue",
            ]
        );
    }

    #[test]
    fn summaries_are_cut_as_paseo_cuts_them() {
        assert_eq!(summary_text("  a \n b "), Some("a b".into()));
        assert_eq!(summary_text("   "), None);
        let long = "word ".repeat(40);
        let cut = summary_text(&long).unwrap();
        assert_eq!(chars(&cut), 120);
        assert!(cut.ends_with("word…") || cut.ends_with('…'), "{cut}");
        assert_eq!(leaf_of_paseo_tool("mcp__paseo__speak"), None);
        assert_eq!(
            leaf_of_paseo_tool("mcp__paseo_dev__create_agent").as_deref(),
            Some("create_agent")
        );
        assert_eq!(humanize_tool_name("list_files"), "List files");
        assert_eq!(humanize_tool_name("github.search"), "github.search");
    }
}
