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
    pub fn retime_segments(&mut self, changes: &[SegmentClock]) -> bool {
        if changes.len() > 256 {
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
            let segment = self.calls.at(i);
            let old = segment.departure;
            if old == c.departure && segment.arrival == c.arrival {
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
            let run = self.calls.run(i) as usize;
            if i > self.run_start[run] as usize {
                let prev = if k > 0 && plan[k - 1].0 == i - 1 {
                    plan[k - 1].1.arrival
                } else {
                    self.calls.at(i - 1).arrival
                };
                if prev > c.departure {
                    return false;
                }
            }
            if i + 1 < self.run_end[run] as usize
                && plan.get(k + 1).is_none_or(|p| p.0 != i + 1)
                && c.arrival > self.calls.departure(i + 1)
            {
                return false;
            }
        }
        // A fork running a scenario must continue seeing the old arrays.
        macro_rules! unique { ($($field:ident),+) => {
            if $(Arc::get_mut(&mut self.$field).is_none())||+ {return false;}
        }}
        unique!(
            calls,
            scan_times,
            scan_time_offsets,
            scan_time_needs_closure,
            scan_events,
            scan_arrivals,
            exit_events,
            departure_events
        );
        let clocks: Vec<_> = plan
            .iter()
            .map(|(i, c)| (*i, c.departure, c.arrival))
            .collect();
        if !Arc::get_mut(&mut self.calls)
            .unwrap()
            .reserve_clocks(&clocks)
        {
            return false;
        }
        for (i, c) in plan {
            self.retime_one(i, c);
        }
        self.lines = lines::Lines::new(&self.calls, self.stop_count).map(Arc::new);
        self.query
            .rebind(self.stop_count, self.run_count, self.trip_start.len() - 1);
        true
    }

    fn retime_one(&mut self, i: usize, c: SegmentClock) {
        let segment = self.calls.at(i);
        let old = segment.departure;
        let run = self.calls.run(i);
        let from = segment.from as usize;
        let to = segment.to as usize;
        let lo = self
            .scan_times
            .partition_point(|&t| t < old.min(c.departure));
        let hi = self
            .scan_times
            .partition_point(|&t| t <= old.max(c.departure));
        let start = self.scan_time_offsets[lo] as usize;
        let end = self.scan_time_offsets[hi] as usize;
        let mut times = Vec::with_capacity(end - start);
        for bucket in lo..hi {
            let size = self.scan_time_offsets[bucket + 1] - self.scan_time_offsets[bucket];
            times.extend(std::iter::repeat_n(self.scan_times[bucket], size as usize));
        }
        let events = Arc::get_mut(&mut self.scan_events).unwrap();
        let arrivals = Arc::get_mut(&mut self.scan_arrivals).unwrap();
        // Within a second the segment ID is the stable tie breaker.
        let position = |time: u32| {
            let first = times.partition_point(|&t| t < time);
            let after = times.partition_point(|&t| t <= time);
            let (mut low, mut high) = (start + first, start + after);
            while low < high {
                let middle = low + (high - low) / 2;
                let place = arrivals[middle].place();
                if self.run_start[events[middle].run()] + place < i as u32 {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            low
        };
        let at = position(old);
        let moved = position(c.departure);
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
            replace_exit(to, i as u32, segment.arrival, c.arrival);
        }
        if flags & SCAN_BRIDGE_EXIT != 0 {
            replace_exit(from, i as u32 - 1, old, c.departure);
        }
        if old != c.departure && flags & SCAN_CAN_BOARD != 0 {
            let deps = Arc::get_mut(&mut self.departure_events).unwrap();
            let slice = &mut deps
                [self.departure_offset[from] as usize..self.departure_offset[from + 1] as usize];
            let key = |e: &DepartureEvent| (e.departure(), self.run_start[e.run()]);
            let index = slice
                .iter()
                .position(|e| key(e) == (old, run_base))
                .unwrap();
            slice[index] = DepartureEvent::new(c.departure, run);
            slice.sort_unstable_by_key(key);
        }
        arrivals[at] = ScanArrival::new(segment.to, c.arrival - c.departure, arrivals[at].place());
        times[at - start] = c.departure;
        macro_rules! relocate { ($($column:expr, $base:expr);+) => {
            if moved > at { $($column[at - $base..moved - $base].rotate_left(1);)+ }
            else if moved < at { $($column[moved - $base..=at - $base].rotate_right(1);)+ }
        }}
        relocate!(times, start; events, 0; arrivals, 0);
        Arc::get_mut(&mut self.calls)
            .unwrap()
            .set_clock(i, c.departure, c.arrival);
        // Outside this time interval the segment positions and offsets are
        // unchanged. Recompute closure even for arrival-only corrections.
        let mut buckets = Vec::new();
        for j in start..end {
            let time = times[j - start];
            let close = arrivals[j].duration() == 0 || events[j].flags() & SCAN_BRIDGE_EXIT != 0;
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
        assert_eq!(a.scan_times, b.scan_times);
        assert_eq!(a.scan_time_offsets, b.scan_time_offsets);
        assert_eq!(a.scan_time_needs_closure, b.scan_time_needs_closure);
        assert_eq!(a.departure_offset, b.departure_offset);
        assert_eq!(a.exit_event_offset, b.exit_event_offset);
        for i in 0..a.calls.len() {
            let (x, y) = (a.calls.at(i), b.calls.at(i));
            assert_eq!((x.departure, x.arrival), (y.departure, y.arrival));
            assert_eq!(a.scan_events[i].0.get(), b.scan_events[i].0.get());
            assert_eq!(a.scan_arrivals[i].0, b.scan_arrivals[i].0);
        }
        for (x, y) in a.exit_events.iter().zip(b.exit_events.iter()) {
            assert_eq!(x.0, y.0);
        }
        for (x, y) in a.departure_events.iter().zip(b.departure_events.iter()) {
            assert_eq!(x.0.get(), y.0.get());
        }
    }

    #[test]
    fn edits_match_rebuilds_with_bridges_and_ties() {
        let mut times = (0..1024)
            .map(|i| (i % 4 * 10, i % 4 * 10 + 4))
            .collect::<Vec<_>>();
        let mut k = kernel(&times);
        for step in 0..120 {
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
            assert!(k.retime_segments(&plan));
            compare(&k, &kernel(&times));
        }
    }

    #[test]
    fn rejected_edits_leave_every_index_intact() {
        let times = [(1, 2), (3, 4), (5, 6), (7, 8)];
        let mut k = kernel(&times);
        let valid = SegmentClock {
            trip: 0,
            offset: 0,
            departure: 0,
            arrival: 2,
        };
        let fork = k.fork(None);
        assert!(!k.retime_segments(&[valid]));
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
            assert!(!k.retime_segments(&[valid, invalid]));
            compare(&k, &kernel(&times));
        }
    }
}
