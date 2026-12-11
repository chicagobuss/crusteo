//! A provider the test drives by hand, for the orders of events that a
//! running CLI makes only now and then (a turn's end racing an interrupt, a
//! CLI exiting as a prompt starts). It does nothing by itself: each session
//! it starts hands the test a [`Controller`], which sees every [`Command`]
//! the daemon sends and sends each [`ProviderEvent`] when the test says.
//!
//! ```ignore
//! let (provider, mut sessions) = ControlledProvider::new("controlled");
//! daemon.agents.register(Arc::new(provider));
//! // ... send the agent a prompt ...
//! let mut cli = sessions.next().await;
//! let turn = cli.prompt().await.turn_id;
//! cli.started(&turn);
//! cli.reply(&turn, "hello");
//! cli.complete(&turn);
//! ```
//!
//! Every wait gives up after [`WITHIN`] and panics with what it waited
//! for, so a test that goes wrong fails instead of hanging.

use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;

use crate::{
    Capabilities, Command, Image, Mode, Origin, Provider, ProviderError, ProviderEvent,
    ProviderInfo, Session, SessionSpec, SteerAnswer, TurnToken,
};

/// How long a [`Controller`] or [`Sessions`] waits for the daemon.
pub const WITHIN: Duration = Duration::from_secs(10);

pub struct ControlledProvider {
    info: ProviderInfo,
    opened: mpsc::UnboundedSender<Controller>,
    /// Its sessions say when they are up ([`Provider::opens_at_start`]):
    /// the test sends `SessionStarted` or `Exited`.
    opens_at_start: bool,
}

/// The sessions a [`ControlledProvider`] starts, in the order it starts them.
pub struct Sessions(mpsc::UnboundedReceiver<Controller>);

impl ControlledProvider {
    /// A provider called `id` that can be steered.
    pub fn new(id: &str) -> (Self, Sessions) {
        let (opened, sessions) = mpsc::unbounded_channel();
        let info = ProviderInfo {
            id: id.into(),
            label: id.into(),
            description: Some("Driven by the test".into()),
            modes: vec![
                Mode {
                    id: "default".into(),
                    label: "Default".into(),
                    ..Mode::default()
                },
                Mode {
                    id: "plan".into(),
                    label: "Plan".into(),
                    ..Mode::default()
                },
            ],
            default_mode_id: Some("default".into()),
            models: Vec::new(),
            capabilities: Capabilities {
                streaming: true,
                session_persistence: true,
                steer: true,
                ..Capabilities::default()
            },
        };
        let opens_at_start = false;
        let provider = Self {
            info,
            opened,
            opens_at_start,
        };
        (provider, Sessions(sessions))
    }

    /// The same, for a provider whose sessions open by themselves and say
    /// when they are up, as Codex's do.
    pub fn opening_at_start(id: &str) -> (Self, Sessions) {
        let (mut provider, sessions) = Self::new(id);
        provider.opens_at_start = true;
        (provider, sessions)
    }

    /// The same, for a provider that cannot be steered: a prompt sent
    /// mid-turn waits behind the turn.
    pub fn unsteerable(id: &str) -> (Self, Sessions) {
        let (mut provider, sessions) = Self::new(id);
        provider.info.capabilities.steer = false;
        (provider, sessions)
    }
}

impl Provider for ControlledProvider {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn opens_at_start(&self) -> bool {
        self.opens_at_start
    }

    fn start(&self, spec: SessionSpec) -> Result<Session, ProviderError> {
        let (commands, received) = mpsc::unbounded_channel();
        let (events, sent) = mpsc::unbounded_channel();
        let controller = Controller {
            spec,
            commands: Some(received),
            events: Some(events),
        };
        if self.opened.send(controller).is_err() {
            return Err(ProviderError::Start {
                provider: self.info.id.clone(),
                message: "the test stopped taking sessions".into(),
            });
        }
        Ok(Session {
            commands,
            events: sent,
        })
    }
}

impl Sessions {
    /// The next session started; panics if none starts within [`WITHIN`].
    pub async fn next(&mut self) -> Controller {
        match tokio::time::timeout(WITHIN, self.0.recv()).await {
            Ok(Some(controller)) => controller,
            Ok(None) => panic!("the provider is gone"),
            Err(_) => panic!("no session started within {WITHIN:?}"),
        }
    }

    /// A session started already and not yet taken, if any.
    pub fn try_next(&mut self) -> Option<Controller> {
        self.0.try_recv().ok()
    }
}

/// A prompt the daemon sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Prompted {
    pub turn_id: String,
    pub message_id: String,
    pub text: String,
    pub images: Vec<Image>,
}

/// A steer the daemon sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Steering {
    pub expected: Option<TurnToken>,
    pub message_id: String,
    pub text: String,
    pub images: Vec<Image>,
}

/// One session: the CLI, as far as the daemon can tell.
pub struct Controller {
    /// What the daemon started it with.
    pub spec: SessionSpec,
    commands: Option<mpsc::UnboundedReceiver<Command>>,
    events: Option<mpsc::UnboundedSender<ProviderEvent>>,
}

impl Controller {
    /// The next command the daemon sends; panics if none comes within
    /// [`WITHIN`] or the daemon dropped its end.
    pub async fn next_command(&mut self) -> Command {
        let commands = self.commands.as_mut().expect("commands closed by the test");
        match tokio::time::timeout(WITHIN, commands.recv()).await {
            Ok(Some(command)) => command,
            Ok(None) => panic!("the daemon dropped the session's commands"),
            Err(_) => panic!("no command within {WITHIN:?}"),
        }
    }

    /// A command already sent and not yet taken, if any: for showing the
    /// daemon has sent nothing (say, no replacement prompt yet).
    pub fn try_command(&mut self) -> Option<Command> {
        self.commands.as_mut()?.try_recv().ok()
    }

    /// The next command, which must be a prompt.
    pub async fn prompt(&mut self) -> Prompted {
        match self.next_command().await {
            Command::Prompt {
                turn_id,
                message_id,
                text,
                images,
            } => Prompted {
                turn_id,
                message_id,
                text,
                images,
            },
            other => panic!("expected a prompt, got {other:?}"),
        }
    }

    /// The next command, which must be a steer.
    pub async fn steer(&mut self) -> Steering {
        match self.next_command().await {
            Command::Steer {
                expected,
                message_id,
                text,
                images,
            } => Steering {
                expected,
                message_id,
                text,
                images,
            },
            other => panic!("expected a steer, got {other:?}"),
        }
    }

    /// The next command, which must be an interrupt; the turn it names.
    pub async fn interrupt(&mut self) -> Option<TurnToken> {
        match self.next_command().await {
            Command::Interrupt { expected } => expected,
            other => panic!("expected an interrupt, got {other:?}"),
        }
    }

    /// The next command, which must set the mode; the mode.
    pub async fn mode(&mut self) -> String {
        match self.next_command().await {
            Command::SetMode(mode) => mode,
            other => panic!("expected a mode, got {other:?}"),
        }
    }

    /// The next command, which must be a shutdown.
    pub async fn shutdown(&mut self) {
        match self.next_command().await {
            Command::Shutdown => {}
            other => panic!("expected a shutdown, got {other:?}"),
        }
    }

    /// Sends `event` as the CLI would. Sending after the events are closed
    /// panics: the test has lost track of the session.
    pub fn emit(&self, event: ProviderEvent) {
        let events = self.events.as_ref().expect("events closed by the test");
        // The daemon reading no more is something the test asserts itself.
        let _ = events.send(event);
    }

    pub fn session_started(&self, session_id: &str) {
        self.emit(ProviderEvent::SessionStarted {
            session_id: session_id.into(),
            model: None,
        });
    }

    /// The prompt's turn `turn` began.
    pub fn started(&self, turn: &str) {
        self.emit(ProviderEvent::TurnStarted {
            turn: Some(turn.into()),
            origin: Origin::Prompt,
        });
    }

    /// The CLI began a turn of its own, which it calls `token`.
    pub fn self_started(&self, token: &str) {
        self.emit(ProviderEvent::TurnStarted {
            turn: Some(token.into()),
            origin: Origin::SelfStarted,
        });
    }

    /// The answer to the steer with `message_id`.
    pub fn steered(&self, message_id: &str, answer: SteerAnswer) {
        self.emit(ProviderEvent::Steered {
            message_id: message_id.into(),
            answer,
        });
    }

    /// One assistant message in `turn`.
    pub fn reply(&self, turn: &str, text: &str) {
        self.emit(ProviderEvent::Item {
            turn: Some(turn.into()),
            item: json!({"type": "assistant_message", "text": text}),
        });
    }

    pub fn complete(&self, turn: &str) {
        self.emit(ProviderEvent::TurnCompleted {
            turn: Some(turn.into()),
            usage: None,
        });
    }

    pub fn fail(&self, turn: &str, error: &str) {
        self.emit(ProviderEvent::TurnFailed {
            turn: Some(turn.into()),
            error: error.into(),
            code: None,
            diagnostic: None,
        });
    }

    pub fn canceled(&self, turn: &str) {
        self.emit(ProviderEvent::TurnCanceled {
            turn: Some(turn.into()),
            reason: "Interrupted".into(),
        });
    }

    /// The CLI asks a question or for a permission; `request` is what the
    /// daemon shows (give it an `"id"` to name it).
    pub fn ask(&self, id: &str, request: serde_json::Value) {
        self.emit(ProviderEvent::PermissionRequested {
            id: id.into(),
            request,
        });
    }

    /// The CLI withdraws a request it made.
    pub fn unask(&self, id: &str) {
        self.emit(ProviderEvent::PermissionCanceled { id: id.into() });
    }

    /// The CLI says it ended, and sends nothing more.
    pub fn exit(&mut self, error: Option<&str>) {
        self.emit(ProviderEvent::Exited {
            error: error.map(str::to_string),
        });
        self.events = None;
    }

    /// The CLI stops reading: the daemon's next command fails to send.
    pub fn close_commands(&mut self) {
        self.commands = None;
    }

    /// The CLI's output ends without an [`ProviderEvent::Exited`].
    pub fn close_events(&mut self) {
        self.events = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_test_sees_each_command_and_sends_each_event() {
        let (provider, mut sessions) = ControlledProvider::new("c");
        let mut session = provider.start(SessionSpec::default()).unwrap();
        let mut cli = sessions.next().await;
        assert!(cli.try_command().is_none());
        session
            .commands
            .send(Command::Prompt {
                turn_id: "t1".into(),
                message_id: "m1".into(),
                text: "hi".into(),
                images: Vec::new(),
            })
            .unwrap();
        let prompted = cli.prompt().await;
        assert_eq!(
            (prompted.turn_id.as_str(), prompted.text.as_str()),
            ("t1", "hi")
        );
        assert!(
            session.events.try_recv().is_err(),
            "nothing until the test says"
        );
        cli.started("t1");
        cli.complete("t1");
        assert_eq!(
            session.events.recv().await,
            Some(ProviderEvent::TurnStarted {
                turn: Some("t1".into()),
                origin: Origin::Prompt,
            })
        );
        assert!(matches!(
            session.events.recv().await,
            Some(ProviderEvent::TurnCompleted { .. })
        ));

        // Commands name their turn, and the test can answer a steer.
        cli.self_started("own-1");
        assert_eq!(
            session.events.recv().await,
            Some(ProviderEvent::TurnStarted {
                turn: Some("own-1".into()),
                origin: Origin::SelfStarted,
            })
        );
        session
            .commands
            .send(Command::Steer {
                expected: Some("own-1".into()),
                message_id: "m2".into(),
                text: "also".into(),
                images: Vec::new(),
            })
            .unwrap();
        let steering = cli.steer().await;
        assert_eq!(
            (steering.expected.as_deref(), steering.message_id.as_str()),
            (Some("own-1"), "m2")
        );
        cli.steered("m2", SteerAnswer::Joined);
        assert_eq!(
            session.events.recv().await,
            Some(ProviderEvent::Steered {
                message_id: "m2".into(),
                answer: SteerAnswer::Joined,
            })
        );
        session
            .commands
            .send(Command::Interrupt {
                expected: Some("own-1".into()),
            })
            .unwrap();
        assert_eq!(cli.interrupt().await.as_deref(), Some("own-1"));

        cli.close_commands();
        assert!(
            session
                .commands
                .send(Command::Interrupt { expected: None })
                .is_err()
        );
        cli.exit(None);
        assert!(matches!(
            session.events.recv().await,
            Some(ProviderEvent::Exited { error: None })
        ));
        assert_eq!(session.events.recv().await, None, "nothing after the exit");
    }
}
