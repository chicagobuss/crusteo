//! The Antigravity provider: runs the user's own `agy` (found on PATH, as
//! Paseo does) as an ACP agent, `agy acp`, through the client Cursor's runs
//! through ([`burrow_provider_acp`]); [`dialect`] has what agy does its own
//! way. Agents show as `antigravity`, with the models `agy models` lists and
//! one mode, `full-access`.
//!
//! Set `BURROW_AGY_TRACE=<dir>` to record every frame each process
//! exchanges with the CLI as JSONL (`{"dir":"in"|"out","frame":...}`).

#![forbid(unsafe_code)]

pub mod catalog;
pub mod dialect;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use burrow_provider::{
    Capabilities, Model, Provider, ProviderError, ProviderInfo, Session as ProviderSession,
    SessionSpec,
};
use burrow_provider_acp::process::{self, Transport};
use burrow_provider_acp::session::{Launcher, Session, Settings};
use serde_json::Value;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::dialect::Antigravity;

/// How long `agy --version` and `agy models` may take (Paseo's limit).
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// `agy`, found and version-checked, with the models it offers.
#[derive(Debug, Clone)]
pub struct AntigravityProvider {
    binary: PathBuf,
    version: [u32; 3],
    models: Arc<RwLock<Vec<Model>>>,
    refreshing: Arc<AtomicBool>,
    trace_dir: Option<PathBuf>,
    /// The user turned the agent tools off ([`retire_plugin`]).
    no_tools: bool,
}

impl AntigravityProvider {
    /// Finds `agy` (or `binary`), checks its version and reads its models.
    /// The error says why it cannot be offered. Models that cannot be read
    /// (not signed in) are read again when a session starts.
    pub fn detect(binary: Option<&Path>) -> Result<Self, String> {
        let binary = binary.map_or_else(|| PathBuf::from("agy"), Path::to_path_buf);
        let text = probe(&binary, &["--version"]).map_err(|err| {
            format!(
                "agy not found on PATH ({err}). Install Antigravity, then run `agy` and sign in."
            )
        })?;
        let version = catalog::parse_version(&text).ok_or_else(|| {
            let minimum = dotted(catalog::MIN_VERSION);
            format!("Could not read the Antigravity version. Update `agy` to {minimum} or later.")
        })?;
        if !catalog::supported(version) {
            return Err(format!(
                "Antigravity {} is unsupported. Update `agy` to {} or later.",
                dotted(version),
                dotted(catalog::MIN_VERSION)
            ));
        }
        let provider = Self {
            binary,
            version,
            models: Arc::default(),
            refreshing: Arc::default(),
            trace_dir: std::env::var_os("BURROW_AGY_TRACE").map(PathBuf::from),
            no_tools: false,
        };
        if let Err(err) = provider.refresh_models() {
            warn!(%err, "could not read Antigravity's models");
        }
        Ok(provider)
    }

    /// Clears away the plugin Burrow kept in `dir` ([`retire_plugin`]).
    pub fn without_plugin(mut self, dir: &Path) -> Self {
        self.no_tools = !retire_plugin(dir);
        self
    }

    pub fn version(&self) -> String {
        dotted(self.version)
    }

    fn refresh_models(&self) -> Result<(), String> {
        let output = probe(&self.binary, &["models"])?;
        let models = catalog::parse_models(&output)?;
        *self.models.write().unwrap_or_else(|p| p.into_inner()) = models;
        Ok(())
    }

    /// Reads the models again in the background while there are none.
    fn refresh_models_if_missing(&self) {
        let missing = self
            .models
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty();
        if !missing || self.refreshing.swap(true, Ordering::SeqCst) {
            return;
        }
        let provider = self.clone();
        std::thread::spawn(move || {
            match provider.refresh_models() {
                Ok(()) => info!("read Antigravity's models"),
                Err(err) => warn!(%err, "could not read Antigravity's models"),
            }
            provider.refreshing.store(false, Ordering::SeqCst);
        });
    }
}

const OLD_MANIFEST: &str = r#"{"name":"burrow","description":"Paseo's agent tools for agents Burrow runs; none otherwise.","disabled":false}"#;

/// agy took MCP servers only from its own files before Burrow ran it over
/// ACP, so Burrow kept a plugin in `dir` (`~/.gemini/config/plugins/burrow`).
/// It goes, as agy would start its server beside the session's own, unless
/// someone made it theirs: Burrow wrote two files there, and takes away only
/// those, and only as it wrote them. `false`, and it stays, when the user had
/// turned it off: that was how to do without the agent tools, so a session
/// still gets none.
fn retire_plugin(dir: &Path) -> bool {
    let Ok(manifest) = std::fs::read_to_string(dir.join("plugin.json")) else {
        return true;
    };
    let json = |text: &str| serde_json::from_str::<Value>(text).unwrap_or_default();
    if json(&manifest)["disabled"] == true {
        return false;
    }
    let config = dir.join("mcp_config.json");
    let servers = json(&std::fs::read_to_string(&config).unwrap_or_default());
    let command = &servers["mcpServers"]["paseo"]["command"];
    let ours = (command.as_str())
        .is_some_and(|command| Path::new(command).file_stem() == Some("burrow".as_ref()))
        && servers
            == serde_json::json!({"mcpServers": {"paseo": {
                "command": command, "args": ["mcp-bridge"]}}});
    if manifest.trim() == OLD_MANIFEST && ours {
        let removed = (std::fs::remove_file(&config))
            .and_then(|()| std::fs::remove_file(dir.join("plugin.json")));
        if let Err(error) = removed {
            warn!(%error, dir = %dir.display(), "could not remove agy's old Burrow plugin");
        }
        // Refused while it holds anything else, which is then not Burrow's.
        let _ = std::fs::remove_dir(dir);
    }
    true
}

fn dotted(version: [u32; 3]) -> String {
    version.map(|n| n.to_string()).join(".")
}

/// What the provider offers with `models`, as Paseo's plugin describes it.
pub fn info(models: Vec<Model>) -> ProviderInfo {
    ProviderInfo {
        id: catalog::PROVIDER_ID.into(),
        label: "Antigravity".into(),
        description: Some("Antigravity CLI on your host".into()),
        modes: vec![catalog::mode()],
        default_mode_id: Some(catalog::MODE.into()),
        models,
        capabilities: Capabilities {
            streaming: true,
            session_persistence: true,
            dynamic_modes: true,
            // A client's `mcpServers` are not passed on; agy gets Burrow's
            // own.
            mcp_servers: false,
            reasoning_stream: true,
            tool_invocations: true,
            steer: true,
        },
    }
}

impl Provider for AntigravityProvider {
    fn info(&self) -> ProviderInfo {
        info(
            self.models
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        )
    }

    fn opens_at_start(&self) -> bool {
        true
    }

    fn start(&self, spec: SessionSpec) -> Result<ProviderSession, ProviderError> {
        self.refresh_models_if_missing();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let launcher = CliLauncher {
            binary: self.binary.clone(),
            cwd: spec.cwd.clone(),
            env: spec.env.clone(),
            unset: spec.unset.clone(),
            trace_dir: self.trace_dir.clone(),
        };
        let settings = Settings {
            provider: catalog::PROVIDER_ID.into(),
            permission_provider: catalog::PROVIDER_ID.into(),
            cwd: spec.cwd,
            model: spec.model,
            // One that cannot be read is left for agy to refuse: without it
            // the agent would begin again with nothing.
            resume: (spec.resume).map(|id| dialect::conversation_id(&id).unwrap_or(id)),
            env: spec.env,
            unset: spec.unset,
            mcp_servers: match self.no_tools {
                true => Vec::new(),
                false => spec.mcp_servers,
            },
            ..Settings::default()
        };
        let dialect = Antigravity {
            system_prompt: spec.system_prompt.filter(|p| !p.trim().is_empty()),
        };
        let session = Session::new(launcher, settings, events).with_dialect(dialect);
        tokio::spawn(session.run(command_rx));
        Ok(ProviderSession {
            commands,
            events: event_rx,
        })
    }
}

struct CliLauncher {
    binary: PathBuf,
    cwd: String,
    env: Vec<(String, String)>,
    unset: Vec<String>,
    trace_dir: Option<PathBuf>,
}

/// Full access is agy's own flag, before the subcommand. Paseo answers each
/// permission request with yes instead.
const ARGUMENTS: [&str; 2] = ["--dangerously-skip-permissions", "acp"];

impl Launcher for CliLauncher {
    fn launch(&mut self) -> std::io::Result<Transport> {
        let mut command = tokio::process::Command::new(&self.binary);
        command.args(ARGUMENTS).current_dir(&self.cwd);
        for key in &self.unset {
            command.env_remove(key);
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        let trace = self.trace_dir.as_ref().map(|dir| {
            let name = format!("agy-{}.jsonl", uuid::Uuid::new_v4().simple());
            dir.join(name)
        });
        process::spawn(command, trace.as_deref())
    }
}

/// Runs `binary args` to the end, within [`PROBE_TIMEOUT`]. Returns stdout,
/// or why it failed.
fn probe(binary: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = std::process::Command::new(binary);
    // Its login is in the desktop keyring, as for a session.
    burrow_provider::session_bus::apply(&mut command);
    let mut child = burrow_provider::withhold_password(&mut command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_string(&mut text);
            }
            text
        })
    };
    let stdout = read(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = read(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Antigravity discovery timed out".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if status.success() {
        return Ok(stdout);
    }
    let code = status
        .code()
        .map_or_else(|| "a signal".to_string(), |c| c.to_string());
    Err(catalog::diagnostic(&match stderr.trim() {
        "" => format!("agy exited with code {code}"),
        text => text.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_plugin_goes_unless_the_user_turned_it_off() {
        let dir =
            std::env::temp_dir().join(format!("burrow-agy-{}", uuid::Uuid::new_v4().simple()));
        let ours = r#"{"mcpServers":{"paseo":{"command":"/opt/burrow","args":["mcp-bridge"]}}}"#;
        let keep = |manifest: &str, config: &str| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("plugin.json"), format!("{manifest}\n")).unwrap();
            std::fs::write(dir.join("mcp_config.json"), config).unwrap();
        };
        let config = dir.join("mcp_config.json");
        assert!(retire_plugin(&dir), "none there");
        keep(OLD_MANIFEST, ours);
        assert!(retire_plugin(&dir) && !dir.exists());

        let off = OLD_MANIFEST.replace("false", "true");
        keep(&off, ours);
        assert!(!retire_plugin(&dir) && config.exists());

        // What someone else put there stays.
        let theirs = r#"{"mcpServers":{"paseo":{"command":"x","args":["mcp-bridge"]},"db":{"command":"y","args":[]}}}"#;
        let changed = ours.replace(r#""args""#, r#""env":{"A":"b"},"args""#);
        for (manifest, servers) in [
            (r#"{"name":"burrow"}"#, ours),
            (OLD_MANIFEST, theirs),
            (OLD_MANIFEST, changed.as_str()),
            (OLD_MANIFEST, r#"{"mcpServers":{}}"#),
        ] {
            keep(manifest, servers);
            assert!(retire_plugin(&dir) && config.exists(), "{manifest}");
        }
        keep(OLD_MANIFEST, ours);
        std::fs::write(dir.join("notes.md"), "mine").unwrap();
        assert!(retire_plugin(&dir) && !config.exists());
        assert!(dir.join("notes.md").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn info_matches_the_plugin() {
        let info = info(Vec::new());
        assert_eq!(info.id, "antigravity");
        assert_eq!(info.label, "Antigravity");
        assert_eq!(info.default_mode_id.as_deref(), Some("full-access"));
        assert_eq!(info.modes.len(), 1);
        assert_eq!(info.modes[0].icon.as_deref(), Some("ShieldOff"));
        assert!(info.capabilities.steer && info.capabilities.session_persistence);
    }
}
