//! Shortcut path unpacking — node-path reconstruction after a CCH query.
//!
//! Provides [`node_path`], shortcut unpacking, and reusable query state.
//!
//! The algorithm is a bidirectional elimination-tree search that records
//! predecessors in both the forward and backward sweeps, selects the
//! meeting node exactly as routingkit does (strict `<` update along the
//! backward ancestor walk), and then recursively unpacks each shortcut arc
//! via a merge-join over the lower-triangle down-neighbour lists — choosing
//! the FIRST witness, matching routingkit's `unpack_forward_arc` /
//! `unpack_backward_arc`.

use crate::INF_WEIGHT;
use crate::paged::PagedVec;
use crate::bundle::{CchView, INVALID_ID, MetricView};

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Direction selector for shortcut unpacking. `Fwd` uses forward
/// (up-direction) customized weights; `Bwd` uses backward weights.
#[derive(Clone, Copy)]
enum Dir {
    Fwd,
    Bwd,
}

/// Find the up-arc id from `tail` to `head`, or `None` if no such arc exists.
/// Keep the short adjacency case linear; high-degree separator nodes use
/// their sorted heads to avoid scanning the whole range during unpacking.
fn find_up_arc(cch: &CchView, tail: u32, head: u32) -> Option<u32> {
    let from = cch.up_first_out[tail as usize];
    let to = cch.up_first_out[tail as usize + 1];
    let heads = &cch.up_head[from as usize..to as usize];
    let offset = if heads.len() <= 16 {
        heads.iter().position(|&value| value == head)
    } else {
        heads.binary_search(&head).ok()
    };
    offset.map(|index| from + index as u32)
}

/// One half of a shortcut: its direction, lower node, upper node and up-arc.
type Half = (Dir, u32, u32, u32);

/// The two halves CCH arc (`x` → `y`) with id `xy` unpacks into, in travel
/// order, or `None` if it is an original arc.
///
/// The arc is a shortcut iff there is a lower-triangle witness `z` (common
/// down-neighbour of x and y) whose two half-arc weights sum to the arc's
/// customized weight (in the chosen direction). We pick the FIRST such
/// witness, matching routingkit's `unpack_forward_arc` / `unpack_backward_arc`.
///
/// The algorithm uses single-character names for rank-space nodes (`x`, `y`,
/// `z`) and arc cursor positions (`a`, `b`) which are conventional in CCH
/// literature; the `many_single_char_names` lint does not apply here.
#[inline]
#[allow(clippy::many_single_char_names)] // x,y,z,a,b conventional in CCH literature
fn witness(
    cch: &CchView,
    metric: &MetricView,
    dir: Dir,
    x: u32,
    y: u32,
    xy: u32,
) -> Option<[Half; 2]> {
    // Merge-join over the down-neighbour lists of x and y to find common
    // lower neighbours (the lower triangle of arc x→y).
    let (mut a, ae) = (
        cch.down_first_out[x as usize],
        cch.down_first_out[x as usize + 1],
    );
    let (mut b, be) = (
        cch.down_first_out[y as usize],
        cch.down_first_out[y as usize + 1],
    );
    while a != ae && b != be {
        let hx = cch.down_head[a as usize];
        let hy = cch.down_head[b as usize];
        match hx.cmp(&hy) {
            std::cmp::Ordering::Less => a += 1,
            std::cmp::Ordering::Greater => b += 1,
            std::cmp::Ordering::Equal => {
                // z = hx is a common lower neighbour.
                // bottom_arc = up-arc z→x (== down_to_up[a]);
                // mid_arc    = up-arc z→y (== down_to_up[b]).
                let bottom_arc = cch.down_to_up[a as usize];
                let mid_arc = cch.down_to_up[b as usize];
                let z = hx;
                match dir {
                    Dir::Fwd => {
                        // forward fit: f[xy] == b[bottom] + f[mid]. Recurse:
                        // bottom half backward (z→x), mid half forward (z→y).
                        if metric.forward[xy as usize]
                            == metric.backward[bottom_arc as usize]
                                .saturating_add(metric.forward[mid_arc as usize])
                        {
                            return Some([(Dir::Bwd, z, x, bottom_arc), (Dir::Fwd, z, y, mid_arc)]);
                        }
                    }
                    Dir::Bwd => {
                        // backward fit: b[xy] == f[bottom] + b[mid]. Recurse:
                        // mid half backward (z→y), bottom half forward (z→x).
                        if metric.backward[xy as usize]
                            == metric.forward[bottom_arc as usize]
                                .saturating_add(metric.backward[mid_arc as usize])
                        {
                            return Some([(Dir::Bwd, z, y, mid_arc), (Dir::Fwd, z, x, bottom_arc)]);
                        }
                    }
                }
                a += 1;
                b += 1;
            }
        }
    }
    None
}

/// Recursively unpack CCH arc (`x` → `y`) with id `xy`, emitting the
/// rank-space ids of the path's nodes into `out` in source→target order: the
/// one it leaves from, then its interior. [`NodeNames::name_path`] turns them
/// into original ids.
#[allow(clippy::too_many_arguments)] // keeps the shortcut-unpacking state explicit
fn unpack_arc(
    cch: &CchView,
    metric: &MetricView,
    dir: Dir,
    x: u32,
    y: u32,
    xy: u32,
    out: &mut Vec<u32>,
) {
    if let Some(halves) = witness(cch, metric, dir, x, y, xy) {
        for (half, lower, upper, arc) in halves {
            unpack_arc(cch, metric, half, lower, upper, arc, out);
        }
        return;
    }
    // No witness: this is an original arc. Emit the head/tail per direction.
    match dir {
        Dir::Fwd => out.push(x),
        Dir::Bwd => out.push(y),
    }
}

/// The nodes one arc unpacks into: the first and last it emits, the one it
/// leads to, how many it emits, and the cost of every consecutive pair among
/// them. All in original ids.
#[derive(Clone, Copy)]
struct Run<C> {
    first: u32,
    last: u32,
    end: u32,
    nodes: usize,
    cost: C,
}

/// Prices shortest paths pair by pair without building their node lists.
///
/// Each arc's run is priced once and remembered, so paths that share a
/// shortcut price its interior once. A path's pairs are priced in shortcut
/// order, not travel order, so `join` must be exactly associative and
/// commutative (sums of integers, for example). Runs depend on the metric:
/// use one `PathFold` per metric.
pub struct PathFold<C> {
    runs: std::collections::HashMap<u64, Run<C>>,
    zero: C,
    join: fn(C, C) -> C,
}

impl<C: Copy> PathFold<C> {
    /// An empty fold whose path costs start at `zero` and add with `join`.
    #[must_use]
    pub fn new(zero: C, join: fn(C, C) -> C) -> Self {
        Self { runs: std::collections::HashMap::new(), zero, join }
    }

    /// The run arc (`x` → `y`) with id `xy` unpacks into, as [`unpack_arc`]
    /// emits it, priced by `pair` for each consecutive node pair. `first` is
    /// the original id of the node it leaves from.
    fn arc<E>(
        &mut self,
        (cch, metric, names): (&CchView, &MetricView, &NodeNames),
        first: u32,
        (dir, x, y, xy): Half,
        pair: &mut impl FnMut(u32, u32) -> Result<C, E>,
    ) -> Result<Run<C>, E> {
        let key = (u64::from(xy) << 1) | u64::from(matches!(dir, Dir::Bwd));
        if let Some(run) = self.runs.get(&key) {
            return Ok(*run);
        }
        let run = if let Some([one, two]) = witness(cch, metric, dir, x, y, xy) {
            let first = self.arc((cch, metric, names), first, one, pair)?;
            let second = self.arc((cch, metric, names), first.end, two, pair)?;
            let link = pair(first.last, second.first)?;
            Run {
                first: first.first,
                last: second.last,
                end: second.end,
                nodes: first.nodes + second.nodes,
                cost: (self.join)((self.join)(first.cost, link), second.cost),
            }
        } else {
            let head = match dir {
                Dir::Fwd => y,
                Dir::Bwd => x,
            };
            let end = names.after(cch, first, head);
            Run { first, last: first, end, nodes: 1, cost: self.zero }
        };
        self.runs.insert(key, run);
        Ok(run)
    }

    /// Appends `run` to a path priced so far as (`cost`, `nodes`, last node).
    fn append<E>(
        &self,
        path: &mut (C, usize, Option<u32>),
        run: Run<C>,
        pair: &mut impl FnMut(u32, u32) -> Result<C, E>,
    ) -> Result<(), E> {
        if let Some(last) = path.2 {
            path.0 = (self.join)(path.0, pair(last, run.first)?);
        }
        path.0 = (self.join)(path.0, run.cost);
        path.1 += run.nodes;
        path.2 = Some(run.last);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Reusable, buffer-recycling node-path query against a single CCH.
///
/// [`node_path`] allocates dense scratch and a table of node ids on every
/// call. `PathQuery` allocates search pages only when a query reaches them,
/// then answers each [`PathQuery::path`] reusing the buffers with a cheap
/// *touched-only* reset — restoring just the entries the previous query
/// dirtied, never the whole `node_count`-sized arrays.
///
/// Results are byte-identical to [`node_path`] (same bidirectional
/// elimination-tree search, same strict-`<` meeting tie-break, same shortcut
/// unpacking).
///
/// ```
/// # use cch::graph::Graph;
/// # use cch::{Cch, degree_order, PathQuery, node_path};
/// let graph = Graph { first_out: vec![0, 1, 2, 3, 3], head: vec![1, 2, 3], weight: vec![1, 1, 1] };
/// let order = degree_order(&graph);
/// let cch = Cch::build(&graph, &order);
/// let metric = cch.customize(&graph.weight);
/// let cv = cch.view();
/// let mv = metric.view();
/// let mut q = PathQuery::new(&cv);
/// // Each `.path` reuses the buffers and matches the one-shot `node_path`.
/// assert_eq!(q.path(&mv, 0, 3), node_path(&cv, &mv, 0, 3));
/// assert_eq!(q.path(&mv, 1, 3), node_path(&cv, &mv, 1, 3));
/// ```
pub struct PathQuery<'a> {
    cch: &'a CchView<'a>,
    state: PathQueryState,
}

impl<'a> PathQuery<'a> {
    /// Allocate reusable path buffers for one immutable structure.
    #[must_use]
    pub fn new(cch: &'a CchView<'a>) -> Self {
        Self {
            cch,
            state: PathQueryState::new(cch),
        }
    }

    /// Reuse the names of an earlier query on this same structure, so a query
    /// recreated after its scratch was released starts at once. Panics if
    /// `names` belong to a different structure.
    #[must_use]
    pub fn with_names(cch: &'a CchView<'a>, names: &NodeNames) -> Self {
        assert!(names.validates(cch), "NodeNames belong to another CchView");
        Self {
            cch,
            state: PathQueryState::with_names(names.clone(), cch),
        }
    }

    /// This structure's node names, for a later query.
    #[must_use]
    pub fn names(&self) -> NodeNames {
        self.state.names.clone()
    }

    /// Retained buffer capacity, excluding the borrowed graph and allocator overhead.
    #[must_use]
    pub fn byte_length(&self) -> usize {
        self.state.scratch_bytes() + self.state.names.byte_length()
    }

    /// Return the shortest path, recycling the previous query's buffers.
    #[must_use]
    pub fn path(&mut self, metric: &MetricView, source: u32, target: u32) -> Option<Vec<u32>> {
        self.state.path(self.cch, metric, source, target)
    }

    /// Share the forward sweep for destinations in one call. No search state
    /// is reused across calls or metrics; each path retains the scalar tie rule.
    #[must_use]
    pub fn paths_from(
        &mut self,
        metric: &MetricView,
        source: u32,
        targets: &[u32],
    ) -> Vec<Option<Vec<u32>>> {
        self.paths_from_with_limit(metric, source, targets, INF_WEIGHT)
    }

    /// Share the forward sweep, but skip path reconstruction when the
    /// shortest distance exceeds the inclusive limit in metric units.
    #[must_use]
    pub fn paths_from_with_limit(
        &mut self,
        metric: &MetricView,
        source: u32,
        targets: &[u32],
        limit: u32,
    ) -> Vec<Option<Vec<u32>>> {
        if targets.is_empty() {
            return Vec::new();
        }
        self.state.prepare_source(self.cch, metric, source, limit);
        targets
            .iter()
            .map(|&target| {
                self.state
                    .path_from_prepared_source(self.cch, metric, source, target, limit)
            })
            .collect()
    }

    /// Share the backward sweep of many-to-one paths: every `(node, offset)`
    /// in `targets` starts at its offset, so a later path ends at whichever
    /// target is nearest once its offset is counted. Labels above the
    /// inclusive `limit` are never written. The sweep stays prepared until
    /// another query on this `PathQuery` replaces it.
    pub fn prepare_targets(&mut self, metric: &MetricView, targets: &[(u32, u32)], limit: u32) {
        self.state.prepare_targets(self.cch, metric, targets, limit);
    }

    /// The shortest path from the nearest of `sources`, each `(node,
    /// offset)` as in [`Self::prepare_targets`], to the prepared targets:
    /// its distance including both offsets and its nodes, source first.
    /// `None` when no target lies within `limit`, which may not exceed the
    /// prepared one. One forward sweep and one unpacked path per call.
    #[must_use]
    pub fn path_to_prepared_targets(
        &mut self,
        metric: &MetricView,
        sources: &[(u32, u32)],
        limit: u32,
    ) -> Option<(u32, Vec<u32>)> {
        self.state
            .path_to_prepared_targets(self.cch, metric, sources, limit)
    }

    /// Price the shortest path from `source` to each target with `fold`,
    /// sharing the forward sweep, without building the node lists: `pair`
    /// prices each consecutive node pair of the path [`Self::path`] returns.
    /// Each result is the path's cost and node count, or `None` if the target
    /// is unreachable. An error from `pair` ends the call.
    ///
    /// # Errors
    ///
    /// Returns the first error `pair` returns.
    pub fn fold_paths_from<C: Copy, E>(
        &mut self,
        metric: &MetricView,
        source: u32,
        targets: &[u32],
        fold: &mut PathFold<C>,
        mut pair: impl FnMut(u32, u32) -> Result<C, E>,
    ) -> Result<Vec<Option<(C, usize)>>, E> {
        self.state
            .fold_paths_from(self.cch, metric, source, targets, fold, &mut pair)
    }

    /// Row-major `sources × targets` distances, [`INF_WEIGHT`] when
    /// unreachable, reusing this query's paged scratch:
    /// no node-sized buffer is filled or checked per call.
    #[must_use]
    pub fn distance_matrix(
        &mut self,
        metric: &MetricView,
        sources: &[u32],
        targets: &[u32],
    ) -> Vec<u32> {
        self.state
            .distance_matrix(self.cch, metric, sources, targets)
    }
}

/// The streets a structure was built from, in original ids.
pub trait Streets: Send + Sync {
    /// Every node one arc of the original graph leads to from `node`.
    fn heads(&self, node: u32) -> &[u32];
}

/// The original id of every rank-space node, built when first needed.
pub(crate) type NameTable = std::sync::Arc<std::sync::OnceLock<Box<[u32]>>>;

/// Turns rank-space path nodes back into original ids, for one structure
/// whose `up_head` was checked against its node count.
///
/// With the original [`Streets`] at hand, each node is found among the few
/// that the node before it leads to. Otherwise, or if the streets do not hold
/// an arc of the path, a table of every node's id is built once.
#[derive(Clone)]
pub struct NodeNames {
    table: NameTable,
    streets: Option<std::sync::Arc<dyn Streets>>,
    nodes: usize,
    up_head: (usize, usize),
}

impl NodeNames {
    /// The caller has checked every head of `cch` against its node count.
    /// `table` belongs to this structure: whichever user needs it first
    /// fills it.
    pub(crate) fn new(cch: &CchView<'_>, table: NameTable) -> Self {
        Self {
            table,
            streets: None,
            nodes: cch.node_count() as usize,
            up_head: (cch.up_head.as_ptr() as usize, cch.up_head.len()),
        }
    }

    /// The same names, found along `streets` instead of in a table.
    #[must_use]
    pub fn along(mut self, streets: std::sync::Arc<dyn Streets>) -> Self {
        self.streets = Some(streets);
        self
    }

    /// Bytes of the table, if one was needed.
    #[must_use]
    pub fn byte_length(&self) -> usize {
        self.table.get().map_or(0, |t| t.len() * std::mem::size_of::<u32>())
    }

    fn validates(&self, cch: &CchView<'_>) -> bool {
        self.nodes == cch.node_count() as usize
            && self.up_head == (cch.up_head.as_ptr() as usize, cch.up_head.len())
    }

    /// The original id of the rank-space `node`.
    fn name(&self, cch: &CchView<'_>, node: u32) -> u32 {
        self.table.get_or_init(|| inverse(cch.rank))[node as usize]
    }

    /// The original id of the rank-space `node` one original arc after
    /// `previous`, itself an original id.
    #[inline]
    fn after(&self, cch: &CchView<'_>, previous: u32, node: u32) -> u32 {
        self.streets
            .as_ref()
            .and_then(|streets| {
                let heads = streets.heads(previous);
                heads.iter().copied().find(|&head| cch.rank.get(head as usize) == Some(&node))
            })
            .unwrap_or_else(|| self.name(cch, node))
    }

    /// Rewrites a rank-space path in original ids. `source` is one of the
    /// original ids it may start from.
    fn name_path(&self, cch: &CchView<'_>, path: &mut [u32], sources: impl IntoIterator<Item = u32>) {
        let Some((first, rest)) = path.split_first_mut() else {
            return;
        };
        let known = sources.into_iter().find(|&source| cch.rank[source as usize] == *first);
        *first = known.unwrap_or_else(|| self.name(cch, *first));
        let mut previous = *first;
        for node in rest {
            *node = self.after(cch, previous, *node);
            previous = *node;
        }
    }
}

/// `inverse[rank[v]] = v`.
#[allow(clippy::cast_possible_truncation)] // v < node_count ≤ u32::MAX by CCH invariant
fn inverse(rank: &[u32]) -> Box<[u32]> {
    let mut names = vec![0; rank.len()].into_boxed_slice();
    for (v, &r) in rank.iter().enumerate() {
        names[r as usize] = v as u32;
    }
    names
}

/// Own an in-memory structure and its reusable path buffers without borrowing
/// from the owning object. Metrics can change between calls; topology cannot.
pub struct OwnedPathQuery {
    structure: crate::Cch,
    state: PathQueryState,
}

impl OwnedPathQuery {
    #[must_use]
    pub fn new(structure: crate::Cch) -> Self {
        let state = PathQueryState::new(&structure.view());
        Self { structure, state }
    }

    #[must_use]
    pub fn structure(&self) -> &crate::Cch {
        &self.structure
    }

    #[must_use]
    pub fn path(&mut self, metric: &MetricView, source: u32, target: u32) -> Option<Vec<u32>> {
        self.state
            .path(&self.structure.view(), metric, source, target)
    }

    /// Folded path costs; see [`PathQuery::fold_paths_from`].
    ///
    /// # Errors
    ///
    /// Returns the first error `pair` returns.
    pub fn fold_paths_from<C: Copy, E>(
        &mut self,
        metric: &MetricView,
        source: u32,
        targets: &[u32],
        fold: &mut PathFold<C>,
        mut pair: impl FnMut(u32, u32) -> Result<C, E>,
    ) -> Result<Vec<Option<(C, usize)>>, E> {
        self.state.fold_paths_from(
            &self.structure.view(),
            metric,
            source,
            targets,
            fold,
            &mut pair,
        )
    }

    /// Row-major distances; see [`PathQuery::distance_matrix`].
    #[must_use]
    pub fn distance_matrix(
        &mut self,
        metric: &MetricView,
        sources: &[u32],
        targets: &[u32],
    ) -> Vec<u32> {
        self.state
            .distance_matrix(&self.structure.view(), metric, sources, targets)
    }
}

struct PathQueryState {
    /// Names path nodes; not part of the page reset.
    names: NodeNames,
    /// Distances XOR-encoded with INF_WEIGHT: zero means unreachable.
    /// Zero-filled allocation avoids touching every graph page on a cold query.
    fwd_dist: PagedVec<u32>,
    /// Forward predecessors, read only for reached nodes. The source is
    /// explicitly marked INVALID_ID when each query starts.
    fwd_pred: PagedVec<u32>,
    /// Backward distances use the same zero-as-unreachable encoding.
    bwd_dist: PagedVec<u32>,
    /// Backward predecessors; the target is explicitly marked INVALID_ID.
    bwd_pred: PagedVec<u32>,
    /// Reconstruction scratch holding the forward elim-path `[meeting, .., s]`.
    /// Reused across queries; capacity grows monotonically.
    up_path: Vec<u32>,
    /// One cursor per elimination-tree chain of a multi-node sweep.
    chains: Vec<u32>,
    /// Inclusive distance limit of the prepared sweep: labels above it were
    /// never written, so a later query may not ask for more.
    prepared_limit: u32,
}

/// Visits the union of the elimination-tree ancestor chains of `chains`, in
/// ascending rank: a topological order, as every up-arc points to an ancestor.
/// Each cursor moves to its parent once its node is visited; chains that meet
/// share one cursor from there.
fn next_chain_node(chains: &mut Vec<u32>, parent: &[u32]) -> Option<u32> {
    let &x = chains.iter().min()?;
    chains.retain(|&cursor| cursor != x);
    let up = parent[x as usize];
    if up != INVALID_ID && !chains.contains(&up) {
        chains.push(up);
    }
    Some(x)
}

impl PathQueryState {
    fn scratch_bytes(&self) -> usize {
        self.fwd_dist.byte_length() + self.fwd_pred.byte_length()
            + self.bwd_dist.byte_length() + self.bwd_pred.byte_length()
            + (self.up_path.capacity() + self.chains.capacity()) * std::mem::size_of::<u32>()
    }

    // Bound accumulated regional coverage between queries. A large individual
    // query can use more scratch; its pages are released before the next one.
    fn trim_scratch(&mut self) {
        if self.scratch_bytes() > 32 * 1024 * 1024 {
            self.fwd_dist.fill(0);
            self.fwd_pred.fill(0);
            self.bwd_dist.fill(0);
            self.bwd_pred.fill(0);
            self.up_path = Vec::new();
            self.chains = Vec::new();
        }
    }

    /// Allocate the sparse page tables once.
    /// Panics if the CCH contains an invalid up-arc head or rank.
    #[must_use]
    fn new(cch: &CchView<'_>) -> Self {
        let n = cch.node_count() as usize;
        // Reject malformed structures before the first query.
        assert!(
            cch.up_head
                .iter()
                .fold(true, |valid, &h| valid & ((h as usize) < n)),
            "malformed CchView: up_head contains a node id >= node_count"
        );
        Self::with_names(NodeNames::new(cch, NameTable::default()), cch)
    }

    fn with_names(names: NodeNames, cch: &CchView<'_>) -> Self {
        let n = cch.node_count() as usize;
        Self {
            names,
            fwd_dist: PagedVec::new(n, 0),
            fwd_pred: PagedVec::new(n, 0),
            bwd_dist: PagedVec::new(n, 0),
            bwd_pred: PagedVec::new(n, 0),
            up_path: Vec::new(),
            chains: Vec::new(),
            prepared_limit: INF_WEIGHT,
        }
    }

    /// Shortest-path node sequence in ORIGINAL dense node ids, source first,
    /// target last, reusing this query's buffers. Returns `None` if `target` is
    /// unreachable from `source`; self-pair (`source == target`) returns
    /// `Some(vec![source])`. Identical to [`node_path`].
    ///
    /// # Panics
    ///
    /// Panics via `expect` if the CCH structure is inconsistent (an arc recorded
    /// in `fwd_pred`/`bwd_pred` is not found in the up-arc list). This never
    /// happens with a valid, routingkit-produced CCH bundle.
    #[must_use]
    #[allow(clippy::too_many_lines)] // faithful port of routingkit's path query — splitting obscures algorithm
    #[allow(clippy::many_single_char_names)] // s,t,x,y,l: conventional rank-space node variables
    fn path(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        source: u32,
        target: u32,
    ) -> Option<Vec<u32>> {
        if source == target {
            return Some(vec![source]);
        }
        self.prepare_source(cch, metric, source, INF_WEIGHT);
        self.path_from_prepared_source(cch, metric, source, target, INF_WEIGHT)
    }

    /// Elimination-tree distance matrix (routingkit's
    /// `cch_compute_distance_matrix`): per source, an upward sweep along its
    /// ancestor chain, then a downward sweep over the targets' ancestor
    /// chains, parents before children. `fwd_dist` holds the tentative
    /// distances in the zero-as-unreachable encoding; a nonzero `bwd_dist`
    /// marks a node on some target's chain. Both are reset only where touched.
    #[allow(clippy::many_single_char_names)]
    fn distance_matrix(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        sources: &[u32],
        targets: &[u32],
    ) -> Vec<u32> {
        if sources.is_empty() || targets.is_empty() {
            return Vec::new();
        }
        self.trim_scratch();
        self.fwd_dist.recycle(0);
        self.bwd_dist.recycle(0);
        let up_first_out = cch.up_first_out;
        let up_head = cch.up_head;
        let elim = cch.elimination_tree_parent;
        let (forward, backward) = (metric.forward, metric.backward);

        // Each target's chain stops at the first node an earlier target marked.
        let mut target_node = Vec::with_capacity(targets.len());
        let mut chain_end = Vec::with_capacity(targets.len());
        for &target in targets {
            let t = cch.rank[target as usize];
            target_node.push(t);
            let mut end = INVALID_ID;
            let mut x = t;
            while x != INVALID_ID {
                if self.bwd_dist[x as usize] != 0 {
                    end = x;
                    break;
                }
                self.bwd_dist[x as usize] = 1;
                x = elim[x as usize];
            }
            chain_end.push(end);
        }
        // Later targets' chains hang below earlier ones, so this sequence
        // reversed visits every node after all of its marked ancestors.
        let mut sweep = Vec::new();
        for (&t, &end) in target_node.iter().zip(&chain_end).rev() {
            let mut x = t;
            while x != end {
                sweep.push(x);
                x = elim[x as usize];
            }
        }

        // INF_WEIGHT is 2^31 - 1. For a finite cost d its stored label
        // d ^ INF_WEIGHT is exactly INF_WEIGHT - d. Subtract the edge
        // weight directly: a zero label stays unreachable, and the
        // larger label always gives the shorter path.
        let dist = &mut self.fwd_dist;
        let mut out = vec![0u32; sources.len() * targets.len()];
        for (row, &source) in out.chunks_exact_mut(targets.len()).zip(sources) {
            let s = cch.rank[source as usize];
            dist[s as usize] = INF_WEIGHT; // distance 0
            let mut x = s;
            loop {
                let label = dist[x as usize];
                if label != 0 {
                    let from = up_first_out[x as usize] as usize;
                    let to = up_first_out[x as usize + 1] as usize;
                    for (&y, &w) in up_head[from..to].iter().zip(&forward[from..to]) {
                        let slot = &mut dist[y as usize];
                        *slot = (*slot).max(label.saturating_sub(w));
                    }
                }
                let parent = elim[x as usize];
                if parent == INVALID_ID {
                    break;
                }
                x = parent;
            }
            for &x in sweep.iter().rev() {
                let from = up_first_out[x as usize] as usize;
                let to = up_first_out[x as usize + 1] as usize;
                let current = dist[x as usize];
                let mut best = current;
                for (&y, &w) in up_head[from..to].iter().zip(&backward[from..to]) {
                    best = best.max(dist[y as usize].saturating_sub(w));
                }
                if best != current {
                    dist[x as usize] = best;
                }
            }
            for (value, &t) in row.iter_mut().zip(&target_node) {
                *value = dist[t as usize] ^ INF_WEIGHT;
            }
            // Only the source's chain and the targets' chains hold labels:
            // every up-arc points to an elimination-tree ancestor.
            let mut x = s;
            while x != INVALID_ID {
                if dist[x as usize] != 0 {
                    dist[x as usize] = 0;
                }
                x = elim[x as usize];
            }
            for &x in &sweep {
                if dist[x as usize] != 0 {
                    dist[x as usize] = 0;
                }
            }
        }
        out
    }

    #[allow(clippy::many_single_char_names)]
    fn prepare_source(&mut self, cch: &CchView<'_>, metric: &MetricView, source: u32, limit: u32) {
        self.trim_scratch();
        self.prepared_limit = limit;
        // Release pages from earlier origins.
        self.fwd_dist.recycle(0);
        self.fwd_pred.recycle(INVALID_ID);

        // Hoist borrowed slices so the inner relaxation loops index plain
        // `&[u32]`s and slice each node's arc range once — letting the compiler
        // elide the per-arc bounds checks on `up_head` and the weight arrays.
        let up_first_out = cch.up_first_out;
        let up_head = cch.up_head;
        let elim = cch.elimination_tree_parent;
        let forward = metric.forward;

        let s = cch.rank[source as usize];

        // Forward sweep from s (up-arcs, forward weights). Relax along the
        // elimination-tree ancestor chain of s, recording predecessors.
        // Mirrors routingkit's `run()`, except that a label above the limit
        // is never written: no path within the limit passes through it, and
        // it is never the first offer of a smaller label, so every label and
        // predecessor within the limit is the full sweep's. In the stored
        // INF_WEIGHT - distance representation, a larger label is better.
        // It must beat the floor and the old label. Up-arcs point to ancestors, so once
        // no label lies above `x` the rest of the chain is unreached and the
        // sweep ends.
        let floor = (INF_WEIGHT - 1).saturating_sub(limit);
        self.fwd_dist[s as usize] = INF_WEIGHT;
        self.fwd_pred[s as usize] = INVALID_ID;
        {
            let fwd_dist = &mut self.fwd_dist;
            let fwd_pred = &mut self.fwd_pred;
            let mut highest = s;
            let mut x = s;
            loop {
                let label = fwd_dist[x as usize];
                if label != 0 {
                    let from = up_first_out[x as usize] as usize;
                    let to = up_first_out[x as usize + 1] as usize;
                    let heads = &up_head[from..to];
                    let weights = &forward[from..to];
                    // Only labels above the floor enter the sweep. Reject
                    // longer arcs before touching a sparse destination page.
                    let remaining = label - floor;
                    for (&yv, &w) in heads.iter().zip(weights) {
                        if w >= remaining {
                            continue;
                        }
                        let y = yv as usize;
                        let cand = label - w;
                        let slot = &mut fwd_dist[y];
                        if cand > *slot {
                            *slot = cand;
                            fwd_pred[y] = x;
                            highest = highest.max(yv);
                        }
                    }
                }
                if highest <= x {
                    break;
                }
                let parent = elim[x as usize];
                if parent == INVALID_ID {
                    break;
                }
                x = parent;
            }
        }
    }

    /// The meeting node (rank space) of the shortest path from the prepared
    /// source to `target` within `limit`, or `None` beyond it. The caller
    /// handles a self-pair.
    #[allow(clippy::many_single_char_names)]
    #[inline]
    fn meet_prepared(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        target: u32,
        limit: u32,
    ) -> Option<u32> {
        debug_assert!(limit <= self.prepared_limit, "target limit exceeds the prepared sweep");
        // Forward scratch is shared by every target of this prepared source.
        self.bwd_dist.recycle(0);
        self.bwd_pred.recycle(INVALID_ID);
        let up_first_out = cch.up_first_out;
        let up_head = cch.up_head;
        let elim = cch.elimination_tree_parent;
        let backward = metric.backward;
        let t = cch.rank[target as usize];
        // Backward sweep from t (up-arcs, backward weights), choosing the meeting
        // node EXACTLY as routingkit does: walk t's ancestor chain in order,
        // relaxing then — if x is in the forward search space — updating the
        // meeting node with a STRICT `<` test. This reproduces routingkit's
        // tie-break (first equal-cost ancestor wins) so node paths are
        // byte-identical to `get_node_path`.
        //
        // As forward, labels above the limit are never written. Neither is
        // one at or above the best meeting found so far: a meeting below the
        // final one costs more than it, so such a label is never the first
        // offer of a label on the final path, and a meeting through it could
        // not win the strict test. Once no label lies above `x`, no later
        // ancestor can meet or relax, and the sweep ends.
        let bound = limit.min(INF_WEIGHT - 1);
        self.bwd_dist[t as usize] = INF_WEIGHT;
        self.bwd_pred[t as usize] = INVALID_ID;
        let mut meeting = INVALID_ID;
        let mut best = INF_WEIGHT;
        {
            let bwd_dist = &mut self.bwd_dist;
            let bwd_pred = &mut self.bwd_pred;
            let mut highest = t;
            let mut x = t;
            loop {
                let label = bwd_dist[x as usize];
                // A stored label above this floor is within the limit and
                // can improve the best meeting so far.
                let floor = INF_WEIGHT - 1 - bound.min(best.saturating_sub(1));
                if label > floor {
                    let from = up_first_out[x as usize] as usize;
                    let to = up_first_out[x as usize + 1] as usize;
                    let heads = &up_head[from..to];
                    let weights = &backward[from..to];
                    let remaining = label - floor;
                    for (&yv, &w) in heads.iter().zip(weights) {
                        if w >= remaining {
                            continue;
                        }
                        let y = yv as usize;
                        let cand = label - w;
                        let slot = &mut bwd_dist[y];
                        if cand > *slot {
                            *slot = cand;
                            bwd_pred[y] = x;
                            highest = highest.max(yv);
                        }
                    }
                }
                // Every finite forward label lies on the source's ancestor
                // chain: all CCH up-arcs point to elimination-tree ancestors.
                // Its distance therefore certifies membership too. Untouched
                // pages read INF, including after a different source/metric.
                let fd = self.fwd_dist[x as usize] ^ INF_WEIGHT;
                if fd != INF_WEIGHT {
                    let bd = bwd_dist[x as usize] ^ INF_WEIGHT;
                    if bd != INF_WEIGHT {
                        let l = fd.saturating_add(bd);
                        if l < best {
                            best = l;
                            meeting = x;
                        }
                    }
                }
                if highest <= x {
                    break;
                }
                let parent = elim[x as usize];
                if parent == INVALID_ID {
                    break;
                }
                x = parent;
            }
        }

        if meeting == INVALID_ID || best == INF_WEIGHT || best > limit {
            return None;
        }
        Some(meeting)
    }

    /// Fills `up_path` with the forward chain `[meeting, pred(meeting), .., s]`.
    fn forward_chain(&mut self, meeting: u32) {
        self.up_path.clear();
        self.up_path.push(meeting);
        let mut x = meeting;
        while self.fwd_pred[x as usize] != INVALID_ID {
            x = self.fwd_pred[x as usize];
            self.up_path.push(x);
        }
    }

    fn path_from_prepared_source(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        source: u32,
        target: u32,
        limit: u32,
    ) -> Option<Vec<u32>> {
        if source == target {
            return Some(vec![source]);
        }
        let meeting = self.meet_prepared(cch, metric, target, limit)?;
        Some(self.unpack_meeting(cch, metric, meeting, [source]))
    }

    /// The node path through `meeting`, in original ids: the forward labels
    /// lead back to one of `sources`, the backward labels on to a target.
    fn unpack_meeting(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        meeting: u32,
        sources: impl IntoIterator<Item = u32>,
    ) -> Vec<u32> {
        // Forward half: chain source → meeting via fwd_pred (rank space).
        // up_path = [meeting, pred(meeting), ..., s]; unpack from top down so we
        // emit interior heads in source→target order.
        self.forward_chain(meeting);
        let mut out: Vec<u32> = Vec::new();
        // up_path is [meeting, ..., s]; iterate i from high (near s) down to 1.
        for i in (1..self.up_path.len()).rev() {
            let tail = self.up_path[i]; // closer to s
            let head = self.up_path[i - 1]; // closer to meeting
            let arc = find_up_arc(cch, tail, head).expect("forward up-arc on elim path");
            unpack_arc(cch, metric, Dir::Fwd, tail, head, arc, &mut out);
        }

        // Backward half: meeting → target via bwd_pred. Each step y = pred(x) is
        // an up-arc y→x in rank space; unpack it backward (emits its head, x).
        let mut x = meeting;
        let mut y = self.bwd_pred[x as usize];
        while y != INVALID_ID {
            let arc = find_up_arc(cch, y, x).expect("backward up-arc on elim path");
            unpack_arc(cch, metric, Dir::Bwd, y, x, arc, &mut out);
            x = y;
            y = self.bwd_pred[y as usize];
        }
        // x is now the last node on the backward chain (== t in rank space).
        out.push(x);
        self.names.name_path(cch, &mut out, sources);
        out
    }

    /// Backward sweep from every target at once over the union of their
    /// ancestor chains, each target starting at its offset. A target that a
    /// nearer one reaches more cheaply keeps that predecessor instead.
    #[allow(clippy::many_single_char_names)]
    fn prepare_targets(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        targets: &[(u32, u32)],
        limit: u32,
    ) {
        self.trim_scratch();
        self.prepared_limit = limit;
        self.bwd_dist.recycle(0);
        self.bwd_pred.recycle(INVALID_ID);
        let up_first_out = cch.up_first_out;
        let up_head = cch.up_head;
        let backward = metric.backward;
        // As in `prepare_source`, a label above the limit is never written.
        let ceiling = limit.min(INF_WEIGHT - 1) + 1;
        self.chains.clear();
        let mut highest = 0;
        for &(target, offset) in targets {
            let t = cch.rank[target as usize];
            if offset < (self.bwd_dist[t as usize] ^ INF_WEIGHT).min(ceiling) {
                self.bwd_dist[t as usize] = offset ^ INF_WEIGHT;
                highest = highest.max(t);
                if !self.chains.contains(&t) {
                    self.chains.push(t);
                }
            }
        }
        while let Some(x) = next_chain_node(&mut self.chains, cch.elimination_tree_parent) {
            // Once no label lies at or above `x`, the rest is unreached.
            if x > highest {
                break;
            }
            let dx = self.bwd_dist[x as usize] ^ INF_WEIGHT;
            if dx >= ceiling {
                continue;
            }
            let from = up_first_out[x as usize] as usize;
            let to = up_first_out[x as usize + 1] as usize;
            for (&yv, &w) in up_head[from..to].iter().zip(&backward[from..to]) {
                let y = yv as usize;
                let cand = dx.saturating_add(w);
                if cand < (self.bwd_dist[y] ^ INF_WEIGHT).min(ceiling) {
                    self.bwd_dist[y] = cand ^ INF_WEIGHT;
                    self.bwd_pred[y] = x;
                    highest = highest.max(yv);
                }
            }
        }
        self.chains.clear();
    }

    /// Forward sweep from every source at once, meeting the prepared target
    /// labels: the first ancestor with the strictly smallest total wins.
    #[allow(clippy::many_single_char_names)]
    fn path_to_prepared_targets(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        sources: &[(u32, u32)],
        limit: u32,
    ) -> Option<(u32, Vec<u32>)> {
        debug_assert!(limit <= self.prepared_limit, "source limit exceeds the prepared sweep");
        self.fwd_dist.recycle(0);
        self.fwd_pred.recycle(INVALID_ID);
        let up_first_out = cch.up_first_out;
        let up_head = cch.up_head;
        let forward = metric.forward;
        let bound = limit.min(INF_WEIGHT - 1);
        self.chains.clear();
        let mut highest = 0;
        for &(source, offset) in sources {
            let s = cch.rank[source as usize];
            if offset <= bound && offset < self.fwd_dist[s as usize] ^ INF_WEIGHT {
                self.fwd_dist[s as usize] = offset ^ INF_WEIGHT;
                highest = highest.max(s);
                if !self.chains.contains(&s) {
                    self.chains.push(s);
                }
            }
        }
        let mut meeting = INVALID_ID;
        let mut best = INF_WEIGHT;
        while let Some(x) = next_chain_node(&mut self.chains, cch.elimination_tree_parent) {
            if x > highest {
                break;
            }
            let dx = self.fwd_dist[x as usize] ^ INF_WEIGHT;
            if dx == INF_WEIGHT {
                continue;
            }
            // As in `meet_prepared`, a label at or above the best meeting so
            // far can neither win nor lead to a winner.
            let ceiling = bound.min(best.saturating_sub(1)) + 1;
            if dx < ceiling {
                let from = up_first_out[x as usize] as usize;
                let to = up_first_out[x as usize + 1] as usize;
                for (&yv, &w) in up_head[from..to].iter().zip(&forward[from..to]) {
                    let y = yv as usize;
                    let cand = dx.saturating_add(w);
                    if cand < (self.fwd_dist[y] ^ INF_WEIGHT).min(ceiling) {
                        self.fwd_dist[y] = cand ^ INF_WEIGHT;
                        self.fwd_pred[y] = x;
                        highest = highest.max(yv);
                    }
                }
            }
            let bd = self.bwd_dist[x as usize] ^ INF_WEIGHT;
            if bd != INF_WEIGHT {
                let total = dx.saturating_add(bd);
                if total < best {
                    best = total;
                    meeting = x;
                }
            }
        }
        self.chains.clear();
        if meeting == INVALID_ID || best > limit {
            return None;
        }
        Some((best, self.unpack_meeting(cch, metric, meeting, sources.iter().map(|s| s.0))))
    }

    /// The cost and node count of the path [`Self::path_from_prepared_source`]
    /// returns, priced by `fold` without building it.
    fn fold_from_prepared_source<C: Copy, E>(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        (source, target): (u32, u32),
        fold: &mut PathFold<C>,
        pair: &mut impl FnMut(u32, u32) -> Result<C, E>,
    ) -> Result<Option<(C, usize)>, E> {
        if source == target {
            return Ok(Some((fold.zero, 1)));
        }
        let Some(meeting) = self.meet_prepared(cch, metric, target, INF_WEIGHT) else {
            return Ok(None);
        };
        self.forward_chain(meeting);
        let graph = (cch, metric, &self.names);
        let mut path = (fold.zero, 0, None);
        let mut next = source;
        for i in (1..self.up_path.len()).rev() {
            let (tail, head) = (self.up_path[i], self.up_path[i - 1]);
            let arc = find_up_arc(cch, tail, head).expect("forward up-arc on elim path");
            let run = fold.arc(graph, next, (Dir::Fwd, tail, head, arc), pair)?;
            fold.append(&mut path, run, pair)?;
            next = run.end;
        }
        let mut x = meeting;
        let mut y = self.bwd_pred[x as usize];
        while y != INVALID_ID {
            let arc = find_up_arc(cch, y, x).expect("backward up-arc on elim path");
            let run = fold.arc(graph, next, (Dir::Bwd, y, x, arc), pair)?;
            fold.append(&mut path, run, pair)?;
            next = run.end;
            x = y;
            y = self.bwd_pred[y as usize];
        }
        let last = Run { first: next, last: next, end: next, nodes: 1, cost: fold.zero };
        fold.append(&mut path, last, pair)?;
        Ok(Some((path.0, path.1)))
    }

    /// Prepares `source` once and folds the path to each target.
    fn fold_paths_from<C: Copy, E>(
        &mut self,
        cch: &CchView<'_>,
        metric: &MetricView,
        source: u32,
        targets: &[u32],
        fold: &mut PathFold<C>,
        pair: &mut impl FnMut(u32, u32) -> Result<C, E>,
    ) -> Result<Vec<Option<(C, usize)>>, E> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        self.prepare_source(cch, metric, source, INF_WEIGHT);
        targets
            .iter()
            .map(|&target| {
                self.fold_from_prepared_source(cch, metric, (source, target), fold, pair)
            })
            .collect()
    }
}

/// Shortest-path node sequence in ORIGINAL dense node ids, source first,
/// target last. Returns `None` if `target` is unreachable from `source`.
/// Self-pair (`source == target`) returns `Some(vec![source])`.
///
/// Pure-Rust port of routingkit's CCH node-path query: a bidirectional
/// elimination-tree search recording predecessors, followed by recursive
/// shortcut unpacking. Produces results byte-identical to the C++
/// `get_node_path` (verified by `mmap_unpack_matches_cpp_reference_over_200_pairs`).
///
/// This is a one-shot query: it allocates its scratch buffers and builds a
/// table of every node's original id per call. For repeated queries against the same CCH use
/// [`PathQuery`], which amortizes both away across calls — clearly faster than
/// the C++ oracle for repeated path queries. `node_path` is kept standalone
/// (rather than delegating to `PathQuery::new(..).path(..)`) because the
/// one-time `O(arc_count)` `up_head` validation in [`PathQuery::new`] would
/// regress this one-shot path meaningfully below C++ parity; see the benches.
///
/// # Panics
///
/// Panics via `expect` if the CCH structure is inconsistent (an arc recorded
/// in `fwd_pred` or `bwd_pred` is not found in the up-arc list). This should
/// never happen with a valid, routingkit-produced CCH bundle.
#[must_use]
#[allow(clippy::too_many_lines)] // faithful port of routingkit's path query — splitting obscures algorithm
#[allow(clippy::many_single_char_names)] // s,t,n,x,y,l: conventional rank-space node variables
#[allow(clippy::cast_possible_truncation)] // v < node_count ≤ u32::MAX by CCH invariant
pub fn node_path(cch: &CchView, metric: &MetricView, source: u32, target: u32) -> Option<Vec<u32>> {
    if source == target {
        return Some(vec![source]);
    }

    let n = cch.node_count() as usize;

    // Hoist borrowed slices so the inner relaxation loops index plain `&[u32]`s
    // and slice each node's arc range once — letting the compiler elide the
    // per-arc bounds checks on `up_head` and the weight arrays.
    let up_first_out = cch.up_first_out;
    let up_head = cch.up_head;
    let elim = cch.elimination_tree_parent;
    let forward = metric.forward;
    let backward = metric.backward;

    let s = cch.rank[source as usize];
    let t = cch.rank[target as usize];

    // Forward sweep from s (up-arcs, forward weights). Relax along the
    // elimination-tree ancestor chain of s, recording predecessors and
    // marking the forward search space. Mirrors routingkit's `run()`.
    let mut fwd_dist = vec![INF_WEIGHT; n];
    let mut fwd_pred = vec![INVALID_ID; n];
    let mut in_forward_search_space = vec![false; n];
    fwd_dist[s as usize] = 0;
    {
        let mut x = s;
        loop {
            in_forward_search_space[x as usize] = true;
            let dx = fwd_dist[x as usize];
            if dx != INF_WEIGHT {
                let from = up_first_out[x as usize] as usize;
                let to = up_first_out[x as usize + 1] as usize;
                let heads = &up_head[from..to];
                let weights = &forward[from..to];
                for (&yv, &w) in heads.iter().zip(weights) {
                    let y = yv as usize;
                    let cand = dx.saturating_add(w);
                    if cand < fwd_dist[y] {
                        fwd_dist[y] = cand;
                        fwd_pred[y] = x;
                    }
                }
            }
            let parent = elim[x as usize];
            if parent == INVALID_ID {
                break;
            }
            x = parent;
        }
    }

    // Backward sweep from t (up-arcs, backward weights), choosing the meeting
    // node EXACTLY as routingkit does: walk t's ancestor chain in order,
    // relaxing then — if x is in the forward search space — updating the
    // meeting node with a STRICT `<` test. This reproduces routingkit's
    // tie-break (first equal-cost ancestor wins) so node paths are
    // byte-identical to `get_node_path`.
    let mut bwd_dist = vec![INF_WEIGHT; n];
    let mut bwd_pred = vec![INVALID_ID; n];
    bwd_dist[t as usize] = 0;
    let mut meeting = INVALID_ID;
    let mut best = INF_WEIGHT;
    {
        let mut x = t;
        loop {
            let dx = bwd_dist[x as usize];
            if dx != INF_WEIGHT {
                let from = up_first_out[x as usize] as usize;
                let to = up_first_out[x as usize + 1] as usize;
                let heads = &up_head[from..to];
                let weights = &backward[from..to];
                for (&yv, &w) in heads.iter().zip(weights) {
                    let y = yv as usize;
                    let cand = dx.saturating_add(w);
                    if cand < bwd_dist[y] {
                        bwd_dist[y] = cand;
                        bwd_pred[y] = x;
                    }
                }
            }
            if in_forward_search_space[x as usize] {
                let fd = fwd_dist[x as usize];
                let bd = bwd_dist[x as usize];
                if fd != INF_WEIGHT && bd != INF_WEIGHT {
                    let l = fd.saturating_add(bd);
                    if l < best {
                        best = l;
                        meeting = x;
                    }
                }
            }
            let parent = cch.elimination_tree_parent[x as usize];
            if parent == INVALID_ID {
                break;
            }
            x = parent;
        }
    }

    if meeting == INVALID_ID || best == INF_WEIGHT {
        return None;
    }

    let mut out: Vec<u32> = Vec::new();

    // Forward half: chain source → meeting via fwd_pred (rank space).
    // up_path = [meeting, pred(meeting), ..., s]; unpack from top down so we
    // emit interior heads in source→target order.
    let mut up_path = vec![meeting];
    {
        let mut x = meeting;
        while fwd_pred[x as usize] != INVALID_ID {
            x = fwd_pred[x as usize];
            up_path.push(x);
        }
    }
    // up_path is [meeting, ..., s]; iterate i from high (near s) down to 1.
    for i in (1..up_path.len()).rev() {
        let tail = up_path[i]; // closer to s
        let head = up_path[i - 1]; // closer to meeting
        let arc = find_up_arc(cch, tail, head).expect("forward up-arc on elim path");
        unpack_arc(cch, metric, Dir::Fwd, tail, head, arc, &mut out);
    }

    // Backward half: meeting → target via bwd_pred. Each step y = pred(x) is
    // an up-arc y→x in rank space; unpack it backward (emits its head, x).
    {
        let mut x = meeting;
        let mut y = bwd_pred[x as usize];
        while y != INVALID_ID {
            let arc = find_up_arc(cch, y, x).expect("backward up-arc on elim path");
            unpack_arc(cch, metric, Dir::Bwd, y, x, arc, &mut out);
            x = y;
            y = bwd_pred[y as usize];
        }
        // x is now the last node on the backward chain (== t in rank space).
        out.push(x);
    }

    let table = inverse(cch.rank);
    for node in &mut out {
        *node = table[*node as usize];
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    struct Rows(crate::graph::Graph);
    impl Streets for Rows {
        fn heads(&self, node: u32) -> &[u32] {
            let at = |n: usize| self.0.first_out[n] as usize;
            &self.0.head[at(node as usize)..at(node as usize + 1)]
        }
    }

    #[test]
    fn names_found_along_streets_match_the_table() {
        let mut seed = 0x9e37_79b9_u32;
        let mut next = |bound: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % bound
        };
        for _ in 0..60 {
            let n = 2 + next(40);
            let mut graph = crate::graph::Graph { first_out: vec![0], head: vec![], weight: vec![] };
            for tail in 0..n {
                for _ in 0..next(4) {
                    let head = next(n);
                    if head != tail {
                        graph.head.push(head);
                        graph.weight.push(1 + next(4));
                    }
                }
                graph.first_out.push(u32::try_from(graph.head.len()).unwrap());
            }
            let mut order: Vec<u32> = (0..n).collect();
            for i in (1..order.len()).rev() {
                order.swap(i, next(u32::try_from(i).unwrap() + 1) as usize);
            }
            let hierarchy = crate::Cch::build(&graph, &order);
            let metric = hierarchy.customize(&graph.weight);
            let (view, weights) = (hierarchy.view(), metric.view());
            let mut table = PathQuery::new(&view);
            let rows = |graph| NodeNames::new(&view, NameTable::default()).along(std::sync::Arc::new(Rows(graph)));
            let names = rows(graph.clone());
            let mut along = PathQuery::with_names(&view, &names);
            // Streets that miss every arc still give the same paths.
            let empty = crate::graph::Graph { first_out: vec![0; n as usize + 1], head: vec![], weight: vec![] };
            let mut lost = PathQuery::with_names(&view, &rows(empty));
            let targets: Vec<u32> = (0..n).collect();
            for source in 0..n {
                let expected = table.paths_from(&weights, source, &targets);
                assert_eq!(along.paths_from(&weights, source, &targets), expected);
                assert_eq!(lost.paths_from(&weights, source, &targets), expected);
                let sources = [(source, 1), (next(n), next(3))];
                let target = [(next(n), 0), (next(n), 2)];
                table.prepare_targets(&weights, &target, 50);
                along.prepare_targets(&weights, &target, 50);
                assert_eq!(
                    along.path_to_prepared_targets(&weights, &sources, 50),
                    table.path_to_prepared_targets(&weights, &sources, 50)
                );
                let pair = |a: u32, b: u32| Ok::<_, ()>(u64::from(a) * 1_000_003 + u64::from(b));
                let (mut one, mut two) = (PathFold::new(0, |a, b| a + b), PathFold::new(0, |a, b| a + b));
                assert_eq!(
                    along.fold_paths_from(&weights, source, &targets, &mut one, pair),
                    table.fold_paths_from(&weights, source, &targets, &mut two, pair)
                );
            }
            assert_eq!(names.byte_length(), 0, "the streets named every node");
        }
    }

    #[test]
    fn encoded_labels_keep_the_last_finite_distance_and_exclude_infinity() {
        let graph = crate::graph::Graph {
            first_out: vec![0, 1, 2, 3, 3],
            head: vec![1, 2, 3],
            weight: vec![INF_WEIGHT - 2, 1, 1],
        };
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 2, 0, 3]] {
            let hierarchy = crate::Cch::build(&graph, &order);
            let metric = hierarchy.customize(&graph.weight);
            let (view, weights) = (hierarchy.view(), metric.view());
            let mut query = PathQuery::new(&view);
            assert_eq!(
                query.distance_matrix(&weights, &[0, 3], &[0, 1, 2, 3]),
                [0, INF_WEIGHT - 2, INF_WEIGHT - 1, INF_WEIGHT, INF_WEIGHT, INF_WEIGHT, INF_WEIGHT, 0]
            );
            assert_eq!(query.path(&weights, 0, 2), Some(vec![0, 1, 2]));
            assert_eq!(query.path(&weights, 0, 3), None);
            assert_eq!(
                query.paths_from_with_limit(&weights, 0, &[1, 2], INF_WEIGHT - 2),
                [Some(vec![0, 1]), None]
            );
        }
    }

    /// A 10-node cycle with a costly chord, persisted as mmappable bundles.
    ///
    /// Input arcs: 0→1 … 8→9 and 9→0 cost 1 each; the chord 0→5 costs 100.
    /// The shortest 0→5 path goes around the cycle (cost 5), forcing shortcut
    /// unpacking through contracted nodes.
    fn test_bundle_paths() -> (std::path::PathBuf, std::path::PathBuf) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let graph = crate::graph::Graph {
            first_out: vec![0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
            head: vec![1, 5, 2, 3, 4, 5, 6, 7, 8, 9, 0],
            weight: vec![1, 100, 1, 1, 1, 1, 1, 1, 1, 1, 1],
        };
        let order: Vec<u32> = (0u32..10).collect();
        let cch = crate::Cch::build(&graph, &order);
        let metric = cch.customize(&graph.weight);
        let dir = std::env::temp_dir().join(format!(
            "cch-path-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("test directory");
        let struct_path = dir.join("test.cch-struct");
        let metric_path = dir.join("test.cch-metric");
        cch.save_struct(&struct_path).expect("save_struct");
        metric.save(&metric_path).expect("save metric");
        (struct_path, metric_path)
    }

    /// Customized weight of the ORIGINAL arc (u,v): look up the up-arc u→v
    /// (forward weight) or the reverse up-arc v→u (backward weight). For this
    /// fixture all original arcs survive as CCH arcs in one direction.
    fn original_arc_weight(cch: &CchView, metric: &MetricView, u: u32, v: u32) -> u64 {
        let ru = cch.rank[u as usize];
        let rv = cch.rank[v as usize];
        let fwd = (cch.up_first_out[ru as usize]..cch.up_first_out[ru as usize + 1])
            .find(|&i| cch.up_head[i as usize] == rv)
            .map(|i| u64::from(metric.forward[i as usize]));
        let bwd = (cch.up_first_out[rv as usize]..cch.up_first_out[rv as usize + 1])
            .find(|&i| cch.up_head[i as usize] == ru)
            .map(|i| u64::from(metric.backward[i as usize]));
        fwd.or(bwd)
            .unwrap_or_else(|| panic!("no original CCH arc between rank {ru} and {rv}"))
    }

    /// Path endpoints must equal source/target; sum of original-arc weights
    /// must equal the query distance.
    #[test]
    fn path_query_endpoints_and_weight_match_distance() {
        use crate::bundle::{CchBundle, MetricBundle};
        use crate::query::distance_matrix;

        let (sp, mp) = test_bundle_paths();
        let cch_bundle = CchBundle::open(&sp).unwrap();
        let metric_bundle = MetricBundle::open(&mp).unwrap();
        let (cv, mv) = (cch_bundle.view(), metric_bundle.view());
        let (s, t) = (0u32, 5u32);
        let path = node_path(&cv, &mv, s, t).expect("reachable");
        assert_eq!(*path.first().unwrap(), s);
        assert_eq!(*path.last().unwrap(), t);
        let dist = distance_matrix(&cv, &mv, &[s], &[t])[0];
        let summed: u64 = path
            .windows(2)
            .map(|w| original_arc_weight(&cv, &mv, w[0], w[1]))
            .sum();
        assert_eq!(summed, u64::from(dist));
    }

    /// Self-pair returns `Some(vec![s])`.
    #[test]
    fn path_query_self_pair_is_single_node() {
        use crate::bundle::{CchBundle, MetricBundle};

        let (sp, mp) = test_bundle_paths();
        let cch_bundle = CchBundle::open(&sp).unwrap();
        let metric_bundle = MetricBundle::open(&mp).unwrap();
        let p = node_path(&cch_bundle.view(), &metric_bundle.view(), 0, 0).unwrap();
        assert_eq!(p, vec![0]);
    }

    /// Verify `original_arc_weight` handles the second loop (backward direction
    /// lookup). The path from 5 to 0 in the 10-node cycle includes arc 9→0,
    /// where rank(9) = 9 > rank(0) = 0, which forces the second loop in
    /// `original_arc_weight`.
    #[test]
    fn path_query_backward_arc_weight_lookup() {
        use crate::bundle::{CchBundle, MetricBundle};
        use crate::query::distance_matrix;

        let (sp, mp) = test_bundle_paths();
        let cch_bundle = CchBundle::open(&sp).unwrap();
        let metric_bundle = MetricBundle::open(&mp).unwrap();
        let (cv, mv) = (cch_bundle.view(), metric_bundle.view());
        let (s, t) = (5u32, 0u32);
        let path = node_path(&cv, &mv, s, t).expect("5→0 should be reachable");
        assert_eq!(*path.first().unwrap(), s);
        assert_eq!(*path.last().unwrap(), t);
        let dist = distance_matrix(&cv, &mv, &[s], &[t])[0];
        let summed: u64 = path
            .windows(2)
            .map(|w| original_arc_weight(&cv, &mv, w[0], w[1]))
            .sum();
        assert_eq!(summed, u64::from(dist));
    }

    /// All-pairs path validity: every reachable (s,t) pair on the 10-node
    /// fixture must produce a path whose endpoint matches and whose summed
    /// original-arc weight equals the query distance. This exercises more
    /// code paths including potential `Dir::Fwd` shortcuts.
    #[test]
    fn path_query_all_pairs_valid() {
        use crate::bundle::{CchBundle, MetricBundle};
        use crate::query::distance_matrix;

        let (sp, mp) = test_bundle_paths();
        let cch_bundle = CchBundle::open(&sp).unwrap();
        let metric_bundle = MetricBundle::open(&mp).unwrap();
        let (cv, mv) = (cch_bundle.view(), metric_bundle.view());
        let n = 10u32;

        for s in 0..n {
            for t in 0..n {
                if s == t {
                    continue;
                }
                // The 10-node cycle is strongly connected: every pair is reachable.
                let dist = distance_matrix(&cv, &mv, &[s], &[t])[0];
                let path = node_path(&cv, &mv, s, t).expect("reachable");
                assert_eq!(*path.first().unwrap(), s);
                assert_eq!(*path.last().unwrap(), t);
                let summed: u64 = path
                    .windows(2)
                    .map(|w| original_arc_weight(&cv, &mv, w[0], w[1]))
                    .sum();
                assert_eq!(summed, u64::from(dist), "path weight mismatch for {s}→{t}");
            }
        }
    }

    // -----------------------------------------------------------------------
    // PathQuery (buffer-reusing) tests
    // -----------------------------------------------------------------------

    /// `PathQuery::new` validates the invariant the hot-loop `get_unchecked`
    /// relies on (every `up_head` value `< node_count`) and rejects a malformed
    /// `CchView`, mirroring `query.rs::new_rejects_out_of_range_up_head`.
    #[test]
    #[should_panic(expected = "up_head contains a node id")]
    fn pathquery_new_rejects_out_of_range_up_head() {
        let view = CchView {
            rank: &[0], // node_count = 1
            elimination_tree_parent: &[INVALID_ID],
            up_first_out: &[0, 1],
            up_head: &[5], // 5 >= node_count (1) → invalid
            down_first_out: &[0, 1],
            down_head: &[0],
            down_to_up: &[0],
        };
        let _ = PathQuery::new(&view);
    }

    /// Self-pair on a reused `PathQuery` returns `Some(vec![s])` (and exercises
    /// the early-return branch before any reset).
    #[test]
    fn pathquery_self_pair_is_single_node() {
        use crate::bundle::{CchBundle, MetricBundle};

        let (sp, mp) = test_bundle_paths();
        let cch_bundle = CchBundle::open(&sp).unwrap();
        let metric_bundle = MetricBundle::open(&mp).unwrap();
        let (cv, mv) = (cch_bundle.view(), metric_bundle.view());
        let mut q = PathQuery::new(&cv);
        assert_eq!(q.path(&mv, 0, 0).unwrap(), vec![0]);
        // A self-pair must not corrupt a subsequent real query.
        assert_eq!(q.path(&mv, 0, 5), node_path(&cv, &mv, 0, 5));
    }

    /// Stale-state hunter: issue the SAME pair twice and DIFFERENT pairs
    /// interleaved on one `PathQuery`, asserting each `.path()` matches a fresh
    /// one-shot `node_path`. Catches buffer-reset bugs the sequential 200-pair
    /// run could mask.
    #[test]
    fn pathquery_repeated_and_interleaved_pairs_match_node_path() {
        use crate::bundle::{CchBundle, MetricBundle};

        let (sp, mp) = test_bundle_paths();
        let cch_bundle = CchBundle::open(&sp).unwrap();
        let metric_bundle = MetricBundle::open(&mp).unwrap();
        let (cv, mv) = (cch_bundle.view(), metric_bundle.view());

        let mut q = PathQuery::new(&cv);
        // Interleave: same pair twice, then alternate distinct pairs, then
        // revisit an earlier pair — every result must match a fresh node_path.
        let probes = [
            (0u32, 5u32),
            (0, 5), // same pair again — reset must be idempotent
            (5, 0),
            (3, 8),
            (0, 5), // revisit
            (8, 3),
            (7, 2),
            (3, 8), // revisit
            (1, 1), // self-pair in the middle
            (2, 9),
            (5, 0), // revisit
        ];
        for &(s, t) in &probes {
            assert_eq!(
                q.path(&mv, s, t),
                node_path(&cv, &mv, s, t),
                "reused PathQuery disagrees with one-shot node_path for ({s} -> {t})"
            );
        }
    }

    #[test]
    fn bounded_sweeps_skip_remote_pages_and_keep_the_inclusive_limit() {
        // Only the third arc reaches the distant page. It is one unit
        // beyond the first budget, in both directions of the search.
        let mut first_out = vec![3; 1026];
        first_out[0] = 0;
        let graph = crate::graph::Graph {
            first_out,
            head: vec![1, 2, 1024],
            weight: vec![0, 4, 5],
        };
        let order = (0..1025).collect::<Vec<_>>();
        let hierarchy = crate::Cch::build(&graph, &order);
        let metric = hierarchy.customize(&graph.weight);
        let (view, weights) = (hierarchy.view(), metric.view());
        let mut query = PathQuery::new(&view);
        assert_eq!(
            query.paths_from_with_limit(&weights, 0, &[1, 2, 1024], 4),
            [Some(vec![0, 1]), Some(vec![0, 2]), None]
        );
        let bounded = query.state.fwd_dist.byte_length();
        assert_eq!(query.paths_from_with_limit(&weights, 0, &[1024], 5), [Some(vec![0, 1024])]);
        assert!(query.state.fwd_dist.byte_length() > bounded);
        assert_eq!(query.paths_from_with_limit(&weights, 0, &[1, 2], 0), [Some(vec![0, 1]), None]);
    }

    #[test]
    fn bounded_paths_preserve_equal_cost_and_reuse() {
        use crate::bundle::{CchBundle, MetricBundle};
        let (sp, mp) = test_bundle_paths();
        let cch_bundle = CchBundle::open(&sp).unwrap();
        let metric_bundle = MetricBundle::open(&mp).unwrap();
        let (cv, mv) = (cch_bundle.view(), metric_bundle.view());
        let mut q = PathQuery::new(&cv);
        let targets = [5, 0, 4, 6, 5];
        let all = q.paths_from(&mv, 0, &targets);
        for limit in [5, 0, 4, 6] {
            let bounded = q.paths_from_with_limit(&mv, 0, &targets, limit);
            for (i, &target) in targets.iter().enumerate() {
                if target > limit {
                    assert!(bounded[i].is_none());
                } else {
                    assert_eq!(bounded[i], all[i]);
                }
            }
        }
        assert_eq!(q.paths_from(&mv, 0, &targets), all);
    }

    /// Bounded sweeps against the full one-shot sweep of `node_path` on random
    /// graphs with zero weights, parallel arcs and many equal-cost paths: each
    /// path within the limit is the same node sequence, and none beyond it.
    #[test]
    fn bounded_sweeps_match_full_sweeps_on_random_graphs() {
        use crate::query::distance_matrix;
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |bound: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            u32::try_from(state % u64::from(bound)).expect("below a u32 bound")
        };
        let (mut compared, mut bounded_out, mut found) = (0usize, 0usize, 0usize);
        for _ in 0..20 {
            let n = 8 + next(50);
            let mut arcs: Vec<(u32, u32, u32)> = Vec::new();
            for v in 0..n {
                for _ in 0..=next(3) {
                    let head = if next(4) == 0 { next(n) } else { (v + 1 + next(4)).min(n - 1) };
                    if head != v {
                        arcs.push((v, head, next(5)));
                    }
                }
            }
            arcs.sort_unstable();
            let mut first_out = vec![0u32; n as usize + 1];
            for &(tail, _, _) in &arcs {
                first_out[tail as usize + 1] += 1;
            }
            for v in 0..n as usize {
                first_out[v + 1] += first_out[v];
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
            let (cv, mv) = (cch.view(), metric.view());
            let mut q = PathQuery::new(&cv);
            for source in 0..n {
                let targets: Vec<u32> = (0..n).collect();
                let distances = distance_matrix(&cv, &mv, &[source], &targets);
                let full: Vec<_> =
                    targets.iter().map(|&t| node_path(&cv, &mv, source, t)).collect();
                let reachable: Vec<u32> =
                    distances.iter().copied().filter(|&d| d != INF_WEIGHT).collect();
                let mut limits = vec![0, 1, INF_WEIGHT, u32::MAX, next(12)];
                for _ in 0..6 {
                    let d = reachable[next(u32::try_from(reachable.len()).unwrap()) as usize];
                    limits.extend([d, d.saturating_sub(1), d + 1]);
                }
                for limit in limits {
                    let bounded = q.paths_from_with_limit(&mv, source, &targets, limit);
                    for (i, path) in bounded.into_iter().enumerate() {
                        let expected = if distances[i] <= limit && distances[i] != INF_WEIGHT {
                            full[i].clone()
                        } else {
                            None
                        };
                        assert_eq!(path, expected, "source {source} target {i} limit {limit}");
                        compared += 1;
                        if expected.is_some() {
                            found += 1;
                        } else if full[i].is_some() {
                            bounded_out += 1;
                        }
                    }
                }
                for &t in &targets {
                    assert_eq!(q.path(&mv, source, t), full[t as usize]);
                }
            }
        }
        assert!(
            compared > 100_000 && found > 20_000 && bounded_out > 20_000,
            "{compared} {found} {bounded_out}"
        );
    }

    /// Many-to-one paths on random graphs with zero weights, parallel arcs
    /// and shared chains: each distance is the smallest offset-inclusive
    /// pair distance within the limit, and each path runs from one of the
    /// sources to one of the targets along original arcs that price it.
    #[test]
    fn prepared_target_paths_match_offset_distances_on_random_graphs() {
        use crate::query::distance_matrix;
        let mut state = 0xD1B5_4A32_D192_ED03u64;
        let mut next = |bound: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            u32::try_from(state % u64::from(bound)).expect("below a u32 bound")
        };
        let (mut found, mut missed, mut reused) = (0usize, 0usize, 0usize);
        for _ in 0..40 {
            let n = 6 + next(40);
            let mut arcs: Vec<(u32, u32, u32)> = Vec::new();
            for v in 0..n {
                for _ in 0..=next(3) {
                    let head = if next(4) == 0 { next(n) } else { (v + 1 + next(4)).min(n - 1) };
                    if head != v {
                        arcs.push((v, head, next(6)));
                    }
                }
            }
            arcs.sort_unstable();
            let mut first_out = vec![0u32; n as usize + 1];
            for &(tail, _, _) in &arcs {
                first_out[tail as usize + 1] += 1;
            }
            for v in 0..n as usize {
                first_out[v + 1] += first_out[v];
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
            let (cv, mv) = (cch.view(), metric.view());
            let arc_weight = |u: u32, v: u32| {
                arcs.iter()
                    .filter(|a| a.0 == u && a.1 == v)
                    .map(|a| a.2)
                    .min()
                    .expect("consecutive path nodes share an original arc")
            };
            let mut q = PathQuery::new(&cv);
            let seeds = |next: &mut dyn FnMut(u32) -> u32, count: u32| -> Vec<(u32, u32)> {
                (0..1 + next(count)).map(|_| (next(n), next(8))).collect()
            };
            for _ in 0..8 {
                let targets = seeds(&mut next, 3);
                let limit = [INF_WEIGHT, next(20), next(8)][next(3) as usize];
                q.prepare_targets(&mv, &targets, limit);
                for _ in 0..12 {
                    let sources = seeds(&mut next, 3);
                    let mut expected = INF_WEIGHT;
                    for &(s, a) in &sources {
                        for &(t, b) in &targets {
                            let d = distance_matrix(&cv, &mv, &[s], &[t])[0];
                            if d != INF_WEIGHT {
                                expected = expected.min(a + d + b);
                            }
                        }
                    }
                    let Some((distance, path)) = q.path_to_prepared_targets(&mv, &sources, limit)
                    else {
                        assert!(expected == INF_WEIGHT || expected > limit, "missed {expected} within {limit}");
                        missed += 1;
                        continue;
                    };
                    assert_eq!(distance, expected);
                    let (first, last) = (path[0], *path.last().unwrap());
                    let start = sources.iter().filter(|s| s.0 == first).map(|s| s.1).min();
                    let end = targets.iter().filter(|t| t.0 == last).map(|t| t.1).min();
                    let priced: u32 = path.windows(2).map(|w| arc_weight(w[0], w[1])).sum();
                    assert_eq!(start.unwrap() + priced + end.unwrap(), distance, "{path:?}");
                    found += 1;
                }
                // A different query on the same scratch replaces the sweep.
                if next(2) == 0 {
                    let (s, t) = (next(n), next(n));
                    assert_eq!(q.path(&mv, s, t), node_path(&cv, &mv, s, t));
                    reused += 1;
                }
            }
        }
        assert!(found > 1_000 && missed > 100 && reused > 50, "{found} {missed} {reused}");
    }

    /// Folded costs equal summing the pairs of each returned node path, with
    /// one fold reused across sources, and a failing pair fails exactly the
    /// calls whose paths contain it.
    #[test]
    fn folded_paths_match_node_paths_on_random_graphs() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |bound: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            u32::try_from(state % u64::from(bound)).expect("below a u32 bound")
        };
        // Distinct per ordered pair, so a misplaced or missing pair changes the sum.
        let price = |u: u32, v: u32| {
            (u64::from(u) << 32 | u64::from(v)).wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        let (mut paths, mut failing, mut shared) = (0usize, 0usize, 0usize);
        for _ in 0..40 {
            let n = 8 + next(60);
            let mut arcs: Vec<(u32, u32, u32)> = Vec::new();
            for v in 0..n {
                for _ in 0..=next(3) {
                    let head = if next(4) == 0 { next(n) } else { (v + 1 + next(4)).min(n - 1) };
                    if head != v {
                        arcs.push((v, head, next(5)));
                    }
                }
            }
            arcs.sort_unstable();
            let mut first_out = vec![0u32; n as usize + 1];
            for &(tail, _, _) in &arcs {
                first_out[tail as usize + 1] += 1;
            }
            for v in 0..n as usize {
                first_out[v + 1] += first_out[v];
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
            let (cv, mv) = (cch.view(), metric.view());
            let mut q = PathQuery::new(&cv);
            let mut owned = OwnedPathQuery::new(crate::Cch::build(&graph, &order));
            let mut fold = PathFold::new(0u64, u64::wrapping_add);
            let mut owned_fold = PathFold::new(0u64, u64::wrapping_add);
            let targets: Vec<u32> = (0..n).collect();
            for source in 0..n {
                let expected: Vec<Option<(u64, usize)>> = targets
                    .iter()
                    .map(|&t| {
                        q.path(&mv, source, t).map(|nodes| {
                            let cost = nodes
                                .windows(2)
                                .fold(0u64, |sum, w| sum.wrapping_add(price(w[0], w[1])));
                            (cost, nodes.len())
                        })
                    })
                    .collect();
                let priced = |u, v| Ok::<_, ()>(price(u, v));
                let runs_before = fold.runs.len();
                assert_eq!(
                    q.fold_paths_from(&mv, source, &targets, &mut fold, priced),
                    Ok(expected.clone())
                );
                if runs_before > 0 {
                    shared += 1;
                }
                assert_eq!(
                    owned.fold_paths_from(&mv, source, &targets, &mut owned_fold, priced),
                    Ok(expected.clone())
                );
                paths += expected.iter().flatten().count();
                // Fail one pair drawn from a path to this source's targets.
                let Some(nodes) = (0..n)
                    .map(|t| q.path(&mv, source, (t + next(n)) % n))
                    .find_map(|path| path.filter(|nodes| nodes.len() >= 2))
                else {
                    continue;
                };
                let at = next(u32::try_from(nodes.len() - 1).unwrap()) as usize;
                let bad = (nodes[at], nodes[at + 1]);
                let uses_bad = targets.iter().any(|&t| {
                    q.path(&mv, source, t)
                        .is_some_and(|p| p.windows(2).any(|w| (w[0], w[1]) == bad))
                });
                let mut fresh = PathFold::new(0u64, u64::wrapping_add);
                let result = q.fold_paths_from(&mv, source, &targets, &mut fresh, |u, v| {
                    if (u, v) == bad { Err((u, v)) } else { Ok(price(u, v)) }
                });
                assert_eq!(result.is_err(), uses_bad, "source {source} pair {bad:?}");
                failing += usize::from(result.is_err());
            }
        }
        assert!(paths > 10_000 && failing > 200 && shared > 1_000, "{paths} {failing} {shared}");
    }

    /// Parity over assorted pairs: `PathQuery::path` == `node_path` (free fn).
    /// All reachable pairs of the 10-node fixture through one reused query.
    #[test]
    fn pathquery_all_pairs_match_node_path() {
        use crate::bundle::{CchBundle, MetricBundle};

        let (sp, mp) = test_bundle_paths();
        let cch_bundle = CchBundle::open(&sp).unwrap();
        let metric_bundle = MetricBundle::open(&mp).unwrap();
        let (cv, mv) = (cch_bundle.view(), metric_bundle.view());

        let mut q = PathQuery::new(&cv);
        for s in 0..10u32 {
            for t in 0..10u32 {
                assert_eq!(
                    q.path(&mv, s, t),
                    node_path(&cv, &mv, s, t),
                    "mismatch for ({s} -> {t})"
                );
            }
        }
    }
}
