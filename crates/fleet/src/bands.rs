//! Bands: the tier tree over the lanes.
//!
//! Tier lanes form a tree: `home` holds `home › search`, which holds
//! `home › search › testing`. Every part of the tree is a band, and a band's
//! lanes always sit side by side. Bars are drawn for t1 and t2 bands
//! ([`DEPTHS`]) that hold more than one lane; each collapses to one tab.
//!
//! The user's arrangement is a flat list of lane keys ([`LaneState::order`]).
//! A band sits where its first lane in that list is, and inside a band its
//! parts do the same, so moving a lane within its band never moves the band.
//! Unplaced, Background and every other grouping's lanes are their own
//! nodes at the top.
//!
//! [`LaneState::order`]: crate::lanes::LaneState::order

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use crate::tiers::{self, Path};

/// Bands drawn as bars: t1 and t2.
pub const DEPTHS: usize = 2;

const PREFIX: &str = "\u{0}band:";

/// The key of the band of `prefix`, the first tiers its lanes share. It
/// keeps the band collapsed among the collapsed lane keys; no lane has it.
pub fn key(prefix: &[Option<String>]) -> String {
    let encoded = serde_json::to_string(prefix).expect("strings serialize");
    format!("{PREFIX}{encoded}")
}

/// The tiers a band key's lanes share.
pub fn prefix_of(key: &str) -> Option<Path> {
    serde_json::from_str(key.strip_prefix(PREFIX)?).ok()
}

pub fn is_key(key: &str) -> bool {
    key.starts_with(PREFIX)
}

/// The keys of the bands lane `key` sits in, outermost first: one per tier
/// it has. Its own path's band holds it and any lanes deeper.
pub fn bands_of(key: &str) -> Vec<String> {
    let Some(path) = tiers::path_of_key(key) else {
        return Vec::new();
    };
    (1..=path.len())
        .map(|len| self::key(&path[..len]))
        .collect()
}

/// Whether lane `key` is out of sight: collapsed itself or in a collapsed
/// band.
pub fn hidden(key: &str, collapsed: &BTreeSet<String>) -> bool {
    collapsed.contains(key) || bands_of(key).iter().any(|band| collapsed.contains(band))
}

/// A part of the tree: a band, or a lane once its path is no deeper.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Node {
    Band(Path),
    Lane(String),
}

/// The node lane `key` (at `path`, None outside the tree) is in at `depth`:
/// the band of its first `depth + 1` tiers, else the lane itself.
fn node(key: &str, path: Option<&Path>, depth: usize) -> Node {
    match path {
        Some(path) if path.len() > depth => Node::Band(path[..=depth].to_vec()),
        _ => Node::Lane(key.to_string()),
    }
}

/// Where each node first comes in `order`. Lanes in `moved` say where only
/// nodes that hold none of the others go, so a lane moved out of its band
/// leaves the band where it was.
pub(crate) type Ranks = HashMap<Node, usize>;

pub(crate) fn ranks(order: &[String], moved: &[&str]) -> Ranks {
    let mut ranks = Ranks::new();
    let mut of_moved = Ranks::new();
    for (ix, key) in order.iter().enumerate() {
        let path = tiers::path_of_key(key);
        let into = if moved.contains(&key.as_str()) {
            &mut of_moved
        } else {
            &mut ranks
        };
        for depth in 0..=path.as_ref().map_or(0, Vec::len) {
            into.entry(node(key, path.as_ref(), depth)).or_insert(ix);
        }
    }
    for (node, ix) in of_moved {
        ranks.entry(node).or_insert(ix);
    }
    ranks
}

/// Two lanes at a depth where neither node has a rank: the caller orders
/// them. `a_lane` / `b_lane`: the node is the lane itself, not a band.
pub(crate) struct Unranked {
    pub depth: usize,
    pub a_lane: bool,
    pub b_lane: bool,
}

/// Lane order by the tree: at the first depth the lanes' nodes differ, the
/// node with the rank first, else the earlier rank.
pub(crate) fn tree_order(
    a: (&str, Option<&Path>),
    b: (&str, Option<&Path>),
    ranks: &Ranks,
) -> Result<Ordering, Unranked> {
    for depth in 0.. {
        let (na, nb) = (node(a.0, a.1, depth), node(b.0, b.1, depth));
        if na == nb {
            if matches!(na, Node::Lane(_)) {
                return Ok(Ordering::Equal);
            }
            continue;
        }
        return match (ranks.get(&na), ranks.get(&nb)) {
            (Some(i), Some(j)) => Ok(i.cmp(j)),
            (Some(_), None) => Ok(Ordering::Less),
            (None, Some(_)) => Ok(Ordering::Greater),
            (None, None) => Err(Unranked {
                depth,
                a_lane: matches!(na, Node::Lane(_)),
                b_lane: matches!(nb, Node::Lane(_)),
            }),
        };
    }
    unreachable!("paths are finite")
}

/// `order`, every lane key, with each band's lanes together: where the
/// user put them, as [`ranks`] reads it.
pub fn regroup(order: &[String], moved: &[&str]) -> Vec<String> {
    let ranks = ranks(order, moved);
    let mut keyed: Vec<(String, Option<Path>)> = (order.iter())
        .map(|key| (key.clone(), tiers::path_of_key(key)))
        .collect();
    keyed.sort_by(|(a, pa), (b, pb)| {
        tree_order((a, pa.as_ref()), (b, pb.as_ref()), &ranks).unwrap_or(Ordering::Equal)
    });
    keyed.into_iter().map(|(key, _)| key).collect()
}

/// How far a move goes among its node's siblings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    By(isize),
    First,
    Last,
}

/// `order` (every lane key) with what `target` names moved among its
/// siblings, skipping those wholly out of sight. A band key moves its band.
/// A lane key moves the smallest part of the tree it is in that has a
/// sibling in sight: itself in its band, or its band when it is alone in it.
/// `None` when nothing moves.
pub fn step(
    order: &[String],
    target: &str,
    step: Step,
    collapsed: &BTreeSet<String>,
) -> Option<Vec<String>> {
    if hidden(target, collapsed) {
        return None;
    }
    let order = regroup(order, &[]);
    let keyed: Vec<(&str, Option<Path>)> = (order.iter())
        .map(|key| (key.as_str(), tiers::path_of_key(key)))
        .collect();
    let in_sight = |of: &Node, depth: usize| {
        (keyed.iter())
            .filter(|(key, path)| node(key, path.as_ref(), depth) == *of)
            .any(|(key, _)| !hidden(key, collapsed))
    };
    // The node that moves, and its depth.
    let (moving, depth) = if let Some(prefix) = prefix_of(target) {
        let depth = prefix.len().checked_sub(1)?;
        (Node::Band(prefix), depth)
    } else {
        let path = tiers::path_of_key(target);
        let deepest = path.as_ref().map_or(0, Vec::len);
        (0..=deepest).rev().find_map(|depth| {
            let node = node(target, path.as_ref(), depth);
            let parent = (depth > 0).then(|| self::node(target, path.as_ref(), depth - 1));
            let siblings = siblings(&keyed, parent.as_ref(), depth);
            (siblings
                .iter()
                .filter(|s| **s != node && in_sight(s, depth))
                .count()
                > 0)
            .then_some((node, depth))
        })?
    };
    // Its parent: the band one tier up, or the top.
    let anchor = keyed
        .iter()
        .find(|(key, path)| node(key, path.as_ref(), depth) == moving)?;
    let parent = (depth > 0).then(|| node(anchor.0, anchor.1.as_ref(), depth - 1));
    let siblings = siblings(&keyed, parent.as_ref(), depth);
    let shown: Vec<&Node> = (siblings.iter())
        .filter(|s| **s == moving || in_sight(s, depth))
        .collect();
    let at = shown.iter().position(|s| **s == moving)?;
    let to = match step {
        Step::By(delta) => at
            .checked_add_signed(delta)
            .filter(|to| *to < shown.len())?,
        Step::First => 0,
        Step::Last => shown.len() - 1,
    };
    if to == at {
        return None;
    }
    // Move it next to the sibling in sight it passes, among all siblings.
    let mut arranged: Vec<Node> = siblings.iter().filter(|s| **s != moving).cloned().collect();
    let beside = shown[to];
    let ix = arranged.iter().position(|s| s == beside)?;
    arranged.insert(if to > at { ix + 1 } else { ix }, moving);
    // The parent's lanes are together; lay them out in the new order.
    let under: Vec<usize> = (keyed.iter().enumerate())
        .filter(|(_, (key, path))| {
            parent
                .as_ref()
                .is_none_or(|parent| node(key, path.as_ref(), depth - 1) == *parent)
        })
        .map(|(ix, _)| ix)
        .collect();
    let first = *under.first()?;
    let mut laid: Vec<String> = Vec::new();
    for sibling in &arranged {
        laid.extend(
            (under.iter())
                .filter(|&&ix| node(keyed[ix].0, keyed[ix].1.as_ref(), depth) == *sibling)
                .map(|&ix| keyed[ix].0.to_string()),
        );
    }
    let mut moved = order.clone();
    moved.splice(first..first + under.len(), laid);
    (moved != order).then_some(moved)
}

/// The nodes at `depth` under `parent` (the top when None), in order.
fn siblings(keyed: &[(&str, Option<Path>)], parent: Option<&Node>, depth: usize) -> Vec<Node> {
    let mut found: Vec<Node> = Vec::new();
    for (key, path) in keyed {
        if let Some(parent) = parent
            && node(key, path.as_ref(), depth - 1) != *parent
        {
            continue;
        }
        // A lane ending above `depth` is its own node there and below.
        let node = node(key, path.as_ref(), depth);
        if !found.contains(&node) {
            found.push(node);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane(path: &[&str]) -> String {
        let path: Path = path.iter().map(|v| Some(v.to_string())).collect();
        tiers::lane_key(&path)
    }

    fn titles(order: &[String]) -> Vec<String> {
        (order.iter())
            .map(|key| match tiers::path_of_key(key) {
                Some(path) => tiers::title(&path),
                None => key.replace('\u{0}', ""),
            })
            .collect()
    }

    fn board() -> Vec<String> {
        vec![
            lane(&["home"]),
            lane(&["home", "search"]),
            lane(&["home", "search", "testing"]),
            lane(&["home", "docs"]),
            lane(&["work", "billing"]),
            lane(&["work", "infra"]),
            crate::lanes::UNPLACED.to_string(),
        ]
    }

    #[test]
    fn a_lane_dragged_out_of_its_band_comes_back_to_its_edge() {
        let mut order = board();
        // `work › infra` dropped first: work stays where it was, and the lane
        // goes to the front of work.
        let infra = order.remove(5);
        order.insert(0, infra.clone());
        assert_eq!(
            titles(&regroup(&order, &[&infra])),
            [
                "home",
                "home › search",
                "home › search › testing",
                "home › docs",
                "work › infra",
                "work › billing",
                "unlabelled",
            ]
        );
        // Dropped between home's search lanes, docs comes out after them.
        let mut order = board();
        let docs = order.remove(3);
        order.insert(2, docs.clone());
        assert_eq!(titles(&regroup(&order, &[&docs])), titles(&board()));
    }

    #[test]
    fn a_band_alone_in_its_lane_and_whole_bands_step_among_their_siblings() {
        let none = BTreeSet::new();
        // `home › docs` is alone under docs: it steps past the search band.
        let docs = lane(&["home", "docs"]);
        let got = step(&board(), &docs, Step::By(-1), &none).unwrap();
        assert_eq!(
            titles(&got)[..4],
            [
                "home",
                "home › docs",
                "home › search",
                "home › search › testing"
            ]
        );
        // The home band steps right, past work, all its lanes with it.
        let home = key(&[Some("home".into())]);
        let got = step(&board(), &home, Step::By(1), &none).unwrap();
        assert_eq!(
            titles(&got),
            [
                "work › billing",
                "work › infra",
                "home",
                "home › search",
                "home › search › testing",
                "home › docs",
                "unlabelled",
            ]
        );
        // A lane with its own sub-lanes steps among them.
        let search = lane(&["home", "search"]);
        let got = step(&board(), &search, Step::Last, &none).unwrap();
        assert_eq!(
            titles(&got)[1..3],
            ["home › search › testing", "home › search"]
        );
        // Already first: nothing moves.
        let home_lane = lane(&["home"]);
        assert_eq!(step(&board(), &home_lane, Step::First, &none), None);
    }

    #[test]
    fn steps_skip_siblings_out_of_sight_and_bands_hide_their_lanes() {
        let mut collapsed = BTreeSet::new();
        collapsed.insert(key(&[Some("home".into()), Some("search".into())]));
        let docs = lane(&["home", "docs"]);
        let testing = lane(&["home", "search", "testing"]);
        assert!(hidden(&testing, &collapsed));
        assert!(!hidden(&docs, &collapsed));
        // With the search band out of sight, one step left passes the home
        // lane, the one in sight beside it.
        let got = step(&board(), &docs, Step::By(-1), &collapsed).unwrap();
        assert_eq!(
            titles(&got)[..4],
            [
                "home › docs",
                "home",
                "home › search",
                "home › search › testing"
            ]
        );
        assert_eq!(
            bands_of(&testing)[..2],
            [
                key(&[Some("home".into())]),
                key(&[Some("home".into()), Some("search".into())])
            ]
        );
    }
}
