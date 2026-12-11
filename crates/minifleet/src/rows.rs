//! Message ids as they sit in a timeline: `agent_message` calls and
//! `user_message` rows.

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Another agent's prompt (`event` is `message`, or absent).
    AgentMessage,
    /// A person's prompt.
    UserMessage,
    /// A finish notice (`event` is anything else).
    Notice,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub id: String,
    pub turn_id: Option<String>,
    pub seq: u64,
    pub text: String,
    pub sender: Option<String>,
    pub kind: Kind,
    pub raw: Value,
}

/// The delivery rows of a `fetch_agent_timeline` page, in order.
pub fn rows(entries: &[Value]) -> Vec<Row> {
    let mut out = Vec::new();
    for entry in entries {
        let item = &entry["item"];
        let turn_id = entry["turnId"].as_str().map(str::to_string);
        let seq = entry["seqStart"].as_u64().unwrap_or(0);
        // Paseo 0.19.1's notice rows: a call named for the event, the
        // sender on its label (an older Burrow's are `agent_message` calls).
        let notice = matches!(
            item["name"].as_str(),
            Some("agent_finished" | "agent_errored" | "agent_needs_permission" | "agent_closed")
        );
        match item["type"].as_str() {
            Some("tool_call") if notice => {
                let Some(id) = item["callId"]
                    .as_str()
                    .and_then(|call| call.strip_prefix("paseo-agent-message:"))
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                out.push(Row {
                    id: id.to_string(),
                    turn_id,
                    seq,
                    text: item["detail"]["text"].as_str().unwrap_or("").to_string(),
                    sender: item["detail"]["label"].as_str().map(str::to_string),
                    kind: Kind::Notice,
                    raw: entry.clone(),
                });
            }
            Some("tool_call") if item["name"] == "agent_message" => {
                let Some(id) = item["callId"]
                    .as_str()
                    .and_then(|call| call.strip_prefix("paseo-agent-message:"))
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                let event = item["agentMessage"]["event"].as_str().unwrap_or("message");
                let kind = if event == "message" {
                    Kind::AgentMessage
                } else {
                    Kind::Notice
                };
                out.push(Row {
                    id: id.to_string(),
                    turn_id,
                    seq,
                    text: item["agentMessage"]["text"]
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                    sender: item["agentMessage"]["sender"]["id"]
                        .as_str()
                        .map(str::to_string),
                    kind,
                    raw: entry.clone(),
                });
            }
            Some("user_message") => {
                let Some(id) = item["messageId"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                out.push(Row {
                    id: id.to_string(),
                    turn_id,
                    seq,
                    text: item["text"].as_str().unwrap_or("").to_string(),
                    sender: None,
                    kind: Kind::UserMessage,
                    raw: entry.clone(),
                });
            }
            _ => {}
        }
    }
    out
}

/// Assistant text of `turn`, chunks in order, so a steer can be read off it.
pub fn assistant_text(entries: &[Value], turn: &str) -> String {
    entries
        .iter()
        .filter(|entry| entry["turnId"] == turn && entry["item"]["type"] == "assistant_message")
        .filter_map(|entry| entry["item"]["text"].as_str())
        .collect()
}

/// First and last timestamp, in unix milliseconds, of `turn` as the
/// timeline shows them. Missing when the turn has no stamped entry.
pub fn turn_bounds(entries: &[Value], turn: &str) -> (Option<i64>, Option<i64>) {
    let mut started = None;
    let mut ended = None;
    for entry in entries {
        if entry["turnId"].as_str() != Some(turn) {
            continue;
        }
        let Some(at) = entry["timestamp"].as_str().and_then(parse_iso_ms) else {
            continue;
        };
        started = Some(started.map_or(at, |earlier: i64| earlier.min(at)));
        ended = Some(ended.map_or(at, |later: i64| later.max(at)));
    }
    (started, ended)
}

/// `YYYY-MM-DDTHH:MM:SS(.fff)Z` as unix milliseconds. A `+00:00` suffix
/// reads the same as `Z`.
pub fn parse_iso_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[10] != b'T' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let millis = if bytes.get(19) == Some(&b'.') {
        let digits: String = text[20..]
            .chars()
            .take_while(char::is_ascii_digit)
            .take(3)
            .collect();
        if digits.is_empty() {
            0
        } else {
            format!("{digits:0<3}").parse::<i64>().ok()?
        }
    } else {
        0
    };
    let year_adj = if month <= 2 { year - 1 } else { year };
    let era = year_adj.div_euclid(400);
    let yoe = year_adj.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + hour * 3600 + minute * 60 + second) * 1000) + millis)
}

pub fn deliveries(rows: &[Row]) -> impl Iterator<Item = &Row> {
    rows.iter()
        .filter(|row| matches!(row.kind, Kind::AgentMessage | Kind::UserMessage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_timeline_page_yields_the_message_ids() {
        let entries = vec![
            json!({
                "turnId": "t1",
                "seqStart": 1,
                "item": {
                    "type": "tool_call",
                    "name": "agent_message",
                    "callId": "paseo-agent-message:m1",
                    "agentMessage": {
                        "event": "message",
                        "text": "hello",
                        "sender": {"id": "sender-a"}
                    }
                }
            }),
            json!({
                "turnId": "t1",
                "seqStart": 2,
                "item": {"type": "assistant_message", "text": "echo: hello"}
            }),
            json!({
                "turnId": "t1",
                "seqStart": 3,
                "item": {"type": "user_message", "messageId": "person-1", "text": "go"}
            }),
            json!({
                "turnId": "t1",
                "seqStart": 4,
                "item": {
                    "type": "tool_call",
                    "name": "agent_message",
                    "callId": "paseo-agent-message:m1",
                    "agentMessage": {"event": "finished", "text": "done"}
                }
            }),
        ];
        let found = rows(&entries);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].id, "m1");
        assert_eq!(found[0].kind, Kind::AgentMessage);
        assert_eq!(found[1].kind, Kind::UserMessage);
        assert_eq!(found[2].kind, Kind::Notice);
        assert_eq!(deliveries(&found).count(), 2);
        assert_eq!(assistant_text(&entries, "t1"), "echo: hello");
    }

    #[test]
    fn a_turns_span_is_its_first_and_last_timestamp() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso_ms("1970-01-01T00:00:01.500Z"), Some(1_500));
        let entries = vec![
            json!({"turnId": "slow", "timestamp": "1970-01-01T00:00:01.000Z", "item": {"type": "user_message"}}),
            json!({"turnId": "other", "timestamp": "1970-01-01T00:00:09.000Z", "item": {"type": "user_message"}}),
            json!({"turnId": "slow", "timestamp": "1970-01-01T00:00:04.250Z", "item": {"type": "assistant_message"}}),
        ];
        assert_eq!(turn_bounds(&entries, "slow"), (Some(1_000), Some(4_250)));
        assert_eq!(turn_bounds(&entries, "gone"), (None, None));
    }
}
