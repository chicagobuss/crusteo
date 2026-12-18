//! What `agy acp` does its own way.

use burrow_provider::{McpServer, Mode};
use burrow_provider_acp::dialect::Dialect;
use burrow_provider_acp::tools::{self, Snapshot};
use serde_json::{Map, Value, json};

use crate::catalog;

#[derive(Debug, Default)]
pub struct Antigravity {
    pub system_prompt: Option<String>,
}

/// The id clients and saved agents have a conversation by: what Paseo's
/// plugin bridge made of it when the plugin drove agy's stream-json mode.
/// Kept, so that agents made before Burrow used `agy acp` carry on, and an
/// older Burrow can still open ones made since.
pub fn persistence_id(conversation: &str) -> String {
    format!(
        "plugin:{{\"version\":1,\"data\":{{\"conversationId\":{}}}}}",
        Value::String(conversation.into())
    )
}

/// The conversation in a persistence handle, or a bare conversation id,
/// which is what Paseo saves since its plugin moved to `agy acp`.
pub fn conversation_id(handle: &str) -> Option<String> {
    let id = match handle.strip_prefix("plugin:") {
        Some(encoded) => serde_json::from_str::<Value>(encoded).ok()?["data"]["conversationId"]
            .as_str()?
            .to_string(),
        None => handle.to_string(),
    };
    (!id.is_empty()).then_some(id)
}

impl Dialect for Antigravity {
    fn steers(&self) -> bool {
        true
    }

    fn must_resume(&self) -> bool {
        true
    }

    fn client_terminals(&self) -> bool {
        false
    }

    fn handle(&self, session_id: &str) -> String {
        persistence_id(session_id)
    }

    fn session_meta(&self, servers: &[McpServer]) -> Option<Value> {
        // Otherwise agy reads a file about each tool before it first calls it.
        let eager: Vec<&str> = servers.iter().map(|server| server.name.as_str()).collect();
        let mut meta = json!({"eagerMcpServers": eager});
        if let Some(prompt) = &self.system_prompt {
            meta["systemPrompt"] = json!({"append": prompt});
        }
        Some(json!({"antigravity": meta}))
    }

    fn fixed_mode(&self) -> Option<Mode> {
        Some(catalog::mode())
    }

    fn effort_in_model(&self) -> bool {
        true
    }

    /// agy relays a subagent's calls as `<its conversation>:<call id>`; the
    /// conversation's own are `call_<n>`.
    fn shows_call(&self, id: &str) -> bool {
        !id.split_once(':')
            .is_some_and(|(child, _)| uuid::Uuid::parse_str(child).is_ok())
    }

    fn call(&self, call: &Snapshot, servers: &[String]) -> Option<(String, Value)> {
        let name = call.name.as_deref()?;
        let input = call.raw_input.as_ref().and_then(Value::as_object);
        if let Some((name, arguments)) = mcp_call(name, input, servers) {
            return Some((name, tools::mcp_detail(call, arguments)));
        }
        let detail =
            native_detail(name, call, input).unwrap_or_else(|| tools::detail(call, &|_| None));
        Some((name.to_string(), detail))
    }

    fn failure(&self, message: &str) -> Option<String> {
        executor_error(message).map(str::to_string)
    }

    fn error(&self, message: String) -> String {
        catalog::diagnostic(&message)
    }
}

/// An MCP server's tool as `mcp__<server>__<tool>`, the name other agents'
/// calls have, and its arguments. agy names a tool it loaded up front
/// `mcp_<server>_<tool>`, where only knowing the server says which is which,
/// and calls any other through `call_mcp_tool`.
fn mcp_call(
    name: &str,
    input: Option<&Map<String, Value>>,
    servers: &[String],
) -> Option<(String, Value)> {
    if name == "call_mcp_tool" {
        let text = |key: &str| input?.get(key)?.as_str().filter(|s| !s.is_empty());
        let (server, tool) = (text("ServerName")?, text("ToolName")?);
        let arguments = (input?.get("Arguments").cloned()).unwrap_or_else(|| json!({}));
        return Some((format!("mcp__{server}__{tool}"), arguments));
    }
    let rest = name.strip_prefix("mcp_")?;
    let (server, tool) = servers.iter().find_map(|server| {
        let tool = rest.strip_prefix(server.as_str())?.strip_prefix('_')?;
        Some((server, tool))
    })?;
    let mut arguments = input.cloned().unwrap_or_default();
    // agy's own, for its status line; the tool never sees it.
    arguments.remove("toolSummary");
    Some((format!("mcp__{server}__{tool}"), Value::Object(arguments)))
}

fn native_detail(name: &str, call: &Snapshot, input: Option<&Map<String, Value>>) -> Option<Value> {
    let input = input?;
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let output = call.raw_output.as_ref();
    let mut detail = match name {
        "run_command" => json!({
            "type": "shell", "command": text("CommandLine")?,
            "output": output.and_then(|o| o["output"].as_str()),
            "exitCode": output.and_then(|o| o["exit_code"].as_i64()),
        }),
        "write_file" => json!({
            "type": "write", "filePath": text("Path")?, "content": text("Content"),
        }),
        // Its diff has the whole file twice over; this is only the change.
        "edit_file" => json!({
            "type": "edit", "filePath": text("Path")?,
            "oldString": text("Target")?, "newString": text("Replacement")?,
        }),
        "read_file" => {
            let line = |key: &str| input.get(key).and_then(Value::as_u64);
            let (start, end) = (line("StartLine"), line("EndLine"));
            json!({
                "type": "read", "filePath": text("Path")?,
                "content": output.and_then(Value::as_str),
                "offset": start,
                "limit": start.zip(end).and_then(|(start, end)| (end + 1).checked_sub(start)),
            })
        }
        "search_web" => json!({
            "type": "search", "toolName": "web_search", "query": text("query")?,
            "content": tools::content_text(call.content.as_deref()),
        }),
        "invoke_subagent" => json!({
            "type": "sub_agent", "subAgentType": text("TypeName"),
            "description": text("Prompt")?, "log": "",
        }),
        _ => return None,
    };
    if let Some(fields) = detail.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    Some(detail)
}

/// agy reports an internal failure as text, `\n⚠ <error>\n`, after whatever
/// the reply had got to, and ends the turn as if it had gone well. Without
/// that frame only a message that is nothing else counts, so a reply that
/// quotes one stays a reply.
fn executor_error(message: &str) -> Option<&str> {
    let text = message.strip_suffix('\n').unwrap_or(message);
    let error = match text.rsplit_once('\n') {
        Some((_, last)) if message.ends_with('\n') => last.strip_prefix("⚠ ")?,
        Some(_) => return None,
        None => text.trim_start_matches(['⚠', '\u{fe0f}']).trim_start(),
    };
    ["agent executor error: ", "failed to construct executor: "]
        .iter()
        .any(|start| error.starts_with(start))
        .then_some(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, kind: &str, input: Value, output: Value) -> (String, Value) {
        let update = json!({"name": name, "kind": kind, "title": "t", "status": "completed",
                            "rawInput": input, "rawOutput": output});
        let snapshot = tools::merge("call_1", &update, None);
        (Antigravity::default().call(&snapshot, &["paseo".into()])).expect("named")
    }

    #[test]
    fn persistence_ids_are_as_they_were() {
        let id = persistence_id("e5cf1e2d");
        assert_eq!(
            id,
            r#"plugin:{"version":1,"data":{"conversationId":"e5cf1e2d"}}"#
        );
        assert_eq!(conversation_id(&id).as_deref(), Some("e5cf1e2d"));
        assert_eq!(conversation_id("bare-id").as_deref(), Some("bare-id"));
        assert_eq!(conversation_id("plugin:{}"), None);
        assert_eq!(conversation_id(""), None);
    }

    #[test]
    fn agys_own_tools_say_what_they_did() {
        assert_eq!(
            call(
                "run_command",
                "execute",
                json!({"CommandLine": "exit 3", "toolSummary": "Run exit 3"}),
                json!({"output": "Command exited with code 3.", "exit_code": 3})
            ),
            (
                "run_command".into(),
                json!({"type": "shell", "command": "exit 3",
                       "output": "Command exited with code 3.", "exitCode": 3})
            )
        );
        assert_eq!(
            call(
                "edit_file",
                "edit",
                json!({"Path": "/w/a", "Target": "two", "Replacement": "three"}),
                json!({})
            )
            .1,
            json!({"type": "edit", "filePath": "/w/a", "oldString": "two", "newString": "three"})
        );
        assert_eq!(
            call(
                "write_file",
                "edit",
                json!({"Path": "/w/a", "Content": "one\n", "Overwrite": true}),
                json!({})
            )
            .1,
            json!({"type": "write", "filePath": "/w/a", "content": "one\n"})
        );
        assert_eq!(
            call(
                "read_file",
                "read",
                json!({"Path": "/w/a", "StartLine": 5, "EndLine": 9}),
                json!("5: x")
            )
            .1,
            json!({"type": "read", "filePath": "/w/a", "content": "5: x", "offset": 5, "limit": 5})
        );
        assert_eq!(
            call(
                "invoke_subagent",
                "other",
                json!({"Prompt": "2+2?", "Role": "Counter", "TypeName": "self"}),
                Value::Null
            )
            .1,
            json!({"type": "sub_agent", "subAgentType": "self", "description": "2+2?", "log": ""})
        );
        let (name, detail) = call("wait", "other", json!({"Seconds": 5}), json!("ok"));
        assert_eq!(
            (name.as_str(), &detail["type"]),
            ("wait", &json!("unknown")),
            "{detail}"
        );
    }

    #[test]
    fn an_mcp_call_is_named_by_its_server_and_tool() {
        let eager = call(
            "mcp_paseo_list_agents",
            "other",
            json!({"fleet": true, "toolSummary": "List agents"}),
            json!("{\"agents\":[]}"),
        );
        assert_eq!(eager.0, "mcp__paseo__list_agents");
        assert_eq!(eager.1["input"], json!({"fleet": true}));
        let lazy = call(
            "call_mcp_tool",
            "other",
            json!({"ServerName": "github", "ToolName": "search", "Arguments": {"q": "x"}}),
            json!("2 hits"),
        );
        assert_eq!(
            lazy,
            (
                "mcp__github__search".into(),
                json!({"type": "unknown", "input": {"q": "x"}, "output": {"output": "2 hits"}})
            )
        );
        // One of a server Burrow does not know keeps agy's name.
        let other = call("mcp_a_b_c", "other", json!({}), Value::Null);
        assert_eq!(other.0, "mcp_a_b_c");
    }

    #[test]
    fn a_subagents_calls_are_not_the_conversations() {
        let agy = Antigravity::default();
        assert!(agy.shows_call("call_13866106924430088192"));
        assert!(!agy.shows_call("dde70622-bb07-4618-a79a-c34a5aea42f8:call_1"));
    }

    #[test]
    fn an_internal_failure_told_as_text_is_one() {
        let error = "agent executor error: model stream ended";
        assert_eq!(executor_error(&format!("\n⚠ {error}\n")), Some(error));
        assert_eq!(
            executor_error(&format!("Looking.\n⚠ {error}\n")),
            Some(error)
        );
        assert_eq!(executor_error(error), Some(error));
        assert_eq!(executor_error(&format!("⚠\u{fe0f} {error}")), Some(error));
        assert_eq!(
            executor_error(&format!("The log says:\n{error}\n")),
            None,
            "a quote"
        );
        assert_eq!(executor_error(&format!("\n⚠ {error}\nFixed it.")), None);
        assert_eq!(executor_error("DONE"), None);
    }

    #[test]
    fn the_session_is_told_the_system_prompt_and_which_tools_to_load() {
        let server = McpServer {
            name: "paseo".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: Vec::new(),
            stdio: None,
        };
        let agy = Antigravity {
            system_prompt: Some("Be brief.".into()),
        };
        assert_eq!(
            agy.session_meta(&[server]),
            Some(json!({"antigravity": {"eagerMcpServers": ["paseo"],
                                        "systemPrompt": {"append": "Be brief."}}}))
        );
        assert_eq!(
            Antigravity::default().session_meta(&[]),
            Some(json!({"antigravity": {"eagerMcpServers": []}}))
        );
    }
}
