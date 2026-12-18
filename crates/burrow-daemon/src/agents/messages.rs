//! Prompts to an agent: from its user, another agent (with Paseo's
//! `<paseo-message …/>` markers), a notice about a child, or a schedule.
//!
//! A send resolves the agent, keeps a person's images, and admits the
//! prompt to the agent's inbox ([`super::cell::AgentCell::admit`]). That is
//! all it does to the agent: the inbox decides when the prompt goes and
//! what goes with it (Paseo 0.19.1's delivery, [`super::inbox`]), and the
//! agent's pump sends it. The send then waits, for a while, to say what
//! became of the prompt, as its callers expect ([`Delivered`]).
//!
//! A prompt for an agent mid-turn is queued until the turn ends, steered
//! into it, or replaces it ([`super::receipt::resolve`]). A person's prompt
//! replaces the turn unless it says otherwise, and runs alone; an agent's,
//! unless it says otherwise, is steered in where the provider can and
//! queued where it cannot (`auto`), and a steer the turn will not take
//! waits for its end, so one agent never cuts another off unless it asks
//! to. Notices steer as agents' messages do, and a schedule's prompt starts
//! its run directly. A queued prompt is saved before
//! its sender is answered, and outlives a restart ([`super::queue`]).

use std::sync::Arc;
use std::time::Duration;

use burrow_provider::Image;
use tokio::time::Instant;

use super::cell::Admitted;
use super::envelope::Body;
use super::inbox::{End, How, Prompt, Sender, Switch, is_command};
use super::prompts::Stand;
use super::receipt::Behavior;
use super::turn::TurnOutcome;
use super::{pump, resolve};
use crate::daemon::Daemon;
use crate::ids;

/// How long a send waits to say which turn its prompt is in, when the
/// prompt is expected to go soon: an agent's steer or interrupt, or a
/// queued prompt for an agent that is idle (it goes once the inbox's quiet
/// window closes). After that it is answered as queued, and its sender
/// waits by message id.
const BIND_WAIT: Duration = Duration::from_secs(5);

/// What a wait for a prompt is told when neither the agent's inbox nor its
/// timeline knows of it. What waited when Burrow stopped was saved and is
/// back in the inbox, so this is a prompt never sent to the agent, or one
/// that ended without a turn before Burrow restarted.
const UNKNOWN: &str = "The agent has no prompt with this message id, waiting or delivered";

/// How often a provider switch waiting in line is looked at again, for its
/// move into the queue.
const SWITCH_LOOK: Duration = Duration::from_millis(200);

/// How long a provider switch's first turn may take to begin before its
/// sender is told it did not (`AGENT_RUN_START_TIMEOUT_MS`,
/// `agent-prompt.ts:386` at v0.19.1).
const RUN_START_WITHIN: Duration = Duration::from_secs(120);

/// `agent.provider.switch.request`: a person's prompt `text` that moves
/// the chat of the agent `key` names to `switch`'s provider first. With
/// `queue`, it waits in the queue for the running turn to end; else it
/// goes now, or after prompts queued for the provider it leaves. Answered
/// once its first turn on the new provider started, or it is queued.
///
/// One request of a message id at a time: a retry waits for the first and
/// is answered by what it left, kept with the agent (Paseo's message
/// receipts, `message-receipts/index.ts:43-110`; Codex's M7 review 6 and 13,
/// Gemini's 5). One whose first turn went is accepted again, and starts
/// nothing (queued, for one asked to queue: Codex's 27); one whose first
/// turn was about to go, or did not begin, is not known to have gone; one
/// that asks for something else under the same id is refused.
pub(crate) async fn send_switch(
    daemon: &Arc<Daemon>,
    key: &str,
    text: &str,
    message_id: String,
    images: Vec<Image>,
    switch: &Switch,
    queue: bool,
) -> Result<Delivered, String> {
    let agent_id = resolve(daemon, key)?;
    let asks = Asks {
        behavior: queue.then_some("queue"),
        at_admission: true,
        switch: Some(switch),
        ..Asks::default()
    };
    let from = Sender::Person;
    let fingerprint = fingerprint(text.trim(), &images, &from, &asks);
    let one = daemon.agents.request_lock(&agent_id, &message_id);
    let _one = one.lock().await;
    match super::switch::receipt(daemon, &agent_id, &message_id) {
        Some(receipt) if receipt.fingerprint != fingerprint => {
            return Err(super::cell::KEY_CONFLICT.into());
        }
        Some(receipt) if receipt.completed => {
            let delivery = if queue {
                Delivery::Queued
            } else {
                Delivery::Duplicate
            };
            return Ok(Delivered {
                agent_id,
                message_id,
                delivery,
                turn_id: None,
                receipt: None,
            });
        }
        Some(_) => return Err("agent_request_outcome_unknown".into()),
        None => {}
    }
    let id = Some(message_id.clone());
    let sent = deliver(daemon, &agent_id, text, id, images, asks, from).await;
    if let Ok(sent) = &sent
        && sent.delivery == Delivery::Started
    {
        let receipt = super::switch::Receipt {
            fingerprint,
            completed: true,
        };
        super::switch::keep_receipt(daemon, &agent_id, &message_id, receipt);
        // On disk before its sender hears (`writeJsonFileAtomic`).
        if let Some(persist) = daemon.read(|store| store.persist().cloned()) {
            let flushed = tokio::task::spawn_blocking(move || persist.flush()).await;
            if let Ok(Err(error)) = flushed {
                tracing::warn!(%error, agent_id, "a switch's receipt was not saved");
            }
        }
    }
    sent
}

/// What a sender asked a prompt to do to an agent that is mid-turn
/// (`activeTurnBehavior`), as the agent tools read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    /// Steer where the provider can; else an agent's waits until the turn
    /// ends, and a person's replaces the turn (Paseo 0.19.1's).
    Steer,
    /// Wait until the turn ends, even where it could be steered.
    Queue,
    /// Replace the turn.
    Interrupt,
}

impl Busy {
    /// As sent: `steer`, `queue` or `interrupt`; anything else is refused,
    /// as Paseo's schema refuses it. Unsent, an agent's prompt steers and a
    /// person's interrupts (`paseo-tools.ts:2185`, `session.ts:10203`).
    pub fn parse(value: Option<&str>, from_agent: bool) -> Result<Busy, String> {
        match value {
            Some("steer") => Ok(Busy::Steer),
            Some("queue") => Ok(Busy::Queue),
            Some("interrupt") => Ok(Busy::Interrupt),
            Some(other) => Err(format!(
                "activeTurnBehavior must be steer, queue or interrupt, not {other:?}"
            )),
            None if from_agent => Ok(Busy::Steer),
            None => Ok(Busy::Interrupt),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Busy::Steer => "steer",
            Busy::Queue => "queue",
            Busy::Interrupt => "interrupt",
        }
    }
}

/// What became of a prompt, as far as its send waited to see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// It started a turn.
    Started,
    /// It joined the running turn.
    Steered,
    /// It is in the agent's inbox: waiting for the running turn to end,
    /// held by a Stop, or not sent yet.
    Queued,
    /// It replaced the running turn.
    Interrupted,
    /// A retried send that was taken already.
    Duplicate,
}

impl Delivery {
    /// As receipts name it.
    pub fn name(&self) -> &'static str {
        match self {
            Delivery::Started => "started",
            Delivery::Steered => "steered",
            Delivery::Queued => "queued",
            Delivery::Interrupted => "interrupted",
            Delivery::Duplicate => "duplicate",
        }
    }
}

/// A prompt taken: the agent it went to (resolved), its message id, and
/// what became of it.
#[derive(Clone, Debug)]
pub struct Delivered {
    pub agent_id: String,
    pub message_id: String,
    pub delivery: Delivery,
    /// The turn it started or joined; none while it waits.
    pub turn_id: Option<String>,
    /// What its sender is told at admission, for a prompt admitted to the
    /// queue (every prompt but a person's steer or interrupt, and a retry).
    pub receipt: Option<Receipt>,
}

pub use super::receipt::Receipt;

/// What a send asks beyond its text: the behaviour towards a running turn
/// (`activeTurnBehavior`), the mode the agent is to be in for the turn the
/// prompt starts or joins (`sessionMode`), and when it is answered.
#[derive(Clone, Copy, Debug, Default)]
pub struct Asks<'a> {
    pub behavior: Option<&'a str>,
    pub mode: Option<&'a str>,
    /// Answer once the prompt is admitted and saved, with its receipt, as
    /// Paseo 0.19.1 answers a queued send: for agents' tools, and for a
    /// client that says it reads receipts (`agent_active_turn_behaviors`).
    /// Otherwise a queued prompt's send waits a few seconds to say which
    /// turn it got, as Burrow's sends did before. A person's steer or
    /// interrupt is answered with its turn either way.
    pub at_admission: bool,
    /// The host of the agent sending it, when not this one
    /// (`sourceAgentServerId`).
    pub source_server: Option<&'a str>,
    /// Whether its sender still wants it sent, asked as the queue admits it
    /// (a finish notice's watch, which a newer prompt may stop).
    pub wanted: Option<Wanted<'a>>,
    /// The provider the chat moves to before the prompt runs, on it
    /// (`agent.provider.switch.request`).
    pub switch: Option<&'a Switch>,
}

/// [`Asks::wanted`]: asked under the agent's queue's lock, so it may take
/// only locks that are leaves of the lock order ([`super::Agents`]).
#[derive(Clone, Copy)]
pub struct Wanted<'a>(pub &'a (dyn Fn() -> bool + Send + Sync));

impl std::fmt::Debug for Wanted<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wanted")
    }
}

impl<'a> Asks<'a> {
    /// Only a behaviour.
    pub fn behavior(behavior: Option<&'a str>) -> Self {
        Asks {
            behavior,
            ..Asks::default()
        }
    }
}

/// `send_agent_message_request`.
pub async fn send(
    daemon: &Arc<Daemon>,
    key: &str,
    text: &str,
    message_id: Option<String>,
    images: Vec<Image>,
    asks: Asks<'_>,
    source_agent: Option<&str>,
) -> Result<Delivered, String> {
    let from = match source_agent.filter(|s| !s.trim().is_empty()) {
        Some(sender) => Sender::Agent(sender.to_string()),
        None => Sender::Person,
    };
    deliver(daemon, key, text, message_id, images, asks, from).await
}

/// `send_agent_message_request` with `sourceName` (Burrow's own): a prompt
/// from a sender outside Burrow — a script, a CI job, an assistant on
/// another machine — delivered as another agent's message from `name`, so
/// clients show it as "From <name>" rather than as their user's prompt.
pub async fn send_from_outside(
    daemon: &Arc<Daemon>,
    key: &str,
    text: &str,
    message_id: Option<String>,
    images: Vec<Image>,
    asks: Asks<'_>,
    name: &str,
) -> Result<Delivered, String> {
    let from = Sender::Outside(outside_name(name)?);
    deliver(daemon, key, text, message_id, images, asks, from).await
}

/// A sender's name as messages show it: one line, trimmed, up to 64
/// characters.
fn outside_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.contains(['\n', '\r']) {
        return Err("A sender's name is one line of 1 to 64 characters".into());
    }
    Ok(name.to_string())
}

/// How a wait for a prompt ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Waited {
    /// It is in a turn: this one, when known.
    Bound {
        turn: Option<String>,
    },
    /// It got no turn, and will get none: rejected, not delivered, or taken
    /// back. `error` says why.
    Ended {
        error: String,
    },
    TimedOut,
}

/// Where a prompt was found to stand, by [`stood`].
enum Stood {
    Bound {
        turn: Option<String>,
        how: Option<How>,
    },
    Ended(String),
    /// A Stop holds it in the inbox, until the agent's next prompt.
    Held,
    TimedOut,
}

/// Waits until the prompt `message_id` no longer waits in `agent_id`'s
/// inbox: bound to the turn that took it, or ended without one. A prompt a
/// Stop holds keeps waiting, for the prompt that will carry it. One the
/// agent's table does not know of (Burrow restarted since) is looked for in
/// the timeline: its turn if it got there, else not delivered, so no
/// earlier turn is taken for it.
pub async fn wait_bound(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    message_id: &str,
    deadline: Option<Instant>,
) -> Waited {
    match stood(daemon, agent_id, message_id, deadline, false).await {
        Stood::Bound { turn, .. } => Waited::Bound { turn },
        Stood::Ended(error) => Waited::Ended { error },
        Stood::Held | Stood::TimedOut => Waited::TimedOut,
    }
}

/// [`wait_bound`] for a sender that gives up on a prompt a Stop holds: the
/// prompt is taken back out of the inbox then, and the wait ends. If a
/// person's prompt reopened the inbox first, it is no longer held and not
/// taken back, and the wait goes on until it has its turn.
pub(crate) async fn wait_bound_unless_held(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    message_id: &str,
) -> Waited {
    loop {
        match stood(daemon, agent_id, message_id, None, true).await {
            Stood::Bound { turn, .. } => return Waited::Bound { turn },
            Stood::Ended(error) => return Waited::Ended { error },
            Stood::TimedOut => return Waited::TimedOut,
            Stood::Held => {
                // For tests: the prompt is held, and not yet taken back. A
                // person's prompt can reopen the inbox in between.
                daemon.pause("withdraw");
                let took = (daemon.agents.known_cell(agent_id))
                    .is_some_and(|cell| cell.withdraw_held(message_id));
                if !took {
                    continue;
                }
                let error = "The agent was stopped before it got to the prompt".into();
                return Waited::Ended { error };
            }
        }
    }
}

async fn stood(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    message_id: &str,
    deadline: Option<Instant>,
    until_held: bool,
) -> Stood {
    let Some(cell) = daemon.agents.known_cell(agent_id) else {
        return in_timeline(daemon, agent_id, message_id);
    };
    // Watched before the first look, so a change between the two is seen.
    let mut moved = cell.changes();
    loop {
        match cell.stand(message_id) {
            Some(Stand::Waiting { held }) => {
                if held && until_held {
                    return Stood::Held;
                }
            }
            Some(Stand::Bound { turn, how, .. }) => {
                return Stood::Bound {
                    turn: Some(turn.turn_id),
                    how: Some(how),
                };
            }
            Some(Stand::Ended(end)) => {
                return Stood::Ended(match end {
                    End::Rejected { error } => error,
                    End::Undelivered { reason } => reason,
                    End::Cleared(closure) => super::inbox::cleared(closure).into(),
                    End::Withdrawn => "The prompt was taken back before the agent got to it".into(),
                });
            }
            None => return in_timeline(daemon, agent_id, message_id),
        }
        let changed = moved.changed();
        let changed = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, changed).await {
                Ok(changed) => changed,
                Err(_) => return Stood::TimedOut,
            },
            None => changed.await,
        };
        if changed.is_err() {
            return in_timeline(daemon, agent_id, message_id);
        }
    }
}

/// Where the prompt `message_id` went, by the agent's timeline: the turn its
/// row was recorded in, or unknown when it never got there.
fn in_timeline(daemon: &Daemon, agent_id: &str, message_id: &str) -> Stood {
    match row_of(daemon, agent_id, message_id) {
        Some(turn) => Stood::Bound { turn, how: None },
        None => Stood::Ended(UNKNOWN.into()),
    }
}

/// The turn of the agent's timeline row for the prompt `message_id`
/// (`Some(None)` for a row outside a turn), if it has one: the prompt
/// reached the agent.
pub(super) fn row_of(daemon: &Daemon, agent_id: &str, message_id: &str) -> Option<Option<String>> {
    row_after(daemon, agent_id, message_id, None)
}

/// [`row_of`], counting only rows after the row `after`.
pub(super) fn row_after(
    daemon: &Daemon,
    agent_id: &str,
    message_id: &str,
    after: Option<u64>,
) -> Option<Option<String>> {
    let call = format!("paseo-agent-message:{message_id}");
    daemon.apply(|store| {
        let found = store.ensure_timeline(agent_id).and_then(|timeline| {
            (timeline.rows().iter().rev())
                .take_while(|row| after.is_none_or(|after| row.seq > after))
                .find(|row| {
                    row.item["messageId"] == message_id || row.item["callId"] == call.as_str()
                })
                .map(|row| row.turn_id.clone())
        });
        (found, Vec::new())
    })
}

/// [`wait_bound`] for up to `timeout_ms` (none or 0: no limit), and what is
/// left of it after.
pub async fn wait_bound_within(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    message_id: &str,
    timeout_ms: Option<u64>,
) -> (Waited, Option<u64>) {
    let limit = timeout_ms.filter(|ms| *ms > 0).map(Duration::from_millis);
    let begun = Instant::now();
    let waited = wait_bound(daemon, agent_id, message_id, limit.map(|l| begun + l)).await;
    let left = limit.map(|l| l.saturating_sub(begun.elapsed()).as_millis().max(1) as u64);
    (waited, left)
}

/// A schedule's prompt, as Paseo's `formatSystemNotificationPrompt` sends
/// it: not a queue entry, but the run started directly
/// (`schedule/service.ts:1012-1032` at v0.19.1), so no client sees it in
/// the agent's queue. It goes alone, in its place in line, and is answered
/// with its turn. The provider gets it with a `kind="schedule"` marker,
/// and the timeline has it as a `heartbeat` call, as Paseo projects such a
/// prompt.
pub(crate) async fn send_system(
    daemon: &Arc<Daemon>,
    key: &str,
    body: &str,
) -> Result<Delivered, String> {
    let asks = Asks::default();
    deliver(daemon, key, body, None, Vec::new(), asks, Sender::System).await
}

/// A notice that an agent finished, failed or needs permission, to the
/// agent that asked to be told (Paseo 0.19.1's finish notifications), under
/// its stable `message_id`, so the same notice sent again is a duplicate
/// the recipient's queue refuses: it steers into the recipient's running
/// turn (queued behind one that cannot be steered), after the quiet window,
/// so notices that come together are one steer. It is from `child`, with
/// an `agent-notification` marker whose `event` is `finished`, `errored`,
/// `permission-required` or `closed`, and `server`, the host of a `child`
/// that is not on this one. An archived recipient is left archived.
/// Answered once it is admitted and saved.
pub(crate) async fn send_notice_once(
    daemon: &Arc<Daemon>,
    recipient: &str,
    (child, server, title): (&str, Option<&str>, &str),
    (event, body): (&str, &str),
    message_id: String,
    wanted: &(dyn Fn() -> bool + Send + Sync),
) -> Result<Delivered, String> {
    // Not queued to wait on an archived recipient: answered at admission,
    // it would otherwise be refused only once the queue sends it.
    if daemon.read(|store| store.archived.contains_key(recipient)) {
        return Err(super::inbox::LEFT_ARCHIVED.into());
    }
    let (from, id) = (notice(child, event, title), Some(message_id));
    let asks = Asks {
        at_admission: true,
        source_server: server.filter(|s| !s.is_empty() && *s != daemon.config.server_id),
        wanted: Some(Wanted(wanted)),
        ..Asks::default()
    };
    deliver(daemon, recipient, body, id, Vec::new(), asks, from).await
}

fn notice(child: &str, event: &str, title: &str) -> Sender {
    Sender::Notice {
        child: child.to_string(),
        event: event.to_string(),
        title: Some(title.to_string()),
    }
}

/// Takes one prompt for the agent `key` names: `asks` is the behaviour its
/// sender asked for, if any, and the mode. A mode the agent cannot take
/// refuses the send; one it can is the prompt's, and is the agent's only
/// when the prompt's turn begins ([`super::dispatch`]), so a message that
/// waits behind a turn does not change the mode that turn runs in.
async fn deliver(
    daemon: &Arc<Daemon>,
    key: &str,
    text: &str,
    message_id: Option<String>,
    images: Vec<Image>,
    asks: Asks<'_>,
    from: Sender,
) -> Result<Delivered, String> {
    let agent_id = resolve(daemon, key)?;
    // Paseo's words (`delivery.ts:1253-1255` at v0.19.1).
    if text.trim().is_empty() && images.is_empty() {
        return Err("Agent message is empty".into());
    }
    super::until_provider_of(daemon, &agent_id).await;
    let requested = asks.behavior;
    let mode = asks.mode.filter(|mode| !mode.is_empty());
    if let Some(mode) = mode {
        super::check_mode(daemon, &agent_id, mode)?;
    }
    let person = matches!(from, Sender::Person);
    // A sender of this host, its host named or not (Paseo normalizes it,
    // `normalizeServerId`, `finish-subscriptions/index.ts:122-124`).
    let local = (asks.source_server).is_none_or(|s| s.is_empty() || s == daemon.config.server_id);
    let reporter = match &from {
        Sender::Agent(sender) if local => Some(sender.clone()),
        _ => None,
    };
    // Sends to the agent are admitted in the order they came: each takes
    // its place in line before the next, its images kept first (Paseo
    // admits a message in memory before it writes them, so a later one
    // never goes ahead of it, `delivery.ts:1287-1290`; Codex's M7 review 11
    // and M7b 7, Gemini's M7b 9). Storage that stalls holds up the sends
    // after it, never the agent's work or its CLI's exit (B7).
    let cell = daemon.agents.cell(&agent_id);
    let in_line = cell.admission.lock().await;
    // Images are kept, unlike Paseo, so other clients can show a person's,
    // and the agent's saved queue names them by file: before the prompt is
    // admitted, so it is never sent or saved without them. A provider
    // switch's that cannot be written refuses it, as Paseo's failed save
    // rejects it (Codex's M7 review 25).
    let switching = asks.switch.is_some();
    let kept = if !images.is_empty() {
        // For tests: storing the images.
        daemon.pause("attachments-keep");
        let (keeper, kept) = (daemon.clone(), images.clone());
        let written = tokio::task::spawn_blocking(move || match switching {
            true => keeper.attachments.keep_all(&kept),
            false => Ok(keeper.attachments.keep(&kept)),
        });
        let written = written.await.unwrap_or_else(|error| Err(error.to_string()));
        written.map_err(|error| format!("The message could not be saved: {error}"))?
    } else {
        Vec::new()
    };
    let fingerprint = fingerprint(text.trim(), &images, &from, &asks);
    let client_message_id = message_id.unwrap_or_else(ids::agent_id);
    let delivered = |delivery, turn_id, receipt| Delivered {
        agent_id: agent_id.clone(),
        message_id: client_message_id.clone(),
        delivery,
        turn_id,
        receipt,
    };
    let server = asks.source_server.filter(|server| !server.is_empty());
    // Kept as sent: the queue shows it so, and only the marker's body
    // drops leading whitespace (`delivery.ts:1274`, `envelope.ts:124` at
    // v0.19.1).
    let mut body = Body::new(daemon, &from, server, &client_message_id, text);
    body.fingerprint = fingerprint;
    let body = body.with_images(&from, images, kept);
    let prompt = Prompt {
        id: client_message_id.clone(),
        // A notice leaves an archived recipient archived.
        unarchive: !matches!(from, Sender::Notice { .. }),
        // A person's command goes to the provider raw, and alone.
        alone: person && is_command(text),
        from,
        body,
        mode: mode.map(str::to_string),
        switch: asks.switch.cloned().map(Box::new),
    };
    let steer = can_steer(daemon, &agent_id);
    let wanted = asks.wanted.map(|wanted| wanted.0);
    let admitted = cell.admit_wanted(prompt, requested, steer, fingerprint, wanted);
    drop(in_line);
    let admitted = admitted?;
    let (behavior, running, receipt) = match admitted {
        // A retry of a send still queued: its receipt, once it is saved
        // (`enqueueMessage`, `delivery.ts:1257-1262` at v0.19.1).
        Admitted::Duplicate {
            receipt: Some(receipt),
        } => {
            cell.saved().await?;
            return Ok(delivered(Delivery::Queued, None, Some(receipt)));
        }
        // A send taken already, perhaps by an earlier CLI: nothing to start.
        Admitted::Duplicate { receipt: None } => {
            return Ok(delivered(Delivery::Duplicate, None, None));
        }
        Admitted::Taken {
            behavior,
            running,
            receipt,
        } => (behavior, running, receipt),
    };
    // For tests: the prompt is in the inbox and its id is remembered. The
    // pump may still be short of taking the batch, so more sends can arrive.
    daemon.pause("admitted");
    pump::ensure(daemon, &agent_id, &cell);
    // Saved before its sender is answered (`delivery.ts:1290-1292` at
    // v0.19.1). A person's prompt that does not wait its turn, and a
    // schedule's firing, are not queued ones (they have no receipt), and are
    // not saved. One that cannot be saved is taken back
    // and refused, unless the provider has it already: subscribers never
    // saw it, as its update is published only once it is saved.
    let direct = receipt.is_none();
    if !direct && let Err(error) = cell.saved().await {
        if cell.retract(&client_message_id) {
            return Err(format!("The message could not be saved: {error}"));
        }
        tracing::warn!(%error, agent_id, "a message was taken before it was saved");
    }
    // An agent messaging the agent watching it reports to it itself: that
    // turn's end needs no notice, unless it works on. Announced once the
    // message is saved, as Paseo announces an enqueue only then (`onEnqueued`,
    // `delivery.ts:1290-1293` and `finish-subscriptions/index.ts:126-142` at
    // v0.19.1; Codex's M6 review 15).
    if let Some(child) = &reporter {
        crate::mcp::finish::reported(daemon, &agent_id, child);
    }

    // The prompt is the inbox's now: a queued one's sender may be answered
    // with its receipt (`enqueueMessage`, `delivery.ts:1242-1291` at
    // v0.19.1), built at admission.
    if receipt.is_some() && asks.at_admission {
        return Ok(delivered(Delivery::Queued, None, receipt));
    }
    // A provider switch that does not wait its turn is answered once its
    // first turn on the provider it moves to has started, or it failed, or
    // once it is queued after all, behind prompts that came for the
    // provider it leaves while it waited in line (`session.ts:10023-10049`).
    if direct && asks.switch.is_some() {
        let mut moved = cell.changes();
        // From when its prompt went to the provider, as Paseo's start wait
        // runs from its dispatch, not from the request (Codex's M7b review
        // 16).
        let mut start_by = None;
        loop {
            // Queued after all: saved before its sender hears so, or taken
            // back (Gemini's M7 review 9).
            if cell.is_queued(&client_message_id) {
                if let Err(error) = cell.saved().await
                    && cell.retract(&client_message_id)
                {
                    return Err(format!("The message could not be saved: {error}"));
                }
                return Ok(delivered(Delivery::Queued, None, None));
            }
            match cell.stand(&client_message_id) {
                // Its turn on the new provider began: the provider took the
                // prompt. One that ended before it did (refused, closed,
                // stopped) is the switch's failure, the chat moved
                // (`waitForAgentRunStartWithTimeout`, `session.ts:10036-
                // 10047`; Codex's M7 review 2 and M7b 6, Gemini's M7b 4).
                Some(Stand::Bound { turn, .. }) if cell.begun(&turn.turn_id) => {
                    return Ok(delivered(Delivery::Started, Some(turn.turn_id), None));
                }
                Some(Stand::Bound {
                    turn,
                    taken: Some(_),
                    ..
                }) => {
                    return match cell.outcome(&turn.turn_id) {
                        // It ran to its end: it was taken.
                        Some(TurnOutcome::Completed { .. }) => {
                            Ok(delivered(Delivery::Started, Some(turn.turn_id), None))
                        }
                        outcome => Err(not_started(outcome)),
                    };
                }
                // Its session was let go of before the CLI took it (the
                // agent closed, deleted or archived).
                Some(Stand::Bound { turn, .. })
                    if cell.session().map(|live| live.generation) != Some(turn.generation) =>
                {
                    return Err(not_started(None));
                }
                Some(Stand::Bound { .. })
                    if *start_by.get_or_insert_with(|| Instant::now() + RUN_START_WITHIN)
                        <= Instant::now() =>
                {
                    let provider = (daemon.read(|store| store.agent(&agent_id).cloned()))
                        .map_or("provider".to_string(), |agent| agent.provider);
                    return Err(format!(
                        "{provider} run did not start within {} seconds (phase: run start)",
                        RUN_START_WITHIN.as_secs()
                    ));
                }
                Some(Stand::Bound { .. }) => {}
                Some(Stand::Ended(
                    End::Rejected { error } | End::Undelivered { reason: error },
                )) => {
                    return Err(error);
                }
                Some(Stand::Ended(End::Cleared(closure))) => {
                    return Err(super::inbox::cleared(closure).into());
                }
                Some(Stand::Ended(End::Withdrawn)) | None => return Err(UNKNOWN.into()),
                Some(Stand::Waiting { .. }) => {}
            }
            // Its move into the queue moves nothing a waiter hears of.
            let changed = tokio::time::timeout(SWITCH_LOOK, moved.changed()).await;
            if matches!(changed, Ok(Err(_))) {
                return Err(UNKNOWN.into());
            }
        }
    }
    // What follows only reports on it, as Burrow's sends did before the
    // inbox, for clients that wait to hear which turn it got.
    let deadline = match behavior {
        // It waits for the running turn's end; its sender does not.
        Behavior::Queue if running => return Ok(delivered(Delivery::Queued, None, receipt)),
        // A prompt that does not wait its turn is answered with its turn,
        // as Paseo's apps expect, however long the turn it replaces takes
        // to end.
        _ if direct => None,
        _ => Some(Instant::now() + BIND_WAIT),
    };
    // A prompt held (by a Stop, or a batch that failed for a passing reason)
    // is answered as queued at once: Paseo's waits return at holds too
    // (`delivery.ts:1505-1542` at v0.19.1).
    match stood(daemon, &agent_id, &client_message_id, deadline, true).await {
        Stood::Bound { turn, how } => {
            let delivery = match how {
                Some(How::Steered) => Delivery::Steered,
                Some(How::Replaced) => Delivery::Interrupted,
                Some(How::Started) | None => Delivery::Started,
            };
            Ok(delivered(delivery, turn, receipt))
        }
        Stood::Ended(error) => Err(error),
        Stood::Held | Stood::TimedOut => Ok(delivered(Delivery::Queued, None, receipt)),
    }
}

/// Why a provider switch's first turn did not start, from how it ended.
fn not_started(outcome: Option<TurnOutcome>) -> String {
    match outcome {
        Some(TurnOutcome::Failed { error, .. }) => error,
        Some(TurnOutcome::Undelivered { reason }) => reason,
        Some(TurnOutcome::Canceled { .. }) => "The run was canceled before it started".into(),
        _ => "The agent's session ended before the run started".into(),
    }
}

/// What a send asks for, as one number, so a retry under the same message
/// id is told from another send that reuses it (Paseo's
/// `fingerprintRequest`: the text, images, sender, mode and behaviour).
/// SHA-256, not the standard library's hasher, whose output may change
/// with the toolchain: the number is saved with the queue, and a retry
/// after an upgrade must still match it. Each part goes in with its length,
/// so two sends cannot run together into one input.
fn fingerprint(text: &str, images: &[Image], from: &Sender, asks: &Asks<'_>) -> u64 {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    let mut part = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    part(text.as_bytes());
    for image in images {
        part(image.mime_type.as_bytes());
        part(image.data.as_bytes());
    }
    part(format!("{from:?}").as_bytes());
    let mode = asks.mode.filter(|mode| !mode.is_empty());
    part(mode.unwrap_or("\u{0}").as_bytes());
    // A switch's request leaves its behaviour out (Codex's M7 review 27).
    let behavior = asks.behavior.filter(|_| asks.switch.is_none());
    part(behavior.map(str::trim).unwrap_or("\u{0}").as_bytes());
    // Only when there is one, so a send without it hashes as before.
    if let Some(server) = asks.source_server {
        part(b"sourceAgentServerId");
        part(server.as_bytes());
    }
    // A switch's target and settings are its request's, every setting
    // there, `null` when not sent (`fingerprintRequest` of the switch
    // request, `session.ts:9961-9970`).
    if let Some(switch) = asks.switch {
        part(b"providerSwitch");
        part(switch.request_json().to_string().as_bytes());
    }
    let digest = hasher.finalize();
    u64::from_le_bytes(
        digest[..8]
            .try_into()
            .expect("a SHA-256 digest is 32 bytes"),
    )
}

/// Whether the agent's provider takes a message into a running turn: its
/// session's, or what its provider says when it has none.
fn can_steer(daemon: &Daemon, agent_id: &str) -> bool {
    if let Some(live) = daemon.agents.live(agent_id) {
        return live.info.capabilities.steer;
    }
    let provider = daemon.read(|store| store.find_agent(agent_id).map(|a| a.provider.clone()));
    (provider.and_then(|id| daemon.agents.provider(&id)))
        .is_some_and(|provider| provider.info().capabilities.steer)
}

#[cfg(test)]
mod tests {
    use super::super::cell::ActiveRun;
    use super::super::inbox::QUEUE_CAP;
    use super::super::live::{Holding, ensure_live, interrupt};
    use super::*;
    use crate::daemon::Config;
    use burrow_protocol::directory::AgentStatus;
    use burrow_provider::Command;
    use burrow_provider::controlled::ControlledProvider;
    use burrow_provider::echo::EchoProvider;

    async fn agent_of(provider: Arc<dyn burrow_provider::Provider>) -> (Arc<Daemon>, String) {
        let daemon = Daemon::new(Config::ephemeral());
        let id = provider.info().id;
        daemon.agents.register(provider);
        let cwd = std::env::temp_dir().join(format!("burrow-start-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let request = super::super::CreateAgent {
            provider: id,
            cwd: cwd.to_string_lossy().into(),
            ..Default::default()
        };
        let agent = super::super::create(&daemon, request)
            .await
            .expect("create");
        let _ = std::fs::remove_dir(&cwd);
        (daemon, agent.id)
    }

    /// 0.2.2 review: a send refused (the inbox was full) is not remembered,
    /// so sending it again once there is room queues it, not "duplicate".
    #[tokio::test]
    async fn a_refused_send_can_be_sent_again() {
        let (controlled, _sessions) = ControlledProvider::new("controlled");
        let (daemon, agent_id) = agent_of(Arc::new(controlled)).await;
        let send = |id: String, behavior: Option<&'static str>| {
            let daemon = daemon.clone();
            let agent_id = agent_id.clone();
            async move {
                let (id, from, asks) = (Some(id), Sender::Person, Asks::behavior(behavior));
                deliver(&daemon, &agent_id, "hello", id, Vec::new(), asks, from)
                    .await
                    .map(|d| d.delivery)
            }
        };
        // A turn runs (the CLI never ends it), so queued sends wait.
        assert_eq!(send("first".into(), None).await, Ok(Delivery::Started));
        for n in 0..QUEUE_CAP {
            let queued = send(format!("m-{n}"), Some("queue")).await;
            assert_eq!(queued, Ok(Delivery::Queued));
        }
        let refused = send("again".into(), Some("queue")).await;
        let full = format!("{QUEUE_CAP} prompts waiting");
        assert!(refused.is_err_and(|e| e.contains(&full)));
        daemon.agents.cell(&agent_id).withdraw("m-0");
        assert_eq!(
            send("again".into(), Some("queue")).await,
            Ok(Delivery::Queued)
        );
        // A retry while it waits is answered with its receipt, as queued.
        assert_eq!(
            send("again".into(), Some("queue")).await,
            Ok(Delivery::Queued)
        );
        // One taken back can be sent again too.
        assert_eq!(
            wait_bound(&daemon, &agent_id, "m-0", None).await,
            Waited::Ended {
                error: "The prompt was taken back before the agent got to it".into()
            }
        );
        daemon.agents.cell(&agent_id).withdraw("m-1");
        assert_eq!(
            send("m-0".into(), Some("queue")).await,
            Ok(Delivery::Queued)
        );
        daemon.agents.shutdown();
    }

    /// A message with no text and no image is refused, and starts nothing
    /// (`delivery.ts:1253-1255` at v0.19.1).
    #[tokio::test]
    async fn an_empty_message_is_refused() {
        let echo = EchoProvider {
            chunk_delay: Duration::ZERO,
            slow_delay: Duration::ZERO,
        };
        let (daemon, agent_id) = agent_of(Arc::new(echo)).await;
        let (id, asks) = (&agent_id, Asks::default());
        for from in [Sender::Person, Sender::Agent("sender".into())] {
            let blank = deliver(&daemon, id, " \n ", None, vec![], asks, from);
            let sent = blank.await.map(|d| d.delivery);
            assert_eq!(sent, Err("Agent message is empty".into()));
        }
        assert!(!daemon.agents.cell(&agent_id).has_pending(), "it was taken");
        daemon.agents.shutdown();
    }

    /// Paseo's `agent_request_key_conflict` (`delivery.ts:1257-1261`,
    /// `message-receipts/index.ts:85-89`): a retry of a send under its
    /// message id is the same send; another send reusing the id with other
    /// content is refused, not taken for a duplicate and dropped.
    #[tokio::test]
    async fn a_message_id_reused_for_other_content_is_refused() {
        let (controlled, _sessions) = ControlledProvider::new("controlled");
        let (daemon, agent_id) = agent_of(Arc::new(controlled)).await;
        let send = |text: &'static str, id: &'static str| {
            let daemon = daemon.clone();
            let agent_id = agent_id.clone();
            async move {
                let (asks, id) = (Asks::behavior(Some("queue")), Some(id.to_string()));
                let sent = deliver(&daemon, &agent_id, text, id, vec![], asks, Sender::Person);
                sent.await.map(|d| d.delivery)
            }
        };
        let first = send("first", "m-first");
        assert_eq!(first.await, Ok(Delivery::Started));
        assert_eq!(send("hello", "m-1").await, Ok(Delivery::Queued));
        // Still queued: the same receipt again.
        assert_eq!(send("hello", "m-1").await, Ok(Delivery::Queued));
        assert_eq!(
            send("something else", "m-1").await,
            Err("agent_request_key_conflict".to_string())
        );
        daemon.agents.shutdown();
    }

    /// A notice for an archived agent leaves it archived and is not kept:
    /// it ends, saying why, rather than holding the agent's inbox until
    /// something reopens it (Paseo's silent no-op, `agent-prompt.ts:525-528`
    /// at v0.19.1).
    #[tokio::test]
    async fn a_notice_for_an_archived_agent_is_dropped_not_held() {
        let echo = EchoProvider {
            chunk_delay: Duration::ZERO,
            slow_delay: Duration::ZERO,
        };
        let (daemon, agent_id) = agent_of(Arc::new(echo)).await;
        super::super::archive(&daemon, &agent_id)
            .await
            .expect("archived");
        let (child, said) = (("child", None, "Child"), ("finished", "done"));
        let sent = send_notice_once(&daemon, &agent_id, child, said, "n1".into(), &|| true).await;
        let error = sent.expect_err("not delivered");
        assert!(error.contains("is archived"), "{error}");
        let cell = daemon.agents.cell(&agent_id);
        assert!(!cell.has_pending());
        assert_eq!(cell.stand("never"), None);
        let archived = daemon.read(|store| store.archived.contains_key(&agent_id));
        assert!(archived, "it unarchived the agent");
        daemon.agents.shutdown();
    }

    /// 0.2.2 review: an interrupt waiting under the agent's lock ends with
    /// the session, not after its grace; and the interrupter, which holds
    /// the lock the session's own cleanup waits for, cleans the session up,
    /// so what it reads next says the agent is closed (B6). The session's
    /// own cleanup then finds nothing to do.
    #[tokio::test]
    async fn a_session_ends_after_the_send_holding_its_gate() {
        let echo = EchoProvider {
            chunk_delay: Duration::ZERO,
            slow_delay: Duration::ZERO,
        };
        let (daemon, agent_id) = agent_of(Arc::new(echo)).await;
        let live = ensure_live(&daemon, &agent_id).expect("live");
        let cell = daemon.agents.cell(&agent_id);
        let gate = cell.op.lock().await;
        live.run().run = Some(ActiveRun::new("t1".into()));
        live.commands.send(Command::Shutdown).unwrap();
        let stop = super::super::turn::CancelCause::Stop;
        let interrupted = tokio::time::timeout(
            Duration::from_secs(5),
            interrupt(&daemon, &agent_id, &live, stop, Holding::Op),
        )
        .await;
        assert_eq!(interrupted, Ok(Ok(())));
        assert!(*live.ended.borrow());
        assert!(
            daemon.agents.live(&agent_id).is_none(),
            "the interrupter let the ended session go"
        );
        let closed = |daemon: &Daemon| {
            let after = daemon
                .read(|store| store.agent(&agent_id).cloned())
                .unwrap();
            after.status == AgentStatus::Closed && after.active_turn.is_none()
        };
        assert!(closed(&daemon), "closed before the gate is let go of");
        drop(gate);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(closed(&daemon));
    }

    /// A Stop holds a queued prompt. Before the waiter takes it back, a
    /// person's prompt reopens the inbox (Paseo 0.19.1's `reopenHeld`,
    /// `delivery.ts:1141-1155`): the prompt is no longer held, so it is not
    /// taken back, and runs after the person's turn. The waiter is told
    /// that turn, not that the prompt was withdrawn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_held_prompt_a_persons_prompt_reopens_is_not_reported_withdrawn() {
        let config = Config::ephemeral();
        let barriers = config.barriers.clone();
        let daemon = Daemon::new(config);
        let (controlled, mut sessions) = ControlledProvider::new("controlled");
        daemon.agents.register(Arc::new(controlled));
        let cwd = std::env::temp_dir().join(format!("burrow-rider-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let agent = super::super::create(
            &daemon,
            super::super::CreateAgent {
                provider: "controlled".into(),
                cwd: cwd.to_string_lossy().into(),
                ..Default::default()
            },
        )
        .await
        .expect("create");
        let _ = std::fs::remove_dir_all(&cwd);
        let agent_id = agent.id;

        let send =
            |text: &'static str, id: &'static str, from: Sender, behavior: Option<&'static str>| {
                let daemon = daemon.clone();
                let agent_id = agent_id.clone();
                async move {
                    deliver(
                        &daemon,
                        &agent_id,
                        text,
                        Some(id.into()),
                        Vec::new(),
                        Asks::behavior(behavior),
                        from,
                    )
                    .await
                }
            };
        let started = send("t", "m-t", Sender::Person, None)
            .await
            .expect("the turn starts");
        assert_eq!(started.delivery, Delivery::Started);
        let mut cli = sessions.next().await;
        let _ = cli.prompt().await;

        let queued = send(
            "the report",
            "report",
            Sender::Agent("schedule".into()),
            Some("queue"),
        )
        .await
        .expect("queued");
        assert_eq!(queued.delivery, Delivery::Queued);

        let live = daemon.agents.live(&agent_id).expect("a session");
        let stopping = tokio::spawn({
            let daemon = daemon.clone();
            let agent_id = agent_id.clone();
            async move {
                interrupt(
                    &daemon,
                    &agent_id,
                    &live,
                    super::super::turn::CancelCause::Stop,
                    Holding::Nothing,
                )
                .await
            }
        });
        let _ = cli.interrupt().await;
        cli.canceled(started.turn_id.as_deref().unwrap());
        stopping.await.unwrap().expect("the stop ends the turn");

        let gate = barriers.arm("withdraw");
        let waiting = tokio::spawn({
            let daemon = daemon.clone();
            let agent_id = agent_id.clone();
            async move { wait_bound_unless_held(&daemon, &agent_id, "report").await }
        });
        tokio::time::timeout(Duration::from_secs(5), gate.reached())
            .await
            .expect("the waiter never got to the withdrawal");

        let go = send("go on", "m-go", Sender::Person, None)
            .await
            .expect("the person's turn");
        gate.release();
        // The person's prompt runs alone; the report goes after its turn.
        let alone = cli.prompt().await;
        assert_eq!(alone.text, "go on");
        assert_eq!(go.turn_id.as_deref(), Some(alone.turn_id.as_str()));
        cli.started(&alone.turn_id);
        cli.complete(&alone.turn_id);
        let after = cli.prompt().await;
        assert!(after.text.contains("the report"), "{after:?}");
        let waited = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the waiter did not finish")
            .unwrap();
        assert_eq!(
            waited,
            Waited::Bound {
                turn: Some(after.turn_id.clone())
            },
            "the prompt ran and was reported withdrawn"
        );
        daemon.agents.shutdown();
    }

    /// The CLI starts a turn while its session is opening. That turn is the
    /// agent's: the opening snapshot must not put the agent back to idle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_the_cli_starts_while_the_session_opens_stays_running() {
        let config = Config::ephemeral();
        let barriers = config.barriers.clone();
        let daemon = Daemon::new(config);
        let (controlled, mut sessions) = ControlledProvider::new("controlled");
        daemon.agents.register(Arc::new(controlled));
        let cwd = std::env::temp_dir().join(format!("burrow-open-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let gate = barriers.arm("session-open");
        let cwd_for_create = cwd.clone();
        let opened = tokio::spawn({
            let daemon = daemon.clone();
            async move {
                super::super::create(
                    &daemon,
                    super::super::CreateAgent {
                        provider: "controlled".into(),
                        cwd: cwd_for_create.to_string_lossy().into(),
                        ..Default::default()
                    },
                )
                .await
            }
        });
        let cli = sessions.next().await;
        tokio::time::timeout(Duration::from_secs(5), gate.reached())
            .await
            .expect("the session never paused while opening");
        let agent_id = daemon.read(|store| {
            store
                .agents
                .iter()
                .next()
                .map(|(agent, _)| agent.id.clone())
                .unwrap()
        });
        cli.self_started("own-1");
        let running = async {
            loop {
                let status = daemon.read(|store| {
                    store
                        .agent(&agent_id)
                        .map(|agent| agent.status)
                        .unwrap_or(AgentStatus::Closed)
                });
                if status == AgentStatus::Running {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("the CLI's turn was not published");
        gate.release();
        opened.await.unwrap().expect("the session opens");
        let status = daemon.read(|store| store.agent(&agent_id).unwrap().status);
        let turn = daemon.read(|store| {
            store
                .agent(&agent_id)
                .and_then(|agent| agent.active_turn.clone())
                .map(|turn| turn.turn_id)
        });
        assert_eq!(
            status,
            AgentStatus::Running,
            "the opening snapshot cleared the turn"
        );
        assert!(turn.is_some(), "the opening snapshot cleared the turn");
        let _ = std::fs::remove_dir_all(&cwd);
        daemon.agents.shutdown();
    }
}
