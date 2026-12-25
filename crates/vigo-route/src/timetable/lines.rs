//! The day's vehicles grouped into lines, and the rides a search takes on
//! them. The timetable keeps runs in short pieces, and many share their
//! stops: all vehicles of a route, and each round trip of one that serves it
//! all day. A line holds pieces with the same stops and permissions, none of
//! which overtakes another. Of the pieces a rider can be on, only the first
//! matters at a line's stops: the others are nowhere sooner. But each goes on
//! with its own run, and may be the first in the line of its next piece.
//!
//! This dominance is only for times. The final journey search still considers
//! all feasible runs, including later ones with less walking.
use super::arrays::Array;
use super::*;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) const NEVER: u32 = u32::MAX;
/// Smaller timetables are scanned faster than their lines are searched.
const MIN_SEGMENTS: usize = 8192;
/// More lines are always correct. Pieces that keep overtaking each other must
/// not make every new one of them search a long chain.
const MAX_TRIED: usize = 32;

/// How a piece relates to the one before it in its run.
const FOLLOWS: u32 = 1 << 31;
/// The vehicle moves to another stop before it, where riders may leave.
const MOVES: u32 = 1 << 30;
const LINE: u32 = MOVES - 1;

#[derive(Clone, Copy)]
struct Line {
    shape: (u32, u32),
    first_slot: u32,
    slots: u32,
    /// Whether any of its pieces begins after a move.
    moves: bool,
}

/// A line at a stop. When its first and last pieces leave there, or arrive,
/// tells without visiting the line whether it can be of use.
#[derive(Clone, Copy, Default)]
struct Visit {
    line: u32,
    /// Its hop from or to the stop. `NEVER` for leaving a vehicle that has
    /// moved to the stop, before it goes on from there.
    hop: u32,
    earliest: u32,
    latest: u32,
}

pub(super) struct Lines {
    lines: Vec<Line>,
    /// The lines' pieces, one line after another, in order of departure. A
    /// piece's index here is its slot.
    pieces: Vec<u32>,
    starts: Vec<u32>,
    /// Each piece's line, with `FOLLOWS` and `MOVES`, and its slot.
    places: Vec<[u32; 2]>,
    board_offset: Vec<u32>,
    boards: Vec<Visit>,
    exit_offset: Vec<u32>,
    exits: Vec<Visit>,
}

/// Where each entry's items start, given how many it has.
fn offsets(counts: Vec<u32>) -> Vec<u32> {
    let mut offsets = counts;
    let mut total = 0;
    for offset in &mut offsets {
        total += std::mem::replace(offset, total);
    }
    offsets.push(total);
    offsets
}

/// Sort `visits` to their stops.
fn by_stop(visits: Vec<(u32, Visit)>, stop_count: usize) -> (Vec<u32>, Vec<Visit>) {
    let mut counts = vec![0; stop_count];
    for (stop, _) in &visits {
        counts[*stop as usize] += 1;
    }
    let offset = offsets(counts);
    let mut next = offset.clone();
    let mut sorted = vec![Visit::default(); visits.len()];
    for (stop, visit) in visits {
        let at = &mut next[stop as usize];
        sorted[*at as usize] = visit;
        *at += 1;
    }
    (offset, sorted)
}

impl Lines {
    pub fn new(k: &Calls, stop_count: usize) -> Option<Self> {
        if k.len() < MIN_SEGMENTS {
            return None;
        }
        struct Open {
            shape: (u32, u32),
            last: u32,
            count: u32,
            previous: u32,
            /// The fewest pieces before one of these in its run.
            depth: u32,
        }
        let count = k.piece_count();
        let mut order: Vec<u32> = (0..count as u32).collect();
        order.sort_unstable_by_key(|&piece| (k.start(piece), piece));
        let mut depth = vec![0; count];
        let mut places = vec![[0; 2]; count];
        for piece in 0..count {
            let (follows, moves) = k.follows(piece as u32);
            if follows {
                depth[piece] = depth[piece - 1] + 1;
                places[piece][0] = FOLLOWS | if moves { MOVES } else { 0 };
            }
        }
        let mut open: Vec<Open> = Vec::new();
        let mut line_of = vec![0; count];
        // The latest line of each shape.
        let mut latest: HashMap<(u32, u32), u32> = HashMap::new();
        for &piece in &order {
            let shape = k.shape(piece);
            let latest = latest.entry(shape).or_insert(NEVER);
            let mut line = *latest;
            let mut tried = 0;
            while line != NEVER && !k.never_later(open[line as usize].last, piece) {
                tried += 1;
                line = if tried == MAX_TRIED {
                    NEVER
                } else {
                    open[line as usize].previous
                };
            }
            if line == NEVER {
                line = open.len() as u32;
                open.push(Open {
                    shape,
                    last: piece,
                    count: 0,
                    previous: *latest,
                    depth: NEVER,
                });
                *latest = line;
            }
            let open = &mut open[line as usize];
            open.last = piece;
            open.count += 1;
            open.depth = open.depth.min(depth[piece as usize]);
            line_of[piece as usize] = line;
        }
        drop((latest, depth));
        // Vehicles mostly go on to lines with a higher number, so a search in
        // that order rarely visits a line twice.
        let mut by_depth: Vec<u32> = (0..open.len() as u32).collect();
        by_depth.sort_by_key(|&line| open[line as usize].depth);
        let mut number = vec![0; open.len()];
        for (new, &old) in by_depth.iter().enumerate() {
            number[old as usize] = new as u32;
        }
        let first_slot = offsets(by_depth.iter().map(|&l| open[l as usize].count).collect());
        let mut lines: Vec<Line> = by_depth
            .iter()
            .zip(&first_slot)
            .map(|(&old, &first_slot)| Line {
                shape: open[old as usize].shape,
                first_slot,
                slots: open[old as usize].count,
                moves: false,
            })
            .collect();
        drop(open);
        let mut next = first_slot;
        let mut pieces = vec![0; count];
        for &piece in &order {
            let line = number[line_of[piece as usize] as usize];
            let slot = &mut next[line as usize];
            let place = &mut places[piece as usize];
            lines[line as usize].moves |= place[0] & MOVES != 0;
            place[0] |= line;
            place[1] = *slot;
            pieces[*slot as usize] = piece;
            *slot += 1;
        }
        drop((order, line_of, next));
        let starts = pieces.iter().map(|&piece| k.start(piece)).collect();

        let (mut boards, mut exits) = (Vec::new(), Vec::new());
        for (id, line) in lines.iter().enumerate() {
            let own = &pieces[line.first_slot as usize..][..line.slots as usize];
            let [first, last] = [own[0], own[own.len() - 1]].map(|piece| k.ride(piece));
            let visit = |hop: u32, earliest, latest| Visit {
                line: id as u32,
                hop,
                earliest,
                latest,
            };
            let hops = k.hops(line.shape);
            if line.moves {
                exits.push((
                    hops[0].from,
                    visit(NEVER, first.departure(0), last.departure(0)),
                ));
            }
            for (i, hop) in hops.iter().enumerate() {
                if hop.can_board() {
                    let visit = visit(i as u32, first.departure(i), last.departure(i));
                    boards.push((hop.from, visit));
                }
                if hop.can_alight() {
                    exits.push((hop.to, visit(i as u32, first.arrival(i), last.arrival(i))));
                }
            }
        }
        let (board_offset, boards) = by_stop(boards, stop_count);
        let (exit_offset, exits) = by_stop(exits, stop_count);
        lines.shrink_to_fit();
        Some(Self {
            lines,
            pieces,
            starts,
            places,
            board_offset,
            boards,
            exit_offset,
            exits,
        })
    }

    pub fn byte_length(&self) -> usize {
        column_bytes(&self.lines)
            + column_bytes(&self.pieces)
            + column_bytes(&self.starts)
            + column_bytes(&self.places)
            + column_bytes(&self.board_offset)
            + column_bytes(&self.boards)
            + column_bytes(&self.exit_offset)
            + column_bytes(&self.exits)
    }

    #[inline(always)]
    fn boards_at(&self, stop: usize) -> &[Visit] {
        &self.boards[self.board_offset[stop] as usize..self.board_offset[stop + 1] as usize]
    }

    #[inline(always)]
    fn exits_at(&self, stop: usize) -> &[Visit] {
        &self.exits[self.exit_offset[stop] as usize..self.exit_offset[stop + 1] as usize]
    }

    /// A line's pieces and when they depart.
    #[inline(always)]
    fn pieces(&self, line: &Line) -> (&[u32], &[u32]) {
        let slots = line.first_slot as usize..(line.first_slot + line.slots) as usize;
        (&self.pieces[slots.clone()], &self.starts[slots])
    }
}

/// Lines waiting to be ridden, taken in order of their number, or against it
/// with `BACK`. One that comes up behind waits for the next time around.
struct Queue<const BACK: bool> {
    words: Array<u64>,
    len: usize,
    at: usize,
    behind: usize,
}

impl<const BACK: bool> Queue<BACK> {
    fn new(len: usize) -> Self {
        Self {
            words: Array::filled(len.div_ceil(64), 0),
            len,
            at: 0,
            behind: usize::MAX,
        }
    }

    #[inline(always)]
    fn slot(&self, line: usize) -> usize {
        if BACK { self.len - 1 - line } else { line }
    }

    #[inline(always)]
    fn push(&mut self, line: usize) {
        let slot = self.slot(line);
        self.words[slot / 64] |= 1 << (slot % 64);
        if slot / 64 < self.at {
            self.behind = self.behind.min(slot / 64);
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<usize> {
        loop {
            while let Some(word) = self.words.get_mut(self.at) {
                if *word != 0 {
                    let slot = self.at * 64 + word.trailing_zeros() as usize;
                    *word &= *word - 1;
                    return Some(self.slot(slot));
                }
                self.at += 1;
            }
            if self.behind == usize::MAX {
                self.at = 0;
                return None;
            }
            self.at = std::mem::replace(&mut self.behind, usize::MAX);
        }
    }
}

/// A set of pieces.
struct Reached(Array<u64>);

impl Reached {
    fn new(lines: &Lines) -> Self {
        Self(Array::filled(lines.places.len().div_ceil(64), 0))
    }

    /// Add `piece`. False if it was there.
    #[inline(always)]
    fn add(&mut self, piece: usize) -> bool {
        let (word, bit) = (&mut self.0[piece / 64], 1 << (piece % 64));
        let new = *word & bit == 0;
        *word |= bit;
        new
    }
}

/// The part of the timetable a last ride can use: up to which hop of each
/// line, or from which on, and the lines that have one.
pub(super) struct Part {
    hop: Array<u32>,
    lines: Vec<u32>,
}

impl Lines {
    /// The rides that leave at `departure` or later and get to one of `stops`
    /// until `latest` of it.
    fn leading_to(
        &self,
        k: &Calls,
        stops: impl Iterator<Item = (u32, u32)>,
        departure: u32,
    ) -> Part {
        let mut part = Part {
            hop: Array::filled(self.lines.len(), 0),
            lines: Vec::new(),
        };
        let mut reached = Reached::new(self);
        let mut use_until = |line: u32, hop: u32| {
            let until = &mut part.hop[line as usize];
            if *until == 0 {
                part.lines.push(line);
            }
            *until = (*until).max(hop);
        };
        for (stop, latest) in stops {
            for visit in self.exits_at(stop as usize) {
                if visit.earliest > latest || visit.latest < departure {
                    continue;
                }
                let waits = visit.hop == NEVER;
                if !waits {
                    use_until(visit.line, visit.hop + 1);
                }
                let (pieces, starts) = self.pieces(&self.lines[visit.line as usize]);
                // What leaves sooner came from stops it left sooner still.
                let first = starts.partition_point(|&start| start < departure);
                for (&piece, &start) in pieces[first..].iter().zip(&starts[first..]) {
                    let time = if waits {
                        start
                    } else {
                        k.arrival_at(piece, visit.hop as usize)
                    };
                    if time > latest {
                        break;
                    }
                    let mut piece = piece as usize;
                    if waits && self.places[piece][0] & MOVES == 0 {
                        continue;
                    }
                    while self.places[piece][0] & FOLLOWS != 0 {
                        piece -= 1;
                        if !reached.add(piece) {
                            break;
                        }
                        let [line, slot] = self.places[piece];
                        let line = line & LINE;
                        use_until(line, self.lines[line as usize].shape.1);
                        if self.starts[slot as usize] < departure {
                            break;
                        }
                    }
                }
            }
        }
        part
    }

    /// The rides that leave one of `stops` at `earliest` of it or later and
    /// before `end`.
    fn leading_from(&self, k: &Calls, stops: impl Iterator<Item = (u32, u32)>, end: u32) -> Part {
        let mut part = Part {
            hop: Array::filled(self.lines.len(), NEVER),
            lines: Vec::new(),
        };
        let mut reached = Reached::new(self);
        let mut use_from = |line: u32, hop: u32| {
            let from = &mut part.hop[line as usize];
            if *from == NEVER {
                part.lines.push(line);
            }
            *from = (*from).min(hop);
        };
        for (stop, earliest) in stops {
            for visit in self.boards_at(stop as usize) {
                if visit.latest < earliest || visit.earliest > end {
                    continue;
                }
                use_from(visit.line, visit.hop);
                let (pieces, starts) = self.pieces(&self.lines[visit.line as usize]);
                let last = starts.partition_point(|&start| start <= end);
                for &piece in pieces[..last].iter().rev() {
                    if k.departure_at(piece, visit.hop as usize) < earliest {
                        break;
                    }
                    let mut piece = piece as usize + 1;
                    while let Some(&[line, slot]) = self.places.get(piece)
                        && line & FOLLOWS != 0
                        && self.starts[slot as usize] <= end
                        && reached.add(piece)
                    {
                        use_from(line & LINE, 0);
                        piece += 1;
                    }
                }
            }
        }
        part
    }
}

/// Rides forward in time, one round after another.
struct Rides<'a> {
    lines: &'a Lines,
    clocks: &'a Calls,
    queue: Queue<false>,
    /// The first hop to board each line in the queue at.
    first: Array<u32>,
    /// The first slot a rider stays aboard into the line on, in this round
    /// and ever.
    aboard: Array<u32>,
    entered: Array<u32>,
    /// The first slot of the line ever ridden to its end, and from which hop.
    ridden: Array<(u32, u32)>,
    /// All slots from here on were boarded, and their runs followed.
    boarded: Array<u32>,
    reached: Reached,
    scans: u64,
}

impl<'a> Rides<'a> {
    fn new(lines: &'a Lines, clocks: &'a Calls) -> Self {
        let count = lines.lines.len();
        Self {
            lines,
            clocks,
            queue: Queue::new(count),
            first: Array::filled(count, NEVER),
            aboard: Array::filled(count, NEVER),
            entered: Array::filled(count, NEVER),
            ridden: Array::filled(count, (NEVER, NEVER)),
            boarded: Array::filled(count, NEVER),
            reached: Reached::new(lines),
            scans: 0,
        }
    }

    /// Consider boarding at `stop` from `ready` on, before `cutoff`.
    #[inline]
    fn board(&mut self, stop: usize, ready: u32, cutoff: u32) {
        for visit in self.lines.boards_at(stop) {
            if (visit.latest < ready) | (visit.earliest > cutoff) {
                continue;
            }
            let first = &mut self.first[visit.line as usize];
            *first = (*first).min(visit.hop);
            self.queue.push(visit.line as usize);
        }
    }

    /// Consider boarding anywhere in `part`.
    fn board_within(&mut self, part: &Part, ready: &[u32], cutoff: u32) {
        for &line in &part.lines {
            let hops = self.clocks.hops(self.lines.lines[line as usize].shape);
            let hops = &hops[..part.hop[line as usize] as usize];
            let first = hops
                .iter()
                .position(|hop| hop.can_board() && ready[hop.from as usize] <= cutoff);
            if let Some(first) = first {
                self.first[line as usize] = first as u32;
                self.queue.push(line as usize);
            }
        }
    }

    /// Ride every line in the queue as far as it goes until `cutoff`, and
    /// tell where and when riders can get off. With `part`, only in it.
    #[inline]
    fn ride(
        &mut self,
        ready: &[u32],
        cutoff: u32,
        part: Option<&Part>,
        mut arrive: impl FnMut(u32, u32),
    ) {
        let clocks = self.clocks;
        while let Some(id) = self.queue.pop() {
            let line = &self.lines.lines[id];
            let first = std::mem::replace(&mut self.first[id], NEVER);
            let aboard = std::mem::replace(&mut self.aboard[id], NEVER);
            let hops = clocks.hops(line.shape);
            let (pieces, starts) = self.lines.pieces(line);
            let (before, before_from) = self.ridden[id];
            // The first piece a rider can be on, and the first that can be
            // boarded here: all after it can be too.
            let mut on = pieces.len();
            let mut boarded = pieces.len();
            let (mut start, mut from) = (first as usize, 0);
            if aboard != NEVER {
                on = (aboard - line.first_slot) as usize;
                start = 0;
            }
            let mut ride = clocks.ride(pieces[on.min(pieces.len() - 1)]);
            let end = part.map_or(hops.len(), |part| part.hop[id] as usize);
            for (position, hop) in hops[..end].iter().enumerate().skip(start) {
                self.scans += 1;
                if hop.can_board() && boarded != 0 && position >= first as usize {
                    let ready = ready[hop.from as usize];
                    if ready <= cutoff {
                        let departure = clocks.departure_at(pieces[boarded - 1], position);
                        if departure >= ready {
                            boarded =
                                catch(clocks, pieces, starts, position, boarded, departure, ready);
                            if boarded < on {
                                on = boarded;
                                ride = clocks.ride(pieces[on]);
                                from = position;
                            }
                        }
                    }
                }
                // Someone was on this piece or a sooner one from here before.
                let known = position >= before_from as usize && on >= before as usize;
                if on < pieces.len() && !known && hop.can_alight() {
                    arrive(hop.to, ride.arrival(position));
                }
            }
            if end < hops.len() {
                continue;
            }
            if on < (before as usize).min(pieces.len()) {
                self.ridden[id] = (on as u32, from as u32);
            }
            // Go on with the runs that could not be boarded before.
            let known = self.boarded[id];
            self.boarded[id] = known.min(boarded as u32);
            for slot in boarded..pieces.len().min(known as usize) {
                if starts[slot] > cutoff {
                    break;
                }
                self.follow(pieces[slot] as usize, cutoff, part, &mut arrive);
            }
        }
    }

    /// Stay aboard after `piece`.
    #[inline]
    fn follow(
        &mut self,
        mut piece: usize,
        cutoff: u32,
        part: Option<&Part>,
        arrive: &mut impl FnMut(u32, u32),
    ) {
        loop {
            piece += 1;
            let Some(&[line, slot]) = self.lines.places.get(piece) else {
                return;
            };
            if line & FOLLOWS == 0 {
                return;
            }
            let time = self.lines.starts[slot as usize];
            if time > cutoff || !self.reached.add(piece) {
                return;
            }
            self.scans += 1;
            let id = (line & LINE) as usize;
            if line & MOVES != 0 {
                arrive(self.clocks.hops(self.lines.lines[id].shape)[0].from, time);
            }
            if slot < self.entered[id] && part.is_none_or(|part| part.hop[id] != 0) {
                self.entered[id] = slot;
                self.aboard[id] = slot;
                self.queue.push(id);
            }
        }
    }
}

/// The first of `pieces` that departs from `position` at `ready` or later,
/// given that the last before `end` departs there at `departure`, no earlier.
#[inline]
fn catch(
    clocks: &Calls,
    pieces: &[u32],
    starts: &[u32],
    position: usize,
    end: usize,
    departure: u32,
    ready: u32,
) -> usize {
    // Pieces of a line take about as long to get here, so their first
    // departures tell almost exactly which one it is.
    let known = end - 1;
    let target = starts[known].saturating_sub(departure - ready);
    let mut piece = starts[..known].partition_point(|&start| start < target);
    while piece > 0 && clocks.departure_at(pieces[piece - 1], position) >= ready {
        piece -= 1;
    }
    while piece < known && clocks.departure_at(pieces[piece], position) < ready {
        piece += 1;
    }
    piece
}

/// Rides back in time, one round after another. The mirror of [`Rides`]: of
/// the pieces that are still in time, only the last matters at a line's
/// stops. Times to be somewhere by are kept one second later than they are,
/// so that zero is never.
pub(super) struct RidesBack<'a> {
    lines: &'a Lines,
    clocks: &'a Calls,
    queue: Queue<true>,
    /// One past the last hop to leave each line in the queue at.
    end: Array<u32>,
    /// One past the last slot a rider can come aboard from the line on, in
    /// this round and ever.
    aboard: Array<u32>,
    entered: Array<u32>,
    /// How many of the line's pieces were ever ridden back to its beginning,
    /// and from one past which hop.
    ridden: Array<(u32, u32)>,
    /// How many pieces can be left in time in the line, and before it where
    /// they moved to, and had their runs followed.
    left: Array<u32>,
    waited: Array<u32>,
    reached: Reached,
    pub scans: u64,
}

impl<'a> RidesBack<'a> {
    pub fn new(lines: &'a Lines, clocks: &'a Calls) -> Self {
        let count = lines.lines.len();
        Self {
            lines,
            clocks,
            queue: Queue::new(count),
            end: Array::filled(count, 0),
            aboard: Array::filled(count, 0),
            entered: Array::filled(count, 0),
            ridden: Array::filled(count, (0, 0)),
            left: Array::filled(count, 0),
            waited: Array::filled(count, 0),
            reached: Reached::new(lines),
            scans: 0,
        }
    }

    /// The rides that leave one of `stops` at `earliest` of it or later and
    /// before `end`.
    pub fn leading_out(&self, stops: impl Iterator<Item = (u32, u32)>, end: u32) -> Part {
        self.lines.leading_from(self.clocks, stops, end)
    }

    /// The stops where riders can get off in `part`.
    pub fn exits_in(&self, part: &Part, mut exit: impl FnMut(u32)) {
        for &line in &part.lines {
            let line_ = &self.lines.lines[line as usize];
            let hops = self.clocks.hops(line_.shape);
            if line_.moves {
                exit(hops[0].from);
            }
            for hop in &hops[part.hop[line as usize] as usize..] {
                if hop.can_alight() {
                    exit(hop.to);
                }
            }
        }
    }

    /// Consider getting off at `stop` before `until`, on rides that leave at
    /// `floor` or later. With `part`, only in it.
    #[inline]
    pub fn alight(&mut self, stop: usize, until: u32, floor: u32, part: Option<&Part>) {
        for visit in self.lines.exits_at(stop) {
            if (visit.earliest >= until) | (visit.latest < floor) {
                continue;
            }
            let id = visit.line as usize;
            if visit.hop == NEVER {
                self.wait(id, until, floor, part);
            } else if part.is_none_or(|part| visit.hop >= part.hop[id]) {
                self.end[id] = self.end[id].max(visit.hop + 1);
                self.queue.push(id);
            }
        }
    }

    /// Consider getting off where vehicles have moved to, before they go on.
    fn wait(&mut self, id: usize, until: u32, floor: u32, part: Option<&Part>) {
        let (pieces, starts) = self.lines.pieces(&self.lines.lines[id]);
        let waited = self.waited[id] as usize;
        let count = waited + starts[waited..].partition_point(|&start| start < until);
        self.waited[id] = count as u32;
        for slot in (waited..count).rev() {
            if starts[slot] < floor {
                break;
            }
            let piece = pieces[slot] as usize;
            if self.lines.places[piece][0] & MOVES != 0 {
                self.follow(piece, floor, part);
            }
        }
    }

    /// Ride every line in the queue back as far as it leaves at `floor` or
    /// later, and tell where and when riders can get on. Getting on may raise
    /// the floor.
    #[inline]
    pub fn ride(
        &mut self,
        until: &[u32],
        mut floor: u32,
        part: Option<&Part>,
        mut depart: impl FnMut(u32, u32) -> u32,
    ) {
        let clocks = self.clocks;
        while let Some(id) = self.queue.pop() {
            let line = &self.lines.lines[id];
            let last = std::mem::take(&mut self.end[id]) as usize;
            let aboard = std::mem::take(&mut self.aboard[id]);
            let hops = clocks.hops(line.shape);
            let (pieces, starts) = self.lines.pieces(line);
            let (before, before_until) = self.ridden[id];
            // How many pieces a rider can have been on, and how many can be
            // left here in time.
            let (mut on, mut left) = (0, 0);
            let (mut end, mut from) = (last, 0);
            if aboard != 0 {
                on = (aboard - line.first_slot) as usize;
                end = hops.len();
                from = end;
            }
            let mut ride = clocks.ride(pieces[on.max(1) - 1]);
            let begin = part.map_or(0, |part| part.hop[id]) as usize;
            let mut early = false;
            for position in (begin.min(end)..end).rev() {
                let hop = &hops[position];
                self.scans += 1;
                if hop.can_alight() && left < pieces.len() && position < last {
                    let until = until[hop.to as usize];
                    if until != 0 {
                        left = in_time(clocks, pieces, starts, position, left, until);
                        if left > on {
                            on = left;
                            ride = clocks.ride(pieces[on - 1]);
                            from = position + 1;
                        }
                    }
                }
                // Someone was on this piece or a later one until here before.
                let known = position < before_until as usize && on <= before as usize;
                if on == 0 || !hop.can_board() {
                    continue;
                }
                let departure = ride.departure(position);
                if departure >= floor {
                    if !known {
                        floor = depart(hop.from, departure);
                    }
                } else if on == pieces.len() {
                    // No later piece can be in time further ahead.
                    early = true;
                    break;
                }
            }
            if early || begin != 0 {
                continue;
            }
            if on > before as usize {
                self.ridden[id] = (on as u32, from as u32);
            }
            // Go back with the runs that could not be left in time before.
            let known = self.left[id];
            self.left[id] = known.max(left as u32);
            for slot in (known as usize..left).rev() {
                if starts[slot] < floor {
                    break;
                }
                self.follow(pieces[slot] as usize, floor, part);
            }
        }
    }

    /// Have been aboard before `piece`.
    #[inline]
    fn follow(&mut self, mut piece: usize, floor: u32, part: Option<&Part>) {
        while self.lines.places[piece][0] & FOLLOWS != 0 {
            piece -= 1;
            if !self.reached.add(piece) {
                return;
            }
            self.scans += 1;
            let [line, slot] = self.lines.places[piece];
            let id = (line & LINE) as usize;
            if slot >= self.entered[id] && part.is_none_or(|part| part.hop[id] != NEVER) {
                self.entered[id] = slot + 1;
                self.aboard[id] = slot + 1;
                self.queue.push(id);
            }
            if self.lines.starts[slot as usize] < floor {
                return;
            }
        }
    }
}

/// How many of `pieces` arrive after `position` before `until`, given that
/// the first `on` do.
#[inline]
fn in_time(
    clocks: &Calls,
    pieces: &[u32],
    starts: &[u32],
    position: usize,
    on: usize,
    until: u32,
) -> usize {
    let next = clocks.arrival_at(pieces[on], position);
    if next >= until {
        return on;
    }
    // As in `catch`.
    let target = starts[on].saturating_add(until - 1 - next);
    let mut count = on + 1 + starts[on + 1..].partition_point(|&start| start <= target);
    while count < pieces.len() && clocks.arrival_at(pieces[count], position) < until {
        count += 1;
    }
    while count > on + 1 && clocks.arrival_at(pieces[count - 1], position) >= until {
        count -= 1;
    }
    count
}

pub(super) struct Bound {
    pub arrival: f64,
    pub boardings: u32,
    pub scans: u32,
    /// Where the journeys can lead. `None` if there are none.
    pub corridor: Option<ExactDeadlineCorridor>,
}

impl Lines {
    /// The earliest arrival within `cap` rides and everything that can arrive
    /// up to `slack` seconds later.
    fn bound(&self, k: &TimetableKernel, q: &TimetableQueryInput, cap: usize, slack: f64) -> Bound {
        let (mut layers, best, rides) = self.forward(k, q, cap, |best| best + slack);
        Bound {
            arrival: best,
            boardings: rides as u32,
            scans: layers.scans,
            corridor: (rides > 0).then(|| {
                layers.arrivals.truncate(rides);
                if slack > 0. {
                    layers.backward(k, q, Goal::Until(best + slack))
                } else {
                    layers.backward(k, q, Goal::Exactly(best))
                }
            }),
        }
    }

    /// Everything that can arrive until `deadline` within `cap` rides.
    pub fn within(
        &self,
        k: &TimetableKernel,
        q: &TimetableQueryInput,
        cap: usize,
        deadline: f64,
    ) -> ExactDeadlineCorridor {
        let (mut layers, ..) = self.forward(k, q, cap, |_| deadline);
        let stops = || Array::filled(k.stop_count, NEVER);
        layers.arrivals.resize_with(cap, stops);
        layers.ready.resize_with(cap, stops);
        layers.backward(k, q, Goal::Until(deadline))
    }

    /// Earliest labels by number of rides, as far as `latest` of the best
    /// arrival so far.
    pub fn forward(
        &self,
        k: &TimetableKernel,
        q: &TimetableQueryInput,
        cap: usize,
        latest: impl Fn(f64) -> f64,
    ) -> (Layers, f64, usize) {
        let n = k.stop_count;
        let horizon = q.horizon.min(f64::from(EXIT_TIME_MASK)) as u32;
        let mut rides = Rides::new(self, &k.calls);
        let mut active = Vec::new();
        let mut initial = Array::filled(n, NEVER);
        for (&stop, &walk) in q.origin_stops.iter().zip(&q.origin_walk_seconds) {
            let t = (q.departure + walk).ceil() as u32;
            improve(&mut initial, &mut active, stop as usize, t);
        }
        // The last ride must lead to a destination.
        let last_rides = |best: f64| {
            let stops = q.destination_stops.iter().zip(&q.destination_walk_seconds);
            let stops = stops.filter_map(|(&stop, &walk)| {
                let time = latest(best) - walk;
                (time >= 0.).then_some((stop, horizon.min(time as u32)))
            });
            self.leading_to(&k.calls, stops, q.departure as u32)
        };
        let mut part = (cap == 1).then(|| last_rides(f64::INFINITY));
        // Forward labels are improvements over all earlier rounds. If a stop
        // was already reached as early with fewer rides, that prefix can
        // replace this one in any feasible continuation. Access is not itself
        // a ride.
        let mut seen_reach = Array::filled(n, NEVER);
        let mut seen_ready = Array::filled(n, NEVER);
        let mut ready = vec![initial];
        let mut arrivals = Vec::with_capacity(cap);
        let mut best = f64::INFINITY;
        let mut boardings = 0;
        for round in 0..cap {
            if active.is_empty() {
                break;
            }
            let cutoff = horizon.min(latest(best) as u32);
            let prev = &ready[round];
            if let Some(part) = &part {
                rides.board_within(part, prev, cutoff);
            } else {
                for &stop in &active {
                    rides.board(stop, prev[stop], cutoff);
                }
            }
            active.clear();
            let mut reach = Array::filled(n, NEVER);
            let mut changed = Vec::new();
            rides.ride(prev, cutoff, part.as_ref(), |stop, time| {
                let stop = stop as usize;
                if time <= cutoff && time < seen_reach[stop] {
                    seen_reach[stop] = time;
                    improve(&mut reach, &mut changed, stop, time);
                }
            });
            for (&stop, &walk) in q.destination_stops.iter().zip(&q.destination_walk_seconds) {
                let time = reach[stop as usize];
                if time != NEVER && f64::from(time) + walk < best {
                    best = f64::from(time) + walk;
                    boardings = round + 1;
                }
            }
            if round + 1 < cap {
                let cutoff = horizon.min(latest(best) as u32);
                let mut next = Array::filled(n, NEVER);
                let mut offer = |stop: usize, time: u32| {
                    if time <= cutoff && time < seen_ready[stop] {
                        seen_ready[stop] = time;
                        improve(&mut next, &mut active, stop, time);
                    }
                };
                if round + 2 == cap {
                    let rides = last_rides(best);
                    pull(k, self, &rides, &reach, &mut offer);
                    part = Some(rides);
                } else {
                    push(k, &reach, &changed, cutoff, &mut offer);
                }
                ready.push(next);
            }
            arrivals.push(reach);
        }
        let scans = rides.scans.min(u64::from(u32::MAX)) as u32;
        (
            Layers {
                ready,
                arrivals,
                scans,
            },
            best,
            boardings,
        )
    }
}

/// When a rider can board after a transfer, given when the stops in `changed`
/// were reached.
fn push(
    k: &TimetableKernel,
    reach: &[u32],
    changed: &[usize],
    cutoff: u32,
    offer: &mut impl FnMut(usize, u32),
) {
    for &stop in changed {
        let time = reach[stop].saturating_add(k.minimum_transfer_buffer_seconds);
        if time > cutoff {
            continue;
        }
        if k.forbidden_same_stop[stop] == 0 {
            offer(
                stop,
                time.saturating_add(k.same_stop_transfer_minimum[stop]),
            );
        }
        let edges = k.transfer_offset[stop] as usize..k.transfer_offset[stop + 1] as usize;
        for edge in &k.transfer_edges[edges] {
            offer(edge.stop(), time.saturating_add(edge.duration()));
        }
    }
}

/// As `push`, only for the few stops where a ride of `part` can be boarded.
fn pull(
    k: &TimetableKernel,
    lines: &Lines,
    part: &Part,
    reach: &[u32],
    offer: &mut impl FnMut(usize, u32),
) {
    let mut visited = Array::filled(k.stop_count, false);
    for &line in &part.lines {
        let hops = k.calls.hops(lines.lines[line as usize].shape);
        for hop in &hops[..part.hop[line as usize] as usize] {
            let stop = hop.from as usize;
            if !hop.can_board() || std::mem::replace(&mut visited[stop], true) {
                continue;
            }
            let mut time = if k.forbidden_same_stop[stop] == 0 {
                reach[stop].saturating_add(k.same_stop_transfer_minimum[stop])
            } else {
                NEVER
            };
            let edges = k.reverse_transfer_offset[stop] as usize
                ..k.reverse_transfer_offset[stop + 1] as usize;
            for edge in &k.reverse_transfer_edges[edges] {
                time = time.min(reach[edge.stop()].saturating_add(edge.duration()));
            }
            offer(stop, time.saturating_add(k.minimum_transfer_buffer_seconds));
        }
    }
}

/// When the journeys of a corridor reach the destination.
#[derive(Clone, Copy)]
enum Goal {
    Exactly(f64),
    Until(f64),
}

/// The earliest a stop is reached and can be left again after each ride, if
/// sooner than after fewer.
pub(super) struct Layers {
    /// Before the first ride and after each but the last.
    ready: Vec<Array<u32>>,
    arrivals: Vec<Array<u32>>,
    scans: u32,
}

#[inline(always)]
fn improve(times: &mut [u32], active: &mut Vec<usize>, stop: usize, time: u32) {
    let old = times[stop];
    if time < old {
        if old == NEVER {
            active.push(stop);
        }
        times[stop] = time;
    }
}

fn cumulative(layers: &mut [Array<u32>]) {
    for i in 1..layers.len() {
        let (before, after) = layers.split_at_mut(i);
        for (t, &prior) in after[0].iter_mut().zip(before[i - 1].iter()) {
            *t = (*t).min(prior);
        }
    }
}

impl Layers {
    /// Work backwards from every matching final exit. Prefix arrival and
    /// boarding labels rule out impossible connections, without imposing a
    /// walking tie-break. The corridor has as many layers as `arrivals`.
    fn backward(
        &mut self,
        k: &TimetableKernel,
        q: &TimetableQueryInput,
        goal: Goal,
    ) -> ExactDeadlineCorridor {
        let rides = self.arrivals.len();
        if matches!(goal, Goal::Until(_)) {
            // A slower, lower-walking prefix may be useful even if an earlier
            // round reached this stop first. Only prune against the minimum
            // across all eligible round counts.
            cumulative(&mut self.arrivals);
            cumulative(&mut self.ready[1..rides]);
        }
        let Self {
            ready, arrivals, ..
        } = self;
        let n = k.stop_count;
        let runs = k.run_count;
        let mut structure = CorridorStructureStats::new(n, runs, k.scan_events.len(), rides);
        let mut stops = Vec::new();
        // A single optimum must exit on its last boarding. Alternatives
        // can finish on any earlier layer and at any exit within the slack.
        let terminal = |layer: usize, end: &mut [u32], stops: &mut Vec<usize>| {
            for (&target, &walk) in q.destination_stops.iter().zip(&q.destination_walk_seconds) {
                let s = target as usize;
                let t = arrivals[layer][s];
                if t == NEVER {
                    continue;
                }
                let until = match goal {
                    Goal::Until(latest) => encoded_deadline(latest - walk),
                    Goal::Exactly(arrival) if f64::from(t) + walk == arrival => t + 1,
                    Goal::Exactly(_) => continue,
                };
                if t < until && until > end[s] {
                    if end[s] == 0 {
                        stops.push(s);
                    }
                    end[s] = until;
                }
            }
        };
        let mut end = Array::filled(n, 0_u32);
        terminal(rides - 1, &mut end, &mut stops);
        let mut deadlines = vec![end];
        let mut layers = Vec::with_capacity(rides);
        let mut touched = Vec::new();
        let mut through = Array::filled(runs, 0_u32);
        let mut seen = Array::filled(runs, false);
        let mut exits = 0u64;
        let mut segments = 0u64;
        let mut edges = 0u64;
        for layer in (0..rides).rev() {
            let times = &arrivals[layer];
            let latest = deadlines.last().unwrap();
            structure.retained_stop_deadline_memberships += stops.len() as u64;
            for stop in stops.drain(..) {
                let floor = times[stop];
                if floor >= latest[stop] {
                    continue;
                }
                let lo = k.exit_event_offset[stop] as usize;
                let hi = k.exit_event_offset[stop + 1] as usize;
                let l = exit_event_lower_bound(&k.exit_events, lo, hi, floor);
                let r = exit_event_gallop(&k.exit_events, l, hi, latest[stop]);
                exits += (r - l) as u64;
                for &e in &k.exit_events[l..r] {
                    let run = e.run();
                    if through[run] == 0 {
                        touched.push(run);
                    }
                    through[run] = through[run].max(e.through_segment(&k.run_start) + 1);
                }
            }
            let mut next = Array::filled(n, 0_u32);
            let mut mask = Array::filled(runs, 0_u8);
            let prior = &ready[layer];
            for run in touched.drain(..) {
                let end = std::mem::take(&mut through[run]) as usize;
                let start = k.run_start[run] as usize;
                let mut used = false;
                for (_, segment) in k.calls.segments(start..end).rev() {
                    segments += 1;
                    if f64::from(segment.departure) < q.departure {
                        break;
                    }
                    if !segment.can_board {
                        continue;
                    }
                    let s = segment.from as usize;
                    if prior[s] > segment.departure {
                        continue;
                    }
                    used = true;
                    let deadline = segment.departure + 1;
                    if next[s] == 0 {
                        stops.push(s);
                    }
                    next[s] = next[s].max(deadline);
                }
                if used {
                    mask[run] = 1;
                    structure.retained_run_layer_memberships += 1;
                    structure.retained_segment_layer_memberships +=
                        u64::from(k.run_end[run] - k.run_start[run]);
                    if !seen[run] {
                        seen[run] = true;
                        structure.retained_unique_runs += 1;
                    }
                }
            }
            if layer != 0 {
                let sources: Vec<_> = stops.iter().map(|&s| (s, next[s])).collect();
                for (s, deadline) in sources {
                    for &e in &k.reverse_transfer_edges[k.reverse_transfer_offset[s] as usize
                        ..k.reverse_transfer_offset[s + 1] as usize]
                    {
                        edges += 1;
                        let target = e.stop();
                        let t = deadline.saturating_sub(e.duration());
                        if t > next[target] && arrivals[layer - 1][target] < t {
                            if next[target] == 0 {
                                stops.push(target);
                            }
                            next[target] = t;
                        }
                    }
                }
            }
            if matches!(goal, Goal::Until(_)) && layer != 0 {
                terminal(layer - 1, &mut next, &mut stops);
            }
            layers.push(mask);
            deadlines.push(next);
        }
        structure.retained_stop_deadline_memberships += stops.len() as u64;
        ExactDeadlineCorridor {
            stop_deadlines: deadlines,
            run_layers: layers,
            exit_events_scanned: exits,
            run_segments_scanned: segments,
            transfer_edges_scanned: edges,
            structure,
        }
    }
}

/// A timetable's lines. Sorting them takes longer than answering a request
/// without them, so a search only notes that it could have used them.
#[derive(Default)]
pub(super) struct Sorted {
    /// `None` inside: the timetable is too small to gain from lines.
    lines: OnceLock<Option<Lines>>,
    wanted: AtomicBool,
    begun: AtomicBool,
}

impl Sorted {
    pub fn get(&self) -> Option<&Lines> {
        self.lines.get()?.as_ref()
    }

    fn wanted(&self) -> Option<&Lines> {
        let lines = self.lines.get();
        if lines.is_none() {
            self.wanted.store(true, Ordering::Relaxed);
        }
        lines?.as_ref()
    }

    /// The lines of a changed timetable, wanted if these were.
    pub fn renewed(&self) -> Self {
        let wanted = self.get().is_some() || self.wanted.load(Ordering::Relaxed);
        Self {
            wanted: wanted.into(),
            ..Self::default()
        }
    }
}

impl TimetableKernel {
    /// Sort the runs into lines now.
    pub fn sort_lines(&self) {
        let sort = || Lines::new(&self.calls, self.stop_count);
        self.lines.lines.get_or_init(sort);
    }

    /// Sort them on another thread if a search would have used them, or in
    /// any case with `anyway`. Searches meanwhile do without. `None` if
    /// nothing is left to do.
    pub fn lines_to_sort(&self, anyway: bool) -> Option<impl FnOnce() + Send + 'static> {
        let sorted = &self.lines;
        let due = anyway || sorted.wanted.load(Ordering::Relaxed);
        if !due || sorted.lines.get().is_some() || sorted.begun.swap(true, Ordering::Relaxed) {
            return None;
        }
        let (sorted, calls, stop_count) = (sorted.clone(), self.calls.clone(), self.stop_count);
        Some(move || {
            sorted
                .lines
                .get_or_init(move || Lines::new(&calls, stop_count));
        })
    }

    /// The lines, if they can answer this query.
    pub(super) fn lines_for(&self, allow_transfer_walks: bool, cap: u32) -> Option<&Lines> {
        let usable = (1..=4).contains(&cap)
            && !allow_transfer_walks
            && self
                .query
                .profile_workspace
                .identity_transfer_edges
                .is_empty();
        usable.then(|| self.lines.wanted()).flatten()
    }

    pub(super) fn point_bound(
        &self,
        q: &TimetableQueryInput,
        cap: u32,
        slack: f64,
    ) -> Option<Bound> {
        let walks = q.allow_pre_ride_transfers || q.allow_post_ride_transfers.unwrap_or(true);
        let lines = self.lines_for(walks, cap)?;
        Some(lines.bound(self, q, cap as usize, slack))
    }

    /// The corridor of a search whose latest arrival is already known.
    pub(super) fn corridor_within(
        &self,
        q: &TimetableParetoQueryInput,
    ) -> Option<ExactDeadlineCorridor> {
        let walks = q.allow_pre_ride_transfers || q.allow_post_ride_transfers.unwrap_or(true);
        let lines = self.lines_for(walks, q.boarding_upper_bound)?;
        let scalar = TimetableQueryInput {
            origin_stops: q.origin_stops.clone(),
            origin_walk_seconds: q.origin_walk_seconds.clone(),
            origin_candidate_indices: Vec::new(),
            destination_stops: q.destination_stops.clone(),
            destination_walk_seconds: q.destination_walk_seconds.clone(),
            destination_candidate_indices: Vec::new(),
            departure: q.departure,
            horizon: q.horizon,
            allow_pre_ride_transfers: false,
            allow_post_ride_transfers: Some(false),
            maximum_boardings: Some(q.boarding_upper_bound),
        };
        let deadline = q.earliest_arrival + q.arrival_slack_seconds.max(0.);
        Some(lines.within(self, &scalar, q.boarding_upper_bound as usize, deadline))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    // The second run overtakes the first. A third can reach the stop
    // earlier but cannot drop passengers there. The fourth has the same
    // arrival as the second and can be reached with less walking.
    fn service(bridges: bool) -> TimetableKernel {
        let (start, end, extra) = if bridges { (2, 3, 1800) } else { (1, 2, 0) };
        padded_service([
            &[(0, 1, 10, 14, 1), (start, end, 30, 35 + extra, 1)],
            &[(0, 1, 12, 17, 1), (start, end, 18, 25 + extra, 1)],
            &[(0, 1, 5, 6, 1), (1, 2, 7, 8, 0)],
            &[(3, 1, 20, 22, 1), (1, 2, 22, 25, 1)],
        ])
    }

    // From, to, departure, arrival, alighting permission.
    type Hop = (u32, u32, u32, u32, u8);

    fn padded_service(trips: [&[Hop]; 4]) -> TimetableKernel {
        let mut dep = Vec::new();
        let mut arr = Vec::new();
        let mut source = Vec::new();
        let mut target = Vec::new();
        let mut runs = Vec::new();
        let mut seq = Vec::new();
        let mut exits = Vec::new();
        let mut offsets = Vec::new();
        for (i, trip) in trips.iter().enumerate() {
            offsets.push(dep.len() as u32);
            for (j, &(a, b, leave, reach, permission)) in trip.iter().enumerate() {
                source.push(a);
                target.push(b);
                dep.push(leave);
                arr.push(reach);
                runs.push(i as u32);
                seq.push(j as u32 + 1);
                exits.push(permission);
            }
        }
        // Other services make the timetable large enough to group.
        for i in 4..8196 {
            offsets.push(dep.len() as u32);
            dep.push(100 + i / 10);
            arr.push(101 + i / 10);
            runs.push(i);
            seq.push(1);
            source.push(1);
            target.push(3);
            exits.push(1);
        }
        offsets.push(dep.len() as u32);
        let len = dep.len();
        let kernel = TimetableKernel::from_unindexed_departures(
            TimetableKernelInput {
                stop_count: 5,
                run_count: 8196,
                departure_seconds: dep.into(),
                arrival_seconds: arr.into(),
                from_stop: source.into(),
                to_stop: target.into(),
                sequence: seq.into(),
                segment_trip: runs.clone().into(),
                segment_run: runs.into(),
                continuity_break: vec![0; len].into(),
                can_board: vec![1; len].into(),
                can_alight: exits.into(),
                trip_start: offsets.into(),
                departure_offset: vec![].into(),
                departure_order: vec![].into(),
                transfer_offset: vec![0; 6].into(),
                transfer_to: vec![].into(),
                transfer_duration: vec![].into(),
                forbidden_same_stop: vec![0; 5].into(),
                same_stop_transfer_minimum: None,
                minimum_transfer_buffer_seconds: None,
            },
            None,
        )
        .unwrap();
        kernel.sort_lines();
        kernel
    }

    fn query() -> TimetableQueryInput {
        TimetableQueryInput {
            origin_stops: vec![0, 3],
            origin_walk_seconds: vec![4., 1.],
            origin_candidate_indices: vec![6, 7],
            destination_stops: vec![2],
            destination_walk_seconds: vec![3.5],
            destination_candidate_indices: vec![9],
            departure: 0.5,
            horizon: 25.,
            allow_pre_ride_transfers: false,
            allow_post_ride_transfers: Some(false),
            maximum_boardings: Some(4),
        }
    }

    #[test]
    fn equal_time_transfers_use_the_later_exit_on_the_same_trip() {
        // Both stops 1 and 2 have the same timestamp and a ten-second
        // transfer to 3. The journey must not depend on unrelated exits.
        let mut k = TimetableKernel::from_unindexed_departures(
            TimetableKernelInput {
                stop_count: 5,
                run_count: 2,
                departure_seconds: vec![10, 20, 30].into(),
                arrival_seconds: vec![20, 20, 40].into(),
                from_stop: vec![0, 1, 3].into(),
                to_stop: vec![1, 2, 4].into(),
                sequence: vec![1, 2, 1].into(),
                segment_trip: vec![0, 0, 1].into(),
                segment_run: vec![0, 0, 1].into(),
                continuity_break: vec![0; 3].into(),
                can_board: vec![1; 3].into(),
                can_alight: vec![1; 3].into(),
                trip_start: vec![0, 2, 3].into(),
                departure_offset: vec![].into(),
                departure_order: vec![].into(),
                transfer_offset: vec![0, 0, 1, 2, 2, 2].into(),
                transfer_to: vec![3, 3].into(),
                transfer_duration: vec![10, 10].into(),
                forbidden_same_stop: vec![0; 5].into(),
                same_stop_transfer_minimum: None,
                minimum_transfer_buffer_seconds: None,
            },
            None,
        )
        .unwrap();
        let mut q = TimetableQueryInput {
            origin_stops: vec![0],
            origin_walk_seconds: vec![0.],
            origin_candidate_indices: vec![1],
            destination_stops: vec![4],
            destination_walk_seconds: vec![0.],
            horizon: 40.,
            maximum_boardings: Some(2),
            ..query()
        };
        for cap in [2, 3, 4] {
            q.maximum_boardings = Some(cap);
            let result = k.route_scalar_csa(q.clone()).unwrap();
            assert_eq!(result.best_arrival, Some(40.));
            assert_eq!(result.chain_alight_sequences[1], 2.);
        }
    }

    #[test]
    fn lines_match_the_scan_across_cutoffs_and_caps() {
        for bridges in [false, true] {
            let mut indexed = service(bridges);
            let mut fallback = service(bridges);
            fallback.lines = Arc::default();
            for departure in [0.0, 0.5, 6., 10., 11.1, 12., 13., 21.] {
                for horizon in [21., 24.9, 25., 30., 1800., 1820.] {
                    for cap in 1..=4 {
                        let q = TimetableQueryInput {
                            departure,
                            horizon,
                            maximum_boardings: Some(cap),
                            ..query()
                        };
                        let x = indexed.route_scalar_csa(q.clone()).unwrap();
                        let y = fallback.route_scalar_csa(q).unwrap();
                        assert_eq!(
                            (
                                x.status,
                                x.best_arrival,
                                x.best_boardings,
                                x.chain_trip_or_candidate
                            ),
                            (
                                y.status,
                                y.best_arrival,
                                y.best_boardings,
                                y.chain_trip_or_candidate
                            ),
                            "bridges={bridges} departure={departure} horizon={horizon} cap={cap}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn compare_bridge_times_of_runs_that_swap_on_the_way() {
        // The first two runs reach stop 1 in order, but resume at 2 in
        // reverse order.
        let mut k = service(true);
        let result = k
            .route_scalar_csa(TimetableQueryInput {
                origin_stops: vec![0],
                origin_walk_seconds: vec![0.],
                origin_candidate_indices: vec![1],
                maximum_boardings: Some(1),
                ..query()
            })
            .unwrap();
        assert_eq!(result.best_arrival, Some(21.5));
        assert_eq!(result.chain_alight_sequences.last(), Some(&1.5));
    }

    #[test]
    fn frontier_retains_the_later_ride_with_less_walking() {
        let mut k = service(false);
        assert!(k.retime_segments(&[SegmentClock {
            trip: 3,
            offset: 1,
            departure: 22,
            arrival: 28,
        }],));
        let q = TimetableQueryInput {
            horizon: 50.,
            ..query()
        };
        // The exact-arrival corridor of a point search excludes trip 3.
        let best = k.route_scalar_csa(q.clone()).unwrap();
        assert_eq!(best.chain_trip_or_candidate, [6, 1]);
        let primary = k.route_scalar_for_frontier_csa(&q).unwrap();
        assert_eq!(primary.best_arrival, Some(28.5));
        assert_eq!(primary.chain_trip_or_candidate, [6, 1]);
        let frontier = k
            .route_alternatives_csa(TimetableAlternativeQueryInput {
                origin_stops: q.origin_stops,
                origin_walk_seconds: q.origin_walk_seconds,
                origin_candidate_indices: q.origin_candidate_indices,
                destination_stops: q.destination_stops,
                destination_walk_seconds: q.destination_walk_seconds,
                destination_candidate_indices: q.destination_candidate_indices,
                departure: q.departure,
                horizon: q.horizon,
                allow_pre_ride_transfers: q.allow_pre_ride_transfers,
                allow_post_ride_transfers: q.allow_post_ride_transfers,
                earliest_arrival: primary.best_arrival.unwrap(),
                arrival_slack_seconds: 3.,
                best_boardings: primary.best_boardings.unwrap(),
                maximum_boardings: q.maximum_boardings,
                ranking: None,
                limit: None,
            })
            .unwrap();
        assert!(frontier.scalar_envelope_reused && !frontier.forward_envelope_built);
        let choices = frontier.alternatives.unwrap();
        assert_eq!(choices.len(), 2);
        assert!(choices.iter().any(|c| c.best_arrival == 31.5
            && c.best_walking_seconds == 4.5
            && c.chain_trip_or_candidate == [7, 3]));
    }

    #[test]
    fn a_direct_boarding_does_not_hide_a_transfer_with_less_walking() {
        // Walking to stop 1 catches the 12-second departure. Feeder 0
        // catches the faster departure at 7. Feeder 3 instead catches
        // the same departure as walking, with a shorter access walk.
        let mut k = padded_service([
            &[(0, 4, 5, 6, 1)],
            &[(4, 2, 7, 10, 1)],
            &[(1, 2, 12, 15, 1)],
            &[(3, 1, 3, 11, 1)],
        ]);
        let mut q = TimetableQueryInput {
            origin_stops: vec![0, 1, 3],
            origin_walk_seconds: vec![4., 9., 1.],
            origin_candidate_indices: vec![6, 7, 8],
            maximum_boardings: Some(2),
            ..query()
        };
        k.set_minimum_transfer_buffer_seconds(1);
        let r = k.grouped_window_sample(&q, 5.).unwrap().unwrap();
        assert_eq!(r.best_arrival, Some(13.5));
        assert_eq!(r.best_boardings, Some(2));
        let choices = r.alternatives.unwrap();
        assert_eq!(choices.len(), 3);
        assert!(choices.iter().any(|a| a.best_arrival == 18.5
            && a.best_boardings == 1
            && a.best_walking_seconds == 12.5));
        assert!(choices.iter().any(|a| a.best_arrival == 18.5
            && a.best_boardings == 2
            && a.best_walking_seconds == 4.5));

        let within = k.grouped_window_sample(&q, 4.99).unwrap().unwrap();
        assert_eq!(within.alternatives.unwrap().len(), 1);
        q.maximum_boardings = Some(1);
        q.horizon = 14.99;
        assert_eq!(
            k.grouped_window_sample(&q, 5.).unwrap().unwrap().status,
            "blocked"
        );
        q.horizon = 15.;
        assert_eq!(
            k.grouped_window_sample(&q, 5.)
                .unwrap()
                .unwrap()
                .best_arrival,
            Some(18.5)
        );
    }

    #[test]
    fn a_fork_keeps_the_lines_of_its_own_clocks() {
        let mut k = service(false);
        let first = k.grouped_window_sample(&query(), 3.).unwrap().unwrap();
        let mut fork = k.fork(None);
        assert!(Arc::ptr_eq(&k.lines, &fork.lines));
        let change = SegmentClock {
            trip: 3,
            offset: 1,
            departure: 22,
            arrival: 26,
        };
        assert!(!k.retime_segments(&[change]));
        let old = fork.grouped_window_sample(&query(), 3.).unwrap().unwrap();
        assert_eq!(old.chain_trip_or_candidate, first.chain_trip_or_candidate);
        drop(fork);
        assert!(k.retime_segments(&[change]));
        k.lines_to_sort(false).unwrap()();
        let new = k.grouped_window_sample(&query(), 3.).unwrap().unwrap();
        assert_eq!(first.chain_trip_or_candidate, [7, 3]);
        assert_eq!(new.chain_trip_or_candidate, [6, 1]);
        let point = k.route_scalar_csa(query()).unwrap();
        assert_eq!(point.best_arrival, Some(28.5));
        assert_eq!(point.chain_trip_or_candidate, [6, 1]);
    }

    #[test]
    fn exact_ties_and_retiming() {
        let mut k = service(false);
        for _ in 0..2 {
            let r = k.route_scalar_csa(query()).unwrap();
            assert_eq!(r.best_arrival, Some(28.5));
            assert_eq!(r.chain_trip_or_candidate, [7, 3]);
        }
        let earlier = TimetableQueryInput {
            horizon: 24.9,
            ..query()
        };
        assert_eq!(k.route_scalar_csa(earlier).unwrap().status, "blocked");
        assert!(k.retime_segments(&[SegmentClock {
            trip: 3,
            offset: 1,
            departure: 22,
            arrival: 26,
        }]));
        for _ in 0..2 {
            let r = k.route_scalar_csa(query()).unwrap();
            assert_eq!(r.best_arrival, Some(28.5));
            assert_eq!(r.chain_trip_or_candidate, [6, 1]);
        }
    }

    pub const STOPS: u32 = 128;
    const RUNS: u32 = 1200;

    pub fn random(state: &mut u32, below: u32) -> u32 {
        *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (*state >> 8) % below
    }

    /// Runs over a few shared stops, whose times now and then overtake, with
    /// footpaths between stops, over `span` seconds.
    pub fn random_service(seed: u32, span: u32) -> (TimetableKernel, Vec<u32>) {
        let mut state = seed;
        let mut random = |below: u32| random(&mut state, below);
        let mut columns: [Vec<u32>; 7] = std::array::from_fn(|_| Vec::new());
        let [dep, arr, from, to, seq, runs, starts] = &mut columns;
        let (mut board, mut alight) = (Vec::new(), Vec::new());
        for run in 0..RUNS {
            starts.push(dep.len() as u32);
            let mut time = random(span);
            let first = random(6);
            for call in 0..8 + random(3) {
                let stop = (first * 17 + call * 5) % STOPS;
                from.push(stop);
                // Now and then the vehicle resumes somewhere else.
                to.push((stop + 5 + u32::from(call % 5 == 4) * 10) % STOPS);
                dep.push(time);
                time += if random(900) == 0 {
                    70_000
                } else {
                    random(4) * 30
                };
                arr.push(time);
                time += random(2) * 20;
                seq.push(call + 1);
                runs.push(run);
                board.push(u8::from(random(30) != 0));
                alight.push(u8::from(random(40) != 0));
            }
        }
        starts.push(dep.len() as u32);
        let len = dep.len();
        assert!(len > MIN_SEGMENTS);
        let (mut offsets, mut targets, mut durations) = (vec![0], Vec::new(), Vec::new());
        let mut forbidden = Vec::new();
        let mut minimum = Vec::new();
        for stop in 0..STOPS {
            for _ in 0..random(3) {
                targets.push((stop + 1 + random(STOPS - 1)) % STOPS);
                durations.push(random(400));
            }
            offsets.push(targets.len() as u32);
            forbidden.push(u8::from(random(10) == 0));
            minimum.push(random(3) * 60);
        }
        let [dep, arr, from, to, seq, runs, starts] = columns;
        let k = TimetableKernel::from_unindexed_departures(
            TimetableKernelInput {
                stop_count: STOPS,
                run_count: RUNS,
                departure_seconds: dep.into(),
                arrival_seconds: arr.into(),
                from_stop: from.into(),
                to_stop: to.into(),
                sequence: seq.into(),
                segment_trip: runs.clone().into(),
                segment_run: runs.into(),
                continuity_break: vec![0; len].into(),
                can_board: board.into(),
                can_alight: alight.into(),
                trip_start: starts.clone().into(),
                departure_offset: vec![].into(),
                departure_order: vec![].into(),
                transfer_offset: offsets.into(),
                transfer_to: targets.into(),
                transfer_duration: durations.into(),
                forbidden_same_stop: forbidden.into(),
                same_stop_transfer_minimum: Some(minimum.into()),
                minimum_transfer_buffer_seconds: Some(seed % 3 * 45),
            },
            None,
        )
        .unwrap();
        k.sort_lines();
        (k, starts)
    }

    /// Every search gives the same with the lines as without.
    #[test]
    fn lines_only_save_work() {
        let mut state = 99;
        let (mut found, mut limited) = (0, 0);
        for seed in 1..=6 {
            let mut k = random_service(seed, 20_000).0;
            let mut plain = k.fork(None);
            plain.lines = Arc::default();
            for request in 0..600 {
                let mut some = |walk: u32| -> (Vec<u32>, Vec<f64>) {
                    (0..1 + random(&mut state, 3))
                        .map(|_| {
                            let walk = f64::from(random(&mut state, walk * 4)) / 4.;
                            (random(&mut state, STOPS), walk)
                        })
                        .unzip()
                };
                let (origin_stops, origin_walk_seconds) = some(600);
                let (destination_stops, destination_walk_seconds) = some(600);
                let cap = 1 + random(&mut state, 4);
                let q = TimetableQueryInput {
                    origin_candidate_indices: (0..origin_stops.len() as u32).collect(),
                    destination_candidate_indices: (0..destination_stops.len() as u32).collect(),
                    origin_stops,
                    origin_walk_seconds,
                    destination_stops,
                    destination_walk_seconds,
                    departure: f64::from(random(&mut state, 40_000)) / 2.,
                    horizon: 24_000.,
                    allow_pre_ride_transfers: false,
                    allow_post_ride_transfers: Some(false),
                    maximum_boardings: Some(cap),
                };
                let points = [&mut k, &mut plain].map(|k| {
                    let r = k.route_within_limit_csa(&q).unwrap();
                    let chain = (r.chain_trip_or_candidate, r.chain_board_sequences);
                    (r.status, r.best_arrival, r.best_boardings, chain)
                });
                assert_eq!(points[0], points[1], "service {seed}, request {request}");
                if let Some(arrival) = points[0].1 {
                    found += 1;
                    let choices = [&mut k, &mut plain].map(|k| {
                        // The exact rounds of a new request.
                        k.query.forward_workspace.scalar_identity = None;
                        let r = k
                            .route_alternatives_csa(TimetableAlternativeQueryInput {
                                origin_stops: q.origin_stops.clone(),
                                origin_walk_seconds: q.origin_walk_seconds.clone(),
                                origin_candidate_indices: q.origin_candidate_indices.clone(),
                                destination_stops: q.destination_stops.clone(),
                                destination_walk_seconds: q.destination_walk_seconds.clone(),
                                destination_candidate_indices: q
                                    .destination_candidate_indices
                                    .clone(),
                                departure: q.departure,
                                horizon: q.horizon,
                                allow_pre_ride_transfers: false,
                                allow_post_ride_transfers: Some(false),
                                earliest_arrival: arrival,
                                arrival_slack_seconds: 900.,
                                best_boardings: points[0].2.unwrap(),
                                maximum_boardings: Some(cap),
                                ranking: None,
                                limit: None,
                            })
                            .unwrap();
                        let choices = r.alternatives.unwrap_or_default().into_iter();
                        let choices: Vec<_> = choices
                            .map(|a| (a.chain_trip_or_candidate, a.chain_board_sequences))
                            .collect();
                        (r.supported, r.reason, choices)
                    });
                    assert_eq!(choices[0], choices[1], "service {seed}, request {request}");
                }
                let latest = [&mut k, &mut plain].map(|k| {
                    let request = TimetableArriveByQueryInput {
                        origin_stops: q.origin_stops.clone(),
                        origin_walk_seconds: q.origin_walk_seconds.clone(),
                        origin_candidate_indices: q.origin_candidate_indices.clone(),
                        destination_stops: q.destination_stops.clone(),
                        destination_walk_seconds: q.destination_walk_seconds.clone(),
                        destination_candidate_indices: q.destination_candidate_indices.clone(),
                        earliest: (q.departure - 9000.).max(0.),
                        deadline: q.departure,
                        allow_pre_ride_transfers: false,
                        allow_post_ride_transfers: Some(false),
                        maximum_boardings: Some(cap),
                    };
                    let r = k.route_arrive_by_csa(request.clone()).unwrap();
                    assert_eq!(
                        k.may_arrive_by(&request).unwrap(),
                        r.latest_departure.is_some()
                    );
                    (r.status, r.latest_departure)
                });
                assert_eq!(latest[0], latest[1], "service {seed}, request {request}");
                limited += usize::from(latest[0].1.is_some());
            }
        }
        assert!(found > 700 && limited > 700, "{found} {limited}");
    }

    #[test]
    fn lines_are_sorted_once_a_search_could_have_used_them() {
        let mut k = service(false);
        k.lines = Arc::default();
        assert!(k.lines_to_sort(false).is_none());
        // Lines do not serve walks between stops.
        let mut walks = query();
        walks.allow_pre_ride_transfers = true;
        k.route_scalar_csa(walks).unwrap();
        assert!(k.lines_to_sort(false).is_none());
        let first = k.route_scalar_csa(query()).unwrap();
        let mut fork = k.fork(None);
        let sort = k.lines_to_sort(false).unwrap();
        // Only one thread does it, and searches go on meanwhile.
        assert!(fork.lines_to_sort(false).is_none() && k.lines_to_sort(true).is_none());
        let meanwhile = k.route_scalar_csa(query()).unwrap();
        sort();
        for k in [&mut k, &mut fork] {
            assert!(k.lines.get().is_some() && k.lines_to_sort(true).is_none());
            let after = k.route_scalar_csa(query()).unwrap();
            for r in [&meanwhile, &after] {
                assert_eq!(r.best_arrival, first.best_arrival);
                assert_eq!(r.chain_trip_or_candidate, first.chain_trip_or_candidate);
            }
        }
    }

    #[test]
    fn a_line_holds_equal_pieces_in_order_at_every_stop() {
        let (k, starts) = random_service(7, 80_000);
        let lines = k.lines.get().unwrap();
        let mut seen = vec![false; k.calls.piece_count()];
        let (mut shared, mut boards, mut exits) = (0, 0, 0);
        for (id, line) in lines.lines.iter().enumerate() {
            let hops = k.calls.hops(line.shape);
            let (pieces, _) = lines.pieces(line);
            shared += usize::from(pieces.len() > 1);
            let mut before = vec![[0; 2]; hops.len()];
            let mut moves = false;
            for (slot, &piece) in (line.first_slot..).zip(pieces) {
                assert!(!std::mem::replace(&mut seen[piece as usize], true));
                let [place, at] = lines.places[piece as usize];
                assert_eq!((place & LINE, at), (id as u32, slot));
                assert_eq!(k.calls.shape(piece).1, hops.len() as u32);
                assert!(k.calls.hops(k.calls.shape(piece)) == hops);
                let first = k.calls.first_segment(piece);
                let begins = starts.binary_search(&(first as u32)).is_ok();
                assert_eq!(place & FOLLOWS == 0, begins);
                let moved = !begins && k.calls.at(first - 1).to != hops[0].from;
                assert_eq!(place & MOVES != 0, moved);
                moves |= moved;
                for (position, before) in before.iter_mut().enumerate() {
                    let segment = k.calls.at(first + position);
                    let clock = [segment.departure, segment.arrival];
                    assert_eq!(k.calls.departure_at(piece, position), clock[0]);
                    assert_eq!(k.calls.arrival_at(piece, position), clock[1]);
                    assert!(before[0] <= clock[0] && before[1] <= clock[1]);
                    *before = clock;
                }
            }
            assert_eq!(line.moves, moves);
            let [first, last] = [pieces[0], pieces[pieces.len() - 1]];
            let check = |visits: &[Visit], hop, times: [u32; 2]| {
                let visit = visits.iter().find(|v| (v.line, v.hop) == (id as u32, hop));
                let visit = visit.unwrap();
                assert_eq!([visit.earliest, visit.latest], times);
            };
            for (position, hop) in hops.iter().enumerate() {
                if hop.can_board() {
                    let times = [first, last].map(|p| k.calls.departure_at(p, position));
                    check(lines.boards_at(hop.from as usize), position as u32, times);
                    boards += 1;
                }
                if hop.can_alight() {
                    let times = [first, last].map(|p| k.calls.arrival_at(p, position));
                    check(lines.exits_at(hop.to as usize), position as u32, times);
                    exits += 1;
                }
            }
            if moves {
                let times = [first, last].map(|p| k.calls.start(p));
                check(lines.exits_at(hops[0].from as usize), NEVER, times);
                exits += 1;
            }
        }
        assert!(shared > 0 && seen.iter().all(|&piece| piece));
        assert_eq!((boards, exits), (lines.boards.len(), lines.exits.len()));
    }
}
