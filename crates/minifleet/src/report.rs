//! What a run prints: one line per scenario, and the rows that broke a check.

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<Value>,
}

/// A round that could not be judged because a host was unreachable, or
/// because a message arrived after the turn it was meant to queue behind.
#[derive(Debug, Clone, Serialize)]
pub struct Unavailable {
    pub detail: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timing: bool,
    /// The host did not answer again before the late check gave up.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub late_timeout: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Scenario {
    pub name: String,
    /// False only when a check failed. An unreachable host is not a failure.
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    pub counts: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<Failure>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<Unavailable>,
}

impl Scenario {
    pub fn pass(name: &str, counts: Value) -> Self {
        Self {
            name: name.to_string(),
            passed: true,
            hosts: Vec::new(),
            counts,
            failures: Vec::new(),
            unavailable: Vec::new(),
        }
    }

    pub fn fail(name: &str, counts: Value, failures: Vec<Failure>) -> Self {
        Self {
            name: name.to_string(),
            passed: false,
            hosts: Vec::new(),
            counts,
            failures,
            unavailable: Vec::new(),
        }
    }

    pub fn error(name: &str, detail: String) -> Self {
        Self::fail(
            name,
            serde_json::json!({}),
            vec![Failure {
                id: None,
                detail,
                rows: Vec::new(),
            }],
        )
    }

    /// The round did not fail. `timing` is a send that arrived after the
    /// slow turn, rather than a link that was down.
    pub fn unavailable(
        name: &str,
        detail: impl Into<String>,
        hosts: Vec<String>,
        timing: bool,
    ) -> Self {
        let detail = detail.into();
        Self {
            name: name.to_string(),
            passed: true,
            hosts: hosts.clone(),
            counts: serde_json::json!({}),
            failures: Vec::new(),
            unavailable: vec![Unavailable {
                detail,
                timing,
                late_timeout: false,
                hosts,
            }],
        }
    }

    pub fn with_hosts(mut self, hosts: Vec<String>) -> Self {
        self.hosts = hosts;
        self
    }

    fn mark(&self) -> &'static str {
        if !self.passed {
            "FAIL"
        } else if self.late_timed_out() {
            "UNAVAILABLE (late check timed out)"
        } else if !self.unavailable.is_empty() || count_of(&self.counts, "unavailable") > 0 {
            "UNAVAILABLE"
        } else {
            "PASS"
        }
    }

    /// A soak's own line stays `UNAVAILABLE`; each round names its timeout.
    fn late_timed_out(&self) -> bool {
        count_of(&self.counts, "rounds") == 0
            && self.unavailable.iter().any(|note| note.late_timeout)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub passed: bool,
    pub scenarios: Vec<Scenario>,
}

impl Report {
    pub fn from_scenarios(scenarios: Vec<Scenario>) -> Self {
        let passed = scenarios.iter().all(|scenario| scenario.passed);
        Self { passed, scenarios }
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        for scenario in &self.scenarios {
            let mark = scenario.mark();
            let counts = counts_inline(&scenario.counts);
            let hosts = hosts_inline(&scenario.hosts);
            out.push_str(&format!("{} {mark}{hosts}{counts}\n", scenario.name));
            for failure in &scenario.failures {
                out.push_str(&format!("  {}\n", failure.detail));
                for row in &failure.rows {
                    out.push_str(&format!("  row: {row}\n"));
                }
            }
            for note in &scenario.unavailable {
                out.push_str(&format!("  {}\n", note.detail));
            }
        }
        let mark = if !self.passed {
            "FAIL"
        } else if self
            .scenarios
            .iter()
            .any(|scenario| scenario.mark().starts_with("UNAVAILABLE"))
        {
            "UNAVAILABLE"
        } else {
            "PASS"
        };
        out.push_str(mark);
        out.push('\n');
        out
    }
}

fn hosts_inline(hosts: &[String]) -> String {
    if hosts.is_empty() {
        String::new()
    } else {
        format!(" hosts={}", hosts.join(","))
    }
}

fn count_of(counts: &Value, key: &str) -> u64 {
    counts.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn counts_inline(counts: &Value) -> String {
    let Some(object) = counts.as_object() else {
        return String::new();
    };
    if object.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    for (key, value) in object {
        if value.is_array() || value.is_object() {
            continue;
        }
        parts.push(format!("{key}={value}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("  {}", parts.join(" "))
    }
}
