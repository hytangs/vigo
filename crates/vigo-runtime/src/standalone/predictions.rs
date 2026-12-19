//! Retain one bounded set of resolved calls for the active realtime view.
//! Resolve each FULL_DATASET normally so freshness, duplicate IDs and
//! rejection diagnostics retain exactly the full-build semantics.
use super::{city::Timetable, linked_trips::Candidates};
use crate::realtime::{ResolvedUpdates, Schedule};
use std::collections::{HashMap, HashSet};
use vigo_route::timetable::{RealtimeTripInput, SegmentClock, TimetableBlockPool};

pub(super) struct Predictions {
    context: [u8; 32],
    fingerprint: [u8; 32],
    changes: ResolvedUpdates,
}
impl Predictions {
    pub(super) fn retain(
        context: [u8; 32],
        fingerprint: [u8; 32],
        mut changes: ResolvedUpdates,
    ) -> Option<Self> {
        if !changes.added.is_empty() {
            return None;
        }
        changes.outcomes = Vec::new();
        let state = Self {
            context,
            fingerprint,
            changes,
        };
        (state.bytes() <= 16 * 1024 * 1024).then_some(state)
    }
    pub(super) fn bytes(&self) -> usize {
        self.changes.canceled.capacity()
            + self.changes.replacements.capacity() * size_of::<RealtimeTripInput>()
            + self
                .changes
                .replacements
                .iter()
                .map(|r| r.stops.capacity() * size_of::<vigo_route::timetable::RealtimeCallInput>())
                .sum::<usize>()
    }
    pub(super) fn patch(
        &self,
        context: [u8; 32],
        next: &ResolvedUpdates,
        schedule: &Schedule,
        candidates: &Candidates,
        timetable: &mut Timetable,
        pool: &mut TimetableBlockPool,
    ) -> Option<usize> {
        let old = &self.changes;
        if self.context != context
            || timetable.reuse_fingerprint != Some(self.fingerprint)
            || !next.added.is_empty()
            || old.canceled != next.canceled
            || old.replacements.len() != next.replacements.len()
        {
            return None;
        }
        let mut edits = HashMap::<u32, Vec<SegmentClock>>::new();
        let mut boundaries = HashSet::new();
        let mut total = 0;
        for (a, b) in old.replacements.iter().zip(&next.replacements) {
            if a.trip != b.trip || a.stops.len() != b.stops.len() {
                return None;
            }
            let mut different = false;
            for (u, v) in a.stops.iter().zip(&b.stops) {
                if u.stop != v.stop
                    || u.sequence != v.sequence
                    || u.can_board != v.can_board
                    || u.can_alight != v.can_alight
                {
                    return None;
                }
                different |= u.arrival != v.arrival || u.departure != v.departure;
            }
            if !different {
                continue;
            }
            if !b.valid_calls(schedule.stop_count) {
                return None;
            }
            for (j, (u, v)) in a.stops.windows(2).zip(b.stops.windows(2)).enumerate() {
                if u[0].departure == v[0].departure && u[1].arrival == v[1].arrival {
                    continue;
                }
                total += 1;
                if total > 256 {
                    return None;
                }
                if j == 0 || j + 2 == a.stops.len() {
                    boundaries.insert(schedule.names.trip_ids[a.trip as usize].as_str());
                }
                edits.entry(a.trip).or_default().push(SegmentClock {
                    trip: a.trip,
                    offset: j as u32,
                    departure: v[0].departure as u32,
                    arrival: v[1].arrival as u32,
                });
            }
        }
        if !boundaries.is_empty() && !links_unchanged(schedule, candidates, &boundaries, old, next)
        {
            return None;
        }
        // A physical trip may be carried in several through runs after a
        // split. Apply the edit to every copy, never just the first one.
        let mut plan = Vec::new();
        for (&trip, parts) in timetable.links.iter() {
            for part in parts {
                if let Some(changes) = edits.get(&part.trip) {
                    for c in changes {
                        if c.offset >= part.len || plan.len() >= 256 {
                            return None;
                        }
                        plan.push(SegmentClock {
                            trip,
                            offset: part.first - 1 + c.offset,
                            ..*c
                        });
                    }
                }
            }
        }
        for (trip, changes) in edits {
            if !timetable.links.contains_physical(trip) {
                plan.extend(changes);
            }
        }
        timetable
            .kernel
            .retime_segments(&plan, pool)
            .then_some(plan.len())
    }
}

// A changed terminal clock can make a previously impossible continuation
// possible, or switch the earliest target across dates. Preserve all pair
// comparisons, even for candidates that weren't selected in the old view.
fn links_unchanged(
    schedule: &Schedule,
    candidates: &Candidates,
    touched: &HashSet<&str>,
    old: &ResolvedUpdates,
    new: &ResolvedUpdates,
) -> bool {
    let names = schedule.names;
    let times = |trip: usize| {
        if old.canceled[trip] != 0 {
            return None;
        }
        if let Ok(index) = old
            .replacements
            .binary_search_by_key(&(trip as u32), |r| r.trip)
        {
            let get = |r: &RealtimeTripInput| {
                (
                    r.stops[0].departure as u32,
                    r.stops.last().unwrap().arrival as u32,
                )
            };
            let a = &old.replacements[index];
            return (a.stops.len() > 1).then(|| (get(a), get(&new.replacements[index])));
        }
        let start = schedule.trip_start[trip] as usize;
        let end = schedule.trip_start[trip + 1] as usize;
        (start < end).then(|| {
            let pair = (
                schedule.departure_seconds[start],
                schedule.arrival_seconds[end - 1],
            );
            (pair, pair)
        })
    };
    let instances = |id: &str| {
        names
            .trip_index()
            .matches(&names.trip_ids, id)
            .filter(|&i| names.trip_ids[i] == id)
            .filter_map(times)
            .collect::<Vec<_>>()
    };
    for (from, to) in candidates.pairs() {
        if !touched.contains(from) && !touched.contains(to) {
            continue;
        }
        let targets = instances(to);
        for &((a, _), (b, _)) in &targets {
            if a != b
                && targets
                    .iter()
                    .any(|&((c, _), (d, _))| a.cmp(&c) != b.cmp(&d))
            {
                return false;
            }
        }
        for ((_, a), (_, b)) in instances(from) {
            if targets.iter().any(|&((c, _), (d, _))| (a <= c) != (b <= d)) {
                return false;
            }
        }
    }
    true
}
