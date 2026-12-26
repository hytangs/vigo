//! Street attachment: the street positions where a coordinate starts or ends.
//!
//! A coordinate attaches to the nearest reciprocal street edge it projects
//! onto within the snap radius, unless a street node is at least as near.
//! Remote nodes inside the recovery radius, and long edges, only discover
//! edges. The answer depends on two minima: the nearest eligible node and the
//! nearest projected edge, each edge measured from the endpoint nearer the
//! coordinate. Both are found without ranking every node in the radius.
use super::*;

/// The street arrays an attachment reads.
pub(crate) struct StreetLayout<'a> {
    pub(crate) lats: &'a [f64],
    pub(crate) lons: &'a [f64],
    pub(crate) edge_offsets: &'a [u32],
    pub(crate) edge_targets: &'a [u32],
    pub(crate) edge_distances: &'a [f64],
    pub(crate) spatial_offsets: &'a [u32],
    pub(crate) components: &'a [i32],
    pub(crate) reciprocal: &'a [u8],
    pub(crate) min_lat: f64,
    pub(crate) min_lon: f64,
    pub(crate) cell_degrees: f64,
    pub(crate) rows: usize,
    pub(crate) columns: usize,
}

impl<'a> StreetLayout<'a> {
    pub(crate) fn of(snapshot: &'a Snapshot, reciprocal: &'a [u8]) -> napi::Result<Self> {
        Ok(Self {
            lats: snapshot.f64_array("nodeLats")?,
            lons: snapshot.f64_array("nodeLons")?,
            edge_offsets: snapshot.u32_array("edgeOffsets")?,
            edge_targets: snapshot.u32_array("edgeTargets")?,
            edge_distances: snapshot.f64_array("edgeDistances")?,
            spatial_offsets: snapshot.u32_array("spatialOffsets")?,
            components: snapshot.i32_array("componentByNode")?,
            reciprocal,
            min_lat: snapshot.header.spatial_min_lat,
            min_lon: snapshot.header.spatial_min_lon,
            cell_degrees: snapshot.header.spatial_cell_degrees,
            rows: snapshot.header.spatial_rows,
            columns: snapshot.header.spatial_columns,
        })
    }
}

/// The grid cells and bounds of a radius search around a coordinate. A node
/// belongs to the radius when it lies in these cells, inside the
/// latitude/longitude box, under the equirectangular lower bound and within
/// the great-circle radius.
pub(crate) struct RadiusScan {
    first_row: usize,
    last_row: usize,
    first_column: usize,
    last_column: usize,
    longitude: f64,
    latitude: f64,
    latitude_delta: f64,
    longitude_delta: f64,
    longitude_lower_bound_scale: f64,
    earth_radius_squared_m: f64,
    maximum_distance_squared_m: f64,
}

impl RadiusScan {
    pub(crate) fn new(
        layout: &StreetLayout,
        longitude: f64,
        latitude: f64,
        maximum_distance_m: f64,
    ) -> Option<Self> {
        let maximum_distance_km = maximum_distance_m / 1000.0;
        let latitude_delta = maximum_distance_km / 110.574;
        let longitude_delta =
            maximum_distance_km / (111.32 * latitude.to_radians().cos().abs()).max(1.0);
        let first_row = ((latitude - latitude_delta - layout.min_lat) / layout.cell_degrees)
            .floor()
            .max(0.0) as usize;
        let last_row = ((latitude + latitude_delta - layout.min_lat) / layout.cell_degrees)
            .floor()
            .min(layout.rows.saturating_sub(1) as f64)
            .max(-1.0) as isize;
        let first_column = ((longitude - longitude_delta - layout.min_lon) / layout.cell_degrees)
            .floor()
            .max(0.0) as usize;
        let last_column = ((longitude + longitude_delta - layout.min_lon) / layout.cell_degrees)
            .floor()
            .min(layout.columns.saturating_sub(1) as f64)
            .max(-1.0) as isize;
        if last_row < first_row as isize || last_column < first_column as isize {
            return None;
        }
        let latitude_limit_radians = (latitude.to_radians().abs()
            + maximum_distance_m / EARTH_RADIUS_M)
            .min(std::f64::consts::FRAC_PI_2);
        Some(Self {
            first_row,
            last_row: last_row as usize,
            first_column,
            last_column: last_column as usize,
            longitude,
            latitude,
            latitude_delta,
            longitude_delta,
            longitude_lower_bound_scale: latitude_limit_radians.cos().max(0.0),
            earth_radius_squared_m: EARTH_RADIUS_M * EARTH_RADIUS_M,
            maximum_distance_squared_m: maximum_distance_m * maximum_distance_m,
        })
    }

    /// The node ids of each row's cells. Node ids follow cell order, so a
    /// row's cells are one contiguous range.
    pub(crate) fn node_ranges<'a>(
        &'a self,
        layout: &'a StreetLayout,
    ) -> impl Iterator<Item = std::ops::Range<usize>> + 'a {
        (self.first_row..=self.last_row).map(move |row| {
            let cell = row * layout.columns;
            layout.spatial_offsets[cell + self.first_column] as usize
                ..layout.spatial_offsets[cell + self.last_column + 1] as usize
        })
    }

    /// The squared scaled-equirectangular distance in m², a lower bound on
    /// the great-circle distance throughout the bounded latitude band, when
    /// the node is inside the box and within that bound; else `None`.
    pub(crate) fn lower_bound(&self, node_latitude: f64, node_longitude: f64) -> Option<f64> {
        if node_latitude < self.latitude - self.latitude_delta
            || node_latitude > self.latitude + self.latitude_delta
            || node_longitude < self.longitude - self.longitude_delta
            || node_longitude > self.longitude + self.longitude_delta
        {
            return None;
        }
        let latitude_radians = (node_latitude - self.latitude).to_radians();
        let longitude_radians = (node_longitude - self.longitude).to_radians().abs();
        let wrapped_longitude_radians = if longitude_radians > std::f64::consts::PI {
            std::f64::consts::TAU - longitude_radians
        } else {
            longitude_radians
        };
        let scaled_longitude_radians = self.longitude_lower_bound_scale * wrapped_longitude_radians;
        let lower_bound_squared_m = self.earth_radius_squared_m
            * (latitude_radians * latitude_radians
                + scaled_longitude_radians * scaled_longitude_radians);
        (lower_bound_squared_m <= self.maximum_distance_squared_m).then_some(lower_bound_squared_m)
    }

    fn scanned(&self, layout: &StreetLayout, node: u32) -> bool {
        let node = node as usize;
        self.node_ranges(layout).any(|range| range.contains(&node))
    }
}

/// Scratch reused across attachments.
#[derive(Default)]
pub(crate) struct SnapWorkspace {
    edges: Vec<ReciprocalEdgeSnap>,
    long_nodes: Vec<u32>,
    distances: Vec<(u32, f64)>,
}

impl SnapWorkspace {
    #[cfg(feature = "standalone")]
    pub(crate) fn heap_bytes(&self) -> usize {
        self.edges.capacity() * size_of::<ReciprocalEdgeSnap>()
            + self.long_nodes.capacity() * size_of::<u32>()
            + self.distances.capacity() * size_of::<(u32, f64)>()
    }
}

/// Every reciprocal edge leaving `from` that the coordinate projects onto
/// within the snap radius, measured from `from`.
fn push_projected_edges(
    layout: &StreetLayout,
    from: u32,
    longitude: f64,
    latitude: f64,
    longitude_scale: f64,
    edges: &mut Vec<ReciprocalEdgeSnap>,
) {
    let left = from as usize;
    let left_x = (layout.lons[left] - longitude) * longitude_scale;
    let left_y = (layout.lats[left] - latitude) * 110.574;
    for edge in layout.edge_offsets[left] as usize..layout.edge_offsets[left + 1] as usize {
        if layout.reciprocal[edge] == 0 {
            continue;
        }
        let right = layout.edge_targets[edge];
        let right_x = (layout.lons[right as usize] - longitude) * longitude_scale;
        let right_y = (layout.lats[right as usize] - latitude) * 110.574;
        let edge_x = right_x - left_x;
        let edge_y = right_y - left_y;
        let edge_length_squared = edge_x * edge_x + edge_y * edge_y;
        if edge_length_squared <= 0.0 {
            continue;
        }
        let projection = -(left_x * edge_x + left_y * edge_y) / edge_length_squared;
        if !(0.0..=1.0).contains(&projection) {
            continue;
        }
        let projection_x = left_x + projection * edge_x;
        let projection_y = left_y + projection * edge_y;
        let projection_distance_m =
            (projection_x * projection_x + projection_y * projection_y).sqrt() * 1000.0;
        if projection_distance_m > SNAP_RADIUS_M {
            continue;
        }
        // Attachment distance is to the projected point; travel along the
        // edge to each endpoint is charged on top.
        let edge_distance_m = layout.edge_distances[edge];
        edges.push(ReciprocalEdgeSnap {
            left: Snap {
                node: from,
                distance_m: projection_distance_m + projection * edge_distance_m,
            },
            right: Snap {
                node: right,
                distance_m: projection_distance_m + (1.0 - projection) * edge_distance_m,
            },
            projection_distance_m,
            edge_index: edge,
            fraction: projection,
        });
    }
}

/// The street positions a coordinate attaches to, and the projected edge
/// when one is used. `components` restricts both nodes and edges.
pub(crate) fn attach(
    layout: &StreetLayout,
    for_each_long_edge_node: impl FnOnce(&mut dyn FnMut(u32)),
    workspace: &mut SnapWorkspace,
    longitude: f64,
    latitude: f64,
    components: Option<&vigo_format::IdSet<i32>>,
) -> (Vec<Snap>, Option<ReciprocalEdgeSnap>) {
    let eligible =
        |node: u32| components.is_none_or(|c| c.contains(&layout.components[node as usize]));
    let distance = |node: u32| {
        haversine_m(
            [longitude, latitude],
            [layout.lons[node as usize], layout.lats[node as usize]],
        )
    };
    let longitude_scale = 111.32 * latitude.to_radians().cos();
    let SnapWorkspace {
        edges,
        long_nodes,
        distances,
    } = workspace;
    edges.clear();
    long_nodes.clear();
    distances.clear();
    let scan = RadiusScan::new(layout, longitude, latitude, RECOVERY_SNAP_RADIUS_M);
    // The nearest eligible node in the recovery radius, by (distance, id).
    // A node whose lower bound exceeds the best distance cannot replace it.
    let snap_radius_squared_m = SNAP_RADIUS_M * SNAP_RADIUS_M;
    let mut nearest: Option<Snap> = None;
    if let Some(scan) = &scan {
        for range in scan.node_ranges(layout) {
            for node in range {
                let Some(bound) = scan.lower_bound(layout.lats[node], layout.lons[node]) else {
                    continue;
                };
                let node = node as u32;
                push_projected_edges(layout, node, longitude, latitude, longitude_scale, edges);
                if (components.is_some() && bound > snap_radius_squared_m * (1.0 + 1e-9))
                    || nearest.is_some_and(|best| {
                        bound > best.distance_m * best.distance_m * (1.0 + 1e-9)
                    })
                    || !eligible(node)
                {
                    continue;
                }
                let distance_m = distance(node);
                if distance_m <= RECOVERY_SNAP_RADIUS_M
                    && (components.is_none() || distance_m <= SNAP_RADIUS_M)
                    && nearest.is_none_or(|best| {
                        distance_m
                            .total_cmp(&best.distance_m)
                            .then_with(|| node.cmp(&best.node))
                            .is_lt()
                    })
                {
                    nearest = Some(Snap { node, distance_m });
                }
            }
        }
    }
    // Long edges reach the snap radius from endpoints outside it.
    for_each_long_edge_node(&mut |node| long_nodes.push(node));
    long_nodes.sort_unstable();
    long_nodes.dedup();
    for &node in long_nodes.iter() {
        push_projected_edges(layout, node, longitude, latitude, longitude_scale, edges);
    }
    // An edge is measured from whichever endpoint is nearer the coordinate,
    // by (distance, id), among the nodes that discover edges: those in the
    // recovery radius and the long-edge endpoints.
    let mut distance_of = |node: u32| {
        if let Some(&(_, d)) = distances.iter().find(|entry| entry.0 == node) {
            return d;
        }
        let d = distance(node);
        distances.push((node, d));
        d
    };
    let mut discovers = |node: u32| -> Option<f64> {
        let long = long_nodes.binary_search(&node).is_ok();
        let in_radius = !long
            && scan.as_ref().is_some_and(|scan| {
                scan.scanned(layout, node)
                    && scan
                        .lower_bound(layout.lats[node as usize], layout.lons[node as usize])
                        .is_some()
            });
        if !long && !in_radius {
            return None;
        }
        let d = distance_of(node);
        (long || d <= RECOVERY_SNAP_RADIUS_M).then_some(d)
    };
    let mut edge: Option<ReciprocalEdgeSnap> = None;
    let key = |e: &ReciprocalEdgeSnap| {
        (
            e.left.node.min(e.right.node),
            e.left.node.max(e.right.node),
            e.edge_index,
        )
    };
    for &candidate in edges.iter() {
        if !eligible(candidate.left.node) || !eligible(candidate.right.node) {
            continue;
        }
        if edge.is_some_and(|best| {
            candidate
                .projection_distance_m
                .total_cmp(&best.projection_distance_m)
                .then_with(|| key(&candidate).cmp(&key(&best)))
                .is_ge()
        }) {
            continue;
        }
        let Some(from) = discovers(candidate.left.node) else {
            continue;
        };
        if discovers(candidate.right.node).is_some_and(|to| {
            to.total_cmp(&from)
                .then_with(|| candidate.right.node.cmp(&candidate.left.node))
                .is_lt()
        }) {
            continue;
        }
        edge = Some(candidate);
    }
    let projection =
        edge.filter(|edge| nearest.is_none_or(|n| edge.projection_distance_m < n.distance_m));
    let mut selected = match (projection, nearest) {
        (Some(edge), _) => vec![edge.left, edge.right],
        (_, Some(nearest)) => vec![nearest],
        _ => Vec::new(),
    };
    // The nearest vertex wins an exact tie with a projected edge.
    selected.sort_by(|left, right| {
        left.distance_m
            .total_cmp(&right.distance_m)
            .then_with(|| left.node.cmp(&right.node))
    });
    selected.dedup_by_key(|snap| snap.node);
    (selected, projection)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The attachment as it was before the two-minimum search: rank every
    /// node in the radius, then walk their edges in that order.
    fn reference(
        layout: &StreetLayout,
        long_edges: &[[u32; 2]],
        longitude: f64,
        latitude: f64,
        components: Option<&vigo_format::IdSet<i32>>,
    ) -> (Vec<Snap>, Option<ReciprocalEdgeSnap>) {
        let mut ordered = Vec::new();
        if let Some(scan) = RadiusScan::new(layout, longitude, latitude, RECOVERY_SNAP_RADIUS_M) {
            for row in scan.first_row..=scan.last_row {
                for column in scan.first_column..=scan.last_column {
                    let cell = row * layout.columns + column;
                    for node in layout.spatial_offsets[cell] as usize
                        ..layout.spatial_offsets[cell + 1] as usize
                    {
                        if scan
                            .lower_bound(layout.lats[node], layout.lons[node])
                            .is_none()
                        {
                            continue;
                        }
                        let distance_m = haversine_m(
                            [longitude, latitude],
                            [layout.lons[node], layout.lats[node]],
                        );
                        if distance_m <= RECOVERY_SNAP_RADIUS_M {
                            ordered.push(Snap {
                                node: node as u32,
                                distance_m,
                            });
                        }
                    }
                }
            }
        }
        let by_distance = |a: &Snap, b: &Snap| {
            a.distance_m
                .total_cmp(&b.distance_m)
                .then_with(|| a.node.cmp(&b.node))
        };
        ordered.sort_by(by_distance);
        let eligible =
            |node: u32| components.is_none_or(|c| c.contains(&layout.components[node as usize]));
        let nearest = ordered
            .iter()
            .find(|s| eligible(s.node) && (components.is_none() || s.distance_m <= SNAP_RADIUS_M))
            .copied();
        for nodes in long_edges {
            for &node in nodes {
                ordered.push(Snap {
                    node,
                    distance_m: haversine_m(
                        [longitude, latitude],
                        [layout.lons[node as usize], layout.lats[node as usize]],
                    ),
                });
            }
        }
        ordered.sort_by(by_distance);
        ordered.dedup_by_key(|snap| snap.node);
        let longitude_scale = 111.32 * latitude.to_radians().cos();
        let mut evaluated = HashSet::new();
        let mut projected = Vec::new();
        for candidate in &ordered {
            let mut edges = Vec::new();
            push_projected_edges(
                layout,
                candidate.node,
                longitude,
                latitude,
                longitude_scale,
                &mut edges,
            );
            projected.extend(
                edges
                    .into_iter()
                    .filter(|e| !evaluated.contains(&e.right.node)),
            );
            evaluated.insert(candidate.node);
        }
        let edge = projected
            .iter()
            .filter(|edge| eligible(edge.left.node) && eligible(edge.right.node))
            .min_by(|left, right| {
                left.projection_distance_m
                    .total_cmp(&right.projection_distance_m)
                    .then_with(|| {
                        (
                            left.left.node.min(left.right.node),
                            left.left.node.max(left.right.node),
                        )
                            .cmp(&(
                                right.left.node.min(right.right.node),
                                right.left.node.max(right.right.node),
                            ))
                    })
            });
        let projection = edge
            .filter(|edge| nearest.is_none_or(|n| edge.projection_distance_m < n.distance_m))
            .copied();
        let mut selected = match (projection, nearest) {
            (Some(edge), nearest)
                if nearest.is_none_or(|n| edge.projection_distance_m < n.distance_m) =>
            {
                vec![edge.left, edge.right]
            }
            (_, Some(nearest)) => vec![nearest],
            _ => Vec::new(),
        };
        selected.sort_by(by_distance);
        selected.dedup_by_key(|snap| snap.node);
        (selected, projection)
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn unit(&mut self) -> f64 {
            (self.next() >> 11) as f64 / (1u64 << 53) as f64
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    struct Network {
        lats: Vec<f64>,
        lons: Vec<f64>,
        edge_offsets: Vec<u32>,
        edge_targets: Vec<u32>,
        edge_distances: Vec<f64>,
        spatial_offsets: Vec<u32>,
        components: Vec<i32>,
        reciprocal: Vec<u8>,
        long_edges: Vec<[u32; 2]>,
    }

    const MIN_LAT: f64 = 42.30;
    const MIN_LON: f64 = -71.10;
    const CELL: f64 = 0.001;
    const ROWS: usize = 10;
    const COLUMNS: usize = 10;

    /// A dense street grid with repeated coordinates, parallel and one-way
    /// edges, edges longer than the recovery radius and several components.
    fn network(seed: u64) -> Network {
        let mut rng = Rng(seed);
        let mut points: Vec<(f64, f64)> = Vec::new();
        for _ in 0..1200 {
            let lat = MIN_LAT + rng.unit() * CELL * ROWS as f64;
            let lon = MIN_LON + rng.unit() * CELL * COLUMNS as f64;
            // Snap some coordinates to a coarse lattice so distances tie.
            if rng.below(4) == 0 {
                let q = 0.0002;
                points.push(((lat / q).round() * q, (lon / q).round() * q));
            } else {
                points.push((lat, lon));
            }
        }
        let cell_of = |(lat, lon): (f64, f64)| {
            let row = (((lat - MIN_LAT) / CELL).floor() as usize).min(ROWS - 1);
            let column = (((lon - MIN_LON) / CELL).floor() as usize).min(COLUMNS - 1);
            row * COLUMNS + column
        };
        points.sort_by_key(|&p| cell_of(p));
        let mut spatial_offsets = vec![0u32; ROWS * COLUMNS + 1];
        for &p in &points {
            spatial_offsets[cell_of(p) + 1] += 1;
        }
        for i in 1..spatial_offsets.len() {
            spatial_offsets[i] += spatial_offsets[i - 1];
        }
        let n = points.len();
        let meters = |a: usize, b: usize| {
            haversine_m([points[a].1, points[a].0], [points[b].1, points[b].0])
        };
        let mut arcs: Vec<(u32, u32, f64, bool)> = Vec::new();
        let add = |rng: &mut Rng, a: usize, b: usize, arcs: &mut Vec<(u32, u32, f64, bool)>| {
            let length = meters(a, b) * (1.0 + rng.unit() * 0.3);
            let two_way = rng.below(6) != 0;
            arcs.push((a as u32, b as u32, length, two_way));
            if two_way {
                arcs.push((b as u32, a as u32, length, true));
            }
        };
        for a in 0..n {
            for _ in 0..2 {
                let b = (a + 1 + rng.below(40)) % n;
                if a != b && meters(a, b) < 400.0 {
                    add(&mut rng, a, b, &mut arcs);
                    if rng.below(20) == 0 {
                        add(&mut rng, a, b, &mut arcs);
                    }
                }
            }
        }
        let mut long_edges = Vec::new();
        for _ in 0..60 {
            let (a, b) = (rng.below(n), rng.below(n));
            if a != b && meters(a, b) > RECOVERY_SNAP_RADIUS_M {
                add(&mut rng, a, b, &mut arcs);
                long_edges.push([a as u32, b as u32]);
            }
        }
        arcs.sort_by_key(|arc| arc.0);
        let mut edge_offsets = vec![0u32; n + 1];
        for arc in &arcs {
            edge_offsets[arc.0 as usize + 1] += 1;
        }
        for i in 1..edge_offsets.len() {
            edge_offsets[i] += edge_offsets[i - 1];
        }
        Network {
            lats: points.iter().map(|p| p.0).collect(),
            lons: points.iter().map(|p| p.1).collect(),
            edge_targets: arcs.iter().map(|arc| arc.1).collect(),
            edge_distances: arcs.iter().map(|arc| arc.2).collect(),
            reciprocal: arcs.iter().map(|arc| u8::from(arc.3)).collect(),
            edge_offsets,
            spatial_offsets,
            components: (0..n).map(|_| rng.below(3) as i32).collect(),
            long_edges,
        }
    }

    fn layout(network: &Network) -> StreetLayout<'_> {
        StreetLayout {
            lats: &network.lats,
            lons: &network.lons,
            edge_offsets: &network.edge_offsets,
            edge_targets: &network.edge_targets,
            edge_distances: &network.edge_distances,
            spatial_offsets: &network.spatial_offsets,
            components: &network.components,
            reciprocal: &network.reciprocal,
            min_lat: MIN_LAT,
            min_lon: MIN_LON,
            cell_degrees: CELL,
            rows: ROWS,
            columns: COLUMNS,
        }
    }

    fn bits(
        result: &(Vec<Snap>, Option<ReciprocalEdgeSnap>),
    ) -> (Vec<(u32, u64)>, Option<[u64; 7]>) {
        (
            result
                .0
                .iter()
                .map(|s| (s.node, s.distance_m.to_bits()))
                .collect(),
            result.1.map(|e| {
                [
                    u64::from(e.left.node),
                    e.left.distance_m.to_bits(),
                    u64::from(e.right.node),
                    e.right.distance_m.to_bits(),
                    e.projection_distance_m.to_bits(),
                    e.edge_index as u64,
                    e.fraction.to_bits(),
                ]
            }),
        )
    }

    #[test]
    fn attachment_matches_ranking_every_node() {
        let mut checked = 0;
        let mut attached_edges = 0;
        for seed in 1..=12u64 {
            let network = network(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let layout = layout(&network);
            let mut rng = Rng(seed);
            let mut workspace = SnapWorkspace::default();
            let restricted: vigo_format::IdSet<i32> = [0, 2].into_iter().collect();
            for q in 0..1500 {
                // Random points, points on nodes, edge midpoints and points
                // just outside the grid.
                let (lat, lon) = match q % 4 {
                    0 => {
                        let node = rng.below(network.lats.len());
                        (network.lats[node], network.lons[node])
                    }
                    1 => {
                        let edge = rng.below(network.edge_targets.len());
                        let from = network
                            .edge_offsets
                            .partition_point(|&o| o as usize <= edge)
                            - 1;
                        let to = network.edge_targets[edge] as usize;
                        (
                            (network.lats[from] + network.lats[to]) / 2.0,
                            (network.lons[from] + network.lons[to]) / 2.0,
                        )
                    }
                    2 => (
                        MIN_LAT - 0.0005 + rng.unit() * CELL * (ROWS + 1) as f64,
                        MIN_LON - 0.0005 + rng.unit() * CELL * (COLUMNS + 1) as f64,
                    ),
                    _ => (
                        MIN_LAT + rng.unit() * CELL * ROWS as f64,
                        MIN_LON + rng.unit() * CELL * COLUMNS as f64,
                    ),
                };
                // Long edges near the coordinate, as the snapshot index returns them.
                let near: Vec<[u32; 2]> = network
                    .long_edges
                    .iter()
                    .copied()
                    .filter(|&[a, b]| {
                        let lat_range = network.lats[a as usize].min(network.lats[b as usize])
                            - 0.001
                            ..=network.lats[a as usize].max(network.lats[b as usize]) + 0.001;
                        lat_range.contains(&lat)
                    })
                    .collect();
                for components in [None, Some(&restricted)] {
                    let expected = reference(&layout, &near, lon, lat, components);
                    let actual = attach(
                        &layout,
                        |add| near.iter().flatten().for_each(|&node| add(node)),
                        &mut workspace,
                        lon,
                        lat,
                        components,
                    );
                    assert_eq!(
                        bits(&actual),
                        bits(&expected),
                        "seed {seed} query {q} at {lat},{lon}"
                    );
                    checked += 1;
                    attached_edges += usize::from(expected.1.is_some());
                }
            }
        }
        assert_eq!(checked, 36_000);
        // Both outcomes are exercised: edge projections and nearest nodes.
        assert!(
            attached_edges > 5_000 && attached_edges < 34_000,
            "{attached_edges}"
        );
    }
}
