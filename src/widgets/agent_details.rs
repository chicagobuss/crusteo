//! An agent's details: everything known about it in one popover, opened from
//! where a card or a popped-out window says where the agent is. What it runs
//! on, where it works, the other agents in its workspace, how old it is and
//! how full its context, each value with a button that copies it.

use fleet::{Bucket, HostId};
use gpui_kit::base::{Disableable as _, Selectable as _};
use gpui_kit::component::{
    Icon, Sizable,
    button::{Button, ButtonVariants},
    popover::Popover,
    tooltip::Tooltip,
};
use gpui_kit::gpui::{
    Anchor, AnyElement, App, AppContext, Bounds, ClipboardItem, Context, CursorStyle, ElementId,
    Entity, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyBinding, NoAction,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div,
    point, px, rgb, size as extent,
};
use gpui_kit::prelude::FluentBuilder;

use crate::app::Core;
use crate::app::store::LabelChange;
use crate::theme::{palette, size};
use crate::widgets::agent_rename::{AgentRename, RenameDone};
use crate::widgets::label_picker::{ApplyLabels, LabelPicker};

const RENAMING: &str = "RenamingInDetails";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(key_bindings());
}

/// The popover takes these as "close", space too where bindings come before
/// typing, as on macOS; while a name is edited they are the field's.
fn key_bindings() -> [KeyBinding; 3] {
    ["enter", "space", "escape"].map(|key| KeyBinding::new(key, NoAction, Some(RENAMING)))
}

/// The popover's width.
pub const WIDTH: f32 = 380.;
const OTHER_ROW_HEIGHT: f32 = 24.;
/// The most the list of the workspace's other agents grows to before it
/// scrolls, so a busy workspace does not make the popover tall: five and a
/// half rows, the half row saying there are more.
pub const OTHERS_MAX_HEIGHT: f32 = OTHER_ROW_HEIGHT * 5.5;
const KEY_WIDTH: f32 = 112.;
/// The most a workspace's other agent's lane takes of its row.
const OTHER_LANE_MAX_WIDTH: f32 = 140.;

/// What the popover says about one agent.
#[derive(Debug, Clone, PartialEq)]
pub struct Details {
    pub id: String,
    pub title: String,
    pub bucket: Bucket,
    pub host: String,
    pub workspace: Option<String>,
    pub workspace_id: Option<String>,
    pub directory: Option<String>,
    pub branch: Option<String>,
    /// "provider · model".
    pub model: String,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub context: Option<f64>,
    pub cli: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub turn_started_at: Option<String>,
    pub last_error: Option<String>,
    /// Its own labels, tiers first.
    pub labels: Vec<String>,
    /// Its workspace's Paseo labels.
    pub workspace_labels: Vec<String>,
    /// Whether its host takes changes to them.
    pub workspace_labels_editable: bool,
    /// The agent that started it, as (id, title).
    pub parent: Option<(String, String)>,
    pub others: Vec<Other>,
    pub resume: Option<String>,
}

/// Another agent in the same workspace.
#[derive(Debug, Clone, PartialEq)]
pub struct Other {
    pub id: String,
    pub title: String,
    pub bucket: Bucket,
    pub updated_at: Option<String>,
    /// Started by the agent the popover is about.
    pub child: bool,
    /// Where it is when that is another lane than this agent's, so going to
    /// it is no surprise.
    pub lane: Option<OtherLane>,
}

/// Another lane a workspace's agent is in.
#[derive(Debug, Clone, PartialEq)]
pub struct OtherLane {
    /// Its path, `work › infra`, or "unplaced".
    pub title: String,
    /// Its t1's colour when its t1 is not this agent's: across the board.
    pub color: Option<String>,
}

/// Where an agent at `theirs` is, as seen from one at `ours`: nothing in
/// the same lane.
fn other_lane(
    fleet: &fleet::Fleet,
    ours: &fleet::tiers::Path,
    theirs: &fleet::tiers::Path,
) -> Option<OtherLane> {
    if ours == theirs {
        return None;
    }
    let title = match theirs.is_empty() {
        true => "unplaced".to_string(),
        false => fleet::tiers::title(theirs),
    };
    let color = (ours.first() != theirs.first())
        .then(|| theirs.first().cloned().flatten())
        .flatten()
        .map(|t1| fleet::tiers::style(fleet, &t1).color);
    Some(OtherLane { title, color })
}

/// The details of `agent` on `host`, if that host knows it.
pub fn gather(fleet: &fleet::Fleet, host: &HostId, agent: &str) -> Option<Details> {
    let record = fleet.agent(host, agent)?;
    let workspace = (record.workspace_id.as_deref()).and_then(|id| fleet.workspace(host, id));
    let raw = &record.raw;
    let text = |value: &serde_json::Value| {
        value
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string)
    };
    let directory = Some(record.cwd.clone())
        .filter(|cwd| !cwd.trim().is_empty())
        .or_else(|| workspace.map(|w| w.directory().to_string()))
        .filter(|dir| !dir.trim().is_empty());
    let mode = text(&raw["currentModeId"]).map(|id| {
        (raw["availableModes"].as_array().into_iter().flatten())
            .find(|mode| mode["id"].as_str() == Some(id.as_str()))
            .and_then(|mode| text(&mode["label"]))
            .unwrap_or(id)
    });
    let cli = text(&raw["cli"]["version"]).map(|version| {
        if raw["cli"]["newerInstalled"].as_bool() == Some(true) {
            format!("{version} (a newer one is installed)")
        } else {
            version
        }
    });
    let labels = (fleet::tiers::shown(&record.labels).into_iter())
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    let workspace_labels = (workspace.into_iter())
        .flat_map(|w| &w.labels)
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    let parent = record.parent_agent_id.clone().map(|id| {
        let title = fleet
            .agent(host, &id)
            .map_or_else(|| "its parent".to_string(), |parent| parent.display_title());
        (id, title)
    });
    let ours = fleet::tiers::path(&record.labels);
    let mut others: Vec<Other> = match (fleet.host(host), record.workspace_id.as_deref()) {
        (Some(on), Some(workspace_id)) => (on.directory.agents.values())
            .filter(|other| other.id != record.id && other.archived_at.is_none())
            .filter(|other| other.workspace_id.as_deref() == Some(workspace_id))
            .map(|other| Other {
                id: other.id.clone(),
                title: other.display_title(),
                bucket: other.bucket(),
                updated_at: other.activity_at().map(str::to_string),
                child: other.parent_agent_id.as_deref() == Some(record.id.as_str()),
                lane: other_lane(fleet, &ours, &fleet::tiers::path(&other.labels)),
            })
            .collect(),
        _ => Vec::new(),
    };
    // Those that want you first, as the lists sort them; then the newest.
    let rank = |bucket: Bucket| Bucket::GROUP_ORDER.iter().position(|b| *b == bucket);
    others.sort_by(|a, b| {
        (rank(a.bucket).cmp(&rank(b.bucket)))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.title.cmp(&b.title))
    });
    Some(Details {
        id: record.id.clone(),
        title: record.display_title(),
        bucket: record.bucket(),
        host: fleet.host_name(host).to_string(),
        workspace: workspace.map(|w| w.title.clone().unwrap_or_else(|| w.name.clone())),
        workspace_id: record.workspace_id.clone(),
        directory,
        branch: workspace.and_then(|w| w.branch()).map(str::to_string),
        model: match record.model_label() {
            Some(model) => format!("{} · {model}", record.provider_id()),
            None => record.provider_id().to_string(),
        },
        effort: text(&raw["effectiveThinkingOptionId"]).or_else(|| text(&raw["thinkingOptionId"])),
        mode,
        context: record.context_percent(),
        cli,
        created_at: record.created_at.clone(),
        updated_at: record.activity_at().map(str::to_string),
        turn_started_at: text(&raw["activeTurn"]["startedAt"]),
        last_error: text(&raw["lastError"]),
        labels,
        workspace_labels,
        workspace_labels_editable: (fleet.host(host)).is_some_and(|h| h.has("workspaceLabels")),
        parent,
        others,
        resume: record.resume_command(),
    })
}

/// Everything in `details` as plain lines, for "Copy all details": full
/// paths and ids, and times as the daemon gives them, not "3d ago".
pub fn as_text(details: &Details) -> String {
    let mut lines = vec![
        format!("Agent: {}", details.title),
        format!("State: {}", details.bucket.label()),
        format!("Host: {}", details.host),
    ];
    let mut add = |name: &str, value: Option<&str>| {
        if let Some(value) = value {
            lines.push(format!("{name}: {value}"));
        }
    };
    add("Paseo workspace", details.workspace.as_deref());
    let workspace_labels = details.workspace_labels.join(", ");
    add(
        "Workspace labels",
        Some(workspace_labels.as_str()).filter(|labels| !labels.is_empty()),
    );
    add("Working directory", details.directory.as_deref());
    add("Branch", details.branch.as_deref());
    add("Model", Some(&details.model));
    add("Effort", details.effort.as_deref());
    add("Mode", details.mode.as_deref());
    let context = details.context.map(|full| format!("{full:.0}% full"));
    add("Context", context.as_deref());
    add("CLI", details.cli.as_deref());
    add("Created", details.created_at.as_deref());
    add("Last active", details.updated_at.as_deref());
    add("Last error", details.last_error.as_deref());
    let labels = details.labels.join(", ");
    add(
        "Labels",
        Some(&labels)
            .filter(|labels| !labels.is_empty())
            .map(|l| l.as_str()),
    );
    let parent = (details.parent.as_ref()).map(|(id, title)| format!("{title} ({id})"));
    add("Started by", parent.as_deref());
    add("Agent id", Some(&details.id));
    add("Paseo workspace id", details.workspace_id.as_deref());
    add("Resume", details.resume.as_deref());
    lines.join("\n")
}

/// "6m ago" for an ISO time, or nothing for one that does not parse.
fn ago(iso: Option<&str>) -> Option<String> {
    iso.map(fleet::clock::time_ago)
        .filter(|ago| !ago.is_empty())
}

/// `trigger`, which opens the details of `agent` on `host` in a popover
/// hanging from `anchor`.
pub fn popover(
    id: impl Into<ElementId>,
    core: &Core,
    host: &HostId,
    agent: &str,
    anchor: Anchor,
    trigger: Button,
) -> Popover {
    let (core, host, agent) = (core.clone(), host.clone(), agent.to_string());
    Popover::new(id)
        .anchor(anchor)
        .p(px(0.))
        .trigger(trigger)
        .content(move |state, window, cx| {
            let focus = state.focus_handle(cx);
            let popup = cx.entity().downgrade();
            let dismiss = std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
                if let Some(popup) = popup.upgrade() {
                    popup.update(cx, |popup, cx| popup.dismiss(window, cx));
                }
            });
            let details = gather(&core.store.read(cx).fleet, &host, &agent);
            match details {
                Some(details) => body(&core, &host, details, dismiss, &focus, window, cx),
                None => div()
                    .w(px(WIDTH))
                    .p(px(12.))
                    .text_size(size::sm())
                    .text_color(palette().muted)
                    .child("This agent is no longer on its host.")
                    .into_any_element(),
            }
        })
}

type Dismiss = std::rc::Rc<dyn Fn(&mut Window, &mut App)>;

fn body(
    core: &Core,
    host: &HostId,
    details: Details,
    dismiss: Dismiss,
    popover: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let p = palette();
    let header = div()
        .flex()
        .items_center()
        .gap(px(8.))
        .px(px(12.))
        .py(px(10.))
        .border_b_1()
        .border_color(p.border)
        .child(crate::ui::agent_dot(details.bucket))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_color(p.foreground)
                .child(details.title.clone()),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(size::sm())
                .text_color(p.muted)
                .child(match ago(details.turn_started_at.as_deref()) {
                    Some(since) if details.bucket == Bucket::Running => {
                        format!("Working, started {since}")
                    }
                    _ => details.bucket.label().to_string(),
                }),
        );

    let mut where_ = section("Where");
    if let (Some(workspace), Some(id)) = (&details.workspace, &details.workspace_id) {
        where_ = where_.child(workspace_name(
            core, host, id, workspace, popover, window, cx,
        ));
        let labels = workspace_labels(core, host, id, &details, popover, window, cx);
        where_ = where_.children(labels);
    }
    if let Some(directory) = &details.directory {
        let shown = crate::layouts::lanes::tilde(directory);
        where_ = where_.child(fact(
            core,
            "Working directory",
            &shown,
            Some(directory),
            true,
        ));
    }
    if let Some(branch) = &details.branch {
        where_ = where_.child(fact(core, "Branch", branch, Some(branch), true));
    }
    where_ = where_.child(fact(core, "Host", &details.host, None, false));

    let others = others(core, host, &details, dismiss.clone());

    let mut runs = section("Runs on").child(fact(core, "Model", &details.model, None, false));
    if let Some(effort) = &details.effort {
        runs = runs.child(fact(core, "Effort", effort, None, false));
    }
    if let Some(mode) = &details.mode {
        runs = runs.child(fact(core, "Mode", mode, None, false));
    }
    if let Some(full) = details.context {
        runs = runs.child(row("Context", context_meter(full)));
    }
    if let Some(cli) = &details.cli {
        runs = runs.child(fact(core, "CLI", cli, None, false));
    }

    let mut timeline = section("Timeline");
    if let Some(created) = ago(details.created_at.as_deref()) {
        timeline = timeline.child(fact(core, "Created", &created, None, false));
    }
    if let Some(active) = ago(details.updated_at.as_deref()) {
        timeline = timeline.child(fact(core, "Last active", &active, None, false));
    }
    if let Some(error) = &details.last_error {
        timeline = timeline.child(row(
            "Last error",
            div()
                .text_color(p.status_danger)
                .child(error.clone())
                .into_any_element(),
        ));
    }
    if let Some((id, title)) = &details.parent {
        timeline = timeline.child(row(
            "Started by",
            agent_link(core, host, id, title, dismiss.clone()),
        ));
    }
    timeline = timeline.child(row(
        "Labels",
        div()
            .text_color(if details.labels.is_empty() {
                p.muted
            } else {
                p.foreground
            })
            .child(if details.labels.is_empty() {
                "No labels".to_string()
            } else {
                details.labels.join(", ")
            })
            .into_any_element(),
    ));
    timeline = timeline.child(id_fact(core, &details.id));

    let all = as_text(&details);
    let footer = div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(6.))
        .px(px(12.))
        .py(px(8.))
        .bg(p.surface1)
        .when_some(details.resume.clone(), |footer, resume| {
            footer.child(copy_button(
                core,
                "agent-details-copy-resume",
                "Copy resume command",
                "resume command",
                resume,
            ))
        })
        .child(copy_button(
            core,
            "agent-details-copy-all",
            "Copy all details",
            "the agent's details",
            all,
        ));

    div()
        .id("agent-details")
        .w(px(WIDTH))
        // The label editor open in it can make it taller than the window.
        .max_h(window.viewport_size().height - px(48.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .text_size(size::base())
        .child(header)
        .child(where_)
        .child(others)
        .child(runs)
        .child(timeline)
        .child(footer)
        .into_any_element()
}

/// The workspace's name, which a click renames in place, as a click on an
/// agent's title does.
fn workspace_name(
    core: &Core,
    host: &HostId,
    workspace: &str,
    name: &String,
    popover: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    const FACT: &str = "Paseo workspace";
    let p = palette();
    let key = format!("agent-details-workspace-name-{}-{workspace}", host.as_str());
    let state = window.use_keyed_state(SharedString::from(key), cx, |_, _| WorkspaceName {
        rename: None,
        popover: popover.clone(),
    });
    if let Some((editor, _)) = &state.read(cx).rename {
        let (shown, left) = (editor.clone(), editor.clone());
        let field = div()
            .flex_1()
            .min_w(px(0.))
            .flex()
            .key_context(RENAMING)
            // A click outside the popover takes the field away before it
            // hears that it lost focus, which is what saves elsewhere.
            .on_mouse_down_out(move |_, _, cx| left.update(cx, |editor, cx| editor.save(cx)))
            .child(shown);
        return fact_with(core, FACT, field.into_any_element(), None);
    }
    let (editor_core, host, workspace) = (core.clone(), host.clone(), workspace.to_string());
    let shown = div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .child(
            div()
                .id("agent-details-workspace-name")
                .min_w(px(0.))
                .px(px(4.))
                .mx(px(-4.))
                .rounded(px(4.))
                .text_color(p.foreground)
                .cursor(CursorStyle::IBeam)
                .hover(move |name| name.bg(p.surface3))
                .child(name.clone())
                .tooltip(|window, cx| Tooltip::new("Rename workspace").build(window, cx))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    state.update(cx, |state, cx| {
                        state.start(&editor_core, &host, &workspace, window, cx)
                    });
                }),
        )
        .into_any_element();
    fact_with(core, FACT, shown, Some(name))
}

/// The editor of a workspace's name in the popover, while it is being
/// renamed.
struct WorkspaceName {
    rename: Option<(Entity<AgentRename>, Subscription)>,
    /// The popover's, which focus goes back to after Enter or Escape, so the
    /// next Escape closes it.
    popover: FocusHandle,
}

impl WorkspaceName {
    fn start(
        &mut self,
        core: &Core,
        host: &HostId,
        workspace: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = cx.new(|cx| AgentRename::workspace(core, host, workspace, window, cx));
        let done = cx.subscribe_in(
            &editor,
            window,
            |this, editor, _: &RenameDone, window, cx| {
                if editor.focus_handle(cx).is_focused(window) {
                    window.focus(&this.popover, cx);
                }
                this.rename = None;
                cx.notify();
            },
        );
        self.rename = Some((editor, done));
        cx.notify();
    }
}

/// The workspace's labels, and where its host takes changes, a button that
/// opens their editor under them. On a host that takes none, nothing when
/// there are none.
fn workspace_labels(
    core: &Core,
    host: &HostId,
    workspace: &str,
    details: &Details,
    popover: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let p = palette();
    let none = details.workspace_labels.is_empty();
    if none && !details.workspace_labels_editable {
        return None;
    }
    let shown = div()
        .flex_1()
        .min_w(px(0.))
        .text_color(if none { p.muted } else { p.foreground })
        .child(if none {
            "None".to_string()
        } else {
            details.workspace_labels.join(", ")
        });
    if !details.workspace_labels_editable {
        return Some(row("Workspace labels", shown.into_any_element()));
    }
    let key = SharedString::from(format!(
        "agent-details-workspace-labels-{}-{workspace}",
        host.as_str()
    ));
    let editor = window.use_keyed_state(key, cx, |_, cx| {
        WorkspaceLabels::new(core, host, workspace, popover.clone(), cx)
    });
    let (picker, writing) = {
        let editor = editor.read(cx);
        (editor.picker.clone(), editor.writing)
    };
    let open = picker.as_ref().is_some_and(|p| p.read(cx).is_open());
    let edit = Button::new("agent-details-edit-workspace-labels")
        .icon(Icon::empty().path("icons/tag.svg"))
        .ghost()
        .xsmall()
        .selected(open)
        .disabled(writing)
        .tooltip("Edit the workspace's labels")
        .accessibility_label("Edit the workspace's labels")
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            editor.update(cx, |editor, cx| editor.toggle(window, cx));
        });
    let line = row(
        "Workspace labels",
        div()
            .flex()
            .items_start()
            .gap(px(4.))
            .child(shown)
            .child(edit)
            .into_any_element(),
    );
    let Some(picker) = picker.filter(|_| open) else {
        return Some(line);
    };
    Some(
        div()
            .flex()
            .flex_col()
            .child(line)
            // Boxed, so where the editor ends is plain among the rows.
            .child(
                div()
                    .mt(px(2.))
                    .mb(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(p.surface4)
                    .child(picker),
            )
            .into_any_element(),
    )
}

/// The editor of a workspace's labels in the popover, kept while it shows.
/// Its picker is made the first time it opens.
struct WorkspaceLabels {
    core: Core,
    host: HostId,
    workspace: String,
    picker: Option<Entity<LabelPicker>>,
    /// A change sent and not yet answered: the picker would offer the
    /// labels from before it.
    writing: bool,
    /// The popover's, which focus goes back to once the editor closes, so
    /// Escape still reaches it.
    popover: FocusHandle,
    _watching: Vec<Subscription>,
}

impl WorkspaceLabels {
    fn new(
        core: &Core,
        host: &HostId,
        workspace: &str,
        popover: FocusHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            core: core.clone(),
            host: host.clone(),
            workspace: workspace.to_string(),
            picker: None,
            writing: false,
            popover,
            // So the row shows the labels once the host has them.
            _watching: vec![cx.observe(&core.store, |_, _, cx| cx.notify())],
        }
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picker = match &self.picker {
            Some(picker) => picker.clone(),
            None => self.make_picker(window, cx),
        };
        let open = !picker.read(cx).is_open();
        picker.update(cx, |picker, cx| picker.set_open(open, window, cx));
    }

    fn make_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<LabelPicker> {
        let (core, host, workspace) =
            (self.core.clone(), self.host.clone(), self.workspace.clone());
        let picker = cx
            .new(|cx| LabelPicker::new(core, &host, &workspace, Vec::new(), window, cx).embedded());
        picker.update(cx, |picker, cx| {
            // The section's padding and the box's border.
            let room = extent(px(WIDTH - 26.), px(360.));
            picker.set_bounds(Bounds::new(point(px(0.), px(0.)), room), cx)
        });
        let mut was_open = false;
        let closed = cx.observe_in(&picker, window, move |this, picker, window, cx| {
            let open = picker.read(cx).is_open();
            if was_open && !open {
                window.focus(&this.popover, cx);
            }
            was_open = open;
            cx.notify();
        });
        let applied = cx.subscribe(&picker, |this, _, event: &ApplyLabels, cx| {
            this.apply(event.0.clone(), cx)
        });
        self._watching.extend([closed, applied]);
        self.picker = Some(picker.clone());
        picker
    }

    fn apply(&mut self, changes: Vec<LabelChange>, cx: &mut Context<Self>) {
        let store = self.core.store.clone();
        let task = (store.read(cx)).set_workspace_labels(&self.host, &self.workspace, changes, cx);
        self.writing = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let batch = task.await;
            if let Some(error) = batch.error {
                store.update(cx, |store, cx| store.toast(error, cx));
            }
            let _ = this.update(cx, |this, cx| {
                this.writing = false;
                cx.notify();
            });
        })
        .detach();
    }
}

/// The other agents in its workspace, each a link to it, in a list that
/// scrolls once it is [`OTHERS_MAX_HEIGHT`] tall.
fn others(core: &Core, host: &HostId, details: &Details, dismiss: Dismiss) -> AnyElement {
    let p = palette();
    let count = details.others.len();
    let heading = match count {
        0 => "Same workspace".to_string(),
        1 => "Same workspace · 1 other".to_string(),
        n => format!("Same workspace · {n} others"),
    };
    let list = if count == 0 {
        div()
            .text_size(size::sm())
            .text_color(p.muted)
            .child(if details.workspace_id.is_some() {
                "No other agents in this workspace"
            } else {
                "Not in a workspace"
            })
            .into_any_element()
    } else {
        div()
            .id("agent-details-others")
            .max_h(px(OTHERS_MAX_HEIGHT))
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .mx(px(-6.))
            .flex()
            .flex_col()
            .children(details.others.iter().map(|other| {
                let (core, host, id) = (core.clone(), host.clone(), other.id.clone());
                let dismiss = dismiss.clone();
                let when = match other.bucket {
                    Bucket::Done => ago(other.updated_at.as_deref()).unwrap_or_default(),
                    bucket => bucket.label().to_string(),
                };
                div()
                    .id(SharedString::from(format!(
                        "agent-details-other-{}",
                        other.id
                    )))
                    .flex_shrink_0()
                    .h(px(OTHER_ROW_HEIGHT))
                    .px(px(6.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .hover(move |row| row.bg(p.surface2))
                    .child(crate::ui::agent_dot(other.bucket))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(p.foreground)
                            .child(if other.child {
                                format!("↳ {}", other.title)
                            } else {
                                other.title.clone()
                            }),
                    )
                    // In another lane: which, in its t1's colour when that is
                    // another t1 too, the far side of the board.
                    .when_some(other.lane.clone(), |row, lane| {
                        let color = (lane.color.as_deref())
                            .and_then(crate::theme::lane_swatch_named)
                            .map(|swatch| rgb(crate::theme::LANE_COLORS[swatch].1));
                        row.child(
                            div()
                                .max_w(px(OTHER_LANE_MAX_WIDTH))
                                .min_w(px(0.))
                                .truncate()
                                .text_size(size::sm())
                                .text_color(color.unwrap_or(p.muted))
                                .child(lane.title),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(size::sm())
                            .text_color(p.muted)
                            .child(when),
                    )
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        dismiss(window, cx);
                        core.open_agent(&host, &id, cx);
                    })
            }))
            .into_any_element()
    };
    section(&heading).child(list).into_any_element()
}

fn section(heading: &str) -> gpui_kit::gpui::Div {
    let p = palette();
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .px(px(12.))
        .py(px(8.))
        .border_b_1()
        .border_color(p.border)
        .child(
            div()
                .text_size(size::sm())
                .text_color(p.extra_muted)
                .pb(px(2.))
                .child(heading.to_string()),
        )
}

/// A "name  value" line.
fn row(name: &str, value: AnyElement) -> AnyElement {
    let p = palette();
    div()
        .flex()
        .items_start()
        .gap(px(10.))
        .min_h(px(22.))
        .child(
            div()
                .flex_shrink_0()
                .w(px(KEY_WIDTH))
                .pt(px(2.))
                .text_size(size::sm())
                .text_color(p.muted)
                .child(name.to_string()),
        )
        .child(div().flex_1().min_w(px(0.)).pt(px(1.)).child(value))
        .into_any_element()
}

/// A line whose value `shown` copies `copy` (when given) with a button
/// beside it; `mono` for paths and ids.
fn fact(core: &Core, name: &str, shown: &str, copy: Option<&String>, mono: bool) -> AnyElement {
    let p = palette();
    let shown = div()
        .flex_1()
        .min_w(px(0.))
        .text_color(p.foreground)
        .when(mono, |value| {
            value
                .font_family(crate::theme::mono_font())
                .text_size(size::code())
        })
        .child(shown.to_string())
        .into_any_element();
    fact_with(core, name, shown, copy)
}

/// The agent's id on one line, fading out at the right edge rather than
/// wrapping mid-id; hovering shows it whole, and its button copies it.
fn id_fact(core: &Core, id: &str) -> AnyElement {
    let p = palette();
    let full = SharedString::from(id.to_string());
    let shown = div()
        .id("agent-details-id")
        .flex_1()
        .min_w(px(0.))
        .relative()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_color(p.foreground)
        .font_family(crate::theme::mono_font())
        .text_size(size::code())
        .child(full.clone())
        .child(
            // The popover's own background, from clear to solid.
            div().absolute().top_0().bottom_0().right_0().w(px(28.)).bg(
                gpui_kit::gpui::linear_gradient(
                    90.,
                    gpui_kit::gpui::linear_color_stop(p.surface1.opacity(0.), 0.),
                    gpui_kit::gpui::linear_color_stop(p.surface1, 1.),
                ),
            ),
        )
        .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
        .into_any_element();
    fact_with(core, "Agent id", shown, Some(&id.to_string()))
}

/// A line showing `shown`, with a button beside it copying `copy` when given.
fn fact_with(core: &Core, name: &str, shown: AnyElement, copy: Option<&String>) -> AnyElement {
    let value = div()
        .flex()
        .items_start()
        .gap(px(4.))
        .child(shown)
        .when_some(copy.cloned(), |value, text| {
            let what = name.to_lowercase();
            let store = core.store.clone();
            value.child(
                Button::new(SharedString::from(format!("agent-details-copy-{what}")))
                    .icon(Icon::empty().path("icons/copy.svg"))
                    .ghost()
                    .xsmall()
                    .tooltip(format!("Copy the {what}"))
                    .accessibility_label(format!("Copy the {what}"))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                        store.update(cx, |store, cx| {
                            store.toast(format!("Copied the {what}"), cx)
                        });
                    }),
            )
        });
    row(name, value.into_any_element())
}

fn copy_button(core: &Core, id: &'static str, label: &str, what: &str, text: String) -> Button {
    let store = core.store.clone();
    let what = what.to_string();
    Button::new(id)
        .label(label.to_string())
        .ghost()
        .xsmall()
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
            store.update(cx, |store, cx| store.toast(format!("Copied {what}"), cx));
        })
}

/// How full its context is, amber from 80% and red from 90% as the composer
/// shows it.
fn context_meter(full: f64) -> AnyElement {
    let p = palette();
    let color = if full >= 90. {
        p.status_danger
    } else if full >= 80. {
        p.status_warning
    } else {
        p.accent
    };
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .h(px(6.))
                .rounded(px(3.))
                .bg(p.surface3)
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(gpui_kit::gpui::relative((full / 100.) as f32))
                        .bg(color),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(size::sm())
                .text_color(p.foreground)
                .child(format!("{full:.0}% full")),
        )
        .into_any_element()
}

/// An agent's title that shows it when clicked.
fn agent_link(core: &Core, host: &HostId, id: &str, title: &str, dismiss: Dismiss) -> AnyElement {
    let p = palette();
    let (core, host, target) = (core.clone(), host.clone(), id.to_string());
    div()
        .id(SharedString::from(format!("agent-details-link-{id}")))
        .text_color(p.accent_bright)
        .cursor_pointer()
        .child(title.to_string())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            dismiss(window, cx);
            core.open_agent(&host, &target, cx);
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fleet_with(agents: Vec<serde_json::Value>) -> (fleet::Fleet, HostId) {
        let mut fleet = fleet::Fleet::new([fleet::HostConfig {
            name: "buildbox".into(),
            ..Default::default()
        }]);
        let host = HostId::new("buildbox");
        let directory = &mut fleet.host_mut(&host).unwrap().directory;
        directory.workspaces.insert(
            "w1".into(),
            fleet::Workspace {
                id: "w1".into(),
                name: "shop-checkout".into(),
                project_root_path: "/home/sam/code/shop".into(),
                labels: vec!["payments".into()],
                ..Default::default()
            },
        );
        for agent in agents {
            let agent = fleet::Agent::from_value(agent).unwrap();
            directory.agents.insert(agent.id.clone(), agent);
        }
        (fleet, host)
    }

    #[test]
    fn keys_in_a_field_of_the_popover_do_not_close_it() {
        use gpui_kit::base::actions::{Cancel, Confirm};
        use gpui_kit::gpui::{KeyContext, Keymap, Keystroke};
        // As gpui-component binds them for every popover.
        let close = || Confirm { secondary: false };
        let mut bindings = vec![
            KeyBinding::new("enter", close(), Some("Popover")),
            KeyBinding::new("space", close(), Some("Popover")),
            KeyBinding::new("escape", Cancel, Some("Popover")),
        ];
        bindings.extend(crate::widgets::label_picker::key_bindings());
        bindings.extend(key_bindings());
        let keymap = Keymap::new(bindings);
        let closes = |field: &str, key: &str| {
            let stack = ["Popover", field, "Input"].map(|c| KeyContext::parse(c).unwrap());
            let (found, _) = keymap.bindings_for_input(&[Keystroke::parse(key).unwrap()], &stack);
            (found.iter())
                .any(|b| b.action().partial_eq(&close()) || b.action().partial_eq(&Cancel))
        };
        for key in ["enter", "space", "escape"] {
            assert!(closes("AnotherField", key), "{key}");
            assert!(!closes(RENAMING, key), "{key}");
        }
        for field in ["WorkspaceLabels", "TierLabels"] {
            assert!(!closes(field, "space"), "{field}");
        }
    }

    #[test]
    fn the_details_name_the_workspace_its_other_agents_and_what_it_runs_on() {
        let (fleet, host) = fleet_with(vec![
            json!({"id": "a", "title": "Retry the webhook", "provider": "claude", "model": "opus",
                   "workspaceId": "w1", "cwd": "/home/sam/code/shop/fix", "status": "idle",
                   "createdAt": "2026-11-01T10:00:00Z", "updatedAt": "2026-11-01T12:00:00Z",
                   "currentModeId": "acceptEdits",
                   "availableModes": [{"id": "acceptEdits", "label": "Accept edits"}],
                   "thinkingOptionId": "high",
                   "labels": {"role": "fixer", "crusteo_t1": "work", "workstream": ""},
                   "lastUsage": {"contextWindowUsedTokens": 62, "contextWindowMaxTokens": 100}}),
            json!({"id": "b", "title": "Review it", "workspaceId": "w1", "status": "idle",
                   "updatedAt": "2026-11-01T11:00:00Z"}),
            json!({"id": "c", "title": "Grep the logs", "workspaceId": "w1", "status": "running",
                   "parentAgentId": "a", "activeTurn": {"turnId": "t"}}),
            json!({"id": "d", "title": "Elsewhere", "workspaceId": "w2", "status": "idle"}),
            json!({"id": "e", "title": "Archived", "workspaceId": "w1", "status": "idle",
                   "archivedAt": "2026-11-02T00:00:00Z"}),
        ]);
        let details = gather(&fleet, &host, "a").unwrap();
        assert_eq!(details.workspace.as_deref(), Some("shop-checkout"));
        assert_eq!(
            details.directory.as_deref(),
            Some("/home/sam/code/shop/fix")
        );
        assert_eq!(details.model, "claude · opus");
        assert_eq!(details.mode.as_deref(), Some("Accept edits"));
        assert_eq!(details.effort.as_deref(), Some("high"));
        assert_eq!(details.context.map(|full| full.round()), Some(62.));
        // Its own, tiers first; its workspace's apart.
        assert_eq!(details.labels, ["crusteo_t1=work", "role=fixer"]);
        assert_eq!(details.workspace_labels, ["payments"]);
        // Not itself, nor another workspace's, nor an archived one; the
        // working one first, and its own subagent marked as one.
        let others: Vec<(&str, bool)> = details
            .others
            .iter()
            .map(|o| (o.id.as_str(), o.child))
            .collect();
        assert_eq!(others, vec![("c", true), ("b", false)]);
        let text = as_text(&details);
        assert!(text.contains("Paseo workspace: shop-checkout\nWorkspace labels: payments\n"));
        assert!(text.contains("Working directory: /home/sam/code/shop/fix\n"));
        assert!(text.contains("Agent id: a\n"));
        assert!(text.contains("Context: 62% full\n"));
        assert!(!text.contains("Branch:"));
    }

    #[test]
    fn a_subagent_names_who_started_it() {
        let (fleet, host) = fleet_with(vec![
            json!({"id": "a", "title": "Lead", "workspaceId": "w1", "status": "idle"}),
            json!({"id": "c", "title": "Helper", "workspaceId": "w1", "status": "idle",
                   "parentAgentId": "a"}),
        ]);
        let details = gather(&fleet, &host, "c").unwrap();
        assert_eq!(details.parent, Some(("a".into(), "Lead".into())));
        assert!(as_text(&details).contains("Started by: Lead (a)"));
        assert!(gather(&fleet, &host, "missing").is_none());
    }

    #[test]
    fn a_workspaces_agent_in_another_lane_says_which() {
        let (fleet, host) = fleet_with(vec![
            json!({"id": "a", "title": "Lead", "workspaceId": "w1", "status": "idle",
                   "labels": {"crusteo_t1": "home", "crusteo_t2": "docs"}}),
            json!({"id": "b", "title": "Beside", "workspaceId": "w1", "status": "idle",
                   "labels": {"crusteo_t1": "home", "crusteo_t2": "docs"}}),
            json!({"id": "c", "title": "Near", "workspaceId": "w1", "status": "idle",
                   "labels": {"crusteo_t1": "home", "crusteo_t2": "search"}}),
            json!({"id": "d", "title": "Far", "workspaceId": "w1", "status": "idle",
                   "labels": {"crusteo_t1": "work", "crusteo_t2": "infra"}}),
            json!({"id": "e", "title": "Loose", "workspaceId": "w1", "status": "idle"}),
        ]);
        let details = gather(&fleet, &host, "a").unwrap();
        let lane = |id: &str| {
            let other = details.others.iter().find(|o| o.id == id).unwrap();
            other
                .lane
                .as_ref()
                .map(|lane| (lane.title.as_str(), lane.color.is_some()))
        };
        // Its own lane says nothing; another under the same t1 its path;
        // another t1's in that t1's colour.
        assert_eq!(lane("b"), None);
        assert_eq!(lane("c"), Some(("home › search", false)));
        assert_eq!(lane("d"), Some(("work › infra", true)));
        assert_eq!(lane("e"), Some(("unplaced", false)));
    }
}
