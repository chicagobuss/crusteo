//! Where each prompt sent to an agent stands: the one table a wait for a
//! prompt is answered from, and the list a repeated send is spotted by. The
//! agent's cell owns it, so it outlives the agent's CLI sessions.

use std::collections::VecDeque;

use super::inbox::{End, How};
use super::turn::TurnKey;

/// How many sends' ids a table keeps for spotting duplicates.
pub(super) const REMEMBERED_SENDS: usize = 256;

/// How many prompts' ends (a turn, or none) a table keeps for those waiting
/// on them. A prompt still waiting is never forgotten.
const REMEMBERED_STANDS: usize = 256;

/// Where a prompt stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Stand {
    /// It is in the agent's inbox: waiting its turn, or being sent. `held`
    /// when a Stop held it there, until the agent's next prompt.
    Waiting { held: bool },
    /// It is in this turn. `taken`: where the agent's log of happenings
    /// was when its CLI took the prompt up (the turn began, or the steer
    /// joined it; Paseo's dispatch acknowledgment), once it has.
    Bound {
        turn: TurnKey,
        how: How,
        taken: Option<u64>,
    },
    /// It left the inbox without a turn.
    Ended(End),
}

#[derive(Default)]
pub(super) struct PromptTable {
    /// The message ids of the agent's last sends taken, with what each
    /// sent (its fingerprint), newest last.
    sends: VecDeque<(String, u64)>,
    /// The prompts admitted, oldest first.
    stands: VecDeque<(String, Stand)>,
}

impl PromptTable {
    /// The fingerprint of the send with `message_id`, if it was taken
    /// already (Paseo's message receipts, `message-receipts/index.ts`).
    pub(super) fn sent_before(&self, message_id: &str) -> Option<u64> {
        (self.sends.iter())
            .find(|(sent, _)| sent == message_id)
            .map(|(_, fingerprint)| *fingerprint)
    }

    /// Remembers a send taken, by what it sent. A send refused is not
    /// remembered, and can be sent again.
    pub(super) fn remember_send(&mut self, message_id: &str, fingerprint: u64) {
        if self.sends.len() >= REMEMBERED_SENDS {
            self.sends.pop_front();
        }
        self.sends.push_back((message_id.to_string(), fingerprint));
    }

    /// Forgets a send whose prompt ended without a turn: it can be sent
    /// again.
    pub(super) fn forget_send(&mut self, message_id: &str) {
        self.sends.retain(|(sent, _)| sent != message_id);
    }

    /// Where the prompt `message_id` stands; none when the table never
    /// heard of it, or has forgotten it (its timeline row then says).
    pub(super) fn stand(&self, message_id: &str) -> Option<&Stand> {
        (self.stands.iter().rev())
            .find(|(id, _)| id == message_id)
            .map(|(_, stand)| stand)
    }

    /// The prompt `message_id` stands there now.
    pub(super) fn set(&mut self, message_id: &str, stand: Stand) {
        if let Some(known) = (self.stands.iter_mut()).find(|(id, _)| id == message_id) {
            known.1 = stand;
            return;
        }
        let waiting = |stand: &Stand| matches!(stand, Stand::Waiting { .. });
        if self.stands.len() >= REMEMBERED_STANDS
            && let Some(oldest) = (self.stands.iter()).position(|(_, s)| !waiting(s))
        {
            self.stands.remove(oldest);
        }
        self.stands.push_back((message_id.to_string(), stand));
    }

    /// The CLI took up the turn `turn_id`, with the agent's log at `at`:
    /// its prompts not yet taken up are. Whether any was.
    pub(super) fn take_up(&mut self, turn_id: &str, at: u64) -> bool {
        let mut any = false;
        for (_, stand) in &mut self.stands {
            if let Stand::Bound { turn, taken, .. } = stand
                && turn.turn_id == turn_id
                && taken.is_none()
            {
                *taken = Some(at);
                any = true;
            }
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAITING: Stand = Stand::Waiting { held: false };

    fn dropped() -> Stand {
        Stand::Ended(End::Withdrawn)
    }

    #[test]
    fn a_prompt_stands_where_it_was_last_put_and_a_waiting_one_is_kept() {
        let mut table = PromptTable::default();
        assert_eq!(table.stand("m1"), None);
        table.set("m1", WAITING);
        assert_eq!(table.stand("m1"), Some(&WAITING));
        for n in 0..REMEMBERED_STANDS + 10 {
            table.set(&format!("d{n}"), dropped());
        }
        assert_eq!(table.stand("m1"), Some(&WAITING), "never forgotten");
        assert_eq!(table.stand("d0"), None, "the oldest end is");
        let turn = || Stand::Bound {
            turn: TurnKey {
                generation: 1,
                turn_id: "t2".into(),
            },
            how: How::Started,
            taken: None,
        };
        table.set("m1", turn());
        assert_eq!(table.stand("m1"), Some(&turn()));
    }

    /// Codex's M6b review 13, Gemini's 4: a prompt is taken up by what is
    /// kept with it, not by a log that can forget the turn's start.
    #[test]
    fn a_turns_prompts_are_taken_up_with_it() {
        let mut table = PromptTable::default();
        let bound = |turn_id: &str, taken| Stand::Bound {
            turn: TurnKey {
                generation: 1,
                turn_id: turn_id.into(),
            },
            how: How::Started,
            taken,
        };
        table.set("m1", bound("t1", None));
        table.set("m2", bound("t2", None));
        table.set("m3", bound("t1", Some(3)));
        assert!(table.take_up("t1", 9));
        assert_eq!(table.stand("m1"), Some(&bound("t1", Some(9))));
        assert_eq!(table.stand("m2"), Some(&bound("t2", None)));
        assert_eq!(table.stand("m3"), Some(&bound("t1", Some(3))), "kept");
        assert!(!table.take_up("t1", 12));
    }

    #[test]
    fn a_send_is_remembered_until_enough_newer_ones_came_or_its_prompt_ended() {
        let mut table = PromptTable::default();
        table.remember_send("first", 7);
        assert_eq!(table.sent_before("first"), Some(7));
        assert_eq!(table.sent_before("other"), None);
        for n in 0..REMEMBERED_SENDS {
            table.remember_send(&format!("m{n}"), 0);
        }
        assert_eq!(table.sent_before("first"), None);
        table.forget_send("m5");
        assert!(table.sent_before("m5").is_none() && table.sent_before("m6").is_some());
    }
}
