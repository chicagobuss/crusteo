//! An agent's inbox: Paseo 0.19.1's agent-message delivery
//! (`agent-messages/delivery.ts`) as one pure state machine per agent, for
//! the cell that owns it (`crusteo/design-031-core.md` §1.2, §1.4-1.6;
//! re-ported from 0.18.1 by `crusteo/design-030-northstar.md` §4.1).
//!
//! No tokio, no `Daemon`, no I/O. The cell calls [`Inbox::admit`] and
//! [`Inbox::on`] under its state lock, with the time and what it knows about
//! the agent ([`Facts`]), and carries out the [`Effect`]s: at most one
//! [`Batch`] to send at a time (Paseo's one operation in flight per
//! recipient, `releasing`), when to tick next, and the prompts that leave
//! (bound to a turn, or ended). The body of a prompt is the daemon's; the
//! inbox only moves it, and hands it back out with the prompt's end.
//!
//! Paseo's two machines, as the code has them (line numbers are
//! `delivery.ts` at `v0.19.1`; where the plan reads differently, the code
//! decides and the comment says so):
//!
//! - The inbox's [`Phase`] (`:97-116`): `Collecting` while the quiet window
//!   is open (it closes 1 s after another agent's latest arrival and no
//!   later than 10 s after it opened; Paseo uses 2 s, `:32`, `:34`,
//!   `:979-1015`, and the shorter window is the owner's decision of
//!   2026-11-30); `Waiting` once it closed, released as soon as the agent
//!   is idle and looked at again every 1 s while it runs (`attempt`,
//!   `:950-965`; `rest`, `:702-707`); `Held` after a Stop (`hold`,
//!   `:1127-1138`) or a dispatch that failed for a passing reason
//!   (`:752-758`), until a later prompt reopens it or a prompt in it is
//!   promoted.
//! - Each prompt in it (`Admitted`, `:68-87`): queued, with its urgency (a
//!   steer or an interrupt not released yet), whether a Stop held it and
//!   whether it was promoted; dispatching, in the batch the provider is
//!   being handed (the store's `dispatching`); or claimed, once the
//!   provider admitted it. Its ends (bound to a turn, withdrawn,
//!   undelivered) leave the inbox as effects.
//!
//! Paseo chains the operations on one recipient (`run`, `:687-699`): queue
//! steps (`lineUp`, `:931-938`), each with the prompts admitted before it
//! and the Stops it has seen, and a person's prompt (`sendDirect`,
//! `:1352-1422`), which runs alone. Here they wait in a line and run one at
//! a time, in order. One runs as soon as the one ahead of it is answered
//! (or at once, when nothing is ahead), not a microtask later.
//!
//! What 0.19 changed from 0.18.1, which this inbox was first ported from: a
//! person's prompt runs alone and the queue drains after its turn
//! (`:216-225`, `:1403-1419`); an agent's steer that the running turn
//! cannot take waits for the turn's end instead of replacing it
//! (`:738-745`, `:878-883`); an agent's steer or interrupt leaves a
//! person's queued prompts in place while a turn runs (`:868-874`); a
//! person's queued prompt skips the quiet window (`:998-1005`); a notice's
//! steer still batches in it (`:988-990`); a dispatch that fails for a
//! passing reason goes back in place and holds the inbox (`:752-758`);
//! [`Inbox::promote`] releases a prompt and everything before it
//! (`:1445-1467`); and what a steer releases goes one mode group at a time
//! (`:877`, `:884-888`).
//!
//! The store (`:606-665`) is the cell's: it saves [`Inbox::waiting`] each
//! time the inbox changes, and at start hands what was saved back with
//! [`Inbox::restore_saved`] (`restore`, `:1193-1223`). A stopping daemon
//! sends nothing more and keeps what waits (`close`, `:1543-1555`). A prompt
//! that switches the chat's provider ([`Switch`]) travels alone; only its
//! own release cuts the running turn off for it, and what a later steer or
//! interrupt releases stops short of it (`:859-862`, `:877`); a person's
//! that would carry what is queued for the provider it leaves is queued
//! behind it instead (`:1375-1402`). Burrow has no
//! out-of-band commands (`tryRunOutOfBand`): a closed window that finds the
//! agent running only waits to look again (`:957-963`).
//!
//! Two calls are Burrow's own, for the cell: [`Inbox::stands`] (ask before
//! opening a CLI session) and [`Inbox::restore`] (a turn a Stop canceled
//! before it started gives its prompts back).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use burrow_protocol::notices::Closure;

use super::receipt::Behavior;
use super::turn::TurnKey;

/// A prompt's id: its sender's message id, or one the daemon gave it.
pub type MessageId = String;

/// The most queued prompts an inbox holds, a batch whose turn has not
/// started yet included; the next is refused at admission (Paseo's
/// `MAX_AGENT_QUEUE_DEPTH`, `store.ts:5` at `v0.19.1`; Burrow had 200). A
/// person's direct prompt is not a queued one, and is not capped.
pub const QUEUE_CAP: usize = 100;

/// How a prompt ends when its agent is deleted (design-031 commit 19).
pub const DELETED: &str = "The agent was deleted before the message was delivered";
/// How a prompt ends when its agent is archived: an archived agent's queue
/// is cleared (Paseo 0.19.1's archive callback, `bootstrap.ts:1562-1566`).
pub const ARCHIVED: &str = "The agent was archived before the message was delivered";
/// How a person's prompt ends when a Stop cancels its turn before it starts.
pub const STOPPED: &str = "The agent was stopped before the prompt's turn started";
/// How a person's steer ends when the turn it went to changed under it
/// (Paseo's `AgentTurnChangedError`, `agent-manager.ts`).
pub const TURN_CHANGED: &str = "Active turn changed before steering could be delivered";
/// How a person's prompt ends when the turn it was to replace runs on
/// (Paseo's `AgentTurnBusyError`).
pub const STILL_RUNNING: &str = "The agent's running turn could not be replaced";
/// How a prompt ends that would not unarchive its archived agent.
pub const LEFT_ARCHIVED: &str = "The agent is archived, and the message does not unarchive it";

/// The inbox's timers. Tests shorten them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// The quiet window closes this long after the latest arrival
    /// (`QUIET_MS`, `:32`).
    pub quiet: Duration,
    /// Steady arrivals cannot keep it open longer than this
    /// (`MAX_COLLECTING_MS`, `:34`).
    pub cap: Duration,
    /// How often a closed window looks again while the agent runs (Paseo
    /// uses `QUIET_MS` for it too, `:706`, `:957`).
    pub retry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            quiet: Duration::from_secs(1),
            cap: Duration::from_secs(10),
            // As often as the window is long, as Paseo looks again.
            retry: Duration::from_secs(1),
        }
    }
}

/// Who sent a prompt (design-031 §1.2). The inbox only carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sender {
    Person,
    Agent(String),
    Outside(String),
    /// A finish notice about `child`, going by `title` (Paseo's
    /// `agent-notification` source, `finish-subscriptions/index.ts:333-339`).
    Notice {
        child: String,
        event: String,
        title: Option<String>,
    },
    /// The daemon's own (a schedule's prompt). Paseo's `DirectPrompt`
    /// (`:137-159`) is "a person's, or the daemon's own"; Burrow queues a
    /// schedule's prompt, and to these rules it is a person's queued one.
    System,
}

impl Sender {
    /// Whether Paseo gives such a prompt a `source`: another agent's
    /// message, a notice, an outside sender's. A person's prompt and the
    /// daemon's own have none (`source === null`), and Paseo's rules for a
    /// person's queued prompt (`isHumanQueued`, `:267-268`) are theirs.
    pub fn is_agents(&self) -> bool {
        !matches!(self, Sender::Person | Sender::System)
    }
}

/// One prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt<B> {
    pub id: MessageId,
    pub from: Sender,
    pub body: B,
    /// An explicit session mode (`sessionMode`).
    pub mode: Option<String>,
    /// Whether delivering it unarchives the agent (a notice's does not).
    pub unarchive: bool,
    /// It travels alone (`travelsAlone`, `:329-331`): a person's command,
    /// which the provider reads from the raw start of the prompt
    /// ([`is_command`]). It shares no batch, and a person's command does
    /// not reopen what a Stop holds (`:1409`).
    pub alone: bool,
    /// The provider the chat moves to before this prompt runs, on it
    /// (`providerSwitch`). Such a prompt travels alone too (`:329-331`).
    pub switch: Option<Box<Switch>>,
}

/// A provider switch a prompt carries (Paseo's `QueuedProviderSwitch`,
/// `messages.ts:1476-1482` at v0.19.1): the target's settings are the
/// request's own, none inherited from the provider it leaves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Switch {
    pub provider: String,
    pub model: Option<String>,
    pub mode_id: Option<String>,
    pub thinking_option_id: Option<String>,
    pub provider_options: Option<serde_json::Value>,
    /// The settings its request sent as `null`, which the queue keeps so
    /// (Codex's M7 review 27).
    pub nulls: Vec<String>,
}

/// The largest `seq` a saved queue entry may have: JavaScript's largest safe
/// integer, past which Paseo numbers nothing.
const MAX_SAVED_SEQ: u64 = (1 << 53) - 1;

/// A switch's settings, by their names on the wire.
const SWITCH_SETTINGS: [&str; 4] = ["model", "modeId", "thinkingOptionId", "providerOptions"];

impl Switch {
    /// As the queue and its file have it: a setting sent as `null` stays.
    pub fn to_json(&self) -> serde_json::Value {
        let mut switch = serde_json::json!({"provider": self.provider});
        for key in &self.nulls {
            switch[key.as_str()] = serde_json::Value::Null;
        }
        let fields = [
            ("model", &self.model),
            ("modeId", &self.mode_id),
            ("thinkingOptionId", &self.thinking_option_id),
        ];
        for (key, value) in fields {
            if let Some(value) = value {
                switch[key] = value.clone().into();
            }
        }
        if let Some(options) = &self.provider_options {
            switch["providerOptions"] = options.clone();
        }
        switch
    }

    /// What a retry of its request is told apart by: every setting, `null`
    /// when not sent (Paseo's switch request, `session.ts:9961-9970`).
    pub fn request_json(&self) -> serde_json::Value {
        let mut switch = self.to_json();
        for key in SWITCH_SETTINGS {
            if switch.get(key).is_none() {
                switch[key] = serde_json::Value::Null;
            }
        }
        switch
    }

    /// Read back from [`to_json`](Self::to_json); none without a provider.
    pub fn from_json(value: &serde_json::Value) -> Option<Switch> {
        let text = |key: &str| value[key].as_str().map(str::to_string);
        let nulls = (SWITCH_SETTINGS.iter())
            .filter(|key| value.get(**key).is_some_and(serde_json::Value::is_null))
            .map(|key| key.to_string())
            .collect();
        Some(Switch {
            provider: text("provider").filter(|p| !p.is_empty())?,
            model: text("model"),
            mode_id: text("modeId"),
            thinking_option_id: text("thinkingOptionId"),
            provider_options: Some(value["providerOptions"].clone()).filter(|o| o.is_object()),
            nulls,
        })
    }
}

/// A steer or an interrupt that has not been released yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Urgency {
    Steer,
    Interrupt,
}

impl Urgency {
    /// A queued prompt has none (`enqueueMessage`, `:1283`).
    pub fn of(behavior: Behavior) -> Option<Urgency> {
        match behavior {
            Behavior::Queue => None,
            Behavior::Steer => Some(Urgency::Steer),
            Behavior::Interrupt => Some(Urgency::Interrupt),
        }
    }
}

/// Where a prompt in the inbox stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptState {
    Queued {
        urgency: Option<Urgency>,
        held: bool,
    },
    /// In the batch the provider is being handed, not admitted yet (the
    /// store's `dispatching`, `store.ts:7`).
    Dispatching { step: u64 },
    /// The provider admitted its batch (`state: "claimed"`).
    Claimed { step: u64 },
}

/// The inbox's phase (`:103-106`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The quiet window is open.
    Collecting,
    /// The window closed: released as soon as the agent is idle.
    Waiting,
    /// A Stop, or a failed dispatch, held it: released with the agent's
    /// next prompt, or when a prompt in it is promoted.
    Held,
}

/// What the inbox needs to know about the agent.
///
/// The design's `Facts` also has `pending_permission` and the run's phase;
/// the inbox reads neither (a permission checkpoint is the waits'). Its
/// `busy` is "a run exists, or a batch is claimed" (§1.6): the claim is the
/// inbox's own, so only the run comes in (Paseo's `isRunning`, which counts
/// admitted starts, `:183-184`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// The agent's running (or starting) turn.
    pub run: Option<TurnKey>,
    /// The agent's provider can take a message into a running turn
    /// (`canSteer`, `:185-186`).
    pub can_steer: bool,
    /// Queued prompts bound to a turn the CLI has not said it started: they
    /// count against [`QUEUE_CAP`] still.
    pub starting: usize,
}

/// What a batch asks of the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchKind {
    /// Start a turn. A batch released after a turn's end (`idleOnly`) is
    /// answered [`Dispatch::Busy`] if a run got there first; a steer that
    /// found nothing running starts one too.
    Idle,
    /// Join the running turn, if it is still `expected`. Where the turn
    /// will not take it, `replace` says whether the batch replaces that
    /// turn (a person's steer, or a promoted one: `replaceRunning`, `:554`)
    /// or is answered [`Dispatch::Busy`] and waits for the turn's end
    /// (`allowReplace: false`, `:742`).
    Steer { expected: TurnKey, replace: bool },
    /// Replace the running turn, or start one when nothing runs
    /// (`activeTurnBehavior: "interrupt"`).
    Replace,
}

/// Prompts the cell is to hand to the provider as one prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    pub step: u64,
    /// In admission order: a prefix of the inbox, or a person's prompt.
    pub prompts: Vec<MessageId>,
    /// The prompt the batch is for: the last of a queue batch, or the
    /// person's. A replacement is `Replace { by: lead }`.
    pub lead: MessageId,
    /// The batch's explicit mode (`:556`); one group has at most one.
    pub mode: Option<String>,
    /// Any of them unarchives (`:559`). Not in the design's `Batch`;
    /// Paseo's request carries it.
    pub unarchive: bool,
    pub kind: BatchKind,
    /// A person's direct prompt (`sendDirect`), not queued prompts: it is
    /// not given back if a Stop cancels the turn it starts.
    pub direct: bool,
    /// The provider switch its first prompt carries (`:557`): such a batch
    /// is that prompt alone.
    pub switch: Option<Switch>,
}

/// What became of a [`Batch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// It entered the running turn.
    Joined(TurnKey),
    /// It started a turn.
    Started(TurnKey),
    /// It replaced `old` with `new`.
    Replaced { old: TurnKey, new: TurnKey },
    /// A run appeared first, or a steer the running turn would not take
    /// may not replace it (`AgentTurnBusyError`).
    Busy,
    /// The turn a steer expected ended, or another took its place, once the
    /// steer had gone to the CLI (`AgentTurnChangedError`).
    TurnChanged,
    /// Not sent, and not to be: the agent is archived and the batch does
    /// not unarchive it (a notice). Paseo answers such a prompt as if it
    /// were delivered and drops it (`agent-prompt.ts:525-528`); Burrow ends
    /// it, saying why.
    Skipped,
    /// Nothing was sent: the batch was planned for a turn that is no longer
    /// the agent's. Burrow's own: it plans a batch when the batch is
    /// released, where Paseo's dispatch looks at the agent only as it
    /// sends, so the batch is planned again for what runs now.
    Stale,
    /// The provider did not take it because of a Stop, or [`Inbox::confirm`]
    /// said no.
    Stopped,
    /// It failed for any other reason: a passing one, as Paseo reads every
    /// other error (`:752-758`).
    Failed(String),
}

/// How prompts were bound to a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    Started,
    Steered,
    Replaced,
}

/// How a prompt left the inbox without a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    Rejected {
        error: String,
    },
    Withdrawn,
    Undelivered {
        reason: String,
    },
    /// Its agent was archived or deleted.
    Cleared(Closure),
}

/// What who waits on a prompt is told when its agent's queue was cleared.
pub fn cleared(closure: Closure) -> &'static str {
    match closure {
        Closure::Archived => ARCHIVED,
        Closure::Deleted => DELETED,
    }
}

/// Something the cell tells the inbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input<B> {
    /// Time passed: a timer may be due.
    Tick,
    /// The agent's turn ended (Paseo's settled-turn `subscribe`,
    /// `:1225-1228`).
    TurnSettled,
    /// Someone stopped the agent (`onStop`, `:1229-1232`). Replacements,
    /// retirements and the CLI's own cancels are not Stops.
    Stop,
    /// A prompt that does not wait its turn: a person's steer or interrupt
    /// (a person's queued prompt is admitted like any other; `sendDirect`,
    /// `:1352-1422`). It runs alone, in its place in line; what is queued
    /// stays where it is and goes after its turn. Unless it is a command,
    /// once the provider has it, it reopens what a Stop held.
    Person { prompt: Prompt<B>, urgency: Urgency },
    /// The answer for the batch sent as `step`.
    Dispatched { step: u64, result: Dispatch },
    /// Its sender takes a queued prompt back (`withdrawPending`,
    /// `:1477-1488`, by id).
    Withdraw(MessageId),
    /// A prompt just admitted could not be saved: it is taken back unless
    /// the provider has it already. A batch that has it and is not yet
    /// handed to the provider is void (Paseo's `enqueueMessage` fails the
    /// message when its store write fails, `:1082-1108`).
    Retract(MessageId),
    /// The agent is being deleted: what waits is rejected.
    AgentDeleted,
    /// The agent was archived: what is queued is rejected (`clearRecipient`,
    /// `:1468-1476`); what a batch has claimed goes on to its turn.
    Archived,
    /// The daemon is stopping: nothing more is sent or admitted, and what
    /// waits stays, to be saved and restored at the next start (`close`,
    /// `:1543-1555`). A person's prompt still in line is kept as a queued
    /// one, with its urgency, at the end.
    Shutdown,
}

/// A prompt waiting in the inbox, as the cell saves it.
#[derive(Clone, Copy, Debug)]
pub struct Waiting<'a, B> {
    pub prompt: &'a Prompt<B>,
    /// Admission order.
    pub seq: u64,
    pub urgency: Option<Urgency>,
    pub held: bool,
    pub promoted: bool,
    /// A batch has it: the provider may have received it.
    pub dispatching: bool,
}

/// A prompt saved before the daemon stopped, handed back at start.
#[derive(Clone, Debug)]
pub struct Saved<B> {
    pub prompt: Prompt<B>,
    pub seq: u64,
    pub urgency: Option<Urgency>,
    pub held: bool,
    pub promoted: bool,
}

/// Something the cell is to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect<B> {
    /// Hand this batch to the provider, then call [`Inbox::confirm`] at the
    /// provider's admission and answer with [`Input::Dispatched`].
    Send(Batch),
    /// Tick no later than this.
    WakeAt(Instant),
    /// These prompts are in `turn` now, and leave the inbox.
    Bound {
        prompts: Vec<Prompt<B>>,
        turn: TurnKey,
        how: How,
    },
    /// This prompt left the inbox without a turn.
    Ended { prompt: Prompt<B>, end: End },
    /// A batch failed for a passing reason: its prompts are back in place,
    /// and the inbox is held until the agent's next prompt (`:752-758`).
    Held { error: String },
}

/// What admission tells the cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admission {
    /// Prompts ahead of it in the inbox.
    pub ahead: usize,
}

/// Why a prompt was not admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// [`QUEUE_CAP`] prompts wait already.
    Full,
    /// A prompt with that id is here already.
    Duplicate,
    /// The agent is being deleted or the daemon is stopping.
    Closed,
}

/// A refused prompt, given back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused<B> {
    pub prompt: Box<Prompt<B>>,
    pub why: Refusal,
}

/// What [`Inbox::promote`] did (Paseo's answers, `:233-237`), as
/// `agent.queue.promote` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Promotion {
    Promoted,
    NotFound,
    AlreadyDispatching,
}

/// Whether a person's text is a command the provider reads from the raw
/// start of the prompt: a slash and a name with no second slash in it, so
/// `/tmp/build.log` is plain text (`isCommand`, `:284-289`).
pub fn is_command(text: &str) -> bool {
    let Some(rest) = text.trim().strip_prefix('/') else {
        return false;
    };
    let name = rest.split(char::is_whitespace).next().unwrap_or("");
    !name.is_empty() && !name.contains('/')
}

#[derive(Clone, Debug)]
struct Entry<B> {
    prompt: Prompt<B>,
    /// Admission order (the store's `seq`).
    seq: u64,
    urgency: Option<Urgency>,
    held: bool,
    /// Released by [`Inbox::promote`] (Send now): it may replace a turn
    /// that cannot be steered, and sweeps a person's queued prompts along
    /// (`promoted`, `:75-76`).
    promoted: bool,
    claimed: Option<u64>,
}

impl<B> Entry<B> {
    fn queued(&self) -> bool {
        self.claimed.is_none()
    }

    /// A steer or an interrupt not released yet (`isUrgent`, `:266`).
    fn urgent(&self) -> bool {
        self.queued() && self.urgency.is_some()
    }

    /// A person's queued prompt (`isHumanQueued`, `:267-268`).
    fn human_queued(&self) -> bool {
        !self.prompt.from.is_agents() && self.urgency.is_none()
    }

    /// An urgent prompt a person sent or released (`isDirectUrgent`,
    /// `:269-270`): it may replace the turn, and sweeps a person's queued
    /// prompts along.
    fn direct_urgent(&self) -> bool {
        self.urgent() && (self.promoted || !self.prompt.from.is_agents())
    }

    /// Whether a running turn should be looked at for it now
    /// (`hasSteerableUrgent`, `:958-961`).
    fn goes_into_a_run(&self, can_steer: bool) -> bool {
        self.urgent()
            && (self.urgency == Some(Urgency::Interrupt) || self.direct_urgent() || can_steer)
    }
}

/// An operation waiting its turn in line.
#[derive(Clone, Debug)]
enum Op<B> {
    /// A queue step: what was admitted before it, and the Stops it has seen
    /// (`lineUp`). A polling step (`nudge`, `:941-947`) clears `advancing`
    /// when it starts, if the inbox it was lined up for is still the one.
    Step {
        ahead: Vec<MessageId>,
        seen_stops: u64,
        nudge: Option<u64>,
    },
    /// A person's prompt, and the Stops seen when it was sent (`stopped`,
    /// `:1371-1372`).
    Person {
        prompt: Prompt<B>,
        urgency: Urgency,
        seen_stops: u64,
    },
}

/// How a queue batch goes (`deliver`'s options, `:766-770`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Plan {
    /// Into an idle agent only: it waited for the turn's end, and never
    /// steers (`:552`).
    idle_only: bool,
    /// What releasing it asked for (`activeTurnBehavior`); an idle batch
    /// takes its prompts' own (`requestFor`, `:538-540`).
    behavior: Option<Urgency>,
    /// It may replace a turn that will not take it (`allowReplace`).
    replace: bool,
}

/// The batch the provider has.
#[derive(Clone, Debug)]
struct Flight<B> {
    step: u64,
    prompts: Vec<MessageId>,
    /// The provider admitted it ([`Inbox::confirm`]): the agent is busy.
    confirmed: bool,
    /// Prompts were given back ahead of it before the provider admitted it:
    /// it is not sent, and is planned again with them.
    void: bool,
    kind: BatchKind,
    what: Flying<B>,
}

#[derive(Clone, Debug)]
enum Flying<B> {
    /// A queue step's batch, `deliver`'s loop (`:762-800`): `batch` is what
    /// it was asked to send, refiltered when it goes again.
    Queue {
        batch: Vec<MessageId>,
        plan: Plan,
        seen_stops: u64,
    },
    /// A person's prompt, alone.
    Person {
        prompt: Prompt<B>,
        urgency: Urgency,
        seen_stops: u64,
    },
}

/// One agent's inbox.
#[derive(Clone, Debug)]
pub struct Inbox<B> {
    timing: Timing,
    /// Admission order. A prompt stays, in its place, until the provider
    /// admits the prompt that carries it (`:98-102`).
    entries: Vec<Entry<B>>,
    phase: Phase,
    /// The quiet window while collecting, the busy retry while waiting
    /// (`cancelTimer`).
    timer: Option<Instant>,
    /// The cap on the quiet window (`cancelCap`).
    cap: Option<Instant>,
    /// A polling step is in line already.
    advancing: bool,
    /// Which inbox this is. Paseo drops an inbox once it is empty and makes
    /// a new one at the next admission (`retire`, `:568-572`); steps lined
    /// up for the old one only touch the old one.
    epoch: u64,
    /// Stops seen. A step reserved before a Stop is void (`:114-115`).
    /// Never reset: an empty inbox holds nothing a stale step could send.
    stops: u64,
    line: VecDeque<Op<B>>,
    flight: Option<Flight<B>>,
    steps: u64,
    /// The next entry's `seq`.
    next_seq: u64,
    /// The `seq` of each prompt bound to a turn since the last turn ended,
    /// so one handed back from a canceled start ([`Inbox::restore`]) takes
    /// its place again: in Paseo it never left the queue, and clients order
    /// the queue by `seq` (`AgentQueueCollection`'s `compare`).
    bound_seqs: HashMap<MessageId, u64>,
    closed: Option<End>,
    /// The daemon is stopping ([`Input::Shutdown`]).
    stopping: bool,
}

impl<B> Inbox<B> {
    pub fn new(timing: Timing) -> Self {
        Inbox {
            timing,
            entries: Vec::new(),
            phase: Phase::Waiting,
            timer: None,
            cap: None,
            advancing: false,
            epoch: 0,
            stops: 0,
            line: VecDeque::new(),
            flight: None,
            steps: 0,
            next_seq: 1,
            bound_seqs: HashMap::new(),
            closed: None,
            stopping: false,
        }
    }

    /// A new entry, with the next `seq`.
    fn entry_for(&mut self, prompt: Prompt<B>, urgency: Option<Urgency>, held: bool) -> Entry<B> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        Entry {
            prompt,
            seq,
            urgency,
            held,
            promoted: false,
            claimed: None,
        }
    }

    /// Admit a prompt (`admit`, `:979-1015`). Another agent's queued
    /// prompt, or a notice that is not an interrupt, opens or extends the
    /// quiet window; a person's queued prompt skips it; any other steer or
    /// interrupt closes it and reserves its own step, which takes what was
    /// admitted before it along.
    pub fn admit(
        &mut self,
        prompt: Prompt<B>,
        behavior: Behavior,
        facts: &Facts,
        now: Instant,
    ) -> Result<(Admission, Vec<Effect<B>>), Refused<B>> {
        let why = if self.closed.is_some() || self.stopping {
            Some(Refusal::Closed)
        } else if self.holds(&prompt.id) {
            Some(Refusal::Duplicate)
        } else if self.entries.len() + facts.starting >= QUEUE_CAP {
            // Queued and dispatching messages count until the provider has
            // started their turn (`store.enqueue`'s depth, `:1099-1100`; they
            // leave the store only once dispatch resolves, `:632-647`). A
            // person's direct prompts never enter the store, and do not.
            Some(Refusal::Full)
        } else {
            None
        };
        if let Some(why) = why {
            let prompt = Box::new(prompt);
            return Err(Refused { prompt, why });
        }
        let mut fx = Vec::new();
        let ahead = self.entries.len();
        let urgency = Urgency::of(behavior);
        // A notice's steer waits out the quiet window, so notices that come
        // together are one steer (`:988-990`).
        let batches =
            matches!(prompt.from, Sender::Notice { .. }) && urgency != Some(Urgency::Interrupt);
        let agents = prompt.from.is_agents();
        let entry = self.entry_for(prompt, urgency, false);
        self.entries.push(entry);
        self.timer = None;
        if urgency.is_some() && !batches {
            // It does not wait: it closes the window and reserves its place
            // now, so a prompt admitted after it cannot take it away.
            self.cap = None;
            self.phase = Phase::Waiting;
            self.line_up(None);
        } else if !agents {
            // It starts a turn now if the agent is idle, or waits for the
            // running turn's end (`:998-1005`).
            self.cap = None;
            self.phase = Phase::Waiting;
            self.attempt(facts, now, &mut fx);
        } else {
            self.open_window(now, &mut fx);
        }
        self.drive(facts, now, &mut fx);
        Ok((Admission { ahead }, fx))
    }

    pub fn on(&mut self, input: Input<B>, facts: &Facts, now: Instant) -> Vec<Effect<B>> {
        let mut fx = Vec::new();
        match input {
            Input::Tick => {
                if self.due(now) {
                    self.attempt(facts, now, &mut fx);
                }
            }
            Input::TurnSettled => {
                // What the ended turn could hand back, it has.
                self.bound_seqs.clear();
                if self.phase == Phase::Waiting && !self.busy(facts) {
                    self.attempt(facts, now, &mut fx);
                }
            }
            Input::Stop => self.hold(),
            Input::Person { prompt, urgency } => match &self.closed {
                Some(end) => fx.push(Effect::Ended {
                    prompt,
                    end: end.clone(),
                }),
                // Kept, to go after the next start.
                None if self.stopping => {
                    let entry = self.entry_for(prompt, Some(urgency), false);
                    self.entries.push(entry);
                }
                // A provider switch with prompts queued before it for the
                // provider it leaves waits behind them (`:1375-1388`).
                None if self.queued_before_switch(&prompt) => {
                    self.enqueue_switch(prompt, urgency, facts, &mut fx)
                }
                // Its place in line is decided now; what is queued stays.
                None => self.line.push_back(Op::Person {
                    prompt,
                    urgency,
                    seen_stops: self.stops,
                }),
            },
            Input::Dispatched { step, result } => {
                self.dispatched(step, result, facts, now, &mut fx)
            }
            Input::Withdraw(id) => {
                self.withdraw(&id, &mut fx);
            }
            Input::Retract(id) => {
                let unsent = self.entry(&id).is_some_and(|entry| entry.claimed.is_none());
                if unsent {
                    if let Some(flight) = self.flight.as_mut()
                        && flight.prompts.contains(&id)
                        && !flight.confirmed
                    {
                        flight.void = true;
                    }
                    if let Some(prompt) = self.take(&id) {
                        let error = "The message could not be saved".to_string();
                        fx.push(Effect::Ended {
                            prompt,
                            end: End::Rejected { error },
                        });
                    }
                    if !self.entries.is_empty() && self.entries.iter().all(|entry| entry.held) {
                        self.hold();
                    }
                }
            }
            Input::AgentDeleted => self.close(End::Cleared(Closure::Deleted), &mut fx),
            Input::Archived => {
                let queued: Vec<MessageId> = (self.entries.iter())
                    .filter(|entry| entry.queued())
                    .map(|entry| entry.prompt.id.clone())
                    .collect();
                self.end(&queued, &End::Cleared(Closure::Archived), &mut fx);
            }
            Input::Shutdown => self.shut_down(),
        }
        self.drive(facts, now, &mut fx);
        fx
    }

    /// Nothing more is sent; what waits stays, a person's prompts in line
    /// with it (see [`Input::Shutdown`]).
    fn shut_down(&mut self) {
        self.stopping = true;
        self.timer = None;
        self.cap = None;
        self.advancing = false;
        for op in std::mem::take(&mut self.line) {
            if let Op::Person {
                prompt, urgency, ..
            } = op
            {
                let entry = self.entry_for(prompt, Some(urgency), false);
                self.entries.push(entry);
            }
        }
    }

    /// The prompts waiting in the inbox, in order, as the cell saves them:
    /// the people's prompts in line are not among them (they are kept at
    /// [`Input::Shutdown`]).
    pub fn waiting(&self) -> impl Iterator<Item = Waiting<'_, B>> {
        self.entries.iter().map(|entry| Waiting {
            prompt: &entry.prompt,
            seq: entry.seq,
            urgency: entry.urgency,
            held: entry.held,
            promoted: entry.promoted,
            dispatching: self.dispatching(&entry.prompt.id),
        })
    }

    /// Puts back, after anything admitted already, what was saved before the
    /// daemon stopped (`restore` and `releaseRestored`, `:1186-1223`). It
    /// is held if all of it was; else an urgent prompt reserves its step,
    /// and otherwise it goes once the agent is idle. A prompt the inbox has
    /// already is passed over.
    pub fn restore_saved(
        &mut self,
        saved: Vec<Saved<B>>,
        facts: &Facts,
        now: Instant,
    ) -> Vec<Effect<B>> {
        let mut fx = Vec::new();
        // A seq no Paseo queue numbers (past JavaScript's safe integers) is
        // a damaged entry: refused, so numbering after it never overflows
        // (Codex's M7b review 25, Gemini's 10).
        let numbered = |saved: &Saved<B>| {
            let ok = saved.seq <= MAX_SAVED_SEQ;
            if !ok {
                tracing::warn!(id = %saved.prompt.id, seq = saved.seq, "a saved queue entry's seq is out of range; it is dropped");
            }
            ok
        };
        let saved: Vec<Saved<B>> = saved
            .into_iter()
            .filter(numbered)
            .filter(|saved| !self.holds(&saved.prompt.id))
            .collect();
        if saved.is_empty() || self.closed.is_some() || self.stopping {
            return fx;
        }
        let all_held = saved.iter().all(|saved| saved.held) && self.entries.is_empty();
        for saved in saved {
            // A saved seq is whatever the file says: the largest does not
            // overflow.
            self.next_seq = self.next_seq.max(saved.seq.saturating_add(1));
            self.entries.push(Entry {
                prompt: saved.prompt,
                seq: saved.seq,
                urgency: saved.urgency,
                held: saved.held,
                promoted: saved.promoted,
                claimed: None,
            });
        }
        if all_held {
            self.phase = Phase::Held;
            self.timer = None;
            self.cap = None;
        } else if self.entries.iter().any(Entry::urgent) {
            self.phase = Phase::Waiting;
            self.line_up(None);
        } else {
            self.phase = Phase::Waiting;
            self.attempt(facts, now, &mut fx);
        }
        self.drive(facts, now, &mut fx);
        fx
    }

    /// Releases the prompt `id` now, with `urgency`, and everything queued
    /// before it (Send now; `promote`, `:1445-1467`, with the store's
    /// `promote`, which promotes the queued prefix and leaves what is being
    /// dispatched alone). A held inbox is reopened by it.
    pub fn promote(
        &mut self,
        id: &str,
        urgency: Urgency,
        facts: &Facts,
        now: Instant,
    ) -> (Promotion, Vec<Effect<B>>) {
        let mut fx = Vec::new();
        let Some(at) = self.index(id).filter(|_| self.closed.is_none()) else {
            return (Promotion::NotFound, fx);
        };
        if self.dispatching(id) {
            return (Promotion::AlreadyDispatching, fx);
        }
        let skip: Vec<bool> = (self.entries[..=at].iter())
            .map(|entry| self.dispatching(&entry.prompt.id))
            .collect();
        for (entry, skip) in self.entries[..=at].iter_mut().zip(skip) {
            if !skip {
                entry.urgency = Some(urgency);
                entry.held = false;
                entry.promoted = true;
            }
        }
        self.timer = None;
        self.cap = None;
        self.phase = Phase::Waiting;
        self.line_up(None);
        self.drive(facts, now, &mut fx);
        (Promotion::Promoted, fx)
    }

    /// The provider is admitting the batch sent as `step` (Paseo's
    /// `admit()`, `:544-548`): true, and its prompts are claimed, unless one
    /// was withdrawn or a Stop came since its step was reserved. On false
    /// the cell does not send it and answers [`Dispatch::Stopped`].
    ///
    /// The design has a batch claimed when it is sent; Paseo claims it here,
    /// so a prompt can still be withdrawn while its batch is being prepared,
    /// and the code decides. A person's prompt is always admitted.
    ///
    /// Asked again for a batch it said yes to (a person's steer the CLI
    /// refused, which then replaces its turn: Paseo admits once, before the
    /// steer, and has no second look), it says whether a Stop came since.
    pub fn confirm(&mut self, step: u64) -> bool {
        let Some(flight) = self.flight.as_ref().filter(|flight| flight.step == step) else {
            return false;
        };
        if let Flying::Queue { seen_stops, .. } = &flight.what {
            let stands = flight.prompts.iter().all(|id| self.free_for(id, step));
            if self.stops != *seen_stops || !stands || flight.void {
                return false;
            }
            let prompts = flight.prompts.clone();
            for id in &prompts {
                if let Some(i) = self.index(id) {
                    self.entries[i].claimed = Some(step);
                }
            }
        }
        if let Some(flight) = self.flight.as_mut() {
            flight.confirmed = true;
        }
        true
    }

    /// Whether [`confirm`](Self::confirm) would say yes to the batch sent as
    /// `step`, without claiming it: so the cell need not open a CLI session
    /// for a batch a Stop or a withdrawal has already voided.
    pub fn stands(&self, step: u64) -> bool {
        let Some(flight) = self.flight.as_ref().filter(|flight| flight.step == step) else {
            return false;
        };
        match &flight.what {
            Flying::Queue { seen_stops, .. } => {
                self.stops == *seen_stops
                    && !flight.void
                    && flight.prompts.iter().all(|id| self.free_for(id, step))
            }
            Flying::Person { .. } => true,
        }
    }

    /// Puts back, held and ahead of everything, prompts whose turn a Stop
    /// canceled before the CLI said it had started: the provider refused
    /// the prompt that carried them, so they wait for the agent's next
    /// prompt like anything else a Stop held (`delivery.test.ts:1988`; in
    /// Paseo they never left the inbox, here the cell hands them back).
    pub fn restore(
        &mut self,
        prompts: Vec<Prompt<B>>,
        facts: &Facts,
        now: Instant,
    ) -> Vec<Effect<B>> {
        let mut fx = Vec::new();
        if let Some(end) = self.closed.clone() {
            fx.extend(prompts.into_iter().map(|prompt| Effect::Ended {
                prompt,
                end: end.clone(),
            }));
            return fx;
        }
        let (mut back, mut front) = (0, 0);
        for prompt in prompts {
            if self.holds(&prompt.id) {
                continue;
            }
            back += 1;
            // Back in its place, by the `seq` it had: ahead of what was
            // admitted after it. One the inbox did not number goes first.
            let Some(seq) = self.bound_seqs.remove(&prompt.id) else {
                let entry = self.entry_for(prompt, None, true);
                self.entries.insert(front, entry);
                front += 1;
                continue;
            };
            let at = (self.entries.iter())
                .position(|other| other.seq > seq)
                .unwrap_or(self.entries.len());
            let entry = Entry {
                prompt,
                seq,
                urgency: None,
                held: true,
                promoted: false,
                claimed: None,
            };
            self.entries.insert(at, entry);
        }
        if back == 0 {
            return fx;
        }
        // A queue batch planned without them, which the provider has not
        // taken yet, must not go ahead of them: in Paseo they never left
        // the inbox, and the operation that dispatched them held the line
        // until their turn was refused (`run`, `:687-699`). It is planned
        // again, with them first.
        if let Some(flight) = self.flight.as_mut()
            && matches!(flight.what, Flying::Queue { .. })
            && !flight.confirmed
        {
            flight.void = true;
        }
        if self.entries.iter().all(|entry| entry.held) {
            // Nothing came since the Stop: they wait for a prompt.
            self.phase = Phase::Held;
            self.timer = None;
            self.cap = None;
        } else if self.phase == Phase::Waiting {
            // Something did, and its window has closed: they go with it.
            self.attempt(facts, now, &mut fx);
        }
        self.drive(facts, now, &mut fx);
        fx
    }

    /// Prompts that will go without a new prompt: false when held
    /// (`hasPending`, `:1501-1504`), so idle release and agent-wide waits
    /// do not wait for them.
    pub fn has_pending(&self) -> bool {
        !self.entries.is_empty() && self.phase != Phase::Held
    }

    /// [`has_pending`](Self::has_pending), finish notices left out
    /// (`hasPending` with `includeNotifications: false`, #11969).
    pub fn has_pending_work(&self) -> bool {
        let notice = |entry: &Entry<B>| matches!(entry.prompt.from, Sender::Notice { .. });
        self.phase != Phase::Held && !self.entries.iter().all(notice)
    }

    /// The phase: a held one is the synced queue's `held`.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Prompts in the inbox, claimed ones included.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn state(&self, id: &str) -> Option<PromptState> {
        self.entry(id).map(|entry| match entry.claimed {
            Some(step) => PromptState::Claimed { step },
            None => match self.sending(id) {
                Some(step) => PromptState::Dispatching { step },
                None => PromptState::Queued {
                    urgency: entry.urgency,
                    held: entry.held,
                },
            },
        })
    }

    /// A prompt the inbox holds: queued, claimed, or a person's in line.
    pub fn get(&self, id: &str) -> Option<&Prompt<B>> {
        self.entry(id)
            .map(|entry| &entry.prompt)
            .or_else(|| self.people().find(|prompt| prompt.id == id))
    }

    /// Every prompt the inbox holds: the inbox in admission order, then
    /// people's prompts in line. For listing an inbox (`agent.queue.sync`,
    /// milestone M4).
    #[allow(dead_code)]
    pub fn ids(&self) -> Vec<&str> {
        let queued = self.entries.iter().map(|entry| entry.prompt.id.as_str());
        queued
            .chain(self.people().map(|prompt| prompt.id.as_str()))
            .collect()
    }

    /// The people's prompts in line, or being sent: not in the inbox.
    pub fn people_ids(&self) -> Vec<MessageId> {
        self.people().map(|prompt| prompt.id.clone()).collect()
    }

    /// The step of the batch the provider has.
    pub fn in_flight(&self) -> Option<u64> {
        self.flight.as_ref().map(|flight| flight.step)
    }

    /// When the next timer is due.
    pub fn next_wake(&self) -> Option<Instant> {
        if self.phase == Phase::Held || self.stopping {
            return None;
        }
        self.timer.into_iter().chain(self.cap).min()
    }

    // ---- the machine ----

    fn index(&self, id: &str) -> Option<usize> {
        self.entries.iter().position(|entry| entry.prompt.id == id)
    }

    fn entry(&self, id: &str) -> Option<&Entry<B>> {
        self.entries.iter().find(|entry| entry.prompt.id == id)
    }

    fn queued(&self, id: &str) -> bool {
        self.entry(id).is_some_and(Entry::queued)
    }

    fn urgent(&self, id: &str) -> bool {
        self.entry(id).is_some_and(Entry::urgent)
    }

    /// The step of the queue batch in flight that carries the prompt.
    fn sending(&self, id: &str) -> Option<u64> {
        let flight = self.flight.as_ref()?;
        let queue = matches!(flight.what, Flying::Queue { .. });
        (queue && flight.prompts.iter().any(|p| p == id)).then_some(flight.step)
    }

    /// Whether a batch has the prompt: claimed, or being handed over (the
    /// store's `dispatching`).
    fn dispatching(&self, id: &str) -> bool {
        !self.queued(id) || self.sending(id).is_some()
    }

    /// Whether the prompt is in the inbox for the step `step` to take:
    /// queued, or claimed by that step already.
    fn free_for(&self, id: &str, step: u64) -> bool {
        self.entry(id)
            .is_some_and(|entry| entry.claimed.is_none_or(|by| by == step))
    }

    fn people(&self) -> impl Iterator<Item = &Prompt<B>> {
        let waiting = self.line.iter().filter_map(|op| match op {
            Op::Person { prompt, .. } => Some(prompt),
            Op::Step { .. } => None,
        });
        let flying = self.flight.iter().filter_map(|flight| match &flight.what {
            Flying::Person { prompt, .. } => Some(prompt),
            Flying::Queue { .. } => None,
        });
        flying.chain(waiting)
    }

    fn holds(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    fn all_ids(&self) -> Vec<MessageId> {
        self.entries
            .iter()
            .map(|entry| entry.prompt.id.clone())
            .collect()
    }

    /// The agent is busy: a run, or a batch the provider admitted.
    fn busy(&self, facts: &Facts) -> bool {
        facts.run.is_some() || self.flight.as_ref().is_some_and(|flight| flight.confirmed)
    }

    fn due(&self, now: Instant) -> bool {
        let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        self.phase != Phase::Held && (due(self.timer) || due(self.cap))
    }

    /// Another agent's queued prompt, or a notice: the quiet window opens,
    /// or is extended (`:1006-1014`).
    fn open_window(&mut self, now: Instant, fx: &mut Vec<Effect<B>>) {
        let quiet_until = now + self.timing.quiet;
        self.timer = Some(quiet_until);
        fx.push(Effect::WakeAt(quiet_until));
        let person_waits = self.phase == Phase::Waiting
            && (self.entries.iter()).any(|entry| entry.queued() && !entry.prompt.from.is_agents());
        if self.phase == Phase::Collecting || (person_waits && self.cap.is_some()) {
            return;
        }
        // With a person's prompt waiting, the inbox stays `Waiting`, so the
        // turn's end releases it at once; the cap still bounds the window.
        if !person_waits {
            self.phase = Phase::Collecting;
        }
        let cap_until = now + self.timing.cap;
        self.cap = Some(cap_until);
        fx.push(Effect::WakeAt(cap_until));
    }

    /// The quiet window closed, a retry came due, or the agent settled
    /// (`attempt`, `:950-965`).
    fn attempt(&mut self, facts: &Facts, now: Instant, fx: &mut Vec<Effect<B>>) {
        if self.entries.is_empty()
            || self.phase == Phase::Held
            || self.closed.is_some()
            || self.stopping
        {
            return;
        }
        self.timer = None;
        self.cap = None;
        self.phase = Phase::Waiting;
        if self.busy(facts) {
            let at = now + self.timing.retry;
            self.timer = Some(at);
            fx.push(Effect::WakeAt(at));
            // Only an urgent prompt the running turn can take needs a step
            // now; the rest waits for the turn's end.
            let into_run =
                (self.entries.iter()).any(|entry| entry.goes_into_a_run(facts.can_steer));
            if !into_run {
                return;
            }
        }
        if !self.advancing {
            self.advancing = true;
            self.line_up(Some(self.epoch));
        }
    }

    /// After an operation, a waiting inbox keeps looking for the turn to
    /// end (`rest`, `:702-707`).
    fn rest(&mut self, now: Instant, fx: &mut Vec<Effect<B>>) {
        if self.entries.is_empty()
            || self.advancing
            || self.phase != Phase::Waiting
            || self.closed.is_some()
            || self.stopping
        {
            return;
        }
        let at = now + self.timing.retry;
        self.timer = Some(at);
        fx.push(Effect::WakeAt(at));
    }

    fn line_up(&mut self, nudge: Option<u64>) {
        self.line.push_back(Op::Step {
            ahead: self.all_ids(),
            seen_stops: self.stops,
            nudge,
        });
    }

    /// The stopped agent stays stopped. What it holds, steers and
    /// interrupts included, waits until a later prompt reopens it or a
    /// prompt in it is promoted (`hold`, `:1127-1138`).
    fn hold(&mut self) {
        // Counted even with nothing here: prompts bound to a turn the Stop
        // cancels before it starts come back held, and a person's prompt
        // sent before the Stop must not reopen them. In Paseo they never
        // left the inbox, so its Stop counted (`:1131`).
        self.stops += 1;
        if self.entries.is_empty() {
            return;
        }
        self.phase = Phase::Held;
        self.timer = None;
        self.cap = None;
        for entry in &mut self.entries {
            entry.urgency = None;
            entry.promoted = false;
            entry.held = true;
        }
    }

    /// A person's prompt sent after a Stop, now with the provider, reopens
    /// what the Stop held, so it goes after that prompt's turn: not when a
    /// Stop came since the prompt was sent (`reopenHeld`, `:1141-1155`).
    ///
    /// Paseo reopens once the prompt's turn has started (`:1410-1416`), so
    /// a turn that fails to start leaves the inbox held. Burrow reopens when
    /// the prompt is bound to its turn, as the CLI is sent it: the cell does
    /// not tell the inbox when the CLI says a turn started. A Stop that
    /// cancels that turn holds the inbox again.
    fn reopen(&mut self, seen_stops: u64, facts: &Facts, now: Instant, fx: &mut Vec<Effect<B>>) {
        if self.closed.is_some() || self.stops != seen_stops {
            return;
        }
        if self.phase != Phase::Held && !self.entries.iter().any(|entry| entry.held) {
            return;
        }
        for entry in &mut self.entries {
            entry.held = false;
        }
        self.phase = Phase::Waiting;
        if !self.busy(facts) {
            self.attempt(facts, now, fx);
        }
    }

    /// Run what waits in line, one operation at a time.
    fn drive(&mut self, facts: &Facts, now: Instant, fx: &mut Vec<Effect<B>>) {
        while self.flight.is_none() && !self.stopping {
            let Some(op) = self.line.pop_front() else {
                break;
            };
            match op {
                Op::Step {
                    ahead,
                    seen_stops,
                    nudge,
                } => {
                    if nudge == Some(self.epoch) {
                        self.advancing = false;
                    }
                    if self.stops == seen_stops {
                        self.advance(&ahead, seen_stops, facts, fx);
                    }
                }
                // Looked at again as it goes (`:1394-1402`).
                Op::Person {
                    prompt, urgency, ..
                } if self.queued_before_switch(&prompt) => {
                    self.enqueue_switch(prompt, urgency, facts, fx)
                }
                Op::Person {
                    prompt,
                    urgency,
                    seen_stops,
                } => self.send_person(prompt, urgency, seen_stops, facts, fx),
            }
            if self.flight.is_none() {
                self.rest(now, fx);
            }
        }
    }

    /// Move the inbox forward: a steer or an interrupt releases what was
    /// admitted before it now; a closed window goes once the turn has
    /// ended, its first group only (`advance`, `:902-925`).
    fn advance(
        &mut self,
        ahead: &[MessageId],
        seen_stops: u64,
        facts: &Facts,
        fx: &mut Vec<Effect<B>>,
    ) {
        if ahead.iter().any(|id| self.urgent(id)) && self.release(ahead, seen_stops, facts, fx) {
            return;
        }
        if self.phase != Phase::Waiting || self.busy(facts) {
            return;
        }
        let queued: Vec<MessageId> = (ahead.iter())
            .filter(|id| self.queued(id))
            .cloned()
            .collect();
        let group = self.first_group(&queued);
        let plan = Plan {
            idle_only: true,
            behavior: None,
            replace: false,
        };
        self.deliver(group, plan, seen_stops, facts, fx);
    }

    /// What the latest steer or interrupt of `ahead` releases: it does not
    /// jump the queue, so what was admitted before it goes first, one group
    /// now and the rest as turns end (`release`, `:849-895`). False when
    /// nothing may go into the running turn.
    fn release(
        &mut self,
        ahead: &[MessageId],
        seen_stops: u64,
        facts: &Facts,
        fx: &mut Vec<Effect<B>>,
    ) -> bool {
        let Some(last) = ahead.iter().rposition(|id| self.urgent(id)) else {
            return false;
        };
        let prefix: Vec<&Entry<B>> = (ahead[..=last].iter())
            .filter_map(|id| self.entry(id))
            .filter(|entry| entry.queued())
            .collect();
        let Some(first) = prefix.first() else {
            return false;
        };
        // Only releasing a provider switch itself replaces the running turn
        // with it (`:859-860`); what is released stops short of a switch
        // queued ahead of the urgent prompts, which it must not overtake
        // (`:861-862`).
        if first.prompt.switch.is_some() && !first.urgent() {
            return false;
        }
        let switches_first = first.prompt.switch.is_some();
        let until_switch = (prefix.iter())
            .position(|entry| entry.prompt.switch.is_some())
            .unwrap_or(prefix.len());
        let segment = match switches_first {
            true => &prefix[..],
            false => &prefix[..until_switch],
        };
        let interrupt = (prefix.iter()).any(|entry| entry.urgency == Some(Urgency::Interrupt));
        let behavior = match interrupt {
            true => Urgency::Interrupt,
            false => Urgency::Steer,
        };
        let sweeps = prefix.iter().any(|entry| entry.direct_urgent());
        let replace = interrupt || sweeps;
        let running = self.busy(facts);
        // While a turn runs, an agent's steer or interrupt leaves a person's
        // queued prompts where they are; once idle, it releases strictly in
        // order, so it never overtakes them (`:868-874`).
        let released: Vec<&Entry<B>> = (segment.iter())
            .filter(|entry| sweeps || !running || !entry.human_queued())
            .copied()
            .collect();
        let Some(head) = released.first() else {
            return false;
        };
        let head_waits = head.human_queued();
        let released: Vec<MessageId> = (released.iter())
            .map(|entry| entry.prompt.id.clone())
            .collect();
        let prefix: Vec<MessageId> = (prefix.iter())
            .map(|entry| entry.prompt.id.clone())
            .collect();
        // A provider that cannot steer keeps an agent's steer queued until
        // the turn's end rather than interrupting it; a person's promotion
        // and an interrupt still replace it (`:878-883`).
        if running && !replace && !facts.can_steer {
            self.clear_urgency(&released);
            return false;
        }
        let now = self.first_group(&released);
        // The rest follows when the turn these start ends (`:884-888`).
        let deferred: Vec<MessageId> = (prefix.iter())
            .filter(|id| self.urgent(id) && !now.contains(id))
            .cloned()
            .collect();
        self.clear_urgency(&deferred);
        let plan = Plan {
            idle_only: !replace && head_waits,
            behavior: Some(behavior),
            replace,
        };
        self.deliver(now, plan, seen_stops, facts, fx);
        true
    }

    /// The first dispatch group of the queued prompts `ids`: up to the
    /// first explicit mode that differs from the group's, or the first
    /// prompt that travels alone (`dispatchGroups`, `:346-377`;
    /// `hasConflictingSessionMode`, `:333-340`: an explicit mode after
    /// prompts without one starts a group of its own).
    fn first_group(&self, ids: &[MessageId]) -> Vec<MessageId> {
        let mut group = Vec::new();
        let mut mode: Option<&str> = None;
        for entry in ids.iter().filter_map(|id| self.entry(id)) {
            if !entry.queued() {
                continue;
            }
            if entry.prompt.alone || entry.prompt.switch.is_some() {
                if group.is_empty() {
                    group.push(entry.prompt.id.clone());
                }
                break;
            }
            let own = entry.prompt.mode.as_deref();
            if !group.is_empty() && own.is_some() && own != mode {
                break;
            }
            group.push(entry.prompt.id.clone());
            mode = mode.or(own);
        }
        group
    }

    /// Prompts lose their urgency: they wait for a turn's end like any
    /// queued prompt (`clearUrgency`, `:709-717`).
    fn clear_urgency(&mut self, ids: &[MessageId]) {
        for id in ids {
            if let Some(i) = self.index(id) {
                self.entries[i].urgency = None;
                self.entries[i].promoted = false;
            }
        }
    }

    /// Send what is still queued of `batch` (`deliver`, `:762-800`; the
    /// request, `requestFor`, `:526-561`).
    fn deliver(
        &mut self,
        batch: Vec<MessageId>,
        plan: Plan,
        seen_stops: u64,
        facts: &Facts,
        fx: &mut Vec<Effect<B>>,
    ) {
        let prompts: Vec<MessageId> = batch.iter().filter(|id| self.queued(id)).cloned().collect();
        let Some(lead) = prompts.last().cloned() else {
            return;
        };
        let entries: Vec<&Entry<B>> = prompts.iter().filter_map(|id| self.entry(id)).collect();
        let interrupt = (entries.iter()).any(|entry| entry.urgency == Some(Urgency::Interrupt));
        let behavior = plan.behavior.unwrap_or(match interrupt {
            true => Urgency::Interrupt,
            false => Urgency::Steer,
        });
        let kind = match (&facts.run, behavior) {
            _ if plan.idle_only => BatchKind::Idle,
            (_, Urgency::Interrupt) => BatchKind::Replace,
            (Some(run), Urgency::Steer) => BatchKind::Steer {
                expected: run.clone(),
                replace: plan.replace,
            },
            (None, Urgency::Steer) => BatchKind::Idle,
        };
        let mode = entries
            .iter()
            .rev()
            .find_map(|entry| entry.prompt.mode.clone());
        let unarchive = entries.iter().any(|entry| entry.prompt.unarchive);
        let switch = (entries.first()).and_then(|entry| entry.prompt.switch.as_deref().cloned());
        let step = self.next_step();
        fx.push(Effect::Send(Batch {
            step,
            prompts: prompts.clone(),
            lead,
            mode,
            unarchive,
            kind: kind.clone(),
            direct: false,
            switch,
        }));
        self.flight = Some(Flight {
            step,
            prompts,
            confirmed: false,
            void: false,
            kind,
            what: Flying::Queue {
                batch,
                plan,
                seen_stops,
            },
        });
    }

    /// Whether `prompt` switches providers while prompts meant for the
    /// provider it leaves are queued: those before the first switch queued
    /// (`queuedBehindCurrentProvider`, `:1375-1380`).
    pub fn queued_before_switch(&self, prompt: &Prompt<B>) -> bool {
        prompt.switch.is_some()
            && (self.entries.iter())
                .take_while(|entry| entry.prompt.switch.is_none())
                .any(Entry::queued)
    }

    /// A provider switch that must not carry what is queued for the
    /// provider it leaves onto the next: queued right after those prompts,
    /// ahead of any switch queued already, with its urgency, so they go
    /// first and it follows their turn (`enqueueDirect`, `:1297-1320`).
    ///
    /// It is a queued prompt now: refused when the queue is full, and
    /// numbered where it stands, taking the `seq` of the switch it goes
    /// ahead of, which with those after it moves on by one as needed
    /// (`store.enqueue` with `insertBeforeId`, `queue-state.ts:129-175`;
    /// Codex's M7 review 23, Gemini's 9).
    fn enqueue_switch(
        &mut self,
        prompt: Prompt<B>,
        urgency: Urgency,
        facts: &Facts,
        fx: &mut Vec<Effect<B>>,
    ) {
        if self.entries.len() + facts.starting >= QUEUE_CAP {
            let error = format!("The agent already has {QUEUE_CAP} prompts waiting");
            let end = End::Rejected { error };
            fx.push(Effect::Ended { prompt, end });
            return;
        }
        let at = (self.entries.iter()).position(|entry| entry.prompt.switch.is_some());
        match at {
            Some(at) => {
                let seq = self.entries[at].seq;
                let mut entry = self.entry_for(prompt, Some(urgency), false);
                entry.seq = seq;
                self.entries.insert(at, entry);
                for next in at + 1..self.entries.len() {
                    let before = self.entries[next - 1].seq;
                    let moved = self.entries[next].seq.max(before.saturating_add(1));
                    self.entries[next].seq = moved;
                }
                let last = self.entries.last().map_or(0, |entry| entry.seq);
                self.next_seq = self.next_seq.max(last.saturating_add(1));
            }
            None => {
                let entry = self.entry_for(prompt, Some(urgency), false);
                self.entries.push(entry);
            }
        }
        self.timer = None;
        self.cap = None;
        self.phase = Phase::Waiting;
        self.line_up(None);
    }

    /// A person's prompt, alone (`sendDirect`, `:1403`; it takes nothing
    /// queued along). A steer may replace a turn that will not take it
    /// (`replaceRunning` defaults to true, `agent-prompt.ts:561`).
    fn send_person(
        &mut self,
        prompt: Prompt<B>,
        urgency: Urgency,
        seen_stops: u64,
        facts: &Facts,
        fx: &mut Vec<Effect<B>>,
    ) {
        let kind = match (urgency, &facts.run) {
            (Urgency::Interrupt, _) => BatchKind::Replace,
            (Urgency::Steer, Some(run)) => BatchKind::Steer {
                expected: run.clone(),
                replace: true,
            },
            (Urgency::Steer, None) => BatchKind::Idle,
        };
        let step = self.next_step();
        fx.push(Effect::Send(Batch {
            step,
            prompts: vec![prompt.id.clone()],
            lead: prompt.id.clone(),
            mode: prompt.mode.clone(),
            unarchive: prompt.unarchive,
            kind: kind.clone(),
            direct: true,
            switch: prompt.switch.as_deref().cloned(),
        }));
        self.flight = Some(Flight {
            step,
            prompts: vec![prompt.id.clone()],
            confirmed: false,
            void: false,
            kind,
            what: Flying::Person {
                prompt,
                urgency,
                seen_stops,
            },
        });
    }

    fn next_step(&mut self) -> u64 {
        self.steps += 1;
        self.steps
    }

    /// A dispatch that did not happen leaves its prompts queued, each still
    /// in its place (`handBack`, `:623-629`).
    fn hand_back(&mut self, ids: &[MessageId]) {
        for id in ids {
            if let Some(i) = self.index(id) {
                self.entries[i].claimed = None;
            }
        }
    }

    /// Take a prompt out; an empty inbox starts over (`settle`, `retire`).
    fn take(&mut self, id: &str) -> Option<Prompt<B>> {
        let i = self.index(id)?;
        let entry = self.entries.remove(i);
        if self.entries.is_empty() {
            self.phase = Phase::Waiting;
            self.timer = None;
            self.cap = None;
            self.advancing = false;
            self.epoch += 1;
        }
        Some(entry.prompt)
    }

    fn end(&mut self, ids: &[MessageId], end: &End, fx: &mut Vec<Effect<B>>) {
        for id in ids {
            if let Some(prompt) = self.take(id) {
                fx.push(Effect::Ended {
                    prompt,
                    end: end.clone(),
                });
            }
        }
    }

    fn dispatched(
        &mut self,
        step: u64,
        result: Dispatch,
        facts: &Facts,
        now: Instant,
        fx: &mut Vec<Effect<B>>,
    ) {
        if self.in_flight() != Some(step) {
            return;
        }
        let Some(flight) = self.flight.take() else {
            return;
        };
        let bound = match &result {
            Dispatch::Joined(turn) => Some((turn.clone(), How::Steered)),
            Dispatch::Started(turn) => Some((turn.clone(), How::Started)),
            Dispatch::Replaced { new, .. } => Some((new.clone(), How::Replaced)),
            _ => None,
        };
        match flight.what {
            Flying::Queue {
                batch,
                plan,
                seen_stops,
            } => {
                if let Some((turn, how)) = bound {
                    self.bind(&flight.prompts, None, turn, how, fx);
                } else if result == Dispatch::Skipped {
                    let reason = LEFT_ARCHIVED.to_string();
                    self.end(&flight.prompts, &End::Undelivered { reason }, fx);
                } else {
                    self.hand_back(&flight.prompts);
                    // The order is `handleDispatchError`'s (`:720-759`).
                    let again = if self.stopping {
                        // The daemon stopping cut it off: it is saved, and
                        // the next start sends it (`:747-751`).
                        false
                    } else if flight.void {
                        // Planned again, behind what was given back.
                        if self.closed.is_none() {
                            self.line_up(None);
                        }
                        false
                    } else if self.stops != seen_stops {
                        // A Stop reached the agent before the provider took it.
                        false
                    } else if !flight.prompts.iter().all(|id| self.queued(id))
                        || matches!(result, Dispatch::TurnChanged | Dispatch::Stale)
                    {
                        // A withdrawal, or the turn a steer targeted ended
                        // first: the batch goes again, without what was
                        // taken back, into the next turn or as a new one.
                        true
                    } else {
                        match result {
                            Dispatch::Busy => match &flight.kind {
                                // The running turn would not take the steer:
                                // it waits for the turn's end (`:738-745`).
                                BatchKind::Steer { replace: false, .. } => {
                                    self.clear_urgency(&flight.prompts);
                                    false
                                }
                                // Burrow's own: an urgent batch planned for an
                                // idle agent found a run first. Paseo's
                                // dispatch steers into that run; here the
                                // batch is planned again for it.
                                BatchKind::Idle => !plan.idle_only,
                                _ => false,
                            },
                            // A closed inbox ends what it hands back (`sweep`;
                            // Paseo hands it back for its next start,
                            // `:747-751`).
                            Dispatch::Failed(_) if self.closed.is_some() => false,
                            // Back in place, and held until the agent's next
                            // prompt rather than dropped (`:752-758`).
                            Dispatch::Failed(error) => {
                                self.hold();
                                fx.push(Effect::Held { error });
                                false
                            }
                            _ => false,
                        }
                    };
                    if again && self.closed.is_none() {
                        self.deliver(batch, plan, seen_stops, facts, fx);
                    }
                }
            }
            Flying::Person {
                prompt,
                urgency,
                seen_stops,
            } => match (bound, result) {
                (Some((turn, how)), _) => {
                    // A command does not reopen what a Stop held (`:1409`).
                    let reopens = !prompt.alone;
                    self.bind(&[], Some(prompt), turn, how, fx);
                    if reopens {
                        self.reopen(seen_stops, facts, now, fx);
                    }
                }
                // The daemon stopping cut it off before it was sent: kept, for
                // the next start. (Sent and failed, it fails as below.)
                (None, ref unsent)
                    if self.stopping
                        && self.closed.is_none()
                        && (matches!(unsent, Dispatch::Stale | Dispatch::Stopped)
                            || (*unsent == Dispatch::Busy && flight.kind == BatchKind::Idle)) =>
                {
                    let entry = self.entry_for(prompt, Some(urgency), false);
                    self.entries.push(entry);
                }
                // Nothing was sent: planned again for what runs now. So is a
                // start that found a run the CLI began by itself (Paseo's
                // dispatch would have found it and steered or replaced it).
                (None, Dispatch::Stale) if self.closed.is_none() => {
                    self.send_person(prompt, urgency, seen_stops, facts, fx);
                }
                (None, Dispatch::Busy)
                    if self.closed.is_none() && flight.kind == BatchKind::Idle =>
                {
                    self.send_person(prompt, urgency, seen_stops, facts, fx);
                }
                (None, result) => {
                    // A person's prompt is sent once: whatever kept it out of
                    // a turn fails it (`sendDirect`, `:1403-1407`), so it never
                    // lands in, or replaces, a turn it was not sent for. What
                    // is queued was never part of it, and stays as it was.
                    let end = match (result, &self.closed) {
                        (Dispatch::Failed(error), _) => End::Rejected { error },
                        (_, Some(closed)) => closed.clone(),
                        (Dispatch::TurnChanged, None) => End::Rejected {
                            error: TURN_CHANGED.into(),
                        },
                        (Dispatch::Busy, None) => End::Rejected {
                            error: STILL_RUNNING.into(),
                        },
                        (Dispatch::Skipped, None) => End::Undelivered {
                            reason: LEFT_ARCHIVED.into(),
                        },
                        _ => End::Undelivered {
                            reason: STOPPED.into(),
                        },
                    };
                    fx.push(Effect::Ended { prompt, end });
                }
            },
        }
        self.sweep(fx);
        if self.flight.is_none() {
            self.rest(now, fx);
        }
    }

    fn bind(
        &mut self,
        ids: &[MessageId],
        person: Option<Prompt<B>>,
        turn: TurnKey,
        how: How,
        fx: &mut Vec<Effect<B>>,
    ) {
        for id in ids {
            if let Some(entry) = self.entry(id) {
                let seq = entry.seq;
                self.bound_seqs.insert(id.clone(), seq);
            }
        }
        let mut prompts: Vec<Prompt<B>> = ids.iter().filter_map(|id| self.take(id)).collect();
        prompts.extend(person);
        if !prompts.is_empty() {
            fx.push(Effect::Bound { prompts, turn, how });
        }
    }

    /// A closed inbox keeps only what the provider is taking.
    fn sweep(&mut self, fx: &mut Vec<Effect<B>>) {
        let Some(end) = self.closed.clone() else {
            return;
        };
        let queued: Vec<MessageId> = self
            .entries
            .iter()
            .filter(|entry| entry.claimed.is_none())
            .map(|entry| entry.prompt.id.clone())
            .collect();
        self.end(&queued, &end, fx);
    }

    /// Takes `id` back if it is still queued. False once a batch has it,
    /// sent or claimed: that batch is sending it, and the caller keeps
    /// waiting (the store's `already_dispatching`, `store.ts:55-58`; the
    /// batch is marked dispatching before the provider is called,
    /// `delivery.ts:607-614`, so a replacement already under way is not
    /// left without it).
    fn withdraw(&mut self, id: &str, fx: &mut Vec<Effect<B>>) -> bool {
        if self.dispatching(id) {
            return false;
        }
        if let Some(prompt) = self.take(id) {
            fx.push(Effect::Ended {
                prompt,
                end: End::Withdrawn,
            });
        }
        // Without the prompt that reopened it after a Stop, the inbox is
        // held again (`holdIfNothingReopensIt`, `:1158-1161`).
        if !self.entries.is_empty() && self.entries.iter().all(|entry| entry.held) {
            self.hold();
        }
        true
    }

    /// Deleted, or the daemon is stopping: nothing more is admitted or
    /// sent; what waits ends, and so does what the provider hands back.
    fn close(&mut self, end: End, fx: &mut Vec<Effect<B>>) {
        let end = self.closed.get_or_insert(end).clone();
        for op in std::mem::take(&mut self.line) {
            if let Op::Person { prompt, .. } = op {
                fx.push(Effect::Ended {
                    prompt,
                    end: end.clone(),
                });
            }
        }
        self.timer = None;
        self.cap = None;
        self.advancing = false;
        if self.phase != Phase::Held {
            self.phase = Phase::Waiting;
        }
        self.sweep(fx);
    }
}

#[cfg(test)]
mod tests {
    //! Paseo's `delivery.test.ts` at `v0.19.1`. Each test names the line of
    //! the Paseo test it follows. The rig is Paseo's `createRecipient`
    //! (`:1093-1279`): one agent, running unless a test says otherwise, a
    //! provider that can steer and admits a batch at once unless held, and
    //! a fake clock. Burrow has no out-of-band commands, store or provider
    //! switches yet, so the tests of those are not here; where a Paseo test
    //! lines up a queue step through an out-of-band offer, that step changes
    //! nothing in it (said per test).

    use super::*;
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::rc::Rc;

    fn key(id: &str) -> TurnKey {
        TurnKey {
            generation: 1,
            turn_id: id.into(),
        }
    }

    fn agent(id: &str) -> Prompt<String> {
        Prompt {
            id: id.into(),
            from: Sender::Agent("sender".into()),
            body: id.into(),
            mode: None,
            unarchive: true,
            alone: false,
            switch: None,
        }
    }

    fn with_mode(id: &str, mode: &str) -> Prompt<String> {
        Prompt {
            mode: Some(mode.into()),
            ..agent(id)
        }
    }

    fn notice(id: &str) -> Prompt<String> {
        Prompt {
            from: Sender::Notice {
                child: "worker".into(),
                event: "finished".into(),
                title: None,
            },
            unarchive: false,
            ..agent(id)
        }
    }

    /// A person's prompt `text`, as the cell makes it.
    fn said(text: &str, id: &str) -> Prompt<String> {
        Prompt {
            id: id.into(),
            from: Sender::Person,
            body: text.into(),
            mode: None,
            unarchive: true,
            alone: is_command(text),
            switch: None,
        }
    }

    /// A person's prompt `text` that switches the chat to `provider`.
    fn switching(text: &str, id: &str, provider: &str) -> Prompt<String> {
        Prompt {
            switch: Some(Box::new(Switch {
                provider: provider.into(),
                model: None,
                mode_id: None,
                thinking_option_id: None,
                provider_options: None,
                nulls: Vec::new(),
            })),
            ..said(text, id)
        }
    }

    fn queued() -> Option<PromptState> {
        Some(PromptState::Queued {
            urgency: None,
            held: false,
        })
    }

    fn held() -> Option<PromptState> {
        Some(PromptState::Queued {
            urgency: None,
            held: true,
        })
    }

    fn steer_into(turn: &str) -> BatchKind {
        BatchKind::Steer {
            expected: key(turn),
            replace: false,
        }
    }

    /// Answers a batch before the provider admits it, or lets it through.
    type Script = Box<dyn FnMut(&Batch, &mut Option<TurnKey>) -> Option<Dispatch>>;

    struct Rig {
        inbox: Inbox<String>,
        now: Instant,
        run: Option<TurnKey>,
        can_steer: bool,
        /// Queued prompts of a turn that has not said it started.
        starting: usize,
        turns: u32,
        /// Queue batches the provider admitted (Paseo's `sent`).
        sent: Vec<Batch>,
        /// Every batch the provider admitted, people's included.
        batches: Vec<Batch>,
        /// Prompt ids in the order the provider got them.
        received: Vec<MessageId>,
        bound: Vec<(MessageId, TurnKey, How)>,
        ended: Vec<(MessageId, End)>,
        /// The errors of the batches that held the inbox.
        holds: Vec<String>,
        people: Vec<MessageId>,
        flying: Option<u64>,
        hold_agents: bool,
        hold_people: bool,
        held: Option<(u64, Dispatch)>,
        hold_admission: bool,
        awaiting: Option<Batch>,
        script: Option<Script>,
        /// Batches `confirm` refused at the provider's admission.
        declined: Vec<Batch>,
    }

    impl Rig {
        fn new(running: bool) -> Rig {
            Rig {
                inbox: Inbox::new(Timing::default()),
                now: Instant::now(),
                run: running.then(|| key("t0")),
                can_steer: true,
                starting: 0,
                turns: 0,
                sent: Vec::new(),
                batches: Vec::new(),
                received: Vec::new(),
                bound: Vec::new(),
                ended: Vec::new(),
                holds: Vec::new(),
                people: Vec::new(),
                flying: None,
                hold_agents: false,
                hold_people: false,
                held: None,
                hold_admission: false,
                awaiting: None,
                script: None,
                declined: Vec::new(),
            }
        }

        fn running() -> Rig {
            Rig::new(true)
        }

        fn idle() -> Rig {
            Rig::new(false)
        }

        fn scripted(
            mut self,
            script: impl FnMut(&Batch, &mut Option<TurnKey>) -> Option<Dispatch> + 'static,
        ) -> Rig {
            self.script = Some(Box::new(script));
            self
        }

        fn facts(&self) -> Facts {
            Facts {
                run: self.run.clone(),
                can_steer: self.can_steer,
                starting: self.starting,
            }
        }

        fn apply(&mut self, effects: Vec<Effect<String>>) {
            for effect in effects {
                match effect {
                    Effect::Send(batch) => self.dispatch(batch),
                    Effect::WakeAt(at) => assert!(at > self.now, "a wake-up in the past"),
                    Effect::Bound { prompts, turn, how } => {
                        for prompt in prompts {
                            self.bound.push((prompt.id, turn.clone(), how));
                        }
                    }
                    Effect::Ended { prompt, end } => self.ended.push((prompt.id, end)),
                    Effect::Held { error } => self.holds.push(error),
                }
            }
        }

        fn person_batch(&self, batch: &Batch) -> bool {
            self.people.contains(&batch.lead)
        }

        fn dispatch(&mut self, batch: Batch) {
            assert_eq!(self.flying, None, "a second batch in flight: {batch:?}");
            assert!(
                self.person_batch(&batch) || self.inbox.phase() != Phase::Held,
                "a held inbox sent {batch:?}"
            );
            self.flying = Some(batch.step);
            if self.hold_admission {
                self.awaiting = Some(batch);
            } else {
                self.admit_batch(batch);
            }
        }

        fn admit_batch(&mut self, batch: Batch) {
            if let Some(script) = self.script.as_mut()
                && let Some(result) = script(&batch, &mut self.run)
            {
                return self.answer(batch.step, result);
            }
            if let BatchKind::Steer { expected, replace } = &batch.kind {
                // `send_steer`'s look before anything is sent.
                if self.run.as_ref() != Some(expected) {
                    return self.answer(batch.step, Dispatch::Stale);
                }
                // `steerOrReplaceActiveTurn`: a turn that cannot be steered
                // is replaced only when the batch may replace it.
                if !self.can_steer && !replace {
                    return self.answer(batch.step, Dispatch::Busy);
                }
            }
            if !self.inbox.confirm(batch.step) {
                let step = batch.step;
                self.declined.push(batch);
                return self.answer(step, Dispatch::Stopped);
            }
            self.received.extend(batch.prompts.iter().cloned());
            let result = match &batch.kind {
                BatchKind::Idle => Dispatch::Started(self.new_turn()),
                BatchKind::Steer { expected, .. } if self.can_steer => {
                    Dispatch::Joined(expected.clone())
                }
                BatchKind::Steer { .. } | BatchKind::Replace => {
                    let old = self.run.take();
                    let new = self.new_turn();
                    match old {
                        Some(old) => Dispatch::Replaced { old, new },
                        None => Dispatch::Started(new),
                    }
                }
            };
            let person = self.person_batch(&batch);
            if !person {
                self.sent.push(batch.clone());
            }
            let step = batch.step;
            self.batches.push(batch);
            if (person && self.hold_people) || (!person && self.hold_agents) {
                self.held = Some((step, result));
            } else {
                self.answer(step, result);
            }
        }

        /// An admitted dispatch leaves the agent with a running turn.
        fn new_turn(&mut self) -> TurnKey {
            self.turns += 1;
            let turn = key(&format!("t{}", self.turns));
            self.run = Some(turn.clone());
            turn
        }

        fn answer(&mut self, step: u64, result: Dispatch) {
            self.flying = None;
            self.input(Input::Dispatched { step, result });
        }

        fn input(&mut self, input: Input<String>) {
            let effects = self.inbox.on(input, &self.facts(), self.now);
            self.apply(effects);
        }

        fn admit(&mut self, prompt: Prompt<String>, behavior: Behavior) -> MessageId {
            let id = prompt.id.clone();
            let (_, effects) = self
                .inbox
                .admit(prompt, behavior, &self.facts(), self.now)
                .expect("admitted");
            self.apply(effects);
            id
        }

        fn send(&mut self, behavior: Behavior, id: &str) -> MessageId {
            self.admit(agent(id), behavior)
        }

        fn queue(&mut self, id: &str) -> MessageId {
            self.send(Behavior::Queue, id)
        }

        /// A person's queued prompt (Paseo's `enqueue` with no `source`).
        fn human(&mut self, text: &str, id: &str) -> MessageId {
            self.admit(said(text, id), Behavior::Queue)
        }

        /// A person's prompt: an interrupt, as a person's default is.
        fn person(&mut self, text: &str, id: &str) {
            self.person_with(text, id, Urgency::Interrupt);
        }

        fn person_with(&mut self, text: &str, id: &str, urgency: Urgency) {
            self.people.push(id.into());
            let prompt = said(text, id);
            self.input(Input::Person { prompt, urgency });
        }

        fn promote(&mut self, id: &str, urgency: Urgency) -> Promotion {
            let facts = self.facts();
            let (promotion, effects) = self.inbox.promote(id, urgency, &facts, self.now);
            self.apply(effects);
            promotion
        }

        fn end_turn(&mut self) {
            self.run = None;
            self.input(Input::TurnSettled);
        }

        /// Stop: the inbox hears it, then the turn settles (Paseo's `stop`).
        fn stop(&mut self) {
            self.input(Input::Stop);
            self.run = None;
            self.input(Input::TurnSettled);
        }

        fn tick(&mut self, ms: u64) {
            self.now += Duration::from_millis(ms);
            self.input(Input::Tick);
        }

        fn accept(&mut self) {
            self.hold_agents = false;
            self.hold_people = false;
            if let Some((step, result)) = self.held.take() {
                self.answer(step, result);
            }
        }

        /// The turn never started, so the agent is idle again.
        fn refuse(&mut self, error: &str) {
            self.hold_agents = false;
            self.hold_people = false;
            self.run = None;
            if let Some((step, _)) = self.held.take() {
                self.answer(step, Dispatch::Failed(error.into()));
            }
        }

        fn release_admission(&mut self) {
            self.hold_admission = false;
            if let Some(batch) = self.awaiting.take() {
                self.admit_batch(batch);
            }
        }

        /// The ids of each queue batch the provider admitted.
        fn ids(&self) -> Vec<Vec<&str>> {
            self.sent
                .iter()
                .map(|batch| batch.prompts.iter().map(String::as_str).collect())
                .collect()
        }

        fn flat(&self) -> Vec<&str> {
            self.ids().concat()
        }

        /// The ids of the admitted batch that carried `id`.
        fn carried(&self, id: &str) -> Vec<&str> {
            let batch = self
                .batches
                .iter()
                .rev()
                .find(|batch| batch.prompts.iter().any(|p| p == id))
                .expect("carried");
            batch.prompts.iter().map(String::as_str).collect()
        }

        fn bound_ids(&self) -> Vec<&str> {
            self.bound.iter().map(|(id, ..)| id.as_str()).collect()
        }

        fn binding(&self, id: &str) -> Option<(&TurnKey, How)> {
            self.bound
                .iter()
                .find(|(bound, ..)| bound == id)
                .map(|(_, turn, how)| (turn, *how))
        }

        fn end_of(&self, id: &str) -> Option<&End> {
            self.ended
                .iter()
                .find(|(ended, _)| ended == id)
                .map(|(_, end)| end)
        }
    }

    // ---- admission, the quiet window, idle batches ----

    /// `delivery.test.ts:36`: two queued messages reach an idle agent in
    /// one prompt, one quiet second after the second.
    #[test]
    fn queued_messages_reach_an_idle_agent_in_one_prompt_after_one_quiet_second() {
        let mut rig = Rig::idle();
        rig.queue("report");
        assert!(rig.sent.is_empty());
        rig.tick(500);
        rig.admit(notice("finish"), Behavior::Queue);
        rig.tick(999);
        assert!(rig.sent.is_empty());
        rig.tick(1);
        assert_eq!(rig.ids(), [["report", "finish"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
        assert!(
            rig.sent[0].unarchive,
            "the report unarchives; the notice alone would not"
        );
        assert_eq!(rig.bound_ids(), ["report", "finish"]);
    }

    /// The timers are the caller's: tests and the daemon's config shorten
    /// them (design-031 §1.2, `Timing`).
    #[test]
    fn the_quiet_window_is_as_long_as_the_timing_says() {
        let mut rig = Rig::idle();
        rig.inbox = Inbox::new(Timing {
            quiet: Duration::from_millis(20),
            cap: Duration::from_millis(50),
            retry: Duration::from_millis(20),
        });
        rig.queue("report");
        assert_eq!(
            rig.inbox.next_wake(),
            Some(rig.now + Duration::from_millis(20))
        );
        rig.tick(19);
        assert!(rig.sent.is_empty());
        rig.tick(1);
        assert_eq!(rig.ids(), [["report"]]);
    }

    /// `delivery.test.ts:207`: a dispatch that fails holds its prompts in
    /// place instead of rejecting them, and they go once a later message
    /// reopens the inbox, ahead of it.
    #[test]
    fn a_failed_dispatch_holds_its_prompts_and_they_go_on_reopen() {
        let failing = Rc::new(Cell::new(true));
        let script = failing.clone();
        let mut rig = Rig::idle().scripted(move |batch, _| {
            (script.get() && batch.prompts.iter().any(|id| id == "bad"))
                .then(|| Dispatch::Failed("provider rejected".into()))
        });
        rig.queue("bad");
        rig.tick(2000);
        assert_eq!(rig.holds, ["provider rejected"]);
        assert!(rig.ended.is_empty(), "not dropped: {:?}", rig.ended);
        assert_eq!(rig.inbox.phase(), Phase::Held);
        assert_eq!(rig.inbox.state("bad"), held());
        assert!(!rig.inbox.has_pending());
        rig.tick(60_000);
        assert!(rig.sent.is_empty());

        failing.set(false);
        rig.queue("next");
        rig.tick(2000);
        assert_eq!(rig.ids(), [["bad", "next"]]);
        assert_eq!(rig.binding("bad").map(|(_, how)| how), Some(How::Started));
    }

    /// `delivery.test.ts:255`: giving up a wait leaves the message queued.
    /// Waits are the prompt table's; the inbox half is that only a
    /// withdrawal takes a prompt out before it is delivered, and asking
    /// about it changes nothing.
    #[test]
    fn nothing_but_a_withdrawal_takes_a_queued_message_out_early() {
        let mut rig = Rig::idle();
        rig.queue("report");
        rig.input(Input::Withdraw("someone-else".into()));
        assert_eq!(rig.inbox.state("report"), queued());
        assert!(rig.inbox.has_pending());
        rig.tick(2000);
        assert_eq!(rig.bound_ids(), ["report"]);
    }

    /// `delivery.test.ts:279`: a batch keeps each sender's attachments with
    /// its own message, in admission order. The body is the daemon's; the
    /// inbox moves it and gives it back with the binding.
    #[test]
    fn a_batch_keeps_each_senders_attachments_in_order() {
        let mut inbox: Inbox<Vec<&str>> = Inbox::new(Timing::default());
        let now = Instant::now();
        let idle = Facts::default();
        let prompt = |id: &str, from: &str, body: Vec<&'static str>| Prompt {
            id: id.into(),
            from: Sender::Agent(from.into()),
            body,
            mode: None,
            unarchive: true,
            alone: false,
            switch: None,
        };
        for (id, from, body) in [
            ("first", "one", vec!["First", "image:first"]),
            ("second", "two", vec!["Second", "issue:42", "image:second"]),
        ] {
            inbox
                .admit(prompt(id, from, body), Behavior::Queue, &idle, now)
                .expect("admitted");
        }
        let effects = inbox.on(Input::Tick, &idle, now + Duration::from_secs(1));
        let [Effect::Send(batch)] = effects.as_slice() else {
            panic!("one batch: {effects:?}");
        };
        let parts: Vec<&str> = batch
            .prompts
            .iter()
            .flat_map(|id| inbox.get(id).expect("held").body.clone())
            .collect();
        assert_eq!(
            parts,
            ["First", "image:first", "Second", "issue:42", "image:second"]
        );
        assert_eq!(
            inbox.state("first"),
            Some(PromptState::Dispatching { step: batch.step }),
            "the store's `dispatching`, until the provider admits it"
        );
        assert!(inbox.confirm(batch.step));
        let effects = inbox.on(
            Input::Dispatched {
                step: batch.step,
                result: Dispatch::Started(key("t1")),
            },
            &idle,
            now,
        );
        let [Effect::Bound { prompts, .. }, ..] = effects.as_slice() else {
            panic!("bound: {effects:?}");
        };
        let senders: Vec<&Sender> = prompts.iter().map(|prompt| &prompt.from).collect();
        assert_eq!(
            senders,
            [&Sender::Agent("one".into()), &Sender::Agent("two".into())]
        );
        assert_eq!(prompts[1].body, ["Second", "issue:42", "image:second"]);
    }

    /// `delivery.test.ts:347`: a message is pending until the provider has
    /// taken its batch.
    #[test]
    fn a_message_is_pending_until_its_dispatch_settles() {
        let mut rig = Rig::idle();
        rig.hold_agents = true;
        assert!(!rig.inbox.has_pending());
        rig.queue("finished");
        assert!(rig.inbox.has_pending());
        rig.tick(2000);
        assert_eq!(rig.ids(), [["finished"]]);
        assert!(rig.inbox.has_pending());
        rig.accept();
        assert!(!rig.inbox.has_pending());
    }

    /// #11969: notices that wait are pending, and are no work; a prompt
    /// that waits with them is, until a Stop holds it.
    #[test]
    fn waiting_notices_are_no_work() {
        let mut rig = Rig::running();
        rig.admit(notice("finish"), Behavior::Queue);
        assert!(rig.inbox.has_pending() && !rig.inbox.has_pending_work());
        rig.queue("report");
        assert!(rig.inbox.has_pending_work());
        rig.input(Input::Stop);
        assert!(!rig.inbox.has_pending_work());
    }

    /// `delivery.test.ts:379`: messages wait across quiet windows while the
    /// turn runs, and go as one batch once it has ended (seen at the next
    /// retry, with no settled event).
    #[test]
    fn messages_wait_across_quiet_windows_and_batch_after_the_turn_ends() {
        let mut rig = Rig::running();
        rig.queue("report");
        rig.tick(2000);
        assert!(rig.sent.is_empty());
        rig.tick(13000);
        rig.admit(notice("finish"), Behavior::Queue);
        rig.tick(2000);
        assert!(rig.sent.is_empty());
        rig.run = None;
        rig.tick(2000);
        assert_eq!(rig.ids(), [["report", "finish"]]);
    }

    /// `delivery.test.ts:423`: a release that finds a turn started meanwhile
    /// hands the batch back in place, and it goes with later arrivals.
    #[test]
    fn a_busy_release_hands_its_batch_back_and_it_joins_later_arrivals() {
        let busy = Rc::new(Cell::new(true));
        let script = busy.clone();
        let mut rig = Rig::idle().scripted(move |_, _| script.get().then_some(Dispatch::Busy));
        rig.queue("first");
        rig.tick(2000);
        assert!(rig.sent.is_empty());
        assert!(rig.inbox.has_pending());
        assert_eq!(rig.inbox.state("first"), queued());
        rig.queue("second");
        busy.set(false);
        rig.tick(2000);
        assert_eq!(rig.ids(), [["first", "second"]]);
    }

    /// `delivery.test.ts:529`: conflicting modes go on separate turn ends,
    /// and a message still queued does not restyle the running turn.
    #[test]
    fn conflicting_modes_go_on_separate_turn_ends() {
        let mut rig = Rig::idle();
        rig.admit(with_mode("A", "plan"), Behavior::Queue);
        rig.admit(with_mode("B", "default"), Behavior::Queue);
        rig.tick(2000);
        assert_eq!(rig.ids(), [["A"]]);
        assert_eq!(rig.sent[0].mode.as_deref(), Some("plan"));
        rig.tick(2000);
        assert_eq!(rig.sent.len(), 1, "B waits for A's turn to end");
        rig.end_turn();
        assert_eq!(rig.ids(), [["A"], ["B"]]);
        assert_eq!(rig.sent[1].mode.as_deref(), Some("default"));
    }

    /// `delivery.test.ts:3195` (its second half): an explicit mode after
    /// messages without one is a group of its own, so the earlier ones are
    /// not sent in its mode; a message without one joins the group before
    /// it.
    #[test]
    fn an_explicit_mode_after_implicit_ones_is_a_group_of_its_own() {
        let mut rig = Rig::idle();
        rig.queue("implicit");
        rig.admit(with_mode("explicit", "plan"), Behavior::Queue);
        rig.queue("after");
        rig.tick(2000);
        assert_eq!(rig.ids(), [["implicit"]]);
        assert_eq!(rig.sent[0].mode, None);
        rig.end_turn();
        assert_eq!(rig.ids(), [vec!["implicit"], vec!["explicit", "after"]]);
        assert_eq!(rig.sent[1].mode.as_deref(), Some("plan"));
    }

    /// `delivery.test.ts:620`: a turn's end releases a waiting batch without
    /// waiting for the next retry.
    #[test]
    fn a_settled_turn_releases_a_waiting_batch_at_once() {
        let mut rig = Rig::running();
        rig.queue("report");
        rig.tick(2000);
        assert!(rig.sent.is_empty());
        rig.end_turn();
        assert_eq!(rig.ids(), [["report"]]);
    }

    /// `delivery.test.ts:705`: a busy release stays ready for the next
    /// settled turn.
    #[test]
    fn a_busy_release_stays_ready_for_the_next_settled_turn() {
        let raced = Rc::new(Cell::new(true));
        let script = raced.clone();
        let mut rig = Rig::idle().scripted(move |_, run| {
            script.get().then(|| {
                *run = Some(key("raced"));
                Dispatch::Busy
            })
        });
        rig.queue("report");
        rig.tick(2000);
        assert!(rig.sent.is_empty());
        raced.set(false);
        rig.end_turn();
        assert_eq!(rig.ids(), [["report"]]);
    }

    /// `delivery.test.ts:1394`: a queued message waits for the turn. (That
    /// an agent's unset behaviour steers where it can is `receipt.rs`'s.)
    #[test]
    fn a_queued_message_waits_for_the_running_turn() {
        let mut rig = Rig::running();
        rig.queue("report");
        assert_eq!(rig.inbox.state("report"), queued());
        rig.tick(2000);
        assert!(rig.sent.is_empty());
    }

    /// `delivery.test.ts:1501`: arrivals under one second apart cannot keep
    /// an idle agent's window open past ten seconds.
    #[test]
    fn steady_arrivals_cannot_keep_the_window_open_past_the_cap() {
        let mut rig = Rig::idle();
        for i in 0..12 {
            assert!(rig.sent.is_empty(), "released before the cap");
            rig.queue(&format!("report-{i}"));
            rig.tick(900);
        }
        assert_eq!(
            rig.ids(),
            [[
                "report-0",
                "report-1",
                "report-2",
                "report-3",
                "report-4",
                "report-5",
                "report-6",
                "report-7",
                "report-8",
                "report-9",
                "report-10",
                "report-11",
            ]]
        );
    }

    /// `delivery.test.ts:1726`: a turn that ends on its own releases the
    /// queue.
    #[test]
    fn a_turn_that_ends_on_its_own_releases_the_queue() {
        let mut rig = Rig::running();
        rig.queue("report");
        rig.tick(2000);
        rig.end_turn();
        assert_eq!(rig.flat(), ["report"]);
    }

    /// The cap (`store.ts:5`, `MAX_AGENT_QUEUE_DEPTH`): the 101st prompt is
    /// refused at admission and given back; nothing is dropped to make room.
    #[test]
    fn the_hundred_and_first_prompt_is_refused() {
        assert_eq!(QUEUE_CAP, 100);
        let mut rig = Rig::running();
        for i in 0..QUEUE_CAP {
            rig.queue(&format!("m{i}"));
        }
        let refused = rig
            .inbox
            .admit(agent("over"), Behavior::Interrupt, &rig.facts(), rig.now)
            .expect_err("full");
        assert_eq!(
            (refused.why, refused.prompt.id.as_str()),
            (Refusal::Full, "over")
        );
        assert_eq!(rig.inbox.len(), QUEUE_CAP);
        rig.input(Input::Withdraw("m7".into()));
        let refused = rig
            .inbox
            .admit(agent("m0"), Behavior::Queue, &rig.facts(), rig.now)
            .expect_err("duplicate");
        assert_eq!(refused.why, Refusal::Duplicate);
        rig.queue("after");
        assert_eq!(rig.inbox.len(), QUEUE_CAP);

        // A batch whose turn has not started yet counts still (Paseo
        // removes it from the store once dispatch resolves).
        let mut rig = Rig::running();
        for i in 0..QUEUE_CAP - 1 {
            rig.queue(&format!("m{i}"));
        }
        rig.starting = 1;
        let refused = rig
            .inbox
            .admit(agent("over"), Behavior::Queue, &rig.facts(), rig.now)
            .expect_err("full");
        assert_eq!(refused.why, Refusal::Full);
        // A person's direct prompt is not a queued one.
        rig.person("now", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
    }

    // ---- urgency, Stop, withdrawal ----

    /// `delivery.test.ts:138` (with a shutdown in Paseo): an interrupt is
    /// its own batch and what follows splits on conflicting modes, a
    /// message without one joining the group before it. Burrow drops at
    /// shutdown (design-031 Q1 (a), until M3), so the split is shown on turn
    /// ends.
    #[test]
    fn an_interrupt_goes_alone_and_later_modes_split() {
        let mut rig = Rig::idle();
        rig.send(Behavior::Interrupt, "interrupt");
        rig.admit(with_mode("review", "plan"), Behavior::Queue);
        rig.admit(with_mode("execute", "full-access"), Behavior::Queue);
        rig.admit(notice("finished"), Behavior::Queue);
        assert_eq!(rig.ids(), [["interrupt"]]);
        assert_eq!(
            (rig.sent[0].kind.clone(), rig.sent[0].mode.clone()),
            (BatchKind::Replace, None)
        );
        rig.tick(2000);
        rig.end_turn();
        rig.end_turn();
        assert_eq!(
            rig.ids(),
            [
                vec!["interrupt"],
                vec!["review"],
                vec!["execute", "finished"]
            ]
        );
        let modes: Vec<Option<&str>> = rig.sent.iter().map(|batch| batch.mode.as_deref()).collect();
        assert_eq!(modes, [None, Some("plan"), Some("full-access")]);
    }

    /// `close` (`:1543-1555`; owner's decision Q2 of design-030): a stopping
    /// daemon sends nothing more and drops nothing. What the provider has
    /// goes to its turn; what waits stays, held prompts and a person's
    /// prompt in line included (kept as queued, with its urgency); nothing
    /// more is admitted. A batch the stop cuts off is kept, not held.
    #[test]
    fn a_stopping_daemon_sends_nothing_more_and_keeps_what_waits() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.queue("older");
        rig.person("hello", "person-1");
        rig.input(Input::Shutdown);
        assert!(rig.ended.is_empty(), "{:?}", rig.ended);
        rig.accept();
        assert_eq!(rig.bound_ids(), ["first"]);
        rig.end_turn();
        rig.tick(60_000);
        assert_eq!(rig.flat(), ["first"], "nothing more is sent");
        assert_eq!(rig.inbox.next_wake(), None);
        let waiting: Vec<(&str, Option<Urgency>)> = (rig.inbox.waiting())
            .map(|waiting| (waiting.prompt.id.as_str(), waiting.urgency))
            .collect();
        assert_eq!(
            waiting,
            [("older", None), ("person-1", Some(Urgency::Interrupt))]
        );
        let refused = rig
            .inbox
            .admit(agent("late"), Behavior::Queue, &rig.facts(), rig.now)
            .expect_err("stopping");
        assert_eq!(refused.why, Refusal::Closed);

        let mut rig = Rig::idle();
        rig.hold_agents = true;
        rig.queue("cut");
        rig.tick(2000);
        assert_eq!(rig.flat(), ["cut"]);
        rig.input(Input::Shutdown);
        rig.refuse("the CLI was stopped");
        assert!(rig.holds.is_empty() && rig.ended.is_empty());
        let state = rig.inbox.state("cut");
        assert_eq!(state, queued(), "kept, to go after the next start");
    }

    /// `restore` and `releaseRestored` (`:1186-1223`): what was saved comes
    /// back in its order, with its urgency, hold and `seq`. All held, it
    /// stays held for the next prompt; with an urgent one, that one releases
    /// what is before it at once; else it goes once the agent is idle.
    #[test]
    fn a_saved_queue_is_restored_as_it_was() {
        let saved = |id: &str, seq: u64, urgency: Option<Urgency>, held: bool| Saved {
            prompt: agent(id),
            seq,
            urgency,
            held,
            promoted: false,
        };
        let mut rig = Rig::idle();
        let fx = rig.inbox.restore_saved(
            vec![saved("a", 4, None, true), saved("b", 7, None, true)],
            &rig.facts(),
            rig.now,
        );
        rig.apply(fx);
        assert_eq!(rig.inbox.phase(), Phase::Held);
        assert_eq!(rig.inbox.state("b"), held());
        rig.tick(60_000);
        assert!(rig.sent.is_empty());
        rig.queue("c");
        let seqs: Vec<u64> = rig.inbox.waiting().map(|waiting| waiting.seq).collect();
        assert_eq!(seqs, [4, 7, 8], "admission order goes on after the saved");
        rig.tick(2000);
        assert_eq!(rig.ids(), [["a", "b", "c"]]);

        let mut rig = Rig::running();
        let fx = rig.inbox.restore_saved(
            vec![
                saved("q", 1, None, false),
                saved("s", 2, Some(Urgency::Steer), false),
            ],
            &rig.facts(),
            rig.now,
        );
        rig.apply(fx);
        assert_eq!(rig.ids(), [["q", "s"]]);
        assert_eq!(rig.sent[0].kind, steer_into("t0"));

        let mut rig = Rig::idle();
        let fx = (rig.inbox).restore_saved(vec![saved("q", 1, None, false)], &rig.facts(), rig.now);
        rig.apply(fx);
        assert_eq!(rig.ids(), [["q"]], "no quiet window: it waited already");

        // A seq past any Paseo numbers is refused, and what is admitted
        // after the largest one kept is numbered without overflowing
        // (Codex's M7b review 25, Gemini's 10).
        let mut rig = Rig::idle();
        let last = vec![
            saved("y", MAX_SAVED_SEQ, None, true),
            saved("z", u64::MAX, None, true),
        ];
        let fx = rig.inbox.restore_saved(last, &rig.facts(), rig.now);
        rig.apply(fx);
        assert_eq!(rig.inbox.state("y"), held());
        assert_eq!(rig.inbox.state("z"), None, "refused");
        rig.queue("after");
        let seqs: Vec<u64> = rig.inbox.waiting().map(|waiting| waiting.seq).collect();
        assert_eq!(seqs, [MAX_SAVED_SEQ, MAX_SAVED_SEQ + 1]);
    }

    /// `clearRecipient` on archive (`bootstrap.ts:1562-1566` at v0.19.1):
    /// what is queued is rejected; what a batch has claimed goes on.
    #[test]
    fn archiving_clears_what_is_queued() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "taken");
        rig.queue("waiting");
        rig.input(Input::Archived);
        let archived = End::Cleared(Closure::Archived);
        assert_eq!(rig.end_of("waiting"), Some(&archived));
        assert_eq!(rig.end_of("taken"), None);
        rig.accept();
        assert_eq!(rig.bound_ids(), ["taken"]);
        rig.queue("later");
        rig.tick(2000);
        rig.end_turn();
        assert_eq!(rig.flat(), ["taken", "later"], "the inbox is not closed");
    }

    /// Design-031 commit 19 (Paseo has no delete hook): deleting the agent
    /// rejects what waits, and what the provider hands back, failed or not
    /// (a closed inbox hands a failed batch back rather than holding it,
    /// `:747-751`).
    #[test]
    fn deleting_the_agent_rejects_what_waits() {
        let deleted = End::Cleared(Closure::Deleted);
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.queue("older");
        rig.input(Input::AgentDeleted);
        assert_eq!(rig.end_of("older"), Some(&deleted));
        let (step, _) = rig.held.take().expect("held");
        rig.answer(step, Dispatch::Stopped);
        assert_eq!(rig.end_of("first"), Some(&deleted));
        assert!(rig.inbox.is_empty() && rig.inbox.in_flight().is_none());

        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.input(Input::AgentDeleted);
        rig.refuse("the CLI went away");
        assert_eq!(rig.end_of("first"), Some(&deleted));
        assert!(rig.holds.is_empty());
    }

    /// `delivery.test.ts:456`: an interrupt takes what was queued before it,
    /// in one replacing batch, at admission.
    #[test]
    fn an_interrupt_takes_the_queue_before_it_in_one_replacing_batch() {
        let mut rig = Rig::running();
        rig.queue("wait");
        rig.send(Behavior::Interrupt, "interrupt");
        assert_eq!(rig.ids(), [["wait", "interrupt"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Replace);
        assert_eq!(rig.sent[0].lead, "interrupt");
        assert!(!rig.inbox.has_pending());
        rig.tick(2000);
        rig.end_turn();
        assert_eq!(rig.sent.len(), 1);
        assert_eq!(rig.binding("wait").map(|(_, how)| how), Some(How::Replaced));
    }

    /// `delivery.test.ts:578`: each interrupt is its own batch with its own
    /// mode, even back to back.
    #[test]
    fn each_interrupt_goes_at_admission_with_its_own_mode() {
        let mut rig = Rig::running();
        for (id, mode) in [
            ("A", "plan"),
            ("B", "default"),
            ("C", "plan"),
            ("D", "default"),
        ] {
            rig.admit(with_mode(id, mode), Behavior::Interrupt);
        }
        assert_eq!(rig.ids(), [["A"], ["B"], ["C"], ["D"]]);
        let modes: Vec<&str> = rig
            .sent
            .iter()
            .filter_map(|batch| batch.mode.as_deref())
            .collect();
        assert_eq!(modes, ["plan", "default", "plan", "default"]);
        assert!(
            rig.sent
                .iter()
                .all(|batch| batch.kind == BatchKind::Replace)
        );
    }

    /// `delivery.test.ts:1303`: a message queued after an interrupt waits
    /// for the replacement turn to end.
    #[test]
    fn a_message_after_an_interrupt_waits_for_the_replacement_to_end() {
        let mut rig = Rig::running();
        rig.queue("A");
        rig.send(Behavior::Interrupt, "B");
        rig.queue("C");
        rig.tick(2000);
        assert_eq!(rig.ids(), [["A", "B"]]);
        rig.end_turn();
        assert_eq!(rig.ids(), [vec!["A", "B"], vec!["C"]]);
        assert_eq!(rig.sent[1].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:1317`: a steer enters the running turn at admission
    /// and carries what was queued before it.
    #[test]
    fn a_steer_enters_the_running_turn_with_the_queue_before_it() {
        let mut rig = Rig::running();
        rig.queue("report");
        rig.send(Behavior::Steer, "course-correction");
        assert_eq!(rig.ids(), [["report", "course-correction"]]);
        assert_eq!(rig.sent[0].kind, steer_into("t0"));
        assert_eq!(rig.binding("report"), Some((&key("t0"), How::Steered)));
        rig.end_turn();
        rig.tick(2000);
        assert_eq!(rig.sent.len(), 1);
    }

    /// `delivery.test.ts:1337`: a steer that misses the turn's end goes
    /// again with what it carries, as a new turn.
    #[test]
    fn a_steer_that_misses_the_turns_end_goes_again_with_what_it_carries() {
        let mut rig = Rig::running().scripted(|batch, run| {
            (matches!(batch.kind, BatchKind::Steer { .. }) && run.is_some()).then(|| {
                *run = None;
                Dispatch::TurnChanged
            })
        });
        rig.queue("report");
        rig.send(Behavior::Steer, "steer");
        assert_eq!(rig.ids(), [["report", "steer"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
        assert_eq!(rig.binding("report"), Some((&key("t1"), How::Started)));
        assert_eq!(rig.binding("steer"), Some((&key("t1"), How::Started)));
    }

    /// `delivery.test.ts:1381`: a message queued after a steer waits for the
    /// turn to end, as an idle batch of its own.
    #[test]
    fn a_message_after_a_steer_waits_for_the_turn_to_end() {
        let mut rig = Rig::running();
        rig.send(Behavior::Steer, "now");
        rig.queue("later");
        rig.tick(2000);
        assert_eq!(rig.ids(), [["now"]]);
        rig.end_turn();
        assert_eq!(rig.ids(), [["now"], ["later"]]);
        assert_eq!(rig.sent[1].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:1482`: an interrupt goes at admission however long
    /// other arrivals keep the window open, and fixes its prefix.
    #[test]
    fn an_interrupt_goes_at_admission_while_messages_keep_arriving() {
        let mut rig = Rig::running();
        rig.send(Behavior::Interrupt, "pause");
        assert_eq!(rig.flat(), ["pause"]);
        for i in 0..5 {
            rig.queue(&format!("report-{i}"));
            rig.tick(1900);
        }
        rig.send(Behavior::Interrupt, "pause-again");
        assert_eq!(
            rig.sent.last().map(|batch| batch.prompts.clone()),
            Some(vec![
                "report-0".into(),
                "report-1".into(),
                "report-2".into(),
                "report-3".into(),
                "report-4".into(),
                "pause-again".into(),
            ])
        );
        assert_eq!(
            rig.sent.last().map(|batch| batch.kind.clone()),
            Some(BatchKind::Replace)
        );
    }

    /// `delivery.test.ts:1688`: Stop holds what is queued until the agent's
    /// next prompt; held, it is not pending.
    #[test]
    fn stop_holds_the_queue_until_the_next_prompt() {
        let mut rig = Rig::running();
        rig.queue("go-ahead");
        rig.tick(2000);
        rig.stop();
        rig.tick(2000);
        rig.tick(60_000);
        assert!(rig.sent.is_empty());
        assert!(!rig.inbox.has_pending());
        assert_eq!(rig.inbox.phase(), Phase::Held);
        assert_eq!(rig.inbox.next_wake(), None);
        rig.queue("later");
        rig.tick(2000);
        assert_eq!(rig.ids(), [["go-ahead", "later"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:1796`: Stop holds an interrupt still waiting behind
    /// a start the provider had not answered; neither starts a turn, and
    /// neither is lost: both stay held while the next person's prompt runs
    /// alone, and go once its turn ends.
    #[test]
    fn stop_holds_an_interrupt_waiting_for_the_provider() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.send(Behavior::Interrupt, "second");
        assert_eq!(rig.flat(), ["first"]);
        rig.stop();
        rig.refuse("run was canceled before its turn started");
        rig.tick(2000);
        rig.tick(60_000);
        assert_eq!(rig.flat(), ["first"]);
        assert!(!rig.inbox.has_pending());
        assert!(rig.holds.is_empty(), "a Stop's refusal holds as a Stop");
        assert_eq!(rig.inbox.state("first"), held());
        rig.person("continue", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        rig.end_turn();
        let last = rig.sent.last().expect("sent");
        assert_eq!(
            (last.prompts.clone(), last.kind.clone()),
            (vec!["first".into(), "second".into()], BatchKind::Idle)
        );
    }

    /// `delivery.test.ts:1826`: a held interrupt is ordinary content once a
    /// later message releases the inbox.
    #[test]
    fn a_held_interrupt_waits_like_any_other_message() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.send(Behavior::Interrupt, "second");
        rig.stop();
        rig.refuse("run was canceled before its turn started");
        rig.queue("later");
        assert_eq!(rig.flat(), ["first"]);
        rig.tick(2000);
        let last = rig.sent.last().expect("sent");
        assert_eq!(last.prompts, ["first", "second", "later"]);
        assert_eq!(last.kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:1968`: an interrupt the provider had not admitted
    /// when Stop came stays held when a later message reopens the inbox,
    /// and goes with it as an idle batch.
    #[test]
    fn an_interrupt_not_admitted_at_stop_stays_held() {
        let mut rig = Rig::running();
        rig.hold_admission = true;
        rig.send(Behavior::Interrupt, "pause");
        rig.stop();
        rig.queue("later");
        rig.release_admission();
        assert!(rig.sent.is_empty());
        rig.tick(2000);
        assert_eq!(rig.ids(), [["pause", "later"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:1988`: messages whose starting turn a Stop canceled
    /// are kept, and go with the message that reopens the inbox.
    #[test]
    fn messages_whose_start_stop_canceled_are_kept() {
        let mut rig = Rig::idle();
        rig.hold_agents = true;
        rig.queue("report");
        rig.tick(2000);
        assert_eq!(rig.flat(), ["report"]);
        rig.stop();
        rig.queue("later");
        rig.refuse("run was canceled before its turn started");
        rig.tick(2000);
        assert_eq!(
            rig.sent.last().map(|batch| batch.prompts.clone()),
            Some(vec!["report".into(), "later".into()])
        );
        assert_eq!(
            rig.binding("report").map(|(_, how)| how),
            Some(How::Started)
        );
    }

    /// `delivery.test.ts:2045`: a step reserved before Stop releases nothing
    /// once the inbox reopens; the later interrupt carries the held prefix.
    #[test]
    fn a_step_reserved_before_stop_releases_nothing() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.queue("older");
        rig.tick(2000);
        rig.stop();
        rig.send(Behavior::Interrupt, "newer");
        rig.refuse("run was canceled before its turn started");
        assert_eq!(rig.ids()[1..], [["first", "older", "newer"]]);
        assert_eq!(rig.sent[1].kind, BatchKind::Replace);
    }

    /// `:2045`'s shape with the step Burrow can reserve before a Stop (an
    /// interrupt behind a start the provider holds): the step itself is
    /// void, so the provider is not even offered a batch of pre-Stop
    /// messages that `confirm` would then refuse.
    #[test]
    fn a_step_reserved_before_stop_sends_nothing_once_a_later_interrupt_reopens() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.send(Behavior::Interrupt, "second");
        rig.stop();
        rig.send(Behavior::Interrupt, "newer");
        rig.refuse("run was canceled before its turn started");
        assert_eq!(rig.ids()[1..], [["first", "second", "newer"]]);
        assert!(rig.declined.is_empty(), "{:?}", rig.declined);
    }

    /// `delivery.test.ts:2068`: when the message that reopened a held inbox
    /// is withdrawn, the inbox is held again; a person's prompt reopens it,
    /// and what it held goes after that prompt's turn.
    #[test]
    fn a_withdrawn_reopener_leaves_the_inbox_held() {
        let mut rig = Rig::running();
        rig.queue("older");
        rig.stop();
        rig.queue("update");
        assert_eq!(rig.inbox.phase(), Phase::Collecting);
        rig.input(Input::Withdraw("update".into()));
        assert_eq!(rig.end_of("update"), Some(&End::Withdrawn));
        assert_eq!(rig.inbox.phase(), Phase::Held);
        rig.tick(2000);
        rig.tick(60_000);
        assert!(rig.sent.is_empty());
        assert!(!rig.inbox.has_pending());
        rig.person("continue", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        rig.end_turn();
        assert_eq!(rig.ids(), [["older"]]);
    }

    /// The store's `withdraw` (`store.ts:55-58`, `delivery.ts:1431-1444`):
    /// once its batch is being sent (marked dispatching before the provider
    /// is called, `:607-614`), a prompt is `already_dispatching` and cannot
    /// be withdrawn; the batch goes whole. Claimed, the same.
    #[test]
    fn a_prompt_whose_batch_is_being_sent_cannot_be_withdrawn() {
        let mut rig = Rig::idle();
        rig.hold_admission = true;
        rig.queue("peer");
        rig.queue("digest");
        rig.tick(2000);
        rig.input(Input::Withdraw("digest".into()));
        assert_eq!(rig.end_of("digest"), None);
        rig.release_admission();
        assert_eq!(rig.ids(), [["peer", "digest"]]);

        let mut rig = Rig::idle();
        rig.hold_agents = true;
        rig.queue("claimed");
        rig.tick(2000);
        rig.input(Input::Withdraw("claimed".into()));
        assert_eq!(rig.end_of("claimed"), None);
        rig.accept();
        assert_eq!(rig.bound_ids(), ["claimed"]);
    }

    /// An answer for a step that is not in flight is ignored, and
    /// `confirm` says no to it.
    #[test]
    fn a_stale_answer_is_ignored() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        let step = rig.inbox.in_flight().expect("in flight");
        assert!(!rig.inbox.confirm(step + 1));
        let effects = rig.inbox.on(
            Input::Dispatched {
                step: step + 1,
                result: Dispatch::Failed("stale".into()),
            },
            &rig.facts(),
            rig.now,
        );
        assert!(effects.is_empty());
        rig.accept();
        assert_eq!(rig.bound_ids(), ["first"]);
    }

    /// Where Burrow's dispatch can say what Paseo's cannot: an urgent batch
    /// planned for an idle agent that finds a run appeared is planned again
    /// as a steer into that run, and a `Stopped` the inbox did not see a
    /// Stop for hands back without rejecting or holding.
    #[test]
    fn a_busy_urgent_batch_is_planned_again_and_stopped_hands_back() {
        let first = Rc::new(Cell::new(true));
        let script = first.clone();
        let mut rig = Rig::idle().scripted(move |batch, run| {
            (script.get() && batch.kind == BatchKind::Idle).then(|| {
                script.set(false);
                *run = Some(key("appeared"));
                Dispatch::Busy
            })
        });
        rig.send(Behavior::Steer, "steer");
        assert_eq!(rig.sent[0].kind, steer_into("appeared"));
        assert_eq!(rig.binding("steer"), Some((&key("appeared"), How::Steered)));

        let mut rig =
            Rig::running().scripted(|batch, _| (batch.lead == "m").then_some(Dispatch::Stopped));
        rig.queue("m");
        rig.end_turn();
        assert_eq!(rig.end_of("m"), None);
        assert_eq!(rig.inbox.state("m"), queued());
        assert!(rig.holds.is_empty());
    }

    // ---- people's prompts run alone (0.19) ----

    /// `delivery.test.ts:1645`: a person's prompt runs alone without taking
    /// the queue ahead of it, which goes once its turn has ended.
    #[test]
    fn a_persons_prompt_runs_alone_and_the_queue_goes_after_its_turn() {
        let mut rig = Rig::running();
        rig.queue("go-ahead");
        rig.tick(2000);
        rig.person("pause it", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        assert_eq!(rig.batches[0].kind, BatchKind::Replace);
        assert!(rig.inbox.has_pending());
        assert!(rig.sent.is_empty());
        rig.end_turn();
        assert_eq!(rig.ids(), [["go-ahead"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:1662`: a person's prompt is untouched when nothing
    /// is queued, and a command goes alone; what was queued waits on.
    #[test]
    fn a_persons_command_travels_alone() {
        let mut rig = Rig::running();
        rig.person("hello", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        rig.queue("report");
        rig.tick(2000);
        rig.person("/compact", "person-2");
        assert_eq!(rig.carried("person-2"), ["person-2"]);
        assert!(rig.inbox.has_pending());
        rig.end_turn();
        assert_eq!(rig.flat(), ["report"]);
    }

    /// `delivery.test.ts:1676`: what is queued survives a person's prompt
    /// that fails to send.
    #[test]
    fn the_queue_survives_a_persons_prompt_that_fails_to_send() {
        let mut rig = Rig::running().scripted(|batch, _| {
            (batch.lead == "person-1")
                .then(|| Dispatch::Failed("provider refused the prompt".into()))
        });
        rig.queue("report");
        rig.tick(2000);
        rig.person("hello", "person-1");
        assert_eq!(
            rig.end_of("person-1"),
            Some(&End::Rejected {
                error: "provider refused the prompt".into()
            })
        );
        assert!(rig.holds.is_empty(), "a person's failure holds nothing");
        assert!(rig.inbox.has_pending());
        rig.end_turn();
        assert_eq!(rig.flat(), ["report"]);
    }

    /// `delivery.test.ts:1711` and `:3372`: a person's prompt after a Stop
    /// runs alone and reopens what the Stop held, which goes after its turn.
    #[test]
    fn a_persons_prompt_after_stop_runs_alone_and_reopens_what_it_held() {
        let mut rig = Rig::running();
        rig.admit(notice("held-notice"), Behavior::Queue);
        rig.queue("go-ahead");
        rig.stop();
        assert_eq!(rig.inbox.phase(), Phase::Held);
        rig.person("continue", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        assert!(rig.sent.is_empty());
        assert_eq!(rig.inbox.phase(), Phase::Waiting);
        assert_eq!(rig.inbox.state("go-ahead"), queued(), "no longer held");
        rig.end_turn();
        assert_eq!(rig.ids(), [["held-notice", "go-ahead"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
    }

    /// A person's command does not reopen what a Stop holds (`:1409`).
    #[test]
    fn a_persons_command_after_stop_leaves_the_inbox_held() {
        let mut rig = Rig::running();
        rig.queue("go-ahead");
        rig.stop();
        rig.person("/compact", "person-1");
        assert_eq!(rig.inbox.phase(), Phase::Held);
        rig.end_turn();
        rig.tick(60_000);
        assert!(rig.sent.is_empty());
        assert_eq!(rig.inbox.state("go-ahead"), held());
    }

    /// `delivery.test.ts:1735`: a person's prompt leaves older queued
    /// messages where they are, in its place behind the start the provider
    /// is still answering.
    #[test]
    fn a_persons_prompt_leaves_older_messages_queued() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.queue("older");
        rig.person("stop and wait", "person-1");
        rig.queue("newer");
        rig.accept();
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        rig.tick(2000);
        rig.end_turn();
        assert_eq!(rig.ids(), [vec!["first"], vec!["older", "newer"]]);
    }

    /// `delivery.test.ts:1754`: an interrupt sent after a person's prompt
    /// goes after it, and carries what was queued ahead of it.
    #[test]
    fn an_interrupt_after_a_persons_prompt_carries_the_queue_ahead_of_it() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.queue("older");
        rig.person("stop and wait", "person-1");
        rig.send(Behavior::Interrupt, "newer");
        rig.accept();
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        assert_eq!(rig.ids(), [vec!["first"], vec!["older", "newer"]]);
        assert_eq!(rig.sent[1].kind, BatchKind::Replace);
    }

    /// `delivery.test.ts:1772`: a queue step in line picks up an interrupt
    /// sent after a person's prompt, and a message after that waits for
    /// the turn. Paseo's step is lined up through an out-of-band offer;
    /// Burrow's is the interrupt's own, and the order is the same.
    #[test]
    fn an_interrupt_after_a_persons_prompt_follows_it() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.queue("older");
        rig.tick(2000);
        rig.person("stop and wait", "person-1");
        rig.send(Behavior::Interrupt, "newer");
        rig.queue("newest");
        rig.accept();
        assert_eq!(rig.received, ["first", "person-1", "older", "newer"]);
        rig.tick(2000);
        rig.end_turn();
        assert_eq!(
            rig.received,
            ["first", "person-1", "older", "newer", "newest"]
        );
    }

    /// `delivery.test.ts:1848`: a person's prompt the provider refuses
    /// leaves a Stop-held queue held, and a later interrupt carries it.
    /// (Paseo's prompt is refused when its turn fails to start; Burrow's
    /// fails at dispatch, which is where the cell learns of it.)
    #[test]
    fn a_refused_persons_prompt_leaves_a_held_queue_held() {
        let mut rig = Rig::running().scripted(|batch, _| {
            (batch.lead == "person-1")
                .then(|| Dispatch::Failed("provider rejected the turn".into()))
        });
        rig.queue("report");
        rig.stop();
        rig.person("hello", "person-1");
        assert!(matches!(rig.end_of("person-1"), Some(End::Rejected { .. })));
        assert!(rig.sent.is_empty());
        assert_eq!(rig.inbox.phase(), Phase::Held);
        assert_eq!(rig.inbox.state("report"), held());
        rig.send(Behavior::Interrupt, "pause");
        assert_eq!(rig.ids(), [["report", "pause"]]);
    }

    /// `delivery.test.ts:1884`: a person's text that starts with a path is
    /// plain text, and runs alone like any person's prompt; commands too.
    #[test]
    fn a_path_is_plain_text_and_runs_alone() {
        assert!(!is_command(
            "/tmp/build.log is stale. Wait for my next prompt."
        ));
        for command in ["/compact", "  /goal pause", "/review focus on tests"] {
            assert!(is_command(command), "{command}");
        }
        for text in ["/", "//compact", "hello /compact", ""] {
            assert!(!is_command(text), "{text}");
        }
        let mut rig = Rig::running();
        rig.queue("go-ahead");
        rig.tick(2000);
        rig.person(
            "/tmp/build.log is stale. Wait for my next prompt.",
            "person-1",
        );
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        assert!(rig.inbox.has_pending());
        rig.queue("report");
        rig.tick(2000);
        for (i, command) in ["/compact", "  /goal pause", "/review focus on tests"]
            .iter()
            .enumerate()
        {
            let id = format!("person-2{i}");
            rig.person(command, &id);
            assert_eq!(rig.carried(&id), [id.as_str()]);
        }
        assert!(rig.inbox.has_pending());
        rig.end_turn();
        assert_eq!(rig.ids(), [["go-ahead", "report"]]);
    }

    /// `delivery.test.ts:1942`: an interrupt keeps its place ahead of a
    /// later person's prompt, which then runs alone after it. (Paseo's
    /// out-of-band queue step in this test changes nothing.)
    #[test]
    fn an_interrupt_keeps_its_place_ahead_of_a_later_persons_prompt() {
        let mut rig = Rig::running();
        rig.hold_agents = true;
        rig.send(Behavior::Interrupt, "first");
        rig.queue("older");
        rig.tick(2000);
        rig.send(Behavior::Interrupt, "pause");
        rig.person("carry on", "person-1");
        rig.accept();
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        let last = rig.sent.last().expect("sent");
        assert_eq!(
            (last.prompts.clone(), last.kind.clone()),
            (vec!["older".into(), "pause".into()], BatchKind::Replace)
        );
        assert_eq!(rig.received, ["first", "older", "pause", "person-1"]);
    }

    /// `delivery.test.ts:3252`: a person's steer or interrupt takes neither
    /// a queued notice nor a person's queued prompt along; both go, in
    /// order, after the turn.
    #[test]
    fn a_persons_steer_or_interrupt_takes_nothing_queued_along() {
        for urgency in [Urgency::Steer, Urgency::Interrupt] {
            let mut rig = Rig::running();
            rig.admit(notice("notice-1"), Behavior::Queue);
            rig.human("User follow-up queued", "user-q1");
            rig.tick(2000);
            rig.person_with("Focus on auth.ts first", "direct-1", urgency);
            assert_eq!(rig.carried("direct-1"), ["direct-1"], "{urgency:?}");
            let expected = match urgency {
                Urgency::Steer => How::Steered,
                Urgency::Interrupt => How::Replaced,
            };
            let how = rig.binding("direct-1").map(|(_, how)| how);
            assert_eq!(how, Some(expected));
            assert!(rig.sent.is_empty(), "{urgency:?}");
            rig.end_turn();
            assert_eq!(rig.ids(), [["notice-1", "user-q1"]], "{urgency:?}");
            assert_eq!(rig.sent[0].kind, BatchKind::Idle);
        }
    }

    /// `sendDirect` (`delivery.ts:1403-1407`): a person's prompt is sent
    /// once. A steer whose turn changed under it, or an interrupt that could
    /// not cut its turn off, fails; it is not sent again, into or over a
    /// turn it was not sent for. Only a plan that went stale before anything
    /// was sent is made again.
    #[test]
    fn a_persons_prompt_that_fails_is_not_sent_again() {
        let cases = [
            (Urgency::Steer, Dispatch::TurnChanged, TURN_CHANGED),
            (Urgency::Interrupt, Dispatch::Busy, STILL_RUNNING),
        ];
        for (urgency, answer, error) in cases {
            let sends = Rc::new(Cell::new(0));
            let counted = sends.clone();
            let mut rig = Rig::running().scripted(move |batch, _| {
                (batch.lead == "person-1").then(|| {
                    counted.set(counted.get() + 1);
                    answer.clone()
                })
            });
            rig.person_with("listen", "person-1", urgency);
            assert_eq!(sends.get(), 1, "{urgency:?}: sent again");
            let rejected = End::Rejected {
                error: error.into(),
            };
            assert_eq!(rig.end_of("person-1"), Some(&rejected));
            assert!(rig.bound.is_empty());
        }

        // Planned for a turn that ended before anything was sent: planned
        // again, for what runs now.
        let mut rig = Rig::running();
        rig.hold_admission = true;
        rig.person_with("then", "person-2", Urgency::Steer);
        rig.run = Some(key("other"));
        rig.release_admission();
        let steered = Some((&key("other"), How::Steered));
        assert_eq!(rig.binding("person-2"), steered);
    }

    /// `delivery.test.ts:3788`: a person's prompt clears what a Stop held,
    /// even after a later message took the inbox out of `Held`.
    #[test]
    fn a_persons_prompt_clears_lingering_held_flags() {
        let mut rig = Rig::running();
        rig.queue("pre-stop");
        rig.stop();
        assert_eq!(rig.inbox.phase(), Phase::Held);
        rig.queue("post-stop");
        assert_eq!(rig.inbox.phase(), Phase::Collecting);
        rig.person("direct resume", "direct-1");
        for id in ["pre-stop", "post-stop"] {
            assert_eq!(rig.inbox.state(id), queued(), "{id}");
        }
        rig.end_turn();
        rig.tick(2000);
        assert_eq!(rig.ids(), [["pre-stop", "post-stop"]]);
    }

    // ---- a person's queued prompts (0.19) ----

    /// `delivery.test.ts:2092` and `:2139`: a person's queued prompt skips
    /// the quiet window: on an idle agent it starts a turn now, on a busy
    /// one it waits for the turn's end, however long, and goes then.
    #[test]
    fn a_persons_queued_prompt_skips_the_quiet_window() {
        let mut rig = Rig::idle();
        rig.human("Approve decision D4", "user-1");
        assert_eq!(rig.ids(), [["user-1"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);

        let mut rig = Rig::running();
        rig.human("Approve decision D4", "user-1");
        rig.tick(10_000);
        assert!(rig.sent.is_empty());
        rig.end_turn();
        assert_eq!(rig.ids(), [["user-1"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
    }

    /// The daemon's own prompt (a schedule's) is a person's queued prompt
    /// to these rules (design-031 §1.6): no quiet window, and it waits for
    /// a running turn to end.
    #[test]
    fn the_daemons_own_prompt_skips_the_quiet_window_too() {
        let schedule = |id: &str| Prompt {
            from: Sender::System,
            unarchive: false,
            ..agent(id)
        };
        let mut rig = Rig::idle();
        rig.admit(schedule("schedule"), Behavior::Queue);
        assert_eq!(rig.ids(), [["schedule"]]);

        let mut rig = Rig::running();
        rig.admit(schedule("schedule"), Behavior::Queue);
        rig.tick(2000);
        assert!(rig.sent.is_empty());
        rig.end_turn();
        assert_eq!(rig.ids(), [["schedule"]]);
    }

    /// `delivery.test.ts:2197`: a person's and agents' queued prompts keep
    /// their order in one batch; withdrawing the agent's leaves the
    /// person's.
    #[test]
    fn queued_prompts_of_people_and_agents_keep_their_order() {
        let mut rig = Rig::running();
        rig.human("First user decision", "user-1");
        rig.queue("agent-1-msg");
        rig.human("Second user decision", "user-2");
        rig.input(Input::Withdraw("agent-1-msg".into()));
        assert_eq!(rig.end_of("agent-1-msg"), Some(&End::Withdrawn));
        rig.end_turn();
        assert_eq!(rig.ids(), [["user-1", "user-2"]]);
    }

    /// `delivery.test.ts:2256` and `:2275`: a person's direct prompt does
    /// not take a person's queued prompt along; a Stop holds that one, and
    /// the direct prompt after it reopens it.
    #[test]
    fn a_persons_queued_prompt_waits_for_the_direct_ones_turn() {
        let mut rig = Rig::running();
        rig.human("First queued user message", "queued-user");
        rig.person("Urgent follow-up", "direct-user");
        assert_eq!(rig.carried("direct-user"), ["direct-user"]);
        rig.end_turn();
        assert_eq!(rig.ids(), [["queued-user"]]);

        let mut rig = Rig::running();
        rig.human("Queued before stop", "queued-user");
        rig.stop();
        rig.end_turn();
        rig.tick(10_000);
        assert!(rig.sent.is_empty());
        assert!(!rig.inbox.has_pending());
        rig.person("Resume now", "person-after-stop");
        rig.end_turn();
        assert_eq!(rig.ids(), [["queued-user"]]);
    }

    /// `delivery.test.ts:2298`: a person's queued slash command goes alone,
    /// in its place, between the turns of what is around it.
    #[test]
    fn a_persons_queued_command_goes_alone_in_its_place() {
        let mut rig = Rig::running();
        rig.human("First note", "u1");
        rig.human("/review", "u2");
        rig.human("Third note", "u3");
        rig.end_turn();
        assert_eq!(rig.ids(), [["u1"]]);
        rig.end_turn();
        assert_eq!(rig.ids(), [["u1"], ["u2"]]);
        rig.end_turn();
        assert_eq!(rig.ids(), [["u1"], ["u2"], ["u3"]]);
    }

    // ---- agents' steers and notices (0.19) ----

    /// `delivery.test.ts:3409`: notices that steer wait out the quiet
    /// window together, and go as one steer.
    #[test]
    fn notices_that_steer_batch_in_the_quiet_window() {
        let mut rig = Rig::running();
        rig.admit(notice("finish-1"), Behavior::Steer);
        rig.tick(500);
        assert!(rig.sent.is_empty());
        rig.admit(notice("finish-2"), Behavior::Steer);
        rig.tick(999);
        assert!(rig.sent.is_empty());
        rig.tick(1);
        assert_eq!(rig.ids(), [["finish-1", "finish-2"]]);
        assert_eq!(rig.sent[0].kind, steer_into("t0"));
    }

    /// `delivery.test.ts:3442`: an agent's steer and a notice's carry the
    /// agents' queued messages before them into the running turn, and leave
    /// a person's queued prompt for the turn's end.
    #[test]
    fn an_agents_steer_leaves_a_persons_queued_prompt_in_place() {
        let mut rig = Rig::running();
        rig.human("Wait until turn finishes", "human-q1");
        rig.queue("agent-q1");
        rig.admit(notice("finish-1"), Behavior::Steer);
        rig.tick(2000);
        assert_eq!(rig.ids(), [["agent-q1", "finish-1"]]);
        assert_eq!(rig.sent[0].kind, steer_into("t0"));
        assert_eq!(rig.inbox.ids(), ["human-q1"]);
        rig.end_turn();
        assert_eq!(rig.ids(), [vec!["agent-q1", "finish-1"], vec!["human-q1"]]);
        assert_eq!(rig.sent[1].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:3649`: an agent's interrupt replaces the running
    /// turn and leaves a person's queued prompt for the turn's end.
    #[test]
    fn an_agents_interrupt_leaves_a_persons_queued_prompt_in_place() {
        let mut rig = Rig::running();
        rig.human("Wait for turn end", "human-q1");
        rig.send(Behavior::Interrupt, "agent-int");
        assert_eq!(rig.ids(), [["agent-int"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Replace);
        assert_eq!(rig.inbox.ids(), ["human-q1"]);
        rig.end_turn();
        assert_eq!(rig.ids(), [["agent-int"], ["human-q1"]]);
        assert_eq!(rig.sent[1].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:3490` (S5 of design-030): on a provider that
    /// cannot steer, an agent's steer and a notice's wait for the turn's
    /// end instead of interrupting it. (Admission already queues such a
    /// steer, `receipt::resolve`; this is the inbox's own check, for a
    /// steer released into a turn that cannot take it.)
    #[test]
    fn a_steer_a_provider_cannot_take_waits_for_the_turns_end() {
        let mut rig = Rig::running();
        rig.can_steer = false;
        rig.admit(notice("finish-acp"), Behavior::Steer);
        rig.send(Behavior::Steer, "agent-steer");
        rig.tick(10_000);
        assert!(rig.sent.is_empty(), "{:?}", rig.sent);
        assert_eq!(rig.inbox.state("agent-steer"), queued(), "no urgency left");
        assert_eq!(rig.run, Some(key("t0")), "the turn runs on");
        rig.end_turn();
        assert_eq!(rig.ids(), [["finish-acp", "agent-steer"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:3512`: a steer the running turn will not take
    /// (`AgentTurnBusyError`) loses its urgency and waits for the turn's
    /// end, and the inbox is not held; a dispatch that then fails holds it,
    /// and so does a failed one after a later message reopened it; a
    /// promotion sends what it holds.
    #[test]
    fn a_steer_the_turn_will_not_take_waits_and_a_failure_holds() {
        let mode = Rc::new(Cell::new("busy"));
        let script = mode.clone();
        let mut rig = Rig::running().scripted(move |_, _| match script.get() {
            "busy" => Some(Dispatch::Busy),
            "failed" => Some(Dispatch::Failed("turn/steer RPC rejected".into())),
            _ => None,
        });
        rig.send(Behavior::Steer, "steer-1");
        assert_eq!(rig.inbox.state("steer-1"), queued());
        assert_eq!(rig.inbox.phase(), Phase::Waiting);
        assert!(rig.holds.is_empty());

        mode.set("failed");
        rig.end_turn();
        assert_eq!(rig.holds, ["turn/steer RPC rejected"]);
        assert_eq!(rig.inbox.state("steer-1"), held());

        rig.send(Behavior::Steer, "msg-2");
        assert_eq!(rig.holds.len(), 2, "the reopened inbox failed again");
        assert_eq!(rig.inbox.phase(), Phase::Held);

        mode.set("ok");
        assert_eq!(rig.promote("msg-2", Urgency::Steer), Promotion::Promoted);
        assert_eq!(rig.ids(), [["steer-1", "msg-2"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle, "nothing ran to steer");
    }

    /// `delivery.test.ts:3601`: Send now on a provider that cannot steer
    /// still replaces the running turn: a promoted steer may.
    #[test]
    fn a_promoted_steer_replaces_a_turn_that_cannot_be_steered() {
        let mut rig = Rig::running();
        rig.can_steer = false;
        rig.human("User queued prompt", "human-q1");
        // A steer for a turn its provider cannot steer is admitted queued
        // (`:1263-1267`, `receipt::resolve`).
        rig.admit(notice("finish-q1"), Behavior::Queue);
        rig.tick(2000);
        assert!(rig.sent.is_empty());
        assert_eq!(rig.promote("human-q1", Urgency::Steer), Promotion::Promoted);
        assert_eq!(rig.ids(), [["human-q1"]]);
        assert_eq!(
            rig.sent[0].kind,
            BatchKind::Steer {
                expected: key("t0"),
                replace: true
            }
        );
        let how = |rig: &Rig, id: &str| rig.binding(id).map(|(_, how)| how);
        assert_eq!(how(&rig, "human-q1"), Some(How::Replaced));
        assert_eq!(
            rig.promote("finish-q1", Urgency::Steer),
            Promotion::Promoted
        );
        assert_eq!(rig.ids(), [["human-q1"], ["finish-q1"]]);
        assert_eq!(how(&rig, "finish-q1"), Some(How::Replaced));
    }

    /// `delivery.test.ts:3326`, and the store's `promote`: a promotion
    /// releases a held prompt with everything before it, at once, and the
    /// inbox is no longer held, so what comes after goes after that turn; a
    /// prompt a batch has is already dispatching, and one not here is not
    /// found.
    #[test]
    fn promote_releases_a_prompt_and_everything_before_it() {
        let mut rig = Rig::running();
        rig.queue("a");
        rig.admit(notice("notice-stop"), Behavior::Queue);
        rig.queue("c");
        rig.stop();
        assert_eq!(
            rig.promote("notice-stop", Urgency::Steer),
            Promotion::Promoted
        );
        assert_eq!(rig.ids(), [["a", "notice-stop"]]);
        assert_eq!(rig.inbox.state("c"), held(), "only the prefix is promoted");
        assert_eq!(rig.promote("missing", Urgency::Steer), Promotion::NotFound);
        rig.end_turn();
        assert_eq!(rig.ids(), [vec!["a", "notice-stop"], vec!["c"]]);

        let mut rig = Rig::idle();
        rig.hold_agents = true;
        rig.queue("taken");
        rig.tick(2000);
        assert_eq!(
            rig.promote("taken", Urgency::Interrupt),
            Promotion::AlreadyDispatching
        );
    }

    /// `delivery.test.ts:3684`: a notice's steer after a person's queued
    /// prompt keeps the inbox `Waiting`, so the turn's end releases the
    /// person's prompt at once, and the notice goes after it (its mode
    /// differs).
    #[test]
    fn a_notice_after_a_waiting_persons_prompt_does_not_overtake_it() {
        let mut rig = Rig::running();
        let human = Prompt {
            mode: Some("plan".into()),
            ..said("Human waits in plan mode", "human-q1")
        };
        rig.admit(human, Behavior::Queue);
        let finished = Prompt {
            mode: Some("bypassPermissions".into()),
            ..notice("finish-1")
        };
        rig.admit(finished, Behavior::Steer);
        assert_eq!(rig.inbox.phase(), Phase::Waiting);
        rig.tick(200);
        rig.end_turn();
        assert_eq!(rig.ids(), [["human-q1"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Idle);
        rig.end_turn();
        assert_eq!(rig.ids(), [["human-q1"], ["finish-1"]]);
        assert_eq!(rig.sent[1].kind, BatchKind::Idle);
    }

    /// `delivery.test.ts:3807`: notices behind a person's queued prompt keep
    /// extending the quiet window, and the cap still closes it: they steer
    /// into the running turn, and the person's prompt stays.
    #[test]
    fn notices_behind_a_persons_queued_prompt_honor_the_cap() {
        let mut rig = Rig::running();
        rig.human("Human waits", "human-q1");
        let mut ids = Vec::new();
        // One every 0.7 s keeps the 1 s window open; the cap closes it at
        // 10 s, after the fifteenth.
        for i in 1..=15 {
            assert!(rig.sent.is_empty(), "released before the cap");
            let id = format!("finish-{i}");
            rig.admit(notice(&id), Behavior::Steer);
            ids.push(id);
            rig.tick(700);
        }
        let all: Vec<&str> = ids.iter().map(String::as_str).collect();
        assert_eq!(rig.ids(), [all]);
        assert_eq!(rig.sent[0].kind, steer_into("t0"));
        assert_eq!(rig.inbox.ids(), ["human-q1"]);
    }

    // ---- every short interleaving ----

    #[derive(Clone, Copy, Debug)]
    enum Act {
        Queue,
        Steer,
        Interrupt,
        Person,
        Stop,
        EndTurn,
        Tick,
        Hold,
        Answer,
    }

    fn interleavings(acts: &[Act], length: u32, mut each: impl FnMut(&[Act])) {
        let n = acts.len();
        for scenario in 0..n.pow(length) {
            let mut rest = scenario;
            let script: Vec<Act> = (0..length)
                .map(|_| {
                    let act = acts[rest % n];
                    rest /= n;
                    act
                })
                .collect();
            each(&script);
        }
    }

    /// No prompt is in two places: each admitted prompt is in the inbox,
    /// bound, or ended, exactly once.
    fn check_places(rig: &Rig, admitted: &[MessageId], script: &[Act]) {
        let mut places: HashMap<&str, usize> = HashMap::new();
        let found = rig
            .inbox
            .ids()
            .into_iter()
            .chain(rig.bound.iter().map(|(id, ..)| id.as_str()))
            .chain(rig.ended.iter().map(|(id, _)| id.as_str()));
        for id in found {
            *places.entry(id).or_default() += 1;
        }
        for id in admitted {
            assert_eq!(places.remove(id.as_str()), Some(1), "{id} in {script:?}");
        }
        assert!(places.is_empty(), "{places:?} in {script:?}");
    }

    /// Windows close, turns end, and a last prompt reopens whatever a Stop
    /// still holds, which goes after its turn (`:1536-1544`).
    fn drain(rig: &mut Rig, admitted: &mut Vec<MessageId>) {
        for _ in 0..4 {
            rig.tick(2000);
            rig.end_turn();
        }
        rig.person("last", "last");
        admitted.push("last".into());
        rig.end_turn();
        rig.tick(2000);
    }

    fn act(rig: &mut Rig, act: Act, step: usize, admitted: &mut Vec<MessageId>) {
        let id = format!("m{step}");
        match act {
            Act::Queue => admitted.push(rig.send(Behavior::Queue, &id)),
            Act::Steer => admitted.push(rig.send(Behavior::Steer, &id)),
            Act::Interrupt => admitted.push(rig.send(Behavior::Interrupt, &id)),
            Act::Person => {
                rig.person(&id, &id);
                admitted.push(id);
            }
            Act::Stop => rig.stop(),
            Act::EndTurn => rig.end_turn(),
            Act::Tick => rig.tick(2000),
            Act::Hold | Act::Answer => unreachable!("handled by the slow search"),
        }
    }

    /// Splits `ids` into the agents' and the people's, keeping the order.
    fn by_sender<'a>(
        rig: &Rig,
        ids: impl Iterator<Item = &'a str>,
    ) -> (Vec<&'a str>, Vec<&'a str>) {
        ids.partition(|id| !rig.people.iter().any(|person| person == id))
    }

    /// The order the provider got the prompts in, counting each where it
    /// last arrived (a refused batch goes again).
    fn arrivals(rig: &Rig) -> Vec<&str> {
        let received = &rig.received;
        (received.iter().enumerate())
            .filter(|(i, id)| received.iter().rposition(|other| other == *id) == Some(*i))
            .map(|(_, id)| id.as_str())
            .collect()
    }

    /// `delivery.test.ts:1514`: for every interleaving of five of queue,
    /// steer, interrupt, person, stop, end and tick with an instant
    /// provider, the provider gets every queued prompt once, in admission
    /// order, and every person's prompt once, in order, alone; nothing is
    /// left. The rig checks that one batch at most is in flight and that a
    /// held inbox sends nothing; no prompt is ever in two places.
    #[test]
    fn every_short_interleaving_delivers_in_admission_order() {
        use Act::*;
        interleavings(
            &[Queue, Steer, Interrupt, Person, Stop, EndTurn, Tick],
            5,
            |script| {
                let mut rig = Rig::running();
                let mut admitted = Vec::new();
                for (step, &each) in script.iter().enumerate() {
                    act(&mut rig, each, step, &mut admitted);
                    check_places(&rig, &admitted, script);
                }
                drain(&mut rig, &mut admitted);
                check_places(&rig, &admitted, script);
                let got = by_sender(&rig, arrivals(&rig).into_iter());
                let sent = by_sender(&rig, admitted.iter().map(String::as_str));
                assert_eq!(got, sent, "{script:?}");
                assert_eq!(rig.received.len(), admitted.len(), "{script:?}");
                for person in &rig.people {
                    assert_eq!(rig.carried(person), [person.as_str()], "{script:?}");
                }
                assert!(rig.ended.is_empty(), "{script:?}");
                assert!(rig.holds.is_empty(), "{script:?}");
                assert!(rig.declined.is_empty(), "{script:?}");
                assert!(
                    !rig.inbox.has_pending() && rig.inbox.ids().is_empty(),
                    "{script:?}"
                );
            },
        );
    }

    /// `delivery.test.ts:1559`: the same with a provider that is slow to
    /// answer (hold, answer), and a Stop that cancels a start the provider
    /// holds. After a Stop, no queue batch carries only messages from
    /// before it, unless a person's prompt reopened the inbox since; a
    /// refused batch goes again, so each prompt counts where it last
    /// arrived; nothing is lost or dropped.
    #[test]
    fn every_short_interleaving_keeps_order_and_stop_with_a_slow_provider() {
        use Act::*;
        interleavings(
            &[Queue, Interrupt, Person, Stop, Tick, Hold, Answer],
            5,
            |script| {
                let mut rig = Rig::running();
                let mut admitted = Vec::new();
                let mut admitted_at: HashMap<MessageId, usize> = HashMap::new();
                let mut last_stop: Option<usize> = None;
                let mut stopped_while_held = false;
                let mut checked = 0;
                let answer = |rig: &mut Rig, stopped_while_held: &mut bool| {
                    // A turn Stop canceled while it was starting never starts.
                    if std::mem::take(stopped_while_held) {
                        rig.refuse("run was canceled");
                    } else {
                        rig.accept();
                    }
                };
                let check_stop =
                    |rig: &Rig,
                     checked: &mut usize,
                     last_stop: Option<usize>,
                     admitted_at: &HashMap<MessageId, usize>| {
                        for batch in &rig.sent[*checked..] {
                            let newest = batch
                                .prompts
                                .iter()
                                .filter_map(|id| admitted_at.get(id))
                                .max();
                            if let Some(stop) = last_stop {
                                assert!(newest > Some(&stop), "{script:?}: {batch:?}");
                            }
                        }
                        *checked = rig.sent.len();
                    };
                for (step, &each) in script.iter().enumerate() {
                    match each {
                        Hold => rig.hold_agents = true,
                        Answer => answer(&mut rig, &mut stopped_while_held),
                        Stop => {
                            last_stop = Some(step);
                            stopped_while_held = rig.hold_agents;
                            rig.stop();
                        }
                        other => {
                            // A person's prompt reopens a held inbox, so what
                            // it held may go after it.
                            if matches!(other, Person) {
                                last_stop = None;
                            }
                            let before = admitted.len();
                            act(&mut rig, other, step, &mut admitted);
                            if admitted.len() > before {
                                admitted_at.insert(format!("m{step}"), step);
                            }
                        }
                    }
                    check_stop(&rig, &mut checked, last_stop, &admitted_at);
                    check_places(&rig, &admitted, script);
                }
                answer(&mut rig, &mut stopped_while_held);
                check_stop(&rig, &mut checked, last_stop, &admitted_at);
                drain(&mut rig, &mut admitted);
                check_places(&rig, &admitted, script);
                let got = by_sender(&rig, arrivals(&rig).into_iter());
                let sent = by_sender(&rig, admitted.iter().map(String::as_str));
                assert_eq!(got, sent, "{script:?}");
                // A refused start is a Stop's, or holds what it carried: it
                // drops nothing.
                assert!(rig.ended.is_empty(), "{script:?}: {:?}", rig.ended);
                assert_eq!(rig.bound.len(), admitted.len(), "{script:?}");
                assert!(rig.declined.is_empty(), "{script:?}");
                assert!(
                    !rig.inbox.has_pending() && rig.inbox.ids().is_empty(),
                    "{script:?}"
                );
            },
        );
    }

    // ---- what the cell needs beyond Paseo's calls ----

    /// `delivery.test.ts:1988`, as Burrow has it: the prompt was bound to
    /// its turn when the turn began, a Stop canceled the turn before the
    /// CLI said it started, and the cell hands the prompt back. It is held,
    /// ahead of what came since, and goes with it.
    #[test]
    fn prompts_a_stopped_start_hands_back_go_first_with_what_reopens_the_inbox() {
        let mut rig = Rig::idle();
        rig.queue("report");
        rig.tick(2000);
        assert_eq!(rig.ids(), [["report"]]);
        // Stop, with the inbox empty: nothing to hold. Then a later message.
        rig.input(Input::Stop);
        rig.queue("later");
        rig.run = None;
        let back = rig
            .inbox
            .restore(vec![agent("report")], &rig.facts(), rig.now);
        rig.apply(back);
        assert_eq!(rig.inbox.state("report"), held());
        rig.tick(2000);
        assert_eq!(rig.ids(), [vec!["report"], vec!["report", "later"]]);
    }

    /// Gemini's M4 review, finding 2: a prompt handed back from a canceled
    /// start keeps the `seq` it was admitted with, so a client that orders
    /// the synced queue by `seq` (`AgentQueueCollection`) shows it ahead of
    /// what came since, as it goes.
    #[test]
    fn a_prompt_handed_back_keeps_its_seq() {
        let mut rig = Rig::idle();
        rig.queue("report");
        rig.tick(2000);
        assert_eq!(rig.bound_ids(), ["report"]);
        rig.input(Input::Stop);
        rig.queue("later");
        rig.run = None;
        let back = rig
            .inbox
            .restore(vec![agent("report")], &rig.facts(), rig.now);
        rig.apply(back);
        let seqs: Vec<(String, u64)> = (rig.inbox.waiting())
            .map(|waiting| (waiting.prompt.id.clone(), waiting.seq))
            .collect();
        assert_eq!(seqs, [("report".to_string(), 1), ("later".to_string(), 2)]);
    }

    /// A person's prompt sent before a Stop does not reopen what the Stop
    /// gives back from a turn it canceled before it started: the Stop
    /// counts though the inbox was empty (`hold`, `:1131`; `stopped`,
    /// `:1371-1372`).
    #[test]
    fn a_persons_prompt_sent_before_a_stop_does_not_reopen_what_it_gives_back() {
        let mut rig = Rig::idle();
        rig.queue("m1");
        rig.tick(2000);
        assert_eq!(rig.bound_ids(), ["m1"]);
        rig.hold_people = true;
        rig.person("carry on", "person-1");
        rig.input(Input::Stop);
        let back = rig.inbox.restore(vec![agent("m1")], &rig.facts(), rig.now);
        rig.apply(back);
        rig.accept();
        let how = rig.binding("person-1").map(|(_, how)| how);
        assert_eq!(how, Some(How::Replaced));
        assert_eq!(rig.inbox.phase(), Phase::Held);
        rig.end_turn();
        rig.tick(60_000);
        assert_eq!(rig.flat(), ["m1"], "sent again without a later prompt");
        assert_eq!(rig.inbox.state("m1"), held());
    }

    /// A batch planned before prompts were given back from a canceled
    /// start, and not taken by the provider yet, does not go ahead of them:
    /// it is planned again, with them first (Paseo's operation that
    /// dispatched them holds the line until their start is refused, `run`,
    /// `:687-699`).
    #[test]
    fn a_batch_planned_before_prompts_came_back_does_not_overtake_them() {
        let mut rig = Rig::running();
        rig.hold_admission = true;
        rig.send(Behavior::Interrupt, "m2");
        // The turn that had `m1` ends, canceled before it started.
        rig.run = None;
        let back = rig.inbox.restore(vec![agent("m1")], &rig.facts(), rig.now);
        rig.apply(back);
        rig.release_admission();
        assert_eq!(rig.ids(), [["m1", "m2"]]);
        assert_eq!(rig.sent[0].kind, BatchKind::Replace);
    }

    /// With nothing admitted since the Stop, what is handed back waits for
    /// the agent's next prompt, as anything a Stop holds does, and goes
    /// after that prompt's turn.
    #[test]
    fn prompts_handed_back_alone_are_held_for_the_next_prompt() {
        let mut rig = Rig::idle();
        let back = rig
            .inbox
            .restore(vec![agent("first"), agent("second")], &rig.facts(), rig.now);
        rig.apply(back);
        assert_eq!(rig.inbox.phase(), Phase::Held);
        assert!(!rig.inbox.has_pending());
        rig.tick(60_000);
        assert!(rig.sent.is_empty());
        rig.person("continue", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        rig.end_turn();
        assert_eq!(rig.ids(), [["first", "second"]]);
    }

    /// The cell can ask whether a batch still stands before it opens a CLI
    /// session for it: not after a Stop, and not once prompts were given
    /// back ahead of it. A withdrawal does not void it: its prompts cannot
    /// be withdrawn any more.
    #[test]
    fn a_batch_no_longer_stands_after_a_stop_or_a_give_back() {
        let mut rig = Rig::running();
        rig.hold_admission = true;
        rig.send(Behavior::Interrupt, "pause");
        let step = rig.awaiting.as_ref().expect("a batch waits").step;
        assert!(rig.inbox.stands(step));
        assert!(!rig.inbox.stands(step + 1), "not the batch in flight");
        rig.input(Input::Stop);
        assert!(!rig.inbox.stands(step));

        let mut rig = Rig::running();
        rig.hold_admission = true;
        rig.queue("digest");
        rig.send(Behavior::Interrupt, "pause");
        let step = rig.awaiting.as_ref().expect("a batch waits").step;
        assert!(rig.inbox.stands(step));
        rig.input(Input::Withdraw("digest".into()));
        assert!(rig.inbox.stands(step), "dispatching: not withdrawn");
        let back = rig.inbox.restore(vec![agent("m0")], &rig.facts(), rig.now);
        rig.apply(back);
        assert!(!rig.inbox.stands(step));
    }

    // ---- provider switches (`delivery.test.ts:2389-2483`, `:2900-3193`) ----

    impl Rig {
        /// A person's switch to `codex`, queued to wait for the turn's end
        /// (`activeTurnBehavior: "queue"`).
        fn queue_switch(&mut self, id: &str) -> MessageId {
            self.admit(switching(id, id, "codex"), Behavior::Queue)
        }

        /// A person's switch to `codex` that does not wait (`sendDirect`).
        fn switch_now(&mut self, id: &str) {
            self.people.push(id.into());
            let prompt = switching(id, id, "codex");
            let urgency = Urgency::Interrupt;
            self.input(Input::Person { prompt, urgency });
        }

        /// Each batch the provider admitted, with the provider it moved to.
        fn switches(&self) -> Vec<(Vec<&str>, Option<&str>)> {
            (self.batches.iter())
                .map(|batch| {
                    let ids = batch.prompts.iter().map(String::as_str).collect();
                    (ids, batch.switch.as_ref().map(|s| s.provider.as_str()))
                })
                .collect()
        }
    }

    /// `delivery.test.ts:2389`: a queued switch travels alone, in its place.
    #[test]
    fn a_queued_switch_travels_alone_in_its_place() {
        let mut rig = Rig::running();
        rig.queue("before");
        rig.queue_switch("switch");
        rig.queue("after");
        rig.tick(1000);
        for _ in 0..3 {
            rig.end_turn();
        }
        assert_eq!(
            rig.switches(),
            [
                (vec!["before"], None),
                (vec!["switch"], Some("codex")),
                (vec!["after"], None)
            ]
        );
    }

    /// `delivery.test.ts:2408`: a person's prompt to the running provider
    /// leaves a report and a queued switch in queue order.
    #[test]
    fn a_persons_prompt_leaves_a_queued_switch_in_its_place() {
        let mut rig = Rig::running();
        rig.queue("report");
        rig.queue_switch("switch");
        rig.queue("after");
        rig.tick(1000);
        rig.person("also this", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        for _ in 0..3 {
            rig.end_turn();
        }
        let queued: Vec<_> = rig.switches().into_iter().skip(1).collect();
        assert_eq!(
            queued,
            [
                (vec!["report"], None),
                (vec!["switch"], Some("codex")),
                (vec!["after"], None)
            ]
        );
    }

    /// `delivery.test.ts:2430`: a prompt sent after a Stop releases the
    /// queued switch it does not carry.
    #[test]
    fn a_prompt_after_a_stop_releases_the_switch_it_does_not_carry() {
        let mut rig = Rig::running();
        rig.queue_switch("switch");
        rig.stop();
        rig.tick(1000);
        assert!(rig.batches.is_empty());
        rig.person("continue", "person-1");
        assert_eq!(rig.carried("person-1"), ["person-1"]);
        rig.end_turn();
        assert_eq!(rig.switches()[1], (vec!["switch"], Some("codex")));
    }

    /// `delivery.test.ts:2446`: releasing a queued switch replaces the
    /// running turn with it.
    #[test]
    fn releasing_a_queued_switch_replaces_the_running_turn() {
        let mut rig = Rig::running();
        rig.queue_switch("switch");
        assert_eq!(rig.promote("switch", Urgency::Steer), Promotion::Promoted);
        assert_eq!(rig.switches(), [(vec!["switch"], Some("codex"))]);
        assert_ne!(rig.batches[0].kind, BatchKind::Idle, "it goes into the run");
    }

    /// `delivery.test.ts:2465`: releasing a switch behind another message
    /// sends that one first, and switches after its turn.
    #[test]
    fn releasing_a_switch_behind_a_message_sends_that_one_first() {
        let mut rig = Rig::running();
        rig.queue("before");
        rig.queue_switch("switch");
        rig.promote("switch", Urgency::Interrupt);
        rig.tick(1000);
        assert_eq!(rig.ids(), [["before"]]);
        rig.end_turn();
        assert_eq!(
            rig.switches(),
            [(vec!["before"], None), (vec!["switch"], Some("codex"))]
        );
    }

    /// `delivery.test.ts:2483`: an agent's steer behind a queued switch does
    /// not cut the running turn to switch.
    #[test]
    fn a_steer_behind_a_queued_switch_does_not_cut_the_turn() {
        let mut rig = Rig::running();
        rig.queue_switch("switch");
        rig.send(Behavior::Steer, "nudge");
        rig.tick(1000);
        assert!(rig.batches.is_empty(), "{:?}", rig.batches);
        rig.end_turn();
        assert_eq!(rig.ids()[0], ["switch"]);
    }

    /// `delivery.test.ts:3108`: a person's switch with a message queued for
    /// the provider it leaves, held by a Stop, waits behind it: the message
    /// goes first, to the provider it was sent for, and the switch after
    /// its turn.
    #[test]
    fn a_switch_waits_behind_a_message_held_for_the_provider_it_leaves() {
        let mut rig = Rig::running();
        rig.admit(
            Prompt {
                mode: Some("plan".into()),
                ..said("for the current provider", "plan-1")
            },
            Behavior::Queue,
        );
        rig.stop();
        rig.tick(1000);
        rig.switch_now("switch-codex");
        assert_eq!(rig.switches(), [(vec!["plan-1"], None)]);
        assert!(rig.inbox.get("switch-codex").is_some(), "queued");
        rig.end_turn();
        assert_eq!(
            rig.switches(),
            [
                (vec!["plan-1"], None),
                (vec!["switch-codex"], Some("codex"))
            ]
        );
    }

    /// Codex's M7 review 27: a setting a switch request sent as `null` is
    /// kept so in the queue; a retry is told apart with every setting.
    #[test]
    fn a_switch_keeps_the_settings_sent_as_null() {
        let sent = serde_json::json!({"provider": "codex", "model": null, "modeId": "plan"});
        let switch = Switch::from_json(&sent).expect("a switch");
        assert_eq!(switch.to_json(), sent);
        let request = serde_json::json!({"provider": "codex", "model": null, "modeId": "plan",
                                         "thinkingOptionId": null, "providerOptions": null});
        assert_eq!(switch.request_json(), request);
    }

    /// Codex's M7 review 23, Gemini's 9: a person's switch queued ahead of a
    /// queued switch takes that one's `seq`, which moves on, so the queue's
    /// numbers say its order (`store-contract.test.ts:278`).
    #[test]
    fn a_switch_queued_ahead_of_another_is_numbered_where_it_stands() {
        let mut rig = Rig::running();
        rig.queue("before");
        rig.queue_switch("switch");
        rig.queue("after");
        rig.switch_now("switch-now");
        let order: Vec<(String, u64)> = (rig.inbox.waiting())
            .map(|waiting| (waiting.prompt.id.clone(), waiting.seq))
            .collect();
        let order: Vec<(&str, u64)> = order.iter().map(|(id, seq)| (id.as_str(), *seq)).collect();
        // `before` (1) went on its way as the switch came.
        assert_eq!(order, [("switch-now", 2), ("switch", 3), ("after", 4)]);
        rig.queue("last");
        let last = rig.inbox.waiting().last().map(|waiting| waiting.seq);
        assert_eq!(last, Some(5));
    }

    /// `delivery.test.ts:3153`: a person's switch does not take an agent's
    /// message still in its quiet window to the provider it moves to.
    #[test]
    fn a_switch_does_not_take_a_collecting_message_along() {
        let mut rig = Rig::idle();
        rig.queue("collecting");
        rig.switch_now("switch-codex");
        assert_eq!(rig.switches(), [(vec!["collecting"], None)]);
        rig.end_turn();
        assert_eq!(
            rig.switches(),
            [
                (vec!["collecting"], None),
                (vec!["switch-codex"], Some("codex"))
            ]
        );
    }

    /// A person's switch with nothing queued goes at once, alone, as a
    /// direct prompt (`sendDirect` running `startProviderSwitchTurn`).
    #[test]
    fn a_switch_with_nothing_queued_goes_at_once() {
        let mut rig = Rig::idle();
        rig.switch_now("switch-codex");
        assert_eq!(rig.switches(), [(vec!["switch-codex"], Some("codex"))]);
        assert!(rig.batches[0].direct);
    }
}
