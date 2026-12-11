//! The phone's actions, as daemon writes: answering permissions and
//! questions, stopping a turn, and archiving (sending a message, and what
//! waits in the host's queue, are `queue.rs`'s). Each goes through the
//! guard like every other request; a type not on [`super::WRITE_REQUESTS`]
//! is refused before it leaves.
//!
//! Also the text for turn-finished notifications, which only reads.

use std::time::Duration;

use fleet::prompt::Prompt;
use serde_json::{Value, json};

use super::{Upstream, guarded, guarded_with_timeout};

/// Writes can take a while on a busy daemon (archive waits for the
/// provider to shut down); the reference client allows a minute.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// A provider switch is answered once its first turn began: the new
/// provider has a minute to open its session and its turn two to start
/// (Burrow's limits, and Paseo's `AGENT_RUN_START_TIMEOUT_MS`), with room
/// to spare, so a valid switch is not shown as failed (Codex's M7b review
/// 16).
const SWITCH_TIMEOUT: Duration = Duration::from_secs(60 + 120 + 30);
/// The Paseo app waits this long for a permission to be confirmed.
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(15);

/// Where an action's answer goes: the phone's connection and its `req`.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub conn: u64,
    pub req: Option<String>,
}

/// A reply that says no in its own way: an `error`, or `accepted: false`.
fn rejected(payload: &Value) -> Option<String> {
    payload["error"]
        .as_str()
        .map(str::to_string)
        .or_else(|| (payload["accepted"] == false).then(|| "The host declined".to_string()))
}

pub use crate::preview::first_line;

use crate::config::host_id;

impl Upstream {
    /// Queues an action's answer for its phone.
    pub(super) fn answer(&mut self, reply: &Reply, result: Result<Value, String>) {
        match result {
            Ok(extra) => {
                let message = crate::proto::result_ok(reply.req.as_deref(), extra);
                self.outbox.push((reply.conn, message));
            }
            Err(error) => self.refuse(reply, crate::proto::code::UPSTREAM, &error),
        }
    }

    /// Queues a failed answer with its own code.
    pub(super) fn refuse(&mut self, reply: &Reply, code: &str, error: &str) {
        let message = crate::proto::result_err(reply.req.as_deref(), code, error);
        self.outbox.push((reply.conn, message));
    }

    /// Sends a write and hands its outcome to `done` on Reef's task.
    pub(super) fn write(
        &mut self,
        host: &str,
        message: Value,
        timeout: Duration,
        done: impl FnOnce(&mut Upstream, Result<Value, String>) + Send + 'static,
    ) {
        let Some(link) = self.links.get(host).filter(|link| link.sync.online()) else {
            done(self, Err("The host is offline".into()));
            return;
        };
        let about = (message["agentId"].as_str())
            .or(message["workspaceId"].as_str())
            .or(message["config"]["cwd"].as_str())
            .unwrap_or_default();
        eprintln!(
            "reef: {host}: {} for {about}",
            message["type"].as_str().unwrap_or_default(),
        );
        let reply = guarded_with_timeout(&link.client, message, timeout);
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let result = reply.await.and_then(|payload| match rejected(&payload) {
                Some(error) => Err(error),
                None => Ok(payload),
            });
            let _ = apply.send(Box::new(move |up: &mut Upstream| done(up, result)));
        });
    }

    /// The pending permission or question `id` of an agent, as the daemon
    /// sent it.
    pub fn pending_request(&self, host: &str, agent: &str, id: &str) -> Option<Value> {
        let from_directory = self.fleet.agent(&host_id(host), agent).and_then(|a| {
            a.pending_permissions
                .iter()
                .find(|p| p["id"] == id)
                .cloned()
        });
        from_directory.or_else(|| {
            let session = self.sessions.get(&(host.to_string(), agent.to_string()))?;
            session
                .timeline
                .permissions
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.request.clone())
        })
    }

    /// Answers a permission or a question. The daemon confirms with
    /// `agent_permission_resolved`, which carries the permission id as
    /// its request id and so comes back as this request's reply.
    pub fn respond_permission(
        &mut self,
        host: &str,
        agent: &str,
        permission: &str,
        response: Value,
        reply: Reply,
    ) {
        let message = json!({
            "type": "agent_permission_response",
            "agentId": agent,
            "requestId": permission,
            "response": response,
        });
        let (h, a, p) = (host.to_string(), agent.to_string(), permission.to_string());
        self.write(host, message, PERMISSION_TIMEOUT, move |up, result| {
            if result.is_ok() {
                up.resolved(&h, &a, &p);
            }
            up.answer(&reply, result.map(|_| json!({})));
        });
    }

    /// A permission is settled: take it off the agent now rather than when
    /// the daemon's next snapshot comes.
    fn resolved(&mut self, host: &str, agent: &str, permission: &str) {
        let key = (host.to_string(), agent.to_string());
        if let Some(session) = self.sessions.get_mut(&key) {
            session.timeline.apply_permission_event(
                "agent_permission_resolved",
                &json!({ "requestId": permission }),
            );
            self.dirty_sessions.insert(key);
        }
        if let Some(found) = self
            .fleet
            .host_mut(&host_id(host))
            .and_then(|h| h.directory.agents.get_mut(agent))
        {
            found.pending_permissions.retain(|p| p["id"] != permission);
            if let Some(pending) = found.raw["pendingPermissions"].as_array_mut() {
                pending.retain(|p| p["id"] != permission);
            }
            self.dirty_fleet = true;
        }
    }

    /// Stops the agent's turn.
    pub fn stop(&mut self, host: &str, agent: &str, reply: Reply) {
        let message = json!({ "type": "cancel_agent_request", "agentId": agent });
        // The phone stopped it: the turn ending is no news to it. The end
        // may show before the daemon's reply does.
        let quiet = std::time::Instant::now() + Duration::from_secs(15);
        self.quiet_until
            .insert((host.to_string(), agent.to_string()), quiet);
        self.write(host, message, WRITE_TIMEOUT, move |up, result| {
            up.answer(&reply, result.map(|_| json!({})));
        });
    }

    /// Archives the agent.
    /// Renames the agent, as crusteo's rename does. Shown at once; the
    /// host's update confirms it.
    pub fn rename(&mut self, host: &str, agent: &str, name: String, reply: Reply) {
        if self.fleet.agent(&host_id(host), agent).is_none() {
            return self.refuse(&reply, crate::proto::code::NOT_FOUND, "no such agent");
        }
        let message = fleet::requests::rename_agent(agent, &name);
        let (host_name, id) = (host.to_string(), agent.to_string());
        self.write(host, message, WRITE_TIMEOUT, move |up, result| {
            if result.is_ok()
                && let Some(found) = (up.fleet.host_mut(&host_id(&host_name)))
                    .and_then(|h| h.directory.agents.get_mut(&id))
            {
                found.title = Some(name);
                up.dirty_fleet = true;
            }
            up.answer(&reply, result.map(|_| json!({})));
        });
    }

    /// Sets the model the agent runs. Shown at once; the host's update
    /// confirms it. A reply that declines (`accepted: false`, or an
    /// `error`) is an error, the same way every other write treats one.
    pub fn set_model(&mut self, host: &str, agent: &str, model: String, reply: Reply) {
        let message = json!({
            "type": "set_agent_model_request",
            "agentId": agent,
            "modelId": model,
        });
        self.configure(host, agent, message, reply, move |found| {
            found.model = Some(model.clone());
            found.raw["model"] = json!(model);
        });
    }

    /// Moves the agent's chat to another provider, keeping the conversation
    /// (Paseo 0.19's `agent.provider.switch.request`): `prompt` is the
    /// first message there. A host that cannot switch is refused here; a
    /// running agent waits for its turn's end on a host with the host
    /// queue, and is refused elsewhere, as Paseo's app does.
    #[allow(clippy::too_many_arguments)]
    pub fn switch_provider(
        &mut self,
        host: &str,
        agent: &str,
        prompt: Prompt,
        switch: fleet::requests::ProviderSwitch,
        id: String,
        reply: Reply,
    ) {
        let Some(on) = self.fleet.host(&host_id(host)) else {
            return self.refuse(&reply, crate::proto::code::NOT_FOUND, "no such host");
        };
        if !on.has("providerSwitching") {
            return self.refuse(
                &reply,
                crate::proto::code::BAD_REQUEST,
                "This host cannot switch providers; update it",
            );
        }
        let queue = self.running(host, agent);
        if queue && !on.has("agentMessageQueue") {
            return self.refuse(
                &reply,
                crate::proto::code::BAD_REQUEST,
                "This host switches providers between turns: wait for this one to end",
            );
        }
        let message = fleet::requests::switch_provider(agent, &id, &prompt, &switch, queue);
        self.write(host, message, SWITCH_TIMEOUT, move |up, result| {
            let result = result.and_then(|payload| {
                if payload["accepted"] == false || payload["error"].is_string() {
                    Err(payload["error"]
                        .as_str()
                        .unwrap_or("The host refused the switch")
                        .to_string())
                } else {
                    Ok(json!({ "queued": payload["deliveryStatus"] == "queued" }))
                }
            });
            up.answer(&reply, result);
        });
    }

    /// Sets the effort the agent runs at (`thinkingOptionId`). Shown at
    /// once, on both the chosen effort and the one the provider resolved.
    pub fn set_thinking(&mut self, host: &str, agent: &str, thinking: String, reply: Reply) {
        let message = json!({
            "type": "set_agent_thinking_request",
            "agentId": agent,
            "thinkingOptionId": thinking,
        });
        self.configure(host, agent, message, reply, move |found| {
            found.raw["thinkingOptionId"] = json!(thinking.clone());
            found.raw["effectiveThinkingOptionId"] = json!(thinking);
        });
    }

    /// Sets the mode the agent runs in (`currentModeId`).
    pub fn set_mode(&mut self, host: &str, agent: &str, mode: String, reply: Reply) {
        let message = json!({
            "type": "set_agent_mode_request",
            "agentId": agent,
            "modeId": mode,
        });
        self.configure(host, agent, message, reply, move |found| {
            found.raw["currentModeId"] = json!(mode);
        });
    }

    /// Writes one setting change. An unknown agent is refused here; the
    /// host's answer, including one that declines in its payload, is the
    /// phone's answer. On success the directory shows it before the
    /// host's own update arrives.
    fn configure(
        &mut self,
        host: &str,
        agent: &str,
        message: Value,
        reply: Reply,
        apply: impl FnOnce(&mut fleet::Agent) + Send + 'static,
    ) {
        if self.fleet.agent(&host_id(host), agent).is_none() {
            return self.refuse(&reply, crate::proto::code::NOT_FOUND, "no such agent");
        }
        let (host_name, id) = (host.to_string(), agent.to_string());
        self.write(host, message, WRITE_TIMEOUT, move |up, result| {
            if result.is_ok()
                && let Some(found) = (up.fleet.host_mut(&host_id(&host_name)))
                    .and_then(|h| h.directory.agents.get_mut(&id))
            {
                apply(found);
                up.dirty_fleet = true;
            }
            up.answer(&reply, result.map(|_| json!({})));
        });
    }

    pub fn archive(&mut self, host: &str, agent: &str, reply: Reply) {
        // What waited for it is its host's to drop.
        let message = json!({ "type": "archive_agent_request", "agentId": agent });
        self.write(host, message, WRITE_TIMEOUT, move |up, result| {
            up.answer(&reply, result.map(|_| json!({})));
        });
    }

    /// Marks the agent seen: clears its "ready to review" on the host, as
    /// crusteo does when its prompt is focused, so every client sees it
    /// seen. Not a permission's, which only answering it settles. Shown at
    /// once; the host's update confirms it.
    pub fn seen(&mut self, host: &str, agent: &str, reply: Reply) {
        let needs = (self.fleet.agent(&host_id(host), agent)).is_some_and(|a| {
            a.requires_attention && a.attention_reason.as_deref() != Some("permission")
        });
        if !needs {
            self.answer(&reply, Ok(json!({})));
            return;
        }
        if let Some(found) =
            (self.fleet.host_mut(&host_id(host))).and_then(|h| h.directory.agents.get_mut(agent))
        {
            found.requires_attention = false;
            found.attention_reason = None;
            self.dirty_fleet = true;
        }
        let message = json!({ "type": "clear_agent_attention", "agentId": agent });
        self.write(host, message, WRITE_TIMEOUT, move |up, result| {
            up.answer(&reply, result.map(|_| json!({})));
        });
    }

    // ---- notifications --------------------------------------------------

    /// Makes the notification for a turn that ended: the agent's title and
    /// the first line of its last reply, read from its open conversation
    /// or, failing that, from the end of its timeline.
    pub fn describe_turn(&mut self, host: &str, agent: &str, failed: bool) {
        let Some(found) = self.fleet.agent(&host_id(host), agent) else {
            return;
        };
        let title = found.display_title();
        let error = found.raw["lastError"].as_str().map(str::to_string);
        let key = (host.to_string(), agent.to_string());
        if self
            .sessions
            .get(&key)
            .is_some_and(|session| session.timeline.baseline)
        {
            self.reply_from_session(host, agent);
            let text = self.replies.known.get(&key).map(|r| r.line.clone());
            self.notice(host, agent, title, failed, text.or(error));
            return;
        }
        let Some(link) = self.links.get(host).filter(|link| link.sync.online()) else {
            self.notice(host, agent, title, failed, error);
            return;
        };
        let reply = guarded(&link.client, fleet::requests::last_reply(agent));
        let apply = self.apply.clone();
        tokio::spawn(async move {
            let found = reply
                .await
                .ok()
                .as_ref()
                .and_then(fleet::preview::newest_reply);
            let _ = apply.send(Box::new(move |up: &mut Upstream| {
                // The row's reply line comes from the same read.
                let text = found.map(|(text, at)| {
                    up.set_reply(key.clone(), &text, at);
                    text
                });
                up.notice(&key.0, &key.1, title, failed, text.or(error));
            }));
        });
    }
    fn notice(
        &mut self,
        host: &str,
        agent: &str,
        title: String,
        failed: bool,
        body: Option<String>,
    ) {
        self.next_notice += 1;
        self.notices.push(json!({
            "type": "notification",
            "id": format!("n{}", self.next_notice),
            "kind": "turn_finished",
            "state": if failed { "failed" } else { "done" },
            "key": crate::views::agent_key(host, agent),
            "host": host,
            "agent": agent,
            "title": title,
            "body": body.as_deref().map(first_line).unwrap_or_default(),
            "at": fleet::clock::now_iso(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notification_shows_the_first_line_worth_reading() {
        assert_eq!(first_line("\n\n## Done\n\nAll tests pass."), "Done");
        assert_eq!(first_line("  plain  "), "plain");
        assert_eq!(first_line(&"x".repeat(300)).chars().count(), 201);
        assert_eq!(first_line(""), "");
    }

    #[test]
    fn a_declined_reply_is_an_error() {
        assert_eq!(rejected(&json!({"accepted": true, "error": null})), None);
        assert!(rejected(&json!({"accepted": false})).is_some());
        assert_eq!(rejected(&json!({"error": "nope"})).as_deref(), Some("nope"));
    }
}
