#[cfg(not(feature = "node"))]
use crate::standalone_types as napi;
use memmap2::Mmap;
use napi::bindgen_prelude::Error;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::mem::{align_of, size_of};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use crate::snapshot_validation::{
    all_values, checked_array_byte_range, csr_offsets_are_valid, validate_array_layouts,
};

pub(crate) const HEADER_BYTES: usize = 4096;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Header {
    pub(crate) magic: String,
    pub(crate) version: u32,
    pub(crate) node_count: usize,
    pub(crate) edge_count: usize,
    pub(crate) spatial_min_lat: f64,
    pub(crate) spatial_min_lon: f64,
    pub(crate) spatial_cell_degrees: f64,
    pub(crate) spatial_rows: usize,
    pub(crate) spatial_columns: usize,
    pub(crate) spatial_node_order: String,
    arrays: HashMap<String, ArrayDescriptor>,
}

#[derive(Debug, Deserialize)]
struct ArrayDescriptor {
    #[serde(rename = "type")]
    type_name: String,
    offset: usize,
    length: usize,
}

pub(crate) struct Snapshot {
    pub(crate) mmap: Arc<Mmap>,
    pub(crate) header: Header,
    reciprocal_edge_flags_range: Range<usize>,
    long_edges: LongEdges,
    /// Edge lengths in reverse adjacency order, built on first use.
    reverse_edge_distances: OnceLock<Vec<f64>>,
    /// Heap of the indexes fixed at opening. Scenario collections take a
    /// memory ledger after queries; walking every cell each time cost more
    /// than many routes.
    fixed_heap_bytes: usize,
}

/// The end nodes of streets too long for a coordinate's vertex search to find.
#[derive(Default, Serialize, Deserialize)]
struct LongEdges {
    /// `[row, column]` of each cell that such a street crosses, ascending.
    cells: Vec<[i32; 2]>,
    /// Where each cell's nodes start, and the end of the last cell's.
    offsets: Vec<u32>,
    /// Ascending within a cell.
    nodes: Vec<u32>,
    /// Streets crossing too many cells, with their bounds.
    unindexed: Vec<([u32; 2], [f64; 4])>,
}

impl LongEdges {
    /// Each crossing is a cell, numbered row by row, and a node.
    fn new(
        cell_count: usize,
        columns: usize,
        crossings: &[Vec<[u32; 2]>],
        unindexed: Vec<([u32; 2], [f64; 4])>,
    ) -> Self {
        // Where the next node of each cell goes. Counting is far cheaper than
        // sorting millions of crossings.
        let mut next = vec![0_u32; cell_count + 1];
        for &[cell, _] in crossings.iter().flatten() {
            next[cell as usize + 1] += 1;
        }
        for cell in 0..cell_count {
            next[cell + 1] += next[cell];
        }
        let mut nodes = vec![0; next[cell_count] as usize];
        for &[cell, node] in crossings.iter().flatten() {
            let next = &mut next[cell as usize];
            nodes[*next as usize] = node;
            *next += 1;
        }
        // Each `next` is now the end of its cell. Keep every node once.
        let mut index = Self {
            unindexed,
            ..Self::default()
        };
        let (mut start, mut kept) = (0, 0);
        for (cell, &end) in next[..cell_count].iter().enumerate() {
            let range = start..end as usize;
            start = range.end;
            if range.is_empty() {
                continue;
            }
            index
                .cells
                .push([(cell / columns) as i32, (cell % columns) as i32]);
            index.offsets.push(kept as u32);
            nodes[range.clone()].sort_unstable();
            let first = kept;
            for i in range {
                let node = nodes[i];
                if kept == first || nodes[kept - 1] != node {
                    nodes[kept] = node;
                    kept += 1;
                }
            }
        }
        index.offsets.push(kept as u32);
        nodes.truncate(kept);
        nodes.shrink_to_fit();
        index.nodes = nodes;
        index.cells.shrink_to_fit();
        index.offsets.shrink_to_fit();
        index
    }

    /// Whether a saved index can serve a graph of `node_count` nodes.
    #[cfg(feature = "standalone")]
    fn fits(&self, node_count: usize) -> bool {
        self.offsets.len() == self.cells.len() + 1
            && self.offsets.first() == Some(&0)
            && self.offsets.last().copied() == u32::try_from(self.nodes.len()).ok()
            && self.offsets.is_sorted()
            && self.cells.is_sorted_by(|a, b| a < b)
            && self
                .nodes
                .iter()
                .chain(self.unindexed.iter().flat_map(|(ends, _)| ends))
                .all(|&node| (node as usize) < node_count)
    }

    fn heap_bytes(&self) -> usize {
        self.cells.capacity() * size_of::<[i32; 2]>()
            + self.offsets.capacity() * size_of::<u32>()
            + self.nodes.capacity() * size_of::<u32>()
            + self.unindexed.capacity() * size_of::<([u32; 2], [f64; 4])>()
    }
}

/// The snapshot's streets, for naming the nodes of paths over them.
pub(crate) struct SnapshotStreets {
    offsets: *const [u32],
    targets: *const [u32],
    _mapping: Arc<Mmap>,
}
// SAFETY: both slices are immutable parts of the read-only file mapping that
// `_mapping` keeps open.
unsafe impl Send for SnapshotStreets {}
unsafe impl Sync for SnapshotStreets {}

impl SnapshotStreets {
    pub(crate) fn new(snapshot: &Snapshot) -> napi::Result<Self> {
        Ok(Self {
            offsets: snapshot.u32_array("edgeOffsets")?,
            targets: snapshot.u32_array("edgeTargets")?,
            _mapping: Arc::clone(&snapshot.mmap),
        })
    }
}

impl cch::Streets for SnapshotStreets {
    #[inline]
    fn heads(&self, node: u32) -> &[u32] {
        // SAFETY: see `Send` above; the mapping outlives this borrow.
        let (offsets, targets) = unsafe { (&*self.offsets, &*self.targets) };
        &targets[offsets[node as usize] as usize..offsets[node as usize + 1] as usize]
    }
}

impl Snapshot {
    #[cfg(feature = "standalone")]
    pub(crate) fn heap_bytes(&self) -> usize {
        self.fixed_heap_bytes
            + self
                .reverse_edge_distances
                .get()
                .map_or(0, |v| v.capacity() * size_of::<f64>())
    }
    fn measure_fixed_heap_bytes(&self) -> usize {
        self.long_edges.heap_bytes()
            + self.header.arrays.capacity() * (size_of::<(String, ArrayDescriptor)>() + 1)
            + self
                .header
                .arrays
                .iter()
                .map(|(k, v)| k.capacity() + v.type_name.capacity())
                .sum::<usize>()
    }
    pub(crate) fn open(snapshot_path: &str) -> napi::Result<Self> {
        let file = File::open(snapshot_path).map_err(|error| {
            Error::from_reason(format!("Unable to open street snapshot: {error}"))
        })?;
        let mmap = unsafe {
            Mmap::map(&file).map_err(|error| {
                Error::from_reason(format!("Unable to memory-map street snapshot: {error}"))
            })?
        };
        if mmap.len() < HEADER_BYTES {
            return Err(Error::from_reason(
                "Street accelerator snapshot is truncated.",
            ));
        }
        let header_text = std::str::from_utf8(&mmap[..HEADER_BYTES])
            .map_err(|error| {
                Error::from_reason(format!("Street snapshot header is not UTF-8: {error}"))
            })?
            .trim();
        let header: Header = serde_json::from_str(header_text).map_err(|error| {
            Error::from_reason(format!("Street snapshot header is invalid: {error}"))
        })?;
        if header.magic != "vigo.street.accelerator" || header.version != 7 {
            return Err(Error::from_reason(format!(
                "Unsupported street accelerator snapshot {} version {}.",
                header.magic, header.version
            )));
        }
        crate::read_ahead(&mmap);
        validate_array_layouts(
            &mmap,
            HEADER_BYTES,
            header.arrays.iter().map(|(name, descriptor)| {
                let (element_size, alignment) = match descriptor.type_name.as_str() {
                    "Float64Array" => (size_of::<f64>(), align_of::<f64>()),
                    "Uint32Array" => (size_of::<u32>(), align_of::<u32>()),
                    "Int32Array" => (size_of::<i32>(), align_of::<i32>()),
                    "Uint8Array" => (size_of::<u8>(), align_of::<u8>()),
                    _ => (0, 1),
                };
                (
                    name.as_str(),
                    descriptor.offset,
                    descriptor.length,
                    element_size,
                    alignment,
                )
            }),
        )
        .map_err(Error::from_reason)?;
        if header.arrays.values().any(|descriptor| {
            !matches!(
                descriptor.type_name.as_str(),
                "Float64Array" | "Uint32Array" | "Int32Array" | "Uint8Array"
            )
        }) {
            return Err(Error::from_reason(
                "Street snapshot declares an unsupported array type.",
            ));
        }
        let reciprocal_edge_flags_descriptor =
            header.arrays.get("reciprocalEdgeFlags").ok_or_else(|| {
                Error::from_reason("Street snapshot is missing required reciprocalEdgeFlags data.")
            })?;
        let reciprocal_edge_flags_range = checked_array_byte_range(
            reciprocal_edge_flags_descriptor.offset,
            reciprocal_edge_flags_descriptor.length,
            size_of::<u8>(),
        )
        .filter(|range| range.start >= HEADER_BYTES && range.end <= mmap.len())
        .ok_or_else(|| {
            Error::from_reason("Street snapshot reciprocalEdgeFlags exceeds or overflows its file.")
        })?;
        let mut snapshot = Self {
            mmap: Arc::new(mmap),
            header,
            reciprocal_edge_flags_range,
            long_edges: LongEdges::default(),
            reverse_edge_distances: OnceLock::new(),
            fixed_heap_bytes: 0,
        };
        snapshot.validate()?;
        snapshot.prepare_long_edges(snapshot_path)?;
        snapshot.fixed_heap_bytes = snapshot.measure_fixed_heap_bytes();
        // Validation and the long-edge index read every array through this
        // mapping. Serve from a fresh one, so the process keeps resident only
        // the pages its queries touch; the file cache still holds the rest.
        let length = snapshot.mmap.len();
        snapshot.mmap = Arc::new(unsafe {
            Mmap::map(&file).map_err(|error| {
                Error::from_reason(format!("Unable to memory-map street snapshot: {error}"))
            })?
        });
        if snapshot.mmap.len() != length {
            return Err(Error::from_reason(
                "Street accelerator snapshot changed while opening.",
            ));
        }
        Ok(snapshot)
    }

    #[cfg(not(feature = "standalone"))]
    fn prepare_long_edges(&mut self, _path: &str) -> napi::Result<()> {
        self.index_long_edges()
    }

    #[cfg(feature = "standalone")]
    fn prepare_long_edges(&mut self, path: &str) -> napi::Result<()> {
        // The street graph itself is always mapped and validated. Only the
        // derived spatial lookup for long reciprocal edges is reusable.
        let Some(cache) =
            crate::standalone::live_cache::Cache::for_store(std::path::Path::new(path))
        else {
            return self.index_long_edges();
        };
        if let Some(edges) = cache.load::<LongEdges>(crate::standalone::live_cache::Slot::Edges)
            && edges.fits(self.header.node_count)
        {
            self.long_edges = edges;
            return Ok(());
        }
        self.index_long_edges()?;
        cache.save(crate::standalone::live_cache::Slot::Edges, &self.long_edges);
        Ok(())
    }

    fn index_long_edges(&mut self) -> napi::Result<()> {
        let lats = self.f64_array("nodeLats")?;
        let lons = self.f64_array("nodeLons")?;
        let offsets = self.u32_array("edgeOffsets")?;
        let targets = self.u32_array("edgeTargets")?;
        let reciprocal = self.reciprocal_edge_flags();
        let (rows, columns) = (self.header.spatial_rows, self.header.spatial_columns);
        let scan = |range: &Range<usize>| {
            let mut crossings = Vec::new();
            let mut unindexed = Vec::new();
            for left in range.clone() {
                for edge in offsets[left] as usize..offsets[left + 1] as usize {
                    let right = targets[edge] as usize;
                    // A conservative coordinate-span filter: short segments are
                    // already discoverable from the 160 m vertex search. Use
                    // geometry rather than an edge's possibly customized weight.
                    let long = ((lats[left] - lats[right]).abs() * 111_320.0 >= 160.0)
                        | ((lons[left] - lons[right]).abs() * 111_320.0 >= 160.0);
                    if !((left < right) & (reciprocal[edge] != 0) & long) {
                        continue;
                    }
                    let bounds = [
                        lons[left].min(lons[right]),
                        lats[left].min(lats[right]),
                        lons[left].max(lons[right]),
                        lats[left].max(lats[right]),
                    ];
                    let [west, south, east, north] = self.edge_cells(bounds);
                    let count = (i64::from(east) - i64::from(west) + 1)
                        .saturating_mul(i64::from(north) - i64::from(south) + 1);
                    let nodes = [left as u32, right as u32];
                    // Very large segments must not allocate a dense world-sized
                    // index. Keep them as bounded-box candidates instead, and
                    // any that a rounded coordinate puts outside the grid.
                    let within = south >= 0
                        && west >= 0
                        && (north as usize) < rows
                        && (east as usize) < columns;
                    if count > 4096 || !within {
                        unindexed.push((nodes, bounds));
                        continue;
                    }
                    for row in south as usize..=north as usize {
                        for col in west as usize..=east as usize {
                            let cell = (row * columns + col) as u32;
                            crossings.extend(nodes.map(|node| [cell, node]));
                        }
                    }
                }
            }
            (crossings, unindexed)
        };
        let size = lats.len().div_ceil(4).max(500_000);
        let parts: Vec<_> = (0..lats.len())
            .step_by(size)
            .map(|i| i..(i + size).min(lats.len()))
            .collect();
        let groups = crate::map_on_endpoint_pool(&parts, scan).into_iter();
        let (crossings, unindexed): (Vec<_>, Vec<_>) = groups.unzip();
        self.long_edges = LongEdges::new(
            rows * columns,
            columns,
            &crossings,
            unindexed.into_iter().flatten().collect(),
        );
        Ok(())
    }

    fn edge_cells(&self, [west, south, east, north]: [f64; 4]) -> [i32; 4] {
        let h = &self.header;
        [
            ((west - h.spatial_min_lon) / h.spatial_cell_degrees).floor() as i32,
            ((south - h.spatial_min_lat) / h.spatial_cell_degrees).floor() as i32,
            ((east - h.spatial_min_lon) / h.spatial_cell_degrees).floor() as i32,
            ((north - h.spatial_min_lat) / h.spatial_cell_degrees).floor() as i32,
        ]
    }

    /// The end nodes of every long street whose bounds come within the snap
    /// radius of a coordinate's cells. A node may be given more than once.
    pub(crate) fn for_each_long_edge_node(
        &self,
        longitude: f64,
        latitude: f64,
        mut add: impl FnMut(u32),
    ) {
        let dy = crate::SNAP_RADIUS_M / 110_574.0;
        let dx = crate::SNAP_RADIUS_M / (111_320.0 * latitude.to_radians().cos().abs()).max(1000.0);
        let bounds = [longitude - dx, latitude - dy, longitude + dx, latitude + dy];
        let [west, south, east, north] = self.edge_cells(bounds);
        let LongEdges {
            cells,
            offsets,
            nodes,
            unindexed,
        } = &self.long_edges;
        let mut cell = cells.partition_point(|cell| *cell < [south, west]);
        while let Some(&[row, col]) = cells.get(cell).filter(|cell| cell[0] <= north) {
            if col > east {
                cell += cells[cell..].partition_point(|cell| cell[0] <= row);
            } else if col < west {
                cell += cells[cell..].partition_point(|cell| *cell < [row, west]);
            } else {
                nodes[offsets[cell] as usize..offsets[cell + 1] as usize]
                    .iter()
                    .for_each(|&node| add(node));
                cell += 1;
            }
        }
        for &(ends, [w, s, e, n]) in unindexed {
            if w <= bounds[2] && e >= bounds[0] && s <= bounds[3] && n >= bounds[1] {
                ends.into_iter().for_each(&mut add);
            }
        }
    }

    fn validate(&self) -> napi::Result<()> {
        let node_lats = self.f64_array("nodeLats")?;
        let node_lons = self.f64_array("nodeLons")?;
        let edge_offsets = self.u32_array("edgeOffsets")?;
        let edge_targets = self.u32_array("edgeTargets")?;
        let edge_distances = self.f64_array("edgeDistances")?;
        let spatial_offsets = self.u32_array("spatialOffsets")?;
        let reverse_offsets = self.u32_array("reverseOffsets")?;
        let reverse_sources = self.u32_array("reverseSources")?;
        let reverse_edge_indices = self.u32_array("reverseEdgeIndices")?;
        let reciprocal_edge_flags = self.u8_array("reciprocalEdgeFlags")?;
        let node_offsets_len = self.header.node_count.checked_add(1);
        let spatial_offsets_len = self
            .header
            .spatial_rows
            .checked_mul(self.header.spatial_columns)
            .and_then(|cells| cells.checked_add(1));
        if node_lats.len() != self.header.node_count
            || node_lons.len() != self.header.node_count
            || Some(edge_offsets.len()) != node_offsets_len
            || edge_targets.len() != self.header.edge_count
            || edge_distances.len() != self.header.edge_count
            || Some(spatial_offsets.len()) != spatial_offsets_len
            || Some(reverse_offsets.len()) != node_offsets_len
            || reverse_sources.len() != self.header.edge_count
            || reverse_edge_indices.len() != self.header.edge_count
            || reciprocal_edge_flags.len() != self.header.edge_count
            || self.header.spatial_node_order != "cell_then_source_node_id"
            || !self.header.spatial_cell_degrees.is_finite()
            || self.header.spatial_cell_degrees <= 0.0
            || !self.header.spatial_min_lat.is_finite()
            || !self.header.spatial_min_lon.is_finite()
        {
            return Err(Error::from_reason(
                "Street accelerator snapshot topology is inconsistent.",
            ));
        }
        // Disjoint column groups share the bounded endpoint pool. Finish
        // validating all indices before the spatial pass dereferences them.
        let adjacency = || {
            csr_offsets_are_valid(edge_offsets, self.header.edge_count)
                && csr_offsets_are_valid(spatial_offsets, self.header.node_count)
                && all_values(edge_targets, |node| {
                    (*node as usize) < self.header.node_count
                })
                && all_values(reciprocal_edge_flags, |flag| *flag <= 1)
        };
        let reverse = || {
            csr_offsets_are_valid(reverse_offsets, self.header.edge_count)
                && all_values(reverse_sources, |node| {
                    (*node as usize) < self.header.node_count
                })
                && all_values(reverse_edge_indices, |edge| {
                    (*edge as usize) < self.header.edge_count
                })
        };
        let weights = || all_values(edge_distances, |d| d.is_finite() & (*d >= 0.0));
        let coordinates = || {
            all_values(node_lats, |v| v.is_finite() & (-90.0..=90.0).contains(v))
                && all_values(node_lons, |v| v.is_finite() & (-180.0..=180.0).contains(v))
        };
        let valid = if self.header.edge_count < 1_000_000 {
            adjacency() && reverse() && weights() && coordinates()
        } else {
            let ((a, b), (c, d)) = crate::join_endpoint_access(
                || crate::join_endpoint_access(adjacency, reverse),
                || crate::join_endpoint_access(weights, coordinates),
            );
            a && b && c && d
        };
        if !valid {
            return Err(Error::from_reason(
                "Street accelerator snapshot topology is inconsistent.",
            ));
        }
        Ok(())
    }

    fn typed_array<T>(&self, name: &str, expected_type: &str) -> napi::Result<&[T]> {
        let descriptor = self
            .header
            .arrays
            .get(name)
            .ok_or_else(|| Error::from_reason(format!("Street snapshot is missing {name}.")))?;
        if descriptor.type_name != expected_type {
            return Err(Error::from_reason(format!(
                "Street snapshot {name} has type {}, expected {expected_type}.",
                descriptor.type_name
            )));
        }
        let byte_range =
            checked_array_byte_range(descriptor.offset, descriptor.length, size_of::<T>())
                .ok_or_else(|| {
                    Error::from_reason(format!("Street snapshot {name} range overflow."))
                })?;
        if byte_range.start < HEADER_BYTES || byte_range.end > self.mmap.len() {
            return Err(Error::from_reason(format!(
                "Street snapshot {name} exceeds or is misaligned within its file."
            )));
        }
        let start = self.mmap[byte_range.start..].as_ptr();
        if !(start as usize).is_multiple_of(align_of::<T>()) {
            return Err(Error::from_reason(format!(
                "Street snapshot {name} exceeds or is misaligned within its file."
            )));
        }
        Ok(unsafe { std::slice::from_raw_parts(start.cast::<T>(), descriptor.length) })
    }

    pub(crate) fn f64_array(&self, name: &str) -> napi::Result<&[f64]> {
        self.typed_array(name, "Float64Array")
    }

    pub(crate) fn u32_array(&self, name: &str) -> napi::Result<&[u32]> {
        self.typed_array(name, "Uint32Array")
    }

    pub(crate) fn i32_array(&self, name: &str) -> napi::Result<&[i32]> {
        self.typed_array(name, "Int32Array")
    }

    pub(crate) fn u8_array(&self, name: &str) -> napi::Result<&[u8]> {
        self.typed_array(name, "Uint8Array")
    }

    pub(crate) fn reciprocal_edge_flags(&self) -> &[u8] {
        &self.mmap[self.reciprocal_edge_flags_range.clone()]
    }

    /// The length of each edge in `reverseSources` order, for searches that
    /// walk streets backwards.
    pub(crate) fn reverse_edge_distances(&self) -> napi::Result<&[f64]> {
        if let Some(distances) = self.reverse_edge_distances.get() {
            return Ok(distances);
        }
        let distances = self.f64_array("edgeDistances")?;
        let reverse = self.u32_array("reverseEdgeIndices")?;
        Ok(self.reverse_edge_distances.get_or_init(|| {
            reverse
                .iter()
                .map(|&edge| distances[edge as usize])
                .collect()
        }))
    }
}

#[cfg(test)]
mod long_edge_tests {
    use super::LongEdges;

    #[test]
    fn cells_keep_each_node_once_in_order() {
        let index = LongEdges::new(
            15,
            5,
            &[
                vec![[11, 9], [4, 7], [11, 3]],
                vec![],
                vec![[11, 9], [10, 3]],
            ],
            vec![([1, 8], [0.0; 4])],
        );
        assert_eq!(index.cells, [[0, 4], [2, 0], [2, 1]]);
        assert_eq!(index.offsets, [0, 1, 2, 4]);
        assert_eq!(index.nodes, [7, 3, 3, 9]);
        #[cfg(feature = "standalone")]
        {
            assert!(index.fits(10));
            assert!(!index.fits(9));
            assert!(!index.fits(8));
            assert!(!LongEdges::default().fits(10));
            assert!(LongEdges::new(0, 1, &[], Vec::new()).fits(0));
        }
    }
}
