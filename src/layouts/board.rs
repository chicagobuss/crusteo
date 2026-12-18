//! Board: every workspace in the fleet as a card, in one column per state,
//! so "what needs me" reads left to right across all hosts.

use std::collections::BTreeSet;
use std::rc::Rc;

use fleet::Bucket;
use fleet::lanes::{BACKGROUND, CardIndex, CardLane, LaneKind, UNPLACED};
use fleet::sidebar::{Filters, Grouping, SidebarRow, SidebarView};
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{ContextMenuExt, DropdownMenu, PopupMenuItem};
use gpui_kit::gpui::{
    AnyElement, AnyView, App, AppContext, ClickEvent, Context, CursorStyle, InteractiveElement,
    IntoElement, ParentElement, Render, ScrollHandle, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px, rgb,
};
use gpui_kit::prelude::FluentBuilder;

use crate::app::Core;
use crate::layouts::columns::{self, COLUMNS_PADDING, ColumnWidth, SideScroll, edges};
use crate::layouts::lanes::colors;
use crate::theme::{self, palette, size};
use crate::ui;

/// A column header's height: fixed, so a plain wheel along the header row
/// can scroll across columns, as in Lanes.
const HEADER_HEIGHT: f32 = 46.;

pub fn build(core: &Core, window: &mut Window, cx: &mut App) -> AnyView {
    let core = core.clone();
    cx.new(|cx| Board::new(core, window, cx)).into()
}

pub struct Board {
    core: Core,
    side: SideScroll,
    width: ColumnWidth,
    /// Each column's own scroll, in [`Bucket::GROUP_ORDER`], for its fades.
    lists: Vec<ScrollHandle>,
    /// The docked History's last pick this board scrolled to.
    revealed: u64,
}

impl Board {
    fn new(core: Core, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&core.store, |_, _, cx| cx.notify()).detach();
        // Width changes come through the nav.
        cx.observe(&core.nav, |this, nav, cx| {
            if nav.read(cx).layout != "board" {
                this.side.stop_middle(cx);
            }
            cx.notify();
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            this.side.set_window_active(window.is_window_active(), cx);
        })
        .detach();
        let width = ColumnWidth::new("board", &core, window, cx);
        let item = Rc::new(T1Filter { core: core.clone() });
        core.toolbars.update(cx, |registry, cx| {
            registry.register(item);
            cx.notify();
        });
        Self {
            core,
            side: SideScroll::new(window),
            width,
            lists: Bucket::GROUP_ORDER
                .iter()
                .map(|_| ScrollHandle::new())
                .collect(),
            revealed: 0,
        }
    }
}

impl Render for Board {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        let filters = Filters {
            hide_background: !self.core.nav.read(cx).show_background(),
            ..Filters::default()
        };
        // The agent picked in the docked History: its workspace's card is
        // singled out, and scrolled to once per pick.
        let picked = self.core.nav.read(cx).picked.clone();
        let index = CardIndex::build(&self.core.store.read(cx).fleet);
        let (groups, pinned) = {
            let fleet = &self.core.store.read(cx).fleet;
            let chosen = &self.core.nav.read(cx).board_t1;
            let mut view = SidebarView::build(fleet, Grouping::Status, &filters);
            // The picked card shows whatever the filter says, or History
            // would point at nothing.
            let shown = |row: &SidebarRow| {
                (picked.as_ref())
                    .is_some_and(|p| p.host == row.host && p.workspace == row.workspace_id)
                    || t1_matches(chosen, || {
                        (index.card(&row.host, &row.workspace_id))
                            .map(|card| card.t1.clone())
                            .unwrap_or_default()
                    })
            };
            for (_, rows) in &mut view.groups {
                rows.retain(shown);
            }
            view.pinned.retain(shown);
            (view.groups, view.pinned)
        };
        let reveal = picked
            .as_ref()
            .filter(|p| p.serial != self.revealed)
            .cloned();
        if let Some(pick) = &reveal {
            self.revealed = pick.serial;
        }
        let count = Bucket::GROUP_ORDER.len();
        let gap = self.width.gap(cx);
        let width = columns::fit_width(
            self.width.chosen(cx),
            self.width.fit(cx),
            count,
            count,
            px(0.),
            gap,
            columns::visible_width(&self.side, window),
        );
        let mut strip = div()
            .id("board-columns")
            .size_full()
            .flex()
            .gap(gap)
            .p(px(COLUMNS_PADDING))
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.side.handle);
        for (column, (bucket, scroll)) in Bucket::GROUP_ORDER
            .into_iter()
            .zip(self.lists.clone())
            .enumerate()
        {
            let mut rows: Vec<_> = groups
                .iter()
                .find(|(b, _)| *b == bucket)
                .map(|(_, rows)| rows.clone())
                .unwrap_or_default();
            rows.extend(pinned.iter().filter(|r| r.bucket == bucket).cloned());
            let color = ui::bucket_color(bucket).unwrap_or(p.extra_muted);
            let is_picked = |row: &fleet::sidebar::SidebarRow| {
                picked
                    .as_ref()
                    .is_some_and(|p| p.host == row.host && p.workspace == row.workspace_id)
            };
            if reveal.is_some()
                && let Some(ix) = rows.iter().position(is_picked)
            {
                self.side.handle.scroll_to_item(column);
                scroll.scroll_to_item(ix);
            }
            // Cards take the wheel before the column does, so Cmd/Ctrl+wheel
            // over them resizes the columns instead of scrolling this one.
            // The cards are the scrolled element's own children, so a pick
            // can scroll to one.
            let mut list = div()
                .id(SharedString::from(format!("board-{}", bucket.label())))
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .track_scroll(&scroll)
                .p(px(8.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                    if this.width.wheel(event, |this| &mut this.width, cx) {
                        cx.stop_propagation();
                    }
                }));
            for row in &rows {
                let singled = is_picked(row);
                let core = self.core.clone();
                let host = row.host.clone();
                let host_name = self.core.store.read(cx).fleet.host_name(&host).to_string();
                let workspace = row.workspace_id.clone();
                let lane = (index.card(&row.host, &row.workspace_id))
                    .and_then(|card| self.lane_line(&card.lane, cx));
                list = list.child(
                    div()
                        .id(SharedString::from(format!(
                            "card-{}-{}",
                            row.host, row.workspace_id
                        )))
                        .p(px(10.))
                        .rounded(px(8.))
                        .bg(p.surface0)
                        .border_1()
                        .border_color(p.border)
                        // Picked in the docked History.
                        .when(singled, |card| {
                            card.border_2().border_color(p.accent).bg(p.surface2)
                        })
                        .hover(|s| s.bg(p.surface2))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .truncate()
                                        .text_color(p.foreground)
                                        .child(row.title.clone()),
                                )
                                .when(row.background, |line| line.child(ui::background_tag())),
                        )
                        .children(lane)
                        .child(
                            div()
                                .flex()
                                .gap(px(6.))
                                .text_size(size::sm())
                                .text_color(p.muted)
                                .child(div().truncate().child(row.project_name.clone()))
                                .child("·")
                                .child(host_name)
                                .when(row.additions + row.deletions > 0, |d| {
                                    d.child(
                                        div()
                                            .text_color(p.status_success)
                                            .child(format!("+{}", row.additions)),
                                    )
                                    .child(
                                        div()
                                            .text_color(p.status_danger)
                                            .child(format!("-{}", row.deletions)),
                                    )
                                }),
                        )
                        .on_click(move |_: &ClickEvent, _, cx| {
                            let (host, workspace) = (host.clone(), workspace.clone());
                            core.nav.update(cx, |nav, cx| {
                                nav.layout = "paseo".into();
                                nav.select(&host, &workspace, cx);
                            });
                        })
                        .context_menu({
                            let core = self.core.clone();
                            let host = row.host.clone();
                            let workspace = row.workspace_id.clone();
                            move |menu, _, cx| {
                                crate::workspace_archive::workspace_menu(
                                    menu, &core, &host, &workspace, cx,
                                )
                            }
                        }),
                );
            }
            let body = div()
                .relative()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .child(list)
                // Fades where the column has more cards to scroll to.
                .child(edges::scroll_fades(&scroll));
            strip = strip.child(
                div()
                    .w(width)
                    .flex_shrink_0()
                    .h_full()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface1)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(HEADER_HEIGHT))
                            .flex_shrink_0()
                            .px(px(12.))
                            .border_b_1()
                            .border_color(p.border)
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().size(px(8.)).rounded_full().bg(color))
                            .child(div().text_color(p.foreground).child(bucket.label()))
                            .child(
                                div()
                                    .text_color(p.extra_muted)
                                    .child(rows.len().to_string()),
                            ),
                    )
                    .child(body),
            );
        }
        let strip = columns::wheel(
            strip,
            px(COLUMNS_PADDING + HEADER_HEIGHT),
            |this| &mut this.side,
            |this| &mut this.width,
            cx,
        );
        let root = div().id("board-root");
        columns::listen(root, |this| &mut this.side, cx)
            .size_full()
            .relative()
            .bg(p.surface0)
            .when(self.side.scrolling(), |root| {
                root.cursor(CursorStyle::ResizeLeftRight)
            })
            .child(strip)
            .children(self.side.overlays(p.surface0))
            .child(self.width.control(width, None, cx))
            .children(self.side.autoscroll_marker())
    }
}

impl Board {
    /// A card's lane, as Lanes names and colours it. A background card's
    /// tag already says it is in Lanes' Background lane.
    fn lane_line(&self, lane: &CardLane, cx: &App) -> Option<AnyElement> {
        let store = self.core.store.read(cx);
        if lane.kind == LaneKind::Background || store.hides_name(&lane.title) {
            return None;
        }
        let nav = self.core.nav.read(cx);
        let color = (lane.kind == LaneKind::Label && nav.colored_lanes)
            .then(|| colors::index(&lane.key, lane.color.as_deref(), &nav.lane_color_choices))
            .map(|swatch| rgb(theme::LANE_COLORS[swatch].1));
        let p = palette();
        Some(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(size::sm())
                .child(
                    div()
                        .flex_shrink_0()
                        .size(px(8.))
                        .rounded_full()
                        .bg(color.unwrap_or(p.extra_muted)),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .text_color(color.unwrap_or(p.muted))
                        .child(lane.title.clone()),
                )
                .when(lane.others > 0, |line| {
                    line.child(
                        div()
                            .flex_shrink_0()
                            .text_color(p.extra_muted)
                            .child(format!("+{}", lane.others)),
                    )
                })
                .into_any_element(),
        )
    }
}

/// Whether a card shows under the t1 filter `chosen`: with none chosen
/// always, else when any of its t1s is. `keys` is only worked out then,
/// as most of the time nothing is chosen.
fn t1_matches(chosen: &BTreeSet<String>, keys: impl FnOnce() -> BTreeSet<String>) -> bool {
    chosen.is_empty() || !keys().is_disjoint(chosen)
}

struct T1Filter {
    core: Core,
}

impl crate::toolbars::ToolbarItem for T1Filter {
    fn id(&self) -> &str {
        "board.t1"
    }
    fn title(&self) -> SharedString {
        "Board: t1 filter".into()
    }
    fn home(&self) -> (&'static str, crate::toolbars::Side) {
        (crate::toolbars::LAYOUT, crate::toolbars::Side::Left)
    }
    fn shows_in(&self, layout: &str, _: &App) -> bool {
        layout == "board"
    }
    fn render(&self, _: &mut Window, cx: &mut App) -> Option<AnyElement> {
        Some(t1_picker(&self.core, cx))
    }
}

/// As Lanes' Label filter ends: Background only while background
/// workspaces show.
fn t1_choices(core: &Core, cx: &App) -> Vec<(String, String)> {
    let store = core.store.read(cx);
    let mut choices: Vec<(String, String)> = (CardIndex::build(&store.fleet).t1_choices)
        .into_iter()
        .filter(|(_, name)| !store.hides_name(name))
        .collect();
    // Not "unplaced": an agent with only deeper tiers has a lane in Lanes.
    choices.push((UNPLACED.into(), "No t1".into()));
    if core.nav.read(cx).show_background() {
        choices.push((BACKGROUND.into(), "Background".into()));
    }
    choices
}

fn t1_picker(core: &Core, cx: &App) -> AnyElement {
    let p = palette();
    let choices = t1_choices(core, cx);
    let chosen = core.nav.read(cx).board_t1.clone();
    let value = match chosen.len() {
        0 => "All".to_string(),
        // One no longer offered, as demo mode may hide it, goes unnamed.
        1 => (choices.iter())
            .find(|(key, _)| chosen.contains(key))
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| "1 chosen".into()),
        n => format!("{n} chosen"),
    };
    let nav = core.nav.clone();
    Button::new("board-t1")
        .ghost()
        .xsmall()
        .child(div().text_color(p.muted).child("t1"))
        .child(
            div()
                .text_color(if chosen.is_empty() {
                    p.foreground
                } else {
                    p.accent
                })
                .child(value),
        )
        .child(ui::icon("chevron-down", 12., p.muted))
        .dropdown_menu(move |mut menu, _, cx| {
            let current = nav.read(cx).board_t1.clone();
            let all = nav.clone();
            menu = menu.item(
                PopupMenuItem::new("All")
                    .checked(current.is_empty())
                    .on_click(move |_, _, cx| {
                        all.update(cx, |nav, cx| nav.set_board_t1(BTreeSet::new(), cx))
                    }),
            );
            menu = menu.separator();
            for (key, name) in &choices {
                let (nav, key) = (nav.clone(), key.clone());
                menu = menu.item(
                    PopupMenuItem::new(name.clone())
                        .checked(current.contains(&key))
                        .on_click(move |_, _, cx| {
                            nav.update(cx, |nav, cx| {
                                let mut t1 = nav.board_t1.clone();
                                if !t1.remove(&key) {
                                    t1.insert(key.clone());
                                }
                                nav.set_board_t1(t1, cx);
                            })
                        }),
                );
            }
            // Scrolls, or a long list would hide its foot.
            menu.scrollable(true).max_h(px(360.))
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_shows_under_the_t1_filter_when_any_of_its_t1s_is_chosen() {
        let keys = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| name.to_string()).collect()
        };
        let none = BTreeSet::new();
        assert!(t1_matches(&none, || unreachable!("nothing chosen")));
        let chosen = keys(&["work", UNPLACED]);
        assert!(t1_matches(&chosen, || keys(&["home", "work"])));
        assert!(t1_matches(&chosen, || keys(&[UNPLACED])));
        assert!(!t1_matches(&chosen, || keys(&["home"])));
        assert!(!t1_matches(&chosen, || keys(&[BACKGROUND])));
    }
}
