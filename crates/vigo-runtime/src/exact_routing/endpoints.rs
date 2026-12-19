//! A point query needs the best road attachment pair, not a full distance
//! matrix. Carry all tied entrances through one upward and one downward
//! hierarchy pass. Only the winning paths need a witness.

use super::{Candidate, DriveCch, Objective};
use cch::{CchView, INF_WEIGHT, MetricView, paged::PagedVec};
use smallvec::SmallVec;

#[derive(Clone, Copy)]
pub(super) struct Pair<'a> {
    pub(super) origins: &'a [Candidate],
    pub(super) targets: &'a [Candidate],
    pub(super) limit: u32,
}

impl Candidate {
    fn offset(self, objective: Objective<'_>) -> u32 {
        match objective {
            Objective::Time => self.snap_time_units,
            Objective::Distance(_) => self.snap_distance_units,
        }
    }
}

pub(super) struct Winners {
    pub(super) cost: u64,
    pub(super) pairs: SmallVec<[(usize, usize); 2]>,
}

impl Winners {
    fn empty() -> Self {
        Self {
            cost: u64::MAX,
            pairs: SmallVec::new(),
        }
    }

    fn offer(&mut self, cost: u64, i: usize, j: usize) {
        if cost < self.cost {
            self.cost = cost;
            self.pairs.clear();
        }
        if cost == self.cost {
            self.pairs.push((i, j));
        }
    }
}

#[derive(Clone, Copy)]
struct Label {
    cost: u32,
    origins: u32,
}

impl Label {
    const NEW: Self = Self {
        cost: u32::MAX,
        origins: 0,
    };
    const NONE: Self = Self {
        cost: INF_WEIGHT,
        origins: 0,
    };

    #[inline]
    fn relax(&mut self, via: Self, edge: u32) {
        // Both operands are bounded by INF_WEIGHT (2^31 - 1).
        let cost = via.cost + edge;
        if cost < self.cost {
            self.cost = cost;
            self.origins = via.origins;
        } else if cost == self.cost {
            self.origins |= via.origins;
        }
    }
}

pub(super) struct Search {
    labels: PagedVec<Label>,
    chain: Vec<u32>,
}

impl Search {
    pub(super) fn new(nodes: usize) -> Self {
        Self {
            labels: PagedVec::new(nodes, Label::NEW),
            chain: Vec::new(),
        }
    }

    #[cfg(all(feature = "standalone", not(feature = "node")))]
    pub(super) fn bytes(&self) -> usize {
        self.labels.byte_length() + self.chain.capacity() * size_of::<u32>()
    }

    fn mark(&mut self, graph: &CchView<'_>, node: u32) {
        let start = self.chain.len();
        let mut rank = graph.rank[node as usize];
        while rank != u32::MAX && self.labels[rank as usize].cost == u32::MAX {
            self.chain.push(rank);
            self.labels[rank as usize] = Label::NONE;
            rank = graph.elimination_tree_parent[rank as usize];
        }
        // The parent of this branch is already in the list. Appending its
        // descendants parent first preserves that invariant across branches.
        self.chain[start..].reverse();
    }

    pub(super) fn select(
        &mut self,
        cch: &mut DriveCch,
        objective: Objective<'_>,
        pair: Pair<'_>,
    ) -> Winners {
        let Pair {
            origins,
            targets,
            limit,
        } = pair;
        let mut best = Winners::empty();
        if let ([a], [b]) = (origins, targets) {
            // Unpack the only pair directly. A cap still applies to its path.
            if a.snap_distance_units + b.snap_distance_units <= limit {
                best.offer(u64::from(a.offset(objective) + b.offset(objective)), 0, 0);
            }
            return best;
        }
        let longest = |ends: &[Candidate]| {
            ends.iter()
                .map(|c| c.snap_distance_units)
                .max()
                .unwrap_or(0)
        };
        // A single mask per node suffices when every pair of snaps fits.
        // Otherwise the cheapest arrival can exclude a legal shorter snap.
        if origins.len() <= u32::BITS as usize && longest(origins) + longest(targets) <= limit {
            self.sweep(
                cch.structure(),
                cch.metric(objective),
                pair,
                objective,
                &mut best,
            );
            if !best.pairs.is_empty() {
                // Match the existing row-major tie order.
                best.pairs.sort_unstable();
                return best;
            }
        }
        // Also handles sums of legal snap and graph offsets outside the
        // hierarchy's finite cost range. Keep the final sum in u64.
        let nodes = |ends: &[Candidate]| ends.iter().map(|c| c.node).collect::<Vec<_>>();
        let costs = cch.distances(objective, &nodes(origins), &nodes(targets));
        for (i, a) in origins.iter().enumerate() {
            for (j, b) in targets.iter().enumerate() {
                let cost = costs[i * targets.len() + j];
                if cost != INF_WEIGHT && a.snap_distance_units + b.snap_distance_units <= limit {
                    best.offer(
                        u64::from(cost) + u64::from(a.offset(objective) + b.offset(objective)),
                        i,
                        j,
                    );
                }
            }
        }
        best
    }

    fn sweep(
        &mut self,
        graph: CchView<'_>,
        metric: MetricView<'_>,
        pair: Pair<'_>,
        objective: Objective<'_>,
        best: &mut Winners,
    ) {
        self.labels.recycle(Label::NEW);
        self.chain.clear();
        for target in pair.targets {
            self.mark(&graph, target.node);
        }
        let split = self.chain.len();
        for (i, origin) in pair.origins.iter().enumerate() {
            self.mark(&graph, origin.node);
            let rank = graph.rank[origin.node as usize] as usize;
            self.labels[rank].relax(
                Label {
                    cost: origin.offset(objective),
                    origins: 1 << i,
                },
                0,
            );
        }
        let arcs = |i: usize| graph.up_first_out[i] as usize..graph.up_first_out[i + 1] as usize;
        for &x in self.chain.iter().rev() {
            let current = self.labels[x as usize];
            if current.cost == INF_WEIGHT {
                continue;
            }
            for a in arcs(x as usize) {
                self.labels[graph.up_head[a] as usize].relax(current, metric.forward[a]);
            }
        }
        for &x in &self.chain[..split] {
            let mut current = self.labels[x as usize];
            for a in arcs(x as usize) {
                current.relax(self.labels[graph.up_head[a] as usize], metric.backward[a]);
            }
            self.labels[x as usize] = current;
        }
        for (j, target) in pair.targets.iter().enumerate() {
            let label = self.labels[graph.rank[target.node as usize] as usize];
            let cost = label.cost + target.offset(objective);
            if cost >= INF_WEIGHT || u64::from(cost) > best.cost {
                continue;
            }
            let mut bits = label.origins;
            while bits != 0 {
                best.offer(u64::from(cost), bits.trailing_zeros() as usize, j);
                bits &= bits - 1;
            }
        }
    }
}
