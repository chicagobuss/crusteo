//! A bounded label editor. Changes are applied together so the containing
//! card does not move while the user is still choosing.
//!
//! For agents it edits their tiers (`crusteo_t1` to `crusteo_t3`, see
//! [`fleet::tiers`]), which decide their lane: each tier offers the values
//! in use at it, and a new one typed makes a new lane. For a workspace it
//! edits the workspace's Paseo labels, which are shown but decide no lane,
//! as its (?) says.

use crate::{
    app::{Core, store::LabelChange},
    theme::{palette, size},
    ui,
};
use fleet::HostId;
use fleet::directory::label_key;
use fleet::tiers::Path;
use gpui_kit::component::{
    Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
};
use gpui_kit::gpui::{
    App, AppContext, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyBinding, NoAction, ParentElement, Pixels, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use gpui_kit::prelude::FluentBuilder;
use std::collections::BTreeMap;

gpui_kit::actions!(
    workspace_labels,
    [NextLabel, PreviousLabel, AddLabel, ApplyTierEdit]
);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(key_bindings());
}

pub(super) fn key_bindings() -> [KeyBinding; 6] {
    [
        KeyBinding::new("down", NextLabel, Some("WorkspaceLabels > Input")),
        KeyBinding::new("up", PreviousLabel, Some("WorkspaceLabels > Input")),
        // Handled here: the search field passes Enter on, and the popover
        // around the picker takes it as "close".
        KeyBinding::new("enter", AddLabel, Some("WorkspaceLabels > Input")),
        KeyBinding::new("enter", ApplyTierEdit, Some("TierLabels > Input")),
        // The popover takes space as "close" too, and macOS asks it before
        // typing one.
        KeyBinding::new("space", NoAction, Some("WorkspaceLabels")),
        KeyBinding::new("space", NoAction, Some("TierLabels")),
    ]
}

const DEFAULT_LABEL_COLOR: &str = "violet";

/// The tiers the editor offers.
const TIERS: usize = 3;

/// Values offered under the tier being typed in, at most.
const SUGGESTIONS: usize = 8;

#[derive(Clone)]
struct Choice {
    name: String,
    color: String,
    assigned: bool,
    initial: bool,
}

#[derive(Default)]
struct Choices(BTreeMap<String, Choice>);

impl Choices {
    /// A workspace's Paseo labels, among every label a host defines. Each
    /// host keeps its own labels, but a name is one label across the fleet:
    /// offer them all, as this workspace's host names and colours them where
    /// it has them. Picking one another host made creates it here.
    fn load(core: &Core, host: &HostId, workspace: &str, cx: &App) -> Self {
        let mut choices = Self::default();
        let store = core.store.read(cx);
        let hosts = store
            .fleet
            .host(host)
            .into_iter()
            .chain(store.fleet.hosts.iter().filter(|other| other.id() != host));
        for other in hosts {
            for label in &other.directory.labels {
                choices.0.entry(label_key(&label.name)).or_insert(Choice {
                    name: label.name.clone(),
                    color: label.color.clone(),
                    assigned: false,
                    initial: false,
                });
            }
        }
        if let Some(workspace) = store.fleet.workspace(host, workspace) {
            for name in &workspace.labels {
                let choice = choices.0.entry(label_key(name)).or_insert(Choice {
                    name: name.clone(),
                    color: DEFAULT_LABEL_COLOR.into(),
                    assigned: false,
                    initial: false,
                });
                choice.assigned = true;
                choice.initial = true;
            }
        }
        choices
    }

    /// The choices whose name has `query` in it, by name.
    fn matching(&self, query: &str) -> Vec<(String, Choice)> {
        let query = label_key(query);
        self.0
            .iter()
            .filter(|(key, _)| key.contains(&query))
            .map(|(key, choice)| (key.clone(), choice.clone()))
            .collect()
    }

    fn add(&mut self, name: &str) -> bool {
        let name = name.trim();
        let key = label_key(name);
        if key.is_empty() {
            return false;
        }
        self.0
            .entry(key)
            .or_insert(Choice {
                name: name.into(),
                color: DEFAULT_LABEL_COLOR.into(),
                assigned: false,
                initial: false,
            })
            .assigned = true;
        true
    }

    fn changes(&self) -> Vec<LabelChange> {
        self.0
            .values()
            .filter(|choice| choice.assigned != choice.initial)
            .map(|choice| LabelChange {
                name: choice.name.clone(),
                color: choice.color.clone(),
                assigned: choice.assigned,
            })
            .collect()
    }
}

/// The path typed into the tier fields: each value matched as lanes match
/// it, an empty one no tier, none trailing.
fn typed_path(values: &[String]) -> Path {
    let mut path: Path = values
        .iter()
        .map(|value| Some(label_key(value)).filter(|v| !v.is_empty()))
        .collect();
    while path.last() == Some(&None) {
        path.pop();
    }
    path
}

/// What to offer under tier `tier` (from 0) while `typed` is in it: the
/// values `known` has there that contain it, in lane order, `typed` itself
/// left out.
fn suggestions(known: &[Path], tier: usize, typed: &str) -> Vec<String> {
    let typed = label_key(typed);
    let mut values: Vec<String> = Vec::new();
    for path in known {
        if let Some(Some(value)) = path.get(tier)
            && value.contains(&typed)
            && *value != typed
            && !values.contains(value)
        {
            values.push(value.clone());
        }
    }
    values.truncate(SUGGESTIONS);
    values
}

pub struct ApplyLabels(pub Vec<LabelChange>);

/// The tiers the agents it is for move to.
pub struct ApplyTiers(pub Path);

/// What a workspace's labels are, said where they are edited.
pub const WORKSPACE_LABELS_NOTE: &str = "These are the labels Paseo's own app shows on a \
    workspace. In crusteo they don't decide lanes: each agent's lane does. To move agents, \
    use “Move … to another lane” in the workspace's menu.";

pub struct LabelPicker {
    core: Core,
    host: HostId,
    workspace: String,
    /// The agents whose tiers it edits; none edits the workspace's labels.
    agents: Vec<String>,
    input: Entity<InputState>,
    /// One field per tier, t1 first.
    tiers: Vec<Entity<InputState>>,
    /// The tier field last focused, whose values are offered.
    active: usize,
    /// The agents' path when it opened.
    initial: Path,
    bounds: Bounds<Pixels>,
    choices: Choices,
    highlighted: Option<usize>,
    open: bool,
    scroll: ScrollHandle,
    /// The note on what workspace labels are here, shown from its (?).
    explained: bool,
    /// Drawn inside something that already names what it edits, as wide as
    /// its bounds.
    embedded: bool,
}
impl EventEmitter<ApplyLabels> for LabelPicker {}
impl EventEmitter<ApplyTiers> for LabelPicker {}
impl Focusable for LabelPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.tiers.first().filter(|_| self.edits_tiers()) {
            Some(first) => first.read(cx).focus_handle(cx),
            None => self.input.read(cx).focus_handle(cx),
        }
    }
}

impl LabelPicker {
    pub fn new(
        core: Core,
        host: &HostId,
        workspace: &str,
        agents: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find or create a label…"));
        // Enter is the AddLabel action, not the field's PressEnter.
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                this.highlighted = None;
                cx.notify();
            }
        })
        .detach();
        let mut tiers = Vec::with_capacity(TIERS);
        for tier in 0..TIERS {
            let field = cx.new(|cx| {
                let placeholder = match tier {
                    0 => "t1: home, work, …",
                    1 => "t2: the lane",
                    _ => "t3: a lane within it",
                };
                InputState::new(window, cx).placeholder(placeholder)
            });
            cx.subscribe(&field, move |this, _, event: &InputEvent, cx| match event {
                InputEvent::Focus => {
                    this.active = tier;
                    cx.notify();
                }
                InputEvent::Change => cx.notify(),
                _ => {}
            })
            .detach();
            tiers.push(field);
        }
        Self {
            choices: Choices::default(),
            core,
            host: host.clone(),
            workspace: workspace.into(),
            agents,
            input,
            tiers,
            active: 0,
            initial: Path::new(),
            bounds: Bounds::default(),
            highlighted: None,
            open: false,
            scroll: ScrollHandle::new(),
            explained: false,
            embedded: false,
        }
    }

    /// For inside something that already says these are a workspace's
    /// labels: no heading of its own, and its bounds' full width.
    pub fn embedded(mut self) -> Self {
        self.embedded = true;
        self
    }

    fn edits_tiers(&self) -> bool {
        !self.agents.is_empty()
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.open == open {
            return;
        }
        self.open = open;
        if open {
            self.highlighted = None;
            if self.edits_tiers() {
                self.load_tiers(window, cx);
            } else {
                self.choices = Choices::load(&self.core, &self.host, &self.workspace, cx);
                self.input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                    input.focus(window, cx);
                });
            }
        }
        cx.notify();
    }

    /// The fields as the agents have their tiers: the first agent's (a
    /// box's agents in one lane share them).
    fn load_tiers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let fleet = &self.core.store.read(cx).fleet;
        self.initial = (self.agents.first())
            .and_then(|agent| fleet.agent(&self.host, agent))
            .map(|agent| fleet::tiers::path(&agent.labels))
            .unwrap_or_default();
        let values: Vec<String> = (0..TIERS)
            .map(|tier| {
                self.initial
                    .get(tier)
                    .cloned()
                    .flatten()
                    .unwrap_or_default()
            })
            .collect();
        for (field, value) in self.tiers.iter().zip(values) {
            field.update(cx, |field, cx| field.set_value(value, window, cx));
        }
        // The first empty tier, to carry on from; else the deepest.
        let at = (self.initial.iter().position(Option::is_none))
            .unwrap_or(self.initial.len())
            .min(TIERS - 1);
        self.active = at;
        self.tiers[at].update(cx, |field, cx| field.focus(window, cx));
    }

    /// The path the tier fields say.
    fn path(&self, cx: &App) -> Path {
        let values: Vec<String> = (self.tiers.iter())
            .map(|field| field.read(cx).value().to_string())
            .collect();
        typed_path(&values)
    }

    /// Sets tier `tier` to `value` and goes on to the next one.
    fn pick(&mut self, tier: usize, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.tiers[tier].update(cx, |field, cx| {
            field.set_value(value.to_string(), window, cx)
        });
        let next = (tier + 1).min(TIERS - 1);
        self.active = next;
        self.tiers[next].update(cx, |field, cx| field.focus(window, cx));
        cx.notify();
    }

    /// Takes every tier off: the agents go to Unplaced.
    fn unplace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for field in &self.tiers {
            field.update(cx, |field, cx| field.set_value("", window, cx));
        }
        self.apply_tiers(window, cx);
    }

    /// The popover host supplies its card bounds during prepaint; changed
    /// constraints redraw an open editor once, including on window resize.
    pub fn set_bounds(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        if self.bounds != bounds {
            self.bounds = bounds;
            if self.open {
                cx.notify();
            }
        }
    }

    fn add_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().to_string();
        let rows = self.choices.matching(&query);
        if let Some(index) = self.highlighted {
            if let Some((key, _)) = rows.get(index)
                && let Some(choice) = self.choices.0.get_mut(key)
            {
                choice.assigned = !choice.assigned;
            }
        } else if !self.choices.add(&query) {
            return;
        }
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.highlighted = None;
        cx.notify();
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let count = self
            .choices
            .matching(self.input.read(cx).value().as_ref())
            .len();
        if count == 0 {
            return;
        }
        let index = if forward {
            self.highlighted.map_or(0, |i| (i + 1).min(count - 1))
        } else {
            self.highlighted.unwrap_or(1).saturating_sub(1)
        };
        self.highlighted = Some(index);
        self.scroll.scroll_to_item(index);
        cx.notify();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edits_tiers() {
            return self.apply_tiers(window, cx);
        }
        let changes = self.choices.changes();
        self.set_open(false, window, cx);
        if !changes.is_empty() {
            cx.emit(ApplyLabels(changes));
        }
    }

    fn apply_tiers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.path(cx);
        self.set_open(false, window, cx);
        if path != self.initial {
            cx.emit(ApplyTiers(path));
        }
    }

    fn render_tiers(&mut self, cx: &mut Context<Self>) -> Vec<gpui_kit::gpui::AnyElement> {
        let p = palette();
        let fleet = &self.core.store.read(cx).fleet;
        let known = fleet::tiers::known_paths(fleet);
        let path = self.path(cx);
        let lane = match path.is_empty() {
            true => "unplaced".to_string(),
            false => fleet::tiers::title(&path),
        };
        let typed = self.tiers[self.active].read(cx).value().to_string();
        let offered = suggestions(&known, self.active, &typed);
        let mut rows = vec![
            div()
                .flex_shrink_0()
                .text_size(size::sm())
                .text_color(p.muted)
                .child(match self.agents.len() {
                    1 => "This agent's lane",
                    _ => "These agents' lane",
                })
                .into_any_element(),
            div()
                .flex_shrink_0()
                .truncate()
                .text_color(p.foreground)
                .child(lane)
                .into_any_element(),
        ];
        for (tier, field) in self.tiers.iter().enumerate() {
            rows.push(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .w(px(18.))
                            .flex_shrink_0()
                            .text_size(size::sm())
                            .text_color(p.extra_muted)
                            .child(format!("t{}", tier + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(Input::new(field).small()),
                    )
                    .into_any_element(),
            );
            if tier != self.active || offered.is_empty() {
                continue;
            }
            rows.push(
                div()
                    .flex_shrink_0()
                    .pl(px(24.))
                    .flex()
                    .flex_wrap()
                    .gap(px(4.))
                    .children(offered.iter().map(|value| {
                        let value = value.clone();
                        div()
                            .id(SharedString::from(format!("tier-{tier}-{value}")))
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(p.surface1)
                            .hover(|d| d.bg(p.surface2))
                            .cursor_pointer()
                            .text_size(size::sm())
                            .child(value.clone())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick(tier, &value, window, cx)
                            }))
                    }))
                    .into_any_element(),
            );
        }
        rows
    }
}

impl Render for LabelPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        let bounds = self.bounds;
        let width = match self.embedded {
            true => bounds.size.width.max(px(1.)),
            false => (bounds.size.width - px(4.)).max(px(1.)).min(px(320.)),
        };
        let height = (bounds.size.height - px(4.))
            .max(px(1.))
            .min(px(360.))
            .min(window.viewport_size().height - px(24.));
        let frame = div()
            .id("label-editor")
            .w(width)
            .max_h(height)
            .min_h(px(0.))
            .p(px(8.))
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .flex()
            .flex_col()
            .gap(px(6.));
        let buttons = |unplace: bool, cx: &mut Context<Self>| {
            div()
                .flex_shrink_0()
                .flex()
                .justify_end()
                .gap(px(6.))
                .when(unplace, |d| {
                    d.child(
                        Button::new("unplace")
                            .label("Unplace")
                            .ghost()
                            .small()
                            .tooltip("Take every tier off: unplaced")
                            .on_click(cx.listener(|this, _, window, cx| this.unplace(window, cx))),
                    )
                    .child(div().flex_1())
                })
                .child(
                    Button::new("cancel-labels")
                        .label("Cancel")
                        .ghost()
                        .small()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.set_open(false, window, cx)),
                        ),
                )
                .child(
                    Button::new("apply-labels")
                        .label("Apply")
                        .primary()
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                )
        };
        if self.edits_tiers() {
            let rows = self.render_tiers(cx);
            let unplace = !self.initial.is_empty();
            return frame
                .key_context("TierLabels")
                .on_action(
                    cx.listener(|this, _: &ApplyTierEdit, window, cx| this.apply_tiers(window, cx)),
                )
                .children(rows)
                .child(buttons(unplace, cx));
        }
        let query = self.input.read(cx).value().to_string();
        let rows = self.choices.matching(&query);
        let new_name = query.trim().to_string();
        let can_create =
            !new_name.is_empty() && !self.choices.0.contains_key(&label_key(&new_name));
        frame
            .key_context("WorkspaceLabels")
            .on_action(cx.listener(|this, _: &NextLabel, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &PreviousLabel, _, cx| this.step(false, cx)))
            .on_action(cx.listener(|this, _: &AddLabel, window, cx| this.add_query(window, cx)))
            // What these are, on a click or tap of its (?), so a touch
            // screen without hover shows it too.
            .when(!self.embedded, |d| {
                d.child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(size::sm())
                        .text_color(p.muted)
                        .child("Workspace labels")
                        .child(
                            div()
                                .id("workspace-labels-help")
                                .flex()
                                .items_center()
                                .rounded(px(3.))
                                .cursor_pointer()
                                .hover(|help| help.bg(p.surface3))
                                .child(ui::icon(
                                    "circle-question-mark",
                                    12.,
                                    if self.explained {
                                        p.foreground
                                    } else {
                                        p.muted
                                    },
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.explained = !this.explained;
                                    cx.notify();
                                })),
                        ),
                )
            })
            // Inside another popover, Escape closes only this.
            .when(self.embedded, |d| {
                d.on_action(
                    cx.listener(|this, _: &gpui_kit::base::actions::Cancel, window, cx| {
                        this.set_open(false, window, cx)
                    }),
                )
            })
            .when(self.explained, |d| {
                d.child(
                    div()
                        .flex_shrink_0()
                        .text_size(size::sm())
                        .text_color(p.foreground)
                        .child(WORKSPACE_LABELS_NOTE),
                )
            })
            .child(div().flex_shrink_0().child(Input::new(&self.input).small()))
            .when(can_create, |d| {
                d.child(
                    Button::new("create-label")
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .child(format!("Add “{new_name}”")),
                        )
                        .w_full()
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.highlighted = None;
                            this.add_query(window, cx);
                        })),
                )
            })
            .child(
                div()
                    .id("label-options")
                    .h(px((rows.len() as f32 * 30.).min(240.)))
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .restrict_scroll_to_axis()
                    .children(rows.iter().enumerate().map(|(index, (key, choice))| {
                        let (key, choice) = (key.clone(), choice.clone());
                        let assigned = choice.assigned;
                        div()
                            .id(SharedString::from(format!("label-{key}")))
                            .min_h(px(30.))
                            .py(px(4.))
                            .text_size(size::sm())
                            .line_height(px(18.))
                            .flex_shrink_0()
                            .px(px(6.))
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .when(self.highlighted == Some(index), |d| d.bg(p.surface2))
                            .hover(|d| d.bg(p.surface2))
                            .child(div().flex_1().min_w(px(0.)).child(choice.name))
                            .child(
                                div()
                                    .w(px(14.))
                                    .flex_shrink_0()
                                    .when(assigned, |d| d.child(ui::icon("check", 14., p.accent))),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(choice) = this.choices.0.get_mut(&key) {
                                    choice.assigned = !choice.assigned;
                                }
                                cx.notify();
                            }))
                    })),
            )
            .child(buttons(false, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_tiers_match_as_lanes_do_and_drop_trailing_blanks() {
        let typed =
            |values: &[&str]| typed_path(&values.iter().map(|v| v.to_string()).collect::<Vec<_>>());
        assert_eq!(
            typed(&[" Home ", "Query  Plans", ""]),
            vec![Some("home".to_string()), Some("query plans".to_string())]
        );
        assert_eq!(
            typed(&["", "search", " "]),
            vec![None, Some("search".to_string())]
        );
        assert_eq!(typed(&["", "", ""]), Path::new());
    }

    #[test]
    fn each_tier_offers_the_values_in_use_there_in_lane_order() {
        let p = |parts: &[&str]| -> Path {
            parts
                .iter()
                .map(|s| (!s.is_empty()).then(|| s.to_string()))
                .collect()
        };
        let known = vec![
            p(&["home", "search"]),
            p(&["home", "search", "testing"]),
            p(&["home", "fun"]),
            p(&["work", "billing"]),
        ];
        assert_eq!(suggestions(&known, 0, ""), ["home", "work"]);
        assert_eq!(suggestions(&known, 1, ""), ["search", "fun", "billing"]);
        assert_eq!(suggestions(&known, 1, "IN"), ["billing"]);
        // What is typed already is not offered again.
        assert!(suggestions(&known, 0, "home").is_empty());
        assert_eq!(suggestions(&known, 2, ""), ["testing"]);
    }

    #[test]
    fn label_search_creation_and_toggle_diff_keep_existing_colors() {
        let mut choices = Choices::default();
        choices.0.insert(
            "devtools".into(),
            Choice {
                name: "Devtools".into(),
                color: "teal".into(),
                assigned: true,
                initial: true,
            },
        );
        assert_eq!(choices.matching(" TOOL ").len(), 1);
        choices.add("  DEVTOOLS  ");
        assert_eq!(choices.0.len(), 1);
        assert!(choices.changes().is_empty());
        choices.0.get_mut("devtools").unwrap().assigned = false;
        assert!(choices.add("New label"));
        assert!(!choices.add("   "));
        let changes = choices.changes();
        assert_eq!(
            changes[0],
            LabelChange {
                name: "Devtools".into(),
                color: "teal".into(),
                assigned: false
            }
        );
        assert_eq!(
            changes[1],
            LabelChange {
                name: "New label".into(),
                color: DEFAULT_LABEL_COLOR.into(),
                assigned: true
            }
        );
    }
}
