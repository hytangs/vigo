use cch::{CchBundle, MetricBundle};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn temporary_path(suffix: &str) -> std::path::PathBuf {
    // SystemTime can return the same tick to parallel tests, even in nanos.
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock must follow Unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "vigo-cch-safety-{}-{unique}-{sequence}.{suffix}",
        std::process::id()
    ))
}

fn append_section(bytes: &mut Vec<u8>, values: &[u32]) {
    bytes.extend_from_slice(&(std::mem::size_of_val(values) as u64).to_le_bytes());
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
}

#[test]
fn rejects_cch_section_cursor_overflow() {
    let path = temporary_path("cch-struct");
    let mut bytes = vec![0_u8; 48];
    bytes[0..8].copy_from_slice(&0x4343_485F_5354_5243_u64.to_le_bytes());
    bytes[8..12].copy_from_slice(&2_u32.to_le_bytes());
    bytes[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
    fs::write(&path, bytes).unwrap();
    let error = CchBundle::open(&path).map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    fs::remove_file(path).unwrap();
}

#[test]
fn rejects_metric_section_cursor_overflow() {
    let path = temporary_path("cch-metric");
    let mut bytes = vec![0_u8; 32];
    bytes[0..8].copy_from_slice(&0x4343_485F_4D45_5452_u64.to_le_bytes());
    bytes[8..12].copy_from_slice(&1_u32.to_le_bytes());
    bytes[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
    fs::write(&path, bytes).unwrap();
    let error = MetricBundle::open(&path).map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    fs::remove_file(path).unwrap();
}

#[test]
fn rejects_semantically_invalid_cch_rank() {
    let path = temporary_path("cch-struct");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0x4343_485F_5354_5243_u64.to_le_bytes());
    bytes.extend_from_slice(&2_u32.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u64.to_le_bytes());
    bytes.extend_from_slice(&0_u64.to_le_bytes());
    bytes.extend_from_slice(&0_u64.to_le_bytes());
    append_section(&mut bytes, &[1]);
    append_section(&mut bytes, &[u32::MAX]);
    append_section(&mut bytes, &[0, 0]);
    append_section(&mut bytes, &[]);
    append_section(&mut bytes, &[0, 0]);
    append_section(&mut bytes, &[]);
    append_section(&mut bytes, &[]);
    fs::write(&path, bytes).unwrap();
    let error = CchBundle::open(&path).map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("rank"));
    fs::remove_file(path).unwrap();
}

// Exercise persistence through the public CCH API, including parallel input
// arcs, zero-cost edges, isolated nodes and repeated traffic customization.
// Validate reconstructed paths against the original directed graph as well
// as independently computed distances, after persisting both index and metric.
#[test]
fn compact_indexes_preserve_routes_and_traffic_updates() {
    use cch::{Cch, INF_WEIGHT, PathQuery, distance_matrix, graph::Graph};
    for n in [0_usize, 1, 7, 25, 72] {
        let mut offsets = vec![0];
        let mut head = Vec::new();
        let mut weights = Vec::new();
        for u in 0..n {
            for v in 0..n {
                if u != v && u + 1 < n && v + 1 < n && (u + 1 == v || (u * 17 + v * 13) % 19 == 0) {
                    head.push(v as u32);
                    weights.push((u * 7 + v * 3) as u32 % 9);
                    if (u + v) % 3 == 0 {
                        head.push(v as u32);
                        weights.push(90);
                    }
                }
            }
            offsets.push(head.len() as u32);
        }
        let graph = Graph {
            first_out: offsets,
            head,
            weight: weights,
        };
        let order: Vec<_> = (0..n as u32).rev().collect();
        let cch = Cch::build(&graph, &order);
        let full = temporary_path("drive.cch-struct");
        let query = temporary_path("walk.cch-struct");
        let metric_path = temporary_path("cch-metric");
        cch.save_struct(&full).unwrap();
        cch.save_query_struct(&query).unwrap();
        let restored = Cch::load_struct(&full).unwrap();
        let mapped = CchBundle::open(&query).unwrap();
        assert_eq!(mapped.view().rank, cch.rank);
        assert_eq!(restored.order, cch.order);
        assert_eq!(restored.up_tail, cch.up_tail);
        assert_eq!(restored.input_arc_to_cch_arc, cch.input_arc_to_cch_arc);
        assert_eq!(
            restored.extra_forward_input_arc_of_cch,
            cch.extra_forward_input_arc_of_cch
        );
        assert_eq!(
            restored.extra_backward_input_arc_of_cch,
            cch.extra_backward_input_arc_of_cch
        );
        assert!(
            Cch::load_struct(&query)
                .err()
                .unwrap()
                .to_string()
                .contains("query-only")
        );
        assert_eq!(
            fs::metadata(&query).unwrap().len(),
            104 + n as u64 * 16 + cch.cch_arc_count() as u64 * 12
        );
        let mapped_view = mapped.view();
        let mut paths = PathQuery::new(&mapped_view);
        // Reuse the path workspace through closures, traffic changes and a
        // return to the first metric, so stale shortcut witnesses are exposed.
        for generation in [0, 1, 2, 3, 0] {
            let weights: Vec<_> = graph
                .weight
                .iter()
                .enumerate()
                .map(|(i, &w)| {
                    if generation != 0 && (i + generation) % 7 == 0 {
                        INF_WEIGHT
                    } else {
                        w * (1 + (i + generation) as u32 % 4)
                    }
                })
                .collect();
            let metric = restored.customize(&weights);
            let original = cch.customize(&weights);
            assert_eq!(metric.forward, original.forward);
            assert_eq!(metric.backward, original.backward);
            metric.save(&metric_path).unwrap();
            let mapped_metric = MetricBundle::open(&metric_path).unwrap();
            let metric_view = mapped_metric.view();
            let nodes: Vec<_> = (0..n as u32).collect();
            let actual = distance_matrix(&mapped_view, &metric_view, &nodes, &nodes);
            // The reused query's matrix leaves no stale labels for the next
            // target set, path query or metric.
            assert_eq!(paths.distance_matrix(&metric_view, &nodes, &nodes), actual);
            let sources: Vec<_> = nodes.iter().copied().step_by(2).collect();
            let targets: Vec<_> = nodes.iter().rev().copied().step_by(3).collect();
            let subset = paths.distance_matrix(&metric_view, &sources, &targets);
            for (i, &source) in sources.iter().enumerate() {
                for (j, &target) in targets.iter().enumerate() {
                    assert_eq!(
                        subset[i * targets.len() + j],
                        actual[source as usize * n + target as usize]
                    );
                }
            }
            for source in 0..n {
                let mut distance = vec![INF_WEIGHT; n];
                let mut visited = vec![false; n];
                distance[source] = 0;
                for _ in 0..n {
                    let u = (0..n)
                        .filter(|&v| !visited[v])
                        .min_by_key(|&v| distance[v])
                        .unwrap();
                    visited[u] = true;
                    for (arc, &weight) in weights
                        .iter()
                        .enumerate()
                        .take(graph.first_out[u + 1] as usize)
                        .skip(graph.first_out[u] as usize)
                    {
                        let v = graph.head[arc] as usize;
                        distance[v] =
                            distance[v].min(distance[u].saturating_add(weight).min(INF_WEIGHT));
                    }
                }
                assert_eq!(&actual[source * n..(source + 1) * n], distance);
                for (target, &expected) in distance.iter().enumerate() {
                    let path = paths.path(&metric_view, source as u32, target as u32);
                    if expected == INF_WEIGHT {
                        assert!(path.is_none(), "path to unreachable {source}->{target}");
                        continue;
                    }
                    let path = path.expect("reachable pair must reconstruct");
                    assert_eq!(path.first().copied(), Some(source as u32));
                    assert_eq!(path.last().copied(), Some(target as u32));
                    let cost = path.windows(2).fold(0_u32, |cost, edge| {
                        let u = edge[0] as usize;
                        let weight = (graph.first_out[u] as usize..graph.first_out[u + 1] as usize)
                            .filter(|&arc| graph.head[arc] == edge[1])
                            .map(|arc| weights[arc])
                            .min()
                            .expect("reconstructed edge must exist in its directed orientation");
                        assert!(weight < INF_WEIGHT, "path must not traverse a closed edge");
                        cost.saturating_add(weight)
                    });
                    assert_eq!(
                        cost, expected,
                        "path cost {source}->{target}, metric {generation}"
                    );
                }
            }
        }
        drop(mapped);
        fs::remove_file(full).unwrap();
        fs::remove_file(query).unwrap();
        fs::remove_file(metric_path).unwrap();
    }
}

#[test]
fn compact_indexes_reject_old_truncated_and_corrupt_payloads() {
    use cch::{Cch, graph::Graph};
    let graph = Graph {
        first_out: vec![0, 2, 3, 4],
        head: vec![1, 2, 0, 1],
        weight: vec![1; 4],
    };
    let cch = Cch::build(&graph, &[1, 0, 2]);
    let path = temporary_path("cch-struct");
    cch.save_struct(&path).unwrap();
    let original = fs::read(&path).unwrap();
    for length in 0..original.len() {
        fs::write(&path, &original[..length]).unwrap();
        assert!(Cch::load_struct(&path).is_err(), "truncated at {length}");
    }
    for (offset, value) in [(8, 1_u8), (12, 2), (48, 255), (original.len() - 8, 255)] {
        let mut bytes = original.clone();
        bytes[offset] = value;
        fs::write(&path, bytes).unwrap();
        assert!(Cch::load_struct(&path).is_err(), "corrupt at {offset}");
    }
    let mut extra = original;
    extra.push(0);
    fs::write(&path, extra).unwrap();
    assert!(Cch::load_struct(&path).is_err());
    cch.save_query_struct(&path).unwrap();
    let mut extra = fs::read(&path).unwrap();
    extra.push(0);
    fs::write(&path, extra).unwrap();
    assert!(CchBundle::open(&path).is_err());
    fs::remove_file(path).unwrap();
}

#[test]
fn large_cch_checks_the_last_adjacency_and_its_reverse_mapping() {
    // The only arc crosses a reader batch boundary near the end.
    let n = 100_003_u32;
    let end = n - 1;
    let path = temporary_path("cch-struct");
    let mut bytes = vec![0u8; 40];
    bytes[..8].copy_from_slice(&0x4343_485F_5354_5243_u64.to_le_bytes());
    bytes[8..12].copy_from_slice(&2_u32.to_le_bytes());
    bytes[16..24].copy_from_slice(&u64::from(n).to_le_bytes());
    bytes[24..32].copy_from_slice(&1_u64.to_le_bytes());
    append_section(&mut bytes, &(0..n).collect::<Vec<_>>());
    let mut parents = vec![u32::MAX; n as usize];
    parents[0] = end;
    let parent = bytes.len() + 8;
    append_section(&mut bytes, &parents);
    let mut starts = vec![1; n as usize + 1];
    starts[0] = 0;
    append_section(&mut bytes, &starts);
    let head = bytes.len() + 8;
    append_section(&mut bytes, &[end]);
    starts.fill(0);
    starts[n as usize] = 1;
    append_section(&mut bytes, &starts);
    let tail = bytes.len() + 8;
    append_section(&mut bytes, &[0]);
    let reverse = bytes.len() + 8;
    append_section(&mut bytes, &[0]);
    fs::write(&path, &bytes).unwrap();
    drop(CchBundle::open(&path).unwrap());
    for (offset, bad) in [(parent, 0), (head, n), (tail, n), (reverse, u32::MAX)] {
        let mut damaged = bytes.clone();
        damaged[offset..offset + 4].copy_from_slice(&bad.to_le_bytes());
        fs::write(&path, damaged).unwrap();
        let error = CchBundle::open(&path).map(|_| ()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
    fs::remove_file(path).unwrap();
}
