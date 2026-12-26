//! Street distances from many places to the same targets.
//!
//! A shortest way over a contraction hierarchy climbs from where it starts and
//! then descends to where it ends, and what lies above a node is known in
//! advance. All that lies above the targets is listed once, in the order the
//! ways descend. Each pass over it serves up to [`LANES`] starting places side
//! by side.

use cch::INF_WEIGHT;
use cch::bundle::CchView;
use cch::paged::PagedVec;

/// Starting places in one pass: the distances of a node fill a cache line.
pub(crate) const LANES: usize = 16;
const NOWHERE: u32 = u32::MAX;

/// Nodes and all above them, each behind everything above it.
struct Above {
    /// Each node's place in `order`.
    places: PagedVec<u32>,
    order: Vec<u32>,
    chain: Vec<u32>,
}

impl Above {
    fn new() -> Self {
        Self {
            places: PagedVec::new(0, NOWHERE),
            order: Vec::new(),
            chain: Vec::new(),
        }
    }

    fn begin(&mut self, node_count: usize) {
        if self.places.len() == node_count {
            self.places.recycle(NOWHERE);
        } else {
            self.places = PagedVec::new(node_count, NOWHERE);
        }
        self.order.clear();
    }

    /// The place of a node, given by its rank.
    fn add(&mut self, cch: &CchView<'_>, rank: u32) -> u32 {
        let mut node = rank;
        while node != u32::MAX && self.places[node as usize] == NOWHERE {
            self.chain.push(node);
            node = cch.elimination_tree_parent[node as usize];
        }
        while let Some(node) = self.chain.pop() {
            self.places[node as usize] = self.order.len() as u32;
            self.order.push(node);
        }
        self.places[rank as usize]
    }

    fn byte_length(&self) -> usize {
        self.places.byte_length() + (self.order.capacity() + self.chain.capacity()) * 4
    }
}

/// What one street index keeps for its sweeps.
pub(crate) struct StreetSweep {
    above: Above,
    targets: Vec<u32>,
    starts: Above,
    climbed: Vec<u32>,
    distances: Vec<u32>,
}

impl StreetSweep {
    pub fn new() -> Self {
        Self {
            above: Above::new(),
            targets: Vec::new(),
            starts: Above::new(),
            climbed: Vec::new(),
            distances: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.above.order.is_empty()
    }

    pub fn byte_length(&self) -> usize {
        self.above.byte_length()
            + self.starts.byte_length()
            + (self.targets.capacity() + self.climbed.capacity() + self.distances.capacity())
                * size_of::<u32>()
    }

    /// Passes toward `targets`, over the weights of climbing and descending.
    pub fn toward<'a>(
        &'a mut self,
        cch: &'a CchView<'a>,
        climb: &'a [u32],
        descent: &'a [u32],
        targets: &[u32],
    ) -> Toward<'a> {
        let node_count = cch.node_count() as usize;
        self.above.begin(node_count);
        self.targets.clear();
        for &node in targets {
            let place = self.above.add(cch, cch.rank[node as usize]);
            self.targets.push(place);
        }
        Toward {
            sweep: self,
            cch,
            climb,
            descent,
        }
    }
}

pub(crate) struct Toward<'a> {
    sweep: &'a mut StreetSweep,
    cch: &'a CchView<'a>,
    climb: &'a [u32],
    descent: &'a [u32],
}

impl Toward<'_> {
    /// The distances to every target from up to [`LANES`] places, target by
    /// target. Each place has nodes to start from and how far each of them is.
    /// Nothing is searched past `limit`: what lies farther may read as out of
    /// reach. A row may be wider than the places, and is out of reach there.
    pub fn pass(&mut self, places: &[Vec<(u32, u32)>], limit: u32) -> impl Iterator<Item = &[u32]> {
        let width = places.len().next_power_of_two();
        match width {
            1 => self.sweep::<1>(places, limit),
            2 => self.sweep::<2>(places, limit),
            4 => self.sweep::<4>(places, limit),
            8 => self.sweep::<8>(places, limit),
            LANES => self.sweep::<LANES>(places, limit),
            _ => unreachable!("a pass serves at most {LANES} places"),
        }
        let StreetSweep {
            targets, distances, ..
        } = &*self.sweep;
        targets
            .iter()
            .map(move |&place| &distances[place as usize * width..][..width])
    }

    fn sweep<const W: usize>(&mut self, places: &[Vec<(u32, u32)>], limit: u32) {
        let cch = self.cch;
        let StreetSweep {
            above,
            starts,
            climbed,
            distances,
            ..
        } = &mut *self.sweep;
        starts.begin(cch.node_count() as usize);
        for &(node, _) in places.iter().flatten() {
            starts.add(cch, cch.rank[node as usize]);
        }
        climbed.clear();
        climbed.resize(starts.order.len() * W, INF_WEIGHT);
        let (climbed, _) = climbed.as_chunks_mut::<W>();
        for (lane, places) in places.iter().enumerate() {
            for &(node, distance) in places {
                let place = starts.places[cch.rank[node as usize] as usize];
                let nearest = &mut climbed[place as usize][lane];
                *nearest = distance.min(*nearest);
            }
        }
        // Two distances, reachable or not, add up to less than 2^32.
        for (place, &node) in starts.order.iter().enumerate().rev() {
            let own = climbed[place];
            if own.iter().all(|&distance| distance > limit) {
                continue;
            }
            for (head, weight) in arcs(cch, self.climb, node) {
                nearer(&mut climbed[starts.places[head] as usize], &own, weight);
            }
        }
        distances.resize(above.order.len() * W, INF_WEIGHT);
        let (distances, _) = distances.as_chunks_mut::<W>();
        for (place, &node) in above.order.iter().enumerate() {
            let mut own = match starts.places[node as usize] {
                NOWHERE => [INF_WEIGHT; W],
                start => climbed[start as usize],
            };
            let (higher, rest) = distances.split_at_mut(place);
            for (head, weight) in arcs(cch, self.descent, node) {
                nearer(&mut own, &higher[above.places[head] as usize], weight);
            }
            rest[0] = own;
        }
    }
}

/// The arcs above a node.
#[inline(always)]
fn arcs<'a>(
    cch: &'a CchView<'a>,
    weights: &'a [u32],
    node: u32,
) -> impl Iterator<Item = (usize, u32)> + 'a {
    let arcs =
        cch.up_first_out[node as usize] as usize..cch.up_first_out[node as usize + 1] as usize;
    cch.up_head[arcs.clone()]
        .iter()
        .zip(&weights[arcs])
        .map(|(&head, &weight)| (head as usize, weight))
}

#[inline(always)]
fn nearer<const W: usize>(own: &mut [u32; W], from: &[u32; W], weight: u32) {
    for (own, &from) in own.iter_mut().zip(from) {
        *own = (*own).min(from + weight);
    }
}
