//! Finish notices: a port of Paseo 0.19.1's `finish-subscriptions`
//! (`packages/server/src/server/agent/finish-subscriptions/` at v0.19.1:
//! `index.ts`, `internal/following.ts`, `internal/observation*.ts`,
//! `internal/report-tracker.ts`, `internal/json-store.ts`), as directly as
//! Rust allows. The rule itself is [`burrow_protocol::notices`].
//!
//! An agent that prompts or creates another through its tools with
//! `notifyOnFinish` (the caller) registers a subscription to the other (the
//! child), kept in `<home>/finish-subscriptions.json`. A prompt's is
//! pending until its message is dispatched (the child's CLI took it up),
//! and then replaces the pair's earlier subscriptions; one whose message is
//! rejected or withdrawn goes, and leaves them. Subscriptions of one caller
//! and child (Paseo's `key`) share one watch, which follows the child's
//! happenings in order from the moment it is accepted
//! ([`crate::agents::observe::Follow`]): a permission request is told as it
//! is asked; an error, a close or a cancel as it happens; a turn's end as
//! `finished` with the reply, at once, naming the work still pending, and
//! the watch follows the child until it settles, or 24 hours pass. A turn
//! the child reported itself (it messaged its caller and started no tool
//! since, #11583) is not told. A prompt its child was archived or deleted
//! before getting is told as such, on its own, whatever else of the pair is
//! watched (#13284). A turn that ends while a newer prompt of the
//! pair waits to be dispatched is decided only once that prompt is: if it
//! is dispatched, its watch tells what comes next instead.
//!
//! A notice is a message to the caller (`steer`, never unarchiving), named
//! `<subscription>:final` or `<subscription>:permission:<request>` (one
//! that leaves the watch following gets a fresh id), so one sent again is a
//! duplicate. The watch waits for each notice to be dispatched to its
//! caller, and tries one that fails again; the subscription is removed once
//! its last notice is. A caller that is gone or archived, or a child created
//! by a caller that has since been detached from it, is told nothing.
//!
//! A child on another host is followed by the Reef that routed the prompt,
//! which sends its notices here ([`routed`]); the caller's subscription to
//! it is kept here as work its caller still waits on, as Paseo counts a
//! remote delegation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use burrow_protocol::directory::{AgentSnapshot, AgentStatus};
use burrow_protocol::notices::{self, Body, Closure, Decision, Notice, Reason, Seen, Work};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use tracing::warn;

use crate::agents::observe::{self, CancelCause, Follow, Happened, PromptAt, Retire, TurnOutcome};
use crate::agents::{self, PARENT_AGENT_LABEL};
use crate::clock;
use crate::daemon::Daemon;

/// The label naming a created agent's parent's host (Paseo's
/// `getParentAddressFromLabels`).
const PARENT_SERVER_LABEL: &str = "paseo.parent-server-id";

/// One subscription, as Paseo's JSON store keeps it (`FinishSubscription`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub id: String,
    pub caller_agent_id: String,
    pub child_agent_id: String,
    /// The child's host, when not this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    /// A creation's: it stops reporting once the child is detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_parent_ownership: Option<bool>,
    /// Set once the child ended a turn with work pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub following_since: Option<String>,
    /// The prompt whose dispatch accepts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// The child was archived or deleted before it got that prompt: the
    /// caller is still to be told so, after a restart too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undelivered_reason: Option<Closure>,
}

/// A saved subscription of any of Burrow's forms: 0.2's (with a `turnId`,
/// read as one that observes the child as a whole, as Paseo's do) and
/// 0.3.0-M6's watches (one subscription for each prompt it waited on).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedRecord {
    id: String,
    caller_agent_id: String,
    child_agent_id: String,
    #[serde(default)]
    server_id: Option<String>,
    #[serde(default)]
    require_parent_ownership: Option<bool>,
    #[serde(default)]
    following_since: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    undelivered_reason: Option<Closure>,
    #[serde(default)]
    messages: Vec<String>,
}

impl SavedRecord {
    /// Paseo's records: an M6 watch that waited on several prompts is one
    /// for each, so withdrawing one leaves the others (Codex's M6b review
    /// 26); they share its key, so they are one watch again.
    fn records(self) -> Vec<Record> {
        let record = |id: String, message_id: Option<String>| Record {
            id,
            caller_agent_id: self.caller_agent_id.clone(),
            child_agent_id: self.child_agent_id.clone(),
            server_id: self.server_id.clone(),
            require_parent_ownership: self.require_parent_ownership,
            following_since: self.following_since.clone(),
            message_id,
            undelivered_reason: self.undelivered_reason,
        };
        if self.message_id.is_some() || self.messages.len() <= 1 {
            let message_id = (self.message_id.clone()).or(self.messages.first().cloned());
            return vec![record(self.id.clone(), message_id)];
        }
        (self.messages.iter().enumerate())
            .map(|(n, message)| {
                let id = match n {
                    0 => self.id.clone(),
                    n => format!("{}-{n}", self.id),
                };
                record(id, Some(message.clone()))
            })
            .collect()
    }
}

/// Caller, child, and the child's host when not this one (Paseo's `key`).
type Key = (String, String, Option<String>);

fn key_of(record: &Record) -> Key {
    (
        record.caller_agent_id.clone(),
        record.child_agent_id.clone(),
        record.server_id.clone(),
    )
}

/// The file the subscriptions are kept in, written whole, atomically.
struct Store {
    path: Option<PathBuf>,
}

impl Store {
    /// What the file holds. A file that cannot be read or parsed is not an
    /// empty list: it is kept aside, and said so.
    fn load(&self) -> Vec<Record> {
        let Some(path) = &self.path else {
            return Vec::new();
        };
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(err) => {
                warn!(%err, path = %path.display(), "finish subscriptions unreadable; kept aside");
                self.set_aside(path);
                return Vec::new();
            }
        };
        match serde_json::from_str::<Vec<SavedRecord>>(&text) {
            Ok(saved) => saved.into_iter().flat_map(SavedRecord::records).collect(),
            Err(err) => {
                warn!(%err, path = %path.display(), "finish subscriptions unparsable; kept aside");
                self.set_aside(path);
                Vec::new()
            }
        }
    }

    fn set_aside(&self, path: &Path) {
        let aside = path.with_extension(format!("json.unreadable-{}", clock::now_ms()));
        if let Err(err) = std::fs::rename(path, &aside) {
            warn!(%err, "could not keep the finish subscriptions aside");
        }
    }

    /// Writes `records` whole: to a file beside it, synced, then over it,
    /// its directory synced, so what is saved stays after a power loss
    /// (Codex's M6c review 26).
    fn write(&self, records: &[Record]) -> Result<(), String> {
        use std::io::Write;
        let Some(path) = &self.path else {
            return Ok(());
        };
        let text = serde_json::to_string_pretty(records).map_err(|err| err.to_string())? + "\n";
        let temporary = path.with_extension("json.tmp");
        let written = (|| {
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temporary, path)?;
            crate::persist::sync_dir(path)
        })();
        written.map_err(|err| format!("could not save finish subscriptions: {err}"))
    }
}

/// A watch: the subscriptions of one key it follows the child for.
struct Watch {
    serial: u64,
    key: Key,
    records: Vec<Record>,
    /// Its prompt is not dispatched yet.
    pending: bool,
    /// The watches of its key it replaces once accepted.
    predecessors: Vec<u64>,
    /// The child is on another host: the Reef follows it.
    remote: bool,
    /// Where in the child's log it was accepted: what it observes from
    /// (Paseo opens the observation as it decides; Codex's M6b review 6,
    /// Gemini's 7). None: from when it starts observing.
    from: Option<u64>,
}

impl Watch {
    /// Its prompt never got to the child: it only tells that, and nothing
    /// of the pair's takes its place.
    fn undelivered(&self) -> bool {
        (self.records.iter()).any(|r| r.undelivered_reason.is_some())
    }
}

#[derive(Default)]
struct State {
    records: Vec<Record>,
    watches: Vec<Watch>,
    next: u64,
    /// The routes whose remote subscriptions ended here, by a newer one of
    /// the pair or by their notice, newest last: a late notice of one of
    /// them ends nothing more ([`end_remote`]). Since this start only.
    ended_routes: std::collections::VecDeque<String>,
}

/// How many ended routes a daemon remembers.
const REMEMBERED_ROUTES: usize = 1024;

impl State {
    /// The remote watch `serial`'s routes ended.
    fn routes_ended(&mut self, serial: u64) {
        let Some(watch) = self.watch(serial).filter(|w| w.remote) else {
            return;
        };
        let routes: Vec<String> = (watch.records.iter())
            .filter_map(|r| r.message_id.clone())
            .collect();
        for route in routes {
            if self.ended_routes.len() >= REMEMBERED_ROUTES {
                self.ended_routes.pop_front();
            }
            self.ended_routes.push_back(route);
        }
    }

    fn watch(&self, serial: u64) -> Option<&Watch> {
        self.watches.iter().find(|w| w.serial == serial)
    }

    fn watch_mut(&mut self, serial: u64) -> Option<&mut Watch> {
        self.watches.iter_mut().find(|w| w.serial == serial)
    }
}

/// The finish subscriptions of this daemon.
pub struct Finish {
    store: Store,
    state: Mutex<State>,
    /// Moves when a watch is decided or ends: every other looks again, as it
    /// may be what its child waited on.
    changed: watch::Sender<u64>,
    /// The routed notices being told, by caller and notice id: the request
    /// of the Reef's that waits for each (a number), and the last number
    /// given ([`routed`]).
    routing: Mutex<(u64, Routing)>,
}

/// By caller and notice id, the number of the request that waits for it.
type Routing = std::collections::HashMap<(String, String), u64>;

impl Finish {
    /// The subscriptions a stop left, from `<home>/finish-subscriptions.json`;
    /// an older form is written back in Paseo's, once.
    pub fn open(home: Option<&Path>) -> Self {
        let store = Store {
            path: home.map(|home| home.join("finish-subscriptions.json")),
        };
        let records = store.load();
        if !records.is_empty()
            && let Err(err) = store.write(&records)
        {
            warn!(%err, "could not write the finish subscriptions back");
        }
        Self {
            store,
            state: Mutex::new(State {
                records,
                ..State::default()
            }),
            changed: watch::channel(0).0,
            routing: Mutex::new((0, std::collections::HashMap::new())),
        }
    }

    /// A request of the Reef's to tell `caller` the notice `id`: it waits
    /// for it now, and one before it stops waiting. Its number.
    fn routing(&self, caller: &str, id: &str) -> u64 {
        let mine = {
            let mut routing = self.routing.lock().unwrap_or_else(|p| p.into_inner());
            routing.0 += 1;
            let mine = routing.0;
            routing.1.insert((caller.to_string(), id.to_string()), mine);
            mine
        };
        self.bump();
        mine
    }

    /// The number of the request that waits for `caller`'s notice `id`.
    fn routing_now(&self, caller: &str, id: &str) -> Option<u64> {
        let routing = self.routing.lock().unwrap_or_else(|p| p.into_inner());
        let key = (caller.to_string(), id.to_string());
        routing.1.get(&key).copied()
    }

    /// Whether the subscription for the Reef's `route` ended here, replaced
    /// by a newer route of its pair or told of its end.
    fn route_ended(&self, route: &str) -> bool {
        self.lock().ended_routes.iter().any(|ended| ended == route)
    }

    /// The request `mine` is answered: nothing waits for the notice now.
    fn routed_done(&self, caller: &str, id: &str, mine: u64) {
        let mut routing = self.routing.lock().unwrap_or_else(|p| p.into_inner());
        let key = (caller.to_string(), id.to_string());
        if routing.1.get(&key) == Some(&mine) {
            routing.1.remove(&key);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    /// The subscriptions, as saved.
    pub fn records(&self) -> Vec<Record> {
        self.lock().records.clone()
    }

    /// Removes the subscriptions `ids`: from the file first, then from
    /// memory, as Paseo's store commits before its records change
    /// (`json-store.ts`; Codex's M6b review 18). An error leaves both.
    fn remove(&self, state: &mut State, ids: &[String]) -> Result<(), String> {
        if !(state.records.iter()).any(|r| ids.contains(&r.id)) {
            return Ok(());
        }
        let kept: Vec<Record> = (state.records.iter())
            .filter(|r| !ids.contains(&r.id))
            .cloned()
            .collect();
        self.store.write(&kept)?;
        state.records = kept;
        Ok(())
    }

    /// [`remove`](Self::remove), where Paseo logs a failure and goes on.
    fn remove_or_log(&self, state: &mut State, ids: &[String]) {
        if let Err(err) = self.remove(state, ids) {
            warn!(%err, "a finish subscription is still saved");
        }
    }

    /// The ids of the watch `serial`'s subscriptions.
    fn ids(state: &State, serial: u64) -> Vec<String> {
        (state.watch(serial).into_iter())
            .flat_map(|w| w.records.iter().map(|r| r.id.clone()))
            .collect()
    }

    /// Stops the watch `serial`: it goes, its task ends.
    fn stop(&self, daemon: &Daemon, state: &mut State, serial: u64) {
        if let Some(watch) = state.watch(serial) {
            daemon.waiting.changed(&watch.key.0);
        }
        state.watches.retain(|w| w.serial != serial);
    }
}

/// A subscription registered, until its prompt's fate decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registration(u64);

/// Registers a subscription of `caller` to `child` (on `server`, when not
/// this host), for the prompt `message_id` when there is one: saved before
/// anything is sent. `pending`: it waits for its prompt's dispatch
/// ([`Registration::accept`]); otherwise it is accepted at once. An error
/// says it could not be saved.
pub fn register(
    daemon: &Arc<Daemon>,
    (caller, child, server): (&str, &str, Option<&str>),
    message_id: Option<&str>,
    require_parent_ownership: bool,
    pending: bool,
) -> Result<Registration, String> {
    let finish = &daemon.finish;
    let server = server.filter(|s| !s.is_empty() && *s != daemon.config.server_id);
    let record = Record {
        id: uuid::Uuid::new_v4().to_string(),
        caller_agent_id: caller.to_string(),
        child_agent_id: child.to_string(),
        server_id: server.map(str::to_string),
        require_parent_ownership: require_parent_ownership.then_some(true),
        following_since: None,
        message_id: message_id.map(str::to_string),
        undelivered_reason: None,
    };
    let registration = {
        let mut state = finish.lock();
        let mut records = state.records.clone();
        records.push(record.clone());
        finish.store.write(&records)?;
        state.records = records;
        attach_pending(daemon, &mut state, record)
    };
    if !pending {
        registration.accept(daemon);
    }
    Ok(registration)
}

/// Registers `caller`'s subscription to the agent a Reef is about to route
/// the prompt `route` to: pending, and saved before the prompt goes, as
/// Paseo registers a remote send's before it sends (`paseo-tools.ts:
/// 736-750`, `:854-863`), so a notice that comes back before the answer
/// finds it (Codex's M6b review 5, Gemini's 6). Which agent, on which host,
/// is known once the Reef answers ([`Registration::accept_remote`]).
pub fn register_remote(
    daemon: &Arc<Daemon>,
    caller: &str,
    route: &str,
) -> Result<Registration, String> {
    let unanswered = (caller, "", Some(UNANSWERED));
    register(daemon, unanswered, Some(route), false, true)
}

/// The host of a remote subscription whose Reef has not answered yet.
const UNANSWERED: &str = "-";

/// A watch for `record` that replaces its key's earlier ones once accepted
/// (`attachPending`, `index.ts:199-221`).
fn attach_pending(daemon: &Arc<Daemon>, state: &mut State, record: Record) -> Registration {
    let key = key_of(&record);
    let predecessors = (state.watches.iter())
        .filter(|w| w.key == key)
        .map(|w| w.serial)
        .collect();
    let serial = attach(daemon, state, vec![record], true);
    if let Some(watch) = state.watch_mut(serial) {
        watch.predecessors = predecessors;
    }
    Registration(serial)
}

/// A watch for `records` (one key), its task started (`attach`,
/// `index.ts:151-174`). A child on another host has no task here.
fn attach(daemon: &Arc<Daemon>, state: &mut State, records: Vec<Record>, pending: bool) -> u64 {
    state.next += 1;
    let serial = state.next;
    let key = key_of(&records[0]);
    let remote = key.2.is_some();
    daemon.waiting.changed(&key.0);
    state.watches.push(Watch {
        serial,
        key,
        records,
        pending,
        predecessors: Vec::new(),
        remote,
        from: None,
    });
    if !remote {
        tokio::spawn(run(daemon.clone(), serial));
    }
    serial
}

impl Registration {
    /// The prompt was dispatched: the watch replaces its key's earlier ones,
    /// and observes the child from now.
    pub fn accept(&self, daemon: &Daemon) {
        self.accept_from(daemon, None);
    }

    /// [`accept`](Self::accept), the child's log at `from` when the CLI
    /// took the prompt up (none: now).
    fn accept_from(&self, daemon: &Daemon, from: Option<u64>) {
        let finish = &daemon.finish;
        let Some((child, remote)) =
            (finish.lock().watch(self.0)).map(|w| (w.key.1.clone(), w.remote))
        else {
            return;
        };
        // Read before the state is taken: it is a leaf of the lock order.
        let from = from.or_else(|| (!remote).then(|| observe::head(daemon, &child)));
        let mut state = finish.lock();
        let Some(watch) = state.watch_mut(self.0) else {
            return;
        };
        if !watch.pending {
            return;
        }
        watch.pending = false;
        watch.from = from;
        let predecessors = std::mem::take(&mut watch.predecessors);
        for serial in predecessors {
            if state.watch(serial).is_some_and(Watch::undelivered) {
                continue;
            }
            let ids = Finish::ids(&state, serial);
            state.routes_ended(serial);
            finish.stop(daemon, &mut state, serial);
            finish.remove_or_log(&mut state, &ids);
        }
        drop(state);
        finish.bump();
    }

    /// The Reef routed the prompt to `child` on `server`. `followed`: the
    /// Reef follows the route (it says so; one from before says nothing,
    /// and does). The Reef keeps one route a pair: the one it took last
    /// retired the others, so the order its answers come in is the order
    /// that counts, not the order of the prompts here (Codex's M7b review 9,
    /// Gemini's 3).
    ///
    /// - Not followed (a route of the pair kept after it retired it): the
    ///   subscription ends now, or nothing would end it.
    /// - Followed: the subscription [`register_remote`] saved is that
    ///   agent's now, and every other accepted subscription of the pair
    ///   ends, its route retired. One a notice ended already stays ended,
    ///   and the others go all the same (Gemini's M6c review 4). Saved
    ///   before it is accepted, all in one step; a write that fails is
    ///   tried again in the background (Codex's M6c review 20).
    pub fn accept_remote(
        &self,
        daemon: &Arc<Daemon>,
        caller: &str,
        child: &str,
        server: &str,
        followed: bool,
    ) {
        let finish = &daemon.finish;
        let host = Some(server.to_string());
        let key: Key = (caller.to_string(), child.to_string(), host);
        let mut state = finish.lock();
        let end = |state: &mut State, serial: u64| {
            let ids = Finish::ids(state, serial);
            state.routes_ended(serial);
            finish.stop(daemon, state, serial);
            finish.remove_or_log(state, &ids);
        };
        if !followed {
            end(&mut state, self.0);
            drop(state);
            finish.bump();
            return;
        }
        let others: Vec<u64> = (state.watches.iter())
            .filter(|w| w.serial != self.0 && w.key == key && !w.pending)
            .map(|w| w.serial)
            .collect();
        let Some(watch) = state.watch_mut(self.0) else {
            // Ended by its notice already.
            for serial in others {
                end(&mut state, serial);
            }
            drop(state);
            finish.bump();
            return;
        };
        if !watch.pending {
            return;
        }
        watch.key = key;
        for record in &mut watch.records {
            record.child_agent_id = child.to_string();
            record.server_id = Some(server.to_string());
        }
        let ids = Finish::ids(&state, self.0);
        let mut records = state.records.clone();
        for record in records.iter_mut().filter(|r| ids.contains(&r.id)) {
            record.child_agent_id = child.to_string();
            record.server_id = Some(server.to_string());
        }
        let saved = finish.store.write(&records);
        if saved.is_ok() {
            state.records = records;
        }
        // Accepted in the same step its pair's others end, so two answers
        // at once never both stand (Codex's M7b review 9).
        if let Some(watch) = state.watch_mut(self.0) {
            watch.pending = false;
            watch.from = None;
        }
        for serial in others {
            end(&mut state, serial);
        }
        drop(state);
        finish.bump();
        // Routes still unanswered share one key, so its agent counted once.
        daemon.waiting.changed(caller);
        if let Err(err) = saved {
            warn!(%err, "a remote subscription's agent is not saved; trying again");
            let (daemon, serial) = (daemon.clone(), self.0);
            tokio::spawn(async move {
                let mut attempt = 0;
                while let Err(err) = resave(&daemon, serial) {
                    warn!(%err, "a remote subscription's agent is still not saved");
                    tokio::time::sleep(retry_delay(attempt)).await;
                    attempt += 1;
                }
            });
        }
    }

    /// The prompt was not dispatched (refused, withdrawn, or it failed):
    /// the watch goes, and its key's earlier ones stay. It goes from the
    /// file first, and only then from memory; a write that fails is tried
    /// again until it is saved (Codex's M6c review 19).
    pub fn reject(&self, daemon: &Arc<Daemon>) {
        let Err(error) = reject_now(daemon, self.0) else {
            return;
        };
        warn!(%error, "a rejected subscription is still saved; trying again");
        let (daemon, serial) = (daemon.clone(), self.0);
        tokio::spawn(async move {
            let mut attempt = 0;
            loop {
                tokio::time::sleep(retry_delay(attempt)).await;
                match reject_now(&daemon, serial) {
                    Ok(()) => return,
                    Err(error) => warn!(%error, "a rejected subscription is still saved"),
                }
                attempt += 1;
            }
        });
    }

    /// Accepts the subscription once `child`'s CLI takes up the prompt
    /// `message_id` (the turn it is in began, or the steer joined), from
    /// where the child's log was then; rejects it when the prompt gets no
    /// turn, or the child is gone: Paseo's `onDispatch` and the
    /// `dispatched` receipt's rejection (`paseo-tools.ts:2134-2156`).
    pub fn accept_on_dispatch(self, daemon: &Arc<Daemon>, child: &str, message_id: &str) {
        let (daemon, child, message_id) =
            (daemon.clone(), child.to_string(), message_id.to_string());
        // Taken now: a child deleted before the task runs would give it a
        // new cell, which knows of no prompt.
        let mut follow = Follow::from_now(&daemon, &child);
        tokio::spawn(async move {
            // For tests: the prompt was sent, and nobody looked at it yet.
            daemon.pause("prompt-watch");
            let mut changed = daemon.finish.changed.subscribe();
            loop {
                if daemon.finish.lock().watch(self.0).is_none() {
                    return;
                }
                // By the cell it began with: a child deleted since keeps
                // what became of the prompt (Codex's M6b review 12).
                match follow.prompt_at(&daemon, &child, &message_id) {
                    PromptAt::Bound {
                        taken: Some(at), ..
                    } => return self.accept_from(&daemon, Some(at)),
                    // Its row in the timeline: taken up, when is not known
                    // (Gemini's M6c review 1). Or it went to a session let
                    // go of before its CLI said anything (deleted, closed or
                    // archived): dispatched, as Paseo's receipt says, and
                    // the watch reads the child as that left it (Gemini's
                    // M6c review 2).
                    PromptAt::Recorded | PromptAt::Bound { lost: true, .. } => {
                        return self.accept(&daemon);
                    }
                    PromptAt::Ended { .. } => return self.reject(&daemon),
                    PromptAt::Cleared(closure) => {
                        // For tests: only whoever cleared it has said so yet.
                        daemon.pause("prompt-cleared");
                        follow.queue_saved().await;
                        return undelivered(&daemon, self.0, &message_id, closure);
                    }
                    // Deleted before this looked, and what became of the
                    // prompt with it: the watch tells the child is gone.
                    PromptAt::Unknown if observe::snapshot(&daemon, &child).is_none() => {
                        return self.accept(&daemon);
                    }
                    PromptAt::Bound { .. } | PromptAt::Waiting | PromptAt::Unknown => {}
                }
                tokio::select! {
                    _ = follow.changed() => {}
                    _ = changed.changed() => {}
                }
            }
        });
    }
}

/// [`Registration::reject`], once: an error leaves the watch as it was.
fn reject_now(daemon: &Daemon, serial: u64) -> Result<(), String> {
    let finish = &daemon.finish;
    let mut state = finish.lock();
    if state.watch(serial).is_none_or(Watch::undelivered) {
        return Ok(());
    }
    let ids = Finish::ids(&state, serial);
    finish.remove(&mut state, &ids)?;
    finish.stop(daemon, &mut state, serial);
    drop(state);
    finish.bump();
    Ok(())
}

/// Saves the watch `serial`'s subscriptions as it has them; one ended
/// meanwhile went with its subscriptions. What no watch has any more (one
/// stopped whose removal failed to save) is not written back (Gemini's M7
/// review 13).
fn resave(daemon: &Daemon, serial: u64) -> Result<(), String> {
    let finish = &daemon.finish;
    let mut state = finish.lock();
    let Some(watch) = state.watch(serial) else {
        return Ok(());
    };
    let mine = watch.records.clone();
    let watched = |record: &Record| {
        (state.watches.iter()).any(|w| w.records.iter().any(|r| r.id == record.id))
    };
    let kept = state.records.iter().filter(|r| watched(r));
    let mut records: Vec<Record> = kept.cloned().collect();
    for record in &mut records {
        if let Some(now) = mine.iter().find(|r| r.id == record.id) {
            *record = now.clone();
        }
    }
    finish.store.write(&records)?;
    state.records = records;
    Ok(())
}

/// The message `message_id` was withdrawn from its recipient's queue: the
/// subscriptions waiting on it go, from the file first, before the
/// withdrawal is answered; a watch left with none stops (Paseo's `withdraw`, `index.ts:549-564`, awaited
/// by the withdrawal, `delivery.ts:1438`; Codex's M6b review 16, Gemini's
/// 12).
pub fn withdrawn(daemon: &Daemon, message_id: &str) -> Result<(), String> {
    let finish = &daemon.finish;
    let mut state = finish.lock();
    let ids: Vec<String> = (state.records.iter())
        .filter(|r| r.message_id.as_deref() == Some(message_id))
        .map(|r| r.id.clone())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    finish.remove(&mut state, &ids)?;
    let mut emptied = Vec::new();
    for watch in &mut state.watches {
        let before = watch.records.len();
        watch.records.retain(|r| !ids.contains(&r.id));
        if watch.records.len() != before && watch.records.is_empty() {
            emptied.push(watch.serial);
        }
    }
    for serial in emptied {
        finish.stop(daemon, &mut state, serial);
    }
    drop(state);
    finish.bump();
    Ok(())
}

/// [`withdrawn`], tried again in the background until it is saved.
pub fn withdrawn_later(daemon: &Arc<Daemon>, message_id: &str) {
    let (daemon, message_id) = (daemon.clone(), message_id.to_string());
    tokio::spawn(async move {
        let mut attempt = 0;
        loop {
            tokio::time::sleep(retry_delay(attempt)).await;
            match withdrawn(&daemon, &message_id) {
                Ok(()) => return,
                Err(error) => warn!(%error, "a withdrawn message's subscription is still saved"),
            }
            attempt += 1;
        }
    });
}

/// An agent was archived or deleted with the prompts `message_ids` in its
/// queue: the subscriptions waiting on them tell their callers so
/// (`recipientClosed`, `index.ts:676-722` at v0.21.4). Called once the queue
/// is saved without them, or a start could still send one told as lost;
/// saved before the archive or the delete is answered.
pub fn recipient_closed(daemon: &Daemon, message_ids: &[String], closure: Closure) {
    let of = |record: &Record| (record.message_id.clone()).filter(|id| message_ids.contains(id));
    let waiting: Vec<(u64, String)> = (daemon.finish.lock().watches.iter())
        .filter(|w| !w.remote)
        .filter_map(|w| Some((w.serial, w.records.iter().find_map(of)?)))
        .collect();
    for (serial, message_id) in waiting {
        undelivered(daemon, serial, &message_id, closure);
    }
}

/// The prompt `message_id` of the pending watch `serial` never got to its
/// child: the watch is to tell that. It does even when that cannot be
/// saved; only a restart before then would lose it.
fn undelivered(daemon: &Daemon, serial: u64, message_id: &str, closure: Closure) {
    let finish = &daemon.finish;
    let mut state = finish.lock();
    let Some(watch) = state.watch_mut(serial).filter(|w| w.pending) else {
        return;
    };
    watch.pending = false;
    for record in &mut watch.records {
        record.undelivered_reason = Some(closure);
        // A creation's names none.
        (record.message_id).get_or_insert_with(|| message_id.to_string());
    }
    let mine = watch.records.clone();
    for record in &mut state.records {
        if let Some(now) = mine.iter().find(|r| r.id == record.id) {
            *record = now.clone();
        }
    }
    if let Err(error) = finish.store.write(&state.records) {
        warn!(message_id, %error, "an undelivered prompt's subscription is not saved; telling it anyway");
    }
    drop(state);
    finish.bump();
}

/// Whether `agent` waits on a subscription of its own, being registered,
/// observed or told: its CLI is kept through an idle release, to hear it
/// (`hasPendingForCaller`, `index.ts:514-516`, `bootstrap.ts:1641-1646`;
/// Codex's M6b review 29).
pub fn protects(daemon: &Daemon, agent: &str) -> bool {
    (daemon.finish.lock().watches.iter()).any(|w| w.key.0 == agent)
}

/// How many agents, on any host, `agent` is to be told of (`awaitedCount`,
/// `index.ts:149-157` at v0.21.4).
pub fn awaited(daemon: &Daemon, agent: &str) -> usize {
    (daemon.finish.lock().watches.iter())
        .filter(|w| w.key.0 == agent)
        .map(|w| &w.key)
        .collect::<HashSet<_>>()
        .len()
}

/// The child messaged its caller itself, the message saved: kept among the
/// child's happenings, where the caller's watches read it in order with the
/// rest (`onEnqueued`, `index.ts:126-142`; Codex's M6b review 11, Gemini's
/// 8).
pub fn reported(daemon: &Daemon, caller: &str, child: &str) {
    observe::reported(daemon, child, caller);
}

/// At start: the subscriptions a stop left (`start` and `restore`,
/// `index.ts:222-239`, `:517-528`). A prompt's that still waits in its
/// child's queue waits for its dispatch again; the rest of a key are one
/// accepted watch.
pub fn resume(daemon: &Arc<Daemon>) {
    let finish = &daemon.finish;
    let mut groups: Vec<(Key, Vec<Record>)> = Vec::new();
    let saved = finish.records();
    let records: Vec<Record> = (saved.iter())
        .map(|record| clear_at_start(daemon, record.clone()))
        .collect();
    if records != saved {
        // The child may be running again by the next start, and a look then
        // would not find this out.
        let mut state = finish.lock();
        if let Err(error) = finish.store.write(&records) {
            warn!(%error, "what a stop cleared is not saved as such");
        }
        state.records = records.clone();
    }
    for record in records {
        let key = key_of(&record);
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, records)) => records.push(record),
            None => groups.push((key, vec![record])),
        }
    }
    for (key, records) in groups {
        // A remote child's watch has no task here to find its caller gone
        // (`suppressed`, `index.ts:273-277`): it ends now.
        // One whose Reef never answered names no agent to wait on: Paseo
        // knows its remote child before it sends, a Burrow learns it from
        // the Reef's answer, which a stop lost.
        let unanswered = key.2.as_deref() == Some(UNANSWERED);
        if unanswered || (key.2.is_some() && !active(daemon, &key.0)) {
            let ids: Vec<String> = records.iter().map(|r| r.id.clone()).collect();
            finish.remove_or_log(&mut finish.lock(), &ids);
            continue;
        }
        let (cleared, records): (Vec<Record>, Vec<Record>) =
            (records.into_iter()).partition(|r| r.undelivered_reason.is_some());
        let (queued, accepted): (Vec<Record>, Vec<Record>) = records.into_iter().partition(|r| {
            r.server_id.is_none()
                && r.message_id.as_deref().is_some_and(|m| {
                    observe::prompt_at(daemon, &r.child_agent_id, m) == PromptAt::Waiting
                })
        });
        let mut state = finish.lock();
        for record in cleared {
            attach(daemon, &mut state, vec![record], false);
        }
        if !accepted.is_empty() {
            attach(daemon, &mut state, accepted, false);
        }
        let queued: Vec<_> = (queued.into_iter())
            .map(|record| {
                let (child, message) = (record.child_agent_id.clone(), record.message_id.clone());
                (attach_pending(daemon, &mut state, record), child, message)
            })
            .collect();
        // Let go of first: following a child takes the agents' registry.
        drop(state);
        for (registration, child, message) in queued {
            if let Some(message) = message {
                registration.accept_on_dispatch(daemon, &child, &message);
            }
        }
    }
}

/// `record` as a start finds it: one whose prompt is neither in its archived
/// child's queue nor in its timeline was cleared as Burrow stopped, before
/// that was saved. A deleted child has no timeline left to say whether the
/// prompt ever got there.
fn clear_at_start(daemon: &Daemon, mut record: Record) -> Record {
    let child = &record.child_agent_id;
    let cleared = record.undelivered_reason.is_none()
        && record.server_id.is_none()
        && record.following_since.is_none()
        && daemon.read(|store| store.archived.contains_key(child))
        && (record.message_id.as_deref())
            .is_some_and(|m| observe::prompt_at(daemon, child, m) == PromptAt::Unknown);
    if cleared {
        record.undelivered_reason = Some(Closure::Archived);
    }
    record
}

/// What one look at the child brought.
#[derive(Clone, Debug)]
struct Outcome {
    /// `error` or `permission`; otherwise idle.
    error: bool,
    permission: bool,
    /// The child as it is now; none when it is gone.
    snapshot: Option<AgentSnapshot>,
    /// Its session ended, or it was archived.
    closed: bool,
    /// The turn was cut off (`turn_canceled`).
    canceled: bool,
    last_message: Option<String>,
    /// Its background work changed with no turn ending.
    work_changed: bool,
    /// The child had told its caller itself by then, and done no more.
    reported: bool,
    /// The turn completed with nothing but finish notices in it.
    notice_only: bool,
    /// The permission requests asked.
    requests: Vec<Value>,
}

impl Outcome {
    /// Paseo's `reasonFor` (`index.ts:285-293`).
    fn reason(&self) -> Reason {
        if self.snapshot.is_none() {
            return Reason::IsUnavailable;
        }
        if self.closed {
            return Reason::WasClosed;
        }
        if self.error {
            return Reason::Errored;
        }
        if self.permission {
            return Reason::NeedsPermission;
        }
        if self.canceled {
            return Reason::WasCanceled;
        }
        Reason::Finished
    }

    fn seen(&self) -> Seen {
        Seen {
            reason: self.reason(),
            work_changed: self.work_changed,
            reported: self.reported,
            notice_only: self.notice_only,
        }
    }

    /// The child asking `requests`: its status is `permission`, whatever its
    /// record says of the turn before (Paseo's one `status`, which a
    /// permission outcome sets, `observation-stream.ts:93-99`; Gemini's M6c
    /// review 6). A closed child still reads as closed, as `reasonFor` puts
    /// it first.
    fn asking(
        daemon: &Daemon,
        child: &str,
        snapshot: Option<AgentSnapshot>,
        requests: Vec<Value>,
    ) -> Outcome {
        let mut outcome = Outcome::of(daemon, child, snapshot);
        outcome.error = false;
        outcome.permission = true;
        outcome.requests = requests;
        outcome
    }

    /// The child as `snapshot` says it now: settled or not.
    fn of(daemon: &Daemon, child: &str, snapshot: Option<AgentSnapshot>) -> Outcome {
        let closed = (snapshot.as_ref()).is_some_and(|a| a.status == AgentStatus::Closed);
        let error = (snapshot.as_ref()).is_some_and(|a| a.status == AgentStatus::Error);
        Outcome {
            error,
            permission: false,
            snapshot,
            closed,
            canceled: false,
            last_message: observe::reply_of(daemon, child, None),
            work_changed: false,
            reported: false,
            notice_only: false,
            requests: Vec::new(),
        }
    }
}

/// Paseo's report tracker (`report-tracker.ts:43-99`), for a child on this
/// host.
#[derive(Default)]
struct Tracker {
    reported: bool,
    worked_after_report: bool,
    turn_ended: bool,
    active: HashSet<String>,
}

impl Tracker {
    fn mark_reported(&mut self) {
        self.reported = true;
        self.worked_after_report = false;
    }

    fn turn_started(&mut self) {
        if !self.turn_ended {
            return;
        }
        self.turn_ended = false;
        self.reported = false;
        self.worked_after_report = false;
        self.active.clear();
    }

    fn turn_completed(&mut self) {
        self.turn_ended = true;
    }

    fn tool_call(&mut self, call_id: &str, name: &str, running: bool) {
        if notices::is_send_agent_prompt(name) {
            return;
        }
        if running {
            self.active.insert(call_id.to_string());
            if self.reported {
                self.worked_after_report = true;
            }
        } else if !self.active.remove(call_id) && self.reported {
            self.worked_after_report = true;
        }
    }

    fn is_reported(&self) -> bool {
        self.reported && !self.worked_after_report
    }
}

/// The child's happenings, buffered as Paseo's observation buffer keeps
/// them (`observation-buffer.ts`, `observation-stream.ts`): permission
/// requests first, then one terminal outcome; the initial look once what
/// was queued for the child has gone to it.
struct Observation {
    child: String,
    /// Whose watch it is: the child's report to it counts.
    caller: String,
    follow: Follow,
    tracker: Tracker,
    permissions: Vec<(String, Outcome)>,
    delivered: HashSet<String>,
    terminal: Option<Outcome>,
    /// A turn's end came from the child's happenings: the initial look can
    /// only repeat it.
    ended: bool,
    initial_pending: bool,
}

impl Observation {
    /// Observes `child` for `caller` from `from` in its log (none: now).
    fn open(daemon: &Daemon, (caller, child): (&str, &str), from: Option<u64>) -> Observation {
        Observation {
            child: child.to_string(),
            caller: caller.to_string(),
            follow: Follow::from(daemon, child, from),
            tracker: Tracker::default(),
            permissions: Vec::new(),
            delivered: HashSet::new(),
            terminal: None,
            ended: false,
            initial_pending: true,
        }
    }

    fn push(&mut self, outcome: Outcome) {
        if outcome.permission {
            for request in &outcome.requests {
                let Some(id) = request["id"].as_str() else {
                    continue;
                };
                if !self.delivered.contains(id) {
                    self.permissions.retain(|(known, _)| known != id);
                    let mut one = outcome.clone();
                    one.requests = vec![request.clone()];
                    self.permissions.push((id.to_string(), one));
                }
            }
        } else if !outcome.work_changed
            || self.terminal.is_none()
            || self.terminal.as_ref().is_some_and(|t| t.work_changed)
        {
            if !outcome.work_changed {
                self.ended = true;
            }
            self.terminal = Some(outcome);
        }
    }

    /// Reads what happened to the child since; whether it runs a turn now.
    /// Read together: a turn that ended is seen as its end, never only as a
    /// child that is idle.
    fn read(&mut self, daemon: &Daemon) -> bool {
        let (child, follow) = (&self.child, &mut self.follow);
        let (running, (happened, missed)) = observe::under_run(daemon, child, || {
            let running = observe::snapshot(daemon, child).is_some_and(|a| observe::busy(&a));
            (running, follow.read())
        });
        self.absorb(daemon, happened, missed);
        running
    }

    /// Whether the child runs no turn and nothing about it is left to tell.
    fn quiet(&mut self, daemon: &Daemon) -> bool {
        !self.read(daemon) && self.terminal.is_none() && self.permissions.is_empty()
    }

    fn absorb(&mut self, daemon: &Daemon, happened: Vec<(u64, Happened)>, missed: bool) {
        let mut ended = false;
        for (_, what) in happened {
            ended |= self.happened(daemon, what);
        }
        // Some of it was forgotten unread (a turn of more than the log
        // keeps): the child as it is now, never over an end it did read,
        // and its open requests while it runs (Codex's M6b review 14,
        // Gemini's 13).
        if missed {
            let snapshot = observe::snapshot(daemon, &self.child);
            let asking = (snapshot.as_ref()).map_or(Vec::new(), |a| a.pending_permissions.clone());
            if !asking.is_empty() {
                let outcome = Outcome::asking(daemon, &self.child, snapshot.clone(), asking);
                self.push(outcome);
            }
            if !ended && !snapshot.as_ref().is_some_and(observe::busy) {
                let outcome = self.idle(daemon, snapshot);
                self.push(outcome);
            }
        }
    }

    /// The child as it is, no turn's end having said so.
    fn idle(&mut self, daemon: &Daemon, snapshot: Option<AgentSnapshot>) -> Outcome {
        let mut outcome = Outcome::of(daemon, &self.child, snapshot);
        outcome.reported = self.tracker.is_reported();
        self.tracker.turn_completed();
        outcome
    }

    /// Takes in one happening; whether it was an end the watch tells.
    fn happened(&mut self, daemon: &Daemon, what: Happened) -> bool {
        let child = self.child.clone();
        let now = || observe::snapshot(daemon, &child);
        match what {
            Happened::Reported { caller } => {
                if caller == self.caller {
                    self.tracker.mark_reported();
                }
            }
            Happened::TurnStarted { .. } => self.tracker.turn_started(),
            Happened::ToolCall {
                call_id,
                name,
                running,
            } => self.tracker.tool_call(&call_id, &name, running),
            Happened::PermissionRequested { request } => {
                let outcome = Outcome::asking(daemon, &child, now(), vec![request]);
                self.push(outcome);
            }
            Happened::PermissionResolved { id } => {
                self.delivered.remove(&id);
                self.permissions.retain(|(known, _)| *known != id);
            }
            Happened::BackgroundWork { .. } => {
                // Only an idle child's work settles it, as idle (Paseo's
                // `observeState`, `observation-stream.ts:78-92`; Gemini's
                // M6c review 6): a failed or closed one's end was told.
                let snapshot = now();
                let idle = |a: &AgentSnapshot| a.status == AgentStatus::Idle;
                if snapshot.as_ref().is_some_and(idle) {
                    let mut outcome = Outcome::of(daemon, &child, snapshot);
                    outcome.work_changed = true;
                    outcome.reported = self.tracker.is_reported();
                    self.push(outcome);
                }
            }
            // A turn that another took the place of left the agent running:
            // it has not ended (`isTerminal`; Codex's M6c review 15).
            Happened::TurnEnded { running: true, .. } => return false,
            Happened::TurnEnded {
                outcome,
                upto,
                notice_only,
                ..
            } => {
                let mut ended = Outcome::of(daemon, &child, now());
                // The reply as the turn left it, not one a later turn
                // began since (`assistant-message.ts`; Codex's M6b
                // review 25).
                ended.last_message = observe::reply_of(daemon, &child, Some(upto));
                match outcome {
                    // Burrow stopping: its next start looks again.
                    TurnOutcome::Canceled {
                        cause: CancelCause::Retire(Retire::Shutdown),
                        ..
                    } => return false,
                    // Cut off for a prompt that takes its place: the agent
                    // runs on, and a cancel is an end only for an idle one
                    // (`isTerminal`, `observation-stream.ts:17-23`;
                    // Gemini's M6b review 9).
                    TurnOutcome::Canceled {
                        cause: CancelCause::Replace { .. },
                        ..
                    } => return false,
                    TurnOutcome::Completed { .. } => {
                        ended.error = false;
                        ended.closed = false;
                        ended.reported = self.tracker.is_reported();
                        ended.notice_only = notice_only;
                        self.tracker.turn_completed();
                    }
                    // As the failure left the child, erroring: a close read
                    // later is news of its own (Gemini's M6c review 6).
                    TurnOutcome::Failed { .. } => {
                        ended.error = true;
                        ended.closed = false;
                    }
                    TurnOutcome::Canceled {
                        cause: CancelCause::Retire(Retire::Archive | Retire::Delete | Retire::Close),
                        ..
                    }
                    | TurnOutcome::SessionClosed
                    | TurnOutcome::Undelivered { .. } => ended.closed = true,
                    TurnOutcome::Canceled { .. } => {
                        ended.error = false;
                        ended.closed = false;
                        ended.canceled = true;
                    }
                }
                self.push(ended);
                return true;
            }
            Happened::Closed => {
                let mut closed = Outcome::of(daemon, &child, now());
                closed.closed = true;
                self.push(closed);
                return true;
            }
            Happened::Deleted => {
                let mut gone = Outcome::of(daemon, &child, None);
                gone.last_message = None;
                self.push(gone);
                return true;
            }
        }
        false
    }

    /// The initial look (Paseo's `pushInitial` after `wait`): once what was
    /// queued for the child has gone to it, the child as it is, unless a
    /// turn's end came first. Its record and its happenings are read
    /// together, so a turn that ends meanwhile is seen once, as its end.
    fn initial(&mut self, daemon: &Daemon) {
        if !self.initial_pending || !self.follow.dispatch_settled(daemon, &self.child) {
            return;
        }
        self.initial_pending = false;
        let child = self.child.clone();
        let follow = &mut self.follow;
        let (snapshot, (happened, missed)) = observe::under_run(daemon, &child, || {
            (observe::snapshot(daemon, &child), follow.read())
        });
        self.absorb(daemon, happened, missed);
        let Some(agent) = snapshot.clone() else {
            if !self.ended {
                let gone = Outcome::of(daemon, &self.child, None);
                self.push(gone);
            }
            return;
        };
        if !agent.pending_permissions.is_empty() {
            let asking = agent.pending_permissions.clone();
            self.push(Outcome::asking(daemon, &self.child, snapshot, asking));
            return;
        }
        if self.ended || observe::busy(&agent) {
            return;
        }
        let outcome = self.idle(daemon, snapshot);
        self.push(outcome);
    }

    /// The next outcome buffered, if any: every permission request asked
    /// and not yet told, as one, so each is queued before any is waited on
    /// (Paseo's `deliver` queues a snapshot's requests first,
    /// `index.ts:313-356`; Codex's M6c review 18), else the terminal one.
    fn take(&mut self) -> Option<Outcome> {
        let asked = std::mem::take(&mut self.permissions);
        if let Some((_, latest)) = asked.last() {
            let mut outcome = latest.clone();
            outcome.requests = (asked.iter())
                .flat_map(|(_, one)| one.requests.clone())
                .collect();
            for (id, _) in asked {
                self.delivered.insert(id);
            }
            return Some(outcome);
        }
        self.terminal.take()
    }
}

/// What a watch waits on next.
enum Next {
    Outcome(Box<Outcome>),
    /// The follow limit passed while the child still had work pending.
    FollowLimit,
    /// The prompt never got to the child, which is not looked at: it may be
    /// running again by now, for others.
    Undelivered,
    /// The watch was stopped.
    Stopped,
}

/// A watch until it ends (`run`, `index.ts:393-511`).
async fn run(daemon: Arc<Daemon>, serial: u64) {
    let finish = &daemon.finish;
    let mut changed = finish.changed.subscribe();
    // Until its prompt's dispatch decides it.
    loop {
        match finish.lock().watch(serial).map(|w| w.pending) {
            None => return,
            Some(false) => break,
            Some(true) => {}
        }
        if changed.changed().await.is_err() {
            return;
        }
    }
    let Some((record, since, from)) = (finish.lock().watch(serial)).map(|w| {
        let mut record = w.records[0].clone();
        let all = (w.records.iter()).all(|r| r.require_parent_ownership == Some(true));
        record.require_parent_ownership = all.then_some(true);
        let since = (w.records.iter())
            .filter_map(|r| r.following_since.clone())
            .min();
        (record, since, w.from)
    }) else {
        return;
    };
    let child = record.child_agent_id.clone();
    let pair = (record.caller_agent_id.as_str(), child.as_str());
    let mut observation: Option<Observation> = None;
    let mut following = since;
    let mut latest: Option<Outcome> = None;
    let mut told: HashSet<String> = HashSet::new();
    let mut retries = 0u32;
    // One outcome, and what it means once decided: a retry resumes it.
    let mut current: Option<(Next, Option<Decision>)> = record.undelivered_reason.map(|closure| {
        let told = Decision {
            notice: Some(Notice::plain(closure.reason())),
            follow: false,
            done: true,
        };
        (Next::Undelivered, Some(told))
    });
    loop {
        if finish.lock().watch(serial).is_none() {
            return;
        }
        if !active(&daemon, &record.caller_agent_id) {
            return ended(&daemon, serial).await;
        }
        if current.is_none() {
            let observation = observation.get_or_insert_with(|| {
                // For tests: accepted, and not yet observing.
                daemon.pause("watch-opening");
                Observation::open(&daemon, pair, from)
            });
            let next = next(
                &daemon,
                serial,
                observation,
                following.as_deref(),
                &latest,
                &mut changed,
            )
            .await;
            if matches!(next, Next::Stopped) {
                return;
            }
            current = Some((next, None));
        }
        let Some((next, decision)) = current.as_mut() else {
            continue;
        };
        if decision.is_none() {
            let permission = matches!(next, Next::Outcome(o) if o.permission);
            let pending = (finish.lock().watch(serial)).is_some_and(|w| w.pending);
            if !permission || pending {
                if matches!(next, Next::Outcome(o) if o.work_changed) {
                    // For tests: it may have settled, and that is not decided.
                    daemon.pause("watch-settling");
                }
                if !decisions(&daemon, serial, &mut changed).await {
                    return;
                }
            }
            let outcome = match next {
                Next::Outcome(outcome) => Some(&**outcome),
                _ => None,
            };
            if suppressed(&daemon, &record, outcome) {
                return ended(&daemon, serial).await;
            }
            let decided = match next {
                Next::FollowLimit => notices::at_follow_limit(),
                Next::Outcome(outcome) => {
                    let pending = pending_work(&daemon, &child);
                    // That the child settled is true only if nothing happened
                    // to it since, a turn that failed least of all. Looked for
                    // once its work is read, as in [`next`].
                    if outcome.work_changed
                        && observation.as_mut().is_some_and(|o| !o.quiet(&daemon))
                    {
                        current = None;
                        continue;
                    }
                    latest = Some((**outcome).clone());
                    notices::decide(outcome.seen(), following.is_some(), &pending)
                }
                Next::Undelivered | Next::Stopped => return,
            };
            // Following is saved before it is told, as Paseo's `follow`
            // commits it first: a failure decides again (Codex's M6b
            // review 18).
            if decided.follow && following.is_none() {
                match follow(&daemon, serial) {
                    Ok(since) => following = Some(since),
                    Err(error) => {
                        warn!(caller = record.caller_agent_id, child, %error,
                              "following is not saved; trying again");
                        tokio::time::sleep(retry_delay(retries)).await;
                        retries += 1;
                        continue;
                    }
                }
            }
            *decision = Some(decided);
        }
        let Some(decided) = decision.clone() else {
            continue;
        };
        if let Some(notice) = &decided.notice {
            let result = match next {
                Next::Outcome(outcome) => Some(&**outcome),
                _ => latest.as_ref(),
            };
            let sent = deliver(&daemon, serial, &record, notice, result, &mut told).await;
            if let Err(error) = sent {
                if finish.lock().watch(serial).is_none() {
                    return;
                }
                warn!(caller = record.caller_agent_id, child, %error,
                      "retrying a finish notice");
                tokio::time::sleep(retry_delay(retries)).await;
                retries += 1;
                continue;
            }
        }
        if decided.done {
            return ended(&daemon, serial).await;
        }
        current = None;
        retries = 0;
    }
}

/// Paseo's retry delay: a second, doubling, at most five (`index.ts:240-250`).
fn retry_delay(attempt: u32) -> Duration {
    let ms = 1000u64.saturating_mul(1 << attempt.min(3));
    Duration::from_millis(ms.min(5000))
}

/// Whether `agent` is one of this host's agents, and not archived.
fn active(daemon: &Daemon, agent: &str) -> bool {
    daemon.read(|store| store.agents.get(agent).is_some())
}

/// Waits for the watch's next outcome: the child's, the follow limit, or a
/// followed child having settled with no turn of its own to say so
/// (`following.next`, `following.ts:76-101`). Paseo has whatever may settle
/// one ask its watches to look again (`recheck`); here each looks whenever
/// anything changed, so nothing has to know whom to ask.
async fn next(
    daemon: &Arc<Daemon>,
    serial: u64,
    observation: &mut Observation,
    following: Option<&str>,
    latest: &Option<Outcome>,
    changed: &mut watch::Receiver<u64>,
) -> Next {
    let deadline = following.map(|since| {
        let since = clock::parse_iso_ms(since).unwrap_or_else(clock::now_ms);
        let at = notices::follow_deadline_ms(since, daemon.config.timing.follow_limit);
        let left = (at - clock::now_ms()).max(0);
        tokio::time::Instant::now() + Duration::from_millis(left as u64)
    });
    loop {
        if daemon.finish.lock().watch(serial).is_none() {
            return Next::Stopped;
        }
        // Looked at before its happenings are read: whatever took the last
        // of its work (a turn's end, its CLI's close) is among them then,
        // and comes first.
        let nothing_left =
            following.is_some() && pending_work(daemon, &observation.child).is_empty();
        let running = observation.read(daemon);
        observation.initial(daemon);
        if let Some(outcome) = observation.take() {
            return Next::Outcome(Box::new(outcome));
        }
        // A turn that runs decides it by its end instead, a turn of notices
        // too, which `pending_work` does not count.
        if nothing_left
            && !running
            && let Some(latest) = latest.as_ref().filter(|l| !l.error && !l.permission)
        {
            let mut settled = latest.clone();
            settled.work_changed = true;
            return Next::Outcome(Box::new(settled));
        }
        let far = tokio::time::Instant::now() + Duration::from_secs(24 * 3600);
        tokio::select! {
            _ = observation.follow.changed() => {}
            _ = changed.changed() => {}
            _ = tokio::time::sleep_until(deadline.unwrap_or(far)) => {
                if deadline.is_some() {
                    return Next::FollowLimit;
                }
            }
        }
    }
}

/// Waits until no newer watch of the key waits for its prompt's dispatch;
/// false when this one was stopped meanwhile (`decisions`, `index.ts:264-272`).
async fn decisions(daemon: &Daemon, serial: u64, changed: &mut watch::Receiver<u64>) -> bool {
    loop {
        let pending = {
            let state = daemon.finish.lock();
            let Some(watch) = state.watch(serial) else {
                return false;
            };
            (state.watches.iter()).any(|w| w.serial != serial && w.key == watch.key && w.pending)
        };
        if !pending {
            return true;
        }
        if changed.changed().await.is_err() {
            return false;
        }
    }
}

/// Paseo's `suppressed` (`index.ts:273-284`): a caller that is gone, or a
/// creation's child no longer its caller's.
fn suppressed(daemon: &Daemon, record: &Record, outcome: Option<&Outcome>) -> bool {
    if !active(daemon, &record.caller_agent_id) {
        return true;
    }
    let Some(agent) = outcome.and_then(|o| o.snapshot.as_ref()) else {
        return false;
    };
    if record.require_parent_ownership != Some(true) {
        return false;
    }
    let parent = agent.labels.get(PARENT_AGENT_LABEL);
    let parent_server = (agent.labels.get(PARENT_SERVER_LABEL))
        .cloned()
        .or_else(|| record.server_id.clone())
        .unwrap_or_else(|| daemon.config.server_id.clone());
    parent.map(String::as_str) != Some(record.caller_agent_id.as_str())
        || parent_server != daemon.config.server_id
}

/// Starts following: saved on each of the watch's subscriptions, so a
/// restart keeps following (`follow`, `following.ts:67-72`), in the file
/// first; an error changes nothing.
fn follow(daemon: &Daemon, serial: u64) -> Result<String, String> {
    let since = clock::now_iso();
    let finish = &daemon.finish;
    let mut state = finish.lock();
    let ids = Finish::ids(&state, serial);
    let mut records = state.records.clone();
    for record in &mut records {
        if ids.contains(&record.id) {
            record.following_since = Some(since.clone());
        }
    }
    finish.store.write(&records)?;
    state.records = records;
    if let Some(watch) = state.watch_mut(serial) {
        for record in &mut watch.records {
            record.following_since = Some(since.clone());
        }
    }
    Ok(since)
}

/// Ends the watch: its subscriptions go, from the file first (`end`,
/// `index.ts:442-447`). An error leaves it.
fn end(daemon: &Daemon, serial: u64) -> Result<(), String> {
    let finish = &daemon.finish;
    let mut state = finish.lock();
    let ids = Finish::ids(&state, serial);
    finish.remove(&mut state, &ids)?;
    finish.stop(daemon, &mut state, serial);
    drop(state);
    finish.bump();
    Ok(())
}

/// [`end`], tried again until its subscriptions are gone from the file, as
/// Paseo's watch retries only the commit (`index.ts:483-484`).
async fn ended(daemon: &Daemon, serial: u64) {
    let mut attempt = 0;
    while let Err(error) = end(daemon, serial) {
        warn!(%error, "a finished subscription is still saved; trying again");
        tokio::time::sleep(retry_delay(attempt)).await;
        attempt += 1;
    }
}

/// Everything that will start the child's next turn by itself
/// (`pendingWork`, `index.ts:386-392`).
fn pending_work(daemon: &Daemon, child: &str) -> Vec<Work> {
    let mut work = observe::pending_work(daemon, child);
    if awaits_delegates(daemon, child, &mut HashSet::new()) {
        work.push(Work::DelegatedAgents);
    }
    work
}

/// The children `agent` waits on, by its watches: `(child, remote)`.
fn delegations(daemon: &Daemon, agent: &str) -> Vec<(String, bool)> {
    (daemon.finish.lock().watches.iter())
        .filter(|w| w.key.0 == agent)
        .map(|w| (w.key.1.clone(), w.remote))
        .collect()
}

/// Whether one of the agent's delegations can still bring it a notice
/// (`awaitsDelegates`, `index.ts:372-384`): a remote one always; a local
/// delegate with work of its own, or waiting on none, is about to report;
/// one that only waits on agents in `chain` never will.
fn awaits_delegates(daemon: &Daemon, agent: &str, chain: &mut HashSet<String>) -> bool {
    chain.insert(agent.to_string());
    delegations(daemon, agent).iter().any(|(delegate, remote)| {
        if *remote {
            return true;
        }
        if chain.contains(delegate) {
            return false;
        }
        !observe::pending_work(daemon, delegate).is_empty()
            || delegations(daemon, delegate).is_empty()
            || awaits_delegates(daemon, delegate, chain)
    })
}

/// Sends the notice and waits for each message to be dispatched to the
/// caller (`deliver`, `index.ts:303-356`). One the caller's user withdrew
/// counts as told: sending it again would undo that. An error says it could
/// not be sent, or was not dispatched; the watch tries again.
async fn deliver(
    daemon: &Arc<Daemon>,
    serial: u64,
    record: &Record,
    notice: &Notice,
    result: Option<&Outcome>,
    told: &mut HashSet<String>,
) -> Result<(), String> {
    let (caller, child) = (&record.caller_agent_id, &record.child_agent_id);
    let requests: Vec<Option<Value>> = match notice.reason {
        Reason::NeedsPermission => (result.into_iter())
            .flat_map(|r| r.requests.iter().cloned().map(Some))
            .collect(),
        _ => vec![None],
    };
    told.retain(|id| {
        requests
            .iter()
            .flatten()
            .any(|r| r["id"].as_str() == Some(id))
    });
    // Each is queued, and then each waited on.
    let mut queued: Vec<(String, Option<String>)> = Vec::new();
    let live = || daemon.finish.lock().watch(serial).is_some();
    for request in requests {
        let request_id = (request.as_ref())
            .and_then(|r| r["id"].as_str())
            .map(str::to_string);
        if request_id.as_ref().is_some_and(|id| told.contains(id)) {
            continue;
        }
        let id = match (&request_id, notice.pending_work.is_empty()) {
            (Some(request), _) => format!("{}:permission:{request}", record.id),
            (None, true) => format!("{}:final", record.id),
            // A notice that leaves the watch following repeats: its own.
            (None, false) => uuid::Uuid::new_v4().to_string(),
        };
        let title = (result.and_then(|r| r.snapshot.as_ref()))
            .and_then(|a| a.title.clone())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| child.clone());
        let text = Body {
            child,
            server_id: &daemon.config.server_id,
            host: None,
            title: &title,
            last_message: result.and_then(|r| r.last_message.as_deref()),
            permission: request.as_ref(),
            undelivered: (record.undelivered_reason).and(record.message_id.as_deref()),
        }
        .text(notice);
        let event = notice.reason.event();
        // For tests: the notice is about to be sent (B2).
        daemon.pause("notice-claim");
        let about = NoticeOf {
            child,
            server: None,
            title: &title,
            event,
            text: &text,
        };
        queue(daemon, caller, &about, &id, &live).await?;
        queued.push((id, request_id));
    }
    for (id, request_id) in queued {
        until_acknowledged(daemon, caller, &id, &live).await?;
        // For tests: the notice went to the caller.
        daemon.pause("notice-delivered");
        if let Some(request) = request_id {
            told.insert(request);
        }
    }
    Ok(())
}

/// A notice to send: about `child` (on `server`, when not this host),
/// going by `title`.
struct NoticeOf<'a> {
    child: &'a str,
    server: Option<&'a str>,
    title: &'a str,
    event: &'a str,
    text: &'a str,
}

/// Whether the notice `at` stands as Paseo's dispatch acknowledgment says
/// it: taken up by the caller's CLI, or withdrawn by its user (which counts
/// as told: sending it again would undo that), or not to be. A row in the
/// caller's timeline is taken up, however long ago (Gemini's M6c review 1,
/// Codex's 6); so is one sent to a session let go of since, whose row is in
/// the timeline too.
fn acknowledged(at: &PromptAt) -> Option<Result<(), String>> {
    match at {
        PromptAt::Bound { taken: Some(_), .. }
        | PromptAt::Bound { lost: true, .. }
        | PromptAt::Recorded
        | PromptAt::Ended { error: None } => Some(Ok(())),
        PromptAt::Ended { error: Some(error) } => Some(Err(error.clone())),
        PromptAt::Cleared(_) => Some(Err("the caller is gone".into())),
        PromptAt::Bound { .. } | PromptAt::Waiting | PromptAt::Unknown => None,
    }
}

/// [`queue`], then [`until_acknowledged`].
async fn send(
    daemon: &Arc<Daemon>,
    caller: &str,
    notice: &NoticeOf<'_>,
    id: &str,
    live: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(), String> {
    queue(daemon, caller, notice, id, live).await?;
    until_acknowledged(daemon, caller, id, live).await
}

/// Queues one notice for `caller` under `id`, unless its queue has it
/// already. `live`: whether whoever sends it still wants to, asked before
/// it is queued, as Paseo checks its signal (Codex's M6b review 7), and
/// again as the caller's queue admits it, so a watch stopped in between
/// queues nothing (Codex's M6c review 17). An error: not queued.
async fn queue(
    daemon: &Arc<Daemon>,
    caller: &str,
    notice: &NoticeOf<'_>,
    id: &str,
    live: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(), String> {
    match observe::prompt_at(daemon, caller, id) {
        // Withdrawn by the caller's user: told.
        PromptAt::Ended { error: None } => {}
        PromptAt::Ended { .. } | PromptAt::Cleared(_) | PromptAt::Unknown => {
            if !live() {
                return Err("the watch ended".into());
            }
            // For tests: about to be queued, the watch still standing.
            daemon.pause("notice-admit");
            let about = (notice.child, notice.server, notice.title);
            let (event, text) = (notice.event, notice.text);
            let id = id.to_string();
            agents::send_notice_once(daemon, caller, about, (event, text), id, live).await?;
        }
        PromptAt::Waiting | PromptAt::Bound { .. } | PromptAt::Recorded => {}
    }
    Ok(())
}

/// Waits until the caller's CLI takes the notice `id` up or its user
/// withdraws it (`deliver`'s acknowledgment, `index.ts:344-355`; Codex's
/// M6b review 19). An error: not taken up, the caller is gone, or `live`
/// says nobody wants it any more.
async fn until_acknowledged(
    daemon: &Arc<Daemon>,
    caller: &str,
    id: &str,
    live: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(), String> {
    let mut follow = Follow::from_now(daemon, caller);
    let mut changed = daemon.finish.changed.subscribe();
    loop {
        if let Some(acknowledged) = acknowledged(&observe::prompt_at(daemon, caller, id)) {
            return acknowledged;
        }
        if !live() {
            return Err("the watch ended".into());
        }
        // A caller deleted or archived meanwhile hears nothing more
        // (Gemini's M6b review 3).
        if !active(daemon, caller) {
            return Err("the caller is gone".into());
        }
        tokio::select! {
            _ = follow.changed() => {}
            _ = changed.changed() => {}
        }
    }
}

/// A Reef's notice about a prompt it routed to another host
/// ([`burrow_protocol::routing::FINISHED`]): told to the caller in the same
/// words as a local child's, with the child's host, under the Reef's
/// notice id, so it is told once however often the Reef sends it. A final
/// one (not a permission request) ends the caller's subscriptions to that
/// child, which kept it waiting. The answer goes out when the caller's
/// queue has it, or the caller is gone.
pub fn routed(daemon: &Arc<Daemon>, message: &Value, late: &crate::agent_requests::Late) -> bool {
    let text = |key: &str| message[key].as_str().map(str::to_string);
    let (Some(request_id), Some(notice_id), Some(caller), Some(child)) = (
        text("requestId"),
        text("noticeId"),
        text("callerAgentId"),
        text("agentId"),
    ) else {
        return false;
    };
    let Some(reason) = message["reason"].as_str().and_then(Reason::parse) else {
        return false;
    };
    let (daemon, late, message) = (daemon.clone(), late.clone(), message.clone());
    tokio::spawn(async move {
        let server = message["serverId"].as_str();
        // The route the notice is of, the prompt's id this host gave it (a
        // Reef from before M6c says none).
        let route = message["routeId"].as_str();
        if !active(&daemon, &caller) {
            // Its subscription goes with it (Codex's M6b review 22).
            let answer = match end_remote(&daemon, (&caller, &child, server), route) {
                Ok(()) => crate::router::finished_answer(&request_id, false, true, None),
                Err(error) => {
                    crate::router::finished_answer(&request_id, false, false, Some(error))
                }
            };
            let _ = late.send(answer);
            return;
        }
        let title = (message["title"].as_str())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&child);
        let permission = Some(&message["permission"]).filter(|p| p.is_object());
        let notice = Notice {
            reason,
            pending_work: Vec::new(),
            follow_limit: false,
        };
        let text = Body {
            child: &child,
            server_id: server.unwrap_or_default(),
            host: message["host"].as_str(),
            title,
            last_message: message["lastMessage"].as_str(),
            permission,
            undelivered: None,
        }
        .text(&notice);
        // The Reef is answered once the caller's CLI took it up, as a local
        // child's subscription lasts until then (Codex's M6b review 19).
        let about = NoticeOf {
            child: &child,
            server,
            title,
            event: reason.event(),
            text: &text,
        };
        // The Reef sends it again when it does not hear in time: the newest
        // request waits for it, and an older one stops waiting, so a caller
        // that takes long gathers no waits (Codex's M6c review 24).
        let mine = daemon.finish.routing(&caller, &notice_id);
        let finish = &daemon.finish;
        let newest = || finish.routing_now(&caller, &notice_id) == Some(mine);
        // A route a newer one of the pair replaced while its notice waited
        // to be told says nothing more (Codex's M7 review 10).
        let replaced = || route.is_some_and(|route| finish.route_ended(route));
        let live = || newest() && !replaced();
        let sent = send(&daemon, &caller, &about, &notice_id, &live).await;
        if !newest() {
            // Answered by the request that took its place.
            return;
        }
        finish.routed_done(&caller, &notice_id, mine);
        if sent.is_err() && replaced() {
            // Queued already, and not sent yet: taken back, so the caller
            // hears only of the route that stands (Codex's M7b review 15).
            crate::agents::withdraw_notice(&daemon, &caller, &notice_id).await;
            let answer = crate::router::finished_answer(&request_id, false, true, None);
            let _ = late.send(answer);
            return;
        }
        let gone = !active(&daemon, &caller);
        // A caller gone meanwhile is done with it too (Gemini's M6c review
        // 4); its removal failing leaves the Reef asking again (Codex's M6c
        // review 20).
        let ends = (sent.is_ok() && reason != Reason::NeedsPermission) || gone;
        let ended = match ends {
            true => end_remote(&daemon, (&caller, &child, server), route),
            false => Ok(()),
        };
        let answer = match (sent, ended) {
            (Ok(()), Ok(())) => crate::router::finished_answer(&request_id, !gone, gone, None),
            (Err(_), Ok(())) if gone => {
                crate::router::finished_answer(&request_id, false, true, None)
            }
            (Err(error), _) | (Ok(()), Err(error)) => {
                warn!(caller, child, %error, "a routed finish notice was not delivered");
                crate::router::finished_answer(&request_id, false, false, Some(error))
            }
        };
        let _ = late.send(answer);
    });
    true
}

/// The caller heard how its remote child went: its subscription to that
/// child for the Reef's `route` ends, as the route did; a subscription for
/// a newer route of the pair stays (Codex's M6b review 5, Gemini's 6). A
/// Reef that names no route, or a route none of this host's subscriptions
/// has (one this host refused, or lost to a restart, that the Reef kept and
/// so retired the pair's older ones for), ends the pair's subscriptions
/// that are not waiting on an answer (Gemini's M6c review 4); a route that
/// ended here before (a newer one replaced it) ends nothing. Removed from
/// the file first; an error leaves them, for the Reef's next try (Codex's
/// M6c review 20). Who watches the caller looks again: it may wait on
/// nothing now (Gemini's M6c review 5).
fn end_remote(
    daemon: &Daemon,
    (caller, child, server): (&str, &str, Option<&str>),
    route: Option<&str>,
) -> Result<(), String> {
    let finish = &daemon.finish;
    let mut state = finish.lock();
    let of_caller = |w: &&Watch| w.remote && w.key.0 == caller;
    // By its route alone, it may not know its agent yet: the notice can
    // come back before the Reef's answer does.
    let by_route: Vec<u64> = match route {
        Some(route) => (state.watches.iter())
            .filter(of_caller)
            .filter(|w| (w.records.iter()).any(|r| r.message_id.as_deref() == Some(route)))
            .map(|w| w.serial)
            .collect(),
        None => Vec::new(),
    };
    // A route that ended here already (a newer one of the pair replaced
    // it) ends nothing more.
    let known = route.is_some_and(|route| state.ended_routes.iter().any(|r| r == route));
    let serials = match (by_route.is_empty(), known) {
        (false, _) => by_route,
        (true, true) => Vec::new(),
        (true, false) => (state.watches.iter())
            .filter(of_caller)
            .filter(|w| !w.pending && w.key.1 == child)
            .filter(|w| server.is_none_or(|s| w.key.2.as_deref() == Some(s)))
            .map(|w| w.serial)
            .collect(),
    };
    if serials.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = (serials.iter())
        .flat_map(|serial| Finish::ids(&state, *serial))
        .collect();
    finish.remove(&mut state, &ids)?;
    for serial in serials {
        state.routes_ended(serial);
        finish.stop(daemon, &mut state, serial);
    }
    drop(state);
    finish.bump();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        let home = std::env::temp_dir().join(format!("burrow-finish-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    /// 0.2's file (one subscription per turn, some without a turn) and M6's
    /// watches are read as Paseo's subscriptions, every one kept: one with
    /// no turn observes its child as a whole (Codex's M6 review 9, Gemini's
    /// 5), and it is written back in Paseo's form.
    #[test]
    fn older_files_are_read_as_paseos_subscriptions() {
        let home = home();
        let old = serde_json::json!([
            {"id": "s1", "callerAgentId": "a", "childAgentId": "b", "turnId": "t1"},
            {"id": "s3", "callerAgentId": "a", "childAgentId": "c"},
            {"id": "w1", "callerAgentId": "a", "childAgentId": "d", "messages": ["m1"],
             "turns": ["t2"], "followingSince": "2026-12-01T00:00:00.000Z"},
        ]);
        std::fs::write(home.join("finish-subscriptions.json"), old.to_string()).unwrap();
        let finish = Finish::open(Some(&home));
        let records = finish.records();
        let ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["s1", "s3", "w1"]);
        assert_eq!(records[2].message_id.as_deref(), Some("m1"));
        assert!(records[2].following_since.is_some());
        let saved = std::fs::read_to_string(home.join("finish-subscriptions.json")).unwrap();
        let older = saved.contains("turnId") || saved.contains("turns");
        assert!(!older, "{saved}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Codex's M6 review 1: a file that cannot be parsed is not taken for
    /// an empty list: it is kept aside, and nothing is written over it.
    #[test]
    fn an_unreadable_file_is_kept_aside_not_emptied() {
        let home = home();
        let path = home.join("finish-subscriptions.json");
        std::fs::write(&path, b"[{\"id\": \"s1\", \"callerAg").unwrap();
        let finish = Finish::open(Some(&home));
        assert!(finish.records().is_empty());
        assert!(!path.exists(), "an empty list was written over it");
        let aside = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains("unreadable"));
        assert!(aside, "the file was not kept");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A write goes to a file beside it first, then over it: no partial
    /// file is left for a stop in between to find.
    #[test]
    fn the_file_is_written_whole() {
        let home = home();
        let store = Store {
            path: Some(home.join("finish-subscriptions.json")),
        };
        let record = Record {
            id: "s1".into(),
            caller_agent_id: "a".into(),
            child_agent_id: "b".into(),
            server_id: None,
            require_parent_ownership: Some(true),
            following_since: None,
            message_id: Some("m1".into()),
            undelivered_reason: Some(Closure::Deleted),
        };
        store.write(std::slice::from_ref(&record)).unwrap();
        assert!(!home.join("finish-subscriptions.json.tmp").exists());
        assert_eq!(store.load(), [record]);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `report-tracker.ts`: a report holds until a tool starts after it; a
    /// tool running before it and ending after is no new work; a turn that
    /// starts after a turn ended clears it, the first turn's own start does
    /// not.
    #[test]
    fn the_report_tracker_is_paseos() {
        let mut tracker = Tracker::default();
        tracker.turn_started();
        tracker.tool_call("r", "Read", true);
        tracker.mark_reported();
        tracker.tool_call("s", "mcp__paseo__send_agent_prompt", true);
        tracker.tool_call("r", "Read", false);
        assert!(tracker.is_reported());
        tracker.tool_call("b", "Bash", true);
        assert!(!tracker.is_reported());
        tracker.mark_reported();
        assert!(tracker.is_reported());
        tracker.turn_completed();
        tracker.turn_started();
        assert!(!tracker.is_reported());
    }
}
