//! Reef's one stateful task. It owns the upstream state and every
//! phone's subscriptions; daemon events, request replies and phone
//! messages all come to it, so nothing needs a lock. Deltas are gathered
//! and sent every [`Limits::flush`], one message per changed view.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use fleet::HostConfig;

use crate::catalog;
use crate::config::{self, ReefConfig, host_id};
use crate::lists;
use crate::proto::{self, ClientMsg, Limits, ViewSpec, code};
use crate::settings::{self, Settings};
use crate::upstream::{Apply, HostEvent, NewAgent, Reply, Upstream};
use crate::views::{self, ConversationView, TurnView};

/// What the listener tells Reef about phones.
pub(crate) enum FromServer {
    Connected {
        conn: u64,
        device: String,
        out: mpsc::Sender<String>,
    },
    Message {
        conn: u64,
        // Boxed: a list's spec is the bulk of it.
        message: Box<ClientMsg>,
    },
    Closed {
        conn: u64,
    },
    /// An image by its key, for `/image/<key>`.
    Image {
        key: u64,
        reply: tokio::sync::oneshot::Sender<Option<Served>>,
    },
    /// The hosts, for `/api/hosts`, after an edit if one came.
    Hosts {
        edit: Option<Value>,
        reply: tokio::sync::oneshot::Sender<Value>,
    },
    /// One host's address and password as Reef reaches it, by its id, for
    /// `/daemon/<id>/ws`; None for a host Reef does not have.
    Daemon {
        id: String,
        reply: tokio::sync::oneshot::Sender<Option<crate::relay::Daemon>>,
    },
    /// The label catalog, for `/api/labels`, after an edit if one came.
    Labels {
        edit: Option<Value>,
        reply: tokio::sync::oneshot::Sender<Value>,
    },
    /// Reef's settings, for `/api/settings`, after an edit if one came.
    Settings {
        edit: Option<Value>,
        reply: tokio::sync::oneshot::Sender<Value>,
    },
    /// What the extension called `name` answers, for
    /// `/api/extensions/<name>`; None for no such extension.
    Extension {
        name: String,
        edit: Option<Value>,
        reply: tokio::sync::oneshot::Sender<Option<Result<Value, String>>>,
    },
}

/// A running Reef.
pub struct ReefHandle {
    /// Where it listens; with port 0 in the config, the port picked.
    pub addr: SocketAddr,
    /// What a client over TLS knows this Reef by.
    pub pin: burrow_tls::Pin,
    task: tokio::task::JoinHandle<()>,
    listener: tokio::task::AbortHandle,
}

impl ReefHandle {
    /// Its address over TLS, as a desktop takes it.
    pub fn tls_url(&self) -> String {
        format!("https://{}?pin={}", self.addr, self.pin)
    }

    /// Runs until Reef stops, which it does not on its own.
    pub async fn wait(self) {
        let _ = self.task.await;
    }

    /// Stops Reef: the listener closes, daemons are hung up, and every
    /// phone's socket closes as its queue does.
    pub fn stop(&self) {
        self.listener.abort();
        self.task.abort();
    }
}

/// Binds the listener, dials every host and starts serving. Call inside a
/// tokio runtime.
pub async fn start(config: ReefConfig) -> std::io::Result<ReefHandle> {
    let tls = burrow_tls::Server::new(burrow_tls::Identity::kept_in(config.data_dir.as_deref())?)?;
    let pin = tls.pin();
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let addr = listener.local_addr()?;
    let (events_tx, events_rx) = mpsc::channel::<HostEvent>(256);
    let (apply_tx, apply_rx) = mpsc::unbounded_channel::<Apply>();
    let (server_tx, server_rx) = mpsc::unbounded_channel::<FromServer>();
    let limits = config.limits.clone();
    let gate = Arc::new(crate::server::Gate {
        devices: config.devices.clone(),
        open: config.open,
        host_names: config.host_names.clone(),
        require_tls: config.require_tls,
    });
    // Find, and the services reached through Reef: served on the listener's
    // own tasks, beside Reef's state rather than in it.
    // Opening the index reads the disk: not on the runtime's own threads.
    let (search_config, search_dir) = (config.search.clone(), config.data_dir.clone());
    let search = tokio::task::spawn_blocking(move || {
        crate::search::Search::new(search_config, search_dir.as_deref())
    })
    .await
    .map_err(std::io::Error::other)?;
    let search = Arc::new(search);
    search.maintain();
    let filter = config.extension.as_ref().and_then(|e| e.filter());
    if filter.is_some() {
        // Requests are answered before the fleet below is worked out.
        search.show_only(Some(Default::default()));
    }
    let services = Arc::new(crate::server::Services {
        tls,
        search: search.clone(),
        proxy: Arc::new(crate::proxy::Proxy::new(config.proxy.clone())),
    });
    let accept = tokio::spawn(crate::server::serve(
        listener,
        gate,
        limits.clone(),
        server_tx,
        services,
    ));
    let listener = accept.abort_handle();
    let task = tokio::spawn(async move {
        if let Some(feed) = config.usage {
            crate::usage::watch_feed(feed, config.limits.usage_feed, apply_tx.clone());
        }
        let mut host_configs = config.hosts;
        for host in &mut host_configs {
            if host.id.is_empty() {
                host.id = host_id(&host.name);
            }
        }
        let enabled: Vec<HostConfig> = host_configs
            .iter()
            .filter(|host| !host.disabled)
            .cloned()
            .collect();
        let mut upstream = Upstream::new(enabled, config.client_id, events_tx, apply_tx.clone());
        upstream.barriers = config.barriers.clone();
        upstream.usage_every = limits.usage_ask;
        upstream.cli.debounce = limits.updates;
        // Recording, from record.json in the data dir.
        let record_dir = config.record_dir.as_deref().or(config.data_dir.as_deref());
        upstream.record = crate::record::Recorder::new(record_dir, apply_tx);
        // Find's built-in index is fed as one more sink.
        upstream
            .record
            .feed_search(search.sink(), search.backfill(), search.gone());
        let search_offer = search.advertise();
        upstream.set_search(search.clone());
        // Reef keeps the fleet's labels; agents carry them.
        let labels_path = config.data_dir.as_ref().map(|dir| dir.join(catalog::FILE));
        upstream.fleet.labels = Some(
            labels_path
                .as_deref()
                .map(catalog::load)
                .unwrap_or_default(),
        );
        let hosts_file = config.hosts_file;
        let settings_path = config.data_dir.as_ref().map(|dir| dir.join(settings::FILE));
        let settings = settings_path
            .as_deref()
            .map(Settings::load)
            .unwrap_or_default();
        // Before any host connects, so each is told whether Reef routes.
        upstream.set_routing(settings.agent_routing);
        upstream.open_routes(config.data_dir.as_deref());
        upstream.connect_all();
        let mut reef = State {
            up: upstream,
            phones: HashMap::new(),
            limits,
            hosts_sent: Value::Null,
            settings,
            settings_path,
            hosts_file,
            host_configs,
            labels_path,
            started: std::time::Instant::now(),
            labels_saved: None,
            links_sent: HashMap::new(),
            search_offer,
            search,
            // A page from before this start may hold what is hidden now.
            hidden_at: filter.is_some().then(fleet::clock::now_millis),
            filter,
            extension: config.extension,
        };
        reef.refresh_filtered();
        reef.labels_saved = reef.up.fleet.labels.as_ref().map(|c| c.revision);
        reef.run(events_rx, apply_rx, server_rx).await;
        accept.abort();
    });
    Ok(ReefHandle {
        addr,
        pin,
        task,
        listener,
    })
}

struct Phone {
    out: mpsc::Sender<String>,
    subs: HashMap<String, Sub>,
}

/// One view a phone subscribed to, and what it was last sent.
struct Sub {
    spec: ViewSpec,
    seq: u64,
    /// Owed a fresh snapshot: new, asked to resync, or fell behind.
    stale: bool,
    /// Worked out again at the next send though nothing changed: a map
    /// whose focus moved.
    poke: bool,
    sent: Sent,
}

enum Sent {
    Nothing,
    List {
        total: usize,
        groups: Value,
        rows: Vec<(String, Value)>,
    },
    Conversation(Box<SentConversation>),
    Map {
        lanes: Value,
        tiles: Vec<(String, Value)>,
        cards: Vec<(String, Value)>,
    },
}

#[derive(Default)]
struct SentConversation {
    /// The window starts at this item; None until the first page lands.
    anchor: Option<String>,
    epoch: Option<String>,
    view: Option<ConversationView>,
    fields: Map<String, Value>,
    older: Option<Older>,
}

/// An `older` not answered yet.
#[derive(Clone)]
struct Older {
    req: Option<String>,
    turns: usize,
    /// The conversation's page count when it was asked for or, once the
    /// Reef asked the daemon for a page, then; it settles past it.
    pages: u64,
    fetched: bool,
}

/// What working out a conversation's messages asks of Reef besides.
#[derive(Default)]
struct Wants {
    /// Fetch the page before what is loaded, for an `older`.
    fetch_older: bool,
    /// Ask Find what these agents were called.
    names: Vec<String>,
}

struct State {
    up: Upstream,
    phones: HashMap<u64, Phone>,
    limits: Limits,
    hosts_sent: Value,
    settings: Settings,
    /// Where settings are saved; None keeps them in memory (tests).
    settings_path: Option<std::path::PathBuf>,
    /// Where hosts added or removed are saved.
    hosts_file: Option<std::path::PathBuf>,
    /// All configured hosts in `hosts.json` order, including disabled ones
    /// that Reef keeps saved without dialing.
    host_configs: Vec<HostConfig>,
    /// Where the label catalog is saved; None keeps it in memory (tests).
    labels_path: Option<std::path::PathBuf>,
    /// When Reef started, for how long the label import waits for hosts.
    started: std::time::Instant,
    /// The catalog revision last saved.
    labels_saved: Option<u64>,
    /// Link health last included in a hosts message, so a change in it is
    /// sent even when the fleet itself did not change.
    links_sent: HashMap<String, Value>,
    /// What Find offers, for each phone's welcome.
    search_offer: Value,
    search: Arc<crate::search::Search>,
    extension: Option<Arc<dyn crate::extension::Extension>>,
    filter: Option<Arc<dyn fleet::filter::Filter>>,
    /// When the filter last took something off phones; None while there is
    /// none.
    hidden_at: Option<i64>,
}

/// The fleet as a desktop in reef mode takes it: each host's id, name and
/// address as Reef reaches it, including disabled hosts so the desktop can
/// re-enable or remove them. Never a daemon's password: Reef adds it for a
/// desktop that comes through `relay` (`/daemon/<id>/ws`).
pub(crate) fn desktop_hosts(configs: &[HostConfig], links: &HashMap<String, Value>) -> Value {
    let hosts: Vec<Value> = (configs.iter())
        .map(|config| {
            let mut entry = json!({
                "id": config.id,
                "name": config.name,
                "endpoint": config.endpoint,
                "password": config.password.is_some(),
            });
            if config.disabled {
                entry["disabled"] = json!(true);
            }
            if !config.disabled
                && let Some(link) = links.get(config.name.as_str())
            {
                entry["link"] = link.clone();
            }
            entry
        })
        .collect();
    json!({ "reef": env!("CARGO_PKG_VERSION"), "hosts": hosts, "relay": crate::relay::PREFIX })
}

fn parse_endpoint(raw: &str) -> Result<String, &'static str> {
    let endpoint = raw.trim();
    if endpoint.is_empty() || endpoint.len() > 256 || endpoint.contains(char::is_whitespace) {
        return Err("A host needs an address, like 192.0.2.20, myhost:6767 or ssh://user@myhost");
    }
    // Through ssh, from Reef's machine, with its keys and ~/.ssh/config.
    if let Some(target) = paseo_client::ssh::Target::parse(endpoint) {
        target.map_err(|_| {
            "That ssh:// address is not one Reef can use: ssh://[user@]host[:port][?daemonPort=N]"
        })?;
    }
    if let Some(target) = paseo_client::tls::Target::parse(endpoint) {
        target.map_err(
            |_| "That wss:// address is not one Reef can use: wss://host[:port][?pin=sha256-…]",
        )?;
    }
    Ok(if endpoint.contains(':') {
        endpoint.to_string()
    } else {
        format!("{endpoint}:{DAEMON_PORT}")
    })
}

/// A host to add: a name, and an address with the daemon's port unless it
/// names another.
fn new_host(name: &str, body: &Value) -> Result<HostConfig, &'static str> {
    config::check_host_name(name)?;
    let endpoint = parse_endpoint(body["endpoint"].as_str().unwrap_or_default())?;
    let password = body["password"]
        .as_str()
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let disabled = body["disabled"].as_bool().unwrap_or(false);
    Ok(HostConfig {
        id: host_id(name),
        name: name.to_string(),
        endpoint: Some(endpoint),
        password,
        disabled,
    })
}

/// The port a Paseo daemon listens on unless told otherwise.
const DAEMON_PORT: u16 = 6767;

/// Most images one message carries.
const MAX_IMAGES: usize = 8;

/// An image for `/image/<key>`.
pub struct Served {
    pub image: fleet::prompt::ImageAttachment,
    /// Its key is its contents (an image sent inline), so a phone may keep
    /// it for good. Otherwise it names a file, which may change.
    pub by_content: bool,
}

/// A send's images: `[{data: <base64>, mime_type}]`, as the daemon takes them.
fn images(value: &Value) -> Result<Vec<fleet::prompt::ImageAttachment>, &'static str> {
    let Some(list) = value.as_array() else {
        return if value.is_null() {
            Ok(Vec::new())
        } else {
            Err("images is not a list")
        };
    };
    if list.len() > MAX_IMAGES {
        return Err("too many images");
    }
    list.iter()
        .map(|image| {
            let data = image["data"].as_str().filter(|d| !d.is_empty());
            let mime = image["mime_type"]
                .as_str()
                .filter(|m| m.starts_with("image/"));
            match (data, mime) {
                (Some(data), Some(mime)) => Ok(fleet::prompt::ImageAttachment::new(data, mime)),
                _ => Err("an image needs data and an image mime_type"),
            }
        })
        .collect()
}

/// Most labels one workspace may be given from a phone.
const MAX_LABELS: usize = 20;

/// Label names, each trimmed, at most 64 characters, once each as crusteo
/// matches them.
fn labels(value: &Value) -> Result<Vec<String>, &'static str> {
    let Some(list) = value.as_array() else {
        return if value.is_null() {
            Ok(Vec::new())
        } else {
            Err("labels is not a list")
        };
    };
    let mut names: Vec<String> = Vec::new();
    for name in list {
        let name = name.as_str().ok_or("a label is a name")?;
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty() || name.chars().count() > 64 {
            return Err("A label needs a name, up to 64 characters");
        }
        let key = fleet::directory::label_key(&name);
        if !names.iter().any(|n| fleet::directory::label_key(n) == key) {
            names.push(name);
        }
    }
    if names.len() > MAX_LABELS {
        return Err("too many labels");
    }
    Ok(names)
}

/// The tiers a phone asks for ([`fleet::tiers`]): a list, t1 first, of
/// values or null (or "") for none, each up to 64 characters; none trails.
fn tiers(value: &Value) -> Result<fleet::tiers::Path, &'static str> {
    let list = value.as_array().ok_or("tiers is a list, t1 first")?;
    if list.len() > fleet::tiers::MAX {
        return Err("too many tiers");
    }
    let mut path: fleet::tiers::Path = Vec::new();
    for value in list {
        let value = match value {
            Value::Null => String::new(),
            Value::String(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
            _ => return Err("a tier is a name"),
        };
        if value.chars().count() > 64 {
            return Err("A tier is up to 64 characters");
        }
        path.push(Some(value).filter(|v| !v.is_empty()));
    }
    while path.last().is_some_and(Option::is_none) {
        path.pop();
    }
    Ok(path)
}

/// Why a frame could not be queued.
enum Full {
    /// The phone is too slow; its views resync when it catches up.
    Lagging,
    Gone,
}

fn send(out: &mpsc::Sender<String>, message: &Value) -> Result<(), Full> {
    match out.try_send(message.to_string()) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(_)) => Err(Full::Lagging),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(Full::Gone),
    }
}

impl State {
    async fn run(
        &mut self,
        mut events: mpsc::Receiver<HostEvent>,
        mut apply: mpsc::UnboundedReceiver<Apply>,
        mut server: mpsc::UnboundedReceiver<FromServer>,
    ) {
        let mut flush = tokio::time::interval(self.limits.flush);
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sweep = tokio::time::interval(std::time::Duration::from_secs(30));
        // Hosts due a usage read are asked, and rows whose pace or
        // staleness moved with the clock are sent.
        let tick = (usage_source::reports::ASK_TICK).min(self.limits.usage_ask);
        let mut usage = tokio::time::interval(tick);
        usage.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut record = tokio::time::interval(self.limits.record);
        record.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // CLI upgrades and new models are told once they have gathered.
        let mut updates = tokio::time::interval(self.limits.updates.clamp(
            std::time::Duration::from_millis(50),
            std::time::Duration::from_secs(5),
        ));
        updates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                Some((host, generation, event)) = events.recv() => {
                    self.up.on_event(&host, generation, event);
                }
                Some(work) = apply.recv() => {
                    // Some of it answers phones.
                    self.refresh_filtered();
                    work(&mut self.up)
                }
                Some(message) = server.recv() => self.on_server(message),
                _ = flush.tick() => self.flush(),
                _ = sweep.tick() => self.up.sweep(self.limits.session_grace),
                _ = usage.tick() => {
                    self.up.ask_usage();
                    self.up.dirty_usage |= !self.up.usage.is_empty();
                }
                _ = record.tick() => self.up.record_tick(),
                _ = updates.tick() => self.tell_updates(),
                else => break,
            }
            self.deliver();
        }
    }

    /// Hands phones what the upstream side produced: action answers, and
    /// notifications for turns that ended.
    fn deliver(&mut self) {
        for (conn, message) in std::mem::take(&mut self.up.outbox) {
            self.reply(conn, message);
        }
        for (host, agent, failed) in std::mem::take(&mut self.up.finished) {
            // One read serves both the notification and the row's reply.
            if self.shows(&host, &agent)
                && self.settings.notify_for(&views::agent_key(&host, &agent))
            {
                self.up.describe_turn(&host, &agent, failed);
            } else {
                self.up.refresh_reply(&host, &agent);
            }
        }
        // A notice made just now from an open conversation is ready too.
        for notice in std::mem::take(&mut self.up.notices) {
            // The filter may have come on while its text was being read.
            let of = (notice["host"].as_str()).zip(notice["agent"].as_str());
            if of.is_none_or(|(host, agent)| self.shows(host, agent)) {
                self.broadcast(&notice);
            }
        }
    }

    /// Tells phones of the CLI upgrades and models that have gathered
    /// long enough ([fleet::cli_watch]): one notice per version, sent
    /// again under the same id as more hosts catch up.
    fn tell_updates(&mut self) {
        let notices = self.up.cli.flush(std::time::Instant::now());
        if notices.is_empty() {
            return;
        }
        self.up.dirty_fleet = true;
        // A notice counts every host.
        if !self.settings.notify_updates || self.filter.is_some() {
            return;
        }
        for notice in notices {
            self.broadcast(&json!({
                "type": "notification",
                "id": notice.id,
                "kind": notice.kind.as_str(),
                "state": "info",
                "provider": notice.provider,
                "title": notice.title,
                "body": notice.body,
                "version": notice.version,
                "hosts_on": notice.hosts_on,
                "hosts_total": notice.hosts_total,
                "new_models": notice.new_models,
                "gone_models": notice.gone_models,
                "at": fleet::clock::now_iso(),
            }));
        }
    }

    fn broadcast(&mut self, message: &Value) {
        let conns: Vec<u64> = self.phones.keys().copied().collect();
        for conn in conns {
            self.reply(conn, message.clone());
        }
    }

    fn on_server(&mut self, message: FromServer) {
        self.refresh_filtered();
        match message {
            FromServer::Connected { conn, device, out } => {
                let search = self.offer();
                let welcome = json!({
                    "type": "welcome",
                    "v": proto::VERSION,
                    "hub": { "version": env!("CARGO_PKG_VERSION"), "commit": env!("CRUSTEO_COMMIT") },
                    "device": device,
                    "hosts": views::hosts(
                        self.up.shown(),
                        &self.up.host_since(),
                        &self.up.cli,
                        &self.up.link_reports(),
                    ),
                    "tiers": lists::tier_info(self.up.shown()),
                    "settings": self.settings.public(),
                    // What Find has, as `/api/settings` says it: Ask or not.
                    "search": search,
                    "hidden": self.hidden_at,
                    "limits": {
                        "max_subscriptions": self.limits.max_subscriptions,
                        "list_max": self.limits.list_max,
                        "items_max": self.limits.items_max,
                        "text_max": self.limits.text_max,
                    },
                });
                if send(&out, &welcome).is_ok() {
                    let subs = HashMap::new();
                    self.phones.insert(conn, Phone { out, subs });
                }
            }
            FromServer::Message { conn, message } => self.on_message(conn, *message),
            FromServer::Closed { conn } => self.drop_phone(conn),
            FromServer::Image { key, reply } => {
                if let Some(image) = self.image(key) {
                    let _ = reply.send(Some(Served {
                        image,
                        by_content: true,
                    }));
                } else if let Some(read) =
                    (self.kept_file(key)).and_then(|(host, file)| self.up.read_image(&host, &file))
                {
                    tokio::spawn(async move {
                        let image = read.await.ok().map(|image| Served {
                            image,
                            by_content: false,
                        });
                        let _ = reply.send(image);
                    });
                } else {
                    let _ = reply.send(None);
                }
            }
            FromServer::Hosts { edit, reply } => {
                let _ = reply.send(self.hosts_request(edit));
            }
            FromServer::Daemon { id, reply } => {
                let host = (self.up.fleet.hosts.iter()).find(|host| host.id().as_str() == id);
                let daemon = host.and_then(|host| {
                    let endpoint = host.config.endpoint.clone()?;
                    (!endpoint.trim().is_empty()).then(|| crate::relay::Daemon {
                        endpoint,
                        password: host.config.password.clone(),
                    })
                });
                let _ = reply.send(daemon);
            }
            FromServer::Labels { edit, reply } => {
                let _ = reply.send(self.labels_request(edit));
            }
            FromServer::Settings { edit, reply } => {
                if let Some(edit) = edit {
                    self.edit_settings(&edit);
                }
                let _ = reply.send(self.settings.public());
            }
            FromServer::Extension { name, edit, reply } => {
                let found = (self.extension.clone()).filter(|extension| extension.name() == name);
                let answer = found.map(|extension| extension.answer(edit.as_ref()));
                if edit.is_some() && matches!(answer, Some(Ok(_))) {
                    self.filter = self.extension.as_ref().and_then(|e| e.filter());
                    self.filter_changed();
                }
                let _ = reply.send(answer);
            }
        }
    }

    /// Sends every phone what it may see now: each conversation again whole,
    /// as any row may name an agent.
    fn filter_changed(&mut self) {
        self.up.dirty_fleet = true;
        self.up.dirty_usage = true;
        self.show_filtered(false);
        if self.filter.is_none() {
            self.broadcast(&json!({ "type": "hidden", "at": null }));
        }
        self.broadcast(&json!({ "type": "search", "search": self.offer() }));
        for phone in self.phones.values_mut() {
            for sub in phone.subs.values_mut() {
                sub.stale = true;
            }
        }
        self.flush();
    }

    /// What Find offers phones now.
    fn offer(&self) -> Value {
        let mut search = self.search_offer.clone();
        if self.filter.is_some() {
            search["ask"] = json!(false);
        }
        search
    }

    /// Tells phones to drop all they hold: a page keeps rows that left a
    /// list, and one that is away now finds `hidden` changed on its return.
    fn start_over(&mut self) {
        let now = fleet::clock::now_millis();
        self.hidden_at = Some(self.hidden_at.map_or(now, |last| now.max(last + 1)));
        self.broadcast(&json!({ "type": "hidden", "at": self.hidden_at }));
    }

    /// Works out the fleet phones are shown, if the fleet moved since.
    fn refresh_filtered(&mut self) {
        if self.up.filtered.is_none() || self.up.dirty_fleet {
            self.show_filtered(true);
        }
    }

    /// Works it out, by the `same` filter as last time or another.
    fn show_filtered(&mut self, same: bool) {
        let Some(filter) = &self.filter else {
            if self.up.filtered.take().is_some() {
                self.search.show_only(None);
            }
            self.hidden_at = None;
            return;
        };
        let before: Vec<(fleet::HostId, String)> = (self.up.shown().agents())
            .map(|(host, agent)| (host.id().clone(), agent.id.clone()))
            .collect();
        self.up.show_by(filter, same);
        let shown = self.up.shown();
        self.search.show_only(Some(
            (shown.agents())
                .map(|(host, agent)| (host.name().to_string(), agent.id.clone()))
                .collect(),
        ));
        let newly = (before.iter()).any(|(host, id)| {
            shown.agent(host, id).is_none() && self.up.fleet.agent(host, id).is_some()
        });
        if newly || !same {
            self.start_over();
            self.close_filtered();
        }
    }

    /// Whether phones may hear of this agent.
    fn shows(&mut self, host: &str, agent: &str) -> bool {
        self.refresh_filtered();
        self.up.shows(host, agent)
    }

    /// Ends the conversations phones have open that they may no longer see.
    fn close_filtered(&mut self) {
        if self.filter.is_none() {
            return;
        }
        let mut closed: Vec<(u64, String)> = Vec::new();
        for (conn, phone) in &self.phones {
            for (id, sub) in &phone.subs {
                if let ViewSpec::Conversation { host, agent, .. } = &sub.spec
                    && !self.up.shows(host, agent)
                {
                    closed.push((*conn, id.clone()));
                }
            }
        }
        for (conn, id) in closed {
            let sub = (self.phones.get_mut(&conn)).and_then(|phone| phone.subs.remove(&id));
            if let Some(sub) = sub {
                self.release(&sub.spec);
            }
            self.reply(conn, proto::error(Some(&id), code::NOT_SHOWN, "not shown"));
        }
    }

    /// Takes the settings a phone or desktop changed; others stay.
    fn edit_settings(&mut self, body: &Value) {
        if let Some(on) = body["notify_default"].as_bool() {
            self.settings.notify_default = on;
        }
        if let Some(on) = body["show_background"].as_bool() {
            self.settings.show_background = on;
        }
        if let Some(on) = body["notify_updates"].as_bool() {
            self.settings.notify_updates = on;
        }
        if let Some(on) = body["agent_routing"].as_bool() {
            self.settings.agent_routing = on;
            self.up.set_routing(on);
        }
        self.settings_changed();
    }

    /// An image in a conversation Reef holds, which is one a phone was shown
    /// and, with a filter, still may be.
    fn image(&self, key: u64) -> Option<fleet::prompt::ImageAttachment> {
        let sessions = self.up.sessions.iter();
        let mut shown = sessions.filter(|((host, agent), _)| self.up.shows(host, agent));
        shown.find_map(|(_, session)| {
            session.timeline.items().find_map(|item| match &item.kind {
                fleet::timeline::ItemKind::User { images, .. } => {
                    images.iter().find(|i| i.content_key() == key).cloned()
                }
                _ => None,
            })
        })
    }

    /// The file a key names in a conversation Reef holds: one a prompt's
    /// images are kept in, or one a reply's Markdown image names. Only
    /// these are ever read for a phone.
    fn kept_file(&self, key: u64) -> Option<(String, fleet::images::ImageFile)> {
        self.up
            .sessions
            .iter()
            .filter(|((host, agent), _)| self.up.shows(host, agent))
            .find_map(|((host, agent), session)| {
                let is_it = |file: &fleet::images::ImageFile| views::file_key(host, file) == key;
                let file = session.timeline.items().find_map(|item| match &item.kind {
                    fleet::timeline::ItemKind::User { image_files, .. } => {
                        image_files.iter().find(|file| is_it(file)).cloned()
                    }
                    fleet::timeline::ItemKind::Assistant { text, .. } => {
                        let cwd = (self.up.fleet.agent(&host_id(host), agent))
                            .map(|agent| agent.cwd.clone())
                            .unwrap_or_default();
                        (views::reply_files(text, &cwd).into_iter())
                            .map(|(_, file)| file)
                            .find(is_it)
                    }
                    _ => None,
                })?;
                Some((host.clone(), file))
            })
    }

    fn release(&mut self, spec: &ViewSpec) {
        if let ViewSpec::Conversation { host, agent, .. } = spec {
            self.up.close(host, agent);
        }
    }

    /// Queues an answer for a phone. One that cannot take it is dropped:
    /// it would wait forever for the answer otherwise.
    fn reply(&mut self, conn: u64, message: Value) {
        let Some(phone) = self.phones.get(&conn) else {
            return;
        };
        if send(&phone.out, &message).is_err() {
            self.drop_phone(conn);
        }
    }

    fn drop_phone(&mut self, conn: u64) {
        if let Some(phone) = self.phones.remove(&conn) {
            for sub in phone.subs.values() {
                self.release(&sub.spec);
            }
        }
    }

    fn sub_mut(&mut self, conn: u64, id: &str) -> Option<&mut Sub> {
        self.phones.get_mut(&conn)?.subs.get_mut(id)
    }

    fn on_message(&mut self, conn: u64, message: ClientMsg) {
        match message {
            ClientMsg::Hello { .. } => {
                self.reply(
                    conn,
                    proto::error(None, code::BAD_REQUEST, "already signed in"),
                );
            }
            ClientMsg::Ping { t } => self.reply(conn, json!({ "type": "pong", "t": t })),
            ClientMsg::Invalid { req, problem } => {
                let code = if problem.starts_with("unknown view") {
                    code::UNKNOWN_VIEW
                } else {
                    code::BAD_REQUEST
                };
                let message = match req {
                    Some(req) => proto::result_err(Some(&req), code, &problem),
                    None => proto::error(None, code, &problem),
                };
                self.reply(conn, message);
            }
            ClientMsg::Subscribe { id, view } => self.subscribe(conn, id, view),
            ClientMsg::Unsubscribe { id } => {
                let removed = self
                    .phones
                    .get_mut(&conn)
                    .and_then(|phone| phone.subs.remove(&id));
                if let Some(sub) = removed {
                    self.release(&sub.spec);
                }
            }
            ClientMsg::Window { id, offset, limit } => {
                if let Some(sub) = self.sub_mut(conn, &id) {
                    match &mut sub.spec {
                        ViewSpec::Agents { spec } => {
                            spec.offset = offset;
                            spec.limit = limit;
                        }
                        ViewSpec::NeedsYou { limit: l } => *l = limit,
                        ViewSpec::Map { .. } | ViewSpec::Conversation { .. } | ViewSpec::Usage => {}
                    }
                    sub.stale = true;
                }
                self.send_owed(conn);
            }
            ClientMsg::Resync { id } => {
                if let Some(sub) = self.sub_mut(conn, &id) {
                    sub.stale = true;
                }
                self.send_owed(conn);
            }
            ClientMsg::Focus { id, agents } => {
                if let Some(sub) = self.sub_mut(conn, &id)
                    && let ViewSpec::Map { focus, .. } = &mut sub.spec
                {
                    *focus = agents;
                    sub.poke = true;
                }
                self.send_owed(conn);
            }
            ClientMsg::Older { req, id, turns } => self.older(conn, req, id, turns),
            ClientMsg::Detail { req, id, item } => {
                let detail = self
                    .phones
                    .get(&conn)
                    .and_then(|p| p.subs.get(&id))
                    .and_then(|sub| match &sub.spec {
                        ViewSpec::Conversation { host, agent, .. }
                            if self.up.shows(host, agent) =>
                        {
                            self.up.sessions.get(&(host.clone(), agent.clone()))
                        }
                        _ => None,
                    })
                    .filter(|session| {
                        let mut items = session.timeline.items();
                        items.find(|i| i.id == item).is_some_and(|item| {
                            !fleet::display::filtered_in_stream(self.up.shown(), &item.kind)
                        })
                    })
                    .and_then(|session| views::detail(&session.timeline, &item, &self.limits));
                let message = match detail {
                    Some(detail) => proto::result_ok(req.as_deref(), json!({ "detail": detail })),
                    None => proto::result_err(req.as_deref(), code::NOT_FOUND, "no such item"),
                };
                self.reply(conn, message);
            }
            ClientMsg::Action { req, action, body } => {
                if let Err((code, message)) = self.act(conn, req.clone(), &action, &body) {
                    self.reply(conn, proto::result_err(req.as_deref(), code, &message));
                }
            }
            ClientMsg::CreateOptions { req, host } => {
                if self.up.shown().host(&host_id(&host)).is_none() {
                    let message =
                        proto::result_err(req.as_deref(), code::NOT_FOUND, "no such host");
                    return self.reply(conn, message);
                }
                self.up.create_options(&host, Reply { conn, req });
            }
        }
    }

    /// A `create` action's agent, checked against what Reef knows: the
    /// host, the workspace or directory, the labels and the prompt. The
    /// provider and its choices are checked against the host's providers.
    fn new_agent(&self, body: &Value) -> Result<(String, NewAgent), (&'static str, String)> {
        let bad = |what: &str| (code::BAD_REQUEST, what.to_string());
        let text = |key: &str| {
            body[key]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        };
        let host = text("host").ok_or_else(|| bad("no host"))?;
        let found = self
            .up
            .fleet
            .host(&host_id(&host))
            .ok_or((code::NOT_FOUND, "no such host".to_string()))?;
        let provider = text("provider").ok_or_else(|| bad("no provider"))?;
        let (workspace, cwd) = match (text("workspace"), text("cwd")) {
            (Some(id), _) => {
                let workspace = found
                    .directory
                    .workspaces
                    .get(&id)
                    .ok_or((code::NOT_FOUND, "no such workspace".to_string()))?;
                (Some(id), workspace.directory().to_string())
            }
            (None, Some(cwd)) => {
                if cwd.len() > 4096 || cwd.contains('\n') {
                    return Err(bad("That is not a directory"));
                }
                // A directory a workspace already has is that workspace.
                let known = (found.directory.workspaces.values())
                    .find(|w| w.archiving_at.is_none() && w.directory() == cwd)
                    .map(|w| w.id.clone());
                (known, cwd)
            }
            (None, None) => return Err(bad("Pick a workspace or a directory")),
        };
        let labels = match body["labels"].is_null() {
            true => None,
            false => Some(labels(&body["labels"]).map_err(bad)?),
        };
        let tiers = match body["tiers"].is_null() {
            true => None,
            false => Some(tiers(&body["tiers"]).map_err(bad)?),
        };
        let message_id = text("message_id").unwrap_or_else(fleet::clock::uuid_v4);
        let prompt = fleet::prompt::Prompt {
            text: body["text"].as_str().unwrap_or_default().trim().to_string(),
            ..Default::default()
        };
        let new = NewAgent {
            provider,
            model: text("model"),
            mode: text("mode"),
            thinking: text("thinking"),
            workspace,
            cwd,
            labels,
            tiers,
            prompt,
            message_id,
        };
        Ok((host, new))
    }

    /// Starts an action. Daemon writes answer later, through the
    /// upstream outbox; settings answer at once. `Err` is an answer to
    /// send now.
    fn act(
        &mut self,
        conn: u64,
        req: Option<String>,
        action: &str,
        body: &Value,
    ) -> Result<(), (&'static str, String)> {
        let reply = Reply {
            conn,
            req: req.clone(),
        };
        let text = |key: &str| body[key].as_str().map(str::to_string);
        let bad = |what: &str| (code::BAD_REQUEST, what.to_string());
        if action == "settings" {
            self.edit_settings(body);
            self.reply(conn, proto::result_ok(req.as_deref(), json!({})));
            return Ok(());
        }
        if action == "host_add" || action == "host_remove" {
            return self.edit_hosts(conn, req, action, body);
        }
        if action == "create" {
            let (host, new) = self.new_agent(body)?;
            self.up.create(&host, new, reply);
            return Ok(());
        }
        if !proto::ACTIONS.contains(&action) {
            return Err(bad("unknown action"));
        }
        let host = text("host").ok_or_else(|| bad("no host"))?;
        let agent = text("agent").ok_or_else(|| bad("no agent"))?;
        // As for opening it: a phone that knew its id from before it was
        // hidden must not act on it either.
        if !self.shows(&host, &agent) {
            return Err((code::NOT_SHOWN, "not shown".into()));
        }
        if self.up.fleet.agent(&host_id(&host), &agent).is_none() {
            return Err((code::NOT_FOUND, "no such agent".into()));
        }
        match action {
            "notify" => {
                let key = views::agent_key(&host, &agent);
                self.settings.set_notify(&key, body["on"].as_bool());
                self.settings_changed();
                self.reply(conn, proto::result_ok(req.as_deref(), json!({})));
            }
            "permission" => {
                let ask = text("ask").ok_or_else(|| bad("no ask"))?;
                self.up
                    .pending_request(&host, &agent, &ask)
                    .ok_or((code::NOT_FOUND, "That request is no longer pending".into()))?;
                let allow = match body["decision"].as_str() {
                    Some("allow") => true,
                    Some("deny") => false,
                    _ => return Err(bad("decision is allow or deny")),
                };
                let fallback = if allow { "accept" } else { "reject" };
                let action_id = text("action_id").unwrap_or_else(|| fallback.into());
                let response = if allow {
                    json!({ "behavior": "allow", "selectedActionId": action_id })
                } else {
                    json!({
                        "behavior": "deny",
                        "selectedActionId": action_id,
                        "message": text("message").unwrap_or_else(|| "Denied by user".into()),
                    })
                };
                self.up
                    .respond_permission(&host, &agent, &ask, response, reply);
            }
            "answer" => {
                let ask = text("ask").ok_or_else(|| bad("no ask"))?;
                let request = self
                    .up
                    .pending_request(&host, &agent, &ask)
                    .ok_or((code::NOT_FOUND, "That question is no longer pending".into()))?;
                let questions = fleet::questions::parse(&request["input"])
                    .ok_or_else(|| bad("that request is not a question"))?;
                let response = if body["dismiss"] == true {
                    fleet::questions::dismiss(&request, &questions, &[], &[])
                } else {
                    let (selected, others) = selections(&body["answers"], questions.len());
                    let unanswered = questions
                        .iter()
                        .enumerate()
                        .any(|(i, q)| !q.answered(&selected[i], &others[i]));
                    if unanswered {
                        return Err(bad("Answer every question first"));
                    }
                    let answers = fleet::questions::answers(&questions, &selected, &others);
                    fleet::questions::submit(&request, answers)
                };
                self.up
                    .respond_permission(&host, &agent, &ask, response, reply);
            }
            "stop" => self.up.stop(&host, &agent, reply),
            "send" | "steer" => {
                let id = text("message_id").filter(|id| !id.is_empty());
                let images = images(&body["images"]).map_err(bad)?;
                let message = text("text")
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| (!images.is_empty()).then(String::new));
                match (action, id, message) {
                    // Steering a message that waits in the host's queue.
                    ("steer", Some(id), None) => self.up.promote_queued(&host, &agent, &id, reply),
                    (_, Some(id), Some(message)) => {
                        let steer = action == "steer";
                        let prompt = fleet::prompt::Prompt {
                            text: message,
                            images,
                        };
                        // Whether the phone showed the agent mid-turn.
                        let busy = body["busy"].as_bool();
                        self.up.send(&host, &agent, prompt, id, steer, busy, reply);
                    }
                    (_, None, _) => return Err(bad("no message_id")),
                    (_, _, None) => return Err(bad("nothing to send")),
                }
            }
            "unqueue" => {
                let id = text("message_id").ok_or_else(|| bad("no message_id"))?;
                self.up.withdraw_queued(&host, &agent, &id, reply);
            }
            "archive" => self.up.archive(&host, &agent, reply),
            "rename" => {
                let name = body["name"].as_str().unwrap_or_default().trim().to_string();
                if name.is_empty() {
                    return Err(bad("name is the agent's new name"));
                }
                if name.chars().count() > crate::upstream::NAME_MAX {
                    return Err(bad("that name is too long"));
                }
                self.up.rename(&host, &agent, name, reply);
            }
            "set_model" => {
                let model = body["model"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if model.is_empty() {
                    return Err(bad("model is the agent's model"));
                }
                self.up.set_model(&host, &agent, model, reply);
            }
            "set_thinking" => {
                let thinking = body["thinking"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if thinking.is_empty() {
                    return Err(bad("thinking is the agent's effort"));
                }
                self.up.set_thinking(&host, &agent, thinking, reply);
            }
            "switch_provider" => {
                let provider = text("provider")
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| bad("provider is the one to switch to"))?;
                let model = text("model")
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty());
                let id = text("message_id")
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| bad("no message_id"))?;
                let images = images(&body["images"]).map_err(bad)?;
                let message = text("text")
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| (!images.is_empty()).then(String::new))
                    .ok_or_else(|| bad("a switch carries the first message there"))?;
                let prompt = fleet::prompt::Prompt {
                    text: message,
                    images,
                };
                // Skiff picks a provider and a model; the host gives the
                // new provider's default mode and thinking.
                let switch = fleet::requests::ProviderSwitch {
                    provider,
                    model,
                    ..Default::default()
                };
                self.up
                    .switch_provider(&host, &agent, prompt, switch, id, reply);
            }
            "set_mode" => {
                let mode = body["mode"].as_str().unwrap_or_default().trim().to_string();
                if mode.is_empty() {
                    return Err(bad("mode is the agent's mode"));
                }
                self.up.set_mode(&host, &agent, mode, reply);
            }
            "seen" => self.up.seen(&host, &agent, reply),
            "delete" => self.up.delete(&host, &agent, reply),
            "relabel" => {
                if !body["labels"].is_array() {
                    return Err(bad("labels is a list of label names"));
                }
                let labels = labels(&body["labels"]).map_err(bad)?;
                self.up.relabel(&host, &agent, labels, reply);
            }
            "set_workspace_labels" => {
                if !body["labels"].is_array() {
                    return Err(bad("labels is a list of label names"));
                }
                let labels = labels(&body["labels"]).map_err(bad)?;
                self.up.relabel_workspace(&host, &agent, labels, reply);
            }
            "set_tiers" => {
                let tiers = tiers(&body["tiers"]).map_err(bad)?;
                self.up.set_tiers(&host, &agent, tiers, reply);
            }
            _ => return Err(bad("unknown action")),
        }
        Ok(())
    }

    /// Adds, updates or removes a host, saved to `hosts.json` first so what
    /// clients see matches what the next start will have.
    fn apply_host_edit(&mut self, op: &str, body: &Value) -> Result<(), (&'static str, String)> {
        enum Change {
            Add(HostConfig),
            Remove(String),
            Reconnect(HostConfig),
            None,
        }
        let bad = |what: &str| (code::BAD_REQUEST, what.to_string());
        let name = body["name"].as_str().unwrap_or_default().trim().to_string();
        let mut configs = self.host_configs.clone();
        let change = match op {
            "add" => {
                let config = new_host(&name, body).map_err(bad)?;
                if configs.iter().any(|h| h.name.eq_ignore_ascii_case(&name)) {
                    return Err(bad("A host has that name already"));
                }
                configs.push(config.clone());
                if config.disabled {
                    Change::None
                } else {
                    Change::Add(config)
                }
            }
            "update" => {
                let Some(index) = configs.iter().position(|h| h.name == name) else {
                    return Err((code::NOT_FOUND, "no such host".into()));
                };
                let before = configs[index].clone();
                let mut after = before.clone();
                if let Some(value) = body.get("endpoint").filter(|v| !v.is_null()) {
                    let raw = value
                        .as_str()
                        .ok_or_else(|| bad("endpoint must be a string"))?;
                    after.endpoint = Some(parse_endpoint(raw).map_err(bad)?);
                }
                let endpoint_changed = before.endpoint != after.endpoint;
                if body["clear_password"].as_bool() == Some(true) {
                    after.password = None;
                } else if let Some(password) = body["password"].as_str().filter(|p| !p.is_empty()) {
                    after.password = Some(password.to_string());
                } else if endpoint_changed {
                    // Never send a password saved for an old address to a new one.
                    after.password = None;
                }
                if let Some(disabled) = body["disabled"].as_bool() {
                    after.disabled = disabled;
                }
                configs[index] = after.clone();
                match (before.disabled, after.disabled) {
                    (false, true) => Change::Remove(name),
                    (true, false) => Change::Add(after),
                    (false, false)
                        if before.endpoint != after.endpoint
                            || before.password != after.password =>
                    {
                        Change::Reconnect(after)
                    }
                    _ => Change::None,
                }
            }
            "remove" => {
                if !configs.iter().any(|h| h.name == name) {
                    return Err((code::NOT_FOUND, "no such host".into()));
                }
                configs.retain(|h| h.name != name);
                Change::Remove(name)
            }
            _ => return Err(bad("op is not add, update or remove")),
        };
        if let Some(path) = &self.hosts_file {
            config::save_hosts(path, &configs)
                .map_err(|err| (code::UPSTREAM, format!("Could not save the hosts: {err}")))?;
        }
        self.host_configs = configs;
        match change {
            Change::Add(config) => {
                self.up.add_host(config);
            }
            Change::Remove(name) => {
                self.up.remove_host(&name);
            }
            Change::Reconnect(config) => {
                self.up.remove_host(&config.name);
                self.up.add_host(config);
            }
            Change::None => {}
        }
        Ok(())
    }

    fn edit_hosts(
        &mut self,
        conn: u64,
        req: Option<String>,
        action: &str,
        body: &Value,
    ) -> Result<(), (&'static str, String)> {
        let op = if action == "host_add" {
            "add"
        } else {
            "remove"
        };
        self.apply_host_edit(op, body)?;
        self.reply(conn, proto::result_ok(req.as_deref(), json!({})));
        Ok(())
    }

    /// A desktop's `/api/hosts`: the host list, after `edit` if one came.
    fn hosts_request(&mut self, edit: Option<Value>) -> Value {
        let Some(edit) = edit else {
            return desktop_hosts(&self.host_configs, &self.up.link_reports());
        };
        let op = edit["op"].as_str().unwrap_or_default();
        let outcome = self.apply_host_edit(op, &edit);
        let mut answer = desktop_hosts(&self.host_configs, &self.up.link_reports());
        match outcome {
            Ok(()) => {
                answer["ok"] = json!(true);
            }
            Err((_, error)) => {
                answer["ok"] = json!(false);
                answer["error"] = json!(error);
            }
        }
        answer
    }

    /// Writes the label catalog to its file, if Reef has one.
    fn save_labels(&mut self) {
        let Some(catalog) = &self.up.fleet.labels else {
            return;
        };
        self.labels_saved = Some(catalog.revision);
        if let Some(path) = &self.labels_path
            && let Err(err) = catalog::save(path, catalog)
        {
            eprintln!("reef: saving labels: {err}");
        }
    }

    /// A desktop's `/api/labels`: the catalog, after `edit` if one came.
    fn labels_request(&mut self, edit: Option<Value>) -> Value {
        let Some(catalog) = self.up.fleet.labels.as_mut() else {
            return json!({ "ok": false, "error": "Reef keeps no labels" });
        };
        let answer = match edit {
            None => json!({ "ok": true }),
            Some(edit) => match catalog::edit(catalog, &edit) {
                Ok(mut answer) => {
                    answer["ok"] = json!(true);
                    self.save_labels();
                    self.up.dirty_fleet = true;
                    answer
                }
                Err(error) => json!({ "ok": false, "error": error }),
            },
        };
        let mut answer = answer;
        answer["catalog"] = json!(self.up.fleet.labels);
        answer
    }

    /// Saves the settings and tells every phone; agent rows carry their
    /// own choice, so the lists are worked out again.
    fn settings_changed(&mut self) {
        self.save_settings();
        self.up.dirty_fleet = true;
        let message = json!({ "type": "settings", "settings": self.settings.public() });
        self.broadcast(&message);
    }

    fn save_settings(&self) {
        if let Some(path) = &self.settings_path
            && let Err(err) = self.settings.save(path)
        {
            eprintln!("reef: saving settings: {err}");
        }
    }

    /// Drops the notify choices of agents no host has any more, once every
    /// host is connected and has sent its whole agent list: an agent
    /// missing from a host still loading is not gone.
    fn prune_settings(&mut self) {
        if !self.up.all_synced() {
            return;
        }
        let fleet = &self.up.fleet;
        let before = self.settings.notify.len();
        self.settings.notify.retain(|key, _| {
            key.split_once('/')
                .is_some_and(|(host, agent)| fleet.agent(&host_id(host), agent).is_some())
        });
        if self.settings.notify.len() != before {
            self.save_settings();
        }
    }

    fn subscribe(&mut self, conn: u64, id: String, view: ViewSpec) {
        let Some(phone) = self.phones.get(&conn) else {
            return;
        };
        if !phone.subs.contains_key(&id) && phone.subs.len() >= self.limits.max_subscriptions {
            let message = proto::error(Some(&id), code::TOO_MANY, "too many views open");
            self.reply(conn, message);
            return;
        }
        if let ViewSpec::Conversation { host, agent, .. } = &view {
            if !self.shows(host, agent) {
                let message = proto::error(Some(&id), code::NOT_SHOWN, "not shown");
                self.reply(conn, message);
                return;
            }
            if self.up.fleet.agent(&host_id(host), agent).is_none() {
                let message = proto::error(Some(&id), code::NOT_FOUND, "no such agent");
                self.reply(conn, message);
                return;
            }
            self.up.open(host, agent);
        }
        let sent = match view {
            ViewSpec::Conversation { .. } => Sent::Conversation(Box::default()),
            _ => Sent::Nothing,
        };
        let sub = Sub {
            spec: view,
            seq: 0,
            stale: true,
            poke: false,
            sent,
        };
        let replaced = self
            .phones
            .get_mut(&conn)
            .and_then(|phone| phone.subs.insert(id, sub));
        if let Some(old) = replaced {
            self.release(&old.spec);
        }
        self.send_owed(conn);
    }

    fn older(&mut self, conn: u64, req: Option<String>, id: String, turns: usize) {
        let found = self
            .phones
            .get(&conn)
            .and_then(|p| p.subs.get(&id))
            .map(|sub| match &sub.spec {
                ViewSpec::Conversation { host, agent, .. } => Some((host.clone(), agent.clone())),
                _ => None,
            });
        let key = match found {
            Some(Some(key)) => key,
            Some(None) => {
                let message =
                    proto::result_err(req.as_deref(), code::BAD_REQUEST, "not a conversation");
                self.reply(conn, message);
                return;
            }
            None => {
                let message = proto::result_err(req.as_deref(), code::NOT_FOUND, "no such view");
                self.reply(conn, message);
                return;
            }
        };
        let pages = self.up.sessions.get(&key).map_or(0, |s| s.pages);
        if let Some(Sub {
            sent: Sent::Conversation(sent),
            ..
        }) = self.sub_mut(conn, &id)
        {
            sent.older = Some(Older {
                req,
                turns,
                pages,
                fetched: false,
            });
        }
        // Settled at the next flush: with what is loaded, or once the page
        // it needs lands.
        self.up.dirty_sessions.insert(key);
    }

    /// Every changed view's delta, and the snapshots owed.
    fn flush(&mut self) {
        let fleet_changed = self.up.dirty_fleet;
        let sessions = std::mem::take(&mut self.up.dirty_sessions);
        let usage_changed = std::mem::take(&mut self.up.dirty_usage);
        if fleet_changed {
            self.prune_settings();
            catalog::keep_up(&mut self.up.fleet, self.started, std::time::Instant::now());
            // Relabels may have made labels too.
            let revision = self.up.fleet.labels.as_ref().map(|c| c.revision);
            if revision != self.labels_saved {
                self.save_labels();
            }
            self.refresh_filtered();
            self.close_filtered();
            self.up.dirty_fleet = false;
        }
        // Hosts and the tiers travel together. Link health moves on its
        // own heartbeat, between fleet changes.
        let links = self.up.link_reports();
        if fleet_changed || links != self.links_sent {
            let hosts = json!({
                "type": "hosts",
                "hosts": views::hosts(self.up.shown(), &self.up.host_since(), &self.up.cli, &links),
                "tiers": lists::tier_info(self.up.shown()),
            });
            self.links_sent = links;
            if hosts != self.hosts_sent {
                self.hosts_sent = hosts.clone();
                let message = hosts;
                let conns: Vec<u64> = self.phones.keys().copied().collect();
                for conn in conns {
                    self.reply(conn, message.clone());
                }
            }
        }
        self.send_views(None, fleet_changed, usage_changed, &sessions);
    }

    /// Only the snapshots `conn` is owed, now rather than at the next tick.
    fn send_owed(&mut self, conn: u64) {
        self.refresh_filtered();
        self.send_views(Some(conn), false, false, &HashSet::new());
    }

    fn send_views(
        &mut self,
        only: Option<u64>,
        fleet_changed: bool,
        usage_changed: bool,
        sessions: &HashSet<(String, String)>,
    ) {
        // Lists are worked out once, whoever asks.
        let mut needs_you: Option<Vec<(String, Value)>> = None;
        let mut usage: Option<Vec<(String, Value)>> = None;
        let mut fetches: Vec<(u64, String)> = Vec::new();
        let mut lookups: Vec<(Vec<String>, (String, String))> = Vec::new();
        // Agents shown whose latest reply is not known yet.
        let mut wanted: Vec<(String, String)> = Vec::new();
        let cx = lists::Context {
            settings: &self.settings,
            replies: &self.up.replies.known,
        };
        let mut drop = Vec::new();
        for (conn, phone) in self.phones.iter_mut() {
            if only.is_some_and(|only| only != *conn) {
                continue;
            }
            // A phone that fell behind gets its snapshots once its queue
            // has room for them again.
            let room = phone.out.capacity() > phone.out.max_capacity() / 2;
            let mut lagging = false;
            for (id, sub) in phone.subs.iter_mut() {
                let touched = match &sub.spec {
                    ViewSpec::Conversation { host, agent, .. } => {
                        fleet_changed || sessions.contains(&(host.clone(), agent.clone()))
                    }
                    ViewSpec::Usage => usage_changed,
                    _ => fleet_changed,
                };
                if (sub.stale && !room) || (!touched && !sub.stale && !sub.poke) {
                    continue;
                }
                sub.poke = false;
                let mut wants = Wants::default();
                let messages = match &sub.spec {
                    ViewSpec::NeedsYou { limit } => {
                        let rows =
                            needs_you.get_or_insert_with(|| views::needs_you(self.up.shown(), &cx));
                        let out = lists::ListOut {
                            total: rows.len(),
                            groups: Vec::new(),
                            rows: views::window(rows, 0, *limit),
                        };
                        wanted.extend(shown_agents(&out));
                        list_message(id, sub, out, 0).into_iter().collect()
                    }
                    ViewSpec::Agents { spec } => {
                        let out = lists::agent_list(self.up.shown(), spec, &cx);
                        wanted.extend(shown_agents(&out));
                        let offset = spec.offset;
                        list_message(id, sub, out, offset).into_iter().collect()
                    }
                    ViewSpec::Map { spec, focus } => {
                        let out = lists::map_view(self.up.shown(), spec, focus, &cx);
                        wanted.extend(out.cards.iter().filter_map(|(key, _)| {
                            let (host, id) = key.split_once('/')?;
                            Some((host.to_string(), id.to_string()))
                        }));
                        map_message(id, sub, out).into_iter().collect()
                    }
                    ViewSpec::Conversation { .. } => {
                        conversation_messages(id, sub, &self.up, &cx, &self.limits, &mut wants)
                    }
                    ViewSpec::Usage => {
                        let rows = usage.get_or_insert_with(|| {
                            let now = usage_source::unix_now();
                            crate::usage::rows(&self.up.usage, now, self.filter.as_deref())
                        });
                        let out = lists::ListOut {
                            total: rows.len(),
                            groups: Vec::new(),
                            rows: rows.clone(),
                        };
                        list_message(id, sub, out, 0).into_iter().collect()
                    }
                };
                if wants.fetch_older {
                    fetches.push((*conn, id.clone()));
                }
                if let ViewSpec::Conversation { host, agent, .. } = &sub.spec
                    && !wants.names.is_empty()
                {
                    lookups.push((wants.names, (host.clone(), agent.clone())));
                }
                for message in messages {
                    match send(&phone.out, &message) {
                        Ok(()) => {}
                        // An `older`'s answer is owed like any result
                        // (3.13): one that does not fit closes the socket.
                        Err(Full::Lagging) if message["type"] != "result" => lagging = true,
                        Err(Full::Lagging | Full::Gone) => {
                            if !drop.contains(conn) {
                                drop.push(*conn);
                            }
                        }
                    }
                }
            }
            if lagging {
                // Every view of it resyncs: deltas already queued may
                // build on ones that were dropped.
                for sub in phone.subs.values_mut() {
                    sub.stale = true;
                }
            }
        }
        for conn in drop {
            self.drop_phone(conn);
        }
        for (conn, id) in fetches {
            self.fetch_older(conn, &id);
        }
        for (names, of) in lookups {
            self.up.look_up(names, of);
        }
        self.up.want_replies(wanted);
        self.up.pump_replies();
    }

    /// Asks the daemon for the page an `older` needs; if there is none to
    /// ask for, settles it with what is loaded.
    fn fetch_older(&mut self, conn: u64, id: &str) {
        let Some(sub) = self.phones.get(&conn).and_then(|p| p.subs.get(id)) else {
            return;
        };
        let ViewSpec::Conversation { host, agent, .. } = &sub.spec else {
            return;
        };
        let key = (host.clone(), agent.clone());
        let asked = self.up.fetch_older(&key.0, &key.1);
        let pages = self.up.sessions.get(&key).map_or(0, |s| s.pages);
        if let Some(Sub {
            sent: Sent::Conversation(sent),
            ..
        }) = self.sub_mut(conn, id)
            && let Some(older) = &mut sent.older
        {
            older.fetched = true;
            older.pages = pages;
        }
        if !asked {
            // Settle now from what is there.
            self.up.dirty_sessions.insert(key);
        }
    }
}

/// A question form's answers, one `{"selected": [option indexes], "other":
/// "typed text"}` per question, in order, as `fleet::questions` takes them.
fn selections(
    answers: &Value,
    count: usize,
) -> (Vec<std::collections::BTreeSet<usize>>, Vec<String>) {
    let mut selected = vec![std::collections::BTreeSet::new(); count];
    let mut others = vec![String::new(); count];
    for (i, answer) in answers
        .as_array()
        .into_iter()
        .flatten()
        .take(count)
        .enumerate()
    {
        selected[i] = answer["selected"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n.as_u64().map(|n| n as usize))
            .collect();
        others[i] = answer["other"].as_str().unwrap_or_default().to_string();
    }
    (selected, others)
}

/// The agents a list's rows show, as (host, agent id).
fn shown_agents(out: &lists::ListOut) -> Vec<(String, String)> {
    out.rows
        .iter()
        .filter_map(|(_, row)| Some((row["host"].as_str()?.into(), row["id"].as_str()?.into())))
        .collect()
}

/// A list view's next message: a snapshot when owed, else a delta when
/// something in its window or its groups changed.
fn list_message(id: &str, sub: &mut Sub, out: lists::ListOut, offset: usize) -> Option<Value> {
    let lists::ListOut {
        total,
        groups,
        rows,
    } = out;
    let groups = Value::Array(groups);
    if sub.stale || !matches!(sub.sent, Sent::List { .. }) {
        sub.stale = false;
        let mut message = json!({
            "type": "snapshot", "id": id, "seq": sub.seq, "total": total, "offset": offset,
            "rows": rows.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>(),
        });
        if groups.as_array().is_some_and(|g| !g.is_empty()) {
            message["groups"] = groups.clone();
        }
        sub.sent = Sent::List {
            total,
            groups,
            rows,
        };
        return Some(message);
    }
    let Sent::List {
        total: old_total,
        groups: old_groups,
        rows: old,
    } = &sub.sent
    else {
        return None;
    };
    let mut delta = views::diff_rows(old, &rows).unwrap_or_default();
    if *old_total != total {
        delta.insert("total".into(), json!(total));
    }
    if *old_groups != groups {
        delta.insert("groups".into(), groups.clone());
    }
    if delta.is_empty() {
        return None;
    }
    sub.seq += 1;
    delta.insert("type".into(), json!("delta"));
    delta.insert("id".into(), json!(id));
    delta.insert("seq".into(), json!(sub.seq));
    sub.sent = Sent::List {
        total,
        groups,
        rows,
    };
    Some(Value::Object(delta))
}
/// A map's next message. Its delta nests the row-style changes of its
/// two lists, `tiles` and `cards`, beside `lanes` when they changed.
fn map_message(id: &str, sub: &mut Sub, out: lists::MapOut) -> Option<Value> {
    let lists::MapOut {
        lanes,
        tiles,
        cards,
    } = out;
    let lanes = Value::Array(lanes);
    let values = |rows: &[(String, Value)]| rows.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>();
    if sub.stale || !matches!(sub.sent, Sent::Map { .. }) {
        sub.stale = false;
        let message = json!({
            "type": "snapshot", "id": id, "seq": sub.seq,
            "lanes": lanes, "tiles": values(&tiles), "cards": values(&cards),
        });
        sub.sent = Sent::Map {
            lanes,
            tiles,
            cards,
        };
        return Some(message);
    }
    let Sent::Map {
        lanes: old_lanes,
        tiles: old_tiles,
        cards: old_cards,
    } = &sub.sent
    else {
        return None;
    };
    let mut delta = Map::new();
    if *old_lanes != lanes {
        delta.insert("lanes".into(), lanes.clone());
    }
    if let Some(changes) = views::diff_rows(old_tiles, &tiles) {
        delta.insert("tiles".into(), Value::Object(changes));
    }
    if let Some(changes) = views::diff_rows(old_cards, &cards) {
        delta.insert("cards".into(), Value::Object(changes));
    }
    if delta.is_empty() {
        return None;
    }
    sub.seq += 1;
    delta.insert("type".into(), json!("delta"));
    delta.insert("id".into(), json!(id));
    delta.insert("seq".into(), json!(sub.seq));
    sub.sent = Sent::Map {
        lanes,
        tiles,
        cards,
    };
    Some(Value::Object(delta))
}

/// How many times `items_max` a conversation's window may grow to, by new
/// turns and `older`, before its oldest turns go.
const WINDOW_GROWTH: usize = 4;

/// A conversation's next messages: a snapshot or a delta, and the answer
/// to an `older` it settled.
fn conversation_messages(
    id: &str,
    sub: &mut Sub,
    up: &Upstream,
    cx: &lists::Context,
    limits: &Limits,
    wants: &mut Wants,
) -> Vec<Value> {
    let ViewSpec::Conversation { host, agent, turns } = &sub.spec else {
        return Vec::new();
    };
    let Sent::Conversation(sent) = &mut sub.sent else {
        return Vec::new();
    };
    let Some(session) = up.sessions.get(&(host.clone(), agent.clone())) else {
        return Vec::new();
    };
    if !up.shows(host, agent) {
        return Vec::new();
    }
    let shown = up.shown();
    let (row, details) = shown
        .host(&host_id(host))
        .and_then(|h| {
            let a = h.directory.agents.get(agent)?;
            Some((views::agent_row(h, a, cx), views::agent_details(h, a)))
        })
        .unzip();
    let known = shown.agent(&host_id(host), agent);
    let cwd = known.map(|a| a.cwd.clone()).unwrap_or_default();
    let steers = known.is_none_or(|a| a.can_steer());
    let timeline = &session.timeline;

    let epoch = timeline.cursor.as_ref().map(|c| c.epoch.clone());
    let mut snapshot = sub.stale || sent.view.is_none();
    let anchored = sent
        .anchor
        .as_deref()
        .is_some_and(|a| timeline.items().any(|item| item.id == a));
    if (sent.epoch.is_some() && sent.epoch != epoch) || (sent.anchor.is_some() && !anchored) {
        // The daemon rebuilt the timeline: start over from its end.
        sent.anchor = None;
        snapshot = true;
    }
    let mut from = views::anchor_index(timeline, sent.anchor.as_deref(), *turns, limits);

    // An `older` shows what is loaded before the window; when nothing is,
    // it waits for one more page from the daemon.
    let mut settled = None;
    if let Some(older) = sent.older.clone() {
        let loaded_before = timeline
            .items()
            .take(from)
            .any(|item| !fleet::display::hidden_in_stream(&item.kind));
        let page_landed = older.fetched && session.pages > older.pages;
        if !loaded_before && timeline.has_older && !page_landed {
            if !older.fetched && !session.fetching() {
                wants.fetch_older = true;
            }
        } else {
            from = views::older_index(timeline, from, older.turns, limits);
            sent.older = None;
            settled = Some(older.req);
        }
    }
    // The window stays bounded (3.12): a snapshot carries the last
    // `items_max` items at most, and a window that new turns or `older`
    // widened loses its oldest turns once it passes WINDOW_GROWTH times
    // that. Not while an `older` is being settled, which would undo it.
    if settled.is_none() && sent.older.is_none() {
        let budget = if snapshot {
            limits.items_max
        } else {
            limits.items_max.saturating_mul(WINDOW_GROWTH)
        };
        from = from.max(views::window_floor(timeline, budget));
    }
    if !timeline.is_empty() {
        sent.anchor = views::item_id(timeline, from);
    }
    sent.epoch = epoch;
    let unknown = std::cell::RefCell::new(Vec::new());
    let names = |link: &fleet::display::AgentLink| {
        if let Some((on, agent)) = shown.named(&host_id(host), &link.id) {
            return Some(views::Named {
                title: agent.display_title(),
                at: Some((on.name().to_string(), agent.id.clone())),
            });
        }
        if link.title.is_some() {
            return None;
        }
        match up.recorded.get(&link.id) {
            Some(title) => title.clone().map(|title| views::Named { title, at: None }),
            None => {
                unknown.borrow_mut().push(link.id.clone());
                None
            }
        }
    };
    let view = views::conversation(timeline, host, &cwd, from, limits, &names, shown);
    wants.names = unknown.into_inner();

    let mut fields = Map::new();
    fields.insert("agent".into(), row.unwrap_or(Value::Null));
    // For the agent's details: its subagents, where it runs, its mode.
    fields.insert("details".into(), details.unwrap_or(Value::Null));
    fields.insert("loading".into(), json!(session.loading));
    fields.insert("error".into(), json!(session.error));
    fields.insert("has_older".into(), json!(view.has_older));
    fields.insert("working".into(), json!(view.working));
    fields.insert("asks".into(), Value::Array(view.asks.clone()));
    // What waits for the agent in its host's queue, in delivery order: who
    // sent it (another agent, or a notice), and whether it is on its way
    // already (then neither Steer nor Drop can touch it).
    let queued: Vec<Value> = (session.queue.messages().into_iter())
        // Who sent it is a title here, with no id to look the agent up by.
        .filter(|m| !shown.filtered() || m.sender_kind == "user")
        .map(|m| {
            let mut queued = json!({ "id": m.id, "text": proto::clip(&m.text, limits.text_max).0 });
            if m.sender_kind != "user"
                && let Some(from) = &m.sender
            {
                queued["from"] = json!(from);
            }
            if m.dispatching {
                queued["sending"] = json!(true);
            }
            queued
        })
        .collect();
    fields.insert("queued".into(), Value::Array(queued));
    fields.insert("queue_held".into(), json!(session.queue.held));
    fields.insert("queues".into(), json!(up.queues_on(host)));
    fields.insert("steers".into(), json!(steers));

    let mut out = Vec::new();
    if snapshot {
        sub.stale = false;
        let mut message = fields.clone();
        message.insert("type".into(), json!("snapshot"));
        message.insert("id".into(), json!(id));
        message.insert("seq".into(), json!(sub.seq));
        let turns: Vec<Value> = view.turns.iter().map(views::turn_json).collect();
        message.insert("turns".into(), Value::Array(turns));
        out.push(Value::Object(message));
    } else {
        let old: &[TurnView] = sent.view.as_ref().map_or(&[], |v| v.turns.as_slice());
        let mut delta = views::diff_turns(old, &view.turns);
        for (key, value) in &fields {
            if sent.fields.get(key) != Some(value) {
                delta.insert(key.clone(), value.clone());
            }
        }
        if !delta.is_empty() {
            sub.seq += 1;
            delta.insert("type".into(), json!("delta"));
            delta.insert("id".into(), json!(id));
            delta.insert("seq".into(), json!(sub.seq));
            out.push(Value::Object(delta));
        }
    }
    if let Some(req) = settled {
        let has_older = view.has_older;
        out.push(proto::result_ok(
            req.as_deref(),
            json!({ "has_older": has_older }),
        ));
    }
    sent.fields = fields;
    sent.view = Some(view);
    out
}
