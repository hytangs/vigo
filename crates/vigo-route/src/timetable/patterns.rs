//! An arrival bound and its exact time corridor for limited-boarding points.
//! Group only trips with identical legal calls and no overtaking. Once aboard,
//! a later trip in such a group cannot arrive sooner at any downstream exit.
//! This dominance is only for the time bound. The final journey search still
//! considers all feasible trips, including later trips with less walking.
use super::*;

const NEVER: u32 = u32::MAX;

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
struct Call {
    board: u32,
    exit: u32,
    bridge: u32,
}

// Each entry points at the first retained segment of one run. The
// following segments have the same positions as the calls in this pattern.
struct Pattern {
    calls: Vec<Call>,
    starts: Vec<u32>,
}

// A worker keeps at most one partial or complete window. A single miss
// cannot displace it. Rebinding or retiming clears the whole cache.
#[derive(Default)]
pub(super) struct Cache {
    pending: Option<(u32, u32)>,
    state: State,
}

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Building(Box<Builder>),
    Ready(Arc<Index>),
    Disabled,
}

// The first slice is deliberately small for coincident departures. Grow
// only on repeated use. Work is counted in scan events and calls, not time.
// A complete run or posting list can carry a slice past its target.
const FIRST_SLICE: usize = 1024;
const MAX_SLICE: usize = 16_384;
const MAX_INDEX_BYTES: usize = 32 * 1024 * 1024;

impl Cache {
    /// Query forks search the same immutable timetable. Share a complete
    /// index, but never a partial build or a pending interval.
    pub(super) fn fork(&self) -> Self {
        Self {
            pending: None,
            state: match &self.state {
                State::Ready(index) => State::Ready(Arc::clone(index)),
                State::Disabled => State::Disabled,
                State::Empty | State::Building(_) => State::Empty,
            },
        }
    }

    pub(super) fn byte_length(&self) -> usize {
        match &self.state {
            State::Building(b) => b.byte_length(),
            State::Ready(index) => index.byte_length(),
            _ => 0,
        }
    }

    fn advance(&mut self, k: &TimetableKernel, bounds: (u32, u32), limit: usize) {
        let (lower, upper) = bounds;
        if self.pending.replace(bounds) != Some(bounds) || matches!(self.state, State::Disabled) {
            return;
        }
        if !matches!(&self.state, State::Building(b) if b.index.lower == lower && b.index.upper == upper)
        {
            let a = k.scan_times.partition_point(|&t| t < lower);
            let b = k.scan_times.partition_point(|&t| t <= upper);
            let cursor = k.scan_time_offsets[a] as usize;
            let end = k.scan_time_offsets[b] as usize;
            if end - cursor < k.stop_count.max(8192) {
                return;
            }
            if k.stop_count > limit / (2 * size_of::<Vec<u32>>()) {
                self.state = State::Disabled;
                return;
            }
            self.state = State::Building(Box::new(Builder {
                cursor,
                end,
                slice: FIRST_SLICE,
                index: Index {
                    lower,
                    upper,
                    ..Index::default()
                },
                ..Builder::default()
            }));
        }
        let State::Building(mut b) = std::mem::take(&mut self.state) else {
            unreachable!()
        };
        let done = b.step(k, b.slice, limit);
        b.slice = (b.slice * 4).min(MAX_SLICE);
        self.state = if b.byte_length() > limit {
            State::Disabled
        } else if done {
            self.pending = None;
            State::Ready(Arc::new(b.index))
        } else {
            State::Building(b)
        };
    }
}

#[derive(Default)]
struct Index {
    lower: u32,
    upper: u32,
    lines: Vec<Pattern>,
    boards: Vec<Vec<(u32, u32, u32, u32)>>,
    exits: Vec<Vec<(u32, u32)>>,
    // Capacities of the inner vectors, maintained as they grow.
    inner_bytes: usize,
}

#[derive(Default)]
struct Builder {
    index: Index,
    cursor: usize,
    end: usize,
    slice: usize,
    posted: usize,
    shape: Vec<Call>,
    // Hashes only select candidates. Always compare all calls before reuse.
    heads: HashMap<u64, usize>,
    previous: Vec<usize>,
}

pub(super) struct Bound {
    pub arrival: f64,
    pub boardings: u32,
    pub scans: u32,
    pub corridor: Option<ExactDeadlineCorridor>,
}

// Column views may be backed by immutable blocks instead of a single slice.
fn first_matching(mut start: usize, mut end: usize, predicate: impl Fn(usize) -> bool) -> usize {
    while start < end {
        let mid = start + (end - start) / 2;
        if predicate(mid) {
            end = mid;
        } else {
            start = mid + 1;
        }
    }
    start
}

impl Builder {
    fn byte_length(&self) -> usize {
        size_of::<Self>()
            + self.index.byte_length()
            + column_bytes(&self.shape)
            + column_bytes(&self.previous)
            + self.heads.capacity() * (size_of::<(u64, usize)>() + 1)
    }

    fn step(&mut self, k: &TimetableKernel, mut budget: usize, limit: usize) -> bool {
        use std::hash::BuildHasher;
        let calls = &*k.calls;
        let dep = |i: usize| calls.departure(i);
        let arr = |i: usize| calls.at(i).arrival;

        let lower = self.index.lower;
        let upper = self.index.upper;
        // Visit each run at its first departure in the window. The existing
        // ordered scan already sorts these starts, including clipped runs.
        while self.cursor < self.end {
            if budget == 0 || self.byte_length() > limit {
                return false;
            }
            let run = k.scan_events[self.cursor].run();
            let start = (k.run_start[run] + k.scan_arrivals[self.cursor].place()) as usize;
            self.cursor += 1;
            budget -= 1;
            if (start > k.run_start[run] as usize && dep(start - 1) >= lower) || arr(start) > upper
            {
                continue;
            }
            let mut end = k.run_end[run] as usize;
            if arr(end - 1) > upper {
                end = first_matching(start, end, |i| arr(i) > upper);
            }
            let len = end - start;
            budget = budget.saturating_sub(len);
            let shape = &mut self.shape;
            shape.clear();
            let after = (end + 1).min(k.run_end[run] as usize);
            let mut ride = calls.segments(start..after).peekable();
            while let Some((i, segment)) = ride.next() {
                if i == end {
                    break;
                }
                let next = ride.peek().map(|s| s.1);
                let bridge = next.filter(|next| !next.gap && segment.to != next.from);
                shape.push(Call {
                    board: if segment.can_board {
                        segment.from
                    } else {
                        NEVER
                    },
                    exit: if segment.can_alight {
                        segment.to
                    } else {
                        NEVER
                    },
                    bridge: bridge.map_or(NEVER, |next| next.from),
                });
            }
            let lines = &mut self.index.lines;
            let key = self.heads.hasher().hash_one(&*shape);
            let head = self.heads.entry(key).or_insert(usize::MAX);
            let mut id = *head;
            while id != usize::MAX {
                let line = &lines[id];
                let last = *line.starts.last().unwrap() as usize;
                // An exit on a bridge may use a departure past the window.
                if line.calls == *shape
                    && (shape[len - 1].bridge == NEVER || dep(last + len) <= dep(end))
                    && (0..len)
                        .all(|i| dep(last + i) <= dep(start + i) && arr(last + i) <= arr(start + i))
                {
                    break;
                }
                // More splits are safe. Never spend a whole query walking
                // a long chain of mutually overtaking runs.
                budget = budget.saturating_sub(len);
                if budget == 0 {
                    id = usize::MAX;
                    break;
                }
                id = self.previous[id];
            }
            if id == usize::MAX {
                id = lines.len();
                self.previous.push(*head);
                *head = id;
                let calls = shape.clone();
                self.index.inner_bytes += column_bytes(&calls);
                lines.push(Pattern {
                    calls,
                    starts: Vec::new(),
                });
            }
            let starts = &mut lines[id].starts;
            let before = column_bytes(starts);
            starts.push(start as u32);
            self.index.inner_bytes += column_bytes(starts) - before;
        }

        // Only publish complete stop postings. No partial bound can be used
        // to prune a journey while either pass is still in progress.
        if self.index.boards.is_empty() {
            self.heads = HashMap::new();
            self.previous = Vec::new();
            self.shape = Vec::new();
            self.index.boards = vec![Vec::new(); k.stop_count];
            self.index.exits = vec![Vec::new(); k.stop_count];
        }
        let index = &mut self.index;
        while self.posted < index.lines.len() {
            if budget == 0 || index.byte_length() > limit {
                return false;
            }
            let l = self.posted;
            let line = &index.lines[l];
            budget = budget.saturating_sub(line.calls.len());
            self.posted += 1;
            for (pos, c) in line.calls.iter().enumerate() {
                let key = (l as u32, pos as u32);
                if c.board != NEVER {
                    let list = &mut index.boards[c.board as usize];
                    let before = column_bytes(list);
                    list.push((
                        key.0,
                        key.1,
                        dep(line.starts[0] as usize + pos),
                        dep(*line.starts.last().unwrap() as usize + pos),
                    ));
                    index.inner_bytes += column_bytes(list) - before;
                }
                for stop in [c.exit, c.bridge] {
                    if stop != NEVER {
                        let list = &mut index.exits[stop as usize];
                        let before = column_bytes(list);
                        list.push(key);
                        index.inner_bytes += column_bytes(list) - before;
                    }
                }
            }
        }
        true
    }
}

impl Index {
    fn byte_length(&self) -> usize {
        self.inner_bytes
            + column_bytes(&self.lines)
            + column_bytes(&self.boards)
            + column_bytes(&self.exits)
    }

    fn bound(&self, k: &TimetableKernel, q: &TimetableQueryInput, cap: usize, slack: f64) -> Bound {
        let n = k.stop_count;
        let horizon = q.horizon.min(f64::from(EXIT_TIME_MASK)) as u32;
        let mut search = Search::new(self, k, q);
        let mut active = Vec::new();
        let mut initial = vec![NEVER; n];
        for (&stop, &walk) in q.origin_stops.iter().zip(&q.origin_walk_seconds) {
            let t = (q.departure + walk).ceil() as u32;
            improve(&mut initial, &mut active, stop as usize, t);
        }
        let mut ready = vec![initial];
        let mut arrivals = Vec::with_capacity(cap);
        let mut best = f64::INFINITY;
        let mut rides = 0;
        for round in 0..cap {
            if active.is_empty() {
                break;
            }
            let last = round + 1 == cap;
            let cutoff = horizon.min((best + slack) as u32);
            let prev = &ready[round];
            search.mark(&mut active, prev, cutoff, last);
            let reach = search.scan(prev, cutoff, last);
            for (&stop, &walk) in q.destination_stops.iter().zip(&q.destination_walk_seconds) {
                let time = reach[stop as usize];
                if time != NEVER && f64::from(time) + walk < best {
                    best = f64::from(time) + walk;
                    rides = round + 1;
                }
            }
            if !last {
                let cutoff = horizon.min((best + slack) as u32);
                // A run already boarded from the origin can be boarded
                // again with less walking after a transfer. Its arrival
                // cannot improve, but the alternative still needs a label.
                let restrict_last = slack == 0. && round + 2 == cap;
                ready.push(search.transfer(&reach, &mut active, cutoff, restrict_last));
            }
            arrivals.push(reach);
        }
        Bound {
            arrival: best,
            boardings: rides as u32,
            scans: search.scans.min(u64::from(u32::MAX)) as u32,
            corridor: (rides > 0).then(|| {
                if slack > 0. {
                    // A slower, lower-walking prefix may be useful even if
                    // an earlier round reached this stop first. Only prune
                    // against the minimum across all eligible round counts.
                    cumulative(&mut arrivals[..rides]);
                    cumulative(&mut ready[1..rides]);
                }
                backward(k, q, best, slack, rides, &ready, &arrivals)
            }),
        }
    }
}

// Forward labels are improvements over all earlier rounds. If a stop
// was already reached as early with fewer rides, that prefix can replace
// this one in any feasible continuation. Access is not itself a ride.
struct Search<'a> {
    index: &'a Index,
    kernel: &'a TimetableKernel,
    departure: u32,
    ends: Vec<u32>,
    final_lines: Vec<u32>,
    first: Vec<u32>,
    used: Vec<u32>,
    seen_reach: Vec<u32>,
    seen_ready: Vec<u32>,
    changed: Vec<usize>,
    scans: u64,
}

impl<'a> Search<'a> {
    fn new(index: &'a Index, kernel: &'a TimetableKernel, q: &TimetableQueryInput) -> Self {
        let count = index.lines.len();
        let mut ends = vec![0u32; count];
        let mut final_lines = Vec::new();
        for &target in &q.destination_stops {
            for &(id, pos) in &index.exits[target as usize] {
                if ends[id as usize] == 0 {
                    final_lines.push(id);
                }
                ends[id as usize] = ends[id as usize].max(pos + 1);
            }
        }
        Self {
            index,
            kernel,
            departure: q.departure as u32,
            ends,
            final_lines,
            first: vec![NEVER; count],
            used: vec![NEVER; count],
            seen_reach: vec![NEVER; kernel.stop_count],
            seen_ready: vec![NEVER; kernel.stop_count],
            changed: Vec::new(),
            scans: 0,
        }
    }

    // Mark only the first reachable position of each candidate pattern.
    #[inline]
    fn mark(&mut self, active: &mut Vec<usize>, prev: &[u32], cutoff: u32, last: bool) {
        let dep = |i: usize| self.kernel.calls.departure(i);
        if last {
            for &id in &self.final_lines {
                let line = &self.index.lines[id as usize];
                let mut pos = 0;
                let upper = (self.ends[id as usize].min(self.used[id as usize])) as usize;
                let base = *line.starts.last().unwrap() as usize;
                if upper == 0 || dep(base + upper - 1) < self.departure {
                    continue;
                }
                if line.starts.len() == 1 {
                    pos = first_matching(0, upper, |j| dep(base + j) >= self.departure);
                }
                for j in pos..upper {
                    let call = &line.calls[j];
                    if call.board != NEVER
                        && prev[call.board as usize] <= dep(base + j)
                        && dep(line.starts[0] as usize + j) <= cutoff
                    {
                        self.first[id as usize] = j as u32;
                        break;
                    }
                }
            }
            active.clear();
        } else {
            for stop in active.drain(..) {
                let time = prev[stop];
                for &(id, pos, earliest, latest) in &self.index.boards[stop] {
                    let f = &mut self.first[id as usize];
                    let p = if (latest >= time) & (earliest <= cutoff) {
                        pos
                    } else {
                        NEVER
                    };
                    *f = (*f).min(p);
                }
            }
        }
    }

    #[inline]
    fn scan(&mut self, prev: &[u32], cutoff: u32, last: bool) -> Vec<u32> {
        let dep = |i: usize| self.kernel.calls.departure(i);
        let arr = |i: usize| self.kernel.calls.at(i).arrival;
        let n = self.kernel.stop_count;
        let mut reach = vec![NEVER; n];
        self.changed.clear();
        let mut record = |stop: u32, time: u32| {
            if stop != NEVER && time <= cutoff && time < self.seen_reach[stop as usize] {
                self.seen_reach[stop as usize] = time;
                improve(&mut reach, &mut self.changed, stop as usize, time);
            }
        };
        for (id, f) in self.first.iter_mut().enumerate() {
            let start = std::mem::replace(f, NEVER);
            if start >= self.used[id] {
                continue;
            }
            let start = start as usize;
            let line = &self.index.lines[id];
            let limit = if last {
                self.ends[id] as usize
            } else {
                line.calls.len()
            };

            // A singleton's downstream suffix has the same times on
            // every visit. Only a newly reached prefix needs scanning.
            if line.starts.len() == 1 {
                let base = line.starts[0] as usize;
                let limit = limit.min(self.used[id] as usize);
                self.used[id] = start as u32;
                for (pos, &call) in line.calls.iter().enumerate().take(limit).skip(start) {
                    let at = arr(base + pos);
                    if at > cutoff {
                        break;
                    }
                    self.scans += 1;
                    record(call.exit, at);
                    if call.bridge != NEVER {
                        record(call.bridge, dep(base + pos + 1));
                    }
                }
                continue;
            }
            // At each call, switch to an earlier reachable trip if
            // possible. The non-overtaking test makes this exact.
            let mut on = line.starts.len();
            let mut base = 0;
            for (pos, &call) in line.calls.iter().enumerate().take(limit).skip(start) {
                self.scans += 1;
                if call.board != NEVER && on != 0 {
                    let t = prev[call.board as usize];
                    if t <= cutoff && dep(line.starts[on - 1] as usize + pos) >= t {
                        on = line.starts[..on - 1].partition_point(|&s| dep(s as usize + pos) < t);
                        base = line.starts[on] as usize;
                    }
                }
                if on == line.starts.len() {
                    continue;
                }
                let at = arr(base + pos);
                record(call.exit, at);
                if call.bridge != NEVER {
                    record(call.bridge, dep(base + pos + 1));
                }
            }
        }

        reach
    }

    #[inline]
    fn transfer(
        &mut self,
        reach: &[u32],
        active: &mut Vec<usize>,
        cutoff: u32,
        final_transfer: bool,
    ) -> Vec<u32> {
        let k = self.kernel;
        let dep = |i: usize| k.calls.departure(i);
        let n = k.stop_count;
        let mut next = vec![NEVER; n];
        let buffer = k.minimum_transfer_buffer_seconds;

        // The last ride must lead to egress. Visit just its
        // potential boarding stops and pull their incoming edges.
        if final_transfer {
            let mut visited = vec![false; n];
            for &id in &self.final_lines {
                let line = &self.index.lines[id as usize];
                let base = *line.starts.last().unwrap() as usize;
                let end = self.ends[id as usize].min(self.used[id as usize]) as usize;
                for j in (0..end).rev() {
                    if dep(base + j) < self.departure {
                        break;
                    }
                    if dep(line.starts[0] as usize + j) > cutoff {
                        continue;
                    }
                    let c = &line.calls[j];
                    if c.board == NEVER {
                        continue;
                    }
                    let s = c.board as usize;
                    if visited[s] {
                        continue;
                    }
                    visited[s] = true;
                    let mut t = if k.forbidden_same_stop[s] == 0 {
                        reach[s].saturating_add(k.same_stop_transfer_minimum[s])
                    } else {
                        NEVER
                    };
                    for &edge in &k.reverse_transfer_edges[k.reverse_transfer_offset[s] as usize
                        ..k.reverse_transfer_offset[s + 1] as usize]
                    {
                        t = t.min(reach[edge.stop()].saturating_add(edge.duration()));
                    }
                    t = t.saturating_add(buffer);
                    if t <= cutoff && t < self.seen_ready[s] {
                        next[s] = t;
                        active.push(s);
                    }
                }
            }
        } else {
            for &s in &self.changed {
                let time = reach[s].saturating_add(buffer);
                if time > cutoff {
                    continue;
                }
                if k.forbidden_same_stop[s] == 0 {
                    let t = time.saturating_add(k.same_stop_transfer_minimum[s]);
                    next[s] = next[s].min(t);
                }
                for &edge in &k.transfer_edges
                    [k.transfer_offset[s] as usize..k.transfer_offset[s + 1] as usize]
                {
                    let target = edge.stop();
                    let t = time.saturating_add(edge.duration());
                    next[target] = next[target].min(t);
                }
            }
            for (s, (t, seen)) in next.iter_mut().zip(self.seen_ready.iter_mut()).enumerate() {
                if *t <= cutoff && *t < *seen {
                    *seen = *t;
                    active.push(s);
                } else {
                    *t = NEVER;
                }
            }
        }

        next
    }
}

#[inline(always)]
fn improve(times: &mut [u32], active: &mut Vec<usize>, stop: usize, time: u32) {
    let old = times[stop];
    if time < old {
        if old == NEVER {
            active.push(stop);
        }
        times[stop] = time;
    }
}

fn cumulative(layers: &mut [Vec<u32>]) {
    for i in 1..layers.len() {
        let (before, after) = layers.split_at_mut(i);
        for (t, &prior) in after[0].iter_mut().zip(&before[i - 1]) {
            *t = (*t).min(prior);
        }
    }
}

// Work backwards from every matching final exit. Prefix arrival and boarding
// labels rule out impossible connections, without imposing a walking tie-break.
fn backward(
    k: &TimetableKernel,
    q: &TimetableQueryInput,
    best: f64,
    slack: f64,
    rides: usize,
    ready: &[Vec<u32>],
    arrivals: &[Vec<u32>],
) -> ExactDeadlineCorridor {
    let n = k.stop_count;
    let runs = k.run_count;
    let mut structure = CorridorStructureStats::new(n, runs, k.scan_events.len(), rides);
    let mut stops = Vec::new();
    // A single optimum must exit on its last boarding. Alternatives
    // can finish on any earlier layer and at any exit within the slack.
    let terminal = |layer: usize, end: &mut [u32], stops: &mut Vec<usize>| {
        for (&target, &walk) in q.destination_stops.iter().zip(&q.destination_walk_seconds) {
            let s = target as usize;
            let t = arrivals[layer][s];
            if t == NEVER {
                continue;
            }
            let until = if slack > 0. {
                encoded_deadline(best + slack - walk)
            } else if f64::from(t) + walk == best {
                t + 1
            } else {
                continue;
            };
            if t < until && until > end[s] {
                if end[s] == 0 {
                    stops.push(s);
                }
                end[s] = until;
            }
        }
    };
    let mut end = vec![0u32; n];
    terminal(rides - 1, &mut end, &mut stops);
    let mut deadlines = vec![end];
    let mut layers = Vec::with_capacity(rides);
    let mut touched = Vec::new();
    let mut through = vec![0u32; runs];
    let mut seen = vec![false; runs];
    let mut exits = 0u64;
    let mut segments = 0u64;
    let mut edges = 0u64;
    for layer in (0..rides).rev() {
        let times = &arrivals[layer];
        let latest = deadlines.last().unwrap();
        structure.retained_stop_deadline_memberships += stops.len() as u64;
        for stop in stops.drain(..) {
            let floor = times[stop];
            if floor >= latest[stop] {
                continue;
            }
            let lo = k.exit_event_offset[stop] as usize;
            let hi = k.exit_event_offset[stop + 1] as usize;
            let l = exit_event_lower_bound(&k.exit_events, lo, hi, floor);
            let r = exit_event_gallop(&k.exit_events, l, hi, latest[stop]);
            exits += (r - l) as u64;
            for &e in &k.exit_events[l..r] {
                let run = e.run();
                if through[run] == 0 {
                    touched.push(run);
                }
                through[run] = through[run].max(e.through_segment(&k.run_start) + 1);
            }
        }
        let mut next = vec![0u32; n];
        let mut mask = vec![0u8; runs];
        let prior = &ready[layer];
        for run in touched.drain(..) {
            let end = std::mem::take(&mut through[run]) as usize;
            let start = k.run_start[run] as usize;
            let mut used = false;
            for (_, segment) in k.calls.segments(start..end).rev() {
                segments += 1;
                if f64::from(segment.departure) < q.departure {
                    break;
                }
                if !segment.can_board {
                    continue;
                }
                let s = segment.from as usize;
                if prior[s] > segment.departure {
                    continue;
                }
                used = true;
                let deadline = segment.departure + 1;
                if next[s] == 0 {
                    stops.push(s);
                }
                next[s] = next[s].max(deadline);
            }
            if used {
                mask[run] = 1;
                structure.retained_run_layer_memberships += 1;
                structure.retained_segment_layer_memberships +=
                    u64::from(k.run_end[run] - k.run_start[run]);
                if !seen[run] {
                    seen[run] = true;
                    structure.retained_unique_runs += 1;
                }
            }
        }
        if layer != 0 {
            let sources: Vec<_> = stops.iter().map(|&s| (s, next[s])).collect();
            for (s, deadline) in sources {
                for &e in &k.reverse_transfer_edges[k.reverse_transfer_offset[s] as usize
                    ..k.reverse_transfer_offset[s + 1] as usize]
                {
                    edges += 1;
                    let target = e.stop();
                    let t = deadline.saturating_sub(e.duration());
                    if t > next[target] && arrivals[layer - 1][target] < t {
                        if next[target] == 0 {
                            stops.push(target);
                        }
                        next[target] = t;
                    }
                }
            }
        }
        if slack > 0. && layer != 0 {
            terminal(layer - 1, &mut next, &mut stops);
        }
        layers.push(mask);
        deadlines.push(next);
    }
    structure.retained_stop_deadline_memberships += stops.len() as u64;
    ExactDeadlineCorridor {
        stop_deadlines: deadlines,
        run_layers: layers,
        exit_events_scanned: exits,
        run_segments_scanned: segments,
        transfer_edges_scanned: edges,
        structure,
    }
}

impl TimetableKernel {
    pub(super) fn point_bound(
        &mut self,
        q: &TimetableQueryInput,
        cap: u32,
        slack: f64,
    ) -> Option<Bound> {
        if !(1..=4).contains(&cap)
            || q.allow_pre_ride_transfers
            || q.allow_post_ride_transfers.unwrap_or(true)
            || !self
                .query
                .profile_workspace
                .identity_transfer_edges
                .is_empty()
            || self.scan_events.len() < 8192
        {
            return None;
        }
        let cache = &mut self.query.forward_workspace.patterns;
        const HALF_HOUR: u32 = 1800;
        let start = (q.departure.min(f64::from(EXIT_TIME_MASK)) as u32) / HALF_HOUR * HALF_HOUR;
        let end = (q.horizon.min(f64::from(EXIT_TIME_MASK)) as u32).div_ceil(HALF_HOUR) * HALF_HOUR;
        if matches!(&cache.state, State::Ready(x) if start >= x.lower && end <= x.upper) {
            cache.pending = None;
        } else {
            let mut state = std::mem::take(cache);
            state.advance(self, (start, end), MAX_INDEX_BYTES);
            self.query.forward_workspace.patterns = state;
        }
        let State::Ready(index) = &self.query.forward_workspace.patterns.state else {
            return None;
        };
        if start < index.lower || end > index.upper {
            return None;
        }
        Some(index.bound(self, q, cap as usize, slack))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The second run overtakes the first. A third can reach the stop
    // earlier but cannot drop passengers there. The fourth has the same
    // arrival as the second and can be reached with less walking.
    fn service(bridges: bool) -> TimetableKernel {
        let (start, end, extra) = if bridges { (2, 3, 1800) } else { (1, 2, 0) };
        padded_service([
            &[(0, 1, 10, 14, 1), (start, end, 30, 35 + extra, 1)],
            &[(0, 1, 12, 17, 1), (start, end, 18, 25 + extra, 1)],
            &[(0, 1, 5, 6, 1), (1, 2, 7, 8, 0)],
            &[(3, 1, 20, 22, 1), (1, 2, 22, 25, 1)],
        ])
    }

    // From, to, departure, arrival, alighting permission.
    type Hop = (u32, u32, u32, u32, u8);

    fn padded_service(trips: [&[Hop]; 4]) -> TimetableKernel {
        let mut dep = Vec::new();
        let mut arr = Vec::new();
        let mut source = Vec::new();
        let mut target = Vec::new();
        let mut runs = Vec::new();
        let mut seq = Vec::new();
        let mut exits = Vec::new();
        let mut offsets = Vec::new();
        for (i, trip) in trips.iter().enumerate() {
            offsets.push(dep.len() as u32);
            for (j, &(a, b, leave, reach, permission)) in trip.iter().enumerate() {
                source.push(a);
                target.push(b);
                dep.push(leave);
                arr.push(reach);
                runs.push(i as u32);
                seq.push(j as u32 + 1);
                exits.push(permission);
            }
        }
        // Other services keep the window large enough to reuse.
        for i in 4..8196 {
            offsets.push(dep.len() as u32);
            dep.push(100 + i / 10);
            arr.push(101 + i / 10);
            runs.push(i);
            seq.push(1);
            source.push(1);
            target.push(3);
            exits.push(1);
        }
        offsets.push(dep.len() as u32);
        let len = dep.len();
        TimetableKernel::from_unindexed_departures(
            TimetableKernelInput {
                stop_count: 5,
                run_count: 8196,
                departure_seconds: dep.into(),
                arrival_seconds: arr.into(),
                from_stop: source.into(),
                to_stop: target.into(),
                sequence: seq.into(),
                segment_trip: runs.clone().into(),
                segment_run: runs.into(),
                continuity_break: vec![0; len].into(),
                can_board: vec![1; len].into(),
                can_alight: exits.into(),
                trip_start: offsets.into(),
                departure_offset: vec![].into(),
                departure_order: vec![].into(),
                transfer_offset: vec![0; 6].into(),
                transfer_to: vec![].into(),
                transfer_duration: vec![].into(),
                forbidden_same_stop: vec![0; 5].into(),
                same_stop_transfer_minimum: None,
                minimum_transfer_buffer_seconds: None,
            },
            None,
        )
        .unwrap()
    }

    fn query() -> TimetableQueryInput {
        TimetableQueryInput {
            origin_stops: vec![0, 3],
            origin_walk_seconds: vec![4., 1.],
            origin_candidate_indices: vec![6, 7],
            destination_stops: vec![2],
            destination_walk_seconds: vec![3.5],
            destination_candidate_indices: vec![9],
            departure: 0.5,
            horizon: 25.,
            allow_pre_ride_transfers: false,
            allow_post_ride_transfers: Some(false),
            maximum_boardings: Some(4),
        }
    }

    fn shared_index(k: &TimetableKernel) -> Option<&Arc<Index>> {
        match &k.query.forward_workspace.patterns.state {
            State::Ready(index) => Some(index),
            _ => None,
        }
    }

    // Repeat a request until the incremental build publishes its index.
    fn first_grouped_sample(
        k: &mut TimetableKernel,
        q: &TimetableQueryInput,
        slack: f64,
    ) -> TimetableParetoQueryResult {
        (0..8)
            .find_map(|_| k.grouped_window_sample(q, slack).unwrap())
            .expect("the window index was not published")
    }

    #[test]
    fn equal_time_transfers_use_the_later_exit_on_the_same_trip() {
        // Both stops 1 and 2 have the same timestamp and a ten-second
        // transfer to 3. The journey must not depend on unrelated exits.
        let mut k = TimetableKernel::from_unindexed_departures(
            TimetableKernelInput {
                stop_count: 5,
                run_count: 2,
                departure_seconds: vec![10, 20, 30].into(),
                arrival_seconds: vec![20, 20, 40].into(),
                from_stop: vec![0, 1, 3].into(),
                to_stop: vec![1, 2, 4].into(),
                sequence: vec![1, 2, 1].into(),
                segment_trip: vec![0, 0, 1].into(),
                segment_run: vec![0, 0, 1].into(),
                continuity_break: vec![0; 3].into(),
                can_board: vec![1; 3].into(),
                can_alight: vec![1; 3].into(),
                trip_start: vec![0, 2, 3].into(),
                departure_offset: vec![].into(),
                departure_order: vec![].into(),
                transfer_offset: vec![0, 0, 1, 2, 2, 2].into(),
                transfer_to: vec![3, 3].into(),
                transfer_duration: vec![10, 10].into(),
                forbidden_same_stop: vec![0; 5].into(),
                same_stop_transfer_minimum: None,
                minimum_transfer_buffer_seconds: None,
            },
            None,
        )
        .unwrap();
        let mut q = TimetableQueryInput {
            origin_stops: vec![0],
            origin_walk_seconds: vec![0.],
            origin_candidate_indices: vec![1],
            destination_stops: vec![4],
            destination_walk_seconds: vec![0.],
            horizon: 40.,
            maximum_boardings: Some(2),
            ..query()
        };
        for cap in [2, 3, 4] {
            q.maximum_boardings = Some(cap);
            let result = k.route_scalar_csa(q.clone()).unwrap();
            assert_eq!(result.best_arrival, Some(40.));
            assert_eq!(result.chain_alight_sequences[1], 2.);
        }
    }

    #[test]
    fn only_completed_windows_can_prune_and_one_miss_does_not_evict() {
        let mut k = service(false);
        let a = query();
        let b = TimetableQueryInput {
            horizon: 1801.,
            ..query()
        };
        for q in [&a, &b, &a] {
            assert!(k.point_bound(q, 4, 0.).is_none());
        }
        assert_eq!(k.query.forward_workspace.patterns.byte_length(), 0);
        for _ in 0..2 {
            assert!(k.point_bound(&a, 4, 0.).is_none());
            assert!(matches!(
                k.query.forward_workspace.patterns.state,
                State::Building(_)
            ));
        }
        assert_eq!(k.point_bound(&a, 4, 0.).unwrap().arrival, 28.5);
        for _ in 0..2 {
            assert!(k.point_bound(&b, 4, 0.).is_none());
            assert!(k.point_bound(&a, 4, 0.).is_some());
        }
        for _ in 0..3 {
            assert!(k.point_bound(&b, 4, 0.).is_none());
        }
        assert_eq!(k.point_bound(&b, 4, 0.).unwrap().arrival, 28.5);
        assert!(k.point_bound(&a, 4, 0.).is_some());
        let State::Ready(index) = &k.query.forward_workspace.patterns.state else {
            panic!()
        };
        let allocated = column_bytes(&index.lines)
            + index
                .lines
                .iter()
                .map(|p| column_bytes(&p.starts) + column_bytes(&p.calls))
                .sum::<usize>()
            + column_bytes(&index.boards)
            + index.boards.iter().map(column_bytes).sum::<usize>()
            + column_bytes(&index.exits)
            + index.exits.iter().map(column_bytes).sum::<usize>();
        assert_eq!(index.byte_length(), allocated);
    }

    #[test]
    fn a_run_crossing_the_lower_bound_is_posted_once_at_its_first_in_window_departure() {
        let k = service(false);
        let mut cache = Cache::default();
        // At t=18 runs 0 and 1 have one remaining segment, run 2 has
        // ended and run 3 has not started. The 8192 filler runs all fit.
        for _ in 0..10 {
            cache.advance(&k, (18, 1800), MAX_INDEX_BYTES);
            if matches!(cache.state, State::Ready(_)) {
                break;
            }
        }
        let State::Ready(index) = cache.state else {
            panic!()
        };
        let mut starts: Vec<_> = index
            .lines
            .iter()
            .flat_map(|p| p.starts.iter().copied())
            .collect();
        starts.sort_unstable();
        assert_eq!(&starts[..3], &[1, 3, 6]);
        assert!(starts[3..].iter().copied().eq(8..8200));
    }

    #[test]
    fn rebinding_during_the_posting_pass_clears_partial_work() {
        let mut k = service(false);
        let mut builder = Builder {
            index: Index {
                lower: 0,
                upper: 1800,
                ..Index::default()
            },
            end: k.scan_events.len(),
            ..Builder::default()
        };
        while builder.cursor < builder.end {
            assert!(!builder.step(&k, 1, MAX_INDEX_BYTES));
        }
        assert!(!builder.step(&k, 1, MAX_INDEX_BYTES));
        assert_eq!(builder.posted, 1);
        k.query.forward_workspace.patterns.state = State::Building(Box::new(builder));
        let workspace = k.take_query_workspace();
        k.install_query_workspace(workspace);
        assert!(matches!(
            k.query.forward_workspace.patterns.state,
            State::Empty
        ));
        assert!(k.point_bound(&query(), 4, 0.).is_none());
    }

    #[test]
    fn unfinished_work_is_discarded_on_retime_or_memory_limit() {
        let mut k = service(false);
        for _ in 0..3 {
            assert!(k.point_bound(&query(), 4, 0.).is_none());
        }
        assert!(k.query.forward_workspace.patterns.byte_length() > 0);
        let update = SegmentClock {
            trip: 3,
            offset: 1,
            departure: 22,
            arrival: 26,
        };
        assert!(k.retime_segments(&[update]));
        assert!(matches!(
            k.query.forward_workspace.patterns.state,
            State::Empty
        ));
        let mut state = Cache::default();
        for _ in 0..4 {
            state.advance(&k, (0, 1800), 1024);
        }
        assert!(matches!(state.state, State::Disabled));
        assert_eq!(state.byte_length(), 0);
        k.query.forward_workspace.patterns = state;
        let result = k.route_scalar_csa(query()).unwrap();
        assert_eq!(result.best_arrival, Some(28.5));
        assert_eq!(result.chain_trip_or_candidate, [6, 1]);
    }

    #[test]
    fn sliced_windows_match_unindexed_search_across_cutoffs_and_caps() {
        for bridges in [false, true] {
            let mut indexed = service(bridges);
            let mut fallback = service(bridges);
            fallback.query.forward_workspace.patterns.state = State::Disabled;
            let mut cache = Cache::default();
            for _ in 0..100 {
                cache.advance(&indexed, (0, 3600), MAX_INDEX_BYTES);
                if matches!(cache.state, State::Ready(_)) {
                    break;
                }
            }
            assert!(matches!(cache.state, State::Ready(_)));
            indexed.query.forward_workspace.patterns = cache;
            for departure in [0.0, 0.5, 6., 10., 11.1, 12., 13., 21.] {
                for horizon in [21., 24.9, 25., 30., 1800., 1820.] {
                    for cap in 1..=4 {
                        let q = TimetableQueryInput {
                            departure,
                            horizon,
                            maximum_boardings: Some(cap),
                            ..query()
                        };
                        let x = indexed.route_scalar_csa(q.clone()).unwrap();
                        let y = fallback.route_scalar_csa(q).unwrap();
                        assert_eq!(
                            (
                                x.status,
                                x.best_arrival,
                                x.best_boardings,
                                x.chain_trip_or_candidate
                            ),
                            (
                                y.status,
                                y.best_arrival,
                                y.best_boardings,
                                y.chain_trip_or_candidate
                            ),
                            "bridges={bridges} departure={departure} horizon={horizon} cap={cap}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn compare_bridge_times_at_the_end_of_the_index() {
        // The first two runs reach stop 1 in order, but resume at 2 in
        // reverse order. Neither following arrival fits in the index.
        let mut k = service(true);
        for _ in 0..4 {
            let result = k
                .route_scalar_csa(TimetableQueryInput {
                    origin_stops: vec![0],
                    origin_walk_seconds: vec![0.],
                    origin_candidate_indices: vec![1],
                    maximum_boardings: Some(1),
                    ..query()
                })
                .unwrap();
            assert_eq!(result.best_arrival, Some(21.5));
            assert_eq!(result.chain_alight_sequences.last(), Some(&1.5));
        }
        assert!(matches!(
            k.query.forward_workspace.patterns.state,
            State::Ready(_)
        ));
    }

    #[test]
    fn frontier_retains_the_later_ride_with_less_walking() {
        let mut k = service(false);
        assert!(k.retime_segments(&[SegmentClock {
            trip: 3,
            offset: 1,
            departure: 22,
            arrival: 28,
        }],));
        let q = TimetableQueryInput {
            horizon: 50.,
            ..query()
        };
        // Warm the point index. Its exact-arrival corridor excludes trip 3.
        for _ in 0..4 {
            let best = k.route_scalar_csa(q.clone()).unwrap();
            assert_eq!(best.chain_trip_or_candidate, [6, 1]);
        }
        assert!(shared_index(&k).is_some());
        let primary = k.route_scalar_for_frontier_csa(&q).unwrap();
        assert_eq!(primary.best_arrival, Some(28.5));
        assert_eq!(primary.chain_trip_or_candidate, [6, 1]);
        let frontier = k
            .route_alternatives_csa(TimetableAlternativeQueryInput {
                origin_stops: q.origin_stops,
                origin_walk_seconds: q.origin_walk_seconds,
                origin_candidate_indices: q.origin_candidate_indices,
                destination_stops: q.destination_stops,
                destination_walk_seconds: q.destination_walk_seconds,
                destination_candidate_indices: q.destination_candidate_indices,
                departure: q.departure,
                horizon: q.horizon,
                allow_pre_ride_transfers: q.allow_pre_ride_transfers,
                allow_post_ride_transfers: q.allow_post_ride_transfers,
                earliest_arrival: primary.best_arrival.unwrap(),
                arrival_slack_seconds: 3.,
                best_boardings: primary.best_boardings.unwrap(),
                maximum_boardings: q.maximum_boardings,
                ranking: None,
                limit: None,
            })
            .unwrap();
        assert!(frontier.scalar_envelope_reused && !frontier.forward_envelope_built);
        let choices = frontier.alternatives.unwrap();
        assert_eq!(choices.len(), 2);
        assert!(choices.iter().any(|c| c.best_arrival == 31.5
            && c.best_walking_seconds == 4.5
            && c.chain_trip_or_candidate == [7, 3]));
    }

    #[test]
    fn a_direct_boarding_does_not_hide_a_transfer_with_less_walking() {
        // Walking to stop 1 catches the 12-second departure. Feeder 0
        // catches the faster departure at 7. Feeder 3 instead catches
        // the same departure as walking, with a shorter access walk.
        let mut k = padded_service([
            &[(0, 4, 5, 6, 1)],
            &[(4, 2, 7, 10, 1)],
            &[(1, 2, 12, 15, 1)],
            &[(3, 1, 3, 11, 1)],
        ]);
        let mut q = TimetableQueryInput {
            origin_stops: vec![0, 1, 3],
            origin_walk_seconds: vec![4., 9., 1.],
            origin_candidate_indices: vec![6, 7, 8],
            maximum_boardings: Some(2),
            ..query()
        };
        k.set_minimum_transfer_buffer_seconds(1);
        let r = first_grouped_sample(&mut k, &q, 5.);
        assert_eq!(r.best_arrival, Some(13.5));
        assert_eq!(r.best_boardings, Some(2));
        let choices = r.alternatives.unwrap();
        assert_eq!(choices.len(), 3);
        assert!(choices.iter().any(|a| a.best_arrival == 18.5
            && a.best_boardings == 1
            && a.best_walking_seconds == 12.5));
        assert!(choices.iter().any(|a| a.best_arrival == 18.5
            && a.best_boardings == 2
            && a.best_walking_seconds == 4.5));

        let within = k.grouped_window_sample(&q, 4.99).unwrap().unwrap();
        assert_eq!(within.alternatives.unwrap().len(), 1);
        q.maximum_boardings = Some(1);
        q.horizon = 14.99;
        assert_eq!(
            k.grouped_window_sample(&q, 5.).unwrap().unwrap().status,
            "blocked"
        );
        q.horizon = 15.;
        assert_eq!(
            k.grouped_window_sample(&q, 5.)
                .unwrap()
                .unwrap()
                .best_arrival,
            Some(18.5)
        );
    }

    #[test]
    fn forks_share_only_a_complete_index_for_the_same_clocks() {
        let mut k = service(false);
        for _ in 0..2 {
            assert!(k.grouped_window_sample(&query(), 3.).unwrap().is_none());
        }
        assert!(matches!(
            k.query.forward_workspace.patterns.state,
            State::Building(_)
        ));
        let early = k.fork(None).query.forward_workspace.patterns;
        assert!(early.pending.is_none() && matches!(early.state, State::Empty));
        let first = first_grouped_sample(&mut k, &query(), 3.);
        let mut fork = k.fork(None);
        assert!(Arc::ptr_eq(
            shared_index(&k).unwrap(),
            shared_index(&fork).unwrap()
        ));
        let change = SegmentClock {
            trip: 3,
            offset: 1,
            departure: 22,
            arrival: 26,
        };
        assert!(!k.retime_segments(&[change]));
        let old = fork.grouped_window_sample(&query(), 3.).unwrap().unwrap();
        assert_eq!(old.chain_trip_or_candidate, first.chain_trip_or_candidate);
        drop(fork);
        assert!(k.retime_segments(&[change]));
        assert!(shared_index(&k).is_none());
        let new = first_grouped_sample(&mut k, &query(), 3.);
        assert_eq!(first.chain_trip_or_candidate, [7, 3]);
        assert_eq!(new.chain_trip_or_candidate, [6, 1]);
    }

    #[test]
    fn exact_ties_and_retiming_across_the_cached_window() {
        let mut k = service(false);
        let a = k.route_scalar_csa(query()).unwrap();
        assert_eq!(k.query.forward_workspace.patterns.byte_length(), 0);
        let second = k.route_scalar_csa(query()).unwrap();
        assert_eq!(second.chain_trip_or_candidate, a.chain_trip_or_candidate);
        assert!(matches!(
            k.query.forward_workspace.patterns.state,
            State::Building(_)
        ));
        let partial = k.route_scalar_csa(query()).unwrap();
        assert_eq!(partial.chain_trip_or_candidate, a.chain_trip_or_candidate);
        let b = k.route_scalar_csa(query()).unwrap();
        assert!(k.query.forward_workspace.patterns.byte_length() > 0);
        assert_eq!(b.best_arrival, Some(28.5));
        assert_eq!(b.chain_trip_or_candidate, [7, 3]);
        assert_eq!(b.chain_trip_or_candidate, a.chain_trip_or_candidate);
        let earlier = TimetableQueryInput {
            horizon: 24.9,
            ..query()
        };
        assert_eq!(k.route_scalar_csa(earlier).unwrap().status, "blocked");
        let update = SegmentClock {
            trip: 3,
            offset: 1,
            departure: 22,
            arrival: 26,
        };
        assert!(k.retime_segments(&[update]));
        assert_eq!(k.query.forward_workspace.patterns.byte_length(), 0);
        for _ in 0..4 {
            let r = k.route_scalar_csa(query()).unwrap();
            assert_eq!(r.best_arrival, Some(28.5));
            assert_eq!(r.chain_trip_or_candidate, [6, 1]);
        }
    }
}
