//! The checks a scenario ends on. Pure: a doctored timeline fails the same
//! way a live one does.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;

use crate::report::Failure;
use crate::rows::{Kind, Row, deliveries};

/// How many turns a storm may occupy.
///
/// `waves + 1` is what a storm allows when every wave leaves together and
/// one extra turn covers a window racing the last arrival. A burst longer
/// than `cap` opens more windows: one per `ceil(burst / cap)`.
pub fn turns_allowed(burst: Duration, cap: Duration, waves: usize) -> usize {
    windows_in(burst, cap) + waves + 1
}

/// `ceil(burst / cap)`, and 0 when the burst is empty.
fn windows_in(burst: Duration, cap: Duration) -> usize {
    let cap_ms = cap.as_millis().max(1);
    burst.as_millis().div_ceil(cap_ms) as usize
}

/// The answer was observed after the slow turn's last timeline timestamp.
pub fn answered_after(answer_at_ms: u64, slow_end_ms: Option<u64>) -> bool {
    slow_end_ms.is_some_and(|end| answer_at_ms > end)
}

/// The round could not run because a host it needed was unreachable:
/// the driver's link, Reef's link, or a host that is offline or reconnecting.
pub fn link_down(detail: &str) -> bool {
    const MARKS: &[&str] = &[
        "not connected",
        "connection to this host closed",
        "connection is closing",
        "reef went away",
        "no reef is connected",
        "offline or reconnecting",
        "not connected to the reef",
        "cannot be asked now",
        "did not connect",
        "closed the connection",
        "did not come back",
        "did not answer within 30 seconds",
    ];
    let detail = detail.to_ascii_lowercase();
    MARKS.iter().any(|mark| detail.contains(mark))
}

/// Each id is a delivery row exactly once. A missing id has count 0; a
/// duplicated one carries the rows.
pub fn once(expected: &[String], rows: &[Row]) -> Vec<Failure> {
    let mut failures = Vec::new();
    for id in expected {
        let hits: Vec<&Row> = deliveries(rows).filter(|row| row.id == *id).collect();
        if hits.len() == 1 {
            continue;
        }
        failures.push(Failure {
            id: Some(id.clone()),
            detail: format!("{id} appears {} times", hits.len()),
            rows: hits.into_iter().map(|row| row.raw.clone()).collect(),
        });
    }
    failures
}

/// Distinct turns the ids were delivered in.
pub fn turns_of(ids: &[String], rows: &[Row]) -> BTreeSet<String> {
    deliveries(rows)
        .filter(|row| ids.iter().any(|id| id == &row.id))
        .filter_map(|row| row.turn_id.clone())
        .collect()
}

/// `order` is the text each sender sent, and it shows up in that order.
pub fn order_per_sender(sender: &str, order: &[&str], rows: &[Row]) -> Option<Failure> {
    let seen: Vec<&str> = rows
        .iter()
        .filter(|row| row.kind == Kind::AgentMessage && row.sender.as_deref() == Some(sender))
        .map(|row| row.text.as_str())
        .filter(|text| order.contains(text))
        .collect();
    if seen == order {
        return None;
    }
    Some(Failure {
        id: Some(sender.to_string()),
        detail: format!("{sender} delivered {seen:?}, sent {order:?}"),
        rows: rows
            .iter()
            .filter(|row| row.sender.as_deref() == Some(sender))
            .map(|row| row.raw.clone())
            .collect(),
    })
}

/// Every id shares `turn`.
pub fn in_turn(ids: &[String], turn: &str, rows: &[Row]) -> Vec<Failure> {
    deliveries(rows)
        .filter(|row| ids.iter().any(|id| id == &row.id))
        .filter(|row| row.turn_id.as_deref() != Some(turn))
        .map(|row| Failure {
            id: Some(row.id.clone()),
            detail: format!(
                "{} is in turn {}, not {turn}",
                row.id,
                row.turn_id.as_deref().unwrap_or("(none)")
            ),
            rows: vec![row.raw.clone()],
        })
        .collect()
}

/// No id shows up in `turn` (the turn they were queued behind).
pub fn not_in_turn(ids: &[String], turn: &str, rows: &[Row]) -> Vec<Failure> {
    deliveries(rows)
        .filter(|row| ids.iter().any(|id| id == &row.id) && row.turn_id.as_deref() == Some(turn))
        .map(|row| Failure {
            id: Some(row.id.clone()),
            detail: format!("{} was delivered in the earlier turn {turn}", row.id),
            rows: vec![row.raw.clone()],
        })
        .collect()
}

/// Finish notices whose text mentions `token`.
pub fn notices_about<'a>(rows: &'a [Row], token: &str) -> Vec<&'a Row> {
    rows.iter()
        .filter(|row| row.kind == Kind::Notice && row.text.contains(token))
        .collect()
}

pub fn notice_failure(token: &str, found: &[&Row]) -> Failure {
    Failure {
        id: Some(token.to_string()),
        detail: format!("{token} has {} finish notices, expected 1", found.len()),
        rows: found.iter().map(|row| row.raw.clone()).collect(),
    }
}

/// The agent's snapshot says nothing is running.
pub fn idle(agent: &Value) -> bool {
    let status = agent["status"].as_str().unwrap_or("");
    let no_turn = agent.get("activeTurn").is_none_or(Value::is_null);
    (status == "idle" || status == "closed") && no_turn
}

/// A send the trace already has an answer for: a message id and a disposition.
#[derive(Clone, Debug)]
pub struct Ack {
    pub host: String,
    pub agent: String,
    pub message_id: String,
    /// The sender was told this one was not delivered, so it may be missing.
    pub excused: bool,
}

/// What one look at the targets says. `Wait` means a host is still down,
/// or a target is not idle with an empty queue, and nothing is doubled yet.
#[derive(Debug)]
pub enum Judge {
    Wait,
    Pass { sends: usize },
    Fail(Vec<Failure>),
}

/// One target's timeline and snapshot, once its host answered.
pub struct Sample<'a> {
    pub host: &'a str,
    pub agent: &'a str,
    pub rows: &'a [Row],
    pub snapshot: &'a Value,
}

/// The sender was told the prompt did not land: a `PromptEnded` or
/// `Undelivered` answer, a failed wait, or a send that answered an error.
/// A down link is not that answer.
pub fn told_not_delivered(disposition: &str, error: Option<&str>) -> bool {
    if lost_word(disposition) || error.is_some_and(lost_word) {
        return true;
    }
    match disposition.to_ascii_lowercase().as_str() {
        "error" | "refused" | "failed" => return true,
        _ => {}
    }
    matches!(
        error.map(str::trim).filter(|error| !error.is_empty()),
        Some(error) if !link_down(error)
    )
}

fn lost_word(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("undelivered")
        || text.contains("not delivered")
        || text.contains("promptended")
        || text.contains("prompt ended")
}

/// Idle, and nothing left queued behind a turn. A snapshot that does not
/// say either way is empty once the agent is idle.
fn ready(agent: &Value) -> bool {
    idle(agent) && queued_of(agent) == 0
}

fn queued_of(agent: &Value) -> u64 {
    if let Some(count) = agent.get("queued").and_then(Value::as_u64) {
        return count;
    }
    if agent.get("queued") == Some(&Value::Bool(true)) {
        return 1;
    }
    for key in ["queue", "inbox"] {
        if let Some(items) = agent.get(key).and_then(Value::as_array) {
            return items.len() as u64;
        }
    }
    0
}

/// Each acknowledged id is in its target's timeline at most once, and
/// exactly once unless `excused`. A missing id is not a failure while that
/// target is still busy or still has a queue.
pub fn judge(acks: &[Ack], samples: &[Sample<'_>]) -> Judge {
    let mut failures = Vec::new();
    let mut waiting = false;
    for ack in acks {
        let Some(sample) = samples
            .iter()
            .find(|sample| sample.host == ack.host && sample.agent == ack.agent)
        else {
            waiting = true;
            continue;
        };
        if !ready(sample.snapshot) {
            waiting = true;
        }
        let Some(failure) = once(std::slice::from_ref(&ack.message_id), sample.rows)
            .into_iter()
            .next()
        else {
            continue;
        };
        let missing = failure.detail.ends_with("appears 0 times");
        if missing && (ack.excused || !ready(sample.snapshot)) {
            continue;
        }
        failures.push(failure);
    }
    if !failures.is_empty() {
        return Judge::Fail(failures);
    }
    if waiting {
        Judge::Wait
    } else {
        Judge::Pass { sends: acks.len() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::rows;

    fn entry(turn: &str, seq: u64, item: Value) -> Value {
        serde_json::json!({
            "turnId": turn,
            "seqStart": seq,
            "item": item,
        })
    }

    fn agent_message(id: &str, text: &str) -> Value {
        serde_json::json!({
            "type": "tool_call",
            "name": "agent_message",
            "callId": format!("paseo-agent-message:{id}"),
            "agentMessage": {
                "event": "message",
                "text": text,
                "sender": {"id": "sender-a"}
            }
        })
    }

    #[test]
    fn a_long_burst_is_allowed_the_windows_it_spans_plus_the_waves() {
        let cap = Duration::from_millis(10_000);
        // Under one cap: one window, plus the two waves and the race turn.
        assert_eq!(turns_allowed(Duration::from_millis(1), cap, 2), 4);
        assert_eq!(turns_allowed(cap, cap, 2), 4);
        // An empty burst adds no window, which is what a storm allowed before.
        assert_eq!(turns_allowed(Duration::ZERO, cap, 2), 3);
        // 27.8 s across a 10 s cap is three windows. Four turns fit; the old
        // fixed allowance of three did not.
        assert_eq!(turns_allowed(Duration::from_millis(27_779), cap, 2), 6);
        assert_eq!(turns_allowed(Duration::from_millis(20_000), cap, 2), 5);
        assert_eq!(turns_allowed(Duration::from_millis(20_001), cap, 2), 6);
    }

    #[test]
    fn an_answer_after_the_slow_turn_ended_is_timing() {
        assert!(answered_after(5_000, Some(4_000)));
        assert!(!answered_after(4_000, Some(4_000)));
        assert!(!answered_after(5_000, None));
    }

    #[test]
    fn a_down_link_is_told_apart_from_a_missed_message() {
        assert!(link_down("beta: not connected"));
        assert!(link_down(
            "Agent a is on another host: The Reef's connection to this host closed before it answered."
        ));
        assert!(link_down(
            "Agent a is not on this host, and no Reef is connected to route it"
        ));
        assert!(link_down(
            "Agent a not found on the hosts that are connected; 1 host is offline or reconnecting (halt); try again shortly."
        ));
        assert!(!link_down("m1 appears 0 times"));
        assert!(!link_down("m1 appears 2 times"));
        assert!(!link_down(
            "Agent a not found on this host or any other in the fleet."
        ));
        assert!(!link_down("note-local-0 has 2 finish notices, expected 1"));
    }

    #[test]
    fn a_duplicated_or_missing_message_fails_the_check() {
        let entries = vec![
            entry("t1", 1, agent_message("m1", "one")),
            entry("t1", 2, agent_message("m1", "one")),
            entry(
                "t1",
                3,
                serde_json::json!({
                    "type": "user_message",
                    "messageId": "person-1",
                    "text": "go"
                }),
            ),
        ];
        let found = rows(&entries);
        let failures = once(&["m1".into(), "m2".into(), "person-1".into()], &found);
        let duplicated = failures
            .iter()
            .find(|failure| failure.id.as_deref() == Some("m1"));
        let missing = failures
            .iter()
            .find(|failure| failure.id.as_deref() == Some("m2"));
        assert_eq!(duplicated.unwrap().detail, "m1 appears 2 times");
        assert_eq!(duplicated.unwrap().rows.len(), 2, "the rows that broke it");
        assert_eq!(missing.unwrap().detail, "m2 appears 0 times");
        assert!(
            failures
                .iter()
                .all(|failure| failure.id.as_deref() != Some("person-1"))
        );
    }

    fn idle_snapshot() -> Value {
        serde_json::json!({"status": "idle", "activeTurn": null})
    }

    fn running_snapshot() -> Value {
        serde_json::json!({"status": "running", "activeTurn": {"turnId": "t-slow"}})
    }

    fn queued_snapshot() -> Value {
        serde_json::json!({"status": "idle", "activeTurn": null, "queued": 1})
    }

    /// A trace with one acknowledged send of `m1` to `target-1` on `beta`.
    fn trace_acks(disposition: &str, error: Option<&str>) -> Vec<Ack> {
        let log = crate::trace::Log::new("storm", 1);
        log.agent("beta", "target-1");
        log.record_send(crate::trace::SentAt {
            host: "alpha".into(),
            agent: "sender-1".into(),
            text: "send queue target-1 hello".into(),
            sent_at: 1,
            answered_at: 2,
            disposition: disposition.into(),
            message_id: "m1".into(),
            turn_id: None,
            error: error.map(str::to_string),
        });
        let acks = log.acknowledged();
        assert_eq!(acks.len(), 1, "the send was acknowledged");
        assert_eq!(acks[0].host, "beta");
        assert_eq!(acks[0].agent, "target-1");
        assert_eq!(acks[0].message_id, "m1");
        acks
    }

    fn sample<'a>(rows: &'a [crate::rows::Row], snapshot: &'a Value) -> Sample<'a> {
        Sample {
            host: "beta",
            agent: "target-1",
            rows,
            snapshot,
        }
    }

    #[test]
    fn a_doubled_acknowledged_message_fails_the_late_check() {
        let acks = trace_acks("queued", None);
        assert!(!acks[0].excused);
        let entries = vec![
            entry("t1", 1, agent_message("m1", "hello")),
            entry("t1", 2, agent_message("m1", "hello")),
        ];
        let found = rows(&entries);
        // Still in the turn it was queued behind: a second copy fails now.
        let judge = judge(&acks, &[sample(&found, &running_snapshot())]);
        match judge {
            Judge::Fail(failures) => {
                assert_eq!(failures.len(), 1);
                assert_eq!(failures[0].id.as_deref(), Some("m1"));
                assert_eq!(failures[0].detail, "m1 appears 2 times");
                assert_eq!(failures[0].rows.len(), 2);
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_acknowledged_message_fails_the_late_check() {
        let acks = trace_acks("queued", None);
        let found = rows(&[]);
        let idle = idle_snapshot();
        let judge = judge(&acks, &[sample(&found, &idle)]);
        match judge {
            Judge::Fail(failures) => {
                assert_eq!(failures[0].id.as_deref(), Some("m1"));
                assert_eq!(failures[0].detail, "m1 appears 0 times");
                assert!(failures[0].rows.is_empty());
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn an_undelivered_acknowledgement_may_be_missing() {
        let acks = trace_acks("queued", Some("PromptEnded: Undelivered"));
        assert!(acks[0].excused);
        let found = rows(&[]);
        let idle = idle_snapshot();
        let judge = judge(&acks, &[sample(&found, &idle)]);
        assert!(
            matches!(judge, Judge::Pass { sends: 1 }),
            "told undelivered, so missing is allowed: {judge:?}"
        );
    }

    #[test]
    fn a_message_still_queued_passes_once_a_later_timeline_has_it() {
        let acks = trace_acks("steered", None);
        let empty = rows(&[]);
        let queued = queued_snapshot();
        let waiting = judge(&acks, &[sample(&empty, &queued)]);
        assert!(
            matches!(waiting, Judge::Wait),
            "still queued, so it is not missing yet: {waiting:?}"
        );
        let behind = running_snapshot();
        let still = judge(&acks, &[sample(&empty, &behind)]);
        assert!(
            matches!(still, Judge::Wait),
            "queued behind a turn is not missing yet: {still:?}"
        );
        let entries = vec![entry("t2", 1, agent_message("m1", "hello"))];
        let later = rows(&entries);
        let idle = idle_snapshot();
        let done = judge(&acks, &[sample(&later, &idle)]);
        assert!(
            matches!(done, Judge::Pass { sends: 1 }),
            "the later timeline has it once: {done:?}"
        );
    }
}
