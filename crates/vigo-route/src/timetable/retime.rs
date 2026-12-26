//! Change clocks in a uniquely owned timetable. All fallible checks run
//! before the first write. Structural changes require a new timetable.
use super::*;

#[derive(Clone, Copy)]
pub struct SegmentClock {
    pub trip: u32,
    pub offset: u32,
    pub departure: u32,
    pub arrival: u32,
}

/// One segment and the entry of the scan it moves.
struct Move {
    segment: u32,
    run: u32,
    from: u32,
    to: u32,
    old: [u32; 2],
    new: [u32; 2],
    event: ScanEvent,
    arrival: ScanArrival,
}
impl Move {
    /// The seconds between which the scan changes, both included.
    fn reach(&self) -> (u32, u32) {
        let (a, b) = (self.old[0], self.new[0]);
        (a.min(b), a.max(b))
    }
}

/// Takes the entries with the keys `gone` out of a sorted row, and puts as
/// many `new` ones where they belong. Both are in order. Entries before the
/// first change and behind the last one stay where they are.
fn exchange<T: Copy, K: Ord + Copy>(
    row: &mut [T],
    gone: impl Iterator<Item = K> + Clone,
    new: &[T],
    key: impl Fn(&T) -> K,
) {
    let (Some(first), Some(last)) = (gone.clone().min(), gone.clone().max()) else {
        return;
    };
    let from = row.partition_point(|e| key(e) < first.min(key(&new[0])));
    let to = row.partition_point(|e| key(e) <= last.max(key(&new[new.len() - 1])));
    let (mut gone, mut new) = (gone.peekable(), new.iter().peekable());
    let old = row[from..to].to_vec();
    let mut row = row[from..to].iter_mut();
    let mut put = |entry| *row.next().unwrap() = entry;
    for entry in old {
        let place = key(&entry);
        if gone.next_if_eq(&place).is_some() {
            continue;
        }
        while let Some(&entry) = new.next_if(|e| key(e) < place) {
            put(entry);
        }
        put(entry);
    }
    new.for_each(|&entry| put(entry));
}

impl TimetableKernel {
    /// Change when segments leave and arrive, but not their run, stops or
    /// permissions. Only the entries between an old clock and its new one
    /// move, however many clocks change. False leaves the old timetable
    /// completely intact.
    pub fn retime_segments(&mut self, changes: &[SegmentClock]) -> bool {
        let mut plan = Vec::with_capacity(changes.len());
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
            if segment.departure == c.departure && segment.arrival == c.arrival {
                continue;
            }
            plan.push((i, *c));
        }
        if plan.is_empty() {
            return true;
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
        let moves: Vec<_> = plan.iter().map(|&(i, c)| self.moved(i, c)).collect();
        let calls = Arc::get_mut(&mut self.calls).unwrap();
        if !calls.reserve_clocks(&clocks) {
            return false;
        }
        for (i, departure, arrival) in clocks {
            calls.set_clock(i, departure, arrival);
        }
        self.retime_scan(&moves);
        self.retime_exits(&moves);
        self.retime_departures(&moves);
        self.lines = Arc::new(self.lines.renewed());
        self.query
            .rebind(self.stop_count, self.run_count, self.trip_start.len() - 1);
        true
    }

    fn moved(&self, i: usize, c: SegmentClock) -> Move {
        let segment = self.calls.at(i);
        let run = self.calls.run(i);
        // Within a second the segment ID is the stable tie breaker.
        let bucket = self.scan_times.partition_point(|&t| t < segment.departure);
        let [mut low, mut high] = [bucket, bucket + 1].map(|b| self.scan_time_offsets[b] as usize);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.scanned_segment(self.scan_events[middle], self.scan_arrivals[middle]) < i as u32
            {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Move {
            segment: i as u32,
            run,
            from: segment.from,
            to: segment.to,
            old: [segment.departure, segment.arrival],
            new: [c.departure, c.arrival],
            event: self.scan_events[low],
            arrival: ScanArrival::new(
                segment.to,
                c.arrival - c.departure,
                self.scan_arrivals[low].place(),
            ),
        }
    }

    #[inline(always)]
    fn scanned_segment(&self, event: ScanEvent, arrival: ScanArrival) -> u32 {
        self.run_start[event.run()] + arrival.place()
    }

    fn retime_scan(&mut self, moves: &[Move]) {
        let by = |key: fn(&Move) -> (u32, u32)| {
            let mut order: Vec<&Move> = moves.iter().collect();
            order.sort_unstable_by_key(|m| key(m));
            order
        };
        let mut gone = by(|m| (m.old[0], m.segment)).into_iter().peekable();
        let mut new = by(|m| (m.new[0], m.segment)).into_iter().peekable();
        let mut reaches: Vec<_> = moves.iter().map(Move::reach).collect();
        reaches.sort_unstable();
        // What leaves a stretch of the day comes back in the same one, so
        // everything between two stretches stays in place.
        reaches.dedup_by(|next, last| {
            let one = next.0 <= last.1;
            if one {
                last.1 = last.1.max(next.1);
            }
            one
        });
        let mut events = std::mem::take(Arc::get_mut(&mut self.scan_events).unwrap());
        let mut arrivals = std::mem::take(Arc::get_mut(&mut self.scan_arrivals).unwrap());
        let (old_times, old_offsets) = (&*self.scan_times, &*self.scan_time_offsets);
        let old_closure = &*self.scan_time_needs_closure;
        let room = old_times.len() + moves.len();
        let mut times = Vec::with_capacity(room);
        let mut offsets = Vec::with_capacity(room + 1);
        let mut closure = Vec::with_capacity(room);
        let mut bucket = 0;
        for (first, last) in reaches {
            let from = old_times.partition_point(|&t| t < first);
            let to = old_times.partition_point(|&t| t <= last);
            times.extend_from_slice(&old_times[bucket..from]);
            offsets.extend_from_slice(&old_offsets[bucket..from]);
            closure.extend_from_slice(&old_closure[bucket..from]);
            let start = old_offsets[from] as usize;
            let stretch = start..old_offsets[to] as usize;
            let old_events = events[stretch.clone()].to_vec();
            let old_arrivals = arrivals[stretch].to_vec();
            let mut at = start;
            bucket = from;
            loop {
                let next = new.peek().map(|m| m.new[0]).filter(|&t| t <= last);
                let scanned = (bucket < to).then(|| old_times[bucket]);
                let Some(time) = scanned.into_iter().chain(next).min() else {
                    break;
                };
                let begin = at;
                let mut old = 0..0;
                let mut needs = false;
                if scanned == Some(time) {
                    let bounds = &old_offsets[bucket..bucket + 2];
                    old = bounds[0] as usize - start..bounds[1] as usize - start;
                    needs = old_closure[bucket];
                    bucket += 1;
                }
                if next == Some(time) || gone.peek().is_some_and(|m| m.old[0] == time) {
                    for (&event, &arrival) in old_events[old.clone()].iter().zip(&old_arrivals[old])
                    {
                        let segment = self.scanned_segment(event, arrival);
                        if gone.next_if(|m| m.segment == segment).is_some() {
                            continue;
                        }
                        while let Some(m) = new.next_if(|m| m.new[0] == time && m.segment < segment)
                        {
                            (events[at], arrivals[at]) = (m.event, m.arrival);
                            at += 1;
                        }
                        (events[at], arrivals[at]) = (event, arrival);
                        at += 1;
                    }
                    while let Some(m) = new.next_if(|m| m.new[0] == time) {
                        (events[at], arrivals[at]) = (m.event, m.arrival);
                        at += 1;
                    }
                    needs = events[begin..at].iter().zip(&arrivals[begin..at]).any(
                        |(event, arrival)| {
                            arrival.duration() == 0 || event.flags() & SCAN_BRIDGE_EXIT != 0
                        },
                    );
                } else {
                    at += old.len();
                    events[begin..at].copy_from_slice(&old_events[old.clone()]);
                    arrivals[begin..at].copy_from_slice(&old_arrivals[old]);
                }
                if at > begin {
                    times.push(time);
                    offsets.push(begin as u32);
                    closure.push(needs);
                }
            }
            debug_assert_eq!(at, start + old_events.len());
        }
        times.extend_from_slice(&old_times[bucket..]);
        offsets.extend_from_slice(&old_offsets[bucket..]);
        closure.extend_from_slice(&old_closure[bucket..]);
        *Arc::get_mut(&mut self.scan_events).unwrap() = events;
        *Arc::get_mut(&mut self.scan_arrivals).unwrap() = arrivals;
        *Arc::get_mut(&mut self.scan_times).unwrap() = times;
        *Arc::get_mut(&mut self.scan_time_offsets).unwrap() = offsets;
        *Arc::get_mut(&mut self.scan_time_needs_closure).unwrap() = closure;
    }

    fn retime_exits(&mut self, moves: &[Move]) {
        let mut exits = Vec::with_capacity(moves.len());
        for m in moves {
            let first = self.run_start[m.run as usize];
            let mut exit = |stop: u32, through: u32, [before, after]: [u32; 2]| {
                if before != after {
                    let event = |time| ExitEvent::new(time, m.run, through, first);
                    exits.push((stop, construction::exit_order(&event(before)), event(after)));
                }
            };
            if m.event.flags() & SCAN_CAN_ALIGHT != 0 {
                exit(m.to, m.segment, [m.old[1], m.new[1]]);
            }
            if m.event.flags() & SCAN_BRIDGE_EXIT != 0 {
                exit(m.from, m.segment - 1, [m.old[0], m.new[0]]);
            }
        }
        exits.sort_unstable_by_key(|&(stop, before, _)| (stop, before));
        let rows = Arc::get_mut(&mut self.exit_events).unwrap();
        for group in exits.chunk_by(|a, b| a.0 == b.0) {
            let stop = group[0].0 as usize;
            let mut new: Vec<_> = group.iter().map(|&(_, _, event)| event).collect();
            new.sort_unstable_by_key(construction::exit_order);
            exchange(
                &mut rows[self.exit_event_offset[stop] as usize
                    ..self.exit_event_offset[stop + 1] as usize],
                group.iter().map(|&(_, before, _)| before),
                &new,
                construction::exit_order,
            );
        }
    }

    fn retime_departures(&mut self, moves: &[Move]) {
        let run_start = &*self.run_start;
        let mut boards: Vec<_> = moves
            .iter()
            .filter(|m| m.old[0] != m.new[0] && m.event.flags() & SCAN_CAN_BOARD != 0)
            .map(|m| {
                let first = run_start[m.run as usize];
                (
                    m.from,
                    (m.old[0], first),
                    DepartureEvent::new(m.new[0], m.run),
                )
            })
            .collect();
        boards.sort_unstable_by_key(|&(stop, before, _)| (stop, before));
        let key = |e: &DepartureEvent| (e.departure(), run_start[e.run()]);
        let rows = Arc::get_mut(&mut self.departure_events).unwrap();
        for group in boards.chunk_by(|a, b| a.0 == b.0) {
            let stop = group[0].0 as usize;
            let mut new: Vec<_> = group.iter().map(|&(_, _, event)| event).collect();
            new.sort_unstable_by_key(key);
            exchange(
                &mut rows[self.departure_offset[stop] as usize
                    ..self.departure_offset[stop + 1] as usize],
                group.iter().map(|&(_, before, _)| before),
                &new,
                key,
            );
        }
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

    /// A whole feed's changes at once, and one second on for everybody.
    #[test]
    fn any_number_of_edits_matches_a_rebuild() {
        let mut state = 9;
        let mut random = |below| super::super::lines::tests::random(&mut state, below);
        let mut times: Vec<_> = (0..4000)
            .map(|i| (i % 4 * 500 + i / 4, i % 4 * 500 + i / 4 + 300))
            .collect();
        let mut k = kernel(&times);
        for changed in [1, 5, 300, 1000, 1000, 40, 1000] {
            let shift = random(3);
            let mut plan = Vec::new();
            for trip in 0..changed {
                let trip = if changed == 1000 {
                    trip
                } else {
                    trip * 3 % 1000
                };
                let late = shift * random(400);
                for offset in 0..4 {
                    let clock = &mut times[(trip * 4 + offset) as usize];
                    *clock = (clock.0 + late + 1, clock.1 + late + 1);
                    plan.push(SegmentClock {
                        trip,
                        offset,
                        departure: clock.0,
                        arrival: clock.1,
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
