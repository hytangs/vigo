//! Where a free coordinate meets the drive graph.
//!
//! A point is attached to the nearest drivable road segment by projection,
//! not to the nearest graph node: on a long straight road the nearest node can
//! be far from the nearest road. The straight gap between the point and the
//! road is a walk. Entering the road mid-segment costs the remaining part of
//! that segment, in the segment's own direction.

use vigo_route::geo::EARTH_RADIUS_M;

const CELL_DEGREES: f64 = 0.004;
/// Roads this much farther than the nearest one remain alternatives, so a
/// point between a divided road's carriageways can use either direction.
pub(crate) const ALTERNATIVE_TOLERANCE_M: f64 = 25.0;
/// Segments at the nearest distance, within numerical noise, are the same road.
const SAME_ROAD_TOLERANCE_M: f64 = 0.5;
const EDGE_BLOCK: usize = 64;
const FIRST_SEARCH_RADIUS_M: f64 = 100.0;
type Projection = (f64, u32, f64, [f64; 2]);

/// The graph as the drive kernel stores it.
pub(crate) struct DriveGraph<'a> {
    pub lons: &'a [f64],
    pub lats: &'a [f64],
    pub source_blocks: &'a [u32],
    pub edge_offsets: &'a [u32],
    pub edge_targets: &'a [u32],
    pub edge_distance_units: &'a [u32],
    /// Current travel times, traffic included. A closed edge carries
    /// `closed_time_units`: it still locates the road, but cannot be driven.
    pub edge_time_units: &'a [u32],
    pub closed_time_units: u32,
    pub distance_units_per_meter: f64,
    pub time_units_per_second: f64,
}

impl DriveGraph<'_> {
    #[inline]
    pub(crate) fn edge_source(&self, edge: usize) -> usize {
        if self.source_blocks.is_empty() {
            return self
                .edge_offsets
                .partition_point(|&offset| offset as usize <= edge)
                - 1;
        }
        // The first source is known. Include the next block's source: a
        // node can span blocks and nodes without edges repeat an offset.
        let block = edge / EDGE_BLOCK;
        let from = self.source_blocks[block] as usize;
        let to = self.source_blocks[block + 1] as usize;
        from + self.edge_offsets[from + 1..to + 1]
            .partition_point(|&offset| offset as usize <= edge)
    }

    /// The source of `edge`, given that of an earlier edge. Neighbouring
    /// roads usually start at the same node or one of the next few.
    #[inline]
    fn edge_source_after(&self, earlier: usize, edge: usize) -> usize {
        for source in earlier..(earlier + 4).min(self.edge_offsets.len() - 1) {
            if self.edge_offsets[source + 1] as usize > edge {
                return source;
            }
        }
        self.edge_source(edge)
    }
}

/// One way to enter (origin) or leave (destination) the road network.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RoadCandidate {
    pub walk_network: bool,
    /// The graph node where the road search starts (origin) or ends.
    pub node: u32,
    /// The directed edge the point projects onto, and the projection's
    /// position along it from the edge's source, in [0, 1].
    pub edge: u32,
    pub fraction: f64,
    pub road: [f64; 2],
    pub walk_meters: f64,
    pub walk_seconds: f64,
    /// The part of the edge between the projection and `node`.
    pub drive_meters: f64,
    pub drive_seconds: f64,
}

impl RoadCandidate {
    fn projected(graph: &DriveGraph<'_>, p: Projection, speed: f64, origin: bool) -> Self {
        let (walk_meters, edge, fraction, road) = p;
        let source = graph.edge_source(edge as usize) as u32;
        let target = graph.edge_targets[edge as usize];
        let (node, part) = if origin {
            (target, 1. - fraction)
        } else {
            (source, fraction)
        };
        Self {
            walk_network: false,
            node,
            edge,
            fraction,
            road,
            walk_meters,
            walk_seconds: walk_meters / speed,
            drive_meters: part * f64::from(graph.edge_distance_units[edge as usize])
                / graph.distance_units_per_meter,
            drive_seconds: part * f64::from(graph.edge_time_units[edge as usize])
                / graph.time_units_per_second,
        }
    }
    pub fn meters(&self) -> f64 {
        self.walk_meters + self.drive_meters
    }

    pub fn seconds(&self) -> f64 {
        self.walk_seconds + self.drive_seconds
    }
}

pub(crate) struct Attachment {
    /// Distance to the nearest drivable road, when one lies within the limit.
    pub nearest_meters: Option<f64>,
    /// Every candidate, one per directed edge considered.
    pub candidates: Vec<RoadCandidate>,
}

impl Attachment {
    /// Offer the fastest way to each node in stable discovery order,
    /// then any shorter approaches a distance limit could require.
    pub fn by_node(&self) -> Vec<RoadCandidate> {
        let mut best: Vec<RoadCandidate> = Vec::with_capacity(self.candidates.len());
        for candidate in &self.candidates {
            match best.iter_mut().find(|known| known.node == candidate.node) {
                Some(known) => {
                    if (candidate.seconds(), candidate.walk_meters)
                        < (known.seconds(), known.walk_meters)
                    {
                        *known = *candidate;
                    }
                }
                None => best.push(*candidate),
            }
        }
        if best.len() < self.candidates.len() {
            for candidate in &self.candidates {
                if !best.iter().any(|other| {
                    other.node == candidate.node
                        && other.seconds() <= candidate.seconds()
                        && other.meters() <= candidate.meters()
                }) {
                    best.push(*candidate);
                }
            }
        }
        best
    }
}

/// Bicycle endpoints keep only the data which cannot be recovered from the
/// shared graph. No rounded coordinates, costs, or physical distances.
#[derive(Clone, Copy)]
pub(crate) struct BikeCandidate {
    pub node: u32,
    pub edge: u32,
    // 0..1 is a direct projection. Exact values 2/3 denote a network walk
    // to the source/target vertex. This keeps the bounded record at 24 bytes;
    // arbitrary projection fractions are never quantized or modified. Value 4
    // is a walking origin at a source vertex; a shared search owns the first
    // road, so this attachment carries no road length.
    pub fraction: f64,
    pub walk_meters: f64,
}

#[derive(Clone)]
pub(crate) struct BikeAttachment {
    pub nearest_meters: Option<f64>,
    pub candidates: Vec<BikeCandidate>,
    speed: f64,
    origin: bool,
}

impl BikeAttachment {
    pub(crate) fn from_candidates(
        candidates: Vec<BikeCandidate>,
        speed: f64,
        origin: bool,
    ) -> Self {
        Self {
            nearest_meters: candidates
                .iter()
                .map(|c| c.walk_meters)
                .min_by(f64::total_cmp),
            candidates,
            speed,
            origin,
        }
    }

    pub fn walk_seconds(&self, index: usize) -> f64 {
        self.candidates[index].walk_meters / self.speed
    }

    pub fn candidate(&self, graph: &DriveGraph<'_>, index: usize) -> RoadCandidate {
        let c = self.candidates[index];
        let walk_network = c.fraction >= 2.;
        let vertex = c.fraction == 4.;
        let fraction = if vertex {
            0.
        } else if walk_network {
            c.fraction - 2.
        } else {
            c.fraction
        };
        let source = if self.origin {
            graph.edge_source(c.edge as usize)
        } else {
            c.node as usize
        };
        let target = if self.origin {
            c.node as usize
        } else {
            graph.edge_targets[c.edge as usize] as usize
        };
        let along = |from: f64, to: f64| {
            if fraction >= 1. {
                to
            } else {
                from + fraction * (to - from)
            }
        };
        let part = if vertex {
            0.
        } else if self.origin {
            1. - fraction
        } else {
            fraction
        };
        RoadCandidate {
            walk_network,
            node: c.node,
            edge: c.edge,
            fraction,
            road: [
                along(graph.lons[source], graph.lons[target]),
                along(graph.lats[source], graph.lats[target]),
            ],
            walk_meters: c.walk_meters,
            walk_seconds: c.walk_meters / self.speed,
            drive_meters: part * f64::from(graph.edge_distance_units[c.edge as usize])
                / graph.distance_units_per_meter,
            drive_seconds: part * f64::from(graph.edge_time_units[c.edge as usize])
                / graph.time_units_per_second,
        }
    }
}

/// A uniform grid over road segments, and which nodes the main network joins.
pub(crate) struct RoadIndex {
    min_lon: f64,
    min_lat: f64,
    columns: usize,
    rows: usize,
    cell_degrees: f64,
    /// Where each cell's edges start in `cell_edges`.
    cell_offsets: Vec<u32>,
    /// Each cell's edges in ascending order, as the gaps between them. Nearby
    /// roads have nearby numbers, so most gaps take one byte.
    cell_edges: Vec<u8>,
    // The small source directory is derived from immutable offsets on
    // build or restore. Keep it out of the portable index.
    pub(crate) source_blocks: Vec<u32>,
    nodes: usize,
    /// One bit per node of the largest weakly connected component.
    main_network: Vec<u64>,
}

/// The index as compiled bicycle graphs store it.
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredRoadIndex {
    min_lon: f64,
    min_lat: f64,
    columns: usize,
    rows: usize,
    cell_degrees: f64,
    cell_offsets: Vec<u32>,
    cell_edges: Vec<u32>,
    component: Vec<u32>,
    largest_component: u32,
}

impl serde::Serialize for RoadIndex {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut cell_edges = Vec::new();
        let mut cell_offsets = Vec::with_capacity(self.cell_offsets.len());
        cell_offsets.push(0);
        for cell in 0..self.cell_offsets.len() - 1 {
            cell_edges.extend(self.edges(cell));
            cell_offsets.push(cell_edges.len() as u32);
        }
        // Readers compare a node's component only with the largest one.
        let nodes = self.nodes;
        let largest = (0..nodes).find(|&node| self.on_main_network(node));
        let other = (0..nodes).find(|&node| !self.on_main_network(node));
        let [largest, other] = [largest, other].map(|node| node.unwrap_or(0) as u32);
        StoredRoadIndex {
            min_lon: self.min_lon,
            min_lat: self.min_lat,
            columns: self.columns,
            rows: self.rows,
            cell_degrees: self.cell_degrees,
            cell_offsets,
            cell_edges,
            component: (0..nodes)
                .map(|node| {
                    if self.on_main_network(node) {
                        largest
                    } else {
                        other
                    }
                })
                .collect(),
            largest_component: largest,
        }
        .serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for RoadIndex {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let stored = StoredRoadIndex::deserialize(deserializer)?;
        let invalid = || serde::de::Error::custom("Invalid road index");
        let mut cell_offsets = Vec::with_capacity(stored.cell_offsets.len());
        let mut cell_edges = Vec::with_capacity(stored.cell_edges.len() * 5 / 4);
        let mut from = 0;
        for &to in &stored.cell_offsets {
            let mut last = 0;
            for &edge in stored
                .cell_edges
                .get(from..to as usize)
                .ok_or_else(invalid)?
            {
                push_gap(edge.checked_sub(last).ok_or_else(invalid)?, |byte| {
                    cell_edges.push(byte);
                });
                last = edge;
            }
            from = to as usize;
            cell_offsets.push(u32::try_from(cell_edges.len()).map_err(|_| invalid())?);
        }
        if from != stored.cell_edges.len() {
            return Err(invalid());
        }
        cell_edges.shrink_to_fit();
        Ok(Self {
            min_lon: stored.min_lon,
            min_lat: stored.min_lat,
            columns: stored.columns,
            rows: stored.rows,
            cell_degrees: stored.cell_degrees,
            cell_offsets,
            cell_edges,
            source_blocks: Vec::new(),
            nodes: stored.component.len(),
            main_network: node_bits(&stored.component, stored.largest_component),
        })
    }
}

/// Seven bits at a time, lowest first; the high bit means more follow.
#[inline]
fn push_gap(mut gap: u32, mut push: impl FnMut(u8)) {
    while gap >= 128 {
        push(gap as u8 | 128);
        gap >>= 7;
    }
    push(gap as u8);
}

fn node_bits(component: &[u32], largest: u32) -> Vec<u64> {
    component
        .chunks(64)
        .map(|nodes| {
            nodes
                .iter()
                .enumerate()
                .fold(0, |bits, (bit, &id)| bits | u64::from(id == largest) << bit)
        })
        .collect()
}

impl RoadIndex {
    pub(crate) fn sources(offsets: &[u32]) -> Vec<u32> {
        let nodes = offsets.len() - 1;
        let edges = offsets[nodes] as usize;
        let mut blocks = Vec::with_capacity(edges.div_ceil(EDGE_BLOCK) + 1);
        let mut node = 0;
        for edge in (0..edges).step_by(EDGE_BLOCK) {
            while (offsets[node + 1] as usize) <= edge {
                node += 1;
            }
            blocks.push(node as u32);
        }
        blocks.push(nodes as u32);
        blocks
    }

    pub(crate) fn valid_layout(&self, nodes: usize, edges: usize) -> bool {
        self.min_lon.is_finite()
            && self.min_lat.is_finite()
            && self.cell_degrees.is_finite()
            && self.cell_degrees > 0.
            && self
                .columns
                .checked_mul(self.rows)
                .and_then(|n| n.checked_add(1))
                == Some(self.cell_offsets.len())
            && self.cell_offsets.first() == Some(&0)
            && self.cell_offsets.last().copied().map(|n| n as usize) == Some(self.cell_edges.len())
            && self.cell_offsets.windows(2).all(|pair| pair[0] <= pair[1])
            && (0..self.cell_offsets.len() - 1)
                .all(|cell| self.edges(cell).all(|edge| (edge as usize) < edges))
            && self.nodes == nodes
            && self.main_network.len() == nodes.div_ceil(64)
    }

    /// One cell's edges, in ascending order.
    #[inline]
    fn edges(&self, cell: usize) -> impl Iterator<Item = u32> + '_ {
        let [from, to] = [cell, cell + 1].map(|cell| self.cell_offsets[cell] as usize);
        let mut bytes = self.cell_edges[from..to].iter();
        let mut edge = 0_u32;
        std::iter::from_fn(move || {
            let mut byte = *bytes.next()?;
            let mut gap = u32::from(byte & 127);
            let mut shift = 7;
            while byte >= 128 {
                byte = *bytes.next()?;
                gap |= u32::from(byte & 127) << shift;
                shift += 7;
            }
            edge = edge.wrapping_add(gap);
            Some(edge)
        })
    }

    #[inline]
    fn on_main_network(&self, node: usize) -> bool {
        self.main_network[node / 64] >> (node % 64) & 1 != 0
    }

    pub fn build(graph: &DriveGraph<'_>) -> Self {
        let node_count = graph.lons.len();
        let (mut min_lon, mut min_lat) = (f64::INFINITY, f64::INFINITY);
        let (mut max_lon, mut max_lat) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for node in 0..node_count {
            min_lon = min_lon.min(graph.lons[node]);
            max_lon = max_lon.max(graph.lons[node]);
            min_lat = min_lat.min(graph.lats[node]);
            max_lat = max_lat.max(graph.lats[node]);
        }
        if node_count == 0 {
            (min_lon, min_lat, max_lon, max_lat) = (0.0, 0.0, 0.0, 0.0);
        }
        // Bound the dense directory for large or sparse extracts. Coarser
        // cells change candidate work, never geometric attachment semantics.
        let cell_degrees =
            CELL_DEGREES.max(((max_lon - min_lon) * (max_lat - min_lat) / 250_000.).sqrt());
        let columns = ((max_lon - min_lon) / cell_degrees).floor() as usize + 1;
        let rows = ((max_lat - min_lat) / cell_degrees).floor() as usize + 1;
        let mut index = Self {
            min_lon,
            min_lat,
            columns,
            rows,
            cell_degrees,
            cell_offsets: Vec::new(),
            cell_edges: Vec::new(),
            source_blocks: Self::sources(graph.edge_offsets),
            nodes: node_count,
            main_network: Vec::new(),
        };
        // A long diagonal otherwise occupies its entire bounding rectangle,
        // potentially multiplying a handful of edges into millions of entries.
        // Coarsen this same index until references are linear in edge count.
        // Projection and candidate filtering remain exact; no edges are lost.
        let reference_limit = graph
            .edge_targets
            .len()
            .saturating_mul(8)
            .min(u32::MAX as usize / 5);
        // Grid coordinates are monotone. Quantize each vertex once per
        // resolution and use the exact same integer bounds for count and fill.
        // The count pass also enforces the reference budget before visiting
        // an oversized rectangle.
        loop {
            let cells: Vec<_> = graph
                .lons
                .iter()
                .zip(graph.lats)
                .map(|(&lon, &lat)| {
                    let (col, row) = index.cell(lon, lat);
                    [col as u32, row as u32]
                })
                .collect();
            let mut offsets = vec![0u32; index.columns * index.rows + 1];
            // Edges are visited in ascending order, so each cell needs only
            // its previous one to write the next gap.
            let mut last = vec![0u32; offsets.len() - 1];
            if !index.visit_cells(graph, &cells, reference_limit, |cell, edge| {
                push_gap(edge - last[cell], |_| offsets[cell + 1] += 1);
                last[cell] = edge;
            }) {
                index.cell_degrees *= 2.;
                index.columns = ((max_lon - min_lon) / index.cell_degrees).floor() as usize + 1;
                index.rows = ((max_lat - min_lat) / index.cell_degrees).floor() as usize + 1;
                continue;
            }
            for cell in 1..offsets.len() {
                offsets[cell] += offsets[cell - 1];
            }
            let mut edges = vec![0_u8; *offsets.last().unwrap() as usize];
            last.fill(0);
            // Use the starts as cursors, then shift the ends back by one
            // slot. Input order within each cell is unchanged.
            index.visit_cells(graph, &cells, reference_limit, |cell, edge| {
                push_gap(edge - last[cell], |byte| {
                    edges[offsets[cell] as usize] = byte;
                    offsets[cell] += 1;
                });
                last[cell] = edge;
            });
            offsets.rotate_right(1);
            offsets[0] = 0;
            index.cell_offsets = offsets;
            index.cell_edges = edges;
            break;
        }
        let (component, largest) = weak_components(graph);
        index.main_network = node_bits(&component, largest);
        index
    }

    #[cfg_attr(feature = "node", allow(dead_code))]
    pub fn byte_length(&self) -> usize {
        (self.cell_offsets.capacity() + self.source_blocks.capacity()) * std::mem::size_of::<u32>()
            + self.cell_edges.capacity()
            + self.main_network.capacity() * std::mem::size_of::<u64>()
    }

    fn visit_cells(
        &self,
        graph: &DriveGraph<'_>,
        cells: &[[u32; 2]],
        mut remaining: usize,
        mut visit: impl FnMut(usize, u32),
    ) -> bool {
        for (source, span) in graph.edge_offsets.windows(2).enumerate() {
            let [x, y] = cells[source];
            for edge in span[0]..span[1] {
                let [u, v] = cells[graph.edge_targets[edge as usize] as usize];
                let width = x.abs_diff(u) as usize + 1;
                let height = y.abs_diff(v) as usize + 1;
                let Some(rest) = remaining.checked_sub(width.saturating_mul(height)) else {
                    return false;
                };
                remaining = rest;
                let first = y.min(v) as usize * self.columns + x.min(u) as usize;
                for row in 0..height {
                    let start = first + row * self.columns;
                    for cell in start..start + width {
                        visit(cell, edge);
                    }
                }
            }
        }
        true
    }

    fn cell(&self, lon: f64, lat: f64) -> (usize, usize) {
        let column = ((lon - self.min_lon) / self.cell_degrees).floor();
        let row = ((lat - self.min_lat) / self.cell_degrees).floor();
        (
            column.clamp(0.0, (self.columns - 1) as f64) as usize,
            row.clamp(0.0, (self.rows - 1) as f64) as usize,
        )
    }

    /// Every directed edge within `radius` meters of `point`, with its distance
    /// and the projection's position along the edge.
    #[cfg(test)]
    fn segments_within(
        &self,
        graph: &DriveGraph<'_>,
        point: [f64; 2],
        radius: f64,
    ) -> Vec<Projection> {
        self.segments_bounded(graph, point, radius, None).unwrap()
    }

    #[cfg(test)]
    fn segments_bounded(
        &self,
        graph: &DriveGraph<'_>,
        point: [f64; 2],
        radius: f64,
        maximum: Option<usize>,
    ) -> Option<Vec<Projection>> {
        self.segments_matching(graph, point, radius, maximum, &|_| true)
    }

    fn segments_matching(
        &self,
        graph: &DriveGraph<'_>,
        point: [f64; 2],
        radius: f64,
        maximum: Option<usize>,
        eligible: &impl Fn(u32) -> bool,
    ) -> Option<Vec<Projection>> {
        let mut found = Vec::new();
        let complete = self.visit_segments(graph, point, radius, eligible, &mut |projection| {
            if maximum.is_some_and(|limit| found.len() >= limit) {
                return false;
            }
            found.push(projection);
            true
        });
        if !complete {
            return None;
        }
        found.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        Some(found)
    }

    pub(crate) fn visit_segments(
        &self,
        graph: &DriveGraph<'_>,
        point: [f64; 2],
        radius: f64,
        eligible: &impl Fn(u32) -> bool,
        visit: &mut impl FnMut(Projection) -> bool,
    ) -> bool {
        let meters_per_lat = EARTH_RADIUS_M.to_radians();
        let meters_per_lon = meters_per_lat * point[1].to_radians().cos().max(1e-6);
        let (column_start, row_start) = self.cell(
            point[0] - radius / meters_per_lon,
            point[1] - radius / meters_per_lat,
        );
        let (column_end, row_end) = self.cell(
            point[0] + radius / meters_per_lon,
            point[1] + radius / meters_per_lat,
        );
        for row in row_start..=row_end {
            for column in column_start..=column_end {
                let cell = row * self.columns + column;
                let mut earlier = None;
                for edge in self.edges(cell) {
                    if !eligible(edge) {
                        continue;
                    }
                    let source = match earlier {
                        Some(earlier) => graph.edge_source_after(earlier, edge as usize),
                        None => graph.edge_source(edge as usize),
                    };
                    earlier = Some(source);
                    let target = graph.edge_targets[edge as usize] as usize;
                    // Every edge occupies a rectangular range of index cells.
                    // Visit only the first cell shared with this query, avoiding
                    // duplicate projections and a query-sized deduplication set.
                    // Every entry in the query's first cell is already its
                    // first occurrence. Small endpoint searches often use only
                    // that cell, so avoid recomputing the edge's cell bounds.
                    if column != column_start || row != row_start {
                        let (first_column, first_row) = self.cell(
                            graph.lons[source].min(graph.lons[target]),
                            graph.lats[source].min(graph.lats[target]),
                        );
                        if column != first_column.max(column_start)
                            || row != first_row.max(row_start)
                        {
                            continue;
                        }
                    }
                    // Local planar coordinates around the point, in meters.
                    let project = |node: usize| {
                        [
                            (graph.lons[node] - point[0]) * meters_per_lon,
                            (graph.lats[node] - point[1]) * meters_per_lat,
                        ]
                    };
                    let (a, b) = (project(source), project(target));
                    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
                    let length_squared = dx * dx + dy * dy;
                    let fraction = if length_squared > 0.0 {
                        (-(a[0] * dx + a[1] * dy) / length_squared).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let (x, y) = (a[0] + fraction * dx, a[1] + fraction * dy);
                    let distance = (x * x + y * y).sqrt();
                    // OSM integer coordinates and decimal query coordinates can
                    // differ by a few floating-point ulps. Normalize sub-micron
                    // projection noise so a zero walking limit still permits
                    // an endpoint exactly on its road.
                    let distance = if distance <= 1e-6 { 0. } else { distance };
                    if distance <= radius {
                        // The same point along the edge, exact at its ends,
                        // so a leg ending at a node meets the next one there.
                        let along = |from: f64, to: f64| {
                            if fraction >= 1.0 {
                                to
                            } else {
                                from + fraction * (to - from)
                            }
                        };
                        let road = [
                            along(graph.lons[source], graph.lons[target]),
                            along(graph.lats[source], graph.lats[target]),
                        ];
                        if !visit((distance, edge, fraction, road)) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep routing bounds and attachment policy explicit at the search boundary."
    )]
    pub(crate) fn attach_bicycle_matching(
        &self,
        graph: &DriveGraph<'_>,
        point: [f64; 2],
        maximum_walk_meters: f64,
        speed: f64,
        origin: bool,
        nearest_road_only: bool,
        eligible: &impl Fn(u32) -> bool,
    ) -> BikeAttachment {
        let attached = self.attach_matching(
            graph,
            point,
            maximum_walk_meters,
            speed,
            origin,
            nearest_road_only,
            eligible,
        );
        BikeAttachment {
            nearest_meters: attached.nearest_meters,
            speed,
            origin,
            candidates: attached
                .candidates
                .into_iter()
                .map(|c| BikeCandidate {
                    node: c.node,
                    edge: c.edge,
                    fraction: c.fraction,
                    walk_meters: c.walk_meters,
                })
                .collect(),
        }
    }

    /// Failed bicycle searches can consider the entire permitted connector
    /// radius. Bound query-local storage; never report an incomplete scan as
    /// a valid no-path answer. Ordinary driving keeps its existing matching.
    pub(crate) fn attach_bicycle_full_radius(
        &self,
        graph: &DriveGraph<'_>,
        point: [f64; 2],
        maximum_walk_meters: f64,
        speed: f64,
        origin: bool,
        eligible: &impl Fn(u32) -> bool,
    ) -> Result<BikeAttachment, String> {
        const BUDGET: usize = 512 * 1024;
        let maximum = BUDGET / std::mem::size_of::<BikeCandidate>();
        let mut candidates = Vec::new();
        let complete = self.visit_segments(graph, point, maximum_walk_meters, eligible, &mut |p| {
            if graph.edge_time_units[p.1 as usize] >= graph.closed_time_units {
                return true;
            }
            if candidates.len() >= maximum {
                return false;
            }
            if candidates.len() == candidates.capacity() {
                let capacity = (candidates.capacity().max(16) * 2).min(maximum);
                candidates.reserve_exact(capacity - candidates.len());
            }
            candidates.push(BikeCandidate {
                node: if origin {
                    graph.edge_targets[p.1 as usize]
                } else {
                    graph.edge_source(p.1 as usize) as u32
                },
                edge: p.1,
                fraction: p.2,
                walk_meters: p.0,
            });
            true
        });
        if !complete {
            return Err(
                "Bicycle endpoint matching exceeded its 512 KiB candidate budget; reduce maxWalkKm"
                    .into(),
            );
        }
        candidates.sort_unstable_by(|a, b| {
            a.walk_meters
                .total_cmp(&b.walk_meters)
                .then(a.edge.cmp(&b.edge))
        });
        Ok(BikeAttachment {
            nearest_meters: candidates.first().map(|c| c.walk_meters),
            candidates,
            speed,
            origin,
        })
    }

    /// The road candidates for one endpoint, or none when no drivable road
    /// lies within `maximum_walk_meters`.
    pub fn attach(
        &self,
        graph: &DriveGraph<'_>,
        point: [f64; 2],
        maximum_walk_meters: f64,
        walking_speed_mps: f64,
        origin: bool,
        nearest_road_only: bool,
    ) -> Attachment {
        self.attach_matching(
            graph,
            point,
            maximum_walk_meters,
            walking_speed_mps,
            origin,
            nearest_road_only,
            &|_| true,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep routing bounds and attachment policy explicit at the search boundary."
    )]
    pub(crate) fn attach_matching(
        &self,
        graph: &DriveGraph<'_>,
        point: [f64; 2],
        maximum_walk_meters: f64,
        walking_speed_mps: f64,
        origin: bool,
        nearest_road_only: bool,
        eligible: &impl Fn(u32) -> bool,
    ) -> Attachment {
        let mut radius = FIRST_SEARCH_RADIUS_M.min(maximum_walk_meters);
        let segments = loop {
            let segments = self
                .segments_matching(graph, point, radius, None, eligible)
                .unwrap();
            let wanted = match segments.first() {
                Some(nearest) => (nearest.0 + ALTERNATIVE_TOLERANCE_M).min(maximum_walk_meters),
                None if radius >= maximum_walk_meters => break segments,
                None => (radius * 4.0).min(maximum_walk_meters),
            };
            if wanted <= radius {
                break segments;
            }
            radius = wanted;
        };
        let Some(nearest) = segments.first().map(|segment| segment.0) else {
            return Attachment {
                nearest_meters: None,
                candidates: Vec::new(),
            };
        };
        let tolerance = if nearest_road_only {
            SAME_ROAD_TOLERANCE_M
        } else {
            ALTERNATIVE_TOLERANCE_M
        };
        let mut chosen: Vec<_> = segments
            .iter()
            .copied()
            .take_while(|segment| segment.0 <= nearest + tolerance)
            .collect();
        // A nearest road cut off from the main network (a parking aisle, a
        // fragment at the extract boundary) cannot be the only way in or out.
        let connected = |edge: u32| {
            let source = graph.edge_source(edge as usize);
            self.on_main_network(source)
        };
        if !nearest_road_only && !chosen.iter().any(|segment| connected(segment.1)) {
            let mut wider = self
                .segments_matching(graph, point, maximum_walk_meters, None, eligible)
                .unwrap();
            wider.retain(|segment| connected(segment.1));
            if let Some(first) = wider.first().map(|segment| segment.0) {
                chosen.extend(
                    wider
                        .into_iter()
                        .take_while(|segment| segment.0 <= first + ALTERNATIVE_TOLERANCE_M),
                );
            }
        }
        // A closure keeps the point where it is; it only removes the ways in.
        let candidates = chosen
            .into_iter()
            .filter(|segment| graph.edge_time_units[segment.1 as usize] < graph.closed_time_units)
            .map(|p| RoadCandidate::projected(graph, p, walking_speed_mps, origin))
            .collect();
        Attachment {
            nearest_meters: Some(nearest),
            candidates,
        }
    }
}

/// Weakly connected components; returns each node's component and the largest.
fn weak_components(graph: &DriveGraph<'_>) -> (Vec<u32>, u32) {
    let node_count = graph.lons.len();
    let mut parent: Vec<u32> = (0..node_count as u32).collect();
    fn root(parent: &mut [u32], mut node: u32) -> u32 {
        while parent[node as usize] != node {
            let grandparent = parent[parent[node as usize] as usize];
            parent[node as usize] = grandparent;
            node = grandparent;
        }
        node
    }
    for source in 0..node_count {
        for edge in graph.edge_offsets[source] as usize..graph.edge_offsets[source + 1] as usize {
            let (a, b) = (
                root(&mut parent, source as u32),
                root(&mut parent, graph.edge_targets[edge]),
            );
            if a != b {
                parent[a.max(b) as usize] = a.min(b);
            }
        }
    }
    let mut sizes = vec![0_u32; node_count];
    for node in 0..node_count {
        parent[node] = root(&mut parent, node as u32);
        sizes[parent[node] as usize] += 1;
    }
    let largest = (0..node_count)
        .max_by_key(|&node| (sizes[node], std::cmp::Reverse(node)))
        .unwrap_or(0) as u32;
    (parent, largest)
}

/// Driving straight along one shared edge, when both endpoints project onto
/// it in its direction. The node search cannot express this trip.
pub(crate) fn same_edge(
    origin: &RoadCandidate,
    destination: &RoadCandidate,
    graph: &DriveGraph<'_>,
) -> Option<(f64, f64)> {
    if origin.edge != destination.edge
        || destination.fraction < origin.fraction
        || graph.edge_time_units[origin.edge as usize] >= graph.closed_time_units
    {
        return None;
    }
    let part = destination.fraction - origin.fraction;
    let edge = origin.edge as usize;
    Some((
        origin.walk_seconds
            + destination.walk_seconds
            + part * f64::from(graph.edge_time_units[edge]) / graph.time_units_per_second,
        origin.walk_meters
            + destination.walk_meters
            + part * f64::from(graph.edge_distance_units[edge]) / graph.distance_units_per_meter,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A straight two-way road from (0, 0) to (0.01, 0), about 1.1 km, and a
    /// detached one-way stub far to the north.
    type GraphParts = (Vec<f64>, Vec<f64>, Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>);

    fn graph() -> GraphParts {
        let lons = vec![0.0, 0.01, 0.0, 0.0001];
        let lats = vec![0.0, 0.0, 0.05, 0.05];
        // 0 -> 1, 1 -> 0, 2 -> 3
        let offsets = vec![0, 1, 2, 3, 3];
        let targets = vec![1, 0, 3];
        let distances = vec![111_200, 111_200, 1_112];
        let times = vec![8_000, 8_000, 100];
        (lons, lats, offsets, targets, distances, times)
    }

    fn view<'a>(parts: &'a GraphParts) -> DriveGraph<'a> {
        DriveGraph {
            source_blocks: &[],
            lons: &parts.0,
            lats: &parts.1,
            edge_offsets: &parts.2,
            edge_targets: &parts.3,
            edge_distance_units: &parts.4,
            edge_time_units: &parts.5,
            closed_time_units: u32::MAX,
            distance_units_per_meter: 100.0,
            time_units_per_second: 100.0,
        }
    }

    #[test]
    fn source_blocks_cover_empty_nodes_and_spanning_adjacencies() {
        let mut parts = graph();
        let n = 3 * EDGE_BLOCK + 1;
        parts.2 = vec![0, 0, 1, (n - 1) as u32, n as u32];
        parts.3 = vec![0; n];
        parts.4 = vec![100; n];
        parts.5 = vec![10; n];
        let graph = view(&parts);
        let mut index = RoadIndex::build(&graph);
        for _ in 0..2 {
            let accelerated = DriveGraph {
                source_blocks: &index.source_blocks,
                ..graph
            };
            for edge in 0..n {
                assert_eq!(accelerated.edge_source(edge), graph.edge_source(edge));
                for earlier in 0..=edge {
                    let source = graph.edge_source(earlier);
                    assert_eq!(
                        accelerated.edge_source_after(source, edge),
                        graph.edge_source(edge)
                    );
                }
            }
            index.source_blocks.clear();
        }
    }

    #[test]
    fn projects_onto_the_segment_not_its_nodes() {
        let parts = graph();
        let graph = view(&parts);
        let index = RoadIndex::build(&graph);
        // 200 m south of the road's midpoint: nodes are ~570 m away.
        let point = [0.005, -0.0018];
        let attachment = index.attach(&graph, point, 1_200.0, 4.8 / 3.6, true, false);
        let nearest = attachment.nearest_meters.unwrap();
        assert!((nearest - 200.0).abs() < 2.0, "{nearest}");
        // Both directions of the one road, each driving on from the midpoint.
        let nodes: Vec<_> = attachment.by_node().iter().map(|c| c.node).collect();
        assert_eq!(nodes.len(), 2);
        for candidate in attachment.by_node() {
            assert!((candidate.drive_meters - 556.0).abs() < 1.0);
            assert!((candidate.drive_seconds - 40.0).abs() < 0.1);
            assert!((candidate.walk_seconds - nearest / (4.8 / 3.6)).abs() < 1e-9);
        }
    }

    #[test]
    fn bounded_candidates_count_unique_edges_and_never_silently_truncate() {
        let parts = graph();
        let graph = view(&parts);
        let index = RoadIndex::build(&graph);
        // Each long edge occurs in several index cells, but counts only once.
        let point = [0.005, 0.];
        let two = index
            .segments_bounded(&graph, point, 1000., Some(2))
            .unwrap();
        assert_eq!(two.len(), 2);
        assert_eq!(two, index.segments_within(&graph, point, 1000.));
        assert!(
            index
                .segments_bounded(&graph, point, 1000., Some(1))
                .is_none()
        );
    }

    #[test]
    fn compact_bicycle_candidates_preserve_exact_projection_values() {
        let parts = graph();
        let graph = view(&parts);
        let index = RoadIndex::build(&graph);
        for point in [[0., 0.], [0.01, 0.], [0.005, -0.0018], [0.00005, 0.0499]] {
            for origin in [true, false] {
                let expected = index.segments_within(&graph, point, 1200.);
                let compact = index
                    .attach_bicycle_full_radius(&graph, point, 1200., 4.8 / 3.6, origin, &|_| true)
                    .unwrap();
                assert_eq!(compact.candidates.len(), expected.len());
                for (i, projection) in expected.into_iter().enumerate() {
                    let a = compact.candidate(&graph, i);
                    let b = RoadCandidate::projected(&graph, projection, 4.8 / 3.6, origin);
                    assert_eq!(
                        (
                            a.node,
                            a.edge,
                            a.fraction,
                            a.road,
                            a.walk_meters,
                            a.walk_seconds,
                            a.drive_meters,
                            a.drive_seconds
                        ),
                        (
                            b.node,
                            b.edge,
                            b.fraction,
                            b.road,
                            b.walk_meters,
                            b.walk_seconds,
                            b.drive_meters,
                            b.drive_seconds
                        )
                    );
                }
            }
        }
        assert_eq!(std::mem::size_of::<BikeCandidate>(), 24);
        for edge in 0..graph.edge_targets.len() {
            let node = graph.edge_source(edge) as u32;
            let attachment = BikeAttachment::from_candidates(
                vec![BikeCandidate {
                    node,
                    edge: edge as u32,
                    fraction: 4.,
                    walk_meters: 37.5,
                }],
                1.25,
                true,
            );
            let vertex = attachment.candidate(&graph, 0);
            assert_eq!(vertex.node, node);
            assert_eq!(
                vertex.road,
                [graph.lons[node as usize], graph.lats[node as usize]]
            );
            assert_eq!(vertex.drive_meters, 0.);
            assert_eq!(vertex.drive_seconds, 0.);
            assert_eq!(vertex.walk_seconds, 30.);
            assert!(vertex.walk_network);
        }
    }

    #[test]
    fn dense_bicycle_endpoints_fit_a_fixed_byte_budget_without_truncation() {
        for count in [20_000, 22_000] {
            let mut parts = (
                vec![0.001; count + 1],
                vec![0.; count + 1],
                vec![count as u32; count + 2],
                (1..=count as u32).collect(),
                vec![11_120; count],
                vec![800; count],
            );
            parts.0[0] = 0.;
            parts.2[0] = 0;
            let graph = view(&parts);
            let index = RoadIndex::build(&graph);
            for origin in [true, false] {
                let result = index.attach_bicycle_full_radius(
                    &graph,
                    [0.0005, 0.0001],
                    1200.,
                    4.8 / 3.6,
                    origin,
                    &|_| true,
                );
                if count == 20_000 {
                    let result = result.unwrap();
                    assert_eq!(result.candidates.len(), count);
                    assert!(
                        result.candidates.capacity() * std::mem::size_of::<BikeCandidate>()
                            <= 512 * 1024
                    );
                    for (i, c) in result.candidates.iter().enumerate() {
                        assert_eq!(c.edge, i as u32);
                        assert_eq!(c.node, if origin { i as u32 + 1 } else { 0 });
                        assert!((c.fraction - 0.5).abs() < 1e-15);
                    }
                } else {
                    assert!(result.err().unwrap().contains("512 KiB"));
                }
            }
        }
    }

    #[test]
    fn long_diagonals_bound_index_references_without_losing_projections() {
        let parts = (
            vec![0., 2., 0., 2.],
            vec![0., 2., 2., 0.],
            vec![0, 2, 3, 4, 5],
            vec![1, 2, 0, 3, 2],
            vec![32_000_000; 5],
            vec![1000; 5],
        );
        let graph = view(&parts);
        let index = RoadIndex::build(&graph);
        let references: usize = (0..index.columns * index.rows)
            .map(|cell| index.edges(cell).count())
            .sum();
        assert!(
            references <= 8 * graph.edge_targets.len(),
            "{references} references for {} edges",
            graph.edge_targets.len()
        );
        println!(
            "Long-edge index: {references} references, {} retained bytes",
            index.byte_length()
        );
        let mut all = RoadIndex::build(&graph);
        all.columns = 1;
        all.rows = 1;
        all.cell_offsets = vec![0, graph.edge_targets.len() as u32];
        all.cell_edges = vec![0, 1, 1, 1, 1];
        for x in -1..=9 {
            for y in -1..=9 {
                for radius in [0., 40., 4000., 40000.] {
                    let point = [x as f64 * 0.25, y as f64 * 0.25];
                    assert_eq!(
                        index.segments_within(&graph, point, radius),
                        all.segments_within(&graph, point, radius)
                    );
                }
            }
        }
    }

    #[test]
    fn cell_clipping_matches_a_single_cell_full_edge_scan() {
        let parts = (
            vec![0., 0.02, 0., 0.02],
            vec![0., 0.02, 0.02, 0.],
            vec![0, 2, 3, 4, 5],
            vec![1, 2, 0, 3, 2],
            vec![100_000; 5],
            vec![1000; 5],
        );
        let graph = view(&parts);
        let index = RoadIndex::build(&graph);
        let mut all = RoadIndex::build(&graph);
        all.columns = 1;
        all.rows = 1;
        all.cell_offsets = vec![0, graph.edge_targets.len() as u32];
        all.cell_edges = vec![0, 1, 1, 1, 1];
        for x in -1..=5 {
            for y in -1..=5 {
                for radius in [0., 40., 400., 2000.] {
                    let point = [x as f64 * 0.005, y as f64 * 0.005];
                    assert_eq!(
                        index.segments_within(&graph, point, radius),
                        all.segments_within(&graph, point, radius)
                    );
                }
            }
        }
    }

    /// Released caches hold plain edge lists and component numbers. They must
    /// open as the same index, and what is written must read back in them.
    #[test]
    fn compact_cells_hold_every_edge_and_keep_the_stored_layout() {
        let mut state = 9_u64;
        let mut random = |bound: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % bound
        };
        let nodes = 5_000;
        let lons: Vec<_> = (0..nodes).map(|_| random(90_000) as f64 / 1e6).collect();
        let lats: Vec<_> = (0..nodes).map(|_| random(70_000) as f64 / 1e6).collect();
        let (mut offsets, mut targets) = (vec![0], Vec::new());
        for node in 0..nodes as u64 {
            // One node in ten is on its own or in a small detached group.
            if node % 10 != 0 {
                // Long runs from one node push other cells' gaps past 127.
                for _ in 0..1 + random(if node % 97 == 0 { 900 } else { 4 }) {
                    let target = random(nodes as u64) as u32;
                    if !target.is_multiple_of(10) {
                        targets.push(target);
                    }
                }
            }
            offsets.push(targets.len() as u32);
        }
        let costs = vec![100; targets.len()];
        let parts = (lons, lats, offsets, targets, costs.clone(), costs);
        let graph = view(&parts);
        let index = RoadIndex::build(&graph);
        assert!(index.valid_layout(nodes, graph.edge_targets.len()));
        let mut cells = vec![Vec::new(); index.columns * index.rows];
        for edge in 0..graph.edge_targets.len() {
            let (from, to) = (graph.edge_source(edge), graph.edge_targets[edge] as usize);
            let (a, b) = (
                index.cell(graph.lons[from], graph.lats[from]),
                index.cell(graph.lons[to], graph.lats[to]),
            );
            for row in a.1.min(b.1)..=a.1.max(b.1) {
                for column in a.0.min(b.0)..=a.0.max(b.0) {
                    cells[row * index.columns + column].push(edge as u32);
                }
            }
        }
        for (cell, edges) in cells.iter().enumerate() {
            assert!(index.edges(cell).eq(edges.iter().copied()), "cell {cell}");
        }
        assert!(index.cell_edges.iter().any(|&byte| byte >= 128));
        let (component, largest) = weak_components(&graph);
        assert!((0..nodes).all(|n| index.on_main_network(n) == (component[n] == largest)));
        assert!((0..nodes).any(|n| !index.on_main_network(n)));

        let config = bincode::config::legacy();
        let released = StoredRoadIndex {
            min_lon: index.min_lon,
            min_lat: index.min_lat,
            columns: index.columns,
            rows: index.rows,
            cell_degrees: index.cell_degrees,
            cell_offsets: std::iter::once(0)
                .chain(cells.iter().scan(0, |end, edges| {
                    *end += edges.len() as u32;
                    Some(*end)
                }))
                .collect(),
            cell_edges: cells.concat(),
            component,
            largest_component: largest,
        };
        let bytes = bincode::serde::encode_to_vec(&released, config).unwrap();
        let (opened, _): (RoadIndex, _) =
            bincode::serde::decode_from_slice(&bytes, config).unwrap();
        assert_eq!(opened.cell_offsets, index.cell_offsets);
        assert_eq!(opened.cell_edges, index.cell_edges);
        assert_eq!(opened.main_network, index.main_network);
        assert!(opened.valid_layout(nodes, graph.edge_targets.len()));

        let bytes = bincode::serde::encode_to_vec(&index, config).unwrap();
        let (reread, _): (StoredRoadIndex, _) =
            bincode::serde::decode_from_slice(&bytes, config).unwrap();
        assert_eq!(reread.cell_offsets, released.cell_offsets);
        assert_eq!(reread.cell_edges, released.cell_edges);
        assert!((0..nodes).all(|n| {
            (reread.component[n] == reread.largest_component) == index.on_main_network(n)
        }));

        // A damaged cache is refused, not decoded into wrong roads.
        for damage in [
            |s: &mut StoredRoadIndex| s.cell_edges.reverse(),
            |s: &mut StoredRoadIndex| *s.cell_offsets.last_mut().unwrap() += 1,
            |s: &mut StoredRoadIndex| s.cell_edges.push(1),
        ] {
            let mut stored = StoredRoadIndex {
                cell_offsets: released.cell_offsets.clone(),
                cell_edges: released.cell_edges.clone(),
                component: released.component.clone(),
                ..released
            };
            damage(&mut stored);
            let bytes = bincode::serde::encode_to_vec(&stored, config).unwrap();
            assert!(bincode::serde::decode_from_slice::<RoadIndex, _>(&bytes, config).is_err());
        }
    }

    #[test]
    fn blocks_beyond_the_walking_limit_and_skips_detached_roads() {
        let parts = graph();
        let graph = view(&parts);
        let index = RoadIndex::build(&graph);
        let far = index.attach(&graph, [0.005, -0.02], 1_200.0, 4.8 / 3.6, true, false);
        assert!(far.nearest_meters.is_none() && far.candidates.is_empty());
        // Next to the detached stub, the main road is also offered.
        let stub = index.attach(&graph, [0.00005, 0.0499], 6_000.0, 4.8 / 3.6, true, false);
        assert!(stub.candidates.iter().any(|c| c.edge == 2));
        assert!(stub.candidates.iter().any(|c| c.edge != 2));
    }

    #[test]
    fn same_edge_trips_follow_the_edge_direction() {
        let parts = graph();
        let graph = view(&parts);
        let index = RoadIndex::build(&graph);
        let speed = 4.8 / 3.6;
        let origin = index.attach(&graph, [0.002, 0.0001], 1_200.0, speed, true, true);
        let destination = index.attach(&graph, [0.008, 0.0001], 1_200.0, speed, false, true);
        let forward = |a: &Attachment, edge| *a.candidates.iter().find(|c| c.edge == edge).unwrap();
        let (seconds, meters) =
            same_edge(&forward(&origin, 0), &forward(&destination, 0), &graph).unwrap();
        assert!(
            (meters - (0.6 * 1_112.0 + 2.0 * 11.12)).abs() < 1.0,
            "{meters}"
        );
        assert!(
            (seconds - (0.6 * 80.0 + 2.0 * 11.12 / speed)).abs() < 0.1,
            "{seconds}"
        );
        // Against the edge's direction there is no direct trip on edge 0.
        assert!(same_edge(&forward(&destination, 0), &forward(&origin, 0), &graph).is_none());
    }
}
