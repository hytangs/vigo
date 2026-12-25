//! The timetable's segments in run order. A day repeats itself: vehicles of a
//! line call at the same stops with the same running times, only later. Each
//! run is cut into short pieces, and a piece holds just where its stops and
//! its running times are kept, and when it starts. Equal stops and equal
//! running times are kept once.
use super::*;
use std::hash::{BuildHasherDefault, Hasher};

/// A stop decides by itself whether a piece ends before it, so two runs that
/// share stops only in part still share the pieces of that part. One stop in
/// this many ends a piece, and so does a vehicle that goes on from another
/// stop than it arrived at.
const CUT: u32 = 16;
const MAX_PIECE: usize = 64;
/// A piece's clocks count seconds from its first departure in 16 bits. One
/// segment that takes longer is a piece of its own, and keeps its duration
/// here in place of an offset.
const LONG: u32 = 1 << 31;

const BOARD: u8 = 1;
const ALIGHT: u8 = 2;
const GAP: u8 = 4;

#[derive(Clone, Copy)]
struct Piece {
    first: u32,
    stops: u32,
    clock: u32,
    departure: u32,
    sequence: u32,
    run: u32,
}

/// Where a segment leads, its number counted from its piece's first, and what
/// riders may do on it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Hop {
    pub from: u32,
    pub to: u32,
    sequence: u16,
    flags: u8,
}

impl Hop {
    #[inline(always)]
    pub fn can_board(&self) -> bool {
        self.flags & BOARD != 0
    }
    #[inline(always)]
    pub fn can_alight(&self) -> bool {
        self.flags & ALIGHT != 0
    }
}

/// One segment, as the timetable was given it.
#[derive(Clone, Copy)]
pub(super) struct Segment {
    pub departure: u32,
    pub arrival: u32,
    pub from: u32,
    pub to: u32,
    pub sequence: u32,
    pub can_board: bool,
    pub can_alight: bool,
    /// The vehicle's previous segment does not lead into this one.
    pub gap: bool,
}

pub(super) struct Calls {
    len: usize,
    /// For each 32 segments, the number of pieces that begin before them and,
    /// in the upper half, which of them begin one.
    directory: Vec<u64>,
    pieces: Vec<Piece>,
    hops: Vec<Hop>,
    clocks: Vec<[u16; 2]>,
    /// Clocks past this belong to one piece each and may change.
    shared_clocks: usize,
    run_trip: Vec<u32>,
}

/// Consecutive segments of one piece.
#[derive(Clone, Copy)]
pub(super) struct Span<'a> {
    /// The timetable index of the span's first segment.
    pub first: usize,
    hops: &'a [Hop],
    /// Empty for the one segment of a long piece.
    clocks: &'a [[u16; 2]],
    departure: u32,
    duration: u32,
    sequence: u32,
}

impl Span<'_> {
    pub fn len(&self) -> usize {
        self.hops.len()
    }
    #[inline(always)]
    pub fn at(&self, k: usize) -> Segment {
        let hop = self.hops[k];
        let [departure, arrival] = match self.clocks.get(k) {
            Some(&[departure, arrival]) => [
                self.departure + u32::from(departure),
                self.departure + u32::from(arrival),
            ],
            None => [self.departure, self.departure + self.duration],
        };
        Segment {
            departure,
            arrival,
            from: hop.from,
            to: hop.to,
            sequence: self.sequence + u32::from(hop.sequence),
            can_board: hop.flags & BOARD != 0,
            can_alight: hop.flags & ALIGHT != 0,
            gap: hop.flags & GAP != 0,
        }
    }
}

/// The clocks of one piece.
#[derive(Clone, Copy)]
pub(super) struct Ride<'a> {
    departure: u32,
    /// From the piece's first segment on; empty for a long piece.
    clocks: &'a [[u16; 2]],
    duration: u32,
}

impl Ride<'_> {
    #[inline(always)]
    pub fn departure(&self, position: usize) -> u32 {
        let clock = self.clocks.get(position);
        self.departure + clock.map_or(0, |&[departure, _]| u32::from(departure))
    }
    #[inline(always)]
    pub fn arrival(&self, position: usize) -> u32 {
        let clock = self.clocks.get(position);
        self.departure + clock.map_or(self.duration, |&[_, arrival]| u32::from(arrival))
    }
}

/// Multiply-rotate hashing. A hash only selects a candidate, whose content is
/// always compared, so speed matters more than resistance to collisions.
#[derive(Clone, Copy, Default)]
struct Mix(u64);
impl Mix {
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}
impl Hasher for Mix {
    fn finish(&self) -> u64 {
        // Multiplication mixes toward the high bits; tables use the low ones.
        self.0.rotate_left(26)
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("pieces are hashed a word at a time")
    }
    fn write_u64(&mut self, word: u64) {
        self.add(word);
    }
}

/// Keeps equal slices once. Returns where `new` begins in `kept`.
fn keep<T: Copy + PartialEq>(
    kept: &mut Vec<T>,
    index: &mut HashMap<u64, u32, BuildHasherDefault<Mix>>,
    hash: u64,
    new: &[T],
) -> u32 {
    let at = kept.len() as u32;
    let found = *index.entry(hash).or_insert(at) as usize;
    if kept.get(found..found + new.len()) == Some(new) {
        return found as u32;
    }
    kept.extend_from_slice(new);
    at
}

fn ends_piece(stop: u32) -> bool {
    let mut x = stop.wrapping_mul(0x9e37_79b1);
    x ^= x >> 15;
    x = x.wrapping_mul(0x85eb_ca77);
    (x ^ (x >> 13)).is_multiple_of(CUT)
}

impl Calls {
    /// The caller has checked that every run is one contiguous, chronological
    /// range of a single trip.
    pub fn new(input: &TimetableKernelInput) -> Self {
        let len = input.departure_seconds.len();
        let departure = &input.departure_seconds[..len];
        let arrival = &input.arrival_seconds[..len];
        let from = &input.from_stop[..len];
        let to = &input.to_stop[..len];
        let sequence = &input.sequence[..len];
        let run = &input.segment_run[..len];
        let trip = &input.segment_trip[..len];
        let board = &input.can_board[..len];
        let alight = &input.can_alight[..len];
        let gap = &input.continuity_break[..len];
        let mut calls = Self {
            len,
            directory: vec![0; len.div_ceil(32)],
            pieces: Vec::new(),
            hops: Vec::new(),
            clocks: Vec::new(),
            shared_clocks: 0,
            run_trip: vec![0; input.run_count as usize],
        };
        let (mut same_hops, mut same_clocks) = (HashMap::default(), HashMap::default());
        let mut hops = Vec::with_capacity(MAX_PIECE);
        let mut clocks = Vec::with_capacity(MAX_PIECE);
        // A piece is mostly what a trip of its line had there before. These
        // are the last piece to begin a run at each stop, and the last with
        // the hops kept at each place, which the next one probably follows.
        let mut began = vec![u32::MAX; input.stop_count as usize];
        let mut latest: Vec<u32> = Vec::new();
        let mut likely = None;
        let mut first = 0;
        while first < len {
            let (start, number) = (departure[first], sequence[first]);
            let hop = |i: usize| Hop {
                from: from[i],
                to: to[i],
                sequence: (sequence[i] - number) as u16,
                flags: if board[i] != 0 { BOARD } else { 0 }
                    | if alight[i] != 0 { ALIGHT } else { 0 }
                    | if gap[i] != 0 { GAP } else { 0 },
            };
            let clock = |i: usize| [(departure[i] - start) as u16, (arrival[i] - start) as u16];
            let short = |value: u32| value <= u32::from(u16::MAX);
            let mut end = first;
            while end < len
                && run[end] == run[first]
                && end - first < MAX_PIECE
                && (end == first || to[end - 1] == from[end])
                && (end - first < 2 || !ends_piece(from[end]))
                && short(departure[end] - start)
                && short(arrival[end] - start)
                && short(sequence[end] - number)
            {
                end += 1;
            }
            let long = end == first;
            end += usize::from(long);
            let begins = first == 0 || run[first - 1] != run[first];
            if begins {
                likely = began.get(from[first] as usize).copied();
            }
            let piece = calls.pieces.len() as u32;
            let before = likely
                .filter(|&before| before < piece)
                .map(|before| (calls.shape(before), calls.pieces[before as usize].clock))
                .filter(|&((_, count), _)| count as usize == end - first);
            let stops = match before {
                Some((shape, _))
                    if (first..end)
                        .zip(calls.hops(shape))
                        .all(|(i, &kept)| hop(i) == kept) =>
                {
                    shape.0
                }
                _ => {
                    let mut hash = Mix::default();
                    hops.clear();
                    hops.extend((first..end).map(hop));
                    for hop in &hops {
                        hash.add(u64::from(hop.from) | u64::from(hop.to) << 32);
                        hash.add(u64::from(hop.sequence) | u64::from(hop.flags) << 16);
                    }
                    keep(&mut calls.hops, &mut same_hops, hash.finish(), &hops)
                }
            };
            let clock = match before {
                _ if long => LONG | (arrival[first] - start),
                Some((_, kept))
                    if kept & LONG == 0
                        && (first..end)
                            .zip(&calls.clocks[kept as usize..])
                            .all(|(i, &kept)| clock(i) == kept) =>
                {
                    kept
                }
                _ => {
                    let mut hash = Mix::default();
                    clocks.clear();
                    clocks.extend((first..end).map(clock));
                    for &[leave, reach] in &clocks {
                        hash.add(u64::from(leave) | u64::from(reach) << 16);
                    }
                    keep(&mut calls.clocks, &mut same_clocks, hash.finish(), &clocks)
                }
            };
            latest.resize(calls.hops.len(), u32::MAX);
            let followed = std::mem::replace(&mut latest[stops as usize], piece);
            likely = followed.checked_add(1);
            if begins && let Some(began) = began.get_mut(from[first] as usize) {
                *began = piece;
            }
            calls.directory[first / 32] |= 1 << (32 + first % 32);
            calls.pieces.push(Piece {
                first: first as u32,
                stops,
                clock,
                departure: start,
                sequence: number,
                run: run[first],
            });
            calls.run_trip[run[first] as usize] = trip[first];
            first = end;
        }
        let mut before = 0;
        for word in &mut calls.directory {
            let begins = (*word >> 32).count_ones();
            *word |= u64::from(before);
            before += begins;
        }
        calls.shared_clocks = calls.clocks.len();
        calls.pieces.shrink_to_fit();
        calls.hops.shrink_to_fit();
        calls.clocks.shrink_to_fit();
        calls
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn byte_length(&self) -> usize {
        self.directory.capacity() * size_of::<u64>()
            + self.pieces.capacity() * size_of::<Piece>()
            + self.hops.capacity() * size_of::<Hop>()
            + self.clocks.capacity() * size_of::<[u16; 2]>()
            + self.run_trip.capacity() * size_of::<u32>()
    }

    /// The piece that holds `segment`.
    #[inline]
    fn piece(&self, segment: usize) -> usize {
        let word = self.directory[segment / 32];
        let upto = ((word >> 32) as u32) << (31 - segment % 32);
        (word as u32 + upto.count_ones()) as usize - 1
    }

    #[inline]
    fn span(&self, piece: usize, from: usize, to: usize) -> Span<'_> {
        let p = &self.pieces[piece];
        let start = p.first as usize;
        let end = self
            .pieces
            .get(piece + 1)
            .map_or(self.len, |next| next.first as usize);
        let (first, end) = (start.max(from), end.min(to));
        let (skip, stop) = (first - start, end - start);
        let hops = &self.hops[p.stops as usize + skip..p.stops as usize + stop];
        let (clocks, duration): (&[_], _) = if p.clock & LONG == 0 {
            let clocks = p.clock as usize;
            (&self.clocks[clocks + skip..clocks + stop], 0)
        } else {
            (&[], p.clock & !LONG)
        };
        Span {
            first,
            hops,
            clocks,
            departure: p.departure,
            duration,
            sequence: p.sequence,
        }
    }

    /// `range` in order, a piece at a time.
    #[inline]
    pub fn spans(
        &self,
        range: std::ops::Range<usize>,
    ) -> impl DoubleEndedIterator<Item = Span<'_>> + '_ {
        let pieces = if range.is_empty() {
            0..0
        } else {
            self.piece(range.start)..self.piece(range.end - 1) + 1
        };
        pieces.map(move |piece| self.span(piece, range.start, range.end))
    }

    /// `range` in order, each with its timetable index.
    pub fn segments(
        &self,
        range: std::ops::Range<usize>,
    ) -> impl DoubleEndedIterator<Item = (usize, Segment)> + '_ {
        self.spans(range)
            .flat_map(|span| (0..span.len()).map(move |k| (span.first + k, span.at(k))))
    }

    /// Where riders can board in `range`, part of one run, and when it leaves
    /// from there: the last first, and none that leaves before `time`.
    #[inline(always)]
    pub fn boardings_back(
        &self,
        range: std::ops::Range<usize>,
        time: u32,
        mut board: impl FnMut(usize, u32),
    ) {
        for span in self.spans(range).rev() {
            let mut leaves = |hop: &Hop, departure: u32| {
                if departure >= time && hop.can_board() {
                    board(hop.from as usize, departure);
                }
                departure >= time
            };
            let all = if span.clocks.is_empty() {
                leaves(&span.hops[0], span.departure)
            } else {
                let mut calls = span.hops.iter().zip(span.clocks).rev();
                calls.all(|(hop, &[departure, _])| {
                    leaves(hop, span.departure + u32::from(departure))
                })
            };
            if !all {
                return;
            }
        }
    }

    #[inline]
    pub fn at(&self, segment: usize) -> Segment {
        self.span(self.piece(segment), segment, segment + 1).at(0)
    }

    #[inline]
    pub fn departure(&self, segment: usize) -> u32 {
        let p = &self.pieces[self.piece(segment)];
        if p.clock & LONG != 0 {
            return p.departure;
        }
        let [departure, _] = self.clocks[p.clock as usize + segment - p.first as usize];
        p.departure + u32::from(departure)
    }

    pub fn piece_count(&self) -> usize {
        self.pieces.len()
    }

    /// Whether a piece follows another in its run, and whether the vehicle
    /// moves to another stop in between, where riders may also leave it. A
    /// run's pieces follow one another.
    pub fn follows(&self, piece: u32) -> (bool, bool) {
        let Some(before) = piece.checked_sub(1) else {
            return (false, false);
        };
        if self.pieces[before as usize].run != self.pieces[piece as usize].run {
            return (false, false);
        }
        let from = self.hops(self.shape(before));
        let next = &self.hops(self.shape(piece))[0];
        let moves = from[from.len() - 1].to != next.from && next.flags & GAP == 0;
        (true, moves)
    }

    #[cfg(test)]
    pub fn first_segment(&self, piece: u32) -> usize {
        self.pieces[piece as usize].first as usize
    }

    /// Where a piece's hops are kept, and how many it has. Pieces with equal
    /// hops keep them in the same place.
    pub fn shape(&self, piece: u32) -> (u32, u32) {
        let p = &self.pieces[piece as usize];
        let end = self
            .pieces
            .get(piece as usize + 1)
            .map_or(self.len, |next| next.first as usize);
        (p.stops, end as u32 - p.first)
    }

    #[inline(always)]
    pub fn hops(&self, (first, count): (u32, u32)) -> &[Hop] {
        &self.hops[first as usize..][..count as usize]
    }

    /// Whether piece `a`, of the same shape as `b`, is never later than it.
    pub fn never_later(&self, a: u32, b: u32) -> bool {
        let (first, second) = (&self.pieces[a as usize], &self.pieces[b as usize]);
        if first.clock == second.clock {
            return first.departure <= second.departure;
        }
        (0..self.shape(a).1 as usize).all(|position| {
            let (a, b) = (self.clock(first, position), self.clock(second, position));
            a[0] <= b[0] && a[1] <= b[1]
        })
    }

    #[inline(always)]
    fn clock(&self, piece: &Piece, position: usize) -> [u32; 2] {
        if piece.clock & LONG != 0 {
            return [piece.departure, piece.departure + (piece.clock & !LONG)];
        }
        let [departure, arrival] = self.clocks[piece.clock as usize + position];
        [
            piece.departure + u32::from(departure),
            piece.departure + u32::from(arrival),
        ]
    }

    #[inline(always)]
    pub fn ride(&self, piece: u32) -> Ride<'_> {
        let piece = &self.pieces[piece as usize];
        let (clocks, duration): (&[_], _) = if piece.clock & LONG != 0 {
            (&[], piece.clock & !LONG)
        } else {
            (&self.clocks[piece.clock as usize..], 0)
        };
        Ride {
            departure: piece.departure,
            clocks,
            duration,
        }
    }

    /// When a piece first departs.
    pub fn start(&self, piece: u32) -> u32 {
        self.pieces[piece as usize].departure
    }

    #[inline(always)]
    pub fn departure_at(&self, piece: u32, position: usize) -> u32 {
        self.clock(&self.pieces[piece as usize], position)[0]
    }

    #[inline(always)]
    pub fn arrival_at(&self, piece: u32, position: usize) -> u32 {
        self.clock(&self.pieces[piece as usize], position)[1]
    }

    pub fn run(&self, segment: usize) -> u32 {
        self.pieces[self.piece(segment)].run
    }

    #[inline]
    pub fn run_trip(&self, run: usize) -> u32 {
        self.run_trip[run]
    }

    /// The trip of `segment`.
    pub fn trip(&self, segment: usize) -> u32 {
        self.run_trip(self.run(segment) as usize)
    }

    /// The first segment of `range`, part of one run, that departs at `time`
    /// or later; the range's end if none does.
    #[inline]
    pub fn departing(&self, range: std::ops::Range<usize>, time: u32) -> usize {
        let (mut low, mut high) = (range.start, range.end);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.departure(middle) < time {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// Prepare the pieces of `changes`, each a segment and its new clock and
    /// in segment order, for [`Self::set_clock`]. False if one of them cannot
    /// hold its old and new clocks together; nothing changed then.
    pub fn reserve_clocks(&mut self, changes: &[(usize, u32, u32)]) -> bool {
        let mut pieces: Vec<(usize, u32)> = Vec::new();
        for group in changes.chunk_by(|a, b| self.piece(a.0) == self.piece(b.0)) {
            let piece = self.piece(group[0].0);
            let old = self.span(piece, 0, self.len);
            let segments = || (0..old.len()).map(|k| old.at(k));
            let earliest = segments()
                .map(|s| s.departure)
                .chain(group.iter().map(|c| c.1))
                .min()
                .unwrap();
            let latest = segments()
                .map(|s| s.arrival)
                .chain(group.iter().map(|c| c.2))
                .max()
                .unwrap();
            if old.clocks.is_empty() {
                continue;
            }
            if latest - earliest > u32::from(u16::MAX) {
                return false;
            }
            pieces.push((piece, earliest));
        }
        for (piece, earliest) in pieces {
            let old = self.span(piece, 0, self.len);
            let own: Vec<_> = (0..old.len())
                .map(|k| {
                    let s = old.at(k);
                    [
                        (s.departure - earliest) as u16,
                        (s.arrival - earliest) as u16,
                    ]
                })
                .collect();
            let at = self.pieces[piece].clock as usize;
            if at < self.shared_clocks {
                self.pieces[piece].clock = self.clocks.len() as u32;
                self.clocks.extend(own);
            } else {
                self.clocks[at..at + own.len()].copy_from_slice(&own);
            }
            self.pieces[piece].departure = earliest;
        }
        true
    }

    /// Change one clock [`Self::reserve_clocks`] made room for.
    pub fn set_clock(&mut self, segment: usize, departure: u32, arrival: u32) {
        let piece = self.piece(segment);
        let p = &mut self.pieces[piece];
        if p.clock & LONG != 0 {
            p.departure = departure;
            p.clock = LONG | (arrival - departure);
        } else {
            self.clocks[p.clock as usize + segment - p.first as usize] = [
                (departure - p.departure) as u16,
                (arrival - p.departure) as u16,
            ];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(runs: &[&[(u32, u32, u32, u32)]]) -> TimetableKernelInput {
        let rows: Vec<_> = runs.concat();
        let run: Vec<u32> = runs
            .iter()
            .enumerate()
            .flat_map(|(r, rows)| vec![r as u32; rows.len()])
            .collect();
        let column = |f: &dyn Fn(usize) -> u32| (0..rows.len()).map(f).collect::<Vec<_>>();
        TimetableKernelInput {
            stop_count: 4096,
            run_count: runs.len() as u32,
            departure_seconds: column(&|i| rows[i].0).into(),
            arrival_seconds: column(&|i| rows[i].1).into(),
            from_stop: column(&|i| rows[i].2).into(),
            to_stop: column(&|i| rows[i].3).into(),
            sequence: column(&|i| i as u32 * 3 + if i > 2 { 70_000 } else { 0 }).into(),
            segment_trip: run.iter().map(|r| r + 5).collect::<Vec<_>>().into(),
            segment_run: run.into(),
            continuity_break: (0..rows.len())
                .map(|i| u8::from(i % 7 == 0))
                .collect::<Vec<_>>()
                .into(),
            can_board: (0..rows.len())
                .map(|i| u8::from(i % 5 != 0))
                .collect::<Vec<_>>()
                .into(),
            can_alight: (0..rows.len())
                .map(|i| u8::from(i % 3 != 0))
                .collect::<Vec<_>>()
                .into(),
            trip_start: vec![].into(),
            departure_offset: vec![].into(),
            departure_order: vec![].into(),
            transfer_offset: vec![].into(),
            transfer_to: vec![].into(),
            transfer_duration: vec![].into(),
            forbidden_same_stop: vec![].into(),
            same_stop_transfer_minimum: None,
            minimum_transfer_buffer_seconds: None,
        }
    }

    fn check(calls: &Calls, input: &TimetableKernelInput) {
        let len = input.departure_seconds.len();
        assert_eq!(calls.len(), len);
        let same = |i: usize, s: Segment| {
            assert_eq!(s.departure, input.departure_seconds[i]);
            assert_eq!(s.arrival, input.arrival_seconds[i]);
            assert_eq!((s.from, s.to), (input.from_stop[i], input.to_stop[i]));
            assert_eq!(s.sequence, input.sequence[i]);
            assert_eq!(s.can_board, input.can_board[i] == 1);
            assert_eq!(s.can_alight, input.can_alight[i] == 1);
            assert_eq!(s.gap, input.continuity_break[i] == 1);
        };
        for i in 0..len {
            same(i, calls.at(i));
            assert_eq!(calls.departure(i), input.departure_seconds[i]);
            assert_eq!(calls.run(i), input.segment_run[i]);
            assert_eq!(calls.trip(i), input.segment_trip[i]);
        }
        for (from, to) in [
            (0, len),
            (len / 3, len - len / 4),
            (len / 2, len / 2),
            (1, 2),
        ] {
            let forward: Vec<_> = calls.segments(from..to).collect();
            assert!(forward.iter().map(|s| s.0).eq(from..to));
            forward.iter().for_each(|&(i, s)| same(i, s));
            let backward = calls.segments(from..to).rev().map(|s| s.0);
            assert!(backward.eq((from..to).rev()));
            for time in [0, input.departure_seconds[from.midpoint(to).min(len - 1)]] {
                let back = calls.segments(from..to).rev().map(|s| s.1);
                let expected = back
                    .take_while(|s| s.departure >= time)
                    .filter(|s| s.can_board)
                    .map(|s| (s.from as usize, s.departure));
                let mut found = Vec::new();
                calls.boardings_back(from..to, time, |stop, at| found.push((stop, at)));
                assert!(expected.eq(found));
            }
        }
    }

    fn day() -> Vec<Vec<(u32, u32, u32, u32)>> {
        let mut runs: Vec<Vec<_>> = (0..40)
            .map(|r| {
                (0..90)
                    .map(|k| {
                        let start = 1000 * r + 60 * k;
                        (start, start + 55, 100 + k % 80, 101 + k % 80)
                    })
                    .collect()
            })
            .collect();
        // Segments, and gaps between them, longer than 16 bits of seconds.
        runs.push(vec![
            (10, 90_000, 1, 2),
            (90_000, 90_100, 2, 3),
            (180_000, 180_001, 3, 9),
            (180_001, 180_001, 9, 8),
        ]);
        runs
    }

    #[test]
    fn every_segment_reads_back_and_repeats_are_kept_once() {
        let runs = day();
        let runs: Vec<_> = runs.iter().map(|r| r.as_slice()).collect();
        let input = input(&runs);
        let calls = Calls::new(&input);
        check(&calls, &input);
        // Equal running times are kept once; flags here differ by run.
        assert!(calls.clocks.len() < calls.len() / 10);
        assert!(calls.pieces.iter().any(|p| p.clock & LONG != 0));
    }

    #[test]
    fn equal_hashes_do_not_join_different_content() {
        let (mut kept, mut index) = (Vec::new(), HashMap::default());
        assert_eq!(keep(&mut kept, &mut index, 7, &[1, 2, 3]), 0);
        assert_eq!(keep(&mut kept, &mut index, 7, &[1, 2]), 0);
        assert_eq!(keep(&mut kept, &mut index, 7, &[4, 5]), 3);
        assert_eq!(keep(&mut kept, &mut index, 7, &[1, 2, 3, 4, 5, 6]), 5);
        assert_eq!(kept, [1, 2, 3, 4, 5, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn changed_clocks_stay_with_their_own_piece() {
        let runs = day();
        let slices: Vec<_> = runs.iter().map(|r| r.as_slice()).collect();
        let mut calls = Calls::new(&input(&slices));
        let mut rows = runs.concat();
        let last = rows.len() - 4;
        for round in 0..3 {
            let changes: Vec<_> = [5, 6, 95, 96, 97, 3599, last]
                .map(|i: usize| (i, rows[i].0 + 7 - round * 3, rows[i].1 + 9 - round))
                .to_vec();
            assert!(calls.reserve_clocks(&changes));
            for &(i, departure, arrival) in &changes {
                calls.set_clock(i, departure, arrival);
                (rows[i].0, rows[i].1) = (departure, arrival);
                for (i, row) in rows.iter().enumerate() {
                    let s = calls.at(i);
                    assert_eq!((s.departure, s.arrival, s.from, s.to), *row);
                }
            }
        }
        let clocks = calls.clocks.len();
        assert!(!calls.reserve_clocks(&[(5, rows[5].0, 500_000)]));
        assert_eq!(calls.clocks.len(), clocks);
        assert_eq!(calls.at(5).arrival, rows[5].1);
    }
}
