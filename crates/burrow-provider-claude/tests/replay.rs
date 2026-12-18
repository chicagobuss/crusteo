//! The Claude adapter against scripted CLI transcripts: deterministic, no
//! process, no model.
//!
//! A fixture is JSONL. Each line is one of:
//! - `{"dir":"out","frame":{...}}`: the CLI sends this;
//! - `{"dir":"in","frame":{...}}`: the adapter must write a frame that
//!   contains this one (`"$ANY"` matches any value);
//! - `{"cmd":{...}}`: the daemon sends a command (`prompt`, `steer`,
//!   `interrupt`, `respond`, `mode`, `thinking`);
//! - `{"exit":"<stderr>"}`: the CLI exits;
//! - `{"quiet":true}`: nothing must be written in that moment.
//!
//! `"$REQ"` in an `out` frame stands for the `request_id` of the last
//! control request the adapter wrote. Real transcripts recorded with
//! `BURROW_CLAUDE_TRACE` have the same `dir`/`frame` shape.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use burrow_provider::{Command, ProviderEvent, SteerAnswer};
use burrow_provider_claude::process::{Output, Submitted, WriteOutcome};
use burrow_provider_claude::session::{Launcher, Session, Settings, Transport};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

/// Each launch hands the test a new pair of channels.
struct FakeLauncher {
    launches: mpsc::UnboundedSender<Launch>,
    resumes: Arc<Mutex<Vec<Option<String>>>>,
}

struct Launch {
    written: mpsc::UnboundedReceiver<Submitted>,
    cli: mpsc::UnboundedSender<Output>,
}

/// The frame, and a successful write: the test took it, as stdin would.
fn accepted(submitted: Submitted) -> Value {
    let Submitted { frame, done } = submitted;
    let _ = done.send(WriteOutcome::Written);
    frame
}

impl Launcher for FakeLauncher {
    fn launch(&mut self, resume: Option<&str>, _: &Settings) -> std::io::Result<Transport> {
        self.resumes
            .lock()
            .unwrap()
            .push(resume.map(str::to_string));
        let (input, written) = mpsc::unbounded_channel();
        let (cli, output) = mpsc::unbounded_channel();
        let _ = self.launches.send(Launch { written, cli });
        Ok(Transport { input, output })
    }
}

fn contains(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (_, Value::String(s)) if s == "$ANY" => true,
        (Value::Object(a), Value::Object(e)) => e
            .iter()
            .all(|(k, v)| a.get(k).is_some_and(|av| contains(av, v))),
        (Value::Array(a), Value::Array(e)) => {
            a.len() == e.len() && a.iter().zip(e).all(|(av, ev)| contains(av, ev))
        }
        _ => actual == expected,
    }
}

fn substitute(frame: &Value, request: &str) -> Value {
    match frame {
        Value::String(s) if s == "$REQ" => request.into(),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute(v, request)))
                .collect(),
        ),
        Value::Array(list) => list.iter().map(|v| substitute(v, request)).collect(),
        other => other.clone(),
    }
}

fn command(spec: &Value) -> Command {
    let (name, args) = spec.as_object().unwrap().iter().next().unwrap();
    match name.as_str() {
        "prompt" => Command::Prompt {
            turn_id: args["turn"].as_str().unwrap().into(),
            message_id: args["messageId"]
                .as_str()
                .unwrap_or("8c81baa4-28ba-48dc-9b9d-84a5bf4aa31a")
                .into(),
            text: args["text"].as_str().unwrap().into(),
            images: Vec::new(),
        },
        // A string is a steer into whatever is running. An object may name
        // the turn (`expected`) and the message (`id`).
        "steer" => {
            let (text, expected, message_id) = if let Some(text) = args.as_str() {
                (
                    text.to_string(),
                    None,
                    "11111111-2222-3333-4444-555555555555".into(),
                )
            } else {
                (
                    args["text"].as_str().unwrap().into(),
                    args["expected"].as_str().map(str::to_string),
                    args["id"]
                        .as_str()
                        .unwrap_or("11111111-2222-3333-4444-555555555555")
                        .into(),
                )
            };
            Command::Steer {
                expected,
                message_id,
                text,
                images: Vec::new(),
            }
        }
        // A string names the turn the interrupt is for.
        "interrupt" => Command::Interrupt {
            expected: args.as_str().map(str::to_string),
        },
        "mode" => Command::SetMode(args.as_str().unwrap().into()),
        "thinking" => Command::SetThinking(args.as_str().map(str::to_string)),
        "respond" => Command::RespondPermission {
            id: args["id"].as_str().unwrap().into(),
            response: args["response"].clone(),
        },
        other => panic!("unknown command {other}"),
    }
}

struct Played {
    events: Vec<ProviderEvent>,
    resumes: Vec<Option<String>>,
}

async fn play(fixture: &str, resume: Option<&str>, mode: Option<&str>) -> Played {
    let (launches_tx, mut launches) = mpsc::unbounded_channel();
    let resumes = Arc::new(Mutex::new(Vec::new()));
    let launcher = FakeLauncher {
        launches: launches_tx,
        resumes: resumes.clone(),
    };
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let settings = Settings {
        mode: mode.map(str::to_string),
        ..Settings::default()
    };
    let session = Session::new(launcher, settings, resume.map(str::to_string), events_tx);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(session.run(command_rx));

    let mut launch: Option<Launch> = None;
    let mut last_request = String::new();
    for (number, line) in fixture.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with("//") {
            continue;
        }
        let step: Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("line {number}: {e}"));
        if let Some(spec) = step.get("cmd") {
            commands.send(command(spec)).unwrap();
            continue;
        }
        if step.get("quiet").is_some() {
            tokio::time::sleep(Duration::from_millis(40)).await;
            while let Ok(next) = launches.try_recv() {
                launch = Some(next);
            }
            if let Some(current) = launch.as_mut()
                && let Ok(submitted) = current.written.try_recv()
            {
                let frame = accepted(submitted);
                panic!("line {number}: wrote {frame} while nothing should be written");
            }
            continue;
        }
        // A command may relaunch the CLI; take the newest launch.
        while let Ok(next) = launches.try_recv() {
            launch = Some(next);
        }
        if launch.is_none() {
            launch = Some(timeout(WAIT, launches.recv()).await.unwrap().unwrap());
        }
        let current = launch.as_mut().unwrap();
        if let Some(stderr) = step.get("exit") {
            let exited = Output::Exited {
                code: Some(1),
                signal: None,
                stderr: stderr.as_str().unwrap_or_default().into(),
            };
            current.cli.send(exited).unwrap();
            continue;
        }
        match step["dir"].as_str() {
            Some("out") => {
                let frame = substitute(&step["frame"], &last_request);
                current.cli.send(Output::Message(frame)).unwrap();
            }
            Some("in") => {
                let expected = &step["frame"];
                let written = timeout(WAIT, async {
                    loop {
                        // Pick up a relaunch while waiting.
                        if let Ok(next) = launches.try_recv() {
                            *current = next;
                        }
                        match tokio::time::timeout(
                            Duration::from_millis(20),
                            current.written.recv(),
                        )
                        .await
                        {
                            Ok(Some(submitted)) => return accepted(submitted),
                            // The adapter relaunched the CLI: follow it.
                            Ok(None) => *current = launches.recv().await.expect("a relaunch"),
                            Err(_) => continue,
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("line {number}: nothing written; expected {expected}"));
                assert!(
                    contains(&written, expected),
                    "line {number}: wrote {written}\nexpected {expected}"
                );
                if written["type"] == "control_request" {
                    last_request = written["request_id"].as_str().unwrap_or_default().into();
                }
            }
            other => panic!("line {number}: unknown step {other:?}"),
        }
    }
    // Let the adapter finish emitting, then stop it.
    tokio::time::sleep(Duration::from_millis(50)).await;
    commands.send(Command::Shutdown).unwrap();
    timeout(WAIT, task).await.unwrap().unwrap();
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    let resumes = resumes.lock().unwrap().clone();
    Played { events, resumes }
}

fn items(events: &[ProviderEvent]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::Item { item, .. } => Some(item.clone()),
            _ => None,
        })
        .collect()
}

fn text(events: &[ProviderEvent]) -> String {
    items(events)
        .iter()
        .filter(|i| i["type"] == "assistant_message")
        .filter_map(|i| i["text"].as_str())
        .collect()
}

#[tokio::test]
async fn a_text_turn_streams_once() {
    let played = play(include_str!("fixtures/text_turn.jsonl"), None, None).await;
    let e = &played.events;
    assert!(
        matches!(&e[0], ProviderEvent::TurnStarted { turn: Some(t), origin: burrow_provider::Origin::Prompt } if t == "foreground-turn-1")
    );
    assert!(e.iter().any(
        |x| matches!(x, ProviderEvent::SessionStarted { session_id, .. } if session_id == "sess-1")
    ));
    assert_eq!(
        text(e),
        "Hello there.",
        "deltas, not repeated by the full frame"
    );
    let usage = e
        .iter()
        .find_map(|x| match x {
            ProviderEvent::TurnCompleted { usage: Some(u), .. } => Some(u.clone()),
            _ => None,
        })
        .expect("completed");
    assert_eq!(usage["inputTokens"], 12);
    assert_eq!(usage["cachedInputTokens"], 300);
    assert_eq!(usage["outputTokens"], 7);
    assert_eq!(usage["contextWindowMaxTokens"], 200000);
    assert_eq!(usage["contextWindowUsedTokens"], 12 + 300 + 7);
}

#[tokio::test]
async fn clear_starts_a_new_session_with_an_empty_context() {
    let played = play(include_str!("fixtures/clear.jsonl"), None, None).await;
    let e = &played.events;
    assert!(e.iter().any(
        |x| matches!(x, ProviderEvent::SessionStarted { session_id, .. } if session_id == "sess-2")
    ));
    let used: Vec<Value> = e
        .iter()
        .filter_map(|x| match x {
            ProviderEvent::TurnCompleted { usage: Some(u), .. } => {
                Some(u["contextWindowUsedTokens"].clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(used, [json!(312), json!(0)], "not the cleared context");
}

#[tokio::test]
async fn a_tool_runs_after_its_permission() {
    let played = play(
        include_str!("fixtures/tool_permission.jsonl"),
        None,
        Some("default"),
    )
    .await;
    let e = &played.events;
    let request = e
        .iter()
        .find_map(|x| match x {
            ProviderEvent::PermissionRequested { id, request } => {
                Some((id.clone(), request.clone()))
            }
            _ => None,
        })
        .expect("a permission request");
    assert_eq!(request.0, "cli-1");
    assert_eq!(request.1["kind"], "tool");
    assert_eq!(
        request.1["detail"],
        json!({"type": "shell", "command": "ls"})
    );
    assert_eq!(request.1["metadata"]["toolUseId"], "toolu_1");
    let calls: Vec<Value> = items(e)
        .into_iter()
        .filter(|i| i["type"] == "tool_call")
        .collect();
    assert_eq!(calls[0]["detail"]["type"], "unknown", "opens as unknown");
    assert_eq!(calls[1]["detail"]["type"], "shell");
    assert_eq!(calls.last().unwrap()["status"], "completed");
    assert_eq!(calls.last().unwrap()["detail"]["output"], "a.txt\nb.txt");
}

#[tokio::test]
async fn a_question_reaches_claude_keyed_by_question_text() {
    let played = play(include_str!("fixtures/question.jsonl"), None, None).await;
    let request = played
        .events
        .iter()
        .find_map(|x| match x {
            ProviderEvent::PermissionRequested { request, .. } => Some(request.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(request["kind"], "question");
    assert_eq!(request["title"], "Which file should I change?");
    assert_eq!(request["input"]["questions"][0]["allowOther"], true);
    // The fixture's `in` line checks what was written back.
    assert_eq!(text(&played.events), "Editing a.txt.");
}

#[tokio::test]
async fn an_interrupt_cancels_and_drops_the_trailing_result() {
    let played = play(include_str!("fixtures/interrupt.jsonl"), None, None).await;
    let e = &played.events;
    let canceled = e
        .iter()
        .position(
            |x| matches!(x, ProviderEvent::TurnCanceled { reason, .. } if reason == "Interrupted"),
        )
        .expect("canceled");
    let tool = items(&e[..canceled])
        .into_iter()
        .rfind(|i| i["type"] == "tool_call")
        .unwrap();
    assert_eq!(tool["status"], "canceled");
    assert!(
        !e.iter().any(|x| matches!(
            x,
            ProviderEvent::TurnFailed { .. } | ProviderEvent::TurnCompleted { .. }
        )),
        "the aborted result after the interrupt opens or closes nothing"
    );
}

#[tokio::test]
async fn a_prompt_right_after_an_interrupt_is_not_ended_by_the_aborted_result() {
    let played = play(
        include_str!("fixtures/interrupt_then_prompt.jsonl"),
        None,
        None,
    )
    .await;
    let e = &played.events;
    assert!(
        !e.iter()
            .any(|x| matches!(x, ProviderEvent::TurnFailed { .. })),
        "the aborted result belongs to the interrupted turn: {e:?}"
    );
    assert!(
        e.iter().any(|x| matches!(
            x,
            ProviderEvent::TurnCompleted { turn: Some(t), .. } if t == "foreground-turn-2"
        )),
        "the new turn ends with its own result"
    );
    assert_eq!(text(e), "Done.");
}

#[tokio::test]
async fn a_prompt_queued_behind_a_notification_ends_with_its_own_result() {
    let played = play(include_str!("fixtures/notification_race.jsonl"), None, None).await;
    let e = &played.events;
    let ends: Vec<&ProviderEvent> = (e.iter())
        .filter(|x| {
            matches!(
                x,
                ProviderEvent::TurnCompleted { .. } | ProviderEvent::TurnFailed { .. }
            )
        })
        .collect();
    assert_eq!(ends.len(), 1, "one turn, ended once: {e:?}");
    assert!(
        matches!(ends[0], ProviderEvent::TurnCompleted { turn: Some(t), .. } if t == "foreground-turn-1"),
        "the prompt's turn ends: {e:?}"
    );
    assert!(
        !e.iter().any(|x| matches!(
            x,
            ProviderEvent::TurnStarted {
                origin: burrow_provider::Origin::SelfStarted,
                ..
            }
        )),
        "the prompt's own query is not an autonomous turn"
    );
    // It ends after the reply to the prompt, not the notification's.
    let end = e
        .iter()
        .position(|x| matches!(x, ProviderEvent::TurnCompleted { .. }))
        .unwrap();
    assert!(text(&e[..end]).ends_with("ok"));
}

#[tokio::test]
async fn the_cli_can_start_a_turn_by_itself() {
    let played = play(
        include_str!("fixtures/autonomous.jsonl"),
        Some("sess-1"),
        None,
    )
    .await;
    let e = &played.events;
    // The run has a name of the adapter's, on its start, its rows and its end.
    assert_eq!(
        e[0],
        ProviderEvent::TurnStarted {
            turn: Some("self-1".into()),
            origin: burrow_provider::Origin::SelfStarted
        }
    );
    assert_eq!(text(e), "The background build finished.");
    assert!(
        e.iter().all(|x| match x {
            ProviderEvent::Item { turn, .. } => turn.as_deref() == Some("self-1"),
            _ => true,
        }),
        "{e:?}"
    );
    assert!(matches!(
        e.iter()
            .rev()
            .find(|x| !matches!(x, ProviderEvent::Exited { .. })),
        Some(ProviderEvent::TurnCompleted { turn: Some(t), .. }) if t == "self-1"
    ));
    assert_eq!(played.resumes, [Some("sess-1".to_string())]);
}

/// The CLI sends its whole set at each change. A subagent in it has rows of
/// its own, and is not counted; but it, like each task, wakes the CLI until
/// its notification is in, which may come after the set no longer has it.
#[tokio::test]
async fn background_commands_are_counted_and_subagents_are_not() {
    let script = [
        r#"{"dir":"in","frame":{"type":"control_request","request":{"subtype":"initialize"}}}"#,
        r#"{"dir":"out","frame":{"type":"control_response","response":{"subtype":"success","request_id":"$REQ","response":{}}}}"#,
        r#"{"dir":"out","frame":{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"a","task_type":"local_agent"}]}}"#,
        r#"{"dir":"out","frame":{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"a","task_type":"local_agent"},{"task_id":"b","task_type":"local_bash","description":"npm run build"},{"task_id":"c","task_type":"local_bash"}]}}"#,
        r#"{"dir":"out","frame":{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b","task_type":"local_bash"},{"task_id":"c","task_type":"local_bash"}]}}"#,
        r#"{"dir":"out","frame":{"type":"system","subtype":"background_tasks_changed","tasks":[]}}"#,
        r#"{"dir":"out","frame":{"type":"system","subtype":"task_notification","task_id":"a","status":"completed"}}"#,
        r#"{"dir":"out","frame":{"type":"system","subtype":"task_notification","task_id":"b","status":"completed"}}"#,
        r#"{"dir":"out","frame":{"type":"system","subtype":"task_notification","task_id":"c","status":"completed"}}"#,
    ];
    let played = play(&script.join("\n"), Some("sess-1"), None).await;
    let counts: Vec<(u64, bool)> = (played.events.iter())
        .filter_map(|e| match e {
            ProviderEvent::BackgroundWork { running, wakes } => Some((*running, *wakes)),
            _ => None,
        })
        .collect();
    assert_eq!(counts, [(0, true), (2, true), (0, true), (0, false)]);
}

/// The handshake, and the CLI waking itself: `init` with no prompt.
const WOKEN: &str = r#"
{"dir":"in","frame":{"type":"control_request","request":{"subtype":"initialize"}}}
{"dir":"out","frame":{"type":"control_response","response":{"subtype":"success","request_id":"$REQ","response":{}}}}
{"dir":"out","frame":{"type":"system","subtype":"init","session_id":"sess-1","permissionMode":"default"}}
{"dir":"out","frame":{"type":"assistant","message":{"id":"msg_6","content":[{"type":"tool_use","id":"toolu_w","name":"Bash","input":{"command":"make check"}}]},"parent_tool_use_id":null}}
"#;

fn turn_events(events: &[ProviderEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::TurnStarted { turn, .. } => Some(format!("started {turn:?}")),
            ProviderEvent::TurnCompleted { turn, .. } => Some(format!("completed {turn:?}")),
            ProviderEvent::TurnCanceled { turn, .. } => Some(format!("canceled {turn:?}")),
            ProviderEvent::TurnFailed { turn, .. } => Some(format!("failed {turn:?}")),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_stop_ends_a_run_the_cli_started_by_its_name() {
    let fixture = format!(
        "{WOKEN}{}",
        r#"
{"cmd":{"interrupt":"foreground-turn-9"}}
{"cmd":{"mode":"plan"}}
{"dir":"in","frame":{"type":"control_request","request":{"subtype":"set_permission_mode"}}}
{"cmd":{"interrupt":"self-1"}}
{"dir":"in","frame":{"type":"control_request","request":{"subtype":"interrupt","cancel_queued":true}}}
{"dir":"out","frame":{"type":"control_response","response":{"subtype":"success","request_id":"$REQ","response":{}}}}
{"dir":"out","frame":{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["Request was aborted."],"usage":{}}}
"#
    );
    let played = play(&fixture, Some("sess-1"), None).await;
    let e = &played.events;
    // The interrupt for another turn did nothing (the next thing written
    // was the mode change, not an interrupt); the one that named the run
    // ended it, once.
    assert_eq!(
        turn_events(e),
        [r#"started Some("self-1")"#, r#"canceled Some("self-1")"#],
        "{e:?}"
    );
    let tool = items(e)
        .into_iter()
        .rfind(|i| i["type"] == "tool_call")
        .unwrap();
    assert_eq!(tool["status"], "canceled");
}

#[tokio::test]
async fn an_interrupt_for_a_turn_that_has_ended_does_nothing() {
    // The first turn ends; an interrupt meant for it arrives while the
    // second runs, and must leave the second alone.
    let fixture = r#"
{"dir":"in","frame":{"type":"control_request","request":{"subtype":"initialize"}}}
{"dir":"out","frame":{"type":"control_response","response":{"subtype":"success","request_id":"$REQ","response":{}}}}
{"cmd":{"prompt":{"turn":"foreground-turn-1","text":"one"}}}
{"dir":"in","frame":{"type":"user"}}
{"dir":"out","frame":{"type":"system","subtype":"init","session_id":"sess-1","permissionMode":"default"}}
{"dir":"out","frame":{"type":"result","subtype":"success","is_error":false,"usage":{}}}
{"cmd":{"prompt":{"turn":"foreground-turn-2","text":"two","messageId":"9c81baa4-28ba-48dc-9b9d-84a5bf4aa31b"}}}
{"dir":"in","frame":{"type":"user"}}
{"cmd":{"interrupt":"foreground-turn-1"}}
{"cmd":{"mode":"plan"}}
{"dir":"in","frame":{"type":"control_request","request":{"subtype":"set_permission_mode"}}}
{"dir":"out","frame":{"type":"system","subtype":"init","session_id":"sess-1","permissionMode":"default"}}
{"dir":"out","frame":{"type":"assistant","message":{"id":"msg_2","content":[{"type":"text","text":"Two."}]},"parent_tool_use_id":null}}
{"dir":"out","frame":{"type":"result","subtype":"success","is_error":false,"usage":{}}}
"#;
    let played = play(fixture, None, None).await;
    let e = &played.events;
    assert_eq!(
        turn_events(e),
        [
            r#"started Some("foreground-turn-1")"#,
            r#"completed Some("foreground-turn-1")"#,
            r#"started Some("foreground-turn-2")"#,
            r#"completed Some("foreground-turn-2")"#
        ],
        "{e:?}"
    );
    assert_eq!(text(e), "Two.");
}

#[tokio::test]
async fn a_run_the_cli_started_ends_with_the_cli_under_its_name() {
    let fixture = format!("{WOKEN}{}", "{\"exit\":\"killed\"}\n");
    let played = play(&fixture, Some("sess-1"), None).await;
    let e = &played.events;
    assert_eq!(
        turn_events(e),
        [r#"started Some("self-1")"#, r#"failed Some("self-1")"#],
        "{e:?}"
    );
}

#[tokio::test]
async fn each_run_the_cli_starts_has_a_name_of_its_own() {
    let fixture = format!(
        "{WOKEN}{}",
        r#"
{"dir":"out","frame":{"type":"system","subtype":"session_state_changed","state":"idle"}}
{"dir":"out","frame":{"type":"system","subtype":"init","session_id":"sess-1","permissionMode":"default"}}
{"dir":"out","frame":{"type":"result","subtype":"success","is_error":false,"usage":{}}}
"#
    );
    let played = play(&fixture, Some("sess-1"), None).await;
    assert_eq!(
        turn_events(&played.events),
        [
            r#"started Some("self-1")"#,
            r#"completed Some("self-1")"#,
            r#"started Some("self-2")"#,
            r#"completed Some("self-2")"#
        ],
        "{:?}",
        played.events
    );
}

#[tokio::test]
async fn a_lost_session_starts_over_without_resume() {
    let played = play(
        include_str!("fixtures/resume_lost.jsonl"),
        Some("gone"),
        None,
    )
    .await;
    assert!(played
        .events
        .iter()
        .any(|x| matches!(x, ProviderEvent::TurnFailed { error, .. } if error.contains("No conversation found"))));
    assert_eq!(played.resumes, [Some("gone".to_string()), None]);
}

#[tokio::test]
async fn an_error_reported_as_success_fails_the_turn_without_a_code() {
    let played = play(
        include_str!("fixtures/api_error.jsonl"),
        Some("sess-1"),
        None,
    )
    .await;
    let failed = played.events.iter().find_map(|x| match x {
        ProviderEvent::TurnFailed { error, code, .. } => Some((error.clone(), code.clone())),
        _ => None,
    });
    assert_eq!(
        failed,
        Some(("Failed to authenticate. API Error: 403".to_string(), None))
    );
}

#[tokio::test]
async fn a_lapsed_sign_in_fails_the_turn_saying_where_to_sign_in() {
    let played = play(
        include_str!("fixtures/signed_out.jsonl"),
        Some("sess-1"),
        None,
    )
    .await;
    let failed = played.events.iter().find_map(|x| match x {
        ProviderEvent::TurnFailed {
            error,
            code,
            diagnostic,
            ..
        } => Some((error.clone(), code.clone(), diagnostic.clone())),
        _ => None,
    });
    let (error, code, diagnostic) = failed.expect("the turn fails");
    assert!(
        error.starts_with("Claude Code is not signed in on this host"),
        "{error}"
    );
    assert!(error.contains("`claude auth login`"), "{error}");
    assert_eq!(code.as_deref(), Some("authentication_failed"));
    assert_eq!(diagnostic, None, "the CLI's words are already the reply");
    assert!(text(&played.events).contains("API Error: 401"));
}

/// Replays a transcript recorded with `BURROW_CLAUDE_TRACE`: the daemon's
/// side (prompts, answers, the interrupt) is rebuilt from its `in` frames,
/// and every `out` frame is what Claude Code really sent.
async fn play_recorded(trace: &str) -> Vec<ProviderEvent> {
    let (launches_tx, mut launches) = mpsc::unbounded_channel();
    let launcher = FakeLauncher {
        launches: launches_tx,
        resumes: Arc::new(Mutex::new(Vec::new())),
    };
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let session = Session::new(launcher, Settings::default(), None, events_tx);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(session.run(command_rx));
    let mut launch = timeout(WAIT, launches.recv()).await.unwrap().unwrap();
    let mut turns = 0;
    for line in trace.lines().filter(|l| !l.starts_with("//")) {
        let record: Value = serde_json::from_str(line).unwrap();
        let frame = &record["frame"];
        if record["dir"] == "out" {
            launch.cli.send(Output::Message(frame.clone())).unwrap();
            continue;
        }
        // The daemon's side: issue what made the adapter write this frame.
        match (frame["type"].as_str(), frame["request"]["subtype"].as_str()) {
            (Some("user"), _) if frame.get("priority").is_none() => {
                turns += 1;
                let text = frame["message"]["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<String>();
                commands
                    .send(Command::Prompt {
                        turn_id: format!("foreground-turn-{turns}"),
                        message_id: frame["uuid"].as_str().unwrap().into(),
                        text,
                        images: Vec::new(),
                    })
                    .unwrap();
            }
            (Some("control_request"), Some("interrupt")) => {
                commands
                    .send(Command::Interrupt { expected: None })
                    .unwrap();
            }
            (Some("control_response"), _) => {
                let body = &frame["response"]["response"];
                let response = if body["behavior"] == "allow" {
                    json!({"behavior": "allow", "updatedInput": body["updatedInput"]})
                } else {
                    json!({"behavior": "deny", "message": body["message"]})
                };
                commands
                    .send(Command::RespondPermission {
                        id: frame["response"]["request_id"].as_str().unwrap().into(),
                        response,
                    })
                    .unwrap();
            }
            _ => {}
        }
        let written = timeout(WAIT, launch.written.recv())
            .await
            .unwrap_or_else(|_| panic!("the adapter did not write {frame}"))
            .map(accepted)
            .unwrap();
        assert_eq!(
            written["type"], frame["type"],
            "wrote {written}\nexpected {frame}"
        );
        if frame["type"] == "control_response" {
            assert_eq!(
                written["response"]["response"], frame["response"]["response"],
                "the answer Claude got"
            );
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    commands.send(Command::Shutdown).unwrap();
    timeout(WAIT, task).await.unwrap().unwrap();
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn a_recorded_haiku_session_replays_to_the_same_conversation() {
    let events = play_recorded(include_str!("fixtures/real_haiku_session.jsonl")).await;
    let ends: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::TurnCompleted { .. } => Some("completed"),
            ProviderEvent::TurnCanceled { .. } => Some("canceled"),
            ProviderEvent::TurnFailed { .. } => Some("failed"),
            _ => None,
        })
        .collect();
    assert_eq!(ends, ["completed", "completed", "completed", "canceled"]);
    let kinds: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::PermissionRequested { request, .. } => {
                Some(request["kind"].as_str().unwrap_or_default().to_string())
            }
            _ => None,
        })
        .collect();
    assert_eq!(kinds, ["tool", "question"]);
    let all = text(&events);
    assert!(all.starts_with("ready"), "{all}");
    assert!(all.contains("done") && all.contains("blue"), "{all}");
    let bash = items(&events)
        .into_iter()
        .find(|i| i["type"] == "tool_call" && i["status"] == "completed" && i["name"] == "Bash")
        .expect("a completed Bash call");
    assert_eq!(bash["detail"]["command"], "echo smoke > smoke.txt");
}

#[tokio::test]
async fn steer_plan_approval_and_mode_names() {
    let played = play(
        include_str!("fixtures/steer_and_plan.jsonl"),
        None,
        Some("plan"),
    )
    .await;
    let e = &played.events;
    let plan = e
        .iter()
        .find_map(|x| match x {
            ProviderEvent::PermissionRequested { request, .. } => Some(request.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(plan["kind"], "plan");
    assert_eq!(plan["actions"][1]["id"], "implement");
    assert!(
        e.iter().any(
            |x| matches!(x, ProviderEvent::ModeChanged { mode_id } if mode_id == "acceptEdits")
        )
    );
    assert_eq!(
        steer_answers(e),
        vec![(
            "11111111-2222-3333-4444-555555555555".into(),
            SteerAnswer::Joined
        )]
    );
}

/// The steer's frame is queued and then cannot be written: the transport
/// is gone (its stdin would be closed). The steer is not reported as
/// joined.
#[tokio::test]
async fn a_steer_is_not_joined_when_its_frame_is_not_written() {
    let (launches_tx, mut launches) = mpsc::unbounded_channel();
    let launcher = FakeLauncher {
        launches: launches_tx,
        resumes: Arc::new(Mutex::new(Vec::new())),
    };
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let session = Session::new(launcher, Settings::default(), None, events_tx);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(session.run(command_rx));

    let mut launch = timeout(WAIT, launches.recv()).await.unwrap().unwrap();
    let init = timeout(WAIT, launch.written.recv())
        .await
        .unwrap()
        .map(accepted)
        .unwrap();
    assert_eq!(init["type"], "control_request");
    let request_id = init["request_id"].as_str().unwrap();
    launch
        .cli
        .send(Output::Message(json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": {}}
        })))
        .unwrap();

    commands
        .send(Command::Prompt {
            turn_id: "foreground-turn-1".into(),
            message_id: "8c81baa4-28ba-48dc-9b9d-84a5bf4aa31a".into(),
            text: "Plan".into(),
            images: Vec::new(),
        })
        .unwrap();
    let prompt = timeout(WAIT, launch.written.recv())
        .await
        .unwrap()
        .map(accepted)
        .unwrap();
    assert_eq!(prompt["type"], "user");

    // The frame can be queued no further: whatever was not already taken
    // is dropped, as a closed stdin drops it.
    drop(launch.written);
    commands
        .send(Command::Steer {
            expected: Some("foreground-turn-1".into()),
            message_id: "m-steer".into(),
            text: "Keep it small".into(),
            images: Vec::new(),
        })
        .unwrap();

    let answer = timeout(WAIT, async {
        loop {
            match events_rx.recv().await {
                Some(ProviderEvent::Steered { answer, .. }) => return answer,
                Some(_) => {}
                None => panic!("the session ended before it answered the steer"),
            }
        }
    })
    .await
    .expect("no answer to the steer");
    assert!(
        matches!(answer, SteerAnswer::Failed(_)),
        "the steer was not reported as unwritten: {answer:?}"
    );

    commands.send(Command::Shutdown).unwrap();
    timeout(WAIT, task).await.unwrap().unwrap();
}

/// Codex's M7b review 1, Gemini's 1: a turn starts once its prompt is in
/// the CLI's input. One whose frame cannot be written fails, never
/// started.
#[tokio::test]
async fn a_prompt_starts_its_turn_only_once_written() {
    let (launches_tx, mut launches) = mpsc::unbounded_channel();
    let launcher = FakeLauncher {
        launches: launches_tx,
        resumes: Arc::new(Mutex::new(Vec::new())),
    };
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let session = Session::new(launcher, Settings::default(), None, events_tx);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(session.run(command_rx));
    let mut launch = timeout(WAIT, launches.recv()).await.unwrap().unwrap();
    let init = timeout(WAIT, launch.written.recv()).await.unwrap();
    let init = init.map(accepted).unwrap();
    let request_id = init["request_id"].as_str().unwrap();
    let initialized = json!({"type": "control_response",
        "response": {"subtype": "success", "request_id": request_id, "response": {}}});
    launch.cli.send(Output::Message(initialized)).unwrap();
    let prompt = |turn: &str| Command::Prompt {
        turn_id: turn.into(),
        message_id: "8c81baa4-28ba-48dc-9b9d-84a5bf4aa31a".into(),
        text: "Plan".into(),
        images: Vec::new(),
    };
    commands.send(prompt("foreground-turn-1")).unwrap();
    let submitted = timeout(WAIT, launch.written.recv()).await.unwrap().unwrap();
    // Not written: stdin closed under it.
    let _ = submitted.done.send(WriteOutcome::Lost);
    let turn = |e: &ProviderEvent| match e {
        ProviderEvent::TurnStarted { turn, .. } => Some(format!("started {turn:?}")),
        ProviderEvent::TurnFailed { turn, .. } => Some(format!("failed {turn:?}")),
        _ => None,
    };
    let first = timeout(WAIT, async {
        loop {
            let event = events_rx.recv().await.expect("an event");
            if let Some(turn) = turn(&event) {
                return turn;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(first, r#"failed Some("foreground-turn-1")"#);

    commands.send(prompt("foreground-turn-2")).unwrap();
    let submitted = timeout(WAIT, launch.written.recv()).await.unwrap().unwrap();
    accepted(submitted);
    let next = timeout(WAIT, async {
        loop {
            let event = events_rx.recv().await.expect("an event");
            if let Some(turn) = turn(&event) {
                return turn;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(next, r#"started Some("foreground-turn-2")"#);
    commands.send(Command::Shutdown).unwrap();
    timeout(WAIT, task).await.unwrap().unwrap();
}

/// A prompt sent before initialize completes is held. A Stop cancels that
/// turn. The initialize response must not then write the canceled prompt.
#[tokio::test]
async fn a_canceled_prompt_is_not_flushed_when_initialize_completes() {
    let (launches_tx, mut launches) = mpsc::unbounded_channel();
    let launcher = FakeLauncher {
        launches: launches_tx,
        resumes: Arc::new(Mutex::new(Vec::new())),
    };
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let session = Session::new(launcher, Settings::default(), None, events_tx);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(session.run(command_rx));

    let mut launch = timeout(WAIT, launches.recv()).await.unwrap().unwrap();
    let init = timeout(WAIT, launch.written.recv())
        .await
        .unwrap()
        .map(accepted)
        .unwrap();
    assert_eq!(init["type"], "control_request");
    let request_id = init["request_id"].as_str().unwrap().to_string();

    commands
        .send(Command::Prompt {
            turn_id: "foreground-turn-1".into(),
            message_id: "8c81baa4-28ba-48dc-9b9d-84a5bf4aa31a".into(),
            text: "do not send this".into(),
            images: Vec::new(),
        })
        .unwrap();
    commands
        .send(Command::Interrupt {
            expected: Some("foreground-turn-1".into()),
        })
        .unwrap();

    timeout(WAIT, async {
        loop {
            match events_rx.recv().await {
                Some(ProviderEvent::TurnCanceled { .. }) => return,
                Some(_) => {}
                None => panic!("the session ended before it canceled the turn"),
            }
        }
    })
    .await
    .expect("the stop was not answered");

    launch
        .cli
        .send(Output::Message(json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": {}}
        })))
        .unwrap();

    let until = tokio::time::Instant::now() + Duration::from_millis(300);
    loop {
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match timeout(left, launch.written.recv()).await {
            Ok(Some(submitted)) => {
                let frame = accepted(submitted);
                assert_ne!(
                    frame["type"], "user",
                    "a canceled prompt was written after initialize: {frame}"
                );
            }
            _ => break,
        }
    }

    commands.send(Command::Shutdown).unwrap();
    timeout(WAIT, task).await.unwrap().unwrap();
}

fn steer_answers(events: &[ProviderEvent]) -> Vec<(String, SteerAnswer)> {
    events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::Steered { message_id, answer } => {
                Some((message_id.clone(), answer.clone()))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_steer_meant_for_another_turn_is_not_written() {
    let played = play(
        r#"{"dir":"in","frame":{"type":"control_request","request":{"subtype":"initialize"}}}
{"dir":"out","frame":{"type":"control_response","response":{"subtype":"success","request_id":"$REQ","response":{}}}}
{"cmd":{"prompt":{"turn":"foreground-turn-1","text":"Plan"}}}
{"dir":"in","frame":{"type":"user"}}
{"cmd":{"steer":{"text":"nope","expected":"other-turn","id":"m-x"}}}
{"quiet":true}
"#,
        None,
        None,
    )
    .await;
    assert_eq!(
        steer_answers(&played.events),
        vec![("m-x".into(), SteerAnswer::TurnChanged)]
    );
}

/// The frames of a turn whose command runs as a steer comes.
const STEERED: &str = r#"{"dir":"in","frame":{"type":"control_request","request":{"subtype":"initialize"}}}
{"dir":"out","frame":{"type":"control_response","response":{"subtype":"success","request_id":"$REQ","response":{}}}}
{"cmd":{"prompt":{"turn":"foreground-turn-1","text":"Build"}}}
{"dir":"in","frame":{"type":"user"}}
{"dir":"out","frame":{"type":"system","subtype":"init","session_id":"sess-1"}}
{"cmd":{"steer":"look"}}
{"dir":"in","frame":{"type":"user","priority":"next"}}
{"dir":"in","frame":{"type":"control_request","request":{"subtype":"background_tasks"}}}
{"dir":"out","frame":{"type":"control_response","response":{"subtype":"success","request_id":"$REQ","response":{}}}}
{"dir":"out","frame":{"type":"command_lifecycle","command_uuid":"11111111-2222-3333-4444-555555555555","state":"queued"}}
"#;

/// Recorded from Claude Code 2.1.347: in a command's first seconds the CLI
/// answers `background_tasks` with success and moves nothing.
#[tokio::test]
async fn a_steer_before_the_command_can_be_moved_asks_again_once_it_can() {
    let fixture = format!(
        "{STEERED}{}",
        r#"{"dir":"out","frame":{"type":"system","subtype":"task_started","task_id":"b1"}}
{"dir":"in","frame":{"type":"control_request","request":{"subtype":"background_tasks"}}}
"#
    );
    play(&fixture, None, None).await;
}

#[tokio::test]
async fn a_steer_claude_has_read_moves_no_later_command() {
    let read = r#"{"dir":"out","frame":{"type":"command_lifecycle","command_uuid":"11111111-2222-3333-4444-555555555555","state":"started"}}"#;
    let over = r#"{"dir":"out","frame":{"type":"result","subtype":"success"}}"#;
    for (why, first) in [("read", read), ("its turn over", over)] {
        let fixture = format!(
            "{STEERED}{first}\n{}",
            r#"{"dir":"out","frame":{"type":"system","subtype":"task_started","task_id":"b2"}}
{"quiet":true}
"#
        );
        println!("{why}");
        play(&fixture, None, None).await;
    }
}

#[tokio::test]
async fn a_cli_that_stopped_reading_can_still_be_shut_down() {
    let (launches_tx, mut launches) = mpsc::unbounded_channel();
    let launcher = FakeLauncher {
        launches: launches_tx,
        resumes: Arc::default(),
    };
    let (events, _events) = mpsc::unbounded_channel();
    let session = Session::new(launcher, Settings::default(), None, events);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(session.run(command_rx));
    let mut launch = timeout(WAIT, launches.recv()).await.unwrap().unwrap();
    let initialize = accepted(timeout(WAIT, launch.written.recv()).await.unwrap().unwrap());
    let ready = json!({"type": "control_response", "response": {"subtype": "success",
        "request_id": initialize["request_id"], "response": {}}});
    launch.cli.send(Output::Message(ready)).unwrap();

    commands
        .send(command(
            &json!({"prompt": {"turn": "t1", "text": "A long one"}}),
        ))
        .unwrap();
    // Its write is never answered: the pipe is full, and nobody reads it.
    let stuck = timeout(WAIT, launch.written.recv()).await.unwrap().unwrap();
    assert_eq!(stuck.frame["type"], "user");
    commands.send(command(&json!({"interrupt": null}))).unwrap();
    commands.send(Command::Shutdown).unwrap();
    timeout(WAIT, task).await.expect("it ends").unwrap();
    assert!(launch.cli.is_closed(), "which ends the CLI");
    drop(stuck);
}

#[tokio::test]
async fn a_steer_into_a_turn_claude_began_goes_with_that_turn() {
    play(
        r#"{"dir":"in","frame":{"type":"control_request","request":{"subtype":"initialize"}}}
{"dir":"out","frame":{"type":"control_response","response":{"subtype":"success","request_id":"$REQ","response":{}}}}
{"dir":"out","frame":{"type":"system","subtype":"init","session_id":"sess-1"}}
{"cmd":{"steer":"look"}}
{"dir":"in","frame":{"type":"user","priority":"next"}}
{"dir":"in","frame":{"type":"control_request","request":{"subtype":"background_tasks"}}}
{"dir":"out","frame":{"type":"command_lifecycle","command_uuid":"11111111-2222-3333-4444-555555555555","state":"queued"}}
{"dir":"out","frame":{"type":"system","subtype":"session_state_changed","state":"idle"}}
{"dir":"out","frame":{"type":"system","subtype":"task_started","task_id":"b1"}}
{"quiet":true}
"#,
        None,
        None,
    )
    .await;
}
