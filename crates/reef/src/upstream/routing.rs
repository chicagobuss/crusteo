//! Reef as the fleet's router: an agent on one Burrow prompts an agent on
//! another, through the connections Reef already holds
//! ([`paseo_client::routing`]). Off until the owner turns it on
//! (`agent_routing` in Reef's settings); Reef tells every Burrow which, on
//! connect and whenever it changes, and refuses what comes anyway while
//! it is off.
//!
//! A routed prompt whose sender wants to hear how its target ends becomes a
//! [`Route`]: the sender's subscription to an agent on another host, as
//! Paseo 0.19.1 keeps one (`finish-subscriptions/index.ts`, a record with a
//! `serverId`). It is kept in `routes.json` in the data dir until the
//! sender's Burrow has the notice, so a restart of either Burrow, or of
//! Reef, loses none. One that the target's host took replaces the pair's
//! earlier routes; a refused one leaves them (`paseo-tools.ts:854-863`).
//! A route follows the target as a whole, as Paseo's remote observation
//! does, and tells how it settles: `<route>:final`, or a permission request
//! as `<route>:permission:<request>`. Routes already under way still end in
//! a notice after routing is turned off.
//!
//! Not a lock. Reef reaches each host with the password it has saved for
//! it, when the host's daemon has one, so with routing turned on an agent
//! on one host reaches the others without knowing their passwords: turn it
//! on for a fleet whose hosts trust each other.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use burrow_protocol::barrier::Barriers;
use paseo_client::Client;
use paseo_client::proto::Agent;
use paseo_client::routing::{FEATURE, FINISHED, RESPONSE, ROUTER, TOOL_REQUEST, TOOLS, code, op};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{Apply, Upstream, guarded_with_timeout};
use crate::config::host_id;

/// Where routes under way are kept, in the data dir.
pub const FILE: &str = "routes.json";
/// Why a tool other than a prompt cannot be run on a host whose daemon is
/// Paseo's own, as part of a sentence: such a host takes routed prompts and
/// is followed to their end as a Burrow is, but only a Burrow answers the
/// rest. Also each such host's `note` in [`op::LIST_HOSTS`]'s answer.
const PASEO_HOST: &str = "it runs Paseo's daemon, not Burrow: send_agent_prompt reaches its \
     agents and tells you when they finish, but listing them, reading their status or \
     activity, cancelling them or answering their permissions needs Burrow there";
/// How long one wait on a target's turn lasts before it is asked again.
const WAIT_MS: u64 = 10 * 60 * 1000;
/// How long to wait before trying a host again.
const RETRY: Duration = Duration::from_secs(5);
/// How often a target that waits on a permission already told of is
/// looked at again.
const PERMISSION_POLL: Duration = Duration::from_secs(3);
/// How often a route that waits for a newer one of its pair to be taken
/// looks again.
const DECISION_POLL: Duration = Duration::from_millis(100);
/// Routed prompts one agent may send another in [`RATE_WINDOW`].
const RATE_LIMIT: usize = 20;
const RATE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Agents listed when a name matches several.
const CANDIDATES: usize = 10;
/// How long a lookup waits for hosts still loading their agents.
const LOOKUP_TRIES: u64 = 20;
const LOOKUP_PAUSE: Duration = Duration::from_millis(250);
/// How long a host has to run a tool for an agent elsewhere.
const TOOL_WITHIN: Duration = Duration::from_secs(20);
/// The most the Reef waits for a tool that waits: the daemon's own longest
/// wait (a wait_for_finish without its own timeout), the cap on a client's.
const TOOL_WITHIN_MAX: Duration = Duration::from_secs(24 * 3600);
/// How long one connected host has to say whether it has an agent, when a
/// full id is missing from the directory. Only a miss waits this long.
const FRESH_WITHIN: Duration = Duration::from_secs(3);

/// `args` of a routed tool, or an empty object when the caller gave none.
fn tool_args(payload: &Value) -> Value {
    (payload.get("args").cloned())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// How long the Reef waits for this tool request: the 20 seconds for the
/// reads, the client's own for a waiting tool, capped at [`TOOL_WITHIN_MAX`].
fn tool_within(payload: &Value) -> Duration {
    (payload["timeoutMs"].as_u64())
        .map(Duration::from_millis)
        .unwrap_or(TOOL_WITHIN)
        .min(TOOL_WITHIN_MAX)
}

/// A routed prompt whose sender is to be told how its turn ends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Route {
    pub route_id: String,
    pub source_host: String,
    pub caller_agent_id: String,
    pub target_host: String,
    pub target_agent_id: String,
    #[serde(default)]
    pub target_title: String,
    #[serde(default)]
    pub target_server_id: String,
    /// The prompt's message id on the target.
    #[serde(default)]
    pub message_id: Option<String>,
    /// Kept as an older Reef saved it; a route follows its target as a
    /// whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Permission requests already told of.
    #[serde(default)]
    pub told: Vec<String>,
    /// The turn that asked for the permissions told of, while it may still
    /// run: what follows is asked of it, after a restart too (Codex's M7
    /// review 18).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asking: Option<String>,
    /// Kept before the prompt goes, until the target's host answers: a
    /// newer route of the pair waits for that answer (Paseo saves a
    /// subscription before its prompt goes, `index.ts:529-547`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// How the target settled, kept before it is told: a restart tells
    /// that, not what a new wait finds (Codex's M6b review 9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Value>,
}

impl Route {
    /// The sender, its host, the target and its host: whose notices are
    /// one watch's (Paseo's `key`, `finish-subscriptions/index.ts:107-111`).
    fn pair(&self) -> Pair {
        (
            self.source_host.clone(),
            self.caller_agent_id.clone(),
            self.target_host.clone(),
            self.target_agent_id.clone(),
        )
    }
}

/// Sender host, sender, target host, target.
type Pair = (String, String, String, String);

/// Routes under way and how often each pair of agents routed lately.
pub struct Routes {
    pub on: bool,
    path: Option<PathBuf>,
    /// Oldest first. A pending one waits for its target's host's answer:
    /// the pair's older routes wait for it before they tell an end (Paseo's
    /// `decisions`, `index.ts:264-272`).
    pub under_way: Vec<Route>,
    sent: HashMap<(String, String), VecDeque<Instant>>,
    routing_tx: tokio::sync::watch::Sender<bool>,
}

impl Default for Routes {
    fn default() -> Self {
        let (routing_tx, _) = tokio::sync::watch::channel(false);
        Self {
            on: false,
            path: None,
            under_way: Vec::new(),
            sent: HashMap::new(),
            routing_tx,
        }
    }
}

impl Routes {
    /// Writes the routes to `routes.json`, whole.
    fn save(&self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        crate::config::write_json(path, &self.under_way).map_err(|err| err.to_string())
    }

    /// [`save`](Self::save), where a failure is only said.
    fn save_or_log(&self) {
        if let Err(err) = self.save() {
            eprintln!("reef: saving routes: {err}");
        }
    }

    /// Whether `from` may route another prompt to `to` now; counts it if so.
    fn allow(&mut self, from: &str, to: &str) -> bool {
        let now = Instant::now();
        let sent = (self.sent)
            .entry((from.to_string(), to.to_string()))
            .or_default();
        while sent.front().is_some_and(|at| now - *at > RATE_WINDOW) {
            sent.pop_front();
        }
        if sent.len() >= RATE_LIMIT {
            return false;
        }
        sent.push_back(now);
        true
    }
}

/// A refusal for the asking Burrow: one of [`code`]'s, in words.
struct Refusal {
    code: &'static str,
    error: String,
    detail: Value,
}

impl Refusal {
    fn new(code: &'static str, error: impl Into<String>) -> Self {
        Self {
            code,
            error: error.into(),
            detail: Value::Null,
        }
    }
}

/// The asking Burrow's receipt for a routed prompt: who got it, and the
/// target's own receipt (Paseo 0.19.1's `send_agent_message_response`):
/// `deliveryStatus`, `activeTurnBehavior` and `guidance` for a message the
/// target queued, `turnId` for one that has its turn already (a person's).
/// A host that answers without a receipt (before Paseo 0.19) is taken to
/// have started a turn.
fn routed_receipt(mut receipt: Value, reply: &Value) -> Value {
    for field in ["deliveryStatus", "activeTurnBehavior", "guidance", "turnId"] {
        if !reply[field].is_null() {
            receipt[field] = reply[field].clone();
        }
    }
    receipt
}

/// Agents a fresh ask found, and hosts that did not answer it.
struct Asked {
    found: Vec<(String, Agent)>,
    silent: Vec<String>,
}

/// What one host said to `fetch_agent_request`.
enum Heard {
    /// It has this agent.
    Has(Box<Agent>),
    /// It answered, and has no agent with this id.
    HasNot,
    /// No answer in time, or one that says nothing about the agent.
    Silent,
}

fn response(request_id: &str, outcome: Result<Value, Refusal>) -> Value {
    match outcome {
        Ok(result) => {
            json!({"type": RESPONSE, "requestId": request_id, "ok": true, "result": result})
        }
        Err(refusal) => json!({"type": RESPONSE, "requestId": request_id, "ok": false,
                               "code": refusal.code, "error": refusal.error,
                               "detail": refusal.detail}),
    }
}

fn refuse_source(source: &Client, payload: &Value, refusal: Refusal) {
    let Some(request_id) = payload["requestId"].as_str() else {
        return;
    };
    source.send(response(request_id, Err(refusal)));
}

/// A full id the directory missed is worth asking the hosts about. A prefix,
/// a name, or a server the fleet does not have, is not.
fn asks_fresh(key: &str, refusal: &Refusal) -> bool {
    refusal.code == code::NOT_FOUND
        && !refusal.error.starts_with("No host in the fleet")
        && is_full_agent_id(key)
}

/// Whether `key` has the shape of a whole agent id, as Burrow tells one
/// from a prefix (`FULL_AGENT_ID_PATTERN`): hex in groups of 8-4-4-4-12,
/// either case.
fn is_full_agent_id(key: &str) -> bool {
    let groups: Vec<&str> = key.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `fetch_agent_request`'s answer for `id`: the agent, a definite miss, or
/// nothing we can trust. A daemon also matches a prefix or a title, so an
/// agent whose id is not the one asked is a miss.
fn heard(result: &Result<Value, String>, id: &str) -> Heard {
    let Ok(payload) = result else {
        return Heard::Silent;
    };
    match crate::record::is_gone(payload, id) {
        Ok(true) => Heard::HasNot,
        Ok(false) => payload
            .get("agent")
            .cloned()
            .and_then(Agent::from_value)
            .map(Box::new)
            .map(Heard::Has)
            .unwrap_or(Heard::Silent),
        Err(_) => Heard::Silent,
    }
}

fn ambiguous<'a>(key: &str, many: impl Iterator<Item = (&'a str, &'a Agent)>) -> Refusal {
    let candidates: Vec<Value> = many
        .take(CANDIDATES)
        .map(|(host, agent)| {
            json!({"agentId": agent.id, "title": agent.title, "host": host,
                   "status": agent.status})
        })
        .collect();
    Refusal {
        code: code::AMBIGUOUS,
        error: format!("More than one agent goes by {key}."),
        detail: json!({"candidates": candidates}),
    }
}

/// A host's connection as a route's task finds it.
enum LinkNow {
    Up(Client),
    Down,
    /// Removed from the fleet.
    Gone,
}

/// The host's client now, asked of Reef's state through `apply`.
async fn link(apply: &mpsc::UnboundedSender<Apply>, host: &str) -> LinkNow {
    let (tx, rx) = oneshot::channel();
    let host = host.to_string();
    let asked = apply.send(Box::new(move |up: &mut Upstream| {
        let now = match (up.fleet.host(&host_id(&host)), up.links.get(&host)) {
            (Some(h), Some(l)) if h.connection.is_online() => LinkNow::Up(l.client.clone()),
            (Some(_), Some(_)) => LinkNow::Down,
            _ => LinkNow::Gone,
        };
        let _ = tx.send(now);
    }));
    if asked.is_err() {
        return LinkNow::Gone;
    }
    rx.await.unwrap_or(LinkNow::Gone)
}

/// The target's host answered the pending route `route_id`: `taken`, it
/// took the prompt (or may have: no answer came), and the route replaces
/// the pair's earlier ones and is followed (Paseo's `accept`); refused, it
/// goes and leaves them (`reject`). Returns once `routes.json` has it, or
/// Reef is stopping.
/// Whether the route stands once decided: taken, and not retired meanwhile
/// by a route of its pair kept after it.
async fn decided(apply: &mpsc::UnboundedSender<Apply>, route_id: String, taken: bool) -> bool {
    let (tx, rx) = oneshot::channel();
    let asked = apply.send(Box::new(move |up: &mut Upstream| {
        let _ = tx.send(up.route_decided(&route_id, taken));
    }));
    asked.is_ok() && rx.await.unwrap_or(false)
}

/// Keeps the turn `route` asks of, in `routes.json`, before its question is
/// told: tried again until it is saved, as [`observed`] is. Returns once
/// it is, the route is no longer under way, or Reef is stopping.
async fn kept_asking(apply: &mpsc::UnboundedSender<Apply>, route: &Route) {
    let mut attempt = 0;
    loop {
        let (tx, rx) = oneshot::channel();
        let (id, asking) = (route.route_id.clone(), route.asking.clone());
        let asked = apply.send(Box::new(move |up: &mut Upstream| {
            let saved = match (up.routes.under_way.iter_mut()).find(|r| r.route_id == id) {
                Some(route) => {
                    route.asking = asking;
                    up.routes.save()
                }
                None => Ok(()),
            };
            let _ = tx.send(saved);
        }));
        if asked.is_err() {
            return;
        }
        match rx.await {
            Ok(Err(error)) => eprintln!("reef: saving routes: {error}; trying again"),
            Ok(Ok(())) | Err(_) => return,
        }
        tokio::time::sleep(retry_delay(attempt)).await;
        attempt += 1;
    }
}

/// Keeps `route` how it settled, in `routes.json` before it is told: tried
/// again until it is saved, so a restart cannot tell a later turn's end in
/// its place (Codex's M6c review 21). Returns once it is, the route is no
/// longer under way, or Reef is stopping.
async fn observed(apply: &mpsc::UnboundedSender<Apply>, route: &Route, answer: &Value) {
    let mut attempt = 0;
    loop {
        let (tx, rx) = oneshot::channel();
        let (id, answer) = (route.route_id.clone(), answer.clone());
        let asked = apply.send(Box::new(move |up: &mut Upstream| {
            let saved = match (up.routes.under_way.iter_mut()).find(|r| r.route_id == id) {
                Some(route) => {
                    route.observed = Some(answer);
                    up.routes.save()
                }
                None => Ok(()),
            };
            let _ = tx.send(saved);
        }));
        if asked.is_err() {
            return;
        }
        match rx.await {
            Ok(Err(error)) => eprintln!("reef: saving routes: {error}; trying again"),
            Ok(Ok(())) | Err(_) => return,
        }
        tokio::time::sleep(retry_delay(attempt)).await;
        attempt += 1;
    }
}

/// What Reef's state says of `route`: whether it is still under way, and
/// whether a newer prompt of its pair waits for its host's answer.
async fn standing(apply: &mpsc::UnboundedSender<Apply>, route: &Route) -> (bool, bool) {
    let (tx, rx) = oneshot::channel();
    let (id, pair) = (route.route_id.clone(), route.pair());
    let asked = apply.send(Box::new(move |up: &mut Upstream| {
        let routes = &up.routes.under_way;
        let at = routes.iter().position(|r| r.route_id == id);
        let kept = at.is_some();
        let newer = |at: usize| (routes[at + 1..].iter()).any(|r| r.pending && r.pair() == pair);
        let sending = at.is_some_and(newer);
        let _ = tx.send((kept, sending));
    }));
    if asked.is_err() {
        return (false, false);
    }
    rx.await.unwrap_or((false, false))
}

/// Waits until no newer prompt of the route's pair waits for its host's
/// answer; false when the route was replaced or ended meanwhile.
async fn decisions(apply: &mpsc::UnboundedSender<Apply>, route: &Route) -> bool {
    loop {
        match standing(apply, route).await {
            (false, _) => return false,
            (true, false) => return true,
            (true, true) => tokio::time::sleep(DECISION_POLL).await,
        }
    }
}

impl Upstream {
    /// Loads the routes a stop left under way and follows them again.
    pub fn open_routes(&mut self, data_dir: Option<&Path>) {
        let path = data_dir.map(|dir| dir.join(FILE));
        // A file that cannot be read is not an empty list: it is kept aside,
        // and said so, so the next save does not write over the routes it
        // holds (Codex's M6c review 22).
        let saved: Vec<Route> = match path.as_deref().filter(|p| p.exists()) {
            None => Vec::new(),
            Some(file) => crate::config::read_json(file).unwrap_or_else(|error| {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                let stamp = now.map_or(0, |now| now.as_millis());
                let aside = file.with_extension(format!("json.unreadable-{stamp}"));
                eprintln!(
                    "reef: {error}; kept aside as {}, routes under way are not followed",
                    aside.display()
                );
                if let Err(error) = std::fs::rename(file, &aside) {
                    eprintln!("reef: could not keep {} aside: {error}", file.display());
                }
                Vec::new()
            }),
        };
        self.routes.path = path;
        // One route a pair, its newest, as Paseo's restart makes a key's
        // subscriptions one watch (`restore`, `index.ts:222-239`): an older
        // Reef kept one a prompt (Codex's M6b review 26). One whose answer
        // a stop lost may have been taken: it is kept, as Paseo keeps a
        // remote subscription whose answer is lost (Codex's M6b review 4).
        let mut kept: Vec<Route> = Vec::new();
        for mut route in saved.into_iter().rev() {
            if kept.iter().any(|newer| newer.pair() == route.pair()) {
                continue;
            }
            route.pending = false;
            kept.push(route);
        }
        kept.reverse();
        let coalesced = kept.len();
        self.routes.under_way = kept.clone();
        if coalesced > 0 {
            self.routes.save_or_log();
        }
        for route in kept {
            self.follow_route(route);
        }
    }

    /// Turns routing on or off, and tells every Burrow.
    pub fn set_routing(&mut self, on: bool) {
        self.routes.routing_tx.send_if_modified(|current| {
            if *current == on {
                false
            } else {
                *current = on;
                true
            }
        });
        if self.routes.on == on {
            return;
        }
        self.routes.on = on;
        let names: Vec<String> = self.links.keys().cloned().collect();
        for name in names {
            self.announce_routing(&name);
        }
    }

    /// Tells a Burrow whether Reef routes for it. Other daemons get nothing.
    pub(super) fn announce_routing(&self, name: &str) {
        let speaks = (self.fleet.host(&host_id(name)))
            .is_some_and(|host| host.connection.is_online() && host.has(FEATURE));
        let Some(link) = self.links.get(name).filter(|_| speaks) else {
            return;
        };
        let routing = if self.routes.on { "on" } else { "off" };
        let mut message = json!({"type": ROUTER, "reefId": self.client_id, "routing": routing});
        if self.routes.on
            && let Some(search) = &self.search
        {
            message["find"] = search.advertise();
        }
        link.client.send(message);
    }

    /// A Burrow asks Reef to route ([`REQUEST`]).
    pub(super) fn on_fleet_request(&mut self, name: &str, payload: &Value) {
        let Some(request_id) = payload["requestId"].as_str().map(str::to_string) else {
            return;
        };
        let Some(source) = self.links.get(name).map(|l| l.client.clone()) else {
            return;
        };
        if !self.routes.on {
            source.send(response(
                &request_id,
                Err(Refusal::new(
                    code::OFF,
                    "Messaging agents on other hosts is off in this fleet's Reef.",
                )),
            ));
            return;
        }
        match payload["op"].as_str() {
            Some(op::ROUTE_PROMPT) => {}
            Some(op::LIST_HOSTS) => {
                return source.send(response(&request_id, Ok(self.hosts_for(name))));
            }
            Some(op::LIST_AGENTS) => {
                return self.fleet_agents(&request_id, payload, source.clone());
            }
            Some(op::TOOL) => return self.fleet_tool(name, &request_id, payload, source.clone()),
            Some(op::FIND) => return self.fleet_find(name, &request_id, payload, source),
            _ => {
                source.send(response(
                    &request_id,
                    Err(Refusal::new(code::REFUSED, "Reef does not do that.")),
                ));
                return;
            }
        }
        let key = payload["targetAgentId"].as_str().unwrap_or_default().trim();
        if key.is_empty()
            || payload["prompt"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            source.send(response(
                &request_id,
                Err(Refusal::new(
                    code::REFUSED,
                    "A prompt needs an agent and text.",
                )),
            ));
            return;
        }
        // A caller that named a host wants its agent from there only.
        let server = (payload["serverId"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some((target_host, agent)) = self.found_or_ask(name, payload, key, server, &source)
        else {
            return;
        };
        self.deliver_prompt(name, payload, source, target_host, agent);
    }

    /// Sends the prompt to `agent` on `target_host` and answers the caller.
    fn deliver_prompt(
        &mut self,
        asking: &str,
        payload: &Value,
        source: Client,
        target_host: String,
        agent: Agent,
    ) {
        let Some(request_id) = payload["requestId"].as_str().map(str::to_string) else {
            return;
        };
        let refuse = |refusal: Refusal| source.send(response(&request_id, Err(refusal)));
        let prompt = payload["prompt"].as_str().unwrap_or_default().to_string();
        let caller = payload["sourceAgentId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let pair_from = caller.clone().unwrap_or_else(|| asking.to_string());
        if !self.routes.allow(&pair_from, &agent.id) {
            return refuse(Refusal::new(
                code::RATE_LIMITED,
                "Too many prompts to that agent from this one in the last ten minutes; wait, or work through fewer messages.",
            ));
        }
        let Some(target) = (self.links.get(&target_host))
            .filter(|_| {
                self.fleet
                    .host(&host_id(&target_host))
                    .is_some_and(|h| h.connection.is_online())
            })
            .map(|l| l.client.clone())
        else {
            return refuse(Refusal::new(
                code::HOST_OFFLINE,
                format!("Its host, {target_host}, is not connected to the Reef now."),
            ));
        };
        let server_id = (self.fleet.host(&host_id(&target_host)))
            .and_then(|h| h.server.as_ref())
            .map(|s| s.server_id.clone())
            .unwrap_or_default();
        let title = agent.title.clone().unwrap_or_else(|| agent.id.clone());
        // Paseo's behaviours; none is the sender's default (an agent's
        // steer), as the target's host resolves it.
        let behavior = (payload["activeTurnBehavior"].as_str())
            .filter(|b| matches!(*b, "steer" | "queue" | "interrupt"))
            .map(str::to_string);
        let notify = payload["notifyOnFinish"] == true && caller.is_some();
        // The id the sender's Burrow gave it, which keeps its own
        // subscription under it; a fresh one for a Burrow from before that.
        let named = (payload["messageId"].as_str())
            .filter(|id| !id.is_empty() && id.len() <= 128 && !id.contains(char::is_whitespace));
        let message_id = match named {
            Some(id) => id.to_string(),
            None => format!(
                "route-{}",
                crate::config::new_token().unwrap_or_else(|_| request_id.clone())
            ),
        };
        let mut send = json!({"type": "send_agent_message_request", "agentId": agent.id,
                              "text": prompt, "messageId": message_id});
        if let Some(behavior) = &behavior {
            send["activeTurnBehavior"] = behavior.clone().into();
        }
        if let Some(caller) = &caller {
            send["sourceAgentId"] = caller.clone().into();
            // The host it is on, as Paseo's connected hosts say it.
            if let Some(from) = payload["sourceServerId"].as_str().filter(|s| !s.is_empty()) {
                send["sourceAgentServerId"] = from.into();
            }
        }
        let route = notify.then(|| Route {
            route_id: message_id.clone(),
            source_host: asking.to_string(),
            caller_agent_id: caller.clone().unwrap_or_default(),
            target_host: target_host.clone(),
            target_agent_id: agent.id.clone(),
            target_title: title.clone(),
            target_server_id: server_id,
            message_id: Some(message_id.clone()),
            turn_id: None,
            told: Vec::new(),
            asking: None,
            pending: true,
            observed: None,
        });
        // The target's host, for the sender's Burrow to keep its own
        // subscription by (Paseo's remote one has the `serverId`).
        let receipt = json!({
            "target": {"agentId": agent.id, "title": title, "host": target_host},
            "messageId": message_id, "status": agent.status,
            "targetServerId": route.as_ref().map(|r| r.target_server_id.clone()),
        });
        // Kept, on disk, before the prompt goes, pending until the target's
        // host answers; one that cannot be kept is not sent, as Paseo's
        // registration fails the send (Codex's M6b review 18).
        if let Some(route) = &route
            && let Err(error) = self.keep_route(route.clone())
        {
            let under_way = &mut self.routes.under_way;
            under_way.retain(|r| r.route_id != route.route_id);
            return refuse(Refusal::new(
                code::REFUSED,
                format!("The Reef could not keep the route: {error}"),
            ));
        }
        let uncertain = json!({"agentId": agent.id, "serverId": route.as_ref()
            .map(|r| r.target_server_id.clone())});
        let (apply, barriers) = (self.apply.clone(), self.barriers.clone());
        tokio::spawn(async move {
            let sent = guarded_with_timeout(&target, send, Duration::from_secs(25)).await;
            // For tests: the target's host answered, and the route is not
            // decided yet.
            pause(&barriers, "route-answered");
            let outcome = match sent {
                Ok(reply) if reply["accepted"] != false && reply["error"].is_null() => Ok(reply),
                Ok(reply) => Err(Refusal::new(
                    code::REFUSED,
                    reply["error"]
                        .as_str()
                        .unwrap_or("Its host refused the prompt.")
                        .to_string(),
                )),
                // No answer: the target may have taken it. The route stays,
                // as Paseo keeps a remote send's subscription when its
                // answer is lost (`paseo-tools.ts:871-876`; Codex's M6b
                // review 4).
                Err(error) => Err(Refusal {
                    code: code::UNCERTAIN,
                    error,
                    detail: uncertain,
                }),
            };
            let taken = match &outcome {
                Ok(_) => true,
                Err(refusal) => refusal.code == code::UNCERTAIN,
            };
            let mut answer = outcome.map(|reply| routed_receipt(receipt, &reply));
            // Taken, it replaces the pair's earlier routes; refused, it goes
            // and leaves them. The asking Burrow hears whether Reef follows
            // it: one a route of the pair kept after it retired is not, and
            // its subscription ends there (Codex's M7b review 9, Gemini's 3).
            if let Some(route) = route {
                let followed = decided(&apply, route.route_id, taken).await;
                match &mut answer {
                    Ok(receipt) => receipt["followed"] = followed.into(),
                    Err(refusal) if refusal.code == code::UNCERTAIN => {
                        refusal.detail["followed"] = followed.into();
                    }
                    Err(_) => {}
                }
            }
            source.send(response(&request_id, answer));
        });
    }

    /// A lookup that found no agent while a host still loads its agents:
    /// asks `payload` again soon, for a few seconds, before saying no agent
    /// has it. `false` when the refusal stands.
    fn look_again(&self, name: &str, payload: &Value, refusal: &Refusal) -> bool {
        let tries = payload["_tries"].as_u64().unwrap_or(0);
        if refusal.code != code::NOT_FOUND || self.connected_synced() || tries >= LOOKUP_TRIES {
            return false;
        }
        let mut payload = payload.clone();
        payload["_tries"] = (tries + 1).into();
        let (apply, name) = (self.apply.clone(), name.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(LOOKUP_PAUSE).await;
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                up.on_fleet_request(&name, &payload)
            }));
        });
        true
    }

    /// The agent `key` names. From the directory when it has the agent.
    /// A full id the directory does not have is asked of each connected
    /// host ([`Self::ask_fresh`]) before a miss is said; a prefix or a name
    /// is not. `None` when the caller was answered, or a retry or that ask
    /// is still in flight.
    fn found_or_ask(
        &self,
        asking: &str,
        payload: &Value,
        key: &str,
        server: Option<&str>,
        source: &Client,
    ) -> Option<(String, Agent)> {
        match self.find_agent(key, server) {
            Ok(found) => Some(found),
            Err(refusal) => {
                self.on_miss(asking, payload, key, server, source, refusal);
                None
            }
        }
    }

    /// A directory miss: wait out hosts still loading, then either say so
    /// or ask the connected hosts. The directory is not patched from what
    /// they answer; a host's own push fills it in when the link delivers it.
    fn on_miss(
        &self,
        asking: &str,
        payload: &Value,
        key: &str,
        server: Option<&str>,
        source: &Client,
        refusal: Refusal,
    ) {
        // A host still loading its agents is asked again. Once that wait
        // is over, one that is still down is named: "not found" would say
        // the agent does not exist.
        if self.look_again(asking, payload, &refusal) {
            return;
        }
        if !asks_fresh(key, &refusal) {
            refuse_source(source, payload, self.while_unready(key, server, refusal));
            return;
        }
        let asks = self.hosts_to_ask(server);
        if asks.is_empty() {
            refuse_source(source, payload, self.while_unready(key, server, refusal));
            return;
        }
        self.ask_fresh(asking, payload, key, server, source, asks);
    }

    /// Connected hosts in the lookup's scope, with a live link. A host
    /// already known down is skipped: it cannot answer, and [`Self::not_ready`]
    /// already names it.
    fn hosts_to_ask(&self, server: Option<&str>) -> Vec<(String, Client)> {
        let named;
        let hosts: Vec<&fleet::Host> = match server {
            Some(server) => {
                named = self.hosts_named(server);
                named
            }
            None => self.fleet.hosts.iter().collect(),
        };
        hosts
            .into_iter()
            .filter(|host| host.connection.is_online())
            .filter_map(|host| {
                let link = self.links.get(host.name())?;
                Some((host.name().to_string(), link.client.clone()))
            })
            .collect()
    }

    /// `fetch_agent_request` on each of `asks`, in parallel. One agent by
    /// id is the smallest read a Burrow serves for this; listing the host
    /// would pull every agent. A host that has the id is where the route
    /// goes. None of them: the miss stands. One that does not answer in
    /// [`FRESH_WITHIN`] is named as offline, not treated as empty.
    fn ask_fresh(
        &self,
        asking: &str,
        payload: &Value,
        key: &str,
        server: Option<&str>,
        source: &Client,
        asks: Vec<(String, Client)>,
    ) {
        let apply = self.apply.clone();
        let asking = asking.to_string();
        let payload = payload.clone();
        let key = key.to_string();
        let server = server.map(str::to_string);
        let source = source.clone();
        tokio::spawn(async move {
            let checks = asks.into_iter().map(|(name, client)| {
                let key = key.clone();
                async move {
                    let ask = json!({"type": "fetch_agent_request", "agentId": key});
                    let result = guarded_with_timeout(&client, ask, FRESH_WITHIN).await;
                    (name, heard(&result, &key))
                }
            });
            let answers = futures_util::future::join_all(checks).await;
            let mut found = Vec::new();
            let mut silent = Vec::new();
            for (name, heard) in answers {
                match heard {
                    Heard::Has(agent) => found.push((name, *agent)),
                    Heard::HasNot => {}
                    Heard::Silent => silent.push(name),
                }
            }
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                up.fresh_answer(
                    &asking,
                    &payload,
                    &key,
                    server.as_deref(),
                    source,
                    Asked { found, silent },
                );
            }));
        });
    }

    /// What the fresh ask found, plus anything the directory gained while
    /// the hosts were answering.
    fn fresh_answer(
        &mut self,
        asking: &str,
        payload: &Value,
        key: &str,
        server: Option<&str>,
        source: Client,
        asked: Asked,
    ) {
        let Asked { mut found, silent } = asked;
        let missed = match self.find_agent(key, server) {
            Ok((host, agent)) => {
                if !found.iter().any(|(have, _)| have == &host) {
                    found.push((host, agent));
                }
                None
            }
            Err(refusal) if refusal.code == code::AMBIGUOUS => {
                refuse_source(&source, payload, refusal);
                return;
            }
            Err(refusal) => Some(refusal),
        };
        match found.len() {
            0 => {
                let refusal = missed.unwrap_or_else(|| {
                    Refusal::new(
                        code::NOT_FOUND,
                        format!("No agent in the fleet goes by {key}."),
                    )
                });
                refuse_source(
                    &source,
                    payload,
                    self.not_ready(key, server, refusal, &silent),
                );
            }
            1 => {
                let (host, agent) = found.remove(0);
                self.dispatch(asking, payload, source, host, agent);
            }
            _ => refuse_source(
                &source,
                payload,
                ambiguous(
                    key,
                    found.iter().map(|(host, agent)| (host.as_str(), agent)),
                ),
            ),
        }
    }

    /// Continues the routed op that was waiting on a fresh ask.
    fn dispatch(
        &mut self,
        asking: &str,
        payload: &Value,
        source: Client,
        host: String,
        agent: Agent,
    ) {
        match payload["op"].as_str() {
            Some(op::ROUTE_PROMPT) => self.deliver_prompt(asking, payload, source, host, agent),
            Some(op::TOOL) => self.deliver_tool(payload, source, host, &agent),
            _ => {}
        }
    }

    /// The fleet's hosts but `asking`, in Paseo's host directory shape
    /// (`HostSummary`), with how many agents each has, whether it takes
    /// routed prompts and follow-ups (`reachable`), and what its daemon is.
    /// Paseo's own daemon takes prompts as well as a Burrow does; only the
    /// other tools need a Burrow to answer them (`tools`), and its `note`
    /// says so, so an agent refused one does not give up on the host.
    fn hosts_for(&self, asking: &str) -> Value {
        let hosts: Vec<Value> = (self.fleet.hosts.iter())
            .filter(|host| host.name() != asking)
            .map(|host| {
                let online = host.connection.is_online();
                let burrow = host.has(FEATURE);
                let server = host.server.as_ref().map(|s| s.server_id.clone());
                let mut summary = json!({
                    "registrationId": format!("reef:{}", host.name()),
                    "serverId": server, "label": host.name(),
                    "source": {"id": "reef", "key": self.client_id},
                    "metadata": {}, "enabled": true,
                    "status": if online { "online" } else { "offline" },
                    "targetDescription": "through the fleet's Reef",
                    "lastOnlineAt": null, "nextRetryAt": null, "error": null,
                    "agents": host.directory.agents.len(),
                    "reachable": online,
                    "daemon": if burrow { "burrow" } else { "paseo" },
                    "tools": online && burrow,
                });
                if !burrow {
                    let mut note = format!("{PASEO_HOST}.");
                    note[..1].make_ascii_uppercase();
                    summary["note"] = note.into();
                }
                summary
            })
            .collect();
        json!({"hosts": hosts})
    }

    /// The hosts a request to all of them goes to: each one's name, server
    /// id and client, or why it cannot be asked.
    fn every_host(&self) -> Vec<(String, String, Result<Client, &'static str>)> {
        (self.fleet.hosts.iter())
            .map(|host| {
                let name = host.name().to_string();
                let server = (host.server.as_ref())
                    .map(|s| s.server_id.clone())
                    .unwrap_or_default();
                let client = match self.links.get(&name) {
                    _ if !host.connection.is_online() => Err("offline"),
                    _ if !host.has(FEATURE) => Err(PASEO_HOST),
                    Some(link) => Ok(link.client.clone()),
                    None => Err("offline"),
                };
                (name, server, client)
            })
            .collect()
    }

    /// [`op::FIND`]: `fleet_search` or `fleet_ask` answered from Reef's search
    /// core. Only reached when routing is on, shares HTTP Find's admission
    /// limits, and stops if routing turns off or the Burrow disconnects.
    fn fleet_find(&self, name: &str, request_id: &str, payload: &Value, source: Client) {
        let verb = match payload["verb"].as_str() {
            Some("search") => crate::search::Verb::Search,
            Some("ask") => crate::search::Verb::Ask,
            _ => {
                source.send(response(
                    request_id,
                    Err(Refusal::new(code::INVALID, "verb must be search or ask")),
                ));
                return;
            }
        };
        let Some(search) = self.search.clone() else {
            source.send(response(
                request_id,
                Err(Refusal::new(
                    code::REFUSED,
                    "Find is not configured on this Reef.",
                )),
            ));
            return;
        };
        let Some(size) = json_size_within(&payload["request"], crate::server::MAX_BODY) else {
            source.send(response(
                request_id,
                Err(Refusal::new(code::INVALID, "The body is too big")),
            ));
            return;
        };
        let Some(_place) = search.admission().enter() else {
            source.send(response(
                request_id,
                Err(Refusal::new(code::RATE_LIMITED, "Reef is busy; try again")),
            ));
            return;
        };
        let Some(_held) = search.admission().hold_owned(size) else {
            source.send(response(
                request_id,
                Err(Refusal::new(code::RATE_LIMITED, "Reef is busy; try again")),
            ));
            return;
        };
        let on = self.routes.on;
        self.routes.routing_tx.send_if_modified(|current| {
            if *current == on {
                false
            } else {
                *current = on;
                true
            }
        });
        let mut routing_rx = self.routes.routing_tx.subscribe();
        let link = self.links.get(name);
        let link_epoch = link.map(|l| (l.epoch.clone(), l.epoch.load(Ordering::SeqCst)));
        let moved = link.map(|l| l.epoch_moved.clone());
        let request = payload["request"].clone();
        let request_id = request_id.to_string();
        tokio::spawn(async move {
            let _place = _place;
            let _held = _held;
            let routing_check = routing_rx.clone();
            let epoch_check = link_epoch.clone();
            let allow = || *routing_check.borrow() && link_still_live(&epoch_check);
            let outcome = tokio::select! {
                biased;
                () = wait_link_gone(link_epoch, moved) => return,
                () = wait_routing_off(&mut routing_rx) => Err(Refusal::new(
                    code::OFF,
                    "Messaging agents on other hosts is off in this fleet's Reef.",
                )),
                outcome = search.answer_while(verb, &request, allow) => {
                    match outcome {
                        Ok(answer) => Ok(answer),
                        Err(crate::search::AnswerError::Invalid(why)) => {
                            Err(Refusal::new(code::INVALID, &why))
                        }
                        Err(crate::search::AnswerError::Failed(why)) => {
                            Err(Refusal::new(code::REFUSED, &why))
                        }
                        Err(crate::search::AnswerError::Off) => Err(Refusal::new(
                            code::OFF,
                            "Messaging agents on other hosts is off in this fleet's Reef.",
                        )),
                    }
                }
            };
            if !link_still_live(&epoch_check) {
                return;
            }
            let outcome = if !*routing_check.borrow() {
                Err(Refusal::new(
                    code::OFF,
                    "Messaging agents on other hosts is off in this fleet's Reef.",
                ))
            } else {
                outcome
            };
            source.send(response(&request_id, outcome));
        });
    }

    /// [`op::LIST_AGENTS`]: `list_agents` on every connected Burrow at once,
    /// each agent with its host, merged in Paseo's order and cut to the
    /// limit; each host with whether it answered; and the `total` that
    /// matched, so a list cut short can say so.
    fn fleet_agents(&self, request_id: &str, payload: &Value, source: Client) {
        let args = (payload.get("args").cloned())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let limit = args["limit"].as_u64().unwrap_or(50) as usize;
        let hosts = self.every_host();
        let request_id = request_id.to_string();
        tokio::spawn(async move {
            let asks = hosts.into_iter().map(|(name, server, client)| {
                let args = args.clone();
                async move {
                    let answer = match client {
                        Err(why) => Err(why.to_string()),
                        Ok(client) => {
                            let ask = json!({"type": TOOL_REQUEST, "tool": "list_agents",
                                             "args": args});
                            tool_answer(guarded_with_timeout(&client, ask, TOOL_WITHIN).await)
                        }
                    };
                    (name, server, answer)
                }
            });
            let answers = futures_util::future::join_all(asks).await;
            let mut lists: Vec<Vec<Value>> = Vec::new();
            let mut hosts: Vec<Value> = Vec::new();
            // Every host's matches before any limit, when each says (Burrow
            // 0.3.0's `total`). One that does not may have cut its own list
            // already, so then the fleet claims no total rather than a
            // wrong one.
            let mut total = Some(0u64);
            for (name, server, answer) in answers {
                match answer {
                    Ok(listed) => {
                        let mut list: Vec<Value> =
                            (listed["agents"].as_array().cloned()).unwrap_or_default();
                        total = total.zip(listed["total"].as_u64()).map(|(sum, n)| sum + n);
                        for agent in &mut list {
                            agent["host"] = name.clone().into();
                            // A full snapshot keeps its host's server id; a
                            // compact one stays compact.
                            if agent["updatedAt"].is_string() {
                                agent["serverId"] = server.clone().into();
                            }
                        }
                        if !list.is_empty() {
                            lists.push(list);
                        }
                        hosts.push(json!({"host": name, "serverId": server, "answered": true}));
                    }
                    Err(error) => hosts.push(json!({"host": name, "serverId": server,
                                                    "answered": false, "error": error})),
                }
            }
            let mut agents = merge_listed(lists);
            agents.truncate(limit);
            let mut listed = json!({"agents": agents, "hosts": hosts});
            if let Some(total) = total {
                listed["total"] = total.into();
            }
            source.send(response(&request_id, Ok(listed)));
        });
    }

    /// [`op::TOOL`]: one of [`TOOLS`] on the host of the agent
    /// `targetAgentId` names, or of `serverId`; its answer, with the host.
    fn fleet_tool(&self, name: &str, request_id: &str, payload: &Value, source: Client) {
        let tool = payload["tool"].as_str().unwrap_or_default().to_string();
        if !TOOLS.contains(&tool.as_str()) {
            source.send(response(
                request_id,
                Err(Refusal::new(
                    code::REFUSED,
                    format!("{tool} does not reach other hosts."),
                )),
            ));
            return;
        }
        if let Some(key) = payload["targetAgentId"].as_str() {
            let key = key.trim();
            let Some((host, agent)) = self.found_or_ask(name, payload, key, None, &source) else {
                return;
            };
            self.deliver_tool(payload, source, host, &agent);
            return;
        }
        let server = payload["serverId"].as_str().unwrap_or_default();
        let Some(host) = self
            .hosts_named(server)
            .first()
            .map(|h| h.name().to_string())
        else {
            source.send(response(
                request_id,
                Err(Refusal::new(
                    code::NOT_FOUND,
                    format!("No host in the fleet is {server}."),
                )),
            ));
            return;
        };
        self.run_tool(request_id, payload, source, tool, tool_args(payload), host);
    }

    /// Runs `tool` for an agent the directory, or a fresh ask, has placed.
    fn deliver_tool(&self, payload: &Value, source: Client, host: String, agent: &Agent) {
        let Some(request_id) = payload["requestId"].as_str() else {
            return;
        };
        let tool = payload["tool"].as_str().unwrap_or_default().to_string();
        if !TOOLS.contains(&tool.as_str()) {
            source.send(response(
                request_id,
                Err(Refusal::new(
                    code::REFUSED,
                    format!("{tool} does not reach other hosts."),
                )),
            ));
            return;
        }
        let mut args = tool_args(payload);
        args["agentId"] = agent.id.clone().into();
        self.run_tool(request_id, payload, source, tool, args, host);
    }

    /// Asks `host` to run `tool` and sends its answer, with the host, back
    /// to the caller.
    fn run_tool(
        &self,
        request_id: &str,
        payload: &Value,
        source: Client,
        tool: String,
        args: Value,
        host: String,
    ) {
        let refuse = |refusal: Refusal| source.send(response(request_id, Err(refusal)));
        let client = match (self.every_host().into_iter()).find(|(n, _, _)| *n == host) {
            Some((_, _, Ok(client))) => client,
            Some((_, _, Err(why))) if why == PASEO_HOST => {
                return refuse(Refusal::new(
                    code::REFUSED,
                    format!("Its host, {host}: {why}."),
                ));
            }
            Some((_, _, Err(why))) => {
                return refuse(Refusal::new(
                    code::HOST_OFFLINE,
                    format!("Its host, {host}, cannot be asked now: {why}."),
                ));
            }
            None => {
                return refuse(Refusal::new(
                    code::HOST_OFFLINE,
                    format!("Its host, {host}, is not connected to the Reef now."),
                ));
            }
        };
        let request_id = request_id.to_string();
        let within = tool_within(payload);
        tokio::spawn(async move {
            let ask = json!({"type": TOOL_REQUEST, "tool": tool, "args": args});
            let outcome = tool_answer(guarded_with_timeout(&client, ask, within).await)
                .map(|mut result| {
                    if result.is_object() {
                        result["host"] = host.clone().into();
                    }
                    result
                })
                .map_err(|error| Refusal::new(code::REFUSED, error));
            source.send(response(&request_id, outcome));
        });
    }

    /// The hosts `key` names, in any case: by the name Reef has for one or
    /// its server id, else by the hostname its server reports. These are
    /// the ways a Burrow takes a `serverId` for itself
    /// (`Config::names_this_host`).
    fn hosts_named(&self, key: &str) -> Vec<&fleet::Host> {
        let key = key.trim();
        if key.is_empty() {
            return Vec::new();
        }
        let hosts = || self.fleet.hosts.iter();
        let named: Vec<_> = hosts()
            .filter(|host| {
                host.name().eq_ignore_ascii_case(key)
                    || (host.server.as_ref()).is_some_and(|s| s.server_id.eq_ignore_ascii_case(key))
            })
            .collect();
        if !named.is_empty() {
            return named;
        }
        hosts()
            .filter(|host| {
                (host.server.as_ref()).is_some_and(|s| s.hostname.eq_ignore_ascii_case(key))
            })
            .collect()
    }

    /// A `not_found` that is not yet safe to say: `key` is on none of the
    /// hosts that are connected and loaded, and at least one host is
    /// offline, reconnecting, or still loading its agents.
    ///
    /// The code is [`code::HOST_OFFLINE`], not [`code::NOT_FOUND`]. Burrow's
    /// `not_here` replaces a `not_found` with "not found on this host or any
    /// other" and drops the Reef's words; any other code, including
    /// `host_offline`, is passed through, so the sender hears which hosts
    /// to wait for.
    fn while_unready(&self, key: &str, server: Option<&str>, refusal: Refusal) -> Refusal {
        self.not_ready(key, server, refusal, &[])
    }

    /// [`Self::while_unready`], also naming hosts that did not answer a
    /// fresh ask in time. Those are not known down, but a miss is not safe
    /// to call `not_found` while they might still have the agent.
    fn not_ready(
        &self,
        key: &str,
        server: Option<&str>,
        refusal: Refusal,
        silent: &[String],
    ) -> Refusal {
        if refusal.code != code::NOT_FOUND || refusal.error.starts_with("No host in the fleet") {
            return refusal;
        }
        let mut pending = self.unready_hosts(server);
        for name in silent {
            if !pending.iter().any(|have| have == name) {
                pending.push(name.clone());
            }
        }
        if pending.is_empty() {
            return refusal;
        }
        let n = pending.len();
        let (noun, verb) = if n == 1 {
            ("host", "is")
        } else {
            ("hosts", "are")
        };
        Refusal::new(
            code::HOST_OFFLINE,
            format!(
                "Agent {key} not found on the hosts that are connected; {n} {noun} {verb} offline or reconnecting ({}); try again shortly.",
                pending.join(", ")
            ),
        )
    }

    /// Hosts a lookup could not trust: every host, or only the one `server`
    /// names. Empty when that server is not in the fleet.
    fn unready_hosts(&self, server: Option<&str>) -> Vec<String> {
        let named;
        let hosts: Vec<&fleet::Host> = match server {
            Some(server) => {
                named = self.hosts_named(server);
                if named.is_empty() {
                    return Vec::new();
                }
                named
            }
            None => self.fleet.hosts.iter().collect(),
        };
        hosts
            .into_iter()
            .filter(|host| !self.host_ready(host))
            .map(|host| host.name().to_string())
            .collect()
    }

    /// Connected, past bootstrap, and with its agent list in.
    fn host_ready(&self, host: &fleet::Host) -> bool {
        host.connection.is_online()
            && host.directory.agents_hydrated
            && self
                .links
                .get(host.name())
                .is_none_or(|link| link.sync.settled())
    }

    /// The agent `key` names, by id, a unique id prefix (seven or more
    /// characters) or its name, on any host, or only on the host `server`
    /// names ([`Self::hosts_named`]) when it is given.
    fn find_agent(&self, key: &str, server: Option<&str>) -> Result<(String, Agent), Refusal> {
        let hosts = match server {
            Some(server) => {
                let named = self.hosts_named(server);
                if named.is_empty() {
                    return Err(Refusal::new(
                        code::NOT_FOUND,
                        format!("No host in the fleet is {server}."),
                    ));
                }
                named
            }
            None => self.fleet.hosts.iter().collect(),
        };
        let all = || {
            (hosts.iter()).flat_map(|host| {
                (host.directory.agents.values()).map(move |agent| (host.name(), agent))
            })
        };
        let exact: Vec<_> = all().filter(|(_, a)| a.id == key).collect();
        let mut found = exact;
        if found.is_empty() && key.len() >= 7 {
            found = all().filter(|(_, a)| a.id.starts_with(key)).collect();
        }
        if found.is_empty() {
            found = all()
                .filter(|(_, a)| {
                    (a.title.as_deref()).is_some_and(|t| t.trim().eq_ignore_ascii_case(key))
                })
                .collect();
        }
        match found.as_slice() {
            [] => Err(Refusal::new(
                code::NOT_FOUND,
                match server {
                    Some(server) => format!("No agent on {server} goes by {key}."),
                    None => format!("No agent in the fleet goes by {key}."),
                },
            )),
            [(host, agent)] => Ok((host.to_string(), (*agent).clone())),
            many => Err(ambiguous(key, many.iter().copied())),
        }
    }

    /// Follows `route`, kept already, to its notice.
    fn follow_route(&mut self, route: Route) {
        tokio::spawn(follow(self.apply.clone(), self.barriers.clone(), route));
    }

    /// See [`decided`].
    fn route_decided(&mut self, route_id: &str, taken: bool) -> bool {
        let under_way = &mut self.routes.under_way;
        let Some(at) = under_way.iter().position(|r| r.route_id == route_id) else {
            return false;
        };
        if !taken {
            under_way.remove(at);
            self.routes.save_or_log();
            return false;
        }
        // The pair's routes kept before it go: their follows find them
        // gone and tell nothing more.
        let pair = under_way[at].pair();
        let mut index = 0;
        under_way.retain(|r| {
            let older = index < at && r.pair() == pair;
            index += 1;
            !older
        });
        let Some(route) = under_way.iter_mut().find(|r| r.route_id == route_id) else {
            return false;
        };
        route.pending = false;
        let route = route.clone();
        self.routes.save_or_log();
        self.follow_route(route);
        true
    }

    /// Keeps `route` among those under way, newest last, in `routes.json`
    /// by the time this returns; one with its id already there is
    /// replaced. An error: it is not on disk.
    fn keep_route(&mut self, route: Route) -> Result<(), String> {
        let under_way = &mut self.routes.under_way;
        under_way.retain(|r| r.route_id != route.route_id);
        under_way.push(route);
        self.routes.save()
    }

    fn route_told(&mut self, route_id: &str, told: Vec<String>, asking: Option<String>) {
        if let Some(route) = (self.routes.under_way.iter_mut()).find(|r| r.route_id == route_id) {
            route.told = told;
            route.asking = asking;
            self.routes.save_or_log();
        }
    }

    fn route_done(&mut self, route_id: &str) {
        let before = self.routes.under_way.len();
        self.routes.under_way.retain(|r| r.route_id != route_id);
        if self.routes.under_way.len() != before {
            self.routes.save_or_log();
        }
    }
}

/// A Burrow's answer to a [`TOOL_REQUEST`]: the tool's result, or its error
/// in words, as its Burrow gave them (one too old for the request says to
/// upgrade it).
fn tool_answer(answer: Result<Value, String>) -> Result<Value, String> {
    match answer {
        Ok(answer) if answer["ok"] == true => Ok(answer["result"].clone()),
        Ok(answer) => Err((answer["error"].as_str())
            .unwrap_or("Its host refused.")
            .to_string()),
        Err(error) => Err(error),
    }
}

/// Each host's list is already in Paseo's `selectAgentListItems` order —
/// attention first, then the status, then the most recently updated — so
/// the fleet's list is the merge of them. A compact list has no times, so
/// its own order stands; equal ones take turns, host by host.
fn merge_listed(lists: Vec<Vec<Value>>) -> Vec<Value> {
    let count = lists.len();
    let mut lists = lists;
    let mut merged = Vec::new();
    let mut turn = 0usize;
    loop {
        let mut best: Option<usize> = None;
        for offset in 0..count {
            let i = (turn + offset) % count;
            let Some(head) = lists[i].first() else {
                continue;
            };
            match best {
                None => best = Some(i),
                Some(b) if before(head, &lists[b][0]) => best = Some(i),
                _ => {}
            }
        }
        let Some(i) = best else {
            break;
        };
        let item = lists[i].remove(0);
        turn = (i + 1) % count;
        merged.push(item);
    }
    merged
}

/// `a` sorts strictly before `b` in Paseo's list order. Burrows write every
/// time the same way (RFC 3339, UTC), so times compare as text; a missing
/// time (a compact item) compares equal.
fn before(a: &Value, b: &Value) -> bool {
    let key = |v: &Value| {
        (
            v["requiresAttention"] == true,
            // A stopped CLI (`closed`) is idle, as Burrow lists it.
            match v["status"].as_str() {
                Some("running") => 0,
                Some("initializing") => 1,
                Some("idle" | "closed") => 2,
                Some("error") => 3,
                _ => 4,
            },
            v["updatedAt"].as_str().unwrap_or_default().to_string(),
        )
    };
    let (a_attention, a_rank, a_updated) = key(a);
    let (b_attention, b_rank, b_updated) = key(b);
    if a_attention != b_attention {
        return a_attention;
    }
    if a_rank != b_rank {
        return a_rank < b_rank;
    }
    a_updated > b_updated
}

/// Paseo's `reasonFor` (`index.ts:285-293`), as Burrow's finish notices
/// say it, read with the target's `outcome` extra when it has one
/// (Burrow's, design-031 commit 26, of the turn the wait saw end), as Paseo
/// reads its stream: the turn failed, was cut off (`was canceled`), or
/// ended with its session (`was closed`).
fn reason(answer: &Value) -> &'static str {
    let last = &answer["final"];
    if last.is_null() {
        return "is unavailable";
    }
    // The agent as it is comes first, as in Paseo's order: a close or an
    // error after the turn the wait saw end is the news (Codex's M6b
    // review 21, Gemini's 11).
    let outcome = answer["outcome"]["kind"].as_str();
    let closed = last["status"] == "closed"
        || matches!(outcome, Some("session_closed" | "undelivered"))
        || (outcome == Some("canceled") && answer["outcome"]["cause"] == "retired");
    if closed {
        return "was closed";
    }
    if answer["status"] == "error" || outcome == Some("failed") {
        return "errored";
    }
    if answer["status"] == "permission" {
        return "needs permission";
    }
    if outcome == Some("canceled") {
        return "was canceled";
    }
    "finished"
}

/// A pause point for tests: returns at once unless a test armed `point`,
/// then waits there with this runtime thread's other tasks handed on.
fn pause(barriers: &Barriers, point: &str) {
    if barriers.armed(point) {
        tokio::task::block_in_place(|| barriers.hit(point));
    }
}

/// Waits for the target to settle on its host, and tells the sender,
/// through its Burrow, until it has been told, is gone, or a newer route of
/// the pair took over (Paseo's `run`, `index.ts:393-511`, for a child on
/// another host: its pending work is none this host can see, so the first
/// settling ends the route).
async fn follow(apply: mpsc::UnboundedSender<Apply>, barriers: Barriers, mut route: Route) {
    // The turn that asked for a permission Reef told: what follows is
    // asked of that turn, so its end is heard however it ends while Reef
    // waits to ask again (Codex's M6c review 13). Kept with the route, so a
    // restart asks of it too (Codex's M7 review 18).
    let mut asking: Option<String> = route.asking.clone();
    loop {
        // What a stop left unsaid is said as it was seen.
        let kept = route.observed.take();
        let answer = loop {
            if let Some(observed) = &kept {
                break observed.clone();
            }
            match link(&apply, &route.target_host).await {
                LinkNow::Gone => break json!({"status": "error", "final": null}),
                LinkNow::Down => tokio::time::sleep(RETRY).await,
                LinkNow::Up(client) => {
                    // The target as a whole, as Paseo observes an agent on
                    // another host: its host first lets what is queued for
                    // it go (`waitForDispatch`).
                    let mut ask = json!({"type": "wait_for_finish_request",
                                         "agentId": route.target_agent_id, "timeoutMs": WAIT_MS});
                    if let Some(turn) = &asking {
                        ask["turnId"] = turn.clone().into();
                    }
                    let within = Duration::from_millis(WAIT_MS) + Duration::from_secs(30);
                    match guarded_with_timeout(&client, ask, within).await {
                        Ok(answer) if answer["status"] == "timeout" => {}
                        Ok(answer) => break answer,
                        Err(_) => tokio::time::sleep(RETRY).await,
                    }
                }
            }
            // A route replaced, or ended, while its target could not be
            // asked stops asking (Gemini's M6c review 7, Codex's 23).
            if !standing(&apply, &route).await.0 {
                return;
            }
        };
        // The turn it asked of was cut off for a prompt that took its
        // place: the target runs on, and is followed as a whole again (not
        // an end, Paseo's `isTerminal`, `observation-stream.ts:17-23`;
        // Gemini's M7 review 14).
        let outcome = &answer["outcome"];
        let replaced = outcome["kind"] == "canceled" && outcome["cause"] == "replaced";
        if asking.is_some() && replaced && kept.is_none() {
            asking = None;
            continue;
        }
        // For tests: the target's answer is in, and nothing is decided yet.
        pause(&barriers, "notice-answer");
        let reason = reason(&answer);
        let mut notices: Vec<(String, Value)> = Vec::new();
        if reason == "needs permission" {
            // Only a running turn's: one asked with no turn running is the
            // agent's as a whole.
            let running = answer["final"]["activeTurn"]["turnId"].as_str();
            asking = running
                .filter(|running| answer["turnId"].as_str() == Some(*running))
                .map(str::to_string);
            let pending: Vec<Value> = (answer["final"]["pendingPermissions"].as_array())
                .cloned()
                .unwrap_or_default();
            for request in pending {
                let id = request["id"].as_str().unwrap_or_default().to_string();
                if !id.is_empty() && !route.told.contains(&id) {
                    let notice_id = format!("{}:permission:{id}", route.route_id);
                    notices.push((notice_id, request));
                }
            }
            if notices.is_empty() {
                tokio::time::sleep(PERMISSION_POLL).await;
                // A route replaced while it waits stops asking (Codex's
                // M6b review 22).
                if !standing(&apply, &route).await.0 {
                    return;
                }
                continue;
            }
        } else {
            notices.push((format!("{}:final", route.route_id), Value::Null));
            // Decided once no newer prompt of the pair waits for its host's
            // answer: one it takes replaces this route.
            if !decisions(&apply, &route).await {
                return;
            }
            // Kept before it is told: a restart tells this, not what a new
            // wait finds then.
            if kept.is_none() {
                observed(&apply, &route, &answer).await;
            }
        }
        // The turn that asks is kept before the sender hears of its
        // question: a restart then asks of it, not of whatever runs later
        // (Codex's M7b review 14).
        if reason == "needs permission" && route.asking != asking {
            route.asking = asking.clone();
            kept_asking(&apply, &route).await;
        }
        // For tests: the notice is about to be sent.
        pause(&barriers, "notice-claim");
        if !standing(&apply, &route).await.0 {
            return;
        }
        let title = (answer["final"]["title"].as_str())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&route.target_title)
            .to_string();
        for (notice_id, permission) in notices {
            let notice = json!({
                "type": FINISHED, "noticeId": notice_id, "routeId": route.route_id,
                "callerAgentId": route.caller_agent_id, "agentId": route.target_agent_id,
                "title": title, "serverId": route.target_server_id, "host": route.target_host,
                "reason": reason, "lastMessage": answer["lastMessage"], "permission": permission,
            });
            let told = tell(&apply, &route, notice).await;
            // For tests: the sender's Burrow has the notice, or is gone.
            pause(&barriers, "notice-delivered");
            match told {
                Told::Delivered => {}
                Told::Gone => {
                    let id = route.route_id.clone();
                    let _ = apply.send(Box::new(move |up: &mut Upstream| up.route_done(&id)));
                    return;
                }
                Told::Replaced => return,
            }
            if let Some(id) = permission["id"].as_str() {
                route.told.push(id.to_string());
            }
        }
        if reason != "needs permission" {
            let id = route.route_id.clone();
            let _ = apply.send(Box::new(move |up: &mut Upstream| up.route_done(&id)));
            return;
        }
        route.asking = asking.clone();
        let (id, told) = (route.route_id.clone(), route.told.clone());
        let asked = asking.clone();
        let told = move |up: &mut Upstream| up.route_told(&id, told, asked);
        let _ = apply.send(Box::new(told));
    }
}

enum Told {
    Delivered,
    /// The sender, or its host, is gone: nothing more to tell.
    Gone,
    /// A newer route of the pair took over.
    Replaced,
}

/// Paseo's retry delay: a second, doubling, at most five (`index.ts:240-250`).
fn retry_delay(attempt: u32) -> Duration {
    let ms = 1000u64.saturating_mul(1 << attempt.min(3));
    Duration::from_millis(ms.min(5000))
}

/// Sends a notice to the sender's Burrow until it has it, the sender is
/// gone, or the route is replaced: a refusal (a full queue, say) is tried
/// again, as Paseo tries its delivery again (`index.ts:490-507`).
async fn tell(apply: &mpsc::UnboundedSender<Apply>, route: &Route, notice: Value) -> Told {
    let mut attempt = 0;
    loop {
        match link(apply, &route.source_host).await {
            LinkNow::Gone => return Told::Gone,
            LinkNow::Down => {}
            LinkNow::Up(client) => {
                match guarded_with_timeout(&client, notice.clone(), Duration::from_secs(60)).await {
                    Ok(answer) if answer["delivered"] == true => return Told::Delivered,
                    Ok(answer) if answer["gone"] == true => return Told::Gone,
                    Ok(answer) if attempt == 0 => {
                        eprintln!(
                            "reef: retrying a routed notice for {}: {}",
                            route.source_host, answer["error"]
                        );
                    }
                    // Refused again, not connected, or an older Burrow.
                    Ok(_) | Err(_) => {}
                }
            }
        }
        tokio::time::sleep(retry_delay(attempt)).await;
        attempt += 1;
        if !standing(apply, route).await.0 {
            return Told::Replaced;
        }
    }
}

async fn wait_routing_off(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if !*rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn link_still_live(link: &Option<(Arc<AtomicU64>, u64)>) -> bool {
    link.as_ref()
        .is_none_or(|(epoch, expected)| epoch.load(Ordering::SeqCst) == *expected)
}

async fn wait_link_gone(
    link: Option<(Arc<AtomicU64>, u64)>,
    moved: Option<Arc<tokio::sync::Notify>>,
) {
    let (Some((epoch, expected)), Some(moved)) = (link, moved) else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        let notified = moved.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if epoch.load(Ordering::SeqCst) != expected {
            return;
        }
        notified.await;
    }
}

/// Estimates the serialized JSON byte size of `value` without allocating,
/// returning `None` as soon as it exceeds `max`.
fn json_size_within(value: &Value, max: usize) -> Option<usize> {
    fn walk(value: &Value, max: usize, total: &mut usize) -> bool {
        let add = match value {
            Value::Null => 4,
            Value::Bool(true) => 4,
            Value::Bool(false) => 5,
            Value::Number(n) => n.to_string().len(),
            Value::String(s) => s.len() + 2,
            Value::Array(items) => {
                *total += 2 + items.len().saturating_sub(1);
                if *total > max {
                    return false;
                }
                return items.iter().all(|item| walk(item, max, total));
            }
            Value::Object(map) => {
                *total += 2 + map.len().saturating_sub(1);
                if *total > max {
                    return false;
                }
                return map.iter().all(|(k, v)| {
                    *total += k.len() + 3;
                    *total <= max && walk(v, max, total)
                });
            }
        };
        *total += add;
        *total <= max
    }
    let mut total = 0;
    walk(value, max, &mut total).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clients_tool_timeout_is_capped_at_the_daemons_longest_wait() {
        // No timeout, or one the client did not give as milliseconds: the
        // Reef's 20 seconds.
        assert_eq!(tool_within(&json!({})), TOOL_WITHIN);
        assert_eq!(tool_within(&json!({"timeoutMs": "soon"})), TOOL_WITHIN);
        // A waiting tool passes its own, up to the daemon's longest wait.
        assert_eq!(
            tool_within(&json!({"timeoutMs": 5000})),
            Duration::from_millis(5000)
        );
        assert_eq!(
            tool_within(&json!({"timeoutMs": 86_400_000})),
            TOOL_WITHIN_MAX
        );
        assert_eq!(
            tool_within(&json!({"timeoutMs": 86_400_000 * 10})),
            TOOL_WITHIN_MAX
        );
    }

    #[test]
    fn a_pair_of_agents_is_held_to_its_rate() {
        let mut routes = Routes::default();
        for _ in 0..RATE_LIMIT {
            assert!(routes.allow("a", "b"));
        }
        assert!(!routes.allow("a", "b"));
        assert!(routes.allow("a", "c"), "another pair has its own count");
    }

    #[test]
    fn the_reason_follows_how_the_wait_ended() {
        let wait = |status: &str, last: Value| json!({"status": status, "final": last});
        assert_eq!(reason(&wait("idle", json!({"status": "idle"}))), "finished");
        assert_eq!(
            reason(&wait("error", json!({"status": "error"}))),
            "errored"
        );
        assert_eq!(
            reason(&wait("permission", json!({"status": "running"}))),
            "needs permission"
        );
        assert_eq!(
            reason(&wait("idle", json!({"status": "closed"}))),
            "was closed"
        );
        assert_eq!(reason(&wait("error", Value::Null)), "is unavailable");
    }

    /// With Burrow's `outcome` extra, the turn that ended says how, as
    /// Paseo's stream does: cut off is `was canceled`, or `was closed` when
    /// its session was let go of.
    #[test]
    fn a_turn_cut_off_says_how() {
        let ended = |outcome: Value| {
            json!({"status": "idle", "final": {"status": "idle"}, "turnId": "t1",
                   "outcome": outcome})
        };
        let replaced = json!({"kind": "canceled", "cause": "replaced", "by": "m2"});
        assert_eq!(reason(&ended(replaced)), "was canceled");
        let stopped = json!({"kind": "canceled", "cause": "stop"});
        assert_eq!(reason(&ended(stopped)), "was canceled");
        let retired = json!({"kind": "canceled", "cause": "retired"});
        assert_eq!(reason(&ended(retired)), "was closed");
        assert_eq!(reason(&ended(json!({"kind": "completed"}))), "finished");
    }

    /// Codex's M6b review 21, Gemini's 11: the agent as it is comes first,
    /// as in Paseo's `reasonFor`: a close or an error after a turn that
    /// completed is the news, not that turn.
    #[test]
    fn a_close_or_an_error_comes_before_a_completed_turn() {
        let completed = |status: &str, last: &str| {
            json!({"status": status, "final": {"status": last}, "turnId": "t1",
                   "outcome": {"kind": "completed"}})
        };
        assert_eq!(reason(&completed("idle", "closed")), "was closed");
        assert_eq!(reason(&completed("error", "error")), "errored");
        assert_eq!(reason(&completed("idle", "idle")), "finished");
    }

    #[test]
    fn retries_wait_as_paseos_do() {
        let delays: Vec<u64> = (0..6).map(|n| retry_delay(n).as_millis() as u64).collect();
        assert_eq!(delays, [1000, 2000, 4000, 5000, 5000, 5000]);
    }

    /// A host for [`fleet_of`]: its name, server id, reported hostname, and
    /// agents as (id, title).
    type Seed<'a> = (&'a str, &'a str, &'a str, &'a [(&'a str, &'a str)]);

    /// An upstream with `hosts`.
    async fn fleet_of(hosts: &[Seed<'_>]) -> Upstream {
        let (events, _events) = mpsc::channel(8);
        let (apply, _apply) = mpsc::unbounded_channel();
        let configs = (hosts.iter())
            .map(|(name, ..)| fleet::HostConfig {
                id: host_id(name),
                name: name.to_string(),
                endpoint: None,
                password: None,
            })
            .collect();
        let mut up = Upstream::new(configs, "cid_test".into(), events, apply);
        for (host, (_, server_id, hostname, agents)) in up.fleet.hosts.iter_mut().zip(hosts) {
            host.server = Some(paseo_client::ServerInfo {
                server_id: server_id.to_string(),
                hostname: hostname.to_string(),
                ..Default::default()
            });
            for (id, title) in *agents {
                host.directory.agents.insert(
                    id.to_string(),
                    paseo_client::proto::Agent {
                        id: id.to_string(),
                        title: Some(title.to_string()),
                        ..Default::default()
                    },
                );
            }
        }
        up
    }

    /// Codex's M6b review 26 and 4: an older Reef kept one route a prompt;
    /// opened again, a pair has one, its newest, as Paseo's restart makes a
    /// key's subscriptions one watch, and one a stop left waiting for its
    /// host's answer is kept, as maybe taken.
    #[tokio::test]
    async fn routes_left_by_a_stop_are_one_a_pair() {
        let token = crate::config::new_token().unwrap();
        let dir = std::env::temp_dir().join(format!("reef-routes-{token}"));
        std::fs::create_dir_all(&dir).unwrap();
        let route = |id: &str, caller: &str, pending: bool| Route {
            route_id: id.into(),
            source_host: "a".into(),
            caller_agent_id: caller.into(),
            target_host: "b".into(),
            target_agent_id: "t".into(),
            target_title: "T".into(),
            target_server_id: "srv_b".into(),
            message_id: Some(id.into()),
            turn_id: None,
            told: Vec::new(),
            asking: None,
            pending,
            observed: None,
        };
        let saved = vec![
            route("r1", "c1", false),
            route("r2", "c2", false),
            route("r3", "c1", true),
        ];
        crate::config::write_json(&dir.join(FILE), &saved).unwrap();
        let mut up = fleet_of(&[]).await;
        up.open_routes(Some(&dir));
        let kept: Vec<(&str, bool)> = (up.routes.under_way.iter())
            .map(|r| (r.route_id.as_str(), r.pending))
            .collect();
        assert_eq!(kept, [("r2", false), ("r3", false)]);
        let on_disk: Vec<Route> = crate::config::read_json(&dir.join(FILE)).unwrap();
        assert_eq!(on_disk.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_fleets_list_is_the_merge_of_the_hosts_lists() {
        let item = |id: &str, status: &str, updated: Option<&str>, attention: bool| {
            let mut item = json!({"id": id, "status": status, "requiresAttention": attention});
            if let Some(updated) = updated {
                item["updatedAt"] = updated.into();
            }
            item
        };
        // With times: attention first, then the status, then the newest —
        // whichever host it is on.
        let a = vec![
            item("a-ask", "running", Some("2026-11-08T10:00:00Z"), true),
            item("a-run", "running", Some("2026-11-08T09:00:00Z"), false),
            item("a-idle", "idle", Some("2026-11-08T09:30:00Z"), false),
        ];
        let b = vec![
            item("b-run", "running", Some("2026-11-08T09:45:00Z"), false),
            item("b-idle", "idle", Some("2026-11-08T09:50:00Z"), false),
        ];
        let merged = merge_listed(vec![a, b]);
        let ids = |merged: &[Value]| -> Vec<String> {
            (merged.iter())
                .map(|v| v["id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            ids(&merged),
            vec!["a-ask", "b-run", "a-run", "b-idle", "a-idle"]
        );
        // Compact items have no times: their own order stands, and the
        // equal ones take turns, host by host.
        let a = vec![
            item("a-1", "idle", None, true),
            item("a-2", "running", None, false),
        ];
        let b = vec![
            item("b-1", "idle", None, true),
            item("b-2", "running", None, false),
            item("b-3", "idle", None, false),
        ];
        assert_eq!(
            ids(&merge_listed(vec![a, b])),
            vec!["a-1", "b-1", "a-2", "b-2", "b-3"]
        );
        // One host alone is its own list, in the order its host gave it.
        let one = vec![
            item("x-1", "running", Some("2026-11-08T09:00:00Z"), false),
            item("x-2", "idle", Some("2026-11-08T08:00:00Z"), false),
        ];
        assert_eq!(ids(&merge_listed(vec![one])), vec!["x-1", "x-2"]);
        assert_eq!(merge_listed(Vec::new()), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn a_host_is_found_by_name_server_id_or_reported_hostname_in_any_case() {
        let up = fleet_of(&[
            ("buildbox", "srv_build", "ci.example.com", &[]),
            ("devbox", "srv_dev", "Sam-Laptop", &[]),
            // A reported hostname that is another host's name does not win.
            ("spare", "srv_spare", "buildbox", &[]),
        ])
        .await;
        let names = |key: &str| -> Vec<String> {
            (up.hosts_named(key).iter())
                .map(|host| host.name().to_string())
                .collect()
        };
        assert_eq!(names("devbox"), ["devbox"]);
        assert_eq!(names("DevBox"), ["devbox"]);
        assert_eq!(names("SRV_DEV"), ["devbox"]);
        assert_eq!(names(" sam-laptop "), ["devbox"]);
        assert_eq!(names("ci.example.com"), ["buildbox"]);
        assert_eq!(names("buildbox"), ["buildbox"]);
        assert!(names("nowhere").is_empty());
        assert!(names("").is_empty() && names("  ").is_empty());
    }

    #[tokio::test]
    async fn an_agent_is_looked_for_only_on_the_host_a_caller_names() {
        let up = fleet_of(&[
            (
                "buildbox",
                "srv_build",
                "ci.example.com",
                &[("agent-1111111", "worker"), ("agent-2222222", "docs")],
            ),
            (
                "devbox",
                "srv_dev",
                "sam-laptop",
                &[("agent-3333333", "Worker")],
            ),
            ("spare", "srv_spare", "spare", &[]),
        ])
        .await;
        let found = |key: &str, server: Option<&str>| {
            up.find_agent(key, server)
                .ok()
                .map(|(host, agent)| (host, agent.id))
        };
        let refused = |key: &str, server: Option<&str>| {
            let refusal = up.find_agent(key, server).unwrap_err();
            (refusal.code, refusal.error)
        };

        // On no host named, the name is on two: which one is not guessed.
        assert_eq!(refused("worker", None).0, code::AMBIGUOUS);
        // Where it is named, only that host is looked at, whichever way.
        for server in ["devbox", "SRV_DEV", "Sam-Laptop"] {
            assert_eq!(
                found("worker", Some(server)),
                Some(("devbox".into(), "agent-3333333".into())),
                "{server}"
            );
        }
        assert_eq!(
            found("WORKER", Some("srv_build")),
            Some(("buildbox".into(), "agent-1111111".into()))
        );
        // By id too, but only on that host: another's agent is not found there.
        assert_eq!(
            found("agent-2222222", Some("buildbox")),
            Some(("buildbox".into(), "agent-2222222".into()))
        );
        assert_eq!(
            refused("agent-2222222", Some("devbox")),
            (
                code::NOT_FOUND,
                "No agent on devbox goes by agent-2222222.".to_string()
            )
        );
        assert_eq!(
            refused("worker", Some("spare")),
            (
                code::NOT_FOUND,
                "No agent on spare goes by worker.".to_string()
            )
        );
        // A host that is not one of the fleet's.
        assert_eq!(
            refused("worker", Some("srv_nowhere")),
            (
                code::NOT_FOUND,
                "No host in the fleet is srv_nowhere.".to_string()
            )
        );
        // As before without a host: an agent found anywhere.
        assert_eq!(
            found("docs", None),
            Some(("buildbox".into(), "agent-2222222".into()))
        );
        assert_eq!(
            refused("nobody", None),
            (
                code::NOT_FOUND,
                "No agent in the fleet goes by nobody.".to_string()
            )
        );
    }

    #[tokio::test]
    async fn an_unknown_agent_is_not_missing_while_a_host_is_down() {
        let mut up = fleet_of(&[
            ("alpha", "srv_a", "a.example", &[("agent-1111111", "here")]),
            ("halt", "srv_h", "h.example", &[]),
        ])
        .await;
        up.fleet.hosts[0].connection = fleet::Connection::Online;
        up.fleet.hosts[0].directory.agents_hydrated = true;
        up.fleet.hosts[1].connection = fleet::Connection::Offline("closed".into());

        let missed = up.find_agent("agt_missing", None).unwrap_err();
        let told = up.while_unready("agt_missing", None, missed);
        assert_eq!(told.code, code::HOST_OFFLINE);
        assert_eq!(
            told.error,
            "Agent agt_missing not found on the hosts that are connected; 1 host is offline or reconnecting (halt); try again shortly."
        );

        // Online, but its agent list has not landed.
        up.fleet.hosts[1].connection = fleet::Connection::Online;
        up.fleet.hosts[1].directory.agents_hydrated = false;
        let missed = up.find_agent("agt_missing", None).unwrap_err();
        let told = up.while_unready("agt_missing", None, missed);
        assert_eq!(told.code, code::HOST_OFFLINE);
        assert!(told.error.contains("(halt)"), "{}", told.error);

        // Both loaded: the agent really is not in the fleet.
        up.fleet.hosts[1].directory.agents_hydrated = true;
        let missed = up.find_agent("agt_missing", None).unwrap_err();
        let told = up.while_unready("agt_missing", None, missed);
        assert_eq!(told.code, code::NOT_FOUND);
        assert_eq!(told.error, "No agent in the fleet goes by agt_missing.");

        // A host the fleet does not have stays not_found.
        let missed = up.find_agent("worker", Some("srv_nowhere")).unwrap_err();
        let told = up.while_unready("worker", Some("srv_nowhere"), missed);
        assert_eq!(told.code, code::NOT_FOUND);
        assert!(
            told.error.starts_with("No host in the fleet"),
            "{}",
            told.error
        );

        // The named host itself is reconnecting.
        up.fleet.hosts[1].connection = fleet::Connection::Connecting;
        let missed = up.find_agent("agt_missing", Some("halt")).unwrap_err();
        let told = up.while_unready("agt_missing", Some("halt"), missed);
        assert_eq!(told.code, code::HOST_OFFLINE);
        assert!(told.error.contains("(halt)"), "{}", told.error);

        up.fleet.hosts[0].connection = fleet::Connection::Offline("closed".into());
        up.fleet.hosts[1].connection = fleet::Connection::Offline("closed".into());
        let missed = up.find_agent("agt_missing", None).unwrap_err();
        let told = up.while_unready("agt_missing", None, missed);
        assert_eq!(
            told.error,
            "Agent agt_missing not found on the hosts that are connected; 2 hosts are offline or reconnecting (alpha, halt); try again shortly."
        );
    }

    #[test]
    fn a_full_agent_id_is_hex_in_paseos_groups_and_a_prefix_is_not() {
        assert!(is_full_agent_id("01234567-89ab-cdef-0123-456789abcdef"));
        assert!(is_full_agent_id("01234567-89AB-CDEF-0123-456789ABCDEF"));
        assert!(!is_full_agent_id("01234567-89ab-cdef-0123-456789abcde"));
        assert!(!is_full_agent_id("0123456789abcdef0123456789abcdef"));
        assert!(!is_full_agent_id("agt_h_asks"));
        assert!(!is_full_agent_id("builder"));
    }

    #[tokio::test]
    async fn a_host_that_stayed_silent_is_named_like_one_that_is_offline() {
        let mut up = fleet_of(&[
            ("alpha", "srv_a", "a.example", &[]),
            ("halt", "srv_h", "h.example", &[]),
        ])
        .await;
        for host in &mut up.fleet.hosts {
            host.connection = fleet::Connection::Online;
            host.directory.agents_hydrated = true;
        }
        let key = "01234567-89ab-cdef-0123-456789abcdef";
        let missed = up.find_agent(key, None).unwrap_err();
        let told = up.not_ready(key, None, missed, &["halt".to_string()]);
        assert_eq!(told.code, code::HOST_OFFLINE);
        assert_eq!(
            told.error,
            format!(
                "Agent {key} not found on the hosts that are connected; 1 host is offline or reconnecting (halt); try again shortly."
            )
        );
    }

    #[tokio::test]
    async fn wait_link_gone_wakes_on_epoch_bump_without_polling() {
        let epoch = Arc::new(AtomicU64::new(1));
        let moved = Arc::new(tokio::sync::Notify::new());

        // Already bumped: returns at once.
        tokio::time::timeout(
            Duration::from_millis(50),
            wait_link_gone(Some((epoch.clone(), 0)), Some(moved.clone())),
        )
        .await
        .expect("already moved returns immediately");

        // Wakes promptly when bumped and notified.
        let waiter = tokio::spawn(wait_link_gone(
            Some((epoch.clone(), 1)),
            Some(moved.clone()),
        ));
        tokio::task::yield_now().await;
        let started = tokio::time::Instant::now();
        epoch.store(2, Ordering::SeqCst);
        moved.notify_waiters();
        tokio::time::timeout(Duration::from_millis(50), waiter)
            .await
            .expect("woke promptly on notify")
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(50));

        // Missing link stays pending.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), wait_link_gone(None, None))
                .await
                .is_err()
        );
    }
}
