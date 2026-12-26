use crate::radix_queue::{Priority, RadixQueue};
#[cfg(not(feature = "node"))]
use crate::standalone_types as napi;
use napi::bindgen_prelude::*;
#[cfg(feature = "node")]
use napi_derive::napi;
use std::cmp::Ordering;
#[cfg(all(test, not(feature = "node")))]
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::drive_attachment::{DriveGraph, RoadCandidate, RoadIndex, same_edge};

/// The speed at which a caller-supplied snap distance is crossed when the
/// caller does not price it. Coordinate queries price their walk explicitly.
const DRIVE_SNAP_SPEED_MPS: f64 = 20.0 / 3.6;
const EPSILON: f64 = 1e-9;
const NO_INDEX: i32 = -1;
const MAX_DRIVE_LABELS: usize = 8_000_000;
const RETAINED_DRIVE_LABEL_CAPACITY: usize = 262_144;
const DRIVE_TIME_UNITS_PER_SECOND: f64 = 100.0;
const DRIVE_DISTANCE_UNITS_PER_METER: f64 = 100.0;

#[cfg(all(test, not(feature = "node")))]
struct ReverseEdges {
    offsets: Vec<u32>,
    sources: Vec<u32>,
    edges: Vec<u32>,
}
#[cfg(all(test, not(feature = "node")))]
impl ReverseEdges {
    fn new(node_count: usize, edge_offsets: &[u32], edge_targets: &[u32]) -> Self {
        let mut offsets = vec![0_u32; node_count + 1];
        for &target in edge_targets {
            offsets[target as usize + 1] += 1;
        }
        for node in 0..node_count {
            offsets[node + 1] += offsets[node];
        }
        let mut next = offsets.clone();
        let mut sources = vec![0_u32; edge_targets.len()];
        let mut edges = vec![0_u32; edge_targets.len()];
        for node in 0..node_count {
            for edge in edge_offsets[node] as usize..edge_offsets[node + 1] as usize {
                let slot = &mut next[edge_targets[edge] as usize];
                sources[*slot as usize] = node as u32;
                edges[*slot as usize] = edge as u32;
                *slot += 1;
            }
        }
        Self {
            offsets,
            sources,
            edges,
        }
    }
}

#[derive(Clone, Copy)]
struct MinEntry {
    key: f64,
    item: u32,
}

impl PartialEq for MinEntry {
    fn eq(&self, other: &Self) -> bool {
        self.item == other.item && self.key.to_bits() == other.key.to_bits()
    }
}

impl Eq for MinEntry {}

impl PartialOrd for MinEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .key
            .total_cmp(&self.key)
            .then_with(|| other.item.cmp(&self.item))
    }
}

#[inline(always)]
fn drive_value_better(
    candidate_time: f64,
    candidate_distance: f64,
    current_time: f64,
    current_distance: f64,
) -> bool {
    candidate_time < current_time - EPSILON
        || ((candidate_time - current_time).abs() <= EPSILON
            && candidate_distance < current_distance - EPSILON)
}

fn drive_weight(value: f64, units_per_value: f64, label: &str) -> napi::Result<u32> {
    let scaled = (value * units_per_value).round();
    if !scaled.is_finite() || scaled < 0.0 || scaled >= f64::from(cch::INF_WEIGHT) {
        return Err(Error::from_reason(format!(
            "{label} exceeds the exact fixed-point CCH domain.",
        )));
    }
    Ok(scaled as u32)
}

/// Distance and time units of reaching a candidate node from its endpoint.
fn snap_units(meters: f64, seconds: Option<f64>, label: &str) -> napi::Result<(f64, f64)> {
    Ok((
        f64::from(drive_weight(meters, DRIVE_DISTANCE_UNITS_PER_METER, label)?),
        f64::from(drive_weight(
            seconds.unwrap_or(meters / DRIVE_SNAP_SPEED_MPS),
            DRIVE_TIME_UNITS_PER_SECOND,
            label,
        )?),
    ))
}

fn valid_snap_seconds(seconds: Option<&Vec<f64>>, candidates: usize) -> bool {
    seconds.is_none_or(|seconds| {
        seconds.len() == candidates && seconds.iter().all(|s| s.is_finite() && *s >= 0.0)
    })
}

fn temporary_drive_cch_path(path: &Path) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        nonce,
    ))
}

struct PersistedDriveCch {
    // Drop the reusable query before its boxed view, and the view before the
    // immutable mmap owners it borrows.
    path_query: Option<cch::PathQuery<'static>>,
    path_view: Option<Box<cch::CchView<'static>>>,
    structure: cch::CchBundle,
    time_metric: cch::MetricBundle,
    distance_metric: cch::MetricBundle,
    structure_path: PathBuf,
    customization_structure: Option<cch::Cch>,
    traffic_metric: Option<cch::Metric>,
    traffic_active: bool,
    source: String,
    /// The roads `structure` was built from, which name its paths' nodes.
    roads: Option<std::sync::Arc<dyn cch::Streets>>,
}

/// A mapped drive graph's edges. Owned ones would be held twice, so their
/// paths use the structure's own table of names.
#[cfg(not(feature = "node"))]
struct MappedRoads {
    offsets: U32Column,
    targets: U32Column,
}

#[cfg(not(feature = "node"))]
impl cch::Streets for MappedRoads {
    #[inline]
    fn heads(&self, node: u32) -> &[u32] {
        let (from, to) = (self.offsets[node as usize], self.offsets[node as usize + 1]);
        &self.targets[from as usize..to as usize]
    }
}

impl PersistedDriveCch {
    fn prepare_path_query(&mut self) {
        if self.path_query.is_some() {
            return;
        }
        // SAFETY: the view contains slices into immutable mmap pages. The Box
        // gives the view a stable address, and field order guarantees that the
        // borrowing PathQuery is dropped before the view and mmap owners.
        let view = unsafe {
            std::mem::transmute::<cch::CchView<'_>, cch::CchView<'static>>(self.structure.view())
        };
        self.path_view = Some(Box::new(view));
        let view_pointer = self
            .path_view
            .as_deref()
            .expect("drive CCH path view was just installed")
            as *const cch::CchView<'static>;
        // SAFETY: view_pointer addresses the Box retained by this object.
        let static_view = unsafe { &*view_pointer };
        let mut names = self.structure.names();
        if let Some(roads) = &self.roads {
            names = names.along(roads.clone());
        }
        self.path_query = Some(cch::PathQuery::with_names(static_view, &names));
    }

    fn path(&mut self, objective: Objective<'_>, source: u32, target: u32) -> Option<Vec<u32>> {
        let (query, metric) = self.query_and_metric(objective);
        query.path(&metric, source, target)
    }

    fn distances(
        &mut self,
        objective: Objective<'_>,
        sources: &[u32],
        targets: &[u32],
    ) -> Vec<u32> {
        let (query, metric) = self.query_and_metric(objective);
        oriented_distances(&metric, sources, targets, |metric, from, to| {
            query.distance_matrix(metric, from, to)
        })
    }

    fn query_and_metric<'a>(
        &'a mut self,
        objective: Objective<'a>,
    ) -> (&'a mut cch::PathQuery<'static>, cch::MetricView<'a>) {
        self.prepare_path_query();
        let Self {
            path_query,
            time_metric,
            distance_metric,
            traffic_metric,
            traffic_active,
            ..
        } = self;
        let metric = chosen_metric(
            objective,
            *traffic_active,
            time_metric.view(),
            distance_metric.view(),
            traffic_metric.as_ref(),
        );
        let query = path_query
            .as_mut()
            .expect("drive CCH path query was prepared");
        (query, metric)
    }
}

/// A drive graph's edges, with the time each edge takes now.
#[derive(Clone, Copy)]
struct DriveEdges<'a> {
    offsets: &'a [u32],
    targets: &'a [u32],
    times: &'a [u32],
    distances: &'a [u32],
}

/// The (time, distance) of the edge a drive path takes from `source` to
/// `target`: the least time, then distance, or the least distance, then time.
fn cheapest_edge(
    edges: DriveEdges<'_>,
    source: u32,
    target: u32,
    minimize_distance: bool,
) -> Option<(u32, u32)> {
    let source = source as usize;
    let mut selected: Option<(u32, u32)> = None;
    for edge in edges.offsets[source] as usize..edges.offsets[source + 1] as usize {
        if edges.targets[edge] != target || edges.times[edge] == cch::INF_WEIGHT {
            continue;
        }
        let candidate = (edges.times[edge], edges.distances[edge]);
        let better = selected.is_none_or(|current| {
            if minimize_distance {
                candidate.1 < current.1 || (candidate.1 == current.1 && candidate.0 < current.0)
            } else {
                candidate.0 < current.0 || (candidate.0 == current.0 && candidate.1 < current.1)
            }
        });
        if better {
            selected = Some(candidate);
        }
    }
    selected
}

/// Both objectives must use the same open roads. The distance overlay
/// is needed only when an active traffic snapshot actually closes roads.
#[derive(Clone, Copy)]
enum Objective<'a> {
    Time,
    Distance(Option<&'a cch::Metric>),
}

fn chosen_metric<'a>(
    objective: Objective<'a>,
    traffic_active: bool,
    time: cch::MetricView<'a>,
    distance: cch::MetricView<'a>,
    traffic: Option<&'a cch::Metric>,
) -> cch::MetricView<'a> {
    match objective {
        Objective::Distance(Some(open)) if traffic_active => open.view(),
        Objective::Distance(_) => distance,
        Objective::Time if traffic_active => traffic
            .expect("active drive traffic metric was customized")
            .view(),
        Objective::Time => time,
    }
}

/// Row-major `sources × targets` least costs. The CCH sweep runs once per
/// source, so more sources than targets run from each target over the
/// reversed metric instead and transpose: an arrive-by Reach grid asks for
/// thousands of origins to one destination.
fn oriented_distances(
    metric: &cch::MetricView<'_>,
    sources: &[u32],
    targets: &[u32],
    mut matrix: impl FnMut(&cch::MetricView<'_>, &[u32], &[u32]) -> Vec<u32>,
) -> Vec<u32> {
    if sources.len() <= targets.len() {
        return matrix(metric, sources, targets);
    }
    let reversed = cch::MetricView {
        forward: metric.backward,
        backward: metric.forward,
    };
    let transposed = matrix(&reversed, targets, sources);
    let mut out = vec![cch::INF_WEIGHT; sources.len() * targets.len()];
    for (target, row) in transposed.chunks_exact(sources.len()).enumerate() {
        for (source, &cost) in row.iter().enumerate() {
            out[source * targets.len() + target] = cost;
        }
    }
    out
}

struct InMemoryDriveCch {
    path_query: cch::OwnedPathQuery,
    time_metric: cch::Metric,
    distance_metric: cch::Metric,
    traffic_metric: Option<cch::Metric>,
    traffic_active: bool,
}

impl InMemoryDriveCch {
    /// The path query with the metric a query minimizes, borrowed apart.
    fn query_and_metric<'a>(
        &'a mut self,
        objective: Objective<'a>,
    ) -> (&'a mut cch::OwnedPathQuery, cch::MetricView<'a>) {
        let metric = chosen_metric(
            objective,
            self.traffic_active,
            self.time_metric.view(),
            self.distance_metric.view(),
            self.traffic_metric.as_ref(),
        );
        (&mut self.path_query, metric)
    }
}

mod endpoints;
mod remaining;
use endpoints::Pair;
use remaining::Bounds;

type Frontier = RadixQueue<MinEntry>;

impl Priority for MinEntry {
    // Labels are enqueued in increasing index order.
    const FIFO: bool = true;

    fn priority(self) -> f64 {
        self.key
    }
}

enum DriveCch {
    InMemory(Box<InMemoryDriveCch>),
    Persisted(Box<PersistedDriveCch>),
}

impl DriveCch {
    fn path(&mut self, objective: Objective<'_>, source: u32, target: u32) -> Option<Vec<u32>> {
        match self {
            Self::InMemory(index) => {
                let (query, metric) = index.query_and_metric(objective);
                query.path(&metric, source, target)
            }
            Self::Persisted(index) => index.path(objective, source, target),
        }
    }

    /// Folded costs of the paths [`Self::path`] returns from `source` to each
    /// target, sharing the forward sweep and each shortcut's interior.
    fn fold_paths_from<C: Copy, E>(
        &mut self,
        objective: Objective<'_>,
        source: u32,
        targets: &[u32],
        fold: &mut cch::PathFold<C>,
        pair: impl FnMut(u32, u32) -> std::result::Result<C, E>,
    ) -> std::result::Result<Vec<Option<(C, usize)>>, E> {
        match self {
            Self::InMemory(index) => {
                let (query, metric) = index.query_and_metric(objective);
                query.fold_paths_from(&metric, source, targets, fold, pair)
            }
            Self::Persisted(index) => {
                let (query, metric) = index.query_and_metric(objective);
                query.fold_paths_from(&metric, source, targets, fold, pair)
            }
        }
    }

    fn structure(&self) -> cch::CchView<'_> {
        match self {
            Self::InMemory(i) => i.path_query.structure().view(),
            Self::Persisted(i) => i.structure.view(),
        }
    }

    fn metric<'a>(&'a self, objective: Objective<'a>) -> cch::MetricView<'a> {
        let (time, distance, traffic) = match self {
            Self::InMemory(i) => (
                i.time_metric.view(),
                i.distance_metric.view(),
                i.traffic_metric.as_ref(),
            ),
            Self::Persisted(i) => (
                i.time_metric.view(),
                i.distance_metric.view(),
                i.traffic_metric.as_ref(),
            ),
        };
        chosen_metric(objective, self.traffic_active(), time, distance, traffic)
    }

    fn distances(
        &mut self,
        objective: Objective<'_>,
        sources: &[u32],
        targets: &[u32],
    ) -> Vec<u32> {
        match self {
            Self::InMemory(index) => {
                let (query, metric) = index.query_and_metric(objective);
                oriented_distances(&metric, sources, targets, |metric, from, to| {
                    query.distance_matrix(metric, from, to)
                })
            }
            Self::Persisted(index) => index.distances(objective, sources, targets),
        }
    }

    /// The time customization has already loaded the graph for this snapshot.
    fn customize_open_distance(&self, weights: &[u32]) -> cch::Metric {
        let structure = match self {
            Self::InMemory(index) => index.path_query.structure(),
            Self::Persisted(index) => index
                .customization_structure
                .as_ref()
                .expect("active traffic requires the customization graph"),
        };
        structure.customize(weights)
    }

    fn traffic_active(&self) -> bool {
        match self {
            Self::InMemory(index) => index.traffic_active,
            Self::Persisted(index) => index.traffic_active,
        }
    }

    fn set_traffic_active(&mut self, active: bool) {
        match self {
            Self::InMemory(index) => index.traffic_active = active,
            Self::Persisted(index) => index.traffic_active = active,
        }
    }

    fn customize_traffic_time(&mut self, weights: &[u32]) -> napi::Result<()> {
        match self {
            Self::InMemory(index) => {
                let structure = index.path_query.structure();
                if structure.input_arc_to_cch_arc.len() != weights.len() {
                    return Err(Error::from_reason(
                        "Drive CCH traffic metric does not match the resident input graph.",
                    ));
                }
                if let Some(metric) = &mut index.traffic_metric {
                    structure.customizer().customize_into(weights, metric);
                } else {
                    index.traffic_metric = Some(structure.customize(weights));
                }
                index.traffic_active = true;
            }
            Self::Persisted(index) => {
                if index.customization_structure.is_none() {
                    index.customization_structure = Some(
                        cch::Cch::load_struct(&index.structure_path).map_err(|error| {
                            Error::from_reason(format!(
                                "Unable to load the Drive CCH customization structure: {error}",
                            ))
                        })?,
                    );
                }
                let structure = index
                    .customization_structure
                    .as_ref()
                    .expect("drive customization structure was just loaded");
                if structure.input_arc_to_cch_arc.len() != weights.len() {
                    return Err(Error::from_reason(
                        "Persisted Drive CCH traffic metric does not match the resident input graph.",
                    ));
                }
                if let Some(metric) = &mut index.traffic_metric {
                    structure.customizer().customize_into(weights, metric);
                } else {
                    index.traffic_metric = Some(structure.customize(weights));
                }
                index.traffic_active = true;
            }
        }
        Ok(())
    }

    fn source(&self) -> &str {
        match self {
            Self::InMemory(_) => "in_memory",
            Self::Persisted(index) => &index.source,
        }
    }
}

fn open_drive_cch(
    structure_path: &Path,
    time_metric_path: &Path,
    distance_metric_path: &Path,
    node_count: usize,
    source: &str,
) -> napi::Result<DriveCch> {
    let structure = cch::CchBundle::open(structure_path).map_err(|error| {
        Error::from_reason(format!("Unable to mmap Drive CCH structure: {error}"))
    })?;
    let time_metric = cch::MetricBundle::open(time_metric_path).map_err(|error| {
        Error::from_reason(format!("Unable to mmap Drive time metric: {error}"))
    })?;
    let distance_metric = cch::MetricBundle::open(distance_metric_path).map_err(|error| {
        Error::from_reason(format!("Unable to mmap Drive distance metric: {error}"))
    })?;
    let structure_view = structure.view();
    let cch_arc_count = structure_view.cch_arc_count() as usize;
    if structure_view.node_count() as usize != node_count
        || time_metric.view().forward.len() != cch_arc_count
        || time_metric.view().backward.len() != cch_arc_count
        || distance_metric.view().forward.len() != cch_arc_count
        || distance_metric.view().backward.len() != cch_arc_count
    {
        return Err(Error::from_reason(
            "Drive CCH artifacts do not match the resident drive graph.",
        ));
    }
    Ok(DriveCch::Persisted(Box::new(PersistedDriveCch {
        path_query: None,
        path_view: None,
        structure,
        time_metric,
        distance_metric,
        structure_path: structure_path.to_path_buf(),
        customization_structure: None,
        traffic_metric: None,
        traffic_active: false,
        source: source.to_owned(),
        roads: None,
    })))
}

#[allow(clippy::too_many_arguments)]
fn initialize_drive_cch(
    node_count: usize,
    node_lats: &[f64],
    node_lons: &[f64],
    edge_offsets: &[u32],
    edge_targets: &[u32],
    time_weights: &[u32],
    distance_weights: &[u32],
    structure_path: Option<String>,
    time_metric_path: Option<String>,
    distance_metric_path: Option<String>,
) -> napi::Result<DriveCch> {
    let persisted_paths = match (structure_path, time_metric_path, distance_metric_path) {
        (None, None, None) => None,
        (Some(structure), Some(time), Some(distance)) => Some((
            PathBuf::from(structure),
            PathBuf::from(time),
            PathBuf::from(distance),
        )),
        _ => {
            return Err(Error::from_reason(
                "Drive CCH requires all three immutable artifact paths or none.",
            ));
        }
    };
    if let Some((structure, time, distance)) = &persisted_paths {
        let exists = [structure.exists(), time.exists(), distance.exists()];
        if exists.iter().any(|value| *value) && !exists.iter().all(|value| *value) {
            return Err(Error::from_reason(
                "Drive CCH artifacts are incomplete; rebuild the structure and both metrics together.",
            ));
        }
        if exists.iter().all(|value| *value) {
            return open_drive_cch(structure, time, distance, node_count, "existing_mmap");
        }
    }

    let graph = cch::graph::Graph {
        first_out: edge_offsets.to_vec(),
        head: edge_targets.to_vec(),
        weight: time_weights.to_vec(),
    };
    let mut tails = Vec::with_capacity(edge_targets.len());
    for node in 0..node_count {
        tails.extend(std::iter::repeat_n(
            node as u32,
            edge_offsets[node + 1] as usize - edge_offsets[node] as usize,
        ));
    }
    let latitudes = node_lats
        .iter()
        .map(|value| *value as f32)
        .collect::<Vec<_>>();
    let longitudes = node_lons
        .iter()
        .map(|value| *value as f32)
        .collect::<Vec<_>>();
    let order = cch::order::balanced_inertial_order(
        node_count as u32,
        &tails,
        edge_targets,
        &latitudes,
        &longitudes,
    );
    let structure = cch::Cch::build(&graph, &order);
    let customizer = structure.customizer();
    let time_metric = customizer.customize(time_weights);
    let distance_metric = customizer.customize(distance_weights);

    let Some((structure_path, time_path, distance_path)) = persisted_paths else {
        return Ok(DriveCch::InMemory(Box::new(InMemoryDriveCch {
            path_query: cch::OwnedPathQuery::new(structure),
            time_metric,
            distance_metric,
            traffic_metric: None,
            traffic_active: false,
        })));
    };
    let temporary_structure = temporary_drive_cch_path(&structure_path);
    let temporary_time = temporary_drive_cch_path(&time_path);
    let temporary_distance = temporary_drive_cch_path(&distance_path);
    let persistence = (|| -> std::result::Result<(), String> {
        structure
            .save_struct(&temporary_structure)
            .map_err(|error| error.to_string())?;
        time_metric
            .save(&temporary_time)
            .map_err(|error| error.to_string())?;
        distance_metric
            .save(&temporary_distance)
            .map_err(|error| error.to_string())?;
        fs::rename(&temporary_structure, &structure_path).map_err(|error| error.to_string())?;
        fs::rename(&temporary_time, &time_path).map_err(|error| error.to_string())?;
        fs::rename(&temporary_distance, &distance_path).map_err(|error| error.to_string())?;
        Ok(())
    })();
    if let Err(error) = persistence {
        for path in [
            &temporary_structure,
            &temporary_time,
            &temporary_distance,
            &structure_path,
            &time_path,
            &distance_path,
        ] {
            let _ = fs::remove_file(path);
        }
        return Err(Error::from_reason(format!(
            "Unable to persist the Drive CCH artifacts atomically: {error}",
        )));
    }
    open_drive_cch(
        &structure_path,
        &time_path,
        &distance_path,
        node_count,
        "built_mmap",
    )
}

// The addon keeps the caller's typed arrays; the executable reads the drive
// accelerator's columns in place from its mapped file.
#[cfg(feature = "node")]
type F64Column = Float64Array;
#[cfg(feature = "node")]
type U32Column = Uint32Array;
#[cfg(not(feature = "node"))]
pub(crate) type F64Column = crate::standalone_types::Column<f64>;
#[cfg(not(feature = "node"))]
pub(crate) type U32Column = crate::standalone_types::Column<u32>;

#[cfg_attr(feature = "node", napi(object))]
pub struct DriveKernelInput {
    pub node_count: u32,
    pub node_lats: F64Column,
    pub node_lons: F64Column,
    pub edge_offsets: U32Column,
    pub edge_targets: U32Column,
    pub edge_distances: Option<Float64Array>,
    pub edge_travel_times: Option<Float64Array>,
    pub edge_distance_units: Option<U32Column>,
    pub edge_time_units: Option<U32Column>,
    pub cch_structure_path: Option<String>,
    pub cch_time_metric_path: Option<String>,
    pub cch_distance_metric_path: Option<String>,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveTrafficInput {
    pub snapshot_key: String,
    pub edge_indices: Vec<u32>,
    pub edge_time_units: Vec<u32>,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveQueryInput {
    pub origin_nodes: Vec<u32>,
    pub origin_snap_meters: Vec<f64>,
    pub target_nodes: Vec<u32>,
    pub target_snap_meters: Vec<f64>,
    pub maximum_distance_meters: f64,
    pub traffic: Option<DriveTrafficInput>,
    /// Seconds to reach each candidate from its endpoint, when the caller
    /// prices the snap itself.
    pub origin_snap_seconds: Option<Vec<f64>>,
    pub target_snap_seconds: Option<Vec<f64>>,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveQueryResult {
    pub supported: bool,
    pub status: String,
    pub reason: Option<String>,
    pub distance_meters: Option<f64>,
    pub duration_seconds: Option<f64>,
    pub origin_snap_meters: Option<f64>,
    pub target_snap_meters: Option<f64>,
    pub node_indices: Vec<u32>,
    pub settled_labels: u32,
    pub relaxed_edges: u32,
    pub generated_labels: u32,
    pub dominated_labels: u32,
    pub fast_path_query_ns: f64,
    pub distance_path_query_ns: f64,
    pub fallback_query_ns: f64,
    pub fallback_used: bool,
    pub cch_accelerated: bool,
    pub cch_candidate_queries: u32,
    pub cch_source: String,
    pub traffic_applied: bool,
    pub traffic_snapshot_key: Option<String>,
    pub traffic_updated_edges: u32,
    pub traffic_customization_ns: f64,
    pub traffic_metric_reused: bool,
    pub query_ns: f64,
    pub algorithm: String,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveMatrixInput {
    pub origin_offsets: Vec<u32>,
    pub origin_nodes: Vec<u32>,
    pub origin_snap_meters: Vec<f64>,
    pub target_offsets: Vec<u32>,
    pub target_nodes: Vec<u32>,
    pub target_snap_meters: Vec<f64>,
    pub maximum_distance_meters: f64,
    pub traffic: Option<DriveTrafficInput>,
    pub origin_snap_seconds: Option<Vec<f64>>,
    pub target_snap_seconds: Option<Vec<f64>>,
    /// Report only each pair's least time. Distances stay unset, so neither
    /// a path is unpacked per pair nor `maximum_distance_meters` applied to
    /// it; a Reach grid reads only times.
    pub durations_only: Option<bool>,
}

/// A trip between two free coordinates. Each endpoint walks straight to its
/// nearest drivable road, at most `maximum_walk_meters`, and drives from there.
#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveCoordinateRouteInput {
    pub origin_lon: f64,
    pub origin_lat: f64,
    pub destination_lon: f64,
    pub destination_lat: f64,
    pub maximum_walk_meters: f64,
    pub walking_speed_kph: f64,
    pub maximum_distance_meters: f64,
    pub traffic: Option<DriveTrafficInput>,
    /// Attach only to the single nearest road, so that consecutive legs
    /// through one coordinate meet at the same road point.
    pub nearest_road_only: Option<bool>,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveCoordinateRouteResult {
    pub status: String,
    pub reason: Option<String>,
    /// The whole trip, walks included.
    pub duration_seconds: Option<f64>,
    pub distance_meters: Option<f64>,
    pub drive_seconds: Option<f64>,
    pub drive_meters: Option<f64>,
    pub origin_walk_seconds: Option<f64>,
    pub origin_walk_meters: Option<f64>,
    pub destination_walk_seconds: Option<f64>,
    pub destination_walk_meters: Option<f64>,
    /// Distance from each endpoint to its nearest drivable road; absent when
    /// none lies within the walking limit.
    pub origin_road_meters: Option<f64>,
    pub destination_road_meters: Option<f64>,
    /// Longitude/latitude pairs from the origin's road point, along the roads,
    /// to the destination's road point.
    pub drive_coordinates: Vec<f64>,
    pub node_indices: Vec<u32>,
    /// The road search, absent when an endpoint has no road.
    pub search: Option<DriveQueryResult>,
}

/// Every origin to every destination, as `DriveCoordinateRouteInput` prices
/// one trip. Coordinates are flat longitude/latitude pairs.
#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveCoordinateMatrixInput {
    pub origin_coordinates: Vec<f64>,
    pub destination_coordinates: Vec<f64>,
    pub maximum_walk_meters: f64,
    pub walking_speed_kph: f64,
    pub maximum_distance_meters: f64,
    pub traffic: Option<DriveTrafficInput>,
    /// See [`DriveMatrixInput::durations_only`].
    pub durations_only: Option<bool>,
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveMatrixResult {
    pub distances_m: Vec<f64>,
    pub durations_s: Vec<f64>,
    pub ready_pairs: u32,
    pub cch_candidate_queries: u32,
    pub path_queries: u32,
    pub query_ns: f64,
    pub cch_accelerated: bool,
    pub traffic_applied: bool,
    pub traffic_snapshot_key: Option<String>,
    pub traffic_updated_edges: u32,
    pub traffic_customization_ns: f64,
    pub traffic_metric_reused: bool,
    pub algorithm: String,
}

#[derive(Default)]
struct DriveTrafficQuery {
    applied: bool,
    snapshot_key: Option<String>,
    updated_edges: u32,
    customization_ns: f64,
    metric_reused: bool,
}

#[derive(Clone, Copy)]
struct DriveLabel {
    node: u32,
    time: f64,
    distance: f64,
    predecessor: i32,
    next_at_node: i32,
    active: bool,
}

struct CchDrivePath {
    distance_units: f64,
    time_units: f64,
    origin_snap_units: f64,
    target_snap_units: f64,
    nodes: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Candidate {
    node: u32,
    // Matrix queries share a row or column between identical street nodes.
    source_index: usize,
    snap_distance_units: u32,
    snap_time_units: u32,
}

impl Candidate {
    fn new(
        node: u32,
        source_index: usize,
        meters: f64,
        seconds: Option<f64>,
        label: &str,
    ) -> napi::Result<Self> {
        let (distance, time) = snap_units(meters, seconds, label)?;
        Ok(Self {
            node,
            source_index,
            snap_distance_units: distance as u32,
            snap_time_units: time as u32,
        })
    }

    fn for_point(
        nodes: &[u32],
        meters: &[f64],
        seconds: Option<&[f64]>,
        label: &str,
    ) -> napi::Result<smallvec::SmallVec<[Self; 4]>> {
        nodes
            .iter()
            .enumerate()
            .map(|(i, &node)| Self::new(node, i, meters[i], seconds.map(|s| s[i]), label))
            .collect()
    }
}

#[cfg_attr(feature = "node", napi(object))]
#[cfg_attr(not(feature = "node"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(not(feature = "node"), serde(rename_all = "camelCase"))]
pub struct DriveKernelDiagnostics {
    pub source_array_bytes: f64,
    pub borrowed_source_bytes: f64,
    pub zero_copy_arrays: bool,
    pub cch_arc_count: u32,
    pub node_count: u32,
    pub edge_count: u32,
    pub cch_accelerated: bool,
    pub cch_source: String,
    pub time_units_per_second: f64,
    pub distance_units_per_meter: f64,
}

#[allow(clippy::too_many_arguments)]
fn blocked_drive_result(
    started: &Instant,
    reason: &str,
    settled_labels: u32,
    relaxed_edges: u32,
    generated_labels: u32,
    dominated_labels: u32,
    fast_path_query_ns: f64,
    distance_path_query_ns: f64,
    fallback_query_ns: f64,
    fallback_used: bool,
    cch_candidate_queries: u32,
    cch_source: &str,
    traffic: &DriveTrafficQuery,
    algorithm: &str,
) -> DriveQueryResult {
    DriveQueryResult {
        supported: true,
        status: "blocked".to_owned(),
        reason: Some(reason.to_owned()),
        distance_meters: None,
        duration_seconds: None,
        origin_snap_meters: None,
        target_snap_meters: None,
        node_indices: Vec::new(),
        settled_labels,
        relaxed_edges,
        generated_labels,
        dominated_labels,
        fast_path_query_ns,
        distance_path_query_ns,
        fallback_query_ns,
        fallback_used,
        cch_accelerated: true,
        cch_candidate_queries,
        cch_source: cch_source.to_owned(),
        traffic_applied: traffic.applied,
        traffic_snapshot_key: traffic.snapshot_key.clone(),
        traffic_updated_edges: traffic.updated_edges,
        traffic_customization_ns: traffic.customization_ns,
        traffic_metric_reused: traffic.metric_reused,
        query_ns: started.elapsed().as_nanos() as f64,
        algorithm: algorithm.to_owned(),
    }
}

#[cfg_attr(feature = "node", napi)]
pub struct DriveKernel {
    node_count: usize,
    borrowed_source_bytes: usize,
    node_lons: F64Column,
    node_lats: F64Column,
    /// Built when the kernel first attaches a free coordinate.
    road_index: Option<RoadIndex>,
    edge_offsets: U32Column,
    edge_targets: U32Column,
    edge_distance_units: U32Column,
    edge_time_units: U32Column,
    traffic_edge_time_units: Vec<u32>,
    traffic_snapshot_key: Option<String>,
    traffic_updated_edges: u32,
    traffic_engine: vigo_traffic::TrafficEngine,
    cch: DriveCch,
    node_head: Vec<i32>,
    node_generation: Vec<u32>,
    generation: u32,
    labels: Vec<DriveLabel>,
    queue: Frontier,
    endpoints: endpoints::Search,
    // Built lazily when a constrained drive needs bounds with closed roads.
    closed_edges: Vec<u32>,
    open_distance_metric: Option<cch::Metric>,
}

impl DriveKernel {
    /// Node longitudes and latitudes.
    #[cfg_attr(feature = "node", allow(dead_code))]
    pub(crate) fn coordinates(&self) -> (&[f64], &[f64]) {
        (&self.node_lons, &self.node_lats)
    }

    pub(crate) fn compile_traffic(
        &mut self,
        value: &serde_json::Value,
        fingerprint: &str,
    ) -> napi::Result<std::sync::Arc<vigo_traffic::Snapshot>> {
        self.traffic_engine
            .compile(
                vigo_traffic::Graph {
                    lons: &self.node_lons,
                    lats: &self.node_lats,
                    offsets: &self.edge_offsets,
                    targets: &self.edge_targets,
                    distances: &self.edge_distance_units,
                    times: &self.edge_time_units,
                },
                fingerprint,
                value,
            )
            .map_err(Error::from_reason)
    }
    #[cfg(all(feature = "standalone", not(feature = "node")))]
    pub(crate) fn memory_ledger(&self) -> serde_json::Value {
        fn metric(m: &cch::Metric) -> usize {
            (m.forward.capacity() + m.backward.capacity()) * 4
        }
        fn structure(s: &cch::Cch) -> usize {
            [
                &s.rank,
                &s.order,
                &s.elimination_tree_parent,
                &s.up_first_out,
                &s.up_head,
                &s.up_tail,
                &s.down_first_out,
                &s.down_head,
                &s.down_to_up,
                &s.input_arc_to_cch_arc,
                &s.forward_input_arc_of_cch,
                &s.backward_input_arc_of_cch,
                &s.first_extra_forward_input_arc_of_cch,
                &s.extra_forward_input_arc_of_cch,
                &s.first_extra_backward_input_arc_of_cch,
                &s.extra_backward_input_arc_of_cch,
            ]
            .into_iter()
            .map(Vec::capacity)
            .sum::<usize>()
                * 4
        }
        let integers = [
            &self.edge_offsets,
            &self.edge_targets,
            &self.edge_distance_units,
            &self.edge_time_units,
        ];
        let coordinates = [&self.node_lons, &self.node_lats];
        let mut network = integers.iter().map(|c| c.heap_bytes()).sum::<usize>()
            + coordinates.iter().map(|c| c.heap_bytes()).sum::<usize>()
            + self.road_index.as_ref().map_or(0, RoadIndex::byte_length);
        let columns = integers.iter().map(|c| c.mapped_bytes()).sum::<usize>()
            + coordinates.iter().map(|c| c.mapped_bytes()).sum::<usize>();
        let mut workspace = (self.node_head.capacity() + self.node_generation.capacity()) * 4
            + self.labels.capacity() * std::mem::size_of::<DriveLabel>()
            + self.queue.bytes()
            + self.endpoints.bytes();
        let mut traffic = (self.traffic_edge_time_units.capacity() + self.closed_edges.capacity())
            * 4
            + self.open_distance_metric.as_ref().map_or(0, metric);
        let mapped = match &self.cch {
            DriveCch::Persisted(c) => {
                workspace += c.path_query.as_ref().map_or(0, cch::PathQuery::byte_length);
                traffic += c.traffic_metric.as_ref().map_or(0, metric)
                    + c.customization_structure.as_ref().map_or(0, structure);
                c.structure.mmap_bytes().len()
                    + c.time_metric.mmap_bytes().len()
                    + c.distance_metric.mmap_bytes().len()
            }
            DriveCch::InMemory(c) => {
                network += structure(c.path_query.structure())
                    + metric(&c.time_metric)
                    + metric(&c.distance_metric);
                traffic += c.traffic_metric.as_ref().map_or(0, metric);
                0
            }
        };
        serde_json::json!({"networkHeapBytes":network,"workspaceHeapBytes":workspace,
            "trafficHeapBytes":traffic,"trafficSnapshotEstimatedHeapBytes":self.traffic_engine.estimated_heap_bytes(),"mappedFileBytes":mapped + columns,"source":self.cch.source(),
            "inMemoryPathScratchCounted":false})
    }

    fn release_fallback_workspace(&mut self) {
        if self.labels.capacity() > RETAINED_DRIVE_LABEL_CAPACITY {
            self.labels = Vec::with_capacity(65_536);
        } else {
            self.labels.clear();
        }
        if self.queue.capacity() > RETAINED_DRIVE_LABEL_CAPACITY {
            self.queue = Frontier::new();
        } else {
            self.queue.clear();
        }
    }

    fn next_generation(&mut self) -> u32 {
        // The CCH certifies ordinary queries without a constrained search.
        // Allocate its dense workspace only when that search is required.
        if self.node_generation.is_empty() {
            self.node_head.resize(self.node_count, NO_INDEX);
            self.node_generation.resize(self.node_count, 0);
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.node_generation.fill(0);
            self.generation = 1;
        }
        self.release_fallback_workspace();
        self.generation
    }

    fn configure_traffic(
        &mut self,
        traffic: Option<&DriveTrafficInput>,
    ) -> napi::Result<DriveTrafficQuery> {
        let Some(traffic) = traffic else {
            self.cch.set_traffic_active(false);
            return Ok(DriveTrafficQuery::default());
        };
        let snapshot_key = traffic.snapshot_key.trim();
        if snapshot_key.is_empty()
            || snapshot_key.len() > 256
            || traffic.edge_indices.is_empty()
            || traffic.edge_indices.len() != traffic.edge_time_units.len()
            || traffic.edge_indices.len() > self.edge_time_units.len()
            || traffic
                .edge_indices
                .iter()
                .any(|edge| *edge as usize >= self.edge_time_units.len())
            || traffic
                .edge_time_units
                .iter()
                .any(|weight| *weight == 0 || *weight > cch::INF_WEIGHT)
        {
            return Err(Error::from_reason(
                "Rust drive traffic metric input is inconsistent.",
            ));
        }
        if self.traffic_snapshot_key.as_deref() == Some(snapshot_key) {
            self.cch.set_traffic_active(true);
            return Ok(DriveTrafficQuery {
                applied: true,
                snapshot_key: Some(snapshot_key.to_owned()),
                updated_edges: self.traffic_updated_edges,
                customization_ns: 0.0,
                metric_reused: true,
            });
        }

        self.traffic_edge_time_units.clear();
        self.traffic_edge_time_units
            .extend_from_slice(&self.edge_time_units);
        let mut updated_edges = 0_u32;
        for (&edge, &weight) in traffic.edge_indices.iter().zip(&traffic.edge_time_units) {
            let edge = edge as usize;
            let adjusted = if weight == cch::INF_WEIGHT {
                cch::INF_WEIGHT
            } else {
                weight.max(self.edge_time_units[edge])
            };
            if self.traffic_edge_time_units[edge] != adjusted {
                self.traffic_edge_time_units[edge] = adjusted;
                updated_edges = updated_edges.saturating_add(1);
            }
        }
        if updated_edges == 0 {
            self.cch.set_traffic_active(false);
            self.traffic_snapshot_key = None;
            self.traffic_updated_edges = 0;
            return Ok(DriveTrafficQuery::default());
        }

        let customization_started = Instant::now();
        self.cch
            .customize_traffic_time(&self.traffic_edge_time_units)?;
        let mut closed_edges: Vec<u32> = traffic
            .edge_indices
            .iter()
            .copied()
            .filter(|&edge| self.traffic_edge_time_units[edge as usize] == cch::INF_WEIGHT)
            .collect();
        closed_edges.sort_unstable();
        closed_edges.dedup();
        if self.closed_edges != closed_edges {
            self.closed_edges = closed_edges;
            self.open_distance_metric = None;
        }
        let customization_ns = customization_started.elapsed().as_nanos() as f64;
        self.traffic_snapshot_key = Some(snapshot_key.to_owned());
        self.traffic_updated_edges = updated_edges;
        Ok(DriveTrafficQuery {
            applied: true,
            snapshot_key: Some(snapshot_key.to_owned()),
            updated_edges,
            customization_ns,
            metric_reused: false,
        })
    }

    fn active_edge_time_units(&self) -> &[u32] {
        if self.cch.traffic_active() {
            &self.traffic_edge_time_units
        } else {
            &self.edge_time_units
        }
    }

    fn evaluate_cch_node_path(
        &self,
        nodes: &[u32],
        minimize_distance: bool,
    ) -> napi::Result<(f64, f64)> {
        if nodes.is_empty() || nodes.len() > self.node_count {
            return Err(Error::from_reason(
                "Drive CCH returned an invalid node witness.",
            ));
        }
        let mut time_units = 0.0;
        let mut distance_units = 0.0;
        for pair in nodes.windows(2) {
            let Some((edge_time, edge_distance)) = cheapest_edge(
                DriveEdges {
                    offsets: &self.edge_offsets,
                    targets: &self.edge_targets,
                    times: self.active_edge_time_units(),
                    distances: &self.edge_distance_units,
                },
                pair[0],
                pair[1],
                minimize_distance,
            ) else {
                return Err(Error::from_reason(
                    "Drive CCH witness contains an edge absent from the resident graph.",
                ));
            };
            time_units += f64::from(edge_time);
            distance_units += f64::from(edge_distance);
        }
        Ok((time_units, distance_units))
    }

    fn cch_optimal_path(
        &mut self,
        pair: Pair<'_>,
        minimize_distance: bool,
    ) -> napi::Result<(Option<CchDrivePath>, u32)> {
        let objective = if minimize_distance {
            self.prepare_open_distance();
            Objective::Distance(self.open_distance_metric.as_ref())
        } else {
            Objective::Time
        };
        let winners = self.endpoints.select(&mut self.cch, objective, pair);
        // These pairs were priced by the hierarchy, including a distance
        // minimum that certifies infeasibility without unpacking a path.
        let candidate_queries = winners.pairs.len().min(u32::MAX as usize) as u32;
        // When even the shortest pair is over budget, its path cannot help.
        if minimize_distance && winners.cost > u64::from(pair.limit) {
            return Ok((None, candidate_queries));
        }
        let mut best: Option<CchDrivePath> = None;
        for (i, j) in winners.pairs {
            let start = pair.origins[i];
            let end = pair.targets[j];
            let (origin, target) = (start.node, end.node);
            let (origin_distance, target_distance) = (
                f64::from(start.snap_distance_units),
                f64::from(end.snap_distance_units),
            );
            let (origin_time, target_time) = (
                f64::from(start.snap_time_units),
                f64::from(end.snap_time_units),
            );
            let Some(nodes) = self.cch.path(objective, origin, target) else {
                continue;
            };
            let (path_time, path_distance) =
                self.evaluate_cch_node_path(&nodes, minimize_distance)?;
            let candidate = CchDrivePath {
                distance_units: origin_distance + path_distance + target_distance,
                time_units: origin_time + path_time + target_time,
                origin_snap_units: origin_distance,
                target_snap_units: target_distance,
                nodes,
            };
            let better = best.as_ref().is_none_or(|current| {
                if minimize_distance {
                    drive_value_better(
                        candidate.distance_units,
                        candidate.time_units,
                        current.distance_units,
                        current.time_units,
                    )
                } else {
                    drive_value_better(
                        candidate.time_units,
                        candidate.distance_units,
                        current.time_units,
                        current.distance_units,
                    )
                }
            });
            if better {
                best = Some(candidate);
            }
        }
        Ok((best, candidate_queries))
    }

    fn prepare_open_distance(&mut self) {
        if self.cch.traffic_active() && !self.closed_edges.is_empty() {
            self.open_distance_metric.get_or_insert_with(|| {
                let mut weights = self.edge_distance_units.to_vec();
                for &edge in &self.closed_edges {
                    weights[edge as usize] = cch::INF_WEIGHT;
                }
                self.cch.customize_open_distance(&weights)
            });
        }
    }

    /// Least time or distance to the targets over edges open under the
    /// active time metric, up to `limit`.
    #[cfg(all(test, not(feature = "node")))]
    fn reverse_bounds(&self, seeds: &[(u32, u32)], limit: f64, distance: bool) -> Vec<f64> {
        let times = self.active_edge_time_units();
        let ReverseEdges {
            offsets,
            sources,
            edges,
        } = ReverseEdges::new(self.node_count, &self.edge_offsets, &self.edge_targets);
        let mut best = vec![f64::INFINITY; self.node_count];
        let mut queue = BinaryHeap::new();
        for &(node, value) in seeds {
            let value = f64::from(value);
            if value <= limit + EPSILON && value < best[node as usize] {
                best[node as usize] = value;
                queue.push(MinEntry {
                    key: value,
                    item: node,
                });
            }
        }
        while let Some(MinEntry { key, item }) = queue.pop() {
            let node = item as usize;
            if key > best[node] {
                continue;
            }
            for slot in offsets[node] as usize..offsets[node + 1] as usize {
                let edge = edges[slot] as usize;
                if times[edge] == cch::INF_WEIGHT {
                    continue;
                }
                let weight = if distance {
                    self.edge_distance_units[edge]
                } else {
                    times[edge]
                };
                let value = key + f64::from(weight);
                let source = sources[slot] as usize;
                if value <= limit + EPSILON && value < best[source] {
                    best[source] = value;
                    queue.push(MinEntry {
                        key: value,
                        item: source as u32,
                    });
                }
            }
        }
        best
    }

    #[allow(clippy::too_many_arguments)]
    fn offer_label(
        &mut self,
        generation: u32,
        node: usize,
        time: f64,
        distance: f64,
        key: f64,
        predecessor: i32,
        dominated_labels: &mut u32,
    ) -> napi::Result<Option<u32>> {
        // Live labels run from shortest distance to longest, so their
        // times strictly decrease. A new shortest label is a common case
        // when the queue reaches this node with successively later times.
        let mut previous = NO_INDEX;
        let mut next = if self.node_generation[node] == generation {
            self.node_head[node]
        } else {
            NO_INDEX
        };
        let mut cursor = next;
        while cursor >= 0 {
            let existing = &self.labels[cursor as usize];
            if existing.distance > distance + EPSILON {
                break;
            }
            if existing.time <= time + EPSILON {
                *dominated_labels = dominated_labels.saturating_add(1);
                return Ok(None);
            }
            if existing.distance + EPSILON < distance {
                previous = cursor;
                next = existing.next_at_node;
            }
            cursor = existing.next_at_node;
        }
        // A better label removes one contiguous interval. Keep the records
        // for path reconstruction and skip them on subsequent visits.
        while next >= 0 {
            let existing = &mut self.labels[next as usize];
            if time > existing.time + EPSILON {
                break;
            }
            existing.active = false;
            *dominated_labels = dominated_labels.saturating_add(1);
            next = existing.next_at_node;
        }
        if self.labels.len() >= MAX_DRIVE_LABELS {
            return Err(Error::from_reason(
                "Exact constrained drive search exceeded its native label budget.",
            ));
        }
        let index = self.labels.len() as u32;
        self.labels.push(DriveLabel {
            node: node as u32,
            time,
            distance,
            predecessor,
            next_at_node: next,
            active: true,
        });
        if previous < 0 {
            self.node_generation[node] = generation;
            self.node_head[node] = index as i32;
        } else {
            self.labels[previous as usize].next_at_node = index as i32;
        }
        self.queue.push(MinEntry { key, item: index });
        Ok(Some(index))
    }
}

#[cfg_attr(feature = "node", napi)]
impl DriveKernel {
    #[cfg_attr(feature = "node", napi(constructor))]
    #[cfg_attr(not(feature = "node"), allow(clippy::useless_conversion))]
    pub fn new(input: DriveKernelInput) -> napi::Result<Self> {
        let node_count = input.node_count as usize;
        let edge_count = input.edge_targets.len();
        if node_count == 0
            || input.node_lats.len() != node_count
            || input.node_lons.len() != node_count
            || input
                .node_lats
                .iter()
                .chain(input.node_lons.iter())
                .any(|value| !value.is_finite())
            || input.edge_offsets.len() != node_count + 1
            || input.edge_offsets[0] != 0
            || input.edge_offsets[node_count] as usize != edge_count
            || input
                .edge_targets
                .iter()
                .any(|target| *target as usize >= node_count)
            || input.edge_offsets.windows(2).any(|pair| pair[0] > pair[1])
        {
            return Err(Error::from_reason(
                "Rust drive kernel arrays are inconsistent.",
            ));
        }
        let borrowed_source_bytes = if cfg!(feature = "node") {
            (input.edge_offsets.len()
                + input.edge_targets.len()
                + input.edge_distance_units.as_ref().map_or(0, |a| a.len())
                + input.edge_time_units.as_ref().map_or(0, |a| a.len()))
                * 4
        } else {
            0
        };
        // Node keeps the immutable typed views alive; standalone moves the
        // owned vectors. Neither interface needs a second full graph copy.
        let edge_offsets = input.edge_offsets;
        let edge_targets = input.edge_targets;
        let (edge_distance_units, edge_time_units): (U32Column, U32Column) = match (
            input.edge_distance_units,
            input.edge_time_units,
            input.edge_distances,
            input.edge_travel_times,
        ) {
            (Some(distances), Some(times), None, None)
                if distances.len() == edge_count && times.len() == edge_count =>
            {
                (distances, times)
            }
            (None, None, Some(distances), Some(times))
                if distances.len() == edge_count && times.len() == edge_count =>
            {
                if distances
                    .iter()
                    .chain(times.iter())
                    .any(|value| !value.is_finite() || *value < 0.0)
                {
                    return Err(Error::from_reason(
                        "Rust drive kernel edge weights are invalid.",
                    ));
                }
                let distance_units = distances
                    .iter()
                    .map(|value| {
                        drive_weight(
                            *value,
                            DRIVE_DISTANCE_UNITS_PER_METER,
                            "Drive edge distance",
                        )
                    })
                    .collect::<napi::Result<Vec<_>>>()?;
                let time_units = times
                    .iter()
                    .map(|value| {
                        drive_weight(
                            *value,
                            DRIVE_TIME_UNITS_PER_SECOND,
                            "Drive edge travel time",
                        )
                    })
                    .collect::<napi::Result<Vec<_>>>()?;
                (distance_units.into(), time_units.into())
            }
            _ => {
                return Err(Error::from_reason(
                    "Rust drive kernel requires one complete edge-weight representation.",
                ));
            }
        };
        #[cfg_attr(feature = "node", allow(unused_mut))]
        let mut cch = initialize_drive_cch(
            node_count,
            &input.node_lats,
            &input.node_lons,
            &edge_offsets,
            &edge_targets,
            &edge_time_units,
            &edge_distance_units,
            input.cch_structure_path,
            input.cch_time_metric_path,
            input.cch_distance_metric_path,
        )?;
        #[cfg(not(feature = "node"))]
        if let DriveCch::Persisted(cch) = &mut cch
            && let (Some(offsets), Some(targets)) =
                (edge_offsets.mapped_again(), edge_targets.mapped_again())
        {
            cch.roads = Some(std::sync::Arc::new(MappedRoads { offsets, targets }));
        }
        // Static routing does not need a second copy of every edge weight.
        let traffic_edge_time_units = Vec::new();
        Ok(Self {
            node_count,
            borrowed_source_bytes,
            node_lons: input.node_lons,
            node_lats: input.node_lats,
            road_index: None,
            edge_offsets,
            edge_targets,
            edge_distance_units,
            edge_time_units,
            traffic_edge_time_units,
            traffic_snapshot_key: None,
            traffic_updated_edges: 0,
            traffic_engine: vigo_traffic::TrafficEngine::default(),
            cch,
            node_head: Vec::new(),
            node_generation: Vec::new(),
            generation: 0,
            labels: Vec::new(),
            queue: Frontier::new(),
            endpoints: endpoints::Search::new(node_count),
            closed_edges: Vec::new(),
            open_distance_metric: None,
        })
    }

    /// Node and standalone use the same immutable snapshot compiler and clock contract.
    #[cfg_attr(feature = "node", napi)]
    pub fn normalize_traffic_json(
        &mut self,
        input_json: String,
        fingerprint: String,
        lons: Float64Array,
        lats: Float64Array,
        now_ms: f64,
    ) -> napi::Result<String> {
        // Callers built for 0.5 pass the graph's coordinates; the kernel
        // already holds them and only checks that they describe this graph.
        if lons.len() != self.node_count || lats.len() != self.node_count {
            return Err(Error::from_reason(
                "Traffic graph coordinates differ in length",
            ));
        }
        let value =
            serde_json::from_str(&input_json).map_err(|e| Error::from_reason(e.to_string()))?;
        let snapshot = self.compile_traffic(&value, &fingerprint)?;
        let admission = snapshot.admit(now_ms as i64).map_err(Error::from_reason)?;
        serde_json::to_string(&admission).map_err(|e| Error::from_reason(e.to_string()))
    }

    #[cfg_attr(feature = "node", napi)]
    pub fn diagnostics(&self) -> DriveKernelDiagnostics {
        DriveKernelDiagnostics {
            source_array_bytes: ((self.edge_offsets.len()
                + self.edge_targets.len()
                + self.edge_distance_units.len()
                + self.edge_time_units.len())
                * 4) as f64,
            borrowed_source_bytes: self.borrowed_source_bytes as f64,
            zero_copy_arrays: self.borrowed_source_bytes
                == (self.edge_offsets.len()
                    + self.edge_targets.len()
                    + self.edge_distance_units.len()
                    + self.edge_time_units.len())
                    * 4,
            cch_arc_count: match &self.cch {
                DriveCch::InMemory(index) => index.path_query.structure().up_head.len() as u32,
                DriveCch::Persisted(index) => index.structure.cch_arc_count() as u32,
            },
            node_count: self.node_count as u32,
            edge_count: self.edge_targets.len() as u32,
            cch_accelerated: true,
            cch_source: self.cch.source().to_owned(),
            time_units_per_second: DRIVE_TIME_UNITS_PER_SECOND,
            distance_units_per_meter: DRIVE_DISTANCE_UNITS_PER_METER,
        }
    }

    #[cfg_attr(feature = "node", napi)]
    pub fn route_exact(&mut self, input: DriveQueryInput) -> napi::Result<DriveQueryResult> {
        let started = Instant::now();
        if input.origin_nodes.len() != input.origin_snap_meters.len()
            || input.target_nodes.len() != input.target_snap_meters.len()
            || input
                .origin_nodes
                .iter()
                .chain(input.target_nodes.iter())
                .any(|node| *node as usize >= self.node_count)
            || input
                .origin_snap_meters
                .iter()
                .chain(input.target_snap_meters.iter())
                .any(|value| !value.is_finite() || *value < 0.0)
            || !valid_snap_seconds(input.origin_snap_seconds.as_ref(), input.origin_nodes.len())
            || !valid_snap_seconds(input.target_snap_seconds.as_ref(), input.target_nodes.len())
            || !input.maximum_distance_meters.is_finite()
            || input.maximum_distance_meters <= 0.0
        {
            return Err(Error::from_reason(
                "Rust drive query candidates or distance bound are inconsistent.",
            ));
        }
        let traffic = self.configure_traffic(input.traffic.as_ref())?;
        let maximum_distance_units = f64::from(drive_weight(
            input.maximum_distance_meters,
            DRIVE_DISTANCE_UNITS_PER_METER,
            "Drive maximum distance",
        )?);
        let cch_source = self.cch.source().to_owned();
        if input.origin_nodes.is_empty() || input.target_nodes.is_empty() {
            return Ok(DriveQueryResult {
                supported: false,
                status: "blocked".to_owned(),
                reason: Some("street_snap_failed".to_owned()),
                distance_meters: None,
                duration_seconds: None,
                origin_snap_meters: None,
                target_snap_meters: None,
                node_indices: Vec::new(),
                settled_labels: 0,
                relaxed_edges: 0,
                generated_labels: 0,
                dominated_labels: 0,
                fast_path_query_ns: 0.0,
                distance_path_query_ns: 0.0,
                fallback_query_ns: 0.0,
                fallback_used: false,
                cch_accelerated: true,
                cch_candidate_queries: 0,
                cch_source,
                traffic_applied: traffic.applied,
                traffic_snapshot_key: traffic.snapshot_key.clone(),
                traffic_updated_edges: traffic.updated_edges,
                traffic_customization_ns: traffic.customization_ns,
                traffic_metric_reused: traffic.metric_reused,
                query_ns: started.elapsed().as_nanos() as f64,
                algorithm: "rust_cch_drive_input_guard".to_owned(),
            });
        }

        let fast_path_started = Instant::now();
        let origins = Candidate::for_point(
            &input.origin_nodes,
            &input.origin_snap_meters,
            input.origin_snap_seconds.as_deref(),
            "Drive origin snap",
        )?;
        let targets = Candidate::for_point(
            &input.target_nodes,
            &input.target_snap_meters,
            input.target_snap_seconds.as_deref(),
            "Drive target snap",
        )?;
        let pair = Pair {
            origins: &origins,
            targets: &targets,
            limit: maximum_distance_units as u32,
        };
        let (fastest, time_candidate_queries) = self.cch_optimal_path(pair, false)?;
        let fast_path_query_ns = fast_path_started.elapsed().as_nanos() as f64;
        let Some(fastest) = fastest else {
            return Ok(blocked_drive_result(
                &started,
                "no_path",
                0,
                0,
                0,
                0,
                fast_path_query_ns,
                0.0,
                0.0,
                false,
                time_candidate_queries,
                &cch_source,
                &traffic,
                "rust_cch_time_no_path",
            ));
        };
        if fastest.distance_units <= maximum_distance_units + EPSILON {
            return Ok(DriveQueryResult {
                supported: true,
                status: "ready".to_owned(),
                reason: None,
                distance_meters: Some(fastest.distance_units / DRIVE_DISTANCE_UNITS_PER_METER),
                duration_seconds: Some(fastest.time_units / DRIVE_TIME_UNITS_PER_SECOND),
                origin_snap_meters: Some(
                    fastest.origin_snap_units / DRIVE_DISTANCE_UNITS_PER_METER,
                ),
                target_snap_meters: Some(
                    fastest.target_snap_units / DRIVE_DISTANCE_UNITS_PER_METER,
                ),
                node_indices: fastest.nodes,
                settled_labels: 0,
                relaxed_edges: 0,
                generated_labels: 0,
                dominated_labels: 0,
                fast_path_query_ns,
                distance_path_query_ns: 0.0,
                fallback_query_ns: 0.0,
                fallback_used: false,
                cch_accelerated: true,
                cch_candidate_queries: time_candidate_queries,
                cch_source,
                traffic_applied: traffic.applied,
                traffic_snapshot_key: traffic.snapshot_key.clone(),
                traffic_updated_edges: traffic.updated_edges,
                traffic_customization_ns: traffic.customization_ns,
                traffic_metric_reused: traffic.metric_reused,
                query_ns: started.elapsed().as_nanos() as f64,
                algorithm: "rust_cch_time_distance_certified".to_owned(),
            });
        }

        self.constrained_drive(
            pair,
            traffic,
            started,
            fast_path_query_ns,
            time_candidate_queries,
        )
    }

    // The unrestricted fastest path is too long. The caller has already
    // installed the active traffic metric and checked the endpoint arrays.
    fn constrained_drive(
        &mut self,
        pair: Pair<'_>,
        traffic: DriveTrafficQuery,
        started: Instant,
        fast_path_query_ns: f64,
        time_candidate_queries: u32,
    ) -> napi::Result<DriveQueryResult> {
        let cch_source = self.cch.source().to_owned();
        let distance_path_started = Instant::now();
        let maximum_distance_units = f64::from(pair.limit);
        let (shortest, distance_candidate_queries) = self.cch_optimal_path(pair, true)?;
        let distance_path_query_ns = distance_path_started.elapsed().as_nanos() as f64;
        let cch_candidate_queries =
            time_candidate_queries.saturating_add(distance_candidate_queries);
        let Some(shortest) = shortest.filter(|path| path.distance_units <= maximum_distance_units)
        else {
            return Ok(blocked_drive_result(
                &started,
                "no_path",
                0,
                0,
                0,
                0,
                fast_path_query_ns,
                distance_path_query_ns,
                0.,
                false,
                cch_candidate_queries,
                &cch_source,
                &traffic,
                "rust_cch_distance_infeasible",
            ));
        };

        // The fastest path exceeds the cap, but the shortest path fits.
        // Use it as the incumbent and prune only with lower bounds.
        let fallback_started = Instant::now();
        // A slower exit at the same node may be the only one within the
        // remaining distance. Store all exits, indexed only by target nodes.
        let mut targets = remaining::Exits::default();
        for target in pair.targets {
            if target.snap_distance_units <= pair.limit {
                targets.entry(target.node).or_default().push((
                    f64::from(target.snap_time_units),
                    f64::from(target.snap_distance_units),
                ));
            }
        }
        let generation = self.next_generation();
        let mut bounds = Bounds::new(self, &targets);
        let mut priority = |kernel: &DriveKernel, node: usize, time: f64, distance: f64| {
            let remaining = maximum_distance_units - distance;
            if remaining < 0. {
                return f64::INFINITY;
            }
            time + bounds.at(kernel, node).estimate(remaining)
        };
        let mut dominated_labels = 0u32;
        let mut label_budget_exceeded = false;
        for origin in pair.origins {
            let node = origin.node;
            let snap_distance_units = f64::from(origin.snap_distance_units);
            let snap_time_units = f64::from(origin.snap_time_units);
            let key = priority(self, node as usize, snap_time_units, snap_distance_units);
            if key > shortest.time_units + EPSILON {
                continue;
            }
            if self
                .offer_label(
                    generation,
                    node as usize,
                    snap_time_units,
                    snap_distance_units,
                    key,
                    NO_INDEX,
                    &mut dominated_labels,
                )
                .is_err()
            {
                label_budget_exceeded = true;
                break;
            }
        }

        let mut settled_labels = 0u32;
        let mut relaxed_edges = 0u32;
        let mut best_label = NO_INDEX;
        let mut best_time = shortest.time_units;
        let mut best_distance = shortest.distance_units;
        let mut best_target_snap = 0.;
        'fallback_search: while !label_budget_exceeded {
            // A client deadline cancels the request. Only the internal
            // label budget may return an uncertified incumbent.
            if settled_labels & 1023 == 0 && crate::deadline::expired() {
                self.release_fallback_workspace();
                return Err(Error::from_reason(crate::deadline::MESSAGE));
            }
            let Some(entry) = self.queue.pop() else {
                break;
            };
            let label_index = entry.item as usize;
            let label = self.labels[label_index];
            if !label.active {
                continue;
            }
            if entry.key > best_time + EPSILON {
                break;
            }
            settled_labels = settled_labels.saturating_add(1);
            let node = label.node as usize;
            if let Some(exits) = targets.get(&label.node) {
                for &(target_snap_time, target_snap_distance) in exits {
                    let total_distance = label.distance + target_snap_distance;
                    let total_time = label.time + target_snap_time;
                    if total_distance <= maximum_distance_units + EPSILON
                        && (total_time < best_time - EPSILON
                            || ((total_time - best_time).abs() <= EPSILON
                                && total_distance < best_distance))
                    {
                        best_label = label_index as i32;
                        best_time = total_time;
                        best_distance = total_distance;
                        best_target_snap = target_snap_distance;
                    }
                }
            }
            let start = self.edge_offsets[node] as usize;
            let end = self.edge_offsets[node + 1] as usize;
            for edge in start..end {
                relaxed_edges = relaxed_edges.saturating_add(1);
                let edge_time_units = self.active_edge_time_units()[edge];
                if edge_time_units == cch::INF_WEIGHT {
                    continue;
                }
                let target = self.edge_targets[edge] as usize;
                let distance = label.distance + f64::from(self.edge_distance_units[edge]);
                let time = label.time + f64::from(edge_time_units);
                let key = priority(self, target, time, distance);
                if key > best_time + EPSILON {
                    continue;
                }
                if self
                    .offer_label(
                        generation,
                        target,
                        time,
                        distance,
                        key,
                        label_index as i32,
                        &mut dominated_labels,
                    )
                    .is_err()
                {
                    label_budget_exceeded = true;
                    break 'fallback_search;
                }
            }
        }

        let fallback_query_ns = fallback_started.elapsed().as_nanos() as f64;
        let generated_labels = self.labels.len() as u32;
        // Exhausting the budget leaves the best journey found, which respects
        // the distance limit but is not proven fastest. The algorithm says so.
        let algorithm = if label_budget_exceeded {
            "rust_cch_resource_constrained_budget_incumbent"
        } else {
            "rust_cch_candidate_exact_resource_constrained_fallback"
        };
        if best_label < 0 {
            self.release_fallback_workspace();
            return Ok(DriveQueryResult {
                supported: true,
                status: "ready".to_owned(),
                reason: None,
                distance_meters: Some(shortest.distance_units / DRIVE_DISTANCE_UNITS_PER_METER),
                duration_seconds: Some(shortest.time_units / DRIVE_TIME_UNITS_PER_SECOND),
                origin_snap_meters: Some(
                    shortest.origin_snap_units / DRIVE_DISTANCE_UNITS_PER_METER,
                ),
                target_snap_meters: Some(
                    shortest.target_snap_units / DRIVE_DISTANCE_UNITS_PER_METER,
                ),
                node_indices: shortest.nodes,
                settled_labels,
                relaxed_edges,
                generated_labels,
                dominated_labels,
                fast_path_query_ns,
                distance_path_query_ns,
                fallback_query_ns,
                fallback_used: true,
                cch_accelerated: true,
                cch_candidate_queries,
                cch_source,
                traffic_applied: traffic.applied,
                traffic_snapshot_key: traffic.snapshot_key,
                traffic_updated_edges: traffic.updated_edges,
                traffic_customization_ns: traffic.customization_ns,
                traffic_metric_reused: traffic.metric_reused,
                query_ns: started.elapsed().as_nanos() as f64,
                algorithm: algorithm.to_owned(),
            });
        }
        let mut node_indices = Vec::new();
        let mut cursor = best_label;
        while cursor >= 0 {
            let label = self.labels[cursor as usize];
            node_indices.push(label.node);
            cursor = label.predecessor;
        }
        node_indices.reverse();
        let mut root = best_label;
        while self.labels[root as usize].predecessor >= 0 {
            root = self.labels[root as usize].predecessor;
        }
        let origin_snap = self.labels[root as usize].distance;
        self.release_fallback_workspace();
        Ok(DriveQueryResult {
            supported: true,
            status: "ready".to_owned(),
            reason: None,
            distance_meters: Some(best_distance / DRIVE_DISTANCE_UNITS_PER_METER),
            duration_seconds: Some(best_time / DRIVE_TIME_UNITS_PER_SECOND),
            origin_snap_meters: Some(origin_snap / DRIVE_DISTANCE_UNITS_PER_METER),
            target_snap_meters: Some(best_target_snap / DRIVE_DISTANCE_UNITS_PER_METER),
            node_indices,
            settled_labels,
            relaxed_edges,
            generated_labels,
            dominated_labels,
            fast_path_query_ns,
            distance_path_query_ns,
            fallback_query_ns,
            fallback_used: true,
            cch_accelerated: true,
            cch_candidate_queries,
            cch_source,
            traffic_applied: traffic.applied,
            traffic_snapshot_key: traffic.snapshot_key,
            traffic_updated_edges: traffic.updated_edges,
            traffic_customization_ns: traffic.customization_ns,
            traffic_metric_reused: traffic.metric_reused,
            query_ns: started.elapsed().as_nanos() as f64,
            algorithm: algorithm.to_owned(),
        })
    }

    /// Allocate the persisted hierarchy's path query ahead of the first route.
    #[cfg(feature = "standalone")]
    pub(crate) fn prepare_path_query(&mut self) {
        if let DriveCch::Persisted(index) = &mut self.cch {
            index.prepare_path_query();
        }
    }

    /// Index roads for attaching coordinates, ahead of the first query.
    pub(crate) fn prepare_road_index(&mut self) {
        if self.road_index.is_none() {
            self.road_index = Some(RoadIndex::build(&self.drive_graph()));
        }
    }

    /// Compute a scalar coordinate-candidate matrix using one time-metric CCH
    /// matrix for all unique source and target snap nodes. Only the selected
    /// fastest witnesses are unpacked to keep distance and duration on the
    /// same path; cells that exceed the distance ceiling reuse the exact
    /// constrained fallback. Geometry is intentionally left to point replays.
    #[cfg_attr(feature = "node", napi)]
    pub fn route_matrix(&mut self, input: DriveMatrixInput) -> napi::Result<DriveMatrixResult> {
        let origin_count = input.origin_offsets.len().saturating_sub(1);
        let target_count = input.target_offsets.len().saturating_sub(1);
        let valid_offsets = |offsets: &[u32], values_len: usize| {
            offsets.len() >= 2
                && offsets.first().copied() == Some(0)
                && offsets
                    .last()
                    .copied()
                    .is_some_and(|offset| offset as usize == values_len)
                && offsets.windows(2).all(|pair| pair[0] <= pair[1])
        };
        if origin_count == 0
            || target_count == 0
            || origin_count.saturating_mul(target_count) > crate::MAXIMUM_MATRIX_PAIRS
            || !valid_offsets(&input.origin_offsets, input.origin_nodes.len())
            || !valid_offsets(&input.target_offsets, input.target_nodes.len())
            || input.origin_nodes.len() != input.origin_snap_meters.len()
            || input.target_nodes.len() != input.target_snap_meters.len()
            || input
                .origin_nodes
                .iter()
                .chain(input.target_nodes.iter())
                .any(|node| *node as usize >= self.node_count)
            || input
                .origin_snap_meters
                .iter()
                .chain(input.target_snap_meters.iter())
                .any(|snap| !snap.is_finite() || *snap < 0.0)
            || !valid_snap_seconds(input.origin_snap_seconds.as_ref(), input.origin_nodes.len())
            || !valid_snap_seconds(input.target_snap_seconds.as_ref(), input.target_nodes.len())
            || !input.maximum_distance_meters.is_finite()
            || input.maximum_distance_meters <= 0.0
        {
            return Err(Error::from_reason(
                "Rust drive matrix candidate arrays or bounds are inconsistent.",
            ));
        }

        let started = Instant::now();
        let traffic = self.configure_traffic(input.traffic.as_ref())?;
        let maximum_distance_units = f64::from(drive_weight(
            input.maximum_distance_meters,
            DRIVE_DISTANCE_UNITS_PER_METER,
            "Drive maximum distance",
        )?);

        let mut source_nodes = Vec::new();
        let mut target_nodes = Vec::new();
        let mut source_lookup = HashMap::<u32, usize>::new();
        let mut target_lookup = HashMap::<u32, usize>::new();
        let build_candidates = |offsets: &[u32],
                                nodes: &[u32],
                                snaps: &[f64],
                                seconds: Option<&Vec<f64>>,
                                unique_nodes: &mut Vec<u32>,
                                lookup: &mut HashMap<u32, usize>| {
            let mut groups = Vec::with_capacity(offsets.len().saturating_sub(1));
            for group in 0..offsets.len() - 1 {
                let start = offsets[group] as usize;
                let end = offsets[group + 1] as usize;
                let mut candidates = Vec::with_capacity(end - start);
                for index in start..end {
                    let node = nodes[index];
                    let source_index = *lookup.entry(node).or_insert_with(|| {
                        unique_nodes.push(node);
                        unique_nodes.len() - 1
                    });
                    candidates.push(Candidate::new(
                        node,
                        source_index,
                        snaps[index],
                        seconds.map(|s| s[index]),
                        "Drive snap",
                    )?);
                }
                // Same-node candidates matter only while each additional
                // second buys a strictly shorter approach.
                candidates
                    .sort_unstable_by_key(|c| (c.node, c.snap_time_units, c.snap_distance_units));
                let mut previous = None;
                candidates.retain(|c| {
                    if previous
                        .is_some_and(|(node, d)| c.node == node && d <= c.snap_distance_units)
                    {
                        return false;
                    }
                    previous = Some((c.node, c.snap_distance_units));
                    true
                });
                groups.push(candidates);
            }
            Ok::<_, napi::Error>(groups)
        };
        let origin_candidates = build_candidates(
            &input.origin_offsets,
            &input.origin_nodes,
            &input.origin_snap_meters,
            input.origin_snap_seconds.as_ref(),
            &mut source_nodes,
            &mut source_lookup,
        )?;
        let target_candidates = build_candidates(
            &input.target_offsets,
            &input.target_nodes,
            &input.target_snap_meters,
            input.target_snap_seconds.as_ref(),
            &mut target_nodes,
            &mut target_lookup,
        )?;

        let durations_only = input.durations_only == Some(true);
        let time_matrix = self
            .cch
            .distances(Objective::Time, &source_nodes, &target_nodes);
        let mut distances_m = vec![f64::INFINITY; origin_count * target_count];
        let mut durations_s = vec![f64::INFINITY; origin_count * target_count];
        let mut ready_pairs = 0_u32;
        let mut cch_candidate_queries = source_nodes
            .len()
            .saturating_mul(target_nodes.len())
            .min(u32::MAX as usize) as u32;
        // Pairs whose candidates tie on the best time, in candidate order.
        let mut tied = Vec::new();
        for (origin, origin_group) in origin_candidates.iter().enumerate() {
            for (target, target_group) in target_candidates.iter().enumerate() {
                let cell = origin * target_count + target;
                let start = tied.len();
                let mut best = u64::MAX;
                for source in origin_group {
                    for destination in target_group {
                        // Each snap fits strictly below INF_WEIGHT.
                        if source.snap_distance_units + destination.snap_distance_units
                            > maximum_distance_units as u32
                        {
                            continue;
                        }
                        let index =
                            source.source_index * target_nodes.len() + destination.source_index;
                        let graph = time_matrix[index];
                        if graph == cch::INF_WEIGHT {
                            continue;
                        }
                        let time = u64::from(graph)
                            + u64::from(source.snap_time_units + destination.snap_time_units);
                        if time < best {
                            best = time;
                            tied.truncate(start);
                        }
                        if !durations_only && time == best {
                            tied.push((cell, source, destination));
                        }
                    }
                }
                if durations_only && best < u64::MAX {
                    durations_s[cell] = best as f64 / DRIVE_TIME_UNITS_PER_SECOND;
                    ready_pairs += 1;
                }
            }
        }
        drop(time_matrix);
        let mut path_queries = tied.len().min(u32::MAX as usize) as u32;
        cch_candidate_queries = cch_candidate_queries.saturating_add(path_queries);

        // Price each tied pair's path once. Paths from one road node share its
        // forward sweep, and shortcuts shared between paths are priced once.
        // Costs are sums of whole edge units, exact in any order, so they
        // equal summing the node path edge by edge.
        let mut targets_by_source = HashMap::<u32, Vec<u32>>::new();
        for (_, source, destination) in &tied {
            targets_by_source
                .entry(source.node)
                .or_default()
                .push(destination.node);
        }
        let mut path_costs = HashMap::<(u32, u32), Option<(f64, f64)>>::new();
        {
            let Self {
                cch,
                edge_offsets,
                edge_targets,
                edge_distance_units,
                edge_time_units,
                traffic_edge_time_units,
                node_count,
                ..
            } = self;
            let edges = DriveEdges {
                offsets: edge_offsets,
                targets: edge_targets,
                times: if cch.traffic_active() {
                    traffic_edge_time_units
                } else {
                    edge_time_units
                },
                distances: edge_distance_units,
            };
            let mut fold = cch::PathFold::new((0.0, 0.0), |a: (f64, f64), b: (f64, f64)| {
                (a.0 + b.0, a.1 + b.1)
            });
            for (source, mut destinations) in targets_by_source {
                destinations.sort_unstable();
                destinations.dedup();
                let costs = cch.fold_paths_from(Objective::Time, source, &destinations, &mut fold, |from, to| {
                    cheapest_edge(edges, from, to, false)
                        .map(|(time, distance)| (f64::from(time), f64::from(distance)))
                        .ok_or_else(|| {
                            Error::from_reason(
                                "Drive CCH witness contains an edge absent from the resident graph.",
                            )
                        })
                })?;
                for (destination, cost) in destinations.into_iter().zip(costs) {
                    if cost.is_some_and(|(_, nodes)| nodes > *node_count) {
                        return Err(Error::from_reason(
                            "Drive CCH returned an invalid node witness.",
                        ));
                    }
                    path_costs.insert((source, destination), cost.map(|(cost, _)| cost));
                }
            }
        }

        let mut constrained = vec![];
        let mut tied = tied.into_iter().peekable();
        while let Some(&(output_index, _, _)) = tied.peek() {
            let mut best_path: Option<(f64, f64)> = None;
            while let Some((_, source, destination)) =
                tied.next_if(|(index, _, _)| *index == output_index)
            {
                let Some((path_time, path_distance)) = path_costs[&(source.node, destination.node)]
                else {
                    continue;
                };
                let total_path_time =
                    path_time + f64::from(source.snap_time_units + destination.snap_time_units);
                let total_path_distance = path_distance
                    + f64::from(source.snap_distance_units + destination.snap_distance_units);
                let better = best_path.is_none_or(|(current_time, current_distance)| {
                    drive_value_better(
                        total_path_time,
                        total_path_distance,
                        current_time,
                        current_distance,
                    )
                });
                if better {
                    best_path = Some((total_path_time, total_path_distance));
                }
            }
            let Some((best_path_time, best_path_distance)) = best_path else {
                continue;
            };
            if best_path_distance <= maximum_distance_units + EPSILON {
                distances_m[output_index] = best_path_distance / DRIVE_DISTANCE_UNITS_PER_METER;
                durations_s[output_index] = best_path_time / DRIVE_TIME_UNITS_PER_SECOND;
                ready_pairs += 1;
            } else {
                constrained.push(output_index);
            }
        }
        drop(tied);
        drop(path_costs);
        // When individual searches outnumber the rows of a shared distance
        // sweep, use it to reject infeasible pairs together.
        let minimum = if constrained.len() > source_nodes.len().min(target_nodes.len()) {
            self.prepare_open_distance();
            let objective = Objective::Distance(self.open_distance_metric.as_ref());
            cch_candidate_queries = cch_candidate_queries.saturating_add(
                source_nodes
                    .len()
                    .saturating_mul(target_nodes.len())
                    .min(u32::MAX as usize) as u32,
            );
            Some(self.cch.distances(objective, &source_nodes, &target_nodes))
        } else {
            None
        };
        let mut solved = HashMap::new();
        for cell in constrained {
            let (row, column) = (cell / target_count, cell % target_count);
            let sources = origin_candidates[row].as_slice();
            let targets = target_candidates[column].as_slice();
            if let Some(lower) = &minimum
                && !sources.iter().any(|s| {
                    targets.iter().any(|t| {
                        let d = lower[s.source_index * target_nodes.len() + t.source_index];
                        f64::from(d) + f64::from(s.snap_distance_units + t.snap_distance_units)
                            <= maximum_distance_units
                    })
                })
            {
                continue;
            }
            let prior = *solved.entry((sources, targets)).or_insert(cell);
            if prior == cell {
                let result = self.constrained_drive(
                    Pair {
                        origins: sources,
                        targets,
                        limit: maximum_distance_units as u32,
                    },
                    DriveTrafficQuery::default(),
                    Instant::now(),
                    0.,
                    0,
                )?;
                cch_candidate_queries =
                    cch_candidate_queries.saturating_add(result.cch_candidate_queries);
                // A single pair is unpacked directly. For multiple pairs the
                // minimum distance can reject the cell before path extraction.
                if result.distance_meters.is_some() || (sources.len() == 1 && targets.len() == 1) {
                    path_queries = path_queries.saturating_add(result.cch_candidate_queries);
                }
                if let (Some(meters), Some(seconds)) =
                    (result.distance_meters, result.duration_seconds)
                {
                    distances_m[cell] = meters;
                    durations_s[cell] = seconds;
                }
            } else {
                distances_m[cell] = distances_m[prior];
                durations_s[cell] = durations_s[prior];
            }
            ready_pairs += u32::from(durations_s[cell].is_finite());
        }

        Ok(DriveMatrixResult {
            distances_m,
            durations_s,
            ready_pairs,
            cch_candidate_queries,
            path_queries,
            query_ns: started.elapsed().as_nanos() as f64,
            cch_accelerated: true,
            traffic_applied: traffic.applied,
            traffic_snapshot_key: traffic.snapshot_key,
            traffic_updated_edges: traffic.updated_edges,
            traffic_customization_ns: traffic.customization_ns,
            traffic_metric_reused: traffic.metric_reused,
            algorithm: "rust_cch_drive_time_matrix_v1".to_owned(),
        })
    }
}

impl DriveKernel {
    fn drive_graph(&self) -> DriveGraph<'_> {
        DriveGraph {
            source_blocks: self
                .road_index
                .as_ref()
                .map_or(&[][..], |index| &index.source_blocks),
            lons: &self.node_lons,
            lats: &self.node_lats,
            edge_offsets: &self.edge_offsets,
            edge_targets: &self.edge_targets,
            edge_distance_units: &self.edge_distance_units,
            edge_time_units: self.active_edge_time_units(),
            closed_time_units: cch::INF_WEIGHT,
            distance_units_per_meter: DRIVE_DISTANCE_UNITS_PER_METER,
            time_units_per_second: DRIVE_TIME_UNITS_PER_SECOND,
        }
    }

    /// Road candidates for coordinates, as (origin, nearest road meters).
    fn attach_coordinates(
        &mut self,
        coordinates: &[f64],
        maximum_walk_meters: f64,
        walking_speed_kph: f64,
        origin: bool,
        nearest_road_only: bool,
    ) -> napi::Result<Vec<crate::drive_attachment::Attachment>> {
        if !maximum_walk_meters.is_finite()
            || maximum_walk_meters < 0.0
            || !walking_speed_kph.is_finite()
            || walking_speed_kph <= 0.0
            || !coordinates.len().is_multiple_of(2)
            || coordinates.chunks_exact(2).any(|point| {
                !point[0].is_finite()
                    || !point[1].is_finite()
                    || point[0].abs() > 180.0
                    || point[1].abs() > 90.0
            })
        {
            return Err(Error::from_reason(
                "Drive coordinates, walking limit or walking speed are invalid.",
            ));
        }
        self.prepare_road_index();
        let graph = self.drive_graph();
        let index = self.road_index.as_ref().unwrap();
        Ok(coordinates
            .chunks_exact(2)
            .map(|point| {
                index.attach(
                    &graph,
                    [point[0], point[1]],
                    maximum_walk_meters,
                    walking_speed_kph / 3.6,
                    origin,
                    nearest_road_only,
                )
            })
            .collect())
    }

    /// The cheapest feasible drive along one edge shared by both endpoints.
    fn best_same_edge(
        &self,
        origins: &[RoadCandidate],
        destinations: &[RoadCandidate],
        maximum_meters: f64,
    ) -> Option<(f64, f64, RoadCandidate, RoadCandidate)> {
        let graph = self.drive_graph();
        let mut best: Option<(f64, f64, RoadCandidate, RoadCandidate)> = None;
        for origin in origins {
            for destination in destinations {
                if let Some((seconds, meters)) = same_edge(origin, destination, &graph)
                    && meters <= maximum_meters
                    && best
                        .as_ref()
                        .is_none_or(|known| drive_value_better(seconds, meters, known.0, known.1))
                {
                    best = Some((seconds, meters, *origin, *destination));
                }
            }
        }
        best
    }
}

#[cfg_attr(feature = "node", napi)]
impl DriveKernel {
    /// A drive between two free coordinates. Each endpoint walks straight to
    /// the nearest drivable road segment and enters it mid-segment; a trip
    /// whose walk would exceed the limit is blocked rather than driven across
    /// open ground.
    #[cfg_attr(feature = "node", napi)]
    pub fn route_coordinates(
        &mut self,
        input: DriveCoordinateRouteInput,
    ) -> napi::Result<DriveCoordinateRouteResult> {
        // Road entry and exit are priced at the same travel times as the
        // search, so apply the traffic snapshot before attaching.
        let traffic = self.configure_traffic(input.traffic.as_ref())?;
        let nearest_road_only = input.nearest_road_only.unwrap_or(false);
        let origin = self
            .attach_coordinates(
                &[input.origin_lon, input.origin_lat],
                input.maximum_walk_meters,
                input.walking_speed_kph,
                true,
                nearest_road_only,
            )?
            .pop()
            .unwrap();
        let destination = self
            .attach_coordinates(
                &[input.destination_lon, input.destination_lat],
                input.maximum_walk_meters,
                input.walking_speed_kph,
                false,
                nearest_road_only,
            )?
            .pop()
            .unwrap();
        let mut result = DriveCoordinateRouteResult {
            status: "blocked".to_owned(),
            reason: Some("no_drivable_road_within_walk".to_owned()),
            duration_seconds: None,
            distance_meters: None,
            drive_seconds: None,
            drive_meters: None,
            origin_walk_seconds: None,
            origin_walk_meters: None,
            destination_walk_seconds: None,
            destination_walk_meters: None,
            origin_road_meters: origin.nearest_meters,
            destination_road_meters: destination.nearest_meters,
            drive_coordinates: Vec::new(),
            node_indices: Vec::new(),
            search: None,
        };
        if origin.nearest_meters.is_none() || destination.nearest_meters.is_none() {
            return Ok(result);
        }
        // Every nearby road is closed to traffic.
        if origin.candidates.is_empty() || destination.candidates.is_empty() {
            result.reason = Some("no_path".to_owned());
            return Ok(result);
        }
        let origins = origin.by_node();
        let targets = destination.by_node();
        let mut search = self.route_exact(DriveQueryInput {
            origin_nodes: origins.iter().map(|c| c.node).collect(),
            origin_snap_meters: origins.iter().map(RoadCandidate::meters).collect(),
            origin_snap_seconds: Some(origins.iter().map(RoadCandidate::seconds).collect()),
            target_nodes: targets.iter().map(|c| c.node).collect(),
            target_snap_meters: targets.iter().map(RoadCandidate::meters).collect(),
            target_snap_seconds: Some(targets.iter().map(RoadCandidate::seconds).collect()),
            maximum_distance_meters: input.maximum_distance_meters,
            traffic: input.traffic,
        })?;
        search.traffic_customization_ns = traffic.customization_ns;
        search.traffic_metric_reused = traffic.metric_reused;
        // The search priced each endpoint at rounded snap units. Remove
        // exactly those to recover the road path, then add the exact parts.
        let routed = if search.status == "ready" {
            let first = search.node_indices.first().copied();
            let last = search.node_indices.last().copied();
            // Identify the exact approach used at a node with more than
            // one candidate. The search reports the rounded snap distance.
            let chosen =
                |candidates: &[RoadCandidate], node: Option<u32>, distance: Option<f64>| {
                    let units = (distance? * DRIVE_DISTANCE_UNITS_PER_METER).round();
                    candidates
                        .iter()
                        .filter(|c| {
                            Some(c.node) == node
                                && (c.meters() * DRIVE_DISTANCE_UNITS_PER_METER).round() == units
                        })
                        .min_by(|a, b| {
                            a.seconds()
                                .total_cmp(&b.seconds())
                                .then(a.walk_meters.total_cmp(&b.walk_meters))
                        })
                        .copied()
                };
            let start = chosen(&origins, first, search.origin_snap_meters);
            let end = chosen(&targets, last, search.target_snap_meters);
            match (start, end, search.duration_seconds, search.distance_meters) {
                (Some(start), Some(end), Some(seconds), Some(meters)) => {
                    let (origin_distance, origin_time) =
                        snap_units(start.meters(), Some(start.seconds()), "Drive origin snap")?;
                    let (target_distance, target_time) =
                        snap_units(end.meters(), Some(end.seconds()), "Drive target snap")?;
                    let path_seconds = ((seconds * DRIVE_TIME_UNITS_PER_SECOND).round()
                        - origin_time
                        - target_time)
                        / DRIVE_TIME_UNITS_PER_SECOND;
                    let path_meters = ((meters * DRIVE_DISTANCE_UNITS_PER_METER).round()
                        - origin_distance
                        - target_distance)
                        / DRIVE_DISTANCE_UNITS_PER_METER;
                    Some((
                        path_seconds + start.seconds() + end.seconds(),
                        path_meters + start.meters() + end.meters(),
                        start,
                        end,
                    ))
                }
                _ => None,
            }
        } else {
            None
        };
        let direct = self.best_same_edge(
            &origin.candidates,
            &destination.candidates,
            input.maximum_distance_meters,
        );
        let chosen = match (routed, direct) {
            (Some(routed), Some(direct))
                if drive_value_better(direct.0, direct.1, routed.0, routed.1) =>
            {
                Some((direct, true))
            }
            (Some(routed), _) => Some((routed, false)),
            (None, Some(direct)) => Some((direct, true)),
            (None, None) => None,
        };
        result.reason = search.reason.clone();
        let Some(((seconds, meters, start, end), along_one_edge)) = chosen else {
            result.reason = result.reason.or(Some("no_path".to_owned()));
            result.search = Some(search);
            return Ok(result);
        };
        let mut coordinates = vec![start.road[0], start.road[1]];
        let mut push = |point: [f64; 2]| {
            if coordinates[coordinates.len() - 2..] != point {
                coordinates.extend(point);
            }
        };
        if !along_one_edge {
            for &node in &search.node_indices {
                push([self.node_lons[node as usize], self.node_lats[node as usize]]);
            }
            result.node_indices = search.node_indices.clone();
        }
        push(end.road);
        result.status = "ready".to_owned();
        result.reason = None;
        result.duration_seconds = Some(seconds);
        result.distance_meters = Some(meters);
        result.drive_seconds = Some(seconds - start.walk_seconds - end.walk_seconds);
        result.drive_meters = Some(meters - start.walk_meters - end.walk_meters);
        result.origin_walk_seconds = Some(start.walk_seconds);
        result.origin_walk_meters = Some(start.walk_meters);
        result.destination_walk_seconds = Some(end.walk_seconds);
        result.destination_walk_meters = Some(end.walk_meters);
        result.drive_coordinates = coordinates;
        result.search = Some(search);
        Ok(result)
    }

    /// Durations and distances from every origin to every destination, each
    /// priced as `route_coordinates` prices one trip. Unreachable pairs are
    /// infinite.
    #[cfg(feature = "standalone")]
    pub(crate) fn route_coordinate_matrix(
        &mut self,
        input: DriveCoordinateMatrixInput,
    ) -> napi::Result<DriveMatrixResult> {
        let traffic = self.configure_traffic(input.traffic.as_ref())?;
        let origins = self.attach_coordinates(
            &input.origin_coordinates,
            input.maximum_walk_meters,
            input.walking_speed_kph,
            true,
            false,
        )?;
        let destinations = self.attach_coordinates(
            &input.destination_coordinates,
            input.maximum_walk_meters,
            input.walking_speed_kph,
            false,
            false,
        )?;
        let pack = |attachments: &[crate::drive_attachment::Attachment]| {
            let mut offsets = vec![0_u32];
            let (mut nodes, mut meters, mut seconds) = (Vec::new(), Vec::new(), Vec::new());
            for attachment in attachments {
                for candidate in attachment.by_node() {
                    nodes.push(candidate.node);
                    meters.push(candidate.meters());
                    seconds.push(candidate.seconds());
                }
                offsets.push(nodes.len() as u32);
            }
            (offsets, nodes, meters, seconds)
        };
        let (origin_offsets, origin_nodes, origin_snap_meters, origin_snap_seconds) =
            pack(&origins);
        let (target_offsets, target_nodes, target_snap_meters, target_snap_seconds) =
            pack(&destinations);
        let mut result = self.route_matrix(DriveMatrixInput {
            origin_offsets,
            origin_nodes,
            origin_snap_meters,
            origin_snap_seconds: Some(origin_snap_seconds),
            target_offsets,
            target_nodes,
            target_snap_meters,
            target_snap_seconds: Some(target_snap_seconds),
            maximum_distance_meters: input.maximum_distance_meters,
            traffic: input.traffic,
            durations_only: input.durations_only,
        })?;
        result.traffic_customization_ns = traffic.customization_ns;
        result.traffic_metric_reused = traffic.metric_reused;
        let columns = destinations.len();
        for (row, origin) in origins.iter().enumerate() {
            for (column, destination) in destinations.iter().enumerate() {
                let Some((seconds, meters, _, _)) = self.best_same_edge(
                    &origin.candidates,
                    &destination.candidates,
                    input.maximum_distance_meters,
                ) else {
                    continue;
                };
                let cell = row * columns + column;
                if drive_value_better(
                    seconds,
                    meters,
                    result.durations_s[cell],
                    result.distances_m[cell],
                ) {
                    if !result.durations_s[cell].is_finite() {
                        result.ready_pairs += 1;
                    }
                    result.durations_s[cell] = seconds;
                    result.distances_m[cell] = meters;
                }
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod oriented_distance_tests {
    use super::*;

    #[test]
    fn many_sources_run_from_each_target_on_the_reversed_metric() {
        let (forward, backward) = ([1_u32], [2_u32]);
        let metric = cch::MetricView {
            forward: &forward,
            backward: &backward,
        };
        // Encode which metric and which pair each call priced.
        let price = |metric: &cch::MetricView<'_>, from: &[u32], to: &[u32]| {
            from.iter()
                .flat_map(|&a| {
                    to.iter()
                        .map(move |&b| metric.forward[0] * 10_000 + a * 100 + b)
                })
                .collect::<Vec<_>>()
        };
        // Few sources: one call on the metric as given.
        assert_eq!(
            oriented_distances(&metric, &[7], &[3, 4], price),
            vec![10_703, 10_704]
        );
        // More sources than targets: the target row on the reversed metric,
        // returned in source-major order.
        assert_eq!(
            oriented_distances(&metric, &[5, 6, 7], &[3], price),
            vec![20_305, 20_306, 20_307]
        );
        assert_eq!(
            oriented_distances(&metric, &[5, 6, 7], &[3, 4], price),
            vec![20_305, 20_405, 20_306, 20_406, 20_307, 20_407]
        );
    }
}

#[cfg(all(test, not(feature = "node")))]
mod ownership_tests {
    use super::*;
    use crate::standalone_types::Column;

    fn input(lons: F64Column, lats: F64Column, integers: [U32Column; 4]) -> DriveKernelInput {
        let [edge_offsets, edge_targets, distances, times] = integers;
        DriveKernelInput {
            node_count: 2,
            node_lats: lats,
            node_lons: lons,
            edge_offsets,
            edge_targets,
            edge_distance_units: Some(distances),
            edge_time_units: Some(times),
            edge_distances: None,
            edge_travel_times: None,
            cch_structure_path: None,
            cch_time_metric_path: None,
            cch_distance_metric_path: None,
        }
    }

    fn pointers(input: &DriveKernelInput) -> [*const u32; 4] {
        [
            input.edge_offsets.as_ptr(),
            input.edge_targets.as_ptr(),
            input.edge_distance_units.as_ref().unwrap().as_ptr(),
            input.edge_time_units.as_ref().unwrap().as_ptr(),
        ]
    }

    fn kernel_pointers(kernel: &DriveKernel) -> [*const u32; 4] {
        [
            kernel.edge_offsets.as_ptr(),
            kernel.edge_targets.as_ptr(),
            kernel.edge_distance_units.as_ptr(),
            kernel.edge_time_units.as_ptr(),
        ]
    }

    #[test]
    fn drive_admission_moves_integer_arrays_without_copying() {
        let input = input(
            vec![0., 0.001].into(),
            vec![38., 38.].into(),
            [
                vec![0, 1, 1].into(),
                vec![1].into(),
                vec![100].into(),
                vec![100].into(),
            ],
        );
        let before = pointers(&input);
        let kernel = DriveKernel::new(input).unwrap();
        assert_eq!(before, kernel_pointers(&kernel));
    }

    #[test]
    fn drive_admission_reads_mapped_columns_in_place() {
        // A two-node accelerator: a JSON header page, then 8-aligned columns.
        let f64s = |values: &[f64]| {
            values
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let u32s = |values: &[u32]| {
            values
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let columns = [
            ("nodeLons", "Float64Array", f64s(&[0., 0.001]), 2),
            ("nodeLats", "Float64Array", f64s(&[38., 38.]), 2),
            ("edgeOffsets", "Uint32Array", u32s(&[0, 1, 1]), 3),
            ("edgeTargets", "Uint32Array", u32s(&[1]), 1),
            ("edgeDistanceUnits", "Uint32Array", u32s(&[100]), 1),
            ("edgeTimeUnits", "Uint32Array", u32s(&[100]), 1),
        ];
        let mut body = Vec::new();
        let mut arrays = serde_json::Map::new();
        for (name, kind, bytes, length) in &columns {
            body.resize(body.len().next_multiple_of(8), 0);
            arrays.insert(
                (*name).into(),
                serde_json::json!({"type":kind,"offset":4096 + body.len(),"length":length}),
            );
            body.extend(bytes);
        }
        let mut file = serde_json::json!({"byteLength":4096 + body.len(),"arrays":arrays})
            .to_string()
            .into_bytes();
        file.resize(4096, b' ');
        file.extend(body);
        let path =
            std::env::temp_dir().join(format!("vigo-drive-columns-{}.bin", std::process::id()));
        fs::write(&path, file).unwrap();
        let image = std::sync::Arc::new(vigo_format::Snapshot::open(&path, false).unwrap());
        let u32_column = |name| U32Column::mapped(&image, name).unwrap();
        let input = input(
            F64Column::mapped(&image, "nodeLons").unwrap(),
            F64Column::mapped(&image, "nodeLats").unwrap(),
            [
                u32_column("edgeOffsets"),
                u32_column("edgeTargets"),
                u32_column("edgeDistanceUnits"),
                u32_column("edgeTimeUnits"),
            ],
        );
        assert!(matches!(input.node_lons, Column::Mapped { .. }));
        assert_eq!(*input.node_lons, [0., 0.001]);
        assert_eq!(*input.edge_offsets, [0, 1, 1]);
        let before = pointers(&input);
        drop(image);
        let kernel = DriveKernel::new(input).unwrap();
        assert_eq!(before, kernel_pointers(&kernel));
        assert_eq!(
            kernel.edge_targets.heap_bytes() + kernel.node_lats.heap_bytes(),
            0
        );
        assert_eq!(kernel.edge_targets.mapped_bytes(), 4);
        assert_eq!(*kernel.node_lats, [38., 38.]);
        drop(kernel);
        fs::remove_file(path).unwrap();
    }
}

#[cfg(all(test, not(feature = "node")))]
mod bound_tests {
    use super::*;

    /// A 30 × 30 two-way street grid with uneven block lengths and speeds.
    fn grid() -> DriveKernel {
        const SIDE: u32 = 30;
        let mut seed = 17_u64;
        let mut next = |bound: u32| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            u32::try_from((seed >> 33) % u64::from(bound)).unwrap()
        };
        let (mut lats, mut lons, mut offsets) = (vec![], vec![], vec![0_u32]);
        let (mut targets, mut distances, mut times) = (vec![], vec![], vec![]);
        for row in 0..SIDE {
            for col in 0..SIDE {
                lats.push(42. + f64::from(row) * 0.001);
                lons.push(-71. + f64::from(col) * 0.001);
                let neighbours = [
                    (row, col + 1),
                    (row + 1, col),
                    (row, col.wrapping_sub(1)),
                    (row.wrapping_sub(1), col),
                ];
                for (r, c) in neighbours
                    .into_iter()
                    .filter(|&(r, c)| r < SIDE && c < SIDE)
                {
                    targets.push(r * SIDE + c);
                    distances.push(8_000 + next(4_000));
                    times.push(500 + next(3_000));
                }
                offsets.push(u32::try_from(targets.len()).unwrap());
            }
        }
        DriveKernel::new(DriveKernelInput {
            node_count: SIDE * SIDE,
            node_lats: lats.into(),
            node_lons: lons.into(),
            edge_offsets: offsets.into(),
            edge_targets: targets.into(),
            edge_distance_units: Some(distances.into()),
            edge_time_units: Some(times.into()),
            edge_distances: None,
            edge_travel_times: None,
            cch_structure_path: None,
            cch_time_metric_path: None,
            cch_distance_metric_path: None,
        })
        .unwrap()
    }

    #[test]
    fn constrained_frontiers_match_pairwise_dominance() {
        let mut kernel = grid();
        let mut seed = 17u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as u32
        };
        for pass in 0..3 {
            let generation = kernel.next_generation();
            let mut live: Vec<(f64, f64, u32)> = vec![];
            let mut dominated = 0;
            let mut rejected = 0;
            // Offer distance/time tradeoffs in both orders. Include near ties,
            // duplicates and short cuts that retire several earlier labels.
            for i in 0..1024 {
                let value = match pass {
                    0 => i % 256,
                    1 => 255 - (i % 256),
                    _ => next() % 256,
                };
                let jitter = |n: u32| f64::from(n % 5) * EPSILON * 0.5;
                let time = f64::from(value) + jitter(next());
                let distance = f64::from(256 - value + next() % 8) + jitter(next());
                let expected = !live
                    .iter()
                    .any(|&(t, d, _)| t <= time + EPSILON && d <= distance + EPSILON);
                let result = kernel
                    .offer_label(
                        generation,
                        1,
                        time,
                        distance,
                        time,
                        NO_INDEX,
                        &mut dominated,
                    )
                    .unwrap();
                assert_eq!(result.is_some(), expected);
                if let Some(id) = result {
                    live.retain(|&(t, d, old)| {
                        let keep = time > t + EPSILON || distance > d + EPSILON;
                        assert_eq!(kernel.labels[old as usize].active, keep);
                        keep
                    });
                    live.push((time, distance, id));
                    live.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
                } else {
                    rejected += 1;
                }
                assert_eq!(
                    dominated as usize,
                    rejected + kernel.labels.len() - live.len()
                );
                let mut cursor = kernel.node_head[1];
                for &(_, _, id) in &live {
                    assert_eq!(cursor, id as i32);
                    cursor = kernel.labels[id as usize].next_at_node;
                }
                assert_eq!(cursor, NO_INDEX);
            }
        }
    }

    #[test]
    fn endpoint_ties_match_independent_searches_across_the_mask_boundary() {
        let mut kernel = grid();
        let candidate = |node, snap_distance_units, snap_time_units| Candidate {
            node,
            snap_distance_units,
            snap_time_units,
            source_index: 0,
        };
        let targets = [
            candidate(899, 200, 30),
            candidate(805, 500, 5),
            candidate(899, 200, 30),
        ];
        let mut origins = vec![candidate(0, 400, 15); 33];
        for (i, c) in origins[1..31].iter_mut().enumerate() {
            c.node = (i * 91 % 450) as u32;
        }
        for distance in [false, true] {
            let objective = if distance {
                Objective::Distance(None)
            } else {
                Objective::Time
            };
            let offset = |c: &Candidate| {
                if distance {
                    c.snap_distance_units
                } else {
                    c.snap_time_units
                }
            };
            let costs = targets.map(|target| {
                kernel.reverse_bounds(&[(target.node, offset(&target))], 1e9, distance)
            });
            for n in [1, 2, 31, 32, 33] {
                let origins = &origins[..n];
                for limit in [500, 600, 1_000_000] {
                    let pair = Pair {
                        origins,
                        targets: &targets,
                        limit,
                    };
                    let result = kernel.endpoints.select(&mut kernel.cch, objective, pair);
                    let mut reference = Vec::new();
                    for (i, a) in origins.iter().enumerate() {
                        for (j, b) in targets.iter().enumerate() {
                            if a.snap_distance_units + b.snap_distance_units <= limit {
                                reference.push((
                                    costs[j][a.node as usize] as u64 + u64::from(offset(a)),
                                    (i, j),
                                ));
                            }
                        }
                    }
                    let minimum = reference.iter().map(|r| r.0).min().unwrap_or(u64::MAX);
                    let tied: Vec<_> = reference
                        .into_iter()
                        .filter_map(|(cost, pair)| (cost == minimum).then_some(pair))
                        .collect();
                    assert_eq!(result.cost, minimum);
                    assert_eq!(result.pairs.as_slice(), tied.as_slice());
                }
            }
        }
    }

    #[test]
    fn priced_bounds_respect_each_open_road_and_exit() {
        let mut kernel = grid();
        let closed: Vec<_> = (0..kernel.edge_offsets[1]).collect();
        let traffic = DriveTrafficInput {
            snapshot_key: "island".into(),
            edge_time_units: vec![cch::INF_WEIGHT; closed.len()],
            edge_indices: closed,
        };
        let mut exits = remaining::Exits::default();
        exits
            .entry(899)
            .or_default()
            .extend([(50., 4000.), (640., 0.)]);
        exits.entry(170).or_default().push((50., 1200.));
        for snapshot in [None, Some(&traffic), None] {
            kernel.configure_traffic(snapshot).unwrap();
            kernel.prepare_open_distance();
            let mut bounds = Bounds::new(&kernel, &exits);
            assert_eq!(
                bounds.at(&kernel, 0).estimate(1e7).is_infinite(),
                snapshot.is_some()
            );
            for (&node, options) in &exits {
                for &(t, d) in options {
                    assert!(bounds.at(&kernel, node as usize).estimate(d) <= t);
                }
            }
            // Consistency along every open edge and at every exit implies
            // admissibility along a complete path, including tied shortcuts.
            for node in 0..kernel.node_count {
                let start = bounds.at(&kernel, node);
                for edge in
                    kernel.edge_offsets[node] as usize..kernel.edge_offsets[node + 1] as usize
                {
                    let t = kernel.active_edge_time_units()[edge];
                    if t == cch::INF_WEIGHT {
                        continue;
                    }
                    let d = f64::from(kernel.edge_distance_units[edge]);
                    let next = bounds.at(&kernel, kernel.edge_targets[edge] as usize);
                    for extra in [0., 1., 5000., 100_000., 1e6] {
                        let available = f64::from(next.distance) + extra;
                        assert!(
                            start.estimate(d + available)
                                <= f64::from(t) + next.estimate(available)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn hierarchy_bounds_equal_reverse_searches() {
        let mut kernel = grid();
        let input = DriveQueryInput {
            origin_nodes: vec![0],
            origin_snap_meters: vec![0.],
            target_nodes: vec![899, 870, 450],
            target_snap_meters: vec![0., 12.5, 40.],
            maximum_distance_meters: 1e6,
            traffic: None,
            origin_snap_seconds: None,
            target_snap_seconds: Some(vec![0., 30., 7.]),
        };
        let seeds = |distance: bool| -> Vec<(u32, u32)> {
            (0..input.target_nodes.len())
                .map(|i| {
                    let seconds = input.target_snap_seconds.as_ref().map(|s| s[i]);
                    let (d, t) = snap_units(input.target_snap_meters[i], seconds, "test").unwrap();
                    (input.target_nodes[i], if distance { d } else { t } as u32)
                })
                .collect()
        };
        let edges = u32::try_from(kernel.edge_targets.len()).unwrap();
        // Separate the changing speed metric from the open-road distance metric.
        let traffic = DriveTrafficInput {
            snapshot_key: "closures".into(),
            edge_indices: (0..edges).step_by(5).collect(),
            edge_time_units: (0..edges)
                .step_by(5)
                .map(|edge| {
                    if edge % 3 == 0 {
                        cch::INF_WEIGHT
                    } else {
                        9_000
                    }
                })
                .collect(),
        };
        let speed_only = DriveTrafficInput {
            snapshot_key: "slow".into(),
            edge_indices: vec![0, 0],
            edge_time_units: vec![cch::INF_WEIGHT, 12_000], // Last edit reopens the road.
        };
        let different_closure = DriveTrafficInput {
            snapshot_key: "changed".into(),
            edge_indices: vec![1],
            edge_time_units: vec![cch::INF_WEIGHT],
        };
        let bits = |values: &[f64]| values.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        for (snapshot, has_closures) in [
            (None, false),
            (Some(&traffic), true),
            (Some(&different_closure), true),
            (Some(&speed_only), false),
            (None, false),
        ] {
            kernel.configure_traffic(snapshot).unwrap();
            assert!(kernel.open_distance_metric.is_none());
            for (time_limit, distance_limit) in [(1e9, 1e9), (25_000., 150_000.)] {
                let mut targets = remaining::Exits::default();
                for ((node, time), (_, distance)) in seeds(false).into_iter().zip(seeds(true)) {
                    targets
                        .entry(node)
                        .or_default()
                        .push((time as f64, distance as f64));
                }
                kernel.prepare_open_distance();
                let mut bounds = Bounds::new(&kernel, &targets);
                let mut time = vec![f64::INFINITY; kernel.node_count];
                let mut distance = time.clone();
                let bounded = |value: u32, limit: f64| {
                    if value < cch::INF_WEIGHT && f64::from(value) <= limit {
                        f64::from(value)
                    } else {
                        f64::INFINITY
                    }
                };
                for i in (0..kernel.node_count).rev().chain(0..kernel.node_count) {
                    let cost = bounds.at(&kernel, i);
                    time[i] = bounded(cost.time, time_limit);
                    distance[i] = bounded(cost.distance, distance_limit);
                }
                assert_eq!(kernel.open_distance_metric.is_some(), has_closures);
                // Every node reaches a target; the limited searches stop inside the grid.
                let unreached = |values: &[f64]| values.iter().any(|v| v.is_infinite());
                assert_eq!(unreached(&time), time_limit < 1e9);
                assert_eq!(unreached(&distance), distance_limit < 1e9);
                let reverse_time = kernel.reverse_bounds(&seeds(false), time_limit, false);
                let reverse_distance = kernel.reverse_bounds(&seeds(true), distance_limit, true);
                assert_eq!(bits(&time), bits(&reverse_time));
                assert_eq!(bits(&distance), bits(&reverse_distance));
            }
        }
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn repeated_keys_reset_and_decreasing_insertions_preserve_order() {
        let mut front = Frontier::new();
        let mut reference = std::collections::BinaryHeap::new();
        for pass in 0..3 {
            for i in 0..1024 {
                let w = if pass == 0 { i % 3 } else { (i * 107) % 237 };
                let key = (w as f64) * 0.125 + if i % 101 == 5 { 1e13 } else { 0. };
                front.push(MinEntry { item: i, key });
                reference.push(std::cmp::Reverse((key.to_bits(), i)));
                if i % 2 == 1 {
                    let q = front.pop().unwrap();
                    assert_eq!(reference.pop().unwrap().0, (q.key.to_bits(), q.item));
                }
            }
            if pass != 1 {
                while let Some(std::cmp::Reverse(expected)) = reference.pop() {
                    let q = front.pop().unwrap();
                    assert_eq!(expected, (q.key.to_bits(), q.item));
                }
                assert!(front.pop().is_none());
            }
            reference.clear();
            front.clear();
        }
    }
}
