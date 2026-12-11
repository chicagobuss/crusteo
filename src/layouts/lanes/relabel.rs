//! Relabelling from the board: the label pickers, moving cards between
//! lanes by their tiers, and following them there.

use fleet::HostId;
use fleet::tiers::Path;
use std::time::Duration;

use fleet::lanes::{LaneGrouping, order_with_new_lanes};
use gpui_kit::gpui::{App, AppContext, Context, Entity, Window};

use crate::app::store::{LabelBatch, LabelChange};
use crate::widgets::label_picker::{ApplyLabels, ApplyTiers, LabelPicker};

use super::*;

/// What a label picker changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Picking {
    /// One card's agent's lane.
    Card,
    /// The lane of a box's agents in its lane.
    Box,
    /// The box's workspace's own labels, as Paseo's app shows them.
    Workspace,
}

pub(super) struct RelabelPending {
    pub(super) source: String,
    pub(super) host: HostId,
    /// The card relabeled from, followed to its new lane; None for a
    /// workspace relabeled from its box.
    pub(super) agent: Option<String>,
    pub(super) workspace: String,
    /// The agents moved to `tiers`. Empty when the workspace's labels
    /// changed instead.
    pub(super) agents: Vec<String>,
    /// The path the agents move to; None for workspace labels.
    pub(super) tiers: Option<Path>,
    pub(super) progress: placement::Progress,
    pub(super) follow: bool,
    pub(super) token: u64,
    /// Every lane key, in board order, when the relabel began: a lane not
    /// among them is new, and is placed right after `source`.
    pub(super) known: Vec<String>,
}

impl Lanes {
    pub(super) fn label_picker(
        &mut self,
        lane: &str,
        host: &HostId,
        agent: &str,
        workspace: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<LabelPicker> {
        let key = (
            lane.to_string(),
            host.clone(),
            agent.to_string(),
            workspace.to_string(),
        );
        if let Some(picker) = self.label_pickers.get(&key) {
            return picker.clone();
        }
        let picker = self.new_label_picker(
            lane,
            host,
            Some(agent),
            Picking::Card,
            workspace,
            window,
            cx,
        );
        self.label_pickers.insert(key, picker.clone());
        picker
    }

    /// A picker for what `picking` names: `agent`'s card or the box's
    /// agents in `lane`, moved by their tiers (following `agent`'s card when
    /// there is one), or `workspace`'s own labels.
    #[allow(clippy::too_many_arguments)]
    fn new_label_picker(
        &mut self,
        lane: &str,
        host: &HostId,
        agent: Option<&str>,
        picking: Picking,
        workspace: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<LabelPicker> {
        let core = self.core.clone();
        let agent = agent.filter(|_| picking != Picking::Workspace);
        let agents = match picking {
            Picking::Workspace => Vec::new(),
            Picking::Card => self.relabel_targets(lane, host, agent, workspace, cx),
            Picking::Box => self.relabel_targets(lane, host, None, workspace, cx),
        };
        let picker =
            cx.new(|cx| LabelPicker::new(core, host, workspace, agents.clone(), window, cx));
        cx.observe(&picker, |_, _, cx| cx.notify()).detach();
        let job = (
            lane.to_string(),
            host.clone(),
            agent.map(str::to_string),
            workspace.to_string(),
        );
        let (source, host, agent, workspace) = job.clone();
        cx.subscribe(&picker, move |this, _, event: &ApplyLabels, cx| {
            this.start_relabel(
                &source,
                &host,
                agent.as_deref(),
                &workspace,
                event.0.clone(),
                cx,
            );
        })
        .detach();
        let (source, host, agent, workspace) = job;
        cx.subscribe(&picker, move |this, _, event: &ApplyTiers, cx| {
            this.start_retier(
                &source,
                &host,
                agent.as_deref(),
                &workspace,
                &agents,
                event.0.clone(),
                cx,
            );
        })
        .detach();
        picker
    }

    /// Whose tiers a picker changes: the card's agent, or, from a
    /// workspace's box, its agents in that lane.
    fn relabel_targets(
        &self,
        lane: &str,
        host: &HostId,
        agent: Option<&str>,
        workspace: &str,
        cx: &App,
    ) -> Vec<String> {
        if let Some(agent) = agent {
            return vec![agent.to_string()];
        }
        let lanes = self.current_lanes(cx);
        let Some(lane) = lanes.iter().find(|l| l.key == lane) else {
            return Vec::new();
        };
        (lane.cards.iter())
            .filter(|card| &card.host == host && card.workspace_id.as_deref() == Some(workspace))
            .map(|card| card.agent_id.clone())
            .collect()
    }

    /// Opens a workspace box's picker, under its tag button: the
    /// workspace's labels, or ([`Picking::Box`]) the lane of its agents in
    /// `lane`, following `agent`'s card.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_box_picker(
        &mut self,
        lane: &str,
        host: &HostId,
        agent: Option<&str>,
        picking: Picking,
        workspace: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picker = self.new_label_picker(lane, host, agent, picking, workspace, window, cx);
        picker.update(cx, |picker, cx| picker.set_open(true, window, cx));
        // The header shows the picker while it is open.
        cx.observe(&picker, |this, picker, cx| {
            if !picker.read(cx).is_open()
                && this
                    .box_picker
                    .as_ref()
                    .is_some_and(|open| open.picker == picker)
            {
                this.box_picker = None;
                cx.notify();
            }
        })
        .detach();
        self.box_picker = Some(BoxPicker {
            lane: lane.to_string(),
            host: host.clone(),
            workspace: workspace.to_string(),
            picker,
        });
        cx.notify();
    }

    /// Whether a relabel can start now: none is still landing, and the
    /// card has not moved to another workspace since its picker opened.
    fn may_relabel(
        &mut self,
        host: &HostId,
        agent: Option<&str>,
        workspace: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.relabel_pending.is_some() {
            self.core.store.update(cx, |store, cx| {
                store.toast(
                    "Another label update is still in progress. Please try again.",
                    cx,
                )
            });
            return false;
        }
        if let Some(agent) = agent
            && !self
                .core
                .store
                .read(cx)
                .fleet
                .agent(host, agent)
                .is_some_and(|agent| agent.workspace_id.as_deref() == Some(workspace))
        {
            self.core.store.update(cx, |store, cx| store.toast("This card moved to a different workspace. Reopen Relabel to update its labels.", cx));
            return false;
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn pend(
        &mut self,
        source: &str,
        host: &HostId,
        agent: Option<&str>,
        workspace: &str,
        agents: &[String],
        tiers: Option<Path>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.next_relabel += 1;
        let token = self.next_relabel;
        let known = self
            .current_lanes(cx)
            .iter()
            .map(|lane| lane.key.clone())
            .collect();
        self.relabel_pending = Some(RelabelPending {
            known,
            source: source.into(),
            host: host.clone(),
            agent: agent.map(str::to_string),
            workspace: workspace.into(),
            agents: agents.to_vec(),
            tiers,
            progress: placement::Progress::Writing,
            follow: self.core.nav.read(cx).follow_relabel,
            token,
        });
        token
    }

    /// Changes a workspace's labels, from a box with no agents in its lane.
    fn start_relabel(
        &mut self,
        source: &str,
        host: &HostId,
        agent: Option<&str>,
        workspace: &str,
        changes: Vec<LabelChange>,
        cx: &mut Context<Self>,
    ) {
        if !self.may_relabel(host, agent, workspace, cx) {
            return;
        }
        let token = self.pend(source, host, agent, workspace, &[], None, cx);
        let task = (self.core.store.read(cx)).set_workspace_labels(host, workspace, changes, cx);
        cx.spawn(async move |this, cx| {
            let batch = task.await;
            let _ = this.update(cx, |this, cx| this.label_batch_done(token, batch, cx));
        })
        .detach();
        cx.notify();
    }

    /// Moves `agents` to the lane of `path`.
    #[allow(clippy::too_many_arguments)]
    fn start_retier(
        &mut self,
        source: &str,
        host: &HostId,
        agent: Option<&str>,
        workspace: &str,
        agents: &[String],
        path: Path,
        cx: &mut Context<Self>,
    ) {
        if !self.may_relabel(host, agent, workspace, cx) {
            return;
        }
        let token = self.pend(
            source,
            host,
            agent,
            workspace,
            agents,
            Some(path.clone()),
            cx,
        );
        let task = (self.core.store.read(cx)).set_tiers(host, agents, &path, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let batch = LabelBatch {
                applied: Vec::new(),
                error: result.err(),
            };
            let _ = this.update(cx, |this, cx| this.label_batch_done(token, batch, cx));
        })
        .detach();
        cx.notify();
    }

    fn label_batch_done(&mut self, token: u64, batch: LabelBatch, cx: &mut Context<Self>) {
        let Some(job) = &mut self.relabel_pending else {
            return;
        };
        if job.token != token {
            return;
        }
        job.progress = placement::Progress::Acknowledged(batch.applied);
        // A write that failed has nothing to wait for.
        let failed = batch.error.is_some();
        if let Some(error) = batch.error {
            self.core
                .store
                .update(cx, |store, cx| store.toast(error, cx));
        }
        self.finish_relabel(failed, cx);
        if self.relabel_pending.is_some() {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(10))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this
                        .relabel_pending
                        .as_ref()
                        .is_some_and(|job| job.token == token)
                    {
                        this.core.store.update(cx, |store, cx| {
                            store.toast(
                                "Labels were acknowledged, but the change has not arrived yet.",
                                cx,
                            )
                        });
                        this.finish_relabel(true, cx);
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub(super) fn finish_relabel(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(job) = &self.relabel_pending else {
            return;
        };
        let store = self.core.store.read(cx);
        let landed = match &job.tiers {
            None => {
                let labels = (store.fleet.workspace(&job.host, &job.workspace))
                    .map(|workspace| workspace.labels.as_slice());
                job.progress.can_finish(labels, force)
            }
            // Every agent at its new path; one gone meanwhile has nothing
            // to wait for.
            Some(path) => {
                matches!(job.progress, placement::Progress::Acknowledged(_))
                    && (force
                        || job.agents.iter().all(|agent| {
                            (store.fleet.agent(&job.host, agent))
                                .is_none_or(|found| fleet::tiers::path(&found.labels) == *path)
                        }))
            }
        };
        if !landed {
            return;
        }
        let job = self.relabel_pending.take().unwrap();
        self.place_new_lanes(&job.known, &job.source, cx);
        let Some(job_agent) = job.agent.clone() else {
            // A workspace relabeled from its box has no card to follow.
            self.reconcile_expansions(None, cx);
            self.reconcile_view(false, cx);
            self.sync_pins(cx);
            cx.notify();
            return;
        };
        let lanes = self.current_lanes(cx);
        // Grouped by label, the card went to its new path's lane.
        let label_grouping = self.core.nav.read(cx).lane_grouping == LaneGrouping::Label;
        let target = (job.tiers.as_ref())
            .filter(|_| label_grouping)
            .map(|path| fleet::tiers::lane_key(path));
        let destination = placement::destination(
            &lanes,
            &job.source,
            &job.host,
            &job_agent,
            target.as_deref(),
        );
        let agent = (job.host.clone(), job_agent);
        let was_expanded = self.expanded.values().any(|pair| pair == &agent);
        let requested = destination
            .filter(|_| was_expanded)
            .map(|index| (&agent, lanes[index].key.as_str()));
        self.reconcile_expansions(requested, cx);
        if let Some(index) = destination.filter(|_| was_expanded) {
            let lane = &lanes[index];
            if job.follow {
                self.focused_lane = Some(lane.key.clone());
                self.focused_agent = Some(agent.clone());
                self.focused_row = None;
                self.reveal_lane(&lane.key, cx);
            }
        }
        let preferred = destination
            .filter(|_| was_expanded && self.focused_agent.as_ref() == Some(&agent))
            .map(|index| lanes[index].key.as_str());
        self.reconcile_view_at(job.follow, preferred, cx);
        self.sync_pins(cx);
        cx.notify();
    }

    /// Lanes a relabel created appear right after the lane it was made from,
    /// rather than wherever a new lane sorts, once the user has arranged
    /// the board: this fixes its order as it stands, as moving a lane by
    /// hand does. Unarranged, lanes keep sorting by their tiers.
    fn place_new_lanes(&mut self, known: &[String], source: &str, cx: &mut Context<Self>) {
        if self.core.nav.read(cx).lane_order.is_empty() {
            return;
        }
        let current: Vec<String> = self
            .current_lanes(cx)
            .iter()
            .map(|lane| lane.key.clone())
            .collect();
        let Some(order) = order_with_new_lanes(known, source, &current) else {
            return;
        };
        // A new lane in another band goes to that band, not beside the lane
        // it came from.
        let new: Vec<&str> = (current.iter())
            .filter(|key| !known.contains(key))
            .map(String::as_str)
            .collect();
        let order = fleet::bands::regroup(&order, &new);
        self.core.nav.update(cx, |nav, cx| {
            nav.lane_order = order;
            nav.save();
            cx.notify();
        });
    }
}
