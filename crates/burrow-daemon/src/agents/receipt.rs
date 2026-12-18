//! What a send does to a busy agent, and what its sender is told at
//! admission: the rules of Paseo 0.19.1's inbox (`agent-messages/guidance.ts`,
//! `delivery.ts`'s admission and `session.ts`'s defaults), as Burrow follows
//! them (`crusteo/design-031-core.md`, `crusteo/design-030-northstar.md`
//! S6). Pure. Admission resolves every prompt's behaviour here
//! ([`resolve`]); a queued prompt's receipt carries the guidance
//! ([`guidance`]).
//!
//! 0.19.1's default for an agent's message is `requested ?? "steer"`,
//! queued instead where the running turn's provider cannot steer
//! (`session.ts:9913-9921`, `delivery.ts:1263-1267`).

/// What a prompt does to an agent with a running turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Behavior {
    /// Wait until the turn ends.
    Queue,
    /// Enter the running turn. An agent's that the turn will not take waits
    /// for its end; a person's replaces it.
    Steer,
    /// Replace the running turn.
    Interrupt,
}

impl Behavior {
    /// A receipt's `activeTurnBehavior`.
    pub fn name(self) -> &'static str {
        match self {
            Behavior::Queue => "queue",
            Behavior::Steer => "steer",
            Behavior::Interrupt => "interrupt",
        }
    }
}

/// Paseo 0.19.1's receipt for a message admitted to the queue
/// (`AgentMessageReceipt`; `send_agent_message_response`,
/// `messages.ts:5928-5940`): the behaviour it got and what its sender is
/// told, from what was known at admission ([`guidance`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// `queue`, `steer` or `interrupt`.
    pub behavior: &'static str,
    pub guidance: String,
}

/// Who a prompt is from, as far as its behaviour goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SenderKind {
    /// A person, through an app or `burrow send`.
    Person,
    /// Another agent, through its tools or a routed send.
    Agent,
    /// A named sender outside Burrow (`--from`, `sourceName`).
    Outside,
    /// A finish notice for a caller.
    Notice,
    /// The daemon's own: a schedule's prompt.
    System,
}

/// What admission knows about the agent when the prompt arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    /// A turn is running or starting.
    pub running: bool,
    /// The agent's provider can take a message into a running turn.
    pub can_steer: bool,
}

/// The behaviour a prompt gets.
///
/// - A finish notice steers, as an agent's message does, whatever was
///   asked: it is queued only behind a turn whose provider cannot steer
///   (`activeTurnBehavior: "steer"`, `finish-subscriptions/index.ts:341` at
///   v0.19.1). It still waits out the quiet window, so notices that come
///   together are one steer ([`super::inbox`]). A schedule's prompt starts
///   its run directly.
/// - Unset (or unknown): a person's prompt interrupts; an agent's and an
///   outside sender's steer (`requested ?? "steer"`, `session.ts:9913-9921`;
///   `paseo-tools.ts:2185`). On an idle agent a steer starts a turn now.
/// - An agent's `steer` for a running turn whose provider cannot steer is
///   queued (`delivery.ts:1263-1267`). A person's is kept: it replaces the
///   turn the provider cannot steer (`agent-prompt.ts:561`).
///
/// What a client without `agent_active_turn_behaviors` asks for an agent's
/// message is mapped before this, as Paseo maps it.
pub fn resolve(requested: Option<&str>, sender: SenderKind, facts: Facts) -> Behavior {
    let steer = || {
        if facts.running && !facts.can_steer {
            Behavior::Queue
        } else {
            Behavior::Steer
        }
    };
    match sender {
        SenderKind::Notice => return steer(),
        // A schedule's firing starts its run directly, as a steer
        // (`startAgentRun`, `schedule/service.ts:1012-1032` at v0.19.1).
        SenderKind::System => return Behavior::Steer,
        _ => {}
    }
    let from_agent = matches!(sender, SenderKind::Agent | SenderKind::Outside);
    match requested.map(str::trim) {
        Some("queue") => Behavior::Queue,
        Some("interrupt") => Behavior::Interrupt,
        Some("steer") if from_agent => steer(),
        Some("steer") => Behavior::Steer,
        _ if !from_agent => Behavior::Interrupt,
        _ => steer(),
    }
}

/// What a tool client that is no agent is told of a prompt that waits
/// (`TOP_LEVEL_QUEUED_PROMPT_GUIDANCE` at v0.21.5): it has no follow-up that
/// would carry the prompt along.
pub const TOP_LEVEL_QUEUED: &str = "Accepted into the queue. Ordinary prompts wait for an active turn to end. Some provider commands can run alongside an active turn. A separate steer or interrupt sends its own prompt and leaves this prompt queued.";

const DO_NOT_REPEAT: &str =
    "The follow-up carries this message ahead of it, so do not send this message again.";

/// What a sender is told at admission (Paseo 0.19.1's
/// `describeAgentMessage`, `guidance.ts`, word for word, except an idle
/// agent is told about 1 second, the quiet window): built from facts known
/// now, not from the outcome. `immediate_when_idle`: a person's queued
/// prompt, which skips the quiet window (`delivery.ts:1054`). Paseo 0.19.1
/// says "about 2 seconds", its window; Burrow's is 1 second (owner,
/// 2026-11-29).
pub fn guidance(behavior: Behavior, facts: Facts, immediate_when_idle: bool) -> String {
    let Facts { running, can_steer } = facts;
    let now = "The agent is idle, so your message starts a turn now.";
    match behavior {
        Behavior::Queue if !running && immediate_when_idle => now.into(),
        Behavior::Queue if !running => {
            "Queued. The agent is idle, so your message starts a turn in about 1 second.".into()
        }
        Behavior::Queue => {
            let waiting = "Queued, not delivered yet. The agent is working and reads your message when its current turn ends.";
            let follow_up = if can_steer {
                r#"If the message cannot wait, send a short follow-up with activeTurnBehavior "steer" (it joins the running turn) or "interrupt" (it stops the turn and starts a new one)."#
            } else {
                r#"If the message cannot wait, send a short follow-up with activeTurnBehavior "interrupt" (it stops the turn and starts a new one). This agent's provider cannot steer, so "steer" also waits until the current turn ends."#
            };
            format!("{waiting} {follow_up} {DO_NOT_REPEAT}")
        }
        _ if !running => now.into(),
        Behavior::Interrupt => {
            "Interrupting the running turn. A new turn starts with your message.".into()
        }
        Behavior::Steer if can_steer => {
            "Steering the running turn. The agent reads your message at its next step and keeps working.".into()
        }
        Behavior::Steer => {
            "This agent's provider cannot steer, so your message is queued until the running turn ends.".into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: Facts = Facts {
        running: false,
        can_steer: true,
    };
    const BUSY: Facts = Facts {
        running: true,
        can_steer: true,
    };
    const BUSY_DEAF: Facts = Facts {
        running: true,
        can_steer: false,
    };

    /// `finish-subscriptions.test.ts:1073` ("finish notifications default
    /// to activeTurnBehavior steer"), with `delivery.test.ts:1407`'s
    /// fallback behind a turn that cannot be steered.
    #[test]
    fn notices_and_schedules_steer() {
        for requested in [None, Some("interrupt"), Some("steer"), Some("queue")] {
            let notice = |facts| resolve(requested, SenderKind::Notice, facts);
            assert_eq!(notice(BUSY), Behavior::Steer, "{requested:?}");
            assert_eq!(notice(IDLE), Behavior::Steer, "{requested:?}");
            assert_eq!(notice(BUSY_DEAF), Behavior::Queue, "{requested:?}");
            let schedule = resolve(requested, SenderKind::System, IDLE);
            assert_eq!(schedule, Behavior::Steer, "{requested:?}");
        }
    }

    #[test]
    fn a_person_interrupts_unless_asked_otherwise() {
        for facts in [BUSY, BUSY_DEAF] {
            let person = |r| resolve(r, SenderKind::Person, facts);
            assert_eq!(person(None), Behavior::Interrupt);
            assert_eq!(person(Some("nonsense")), Behavior::Interrupt);
            assert_eq!(person(Some("queue")), Behavior::Queue);
            assert_eq!(person(Some("interrupt")), Behavior::Interrupt);
            // A person's steer is kept where the provider cannot steer: it
            // replaces the turn.
            assert_eq!(person(Some("steer")), Behavior::Steer);
        }
    }

    /// `session.ts:9913-9921` (`requested ?? "steer"`) with
    /// `delivery.test.ts:1407`'s fallback: an agent's unset behaviour steers,
    /// and queues only behind a running turn that cannot be steered. On an
    /// idle agent it is a steer that starts a turn now, not a queued message
    /// behind the quiet window (Gemini's M4 review, finding 4).
    #[test]
    fn an_agents_unset_behaviour_steers_where_it_can_and_queues_where_not() {
        for sender in [SenderKind::Agent, SenderKind::Outside] {
            for requested in [None, Some(" ")] {
                let resolved = |facts| resolve(requested, sender, facts);
                assert_eq!(resolved(BUSY), Behavior::Steer, "{sender:?} {requested:?}");
                assert_eq!(resolved(BUSY_DEAF), Behavior::Queue);
                assert_eq!(resolved(IDLE), Behavior::Steer);
            }
        }
    }

    /// `delivery.test.ts:1407`, the receipt for `steer` on a running turn
    /// that cannot be steered: queued (`delivery.ts:1263-1267`).
    #[test]
    fn an_agents_steer_a_provider_cannot_take_is_queued() {
        for sender in [SenderKind::Agent, SenderKind::Outside] {
            let steer = |facts| resolve(Some("steer"), sender, facts);
            assert_eq!(steer(BUSY), Behavior::Steer);
            assert_eq!(steer(BUSY_DEAF), Behavior::Queue);
            assert_eq!(steer(IDLE), Behavior::Steer);
            let interrupt = resolve(Some("interrupt"), sender, BUSY_DEAF);
            assert_eq!(interrupt, Behavior::Interrupt);
        }
    }

    /// `delivery.test.ts:1407-1480` and `:2126`, word for word but for the
    /// quiet window.
    #[test]
    fn the_guidance_is_paseos_word_for_word() {
        assert_eq!(
            guidance(Behavior::Queue, IDLE, false),
            "Queued. The agent is idle, so your message starts a turn in about 1 second."
        );
        assert_eq!(
            guidance(Behavior::Queue, IDLE, true),
            "The agent is idle, so your message starts a turn now."
        );
        assert_eq!(
            guidance(Behavior::Queue, BUSY, false),
            "Queued, not delivered yet. The agent is working and reads your message when its current turn ends. \
             If the message cannot wait, send a short follow-up with activeTurnBehavior \"steer\" (it joins the running turn) \
             or \"interrupt\" (it stops the turn and starts a new one). \
             The follow-up carries this message ahead of it, so do not send this message again."
        );
        assert_eq!(
            guidance(Behavior::Queue, BUSY_DEAF, false),
            "Queued, not delivered yet. The agent is working and reads your message when its current turn ends. \
             If the message cannot wait, send a short follow-up with activeTurnBehavior \"interrupt\" (it stops the turn and starts a new one). \
             This agent's provider cannot steer, so \"steer\" also waits until the current turn ends. \
             The follow-up carries this message ahead of it, so do not send this message again."
        );
        for behavior in [Behavior::Steer, Behavior::Interrupt] {
            assert_eq!(
                guidance(behavior, IDLE, false),
                "The agent is idle, so your message starts a turn now."
            );
        }
        assert_eq!(
            guidance(Behavior::Interrupt, BUSY, false),
            "Interrupting the running turn. A new turn starts with your message."
        );
        assert_eq!(
            guidance(Behavior::Steer, BUSY, false),
            "Steering the running turn. The agent reads your message at its next step and keeps working."
        );
        assert_eq!(
            guidance(Behavior::Steer, BUSY_DEAF, false),
            "This agent's provider cannot steer, so your message is queued until the running turn ends."
        );
    }
}
