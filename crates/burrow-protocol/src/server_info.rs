//! The welcome frame: a `status` session message with `status: "server_info"`.

use serde::Serialize;
use serde_json::{Map, Value};

use crate::PROTOCOL_VERSION;

/// Every permission a session can hold. An owner (no password, or the right
/// one) holds all of them.
pub const OWNER_PERMISSIONS: &[&str] = &[
    "daemon.read",
    "daemon.manage",
    "tunnel.manage",
    "access.manage",
    "workspace.read",
    "workspace.write",
    "workspace.manage",
    "automation.manage",
    "hub.execute",
];

/// `server_info.features` names. Clients gate a feature on its flag and tell
/// the user to update the host when it is missing, so a daemon must only
/// advertise what it implements. Paseo 0.11 advertises about 85 flags; these
/// are the ones Burrow implements, or will, with the phase that brings them.
pub mod feature {
    // P0
    pub const OWNED_SUBSCRIPTIONS: &str = "ownedSubscriptions";
    pub const DIRECTORY_SYNC: &str = "directorySync";
    pub const SELECTIVE_AGENT_TIMELINE: &str = "selectiveAgentTimeline";
    pub const EXPLICIT_EVENT_SUBSCRIPTIONS: &str = "explicitEventSubscriptions";
    pub const PROJECT_LIST: &str = "projectList";
    pub const WORKSPACE_LABELS: &str = "workspaceLabels";
    /// Paseo 0.12: background workspaces stay out of directory reads and
    /// pushes unless a client sends `includeBackground`.
    pub const BACKGROUND_WORKSPACES: &str = "backgroundWorkspaces";
    /// `project.add.request`. Paseo's app adds projects only when the daemon
    /// also advertises `stableProjectIdentity`.
    pub const PROJECT_ADD: &str = "projectAdd";
    /// Project keys are Paseo's (`remote:<host>/<path>`, else
    /// `host:<serverId>:<path>`), so one repository joins across hosts.
    pub const STABLE_PROJECT_IDENTITY: &str = "stableProjectIdentity";
    /// `project.create_directory.request`.
    pub const PROJECT_CREATE_DIRECTORY: &str = "projectCreateDirectory";
    /// `project.remove.request` (Paseo since 0.1.97).
    pub const PROJECT_REMOVE: &str = "projectRemove";
    /// Workspaces are identified by id, several to a directory:
    /// `workspace.create.request` always makes a new one.
    pub const WORKSPACE_MULTIPLICITY: &str = "workspaceMultiplicity";
    /// Paseo 0.12: `send_agent_message_request` takes `sourceAgentId`, the
    /// agent sending it. Paseo's CLI refuses to send from inside an agent
    /// without it ("Update the Paseo host to send messages with agent
    /// provenance").
    pub const AGENT_MESSAGE_PROVENANCE: &str = "agentMessageProvenance";
    /// Paseo 0.13: workspaces carry `createdAt` and `lastUserMessageAt`.
    /// The app sorts by them only when every host advertises this.
    pub const WORKSPACE_SORT_TIMES: &str = "workspaceSortTimes";
    /// `workspace.setup.subscribe.request` and workspaces' `setupStatus`:
    /// Paseo 0.13's setup panel needs it ("Update the host to view
    /// workspace setup details").
    pub const WORKSPACE_SETUP_OBSERVATION: &str = "workspaceSetupObservation";
    /// Timeline pages keep turns whole on request (`wholeTurns`), which
    /// Paseo 0.14's app needs to fold finished turns.
    pub const WHOLE_TURN_TIMELINE: &str = "wholeTurnTimeline";
    /// `daemon.get_status.request`, which `paseo status` and `paseo daemon
    /// status` need ("Update the host to read daemon status" without it).
    /// Paseo's CLI then also asks for `daemon.get_pairing_offer`.
    pub const DAEMON_STATUS_RPC: &str = "daemonStatusRpc";
    /// `push.unregister.request`: Paseo's app drops its push token from a
    /// host when notifications are turned off, on a host that says so.
    pub const PUSH_TOKEN_REVOCATION: &str = "pushTokenRevocation";
    /// `project.suggestions.request`: Paseo 0.15's first-run setup suggests
    /// the folders agents already ran in, from a host that says so.
    pub const PROJECT_SUGGESTIONS: &str = "projectSuggestions";
    /// `fetch_recent_provider_sessions_request` and `import_agent_request`
    /// take a workspace: Paseo's import sheet, opened from a workspace, lists
    /// the sessions that ran in its folder and imports them into it. From a
    /// host without the flag it says to update the host.
    pub const IMPORT_SESSION_WORKSPACE_TARGET: &str = "importSessionWorkspaceTarget";
    /// `fetch_recent_provider_sessions_request` takes a `query`: the import
    /// sheet shows its search box only for a host that says so.
    pub const IMPORT_SESSION_SEARCH: &str = "importSessionSearch";
    /// Burrow's own: it takes a Reef as its router to the rest of the fleet
    /// (`burrow.fleet.*` messages), so its agents can message agents on
    /// other hosts when that Reef allows it. Paseo's apps ignore it.
    pub const FLEET_ROUTING: &str = "burrowFleetRouting";
    /// Burrow's own: `send_agent_message_request` takes `sourceName`, a
    /// sender outside Burrow (`burrow send --from`). A daemon without it
    /// takes such a prompt as its user's, so `--from` is refused there.
    pub const MESSAGE_SOURCE_NAME: &str = "burrowMessageSourceName";
    /// Paseo 0.17.2: an agent's `send_agent_message_request` takes
    /// `activeTurnBehavior` `steer`, `queue` or `interrupt`, and an agent's
    /// unset behaviour steers (queues where the provider cannot steer).
    /// Paseo's CLI refuses `--behavior steer` from inside an agent on a host
    /// without it (`websocket-server.ts:2518-2519` at v0.19.1).
    pub const AGENT_ACTIVE_TURN_BEHAVIORS: &str = "agentActiveTurnBehaviors";
    /// Paseo 0.18.2: a person's prompt takes `activeTurnBehavior: "queue"`,
    /// and waits in the host's queue for the running turn to end
    /// (`websocket-server.ts:2520-2521`).
    pub const NON_AGENT_MESSAGE_QUEUE: &str = "nonAgentMessageQueue";
    /// Paseo 0.18.2: the host queues agents' messages, saved, and serves
    /// the queue (`agent.queue.sync`, `agent.queue.update`,
    /// `agent.queue.withdraw`, `agent.queue.promote`), and a send's reply
    /// carries its receipt (`websocket-server.ts:2522-2523`).
    pub const AGENT_MESSAGE_QUEUE: &str = "agentMessageQueue";
    /// Paseo 0.19: `agent.provider.switch.request` moves a chat to another
    /// provider, keeping its conversation (`websocket-server.ts:2422-2423`
    /// at v0.19.1, which always sets it).
    pub const PROVIDER_SWITCHING: &str = "providerSwitching";
    // P1
    pub const PROVIDERS_SNAPSHOT: &str = "providersSnapshot";
    pub const CREATION_LIFECYCLE: &str = "creationLifecycle";
    pub const AGENT_THINKING_UPDATE: &str = "agentThinkingUpdate";
    pub const CANONICAL_SUBMITTED_PROMPTS: &str = "canonicalSubmittedPrompts";
    /// Workspace terminals: Paseo's app shows a workspace's terminals and
    /// makes new ones with its `workspaceId`.
    pub const WORKSPACE_TERMINALS: &str = "workspaceTerminals";
    /// `subscribe_terminal_request` takes `restore` (live, the visible
    /// screen with some history, or all of it). crusteo sends it only to a
    /// host that says so.
    pub const TERMINAL_RESTORE_MODES: &str = "terminal-restore-modes";
    /// A resize says whether it claims the terminal's size or only updates
    /// it from the client that holds it.
    pub const TERMINAL_SIZE_OWNERSHIP: &str = "terminal-size-ownership";
    /// Review's "All changes": `subscribe_checkout_diff_request` with
    /// `compare.mode` `"all"`. Without it the app says to update the host
    /// and does not ask. Paseo 0.12.
    pub const CHECKOUT_DIFF_ALL: &str = "checkoutDiffAll";
    /// `fetch_agent_history_request` takes `archivedOnly`,
    /// `excludeSubagents` and the `archived_at` sort: Paseo 0.21's app lists
    /// a workspace's archived agents only from a host that says so.
    pub const ARCHIVED_AGENTS_FILTER: &str = "archivedAgentsFilter";
    /// `workspace.archive.list.request`: Paseo 0.21's app finds archived
    /// workspaces with it. Its rows offer to unarchive without looking at
    /// `workspaceRecovery`, so a host has both or neither.
    pub const WORKSPACE_ARCHIVE_LIST: &str = "workspaceArchiveList";
    /// The latest archives as synced collections, which Paseo 0.21.3's app
    /// holds so its archive opens at once.
    pub const ARCHIVE_HEADS: &str = "archiveHeads";
    /// `workspace.recovery.inspect.request` and `.restore.request`: an
    /// archived workspace opened in Paseo's app says what unarchiving it
    /// takes, and does it.
    pub const WORKSPACE_RECOVERY: &str = "workspaceRecovery";
}

/// The P0 feature set, Paseo 0.12's background workspaces, adding and
/// removing projects, and adding workspaces.
pub const P0_FEATURES: &[&str] = &[
    feature::OWNED_SUBSCRIPTIONS,
    feature::DIRECTORY_SYNC,
    feature::SELECTIVE_AGENT_TIMELINE,
    feature::EXPLICIT_EVENT_SUBSCRIPTIONS,
    feature::PROJECT_LIST,
    feature::WORKSPACE_LABELS,
    feature::BACKGROUND_WORKSPACES,
    feature::PROJECT_ADD,
    feature::STABLE_PROJECT_IDENTITY,
    feature::PROJECT_CREATE_DIRECTORY,
    feature::PROJECT_REMOVE,
    feature::WORKSPACE_MULTIPLICITY,
    feature::AGENT_MESSAGE_PROVENANCE,
    feature::WORKSPACE_SORT_TIMES,
    feature::WORKSPACE_SETUP_OBSERVATION,
    // Paseo's app reads tools and models only from a host that says so: its
    // pickers stayed on "Loading..." without it.
    feature::PROVIDERS_SNAPSHOT,
    feature::WHOLE_TURN_TIMELINE,
    feature::DAEMON_STATUS_RPC,
    // `set_agent_thinking_request`; `paseo agent update --thinking` refuses
    // without the flag.
    feature::AGENT_THINKING_UPDATE,
    feature::PUSH_TOKEN_REVOCATION,
    feature::PROJECT_SUGGESTIONS,
    feature::IMPORT_SESSION_WORKSPACE_TARGET,
    feature::IMPORT_SESSION_SEARCH,
    feature::WORKSPACE_TERMINALS,
    feature::TERMINAL_RESTORE_MODES,
    feature::TERMINAL_SIZE_OWNERSHIP,
    feature::CHECKOUT_DIFF_ALL,
    feature::FLEET_ROUTING,
    feature::MESSAGE_SOURCE_NAME,
    // Paseo 0.19.1's host queue (crusteo 0.3.0, M4).
    feature::AGENT_ACTIVE_TURN_BEHAVIORS,
    feature::NON_AGENT_MESSAGE_QUEUE,
    feature::AGENT_MESSAGE_QUEUE,
    // Paseo 0.19.1's provider switching (crusteo 0.3.0, M7).
    feature::PROVIDER_SWITCHING,
    // Paseo 0.21's archive (crusteo 0.3.1).
    feature::ARCHIVED_AGENTS_FILTER,
    feature::WORKSPACE_ARCHIVE_LIST,
    feature::ARCHIVE_HEADS,
    feature::WORKSPACE_RECOVERY,
];

/// `ServerInfoStatusPayloadSchema`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub status: &'static str,
    pub protocol_version: u32,
    pub server_id: String,
    pub hostname: Option<String>,
    pub version: Option<String>,
    pub permissions: Vec<String>,
    pub desktop_managed: bool,
    pub features: Map<String, Value>,
}

impl ServerInfo {
    pub fn new(server_id: impl Into<String>, hostname: Option<String>, version: &str) -> Self {
        Self {
            status: "server_info",
            protocol_version: PROTOCOL_VERSION,
            server_id: server_id.into(),
            hostname,
            version: Some(version.to_string()),
            permissions: OWNER_PERMISSIONS.iter().map(|p| p.to_string()).collect(),
            desktop_managed: false,
            features: P0_FEATURES
                .iter()
                .map(|name| (name.to_string(), Value::Bool(true)))
                .collect(),
        }
    }

    /// The whole frame, ready to send.
    pub fn frame(&self) -> Value {
        crate::envelope::session("status", self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_has_the_shape_clients_wait_for() {
        let frame = ServerInfo::new("srv_test", Some("example-host".into()), "0.1.0").frame();
        let payload = &frame["message"]["payload"];
        assert_eq!(frame["message"]["type"], "status");
        assert_eq!(payload["status"], "server_info");
        assert_eq!(payload["protocolVersion"], 1);
        assert_eq!(payload["serverId"], "srv_test");
        assert_eq!(payload["features"]["directorySync"], true);
        assert_eq!(payload["features"]["backgroundWorkspaces"], true);
        assert_eq!(payload["features"]["projectAdd"], true);
        assert_eq!(payload["features"]["stableProjectIdentity"], true);
        assert_eq!(payload["features"]["projectRemove"], true);
        assert_eq!(payload["features"]["agentMessageProvenance"], true);
        assert_eq!(payload["features"]["daemonStatusRpc"], true);
        assert_eq!(payload["features"]["agentThinkingUpdate"], true);
        assert_eq!(payload["features"]["pushTokenRevocation"], true);
        assert_eq!(payload["features"]["importSessionWorkspaceTarget"], true);
        assert_eq!(payload["features"]["importSessionSearch"], true);
        assert_eq!(payload["features"]["checkoutDiffAll"], true);
        for queue in [
            "agentActiveTurnBehaviors",
            "nonAgentMessageQueue",
            "agentMessageQueue",
        ] {
            assert_eq!(payload["features"][queue], true, "{queue}");
        }
        assert_eq!(payload["features"]["providerSwitching"], true);
        for archive in [
            "archivedAgentsFilter",
            "workspaceArchiveList",
            "archiveHeads",
            "workspaceRecovery",
        ] {
            assert_eq!(payload["features"][archive], true, "{archive}");
        }
        assert_eq!(payload["permissions"].as_array().unwrap().len(), 9);
    }
}
