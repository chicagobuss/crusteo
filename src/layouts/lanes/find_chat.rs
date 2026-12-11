//! Find's left pane: hits in the open conversation, beside the fleet's.

use fleet::HostId;
use gpui_kit::gpui::{
    AnyElement, Bounds, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    Pixels, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use gpui_kit::prelude::FluentBuilder;

use super::Lanes;
use super::find::{find_ci, message_text, question, snippet};
use crate::layouts::paseo::ScrollMark;
use crate::theme::{palette, size, with_alpha};

const MAX_CHAT_HITS: usize = 500;
// Bounds what one open bar pulls from a daemon for a very long chat.
const MAX_PAGES: u32 = 25;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Side {
    Chat,
    Fleet,
}

pub(super) struct ChatFind {
    pub(super) host: HostId,
    pub(super) agent: String,
    title: String,
    hits: Vec<ChatHit>,
    selected: Option<usize>,
    before: ScrollMark,
    // Escape restores `before` only if Find scrolled the chat: otherwise
    // it would undo the user's own scrolling while the bar was open.
    moved: bool,
    pages: u32,
    start: Option<u64>,
    /// Where the history began when Find last asked for an older page. A
    /// read that ends with it still there (the host is offline, or said no)
    /// is not asked again, or each failure would ask at once for the next.
    asked_at: Option<Option<u64>>,
    has_older: bool,
    // Includes the last item's length because a streaming reply grows
    // without adding items.
    stamp: Option<(String, usize, Option<String>, usize)>,
    _watch: Subscription,
}

#[derive(Clone, Debug, PartialEq)]
struct ChatHit {
    item: String,
    mine: bool,
    at: String,
    snippet: String,
}

/// `items` oldest first, `query` already lower case; hits come back newest first.
fn chat_hits(items: &[&fleet::timeline::Item], query: &str, max: usize) -> Vec<ChatHit> {
    if query.is_empty() {
        return Vec::new();
    }
    items
        .iter()
        .rev()
        .filter_map(|item| {
            let text = message_text(&item.kind)?;
            let at = find_ci(text, query)?;
            Some(ChatHit {
                item: item.id.clone(),
                mine: matches!(item.kind, fleet::timeline::ItemKind::User { .. }),
                at: item.timestamp.clone(),
                snippet: snippet(text, at),
            })
        })
        .take(max)
        .collect()
}

// The bar floats over the board, so a hit scrolled to the top of the chat
// would land under it.
fn covered_top(bar: Option<Bounds<Pixels>>, view: Bounds<Pixels>) -> Pixels {
    let Some(bar) = bar else {
        return px(0.);
    };
    let across = bar.left() < view.right() && view.left() < bar.right();
    let over = bar.top() <= view.top() + px(1.) && bar.bottom() > view.top();
    if !(across && over && view.size.height > px(0.)) {
        return px(0.);
    }
    // In a short chat view the bar can cover nearly all of it.
    let most = view.size.height * 0.75;
    let clear = bar.bottom() - view.top() + px(12.);
    if clear > most { most } else { clear }
}

impl Lanes {
    pub(super) fn find_chat_target(&self) -> Option<(HostId, String)> {
        if let Some((_, host, agent)) = &self.focus_mode {
            return Some((host.clone(), agent.clone()));
        }
        let focused = self.focused_agent.as_ref()?;
        self.expanded
            .values()
            .any(|open| open == focused)
            .then(|| focused.clone())
    }

    pub(super) fn scope_find_chat(
        &mut self,
        host: &HostId,
        agent: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(find) = &self.find else {
            return;
        };
        if (find.chat.as_ref()).is_some_and(|chat| chat.host == *host && chat.agent == agent) {
            return;
        }
        self.drop_find_chat(false, cx);
        let view = self.conversation(host, agent, window, cx);
        let before = view.read(cx).scroll_mark(cx);
        let session = (self.core.store).update(cx, |store, cx| store.open_session(host, agent, cx));
        let _watch = cx.observe(&session, |this, _, cx| this.find_chat_grew(cx));
        let title = (self.core.store.read(cx).fleet.agent(host, agent))
            .map(|agent| agent.display_title())
            .unwrap_or_else(|| agent.to_string());
        let Some(find) = &mut self.find else {
            return;
        };
        find.chat = Some(ChatFind {
            host: host.clone(),
            agent: agent.to_string(),
            title,
            hits: Vec::new(),
            selected: None,
            before,
            moved: false,
            pages: 0,
            start: None,
            asked_at: None,
            has_older: false,
            stamp: None,
            _watch,
        });
        self.find_chat_grew(cx);
    }

    pub(super) fn drop_find_chat(&mut self, restore: bool, cx: &mut Context<Self>) {
        let Some(chat) = self.find.as_mut().and_then(|find| find.chat.take()) else {
            return;
        };
        if let Some(view) = self
            .conversations
            .get(&(chat.host.clone(), chat.agent.clone()))
        {
            view.update(cx, |view, cx| {
                view.set_find_mark(None, cx);
                if restore && chat.moved {
                    view.restore_scroll(&chat.before, cx);
                }
            });
        }
    }

    // Each page that lands notifies the session, which calls this again and
    // asks for the next: that loop is what reads history back.
    pub(super) fn find_chat_grew(&mut self, cx: &mut Context<Self>) {
        let query = self.find_query(cx);
        let store = self.core.store.read(cx);
        let Some(chat) = self.find.as_mut().and_then(|find| find.chat.as_mut()) else {
            return;
        };
        let Some(session) = store.session(&chat.host, &chat.agent) else {
            return;
        };
        let reading = session.read(cx).reading();
        let timeline = &session.read(cx).timeline;
        let start = timeline.cursor.as_ref().map(|cursor| cursor.start_seq);
        if start != chat.start {
            if chat.start.is_some() {
                chat.pages += 1;
            }
            chat.start = start;
        }
        chat.has_older = timeline.has_older;
        // A new query tries again, as for a host back online.
        if chat.stamp.as_ref().is_some_and(|stamp| stamp.0 != query) {
            chat.asked_at = None;
        }
        let searching = !query.is_empty() && question(&query).is_none();
        let stamp = (
            query.clone(),
            timeline.items().count(),
            timeline.items().next().map(|item| item.id.clone()),
            (timeline.items().last())
                .and_then(|item| message_text(&item.kind))
                .map_or(0, str::len),
        );
        if chat.stamp.as_ref() != Some(&stamp) {
            let chosen = (chat.selected)
                .and_then(|at| chat.hits.get(at))
                .map(|hit| hit.item.clone());
            chat.hits = if searching {
                chat_hits(&timeline.items().collect::<Vec<_>>(), &query, MAX_CHAT_HITS)
            } else {
                Vec::new()
            };
            chat.selected = chosen.and_then(|id| chat.hits.iter().position(|hit| hit.item == id));
            chat.stamp = Some(stamp);
            cx.notify();
        }
        let stuck = chat.asked_at == Some(start);
        let more = searching && chat.has_older && chat.pages < MAX_PAGES && !stuck && !reading;
        let (host, agent) = (chat.host.clone(), chat.agent.clone());
        if more {
            chat.asked_at = Some(start);
            (self.core.store).update(cx, |store, cx| {
                store.fetch_older_for_find(&host, &agent, cx)
            });
        }
    }

    pub(super) fn step_find_chat(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(chat) = self.find.as_mut().and_then(|find| find.chat.as_mut()) else {
            return;
        };
        if chat.hits.is_empty() {
            return;
        }
        let last = chat.hits.len() as isize - 1;
        let next = match chat.selected {
            None if delta > 0 => 0,
            None => last,
            Some(at) => (at as isize + delta).clamp(0, last),
        } as usize;
        self.point_find_chat(next, cx);
    }

    fn point_find_chat(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(chat) = self.find.as_mut().and_then(|find| find.chat.as_mut()) else {
            return;
        };
        let Some(hit) = chat.hits.get(at) else {
            return;
        };
        chat.selected = Some(at);
        chat.moved = true;
        let id = hit.item.clone();
        let key = (chat.host.clone(), chat.agent.clone());
        let bar = self.find.as_ref().and_then(|find| find.bar.get());
        if let Some(lane) =
            (self.expanded.iter()).find_map(|(lane, open)| (*open == key).then_some(lane))
        {
            self.reveal_column = Some(lane.clone());
        }
        if let Some(view) = self.conversations.get(&key) {
            let clear = covered_top(bar, view.read(cx).viewport());
            view.update(cx, |view, cx| {
                view.set_find_mark(Some(id.clone()), cx);
                view.reveal_item_below(id, clear, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn find_chat_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = (self.find.as_ref())
            .and_then(|find| find.chat.as_ref())
            .and_then(|chat| chat.selected);
        if chosen.is_none() {
            self.step_find_chat(1, cx);
            return;
        }
        self.drop_find_chat(false, cx);
        self.close_find(window, cx);
    }

    pub(super) fn find_chat_column(
        &self,
        active: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let find = self.find.as_ref()?;
        let chat = find.chat.as_ref()?;
        let p = palette();
        let query = find.input.read(cx).value().trim().to_string();
        let status = if query.is_empty() {
            String::new()
        } else if chat.has_older && chat.pages < MAX_PAGES {
            "· reading older history…".to_string()
        } else if chat.has_older {
            format!("· the last {} pages read", chat.pages)
        } else {
            "· all of it read".to_string()
        };
        let count = match chat.hits.len() {
            0 if query.is_empty() => String::new(),
            0 => "No matches".to_string(),
            1 => "1 match".to_string(),
            n if n >= MAX_CHAT_HITS => format!("{n}+ matches"),
            n => format!("{n} matches"),
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        for (at, hit) in chat.hits.iter().enumerate() {
            let chosen = chat.selected == Some(at);
            let ago = fleet::clock::time_ago(&hit.at);
            rows.push(
                div()
                    .id(SharedString::from(format!("find-chat-hit-{at}")))
                    .px(px(10.))
                    .py(px(5.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(chosen, |row| {
                        row.bg(with_alpha(p.accent, if active { 0.18 } else { 0.08 }))
                    })
                    .hover(|row| row.bg(p.surface2))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .text_size(px(11.))
                            .text_color(p.extra_muted)
                            .child(if hit.mine { "You" } else { "Agent" })
                            .when(!ago.is_empty(), |row| row.child("·").child(ago)),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(size::sm())
                            .text_color(p.foreground)
                            .child(hit.snippet.clone()),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.point_find_chat(at, cx);
                        this.find_chat_enter(window, cx);
                    }))
                    .into_any_element(),
            );
        }
        let header_color = if active { p.accent } else { p.extra_muted };
        Some(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .px(px(10.))
                        .pb(px(2.))
                        .flex()
                        .gap(px(6.))
                        .text_size(px(11.))
                        .text_color(header_color)
                        .child(div().flex_shrink_0().child("In this chat"))
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_color(p.muted)
                                .child(chat.title.clone()),
                        ),
                )
                .child(
                    div()
                        .px(px(10.))
                        .text_size(px(11.))
                        .text_color(p.extra_muted)
                        .child(format!("{count} {status}").trim().to_string()),
                )
                .child(
                    div()
                        .id("lanes-find-chat-hits")
                        .max_h(px(360.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .children(rows),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleet::timeline::{Item, ItemKind};

    fn item(id: &str, user: bool, text: &str) -> Item {
        let kind = if user {
            ItemKind::User {
                text: text.into(),
                images: Vec::new(),
                image_files: Vec::new(),
                seq: None,
                client_message_id: None,
                message_id: None,
            }
        } else {
            ItemKind::Assistant {
                text: text.into(),
                message_id: None,
            }
        };
        Item {
            id: id.into(),
            turn_id: None,
            timestamp: String::new(),
            kind,
        }
    }

    #[test]
    fn a_hit_is_scrolled_out_from_under_the_bar_only_where_the_bar_covers_it() {
        use gpui_kit::gpui::{point, size};
        let bounds = |x: f32, y: f32, w: f32, h: f32| Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        };
        let bar = Some(bounds(100., 40., 1000., 300.));
        // Under the bar: the hit sits below it.
        assert_eq!(covered_top(bar, bounds(200., 60., 500., 800.)), px(292.));
        // Beside it, or starting below it: nothing to clear.
        assert_eq!(covered_top(bar, bounds(1200., 60., 500., 800.)), px(0.));
        assert_eq!(covered_top(bar, bounds(200., 400., 500., 800.)), px(0.));
        // A short view keeps a quarter for the hit.
        assert_eq!(covered_top(bar, bounds(200., 60., 500., 200.)), px(150.));
        assert_eq!(covered_top(None, bounds(200., 60., 500., 800.)), px(0.));
    }

    #[test]
    fn a_chats_hits_run_newest_first_and_stop_at_the_most() {
        let items = [
            item("a", true, "Build the parser"),
            item("b", false, "The parser builds"),
            item("c", true, "Now the lexer"),
            item("d", false, "PARSER tests pass"),
        ];
        let items: Vec<&Item> = items.iter().collect();
        let hits = chat_hits(&items, "parser", 10);
        let ids: Vec<&str> = hits.iter().map(|hit| hit.item.as_str()).collect();
        assert_eq!(ids, ["d", "b", "a"]);
        assert!(hits[2].mine && !hits[0].mine);
        assert_eq!(chat_hits(&items, "parser", 2).len(), 2);
        assert!(chat_hits(&items, "", 10).is_empty());
    }
}
