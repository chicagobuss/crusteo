//! Paseo's synced collections on the wire (`sync/schemas.ts` and
//! `sync/resources.ts` at v0.21.5): `<prefix>.sync.request` and its response,
//! then `<prefix>.update` for each change. The prefix names the resource:
//! an agent's queue (`agent.queue`), the host's latest archived workspaces
//! (`workspace.archive`), or a workspace's latest archived agents
//! (`agent.archive`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::directory::SubscribeRequest;

pub const ARCHIVED_WORKSPACES_SYNC_REQUEST: &str = "workspace.archive.sync.request";
pub const ARCHIVED_AGENTS_SYNC_REQUEST: &str = "agent.archive.sync.request";

/// `SyncCursorSchema`: the epoch a client's copy is of, and the last
/// sequence it has.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cursor {
    pub epoch: String,
    pub after_seq: u64,
}

/// The args of a collection there is one of (`z.object({})`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NoArgs {}

/// `ArchivedAgentHead`'s args: whose archived agents.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceArgs {
    pub workspace_id: String,
}

/// `<prefix>.sync.request` (`sync/schemas.ts:71-78`). A collection takes no
/// page; one sent is ignored.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRequest<A> {
    pub request_id: String,
    pub args: A,
    #[serde(default)]
    pub subscribe: Option<SubscribeRequest>,
    #[serde(default)]
    pub sync: Option<Cursor>,
}

/// `<prefix>.sync.response`'s payload (`sync/schemas.ts:79-89`): `sync` says
/// snapshot or changes, with the epoch and head; then the `snapshot`
/// (`{items: [{seq, value}], meta}`) or the `delta` (`{upserts, removals,
/// meta?}`); or only the `error`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResponse {
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<Value>,
    pub error: Option<String>,
}

/// `<prefix>.update`'s payload (`sync/schemas.ts:90-99`): one change,
/// `prevSeq` being the sequence this subscriber saw last.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    pub subscription_id: String,
    pub epoch: String,
    pub prev_seq: u64,
    pub seq: u64,
    pub event: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// As Paseo's client sends it: `subscribe: {}` and, coming back, its
    /// cursor.
    #[test]
    fn a_sync_request_reads_as_paseos_client_sends_it() {
        let request: SyncRequest<WorkspaceArgs> = serde_json::from_value(json!({
            "type": ARCHIVED_AGENTS_SYNC_REQUEST, "requestId": "r1",
            "args": {"workspaceId": "w1"},
            "subscribe": {}, "sync": {"epoch": "e1", "afterSeq": 4},
        }))
        .unwrap();
        assert_eq!(request.args.workspace_id, "w1");
        assert_eq!(request.subscribe, Some(SubscribeRequest::default()));
        assert_eq!(
            request.sync,
            Some(Cursor {
                epoch: "e1".into(),
                after_seq: 4
            })
        );
        let bare: SyncRequest<NoArgs> = serde_json::from_value(json!({
            "type": ARCHIVED_WORKSPACES_SYNC_REQUEST, "requestId": "r2", "args": {}}))
        .unwrap();
        assert_eq!((bare.subscribe, bare.sync), (None, None));
        let unnamed = json!({"requestId": "r3", "args": {}});
        assert!(serde_json::from_value::<SyncRequest<WorkspaceArgs>>(unnamed).is_err());
    }

    #[test]
    fn a_sync_response_and_an_update_have_paseos_shape() {
        let response = SyncResponse {
            request_id: "r1".into(),
            subscription_id: Some("sub-1".into()),
            sync: Some(json!({"mode": "snapshot", "epoch": "e1", "headSeq": 1,
                              "reason": "no_cursor"})),
            snapshot: Some(json!({"items": [], "meta": {"held": false}})),
            ..SyncResponse::default()
        };
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({"requestId": "r1", "subscriptionId": "sub-1",
                   "sync": {"mode": "snapshot", "epoch": "e1", "headSeq": 1, "reason": "no_cursor"},
                   "snapshot": {"items": [], "meta": {"held": false}}, "error": null})
        );
        let failed = SyncResponse {
            request_id: "r2".into(),
            error: Some("Agent not found: x".into()),
            ..SyncResponse::default()
        };
        assert_eq!(
            serde_json::to_value(&failed).unwrap(),
            json!({"requestId": "r2", "error": "Agent not found: x"})
        );
        let update = Update {
            subscription_id: "sub-1".into(),
            epoch: "e1".into(),
            prev_seq: 1,
            seq: 2,
            event: json!({"upserts": [], "removals": [{"id": "m1", "seq": 2}]}),
        };
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            json!({"subscriptionId": "sub-1", "epoch": "e1", "prevSeq": 1, "seq": 2,
                   "event": {"upserts": [], "removals": [{"id": "m1", "seq": 2}]}})
        );
    }
}
