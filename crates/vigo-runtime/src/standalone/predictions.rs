//! Retain bounded resolved calls with their realtime timetable.
//! Reuse per-row outcomes only for an identity-preserving correction
//! to the immediately preceding publication.
use super::city::{ScheduleSource, Timetable};
use crate::realtime::{Clock, Input, Outcome, ResolvedUpdates, Schedule, corrected_calls};
use std::collections::{HashMap, HashSet};
use vigo_route::Buffer;
use vigo_route::timetable::{
    RealtimeTimetableResult, RealtimeTripInput, SegmentClock, TimetableBlockPool,
};

impl ScheduleSource {
    /// Publish each immutable column independently. A live view can retain
    /// a column without pinning the entire source, and edits use copy on write.
    pub(super) fn share_columns(mut self) -> Self {
        fn share<T: Send + Sync + 'static>(column: &mut Buffer<T>) {
            if let Buffer::Owned(values) = column {
                *column = Buffer::from_owner(std::mem::take(values));
            }
        }
        let a = &mut self.arrays;
        share(&mut a.departure_seconds);
        share(&mut a.arrival_seconds);
        share(&mut a.from_stop);
        share(&mut a.to_stop);
        share(&mut a.sequence);
        share(&mut a.segment_trip);
        share(&mut a.segment_run);
        share(&mut a.continuity_break);
        share(&mut a.can_board);
        share(&mut a.can_alight);
        share(&mut a.trip_start);
        self
    }

    /// The City reader assigns dense runs in trip order. If all replacement
    /// calls preserve those runs, stops and permissions, only the two clock
    /// arrays need new storage. Other observations use the general compiler.
    pub(super) fn retimed(&self, changes: &ResolvedUpdates) -> Option<RealtimeTimetableResult> {
        let a = &self.arrays;
        if !changes.added.is_empty()
            || changes.canceled.contains(&1)
            || a.run_count >= (1 << 29)
            || a.departure_seconds.len() > i32::MAX as usize
            || !changes
                .replacements
                .windows(2)
                .all(|p| p[0].trip < p[1].trip)
        {
            return None;
        }
        for trip in &changes.replacements {
            let t = trip.trip as usize;
            let start = *a.trip_start.get(t)? as usize;
            let end = *a.trip_start.get(t + 1)? as usize;
            if start >= end
                || end > a.departure_seconds.len()
                || trip.stops.len() != end - start + 1
                || !trip.valid_calls(a.stop_count)
                || trip.stops.windows(2).zip(start..end).any(|(pair, i)| {
                    a.from_stop[i] != pair[0].stop
                        || a.to_stop[i] != pair[1].stop
                        || a.sequence[i] != pair[0].sequence as u32
                        || a.can_board[i] != u8::from(pair[0].can_board)
                        || a.can_alight[i] != u8::from(pair[1].can_alight)
                        || a.continuity_break[i] != 0
                        || a.segment_run[i] != a.segment_run[start]
                })
            {
                return None;
            }
        }
        let mut departures = a.departure_seconds.to_vec();
        let mut arrivals = a.arrival_seconds.to_vec();
        let mut indices = Vec::with_capacity(changes.replacements.len());
        for trip in &changes.replacements {
            indices.push(trip.trip);
            let start = a.trip_start[trip.trip as usize] as usize;
            for (pair, i) in trip.stops.windows(2).zip(start..) {
                departures[i] = pair[0].departure as u32;
                arrivals[i] = pair[1].arrival as u32;
            }
        }
        Some(RealtimeTimetableResult {
            departure_seconds: departures.into(),
            arrival_seconds: arrivals.into(),
            from_stop: a.from_stop.clone(),
            to_stop: a.to_stop.clone(),
            sequence: a.sequence.clone(),
            segment_trip: a.segment_trip.clone(),
            segment_run: a.segment_run.clone(),
            continuity_break: a.continuity_break.clone(),
            can_board: a.can_board.clone(),
            can_alight: a.can_alight.clone(),
            trip_start: a.trip_start.clone(),
            departure_offset: Default::default(),
            departure_order: Default::default(),
            run_count: a.run_count,
            active_segment_count: a.departure_seconds.len() as u32,
            realtime_trip_indices: indices.into(),
        })
    }
}

impl Timetable {
    pub(super) fn with_predictions(
        &mut self,
        update: impl FnOnce(&mut Predictions, &mut Self) -> Option<usize>,
    ) -> Option<usize> {
        let mut predictions = self.predictions.take()?;
        let result = update(&mut predictions, self);
        self.predictions = Some(predictions);
        result
    }
}

pub(super) struct Predictions {
    context: [u8; 32],
    fingerprint: Option<[u8; 32]>,
    pub(super) publication: Option<u64>,
    outcomes: Vec<Outcome>,
    canceled: Vec<u8>,
    replacements: Vec<RealtimeTripInput>,
    has_additions: bool,
}
impl Predictions {
    pub(super) fn retain(
        context: [u8; 32],
        fingerprint: [u8; 32],
        changes: ResolvedUpdates,
        publication: Option<u64>,
    ) -> Option<Self> {
        // Extra trips have their own indices after the scheduled trips.
        // Keep them in the compiled view only. A delta can retime a scheduled
        // trip alongside them, but corrected_calls rejects any changed addition.
        let state = Self {
            context,
            fingerprint: Some(fingerprint),
            publication,
            has_additions: !changes.added.is_empty(),
            outcomes: changes.outcomes,
            canceled: changes.canceled,
            replacements: changes.replacements,
        };
        (state.bytes() <= 16 * 1024 * 1024).then_some(state)
    }
    pub(super) fn bytes(&self) -> usize {
        self.outcomes.capacity() * size_of::<Outcome>()
            + self.canceled.capacity()
            + self.replacements.capacity() * size_of::<RealtimeTripInput>()
            + self
                .replacements
                .iter()
                .map(|r| r.stops.capacity() * size_of::<vigo_route::timetable::RealtimeCallInput>())
                .sum::<usize>()
    }
    pub(super) fn correct(
        &mut self,
        context: [u8; 32],
        correction: (&super::realtime_poll::Correction, &Input, Clock),
        schedule: &Schedule,
        timetable: &mut Timetable,
        pool: &mut TimetableBlockPool,
    ) -> Option<usize> {
        let (delta, input, clock) = correction;
        if self.publication != Some(delta.previous)
            || self.context != context
            || timetable.reuse_fingerprint != self.fingerprint
        {
            return None;
        }
        let mut next = corrected_calls(&self.outcomes, schedule, input, clock, &delta.indices)?;
        next.sort_unstable_by_key(|r| r.trip);
        let positions = next
            .iter()
            .map(|r| {
                self.replacements
                    .binary_search_by_key(&r.trip, |b| b.trip)
                    .ok()
            })
            .collect::<Option<Vec<_>>>()?;
        let pairs = positions.iter().map(|&i| &self.replacements[i]).zip(&next);
        let n = self.repair(pairs, &next, schedule, timetable, pool)?;
        for (i, r) in positions.into_iter().zip(next) {
            // Reuse the original allocation. The shape check guarantees equal lengths.
            let stops = &mut self.replacements[i].stops;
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
        if self.context != context
            || timetable.reuse_fingerprint != self.fingerprint
            || self.has_additions
            || !next.added.is_empty()
            || self.canceled != next.canceled
            || self.replacements.len() != next.replacements.len()
        {
            return None;
        }
        self.repair(
            self.replacements.iter().zip(&next.replacements),
            &next.replacements,
            schedule,
            timetable,
            pool,
        )
    }

    fn repair<'a>(
        &self,
        pairs: impl Iterator<Item = (&'a RealtimeTripInput, &'a RealtimeTripInput)>,
        next: &[RealtimeTripInput],
        schedule: &Schedule,
        timetable: &mut Timetable,
        pool: &mut TimetableBlockPool,
    ) -> Option<usize> {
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
        // The dependency check indexes the scheduled trips only. A terminal
        // change on a linked trip with extra instances needs a full check.
        if !boundaries.is_empty()
            && (self.has_additions || !links_unchanged(schedule, &boundaries, self, next))
        {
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
    old: &Predictions,
    new: &[RealtimeTripInput],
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
                .binary_search_by_key(&(trip as u32), |r| r.trip)
                .map_or(a, |i| &new[i]);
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
