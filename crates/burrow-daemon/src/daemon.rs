//! Shared daemon state: configuration, the store and the change feed.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use burrow_protocol::codes;
use burrow_protocol::server_info::ServerInfo;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::agents::Agents;
use crate::attachments::Attachments;
use crate::persist::{Persist, Writer};
use crate::store::{Store, StoreEvent};

/// The default listen address. Paseo's default port is 6767; Burrow uses
/// 6797 so both can run on one host.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:6797";

/// Store events a connection may fall behind by before it is dropped (it
/// reconnects and resynchronizes from its cursors).
const EVENT_BACKLOG: usize = 4096;

#[derive(Debug, Clone)]
pub struct Config {
    /// Bound at start; the daemon does not start without it.
    pub listen: SocketAddr,
    /// More addresses, each bound once it can be: one on an interface not
    /// up yet (a VPN's, just after boot) is tried again until it is.
    pub also_listen: Vec<SocketAddr>,
    /// Refuses `ws://` from other machines. This host's own clients keep it,
    /// and so does what reaches it through ssh or a proxy here.
    pub require_tls: bool,
    /// Where persistent state lives. Phase 0 keeps only `server-id` there.
    pub home: Option<PathBuf>,
    /// Stable daemon identity (`srv_…`). Clients key hosts by it.
    pub server_id: String,
    pub hostname: Option<String>,
    /// `server_info.version`. The official app only displays it and compares
    /// it for equality with its own version.
    pub version: String,
    /// DNS names accepted in the `Host` header, besides localhost and IP literals.
    pub hostnames: Vec<String>,
    /// Origins accepted besides none, same-origin and Paseo's own (its
    /// `daemon.cors.allowedOrigins`); `*` accepts any.
    pub allowed_origins: Vec<String>,
    /// The daemon password, when one is set: clients then give it, or this
    /// run's local credential ([`crate::auth`]). `None` lets every client in.
    pub password: Option<crate::auth::Password>,
    pub timing: Timing,
    /// Where Burrow's git worktrees go. Defaults to `<home>/worktrees`,
    /// or a temporary directory without a home.
    pub worktrees_root: Option<PathBuf>,
    /// Where push notifications to Paseo's apps go (Expo's push service,
    /// [`crate::push::EXPO_PUSH_URL`]); `None` sends none.
    pub push_url: Option<String>,
    /// Pause points a test can arm (`turn-end`, `session-exit`); inert
    /// otherwise.
    pub barriers: burrow_protocol::barrier::Barriers,
}

/// Protocol timers. Paseo's values by default; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub hello_timeout: Duration,
    pub lease: Duration,
    pub lease_check: Duration,
    /// How often an address in [`Config::also_listen`] that could not be
    /// bound is tried again.
    pub listen_retry: Duration,
    /// How long an idle agent keeps its CLI before Burrow lets it go
    /// ([`crate::agents::release_idle`]); an hour, as Paseo 0.14. `None`
    /// keeps every CLI running.
    pub idle_release: Option<Duration>,
    /// How often idle agents are looked for.
    pub idle_check: Duration,
    /// An agent's inbox sends what was queued for it this long after the
    /// latest arrival, so messages that come together start one turn; 1 s
    /// (Paseo 0.18 uses 2 s, `delivery.ts` `QUIET_MS`; the shorter window is
    /// the owner's decision of 2026-11-30). It is also how often a queue
    /// whose window closed while a turn ran looks again.
    pub inbox_quiet: Duration,
    /// Steady arrivals cannot keep that window open longer than this; 10 s,
    /// as Paseo (`MAX_COLLECTING_MS`).
    pub inbox_cap: Duration,
    /// How long a steer may go unanswered by the agent's CLI while its
    /// turn runs on, before the daemon gives up on it and tells its sender;
    /// 15 s, as an interrupt gets.
    pub steer_grace: Duration,
    /// How long a finish notice follows a child that keeps having work
    /// pending, before a last `finished` ends it; 24 h, as Paseo 0.19.1
    /// (`DEFAULT_FOLLOW_LIMIT_MS`).
    pub follow_limit: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            hello_timeout: codes::HELLO_TIMEOUT,
            lease: codes::SOCKET_LEASE,
            lease_check: codes::LEASE_CHECK_EVERY,
            listen_retry: Duration::from_secs(5),
            idle_release: Some(Duration::from_secs(60 * 60)),
            idle_check: Duration::from_secs(5 * 60),
            inbox_quiet: Duration::from_secs(1),
            inbox_cap: Duration::from_secs(10),
            steer_grace: Duration::from_secs(15),
            follow_limit: burrow_protocol::notices::FOLLOW_LIMIT,
        }
    }
}

impl Timing {
    /// The timers of a daemon under test: Paseo's, but an inbox's quiet
    /// window is 25 ms (and at most 250 ms), so a queued message starts its
    /// turn at once as far as a test can tell. A test of the window itself
    /// sets its own.
    pub fn for_tests() -> Self {
        Self {
            inbox_quiet: Duration::from_millis(25),
            inbox_cap: Duration::from_millis(250),
            ..Self::default()
        }
    }
}

impl Config {
    /// A config for tests and embedding: ephemeral port, no home, and
    /// [`Timing::for_tests`].
    pub fn ephemeral() -> Self {
        Self {
            listen: "127.0.0.1:0".parse().expect("literal address"),
            also_listen: Vec::new(),
            require_tls: false,
            home: None,
            server_id: crate::ids::server_id(),
            hostname: Some("example-host".into()),
            version: default_version(),
            hostnames: Vec::new(),
            allowed_origins: Vec::new(),
            password: None,
            timing: Timing::for_tests(),
            worktrees_root: None,
            push_url: None,
            barriers: Default::default(),
        }
    }

    /// Whether a tool's `serverId` names this host: its server id, or a name
    /// it goes by (its hostname, or one of `hostnames`), in any case, as a
    /// Reef finds a host by any of these.
    pub fn names_this_host(&self, id: &str) -> bool {
        let id = id.trim();
        (!id.is_empty() && self.server_id.eq_ignore_ascii_case(id))
            || (self.hostname.iter().chain(&self.hostnames))
                .any(|name| !name.is_empty() && name.eq_ignore_ascii_case(id))
    }

    /// The folder Burrow's worktrees go in, `<project hash>/<slug>`.
    pub fn worktrees_root(&self) -> PathBuf {
        match (&self.worktrees_root, &self.home) {
            (Some(root), _) => root.clone(),
            (None, Some(home)) => home.join("worktrees"),
            (None, None) => {
                std::env::temp_dir().join(format!("burrow-worktrees-{}", self.server_id))
            }
        }
    }
}

/// Where a client on this host reaches a daemon bound to `bound` and
/// `also`: a loopback address it listens on, else loopback on the port of
/// one bound to every interface, else the first. Never `0.0.0.0`, which a
/// client cannot connect to.
pub fn local_endpoint(bound: SocketAddr, also: &[SocketAddr]) -> String {
    let all = || std::iter::once(bound).chain(also.iter().copied());
    if let Some(loopback) = all().find(|addr| addr.ip().is_loopback()) {
        return loopback.to_string();
    }
    if let Some(any) = all().find(|addr| addr.ip().is_unspecified()) {
        let ip: std::net::IpAddr = match any {
            SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        };
        return SocketAddr::new(ip, any.port()).to_string();
    }
    bound.to_string()
}

/// What Burrow tells clients it is: `0.2.0-burrow` for a release, and
/// `0.2.0-internal-<commit>-burrow` for a build of `next` between releases,
/// whose commit is the only thing that tells two such builds apart.
pub fn default_version() -> String {
    advertised(env!("CARGO_PKG_VERSION"), env!("CRUSTEO_COMMIT"))
}

fn advertised(version: &str, commit: &str) -> String {
    if version.ends_with("-internal") {
        format!("{version}-{commit}-burrow")
    } else {
        format!("{version}-burrow")
    }
}

pub struct Daemon {
    pub config: Config,
    store: Mutex<Store>,
    events: broadcast::Sender<Arc<StoreEvent>>,
    /// The persistence writer, when there is a home directory.
    writer: Mutex<Option<Writer>>,
    /// Providers and running agents.
    pub agents: Agents,
    /// Prompt images, kept for every client.
    pub attachments: Attachments,
    /// Finished `workspace.create` replies by idempotency key, with the
    /// request they answered, so a retry gets the same workspace.
    pub creations: Mutex<HashMap<String, (Value, Value)>>,
    /// The last `workspace_setup_progress` snapshot per workspace.
    pub setups: Mutex<HashMap<String, Value>>,
    /// Where a client on this host reaches the daemon (`host:port`), once
    /// it listens: what its agents get as `PASEO_HOST`.
    pub local_endpoint: OnceLock<String>,
    /// When it started, as Paseo's `daemon.get_status` says it.
    pub started_at: String,
    /// Connected clients, as notifications see them.
    pub clients: crate::push::Clients,
    /// Paseo's apps' push tokens.
    pub push_tokens: crate::push::Tokens,
    /// Paseo's schedules.
    pub schedules: crate::schedules::Schedules,
    /// The agent tools' MCP server: its address and tokens.
    pub mcp: crate::mcp::Mcp,
    /// Agents waiting to be told another finished.
    pub finish: crate::mcp::finish::Finish,
    /// What agents wait on between turns.
    pub waiting: crate::agents::waiting::Waiting,
    /// The Reef that routes to other hosts, when one does.
    pub router: crate::router::Router,
    /// Workspace terminals: their PTYs and who watches them.
    pub terminals: crate::terminals::Terminals,
    /// Working-tree diff subscriptions (`subscribe_checkout_diff_request`).
    pub diffs: crate::checkout_diff::Diffs,
    /// One lock per checkout being archived or unarchived, by its folder.
    checkout_locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    /// Set by `restart_server_request`: the program stops as on SIGTERM,
    /// then starts itself again.
    pub restart: tokio::sync::Notify,
    /// This run's local credential: a hello that carries it is let in as
    /// one with the password ([`crate::auth`]).
    pub local_credential: String,
}

impl Daemon {
    /// A pause point for tests ([`Config::barriers`]): returns at once
    /// unless a test armed `point`. Then it waits there, handing this
    /// runtime thread's other tasks to another thread first, so none of them
    /// waits with it (multi-threaded runtimes only, as tests that arm use).
    pub(crate) fn pause(&self, point: &str) {
        let barriers = &self.config.barriers;
        if barriers.armed(point) {
            tokio::task::block_in_place(|| barriers.hit(point));
        }
    }

    /// A daemon whose state lives only in memory, whatever `config.home` says.
    pub fn new(config: Config) -> Arc<Self> {
        Self::with_store(config, Store::new(), None)
    }

    /// A daemon backed by `config.home`, loading what was saved there.
    /// Without a home it is the same as [`Daemon::new`].
    pub fn open(config: Config) -> std::io::Result<Arc<Self>> {
        let Some(home) = config.home.clone() else {
            return Ok(Self::new(config));
        };
        let (persist, writer, mut loaded) = Persist::open(&home)?;
        let queues = std::mem::take(&mut loaded.queues);
        let store = Store::open(persist, loaded);
        let daemon = Self::with_store(config, store, Some(writer));
        // What waited for the agents when the daemon last stopped: back in
        // their inboxes before anything is admitted. Their pumps start with
        // the server.
        // A provider switch a stop cut short is finished or dropped first,
        // so the queues go to the provider the chat is on.
        crate::agents::recover_switches(&daemon);
        crate::agents::restore_queues(&daemon, queues);
        Ok(daemon)
    }

    fn with_store(config: Config, mut store: Store, writer: Option<Writer>) -> Arc<Self> {
        let (events, _) = broadcast::channel(EVENT_BACKLOG);
        let attachments = Attachments::new(config.home.as_deref(), &config.server_id);
        let push_tokens = crate::push::Tokens::open(config.home.as_deref());
        let schedules = crate::schedules::Schedules::open(config.home.as_deref());
        let finish = crate::mcp::finish::Finish::open(config.home.as_deref());
        store.server_id = config.server_id.clone();
        let agents = Agents::with_inbox(config.timing.inbox_quiet, config.timing.inbox_cap)
            .saved_by(store.persist().cloned())
            .published_to(events.clone());
        Arc::new(Self {
            config,
            store: Mutex::new(store),
            events,
            writer: Mutex::new(writer),
            agents,
            attachments,
            creations: Mutex::new(HashMap::new()),
            setups: Mutex::new(HashMap::new()),
            local_endpoint: OnceLock::new(),
            started_at: crate::clock::now_iso(),
            clients: crate::push::Clients::default(),
            push_tokens,
            schedules,
            mcp: crate::mcp::Mcp::default(),
            finish,
            waiting: Default::default(),
            router: crate::router::Router::default(),
            terminals: crate::terminals::Terminals::default(),
            diffs: crate::checkout_diff::Diffs::default(),
            checkout_locks: Mutex::default(),
            restart: tokio::sync::Notify::new(),
            local_credential: crate::auth::new_credential(),
        })
    }

    /// Waits until every change so far is on disk. The error says what is
    /// not, or that the daemon has closed.
    pub fn flush(&self) -> std::io::Result<()> {
        let persist = self.read(|store| store.persist().cloned());
        match persist {
            Some(persist) => persist.flush(),
            None => Ok(()),
        }
    }

    /// Stops every agent session, then saves every change so far and stops
    /// the persistence writer. Later changes are not saved, so a task still
    /// running (a worktree's setup, say) cannot overwrite what the next
    /// daemon on this home saves. The error says what could not be saved.
    pub fn close(&self) -> std::io::Result<()> {
        self.agents.shutdown();
        // Terminals do not outlive Burrow (`terminalsSurviveRestart` is not
        // advertised); a restart in place would otherwise leave their
        // shells running with no one to read them.
        self.terminals.kill_all();
        self.diffs.shutdown();
        let writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        match writer {
            Some(writer) => writer.close(),
            None => Ok(()),
        }
    }

    pub fn server_info(&self) -> ServerInfo {
        ServerInfo::new(
            self.config.server_id.clone(),
            self.config.hostname.clone(),
            &self.config.version,
        )
    }

    fn lock(&self) -> MutexGuard<'_, Store> {
        // A panic while holding the lock leaves the store as the last
        // complete mutation left it; keep serving.
        self.store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn read<R>(&self, f: impl FnOnce(&Store) -> R) -> R {
        f(&self.lock())
    }

    /// Applies a change and publishes its events while still holding the
    /// lock, so every reader sees events in seq order relative to snapshots.
    pub fn apply<R>(&self, f: impl FnOnce(&mut Store) -> (R, Vec<StoreEvent>)) -> R {
        let mut store = self.lock();
        let (result, mut events) = f(&mut store);
        events.extend(crate::archive_lists::publish(&mut store));
        for event in events {
            // No receivers is fine: nobody is connected.
            let _ = self.events.send(Arc::new(event));
        }
        result
    }

    /// The lock of the folder a workspace's checkout is in, so that one is
    /// not unarchived while an archive, its own or that of another workspace
    /// there, is still deciding about or deleting the folder.
    pub(crate) fn checkout_lock_of(&self, workspace_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let folder = self.read(|store| {
            let workspace = store.workspace(workspace_id)?;
            let root = workspace.git.as_ref().map(|git| &git.worktree_root);
            Some(root.unwrap_or(&workspace.cwd).clone())
        });
        let mut locks = (self.checkout_locks.lock()).unwrap_or_else(|p| p.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        let folder = folder.unwrap_or_default();
        if let Some(lock) = locks.get(&folder).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::default();
        locks.insert(folder, Arc::downgrade(&lock));
        lock
    }

    /// The change feed. Subscribe before reading a snapshot.
    pub fn changes(&self) -> broadcast::Receiver<Arc<StoreEvent>> {
        self.events.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::advertised;

    #[test]
    fn an_internal_build_advertises_its_commit() {
        assert_eq!(
            advertised("0.2.0-internal", "3f6d979"),
            "0.2.0-internal-3f6d979-burrow"
        );
        assert_eq!(advertised("0.2.0", "3f6d979"), "0.2.0-burrow");
    }
}
