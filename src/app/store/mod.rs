//! The live fleet: one WebSocket per saved host, the merged directory, and
//! the agent conversations the user has open.
//!
//! Views observe [`FleetStore`] for directory changes and an [`AgentSession`]
//! for one conversation. Nothing else talks to a daemon.
//!
//! This file owns the connections: the store itself, its events and the
//! bootstrap of each host, and the request plumbing. The rest is split by
//! what it keeps: [`session`] (open conversations and the composer),
//! [`subagents`], [`terminals`] and [`actions`] (labels, images, archiving,
//! providers, creating things).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use fleet::filter::{Filter, shown_hosts, shown_labels};
use fleet::sync::{Bootstrap, HostSync, Loaded, Step};
use fleet::timeline::Follow;
use fleet::{Connection, Fleet, HostConfig, HostId};
use gpui_kit::gpui::{App, AppContext, Context, Entity, EventEmitter, Task};
use paseo_client::{Client, Config, ConnState, Event, LinkHealth};
use serde_json::Value;

mod actions;
mod session;
mod subagents;
mod terminals;

pub use session::{AgentSession, SessionPromptIndex};
use terminals::TerminalList;
pub use terminals::{TerminalSession, TerminalWatch};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelChange {
    pub name: String,
    pub color: String,
    pub assigned: bool,
}

pub struct LabelBatch {
    pub applied: Vec<LabelChange>,
    pub error: Option<String>,
}

fn reply_error(payload: &Value) -> Option<String> {
    payload["error"]
        .as_str()
        .map(str::to_string)
        .or_else(|| (payload["accepted"] == false).then(|| "The host declined".to_string()))
}

/// What an archive left on disk, for the user.
fn left_behind(payload: &Value) -> Option<String> {
    let left = &payload["directoryLeftBehind"];
    let (path, reason) = (left["path"].as_str()?, left["reason"].as_str()?);
    Some(format!(
        "Archived, but its worktree was kept at {path}. {reason}"
    ))
}

async fn send_request(
    client: &Client,
    message: Value,
    timeout: std::time::Duration,
) -> Result<Value, String> {
    client
        .request_with_timeout(message, timeout)
        .await
        .map_err(|error| error.to_string())
}

/// A workspace [`FleetStore::create_workspace`] made.
#[derive(Debug, Clone)]
pub struct Created {
    pub workspace: String,
    /// Where it works on the host.
    pub directory: String,
    /// Its first agent, none when none was asked for, or why that failed
    /// although the workspace was made.
    pub agent: Result<Option<String>, String>,
}

/// Whether a host's providers are there to pick from, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProvidersState {
    Ready,
    Loading,
    Offline,
    Failed(String),
}

impl ProvidersState {
    /// What a provider picker says when it has nothing to offer.
    pub fn label(&self) -> &str {
        match self {
            ProvidersState::Ready => "No providers",
            ProvidersState::Loading => "Loading providers…",
            ProvidersState::Offline => "Host offline",
            ProvidersState::Failed(_) => "Providers unavailable",
        }
    }
}

pub enum FleetEvent {
    /// Some host's directory or connection changed.
    Changed,
    /// The filter changed or hides something more: what is already up may
    /// name it.
    Filtered,
    /// A request failed in a way the user should see.
    Toast(String),
    /// An agent finished, failed, or needs permission.
    Attention {
        host: HostId,
        agent_id: String,
        workspace_id: Option<String>,
        reason: String,
        title: String,
        body: String,
    },
}

struct HostLink {
    client: Client,
    /// The link's generation and epoch, the conversations streamed on it,
    /// and the pushes held while it bootstraps.
    sync: HostSync,
    /// Terminals whose PTY we want attached. Slots are per connection.
    open_terminals: BTreeSet<String>,
    terminal_slots: HashMap<u8, String>,
    /// Frames for a slot not yet known, held a moment: a host can send a
    /// terminal's screen right behind the reply that names its slot, before
    /// the reply has been read. Replayed when the slot is.
    early_frames: Vec<(std::time::Instant, Vec<u8>)>,
}

/// Writes can take a while on a busy daemon (archive waits for the provider
/// to shut down); the reference client allows a minute.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub struct FleetStore {
    /// What there is to show: all of it, unless a [`Filter`] is set.
    pub fleet: Fleet,
    filter: Option<Arc<dyn Filter>>,
    /// Bumped when the filter changes or hides something more, for views
    /// that cache what they show.
    pub filter_revision: u64,
    /// Bumped by each [`Self::set_filter`].
    pub filter_changes: u64,
    /// Every saved host, also those the filter keeps off.
    configured: Vec<HostConfig>,
    /// Reef's label catalog, whole.
    catalog: Option<fleet::labels::Catalog>,
    links: HashMap<HostId, HostLink>,
    sessions: HashMap<(HostId, String), Entity<AgentSession>>,
    /// Provider subagents of the agents with open conversations, by host and
    /// parent agent, oldest first.
    provider_subagents: HashMap<(HostId, String), Vec<fleet::subagents::Subagent>>,
    /// Provider subagents taken off their parent's track, as host, parent
    /// and id. Kept for this run only, as Paseo does.
    hidden_provider_subagents: std::collections::HashSet<(HostId, String, String)>,
    /// Open provider subagent conversations, by host, parent and subagent.
    subagent_sessions: HashMap<(HostId, String, String), Entity<AgentSession>>,
    subagent_viewers: HashMap<(HostId, String, String), usize>,
    /// Bumped whenever `provider_subagents` changes.
    pub subagents_revision: u64,
    /// Subagent tabs this client has told their host it has open.
    open_tab_marks: BTreeSet<(HostId, String)>,
    subagent_tabs: BTreeSet<(HostId, String)>,
    tab_mark_pending: BTreeSet<(HostId, String, bool)>,
    tab_mark_retry_at: HashMap<(HostId, String, bool), i64>,
    /// Changes only when a streamed conversation is added or removed.
    /// Store observers must not assume every notification changes the directory.
    sessions_revision: u64,
    terminals: HashMap<(HostId, String), Entity<TerminalSession>>,
    terminal_lists: HashMap<(HostId, String), TerminalList>,
    // Used only by tab reconciliation, never by lane or card cache keys.
    terminal_nav_revision: u64,
    terminal_watch_sets: HashMap<&'static str, Vec<TerminalWatch>>,
    terminal_watch_request: u64,
    /// Tabs the user closed; kept out of reconciliation until the daemon drops them.
    closing_terminals: HashMap<HostId, BTreeSet<String>>,
    client_id: String,
    /// Providers each host offers, loaded on first need, dropped when the
    /// host reconnects, and refreshed when the daemon says they changed.
    pub providers: HashMap<HostId, Vec<fleet::providers::Provider>>,
    providers_loading: BTreeSet<HostId>,
    /// Why a host's providers could not be loaded; the next ask retries.
    providers_failed: HashMap<HostId, String>,
    /// The `snapshotHash` of each host's providers as last loaded, so a
    /// `providers_snapshot_update` that only names a hash can say whether
    /// they changed.
    providers_hash: HashMap<HostId, String>,
    /// Hosts whose providers changed while a load was in flight: that
    /// load's answer may predate the change, so it is asked again.
    providers_stale: BTreeSet<HostId>,
    /// Each host's CLIs and models, to tell when one upgrades or a model
    /// comes ([fleet::cli_watch]), and whether a flush is already waiting.
    pub cli_watch: fleet::cli_watch::Watch,
    cli_flush_scheduled: bool,
    /// Answers to permissions and questions the daemon refused, by host and
    /// request id, with its reason, for the card that sent them.
    refused_answers: HashMap<(HostId, String), String>,
    /// `agent.queue.update`s that came before their subscription's sync
    /// response was applied, by host; see [`Self::on_queue_update`].
    early_queue_updates: std::collections::VecDeque<(HostId, Value)>,
    /// The fleet is `CRUSTEO_STRESS`'s, so a conversation opened starts
    /// with a short made-up exchange instead of asking a daemon.
    stress: bool,
    /// Pushes a synthetic daemon owes after answering a request; the churn
    /// loop delivers them.
    stress_pushes: std::cell::RefCell<Vec<(HostId, Value)>>,
    next_generation: u64,
    /// Bumped on each directory change; cheap change detection for views.
    pub revision: u64,
    /// Requests awaiting acknowledgement/directory confirmation, keyed by attempt.
    workspace_archives: fleet::workspace_archive::PendingArchives,
    /// What changed in which host's directory, oldest first, for views that
    /// patch what they derived. Entry `i` has sequence `change_base + i`.
    change_log: std::collections::VecDeque<FleetChange>,
    change_base: u64,
    /// Images read from daemons for the conversations on screen.
    pub images: crate::app::images::ImageCache,
    /// In reef mode, the Reef the hosts come from and how the last ask went.
    pub reef: Option<ReefStatus>,
    /// Link health from Reef's `/api/hosts`, by host. Empty in standalone
    /// mode, where each host's own connection is read instead.
    reef_links: HashMap<HostId, LinkHealth>,
    /// What agents no host lists any more were called, by the key a row names
    /// them by; None for one Reef does not know, or has yet to say.
    recorded_names: HashMap<String, Option<String>>,
    /// Bumped when one is learnt.
    pub names_revision: u64,
}

/// Reef mode's state, for the Hosts screen.
#[derive(Debug, Clone)]
pub struct ReefStatus {
    pub url: String,
    /// Why the last ask failed; the hosts are then the last list Reef gave.
    pub error: Option<String>,
    /// When a list last arrived, as `now_millis`.
    pub synced_at: Option<i64>,
    pub link: crate::app::reef::ReefLink,
    /// Every host Reef keeps in `hosts.json`, including paused hosts that
    /// Reef is not dialing.
    pub hosts: Vec<crate::app::reef::ReefHost>,
    /// Reef's "agents can message agents on other hosts", once read; a Reef
    /// from before the setting leaves it unknown.
    pub routing: Option<bool>,
    /// Why turning it on or off failed.
    pub routing_error: Option<String>,
    /// Reef as a find source, which knows whether Reef offers Ask.
    pub find: Option<std::sync::Arc<crate::app::find::ReefFind>>,
    /// Asks the loop following Reef to ask again now.
    wake: flume::Sender<()>,
}

/// One directory change on one host. A change the directories did not
/// journal (a host list or connection change) is logged as `Bulk` with an
/// empty host.
#[derive(Debug, Clone)]
pub struct FleetChange {
    pub host: HostId,
    pub change: fleet::DirChange,
}

/// The log keeps this many changes; a reader further behind rebuilds.
const CHANGE_LOG_LIMIT: usize = 8192;

impl EventEmitter<FleetEvent> for FleetStore {}

impl FleetStore {
    pub fn new(
        hosts: Vec<HostConfig>,
        filter: Option<Arc<dyn Filter>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut fleet = Fleet::new(shown_hosts(hosts.clone(), filter.as_deref()));
        fleet.set_filter(filter.clone(), None);
        let mut store = Self {
            fleet,
            filter,
            filter_revision: 0,
            filter_changes: 0,
            configured: hosts,
            catalog: None,
            links: HashMap::new(),
            sessions: HashMap::new(),
            provider_subagents: HashMap::new(),
            hidden_provider_subagents: Default::default(),
            subagent_sessions: HashMap::new(),
            subagent_viewers: HashMap::new(),
            subagents_revision: 0,
            open_tab_marks: BTreeSet::new(),
            subagent_tabs: BTreeSet::new(),
            tab_mark_pending: BTreeSet::new(),
            tab_mark_retry_at: HashMap::new(),
            sessions_revision: 0,
            terminals: HashMap::new(),
            terminal_lists: HashMap::new(),
            terminal_nav_revision: 0,
            terminal_watch_sets: HashMap::new(),
            terminal_watch_request: 0,
            closing_terminals: HashMap::new(),
            client_id: crate::app::config::client_id(),
            providers: HashMap::new(),
            providers_loading: BTreeSet::new(),
            providers_failed: HashMap::new(),
            providers_hash: HashMap::new(),
            providers_stale: BTreeSet::new(),
            cli_watch: fleet::cli_watch::Watch::default(),
            cli_flush_scheduled: false,
            refused_answers: HashMap::new(),
            early_queue_updates: Default::default(),
            stress: false,
            stress_pushes: Default::default(),
            next_generation: 0,
            revision: 0,
            workspace_archives: Default::default(),
            change_log: Default::default(),
            change_base: 0,
            images: Default::default(),
            reef: None,
            reef_links: HashMap::new(),
            recorded_names: HashMap::new(),
            names_revision: 0,
        };
        if let Some(stress) = crate::app::stress::from_env() {
            store.fleet = stress.fleet(now_millis());
            store.stress = true;
            store.start_stress(stress, cx);
            return store;
        }
        // Reef mode first: hosts it passes through are opened with its token.
        match crate::app::config::reef_link() {
            Ok(Some(link)) => store.follow_reef(link, cx),
            Ok(None) => {}
            // Reef mode with no hosts, saying why on the Hosts screen,
            // rather than running standalone as if reef.json were not there.
            Err(error) => {
                eprintln!("crusteo: {error}");
                let (wake, _) = flume::bounded(1);
                store.reef = Some(ReefStatus {
                    url: "reef.json".into(),
                    error: Some(error),
                    synced_at: None,
                    link: Default::default(),
                    hosts: Vec::new(),
                    routing: None,
                    routing_error: None,
                    find: None,
                    wake,
                });
            }
        }
        let ids: Vec<HostId> = store.fleet.hosts.iter().map(|h| h.id().clone()).collect();
        for id in ids {
            store.connect(&id, cx);
        }
        store
    }

    /// Reef mode: turns Reef's "agents can message agents on other hosts"
    /// on or off, for the whole fleet.
    pub fn set_agent_routing(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(status) = self.reef.as_mut() else {
            return;
        };
        let link = status.link.clone();
        status.routing = Some(on);
        status.routing_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let edit = serde_json::json!({ "agent_routing": on });
            let answer = cx
                .background_spawn(async move { link.settings(Some(&edit)) })
                .await;
            let _ = this.update(cx, |store, cx| {
                let Some(status) = store.reef.as_mut() else {
                    return;
                };
                match answer {
                    Ok(settings) => match settings["agent_routing"].as_bool() {
                        Some(now) => status.routing = Some(now),
                        None => {
                            status.routing = None;
                            status.routing_error =
                                Some("This Reef is too old for the setting: upgrade it".into());
                        }
                    },
                    Err(error) => {
                        status.routing = Some(!on);
                        status.routing_error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Reef mode: adds, updates or removes a host at Reef (`POST /api/hosts`)
    /// and applies the returned host list immediately.
    pub fn edit_reef_hosts(
        &mut self,
        edit: serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::gpui::Task<Result<(), String>>> {
        let link = self.reef.as_ref().map(|status| status.link.clone())?;
        if link.url.trim().is_empty() {
            return None;
        }
        let reconnect_host = (edit["op"].as_str() == Some("update")
            && (edit.get("endpoint").is_some()
                || edit.get("password").is_some()
                || edit["clear_password"].as_bool() == Some(true)))
        .then(|| edit["name"].as_str().map(HostId::new))
        .flatten();
        Some(cx.spawn(async move |this, cx| {
            let answer = cx
                .background_spawn(async move { link.edit_hosts(&edit) })
                .await;
            this.update(cx, |store, cx| match answer {
                Ok(crate::app::reef::HostList {
                    hosts,
                    reef_hosts,
                    links,
                }) => {
                    let should_reconnect = reconnect_host.as_ref().is_some_and(|id| {
                        store.fleet.host(id).is_some() && hosts.iter().any(|h| &h.id == id)
                    });
                    if let Some(status) = store.reef.as_mut() {
                        status.error = None;
                        status.synced_at = Some(now_millis());
                        status.hosts = reef_hosts;
                    }
                    store.filter_reef_hosts();
                    store.reef_links = links;
                    if hosts != store.configured {
                        store.set_hosts(hosts, cx);
                    } else {
                        if should_reconnect && let Some(id) = reconnect_host.as_ref() {
                            store.reconnect(id);
                        }
                        cx.notify();
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            })
            .map_err(|_| "closed".to_string())?
        }))
    }

    /// Reef mode: asks Reef for its hosts now and every
    /// [`crate::app::reef::EVERY`], and makes them the fleet when they
    /// change. A failed ask keeps the hosts there are and says why.
    fn follow_reef(&mut self, link: crate::app::reef::ReefLink, cx: &mut Context<Self>) {
        let (wake, woken) = flume::bounded(1);
        self.reef = Some(ReefStatus {
            url: link.url.clone(),
            error: None,
            synced_at: None,
            link: link.clone(),
            hosts: Vec::new(),
            routing: None,
            routing_error: None,
            find: Some(std::sync::Arc::new(crate::app::find::ReefFind::new(
                link.clone(),
            ))),
            wake: wake.clone(),
        });
        // The poll: a wake every EVERY, until the loop below is gone.
        let executor = cx.background_executor().clone();
        cx.background_spawn(async move {
            loop {
                executor.timer(crate::app::reef::EVERY).await;
                if wake.send_async(()).await.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                let ask = link.clone();
                let (answer, settings) = cx
                    .background_spawn(async move { (ask.fetch(), ask.settings(None).ok()) })
                    .await;
                let alive = this.update(cx, |store, cx| {
                    let status = store.reef.as_mut().expect("reef mode");
                    if let Some(on) = settings.as_ref().and_then(|s| s["agent_routing"].as_bool()) {
                        status.routing = Some(on);
                    }
                    if let (Some(find), Some(settings)) = (&status.find, &settings) {
                        find.offer(settings);
                    }
                    match answer {
                        Ok(fetched) => {
                            status.error = None;
                            status.synced_at = Some(now_millis());
                            let crate::app::reef::Fetched {
                                hosts,
                                reef_hosts,
                                links,
                                labels,
                            } = fetched;
                            status.hosts = reef_hosts;
                            store.filter_reef_hosts();
                            store.reef_links = links;
                            store.set_catalog(labels, cx);
                            if hosts != store.configured {
                                store.set_hosts(hosts, cx);
                            } else {
                                cx.notify();
                            }
                        }
                        Err(error) => {
                            status.error = Some(error);
                            cx.notify();
                        }
                    }
                });
                if alive.is_err() {
                    break;
                }
                // The next poll, or sooner when an agent names a new label.
                if woken.recv_async().await.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Every saved host's id and name, in the user's order.
    pub fn host_labels(&self) -> Vec<(HostId, String)> {
        (self.fleet.hosts.iter())
            .map(|h| (h.id().clone(), h.name().to_string()))
            .collect()
    }

    fn connect(&mut self, name: &HostId, cx: &mut Context<Self>) {
        let Some(host) = self.fleet.host_mut(name) else {
            return;
        };
        let Some(endpoint) = host
            .config
            .endpoint
            .clone()
            .filter(|e| !e.trim().is_empty())
        else {
            host.connection = Connection::Offline("No address saved".into());
            return;
        };
        host.connection = Connection::Connecting;
        // Through Reef's pass-through, with its device token.
        let through = (self.reef.as_ref()).filter(|reef| reef.link.passes(&endpoint));
        let bearer = through.and_then(|reef| reef.link.token.clone());
        let relayed = through.is_some();
        let mut config = Config::new(endpoint, self.client_id.clone());
        config.password = host.config.password.clone();
        config.bearer = bearer;
        config.relayed = relayed;
        let client = Client::connect(config);
        let events = client.events();
        self.next_generation += 1;
        let generation = self.next_generation;
        // Conversations already open keep streaming on the new link.
        let watched: BTreeSet<String> = self
            .sessions
            .keys()
            .filter(|(h, _)| h == name)
            .map(|(_, agent)| agent.clone())
            .collect();
        let open_terminals = self
            .terminals
            .keys()
            .filter(|(h, _)| h == name)
            .map(|(_, id)| id.clone())
            .collect();
        self.links.insert(
            name.clone(),
            HostLink {
                client,
                sync: HostSync::new(generation).watching(watched),
                open_terminals,
                terminal_slots: HashMap::new(),
                early_frames: Vec::new(),
            },
        );
        let name = name.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                let alive = this
                    .update(cx, |store, cx| {
                        if store
                            .links
                            .get(&name)
                            .is_some_and(|l| l.sync.accepts(generation))
                        {
                            store.on_event(&name, event, cx);
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// Replaces the saved host list, reconnecting what changed.
    /// Saves hosts as the fleet; one without an id gets one first.
    pub fn set_hosts(&mut self, mut hosts: Vec<HostConfig>, cx: &mut Context<Self>) {
        if self.reef.is_none()
            && let Some(filter) = &self.filter
        {
            // The Hosts screen saves the hosts it shows; those it does not
            // must not be lost with them.
            for unseen in (self.configured.iter()).filter(|host| filter.hides_host(&host.name)) {
                // One added by the same name does not replace what cannot be
                // seen, with its address and password.
                if hosts.iter().any(|host| host.name == unseen.name) {
                    cx.emit(FleetEvent::Toast("A host has that name already".into()));
                    hosts.retain(|host| host.name != unseen.name);
                }
                hosts.push(unseen.clone());
            }
        }
        fleet::assign_ids(&mut hosts);
        crate::app::config::save_hosts(&hosts);
        self.configured = hosts;
        self.show_hosts(cx);
    }

    /// Makes the fleet the saved hosts the filter lets be shown. The others
    /// are not connected to.
    fn show_hosts(&mut self, cx: &mut Context<Self>) {
        let hosts = shown_hosts(self.configured.clone(), self.filter.as_deref());
        let old: HashMap<HostId, HostConfig> = self
            .fleet
            .hosts
            .iter()
            .map(|h| (h.id().clone(), h.config.clone()))
            .collect();
        self.fleet = self.fleet.with_hosts(hosts.clone());
        if self.filter.is_some() {
            (self.fleet).set_filter(self.filter.clone(), self.catalog.as_ref());
        }
        for config in &hosts {
            if old.get(&config.id) != Some(config) {
                self.links.remove(&config.id);
                self.connect(&config.id, cx);
            }
        }
        self.links.retain(|id, _| hosts.iter().any(|h| &h.id == id));
        self.changed(cx);
    }

    /// Keeps what `filter` names off every screen; none shows everything
    /// again. Nothing is told to a host.
    pub fn set_filter(&mut self, filter: Option<Arc<dyn Filter>>, cx: &mut Context<Self>) {
        self.filter = filter;
        self.filter_revision += 1;
        self.filter_changes += 1;
        self.show_labels();
        self.fleet
            .set_filter(self.filter.clone(), self.catalog.as_ref());
        self.filter_reef_hosts();
        if let Some(reef) = &self.reef {
            // Reef's own host list has to be read again to show what the
            // last filter took out of it.
            let _ = reef.wake.try_send(());
        }
        self.show_hosts(cx);
        cx.emit(FleetEvent::Filtered);
    }

    pub fn filter(&self) -> Option<&Arc<dyn Filter>> {
        self.filter.as_ref()
    }

    /// Whether the filter keeps saved host `id` off.
    pub fn hides_host(&self, id: &HostId) -> bool {
        self.filter.as_ref().is_some_and(|filter| {
            (self.configured.iter()).any(|host| &host.id == id && filter.hides_host(&host.name))
        })
    }

    /// Whether agent `id` may be shown, of `host` if that is known. While a
    /// filter is on that takes an agent listed now.
    pub fn shows_agent(&self, host: Option<&HostId>, id: &str) -> bool {
        if self.filter.is_none() {
            return true;
        }
        match host {
            Some(host) => self.fleet.agent(host, id).is_some(),
            None => self.fleet.filtered() && self.fleet.shows_agent(id),
        }
    }

    /// Whether the filter keeps something that goes by `name` off.
    pub fn hides_name(&self, name: &str) -> bool {
        (self.filter.as_ref()).is_some_and(|filter| filter.hides_name(name))
    }

    /// Whether `agent` of `host`, in a workspace and project called
    /// `places`, may be shown, though the host may no longer list it.
    pub fn shows(&self, host: &HostId, agent: &fleet::Agent, places: &[&str]) -> bool {
        match self.fleet.host(host) {
            Some(host) => host.shows(agent, places),
            None => self.filter.is_none(),
        }
    }

    fn filter_reef_hosts(&mut self) {
        if let (Some(reef), Some(filter)) = (&mut self.reef, &self.filter) {
            reef.hosts.retain(|host| !filter.hides_host(&host.name));
        }
    }

    fn show_labels(&mut self) {
        self.fleet.labels = match (&self.catalog, &self.filter) {
            (Some(catalog), Some(filter)) => Some(shown_labels(catalog.clone(), filter.as_ref())),
            (catalog, _) => catalog.clone(),
        };
    }

    pub fn reconnect(&mut self, host: &HostId) {
        if let Some(link) = self.links.get(host) {
            link.client.reconnect();
        }
    }

    /// Link health for the Hosts list. In reef mode it is what Reef last
    /// reported for its own connection to the daemon. Standalone, it is
    /// this desktop's connection.
    pub fn link_health(&self, host: &HostId) -> Option<LinkHealth> {
        if self.reef.is_some() {
            return self.reef_links.get(host).cloned();
        }
        self.links.get(host).map(|link| link.client.link())
    }

    /// The agents mid-turn on `host`, which a restart interrupts.
    pub fn running_on(&self, host: &HostId) -> usize {
        (self.fleet.host(host).into_iter())
            .flat_map(|h| h.whole().agents.values())
            .filter(|a| a.archived_at.is_none() && a.bucket() == fleet::Bucket::Running)
            .count()
    }

    /// What the agent `key` names was called, once Reef has said.
    pub fn recorded_name(&self, key: &str) -> Option<&str> {
        self.recorded_names.get(key)?.as_deref()
    }

    /// Reef mode: asks Reef for the names of agents no host lists, once each.
    pub fn look_up_names(&mut self, mut keys: Vec<String>, cx: &mut Context<Self>) {
        let Some(link) = self.reef.as_ref().map(|reef| reef.link.clone()) else {
            return;
        };
        keys.retain(|key| !self.recorded_names.contains_key(key));
        if keys.is_empty() {
            return;
        }
        for key in &keys {
            self.recorded_names.insert(key.clone(), None);
        }
        cx.spawn(async move |this, cx| {
            let answers = cx
                .background_spawn(async move {
                    (keys.into_iter())
                        .map(|key| (link.recorded_name(&key), key))
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |store, cx| {
                for (answer, key) in answers {
                    match answer {
                        Ok(name) => {
                            store.recorded_names.insert(key, name);
                        }
                        // Asked again by the next conversation that needs it.
                        Err(_) => {
                            store.recorded_names.remove(&key);
                        }
                    }
                }
                store.names_revision += 1;
                cx.notify();
            });
        })
        .detach();
    }

    /// Asks `host`'s daemon to restart (`restart_server_request`). The link
    /// drops while it does and reconnects once it listens again.
    pub fn restart_host(&mut self, host: &HostId, cx: &mut Context<Self>) {
        let name = self.fleet.host_name(host).to_string();
        let message = serde_json::json!({"type": "restart_server_request", "reason": "crusteo"});
        let task = self.write(host, message, cx);
        let host = host.clone();
        cx.spawn(async move |this, cx| {
            let said = match task.await {
                Ok(_) => format!("Restarting {name}. Crusteo reconnects once it is back."),
                Err(error) => format!("{name} did not restart: {error}"),
            };
            let _ = this.update(cx, |store, cx| {
                if !store.hides_host(&host) {
                    store.toast(said, cx)
                }
            });
        })
        .detach();
    }

    /// Feeds synthetic pushes through `on_push`, the same path daemon pushes
    /// take, every 10ms for as long as the store lives.
    fn start_stress(&mut self, stress: crate::app::stress::Stress, cx: &mut Context<Self>) {
        let mut churn = stress.churn();
        self.seed_stress_shells();
        // The synthetic hosts' CLIs, and a few upgrading a while after start.
        let hosts: Vec<HostId> = self.fleet.hosts.iter().map(|h| h.id().clone()).collect();
        self.cli_watch.debounce = std::time::Duration::from_secs(3);
        for host in &hosts {
            self.ensure_providers(host, cx);
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(20))
                .await;
            crate::app::stress::upgrade_hosts(3);
            for host in hosts.iter().take(3) {
                let push = serde_json::json!({"type": "providers_snapshot_update",
                    "payload": {"entries": [], "snapshotHash": "upgraded"}});
                let _ = this.update(cx, |store, cx| store.on_push(host, push, cx));
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let mut last = std::time::Instant::now();
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(10))
                    .await;
                let now = std::time::Instant::now();
                let pushes = churn.tick(now - last, now_millis());
                last = now;
                let alive = this
                    .update(cx, |store, cx| {
                        let owed = std::mem::take(&mut *store.stress_pushes.borrow_mut());
                        for (host, message) in owed.into_iter().chain(pushes) {
                            store.on_push(&host, message, cx);
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.publish(true, cx);
    }

    /// Moves the directories' journals into the change log and tells
    /// observers. A change made outside the reducers journals nothing, so
    /// `bulk_if_quiet` logs it as [`fleet::DirChange::Bulk`].
    fn publish(&mut self, bulk_if_quiet: bool, cx: &mut Context<Self>) {
        // Acknowledgement may precede the directory push. Keep successful
        // archives disabled until an authoritative update reflects the archive.
        self.workspace_archives.retain_unsettled(&self.fleet);
        let hid = (self.fleet.hosts.iter_mut()).fold(false, |hid, host| host.take_hid() | hid);
        if hid {
            self.filter_revision += 1;
            cx.emit(FleetEvent::Filtered);
        }
        self.revision += 1;
        let before = self.change_log.len();
        for host in &mut self.fleet.hosts {
            let id = host.config.id.clone();
            for change in host.directory.journal.drain(..) {
                self.change_log.push_back(FleetChange {
                    host: id.clone(),
                    change,
                });
            }
        }
        if bulk_if_quiet && self.change_log.len() == before {
            // Nothing a directory journaled: be safe and say "everything".
            self.change_log.push_back(FleetChange {
                host: HostId::default(),
                change: fleet::DirChange::Bulk,
            });
        }
        self.ask_reef_for_new_labels(before);
        if self.change_log.len() > CHANGE_LOG_LIMIT {
            let dropped = self.change_log.len() - CHANGE_LOG_LIMIT / 2;
            self.change_log.drain(..dropped);
            self.change_base += dropped as u64;
        }
        cx.emit(FleetEvent::Changed);
        cx.notify();
    }

    /// Reef mode: when an agent changed since `from` (a change-log index)
    /// names a label the catalog has never had, such as one just made on a
    /// phone, asks Reef for the catalog now rather than at the next poll.
    fn ask_reef_for_new_labels(&self, from: usize) {
        let (Some(reef), Some(catalog)) = (&self.reef, &self.fleet.labels) else {
            return;
        };
        let unknown = (self.change_log.iter().skip(from)).any(|entry| {
            let (fleet::DirChange::AgentAdded(agent)
            | fleet::DirChange::AgentUpdated(agent)
            | fleet::DirChange::AgentMoved(agent)) = &entry.change
            else {
                return false;
            };
            let Some(found) = self.fleet.agent(&entry.host, agent) else {
                return false;
            };
            match fleet::labels::assignment(&found.labels) {
                fleet::labels::Assignment::Labels(ids) => ids
                    .iter()
                    .any(|id| catalog.get(id).is_none() && !catalog.tombstones.contains(id)),
                _ => false,
            }
        });
        if unknown {
            // One wake is enough however many ask.
            let _ = reef.wake.try_send(());
        }
    }

    /// Where the change log ends now; hand it to [`Self::changes_since`]
    /// later to get what happened in between.
    pub fn change_cursor(&self) -> u64 {
        self.change_base + self.change_log.len() as u64
    }

    /// Changes after `cursor`, oldest first, or `None` if some of them have
    /// already been dropped from the log, in which case rebuild from `fleet`.
    pub fn changes_since(&self, cursor: u64) -> Option<impl Iterator<Item = &FleetChange>> {
        let skip = cursor.checked_sub(self.change_base)?;
        Some(self.change_log.iter().skip(skip as usize))
    }

    // ---- events from a daemon -----------------------------------------

    fn on_event(&mut self, name: &HostId, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::State(ConnState::Connecting { .. }) => {
                if let Some(host) = self.fleet.host_mut(name)
                    && (!matches!(host.connection, Connection::Offline(_)) || host.server.is_none())
                {
                    host.connection = Connection::Connecting;
                }
                self.changed(cx);
            }
            Event::State(ConnState::Connected(info)) => {
                if let Some(host) = self.fleet.host_mut(name) {
                    host.connection = Connection::Online;
                    host.server = Some(info);
                    // What it ran while away is not known until bootstrap
                    // has listed every agent again (workspaces come first),
                    // so destructive actions wait for that.
                    host.update(|dir| dir.agents_hydrated = false);
                }
                let epoch = match self.links.get_mut(name) {
                    Some(link) => {
                        let epoch = link.sync.epoch() + 1;
                        link.sync.connected(epoch);
                        epoch
                    }
                    None => return,
                };
                // A daemon that reconnects may have restarted and probed its
                // providers again: what it offered before is no longer known.
                self.forget_providers(name);
                if self.providers_loading.contains(name) {
                    self.providers_stale.insert(name.clone());
                }
                self.bootstrap(name, epoch, cx);
                // Always read again: the CLIs on the host are watched for
                // upgrades and new models, not only read for a draft.
                self.ensure_providers(name, cx);
                self.resubscribe_timelines(name, true, cx);
                self.resync_queues(name, cx);
                self.reload_subagents(name, cx);
                self.reattach_terminals(name, cx);
                self.rewatch_terminal_lists(name, cx);
                self.changed(cx);
            }
            Event::State(ConnState::Disconnected { reason, auth }) => {
                if let Some(host) = self.fleet.host_mut(name) {
                    host.connection = if auth {
                        Connection::Refused(reason)
                    } else {
                        Connection::Offline(reason)
                    };
                    host.update(|dir| dir.disconnected());
                }
                if let Some(link) = self.links.get_mut(name) {
                    link.sync.disconnected();
                    link.terminal_slots.clear();
                    link.early_frames.clear();
                }
                self.mark_terminal_lists_stale(name);
                self.mark_terminals_offline(name, cx);
                self.changed(cx);
            }
            Event::Message(message) => self.on_push(name, message, cx),
            Event::Binary(bytes) => self.on_terminal_frame(name, &bytes, cx),
        }
    }

    fn on_push(&mut self, name: &HostId, message: Value, cx: &mut Context<Self>) {
        let kind = message["type"].as_str().unwrap_or_default().to_string();
        let payload = &message["payload"];
        match kind.as_str() {
            "agent_stream" => {
                let agent_id = payload["agentId"].as_str().unwrap_or_default();
                if let Some(session) = self
                    .sessions
                    .get(&(name.clone(), agent_id.to_string()))
                    .cloned()
                {
                    let follow = session.update(cx, |session, cx| {
                        let follow = session.timeline.apply_live(payload);
                        cx.notify();
                        follow
                    });
                    self.follow(name, agent_id, follow, cx);
                    if payload["event"]["item"]["type"] == "user_message" {
                        self.ensure_prompt_index(name, agent_id, cx);
                    }
                }
            }
            // The host's queue for an open conversation (Paseo 0.19).
            "agent.queue.update" => self.on_queue_update(name, payload, cx),
            "agent_permission_request" | "agent_permission_resolved" => {
                let agent_id = payload["agentId"].as_str().unwrap_or_default();
                if let Some(session) = self
                    .sessions
                    .get(&(name.clone(), agent_id.to_string()))
                    .cloned()
                {
                    session.update(cx, |session, cx| {
                        session.timeline.apply_permission_event(&kind, payload);
                        cx.notify();
                    });
                }
            }
            "agent_attention_required" => {
                let agent_id = payload["agentId"].as_str().unwrap_or_default().to_string();
                if !self.shows_agent(Some(name), &agent_id) {
                    return;
                }
                let notification = &payload["notification"];
                cx.emit(FleetEvent::Attention {
                    host: name.clone(),
                    workspace_id: notification["data"]["workspaceId"]
                        .as_str()
                        .map(str::to_string),
                    reason: payload["reason"].as_str().unwrap_or_default().to_string(),
                    title: notification["title"]
                        .as_str()
                        .unwrap_or("Agent update")
                        .to_string(),
                    body: notification["body"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    agent_id,
                });
            }
            "terminals_changed" => self.on_terminals_changed(name, payload, cx),
            "terminal_stream_exit" => self.on_terminal_exit(name, payload, cx),
            "agent.timeline.replacement" => {
                let agent_id = payload["agentId"].as_str().unwrap_or_default().to_string();
                self.follow(name, &agent_id, Follow::Reload, cx);
            }
            "agent.provider_subagents.update" => self.on_subagent_update(name, payload, cx),
            "providers_snapshot_update" => self.on_providers_update(name, payload, cx),
            _ => {
                let message = match self.links.get_mut(name) {
                    Some(link) => match link.sync.hold(message) {
                        Some(message) => message,
                        None => return,
                    },
                    None => message,
                };
                let payload = &message["payload"];
                let Some(host) = self.fleet.host_mut(name) else {
                    return;
                };
                let changed = host.update(|dir| dir.apply_push(&message));
                if kind == "agent_update" && payload["kind"] == "upsert" {
                    self.on_agent_snapshot(name, &payload["agent"], cx);
                }
                if changed.any() {
                    // The reducer journaled whatever it changed; if it
                    // journaled nothing (a stale or repeated push), there
                    // is nothing for derived views to redo.
                    self.publish(false, cx);
                }
            }
        }
    }

    /// An agent snapshot arrived: keep its open session's turn and
    /// permissions current. What it has queued, the host sends.
    fn on_agent_snapshot(&mut self, host: &HostId, agent: &Value, cx: &mut Context<Self>) {
        let Some(agent_id) = agent["id"].as_str() else {
            return;
        };
        let Some(session) = self
            .sessions
            .get(&(host.clone(), agent_id.to_string()))
            .cloned()
        else {
            return;
        };
        session.update(cx, |session, cx| {
            session.timeline.sync_snapshot(agent);
            cx.notify();
        });
    }

    // ---- bootstrap ----------------------------------------------------

    /// Whether work started for connection `epoch` of `name` still applies.
    fn is_current(&self, name: &HostId, epoch: u64) -> bool {
        self.links
            .get(name)
            .is_some_and(|link| link.sync.is_current(epoch))
    }

    /// Reads the host in [`Bootstrap`]'s order, then replays pushes that
    /// arrived meanwhile. Work from a superseded connection is dropped; a
    /// failed step reconnects after a pause so it is retried.
    fn bootstrap(&mut self, name: &HostId, epoch: u64, cx: &mut Context<Self>) {
        let Some(link) = self.links.get(name) else {
            return;
        };
        let Some(host) = self.fleet.host(name) else {
            return;
        };
        let client = link.client.clone();
        let mut plan = Bootstrap::for_host(host, true);
        let name = name.clone();

        cx.spawn(async move |this, cx| {
            // Applies a step's result only if this connection is still live.
            macro_rules! apply {
                ($body:expr) => {{
                    let applied = this
                        .update(cx, |store: &mut FleetStore, cx| {
                            if !store.is_current(&name, epoch) {
                                return false;
                            }
                            #[allow(clippy::redundant_closure_call)]
                            ($body)(store, cx);
                            true
                        })
                        .unwrap_or(false);
                    if !applied {
                        return;
                    }
                }};
            }
            loop {
                match plan.step() {
                    Step::Done => break,
                    Step::ProjectsFromWorkspaces => {
                        apply!(|store: &mut FleetStore, _cx: &mut Context<FleetStore>| {
                            if let Some(host) = store.fleet.host_mut(&name) {
                                host.update(|dir| dir.projects_from_workspaces = true);
                            }
                        });
                    }
                    Step::Send(request) => {
                        let result = client.request(request).await;
                        if let Err(err) = &result {
                            log_error(&name, plan.what(), err);
                        }
                        let result = result.map_err(|err| err.to_string());
                        let Some(loaded) = plan.reply(result) else {
                            continue;
                        };
                        apply!(|store: &mut FleetStore, cx: &mut Context<FleetStore>| {
                            if let Some(host) = store.fleet.host_mut(&name) {
                                host.update(|dir| loaded.apply(dir));
                            }
                            for agent in loaded.agent_snapshots() {
                                store.on_agent_snapshot(&name, agent, cx);
                            }
                            // The events subscription shows nowhere.
                            if !matches!(loaded, Loaded::Events { .. }) {
                                store.changed(cx);
                            }
                        });
                    }
                }
            }

            let complete = plan.agents_complete();
            apply!(|store: &mut FleetStore, cx: &mut Context<FleetStore>| {
                let held = match (store.links.get_mut(&name), store.fleet.host_mut(&name)) {
                    (Some(link), Some(host)) => {
                        host.update(|dir| link.sync.finish_bootstrap(dir, complete))
                    }
                    _ => Vec::new(),
                };
                for message in held {
                    store.on_push(&name, message, cx);
                }
                store.changed(cx);
            });

            if plan.failed() {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(5))
                    .await;
                let still = this
                    .update(cx, |store, _| store.is_current(&name, epoch))
                    .unwrap_or(false);
                if still {
                    client.reconnect();
                }
            }
        })
        .detach();
    }

    // ---- requests -------------------------------------------------------

    /// Sends a request to one host; the task resolves with the reply payload.
    pub fn request(&self, host: &HostId, message: Value, cx: &App) -> Task<Result<Value, String>> {
        self.request_with(host, message, paseo_client::DEFAULT_TIMEOUT, cx)
    }

    /// A request that changes something on the daemon, with a longer wait.
    pub fn write(&self, host: &HostId, message: Value, cx: &App) -> Task<Result<Value, String>> {
        self.request_with(host, message, WRITE_TIMEOUT, cx)
    }

    pub fn toast(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(FleetEvent::Toast(message.into()));
    }

    /// A request `host` answers in several messages, the last of type
    /// `until`: the earlier messages' payloads, and the last's.
    pub fn request_until(
        &self,
        host: &HostId,
        message: Value,
        until: &str,
        cx: &App,
    ) -> Task<Result<(Vec<Value>, Value), String>> {
        match self.links.get(host) {
            Some(link) => {
                let (client, until) = (link.client.clone(), until.to_string());
                cx.background_spawn(async move {
                    client
                        .request_until(message, &until, WRITE_TIMEOUT)
                        .await
                        .map_err(|error| error.to_string())
                })
            }
            None => Task::ready(Err(self.not_connected(host))),
        }
    }

    /// Why a request to `host` cannot go: it has no connection.
    fn not_connected(&self, host: &HostId) -> String {
        format!("{} is not connected", self.fleet.host_name(host))
    }

    fn request_with(
        &self,
        host: &HostId,
        message: Value,
        timeout: std::time::Duration,
        cx: &App,
    ) -> Task<Result<Value, String>> {
        if self.stress {
            // A synthetic daemon answers what the new-workspace flow asks,
            // after a moment, as if over the network.
            let Some((reply, pushes)) = crate::app::stress::answer(host, &message, &self.fleet)
            else {
                return Task::ready(Err(self.not_connected(host)));
            };
            self.stress_pushes.borrow_mut().extend(pushes);
            let timer = cx
                .background_executor()
                .timer(std::time::Duration::from_millis(150));
            return cx.background_spawn(async move {
                timer.await;
                reply
            });
        }
        match self.links.get(host) {
            Some(link) => {
                let client = link.client.clone();
                cx.background_spawn(async move { send_request(&client, message, timeout).await })
            }
            None => Task::ready(Err(self.not_connected(host))),
        }
    }

    /// Fire a request and toast its failure; replies arrive as pushes anyway.
    pub fn act(&self, host: &HostId, message: Value, cx: &mut Context<Self>) {
        let task = self.write(host, message, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let failure = match result {
                Err(err) => Some(err),
                Ok(payload) => reply_error(&payload),
            };
            if let Some(err) = failure {
                let _ = this.update(cx, |_, cx| cx.emit(FleetEvent::Toast(err)));
            }
        })
        .detach();
    }

    /// Fire-and-forget session message.
    pub fn send_raw(&self, host: &HostId, message: Value) {
        if let Some(link) = self.links.get(host) {
            link.client.send(message);
        }
    }
}

fn log_error(host: &HostId, what: &str, err: &paseo_client::Error) {
    eprintln!("crusteo: {host}: loading {what} failed: {err}");
}

// The clock helpers moved to `fleet` so the headless hub shares them;
// views keep reaching them through the store.
pub use fleet::clock::{iso_from_millis, now_iso, now_millis, parse_iso, time_ago, uuid_v4};
