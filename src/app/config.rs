//! What Crusteo remembers between launches: saved hosts, the client id, and
//! small UI preferences. Everything lives under the data dir as JSON.

use std::fs;
use std::path::{Path, PathBuf};

use fleet::HostConfig;
use serde::{Deserialize, Serialize};

const DEFAULT_HOSTS: &str = include_str!("../../hosts.json");

pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CRUSTEO_DATA_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join("crusteo");
    }
    if let Some(dir) = std::env::var_os("APPDATA").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join("crusteo");
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        if cfg!(target_os = "macos") {
            return home.join("Library/Application Support/crusteo");
        }
        return home.join(".local/share/crusteo");
    }
    PathBuf::from(".crusteo")
}

fn read<T: for<'de> Deserialize<'de>>(name: &str) -> Option<T> {
    let bytes = fs::read(data_dir().join(name)).ok()?;
    // Windows editors and PowerShell often save UTF-8 with a byte-order
    // mark, which JSON parsers refuse.
    let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    serde_json::from_slice(json).ok()
}

pub fn write<T: Serialize>(name: &str, value: &T) {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = data_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec_pretty(value) else {
        return;
    };
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{name}.{}.{n}.tmp", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = opts
        .open(&tmp)
        .and_then(|mut file| file.write_all(&bytes).and_then(|()| file.sync_all()));
    if written.is_ok() {
        let _ = fs::rename(&tmp, dir.join(name));
    }
    let _ = fs::remove_file(&tmp);
}

/// The Reef this desktop takes everything from (`reef.json` in the data
/// dir), if there is one: reef mode; see [`crate::app::reef`]. No file is
/// standalone mode. A file that does not read, names no Reef, or still has
/// a setting this version dropped is an error to show: the desktop stays in
/// reef mode with no hosts, rather than quietly running standalone.
pub fn reef_link() -> Result<Option<crate::app::reef::ReefLink>, String> {
    let bytes = match fs::read(data_dir().join("reef.json")) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("reef.json could not be read: {err}")),
    };
    let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let link: crate::app::reef::ReefLink =
        serde_json::from_slice(json).map_err(|err| format!("reef.json does not read: {err}"))?;
    if link.url.trim().is_empty() {
        return Err("reef.json names no Reef: give its url".into());
    }
    Ok(Some(link))
}

/// Whether this desktop is in reef mode: `reef.json` is there, readable or
/// not.
fn reef_mode() -> bool {
    data_dir().join("reef.json").exists()
}

/// Saved hosts, in standalone mode. First launch seeds them from the
/// bundled `hosts.json`; after that the file in the data dir is the source
/// of truth. `CRUSTEO_HOSTS` points at an alternative file (handy for
/// testing). In reef mode there are none until Reef gives its list.
pub fn load_hosts() -> Vec<HostConfig> {
    if reef_mode() {
        return Vec::new();
    }
    if let Some(path) = std::env::var_os("CRUSTEO_HOSTS")
        && let Ok(bytes) = fs::read(&path)
        && let Ok(hosts) = serde_json::from_slice::<Vec<HostConfig>>(&bytes)
    {
        return hosts;
    }
    let seed = match saved_hosts(&data_dir()) {
        Ok(Some(mut hosts)) => {
            // Saved before hosts had ids: each takes its name as its id, once.
            if fleet::assign_ids(&mut hosts) {
                write("hosts.json", &hosts);
            }
            return hosts;
        }
        Ok(None) => true,
        Err(problem) => {
            eprintln!("crusteo: {problem}");
            false
        }
    };
    let mut hosts: Vec<HostConfig> = serde_json::from_str(DEFAULT_HOSTS).unwrap_or_default();
    fleet::assign_ids(&mut hosts);
    if seed {
        write("hosts.json", &hosts);
    }
    hosts
}

/// The hosts saved in `dir`; none when there is no file. A file that does
/// not read (a typo from an edit by hand, a file cut short) is moved aside
/// and counts as none: the hosts saved next would otherwise replace it, and
/// every host and password in it with it. An error when it could not be
/// moved, and is still there.
fn saved_hosts(dir: &Path) -> Result<Option<Vec<HostConfig>>, String> {
    let path = dir.join("hosts.json");
    let problem = match fs::read(&path) {
        Ok(bytes) => {
            let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
            match serde_json::from_slice(json) {
                Ok(hosts) => return Ok(Some(hosts)),
                Err(err) => err.to_string(),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => err.to_string(),
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_millis());
    let aside = dir.join(format!("hosts.json.unreadable-{stamp}"));
    let unreadable = format!("{} does not read ({problem})", path.display());
    fs::rename(&path, &aside)
        .map_err(|err| format!("{unreadable}, and could not be kept aside: {err}"))?;
    eprintln!(
        "crusteo: {unreadable}; kept as {}, starting from the default hosts",
        aside.display()
    );
    Ok(None)
}

/// Saves the hosts, in standalone mode; in reef mode they are Reef's.
pub fn save_hosts(hosts: &[HostConfig]) {
    if !reef_mode() {
        write("hosts.json", &hosts.to_vec());
    }
}

pub fn client_id() -> String {
    if let Some(id) = read::<String>("client-id.json") {
        return id;
    }
    let id = paseo_client::generate_client_id();
    write("client-id.json", &id);
    id
}

/// UI state worth restoring: where the user was and how the sidebar looked.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    pub layout: Option<String>,
    pub host: Option<fleet::HostId>,
    pub workspace: Option<String>,
    pub sidebar_width: Option<f32>,
    pub sidebar_open: Option<bool>,
    /// History docked at the window's right.
    pub history_docked: bool,
    pub history_width: Option<f32>,
    /// How the docked History is ordered.
    pub history_sort: fleet::state_list::Sort,
    pub group_by_status: bool,
    pub collapsed: Vec<String>,
    pub collapsed_pinned: bool,
    pub host_filter: Vec<fleet::HostId>,
    /// Whether views list Paseo's background workspaces and their agents;
    /// None preserves the default, shown.
    pub show_background: Option<bool>,
    /// Open tabs per `host:workspace`: tab keys like `agent:<id>`.
    pub tabs: std::collections::BTreeMap<String, Vec<String>>,
    pub focused_tab: std::collections::BTreeMap<String, String>,
    /// Workspaces whose agent tabs the user closed, so they stay closed.
    pub hidden_agents: std::collections::BTreeMap<String, Vec<String>>,
    /// Lanes grouping: `label`, `project`, `host`, or `workspace`.
    pub lane_grouping: String,
    /// Column keys in the user's order.
    pub lane_order: Vec<String>,
    /// Column keys the user collapsed to a strip.
    pub lane_collapsed: Vec<String>,
    /// Lanes column width the user picked; `None` means the default.
    pub lane_width: Option<f32>,
    /// Lanes columns shrink, down to a floor, so all of them fit in view.
    pub lane_fit: bool,
    /// None preserves the default: follow the expanded card after relabeling.
    pub follow_relabel: Option<bool>,
    pub colored_lanes: bool,
    pub recency_headers: Option<bool>,
    /// None preserves the default: Lanes boxes every workspace, not only
    /// those with several agents or none.
    pub box_single_workspaces: Option<bool>,
    /// Window zoom; None is 100%.
    pub zoom: Option<f32>,
    /// `light`, `dark`, or empty to match the system's.
    pub appearance: String,
    /// Where each toolbar item sits.
    pub toolbars: crate::toolbars::Arrangement,
    /// Which agents Lanes shows, by host, tool and label.
    pub lane_filter: crate::app::nav::LaneFilter,
    /// Workspaces pinned to the top of their Lanes lane, as `host:workspace`.
    pub pinned_workspaces: Vec<String>,
    /// Card order the user gave inside a workspace's box: `host:workspace`
    /// to agent ids, first first.
    pub card_order: std::collections::BTreeMap<String, Vec<String>>,
    /// Local display overrides: canonical label-derived lane key → stable LANE_COLORS name.
    pub lane_color_choices: std::collections::BTreeMap<String, String>,
    /// A colour pinned for an agent (its popped-out window's bar and its open
    /// card's), by `agent_key`, as a LANE_COLORS name.
    pub agent_colors: std::collections::BTreeMap<String, String>,
    /// Where each agent's popped-out window was last, by `agent_key`:
    /// x, y, width, height.
    pub popout_bounds: std::collections::BTreeMap<String, [f32; 4]>,
    /// Window corner for in-app notifications; empty is the default.
    pub notification_corner: String,
    /// `in-app`, `system` or `both`; empty is the default.
    pub notification_route: String,
    /// Seconds a card opened from a notification blinks its outline; None
    /// is the default, 0 none.
    pub notification_flash: Option<u8>,
    /// Seconds an agent's notification stays up, 0 until closed; None is
    /// the default.
    pub notification_seconds: Option<f32>,
    /// `stack`, `list` or `newest`; empty is the default.
    pub notification_layout: String,
    /// The most notifications kept at once; None is the default.
    pub notification_keep: Option<u8>,
    /// A solid border around the window this many pixels wide; 0 is none.
    pub window_border: u8,
    /// Its color as `#rrggbb`; empty is the default.
    pub window_border_color: String,
    /// Column widths the user picked in layouts other than Lanes, by
    /// layout id; a layout missing has its default.
    pub column_widths: std::collections::BTreeMap<String, f32>,
    /// Layouts other than Lanes whose columns shrink to fit in view.
    pub column_fit: Vec<String>,
    /// Pixels between columns in Lanes, Board and Fleet; None is the
    /// default.
    pub column_gap: Option<f32>,
    /// How the last new workspace in each project was made, by
    /// `host:project`, so the next one starts the same way.
    pub workspace_choices: std::collections::BTreeMap<String, fleet::creation::Remembered>,
    /// The host the last project was added on.
    pub add_project_host: Option<fleet::HostId>,
    /// What the last new agent on each host was made with, by host id.
    pub agent_choices: std::collections::BTreeMap<String, fleet::creation::AgentChoice>,
    /// The Board split into one row per Lanes lane.
    pub board_rows: bool,
    pub board_sort: fleet::lanes::BoardSort,
}

pub fn load_ui() -> UiState {
    read("ui.json").unwrap_or_default()
}

pub fn save_ui(state: &UiState) {
    write("ui.json", state);
}

/// Settings for extensions, from `integrations.json` in the data dir: a
/// flat object of strings, such as `{"notes": "http://host:9000"}`. Each
/// extension reads its own keys; none means it stays off.
pub fn integrations() -> std::collections::BTreeMap<String, String> {
    read("integrations.json").unwrap_or_default()
}

/// One of [`integrations`], trimmed; none when unset or empty.
pub fn integration(key: &str) -> Option<String> {
    integrations()
        .remove(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Sets one of [`integrations`], or removes it with `None`, keeping every
/// other key as it is. A file that is there but does not parse is left
/// alone, and the error says so.
pub fn set_integration(key: &str, value: Option<&str>) -> Result<(), String> {
    const FILE: &str = "integrations.json";
    let mut all: serde_json::Map<String, serde_json::Value> = if data_dir().join(FILE).exists() {
        read(FILE).ok_or_else(|| {
            format!(
                "{} is not a JSON object; fix or remove it first",
                data_dir().join(FILE).display()
            )
        })?
    } else {
        Default::default()
    };
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => all.insert(key.to_string(), value.into()),
        None => all.remove(key),
    };
    write(FILE, &all);
    Ok(())
}

/// Sets each environment variable from its `integrations.json` key, for
/// extensions that read their settings from the environment. A variable
/// already set wins.
///
/// # Safety
/// Sets environment variables, so call it before any other thread starts.
pub unsafe fn integrations_to_env(pairs: &[(&str, &str)]) {
    let map = integrations();
    for (key, var) in pairs {
        if let Some(value) = map.get(*key).filter(|value| !value.trim().is_empty())
            && std::env::var_os(var).is_none()
        {
            // Safe per this function's contract: no other threads yet.
            unsafe { std::env::set_var(var, value) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_that_do_not_read_are_kept_aside_for_the_next_save_not_to_replace() {
        let dir = std::env::temp_dir().join(format!(
            "crusteo-config-{}",
            paseo_client::generate_client_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(saved_hosts(&dir), Ok(None), "no file yet");

        let path = dir.join("hosts.json");
        let good = r#"[{"name": "example-host", "endpoint": "127.0.0.1:6767"}]"#;
        fs::write(&path, good).unwrap();
        let hosts = saved_hosts(&dir).unwrap().unwrap();
        assert_eq!(hosts[0].name, "example-host");

        // A comma left out by hand.
        let typo = r#"[{"name": "example-host" "endpoint": "127.0.0.1:6767"}]"#;
        fs::write(&path, typo).unwrap();
        assert_eq!(saved_hosts(&dir), Ok(None));
        assert!(!path.exists(), "nothing for the next save to write over");
        let kept: Vec<PathBuf> = (fs::read_dir(&dir).unwrap())
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(fs::read_to_string(&kept[0]).unwrap(), typo);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_border_is_off_by_default_and_survives_restart() {
        use crate::app::nav::parse_hex;
        let old: UiState = serde_json::from_str("{}").unwrap();
        assert_eq!(old.window_border, 0);
        let chosen = UiState {
            window_border: 3,
            window_border_color: "#ff9f0a".into(),
            ..UiState::default()
        };
        let restored: UiState =
            serde_json::from_value(serde_json::to_value(chosen).unwrap()).unwrap();
        assert_eq!(restored.window_border, 3);
        assert_eq!(parse_hex(&restored.window_border_color), Some(0xff9f0a));
        assert_eq!(parse_hex("3b9eff"), Some(0x3b9eff));
        assert_eq!(parse_hex("#fff"), None);
        assert_eq!(parse_hex("#zzzzzz"), None);
    }

    #[test]
    fn state_saved_with_label_modes_and_bands_still_loads() {
        let old: UiState = serde_json::from_str(
            r#"{"lane_label_mode":"both","lane_bands":["lbl_1"],"lane_order":["a"]}"#,
        )
        .unwrap();
        assert_eq!(old.lane_order, ["a"]);
    }

    #[test]
    fn follow_relabel_defaults_on_for_old_state_and_preserves_opt_out() {
        let old: UiState = serde_json::from_str(r#"{"layout":"lanes"}"#).unwrap();
        assert!(old.follow_relabel.unwrap_or(true));
        let disabled = UiState {
            follow_relabel: Some(false),
            ..old
        };
        let restored: UiState =
            serde_json::from_value(serde_json::to_value(disabled).unwrap()).unwrap();
        assert_eq!(restored.follow_relabel, Some(false));
    }

    #[test]
    fn background_workspaces_show_by_default_and_hiding_survives_restart() {
        let old: UiState = serde_json::from_str(r#"{"layout":"lanes"}"#).unwrap();
        assert!(old.show_background.unwrap_or(true));
        let hidden = UiState {
            show_background: Some(false),
            ..old
        };
        let restored: UiState =
            serde_json::from_value(serde_json::to_value(hidden).unwrap()).unwrap();
        assert_eq!(restored.show_background, Some(false));
    }

    #[test]
    fn new_workspace_choices_survive_restart() {
        use fleet::creation::{Isolation, Remembered};
        let old: UiState = serde_json::from_str("{}").unwrap();
        assert!(old.workspace_choices.is_empty());
        assert!(old.add_project_host.is_none());
        let chosen = UiState {
            workspace_choices: std::collections::BTreeMap::from([(
                "devbox:prj_1".into(),
                Remembered {
                    isolation: Isolation::Directory,
                    start: Some("refs/remotes/origin/main".into()),
                },
            )]),
            add_project_host: Some(fleet::HostId::new("devbox")),
            ..old
        };
        let restored: UiState =
            serde_json::from_value(serde_json::to_value(chosen).unwrap()).unwrap();
        let choice = &restored.workspace_choices["devbox:prj_1"];
        assert_eq!(choice.isolation, Isolation::Directory);
        assert_eq!(choice.start().label(), "origin/main");
        assert_eq!(
            restored.add_project_host,
            Some(fleet::HostId::new("devbox"))
        );
    }

    #[test]
    fn lane_color_preferences_default_and_survive_restart() {
        let old: UiState = serde_json::from_str("{}").unwrap();
        assert!(!old.colored_lanes);
        assert!(old.recency_headers.unwrap_or(true));
        assert!(old.lane_color_choices.is_empty());
        let custom = UiState {
            colored_lanes: true,
            recency_headers: Some(false),
            lane_color_choices: std::collections::BTreeMap::from([(
                "devtools".into(),
                "Rose".into(),
            )]),
            ..old
        };
        let restored: UiState =
            serde_json::from_value(serde_json::to_value(custom).unwrap()).unwrap();
        assert!(restored.colored_lanes);
        assert_eq!(restored.recency_headers, Some(false));
        assert_eq!(
            restored.lane_color_choices.get("devtools"),
            Some(&"Rose".to_string())
        );
    }
}
