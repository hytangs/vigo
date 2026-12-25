use super::*;

#[test]
fn sparse_buckets_cross_bitmap_boundaries_and_reject_corruption() {
    let nodes = 137;
    let mut graph = cch::graph::Graph {
        first_out: vec![0],
        head: Vec::new(),
        weight: Vec::new(),
    };
    for node in 0..nodes {
        if node + 1 < nodes {
            graph.head.push(node + 1);
            graph.weight.push(3);
        }
        if node > 0 && node % 9 != 0 {
            graph.head.push(node - 1);
            graph.weight.push(7);
        }
        graph.first_out.push(graph.head.len() as u32);
    }
    let structure = cch::Cch::build(&graph, &cch::degree_order(&graph));
    let metric = structure.customize(&graph.weight);
    let targets: Vec<_> = (0..nodes).step_by(3).collect();
    let mut buckets =
        build_cch_target_buckets(&structure.view(), metric.view().backward, &targets, 75).unwrap();
    buckets.validate(nodes as usize, targets.len(), 75).unwrap();
    let mut query = DynamicCchQuery::new(0);
    for source in 0..nodes {
        let expected = reference_distances(&graph, &[(source, 0)]);
        let (indices, distances, _) = query.range_targets(
            &structure.view(),
            metric.view().forward,
            &buckets,
            &[(source, 0)],
            75,
            targets.len(),
        );
        let mut actual = vec![cch::INF_WEIGHT; targets.len()];
        for (&index, &distance) in indices.iter().zip(distances) {
            actual[index as usize] = distance;
        }
        assert_eq!(
            actual,
            targets
                .iter()
                .map(|&t| if expected[t as usize] <= 75 {
                    expected[t as usize]
                } else {
                    cch::INF_WEIGHT
                })
                .collect::<Vec<_>>()
        );
    }
    if let CchBucketStorage::Owned { offsets, .. } = &mut buckets.storage {
        offsets[1 + 2 * 3 + 2] |= 1 << 31; // Beyond node_count in the last bitmap.
    }
    assert!(buckets.validate(nodes as usize, targets.len(), 75).is_err());
}

fn fixture(seed: u32) -> cch::graph::Graph {
    let mut state = seed;
    let mut first_out = vec![0];
    let mut head = Vec::new();
    let mut weight = Vec::new();
    for source in 0..31 {
        for target in 0..31 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            // Keep node 30 isolated and retain zero-weight edges and asymmetry.
            if source != target && source != 30 && target != 30 && state % 11 < 2 {
                head.push(target);
                weight.push((state >> 16) % 29);
            }
        }
        first_out.push(head.len() as u32);
    }
    cch::graph::Graph {
        first_out,
        head,
        weight,
    }
}

fn reference_distances(graph: &cch::graph::Graph, sources: &[(u32, u32)]) -> Vec<u32> {
    let mut distances = vec![cch::INF_WEIGHT; graph.first_out.len() - 1];
    let mut visited = vec![false; distances.len()];
    for &(node, initial) in sources {
        distances[node as usize] = distances[node as usize].min(initial);
    }
    for _ in 0..distances.len() {
        let Some(node) = (0..distances.len())
            .filter(|&node| !visited[node])
            .min_by_key(|&node| distances[node])
        else {
            break;
        };
        if distances[node] == cch::INF_WEIGHT {
            break;
        }
        visited[node] = true;
        for edge in graph.first_out[node] as usize..graph.first_out[node + 1] as usize {
            let target = graph.head[edge] as usize;
            distances[target] =
                distances[target].min(distances[node].saturating_add(graph.weight[edge]));
        }
    }
    distances
}

#[test]
fn reusable_cch_targets_match_dijkstra_after_empty_queries_and_epoch_wrap() {
    for seed in 1..=16 {
        let graph = fixture(seed);
        let structure = cch::Cch::build(&graph, &cch::degree_order(&graph));
        let metric = structure.customize(&graph.weight);
        let view = structure.view();
        let mut query = DynamicCchQuery::new(0);
        for round in 0..9 {
            if round == 4 {
                query.generation = u32::MAX;
            }
            let targets = if round % 3 == 0 {
                vec![30, 2, 0, 2]
            } else {
                (0..31).rev().collect::<Vec<_>>()
            };
            for sources in [
                vec![(0, 7), (13, 2), (0, 1)],
                vec![],
                vec![(30, 0)],
                vec![(13, 0)],
            ] {
                let expected = reference_distances(&graph, &sources);
                assert_eq!(
                    query.distances(&view, &metric.view(), &sources, &targets),
                    targets
                        .iter()
                        .map(|&node| expected[node as usize])
                        .collect::<Vec<_>>()
                );
                assert!(
                    query
                        .distances(&view, &metric.view(), &sources, &[])
                        .is_empty()
                );
            }
        }
        let targets = vec![30, 2, 0, 2, 13, 29];
        for maximum in [0, 14, 28, cch::INF_WEIGHT - 1] {
            let buckets =
                build_cch_target_buckets(&view, metric.view().backward, &targets, maximum).unwrap();
            for sources in [vec![], vec![(0, 7), (13, 2)], vec![(30, 0)], vec![(13, 0)]] {
                let expected = reference_distances(&graph, &sources);
                let (indices, distances, _) = query.range_targets(
                    &view,
                    metric.view().forward,
                    &buckets,
                    &sources,
                    maximum,
                    targets.len(),
                );
                let mut actual = vec![cch::INF_WEIGHT; targets.len()];
                for (&index, &distance) in indices.iter().zip(distances) {
                    actual[index as usize] = distance;
                }
                assert_eq!(
                    actual,
                    targets
                        .iter()
                        .map(|&node| {
                            let distance = expected[node as usize];
                            if distance <= maximum {
                                distance
                            } else {
                                cch::INF_WEIGHT
                            }
                        })
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    query.distances(&view, &metric.view(), &sources, &targets),
                    targets
                        .iter()
                        .map(|&node| expected[node as usize])
                        .collect::<Vec<_>>()
                );
            }
        }
    }
}

#[test]
fn street_passes_match_dijkstra_for_any_number_of_places() {
    let mut state = 7_u32;
    let mut next = |bound: u32| {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        (state >> 16) % bound
    };
    let mut sweep = street_sweep::StreetSweep::new();
    for seed in 1..=12 {
        let graph = fixture(seed);
        let structure = cch::Cch::build(&graph, &cch::degree_order(&graph));
        let metric = structure.customize(&graph.weight);
        let view = structure.view();
        for count in [1, 2, 3, 5, 16] {
            let targets: Vec<_> = (0..1 + next(20)).map(|_| next(31)).collect();
            let limit = [40, cch::INF_WEIGHT - 1][seed as usize % 2];
            let metric = metric.view();
            let mut toward = sweep.toward(&view, metric.forward, metric.backward, &targets);
            // The next pass starts from other places.
            for _ in 0..3 {
                let places: Vec<Vec<_>> = (0..count)
                    .map(|_| (0..next(4)).map(|_| (next(31), next(30))).collect())
                    .collect();
                let expected: Vec<_> = places
                    .iter()
                    .map(|sources| reference_distances(&graph, sources))
                    .collect();
                for (&target, row) in targets.iter().zip(toward.pass(&places, limit)) {
                    for (expected, &distance) in expected.iter().zip(row) {
                        let expected = expected[target as usize];
                        assert!(distance == expected || distance.min(expected) > limit);
                    }
                }
            }
        }
    }
}

#[test]
fn owned_and_borrowed_paths_match_one_shot_across_metric_changes() {
    for seed in 1..=8 {
        let graph = fixture(seed);
        let structure = cch::Cch::build(&graph, &cch::degree_order(&graph));
        let metrics = [
            structure.customize(&graph.weight),
            structure.customize(
                &graph
                    .weight
                    .iter()
                    .map(|weight| 30 - weight)
                    .collect::<Vec<_>>(),
            ),
            // Closing every arc must not inherit finite labels from the old metric.
            structure.customize(&vec![cch::INF_WEIGHT; graph.weight.len()]),
        ];
        let mut owned = cch::OwnedPathQuery::new(structure);
        for metric in [&metrics[0], &metrics[1], &metrics[2], &metrics[0]] {
            for source in 0..31 {
                for target in (0..31).rev() {
                    let expected =
                        cch::node_path(&owned.structure().view(), &metric.view(), source, target);
                    assert_eq!(owned.path(&metric.view(), source, target), expected);
                    let view = owned.structure().view();
                    let mut borrowed = cch::PathQuery::new(&view);
                    assert_eq!(borrowed.path(&metric.view(), source, target), expected);
                    assert_eq!(
                        borrowed.path(&metric.view(), target, source),
                        cch::node_path(&view, &metric.view(), target, source)
                    );
                }
                let targets = [source, 30, 2, source, 0, 29, 2];
                let view = owned.structure().view();
                let mut borrowed = cch::PathQuery::new(&view);
                assert!(borrowed.paths_from(&metric.view(), source, &[]).is_empty());
                for changed in [&metrics[1], &metrics[0], metric] {
                    assert_eq!(
                        borrowed.paths_from(&changed.view(), source, &targets),
                        targets
                            .iter()
                            .map(|&target| cch::node_path(&view, &changed.view(), source, target))
                            .collect::<Vec<_>>()
                    );
                    // A single query after a batch cannot inherit its source.
                    assert_eq!(
                        borrowed.path(&changed.view(), 29, source),
                        cch::node_path(&view, &changed.view(), 29, source)
                    );
                }
            }
        }
    }
}

/// The full sweep `range_targets` replaced: collect and sort every ancestor
/// of every accepted source, then scan the whole union.
fn reference_range_targets(
    view: &cch::bundle::CchView<'_>,
    forward: &[u32],
    buckets: &CchTargetBuckets,
    sources: &[(u32, u32)],
    maximum: u32,
    target_count: usize,
) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
    let n = view.node_count() as usize;
    let (mut labels, mut label_sources) = (vec![0u32; n], vec![0u32; n]);
    let offer =
        |labels: &mut [u32], label_sources: &mut [u32], node: u32, distance: u32, source: u32| {
            let encoded = distance.min(cch::INF_WEIGHT).saturating_add(1);
            let slot = &mut labels[node as usize];
            if *slot == 0
                || encoded < *slot
                || (encoded == *slot && source < label_sources[node as usize])
            {
                *slot = encoded;
                label_sources[node as usize] = source;
            }
        };
    let (mut seen, mut nodes) = (vec![false; n], Vec::new());
    for &(source, initial) in sources {
        if initial > maximum {
            continue;
        }
        let ranked = view.rank[source as usize];
        offer(&mut labels, &mut label_sources, ranked, initial, source);
        let mut node = ranked;
        while node != u32::MAX && !seen[node as usize] {
            seen[node as usize] = true;
            nodes.push(node);
            node = view.elimination_tree_parent[node as usize];
        }
    }
    nodes.sort_unstable();
    let (mut best, mut best_sources) = (
        vec![cch::INF_WEIGHT; target_count],
        vec![u32::MAX; target_count],
    );
    let (mut touched_flags, mut touched) = (vec![false; target_count], Vec::new());
    for node in nodes {
        if labels[node as usize] == 0 || labels[node as usize] - 1 > maximum {
            continue;
        }
        let distance = labels[node as usize] - 1;
        let source = label_sources[node as usize];
        let (start, end) = (
            view.up_first_out[node as usize] as usize,
            view.up_first_out[node as usize + 1] as usize,
        );
        for (&head, &weight) in view.up_head[start..end].iter().zip(&forward[start..end]) {
            let candidate = distance.saturating_add(weight).min(cch::INF_WEIGHT);
            if candidate <= maximum {
                offer(&mut labels, &mut label_sources, head, candidate, source);
            }
        }
        let (bucket_start, bucket_end) = buckets.range(node as usize);
        for entry in &buckets.entries()[bucket_start..bucket_end] {
            let candidate = distance.saturating_add(entry.distance);
            if candidate > maximum {
                break;
            }
            let target = entry.target_index as usize;
            if touched_flags[target] && candidate >= best[target] {
                continue;
            }
            if !touched_flags[target] {
                touched_flags[target] = true;
                touched.push(entry.target_index);
            }
            best[target] = candidate;
            best_sources[target] = label_sources[node as usize];
        }
    }
    let distances = touched.iter().map(|&t| best[t as usize]).collect();
    let target_sources = touched.iter().map(|&t| best_sources[t as usize]).collect();
    (touched, distances, target_sources)
}

/// A budgeted sweep stops below the root; the order in which targets are
/// first reached, their distances and their sources stay the full sweep's.
#[test]
fn bounded_bucket_sweep_matches_the_full_union_sweep() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = |bound: u32| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        u32::try_from(state % u64::from(bound)).unwrap()
    };
    let mut query = DynamicCchQuery::new(0);
    let (mut compared, mut reached, mut many) = (0usize, 0usize, 0usize);
    for _ in 0..40 {
        let nodes = 10 + next(90);
        let mut graph = cch::graph::Graph {
            first_out: vec![0],
            head: Vec::new(),
            weight: Vec::new(),
        };
        for node in 0..nodes {
            for _ in 0..=next(3) {
                let head = if next(3) == 0 {
                    next(nodes)
                } else {
                    (node + 1 + next(3)).min(nodes - 1)
                };
                if head != node {
                    graph.head.push(head);
                    graph.weight.push(next(6));
                }
            }
            graph.first_out.push(graph.head.len() as u32);
        }
        let structure = cch::Cch::build(&graph, &cch::degree_order(&graph));
        let metric = structure.customize(&graph.weight);
        let view = structure.view();
        let targets: Vec<u32> = (0..nodes).filter(|_| next(3) == 0).collect();
        for maximum in [0, 1 + next(8), 4 + next(20), cch::INF_WEIGHT - 1] {
            let buckets =
                build_cch_target_buckets(&view, metric.view().backward, &targets, maximum).unwrap();
            for _ in 0..30 {
                let count = if next(5) == 0 { 9 + next(4) } else { next(4) };
                let sources: Vec<(u32, u32)> = (0..count)
                    .map(|_| (next(nodes), next(maximum.min(30) + 2)))
                    .collect();
                let expected = reference_range_targets(
                    &view,
                    metric.view().forward,
                    &buckets,
                    &sources,
                    maximum,
                    targets.len(),
                );
                let (indices, distances, target_sources) = query.range_targets(
                    &view,
                    metric.view().forward,
                    &buckets,
                    &sources,
                    maximum,
                    targets.len(),
                );
                assert_eq!(
                    (
                        indices.to_vec(),
                        distances.to_vec(),
                        target_sources.to_vec()
                    ),
                    expected,
                    "sources {sources:?} maximum {maximum}"
                );
                compared += 1;
                reached += expected.0.len();
                many += usize::from(sources.len() > 8);
            }
        }
    }
    assert!(
        compared == 4_800 && reached > 10_000 && many > 500,
        "{compared} {reached} {many}"
    );
}
