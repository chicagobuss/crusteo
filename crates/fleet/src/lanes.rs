//! Lanes: every agent as a card in a workstream column.
//!
//! Grouping, column order and collapse live here so the view can stay a
//! projection. Column keys are stable across rebuilds.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use paseo_client::proto::{Agent, Bucket, Workspace};

use crate::directory::{DirChange, label_key};
use crate::sidebar::{
    Filters, Grouping, SidebarRow, SidebarView, most_urgent, natural, status_order,
};
use crate::tiers::Path;
use crate::{Fleet, Host, HostId};

/// How a column decides which agents it owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaneGrouping {
    /// The agent's tiers ([`crate::tiers`]): one lane per distinct path, and
    /// Unplaced for none. A background workspace's agents are in the
    /// Background column instead.
    #[default]
    Label,
    /// The project, merged across hosts by project key (same rule as the sidebar).
    Project,
    /// The host the agent runs on.
    Host,
    /// The agent's workspace.
    Workspace,
}

impl LaneGrouping {
    pub fn as_str(self) -> &'static str {
        match self {
            LaneGrouping::Label => "label",
            LaneGrouping::Project => "project",
            LaneGrouping::Host => "host",
            LaneGrouping::Workspace => "workspace",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "project" => LaneGrouping::Project,
            "host" => LaneGrouping::Host,
            "workspace" => LaneGrouping::Workspace,
            _ => LaneGrouping::Label,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LaneGrouping::Label => "Label",
            LaneGrouping::Project => "Project",
            LaneGrouping::Host => "Host",
            LaneGrouping::Workspace => "Workspace",
        }
    }
}

/// Column order and collapse remembered by the client.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaneState {
    /// Keys the user has arranged, front to back. Columns not listed sort
    /// after these.
    pub order: Vec<String>,
    pub collapsed: BTreeSet<String>,
    /// Leaves out background workspaces and their agents.
    pub hide_background: bool,
}

/// A workspace the column's draft can create an agent in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneWorkspace {
    pub host: HostId,
    pub workspace_id: String,
    pub name: String,
    /// A background workspace, shown because the board shows them.
    pub background: bool,
}

/// One agent card. The same agent can appear in more than one lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneCard {
    pub host: HostId,
    pub agent_id: String,
    pub workspace_id: Option<String>,
    pub workspace_name: String,
    pub title: String,
    pub provider: String,
    pub model: Option<String>,
    /// When the agent last did something ([`Agent::activity_at`]): not its
    /// `updatedAt`, which a label written to move it moves too.
    pub updated_at: Option<String>,
    pub bucket: Bucket,
    pub attention_reason: Option<String>,
    /// The agent that started this one, for a subagent.
    pub parent: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaneKind {
    /// One tier path's agents.
    Label,
    /// Agents with no tier.
    Unplaced,
    /// Paseo's background workspaces, whatever their agents' tiers.
    Background,
    #[default]
    Other,
}

/// One workstream column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    pub key: String,
    pub kind: LaneKind,
    pub title: String,
    /// Label colour name (`red`, `violet`, …): a tier lane's first tier's.
    pub color: Option<String>,
    /// A tier lane's path, t1 first; empty for every other lane.
    pub path: Path,
    pub hosts: Vec<HostId>,
    pub cards: Vec<LaneCard>,
    pub workspaces: Vec<LaneWorkspace>,
    pub collapsed: bool,
}

impl Lane {
    pub fn bucket_counts(&self) -> [(Bucket, usize); 6] {
        Bucket::GROUP_ORDER.map(|bucket| {
            (
                bucket,
                self.cards
                    .iter()
                    .filter(|card| card.bucket == bucket)
                    .count(),
            )
        })
    }
}

/// Agents with no tier land here, and the column sorts last unless the
/// user has placed it. (The key is the one Unlabelled had, so a saved
/// position carries over.)
pub const UNPLACED: &str = "\u{0}unlabelled";

/// Background workspaces and their agents land here, and only here, when
/// grouping by label: like Unplaced, it sorts last unless placed, just
/// after Unplaced. Label filters use the same key to choose them.
pub const BACKGROUND: &str = "\u{0}background";

/// An agent label as a filter key: `key=value`, a tier's value matched as
/// lanes match it.
fn agent_filter_key(key: &str, value: &str) -> String {
    match crate::tiers::tier_of(key) {
        Some(_) => format!("{key}={}", label_key(value)),
        None => format!("{key}={value}"),
    }
}

/// A workspace label as a filter key, apart from any agent label.
pub fn workspace_filter_key(name: &str) -> String {
    format!("\u{0}workspace:{}", label_key(name))
}

/// Every label a filter can choose, by filter key ([`filter_keys`]), with
/// its name: each label a live agent shows (a tier as `t1: home`, any
/// other as `key=value`), then every workspace label a host defines or a
/// workspace has (`Ops (workspace)`), each set sorted by name.
pub fn filter_choices(fleet: &Fleet) -> Vec<(String, String)> {
    let mut agent: BTreeMap<String, String> = BTreeMap::new();
    let mut workspace: BTreeMap<String, String> = BTreeMap::new();
    for host in &fleet.hosts {
        for found in host.directory.agents.values() {
            if found.archived_at.is_some() {
                continue;
            }
            for (key, value) in crate::tiers::shown(&found.labels) {
                let name = match crate::tiers::tier_of(&key) {
                    Some(tier) => format!("t{tier}: {}", label_key(&value)),
                    None => format!("{key}={value}"),
                };
                agent.entry(agent_filter_key(&key, &value)).or_insert(name);
            }
        }
        let defined = host.directory.labels.iter().map(|def| &def.name);
        let used = host.directory.workspaces.values().flat_map(|w| &w.labels);
        for name in defined
            .chain(used)
            .filter(|name| !label_key(name).is_empty())
        {
            (workspace.entry(workspace_filter_key(name)))
                .or_insert_with(|| format!("{} (workspace)", name.trim()));
        }
    }
    let by_name = |set: BTreeMap<String, String>| {
        let mut set: Vec<(String, String)> = set.into_iter().collect();
        set.sort_by(|(_, a), (_, b)| natural(a, b));
        set
    };
    let mut choices = by_name(agent);
    choices.extend(by_name(workspace));
    choices
}

/// What a label filter matches a card by, or, with no agent, a workspace's
/// box:
/// - each label the agent shows ([`crate::tiers::shown`]) as `key=value`,
///   its tiers among them, and [`UNPLACED`] when it has no tier;
/// - its workspace's labels, by [`workspace_filter_key`];
/// - a box, the labels of the workspace's agents on the board, or
///   [`UNPLACED`] with none, as the lanes place it;
/// - in a background workspace, only [`BACKGROUND`], as the Background
///   lane holds it alone.
pub fn filter_keys(
    fleet: &Fleet,
    host: &HostId,
    workspace: Option<&str>,
    agent: Option<&str>,
) -> Vec<String> {
    let found = workspace.and_then(|id| fleet.workspace(host, id));
    if found.is_some_and(|w| w.background) {
        return vec![BACKGROUND.to_string()];
    }
    let directory = fleet.host(host).map(|h| &h.directory);
    let agents: Vec<&Agent> = match agent {
        Some(agent) => (directory.and_then(|d| d.agents.get(agent)))
            .into_iter()
            .collect(),
        None => (directory.into_iter())
            .flat_map(|d| d.agents.values())
            .filter(|a| a.archived_at.is_none() && a.workspace_id.as_deref() == workspace)
            .collect(),
    };
    let mut keys: Vec<String> = Vec::new();
    let mut push = |key: String| {
        if !keys.contains(&key) {
            keys.push(key);
        }
    };
    for agent in &agents {
        if crate::tiers::path(&agent.labels).is_empty() {
            push(UNPLACED.to_string());
        }
        for (key, value) in crate::tiers::shown(&agent.labels) {
            push(agent_filter_key(&key, &value));
        }
    }
    if agents.is_empty() {
        push(UNPLACED.to_string());
    }
    for name in found.iter().flat_map(|w| &w.labels) {
        push(workspace_filter_key(name));
    }
    keys
}

/// The lane a workspace's card names outside Lanes, so a card says where
/// its work is filed without listing every lane its agents are in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardLane {
    pub kind: LaneKind,
    pub key: String,
    pub title: String,
    /// As [`Lane::color`].
    pub color: Option<String>,
    /// How many other lanes its agents are in.
    pub others: usize,
}

/// A workspace's card outside Lanes: its lane (see [`CardIndex`]) and what
/// a t1 filter matches it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub lane: CardLane,
    /// Each of its agents' t1, as [`label_key`] makes it, or [`UNPLACED`]
    /// for an agent without one and for a workspace without agents; only
    /// [`BACKGROUND`] for a background workspace, as in [`filter_keys`].
    pub t1: BTreeSet<String>,
    /// Its agents' latest [`Agent::activity_at`] and earliest `createdAt`:
    /// a workspace is sent with neither.
    pub activity_at: Option<String>,
    pub created_at: Option<String>,
}

impl Card {
    fn new(lane: CardLane, t1: BTreeSet<String>, agents: &[&Agent]) -> Self {
        let activity = agents.iter().filter_map(|agent| agent.activity_at());
        let created = agents
            .iter()
            .filter_map(|agent| agent.created_at.as_deref());
        Self {
            lane,
            t1,
            activity_at: activity.max().map(str::to_string),
            created_at: created.min().map(str::to_string),
        }
    }
}

/// Every workspace's card, and the t1s a filter can offer, from one pass
/// over each host's agents: a board draws every card each frame.
#[derive(Debug, Default)]
pub struct CardIndex {
    cards: HashMap<(HostId, String), Card>,
    /// (filter key, name), in lane order: only t1s some foreground
    /// workspace's agent has, so each one picked matches a card.
    pub t1_choices: Vec<(String, String)>,
}

impl CardIndex {
    pub fn build(fleet: &Fleet) -> Self {
        let mut cards = HashMap::new();
        let mut t1s: BTreeSet<String> = BTreeSet::new();
        for host in &fleet.hosts {
            let mut agents: HashMap<&str, Vec<&Agent>> = HashMap::new();
            for agent in live_agents(host, false) {
                if let Some(workspace) = agent.workspace_id.as_deref() {
                    agents.entry(workspace).or_default().push(agent);
                }
            }
            for (id, workspace) in &host.directory.workspaces {
                let mine = agents.remove(id.as_str()).unwrap_or_default();
                let card = if workspace.background {
                    Card::new(
                        Slot::background().card_lane(0),
                        BTreeSet::from([BACKGROUND.to_string()]),
                        &mine,
                    )
                } else {
                    t1s.extend(mine.iter().filter_map(|agent| t1_of(agent)));
                    card_of(fleet, workspace, &mine)
                };
                cards.insert((host.id().clone(), id.clone()), card);
            }
        }
        let mut t1s: Vec<String> = t1s.into_iter().collect();
        t1s.sort_by(|a, b| crate::tiers::path_order(fleet, &[Some(a.clone())], &[Some(b.clone())]));
        Self {
            cards,
            t1_choices: t1s.into_iter().map(|v| (v.clone(), v)).collect(),
        }
    }

    pub fn card(&self, host: &HostId, workspace: &str) -> Option<&Card> {
        self.cards.get(&(host.clone(), workspace.to_string()))
    }
}

/// A foreground workspace's card: the lane of its agent that most needs
/// the user, in Lanes' card order, and Unplaced with no agents, as Lanes
/// boxes those.
fn card_of(fleet: &Fleet, workspace: &Workspace, agents: &[&Agent]) -> Card {
    let mut t1: BTreeSet<String> = (agents.iter())
        .map(|agent| t1_of(agent).unwrap_or_else(|| UNPLACED.to_string()))
        .collect();
    if t1.is_empty() {
        t1.insert(UNPLACED.to_string());
    }
    let first = (agents.iter()).min_by(|a, b| {
        (urgency(a.bucket()).cmp(&urgency(b.bucket())))
            .then(b.activity_at().cmp(&a.activity_at()))
            .then(a.id.cmp(&b.id))
    });
    let Some(first) = first else {
        return Card::new(Slot::unplaced().card_lane(0), t1, agents);
    };
    let found = Some(workspace);
    let lane = agent_slot(fleet, found, first);
    let others = (agents.iter())
        .map(|agent| agent_slot(fleet, found, agent).key)
        .filter(|key| *key != lane.key)
        .collect::<BTreeSet<_>>()
        .len();
    Card::new(lane.card_lane(others), t1, agents)
}

fn t1_of(agent: &Agent) -> Option<String> {
    crate::tiers::path(&agent.labels)
        .into_iter()
        .next()
        .flatten()
}

pub struct LaneView;

impl LaneView {
    pub fn build(fleet: &Fleet, grouping: LaneGrouping, state: &LaneState) -> Vec<Lane> {
        let mut cols: BTreeMap<String, Acc> = BTreeMap::new();
        let hide = state.hide_background;
        match grouping {
            LaneGrouping::Label => collect_tiers(fleet, &mut cols, hide),
            LaneGrouping::Project => collect_projects(fleet, &mut cols, hide),
            LaneGrouping::Host => collect_hosts(fleet, &mut cols, hide),
            LaneGrouping::Workspace => collect_workspaces(fleet, &mut cols, hide),
        }
        let mut lanes: Vec<Lane> = cols
            .into_iter()
            .map(|(key, acc)| acc.finish(key, state))
            .collect();
        sort_lanes(fleet, &mut lanes, state, grouping);
        lanes
    }
}

/// A row of the Board split by lane: one lane, as Lanes groups and orders
/// them, with a card for each workspace in it.
#[derive(Debug, Clone, PartialEq)]
pub struct BoardRow {
    pub key: String,
    pub kind: LaneKind,
    pub title: String,
    /// As [`Lane::color`].
    pub color: Option<String>,
    /// Every bucket of [`Bucket::GROUP_ORDER`], in that order, with its
    /// cards. A card's `bucket` is the lane's own: that of the workspace's
    /// agents in this lane alone, so a workspace split across lanes can sit
    /// under a different status in each row.
    pub columns: Vec<(Bucket, Vec<SidebarRow>)>,
}

impl BoardRow {
    pub fn is_empty(&self) -> bool {
        self.columns.iter().all(|(_, cards)| cards.is_empty())
    }
}

pub struct BoardRows;

impl BoardRows {
    /// Rows without a card are left out. Built whole each call, from
    /// [`LaneView::build`] and [`SidebarView::build`].
    pub fn build(fleet: &Fleet, grouping: LaneGrouping, state: &LaneState) -> Vec<BoardRow> {
        let lanes = LaneView::build(fleet, grouping, state);
        let filters = Filters {
            hide_background: state.hide_background,
            ..Filters::default()
        };
        let view = SidebarView::build(fleet, Grouping::Project, &filters);
        let rows: HashMap<(&HostId, &str), &SidebarRow> = (view.pinned.iter())
            .chain(view.projects.iter().flat_map(|project| &project.rows))
            .map(|row| ((&row.host, row.workspace_id.as_str()), row))
            .collect();
        let mut lanes_of: HashMap<(&HostId, &str), usize> = HashMap::new();
        for workspace in lanes.iter().flat_map(|lane| &lane.workspaces) {
            *(lanes_of.entry((&workspace.host, workspace.workspace_id.as_str()))).or_default() += 1;
        }
        let mut out = Vec::new();
        for lane in &lanes {
            let mut agents: HashMap<(&HostId, &str), Vec<Bucket>> = HashMap::new();
            for card in &lane.cards {
                if let Some(workspace) = card.workspace_id.as_deref() {
                    (agents.entry((&card.host, workspace)).or_default()).push(card.bucket);
                }
            }
            let mut columns: Vec<(Bucket, Vec<SidebarRow>)> =
                Vec::from(Bucket::GROUP_ORDER.map(|bucket| (bucket, Vec::new())));
            for workspace in &lane.workspaces {
                let key = (&workspace.host, workspace.workspace_id.as_str());
                let Some(row) = rows.get(&key) else {
                    continue;
                };
                let mut card = (*row).clone();
                // A workspace in this lane only keeps the status it has
                // everywhere else, which the daemon reports and the
                // sidebar corrects; only a split one needs its own.
                if lanes_of.get(&key).is_some_and(|count| *count > 1) {
                    card.bucket = most_urgent(agents.get(&key).into_iter().flatten().copied());
                }
                if let Some((_, cards)) = columns.iter_mut().find(|(b, _)| *b == card.bucket) {
                    cards.push(card);
                }
            }
            for (_, cards) in &mut columns {
                cards.sort_by(status_order);
            }
            let row = BoardRow {
                key: lane.key.clone(),
                kind: lane.kind,
                title: lane.title.clone(),
                color: lane.color.clone(),
                columns,
            };
            if !row.is_empty() {
                out.push(row);
            }
        }
        out
    }
}

/// How the Board orders the cards in each column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardSort {
    #[default]
    NewestInColumn,
    LongestInColumn,
    Activity,
    NewestWorkspace,
    Name,
}

impl BoardSort {
    pub const ALL: [BoardSort; 5] = [
        BoardSort::NewestInColumn,
        BoardSort::LongestInColumn,
        BoardSort::Activity,
        BoardSort::NewestWorkspace,
        BoardSort::Name,
    ];

    pub fn label(self) -> &'static str {
        match self {
            BoardSort::NewestInColumn => "Newest in column",
            BoardSort::LongestInColumn => "Longest in column",
            BoardSort::Activity => "Last activity",
            BoardSort::NewestWorkspace => "Newest workspace",
            BoardSort::Name => "Name A–Z",
        }
    }

    /// The time a card shows, so its place in the column can be read off
    /// it: the one this order goes by, or when it entered the column.
    pub fn time<'a>(self, row: &'a SidebarRow, index: &'a CardIndex) -> Option<&'a str> {
        let card = || index.card(&row.host, &row.workspace_id);
        match self {
            BoardSort::Activity => card().and_then(|card| card.activity_at.as_deref()),
            BoardSort::NewestWorkspace => card().and_then(|card| card.created_at.as_deref()),
            _ => row.status_entered_at.as_deref(),
        }
    }

    /// Orders one column's cards. Ties, and the default, go as the sidebar
    /// orders a status group; a card without the time goes last.
    pub fn sort(self, cards: &mut [SidebarRow], index: &CardIndex) {
        cards.sort_by(|a, b| {
            let (at, bt) = (self.time(a, index), self.time(b, index));
            let first = match self {
                BoardSort::NewestInColumn => std::cmp::Ordering::Equal,
                BoardSort::LongestInColumn => (at.is_none(), at).cmp(&(bt.is_none(), bt)),
                BoardSort::Activity | BoardSort::NewestWorkspace => bt.cmp(&at),
                BoardSort::Name => natural(&a.title, &b.title),
            };
            first.then_with(|| status_order(a, b))
        });
    }
}

struct Acc {
    kind: LaneKind,
    title: String,
    color: Option<String>,
    path: Path,
    hosts: Vec<HostId>,
    cards: Vec<LaneCard>,
    workspaces: Vec<LaneWorkspace>,
    seen_workspaces: BTreeSet<(HostId, String)>,
}

impl Acc {
    fn new(title: String, color: Option<String>, kind: LaneKind, path: Path) -> Self {
        Self {
            kind,
            title,
            color,
            path,
            hosts: Vec::new(),
            cards: Vec::new(),
            workspaces: Vec::new(),
            seen_workspaces: BTreeSet::new(),
        }
    }

    fn host(&mut self, id: &HostId) {
        if !self.hosts.contains(id) {
            self.hosts.push(id.clone());
        }
    }

    fn workspace(&mut self, host: &HostId, workspace: &Workspace) {
        self.host(host);
        if !self
            .seen_workspaces
            .insert((host.clone(), workspace.id.clone()))
        {
            return;
        }
        self.workspaces.push(lane_workspace(host, workspace));
    }

    /// Contract: every collector adds each (host, agent.id) at most once
    /// per column. Labels deduplicate slots; other collectors iterate each
    /// host's unique live agents once.
    fn card(&mut self, host: &HostId, agent: &Agent, workspace_name: String) {
        self.host(host);
        self.cards.push(lane_card(host, agent, workspace_name));
    }

    fn finish(mut self, key: String, state: &LaneState) -> Lane {
        self.cards.sort_by(card_order);
        self.workspaces.sort_by(workspace_order);
        Lane {
            collapsed: crate::bands::hidden(&key, &state.collapsed),
            key,
            kind: self.kind,
            title: self.title,
            color: self.color,
            path: self.path,
            hosts: self.hosts,
            cards: self.cards,
            workspaces: self.workspaces,
        }
    }
}

fn lane_workspace(host: &HostId, workspace: &Workspace) -> LaneWorkspace {
    LaneWorkspace {
        host: host.clone(),
        workspace_id: workspace.id.clone(),
        name: workspace_name(Some(workspace)),
        background: workspace.background,
    }
}

fn lane_card(host: &HostId, agent: &Agent, workspace_name: String) -> LaneCard {
    LaneCard {
        host: host.clone(),
        agent_id: agent.id.clone(),
        workspace_id: agent.workspace_id.clone(),
        workspace_name,
        title: agent.display_title(),
        provider: agent.provider_id().to_string(),
        model: agent.model_label().map(str::to_string),
        updated_at: agent.activity_at().map(str::to_string),
        bucket: agent.bucket(),
        attention_reason: agent.attention_reason.clone(),
        parent: agent.parent_agent_id.clone(),
    }
}

fn workspace_order(a: &LaneWorkspace, b: &LaneWorkspace) -> std::cmp::Ordering {
    natural(&a.name, &b.name)
        .then(a.host.cmp(&b.host))
        .then(a.workspace_id.cmp(&b.workspace_id))
}

/// Most urgent first, then most recently active. Total, so a lane's card
/// order never depends on the order cards were added.
fn card_order(a: &LaneCard, b: &LaneCard) -> std::cmp::Ordering {
    urgency(a.bucket)
        .cmp(&urgency(b.bucket))
        .then(b.updated_at.cmp(&a.updated_at))
        .then(a.host.cmp(&b.host))
        .then(a.agent_id.cmp(&b.agent_id))
}

fn column<'a>(
    cols: &'a mut BTreeMap<String, Acc>,
    key: &str,
    title: String,
    color: Option<String>,
) -> &'a mut Acc {
    cols.entry(key.to_string())
        .or_insert_with(|| Acc::new(title, color, LaneKind::Other, vec![]))
}

/// The column an agent or a workspace belongs to.
#[derive(Clone)]
struct Slot {
    kind: LaneKind,
    key: String,
    title: String,
    color: Option<String>,
    path: Path,
}
impl Slot {
    fn unplaced() -> Self {
        Self {
            kind: LaneKind::Unplaced,
            key: UNPLACED.into(),
            title: "unplaced".into(),
            color: None,
            path: Path::new(),
        }
    }
    fn background() -> Self {
        Self {
            kind: LaneKind::Background,
            key: BACKGROUND.into(),
            title: "Background".into(),
            color: None,
            path: Path::new(),
        }
    }
    /// The lane of `path`, in its colour ([`crate::tiers::lane_color`]);
    /// Unplaced for none.
    fn tier(fleet: &Fleet, path: Path) -> Self {
        if path.is_empty() {
            return Self::unplaced();
        }
        Self {
            kind: LaneKind::Label,
            key: crate::tiers::lane_key(&path),
            title: crate::tiers::title(&path),
            color: crate::tiers::lane_color(fleet, &path),
            path,
        }
    }
    fn card_lane(self, others: usize) -> CardLane {
        CardLane {
            kind: self.kind,
            key: self.key,
            title: self.title,
            color: self.color,
            others,
        }
    }
    fn column<'a>(&self, cols: &'a mut BTreeMap<String, Acc>) -> &'a mut Acc {
        column_lazy(cols, &self.key, || {
            Acc::new(
                self.title.clone(),
                self.color.clone(),
                self.kind,
                self.path.clone(),
            )
        })
    }
}

/// Each agent goes in the lane of its tiers; a workspace in every lane one
/// of its agents is in, or, with none on the board, in Unplaced.
fn collect_tiers(fleet: &Fleet, cols: &mut BTreeMap<String, Acc>, hide: bool) {
    for host in &fleet.hosts {
        let mut by_workspace: HashMap<&str, Vec<&Agent>> = HashMap::new();
        for agent in live_agents(host, hide) {
            let workspace = agent
                .workspace_id
                .as_ref()
                .and_then(|id| host.directory.workspaces.get(id));
            let name = workspace_name(workspace);
            agent_slot(fleet, workspace, agent)
                .column(cols)
                .card(host.id(), agent, name);
            if let Some(workspace) = workspace {
                by_workspace
                    .entry(workspace.id.as_str())
                    .or_default()
                    .push(agent);
            }
        }
        for workspace in shown_workspaces(host, hide) {
            let agents = (by_workspace.get(workspace.id.as_str())).map_or(&[][..], Vec::as_slice);
            for slot in workspace_slots(fleet, workspace, agents) {
                slot.column(cols).workspace(host.id(), workspace);
            }
        }
    }
}

/// An agent's lane: its tiers', or Unplaced; a background workspace's
/// agents only Background.
fn agent_slot(fleet: &Fleet, workspace: Option<&Workspace>, agent: &Agent) -> Slot {
    if workspace.is_some_and(|workspace| workspace.background) {
        return Slot::background();
    }
    Slot::tier(fleet, crate::tiers::path(&agent.labels))
}

/// A workspace's lanes: every lane of `agents` (its agents on the board),
/// sorted by key, or, with none, Unplaced.
fn workspace_slots(fleet: &Fleet, workspace: &Workspace, agents: &[&Agent]) -> Vec<Slot> {
    if workspace.background {
        return vec![Slot::background()];
    }
    if agents.is_empty() {
        return vec![Slot::unplaced()];
    }
    let mut slots: Vec<Slot> = (agents.iter())
        .map(|agent| agent_slot(fleet, Some(workspace), agent))
        .collect();
    slots.sort_by(|a, b| a.key.cmp(&b.key));
    slots.dedup_by(|a, b| a.key == b.key);
    slots
}

/// Like [`column`], without allocating when the column already exists.
fn column_lazy<'a>(
    cols: &'a mut BTreeMap<String, Acc>,
    key: &str,
    init: impl FnOnce() -> Acc,
) -> &'a mut Acc {
    if !cols.contains_key(key) {
        cols.insert(key.to_string(), init());
    }
    cols.get_mut(key).expect("just inserted")
}

fn collect_projects(fleet: &Fleet, cols: &mut BTreeMap<String, Acc>, hide: bool) {
    for host in &fleet.hosts {
        for workspace in shown_workspaces(host, hide) {
            let key = project_key(host, workspace);
            let title = project_title(host, workspace, &key);
            column(cols, &key, title, None).workspace(host.id(), workspace);
        }
        for agent in live_agents(host, hide) {
            let workspace = agent
                .workspace_id
                .as_ref()
                .and_then(|id| host.directory.workspaces.get(id));
            let (key, title) = match workspace {
                Some(workspace) => {
                    let key = project_key(host, workspace);
                    (key.clone(), project_title(host, workspace, &key))
                }
                None => ("\u{0}none".into(), "No project".into()),
            };
            let name = workspace_name(workspace);
            column(cols, &key, title, None).card(host.id(), agent, name);
        }
    }
}

fn collect_hosts(fleet: &Fleet, cols: &mut BTreeMap<String, Acc>, hide: bool) {
    for host in &fleet.hosts {
        // Keyed by id, titled by name: a renamed host keeps its column.
        let acc = column(cols, host.id().as_str(), host.name().to_string(), None);
        // The grouping host is known even before its directory has arrived.
        acc.host(host.id());
        for workspace in shown_workspaces(host, hide) {
            acc.workspace(host.id(), workspace);
        }
        for agent in live_agents(host, hide) {
            let workspace = agent
                .workspace_id
                .as_ref()
                .and_then(|id| host.directory.workspaces.get(id));
            acc.card(host.id(), agent, workspace_name(workspace));
        }
    }
}

fn collect_workspaces(fleet: &Fleet, cols: &mut BTreeMap<String, Acc>, hide: bool) {
    for host in &fleet.hosts {
        for workspace in shown_workspaces(host, hide) {
            let key = format!("{}\u{0}{}", host.id(), workspace.id);
            let title = workspace_name(Some(workspace));
            column(cols, &key, title, None).workspace(host.id(), workspace);
        }
        for agent in live_agents(host, hide) {
            let workspace = agent
                .workspace_id
                .as_ref()
                .and_then(|id| host.directory.workspaces.get(id));
            let name = workspace_name(workspace);
            match workspace {
                Some(workspace) => {
                    let key = format!("{}\u{0}{}", host.id(), workspace.id);
                    let title = workspace_name(Some(workspace));
                    column(cols, &key, title, None).card(host.id(), agent, name);
                }
                None => {
                    column(cols, "\u{0}noworkspace", "No workspace".into(), None).card(
                        host.id(),
                        agent,
                        name,
                    );
                }
            }
        }
    }
}

/// A host's workspaces on the board: all of them, or, with `hide`, all but
/// background ones.
fn shown_workspaces(host: &Host, hide: bool) -> impl Iterator<Item = &Workspace> {
    host.directory
        .workspaces
        .values()
        .filter(move |workspace| !(hide && workspace.background))
}

/// A host's agents on the board: not archived, and with `hide`, not in a
/// background workspace.
fn live_agents(host: &Host, hide: bool) -> impl Iterator<Item = &Agent> {
    host.directory
        .agents
        .values()
        .filter(move |agent| shown_agent(host, agent, hide))
}

fn shown_agent(host: &Host, agent: &Agent, hide: bool) -> bool {
    agent.archived_at.is_none() && !(hide && host.directory.in_background(agent))
}

/// Same fallback as the sidebar: project key, else `host\0projectId`.
fn project_key(host: &Host, workspace: &Workspace) -> String {
    let project = host.directory.projects.get(&workspace.project_id);
    project
        .and_then(|project| project.project_key.clone())
        .filter(|key| !key.is_empty())
        .or_else(|| {
            workspace
                .project_key()
                .map(str::to_string)
                .filter(|key| !key.is_empty())
        })
        .unwrap_or_else(|| format!("{}\u{0}{}", host.id(), workspace.project_id))
}

fn project_title(host: &Host, workspace: &Workspace, key: &str) -> String {
    if let Some(project) = host.directory.projects.get(&workspace.project_id) {
        let name = project.name();
        if !name.is_empty() {
            return name;
        }
    }
    if !workspace.project_display_name.is_empty() {
        return workspace.project_display_name.clone();
    }
    if let Some(name) = workspace
        .project_custom_name
        .as_deref()
        .filter(|name| !name.is_empty())
    {
        return name.to_string();
    }
    key.to_string()
}

/// What a workspace is called: the title the user gave it, else its name,
/// else its id.
pub(crate) fn workspace_name(workspace: Option<&Workspace>) -> String {
    match workspace {
        Some(workspace)
            if workspace
                .title
                .as_deref()
                .is_some_and(|title| !title.trim().is_empty()) =>
        {
            workspace.title.clone().unwrap_or_default()
        }
        Some(workspace) if !workspace.name.is_empty() => workspace.name.clone(),
        Some(workspace) => workspace.id.clone(),
        None => String::new(),
    }
}

fn urgency(bucket: Bucket) -> u8 {
    Bucket::GROUP_ORDER
        .iter()
        .position(|item| *item == bucket)
        .unwrap_or(4) as u8
}

/// Most urgent card, or past Done when the column has no cards.
fn column_urgency(lane: &Lane) -> u8 {
    lane.cards
        .iter()
        .map(|card| urgency(card.bucket))
        .min()
        .unwrap_or(u8::MAX)
}

fn sort_lanes<T: std::borrow::Borrow<Lane>>(
    fleet: &Fleet,
    lanes: &mut [T],
    state: &LaneState,
    grouping: LaneGrouping,
) {
    if grouping == LaneGrouping::Label {
        let ranks = crate::bands::ranks(&state.order, &[]);
        return lanes.sort_by(|a, b| tier_order(fleet, a.borrow(), b.borrow(), &ranks));
    }
    lanes.sort_by(|a, b| lane_order(a.borrow(), b.borrow(), state));
}

/// Grouping by label, the tier tree ([`crate::bands`]): each band's lanes
/// together, where the user put them. What the user has not placed goes
/// after what they have: at the top, tier lanes, then Unplaced, then
/// Background; tiers by their paths ([`crate::tiers::path_order`]), a lane
/// before the lanes under it. Total, because ties fall back to the key.
fn tier_order(
    fleet: &Fleet,
    a: &Lane,
    b: &Lane,
    ranks: &crate::bands::Ranks,
) -> std::cmp::Ordering {
    let path = |lane: &Lane| (lane.kind == LaneKind::Label).then(|| lane.path.clone());
    let (pa, pb) = (path(a), path(b));
    match crate::bands::tree_order((&a.key, pa.as_ref()), (&b.key, pb.as_ref()), ranks) {
        Ok(order) => order,
        Err(unranked) => {
            let first = if unranked.depth == 0 {
                trailing(a).cmp(&trailing(b))
            } else {
                // The lane itself before the lanes under it.
                unranked.b_lane.cmp(&unranked.a_lane)
            };
            first
                .then_with(|| crate::tiers::path_order(fleet, &a.path, &b.path))
                .then(a.key.cmp(&b.key))
        }
    }
}

/// Other groupings: the user's arrangement first, then most urgent first,
/// then by title. Total, because ties fall back to the unique key.
fn lane_order(a: &Lane, b: &Lane, state: &LaneState) -> std::cmp::Ordering {
    let ao = state.order.iter().position(|key| key == &a.key);
    let bo = state.order.iter().position(|key| key == &b.key);
    match (ao, bo) {
        (Some(i), Some(j)) => i.cmp(&j),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => column_urgency(a)
            .cmp(&column_urgency(b))
            .then(natural(&a.title, &b.title))
            .then(a.key.cmp(&b.key)),
    }
}

/// Grouping by label, where a lane the user has not placed goes: tier lanes
/// (0), then Unplaced (1), then Background (2).
fn trailing(lane: &Lane) -> u8 {
    match lane.kind {
        LaneKind::Unplaced => 1,
        LaneKind::Background => 2,
        _ => 0,
    }
}

/// Lanes kept current from directory changes rather than rebuilt from the
/// whole fleet. A change moves the cards and workspace entries it touched,
/// creates and drops lanes, and relists their hosts, just as a full build
/// would. Only what a patch cannot know falls back to a full
/// [`LaneView::build`]: snapshots and definition changes, and a lane whose
/// title came from whichever workspace a full build met first. Either way
/// `lanes` equals what a full build returns.
///
/// Lanes are reference counted: a patch replaces only the lanes it touched,
/// so a consumer holding an earlier snapshot can tell what changed by
/// pointer.
pub struct LaneModel {
    grouping: LaneGrouping,
    state: LaneState,
    lanes: Vec<Rc<Lane>>,
    /// Lane key to its position in `lanes`.
    index: HashMap<String, usize>,
    /// (host, agent id) to the sorted keys of the lanes its card is in.
    homes: HashMap<(HostId, String), Vec<String>>,
    rebuilds: u64,
}

impl LaneModel {
    pub fn build(fleet: &Fleet, grouping: LaneGrouping, state: &LaneState) -> Self {
        let lanes = LaneView::build(fleet, grouping, state)
            .into_iter()
            .map(Rc::new)
            .collect();
        let mut model = Self {
            grouping,
            state: state.clone(),
            lanes,
            index: HashMap::new(),
            homes: HashMap::new(),
            rebuilds: 0,
        };
        model.reindex();
        for lane in &model.lanes {
            for card in &lane.cards {
                model
                    .homes
                    .entry((card.host.clone(), card.agent_id.clone()))
                    .or_default()
                    .push(lane.key.clone());
            }
        }
        for keys in model.homes.values_mut() {
            keys.sort();
        }
        model
    }

    pub fn lanes(&self) -> &[Rc<Lane>] {
        &self.lanes
    }

    pub fn grouping(&self) -> LaneGrouping {
        self.grouping
    }

    pub fn state(&self) -> &LaneState {
        &self.state
    }

    /// How many times `apply` fell back to a full build.
    pub fn rebuilds(&self) -> u64 {
        self.rebuilds
    }

    /// Brings the lanes up to date with `changes`, each tagged with the host
    /// it happened on.
    pub fn apply<'a>(
        &mut self,
        fleet: &Fleet,
        changes: impl IntoIterator<Item = (&'a HostId, &'a DirChange)>,
    ) {
        if self.grouping == LaneGrouping::Label {
            return self.apply_tiers(fleet, changes);
        }
        let mut agents: Vec<(&HostId, String)> = Vec::new();
        let mut workspaces: Vec<(&HostId, &str)> = Vec::new();
        for (host, change) in changes {
            match change {
                DirChange::AgentAdded(id)
                | DirChange::AgentUpdated(id)
                | DirChange::AgentMoved(id)
                | DirChange::AgentRemoved(id) => agents.push((host, id.clone())),
                DirChange::Workspace(id) => workspaces.push((host, id)),
                DirChange::WorkspaceDetail(_) => {}
                DirChange::Bulk => return self.rebuild(fleet),
            }
        }
        workspaces.sort_unstable();
        workspaces.dedup();
        let mut touched = BTreeSet::new();
        // A workspace's agents follow it, so their cards are patched below
        // along with the agents that changed themselves.
        for &(host, id) in &workspaces {
            let Some(moved) = self.patch_workspace(fleet, host, id, &mut touched) else {
                return self.rebuild(fleet);
            };
            agents.extend(moved.into_iter().map(|agent| (host, agent)));
        }
        agents.sort_unstable();
        agents.dedup();
        for (host, id) in agents {
            self.patch(fleet, host, &id, &mut touched);
        }
        if touched.is_empty() {
            return;
        }
        self.settle(fleet, &touched);
        sort_lanes(fleet, &mut self.lanes, &self.state, self.grouping);
        self.reindex();
    }

    /// [`Self::apply`] grouped by label: agents move by their tiers, and a
    /// workspace follows its agents. A changed workspace re-places its
    /// agents (it may have gone to or from the background); every agent
    /// that moved re-places the workspaces it left and joined. Style
    /// changes come as [`DirChange::Bulk`].
    fn apply_tiers<'a>(
        &mut self,
        fleet: &Fleet,
        changes: impl IntoIterator<Item = (&'a HostId, &'a DirChange)>,
    ) {
        let mut agents: BTreeSet<(HostId, String)> = BTreeSet::new();
        let mut workspaces: BTreeSet<(HostId, String)> = BTreeSet::new();
        for (host, change) in changes {
            match change {
                DirChange::AgentAdded(id)
                | DirChange::AgentUpdated(id)
                | DirChange::AgentMoved(id)
                | DirChange::AgentRemoved(id) => {
                    agents.insert((host.clone(), id.clone()));
                }
                DirChange::Workspace(id) => {
                    workspaces.insert((host.clone(), id.clone()));
                }
                DirChange::WorkspaceDetail(_) => {}
                DirChange::Bulk => return self.rebuild(fleet),
            }
        }
        for (host_id, workspace) in &workspaces {
            if let Some(host) = fleet.host(host_id) {
                let inheritors = (host.directory.agents.values())
                    .filter(|agent| agent.workspace_id.as_deref() == Some(workspace.as_str()));
                agents.extend(inheritors.map(|agent| (host_id.clone(), agent.id.clone())));
            }
        }
        let hide = self.state.hide_background;
        let mut touched = BTreeSet::new();
        for (host_id, id) in &agents {
            workspaces.extend((self.card_workspaces(host_id, id)).map(|w| (host_id.clone(), w)));
            let host = fleet.host(host_id);
            let agent = host.and_then(|host| {
                (host.directory.agents.get(id)).filter(|agent| shown_agent(host, agent, hide))
            });
            let (slots, card) = match (host, agent) {
                (Some(host), Some(agent)) => {
                    let workspace = (agent.workspace_id.as_ref())
                        .and_then(|id| host.directory.workspaces.get(id));
                    if let Some(workspace) = workspace {
                        workspaces.insert((host_id.clone(), workspace.id.clone()));
                    }
                    let slot = agent_slot(fleet, workspace, agent);
                    let card = lane_card(host.id(), agent, workspace_name(workspace));
                    (vec![slot], Some(card))
                }
                _ => (Vec::new(), None),
            };
            self.place_card(host_id, id, slots, card, &mut touched);
        }
        for (host_id, workspace) in &workspaces {
            self.place_workspace(fleet, host_id, workspace, &mut touched);
        }
        if touched.is_empty() {
            return;
        }
        self.settle(fleet, &touched);
        sort_lanes(fleet, &mut self.lanes, &self.state, self.grouping);
        self.reindex();
    }

    /// The workspaces an agent's cards are in now, before it moves.
    fn card_workspaces(&self, host: &HostId, agent: &str) -> impl Iterator<Item = String> {
        let keys = self.homes.get(&(host.clone(), agent.to_string()));
        let mut found: BTreeSet<String> = BTreeSet::new();
        for key in keys.into_iter().flatten() {
            if let Some(&ix) = self.index.get(key) {
                let cards = self.lanes[ix].cards.iter();
                found.extend(
                    cards
                        .filter(|card| &card.host == host && card.agent_id == agent)
                        .filter_map(|card| card.workspace_id.clone()),
                );
            }
        }
        found.into_iter()
    }

    /// Moves a workspace's entry to the lanes its agents are in now
    /// ([`workspace_slots`]), or takes it out of every lane when it is gone
    /// or hidden.
    fn place_workspace(
        &mut self,
        fleet: &Fleet,
        host_id: &HostId,
        id: &str,
        touched: &mut BTreeSet<String>,
    ) {
        let hide = self.state.hide_background;
        let host = fleet.host(host_id);
        let workspace = (host.and_then(|host| host.directory.workspaces.get(id)))
            .filter(|workspace| !(hide && workspace.background));
        let slots = match (host, workspace) {
            (Some(host), Some(workspace)) => {
                let agents: Vec<&Agent> = (host.directory.agents.values())
                    .filter(|agent| agent.workspace_id.as_deref() == Some(id))
                    .filter(|agent| shown_agent(host, agent, hide))
                    .collect();
                workspace_slots(fleet, workspace, &agents)
            }
            _ => Vec::new(),
        };
        let entry = workspace.map(|workspace| lane_workspace(host_id, workspace));
        for ix in 0..self.lanes.len() {
            let lane = &self.lanes[ix];
            if !(lane.workspaces.iter()).any(|w| &w.host == host_id && w.workspace_id == id) {
                continue;
            }
            let stays = entry.as_ref().is_some_and(|entry| {
                slots.iter().any(|slot| slot.key == lane.key) && lane.workspaces.contains(entry)
            });
            if stays {
                continue;
            }
            let key = lane.key.clone();
            let lane = Rc::make_mut(&mut self.lanes[ix]);
            lane.workspaces
                .retain(|w| !(&w.host == host_id && w.workspace_id == id));
            touched.insert(key);
        }
        let Some(entry) = entry else {
            return;
        };
        for slot in &slots {
            let lane = self.lane_mut(slot);
            if lane.workspaces.contains(&entry) {
                continue;
            }
            let at = (lane.workspaces)
                .binary_search_by(|other| workspace_order(other, &entry))
                .unwrap_or_else(|at| at);
            lane.workspaces.insert(at, entry.clone());
            touched.insert(slot.key.clone());
        }
    }

    fn rebuild(&mut self, fleet: &Fleet) {
        let rebuilds = self.rebuilds + 1;
        *self = Self::build(fleet, self.grouping, &self.state);
        self.rebuilds = rebuilds;
    }

    fn reindex(&mut self) {
        self.index = self
            .lanes
            .iter()
            .enumerate()
            .map(|(ix, lane)| (lane.key.clone(), ix))
            .collect();
    }

    /// Moves one agent's cards to the lanes it now belongs in.
    fn patch(&mut self, fleet: &Fleet, host_id: &HostId, id: &str, touched: &mut BTreeSet<String>) {
        let host = fleet.host(host_id);
        let hide = self.state.hide_background;
        let agent = host.and_then(|host| {
            (host.directory.agents.get(id)).filter(|agent| shown_agent(host, agent, hide))
        });
        let (slots, card) = match (host, agent) {
            (Some(host), Some(agent)) => {
                let workspace = agent
                    .workspace_id
                    .as_ref()
                    .and_then(|id| host.directory.workspaces.get(id));
                (
                    self.slots(host, workspace),
                    Some(lane_card(host.id(), agent, workspace_name(workspace))),
                )
            }
            _ => (Vec::new(), None),
        };
        self.place_card(host_id, id, slots, card, touched);
    }

    /// Takes an agent's card out of the lanes it was in and puts `card`, if
    /// any, in `slots`' lanes, which are sorted by key.
    fn place_card(
        &mut self,
        host_id: &HostId,
        id: &str,
        slots: Vec<Slot>,
        card: Option<LaneCard>,
        touched: &mut BTreeSet<String>,
    ) {
        let home = (host_id.clone(), id.to_string());
        let old = self.homes.remove(&home).unwrap_or_default();
        for key in &old {
            let Some(&ix) = self.index.get(key) else {
                continue;
            };
            let lane = Rc::make_mut(&mut self.lanes[ix]);
            if let Some(pos) = lane
                .cards
                .iter()
                .position(|card| &card.host == host_id && card.agent_id == id)
            {
                lane.cards.remove(pos);
            }
            touched.insert(key.clone());
        }
        let Some(card) = card else {
            return;
        };
        for slot in &slots {
            let lane = self.lane_mut(slot);
            let pos = lane
                .cards
                .binary_search_by(|other| card_order(other, &card))
                .unwrap_or_else(|pos| pos);
            lane.cards.insert(pos, card.clone());
            touched.insert(slot.key.clone());
        }
        if !slots.is_empty() {
            self.homes
                .insert(home, slots.into_iter().map(|slot| slot.key).collect());
        }
    }

    /// Moves one workspace's entry to the lanes it now belongs in and
    /// returns the ids of its agents, whose cards must follow. None when the
    /// model must be rebuilt instead: a lane's title could have come from
    /// this workspace, and a patch cannot tell which workspace a full build
    /// would title it from.
    fn patch_workspace(
        &mut self,
        fleet: &Fleet,
        host_id: &HostId,
        id: &str,
        touched: &mut BTreeSet<String>,
    ) -> Option<Vec<String>> {
        let host = fleet.host(host_id)?;
        let hide = self.state.hide_background;
        let workspace =
            (host.directory.workspaces.get(id)).filter(|workspace| !(hide && workspace.background));
        let slots = match workspace {
            Some(workspace) => self.slots(host, Some(workspace)),
            None => Vec::new(),
        };
        for slot in &slots {
            if let Some(&ix) = self.index.get(&slot.key) {
                let lane = &self.lanes[ix];
                if lane.title != slot.title || lane.color != slot.color {
                    return None;
                }
            }
        }
        let held: Vec<usize> = (0..self.lanes.len())
            .filter(|&ix| {
                self.lanes[ix]
                    .workspaces
                    .iter()
                    .any(|w| &w.host == host_id && w.workspace_id == id)
            })
            .collect();
        for &ix in &held {
            let stays = slots.iter().any(|slot| slot.key == self.lanes[ix].key);
            if !stays && !self.title_is_fixed() {
                return None;
            }
        }
        let entry = workspace.map(|workspace| lane_workspace(host_id, workspace));
        for ix in held {
            let lane = &self.lanes[ix];
            let unchanged = entry.as_ref().is_some_and(|entry| {
                slots.iter().any(|slot| slot.key == lane.key) && lane.workspaces.contains(entry)
            });
            if unchanged {
                continue;
            }
            let key = lane.key.clone();
            let lane = Rc::make_mut(&mut self.lanes[ix]);
            lane.workspaces
                .retain(|w| !(&w.host == host_id && w.workspace_id == id));
            touched.insert(key);
        }
        if let Some(entry) = &entry {
            for slot in &slots {
                let lane = self.lane_mut(slot);
                if lane.workspaces.contains(entry) {
                    continue;
                }
                let at = lane
                    .workspaces
                    .binary_search_by(|other| workspace_order(other, entry))
                    .unwrap_or_else(|at| at);
                lane.workspaces.insert(at, entry.clone());
                touched.insert(slot.key.clone());
            }
        }
        let agents = host
            .directory
            .agents
            .values()
            .filter(|agent| agent.workspace_id.as_deref() == Some(id))
            .map(|agent| agent.id.clone())
            .collect();
        Some(agents)
    }

    /// The lane for `slot`, created empty if this is its first member.
    fn lane_mut(&mut self, slot: &Slot) -> &mut Lane {
        let ix = match self.index.get(&slot.key) {
            Some(&ix) => ix,
            None => {
                self.lanes.push(Rc::new(Lane {
                    key: slot.key.clone(),
                    kind: slot.kind,
                    title: slot.title.clone(),
                    color: slot.color.clone(),
                    path: slot.path.clone(),
                    hosts: Vec::new(),
                    cards: Vec::new(),
                    workspaces: Vec::new(),
                    collapsed: crate::bands::hidden(&slot.key, &self.state.collapsed),
                }));
                let ix = self.lanes.len() - 1;
                self.index.insert(slot.key.clone(), ix);
                ix
            }
        };
        Rc::make_mut(&mut self.lanes[ix])
    }

    /// Drops touched lanes left with nothing in them, and relists the hosts
    /// of the rest in fleet order, as a full build would.
    fn settle(&mut self, fleet: &Fleet, touched: &BTreeSet<String>) {
        // A host's lane lists that host, and stays even when empty.
        if self.grouping == LaneGrouping::Host {
            return;
        }
        let mut emptied = false;
        for key in touched {
            let ix = self.index[key];
            let lane = &self.lanes[ix];
            if lane.cards.is_empty() && lane.workspaces.is_empty() {
                emptied = true;
                continue;
            }
            let present: HashSet<&HostId> = lane
                .cards
                .iter()
                .map(|card| &card.host)
                .chain(lane.workspaces.iter().map(|w| &w.host))
                .collect();
            let hosts: Vec<HostId> = fleet
                .hosts
                .iter()
                .map(Host::id)
                .filter(|id| present.contains(id))
                .cloned()
                .collect();
            if hosts != lane.hosts {
                Rc::make_mut(&mut self.lanes[ix]).hosts = hosts;
            }
        }
        if emptied {
            self.lanes
                .retain(|lane| !lane.cards.is_empty() || !lane.workspaces.is_empty());
        }
    }

    /// The lanes an agent or workspace of `host` in `workspace` belongs in,
    /// keyed and titled by the same rules the collectors use, sorted by key.
    /// Not for grouping by label, where an agent goes by its own tiers
    /// ([`Self::apply_tiers`]).
    fn slots(&self, host: &Host, workspace: Option<&Workspace>) -> Vec<Slot> {
        let other = |key: String, title: String| Slot {
            kind: LaneKind::Other,
            key,
            title,
            color: None,
            path: Path::new(),
        };
        let mut slots = match (self.grouping, workspace) {
            (LaneGrouping::Label, _) => unreachable!("label lanes go by agents: apply_tiers"),
            (LaneGrouping::Project, Some(workspace)) => {
                let key = project_key(host, workspace);
                let title = project_title(host, workspace, &key);
                vec![other(key, title)]
            }
            (LaneGrouping::Project, None) => vec![other("\u{0}none".into(), "No project".into())],
            (LaneGrouping::Host, _) => vec![other(host.id().to_string(), host.name().into())],
            (LaneGrouping::Workspace, Some(workspace)) => vec![other(
                format!("{}\u{0}{}", host.id(), workspace.id),
                workspace_name(Some(workspace)),
            )],
            (LaneGrouping::Workspace, None) => {
                vec![other("\u{0}noworkspace".into(), "No workspace".into())]
            }
        };
        slots.sort_by(|a, b| a.key.cmp(&b.key));
        slots.dedup_by(|a, b| a.key == b.key);
        slots
    }

    /// True when a lane's title cannot depend on which of its workspaces a
    /// full build met first, so one leaving cannot change it.
    fn title_is_fixed(&self) -> bool {
        match self.grouping {
            LaneGrouping::Label | LaneGrouping::Host => true,
            LaneGrouping::Project | LaneGrouping::Workspace => false,
        }
    }
}

// ---- arrangement ----------------------------------------------------------
//
// How a view orders what a lane holds: who started whom, which workspaces
// sit together, and where lanes and cards go as the user relabels and
// hides. Pure over lanes, so the board can stay a projection.

/// A workspace as pins, tabs and card order name it: its host's id, then the
/// workspace's. Hosts saved before ids existed have their old name as id, so
/// keys saved then still match.
pub fn workspace_key(host: &HostId, workspace: &str) -> String {
    format!("{host}:{workspace}")
}

/// The workspace a card belongs to, if it has one.
pub fn card_workspace(card: &LaneCard) -> Option<(&HostId, &str)> {
    Some((&card.host, card.workspace_id.as_deref()?))
}

/// Who started whom among a lane's cards. A card's parent is the card of
/// the agent that started it, when that card is in the lane in the same
/// workspace; a card without one is a root.
pub struct Family {
    pub parent: Vec<Option<usize>>,
    pub root: Vec<bool>,
}

impl Family {
    pub fn of(lane: &Lane) -> Self {
        let cards = &lane.cards;
        let index: HashMap<(&HostId, &str), usize> = cards
            .iter()
            .enumerate()
            .map(|(ix, card)| ((&card.host, card.agent_id.as_str()), ix))
            .collect();
        let parent: Vec<Option<usize>> = cards
            .iter()
            .enumerate()
            .map(|(ix, card)| {
                let workspace = card_workspace(card)?;
                let parent = *index.get(&(&card.host, card.parent.as_deref()?))?;
                (parent != ix && card_workspace(&cards[parent]) == Some(workspace))
                    .then_some(parent)
            })
            .collect();
        // A card is a root unless following its parents ends at one, so a
        // cycle cannot hide cards.
        let root = (0..cards.len())
            .map(|ix| {
                let mut at = ix;
                for _ in 0..cards.len() {
                    match parent[at] {
                        Some(next) if next == ix => return true,
                        Some(next) => at = next,
                        None => return at == ix,
                    }
                }
                true
            })
            .collect();
        Self { parent, root }
    }

    /// The root a card descends from.
    pub fn root_of(&self, mut ix: usize) -> usize {
        while !self.root[ix] {
            match self.parent[ix] {
                Some(parent) => ix = parent,
                None => break,
            }
        }
        ix
    }

    /// How many parents up a card's root is.
    pub fn depth(&self, mut ix: usize) -> usize {
        let mut depth = 0;
        while !self.root[ix]
            && let Some(parent) = self.parent[ix]
        {
            ix = parent;
            depth += 1;
        }
        depth
    }
}

/// `lane` with each workspace's cards together, since labels belong to the
/// workspace and relabeling moves them all, and each subagent right under
/// the agent that started it. A workspace sits where its most urgent, then
/// most recent, card sorts, and an agent where the most urgent of it and its
/// subagents sorts. None when the cards already are in that order.
pub fn group_workspaces(lane: &Lane, placement: &Placement) -> Option<Lane> {
    let cards = &lane.cards;
    let family = Family::of(lane);
    let mut first: HashMap<(&HostId, &str), usize> = HashMap::new();
    let workspace_rank: Vec<usize> = cards
        .iter()
        .enumerate()
        .map(|(ix, card)| card_workspace(card).map_or(ix, |key| *first.entry(key).or_insert(ix)))
        .collect();
    let mut rank: Vec<usize> = (0..cards.len()).collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); cards.len()];
    for ix in 0..cards.len() {
        let root = family.root_of(ix);
        rank[root] = rank[root].min(ix);
        if !family.root[ix]
            && let Some(parent) = family.parent[ix]
        {
            children[parent].push(ix);
        }
    }
    let mut roots: Vec<usize> = (0..cards.len()).filter(|&ix| family.root[ix]).collect();
    // Pinned workspaces first; inside a workspace, the order the user gave,
    // then the rest as they sort.
    let key = |ix: usize| card_workspace(&cards[ix]).map(|(host, ws)| workspace_key(host, ws));
    let pinned: Vec<bool> = (0..cards.len())
        .map(|ix| key(ix).is_some_and(|key| placement.pinned.contains(&key)))
        .collect();
    let given: Vec<usize> = (0..cards.len())
        .map(|ix| {
            key(ix)
                .and_then(|key| placement.order.get(&key))
                .and_then(|order| order.iter().position(|id| *id == cards[ix].agent_id))
                .unwrap_or(usize::MAX)
        })
        .collect();
    roots.sort_by_key(|&ix| (!pinned[ix], workspace_rank[ix], given[ix], rank[ix], ix));
    let mut order = Vec::with_capacity(cards.len());
    let mut stack = Vec::new();
    for root in roots {
        stack.push(root);
        while let Some(ix) = stack.pop() {
            order.push(ix);
            // Children were pushed in card order; pop them in it.
            stack.extend(children[ix].iter().rev());
        }
    }
    if order.iter().enumerate().all(|(at, &ix)| at == ix) {
        return None;
    }
    Some(Lane {
        cards: order.into_iter().map(|ix| cards[ix].clone()).collect(),
        ..lane.clone()
    })
}

/// What the user said about where cards go: workspaces pinned to the top
/// of their lane, and the card order given inside a workspace's box.
pub struct Placement<'a> {
    pub pinned: &'a BTreeSet<String>,
    pub order: &'a BTreeMap<String, Vec<String>>,
}

/// Whether a card needs the user, so folding never hides it.
pub fn needs_user(card: &LaneCard) -> bool {
    matches!(card.bucket, Bucket::NeedsInput | Bucket::Failed)
}

/// The board order after a relabel: `known` (the order before it) less
/// lanes that are gone, with lanes `current` has that `known` lacks placed
/// right after `source`, or where it stood if it is gone. None when no lane
/// is new.
pub fn order_with_new_lanes(
    known: &[String],
    source: &str,
    current: &[String],
) -> Option<Vec<String>> {
    let new: Vec<&String> = current.iter().filter(|key| !known.contains(key)).collect();
    if new.is_empty() {
        return None;
    }
    let at = known
        .iter()
        .position(|key| key == source)
        .map_or(known.len(), |ix| ix + 1);
    Some(
        known[..at]
            .iter()
            .chain(new)
            .chain(&known[at..])
            .filter(|key| current.contains(key))
            .cloned()
            .collect(),
    )
}

/// The tiers an agent made from `lane`, or dropped on it, takes so it lands
/// in that lane: a tier lane's path, none from Unplaced. None elsewhere,
/// where a lane says nothing about tiers.
pub fn lane_path(lane: &Lane) -> Option<Path> {
    match lane.kind {
        LaneKind::Label => Some(lane.path.clone()),
        LaneKind::Unplaced => Some(Path::new()),
        LaneKind::Background | LaneKind::Other => None,
    }
}

/// The cards of `lane` other than `open`, as the list under an open card
/// shows them: those needing the user (a permission, a question, an error)
/// first, then running and waiting ones, then the rest, each group in the lane's own
/// order (most recent first).
pub fn open_lane_order(lane: &Lane, open: &(HostId, String)) -> Vec<usize> {
    use Bucket;
    let group = |bucket: Bucket| match bucket {
        Bucket::NeedsInput | Bucket::Failed => 0,
        Bucket::Running | Bucket::Waiting => 1,
        Bucket::Attention | Bucket::Done => 2,
    };
    let mut order: Vec<usize> = (0..lane.cards.len())
        .filter(|&ix| {
            let card = &lane.cards[ix];
            !(card.host == open.0 && card.agent_id == open.1)
        })
        .collect();
    order.sort_by_key(|&ix| group(lane.cards[ix].bucket));
    order
}

/// Hiding the focused lane prefers the next displayed neighbour, then the
/// previous one. It never transfers focus to another collapsed tab.
pub fn next_visible_lane(lanes: &[Rc<Lane>], hidden_index: usize) -> Option<String> {
    lanes[hidden_index + 1..]
        .iter()
        .chain(lanes[..hidden_index].iter().rev())
        .find(|lane| !lane.collapsed)
        .map(|lane| lane.key.clone())
}

pub fn visible_focus_lane(lanes: &[Rc<Lane>], focused: Option<&str>) -> Option<String> {
    let key = focused?;
    match lanes.iter().position(|lane| lane.key == key) {
        Some(index) if lanes[index].collapsed => next_visible_lane(lanes, index),
        Some(_) => Some(key.to_string()),
        None => lanes
            .iter()
            .find(|lane| !lane.collapsed)
            .map(|lane| lane.key.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::Directory;
    use crate::{Host, HostConfig};
    use paseo_client::proto::Project;
    use serde_json::json;

    fn host(name: &str, directory: Directory) -> Host {
        Host {
            config: HostConfig {
                id: HostId::new(name),
                name: name.into(),
                ..Default::default()
            },
            directory,
            ..Default::default()
        }
    }

    fn workspace(id: &str, project: &str, name: &str, labels: &[&str]) -> Workspace {
        serde_json::from_value(json!({
            "id": id,
            "projectId": project,
            "projectDisplayName": name,
            "projectRootPath": format!("/p/{project}"),
            "name": name,
            "labels": labels,
            "status": "done",
        }))
        .unwrap()
    }

    fn agent(
        id: &str,
        workspace: &str,
        status: &str,
        updated: &str,
        attention: Option<&str>,
    ) -> Agent {
        let mut value = json!({
            "id": id,
            "workspaceId": workspace,
            "status": status,
            "updatedAt": updated,
            "provider": "claude",
            "model": "haiku",
            "title": id,
        });
        if let Some(reason) = attention {
            value["requiresAttention"] = json!(true);
            value["attentionReason"] = json!(reason);
        }
        if status == "running" {
            value["activeTurn"] = json!({"phase": "open"});
        }
        Agent::from_value(value).unwrap()
    }

    fn put_workspace(dir: &mut Directory, workspace: Workspace) {
        dir.workspaces.insert(workspace.id.clone(), workspace);
    }

    fn put_agent(dir: &mut Directory, agent: Agent) {
        dir.agents.insert(agent.id.clone(), agent);
    }

    /// `agent` with `tiers` as its `crusteo_t<n>` labels; an empty string
    /// leaves that tier out.
    fn tiered(mut agent: Agent, tiers: &[&str]) -> Agent {
        for (ix, value) in tiers.iter().enumerate() {
            if !value.is_empty() {
                agent.labels.insert(crate::tiers::key(ix + 1), json!(value));
            }
        }
        agent
    }

    fn tier_fixture() -> Fleet {
        let mut left = Directory::default();
        // One shared workspace, as a folder agents doing different work share.
        put_workspace(&mut left, workspace("shared", "p", "shared", &["Ops"]));
        put_workspace(&mut left, workspace("spare", "p", "spare", &[]));
        let t = "2026-10-02T00:00:00Z";
        for (id, tiers) in [
            ("search", &["home", "search"][..]),
            ("search-test", &["home", "search", "testing"][..]),
            ("home", &["Home "][..]),
            ("bill", &["work", "billing"][..]),
            ("orphan-t2", &["", "search"][..]),
            ("loose", &[][..]),
        ] {
            put_agent(
                &mut left,
                tiered(agent(id, "shared", "idle", t, None), tiers),
            );
        }
        let mut archived = tiered(agent("archived", "shared", "idle", t, None), &["home"]);
        archived.archived_at = Some("2026-10-03T00:00:00Z".into());
        put_agent(&mut left, archived);
        let mut right = Directory::default();
        put_workspace(&mut right, workspace("w", "p", "w", &[]));
        put_agent(
            &mut right,
            tiered(agent("search-2", "w", "idle", t, None), &["home", "SEARCH"]),
        );
        Fleet {
            labels: None,
            hosts: vec![host("left", left), host("right", right)],
        }
    }

    #[test]
    fn each_tier_path_is_its_own_lane_and_untiered_agents_are_unplaced() {
        let mut fleet = tier_fixture();
        let mut catalog = crate::labels::Catalog::default();
        let styles = &mut catalog.tiers.values;
        styles.insert(
            "home".into(),
            crate::tiers::Style {
                color: "amber".into(),
                order: 0,
            },
        );
        styles.insert(
            "work".into(),
            crate::tiers::Style {
                color: "red".into(),
                order: 1,
            },
        );
        fleet.labels = Some(catalog);
        let lanes = LaneView::build(&fleet, LaneGrouping::Label, &LaneState::default());
        let titles: Vec<&str> = lanes.iter().map(|lane| lane.title.as_str()).collect();
        // Paths sort tier by tier: a missing t1 first, then by style, and a
        // shorter path before its longer ones; Unplaced last.
        assert_eq!(
            titles,
            [
                "– › search",
                "home",
                "home › search",
                "home › search › testing",
                "work › billing",
                "unplaced",
            ]
        );
        let lane = |title: &str| lanes.iter().find(|lane| lane.title == title).unwrap();
        let cards = |title: &str| -> Vec<String> {
            (lane(title).cards.iter())
                .map(|c| format!("{}/{}", c.host, c.agent_id))
                .collect()
        };
        // Values match as labels do, across hosts.
        let mut search = cards("home › search");
        search.sort();
        assert_eq!(search, ["left/search", "right/search-2"]);
        assert_eq!(
            lane("home › search").hosts,
            [HostId::new("left"), HostId::new("right")]
        );
        assert_eq!(cards("home"), ["left/home"], "archived agents stay off");
        assert_eq!(cards("unplaced"), ["left/loose"]);
        // Coloured by t2, else t1, so lanes under one t1 differ and a t3
        // lane keeps its parent's colour; each lane has its path and one kind.
        let picked = crate::tiers::style(&fleet, "search").color;
        assert_eq!(lane("home").color.as_deref(), Some("amber"));
        assert_eq!(lane("home › search").color.as_deref(), Some(&*picked));
        assert_eq!(
            lane("home › search › testing").color.as_deref(),
            Some(&*picked)
        );
        assert_eq!(lane("– › search").color.as_deref(), Some(&*picked));
        let billing = crate::tiers::style(&fleet, "billing").color;
        assert_eq!(lane("work › billing").color.as_deref(), Some(&*billing));
        assert_eq!(lane("unplaced").kind, LaneKind::Unplaced);
        assert_eq!(
            lane("work › billing").path,
            vec![Some("work".to_string()), Some("billing".to_string())]
        );
        // The shared workspace is in every lane one of its agents is in; an
        // empty one is unplaced.
        let boxes = |title: &str| -> Vec<String> {
            (lane(title).workspaces.iter())
                .map(|w| w.workspace_id.clone())
                .collect()
        };
        assert_eq!(boxes("work › billing"), ["shared"]);
        assert_eq!(boxes("home › search › testing"), ["shared"]);
        assert_eq!(boxes("unplaced"), ["shared", "spare"]);
        // Workspace labels never make a lane.
        assert!(
            lanes
                .iter()
                .all(|lane| !lane.title.to_lowercase().contains("ops"))
        );
    }

    #[test]
    fn a_saved_order_keeps_each_band_together_where_its_first_lane_is() {
        let fleet = tier_fixture();
        let key = |path: &[&str]| {
            let path: Path = path.iter().map(|v| Some(v.to_string())).collect();
            crate::tiers::lane_key(&path)
        };
        // Saved with work between home's lanes, and home's own lane last.
        let state = LaneState {
            order: vec![
                key(&["work", "billing"]),
                key(&["home", "search"]),
                key(&["home"]),
            ],
            ..LaneState::default()
        };
        let lanes = LaneView::build(&fleet, LaneGrouping::Label, &state);
        let titles: Vec<&str> = lanes.iter().map(|lane| lane.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "work › billing",
                "home › search",
                "home › search › testing",
                "home",
                "– › search",
                "unplaced",
            ]
        );
        // Collapsing a band hides its lanes, its sub-bands' too.
        let state = LaneState {
            collapsed: [crate::bands::key(&[Some("home".into())])].into(),
            ..LaneState::default()
        };
        let lanes = LaneView::build(&fleet, LaneGrouping::Label, &state);
        let hidden: Vec<&str> = (lanes.iter())
            .filter(|lane| lane.collapsed)
            .map(|lane| lane.title.as_str())
            .collect();
        assert_eq!(hidden, ["home", "home › search", "home › search › testing"]);
    }

    #[test]
    fn a_retiered_agent_moves_lanes_as_a_full_build_places_it() {
        let mut fleet = tier_fixture();
        let state = LaneState::default();
        let mut model = LaneModel::build(&fleet, LaneGrouping::Label, &state);
        let left = HostId::new("left");
        let agents = &mut fleet.hosts[0].directory.agents;
        let bill = agents.get_mut("bill").unwrap();
        bill.labels.insert("crusteo_t2".into(), json!(""));
        bill.labels.insert("crusteo_t3".into(), json!("testing"));
        let loose = agents.get_mut("loose").unwrap();
        loose.labels.insert("crusteo_t1".into(), json!("work"));
        let changes = [
            DirChange::AgentUpdated("bill".into()),
            DirChange::AgentUpdated("loose".into()),
        ];
        model.apply(&fleet, changes.iter().map(|change| (&left, change)));
        let full = LaneView::build(&fleet, LaneGrouping::Label, &state);
        let patched: Vec<Lane> = model.lanes().iter().map(|l| (**l).clone()).collect();
        assert_eq!(patched, full);
        assert_eq!(model.rebuilds(), 0);
        let titles: Vec<&str> = full.iter().map(|lane| lane.title.as_str()).collect();
        assert!(titles.contains(&"work › – › testing") && titles.contains(&"work"));
        assert!(!titles.contains(&"work › billing"));
        // Only the empty workspace is left unplaced.
        let unplaced = full.iter().find(|lane| lane.key == UNPLACED).unwrap();
        assert!(unplaced.cards.is_empty());
        assert_eq!(unplaced.workspaces.len(), 1);
    }

    #[test]
    fn tier_values_cannot_collide_with_the_reserved_lanes_and_keep_saved_state() {
        let fleet = tier_fixture();
        let search = crate::tiers::lane_key(&[Some("home".into()), Some("search".into())]);
        // A tier spelled like a reserved key is still a tier lane.
        for raw in [UNPLACED, BACKGROUND, search.as_str()] {
            let key = crate::tiers::lane_key(&[Some(raw.into())]);
            assert!(crate::tiers::is_lane_key(&key) && key != raw);
        }
        let state = LaneState {
            order: vec![search.clone()],
            collapsed: BTreeSet::from([search.clone()]),
            hide_background: false,
        };
        let lanes = LaneView::build(&fleet, LaneGrouping::Label, &state);
        assert_eq!(lanes[0].key, search);
        assert!(lanes[0].collapsed);
        assert!(lanes[1..].iter().all(|lane| !lane.collapsed));
    }

    #[test]
    fn empty_host_lanes_keep_their_known_host_without_directory_data() {
        // Hosts appear before they connect and can remain empty or offline.
        let fleet = Fleet {
            labels: None,
            hosts: vec![host("mac-mini", Directory::default())],
        };
        let lanes = LaneView::build(&fleet, LaneGrouping::Host, &LaneState::default());
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].hosts, [HostId::new("mac-mini")]);
        assert!(lanes[0].cards.is_empty());
        assert!(lanes[0].workspaces.is_empty());
    }

    #[test]
    fn background_workspaces_show_marked_or_leave_with_their_agents() {
        let mut dir = Directory::default();
        put_workspace(&mut dir, workspace("w-fg", "p", "front", &["ops"]));
        let mut bg = workspace("w-bg", "p", "helper", &["ops"]);
        bg.background = true;
        put_workspace(&mut dir, bg);
        put_workspace(&mut dir, workspace("w-empty", "q", "spare", &[]));
        let mut empty_bg = workspace("w-empty-bg", "q", "spare helper", &[]);
        empty_bg.background = true;
        put_workspace(&mut dir, empty_bg);
        put_agent(
            &mut dir,
            agent("a-fg", "w-fg", "idle", "2026-10-02T00:00:00Z", None),
        );
        put_agent(
            &mut dir,
            agent("a-bg", "w-bg", "running", "2026-10-02T01:00:00Z", None),
        );
        let fleet = Fleet {
            labels: None,
            hosts: vec![host("alpha", dir)],
        };
        let shown = LaneState::default();
        let hidden = LaneState {
            hide_background: true,
            ..Default::default()
        };
        for grouping in [
            LaneGrouping::Label,
            LaneGrouping::Project,
            LaneGrouping::Host,
            LaneGrouping::Workspace,
        ] {
            let cards = |state: &LaneState| -> BTreeSet<String> {
                LaneView::build(&fleet, grouping, state)
                    .iter()
                    .flat_map(|lane| lane.cards.iter().map(|card| card.agent_id.clone()))
                    .collect()
            };
            let workspaces = |state: &LaneState| -> BTreeMap<String, bool> {
                LaneView::build(&fleet, grouping, state)
                    .iter()
                    .flat_map(|lane| lane.workspaces.iter())
                    .map(|w| (w.workspace_id.clone(), w.background))
                    .collect()
            };
            assert_eq!(
                cards(&shown),
                BTreeSet::from(["a-fg".into(), "a-bg".into()])
            );
            assert_eq!(
                workspaces(&shown),
                BTreeMap::from([
                    ("w-fg".into(), false),
                    ("w-bg".into(), true),
                    ("w-empty".into(), false),
                    ("w-empty-bg".into(), true),
                ]),
                "{grouping:?}"
            );
            assert_eq!(cards(&hidden), BTreeSet::from(["a-fg".into()]));
            assert_eq!(
                workspaces(&hidden),
                BTreeMap::from([("w-fg".into(), false), ("w-empty".into(), false)]),
                "{grouping:?}"
            );
        }
        // No lane is left behind for only background work.
        let lanes = LaneView::build(&fleet, LaneGrouping::Workspace, &hidden);
        assert!(lanes.iter().all(|lane| !lane.key.ends_with("w-bg")));
    }

    #[test]
    fn by_label_background_workspaces_have_one_lane_after_unplaced() {
        let mut dir = Directory::default();
        put_workspace(&mut dir, workspace("w-ab", "p", "front", &["a", "b"]));
        put_workspace(&mut dir, workspace("w-none", "p", "loose", &[]));
        // Labelled like w-ab, and with none: either way only in Background.
        for (id, labels) in [("w-bg-ab", vec!["a", "b"]), ("w-bg", vec![])] {
            let mut bg = workspace(id, "p", id, &labels);
            bg.background = true;
            put_workspace(&mut dir, bg);
        }
        let mut empty = workspace("w-bg-empty", "p", "w-bg-empty", &["a"]);
        empty.background = true;
        put_workspace(&mut dir, empty);
        for (id, ws, tiers) in [
            ("fg", "w-ab", &["a"][..]),
            ("loose", "w-none", &[][..]),
            ("bg-ab", "w-bg-ab", &["a"][..]),
            ("bg", "w-bg", &[][..]),
        ] {
            put_agent(
                &mut dir,
                tiered(agent(id, ws, "idle", "2026-10-02T00:00:00Z", None), tiers),
            );
        }
        let fleet = Fleet {
            labels: None,
            hosts: vec![host("alpha", dir)],
        };
        {
            let state = LaneState::default();
            let lanes = LaneView::build(&fleet, LaneGrouping::Label, &state);
            let last = &lanes[lanes.len() - 1];
            assert_eq!(lanes[lanes.len() - 2].key, UNPLACED);
            assert_eq!(
                (last.key.as_str(), last.kind),
                (BACKGROUND, LaneKind::Background)
            );
            assert_eq!(last.title, "Background");
            let cards: Vec<&str> = last.cards.iter().map(|c| c.agent_id.as_str()).collect();
            assert_eq!(cards, ["bg", "bg-ab"]);
            let workspaces: Vec<&str> = (last.workspaces.iter())
                .map(|w| w.workspace_id.as_str())
                .collect();
            assert_eq!(workspaces, ["w-bg", "w-bg-ab", "w-bg-empty"]);
            // Nowhere else, so nothing shows twice.
            for lane in &lanes[..lanes.len() - 1] {
                assert!(lane.cards.iter().all(|c| !c.agent_id.starts_with("bg")));
                assert!(lane.workspaces.iter().all(|w| !w.background));
            }
            // Placed by the user, it goes where they put it, like any lane.
            let placed = LaneState {
                order: vec![BACKGROUND.into()],
                ..Default::default()
            };
            let lanes = LaneView::build(&fleet, LaneGrouping::Label, &placed);
            assert_eq!(lanes[0].key, BACKGROUND);
            // Hidden, there is no Background lane.
            let hidden = LaneState {
                hide_background: true,
                ..Default::default()
            };
            let lanes = LaneView::build(&fleet, LaneGrouping::Label, &hidden);
            assert!(lanes.iter().all(|lane| lane.key != BACKGROUND));
            assert_eq!(lanes.last().unwrap().key, UNPLACED);
        }
        // Other groupings have no Background lane; their own lanes hold it.
        for grouping in [
            LaneGrouping::Project,
            LaneGrouping::Host,
            LaneGrouping::Workspace,
        ] {
            let lanes = LaneView::build(&fleet, grouping, &LaneState::default());
            assert!(lanes.iter().all(|lane| lane.key != BACKGROUND));
        }
        // A workspace moving into the background moves its cards with it,
        // patched as a full build would place them.
        let state = LaneState::default();
        let mut model = LaneModel::build(&fleet, LaneGrouping::Label, &state);
        let mut fleet = fleet;
        let dir = &mut fleet.hosts[0].directory;
        dir.workspaces.get_mut("w-ab").unwrap().background = true;
        let change = DirChange::Workspace("w-ab".into());
        model.apply(&fleet, [(&HostId::new("alpha"), &change)]);
        let full = LaneView::build(&fleet, LaneGrouping::Label, &state);
        let patched: Vec<Lane> = model.lanes().iter().map(|l| (**l).clone()).collect();
        assert_eq!(patched, full);
        let background = full.iter().find(|lane| lane.key == BACKGROUND).unwrap();
        assert!(background.cards.iter().any(|c| c.agent_id == "fg"));
    }

    #[test]
    fn label_filters_match_any_shown_label_workspace_labels_and_unplaced() {
        let mut dir = Directory::default();
        put_workspace(&mut dir, workspace("w", "p", "w", &["Ops"]));
        put_workspace(&mut dir, workspace("empty", "p", "empty", &[]));
        let mut bg = workspace("bg", "p", "bg", &["ops"]);
        bg.background = true;
        put_workspace(&mut dir, bg);
        let mut placed = tiered(
            agent("placed", "w", "idle", "t", None),
            &["work", "billing"],
        );
        placed.labels.insert("role".into(), json!("builder"));
        placed.labels.insert("workstream".into(), json!(""));
        put_agent(&mut dir, placed);
        put_agent(&mut dir, agent("loose", "w", "idle", "t", None));
        put_agent(&mut dir, agent("hidden", "bg", "idle", "t", None));
        let fleet = Fleet {
            labels: None,
            hosts: vec![host("h", dir)],
        };
        let h = HostId::new("h");
        let ops = workspace_filter_key("ops");
        assert_eq!(
            filter_keys(&fleet, &h, Some("w"), Some("placed")),
            [
                "crusteo_t1=work",
                "crusteo_t2=billing",
                "role=builder",
                ops.as_str()
            ]
        );
        assert_eq!(
            filter_keys(&fleet, &h, Some("w"), Some("loose")),
            [UNPLACED, &ops]
        );
        // A box: its agents' labels together; an empty one is unplaced.
        let boxed = filter_keys(&fleet, &h, Some("w"), None);
        assert!(boxed.contains(&UNPLACED.to_string()) && boxed.contains(&"role=builder".into()));
        assert_eq!(filter_keys(&fleet, &h, Some("empty"), None), [UNPLACED]);
        assert_eq!(
            filter_keys(&fleet, &h, Some("bg"), Some("hidden")),
            [BACKGROUND]
        );
        assert_eq!(filter_keys(&fleet, &h, None, Some("gone")), [UNPLACED]);
    }

    /// One host, "buildbox": `w` with agents in two lanes, the one that
    /// needs the user the older; `solo` with one placed agent; `empty`; and
    /// `bg`, a background workspace whose agent is placed.
    fn card_fixture() -> (Fleet, HostId) {
        let mut dir = Directory::default();
        for id in ["w", "solo", "empty"] {
            put_workspace(&mut dir, workspace(id, "p", id, &[]));
        }
        let mut bg = workspace("bg", "p", "bg", &[]);
        bg.background = true;
        put_workspace(&mut dir, bg);
        let old = "2026-10-02T00:00:00Z";
        let new = "2026-10-02T05:00:00Z";
        for agent in [
            tiered(
                agent("busy", "w", "running", new, None),
                &["work", "billing"],
            ),
            tiered(
                agent("billing-2", "w", "idle", new, None),
                &["Work", "billing"],
            ),
            tiered(
                agent("asks", "w", "idle", old, Some("permission")),
                &["home", "search"],
            ),
            agent("loose", "w", "idle", new, None),
            tiered(agent("only", "solo", "idle", old, None), &["", "search"]),
            tiered(agent("helper", "bg", "running", new, None), &["home"]),
        ] {
            put_agent(&mut dir, agent);
        }
        let mut gone = tiered(agent("gone", "w", "idle", new, None), &["side"]);
        gone.archived_at = Some(new.into());
        put_agent(&mut dir, gone);
        let fleet = Fleet {
            labels: None,
            hosts: vec![host("buildbox", dir)],
        };
        (fleet, HostId::new("buildbox"))
    }

    #[test]
    fn a_card_names_the_lane_of_the_agent_that_most_needs_the_user() {
        let (fleet, h) = card_fixture();
        let index = CardIndex::build(&fleet);
        let card_lane = |workspace| index.card(&h, workspace).map(|card| card.lane.clone());
        // The older agent asking for permission outranks the newer running
        // one; the others are counted, a lane once, the archived not at all.
        let lane = card_lane("w").unwrap();
        assert_eq!(
            (lane.kind, lane.title.as_str(), lane.others),
            (LaneKind::Label, "home › search", 2)
        );
        assert_eq!(
            lane.color,
            Some(crate::tiers::style(&fleet, "search").color)
        );
        // Keyed as its lane in Lanes is, so a colour picked there applies.
        let built = LaneView::build(&fleet, LaneGrouping::Label, &LaneState::default());
        assert!(
            built
                .iter()
                .any(|l| l.key == lane.key && l.title == lane.title)
        );
        assert_eq!(card_lane("solo").unwrap().title, "– › search");
        assert_eq!(card_lane("unknown"), None);
        for (workspace, kind, title) in [
            ("empty", LaneKind::Unplaced, "unplaced"),
            ("bg", LaneKind::Background, "Background"),
        ] {
            let lane = card_lane(workspace).unwrap();
            assert_eq!(
                (lane.kind, lane.title.as_str()),
                (kind, title),
                "{workspace}"
            );
            assert_eq!((lane.color, lane.others), (None, 0));
        }
    }

    #[test]
    fn a_board_row_per_lane_shows_a_split_workspace_in_each_under_that_lane_s_status() {
        let (fleet, h) = card_fixture();
        let state = LaneState::default();
        let rows = BoardRows::build(&fleet, LaneGrouping::Label, &state);
        let h = &h;
        let cards = |title: &str| -> Vec<(String, Bucket)> {
            let row = (rows.iter().find(|row| row.title == title))
                .unwrap_or_else(|| panic!("no row {title}"));
            (row.columns.iter())
                .flat_map(|(bucket, cards)| {
                    cards.iter().map(move |card| {
                        assert_eq!((&card.host, card.bucket), (h, *bucket));
                        (card.workspace_id.clone(), *bucket)
                    })
                })
                .collect()
        };
        let titles: Vec<&str> = rows.iter().map(|row| row.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "– › search",
                "home › search",
                "work › billing",
                "unplaced",
                "Background"
            ]
        );
        // `w` in each of its three lanes, as asking, running and idle.
        assert_eq!(
            cards("home › search"),
            [("w".to_string(), Bucket::NeedsInput)]
        );
        assert_eq!(cards("work › billing"), [("w".into(), Bucket::Running)]);
        assert_eq!(
            cards("unplaced"),
            [("empty".into(), Bucket::Done), ("w".into(), Bucket::Done)]
        );
        // One lane's workspace keeps the status the sidebar gives it, here
        // its running agent's though the daemon says done.
        assert_eq!(cards("Background"), [("bg".into(), Bucket::Running)]);
        assert_eq!(cards("– › search"), [("solo".into(), Bucket::Done)]);

        let hide = LaneState {
            hide_background: true,
            ..LaneState::default()
        };
        let rows = BoardRows::build(&fleet, LaneGrouping::Label, &hide);
        assert!(rows.iter().all(|row| row.kind != LaneKind::Background));
        // Every workspace in one project's row.
        let rows = BoardRows::build(&fleet, LaneGrouping::Project, &state);
        let counts: Vec<usize> = (rows.iter())
            .map(|row| row.columns.iter().map(|(_, cards)| cards.len()).sum())
            .collect();
        assert_eq!(counts, [4]);
    }

    #[test]
    fn the_t1_filter_matches_any_agent_s_t1_and_offers_those_it_can_match() {
        let (mut fleet, h) = card_fixture();
        // An agent whose workspace is gone, with a t1 no other agent has.
        let stray = tiered(
            agent("stray", "gone", "idle", "2026-10-02T00:00:00Z", None),
            &["lost"],
        );
        let host = fleet.host_mut(&h).unwrap();
        host.directory.agents.insert(stray.id.clone(), stray);
        let index = CardIndex::build(&fleet);
        let keys = |workspace| -> Vec<String> {
            (index.card(&h, workspace).unwrap().t1.iter().cloned()).collect()
        };
        // Values match as lanes match them; an agent with no t1 is unplaced,
        // even with a deeper tier.
        assert_eq!(keys("w"), [UNPLACED, "home", "work"]);
        assert_eq!(keys("solo"), [UNPLACED]);
        assert_eq!(keys("empty"), [UNPLACED]);
        assert_eq!(keys("bg"), [BACKGROUND]);
        // A background agent's t1 is not offered, nor a workspaceless one's:
        // nothing would match them.
        let mut catalog = crate::labels::Catalog::default();
        catalog.tiers.values.insert(
            "work".into(),
            crate::tiers::Style {
                color: "red".into(),
                order: 0,
            },
        );
        fleet.labels = Some(catalog);
        let names: Vec<String> = (CardIndex::build(&fleet).t1_choices)
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        assert_eq!(names, ["work", "home"], "styled first, as Lanes sorts them");
    }

    #[test]
    fn a_board_column_sorts_by_the_time_its_cards_show() {
        let (mut fleet, h) = card_fixture();
        let dir = &mut fleet.host_mut(&h).unwrap().directory;
        for (agent, created) in [
            ("busy", "2026-09-03T00:00:00Z"),
            ("asks", "2026-09-01T00:00:00Z"),
            ("loose", "2026-09-05T00:00:00Z"),
            ("only", "2026-09-02T00:00:00Z"),
        ] {
            dir.agents.get_mut(agent).unwrap().created_at = Some(created.into());
        }
        for (agent, active) in [
            ("helper", "2026-10-02T06:00:00Z"),
            ("only", "2026-10-02T02:00:00Z"),
        ] {
            dir.agents.get_mut(agent).unwrap().updated_at = Some(active.into());
        }
        let index = CardIndex::build(&fleet);
        let view = SidebarView::build(&fleet, Grouping::Project, &Filters::default());
        let mut cards: Vec<SidebarRow> = view.projects.into_iter().flat_map(|p| p.rows).collect();
        for card in &mut cards {
            card.status_entered_at = match card.title.as_str() {
                "w" => Some("2026-10-02T03:00:00Z".into()),
                "bg" => Some("2026-10-02T02:00:00Z".into()),
                "solo" => Some("2026-10-02T01:00:00Z".into()),
                _ => None,
            };
        }
        let mut order = |sort: BoardSort| -> Vec<String> {
            sort.sort(&mut cards, &index);
            cards.iter().map(|card| card.title.clone()).collect()
        };
        assert_eq!(
            order(BoardSort::NewestInColumn),
            ["w", "bg", "solo", "empty"]
        );
        assert_eq!(
            order(BoardSort::LongestInColumn),
            ["solo", "bg", "w", "empty"]
        );
        // A workspace's latest agent counts, though one of `w`'s is older
        // than `solo`'s; its first-made one dates it.
        assert_eq!(order(BoardSort::Activity), ["bg", "w", "solo", "empty"]);
        assert_eq!(
            order(BoardSort::NewestWorkspace),
            ["solo", "w", "bg", "empty"]
        );
        assert_eq!(order(BoardSort::Name), ["bg", "empty", "solo", "w"]);
    }

    #[test]
    fn project_grouping_merges_hosts_by_project_key() {
        let mut left = Directory::default();
        left.projects.insert(
            "p1".into(),
            Project {
                project_id: "p1".into(),
                project_key: Some("shared".into()),
                project_display_name: "Shared".into(),
                ..Default::default()
            },
        );
        put_workspace(&mut left, workspace("w1", "p1", "left-ws", &[]));
        put_agent(
            &mut left,
            agent("a-left", "w1", "idle", "2026-10-02T00:00:00Z", None),
        );

        let mut right = Directory::default();
        right.projects.insert(
            "p9".into(),
            Project {
                project_id: "p9".into(),
                project_key: Some("shared".into()),
                project_display_name: "Shared".into(),
                ..Default::default()
            },
        );
        right.projects.insert(
            "p2".into(),
            Project {
                project_id: "p2".into(),
                project_key: Some("other".into()),
                project_display_name: "Other".into(),
                ..Default::default()
            },
        );
        put_workspace(&mut right, workspace("w9", "p9", "right-ws", &[]));
        put_workspace(&mut right, workspace("w2", "p2", "other-ws", &[]));
        put_agent(
            &mut right,
            agent("a-right", "w9", "running", "2026-10-02T03:00:00Z", None),
        );
        put_agent(
            &mut right,
            agent("a-other", "w2", "idle", "2026-10-02T03:00:00Z", None),
        );

        let fleet = Fleet {
            labels: None,
            hosts: vec![host("left", left), host("right", right)],
        };
        let lanes = LaneView::build(&fleet, LaneGrouping::Project, &LaneState::default());
        let shared = lanes.iter().find(|lane| lane.title == "Shared").unwrap();
        assert_eq!(shared.hosts, [HostId::new("left"), HostId::new("right")]);
        let ids: Vec<_> = shared
            .cards
            .iter()
            .map(|card| card.agent_id.as_str())
            .collect();
        assert_eq!(ids, ["a-right", "a-left"]);
        assert_eq!(shared.workspaces.len(), 2);
        assert!(lanes.iter().any(|lane| lane.title == "Other"));
        assert_eq!(lanes.len(), 2);
    }

    #[test]
    fn ordering_is_stable_user_then_urgency_then_name_outside_tiers() {
        let mut dir = Directory::default();
        put_workspace(&mut dir, workspace("w-a", "pa", "alpha", &[]));
        put_workspace(&mut dir, workspace("w-b", "pb", "beta", &[]));
        put_workspace(&mut dir, workspace("w-u", "pu", "urgent", &[]));
        put_agent(
            &mut dir,
            agent("a", "w-a", "idle", "2026-10-02T00:00:00Z", None),
        );
        put_agent(
            &mut dir,
            agent("b", "w-b", "idle", "2026-10-02T00:00:00Z", None),
        );
        put_agent(
            &mut dir,
            agent("u", "w-u", "error", "2026-10-02T00:00:00Z", Some("error")),
        );
        let fleet = Fleet {
            labels: None,
            hosts: vec![host("h", dir)],
        };
        let once = LaneView::build(&fleet, LaneGrouping::Project, &LaneState::default());
        let twice = LaneView::build(&fleet, LaneGrouping::Project, &LaneState::default());
        let names = |lanes: &[Lane]| {
            lanes
                .iter()
                .map(|lane| lane.title.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&once), names(&twice));
        // Failed outranks done; the two done columns fall back to name.
        assert_eq!(names(&once), ["urgent", "alpha", "beta"]);

        let state = LaneState {
            order: vec!["h\u{0}pb".into()],
            ..Default::default()
        };
        let ordered = LaneView::build(&fleet, LaneGrouping::Project, &state);
        assert_eq!(names(&ordered), ["beta", "urgent", "alpha"]);
    }

    #[test]
    fn collapsed_and_reordered_state_round_trips() {
        let mut dir = Directory::default();
        put_workspace(&mut dir, workspace("w-a", "pa", "alpha", &[]));
        put_workspace(&mut dir, workspace("w-b", "pb", "beta", &[]));
        put_agent(
            &mut dir,
            tiered(
                agent("a", "w-a", "idle", "2026-10-01T00:00:00Z", None),
                &["alpha"],
            ),
        );
        put_agent(
            &mut dir,
            tiered(
                agent("b", "w-b", "idle", "2026-10-01T00:00:00Z", None),
                &["beta"],
            ),
        );
        let fleet = Fleet {
            labels: None,
            hosts: vec![host("h", dir)],
        };
        let beta = crate::tiers::lane_key(&[Some("beta".into())]);
        let alpha = crate::tiers::lane_key(&[Some("alpha".into())]);
        let state = LaneState {
            order: vec![beta.clone(), alpha.clone()],
            collapsed: BTreeSet::from([beta.clone()]),
            ..Default::default()
        };
        let lanes = LaneView::build(&fleet, LaneGrouping::Label, &state);
        assert_eq!(lanes[0].key, beta);
        assert!(lanes[0].collapsed);
        assert_eq!(lanes[1].key, alpha);
        assert!(!lanes[1].collapsed);

        let again = LaneView::build(&fleet, LaneGrouping::Label, &state);
        assert_eq!(
            lanes.iter().map(|lane| &lane.key).collect::<Vec<_>>(),
            again.iter().map(|lane| &lane.key).collect::<Vec<_>>()
        );
    }
}

#[cfg(test)]
mod arrangement_tests {
    use super::*;

    fn keys(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|key| key.to_string()).collect()
    }

    fn card(agent: &str, bucket: Bucket) -> LaneCard {
        LaneCard {
            host: HostId::new("h"),
            agent_id: agent.into(),
            workspace_id: Some("w".into()),
            workspace_name: "w".into(),
            title: agent.into(),
            provider: "claude".into(),
            model: None,
            updated_at: None,
            bucket,
            attention_reason: None,
            parent: None,
        }
    }

    fn lane_of(cards: Vec<LaneCard>) -> Lane {
        Lane {
            key: "l".into(),
            kind: LaneKind::Other,
            title: "l".into(),
            color: None,
            path: Path::new(),
            hosts: vec![HostId::new("h")],
            cards,
            workspaces: Vec::new(),
            collapsed: false,
        }
    }

    fn lane(key: &str, collapsed: bool) -> Rc<Lane> {
        Rc::new(Lane {
            key: key.into(),
            collapsed,
            ..lane_of(Vec::new())
        })
    }

    #[test]
    fn a_new_lane_goes_right_after_the_one_relabeled_from() {
        let known = keys(&["a", "b", "c", "d"]);
        // The model sorted the new lane to the end, as it does today.
        let current = keys(&["a", "b", "c", "d", "new"]);
        assert_eq!(
            order_with_new_lanes(&known, "b", &current),
            Some(keys(&["a", "b", "new", "c", "d"]))
        );
    }

    #[test]
    fn from_the_last_lane_it_goes_last() {
        let known = keys(&["a", "b"]);
        let current = keys(&["new", "a", "b"]);
        assert_eq!(
            order_with_new_lanes(&known, "b", &current),
            Some(keys(&["a", "b", "new"]))
        );
    }

    #[test]
    fn several_new_lanes_keep_their_order_and_gone_lanes_drop_out() {
        // Moving off the only card of "b" emptied it.
        let known = keys(&["a", "b", "c"]);
        let current = keys(&["a", "x", "c", "y"]);
        assert_eq!(
            order_with_new_lanes(&known, "b", &current),
            Some(keys(&["a", "x", "y", "c"]))
        );
    }

    #[test]
    fn no_new_lane_leaves_the_order_alone() {
        let known = keys(&["a", "b", "c"]);
        assert_eq!(
            order_with_new_lanes(&known, "b", &keys(&["c", "a", "b"])),
            None
        );
    }

    #[test]
    fn under_an_open_card_those_needing_you_come_first_then_running_then_the_rest() {
        let cards = vec![
            card("done", Bucket::Done),
            card("running", Bucket::Running),
            card("open", Bucket::Attention),
            card("failed", Bucket::Failed),
            card("asking", Bucket::NeedsInput),
        ];
        let open = (HostId::new("h"), "open".to_string());
        let lane = lane_of(cards);
        // The lane's own order holds inside each group; the open card is not listed.
        assert_eq!(open_lane_order(&lane, &open), [3, 4, 1, 0]);
    }

    #[test]
    fn only_a_question_or_a_failure_needs_the_user() {
        assert!(needs_user(&card("a", Bucket::NeedsInput)));
        assert!(needs_user(&card("a", Bucket::Failed)));
        for bucket in [Bucket::Running, Bucket::Attention, Bucket::Done] {
            assert!(!needs_user(&card("a", bucket)), "{bucket:?}");
        }
    }

    #[test]
    fn a_subagent_descends_from_its_root_only_inside_its_workspace() {
        let mut child = card("child", Bucket::Done);
        child.parent = Some("root".into());
        let mut grandchild = card("grandchild", Bucket::Done);
        grandchild.parent = Some("child".into());
        let mut stranger = card("stranger", Bucket::Done);
        stranger.parent = Some("root".into());
        stranger.workspace_id = Some("elsewhere".into());
        let lane = lane_of(vec![
            card("root", Bucket::Done),
            child,
            grandchild,
            stranger,
        ]);
        let family = Family::of(&lane);
        assert_eq!(family.root, [true, false, false, true]);
        assert_eq!(family.root_of(2), 0);
        assert_eq!(family.depth(0), 0);
        assert_eq!(family.depth(2), 2);
        // Another workspace's card is its own root, whoever started it.
        assert_eq!(family.root_of(3), 3);
    }

    #[test]
    fn a_cycle_of_parents_hides_no_card() {
        let mut a = card("a", Bucket::Done);
        a.parent = Some("b".into());
        let mut b = card("b", Bucket::Done);
        b.parent = Some("a".into());
        let family = Family::of(&lane_of(vec![a, b]));
        assert!(family.root.iter().any(|root| *root));
    }

    #[test]
    fn a_pinned_workspace_goes_first_and_cards_keep_the_given_order() {
        let mut a = card("a", Bucket::Done);
        a.workspace_id = Some("w1".into());
        let mut b = card("b", Bucket::Done);
        b.workspace_id = Some("w2".into());
        let mut c = card("c", Bucket::Done);
        c.workspace_id = Some("w2".into());
        let lane = lane_of(vec![a, b, c]);
        let nothing = BTreeSet::new();
        assert!(
            group_workspaces(
                &lane,
                &Placement {
                    pinned: &nothing,
                    order: &BTreeMap::new()
                }
            )
            .is_none(),
            "already together, in sort order"
        );
        let pinned = BTreeSet::from([workspace_key(&HostId::new("h"), "w2")]);
        let order = BTreeMap::from([(workspace_key(&HostId::new("h"), "w2"), keys(&["c", "b"]))]);
        let grouped = group_workspaces(
            &lane,
            &Placement {
                pinned: &pinned,
                order: &order,
            },
        )
        .expect("moved");
        let ids: Vec<&str> = grouped.cards.iter().map(|c| c.agent_id.as_str()).collect();
        assert_eq!(ids, ["c", "b", "a"]);
    }

    #[test]
    fn reactive_focus_resolves_hidden_targets_without_revealing_them() {
        let mut lanes = vec![lane("a", false), lane("hidden", true), lane("b", false)];
        assert_eq!(
            visible_focus_lane(&lanes, Some("hidden")).as_deref(),
            Some("b")
        );
        assert_eq!(visible_focus_lane(&lanes, Some("a")).as_deref(), Some("a"));
        assert_eq!(
            visible_focus_lane(&lanes, Some("missing")).as_deref(),
            Some("a")
        );
        assert_eq!(visible_focus_lane(&lanes, None), None);
        Rc::make_mut(&mut lanes[2]).collapsed = true;
        assert_eq!(
            visible_focus_lane(&lanes, Some("hidden")).as_deref(),
            Some("a")
        );
        Rc::make_mut(&mut lanes[0]).collapsed = true;
        assert_eq!(visible_focus_lane(&lanes, Some("hidden")), None);
        assert!(lanes[1].collapsed);
    }

    #[test]
    fn hide_focus_prefers_next_visible_then_previous_and_handles_all_hidden() {
        let mut lanes = vec![
            lane("a", false),
            lane("hidden", true),
            lane("b", false),
            lane("c", false),
        ];
        assert_eq!(next_visible_lane(&lanes, 0).as_deref(), Some("b"));
        assert_eq!(next_visible_lane(&lanes, 3).as_deref(), Some("b"));
        Rc::make_mut(&mut lanes[2]).collapsed = true;
        Rc::make_mut(&mut lanes[3]).collapsed = true;
        assert_eq!(next_visible_lane(&lanes, 3).as_deref(), Some("a"));
        assert_eq!(next_visible_lane(&lanes, 0), None);
    }

    #[test]
    fn an_agent_made_from_a_tier_lane_takes_that_lanes_tiers() {
        let mut lane = lane_of(Vec::new());
        assert_eq!(lane_path(&lane), None, "an Other lane");
        lane.kind = LaneKind::Background;
        assert_eq!(lane_path(&lane), None);
        lane.kind = LaneKind::Unplaced;
        assert_eq!(lane_path(&lane), Some(Path::new()));
        lane.kind = LaneKind::Label;
        lane.path = vec![Some("home".into()), Some("search".into())];
        assert_eq!(lane_path(&lane), Some(lane.path.clone()));
    }
}
