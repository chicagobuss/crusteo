//! Board: every workspace in the fleet as a card, in one column per state,
//! so "what needs me" reads left to right across all hosts.

use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::Instant;

use fleet::Bucket;
use fleet::lanes::{
    BACKGROUND, BoardRows, BoardSort, CardIndex, CardLane, LaneKind, LaneState, UNPLACED,
};
use fleet::sidebar::{Filters, Grouping, SidebarRow, SidebarView};
use gpui_kit::base::Selectable as _;
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{ContextMenuExt, DropdownMenu, PopupMenuItem};
use gpui_kit::gpui::{
    AnyElement, AnyView, App, AppContext, ClickEvent, Context, CursorStyle, Div,
    InteractiveElement, IntoElement, ParentElement, Pixels, Render, Rgba, ScrollHandle,
    ScrollWheelEvent, SharedString, Stateful, StatefulInteractiveElement, Styled, Task, Window,
    div, px, rgb,
};
use gpui_kit::prelude::FluentBuilder;

use crate::app::Core;
use crate::app::nav::Picked;
use crate::app::store::time_ago;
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
    /// The lane rows' scroll, when the Board is split into them.
    rows_scroll: ScrollHandle,
    /// The docked History's last pick this board scrolled to.
    revealed: u64,
    ages_timer: Option<(Instant, Task<()>)>,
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
        let filter = Rc::new(T1Filter { core: core.clone() });
        let rows = Rc::new(RowsToggle { core: core.clone() });
        let sort = Rc::new(SortPicker { core: core.clone() });
        core.toolbars.update(cx, |registry, cx| {
            registry.register(filter);
            registry.register(rows);
            registry.register(sort);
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
            rows_scroll: ScrollHandle::new(),
            revealed: 0,
            ages_timer: None,
        }
    }
}

impl Render for Board {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        // The agent picked in the docked History: its workspace's card is
        // singled out, and scrolled to once per pick.
        let picked = self.core.nav.read(cx).picked.clone();
        let index = CardIndex::build(&self.core.store.read(cx).fleet);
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
        let strip = if self.core.nav.read(cx).board_rows {
            self.lane_rows(&index, picked.as_ref(), reveal.is_some(), width, cx)
        } else {
            self.status_columns(&index, picked.as_ref(), reveal.is_some(), width, cx)
        };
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
    fn status_columns(
        &mut self,
        index: &CardIndex,
        picked: Option<&Picked>,
        reveal: bool,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let p = palette();
        let filters = Filters {
            hide_background: !self.core.nav.read(cx).show_background(),
            ..Filters::default()
        };
        let sort = self.core.nav.read(cx).board_sort;
        let (groups, pinned) = {
            let fleet = &self.core.store.read(cx).fleet;
            let chosen = &self.core.nav.read(cx).board_t1;
            let mut view = SidebarView::build(fleet, Grouping::Status, &filters);
            let shown = |row: &SidebarRow| shown(row, picked, chosen, index);
            for (_, rows) in &mut view.groups {
                rows.retain(shown);
                sort.sort(rows, index);
            }
            view.pinned.retain(shown);
            (view.groups, view.pinned)
        };
        let newest = (groups.iter().flat_map(|(_, rows)| rows).chain(&pinned))
            .filter_map(|row| sort.time(row, index))
            .max();
        let gap = self.width.gap(cx);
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
            if reveal && let Some(ix) = rows.iter().position(|row| is_picked(row, picked)) {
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
                let lane = (index.card(&row.host, &row.workspace_id))
                    .and_then(|card| self.lane_line(&card.lane, cx));
                list = list.child(self.card(row, lane, index, is_picked(row, picked), cx));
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
        self.keep_ages_current(newest, cx);
        strip
    }

    /// The Board split into a row per lane, as Lanes groups them, under
    /// one set of status headers.
    fn lane_rows(
        &mut self,
        index: &CardIndex,
        picked: Option<&Picked>,
        reveal: bool,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let p = palette();
        let rows = {
            let nav = self.core.nav.read(cx);
            let store = self.core.store.read(cx);
            let state = LaneState {
                order: nav.lane_order.clone(),
                collapsed: BTreeSet::new(),
                hide_background: !nav.show_background(),
            };
            let mut rows = BoardRows::build(&store.fleet, nav.lane_grouping, &state);
            for row in &mut rows {
                for (_, cards) in &mut row.columns {
                    cards.retain(|card| shown(card, picked, &nav.board_t1, index));
                    nav.board_sort.sort(cards, index);
                }
            }
            rows.retain(|row| !row.is_empty() && !store.hides_name(&row.title));
            rows
        };
        let gap = self.width.gap(cx);
        let count = Bucket::GROUP_ORDER.len();
        let headers =
            div()
                .flex()
                .flex_shrink_0()
                .gap(gap)
                .children(Bucket::GROUP_ORDER.into_iter().map(|bucket| {
                    let cards: usize = (rows.iter())
                        .flat_map(|row| row.columns.iter().filter(|(b, _)| *b == bucket))
                        .map(|(_, cards)| cards.len())
                        .sum();
                    div()
                        .w(width)
                        .flex_shrink_0()
                        .h(px(HEADER_HEIGHT))
                        .px(px(12.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.surface1)
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .size(px(8.))
                                .rounded_full()
                                .bg(ui::bucket_color(bucket).unwrap_or(p.extra_muted)),
                        )
                        .child(div().text_color(p.foreground).child(bucket.label()))
                        .child(div().text_color(p.extra_muted).child(cards.to_string()))
                }));
        if reveal
            && let Some(ix) = rows.iter().position(|row| {
                (row.columns.iter()).any(|(_, cards)| cards.iter().any(|c| is_picked(c, picked)))
            })
        {
            self.rows_scroll.scroll_to_item(ix);
        }
        // Cards take the wheel before the rows do, so Cmd/Ctrl+wheel over
        // them resizes the columns instead of scrolling.
        let mut body = div()
            .id("board-rows")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&self.rows_scroll)
            .flex()
            .flex_col()
            .gap(px(16.))
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                if this.width.wheel(event, |this| &mut this.width, cx) {
                    cx.stop_propagation();
                }
            }));
        for row in &rows {
            let color = self.lane_color(row.kind, &row.key, row.color.as_deref(), cx);
            let total: usize = row.columns.iter().map(|(_, cards)| cards.len()).sum();
            let header = div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(4.))
                .child(
                    div()
                        .flex_shrink_0()
                        .size(px(8.))
                        .rounded_full()
                        .bg(color.unwrap_or(p.extra_muted)),
                )
                .child(
                    div()
                        .text_color(color.unwrap_or(p.foreground))
                        .child(row.title.clone()),
                )
                .child(div().text_color(p.extra_muted).child(total.to_string()));
            let mut cells = div().flex().gap(gap);
            for (bucket, cards) in &row.columns {
                let mut cell = div()
                    .id(SharedString::from(format!(
                        "board-row-{}-{}",
                        row.key,
                        bucket.label()
                    )))
                    .w(width)
                    .flex_shrink_0()
                    .min_h(px(24.))
                    .p(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface1)
                    .flex()
                    .flex_col()
                    .gap(px(6.));
                for card in cards {
                    cell = cell.child(self.card(card, None, index, is_picked(card, picked), cx));
                }
                cells = cells.child(cell);
            }
            body = body.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(header)
                    .child(cells),
            );
        }
        let sort = self.core.nav.read(cx).board_sort;
        let newest = (rows.iter().flat_map(|row| &row.columns))
            .flat_map(|(_, cards)| cards)
            .filter_map(|card| sort.time(card, index))
            .max();
        self.keep_ages_current(newest, cx);
        let sheet_width =
            px(COLUMNS_PADDING * 2.) + width * count as f32 + gap * (count - 1) as f32;
        div()
            .id("board-columns")
            .size_full()
            .flex()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.side.handle)
            .child(
                div()
                    .w(sheet_width)
                    .flex_shrink_0()
                    .h_full()
                    .p(px(COLUMNS_PADDING))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(headers)
                    .child(body),
            )
    }

    /// A workspace's card. `lane` is the line naming its lane, if any.
    fn card(
        &self,
        row: &SidebarRow,
        lane: Option<AnyElement>,
        index: &CardIndex,
        singled: bool,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let p = palette();
        let age = (self.core.nav.read(cx).board_sort.time(row, index))
            .map(time_ago)
            .filter(|ago| !ago.is_empty());
        let core = self.core.clone();
        let host = row.host.clone();
        let host_name = self.core.store.read(cx).fleet.host_name(&host).to_string();
        let workspace = row.workspace_id.clone();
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
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .child(row.project_name.clone()),
                    )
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
                    })
                    .when_some(age, |line, age| {
                        line.child(div().flex_1())
                            .child(div().flex_shrink_0().text_color(p.extra_muted).child(age))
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
                    crate::workspace_archive::workspace_menu(menu, &core, &host, &workspace, cx)
                }
            })
    }

    /// A lane's colour as Lanes shows it, for a label lane while lanes are
    /// coloured.
    fn lane_color(&self, kind: LaneKind, key: &str, color: Option<&str>, cx: &App) -> Option<Rgba> {
        let nav = self.core.nav.read(cx);
        (kind == LaneKind::Label && nav.colored_lanes)
            .then(|| colors::index(key, color, &nav.lane_color_choices))
            .map(|swatch| rgb(theme::LANE_COLORS[swatch].1))
    }

    /// A card's lane, as Lanes names and colours it. A background card's
    /// tag already says it is in Lanes' Background lane.
    fn lane_line(&self, lane: &CardLane, cx: &App) -> Option<AnyElement> {
        let store = self.core.store.read(cx);
        if lane.kind == LaneKind::Background || store.hides_name(&lane.title) {
            return None;
        }
        let color = self.lane_color(lane.kind, &lane.key, lane.color.as_deref(), cx);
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

    /// Draws again now and then while drawn, so the cards' "3m ago"s keep
    /// up when nothing in the fleet changes, as the Fleet layout's do.
    fn keep_ages_current(&mut self, newest: Option<&str>, cx: &mut Context<Self>) {
        let after = newest
            .and_then(|at| fleet::clock::ago_redraw_after(at, crate::app::store::now_millis()));
        let Some(after) = after else {
            return;
        };
        let due = Instant::now() + after;
        let queued = self.ages_timer.as_ref().map(|(due, _)| *due);
        if !fleet::clock::ages_timer_needs_replacing(queued, due) {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            let _ = this.update(cx, |this, cx| {
                this.ages_timer = None;
                cx.notify();
            });
        });
        self.ages_timer = Some((due, task));
    }
}

fn is_picked(row: &SidebarRow, picked: Option<&Picked>) -> bool {
    picked.is_some_and(|p| p.host == row.host && p.workspace == row.workspace_id)
}

/// The picked card shows whatever the filter says, or History would point
/// at nothing.
fn shown(
    row: &SidebarRow,
    picked: Option<&Picked>,
    chosen: &BTreeSet<String>,
    index: &CardIndex,
) -> bool {
    is_picked(row, picked)
        || t1_matches(chosen, || {
            (index.card(&row.host, &row.workspace_id))
                .map(|card| card.t1.clone())
                .unwrap_or_default()
        })
}

/// Whether a card shows under the t1 filter `chosen`: with none chosen
/// always, else when any of its t1s is. `keys` is only worked out then,
/// as most of the time nothing is chosen.
fn t1_matches(chosen: &BTreeSet<String>, keys: impl FnOnce() -> BTreeSet<String>) -> bool {
    chosen.is_empty() || !keys().is_disjoint(chosen)
}

struct RowsToggle {
    core: Core,
}

impl crate::toolbars::ToolbarItem for RowsToggle {
    fn id(&self) -> &str {
        "board.rows"
    }
    fn title(&self) -> SharedString {
        "Board: lane rows".into()
    }
    fn home(&self) -> (&'static str, crate::toolbars::Side) {
        (crate::toolbars::LAYOUT, crate::toolbars::Side::Left)
    }
    fn order(&self) -> i32 {
        1
    }
    fn shows_in(&self, layout: &str, _: &App) -> bool {
        layout == "board"
    }
    fn render(&self, _: &mut Window, cx: &mut App) -> Option<AnyElement> {
        let nav = self.core.nav.clone();
        let (on, grouping) = {
            let nav = nav.read(cx);
            (nav.board_rows, nav.lane_grouping)
        };
        Some(
            Button::new("board-rows")
                .ghost()
                .xsmall()
                .label("Rows")
                .selected(on)
                .tooltip(format!(
                    "A row per lane, by {} as Lanes groups them",
                    grouping.label().to_lowercase()
                ))
                .on_click(move |_, _, cx| nav.update(cx, |nav, cx| nav.set_board_rows(!on, cx)))
                .into_any_element(),
        )
    }
}

struct SortPicker {
    core: Core,
}

impl crate::toolbars::ToolbarItem for SortPicker {
    fn id(&self) -> &str {
        "board.sort"
    }
    fn title(&self) -> SharedString {
        "Board: sort".into()
    }
    fn home(&self) -> (&'static str, crate::toolbars::Side) {
        (crate::toolbars::LAYOUT, crate::toolbars::Side::Left)
    }
    fn order(&self) -> i32 {
        2
    }
    fn shows_in(&self, layout: &str, _: &App) -> bool {
        layout == "board"
    }
    fn render(&self, _: &mut Window, cx: &mut App) -> Option<AnyElement> {
        let p = palette();
        let nav = self.core.nav.clone();
        let current = nav.read(cx).board_sort;
        Some(
            Button::new("board-sort")
                .ghost()
                .xsmall()
                .tooltip("How each column orders its cards")
                .child(div().text_color(p.muted).child("Sort"))
                .child(div().text_color(p.foreground).child(current.label()))
                .child(ui::icon("chevron-down", 12., p.muted))
                .dropdown_menu(move |mut menu, _, cx| {
                    let current = nav.read(cx).board_sort;
                    for sort in BoardSort::ALL {
                        let nav = nav.clone();
                        menu = menu.item(
                            PopupMenuItem::new(sort.label())
                                .checked(sort == current)
                                .on_click(move |_, _, cx| {
                                    nav.update(cx, |nav, cx| nav.set_board_sort(sort, cx))
                                }),
                        );
                    }
                    menu
                })
                .into_any_element(),
        )
    }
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
