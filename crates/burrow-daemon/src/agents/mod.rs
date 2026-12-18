//! The agent manager: provider sessions, turns, permissions and attention.
//!
//! Behaviour follows Paseo's `agent-manager.ts` (0.11), as documented in
//! `docs/burrow/design.md`:
//!
//! - **Turns.** A prompt opens `foreground-turn-N` (or the provider's own
//!   name for it: Codex's `codex-turn-N`, a UUID for ACP agents, as in
//!   Paseo); a turn the agent starts by
//!   itself is `autonomous-turn-N` (one counter, as in Paseo's Claude
//!   provider, continued across restarts from the stored timeline). The
//!   manager announces `turn_started` and records the `user_message` itself,
//!   so the provider's own turn start for that turn is ignored.
//! - **Sends** go into the agent's inbox (Paseo 0.19.1's delivery, `inbox`).
//!   While a turn runs, a person's prompt replaces it (the default) or is
//!   steered into it when the provider can, and runs alone; an agent's is
//!   steered in where the provider can and else waits for the turn's end,
//!   when everything queued goes as one prompt. An agent's steer or
//!   interrupt carries what other agents queued before it; a Stop holds
//!   what is queued until the agent's next prompt.
//! - **Coalescing:** text and tool updates go through
//!   [`crate::coalesce::Coalescer`].
//! - **Attention** latches: `finished` when a turn ends (cancels included),
//!   `error` when it fails; only clearing, or archiving, resets it. A
//!   permission request is announced but does not set it.
//! - **Permissions** never time out. An interrupt or a failed turn denies
//!   what is left; archive drops them silently.
//! - **Lazy load.** Agents start their provider on first use after a restart.
//!
//! The work is split by seam: this module keeps the registry ([`Agents`]) and
//! the store helpers every part shares; `create` makes an agent,
//! `placement` decides where it lives, `live` runs one session, `cell` holds
//! what of an agent outlives its sessions (its run, its `inbox`, and where
//! its `prompts` stand), `messages` takes prompts in, `envelope` makes
//! their text, `dispatch` sends a turn's commands, `pump` sends what the
//! inbox releases, `permissions` answers and announces them, `requests`
//! serves the other agent requests, `providers` builds the providers
//! snapshot, `idle` lets CLI sessions go, and `import` makes an agent of a
//! session the provider's CLI started elsewhere. `queue` keeps each queue
//! across restarts; `queue_sync` and `queued` serve it on the wire.
//! `switch` moves a chat to another provider. `waiting` counts what each
//! agent waits on between turns.

mod cell;
mod create;
mod dispatch;
mod envelope;
mod idle;
mod import;
mod inbox;
mod live;
mod messages;
pub(crate) mod observe;
mod permissions;
pub(crate) mod placement;
mod prompts;
mod providers;
mod pump;
mod queue;
mod queue_sync;
mod queued;
mod receipt;
mod requests;
mod switch;
mod turn;
pub(crate) mod waiting;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use burrow_protocol::directory::{AgentCapabilities, AgentMode, AgentSnapshot};
use burrow_provider::{Command, Provider, ProviderInfo};
use serde_json::Value;
use tokio::sync::watch;

use crate::clock;
use crate::daemon::Daemon;
use crate::store::{Store, StoreEvent};

pub(crate) use create::create_then;
pub use create::{CreateAgent, PARENT_AGENT_LABEL, create, is_subagent};
pub use envelope::OUTSIDE_PREFIX;
pub use idle::{close, release_idle, release_idle_loop};
pub use import::{ImportSession, import_session};
pub use inbox::Switch;
pub use messages::{
    Asks, Busy, Delivered, Delivery, Receipt, Waited, send, send_from_outside, wait_bound,
    wait_bound_within,
};
pub(crate) use messages::{send_notice_once, send_switch, send_system, wait_bound_unless_held};
pub use permissions::{clear_attention, respond_permission};
pub(crate) use placement::{NewWorkspace, find_or_create_project, new_workspace, placement};
pub use providers::{announce_when_loaded, providers_snapshot, publish_providers};
pub(crate) use queue::{restore as restore_queues, resume as resume_queues};
pub(crate) use queued::withdraw_notice;
pub use queued::{promote_queued, read_queue, withdraw_queued};
pub use receipt::TOP_LEVEL_QUEUED;
pub use requests::{
    Setting, archive, cancel, check_mode, configure, delete, detach, refresh, rename_and_label,
    wait_for_finish, wait_for_turn,
};
pub(crate) use switch::recover_all as recover_switches;
pub(crate) use switch::sent as switch_sent;

use cell::AgentCell;
use live::Live;

/// Paseo's title limit.
const TITLE_LIMIT: usize = 60;
/// Paseo's notification preview limit.
const PREVIEW_LIMIT: usize = 220;

/// The providers this daemon offers, and the agents running right now.
///
/// # Lock order
///
/// Every path that holds more than one of these takes them in this order,
/// and never one higher up the list while it holds one lower down:
///
/// 1. [`AgentCell::op`](cell::AgentCell), the agent's operation lock
///    (async, held across awaits; taken while holding nothing below).
/// 2. [`Agents::cells`], the registry: [`ensure_live`](live::ensure_live)
///    holds it while a session starts, and takes what follows under it.
///    So whoever holds a run, an inbox, the store or a cell's log reaches
///    a cell only through what it holds (`Live::cell`), never through
///    `cell`, `known_cell`, `live`, `forget`, `remove_cell` or `sessions`.
/// 3. A session's gate (`Live::gate`): its event loop holds it for each
///    event, and a provider switch's commit takes it under the registry.
/// 4. The agent's run (`Live::run`, the cell's `run`).
/// 5. The agent's inbox (the cell's `delivery`).
/// 6. The store ([`Daemon::read`](crate::daemon::Daemon::read) and
///    `apply`): its closures take none of the above.
/// 7. Leaves, which take nothing while held: the cell's session slot, its
///    log of happenings and its outcomes, the retiring watch, the finish
///    notices' state ([`crate::mcp::finish`]), the providers' list.
#[derive(Default)]
pub struct Agents {
    providers: RwLock<BTreeMap<String, Offered>>,
    /// Every agent touched since start, each with what outlives its CLI.
    cells: Mutex<HashMap<String, Arc<AgentCell>>>,
    /// The timers each agent's inbox keeps ([`crate::daemon::Timing`]).
    inbox: inbox::Timing,
    /// Where each agent's inbox is saved, when the daemon has a home.
    persist: Option<crate::persist::Persist>,
    /// Where each agent's cell publishes its queue's changes.
    events: Option<cell::Events>,
    /// The agents whose queues were restored at start, until their pumps
    /// are started ([`queue::resume`]).
    restored: Mutex<Vec<String>>,
    /// The agents' pumps running now ([`pump`]): one per agent that has had
    /// a CLI session or a prompt, until the agent is deleted or the daemon
    /// stops.
    pumps: Arc<std::sync::atomic::AtomicUsize>,
    /// How each provider is found again ([`crate::discovery`]).
    pub(crate) watched: tokio::sync::Mutex<Vec<crate::discovery::Watched>>,
    /// When each unavailable provider was last probed again on demand
    /// ([`crate::discovery::recheck_if_unavailable`]).
    pub(crate) rechecked: Mutex<HashMap<String, std::time::Instant>>,
    /// True while the providers are first looked for at startup
    /// ([`crate::discovery::start`]), which runs while Burrow already
    /// listens, until their models are in and pushed to subscribers. Each
    /// registration also wakes its receivers, so
    /// [`until_found`](Self::until_found) can wait for one provider.
    discovering: watch::Sender<bool>,
    /// One provider switch request of an agent's message id at a time
    /// ([`messages::send_switch`]), while any is under way. Taken before any
    /// lock above.
    requests: Mutex<HashMap<(String, String), RequestLock>>,
}

/// A provider offered, and how many installs of its CLI were found so far:
/// an agent whose session started on an earlier one runs an old CLI.
#[derive(Clone)]
struct Offered {
    provider: Arc<dyn Provider>,
    install: u64,
}

/// [`Agents::request_lock`].
type RequestLock = Arc<tokio::sync::Mutex<()>>;

impl Agents {
    /// The lock a switch request of `message_id` to `agent_id` holds while it
    /// is under way. Locks no request is using any more are let go of.
    fn request_lock(&self, agent_id: &str, message_id: &str) -> RequestLock {
        let mut requests = self.requests.lock().unwrap_or_else(|p| p.into_inner());
        requests.retain(|_, lock| Arc::strong_count(lock) > 1);
        let key = (agent_id.to_string(), message_id.to_string());
        requests.entry(key).or_default().clone()
    }

    /// The registry of a daemon whose agents' inboxes close their quiet
    /// window after `quiet` without an arrival, and after `cap` at most.
    pub(crate) fn with_inbox(quiet: Duration, cap: Duration) -> Self {
        Self {
            inbox: inbox::Timing {
                quiet,
                cap,
                // As Paseo, which looks again as often as the window is long.
                retry: quiet,
            },
            ..Self::default()
        }
    }

    /// The registry, saving each agent's inbox through `persist`.
    pub(crate) fn saved_by(mut self, persist: Option<crate::persist::Persist>) -> Self {
        self.persist = persist;
        self
    }

    /// The registry, each agent's queue changes published to `events` (the
    /// daemon's change feed).
    pub(crate) fn published_to(
        mut self,
        events: tokio::sync::broadcast::Sender<Arc<StoreEvent>>,
    ) -> Self {
        self.events = Some(events);
        self
    }

    /// The agent's queue was restored: its pump starts with the server.
    fn restored(&self, agent_id: &str) {
        let mut restored = self.restored.lock().unwrap_or_else(|p| p.into_inner());
        restored.push(agent_id.to_string());
    }

    fn take_restored(&self) -> Vec<String> {
        std::mem::take(&mut *self.restored.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Offers `provider`, whose CLI was found, or is another than before.
    pub fn register(&self, provider: Arc<dyn Provider>) {
        self.offer(provider, 1);
    }

    /// Offers `provider` for the one there, its CLI the same: what it says
    /// may be new (its models), and agents keep the sessions they have.
    pub(crate) fn refresh(&self, provider: Arc<dyn Provider>) {
        self.offer(provider, 0);
    }

    fn offer(&self, provider: Arc<dyn Provider>, newer: u64) {
        let id = provider.info().id;
        let mut providers = self.providers.write().unwrap_or_else(|p| p.into_inner());
        let install = providers.get(&id).map_or(0, |was| was.install) + newer;
        providers.insert(id, Offered { provider, install });
        drop(providers);
        self.discovering.send_modify(|_| {});
    }

    /// The provider `id` as it is offered now.
    fn offered(&self, id: &str) -> Option<Offered> {
        let providers = self.providers.read().unwrap_or_else(|p| p.into_inner());
        providers.get(id).cloned()
    }

    /// Whether the providers are still being looked for at startup.
    pub fn discovering(&self) -> bool {
        *self.discovering.borrow()
    }

    /// Says discovery is under way, or over; for tests, a start whose
    /// providers are not all found yet.
    pub fn set_discovering(&self, discovering: bool) {
        self.discovering.send_replace(discovering);
    }

    /// Waits until the providers have been looked for at startup.
    pub async fn until_discovered(&self) {
        let mut discovering = self.discovering.subscribe();
        let _ = discovering.wait_for(|d| !*d).await;
    }

    /// Waits until the provider `id` is offered, or no longer can turn up
    /// at startup: what needs a provider waits for it then, rather than
    /// failing because Burrow answered before the provider was found.
    pub async fn until_found(&self, id: &str) {
        let mut discovering = self.discovering.subscribe();
        let _ = discovering
            .wait_for(|d| !*d || self.provider(id).is_some())
            .await;
    }

    pub fn provider(&self, id: &str) -> Option<Arc<dyn Provider>> {
        self.offered(id).map(|offered| offered.provider)
    }

    pub fn infos(&self) -> Vec<ProviderInfo> {
        self.all().iter().map(|p| p.info()).collect()
    }

    /// Each provider's CLI (version, install kind), in the order of [`infos`](Self::infos).
    pub fn clis(&self) -> Vec<Option<burrow_provider::CliInfo>> {
        self.all().iter().map(|p| p.cli()).collect()
    }

    /// Whether a provider is still finding out what it offers.
    pub(crate) fn any_loading(&self) -> bool {
        self.all().iter().any(|p| p.loading())
    }

    fn all(&self) -> Vec<Arc<dyn Provider>> {
        self.providers
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|offered| offered.provider.clone())
            .collect()
    }

    /// Every provider found, by id.
    pub fn by_id(&self) -> Vec<(String, Arc<dyn Provider>)> {
        (self
            .providers
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter())
        .map(|(id, offered)| (id.clone(), offered.provider.clone()))
        .collect()
    }

    /// Whether the agent has a provider session running.
    pub fn is_live(&self, agent_id: &str) -> bool {
        self.live(agent_id).is_some()
    }

    /// The agent's cell, made on first use.
    fn cell(&self, agent_id: &str) -> Arc<AgentCell> {
        self.cell_in(&mut self.cells_map(), agent_id)
    }

    /// [`cell`](Self::cell), for a caller that holds the registry.
    fn cell_in(
        &self,
        cells: &mut HashMap<String, Arc<AgentCell>>,
        agent_id: &str,
    ) -> Arc<AgentCell> {
        cells
            .entry(agent_id.to_string())
            .or_insert_with(|| {
                let (persist, events) = (self.persist.clone(), self.events.clone());
                Arc::new_cyclic(|me| {
                    AgentCell::new(agent_id, self.inbox, persist, events, me.clone())
                })
            })
            .clone()
    }

    /// Forgets a cell made only to clear a saved queue.
    fn forget_cell(&self, agent_id: &str) {
        self.cells_map().remove(agent_id);
    }

    /// The agent's cell, if it was touched since start.
    fn known_cell(&self, agent_id: &str) -> Option<Arc<AgentCell>> {
        self.cells_map().get(agent_id).cloned()
    }

    fn cells_map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<AgentCell>>> {
        self.cells.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn live(&self, agent_id: &str) -> Option<Arc<Live>> {
        self.cells_map().get(agent_id)?.session()
    }

    fn forget(&self, agent_id: &str) -> Option<Arc<Live>> {
        self.cells_map().get(agent_id)?.take_session()
    }

    /// Forgets a deleted agent's cell: what waited in its inbox is rejected,
    /// and its pump ends.
    fn remove_cell(&self, agent_id: &str) {
        let cell = self.cells_map().remove(agent_id);
        if let Some(cell) = cell {
            cell.close(true);
        }
    }

    /// How many agents' pumps run now.
    pub fn pumps(&self) -> usize {
        self.pumps.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Every session running now, with its agent's id.
    fn sessions(&self) -> Vec<(String, Arc<Live>)> {
        (self.cells_map().iter())
            .filter_map(|(id, cell)| Some((id.clone(), cell.session()?)))
            .collect()
    }

    /// Asks every running session to stop, and ends every agent's pump
    /// (daemon shutdown). Nothing more is sent, and nothing is dropped:
    /// what waits in an inbox stays saved, and the next start restores it
    /// (owner's decision Q2 of design-030; Paseo 0.19.1's `close`,
    /// `delivery.ts:1543-1555`).
    pub fn shutdown(&self) {
        let cells: Vec<Arc<AgentCell>> = self.cells_map().values().cloned().collect();
        for cell in &cells {
            cell.close(false);
        }
        let live: Vec<_> = (cells.iter())
            .filter_map(|cell| cell.take_session())
            .collect();
        for agent in live {
            let _ = agent.commands.send(Command::Shutdown);
        }
    }

    /// [`shutdown`](Self::shutdown), then waits up to `within` for every
    /// session's CLI to be gone. Each CLI leads a process group of its own
    /// ([`burrow_provider::group`]), so a service manager stopping Burrow
    /// does not reach them; Burrow ends them before it exits.
    pub async fn stop_all(&self, within: Duration) {
        let ended: Vec<watch::Receiver<bool>> = (self.sessions().iter())
            .map(|(_, agent)| agent.ended.subscribe())
            .collect();
        self.shutdown();
        // The dispatches in flight are answered, so what they leave behind
        // is saved as it stands (`close` waits for them, `:1234-1240`).
        let answered = async {
            while self.pumps() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let _ = tokio::time::timeout(within, answered).await;
        if ended.is_empty() {
            return;
        }
        let all = futures_util::future::join_all(ended.into_iter().map(|mut ended| async move {
            let _ = ended.wait_for(|ended| *ended).await;
        }));
        let _ = tokio::time::timeout(within, all).await;
        // What ignored the group's SIGTERM gets its SIGKILL before Burrow,
        // whose thread sends it, exits.
        tokio::time::sleep(burrow_provider::group::KILL_AFTER + Duration::from_millis(200)).await;
    }
}

// --- snapshot helpers ---------------------------------------------------

pub(crate) fn capabilities(info: &ProviderInfo) -> AgentCapabilities {
    let c = info.capabilities;
    AgentCapabilities {
        supports_streaming: c.streaming,
        supports_session_persistence: c.session_persistence,
        supports_dynamic_modes: c.dynamic_modes,
        supports_mcp_servers: c.mcp_servers,
        supports_reasoning_stream: c.reasoning_stream,
        supports_tool_invocations: c.tool_invocations,
        supports_active_turn_steering: c.steer,
    }
}

pub(crate) fn modes(info: &ProviderInfo) -> Vec<AgentMode> {
    info.modes
        .iter()
        .map(|m| AgentMode {
            id: m.id.clone(),
            label: m.label.clone(),
            description: m.description.clone(),
        })
        .collect()
}

/// Paseo's title rule: the first non-empty line, whitespace collapsed, at
/// most 60 characters.
pub fn derive_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = collapsed.chars().take(TITLE_LIMIT).collect();
    Some(cut.trim().to_string()).filter(|t| !t.is_empty())
}

/// Notification preview text: markdown markers stripped, whitespace
/// collapsed, at most 220 characters.
pub fn preview(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with("```") || line.chars().all(|c| c == '-' || c == '*' || c == '_') {
            plain.push(' ');
            continue;
        }
        let line = line.trim_start_matches(['#', '>', ' ']);
        let line = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .unwrap_or(line);
        plain.push_str(line);
        plain.push(' ');
    }
    let plain: String = plain.replace(['`', '*', '~'], "");
    let collapsed = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > PREVIEW_LIMIT {
        let cut: String = collapsed.chars().take(PREVIEW_LIMIT - 3).collect();
        format!("{}...", cut.trim_end())
    } else {
        collapsed
    }
}

/// Applies `change` to an active agent's snapshot, bumps `updatedAt`, saves
/// it and publishes the upsert. Returns the new snapshot.
/// The CLI the agent's process runs; current is what the host's provider is
/// now, when it differs from the one the agent started with.
fn live_cli(
    live: &Live,
    current: Option<&Arc<dyn Provider>>,
) -> Option<burrow_protocol::directory::AgentCli> {
    let version = live.provider.cli()?.version;
    let newer_installed = current
        .filter(|current| !Arc::ptr_eq(current, &live.provider))
        .and_then(|current| current.cli())
        .is_some_and(|now| now.version != version);
    Some(burrow_protocol::directory::AgentCli {
        version,
        newer_installed,
    })
}

/// Sets what an agent's `cli` says, telling clients only when it changed.
fn set_cli(daemon: &Daemon, agent_id: &str, cli: Option<burrow_protocol::directory::AgentCli>) {
    let same = daemon
        .read(|store| store.agents.get(agent_id).map(|a| a.cli == cli))
        .unwrap_or(true);
    if !same {
        update_quietly(daemon, agent_id, |agent| agent.cli = cli);
    }
}

/// After providers were found again: each running agent says which CLI its
/// process runs and whether the host has a newer one, which it switches to
/// at its next prompt.
pub fn refresh_cli_versions(daemon: &Arc<Daemon>) {
    for (agent_id, live) in daemon.agents.sessions() {
        let current = daemon.agents.provider(&live.info.id);
        set_cli(daemon, &agent_id, live_cli(&live, current.as_ref()));
    }
}

fn update(
    daemon: &Daemon,
    agent_id: &str,
    change: impl FnOnce(&mut AgentSnapshot),
) -> Option<AgentSnapshot> {
    apply_change(daemon, agent_id, true, change)
}

/// [`update`] that keeps `updatedAt`, which clients read as the agent's last
/// activity: for what Paseo does not count as activity (clearing attention
/// on a loaded agent, closing its runtime) and for Burrow's own `cli`.
/// Paseo's app takes an upsert whose `updatedAt` did not move
/// (`agent-directory-update-policy.ts`: incoming `>=` current).
fn update_quietly(
    daemon: &Daemon,
    agent_id: &str,
    change: impl FnOnce(&mut AgentSnapshot),
) -> Option<AgentSnapshot> {
    apply_change(daemon, agent_id, false, change)
}

fn apply_change(
    daemon: &Daemon,
    agent_id: &str,
    activity: bool,
    change: impl FnOnce(&mut AgentSnapshot),
) -> Option<AgentSnapshot> {
    daemon.apply(|store| {
        let Some(mut agent) = store.agents.get(agent_id).cloned() else {
            return (None, Vec::new());
        };
        change(&mut agent);
        if activity {
            agent.updated_at = clock::after(&agent.updated_at);
        }
        let events = store.upsert_agent(agent.clone());
        (Some(agent), events)
    })
}

fn publish(daemon: &Daemon, events: Vec<StoreEvent>) {
    daemon.apply(|_| ((), events));
}

fn stream(daemon: &Daemon, agent_id: &str, event: Value) {
    publish(
        daemon,
        vec![StoreEvent::Stream {
            agent_id: agent_id.into(),
            event,
            timestamp: clock::now_iso(),
        }],
    );
}

fn record(daemon: &Daemon, agent_id: &str, turn: Option<String>, item: Value) {
    daemon.apply(|store| {
        let event = store.append_timeline(agent_id, item, turn, clock::now_iso());
        ((), event.into_iter().collect())
    });
}

/// The highest `*-turn-N` number in an agent's stored timeline.
fn last_turn_number(store: &mut Store, agent_id: &str) -> u64 {
    store
        .ensure_timeline(agent_id)
        .map(|timeline| {
            timeline
                .rows()
                .iter()
                .filter_map(|row| row.turn_id.as_deref())
                .filter_map(|turn| turn.rsplit_once("-turn-"))
                .filter_map(|(_, n)| n.parse::<u64>().ok())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

fn last_assistant_text(store: &Store, agent_id: &str) -> String {
    store
        .timeline(agent_id)
        .map(|timeline| reply_text(timeline.rows()))
        .unwrap_or_default()
}

/// The seq of the last row of the agent's timeline, 0 for none.
fn last_seq(store: &Store, agent_id: &str) -> u64 {
    (store.timeline(agent_id))
        .and_then(|timeline| timeline.rows().last())
        .map_or(0, |row| row.seq)
}

/// The agent's latest reply, reading its timeline up to row `upto` (all of
/// it with none), from disk when it is not loaded: Paseo's
/// `getLastAssistantMessage` (Codex's M6b review 25).
pub(crate) fn reply_upto(daemon: &Daemon, agent_id: &str, upto: Option<u64>) -> Option<String> {
    daemon.apply(|store| {
        let rows = store.ensure_timeline(agent_id).map(|t| t.rows().to_vec());
        (rows.and_then(|rows| last_reply(&rows, upto)), Vec::new())
    })
}

/// The turn of the last timeline row that has one.
fn last_turn(store: &Store, agent_id: &str) -> Option<String> {
    let timeline = store.timeline(agent_id)?;
    (timeline.rows().iter().rev()).find_map(|row| row.turn_id.clone())
}

/// The text of the latest reply in `rows`, or none.
pub(crate) fn reply_text(rows: &[crate::timeline::Row]) -> String {
    last_reply(rows, None).unwrap_or_default()
}

/// The latest reply in `rows` up to the row `upto` (all with none), as
/// Paseo's `readLastAssistantMessage` reads one (`assistant-message.ts` at
/// v0.19.1): back to the latest assistant message, its chunks while they
/// are of the same turn and message (a notice between two chunks of one
/// message id does not part them), whatever came after it.
pub(crate) fn last_reply(rows: &[crate::timeline::Row], upto: Option<u64>) -> Option<String> {
    let reply = |row: &crate::timeline::Row| row.item["type"] == "assistant_message";
    let message = |row: &crate::timeline::Row| row.item["messageId"].as_str().map(str::to_string);
    let mut chunks: Vec<&str> = Vec::new();
    let mut next: Option<&crate::timeline::Row> = None;
    let newest_first = (rows.iter().rev()).filter(|row| upto.is_none_or(|upto| row.seq <= upto));
    for row in newest_first {
        if let Some(later) = next {
            let continues = reply(row)
                && row.turn_id == later.turn_id
                && (message(later).is_none() || message(later) == message(row));
            if !continues {
                let notice = row.item["type"] == "notification"
                    && message(later).is_some()
                    && (row.turn_id.is_none() || row.turn_id == later.turn_id);
                if notice {
                    continue;
                }
                break;
            }
        }
        if reply(row) {
            chunks.push(row.item["text"].as_str().unwrap_or_default());
            next = Some(row);
        }
    }
    (!chunks.is_empty()).then(|| chunks.iter().rev().copied().collect())
}

/// [`last_assistant_text`] of one turn: the latest reply among its rows.
fn turn_text(store: &Store, agent_id: &str, turn: &str) -> String {
    let Some(timeline) = store.timeline(agent_id) else {
        return String::new();
    };
    let rows: Vec<crate::timeline::Row> = (timeline.rows().iter())
        .filter(|row| row.turn_id.as_deref() == Some(turn))
        .cloned()
        .collect();
    reply_text(&rows)
}

/// The error a turn failed with, from the row its failure left
/// (`<turn>:error`).
fn turn_error(store: &Store, agent_id: &str, turn: &str) -> Option<String> {
    let id = format!("{turn}:error");
    let timeline = store.timeline(agent_id)?;
    // Burrow's own error row: an assistant message it wrote, never a
    // prompt a sender gave that id (Codex's M7b review 22).
    let error_row = |row: &&crate::timeline::Row| {
        row.item["type"] == "assistant_message"
            && row.item["messageId"] == id.as_str()
            && (row.item["text"].as_str()).is_some_and(|text| text.starts_with("[System Error]"))
    };
    let row = timeline.rows().iter().rev().find(error_row)?;
    let text = row.item["text"].as_str().unwrap_or_default();
    let text = text.strip_prefix("[System Error] ").unwrap_or(text);
    Some(if text.trim().is_empty() {
        "Agent failed".into()
    } else {
        text.to_string()
    })
}

/// While the providers are still being looked for at startup, waits for the
/// provider of the agent `key` names ([`Agents::until_found`]).
pub async fn until_provider_of(daemon: &Daemon, key: &str) {
    if !daemon.agents.discovering() {
        return;
    }
    let provider = daemon.read(|store| store.find_agent(key).map(|a| a.provider.clone()));
    if let Some(provider) = provider {
        daemon.agents.until_found(&provider).await;
    }
}

fn resolve(daemon: &Daemon, key: &str) -> Result<String, String> {
    daemon
        .read(|store| store.find_agent(key).map(|a| a.id.clone()))
        .ok_or_else(|| format!("Agent not found: {key}"))
}

fn unarchive(daemon: &Daemon, agent_id: &str) {
    daemon.apply(|store| ((), store.unarchive_agent(agent_id)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_follow_paseo() {
        assert_eq!(
            derive_title("\n\n  fix   the\tflaky test \nmore").as_deref(),
            Some("fix the flaky test")
        );
        let long = "x".repeat(80);
        assert_eq!(derive_title(&long).unwrap().len(), 60);
        assert_eq!(derive_title("   \n "), None);
    }

    #[test]
    fn previews_strip_markdown_and_cut_at_220() {
        assert_eq!(
            preview("# Done\n\n- **all** `tests` pass"),
            "Done all tests pass"
        );
        let long = "word ".repeat(100);
        let cut = preview(&long);
        assert!(cut.ends_with("...") && cut.chars().count() <= 220);
    }
}
