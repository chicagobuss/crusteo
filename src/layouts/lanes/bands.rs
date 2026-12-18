//! The tier bands over the lanes: a bar over each t1, and each t2, that
//! holds more than one lane ([`fleet::bands`]). A band's lanes always sit
//! together; its bar moves it among its siblings and collapses it to one tab.

use fleet::HostId;
use std::collections::HashSet;

use fleet::bands::DEPTHS;
use fleet::lanes::{Lane, LaneKind};
use fleet::tiers::Path;
use gpui_kit::component::Icon;
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::gpui::{
    AnyElement, App, ClickEvent, Context, FontWeight, IntoElement, ParentElement, Pixels, Rgba,
    Styled, Window, div, px, rgb,
};

use crate::theme::{self, palette, size};
use crate::ui;
use crate::widgets::lane_color_picker;

use super::*;

/// One row of bars: t1's, then t2's under it.
pub(super) const BAND_HEIGHT: f32 = 26.;

/// The bands drawn as bars, by key: those of t1 and t2 holding more than one
/// of `lanes` (every lane, collapsed or not, so a bar stays as its lanes
/// fold away).
pub(super) fn drawn_bands(lanes: &[Rc<Lane>]) -> HashSet<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut drawn: HashSet<String> = HashSet::new();
    for lane in lanes {
        for depth in 0..DEPTHS {
            if let Some(prefix) = band_at(lane, depth) {
                let key = fleet::bands::key(&prefix);
                if !seen.insert(key.clone()) {
                    drawn.insert(key);
                }
            }
        }
    }
    drawn
}

/// The band of `lane` at `depth` (0 for t1), when it has that tier.
fn band_at(lane: &Lane, depth: usize) -> Option<Path> {
    (lane.kind == LaneKind::Label && lane.path.len() > depth).then(|| lane.path[..=depth].to_vec())
}

/// The drawn band of `lane` at `depth`, by key.
fn drawn_at(lane: &Lane, depth: usize, drawn: &HashSet<String>) -> Option<String> {
    band_at(lane, depth)
        .map(|prefix| fleet::bands::key(&prefix))
        .filter(|key| drawn.contains(key))
}

/// How many of `lane`'s tiers the bars over it name: through its innermost
/// drawn band.
pub(super) fn named_tiers(lane: &Lane, drawn: &HashSet<String>) -> usize {
    (0..DEPTHS)
        .rev()
        .find(|&depth| drawn_at(lane, depth, drawn).is_some())
        .map_or(0, |depth| depth + 1)
}

/// How many rows of strips each of `visible` has over it, of the `rows` the
/// board has: as many as its own bars take, so no lane sits under an empty
/// row; a lane in no band one, level with the lanes under a t1 bar alone.
pub(super) fn lane_rows(visible: &[Rc<Lane>], rows: usize, drawn: &HashSet<String>) -> Vec<usize> {
    (visible.iter())
        .map(|lane| named_tiers(lane, drawn).max(rows.min(1)))
        .collect()
}

/// How many rows of bars `visible` needs: none, t1's, or t1's and t2's.
pub(super) fn band_rows(visible: &[Rc<Lane>], drawn: &HashSet<String>) -> usize {
    (0..DEPTHS)
        .rev()
        .find(|&depth| {
            visible
                .iter()
                .any(|lane| drawn_at(lane, depth, drawn).is_some())
        })
        .map_or(0, |depth| depth + 1)
}

/// The values of `band`'s tier beside it, under the same tiers above, in
/// the order their lanes have in `order`: what Reef is told when the band
/// moves. None for a band with no value of its own, or with no sibling.
fn sibling_values(order: &[String], band: &str) -> Option<Vec<String>> {
    let prefix = fleet::bands::prefix_of(band)?;
    let (last, parent) = prefix.split_last()?;
    last.as_ref()?;
    let mut values: Vec<String> = Vec::new();
    for path in order
        .iter()
        .filter_map(|key| fleet::tiers::path_of_key(key))
    {
        if path.len() > parent.len()
            && path[..parent.len()] == *parent
            && let Some(value) = &path[parent.len()]
            && !values.contains(value)
        {
            values.push(value.clone());
        }
    }
    (values.len() > 1).then_some(values)
}

/// A band's name: its last tier's value.
fn band_title(key: &str) -> String {
    let prefix = fleet::bands::prefix_of(key).unwrap_or_default();
    prefix
        .last()
        .cloned()
        .flatten()
        .unwrap_or_else(|| "–".into())
}

/// The tier value a band's colour is kept on: its last tier's, as its bar
/// is titled; none for a band of lanes missing that tier.
fn band_value(key: &str) -> Option<String> {
    fleet::bands::prefix_of(key)?.last().cloned().flatten()
}

impl Lanes {
    /// A band's colour, as an index into [`theme::LANE_COLORS`]: this
    /// desktop's own pick, else its value's at Reef.
    fn band_swatch(&self, key: &str, cx: &App) -> usize {
        let fleet = &self.core.store.read(cx).fleet;
        let title = band_title(key);
        let named = fleet::tiers::style(fleet, &title).color;
        let nav = self.core.nav.read(cx);
        colors::index(key, Some(&named), &nav.lane_color_choices)
    }

    fn band_color(&self, key: &str, cx: &App) -> Rgba {
        rgb(theme::LANE_COLORS[self.band_swatch(key, cx)].1)
    }

    /// A band bar's colour dot: with coloured lanes on, the picker for the
    /// whole band. The pick is kept on the band's tier value, at Reef for
    /// every client in reef mode, so the band's lanes take it until one is
    /// given its own.
    fn band_dot(&self, key: &str, width: Pixels, cx: &App) -> AnyElement {
        let swatch = self.band_swatch(key, cx);
        let editable = self.core.nav.read(cx).colored_lanes;
        let Some(value) = band_value(key).filter(|_| editable) else {
            return div()
                .size(px(10.))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgb(theme::LANE_COLORS[swatch].1))
                .into_any_element();
        };
        let nav = self.core.nav.clone();
        let store = self.core.store.clone();
        let label = key;
        let key = key.to_string();
        lane_color_picker::picker_titled(label, "Band color", swatch, width, move |index, _, cx| {
            nav.update(cx, |nav, cx| nav.set_lane_color(&key, index, cx));
            let Some(hex) = theme::lane_swatch_hex(index) else {
                return;
            };
            let edit = serde_json::json!({
                "op": "tier_color", "value": value, "color": hex,
            });
            let Some(shared) = store.update(cx, |store, cx| store.edit_tiers(edit, cx)) else {
                return;
            };
            // Once Reef has it, this desktop's own choice would only hide a
            // later change made elsewhere.
            let (nav, key) = (nav.clone(), key.clone());
            cx.spawn(async move |cx| {
                if shared.await.is_ok() {
                    nav.update(cx, |nav, cx| nav.clear_lane_color(&key, cx));
                }
            })
            .detach();
        })
        .into_any_element()
    }

    /// The strips over a column, `rows` of them ([`lane_rows`]): a row per
    /// depth of bars, each its band's colour, unbroken across the band's
    /// lanes and the gaps between them; blank over a lane in no band, so
    /// its header is level with those under a t1 bar alone.
    /// The bands' names and buttons are laid over them ([`Self::band_bars`]).
    pub(super) fn band_strip(
        &self,
        lanes: &[Rc<Lane>],
        ix: usize,
        width: Pixels,
        rows: usize,
        drawn: &HashSet<String>,
        cx: &App,
    ) -> AnyElement {
        let p = palette();
        let mut strips = div().flex_shrink_0().flex().flex_col();
        for depth in 0..rows {
            let strip = div().h(px(BAND_HEIGHT)).flex_shrink_0().pb(px(3.));
            let Some(band) = drawn_at(&lanes[ix], depth, drawn) else {
                strips = strips.child(strip);
                continue;
            };
            let ours = |other: Option<&Rc<Lane>>| {
                other.is_some_and(|lane| drawn_at(lane, depth, drawn).as_ref() == Some(&band))
            };
            let first = !ours(ix.checked_sub(1).and_then(|ix| lanes.get(ix)));
            let last = !ours(lanes.get(ix + 1));
            let base = self.band_color(&band, cx);
            let mut segment = div()
                .h_full()
                // Over the gap to the next lane of the band too.
                .w(if last {
                    width
                } else {
                    width + self.width.gap(cx)
                })
                .bg(colors::tint(p.surface1, base, 0.32))
                .border_t_2()
                .border_color(base);
            if first {
                segment = segment.rounded_tl(px(6.)).rounded_bl(px(6.));
            }
            if last {
                segment = segment.rounded_tr(px(6.)).rounded_br(px(6.));
            }
            strips = strips.child(strip.child(segment));
        }
        strips.into_any_element()
    }

    /// Each band's name and buttons, laid over its strips across the part
    /// of it in view, so both stay in sight however far the board is
    /// scrolled along a band wider than the view. `spans` is each column's
    /// start and width on the board, `in_view` the board's part in view.
    pub(super) fn band_bars(
        &self,
        lanes: &[Rc<Lane>],
        spans: &[(Pixels, Pixels)],
        in_view: (Pixels, Pixels),
        rows: usize,
        drawn: &HashSet<String>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let p = palette();
        let mut bars = Vec::new();
        for depth in 0..rows {
            let mut ix = 0;
            while ix < lanes.len() {
                let Some(band) = drawn_at(&lanes[ix], depth, drawn) else {
                    ix += 1;
                    continue;
                };
                let from = ix;
                while ix + 1 < lanes.len()
                    && drawn_at(&lanes[ix + 1], depth, drawn).as_ref() == Some(&band)
                {
                    ix += 1;
                }
                let to = ix;
                ix += 1;
                // The part in view, a little in from the view's edges.
                let edge = px(10.);
                let (band_left, band_right) = (spans[from].0, spans[to].0 + spans[to].1);
                let seen_left = band_left.max(in_view.0 + edge);
                let seen_right = band_right.min(in_view.1 - edge);
                if seen_right - seen_left < px(40.) {
                    continue;
                }
                let dot = self.band_dot(&band, seen_right - seen_left, cx);
                // Each agent once, however many of the band's lanes it is in.
                let agents: HashSet<(&HostId, &str)> = (lanes[from..=to].iter())
                    .flat_map(|lane| &lane.cards)
                    .map(|card| (&card.host, card.agent_id.as_str()))
                    .collect();
                let button = |id: &str, icon: &str, tip: &'static str| {
                    Button::new(eid_parts(id, &[&band]))
                        .icon(Icon::empty().path(icon))
                        .ghost()
                        .xsmall()
                        .tooltip(tip)
                };
                let left = button("band-left", "icons/chevron-left.svg", "Move band left")
                    .on_click(cx.listener({
                        let key = band.clone();
                        move |this, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.move_band(&key, -1, cx);
                        }
                    }));
                let right = button("band-right", "icons/chevron-right.svg", "Move band right")
                    .on_click(cx.listener({
                        let key = band.clone();
                        move |this, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.move_band(&key, 1, cx);
                        }
                    }));
                let fold = button(
                    "band-collapse",
                    "icons/fold-horizontal.svg",
                    "Collapse band into the tabs above",
                )
                .on_click(cx.listener({
                    let key = band.clone();
                    move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.hide_band(&key, window, cx);
                    }
                }));
                bars.push(
                    div()
                        .absolute()
                        // Under the strip's top border, over the strip.
                        .top(px(depth as f32 * BAND_HEIGHT + 2.))
                        .h(px(BAND_HEIGHT - 5.))
                        .left(seen_left)
                        .w(seen_right - seen_left)
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .pl(if seen_left == band_left {
                            px(HEADER_PADDING)
                        } else {
                            px(2.)
                        })
                        .pr(if seen_right == band_right {
                            px(HEADER_PADDING)
                        } else {
                            px(2.)
                        })
                        .child(dot)
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .child(band_title(&band)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(size::sm())
                                .text_color(p.muted)
                                .child(agents.len().to_string()),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .child(left)
                                .child(right)
                                .child(fold),
                        )
                        .into_any_element(),
                );
            }
        }
        bars
    }

    /// Moves a band, all its lanes, one place among its siblings in sight.
    /// In reef mode the new order of its tier's values there goes to Reef
    /// too, so every client sorts them so.
    fn move_band(&mut self, band: &str, step: isize, cx: &mut Context<Self>) {
        let keys: Vec<String> = self.lanes(cx).iter().map(|lane| lane.key.clone()).collect();
        let collapsed = self.core.nav.read(cx).lane_collapsed.clone();
        let moved = fleet::bands::step(&keys, band, fleet::bands::Step::By(step), &collapsed);
        self.core
            .nav
            .update(cx, |nav, cx| nav.reorder_lane(&keys, band, step, cx));
        if let Some(values) = moved
            .as_deref()
            .and_then(|order| sibling_values(order, band))
        {
            let edit = serde_json::json!({"op": "tier_order", "values": values});
            let shared = (self.core.store).update(cx, |store, cx| store.edit_tiers(edit, cx));
            // This desktop's order moved already; Reef's follows, or says why not.
            if let Some(task) = shared {
                task.detach();
            }
        }
    }

    /// Collapses a band's lanes into one tab.
    fn hide_band(&mut self, band: &str, window: &mut Window, cx: &mut Context<Self>) {
        let focused_in_band = (self.focused_lane.as_ref())
            .is_some_and(|focused| fleet::bands::bands_of(focused).iter().any(|b| b == band));
        self.core
            .nav
            .update(cx, |nav, cx| nav.set_lane_collapsed(band, true, cx));
        if focused_in_band {
            self.focused_lane = None;
            self.focused_agent = None;
            self.move_column(0, cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn tier_color(&self, prefix: &[Option<String>], cx: &App) -> Rgba {
        self.band_color(&fleet::bands::key(prefix), cx)
    }

    /// A collapsed band's tab: its name and agents, in its colour. It says
    /// its path but the first `dropped` tiers, which a box around it says.
    pub(super) fn band_tab(
        &self,
        lanes: &[Rc<Lane>],
        band: &str,
        dropped: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette();
        let base = self.band_color(band, cx);
        let agents: HashSet<(&HostId, &str)> = (lanes.iter())
            .filter(|lane| fleet::bands::bands_of(&lane.key).iter().any(|b| b == band))
            .flat_map(|lane| &lane.cards)
            .map(|card| (&card.host, card.agent_id.as_str()))
            .collect();
        // Its path, as a collapsed lane's tab has: out of its bars, a t2
        // band would not say which t1 it is under, unless its box does.
        let prefix = fleet::bands::prefix_of(band);
        let whole = (prefix.as_deref())
            .map(fleet::tiers::title)
            .unwrap_or_else(|| band_title(band));
        let title = (prefix.as_deref())
            .filter(|prefix| prefix.len() > dropped)
            .map(|prefix| fleet::tiers::title(&prefix[dropped..]))
            .unwrap_or_else(|| whole.clone());
        let description = format!("Restore the {whole} band ({} agents)", agents.len());
        let key = band.to_string();
        Button::new(eid("band-restore", band))
            .small()
            .ghost()
            .flex_shrink_0()
            .bg(colors::tint(p.surface1, base, 0.32))
            .border_1()
            .border_color(base)
            .rounded(px(6.))
            .accessibility_label(description.clone())
            .tooltip(description)
            .child(ui::icon("layers", 12., p.muted))
            .child(
                div()
                    .min_w(px(0.))
                    .max_w(px(152.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .text_size(size::sm())
                    .text_color(p.extra_muted)
                    .child(agents.len().to_string()),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.core
                    .nav
                    .update(cx, |nav, cx| nav.set_lane_collapsed(&key, false, cx));
                cx.notify();
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_band_tells_reef_its_siblings_in_their_new_order() {
        let p = |parts: &[&str]| -> Path {
            (parts.iter())
                .map(|s| (!s.is_empty()).then(|| s.to_string()))
                .collect()
        };
        let order: Vec<String> = [
            p(&["work", "b"]),
            p(&["home", "y"]),
            p(&["home", "x"]),
            p(&["home", "x", "deep"]),
            p(&["home"]),
            p(&["work", "a"]),
        ]
        .iter()
        .map(|path| fleet::tiers::lane_key(path))
        .chain([fleet::lanes::UNPLACED.to_string()])
        .collect();
        let band = |parts: &[&str]| fleet::bands::key(&p(parts));
        assert_eq!(
            sibling_values(&order, &band(&["home"])),
            Some(vec!["work".into(), "home".into()])
        );
        assert_eq!(
            sibling_values(&order, &band(&["home", "x"])),
            Some(vec!["y".into(), "x".into()])
        );
        // Nothing to tell: a band of no value, or one with no sibling.
        assert_eq!(sibling_values(&order, &band(&["home", ""])), None);
        assert_eq!(sibling_values(&order, &band(&["", "x"])), None);
    }

    #[test]
    fn a_band_colour_is_kept_on_its_own_tier_value() {
        let p = |parts: &[&str]| -> Path {
            (parts.iter())
                .map(|s| (!s.is_empty()).then(|| s.to_string()))
                .collect()
        };
        let band = |parts: &[&str]| fleet::bands::key(&p(parts));
        // A t2 band's pick is on its t2, which the t3 lanes under it start
        // with (`fleet::tiers::color_value`), not on its t1.
        assert_eq!(
            band_value(&band(&["home", "search"])),
            Some("search".into())
        );
        assert_eq!(
            fleet::tiers::color_value(&p(&["home", "search", "testing"])),
            Some("search")
        );
        assert_eq!(band_value(&band(&["home"])), Some("home".into()));
        // A band of lanes missing its tier has no value to keep one on.
        assert_eq!(band_value(&band(&["home", ""])), None);
    }

    #[test]
    fn a_lane_header_names_only_the_tiers_its_bars_do_not() {
        let lane = |parts: &[&str]| -> Rc<Lane> {
            let path: Path = parts.iter().map(|s| Some(s.to_string())).collect();
            Rc::new(Lane {
                key: fleet::tiers::lane_key(&path),
                kind: LaneKind::Label,
                title: fleet::tiers::title(&path),
                color: None,
                path,
                collapsed: false,
                hosts: Vec::new(),
                cards: Vec::new(),
                workspaces: Vec::new(),
            })
        };
        let lanes = [
            lane(&["home"]),
            lane(&["home", "docs"]),
            lane(&["home", "search", "testing"]),
            lane(&["home", "search", "perf"]),
            lane(&["work", "infra"]),
        ];
        let drawn = drawn_bands(&lanes);
        let headings: Vec<String> = (lanes.iter())
            .map(|lane| super::super::header::heading(lane, named_tiers(lane, &drawn)))
            .collect();
        // home's bar names home, search's bar search; work holds one lane
        // and has no bar, so its lane says all of it.
        assert_eq!(
            headings,
            ["home", "docs", "testing", "perf", "work › infra"]
        );
    }

    #[test]
    fn only_lanes_under_a_t2_bar_take_the_second_row() {
        let lane = |parts: &[&str]| -> Rc<Lane> {
            let path: Path = parts.iter().map(|s| Some(s.to_string())).collect();
            Rc::new(Lane {
                key: fleet::tiers::lane_key(&path),
                kind: LaneKind::Label,
                title: fleet::tiers::title(&path),
                color: None,
                path,
                collapsed: false,
                hosts: Vec::new(),
                cards: Vec::new(),
                workspaces: Vec::new(),
            })
        };
        let lanes = [
            lane(&["home", "docs"]),
            lane(&["home", "search", "testing"]),
            lane(&["home", "search", "perf"]),
            lane(&["work", "infra"]),
            lane(&["work", "billing"]),
            lane(&["garden"]),
        ];
        let drawn = drawn_bands(&lanes);
        let rows = band_rows(&lanes, &drawn);
        assert_eq!(rows, 2);
        // search's lanes sit under its bar and home's; docs, under home's
        // alone, as work's lanes do; garden, in no band, is level with them.
        assert_eq!(lane_rows(&lanes, rows, &drawn), [1, 2, 2, 1, 1, 1]);
    }
}
