use super::*;

/// Run the two independent index builds to completion. A runtime can
/// supply its own bounded executor. The default constructors run inline.
pub trait IndexExecutor {
    fn join<A: Send, B: Send>(
        &self,
        forward: impl FnOnce() -> A + Send,
        reverse: impl FnOnce() -> B + Send,
    ) -> (A, B);
}

struct Inline;
impl IndexExecutor for Inline {
    fn join<A: Send, B: Send>(
        &self,
        forward: impl FnOnce() -> A + Send,
        reverse: impl FnOnce() -> B + Send,
    ) -> (A, B) {
        (forward(), reverse())
    }
}

impl TimetableKernel {
    pub fn new(input: TimetableKernelInput) -> Result<Self> {
        Self::with_query_workspace(input, None)
    }

    /// [`Self::new`], searching with `query`, a workspace another timetable
    /// no longer needs, instead of allocating one for every activation.
    pub fn with_query_workspace(
        input: TimetableKernelInput,
        query: Option<TimetableQueryWorkspace>,
    ) -> Result<Self> {
        Self::build(input, query, false, Inline)
    }

    /// As [`Self::from_unindexed_departures_on`], on this thread.
    #[cfg(test)]
    pub(crate) fn from_unindexed_departures(
        input: TimetableKernelInput,
        query: Option<TimetableQueryWorkspace>,
    ) -> Result<Self> {
        Self::from_unindexed_departures_on(input, query, Inline)
    }

    /// Build stop departures directly from the chronological scan, with
    /// caller-managed parallelism for large forward and reverse indexes. Both
    /// departure index arrays must be empty. Supplied indexes still go
    /// through the ordinary constructor and its full validation.
    pub fn from_unindexed_departures_on(
        input: TimetableKernelInput,
        query: Option<TimetableQueryWorkspace>,
        executor: impl IndexExecutor,
    ) -> Result<Self> {
        Self::build(input, query, true, executor)
    }

    fn build(
        input: TimetableKernelInput,
        query: Option<TimetableQueryWorkspace>,
        derive_departures: bool,
        executor: impl IndexExecutor,
    ) -> Result<Self> {
        let stop_count = input.stop_count as usize;
        let run_count = input.run_count as usize;
        let trip_count = input.trip_start.len().saturating_sub(1);
        if input.stop_count > SCAN_STOP_MASK || input.run_count > SCAN_RUN_MASK {
            return Err(Error::from_reason(format!(
                "A service day can hold at most {SCAN_STOP_MASK} stops and {SCAN_RUN_MASK} vehicle runs."
            )));
        }
        if !crate::timetable_validation::kernel_input_is_valid(
            &input,
            SCAN_RUN_MASK,
            EXIT_TIME_MASK,
            derive_departures,
        ) {
            return Err(Error::from_reason(
                "Rust timetable kernel arrays are inconsistent.",
            ));
        }
        let arrival_seconds = input.arrival_seconds.as_ref();
        let can_alight = input.can_alight.as_ref();
        let can_board = input.can_board.as_ref();
        let continuity_break = input.continuity_break.as_ref();
        let departure_seconds = input.departure_seconds.as_ref();
        let from_stop = input.from_stop.as_ref();
        let segment_run = input.segment_run.as_ref();
        let segment_trip = input.segment_trip.as_ref();
        let sequence = input.sequence.as_ref();
        let to_stop = input.to_stop.as_ref();
        let transfer_duration = input.transfer_duration.as_ref();
        let transfer_offset = input.transfer_offset.as_ref();
        let transfer_to = input.transfer_to.as_ref();
        let segment_flags = segment_flags(
            can_board,
            can_alight,
            continuity_break,
            segment_run,
            from_stop,
            to_stop,
        );
        // Check runs as they begin. A run seen twice in disjoint ranges is
        // invalid even if the clock happens to be monotone across the gap.
        let mut run_start = vec![u32::MAX; run_count];
        let mut run_end = vec![0; run_count];
        for (i, &run) in segment_run.iter().enumerate() {
            let r = run as usize;
            if run_start[r] == u32::MAX {
                run_start[r] = i as u32;
            } else if run_end[r] != i as u32
                || segment_trip[i] != segment_trip[i - 1]
                || continuity_break[i] != 0
                || sequence[i] <= sequence[i - 1]
                || departure_seconds[i] < arrival_seconds[i - 1]
            {
                return Err(Error::from_reason(
                    "Rust timetable runs must be contiguous, chronological segments of one trip.",
                ));
            }
            run_end[r] = i as u32 + 1;
        }
        if run_start.contains(&u32::MAX) {
            return Err(Error::from_reason(
                "Rust timetable kernel contains an empty run.",
            ));
        }
        if (0..run_count).any(|run| {
            run_end[run]
                .saturating_sub(run_start[run])
                .saturating_sub(1)
                > EXIT_RELATIVE_SEGMENT_MASK
        }) {
            return Err(Error::from_reason(
                "Rust timetable kernel contains a run with too many segments.",
            ));
        }
        let exits = || {
            exit_index(ExitSegments {
                stop_count,
                departure_seconds,
                arrival_seconds,
                from_stop,
                to_stop,
                segment_run,
                flags: &segment_flags,
                run_start: &run_start,
            })
        };
        let scan = || forward_index(&input, &segment_flags, &run_start, derive_departures);
        let rest = || {
            let calls = Calls::new(&input);
            (exits(), calls)
        };
        let (forward, ((exit_event_offset, exit_events), calls)) = executor.join(scan, rest);
        let transfer_edges = input
            .transfer_to
            .iter()
            .zip(input.transfer_duration.iter())
            .map(|(target, duration)| TransferEdge::new(*target, *duration))
            .collect();
        let mut reverse_transfer_counts = vec![0_u32; stop_count];
        for target in input.transfer_to.iter() {
            reverse_transfer_counts[*target as usize] += 1;
        }
        let mut reverse_transfer_offset = vec![0_u32; stop_count + 1];
        for stop in 0..stop_count {
            reverse_transfer_offset[stop + 1] =
                reverse_transfer_offset[stop] + reverse_transfer_counts[stop];
        }
        let mut reverse_transfer_cursor = reverse_transfer_offset[..stop_count].to_vec();
        let mut reverse_transfer_edges = vec![TransferEdge(0); input.transfer_to.len()];
        for source in 0..stop_count {
            for edge in transfer_offset[source] as usize..transfer_offset[source + 1] as usize {
                let target = transfer_to[edge] as usize;
                let index = reverse_transfer_cursor[target] as usize;
                reverse_transfer_edges[index] =
                    TransferEdge::new(source as u32, transfer_duration[edge]);
                reverse_transfer_cursor[target] += 1;
            }
        }
        Ok(Self {
            stop_count,
            run_count,
            calls: Arc::new(calls),
            lines: Arc::default(),
            trip_start: Arc::new(input.trip_start.to_vec()),
            departure_offset: Arc::new(forward.departure_offset),
            departure_events: Arc::new(forward.departure_events),
            transfer_offset: Arc::new(input.transfer_offset.to_vec()),
            transfer_edges: Arc::new(transfer_edges),
            forbidden_same_stop: Arc::new(input.forbidden_same_stop),
            same_stop_transfer_minimum: Arc::new(
                input
                    .same_stop_transfer_minimum
                    .map_or_else(|| vec![0; stop_count], |values| values.to_vec()),
            ),
            minimum_transfer_buffer_seconds: input.minimum_transfer_buffer_seconds.unwrap_or(0),
            scan_events: Arc::new(forward.scan_events),
            scan_times: Arc::new(forward.scan_times),
            scan_time_offsets: Arc::new(forward.scan_time_offsets),
            scan_time_needs_closure: Arc::new(forward.scan_time_needs_closure),
            scan_arrivals: Arc::new(forward.scan_arrivals),
            run_start: Arc::new(run_start),
            run_end: Arc::new(run_end),
            reverse_transfer_offset: Arc::new(reverse_transfer_offset),
            reverse_transfer_edges: Arc::new(reverse_transfer_edges),
            exit_event_offset: Arc::new(exit_event_offset),
            exit_events: Arc::new(exit_events),
            query: TimetableQueryWorkspace::for_schedule(query, stop_count, run_count, trip_count),
        })
    }
}

struct ForwardIndex {
    scan_events: Vec<ScanEvent>,
    scan_times: Vec<u32>,
    scan_time_offsets: Vec<u32>,
    scan_time_needs_closure: Vec<bool>,
    scan_arrivals: Vec<ScanArrival>,
    departure_offset: Vec<u32>,
    departure_events: Vec<DepartureEvent>,
}

fn forward_index(
    input: &TimetableKernelInput,
    segment_flags: &[u8],
    run_start: &[u32],
    derive_departures: bool,
) -> ForwardIndex {
    let stop_count = input.stop_count as usize;
    let segment_count = input.departure_seconds.len();
    let departure_seconds = input.departure_seconds.as_ref();
    let arrival_seconds = input.arrival_seconds.as_ref();
    let from_stop = input.from_stop.as_ref();
    let to_stop = input.to_stop.as_ref();
    let can_board = input.can_board.as_ref();
    let segment_run = input.segment_run.as_ref();
    let DepartureRanks {
        ranks,
        times: mut scan_times,
        offsets: mut scan_time_offsets,
    } = DepartureRanks::of(departure_seconds);
    // Read the segments in their own order and put each where it belongs:
    // reading them in scan order would jump about in every array.
    let mut scan_events = vec![ScanEvent::new(0, 0, 0); segment_count];
    let mut scan_arrivals = vec![ScanArrival::new(0, 0, 0); segment_count];
    for (index, &rank) in ranks.iter().enumerate() {
        let run = segment_run[index];
        scan_events[rank as usize] = ScanEvent::new(from_stop[index], run, segment_flags[index]);
        scan_arrivals[rank as usize] = ScanArrival::new(
            to_stop[index],
            arrival_seconds[index] - departure_seconds[index],
            index as u32 - run_start[run as usize],
        );
    }
    drop(ranks);
    let mut departures =
        derive_departures.then(|| DepartureBuckets::new(stop_count, from_stop, can_board));
    let scan_time_needs_closure = scan_times
        .iter()
        .zip(scan_time_offsets.windows(2))
        .map(|(&departure, bounds)| {
            let bucket = bounds[0] as usize..bounds[1] as usize;
            let mut closure = false;
            for (event, arrival) in scan_events[bucket.clone()]
                .iter()
                .zip(&scan_arrivals[bucket])
            {
                let flags = event.flags();
                // Only zero-time arrivals and bridge exits can introduce
                // another boarding at this timestamp. This exact dependency
                // flag avoids revisiting buckets that cannot contain one.
                closure |= arrival.duration() == 0 || flags & SCAN_BRIDGE_EXIT != 0;
                if let Some(buckets) = &mut departures
                    && flags & SCAN_CAN_BOARD != 0
                {
                    buckets.push(event.source_stop() as u32, departure, event.run() as u32);
                }
            }
            closure
        })
        .collect();
    let (departure_offset, departure_events) = if let Some(buckets) = departures {
        (buckets.offsets, buckets.events)
    } else {
        let events = input
            .departure_order
            .iter()
            .map(|&segment| {
                let index = segment as usize;
                DepartureEvent::new(departure_seconds[index], segment_run[index])
            })
            .collect();
        (input.departure_offset.to_vec(), events)
    };
    scan_times.shrink_to_fit();
    scan_time_offsets.shrink_to_fit();
    ForwardIndex {
        scan_events,
        scan_times,
        scan_time_offsets,
        scan_time_needs_closure,
        scan_arrivals,
        departure_offset,
        departure_events,
    }
}

/// The place of each segment in (departure, index) order, the distinct
/// departures, and where each of those begins, with the end of the last.
struct DepartureRanks {
    ranks: Vec<u32>,
    times: Vec<u32>,
    offsets: Vec<u32>,
}
impl DepartureRanks {
    fn of(departures: &[u32]) -> Self {
        let mut ranks = vec![0; departures.len()];
        let (mut times, mut offsets) = (Vec::new(), Vec::new());
        let (first, mut cursor) = departure_cursor(departures);
        for (time, bounds) in (first..).zip(cursor.windows(2)) {
            if bounds[0] < bounds[1] {
                times.push(time);
                offsets.push(bounds[0]);
            }
        }
        for (rank, &time) in ranks.iter_mut().zip(departures) {
            let next = &mut cursor[(time - first) as usize];
            *rank = *next;
            *next += 1;
        }
        offsets.push(departures.len() as u32);
        Self {
            ranks,
            times,
            offsets,
        }
    }
}

/// Stable distribution preserves (time, segment) ties within each stop.
/// The scan also contains pass-through segments that cannot be boarded.
struct DepartureBuckets {
    offsets: Vec<u32>,
    cursor: Vec<u32>,
    events: Vec<DepartureEvent>,
}
impl DepartureBuckets {
    fn new(stops: usize, from: &[u32], board: &[u8]) -> Self {
        let mut offsets = vec![0u32; stops + 1];
        for (&stop, &allowed) in from.iter().zip(board) {
            offsets[stop as usize + 1] += u32::from(allowed);
        }
        for stop in 0..stops {
            offsets[stop + 1] += offsets[stop];
        }
        let cursor = offsets[..stops].to_vec();
        let events = vec![DepartureEvent::new(0, 0); offsets[stops] as usize];
        Self {
            offsets,
            cursor,
            events,
        }
    }
    fn push(&mut self, stop: u32, departure: u32, run: u32) {
        let next = &mut self.cursor[stop as usize];
        self.events[*next as usize] = DepartureEvent::new(departure, run);
        *next += 1;
    }
}

/// The first departure, and how many segments leave before each second from
/// it to the last one, with their number at the end. Departures are 20-bit
/// seconds, so this never holds more than a million counts.
fn departure_cursor(departures: &[u32]) -> (u32, Vec<u32>) {
    debug_assert!(departures.iter().all(|&time| time <= EXIT_TIME_MASK));
    let (first, last) = departures
        .iter()
        .fold((u32::MAX, 0), |(a, b), &time| (a.min(time), b.max(time)));
    if first > last {
        return (0, Vec::new());
    }
    let mut cursor = vec![0_u32; (last - first) as usize + 2];
    for &time in departures {
        cursor[(time - first) as usize + 1] += 1;
    }
    for i in 1..cursor.len() {
        cursor[i] += cursor[i - 1];
    }
    (first, cursor)
}

/// Segments in (departure, index) order: each goes behind those that leave
/// before it and those of its second with a lower index.
pub(super) fn departure_order(departures: &[u32]) -> Vec<u32> {
    let (first, mut cursor) = departure_cursor(departures);
    let mut order = vec![0; departures.len()];
    for (i, &time) in departures.iter().enumerate() {
        let next = &mut cursor[(time - first) as usize];
        order[*next as usize] = i as u32;
        *next += 1;
    }
    order
}

/// Scan flags of every segment, computed in one sequential pass so the
/// time-ordered scan and the exit index read one byte per segment. A same-run
/// segment that starts away from where the previous one ended is a bridge:
/// riders may leave at its departure stop.
fn segment_flags(
    can_board: &[u8],
    can_alight: &[u8],
    continuity_break: &[u8],
    segment_run: &[u32],
    from_stop: &[u32],
    to_stop: &[u32],
) -> Vec<u8> {
    (0..can_board.len())
        .map(|segment| {
            let bridge = segment > 0
                && continuity_break[segment] == 0
                && segment_run[segment - 1] == segment_run[segment]
                && to_stop[segment - 1] != from_stop[segment];
            (if can_board[segment] == 1 {
                SCAN_CAN_BOARD
            } else {
                0
            }) | (if can_alight[segment] == 1 {
                SCAN_CAN_ALIGHT
            } else {
                0
            }) | (if bridge { SCAN_BRIDGE_EXIT } else { 0 })
        })
        .collect()
}

struct ExitSegments<'a> {
    stop_count: usize,
    departure_seconds: &'a [u32],
    arrival_seconds: &'a [u32],
    from_stop: &'a [u32],
    to_stop: &'a [u32],
    segment_run: &'a [u32],
    flags: &'a [u8],
    run_start: &'a [u32],
}
impl ExitSegments<'_> {
    fn for_each_exit(&self, mut visit: impl FnMut(u32, ExitEvent)) {
        for segment in 0..self.departure_seconds.len() {
            let run = self.segment_run[segment];
            let start = self.run_start[run as usize];
            let flags = self.flags[segment];
            if flags & SCAN_CAN_ALIGHT != 0 {
                let event =
                    ExitEvent::new(self.arrival_seconds[segment], run, segment as u32, start);
                visit(self.to_stop[segment], event);
            }
            if flags & SCAN_BRIDGE_EXIT != 0 {
                let event = ExitEvent::new(
                    self.departure_seconds[segment],
                    run,
                    segment as u32 - 1,
                    start,
                );
                visit(self.from_stop[segment], event);
            }
        }
    }
}

/// An exit's (time, run, through segment) order as one integer. Runs are
/// contiguous, so the segment relative to its run start orders through
/// segments within a run without looking the start up.
pub(super) fn exit_order(event: &ExitEvent) -> u64 {
    (event.0 << 44) | ((event.0 >> 20) & u64::from(SCAN_RUN_MASK)) << 15 | (event.0 >> 49)
}

/// Exit events grouped by stop, each ordered by (time, run, through segment)
/// without duplicates. Bucketing by stop first keeps every sort local to the
/// events of one stop instead of sorting all exits of the timetable together.
fn exit_index(segments: ExitSegments<'_>) -> (Vec<u32>, Vec<ExitEvent>) {
    let stop_count = segments.stop_count;
    let mut exit_event_offset = vec![0_u32; stop_count + 1];
    segments.for_each_exit(|stop, _| exit_event_offset[stop as usize + 1] += 1);
    for stop in 0..stop_count {
        exit_event_offset[stop + 1] += exit_event_offset[stop];
    }
    let mut cursor = exit_event_offset[..stop_count].to_vec();
    let mut exit_events = vec![ExitEvent(0); exit_event_offset[stop_count] as usize];
    segments.for_each_exit(|stop, event| {
        exit_events[cursor[stop as usize] as usize] = event;
        cursor[stop as usize] += 1;
    });
    let mut written = 0;
    let mut start = 0;
    for stop in 0..stop_count {
        let end = exit_event_offset[stop + 1] as usize;
        exit_events[start..end].sort_unstable_by_key(exit_order);
        // Equal (time, run, through segment) keys pack to identical events.
        exit_event_offset[stop] = written as u32;
        for index in start..end {
            if index == start || exit_events[index].0 != exit_events[index - 1].0 {
                exit_events[written] = exit_events[index];
                written += 1;
            }
        }
        start = end;
    }
    exit_event_offset[stop_count] = written as u32;
    exit_events.truncate(written);
    exit_events.shrink_to_fit();
    (exit_event_offset, exit_events)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The previous global sort and dedup, kept as the reference ordering.
    fn reference_exit_index(segments: &ExitSegments<'_>) -> (Vec<u32>, Vec<u64>) {
        let mut records = Vec::new();
        segments.for_each_exit(|stop, event| records.push((stop, event)));
        let run_start = segments.run_start;
        records.sort_unstable_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.time().cmp(&right.1.time()))
                .then_with(|| left.1.run().cmp(&right.1.run()))
                .then_with(|| {
                    left.1
                        .through_segment(run_start)
                        .cmp(&right.1.through_segment(run_start))
                })
        });
        records.dedup_by(|left, right| left.0 == right.0 && left.1.0 == right.1.0);
        let mut offsets = vec![0_u32; segments.stop_count + 1];
        for (stop, _) in &records {
            offsets[*stop as usize + 1] += 1;
        }
        for stop in 0..segments.stop_count {
            offsets[stop + 1] += offsets[stop];
        }
        (
            offsets,
            records.into_iter().map(|(_, event)| event.0).collect(),
        )
    }

    struct Random(u64);
    impl Random {
        fn next(&mut self, bound: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % u64::from(bound)) as u32
        }
    }

    #[test]
    fn derived_index_checks_run_boundaries_and_preserves_departure_ties() {
        let input = || TimetableKernelInput {
            stop_count: 2,
            run_count: 2,
            departure_seconds: vec![5, 6, 6].into(),
            arrival_seconds: vec![6, 6, 7].into(),
            from_stop: vec![0, 1, 1].into(),
            to_stop: vec![1, 0, 0].into(),
            segment_run: vec![1, 1, 0].into(),
            segment_trip: vec![0, 0, 0].into(),
            sequence: vec![1, 2, 3].into(),
            continuity_break: vec![0, 0, 0].into(),
            can_board: vec![0, 1, 1].into(),
            can_alight: vec![1, 1, 1].into(),
            trip_start: vec![0, 3].into(),
            departure_offset: vec![].into(),
            departure_order: vec![].into(),
            transfer_offset: vec![0, 0, 0].into(),
            transfer_to: vec![].into(),
            transfer_duration: vec![].into(),
            forbidden_same_stop: vec![0, 0].into(),
            same_stop_transfer_minimum: None,
            minimum_transfer_buffer_seconds: None,
        };
        let build = |i| TimetableKernel::from_unindexed_departures(i, None);
        let kernel = build(input()).unwrap();
        assert_eq!(kernel.departure_offset.as_slice(), &[0, 0, 2]);
        assert_eq!(
            kernel
                .departure_events
                .iter()
                .map(|e| e.run())
                .collect::<Vec<_>>(),
            [1, 0]
        );
        for runs in [vec![1, 0, 1], vec![0, 0, 0]] {
            let mut bad = input();
            bad.segment_run = runs.into();
            assert!(build(bad).is_err());
        }
        let mut broken = input();
        broken.continuity_break[1] = 1;
        assert!(build(broken).is_err());
        let mut late = input();
        late.arrival_seconds[0] = 7;
        assert!(build(late).is_err());
        let mut supplied = input();
        supplied.departure_order = vec![2, 1].into();
        supplied.departure_offset = vec![0, 0, 2].into();
        // A supplied index can specify its own tie order, but still has
        // to include every boardable segment exactly once.
        assert_eq!(
            TimetableKernel::new(supplied).unwrap().departure_events[0].run(),
            0
        );
        let mut duplicate = input();
        duplicate.departure_order = vec![1, 1].into();
        duplicate.departure_offset = vec![0, 0, 2].into();
        assert!(TimetableKernel::new(duplicate).is_err());
    }

    #[test]
    fn linear_departure_order_matches_comparison_sort() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for (count, range) in [
            (0, 1),
            (7, 3),
            (1023, 100),
            (1024, 1),
            (5000, 86_400),
            (100_000, 86_400),
            (70_000, EXIT_TIME_MASK + 1),
        ] {
            let departures: Vec<u32> = (0..count).map(|_| random.next(range)).collect();
            let mut expected: Vec<u32> = (0..count as u32).collect();
            expected.sort_unstable_by_key(|&segment| (departures[segment as usize], segment));
            assert_eq!(departure_order(&departures), expected, "{count} segments");
            let found = DepartureRanks::of(&departures);
            assert_eq!(found.ranks.len(), departures.len());
            for (rank, &segment) in expected.iter().enumerate() {
                assert_eq!(found.ranks[segment as usize], rank as u32);
            }
            let sorted: Vec<u32> = expected.iter().map(|&s| departures[s as usize]).collect();
            let (mut times, mut offsets) = (vec![], vec![]);
            for run in sorted.chunk_by(|a, b| a == b) {
                times.push(run[0]);
                offsets.push(
                    offsets
                        .last()
                        .map_or(0, |_| sorted.partition_point(|&t| t < run[0]))
                        as u32,
                );
            }
            offsets.push(sorted.len() as u32);
            assert_eq!((found.times, found.offsets), (times, offsets));
        }
    }

    #[test]
    fn forward_index_lists_each_segment_in_departure_order() {
        let mut random = Random(0x1d5b);
        for (runs, range) in [(0, 1), (1, 50), (40, 200), (900, 900), (400, 80_000)] {
            let mut input = TimetableKernelInput {
                stop_count: 50,
                run_count: runs,
                departure_seconds: vec![].into(),
                arrival_seconds: vec![].into(),
                from_stop: vec![].into(),
                to_stop: vec![].into(),
                segment_run: vec![].into(),
                segment_trip: vec![].into(),
                sequence: vec![].into(),
                continuity_break: vec![].into(),
                can_board: vec![].into(),
                can_alight: vec![].into(),
                trip_start: vec![].into(),
                departure_offset: vec![].into(),
                departure_order: vec![].into(),
                transfer_offset: vec![].into(),
                transfer_to: vec![].into(),
                transfer_duration: vec![].into(),
                forbidden_same_stop: vec![].into(),
                same_stop_transfer_minimum: None,
                minimum_transfer_buffer_seconds: None,
            };
            let mut columns: [Vec<u32>; 5] = Default::default();
            let (mut board, mut flags, mut run_start) = (vec![], vec![], vec![]);
            for run in 0..runs {
                run_start.push(board.len() as u32);
                let mut time = random.next(range);
                for _ in 0..1 + random.next(9) {
                    let arrival = time + random.next(3) * random.next(40);
                    let row = [time, arrival, random.next(50), random.next(50), run];
                    for (column, value) in columns.iter_mut().zip(row) {
                        column.push(value);
                    }
                    board.push(random.next(2) as u8);
                    flags.push(
                        random.next(8) as u8 & !SCAN_CAN_BOARD
                            | (board[board.len() - 1] * SCAN_CAN_BOARD),
                    );
                    time = arrival + random.next(2) * 20;
                }
            }
            let [departures, arrivals, from, to, segment_run] = columns;
            input.departure_seconds = departures.clone().into();
            input.arrival_seconds = arrivals.clone().into();
            input.from_stop = from.clone().into();
            input.to_stop = to.clone().into();
            input.segment_run = segment_run.clone().into();
            input.can_board = board.clone().into();
            let index = forward_index(&input, &flags, &run_start, true);
            let order = departure_order(&departures);
            assert_eq!(index.scan_events.len(), order.len());
            let mut buckets = DepartureBuckets::new(50, &from, &board);
            let mut closure = vec![false; index.scan_times.len()];
            for (at, &segment) in order.iter().enumerate() {
                let i = segment as usize;
                let (event, arrival) = (index.scan_events[at], index.scan_arrivals[at]);
                assert_eq!(
                    (
                        event.source_stop() as u32,
                        event.run() as u32,
                        event.flags()
                    ),
                    (from[i], segment_run[i], flags[i])
                );
                assert_eq!(
                    (arrival.to() as u32, arrival.duration(), arrival.place()),
                    (
                        to[i],
                        arrivals[i] - departures[i],
                        segment - run_start[segment_run[i] as usize]
                    )
                );
                let time = index
                    .scan_time_offsets
                    .partition_point(|&o| o as usize <= at)
                    - 1;
                assert_eq!(index.scan_times[time], departures[i]);
                closure[time] |= arrivals[i] == departures[i] || flags[i] & SCAN_BRIDGE_EXIT != 0;
                if board[i] != 0 {
                    buckets.push(from[i], departures[i], segment_run[i]);
                }
            }
            assert_eq!(index.scan_time_needs_closure, closure);
            assert_eq!(index.departure_offset, buckets.offsets);
            assert!(
                index
                    .departure_events
                    .iter()
                    .map(|e| (e.departure(), e.run()))
                    .eq(buckets.events.iter().map(|e| (e.departure(), e.run())))
            );
        }
    }

    #[test]
    fn derived_events_match_supplied_index_with_ties_and_pass_throughs() {
        let mut random = Random(0x5aa5);
        for n in [0, 1, 30, 4096] {
            let times: Vec<_> = (0..n).map(|_| random.next(10)).collect();
            let from: Vec<_> = (0..n).map(|_| random.next(7)).collect();
            let board: Vec<_> = (0..n).map(|_| random.next(2) as u8).collect();
            let runs: Vec<_> = (0..n).rev().collect();
            let mut buckets = DepartureBuckets::new(9, &from, &board);
            for segment in departure_order(&times) {
                let i = segment as usize;
                if board[i] != 0 {
                    buckets.push(from[i], times[i], runs[i]);
                }
            }
            let DepartureBuckets {
                offsets, events, ..
            } = buckets;
            let (expected, order) =
                super::super::preparation::departure_index(9, &from, &times, &board).unwrap();
            assert_eq!(offsets, expected);
            assert_eq!(events.len(), order.len());
            for (event, index) in events.iter().zip(order) {
                assert_eq!(
                    (event.departure(), event.run() as u32),
                    (times[index as usize], runs[index as usize])
                );
            }
        }
    }

    #[test]
    fn bucketed_exit_index_matches_global_sort() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        for case in 0..200 {
            let stop_count = 1 + random.next(12) as usize;
            let (mut departures, mut arrivals, mut from, mut to) = (vec![], vec![], vec![], vec![]);
            let (mut runs, mut breaks, mut alight, mut run_start) =
                (vec![], vec![], vec![], vec![]);
            for run in 0..1 + random.next(40) {
                run_start.push(departures.len() as u32);
                let mut time = random.next(2_000);
                let mut stop = random.next(stop_count as u32);
                for _ in 0..1 + random.next(6) {
                    // Occasional bridges and duplicate-time exits at loops.
                    if random.next(5) == 0 {
                        stop = random.next(stop_count as u32);
                    }
                    let next = random.next(stop_count as u32);
                    departures.push(time);
                    time += random.next(3);
                    arrivals.push(time);
                    from.push(stop);
                    to.push(next);
                    runs.push(run);
                    breaks.push(0);
                    alight.push(u8::from(random.next(4) != 0));
                    stop = next;
                }
            }
            let board = vec![1; departures.len()];
            let flags = segment_flags(&board, &alight, &breaks, &runs, &from, &to);
            let segments = ExitSegments {
                stop_count,
                departure_seconds: &departures,
                arrival_seconds: &arrivals,
                from_stop: &from,
                to_stop: &to,
                segment_run: &runs,
                flags: &flags,
                run_start: &run_start,
            };
            let expected = reference_exit_index(&segments);
            let (offsets, events) = exit_index(segments);
            assert_eq!(offsets, expected.0, "case {case}");
            assert_eq!(
                events.iter().map(|e| e.0).collect::<Vec<_>>(),
                expected.1,
                "case {case}"
            );
        }
    }
}
