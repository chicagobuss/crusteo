//! Finish notices: what an agent that prompted another (its caller) is told
//! about how that agent's (its child's) work goes, by Paseo 0.19.1's rule
//! (`packages/server/src/server/agent/finish-subscriptions/` at v0.19.1:
//! `internal/following.ts` `decide`, `internal/notification.ts`,
//! `internal/report-tracker.ts`). Burrow decides its own children's notices
//! with it, and Reef the notices of prompts it routes to another host. No
//! tokio, no I/O, no clock: the time is passed in.
//!
//! The rule: an error, a close, a cancel or a permission request is told as
//! it happens. A turn's end is told as `finished` with the reply, at once.
//! When work that will start the child's next turn by itself is pending,
//! the notice names it and the watch follows the child: later turn ends are
//! told again, and the child settling with nothing pending sends the last
//! `finished`. After [`FOLLOW_LIMIT`] a last `finished` ends it. A turn end
//! the child already reported to its caller itself (it messaged the caller
//! and started no tool since) is not told (#11583).
//!
//! Paseo states the contract as an at-least-once wakeup: a notice is a
//! message to the caller with a stable id (`<subscription>:final`,
//! `<subscription>:permission:<request>`, `index.ts:295-302`), so one sent
//! again is a duplicate its queue refuses.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How long a child with work pending is followed
/// (`DEFAULT_FOLLOW_LIMIT_MS`, `finish-subscriptions/index.ts`).
pub const FOLLOW_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);

/// How much of the child's last reply a notice carries
/// (`FINISH_NOTIFICATION_MESSAGE_LIMIT`, `notification.ts:31`).
pub const MESSAGE_LIMIT: usize = 4000;

/// Why the caller is told (Paseo's `FinishNotificationReason`, without the
/// remote-host reasons: a routed child's host is Reef's to watch).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Finished,
    Errored,
    NeedsPermission,
    /// The child is gone (deleted), or nothing is known of it.
    IsUnavailable,
    WasClosed,
    /// Someone other than the caller cut the turn off.
    WasCanceled,
    /// The child was archived with the caller's prompt still queued.
    WasArchived,
    /// The child was deleted with the caller's prompt still queued.
    WasDeleted,
}

/// Why an agent's queue was cleared with prompts in it (Paseo's
/// `RecipientClosureReason`, #13284).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Closure {
    Archived,
    Deleted,
}

impl Closure {
    pub fn reason(self) -> Reason {
        match self {
            Closure::Archived => Reason::WasArchived,
            Closure::Deleted => Reason::WasDeleted,
        }
    }
}

impl Reason {
    /// As the notice's first line says it.
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Finished => "finished",
            Reason::Errored => "errored",
            Reason::NeedsPermission => "needs permission",
            Reason::IsUnavailable => "is unavailable",
            Reason::WasClosed => "was closed",
            Reason::WasCanceled => "was canceled",
            Reason::WasArchived => "was archived",
            Reason::WasDeleted => "was deleted",
        }
    }

    pub fn parse(reason: &str) -> Option<Reason> {
        Some(match reason {
            "finished" => Reason::Finished,
            "errored" => Reason::Errored,
            "needs permission" => Reason::NeedsPermission,
            "is unavailable" => Reason::IsUnavailable,
            "was closed" => Reason::WasClosed,
            "was canceled" => Reason::WasCanceled,
            "was archived" => Reason::WasArchived,
            "was deleted" => Reason::WasDeleted,
            _ => return None,
        })
    }

    /// The marker's `event` (`finishNotificationEvents`, `notification.ts:13-22`).
    pub fn event(self) -> &'static str {
        match self {
            Reason::Finished => "finished",
            Reason::NeedsPermission => "permission-required",
            Reason::WasClosed
            | Reason::IsUnavailable
            | Reason::WasArchived
            | Reason::WasDeleted => "closed",
            Reason::Errored | Reason::WasCanceled => "errored",
        }
    }
}

/// Work that will start the child's next turn without a new prompt from the
/// caller (Paseo's `PendingWork`). Recurring triggers such as heartbeats are
/// not: they never settle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    /// A turn runs, or one is being started.
    Turn,
    /// The provider said it will wake by itself.
    BackgroundWork,
    /// Prompts wait in its queue that are not held.
    QueuedMessages,
    /// It waits on agents it prompted itself.
    DelegatedAgents,
}

impl Work {
    /// `PENDING_WORK_DESCRIPTIONS`, `notification.ts:24-29`.
    fn description(self) -> &'static str {
        match self {
            Work::Turn => "a turn in progress",
            Work::BackgroundWork => "background work that will wake it",
            Work::QueuedMessages => "queued messages",
            Work::DelegatedAgents => "agents it is waiting on",
        }
    }
}

/// What the caller is told about one outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub reason: Reason,
    /// The turn ended with this work pending; the watch follows the child.
    pub pending_work: Vec<Work>,
    /// The follow limit passed while the child still had work pending.
    pub follow_limit: bool,
}

impl Notice {
    pub fn plain(reason: Reason) -> Self {
        Notice {
            reason,
            pending_work: Vec::new(),
            follow_limit: false,
        }
    }
}

/// What one outcome means for the watch: what to tell, whether it now
/// follows the child, and whether the watch is done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub notice: Option<Notice>,
    /// Start following (the turn ended with work pending).
    pub follow: bool,
    pub done: bool,
}

const KEEP_WATCHING: Decision = Decision {
    notice: None,
    follow: false,
    done: false,
};

/// What a look at the child brought.
#[derive(Clone, Copy, Debug)]
pub struct Seen {
    /// How the turn ended, or what the child asks.
    pub reason: Reason,
    /// The child's pending work changed without a turn ending (it may have
    /// settled).
    pub work_changed: bool,
    /// The child told its caller itself, this turn ([`ReportMark`]).
    pub reported: bool,
    /// Nothing but finish notices went into the turn. Telling of it would
    /// start another such turn in the caller, and two agents that follow
    /// each other would never stop (#11969).
    pub notice_only: bool,
}

/// What `seen` means for the watch (`createFollowing().decide`,
/// `following.ts:111-130`), `following` the child already or not, with
/// `pending` what will start the child's next turn by itself, read now.
pub fn decide(seen: Seen, following: bool, pending: &[Work]) -> Decision {
    let Seen {
        reason,
        work_changed,
        reported,
        notice_only,
    } = seen;
    // A permission request is a checkpoint; the caller still hears how the
    // child ends. Anything else that is not a finish ends the watch.
    if reason != Reason::Finished {
        return Decision {
            notice: Some(Notice::plain(reason)),
            follow: false,
            done: reason != Reason::NeedsPermission,
        };
    }
    // Before the prompt's turn ends, a work change says nothing about its
    // outcome.
    if work_changed && !following {
        return KEEP_WATCHING;
    }
    if pending.is_empty() {
        return Decision {
            notice: (!reported).then(|| Notice::plain(reason)),
            follow: false,
            done: true,
        };
    }
    // Work that changed, or a turn the child reported itself, needs no
    // notice; the watch follows on.
    if work_changed || reported || (following && notice_only) {
        return Decision {
            follow: true,
            ..KEEP_WATCHING
        };
    }
    Decision {
        notice: Some(Notice {
            reason,
            pending_work: pending.to_vec(),
            follow_limit: false,
        }),
        follow: true,
        done: false,
    }
}

/// The follow limit passed while the child still had work pending: a last
/// `finished` with its last reply, and the watch ends (`following.ts:112-113`).
pub fn at_follow_limit() -> Decision {
    Decision {
        notice: Some(Notice {
            reason: Reason::Finished,
            pending_work: Vec::new(),
            follow_limit: true,
        }),
        follow: false,
        done: true,
    }
}

/// Whether a watch following since `since_ms` has run out of time at
/// `now_ms` (both milliseconds since the Unix epoch).
pub fn follow_limit_passed(since_ms: i64, now_ms: i64, limit: Duration) -> bool {
    let limit = i64::try_from(limit.as_millis()).unwrap_or(i64::MAX);
    now_ms.saturating_sub(since_ms) >= limit
}

/// When a watch following since `since_ms` runs out of time.
pub fn follow_deadline_ms(since_ms: i64, limit: Duration) -> i64 {
    since_ms.saturating_add(i64::try_from(limit.as_millis()).unwrap_or(i64::MAX))
}

/// Whether a tool is `send_agent_prompt`, by exactly the names Paseo takes
/// for it (`isSendAgentPromptTool`, `report-tracker.ts:26-36`, with
/// `normalizeToolName` and `getPaseoToolLeafName`,
/// `tool-name-normalization.ts:4-6`, `:62-82`): another namespace's tool
/// of that name after a slash is other work (Codex's M6c review 29).
pub fn is_send_agent_prompt(name: &str) -> bool {
    const NAME: &str = "send_agent_prompt";
    let name = name.trim().to_lowercase();
    // `getPaseoToolLeafName`'s namespaces end in one of the suffixes below.
    name == NAME
        || name == "paseo_send_agent_prompt"
        || name == "mcp_paseo_send_agent_prompt"
        || name.ends_with("__send_agent_prompt")
        || name.ends_with(".send_agent_prompt")
}

/// The length of `text` as JavaScript counts it, in UTF-16 code units.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first `units` UTF-16 code units of `text`, as JavaScript's `slice`
/// takes them, short of a character `slice` would cut in half (Rust text
/// cannot hold the half it would keep).
fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut taken = 0;
    for (at, c) in text.char_indices() {
        taken += c.len_utf16();
        if taken > units {
            return &text[..at];
        }
    }
    text
}

/// What a notice says (`formatFinishNotificationBody`,
/// `notification.ts:46-89`), with Burrow's `Host:` line for a child on
/// another host.
#[derive(Clone, Debug, Default)]
pub struct Body<'a> {
    pub child: &'a str,
    pub server_id: &'a str,
    /// The host's name, for a child elsewhere.
    pub host: Option<&'a str>,
    pub title: &'a str,
    pub last_message: Option<&'a str>,
    pub permission: Option<&'a Value>,
    /// The queued prompt the child was archived or deleted before getting.
    pub undelivered: Option<&'a str>,
}

impl Body<'_> {
    pub fn text(&self, notice: &Notice) -> String {
        let reason = notice.reason;
        if matches!(reason, Reason::WasArchived | Reason::WasDeleted) {
            let message = (self.undelivered).map_or(String::new(), |id| format!(" ({id})"));
            return format!(
                "Agent {} {} before your queued message{message} was delivered.\n\nServer: {}",
                self.child,
                reason.as_str(),
                self.server_id
            );
        }
        let mut sections = vec![format!(
            "Agent {} ({}) {}.",
            self.child,
            self.title,
            reason.as_str()
        )];
        let mut server = format!("Server: {}", self.server_id);
        if let Some(host) = self.host.filter(|h| !h.is_empty()) {
            server.push_str(&format!("\nHost: {host}"));
        }
        sections.push(server);
        if !notice.pending_work.is_empty() {
            let work: Vec<&str> = (notice.pending_work.iter())
                .map(|w| w.description())
                .collect();
            sections.push(format!(
                "It still has {}. You will be notified again when it settles, errors, or needs permission.",
                work.join(", ")
            ));
        }
        if notice.follow_limit {
            sections.push(
                "Paseo stopped following it while it still had pending work. Check the agent with `get_agent_status`."
                    .into(),
            );
        }
        if let Some(request) = self
            .permission
            .filter(|_| reason == Reason::NeedsPermission)
        {
            let detail = json!({
                "agentId": self.child, "serverId": self.server_id,
                "requestId": request["id"], "request": request,
            });
            sections.push(
                "Respond with `respond_to_permission` using the `agentId` and `requestId` below."
                    .into(),
            );
            let detail = serde_json::to_string_pretty(&detail).unwrap_or_default();
            sections.push(format!(
                "<permission-request>\n{detail}\n</permission-request>"
            ));
        }
        if let Some(message) = self.last_message.map(str::trim).filter(|m| !m.is_empty()) {
            // Measured and cut in UTF-16 code units, as Paseo's `length`
            // and `slice` do (`notification.ts:80-84`; Codex's M6c review 30).
            let units = utf16_len(message);
            let message = if units > MESSAGE_LIMIT {
                let kept = utf16_prefix(message, MESSAGE_LIMIT);
                format!(
                    "{kept}\n[truncated {} chars; use get_agent_activity for the full response]",
                    units - MESSAGE_LIMIT
                )
            } else {
                message.to_string()
            };
            sections.push(format!("<agent-response>\n{message}\n</agent-response>"));
        }
        sections.join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    /// A turn that ended so, with nothing more to say of it.
    const fn ended(reason: Reason) -> Seen {
        Seen {
            reason,
            work_changed: false,
            reported: false,
            notice_only: false,
        }
    }

    const FINISHED: Seen = ended(Reason::Finished);
    const NOTICED: Seen = Seen {
        notice_only: true,
        ..FINISHED
    };
    const CHANGED: Seen = Seen {
        work_changed: true,
        ..FINISHED
    };
    const REPORTED: Seen = Seen {
        reported: true,
        ..FINISHED
    };

    fn told(decision: &Decision) -> Option<Reason> {
        decision.notice.as_ref().map(|n| n.reason)
    }

    /// `finish-subscriptions.test.ts:202`, `:363`: a turn's end with
    /// nothing pending is the last `finished`; an error or a close ends the
    /// watch with its own reason.
    #[test]
    fn a_turn_end_with_nothing_pending_is_the_last_finished() {
        let done = decide(FINISHED, false, &[]);
        assert_eq!(told(&done), Some(Reason::Finished));
        assert!(done.done && !done.follow);
        for reason in [
            Reason::Errored,
            Reason::WasClosed,
            Reason::IsUnavailable,
            Reason::WasCanceled,
        ] {
            let ended = decide(
                Seen {
                    reported: true,
                    ..ended(reason)
                },
                true,
                &[Work::Turn],
            );
            assert_eq!(told(&ended), Some(reason), "{reason:?}");
            assert!(ended.done, "{reason:?}");
        }
    }

    /// `:300` and `:714`: a permission request is told and the watch stays.
    #[test]
    fn a_permission_request_is_a_checkpoint() {
        for following in [false, true] {
            let asked = decide(
                Seen {
                    reported: true,
                    ..ended(Reason::NeedsPermission)
                },
                following,
                &[],
            );
            assert_eq!(told(&asked), Some(Reason::NeedsPermission));
            assert!(!asked.done);
        }
    }

    /// `:611`, `:642`: a turn that ends with work pending is told at once,
    /// naming the work, and the watch follows; later turn ends report again.
    #[test]
    fn a_turn_end_with_work_pending_is_told_and_followed() {
        let (background, queued) = ([Work::BackgroundWork], [Work::QueuedMessages]);
        let first = decide(FINISHED, false, &background);
        let notice = first.notice.clone().unwrap();
        assert_eq!(notice.pending_work, [Work::BackgroundWork]);
        assert!(first.follow && !first.done);
        let again = decide(FINISHED, true, &queued);
        assert_eq!(told(&again), Some(Reason::Finished));
        assert!(!again.done);
        let last = decide(FINISHED, true, &[]);
        assert_eq!(last.notice.unwrap().pending_work, []);
        assert!(last.done);
    }

    /// `:659`, `:674`, `:685`: a work change while followed settles the
    /// child when nothing is pending, says nothing while work remains, and
    /// is ignored before the prompt's turn ends.
    #[test]
    fn a_work_change_settles_a_followed_child_only() {
        let settled = decide(CHANGED, true, &[]);
        assert_eq!(told(&settled), Some(Reason::Finished));
        assert!(settled.done);
        let busy = decide(CHANGED, true, &[Work::BackgroundWork]);
        assert_eq!((busy.notice, busy.follow, busy.done), (None, true, false));
        assert_eq!(decide(CHANGED, false, &[]), KEEP_WATCHING);
    }

    /// `:914`, `:976`, `:1002`: a child that reported to its caller and
    /// finished says nothing more; with work pending it follows silently,
    /// and ends silently if that work clears without another turn.
    #[test]
    fn a_child_that_reported_is_not_told_again() {
        let quiet = decide(REPORTED, false, &[]);
        assert_eq!(quiet.notice, None);
        assert!(quiet.done);
        let background = [Work::BackgroundWork];
        let follows = decide(REPORTED, false, &background);
        assert_eq!(follows.notice, None);
        assert!(follows.follow && !follows.done);
        let clears = decide(
            Seen {
                reported: true,
                ..CHANGED
            },
            true,
            &[],
        );
        assert_eq!(clears.notice, None);
        assert!(clears.done);
        // `:932`: an error after a report is still told.
        assert_eq!(
            told(&decide(
                Seen {
                    reported: true,
                    ..ended(Reason::Errored)
                },
                false,
                &[]
            )),
            Some(Reason::Errored)
        );
    }

    /// #11969: a turn of nothing but notices is told once, and silent from
    /// then on while work is pending; the child settling is still told.
    #[test]
    fn a_turn_of_only_notices_is_not_told_while_following() {
        let background = [Work::BackgroundWork];
        let first = decide(NOTICED, false, &background);
        assert_eq!(told(&first), Some(Reason::Finished));
        let again = decide(NOTICED, true, &background);
        assert_eq!((told(&again), again.done), (None, false));
        let last = decide(NOTICED, true, &[]);
        assert_eq!((told(&last), last.done), (Some(Reason::Finished), true));
    }

    /// `:820`, with the time passed in: 24 hours after the watch began to
    /// follow, a last `finished` with the follow-limit line.
    #[test]
    fn the_follow_limit_is_a_day() {
        let since = 1_000_000;
        let almost = since + DAY_MS - 1;
        assert!(!follow_limit_passed(since, almost, FOLLOW_LIMIT));
        assert!(follow_limit_passed(since, since + DAY_MS, FOLLOW_LIMIT));
        assert_eq!(follow_deadline_ms(since, FOLLOW_LIMIT), since + DAY_MS);
        let last = at_follow_limit();
        assert!(last.done);
        let text = Body {
            child: "c",
            server_id: "s",
            title: "Child",
            last_message: Some("Waiting for the build"),
            ..Body::default()
        }
        .text(last.notice.as_ref().unwrap());
        assert!(text.contains("Agent c (Child) finished."), "{text}");
        assert!(text.contains("Paseo stopped following it"), "{text}");
        assert!(text.contains("Waiting for the build"), "{text}");
        assert!(!text.contains("You will be notified again"), "{text}");
    }

    /// `report-tracker.ts:26-36`: `send_agent_prompt` by any of its names.
    #[test]
    fn send_agent_prompt_is_known_by_its_names() {
        for name in [
            "send_agent_prompt",
            "mcp__paseo__send_agent_prompt",
            "paseo.send_agent_prompt",
            "MCP_PASEO_SEND_AGENT_PROMPT",
        ] {
            assert!(is_send_agent_prompt(name), "{name}");
        }
        assert!(!is_send_agent_prompt("send_agent_prompt_later"));
        // Another namespace's tool of that name is other work (Codex's M6c
        // review 29): Paseo's names have no slash.
        assert!(!is_send_agent_prompt("other/send_agent_prompt"));
    }

    /// Codex's M6c review 30 (`notification.ts:80-84`): a long reply is cut
    /// and counted in UTF-16 code units, as JavaScript's strings are.
    #[test]
    fn a_long_reply_is_cut_in_utf16_units() {
        let wide = "\u{1F600}".repeat(2500);
        let body = Body {
            child: "child-1",
            server_id: "srv_x",
            title: "T",
            last_message: Some(&wide),
            ..Body::default()
        };
        let text = body.text(&Notice::plain(Reason::Finished));
        let kept = "\u{1F600}".repeat(2000);
        assert!(
            text.contains(&format!("{kept}\n[truncated 1000 chars;")),
            "cut elsewhere"
        );
        assert!(!text.contains(&format!("{kept}\u{1F600}")));
    }

    /// `notification.ts`, word for word; `:383`, the long reply.
    #[test]
    fn a_notice_reads_as_paseos() {
        let body = Body {
            child: "child-1",
            server_id: "srv_x",
            title: "Fix the build",
            last_message: Some(" Done. "),
            ..Body::default()
        };
        assert_eq!(
            body.text(&Notice::plain(Reason::Finished)),
            "Agent child-1 (Fix the build) finished.\n\nServer: srv_x\n\n<agent-response>\nDone.\n</agent-response>"
        );
        let interim = Notice {
            pending_work: vec![Work::BackgroundWork, Work::QueuedMessages],
            ..Notice::plain(Reason::Finished)
        };
        assert!(body.text(&interim).contains(
            "It still has background work that will wake it, queued messages. You will be notified again when it settles, errors, or needs permission."
        ));
        let request = json!({"id": "p1", "name": "Bash", "kind": "tool"});
        let asking = Body {
            permission: Some(&request),
            host: Some("example-b"),
            ..body.clone()
        }
        .text(&Notice::plain(Reason::NeedsPermission));
        let host = "Server: srv_x\nHost: example-b";
        assert!(asking.contains(host), "{asking}");
        assert!(asking.contains("Respond with `respond_to_permission`"));
        assert!(asking.contains("\"requestId\": \"p1\""));
        let long = "x".repeat(MESSAGE_LIMIT + 5);
        let cut = Body {
            last_message: Some(&long),
            ..body
        }
        .text(&Notice::plain(Reason::Finished));
        assert!(cut.contains("[truncated 5 chars; use get_agent_activity for the full response]"));
        // `finish-subscriptions.test.ts` at v0.21.4 (#13284): no title, and
        // no reply of a turn that was not the message's.
        let undelivered = Body {
            child: "child-1",
            server_id: "srv_x",
            title: "Fix the build",
            last_message: Some("Done."),
            undelivered: Some("m1"),
            ..Body::default()
        };
        assert_eq!(
            undelivered.text(&Notice::plain(Closure::Archived.reason())),
            "Agent child-1 was archived before your queued message (m1) was delivered.\n\nServer: srv_x"
        );
        assert_eq!(Reason::WasDeleted.event(), "closed");
        assert_eq!(Reason::WasCanceled.event(), "errored");
        assert_eq!(Reason::NeedsPermission.event(), "permission-required");
        assert_eq!(Reason::IsUnavailable.event(), "closed");
        assert_eq!(Reason::parse("was canceled"), Some(Reason::WasCanceled));
    }
}
