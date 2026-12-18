//! Keeping some of the fleet off the screen without touching it.
//!
//! A [`Filter`] says which names to keep off; this works out what that
//! covers: what is in a hidden place, the agents a hidden agent started, and
//! the workspaces and projects left with nothing else in them. The agents
//! themselves carry on, and whatever must count every agent (archiving a
//! workspace, restarting a host) reads [`Host::whole`].

use std::collections::{BTreeSet, HashMap};
use std::fmt::Debug;
use std::sync::Arc;

use crate::directory::{DirChange, Directory, label_key};
use crate::labels::{self, Assignment, Catalog, LabelId};
use crate::{Agent, Fleet, Host, HostConfig, Project, Workspace};

/// Which names stay off the screen.
pub trait Filter: Debug + Send + Sync {
    /// The host called `name`, and everything on it.
    fn hides_host(&self, name: &str) -> bool;
    /// Anything that goes by `name`: an agent's title, a workspace, a
    /// project, a folder or a label.
    fn hides_name(&self, name: &str) -> bool;
    /// The usage gauge of the account called `name`.
    fn hides_account(&self, name: &str) -> bool {
        self.hides_name(name)
    }
}

/// The hosts to show of `hosts`.
pub fn shown_hosts(hosts: Vec<HostConfig>, by: Option<&dyn Filter>) -> Vec<HostConfig> {
    (hosts.into_iter())
        .filter(|host| by.is_none_or(|by| !by.hides_host(&host.name)))
        .collect()
}

/// `catalog` without the labels whose names are kept off.
pub fn shown_labels(mut catalog: Catalog, by: &dyn Filter) -> Catalog {
    catalog.labels.retain(|label| !by.hides_name(&label.name));
    catalog
}

#[derive(Debug, Clone)]
struct Rules {
    by: Arc<dyn Filter>,
    /// Labels kept off by name. An agent names its labels by id only.
    labels: BTreeSet<LabelId>,
    /// What workspaces call those labels, which may be an older name.
    aliases: BTreeSet<String>,
    /// Every label there is or was, in reef mode: what another id is called
    /// is not known yet.
    known: Option<BTreeSet<LabelId>>,
}

impl Rules {
    fn new(by: Arc<dyn Filter>, catalog: Option<&Catalog>) -> Self {
        let labels: BTreeSet<LabelId> = (catalog.into_iter())
            .flat_map(|catalog| &catalog.labels)
            .filter(|label| by.hides_name(&label.name))
            .map(|label| label.id.clone())
            .collect();
        let aliases = (catalog.into_iter())
            .flat_map(|catalog| &catalog.aliases)
            .filter(|(_, id)| labels.contains(id))
            .map(|(name, _)| name.clone())
            .collect();
        let known = catalog.map(|catalog| {
            let live = catalog.labels.iter().map(|label| &label.id);
            live.chain(&catalog.tombstones).cloned().collect()
        });
        Self {
            by,
            labels,
            aliases,
            known,
        }
    }

    fn any<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> bool {
        (names.into_iter()).any(|name| !name.is_empty() && self.by.hides_name(name))
    }

    fn project(&self, project: &Project) -> bool {
        self.any([
            project.project_display_name.as_str(),
            project.project_custom_name.as_deref().unwrap_or_default(),
            project.project_root_path.as_str(),
        ])
    }

    fn workspace(&self, workspace: &Workspace) -> bool {
        let aliased = (workspace.labels.iter()).any(|l| self.aliases.contains(&label_key(l)));
        aliased
            || self.any(
                [
                    workspace.name.as_str(),
                    workspace.title.as_deref().unwrap_or_default(),
                    workspace.directory(),
                    workspace.branch().unwrap_or_default(),
                    workspace.project_display_name.as_str(),
                    workspace.project_custom_name.as_deref().unwrap_or_default(),
                    workspace.project_root_path.as_str(),
                ]
                .into_iter()
                .chain(workspace.labels.iter().map(String::as_str)),
            )
    }

    fn agent(&self, agent: &Agent) -> bool {
        let labelled = match labels::assignment(&agent.labels) {
            Assignment::Labels(ids) => ids.iter().any(|id| {
                let unknown = (self.known.as_ref()).is_some_and(|known| !known.contains(id));
                unknown || self.labels.contains(id)
            }),
            _ => false,
        };
        let shown = crate::tiers::shown(&agent.labels);
        labelled
            || self.any(
                [
                    agent.title.as_deref().unwrap_or_default(),
                    agent.cwd.as_str(),
                ]
                .into_iter()
                .chain(
                    shown
                        .iter()
                        .flat_map(|(key, value)| [key.as_str(), value.as_str()]),
                ),
            )
    }
}

/// The ids on one host that are kept off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Hidden {
    projects: BTreeSet<String>,
    workspaces: BTreeSet<String>,
    agents: BTreeSet<String>,
}

impl Hidden {
    fn of(directory: &Directory, rules: &Rules) -> Self {
        let projects: BTreeSet<String> = (directory.projects.values())
            .filter(|project| rules.project(project))
            .map(|project| project.project_id.clone())
            .collect();
        let workspaces: BTreeSet<String> = (directory.workspaces.values())
            .filter(|w| projects.contains(&w.project_id) || rules.workspace(w))
            .map(|w| w.id.clone())
            .collect();
        let mut agents: BTreeSet<String> = (directory.agents.values())
            .filter(|agent| {
                // One whose parent or workspace is not there may belong to a
                // hidden one; nothing is left to tell by.
                let orphan = (agent.parent_agent_id.as_ref())
                    .is_some_and(|id| !directory.agents.contains_key(id));
                let placeless = (agent.workspace_id.as_ref()).is_some_and(|id| {
                    workspaces.contains(id) || !directory.workspaces.contains_key(id)
                });
                placeless || orphan || rules.agent(agent)
            })
            .map(|agent| agent.id.clone())
            .collect();
        // An agent started by a hidden one goes with it, however deep.
        loop {
            let started: Vec<String> = (directory.agents.values())
                .filter(|agent| !agents.contains(&agent.id))
                .filter(|agent| {
                    (agent.parent_agent_id.as_ref()).is_some_and(|p| agents.contains(p))
                })
                .map(|agent| agent.id.clone())
                .collect();
            if started.is_empty() {
                break;
            }
            agents.extend(started);
        }
        let mut hidden = Self {
            projects,
            workspaces,
            agents,
        };
        hidden.add_emptied(directory);
        hidden
    }

    /// A workspace every agent of which is hidden says what they work on by
    /// being there, and so does a project with only such workspaces.
    fn add_emptied(&mut self, directory: &Directory) {
        let mut left: HashMap<&str, bool> = HashMap::new();
        for agent in directory.agents.values() {
            if let Some(workspace) = agent.workspace_id.as_deref() {
                *left.entry(workspace).or_default() |= !self.agents.contains(&agent.id);
            }
        }
        let emptied = left.into_iter().filter(|(_, any)| !any);
        (self.workspaces).extend(emptied.map(|(workspace, _)| workspace.to_string()));

        let mut left: HashMap<&str, bool> = HashMap::new();
        for workspace in directory.workspaces.values() {
            *left.entry(&workspace.project_id).or_default() |=
                !self.workspaces.contains(&workspace.id);
        }
        let emptied = left.into_iter().filter(|(_, any)| !any);
        (self.projects).extend(emptied.map(|(project, _)| project.to_string()));
    }
}

/// What a filtered [`Host`] keeps beside the directory it shows.
#[derive(Debug, Clone)]
pub struct Filtered {
    rules: Rules,
    whole: Directory,
    hidden: Hidden,
    /// The directory shown is from before the host began listing again.
    behind: bool,
    /// Something shown until now was hidden, since last asked.
    hid: bool,
}

impl Filtered {
    /// Brings `shown` up to date with the whole directory. Most pushes
    /// change one agent in place, so only a change to what is hidden or
    /// listed copies everything.
    fn catch_up(&mut self, shown: &mut Directory) {
        let changes = std::mem::take(&mut self.whole.journal);
        // Not before the agents, or a workspace not shown yet looks gone.
        shown.hydrated = self.whole.hydrated && self.whole.agents_hydrated;
        shown.agents_hydrated = self.whole.agents_hydrated;
        shown.subscriptions = self.whole.subscriptions.clone();
        shown.projects_from_workspaces = self.whole.projects_from_workspaces;
        if !self.whole.agents_hydrated {
            // Half a list does not say whose agents, or workspaces, are
            // whose: what was shown before stays until it is whole.
            self.behind = true;
            return;
        }
        let hidden = Hidden::of(&self.whole, &self.rules);
        let in_place = !std::mem::take(&mut self.behind)
            && hidden == self.hidden
            && (changes.iter()).all(|change| {
                matches!(
                    change,
                    DirChange::AgentUpdated(_) | DirChange::WorkspaceDetail(_)
                )
            });
        self.hidden = hidden;
        if !in_place {
            self.hid |= (shown.agents.keys()).any(|id| self.hidden.agents.contains(id));
            let journal = std::mem::take(&mut shown.journal);
            *shown = self.project();
            shown.journal = journal;
            shown.journal.push(DirChange::Bulk);
            return;
        }
        for change in changes {
            let copied = match &change {
                DirChange::AgentUpdated(id) if !self.hidden.agents.contains(id) => {
                    (self.whole.agents.get(id))
                        .map(|agent| shown.agents.insert(id.clone(), agent.clone()))
                        .is_some()
                }
                DirChange::WorkspaceDetail(id) if !self.hidden.workspaces.contains(id) => {
                    (self.whole.workspaces.get(id))
                        .map(|workspace| shown.workspaces.insert(id.clone(), workspace.clone()))
                        .is_some()
                }
                _ => false,
            };
            if copied {
                shown.journal.push(change);
            }
        }
    }

    fn project(&self) -> Directory {
        let (whole, hidden) = (&self.whole, &self.hidden);
        if !whole.agents_hydrated {
            return Directory {
                subscriptions: whole.subscriptions.clone(),
                projects_from_workspaces: whole.projects_from_workspaces,
                ..Default::default()
            };
        }
        Directory {
            workspaces: (whole.workspaces.iter())
                .filter(|(id, _)| !hidden.workspaces.contains(*id))
                .map(|(id, workspace)| (id.clone(), workspace.clone()))
                .collect(),
            projects: (whole.projects.iter())
                .filter(|(id, _)| !hidden.projects.contains(*id))
                .map(|(id, project)| (id.clone(), project.clone()))
                .collect(),
            agents: (whole.agents.iter())
                .filter(|(id, _)| !hidden.agents.contains(*id))
                .map(|(id, agent)| (id.clone(), agent.clone()))
                .collect(),
            labels: (whole.labels.iter())
                .filter(|label| !self.rules.by.hides_name(&label.name))
                .cloned()
                .collect(),
            workspace_cursor: whole.workspace_cursor.clone(),
            agent_cursor: whole.agent_cursor.clone(),
            project_cursor: whole.project_cursor.clone(),
            subscriptions: whole.subscriptions.clone(),
            hydrated: whole.hydrated,
            agents_hydrated: whole.agents_hydrated,
            projects_from_workspaces: whole.projects_from_workspaces,
            journal: Vec::new(),
        }
    }
}

impl Host {
    /// Everything the host has reported, also what a filter keeps off
    /// [`Host::directory`].
    pub fn whole(&self) -> &Directory {
        (self.filtered.as_ref()).map_or(&self.directory, |filtered| &filtered.whole)
    }

    /// Changes what the host has reported. A host with a filter must be
    /// changed this way, not through [`Host::directory`], which is then only
    /// what is shown of it.
    pub fn update<R>(&mut self, change: impl FnOnce(&mut Directory) -> R) -> R {
        let Some(filtered) = &mut self.filtered else {
            return change(&mut self.directory);
        };
        let out = change(&mut filtered.whole);
        filtered.catch_up(&mut self.directory);
        out
    }

    /// Shows all of the host but what `by` keeps off, or all with none.
    pub(crate) fn set_filter(&mut self, by: Option<Arc<dyn Filter>>, catalog: Option<&Catalog>) {
        let journal = std::mem::take(&mut self.directory.journal);
        let shown: Vec<String> = self.directory.agents.keys().cloned().collect();
        if let Some(filtered) = self.filtered.take() {
            self.directory = filtered.whole;
        }
        self.directory.journal.clear();
        if let Some(by) = by {
            let rules = Rules::new(by, catalog);
            let whole = std::mem::take(&mut self.directory);
            let hidden = Hidden::of(&whole, &rules);
            let filtered = Filtered {
                hid: shown.iter().any(|id| hidden.agents.contains(id)),
                hidden,
                rules,
                whole,
                behind: false,
            };
            self.directory = filtered.project();
            self.filtered = Some(Box::new(filtered));
        }
        self.directory.journal = journal;
        self.directory.journal.push(DirChange::Bulk);
    }

    /// What to call `agent`, of [`Self::whole`], where it has to be counted:
    /// its title through `shown`, or no more than that it is there.
    pub fn title_of(&self, agent: &Agent, shown: impl FnOnce(&str) -> String) -> String {
        if self.directory.agents.contains_key(&agent.id) {
            shown(&agent.display_title())
        } else {
            "A hidden agent".into()
        }
    }

    /// Whether something shown of the host has been hidden since this was
    /// last asked, by a new name say.
    pub fn take_hid(&mut self) -> bool {
        (self.filtered.as_mut()).is_some_and(|filtered| std::mem::take(&mut filtered.hid))
    }

    /// Whether `agent` may be shown, one the host may no longer list (its
    /// history has archived ones), in a workspace and project called
    /// `places`.
    pub fn shows(&self, agent: &Agent, places: &[&str]) -> bool {
        let Some(Filtered { rules, hidden, .. }) = self.filtered.as_deref() else {
            return true;
        };
        let within = |ids: &BTreeSet<String>, id: &Option<String>| {
            id.as_ref().is_some_and(|id| ids.contains(id))
        };
        !hidden.agents.contains(&agent.id)
            && (agent.parent_agent_id.as_ref())
                .is_none_or(|id| self.directory.agents.contains_key(id))
            && !within(&hidden.workspaces, &agent.workspace_id)
            && !rules.any(places.iter().copied())
            && !rules.agent(agent)
    }
}

impl Fleet {
    /// Keeps what `by` names off every host's [`Host::directory`]; none
    /// shows everything again. The hosts it names are the caller's to leave
    /// out ([`shown_hosts`]), and a host added later has no filter until this
    /// is called again.
    pub fn set_filter(&mut self, by: Option<Arc<dyn Filter>>, catalog: Option<&Catalog>) {
        for host in &mut self.hosts {
            host.set_filter(by.clone(), catalog);
        }
    }

    /// Whether a filter keeps anything off.
    pub fn filtered(&self) -> bool {
        self.hosts.iter().any(|host| host.filtered.is_some())
    }

    /// Whether the agent `key` names ([`crate::called`]), whose host is not
    /// said, may be named on screen.
    /// With a filter only the one agent the hosts list now may: little is
    /// known of any other, and showing a hidden one is worse than leaving one
    /// out.
    pub fn shows_agent(&self, key: &str) -> bool {
        if !self.filtered() {
            return true;
        }
        // It may name an agent on each of two hosts, one of them hidden.
        let hidden = self.hosts.iter().flat_map(|host| {
            (host.filtered.iter()).flat_map(move |filtered| {
                (filtered.whole.agents.values())
                    .filter(|agent| filtered.hidden.agents.contains(&agent.id))
                    .map(move |agent| (host, agent))
            })
        });
        crate::called(self.agents(), key).len() == 1 && crate::called(hidden, key).is_empty()
    }

    /// A copy of this fleet with only what `by` lets be shown. A host that is
    /// `listing` its agents again is as in `before`, by the same filter:
    /// half a list does not say who is whose.
    pub fn shown_by(
        &self,
        by: &Arc<dyn Filter>,
        before: Option<&Fleet>,
        listing: impl Fn(&Host) -> bool,
    ) -> Fleet {
        let mut shown = Fleet {
            hosts: (self.hosts.iter())
                .filter(|host| !by.hides_host(host.name()))
                .cloned()
                .collect(),
            labels: (self.labels.clone()).map(|catalog| shown_labels(catalog, by.as_ref())),
        };
        shown.set_filter(Some(by.clone()), self.labels.as_ref());
        for host in shown.hosts.iter_mut().filter(|host| listing(host)) {
            let before = before.and_then(|before| before.host(host.id()));
            host.directory = before.map_or_else(Directory::default, |h| h.directory.clone());
        }
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostId;
    use serde_json::{Value, json};

    #[derive(Debug)]
    struct Words(&'static str);

    impl Filter for Words {
        fn hides_host(&self, name: &str) -> bool {
            name == "quiet"
        }
        fn hides_name(&self, name: &str) -> bool {
            name.to_lowercase().contains(self.0)
        }
    }

    fn workspace(id: &str, project: &str, name: &str) -> Value {
        json!({"type": "workspace_update", "payload": {"kind": "upsert", "workspace": {
            "id": id, "projectId": project, "projectDisplayName": project,
            "projectRootPath": format!("/src/{project}"), "name": name, "status": "done"}}})
    }

    fn agent(id: &str, workspace: &str, title: &str, parent: Option<&str>) -> Value {
        json!({"type": "agent_update", "payload": {"kind": "upsert", "agent": {
            "id": id, "workspaceId": workspace, "title": title, "status": "running",
            "parentAgentId": parent, "cwd": "/src"}}})
    }

    fn fleet() -> Fleet {
        let mut fleet = Fleet::new(["box", "quiet"].map(|name| HostConfig {
            name: name.into(),
            ..Default::default()
        }));
        for push in [
            workspace("w1", "site", "main"),
            workspace("w2", "site", "secret plan"),
            workspace("w3", "secret", "main"),
            workspace("w4", "lone", "main"),
            agent("a1", "w1", "Fix the footer", None),
            agent("a2", "w1", "Secret errand", None),
            agent("a3", "w1", "Look something up", Some("a2")),
            agent("a4", "w1", "Look deeper", Some("a3")),
            agent("b1", "w2", "Draft", None),
            agent("c1", "w3", "Draft", None),
            agent("d1", "w4", "Secret errand", None),
        ] {
            fleet.hosts[0].update(|dir| dir.apply_push(&push));
        }
        fleet.hosts[0].update(|dir| dir.agents_hydrated = true);
        fleet
    }

    fn ids(fleet: &Fleet) -> (Vec<String>, Vec<String>, Vec<String>) {
        let dir = &fleet.hosts[0].directory;
        let mut agents: Vec<String> = dir.agents.keys().cloned().collect();
        agents.sort();
        (
            agents,
            dir.workspaces.keys().cloned().collect(),
            dir.projects.keys().cloned().collect(),
        )
    }

    fn words() -> Option<Arc<dyn Filter>> {
        Some(Arc::new(Words("secret")))
    }

    #[test]
    fn a_hidden_name_takes_what_is_in_it_and_what_it_started() {
        let mut fleet = fleet();
        let before = ids(&fleet);
        fleet.set_filter(words(), None);
        let (agents, workspaces, projects) = ids(&fleet);
        assert_eq!(agents, ["a1"]);
        assert_eq!(workspaces, ["w1"], "w4 had only a hidden agent in it");
        assert_eq!(projects, ["site"]);
        assert_eq!(fleet.hosts[0].whole().agents.len(), 7, "none is lost");
        assert!(fleet.shows_agent("a1") && !fleet.shows_agent("a4"));
        assert!(fleet.shows_agent("fix the footer") && !fleet.shows_agent("secret errand"));
        assert!(!fleet.shows_agent("never heard of"));

        fleet.set_filter(None, None);
        assert_eq!(ids(&fleet), before);
        assert!(fleet.shows_agent("never heard of"));
    }

    #[test]
    fn pushes_are_filtered_as_they_come() {
        let mut fleet = fleet();
        fleet.set_filter(words(), None);
        let host = &mut fleet.hosts[0];
        assert!(host.take_hid(), "by coming on");
        host.directory.journal.clear();

        let mut busy = agent("a1", "w1", "Fix the footer", None);
        busy["payload"]["agent"]["status"] = json!("idle");
        host.update(|dir| dir.apply_push(&busy));
        assert_eq!(host.directory.agents["a1"].status, "idle");
        assert_eq!(
            host.directory.journal,
            [DirChange::AgentUpdated("a1".into())]
        );

        // Nothing a view derives from may say a hidden agent did anything.
        host.directory.journal.clear();
        host.update(|dir| dir.apply_push(&agent("a2", "w1", "Secret errand, again", None)));
        assert!(host.directory.journal.is_empty());

        // Renamed into and out of hiding.
        assert!(!host.take_hid());
        host.update(|dir| dir.apply_push(&agent("a1", "w1", "Secret footer", None)));
        assert!(host.take_hid() && !host.take_hid(), "told once");
        assert!(host.directory.agents.is_empty());
        assert!(host.directory.workspaces.is_empty());
        host.update(|dir| dir.apply_push(&agent("a2", "w1", "Errand", None)));
        let mut shown: Vec<&str> = host.directory.agents.keys().map(String::as_str).collect();
        shown.sort();
        assert_eq!(shown, ["a2", "a3", "a4"]);
    }

    /// A child can be listed before the parent that hides it, and a
    /// workspace before the agents that do.
    #[test]
    fn half_a_list_is_not_shown() {
        let mut fleet = Fleet::new([HostConfig {
            name: "box".into(),
            ..Default::default()
        }]);
        fleet.set_filter(words(), None);
        let host = &mut fleet.hosts[0];
        host.update(|dir| dir.hydrated = true);
        assert!(!host.directory.hydrated);
        host.update(|dir| dir.apply_push(&workspace("w1", "site", "main")));
        host.update(|dir| dir.apply_push(&agent("a3", "w1", "Look it up", Some("a2"))));
        assert!(host.directory.agents.is_empty() && host.directory.workspaces.is_empty());
        host.update(|dir| dir.apply_push(&agent("a2", "w1", "Secret errand", None)));
        host.update(|dir| dir.apply_push(&agent("a1", "w1", "Fix the footer", None)));
        host.update(|dir| dir.agents_hydrated = true);
        assert!(host.directory.agents.keys().eq(["a1"]));

        // Reading it all again, what was shown stays until that is done.
        host.update(|dir| dir.agents_hydrated = false);
        host.update(|dir| dir.agents.clear());
        assert!(host.directory.agents.keys().eq(["a1"]));
        host.update(|dir| dir.agents_hydrated = true);
        assert!(host.directory.agents.is_empty());
        assert!(!host.take_hid(), "it is gone, not hidden");
    }

    #[test]
    fn an_agent_that_cannot_be_told_stays_off() {
        let mut fleet = fleet();
        // Its parent is no longer there to say.
        fleet.hosts[0].update(|dir| dir.apply_push(&agent("a5", "w1", "Tidy", Some("gone"))));
        // Its label is one this catalog has not heard of.
        let mut labelled = agent("a6", "w1", "Sweep", None);
        labelled["payload"]["agent"]["labels"] =
            json!({labels::KEY: labels::encode(&[LabelId::new("new")])});
        fleet.hosts[0].update(|dir| dir.apply_push(&labelled));
        // The same id is hidden on another host.
        let mut twin = fleet.hosts[0].clone();
        twin.config = HostConfig {
            id: HostId::new("twin"),
            name: "twin".into(),
            ..Default::default()
        };
        twin.update(|dir| dir.apply_push(&agent("a1", "w1", "Secret footer", None)));
        fleet.hosts[0].update(|dir| dir.apply_push(&agent("a7", "w9", "Early", None)));
        fleet.set_filter(words(), Some(&Catalog::default()));
        assert!(!fleet.shows_agent("a5") && !fleet.shows_agent("a6"));
        assert!(!fleet.shows_agent("a7"), "its workspace is not listed yet");
        assert!(fleet.shows_agent("a1"));
        fleet.hosts.push(twin);
        fleet.set_filter(words(), Some(&Catalog::default()));
        assert!(!fleet.shows_agent("a1"), "which of the two is not said");
    }

    #[test]
    fn a_workspace_label_is_hidden_by_the_name_it_has_now() {
        let mut fleet = fleet();
        let mut renamed = workspace("w1", "site", "main");
        renamed["payload"]["workspace"]["labels"] = json!(["General"]);
        fleet.hosts[0].update(|dir| dir.apply_push(&renamed));
        let catalog: Catalog = serde_json::from_value(json!({
            "labels": [{"id": "l1", "name": "Secret", "color": "red", "order": 0}],
            "aliases": {"general": "l1"}}))
        .unwrap();
        fleet.set_filter(words(), Some(&catalog));
        assert!(fleet.hosts[0].directory.workspaces.is_empty());
    }

    #[test]
    fn calls_that_may_name_hidden_agents_are_left_out() {
        use crate::display::filtered_in_stream;
        use crate::timeline::{ItemKind, ToolCall};
        let call = |name: &str, input: Value| {
            ItemKind::Tool(Box::new(ToolCall {
                identity: String::new(),
                call_id: String::new(),
                name: name.into(),
                status: "completed".into(),
                error: None,
                detail: json!({"type": "unknown", "input": input, "output": null}),
                metadata: Default::default(),
                agent_message: None,
            }))
        };
        let list = call("mcp__paseo__list_agents", json!({}));
        let create = call(
            "mcp__paseo__create_agent",
            json!({"title": "Secret errand"}),
        );
        let to_shown = call(
            "mcp__paseo__send_agent_prompt",
            json!({"agentId": "a1", "prompt": "x"}),
        );
        let to_hidden = call(
            "mcp__paseo__send_agent_prompt",
            json!({"agentId": "a2", "prompt": "x"}),
        );
        let shell = call("Bash", json!({}));
        let mut fleet = fleet();
        for kind in [&list, &create, &to_shown, &to_hidden, &shell] {
            assert!(!filtered_in_stream(&fleet, kind));
        }
        fleet.set_filter(words(), None);
        let out: Vec<bool> = [&list, &create, &to_shown, &to_hidden, &shell]
            .map(|kind| filtered_in_stream(&fleet, kind))
            .into();
        assert_eq!(out, [true, true, false, true, false]);
    }

    #[test]
    fn a_hidden_label_hides_its_agents_and_itself() {
        let mut fleet = fleet();
        let catalog: Catalog = serde_json::from_value(json!({"labels": [
            {"id": "l1", "name": "Secret", "color": "red", "order": 0},
            {"id": "l2", "name": "Site", "color": "blue", "order": 1}]}))
        .unwrap();
        let mut labelled = agent("a1", "w1", "Fix the footer", None);
        labelled["payload"]["agent"]["labels"] =
            json!({labels::KEY: labels::encode(&[LabelId::new("l1")])});
        fleet.hosts[0].update(|dir| dir.apply_push(&labelled));
        fleet.set_filter(words(), Some(&catalog));
        assert!(!fleet.shows_agent("a1"));
        assert!(fleet.hosts[0].take_hid(), "by a label's new name too");
        let shown = shown_labels(catalog, &Words("secret"));
        assert_eq!(shown.labels.len(), 1);
        assert_eq!(shown.labels[0].name, "Site");
    }

    #[test]
    fn a_copy_leaves_the_fleet_as_it_was() {
        let fleet = fleet();
        let by = words().unwrap();
        let shown = fleet.shown_by(&by, None, |_| false);
        assert_eq!(shown.hosts.len(), 1, "the quiet host is left out");
        assert_eq!(shown.agents().count(), 1);
        assert_eq!(fleet.hosts.len(), 2);
        assert_eq!(fleet.agents().count(), 7);
        // While the host lists them again.
        assert_eq!(fleet.shown_by(&by, None, |_| true).agents().count(), 0);
        let again = fleet.shown_by(&by, Some(&shown), |_| true);
        assert_eq!(again.agents().count(), 1);
        let hosts = fleet.hosts.iter().map(|h| h.config.clone()).collect();
        assert_eq!(shown_hosts(hosts, Some(&Words("secret"))).len(), 1);
    }

    /// What is hidden is still stopped by archiving its workspace or removing
    /// its project, so the person is still told.
    #[test]
    fn what_would_stop_a_hidden_agent_still_counts_it() {
        use crate::project_remove::{self, Check};
        use crate::workspace_archive::ArchivePlan;
        let mut fleet = fleet();
        fleet.set_filter(words(), None);
        let host = &mut fleet.hosts[0];
        host.connection = crate::Connection::Online;
        host.update(|dir| {
            dir.hydrated = true;
            dir.agents_hydrated = true;
        });
        let id = host.id().clone();
        let plan = ArchivePlan::build(&fleet, &id, "w1", Some("a1")).unwrap();
        let titles: Vec<&str> = plan.agents.iter().map(|a| a.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Fix the footer",
                "A hidden agent",
                "A hidden agent",
                "A hidden agent"
            ]
        );
        assert!(plan.agents.iter().all(|agent| agent.activity.is_some()));
        let Some(Check::Busy { working, .. }) =
            project_remove::check(fleet.host(&id).unwrap(), "site")
        else {
            panic!("agents are working");
        };
        // b1, in the project's hidden workspace, too.
        assert_eq!(working.len(), 5);
        assert_eq!(
            working
                .iter()
                .filter(|who| *who == "A hidden agent")
                .count(),
            4
        );
    }

    #[test]
    fn history_hides_agents_the_host_no_longer_lists() {
        let mut fleet = fleet();
        fleet.set_filter(words(), None);
        let host = fleet.host(&HostId::new("box")).unwrap();
        let archived = |title: &str, parent: Option<&str>| {
            Agent::from_value(json!({"id": "old", "title": title, "status": "closed",
                "parentAgentId": parent, "cwd": "/src"}))
            .unwrap()
        };
        assert!(host.shows(&archived("Old footer", None), &["main", "site"]));
        assert!(host.shows(&archived("Old footer", Some("a1")), &["main"]));
        assert!(!host.shows(&archived("Old secret", None), &["main"]));
        assert!(!host.shows(&archived("Old footer", None), &["main", "secret"]));
        assert!(!host.shows(&archived("Old footer", Some("a2")), &["main"]));
        assert!(!host.shows(&archived("Old footer", Some("gone")), &["main"]));
    }
}
