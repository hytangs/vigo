//! Retain one bounded set of resolved calls for the active realtime view.
//! Reuse per-row outcomes only for an identity-preserving correction
//! to the immediately preceding publication.
use super::city::Timetable;
use crate::realtime::{ResolvedUpdates, Schedule};
use std::collections::{HashMap, HashSet};
use vigo_route::timetable::{RealtimeTripInput, SegmentClock, TimetableBlockPool};

pub(super) struct Predictions {
    context: [u8; 32],
    fingerprint: Option<[u8; 32]>,
    pub(super) publication: Option<u64>,
    changes: ResolvedUpdates,
}
impl Predictions {
    pub(super) fn retain(
        context: [u8; 32],
        fingerprint: [u8; 32],
        changes: ResolvedUpdates,
        publication: Option<u64>,
    ) -> Option<Self> {
        if !changes.added.is_empty() {
            return None;
        }
        let state = Self {
            context,
            fingerprint: Some(fingerprint),
            publication,
            changes,
        };
        (state.bytes() <= 16 * 1024 * 1024).then_some(state)
    }
    pub(super) fn bytes(&self) -> usize {
        self.changes.outcomes.capacity() * size_of::<crate::realtime::Outcome>()
            + self.changes.canceled.capacity()
            + self.changes.replacements.capacity() * size_of::<RealtimeTripInput>()
            + self
                .changes
                .replacements
                .iter()
                .map(|r| r.stops.capacity() * size_of::<vigo_route::timetable::RealtimeCallInput>())
                .sum::<usize>()
    }
    pub(super) fn correct(
        &mut self,
        context: [u8; 32],
        correction: (&super::realtime_poll::Correction, ResolvedUpdates),
        schedule: &Schedule,
        timetable: &mut Timetable,
        pool: &mut TimetableBlockPool,
    ) -> Option<usize> {
        let (delta, mut next) = correction;
        if self.publication != Some(delta.previous)
            || self.context != context
            || timetable.reuse_fingerprint != self.fingerprint
            || next.replacements.len() != delta.indices.len()
            || delta
                .indices
                .iter()
                .zip(&next.outcomes)
                .any(|(&i, outcome)| {
                    !matches!(outcome, crate::realtime::Outcome::Applied { .. })
                        || self.changes.outcomes.get(i) != Some(outcome)
                })
        {
            return None;
        }
        next.replacements.sort_unstable_by_key(|r| r.trip);
        let positions = next
            .replacements
            .iter()
            .map(|r| {
                self.changes
                    .replacements
                    .binary_search_by_key(&r.trip, |b| b.trip)
                    .ok()
            })
            .collect::<Option<Vec<_>>>()?;
        let pairs = positions
            .iter()
            .map(|&i| &self.changes.replacements[i])
            .zip(&next.replacements);
        let n = self.repair(pairs, &next, schedule, timetable, pool)?;
        for (i, r) in positions.into_iter().zip(next.replacements) {
            // Reuse the original allocation. The shape check guarantees equal lengths.
            let stops = &mut self.changes.replacements[i].stops;
            stops.clear();
            stops.extend(r.stops);
        }
        // The old digest can no longer identify this timetable. Live cache keys
        // remain unique without hashing thousands of untouched predictions.
        self.fingerprint = None;
        timetable.reuse_fingerprint = None;
        Some(n)
    }

    pub(super) fn patch(
        &self,
        context: [u8; 32],
        next: &ResolvedUpdates,
        schedule: &Schedule,
        timetable: &mut Timetable,
        pool: &mut TimetableBlockPool,
    ) -> Option<usize> {
        let old = &self.changes;
        if self.context != context
            || timetable.reuse_fingerprint != self.fingerprint
            || !next.added.is_empty()
            || old.canceled != next.canceled
            || old.replacements.len() != next.replacements.len()
        {
            return None;
        }
        self.repair(
            old.replacements.iter().zip(&next.replacements),
            next,
            schedule,
            timetable,
            pool,
        )
    }

    fn repair<'a>(
        &self,
        pairs: impl Iterator<Item = (&'a RealtimeTripInput, &'a RealtimeTripInput)>,
        next: &ResolvedUpdates,
        schedule: &Schedule,
        timetable: &mut Timetable,
        pool: &mut TimetableBlockPool,
    ) -> Option<usize> {
        let old = &self.changes;
        let mut edits = HashMap::<u32, Vec<SegmentClock>>::new();
        let mut boundaries = HashSet::new();
        let mut total = 0;
        for (a, b) in pairs {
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
                if (j == 0 && u[0].departure != v[0].departure)
                    || (j + 2 == a.stops.len() && u[1].arrival != v[1].arrival)
                {
                    boundaries.extend(timetable.links.dependencies(a.trip)?);
                }
                edits.entry(a.trip).or_default().push(SegmentClock {
                    trip: a.trip,
                    offset: j as u32,
                    departure: v[0].departure as u32,
                    arrival: v[1].arrival as u32,
                });
            }
        }
        if !boundaries.is_empty() && !links_unchanged(schedule, &boundaries, old, next) {
            return None;
        }
        // A physical trip may be carried in several through runs after a
        // split. Apply the edit to every copy, never just the first one.
        let mut plan = Vec::new();
        for (physical, changes) in edits {
            let mut copies = timetable.links.occurrences(physical).peekable();
            if copies.peek().is_none() {
                plan.extend(changes);
                continue;
            }
            for (trip, part) in copies {
                for c in &changes {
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
    touched: &HashSet<(u32, u32)>,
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
            let b = new
                .replacements
                .binary_search_by_key(&(trip as u32), |r| r.trip)
                .map_or(a, |i| &new.replacements[i]);
            return (a.stops.len() > 1).then(|| (get(a), get(b)));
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
    for &(a, b) in touched {
        let from = &names.trip_ids[a as usize];
        let to = &names.trip_ids[b as usize];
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
