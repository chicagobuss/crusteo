//! One scenario creates its own agents and ends on a check.
//!
//! Cross-host sends are echo's `send` command: the sender's session calls
//! `send_agent_prompt` on the MCP server Burrow handed it, which is the path
//! a CLI's tool call takes. The driver never sees that token.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use crate::check::{self, Ack, Judge, idle};
use crate::client::{Fleet, Outbound, Receipt};
use crate::report::{Failure, Scenario};
use crate::rows::{self, Row, deliveries};
use crate::trace::{self, Log, SentAt, Sink};

const PER_HOST: usize = 2;
const WAVES: usize = 2;
const BUSY_EACH: usize = 3;

const SCENARIOS: &[&str] = &[
    "storm", "busy", "steer", "stop", "close", "restart", "notices",
];

pub async fn run(
    fleet: &Fleet,
    which: &str,
    minutes: Option<u64>,
    trace: Option<&Path>,
    late_check: Duration,
) -> crate::report::Report {
    let mut sink = match Sink::create(trace) {
        Ok(sink) => sink,
        Err(detail) => {
            return crate::report::Report::from_scenarios(vec![Scenario::error("trace", detail)]);
        }
    };
    let names: Vec<&str> = match which {
        "all" => SCENARIOS.to_vec(),
        "soak" => vec!["soak"],
        other if SCENARIOS.contains(&other) => vec![other],
        other => {
            return crate::report::Report::from_scenarios(vec![Scenario::error(
                other,
                format!("unknown scenario {other}"),
            )]);
        }
    };
    let mut scenarios = Vec::new();
    for name in names {
        scenarios.push(one(fleet, name, minutes, 1, &mut sink, late_check).await);
    }
    if which == "all" && minutes.is_some() {
        scenarios.push(one(fleet, "soak", minutes, 1, &mut sink, late_check).await);
    }
    crate::report::Report::from_scenarios(scenarios)
}

async fn one(
    fleet: &Fleet,
    name: &str,
    minutes: Option<u64>,
    round: u64,
    sink: &mut Sink,
    late_check: Duration,
) -> Scenario {
    if name == "soak" {
        return soak(fleet, minutes, sink, late_check).await;
    }
    play(fleet, name, round, sink, late_check).await.scenario
}

struct Played {
    scenario: Scenario,
    late_ran: bool,
    late_passed: bool,
}

async fn play(
    fleet: &Fleet,
    name: &str,
    round: u64,
    sink: &mut Sink,
    late_check: Duration,
) -> Played {
    let log = Log::new(name, round);
    let scenario = match name {
        "storm" => storm(fleet, &log).await,
        "busy" => busy(fleet, &log).await,
        "steer" => steer(fleet, &log).await,
        "stop" => stop(fleet, &log).await,
        "close" => close(fleet, &log).await,
        "restart" => restart(fleet, &log).await,
        "notices" => notices(fleet, &log).await,
        other => Scenario::error(other, format!("unknown scenario {other}")),
    };
    let (scenario, late_ran, late_passed) = check_late(fleet, &log, scenario, late_check).await;
    cleanup(fleet, &log).await;
    sink.write(&log, &scenario);
    Played {
        scenario,
        late_ran,
        late_passed,
    }
}

struct Made<'a> {
    fleet: &'a Fleet,
    log: &'a Log,
}

impl<'a> Made<'a> {
    fn new(fleet: &'a Fleet, log: &'a Log) -> Self {
        Self { fleet, log }
    }

    async fn echo(&mut self, host: &str, title: &str) -> Result<String, String> {
        let id = self.fleet.create_echo(host, title).await?;
        self.log.agent(host, &id);
        Ok(id)
    }
}

async fn cleanup(fleet: &Fleet, log: &Log) {
    for (host, agent) in log.created() {
        let _ = fleet.delete(&host, &agent).await;
    }
}

struct Sent {
    message_id: String,
    disposition: String,
    answered_at: u64,
}

fn fresh(prefix: &str) -> String {
    static STEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let step = STEP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{nanos:x}-{step}")
}

fn hosts_of(fleet: &Fleet) -> Result<Vec<String>, String> {
    let names = fleet.names();
    if names.len() < 2 {
        return Err("this scenario needs at least two hosts".into());
    }
    Ok(names.into_iter().map(str::to_string).collect())
}

async fn originate(
    fleet: &Fleet,
    log: &Log,
    host: &str,
    sender: &str,
    command: &str,
) -> Result<Sent, String> {
    let sent_at = trace::now_ms();
    let receipt = fleet
        .send(
            host,
            Outbound {
                agent: sender.to_string(),
                text: command.to_string(),
                message_id: None,
                source_agent: None,
                behavior: None,
            },
        )
        .await?;
    if !receipt.accepted {
        return Err(receipt
            .error
            .unwrap_or_else(|| format!("{host} refused {command}")));
    }
    let turn = receipt
        .turn_id
        .ok_or_else(|| format!("{command} started no turn"))?;
    let waited = fleet.wait_turn(host, sender, &turn, 70_000).await?;
    if waited["status"] == "error" {
        return Err(waited["error"]
            .as_str()
            .unwrap_or("the sender's turn failed")
            .to_string());
    }
    let last = waited["lastMessage"].as_str().unwrap_or("");
    let mut sent = parse_sent(last).ok_or_else(|| format!("sender replied {last:?}"))?;
    sent.answered_at = trace::now_ms();
    log.record_send(SentAt {
        host: host.to_string(),
        agent: sender.to_string(),
        text: command.to_string(),
        sent_at,
        answered_at: sent.answered_at,
        disposition: sent.disposition.clone(),
        message_id: sent.message_id.clone(),
        turn_id: None,
        error: None,
    });
    Ok(sent)
}

fn parse_sent(text: &str) -> Option<Sent> {
    let rest = text.trim().strip_prefix("sent ")?;
    let (disposition, id) = rest.split_once(' ')?;
    if disposition.is_empty() || id.is_empty() || id.contains(char::is_whitespace) {
        return None;
    }
    Some(Sent {
        message_id: id.to_string(),
        disposition: disposition.to_string(),
        answered_at: 0,
    })
}

async fn slow(fleet: &Fleet, log: &Log, host: &str, agent: &str) -> Result<String, String> {
    let sent_at = trace::now_ms();
    let receipt = fleet
        .send(
            host,
            Outbound {
                agent: agent.to_string(),
                text: "slow hold".into(),
                message_id: None,
                source_agent: None,
                behavior: None,
            },
        )
        .await?;
    if !receipt.accepted {
        return Err(receipt.error.unwrap_or_else(|| "slow was refused".into()));
    }
    let turn = receipt
        .turn_id
        .ok_or_else(|| "slow started no turn".to_string())?;
    log.slow(host, agent, sent_at, &turn);
    Ok(turn)
}

/// Waits until every id is in the timeline and the agent has been idle for
/// one quiet window, so nothing is still collecting.
async fn delivered(
    fleet: &Fleet,
    host: &str,
    agent: &str,
    ids: &[String],
    timeout: Duration,
) -> Result<Vec<Row>, String> {
    let quiet = fleet.config().quiet();
    let deadline = Instant::now() + timeout;
    loop {
        let rows = fleet.rows(host, agent).await?;
        let snapshot = fleet.agent(host, agent).await?;
        if all_present(ids, &rows) && idle(&snapshot) {
            tokio::time::sleep(quiet).await;
            let rows = fleet.rows(host, agent).await?;
            let snapshot = fleet.agent(host, agent).await?;
            if all_present(ids, &rows) && idle(&snapshot) {
                return Ok(rows);
            }
        }
        if Instant::now() >= deadline {
            return fleet.rows(host, agent).await;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn all_present(ids: &[String], rows: &[Row]) -> bool {
    ids.iter()
        .all(|id| deliveries(rows).any(|row| row.id == *id))
}

fn queued_count(ids: &[String], rows: &[Row], agent: &Value) -> usize {
    if idle(agent) && all_present(ids, rows) {
        0
    } else {
        ids.iter()
            .filter(|id| !deliveries(rows).any(|row| row.id == **id))
            .count()
    }
}

async fn storm(fleet: &Fleet, log: &Log) -> Scenario {
    let mut made = Made::new(fleet, log);
    let result = storm_run(fleet, &mut made).await;
    settled("storm", result, log)
}

async fn storm_run(fleet: &Fleet, made: &mut Made<'_>) -> Result<Scenario, String> {
    let hosts = hosts_of(fleet)?;
    let target_host = hosts.last().unwrap().clone();
    let sender_hosts: Vec<&str> = hosts[..hosts.len() - 1]
        .iter()
        .map(String::as_str)
        .collect();
    let target = made.echo(&target_host, "storm-target").await?;
    let status = fleet.status(&target_host).await?;
    if status["serverId"].as_str().is_none() {
        return Err("status gave no server".into());
    }
    let mut senders = Vec::new();
    for host in &sender_hosts {
        for index in 0..PER_HOST {
            let agent = made.echo(host, &format!("storm-{host}-{index}")).await?;
            senders.push(((*host).to_string(), agent));
        }
    }
    let listed = fleet.list_agents(&target_host).await?;
    if !listed.iter().any(|agent| agent["id"] == target) {
        return Err(format!("{target} was not in the agent list"));
    }
    let target_for_send = target.clone();
    let fleet = fleet.clone();
    let started = Instant::now();
    let mut joins = Vec::new();
    for (host, agent) in senders {
        let (fleet, target) = (fleet.clone(), target_for_send.clone());
        let log = made.log.clone();
        joins.push(tokio::spawn(async move {
            let mut sent = Vec::new();
            for wave in 0..WAVES {
                let text = format!("s-{host}-{agent}-{wave}");
                let one = originate(
                    &fleet,
                    &log,
                    &host,
                    &agent,
                    &format!("send queue {target} {text}"),
                )
                .await?;
                sent.push((text, one));
            }
            Ok::<_, String>(sent)
        }));
    }
    let mut ids = Vec::new();
    for join in joins {
        for (_text, sent) in join.await.map_err(|error| error.to_string())?? {
            ids.push(sent.message_id);
        }
    }
    let burst = started.elapsed();
    let rows = delivered(
        &fleet,
        &target_host,
        &target,
        &ids,
        fleet.config().cap()
            + fleet.config().quiet() * (WAVES as u32 + 2)
            + Duration::from_secs(20),
    )
    .await?;
    let snapshot = fleet.agent(&target_host, &target).await?;
    let mut failures = Vec::new();
    keep(made.log, "once", check::once(&ids, &rows), &mut failures);
    let turns = check::turns_of(&ids, &rows);
    // Each wave is its own window, plus one turn for a window that races
    // the last arrival. A burst longer than the cap opens more windows.
    let allowed = check::turns_allowed(burst, fleet.config().cap(), WAVES);
    if turns.len() > allowed {
        let detail = format!(
            "{} turns, batching allows {allowed} (burst {} ms, cap {} ms)",
            turns.len(),
            burst.as_millis(),
            fleet.config().cap().as_millis()
        );
        made.log.check("turns", false, &detail);
        failures.push(Failure {
            id: None,
            detail,
            rows: Vec::new(),
        });
    } else {
        made.log.check("turns", true, "");
    }
    let queued = queued_count(&ids, &rows, &snapshot);
    if queued != 0 {
        let detail = format!("{queued} messages still not in the timeline");
        made.log.check("queued", false, &detail);
        failures.push(Failure {
            id: None,
            detail,
            rows: Vec::new(),
        });
    } else {
        made.log.check("queued", true, "");
    }
    let counts = json!({
        "messages": ids.len(),
        "turns": turns.len(),
        "allowedTurns": allowed,
        "queued": queued,
    });
    Ok(finish("storm", counts, failures, made.log))
}

async fn busy(fleet: &Fleet, log: &Log) -> Scenario {
    let mut made = Made::new(fleet, log);
    let result = busy_run(fleet, &mut made).await;
    settled("busy", result, log)
}

async fn busy_run(fleet: &Fleet, made: &mut Made<'_>) -> Result<Scenario, String> {
    let hosts = hosts_of(fleet)?;
    let target_host = hosts[0].clone();
    let sender_host = hosts[1].clone();
    let target = made.echo(&target_host, "busy-target").await?;
    let mut senders = Vec::new();
    for index in 0..2 {
        senders.push(
            made.echo(&sender_host, &format!("busy-sender-{index}"))
                .await?,
        );
    }
    let slow_turn = slow(fleet, made.log, &target_host, &target).await?;
    let mut ids = Vec::new();
    let mut orders: Vec<(String, Vec<String>)> = Vec::new();
    for sender in &senders {
        let mut texts = Vec::new();
        for index in 0..BUSY_EACH {
            let text = format!("b-{sender}-{index}");
            let sent = originate(
                fleet,
                made.log,
                &sender_host,
                sender,
                &format!("send queue {target} {text}"),
            )
            .await?;
            if sent.disposition != "queued" {
                return not_queued(
                    fleet,
                    made.log,
                    &sent,
                    &Held {
                        name: "busy",
                        host: &target_host,
                        agent: &target,
                        turn: &slow_turn,
                        text: &text,
                    },
                )
                .await;
            }
            ids.push(sent.message_id);
            texts.push(text);
        }
        orders.push((sender.clone(), texts));
    }
    let finished = fleet
        .wait_turn(&target_host, &target, &slow_turn, 70_000)
        .await?;
    if finished["status"] == "error" {
        return Err(format!(
            "the slow turn failed: {}",
            finished["error"].as_str().unwrap_or("unknown")
        ));
    }
    remember_slow(fleet, made.log, &target_host, &target, &slow_turn).await;
    let rows = delivered(
        fleet,
        &target_host,
        &target,
        &ids,
        fleet.config().cap() + Duration::from_secs(20),
    )
    .await?;
    let mut failures = Vec::new();
    keep(made.log, "once", check::once(&ids, &rows), &mut failures);
    keep(
        made.log,
        "not_in_turn",
        check::not_in_turn(&ids, &slow_turn, &rows),
        &mut failures,
    );
    for (sender, texts) in &orders {
        let borrowed: Vec<&str> = texts.iter().map(String::as_str).collect();
        if let Some(failure) = check::order_per_sender(sender, &borrowed, &rows) {
            made.log.check("order", false, &failure.detail);
            failures.push(failure);
        } else {
            made.log.check("order", true, "");
        }
    }
    let turns = check::turns_of(&ids, &rows);
    let counts = json!({
        "messages": ids.len(),
        "turns": turns.len(),
        "afterSlow": !turns.contains(&slow_turn),
    });
    Ok(finish("busy", counts, failures, made.log))
}

async fn steer(fleet: &Fleet, log: &Log) -> Scenario {
    let mut made = Made::new(fleet, log);
    let result = steer_run(fleet, &mut made).await;
    settled("steer", result, log)
}

async fn steer_run(fleet: &Fleet, made: &mut Made<'_>) -> Result<Scenario, String> {
    let hosts = hosts_of(fleet)?;
    let target_host = hosts[0].clone();
    let sender_host = hosts[1].clone();
    let target = made.echo(&target_host, "steer-target").await?;
    let sender = made.echo(&sender_host, "steer-sender").await?;
    let slow_turn = slow(fleet, made.log, &target_host, &target).await?;
    let sent = originate(
        fleet,
        made.log,
        &sender_host,
        &sender,
        &format!("send steer {target} into-the-turn"),
    )
    .await?;
    let mut failures = Vec::new();
    // Paseo 0.19.1 answers at admission: a steer's receipt says queued
    // until a turn takes it, so where it landed is what the rows show.
    if !matches!(sent.disposition.as_str(), "steered" | "queued") {
        let detail = format!("receipt says {}, not steered or queued", sent.disposition);
        made.log.check("steered", false, &detail);
        failures.push(Failure {
            id: Some(sent.message_id.clone()),
            detail,
            rows: Vec::new(),
        });
    } else {
        made.log.check("steered", true, "");
    }
    let _ = fleet
        .wait_turn(&target_host, &target, &slow_turn, 70_000)
        .await?;
    remember_slow(fleet, made.log, &target_host, &target, &slow_turn).await;
    let entries = fleet.timeline(&target_host, &target).await?;
    let rows = rows::rows(&entries);
    let once = check::once(std::slice::from_ref(&sent.message_id), &rows);
    let in_slow = check::in_turn(std::slice::from_ref(&sent.message_id), &slow_turn, &rows);
    // A send answered after the slow turn ended on its own (a sender on a
    // slow link) rightly starts the next turn: that is timing, as long as
    // it was delivered exactly once. One that joined the slow turn is not:
    // the echo turn ends as a steer joins it, so its answer, given at
    // admission, can come a moment after that end.
    if matches!(sent.disposition.as_str(), "started" | "queued")
        && once.is_empty()
        && !in_slow.is_empty()
        && let Ok(span) = slow_span(fleet, &target_host, &target, &slow_turn).await
        && check::answered_after(sent.answered_at, span.ended)
    {
        made.log
            .check("once", true, "delivered once after the slow turn");
        let detail =
            "timing: the steer was answered after the slow turn ended, and started the next turn"
                .to_string();
        return Ok(Scenario::unavailable(
            "steer",
            detail,
            made.log.hosts(),
            true,
        ));
    }
    keep(made.log, "once", once, &mut failures);
    keep(made.log, "in_turn", in_slow, &mut failures);
    let reply = rows::assistant_text(&entries, &slow_turn);
    if !reply.contains("steered:") {
        let detail = format!("the reply does not show steered: {reply:?}");
        made.log.check("reply", false, &detail);
        failures.push(Failure {
            id: Some(slow_turn.clone()),
            detail,
            rows: Vec::new(),
        });
    } else {
        made.log.check("reply", true, "");
    }
    let counts = json!({
        "disposition": sent.disposition,
        "inTurn": rows.iter().any(|row| row.id == sent.message_id && row.turn_id.as_deref() == Some(slow_turn.as_str())),
    });
    Ok(finish("steer", counts, failures, made.log))
}

async fn stop(fleet: &Fleet, log: &Log) -> Scenario {
    let mut made = Made::new(fleet, log);
    let result = stop_run(fleet, &mut made).await;
    settled("stop", result, log)
}

async fn stop_run(fleet: &Fleet, made: &mut Made<'_>) -> Result<Scenario, String> {
    let hosts = hosts_of(fleet)?;
    let target_host = hosts[0].clone();
    let sender_host = hosts[1].clone();
    let target = made.echo(&target_host, "stop-target").await?;
    let sender = made.echo(&sender_host, "stop-sender").await?;
    let slow_turn = slow(fleet, made.log, &target_host, &target).await?;
    let mut ids = Vec::new();
    for index in 0..2 {
        let text = format!("held-{index}");
        let sent = originate(
            fleet,
            made.log,
            &sender_host,
            &sender,
            &format!("send queue {target} {text}"),
        )
        .await?;
        if sent.disposition != "queued" {
            return not_queued(
                fleet,
                made.log,
                &sent,
                &Held {
                    name: "stop",
                    host: &target_host,
                    agent: &target,
                    turn: &slow_turn,
                    text: &text,
                },
            )
            .await;
        }
        ids.push(sent.message_id);
    }
    // A slow link can hold the sends past the slow turn's own end: then
    // there is nothing for the Stop to hold (checked below). Whether the
    // turn still ran is read from the agent itself: a turn cut off writes
    // no row of its own, so its last row can be its prompt, long before.
    let running = fleet.agent(&target_host, &target).await?["activeTurn"]["turnId"].as_str()
        == Some(slow_turn.as_str());
    fleet.cancel(&target_host, &target).await?;
    let person = fresh("person");
    let sent_at = trace::now_ms();
    let receipt = fleet
        .send(
            &target_host,
            Outbound {
                agent: target.clone(),
                text: "after the stop".into(),
                message_id: Some(person.clone()),
                source_agent: None,
                behavior: None,
            },
        )
        .await?;
    note_direct(
        made.log,
        &target_host,
        &target,
        "after the stop",
        sent_at,
        &receipt,
    );
    if !receipt.accepted {
        return Err(receipt
            .error
            .unwrap_or_else(|| "the prompt after Stop was refused".into()));
    }
    let person_turn = receipt
        .turn_id
        .ok_or_else(|| "the prompt after Stop started no turn".to_string())?;
    let _ = fleet
        .wait_turn(&target_host, &target, &person_turn, 30_000)
        .await?;
    remember_slow(fleet, made.log, &target_host, &target, &slow_turn).await;
    // Paseo 0.19.1: the person's prompt runs alone and reopens what the
    // Stop held, which goes after its turn (delivery.test.ts:1711, :3372).
    let rows = delivered(
        fleet,
        &target_host,
        &target,
        &ids,
        fleet.config().cap() + Duration::from_secs(20),
    )
    .await?;
    let mut failures = Vec::new();
    keep(made.log, "once", check::once(&ids, &rows), &mut failures);
    keep(
        made.log,
        "once",
        check::once(std::slice::from_ref(&person), &rows),
        &mut failures,
    );
    // The slow turn ended before the Stop went out: the queued messages
    // rightly went in the next turn, and the Stop held nothing. Timing,
    // once every message was delivered exactly once.
    if failures.is_empty() && !running {
        let detail = "timing: the slow turn ended before the Stop, so nothing was held".to_string();
        made.log.check("in_turn", false, &detail);
        return Ok(Scenario::unavailable(
            "stop",
            detail,
            made.log.hosts(),
            true,
        ));
    }
    keep(
        made.log,
        "not_in_turn",
        check::not_in_turn(&ids, &person_turn, &rows),
        &mut failures,
    );
    keep(
        made.log,
        "not_in_turn",
        check::not_in_turn(&ids, &slow_turn, &rows),
        &mut failures,
    );
    let counts = json!({
        "held": ids.len(),
        "afterPrompt": ids.iter().all(|id| {
            deliveries(&rows).any(|row| {
                row.id == *id
                    && row.turn_id.is_some()
                    && row.turn_id.as_deref() != Some(person_turn.as_str())
            })
        }),
    });
    Ok(finish("stop", counts, failures, made.log))
}

async fn echo_reply(
    fleet: &Fleet,
    log: &Log,
    host: &str,
    agent: &str,
    text: &str,
) -> Result<String, String> {
    let sent_at = trace::now_ms();
    let receipt = fleet
        .send(
            host,
            Outbound {
                agent: agent.to_string(),
                text: text.to_string(),
                message_id: None,
                source_agent: None,
                behavior: None,
            },
        )
        .await?;
    note_direct(log, host, agent, text, sent_at, &receipt);
    if !receipt.accepted {
        return Err(receipt
            .error
            .unwrap_or_else(|| format!("{host} refused {text}")));
    }
    let turn = receipt
        .turn_id
        .ok_or_else(|| format!("{text} started no turn"))?;
    let waited = fleet.wait_turn(host, agent, &turn, 70_000).await?;
    if waited["status"] == "error" {
        return Err(waited["error"]
            .as_str()
            .unwrap_or("the turn failed")
            .to_string());
    }
    Ok(waited["lastMessage"].as_str().unwrap_or("").to_string())
}

async fn close(fleet: &Fleet, log: &Log) -> Scenario {
    let mut made = Made::new(fleet, log);
    let result = close_run(fleet, &mut made).await;
    settled("close", result, log)
}

async fn close_run(fleet: &Fleet, made: &mut Made<'_>) -> Result<Scenario, String> {
    let hosts = hosts_of(fleet)?;
    let target_host = hosts[0].clone();
    let sender_host = hosts[1].clone();
    let target = made.echo(&target_host, "close-target").await?;
    let sender = made.echo(&sender_host, "close-sender").await?;
    let helper = made.echo(&target_host, "close-helper").await?;
    let slow_turn = slow(fleet, made.log, &target_host, &target).await?;
    let mut ids = Vec::new();
    for index in 0..2 {
        let text = format!("close-msg-{index}");
        let sent = originate(
            fleet,
            made.log,
            &sender_host,
            &sender,
            &format!("send queue {target} {text}"),
        )
        .await?;
        if sent.disposition != "queued" {
            // Timing when the send was answered after the slow turn ended.
            return not_queued(
                fleet,
                made.log,
                &sent,
                &Held {
                    name: "close",
                    host: &target_host,
                    agent: &target,
                    turn: &slow_turn,
                    text: &text,
                },
            )
            .await;
        }
        ids.push(sent.message_id);
    }
    let reply = echo_reply(
        fleet,
        made.log,
        &target_host,
        &helper,
        &format!("close {target}"),
    )
    .await?;
    if !reply.contains(&format!("closed {target}")) {
        return Err(format!("close replied {reply:?}"));
    }
    remember_slow(fleet, made.log, &target_host, &target, &slow_turn).await;
    let rows = delivered(
        fleet,
        &target_host,
        &target,
        &ids,
        fleet.config().cap() + Duration::from_secs(20),
    )
    .await?;
    let mut failures = Vec::new();
    keep(made.log, "once", check::once(&ids, &rows), &mut failures);
    keep(
        made.log,
        "not_in_turn",
        check::not_in_turn(&ids, &slow_turn, &rows),
        &mut failures,
    );
    let turns = check::turns_of(&ids, &rows);
    let counts = json!({
        "messages": ids.len(),
        "turns": turns.len(),
        "survived": failures.is_empty(),
    });
    Ok(finish("close", counts, failures, made.log))
}

async fn restart(fleet: &Fleet, log: &Log) -> Scenario {
    let mut made = Made::new(fleet, log);
    let result = restart_run(fleet, &mut made).await;
    settled("restart", result, log)
}

async fn restart_run(fleet: &Fleet, made: &mut Made<'_>) -> Result<Scenario, String> {
    let hosts = hosts_of(fleet)?;
    let host = hosts[0].clone();
    if fleet.config().hook(&host, "restart").is_none() {
        return Err(format!("{host} has no restart hook"));
    }
    let target = made.echo(&host, "restart-target").await?;
    let sender = made.echo(&host, "restart-sender").await?;
    let slow_turn = slow(fleet, made.log, &host, &target).await?;
    let mut ids = Vec::new();
    for index in 0..2 {
        let id = fresh("restart");
        let text = format!("restart-msg-{index}");
        let sent_at = trace::now_ms();
        let receipt = fleet
            .send(
                &host,
                Outbound {
                    agent: target.clone(),
                    text: text.clone(),
                    message_id: Some(id.clone()),
                    source_agent: Some(sender.clone()),
                    behavior: Some("queue".into()),
                },
            )
            .await?;
        note_direct(made.log, &host, &target, &text, sent_at, &receipt);
        if !receipt.accepted || receipt.disposition != "queued" {
            return Err(format!(
                "restart-msg-{index} was {} ({})",
                receipt.disposition,
                receipt.error.unwrap_or_default()
            ));
        }
        ids.push(id);
    }
    fleet.hook(&host, "restart").await?;
    fleet.until_up(&host, Duration::from_secs(45)).await?;
    // From 0.3.0 the queue is saved and restored (Paseo 0.19.1's store,
    // delivery.ts start/restore): what was queued when Burrow stopped is
    // delivered after it starts again, once, and none of it went in the
    // turn the restart cut off.
    let rows = delivered(
        fleet,
        &host,
        &target,
        &ids,
        fleet.config().cap() + Duration::from_secs(30),
    )
    .await?;
    let mut failures = Vec::new();
    keep(made.log, "once", check::once(&ids, &rows), &mut failures);
    keep(
        made.log,
        "not_in_turn",
        check::not_in_turn(&ids, &slow_turn, &rows),
        &mut failures,
    );
    let counts = json!({
        "sent": ids.len(),
        "delivered": ids.iter().filter(|id| deliveries(&rows).any(|row| row.id == **id)).count(),
        "turns": check::turns_of(&ids, &rows).len(),
    });
    Ok(finish("restart", counts, failures, made.log))
}

async fn notices(fleet: &Fleet, log: &Log) -> Scenario {
    let mut made = Made::new(fleet, log);
    let result = notices_run(fleet, &mut made).await;
    settled("notices", result, log)
}

async fn notices_run(fleet: &Fleet, made: &mut Made<'_>) -> Result<Scenario, String> {
    let hosts = hosts_of(fleet)?;
    let local_host = hosts[0].clone();
    let other_host = hosts[1].clone();
    let caller = made.echo(&local_host, "notice-caller").await?;
    let local_target = made.echo(&local_host, "notice-local").await?;
    let remote_target = made.echo(&other_host, "notice-remote").await?;
    let mut failures = Vec::new();
    let mut local_notices = 0;
    for (index, target) in [&local_target, &local_target].into_iter().enumerate() {
        let token = format!("note-local-{index}");
        let found = one_notice(fleet, made.log, &local_host, &caller, target, &token).await?;
        local_notices += found.len();
        if found.len() != 1 {
            let refs: Vec<&Row> = found.iter().collect();
            let failure = check::notice_failure(&token, &refs);
            made.log.check("notice", false, &failure.detail);
            failures.push(failure);
        } else {
            made.log.check("notice", true, "");
        }
    }
    let token = "note-cross-0";
    let found = one_notice(fleet, made.log, &local_host, &caller, &remote_target, token).await?;
    let cross_notices = found.len();
    if found.len() != 1 {
        let refs: Vec<&Row> = found.iter().collect();
        let failure = check::notice_failure(token, &refs);
        made.log.check("notice", false, &failure.detail);
        failures.push(failure);
    } else {
        made.log.check("notice", true, "");
    }
    let counts = json!({
        "localNotices": local_notices,
        "localExpected": 2,
        "crossNotices": cross_notices,
        "crossExpected": 1,
    });
    Ok(finish("notices", counts, failures, made.log))
}

/// Waits out the quiet window after the first notice, then returns the
/// notices that mention `token`. A second copy that arrives late is counted.
async fn one_notice(
    fleet: &Fleet,
    log: &Log,
    host: &str,
    caller: &str,
    target: &str,
    token: &str,
) -> Result<Vec<Row>, String> {
    let _sent = originate(
        fleet,
        log,
        host,
        caller,
        &format!("send notify {target} {token}"),
    )
    .await?;
    let quiet = fleet.config().quiet();
    let deadline = Instant::now() + quiet + fleet.config().cap() + Duration::from_secs(15);
    let mut saw_at: Option<Instant> = None;
    let settle = quiet + Duration::from_millis(500);
    loop {
        let rows = fleet.rows(host, caller).await?;
        if !check::notices_about(&rows, token).is_empty() && saw_at.is_none() {
            saw_at = Some(Instant::now());
        }
        let settled = saw_at.is_some_and(|at| at.elapsed() >= settle);
        if settled || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let rows = fleet.rows(host, caller).await?;
    Ok(rows
        .into_iter()
        .filter(|row| row.kind == crate::rows::Kind::Notice && row.text.contains(token))
        .collect())
}

/// An unavailable round that already got an answer for some sends is
/// checked once those hosts answer again. A doubled or lost id fails the
/// round. The round stays unavailable when the check passes or the host
/// does not come back in time.
async fn check_late(
    fleet: &Fleet,
    log: &Log,
    scenario: Scenario,
    limit: Duration,
) -> (Scenario, bool, bool) {
    if scenario.unavailable.is_empty() {
        return (scenario, false, false);
    }
    let acks = log.acknowledged();
    if acks.is_empty() {
        return (scenario, false, false);
    }
    let outcome = poll_late(fleet, &acks, limit).await;
    apply_late(log, scenario, outcome)
}

enum LateOutcome {
    Passed { sends: usize },
    Failed(Vec<Failure>),
    TimedOut,
}

fn apply_late(log: &Log, mut scenario: Scenario, outcome: LateOutcome) -> (Scenario, bool, bool) {
    match outcome {
        LateOutcome::Passed { sends } => {
            let phrase = format!("late check passed ({sends} sends)");
            log.check("late", true, &phrase);
            if let Some(note) = scenario.unavailable.first_mut() {
                note.detail = format!("{}; {phrase}", note.detail);
            }
            (scenario, true, true)
        }
        LateOutcome::Failed(failures) => {
            for failure in &failures {
                log.check("late", false, &failure.detail);
            }
            let hosts = if scenario.hosts.is_empty() {
                log.hosts()
            } else {
                scenario.hosts.clone()
            };
            let failed =
                Scenario::fail(&scenario.name, scenario.counts.clone(), failures).with_hosts(hosts);
            (failed, true, false)
        }
        LateOutcome::TimedOut => {
            log.check("late", false, "late check timed out");
            if let Some(note) = scenario.unavailable.first_mut() {
                note.late_timeout = true;
            }
            (scenario, true, false)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stable {
    Missing,
    Passed,
}

fn held(slot: &mut Option<(Stable, Instant)>, kind: Stable, quiet: Duration) -> bool {
    if quiet.is_zero() {
        return true;
    }
    match *slot {
        Some((have, since)) if have == kind => since.elapsed() >= quiet,
        _ => {
            *slot = Some((kind, Instant::now()));
            false
        }
    }
}

fn targets_of(acks: &[Ack]) -> Vec<(String, String)> {
    let mut targets = Vec::new();
    for ack in acks {
        if targets
            .iter()
            .any(|(host, agent)| host == &ack.host && agent == &ack.agent)
        {
            continue;
        }
        targets.push((ack.host.clone(), ack.agent.clone()));
    }
    targets
}

struct Glance {
    host: String,
    agent: String,
    rows: Vec<Row>,
    snapshot: Value,
}

fn missing_only(failures: &[Failure]) -> bool {
    failures
        .iter()
        .all(|failure| failure.detail.ends_with("appears 0 times"))
}

/// Polls each target until the late check can be decided, or `limit` runs out.
async fn poll_late(fleet: &Fleet, acks: &[Ack], limit: Duration) -> LateOutcome {
    let deadline = Instant::now() + limit;
    let quiet = fleet.config().quiet();
    let targets = targets_of(acks);
    let mut stable: Option<(Stable, Instant)> = None;
    loop {
        let glances = fetch_all(fleet, &targets).await;
        let samples: Vec<check::Sample<'_>> = glances
            .iter()
            .map(|glance| check::Sample {
                host: &glance.host,
                agent: &glance.agent,
                rows: &glance.rows,
                snapshot: &glance.snapshot,
            })
            .collect();
        let covered = glances.len() == targets.len();
        let out_of_time = Instant::now() >= deadline;
        match check::judge(acks, &samples) {
            Judge::Fail(failures) if !missing_only(&failures) => {
                return LateOutcome::Failed(failures);
            }
            Judge::Fail(failures) => {
                if held(&mut stable, Stable::Missing, quiet) || out_of_time {
                    return LateOutcome::Failed(failures);
                }
            }
            Judge::Pass { sends } if covered => {
                if held(&mut stable, Stable::Passed, quiet) || out_of_time {
                    return LateOutcome::Passed { sends };
                }
            }
            Judge::Pass { .. } | Judge::Wait => stable = None,
        }
        if Instant::now() >= deadline {
            return LateOutcome::TimedOut;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return LateOutcome::TimedOut;
        }
        tokio::time::sleep(Duration::from_millis(200).min(left)).await;
    }
}

async fn fetch_all(fleet: &Fleet, targets: &[(String, String)]) -> Vec<Glance> {
    let mut glances = Vec::new();
    for (host, agent) in targets {
        if let Some(glance) = fetch_one(fleet, host, agent).await {
            glances.push(glance);
        }
    }
    glances
}

/// The host is back when its timeline or its status answers. The timeline
/// is what the check reads; a status on its own means try the timeline again.
async fn fetch_one(fleet: &Fleet, host: &str, agent: &str) -> Option<Glance> {
    let rows = match fleet.rows(host, agent).await {
        Ok(rows) => rows,
        Err(_) => {
            if fleet.status(host).await.is_err() {
                return None;
            }
            fleet.rows(host, agent).await.ok()?
        }
    };
    // No snapshot yet: treat the target as still busy so a missing id waits.
    let snapshot = fleet
        .agent(host, agent)
        .await
        .unwrap_or_else(|_| json!({"status": "running", "activeTurn": {"turnId": "late-check"}}));
    Some(Glance {
        host: host.to_string(),
        agent: agent.to_string(),
        rows,
        snapshot,
    })
}

async fn soak(
    fleet: &Fleet,
    minutes: Option<u64>,
    sink: &mut Sink,
    late_check: Duration,
) -> Scenario {
    let Some(minutes) = minutes.filter(|minutes| *minutes > 0) else {
        return Scenario::error("soak", "soak needs --minutes N".into());
    };
    let hosts = match hosts_of(fleet) {
        Ok(hosts) => hosts,
        Err(detail) => return Scenario::error("soak", detail),
    };
    let deadline = Instant::now() + Duration::from_secs(minutes.saturating_mul(60));
    let mut mix = vec!["storm", "busy", "steer", "stop", "close", "notices"];
    if fleet.config().hook(&hosts[0], "restart").is_some() {
        mix.push("restart");
    }
    let mut rounds = 0u64;
    let mut passed = 0u64;
    let mut failed = 0u64;
    let mut unavailable = 0u64;
    let mut late_checks = 0u64;
    let mut late_passed = 0u64;
    let mut failures = Vec::new();
    let mut notes = Vec::new();
    while Instant::now() < deadline {
        let name = mix[soak_pick(mix.len())];
        rounds += 1;
        let played = play(fleet, name, rounds, sink, late_check).await;
        if played.late_ran {
            late_checks += 1;
        }
        if played.late_passed {
            late_passed += 1;
        }
        let scenario = played.scenario;
        let hosts = scenario.hosts.clone();
        let host_list = hosts.join(",");
        if !scenario.passed {
            failed += 1;
            let detail = scenario
                .failures
                .first()
                .map(|failure| failure.detail.clone())
                .unwrap_or_else(|| "failed".into());
            let mut rows = Vec::new();
            for failure in scenario.failures {
                for row in failure.rows {
                    let trace = row.get("sends").is_some();
                    if trace || rows.len() < 4 {
                        rows.push(row);
                    }
                }
            }
            failures.push(Failure {
                id: Some(format!("{name}-{rounds}")),
                detail: format!("round {rounds} {name} FAIL hosts={host_list}: {detail}"),
                rows,
            });
        } else if let Some(note) = scenario.unavailable.first() {
            unavailable += 1;
            let kind = if note.late_timeout {
                "UNAVAILABLE (late check timed out)"
            } else if note.timing {
                "UNAVAILABLE (timing)"
            } else {
                "UNAVAILABLE"
            };
            notes.push(crate::report::Unavailable {
                detail: format!(
                    "round {rounds} {name} {kind} hosts={host_list}: {}",
                    note.detail
                ),
                timing: note.timing,
                late_timeout: note.late_timeout,
                hosts,
            });
        } else {
            passed += 1;
        }
    }
    let counts = json!({
        "rounds": rounds,
        "passed": passed,
        "failed": failed,
        "unavailable": unavailable,
        "lateChecks": late_checks,
        "latePassed": late_passed,
        "minutes": minutes,
    });
    let mut scenario = if failures.is_empty() {
        Scenario::pass("soak", counts)
    } else {
        Scenario::fail("soak", counts, failures)
    };
    scenario.unavailable = notes;
    scenario
}

fn soak_pick(len: usize) -> usize {
    static STEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let step = STEP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as u64)
        .unwrap_or(0);
    ((step.wrapping_mul(nanos | 1)) as usize) % len.max(1)
}

fn finish(name: &str, counts: Value, failures: Vec<Failure>, log: &Log) -> Scenario {
    let hosts = log.hosts();
    if failures.is_empty() {
        Scenario::pass(name, counts).with_hosts(hosts)
    } else {
        Scenario::fail(name, counts, failures).with_hosts(hosts)
    }
}

fn settled(name: &str, result: Result<Scenario, String>, log: &Log) -> Scenario {
    match result {
        Ok(scenario) if scenario.hosts.is_empty() => scenario.with_hosts(log.hosts()),
        Ok(scenario) => scenario,
        Err(detail) if check::link_down(&detail) => {
            Scenario::unavailable(name, detail.clone(), hosts_of_error(&detail, log), false)
        }
        Err(detail) => Scenario::error(name, detail).with_hosts(log.hosts()),
    }
}

/// The host a link error names, or every host the round had touched.
fn hosts_of_error(detail: &str, log: &Log) -> Vec<String> {
    if let Some(names) = detail
        .split("reconnecting (")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
    {
        let hosts: Vec<String> = names
            .split(',')
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        if !hosts.is_empty() {
            return hosts;
        }
    }
    if let Some((host, rest)) = detail.split_once(": ")
        && !host.contains(' ')
        && !host.is_empty()
        && check::link_down(rest)
    {
        return vec![host.to_string()];
    }
    log.hosts()
}

fn keep(log: &Log, name: &str, found: Vec<Failure>, into: &mut Vec<Failure>) {
    if found.is_empty() {
        log.check(name, true, "");
    } else {
        for failure in &found {
            log.check(name, false, &failure.detail);
        }
        into.extend(found);
    }
}

struct Span {
    started: Option<u64>,
    ended: Option<u64>,
}

async fn slow_span(fleet: &Fleet, host: &str, agent: &str, turn: &str) -> Result<Span, String> {
    let entries = fleet.timeline(host, agent).await?;
    let snapshot = fleet.agent(host, agent).await?;
    let (started, last) = rows::turn_bounds(&entries, turn);
    let running = snapshot["activeTurn"]["turnId"].as_str() == Some(turn);
    let as_u = |ms: i64| u64::try_from(ms).ok();
    Ok(Span {
        started: started.and_then(as_u),
        ended: if running { None } else { last.and_then(as_u) },
    })
}

async fn remember_slow(fleet: &Fleet, log: &Log, host: &str, agent: &str, turn: &str) {
    if let Ok(span) = slow_span(fleet, host, agent, turn).await {
        log.slow_bounds(span.started, span.ended);
    }
}

struct Held<'a> {
    name: &'a str,
    host: &'a str,
    agent: &'a str,
    turn: &'a str,
    text: &'a str,
}

/// `queued` was required and the answer said otherwise. A send whose answer
/// arrived after the slow turn ended is timing. One answered while that
/// turn was still running is a bug, and the round's trace is the report.
async fn not_queued(
    fleet: &Fleet,
    log: &Log,
    sent: &Sent,
    held: &Held<'_>,
) -> Result<Scenario, String> {
    let span = slow_span(fleet, held.host, held.agent, held.turn).await?;
    log.slow_bounds(span.started, span.ended);
    if check::answered_after(sent.answered_at, span.ended) {
        let rows = fleet.rows(held.host, held.agent).await?;
        if let Some(row) = deliveries(&rows).find(|row| row.id == sent.message_id) {
            log.set_turn(&sent.message_id, row.turn_id.clone());
        }
        let failures = check::once(std::slice::from_ref(&sent.message_id), &rows);
        if !failures.is_empty() {
            for failure in &failures {
                log.check("once", false, &failure.detail);
            }
            return Ok(Scenario::fail(held.name, json!({}), failures).with_hosts(log.hosts()));
        }
        log.check("once", true, "delivered once after the slow turn");
        let detail = format!(
            "timing: {} was {} after the slow turn ended",
            held.text, sent.disposition
        );
        log.check("queued", false, &detail);
        return Ok(Scenario::unavailable(held.name, detail, log.hosts(), true));
    }
    let detail = format!(
        "{} was {}, not queued behind the slow turn",
        held.text, sent.disposition
    );
    log.check("queued", false, &detail);
    Ok(Scenario::fail(
        held.name,
        json!({}),
        vec![Failure {
            id: Some(sent.message_id.clone()),
            detail,
            rows: vec![log.object()],
        }],
    )
    .with_hosts(log.hosts()))
}

fn note_direct(log: &Log, host: &str, agent: &str, text: &str, sent_at: u64, receipt: &Receipt) {
    log.record_send(SentAt {
        host: host.to_string(),
        agent: agent.to_string(),
        text: text.to_string(),
        sent_at,
        answered_at: trace::now_ms(),
        disposition: if receipt.disposition.is_empty() {
            if receipt.accepted {
                "accepted".to_string()
            } else {
                "refused".to_string()
            }
        } else {
            receipt.disposition.clone()
        },
        message_id: receipt.message_id.clone(),
        turn_id: receipt.turn_id.clone(),
        error: match &receipt.error {
            Some(error) if !error.is_empty() => Some(error.clone()),
            _ if !receipt.accepted => Some("refused".to_string()),
            _ => None,
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Report;

    #[test]
    fn a_passed_late_check_stays_unavailable_and_names_the_sends() {
        let log = Log::new("storm", 1);
        let scenario =
            Scenario::unavailable("storm", "beta: not connected", vec!["beta".into()], false);
        let (scenario, ran, passed) = apply_late(&log, scenario, LateOutcome::Passed { sends: 2 });
        assert!(ran && passed && scenario.passed);
        let text = Report::from_scenarios(vec![scenario]).text();
        assert!(text.contains("storm UNAVAILABLE"), "{text}");
        assert!(text.contains("late check passed (2 sends)"), "{text}");
        assert!(!text.contains("FAIL"), "{text}");
    }

    #[test]
    fn a_late_check_that_times_out_is_named_on_the_round() {
        let log = Log::new("storm", 1);
        let scenario =
            Scenario::unavailable("storm", "beta: not connected", vec!["beta".into()], false);
        let (scenario, ran, passed) = apply_late(&log, scenario, LateOutcome::TimedOut);
        assert!(ran && !passed && scenario.passed);
        assert!(scenario.unavailable[0].late_timeout);
        let text = Report::from_scenarios(vec![scenario]).text();
        assert!(
            text.starts_with("storm UNAVAILABLE (late check timed out)"),
            "{text}"
        );
        assert!(text.ends_with("UNAVAILABLE\n"), "{text}");
    }

    #[test]
    fn a_late_check_failure_fails_the_round_with_the_rows() {
        let log = Log::new("storm", 1);
        let scenario =
            Scenario::unavailable("storm", "beta: not connected", vec!["beta".into()], false);
        let failure = Failure {
            id: Some("m1".into()),
            detail: "m1 appears 2 times".into(),
            rows: vec![json!({"turnId": "t1", "seqStart": 1})],
        };
        let (scenario, ran, passed) =
            apply_late(&log, scenario, LateOutcome::Failed(vec![failure]));
        assert!(ran && !passed && !scenario.passed);
        assert!(scenario.unavailable.is_empty());
        assert_eq!(scenario.failures[0].id.as_deref(), Some("m1"));
        assert_eq!(scenario.failures[0].rows.len(), 1);
        let text = Report::from_scenarios(vec![scenario]).text();
        assert!(text.contains("storm FAIL"), "{text}");
        assert!(text.contains("m1 appears 2 times"), "{text}");
        assert!(text.contains("row:"), "{text}");
    }

    #[test]
    fn a_soak_line_stays_unavailable_when_a_round_timed_out() {
        let mut scenario = Scenario::pass(
            "soak",
            json!({
                "rounds": 1,
                "unavailable": 1,
                "lateChecks": 1,
                "latePassed": 0
            }),
        );
        scenario.unavailable = vec![crate::report::Unavailable {
            detail:
                "round 1 storm UNAVAILABLE (late check timed out) hosts=beta: beta: not connected"
                    .into(),
            timing: false,
            late_timeout: true,
            hosts: vec!["beta".into()],
        }];
        let text = Report::from_scenarios(vec![scenario]).text();
        let first = text.lines().next().unwrap();
        assert!(first.starts_with("soak UNAVAILABLE "), "{text}");
        assert!(!first.contains("late check"), "{text}");
        assert!(text.contains("lateChecks=1"), "{text}");
        assert!(text.contains("latePassed=0"), "{text}");
        assert!(
            text.contains("UNAVAILABLE (late check timed out)"),
            "{text}"
        );
    }
}
