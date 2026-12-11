//! The Reef that routes for this Burrow: how its agents reach agents on
//! other hosts ([`burrow_protocol::routing`]). A Reef connects as a client
//! like any other and says whether its owner lets it route; Burrow asks the
//! most recent one that does. Without one, an agent elsewhere is out of
//! reach, and [`Reach`] says why in words an agent can act on.
//!
//! The switch is not a lock: Burrow has no passwords, so anything that
//! reaches this Burrow can prompt its agents, routed or not.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use burrow_protocol::envelope::session;
use burrow_protocol::routing::{REQUEST, code};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::agent_requests::Late;

/// How long a Reef has to answer.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(30);

struct Link {
    connection: u64,
    tx: Late,
    reef: String,
    on: bool,
    /// What it offers of Find (its `/api/settings`' `search`), when it
    /// says: [`burrow_protocol::routing::ROUTER`]'s `find`.
    find: Option<Value>,
    /// When it last said so: the latest wins.
    order: u64,
}

struct Waiting {
    connection: u64,
    reply: oneshot::Sender<Result<Value, Refused>>,
}

#[derive(Default)]
struct Inner {
    links: Vec<Link>,
    waiting: HashMap<String, Waiting>,
    next: u64,
}

pub struct Router {
    inner: Mutex<Inner>,
    find_changed: tokio::sync::watch::Sender<u64>,
}

impl Default for Router {
    fn default() -> Self {
        let (find_changed, _) = tokio::sync::watch::channel(0);
        Self {
            inner: Mutex::default(),
            find_changed,
        }
    }
}

fn find_tools_state(links: &[Link]) -> (bool, bool) {
    let offer = links
        .iter()
        .filter(|l| l.on)
        .max_by_key(|l| (l.find.is_some(), l.order))
        .and_then(|l| l.find.as_ref());
    (
        offer.is_some(),
        offer.is_some_and(|find| find["ask"] == true),
    )
}

/// Whether agents here can reach other hosts now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// No Reef is connected.
    NoReef,
    /// A Reef is, and its owner has not turned routing on.
    Off,
    On,
}

/// A Reef's refusal, or why it could not be asked.
#[derive(Debug, Clone, PartialEq)]
pub struct Refused {
    /// One of [`code`]'s, or `unreachable`.
    pub code: String,
    pub error: String,
    pub detail: Value,
}

impl Refused {
    fn unreachable(error: &str) -> Self {
        Self {
            code: "unreachable".into(),
            error: error.into(),
            detail: Value::Null,
        }
    }
}

impl Router {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A Reef on `connection` says whether it routes, and what it offers of
    /// Find.
    pub fn announce(&self, connection: u64, tx: &Late, reef: &str, on: bool, find: Option<Value>) {
        let changed = {
            let mut inner = self.lock();
            let before = find_tools_state(&inner.links);
            inner.next += 1;
            let order = inner.next;
            inner.links.retain(|l| l.connection != connection);
            inner.links.push(Link {
                connection,
                tx: tx.clone(),
                reef: reef.to_string(),
                on,
                find,
                order,
            });
            tracing::info!(reef, on, "a Reef says whether it routes for this host");
            find_tools_state(&inner.links) != before
        };
        if changed {
            self.find_changed.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    pub fn subscribe_find_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.find_changed.subscribe()
    }

    /// What the latest routing-enabled Reef connected offers of Find (preferring
    /// one that announced Find): `None` with no routing-enabled Reef, or none
    /// offering Find.
    pub fn find_offer(&self) -> Option<Value> {
        let inner = self.lock();
        (inner.links.iter())
            .filter(|l| l.on)
            .max_by_key(|l| (l.find.is_some(), l.order))
            .and_then(|l| l.find.clone())
    }

    /// Whether any Reef is connected.
    pub fn has_reef(&self) -> bool {
        !self.lock().links.is_empty()
    }

    /// The connection closed: its Reef no longer routes, and what waited
    /// on it is told so.
    pub fn gone(&self, connection: u64) {
        let changed = {
            let mut inner = self.lock();
            let before = find_tools_state(&inner.links);
            inner.links.retain(|l| l.connection != connection);
            let dropped: Vec<String> = (inner.waiting.iter())
                .filter(|(_, w)| w.connection == connection)
                .map(|(id, _)| id.clone())
                .collect();
            for id in dropped {
                if let Some(waiting) = inner.waiting.remove(&id) {
                    let _ = (waiting.reply).send(Err(Refused::unreachable(
                        "The Reef's connection to this host closed before it answered.",
                    )));
                }
            }
            find_tools_state(&inner.links) != before
        };
        if changed {
            self.find_changed.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    /// Whether the client on `connection` is a Reef that routes now.
    pub fn routes_for(&self, connection: u64) -> bool {
        (self.lock().links.iter()).any(|l| l.connection == connection && l.on)
    }

    pub fn reach(&self) -> Reach {
        let inner = self.lock();
        if inner.links.iter().any(|l| l.on) {
            Reach::On
        } else if inner.links.is_empty() {
            Reach::NoReef
        } else {
            Reach::Off
        }
    }

    /// Asks the latest Reef that routes to do `op`; its result, or why not.
    pub async fn ask(&self, op: &str, args: Value) -> Result<Value, Refused> {
        self.ask_within(op, args, true, false, ANSWER_WITHIN).await
    }

    /// Asks the latest Reef connected to do `op`, whether it routes or not,
    /// waiting up to `within`.
    pub async fn ask_any(&self, op: &str, args: Value, within: Duration) -> Result<Value, Refused> {
        self.ask_within(op, args, false, false, within).await
    }

    /// Asks the latest routing-enabled Reef (preferring one offering Find)
    /// to do `op`, waiting up to `within`.
    pub async fn ask_find(
        &self,
        op: &str,
        args: Value,
        within: Duration,
    ) -> Result<Value, Refused> {
        self.ask_within(op, args, true, true, within).await
    }

    async fn ask_within(
        &self,
        op: &str,
        mut args: Value,
        routing: bool,
        prefer_find: bool,
        within: Duration,
    ) -> Result<Value, Refused> {
        let request_id = format!("route_{}", uuid::Uuid::new_v4());
        let rx = {
            let mut inner = self.lock();
            let link = (inner.links.iter())
                .filter(|l| l.on || !routing)
                .max_by_key(|l| (prefer_find && l.find.is_some(), l.order));
            let Some(link) = link else {
                return Err(match inner.links.is_empty() {
                    true => Refused::unreachable("No Reef is connected."),
                    false => Refused {
                        code: code::OFF.into(),
                        error: "Routing is off in this fleet's Reef.".into(),
                        detail: Value::Null,
                    },
                });
            };
            args["requestId"] = request_id.clone().into();
            args["op"] = op.into();
            let connection = link.connection;
            tracing::debug!(reef = %link.reef, op, "asking the Reef");
            if link.tx.send(session(REQUEST, &args)).is_err() {
                return Err(Refused::unreachable("The Reef's connection is closing."));
            }
            let (reply, rx) = oneshot::channel();
            inner
                .waiting
                .insert(request_id.clone(), Waiting { connection, reply });
            rx
        };
        struct RemoveOnDrop<'a> {
            router: &'a Router,
            request_id: String,
        }
        impl Drop for RemoveOnDrop<'_> {
            fn drop(&mut self) {
                self.router.lock().waiting.remove(&self.request_id);
            }
        }
        let _guard = RemoveOnDrop {
            router: self,
            request_id: request_id.clone(),
        };
        let answer = tokio::time::timeout(within, rx).await;
        match answer {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(Refused::unreachable(
                "The Reef went away before it answered.",
            )),
            Err(_) => Err(Refused::unreachable(&format!(
                "The Reef did not answer within {} seconds.",
                within.as_secs()
            ))),
        }
    }

    /// A Reef's answer (`burrow.fleet.response`).
    pub fn answered(&self, message: &Value) {
        let Some(id) = message["requestId"].as_str() else {
            return;
        };
        let Some(waiting) = self.lock().waiting.remove(id) else {
            return;
        };
        let answer = if message["ok"] == true {
            Ok(message["result"].clone())
        } else {
            Err(Refused {
                code: (message["code"].as_str()).unwrap_or("refused").to_string(),
                error: (message["error"].as_str())
                    .unwrap_or("The Reef refused.")
                    .to_string(),
                detail: message["detail"].clone(),
            })
        };
        let _ = waiting.reply.send(answer);
    }
}

/// What an agent is told when `key` is not on this host and it cannot be
/// routed, or the Reef could not route it.
pub fn not_here(key: &str, reach: &Reach, refused: Option<&Refused>) -> String {
    match (reach, refused) {
        (Reach::NoReef, _) => format!(
            "Agent {key} is not on this host, and no Reef is connected to route it: give its host (`burrow send --host`), or connect this host to a Reef."
        ),
        (Reach::Off, _) => off(key),
        (Reach::On, Some(refused)) if refused.code == code::OFF => off(key),
        (Reach::On, Some(refused)) if refused.code == code::AMBIGUOUS => {
            let lines: Vec<String> = (refused.detail["candidates"].as_array().into_iter())
                .flatten()
                .map(|c| {
                    format!(
                        "- {} ({}) on {}, {}",
                        c["agentId"].as_str().unwrap_or_default(),
                        c["title"].as_str().unwrap_or_default(),
                        c["host"].as_str().unwrap_or_default(),
                        c["status"].as_str().unwrap_or_default()
                    )
                })
                .collect();
            format!(
                "More than one agent in the fleet goes by \"{key}\"; send again with one of these ids:\n{}",
                lines.join("\n")
            )
        }
        (Reach::On, Some(refused)) if refused.code == code::NOT_FOUND => {
            format!("Agent {key} not found on this host or any other in the fleet.")
        }
        (Reach::On, Some(refused)) => format!("Agent {key} is on another host: {}", refused.error),
        (Reach::On, None) => format!("Agent {key} not found"),
    }
}

/// What an agent is told when a prompt names the agent `key` on host
/// `server`, which is not this host (`this`), and the Reef cannot, or did
/// not, route it there.
pub fn not_there(
    key: &str,
    server: &str,
    this: &str,
    reach: &Reach,
    refused: Option<&Refused>,
) -> String {
    match (reach, refused) {
        // The Reef's words say which is missing, the host or its agent.
        (Reach::On, Some(refused)) if refused.code == code::NOT_FOUND => refused.error.clone(),
        (Reach::On, Some(refused)) if refused.code == code::AMBIGUOUS => {
            not_here(key, reach, Some(refused))
        }
        _ => host_not_here(server, this, reach, refused),
    }
}

/// What an agent is told when a host tool names `server`, which is not
/// this host (`this`), and the Reef cannot, or did not, run it there.
pub fn host_not_here(server: &str, this: &str, reach: &Reach, refused: Option<&Refused>) -> String {
    match (reach, refused) {
        (Reach::On, Some(refused)) if refused.code == code::NOT_FOUND => format!(
            "Host {server} is not one of this fleet's (list_hosts lists them); this host is {this}."
        ),
        (Reach::On, Some(refused)) if refused.code != code::OFF => {
            format!("Host {server}: {}", refused.error)
        }
        (Reach::On, _) => format!("Host {server}: {}", fleet_unreachable(&Reach::Off)),
        _ => format!(
            "Host {server} is not this host ({this}). {}",
            fleet_unreachable(reach)
        ),
    }
}

/// Why other hosts' agents are out of reach, and what would help.
pub fn fleet_unreachable(reach: &Reach) -> String {
    match reach {
        Reach::NoReef => "Other hosts are reached through a Reef, and none is connected to this host: connect it to a Reef, or give the host (`burrow --host`).".into(),
        _ => "Messaging agents on other hosts is off in this fleet's Reef, so other hosts' agents are out of reach from here: turn it on in crusteo's or Skiff's settings, or give the host (`burrow --host`).".into(),
    }
}

fn off(key: &str) -> String {
    format!(
        "Agent {key} is not on this host. Messaging agents on other hosts is off in this fleet's Reef: turn it on in crusteo's or Skiff's settings, or give its host (`burrow send --host`)."
    )
}

/// The answer to a [`burrow_protocol::routing::FINISHED`] request.
pub fn finished_answer(
    request_id: &str,
    delivered: bool,
    gone: bool,
    error: Option<String>,
) -> Value {
    session(
        burrow_protocol::routing::FINISHED_RESPONSE,
        json!({"requestId": request_id, "delivered": delivered, "gone": gone, "error": error}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn the_latest_reef_that_routes_is_asked_and_its_answer_returned() {
        let router = Router::default();
        assert_eq!(router.reach(), Reach::NoReef);
        let (off_tx, _off_rx) = mpsc::unbounded_channel();
        router.announce(1, &off_tx, "reef-a", false, None);
        assert_eq!(router.reach(), Reach::Off);
        let refused = router.ask("route_prompt", json!({})).await.unwrap_err();
        assert_eq!(refused.code, code::OFF);
        assert!(not_here("abc1234", &router.reach(), None).contains("off in this fleet's Reef"));

        let (tx, mut rx) = mpsc::unbounded_channel();
        router.announce(2, &tx, "reef-b", true, None);
        assert_eq!(router.reach(), Reach::On);
        let ask = router.ask("route_prompt", json!({"targetAgentId": "x"}));
        let answer = async {
            let frame = rx.recv().await.unwrap();
            let payload = &frame["message"]["payload"];
            assert_eq!(frame["message"]["type"], REQUEST);
            assert_eq!(payload["op"], "route_prompt");
            router.answered(&json!({"requestId": payload["requestId"], "ok": true,
                                    "result": {"disposition": "started"}}));
        };
        let (asked, ()) = tokio::join!(ask, answer);
        assert_eq!(asked.unwrap()["disposition"], "started");

        // A connection that closes fails what waits on it.
        let ask = router.ask("route_prompt", json!({}));
        let close = async {
            rx.recv().await.unwrap();
            router.gone(2);
        };
        let (asked, ()) = tokio::join!(ask, close);
        assert_eq!(asked.unwrap_err().code, "unreachable");
        assert_eq!(router.reach(), Reach::Off);
        router.gone(1);
        assert_eq!(router.reach(), Reach::NoReef);
    }

    #[test]
    fn a_prompt_to_a_named_host_is_refused_in_words_about_that_host() {
        let refused = |code: &str, error: &str| Refused {
            code: code.into(),
            error: error.into(),
            detail: json!({"candidates": [{"agentId": "a1", "title": "worker",
                                            "host": "devbox", "status": "idle"}]}),
        };
        let told = |reach: &Reach, refused: Option<&Refused>| {
            not_there("worker", "devbox", "srv_here", reach, refused)
        };
        // No Reef, or routing off: that host is out of reach, and why.
        let none = told(&Reach::NoReef, None);
        assert!(
            none.contains("Host devbox is not this host (srv_here)"),
            "{none}"
        );
        assert!(none.contains("none is connected"), "{none}");
        assert!(told(&Reach::Off, None).contains("off in this fleet's Reef"));
        // The Reef's own words for a host or an agent it did not find.
        let missing = refused(code::NOT_FOUND, "No agent on devbox goes by worker.");
        assert_eq!(
            told(&Reach::On, Some(&missing)),
            "No agent on devbox goes by worker."
        );
        // Two on that host: which, by id.
        let two = refused(code::AMBIGUOUS, "More than one agent goes by worker.");
        let two = told(&Reach::On, Some(&two));
        assert!(two.contains("- a1 (worker) on devbox, idle"), "{two}");
        // Anything else it refused, as one of that host's.
        let limited = refused(code::RATE_LIMITED, "Too many prompts.");
        assert_eq!(
            told(&Reach::On, Some(&limited)),
            "Host devbox: Too many prompts."
        );
    }

    #[tokio::test]
    async fn cancelling_an_ask_removes_its_waiting_entry() {
        let router = std::sync::Arc::new(Router::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        router.announce(1, &tx, "reef-a", true, Some(json!({ "ask": false })));
        let task = tokio::spawn({
            let router = router.clone();
            async move {
                let _ = router.ask("find", json!({})).await;
            }
        });
        let _ = rx.recv().await.unwrap();
        assert_eq!(router.lock().waiting.len(), 1);
        task.abort();
        let _ = task.await;
        assert_eq!(router.lock().waiting.len(), 0);
    }

    #[tokio::test]
    async fn dropping_ask_future_clears_waiting_map() {
        let router = std::sync::Arc::new(Router::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        router.announce(1, &tx, "reef-a", true, Some(json!({ "ask": false })));
        let mut fut = Box::pin(router.ask("find", json!({})));
        let polled = tokio::select! {
            biased;
            _ = &mut fut => false,
            frame = rx.recv() => frame.is_some(),
        };
        assert!(polled);
        assert_eq!(router.lock().waiting.len(), 1);
        drop(fut);
        assert_eq!(router.lock().waiting.len(), 0);
    }
}
