//! Each agent's cell: what of an agent outlives its CLI session.
//!
//! A cell holds the agent's operation lock (a send, a stop, an archive, a
//! session's cleanup: one at a time), the session it runs now, if any, and
//! the agent's run: its turn, its questions and its turn count, which go on
//! across CLI sessions; and the agent's inbox ([`super::inbox`]: every
//! prompt sent to it, until a turn has it), with the table that says where
//! each prompt stands (`crusteo/design-031-core.md`). The inbox outlives
//! the agent's CLI: a session that ends, or is let go of (idle, closed,
//! reloaded), leaves it as it is, and what it releases next starts a new
//! one. Only deleting or archiving the agent ends what waits there.
//!
//! It outlives the daemon too: the cell saves the inbox's waiting prompts
//! (`<home>/queues/<agentId>.json`, [`crate::persist::QueuedMessage`])
//! after every change, in order, through the store's writer; a stopping
//! daemon sends nothing more and keeps them; the next start restores them
//! ([`super::queue`]).
//!
//! A send is admitted here ([`AgentCell::admit`]) under the cell's plain
//! locks only: it never waits for the operation lock, so it is answered
//! while another prompt's interrupt is still being waited for. What the
//! inbox then asks to have sent is carried out by the cell's pump
//! ([`super::pump`]), one batch at a time under the operation lock, through
//! [`super::dispatch`]; the pump lives until the cell is closed.
//!
//! Lock order: `op`, then the run, then the inbox (`delivery`), then the
//! store. The session slot is only ever held for a look. Nothing takes a
//! cell's lock inside a store closure. The inbox is told what the agent is
//! doing ([`Facts`]) from the run, so every call into it is made with the
//! run held: [`AgentCell::drive`] takes the run itself, and
//! [`AgentCell::drive_with`] is for a caller that holds it already (a
//! turn's end, a Stop).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use burrow_protocol::synced::Cursor;
use burrow_provider::{SteerAnswer, TurnToken};
use serde_json::Value;
use tokio::sync::{oneshot, watch};
use tracing::{debug, warn};

use super::envelope::Body;
use super::inbox::{
    self, Batch, Dispatch, Effect, End, Facts, How, Inbox, Input, Prompt, PromptState, QUEUE_CAP,
    Refusal, Saved, Sender, Urgency,
};
use super::live::Live;
use super::prompts::{PromptTable, Stand};
use super::queue;
use super::queue_sync;
use super::receipt::{self, Behavior, Receipt, SenderKind};
use super::turn::{CancelCause, Origin, Pending, TurnKey, TurnOutcome};
use crate::persist::{Persist, QueuedMessage, SavedUrgency};
use crate::store::StoreEvent;
use crate::synced::{self, Resource, View};

/// Where a cell publishes its queue's changes: the daemon's change feed.
pub(super) type Events = tokio::sync::broadcast::Sender<Arc<StoreEvent>>;

/// What a send is refused with when its message id was taken already with
/// other content (Paseo's error, word for word).
pub(super) const KEY_CONFLICT: &str = "agent_request_key_conflict";

/// The agent's inbox, and where each prompt sent stands.
struct Delivery {
    inbox: Inbox<Body>,
    prompts: PromptTable,
    /// The batch the inbox asked to have sent, until the pump takes it.
    outbox: VecDeque<Batch>,
    /// The queue as last sent to be saved.
    saved: Vec<QueuedMessage>,
    /// Writes of the queue sent so far; the last one known on disk.
    written: u64,
    durable: u64,
    /// States of the queue as clients would see them (items, held), each
    /// with the write that has it, not yet published: a state is published
    /// once its write is on disk, as Paseo publishes a change only after
    /// its store write (`delivery.ts:1082-1105`, `:1431-1439`).
    unpublished: VecDeque<(u64, Vec<Value>, bool)>,
    /// The queue as clients sync it (`agent.queue.sync`): only what is on
    /// disk.
    view: View,
    /// The receipt of each queued prompt, while it waits.
    receipts: std::collections::HashMap<String, Receipt>,
    /// Prompts a withdrawal has saved the queue without, until it has taken
    /// them out: no other change saves them back meanwhile (Codex's M6
    /// review 6), a write ahead of another change included (Codex's M6b
    /// review 27, Gemini's 15). One a batch has claimed since is saved
    /// again: the withdrawal fails for it. Counted: two withdrawals of one
    /// message each hold it out until both are done.
    withdrawing: std::collections::HashMap<String, usize>,
    /// Where the log was when the CLI said a steer joined its turn, by the
    /// steer's message id, until its prompts are bound: they are taken up
    /// from there, not from when the pump reports it (Gemini's M6c review
    /// 3, Codex's 7).
    joined: std::collections::HashMap<String, u64>,
}

impl Delivery {
    /// The waiting prompts as they are saved: without those being
    /// withdrawn, unless a batch has claimed them.
    fn to_save(&self) -> impl Iterator<Item = inbox::Waiting<'_, Body>> {
        (self.inbox.waiting())
            .filter(|w| w.dispatching || !self.withdrawing.contains_key(&w.prompt.id))
    }

    fn withdrawing(&mut self, message_id: &str) {
        *self.withdrawing.entry(message_id.to_string()).or_default() += 1;
    }

    fn withdrawn(&mut self, message_id: &str) {
        if let Some(count) = self.withdrawing.get_mut(message_id) {
            *count -= 1;
            if *count == 0 {
                self.withdrawing.remove(message_id);
            }
        }
    }
}

/// What withdrawing a queued message did (Paseo's `withdraw` statuses).
#[derive(Debug, PartialEq)]
pub(super) enum Withdrawal {
    /// Taken out: the message as the queue had it.
    Withdrawn(Value),
    NotFound,
    /// A batch has it: it is being handed to the provider.
    AlreadyDispatching,
}

/// What a send is told when the cell has it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Admitted {
    /// It is in the inbox, with this behaviour; `running`: a turn ran then.
    /// A queued one has its receipt.
    Taken {
        behavior: Behavior,
        running: bool,
        receipt: Option<Receipt>,
    },
    /// A send with its message id was taken already: its receipt, while it
    /// is still queued.
    Duplicate { receipt: Option<Receipt> },
}

/// A turn running, and how it is to end.
pub(super) struct ActiveRun {
    /// The public id clients see and wait on.
    pub(super) turn_id: String,
    /// What the CLI's adapter calls it, and what commands about it and its
    /// events carry: the public id for a prompt's turn, the adapter's own
    /// name for a run the CLI started by itself.
    pub(super) token: TurnToken,
    /// Who started it.
    pub(super) origin: Origin,
    /// Why it is being cut off, once someone asked: a stop outranks the
    /// rest. A replacement keeps the agent running and raises no attention
    /// for the turn it cut off.
    pub(super) cancel: Option<CancelCause>,
    /// When a Stop first asked for its end.
    pub(super) stop_asked: Option<Instant>,
    /// The questions and permission requests raised while it ran, in
    /// order. They are the turn's: its end denies whatever is left.
    pub(super) permissions: Vec<Pending>,
    /// The queued prompts it began with (not a person's direct prompt),
    /// until its CLI says anything of it: a Stop that cancels it before
    /// then hands them back to the inbox, held (design-031 §1.6,
    /// `delivery.test.ts:1988` at v0.19.1).
    pub(super) starting: Vec<Prompt<Body>>,
    /// Its prompt carried the chat's history after a provider switch
    /// ([`super::switch::handoff_due`]).
    pub(super) handoff: bool,
    /// The queued provider switch it carries, by message id and what its
    /// request asked: its receipt is complete once the turn began.
    pub(super) receipt: Option<(String, u64)>,
    /// Nothing but finish notices went into it: it is no work its watchers
    /// wait on (Paseo's `notificationOnly`, #11969).
    pub(super) notice_only: bool,
    /// Its CLI said it began, or said something of it.
    heard: bool,
    /// The steers sent into it that its CLI has not answered yet. They go
    /// with the run: a steer whose turn ends first learns so by its waiter
    /// being dropped.
    steers: Vec<Steer>,
    /// Its outcome, published once, by its end, after the agent's record
    /// says it ended.
    completion: watch::Sender<Option<TurnOutcome>>,
}

/// A steer sent into a run, until the CLI answers it
/// ([`burrow_provider::ProviderEvent::Steered`]).
pub(super) struct Steer {
    /// The steer's message id: the lead of the batch it carries.
    message_id: String,
    /// One timeline row for each prompt it carries, recorded once the CLI
    /// says the message is in the turn.
    pub(super) rows: Vec<Value>,
    /// It carries nothing but finish notices.
    pub(super) notice_only: bool,
    /// Who sent it and waits for the answer ([`super::dispatch`]).
    answer: oneshot::Sender<SteerAnswer>,
}

impl Steer {
    /// Tells who waits what the CLI answered.
    pub(super) fn answer(self, answer: SteerAnswer) {
        let _ = self.answer.send(answer);
    }
}

impl ActiveRun {
    /// A prompt's turn: the adapter calls it by its public id.
    pub(super) fn new(turn_id: String) -> Self {
        Self {
            token: turn_id.clone(),
            origin: Origin::Prompt,
            turn_id,
            cancel: None,
            stop_asked: None,
            permissions: Vec::new(),
            starting: Vec::new(),
            handoff: false,
            receipt: None,
            notice_only: false,
            heard: false,
            steers: Vec::new(),
            completion: watch::channel(None).0,
        }
    }

    /// A steer with `message_id` is being sent into the turn, carrying the
    /// prompts whose timeline `rows` these are: what its CLI answers, or an
    /// error when the turn ends unanswered.
    pub(super) fn steer(
        &mut self,
        message_id: String,
        rows: Vec<Value>,
        notice_only: bool,
    ) -> oneshot::Receiver<SteerAnswer> {
        let (answer, answered) = oneshot::channel();
        self.steers.push(Steer {
            message_id,
            rows,
            notice_only,
            answer,
        });
        answered
    }

    /// Takes the steer with `message_id` that still waits for its answer.
    pub(super) fn take_steer(&mut self, message_id: &str) -> Option<Steer> {
        let at = (self.steers.iter()).position(|steer| steer.message_id == message_id)?;
        Some(self.steers.remove(at))
    }

    /// A run the CLI started by itself, which its adapter calls `token`.
    pub(super) fn own(turn_id: String, token: TurnToken) -> Self {
        Self {
            token,
            origin: Origin::SelfStarted,
            ..Self::new(turn_id)
        }
    }

    /// Asks for the turn to be cut off for `cause`; the cause it had before.
    pub(super) fn cancel_for(&mut self, cause: CancelCause) -> Option<CancelCause> {
        let before = self.cancel.clone();
        if cause == CancelCause::Stop {
            self.stop_asked.get_or_insert_with(Instant::now);
        }
        if before != Some(CancelCause::Stop) {
            self.cancel = Some(cause);
        }
        before
    }

    /// Whether a new prompt is taking the turn's place.
    pub(super) fn replacing(&self) -> bool {
        matches!(self.cancel, Some(CancelCause::Replace { .. }))
    }

    /// Learns the turn's outcome once it has one. Closed when the run is
    /// dropped unfinished (its session's run was started afresh).
    pub(super) fn completion(&self) -> watch::Receiver<Option<TurnOutcome>> {
        self.completion.subscribe()
    }

    /// Publishes the turn's outcome: called once, as the run is taken.
    pub(super) fn complete(self, outcome: TurnOutcome) {
        self.completion.send_replace(Some(outcome));
    }
}

/// The agent's run: what its CLI is doing now.
#[derive(Default)]
pub(super) struct RunState {
    /// The turn running, if any.
    pub(super) run: Option<ActiveRun>,
    /// Turns started so far, across the agent's CLI sessions: the next
    /// turn's number is one more.
    pub(super) turn_counter: u64,
    /// Questions and permission requests raised while no turn ran, in
    /// order. They are the session's: they outlive later turns, and the
    /// session's end denies whatever is left.
    pub(super) orphans: Vec<Pending>,
    /// How many things the session runs outside a turn
    /// ([`burrow_provider::ProviderEvent::BackgroundWork`]).
    pub(super) background: u64,
    /// Whether that work, or a notice of its end still due, will start a
    /// turn by itself.
    pub(super) wakes: bool,
    /// The runs the session's CLI started by itself, newest last: what its
    /// adapter calls each, and the public id of the turn its rows go to.
    /// Kept past the run's end, for what the CLI says of it late.
    own_runs: VecDeque<(TurnToken, String)>,
}

/// How many self-started runs a session remembers the names of.
const REMEMBERED_OWN_RUNS: usize = 16;

impl RunState {
    /// The public id of the turn running, if any.
    pub(super) fn active_turn(&self) -> Option<&str> {
        self.run.as_ref().map(|run| run.turn_id.as_str())
    }

    /// The CLI says it started a run by itself, which its adapter calls
    /// `token` (an adapter that names none gets the public id as the
    /// token). With nothing running it becomes the agent's run, under the
    /// next `autonomous-turn-N`: that public id. While a turn runs it is
    /// no run of its own, as before: what it says goes to that turn, and
    /// its end, which names another turn, ends nothing.
    pub(super) fn start_own(&mut self, token: Option<TurnToken>) -> Option<String> {
        if let Some(running) = self.run.as_ref() {
            if let Some(token) = token.filter(|token| *token != running.token) {
                let turn_id = running.turn_id.clone();
                self.remember_own(token, turn_id);
            }
            return None;
        }
        self.turn_counter += 1;
        let turn_id = format!("autonomous-turn-{}", self.turn_counter);
        let token = token.unwrap_or_else(|| turn_id.clone());
        self.remember_own(token.clone(), turn_id.clone());
        self.run = Some(ActiveRun::own(turn_id.clone(), token));
        Some(turn_id)
    }

    fn remember_own(&mut self, token: TurnToken, turn_id: String) {
        self.own_runs.retain(|(known, _)| *known != token);
        if self.own_runs.len() >= REMEMBERED_OWN_RUNS {
            self.own_runs.pop_front();
        }
        self.own_runs.push_back((token, turn_id));
    }

    /// The CLI said something of the turn `turn_id` (that it started, or a
    /// row of it): if it runs, it has started, and its prompts are no longer
    /// handed back by a Stop. True the first time for the turn.
    pub(super) fn heard(&mut self, turn_id: &str) -> bool {
        match self.run.as_mut().filter(|run| run.turn_id == turn_id) {
            Some(run) => {
                run.starting.clear();
                !std::mem::replace(&mut run.heard, true)
            }
            None => false,
        }
    }

    /// The public id of the turn an adapter calls `token`: the running
    /// one's, or a self-started run's the session remembers. None for a
    /// prompt's turn that is not running, whose token is its public id.
    pub(super) fn public_turn(&self, token: &str) -> Option<&str> {
        if let Some(run) = self.run.as_ref().filter(|run| run.token == token) {
            return Some(&run.turn_id);
        }
        (self.own_runs.iter().rev())
            .find(|(known, _)| known == token)
            .map(|(_, turn_id)| turn_id.as_str())
    }

    /// Keeps a request raised now: the running turn's, or the session's
    /// when none runs. Whether it is the only one pending.
    pub(super) fn ask(&mut self, pending: Pending) -> bool {
        match self.run.as_mut() {
            Some(run) => run.permissions.push(pending),
            None => self.orphans.push(pending),
        }
        self.pending().count() == 1
    }

    /// Every request pending: the running turn's, then the session's.
    pub(super) fn pending(&self) -> impl Iterator<Item = &Pending> {
        let run = self.run.iter().flat_map(|run| run.permissions.iter());
        run.chain(self.orphans.iter())
    }

    /// Whether a question or permission request is pending.
    pub(super) fn asking(&self) -> bool {
        self.pending().next().is_some()
    }

    /// Takes the first pending request `which` holds for, wherever it is.
    pub(super) fn take_pending(&mut self, which: impl Fn(&Pending) -> bool) -> Option<Pending> {
        if let Some(run) = self.run.as_mut()
            && let Some(at) = run.permissions.iter().position(&which)
        {
            return Some(run.permissions.remove(at));
        }
        let at = self.orphans.iter().position(&which)?;
        Some(self.orphans.remove(at))
    }

    /// Takes every request pending, as the session is let go of or ends.
    pub(super) fn take_all_pending(&mut self) -> Vec<Pending> {
        let mut all = match self.run.as_mut() {
            Some(run) => std::mem::take(&mut run.permissions),
            None => Vec::new(),
        };
        all.append(&mut self.orphans);
        all
    }
}

/// The run, and the session it is the run of.
#[derive(Default)]
pub(super) struct Run {
    /// The generation of the session the run is on.
    generation: u64,
    pub(super) state: RunState,
}

pub(super) struct AgentCell {
    /// The agent's id.
    id: String,
    /// One multi-step operation on the agent at a time: a batch being sent,
    /// a session opening, a retirement, a session's cleanup. Held across
    /// awaits, so never taken inside a store closure; never taken by a send.
    pub(super) op: tokio::sync::Mutex<()>,
    /// One send's admission at a time, its images kept first, so sends are
    /// admitted in the order they came ([`super::messages`]). Held across
    /// awaits, while holding nothing else.
    pub(super) admission: tokio::sync::Mutex<()>,
    /// The CLI session running now.
    session: Mutex<Option<Arc<Live>>>,
    /// The agent's run. Taken before the inbox, never after it.
    run: Mutex<Run>,
    /// The agent's CLI sessions so far, since this start.
    generations: AtomicU64,
    /// A session let go of whose CLI has not exited yet: when it has.
    retiring: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    /// The session last let go of ([`AgentCell::retired_session`]).
    retired: Mutex<std::sync::Weak<Live>>,
    /// The inbox, and where each prompt sent stands, across the agent's CLI
    /// sessions. Taken after the run, never before.
    delivery: Mutex<Delivery>,
    /// Moves when a prompt is bound to a turn, ends without one, or is held.
    changed: watch::Sender<u64>,
    /// Wakes the agent's pump ([`super::pump`]).
    wake: tokio::sync::Notify,
    /// The pump runs.
    pumping: AtomicBool,
    /// The agent was deleted, or the daemon is stopping: nothing more is
    /// admitted, the pump ends once it has answered what is in flight, and
    /// none starts.
    closed: AtomicBool,
    /// Where the inbox's waiting prompts are saved, when the daemon has a
    /// home.
    persist: Option<Persist>,
    /// Where the queue's changes go, for `agent.queue.update`.
    events: Option<Events>,
    /// The cell itself, for the task that publishes a change once it is
    /// saved.
    me: std::sync::Weak<AgentCell>,
    /// That task runs.
    publishing: AtomicBool,
    /// What the agent did lately, in order, each with its place: what
    /// finish notices follow it by, from a cursor ([`AgentCell::since`]),
    /// as Paseo's observe the agent's stream. Since this start only.
    log: Mutex<Log>,
    /// How the agent's latest turns ended, newest last, kept before its
    /// record says a turn ended, for the waits that ask after the end
    /// ([`AgentCell::outcome`]).
    ended: Mutex<VecDeque<(String, TurnOutcome)>>,
    /// The agent's latest turns whose CLI took the prompt up, newest last
    /// ([`AgentCell::begun`]). A leaf.
    begun: Mutex<VecDeque<String>>,
    /// Stops so far: a promotion whose write a Stop overtook leaves the
    /// queue held.
    stops: AtomicU64,
    /// Provider switches under way ([`AgentCell::switching`]).
    switching: AtomicU64,
    /// For tests: called at the stages of a queue change.
    #[cfg(test)]
    hook: Mutex<Option<StageHook>>,
}

/// For tests: what a cell calls at the stages of a queue change.
#[cfg(test)]
type StageHook = Arc<dyn Fn(&str) + Send + Sync>;

/// A provider switch under way on the cell's agent, until dropped.
pub(super) struct Switching<'a>(&'a AgentCell);

impl Drop for Switching<'_> {
    fn drop(&mut self) {
        self.0.switching.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many of an agent's latest happenings its cell remembers. A reader
/// further behind is told it missed some.
const REMEMBERED_HAPPENINGS: usize = 512;

/// How many turns' outcomes a cell remembers, for waits.
const REMEMBERED_OUTCOMES: usize = 64;

/// Something an agent did, as finish notices read it (Paseo's observation
/// of the agent's stream, `finish-subscriptions/internal/observation.ts`
/// at v0.19.1).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Happened {
    /// Its CLI said a turn began.
    TurnStarted {
        turn: String,
    },
    /// A tool call of its own (not an agent's message steered in): one
    /// running, or done.
    ToolCall {
        call_id: String,
        name: String,
        running: bool,
    },
    PermissionRequested {
        request: Value,
    },
    PermissionResolved {
        id: String,
    },
    /// A turn ended, so; `upto`, the last row of its timeline then: the
    /// reply it left is read up to there. `running`: the agent's record
    /// still said running then, as a new turn takes the place of this one
    /// (a replacement): no end of the agent's (Paseo's `isTerminal` reads
    /// the snapshot as the event left it, `observation-stream.ts:17-23`).
    /// `notice_only`: [`ActiveRun::notice_only`].
    TurnEnded {
        turn: String,
        outcome: TurnOutcome,
        upto: u64,
        running: bool,
        notice_only: bool,
    },
    /// Its CLI's session ended with no turn running, or it was archived.
    Closed,
    /// It was deleted.
    Deleted,
    /// Its CLI began or ended work that will start a turn by itself.
    BackgroundWork {
        wakes: bool,
    },
    /// It messaged `caller` itself, the message saved: its report
    /// (`onEnqueued`, `finish-subscriptions/index.ts:126-142`). Kept in
    /// order with the rest, so a watch reads the report and the turn's end
    /// from one place (Codex's M6b review 11, Gemini's 8).
    Reported {
        caller: String,
    },
}

#[derive(Default)]
struct Log {
    entries: VecDeque<(u64, Happened)>,
    next: u64,
}

fn sender_kind(from: &Sender) -> SenderKind {
    match from {
        Sender::Person => SenderKind::Person,
        Sender::Agent(_) => SenderKind::Agent,
        Sender::Outside(_) => SenderKind::Outside,
        Sender::Notice { .. } => SenderKind::Notice,
        Sender::System => SenderKind::System,
    }
}

/// The receipt a retry of the queued prompt `id` gets: the one made at its
/// admission, or, for one restored at start or handed back by a Stop, one
/// made now from how it waits (Paseo's `receiptFor(recipient, urgency ??
/// "queue", source)` for restored items, `delivery.ts:1202-1212` at
/// v0.19.1). None once it no longer waits.
fn kept_receipt(delivery: &Delivery, id: &str, known: receipt::Facts) -> Option<Receipt> {
    if let Some(receipt) = delivery.receipts.get(id) {
        return Some(receipt.clone());
    }
    let waiting = delivery.inbox.waiting().find(|w| w.prompt.id == id)?;
    let behavior = match waiting.urgency {
        Some(Urgency::Steer) => Behavior::Steer,
        Some(Urgency::Interrupt) => Behavior::Interrupt,
        None => Behavior::Queue,
    };
    let person = sender_kind(&waiting.prompt.from) == SenderKind::Person;
    Some(Receipt {
        behavior: behavior.name(),
        guidance: receipt::guidance(behavior, known, person),
    })
}

impl Default for AgentCell {
    fn default() -> Self {
        let timing = inbox::Timing::default();
        Self::new("", timing, None, None, std::sync::Weak::new())
    }
}

impl AgentCell {
    /// The cell of the agent `id`, whose inbox keeps `timing`, is saved
    /// through `persist` and publishes its changes to `events`; `me` is the
    /// cell's own `Arc` (`Arc::new_cyclic`).
    pub(super) fn new(
        id: &str,
        timing: inbox::Timing,
        persist: Option<Persist>,
        events: Option<Events>,
        me: std::sync::Weak<AgentCell>,
    ) -> Self {
        Self {
            persist,
            events,
            me,
            publishing: AtomicBool::new(false),
            id: id.to_string(),
            op: tokio::sync::Mutex::new(()),
            admission: tokio::sync::Mutex::new(()),
            session: Mutex::new(None),
            run: Mutex::new(Run::default()),
            generations: AtomicU64::new(0),
            retiring: Mutex::new(None),
            retired: Mutex::new(std::sync::Weak::new()),
            delivery: Mutex::new(Delivery {
                inbox: Inbox::new(timing),
                prompts: PromptTable::default(),
                outbox: VecDeque::new(),
                saved: Vec::new(),
                written: 0,
                durable: 0,
                unpublished: VecDeque::new(),
                view: queue_sync::empty(),
                receipts: std::collections::HashMap::new(),
                withdrawing: std::collections::HashMap::new(),
                joined: std::collections::HashMap::new(),
            }),
            changed: watch::channel(0).0,
            wake: tokio::sync::Notify::new(),
            pumping: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            log: Mutex::new(Log::default()),
            ended: Mutex::new(VecDeque::new()),
            begun: Mutex::new(VecDeque::new()),
            stops: AtomicU64::new(0),
            switching: AtomicU64::new(0),
            #[cfg(test)]
            hook: Mutex::new(None),
        }
    }

    fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The agent did `what`: kept in order, and news to who follows it.
    /// Returns its place.
    pub(crate) fn happened(&self, what: Happened) -> u64 {
        let at = {
            let mut log = self.log();
            let at = log.next;
            log.next += 1;
            if log.entries.len() >= REMEMBERED_HAPPENINGS {
                log.entries.pop_front();
            }
            log.entries.push_back((at, what));
            at
        };
        self.changed.send_modify(|n| *n += 1);
        at
    }

    /// The CLI began the turn `turn_id`, or ended it other than by a Stop
    /// before it began (which hands its prompts back): its prompts are
    /// taken up, from `at` in the log (Paseo's dispatch acknowledgment).
    /// Kept with each prompt, so a long turn's log forgetting its start
    /// does not keep them waiting (Codex's M6b review 13, Gemini's 4).
    pub(super) fn took_up(&self, turn_id: &str, at: u64) {
        let any = self.delivery().prompts.take_up(turn_id, at);
        if any {
            self.changed.send_modify(|n| *n += 1);
        }
    }

    /// The CLI said the steer `message_id` joined its turn: its prompts are
    /// taken up from here, once they are bound.
    pub(super) fn joined(&self, message_id: &str) {
        let at = self.head();
        (self.delivery().joined).insert(message_id.to_string(), at);
    }

    /// Where the next happening goes: a cursor that reads from now on.
    pub(crate) fn head(&self) -> u64 {
        self.log().next
    }

    /// What happened from `cursor` on, in order, the cursor after it, and
    /// whether some of it is forgotten already.
    pub(crate) fn since(&self, cursor: u64) -> (Vec<(u64, Happened)>, u64, bool) {
        let log = self.log();
        let missed = (log.entries.front()).is_some_and(|(first, _)| *first > cursor);
        let new = (log.entries.iter())
            .filter(|(at, _)| *at >= cursor)
            .cloned()
            .collect();
        (new, log.next, missed)
    }

    /// The turn `turn_id` ended so: kept before the agent's record says it
    /// ended, so a wait that sees the record finds the outcome.
    pub(super) fn turn_ended(&self, turn_id: &str, outcome: &TurnOutcome) {
        let mut ended = self.ended.lock().unwrap_or_else(|p| p.into_inner());
        ended.retain(|(turn, _)| turn != turn_id);
        if ended.len() >= REMEMBERED_OUTCOMES {
            ended.pop_front();
        }
        ended.push_back((turn_id.to_string(), outcome.clone()));
    }

    /// The CLI took the turn `turn_id` up: its prompt reached the provider,
    /// which took it.
    pub(super) fn began(&self, turn_id: &str) {
        let mut begun = self.begun.lock().unwrap_or_else(|p| p.into_inner());
        if begun.len() >= REMEMBERED_OUTCOMES {
            begun.pop_front();
        }
        begun.push_back(turn_id.to_string());
    }

    /// Whether the CLI took the turn `turn_id` up, since this start.
    pub(super) fn begun(&self, turn_id: &str) -> bool {
        let begun = self.begun.lock().unwrap_or_else(|p| p.into_inner());
        begun.iter().any(|turn| turn == turn_id)
    }

    /// How the turn `turn_id` ended, if it did since this start.
    pub(super) fn outcome(&self, turn_id: &str) -> Option<TurnOutcome> {
        let ended = self.ended.lock().unwrap_or_else(|p| p.into_inner());
        (ended.iter().rev())
            .find(|(turn, _)| turn == turn_id)
            .map(|(_, outcome)| outcome.clone())
    }

    /// Wakes the agent's pump: a batch may be ready, or a timer changed.
    pub(super) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Waits until the pump is woken. A wake that came while it was busy
    /// counts.
    pub(super) async fn woken(&self) {
        self.wake.notified().await;
    }

    /// Whether a pump may start now: none runs, and the cell is not closed.
    /// The caller starts it.
    pub(super) fn claim_pump(&self) -> bool {
        !self.closed() && !self.pumping.swap(true, Ordering::SeqCst)
    }

    /// The agent is deleted (`deleted`: what waits in the inbox ends), or
    /// the daemon is stopping (what waits stays saved, for the next start).
    /// Nothing more is admitted, and the pump ends once it has answered what
    /// it is sending. Returns the prompts that ended now; one being sent
    /// ends later.
    pub(super) fn close(&self, deleted: bool) -> Vec<String> {
        self.closed.store(true, Ordering::SeqCst);
        let end = if deleted {
            Input::AgentDeleted
        } else {
            Input::Shutdown
        };
        let ended = self.clear(end);
        self.wake();
        ended
    }

    /// Gives the inbox `input`, which clears it: the prompts it ended.
    fn clear(&self, input: Input<Body>) -> Vec<String> {
        self.drive(|inbox, facts, now| {
            let fx = inbox.on(input, facts, now);
            let ended = (fx.iter())
                .filter_map(|effect| match effect {
                    Effect::Ended {
                        prompt,
                        end: End::Cleared(_),
                    } => Some(prompt.id.clone()),
                    _ => None,
                })
                .collect();
            (ended, fx)
        })
    }

    /// The agent was archived: what is queued for it is rejected (Paseo
    /// 0.19.1's `clearRecipient` on archive). Returns those prompts.
    pub(super) fn archived(&self) -> Vec<String> {
        self.clear(Input::Archived)
    }

    /// Puts back what was saved before the daemon stopped
    /// ([`Inbox::restore_saved`]), each prompt waiting where it stood.
    pub(super) fn restore_saved(&self, saved: Vec<Saved<Body>>) {
        self.drive(|inbox, facts, now| ((), inbox.restore_saved(saved, facts, now)));
        let mut delivery = self.delivery();
        let waiting: Vec<(String, u64, bool)> = (delivery.inbox.waiting())
            .map(|waiting| {
                let prompt = waiting.prompt;
                (prompt.id.clone(), prompt.body.fingerprint, waiting.held)
            })
            .collect();
        // A retry of its send after the restart is the same send.
        for (id, fingerprint, held) in waiting {
            if delivery.prompts.stand(&id).is_none() {
                delivery.prompts.remember_send(&id, fingerprint);
                delivery.prompts.set(&id, Stand::Waiting { held });
            }
        }
        // Saved again as it stands now: what the timeline showed delivered
        // is gone from it, and nothing is `dispatching`.
        self.save(&mut delivery, true);
    }

    /// Waits until the agent's queue, as it stands, is on disk: a send is
    /// answered, and a batch goes to the CLI, only after it. Without a home
    /// there is nothing to wait for.
    ///
    /// What is on disk then is published to the queue's subscribers before
    /// this returns, so a caller that answers after it answers after the
    /// update its change caused.
    pub(super) async fn saved(&self) -> Result<(), String> {
        let Some(persist) = self.persist.clone() else {
            return Ok(());
        };
        let written = self.delivery().written;
        let id = self.id.clone();
        let saved = tokio::task::spawn_blocking(move || persist.queue_saved(&id)).await;
        let saved = match saved {
            Ok(saved) => saved.map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        if saved.is_ok() {
            let mut delivery = self.delivery();
            delivery.durable = delivery.durable.max(written);
            self.publish(&mut delivery);
        }
        saved
    }

    /// [`saved`](Self::saved), for a queue just cleared, before its senders
    /// are told: a start would send what is still on disk. One that cannot
    /// be saved is told of all the same; the writer keeps trying.
    pub(super) async fn cleared(&self) {
        if let Err(error) = self.saved().await {
            warn!(agent_id = self.id, %error, "a cleared queue is not saved");
        }
    }

    /// Sends the inbox's waiting prompts to be saved, if they changed since
    /// last sent (or always, with `force`). Called with the inbox held, so
    /// the saves reach the writer in the order of the changes.
    fn save(&self, delivery: &mut Delivery, force: bool) {
        if self.persist.is_none() {
            return;
        }
        let now: Vec<QueuedMessage> = delivery.to_save().map(queue::to_saved).collect();
        if !force && now == delivery.saved {
            return;
        }
        self.write(delivery, now);
    }

    /// Sends `queue` to be saved as the agent's queue.
    fn write(&self, delivery: &mut Delivery, queue: Vec<QueuedMessage>) {
        let Some(persist) = &self.persist else {
            return;
        };
        persist.queue(&self.id, queue.clone());
        delivery.saved = queue;
        delivery.written += 1;
    }

    /// Sends the queue as a change would leave it (`change`, read from the
    /// inbox under the same lock, so no other change's write can come
    /// between the read and this one: Gemini's M5 review 5, Grok's 5), to
    /// be saved before the change is made: a withdrawal or a promotion
    /// answered with an error has changed nothing, in memory, on disk or
    /// for subscribers (Paseo writes its store first,
    /// `delivery.ts:1431-1466`). Then [`written_ahead`](Self::written_ahead).
    fn write_ahead(&self, delivery: &mut Delivery, change: Vec<QueuedMessage>) {
        if self.persist.is_some() {
            self.write(delivery, change);
        }
    }

    /// Waits until what [`write_ahead`](Self::write_ahead) sent is on disk.
    /// On a failure the queue as it stands is written again, so the failed
    /// write, which the writer keeps trying, does not land later.
    async fn written_ahead(&self) -> Result<(), String> {
        if self.persist.is_none() {
            return Ok(());
        }
        let saved = self.saved().await;
        if saved.is_err() {
            self.save(&mut self.delivery(), true);
        }
        saved
    }

    /// For tests: a pause in a queue change, at `stage`.
    fn stage_reached(&self, stage: &str) {
        // Called with the hook let go of, so it can change the queue again.
        #[cfg(test)]
        {
            let hook = self.hook.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(hook) = hook {
                hook(stage);
            }
        }
        let _ = stage;
    }

    pub(super) fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// The next session's generation: one more than the last.
    pub(super) fn next_generation(&self) -> u64 {
        self.generations.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Starts the run of the session `generation`: nothing running, no
    /// questions, and turns counted on from the last, or from `counted` (the
    /// agent's turns on record) when that is more.
    pub(super) fn start_run(&self, generation: u64, counted: u64) {
        let mut run = self.run.lock().unwrap_or_else(|p| p.into_inner());
        let turn_counter = run.state.turn_counter.max(counted);
        *run = Run {
            generation,
            state: RunState {
                turn_counter,
                ..RunState::default()
            },
        };
    }

    /// The run, if it is the run of the session `generation`: a session
    /// that another has replaced has none.
    pub(super) fn run_of(&self, generation: u64) -> Option<MutexGuard<'_, Run>> {
        let run = self.run.lock().unwrap_or_else(|p| p.into_inner());
        (run.generation == generation).then_some(run)
    }

    /// The session running now, if any.
    pub(super) fn session(&self) -> Option<Arc<Live>> {
        self.slot().clone()
    }

    /// A session of the agent's now. Waits for a prompt are woken: one
    /// bound in the session it replaced is lost (Gemini's M7 review 12).
    pub(super) fn set_session(&self, live: Arc<Live>) {
        *self.slot() = Some(live);
        self.changed.send_modify(|n| *n += 1);
    }

    /// Lets go of the session running now; the cell stays. Waits for a
    /// prompt are woken, as by [`set_session`](Self::set_session).
    pub(super) fn take_session(&self) -> Option<Arc<Live>> {
        let taken = self.slot().take();
        if taken.is_some() {
            self.changed.send_modify(|n| *n += 1);
        }
        taken
    }

    // ---- the inbox ----

    /// Takes a prompt into the agent's inbox: the one thing a send does to
    /// the agent, under the cell's plain locks, so it never waits behind
    /// another prompt's work. `requested` is the behaviour its sender asked
    /// for, if any; `can_steer`, whether the agent's provider takes a
    /// message into a running turn.
    ///
    /// - A repeated message id is a duplicate, if it sends the same
    ///   (`fingerprint`); with other content it is refused, as Paseo's
    ///   `agent_request_key_conflict` (`delivery.ts:1257-1261`,
    ///   `message-receipts/index.ts:85-89`).
    /// - A person's steer or interrupt (a person's default) does not wait
    ///   its turn, and runs alone: what is queued stays, and goes after its
    ///   turn (Paseo 0.19.1's `sendDirect`).
    /// - Everything else is queued in the inbox with its behaviour. A
    ///   person's queued prompt and the daemon's own (a schedule's) skip
    ///   the quiet window.
    ///
    /// A prompt's mode was checked by its send, just before this. One whose
    /// sender no longer wants it (`wanted`, asked under the inbox's lock, so
    /// a watch stopped before this sees nothing queued, and one stopped
    /// after it finds its notice taken: Codex's M6c review 17) is refused.
    pub(super) fn admit_wanted(
        &self,
        prompt: Prompt<Body>,
        requested: Option<&str>,
        can_steer: bool,
        fingerprint: u64,
        wanted: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<Admitted, String> {
        let live = self.session();
        let run = self.run_lock();
        let facts = Facts {
            can_steer,
            ..Self::facts(&run, live.as_deref())
        };
        let mut delivery = self.delivery();
        let known = receipt::Facts {
            running: facts.run.is_some(),
            can_steer,
        };
        match delivery.prompts.sent_before(&prompt.id) {
            Some(sent) if sent != fingerprint => return Err(KEY_CONFLICT.into()),
            Some(_) => {
                let receipt = kept_receipt(&delivery, &prompt.id, known);
                return Ok(Admitted::Duplicate { receipt });
            }
            None => {}
        }
        // The send-id cache forgets an id after 256 later sends. A prompt
        // still in the inbox, a direct one lined up behind a batch included,
        // is checked against what it holds (Paseo's `enqueueMessage`,
        // `delivery.ts:1257-1262`).
        if let Some(held) = delivery.inbox.get(&prompt.id) {
            if held.body.fingerprint != fingerprint {
                return Err(KEY_CONFLICT.into());
            }
            let receipt = kept_receipt(&delivery, &prompt.id, known);
            return Ok(Admitted::Duplicate { receipt });
        }
        if wanted.is_some_and(|wanted| !wanted()) {
            return Err("Its sender no longer wants it sent".into());
        }
        let kind = sender_kind(&prompt.from);
        let running = facts.run.is_some();
        // No contract flip (design-030 S6): an agent's unset behaviour is
        // `auto`, which is 0.19.1's steer default with its queue fallback.
        let behavior = receipt::resolve(requested, kind, known);
        let now = Instant::now();
        let id = prompt.id.clone();
        // A person's steer or interrupt, and a schedule's firing, do not
        // enter the queue: they go alone, in their place in line
        // (`sendDirect`; `startAgentRun` for a schedule).
        let direct = matches!(kind, SenderKind::Person | SenderKind::System)
            .then(|| Urgency::of(behavior))
            .flatten();
        // A person's switch queued behind what waits for the provider it
        // leaves is a queued prompt: the queue's cap holds for it (Codex's M7
        // review 23).
        let queues = direct.is_some() && delivery.inbox.queued_before_switch(&prompt);
        if queues && delivery.inbox.waiting().count() + facts.starting >= QUEUE_CAP {
            return Err(format!(
                "Agent {} already has {QUEUE_CAP} prompts waiting",
                self.id
            ));
        }
        let effects = match direct {
            // Not capped: it is not a queued one (`sendDirect`).
            Some(urgency) => {
                let person = Input::Person { prompt, urgency };
                delivery.inbox.on(person, &facts, now)
            }
            None => match delivery.inbox.admit(prompt, behavior, &facts, now) {
                Ok((_, effects)) => effects,
                Err(refused) => {
                    return match refused.why {
                        Refusal::Duplicate => Ok(Admitted::Duplicate { receipt: None }),
                        Refusal::Full => Err(format!(
                            "Agent {} already has {QUEUE_CAP} prompts waiting",
                            self.id
                        )),
                        Refusal::Closed => Err(format!("Agent {} takes no more prompts", self.id)),
                    };
                }
            },
        };
        // Remembered once taken: a send refused can be sent again.
        delivery.prompts.remember_send(&id, fingerprint);
        delivery.prompts.set(&id, Stand::Waiting { held: false });
        // A provider switch with prompts for the provider it leaves queued
        // before it is queued behind them (`sendDirect`, `delivery.ts:1382-
        // 1388`): a queued one now.
        let queued = direct.is_none() || delivery.inbox.state(&id).is_some();
        // What its sender is told at admission (`receiptFor`), built from
        // what is known now; kept while it waits, for a retry of its send.
        let receipt = queued.then(|| Receipt {
            behavior: behavior.name(),
            guidance: receipt::guidance(behavior, known, kind == SenderKind::Person),
        });
        if let Some(receipt) = &receipt {
            delivery.receipts.insert(id, receipt.clone());
        }
        self.apply(&mut delivery, effects);
        Ok(Admitted::Taken {
            behavior,
            running,
            receipt,
        })
    }

    /// [`admit_wanted`](Self::admit_wanted), wanted.
    #[cfg(test)]
    pub(super) fn admit(
        &self,
        prompt: Prompt<Body>,
        requested: Option<&str>,
        can_steer: bool,
        fingerprint: u64,
    ) -> Result<Admitted, String> {
        self.admit_wanted(prompt, requested, can_steer, fingerprint, None)
    }

    /// The batch the pump is to send next: one the inbox asked for already,
    /// or one a timer that came due releases now.
    pub(super) fn next_batch(&self) -> Option<Batch> {
        if let Some(batch) = self.delivery().outbox.pop_front() {
            return Some(batch);
        }
        self.drive(|inbox, facts, now| ((), inbox.on(Input::Tick, facts, now)));
        self.delivery().outbox.pop_front()
    }

    /// When the inbox next wants a tick.
    pub(super) fn next_wake(&self) -> Option<Instant> {
        self.delivery().inbox.next_wake()
    }

    /// Whether the batch still stands: no Stop came and none of its prompts
    /// was taken back since it was released.
    pub(super) fn stands(&self, batch: &Batch) -> bool {
        self.delivery().inbox.stands(batch.step)
    }

    /// The provider is taking the batch: claims its prompts and hands them
    /// over, in order. None when a Stop or a withdrawal voided it; the
    /// batch is then answered [`Dispatch::Stopped`]. Called with the run
    /// held, in the step that makes the turn theirs.
    pub(super) fn confirm(&self, batch: &Batch) -> Option<Vec<Prompt<Body>>> {
        let mut delivery = self.delivery();
        if !delivery.inbox.confirm(batch.step) {
            return None;
        }
        let prompts = (batch.prompts.iter())
            .filter_map(|id| delivery.inbox.get(id).cloned())
            .collect();
        Some(prompts)
    }

    /// What became of the batch: the inbox binds its prompts to their turn,
    /// puts them back, or ends them, and may release the next batch.
    pub(super) fn dispatched(&self, step: u64, result: Dispatch) {
        let answer = Input::Dispatched { step, result };
        self.drive(|inbox, facts, now| ((), inbox.on(answer, facts, now)));
        // A batch handed back may leave its prompts held (a Stop came while
        // it was being sent): news to who waits on them, though no prompt
        // moved (Paseo's `handBack` always reports a change, `:623-629`).
        self.changed.send_modify(|n| *n += 1);
    }

    /// [`dispatched`](Self::dispatched) for a caller that already holds the
    /// run, whose `facts` these are. A batch reported here is answered
    /// before that lock is released, so a Stop cannot settle the turn while
    /// its prompts are still only claimed. The pump's later report of the
    /// same step finds the batch already answered.
    pub(super) fn dispatched_held(&self, facts: &Facts, step: u64, result: Dispatch) {
        let answer = Input::Dispatched { step, result };
        self.drive_with(facts, |inbox, facts, now| {
            ((), inbox.on(answer, facts, now))
        });
    }

    /// Someone stopped the agent's turn: what is in the inbox is held until
    /// the agent's next prompt. The caller holds the run, whose `facts`
    /// these are.
    pub(super) fn stopped(&self, facts: &Facts) {
        // Counted with the inbox held, in the step that holds it: a
        // promotion reads the count under the same lock, so it sees the
        // Stop and its hold together or neither (Codex's M6 review 5).
        self.drive_with(facts, |inbox, facts, now| {
            self.stops.fetch_add(1, Ordering::SeqCst);
            ((), inbox.on(Input::Stop, facts, now))
        });
        // A prompt held is news to who waits on it.
        self.changed.send_modify(|n| *n += 1);
    }

    /// The agent's turn ended: what waited for that may go. `back` are the
    /// prompts of a turn a Stop canceled before it started, which wait
    /// again, held. The caller holds the run, whose `facts` these are.
    pub(super) fn turn_settled(&self, facts: &Facts, back: Vec<Prompt<Body>>) {
        let mut delivery = self.delivery();
        let now = Instant::now();
        let mut effects = Vec::new();
        let returned = !back.is_empty();
        if returned {
            // They stood as bound to the canceled turn: they wait again.
            for prompt in &back {
                let waiting = Stand::Waiting { held: true };
                delivery.prompts.set(&prompt.id, waiting);
            }
            effects.extend(delivery.inbox.restore(back, facts, now));
        }
        effects.extend(delivery.inbox.on(Input::TurnSettled, facts, now));
        self.apply(&mut delivery, effects);
        if returned {
            self.changed.send_modify(|n| *n += 1);
        }
    }

    /// Whether prompts wait that will go without a new prompt: not ones a
    /// Stop holds.
    pub(super) fn has_pending(&self) -> bool {
        self.delivery().inbox.has_pending()
    }

    /// [`has_pending`](Self::has_pending), finish notices left out.
    pub(super) fn has_pending_work(&self) -> bool {
        self.delivery().inbox.has_pending_work()
    }

    /// Takes the prompt `message_id` back out of the inbox, if it still
    /// waits there. False when a batch has claimed it since: it will be
    /// sent, and is not withdrawn.
    #[cfg(test)]
    pub(super) fn withdraw(&self, message_id: &str) -> bool {
        self.take_back(message_id, false)
    }

    /// [`withdraw`](Self::withdraw), only while the prompt is still held: a
    /// person's prompt may have reopened the inbox since its sender saw it
    /// held, and then it goes after that prompt's turn.
    pub(super) fn withdraw_held(&self, message_id: &str) -> bool {
        self.take_back(message_id, true)
    }

    fn take_back(&self, message_id: &str, only_held: bool) -> bool {
        let id = message_id.to_string();
        self.drive(|inbox, facts, now| {
            let held = matches!(
                inbox.state(&id),
                Some(PromptState::Queued { held: true, .. })
            );
            if only_held && !held {
                return (false, Vec::new());
            }
            let fx = inbox.on(Input::Withdraw(id.clone()), facts, now);
            let took = fx.iter().any(|effect| {
                matches!(
                    effect,
                    Effect::Ended {
                        prompt,
                        end: End::Withdrawn,
                    } if prompt.id == id
                )
            });
            (took, fx)
        })
    }

    /// The prompts waiting in the inbox to go, not held: what a wait asked
    /// now waits to see dispatched (Paseo's `waitForDispatch` takes the
    /// receipts of the messages there when it is asked, `delivery.ts:1505-
    /// 1512`).
    /// A person's direct prompt in line or being sent counts too: Paseo's
    /// wait also waits for the operation in progress (`waitForDispatch`,
    /// `delivery.ts:1533`; Codex's M6c review 16).
    pub(super) fn waiting_ids(&self) -> Vec<String> {
        let delivery = self.delivery();
        let queued = (delivery.inbox.waiting())
            .filter(|waiting| !waiting.held)
            .map(|waiting| waiting.prompt.id.clone());
        let direct = delivery.inbox.people_ids().into_iter();
        queued.chain(direct).collect()
    }

    /// Whether the prompt `message_id` waits in the inbox as a queued one
    /// (not a person's direct prompt in line).
    pub(super) fn is_queued(&self, message_id: &str) -> bool {
        self.delivery().inbox.state(message_id).is_some()
    }

    /// What the send of the prompt `message_id` asked, as one number, while
    /// the inbox holds it.
    pub(super) fn fingerprint(&self, message_id: &str) -> Option<u64> {
        let delivery = self.delivery();
        let prompt = delivery.inbox.get(message_id);
        prompt.map(|prompt| prompt.body.fingerprint)
    }

    /// Whether a person's direct prompt is in line or being sent.
    pub(super) fn has_people(&self) -> bool {
        !self.delivery().inbox.people_ids().is_empty()
    }

    /// The agent's chat is moving to another provider ([`super::switch`])
    /// while the guard lives.
    pub(super) fn switching(&self) -> Switching<'_> {
        self.switching.fetch_add(1, Ordering::SeqCst);
        Switching(self)
    }

    /// Whether a provider switch is under way.
    pub(super) fn is_switching(&self) -> bool {
        self.switching.load(Ordering::SeqCst) > 0
    }

    /// Where the prompt `message_id` stands, if the cell knows of it.
    pub(super) fn stand(&self, message_id: &str) -> Option<Stand> {
        let delivery = self.delivery();
        let stand = delivery.prompts.stand(message_id)?.clone();
        Some(match stand {
            Stand::Waiting { .. } => Stand::Waiting {
                held: matches!(
                    delivery.inbox.state(message_id),
                    Some(PromptState::Queued { held: true, .. })
                ),
            },
            other => other,
        })
    }

    /// Moves whenever a prompt is bound to a turn, ends without one, or is
    /// held.
    pub(super) fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Calls into the inbox with what the agent is doing now, and carries
    /// out what it asks. Takes the run: not for a caller that holds it.
    fn drive<R>(
        &self,
        call: impl FnOnce(&mut Inbox<Body>, &Facts, Instant) -> (R, Vec<Effect<Body>>),
    ) -> R {
        let live = self.session();
        let run = self.run_lock();
        let facts = Self::facts(&run, live.as_deref());
        self.drive_with(&facts, call)
    }

    /// [`drive`](Self::drive) for a caller that holds the run, whose
    /// `facts` these are.
    fn drive_with<R>(
        &self,
        facts: &Facts,
        call: impl FnOnce(&mut Inbox<Body>, &Facts, Instant) -> (R, Vec<Effect<Body>>),
    ) -> R {
        let mut delivery = self.delivery();
        let (result, effects) = call(&mut delivery.inbox, facts, Instant::now());
        self.apply(&mut delivery, effects);
        result
    }

    /// What the inbox is told of the agent: the turn running on its current
    /// session (`live`), if any, and whether that session can be steered.
    fn facts(run: &Run, live: Option<&Live>) -> Facts {
        let active = (live.map(|live| live.generation) == Some(run.generation))
            .then_some(run.state.run.as_ref())
            .flatten();
        Facts {
            run: active.map(|active| TurnKey {
                generation: run.generation,
                turn_id: active.turn_id.clone(),
            }),
            can_steer: live.is_some_and(|live| live.info.capabilities.steer),
            starting: active.map_or(0, |active| active.starting.len()),
        }
    }

    /// Carries out what the inbox asked: a batch for the pump, a timer for
    /// it to keep, and where prompts stand now.
    fn apply(&self, delivery: &mut Delivery, effects: Vec<Effect<Body>>) {
        let mut moved = false;
        for effect in effects {
            match effect {
                Effect::Send(batch) => {
                    delivery.outbox.push_back(batch);
                    self.wake();
                }
                // The pump reads the inbox's next timer when it wakes.
                Effect::WakeAt(_) => self.wake(),
                Effect::Bound { prompts, turn, how } => {
                    // A steer is in the turn from where the log was when the
                    // CLI said it joined; a turn's own prompts once it says
                    // the turn began.
                    let joined = (prompts.iter()).find_map(|p| delivery.joined.remove(&p.id));
                    let steered = how == How::Steered;
                    let taken = steered.then(|| joined.unwrap_or_else(|| self.head()));
                    for prompt in prompts {
                        delivery.receipts.remove(&prompt.id);
                        let turn = turn.clone();
                        let bound = Stand::Bound { turn, how, taken };
                        delivery.prompts.set(&prompt.id, bound);
                    }
                    moved = true;
                }
                Effect::Ended { prompt, end } => {
                    match &end {
                        End::Withdrawn => {
                            debug!(
                                agent_id = self.id,
                                message_id = prompt.id,
                                "a prompt was withdrawn"
                            );
                        }
                        End::Rejected { error: why } | End::Undelivered { reason: why } => {
                            warn!(
                                agent_id = self.id,
                                message_id = prompt.id,
                                why,
                                "a prompt got no turn"
                            );
                        }
                        End::Cleared(closure) => {
                            warn!(
                                agent_id = self.id,
                                message_id = prompt.id,
                                why = inbox::cleared(*closure),
                                "a prompt got no turn"
                            );
                        }
                    }
                    // It can be sent again.
                    delivery.receipts.remove(&prompt.id);
                    delivery.joined.remove(&prompt.id);
                    delivery.prompts.forget_send(&prompt.id);
                    delivery.prompts.set(&prompt.id, Stand::Ended(end));
                    moved = true;
                }
                // Its prompts wait again, held: news to who waits on them.
                Effect::Held { error } => {
                    warn!(
                        agent_id = self.id,
                        error, "a batch failed; the inbox is held until the agent's next prompt"
                    );
                    moved = true;
                }
            }
        }
        if moved {
            self.changed.send_modify(|n| *n += 1);
        }
        self.save(delivery, false);
        self.stage(delivery);
    }

    /// Notes the queue as clients would see it now, to be published once
    /// the write that has it is on disk: at once without a home, else by
    /// whoever waits for the save next ([`saved`](Self::saved)), or by a
    /// task that does when nobody does.
    fn stage(&self, delivery: &mut Delivery) {
        let items: Vec<Value> = (delivery.inbox.waiting())
            .map(|w| queue_sync::item(&w))
            .collect();
        let held = delivery.inbox.phase() == inbox::Phase::Held;
        let same = match delivery.unpublished.back() {
            Some((_, last, was)) => *last == items && *was == held,
            None => delivery.view.is(&items, &queue_sync::meta(held)),
        };
        if same {
            return;
        }
        let written = delivery.written;
        delivery.unpublished.push_back((written, items, held));
        if self.persist.is_none() {
            delivery.durable = written;
        }
        self.publish(delivery);
        if !delivery.unpublished.is_empty() {
            self.publish_later();
        }
    }

    /// Publishes the newest state whose write is on disk
    /// (`agent.queue.update`), and drops the ones before it. Called with
    /// the inbox held, so changes go out in order, and a read under the
    /// same lock sees exactly the state up to its head.
    fn publish(&self, delivery: &mut Delivery) {
        let mut newest = None;
        while let Some((written, _, _)) = delivery.unpublished.front() {
            if *written > delivery.durable {
                break;
            }
            newest = delivery.unpublished.pop_front();
        }
        let Some((_, items, held)) = newest else {
            return;
        };
        let Some(change) = delivery.view.replace(items, queue_sync::meta(held)) else {
            return;
        };
        if let Some(events) = &self.events {
            // Nobody connected is fine.
            let resource = self.resource();
            let _ = events.send(Arc::new(StoreEvent::Synced { resource, change }));
        }
    }

    /// Waits for the queue's save in the background, and publishes what it
    /// saved: for changes nobody waits on (a batch bound to its turn, a
    /// Stop). A save that fails publishes nothing; the next change tries
    /// again.
    fn publish_later(&self) {
        if self.publishing.swap(true, Ordering::SeqCst) {
            return;
        }
        let (Some(cell), Ok(runtime)) = (self.me.upgrade(), tokio::runtime::Handle::try_current())
        else {
            self.publishing.store(false, Ordering::SeqCst);
            return;
        };
        runtime.spawn(async move {
            loop {
                let saved = cell.saved().await;
                cell.publishing.store(false, Ordering::SeqCst);
                let more = !cell.delivery().unpublished.is_empty();
                if saved.is_err() || !more || cell.publishing.swap(true, Ordering::SeqCst) {
                    return;
                }
            }
        });
    }

    // ---- the queue on the wire ----

    fn resource(&self) -> Resource {
        Resource::Queue {
            agent_id: self.id.clone(),
        }
    }

    /// The queue for a client holding `cursor`.
    pub(super) fn queue_read(&self, cursor: Option<&Cursor>) -> synced::Read {
        self.delivery().view.read(self.resource(), cursor)
    }

    /// Takes the queued message `message_id` out of the inbox
    /// (`agent.queue.withdraw`; Paseo's `withdraw`, `delivery.ts:1436-1448`
    /// at v0.19.1): the message as it was, or why not. The queue without it
    /// is saved first; a save that fails is the error, and changes nothing.
    /// Answered once the queue's update is published.
    pub(super) async fn withdraw_queued(&self, message_id: &str) -> Result<Withdrawal, String> {
        {
            let mut delivery = self.delivery();
            let found = (delivery.inbox.waiting())
                .find(|waiting| waiting.prompt.id == message_id)
                .map(|waiting| waiting.dispatching);
            let without = match found {
                None => return Ok(Withdrawal::NotFound),
                Some(true) => return Ok(Withdrawal::AlreadyDispatching),
                Some(false) => (delivery.to_save())
                    .filter(|waiting| waiting.prompt.id != message_id)
                    .map(queue::to_saved)
                    .collect(),
            };
            self.write_ahead(&mut delivery, without);
            delivery.withdrawing(message_id);
        }
        self.stage_reached("withdraw-read");
        let written = self.written_ahead().await;
        self.stage_reached("withdraw-written");
        let id = message_id.to_string();
        if let Err(error) = written {
            // Nothing changed: the queue as it stands, the message with it.
            let mut delivery = self.delivery();
            delivery.withdrawn(&id);
            self.save(&mut delivery, true);
            return Err(error);
        }
        let withdrawal = self.drive(|inbox, facts, now| {
            let found = (inbox.waiting())
                .find(|waiting| waiting.prompt.id == id)
                .map(|waiting| (waiting.dispatching, queue_sync::item(&waiting)));
            match found {
                None => (Withdrawal::NotFound, Vec::new()),
                // A batch took it while the save was on its way: that batch's
                // own save, after this one, has it again.
                Some((true, _)) => (Withdrawal::AlreadyDispatching, Vec::new()),
                Some((false, item)) => {
                    let fx = inbox.on(Input::Withdraw(id.clone()), facts, now);
                    (Withdrawal::Withdrawn(item), fx)
                }
            }
        });
        {
            // Out of the inbox, or a batch has it: saved as it stands.
            let mut delivery = self.delivery();
            delivery.withdrawn(&id);
            if !matches!(withdrawal, Withdrawal::Withdrawn(_)) {
                self.save(&mut delivery, true);
            }
        }
        self.settled().await;
        Ok(withdrawal)
    }

    /// Sends the queued message `message_id` now, with `urgency`, and
    /// everything queued before it (`agent.queue.promote`; Paseo's
    /// `promote`, `delivery.ts:1449-1467` at v0.19.1). The promoted queue is
    /// saved first, as the store's `promote` writes it (`store.ts`): the
    /// messages up to it that are not being dispatched, released, with the
    /// urgency. A save that fails is the error, and changes nothing.
    pub(super) async fn promote(
        &self,
        message_id: &str,
        urgency: Urgency,
    ) -> Result<inbox::Promotion, String> {
        let stops = {
            let mut delivery = self.delivery();
            let waiting: Vec<_> = delivery.to_save().collect();
            let Some(at) = waiting.iter().position(|w| w.prompt.id == message_id) else {
                return Ok(inbox::Promotion::NotFound);
            };
            if waiting[at].dispatching {
                return Ok(inbox::Promotion::AlreadyDispatching);
            }
            let saved_urgency = match urgency {
                Urgency::Steer => SavedUrgency::Steer,
                Urgency::Interrupt => SavedUrgency::Interrupt,
            };
            let promoted = (waiting.into_iter().enumerate())
                .map(|(i, w)| {
                    let dispatching = w.dispatching;
                    let mut message = queue::to_saved(w);
                    if i <= at && !dispatching {
                        message.urgency = Some(saved_urgency);
                        message.held = false;
                        message.promoted = true;
                    }
                    message
                })
                .collect();
            self.write_ahead(&mut delivery, promoted);
            self.stops.load(Ordering::SeqCst)
        };
        self.written_ahead().await?;
        self.stage_reached("promote-written");
        // A Stop that came during the write holds the queue it would have
        // released (Paseo's `stopped()` check, `delivery.ts:1451-1455` at
        // v0.19.1): it stays held, and is saved so again. Checked in the
        // step that would release it, under the inbox's lock, so no Stop can
        // come between the check and the release (Gemini's M5 review 5,
        // Codex's M6 review 5, Gemini's M6 review 11).
        self.stage_reached("promote-deciding");
        let mut overtaken = false;
        let promotion = self.drive(|inbox, facts, now| {
            if self.stops.load(Ordering::SeqCst) != stops {
                overtaken = true;
                return (inbox::Promotion::Promoted, Vec::new());
            }
            inbox.promote(message_id, urgency, facts, now)
        });
        if overtaken {
            self.save(&mut self.delivery(), true);
        }
        self.settled().await;
        Ok(promotion)
    }

    /// [`saved`](Self::saved) after a change that is made: a failure is
    /// logged, and the change is published once a later save lands.
    async fn settled(&self) {
        if let Err(error) = self.saved().await {
            warn!(agent_id = self.id, %error, "a queue change is not saved yet");
        }
    }

    /// Takes a just-admitted prompt back after its save failed, unless the
    /// provider has it already: true when it was taken. A batch that has it
    /// but has not been handed to the provider does not send it.
    pub(super) fn retract(&self, message_id: &str) -> bool {
        let id = message_id.to_string();
        self.drive(|inbox, facts, now| {
            let fx = inbox.on(Input::Retract(id.clone()), facts, now);
            let ended = |effect: &Effect<Body>| {
                matches!(effect, Effect::Ended { prompt, .. } if prompt.id == id)
            };
            let took = fx.iter().any(ended);
            (took, fx)
        })
    }

    fn run_lock(&self) -> MutexGuard<'_, Run> {
        self.run.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn delivery(&self) -> MutexGuard<'_, Delivery> {
        self.delivery.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Marks `live` as let go of: [`until_retired`](Self::until_retired)
    /// waits for its CLI to exit.
    pub(super) fn set_retiring(&self, live: &Arc<Live>) {
        *self.retiring.lock().unwrap_or_else(|p| p.into_inner()) = Some(live.ended.subscribe());
        *self.retired.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(live);
    }

    /// The session last let go of, while its CLI has not ended. A leaf.
    pub(super) fn retired_session(&self) -> Option<Arc<Live>> {
        let retired = self.retired.lock().unwrap_or_else(|p| p.into_inner());
        retired.upgrade().filter(|live| !*live.ended.borrow())
    }

    /// Waits for the CLI of a session let go of to exit, at most `within`,
    /// so the next one does not find the provider's session still held
    /// (Codex refuses a thread another app-server has open). Every opener
    /// waits, not only the first. Whether it exited in time.
    pub(super) async fn until_retired(&self, within: std::time::Duration) -> bool {
        let retiring = self
            .retiring
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let Some(mut ended) = retiring else {
            return true;
        };
        let exited = tokio::time::timeout(within, ended.wait_for(|ended| *ended))
            .await
            .is_ok();
        let mut retiring = self.retiring.lock().unwrap_or_else(|p| p.into_inner());
        if retiring.as_ref().is_some_and(|r| r.same_channel(&ended)) {
            *retiring = None;
        }
        exited
    }

    fn slot(&self) -> MutexGuard<'_, Option<Arc<Live>>> {
        self.session.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_session_starts_an_empty_run_that_counts_on() {
        let cell = AgentCell::default();
        cell.start_run(1, 3);
        {
            let mut run = cell.run_of(1).expect("the first session's run");
            run.state.turn_counter += 1;
            run.state.run = Some(ActiveRun::new("t4".into()));
            run.state.background = 1;
            run.state.wakes = true;
        }
        cell.start_run(2, 0);
        assert!(cell.run_of(1).is_none(), "the old session has no run");
        let run = cell.run_of(2).expect("the new session's run");
        assert_eq!(run.state.turn_counter, 4, "counted on, not from the record");
        assert!(run.state.active_turn().is_none() && run.state.background == 0 && !run.state.wakes);
        drop(run);
        cell.start_run(3, 9);
        assert_eq!(cell.run_of(3).unwrap().state.turn_counter, 9);
    }

    #[test]
    fn a_stop_outranks_a_replacement_and_the_outcome_is_published_once() {
        let mut run = ActiveRun::new("t1".into());
        let mut completion = run.completion();
        assert_eq!(run.cancel_for(CancelCause::Stop), None);
        let replace = CancelCause::Replace { by: "m2".into() };
        assert_eq!(run.cancel_for(replace), Some(CancelCause::Stop));
        assert_eq!(run.cancel, Some(CancelCause::Stop));
        assert!(!run.replacing());
        assert!(completion.borrow_and_update().is_none());
        run.complete(TurnOutcome::SessionClosed);
        // The run is gone, and its outcome stays to be read.
        assert_eq!(*completion.borrow(), Some(TurnOutcome::SessionClosed));
    }

    #[test]
    fn a_run_the_cli_starts_by_itself_has_a_public_id_and_the_adapters_name() {
        let mut state = RunState {
            turn_counter: 4,
            ..RunState::default()
        };
        assert_eq!(
            state.start_own(Some("self-1".into())).as_deref(),
            Some("autonomous-turn-5")
        );
        let run = state.run.as_ref().unwrap();
        assert_eq!(
            (run.token.as_str(), run.origin),
            ("self-1", Origin::SelfStarted)
        );
        assert_eq!(state.public_turn("self-1"), Some("autonomous-turn-5"));
        // Said again, it is the same run.
        assert_eq!(state.start_own(Some("self-1".into())), None);
        assert_eq!(state.turn_counter, 5);

        // Ended, its name still leads to its turn; a prompt's turn is
        // called by its public id, and only while it runs.
        state.run = Some(ActiveRun::new("foreground-turn-6".into()));
        let run = state.run.as_ref().unwrap();
        assert_eq!(
            (run.token.as_str(), run.origin),
            ("foreground-turn-6", Origin::Prompt)
        );
        assert_eq!(state.public_turn("self-1"), Some("autonomous-turn-5"));
        assert_eq!(
            state.public_turn("foreground-turn-6"),
            Some("foreground-turn-6")
        );
        assert_eq!(state.public_turn("foreground-turn-2"), None);

        // One announced while a turn runs is no run: its rows are that turn's.
        assert_eq!(state.start_own(Some("self-2".into())), None);
        assert_eq!(state.active_turn(), Some("foreground-turn-6"));
        assert_eq!(state.public_turn("self-2"), Some("foreground-turn-6"));

        // An adapter that names none: the public id is the token.
        state.run = None;
        state.turn_counter = 6;
        assert_eq!(state.start_own(None).as_deref(), Some("autonomous-turn-7"));
        assert_eq!(state.run.as_ref().unwrap().token, "autonomous-turn-7");

        // Only the last few are remembered.
        for n in 0..REMEMBERED_OWN_RUNS {
            state.run = None;
            state.start_own(Some(format!("late-{n}")));
        }
        assert_eq!(state.public_turn("self-1"), None);
    }

    fn prompt(id: &str, from: Sender, fingerprint: u64) -> Prompt<Body> {
        Prompt {
            id: id.into(),
            from,
            body: Body {
                prompt: "text".into(),
                shared: None,
                user_message: Value::Null,
                images: Vec::new(),
                kept: Vec::new(),
                text: "text".into(),
                names: false,
                enqueued_at: String::new(),
                fingerprint,
                server_id: None,
                attempted_upto: None,
            },
            mode: None,
            unarchive: true,
            alone: false,
            switch: None,
        }
    }

    /// Gemini's M4 review, finding 3: a retry of a send still queued gets
    /// its receipt again, and a send reusing its id for other content is
    /// refused, also once the id has left the cache of recent sends
    /// (`enqueueMessage`, `delivery.ts:1257-1262` at v0.19.1).
    #[test]
    fn a_queued_sends_retry_gets_its_receipt_and_a_conflict_is_refused() {
        let cell = AgentCell::default();
        let queued = |fingerprint| prompt("q", Sender::Agent("a".into()), fingerprint);
        let Ok(Admitted::Taken {
            receipt: Some(receipt),
            ..
        }) = cell.admit(queued(7), Some("queue"), true, 7)
        else {
            panic!("not queued with a receipt");
        };
        assert_eq!(
            cell.admit(queued(7), Some("queue"), true, 7),
            Ok(Admitted::Duplicate {
                receipt: Some(receipt.clone())
            })
        );
        // Enough later sends that the cache forgets `q`.
        let later = crate::agents::prompts::REMEMBERED_SENDS as u64 + 1;
        for n in 0..later {
            let person = prompt(&format!("p{n}"), Sender::Person, n);
            cell.admit(person, None, true, n).unwrap();
        }
        assert_eq!(
            cell.admit(queued(8), Some("queue"), true, 8),
            Err(KEY_CONFLICT.to_string())
        );
        assert_eq!(
            cell.admit(queued(7), Some("queue"), true, 7),
            Ok(Admitted::Duplicate {
                receipt: Some(receipt)
            })
        );
    }

    /// Gemini's M5 review, finding 10: a queued prompt restored at start
    /// (or handed back by a Stop) answers a retry of its send with a
    /// receipt, as Paseo builds one for restored items
    /// (`delivery.ts:1202-1212` at v0.19.1), not as a bare duplicate.
    #[test]
    fn a_restored_prompts_retry_gets_a_receipt() {
        let cell = AgentCell::default();
        let queued = || prompt("r", Sender::Agent("a".into()), 7);
        cell.restore_saved(vec![Saved {
            prompt: queued(),
            seq: 1,
            urgency: None,
            held: true,
            promoted: false,
        }]);
        match cell.admit(queued(), Some("queue"), true, 7) {
            Ok(Admitted::Duplicate {
                receipt: Some(receipt),
            }) => assert_eq!(receipt.behavior, "queue"),
            other => panic!("not a queued receipt: {other:?}"),
        }
    }

    /// A cell saved under a fresh home: the cell, the home, and the writer.
    fn saved_cell() -> (Arc<AgentCell>, std::path::PathBuf, crate::persist::Writer) {
        let home = std::env::temp_dir().join(format!("burrow-cell-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let (persist, writer, _) = Persist::open(&home).unwrap();
        let timing = inbox::Timing::default();
        let cell =
            Arc::new_cyclic(|me| AgentCell::new("a1", timing, Some(persist), None, me.clone()));
        (cell, home, writer)
    }

    fn hook(cell: &AgentCell, hook: impl Fn(&str) + Send + Sync + 'static) {
        *cell.hook.lock().unwrap() = Some(Arc::new(hook));
    }

    fn from_agent(id: &str, fingerprint: u64) -> Prompt<Body> {
        prompt(id, Sender::Agent("b".into()), fingerprint)
    }

    /// Gemini's M5 review 5, Grok's 5: a withdrawal reads the queue and
    /// sends it to be saved under one lock, so a message admitted after the
    /// read is never saved over by the older queue: once the withdrawal's
    /// write is on disk, the newer message is there too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_withdrawal_saves_no_older_queue_over_a_newer_one() {
        let (cell, home, writer) = saved_cell();
        for (id, n) in [("a", 1), ("b", 2)] {
            cell.admit(from_agent(id, n), Some("queue"), true, n)
                .unwrap();
        }
        cell.saved().await.unwrap();
        let (admitter, saved_home) = (Arc::downgrade(&cell), home.clone());
        hook(&cell, move |stage| match stage {
            "withdraw-read" => {
                let cell = admitter.upgrade().unwrap();
                cell.admit(from_agent("c", 3), Some("queue"), true, 3)
                    .unwrap();
            }
            "withdraw-written" => {
                let ids = crate::persist::saved_queue_ids(&saved_home, "a1");
                assert!(ids.contains(&"c".to_string()), "c is not saved: {ids:?}");
            }
            _ => {}
        });
        let withdrawn = cell.withdraw_queued("a").await.unwrap();
        let taken = matches!(withdrawn, Withdrawal::Withdrawn(_));
        assert!(taken, "{withdrawn:?}");
        assert_eq!(crate::persist::saved_queue_ids(&home, "a1"), ["b", "c"]);
        writer.close().unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Gemini's M5 review 5: a Stop that comes while a promotion's write is
    /// on its way leaves the queue held, as Paseo's `stopped()` check does
    /// (`delivery.ts:1451-1455` at v0.19.1).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_during_a_promotions_write_keeps_the_queue_held() {
        let (cell, home, writer) = saved_cell();
        cell.admit(from_agent("a", 1), Some("queue"), true, 1)
            .unwrap();
        cell.saved().await.unwrap();
        let stopper = Arc::downgrade(&cell);
        hook(&cell, move |stage| {
            if stage == "promote-written" {
                stopper.upgrade().unwrap().stopped(&Facts::default());
            }
        });
        let promoted = cell.promote("a", Urgency::Steer).await.unwrap();
        assert_eq!(promoted, inbox::Promotion::Promoted);
        assert_eq!(cell.delivery().inbox.phase(), inbox::Phase::Held);
        writer.close().unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Codex's M6 review 6: a message admitted while a withdrawal's write is
    /// on its way does not save the withdrawn message back: once the
    /// withdrawal is on disk, no later save has it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_withdrawn_message_is_not_saved_back_by_an_admission() {
        let (cell, home, writer) = saved_cell();
        cell.admit(from_agent("a", 1), Some("queue"), true, 1)
            .unwrap();
        cell.saved().await.unwrap();
        let (admitter, saved_home) = (Arc::downgrade(&cell), home.clone());
        hook(&cell, move |stage| match stage {
            "withdraw-read" => {
                let cell = admitter.upgrade().unwrap();
                cell.admit(from_agent("b", 2), Some("queue"), true, 2)
                    .unwrap();
            }
            "withdraw-written" => {
                let ids = crate::persist::saved_queue_ids(&saved_home, "a1");
                assert_eq!(ids, ["b"], "the withdrawn message was saved back");
            }
            _ => {}
        });
        let withdrawn = cell.withdraw_queued("a").await.unwrap();
        let taken = matches!(withdrawn, Withdrawal::Withdrawn(_));
        assert!(taken, "{withdrawn:?}");
        assert_eq!(crate::persist::saved_queue_ids(&home, "a1"), ["b"]);
        writer.close().unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Codex's M6 review 5, Gemini's M6 review 11: a Stop that comes after
    /// the promotion's write is on disk, just before the promotion releases
    /// the queue, still leaves it held.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_just_before_a_promotion_releases_the_queue_keeps_it_held() {
        let (cell, home, writer) = saved_cell();
        cell.admit(from_agent("a", 1), Some("queue"), true, 1)
            .unwrap();
        cell.saved().await.unwrap();
        let stopper = Arc::downgrade(&cell);
        hook(&cell, move |stage| {
            if stage == "promote-deciding" {
                stopper.upgrade().unwrap().stopped(&Facts::default());
            }
        });
        let promoted = cell.promote("a", Urgency::Steer).await.unwrap();
        assert_eq!(promoted, inbox::Promotion::Promoted);
        assert_eq!(cell.delivery().inbox.phase(), inbox::Phase::Held);
        writer.close().unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Codex's M6b review 27, Gemini's 15: another withdrawal's write
    /// ahead, while one is on its way, does not put that one's message back
    /// on disk.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_withdrawal_does_not_save_back_the_first_ones_message() {
        let (cell, home, writer) = saved_cell();
        for (id, n) in [("a", 1), ("b", 2), ("c", 3)] {
            cell.admit(from_agent(id, n), Some("queue"), true, n)
                .unwrap();
        }
        cell.saved().await.unwrap();
        let (second, saved_home) = (Arc::downgrade(&cell), home.clone());
        let written = AtomicU64::new(0);
        hook(&cell, move |stage| {
            if stage != "withdraw-written" {
                return;
            }
            // The first withdrawal's write is on disk: a second one now, all
            // of it, on a runtime of its own.
            if written.fetch_add(1, Ordering::SeqCst) == 0 {
                let cell = second.upgrade().unwrap();
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    runtime.block_on(cell.withdraw_queued("b")).unwrap()
                })
                .join()
                .unwrap();
                return;
            }
            // The second one's write ahead is on disk.
            let ids = crate::persist::saved_queue_ids(&saved_home, "a1");
            assert_eq!(ids, ["c"], "the first withdrawal's message was saved back");
        });
        let withdrawn = cell.withdraw_queued("a").await.unwrap();
        let taken = matches!(withdrawn, Withdrawal::Withdrawn(_));
        assert!(taken, "{withdrawn:?}");
        assert_eq!(crate::persist::saved_queue_ids(&home, "a1"), ["c"]);
        writer.close().unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    fn pending(id: &str) -> Pending {
        Pending {
            client_id: id.into(),
            provider_id: format!("p-{id}"),
            request: serde_json::json!({"id": id}),
        }
    }

    #[test]
    fn a_request_is_the_running_turns_or_else_the_sessions() {
        let mut state = RunState::default();
        assert!(state.ask(pending("a")), "the only one pending");
        state.run = Some(ActiveRun::new("t1".into()));
        assert!(!state.ask(pending("b")));
        assert_eq!(state.orphans, [pending("a")]);
        assert_eq!(state.run.as_ref().unwrap().permissions, [pending("b")]);
        let order: Vec<&str> = state.pending().map(|p| p.client_id.as_str()).collect();
        assert_eq!(order, ["b", "a"]);

        // The turn ends and takes its own; the session's stays.
        let run = state.run.take().unwrap();
        assert_eq!(run.permissions, [pending("b")]);
        assert!(state.asking());
        assert_eq!(
            state.take_pending(|p| p.provider_id == "p-a"),
            Some(pending("a"))
        );
        assert!(!state.asking());
        assert_eq!(state.take_pending(|p| p.client_id == "a"), None);

        state.run = Some(ActiveRun::new("t2".into()));
        state.ask(pending("c"));
        state.orphans.push(pending("d"));
        assert_eq!(state.take_all_pending(), [pending("c"), pending("d")]);
        assert!(!state.asking());
    }
}
