//! What the host has archived, for a client to look through and unarchive
//! from (Paseo 0.21's `server/archive/`): a searchable list of archived
//! workspaces, and the latest archives as synced collections that clients
//! keep, so their archive opens at once and filters as someone types.

use std::collections::HashMap;
use std::sync::Arc;

use burrow_protocol::directory::AgentSnapshot;
use burrow_protocol::synced::Cursor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agents::is_subagent;
use crate::store::{Store, StoreEvent, WorkspaceRecord};
use crate::synced::{self, Resource, View};
use crate::text_match::match_class;

/// Archives a synced collection holds, of each kind (`ARCHIVE_HEAD_LIMIT`).
const HEAD_LIMIT: usize = 100;
/// Agents a synced workspace carries, for a client to search by title
/// (`ARCHIVE_HEAD_AGENTS_PER_WORKSPACE`).
const HEAD_AGENTS: usize = 50;
/// Matched agents listed after the latest one (`MATCHED_AGENT_LIMIT`).
const MATCHED_AGENTS: usize = 4;
/// Collections kept for clients that come back (`maxRetainedPartitions`).
const KEPT_HEADS: usize = 128;

/// A synced collection of archives.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Archive {
    /// The latest archived workspaces, and the latest background ones.
    Workspaces,
    /// A workspace's latest archived agents, without subagents.
    Agents { workspace_id: String },
}

/// `workspace.archive.list.request`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRequest {
    pub request_id: String,
    pub limit: usize,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    include_background: Option<bool>,
    #[serde(default)]
    before: Option<Before>,
}

/// The last row of the page before this one.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Before {
    archived_at: String,
    workspace_id: String,
}

/// A row's place in the list: the latest archive first, then by id.
fn place<'a>(archived_at: &'a str, id: &'a str) -> (std::cmp::Reverse<&'a str>, &'a str) {
    (std::cmp::Reverse(archived_at), id)
}

fn workspace_place(workspace: &WorkspaceRecord) -> (std::cmp::Reverse<&str>, &str) {
    let at = workspace.archived_at.as_deref().unwrap_or_default();
    place(at, &workspace.workspace_id)
}

/// Archived workspaces with their project's name, in order. One whose
/// project was removed is left out: it cannot be unarchived.
fn archived_workspaces(store: &Store) -> Vec<(&WorkspaceRecord, &str)> {
    let mut archived: Vec<(&WorkspaceRecord, &str)> = (store.archived_workspaces.values())
        .filter_map(|workspace| {
            let project = store.projects.get(&workspace.project_id)?;
            Some((workspace, project.name()))
        })
        .collect();
    archived.sort_by(|(a, _), (b, _)| workspace_place(a).cmp(&workspace_place(b)));
    archived
}

/// The agents of archived workspaces, last used first.
struct Members<'a>(HashMap<&'a str, Vec<&'a AgentSnapshot>>);

impl<'a> Members<'a> {
    fn of(store: &'a Store) -> Self {
        let mut members: HashMap<&str, Vec<&AgentSnapshot>> = HashMap::new();
        for agent in store.all_agents() {
            if let Some(id) = agent.workspace_id.as_deref()
                && store.archived_workspaces.contains_key(id)
            {
                members.entry(id).or_default().push(agent);
            }
        }
        // Not by activity: archiving is activity, so that would order them
        // by which happened to be archived last.
        let last_used = |agent: &'a AgentSnapshot| -> &'a str {
            (agent.last_user_message_at.as_deref()).unwrap_or(&agent.created_at)
        };
        for agents in members.values_mut() {
            agents.sort_by(|a, b| last_used(b).cmp(last_used(a)));
        }
        Self(members)
    }

    fn in_workspace(&self, workspace: &WorkspaceRecord) -> &[&'a AgentSnapshot] {
        (self.0.get(workspace.workspace_id.as_str())).map_or(&[], Vec::as_slice)
    }
}

/// `ArchivedWorkspacePayloadSchema`.
fn row<'a>(
    workspace: &WorkspaceRecord,
    project_name: &str,
    agents: impl Iterator<Item = &'a AgentSnapshot>,
) -> Value {
    let agents: Vec<Value> = agents
        .map(|a| json!({"id": a.id, "title": a.title, "provider": a.provider}))
        .collect();
    json!({
        "workspaceId": workspace.workspace_id, "projectId": workspace.project_id,
        "projectName": project_name, "name": workspace.name(), "branch": workspace.branch(),
        "archivedAt": workspace.archived_at, "agents": agents,
    })
}

/// Archived workspaces for `request`, and whether there are more. Each names
/// the agent used last, which opening it shows, then those that matched.
pub fn list(store: &Store, request: &ListRequest) -> (Vec<Value>, bool) {
    let query = (request.query.as_deref()).map_or("", str::trim);
    let before = (request.before.as_ref()).map(|row| place(&row.archived_at, &row.workspace_id));
    let members = Members::of(store);
    let mut rows = Vec::new();
    for (workspace, project_name) in archived_workspaces(store) {
        let wanted = (request.include_background == Some(true) || !workspace.background)
            && (request.workspace_id.as_ref()).is_none_or(|id| *id == workspace.workspace_id)
            && before.is_none_or(|before| workspace_place(workspace) > before);
        if !wanted {
            continue;
        }
        let agents = members.in_workspace(workspace);
        let names = [
            workspace.name(),
            project_name,
            workspace.branch().unwrap_or_default(),
        ];
        let Some(matched) = matched_agents(query, names, agents) else {
            continue;
        };
        if rows.len() == request.limit {
            return (rows, true);
        }
        let latest = agents.first().copied();
        let others = (matched.into_iter())
            .filter(|agent| latest.is_none_or(|latest| latest.id != agent.id))
            .take(MATCHED_AGENTS);
        rows.push(row(
            workspace,
            project_name,
            latest.into_iter().chain(others),
        ));
    }
    (rows, false)
}

/// `matchArchivedWorkspace`: whether `query` finds a workspace by its names
/// or by those together with one agent's title; then those agents, closest
/// first. No agents when the names alone matched.
fn matched_agents<'a>(
    query: &str,
    names: [&str; 3],
    agents: &[&'a AgentSnapshot],
) -> Option<Vec<&'a AgentSnapshot>> {
    if match_class(query, &names).is_some() {
        return Some(Vec::new());
    }
    let [name, project, branch] = names;
    let mut matched: Vec<_> = (agents.iter())
        .filter_map(|agent| {
            let title = agent.title.as_deref().unwrap_or_default();
            Some((match_class(query, &[name, project, branch, title])?, *agent))
        })
        .collect();
    matched.sort_by_key(|(class, _)| *class);
    (!matched.is_empty()).then(|| matched.into_iter().map(|(_, agent)| agent).collect())
}

/// What a collection holds now: its items and its meta
/// (`ArchiveHeadMetaSchema`: `hasOlder`, and `complete` when a search of the
/// collection finds all a search of the host would).
fn contents(store: &Store, archive: &Archive) -> (Vec<Value>, Value) {
    match archive {
        Archive::Workspaces => {
            let members = Members::of(store);
            let (background, own): (Vec<_>, Vec<_>) =
                (archived_workspaces(store).into_iter()).partition(|(w, _)| w.background);
            let older = own.len() > HEAD_LIMIT || background.len() > HEAD_LIMIT;
            let latest =
                (own.into_iter().take(HEAD_LIMIT)).chain(background.into_iter().take(HEAD_LIMIT));
            let mut cut = false;
            let items = latest
                .map(|(workspace, project_name)| {
                    let agents = members.in_workspace(workspace);
                    // Nothing finds an agent without a title; the latest is
                    // there to open the workspace on.
                    let titled = || {
                        (agents.iter().copied().skip(1))
                            .filter(|a| a.title.as_ref().is_some_and(|t| !t.is_empty()))
                    };
                    cut |= titled().count() >= HEAD_AGENTS;
                    let kept =
                        (agents.first().copied().into_iter()).chain(titled().take(HEAD_AGENTS - 1));
                    let mut item = row(workspace, project_name, kept);
                    item["background"] = workspace.background.into();
                    item
                })
                .collect();
            (
                items,
                json!({"hasOlder": older, "complete": !older && !cut}),
            )
        }
        Archive::Agents { workspace_id } => {
            let mut agents: Vec<&AgentSnapshot> = (store.archived.values())
                .filter(|a| a.workspace_id.as_ref() == Some(workspace_id) && !is_subagent(a))
                .collect();
            let older = agents.len() > HEAD_LIMIT;
            let at = |a: &AgentSnapshot| a.archived_at.clone().unwrap_or_default();
            agents.sort_by(|a, b| place(&at(a), &a.id).cmp(&place(&at(b), &b.id)));
            let items = (agents.into_iter().take(HEAD_LIMIT))
                .map(|a| {
                    json!({"id": a.id, "title": a.title, "provider": a.provider,
                           "archivedAt": a.archived_at})
                })
                .collect();
            (items, json!({"hasOlder": older, "complete": !older}))
        }
    }
}

/// The synced collections someone asked for. Only a watched one is brought up
/// to date as the archive changes; any other waits for its next read.
#[derive(Debug, Clone, Default)]
pub struct Heads {
    /// The archive changed since [`publish`].
    changed: bool,
    kept: HashMap<Archive, Head>,
}

#[derive(Debug, Clone)]
struct Head {
    view: View,
    /// Cloned into each subscription to it.
    watch: Arc<()>,
    stale: bool,
}

impl Head {
    fn watched(&self) -> bool {
        Arc::strong_count(&self.watch) > 1
    }
}

impl Heads {
    /// Something a collection may show changed.
    pub fn touch(&mut self) {
        self.changed = true;
    }
}

/// Reads a synced collection. What it returns keeps it watched, so nothing
/// that happens before the subscription is open is missed.
pub fn read(store: &mut Store, archive: Archive, cursor: Option<&Cursor>) -> synced::Read {
    let mut heads = std::mem::take(&mut store.heads);
    if heads.kept.len() >= KEPT_HEADS && !heads.kept.contains_key(&archive) {
        heads.kept.retain(|_, head| head.watched());
    }
    let head = heads.kept.entry(archive.clone()).or_insert_with(|| {
        let id_field = match archive {
            Archive::Workspaces => "workspaceId",
            Archive::Agents { .. } => "id",
        };
        let (items, meta) = contents(store, &archive);
        Head {
            view: View::new(id_field, items, meta),
            watch: Arc::default(),
            stale: false,
        }
    });
    if std::mem::take(&mut head.stale) {
        let (items, meta) = contents(store, &archive);
        head.view.replace(items, meta);
    }
    let mut read = head.view.read(Resource::Archive(archive), cursor);
    read.watch = Some(head.watch.clone());
    store.heads = heads;
    read
}

/// The changes to the watched collections since the last call, for whoever
/// changed the store to publish with its own events.
pub fn publish(store: &mut Store) -> Vec<StoreEvent> {
    if !std::mem::take(&mut store.heads.changed) {
        return Vec::new();
    }
    let mut heads = std::mem::take(&mut store.heads);
    let mut events = Vec::new();
    for (archive, head) in &mut heads.kept {
        if !head.watched() {
            head.stale = true;
            continue;
        }
        let (items, meta) = contents(store, archive);
        if let Some(change) = head.view.replace(items, meta) {
            let resource = Resource::Archive(archive.clone());
            events.push(StoreEvent::Synced { resource, change });
        }
    }
    store.heads = heads;
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    use burrow_protocol::directory::{ProjectKind, WorkspaceKind};

    use crate::agents::PARENT_AGENT_LABEL;
    use crate::store::ProjectRecord;

    /// `n` seconds into the day.
    fn at(n: usize) -> String {
        crate::clock::iso_from_ms(1_781_000_000_000 + n as i64 * 1000)
    }

    fn store() -> Store {
        let mut store = Store::new();
        for id in ["shop", "gone"] {
            store.upsert_project(ProjectRecord {
                project_id: id.into(),
                project_key: format!("host:srv:/{id}"),
                root_path: format!("/{id}"),
                kind: ProjectKind::Git,
                display_name: id.into(),
                custom_name: None,
            });
        }
        store
    }

    fn workspace(store: &mut Store, project: &str, id: &str, name: &str, background: bool) {
        store.upsert_workspace(WorkspaceRecord {
            workspace_id: id.into(),
            project_id: project.into(),
            cwd: format!("/{project}/{id}"),
            kind: WorkspaceKind::Directory,
            display_name: name.into(),
            title: None,
            pinned_at: None,
            labels: Vec::new(),
            git: None,
            background,
            base_branch: None,
            archived_at: None,
            head: None,
            archived_agents: None,
            created_at: None,
            setup_status: None,
        });
    }

    fn agent(store: &mut Store, workspace: &str, id: &str, title: Option<&str>, used: usize) {
        let mut agent = crate::seed::agent(id, "/shop", Some(workspace), "");
        agent.title = title.map(str::to_string);
        agent.last_user_message_at = Some(at(used));
        store.upsert_agent(agent);
    }

    fn asked(store: &Store, more: Value) -> (Vec<Value>, bool) {
        let mut request = json!({"requestId": "r", "limit": 50});
        (request.as_object_mut().unwrap()).extend(more.as_object().unwrap().clone());
        list(store, &serde_json::from_value(request).unwrap())
    }

    fn ids(rows: &[Value], field: &str) -> Vec<String> {
        (rows.iter())
            .map(|row| row[field].as_str().unwrap().to_string())
            .collect()
    }

    fn agent_ids(row: &Value) -> Vec<String> {
        ids(row["agents"].as_array().unwrap(), "id")
    }

    /// `workspace-archive-list.e2e.test.ts`: the latest archive first, a page
    /// at a time, without background workspaces or those of a project that
    /// was removed.
    #[test]
    fn archived_workspaces_are_listed_latest_first_a_page_at_a_time() {
        let mut store = store();
        for (n, id) in ["w1", "w2", "w3"].into_iter().enumerate() {
            workspace(&mut store, "shop", id, id, false);
            // Two at the same moment go by id.
            store.archive_workspace(id, &at(n.min(1)));
        }
        workspace(&mut store, "shop", "hidden", "hidden", true);
        store.archive_workspace("hidden", &at(9));
        workspace(&mut store, "gone", "lost", "lost", false);
        store.remove_project("gone", &at(9));
        workspace(&mut store, "shop", "open", "open", false);

        let (all, more) = asked(&store, json!({}));
        assert_eq!(ids(&all, "workspaceId"), ["w2", "w3", "w1"]);
        assert!(!more);
        assert_eq!(
            all[0],
            json!({"workspaceId": "w2", "projectId": "shop", "projectName": "shop", "name": "w2",
                   "branch": null, "archivedAt": at(1), "agents": []})
        );
        let (first, more) = asked(&store, json!({"limit": 2}));
        assert_eq!((ids(&first, "workspaceId").len(), more), (2, true));
        let before = json!({"archivedAt": first[1]["archivedAt"], "workspaceId": "w3"});
        let (second, more) = asked(&store, json!({"limit": 2, "before": before}));
        assert_eq!(ids(&second, "workspaceId"), ["w1"]);
        assert!(!more);

        let (with_background, _) = asked(&store, json!({"includeBackground": true}));
        assert_eq!(ids(&with_background, "workspaceId")[0], "hidden");
        let (one, _) = asked(&store, json!({"workspaceId": "w1", "limit": 1}));
        assert_eq!(ids(&one, "workspaceId"), ["w1"]);
    }

    #[test]
    fn a_search_finds_a_workspace_by_its_names_or_an_agents_title() {
        let mut store = store();
        workspace(&mut store, "shop", "w1", "Billing dashboard", false);
        agent(&mut store, "w1", "a-old", Some("Invoice audit"), 1);
        agent(&mut store, "w1", "a-new", Some("Notes"), 2);
        workspace(&mut store, "shop", "w2", "Receipts", false);
        for id in ["w1", "w2"] {
            store.archive_workspace(id, &at(5));
        }
        let found = |query: &str| asked(&store, json!({"query": query})).0;

        // By its own names: the agent used last, for opening it.
        let named = found("billing");
        assert_eq!(ids(&named, "workspaceId"), ["w1"]);
        assert_eq!(agent_ids(&named[0]), ["a-new"]);
        // Through an agent: that one is named too.
        assert_eq!(agent_ids(&found(" billing audit ")[0]), ["a-new", "a-old"]);
        assert_eq!(ids(&found("bulling"), "workspaceId"), ["w1"], "a typo");
        assert!(found("zebra").is_empty());
        assert_eq!(found("shop").len(), 2, "by project");
    }

    fn synced(store: &mut Store, archive: Archive) -> (synced::Read, Vec<Value>, Value) {
        let read = read(store, archive, None);
        let snapshot = &read.body["snapshot"];
        let items = (snapshot["items"].as_array().unwrap().iter())
            .map(|item| item["value"].clone())
            .collect();
        let meta = snapshot["meta"].clone();
        (read, items, meta)
    }

    #[test]
    fn a_synced_archive_holds_the_latest_of_each_kind_and_says_what_it_left_out() {
        let mut store = store();
        workspace(&mut store, "shop", "hidden", "hidden", true);
        store.archive_workspace("hidden", &at(0));
        for n in 0..HEAD_LIMIT {
            let id = format!("w{n:03}");
            workspace(&mut store, "shop", &id, &id, false);
            store.archive_workspace(&id, &at(n));
        }
        let (_, items, meta) = synced(&mut store, Archive::Workspaces);
        assert_eq!(items.len(), HEAD_LIMIT + 1);
        assert_eq!(items[HEAD_LIMIT]["background"], true);
        assert_eq!(meta, json!({"hasOlder": false, "complete": true}));

        workspace(&mut store, "shop", "last", "last", false);
        store.archive_workspace("last", &at(HEAD_LIMIT));
        publish(&mut store);
        let (_, items, meta) = synced(&mut store, Archive::Workspaces);
        assert_eq!(items.len(), HEAD_LIMIT + 1);
        assert!(!ids(&items, "workspaceId").contains(&"w000".to_string()));
        assert_eq!(meta, json!({"hasOlder": true, "complete": false}));
    }

    #[test]
    fn a_synced_workspace_carries_its_titled_agents_up_to_a_limit() {
        let mut store = store();
        workspace(&mut store, "shop", "w1", "w1", false);
        for n in 0..HEAD_AGENTS - 1 {
            agent(&mut store, "w1", &format!("a{n:02}"), Some("titled"), n);
        }
        agent(&mut store, "w1", "untitled", None, 500);
        agent(&mut store, "w1", "also-untitled", None, 400);
        store.archive_workspace("w1", &at(900));
        let (_, items, meta) = synced(&mut store, Archive::Workspaces);
        let listed = agent_ids(&items[0]);
        assert_eq!(listed.len(), HEAD_AGENTS);
        assert_eq!(
            &listed[..2],
            ["untitled", "a48"],
            "the latest, titled or not"
        );
        assert_eq!(
            meta["complete"], true,
            "nothing a search could find is missing"
        );

        agent(&mut store, "w1", "one-more", Some("titled"), 100);
        publish(&mut store);
        let (_, items, meta) = synced(&mut store, Archive::Workspaces);
        assert_eq!(agent_ids(&items[0]).len(), HEAD_AGENTS);
        assert_eq!(meta, json!({"hasOlder": false, "complete": false}));
    }

    #[test]
    fn a_workspaces_archived_agents_leave_out_subagents() {
        let mut store = store();
        workspace(&mut store, "shop", "w1", "w1", false);
        for (n, id) in ["a1", "a2", "open"].into_iter().enumerate() {
            agent(&mut store, "w1", id, Some(id), n);
        }
        let mut sub = crate::seed::agent("sub", "/shop", Some("w1"), "sub");
        sub.labels.insert(PARENT_AGENT_LABEL.into(), "a1".into());
        store.upsert_agent(sub);
        for (n, id) in ["a1", "a2", "sub"].into_iter().enumerate() {
            store.archive_agent(id, &at(n));
        }
        let of = Archive::Agents {
            workspace_id: "w1".into(),
        };
        let (_, items, meta) = synced(&mut store, of);
        assert_eq!(
            items,
            [
                json!({"id": "a2", "title": "a2", "provider": "echo", "archivedAt": at(1)}),
                json!({"id": "a1", "title": "a1", "provider": "echo", "archivedAt": at(0)}),
            ]
        );
        assert_eq!(meta, json!({"hasOlder": false, "complete": true}));
    }

    /// Only what someone watches is worked out as the store changes; a
    /// client that comes back still gets only what changed meanwhile.
    #[test]
    fn a_collection_is_kept_up_to_date_while_it_is_watched() {
        let mut store = store();
        workspace(&mut store, "shop", "w1", "w1", false);
        agent(&mut store, "w1", "a1", Some("a1"), 1);
        agent(&mut store, "w1", "a2", Some("a2"), 2);
        publish(&mut store);
        let of = Archive::Agents {
            workspace_id: "w1".into(),
        };
        let watched = read(&mut store, of.clone(), None);

        // Nothing it shows: an agent at work.
        agent(&mut store, "w1", "a1", Some("a1"), 3);
        assert!(!store.heads.changed, "a busy agent costs nothing");
        store.archive_agent("a1", &at(4));
        let events = publish(&mut store);
        let [StoreEvent::Synced { resource, change }] = &events[..] else {
            panic!("{events:?}");
        };
        assert_eq!(*resource, Resource::Archive(of.clone()));
        assert_eq!(change.delta["upserts"][0]["value"]["id"], "a1");
        assert_eq!(publish(&mut store), []);

        let cursor = Cursor {
            epoch: watched.epoch.clone(),
            after_seq: change.seq,
        };
        drop(watched);
        store.archive_agent("a2", &at(5));
        store.unarchive_agent("a1");
        assert_eq!(publish(&mut store), [], "nobody is told");
        let back = read(&mut store, of, Some(&cursor)).body;
        assert_eq!(back["sync"]["mode"], "changes");
        assert_eq!(back["delta"]["upserts"][0]["value"]["id"], "a2");
        assert_eq!(back["delta"]["removals"][0]["id"], "a1");
    }

    /// An agent a message brought back while its workspace stays archived is
    /// still listed with it, under the title it has now.
    #[test]
    fn a_live_agent_of_an_archived_workspace_is_followed() {
        let mut store = store();
        workspace(&mut store, "shop", "w1", "w1", false);
        agent(&mut store, "w1", "a1", Some("before"), 1);
        store.archive_agent("a1", &at(2));
        store.archive_workspace("w1", &at(2));
        let _watched = read(&mut store, Archive::Workspaces, None);
        publish(&mut store);
        let pushed = |store: &mut Store| -> Value {
            let events = publish(store);
            let [StoreEvent::Synced { change, .. }] = &events[..] else {
                panic!("{events:?}");
            };
            change.delta.clone()
        };
        store.unarchive_agent("a1");
        assert_eq!(publish(&mut store), [], "listed as before");
        agent(&mut store, "w1", "a1", Some("after"), 3);
        let row = &pushed(&mut store)["upserts"][0]["value"];
        assert_eq!(row["agents"][0]["title"], "after", "{row}");
        agent(&mut store, "w1", "a1", Some("after"), 3);
        assert!(!store.heads.changed, "at work, with nothing there new");
        store.delete_agent("a1");
        let row = &pushed(&mut store)["upserts"][0]["value"];
        assert_eq!(row["agents"], json!([]));
        store.unarchive_workspace("w1", None).unwrap();
        assert_eq!(pushed(&mut store)["removals"][0]["id"], "w1");
    }

    /// Those it lists, unless archived again since. One archived before 0.3.1
    /// lists none: then those of the minute before.
    #[test]
    fn unarchiving_brings_back_the_agents_archived_along() {
        let listed = Some(vec!["along".to_string(), "again".to_string()]);
        for (listed, earlier, stamp) in [(listed, 99, "listed"), (None, 39, "by time")] {
            let mut store = store();
            workspace(&mut store, "shop", "w1", "w1", false);
            for (id, home) in [
                ("along", "w1"),
                ("earlier", "w1"),
                ("again", "w1"),
                ("elsewhere", "w2"),
            ] {
                agent(&mut store, home, id, Some(id), 0);
            }
            store.archive_agent("earlier", &at(earlier));
            store.archive_agent("along", &at(98));
            store.archive_agent("elsewhere", &at(98));
            store.workspaces.get_mut("w1").unwrap().archived_agents = listed;
            store.archive_workspace("w1", &at(100));
            store.archive_agent("again", &at(200));
            let now = crate::git::GitFacts {
                worktree_root: "/shop/w1".into(),
                branch: Some("renamed".into()),
                remote_url: None,
                main_repo_root: None,
                paseo_owned: false,
            };
            let events = store.unarchive_workspace("w1", Some(now)).unwrap();
            let said: Vec<_> = (events.iter())
                .filter_map(|event| match event {
                    StoreEvent::Agent { change, .. } => Some(format!("{change:?}")),
                    _ => None,
                })
                .collect();
            assert_eq!(said.len(), 1, "{stamp}");
            assert!(said[0].contains("renamed"), "its checkout as it is now");
            assert!(store.agents.get("again").is_none(), "{stamp}");
            assert_eq!(store.workspaces.get("w1").unwrap().archived_agents, None);
            assert!(store.agents.get("along").is_some(), "{stamp}");
            assert!(store.agents.get("earlier").is_none(), "{stamp}");
            assert!(store.agents.get("elsewhere").is_none(), "{stamp}");
            assert!(store.unarchive_workspace("w1", None).is_err());
        }
    }
}
