//! What a street surface search knows about each reached node.
//!
//! Labels settle in time order, so when the first one at a node can walk every
//! street leaving it to the end, no later label adds anything to those
//! streets. They then need no records: each follows from that first label.
//! Only the exceptions are recorded, namely streets a seed starts part-way
//! along and streets cut short by the walking or time limit.
use super::*;
use std::ops::Range;

const PAGE: usize = 256;
const INDEX: u32 = (1 << 30) - 1;
const RECORDED: u32 = 1 << 30;
const WHOLE: u32 = 1 << 31;

#[derive(Clone, Copy)]
pub(super) struct ReachedNode {
    /// Newest label on this node's frontier.
    pub(super) frontier: u32,
    /// First settled label, with the two flags above it.
    first: u32,
    /// Walk of the first settled label, rounded up, while it is on the
    /// frontier. Every later label arrives no earlier, so one that has walked
    /// at least this far is covered.
    covered_walk_m: f32,
}

impl ReachedNode {
    const EMPTY: Self = Self {
        frontier: u32::MAX,
        first: INDEX,
        covered_walk_m: f32::INFINITY,
    };

    #[inline(always)]
    pub(super) fn first(self) -> Option<u32> {
        (self.first & INDEX != INDEX).then_some(self.first & INDEX)
    }

    /// Whether the first settled label walked every street leaving here.
    #[inline(always)]
    pub(super) fn whole(self) -> bool {
        self.first & WHOLE != 0
    }

    /// Whether a street leaving here may have records of its own.
    #[inline(always)]
    pub(super) fn recorded(self) -> bool {
        self.first & RECORDED != 0
    }

    #[inline(always)]
    pub(super) fn covers(self, walk_distance_m: f64) -> bool {
        walk_distance_m >= f64::from(self.covered_walk_m)
    }

    pub(super) fn settle(&mut self, label: u32, walk_distance_m: f64, whole: bool) {
        debug_assert!(label < INDEX);
        self.first = self.first & RECORDED | label | if whole { WHOLE } else { 0 };
        let rounded = walk_distance_m as f32;
        self.covered_walk_m = if f64::from(rounded) < walk_distance_m {
            rounded.next_up()
        } else {
            rounded
        };
    }

    /// A label left the frontier.
    pub(super) fn retire(&mut self, label: u32) {
        if self.first() == Some(label) {
            self.covered_walk_m = f32::INFINITY;
        }
    }
}

type Page = Box<[ReachedNode; PAGE]>;

/// Node states in ID order. Only reached neighborhoods allocate pages.
pub(super) struct ReachedNodes {
    pages: Vec<Option<Page>>,
}

impl ReachedNodes {
    pub(super) fn new(nodes: usize) -> Self {
        Self {
            pages: (0..nodes.div_ceil(PAGE)).map(|_| None).collect(),
        }
    }

    pub(super) fn pages(&self) -> usize {
        self.pages.len()
    }

    #[inline]
    pub(super) fn get(&self, node: u32) -> ReachedNode {
        self.pages[node as usize / PAGE]
            .as_ref()
            .map_or(ReachedNode::EMPTY, |page| page[node as usize % PAGE])
    }

    #[inline]
    pub(super) fn get_mut(&mut self, node: u32) -> &mut ReachedNode {
        let page = self.pages[node as usize / PAGE]
            .get_or_insert_with(|| Box::new([ReachedNode::EMPTY; PAGE]));
        &mut page[node as usize % PAGE]
    }

    pub(super) fn iter(&self, pages: Range<usize>) -> impl Iterator<Item = (u32, ReachedNode)> {
        pages.flat_map(move |index| {
            self.pages[index]
                .iter()
                .flat_map(|page| page.iter())
                .enumerate()
                .map(move |(slot, &node)| ((index * PAGE + slot) as u32, node))
        })
    }

    /// First node of a page.
    pub(super) fn page_start(page: usize) -> usize {
        page * PAGE
    }
}

/// Labels, node frontiers and the recorded streets of one search.
pub(super) struct Reached {
    pub(super) nodes: ReachedNodes,
    pub(super) labels: SurfaceRecords<SurfaceLabel>,
    pub(super) recorded: Profiles,
    /// Streets that follow from their node's first settled label.
    pub(super) derived: usize,
}

impl Reached {
    pub(super) fn new(nodes: usize, edges: usize) -> Self {
        Self {
            nodes: ReachedNodes::new(nodes),
            labels: SurfaceRecords::new(),
            recorded: Profiles::new(edges),
            derived: 0,
        }
    }

    pub(super) fn record(&mut self, segment: Segment, input: &StreetSurfaceInput) {
        self.nodes.get_mut(segment.from_node).first |= RECORDED;
        self.recorded.push(segment, input);
    }

    /// Every reached street from some pages of nodes, in edge order. The
    /// recorded ones are given, also in edge order.
    pub(super) fn streets<'a, const ENDPOINTS: bool, R: Iterator<Item = Segment>>(
        &'a self,
        graph: &'a StreetGraph<'_, ENDPOINTS>,
        minutes_per_meter: f64,
        pages: Range<usize>,
        mut recorded: R,
    ) -> Streets<'a, R> {
        Streets {
            reached: self,
            edge_offsets: graph.edge_offsets,
            edge_distances_m: graph.edge_distances_m,
            minutes_per_meter,
            pages,
            page: &[],
            first_node: 0,
            node: 0,
            edges: 0..0,
            start_minutes: 0.0,
            start_walk_m: 0.0,
            seed: 0,
            next: recorded.next(),
            recorded,
        }
    }
}

pub(super) struct Streets<'a, R> {
    reached: &'a Reached,
    edge_offsets: &'a [u32],
    edge_distances_m: &'a [f64],
    minutes_per_meter: f64,
    /// Pages after the current one, and its nodes not yet visited.
    pages: Range<usize>,
    page: &'a [ReachedNode],
    first_node: u32,
    /// Node whose streets are being derived, and its first settled label.
    node: u32,
    edges: Range<usize>,
    start_minutes: f64,
    start_walk_m: f64,
    seed: u32,
    next: Option<Segment>,
    recorded: R,
}

impl<R> Streets<'_, R> {
    /// Move to the next node whose streets were all walked whole.
    fn next_node(&mut self) -> bool {
        loop {
            while let Some((node, rest)) = self.page.split_first() {
                let id = self.first_node;
                self.page = rest;
                self.first_node += 1;
                if node.whole() {
                    let label = &self.reached.labels[(node.first & INDEX) as usize];
                    self.node = id;
                    self.edges = self.edge_offsets[id as usize] as usize
                        ..self.edge_offsets[id as usize + 1] as usize;
                    self.start_minutes = label.duration_minutes;
                    self.start_walk_m = label.walk_distance_m;
                    self.seed = label.seed_index;
                    return true;
                }
            }
            let Some(page) = self.pages.next() else {
                return false;
            };
            if let Some(nodes) = &self.reached.nodes.pages[page] {
                self.page = &nodes[..];
                self.first_node = (page * PAGE) as u32;
            }
        }
    }
}

impl<R: Iterator<Item = Segment>> Iterator for Streets<'_, R> {
    type Item = Segment;

    #[inline]
    fn next(&mut self) -> Option<Segment> {
        if self.edges.is_empty() && !self.next_node() {
            let last = self.next;
            self.next = self.recorded.next();
            return last;
        }
        let edge = self.edges.start;
        if let Some(recorded) = self.next
            && recorded.edge <= edge
        {
            if recorded.edge == edge {
                // Its records replace the derived street.
                self.edges.start += 1;
            }
            self.next = self.recorded.next();
            return Some(recorded);
        }
        self.edges.start += 1;
        let length = self.edge_distances_m[edge];
        Some(Segment {
            edge,
            from_node: self.node,
            start: 0.0,
            end: 1.0,
            start_minutes: self.start_minutes,
            end_minutes: self.start_minutes + length * self.minutes_per_meter,
            end_walk_m: self.start_walk_m + length,
            seed: self.seed,
        })
    }
}
