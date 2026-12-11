//! Open conversations: one [`AgentSession`] per streamed agent, its
//! timeline reads, the prompt index, and the composer's send and queue
//! actions.

use std::collections::{BTreeMap, BTreeSet};

use fleet::prompt::Prompt;
use fleet::prompt_index::{JumpState, PageOutcome, PromptMark};
use fleet::sync::{Fetch, HostSync, Page};
use fleet::timeline::{Follow, Timeline};
use fleet::{HostId, requests};
use gpui_kit::gpui::{App, AppContext, Context, Entity};
use serde_json::{Value, json};

use super::{FleetEvent, FleetStore, now_iso, uuid_v4};

/// How long an answer to a permission or a question waits for the daemon
/// to say it was taken. Past it the card simply stays, to answer again.
const ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Queue updates kept for subscriptions whose sync response has not been
/// applied yet; the oldest go first past this.
const EARLY_QUEUE_UPDATES: usize = 64;

/// How long a queue sync that failed waits before it is asked again, as
/// Reef waits.
const QUEUE_RETRY: std::time::Duration = std::time::Duration::from_secs(3);

/// Daemon prompt metadata and history loading belong to the session driver.
#[derive(Default)]
pub struct SessionPromptIndex {
    marks: Vec<PromptMark>,
    key: Option<(String, Option<u64>)>,
    generation: u64,
    jump: JumpState,
    revision: u64,
}
impl SessionPromptIndex {
    pub fn marks(&self) -> &[PromptMark] {
        &self.marks
    }
    pub fn jump(&self) -> &JumpState {
        &self.jump
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn loading(&self) -> bool {
        matches!(self.jump, JumpState::Loading { .. })
    }
    pub fn error(&self) -> Option<&str> {
        match &self.jump {
            JumpState::Failed(error) => Some(error),
            _ => None,
        }
    }
}

/// One open conversation.
pub struct AgentSession {
    pub host: HostId,
    pub agent_id: String,
    pub timeline: Timeline,
    pub loading: bool,
    pub error: Option<String>,
    /// The agent's queue as its host keeps it (Paseo 0.19); empty on a host
    /// without one.
    pub host_queue: fleet::queue::AgentQueue,
    /// The latest queue sync asked for; an older one's response is dropped.
    pub(super) queue_sync: u64,
    pub failed_prompts: BTreeMap<String, Prompt>,
    inflight_sends: BTreeSet<String>,
    pub prompt_index: SessionPromptIndex,
    /// One timeline read at a time; a reload asked for meanwhile waits.
    pub(super) fetch: Fetch,
    /// A find hit waiting to be shown: a generation, then epoch, sequence
    /// and time. Each conversation applies a generation once, so a view that
    /// does not exist yet still opens at the entry, and a view already open
    /// does not take it away from the one that is about to be.
    pub find_jump: Option<(u64, String, u64, String)>,
    find_jump_gen: u64,
}

impl AgentSession {
    /// Whether a page of the timeline is on its way.
    pub fn reading(&self) -> bool {
        self.fetch.in_flight()
    }

    pub fn display_error(&self) -> Option<String> {
        self.prompt_index
            .error()
            .map(str::to_string)
            .or_else(|| self.error.clone())
    }
    /// What this client has not got to its host: failed sends, and sends
    /// still on their way. The host's queue is the host's.
    pub fn unsent_count(&self) -> usize {
        self.failed_prompts.len() + self.inflight_sends.len()
    }
    pub(super) fn new(host: &HostId, agent_id: &str) -> Self {
        Self {
            host: host.clone(),
            agent_id: agent_id.to_string(),
            timeline: Timeline::default(),
            loading: true,
            error: None,
            host_queue: fleet::queue::AgentQueue::default(),
            queue_sync: 0,
            failed_prompts: BTreeMap::new(),
            inflight_sends: BTreeSet::new(),
            prompt_index: SessionPromptIndex::default(),
            fetch: Fetch::default(),
            find_jump: None,
            find_jump_gen: 0,
        }
    }

    /// Remembers a find hit to open at. A later one replaces it. The
    /// conversation applies it when it exists, including one not loaded yet.
    pub fn remember_find_jump(&mut self, epoch: String, seq: u64, at: String) {
        self.find_jump_gen = self.find_jump_gen.wrapping_add(1);
        self.find_jump = Some((self.find_jump_gen, epoch, seq, at));
    }

    /// The view has shown this jump, or given up on it. A later open must
    /// not jump there again. A newer hit, remembered since, stays.
    pub fn finish_find_jump(&mut self, generation: u64) {
        if self
            .find_jump
            .as_ref()
            .is_some_and(|(have, _, _, _)| *have == generation)
        {
            self.find_jump = None;
        }
    }
}

impl FleetStore {
    // ---- conversations ----------------------------------------------------

    /// Opens (or returns) a conversation and starts streaming it.
    pub fn open_session(
        &mut self,
        host: &HostId,
        agent_id: &str,
        cx: &mut Context<Self>,
    ) -> Entity<AgentSession> {
        let key = (host.clone(), agent_id.to_string());
        if let Some(session) = self.sessions.get(&key) {
            return session.clone();
        }
        let session = cx.new(|_| AgentSession::new(host, agent_id));
        if let Some(agent) = self.fleet.agent(host, agent_id) {
            let raw = agent.raw.clone();
            session.update(cx, |session, _| session.timeline.sync_snapshot(&raw));
        }
        if self.stress {
            session.update(cx, |session, _| {
                session
                    .timeline
                    .apply_page(&crate::app::stress::exchange(agent_id));
            });
        }
        self.sessions.insert(key, session.clone());
        self.sessions_revision += 1;
        // Membership affects previews, but is not a directory change: do
        // not bump the directory revision or publish a Bulk projection reset.
        cx.notify();
        if let Some(link) = self.links.get_mut(host) {
            link.sync.watched.insert(agent_id.to_string());
        }
        self.resubscribe_timelines(host, false, cx);
        self.fetch(host, agent_id, Page::Tail, cx);
        self.list_subagents(host, agent_id, cx);
        self.sync_queue(host, agent_id, cx);
        session
    }

    pub fn sessions_revision(&self) -> u64 {
        self.sessions_revision
    }

    pub fn session(&self, host: &HostId, agent_id: &str) -> Option<Entity<AgentSession>> {
        self.sessions
            .get(&(host.clone(), agent_id.to_string()))
            .cloned()
    }

    /// Stops streaming conversations no tab shows any more.
    pub fn retain_sessions(&mut self, keep: &BTreeSet<(HostId, String)>, cx: &mut Context<Self>) {
        let before = self.sessions.len();
        // The queue subscriptions of conversations that close go with them.
        let released: Vec<(HostId, String)> = (self.sessions.iter())
            .filter(|(key, _)| !keep.contains(*key))
            .filter_map(|((host, _), session)| {
                let id = session.read(cx).host_queue.subscription.clone()?;
                Some((host.clone(), id))
            })
            .collect();
        for (host, id) in released {
            self.request(&host, requests::release(&id), cx).detach();
        }
        self.sessions.retain(|key, _| keep.contains(key));
        // A parent's subagents go with its conversation.
        // Provider sessions are owned by their live Conversation views, not
        // by the parent's navigation tab. Two views may share one session.
        self.provider_subagents.retain(|key, _| {
            keep.contains(key)
                || self
                    .subagent_viewers
                    .keys()
                    .any(|(host, parent, _)| key == &(host.clone(), parent.clone()))
        });
        if self.sessions.len() == before {
            return;
        }
        self.sessions_revision += 1;
        // Membership affects previews, but is not a directory change: do
        // not bump the directory revision or publish a Bulk projection reset.
        cx.notify();
        let hosts: Vec<HostId> = self.links.keys().cloned().collect();
        for host in hosts {
            let wanted: BTreeSet<String> = keep
                .iter()
                .filter(|(h, _)| *h == host)
                .map(|(_, a)| a.clone())
                .collect();
            if let Some(link) = self.links.get_mut(&host)
                && link.sync.watched != wanted
            {
                link.sync.watched = wanted;
                self.resubscribe_timelines(&host, false, cx);
            }
        }
    }

    pub(super) fn resubscribe_timelines(
        &mut self,
        host: &HostId,
        catch_up: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(link) = self.links.get(host) else {
            return;
        };
        if !link.sync.online() {
            return;
        }
        let epoch = link.sync.epoch();
        let message = HostSync::timeline_subscription_request(&link.sync.watched);
        let task = self.request(host, message, cx);
        let host = host.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(payload) = task.await {
                let id = payload["subscriptionId"].as_str().map(str::to_string);
                let _ = this.update(cx, |store, cx| {
                    if !store.is_current(&host, epoch) {
                        return;
                    }
                    // Each request makes a new subscription on the daemon;
                    // release the one it replaces so frames are not doubled.
                    let previous = (store.links.get_mut(&host))
                        .and_then(|link| link.sync.swap_timeline_subscription(id));
                    if let Some(previous) = previous {
                        store
                            .request(&host, requests::release(&previous), cx)
                            .detach();
                    }
                    if catch_up {
                        let agents: Vec<String> = (store.links.get(&host))
                            .map(|l| l.sync.watched.iter().cloned().collect())
                            .unwrap_or_default();
                        for agent in agents {
                            store.catch_up(&host, &agent, cx);
                        }
                    }
                });
            }
        })
        .detach();
    }

    fn catch_up(&mut self, host: &HostId, agent_id: &str, cx: &mut Context<Self>) {
        let Some(session) = self.session(host, agent_id) else {
            return;
        };
        let page = Page::catch_up(&session.read(cx).timeline);
        self.fetch(host, agent_id, page, cx);
    }

    pub(super) fn follow(
        &mut self,
        host: &HostId,
        agent_id: &str,
        follow: Follow,
        cx: &mut Context<Self>,
    ) {
        if let Some(page) = Page::following(follow) {
            self.fetch(host, agent_id, page, cx);
        }
    }

    /// Loads the page before what is shown, for scrolling up.
    pub fn fetch_older(&mut self, host: &HostId, agent_id: &str, cx: &mut Context<Self>) {
        self.fetch_before(host, agent_id, fleet::sync::PAGE, cx);
    }

    // The largest page, not the 40-item scroll-back one: Find reads a whole
    // history back, and smaller pages mean many more round trips.
    pub fn fetch_older_for_find(&mut self, host: &HostId, agent_id: &str, cx: &mut Context<Self>) {
        self.fetch_before(host, agent_id, requests::PAGE_LIMIT, cx);
    }

    fn fetch_before(&mut self, host: &HostId, agent_id: &str, limit: u32, cx: &mut Context<Self>) {
        let Some(session) = self.session(host, agent_id) else {
            return;
        };
        if let Some(page) = Page::older(&session.read(cx).timeline, limit) {
            self.fetch(host, agent_id, page, cx);
        }
    }

    /// Reads `page` of an open conversation ([`Fetch`] allows one read at a
    /// time).
    pub(super) fn fetch(
        &mut self,
        host: &HostId,
        agent_id: &str,
        page: Page,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session(host, agent_id) else {
            return;
        };
        if !session.update(cx, |session, _| session.fetch.begin(&page)) {
            return;
        }
        let older = page.is_older();
        let task = self.request(host, page.request(agent_id), cx);
        let host = host.clone();
        let agent_id = agent_id.to_string();
        cx.spawn(async move |this, cx| {
            let result = task.await.and_then(|payload| {
                if let Some(error) = payload["error"].as_str() {
                    Err(error.to_string())
                } else {
                    Ok(payload)
                }
            });
            let _ = this.update(cx, |store, cx| {
                let Some(session) = store.session(&host, &agent_id) else {
                    return;
                };
                let (next, outcome) = session.update(cx, |session, cx| {
                    session.loading = false;
                    let landed = session.fetch.land(&mut session.timeline, &result);
                    session.error = landed.error;
                    cx.notify();
                    let outcome = match &result {
                        Ok(_) => PageOutcome::Success {
                            older,
                            progressed: landed.progressed,
                        },
                        Err(error) => PageOutcome::Failure(error.clone()),
                    };
                    (landed.next, outcome)
                });
                if let Some(page) = next {
                    store.fetch(&host, &agent_id, page, cx);
                }
                store.continue_prompt_load(&host, &agent_id, Some(&outcome), cx);
                store.ensure_prompt_index(&host, &agent_id, cx);
            });
        })
        .detach();
    }

    pub(super) fn ensure_prompt_index(
        &mut self,
        host: &HostId,
        agent_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session(host, agent_id) else {
            return;
        };
        let timeline = &session.read(cx).timeline;
        let Some(cursor) = &timeline.cursor else {
            return;
        };
        let latest = timeline
            .items()
            .filter_map(|item| match &item.kind {
                fleet::timeline::ItemKind::User { seq, .. } => *seq,
                _ => None,
            })
            .max();
        let key = (cursor.epoch.clone(), latest);
        if session.read(cx).prompt_index.key.as_ref() == Some(&key) {
            return;
        }
        let generation = session.update(cx, |s, cx| {
            let index = &mut s.prompt_index;
            if index.key.as_ref().is_some_and(|(epoch, _)| epoch != &key.0) {
                index.marks.clear();
            }
            index.key = Some(key.clone());
            index.generation += 1;
            index.revision += 1;
            cx.notify();
            index.generation
        });
        if !self
            .fleet
            .host(host)
            .is_some_and(|h| h.has("agentTimelinePromptIndex"))
        {
            return;
        }
        let task = self.request(host, requests::prompt_index(agent_id), cx);
        cx.spawn(async move |_, cx| {
            let result = task.await;
            session.update(cx, |s, cx| {
                if s.prompt_index.generation != generation {
                    return;
                }
                if let Ok(payload) = result
                    && payload["epoch"].as_str() == Some(&key.0)
                    && payload["error"].as_str().is_none()
                    && s.timeline.cursor.as_ref().is_some_and(|c| c.epoch == key.0)
                    && let Ok(mut marks) =
                        serde_json::from_value::<Vec<PromptMark>>(payload["prompts"].clone())
                {
                    marks.sort_by_key(|p| p.seq);
                    s.prompt_index.marks = marks;
                    s.prompt_index.revision += 1;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Prepend contiguous history through the normal paging gate, keeping
    /// the live tail, held events and optimistic sends intact.
    pub fn load_prompt(&mut self, host: &HostId, agent_id: &str, seq: u64, cx: &mut Context<Self>) {
        let Some(session) = self.session(host, agent_id) else {
            return;
        };
        session.update(cx, |s, cx| {
            s.prompt_index.jump = match &s.timeline.cursor {
                Some(cursor) => JumpState::Loading {
                    epoch: cursor.epoch.clone(),
                    seq,
                },
                None => JumpState::Failed("Conversation is still loading; try again.".into()),
            };
            s.prompt_index.revision += 1;
            cx.notify();
        });
        self.continue_prompt_load(host, agent_id, None, cx);
    }

    fn continue_prompt_load(
        &mut self,
        host: &HostId,
        agent_id: &str,
        page: Option<&PageOutcome>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session(host, agent_id) else {
            return;
        };
        session.update(cx, |s, cx| {
            let previous = &s.prompt_index.jump;
            let next = previous.advance(&s.timeline, s.fetch.in_flight(), page);
            if &next != previous {
                s.prompt_index.jump = next;
                s.prompt_index.revision += 1;
                cx.notify();
            }
        });
        let state = session.read(cx);
        if let JumpState::Loading { epoch, seq } = state.prompt_index.jump()
            && fleet::prompt_index::history_load(
                &state.timeline,
                epoch,
                *seq,
                state.fetch.in_flight(),
            ) == fleet::prompt_index::HistoryLoad::FetchOlder
        {
            self.fetch_before(host, agent_id, 200, cx);
        }
    }

    // ---- composer actions ---------------------------------------------------

    pub fn can_submit(&self, host: &HostId, agent_id: &str, cx: &App) -> Result<(), String> {
        let Some(session) = self.session(host, agent_id) else {
            return Err("Conversation is not ready; try again.".into());
        };
        if session.read(cx).unsent_count() >= 32 {
            return Err(
                "Restore failed messages or wait for queued messages before sending more.".into(),
            );
        }
        Ok(())
    }

    pub fn send_prompt(
        &mut self,
        host: &HostId,
        agent_id: &str,
        prompt: Prompt,
        behavior: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.send_built(host, agent_id, prompt, cx, |message_id, prompt| {
            requests::send_message(agent_id, message_id, prompt, behavior)
        })
    }

    /// Sends `prompt` as the first message on another provider, switching
    /// the chat there (Paseo 0.19); `queue` waits for the running turn.
    pub fn switch_provider(
        &mut self,
        host: &HostId,
        agent_id: &str,
        prompt: Prompt,
        switch: &requests::ProviderSwitch,
        queue: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.send_built(host, agent_id, prompt, cx, |message_id, prompt| {
            requests::switch_provider(agent_id, message_id, prompt, switch, queue)
        })
    }

    /// Shows `prompt` in the chat at once and sends the message `build`
    /// makes of it; a refusal takes the row back and keeps the prompt to
    /// restore, as a failed send.
    fn send_built(
        &mut self,
        host: &HostId,
        agent_id: &str,
        prompt: Prompt,
        cx: &mut Context<Self>,
        build: impl FnOnce(&str, &Prompt) -> serde_json::Value,
    ) -> Result<(), String> {
        self.can_submit(host, agent_id, cx)?;
        let message_id = uuid_v4();
        let now = now_iso();
        if let Some(session) = self.session(host, agent_id) {
            session.update(cx, |session, cx| {
                session.inflight_sends.insert(message_id.clone());
                session
                    .timeline
                    .add_local_prompt(&message_id, &prompt, &now);
                cx.notify();
            });
        }
        let message = build(&message_id, &prompt);
        let task = self.write(host, message, cx);
        let host = host.clone();
        let agent_id = agent_id.to_string();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            // A queued prompt is shown in the host's queue, where it can be
            // steered or dropped; a row in the chat too would stay behind
            // when it is dropped.
            let queued = matches!(&result, Ok(payload) if payload["deliveryStatus"] == "queued");
            let failure = match result {
                Err(err) => Some(err),
                Ok(payload) if payload["accepted"] == false || payload["error"].is_string() => {
                    Some(
                        payload["error"]
                            .as_str()
                            .unwrap_or("Message was not accepted")
                            .to_string(),
                    )
                }
                Ok(_) => None,
            };
            let _ = this.update(cx, |store, cx| {
                if let Some(session) = store.session(&host, &agent_id) {
                    session.update(cx, |session, cx| {
                        session.inflight_sends.remove(&message_id);
                        if failure.is_some() {
                            session.timeline.remove_local_user(&message_id);
                            session.failed_prompts.insert(message_id, prompt);
                        } else if queued {
                            session.timeline.remove_local_user(&message_id);
                        }
                        cx.notify();
                    });
                }
                if let Some(error) = failure {
                    cx.emit(FleetEvent::Toast(error));
                }
            });
        })
        .detach();
        Ok(())
    }

    pub fn failed_prompt(
        &self,
        host: &HostId,
        agent_id: &str,
        id: &str,
        cx: &App,
    ) -> Option<Prompt> {
        self.session(host, agent_id)?
            .read(cx)
            .failed_prompts
            .get(id)
            .cloned()
    }
    pub fn take_failed(
        &mut self,
        host: &HostId,
        agent_id: &str,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Option<Prompt> {
        self.session(host, agent_id)?.update(cx, |s, cx| {
            let prompt = s.failed_prompts.remove(id);
            if prompt.is_some() {
                cx.notify();
            }
            prompt
        })
    }

    /// Whether `host` keeps agents' queues (Paseo 0.19's host queue). One
    /// that does not has no queue: a message sent during a turn steers it.
    pub fn host_queues(&self, host: &HostId) -> bool {
        self.fleet
            .host(host)
            .is_some_and(|h| h.has(fleet::queue::FEATURE))
    }

    /// Subscribes the open conversation to its agent's queue on the host,
    /// or syncs it again from where it was (after a missed update, or a
    /// reconnect, whose subscriptions the host has dropped).
    pub(super) fn sync_queue(&mut self, host: &HostId, agent_id: &str, cx: &mut Context<Self>) {
        if !self.host_queues(host) {
            return;
        }
        let Some(session) = self.session(host, agent_id) else {
            return;
        };
        let (cursor, previous) = {
            let queue = &session.read(cx).host_queue;
            (
                queue.cursor().map(|(epoch, seq)| (epoch.to_string(), seq)),
                queue.subscription.clone(),
            )
        };
        let request = fleet::queue::sync_request(
            agent_id,
            cursor.as_ref().map(|(epoch, seq)| (epoch.as_str(), *seq)),
        );
        // Only the newest sync is applied: one asked for again meanwhile
        // (a missed update, a reconnect) supersedes it.
        let generation = session.update(cx, |session, _| {
            session.queue_sync += 1;
            session.queue_sync
        });
        let task = self.request(host, request, cx);
        let (host, agent_id) = (host.clone(), agent_id.to_string());
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |store, cx| {
                let Some(session) = store.session(&host, &agent_id) else {
                    return;
                };
                if session.read(cx).queue_sync != generation {
                    // Superseded: its subscription is not kept.
                    let stale = (result.as_ref().ok())
                        .and_then(|payload| payload["subscriptionId"].as_str())
                        .map(str::to_string);
                    if let Some(stale) = stale {
                        store.request(&host, requests::release(&stale), cx).detach();
                    }
                    return;
                }
                let offered = (result.as_ref().ok())
                    .and_then(|payload| payload["subscriptionId"].as_str())
                    .map(str::to_string);
                let applied = match result {
                    Ok(payload) => session.update(cx, |session, cx| {
                        let applied = session.host_queue.apply_response(&payload);
                        cx.notify();
                        applied
                    }),
                    Err(error) => Err(error),
                };
                match applied {
                    // A new subscription replaces the one synced again from.
                    Ok(()) => {
                        let now = session.read(cx).host_queue.subscription.clone();
                        if let Some(previous) = previous.filter(|p| Some(p) != now.as_ref()) {
                            store
                                .request(&host, requests::release(&previous), cx)
                                .detach();
                        }
                        // Updates the host sent right after its response can
                        // arrive before it: they waited, and apply now.
                        if let Some(now) = now {
                            let early: Vec<Value> = {
                                let (mine, rest): (Vec<_>, Vec<_>) =
                                    std::mem::take(&mut store.early_queue_updates)
                                        .into_iter()
                                        .partition(|(h, update)| {
                                            *h == host
                                                && update["subscriptionId"].as_str()
                                                    == Some(now.as_str())
                                        });
                                store.early_queue_updates = rest.into();
                                mine.into_iter().map(|(_, update)| update).collect()
                            };
                            for update in early {
                                store.on_queue_update(&host, &update, cx);
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("crusteo: {host}: {agent_id}'s queue did not sync: {error}");
                        // An answer not taken (a stale one) still opened a
                        // subscription on the host.
                        if let Some(unused) = offered.filter(|id| Some(id) != previous.as_ref()) {
                            store
                                .request(&host, requests::release(&unused), cx)
                                .detach();
                        }
                        store.retry_queue_sync(host.clone(), agent_id.clone(), generation, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Asks again in a while for a queue whose sync failed: nothing else
    /// would, and the open chat's queue would stay as it was, its updates
    /// unheard. Not when a newer sync was asked for meanwhile, nor for a
    /// host that is down, which syncs again once it is back.
    fn retry_queue_sync(
        &mut self,
        host: HostId,
        agent_id: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(QUEUE_RETRY).await;
            let _ = this.update(cx, |store, cx| {
                let newest = (store.session(&host, &agent_id))
                    .is_some_and(|session| session.read(cx).queue_sync == generation);
                let online =
                    (store.fleet.host(&host)).is_some_and(|host| host.connection.is_online());
                if newest && online {
                    store.sync_queue(&host, &agent_id, cx);
                }
            });
        })
        .detach();
    }

    /// After a reconnect: the host dropped the queue subscriptions with the
    /// old connection, so each open conversation subscribes again, from
    /// where it was.
    pub(super) fn resync_queues(&mut self, host: &HostId, cx: &mut Context<Self>) {
        let agents: Vec<String> = (self.sessions.iter())
            .filter(|((h, _), _)| h == host)
            .map(|((_, agent), session)| {
                session.update(cx, |session, _| session.host_queue.subscription = None);
                agent.clone()
            })
            .collect();
        for agent in agents {
            self.sync_queue(host, &agent, cx);
        }
    }

    /// An `agent.queue.update`: applied to the conversation it is for, or,
    /// when it does not follow what that conversation has, synced again.
    pub(super) fn on_queue_update(
        &mut self,
        host: &HostId,
        payload: &Value,
        cx: &mut Context<Self>,
    ) {
        let Some(subscription) = payload["subscriptionId"].as_str() else {
            return;
        };
        let found = (self.sessions.iter())
            .find(|((h, _), session)| {
                h == host
                    && session.read(cx).host_queue.subscription.as_deref() == Some(subscription)
            })
            .map(|((_, agent), session)| (agent.clone(), session.clone()));
        let Some((agent_id, session)) = found else {
            // Perhaps for a subscription whose sync response has not been
            // applied yet: kept, a few, until it is.
            self.early_queue_updates
                .push_back((host.clone(), payload.clone()));
            while self.early_queue_updates.len() > EARLY_QUEUE_UPDATES {
                self.early_queue_updates.pop_front();
            }
            return;
        };
        let applied = session.update(cx, |session, cx| {
            let applied = session.host_queue.apply_update(payload);
            cx.notify();
            applied
        });
        if applied == fleet::queue::Applied::Resync {
            self.sync_queue(host, &agent_id, cx);
        }
    }

    /// Takes a queued message back, or sends it now (`now`), with everything
    /// queued before it; a miss is said in a toast.
    pub fn act_on_queued(
        &mut self,
        host: &HostId,
        agent_id: &str,
        message_id: &str,
        now: bool,
        cx: &mut Context<Self>,
    ) {
        let (request, done) = match now {
            true => (
                fleet::queue::promote_request(agent_id, message_id),
                "promoted",
            ),
            false => (
                fleet::queue::withdraw_request(agent_id, message_id),
                "withdrawn",
            ),
        };
        let task = self.write(host, request, cx);
        cx.spawn(async move |this, cx| {
            let missed = match task.await {
                Ok(payload) => fleet::queue::missed(&payload, done),
                Err(error) => Some(error),
            };
            if let Some(missed) = missed {
                let _ = this.update(cx, |store, cx| store.toast(missed, cx));
            }
        })
        .detach();
    }

    pub fn cancel(&mut self, host: &HostId, agent_id: &str, cx: &mut Context<Self>) {
        self.act(
            host,
            json!({ "type": "cancel_agent_request", "agentId": agent_id }),
            cx,
        );
    }

    pub fn answer_permission(
        &mut self,
        host: &HostId,
        agent_id: &str,
        permission_id: &str,
        response: Value,
        cx: &mut Context<Self>,
    ) {
        let message = json!({
            "type": "agent_permission_response",
            "agentId": agent_id,
            "requestId": permission_id,
            "response": response,
        });
        let key = (host.clone(), permission_id.to_string());
        let Some(link) = self.links.get(host) else {
            // Kept as a refusal, so the card can be answered again.
            let why = self.not_connected(host);
            self.refused_answers.insert(key, why.clone());
            self.toast(why, cx);
            cx.notify();
            return;
        };
        self.refused_answers.remove(&key);
        // The card stays until the daemon confirms with
        // agent_permission_resolved, so an answer lost to a reconnect or a
        // timeout can be given again. The resolution is the reply, matched
        // by the request's own id; a refusal comes back as an rpc_error with
        // that id (a request the daemon no longer has, as after it
        // restarted), and is shown instead of the card quietly coming back.
        // A lost connection or a timeout is kept the same way, so the card
        // is not left waiting on an answer that is not coming.
        let client = link.client.clone();
        let reply = cx.background_spawn(async move {
            client.request_with_timeout(message, ANSWER_TIMEOUT).await
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = reply.await {
                let message = match error {
                    paseo_client::Error::Rpc { message, .. } => message,
                    other => other.to_string(),
                };
                let _ = this.update(cx, |store, cx| {
                    store.refused_answers.insert(key, message.clone());
                    store.toast(format!("The agent did not get the answer: {message}"), cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Why the daemon refused the last answer to `permission_id`, if it did.
    pub fn answer_refused(&self, host: &HostId, permission_id: &str) -> Option<&str> {
        self.refused_answers
            .get(&(host.clone(), permission_id.to_string()))
            .map(String::as_str)
    }

    pub fn clear_attention(&mut self, host: &HostId, agent_id: &str, cx: &mut Context<Self>) {
        let needs = self.fleet.agent(host, agent_id).is_some_and(|a| {
            a.requires_attention && a.attention_reason.as_deref() != Some("permission")
        });
        if needs {
            let task = self.request(
                host,
                json!({ "type": "clear_agent_attention", "agentId": agent_id }),
                cx,
            );
            task.detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_find_jump_stays_until_a_conversation_applies_its_generation() {
        let mut session = AgentSession::new(&HostId::new("host-a"), "agent-1");
        assert!(session.find_jump.is_none());
        session.remember_find_jump("e1".into(), 11, "t".into());
        let first = session.find_jump.clone().unwrap().0;
        session.remember_find_jump("e1".into(), 12, "u".into());
        let (generation, epoch, seq, at) = session.find_jump.clone().unwrap();
        assert_ne!(generation, first);
        assert_eq!(epoch, "e1");
        assert_eq!(seq, 12);
        assert_eq!(at, "u");
        assert!(session.find_jump.is_some(), "applying it is the view's job");
    }

    #[test]
    fn a_settled_jump_is_cleared_and_a_newer_one_stays() {
        let mut session = AgentSession::new(&HostId::new("host-a"), "agent-1");
        session.remember_find_jump("e1".into(), 4, "2026-01-01T00:00:00Z".into());
        let first = session.find_jump.clone().unwrap().0;
        session.remember_find_jump("e1".into(), 8, "2026-01-01T00:00:02Z".into());
        let second = session.find_jump.clone().unwrap().0;
        session.finish_find_jump(first);
        assert_eq!(
            session.find_jump.clone().unwrap().0,
            second,
            "an older jump settling must not drop the newer hit"
        );
        session.finish_find_jump(second);
        assert!(session.find_jump.is_none());
    }
}
