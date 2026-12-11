//! What a turn is, and how one ends: the plain data the restructure's core
//! (`crusteo/design-031-core.md`) is built on. Nothing here does anything;
//! the cell that owns an agent's runs uses these.
//!
//! A turn is named by a [`TurnKey`]: its public id (`foreground-turn-N`,
//! a provider's own, or `autonomous-turn-N`), and the generation of the
//! agent's CLI session it ran in, so an end that arrives from an older
//! session is never taken for a newer turn's.

// Partly wired: keys and phases come with the commits after 14.
#![allow(dead_code)]

use serde_json::{Value, json};

/// One turn of one agent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TurnKey {
    /// Counts the agent's CLI sessions: one more each time one opens.
    pub generation: u64,
    /// The public id clients see and wait on.
    pub turn_id: String,
}

/// How far a run has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunPhase {
    /// Its prompt is sent; the CLI has not said it started.
    Starting,
    /// The CLI said it started.
    Running,
}

/// Who started a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A prompt the daemon sent.
    Prompt,
    /// The CLI, by itself (an extension's message, a background result).
    SelfStarted,
}

/// A permission request or a question, as the agent's snapshot shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    /// The id clients answer by.
    pub client_id: String,
    /// The id the provider asked with.
    pub provider_id: String,
    pub request: Value,
}

/// Why a CLI session is being let go of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retire {
    Idle,
    Close,
    Archive,
    Delete,
    Refresh,
    Upgrade,
    Shutdown,
    /// The chat moves to another provider ([`super::switch`]): its session
    /// goes, and the agent does not close (Paseo's `"provider switched"`
    /// retirement, which emits no closed state).
    Switch,
}

/// Why a turn was cut off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CancelCause {
    /// Someone stopped the agent.
    Stop,
    /// A new prompt took the turn's place (design-023's `superseded_by`).
    Replace { by: String },
    /// Its session is being let go of.
    Retire(Retire),
    /// The CLI canceled it by itself.
    Provider,
}

/// How a turn ended: decided once, by the turn's end, and kept for the
/// waits and notices that come later.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnOutcome {
    Completed {
        usage: Option<Value>,
    },
    Failed {
        error: String,
        code: Option<String>,
        diagnostic: Option<String>,
    },
    Canceled {
        cause: CancelCause,
        reason: String,
    },
    /// The CLI's session ended under it.
    SessionClosed,
    /// Its prompt never reached the CLI.
    Undelivered {
        reason: String,
    },
}

impl TurnOutcome {
    /// The message that replaced this turn, if one did.
    pub fn replaced_by(&self) -> Option<&str> {
        match self {
            TurnOutcome::Canceled {
                cause: CancelCause::Replace { by },
                ..
            } => Some(by),
            _ => None,
        }
    }

    /// Burrow's `outcome` extra on a wait's answer (design-031 commit 26):
    /// `{kind, cause?, by?}`.
    pub fn wire(&self) -> Value {
        match self {
            TurnOutcome::Completed { .. } => json!({"kind": "completed"}),
            TurnOutcome::Failed { .. } => json!({"kind": "failed"}),
            TurnOutcome::Canceled { cause, .. } => match cause {
                CancelCause::Stop => json!({"kind": "canceled", "cause": "stop"}),
                CancelCause::Replace { by } => {
                    json!({"kind": "canceled", "cause": "replaced", "by": by})
                }
                // Cut off for a provider switch: canceled, not closed (Paseo
                // cancels the run with the cause `switch`,
                // `agent-manager.ts:2557-2562`).
                CancelCause::Retire(Retire::Switch) => {
                    json!({"kind": "canceled", "cause": "switch"})
                }
                CancelCause::Retire(_) => json!({"kind": "canceled", "cause": "retired"}),
                CancelCause::Provider => json!({"kind": "canceled", "cause": "provider"}),
            },
            TurnOutcome::SessionClosed => json!({"kind": "session_closed"}),
            TurnOutcome::Undelivered { .. } => json!({"kind": "undelivered"}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_replacement_names_what_replaced_the_turn() {
        let replaced = TurnOutcome::Canceled {
            cause: CancelCause::Replace { by: "m2".into() },
            reason: "Replaced".into(),
        };
        assert_eq!(replaced.replaced_by(), Some("m2"));
        let stopped = TurnOutcome::Canceled {
            cause: CancelCause::Stop,
            reason: "Interrupted".into(),
        };
        assert_eq!(stopped.replaced_by(), None);
        assert_eq!(TurnOutcome::SessionClosed.replaced_by(), None);
    }

    #[test]
    fn an_outcome_on_the_wire_says_its_kind_and_cause() {
        let replaced = TurnOutcome::Canceled {
            cause: CancelCause::Replace { by: "m2".into() },
            reason: "Replaced".into(),
        };
        assert_eq!(
            replaced.wire(),
            json!({"kind": "canceled", "cause": "replaced", "by": "m2"})
        );
        assert_eq!(
            TurnOutcome::Completed { usage: None }.wire(),
            json!({"kind": "completed"})
        );
        assert_eq!(
            TurnOutcome::Undelivered {
                reason: "gone".into()
            }
            .wire(),
            json!({"kind": "undelivered"})
        );
    }
}
