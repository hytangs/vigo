//! Time and distance constrained street intervals, including partial edges.
use super::*;
use cch::paged::PagedVec;
use std::ops::Range;

/// Large surfaces rasterize disjoint segment ranges on up to this many threads.
const RASTER_PARTS: usize = 4;
/// Fewer segments per part than this rasterize faster on one grid.
const RASTER_PART_SEGMENTS: usize = 4096;
#[path = "street_surface_reuse.rs"]
mod reuse;
pub(crate) use reuse::SurfaceReuseCache;

#[derive(Clone, Copy)]
pub(super) struct Segment {
    pub(super) edge: usize,
    pub(super) from_node: u32,
    pub(super) start: f64,
    pub(super) end: f64,
    pub(super) start_minutes: f64,
    pub(super) end_minutes: f64,
    pub(super) end_walk_m: f64,
    pub(super) seed: u32,
}

impl Segment {
    fn at(self, fraction: f64) -> f64 {
        self.start_minutes
            + (self.end_minutes - self.start_minutes) * (fraction - self.start)
                / (self.end - self.start)
    }

    #[inline(always)]
    fn coordinate<const ENDPOINTS: bool>(
        self,
        graph: &StreetGraph<'_, ENDPOINTS>,
        fraction: f64,
    ) -> [f64; 2] {
        if !ENDPOINTS {
            let a = self.from_node as usize;
            let b = graph.edge_targets[self.edge] as usize;
            return [
                graph.node_lons[a] + fraction * (graph.node_lons[b] - graph.node_lons[a]),
                graph.node_lats[a] + fraction * (graph.node_lats[b] - graph.node_lats[a]),
            ];
        }
        let a = graph.coordinate(self.from_node);
        let b = graph.coordinate(graph.target(self.edge));
        [
            a[0] + fraction * (b[0] - a[0]),
            a[1] + fraction * (b[1] - a[1]),
        ]
    }

    fn surface_cost(self, input: &StreetSurfaceInput) -> f64 {
        if input.independent_terminal_walk {
            input.seed_durations_minutes[self.seed as usize]
        } else {
            self.at(0.0)
        }
    }
}

struct Candidate {
    segment: Segment,
    next: u32,
}

pub(super) struct Profiles {
    heads: PagedVec<u32>,
    records: SurfaceRecords<Candidate>,
    free: Vec<u32>,
    edges: Vec<u32>,
}

impl Profiles {
    pub(super) fn new(edges: usize) -> Self {
        Self {
            heads: PagedVec::new(edges, u32::MAX),
            records: SurfaceRecords::new(),
            free: Vec::new(),
            edges: Vec::new(),
        }
    }

    /// Whether a street has records of its own.
    #[inline(always)]
    pub(super) fn has(&self, edge: usize) -> bool {
        self.heads[edge] != u32::MAX
    }

    pub(super) fn push(&mut self, segment: Segment, input: &StreetSurfaceInput) {
        let dominates = |a: Segment, b: Segment| {
            a.start <= b.start
                && a.end >= b.end
                && (a.surface_cost(input) < b.surface_cost(input) - DURATION_EPSILON_MINUTES
                    || (a.surface_cost(input) - b.surface_cost(input)).abs()
                        <= DURATION_EPSILON_MINUTES
                        && a.at(0.0) <= b.at(0.0) + DURATION_EPSILON_MINUTES)
        };
        let mut i = self.heads[segment.edge];
        let first_on_edge = i == u32::MAX;
        while i != u32::MAX {
            let record = &self.records[i as usize];
            if dominates(record.segment, segment) {
                return;
            }
            i = record.next;
        }
        let mut i = self.heads[segment.edge];
        let mut previous: Option<usize> = None;
        while i != u32::MAX {
            let record = &self.records[i as usize];
            let next = record.next;
            if dominates(segment, record.segment) {
                if let Some(previous) = previous {
                    self.records[previous].next = next;
                } else {
                    self.heads[segment.edge] = next;
                }
                self.free.push(i);
            } else {
                previous = Some(i as usize);
            }
            i = next;
        }
        let next = self.heads[segment.edge];
        if first_on_edge {
            self.edges.push(segment.edge as u32);
        }
        // No queue references edge candidates. Reuse retired records in place
        // instead of retaining their geometry for the rest of the query.
        let candidate = Candidate { segment, next };
        let index = if let Some(index) = self.free.pop() {
            self.records[index as usize] = candidate;
            index
        } else {
            let index = self.records.len() as u32;
            self.records.push(candidate);
            index
        };
        self.heads[segment.edge] = index;
    }

    /// The best interval at every point of the recorded streets, in edge
    /// order. This releases the records.
    fn envelope<const ENDPOINTS: bool>(
        &mut self,
        graph: &StreetGraph<'_, ENDPOINTS>,
        input: &StreetSurfaceInput,
    ) -> SurfaceRecords<Segment> {
        // Edge IDs are sorted once before retention and materialization.
        let mut result = SurfaceRecords::<Segment>::new();
        let mut group = Vec::new();
        let mut cuts = Vec::new();
        for &edge in &self.edges {
            group.clear();
            let mut index = self.heads[edge as usize];
            let first = &self.records[index as usize];
            if first.next == u32::MAX {
                result.push(first.segment);
                continue;
            }
            while index != u32::MAX {
                let record = &self.records[index as usize];
                group.push(record.segment);
                index = record.next;
            }
            // Restore insertion order for exact ties in the stable sort.
            group.reverse();
            group.sort_by(|a, b| {
                a.start
                    .total_cmp(&b.start)
                    .then_with(|| a.seed.cmp(&b.seed))
            });
            cuts.clear();
            cuts.extend(group.iter().flat_map(|r| [r.start, r.end]));
            cuts.sort_by(f64::total_cmp);
            cuts.dedup();
            for pair in cuts.windows(2) {
                let [start, end] = [pair[0], pair[1]];
                if end <= start {
                    continue;
                }
                let middle = (start + end) / 2.0;
                let best = group
                    .iter()
                    .filter(|r| r.start <= middle && r.end >= middle)
                    .min_by(|a, b| {
                        a.surface_cost(input)
                            .total_cmp(&b.surface_cost(input))
                            .then_with(|| a.at(middle).total_cmp(&b.at(middle)))
                            .then_with(|| a.end_walk_m.total_cmp(&b.end_walk_m))
                            .then_with(|| a.seed.cmp(&b.seed))
                    });
                let Some(best) = best else {
                    continue;
                };
                let clipped = Segment {
                    start,
                    end,
                    start_minutes: best.at(start),
                    end_minutes: best.at(end),
                    end_walk_m: best.end_walk_m - (best.end - end) * graph.distance(best.edge),
                    ..*best
                };
                if let Some(previous) = result.last_mut()
                    && previous.edge == clipped.edge
                    && previous.seed == clipped.seed
                    && previous.end == clipped.start
                    && (previous.end_minutes - clipped.start_minutes).abs()
                        < DURATION_EPSILON_MINUTES
                {
                    previous.end = clipped.end;
                    previous.end_minutes = clipped.end_minutes;
                    previous.end_walk_m = clipped.end_walk_m;
                } else {
                    result.push(clipped);
                }
            }
        }
        self.records = SurfaceRecords::new();
        self.free = Vec::new();
        result
    }
}

#[allow(clippy::too_many_arguments)]
fn reachable_segment<const ENDPOINTS: bool>(
    graph: &StreetGraph<'_, ENDPOINTS>,
    input: &StreetSurfaceInput,
    edge: usize,
    from_node: u32,
    start: f64,
    start_minutes: f64,
    start_walk_m: f64,
    seed: u32,
) -> Option<Segment> {
    let minutes_per_meter = 60.0 / (input.walk_speed_kph * 1000.0);
    let maximum_minutes = if input.independent_terminal_walk {
        (input.seed_durations_minutes[seed as usize] + input.maximum_walk_m * minutes_per_meter)
            .min(input.maximum_duration_minutes)
    } else {
        input.maximum_duration_minutes
    };
    let remaining = (input.maximum_walk_m - start_walk_m)
        .min((maximum_minutes - start_minutes) / minutes_per_meter);
    let length = graph.distance(edge);
    if remaining <= DISTANCE_EPSILON_M || start >= 1.0 {
        return None;
    }
    let end = if length > 0.0 {
        (start + remaining / length).min(1.0)
    } else {
        1.0
    };
    let distance = (end - start) * length;
    Some(Segment {
        edge,
        from_node,
        start,
        end,
        start_minutes,
        end_minutes: start_minutes + distance * minutes_per_meter,
        end_walk_m: start_walk_m + distance,
        seed,
    })
}

/// One output grid, with the cell around the node whose streets are drawn.
struct Grid<'a> {
    values: &'a mut [f64],
    bounds: &'a [f64],
    width: usize,
    height: usize,
    cell: usize,
    /// Inside of that cell; empty when the node is on its edge or off the grid.
    inside: [f64; 4],
}

impl<'a> Grid<'a> {
    fn new(values: &'a mut [f64], bounds: &'a [f64], width: usize, height: usize) -> Self {
        Self {
            values,
            bounds,
            width,
            height,
            cell: 0,
            inside: Self::NOWHERE,
        }
    }

    const NOWHERE: [f64; 4] = [f64::INFINITY; 4];

    fn enter(&mut self, [longitude, latitude]: [f64; 2]) {
        self.inside = Self::NOWHERE;
        let [west, south, east, north] = *self.bounds else {
            return;
        };
        let size = [
            (east - west) / self.width as f64,
            (north - south) / self.height as f64,
        ];
        let column = ((longitude - west) / size[0]).floor();
        let row = ((north - latitude) / size[1]).floor();
        // The margin is far wider than any rounding of a position in cells,
        // unless cells are too small for coordinates to tell apart.
        if size[0] < 1e-6
            || size[1] < 1e-6
            || !(0.0..self.width as f64).contains(&column)
            || !(0.0..self.height as f64).contains(&row)
        {
            return;
        }
        let margin = 1e-6;
        self.cell = row as usize * self.width + column as usize;
        self.inside = [
            west + (column + margin) * size[0],
            north - (row + 1.0 - margin) * size[1],
            west + (column + 1.0 - margin) * size[0],
            north - (row + margin) * size[1],
        ];
        if !self.contains([longitude, latitude]) {
            self.inside = Self::NOWHERE;
        }
    }

    #[inline(always)]
    fn contains(&self, [longitude, latitude]: [f64; 2]) -> bool {
        let [west, south, east, north] = self.inside;
        longitude >= west && longitude <= east && latitude >= south && latitude <= north
    }

    fn draw(&mut self, edge: RasterSurfaceEdge, fractions: &mut Vec<f64>) {
        rasterize_surface_edge_scratch(
            self.values,
            self.bounds,
            self.width,
            self.height,
            edge,
            fractions,
        );
    }

    fn visit(&mut self, cell: usize, minutes: f64) {
        self.values[cell] = self.values[cell].min(minutes);
    }
}

fn raster_edge<const ENDPOINTS: bool>(
    graph: &StreetGraph<'_, ENDPOINTS>,
    input: &StreetSurfaceInput,
    segment: Segment,
) -> RasterSurfaceEdge {
    let from = segment.coordinate(graph, segment.start);
    let to = segment.coordinate(graph, segment.end);
    RasterSurfaceEdge {
        from_longitude: from[0],
        from_latitude: from[1],
        to_longitude: to[0],
        to_latitude: to[1],
        from_duration_minutes: segment.start_minutes,
        edge_duration_minutes: segment.end_minutes - segment.start_minutes,
        maximum_duration_minutes: input.maximum_duration_minutes,
        constant_duration_minutes: input
            .independent_terminal_walk
            .then(|| input.seed_durations_minutes[segment.seed as usize]),
    }
}

/// Walk every street the queued labels can reach. With `whole_streets`, a
/// street its first settled label walks whole is derived from that label;
/// without it, every street is recorded.
#[allow(clippy::too_many_arguments)]
fn walk_streets<const ENDPOINTS: bool>(
    graph: &StreetGraph<'_, ENDPOINTS>,
    components: &[i32],
    input: &StreetSurfaceInput,
    limits: SurfaceLimits,
    whole_streets: bool,
    can_reach_grid: impl Fn(u32, f64) -> bool,
    reached: &mut Reached,
    queue: &mut SurfaceQueue,
    diagnostics: &mut SearchDiagnostics,
) {
    while let Some(entry) = queue.pop() {
        let current = reached.labels[entry.label_index];
        if !current.active() || !can_reach_grid(current.node, current.walk_distance_m) {
            continue;
        }
        diagnostics.settled_labels = diagnostics.settled_labels.saturating_add(1);
        let node = current.node as usize;
        let public_edges = if !ENDPOINTS || node < graph.node_lats.len() {
            graph.edge_offsets[node] as usize..graph.edge_offsets[node + 1] as usize
        } else {
            0..0
        };
        diagnostics.relaxed_edges = diagnostics
            .relaxed_edges
            .saturating_add(public_edges.len() as u32);
        let walked_on = |target: u32, duration_minutes: f64, walk_distance_m: f64| SurfaceLabel {
            node: target,
            from_node: current.node,
            seed_index: current.seed_index,
            frontier_next: u32::MAX,
            duration_minutes,
            walk_distance_m,
        };
        let remaining_m = (input.maximum_walk_m - current.walk_distance_m).min(
            (input.maximum_duration_minutes - current.duration_minutes) / limits.minutes_per_meter,
        );
        let lengths = &graph.edge_distances_m[public_edges.clone()];
        let state = reached.nodes.get_mut(current.node);
        let whole = if state.first().is_some() {
            state.whole()
        } else {
            let whole = whole_streets
                && !input.independent_terminal_walk
                && !lengths.is_empty()
                && remaining_m > DISTANCE_EPSILON_M
                && lengths.iter().all(|&length| remaining_m >= length);
            state.settle(entry.label_index as u32, current.walk_distance_m, whole);
            if whole {
                reached.derived += lengths.len();
                if state.recorded() {
                    // A seed on one of these streets competes with this label.
                    for edge in public_edges.clone() {
                        if reached.recorded.has(edge)
                            && let Some(segment) = reachable_segment(
                                graph,
                                input,
                                edge,
                                current.node,
                                0.0,
                                current.duration_minutes,
                                current.walk_distance_m,
                                current.seed_index,
                            )
                        {
                            reached.recorded.push(segment, input);
                            reached.derived -= 1;
                        }
                    }
                }
            }
            whole
        };
        if whole {
            if remaining_m <= DISTANCE_EPSILON_M {
                continue;
            }
            for (edge, &length) in public_edges.zip(lengths) {
                let target = graph.edge_targets[edge];
                // Walking straight back is covered by the label this one came
                // from. A meter outweighs every tolerance in that comparison.
                if remaining_m < length || target == current.from_node && length >= 1.0 {
                    continue;
                }
                if push_surface_label(
                    &mut reached.nodes,
                    &mut reached.labels,
                    queue,
                    &input.seed_durations_minutes,
                    limits,
                    walked_on(
                        target,
                        current.duration_minutes + length * limits.minutes_per_meter,
                        current.walk_distance_m + length,
                    ),
                ) {
                    diagnostics.retained_labels = diagnostics.retained_labels.saturating_add(1);
                }
            }
        } else {
            for edge in public_edges {
                if let Some(segment) = reachable_segment(
                    graph,
                    input,
                    edge,
                    current.node,
                    0.0,
                    current.duration_minutes,
                    current.walk_distance_m,
                    current.seed_index,
                ) {
                    reached.record(segment, input);
                    if segment.end == 1.0
                        && push_surface_label(
                            &mut reached.nodes,
                            &mut reached.labels,
                            queue,
                            &input.seed_durations_minutes,
                            limits,
                            walked_on(graph.target(edge), segment.end_minutes, segment.end_walk_m),
                        )
                    {
                        diagnostics.retained_labels = diagnostics.retained_labels.saturating_add(1);
                    }
                }
            }
        }
        if ENDPOINTS && let Some(terminal) = graph.terminal {
            for (target, edge) in terminal.surface_neighbors(current.node) {
                diagnostics.relaxed_edges = diagnostics.relaxed_edges.saturating_add(1);
                if let Some(segment) = reachable_segment(
                    graph,
                    input,
                    graph.edge_targets.len() + edge,
                    current.node,
                    0.0,
                    current.duration_minutes,
                    current.walk_distance_m,
                    current.seed_index,
                ) {
                    reached.record(segment, input);
                    // A destination can enter private streets and interior
                    // public islands, but cannot reenter the public middle.
                    if segment.end == 1.0
                        && !terminal.is_boundary(components, target)
                        && push_surface_label(
                            &mut reached.nodes,
                            &mut reached.labels,
                            queue,
                            &input.seed_durations_minutes,
                            limits,
                            walked_on(target, segment.end_minutes, segment.end_walk_m),
                        )
                    {
                        diagnostics.retained_labels = diagnostics.retained_labels.saturating_add(1);
                    }
                }
            }
        }
    }
}

pub(crate) fn compute(
    snapshot: &Snapshot,
    reciprocal_edge_flags: &[u8],
    snaps: &mut SurfaceSnapCache,
    reuse: &mut SurfaceReuseCache,
    terminal: Option<&TerminalAccessGraph>,
    endpoint_seeds: Option<&[bool]>,
    request: SurfaceRequest,
) -> napi::Result<StreetSurfaceResult> {
    // Backwards, private streets only lead the destination to its public
    // exits; the surface itself covers public streets.
    let compute = if terminal.is_some() && request.input.reverse_direction != Some(true) {
        compute_graph::<true>
    } else {
        compute_graph::<false>
    };
    compute(
        snapshot,
        reciprocal_edge_flags,
        snaps,
        reuse,
        terminal,
        terminal.and(endpoint_seeds),
        request,
    )
}

fn compute_graph<const ENDPOINTS: bool>(
    snapshot: &Snapshot,
    reciprocal_edge_flags: &[u8],
    snaps: &mut SurfaceSnapCache,
    reuse: &mut SurfaceReuseCache,
    terminal: Option<&TerminalAccessGraph>,
    endpoint_seeds: Option<&[bool]>,
    SurfaceRequest { input, map_only }: SurfaceRequest,
) -> napi::Result<StreetSurfaceResult> {
    let started = Instant::now();
    if !matches!(
        input.surface_reuse.as_deref(),
        None | Some("baseline" | "scenario")
    ) {
        return Err(Error::from_reason("Unknown street surface reuse mode."));
    }
    if input.bounds.len() != 4
        || input.bounds.iter().any(|v| !v.is_finite())
        || input.bounds[0] >= input.bounds[2]
        || input.bounds[1] >= input.bounds[3]
        || input.width == 0
        || input.height == 0
        || input.width > 1024
        || input.height > 1024
    {
        return Err(Error::from_reason(
            "Rust street surface requires valid bounds and a raster no larger than 1024 by 1024.",
        ));
    }
    validate_common_limits(
        input.maximum_walk_m,
        input.walk_speed_kph,
        input.maximum_duration_minutes,
    )?;
    validate_coordinate_pairs(
        &input.seed_coordinates,
        input.seed_durations_minutes.len(),
        "surface seed",
    )?;
    if input
        .seed_durations_minutes
        .iter()
        .any(|d| !d.is_finite() || *d < 0.0)
        || input.seed_walk_distances_m.as_ref().is_some_and(|v| {
            v.len() != input.seed_durations_minutes.len()
                || v.iter().any(|d| !d.is_finite() || *d < 0.0)
        })
    {
        return Err(Error::from_reason(
            "Street surface seed durations or walking distances are inconsistent.",
        ));
    }
    let reverse = input.reverse_direction == Some(true);
    let mut graph = if reverse {
        StreetGraph::<ENDPOINTS>::reversed(snapshot)?
    } else {
        StreetGraph::<ENDPOINTS>::open(snapshot)?
    };
    if ENDPOINTS {
        graph.terminal = terminal;
    }
    let reverse_edge_indices = if reverse {
        snapshot.u32_array("reverseEdgeIndices")?
    } else {
        &[]
    };
    let components = if ENDPOINTS {
        snapshot.i32_array("componentByNode")?
    } else {
        &[]
    };
    let (width, height) = (input.width as usize, input.height as usize);
    // Fixed rasters need only paths that can still enter the rectangle.
    // Derive displacement bounds from actual stored lengths, including short
    // synthetic edges. Coordinate displacement is subadditive along a path.
    let clip =
        !input.expand_bounds_to_reached_edges && !input.include_nodes && !input.include_edges;
    let extent = if clip {
        *snaps.extent_per_meter.get_or_insert_with(Box::default)[usize::from(ENDPOINTS)]
            .get_or_insert_with(|| {
                let mut extent = [0f64; 2];
                let mut include = |a: [f64; 2], b: [f64; 2], distance: f64| {
                    for axis in 0..2 {
                        let delta = (a[axis] - b[axis]).abs();
                        if delta > 0. {
                            extent[axis] = extent[axis].max(if distance > 0. {
                                delta / distance
                            } else {
                                f64::INFINITY
                            });
                        }
                    }
                };
                for node in 0..graph.node_count() {
                    let a = graph.coordinate(node as u32);
                    if node < graph.node_lats.len() {
                        for edge in graph.edge_offsets[node]..graph.edge_offsets[node + 1] {
                            include(
                                a,
                                graph.coordinate(graph.target(edge as usize)),
                                graph.distance(edge as usize),
                            );
                        }
                    }
                    if ENDPOINTS && let Some(terminal) = graph.terminal {
                        for (target, edge) in terminal.surface_neighbors(node as u32) {
                            include(
                                a,
                                graph.coordinate(target),
                                terminal.surface_edge_distance(edge),
                            );
                        }
                    }
                }
                extent
            })
    } else {
        [f64::INFINITY; 2]
    };
    let can_reach_grid = |node: u32, walked: f64| {
        if !clip {
            return true;
        }
        let p = graph.coordinate(node);
        // Keep a coordinate margin for raster boundary roundoff and inflate
        // the walk budget for accumulated distance roundoff.
        let remaining = (input.maximum_walk_m - walked).max(0.) + DISTANCE_EPSILON_M;
        (0..2).all(|axis| {
            let margin = extent[axis] * remaining * (1. + 1e-9) + 1e-7;
            p[axis] >= input.bounds[axis] - margin && p[axis] <= input.bounds[axis + 2] + margin
        })
    };
    if input.surface_reuse.as_deref() == Some("baseline") {
        reuse.clear();
    }
    let mut reached = Reached::new(graph.node_count(), graph.edge_count());
    let mut queue = SurfaceQueue::new();
    let mut diagnostics = SearchDiagnostics::default();
    let minutes_per_meter = 60.0 / (input.walk_speed_kph * 1000.0);
    let limits = SurfaceLimits {
        maximum_walk_m: input.maximum_walk_m,
        maximum_duration_minutes: input.maximum_duration_minutes,
        minutes_per_meter,
        independent_terminal_walk: input.independent_terminal_walk,
    };
    let mut workspace = SnapWorkspace::default();
    let restored = if input.surface_reuse.as_deref() == Some("scenario") {
        reuse.restore(&input, endpoint_seeds, &graph, &mut reached)
    } else {
        None
    };
    let reused_labels = restored.as_ref().map_or(0, |(_, count)| *count);
    // Seed all labels before propagation. Dominance compares both arrival and
    // walking distance, so a later seed with more walking left remains eligible.
    for seed in 0..input.seed_durations_minutes.len() {
        if restored.as_ref().is_some_and(|(skip, _)| skip[seed]) {
            continue;
        }
        let initial = input
            .seed_walk_distances_m
            .as_ref()
            .map_or(0.0, |d| d[seed]);
        let arrival = input.seed_durations_minutes[seed];
        let (mut sources, mut projection) = snaps.attach(
            snapshot,
            reciprocal_edge_flags,
            &mut workspace,
            input.seed_coordinates[seed * 2],
            input.seed_coordinates[seed * 2 + 1],
        )?;
        let mut snapped = false;
        if reverse
            && endpoint_seeds.is_none_or(|flags| flags[seed])
            && let Some(terminal) = terminal
            && let Some(attachment) = terminal.attach(
                snapshot,
                &sources,
                input.seed_coordinates[seed * 2],
                input.seed_coordinates[seed * 2 + 1],
                (input.maximum_walk_m - initial).max(0.0),
                true,
            )?
        {
            // A destination behind private streets is entered from their
            // public exits, at the private walk to it.
            projection = None;
            sources = attachment.original_snaps.clone();
            sources.extend_from_slice(&attachment.boundary_snaps);
            sources.retain(|snap| (snap.node as usize) < graph.node_lats.len());
            sources.sort_by(|a, b| {
                a.node
                    .cmp(&b.node)
                    .then_with(|| a.distance_m.total_cmp(&b.distance_m))
            });
            sources.dedup_by_key(|s| s.node);
        }
        if ENDPOINTS
            && endpoint_seeds.is_none_or(|flags| flags[seed])
            && let Some(terminal) = terminal
            && let Some(attachment) = terminal.attach(
                snapshot,
                &sources,
                input.seed_coordinates[seed * 2],
                input.seed_coordinates[seed * 2 + 1],
                (input.maximum_walk_m - initial).max(0.0),
                false,
            )?
        {
            if sources.len() != attachment.original_snaps.len()
                || !sources
                    .iter()
                    .zip(&attachment.original_snaps)
                    .all(|(a, b)| a.node == b.node && a.distance_m == b.distance_m)
            {
                projection = None;
            }
            for (edge, node, fraction, offset) in terminal.surface_projections(
                snapshot,
                &attachment.original_snaps,
                [
                    input.seed_coordinates[seed * 2],
                    input.seed_coordinates[seed * 2 + 1],
                ],
            )? {
                if let Some(segment) = reachable_segment(
                    &graph,
                    &input,
                    graph.edge_targets.len() + edge,
                    node,
                    fraction,
                    arrival + offset * minutes_per_meter,
                    initial + offset,
                    seed as u32,
                ) {
                    reached.record(segment, &input);
                    snapped = true;
                }
            }
            // Only the journey origin can leave its internal region. Those
            // exits enter ordinary public propagation with the full walk cost.
            sources = attachment.original_snaps.clone();
            sources.extend_from_slice(&attachment.boundary_snaps);
            sources.sort_by(|a, b| {
                a.node
                    .cmp(&b.node)
                    .then_with(|| a.distance_m.total_cmp(&b.distance_m))
            });
            sources.dedup_by_key(|s| s.node);
        }
        if let Some(p) = projection {
            let start_minutes = arrival + p.projection_distance_m * minutes_per_meter;
            let start_walk = initial + p.projection_distance_m;
            let streets = &graph;
            let edges_between = move |from: u32, to: u32| {
                (streets.edge_offsets[from as usize] as usize
                    ..streets.edge_offsets[from as usize + 1] as usize)
                    .filter(move |&e| streets.target(e) == to)
            };
            let shortest = |from: u32, to: u32| {
                edges_between(from, to)
                    .min_by(|&a, &b| streets.distance(a).total_cmp(&streets.distance(b)))
            };
            // The seed lies on the projected edge and on its reciprocal.
            // Backwards, the projected edge leaves its right node.
            let (first, second) = if reverse {
                (
                    edges_between(p.right.node, p.left.node)
                        .find(|&e| reverse_edge_indices[e] as usize == p.edge_index)
                        .map(|e| (e, p.right.node, 1.0 - p.fraction)),
                    shortest(p.left.node, p.right.node).map(|e| (e, p.left.node, p.fraction)),
                )
            } else {
                (
                    Some((p.edge_index, p.left.node, p.fraction)),
                    shortest(p.right.node, p.left.node)
                        .map(|e| (e, p.right.node, 1.0 - p.fraction)),
                )
            };
            for (edge, node, fraction) in first.into_iter().chain(second) {
                if let Some(segment) = reachable_segment(
                    &graph,
                    &input,
                    edge,
                    node,
                    fraction,
                    start_minutes,
                    start_walk,
                    seed as u32,
                ) {
                    reached.record(segment, &input);
                    snapped = true;
                }
            }
        }
        for snap in sources {
            let retained = push_surface_label(
                &mut reached.nodes,
                &mut reached.labels,
                &mut queue,
                &input.seed_durations_minutes,
                limits,
                SurfaceLabel {
                    node: snap.node,
                    from_node: u32::MAX,
                    seed_index: seed as u32,
                    frontier_next: u32::MAX,
                    duration_minutes: arrival + snap.distance_m * minutes_per_meter,
                    walk_distance_m: initial + snap.distance_m,
                },
            );
            if retained {
                snapped = true;
                diagnostics.retained_labels = diagnostics.retained_labels.saturating_add(1);
            }
        }
        if snapped {
            diagnostics.snapped_seeds = diagnostics.snapped_seeds.saturating_add(1);
        }
    }
    let seed_ns = started.elapsed().as_nanos() as f64;
    let propagation_started = Instant::now();
    walk_streets(
        &graph,
        components,
        &input,
        limits,
        true,
        can_reach_grid,
        &mut reached,
        &mut queue,
        &mut diagnostics,
    );
    let propagation_ns = propagation_started.elapsed().as_nanos() as f64;
    drop(queue);
    drop(workspace);
    // Sorting IDs improves reference locality without moving candidate geometry.
    let order_started = Instant::now();
    reached.recorded.edges.sort_unstable();
    let order_ns = order_started.elapsed().as_nanos() as f64;
    let mut reference_build_ns = 0.0;
    if input.surface_reuse.as_deref() == Some("baseline") {
        let reference_started = Instant::now();
        reuse.remember(&input, endpoint_seeds, &graph, &reached);
        reference_build_ns += reference_started.elapsed().as_nanos() as f64;
    }
    let envelope_started = Instant::now();
    let recorded = reached.recorded.envelope(&graph, &input);
    let envelope_ns = order_ns + envelope_started.elapsed().as_nanos() as f64;
    let raster_started = Instant::now();
    // Reached streets are derived in edge order wherever they are needed
    // instead of being held at once.
    let pages = reached.nodes.pages();
    let segment_count = reached.derived + recorded.len();
    let segments = |pages: Range<usize>| {
        let first_edge = |page: usize| {
            if page == reached.nodes.pages() {
                usize::MAX
            } else {
                let node = ReachedNodes::page_start(page).min(graph.node_lats.len());
                graph.edge_offsets[node] as usize
            }
        };
        let from = recorded.partition_point(|s| s.edge < first_edge(pages.start));
        let to = recorded.partition_point(|s| s.edge < first_edge(pages.end));
        reached.streets(
            &graph,
            minutes_per_meter,
            pages,
            (from..to).map(|index| recorded[index]),
        )
    };
    let mut reached_edge_count = 0_u32;
    let mut last_edge = None;
    let mut seen = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    let mut include = |p: [f64; 2]| {
        seen[0] = seen[0].min(p[0]);
        seen[1] = seen[1].min(p[1]);
        seen[2] = seen[2].max(p[0]);
        seen[3] = seen[3].max(p[1]);
    };
    let reached_edge_length_m = segments(0..pages)
        .map(|s| {
            reached_edge_count += u32::from(last_edge != Some(s.edge));
            last_edge = Some(s.edge);
            if input.expand_bounds_to_reached_edges {
                include(s.coordinate(&graph, s.start));
                include(s.coordinate(&graph, s.end));
            }
            (s.end - s.start) * graph.distance(s.edge)
        })
        .sum();
    let mut full_bounds = input.bounds.clone();
    if input.expand_bounds_to_reached_edges {
        if let Some(p) = input.seed_coordinates.as_chunks::<2>().0.first() {
            include(*p);
        }
        // Streets left whole already include their start.
        for (id, node) in reached.nodes.iter(0..pages) {
            if node.frontier != u32::MAX && !node.whole() {
                include(graph.coordinate(id));
            }
        }
        let mut bounds = seen;
        if bounds.iter().all(|v| v.is_finite()) {
            if bounds[0] == bounds[2] {
                bounds[0] -= 1e-7;
                bounds[2] += 1e-7;
            }
            if bounds[1] == bounds[3] {
                bounds[1] -= 1e-7;
                bounds[3] += 1e-7;
            }
            full_bounds = bounds.to_vec();
        }
    }
    // Under monotone seed improvements every baseline value remains a valid
    // upper bound. Allocate only the grids we will actually use.
    let cached_raster = restored
        .as_ref()
        .and_then(|_| reuse.raster(&input, &full_bounds));
    let reused_raster = cached_raster.is_some();
    let primary_bounds = if map_only {
        &full_bounds
    } else {
        &input.bounds
    };
    let empty_grids = || {
        let grid = || vec![f64::INFINITY; width * height];
        (
            grid(),
            (input.expand_bounds_to_reached_edges && !map_only).then(grid),
        )
    };
    let (mut values, mut full_values) = cached_raster.unwrap_or_else(empty_grids);
    let rasterize = |values: &mut [f64], full: Option<&mut [f64]>, pages: Range<usize>| {
        let mut fractions = Vec::with_capacity(8);
        let mut grids = [
            Some(Grid::new(values, primary_bounds, width, height)),
            full.map(|full| Grid::new(full, &full_bounds, width, height)),
        ];
        let mut node = u32::MAX;
        for segment in segments(pages.clone()) {
            if reused_raster
                && restored
                    .as_ref()
                    .is_some_and(|(skip, _)| skip[segment.seed as usize])
            {
                continue;
            }
            if segment.from_node != node {
                node = segment.from_node;
                let at = graph.coordinate(node);
                grids.iter_mut().flatten().for_each(|grid| grid.enter(at));
            }
            // Most streets end in the cell they start in, where walking them
            // whole is earliest at their start.
            let end =
                (segment.start == 0.0 && segment.end == 1.0 && !input.independent_terminal_walk)
                    .then(|| graph.coordinate(graph.target(segment.edge)));
            for grid in grids.iter_mut().flatten() {
                if end.is_some_and(|end| grid.contains(end)) {
                    grid.visit(grid.cell, segment.start_minutes);
                } else {
                    grid.draw(raster_edge(&graph, &input, segment), &mut fractions);
                }
            }
        }
        for (id, node) in reached.nodes.iter(pages) {
            // Streets left whole start at this node at its earliest time.
            // Labels restored from a reference may be earlier still.
            if node.frontier == u32::MAX || node.whole() && restored.is_none() {
                continue;
            }
            let [lon, lat] = graph.coordinate(id);
            let cells = grids
                .each_ref()
                .map(|grid| raster_cell(grid.as_ref()?.bounds, width, height, lon, lat));
            let mut index = node.frontier;
            while index != u32::MAX {
                let label = &reached.labels[index as usize];
                let duration = if input.independent_terminal_walk {
                    input.seed_durations_minutes[label.seed_index as usize]
                } else {
                    label.duration_minutes
                };
                for (grid, cell) in grids.iter_mut().zip(cells) {
                    if let (Some(grid), Some(cell)) = (grid, cell) {
                        grid.visit(cell, duration);
                    }
                }
                index = label.frontier_next;
            }
        }
    };
    // A cell keeps its minimum duration over all segments, so grids for
    // disjoint ranges of nodes combine into exactly the sequential raster.
    let parts = rayon::current_num_threads()
        .min(RASTER_PARTS)
        .min(segment_count / RASTER_PART_SEGMENTS + 1);
    if parts <= 1 {
        rasterize(&mut values, full_values.as_deref_mut(), 0..pages);
    } else {
        // Use the destination as the first partition, preserving any cached minima.
        let (_, grids) = rayon::join(
            || rasterize(&mut values, full_values.as_deref_mut(), 0..pages / parts),
            || {
                (1..parts)
                    .into_par_iter()
                    .map(|part| {
                        let (mut grid, mut full) = empty_grids();
                        rasterize(
                            &mut grid,
                            full.as_deref_mut(),
                            part * pages / parts..(part + 1) * pages / parts,
                        );
                        (grid, full)
                    })
                    .collect::<Vec<_>>()
            },
        );
        for (grid, full) in grids {
            for (value, part) in values.iter_mut().zip(grid) {
                *value = value.min(part);
            }
            if let (Some(values), Some(full)) = (full_values.as_mut(), full) {
                for (value, part) in values.iter_mut().zip(full) {
                    *value = value.min(part);
                }
            }
        }
    }
    let mut node_evidence = HashMap::<u32, (f64, f64)>::new();
    if input.include_nodes {
        for label in reached.labels.iter().filter(|l| l.active()) {
            let [lon, lat] = graph.coordinate(label.node);
            if raster_cell(primary_bounds, width, height, lon, lat).is_some() {
                let best = node_evidence
                    .entry(label.node)
                    .or_insert((label.duration_minutes, label.walk_distance_m));
                if (label.duration_minutes, label.walk_distance_m) < *best {
                    *best = (label.duration_minutes, label.walk_distance_m);
                }
            }
        }
    }
    let mut node_evidence: Vec<_> = node_evidence
        .into_iter()
        .map(
            |(node, (duration_minutes, walk_distance_m))| StreetSurfaceNode {
                longitude: graph.coordinate(node)[0],
                latitude: graph.coordinate(node)[1],
                duration_minutes,
                walk_distance_m,
            },
        )
        .collect();
    node_evidence.sort_by(|a, b| {
        a.duration_minutes
            .total_cmp(&b.duration_minutes)
            .then_with(|| a.walk_distance_m.total_cmp(&b.walk_distance_m))
            .then_with(|| a.latitude.total_cmp(&b.latitude))
            .then_with(|| a.longitude.total_cmp(&b.longitude))
    });
    let node_limit = input.node_evidence_limit.clamp(1, 100_000) as usize;
    let node_evidence_truncated = node_evidence.len() > node_limit;
    node_evidence.truncate(node_limit);
    let edge_limit = if input.edge_evidence_limit == 0 {
        usize::MAX
    } else {
        input.edge_evidence_limit.clamp(1, 100_000) as usize
    };
    let edge_evidence_truncated = input.include_edges && segment_count > edge_limit;
    let mut edge_evidence = Vec::new();
    let mut coordinates = Vec::<f64>::new();
    let mut node_ids = HashMap::<u32, u32>::new();
    let mut endpoints = Vec::new();
    let mut ids = Vec::new();
    let mut durations = Vec::new();
    let mut starts = Vec::new();
    let mut fractions = Vec::new();
    let mut ends = Vec::new();
    let mut walks = Vec::new();
    let mut arrivals = Vec::new();
    if input.include_edges {
        for s in segments(0..pages).take(edge_limit) {
            let transit_arrival = if s.seed == 0 {
                None
            } else {
                Some(input.seed_durations_minutes[s.seed as usize])
            };
            if input.edge_evidence_limit > 0 {
                let a = s.coordinate(&graph, s.start);
                let b = s.coordinate(&graph, s.end);
                edge_evidence.push(StreetSurfaceEdge {
                    from_longitude: a[0],
                    from_latitude: a[1],
                    to_longitude: b[0],
                    to_latitude: b[1],
                    duration_minutes: s.end_minutes,
                    from_duration_minutes: s.start_minutes,
                    walk_distance_m: s.end_walk_m,
                    transit_arrival_minutes: transit_arrival,
                });
                continue;
            }
            for node in [s.from_node, graph.target(s.edge)] {
                let id = *node_ids.entry(node).or_insert_with(|| {
                    let id = (coordinates.len() / 2) as u32;
                    coordinates.extend([graph.coordinate(node)[0], graph.coordinate(node)[1]]);
                    id
                });
                endpoints.push(id);
            }
            // Backwards, an interval runs from its end nearer the seeds, so
            // times still grow along it; its ID names the street walked.
            ids.push(if reverse {
                reverse_edge_indices[s.edge]
            } else {
                s.edge as u32
            });
            durations.push(s.end_minutes);
            starts.push(s.start_minutes);
            fractions.push(s.start);
            ends.push(s.end);
            walks.push(s.end_walk_m);
            arrivals.push(transit_arrival.unwrap_or(-1.0));
        }
    }
    if input.surface_reuse.as_deref() == Some("baseline") {
        let reference_started = Instant::now();
        reuse.remember_raster(&input, &full_bounds, &values, full_values.as_deref());
        reference_build_ns += reference_started.elapsed().as_nanos() as f64;
    }
    let packed = input.include_edges && input.edge_evidence_limit == 0;
    Ok(StreetSurfaceResult {
        reused_labels,
        reused_raster,
        reuse_cache_bytes: reuse.byte_length() as f64,
        reference_build_ns,
        reached_pixels: values.iter().filter(|v| v.is_finite()).count() as u32,
        values,
        full_surface_values: full_values,
        full_surface_bounds: input.expand_bounds_to_reached_edges.then_some(full_bounds),
        snapped_seeds: diagnostics.snapped_seeds,
        settled_labels: diagnostics.settled_labels,
        relaxed_edges: diagnostics.relaxed_edges,
        retained_labels: diagnostics.retained_labels,
        query_ns: started.elapsed().as_nanos() as f64,
        seed_ns,
        propagation_ns,
        envelope_ns,
        raster_ns: raster_started.elapsed().as_nanos() as f64,
        node_evidence,
        node_evidence_truncated,
        reached_edge_count,
        reached_edge_length_m,
        edge_evidence,
        edge_evidence_truncated,
        edge_evidence_nodes: packed.then(|| coordinates.into()),
        edge_evidence_endpoints: packed.then(|| endpoints.into()),
        edge_evidence_ids: packed.then(|| ids.into()),
        edge_evidence_durations: packed.then(|| durations.into()),
        edge_evidence_start_durations: packed.then(|| starts.into()),
        edge_evidence_start_fractions: packed.then(|| fractions.into()),
        edge_evidence_end_fractions: packed.then(|| ends.into()),
        edge_evidence_walk_distances: packed.then(|| walks.into()),
        edge_evidence_transit_arrivals: packed.then(|| arrivals.into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Random(u64);
    impl Random {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) % bound
        }
    }

    fn input(random: &mut Random, seeds: Vec<f64>) -> StreetSurfaceInput {
        StreetSurfaceInput {
            surface_reuse: None,
            bounds: vec![0., 0., 1., 1.],
            width: 8,
            height: 8,
            seed_coordinates: vec![0.; seeds.len() * 2],
            seed_durations_minutes: seeds,
            seed_member_indices: None,
            seed_walk_distances_m: None,
            maximum_walk_m: [150., 400., 1200.][random.below(3) as usize],
            walk_speed_kph: 4.8,
            maximum_duration_minutes: [12., 20., 45.][random.below(3) as usize],
            independent_terminal_walk: random.below(4) == 0,
            include_nodes: false,
            node_evidence_limit: 0,
            include_edges: false,
            edge_evidence_limit: 0,
            expand_bounds_to_reached_edges: true,
            reverse_direction: None,
        }
    }

    /// Deriving whole streets from their first label must leave exactly the
    /// labels, streets and counts that recording each street leaves.
    #[test]
    fn derived_streets_equal_recorded_ones() {
        let mut random = Random(41);
        let (mut derived, mut recorded, mut retired) = (0, 0, 0);
        for _ in 0..400 {
            let nodes = 300 + random.below(500) as usize;
            let mut streets = vec![Vec::new(); nodes];
            for node in 0..nodes {
                // Mostly two-way streets of whole meters, so times often tie;
                // some one-way, some of no length, some parallel.
                for _ in 0..1 + random.below(2) {
                    let other = (node + 1 + random.below(40) as usize) % nodes;
                    let length: f64 = match random.below(12) {
                        0 => 0.,
                        1 => 0.4,
                        _ => random.below(9) as f64 * 20. + 1.,
                    };
                    streets[node].push((other as u32, length));
                    if random.below(6) != 0 {
                        streets[other].push((node as u32, length));
                    }
                }
            }
            let mut offsets = vec![0_u32];
            let (mut targets, mut lengths) = (Vec::new(), Vec::new());
            for street in &streets {
                targets.extend(street.iter().map(|s| s.0));
                lengths.extend(street.iter().map(|s| s.1));
                offsets.push(targets.len() as u32);
            }
            let lons: Vec<_> = (0..nodes).map(|i| (i % 29) as f64 / 29.).collect();
            let lats: Vec<_> = (0..nodes).map(|i| (i / 29) as f64 / 29.).collect();
            let graph = StreetGraph::<false> {
                node_lats: &lats,
                node_lons: &lons,
                edge_offsets: &offsets,
                edge_targets: &targets,
                edge_distances_m: &lengths,
                terminal: None,
            };
            let count = 1 + random.below(30) as usize;
            let seeds: Vec<_> = (0..count).map(|_| random.below(40) as f64 / 4.).collect();
            let input = input(&mut random, seeds);
            let minutes_per_meter = 60.0 / (input.walk_speed_kph * 1000.0);
            let limits = SurfaceLimits {
                maximum_walk_m: input.maximum_walk_m,
                maximum_duration_minutes: input.maximum_duration_minutes,
                minutes_per_meter,
                independent_terminal_walk: input.independent_terminal_walk,
            };
            let starts: Vec<_> = (0..count)
                .map(|_| {
                    let edge = random.below(targets.len() as u64) as usize;
                    let node = offsets.partition_point(|&o| o as usize <= edge) - 1;
                    (node as u32, edge, random.below(4) as f64 / 4.)
                })
                .collect();
            let search = |whole: bool| {
                let mut reached = Reached::new(nodes, targets.len());
                let mut queue = SurfaceQueue::new();
                let mut counts = SearchDiagnostics::default();
                for (seed, &(node, edge, fraction)) in starts.iter().enumerate() {
                    let arrival = input.seed_durations_minutes[seed];
                    if let Some(segment) = reachable_segment(
                        &graph,
                        &input,
                        edge,
                        node,
                        fraction,
                        arrival,
                        0.,
                        seed as u32,
                    ) {
                        reached.record(segment, &input);
                    }
                    let walked = fraction * lengths[edge];
                    push_surface_label(
                        &mut reached.nodes,
                        &mut reached.labels,
                        &mut queue,
                        &input.seed_durations_minutes,
                        limits,
                        SurfaceLabel {
                            node,
                            from_node: u32::MAX,
                            seed_index: seed as u32,
                            frontier_next: u32::MAX,
                            duration_minutes: arrival + walked * minutes_per_meter,
                            walk_distance_m: walked,
                        },
                    );
                }
                walk_streets(
                    &graph,
                    &[],
                    &input,
                    limits,
                    whole,
                    |_, _| true,
                    &mut reached,
                    &mut queue,
                    &mut counts,
                );
                reached.recorded.edges.sort_unstable();
                let kept = reached.recorded.envelope(&graph, &input);
                let streets: Vec<_> = reached
                    .streets(
                        &graph,
                        minutes_per_meter,
                        0..reached.nodes.pages(),
                        kept.iter().copied(),
                    )
                    .map(|s| {
                        let times = [s.start, s.end, s.start_minutes, s.end_minutes, s.end_walk_m];
                        (s.edge, s.from_node, s.seed, times.map(f64::to_bits))
                    })
                    .collect();
                assert_eq!(streets.len(), kept.len() + reached.derived);
                assert!(streets.is_sorted_by_key(|s| s.0));
                let labels: Vec<_> = reached
                    .labels
                    .iter()
                    .map(|l| {
                        let costs = [l.duration_minutes, l.walk_distance_m].map(f64::to_bits);
                        (l.node, l.seed_index, l.frontier_next, costs)
                    })
                    .collect();
                let counts = [
                    counts.settled_labels,
                    counts.relaxed_edges,
                    counts.retained_labels,
                ];
                (streets, labels, counts, reached.derived, kept.len())
            };
            let (a, b) = (search(true), search(false));
            assert_eq!(b.3, 0);
            assert_eq!((a.0, &a.1, a.2), (b.0, &b.1, b.2));
            derived += a.3;
            recorded += a.4;
            retired += a.1.iter().filter(|l| l.2 == SurfaceLabel::RETIRED).count();
        }
        assert!(derived > 20_000 && recorded > 5_000 && retired > 500);
    }

    /// Streets that stay in one cell skip the general path; both must agree.
    #[test]
    fn a_street_inside_one_cell_draws_only_its_start() {
        let mut random = Random(5);
        let bounds = [-1.0, 40.0, -0.4, 40.3];
        let (mut inside, mut outside) = (0, 0);
        for _ in 0..20_000 {
            let mut at = || {
                [
                    -1.05 + random.below(700_000) as f64 / 1e6,
                    39.98 + random.below(340_000) as f64 / 1e6,
                ]
            };
            let from = at();
            let far = at();
            let to = [0, 1].map(|axis| from[axis] + (far[axis] - from[axis]) / 40.);
            let minutes = 1.0 + (from[0] + 2.0) * 7.0;
            let edge = RasterSurfaceEdge {
                from_longitude: from[0],
                from_latitude: from[1],
                to_longitude: to[0],
                to_latitude: to[1],
                from_duration_minutes: minutes,
                edge_duration_minutes: 0.7,
                maximum_duration_minutes: 90.0,
                constant_duration_minutes: None,
            };
            let mut expected = vec![f64::INFINITY; 30 * 17];
            rasterize_surface_edge_scratch(&mut expected, &bounds, 30, 17, edge, &mut Vec::new());
            let mut values = vec![f64::INFINITY; 30 * 17];
            let mut grid = Grid::new(&mut values, &bounds, 30, 17);
            grid.enter(from);
            if grid.contains(to) {
                grid.visit(grid.cell, minutes);
                assert_eq!(values, expected);
                inside += 1;
            } else {
                outside += 1;
            }
        }
        assert!(inside > 5_000 && outside > 2_000, "{inside} {outside}");
    }
}
