//! One-shot elimination-tree distance matrix.

use crate::bundle::{CchView, MetricView};

/// Compute a full `sources × targets` distance matrix. Row-major; element
/// `[i * targets.len() + j]` is the distance from `sources[i]` to
/// `targets[j]`. [`crate::INF_WEIGHT`] means unreachable.
///
/// `sources` and `targets` are ORIGINAL dense node ids. This matches
/// routingkit's `cch_compute_distance_matrix` except the unreachable sentinel:
/// this function returns [`crate::INF_WEIGHT`] (`= i32::MAX`) where some
/// routingkit paths return `u32::MAX`.
///
/// It validates the structure and builds its order on every call; repeated
/// matrices on one structure belong on a [`crate::PathQuery`].
#[must_use]
pub fn distance_matrix(
    cch: &CchView,
    metric: &MetricView,
    sources: &[u32],
    targets: &[u32],
) -> Vec<u32> {
    if sources.is_empty() || targets.is_empty() {
        return Vec::new();
    }
    crate::PathQuery::new(cch).distance_matrix(metric, sources, targets)
}

/// Least cost from every node to the nearest of `targets`, each `(node,
/// start)` charging `start` on arrival. Indexed by ORIGINAL dense node id;
/// [`crate::INF_WEIGHT`] means no target is reachable.
///
/// Reverse PHAST: the targets' elimination-tree chains are relaxed upward in
/// rank order, then one sweep over every node from the highest rank down adds
/// the upward part of each path. Every least-cost CCH path climbs to its
/// highest node and then descends along that node's chain to a target, so the
/// costs equal a full reverse Dijkstra's over the customized input weights.
#[must_use]
pub fn distances_to_targets(
    cch: &CchView,
    metric: &MetricView,
    targets: &[(u32, u32)],
) -> Vec<u32> {
    use crate::INF_WEIGHT;
    use crate::bundle::INVALID_ID;
    let n = cch.node_count() as usize;
    let (up_first_out, up_head) = (cch.up_first_out, cch.up_head);
    let elim = cch.elimination_tree_parent;
    let (forward, backward) = (metric.forward, metric.backward);
    let arcs = |x: usize| up_first_out[x] as usize..up_first_out[x + 1] as usize;
    let mut cost = vec![INF_WEIGHT; n];
    let mut on_chain = vec![false; n];
    let mut chain = Vec::new();
    for &(target, start) in targets {
        let t = cch.rank[target as usize];
        cost[t as usize] = cost[t as usize].min(start);
        let mut x = t;
        while x != INVALID_ID && !on_chain[x as usize] {
            on_chain[x as usize] = true;
            chain.push(x);
            x = elim[x as usize];
        }
    }
    // Up-arcs lead to chain ancestors of higher rank: ascending rank settles
    // each chain node before it is relaxed.
    chain.sort_unstable();
    for &x in &chain {
        let cx = cost[x as usize];
        if cx >= INF_WEIGHT {
            continue;
        }
        for arc in arcs(x as usize) {
            // `backward` weighs the arc from its higher head down to x.
            let candidate = cx.saturating_add(backward[arc]);
            let slot = &mut cost[up_head[arc] as usize];
            if candidate < *slot {
                *slot = candidate;
            }
        }
    }
    for x in (0..n).rev() {
        let mut best = cost[x];
        for arc in arcs(x) {
            // `forward` weighs the arc from x up to its head.
            let cy = cost[up_head[arc] as usize];
            if cy < INF_WEIGHT {
                best = best.min(cy.saturating_add(forward[arc]));
            }
        }
        cost[x] = best;
    }
    cch.rank.iter().map(|&x| cost[x as usize]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reverse Dijkstra over the input arcs: least cost from every node to
    /// the nearest seeded target.
    fn reverse_dijkstra(graph: &crate::graph::Graph, targets: &[(u32, u32)]) -> Vec<u32> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        let n = graph.first_out.len() - 1;
        let mut incoming = vec![vec![]; n];
        for tail in 0..n {
            for arc in graph.first_out[tail] as usize..graph.first_out[tail + 1] as usize {
                incoming[graph.head[arc] as usize].push((tail, graph.weight[arc]));
            }
        }
        let mut cost = vec![crate::INF_WEIGHT; n];
        let mut queue = BinaryHeap::new();
        for &(node, start) in targets {
            if start < cost[node as usize] {
                cost[node as usize] = start;
                queue.push(Reverse((start, node as usize)));
            }
        }
        while let Some(Reverse((c, node))) = queue.pop() {
            if c > cost[node] {
                continue;
            }
            for &(tail, weight) in &incoming[node] {
                let candidate = c.saturating_add(weight);
                if candidate < cost[tail] {
                    cost[tail] = candidate;
                    queue.push(Reverse((candidate, tail)));
                }
            }
        }
        cost
    }

    #[test]
    fn distances_to_targets_match_a_reverse_dijkstra() {
        let mut seed = 0x2545_f491_u64;
        let mut next = |bound: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            u32::try_from(seed % u64::from(bound)).unwrap()
        };
        for case in 0..40 {
            let n = 20 + next(60);
            // Directed arcs, parallel arcs, loops and unreachable parts included.
            let mut arcs: Vec<(u32, u32, u32)> = (0..n * 3)
                .map(|_| (next(n), next(n), 1 + next(50)))
                .collect();
            arcs.sort_unstable();
            let mut first_out = vec![0_u32; n as usize + 1];
            for &(tail, _, _) in &arcs {
                first_out[tail as usize + 1] += 1;
            }
            for i in 0..n as usize {
                first_out[i + 1] += first_out[i];
            }
            let graph = crate::graph::Graph {
                first_out,
                head: arcs.iter().map(|a| a.1).collect(),
                weight: arcs.iter().map(|a| a.2).collect(),
            };
            let mut order: Vec<u32> = (0..n).collect();
            for i in (1..order.len()).rev() {
                order.swap(i, next(u32::try_from(i).unwrap() + 1) as usize);
            }
            let cch = crate::Cch::build(&graph, &order);
            let metric = cch.customize(&graph.weight);
            let targets: Vec<(u32, u32)> = (0..=case % 4).map(|_| (next(n), next(30))).collect();
            assert_eq!(
                distances_to_targets(&cch.view(), &metric.view(), &targets),
                reverse_dijkstra(&graph, &targets),
                "case {case}"
            );
        }
    }
}
