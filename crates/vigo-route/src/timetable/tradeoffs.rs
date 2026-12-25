//! The journeys worth choosing between over a stretch of time. Each leaves
//! later, arrives sooner, takes fewer vehicles or less walking than any other
//! does; one that another matches in all four is left out.
//!
//! One search covers the whole stretch. A label carries when its rider left
//! beside when they arrived and how far they walked, and rounds add one ride
//! at a time. The corridor of everything that can still arrive in time keeps
//! the rounds small, and journeys already found rule out what they beat.
use super::arrays::Array;
use super::lines::NEVER;
use super::*;

/// The stretch of time to offer journeys for.
#[derive(Clone, Copy, Debug)]
pub enum TradeoffWindow {
    /// Leave at `from` or later. Leaving after `until` is no better than
    /// leaving then, so a journey after it is offered only if it is what a
    /// rider who is ready by `until` would take. Rides end by `horizon`.
    Depart { from: f64, until: f64, horizon: f64 },
    /// Arrive by `until`. Arriving before `from` is no better than arriving
    /// then. Journeys leave at `earliest` or later.
    Arrive {
        from: f64,
        until: f64,
        earliest: f64,
    },
}

impl TradeoffWindow {
    /// When to begin a search for journeys that leave at `start` or later.
    fn begin(self, start: f64) -> f64 {
        let earliest = match self {
            Self::Depart { from, .. } => from,
            Self::Arrive { earliest, .. } => earliest,
        };
        start.max(earliest).max(0.).ceil()
    }
}

pub struct TimetableTradeoffQuery {
    pub origin_stops: Vec<u32>,
    pub origin_walk_seconds: Vec<f64>,
    pub destination_stops: Vec<u32>,
    pub destination_walk_seconds: Vec<f64>,
    /// How many of the origin's and the destination's stops are within the
    /// usual walk. The ones after them take a longer walk, which must buy
    /// something that no journey within the usual walk offers.
    pub usual_origins: usize,
    pub usual_destinations: usize,
    pub window: TradeoffWindow,
    /// How much longer than the quickest journey at its time one may take.
    pub slack: f64,
    /// Without a limit, journeys take at most one ride more than the best ones
    /// at either end of the window: the quickest to arrive for a departure, or
    /// the last to leave for a deadline.
    pub maximum_boardings: Option<u32>,
    pub allow_pre_ride_transfers: bool,
    pub allow_post_ride_transfers: bool,
    /// How many ways to be somewhere the search may keep, at most and by
    /// default `MAXIMUM_LABELS`.
    pub maximum_labels: Option<usize>,
    /// Asked now and then whether to give the search up.
    pub stop: Option<fn() -> bool>,
}

impl TimetableTradeoffQuery {
    pub const MAXIMUM_LABELS: usize = MAX_PARETO_LABELS;
    /// The memory one label can take, counting that its arrays are copied to
    /// twice their size when they are full.
    pub const LABEL_BYTES: usize = 3 * (size_of::<Label>() + size_of::<Step>());
}

/// A journey and the last moment to leave for it.
pub struct TimetableTradeoff {
    pub departure: f64,
    /// It takes a longer walk than usual.
    pub farther: bool,
    pub journey: TimetableParetoAlternative,
}

pub struct TimetableTradeoffResult {
    /// Whether the search finished. One with too many ways to compare stops,
    /// and its journeys are not all there are.
    pub complete: bool,
    /// By arrival, then the latest departure.
    pub journeys: Vec<TimetableTradeoff>,
    /// Rides, stops and transfers looked at.
    pub scans: u32,
    pub labels: u32,
    /// How many stretches of the window were searched on their own.
    pub searches: u32,
    /// The earliest a journey could leave to be worth offering, even if that
    /// is before the timetable begins. Unbounded if none tells.
    pub earliest: f64,
}

const ACCESS: u8 = 3;
const RIDE: u8 = 2;
const TRANSFER: u8 = 1;

/// What a rider gives up to be somewhere: when they left, how far they walked
/// and whether that took them farther than usual.
#[derive(Clone, Copy)]
struct Way {
    leave: u32,
    farther: bool,
    walking: f64,
}

/// A way to be at a stop. Searches mostly compare these, so how riders got
/// there is kept apart.
#[derive(Clone, Copy)]
struct Label {
    stop: u32,
    arrival: u32,
    /// Before the first ride riders can still wait, and `leave` is how long
    /// the way to the stop takes.
    way: Way,
    /// The next older label at the stop.
    next: u32,
    rides: u8,
    /// Whether a rider still needs the time to change vehicles at the stop.
    changes: bool,
    dropped: bool,
}

/// The last part of the way to a label's stop.
#[derive(Clone, Copy)]
struct Step {
    parent: u32,
    kind: u8,
    trip: u32,
    board: f64,
    alight: f64,
    duration: u32,
}

/// A label that can board in this round.
#[derive(Clone, Copy)]
struct Waiting {
    ready: u32,
    label: u32,
}

/// A rider on the vehicle being followed.
#[derive(Clone, Copy)]
struct Aboard {
    way: Way,
    label: u32,
    board: u32,
}

#[derive(Clone, Copy)]
struct Found {
    way: Way,
    arrival: f64,
    rides: u8,
    destination: u32,
    /// The label it ends with, or the journey if an earlier search found it.
    label: u32,
    earlier: bool,
}

/// When journeys worth offering leave at the earliest, their rides end at the
/// latest and they arrive at the latest.
#[derive(Clone, Copy, PartialEq)]
struct Bounds {
    start: f64,
    horizon: f64,
    deadline: f64,
    /// The longest a journey can take and be worth offering.
    longest: f64,
}

/// What a rider gains by leaving later or arriving sooner.
#[derive(Clone, Copy)]
struct Worth {
    arrive: bool,
    latest: u32,
    soonest: f64,
    slack: f64,
}

impl Found {
    fn earlier((index, found): (u32, &TimetableTradeoff)) -> Self {
        Self {
            way: Way {
                leave: found.departure as u32,
                farther: found.farther,
                walking: found.journey.best_walking_seconds,
            },
            arrival: found.journey.best_arrival,
            rides: found.journey.best_boardings as u8,
            destination: found.journey.best_destination_index,
            label: index,
            earlier: true,
        }
    }
}

impl Worth {
    fn new(window: TradeoffWindow, slack: f64) -> Self {
        match window {
            TradeoffWindow::Depart { until, .. } => Self {
                arrive: false,
                latest: until.max(0.) as u32,
                soonest: f64::NEG_INFINITY,
                slack,
            },
            TradeoffWindow::Arrive { from, .. } => Self {
                arrive: true,
                latest: NEVER,
                soonest: from,
                slack,
            },
        }
    }

    /// Whether having come by `a` makes having come by `b` pointless. Of two
    /// that left past the window's end, equal otherwise, the later one stays.
    #[inline(always)]
    fn covers(&self, a: Way, b: Way) -> bool {
        a.walking <= b.walking
            && (!a.farther || b.farther)
            && (a.leave >= b.leave
                || (a.leave >= self.latest && (a.walking < b.walking || (!a.farther && b.farther))))
    }

    /// Whether `found` rules out a journey that arrives at `arrival` or later.
    #[inline(always)]
    fn beats(&self, found: &Found, way: Way, arrival: f64, rides: u8) -> bool {
        let its = found.way;
        let (left, leave) = (its.leave.min(self.latest), way.leave.min(self.latest));
        let (sooner, soon) = (found.arrival.max(self.soonest), arrival.max(self.soonest));
        if left < leave || sooner > soon || (its.farther && !way.farther) {
            return false;
        }
        // Everything found shows how quick a journey can be at its time.
        let slow = if self.arrive {
            f64::from(way.leave) + self.slack < f64::from(its.leave)
        } else {
            arrival > found.arrival + self.slack
        };
        slow || (found.rides <= rides
            && its.walking <= way.walking
            && (left > leave
                || sooner < soon
                || found.rides < rides
                || its.walking < way.walking
                || (!its.farther && way.farther)
                || (its.leave >= way.leave && found.arrival <= arrival)))
    }
}

struct Search<'a> {
    k: &'a TimetableKernel,
    corridor: &'a ExactDeadlineCorridor,
    worth: Worth,
    /// Journeys leave before the first, rides end by the second and journeys by
    /// the third.
    before: u32,
    horizon: u32,
    deadline: f64,
    cap: usize,
    post_ride_transfers: bool,
    labels: Vec<Label>,
    steps: Vec<Step>,
    /// How many labels it may keep, and whether it needed more or was told to
    /// stop.
    limit: usize,
    full: bool,
    stop: Option<fn() -> bool>,
    turns: u32,
    /// The newest label at each stop, first of those that still need time to
    /// change vehicles there, then of those that walked to it.
    newest: Array<u32>,
    /// The walk from each stop and the destination's stop it is, within the
    /// usual walk and beyond it.
    egress: Array<[(f64, u32); 2]>,
    found: Vec<Found>,
    /// The soonest arrival and the latest departure among those found: they
    /// rule out nothing that arrives before or leaves after.
    soonest: f64,
    latest: u32,
    scans: u64,
}

impl Search<'_> {
    /// Whether the search has to give up.
    #[inline]
    fn over(&mut self) -> bool {
        self.turns = self.turns.wrapping_add(1);
        if self.turns.is_multiple_of(256) && self.stop.is_some_and(|stop| stop()) {
            self.full = true;
        }
        self.full
    }

    /// Keep a label unless something is as good.
    fn offer(&mut self, label: Label, step: Step) {
        self.scans += 1;
        let slot = label.stop as usize * 2 + usize::from(!label.changes);
        let ridden = label.rides > 0;
        let worth = self.worth;
        // The way to a first stop is better the shorter it is.
        let covers = |a: Way, b: Way| {
            if ridden {
                worth.covers(a, b)
            } else {
                a.leave <= b.leave && a.walking <= b.walking && a.farther <= b.farther
            }
        };
        let mut previous = NEVER;
        let mut at = self.newest[slot];
        while at != NEVER {
            let other = self.labels[at as usize];
            if other.arrival <= label.arrival && covers(other.way, label.way) {
                return;
            }
            // One with fewer rides stays, whatever comes later.
            if other.rides == label.rides
                && label.arrival <= other.arrival
                && covers(label.way, other.way)
            {
                self.labels[at as usize].dropped = true;
                if previous == NEVER {
                    self.newest[slot] = other.next;
                } else {
                    self.labels[previous as usize].next = other.next;
                }
            } else {
                previous = at;
            }
            at = other.next;
        }
        let arrival = f64::from(label.arrival);
        if ridden && self.beaten(label.way, arrival, label.rides) {
            return;
        }
        if self.labels.len() >= self.limit {
            self.full = true;
            return;
        }
        let id = self.labels.len() as u32;
        self.labels.push(Label {
            next: self.newest[slot],
            ..label
        });
        self.steps.push(step);
        self.newest[slot] = id;
        if !ridden || (step.kind != RIDE && !self.post_ride_transfers) {
            return;
        }
        for (farther, (egress, destination)) in [false, true]
            .into_iter()
            .zip(self.egress[label.stop as usize])
        {
            if egress.is_finite() {
                self.arrive(Found {
                    way: Way {
                        leave: label.way.leave,
                        farther: label.way.farther || farther,
                        walking: label.way.walking + egress,
                    },
                    arrival: arrival + egress,
                    rides: label.rides,
                    destination,
                    label: id,
                    earlier: false,
                });
            }
        }
    }

    /// Whether a journey found rules out one that arrives at `arrival` or
    /// later.
    #[inline(always)]
    fn beaten(&self, way: Way, arrival: f64, rides: u8) -> bool {
        let worth = self.worth;
        arrival.max(worth.soonest) >= self.soonest
            && way.leave.min(worth.latest) <= self.latest
            && self
                .found
                .iter()
                .any(|f| worth.beats(f, way, arrival, rides))
    }

    fn arrive(&mut self, new: Found) {
        if new.arrival > self.deadline || self.beaten(new.way, new.arrival, new.rides) {
            return;
        }
        let worth = self.worth;
        self.found
            .retain(|old| !worth.beats(&new, old.way, old.arrival, old.rides));
        self.found.push(new);
        self.note(&new);
    }

    fn note(&mut self, found: &Found) {
        let worth = self.worth;
        self.soonest = self.soonest.min(found.arrival.max(worth.soonest));
        self.latest = self.latest.max(found.way.leave.min(worth.latest));
    }

    /// Walk on from the labels since `from`.
    fn transfer(&mut self, from: usize, remaining: usize) {
        let k = self.k;
        let identity = &k.query.profile_workspace.identity_transfer_edges;
        for id in from..self.labels.len() {
            if self.over() {
                return;
            }
            let label = self.labels[id];
            if label.dropped {
                continue;
            }
            let stop = label.stop as usize;
            let edges = k.transfer_offset[stop] as usize..k.transfer_offset[stop + 1] as usize;
            for (index, edge) in edges.clone().zip(&k.transfer_edges[edges]) {
                let arrival = label.arrival.saturating_add(edge.duration());
                let until = self.corridor.stop_deadlines[remaining][edge.stop()];
                if arrival >= until {
                    continue;
                }
                let ridden = label.rides > 0;
                let step = Step {
                    parent: id as u32,
                    kind: TRANSFER,
                    duration: edge.duration(),
                    ..self.steps[id]
                };
                let label = Label {
                    stop: edge.stop() as u32,
                    arrival,
                    way: Way {
                        leave: label.way.leave + if ridden { 0 } else { edge.duration() },
                        walking: label.way.walking + f64::from(edge.duration()),
                        ..label.way
                    },
                    changes: ridden && identity.get(index).copied().unwrap_or(false),
                    ..label
                };
                self.offer(label, step);
            }
        }
    }

    /// Take one more ride from the labels since `from`.
    fn ride(&mut self, from: usize, round: usize, runs: &mut Runs) {
        let k = self.k;
        let remaining = self.cap - round;
        // Those who wait, by stop and when they can board.
        let mut waiting: Vec<(u32, Waiting)> = Vec::new();
        for (id, label) in self.labels.iter().enumerate().skip(from) {
            if label.dropped {
                continue;
            }
            let stop = label.stop as usize;
            let mut ready = label.arrival;
            if label.rides > 0 {
                ready = ready.saturating_add(k.minimum_transfer_buffer_seconds);
                if label.changes {
                    if k.forbidden_same_stop[stop] != 0 {
                        continue;
                    }
                    ready = ready.saturating_add(k.same_stop_transfer_minimum[stop]);
                }
            }
            waiting.push((
                label.stop,
                Waiting {
                    ready,
                    label: id as u32,
                },
            ));
        }
        waiting.sort_unstable_by_key(|(stop, w)| (*stop, w.ready, w.label));
        let mask = &self.corridor.run_layers[remaining];
        for (index, group) in waiting
            .chunk_by(|a, b| a.0 == b.0)
            .map(|group| (group[0].0 as usize, group))
        {
            // The last ride from here that leads there in time.
            let until = self.corridor.stop_deadlines[remaining + 1][index].min(self.horizon + 1);
            let ready = group[0].1.ready;
            let events = k.departure_offset[index] as usize..k.departure_offset[index + 1] as usize;
            let events = &k.departure_events[events];
            let first = events.partition_point(|event| event.departure() < ready);
            for event in &events[first..] {
                if event.departure() >= until {
                    break;
                }
                let run = event.run();
                if mask[run] != 0 {
                    runs.touch(run, event.departure());
                }
            }
        }
        let mut offset = 0;
        for group in waiting.chunk_by(|a, b| a.0 == b.0) {
            runs.waiting[group[0].0 as usize] = [offset, group.len() as u32];
            offset += group.len() as u32;
        }
        let mut touched = std::mem::take(&mut runs.touched);
        touched.sort_unstable();
        let mut aboard: Vec<Aboard> = Vec::new();
        for &run in &touched {
            if self.over() {
                return;
            }
            let first = std::mem::replace(&mut runs.first[run as usize], NEVER);
            let run = run as usize;
            let trip = k.calls.run_trip(run);
            let segments = k.run_start[run] as usize..k.run_end[run] as usize;
            let first = k.calls.departing(segments.clone(), first);
            let mut before: Option<calls::Segment> = None;
            aboard.clear();
            for (_, segment) in k.calls.segments(first..segments.end) {
                if segment.departure > self.horizon {
                    break;
                }
                self.scans += 1;
                let deadlines = &self.corridor.stop_deadlines[remaining];
                // The vehicle moves to another stop, where riders may leave.
                if let Some(before) = before.replace(segment)
                    && !segment.gap
                    && before.to != segment.from
                    && segment.departure < deadlines[segment.from as usize]
                {
                    let alight = f64::from(before.sequence) + 0.5;
                    let at = (segment.from, segment.departure, alight);
                    self.alight(&aboard, at, trip, round);
                }
                let [start, count] = runs.waiting[segment.from as usize];
                if segment.can_board && count != 0 {
                    for &(_, w) in &waiting[start as usize..(start + count) as usize] {
                        if w.ready > segment.departure {
                            break;
                        }
                        let label = &self.labels[w.label as usize];
                        let mut way = label.way;
                        if round == 1 {
                            way.leave = segment.departure - way.leave;
                            if way.leave >= self.before {
                                continue;
                            }
                        }
                        let worth = self.worth;
                        if aboard.iter().any(|rider| worth.covers(rider.way, way)) {
                            continue;
                        }
                        aboard.retain(|rider| !worth.covers(way, rider.way));
                        aboard.push(Aboard {
                            way,
                            label: w.label,
                            board: segment.sequence,
                        });
                    }
                }
                if segment.can_alight
                    && segment.arrival <= self.horizon
                    && segment.arrival
                        < self.corridor.stop_deadlines[remaining][segment.to as usize]
                {
                    let at = (segment.to, segment.arrival, f64::from(segment.sequence));
                    self.alight(&aboard, at, trip, round);
                }
            }
        }
        touched.clear();
        runs.touched = touched;
        for group in waiting.chunk_by(|a, b| a.0 == b.0) {
            runs.waiting[group[0].0 as usize] = [0; 2];
        }
    }

    #[inline]
    fn alight(
        &mut self,
        aboard: &[Aboard],
        (stop, arrival, alight): (u32, u32, f64),
        trip: u32,
        round: usize,
    ) {
        for rider in aboard {
            let label = Label {
                stop,
                arrival,
                way: rider.way,
                next: NEVER,
                rides: round as u8,
                changes: true,
                dropped: false,
            };
            let step = Step {
                parent: rider.label,
                kind: RIDE,
                trip,
                board: f64::from(rider.board),
                alight,
                duration: 0,
            };
            self.offer(label, step);
        }
    }

    fn journey(&self, found: &Found) -> TimetableTradeoff {
        let mut chain = Vec::new();
        let mut id = found.label;
        while id != NEVER {
            let step = self.steps[id as usize];
            chain.push((self.labels[id as usize], step));
            id = step.parent;
        }
        chain.reverse();
        let from = |i: usize| {
            i.checked_sub(1)
                .map_or(NO_STATE, |i| chain[i].0.stop as i32)
        };
        let each = |of: &dyn Fn(&Step) -> f64| chain.iter().map(|(_, s)| of(s)).collect::<Vec<_>>();
        TimetableTradeoff {
            departure: f64::from(found.way.leave),
            farther: found.way.farther,
            journey: TimetableParetoAlternative {
                best_arrival: found.arrival,
                best_boardings: u32::from(found.rides),
                best_destination_index: found.destination,
                best_walking_seconds: found.way.walking,
                chain_kinds: chain.iter().map(|(_, s)| u32::from(s.kind)).collect(),
                chain_from_stops: (0..chain.len()).map(from).collect(),
                chain_to_stops: chain.iter().map(|(l, _)| l.stop as i32).collect(),
                chain_trip_or_candidate: chain.iter().map(|(_, s)| s.trip as i32).collect(),
                chain_board_sequences: each(&|s| s.board),
                chain_alight_sequences: each(&|s| s.alight),
                chain_durations: chain.iter().map(|(_, s)| s.duration).collect(),
                chain_arrivals: chain.iter().map(|(l, _)| f64::from(l.arrival)).collect(),
            },
        }
    }
}

/// The runs a round follows, and from when.
struct Runs {
    first: Array<u32>,
    touched: Vec<u32>,
    /// Which of those who wait are at each stop.
    waiting: Array<[u32; 2]>,
}

impl Runs {
    #[inline(always)]
    fn touch(&mut self, run: usize, departure: u32) {
        let first = &mut self.first[run];
        if *first == NEVER {
            self.touched.push(run as u32);
        }
        *first = (*first).min(departure);
    }
}

impl TimetableTradeoffQuery {
    fn reach(&self, usual: bool) -> [usize; 2] {
        if usual {
            [self.usual_origins, self.usual_destinations]
        } else {
            [self.origin_stops.len(), self.destination_stops.len()]
        }
    }

    /// The query, within the usual walk only if `usual`.
    fn scalar(&self, usual: bool, departure: f64, horizon: f64) -> TimetableQueryInput {
        let [a, b] = self.reach(usual);
        TimetableQueryInput {
            origin_stops: self.origin_stops[..a].to_vec(),
            origin_walk_seconds: self.origin_walk_seconds[..a].to_vec(),
            origin_candidate_indices: (0..a as u32).collect(),
            destination_stops: self.destination_stops[..b].to_vec(),
            destination_walk_seconds: self.destination_walk_seconds[..b].to_vec(),
            destination_candidate_indices: (0..b as u32).collect(),
            departure,
            horizon,
            allow_pre_ride_transfers: self.allow_pre_ride_transfers,
            allow_post_ride_transfers: Some(self.allow_post_ride_transfers),
            maximum_boardings: self.maximum_boardings,
        }
    }

    fn arrive_by(&self, usual: bool, earliest: f64, deadline: f64) -> TimetableArriveByQueryInput {
        let [a, b] = self.reach(usual);
        TimetableArriveByQueryInput {
            origin_stops: self.origin_stops[..a].to_vec(),
            origin_walk_seconds: self.origin_walk_seconds[..a].to_vec(),
            origin_candidate_indices: (0..a as u32).collect(),
            destination_stops: self.destination_stops[..b].to_vec(),
            destination_walk_seconds: self.destination_walk_seconds[..b].to_vec(),
            destination_candidate_indices: (0..b as u32).collect(),
            earliest,
            deadline,
            allow_pre_ride_transfers: self.allow_pre_ride_transfers,
            allow_post_ride_transfers: Some(self.allow_post_ride_transfers),
            maximum_boardings: self.maximum_boardings,
        }
    }
}

impl TimetableKernel {
    /// Every journey in a window that is better than each other one in some
    /// way: later to leave, sooner to arrive, fewer rides or less walking.
    pub fn window_tradeoffs(
        &mut self,
        q: &TimetableTradeoffQuery,
    ) -> Result<TimetableTradeoffResult> {
        let mut result = TimetableTradeoffResult {
            complete: true,
            journeys: Vec::new(),
            scans: 0,
            labels: 0,
            searches: 0,
            earliest: f64::NEG_INFINITY,
        };
        // From when to when a journey can be worth taking, and in how many
        // rides. The usual walk tells, or the longer one if it leads nowhere.
        let [usual, all] = [q.reach(true), q.reach(false)];
        if all.contains(&0) {
            return Ok(result);
        }
        let (from, horizon) = match q.window {
            TradeoffWindow::Depart { from, horizon, .. } => (from, horizon),
            TradeoffWindow::Arrive {
                earliest, until, ..
            } => (earliest, until),
        };
        self.validate_scalar(&q.scalar(false, from, horizon))?;
        let near = if usual.contains(&0) {
            None
        } else {
            self.tradeoff_bounds(q, true)?
        };
        let bounds = match near {
            Some(near) => Some(near),
            None if usual != all => self.tradeoff_bounds(q, false)?,
            None => None,
        };
        let Some((bounds, cap)) = bounds else {
            return Ok(result);
        };
        result.earliest = bounds.start;
        if near.is_none() || usual == all {
            self.search_tradeoffs(q, false, bounds, cap, NEVER, &mut result)?;
            return Ok(result);
        }
        // A longer walk is often so much quicker that few journeys which take
        // one are worth offering. They do not need the whole stretch.
        let farther = self.farther_bounds(q, bounds, cap)?;
        self.search_tradeoffs(q, false, farther, cap, NEVER, &mut result)?;
        if farther != bounds && result.complete {
            // Those that leave later are found.
            let found = match q.window {
                TradeoffWindow::Arrive { .. } => farther.start.max(0.).ceil() as u32,
                TradeoffWindow::Depart { .. } => NEVER,
            };
            self.search_tradeoffs(q, true, bounds, cap, found, &mut result)?;
        }
        Ok(result)
    }

    /// Add the journeys within `bounds` that leave before `before` to those
    /// found earlier, and leave out what they beat.
    ///
    /// A long window is searched in equal stretches, the latest first. Everything
    /// found by then leaves later than what follows, so it tells by when the
    /// next stretch has to arrive, and a rider at a stop is compared only with
    /// those who left at about the same time. Its length changes the work, not
    /// what is found: each stretch reads its journeys to their end, so shorter
    /// ones read more, and longer ones compare more.
    fn search_tradeoffs(
        &mut self,
        q: &TimetableTradeoffQuery,
        usual: bool,
        bounds: Bounds,
        cap: usize,
        mut before: u32,
        result: &mut TimetableTradeoffResult,
    ) -> Result<()> {
        // About when the last journey worth offering leaves.
        let last = match q.window {
            TradeoffWindow::Depart { until, .. } => until,
            TradeoffWindow::Arrive { until, .. } => until - (bounds.longest - q.slack),
        };
        let last = last.min(f64::from(before));
        let first = q.window.begin(bounds.start);
        let whole = last - first;
        let length = whole / (whole / (bounds.longest / 4.)).round().max(1.);
        // Whether all ways are as far as each other.
        let same = q.reach(true).contains(&0);
        loop {
            let start = (last.min(f64::from(before)) - length).floor().max(first);
            let mut deadline = bounds.deadline;
            for found in &result.journeys {
                if found.farther && !same {
                    continue;
                }
                // It rules out what leaves by now and arrives after this.
                let arrival = found.journey.best_arrival;
                let last = f64::from(before) - 1.;
                match q.window {
                    TradeoffWindow::Depart { .. } if found.departure >= last => {
                        deadline = deadline.min(arrival + q.slack);
                    }
                    TradeoffWindow::Arrive { from, .. } if found.departure > last + q.slack => {
                        deadline = deadline.min(arrival.max(from));
                    }
                    _ => {}
                }
            }
            let stretch = Bounds {
                start,
                horizon: bounds.horizon.min(deadline),
                deadline,
                ..bounds
            };
            self.search_stretch(q, usual, stretch, cap, before, result)?;
            if !result.complete || start <= first {
                return Ok(());
            }
            before = start as u32;
        }
    }

    fn search_stretch(
        &mut self,
        q: &TimetableTradeoffQuery,
        usual: bool,
        bounds: Bounds,
        cap: usize,
        before: u32,
        result: &mut TimetableTradeoffResult,
    ) -> Result<()> {
        let Bounds {
            start,
            horizon,
            deadline,
            ..
        } = bounds;
        let worth = Worth::new(q.window, q.slack);
        // What leaves later and arrives after this stretch has to neither
        // rules anything out in it nor is ruled out by it.
        let late = deadline.max(worth.soonest);
        let (apart, together): (Vec<_>, Vec<_>) = std::mem::take(&mut result.journeys)
            .into_iter()
            .partition(|found| {
                found.departure >= f64::from(before) && found.journey.best_arrival > late
            });
        let scalar = q.scalar(usual, q.window.begin(start), horizon);
        let corridor = self.window_corridor(&scalar, cap, deadline);
        let mut egress = Array::filled(self.stop_count, [(f64::INFINITY, 0); 2]);
        let ways = scalar.destination_stops.iter();
        let ways = ways.zip(&scalar.destination_walk_seconds);
        for (index, (&stop, &walk)) in ways.enumerate() {
            let [usual, farther] = &mut egress[stop as usize];
            let way = if index < q.usual_destinations {
                usual
            } else if walk < usual.0 {
                farther
            } else {
                continue;
            };
            if walk < way.0 {
                *way = (walk, index as u32);
            }
        }
        let mut search = Search {
            k: self,
            corridor: &corridor,
            worth,
            before,
            horizon: horizon.min(f64::from(EXIT_TIME_MASK)) as u32,
            deadline,
            cap,
            post_ride_transfers: q.allow_post_ride_transfers,
            labels: Vec::new(),
            steps: Vec::new(),
            limit: q
                .maximum_labels
                .unwrap_or(usize::MAX)
                .min(MAX_PARETO_LABELS),
            full: false,
            stop: q.stop,
            turns: 0,
            newest: Array::filled(self.stop_count * 2, NEVER),
            egress,
            found: (0..).zip(&together).map(Found::earlier).collect(),
            soonest: f64::INFINITY,
            latest: 0,
            scans: 0,
        };
        for index in 0..search.found.len() {
            let found = search.found[index];
            search.note(&found);
        }
        let ways = scalar.origin_stops.iter().zip(&scalar.origin_walk_seconds);
        for (index, (&stop, &walk)) in ways.enumerate() {
            let duration = walk.ceil() as u32;
            let arrival = scalar.departure as u32 + duration;
            if arrival < corridor.stop_deadlines[cap][stop as usize] {
                let label = Label {
                    stop,
                    arrival,
                    way: Way {
                        leave: duration,
                        farther: index >= q.usual_origins,
                        walking: f64::from(duration),
                    },
                    next: NEVER,
                    rides: 0,
                    changes: false,
                    dropped: false,
                };
                let step = Step {
                    parent: NEVER,
                    kind: ACCESS,
                    trip: index as u32,
                    board: 0.,
                    alight: 0.,
                    duration,
                };
                search.offer(label, step);
            }
        }
        if q.allow_pre_ride_transfers {
            search.transfer(0, cap);
        }
        let mut runs = Runs {
            first: Array::filled(self.run_count, NEVER),
            touched: Vec::new(),
            waiting: Array::filled(self.stop_count, [0; 2]),
        };
        let mut from = 0;
        for round in 1..=cap {
            let next = search.labels.len();
            search.ride(from, round, &mut runs);
            if search.full || search.labels.len() == next {
                break;
            }
            if round < cap || q.allow_post_ride_transfers {
                search.transfer(next, cap - round);
            }
            from = next;
        }
        let scans = search.scans.min(u64::from(u32::MAX)) as u32;
        result.scans = result.scans.saturating_add(scans);
        result.labels = result.labels.saturating_add(search.labels.len() as u32);
        result.searches += 1;
        if search.full {
            result.complete = false;
            return Ok(());
        }
        let mut together: Vec<_> = together.into_iter().map(Some).collect();
        result.journeys = apart;
        for found in &search.found {
            result.journeys.push(if found.earlier {
                together[found.label as usize].take().unwrap()
            } else {
                search.journey(found)
            });
        }
        result.journeys.sort_by(|a, b| {
            let [x, y] = [&a.journey, &b.journey];
            x.best_arrival
                .total_cmp(&y.best_arrival)
                .then(b.departure.total_cmp(&a.departure))
                .then(x.best_boardings.cmp(&y.best_boardings))
                .then(x.best_walking_seconds.total_cmp(&y.best_walking_seconds))
        });
        Ok(())
    }

    /// The bounds of journeys that take a longer walk than usual: one as slow
    /// as `near` allows may be beaten by the quickest of them.
    fn farther_bounds(
        &mut self,
        q: &TimetableTradeoffQuery,
        near: Bounds,
        cap: usize,
    ) -> Result<Bounds> {
        let cap = Some(cap as u32);
        Ok(match q.window {
            TradeoffWindow::Depart { until, .. } => {
                // Only a quicker one tells more.
                let quickest = (near.deadline - q.slack).min(near.horizon);
                let mut scalar = q.scalar(false, until, quickest.max(until));
                scalar.maximum_boardings = cap;
                let quickest = self.quickest(&scalar)?;
                let slowest = quickest.map_or(near.deadline, |(arrival, _)| arrival + q.slack);
                Bounds {
                    deadline: near.deadline.min(slowest),
                    ..near
                }
            }
            TradeoffWindow::Arrive { from, earliest, .. } => {
                // Only a later one tells more.
                let latest = (near.start + q.slack).max(earliest);
                let mut arrive = q.arrive_by(false, latest.min(from), from);
                arrive.maximum_boardings = cap;
                let latest = self.latest(arrive)?;
                let start = latest.map_or(near.start, |(leave, _)| leave - q.slack);
                Bounds {
                    start: near.start.max(start),
                    ..near
                }
            }
        })
    }

    /// The bounds of the journeys worth offering and the most rides they take.
    /// `None` if there are none.
    fn tradeoff_bounds(
        &mut self,
        q: &TimetableTradeoffQuery,
        usual: bool,
    ) -> Result<Option<(Bounds, usize)>> {
        let limit = MAX_PROFILE_BOARDINGS as u32;
        let (start, horizon, deadline, longest, last) = match q.window {
            TradeoffWindow::Depart {
                from,
                until,
                horizon,
            } => {
                let mut leave = until;
                let mut last = self.quickest(&q.scalar(usual, until, horizon))?;
                if last.is_none() {
                    // Nothing leaves that late: find the last that does.
                    let r = self.route_arrive_by_csa(q.arrive_by(usual, from, horizon))?;
                    if let Some(latest) = r.latest_departure {
                        leave = latest;
                        last = self.quickest(&q.scalar(usual, latest, horizon))?;
                    }
                }
                let Some((arrival, last)) = last else {
                    return Ok(None);
                };
                let deadline = arrival + q.slack;
                (from, horizon, deadline, deadline - leave, last)
            }
            TradeoffWindow::Arrive {
                from,
                until,
                earliest,
            } => {
                let first = self.latest(q.arrive_by(usual, earliest, from))?;
                let start = first.map_or(f64::NEG_INFINITY, |(leave, _)| leave - q.slack);
                let last = match q.maximum_boardings {
                    Some(limit) => limit,
                    None => match self.latest(q.arrive_by(usual, earliest, until))? {
                        Some((_, rides)) => rides.max(first.map_or(1, |(_, rides)| rides)),
                        None => return Ok(None),
                    },
                };
                (start, until, until, from - start, last)
            }
        };
        let rides = match (q.maximum_boardings, q.window) {
            (Some(limit), _) => limit,
            (None, TradeoffWindow::Arrive { .. }) => last + 1,
            (None, TradeoffWindow::Depart { from, .. }) => {
                match self.quickest(&q.scalar(usual, from, horizon))? {
                    Some((_, first)) => first.max(last) + 1,
                    None => return Ok(None),
                }
            }
        };
        let bounds = Bounds {
            start,
            horizon,
            deadline,
            longest,
        };
        Ok(Some((bounds, rides.clamp(1, limit) as usize)))
    }

    /// The latest departure and the fewest rides it takes.
    fn latest(&mut self, q: TimetableArriveByQueryInput) -> Result<Option<(f64, u32)>> {
        let walks = q.allow_pre_ride_transfers || q.allow_post_ride_transfers.unwrap_or(true);
        if let Some(lines) = self.lines_for(walks, 1) {
            let cap = q
                .maximum_boardings
                .map_or(MAX_PROFILE_BOARDINGS, |n| n as usize);
            return Ok(latest::latest_departure(lines, self, &q, cap).0);
        }
        let Some(leave) = self.route_arrive_by_csa(q.clone())?.latest_departure else {
            return Ok(None);
        };
        let mut rides = q.maximum_boardings.unwrap_or(MAX_PROFILE_BOARDINGS as u32);
        if q.maximum_boardings.is_none() {
            let scalar = TimetableQueryInput {
                origin_stops: q.origin_stops.clone(),
                origin_walk_seconds: q.origin_walk_seconds.clone(),
                origin_candidate_indices: q.origin_candidate_indices.clone(),
                destination_stops: q.destination_stops.clone(),
                destination_walk_seconds: q.destination_walk_seconds.clone(),
                destination_candidate_indices: q.destination_candidate_indices.clone(),
                departure: leave,
                horizon: q.deadline,
                allow_pre_ride_transfers: q.allow_pre_ride_transfers,
                allow_post_ride_transfers: q.allow_post_ride_transfers,
                maximum_boardings: None,
            };
            if let Some((_, quickest)) = self.quickest(&scalar)? {
                rides = quickest;
            }
            // Arriving later than the quickest may take fewer.
            while rides > 1 {
                let fewer = TimetableArriveByQueryInput {
                    earliest: leave,
                    maximum_boardings: Some(rides - 1),
                    ..q.clone()
                };
                if self.route_arrive_by_csa(fewer)?.latest_departure.is_none() {
                    break;
                }
                rides -= 1;
            }
        }
        Ok(Some((leave, rides)))
    }

    /// The earliest arrival and its rides.
    fn quickest(&mut self, q: &TimetableQueryInput) -> Result<Option<(f64, u32)>> {
        self.validate_scalar(q)?;
        let walks = q.allow_pre_ride_transfers || q.allow_post_ride_transfers.unwrap_or(true);
        if let Some(lines) = self.lines_for(walks, 1) {
            let cap = q
                .maximum_boardings
                .map_or(MAX_PROFILE_BOARDINGS, |n| n as usize);
            let (_, arrival, rides) = lines.forward(self, q, cap, |best| best);
            return Ok((rides > 0).then_some((arrival, rides as u32)));
        }
        let r = self.route_scalar_csa(q.clone())?;
        Ok(r.best_arrival.zip(r.best_boardings))
    }

    /// Everything that can arrive until `deadline` within `cap` rides.
    fn window_corridor(
        &mut self,
        q: &TimetableQueryInput,
        cap: usize,
        deadline: f64,
    ) -> ExactDeadlineCorridor {
        let after = q.allow_post_ride_transfers.unwrap_or(true);
        if let Some(lines) = self.lines_for(q.allow_pre_ride_transfers || after, 1) {
            return lines.within(self, q, cap, deadline);
        }
        let workspace = &mut self.query.forward_workspace;
        workspace.scalar_identity = None;
        workspace.scalar_runs.fill(0);
        build_forward_run_envelope_csa(
            workspace,
            self.stop_count,
            self.run_count,
            cap,
            &q.origin_stops,
            &q.origin_walk_seconds,
            q.departure,
            deadline,
            q.allow_pre_ride_transfers,
            &self.scan_events,
            &self.scan_times,
            &self.scan_time_offsets,
            &self.scan_time_needs_closure,
            &self.scan_arrivals,
            &self.transfer_offset,
            &self.transfer_edges,
        );
        build_exact_deadline_corridor(
            self.stop_count,
            self.run_count,
            cap,
            true,
            Some(&workspace.run_layers[..cap]),
            &workspace.scalar_runs,
            None,
            &q.destination_stops,
            &q.destination_walk_seconds,
            after,
            q.allow_pre_ride_transfers,
            &self.calls,
            &self.run_start,
            &self.run_end,
            self.scan_events.len(),
            &self.reverse_transfer_offset,
            &self.reverse_transfer_edges,
            &self.exit_event_offset,
            &self.exit_events,
            q.departure,
            deadline,
            f64::INFINITY,
            0.,
            0.,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::lines::tests::{STOPS, random, random_service};
    use super::*;

    /// Leaves, arrives, rides, walks, and walks farther than usual.
    type Trip = (f64, f64, u32, f64, bool);

    /// The same choice of journeys, taken from separate searches at every
    /// moment a rider could leave, within the usual walk and beyond it.
    fn one_by_one(k: &mut TimetableKernel, q: &TimetableTradeoffQuery, cap: u32) -> Vec<Trip> {
        let mut trips = moments(k, q, cap, true);
        trips.extend(moments(k, q, cap, false));
        let (soonest, arrive) = match q.window {
            TradeoffWindow::Depart { .. } => (0., false),
            TradeoffWindow::Arrive { from, .. } => (from, true),
        };
        let credit = |&(leave, arrival, rides, walking, farther): &Trip| {
            [
                -leave,
                arrival.max(soonest),
                f64::from(rides),
                walking,
                f64::from(u8::from(farther)),
            ]
        };
        let all: Vec<_> = trips.iter().map(credit).collect();
        let mut kept = Vec::new();
        for (trip, own) in trips.iter().zip(&all) {
            let beaten = all
                .iter()
                .any(|o| o != own && o.iter().zip(own).all(|(a, b)| *a <= *b + 1e-6));
            let slow = all.iter().any(|o| {
                o[4] <= own[4]
                    && o[0] <= own[0]
                    && o[1] <= own[1]
                    && if arrive {
                        -o[0] > -own[0] + q.slack
                    } else {
                        own[1] > o[1] + q.slack
                    }
            });
            if !beaten && !slow {
                kept.push((-own[0], own[1], trip.2, own[3], trip.4));
            }
        }
        tidy(kept)
    }

    fn moments(
        k: &mut TimetableKernel,
        q: &TimetableTradeoffQuery,
        cap: u32,
        usual: bool,
    ) -> Vec<Trip> {
        let [a, b] = q.reach(usual);
        if a == 0 || b == 0 {
            return Vec::new();
        }
        let (from, until, horizon) = match q.window {
            TradeoffWindow::Depart {
                from,
                until,
                horizon,
            } => (from, until, horizon),
            TradeoffWindow::Arrive {
                until, earliest, ..
            } => (earliest, until, until),
        };
        let mut moments = vec![until];
        let mut stops: Vec<_> = q.origin_stops.iter().map(|&stop| stop as usize).collect();
        let mut walks = q.origin_walk_seconds.clone();
        if q.allow_pre_ride_transfers {
            for index in 0..stops.len() {
                let stop = stops[index];
                let edges = k.transfer_offset[stop] as usize..k.transfer_offset[stop + 1] as usize;
                for edge in &k.transfer_edges[edges] {
                    stops.push(edge.stop());
                    walks.push(walks[index] + f64::from(edge.duration()));
                }
            }
        }
        for (&stop, &walk) in stops.iter().zip(&walks) {
            let events = k.departure_offset[stop] as usize..k.departure_offset[stop + 1] as usize;
            let events = k.departure_events[events].iter();
            moments.extend(events.map(|e| f64::from(e.departure()) - walk));
        }
        moments.retain(|&t| from <= t && t <= until);
        moments.sort_by(f64::total_cmp);
        moments.dedup();
        let mut trips = Vec::new();
        for leave in moments {
            let scalar = q.scalar(usual, leave, horizon);
            let Some(arrival) = k.route_within_limit_csa(&scalar).unwrap().best_arrival else {
                continue;
            };
            let slack = match q.window {
                TradeoffWindow::Depart { .. } => q.slack,
                TradeoffWindow::Arrive { .. } => until - arrival,
            };
            if slack < 0. {
                continue;
            }
            k.query.forward_workspace.scalar_identity = None;
            let r = k
                .route_alternatives_csa(TimetableAlternativeQueryInput {
                    origin_stops: scalar.origin_stops,
                    origin_walk_seconds: scalar.origin_walk_seconds,
                    origin_candidate_indices: scalar.origin_candidate_indices,
                    destination_stops: scalar.destination_stops,
                    destination_walk_seconds: scalar.destination_walk_seconds,
                    destination_candidate_indices: scalar.destination_candidate_indices,
                    departure: leave,
                    horizon,
                    allow_pre_ride_transfers: q.allow_pre_ride_transfers,
                    allow_post_ride_transfers: Some(q.allow_post_ride_transfers),
                    earliest_arrival: arrival,
                    arrival_slack_seconds: slack,
                    best_boardings: cap,
                    maximum_boardings: Some(cap),
                    ranking: None,
                    limit: None,
                })
                .unwrap();
            trips.extend(r.alternatives.unwrap().iter().map(|a| {
                let walking = a.best_walking_seconds;
                (leave, a.best_arrival, a.best_boardings, walking, !usual)
            }));
        }
        trips
    }

    fn tidy(mut trips: Vec<Trip>) -> Vec<Trip> {
        for trip in &mut trips {
            trip.3 = (trip.3 * 1e4).round() / 1e4;
        }
        trips.sort_by(|a, b| a.partial_cmp(b).unwrap());
        trips.dedup();
        trips
    }

    fn check(found: &TimetableTradeoffResult, q: &TimetableTradeoffQuery) -> Vec<Trip> {
        tidy(
            found
                .journeys
                .iter()
                .map(|t| {
                    let j = &t.journey;
                    let (mut leave, mut arrival) = (t.departure, j.best_arrival);
                    match q.window {
                        TradeoffWindow::Depart { until, .. } => leave = leave.min(until),
                        TradeoffWindow::Arrive { from, .. } => arrival = arrival.max(from),
                    }
                    assert_eq!(j.chain_kinds[0], u32::from(ACCESS));
                    let rides = j.chain_kinds.iter().filter(|&&kind| kind == 2).count();
                    assert_eq!(rides as u32, j.best_boardings);
                    let walking = j.best_walking_seconds;
                    (leave, arrival, j.best_boardings, walking, t.farther)
                })
                .collect(),
        )
    }

    /// One search finds what separate ones at every moment do.
    #[test]
    fn a_window_holds_the_best_of_every_moment() {
        let mut state = 4_242;
        let (mut journeys, mut several, mut stopped, mut searches) = (0, 0, 0, 0);
        for seed in 1..=4 {
            let mut k = random_service(seed, 20_000).0;
            let mut plain = k.fork(None);
            plain.lines = Arc::default();
            for request in 0..60 {
                // The way to the first stop takes whole seconds.
                let mut some = |parts: u32| -> (Vec<u32>, Vec<f64>) {
                    (0..1 + random(&mut state, 4))
                        .map(|_| {
                            let walk = f64::from(random(&mut state, 600 * parts));
                            let walk = walk / f64::from(parts);
                            (random(&mut state, STOPS), walk)
                        })
                        .unzip()
                };
                let (origin_stops, origin_walk_seconds) = some(1);
                let (destination_stops, destination_walk_seconds) = some(4);
                let cap = 1 + random(&mut state, 4);
                let mut usual = |stops: &[u32]| match random(&mut state, 2) {
                    0 => stops.len(),
                    _ => random(&mut state, stops.len() as u32 + 1) as usize,
                };
                let (usual_origins, usual_destinations) =
                    (usual(&origin_stops), usual(&destination_stops));
                let from = f64::from(3000 + random(&mut state, 16_000));
                let until = from + f64::from(random(&mut state, 1500 << (request % 4)));
                let mut q = TimetableTradeoffQuery {
                    usual_origins,
                    usual_destinations,
                    origin_stops,
                    origin_walk_seconds,
                    destination_stops,
                    destination_walk_seconds,
                    window: if request % 2 == 0 {
                        TradeoffWindow::Depart {
                            from,
                            until,
                            horizon: until + 9000.,
                        }
                    } else {
                        TradeoffWindow::Arrive {
                            from,
                            until,
                            earliest: (from - 6000.).max(0.),
                        }
                    },
                    slack: f64::from(random(&mut state, 3) * 600),
                    maximum_boardings: Some(cap),
                    allow_pre_ride_transfers: request % 6 >= 4,
                    allow_post_ride_transfers: request % 6 >= 4,
                    maximum_labels: None,
                    stop: None,
                };
                let expected = one_by_one(&mut plain, &q, cap);
                for k in [&mut k, &mut plain] {
                    let found = check(&k.window_tradeoffs(&q).unwrap(), &q);
                    assert_eq!(
                        found, expected,
                        "service {seed}, request {request}, {:?}, slack {}, cap {cap}",
                        q.window, q.slack
                    );
                }
                journeys += expected.len();
                several += usize::from(expected.len() > 2);
                // With room for fewer labels, the search says that it stopped.
                let all = k.window_tradeoffs(&q).unwrap();
                for limit in [
                    0,
                    1,
                    all.labels / 3,
                    all.labels.saturating_sub(1),
                    all.labels,
                ] {
                    q.maximum_labels = Some(limit as usize);
                    let some = k.window_tradeoffs(&q).unwrap();
                    if some.complete {
                        assert_eq!(check(&some, &q), expected);
                    } else {
                        stopped += 1;
                    }
                    assert!(some.complete || limit < all.labels);
                    assert!(some.labels <= 2 * limit * some.searches);
                    searches += u32::from(some.searches > 2);
                }
                q.maximum_labels = None;
                q.stop = Some(|| true);
                let some = k.window_tradeoffs(&q).unwrap();
                assert!(!some.complete || check(&some, &q) == expected);
                q.stop = None;
                // Without a limit, the bounds decide how many rides to take.
                q.maximum_boardings = None;
                let found = check(&k.window_tradeoffs(&q).unwrap(), &q);
                assert_eq!(found, check(&plain.window_tradeoffs(&q).unwrap(), &q));
            }
        }
        assert!(journeys > 300 && several > 50, "{journeys} {several}");
        assert!(stopped > 200 && searches > 100, "{stopped} {searches}");
    }
}
