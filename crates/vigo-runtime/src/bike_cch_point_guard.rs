//! Exact constrained point query on the same movement hierarchy as Reach.
use super::*;

use std::sync::Arc;

// A slot names a fixed metric of this immutable Prepared and the role of the
// sweep. Gates, waiting, snaps and terminal options enter a static hierarchy
// sweep only through its ordered (state, initial cost) seeds.
#[derive(Clone, Copy)]
enum Sweep {
    StartPrice,
    EndPrice,
    GatePrice,
    EndMeters,
    ChargedEnd(usize),
    ChargedGate(usize),
}
impl Sweep {
    fn slot(self) -> usize {
        match self {
            Self::StartPrice => 0,
            Self::EndPrice => 1,
            Self::GatePrice => 2,
            Self::EndMeters => 3,
            Self::ChargedEnd(index) => 4 + 2 * index,
            Self::ChargedGate(index) => 5 + 2 * index,
        }
    }
}

struct CachedSweep {
    reverse: bool,
    divisor: f64,
    seeds: Box<[(u32, f64)]>,
    costs: Arc<Vec<f64>>,
}

impl CachedSweep {
    fn bytes(&self) -> usize {
        std::mem::size_of_val(self.seeds.as_ref())
            + self.costs.capacity() * std::mem::size_of::<f64>()
            + std::mem::size_of::<Vec<f64>>()
            + 2 * std::mem::size_of::<usize>()
    }
}

#[derive(Default)]
pub(super) struct PointBounds {
    slots: [Option<CachedSweep>; 4 + 2 * METER_CHARGES.len()],
    pub(super) bytes: usize,
}

impl PointBounds {
    const LIMIT: usize = 16 * 1024 * 1024;
    fn get(
        &self,
        sweep: Sweep,
        reverse: bool,
        seeds: &[(u32, f64)],
        divisor: f64,
    ) -> Option<Arc<Vec<f64>>> {
        let entry = self.slots[sweep.slot()].as_ref()?;
        (entry.reverse == reverse
            && entry.divisor.to_bits() == divisor.to_bits()
            && entry.seeds.len() == seeds.len()
            && entry
                .seeds
                .iter()
                .zip(seeds)
                .all(|(&(a, x), &(b, y))| a == b && x.to_bits() == y.to_bits()))
        .then(|| Arc::clone(&entry.costs))
    }

    fn put(
        &mut self,
        sweep: Sweep,
        reverse: bool,
        seeds: &[(u32, f64)],
        divisor: f64,
        costs: &Arc<Vec<f64>>,
    ) {
        let slot = &mut self.slots[sweep.slot()];
        let others = self.bytes - slot.as_ref().map_or(0, CachedSweep::bytes);
        let needed = std::mem::size_of_val(seeds)
            + costs.capacity() * std::mem::size_of::<f64>()
            + std::mem::size_of::<Vec<f64>>()
            + 2 * std::mem::size_of::<usize>();
        if needed <= Self::LIMIT - others {
            *slot = Some(CachedSweep {
                reverse,
                divisor,
                seeds: seeds.into(),
                costs: Arc::clone(costs),
            });
            self.bytes = others + needed;
        }
    }
}

impl Prepared {
    fn point_costs<M: ArcCosts>(
        &self,
        sweep: Sweep,
        reverse: bool,
        seeds: &[(u32, f64)],
        metric: (M, M),
        divisor: f64,
    ) -> Arc<Vec<f64>> {
        let hierarchy = &self.hierarchy;
        let cacheable =
            hierarchy.graph.node_count() <= PointBounds::LIMIT / std::mem::size_of::<f64>();
        if cacheable
            && let Some(hit) = self
                .point_bounds
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(sweep, reverse, seeds, divisor)
        {
            return hit;
        }
        let mut costs = hierarchy.column(seeds, metric);
        for cost in &mut costs {
            *cost = *cost / divisor * (1. - 1e-9);
        }
        let costs = Arc::new(costs);
        if cacheable {
            self.point_bounds
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .put(sweep, reverse, seeds, divisor, &costs);
        }
        costs
    }
}

pub(super) struct Point<'a> {
    pub kernel: &'a BikeKernel,
    pub prepared: &'a Prepared,
    pub start: &'a Attachment,
    pub end: &'a Attachment,
    pub origin: &'a walk::Endpoint,
    pub destination: &'a walk::Endpoint,
    pub options: BikeOptions,
    pub clock: Option<BikeClock>,
    pub reversed: bool,
    pub meters: f64,
    pub max_elapsed: Option<f64>,
    pub walk_speed: f64,
    pub continuation: Option<&'a BikeContinuation>,
}

struct Terminals {
    sources: Vec<(usize, u32, f64)>, // attachment, forward state, earliest wait
    ends: Vec<(usize, u32)>,
    direct: Vec<(usize, usize)>,
}
impl Point<'_> {
    fn terminals(&self, allowed: &[bool]) -> Result<Terminals, String> {
        let k = self.kernel;
        let moves = &self.prepared.movements;
        let g = k.graph();
        let mut sources = Vec::new();
        let mut direct = Vec::new();
        let mut ends = Vec::new();
        let mut edge_starts =
            HashMap::<u32, Vec<usize>, BuildHasherDefault<crate::IntegerHasher>>::default();
        for i in 0..self.start.candidates.len() {
            let a = self.start.candidate(&g, i);
            edge_starts.entry(a.edge).or_default().push(i);
            if !self.reversed {
                for (entry, history) in k
                    .start_movements(
                        &a,
                        a.drive_meters,
                        self.continuation,
                        self.clock,
                        MovementPolicy::Wait,
                        true,
                    )?
                    .into_iter()
                {
                    let incoming = if a.drive_meters > 1e-7 {
                        incoming_state(k, a.edge)
                    } else {
                        self.continuation
                            .filter(|c| same_point(a.road, c.road))
                            .and_then(|c| c.incoming)
                            .map_or(NONE, |edge| incoming_state(k, edge))
                    };
                    sources.push((
                        i,
                        state_id(&moves.states, a.node, incoming, &history),
                        (entry - a.walk_seconds).max(0.),
                    ));
                }
            } else if a.drive_meters <= 1e-7 {
                sources.push((i, a.node, 0.));
            } else {
                let from = k.source(a.edge) as usize;
                let range =
                    moves.input.first_out[from] as usize..moves.input.first_out[from + 1] as usize;
                for ((&road, &state), &admitted) in moves.roads[range.clone()]
                    .iter()
                    .zip(&moves.input.head[range.clone()])
                    .zip(&allowed[range])
                {
                    if road == a.edge && admitted {
                        sources.push((i, state, 0.));
                    }
                }
            }
        }
        for j in 0..self.end.candidates.len() {
            let b = self.end.candidate(&g, j);
            for &i in edge_starts.get(&b.edge).into_iter().flatten() {
                let a = self.start.candidate(&g, i);
                if a.fraction <= b.fraction
                    && (self.reversed
                        || k.start_movements(
                            &a,
                            (b.fraction - a.fraction) * k.distances[b.edge as usize] as f64 / 100.,
                            self.continuation,
                            self.clock,
                            MovementPolicy::Wait,
                            false,
                        )?
                        .first
                        .is_some())
                {
                    direct.push((i, j));
                }
            }
            for state in moves.states.variants(b.node) {
                let start = moves.input.first_out[state as usize] as usize;
                let end = moves.input.first_out[state as usize + 1] as usize;
                if b.drive_meters <= 1e-7
                    || (start..end).any(|index| allowed[index] && moves.roads[index] == b.edge)
                {
                    ends.push((j, state));
                }
            }
        }
        Ok(Terminals {
            sources,
            ends,
            direct,
        })
    }

    fn minimum(
        &self,
        metric: &scoped::Metric<'_>,
        ends: &Terminals,
        masks: &mut SurfaceMasks,
        by_meters: bool,
        rate: f64,
    ) -> Option<temporal::PointWitness> {
        let k = self.kernel;
        let g = k.graph();
        let h = &self.prepared.hierarchy;
        let length = |edge: u32| k.distances[edge as usize] as f64 / 100.;
        let price = |edge: u32| {
            if by_meters {
                1.
            } else {
                k.metric(edge, self.options).1
            }
        };
        let walk = |a: RoadCandidate| {
            if by_meters {
                a.walk_meters
            } else {
                a.walk_seconds
            }
        };
        let sources: Vec<_> = ends
            .sources
            .iter()
            .map(|&(i, state, wait)| {
                let a = self.start.candidate(&g, i);
                (
                    state,
                    walk(a)
                        + a.drive_meters * price(a.edge)
                        + if by_meters { 0. } else { wait * rate },
                )
            })
            .collect();
        let targets: Vec<_> = ends.ends.iter().map(|&(_, state)| state).collect();
        let values = metric.solve(&sources, &targets, masks);
        let mut best: Option<(f64, usize, u32, Option<usize>)> = None;
        let mut ceiling = f64::INFINITY;
        for &(i, j) in &ends.direct {
            let a = self.start.candidate(&g, i);
            let b = self.end.candidate(&g, j);
            let cost =
                walk(a) + walk(b) + (b.fraction - a.fraction) * length(b.edge) * price(b.edge);
            if cost < ceiling {
                ceiling = cost;
                best = Some((cost, j, NONE, Some(i)));
            }
        }
        for &(j, state) in &ends.ends {
            let b = self.end.candidate(&g, j);
            let rank = h.graph.rank[state as usize];
            let cost = values.cost(rank, 0, masks) + walk(b) + b.drive_meters * price(b.edge);
            if cost < ceiling {
                ceiling = cost;
                best = Some((cost, j, rank, None));
            }
        }
        let (cost, destination, rank, direct) = best?;
        let mut steps = Vec::new();
        let (origin, seed_state) = if let Some(i) = direct {
            (i, None)
        } else {
            let seed = metric.path(rank, 0, &values, masks, &mut steps);
            (ends.sources[seed].0, Some(ends.sources[seed].1))
        };
        Some(temporal::PointWitness {
            cost,
            elapsed: 0.,
            origin,
            destination,
            seed_state,
            steps,
        })
    }

    pub fn solve(&self) -> Result<Option<point_path::Replayed>, String> {
        let k = self.kernel;
        let moves = &self.prepared.movements;
        let h = &self.prepared.hierarchy;
        let g = k.graph();
        let opt = self.options;
        let rate = if matches!(opt.profile, Profile::Fast) {
            1.
        } else {
            0.8
        };
        let access: HashSet<_> = self
            .start
            .candidates
            .iter()
            .chain(&self.end.candidates)
            .filter(|a| k.attributes[a.edge as usize] & (1 << 22) != 0)
            .map(|a| k.destination_components[k.source(a.edge) as usize])
            .collect();
        // Dated movements depend only on the profile and on whether the query
        // is dated, so their admission is shared. Private movements of the
        // endpoints' components are admitted on top of it.
        let guard = self.prepared.guard(k, opt, self.clock.is_some())?;
        let mut masks = guard.admitted.masks.clone();
        let permission: HashMap<_, _> = access
            .iter()
            .map(|&component| (component, masks.all))
            .collect();
        // Every query starts from the shared admission; endpoints reaching
        // private components add their private movements and any dated
        // movement on a private road they reach.
        let inputs;
        let (allowed, extra) = if access.is_empty() {
            (&guard.allowed[..], &[][..])
        } else {
            inputs = endpoint_inputs(
                k,
                moves,
                opt,
                &access,
                guard,
                self.clock.is_some(),
                masks.all,
            )?;
            (&inputs.0[..], &inputs.1[..])
        };
        let terminals = self.terminals(allowed)?;
        let hard_time = self.max_elapsed.unwrap_or(f64::MAX / 4.);
        let replay = point_path::Replay {
            kernel: k,
            movements: moves,
            options: opt,
            clock: self.clock,
            arrival: self.reversed,
            max_meters: self.meters,
            horizon: hard_time,
            access: &access,
            continuation: self.continuation,
        };
        let materialize = |witness: &temporal::PointWitness, reverse_seed| {
            let a = self.start.candidate(&g, witness.origin);
            let b = self.end.candidate(&g, witness.destination);
            replay.path(self.origin, self.destination, a, b, witness, reverse_seed)
        };
        let mut metric = scoped::Metric::new(h, &masks).reuse(&guard.admitted);
        if !extra.is_empty() {
            metric.admit(k, moves, opt, extra.iter().copied(), &mut masks, None);
        }
        let Some(cheap) = self.minimum(&metric, &terminals, &mut masks, false, rate) else {
            return Ok(None);
        };
        if self.max_elapsed.is_some_and(|limit| {
            cheap.cost > limit * self.prepared.maximum_price_rate * (1. + 1e-9)
        }) {
            return Ok(None);
        }
        let mut feasible = materialize(&cheap, false)?;
        if feasible
            .as_ref()
            .is_some_and(|r| r.cost <= cheap.cost * (1. + 1e-10) + 1e-8)
        {
            return Ok(feasible);
        }
        if feasible.is_none() && self.max_elapsed.is_none() {
            let (lengths, admitted) = self.prepared.lengths(k, opt, guard);
            let mut metric = scoped::Metric::weighted(h, lengths, &masks).reuse(admitted);
            if !extra.is_empty() {
                metric.admit_weighted(
                    k,
                    moves,
                    opt,
                    extra.iter().copied(),
                    &mut masks,
                    None,
                    |road| k.distances[road as usize] as f64 / 100.,
                );
            }
            let Some(shortest) = self.minimum(&metric, &terminals, &mut masks, true, rate) else {
                return Ok(None);
            };
            if shortest.cost > self.meters * (1. + 1e-12) {
                return Ok(None);
            }
            feasible = materialize(&shortest, false)?;
            if feasible.is_none() {
                return Err("Could not verify a finite bicycle hierarchy bound".into());
            }
        }
        drop(metric);
        let mut cap = feasible
            .as_ref()
            .map_or(hard_time * self.prepared.maximum_price_rate, |r| r.cost)
            * (1. + 1e-8);
        let mut horizon = (cap / rate).min(hard_time);
        let (fixed, variable) = if self.reversed {
            (self.end, self.start)
        } else {
            (self.start, self.end)
        };
        let mut ends = SurfaceEnds {
            attachments: vec![Attachment::from_candidates(
                variable.candidates.clone(),
                self.walk_speed / 3.6,
                self.reversed,
            )],
            #[cfg(any(feature = "standalone", test))]
            permissions: vec![vec![]],
            groups: vec![0],
            offsets: vec![0; k.lons.len() + 1],
            entries: Vec::new(),
            direct: terminals
                .direct
                .iter()
                .map(|&(a, b)| if self.reversed { (0, b, a) } else { (0, a, b) })
                .collect(),
        };
        let mut indices: Vec<_> = (0..variable.candidates.len()).collect();
        indices.sort_by_key(|&i| variable.candidates[i].node);
        let mut nodes = Vec::new();
        for i in indices {
            let node = variable.candidates[i].node;
            if nodes.last().copied() != Some(node) {
                nodes.push(node);
            }
            ends.offsets[node as usize + 1] += 1;
            ends.entries.push(SurfaceTerminal::new(
                0,
                i,
                &ends.attachments[0],
                self.reversed,
            ));
        }
        for i in 1..ends.offsets.len() {
            ends.offsets[i] += ends.offsets[i - 1];
        }
        let forward_price = terminals
            .sources
            .iter()
            .map(|&(i, state, wait)| {
                let a = self.start.candidate(&g, i);
                let price = k.metric(a.edge, opt).1;
                (state, a.walk_seconds + a.drive_meters * price + rate * wait)
            })
            .collect::<Vec<_>>();
        let backward_price = terminals
            .ends
            .iter()
            .map(|&(i, state)| {
                let b = self.end.candidate(&g, i);
                let price = k.metric(b.edge, opt).1;
                (state, b.walk_seconds + b.drive_meters * price)
            })
            .collect::<Vec<_>>();
        let (price, remaining) = if self.reversed {
            (&backward_price, &forward_price)
        } else {
            (&forward_price, &backward_price)
        };
        let prepared = self.prepared;
        let preferred = prepared.optimistic(k, opt);
        let lower_start_price = || {
            prepared.point_costs(
                Sweep::StartPrice,
                self.reversed,
                price,
                preferred.directions(h, self.reversed),
                1.,
            )
        };
        let lower_remaining = || {
            prepared.point_costs(
                Sweep::EndPrice,
                !self.reversed,
                remaining,
                preferred.directions(h, !self.reversed),
                rate,
            )
        };
        // Only large graphs repay the cost of waking the endpoint pool.
        // Each task owns one final column, with no extra workspace per task.
        let (lower_remaining, lower_start_price) = if h.graph.node_count() >= 65_536 {
            crate::join_endpoint_access(lower_remaining, lower_start_price)
        } else {
            (lower_remaining(), lower_start_price())
        };
        let mut states: Vec<_> = remaining.iter().map(|&(state, _)| state).collect();
        let mut steady: Vec<_> = moves.dynamic.iter().map(|&dynamic| !dynamic).collect();
        let reverse = std::cell::OnceCell::new();
        let base = temporal::Query {
            reverse: &reverse,
            kernel: k,
            movements: moves,
            hierarchy: h,
            starts: fixed,
            ends: &ends,
            target_nodes: &nodes,
            target_states: &[],
            options: opt,
            clock: self.clock,
            rate,
            cap,
            horizon,
            distance_limit: self.meters,
            maximum_speed: opt.maximum_speed_mps(self.walk_speed),
            permissions: &permission,
            lower_start: if prepared.maximum_price_rate == 1. {
                temporal::StartTime::Seconds(&lower_start_price)
            } else {
                temporal::StartTime::FromPrice(prepared.maximum_price_rate)
            },
            lower_start_price: &lower_start_price,
            lower_remaining: &lower_remaining,
            lower_remaining_meters: &[],
            lower_through_gates: &[],
            priced: &[],
            steady: &[],
            reversed: self.reversed,
            continuation: self.continuation,
        };
        if self.clock.is_some() && !moves.timed.is_empty() {
            // A long wait in the relaxed path can make the exact query
            // unnecessarily broad. Seek one cheaper, legal path using
            // the remaining-price bounds the exact search already needs.
            let cost = temporal::Query {
                steady: &steady,
                ..base
            }
            .point_bound(&mut masks)?;
            if cost * (1. + 1e-8) < cap {
                cap = cost * (1. + 1e-8);
                horizon = (cap / rate).min(hard_time);
            }
        }
        let mut gates = Vec::new();
        for (from, road, range) in &moves.timed {
            let meters = k.distances[*road as usize] as f64 / 100.;
            let (seconds, price) = k.metric(*road, opt);
            for i in range.clone() {
                if !allowed[i] {
                    continue;
                }
                let target = moves.input.head[i];
                let (u, v) = if self.reversed {
                    (target, *from)
                } else {
                    (*from, target)
                };
                let earliest = base.earliest_entry(h.graph.rank[u as usize] as usize);
                let finish = lower_remaining[h.graph.rank[v as usize] as usize];
                let latest = (cap / rate - price * meters / rate - finish)
                    .min(horizon - seconds * meters)
                    + 1e-6;
                let (low, high) = if self.reversed {
                    (-latest - meters * seconds, -earliest - meters * seconds)
                } else {
                    (earliest, latest)
                };
                let (possible, _, fixed) =
                    possible_successors(k, &moves.states, *from, *road, self.clock, low, high)?;
                if fixed == Some(target) {
                    steady[i] = true;
                } else if possible.contains(&target) {
                    states.push(u);
                    gates.push(temporal::Gate {
                        input: i as u32,
                        from: u,
                        original_from: *from,
                        scope: masks.all,
                    });
                }
            }
        }
        let lower_remaining_meters: Arc<Vec<f64>>;
        let priced: Vec<temporal::Priced>;
        let lower_through_gates: Arc<Vec<f64>>;
        let mut query = temporal::Query {
            target_states: &states,
            steady: &steady,
            cap,
            horizon,
            ..base
        };
        let mut witness = None;
        if query.searches_movements() {
            // An ending's clock matters only through dated gates and dated
            // terminal roads. Seeds cost the least ending from a gate's entry,
            // or from a dated terminal's node, plus `per_meter` for each metre.
            let dated_roads: HashSet<u32> = moves.timed.iter().map(|&(_, road, _)| road).collect();
            let dated_terminals: Vec<u32> = (0..variable.candidates.len())
                .filter(|&i| dated_roads.contains(&variable.candidate(&g, i).edge))
                .flat_map(|i| moves.states.variants(variable.candidates[i].node))
                .collect();
            let dated = |per_meter: f64, remaining: &dyn Fn(usize) -> f64| {
                let mut seeds: Vec<_> = gates
                    .iter()
                    .map(|gate| {
                        let road = moves.roads[gate.input as usize];
                        let meters = k.distances[road as usize] as f64 / 100.;
                        let exit = if self.reversed {
                            gate.original_from
                        } else {
                            moves.input.head[gate.input as usize]
                        };
                        let rank = h.graph.rank[exit as usize] as usize;
                        (
                            gate.from,
                            (k.metric(road, opt).1 + per_meter) * meters + remaining(rank),
                        )
                    })
                    .collect();
                seeds.extend(dated_terminals.iter().map(|&state| (state, 0.)));
                seeds
            };
            let seeds = dated(0., &|rank| rate * lower_remaining[rank]);
            let reached = !seeds.is_empty();
            lower_through_gates = if reached {
                prepared.point_costs(
                    Sweep::GatePrice,
                    !self.reversed,
                    &seeds,
                    preferred.directions(h, !self.reversed),
                    1.,
                )
            } else {
                Arc::new(vec![f64::INFINITY; h.graph.node_count()])
            };
            query.lower_through_gates = &lower_through_gates;
            // Avoid building the distance metrics for the entire graph
            // when a short exact search can already certify the optimum.
            if query.constrained() && self.prepared.meter_priced.get().is_none() {
                witness = query.point_within(&gates, &lower_remaining, &mut masks)?;
            }
            (lower_remaining_meters, priced) = if witness.is_none() && query.constrained() {
                let meters = prepared.point_costs(
                    Sweep::EndMeters,
                    !self.reversed,
                    &query.terminal_seeds(0., 1.),
                    self.prepared.meters(k, opt).directions(!self.reversed),
                    1.,
                );
                let priced = self
                    .prepared
                    .meter_priced(k, opt)
                    .iter()
                    .enumerate()
                    .map(|(index, (per_meter, bounds))| {
                        let directions = bounds.directions(!self.reversed);
                        let remaining = prepared.point_costs(
                            Sweep::ChargedEnd(index),
                            !self.reversed,
                            &query.terminal_seeds(1., *per_meter),
                            directions,
                            1.,
                        );
                        let through_gates = if reached {
                            let seeds = dated(*per_meter, &|rank| remaining[rank]);
                            prepared.point_costs(
                                Sweep::ChargedGate(index),
                                !self.reversed,
                                &seeds,
                                directions,
                                1.,
                            )
                        } else {
                            Arc::default()
                        };
                        // The bounds are rounded down; the charge they take
                        // back for each unused metre is rounded up.
                        temporal::Priced {
                            per_meter: per_meter * (1. + 1e-9),
                            remaining,
                            through_gates,
                        }
                    })
                    .collect();
                (meters, priced)
            } else {
                (Arc::default(), Vec::new())
            };
            query.lower_remaining_meters = &lower_remaining_meters;
            query.priced = &priced;
        }
        if witness.is_none() {
            witness = query.point(&gates, &lower_remaining, &mut masks)?;
        }
        if let Some(witness) = witness {
            let result = materialize(&witness, self.reversed)?
                .ok_or("Bicycle hierarchy point witness could not be verified")?;
            if (result.elapsed - witness.elapsed).abs() > 1e-5 {
                return Err(
                    "Bicycle hierarchy point clocks disagree with the unpacked path".into(),
                );
            }
            if feasible
                .as_ref()
                .is_none_or(|other| result.cost < other.cost)
            {
                feasible = Some(result);
            }
        }
        Ok(feasible)
    }
}

/// The movements every point query on one profile admits — dated movements
/// any time of the week allows, nothing private — and the metrics after
/// admitting them, which queries extend for their endpoints.
pub(super) struct Guarded {
    allowed: Vec<bool>,
    guarded: Vec<(u32, u32)>,
    admitted: scoped::Admitted,
    lengths: std::sync::OnceLock<(Weights, scoped::Admitted)>,
}

impl Prepared {
    fn guard(
        &self,
        kernel: &BikeKernel,
        opt: BikeOptions,
        dated: bool,
    ) -> Result<&Guarded, String> {
        self.guards[usize::from(dated)]
            .get_or_init(|| {
                let moves = &self.movements;
                let mut masks = SurfaceMasks::new(1);
                let mut allowed: Vec<_> = moves
                    .roads
                    .iter()
                    .zip(&moves.dynamic)
                    .map(|(&road, &dynamic)| !dynamic && public(kernel, opt, road))
                    .collect();
                let reference = dated_reference(dated)?;
                let mut guarded = Vec::new();
                for (from, road, range) in &moves.timed {
                    if public(kernel, opt, *road) {
                        dated_inputs(
                            kernel,
                            moves,
                            *from,
                            *road,
                            range,
                            reference,
                            masks.all,
                            &mut allowed,
                            &mut guarded,
                        )?;
                    }
                }
                let mut metric = scoped::Metric::new(&self.hierarchy, &masks);
                metric.admit(
                    kernel,
                    moves,
                    opt,
                    guarded.iter().copied(),
                    &mut masks,
                    None,
                );
                Ok(Guarded {
                    allowed,
                    guarded,
                    admitted: metric.admitted(masks),
                    lengths: std::sync::OnceLock::new(),
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The shared admission on the distance metric, built on first use.
    fn lengths<'a>(
        &'a self,
        kernel: &BikeKernel,
        opt: BikeOptions,
        guard: &'a Guarded,
    ) -> (&'a Weights, &'a scoped::Admitted) {
        let (lengths, admitted) = guard.lengths.get_or_init(|| {
            let lengths = Weights::distance(kernel, &self.movements, &self.hierarchy.graph, opt);
            let mut masks = guard.admitted.masks.clone();
            let mut metric = scoped::Metric::weighted(&self.hierarchy, &lengths, &masks);
            metric.admit_weighted(
                kernel,
                &self.movements,
                opt,
                guard.guarded.iter().copied(),
                &mut masks,
                None,
                |road| kernel.distances[road as usize] as f64 / 100.,
            );
            let admitted = metric.admitted(masks);
            (lengths, admitted)
        });
        (lengths, admitted)
    }
}

/// Usable without private access.
fn public(k: &BikeKernel, opt: BikeOptions, road: u32) -> bool {
    k.allowed_edge(road, opt) && k.attributes[road as usize] & (1 << 22) == 0
}

/// Dated movements are admitted as any time of the week allows them; a
/// dated query is classified against one fixed reference clock.
fn dated_reference(dated: bool) -> Result<Option<BikeClock>, String> {
    dated
        .then(|| BikeClock::service("2026-01-05", "UTC", 0.))
        .transpose()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep the admission inputs explicit."
)]
fn dated_inputs(
    k: &BikeKernel,
    moves: &MovementGraph,
    from: u32,
    road: u32,
    range: &std::ops::Range<usize>,
    reference: Option<BikeClock>,
    all: u32,
    allowed: &mut [bool],
    guarded: &mut Vec<(u32, u32)>,
) -> Result<(), String> {
    let (states, _, _) = possible_successors(k, &moves.states, from, road, reference, 0., 604799.)?;
    for i in range.clone() {
        if states.contains(&moves.input.head[i]) {
            allowed[i] = true;
            guarded.push((i as u32, all));
        }
    }
    Ok(())
}

/// Allowed movements, and the inputs a query admits beyond the shared ones.
type EndpointInputs = (Vec<bool>, Vec<(u32, u32)>);

/// For endpoints that reach private components: the movements they may
/// use, and the inputs the shared admission lacks — their private movements
/// and the dated movements on private roads they reach.
fn endpoint_inputs(
    k: &BikeKernel,
    moves: &MovementGraph,
    opt: BikeOptions,
    access: &HashSet<u32>,
    shared: &Guarded,
    dated: bool,
    all: u32,
) -> Result<EndpointInputs, String> {
    let reached = |road: u32| {
        k.allowed_edge(road, opt)
            && k.attributes[road as usize] & (1 << 22) != 0
            && access.contains(&k.destination_components[k.source(road) as usize])
    };
    // Public roads and their dated turns already have the profile's exact
    // admission. Only private movements can differ between endpoint pairs.
    let mut allowed = shared.allowed.clone();
    let mut extra = Vec::new();
    for &(component, input) in &moves.private {
        let i = input as usize;
        if access.contains(&component) && !moves.dynamic[i] && k.allowed_edge(moves.roads[i], opt) {
            allowed[i] = true;
            extra.push((input, all));
        }
    }
    let reference = dated_reference(dated)?;
    for (from, road, range) in &moves.timed {
        if reached(*road) {
            dated_inputs(
                k,
                moves,
                *from,
                *road,
                range,
                reference,
                all,
                &mut allowed,
                &mut extra,
            )?;
        }
    }
    Ok((allowed, extra))
}

#[cfg(test)]
mod bound_cache_tests {
    use super::*;

    #[test]
    fn timed_point_routes_need_no_citywide_elapsed_metric() {
        const ROAD: u32 = (30 << 8) | (15 << 14) | (2 << 3);
        let nodes = [[0., 0.], [0.001, 0.], [0.002, 0.], [0.001, 0.001]];
        let mut k = crate::bike::tests::fixture(
            &nodes,
            &[
                (0, 1, 10000, 10, ROAD),
                (1, 2, 10000, 20, ROAD),
                (0, 3, 10000, 30, ROAD),
                (3, 2, 20000, 30, ROAD),
            ],
            &[],
        );
        let gate = k.ways.iter().position(|&way| way == 20).unwrap();
        k.windows.schedules = vec![vec![(481, 483)]];
        k.attributes[gate] |= TIMED_EDGE;
        k.edge_windows.insert(gate as u32, 1);
        let clock =
            |seconds| Some(BikeClock::service("2026-11-02", "America/New_York", seconds).unwrap());
        for profile in [Profile::Balanced, Profile::Fast, Profile::Quiet] {
            let opt = BikeOptions {
                profile,
                ..Default::default()
            };
            let (prepared, _) = k.hierarchy(opt).unwrap();
            // The distance limit excludes the detour. Wait for the gate
            // on departure and traverse the same road just before closing.
            let forward = k
                .route_at(nodes[0], nodes[2], opt, 0., 4.8, 250., clock(28800.))
                .unwrap();
            let reverse = k
                .route_arrive_at(nodes[0], nodes[2], opt, 0., 4.8, 250., clock(28960.))
                .unwrap();
            assert_eq!((forward.status, reverse.status), ("ready", "ready"));
            assert!(forward.legs.iter().any(|l| l.wait_before_seconds > 0.));
            assert!(prepared.physical.get().is_none());
        }
    }

    #[test]
    fn private_access_extends_only_the_requested_components_and_clock() {
        const PUBLIC: u32 = (30 << 8) | (15 << 14) | (2 << 3);
        const PRIVATE: u32 = PUBLIC | (1 << 22);
        let nodes = std::array::from_fn::<_, 6, _>(|i| [i as f64 * 0.001, 0.]);
        let mut k = crate::bike::tests::fixture(
            &nodes,
            &[
                (0, 1, 10000, 10, PRIVATE),
                (1, 2, 10000, 20, PUBLIC),
                (2, 3, 10000, 30, PUBLIC),
                (3, 4, 10000, 40, PRIVATE),
                (4, 5, 10000, 50, PRIVATE),
            ],
            &[],
        );
        k.windows.schedules = vec![vec![(480, 540)]];
        for road in [1, 3] {
            k.attributes[road] |= TIMED_EDGE;
            k.edge_windows.insert(road as u32, 1);
        }
        let opt = BikeOptions::default();
        let (prepared, _) = k.hierarchy(opt).unwrap();
        let moves = &prepared.movements;
        let a = k.destination_components[0];
        let b = k.destination_components[3];
        assert_ne!(a, b);
        for dated in [true, false] {
            let guard = prepared.guard(&k, opt, dated).unwrap();
            for access in [
                HashSet::from([a]),
                HashSet::from([b]),
                HashSet::from([a, b]),
                HashSet::new(),
            ] {
                let (allowed, extras) =
                    endpoint_inputs(&k, moves, opt, &access, guard, dated, 1).unwrap();
                for (i, &road) in moves.roads.iter().enumerate() {
                    let permitted = dated || !matches!(road, 1 | 3);
                    let public = matches!(road, 1 | 2);
                    let component = k.destination_components[k.source(road) as usize];
                    let local = !public && access.contains(&component);
                    assert_eq!(guard.allowed[i], public && permitted);
                    assert_eq!(allowed[i], (public || local) && permitted);
                    assert_eq!(extras.contains(&(i as u32, 1)), local && permitted);
                }
            }
        }
    }

    #[test]
    fn point_bounds_match_static_sweep_inputs_and_respect_the_memory_limit() {
        let mut cache = PointBounds::default();
        let seeds = [(1, 0.), (3, 2.)];
        let costs = Arc::new(vec![0., 3.]);
        cache.put(Sweep::EndPrice, false, &seeds, 0.8, &costs);
        let hit = cache.get(Sweep::EndPrice, false, &seeds, 0.8).unwrap();
        assert!(Arc::ptr_eq(&hit, &costs));
        for (sweep, reverse, seeds, divisor) in [
            (Sweep::StartPrice, false, seeds, 0.8),
            (Sweep::EndPrice, true, seeds, 0.8),
            (Sweep::EndPrice, false, [seeds[1], seeds[0]], 0.8),
            (Sweep::EndPrice, false, [(1, -0.), seeds[1]], 0.8),
            (Sweep::EndPrice, false, seeds, 1.),
        ] {
            assert!(cache.get(sweep, reverse, &seeds, divisor).is_none());
        }
        let original_bytes = cache.bytes;
        let oversized = Arc::new(Vec::with_capacity(PointBounds::LIMIT / 8));
        cache.put(Sweep::EndPrice, true, &seeds, 1., &oversized);
        assert_eq!(cache.bytes, original_bytes);
        assert!(cache.get(Sweep::EndPrice, true, &seeds, 1.).is_none());
        assert!(cache.get(Sweep::EndPrice, false, &seeds, 0.8).is_some());
        cache.put(Sweep::EndPrice, true, &seeds, 1., &costs);
        assert_eq!(cache.bytes, original_bytes);
        assert!(cache.get(Sweep::EndPrice, false, &seeds, 0.8).is_none());
    }
}
