//! Claude Code's stdio: newline-delimited JSON on stdin and stdout, split on
//! LF only, in a process group of its own.
//!
//! [`burrow_provider::process`] is the transport; this is the shape the
//! session and the replay tests drive.

pub use burrow_provider::process::{Output, Reporting, Submitted, WriteOutcome};

use std::path::Path;

use burrow_provider::process::{self, Config};
use tokio::process::Command;

/// Starts the CLI with piped stdio in a process group of its own, recording
/// every frame to `trace` when there is one. Each frame's write is reported
/// back to the session.
pub fn spawn(command: Command, trace: Option<&Path>) -> std::io::Result<Reporting> {
    process::spawn_acking(
        command,
        Config {
            provider: "claude",
            trace,
            ..Config::default()
        },
    )
}
