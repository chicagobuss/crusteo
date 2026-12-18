//! Where an agent departs from what ACP leaves open, or from what Paseo's
//! generic client assumes of every agent. [`Plain`] departs nowhere.

use burrow_provider::{McpServer, Mode};
use serde_json::Value;

use crate::tools::Snapshot;

pub trait Dialect: Send + Sync + 'static {
    /// A `session/prompt` sent during a turn joins it. ACP does not say what
    /// one does: some agents run it as a turn of its own afterwards, so this
    /// is only for an agent seen to take it in. Such an agent answers the
    /// earlier prompt at once, while the turn goes on under the later one.
    fn steers(&self) -> bool {
        false
    }

    /// A conversation that cannot be resumed is an error. Otherwise the
    /// agent carries on in a new one, having forgotten everything.
    fn must_resume(&self) -> bool {
        false
    }

    /// The client runs the agent's commands (`terminal/create`).
    fn client_terminals(&self) -> bool {
        true
    }

    /// The session id as clients and saved agents have it.
    fn handle(&self, session_id: &str) -> String {
        session_id.to_string()
    }

    /// `_meta` for opening a session with `servers`.
    fn session_meta(&self, _servers: &[McpServer]) -> Option<Value> {
        None
    }

    /// The one mode the agent was started in, whatever modes it lists.
    fn fixed_mode(&self) -> Option<Mode> {
        None
    }

    /// A model's id says its effort, so the session's own model and effort
    /// options, which say them apart, are left unread.
    fn effort_in_model(&self) -> bool {
        false
    }

    /// Whether a tool call is the conversation's own.
    fn shows_call(&self, _id: &str) -> bool {
        true
    }

    /// A tool call's name and detail, where its ACP `kind` says too little.
    fn call(&self, _call: &Snapshot, _servers: &[String]) -> Option<(String, Value)> {
        None
    }

    /// The error in a turn's last message, for an agent that reports one as
    /// text and ends the turn as if it had gone well.
    fn failure(&self, _message: &str) -> Option<String> {
        None
    }

    /// An error as people are to read it.
    fn error(&self, message: String) -> String {
        message
    }
}

pub struct Plain;

impl Dialect for Plain {}
