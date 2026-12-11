//! `minifleet.json`: where the fleet is, and the shell commands a scenario
//! may run on a host.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

/// One host as Reef knows it, by name.
#[derive(Debug, Clone, Deserialize)]
pub struct Host {
    /// Directory agents are created in. Falls back to [`Config::cwd`].
    #[serde(default)]
    pub cwd: Option<String>,
    /// Shell command run as given to restart this host's Burrow.
    #[serde(default)]
    pub restart: Option<String>,
    /// Shell command run as given to stop this host's Burrow.
    #[serde(default)]
    pub stop: Option<String>,
    /// Shell command run as given to start this host's Burrow.
    #[serde(default)]
    pub start: Option<String>,
}

/// A fleet the driver can be pointed at. Addresses in the example are the
/// documentation range; nothing here is a real host.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Reef's HTTP base, such as `http://192.0.2.10:6798`.
    pub reef: String,
    /// Device token, when Reef asks for one. Sent only as the relay's
    /// bearer header, and never written into a report.
    #[serde(default)]
    pub token: Option<String>,
    /// Directory agents are created in, on every host that does not set its own.
    pub cwd: String,
    /// The inbox quiet window the Burrows are using, so a storm can say how
    /// many turns batching allows. Burrow's own default is one second.
    #[serde(default = "default_quiet_ms", rename = "inboxQuietMs")]
    pub inbox_quiet_ms: u64,
    /// The inbox cap. Burrow's own default is ten seconds.
    #[serde(default = "default_cap_ms", rename = "inboxCapMs")]
    pub inbox_cap_ms: u64,
    /// Hosts by the name Reef uses for them.
    pub hosts: BTreeMap<String, Host>,
}

fn default_quiet_ms() -> u64 {
    1000
}

fn default_cap_ms() -> u64 {
    10_000
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("reading {}: {error}", path.display()))?;
        Self::parse(&text).map_err(|error| format!("{}: {error}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let config: Self = serde_json::from_str(text).map_err(|error| error.to_string())?;
        config.check()?;
        Ok(config)
    }

    fn check(&self) -> Result<(), String> {
        if self.reef.trim().is_empty() {
            return Err("reef url is empty".into());
        }
        if !(self.reef.starts_with("http://") || self.reef.starts_with("https://")) {
            return Err("reef url must be http:// or https://".into());
        }
        if self.cwd.trim().is_empty() {
            return Err("cwd is empty".into());
        }
        if self.hosts.is_empty() {
            return Err("no hosts".into());
        }
        if self.inbox_quiet_ms == 0 || self.inbox_cap_ms == 0 {
            return Err("inbox windows must be at least 1 ms".into());
        }
        for (name, host) in &self.hosts {
            if name.trim().is_empty() || name.contains('/') {
                return Err(format!("bad host name {name:?}"));
            }
            if host.cwd.as_ref().is_some_and(|cwd| cwd.trim().is_empty()) {
                return Err(format!("{name} has an empty cwd"));
            }
        }
        Ok(())
    }

    pub fn quiet(&self) -> Duration {
        Duration::from_millis(self.inbox_quiet_ms)
    }

    pub fn cap(&self) -> Duration {
        Duration::from_millis(self.inbox_cap_ms)
    }

    pub fn names(&self) -> Vec<&str> {
        self.hosts.keys().map(String::as_str).collect()
    }

    pub fn cwd_of(&self, host: &str) -> &str {
        self.hosts
            .get(host)
            .and_then(|host| host.cwd.as_deref())
            .unwrap_or(&self.cwd)
    }

    /// The shell command for `hook` (`restart`, `stop` or `start`) on `host`.
    pub fn hook(&self, host: &str, hook: &str) -> Option<&str> {
        let host = self.hosts.get(host)?;
        match hook {
            "restart" => host.restart.as_deref(),
            "stop" => host.stop.as_deref(),
            "start" => host.start.as_deref(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_parses() {
        let config = Config::parse(include_str!("../example.minifleet.json")).unwrap();
        assert!(config.reef.starts_with("http://192.0.2."));
        assert_eq!(config.cwd, "/tmp");
        assert_eq!(config.quiet(), Duration::from_secs(1));
        assert!(config.hook("alpha", "restart").is_some());
        assert!(config.hook("beta", "restart").is_none());
        assert_eq!(config.cwd_of("gamma"), "/tmp");
        assert_eq!(config.names(), ["alpha", "beta", "gamma"]);
    }
}
