//! Gate-aware bicycle hierarchy. Contract clock-stable movements, retain
//! competing costs and arrival times only on the approach to a dated gate.
use super::*;

pub(super) struct Gate {
    pub input: u32,
    pub from: u32,
    pub original_from: u32,
    pub scope: u32,
}
type CompactMap<V> = HashMap<u32, V, BuildHasherDefault<crate::IntegerHasher>>;
/// Settled labels one dated movement search may hold.
const SEARCHED_LABELS: usize = 16_000_000;
/// Extra charges per metre that bound a binding distance limit, as multiples
/// of the least price per metre in reach. Each gives a valid bound, and which
/// is best varies from route to route.
const METER_CHARGES: [f64; 4] = [1., 2., 4., 8.];

/// Elapsed seconds in heap order.
#[derive(PartialEq)]
struct Earliest(f64);
impl Eq for Earliest {}
impl PartialOrd for Earliest {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Earliest {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

struct Path {
    seconds: f64,
    excess: f64,
    meters: f64,
    scope: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Label {
    pub elapsed: f64,
    pub excess: f64,
    pub meters: f64,
    pub scope: u32,
    seed: u32,
    state: u32,
    trail: u32,
}

// Movement searches already have a label per state. Consult those labels
// at terminal states directly instead of reindexing the entire search and
// allocating a vector per visited state just to inspect its endpoints.
enum TerminalLabels<'a> {
    Ranked(&'a CompactMap<Vec<Label>>),
    States(&'a CompactMap<Label>),
    Single(u32, &'a Label),
}

impl TerminalLabels<'_> {
    fn at(&self, state: u32, ranks: &[u32]) -> Option<&[Label]> {
        match self {
            Self::Ranked(values) => values.get(&ranks[state as usize]).map(Vec::as_slice),
            Self::States(values) => values.get(&state).map(std::slice::from_ref),
            Self::Single(id, label) => (*id == state).then_some(std::slice::from_ref(*label)),
        }
    }
}

struct Trail {
    enabled: bool,
    legs: Vec<(u32, u32)>,
}
impl Trail {
    fn step(&mut self, parent: u32, step: u32) -> u32 {
        if !self.enabled {
            return NONE;
        }
        let id = self.legs.len() as u32;
        self.legs.push((parent, step));
        id
    }

    fn movements(&self, mut trail: u32, reversed: bool) -> Vec<u32> {
        let mut movements = Vec::new();
        while trail != NONE {
            let (parent, movement) = self.legs[trail as usize];
            movements.push(movement);
            trail = parent;
        }
        if !reversed {
            movements.reverse();
        }
        movements
    }
}

#[derive(Clone, Copy)]
struct Ending {
    value: (f64, f64),
    label: Option<Label>,
    seed: u32,
    terminal: u32,
}
impl Default for Ending {
    fn default() -> Self {
        Self {
            value: (f64::INFINITY, f64::INFINITY),
            label: None,
            seed: NONE,
            terminal: NONE,
        }
    }
}

pub(super) struct PointWitness {
    pub cost: f64,
    pub elapsed: f64,
    pub origin: usize,
    pub destination: usize,
    // Forward state after the first partial edge, or reverse state before
    // the final partial edge. Direct partials have neither state.
    pub seed_state: Option<u32>,
    pub steps: Vec<u32>,
}

/// The states a point query can still use, and lower bounds on what each adds
/// to a journey. A state counts only if an ending through it can keep to the
/// price ceiling and the distance limit.
pub(super) struct Nearby {
    /// One more than each rank's place in the bounds. Zero is out of reach.
    places: Vec<u32>,
    /// Metres still needed to an ending, or nothing when the limit cannot bind.
    meters: Vec<f64>,
    /// The least price of an ending that crosses a dated gate or terminal.
    through_gates: Vec<f64>,
    priced: Vec<Priced>,
}

impl Nearby {
    fn place(&self, rank: usize) -> Option<usize> {
        (self.places[rank] as usize).checked_sub(1)
    }
}

/// The least price plus `per_meter` for each metre of an ending from each
/// place. An ending within the distance limit costs at least that, less
/// `per_meter` for each metre the limit still allows after the label.
struct Priced {
    per_meter: f64,
    remaining: Vec<f64>,
    /// The same for endings that cross a dated gate or terminal.
    through_gates: Vec<f64>,
}

/// A movement that leads on from the place `from`.
#[derive(Clone, Copy)]
struct Onward {
    from: u32,
    price: f64,
    meters: f64,
}

/// The movements between places, by the place each leads to.
struct Surroundings {
    places: Vec<u32>,
    /// The least metres from the start to each place.
    reached: Vec<f64>,
    offsets: Vec<u32>,
    onward: Vec<Onward>,
}

impl Surroundings {
    /// The least of `cost` from each place to an ending, given what the
    /// endings themselves cost, rounded down. Places that `skip` rules out
    /// lead nowhere.
    fn back(
        &self,
        ranks: &[u32],
        endings: impl IntoIterator<Item = (u32, f64)>,
        cost: impl Fn(&Onward) -> f64,
        skip: impl Fn(usize, f64) -> bool,
    ) -> Vec<f64> {
        let mut least = vec![f64::INFINITY; self.reached.len()];
        let mut queue = std::collections::BinaryHeap::new();
        let offer = |least: &mut [f64],
                     queue: &mut std::collections::BinaryHeap<_>,
                     place: u32,
                     value: f64| {
            let known = &mut least[place as usize];
            if value < *known && !skip(place as usize, value) {
                *known = value;
                queue.push(std::cmp::Reverse((Earliest(value), place)));
            }
        };
        for (state, value) in endings {
            if let Some(place) = self.places[ranks[state as usize] as usize].checked_sub(1) {
                offer(&mut least, &mut queue, place, value);
            }
        }
        while let Some(std::cmp::Reverse((Earliest(value), place))) = queue.pop() {
            let place = place as usize;
            if value > least[place] {
                continue;
            }
            for onward in
                &self.onward[self.offsets[place] as usize..self.offsets[place + 1] as usize]
            {
                offer(&mut least, &mut queue, onward.from, value + cost(onward));
            }
        }
        for value in &mut least {
            *value *= 1. - 1e-9;
        }
        least
    }
}

type ReverseMovements = (Vec<u32>, Vec<u32>);

/// Query-specific indexes shared by the candidate and exact passes.
struct MovementIndex<'a> {
    crossing: CompactMap<Vec<usize>>,
    reverse: Option<&'a ReverseMovements>,
    targets: HashSet<u32>,
}

/// One run of the movement search.
#[derive(Clone, Copy)]
struct Pass {
    /// Labels are compared without their clocks. Every ending found is a
    /// legal route, but not necessarily the cheapest.
    clockless: bool,
    /// The price of a legal ending, if one is known.
    incumbent: f64,
    /// Labels the run may settle.
    labels: usize,
}

/// What one run of the movement search found.
struct Searched {
    found: Found,
    /// Whether the endings are the cheapest ones.
    exact: bool,
    settled: usize,
}

type GateRoots = Vec<(u32, Label)>;
type TerminalCosts = Vec<(f64, f64)>;
type Found = (GateRoots, TerminalCosts, Option<PointWitness>);

#[derive(Clone, Copy)]
pub(super) enum StartTime<'a> {
    Seconds(&'a [f64]),
    FromPrice(f64),
}

pub(super) struct Query<'a> {
    /// Arrival bounds and exact searches traverse the same movement graph.
    /// Keep its inverse only for this query, across all of its passes.
    pub reverse: &'a std::cell::OnceCell<ReverseMovements>,
    pub kernel: &'a BikeKernel,
    pub movements: &'a MovementGraph,
    pub hierarchy: &'a Hierarchy,
    pub starts: &'a Attachment,
    pub ends: &'a SurfaceEnds,
    pub target_nodes: &'a [u32],
    pub options: BikeOptions,
    pub clock: Option<BikeClock>,
    pub rate: f64,
    pub cap: f64,
    pub horizon: f64,
    pub distance_limit: f64,
    pub maximum_speed: f64,
    pub permissions: &'a HashMap<u32, u32>,
    pub lower_start: StartTime<'a>,
    pub lower_start_price: &'a [f64],
    pub lower_remaining: &'a [f64],
    /// Bounds that only the search for a point witness uses.
    pub nearby: Option<&'a Nearby>,
    pub steady: &'a [bool],
    pub reversed: bool,
    pub continuation: Option<&'a BikeContinuation>,
}

impl Query<'_> {
    /// Surface searches already have elapsed-time bounds. A point search
    /// can reuse its price sweep instead of customizing a second hierarchy.
    /// Each permitted edge costs at most max_rate per second. Walking costs
    /// one and waiting costs at most one, both covered by max_rate >= 1.
    /// A lower bound on price divided by that rate therefore never exceeds
    /// the elapsed time of any feasible prefix, in either search direction.
    pub(super) fn earliest_entry(&self, from: usize) -> f64 {
        match self.lower_start {
            StartTime::Seconds(time) => time[from],
            StartTime::FromPrice(max_rate) => self.lower_start_price[from] / max_rate,
        }
    }

    /// Whether the distance limit can bind inside the horizon.
    pub(super) fn constrained(&self) -> bool {
        self.distance_limit < self.horizon * self.maximum_speed
    }

    /// The least `price` per unit of price plus `meters` per metre that each
    /// target state still adds to reach an ending, counted as `finish` and
    /// `finish_arrival` count them. Every variant of a target node starts
    /// from that node's least terminal.
    fn terminal_seeds(&self, price: f64, meters: f64) -> Vec<(u32, f64)> {
        let graph = self.kernel.graph();
        let mut seeds = Vec::new();
        for &node in self.target_nodes {
            let first = self.ends.offsets[node as usize] as usize;
            let end = self.ends.offsets[node as usize + 1] as usize;
            let least = self.ends.entries[first..end]
                .iter()
                .map(|terminal| {
                    let attachment = &self.ends.attachments[terminal.target as usize];
                    let candidate = attachment.candidate(&graph, terminal.index());
                    let per_meter = self.kernel.metric(candidate.edge, self.options).1;
                    let (cost, length) = if self.reversed {
                        (
                            candidate.walk_seconds + candidate.drive_meters * per_meter,
                            candidate.walk_meters + candidate.drive_meters,
                        )
                    } else {
                        let walk = attachment.candidates[terminal.index()].walk_meters;
                        if terminal.zero() {
                            (terminal.walk_seconds, walk)
                        } else {
                            (
                                terminal.walk_seconds + candidate.drive_meters * per_meter,
                                walk + candidate.drive_meters,
                            )
                        }
                    };
                    price * cost + meters * length
                })
                .fold(f64::INFINITY, f64::min);
            if least.is_finite() {
                seeds.extend(
                    self.movements
                        .states
                        .variants(node)
                        .map(|state| (state, least)),
                );
            }
        }
        seeds
    }

    /// The least price of an ending through `label` at `rank` that crosses a
    /// dated gate or a dated terminal.
    fn through_gates(&self, label: &Label, rank: usize) -> f64 {
        let price = self.rate * label.elapsed + label.excess;
        let Some(nearby) = self.nearby else {
            return price;
        };
        let Some(place) = nearby.place(rank) else {
            return f64::INFINITY;
        };
        let unused = self.distance_limit - label.meters;
        nearby
            .priced
            .iter()
            .fold(price + nearby.through_gates[place], |least, bound| {
                least.max(price + bound.through_gates[place] - bound.per_meter * unused)
            })
    }

    /// Whether every ending from `rank` exceeds the distance limit.
    fn too_far(&self, rank: usize, meters: f64) -> bool {
        let remaining = self.nearby.map_or(0., |nearby| {
            nearby.place(rank).map_or(f64::INFINITY, |place| {
                nearby.meters.get(place).copied().unwrap_or(0.)
            })
        });
        meters + remaining > self.distance_limit
    }

    fn direct(&self, input: u32, masks: &SurfaceMasks) -> Option<Path> {
        if input == NONE || !self.steady[input as usize] {
            return None;
        }
        let road = self.movements.roads[input as usize];
        if !self.kernel.allowed_edge(road, self.options) {
            return None;
        }
        let scope = if self.kernel.attributes[road as usize] & (1 << 22) != 0 {
            let component = self.kernel.destination_components[self.kernel.source(road) as usize];
            self.permissions.get(&component).copied().unwrap_or(0)
        } else {
            masks.all
        };
        if scope == 0 {
            return None;
        }
        let meters = self.kernel.distances[road as usize] as f64 / 100.;
        let (seconds, price) = self.kernel.metric(road, self.options);
        Some(Path {
            seconds: seconds * meters,
            meters,
            excess: ((price - self.rate * seconds) * meters).max(0.),
            scope,
        })
    }

    fn put_label(
        &self,
        labels: &mut Vec<Label>,
        mut candidate: Label,
        masks: &mut SurfaceMasks,
    ) -> bool {
        for prior in labels.iter_mut() {
            if prior.elapsed <= candidate.elapsed
                && prior.excess <= candidate.excess
                && (!self.constrained() || prior.meters <= candidate.meters)
            {
                candidate.scope = masks.subtract(candidate.scope, prior.scope);
            } else if candidate.elapsed <= prior.elapsed
                && candidate.excess <= prior.excess
                && (!self.constrained() || candidate.meters <= prior.meters)
            {
                prior.scope = masks.subtract(prior.scope, candidate.scope);
            }
            if candidate.scope == 0 {
                break;
            }
        }
        labels.retain(|label| label.scope != 0);
        if candidate.scope != 0 {
            labels.push(candidate);
            true
        } else {
            false
        }
    }

    pub(super) fn initial(&self, masks: &mut SurfaceMasks) -> Result<Vec<(u32, Label)>, String> {
        let mut sources = Vec::new();
        let roads = self.kernel.graph();
        for i in 0..self.starts.candidates.len() {
            let candidate = self.starts.candidate(&roads, i);
            let (seconds, price) = self.kernel.metric(candidate.edge, self.options);
            if self.reversed {
                for id in self.movements.states.variants(candidate.node) {
                    let state = self.movements.states.state(id);
                    let latest = -candidate.walk_seconds - candidate.drive_meters * seconds;
                    let entry = if candidate.drive_meters <= 1e-7 {
                        Some(latest)
                    } else {
                        self.kernel.latest_arrival_movement(
                            &self.movements.states.turns[state.turns as usize],
                            (state.incoming != NONE).then_some(state.incoming),
                            state.node,
                            candidate.edge,
                            None,
                            self.clock,
                            latest,
                            -self.horizon,
                        )?
                    };
                    if let Some(entry) = entry {
                        sources.push((
                            id,
                            Label {
                                elapsed: -entry,
                                excess: candidate.walk_seconds * (1. - self.rate)
                                    + candidate.drive_meters
                                        * (price - self.rate * seconds).max(0.),
                                meters: candidate.walk_meters + candidate.drive_meters,
                                scope: masks.all,
                                seed: i as u32,
                                state: id,
                                trail: NONE,
                            },
                        ));
                    }
                }
                continue;
            }
            for (departure, turns) in self
                .kernel
                .start_movements(
                    &candidate,
                    candidate.drive_meters,
                    self.continuation,
                    self.clock,
                    MovementPolicy::Wait,
                    true,
                )?
                .into_iter()
            {
                let incoming = if candidate.drive_meters > 1e-7 {
                    incoming_state(self.kernel, candidate.edge)
                } else {
                    self.continuation
                        .filter(|c| same_point(c.road, candidate.road))
                        .and_then(|c| c.incoming)
                        .map_or(NONE, |edge| incoming_state(self.kernel, edge))
                };
                let state = state_id(&self.movements.states, candidate.node, incoming, &turns);
                sources.push((
                    state,
                    Label {
                        elapsed: departure + candidate.drive_meters * seconds,
                        excess: candidate.walk_seconds * (1. - self.rate)
                            + candidate.drive_meters * (price - self.rate * seconds).max(0.),
                        meters: candidate.walk_meters + candidate.drive_meters,
                        scope: masks.all,
                        seed: i as u32,
                        state,
                        trail: NONE,
                    },
                ));
            }
        }
        Ok(sources)
    }

    /// Each cell's cheapest ending, or with `earliest` its earliest one.
    fn finish(
        &self,
        values: TerminalLabels<'_>,
        masks: &SurfaceMasks,
        earliest: bool,
    ) -> Result<Vec<Ending>, String> {
        if self.reversed {
            return self.finish_arrival(values, masks, earliest);
        }
        let graph = self.kernel.graph();
        let mut results = vec![Ending::default(); self.ends.attachments.len()];
        let mut improve =
            |cell: usize, cost: f64, elapsed, meters, label: Option<Label>, seed, terminal| {
                let (best, value) = results[cell].value;
                if (if earliest {
                    elapsed < value
                } else {
                    cost < best
                }) && cost <= self.cap * (1. + 1e-8)
                    && meters <= self.distance_limit
                {
                    results[cell] = Ending {
                        value: (cost, elapsed),
                        label,
                        seed,
                        terminal,
                    };
                }
            };
        for &(cell, i, j) in &self.ends.direct {
            let a = self.starts.candidate(&graph, i);
            let b = self.ends.attachments[cell].candidate(&graph, j);
            if b.fraction < a.fraction {
                continue;
            }
            let meters =
                (b.fraction - a.fraction) * self.kernel.distances[a.edge as usize] as f64 / 100.;
            let (seconds, price) = self.kernel.metric(a.edge, self.options);
            if let Some((departure, _)) = self
                .kernel
                .start_movements(
                    &a,
                    meters,
                    self.continuation,
                    self.clock,
                    MovementPolicy::Wait,
                    false,
                )?
                .first
            {
                improve(
                    cell,
                    a.walk_seconds
                        + b.walk_seconds
                        + price * meters
                        + self.rate * (departure - a.walk_seconds),
                    departure + seconds * meters + b.walk_seconds,
                    a.walk_meters + b.walk_meters + meters,
                    None,
                    i as u32,
                    j as u32,
                );
            }
        }
        for &node in self.target_nodes {
            let first = self.ends.offsets[node as usize] as usize;
            let end = self.ends.offsets[node as usize + 1] as usize;
            for state in self.movements.states.variants(node) {
                let Some(labels) = values.at(state, &self.hierarchy.graph.rank) else {
                    continue;
                };
                let state = self.movements.states.state(state);
                let incoming = (state.incoming != NONE).then_some(state.incoming);
                let history = &self.movements.states.turns[state.turns as usize];
                for terminal in &self.ends.entries[first..end] {
                    let cell = terminal.target as usize;
                    let walk = self.ends.attachments[cell].candidates[terminal.index()].walk_meters;
                    for label in labels {
                        if !masks.contains(label.scope, self.ends.groups[cell]) {
                            continue;
                        }
                        if terminal.zero() {
                            improve(
                                cell,
                                self.rate * label.elapsed + label.excess + terminal.walk_seconds,
                                label.elapsed + terminal.walk_seconds,
                                label.meters + walk,
                                Some(*label),
                                label.seed,
                                terminal.index() as u32,
                            );
                        } else {
                            let candidate =
                                self.ends.attachments[cell].candidate(&graph, terminal.index());
                            let Some((departure, _)) = self
                                .kernel
                                .movements(
                                    history,
                                    incoming,
                                    node,
                                    candidate.edge,
                                    self.clock,
                                    label.elapsed,
                                    MovementPolicy::Wait,
                                    false,
                                )?
                                .first
                            else {
                                continue;
                            };
                            let (seconds, price) = self.kernel.metric(candidate.edge, self.options);
                            improve(
                                cell,
                                self.rate * departure
                                    + label.excess
                                    + price * candidate.drive_meters
                                    + terminal.walk_seconds,
                                departure
                                    + seconds * candidate.drive_meters
                                    + terminal.walk_seconds,
                                label.meters + candidate.drive_meters + walk,
                                Some(*label),
                                label.seed,
                                terminal.index() as u32,
                            );
                        }
                    }
                }
            }
        }
        Ok(results)
    }

    /// Each cell's cheapest ending, or with `earliest` its earliest one.
    fn finish_arrival(
        &self,
        values: TerminalLabels<'_>,
        masks: &SurfaceMasks,
        earliest: bool,
    ) -> Result<Vec<Ending>, String> {
        let graph = self.kernel.graph();
        let mut results = vec![Ending::default(); self.ends.attachments.len()];
        let mut improve =
            |cell: usize, cost: f64, elapsed, meters, label: Option<Label>, seed, terminal| {
                let (best, value) = results[cell].value;
                if cost <= self.cap * (1. + 1e-8)
                    && (if earliest {
                        elapsed < value
                    } else {
                        cost < best
                    })
                    && elapsed <= self.horizon
                    && meters <= self.distance_limit
                {
                    results[cell] = Ending {
                        value: (cost, elapsed),
                        label,
                        seed,
                        terminal,
                    };
                }
            };
        for &(cell, end, start) in &self.ends.direct {
            let a = self.ends.attachments[cell].candidate(&graph, start);
            let b = self.starts.candidate(&graph, end);
            if a.fraction > b.fraction {
                continue;
            }
            let meters =
                (b.fraction - a.fraction) * self.kernel.distances[a.edge as usize] as f64 / 100.;
            let (seconds, price) = self.kernel.metric(a.edge, self.options);
            let latest = -b.walk_seconds - meters * seconds;
            let entry = if meters <= 1e-7 {
                Some(latest)
            } else {
                self.kernel.latest_arrival_movement(
                    &TurnState::new(),
                    None,
                    self.kernel.source(a.edge),
                    a.edge,
                    None,
                    self.clock,
                    latest,
                    -self.horizon + a.walk_seconds,
                )?
            };
            if let Some(entry) = entry {
                improve(
                    cell,
                    a.walk_seconds
                        + b.walk_seconds
                        + meters * price
                        + (latest - entry).max(0.) * self.rate,
                    -entry + a.walk_seconds,
                    a.walk_meters + b.walk_meters + meters,
                    None,
                    end as u32,
                    start as u32,
                );
            }
        }
        for &node in self.target_nodes {
            let start = self.ends.offsets[node as usize] as usize;
            let end = self.ends.offsets[node as usize + 1] as usize;
            for terminal in &self.ends.entries[start..end] {
                let cell = terminal.target as usize;
                let a = self.ends.attachments[cell].candidate(&graph, terminal.index());
                let incoming = if a.drive_meters <= 1e-7 {
                    NONE
                } else {
                    incoming_state(self.kernel, a.edge)
                };
                let id = state_id(
                    &self.movements.states,
                    node,
                    incoming,
                    &self.movements.states.turns[0],
                );
                let Some(labels) = values.at(id, &self.hierarchy.graph.rank) else {
                    continue;
                };
                let (seconds, price) = self.kernel.metric(a.edge, self.options);
                for label in labels {
                    if !masks.contains(label.scope, self.ends.groups[cell]) {
                        continue;
                    }
                    let latest = -label.elapsed - a.drive_meters * seconds;
                    let entry = if a.drive_meters <= 1e-7 {
                        Some(latest)
                    } else {
                        self.kernel.latest_arrival_movement(
                            &TurnState::new(),
                            None,
                            self.kernel.source(a.edge),
                            a.edge,
                            Some(&self.movements.states.turns[0]),
                            self.clock,
                            latest,
                            -self.horizon + a.walk_seconds,
                        )?
                    };
                    if let Some(entry) = entry {
                        improve(
                            cell,
                            self.rate * label.elapsed
                                + label.excess
                                + a.walk_seconds
                                + a.drive_meters * price
                                + (latest - entry).max(0.) * self.rate,
                            -entry + a.walk_seconds,
                            label.meters + a.walk_meters + a.drive_meters,
                            Some(*label),
                            label.seed,
                            terminal.index() as u32,
                        );
                    }
                }
            }
        }
        Ok(results)
    }

    #[cfg(any(feature = "standalone", test))]
    pub fn run(
        &self,
        gates: &[Gate],
        final_remaining: &[f64],
        masks: &mut SurfaceMasks,
    ) -> Result<(GateRoots, TerminalCosts), String> {
        self.search(gates, final_remaining, masks, false)
            .map(|(roots, values, _)| (roots, values))
    }

    pub fn point(
        &self,
        gates: &[Gate],
        final_remaining: &[f64],
        masks: &mut SurfaceMasks,
    ) -> Result<Option<PointWitness>, String> {
        self.search(gates, final_remaining, masks, true)
            .map(|(_, _, point)| point)
    }

    /// Movements by head state, for searches that walk the movement graph
    /// backwards from an arrival. Tails are found in the forward offsets.
    fn reverse_movements(&self) -> &ReverseMovements {
        self.reverse.get_or_init(|| {
            let input = &self.movements.input;
            // Accumulate end offsets, then fill back to front. Each cursor
            // finishes at its start offset and ties stay in input order.
            let mut first = vec![0u32; input.first_out.len()];
            for &head in &input.head {
                first[head as usize] += 1;
            }
            for i in 1..first.len() {
                first[i] += first[i - 1];
            }
            let mut movements = vec![0u32; input.head.len()];
            for (movement, &head) in input.head.iter().enumerate().rev() {
                let next = &mut first[head as usize];
                *next -= 1;
                movements[*next as usize] = movement as u32;
            }
            (first, movements)
        })
    }

    /// Movements one search step crosses from `state`, with the state each
    /// reaches: heads forwards, tails backwards.
    fn steps(&self, reverse: Option<&ReverseMovements>, state: u32, steps: &mut Vec<(u32, u32)>) {
        let input = &self.movements.input;
        steps.clear();
        if let Some((first, movements)) = reverse {
            steps.extend(
                movements[first[state as usize] as usize..first[state as usize + 1] as usize]
                    .iter()
                    .map(|&movement| {
                        let tail = input
                            .first_out
                            .partition_point(|&offset| offset <= movement)
                            - 1;
                        (movement, tail as u32)
                    }),
            );
        } else {
            steps.extend(
                (input.first_out[state as usize]..input.first_out[state as usize + 1])
                    .map(|movement| (movement, input.head[movement as usize])),
            );
        }
    }

    /// The earliest arrival, or for an arrival query the latest departure,
    /// over the movements open to one permission group. Every dated movement
    /// is taken at its actual time, waiting where it must, so each path found
    /// is legal for the group's cells and its price bounds their optimum.
    /// Without `by_price`, each cell reports its earliest legal ending; an
    /// ending later than the horizon, or none, proves the cell unreachable in
    /// time when the distance limit cannot bind (a faster prefix may use
    /// distance a slower one would save).
    /// With `by_price`, each state keeps its cheapest prefix instead. Waiting
    /// can reorder prices, so that search is not exhaustive, but every path it
    /// finds is legal and its price is often far below the fastest path's.
    /// An arrival query walks movements backwards through `reverse`, which
    /// `reverse_movements` builds once per query.
    #[cfg(any(feature = "standalone", test))]
    pub(super) fn earliest(
        &self,
        masks: &mut SurfaceMasks,
        group: usize,
        by_price: bool,
    ) -> Result<Vec<(f64, f64)>, String> {
        self.movement_bounds(masks, group, by_price, None)
    }

    /// Point queries only need an upper bound. The exact search below
    /// still decides the path, including waits and the distance budget.
    pub(super) fn point_bound(&self, masks: &mut SurfaceMasks) -> Result<f64, String> {
        debug_assert_eq!(self.ends.attachments.len(), 1);
        let bounds = self.movement_bounds(masks, 0, true, Some(self.lower_remaining))?;
        Ok(bounds[0].0)
    }

    fn movement_bounds(
        &self,
        masks: &mut SurfaceMasks,
        group: usize,
        by_price: bool,
        remaining: Option<&[f64]>,
    ) -> Result<Vec<(f64, f64)>, String> {
        let key = |label: &Label| {
            if by_price {
                self.rate * label.elapsed + label.excess
            } else {
                label.elapsed
            }
        };
        // For a single destination, rank by the optimistic total price.
        // A legal ending can tighten the bound, never certify the answer.
        // Surface searches still visit every reachable destination.
        let priority = |state: u32, label: &Label| {
            key(label)
                + remaining.map_or(0., |costs| {
                    self.rate * costs[self.hierarchy.graph.rank[state as usize] as usize]
                })
        };
        let reverse = self.reversed.then(|| self.reverse_movements());
        let mut best = CompactMap::<Label>::default();
        let mut queue = std::collections::BinaryHeap::new();
        let mut order = 0u32;
        let mut offer = |best: &mut CompactMap<Label>,
                         queue: &mut std::collections::BinaryHeap<_>,
                         state: u32,
                         label: Label| {
            if label.elapsed > self.horizon
                || label.meters > self.distance_limit
                || best
                    .get(&state)
                    .is_some_and(|known| key(known) <= key(&label))
            {
                return;
            }
            best.insert(state, label);
            order += 1;
            queue.push(std::cmp::Reverse((
                Earliest(priority(state, &label)),
                order,
                state,
            )));
        };
        for (state, label) in self.initial(masks)? {
            offer(&mut best, &mut queue, state, label);
        }
        let mut steps = Vec::new();
        let mut upper = (f64::INFINITY, f64::INFINITY);
        while let Some(std::cmp::Reverse((Earliest(settled), _, state))) = queue.pop() {
            let label = best[&state];
            if priority(state, &label) < settled {
                continue;
            }
            if remaining.is_some() {
                if settled > self.cap.min(upper.0) {
                    break;
                }
                let node = self.movements.states.state(state).node as usize;
                if self.ends.offsets[node] != self.ends.offsets[node + 1] {
                    let endings =
                        self.finish(TerminalLabels::Single(state, &label), masks, false)?;
                    if endings[0].value.0 < upper.0 && endings[0].value.1 <= self.horizon {
                        upper = endings[0].value;
                    }
                }
            }
            self.steps(reverse, state, &mut steps);
            for &(movement, next_state) in &steps {
                if self.steady[movement as usize] {
                    let Some(path) = self.direct(movement, masks) else {
                        continue;
                    };
                    if !masks.contains(path.scope, group) {
                        continue;
                    }
                    let next = Label {
                        elapsed: label.elapsed + path.seconds,
                        excess: label.excess + path.excess,
                        meters: label.meters + path.meters,
                        scope: masks.intersect(label.scope, path.scope),
                        trail: NONE,
                        ..label
                    };
                    offer(&mut best, &mut queue, next_state, next);
                    continue;
                }
                let edge = self.movements.roads[movement as usize];
                if !self.kernel.allowed_edge(edge, self.options) {
                    continue;
                }
                let mut scope = label.scope;
                if self.kernel.attributes[edge as usize] & (1 << 22) != 0 {
                    let component =
                        self.kernel.destination_components[self.kernel.source(edge) as usize];
                    let open = self.permissions.get(&component).copied().unwrap_or(0);
                    if !masks.contains(open, group) {
                        continue;
                    }
                    scope = masks.intersect(scope, open);
                }
                let (tail, head) = if self.reversed {
                    (next_state, state)
                } else {
                    (state, next_state)
                };
                let origin = self.movements.states.state(tail);
                let incoming = (origin.incoming != NONE).then_some(origin.incoming);
                let history = &self.movements.states.turns[origin.turns as usize];
                let required =
                    &self.movements.states.turns[self.movements.states.state(head).turns as usize];
                let meters = self.kernel.distances[edge as usize] as f64 / 100.;
                let (seconds, price) = self.kernel.metric(edge, self.options);
                let elapsed = if self.reversed {
                    self.kernel
                        .latest_arrival_movement(
                            history,
                            incoming,
                            origin.node,
                            edge,
                            Some(required),
                            self.clock,
                            -label.elapsed - seconds * meters,
                            -self.horizon,
                        )?
                        .map(|entry| -entry)
                } else {
                    self.kernel
                        .movements(
                            history,
                            incoming,
                            origin.node,
                            edge,
                            self.clock,
                            label.elapsed,
                            MovementPolicy::Wait,
                            true,
                        )?
                        .into_iter()
                        .find(|(_, turns)| turns == required)
                        .map(|(departure, _)| departure + seconds * meters)
                };
                let Some(elapsed) = elapsed else {
                    continue;
                };
                let next = Label {
                    elapsed,
                    excess: label.excess + (price - self.rate * seconds).max(0.) * meters,
                    meters: label.meters + meters,
                    scope,
                    trail: NONE,
                    ..label
                };
                offer(&mut best, &mut queue, next_state, next);
            }
        }
        if remaining.is_some() {
            return Ok(vec![upper]);
        }
        let endings = self.finish(TerminalLabels::States(&best), masks, !by_price)?;
        Ok(endings.into_iter().map(|ending| ending.value).collect())
    }

    /// Inserts a label into one state's undominated set, as `put_label`
    /// does, where the set holds indices into `arena`. A label that
    /// `through_gates` prices above `bound` reaches no ending within `bound`
    /// across a dated gate: its clock no longer matters, so any label as
    /// cheap and as short covers it while that label's own ending fits the
    /// horizon.
    fn admit(
        &self,
        arena: &mut Vec<Label>,
        set: &mut smallvec::SmallVec<[u32; 2]>,
        mut candidate: Label,
        masks: &mut SurfaceMasks,
        through_gates: impl Fn(&Label) -> f64,
        bound: f64,
    ) -> Option<u32> {
        let price = |label: &Label| self.rate * label.elapsed + label.excess;
        let candidate_gate = std::cell::OnceCell::new();
        let covers = |a: &Label, b: &Label, b_is_candidate: bool| {
            (!self.constrained() || a.meters <= b.meters)
                && (a.elapsed <= b.elapsed && a.excess <= b.excess
                    || price(a) <= price(b)
                        && a.elapsed + (bound - price(b)) / self.rate <= self.horizon
                        && (if b_is_candidate {
                            *candidate_gate.get_or_init(|| through_gates(b))
                        } else {
                            through_gates(b)
                        }) > bound)
        };
        let mut removed = false;
        for &index in set.iter() {
            let prior = &mut arena[index as usize];
            if covers(prior, &candidate, true) {
                candidate.scope = masks.subtract(candidate.scope, prior.scope);
            } else if covers(&candidate, prior, false) {
                prior.scope = masks.subtract(prior.scope, candidate.scope);
                removed |= prior.scope == 0;
            }
            if candidate.scope == 0 {
                break;
            }
        }
        if removed {
            set.retain(|index| arena[*index as usize].scope != 0);
        }
        if candidate.scope == 0 {
            return None;
        }
        let index = arena.len() as u32;
        arena.push(candidate);
        set.push(index);
        Some(index)
    }

    fn movement_index(&self, gates: &[Gate]) -> MovementIndex<'_> {
        let mut crossing = CompactMap::<Vec<usize>>::default();
        for (index, gate) in gates.iter().enumerate() {
            crossing.entry(gate.input).or_default().push(index);
        }
        // An arrival search walks movements backwards: (movement, tail) by head.
        let reverse = self.reversed.then(|| self.reverse_movements());
        MovementIndex {
            crossing,
            reverse,
            targets: self.target_nodes.iter().copied().collect(),
        }
    }

    /// What `gates` and the terminals at `dated` leave to bound a point
    /// witness by: the states between start and end, and for each the least
    /// that an ending from there still adds.
    pub(super) fn nearby(
        &self,
        gates: &[Gate],
        dated: &[u32],
        masks: &mut SurfaceMasks,
    ) -> Result<Nearby, String> {
        let around = self.surroundings(gates, masks)?;
        let ranks = &*self.hierarchy.graph.rank;
        let meters = if self.constrained() {
            let limit = self.distance_limit * (1. + 1e-9);
            around.back(
                ranks,
                self.terminal_seeds(0., 1.),
                |onward| onward.meters,
                |place, meters| around.reached[place] + meters > limit,
            )
        } else {
            Vec::new()
        };
        let useless = |place: usize, _: f64| meters.get(place) == Some(&f64::INFINITY);
        // What each dated gate and terminal costs on the way to an ending.
        let through = |per_meter: f64, remaining: &dyn Fn(usize) -> f64| {
            let crossings = gates.iter().map(|gate| {
                let road = self.movements.roads[gate.input as usize];
                let meters = self.kernel.distances[road as usize] as f64 / 100.;
                let exit = if self.reversed {
                    gate.original_from
                } else {
                    self.movements.input.head[gate.input as usize]
                };
                let price = self.kernel.metric(road, self.options).1 + per_meter;
                (
                    gate.from,
                    price * meters + remaining(ranks[exit as usize] as usize),
                )
            });
            let endings = crossings.chain(dated.iter().map(|&state| (state, 0.)));
            around.back(
                ranks,
                endings,
                |onward| onward.price + per_meter * onward.meters,
                useless,
            )
        };
        let through_gates = through(0., &|rank| self.rate * self.lower_remaining[rank]);
        let rates = || {
            let ridden = around.onward.iter().filter(|onward| onward.meters > 0.);
            ridden.map(|onward| onward.price / onward.meters)
        };
        let least = rates().fold(f64::INFINITY, f64::min);
        // At a single price per metre, adding a charge leaves every pair of
        // ways in the same order: distance and price are bounds enough.
        let varied = least > 0. && rates().any(|rate| rate > least * (1. + 1e-9));
        let priced = METER_CHARGES
            .iter()
            .filter(|_| self.constrained() && varied)
            .map(|multiple| {
                let per_meter = least * multiple;
                let remaining = around.back(
                    ranks,
                    self.terminal_seeds(1., per_meter),
                    |onward| onward.price + per_meter * onward.meters,
                    useless,
                );
                let through_gates = through(per_meter, &|rank| {
                    let place = (around.places[rank] as usize).checked_sub(1);
                    place.map_or(f64::INFINITY, |place| remaining[place])
                });
                // The bounds are rounded down; the charge they take back for
                // each unused metre is rounded up.
                Priced {
                    per_meter: per_meter * (1. + 1e-9),
                    remaining,
                    through_gates,
                }
            })
            .collect();
        Ok(Nearby {
            places: around.places,
            meters,
            through_gates,
            priced,
        })
    }

    /// The states that a way from the start can use within the price ceiling
    /// and the distance limit, and the movements between them.
    fn surroundings(
        &self,
        gates: &[Gate],
        masks: &mut SurfaceMasks,
    ) -> Result<Surroundings, String> {
        let index = self.movement_index(gates);
        let ranks = &*self.hierarchy.graph.rank;
        let ceiling = self.cap * (1. + 1e-8);
        let usable = |rank: usize, meters: f64| {
            meters <= self.distance_limit
                && self.lower_start_price[rank] + self.rate * self.lower_remaining[rank] <= ceiling
        };
        let mut places = vec![0u32; ranks.len()];
        let mut reached = Vec::<f64>::new();
        // Nearest first, so that each place knows its least metres before the
        // movements from there are listed.
        let mut queue = std::collections::BinaryHeap::new();
        for (state, label) in self.initial(masks)? {
            queue.push(std::cmp::Reverse((Earliest(label.meters), state)));
        }
        let mut settled = Vec::new();
        let mut steps = Vec::new();
        let mut found = Vec::<(u32, Onward)>::new();
        while let Some(std::cmp::Reverse((Earliest(meters), state))) = queue.pop() {
            let rank = ranks[state as usize] as usize;
            if places[rank] == 0 {
                if !usable(rank, meters) {
                    continue;
                }
                places[rank] = reached.len() as u32 + 1;
                reached.push(meters);
                settled.push(false);
            }
            let from = places[rank] - 1;
            if std::mem::replace(&mut settled[from as usize], true) {
                continue;
            }
            if from & 4095 == 0 && crate::deadline::expired() {
                return Err(crate::deadline::MESSAGE.into());
            }
            self.steps(index.reverse, state, &mut steps);
            for &(movement, to) in &steps {
                let (price, length) = if self.steady[movement as usize] {
                    let Some(path) = self.direct(movement, masks) else {
                        continue;
                    };
                    (self.rate * path.seconds + path.excess, path.meters)
                } else {
                    let crossing = index.crossing.get(&movement).into_iter().flatten();
                    if !crossing.into_iter().any(|&gate| gates[gate].from == state) {
                        continue;
                    }
                    let road = self.movements.roads[movement as usize];
                    let length = self.kernel.distances[road as usize] as f64 / 100.;
                    (self.kernel.metric(road, self.options).1 * length, length)
                };
                let rank = ranks[to as usize] as usize;
                let meters = reached[from as usize] + length;
                if !usable(rank, meters) {
                    continue;
                }
                if places[rank] == 0 {
                    places[rank] = reached.len() as u32 + 1;
                    reached.push(f64::INFINITY);
                    settled.push(false);
                }
                let place = places[rank] - 1;
                if meters < reached[place as usize] {
                    reached[place as usize] = meters;
                    queue.push(std::cmp::Reverse((Earliest(meters), to)));
                }
                found.push((
                    place,
                    Onward {
                        from,
                        price,
                        meters: length,
                    },
                ));
            }
        }
        let mut offsets = vec![0u32; reached.len() + 1];
        for &(place, _) in &found {
            offsets[place as usize] += 1;
        }
        for i in 1..offsets.len() {
            offsets[i] += offsets[i - 1];
        }
        let mut onward = vec![
            Onward {
                from: 0,
                price: 0.,
                meters: 0.
            };
            found.len()
        ];
        for (place, movement) in found {
            let next = &mut offsets[place as usize];
            *next -= 1;
            onward[*next as usize] = movement;
        }
        Ok(Surroundings {
            places,
            reached,
            offsets,
            onward,
        })
    }

    /// The movement search. A point witness first searches without clocks:
    /// a label as cheap and as short replaces any other, so the search is
    /// small, and every ending it finds is a legal route. That search is
    /// exact when no label it replaced could reach a dated gate or terminal
    /// within its best ending; otherwise its price bounds the exact search
    /// that follows. Both share one label workspace.
    fn search(
        &self,
        gates: &[Gate],
        final_remaining: &[f64],
        masks: &mut SurfaceMasks,
        witness: bool,
    ) -> Result<Found, String> {
        let index = self.movement_index(gates);
        let exhausted = || "Dated movement search exceeded its label workspace".to_owned();
        // Without a dated gate in reach, the exact search is already clockless.
        let dated = self
            .nearby
            .is_some_and(|nearby| nearby.through_gates.iter().any(|cost| cost.is_finite()));
        let mut pass = Pass {
            clockless: false,
            incumbent: f64::INFINITY,
            labels: SEARCHED_LABELS,
        };
        if witness && dated {
            let clockless = Pass {
                clockless: true,
                ..pass
            };
            let first = self
                .search_movements(gates, final_remaining, masks, witness, clockless, &index)?
                .ok_or_else(exhausted)?;
            if first.exact {
                return Ok(first.found);
            }
            pass.incumbent = first
                .found
                .1
                .first()
                .map_or(f64::INFINITY, |&(cost, _)| cost);
            pass.labels -= first.settled;
        }
        self.search_movements(gates, final_remaining, masks, witness, pass, &index)?
            .map(|searched| searched.found)
            .ok_or_else(exhausted)
    }

    /// One time-dependent search over the movement graph itself. Every dated
    /// gate is applied at the label's actual time. Labels are settled in
    /// order of elapsed time, except for a point witness: it settles them in order of their
    /// least possible price and stops once that exceeds an ending it found,
    /// since no unsettled label can then end as cheaply.
    fn search_movements(
        &self,
        gates: &[Gate],
        final_remaining: &[f64],
        masks: &mut SurfaceMasks,
        witness: bool,
        pass: Pass,
        indexes: &MovementIndex<'_>,
    ) -> Result<Option<Searched>, String> {
        #[derive(PartialEq)]
        struct Next(f64, u32, u32);
        impl Eq for Next {}
        impl PartialOrd for Next {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Next {
            // A min-heap on the settling key, then on settling order.
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                other
                    .0
                    .total_cmp(&self.0)
                    .then_with(|| other.2.cmp(&self.2))
            }
        }
        let started = Instant::now();
        let clockless = pass.clockless;
        let mut trail = Trail {
            enabled: witness,
            legs: Vec::new(),
        };
        let ranks = &self.hierarchy.graph.rank;
        let ceiling = self.cap * (1. + 1e-8);
        // The least price any ending through a label can have, by the
        // corridor's own bound and by each per-metre charge. It never falls
        // along a movement, so a price-ordered search settles every label
        // that can end below its best ending first.
        let by_price = witness;
        let key = |label: &Label, rank: usize| {
            if by_price {
                let price = self.rate * label.elapsed + label.excess;
                let least = price + self.rate * self.lower_remaining[rank];
                let Some(nearby) = self.nearby else {
                    return least;
                };
                let Some(place) = nearby.place(rank) else {
                    return f64::INFINITY;
                };
                let unused = self.distance_limit - label.meters;
                nearby.priced.iter().fold(least, |least, bound| {
                    least.max(price + bound.remaining[place] - bound.per_meter * unused)
                })
            } else {
                label.elapsed
            }
        };
        // Endings above `bound` cannot improve the result, nor can labels
        // whose least price exceeds it.
        let mut best = pass.incumbent;
        let mut bound = if by_price {
            ceiling.min(best * (1. + 1e-9))
        } else {
            f64::INFINITY
        };
        // Without clocks, the least price through a dated gate or terminal
        // of any label replaced only by a cheaper one.
        let clock_free = std::cell::Cell::new(f64::INFINITY);
        let through = |label: &Label, rank: usize| {
            let price = self.through_gates(label, rank);
            if clockless {
                clock_free.set(clock_free.get().min(price));
                f64::INFINITY
            } else {
                price
            }
        };
        let mut arena = Vec::<Label>::new();
        let mut sets = CompactMap::<smallvec::SmallVec<[u32; 2]>>::default();
        let mut queue = std::collections::BinaryHeap::new();
        for (state, label) in self.initial(masks)? {
            let rank = ranks[state as usize];
            if let Some(index) = self.admit(
                &mut arena,
                sets.entry(rank).or_default(),
                label,
                masks,
                |label: &Label| through(label, rank as usize),
                bound,
            ) {
                queue.push(Next(key(&label, rank as usize), state, index));
            }
        }
        let mut gate_prefixes = CompactMap::<Vec<Label>>::default();
        let mut gate_exits = CompactMap::<Vec<Label>>::default();
        let mut settled = 0usize;
        let mut steps = Vec::new();
        while let Some(Next(least, state, index)) = queue.pop() {
            let prefix = arena[index as usize];
            if prefix.scope == 0 {
                continue;
            }
            if by_price {
                // Keep a margin for rounding in the bounds.
                if least > best * (1. + 1e-9) {
                    break;
                }
                if indexes
                    .targets
                    .contains(&self.movements.states.state(state).node)
                {
                    let ending =
                        self.finish(TerminalLabels::Single(state, &prefix), masks, false)?;
                    best = ending
                        .iter()
                        .fold(best, |best, ending| best.min(ending.value.0));
                    bound = ceiling.min(best * (1. + 1e-9));
                }
            }
            settled += 1;
            if settled > pass.labels {
                return Ok(None);
            }
            if settled & 4095 == 0 && crate::deadline::expired() {
                return Err(crate::deadline::MESSAGE.into());
            }
            self.steps(indexes.reverse, state, &mut steps);
            for &(movement, to) in &steps {
                if self.steady[movement as usize] {
                    let Some(path) = self.direct(movement, masks) else {
                        continue;
                    };
                    let scope = masks.intersect(prefix.scope, path.scope);
                    if scope == 0 {
                        continue;
                    }
                    let rank = ranks[to as usize] as usize;
                    let next = Label {
                        elapsed: prefix.elapsed + path.seconds,
                        excess: prefix.excess + path.excess,
                        meters: prefix.meters + path.meters,
                        scope,
                        ..prefix
                    };
                    // The profile corridor's bound: to a gate, or to a target
                    // when targets are the query's own endings.
                    let remaining = self.lower_remaining[rank];
                    if self.too_far(rank, next.meters)
                        || next.elapsed > self.horizon
                        || self.rate * (next.elapsed + remaining) + next.excess > ceiling
                        || by_price && key(&next, rank) > bound
                    {
                        continue;
                    }
                    if let Some(added) = self.admit(
                        &mut arena,
                        sets.entry(rank as u32).or_default(),
                        next,
                        masks,
                        |label: &Label| through(label, rank),
                        bound,
                    ) {
                        arena[added as usize].trail = trail.step(prefix.trail, movement);
                        queue.push(Next(key(&next, rank), to, added));
                    }
                    continue;
                }
                for &gate in indexes.crossing.get(&movement).into_iter().flatten() {
                    let gate = &gates[gate];
                    if gate.from != state {
                        continue;
                    }
                    let scope = masks.intersect(prefix.scope, gate.scope);
                    if scope == 0 {
                        continue;
                    }
                    let rank = ranks[gate.from as usize];
                    self.put_label(gate_prefixes.entry(rank).or_default(), prefix, masks);
                    let original = self.movements.states.state(gate.original_from);
                    let incoming = (original.incoming != NONE).then_some(original.incoming);
                    let history = &self.movements.states.turns[original.turns as usize];
                    let edge = self.movements.roads[gate.input as usize];
                    let next_forward = self.movements.input.head[gate.input as usize];
                    let exit = if self.reversed {
                        gate.original_from
                    } else {
                        next_forward
                    };
                    let required = self.movements.states.state(next_forward).turns as usize;
                    let meters = self.kernel.distances[edge as usize] as f64 / 100.;
                    let (seconds, price) = self.kernel.metric(edge, self.options);
                    let elapsed = if self.reversed {
                        self.kernel
                            .latest_arrival_movement(
                                history,
                                incoming,
                                original.node,
                                edge,
                                Some(&self.movements.states.turns[required]),
                                self.clock,
                                -prefix.elapsed - seconds * meters,
                                -self.horizon,
                            )?
                            .map(|entry| -entry)
                    } else {
                        self.kernel
                            .movements(
                                history,
                                incoming,
                                original.node,
                                edge,
                                self.clock,
                                prefix.elapsed,
                                MovementPolicy::Wait,
                                true,
                            )?
                            .into_iter()
                            .find(|(_, turns)| *turns == self.movements.states.turns[required])
                            .map(|(departure, _)| departure + seconds * meters)
                    };
                    let Some(elapsed) = elapsed else {
                        continue;
                    };
                    let next = Label {
                        elapsed,
                        excess: prefix.excess + (price - self.rate * seconds).max(0.) * meters,
                        meters: prefix.meters + meters,
                        scope,
                        ..prefix
                    };
                    let exit_rank = ranks[exit as usize] as usize;
                    if self.too_far(exit_rank, next.meters)
                        || next.elapsed > self.horizon
                        || self.rate * (next.elapsed + final_remaining[exit_rank]) + next.excess
                            > ceiling
                        || by_price && key(&next, exit_rank) > bound
                    {
                        continue;
                    }
                    let previous = gate_exits.entry(exit).or_default();
                    let known = previous.iter().fold(next.scope, |mut unknown, known| {
                        if known.elapsed <= next.elapsed
                            && known.excess <= next.excess
                            && (!self.constrained() || known.meters <= next.meters)
                        {
                            unknown = masks.subtract(unknown, known.scope);
                        }
                        unknown
                    });
                    if known == 0 {
                        continue;
                    }
                    let next = Label {
                        scope: known,
                        trail: trail.step(prefix.trail, gate.input),
                        ..next
                    };
                    self.put_label(previous, next, masks);
                    if let Some(added) = self.admit(
                        &mut arena,
                        sets.entry(exit_rank as u32).or_default(),
                        next,
                        masks,
                        |label: &Label| through(label, exit_rank),
                        bound,
                    ) {
                        queue.push(Next(key(&next, exit_rank), exit, added));
                    }
                }
            }
        }
        let search_ms = ms(started);
        let roots: Vec<_> = gate_exits
            .into_iter()
            .flat_map(|(state, labels)| labels.into_iter().map(move |label| (state, label)))
            .collect();
        let started = Instant::now();
        let endings = if self.constrained() || self.reversed || witness {
            let values: CompactMap<Vec<Label>> = sets
                .into_iter()
                .map(|(rank, set)| {
                    let labels = set.into_iter().map(|index| arena[index as usize]).collect();
                    (rank, labels)
                })
                .collect();
            self.finish(TerminalLabels::Ranked(&values), masks, false)?
        } else {
            self.finish(TerminalLabels::Ranked(&gate_prefixes), masks, false)?
        };
        trace("BIKE_TEMPORAL_HIERARCHY", || {
            serde_json::json!({
                "variableMovements":gates.len(),"clockless":clockless,"nearbyStates":self.nearby.map(|nearby| nearby.through_gates.len()),"postGateRoots":roots.len(),
                "settledLabels":settled,"movementSearchMs":search_ms,
                "portalLabelCount":gate_prefixes.values().map(Vec::len).sum::<usize>(),
                "partialGateTerminalsMs":ms(started),
            })
        });
        let point = endings
            .first()
            .filter(|result| witness && result.value.0.is_finite())
            .map(|result| {
                let (a, b) = (result.seed as usize, result.terminal as usize);
                PointWitness {
                    cost: result.value.0,
                    elapsed: result.value.1,
                    origin: if self.reversed { b } else { a },
                    destination: if self.reversed { a } else { b },
                    seed_state: result.label.map(|label| label.state),
                    steps: result.label.map_or_else(Vec::new, |label| {
                        trail.movements(label.trail, self.reversed)
                    }),
                }
            });
        // The replaced labels could not have ended within the result's own
        // bound: an exact search keeps the same endings below it.
        let cheapest = endings
            .first()
            .map_or(f64::INFINITY, |ending| ending.value.0);
        Ok(Some(Searched {
            found: (
                roots,
                endings.into_iter().map(|ending| ending.value).collect(),
                point,
            ),
            exact: !clockless || clock_free.get() > ceiling.min(cheapest * (1. + 1e-9)),
            settled,
        }))
    }
}
