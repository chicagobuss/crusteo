//! The one place a batch from an agent's inbox becomes a turn's commands:
//! the prompt that starts a turn, a steer into the running one, and the
//! interrupt that makes way for a replacement. The agent's pump
//! ([`super::pump`]) calls [`run`] for one batch at a time, under the
//! agent's operation lock, and tells the inbox what became of it.
//!
//! The provider's admission (Paseo's `admit()`) is [`begin`] and [`steer`]:
//! with the run held, the batch is confirmed with the inbox (a Stop or a
//! withdrawal since it was released voids it), and only then are its
//! prompts recorded and the command sent.

use std::sync::Arc;

use burrow_protocol::directory::{ActiveTurn, AgentStatus};
use burrow_provider::{Command, SteerAnswer};
use serde_json::json;
use tokio::sync::oneshot;
use tracing::debug;

use super::cell::{ActiveRun, AgentCell};
use super::envelope::{Body, combine};
use super::inbox::{Batch, BatchKind, Dispatch, Facts, Prompt, Sender};
use super::live::{
    Holding, Live, abandon_turn, active_run, ensure_live, interrupt_turn, session_exited,
};
use super::requests::takes_mode;
use super::turn::{CancelCause, TurnKey};
use super::{derive_title, record, stream, unarchive, update};
use crate::clock;
use crate::daemon::Daemon;

/// How often a replacement interrupts again when, once the turn it cut off
/// has ended, the CLI has started a run of its own.
const REPLACE_ROUNDS: usize = 3;

/// How long a batch waits for a session that reads no more commands to say
/// it ended, before it is sent there anyway (and fails).
const ENDING_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Sends one batch, and says what became of it. Called under the agent's
/// lock.
pub(super) async fn run(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    cell: &AgentCell,
    batch: &Batch,
) -> Dispatch {
    // A deleted agent, or a stopping daemon: nothing more is sent.
    if cell.closed() {
        return Dispatch::Stopped;
    }
    // A session whose CLI has exited and is not cleaned up yet is cleaned up
    // here (B4), before the agent's record is looked at for the batch. The
    // batch itself outlives the session: it starts the next one.
    if let Some(live) = cell.session()
        && *live.ended.borrow()
    {
        session_exited(daemon, agent_id, &live);
    }
    // Before a CLI is started for it: a Stop or a withdrawal voids it.
    if !cell.stands(batch) {
        return Dispatch::Stopped;
    }
    // The queue says the batch is dispatching (it was saved so when it was
    // released) before the CLI can have it: after a crash, its prompts are
    // looked for in the timeline, not sent blind (`markDispatching`,
    // `delivery.ts:607-620` at v0.19.1). Unsaved, nothing goes, and the
    // prompts stay queued.
    if !batch.direct
        && let Err(error) = cell.saved().await
    {
        tracing::warn!(agent_id, %error, "a batch was not sent: its queue is not saved");
        return Dispatch::Stopped;
    }
    // A provider switch opens no session of the provider it leaves, and
    // unarchives nothing ([`super::switch`]).
    if let Some(switch) = &batch.switch {
        return super::switch::run(daemon, agent_id, cell, batch, switch).await;
    }
    if batch.unarchive {
        unarchive(daemon, agent_id);
    } else if daemon.read(|store| store.archived.contains_key(agent_id)) {
        // A batch that does not unarchive (a notice) leaves an archived
        // agent alone: not sent, and not kept (Paseo's silent no-op,
        // `agent-prompt.ts:525-528` at v0.19.1).
        return Dispatch::Skipped;
    }
    super::idle::restart_superseded(daemon, agent_id).await;
    let live = match open(daemon, agent_id).await {
        Ok(live) => live,
        Err(error) => return Dispatch::Failed(error),
    };
    live.touch();
    // The mode the batch asks for was checked when its prompt was taken;
    // the agent's modes may have changed since (another CLI). It becomes
    // the agent's with the batch's turn, not before ([`set_mode`]).
    if let Some(mode) = &batch.mode
        && let Err(error) = takes_mode(daemon, agent_id, Some(&live.provider.info()), mode)
    {
        return Dispatch::Failed(error);
    }
    // For tests: the session is open, and the batch's turn not begun.
    daemon.pause("dispatch-begin");
    match &batch.kind {
        BatchKind::Idle => begin(daemon, agent_id, cell, &live, batch, None),
        BatchKind::Steer { expected, replace } => {
            steer(daemon, agent_id, cell, live, batch, expected, *replace).await
        }
        BatchKind::Replace => replace(daemon, agent_id, cell, live, batch, None).await,
    }
}

/// The agent's session to send to: the one running, or a new one. A session
/// whose CLI has exited and is not cleaned up yet is cleaned up here, and a
/// new one started (B4): the session's own cleanup, which waits for the
/// lock, then finds nothing to do. A session whose CLI reads no more
/// commands is ending: its end is waited for, for a moment, so the batch
/// goes to the next session and not into one that is going.
pub(super) async fn open(daemon: &Arc<Daemon>, agent_id: &str) -> Result<Arc<Live>, String> {
    // A session let go of has its CLI exit before the next one starts.
    super::idle::until_retired(daemon, agent_id).await;
    let live = ensure_live(daemon, agent_id)?;
    if live.commands.is_closed() {
        let mut ended = live.ended.subscribe();
        let _ = tokio::time::timeout(ENDING_WAIT, ended.wait_for(|ended| *ended)).await;
    }
    if !*live.ended.borrow() {
        return Ok(live);
    }
    session_exited(daemon, agent_id, &live);
    ensure_live(daemon, agent_id)
}

fn only_notices(prompts: &[Prompt<Body>]) -> bool {
    (prompts.iter()).all(|prompt| matches!(prompt.from, Sender::Notice { .. }))
}

/// Starts a turn with the batch, in one step under the run: nothing runs,
/// the inbox confirms the batch, the turn is the agent's run, and the
/// agent's record and timeline say so. Then the prompt goes to the CLI.
/// `replaced`: the turn it took the place of. The first prompt a chat's
/// provider gets after a switch carries what was said before it
/// ([`super::switch::handoff_due`]).
pub(super) fn begin(
    daemon: &Daemon,
    agent_id: &str,
    cell: &AgentCell,
    live: &Live,
    batch: &Batch,
    replaced: Option<TurnKey>,
) -> Dispatch {
    begin_with(daemon, agent_id, cell, live, batch, replaced, None)
}

/// [`begin`], for a provider switch's first turn whose request keeps a
/// receipt (`receipt`: its message id and fingerprint): a person's is
/// pending once its prompt went to the CLI, under the run, so it comes
/// before the turn's start can complete it; a queued one's is completed
/// when the turn begins ([`super::switch::first_turn`]).
pub(super) fn begin_with(
    daemon: &Daemon,
    agent_id: &str,
    cell: &AgentCell,
    live: &Live,
    batch: &Batch,
    replaced: Option<TurnKey>,
    receipt: Option<(String, u64)>,
) -> Dispatch {
    let not_running = || Dispatch::Failed(format!("Agent {agent_id} is not running"));
    if *live.ended.borrow() || live.commands.is_closed() {
        return not_running();
    }
    let mut state = live.run();
    // A run appeared first: one the CLI started by itself.
    if state.run.is_some() {
        return Dispatch::Busy;
    }
    let Some(prompts) = cell.confirm(batch).filter(|prompts| !prompts.is_empty()) else {
        return Dispatch::Stopped;
    };
    state.turn_counter += 1;
    let turn_id = live.provider.foreground_turn_id(state.turn_counter);
    let mut run = ActiveRun::new(turn_id.clone());
    run.notice_only = only_notices(&prompts);
    // What a Stop gives back, should it cancel the turn before the CLI
    // says it started: every prompt of a queued batch, a person's and the
    // daemon's own included (Paseo keeps a batch's messages until the
    // provider confirms the start, `delivery.ts:762-799` at v0.19.1). A
    // person's direct prompt is not given back: it was sent, and its sender
    // stopped it.
    if !batch.direct {
        run.starting = prompts.clone();
        run.receipt = receipt.clone();
    }
    state.run = Some(run);
    let started_at = clock::now_iso();
    stream(
        daemon,
        agent_id,
        json!({"type": "turn_started", "provider": live.info.id, "turnId": turn_id}),
    );
    // A schedule's prompt or a notice does not name the agent.
    let naming = prompts.iter().find(|prompt| prompt.body.names);
    update(daemon, agent_id, |agent| {
        if agent.title.is_none()
            && agent.last_user_message_at.is_none()
            && let Some(prompt) = naming
        {
            agent.title = derive_title(&prompt.body.text);
        }
        if let Some(mode) = &batch.mode {
            agent.current_mode_id = Some(mode.clone());
        }
        agent.status = AgentStatus::Running;
        agent.last_error = None;
        agent.last_user_message_at = Some(started_at.clone());
        agent.last_activity_at = Some(started_at.clone());
        agent.active_turn = Some(ActiveTurn {
            turn_id: turn_id.clone(),
            started_at: Some(started_at),
        });
    });
    // The run stays held across the send. A Stop settles the turn as soon
    // as this lock is free, and its hand-back skips a prompt that is still
    // only claimed; the binding has to be in before that.
    set_mode(live, batch);
    let (text, images) = combine(&prompts);
    // The chat's history before a switch, ahead of the first prompt its
    // new provider gets; the timeline's row keeps only the prompt (Paseo's
    // `prependHandoffAttachment` and `renderProviderPromptText`,
    // `handoff-context.ts:186-207` at v0.19.1).
    let handoff = daemon.apply(|store| (super::switch::handoff_due(store, agent_id), Vec::new()));
    if let Some(run) = state.run.as_mut() {
        run.handoff = handoff.is_some();
    }
    let text = match handoff {
        Some(handoff) if !handoff.is_empty() => format!("{handoff}\n\n{text}").trim().to_string(),
        _ => text,
    };
    let sent = live.commands.send(Command::Prompt {
        turn_id: turn_id.clone(),
        message_id: batch.lead.clone(),
        text,
        images,
    });
    // For tests: the prompt is queued, and the session's end not yet looked
    // at. The pump still holds the operation lock, so the session's cleanup
    // waits; its end can already be marked.
    daemon.pause("prompt-sent");
    // A closed channel means the prompt was never queued: it can be sent
    // again. An end marked after a successful send does not. The CLI already
    // has the prompt, and the session's cleanup (waiting for this lock)
    // closes the turn with whatever outcome it has; forgetting the id here
    // would deliver the prompt twice.
    if sent.is_err() {
        drop(state);
        abandon_turn(daemon, agent_id, live, &turn_id);
        return not_running();
    }
    if batch.direct
        && let Some((message_id, fingerprint)) = &receipt
    {
        let pending = super::switch::Receipt {
            fingerprint: *fingerprint,
            completed: false,
        };
        super::switch::keep_receipt(daemon, agent_id, message_id, pending);
    }
    // One row for each prompt, in order, once the CLI's channel has the
    // prompt, as Paseo records a submitted prompt on its acceptance
    // (`agent-manager.ts:7640-7660` at v0.19.1). A queue restored after a
    // crash takes a prompt whose row is in the timeline as delivered, so
    // the row must not come first: one never handed over would be lost
    // (Codex's M6 review 2). The run is still held, so the rows come before
    // anything the CLI says of the turn.
    for prompt in &prompts {
        let item = prompt.body.user_message.clone();
        record(daemon, agent_id, Some(turn_id.clone()), item);
    }
    let new = TurnKey {
        generation: live.generation,
        turn_id,
    };
    let result = match replaced {
        Some(old) => Dispatch::Replaced {
            old,
            new: new.clone(),
        },
        None => Dispatch::Started(new.clone()),
    };
    let facts = Facts {
        run: Some(new),
        can_steer: live.info.capabilities.steer,
        starting: (state.run.as_ref()).map_or(0, |run| run.starting.len()),
    };
    cell.dispatched_held(&facts, batch.step, result.clone());
    result
}

/// Drops the steer waiter, so the session's end can settle the run.
fn drop_steer(live: &Live, message_id: &str) {
    let mut state = live.run();
    if let Some(run) = state.run.as_mut() {
        run.take_steer(message_id);
    }
}

/// Tells the CLI the mode the batch asks for, if any: once the inbox has
/// confirmed the batch, just before the command that carries it, so a batch
/// that is not sent after all changes nothing.
fn set_mode(live: &Live, batch: &Batch) {
    if let Some(mode) = &batch.mode {
        let _ = live.commands.send(Command::SetMode(mode.clone()));
    }
}

/// A steer as far as it got in the step that holds the run.
enum Steering {
    /// It did not go: this became of the batch.
    Not(Dispatch),
    /// The agent's provider cannot be steered.
    Unable,
    /// It is with the CLI, for the turn `turn`: the CLI's answer.
    Sent {
        turn: TurnKey,
        answer: oneshot::Receiver<SteerAnswer>,
    },
}

/// Sends the batch into the running turn, if that is still the turn it was
/// released for, and waits for the CLI to say what became of it:
///
/// - in the turn: the batch joined it, and its rows are recorded (by the
///   session's event loop, as the answer comes, so they come before what
///   the CLI says next);
/// - the CLI had moved on, or the turn ended with the steer unanswered:
///   the turn changed, and the inbox sends the batch again, into the next
///   turn or as a new one;
/// - the provider cannot steer, or the CLI will not take it into that turn:
///   with `replace` (a person's steer, or a promoted one), the batch
///   replaces exactly that turn, and no newer one; without it (an agent's
///   steer), the batch is answered busy, and waits in the inbox for the
///   turn's end (Paseo 0.19.1: `steerOrReplaceActiveTurn` with
///   `allowReplace: false`, `agent-manager.ts`; `delivery.ts:738-745`);
/// - an answer that does not say whether it is in, or none within the grace
///   while the turn runs on: the batch fails (and the inbox holds it).
async fn steer(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    cell: &AgentCell,
    live: Arc<Live>,
    batch: &Batch,
    expected: &TurnKey,
    may_replace: bool,
) -> Dispatch {
    let (turn, answer) = match send_steer(daemon, agent_id, cell, &live, batch, expected) {
        Steering::Not(result) => return result,
        Steering::Unable if may_replace => {
            return replace(daemon, agent_id, cell, live, batch, Some(expected)).await;
        }
        Steering::Unable => return Dispatch::Busy,
        Steering::Sent { turn, answer } => (turn, answer),
    };
    let grace = daemon.config.timing.steer_grace;
    let mut answer = answer;
    let mut ended = live.ended.subscribe();
    // The grace and the answer are raced without dropping the waiter: a
    // timeout that has already lost the steer to its answer (or to the
    // turn's end, which drops the waiter) takes that result instead of
    // failing a message the CLI did take, or one whose turn ended.
    // The session ending is the same kind of end. Its cleanup waits for
    // this operation, so waiting out the grace here would report a timeout
    // for a session already known to have exited.
    let result = tokio::select! {
        biased;
        result = &mut answer => Some(Ok(result)),
        _ = ended.wait_for(|ended| *ended) => Some(Err(())),
        _ = tokio::time::sleep(grace) => None,
    };
    let result = match result {
        Some(Ok(result)) => result,
        Some(Err(())) => {
            drop_steer(&live, &batch.lead);
            return Dispatch::TurnChanged;
        }
        None => {
            if *live.ended.borrow() {
                drop_steer(&live, &batch.lead);
                return Dispatch::TurnChanged;
            }
            let unanswered = {
                let mut state = live.run();
                match state.run.as_mut() {
                    Some(run) => run.take_steer(&batch.lead).is_some(),
                    None => false,
                }
            };
            if unanswered {
                return Dispatch::Failed(format!(
                    "Cannot steer agent {agent_id} because its CLI did not acknowledge the message"
                ));
            }
            answer.await
        }
    };
    match result {
        Ok(SteerAnswer::Joined) => Dispatch::Joined(turn),
        // Its waiter went with the run: the turn ended first.
        Ok(SteerAnswer::TurnChanged) | Err(_) => Dispatch::TurnChanged,
        Ok(SteerAnswer::Refused(why)) if may_replace => {
            debug!(agent_id, turn = %turn.turn_id, why, "a steer was refused; replacing its turn");
            // For tests: the refusal is in, and its turn not yet cut off.
            daemon.pause("steer-fallback");
            replace(daemon, agent_id, cell, live, batch, Some(expected)).await
        }
        Ok(SteerAnswer::Refused(why)) => {
            debug!(agent_id, turn = %turn.turn_id, why, "a steer was refused; it waits for the turn's end");
            Dispatch::Busy
        }
        Ok(SteerAnswer::Failed(error)) => Dispatch::Failed(error),
    }
}

/// The step of [`steer`] under the run: the turn is still the one expected,
/// the inbox confirms the batch, and the steer goes to the CLI by the
/// adapter's name for the turn, with a waiter for its answer on the run.
fn send_steer(
    daemon: &Daemon,
    agent_id: &str,
    cell: &AgentCell,
    live: &Live,
    batch: &Batch,
    expected: &TurnKey,
) -> Steering {
    // Before anything is sent, a turn that is no longer the one the batch
    // was planned for makes the plan stale: it is planned again for what
    // runs now, as Paseo's dispatch looks at the agent only when it sends.
    let mut state = live.run();
    let Some(run) = state.run.as_mut() else {
        return Steering::Not(Dispatch::Stale);
    };
    let turn = TurnKey {
        generation: live.generation,
        turn_id: run.turn_id.clone(),
    };
    if turn != *expected {
        return Steering::Not(Dispatch::Stale);
    }
    // The session has ended and its cleanup has not cleared the run yet
    // (it is waiting for this operation). Sending again would wait out
    // another grace on a CLI that is gone.
    if *live.ended.borrow() {
        return Steering::Not(Dispatch::Stale);
    }
    if !live.info.capabilities.steer {
        return Steering::Unable;
    }
    let Some(prompts) = cell.confirm(batch).filter(|prompts| !prompts.is_empty()) else {
        return Steering::Not(Dispatch::Stopped);
    };
    let rows = (prompts.iter())
        .map(|prompt| prompt.body.user_message.clone())
        .collect();
    let answer = run.steer(batch.lead.clone(), rows, only_notices(&prompts));
    set_mode(live, batch);
    let (text, images) = combine(&prompts);
    let sent = live.commands.send(Command::Steer {
        // By the adapter's name for the turn, so a CLI that has moved on to
        // another by the time it reads this leaves that one alone.
        expected: Some(run.token.clone()),
        message_id: batch.lead.clone(),
        text,
        images,
    });
    if sent.is_err() {
        run.take_steer(&batch.lead);
        let error = format!("Agent {agent_id} is not running");
        return Steering::Not(Dispatch::Failed(error));
    }
    if let Some(mode) = &batch.mode {
        update(daemon, agent_id, |agent| {
            agent.current_mode_id = Some(mode.clone());
        });
    }
    Steering::Sent { turn, answer }
}

/// Cuts the running turn off for the batch, waits for that turn's own end,
/// and starts the batch's turn. A CLI that exits instead of ending the turn
/// is replaced by a new session, and the turn starts there.
///
/// With `only` (a steer that could not be one), exactly that turn is cut
/// off: when another runs by now, or by the time that one has ended, the
/// turn changed, and the inbox sends the batch again for the turn that runs
/// then (`agent-manager.test.ts`, "does not replace a newer foreground
/// turn after unavailable steer fallback is admitted"). Without it (a
/// replacing prompt), whatever runs is cut off, a run the CLI starts by
/// itself meanwhile too, a few times over.
async fn replace(
    daemon: &Arc<Daemon>,
    agent_id: &str,
    cell: &AgentCell,
    mut live: Arc<Live>,
    batch: &Batch,
    only: Option<&TurnKey>,
) -> Dispatch {
    let mut replaced = None;
    let rounds = if only.is_some() { 1 } else { REPLACE_ROUNDS };
    for _ in 0..rounds {
        let Some((turn_id, _)) = active_run(&live) else {
            break;
        };
        let running = TurnKey {
            generation: live.generation,
            turn_id,
        };
        if only.is_some_and(|only| *only != running) {
            return Dispatch::TurnChanged;
        }
        // A Stop that came while it waited voids the batch, not the Stop.
        if !cell.stands(batch) {
            return Dispatch::Stopped;
        }
        let cause = CancelCause::Replace {
            by: batch.lead.clone(),
        };
        let named = only.map(|only| only.turn_id.as_str());
        let cut = interrupt_turn(daemon, agent_id, &live, cause, Holding::Op, named).await;
        let Ok(cut) = cut else {
            return Dispatch::Failed(format!(
                "Cannot replace agent {agent_id} because its active run cancellation was not acknowledged"
            ));
        };
        if cut {
            replaced.get_or_insert(running);
        }
        if *live.ended.borrow() {
            live = match open(daemon, agent_id).await {
                Ok(live) => live,
                Err(error) => return Dispatch::Failed(error),
            };
        }
    }
    // Something else runs now: not this batch's to cut off.
    if only.is_some() && active_run(&live).is_some() {
        return Dispatch::TurnChanged;
    }
    begin(daemon, agent_id, cell, &live, batch, replaced)
}
