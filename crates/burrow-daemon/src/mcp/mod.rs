//! Paseo's agent tools over MCP: the `paseo` MCP server every Claude and
//! Codex agent gets (`mcp__paseo__create_agent`, `send_agent_prompt`,
//! `create_heartbeat`, …), as Paseo's daemon gives its agents.
//!
//! - **The catalogue is Paseo's own**, captured from Paseo 0.14.0's
//!   `tools/list` (`paseo-tools-*.json`, Apache-2.0, Copyright Mohamed
//!   Boudra), `send_agent_prompt`'s descriptions and behaviours taken again
//!   from 0.19.1's `tools/paseo-tools.ts:1393-1423`, `:2099-2117`. Its
//!   other changes since 0.14 are to inputs Burrow does not take yet
//!   (`archive_workspace`'s `force`, `create_agent`'s `background` and
//!   `systemPrompt`, `create_workspace`'s `metadata`), so those tools stay
//!   as captured. Names, titles, descriptions and input schemas are served as
//!   they are, so agents see what they would under Paseo. Agents get the
//!   agent-scoped catalogue, other clients the top-level one. Tools Burrow
//!   cannot do (terminals, workspace scripts, voice) are left out.
//! - **Only on loopback**, on a port of its own: agents run on this host,
//!   so the server is never on the LAN or a VPN, whatever Burrow's
//!   `--listen` says. rmcp checks `Host` against loopback too.
//! - **The caller is its token.** Each agent's server entry carries a
//!   bearer token of its own, which is what says who is calling, so an
//!   agent cannot act as another. (Paseo reads a `?callerAgentId=` anyone
//!   can write.) A client that is not an agent, which gets the top-level
//!   tools, sends the token Burrow keeps in `<home>/mcp-token`
//!   ([`TOKEN_FILE`]), readable by the user alone; a request with no token,
//!   or one Burrow did not issue, is refused.
//! - **Results** carry `structuredContent` and, for the model, a text with
//!   the counts and ids of its lists and then the JSON, as Paseo's
//!   `addModelVisibleStructuredContent` writes it.
//!
//! The handlers are [`tools`]; finish notices are [`finish`].

pub mod bridge;
pub mod finish;
pub mod tools;

use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::task::{Context, Poll};

use burrow_provider::{McpServer, StdioCommand};
use hyper::body::{Body, Bytes, Frame, SizeHint};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, SubscriptionFilter,
    Tool,
};
use rmcp::service::{RequestContext, SubscriptionContext};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::daemon::Daemon;

/// The name agents know the server by.
pub const SERVER_NAME: &str = "paseo";

/// The file in Burrow's home with the token a top-level client sends.
pub const TOKEN_FILE: &str = "mcp-token";

/// Paseo 0.14.0's `tools/list`, for agents and for other clients.
const AGENT_CATALOGUE: &str = include_str!("paseo-tools-agent.json");
const TOP_LEVEL_CATALOGUE: &str = include_str!("paseo-tools-top-level.json");

static AGENT_TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| served(AGENT_CATALOGUE));
static TOP_LEVEL_TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| served(TOP_LEVEL_CATALOGUE));

/// The tools of `catalogue` that Burrow has handlers for, in its order,
/// with [`burrows_own`] changes.
fn served(catalogue: &str) -> Vec<Tool> {
    let listed: Value = serde_json::from_str(catalogue).expect("the embedded catalogue parses");
    (listed["tools"].as_array().into_iter().flatten())
        .filter(|tool| (tool["name"].as_str()).is_some_and(|name| tools::NAMES.contains(&name)))
        .map(|tool| burrows_own(tool.clone()))
        .filter_map(|tool| serde_json::from_value(tool).ok())
        .collect()
}

/// Where Burrow's tools do more than Paseo's, so say so. `send_agent_prompt`
/// is Paseo 0.19.1's as it is: its steer default, queue fallback and
/// answer at admission are Burrow's too.
pub fn burrows_own(mut tool: Value) -> Value {
    if tool["name"] == "list_agents" {
        tool["description"] = LIST_AGENTS_DESCRIPTION.into();
        tool["inputSchema"]["properties"]["verbose"] = serde_json::json!({
            "description": "The full snapshots (every field and all labels), not the compact ones.",
            "type": "boolean",
        });
        tool["inputSchema"]["properties"]["workspaceLabels"] = serde_json::json!({
            "description": WORKSPACE_LABELS_DESCRIPTION,
            "type": "array",
            "items": {"type": "string", "minLength": 1},
        });
        tool["inputSchema"]["properties"]["fleet"] = serde_json::json!({
            "description": FLEET_DESCRIPTION,
            "type": "boolean",
        });
        // Paseo caps one daemon's list at 200; a fleet's can be longer, and
        // a list cut short says to pass a larger limit, so allow one.
        tool["inputSchema"]["properties"]["limit"]["maximum"] = LIST_LIMIT_MAX.into();
        tool["inputSchema"]["properties"]["limit"]["description"] = LIMIT_DESCRIPTION.into();
    }
    tool
}

/// The largest `limit` `list_agents` advertises: a whole fleet's.
const LIST_LIMIT_MAX: u64 = 5_000;

const LIMIT_DESCRIPTION: &str = "The most agents to list (default 50). The answer's total says how many matched; a list cut short carries a note.";

const LIST_AGENTS_DESCRIPTION: &str = "List recent agents as compact metadata: each with shortId, host (on a fleet list), title, status (idle for an agent whose CLI is stopped: it resumes on its next prompt; archived for an archived one), attention (the reason it needs it), model as provider/model, workspaceLabels, its own human labels (paseo.* and crusteo.* keys are hidden) and updated as a short age; null and empty fields are left out. verbose: true returns the full snapshots, with each agent's id. Address an agent by its shortId, or its name, anywhere an agent id is taken: send_agent_prompt, get_agent_status, get_agent_activity, cancel_agent and respond_to_permission take it, wherever the agent runs.";

const FLEET_DESCRIPTION: &str = "List every host's agents, through this host's Reef, each with its host; every directory unless cwd is given. Needs messaging between hosts turned on in the Reef.";

const WORKSPACE_LABELS_DESCRIPTION: &str = "Only agents whose workspace has every one of these labels (names as the app shows them, any case). Without cwd, looks in every directory rather than the caller's. Each agent listed carries its workspaceLabels.";

/// An agent's activity as `get_agent_activity` shows it, one line or more
/// per timeline item: what `burrow logs` prints too.
pub fn activity_lines(items: &[&fleet::timeline::Item], cwd: &str) -> Vec<String> {
    tools::curate(items, cwd)
}

/// What a caller is offered now: Paseo's catalogue, then Find's tools
/// ([`crate::find`]) while a routing-enabled Reef offers Find (`fleet_ask`
/// only when it offers Ask).
pub fn listed(daemon: &Daemon, agent: bool) -> Vec<Tool> {
    let mut tools = catalogue(agent).to_vec();
    if crate::find::offered(daemon) {
        let find = crate::find::tools(crate::find::ask_offered(daemon));
        tools.extend(
            find.into_iter()
                .filter_map(|tool| serde_json::from_value(tool).ok()),
        );
    }
    tools
}

/// Paseo's catalogue as a caller sees it.
pub fn catalogue(agent: bool) -> &'static [Tool] {
    if agent {
        &AGENT_TOOLS
    } else {
        &TOP_LEVEL_TOOLS
    }
}

/// A new token: 256 random bits as hex.
fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// The server's address and the tokens it issued.
#[derive(Default)]
pub struct Mcp {
    url: OnceLock<String>,
    /// Token to agent, and agent to token.
    tokens: Mutex<(HashMap<String, String>, HashMap<String, String>)>,
    /// What a client that is not an agent sends; made when the server starts.
    top_level: OnceLock<String>,
}

impl Mcp {
    /// `http://127.0.0.1:<port>/mcp`, once it listens.
    pub fn url(&self) -> Option<&str> {
        self.url.get().map(String::as_str)
    }

    /// The agent's token, made the first time it is asked for.
    pub fn token(&self, agent_id: &str) -> String {
        let mut tokens = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(token) = tokens.1.get(agent_id) {
            return token.clone();
        }
        let token = new_token();
        tokens.0.insert(token.clone(), agent_id.to_string());
        tokens.1.insert(agent_id.to_string(), token.clone());
        token
    }

    /// Drops the agent's token, so it no longer calls as the agent: for an
    /// agent deleted or archived. One brought back gets a new token.
    pub fn forget(&self, agent_id: &str) {
        let mut tokens = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(token) = tokens.1.remove(agent_id) {
            tokens.0.remove(&token);
        }
    }

    /// The token a client that is not an agent sends, the one in
    /// [`TOKEN_FILE`], once the server has started.
    pub fn top_level_token(&self) -> Option<&str> {
        self.top_level.get().map(String::as_str)
    }

    fn agent(&self, token: &str) -> Option<String> {
        let tokens = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        tokens.0.get(token).cloned()
    }

    /// Whether `token` is [`Self::top_level_token`], compared in constant
    /// time.
    fn is_top_level(&self, token: &str) -> bool {
        self.top_level_token().is_some_and(|own| same(own, token))
    }
}

/// Whether two tokens are equal, in time that does not depend on where they
/// differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |different, (x, y)| different | (x ^ y))
            == 0
}

/// A token that is the whole of a token file, as Burrow writes one: long
/// enough to guess nothing, and plain enough to sit in a header.
fn valid_token(text: &str) -> bool {
    text.len() >= 32
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The top-level token of the Burrow with `home`: the one in its
/// [`TOKEN_FILE`] if that holds a good one, kept across restarts so a script
/// that read it keeps working, else a new one written there. The file is
/// readable by its user alone (on Unix; Windows keeps the profile's own
/// permissions). Without a home, or if the file cannot be written, the token
/// is only in memory: no client can have it, which is as safe as it gets.
pub fn load_top_level_token(home: Option<&Path>) -> String {
    let Some(path) = home.map(|home| home.join(TOKEN_FILE)) else {
        return new_token();
    };
    if let Ok(text) = std::fs::read_to_string(&path) {
        let text = text.trim();
        if valid_token(text) {
            // As Burrow wrote it, whatever has happened to the file since.
            if let Err(err) = restrict(&path) {
                warn!(path = %path.display(), %err, "cannot make the MCP token file private");
            }
            return text.to_string();
        }
    }
    let token = new_token();
    match write_private(&path, &token) {
        Ok(()) => info!(path = %path.display(), "wrote the MCP token for top-level clients"),
        Err(err) => warn!(
            path = %path.display(), %err,
            "cannot write the MCP token file; no client but agents can use the agent tools"
        ),
    }
    token
}

/// Writes `text` to `path` readable by the user alone from the first byte,
/// by writing a file beside it and renaming that over it.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("new");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    restrict(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)
}

/// Mode 0600 on Unix; nothing on Windows.
fn restrict(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// The MCP servers an agent's CLI gets: Burrow's own, as `paseo`, once it
/// listens.
pub fn servers_for(daemon: &Daemon, agent_id: &str) -> Vec<McpServer> {
    let Some(url) = daemon.mcp.url() else {
        return Vec::new();
    };
    let token = daemon.mcp.token(agent_id);
    // For agents that take only stdio servers: this binary's bridge.
    let stdio = std::env::current_exe().ok().map(|exe| StdioCommand {
        command: exe.to_string_lossy().into_owned(),
        args: vec!["mcp-bridge".into()],
        env: vec![
            ("BURROW_MCP_URL".into(), url.to_string()),
            ("BURROW_MCP_TOKEN".into(), token.clone()),
        ],
    });
    vec![McpServer {
        name: SERVER_NAME.into(),
        url: url.to_string(),
        headers: vec![("Authorization".into(), format!("Bearer {token}"))],
        stdio,
    }]
}

/// Who is calling, as the transport layer found it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Caller {
    /// A client of its own, given the top-level tools: one that sent the
    /// token in [`TOKEN_FILE`].
    TopLevel,
    Agent(String),
    /// No token, and a Burrow that wants one.
    NoToken,
    /// A token Burrow did not issue.
    Refused,
}

#[derive(Clone)]
struct Handler {
    daemon: Arc<Daemon>,
}

/// Who a request is from. One the transport did not look at is nobody.
fn caller(context: &RequestContext<RoleServer>) -> Caller {
    (context.extensions.get::<http::request::Parts>())
        .and_then(|parts| parts.extensions.get::<Caller>().cloned())
        .unwrap_or(Caller::Refused)
}

/// Why a request is turned away: `None` for a caller that may use the tools.
fn turned_away(caller: &Caller) -> Option<ErrorData> {
    match caller {
        Caller::TopLevel | Caller::Agent(_) => None,
        Caller::NoToken => Some(ErrorData::invalid_request(
            format!(
                "this server needs a token: send the one Burrow keeps in {TOKEN_FILE} in its \
                 state directory as \"Authorization: Bearer <token>\""
            ),
            None,
        )),
        Caller::Refused => Some(ErrorData::invalid_request(
            "this token was not issued by Burrow",
            None,
        )),
    }
}

/// Who a request is from, given the `Authorization` header it came with.
fn identify(daemon: &Daemon, headers: &http::HeaderMap) -> Caller {
    match bearer(headers) {
        None => Caller::NoToken,
        Some(token) => match daemon.mcp.agent(token) {
            Some(agent) => Caller::Agent(agent),
            None if daemon.mcp.is_top_level(token) => Caller::TopLevel,
            None => Caller::Refused,
        },
    }
}

/// Told to every agent with the tools, since none would guess it
/// ([`crate::reply_images`]).
const PICTURES: &str = "The person you work for reads your replies as Markdown, in an app that \
    shows pictures. To show one, such as a chart you made or a screenshot you took, put its file \
    in your reply: ![what it shows](/absolute/path.png). It can be a PNG, JPEG, GIF or WebP of up \
    to 8 MB, in your working folder or the temporary folder.";

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        // Paseo's server names itself so.
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        )
        .with_server_info(Implementation::new("agent-mcp", "2.0.0"))
        .with_instructions(PICTURES)
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        let mut filter = SubscriptionFilter::new();
        if requested.tools_list_changed == Some(true) {
            filter.tools_list_changed = Some(true);
        }
        Some(filter)
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        if context.accepted().tools_list_changed != Some(true) {
            context.cancelled().await;
            return Ok(());
        }
        let mut changes = self.daemon.router.subscribe_find_changes();
        loop {
            tokio::select! {
                _ = context.cancelled() => return Ok(()),
                changed = changes.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    if context.sink().notify_tool_list_changed().await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let caller = caller(&context);
        if let Some(error) = turned_away(&caller) {
            return Err(error);
        }
        let listed = serde_json::json!({
            "tools": listed(&self.daemon, matches!(caller, Caller::Agent(_)))
        });
        serde_json::from_value(listed).map_err(|e| ErrorData::internal_error(e.to_string(), None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let caller = caller(&context);
        if let Some(error) = turned_away(&caller) {
            return Err(error);
        }
        let caller = match caller {
            Caller::Agent(id) => Some(id),
            _ => None,
        };
        let name = request.name.to_string();
        if matches!(
            name.as_str(),
            crate::find::SEARCH_TOOL | crate::find::ASK_TOOL
        ) && !crate::find::offered(&self.daemon)
        {
            return Ok(result(Err(
                "Find needs Reef with routing on; none is connected right now".into(),
            ))
            .into());
        }
        if !listed(&self.daemon, caller.is_some())
            .iter()
            .any(|t| t.name == name)
        {
            return Ok(result(Err(format!("Paseo tool not found: {name}"))).into());
        }
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        debug!(tool = name, caller = ?caller, "mcp tool call");
        let outcome = tools::call(&self.daemon, caller.as_deref(), &name, arguments).await;
        Ok(result(outcome).into())
    }
}

/// A tool's outcome as MCP returns it: an error as its text, a result as
/// structured content with Paseo's model-visible text.
fn result(outcome: Result<Value, String>) -> CallToolResult {
    match outcome {
        Ok(value) => {
            let mut result = CallToolResult::success(vec![ContentBlock::text(model_text(&value))]);
            result.structured_content = Some(value);
            result
        }
        Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
    }
}

/// Paseo's `formatStructuredContentForModel`: `<key>_count=N` (and
/// `<key>_ids=…` when every item has an id) for each list, then the JSON.
/// Agent and Find hit lists stay compact instead of pretty-printed, and an
/// agents list carries short ids when present.
fn model_text(value: &Value) -> String {
    let compact = value.get("agents").is_some_and(Value::is_array)
        || value.get("hits").is_some_and(Value::is_array);
    let json = match compact {
        true => serde_json::to_string(value).unwrap_or_default(),
        false => serde_json::to_string_pretty(value).unwrap_or_default(),
    };
    let Value::Object(fields) = value else {
        return json;
    };
    let mut summary = Vec::new();
    for (key, items) in fields {
        let Some(items) = items.as_array() else {
            continue;
        };
        summary.push(format!("{key}_count={}", items.len()));
        let ids: Vec<&str> = (items.iter())
            .filter_map(|item| {
                item.get("shortId")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
            })
            .filter(|id| !id.is_empty())
            .collect();
        if !ids.is_empty() && ids.len() == items.len() {
            summary.push(format!("{key}_ids={}", ids.join(",")));
        }
    }
    if summary.is_empty() {
        json
    } else {
        format!("{}\n\n{json}", summary.join("\n"))
    }
}

/// Serves the tools on a loopback port of its own until shutdown. Its
/// address is [`Mcp::url`] from then on.
pub async fn serve(
    daemon: Arc<Daemon>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    // Before anything can connect: a request is told apart by it.
    let _ = (daemon.mcp.top_level).set(load_top_level_token(daemon.config.home.as_deref()));
    let _ = daemon.mcp.url.set(format!("http://{address}/mcp"));
    info!(%address, "agent tools (MCP) on http://{address}/mcp");
    let mut config = StreamableHttpServerConfig::default();
    // One request, one answer: tool calls carry no session.
    config.legacy_session_mode = false;
    config.json_response = true;
    let factory = {
        let daemon = daemon.clone();
        move || {
            Ok(Handler {
                daemon: daemon.clone(),
            })
        }
    };
    let service =
        StreamableHttpService::new(factory, Arc::new(NeverSessionManager::default()), config);
    Ok(tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = shutdown.changed() => return,
            };
            let Ok((stream, _)) = accepted else {
                continue;
            };
            let (daemon, service, shutdown) = (daemon.clone(), service.clone(), shutdown.clone());
            tokio::spawn(async move {
                let handle = hyper::service::service_fn(move |mut request| {
                    let caller = identify(&daemon, request.headers());
                    request.extensions_mut().insert(caller.clone());
                    let daemon = daemon.clone();
                    let mut service = service.clone();
                    let shutdown = shutdown.clone();
                    async move {
                        if request.method() == http::Method::GET {
                            return Ok(sse_notifications(
                                &daemon,
                                &caller,
                                request.headers(),
                                shutdown,
                            ));
                        }
                        tower_service::Service::call(&mut service, request)
                            .await
                            .map(|response| response.map(McpBody::Inner))
                    }
                });
                let io = hyper_util::rt::TokioIo::new(stream);
                if let Err(err) = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, handle)
                    .await
                {
                    debug!(%err, "mcp connection ended");
                }
            });
        }
    }))
}

struct SseBody(tokio::sync::mpsc::Receiver<Bytes>);

impl Body for SseBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.0.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

enum McpBody<B> {
    Inner(B),
    Sse(SseBody),
    Text(Option<Bytes>),
}

impl<B> Body for McpBody<B>
where
    B: Body<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            McpBody::Inner(body) => Pin::new(body).poll_frame(cx),
            McpBody::Sse(sse) => Pin::new(sse).poll_frame(cx).map_err(|never| match never {}),
            McpBody::Text(text) => Poll::Ready(text.take().map(|bytes| Ok(Frame::data(bytes)))),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            McpBody::Inner(body) => body.is_end_stream(),
            McpBody::Sse(_) => false,
            McpBody::Text(text) => text.is_none(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            McpBody::Inner(body) => body.size_hint(),
            McpBody::Sse(_) => SizeHint::default(),
            McpBody::Text(Some(bytes)) => SizeHint::with_exact(bytes.len() as u64),
            McpBody::Text(None) => SizeHint::with_exact(0),
        }
    }
}

fn loopback_host(headers: &http::HeaderMap) -> bool {
    let Some(raw) = headers.get(http::header::HOST) else {
        return true;
    };
    let Ok(host) = raw.to_str() else {
        return false;
    };
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
            _ => host,
        }
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1"
    )
}

fn text_response<B>(status: http::StatusCode, body: Bytes) -> http::Response<McpBody<B>> {
    http::Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain")
        .body(McpBody::Text(Some(body)))
        .expect("valid response")
}

/// Streams `notifications/tools/list_changed` over SSE on `GET /mcp` whenever
/// Find availability changes.
fn sse_notifications<B>(
    daemon: &Daemon,
    caller: &Caller,
    headers: &http::HeaderMap,
    mut shutdown: watch::Receiver<bool>,
) -> http::Response<McpBody<B>> {
    if !loopback_host(headers) {
        return text_response(
            http::StatusCode::FORBIDDEN,
            Bytes::from_static(b"Forbidden: Host not allowed"),
        );
    }
    if let Some(error) = turned_away(caller) {
        return text_response(
            http::StatusCode::UNAUTHORIZED,
            Bytes::from(error.message.to_string()),
        );
    }
    let accepts_sse = headers
        .get(http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));
    if !accepts_sse {
        return text_response(
            http::StatusCode::NOT_ACCEPTABLE,
            Bytes::from_static(b"Not Acceptable: Client must accept text/event-stream"),
        );
    }
    let mut changes = daemon.router.subscribe_find_changes();
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let _ = tx.try_send(Bytes::from_static(b": connected\n\n"));
    tokio::spawn(async move {
        let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(15));
        keepalive.tick().await;
        loop {
            tokio::select! {
                changed = changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let msg = Bytes::from_static(
                        b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
                    );
                    if tx.send(msg).await.is_err() {
                        break;
                    }
                }
                _ = keepalive.tick() => {
                    if tx.send(Bytes::from_static(b": keep-alive\n\n")).await.is_err() {
                        break;
                    }
                }
                _ = shutdown.changed() => break,
                _ = tx.closed() => break,
            }
        }
    });
    http::Response::builder()
        .status(http::StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "text/event-stream")
        .header(http::header::CACHE_CONTROL, "no-cache")
        .body(McpBody::Sse(SseBody(rx)))
        .expect("valid response")
}

fn bearer(headers: &http::HeaderMap) -> Option<&str> {
    let value = headers.get(http::header::AUTHORIZATION)?.to_str().ok()?;
    value.strip_prefix("Bearer ").map(str::trim)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("burrow-mcp-{name}-{}", crate::ids::agent_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_top_level_token_is_written_private_and_kept_across_restarts() {
        let home = scratch("token");
        let path = home.join(TOKEN_FILE);
        let first = load_top_level_token(Some(&home));
        assert!(valid_token(&first) && first.len() == 64, "{first}");
        // Just the token: nothing for a script to trim, nothing to leak into
        // a header.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        assert!(!home.join("mcp-token.new").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            // A file made readable since is made private again, token kept.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(load_top_level_token(Some(&home)), first);
            assert_eq!(mode(&path), 0o600);
        }
        // A script's trailing newline does no harm.
        std::fs::write(&path, format!("{first}\n")).unwrap();
        assert_eq!(load_top_level_token(Some(&home)), first);
        // Anything else is replaced: too short, or not a token.
        for bad in [
            "",
            "short",
            "has a space in it and is long enough to be a token ok",
        ] {
            std::fs::write(&path, bad).unwrap();
            let made = load_top_level_token(Some(&home));
            assert!(valid_token(&made) && made != first, "{bad:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), made);
        }
        // Without a home, one in memory that no one else can have; and a home
        // that cannot be written still gives a working token.
        let a = load_top_level_token(None);
        assert!(valid_token(&a) && a != load_top_level_token(None));
        let file = home.join("not-a-directory");
        std::fs::write(&file, "x").unwrap();
        assert!(valid_token(&load_top_level_token(Some(&file))));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd") && !same("abc", "ab") && !same("", "a"));
        assert!(valid_token(&new_token()));
        assert!(!valid_token(&"a".repeat(31)) && valid_token(&"a".repeat(32)));
        assert!(!valid_token(&format!("{}\r\nx: y", "a".repeat(32))));
    }

    fn headers(authorization: Option<&str>) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        if let Some(value) = authorization {
            headers.insert(http::header::AUTHORIZATION, value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn a_caller_is_its_token_and_one_with_none_is_turned_away() {
        let strict = Daemon::new(crate::Config::ephemeral());
        let _ = strict.mcp.top_level.set("t".repeat(64));
        let agent = strict.mcp.token("agt_1");
        let top = "t".repeat(64);
        let who =
            |daemon: &Daemon, header: Option<String>| identify(daemon, &headers(header.as_deref()));
        // An agent is its own token, and the client's is the file's.
        assert_eq!(
            who(&strict, Some(format!("Bearer {agent}"))),
            Caller::Agent("agt_1".into())
        );
        assert_eq!(
            who(&strict, Some(format!("Bearer {top}"))),
            Caller::TopLevel
        );
        // Neither: no token at all, or one that no one was given, or one that
        // only looks like the file's.
        assert_eq!(who(&strict, None), Caller::NoToken);
        assert_eq!(who(&strict, Some("Bearer made-up".into())), Caller::Refused);
        assert_eq!(
            who(&strict, Some(format!("Bearer {}x", &top[..63]))),
            Caller::Refused
        );
        assert_eq!(who(&strict, Some(format!("Basic {top}"))), Caller::NoToken);
        // A forgotten agent's token is no one's, and the agent gets a new one.
        strict.mcp.forget("agt_1");
        assert_eq!(
            who(&strict, Some(format!("Bearer {agent}"))),
            Caller::Refused
        );
        assert_ne!(strict.mcp.token("agt_1"), agent);
        // Who may use the tools, and what the others are told.
        assert!(turned_away(&Caller::TopLevel).is_none());
        assert!(turned_away(&Caller::Agent("a".into())).is_none());
        let none = turned_away(&Caller::NoToken).unwrap().message.to_string();
        assert!(
            none.contains("mcp-token") && none.contains("Bearer"),
            "{none}"
        );
        assert!(
            turned_away(&Caller::Refused)
                .unwrap()
                .message
                .contains("not issued")
        );
    }

    #[test]
    fn the_model_sees_counts_and_ids_then_the_json() {
        let value = serde_json::json!({"workspaces": [{"id": "a"}, {"id": "b"}], "total": 2});
        let text = model_text(&value);
        assert!(
            text.starts_with("workspaces_count=2\nworkspaces_ids=a,b\n\n{"),
            "{text}"
        );
        assert_eq!(
            model_text(&serde_json::json!({"success": true})),
            "{\n  \"success\": true\n}"
        );
        let hits_text = model_text(&serde_json::json!({
            "hits": [{"agent_id": "agt_1", "snippet": "hello"}]
        }));
        assert!(
            hits_text.starts_with("hits_count=1\n\n{\"hits\":[{"),
            "{hits_text}"
        );
    }
}
