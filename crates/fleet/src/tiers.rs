//! Lanes by tier: the agent's own Paseo labels `crusteo_t1`, `crusteo_t2`, …
//!
//! - An agent's tiers, t1 first, are its [`Path`]. Each distinct path is one
//!   lane: `home › search` and `home › search › testing` are two. An agent
//!   with no tier is unplaced.
//! - Values match as labels do, on collapsed whitespace without case, and
//!   show as matched, so a lane's title never depends on which agent came
//!   first.
//! - An empty value is no tier. Paseo cannot delete a label, so clearing a
//!   tier writes `""`.
//! - A value's colour and order come from [`Styles`], which Reef keeps in
//!   its catalog ([`crate::labels::Catalog::tiers`]); else the catalog label
//!   of that name, while the catalog has labels; else a colour picked from
//!   the name, as without Reef.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::Fleet;
use crate::directory::label_key;

/// Tier `n` is the label `crusteo_t<n>`, from 1.
pub const PREFIX: &str = "crusteo_t";

/// The deepest tier read.
pub const MAX: usize = 9;

/// Paseo's ten label colours, in its order.
pub const COLORS: &[&str] = &[
    "violet", "sky", "emerald", "orange", "pink", "indigo", "teal", "red", "amber", "blue",
];

/// An agent's tier values, t1 first. A tier missing below a deeper one is
/// None; none trails, so an agent with no tier has an empty path.
pub type Path = Vec<Option<String>>;

/// The label key of tier `tier` (from 1).
pub fn key(tier: usize) -> String {
    format!("{PREFIX}{tier}")
}

/// The tier a label key names, if it is one: `crusteo_t1` to `crusteo_t9`.
pub fn tier_of(key: &str) -> Option<usize> {
    let n = key.strip_prefix(PREFIX)?;
    if n.len() != 1 {
        return None;
    }
    let n = n.parse::<usize>().ok()?;
    (1..=MAX).contains(&n).then_some(n)
}

/// What an agent's `labels` map places it at.
pub fn path(labels: &Map<String, Value>) -> Path {
    let mut path: Path = Vec::new();
    for (key, value) in labels {
        let Some(tier) = tier_of(key) else {
            continue;
        };
        let value = value.as_str().map(label_key).unwrap_or_default();
        if value.is_empty() {
            continue;
        }
        if path.len() < tier {
            path.resize(tier, None);
        }
        path[tier - 1] = Some(value);
    }
    path
}

/// The labels of an agent a person sees, as (key, value): its tiers first,
/// t1 first, then the rest by key. An empty value is no label; Paseo's own
/// (`paseo.*`) and the old catalog's key are left out.
pub fn shown(labels: &Map<String, Value>) -> Vec<(String, String)> {
    let mut shown: Vec<(String, String)> = labels
        .iter()
        .filter(|(key, _)| !key.starts_with("paseo.") && key.as_str() != crate::labels::KEY)
        .filter_map(|(key, value)| {
            let value = value.as_str()?.trim();
            (!value.is_empty()).then(|| (key.clone(), value.to_string()))
        })
        .collect();
    shown.sort_by(|(a, _), (b, _)| {
        let rank = |key: &str| tier_of(key).unwrap_or(usize::MAX);
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });
    shown
}

/// A path's lane key; [`crate::lanes::UNPLACED`] for no tiers.
pub fn lane_key(path: &[Option<String>]) -> String {
    if path.is_empty() {
        return crate::lanes::UNPLACED.to_string();
    }
    let encoded = serde_json::to_string(path).expect("strings serialize");
    format!("{LANE_PREFIX}{encoded}")
}

const LANE_PREFIX: &str = "\u{0}tiers:";

/// Whether `key` is a tier lane's (not Unplaced, Background, or another
/// grouping's).
pub fn is_lane_key(key: &str) -> bool {
    key.starts_with(LANE_PREFIX)
}

/// The path a tier lane key stands for.
pub fn path_of_key(key: &str) -> Option<Path> {
    serde_json::from_str(key.strip_prefix(LANE_PREFIX)?).ok()
}

/// A path as a lane header reads it: `home › search › testing`, a missing
/// tier as `–`.
pub fn title(path: &[Option<String>]) -> String {
    let parts: Vec<&str> = path.iter().map(|v| v.as_deref().unwrap_or("–")).collect();
    parts.join(" › ")
}

/// The tier value a lane of `path` takes its colour from until it is given
/// its own ([`lane_color`]): its t2, else its t1. So a t3 lane starts with
/// its parent's colour, and lanes under one t1 differ.
pub fn color_value(path: &[Option<String>]) -> Option<&str> {
    (path.get(1).and_then(Option::as_deref)).or_else(|| path.first().and_then(Option::as_deref))
}

/// Starts the style key of a t3 (or deeper) lane's own colour; no tier
/// value is written like it.
const LANE_STYLE: &str = "lane: ";

/// Where a colour picked on a lane of `path` is kept, among the tier
/// values' styles: a t3 (or deeper) lane's under a key of its own, so its
/// siblings keep theirs; a shallower lane's on its [`color_value`], which
/// the lanes below it take until they are given their own.
pub fn pick_key(path: &[Option<String>]) -> Option<String> {
    if path.len() >= 3 {
        return Some(label_key(&format!("{LANE_STYLE}{}", title(path))));
    }
    color_value(path).map(str::to_string)
}

/// A lane of `path`'s colour, by name or `#rrggbb`: the one picked on it
/// ([`pick_key`]), else its [`color_value`]'s.
pub fn lane_color(fleet: &Fleet, path: &[Option<String>]) -> Option<String> {
    if path.len() >= 3 {
        let own = pick_key(path)?;
        let picked = (fleet.labels.as_ref()).and_then(|catalog| catalog.tiers.values.get(&own));
        if let Some(style) = picked {
            return Some(style.color.clone());
        }
    }
    color_value(path).map(|value| style(fleet, value).color)
}

/// The `update_agent_request` that moves an agent to `path`: each tier of
/// `path` set, and every other tier it has now cleared. Only tier keys are
/// sent, so its other labels stay as they are.
pub fn set_request(agent_id: &str, path: &[Option<String>], current: &Map<String, Value>) -> Value {
    let has = |tier: usize| {
        (current.get(&key(tier)).and_then(Value::as_str)).is_some_and(|v| !v.trim().is_empty())
    };
    let deepest = current.keys().filter_map(|k| tier_of(k)).max().unwrap_or(0);
    let mut labels = Map::new();
    for tier in 1..=path.len().max(deepest) {
        match path.get(tier - 1).cloned().flatten() {
            Some(value) => {
                labels.insert(key(tier), Value::String(value));
            }
            None if has(tier) => {
                labels.insert(key(tier), Value::String(String::new()));
            }
            None => {}
        }
    }
    json!({
        "type": "update_agent_request",
        "agentId": agent_id,
        "labels": labels,
    })
}

/// How a tier value looks and sorts, as Reef keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Style {
    /// One of [`COLORS`], or `#rrggbb` ([`is_color`]).
    pub color: String,
    /// Where it sorts among values of its tier, smallest first.
    pub order: u32,
}

/// Every styled tier value, by [`label_key`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Styles {
    pub values: BTreeMap<String, Style>,
}

/// How `value` looks and sorts in `fleet`. Unstyled values sort after
/// styled ones, by name.
pub fn style(fleet: &Fleet, value: &str) -> Style {
    let value = label_key(value);
    if let Some(catalog) = &fleet.labels {
        if let Some(style) = catalog.tiers.values.get(&value) {
            return style.clone();
        }
        if let Some(label) = catalog.by_name(&value) {
            return Style {
                color: label.color.clone(),
                order: label.order,
            };
        }
    }
    Style {
        color: picked_color(&value).to_string(),
        order: u32::MAX,
    }
}

/// Whether a tier value may be given `color`: one of Paseo's [`COLORS`],
/// or `#rrggbb`, as a desktop's wider palette picks.
pub fn is_color(color: &str) -> bool {
    COLORS.contains(&color)
        || (color.len() == 7
            && color.starts_with('#')
            && color[1..].chars().all(|c| c.is_ascii_hexdigit()))
}

/// A colour from the name alone, the same on every client.
fn picked_color(value: &str) -> &'static str {
    COLORS[picked_index(value)]
}

fn picked_index(value: &str) -> usize {
    // FNV-1a: stable across builds and platforms, unlike the std hasher.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in value.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash as usize % COLORS.len()
}

/// The colour its name picks for `value`, or the next one round from it
/// that none of `taken` has, so siblings differ while colours last.
fn free_color(value: &str, taken: &[&str]) -> &'static str {
    let start = picked_index(value);
    (0..COLORS.len())
        .map(|step| COLORS[(start + step) % COLORS.len()])
        .find(|color| !taken.contains(color))
        .unwrap_or(COLORS[start])
}

/// Reef keeps the tier styles in its catalog: each value seen gets one, and
/// clients change a value's colour or the order of a value's siblings.
impl crate::labels::Catalog {
    /// The order after every style and label, for a value new to the end.
    fn next_tier_order(&self) -> u32 {
        (self.tiers.values.values().map(|style| style.order))
            .chain(self.labels.iter().map(|label| label.order))
            .max()
            .map_or(0, |order| order.saturating_add(1))
    }

    /// Gives each tier value in `paths` that has no style one: the colour
    /// and place of the old label of that name, if there is one; else a
    /// colour none of its siblings (values of its tier under the same
    /// parent) has, at the end. Returns whether any was added.
    pub fn seed_tiers(&mut self, paths: &[Path]) -> bool {
        let mut added = false;
        for path in paths {
            for (depth, value) in path.iter().enumerate() {
                let Some(value) = value.as_deref().map(label_key) else {
                    continue;
                };
                if value.is_empty() || self.tiers.values.contains_key(&value) {
                    continue;
                }
                let old =
                    (self.by_name(&value)).filter(|label| COLORS.contains(&label.color.as_str()));
                let style = match old {
                    Some(label) => Style {
                        color: label.color.clone(),
                        order: label.order,
                    },
                    None => {
                        let parent = &path[..depth];
                        let taken: Vec<&str> = (paths.iter())
                            .filter(|other| other.len() > depth && other[..depth] == *parent)
                            .filter_map(|other| other[depth].as_deref())
                            .filter_map(|sibling| self.tiers.values.get(&label_key(sibling)))
                            .map(|style| style.color.as_str())
                            .collect();
                        Style {
                            color: free_color(&value, &taken).to_string(),
                            order: self.next_tier_order(),
                        }
                    }
                };
                self.tiers.values.insert(value, style);
                added = true;
            }
        }
        if added {
            self.revision += 1;
        }
        added
    }

    /// Gives tier value `value` the colour `color` ([`is_color`]).
    pub fn color_tier(&mut self, value: &str, color: &str) -> Result<(), String> {
        let value = label_key(value);
        if value.is_empty() {
            return Err("A tier value has a name".into());
        }
        if !is_color(color) {
            return Err(format!("{color} is not a label colour"));
        }
        let color = color.to_ascii_lowercase();
        let color = color.as_str();
        let order = self.next_tier_order();
        let style = self.tiers.values.entry(value).or_insert(Style {
            color: String::new(),
            order,
        });
        style.color = color.to_string();
        self.revision += 1;
        Ok(())
    }

    /// Puts `values`, siblings, in this order, in the places among the
    /// other values they had between them, so values elsewhere keep theirs.
    /// A value with no style yet is given one, after the rest.
    pub fn order_tiers(&mut self, values: &[String]) -> Result<(), String> {
        let mut keys: Vec<String> = Vec::new();
        for value in values.iter().map(|value| label_key(value)) {
            if value.is_empty() {
                return Err("A tier value has a name".into());
            }
            if !keys.contains(&value) {
                keys.push(value);
            }
        }
        let mut places: Vec<u32> = (keys.iter())
            .filter_map(|key| self.tiers.values.get(key).map(|style| style.order))
            .collect();
        places.sort_unstable();
        let mut next = self.next_tier_order();
        while places.len() < keys.len() {
            places.push(next);
            next = next.saturating_add(1);
        }
        // Strictly increasing, so the order asked for holds even where two
        // values shared a place.
        for ix in 1..places.len() {
            if places[ix] <= places[ix - 1] {
                places[ix] = places[ix - 1].saturating_add(1);
            }
        }
        for (key, order) in keys.into_iter().zip(places) {
            let color = picked_color(&key).to_string();
            let style = (self.tiers.values.entry(key)).or_insert(Style { color, order });
            style.order = order;
        }
        self.revision += 1;
        Ok(())
    }
}

/// Every path a live agent in `fleet` is at, once each, in lane order.
pub fn known_paths(fleet: &Fleet) -> Vec<Path> {
    let mut paths: Vec<Path> = Vec::new();
    for host in &fleet.hosts {
        for agent in host.directory.agents.values() {
            let found = path(&agent.labels);
            if agent.archived_at.is_none() && !found.is_empty() && !paths.contains(&found) {
                paths.push(found);
            }
        }
    }
    paths.sort_by(|a, b| path_order(fleet, a, b));
    paths
}

/// Text that sorts paths as [`path_order`] does, for lists sorted by text
/// (numbers in names compare as text there).
pub fn sort_key(fleet: &Fleet, path: &[Option<String>]) -> String {
    let parts: Vec<String> = (path.iter())
        .map(|value| match value {
            None => "0".to_string(),
            Some(value) => format!("1{:010}{value}", style(fleet, value).order),
        })
        .collect();
    // Below every character a value has, so a path sorts before its own
    // deeper ones.
    parts.join("\u{1}")
}

/// Lane order for two paths: tier by tier, a missing tier first, then by
/// style order, then by name.
pub fn path_order(fleet: &Fleet, a: &[Option<String>], b: &[Option<String>]) -> std::cmp::Ordering {
    for (x, y) in a.iter().zip(b) {
        let ord = match (x, y) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => (style(fleet, x).order)
                .cmp(&style(fleet, y).order)
                .then_with(|| crate::sidebar::natural(x, y)),
        };
        if ord.is_ne() {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_path_reads_tiers_in_order_matched_as_labels_and_skips_empty_ones() {
        let got = path(&labels(json!({
            "crusteo_t2": " Query  Plans ",
            "crusteo_t1": "work",
            "crusteo_t3": "",
            "role": "builder",
            "crusteo_t10": "ignored",
            "crusteo_tx": "ignored",
        })));
        assert_eq!(got, vec![Some("work".into()), Some("query plans".into())]);
        assert_eq!(path(&labels(json!({"workstream": ""}))), Path::new());
        assert_eq!(
            path(&labels(json!({"crusteo_t2": "search"}))),
            vec![None, Some("search".into())],
        );
    }

    #[test]
    fn shown_labels_put_tiers_first_and_leave_out_bookkeeping_and_blanks() {
        let got = shown(&labels(json!({
            "role": "builder",
            "crusteo_t2": "search",
            "workstream": " ",
            "paseo.parent-agent-id": "x",
            "crusteo.labels": "v1:lbl_1",
            "crusteo_t1": "home",
            "app": "hut",
        })));
        let got: Vec<String> = got.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        assert_eq!(
            got,
            [
                "crusteo_t1=home",
                "crusteo_t2=search",
                "app=hut",
                "role=builder"
            ]
        );
    }

    #[test]
    fn each_path_has_its_own_lane_key_and_untiered_is_unplaced() {
        let a = vec![Some("home".into()), Some("search".into())];
        let mut b = a.clone();
        b.push(Some("testing".into()));
        assert_ne!(lane_key(&a), lane_key(&b));
        assert!(is_lane_key(&lane_key(&a)));
        assert_eq!(path_of_key(&lane_key(&b)), Some(b.clone()));
        assert_eq!(lane_key(&[]), crate::lanes::UNPLACED);
        assert_eq!(title(&b), "home › search › testing");
        assert_eq!(title(&[None, Some("search".into())]), "– › search");
    }

    #[test]
    fn moving_an_agent_sets_its_tiers_and_clears_only_those_it_had() {
        let current = labels(json!({
            "crusteo_t1": "home",
            "crusteo_t2": "search",
            "crusteo_t3": "testing",
            "role": "tester",
        }));
        let request = set_request("a1", &[Some("work".into())], &current);
        assert_eq!(
            request,
            json!({
                "type": "update_agent_request",
                "agentId": "a1",
                "labels": {"crusteo_t1": "work", "crusteo_t2": "", "crusteo_t3": ""},
            })
        );
        let request = set_request("a1", &[None, Some("search".into())], &Map::new());
        assert_eq!(request["labels"], json!({"crusteo_t2": "search"}));
        assert_eq!(set_request("a1", &[], &Map::new())["labels"], json!({}));
    }

    #[test]
    fn styles_come_from_reef_then_the_catalog_then_the_name() {
        let mut fleet = Fleet::default();
        let picked = style(&fleet, "search");
        assert!(COLORS.contains(&picked.color.as_str()));
        assert_eq!(picked, style(&fleet, " SEARCH "));
        assert_eq!(picked.order, u32::MAX);

        let mut catalog = crate::labels::Catalog::default();
        catalog.create("search", "teal").unwrap();
        fleet.labels = Some(catalog);
        assert_eq!(style(&fleet, "search").color, "teal");

        let styles = &mut fleet.labels.as_mut().unwrap().tiers.values;
        styles.insert(
            "search".into(),
            Style {
                color: "red".into(),
                order: 3,
            },
        );
        assert_eq!(
            style(&fleet, "search"),
            Style {
                color: "red".into(),
                order: 3
            }
        );
    }

    #[test]
    fn reef_seeds_styles_from_old_labels_then_with_colours_siblings_lack() {
        let mut catalog = crate::labels::Catalog::default();
        catalog.create("home", "amber").unwrap();
        catalog.create("work", "red").unwrap();
        let p = |parts: &[&str]| -> Path { parts.iter().map(|s| Some(s.to_string())).collect() };
        let paths = vec![
            p(&["work", "billing"]),
            p(&["home", "a"]),
            p(&["home", "b"]),
            p(&["home", "c"]),
        ];
        assert!(catalog.seed_tiers(&paths));
        let styles = &catalog.tiers.values;
        // The old labels' colours and places: home before work.
        assert_eq!(styles["home"].color, "amber");
        assert!(styles["home"].order < styles["work"].order);
        // New ones after every label, each sibling its own colour.
        assert!(styles["a"].order > styles["work"].order);
        let colors: std::collections::HashSet<&str> = ["a", "b", "c"]
            .iter()
            .map(|v| styles[*v].color.as_str())
            .collect();
        assert_eq!(colors.len(), 3);
        let revision = catalog.revision;
        assert!(!catalog.seed_tiers(&paths), "nothing new");
        assert_eq!(catalog.revision, revision);
    }

    #[test]
    fn a_colour_picked_on_a_t3_lane_is_that_lanes_alone() {
        let p = |parts: &[&str]| -> Path { parts.iter().map(|s| Some(s.to_string())).collect() };
        let (band, mine, sibling) = (
            p(&["work", "apps"]),
            p(&["work", "apps", "sign-in"]),
            p(&["work", "apps", "search"]),
        );
        let mut catalog = crate::labels::Catalog::default();
        catalog.seed_tiers(&[band.clone(), mine.clone(), sibling.clone()]);
        catalog.color_tier("apps", "teal").unwrap();
        let mut fleet = Fleet {
            labels: Some(catalog),
            ..Fleet::default()
        };
        let color = |fleet: &Fleet, path: &Path| lane_color(fleet, path).unwrap();
        // Until given their own, t3 lanes take their t2's colour.
        assert_eq!(color(&fleet, &mine), "teal");
        assert_eq!(color(&fleet, &sibling), "teal");

        let key = pick_key(&mine).unwrap();
        assert_eq!(pick_key(&band).as_deref(), Some("apps"));
        let catalog = fleet.labels.as_mut().unwrap();
        catalog.color_tier(&key, "red").unwrap();
        assert_eq!(color(&fleet, &mine), "red");
        assert_eq!(
            color(&fleet, &sibling),
            "teal",
            "a sibling keeps its colour"
        );
        assert_eq!(color(&fleet, &band), "teal", "and so does the band");
        assert_eq!(
            style(&fleet, "sign-in").color,
            style(&fleet, "SIGN-IN").color
        );
        assert_ne!(
            style(&fleet, "sign-in").color,
            "red",
            "the value is not recoloured"
        );
    }

    #[test]
    fn a_value_is_recoloured_and_siblings_reordered_in_their_own_places() {
        let mut catalog = crate::labels::Catalog::default();
        let p = |parts: &[&str]| -> Path { parts.iter().map(|s| Some(s.to_string())).collect() };
        catalog.seed_tiers(&[p(&["x"]), p(&["a"]), p(&["b"]), p(&["y"])]);
        let order = |catalog: &crate::labels::Catalog, v: &str| catalog.tiers.values[v].order;
        let (x, y) = (order(&catalog, "x"), order(&catalog, "y"));
        catalog
            .order_tiers(&["B".into(), "a".into(), "new".into()])
            .unwrap();
        assert!(order(&catalog, "b") < order(&catalog, "a"));
        assert!(order(&catalog, "a") < order(&catalog, "new"));
        assert_eq!((order(&catalog, "x"), order(&catalog, "y")), (x, y));
        assert!(order(&catalog, "b") > x && order(&catalog, "a") < y);

        catalog.color_tier(" B ", "teal").unwrap();
        assert_eq!(catalog.tiers.values["b"].color, "teal");
        catalog.color_tier("b", "#A0526C").unwrap();
        assert_eq!(catalog.tiers.values["b"].color, "#a0526c");
        assert!(catalog.color_tier("b", "#12345").is_err());
        assert!(catalog.color_tier("b", "mauve").is_err());
        assert!(catalog.color_tier("  ", "teal").is_err());
        catalog.color_tier("fresh", "red").unwrap();
        assert!(order(&catalog, "fresh") > order(&catalog, "new"));
    }

    #[test]
    fn sort_keys_sort_as_paths_do() {
        let mut catalog = crate::labels::Catalog::default();
        catalog
            .order_tiers(&["work".into(), "home".into()])
            .unwrap();
        let fleet = Fleet {
            labels: Some(catalog),
            ..Fleet::default()
        };
        let p = |parts: &[&str]| -> Path {
            (parts.iter())
                .map(|s| (!s.is_empty()).then(|| s.to_string()))
                .collect()
        };
        let mut paths = vec![
            p(&["home"]),
            p(&["work", "b"]),
            p(&["", "x"]),
            p(&["work"]),
            p(&["work", "a"]),
        ];
        let mut by_key = paths.clone();
        paths.sort_by(|a, b| path_order(&fleet, a, b));
        by_key.sort_by_key(|path| sort_key(&fleet, path));
        assert_eq!(paths, by_key);
        assert_eq!(paths[0], p(&["", "x"]));
        assert_eq!(paths[1], p(&["work"]));
    }

    #[test]
    fn paths_sort_tier_by_tier_by_style_then_name_with_a_missing_tier_first() {
        let mut catalog = crate::labels::Catalog::default();
        let styles = &mut catalog.tiers.values;
        styles.insert(
            "home".into(),
            Style {
                color: "amber".into(),
                order: 0,
            },
        );
        styles.insert(
            "work".into(),
            Style {
                color: "red".into(),
                order: 1,
            },
        );
        let fleet = Fleet {
            labels: Some(catalog),
            ..Fleet::default()
        };
        let p = |parts: &[&str]| -> Path {
            parts
                .iter()
                .map(|s| (!s.is_empty()).then(|| s.to_string()))
                .collect()
        };
        let mut paths = vec![
            p(&["work", "billing"]),
            p(&["home", "search", "testing"]),
            p(&["work"]),
            p(&["home", "search"]),
            p(&["home", "fun"]),
            p(&["", "search"]),
        ];
        paths.sort_by(|a, b| path_order(&fleet, a, b));
        assert_eq!(
            paths,
            vec![
                p(&["", "search"]),
                p(&["home", "fun"]),
                p(&["home", "search"]),
                p(&["home", "search", "testing"]),
                p(&["work"]),
                p(&["work", "billing"]),
            ]
        );
    }
}
