//! The host's queue (Paseo 0.19's `agent.queue.*`, north-star S2): what a
//! phone's message waits in while its agent is mid-turn. Reef keeps no
//! queue of its own. A message sent during a turn goes to the host with
//! `activeTurnBehavior: "queue"` and waits there, saved, across Reef and
//! host restarts; Steer and Drop on a waiting message are
//! `agent.queue.promote` and `agent.queue.withdraw`.
//!
//! What a phone sees under a conversation is the host's queue: Reef
//! subscribes to it (`agent.queue.sync`) for each conversation a phone has
//! open, keeps it current from `agent.queue.update`, syncs again from its
//! cursor after a missed update or a reconnect, and releases the
//! subscription when the conversation is let go. A host without the queue
//! (`agentMessageQueue`) shows none: a message sent during a turn steers
//! there, as Paseo's app does (owner, 2026-12-04: hosts get upgraded).

use std::sync::atomic::Ordering;
use std::time::Duration;

use fleet::prompt::Prompt;
use fleet::queue::{self as host_queue, Applied};
use serde_json::{Value, json};

use super::actions::Reply;
use super::{Upstream, guarded, guarded_with_timeout};
use crate::config::host_id;

/// The writes can wait on a busy host, as the other actions do.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a sync that failed waits before it is asked again.
const QUEUE_RETRY: Duration = Duration::from_secs(3);
/// How many updates of a host are kept while a sync's answer is on its
/// way, as the desktop keeps them.
const EARLY_UPDATES: usize = 64;

impl Upstream {
    /// Whether `host` keeps agents' queues.
    pub fn queues_on(&self, host: &str) -> bool {
        (self.fleet.host(&host_id(host))).is_some_and(|h| h.has(host_queue::FEATURE))
    }

    /// Subscribes to the queue of an open conversation's agent, from its
    /// cursor when Reef has one. Its answer replaces what Reef had. One sync
    /// at a time per conversation: one asked for while another is on its
    /// way goes once that one has landed, from the cursor it leaves, so an
    /// older answer never lands over a newer one (Gemini's M5 review 8).
    pub(super) fn subscribe_queue(&mut self, host: &str, agent: &str) {
        let key = (host.to_string(), agent.to_string());
        if !self.queues_on(host) {
            // A host that keeps no queue (now) shows none (Codex's M6
            // review 29).
            if let Some(session) = self.sessions.get_mut(&key)
                && session.queue != Default::default()
            {
                session.queue = Default::default();
                self.dirty_sessions.insert(key);
            }
            return;
        }
        let Some(link) = self.links.get(host).filter(|link| link.sync.online()) else {
            return;
        };
        let (client, epoch) = (link.client.clone(), link.epoch.load(Ordering::SeqCst));
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        if session.queue_syncing {
            session.queue_again = true;
            return;
        }
        session.queue_syncing = true;
        session.queue_sync += 1;
        let sync = session.queue_sync;
        let request = host_queue::sync_request(agent, session.queue.cursor());
        let reply = guarded(&client, request);
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let result = reply.await;
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                up.queue_synced(key, epoch, sync, result)
            }));
        });
    }

    fn queue_synced(
        &mut self,
        key: (String, String),
        epoch: u64,
        sync: u64,
        result: Result<Value, String>,
    ) {
        let subscription = (result.as_ref().ok())
            .and_then(|payload| payload["subscriptionId"].as_str())
            .map(str::to_string);
        let current = self.is_current(&key.0, epoch)
            && (self.sessions.get(&key)).is_some_and(|s| s.queue_sync == sync);
        if !current {
            // Let go of meanwhile, or overtaken: nobody needs its updates.
            if let Some(id) = &subscription {
                self.release_queue(&key.0, id);
            }
            return;
        }
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        session.queue_syncing = false;
        let again = std::mem::take(&mut session.queue_again);
        let payload = match result {
            Ok(payload) => payload,
            Err(error) => {
                // Tried again in a while, as long as the conversation is
                // open, whether it had a subscription or not (Gemini's M5
                // review 9, Grok's 3; Codex's M6 review 27, Gemini's 7).
                eprintln!("reef: {}: reading {}'s queue failed: {error}", key.0, key.1);
                session.queue_failed = true;
                self.retry_queue(key);
                return;
            }
        };
        let before = session.queue.subscription.clone();
        if let Err(error) = session.queue.apply_response(&payload) {
            if payload["error"].is_string() {
                // The host refused it (an archived agent, say): what Reef
                // showed of the queue is no longer known to be so.
                eprintln!("reef: {}: {}'s queue: {error}", key.0, key.1);
                session.queue = Default::default();
                // Asked again in a while, as long as the conversation is
                // open: the agent may take messages again (unarchived),
                // and Reef has no subscription to hear of it (Codex's M6b
                // review 28).
                session.queue_failed = true;
                self.dirty_sessions.insert(key.clone());
                for id in [before, subscription].into_iter().flatten() {
                    self.release_queue(&key.0, &id);
                }
                self.retry_queue(key);
                return;
            }
            // A stale answer, overtaken by updates on the subscription Reef
            // has: that one stays, and only this answer's goes (Codex's M6
            // review 26, Gemini's 6). With no subscription of its own left,
            // it syncs again; with one, it syncs again in a while: the
            // answer may have been a repair the gap that asked for it still
            // needs (Codex's M6c review 25).
            let now = again || before.is_none();
            if !now {
                session.queue_failed = true;
            }
            if let Some(id) = subscription.filter(|id| Some(id) != before.as_ref()) {
                self.release_queue(&key.0, &id);
            }
            match now {
                true => self.subscribe_queue(&key.0, &key.1),
                false => self.retry_queue(key),
            }
            return;
        }
        session.queue_failed = false;
        // Each sync is a subscription of its own: the one it replaces goes.
        let now = session.queue.subscription.clone();
        if let Some(before) = before.filter(|before| Some(before) != now.as_ref()) {
            self.release_queue(&key.0, &before);
        }
        self.dirty_sessions.insert(key.clone());
        // Updates that came before this answer, on its subscription
        // (Gemini's M5 review 7, Grok's 3).
        let early: Vec<Value> = match (self.early_queue_updates.get_mut(&key.0), &now) {
            (Some(held), Some(now)) => {
                let (mine, others): (Vec<Value>, Vec<Value>) = held
                    .drain(..)
                    .partition(|u| u["subscriptionId"].as_str() == Some(now));
                held.extend(others);
                mine
            }
            _ => Vec::new(),
        };
        for update in &early {
            self.on_queue_update(&key.0, update);
        }
        if again {
            self.subscribe_queue(&key.0, &key.1);
        }
    }

    /// A sync that failed is asked again in a while, while its
    /// conversation is open and no sync has landed since.
    fn retry_queue(&self, key: (String, String)) {
        let apply = self.apply.clone();
        tokio::spawn(async move {
            tokio::time::sleep(QUEUE_RETRY).await;
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                let unsynced = (up.sessions.get(&key)).is_some_and(|s| s.unsynced());
                if unsynced {
                    up.subscribe_queue(&key.0, &key.1);
                }
            }));
        });
    }

    /// An `agent.queue.update` from `host`: applied to the conversation it
    /// is for, or a sync again when it does not follow what Reef has. One
    /// that comes while a sync of the host's is on its way may be for the
    /// subscription that sync's answer will name: it is kept until then.
    pub(super) fn on_queue_update(&mut self, host: &str, payload: &Value) {
        let Some(subscription) = payload["subscriptionId"].as_str() else {
            return;
        };
        let found = (self.sessions.iter_mut()).find(|(key, session)| {
            key.0 == host && session.queue.subscription.as_deref() == Some(subscription)
        });
        let Some((key, session)) = found else {
            let syncing =
                (self.sessions.iter()).any(|(key, session)| key.0 == host && session.queue_syncing);
            if syncing {
                let early = &mut self.early_queue_updates;
                let held = early.entry(host.to_string()).or_default();
                let overflow = held.len() >= EARLY_UPDATES;
                if overflow {
                    held.pop_front();
                }
                held.push_back(payload.clone());
                // One dropped may be a sync's own: each sync of the host on
                // its way is asked again once it lands (Codex's M6 review
                // 28).
                if overflow {
                    for (key, session) in &mut self.sessions {
                        if key.0 == host && session.queue_syncing {
                            session.queue_again = true;
                        }
                    }
                }
            }
            return;
        };
        let key = key.clone();
        match session.queue.apply_update(payload) {
            Applied::Applied => {
                self.dirty_sessions.insert(key);
            }
            Applied::Resync => self.subscribe_queue(&key.0, &key.1),
        }
    }

    /// After a reconnect: the host has forgotten every subscription, so each
    /// open conversation subscribes again, from its cursor.
    pub(super) fn resubscribe_queues(&mut self, host: &str) {
        self.early_queue_updates.remove(host);
        let agents: Vec<String> = (self.sessions.iter_mut())
            .filter(|(key, _)| key.0 == host)
            .map(|(key, session)| {
                session.queue.subscription = None;
                // A sync asked on the old connection answers nothing now.
                session.queue_syncing = false;
                session.queue_again = false;
                key.1.clone()
            })
            .collect();
        for agent in agents {
            self.subscribe_queue(host, &agent);
        }
    }

    pub(super) fn release_queue(&self, host: &str, subscription: &str) {
        if let Some(link) = self.links.get(host).filter(|link| link.sync.online()) {
            tokio::spawn(guarded(
                &link.client,
                fleet::requests::release(subscription),
            ));
        }
    }

    /// Sends a message. While the agent is mid-turn it waits in the host's
    /// queue (`activeTurnBehavior: "queue"`), unless `steer`; a host
    /// without a queue takes it as a steer, as Paseo's app sends it there.
    /// An idle agent takes it as a person's prompt. Mid-turn is what the
    /// phone showed when it sent (`busy`), so its Queue button never
    /// interrupts and its Send never queues (Grok's M5 review 4); a phone
    /// that does not say is taken by the directory. A message the host
    /// queued is answered `queued`; one it runs shows in the conversation
    /// at once, and the host's echo replaces it.
    #[allow(clippy::too_many_arguments)]
    pub fn send(
        &mut self,
        host: &str,
        agent: &str,
        prompt: Prompt,
        id: String,
        steer: bool,
        busy: Option<bool>,
        reply: Reply,
    ) {
        let running = busy.unwrap_or_else(|| self.running(host, agent));
        let behavior = match (running, steer) {
            (false, _) => None,
            (true, false) if self.queues_on(host) => Some("queue"),
            (true, _) => Some("steer"),
        };
        let queued = behavior == Some("queue");
        let key = (host.to_string(), agent.to_string());
        if !queued && let Some(session) = self.sessions.get_mut(&key) {
            session
                .timeline
                .add_local_prompt(&id, &prompt, &fleet::clock::now_iso());
            self.dirty_sessions.insert(key.clone());
        }
        let mut message = json!({
            "type": "send_agent_message_request",
            "agentId": agent,
            "text": prompt.text,
            "messageId": id,
        });
        if let Some(behavior) = behavior {
            message["activeTurnBehavior"] = json!(behavior);
        }
        if !prompt.images.is_empty() {
            message["images"] = json!(prompt.images);
        }
        self.write(host, message, WRITE_TIMEOUT, move |up, result| {
            if result.is_err()
                && let Some(session) = up.sessions.get_mut(&key)
            {
                session.timeline.remove_local_user(&id);
                up.dirty_sessions.insert(key);
            }
            // Its receipt says whether it waits (Paseo 0.19.1's
            // `activeTurnBehavior: "queue"`); a turn that ended meanwhile
            // took it at once.
            let answer = result.map(|payload| match payload["activeTurnBehavior"] == "queue" {
                true => json!({ "queued": true }),
                false => json!({ "sent": true }),
            });
            up.answer(&reply, answer);
        });
    }

    /// Sends a waiting message now, into the running turn, and everything
    /// waiting before it (`agent.queue.promote`, Paseo's Send now).
    pub fn promote_queued(&mut self, host: &str, agent: &str, id: &str, reply: Reply) {
        let request = host_queue::promote_request(agent, id);
        self.queue_write(host, request, "promoted", reply);
    }

    /// Drops a waiting message (`agent.queue.withdraw`, Paseo's Cancel).
    pub fn withdraw_queued(&mut self, host: &str, agent: &str, id: &str, reply: Reply) {
        let request = host_queue::withdraw_request(agent, id);
        self.queue_write(host, request, "withdrawn", reply);
    }

    /// A promote or a withdraw, answered by whether it took effect (`done`
    /// is its response's field), or why not, in words.
    fn queue_write(&mut self, host: &str, request: Value, done: &'static str, reply: Reply) {
        if !self.queues_on(host) {
            return self.answer(&reply, Err("This host keeps no queue".into()));
        }
        let Some(link) = self.links.get(host).filter(|link| link.sync.online()) else {
            return self.answer(&reply, Err("The host is offline".into()));
        };
        let answer = guarded_with_timeout(&link.client, request, WRITE_TIMEOUT);
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let result = match answer.await {
                Ok(payload) => host_queue::missed(&payload, done).map_or(Ok(json!({})), Err),
                Err(error) => Err(error),
            };
            let _ = apply.send(Box::new(move |up: &mut Upstream| up.answer(&reply, result)));
        });
    }
}
