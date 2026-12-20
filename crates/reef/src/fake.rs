//! A small in-process Paseo daemon, for tests and the `--demo` fleet. It
//! speaks enough of protocol v1 for Reef: hello, `server_info`, the
//! directory reads with subscriptions, timeline subscriptions and paged
//! timeline reads, a providers snapshot, pushes the caller makes, and the
//! writes Reef's actions send (permission answers, cancel, send,
//! archive, create, delete, label assignments, and model, effort and
//! mode changes), which it records whole.
//! Given usage reports, it says it has usage sources and
//! answers `usage.list_reports.request` as a daemon does: one update per
//! report, then the response. It answers any other request with
//! `rpc_error` and records that too, so a test can prove exactly what the
//! Reef sent. Told to, it has Paseo 0.12's background workspaces: it says
//! so in `server_info`, and leaves them and their agents out of reads and
//! pushes for a client that does not send `includeBackground`. Told to, it
//! keeps Paseo 0.19's host queue: a send to a running agent with
//! `activeTurnBehavior: "queue"` waits there, `agent.queue.sync`,
//! `promote` and `withdraw` serve it with `agent.queue.update`s, and a
//! turn's end sends the first waiting message.
//! [`FakeFeed`] is a usage feed to go with it.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// One timeline row as the daemon serves it, projected.
#[derive(Debug, Clone)]
struct Row {
    seq: u64,
    entry: Value,
}

#[derive(Default)]
struct Socket {
    tx: Option<mpsc::UnboundedSender<String>>,
    agents_sub: Option<String>,
    workspaces_sub: Option<String>,
    events_sub: Option<String>,
    timeline_subs: Vec<(String, Vec<String>)>,
    /// Queue subscriptions: id and whose queue.
    queue_subs: Vec<(String, String)>,
    /// The directory subscriptions asked for background workspaces.
    include_background: bool,
}

/// An agent's queue as Paseo 0.19.1's host keeps it: its messages in
/// order (each a `QueuedAgentMessagePayload`), and the sequence of its
/// last change.
#[derive(Default)]
struct HostQueue {
    items: Vec<Value>,
    head: u64,
    next_item: u64,
}

#[derive(Default)]
struct State {
    server_id: String,
    workspaces: BTreeMap<String, Value>,
    /// Label definitions: name and colour.
    labels: Vec<Value>,
    agents: BTreeMap<String, Value>,
    timelines: HashMap<String, Vec<Row>>,
    epoch: String,
    sockets: HashMap<u64, Socket>,
    next_socket: u64,
    next_sub: u64,
    /// Every request type received, in order.
    requests: Vec<String>,
    /// Requests it refused: anything but the reads and writes it knows.
    refused: Vec<Value>,
    /// The writes it served, whole.
    writes: Vec<Value>,
    /// Each agent's current turn id.
    turns: HashMap<String, String>,
    next_turn: u64,
    /// Client ids that said hello.
    clients: Vec<String>,
    /// Sends to refuse next, as a busy daemon would.
    fail_sends: usize,
    /// Model, effort and mode changes to refuse next.
    fail_settings: usize,
    /// Hold replies to sends until released, as a slow daemon would.
    hold_sends: bool,
    /// `fetch_agent_request` is recorded and not answered, so the caller
    /// times out. A host whose link is up but does not answer one agent.
    hold_agent_fetches: bool,
    held: Vec<(mpsc::UnboundedSender<String>, String)>,
    /// Usage reports, as `usage.list_reports.update` payloads carry them;
    /// None for a daemon without usage sources.
    usage_reports: Option<Vec<Value>>,
    /// The providers snapshot's entries, in Paseo's plain encoding.
    providers: Vec<Value>,
    /// Agents and workspaces it made, for their ids.
    created: u64,
    /// Advertises `backgroundWorkspaces` and hides them unless asked.
    background_workspaces: bool,
    /// Advertises Paseo 0.19's `providerSwitching` and serves the switch.
    provider_switching: bool,
    /// Advertises Paseo 0.19's `agentMessageQueue`: a send with
    /// `activeTurnBehavior: "queue"` to a running agent waits in its queue,
    /// served by `agent.queue.*`, and goes when the turn ends.
    message_queue: bool,
    /// By agent id.
    queues: HashMap<String, HostQueue>,
    /// Queue syncs to refuse next (`rpc_error`), as a busy host would.
    fail_queue_syncs: usize,
    /// The error the next queue sync answers with, as for an archived agent.
    refuse_queue_sync: Option<String>,
    /// The next queue sync is answered with changes up to a head older than
    /// the cursor it was asked from, as an overtaken answer is.
    stale_queue_sync: bool,
    /// Updates on subscriptions nobody has, sent as the next queue sync is
    /// answered, before it.
    junk_during_sync: usize,
    /// The next change to a queue skips a sequence number, as a missed
    /// update leaves it.
    gap_next_change: bool,
    /// A message queued for an agent as the next sync of its queue is
    /// answered, its update sent first: the order a client can see them in.
    queue_during_sync: Option<(String, String, String)>,
    /// New connections are dropped, and the ones already open are closed.
    reject: bool,
    /// The directory reads received, whole.
    directory_reads: Vec<Value>,
    /// Image files on the host by path, mime type and base64, as
    /// `file_explorer_request` reads them.
    files: HashMap<String, (String, String)>,
}

/// A running fake daemon. Dropping it does not stop it; tests end with
/// their runtime.
#[derive(Clone)]
pub struct FakeDaemon {
    pub addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

fn session(message: Value) -> String {
    json!({ "type": "session", "message": message }).to_string()
}

impl FakeDaemon {
    /// Listens on an ephemeral port of 127.0.0.1.
    pub async fn start(server_id: &str) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State {
            server_id: server_id.to_string(),
            epoch: format!("epoch-{server_id}"),
            providers: providers(),
            ..Default::default()
        }));
        let daemon = Self { addr, state };
        let accepting = daemon.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let daemon = accepting.clone();
                tokio::spawn(async move { daemon.serve(stream).await });
            }
        });
        Ok(daemon)
    }

    pub fn endpoint(&self) -> String {
        self.addr.to_string()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Request types received so far.
    pub fn requests(&self) -> Vec<String> {
        self.lock().requests.clone()
    }

    /// Requests refused because they are not reads.
    pub fn refused(&self) -> Vec<Value> {
        self.lock().refused.clone()
    }

    pub fn clients(&self) -> Vec<String> {
        self.lock().clients.clone()
    }

    /// Closes every connection, as a daemon restart would.
    pub fn drop_connections(&self) {
        let mut state = self.lock();
        for socket in state.sockets.values_mut() {
            socket.tx = None;
        }
    }

    /// Drops every connection and refuses new ones, so a host stays down
    /// while its client redials.
    pub fn disconnect(&self) {
        let mut state = self.lock();
        state.reject = true;
        for socket in state.sockets.values_mut() {
            socket.tx = None;
        }
    }

    /// Defines a label and its colour, as Paseo's label list has it.
    pub fn add_label(&self, name: &str, color: &str) {
        let mut state = self.lock();
        if !state.labels.iter().any(|l| l["name"] == name) {
            state.labels.push(json!({ "name": name, "color": color }));
        }
    }

    pub fn add_workspace(&self, workspace: Value) {
        let id = workspace["id"].as_str().unwrap_or_default().to_string();
        self.lock().workspaces.insert(id, workspace);
    }

    /// Adds or replaces an agent and tells subscribed sockets.
    pub fn upsert_agent(&self, agent: Value) {
        let mut state = self.lock();
        let id = agent["id"].as_str().unwrap_or_default().to_string();
        state.agents.insert(id, agent.clone());
        push_agent(&state, &agent);
    }

    /// Keeps `agent` without telling sockets that watch the directory, as a
    /// push the link has not delivered yet.
    pub fn keep_agent(&self, agent: Value) {
        let id = agent["id"].as_str().unwrap_or_default().to_string();
        self.lock().agents.insert(id, agent);
    }

    /// When on, `fetch_agent_request` is recorded and not answered.
    pub fn hold_agent_fetches(&self, on: bool) {
        self.lock().hold_agent_fetches = on;
    }

    /// Changes some fields of an agent and pushes the result.
    pub fn patch_agent(&self, id: &str, fields: Value) {
        patch_agent(&mut self.lock(), id, fields);
    }

    /// Archives an agent as the daemon does: it leaves the active list, with a
    /// `remove` to those watching it, and is still there to read by id.
    pub fn archive_agent(&self, id: &str) {
        let mut state = self.lock();
        let Some(agent) = state.agents.get_mut(id) else {
            return;
        };
        agent["archivedAt"] = json!(fleet::clock::now_iso());
        push_removal(&state, id);
    }

    /// Deletes an agent as the daemon does: gone, with its timeline, and a
    /// `remove` to those watching it. An archived agent deleted says nothing
    /// to anyone, as Burrow's does.
    pub fn delete_agent(&self, id: &str) {
        let mut state = self.lock();
        let Some(agent) = state.agents.remove(id) else {
            return;
        };
        state.timelines.remove(id);
        if agent["archivedAt"].is_null() {
            push_removal(&state, id);
        }
    }

    /// Every write Reef sent, whole, in order.
    pub fn writes(&self) -> Vec<Value> {
        self.lock().writes.clone()
    }

    /// Gives the daemon usage sources with these reports (see
    /// [`usage_report`]). Set before Reef connects: the feature is in
    /// the hello's answer.
    pub fn set_usage_reports(&self, reports: Vec<Value>) {
        self.lock().usage_reports = Some(reports);
    }

    /// Makes it a Paseo 0.12 daemon with background workspaces. Set before
    /// Reef connects: the feature is in the hello's answer.
    pub fn set_background_workspaces(&self, on: bool) {
        self.lock().background_workspaces = on;
    }

    /// Makes it a Paseo 0.19 daemon that switches a chat's provider. Set
    /// before Reef connects, as the feature is in the hello's answer.
    pub fn set_provider_switching(&self, on: bool) {
        self.lock().provider_switching = on;
    }

    /// Makes it a Paseo 0.19 daemon that keeps agents' queues. Set before
    /// Reef connects, as the feature is in the hello's answer.
    pub fn set_message_queue(&self, on: bool) {
        self.lock().message_queue = on;
    }

    /// Puts a message in an agent's queue, as one sent from elsewhere
    /// (another agent, `sender` being its `QueuedMessageSender`).
    pub fn enqueue(&self, agent: &str, id: &str, text: &str, sender: Value) {
        enqueue(&mut self.lock(), agent, id, text, sender);
    }

    /// Refuses the next `count` queue syncs.
    pub fn fail_next_queue_syncs(&self, count: usize) {
        self.lock().fail_queue_syncs = count;
    }

    /// Answers the next queue sync with `error`.
    pub fn refuse_next_queue_sync(&self, error: &str) {
        self.lock().refuse_queue_sync = Some(error.into());
    }

    /// Answers the next queue sync with stale changes.
    pub fn stale_next_queue_sync(&self) {
        self.lock().stale_queue_sync = true;
    }

    /// Sends `count` updates on unknown subscriptions as the next queue
    /// sync is answered, before its answer.
    pub fn junk_during_next_queue_sync(&self, count: usize) {
        self.lock().junk_during_sync = count;
    }

    /// The next queue change skips a sequence number.
    pub fn gap_next_queue_change(&self) {
        self.lock().gap_next_change = true;
    }

    /// Queues a message (by `id`, with `text`) for `agent` as the next sync
    /// of its queue is answered: the answer has the queue before it, and
    /// its update goes out before the answer.
    pub fn queue_during_next_sync(&self, agent: &str, id: &str, text: &str) {
        self.lock().queue_during_sync = Some((agent.into(), id.into(), text.into()));
    }

    /// The texts waiting in an agent's queue, in order.
    pub fn queued(&self, agent: &str) -> Vec<String> {
        let state = self.lock();
        let items = state.queues.get(agent).map(|q| q.items.clone());
        (items.into_iter().flatten())
            .map(|item| item["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// The `fetch_workspaces_request`s and `fetch_agents_request`s received.
    pub fn directory_reads(&self) -> Vec<Value> {
        self.lock().directory_reads.clone()
    }

    /// Replaces the providers snapshot's entries (see [`providers`]).
    pub fn set_providers(&self, entries: Vec<Value>) {
        self.lock().providers = entries;
    }

    /// Replaces the providers, then tells sockets watching session events,
    /// as a Burrow does when a CLI changes under it.
    pub fn update_providers(&self, entries: Vec<Value>) {
        let mut state = self.lock();
        state.providers = entries.clone();
        for socket in state.sockets.values() {
            if let (Some(tx), Some(_)) = (&socket.tx, &socket.events_sub) {
                let _ = tx.send(session(json!({"type": "providers_snapshot_update",
                    "payload": {"entries": entries}})));
            }
        }
    }

    /// Puts an image file on the host, `data` in base64, for
    /// `file_explorer_request` to read.
    pub fn add_file(&self, path: &str, mime_type: &str, data: &str) {
        (self.lock().files).insert(path.to_string(), (mime_type.into(), data.into()));
    }

    /// The workspace as the daemon has it now.
    pub fn workspace(&self, id: &str) -> Option<Value> {
        self.lock().workspaces.get(id).cloned()
    }

    pub fn agent(&self, id: &str) -> Option<Value> {
        self.lock().agents.get(id).cloned()
    }

    /// Starts the timelines' history again under a new epoch, as a daemon
    /// does that lost it: cursors from before no longer hold.
    pub fn new_epoch(&self, epoch: &str) {
        self.lock().epoch = epoch.to_string();
    }

    /// Refuses the next `count` sends (`accepted: false`).
    pub fn fail_next_sends(&self, count: usize) {
        self.lock().fail_sends = count;
    }

    /// Refuses the next `count` model, effort or mode changes
    /// (`accepted: false`).
    pub fn fail_next_settings(&self, count: usize) {
        self.lock().fail_settings = count;
    }

    /// While on, replies to sends wait until [`Self::release_sends`]; the
    /// send itself (the turn starting, the echo) happens at once.
    pub fn hold_sends(&self, on: bool) {
        self.lock().hold_sends = on;
    }

    pub fn release_sends(&self) {
        let held = std::mem::take(&mut self.lock().held);
        for (tx, text) in held {
            let _ = tx.send(text);
        }
    }

    /// The agent's current turn id.
    pub fn current_turn(&self, agent: &str) -> String {
        self.lock()
            .turns
            .get(agent)
            .cloned()
            .unwrap_or_else(|| "foreground-turn-1".into())
    }

    /// Starts a turn the agent runs on its own, as an orchestrator does.
    pub fn start_turn(&self, agent: &str, at: &str) {
        let mut state = self.lock();
        state.next_turn += 1;
        let turn = format!("autonomous-turn-{}", 100 + state.next_turn);
        state.turns.insert(agent.to_string(), turn.clone());
        let event = json!({"type": "turn_started", "provider": "claude", "turnId": turn});
        push_stream(&state, agent, event, at, None);
        patch_agent(
            &mut state,
            agent,
            json!({"status": "running", "updatedAt": at,
                   "activeTurn": {"turnId": turn, "startedAt": at}}),
        );
    }

    /// Ends the agent's current turn with a reply, as a provider would.
    pub fn finish_turn(&self, agent: &str, at: &str, reply: &str) {
        let mut state = self.lock();
        let turn = state
            .turns
            .get(agent)
            .cloned()
            .unwrap_or_else(|| "foreground-turn-1".into());
        let item = json!({"type": "assistant_message", "text": reply, "messageId": format!("{turn}-reply")});
        stream_row(&mut state, agent, &turn, at, item);
        let event = json!({"type": "turn_completed", "provider": "claude", "turnId": turn});
        push_stream(&state, agent, event, at, None);
        // Ready to review, as a daemon marks a finished turn.
        patch_agent(
            &mut state,
            agent,
            json!({"status": "idle", "activeTurn": null, "updatedAt": at,
                   "requiresAttention": true, "attentionReason": "finished", "attentionTimestamp": at}),
        );
        // What waits in its queue goes next, the first message first.
        let next = (state.queues.get(agent)).and_then(|q| q.items.first().cloned());
        if let Some(next) = next {
            let id = next["id"].as_str().unwrap_or_default().to_string();
            dequeue(&mut state, agent, std::slice::from_ref(&id));
            start_with(&mut state, agent, at, &next);
        }
    }

    /// Adds a row to an agent's timeline without telling anyone, as
    /// history from before Reef connected.
    pub fn seed_row(&self, agent: &str, turn: &str, at: &str, item: Value) -> u64 {
        let mut state = self.lock();
        let rows = state.timelines.entry(agent.to_string()).or_default();
        let seq = rows.last().map_or(1, |r| r.seq + 1);
        rows.push(Row {
            seq,
            entry: json!({
                "provider": "claude", "item": item, "timestamp": at,
                "seqStart": seq, "seqEnd": seq,
                "sourceSeqRanges": [{ "startSeq": seq, "endSeq": seq }],
                "turnId": turn, "collapsed": [],
            }),
        });
        seq
    }

    /// Adds a row and streams it live to sockets watching the agent.
    /// Assistant text streams as the chunk given; the stored row holds
    /// the text so far, as the daemon's projection does.
    pub fn stream_row(&self, agent: &str, turn: &str, at: &str, item: Value) -> u64 {
        stream_row(&mut self.lock(), agent, turn, at, item)
    }

    /// A turn or permission event: no seq, straight to watchers.
    pub fn stream_event(&self, agent: &str, at: &str, event: Value) {
        push_stream(&self.lock(), agent, event, at, None);
    }

    async fn serve(self, stream: tokio::net::TcpStream) {
        if self.lock().reject {
            return;
        }
        let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (mut sink, mut frames) = socket.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let id = {
            let mut state = self.lock();
            if state.reject {
                return;
            }
            state.next_socket += 1;
            let id = state.next_socket;
            state.sockets.insert(
                id,
                Socket {
                    tx: Some(tx.clone()),
                    ..Default::default()
                },
            );
            id
        };
        let writer = tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        drop(tx);
        let mut hello = false;
        while let Some(Ok(frame)) = frames.next().await {
            let Message::Text(text) = frame else { continue };
            let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                continue;
            };
            let reply = {
                let mut state = self.lock();
                let Some(tx) = state.sockets.get(&id).and_then(|s| s.tx.clone()) else {
                    break;
                };
                match value["type"].as_str() {
                    Some("hello") if !hello => {
                        hello = true;
                        state
                            .clients
                            .push(value["clientId"].as_str().unwrap_or_default().to_string());
                        Some((
                            tx,
                            session(json!({"type": "status", "payload": {
                                "status": "server_info", "protocolVersion": 1,
                                "serverId": state.server_id, "hostname": state.server_id,
                                "version": "0.11.2-fake",
                                "features": {"ownedSubscriptions": true, "workspaceLabels": true,
                                             "usageSources": state.usage_reports.is_some(),
                                             "backgroundWorkspaces": state.background_workspaces,
                                             "providerSwitching": state.provider_switching,
                                             "agentMessageQueue": state.message_queue},
                            }})),
                        ))
                    }
                    Some("ping") => Some((tx, json!({"type": "pong"}).to_string())),
                    Some("session") if hello => {
                        // A usage read is answered in several messages:
                        // the reports first.
                        if value["message"]["type"] == "usage.list_reports.request" {
                            for report in state.usage_reports.iter().flatten() {
                                let _ = tx.send(session(json!({
                                    "type": "usage.list_reports.update",
                                    "payload": {"requestId": value["message"]["requestId"],
                                                "report": report},
                                })));
                            }
                        }
                        let reply = session(handle(&mut state, id, &value["message"]));
                        let kind = value["message"]["type"].as_str();
                        if state.hold_agent_fetches && kind == Some("fetch_agent_request") {
                            None
                        } else if state.hold_sends && kind == Some("send_agent_message_request") {
                            state.held.push((tx, reply));
                            None
                        } else {
                            Some((tx, reply))
                        }
                    }
                    _ => None,
                }
            };
            if let Some((tx, text)) = reply {
                let _ = tx.send(text);
            }
        }
        self.lock().sockets.remove(&id);
        writer.abort();
    }
}

/// Tells sockets watching the directory about an agent.
/// Whether a background workspace, or an agent in one, stays out of what a
/// socket is sent: Paseo 0.12 leaves them out unless the client asked.
fn hidden_from(state: &State, include_background: bool, workspace_id: &Value) -> bool {
    state.background_workspaces
        && !include_background
        && workspace_id
            .as_str()
            .and_then(|id| state.workspaces.get(id))
            .is_some_and(|w| w["background"] == true)
}

fn push_agent(state: &State, agent: &Value) {
    let project = project_of(state, agent);
    for socket in state.sockets.values() {
        if hidden_from(state, socket.include_background, &agent["workspaceId"]) {
            continue;
        }
        if let (Some(tx), Some(sub)) = (&socket.tx, &socket.agents_sub) {
            let _ = tx.send(session(json!({"type": "agent_update", "payload": {
                "kind": "upsert", "agent": agent, "project": project, "subscriptionId": sub,
            }})));
        }
    }
}

/// Tells sockets watching the directory about a workspace.
fn push_workspace(state: &State, workspace: &Value) {
    for socket in state.sockets.values() {
        if hidden_from(state, socket.include_background, &workspace["id"]) {
            continue;
        }
        if let (Some(tx), Some(sub)) = (&socket.tx, &socket.workspaces_sub) {
            let _ = tx.send(session(json!({"type": "workspace_update", "payload": {
                "kind": "upsert", "workspace": workspace, "subscriptionId": sub,
            }})));
        }
    }
}

/// Tells sockets watching the directory that an agent is gone.
fn push_removal(state: &State, agent: &str) {
    for socket in state.sockets.values() {
        if let (Some(tx), Some(sub)) = (&socket.tx, &socket.agents_sub) {
            let _ = tx.send(session(json!({"type": "agent_update", "payload": {
                "kind": "remove", "agentId": agent, "subscriptionId": sub,
            }})));
        }
    }
}

/// Makes an agent as `agent.create.request` asks: in the workspace named,
/// else the one for its directory, made if there is none.
fn create(state: &mut State, message: &Value) -> Option<Value> {
    let config = &message["config"];
    let cwd = config["cwd"].as_str()?.to_string();
    state.created += 1;
    let n = state.created;
    let workspace = match message["workspaceId"].as_str() {
        Some(id) => {
            state.workspaces.get(id)?;
            id.to_string()
        }
        None => {
            let directory = |w: &Value| {
                (w["workspaceDirectory"].as_str())
                    .or(w["projectRootPath"].as_str())
                    .is_some_and(|d| d == cwd)
            };
            let found = (state.workspaces.values())
                .find(|w| directory(w))
                .map(|w| w["id"].as_str().unwrap_or_default().to_string());
            match found {
                Some(id) => id,
                None => {
                    let project = cwd.rsplit('/').next().unwrap_or("new").to_string();
                    let id = format!("wks_new_{n}");
                    let mut made = workspace(&id, &project, &project, &[]);
                    made["projectRootPath"] = json!(cwd);
                    state.workspaces.insert(id.clone(), made.clone());
                    push_workspace(state, &made);
                    id
                }
            }
        }
    };
    let now = fleet::clock::now_iso();
    let prompt = message["initialPrompt"].as_str().unwrap_or_default();
    let title = prompt.lines().next().unwrap_or("New agent").to_string();
    let id = format!("agt_new_{n}");
    let mut extra = json!({
        "provider": config["provider"], "model": config["model"], "cwd": cwd,
        "createdAt": now, "labels": message["labels"],
    });
    for (field, key) in [
        ("modeId", "currentModeId"),
        ("thinkingOptionId", "thinkingOptionId"),
    ] {
        if config[field].is_string() {
            extra[key] = config[field].clone();
        }
    }
    let made = agent(&id, &workspace, &title, &now, extra);
    state.agents.insert(id.clone(), made.clone());
    push_agent(state, &made);
    if !prompt.is_empty() {
        let item = json!({"type": "user_message", "text": prompt,
            "messageId": message["clientMessageId"], "clientMessageId": message["clientMessageId"]});
        stream_row(state, &id, "foreground-turn-1", &now, item);
    }
    Some(made)
}

fn patch_agent(state: &mut State, id: &str, fields: Value) {
    let Some(agent) = state.agents.get_mut(id) else {
        return;
    };
    if let (Some(target), Value::Object(fields)) = (agent.as_object_mut(), fields) {
        target.extend(fields);
    }
    let agent = agent.clone();
    push_agent(state, &agent);
}

/// Adds a row and streams it to sockets watching the agent. Assistant
/// text streams as the chunk given; the stored row holds the text so far,
/// as the daemon's projection does.
fn stream_row(state: &mut State, agent: &str, turn: &str, at: &str, item: Value) -> u64 {
    let rows = state.timelines.entry(agent.to_string()).or_default();
    let head = rows
        .last()
        .map_or(0, |row| row.entry["seqEnd"].as_u64().unwrap_or(row.seq));
    let seq = head + 1;
    match rows.last_mut() {
        Some(last)
            if item["type"] == "assistant_message"
                && last.entry["item"]["type"] == "assistant_message"
                && last.entry["item"]["messageId"] == item["messageId"]
                && last.entry["turnId"] == turn =>
        {
            let text = format!(
                "{}{}",
                last.entry["item"]["text"].as_str().unwrap_or_default(),
                item["text"].as_str().unwrap_or_default()
            );
            last.entry["item"]["text"] = json!(text);
            last.entry["seqEnd"] = json!(seq);
            last.entry["timestamp"] = json!(at);
        }
        _ => rows.push(Row {
            seq,
            entry: json!({
                "provider": "claude", "item": item, "timestamp": at,
                "seqStart": seq, "seqEnd": seq, "turnId": turn, "collapsed": [],
            }),
        }),
    }
    let epoch = state.epoch.clone();
    let event = json!({"type": "timeline", "provider": "claude", "item": item, "turnId": turn});
    push_stream(state, agent, event, at, Some((seq, epoch)));
    seq
}

fn push_stream(state: &State, agent: &str, event: Value, at: &str, seq: Option<(u64, String)>) {
    for socket in state.sockets.values() {
        let Some(tx) = &socket.tx else { continue };
        for (sub, agents) in &socket.timeline_subs {
            if agents.iter().any(|a| a == agent) {
                let mut payload = json!({
                    "agentId": agent, "event": event, "timestamp": at, "subscriptionId": sub,
                });
                if let Some((seq, epoch)) = &seq {
                    payload["seq"] = json!(seq);
                    payload["epoch"] = json!(epoch);
                }
                let _ = tx.send(session(json!({"type": "agent_stream", "payload": payload})));
            }
        }
    }
}

/// The writes Reef may send, done the way a daemon does them: the
/// pushes first, then the reply.
fn write(state: &mut State, message: &Value) -> Option<(&'static str, Value)> {
    let agent = message["agentId"].as_str().unwrap_or_default().to_string();
    let now = fleet::clock::now_iso();
    match message["type"].as_str()? {
        "agent_permission_response" => {
            let id = message["requestId"].as_str().unwrap_or_default();
            let pending: Vec<Value> = state.agents.get(&agent)?["pendingPermissions"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p["id"] != id)
                .collect();
            let mut fields = json!({ "pendingPermissions": pending, "updatedAt": now });
            if pending.is_empty() {
                fields["attentionReason"] = Value::Null;
                fields["requiresAttention"] = json!(false);
            }
            patch_agent(state, &agent, fields);
            Some((
                "agent_permission_resolved",
                json!({ "agentId": agent, "resolution": message["response"] }),
            ))
        }
        "cancel_agent_request" => {
            let turn = state.turns.get(&agent).cloned();
            let event = json!({"type": "turn_canceled", "provider": "claude", "turnId": turn, "reason": "Interrupted"});
            push_stream(state, &agent, event, &now, None);
            patch_agent(
                state,
                &agent,
                json!({ "status": "idle", "activeTurn": null, "updatedAt": now }),
            );
            let snapshot = state.agents.get(&agent).cloned();
            Some((
                "cancel_agent_response",
                json!({ "agentId": agent, "agent": snapshot, "error": null }),
            ))
        }
        "send_agent_message_request" => {
            state.agents.get(&agent)?;
            if state.fail_sends > 0 {
                state.fail_sends -= 1;
                return Some((
                    "send_agent_message_response",
                    json!({ "agentId": agent, "accepted": false, "error": "The agent is busy" }),
                ));
            }
            let running = state.agents.get(&agent)?["status"] == "running";
            let id = message["messageId"].clone();
            // Mid-turn, a queue host keeps it for after the turn, and answers
            // with its receipt (`send_agent_message_response`, Paseo 0.19.1).
            if running && state.message_queue && message["activeTurnBehavior"] == "queue" {
                let sender = json!({"kind": "user"});
                let text = message["text"].as_str().unwrap_or_default();
                enqueue(state, &agent, id.as_str().unwrap_or_default(), text, sender);
                return Some((
                    "send_agent_message_response",
                    json!({ "agentId": agent, "accepted": true, "error": null,
                            "deliveryStatus": "queued", "messageId": id,
                            "activeTurnBehavior": "queue",
                            "guidance": "Queued until the running turn ends." }),
                ));
            }
            start_with(state, &agent, &now, message);
            Some((
                "send_agent_message_response",
                json!({ "agentId": agent, "accepted": true, "error": null }),
            ))
        }
        // Sends a queued message into the running turn now, with what waits
        // before it (Paseo 0.19.1's promote, as a steer).
        "agent.queue.promote.request" => {
            state.agents.get(&agent)?;
            let id = message["messageId"].as_str().unwrap_or_default();
            let queue = state.queues.get(&agent);
            let found = queue.and_then(|q| q.items.iter().position(|item| item["id"] == id));
            let Some(at) = found else {
                return Some((
                    "agent.queue.promote.response",
                    json!({ "agentId": agent, "messageId": id, "promoted": false,
                            "reason": "not_found", "error": null }),
                ));
            };
            let taken: Vec<Value> = state.queues[&agent].items[..=at].to_vec();
            let ids: Vec<String> = (taken.iter())
                .filter_map(|item| item["id"].as_str().map(str::to_string))
                .collect();
            dequeue(state, &agent, &ids);
            for item in taken {
                start_with(state, &agent, &now, &item);
            }
            Some((
                "agent.queue.promote.response",
                json!({ "agentId": agent, "messageId": id, "promoted": true,
                        "reason": null, "error": null }),
            ))
        }
        "agent.queue.withdraw.request" => {
            state.agents.get(&agent)?;
            let id = message["messageId"].as_str().unwrap_or_default();
            let queue = state.queues.get(&agent);
            let item = queue.and_then(|q| q.items.iter().find(|item| item["id"] == id).cloned());
            if item.is_some() {
                dequeue(state, &agent, &[id.to_string()]);
            }
            Some((
                "agent.queue.withdraw.response",
                json!({ "agentId": agent, "messageId": id, "withdrawn": item.is_some(),
                        "item": item, "error": null,
                        "reason": if item.is_some() { Value::Null } else { json!("not_found") } }),
            ))
        }
        "archive_agent_request" => {
            let found = state.agents.get_mut(&agent)?;
            found["archivedAt"] = json!(now);
            for socket in state.sockets.values() {
                if let (Some(tx), Some(sub)) = (&socket.tx, &socket.agents_sub) {
                    let _ = tx.send(session(json!({"type": "agent_update", "payload": {
                        "kind": "remove", "agentId": agent, "subscriptionId": sub,
                    }})));
                }
            }
            Some((
                "agent_archived",
                json!({ "agentId": agent, "archivedAt": now }),
            ))
        }
        "clear_agent_attention" => {
            state.agents.get(&agent)?;
            patch_agent(
                state,
                &agent,
                json!({ "requiresAttention": false, "attentionReason": null, "attentionTimestamp": null }),
            );
            Some((
                "clear_agent_attention_response",
                json!({ "agentId": agent }),
            ))
        }
        "agent.create.request" => {
            let made = create(state, message)?;
            Some((
                "agent.create.response",
                json!({ "agent": made, "error": null }),
            ))
        }
        "update_agent_request" => {
            // Labels merge, as Paseo's do; a name renames.
            let found = state.agents.get(&agent)?;
            let mut labels = found["labels"].as_object().cloned().unwrap_or_default();
            labels.extend(message["labels"].as_object().cloned().unwrap_or_default());
            let mut fields = json!({ "labels": labels, "updatedAt": now });
            if message["name"].is_string() {
                fields["title"] = message["name"].clone();
            }
            patch_agent(state, &agent, fields);
            Some((
                "update_agent_response",
                json!({ "agentId": agent, "accepted": true, "error": null }),
            ))
        }
        "set_agent_model_request" | "set_agent_thinking_request" | "set_agent_mode_request" => {
            state.agents.get(&agent)?;
            let reply = match message["type"].as_str() {
                Some("set_agent_model_request") => "set_agent_model_response",
                Some("set_agent_thinking_request") => "set_agent_thinking_response",
                _ => "set_agent_mode_response",
            };
            if state.fail_settings > 0 {
                state.fail_settings -= 1;
                return Some((
                    reply,
                    json!({ "agentId": agent, "accepted": false, "error": "declined" }),
                ));
            }
            let mut fields = json!({ "updatedAt": now });
            match message["type"].as_str() {
                Some("set_agent_model_request") => fields["model"] = message["modelId"].clone(),
                Some("set_agent_thinking_request") => {
                    fields["thinkingOptionId"] = message["thinkingOptionId"].clone();
                    fields["effectiveThinkingOptionId"] = message["thinkingOptionId"].clone();
                }
                _ => fields["currentModeId"] = message["modeId"].clone(),
            }
            patch_agent(state, &agent, fields);
            Some((
                reply,
                json!({ "agentId": agent, "accepted": true, "error": null }),
            ))
        }
        // Paseo 0.19: the agent runs on another provider from here.
        "agent.provider.switch.request" => {
            state.agents.get(&agent)?;
            patch_agent(
                state,
                &agent,
                json!({ "updatedAt": now, "provider": message["provider"].clone(),
                        "model": message["model"].clone() }),
            );
            Some((
                "agent.provider.switch.response",
                json!({ "agentId": agent, "accepted": true, "error": null }),
            ))
        }
        "delete_agent_request" => {
            state.agents.remove(&agent)?;
            state.timelines.remove(&agent);
            push_removal(state, &agent);
            Some(("agent_deleted", json!({ "agentId": agent })))
        }
        "workspace.title.set.request" => {
            let id = message["workspaceId"].as_str()?;
            let title = message["title"].as_str()?;
            let found = state.workspaces.get_mut(id)?;
            found["title"] = json!(title);
            found["name"] = json!(title);
            let workspace = found.clone();
            push_workspace(state, &workspace);
            Some((
                "workspace.title.set.response",
                json!({ "workspaceId": id, "accepted": true, "title": title, "error": null }),
            ))
        }
        "workspace.label.assignment.set.request" => {
            let id = message["workspaceId"].as_str()?;
            let name = message["label"]["name"].as_str()?.to_string();
            let found = state.workspaces.get_mut(id)?;
            let mut labels: Vec<Value> = found["labels"].as_array().cloned().unwrap_or_default();
            labels.retain(|l| l.as_str() != Some(name.as_str()));
            if message["assigned"] == true {
                labels.push(json!(name));
            }
            found["labels"] = json!(labels);
            let workspace = found.clone();
            if !state.labels.iter().any(|l| l["name"] == name.as_str()) {
                state.labels.push(message["label"].clone());
            }
            push_workspace(state, &workspace);
            Some((
                "workspace.label.assignment.set.response",
                json!({ "workspace": workspace }),
            ))
        }
        _ => None,
    }
}

/// A user message into the agent's turn: a new turn when it is idle, its
/// running one otherwise. `message` is a send, or a queued message (whose
/// `id` is its message id).
fn start_with(state: &mut State, agent: &str, at: &str, message: &Value) {
    let (text, images) = (&message["text"], &message["images"]);
    let id = (message.get("messageId")).unwrap_or(&message["id"]).clone();
    let running = (state.agents.get(agent)).is_some_and(|a| a["status"] == "running");
    if !running {
        state.next_turn += 1;
        let turn = format!("foreground-turn-{}", 100 + state.next_turn);
        state.turns.insert(agent.to_string(), turn.clone());
        let event = json!({"type": "turn_started", "provider": "claude", "turnId": turn});
        push_stream(state, agent, event, at, None);
    }
    let turn = state.turns.get(agent).cloned().unwrap_or_default();
    let mut item =
        json!({"type": "user_message", "text": text, "messageId": id, "clientMessageId": id});
    if images.is_array() {
        item["images"] = images.clone();
    }
    stream_row(state, agent, &turn, at, item);
    patch_agent(
        state,
        agent,
        json!({ "status": "running", "updatedAt": at,
                "activeTurn": { "turnId": turn, "startedAt": at } }),
    );
}

/// The queue's epoch, which a fake keeps for its life.
fn queue_epoch(state: &State) -> String {
    format!("queue-{}", state.server_id)
}

/// Adds a message to an agent's queue and tells its subscribers.
fn enqueue(state: &mut State, agent: &str, id: &str, text: &str, sender: Value) {
    let gap = std::mem::take(&mut state.gap_next_change);
    let queue = state.queues.entry(agent.to_string()).or_default();
    queue.next_item += 1;
    queue.head += if gap { 2 } else { 1 };
    let item = json!({"id": id, "seq": queue.next_item, "enqueuedAt": fleet::clock::now_iso(),
                      "text": text, "sender": sender, "held": false, "state": "queued"});
    queue.items.push(item.clone());
    let head = queue.head;
    let event = json!({"upserts": [{"seq": head, "value": item}], "removals": []});
    push_queue(state, agent, head, event);
}

/// Takes messages out of an agent's queue, one change for them all.
fn dequeue(state: &mut State, agent: &str, ids: &[String]) {
    let Some(queue) = state.queues.get_mut(agent) else {
        return;
    };
    let gone = |item: &Value| ids.iter().any(|id| item["id"] == id.as_str());
    queue.items.retain(|item| !gone(item));
    queue.head += 1;
    let head = queue.head;
    let removals: Vec<Value> = (ids.iter())
        .map(|id| json!({"id": id, "seq": head}))
        .collect();
    let event = json!({"upserts": [], "removals": removals});
    push_queue(state, agent, head, event);
}

/// An `agent.queue.update` to each subscriber of `agent`'s queue.
fn push_queue(state: &State, agent: &str, head: u64, event: Value) {
    let epoch = queue_epoch(state);
    for socket in state.sockets.values() {
        let Some(tx) = &socket.tx else { continue };
        for (sub, of) in &socket.queue_subs {
            if of == agent {
                let _ = tx.send(session(json!({"type": "agent.queue.update", "payload": {
                    "subscriptionId": sub, "epoch": epoch, "prevSeq": head - 1, "seq": head,
                    "event": event,
                }})));
            }
        }
    }
}

/// `agent.queue.sync.response`: always a snapshot, as a host that kept no
/// history answers.
fn queue_snapshot(state: &State, agent: &str) -> Value {
    let queue = state.queues.get(agent);
    let items: Vec<Value> = (queue.iter().flat_map(|q| q.items.iter()))
        .map(|item| json!({"seq": item["seq"], "value": item}))
        .collect();
    let head = queue.map_or(0, |q| q.head);
    json!({
        "sync": {"mode": "snapshot", "epoch": queue_epoch(state), "headSeq": head,
                 "reason": "no_cursor"},
        "snapshot": {"items": items, "meta": {"held": false}},
        "error": null,
    })
}

fn project_of(state: &State, agent: &Value) -> Value {
    let workspace = agent["workspaceId"]
        .as_str()
        .and_then(|id| state.workspaces.get(id));
    match workspace {
        Some(w) => json!({
            "projectKey": w["projectId"], "projectName": w["projectDisplayName"],
            "workspaceName": w["name"],
        }),
        None => Value::Null,
    }
}

fn handle(state: &mut State, socket: u64, message: &Value) -> Value {
    let kind = message["type"].as_str().unwrap_or_default().to_string();
    let request_id = message["requestId"].clone();
    state.requests.push(kind.clone());
    state.next_sub += 1;
    let sub = format!("sub-{}", state.next_sub);
    let reply = |kind: &str, mut payload: Value| {
        payload["requestId"] = request_id.clone();
        json!({ "type": kind, "payload": payload })
    };
    match kind.as_str() {
        "session.events.set_subscription.request" => {
            if let Some(s) = state.sockets.get_mut(&socket) {
                s.events_sub = Some(sub.clone());
            }
            reply(
                "session.events.set_subscription.response",
                json!({ "subscriptionId": sub }),
            )
        }
        "fetch_workspaces_request" => {
            state.directory_reads.push(message.clone());
            let include = message["includeBackground"] == true;
            let entries: Vec<Value> = (state.workspaces.values())
                .filter(|w| !hidden_from(state, include, &w["id"]))
                .cloned()
                .collect();
            let mut payload = json!({ "entries": entries, "emptyProjects": [],
                "pageInfo": { "nextCursor": null, "hasMore": false } });
            if message.get("subscribe").is_some() {
                payload["subscriptionId"] = json!(sub);
                if let Some(s) = state.sockets.get_mut(&socket) {
                    s.workspaces_sub = Some(sub.clone());
                    s.include_background = include;
                }
            }
            reply("fetch_workspaces_response", payload)
        }
        // As Paseo answers a read of an image file: base64, or why not.
        "file_explorer_request" => {
            let path = message["path"].as_str().unwrap_or_default();
            let payload = match state.files.get(path) {
                Some((mime, data)) => json!({ "error": null, "file": {
                    "kind": "image", "encoding": "base64", "content": data, "mimeType": mime } }),
                None => json!({ "error": "File not found", "file": null }),
            };
            reply("file_explorer_response", payload)
        }
        "get_providers_snapshot_request" => {
            let entries = state.providers.clone();
            reply(
                "get_providers_snapshot_response",
                json!({ "entries": entries, "generatedAt": fleet::clock::now_iso() }),
            )
        }
        "workspace.label.list.request" => {
            let labels = state.labels.clone();
            reply("workspace.label.list.response", json!({ "labels": labels }))
        }
        "fetch_agents_request" => {
            state.directory_reads.push(message.clone());
            let include = message["includeBackground"] == true;
            let entries: Vec<Value> = state
                .agents
                .values()
                .filter(|a| a["archivedAt"].is_null())
                .filter(|a| !hidden_from(state, include, &a["workspaceId"]))
                .map(|a| json!({ "agent": a, "project": project_of(state, a) }))
                .collect();
            let mut payload =
                json!({ "entries": entries, "pageInfo": { "nextCursor": null, "hasMore": false } });
            if message.get("subscribe").is_some() {
                payload["subscriptionId"] = json!(sub);
                if let Some(s) = state.sockets.get_mut(&socket) {
                    s.agents_sub = Some(sub.clone());
                    s.include_background = include;
                }
            }
            reply("fetch_agents_response", payload)
        }
        "agent.timeline.set_subscription.request" => {
            let agents: Vec<String> = message["agentIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str().map(str::to_string))
                .collect();
            if let Some(s) = state.sockets.get_mut(&socket) {
                s.timeline_subs.push((sub.clone(), agents.clone()));
            }
            reply(
                "agent.timeline.set_subscription.response",
                json!({ "agentIds": agents, "subscriptionId": sub }),
            )
        }
        "subscription.release.request" => {
            let released = message["subscriptionId"].as_str().unwrap_or_default();
            if let Some(s) = state.sockets.get_mut(&socket) {
                s.timeline_subs.retain(|(id, _)| id != released);
                s.queue_subs.retain(|(id, _)| id != released);
            }
            reply(
                "subscription.release.response",
                json!({ "subscriptionId": released }),
            )
        }
        "usage.list_reports.request" if state.usage_reports.is_some() => {
            reply("usage.list_reports.response", json!({ "error": null }))
        }
        "fetch_agent_timeline_request" => {
            let agent = message["agentId"].as_str().unwrap_or_default();
            reply(
                "fetch_agent_timeline_response",
                timeline_page(state, agent, message),
            )
        }
        // One agent by id, an archived one too; as Paseo answers an agent
        // that is not there: nulls, and no error.
        "fetch_agent_request" => {
            let asked = message["agentId"].as_str().unwrap_or_default();
            let found = state.agents.get(asked).cloned();
            let project = found.as_ref().map(|agent| project_of(state, agent));
            reply(
                "fetch_agent_response",
                json!({ "agent": found, "project": project, "error": null }),
            )
        }
        "agent_permission_response"
        | "cancel_agent_request"
        | "send_agent_message_request"
        | "archive_agent_request"
        | "clear_agent_attention"
        | "agent.create.request"
        | "delete_agent_request"
        | "update_agent_request"
        | "set_agent_model_request"
        | "set_agent_thinking_request"
        | "set_agent_mode_request"
        | "workspace.title.set.request"
        | "workspace.label.assignment.set.request" => match write(state, message) {
            Some((reply_kind, payload)) => {
                state.writes.push(message.clone());
                reply(reply_kind, payload)
            }
            None => reply(
                "rpc_error",
                json!({ "requestType": kind, "error": "no such agent", "code": "not_found" }),
            ),
        },
        // An agent's queue, with a subscription to its changes.
        "agent.queue.sync.request" if state.message_queue => {
            let agent = message["args"]["agentId"].as_str().unwrap_or_default();
            if state.fail_queue_syncs > 0 {
                state.fail_queue_syncs -= 1;
                return reply(
                    "rpc_error",
                    json!({ "requestType": kind, "error": "busy", "code": "unavailable" }),
                );
            }
            let refused = state.refuse_queue_sync.take();
            let error = match state.agents.get(agent) {
                _ if refused.is_some() => refused,
                None => Some(format!("Unknown agent '{agent}'")),
                Some(found) if !found["archivedAt"].is_null() => {
                    Some(format!("Agent is archived: {agent}"))
                }
                Some(_) => None,
            };
            if let Some(error) = error {
                return reply("agent.queue.sync.response", json!({ "error": error }));
            }
            let mut payload = queue_snapshot(state, agent);
            if message.get("subscribe").is_some() {
                payload["subscriptionId"] = json!(sub);
                if let Some(s) = state.sockets.get_mut(&socket) {
                    s.queue_subs.push((sub.clone(), agent.to_string()));
                }
            }
            let during = (state.queue_during_sync.take()).filter(|(of, ..)| of == agent);
            if let Some((_, id, text)) = during {
                enqueue(state, agent, &id, &text, json!({"kind": "user"}));
            }
            let junk = std::mem::take(&mut state.junk_during_sync);
            if let Some(tx) = state.sockets.get(&socket).and_then(|s| s.tx.clone()) {
                for n in 0..junk {
                    let _ = tx.send(session(json!({"type": "agent.queue.update", "payload": {
                        "subscriptionId": format!("junk-{n}"), "epoch": queue_epoch(state),
                        "prevSeq": n, "seq": n + 1, "event": {"upserts": [], "removals": []},
                    }})));
                }
            }
            if std::mem::take(&mut state.stale_queue_sync) {
                payload["sync"] = json!({"mode": "changes", "epoch": queue_epoch(state),
                                         "headSeq": 0});
                payload["delta"] = json!({"upserts": [], "removals": []});
                if let Some(snapshot) = payload.as_object_mut() {
                    snapshot.remove("snapshot");
                }
            }
            reply("agent.queue.sync.response", payload)
        }
        "agent.queue.promote.request" | "agent.queue.withdraw.request" if state.message_queue => {
            match write(state, message) {
                Some((reply_kind, payload)) => {
                    state.writes.push(message.clone());
                    reply(reply_kind, payload)
                }
                None => reply(
                    "rpc_error",
                    json!({ "requestType": kind, "error": "no such agent", "code": "not_found" }),
                ),
            }
        }
        "agent.provider.switch.request" if state.provider_switching => {
            match write(state, message) {
                Some((reply_kind, payload)) => {
                    state.writes.push(message.clone());
                    reply(reply_kind, payload)
                }
                None => reply(
                    "rpc_error",
                    json!({ "requestType": kind, "error": "no such agent", "code": "not_found" }),
                ),
            }
        }
        _ => {
            state.refused.push(message.clone());
            reply(
                "rpc_error",
                json!({ "requestType": kind, "error": "the fake daemon only serves reads",
                        "code": "access_denied" }),
            )
        }
    }
}

fn timeline_page(state: &State, agent: &str, message: &Value) -> Value {
    let rows = state.timelines.get(agent).cloned().unwrap_or_default();
    let limit = message["limit"].as_u64().unwrap_or(40).max(1) as usize;
    let mut direction = message["direction"].as_str().unwrap_or("tail").to_string();
    let cursor = message["cursor"]["seq"].as_u64().unwrap_or(0);
    let stale = message["cursor"]["epoch"]
        .as_str()
        .is_some_and(|e| e != state.epoch);
    if stale {
        direction = "tail".into();
    }
    let end_of = |row: &Row| row.entry["seqEnd"].as_u64().unwrap_or(row.seq);
    let page: Vec<&Row> = match direction.as_str() {
        "before" => {
            let older: Vec<&Row> = rows.iter().filter(|r| end_of(r) < cursor).collect();
            older[older.len().saturating_sub(limit)..].to_vec()
        }
        "after" => rows
            .iter()
            .filter(|r| end_of(r) > cursor)
            .take(limit)
            .collect(),
        _ => rows[rows.len().saturating_sub(limit)..].iter().collect(),
    };
    let first = rows.first().map(|r| r.seq);
    let last = rows.last().map(end_of);
    let start = page.first().map(|r| r.seq);
    let end = page.last().map(|r| end_of(r));
    json!({
        "agentId": agent,
        "agent": state.agents.get(agent),
        "direction": direction,
        "projection": "projected",
        "epoch": state.epoch,
        "reset": stale,
        "staleCursor": stale,
        "gap": false,
        "window": { "minSeq": first.unwrap_or(1), "maxSeq": last.unwrap_or(0), "nextSeq": last.unwrap_or(0) + 1 },
        "startCursor": start.map(|seq| json!({ "epoch": state.epoch, "seq": seq })),
        "endCursor": end.map(|seq| json!({ "epoch": state.epoch, "seq": seq })),
        "hasOlder": start.is_some_and(|s| first.is_some_and(|f| s > f)),
        "hasNewer": end.is_some_and(|e| last.is_some_and(|l| e < l)),
        "entries": page.iter().map(|r| r.entry.clone()).collect::<Vec<_>>(),
        "error": null,
    })
}

// ---- made-up data ---------------------------------------------------------

/// A workspace in Paseo's shape.
pub fn workspace(id: &str, project: &str, name: &str, labels: &[&str]) -> Value {
    json!({
        "id": id, "projectId": format!("prj_{project}"), "projectDisplayName": project,
        "projectRootPath": format!("/home/dev/code/{project}"), "projectKind": "git",
        "workspaceKind": "worktree", "name": name, "status": "done", "labels": labels,
    })
}

/// An agent in Paseo's shape, idle; `extra` overrides fields.
pub fn agent(id: &str, workspace: &str, title: &str, updated_at: &str, extra: Value) -> Value {
    let mut agent = json!({
        "id": id, "provider": "claude", "model": "claude-opus-5-5", "cwd": "/home/dev/code/shop",
        "thinkingOptionId": null, "effectiveThinkingOptionId": "medium",
        "workspaceId": workspace, "title": title, "status": "idle",
        "createdAt": "2026-10-17T08:00:00.000Z", "updatedAt": updated_at,
        "labels": {}, "pendingPermissions": [], "requiresAttention": false, "archivedAt": null,
    });
    if let (Some(target), Value::Object(extra)) = (agent.as_object_mut(), extra) {
        target.extend(extra);
    }
    agent
}

/// A bigger made-up fleet for one daemon, for the demo: six workspaces
/// across projects and labels, and `count` agents in every state, each
/// with a prompt and a reply, active over the last few hours.
pub fn seed_many(daemon: &FakeDaemon, prefix: &str, count: usize) {
    const PROJECTS: [&str; 6] = ["shop", "search", "docs", "infra", "mobile", "billing-svc"];
    const LABELS: [&[&str]; 6] = [
        &["billing"],
        &["search", "perf"],
        &["docs"],
        &["infra", "ci"],
        &["mobile"],
        &["billing", "ci"],
    ];
    const TASKS: [&str; 12] = [
        "Fix the flaky retry test",
        "Speed up the search index build",
        "Write the release notes",
        "Bump the build images",
        "Port the parser to streaming",
        "Find why checkout is slow",
        "Add tests around token refresh",
        "Clean up dead feature flags",
        "Review the migration plan",
        "Draft the onboarding guide",
        "Trim the app bundle",
        "Reconcile the invoice totals",
    ];
    const REPLIES: [&str; 6] = [
        "---\n\n**Done:** the tests pass and the change is on `fix/retry`.",
        "I found the cause; it is a missing index on the orders table.",
        "## Draft written\n\nIt needs a look at the [second section](https://example.com/doc).",
        "The images are bumped and CI is green.",
        "Halfway there: the reader streams, the writer still buffers.",
        "Nothing to change after all; the numbers already match.",
    ];
    // Paseo's own colour names; perf has no definition, so it gets one
    // picked from its name.
    for (name, color) in [
        ("billing", "orange"),
        ("search", "sky"),
        ("docs", "emerald"),
        ("infra", "indigo"),
        ("ci", "amber"),
        ("mobile", "violet"),
    ] {
        daemon.add_label(name, color);
    }
    for (w, project) in PROJECTS.iter().enumerate() {
        daemon.add_workspace(workspace(
            &format!("wks_{prefix}_m{w}"),
            project,
            &format!("{project}-{}", ["main", "fix", "next"][w % 3]),
            LABELS[w],
        ));
    }
    let now = fleet::clock::now_millis();
    // Each host's agents differ a little from the next host's.
    let shift = prefix.bytes().next().unwrap_or(0) as usize;
    for i in 0..count {
        let id = format!("agt_{prefix}_m{i}");
        let at = |minutes: usize| fleet::clock::iso_from_millis(now - (minutes as i64) * 60_000);
        let age = 3 + i * 11 + (shift % 7) * 4;
        let mut extra = json!({});
        if i % 9 == 4 {
            extra = json!({"status": "running",
                "activeTurn": {"turnId": "foreground-turn-1", "startedAt": at(age)}});
        } else if i % 13 == 6 {
            extra = json!({"status": "error", "lastError": "The provider stopped"});
        } else if i % 11 == 2 {
            extra = json!({"requiresAttention": true, "attentionReason": "permission",
                "pendingPermissions": [shell_permission(&format!("perm_{prefix}_m{i}"), "make deploy-preview")]});
        }
        // Its tiers ([`fleet::tiers`]) follow its workspace, as people file
        // them, so a Board card's lane says what the workspace is about.
        // Search's agents are split between a t2 and the t3 under it, and
        // billing-svc's have none, for a card with lanes besides its own
        // and one with no t1.
        let w = i % PROJECTS.len();
        let tiers: &[&str] = match w {
            0 => &["work", "billing"],
            1 if (i / PROJECTS.len()) % 2 == 1 => &["work", "search", "perf"],
            1 => &["work", "search"],
            2 => &["home", "docs"],
            3 => &["work", "infra"],
            4 => &["home"],
            _ => &[],
        };
        if !tiers.is_empty() {
            let tiers: serde_json::Map<String, Value> = (tiers.iter())
                .enumerate()
                .map(|(tier, value)| (fleet::tiers::key(tier + 1), json!(value)))
                .collect();
            extra["labels"] = Value::Object(tiers);
        }
        // How full each one's context is, from a fifth up to nearly full.
        extra["lastUsage"] = json!({
            "contextWindowUsedTokens": 40_000 + (i * 37 + shift) % 8 * 20_000,
            "contextWindowMaxTokens": 200_000,
        });
        daemon.upsert_agent(agent(
            &id,
            &format!("wks_{prefix}_m{w}"),
            TASKS[(i * 5 + shift) % TASKS.len()],
            &at(age),
            extra,
        ));
        daemon.seed_row(
            &id,
            "foreground-turn-1",
            &at(age + 5),
            json!({"type": "user_message",
            "text": TASKS[(i * 5 + shift) % TASKS.len()], "messageId": format!("{id}-m")}),
        );
        // Each agent's own thought, numbered thought_1 in every timeline as
        // real ones are, so a phone that mixed agents up would show it.
        daemon.seed_row(
            &id,
            "foreground-turn-1",
            &at(age + 1),
            json!({"type": "reasoning",
            "text": format!("Working out {} for {id}.", TASKS[(i * 5 + shift) % TASKS.len()].to_lowercase())}),
        );
        daemon.seed_row(
            &id,
            "foreground-turn-1",
            &at(age),
            json!({"type": "assistant_message",
            "text": REPLIES[(i + shift) % REPLIES.len()], "messageId": format!("{id}-r")}),
        );
    }
}

/// A usage report as a daemon's usage source makes one: `windows` are
/// (id, label, used percent, seconds until it resets).
pub fn usage_report(
    id: &str,
    source: &str,
    account: &str,
    plan: &str,
    windows: &[(&str, &str, f64, i64)],
) -> Value {
    let now = fleet::clock::now_millis();
    let windows: Vec<Value> = (windows.iter())
        .map(|(id, label, used, resets_in)| {
            json!({"id": id, "label": label, "usedPct": used,
                   "resetsAt": fleet::clock::iso_from_millis(now + resets_in * 1000)})
        })
        .collect();
    json!({
        "id": id, "sourceId": source, "sourceLabel": source,
        "account": {"label": account}, "fetchedAt": fleet::clock::iso_from_millis(now),
        "report": {"status": "available", "planLabel": plan, "windows": windows},
    })
}

/// `report` (from [`usage_report`]) as it is when its latest read failed
/// with `error`. With `kept_for` it is as Paseo 0.12 sends it, carrying
/// the report as its last successful one, read that many seconds ago; an
/// older daemon sends none.
pub fn usage_failure(report: &Value, error: &str, kept_for: Option<i64>) -> Value {
    let mut failed = report.clone();
    failed["report"] = json!({"status": "error", "error": error});
    if let Some(secs) = kept_for {
        let at = fleet::clock::now_millis() - secs * 1000;
        failed["lastSuccessful"] = json!({
            "fetchedAt": fleet::clock::iso_from_millis(at),
            "report": report["report"],
        });
    }
    failed
}

/// A usage feed: answers `GET /v1/usage` with the body last given, and
/// counts how often it was asked.
#[derive(Clone)]
pub struct FakeFeed {
    pub addr: SocketAddr,
    state: Arc<Mutex<(String, usize)>>,
}

impl FakeFeed {
    pub async fn start(body: &str) -> std::io::Result<Self> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let feed = Self {
            addr: listener.local_addr()?,
            state: Arc::new(Mutex::new((body.to_string(), 0))),
        };
        let state = feed.state.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    let mut head = vec![0u8; 4096];
                    let n = stream.read(&mut head).await.unwrap_or(0);
                    let asked = String::from_utf8_lossy(&head[..n]).to_string();
                    let (status, body) = if asked.starts_with("GET /v1/usage ") {
                        let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
                        state.1 += 1;
                        ("200 OK", state.0.clone())
                    } else {
                        ("404 Not Found", String::new())
                    };
                    let answer = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(answer.as_bytes()).await;
                });
            }
        });
        Ok(feed)
    }

    /// The feed's base URL, for `--usage`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn set_body(&self, body: &str) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).0 = body.to_string();
    }

    /// How many times it was read.
    pub fn reads(&self) -> usize {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).1
    }
}

/// A providers snapshot's entries, as Paseo's plain encoding has them: two
/// ready providers with models, modes and thinking options, and one that
/// is not installed.
pub fn providers() -> Vec<Value> {
    let efforts = json!([{"id": "low", "label": "Low"}, {"id": "medium", "label": "Medium"},
                         {"id": "high", "label": "High"}]);
    vec![
        json!({
            "provider": "claude", "label": "Claude", "status": "ready", "enabled": true,
            "version": "2.1.317", "installKind": "native",
            "defaultModeId": "default",
            "modes": [{"id": "default", "label": "Always ask"}, {"id": "acceptEdits", "label": "Accept edits"},
                      {"id": "plan", "label": "Plan"}, {"id": "bypassPermissions", "label": "Bypass"}],
            "models": [
                {"id": "claude-opus-5-5", "label": "Opus 5.5", "isDefault": true,
                 "thinkingOptions": efforts, "defaultThinkingOptionId": "medium"},
                {"id": "claude-sonnet-5", "label": "Sonnet 5",
                 "thinkingOptions": efforts, "defaultThinkingOptionId": "low"},
                {"id": "claude-haiku-4-5", "label": "Haiku 4.5"},
            ],
        }),
        json!({
            "provider": "codex", "label": "Codex", "status": "ready", "enabled": true,
            "version": "0.60.0", "installKind": "package",
            "defaultModeId": "auto",
            "modes": [{"id": "read-only", "label": "Read only"}, {"id": "auto", "label": "Auto"},
                      {"id": "full-access", "label": "Full access"}],
            "models": [{"id": "gpt-5-codex", "label": "GPT-5 Codex", "isDefault": true,
                        "thinkingOptions": efforts, "defaultThinkingOptionId": "medium"}],
        }),
        json!({"provider": "opencode", "label": "OpenCode", "status": "unavailable", "enabled": true,
               "modes": [], "models": []}),
    ]
}

/// The providers after Claude Code upgraded itself on the host to the given
/// version, with a new model alongside when asked.
pub fn providers_upgraded(version: &str, new_model: bool) -> Vec<Value> {
    let mut entries = providers();
    if let Some(claude) = entries.first_mut() {
        claude["version"] = json!(version);
        if new_model && let Some(models) = claude["models"].as_array_mut() {
            models.insert(
                1,
                json!({"id": "claude-fable-5-2", "label": "Fable 5.2",
                       "thinkingOptions": [{"id": "low", "label": "Low"}, {"id": "high", "label": "High"}],
                       "defaultThinkingOptionId": "high"}),
            );
        }
    }
    entries
}

/// A permission request for a shell command.
pub fn shell_permission(id: &str, command: &str) -> Value {
    json!({
        "id": id, "provider": "claude", "name": "Bash", "kind": "tool",
        "input": { "command": command },
        "detail": { "type": "shell", "command": command },
    })
}

/// A question, as Claude Code's AskUserQuestion asks one.
pub fn question(id: &str) -> Value {
    json!({
        "id": id, "provider": "claude", "kind": "question", "name": "AskUserQuestion",
        "title": "Question",
        "input": { "questions": [{
            "header": "Scope",
            "question": "Ship the fix alone, or with the refactor?",
            "options": [{ "label": "The fix alone" }, { "label": "With the refactor" }],
        }]},
    })
}

/// The demo and test fleet for one daemon: four workspaces and six agents
/// covering every state, one of them an orchestrator whose conversation
/// has turns no message started.
/// A background workspace, as Paseo 0.12 makes them for helpers, holding
/// one running agent: `wks_<prefix>_bg` and `agt_<prefix>_bg`.
pub fn seed_background(daemon: &FakeDaemon, prefix: &str) {
    let mut helper = workspace(
        &format!("wks_{prefix}_bg"),
        "shop",
        "shop-helper",
        &["billing"],
    );
    helper["background"] = json!(true);
    daemon.add_workspace(helper);
    daemon.upsert_agent(agent(
        &format!("agt_{prefix}_bg"),
        &format!("wks_{prefix}_bg"),
        "Summarise the nightly logs",
        "2026-10-17T09:55:00.000Z",
        json!({ "status": "running",
                "activeTurn": { "turnId": "foreground-turn-1", "startedAt": "2026-10-17T09:54:00.000Z" } }),
    ));
}

pub fn seed(daemon: &FakeDaemon, prefix: &str) {
    for (name, color) in [
        ("billing", "orange"),
        ("search", "sky"),
        ("infra", "indigo"),
    ] {
        daemon.add_label(name, color);
    }
    let w = |n: &str| format!("wks_{prefix}_{n}");
    daemon.add_workspace(workspace(&w("1"), "shop", "shop-checkout", &["billing"]));
    daemon.add_workspace(workspace(&w("2"), "shop", "shop-search", &["search"]));
    daemon.add_workspace(workspace(&w("3"), "docs", "docs-site", &[]));
    daemon.add_workspace(workspace(
        &w("4"),
        "infra",
        "infra-ci",
        &["infra", "billing"],
    ));
    let a = |n: &str| format!("agt_{prefix}_{n}");
    daemon.upsert_agent(agent(
        &a("asks"),
        &w("1"),
        "Pick a scope for the checkout fix",
        "2026-10-17T09:50:00.000Z",
        json!({ "requiresAttention": true, "attentionReason": "permission",
                "pendingPermissions": [question(&format!("perm_{prefix}_q"))] }),
    ));
    daemon.upsert_agent(agent(
        &a("perm"),
        &w("2"),
        "Rebuild the search index",
        "2026-10-17T09:40:00.000Z",
        json!({ "requiresAttention": true, "attentionReason": "permission",
                "pendingPermissions": [shell_permission(&format!("perm_{prefix}_s"), "cargo run --bin reindex")] }),
    ));
    daemon.upsert_agent(agent(
        &a("failed"),
        &w("4"),
        "Why is CI red again",
        "2026-10-17T09:30:00.000Z",
        json!({ "status": "error", "requiresAttention": true, "attentionReason": "error" }),
    ));
    daemon.upsert_agent(agent(
        &a("orch"),
        &w("1"),
        "Orchestrate the billing migration",
        "2026-10-17T09:20:00.000Z",
        json!({ "requiresAttention": true, "attentionReason": "finished",
                "attentionTimestamp": "2026-10-17T09:20:00.000Z" }),
    ));
    daemon.upsert_agent(agent(
        &a("run"),
        &w("3"),
        "Write the onboarding guide",
        "2026-10-17T09:10:00.000Z",
        json!({ "status": "running",
                "activeTurn": { "turnId": "foreground-turn-1", "startedAt": "2026-10-17T09:09:00.000Z" } }),
    ));
    daemon
        .lock()
        .turns
        .insert(a("run"), "foreground-turn-1".into());
    daemon.upsert_agent(agent(
        &a("sub"),
        &w("1"),
        "Check the invoice totals",
        "2026-10-17T09:00:00.000Z",
        json!({ "parentAgentId": a("orch") }),
    ));

    // The orchestrator: one turn from a message, then two it ran on its
    // own, then another message.
    let o = a("orch");
    let t = |at: &str| format!("2026-10-17T{at}.000Z");
    daemon.seed_row(&o, "foreground-turn-1", &t("09:00:00"), json!({"type": "user_message",
        "text": "Migrate billing to the new ledger, one service at a time.", "messageId": "m-1", "clientMessageId": "m-1"}));
    daemon.seed_row(&o, "foreground-turn-1", &t("09:00:20"), json!({"type": "tool_call", "callId": "c-1",
        "name": "Bash", "detail": {"type": "shell", "command": "cargo test -p ledger", "output": "test result: ok. 42 passed"},
        "status": "completed", "error": null}));
    daemon.seed_row(
        &o,
        "foreground-turn-1",
        &t("09:01:12"),
        json!({"type": "assistant_message",
        "text": "The ledger tests pass. I'll start with invoices.", "messageId": "r-1"}),
    );
    daemon.seed_row(
        &o,
        "autonomous-turn-2",
        &t("09:10:00"),
        json!({"type": "assistant_message",
        "text": "Invoices moved; the subagent is checking the totals.", "messageId": "r-2"}),
    );
    daemon.seed_row(&o, "autonomous-turn-3", &t("09:15:00"), json!({"type": "tool_call", "callId": "c-2",
        "name": "Read", "detail": {"type": "read", "filePath": "/home/dev/code/shop/billing/totals.rs", "content": "fn total() {}"},
        "status": "completed", "error": null}));
    daemon.seed_row(
        &o,
        "autonomous-turn-3",
        &t("09:15:40"),
        json!({"type": "assistant_message",
        "text": "Totals match to the cent.", "messageId": "r-3"}),
    );
    daemon.seed_row(
        &o,
        "foreground-turn-4",
        &t("09:18:00"),
        json!({"type": "user_message",
        "text": "Great, carry on with refunds.", "messageId": "m-4", "clientMessageId": "m-4"}),
    );
    daemon.seed_row(
        &o,
        "foreground-turn-4",
        &t("09:20:00"),
        json!({"type": "assistant_message",
        "text": "Refunds are next; I'll report back when they are done.", "messageId": "r-4"}),
    );

    // A short exchange for the others; see also [`seed_agent_messages`].
    for (id, ask) in [
        (a("asks"), "Fix the rounding bug at checkout."),
        (a("perm"), "Rebuild the search index from scratch."),
        (a("failed"), "Find out why CI fails on main."),
        (a("run"), "Draft an onboarding guide for new contributors."),
        (
            a("sub"),
            "Check that every invoice total matches the ledger.",
        ),
    ] {
        daemon.seed_row(
            &id,
            "foreground-turn-1",
            &t("09:00:00"),
            json!({"type": "user_message",
            "text": ask, "messageId": format!("{id}-m"), "clientMessageId": format!("{id}-m")}),
        );
    }
}

/// Files [`seed`]'s agents in lanes by their workspace, as [`seed_many`]
/// does its own. Only the demo: tests of [`seed`] see agents without tiers.
pub fn seed_tiers(daemon: &FakeDaemon, prefix: &str) {
    for (agent, tiers) in [
        ("asks", &["work", "billing"][..]),
        ("orch", &["work", "billing"]),
        ("sub", &["work", "billing"]),
        ("perm", &["work", "search"]),
        ("run", &["home", "docs"]),
        ("failed", &["work", "infra"]),
    ] {
        let labels: serde_json::Map<String, Value> = (tiers.iter().enumerate())
            .map(|(tier, value)| (fleet::tiers::key(tier + 1), json!(value)))
            .collect();
        daemon.patch_agent(
            &format!("agt_{prefix}_{agent}"),
            json!({ "labels": labels }),
        );
    }
}

/// A conversation with images kept as files, as a Burrow keeps a prompt's
/// (a phone screenshot sent from another client) and Paseo saves an
/// agent's image output and names it in the reply.
pub fn seed_images(daemon: &FakeDaemon, agent: &str) {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let shot = "/home/dev/.burrow/attachments/demo-shot.png";
    let chart = "/tmp/paseo-attachments-demo/chart.png";
    daemon.add_file(shot, "image/png", &encode(include_bytes!("fake/shot.png")));
    daemon.add_file(
        chart,
        "image/png",
        &encode(include_bytes!("fake/chart.png")),
    );
    let at = |at: &str| format!("2026-10-17T{at}.000Z");
    daemon.seed_row(
        agent,
        "turn-images",
        &at("09:40:00"),
        json!({"type": "user_message", "text": "This screen looks off on my phone. Can you chart the load times?",
               "messageId": "demo-images-ask", "images": [{"path": shot, "mimeType": "image/png"}]}),
    );
    daemon.seed_row(
        agent,
        "turn-images",
        &at("09:41:30"),
        json!({"type": "assistant_message", "messageId": "demo-images-reply",
               "text": format!("The list's padding doubles on narrow screens. Load times by step:\n\n\
                   ![Image](file://{chart})\n\nThe fourth step is the slow one.")}),
    );
}

/// Agents of [`seed`]'s fleet messaging each other, as Paseo 0.12 shows it:
/// the orchestrator asks its subagent for a check and hears that it
/// finished, the subagent gets the request, and the agent asking a
/// question hears from an agent no host knows any more, whose title is
/// long. The subagent's later prompt carries the tag an older daemon or a
/// replayed history leaves.
pub fn seed_agent_messages(daemon: &FakeDaemon, prefix: &str) {
    let a = |n: &str| format!("agt_{prefix}_{n}");
    let t = |at: &str| format!("2026-10-17T{at}.000Z");
    let (orch, sub) = (a("orch"), a("sub"));
    let received = |id: &str, event: &str, sender: Value, text: &str| {
        json!({"type": "tool_call", "callId": format!("paseo-agent-message:{id}"),
            "name": "agent_message", "status": "completed", "error": null,
            "detail": {"type": "plain_text", "text": text, "icon": "bot"},
            "agentMessage": {"event": event, "sender": sender, "text": text}})
    };
    daemon.seed_row(&orch, "autonomous-turn-5", &t("09:21:00"), json!({"type": "tool_call",
        "callId": "c-send-1", "name": "mcp__paseo__send_agent_prompt",
        "detail": {"type": "unknown", "input": {"agentId": sub,
            "prompt": "Check the refund totals against the ledger too.\nSame tolerance as invoices."},
            "output": {"status": "accepted"}},
        "status": "completed", "error": null}));
    daemon.seed_row(
        &orch,
        "autonomous-turn-5",
        &t("09:21:05"),
        json!({"type": "assistant_message",
        "text": "Asked the subagent to check refunds as well.", "messageId": "r-5"}),
    );
    let done = format!(
        "Agent {sub} (Check the invoice totals) finished.\n\n<agent-response>\nRefund totals match the ledger; two rounding fixes applied.\n</agent-response>"
    );
    daemon.seed_row(
        &orch,
        "autonomous-turn-6",
        &t("09:24:00"),
        received(
            "n-1",
            "finished",
            json!({"id": sub, "title": "Check the invoice totals"}),
            &done,
        ),
    );
    daemon.seed_row(
        &orch,
        "autonomous-turn-6",
        &t("09:24:30"),
        json!({"type": "assistant_message",
        "text": "Refunds are migrated and checked.", "messageId": "r-6"}),
    );

    daemon.seed_row(
        &sub,
        "foreground-turn-2",
        &t("09:21:01"),
        received(
            "m-1",
            "message",
            json!({"id": orch, "title": "Orchestrate the billing migration"}),
            "Check the refund totals against the ledger too.\nSame tolerance as invoices.",
        ),
    );
    daemon.seed_row(
        &sub,
        "foreground-turn-2",
        &t("09:23:50"),
        json!({"type": "assistant_message",
        "text": "Refund totals match the ledger; two rounding fixes applied.", "messageId": "s-2"}),
    );
    daemon.seed_row(&sub, "foreground-turn-3", &t("09:30:00"), json!({"type": "user_message",
        "text": format!("<paseo-system version=\"1\" kind=\"agent-message\" source-agent-id=\"{orch}\" message-id=\"m-2\">\nThanks. Archive yourself when you are done.\n</paseo-system>"),
        "messageId": "s-m-3"}));

    let gone = "agt_gone_7f3a";
    let title = "Coordinate the quarterly ledger migration across checkout, refunds, invoicing and the reporting warehouse";
    daemon.seed_row(
        &a("asks"),
        "foreground-turn-2",
        &t("09:40:00"),
        received(
            "m-3",
            "message",
            json!({"id": gone, "title": title}),
            "Hold the rounding fix until the release branch is cut.",
        ),
    );
}

#[cfg(test)]
mod tests {
    use fleet::lanes::{CardIndex, LaneKind, UNPLACED};
    use fleet::{Fleet, Host, HostConfig};

    use super::*;

    /// The demo fleet as the desktop app reads it.
    fn demo_fleet(daemon: &FakeDaemon) -> Fleet {
        let mut host = Host::new(HostConfig {
            id: crate::config::host_id("demo-a"),
            name: "demo-a".into(),
            endpoint: None,
            password: None,
            disabled: false,
        });
        host.connection = fleet::Connection::Online;
        host.directory.projects_from_workspaces = true;
        let state = daemon.lock();
        let workspaces: Vec<&Value> = state.workspaces.values().collect();
        (host.directory).apply_workspaces_reply(&json!({ "entries": workspaces }), true);
        let agents: Vec<Value> = (state.agents.values())
            .map(|a| json!({ "agent": a }))
            .collect();
        (host.directory).apply_agents_reply(&json!({ "entries": agents }), true);
        Fleet {
            labels: None,
            hosts: vec![host],
        }
    }

    // The demo is where the Board's lane line and t1 filter get shown and
    // screenshotted, so it must keep having something to show.
    #[tokio::test]
    async fn the_demo_boards_cards_name_their_workspaces_lanes() {
        let daemon = FakeDaemon::start("srv_demo").await.unwrap();
        seed(&daemon, "a");
        seed_tiers(&daemon, "a");
        seed_many(&daemon, "a", 30);
        let fleet = demo_fleet(&daemon);
        let index = CardIndex::build(&fleet);
        let host = crate::config::host_id("demo-a");
        let lane = |workspace: &str| {
            let card = index.card(&host, workspace).expect(workspace);
            (card.lane.kind, card.lane.title.clone(), card.lane.others)
        };
        assert_eq!(
            lane("wks_a_m0"),
            (LaneKind::Label, "work › billing".into(), 0)
        );
        assert_eq!(lane("wks_a_m2"), (LaneKind::Label, "home › docs".into(), 0));
        let (kind, _, others) = lane("wks_a_m1");
        assert_eq!((kind, others), (LaneKind::Label, 1));
        assert_eq!(lane("wks_a_m5"), (LaneKind::Unplaced, "unplaced".into(), 0));
        for (workspace, title) in [
            ("wks_a_1", "work › billing"),
            ("wks_a_2", "work › search"),
            ("wks_a_3", "home › docs"),
            ("wks_a_4", "work › infra"),
        ] {
            assert_eq!(lane(workspace), (LaneKind::Label, title.into(), 0));
        }
        let t1s: Vec<&str> = (index.t1_choices.iter())
            .map(|(_, name)| name.as_str())
            .collect();
        assert_eq!(t1s.len(), 2, "{t1s:?}");
        assert!(t1s.contains(&"work") && t1s.contains(&"home"), "{t1s:?}");
        let card = index.card(&host, "wks_a_m5").unwrap();
        assert!(card.t1.contains(UNPLACED));
    }
}
