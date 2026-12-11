//! Collapsed lanes as tabs, and collapsed bands as one tab each.

use std::collections::HashSet;
use std::rc::Rc;

use fleet::lanes::Lane;

use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    ScrollWheelEvent, StatefulInteractiveElement, Styled, div, point, px, rgb,
};

use gpui_kit::prelude::FluentBuilder;

use crate::theme::{self, palette, size, with_alpha};

use super::*;

/// One tab in the collapsed strip: a collapsed band, by key, or a lane
/// collapsed on its own.
enum Collapsed {
    Band(String),
    Lane(Rc<Lane>),
}

impl Collapsed {
    fn path(&self) -> Vec<Option<String>> {
        match self {
            Collapsed::Band(band) => fleet::bands::prefix_of(band).unwrap_or_default(),
            Collapsed::Lane(lane) => lane.path.clone(),
        }
    }

    fn tier(&self, depth: usize) -> Option<String> {
        let path = self.path();
        // Below t1, a box named for a tab's own last tier would only repeat
        // the tab. t1 keeps its old behaviour of boxing such a lane anyway.
        if depth > 0 && path.len() <= depth + 1 {
            return None;
        }
        path.get(depth).cloned().flatten()
    }
}

// Only neighbours are grouped, so the strip keeps the board's order.
fn runs_at(items: Vec<Collapsed>, depth: usize) -> Vec<(Option<String>, Vec<Collapsed>)> {
    let mut runs: Vec<(Option<String>, Vec<Collapsed>)> = Vec::new();
    for item in items {
        let tier = item.tier(depth);
        match runs.last_mut() {
            Some((last, run)) if tier.is_some() && *last == tier => run.push(item),
            _ => runs.push((tier, vec![item])),
        }
    }
    runs
}

impl Lanes {
    pub(super) fn collapsed_tabs(&self, lanes: &LaneSet, cx: &mut Context<Self>) -> AnyElement {
        // While finding: tabs that match lit up, the rest dimmed.
        let lit = self
            .find
            .as_ref()
            .filter(|find| find.active)
            .map(|find| find.collapsed.clone());
        let pointed = self
            .find
            .as_ref()
            .and_then(|find| find.pointed_lane().map(str::to_string));
        // A lane in a collapsed band shows as its outermost collapsed band's
        // tab, once, where the band's first lane would be.
        let collapsed = self.core.nav.read(cx).lane_collapsed.clone();
        let mut bands_seen: HashSet<String> = HashSet::new();
        let mut items: Vec<Collapsed> = Vec::new();
        for lane in lanes.iter().filter(|lane| lane.collapsed) {
            let band = fleet::bands::bands_of(&lane.key)
                .into_iter()
                .find(|band| collapsed.contains(band));
            if let Some(band) = band {
                if bands_seen.insert(band.clone()) {
                    items.push(Collapsed::Band(band));
                }
                continue;
            }
            items.push(Collapsed::Lane(lane.clone()));
        }
        let tabs = self.nested_tabs(items, 0, lanes, lit.as_deref(), pointed.as_deref(), cx);
        self.tab_strip(tabs, cx)
    }

    fn nested_tabs(
        &self,
        items: Vec<Collapsed>,
        depth: usize,
        lanes: &LaneSet,
        lit: Option<&HashSet<String>>,
        pointed: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut tabs: Vec<AnyElement> = Vec::new();
        for (tier, run) in runs_at(items, depth) {
            match tier.filter(|_| run.len() > 1) {
                Some(name) => {
                    let mut prefix = run[0].path();
                    prefix.truncate(depth + 1);
                    let inner = self.nested_tabs(run, depth + 1, lanes, lit, pointed, cx);
                    tabs.push(self.tier_box(&prefix, &name, inner, cx));
                }
                None => tabs.extend(
                    (run.iter())
                        .map(|item| self.collapsed_tab(item, lanes, depth, lit, pointed, cx)),
                ),
            }
        }
        tabs
    }

    fn collapsed_tab(
        &self,
        item: &Collapsed,
        lanes: &LaneSet,
        dropped: usize,
        lit: Option<&HashSet<String>>,
        pointed: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match item {
            Collapsed::Band(band) => self.band_tab(lanes, band, dropped, cx),
            Collapsed::Lane(lane) => self.lane_tab(lane, dropped, lit, pointed, cx),
        }
    }

    fn tier_box(
        &self,
        prefix: &[Option<String>],
        name: &str,
        tabs: Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette();
        let base = self.tier_color(prefix, cx);
        let inner = prefix.len() > 1;
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(4.))
            // Sized so a 24px small tab fits inside a nested box inside the
            // 30px strip.
            .h(px(if inner { 26. } else { 28. }))
            .pl(px(if inner { 6. } else { 8. }))
            .pr(px(if inner { 0. } else { 2. }))
            .rounded(px(if inner { 6. } else { 7. }))
            .border_1()
            .border_color(base)
            .bg(colors::tint(p.surface0, base, 0.18))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(size::sm())
                    .font_weight(gpui_kit::gpui::FontWeight::SEMIBOLD)
                    .text_color(p.muted)
                    .child(name.to_string()),
            )
            .children(tabs)
            .into_any_element()
    }

    fn lane_tab(
        &self,
        lane: &Rc<Lane>,
        dropped: usize,
        lit: Option<&HashSet<String>>,
        pointed: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette();
        {
            let style = self.lane_style(lane, cx);
            let found = lit.map(|lit| lit.contains(&lane.key));
            let singled = pointed == Some(lane.key.as_str());
            let dot = style
                .swatch
                .map(|index| rgb(theme::LANE_COLORS[index].1))
                .unwrap_or(p.extra_muted);
            let key = lane.key.clone();
            let description = format!("Restore {} ({} cards)", lane.title, lane.cards.len());
            Button::new(eid("lane-restore", &lane.key))
                .small()
                .ghost()
                .flex_shrink_0()
                .bg(style.column)
                .border_1()
                .border_color(p.border)
                .rounded(px(6.))
                .when(found == Some(true), |tab| tab.border_color(p.accent))
                .when(singled, |tab| {
                    tab.border_2()
                        .border_color(p.accent)
                        .bg(with_alpha(p.accent, 0.25))
                })
                .when(found == Some(false), |tab| tab.opacity(0.35))
                .accessibility_label(description.clone())
                .tooltip(description)
                .child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(dot))
                .child(div().min_w(px(0.)).max_w(px(152.)).truncate().child(
                    if dropped > 0 && lane.path.len() > dropped {
                        fleet::tiers::title(&lane.path[dropped..])
                    } else {
                        lane.title.clone()
                    },
                ))
                .child(
                    div()
                        .text_size(size::sm())
                        .text_color(p.extra_muted)
                        .child(lane.cards.len().to_string()),
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.restore_lane(&key, window, cx);
                }))
                .into_any_element()
        }
    }

    fn tab_strip(&self, tabs: Vec<AnyElement>, cx: &mut Context<Self>) -> AnyElement {
        div()
            .relative()
            .flex_1()
            .min_w(px(0.))
            .h(px(30.))
            .child(
                div()
                    .id("collapsed-lane-tabs")
                    .size_full()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(&self.collapsed_scroll)
                    .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                        let delta = event.delta.pixel_delta(px(16.));
                        if delta.x == px(0.) && delta.y != px(0.) {
                            let old = this.collapsed_scroll.offset();
                            let maximum = this.collapsed_scroll.max_offset().x;
                            this.collapsed_scroll.set_offset(point(
                                (old.x + delta.y).clamp(-maximum, px(0.)),
                                old.y,
                            ));
                            cx.stop_propagation();
                            // The tabs sit in a toolbar the shell draws.
                            this.core.toolbars.update(cx, |_, cx| cx.notify());
                        }
                    }))
                    // The strip takes the title bar's room when it is there,
                    // and only its tabs keep the window from being dragged.
                    .children(
                        tabs.into_iter()
                            .map(|tab| div().flex_shrink_0().occlude().child(tab)),
                    ),
            )
            .child(
                Scrollbar::horizontal(&self.collapsed_scroll)
                    .mode(ScrollbarMode::Hover)
                    .viewport_from_layout(),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleet::lanes::LaneKind;
    use fleet::tiers::Path;

    fn path(parts: &[&str]) -> Path {
        (parts.iter())
            .map(|s| (!s.is_empty()).then(|| s.to_string()))
            .collect()
    }

    fn lane(parts: &[&str]) -> Collapsed {
        let path = path(parts);
        Collapsed::Lane(Rc::new(Lane {
            key: fleet::tiers::lane_key(&path),
            kind: LaneKind::Label,
            title: fleet::tiers::title(&path),
            color: None,
            path,
            collapsed: true,
            hosts: Vec::new(),
            cards: Vec::new(),
            workspaces: Vec::new(),
        }))
    }

    fn band(parts: &[&str]) -> Collapsed {
        Collapsed::Band(fleet::bands::key(&path(parts)))
    }

    #[test]
    fn neighbouring_tabs_under_one_t1_share_a_box_and_others_stand_alone() {
        let runs = runs_at(
            vec![
                lane(&[""]),
                band(&["home", "search"]),
                lane(&["home", "docs", "drafts"]),
                lane(&["work", "infra"]),
                lane(&[""]),
                lane(&[""]),
                band(&["home", "garden"]),
            ],
            0,
        );
        let shape: Vec<(Option<&str>, usize)> = (runs.iter())
            .map(|(t1, run)| (t1.as_deref(), run.len()))
            .collect();
        // Lanes under no t1 are never boxed together; home's second run is
        // apart from its first, so the order stays the board's.
        assert_eq!(
            shape,
            [
                (None, 1),
                (Some("home"), 2),
                (Some("work"), 1),
                (None, 1),
                (None, 1),
                (Some("home"), 1),
            ]
        );
    }

    #[test]
    fn inside_a_box_neighbours_under_one_t2_share_a_box_of_their_own() {
        let runs = runs_at(
            vec![
                lane(&["work", "arch", "events"]),
                lane(&["work", "ops", "oncall"]),
                lane(&["work", "ops", "audit"]),
                band(&["work", "helpers"]),
                lane(&["work", "ops"]),
                lane(&["work", "ops", "cleanup"]),
            ],
            1,
        );
        let shape: Vec<(Option<&str>, usize)> = (runs.iter())
            .map(|(tier, run)| (tier.as_deref(), run.len()))
            .collect();
        // A band or lane whose last tier is that t2 is no deeper than a box
        // for it would be, so stands alone; and splits ops' run in two.
        assert_eq!(
            shape,
            [
                (Some("arch"), 1),
                (Some("ops"), 2),
                (None, 1),
                (None, 1),
                (Some("ops"), 1),
            ]
        );
    }
}
