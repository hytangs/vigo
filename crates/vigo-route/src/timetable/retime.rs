//! Repair clocks in a uniquely owned timetable. All fallible checks run
//! before the first write. Structural changes require a new timetable.
use super::*;

#[derive(Clone, Copy)]
pub struct SegmentClock {
    pub trip: u32,
    pub offset: u32,
    pub departure: u32,
    pub arrival: u32,
}

impl TimetableKernel {
    /// Patch a bounded number of segments without changing their run, stops
    /// or permissions. False leaves the old timetable completely intact.
    pub fn retime_segments(
        &mut self,
        changes: &[SegmentClock],
        pool: &mut TimetableBlockPool,
    ) -> bool {
        if changes.len() > 256
            || self.departure_seconds.is_external()
            || self.arrival_seconds.is_external()
        {
            return false;
        }
        let mut plan = Vec::with_capacity(changes.len());
        let mut work = 0;
        for c in changes {
            let trip = c.trip as usize;
            if trip >= self.trip_start.len() - 1
                || c.departure > c.arrival
                || c.arrival > EXIT_TIME_MASK
            {
                return false;
            }
            let Some(seg) = self.trip_start[trip].checked_add(c.offset) else {
                return false;
            };
            if seg >= self.trip_start[trip + 1] {
                return false;
            }
            let i = seg as usize;
            let old = self.departure_seconds[i];
            if old == c.departure && self.arrival_seconds[i] == c.arrival {
                continue;
            }
            let lo = self
                .scan_times
                .partition_point(|&t| t < old.min(c.departure));
            let hi = self
                .scan_times
                .partition_point(|&t| t <= old.max(c.departure));
            work += self.scan_time_offsets[hi] - self.scan_time_offsets[lo];
            if work > 131_072 {
                return false;
            }
            plan.push((i, *c));
        }
        plan.sort_unstable_by_key(|p| p.0);
        if plan.windows(2).any(|p| p[0].0 == p[1].0) {
            return false;
        }
        for (k, &(i, c)) in plan.iter().enumerate() {
            let run = self.segment_run[i] as usize;
            if i > self.run_start[run] as usize {
                let prev = if k > 0 && plan[k - 1].0 == i - 1 {
                    plan[k - 1].1.arrival
                } else {
                    self.arrival_seconds[i - 1]
                };
                if prev > c.departure {
                    return false;
                }
            }
            if i + 1 < self.run_end[run] as usize
                && plan.get(k + 1).is_none_or(|p| p.0 != i + 1)
                && c.arrival > self.departure_seconds[i + 1]
            {
                return false;
            }
        }
        // A fork running a scenario must continue seeing the old arrays.
        macro_rules! unique { ($($field:ident),+) => {
            if $(Arc::get_mut(&mut self.$field).is_none())||+ {return false;}
        }}
        unique!(
            departure_seconds,
            arrival_seconds,
            scan_times,
            scan_time_offsets,
            scan_time_needs_closure,
            scan_events,
            scan_arrivals,
            scan_segments,
            exit_events,
            departure_events
        );
        for (i, c) in plan {
            self.retime_one(i, c, pool);
        }
        self.query
            .rebind(self.stop_count, self.run_count, self.trip_start.len() - 1);
        true
    }

    fn retime_one(&mut self, i: usize, c: SegmentClock, pool: &mut TimetableBlockPool) {
        let old = self.departure_seconds[i];
        let run = self.segment_run[i];
        let from = self.from_stop[i] as usize;
        let to = self.to_stop[i] as usize;
        let lo = self
            .scan_times
            .partition_point(|&t| t < old.min(c.departure));
        let hi = self
            .scan_times
            .partition_point(|&t| t <= old.max(c.departure));
        let start = self.scan_time_offsets[lo] as usize;
        let end = self.scan_time_offsets[hi] as usize;
        let segments = Arc::get_mut(&mut self.scan_segments).unwrap();
        let events = Arc::get_mut(&mut self.scan_events).unwrap();
        let arrivals = Arc::get_mut(&mut self.scan_arrivals).unwrap();
        // Within a second the segment ID is the stable tie breaker.
        let at = start
            + segments[start..end]
                .binary_search_by_key(&(old, i as u32), |&s| {
                    (self.departure_seconds[s as usize], s)
                })
                .unwrap();
        let flags = events[at].flags();
        let run_base = self.run_start[run as usize];
        let exits = Arc::get_mut(&mut self.exit_events).unwrap();
        let mut replace_exit = |stop: usize, through: u32, before: u32, after: u32| {
            if before == after {
                return;
            }
            let slice = &mut exits
                [self.exit_event_offset[stop] as usize..self.exit_event_offset[stop + 1] as usize];
            let key = construction::exit_order(&ExitEvent::new(before, run, through, run_base));
            let index = slice
                .binary_search_by_key(&key, construction::exit_order)
                .unwrap();
            slice[index] = ExitEvent::new(after, run, through, run_base);
            slice.sort_unstable_by_key(construction::exit_order);
        };
        if flags & SCAN_CAN_ALIGHT != 0 {
            replace_exit(to, i as u32, self.arrival_seconds[i], c.arrival);
        }
        if flags & SCAN_BRIDGE_EXIT != 0 {
            replace_exit(from, i as u32 - 1, old, c.departure);
        }
        if old != c.departure && flags & SCAN_CAN_BOARD != 0 {
            let deps = Arc::get_mut(&mut self.departure_events).unwrap();
            let slice = &mut deps
                [self.departure_offset[from] as usize..self.departure_offset[from + 1] as usize];
            let key = |e: &DepartureEvent| (e.departure, self.run_start[e.run as usize]);
            let index = slice
                .iter()
                .position(|e| key(e) == (old, run_base))
                .unwrap();
            slice[index].departure = c.departure;
            slice.sort_unstable_by_key(key);
        }
        arrivals[at].arrival = c.arrival;
        if old != c.departure {
            let pos = start
                + segments[start..end].partition_point(|&s| {
                    (self.departure_seconds[s as usize], s) < (c.departure, i as u32)
                });
            macro_rules! relocate { ($($column:ident),+) => {
                if pos>at { $($column[at..pos].rotate_left(1);)+ }
                else if pos<at { $($column[pos..=at].rotate_right(1);)+ }
            }}
            relocate!(segments, events, arrivals);
            pool.set_clock(
                Arc::get_mut(&mut self.departure_seconds).unwrap(),
                i,
                c.departure,
            );
        }
        if self.arrival_seconds[i] != c.arrival {
            pool.set_clock(
                Arc::get_mut(&mut self.arrival_seconds).unwrap(),
                i,
                c.arrival,
            );
        }
        // Outside this time interval the segment positions and offsets are
        // unchanged. Recompute closure even for arrival-only corrections.
        let mut buckets = Vec::new();
        for j in start..end {
            let time = self.departure_seconds[segments[j] as usize];
            let close = arrivals[j].arrival == time || events[j].flags() & SCAN_BRIDGE_EXIT != 0;
            match buckets.last_mut() {
                Some((t, _, needs)) if *t == time => *needs |= close,
                _ => buckets.push((time, j as u32, close)),
            }
        }
        Arc::get_mut(&mut self.scan_times)
            .unwrap()
            .splice(lo..hi, buckets.iter().map(|b| b.0));
        Arc::get_mut(&mut self.scan_time_offsets)
            .unwrap()
            .splice(lo..hi, buckets.iter().map(|b| b.1));
        Arc::get_mut(&mut self.scan_time_needs_closure)
            .unwrap()
            .splice(lo..hi, buckets.iter().map(|b| b.2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kernel(times: &[(u32, u32)]) -> TimetableKernel {
        let n = times.len() as u32;
        let from = (0..n).map(|i| i % 7).collect::<Vec<_>>();
        let runs = (0..n).map(|i| i / 4).collect::<Vec<_>>();
        TimetableKernel::from_unindexed_departures(
            TimetableKernelInput {
                stop_count: 7,
                run_count: n / 4,
                departure_seconds: times.iter().map(|t| t.0).collect::<Vec<_>>().into(),
                arrival_seconds: times.iter().map(|t| t.1).collect::<Vec<_>>().into(),
                from_stop: from.into(),
                to_stop: (0..n)
                    .map(|i| (i + 1 + u32::from(i % 3 == 0)) % 7)
                    .collect::<Vec<_>>()
                    .into(),
                segment_run: runs.clone().into(),
                segment_trip: runs.into(),
                sequence: (0..n).collect::<Vec<_>>().into(),
                can_board: (0..n)
                    .map(|i| u8::from(i % 5 != 0))
                    .collect::<Vec<_>>()
                    .into(),
                can_alight: (0..n)
                    .map(|i| u8::from(i % 6 != 0))
                    .collect::<Vec<_>>()
                    .into(),
                trip_start: (0..=n).step_by(4).collect::<Vec<_>>().into(),
                continuity_break: vec![0; n as usize].into(),
                departure_order: vec![].into(),
                departure_offset: vec![].into(),
                transfer_offset: vec![0; 8].into(),
                transfer_to: vec![].into(),
                transfer_duration: vec![].into(),
                forbidden_same_stop: vec![0; 7].into(),
                same_stop_transfer_minimum: None,
                minimum_transfer_buffer_seconds: None,
            },
            None,
        )
        .unwrap()
    }
    fn compare(a: &TimetableKernel, b: &TimetableKernel) {
        assert_eq!(a.scan_segments, b.scan_segments);
        assert_eq!(a.scan_times, b.scan_times);
        assert_eq!(a.scan_time_offsets, b.scan_time_offsets);
        assert_eq!(a.scan_time_needs_closure, b.scan_time_needs_closure);
        assert_eq!(a.departure_offset, b.departure_offset);
        assert_eq!(a.exit_event_offset, b.exit_event_offset);
        for i in 0..a.scan_segments.len() {
            assert_eq!(a.departure_seconds[i], b.departure_seconds[i]);
            assert_eq!(a.arrival_seconds[i], b.arrival_seconds[i]);
            assert_eq!(a.scan_events[i].0, b.scan_events[i].0);
            assert_eq!(a.scan_arrivals[i].arrival, b.scan_arrivals[i].arrival);
            assert_eq!(a.scan_arrivals[i].to, b.scan_arrivals[i].to);
        }
        for (x, y) in a.exit_events.iter().zip(b.exit_events.iter()) {
            assert_eq!(x.0, y.0);
        }
        for (x, y) in a.departure_events.iter().zip(b.departure_events.iter()) {
            assert_eq!((x.departure, x.run), (y.departure, y.run));
        }
    }

    #[test]
    fn edits_match_rebuilds_with_bridges_ties_and_shared_columns() {
        let mut times = (0..1024)
            .map(|i| (i % 4 * 10, i % 4 * 10 + 4))
            .collect::<Vec<_>>();
        let mut k = kernel(&times);
        let mut pool = TimetableBlockPool::default();
        let mut peer = kernel(&times);
        for step in 0..120 {
            if step == 60 {
                peer = kernel(&times);
                peer.share_source_columns(&mut pool);
                k.share_source_columns(&mut pool);
            }
            let mut plan = vec![];
            for j in 0..3 {
                let trip = (step * 17 + j * 31) % 256;
                for offset in 0..4 {
                    let departure = (step * 73 + j * 13) % 41 + offset * 10;
                    let arrival = departure + (step + j + offset) % 11;
                    times[(trip * 4 + offset) as usize] = (departure, arrival);
                    plan.push(SegmentClock {
                        trip,
                        offset,
                        departure,
                        arrival,
                    });
                }
            }
            let other = peer.departure_seconds[plan[0].trip as usize * 4];
            assert!(k.retime_segments(&plan, &mut pool));
            assert_eq!(peer.departure_seconds[plan[0].trip as usize * 4], other);
            compare(&k, &kernel(&times));
        }
    }

    #[test]
    fn rejected_edits_leave_every_index_intact() {
        let times = [(1, 2), (3, 4), (5, 6), (7, 8)];
        let mut k = kernel(&times);
        let mut pool = TimetableBlockPool::default();
        let valid = SegmentClock {
            trip: 0,
            offset: 0,
            departure: 0,
            arrival: 2,
        };
        let fork = k.fork(None);
        assert!(!k.retime_segments(&[valid], &mut pool));
        drop(fork);
        for invalid in [
            valid,
            SegmentClock { offset: 4, ..valid },
            SegmentClock {
                offset: 1,
                departure: 1,
                arrival: 4,
                ..valid
            },
            SegmentClock {
                offset: 2,
                departure: 5,
                arrival: 10,
                ..valid
            },
        ] {
            assert!(!k.retime_segments(&[valid, invalid], &mut pool));
            compare(&k, &kernel(&times));
        }
    }
}
