//! The lists behind the title bar's counts and its History button: every
//! agent in one state, or every agent, the latest change first, with what
//! each one is about.
//!
//! A state's list holds exactly the agents its count counts
//! ([`crate::Fleet::agent_bucket_counts`]), and History all of them
//! together. Building one only reads the fleet; nothing here marks an
//! agent seen.

use paseo_client::proto::{Agent, Bucket};

use crate::Fleet;

/// One agent in a state's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateRow {
    pub host: crate::HostId,
    pub agent_id: String,
    pub state: Bucket,
    /// Where opening it goes; an agent with none cannot be opened.
    pub workspace_id: Option<String>,
    pub title: String,
    /// Its workspace, else its project, else the last part of its
    /// directory.
    pub place: String,
    pub provider: String,
    pub model: Option<String>,
    /// When the agent last changed, which for an agent in a state it has
    /// not left is when it entered it or after.
    pub changed_at: Option<String>,
    pub background: bool,
    /// What it waits on or failed with, in a line: the pending question or
    /// permission, or the error. None leaves the line to its last reply.
    pub detail: Option<String>,
    /// Its latest reply as its daemon previews it with the agent (Burrow's
    /// `lastReplyPreview`, about 220 characters, whole, for grep; a list
    /// shows its first line); None from a daemon that sends none, which
    /// leaves the reply to be read.
    pub reply: Option<String>,
    /// Its labels, `key=value` (or the key alone), Paseo's own left out.
    pub labels: Vec<String>,
    pub created_at: Option<String>,
    /// When it was last given a prompt.
    pub prompted_at: Option<String>,
}

/// How a list is ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    /// The latest change first.
    #[default]
    Recent,
    /// Needs input, failed, ready to review, working, done; recent within each.
    NeedsYou,
    /// The latest prompt first.
    LastPrompt,
    /// The newest agent first.
    Newest,
    /// The oldest agent first.
    Oldest,
    /// By name, A to Z.
    Name,
}

impl Sort {
    pub const ALL: [Sort; 6] = [
        Sort::Recent,
        Sort::NeedsYou,
        Sort::LastPrompt,
        Sort::Newest,
        Sort::Oldest,
        Sort::Name,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Sort::Recent => "Recent",
            Sort::NeedsYou => "Needs you first",
            Sort::LastPrompt => "Last prompt",
            Sort::Newest => "Newest agent",
            Sort::Oldest => "Oldest agent",
            Sort::Name => "Name A–Z",
        }
    }
}

/// Orders `rows` by `sort`, ties by the latest change, then host and id, so
/// the order never depends on how the directory stores them. Rows with no
/// time sort as the oldest.
pub fn sort(rows: &mut [StateRow], sort: Sort) {
    let time = |t: &Option<String>| t.clone().unwrap_or_default();
    let rank = |state: Bucket| {
        Bucket::GROUP_ORDER
            .iter()
            .position(|b| *b == state)
            .unwrap_or(Bucket::GROUP_ORDER.len())
    };
    rows.sort_by(|a, b| {
        let first = match sort {
            Sort::Recent => std::cmp::Ordering::Equal,
            Sort::NeedsYou => rank(a.state).cmp(&rank(b.state)),
            Sort::LastPrompt => time(&b.prompted_at).cmp(&time(&a.prompted_at)),
            Sort::Newest => time(&b.created_at).cmp(&time(&a.created_at)),
            Sort::Oldest => (a.created_at.is_none(), time(&a.created_at))
                .cmp(&(b.created_at.is_none(), time(&b.created_at))),
            Sort::Name => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
        };
        first
            .then_with(|| b.changed_at.cmp(&a.changed_at))
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.agent_id.cmp(&b.agent_id))
    });
}

/// A grep's words, lowercased; every one must be found.
pub fn grep_terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

/// Whether `text` holds every term, in any case.
pub fn grep_matches(text: &str, terms: &[String]) -> bool {
    let text = text.to_lowercase();
    terms.iter().all(|term| text.contains(term.as_str()))
}

/// How closely an agent's name matches lowercased grep `terms`:
/// `0` when every term appears in `title`, `1` when at least one does (e.g.
/// `host name`), and `2` when none do.
pub fn name_match_tier(title: &str, terms: &[String]) -> u8 {
    if terms.is_empty() {
        return 2;
    }
    let lower = title.to_lowercase();
    let hits = terms
        .iter()
        .filter(|term| lower.contains(term.as_str()))
        .count();
    if hits == terms.len() {
        0
    } else if hits > 0 {
        1
    } else {
        2
    }
}

/// Orders `rows` by `order`, then lifts agent-name matches ahead of other
/// matches while preserving `order` within each tier.
pub fn sort_for_grep(rows: &mut [StateRow], order: Sort, terms: &[String]) {
    if order != Sort::Recent {
        sort(rows, order);
    }
    if !terms.is_empty() {
        rows.sort_by_key(|row| name_match_tier(&row.title, terms));
    }
}

impl StateRow {
    /// What a grep looks through, beside the host's name and a reply read
    /// later: its name, place, tool and model, state, labels, what it waits
    /// on or failed with, and its latest reply.
    pub fn grep_text(&self) -> String {
        let mut parts: Vec<&str> = vec![
            &self.title,
            &self.place,
            &self.provider,
            self.model.as_deref().unwrap_or_default(),
            self.state.label(),
        ];
        parts.extend(self.labels.iter().map(String::as_str));
        parts.extend(self.detail.as_deref());
        parts.extend(self.reply.as_deref());
        parts.join("\n")
    }

    /// `provider/model`, or whichever of them is known.
    pub fn model_label(&self) -> String {
        match &self.model {
            Some(model) if !self.provider.is_empty() => format!("{}/{model}", self.provider),
            Some(model) => model.clone(),
            None => self.provider.clone(),
        }
    }
}

/// The agents in `bucket`, or with None in every state, as the counts count
/// them: not archived, and with `hide_background` none in background
/// workspaces. Most recently changed first, then by host and id, so the
/// order never depends on how the directory stores them.
pub fn rows(fleet: &Fleet, bucket: Option<Bucket>, hide_background: bool) -> Vec<StateRow> {
    let mut rows: Vec<StateRow> = fleet
        .shown_agents(hide_background)
        .filter(|(_, agent)| {
            agent.archived_at.is_none() && bucket.is_none_or(|bucket| agent.bucket() == bucket)
        })
        .map(|(host, agent)| {
            let state = agent.bucket();
            let directory = &host.directory;
            let workspace =
                (agent.workspace_id.as_deref()).and_then(|id| directory.workspaces.get(id));
            let mut place = crate::lanes::workspace_name(workspace);
            if place.is_empty() {
                place = workspace
                    .and_then(|workspace| directory.projects.get(&workspace.project_id))
                    .map(|project| project.name())
                    .unwrap_or_else(|| {
                        let cwd = agent.cwd.trim_end_matches('/');
                        cwd.rsplit('/').next().unwrap_or(cwd).to_string()
                    });
            }
            StateRow {
                host: host.id().clone(),
                agent_id: agent.id.clone(),
                state,
                workspace_id: agent.workspace_id.clone(),
                title: agent.display_title(),
                place,
                provider: agent.provider_id().to_string(),
                model: agent.model_label().map(str::to_string),
                changed_at: agent.activity_at().map(str::to_string),
                background: directory.in_background(agent),
                detail: match state {
                    Bucket::NeedsInput => Some(ask(agent)),
                    Bucket::Failed => error(agent),
                    _ => None,
                },
                reply: agent
                    .last_reply_preview()
                    .map(|text| text.trim().to_string()),
                labels: agent_labels(agent),
                created_at: agent.created_at.clone(),
                prompted_at: agent.last_user_message_at.clone(),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.changed_at
            .cmp(&a.changed_at)
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.agent_id.cmp(&b.agent_id))
    });
    rows
}

/// An agent's labels as a grep finds them: `key=value`, or the key alone
/// when it has no value; Paseo's own (`paseo.*`) left out.
fn agent_labels(agent: &Agent) -> Vec<String> {
    agent
        .labels
        .iter()
        .filter(|(key, _)| !key.starts_with("paseo."))
        .map(|(key, value)| match value.as_str().map(str::trim) {
            Some(value) if !value.is_empty() => format!("{key}={value}"),
            _ => key.clone(),
        })
        .collect()
}

/// What an agent that needs input waits on, as the "Needs you" strip and
/// the cards' controls name it: the first question it asks, or the
/// permission and what it would run.
pub fn ask(agent: &Agent) -> String {
    let Some(request) = agent.pending_permissions.first() else {
        return "Needs permission".into();
    };
    let more = match agent.pending_permissions.len() {
        0 | 1 => String::new(),
        n => format!(" (+{} more)", n - 1),
    };
    if crate::questions::is_question(request) {
        let asked = crate::questions::parse(&request["input"])
            .and_then(|questions| questions.into_iter().next())
            .map(|question| question.question)
            .filter(|question| !question.trim().is_empty());
        return match asked {
            Some(question) => format!("Asks: {}{more}", one_line(&question)),
            None => format!("Has a question{more}"),
        };
    }
    // "Permission: Bash cargo test": the tool, and the first line of what
    // it would run, when the request says.
    let tool = request["title"]
        .as_str()
        .or(request["name"].as_str())
        .filter(|tool| !tool.trim().is_empty());
    let call = crate::display::permission_call(request);
    let what = crate::display::tool_display(&call, &agent.cwd)
        .summary
        .or_else(|| request["input"]["command"].as_str().map(str::to_string))
        .and_then(|summary| {
            let line = summary
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())?;
            Some(one_line(line)).filter(|line| Some(line.as_str()) != tool)
        });
    let asked = [tool.map(str::to_string), what]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if asked.is_empty() {
        format!("Permission{more}")
    } else {
        format!("Permission: {asked}{more}")
    }
}

/// The error a failed agent's last turn ended with, in a line, when its
/// daemon says.
pub fn error(agent: &Agent) -> Option<String> {
    agent.raw["lastError"]
        .as_str()
        .map(crate::preview::first_line)
        .filter(|line| !line.is_empty())
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostConfig;
    use crate::HostId;
    use serde_json::{Value, json};

    fn fleet(agents: &[Value]) -> Fleet {
        let mut fleet = Fleet::new(["alpha", "beta"].map(|name| HostConfig {
            name: name.into(),
            ..Default::default()
        }));
        for host in &mut fleet.hosts {
            for (id, background) in [("w1", false), ("w2", true)] {
                host.directory.apply_push(&json!({"type": "workspace_update", "payload": {
                    "kind": "upsert", "workspace": {"id": id, "projectId": "p", "name": format!("{id}-name"),
                    "status": "done", "background": background}}}));
            }
        }
        for agent in agents {
            let host = agent["host"].as_str().unwrap_or("alpha");
            let host = fleet.host_mut(&HostId::new(host)).unwrap();
            host.directory.apply_push(
                &json!({"type": "agent_update", "payload": {"kind": "upsert", "agent": agent}}),
            );
        }
        fleet
    }

    fn agent(id: &str, updated: &str, extra: Value) -> Value {
        let mut agent = json!({"id": id, "workspaceId": "w1", "title": id, "provider": "claude",
            "model": "opus", "status": "idle", "updatedAt": updated});
        for (key, value) in extra.as_object().unwrap() {
            agent[key] = value.clone();
        }
        agent
    }

    fn ready() -> Value {
        json!({"requiresAttention": true, "attentionReason": "finished"})
    }

    fn ids(rows: &[StateRow]) -> Vec<&str> {
        rows.iter().map(|row| row.agent_id.as_str()).collect()
    }

    #[test]
    fn each_list_holds_its_state_newest_change_first() {
        let fleet = fleet(&[
            agent("old", "2026-10-01T00:00:00Z", ready()),
            agent("new", "2026-10-03T00:00:00Z", ready()),
            agent("mid", "2026-10-02T00:00:00Z", ready()),
            agent("busy", "2026-10-04T00:00:00Z", json!({"status": "running"})),
            agent(
                "broke",
                "2026-10-02T00:00:00Z",
                json!({"status": "error", "lastError": "Provider quit\nat line 3"}),
            ),
            agent("done", "2026-10-05T00:00:00Z", json!({})),
            agent(
                "asks",
                "2026-10-01T00:00:00Z",
                json!({"pendingPermissions": [{"id": "p1", "name": "Bash",
                "title": "Bash", "detail": {"type": "shell", "command": "cargo test"}}]}),
            ),
        ]);
        let ready_rows = rows(&fleet, Some(Bucket::Attention), false);
        assert_eq!(ids(&ready_rows), ["new", "mid", "old"]);
        assert!(ready_rows.iter().all(|row| row.detail.is_none()));
        assert_eq!(ids(&rows(&fleet, Some(Bucket::Running), false)), ["busy"]);
        let failed = rows(&fleet, Some(Bucket::Failed), false);
        assert_eq!(failed[0].detail.as_deref(), Some("Provider quit"));
        let needs = rows(&fleet, Some(Bucket::NeedsInput), false);
        assert_eq!(ids(&needs), ["asks"]);
        assert_eq!(
            needs[0].detail.as_deref(),
            Some("Permission: Bash cargo test")
        );
        assert_eq!(needs[0].place, "w1-name");
        assert_eq!(needs[0].model_label(), "claude/opus");
        // History: every state together, newest change first, each row
        // with its own state and what it waits on or failed with.
        let all = rows(&fleet, None, false);
        assert_eq!(
            ids(&all),
            ["done", "busy", "new", "broke", "mid", "asks", "old"]
        );
        let row = |id: &str| all.iter().find(|row| row.agent_id == id).unwrap();
        assert_eq!(row("busy").state, Bucket::Running);
        assert_eq!(row("broke").detail.as_deref(), Some("Provider quit"));
        assert_eq!(row("asks").detail, needs[0].detail);
        assert_eq!(row("done").detail, None);
    }

    #[test]
    fn ties_order_by_host_then_id_and_undated_agents_go_last() {
        let same = "2026-10-02T00:00:00Z";
        let mut on_beta = agent("a", same, ready());
        on_beta["host"] = json!("beta");
        let mut undated = agent("z0", same, ready());
        undated.as_object_mut().unwrap().remove("updatedAt");
        let fleet = fleet(&[
            agent("b", same, ready()),
            on_beta,
            agent("a", same, ready()),
            undated,
        ]);
        let rows = rows(&fleet, Some(Bucket::Attention), false);
        let keys: Vec<(&str, &str)> = (rows.iter())
            .map(|row| (row.host.as_str(), row.agent_id.as_str()))
            .collect();
        assert_eq!(
            keys,
            [
                ("alpha", "a"),
                ("alpha", "b"),
                ("beta", "a"),
                ("alpha", "z0")
            ]
        );
    }

    #[test]
    fn a_list_holds_what_its_count_counts() {
        let mut archived = agent("gone", "2026-10-03T00:00:00Z", ready());
        archived["archivedAt"] = json!("2026-10-04T00:00:00Z");
        let mut hidden = agent("hidden", "2026-10-03T00:00:00Z", ready());
        hidden["workspaceId"] = json!("w2");
        let fleet = fleet(&[
            agent("seen", "2026-10-02T00:00:00Z", ready()),
            archived,
            hidden,
        ]);
        for hide in [false, true] {
            let counts = fleet.agent_bucket_counts(hide);
            let total: usize = counts.iter().map(|(_, count)| count).sum();
            assert_eq!(rows(&fleet, None, hide).len(), total, "hide={hide}");
            for (bucket, count) in counts {
                assert_eq!(
                    rows(&fleet, Some(bucket), hide).len(),
                    count,
                    "{bucket:?} hide={hide}"
                );
            }
        }
        let shown = rows(&fleet, Some(Bucket::Attention), false);
        assert_eq!(ids(&shown), ["hidden", "seen"]);
        assert!(shown[0].background);
        assert_eq!(ids(&rows(&fleet, Some(Bucket::Attention), true)), ["seen"]);
    }

    #[test]
    fn building_a_list_leaves_every_agent_as_it_was() {
        let fleet = fleet(&[
            agent("r1", "2026-10-02T00:00:00Z", ready()),
            agent("r2", "2026-10-03T00:00:00Z", ready()),
        ]);
        let before: Vec<Agent> = fleet.agents().map(|(_, agent)| agent.clone()).collect();
        for bucket in Bucket::GROUP_ORDER {
            rows(&fleet, Some(bucket), false);
        }
        let after: Vec<Agent> = fleet.agents().map(|(_, agent)| agent.clone()).collect();
        assert_eq!(before, after);
        assert_eq!(rows(&fleet, Some(Bucket::Attention), false).len(), 2);
        // The only thing a list asks a daemon for is a read of a timeline's
        // end: no subscription, and nothing that clears attention.
        let request = crate::requests::last_reply("r1");
        assert_eq!(request["type"], "fetch_agent_timeline_request");
        assert_eq!(request["direction"], "tail");
        assert!(request.get("subscribe").is_none());
        assert!(!request.to_string().contains("attention"));
    }

    fn sorted(fleet: &Fleet, by: Sort) -> Vec<String> {
        let mut all = rows(fleet, None, false);
        sort(&mut all, by);
        all.into_iter().map(|row| row.agent_id).collect()
    }

    #[test]
    fn each_sort_orders_history_its_own_way() {
        let fleet = fleet(&[
            agent(
                "Beta",
                "2026-10-05T00:00:00Z",
                json!({"createdAt": "2026-10-01T00:00:00Z", "lastUserMessageAt": "2026-10-02T00:00:00Z"}),
            ),
            agent(
                "alpha",
                "2026-10-03T00:00:00Z",
                json!({"status": "error", "createdAt": "2026-10-03T00:00:00Z",
                       "lastUserMessageAt": "2026-10-04T00:00:00Z"}),
            ),
            agent(
                "gamma",
                "2026-10-04T00:00:00Z",
                json!({"status": "running", "createdAt": "2026-09-01T00:00:00Z"}),
            ),
            agent(
                "delta",
                "2026-10-01T00:00:00Z",
                json!({"pendingPermissions": [{"id": "p", "name": "Bash"}]}),
            ),
        ]);
        assert_eq!(
            sorted(&fleet, Sort::Recent),
            ["Beta", "gamma", "alpha", "delta"]
        );
        // Needs input, failed, then working before done.
        assert_eq!(
            sorted(&fleet, Sort::NeedsYou),
            ["delta", "alpha", "gamma", "Beta"]
        );
        // Never prompted: last.
        assert_eq!(sorted(&fleet, Sort::LastPrompt)[..2], ["alpha", "Beta"]);
        assert_eq!(
            sorted(&fleet, Sort::Newest)[..3],
            ["alpha", "Beta", "gamma"]
        );
        // Undated last, oldest first otherwise.
        assert_eq!(
            sorted(&fleet, Sort::Oldest),
            ["gamma", "Beta", "alpha", "delta"]
        );
        // Any case.
        assert_eq!(
            sorted(&fleet, Sort::Name),
            ["alpha", "Beta", "delta", "gamma"]
        );
        assert_eq!(Sort::ALL.len(), 6);
        assert_eq!(
            serde_json::to_value(Sort::NeedsYou).unwrap(),
            json!("needs_you")
        );
    }

    #[test]
    fn grep_finds_every_word_in_any_field_and_any_case() {
        let fleet = fleet(&[
            agent(
                "deploy-bot",
                "2026-10-02T00:00:00Z",
                json!({"labels": {"team": "core", "urgent": "", "paseo.parent-agent-id": "x"},
                       "lastReplyPreview": "Rolled out **v2** to staging\nsecond line"}),
            ),
            agent(
                "reviewer",
                "2026-10-01T00:00:00Z",
                json!({"provider": "codex", "model": "gpt-6.1"}),
            ),
        ]);
        let all = rows(&fleet, None, false);
        let found = |query: &str| -> Vec<&str> {
            let terms = grep_terms(query);
            (all.iter())
                .filter(|row| grep_matches(&row.grep_text(), &terms))
                .map(|row| row.agent_id.as_str())
                .collect()
        };
        let bot = all.iter().find(|row| row.agent_id == "deploy-bot").unwrap();
        assert_eq!(bot.labels, ["team=core", "urgent"]);
        assert_eq!(
            bot.reply.as_deref(),
            Some("Rolled out **v2** to staging\nsecond line")
        );
        assert_eq!(found("second line"), ["deploy-bot"], "the whole preview");
        assert_eq!(found("STAGING"), ["deploy-bot"]);
        assert_eq!(found("team=core"), ["deploy-bot"]);
        assert_eq!(found("urgent v2"), ["deploy-bot"]);
        assert_eq!(found("codex gpt-6"), ["reviewer"]);
        assert_eq!(found("w1-name"), ["deploy-bot", "reviewer"]);
        assert_eq!(
            found("done"),
            ["deploy-bot", "reviewer"],
            "the state, in words"
        );
        assert!(found("staging codex").is_empty(), "every word must match");
        assert!(
            found("parent-agent-id").is_empty(),
            "Paseo's labels are left out"
        );
        let quiet = all.iter().find(|row| row.agent_id == "reviewer").unwrap();
        assert_eq!(quiet.reply, None, "a daemon that sends no preview");
    }

    #[test]
    fn questions_and_permissions_read_as_one_line() {
        let question = json!({"id": "q", "kind": "question", "name": "AskUserQuestion", "title": "Question",
            "input": {"questions": [{"id": "0", "header": "Scope", "question": "Resume the\nwhole run?",
                "options": [{"label": "Yes"}]}]}});
        let mut asking = Agent {
            pending_permissions: vec![question, json!({"id": "p2", "name": "Bash"})],
            ..Default::default()
        };
        assert_eq!(ask(&asking), "Asks: Resume the whole run? (+1 more)");
        asking.pending_permissions = vec![json!({"id": "p", "name": "Edit"})];
        assert_eq!(ask(&asking), "Permission: Edit");
        // A command without a typed detail, over several lines: its first.
        asking.pending_permissions = vec![json!({"id": "p", "name": "Bash",
            "input": {"command": "make deploy-preview\necho done"}})];
        assert_eq!(ask(&asking), "Permission: Bash make deploy-preview");
        // Nothing but an id: the word alone.
        asking.pending_permissions = vec![json!({"id": "p"})];
        assert_eq!(ask(&asking), "Permission");
        asking.pending_permissions.clear();
        assert_eq!(ask(&asking), "Needs permission");
        assert_eq!(error(&asking), None);
    }

    #[test]
    fn grep_ranks_agent_names_first_and_keeps_active_sort_within_each_tier() {
        let mut a = Fleet::new([
            HostConfig {
                id: HostId::new("box-a"),
                name: "box-a".into(),
                endpoint: None,
                password: None,
                disabled: false,
            },
            HostConfig {
                id: HostId::new("box-b"),
                name: "box-b".into(),
                endpoint: None,
                password: None,
                disabled: false,
            },
        ]);
        let insert = |fleet: &mut Fleet, host: &str, value: serde_json::Value| {
            let ag = Agent::from_value(value).unwrap();
            let dir = &mut fleet.host_mut(&HostId::new(host)).unwrap().directory;
            dir.agents.insert(ag.id.clone(), ag);
        };
        // Body-only match, most recently active.
        insert(
            &mut a,
            "box-a",
            agent(
                "unrelated",
                "2026-10-10T00:00:00Z",
                json!({"lastReplyPreview": "discussed worker on box-b"}),
            ),
        );
        // Full-name matches, older than the body-only match.
        insert(
            &mut a,
            "box-a",
            agent(
                "zeta-worker",
                "2026-10-08T00:00:00Z",
                json!({"status": "idle"}),
            ),
        );
        insert(
            &mut a,
            "box-b",
            agent(
                "alpha-worker",
                "2026-10-06T00:00:00Z",
                json!({"status": "error"}),
            ),
        );
        // Another body-only match, even older.
        insert(
            &mut a,
            "box-b",
            agent(
                "other",
                "2026-10-05T00:00:00Z",
                json!({"lastReplyPreview": "mentioned worker"}),
            ),
        );

        // Single-word query: name matches ahead of fresher reply matches,
        // preserving Recent within each tier.
        let terms = grep_terms("worker");
        let mut recent = rows(&a, None, false);
        recent.retain(|r| grep_matches(&format!("{}\n{}", r.grep_text(), r.host), &terms));
        sort_for_grep(&mut recent, Sort::Recent, &terms);
        let ids: Vec<&str> = recent.iter().map(|r| r.agent_id.as_str()).collect();
        assert_eq!(ids, ["zeta-worker", "alpha-worker", "unrelated", "other"]);

        // Name A-Z sort is kept inside each tier.
        let mut by_name = rows(&a, None, false);
        by_name.retain(|r| grep_matches(&format!("{}\n{}", r.grep_text(), r.host), &terms));
        sort_for_grep(&mut by_name, Sort::Name, &terms);
        let ids: Vec<&str> = by_name.iter().map(|r| r.agent_id.as_str()).collect();
        assert_eq!(ids, ["alpha-worker", "zeta-worker", "other", "unrelated"]);

        // NeedsYou sort is kept inside the name tier (error beats idle).
        let mut by_needs = rows(&a, None, false);
        by_needs.retain(|r| grep_matches(&format!("{}\n{}", r.grep_text(), r.host), &terms));
        sort_for_grep(&mut by_needs, Sort::NeedsYou, &terms);
        let ids: Vec<&str> = by_needs.iter().map(|r| r.agent_id.as_str()).collect();
        assert_eq!(ids, ["alpha-worker", "zeta-worker", "unrelated", "other"]);

        // Multi-word host + name: partial-name match beats body-only match.
        let multi = grep_terms("box-b worker");
        let mut host_and_name = rows(&a, None, false);
        host_and_name.retain(|r| grep_matches(&format!("{}\n{}", r.grep_text(), r.host), &multi));
        sort_for_grep(&mut host_and_name, Sort::Recent, &multi);
        let ids: Vec<&str> = host_and_name.iter().map(|r| r.agent_id.as_str()).collect();
        assert_eq!(ids, ["alpha-worker", "unrelated", "other"]);
    }
}
