//! Reverse PHAST, with the descending pass restricted to requested nodes.
//! Every higher neighbour lies on the node's elimination-tree chain.
//! The target sweep and each new label need only those ancestors.

use super::{DriveKernel, Objective};
use cch::{INF_WEIGHT, paged::PagedVec};

pub(super) type Exits = std::collections::BTreeMap<u32, smallvec::SmallVec<[(f64, f64); 1]>>;

// Both metrics use hundredths. Price distance at several rates in m/s
// to bound slow shortcuts as well as fast detours. These rates affect
// pruning only. No speed limit or change to the objective is imposed.
const RATES: [u32; 3] = [4, 10, 24];

#[derive(Clone, Copy)]
pub(super) struct Cost {
    pub(super) time: u32,
    pub(super) distance: u32,
    combined: [u32; RATES.len()],
    included: bool,
    settled: bool,
}

impl Cost {
    const UNREACHED: Self = Self {
        time: INF_WEIGHT,
        distance: INF_WEIGHT,
        combined: [u32::MAX; RATES.len()],
        included: false,
        settled: false,
    };
    const ZERO: Self = Self {
        time: 0,
        distance: 0,
        combined: [0; RATES.len()],
        included: false,
        settled: false,
    };

    fn improve(&mut self, next: Self, time: u32, distance: u32) {
        self.time = self.time.min(next.time.saturating_add(time));
        self.distance = self.distance.min(next.distance.saturating_add(distance));
        for (i, rate) in RATES.into_iter().enumerate() {
            let edge = time.saturating_mul(rate).saturating_add(distance);
            self.combined[i] = self.combined[i].min(next.combined[i].saturating_add(edge));
        }
    }

    // Each hierarchy arc's independent minima lower-bound the costs of
    // *every* road path it represents. Their weighted sum therefore gives
    // a lower bound on v * time + distance along the same path, even when
    // the two minima are realized by different roads. For a path of length
    // at most D, ceil((bound - D)/v) cannot exceed its integral travel time.
    #[inline]
    pub(super) fn estimate(self, units_left: f64) -> f64 {
        if self.distance >= INF_WEIGHT || f64::from(self.distance) > units_left {
            return f64::INFINITY;
        }
        let mut estimate = self.time;
        for (i, rate) in RATES.into_iter().enumerate() {
            estimate = estimate.max(
                self.combined[i]
                    .saturating_sub(units_left as u32)
                    .div_ceil(rate),
            );
        }
        f64::from(estimate)
    }
}

pub(super) struct Bounds {
    values: PagedVec<Cost>,
    pending: Vec<u32>,
}

impl Bounds {
    pub(super) fn new(kernel: &DriveKernel, targets: &Exits) -> Self {
        let graph = kernel.cch.structure();
        let time = kernel.cch.metric(Objective::Time);
        let distance = kernel
            .cch
            .metric(Objective::Distance(kernel.open_distance_metric.as_ref()));
        let mut bounds = Self {
            values: PagedVec::new(graph.rank.len(), Cost::UNREACHED),
            pending: Vec::new(),
        };
        for (&node, exits) in targets {
            let rank = graph.rank[node as usize];
            bounds.include(&graph, rank);
            let cost = &mut bounds.values[rank as usize];
            for &(t, d) in exits {
                cost.improve(Cost::ZERO, t as u32, d as u32);
            }
        }
        // Ascending rank is a topological order of the upward arcs.
        bounds.pending.sort_unstable();
        for x in bounds.pending.drain(..) {
            let x = x as usize;
            let current = bounds.values[x];
            for arc in graph.up_first_out[x] as usize..graph.up_first_out[x + 1] as usize {
                let next = graph.up_head[arc] as usize;
                bounds.values[next].improve(current, time.backward[arc], distance.backward[arc]);
            }
        }
        bounds
    }

    fn include(&mut self, graph: &cch::CchView<'_>, mut x: u32) {
        while x != u32::MAX && !self.values[x as usize].included {
            self.pending.push(x);
            self.values[x as usize].included = true;
            x = graph.elimination_tree_parent[x as usize];
        }
    }

    #[inline]
    pub(super) fn at(&mut self, kernel: &DriveKernel, node: usize) -> Cost {
        let graph = kernel.cch.structure();
        let rank = graph.rank[node];
        let value = self.values[rank as usize];
        if value.settled {
            return value;
        }
        self.descend(kernel, graph, rank)
    }

    fn descend(&mut self, kernel: &DriveKernel, graph: cch::CchView<'_>, rank: u32) -> Cost {
        let time = kernel.cch.metric(Objective::Time);
        let distance = kernel
            .cch
            .metric(Objective::Distance(kernel.open_distance_metric.as_ref()));
        // Known ancestors from the upward sweep can still be unsettled.
        let mut x = rank;
        while x != u32::MAX && !self.values[x as usize].settled {
            self.pending.push(x);
            x = graph.elimination_tree_parent[x as usize];
        }
        while let Some(x) = self.pending.pop() {
            let x = x as usize;
            let mut best = self.values[x];
            for arc in graph.up_first_out[x] as usize..graph.up_first_out[x + 1] as usize {
                let next = self.values[graph.up_head[arc] as usize];
                debug_assert!(next.settled);
                best.improve(next, time.forward[arc], distance.forward[arc]);
            }
            best.settled = true;
            self.values[x] = best;
        }
        self.values[rank as usize]
    }
}
