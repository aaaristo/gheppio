//! Which segments are searched together (DESIGN.md, section 17).
//!
//! A large index is searched in groups of segments, each by a run of its own. The numbers of the groups are in
//! the manifest, so that a group stays mostly the same.

use std::collections::{BTreeMap, BTreeSet};

use rondine::prelude::*;

use crate::model::{Manifest, SegmentEntry};

/// Settings of a deployment: how large a group gets, and how many are searched at the same time.
pub const GROUP_MB: &str = "GHEPPIO_GROUP_MB";
pub const FAN_OUT: &str = "GHEPPIO_FAN_OUT";

/// A group with this many vectors is full, whatever its size (to measure).
const MAX_VECTORS: f64 = 50_000.0;
/// More groups than this only get larger.
const MAX_GROUPS: usize = 256;
/// Segments that change their group in one new version of an index, unless a group is given up.
const MOVES: usize = 4;

/// Bytes of a full group.
pub fn target(ctx: &Ctx) -> Result<f64> {
    let mb = ctx.var(GROUP_MB).and_then(|v| v.trim().parse::<f64>().ok()).filter(|mb| mb.is_finite() && *mb > 0.0);
    mb.map(|mb| mb * 1024.0 * 1024.0).ok_or_else(|| Error::internal(format!("{GROUP_MB} must be a number above 0")))
}

/// How many groups one search works on at the same time.
pub fn fan_out(ctx: &Ctx) -> Result<usize> {
    let most = rondine::limits::MAX_CONCURRENCY;
    let n = ctx.var(FAN_OUT).and_then(|v| v.trim().parse().ok()).filter(|n| (1..=most).contains(n));
    n.ok_or_else(|| Error::internal(format!("{FAN_OUT} must be a whole number from 1 to {most}")))
}

/// The index as each group sees it: only with its own segments.
pub fn split(m: &Manifest) -> Vec<Manifest> {
    let mut groups: BTreeMap<u16, Vec<SegmentEntry>> = BTreeMap::new();
    for s in &m.segments {
        groups.entry(s.group).or_default().push(s.clone());
    }
    groups.into_values().map(|segments| with(m, segments)).collect()
}

/// The index with only these segments.
pub fn with(m: &Manifest, segments: Vec<SegmentEntry>) -> Manifest {
    Manifest { segments, set_aside: vec![], ..m.clone() }
}

/// How much of a group a segment fills.
fn load(s: &SegmentEntry, target: f64) -> f64 {
    let vectors: f64 = s.vectors.iter().map(|v| f64::from(v.count)).sum();
    (s.size as f64 / target).max(vectors / MAX_VECTORS)
}

fn place_of(loads: &[f64], better: impl Fn(f64, f64) -> bool) -> usize {
    (1..loads.len()).fold(0, |best, i| if better(loads[i], loads[best]) { i } else { best })
}

/// Gives every segment a group. Those in `known` have one already, and few of them change it.
pub fn balance(segments: &mut [SegmentEntry], known: &BTreeSet<Ulid>, target: f64) {
    // the groups that still have segments, numbered without gaps
    let old: BTreeSet<u16> = segments.iter().filter(|s| known.contains(&s.id)).map(|s| s.group).collect();
    let mut group: Vec<Option<usize>> =
        segments.iter().map(|s| old.iter().position(|g| *g == s.group).filter(|_| known.contains(&s.id))).collect();
    let mut loads = vec![0.0; old.len().max(1)];
    for (s, g) in segments.iter().zip(&group) {
        if let Some(g) = g {
            loads[*g] += load(s, target);
        }
    }

    let total: f64 = segments.iter().map(|s| load(s, target)).sum();
    while total > loads.len() as f64 && loads.len() < MAX_GROUPS {
        loads.push(0.0);
    }
    // Clearly less than what the others can hold, so that a group isn't given up and added again all the time.
    while loads.len() > 1 && total < (loads.len() - 1) as f64 * 0.75 {
        let gone = place_of(&loads, |a, b| a < b);
        loads.swap_remove(gone);
        for g in &mut group {
            *g = match *g {
                Some(g) if g == gone => None,
                Some(g) if g == loads.len() => Some(gone), // the last one got its number
                g => g,
            };
        }
    }

    let mut free: Vec<usize> = (0..segments.len()).filter(|i| group[*i].is_none()).collect();
    free.sort_by(|a, b| load(&segments[*b], target).total_cmp(&load(&segments[*a], target)));
    for i in free {
        let smallest = place_of(&loads, |a, b| a < b);
        group[i] = Some(smallest);
        loads[smallest] += load(&segments[i], target);
    }

    for _ in 0..MOVES {
        let (largest, smallest) = (place_of(&loads, |a, b| a > b), place_of(&loads, |a, b| a < b));
        let apart = loads[largest] - loads[smallest];
        if apart <= 0.5 {
            break;
        }
        // the segment that brings the two closest together
        let after = |i: &usize| (apart - 2.0 * load(&segments[*i], target)).abs();
        let of_largest = (0..segments.len()).filter(|i| group[*i] == Some(largest));
        let Some(i) = of_largest.min_by(|a, b| after(a).total_cmp(&after(b))).filter(|i| after(i) < apart) else { break };
        group[i] = Some(smallest);
        loads[largest] -= load(&segments[i], target);
        loads[smallest] += load(&segments[i], target);
    }

    for (s, g) in segments.iter_mut().zip(group) {
        s.group = g.unwrap_or(0) as u16;
    }
}
