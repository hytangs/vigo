#[cfg(feature = "standalone")]
use super::snaps_for_coordinate;
use super::{ReciprocalEdgeSnap, Snap, SnapWorkspace, street_attachment_with_workspace};
#[cfg(not(feature = "node"))]
use crate::standalone_types as napi;
use crate::street_snapshot::Snapshot;
use crate::terminal_access::TerminalAccessGraph;
use napi::bindgen_prelude::*;
#[cfg(feature = "node")]
use napi_derive::napi;
use rayon::prelude::*;
use std::cmp::Ordering;
#[cfg(feature = "standalone")]
use std::collections::BinaryHeap;
use std::collections::{HashMap, VecDeque};

/// Attachments retained, and the bytes of their street nodes.
const RETAINED: usize = 16_384;
const RETAINED_SNAP_BYTES: usize = 2 * 1024 * 1024;

/// Exact graph-only attachments, after scenario-specific station exits have
/// been resolved. This cache can follow the shared immutable street graph.
#[derive(Default)]
pub(super) struct SurfaceSnapCache {
    entries: HashMap<(u64, u64), (Vec<Snap>, Option<ReciprocalEdgeSnap>)>,
    order: VecDeque<(u64, u64)>,
    snap_bytes: usize,
    // Public-only and terminal-aware displacement bounds; no per-node index.
    extent_per_meter: Option<Box<[Option<[f64; 2]>; 2]>>,
}
impl SurfaceSnapCache {
    fn attach(
        &mut self,
        snapshot: &Snapshot,
        reciprocal: &[u8],
        workspace: &mut SnapWorkspace,
        lon: f64,
        lat: f64,
    ) -> napi::Result<(Vec<Snap>, Option<ReciprocalEdgeSnap>)> {
        let key = (lon.to_bits(), lat.to_bits());
        if let Some(value) = self.entries.get(&key) {
            return Ok(value.clone());
        }
        let value = street_attachment_with_workspace(snapshot, reciprocal, workspace, lon, lat)?;
        let retained = value.clone();
        self.snap_bytes += retained.0.capacity() * std::mem::size_of::<Snap>();
        self.entries.insert(key, retained);
        self.order.push_back(key);
        while (self.entries.len() > RETAINED || self.snap_bytes > RETAINED_SNAP_BYTES)
            && let Some(oldest) = self.order.pop_front()
            && let Some(retired) = self.entries.remove(&oldest)
        {
            self.snap_bytes -= retired.0.capacity() * std::mem::size_of::<Snap>();
        }
        Ok(value)
    }
    #[cfg(feature = "standalone")]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.extent_per_meter.is_none()
    }
    pub(super) fn byte_length(&self) -> usize {
        self.extent_per_meter
            .as_ref()
            .map_or(0, |_| std::mem::size_of::<[Option<[f64; 2]>; 2]>())
            + self.entries.capacity()
                * (std::mem::size_of::<(u64, u64)>()
                    + std::mem::size_of::<(Vec<Snap>, Option<ReciprocalEdgeSnap>)>()
                    + 1)
            + self.snap_bytes
            + self.order.capacity() * std::mem::size_of::<(u64, u64)>()
    }
}
use std::time::Instant;

const DURATION_EPSILON_MINUTES: f64 = 1e-9;
const DISTANCE_EPSILON_M: f64 = 1e-6;

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct StreetSurfaceInput {
    /// Internal Studio reference-state retention or scenario reuse; absent means a fresh search.
    pub surface_reuse: Option<String>,
    pub bounds: Vec<f64>,
    pub width: u32,
    pub height: u32,
    pub seed_coordinates: Vec<f64>,
    pub seed_durations_minutes: Vec<f64>,
    pub seed_member_indices: Option<Vec<i32>>,
    pub seed_walk_distances_m: Option<Vec<f64>>,
    pub maximum_walk_m: f64,
    pub walk_speed_kph: f64,
    pub maximum_duration_minutes: f64,
    pub independent_terminal_walk: bool,
    pub include_nodes: bool,
    pub node_evidence_limit: u32,
    pub include_edges: bool,
    pub edge_evidence_limit: u32,
    pub expand_bounds_to_reached_edges: bool,
    /// Durations to reach the seeds rather than from them: streets are
    /// walked backwards, so one-way paths keep their direction.
    pub reverse_direction: Option<bool>,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct StreetSurfaceNode {
    pub longitude: f64,
    pub latitude: f64,
    pub duration_minutes: f64,
    pub walk_distance_m: f64,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct StreetSurfaceEdge {
    pub from_longitude: f64,
    pub from_latitude: f64,
    pub to_longitude: f64,
    pub to_latitude: f64,
    pub duration_minutes: f64,
    pub from_duration_minutes: f64,
    pub walk_distance_m: f64,
    pub transit_arrival_minutes: Option<f64>,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct StreetSurfaceResult {
    pub reused_labels: u32,
    pub reused_raster: bool,
    pub reuse_cache_bytes: f64,
    pub reference_build_ns: f64,
    pub seed_ns: f64,
    pub propagation_ns: f64,
    pub envelope_ns: f64,
    pub raster_ns: f64,
    pub values: Vec<f64>,
    pub full_surface_values: Option<Vec<f64>>,
    pub full_surface_bounds: Option<Vec<f64>>,
    pub snapped_seeds: u32,
    pub settled_labels: u32,
    pub relaxed_edges: u32,
    pub retained_labels: u32,
    pub reached_pixels: u32,
    pub query_ns: f64,
    pub node_evidence: Vec<StreetSurfaceNode>,
    pub node_evidence_truncated: bool,
    pub reached_edge_count: u32,
    pub reached_edge_length_m: f64,
    pub edge_evidence: Vec<StreetSurfaceEdge>,
    pub edge_evidence_truncated: bool,
    pub edge_evidence_nodes: Option<Float64Array>,
    pub edge_evidence_endpoints: Option<Uint32Array>,
    pub edge_evidence_ids: Option<Uint32Array>,
    pub edge_evidence_durations: Option<Float64Array>,
    pub edge_evidence_start_durations: Option<Float64Array>,
    pub edge_evidence_start_fractions: Option<Float64Array>,
    pub edge_evidence_end_fractions: Option<Float64Array>,
    pub edge_evidence_walk_distances: Option<Float64Array>,
    pub edge_evidence_transit_arrivals: Option<Float64Array>,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct TimedConnectorInput {
    pub seed_coordinates: Vec<f64>,
    pub seed_durations_minutes: Vec<f64>,
    pub seed_maximum_walk_m: Vec<f64>,
    pub seed_indices: Vec<u32>,
    pub target_coordinates: Vec<f64>,
    pub default_maximum_walk_m: f64,
    pub walk_speed_kph: f64,
    pub maximum_duration_minutes: f64,
    pub include_target_matrix: bool,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct TimedConnectorResult {
    pub durations_minutes: Vec<f64>,
    pub walk_distances_m: Vec<f64>,
    pub seed_indices: Vec<i32>,
    pub matrix_durations_minutes: Vec<f64>,
    pub matrix_walk_distances_m: Vec<f64>,
    pub matrix_ready_pairs: u32,
    pub searches: u32,
    pub snapped_seeds: u32,
    pub snapped_targets: u32,
    pub reached_targets: u32,
    pub settled_labels: u32,
    pub relaxed_edges: u32,
    pub retained_labels: u32,
    pub aggregate_cch_accelerated: bool,
    pub aggregate_cch_query_ns: f64,
    pub matrix_cch_accelerated: bool,
    pub matrix_cch_query_ns: f64,
    pub query_ns: f64,
}

struct StreetGraph<'a, const ENDPOINTS: bool = false> {
    node_lats: &'a [f64],
    node_lons: &'a [f64],
    edge_offsets: &'a [u32],
    edge_targets: &'a [u32],
    edge_distances_m: &'a [f64],
    terminal: Option<&'a TerminalAccessGraph>,
}

impl<'a, const ENDPOINTS: bool> StreetGraph<'a, ENDPOINTS> {
    fn open(snapshot: &'a Snapshot) -> napi::Result<Self> {
        Ok(Self {
            node_lats: snapshot.f64_array("nodeLats")?,
            node_lons: snapshot.f64_array("nodeLons")?,
            edge_offsets: snapshot.u32_array("edgeOffsets")?,
            edge_targets: snapshot.u32_array("edgeTargets")?,
            edge_distances_m: snapshot.f64_array("edgeDistances")?,
            terminal: None,
        })
    }

    /// The same streets walked backwards: a node's edges are those that
    /// enter it, and each leads to its source.
    fn reversed(snapshot: &'a Snapshot) -> napi::Result<Self> {
        Ok(Self {
            edge_offsets: snapshot.u32_array("reverseOffsets")?,
            edge_targets: snapshot.u32_array("reverseSources")?,
            edge_distances_m: snapshot.reverse_edge_distances()?,
            ..Self::open(snapshot)?
        })
    }

    #[inline(always)]
    fn node_count(&self) -> usize {
        if ENDPOINTS {
            self.terminal
                .map_or(self.node_lats.len(), |t| t.surface_node_count())
        } else {
            self.node_lats.len()
        }
    }

    #[inline(always)]
    fn edge_count(&self) -> usize {
        self.edge_targets.len()
            + if ENDPOINTS {
                self.terminal.map_or(0, |t| t.surface_edge_count())
            } else {
                0
            }
    }

    #[inline(always)]
    fn coordinate(&self, node: u32) -> [f64; 2] {
        if !ENDPOINTS || (node as usize) < self.node_lats.len() {
            [self.node_lons[node as usize], self.node_lats[node as usize]]
        } else {
            self.terminal
                .expect("private surface vertex requires its graph")
                .surface_coordinate(node)
        }
    }

    #[inline(always)]
    fn target(&self, edge: usize) -> u32 {
        if !ENDPOINTS || edge < self.edge_targets.len() {
            self.edge_targets[edge]
        } else {
            self.terminal
                .expect("private surface edge requires its graph")
                .surface_edge_target(edge - self.edge_targets.len())
        }
    }

    #[inline(always)]
    fn distance(&self, edge: usize) -> f64 {
        if !ENDPOINTS || edge < self.edge_distances_m.len() {
            self.edge_distances_m[edge]
        } else {
            self.terminal
                .expect("private surface edge requires its graph")
                .surface_edge_distance(edge - self.edge_targets.len())
        }
    }
}

#[cfg(feature = "standalone")]
#[derive(Clone, Copy)]
struct AnalysisLabel {
    node: u32,
    duration_minutes: f64,
    walk_distance_m: f64,
    maximum_walk_m: f64,
    seed_index: u32,
    active: bool,
}

#[path = "surface_records.rs"]
mod surface_records;
use surface_records::SurfaceRecords;

#[derive(Clone, Copy)]
struct SurfaceLabel {
    node: u32,
    /// Node this label was walked from, or none at a seed.
    from_node: u32,
    seed_index: u32,
    /// Next label on the node's frontier, or that this one has left it.
    frontier_next: u32,
    duration_minutes: f64,
    walk_distance_m: f64,
}

impl SurfaceLabel {
    const RETIRED: u32 = u32::MAX - 1;

    fn active(&self) -> bool {
        self.frontier_next != Self::RETIRED
    }
}

#[derive(Clone, Copy)]
struct LabelQueueEntry {
    label_index: usize,
    duration_minutes: f64,
    walk_distance_m: f64,
    node: u32,
    seed_index: u32,
}

impl PartialEq for LabelQueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.label_index == other.label_index
    }
}

impl Eq for LabelQueueEntry {}

impl PartialOrd for LabelQueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LabelQueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .duration_minutes
            .total_cmp(&self.duration_minutes)
            .then_with(|| other.walk_distance_m.total_cmp(&self.walk_distance_m))
            .then_with(|| other.node.cmp(&self.node))
            .then_with(|| other.seed_index.cmp(&self.seed_index))
            .then_with(|| other.label_index.cmp(&self.label_index))
    }
}

#[path = "surface_reached.rs"]
mod surface_reached;
use surface_reached::{Reached, ReachedNodes};

#[path = "surface_queue.rs"]
mod surface_queue;
use surface_queue::SurfaceQueue;

#[derive(Default)]
struct SearchDiagnostics {
    snapped_seeds: u32,
    settled_labels: u32,
    relaxed_edges: u32,
    retained_labels: u32,
}

fn validate_coordinate_pairs(coordinates: &[f64], count: usize, label: &str) -> napi::Result<()> {
    if coordinates.len() != count.saturating_mul(2)
        || coordinates.iter().any(|value| !value.is_finite())
    {
        return Err(Error::from_reason(format!(
            "Rust {label} coordinate arrays are inconsistent."
        )));
    }
    Ok(())
}

fn validate_common_limits(
    maximum_walk_m: f64,
    walk_speed_kph: f64,
    maximum_duration_minutes: f64,
) -> napi::Result<()> {
    if !maximum_walk_m.is_finite()
        || maximum_walk_m < 0.0
        || !walk_speed_kph.is_finite()
        || walk_speed_kph <= 0.0
        || !maximum_duration_minutes.is_finite()
        || maximum_duration_minutes <= 0.0
    {
        return Err(Error::from_reason(
            "Rust street-analysis limits must be finite and nonnegative.",
        ));
    }
    Ok(())
}

/// Limits shared by every label of one surface search.
#[derive(Clone, Copy)]
struct SurfaceLimits {
    maximum_walk_m: f64,
    maximum_duration_minutes: f64,
    minutes_per_meter: f64,
    independent_terminal_walk: bool,
}

/// Add a label unless one at its node already covers it, and retire those it
/// covers. `label.frontier_next` is assigned here.
fn push_surface_label(
    nodes: &mut ReachedNodes,
    labels: &mut SurfaceRecords<SurfaceLabel>,
    queue: &mut SurfaceQueue,
    seed_arrivals_minutes: &[f64],
    limits: SurfaceLimits,
    label: SurfaceLabel,
) -> bool {
    let SurfaceLimits {
        maximum_walk_m,
        maximum_duration_minutes,
        minutes_per_meter,
        independent_terminal_walk,
    } = limits;
    let SurfaceLabel {
        node,
        duration_minutes,
        walk_distance_m,
        seed_index,
        ..
    } = label;
    if walk_distance_m > maximum_walk_m + DISTANCE_EPSILON_M
        || duration_minutes > maximum_duration_minutes + DURATION_EPSILON_MINUTES
    {
        return false;
    }
    let state = nodes.get(node);
    if state.covers(walk_distance_m) {
        return false;
    }
    let seed_arrival_minutes = seed_arrivals_minutes[seed_index as usize];
    // With an independent terminal-walk budget, a label's map value is
    // the transit arrival time, not transit arrival plus walk time.
    // Earlier transit arrival and no farther walking distance therefore
    // dominate exactly; comparing total elapsed time retains labels
    // that can never improve a downstream surface cell.
    //
    // With dependent walking, a label can still walk the lesser of its walk
    // budget and its remaining time at walking pace, and every continuation
    // adds the same time and distance to every label at a node. A label no
    // later than another therefore covers it when its walk budget reaches as
    // far as the other's remaining time, even if it has walked farther: beyond
    // that point the later label has run out of time too.
    let covers = |arrival: [f64; 3], other: [f64; 3]| {
        let ([seed, duration, walk], [other_seed, other_duration, other_walk]) = (arrival, other);
        if independent_terminal_walk {
            seed <= other_seed + DURATION_EPSILON_MINUTES && walk <= other_walk + DISTANCE_EPSILON_M
        } else {
            duration <= other_duration + DURATION_EPSILON_MINUTES
                && (walk <= other_walk + DISTANCE_EPSILON_M
                    || maximum_walk_m - walk
                        >= (maximum_duration_minutes - other_duration) / minutes_per_meter
                            + DISTANCE_EPSILON_M)
        }
    };
    let arrival = |label: &SurfaceLabel| {
        [
            if independent_terminal_walk {
                seed_arrivals_minutes[label.seed_index as usize]
            } else {
                0.0
            },
            label.duration_minutes,
            label.walk_distance_m,
        ]
    };
    let candidate = arrival(&label);
    let mut retires = false;
    let mut next = state.frontier;
    while next != u32::MAX {
        let label = &labels[next as usize];
        let existing = arrival(label);
        if covers(existing, candidate) {
            return false;
        }
        retires |= covers(candidate, existing);
        next = label.frontier_next;
    }
    let state = nodes.get_mut(node);
    if retires {
        let mut previous: Option<u32> = None;
        let mut index = state.frontier;
        while index != u32::MAX {
            let label = &mut labels[index as usize];
            let next = label.frontier_next;
            if covers(candidate, arrival(label)) {
                // Queue entries still refer to this label, but future dominance
                // checks need only the live frontier, not every retired label.
                label.frontier_next = SurfaceLabel::RETIRED;
                state.retire(index);
                if let Some(previous) = previous {
                    labels[previous as usize].frontier_next = next;
                } else {
                    state.frontier = next;
                }
            } else {
                previous = Some(index);
            }
            index = next;
        }
    }
    let label_index = labels.len();
    labels.push(SurfaceLabel {
        frontier_next: state.frontier,
        ..label
    });
    state.frontier = label_index as u32;
    queue.push(LabelQueueEntry {
        label_index,
        duration_minutes: if independent_terminal_walk {
            seed_arrival_minutes
        } else {
            duration_minutes
        },
        walk_distance_m,
        node,
        seed_index,
    });
    true
}

fn raster_cell(
    bounds: &[f64],
    width: usize,
    height: usize,
    longitude: f64,
    latitude: f64,
) -> Option<usize> {
    let [west, south, east, north] = bounds else {
        return None;
    };
    if longitude < *west || longitude > *east || latitude < *south || latitude > *north {
        return None;
    }
    let x = (((longitude - west) / (east - west) * width as f64).floor() as usize).min(width - 1);
    let y =
        (((north - latitude) / (north - south) * height as f64).floor() as usize).min(height - 1);
    Some(y * width + x)
}

#[derive(Clone, Copy)]
struct RasterSurfaceEdge {
    from_longitude: f64,
    from_latitude: f64,
    to_longitude: f64,
    to_latitude: f64,
    from_duration_minutes: f64,
    edge_duration_minutes: f64,
    maximum_duration_minutes: f64,
    constant_duration_minutes: Option<f64>,
}

#[cfg(test)]
fn rasterize_surface_edge(
    values: &mut [f64],
    bounds: &[f64],
    width: usize,
    height: usize,
    edge: RasterSurfaceEdge,
) {
    rasterize_surface_edge_scratch(values, bounds, width, height, edge, &mut Vec::new());
}

fn rasterize_surface_edge_scratch(
    values: &mut [f64],
    bounds: &[f64],
    width: usize,
    height: usize,
    edge: RasterSurfaceEdge,
    fractions: &mut Vec<f64>,
) {
    let RasterSurfaceEdge {
        from_longitude,
        from_latitude,
        to_longitude,
        to_latitude,
        from_duration_minutes,
        edge_duration_minutes,
        maximum_duration_minutes,
        constant_duration_minutes,
    } = edge;
    let [west, south, east, north] = bounds else {
        return;
    };
    // Nothing beside the grid can fall in a cell. The margin exceeds any
    // rounding of the positions interpolated below.
    if from_longitude.max(to_longitude) < west - 1e-9
        || from_longitude.min(to_longitude) > east + 1e-9
        || from_latitude.max(to_latitude) < south - 1e-9
        || from_latitude.min(to_latitude) > north + 1e-9
    {
        return;
    }
    let from_x = (from_longitude - west) / (east - west) * width as f64;
    let from_y = (north - from_latitude) / (north - south) * height as f64;
    let to_x = (to_longitude - west) / (east - west) * width as f64;
    let to_y = (north - to_latitude) / (north - south) * height as f64;
    // Fixed-distance samples can miss a brief grid-corner crossing and create
    // false no-data holes. Split at every crossed grid line instead.
    let duration_at = |fraction: f64| {
        constant_duration_minutes
            .unwrap_or(from_duration_minutes + edge_duration_minutes * fraction)
    };
    // Most street edges fit wholly inside one raster cell. Their linear
    // travel-time function reaches its minimum at an endpoint; no grid-line
    // splitting or scratch sorting is needed. Boundary crossings retain the
    // exact path below, including tiny corner intersections.
    if from_x.floor() == to_x.floor()
        && from_y.floor() == to_y.floor()
        && from_x >= 0.0
        && from_x < width as f64
        && from_y >= 0.0
        && from_y < height as f64
        && [from_x, from_y, to_x, to_y]
            .iter()
            .all(|v| (v - v.round()).abs() > 1e-9)
    {
        let duration = duration_at(0.0).min(duration_at(1.0));
        if duration <= maximum_duration_minutes + DURATION_EPSILON_MINUTES {
            let cell = from_y.floor() as usize * width + from_x.floor() as usize;
            values[cell] = values[cell].min(duration);
        }
        return;
    }
    fractions.clear();
    fractions.extend([0.0, 1.0]);
    for (from, to, size) in [(from_x, to_x, width), (from_y, to_y, height)] {
        if from == to {
            continue;
        }
        let first = from.min(to).ceil().max(0.0) as usize;
        let last = from.max(to).floor().min(size as f64) as usize;
        for boundary in first..=last {
            let fraction = (boundary as f64 - from) / (to - from);
            if fraction > 0.0 && fraction < 1.0 {
                fractions.push(fraction);
            }
        }
    }
    fractions.sort_unstable_by(f64::total_cmp);
    fractions.dedup();
    let mut record = |position: f64, duration_minutes: f64| {
        if duration_minutes > maximum_duration_minutes + DURATION_EPSILON_MINUTES {
            return;
        }
        let longitude = from_longitude + (to_longitude - from_longitude) * position;
        let latitude = from_latitude + (to_latitude - from_latitude) * position;
        if let Some(cell) = raster_cell(bounds, width, height, longitude, latitude) {
            values[cell] = values[cell].min(duration_minutes);
        }
    };
    for &fraction in fractions.iter() {
        record(fraction, duration_at(fraction));
    }
    for interval in fractions.windows(2) {
        // Midpoint identifies the cell; entry time gives its earliest arrival.
        record(
            (interval[0] + interval[1]) / 2.0,
            duration_at(interval[0]).min(duration_at(interval[1])),
        );
    }
}

#[cfg(test)]
mod raster_coverage_tests {
    use super::*;

    fn raster(from: [f64; 2], to: [f64; 2], cutoff: f64, constant: Option<f64>) -> Vec<f64> {
        let mut values = vec![f64::INFINITY; 9];
        rasterize_surface_edge(
            &mut values,
            &[0.0, 0.0, 3.0, 3.0],
            3,
            3,
            RasterSurfaceEdge {
                from_longitude: from[0],
                from_latitude: 3.0 - from[1],
                to_longitude: to[0],
                to_latitude: 3.0 - to[1],
                from_duration_minutes: 10.0,
                edge_duration_minutes: 10.0,
                maximum_duration_minutes: cutoff,
                constant_duration_minutes: constant,
            },
        );
        values
    }

    #[test]
    fn one_cell_edges_keep_minimum_time_and_cutoff() {
        let values = raster([0.1, 0.2], [0.8, 0.9], 15.0, None);
        assert_eq!(values[0], 10.0);
        assert!(values[1..].iter().all(|v| !v.is_finite()));
        assert_eq!(raster([0.8, 0.9], [0.1, 0.2], 15.0, Some(7.0))[0], 7.0);
        assert!(
            raster([0.1, 0.2], [0.8, 0.9], 9.0, None)
                .iter()
                .all(|v| !v.is_finite())
        );
    }

    #[test]
    fn brief_corner_crossing_is_not_a_hole() {
        let values = raster([0.1, 0.1], [2.9, 2.8], 30.0, None);
        assert!(values[1].is_finite());
        assert!((values[1] - (10.0 + 10.0 * 0.9 / 2.8)).abs() < 1e-9);
        assert_eq!(values[2], f64::INFINITY);
        let reverse = raster([2.9, 2.8], [0.1, 0.1], 30.0, None);
        assert_eq!(
            values.iter().map(|v| v.is_finite()).collect::<Vec<_>>(),
            reverse.iter().map(|v| v.is_finite()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn clipping_cutoff_and_constant_times_are_preserved() {
        let horizontal = raster([-2.0, 0.5], [5.0, 0.5], 30.0, Some(7.0));
        assert_eq!(&horizontal[..3], &[7.0, 7.0, 7.0]);
        assert!(horizontal[3..].iter().all(|v| !v.is_finite()));
        let vertical = raster([0.5, 0.1], [0.5, 2.9], 14.0, None);
        assert!(vertical[0].is_finite() && vertical[3].is_finite());
        assert!(!vertical[6].is_finite());
        assert!(
            raster([0.1, 0.1], [2.9, 2.8], 6.0, Some(7.0))
                .iter()
                .all(|v| !v.is_finite())
        );
        assert!(
            raster([-2.0, 0.1], [-1.0, 2.8], 30.0, None)
                .iter()
                .all(|v| !v.is_finite())
        );
    }
}

#[path = "street_surface.rs"]
mod surface;
pub(crate) use surface::SurfaceReuseCache;
use surface::{Profiles, Segment};

pub(super) use surface::compute as street_surface;

pub(super) struct SurfaceRequest {
    pub input: StreetSurfaceInput,
    /// Standalone maps consume only the expanded grid, with no viewport statistics.
    pub map_only: bool,
}

#[cfg(feature = "standalone")]
#[derive(Clone, Copy)]
struct ConnectorTarget {
    target_index: usize,
    snap_distance_m: f64,
}

#[cfg(feature = "standalone")]
struct PreparedConnectorTargets {
    entries_by_node: HashMap<u32, Vec<ConnectorTarget>>,
    snaps_by_target: Vec<Vec<Snap>>,
    coordinates: Vec<(f64, f64)>,
    snapped_targets: u32,
}

#[cfg(feature = "standalone")]
fn prepare_connector_targets(
    snapshot: &Snapshot,
    reciprocal_edge_flags: &[u8],
    coordinates: &[f64],
) -> napi::Result<PreparedConnectorTargets> {
    let target_count = coordinates.len() / 2;
    let mut entries_by_node = HashMap::<u32, Vec<ConnectorTarget>>::new();
    let mut snaps_by_target = Vec::with_capacity(target_count);
    let mut normalized_coordinates = Vec::with_capacity(target_count);
    let mut snapped_targets = 0_u32;
    for target_index in 0..target_count {
        let longitude = coordinates[target_index * 2];
        let latitude = coordinates[target_index * 2 + 1];
        let snaps = snaps_for_coordinate(snapshot, reciprocal_edge_flags, longitude, latitude)?;
        if !snaps.is_empty() {
            snapped_targets = snapped_targets.saturating_add(1);
        }
        for snap in &snaps {
            entries_by_node
                .entry(snap.node)
                .or_default()
                .push(ConnectorTarget {
                    target_index,
                    snap_distance_m: snap.distance_m,
                });
        }
        snaps_by_target.push(snaps);
        normalized_coordinates.push((longitude, latitude));
    }
    Ok(PreparedConnectorTargets {
        entries_by_node,
        snaps_by_target,
        coordinates: normalized_coordinates,
        snapped_targets,
    })
}

#[cfg(feature = "standalone")]
struct ConnectorSeed {
    longitude: f64,
    latitude: f64,
    duration_minutes: f64,
    maximum_walk_m: f64,
    seed_index: u32,
    snaps: Vec<Snap>,
}

#[cfg(feature = "standalone")]
struct ConnectorSearchResult {
    durations_minutes: Vec<f64>,
    walk_distances_m: Vec<f64>,
    seed_indices: Vec<i32>,
    diagnostics: SearchDiagnostics,
}

#[cfg(feature = "standalone")]
fn push_connector_label(
    frontier: &mut HashMap<u32, Vec<usize>>,
    labels: &mut Vec<AnalysisLabel>,
    queue: &mut BinaryHeap<LabelQueueEntry>,
    candidate: AnalysisLabel,
    maximum_duration_minutes: f64,
) -> bool {
    if candidate.walk_distance_m > candidate.maximum_walk_m + DISTANCE_EPSILON_M
        || candidate.duration_minutes > maximum_duration_minutes + DURATION_EPSILON_MINUTES
    {
        return false;
    }
    let remaining_walk_m = candidate.maximum_walk_m - candidate.walk_distance_m;
    let node_labels = frontier.entry(candidate.node).or_default();
    if node_labels.iter().any(|index| {
        let label = labels[*index];
        label.active
            && label.duration_minutes <= candidate.duration_minutes + DURATION_EPSILON_MINUTES
            && label.maximum_walk_m - label.walk_distance_m >= remaining_walk_m - DISTANCE_EPSILON_M
    }) {
        return false;
    }
    for &index in node_labels.iter() {
        let label = &mut labels[index];
        if label.active
            && candidate.duration_minutes <= label.duration_minutes + DURATION_EPSILON_MINUTES
            && remaining_walk_m >= label.maximum_walk_m - label.walk_distance_m - DISTANCE_EPSILON_M
        {
            label.active = false;
        }
    }
    let label_index = labels.len();
    labels.push(candidate);
    node_labels.push(label_index);
    queue.push(LabelQueueEntry {
        label_index,
        duration_minutes: candidate.duration_minutes,
        walk_distance_m: candidate.walk_distance_m,
        node: candidate.node,
        seed_index: candidate.seed_index,
    });
    true
}

#[cfg(feature = "standalone")]
fn better_connector_arrival(
    duration_minutes: f64,
    walk_distance_m: f64,
    seed_index: u32,
    previous_duration_minutes: f64,
    previous_walk_distance_m: f64,
    previous_seed_index: i32,
) -> bool {
    if duration_minutes < previous_duration_minutes - DURATION_EPSILON_MINUTES {
        return true;
    }
    if (duration_minutes - previous_duration_minutes).abs() > DURATION_EPSILON_MINUTES {
        return false;
    }
    if walk_distance_m < previous_walk_distance_m - DISTANCE_EPSILON_M {
        return true;
    }
    (walk_distance_m - previous_walk_distance_m).abs() <= DISTANCE_EPSILON_M
        && (previous_seed_index < 0 || seed_index < previous_seed_index as u32)
}

#[cfg(feature = "standalone")]
fn update_connector_target(
    result: &mut ConnectorSearchResult,
    target_index: usize,
    duration_minutes: f64,
    walk_distance_m: f64,
    seed_index: u32,
    maximum_duration_minutes: f64,
) {
    if duration_minutes > maximum_duration_minutes + DURATION_EPSILON_MINUTES
        || !better_connector_arrival(
            duration_minutes,
            walk_distance_m,
            seed_index,
            result.durations_minutes[target_index],
            result.walk_distances_m[target_index],
            result.seed_indices[target_index],
        )
    {
        return;
    }
    result.durations_minutes[target_index] = duration_minutes;
    result.walk_distances_m[target_index] = walk_distance_m;
    result.seed_indices[target_index] = seed_index as i32;
}

#[cfg(feature = "standalone")]
fn run_connector_search(
    graph: &StreetGraph<'_>,
    seeds: &[ConnectorSeed],
    targets: &PreparedConnectorTargets,
    minutes_per_meter: f64,
    maximum_duration_minutes: f64,
) -> ConnectorSearchResult {
    let target_count = targets.coordinates.len();
    let mut result = ConnectorSearchResult {
        durations_minutes: vec![f64::INFINITY; target_count],
        walk_distances_m: vec![f64::INFINITY; target_count],
        seed_indices: vec![-1; target_count],
        diagnostics: SearchDiagnostics::default(),
    };
    let mut labels = Vec::<AnalysisLabel>::new();
    let mut frontier = HashMap::<u32, Vec<usize>>::new();
    let mut queue = BinaryHeap::<LabelQueueEntry>::new();

    for seed in seeds {
        for (target_index, &(longitude, latitude)) in targets.coordinates.iter().enumerate() {
            if seed.longitude == longitude && seed.latitude == latitude {
                update_connector_target(
                    &mut result,
                    target_index,
                    seed.duration_minutes,
                    0.0,
                    seed.seed_index,
                    maximum_duration_minutes,
                );
            }
        }
        for snap in &seed.snaps {
            let candidate = AnalysisLabel {
                node: snap.node,
                duration_minutes: seed.duration_minutes + snap.distance_m * minutes_per_meter,
                walk_distance_m: snap.distance_m,
                maximum_walk_m: seed.maximum_walk_m,
                seed_index: seed.seed_index,
                active: true,
            };
            if push_connector_label(
                &mut frontier,
                &mut labels,
                &mut queue,
                candidate,
                maximum_duration_minutes,
            ) {
                result.diagnostics.snapped_seeds =
                    result.diagnostics.snapped_seeds.saturating_add(1);
                result.diagnostics.retained_labels =
                    result.diagnostics.retained_labels.saturating_add(1);
            }
        }
    }

    while let Some(entry) = queue.pop() {
        if !labels[entry.label_index].active {
            continue;
        }
        let current = labels[entry.label_index];
        result.diagnostics.settled_labels = result.diagnostics.settled_labels.saturating_add(1);
        if let Some(target_entries) = targets.entries_by_node.get(&current.node) {
            for target in target_entries {
                let walk_distance_m = current.walk_distance_m + target.snap_distance_m;
                if walk_distance_m > current.maximum_walk_m + DISTANCE_EPSILON_M {
                    continue;
                }
                update_connector_target(
                    &mut result,
                    target.target_index,
                    current.duration_minutes + target.snap_distance_m * minutes_per_meter,
                    walk_distance_m,
                    current.seed_index,
                    maximum_duration_minutes,
                );
            }
        }
        let node = current.node as usize;
        for edge in graph.edge_offsets[node] as usize..graph.edge_offsets[node + 1] as usize {
            result.diagnostics.relaxed_edges = result.diagnostics.relaxed_edges.saturating_add(1);
            let distance_m = graph.edge_distances_m[edge];
            let candidate = AnalysisLabel {
                node: graph.edge_targets[edge],
                duration_minutes: current.duration_minutes + distance_m * minutes_per_meter,
                walk_distance_m: current.walk_distance_m + distance_m,
                maximum_walk_m: current.maximum_walk_m,
                seed_index: current.seed_index,
                active: true,
            };
            if push_connector_label(
                &mut frontier,
                &mut labels,
                &mut queue,
                candidate,
                maximum_duration_minutes,
            ) {
                result.diagnostics.retained_labels =
                    result.diagnostics.retained_labels.saturating_add(1);
            }
        }
    }
    result
}

#[cfg(feature = "standalone")]
pub(super) fn validate_timed_connector_input(
    input: &TimedConnectorInput,
) -> napi::Result<(usize, usize)> {
    let seed_count = input.seed_durations_minutes.len();
    let target_count = input.target_coordinates.len() / 2;
    validate_coordinate_pairs(&input.seed_coordinates, seed_count, "connector seed")?;
    validate_coordinate_pairs(&input.target_coordinates, target_count, "connector target")?;
    if input.seed_maximum_walk_m.len() != seed_count
        || input.seed_indices.len() != seed_count
        || input.seed_durations_minutes.iter().any(|duration| {
            !duration.is_finite() || *duration < 0.0 || *duration > input.maximum_duration_minutes
        })
        || input
            .seed_maximum_walk_m
            .iter()
            .any(|distance| !distance.is_finite() || *distance < 0.0)
    {
        return Err(Error::from_reason(
            "Rust timed-connector seed arrays are inconsistent.",
        ));
    }
    if target_count > 256 && input.include_target_matrix {
        return Err(Error::from_reason(
            "Directed street connector matrices are limited to 256 targets.",
        ));
    }
    validate_common_limits(
        input.default_maximum_walk_m,
        input.walk_speed_kph,
        input.maximum_duration_minutes,
    )?;
    Ok((seed_count, target_count))
}

#[cfg(feature = "standalone")]
pub(super) fn timed_connectors(
    snapshot: &Snapshot,
    reciprocal_edge_flags: &[u8],
    input: TimedConnectorInput,
) -> napi::Result<TimedConnectorResult> {
    let started = Instant::now();
    let (seed_count, target_count) = validate_timed_connector_input(&input)?;

    let graph = StreetGraph::<false>::open(snapshot)?;
    let targets =
        prepare_connector_targets(snapshot, reciprocal_edge_flags, &input.target_coordinates)?;
    let mut seeds = Vec::with_capacity(seed_count);
    for seed in 0..seed_count {
        let longitude = input.seed_coordinates[seed * 2];
        let latitude = input.seed_coordinates[seed * 2 + 1];
        let snaps = snaps_for_coordinate(snapshot, reciprocal_edge_flags, longitude, latitude)?;
        seeds.push(ConnectorSeed {
            longitude,
            latitude,
            duration_minutes: input.seed_durations_minutes[seed],
            maximum_walk_m: input.seed_maximum_walk_m[seed],
            seed_index: input.seed_indices[seed],
            snaps,
        });
    }
    let minutes_per_meter = 60.0 / (input.walk_speed_kph * 1000.0);
    let aggregate = run_connector_search(
        &graph,
        &seeds,
        &targets,
        minutes_per_meter,
        input.maximum_duration_minutes,
    );
    let reached_targets = aggregate
        .durations_minutes
        .iter()
        .filter(|duration| duration.is_finite())
        .count() as u32;

    let matrix_results = if input.include_target_matrix {
        (0..target_count)
            .into_par_iter()
            .map(|source| {
                let (longitude, latitude) = targets.coordinates[source];
                let source_seed = ConnectorSeed {
                    longitude,
                    latitude,
                    duration_minutes: 0.0,
                    maximum_walk_m: input.default_maximum_walk_m,
                    seed_index: source as u32,
                    snaps: targets.snaps_by_target[source].clone(),
                };
                run_connector_search(
                    &graph,
                    std::slice::from_ref(&source_seed),
                    &targets,
                    minutes_per_meter,
                    input.maximum_duration_minutes,
                )
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let mut matrix_durations_minutes = Vec::new();
    let mut matrix_walk_distances_m = Vec::new();
    let mut matrix_ready_pairs = 0_u32;
    let mut totals = SearchDiagnostics {
        snapped_seeds: aggregate.diagnostics.snapped_seeds,
        settled_labels: aggregate.diagnostics.settled_labels,
        relaxed_edges: aggregate.diagnostics.relaxed_edges,
        retained_labels: aggregate.diagnostics.retained_labels,
    };
    for (source, mut search) in matrix_results.into_iter().enumerate() {
        search.durations_minutes[source] = 0.0;
        search.walk_distances_m[source] = 0.0;
        search.seed_indices[source] = source as i32;
        matrix_ready_pairs = matrix_ready_pairs.saturating_add(
            search
                .durations_minutes
                .iter()
                .filter(|duration| duration.is_finite())
                .count() as u32,
        );
        matrix_durations_minutes.extend(search.durations_minutes);
        matrix_walk_distances_m.extend(search.walk_distances_m);
        totals.snapped_seeds = totals
            .snapped_seeds
            .saturating_add(search.diagnostics.snapped_seeds);
        totals.settled_labels = totals
            .settled_labels
            .saturating_add(search.diagnostics.settled_labels);
        totals.relaxed_edges = totals
            .relaxed_edges
            .saturating_add(search.diagnostics.relaxed_edges);
        totals.retained_labels = totals
            .retained_labels
            .saturating_add(search.diagnostics.retained_labels);
    }

    Ok(TimedConnectorResult {
        durations_minutes: aggregate.durations_minutes,
        walk_distances_m: aggregate.walk_distances_m,
        seed_indices: aggregate.seed_indices,
        matrix_durations_minutes,
        matrix_walk_distances_m,
        matrix_ready_pairs,
        searches: 1_u32.saturating_add(if input.include_target_matrix {
            target_count as u32
        } else {
            0
        }),
        snapped_seeds: totals.snapped_seeds,
        snapped_targets: targets.snapped_targets,
        reached_targets,
        settled_labels: totals.settled_labels,
        relaxed_edges: totals.relaxed_edges,
        retained_labels: totals.retained_labels,
        aggregate_cch_accelerated: false,
        aggregate_cch_query_ns: 0.0,
        matrix_cch_accelerated: false,
        matrix_cch_query_ns: 0.0,
        query_ns: started.elapsed().as_nanos() as f64,
    })
}

#[cfg(test)]
mod surface_label_tests {
    use super::*;

    #[test]
    fn earlier_labels_cover_later_ones_that_run_out_of_time_first() {
        // 1,000 m of walking and 60 minutes at 0.0125 minutes per metre.
        let mut nodes = ReachedNodes::new(1);
        let limits = SurfaceLimits {
            maximum_walk_m: 1_000.0,
            maximum_duration_minutes: 60.0,
            minutes_per_meter: 0.0125,
            independent_terminal_walk: false,
        };
        let mut labels = SurfaceRecords::new();
        let mut queue = SurfaceQueue::new();
        let mut push = |labels: &mut SurfaceRecords<SurfaceLabel>, duration: f64, walk: f64| {
            push_surface_label(
                &mut nodes,
                labels,
                &mut queue,
                &[0.0],
                limits,
                SurfaceLabel {
                    node: 0,
                    from_node: u32::MAX,
                    seed_index: 0,
                    frontier_next: u32::MAX,
                    duration_minutes: duration,
                    walk_distance_m: walk,
                },
            )
        };
        assert!(push(&mut labels, 50.0, 900.0));
        // 400 m of time remain, but the earlier label can walk only 100 m.
        assert!(push(&mut labels, 55.0, 100.0));
        // This label can walk 500 m: it retires the first label as before, and
        // the second, whose 400 m of remaining time it outwalks.
        assert!(push(&mut labels, 50.0, 500.0));
        // 320 m of time remain and are covered; 640 m are not.
        assert!(!push(&mut labels, 56.0, 50.0));
        assert!(push(&mut labels, 52.0, 50.0));
        let active: Vec<_> = labels
            .iter()
            .filter(|label| label.active())
            .map(|label| (label.duration_minutes, label.walk_distance_m))
            .collect();
        assert_eq!(active, [(50.0, 500.0), (52.0, 50.0)]);
    }
}
