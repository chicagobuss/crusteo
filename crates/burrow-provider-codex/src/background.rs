//! Codex's background terminals: commands still running after the turn that
//! started them, counted as Paseo's `CodexBackgroundInventory` counts them
//! (`providers/codex/background-inventory.ts`, 0.21.4).
//!
//! `thread/backgroundTerminals/list` names no turn, so the running turn's
//! own commands are known only from its `item/started`, and are left out.
//! Nothing tells us when a background command ends: while any run, the list
//! is asked for again every [`POLL`].

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{Value, json};

pub const POLL: Duration = Duration::from_secs(5);

/// A list not answered by then is taken as failed: another would never be
/// asked for while it is awaited (Paseo's 10 s).
pub const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// The JSON-RPC code app-server answers an unknown method with.
const METHOD_NOT_FOUND: i64 = -32601;

#[derive(Default)]
struct Foreground {
    items: HashSet<String>,
    processes: HashSet<String>,
}

#[derive(Default)]
pub struct Background {
    thread: Option<String>,
    foreground: Option<Foreground>,
    /// A list (some page of it) is being asked for.
    pending: bool,
    /// Something changed since the list being asked for was begun: its
    /// answer is stale.
    dirty: bool,
    /// This app-server has no background terminals to list.
    unsupported: bool,
    /// The last list failed: the next is the poll's, not a change's.
    retrying: bool,
    /// Counted so far over the pages of the list being asked for.
    counting: u64,
    /// The poll is due.
    pub poll_due: bool,
    /// The count last reported.
    running: u64,
}

/// What to do next, for the session to carry out.
#[derive(Debug, PartialEq)]
pub enum Step {
    Nothing,
    /// Ask app-server with these params.
    List(Value),
}

impl Background {
    /// A new app-server: what the old one ran is gone with it. Returns the
    /// count to report, if it changes.
    pub fn restart(&mut self) -> Option<u64> {
        let was = self.running;
        *self = Self::default();
        (was != 0).then_some(0)
    }

    pub fn turn_started(&mut self) {
        self.foreground.get_or_insert_with(Foreground::default);
    }

    pub fn command_started(&mut self, item: Option<&str>, process: Option<&str>) {
        let turn = self.foreground.get_or_insert_with(Foreground::default);
        turn.items.extend(item.map(str::to_string));
        turn.processes.extend(process.map(str::to_string));
    }

    pub fn turn_settled(&mut self) {
        self.foreground = None;
    }

    pub fn changed(&mut self, thread: Option<&str>) -> Step {
        if let Some(thread) = thread {
            self.thread = Some(thread.to_string());
        }
        if self.thread.is_none() || self.unsupported {
            return Step::Nothing;
        }
        self.dirty = true;
        if self.retrying {
            return Step::Nothing;
        }
        self.refresh()
    }

    /// The poll came due.
    pub fn poll(&mut self) -> Step {
        self.poll_due = false;
        self.retrying = false;
        self.refresh()
    }

    fn refresh(&mut self) -> Step {
        let Some(thread) = &self.thread else {
            return Step::Nothing;
        };
        if self.pending || self.unsupported {
            return Step::Nothing;
        }
        self.poll_due = false;
        self.pending = true;
        self.dirty = false;
        self.counting = 0;
        Step::List(json!({"threadId": thread}))
    }

    /// A page of the list. Returns the next step and the count to report,
    /// if it changes.
    pub fn listed(&mut self, page: &Value) -> (Step, Option<u64>) {
        let rows = page["data"].as_array().map_or(&[][..], Vec::as_slice);
        let mine = |row: &Value| {
            let Some(turn) = &self.foreground else {
                return false;
            };
            let item = row["itemId"].as_str();
            let process = row["processId"].as_str();
            item.is_some_and(|item| turn.items.contains(item))
                || process.is_some_and(|process| turn.processes.contains(process))
        };
        self.counting += rows.iter().filter(|row| !mine(row)).count() as u64;
        if let (Some(cursor), Some(thread)) = (page["nextCursor"].as_str(), &self.thread)
            && !self.dirty
        {
            return (
                Step::List(json!({"threadId": thread, "cursor": cursor})),
                None,
            );
        }
        self.pending = false;
        if self.dirty {
            return (self.refresh(), None);
        }
        let report = (self.counting != self.running).then_some(self.counting);
        self.running = self.counting;
        self.poll_due = self.running > 0;
        (Step::Nothing, report)
    }

    /// The list was refused: by an app-server without it, never asked
    /// again; otherwise asked again at the poll.
    pub fn failed(&mut self, error: &Value) {
        self.pending = false;
        if error["code"].as_i64() == Some(METHOD_NOT_FOUND) {
            self.unsupported = true;
            return;
        }
        self.retrying = true;
        self.poll_due = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(rows: &[(&str, &str)]) -> Value {
        let data: Vec<Value> = rows
            .iter()
            .map(|(item, process)| json!({"itemId": item, "processId": process, "command": "sleep 60"}))
            .collect();
        json!({"data": data, "nextCursor": null})
    }

    #[test]
    fn nothing_is_asked_before_the_thread_is_known() {
        let mut background = Background::default();
        assert_eq!(background.changed(None), Step::Nothing);
        assert!(matches!(background.changed(Some("t")), Step::List(_)));
    }

    #[test]
    fn the_running_turns_own_commands_are_left_out() {
        let mut background = Background::default();
        background.turn_started();
        background.command_started(Some("call_a"), None);
        background.command_started(None, Some("41"));
        let _ = background.changed(Some("t"));
        let page = rows(&[("call_a", "40"), ("call_b", "41"), ("call_c", "42")]);
        assert_eq!(background.listed(&page), (Step::Nothing, Some(1)));
        assert!(background.poll_due);

        background.turn_settled();
        let _ = background.changed(None);
        assert_eq!(background.listed(&page), (Step::Nothing, Some(3)));
    }

    #[test]
    fn a_count_is_reported_once_and_the_poll_stops_at_none() {
        let mut background = Background::default();
        let _ = background.changed(Some("t"));
        assert_eq!(background.listed(&rows(&[("a", "1")])).1, Some(1));
        assert!(matches!(background.poll(), Step::List(_)));
        assert_eq!(background.listed(&rows(&[("a", "1")])).1, None);
        let _ = background.poll();
        assert_eq!(background.listed(&rows(&[])).1, Some(0));
        assert!(!background.poll_due);
    }

    #[test]
    fn every_page_is_counted() {
        let mut background = Background::default();
        let _ = background.changed(Some("t"));
        let first = json!({"data": [{"processId": "1"}, {"processId": "2"}], "nextCursor": "c2"});
        let (step, report) = background.listed(&first);
        assert_eq!(step, Step::List(json!({"threadId": "t", "cursor": "c2"})));
        assert_eq!(report, None);
        let last = json!({"data": [{"processId": "3"}], "nextCursor": null});
        assert_eq!(background.listed(&last), (Step::Nothing, Some(3)));
    }

    #[test]
    fn a_change_while_asking_asks_again_from_the_start() {
        let mut background = Background::default();
        let _ = background.changed(Some("t"));
        assert_eq!(background.changed(None), Step::Nothing);
        let (step, report) = background.listed(&rows(&[("a", "1")]));
        assert_eq!(step, Step::List(json!({"threadId": "t"})));
        assert_eq!(report, None);
    }

    #[test]
    fn an_app_server_without_the_list_is_not_asked_again() {
        let mut background = Background::default();
        let _ = background.changed(Some("t"));
        background.failed(&json!({"code": -32601, "message": "method not found"}));
        assert_eq!(background.changed(None), Step::Nothing);
        assert!(!background.poll_due);
    }

    #[test]
    fn another_failure_waits_for_the_poll() {
        let mut background = Background::default();
        let _ = background.changed(Some("t"));
        background.failed(&json!({"code": -32000, "message": "busy"}));
        assert!(background.poll_due);
        assert_eq!(background.changed(None), Step::Nothing);
        assert!(matches!(background.poll(), Step::List(_)));
    }

    #[test]
    fn a_restart_reports_none_only_if_some_were_counted() {
        let mut background = Background::default();
        assert_eq!(background.restart(), None);
        let _ = background.changed(Some("t"));
        let _ = background.listed(&rows(&[("a", "1")]));
        assert_eq!(background.restart(), Some(0));
        assert!(!background.poll_due);
    }
}
