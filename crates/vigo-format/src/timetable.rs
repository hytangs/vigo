//! Read a service slice directly from SQLite into native column buffers.
//! No per-connection objects or strings cross the Node-API boundary.
use rusqlite::Connection;
use std::collections::HashMap;
use vigo_route::types::*;
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceInstance {
    pub service_id: String,
    pub offset_seconds: i32,
    pub service_date: String,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceTimetableInput {
    pub store_path: String,
    pub stop_ids: Vec<String>,
    pub service_ids: Vec<String>,
    pub has_connection_permissions: bool,
    pub segment_count: Option<u32>,
    pub service_instances: Option<Vec<ServiceInstance>>,
    /// Include departures through this service-clock second. Used only for
    /// scheduled slices; realtime preparation needs the unfiltered source.
    pub maximum_departure_seconds: Option<u32>,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, derive(PartialEq))]
pub struct ServiceTimetableResult {
    pub stop_ids: Vec<String>,
    pub departure_seconds: U32Buffer,
    pub arrival_seconds: U32Buffer,
    pub from_stop: U32Buffer,
    pub to_stop: U32Buffer,
    pub sequence: U32Buffer,
    pub segment_trip: U32Buffer,
    pub segment_run: U32Buffer,
    pub continuity_break: U8Buffer,
    pub can_board: U8Buffer,
    pub can_alight: U8Buffer,
    pub trip_start: U32Buffer,
    pub trip_ids: Vec<String>,
    pub route_ids: Vec<String>,
    pub service_ids: Vec<String>,
    pub direction_ids: Vec<String>,
    pub trip_service_dates: Vec<String>,
    pub run_count: u32,
    pub stop_count: u32,
}

/// Block trips of some calendars, from the compacted rows of a store.
pub struct StoredBlockTrips {
    /// Calendar identifiers of every block trip, in byte order.
    pub services: Vec<String>,
    /// In trip identifier order.
    pub trips: Vec<StoredBlockTrip>,
}

/// A trip that `trip_operations` assigns a block. Its first and last
/// `connections` rows are packed as SQLite packs `(stop_sequence << 32) |
/// departure` and `(stop_sequence << 32) | arrival`.
pub struct StoredBlockTrip {
    pub trip: String,
    /// Index of its `trips.service_id` in [`StoredBlockTrips::services`].
    pub service: u32,
    /// Rank of its block identifier among all of them, in byte order.
    pub block: u32,
    pub head: i64,
    pub tail: i64,
}

/// Every trip with a `trip_operations` block, a listed `trips.service_id`
/// and a `connections` row, from the store at `path` as compacted in memory.
/// None when no compaction of the file as it is now is retained, or when its
/// block rows could not be read.
pub fn stored_block_trips(path: &str, services: &[String]) -> Option<StoredBlockTrips> {
    scan::block_trips(path, services)
}

/// Heap bytes of the compacted rows kept in memory for the store at `path`.
pub fn retained_service_store_bytes(path: &str) -> usize {
    scan::retained_bytes(path)
}

/// Forget the compacted rows of every store, which the next read builds
/// again. False if none were kept.
pub fn release_service_stores() -> bool {
    scan::release()
}

fn source_error(error: impl std::fmt::Display) -> Error {
    Error::from_reason(format!("Native service timetable: {error}"))
}

#[cfg(test)]
fn stop_index(ids: &mut Vec<String>, index: &mut HashMap<String, u32>, id: &str) -> u32 {
    if let Some(&value) = index.get(id) {
        return value;
    }
    let value = ids.len() as u32;
    ids.push(id.to_owned());
    index.insert(id.to_owned(), value);
    value
}

// Match JavaScript's U32Buffer assignment for the admitted numeric columns.
fn seconds(value: f64) -> u32 {
    if (0.0..4_294_967_296.0).contains(&value) {
        value as u32
    } else {
        value.trunc().rem_euclid(4_294_967_296.0) as u32
    }
}
/// The service slice in canonical (offset-major) order, equal to the SQL join
/// below. The first read of an unchanged store reads its connections primary
/// key once, in parallel trip ranges, and keeps every row compacted in memory:
/// trips share stop patterns and time profiles. Later reads of any service
/// set, such as another service date, replay that memory without SQLite.
pub fn read_service_timetable(input: ServiceTimetableInput) -> Result<ServiceTimetableResult> {
    scan::read(input, false)
}

/// Compiled Cities assign every connection the service of its trip. Use
/// that index to avoid decoding inactive calendars on the first query.
/// General-purpose callers can supply rows without a trips dictionary.
pub fn read_city_service_timetable(input: ServiceTimetableInput) -> Result<ServiceTimetableResult> {
    scan::read(input, true)
}

/// Best-effort, concurrent with the first pedestrian hierarchy load. The
/// actual reader checks the file generation and coverage again.
pub fn preload_city_services(path: &str, permissions: bool, services: &[String]) {
    if scan::generation(path).is_some() {
        let _ = scan::store(path, permissions, scan::workers(), Some(services));
    }
}

/// FxHash, for the short stop, trip and service identifiers of prepared City
/// data; it does not resist chosen collisions, so never key it by request input.
#[derive(Default)]
pub struct IdHasher(u64);
impl std::hash::Hasher for IdHasher {
    fn finish(&self) -> u64 {
        // A multiply carries entropy only toward high bits, while hash tables
        // pick buckets by the low ones: move the mixed half down, or keys
        // differing only before their last bytes share a few buckets.
        self.0.rotate_left(26)
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, tail) = bytes.as_chunks::<8>();
        for word in words {
            self.write_u64(u64::from_le_bytes(*word));
        }
        if !tail.is_empty() {
            let mut word = [0; 8];
            word[..tail.len()].copy_from_slice(tail);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
    #[inline]
    fn write_u64(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.write_u64(value as u64);
    }
}
/// A map keyed by prepared identifiers, hashed with [`IdHasher`].
pub type IdMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<IdHasher>>;

mod scan {
    mod compact;
    mod pages;
    use super::*;
    use std::sync::{Arc, Mutex};

    type Map<K, V> = IdMap<K, V>;

    struct Instance {
        offset: i32,
        date: String,
    }
    /// Stops absent from the caller's dictionary are numbered after it.
    const UNKNOWN: u32 = 1 << 31;

    /// Each inexact frequency template's departures, every headway from each
    /// window's start; GTFS `end_time` is exclusive. These are ordinary
    /// scheduled trips, as the City compiler makes of `exact_times=1`.
    fn frequency_departures(db: &Connection) -> Result<Map<String, Vec<f64>>> {
        let mut departures: Map<String, Vec<f64>> = Map::default();
        let table: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='frequencies')",
                [],
                |r| r.get(0),
            )
            .map_err(source_error)?;
        if !table {
            return Ok(departures);
        }
        let mut statement = db
            .prepare("SELECT trip_id,start_time,end_time,headway_secs FROM frequencies WHERE exact_times=0")
            .map_err(source_error)?;
        let mut rows = statement.query([]).map_err(source_error)?;
        while let Some(row) = rows.next().map_err(source_error)? {
            let trip: String = row.get(0).map_err(source_error)?;
            let [from, to, headway] = [1, 2, 3].map(|i| row.get::<_, f64>(i).unwrap_or(f64::NAN));
            let count = ((to - from) / headway).ceil();
            if !(headway > 0. && to > from && (1.0..=100_000.0).contains(&count)) {
                continue;
            }
            let list = departures.entry(trip).or_default();
            list.extend((0..count as usize).map(|i| from + i as f64 * headway));
        }
        for list in departures.values_mut() {
            list.sort_by(f64::total_cmp);
            list.dedup();
        }
        Ok(departures)
    }

    #[derive(Default)]
    struct Chunk {
        departure: Vec<u32>,
        arrival: Vec<u32>,
        from: Vec<u32>,
        to: Vec<u32>,
        sequence: Vec<u32>,
        breaks: Vec<u8>,
        board: Vec<u8>,
        alight: Vec<u8>,
        trip_start: Vec<u32>,
        trip_ids: Vec<String>,
        route_ids: Vec<String>,
        service_ids: Vec<String>,
        direction_ids: Vec<String>,
        trip_service_dates: Vec<String>,
        trip_offsets: Vec<i32>,
    }

    /// One row of the trip being emitted, in the caller's stop numbering.
    struct Row {
        departure: f64,
        arrival: f64,
        route: u32,
        service: u32,
        direction: u32,
        from: u32,
        to: u32,
        sequence: f64,
        board: bool,
        alight: bool,
        headway: bool,
    }

    fn key(value: f64) -> u64 {
        (value + 0.0).to_bits()
    }

    /// Equality of short identifiers, compared in place.
    #[inline(always)]
    fn same(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        match (a.last_chunk::<8>(), b.last_chunk::<8>()) {
            // The last eight bytes differ first between related identifiers,
            // and cover what whole words leave over.
            (Some(x), Some(y)) => {
                let (a, b) = (a.as_chunks::<8>().0, b.as_chunks::<8>().0);
                x == y && a.iter().zip(b).all(|(x, y)| x == y)
            }
            _ => a.iter().zip(b).all(|(x, y)| x == y),
        }
    }

    /// Identifiers interned by their bytes; a repeat of the last value is
    /// resolved without hashing.
    #[derive(Default)]
    struct Interner {
        names: Vec<String>,
        index: Map<Box<[u8]>, u32>,
        last_id: Option<u32>,
    }
    impl Interner {
        #[inline(always)]
        fn intern(&mut self, bytes: &[u8]) -> Result<u32> {
            self.intern_likely(bytes, self.last_id)
        }
        /// As `intern`, looking at `likely` before hashing.
        #[inline(always)]
        fn intern_likely(&mut self, bytes: &[u8], likely: Option<u32>) -> Result<u32> {
            if let Some(id) = likely
                && same(self.names[id as usize].as_bytes(), bytes)
            {
                self.last_id = likely;
                return Ok(id);
            }
            self.search(bytes)
        }
        #[inline(never)]
        fn search(&mut self, bytes: &[u8]) -> Result<u32> {
            let id = match self.index.get(bytes) {
                Some(&id) => id,
                None => {
                    let name = std::str::from_utf8(bytes).map_err(source_error)?;
                    let id = self.names.len() as u32;
                    self.names.push(name.to_owned());
                    self.index.insert(bytes.into(), id);
                    id
                }
            };
            self.last_id = Some(id);
            Ok(id)
        }
    }

    /// One stop-to-stop step of a trip pattern, without its times.
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct Step {
        route: u32,
        service: u32,
        direction: u32,
        from: u32,
        to: u32,
        /// The stored `stop_sequence`, bit for bit.
        sequence: u64,
        flags: u8,
    }
    const BOARD: u8 = 1;
    const ALIGHT: u8 = 2;
    const HEADWAY: u8 = 4;

    struct Pattern {
        start: u32,
        end: u32,
        services: Box<[u32]>,
    }

    struct StoredTrip {
        id_end: u32,
        pattern: u32,
        /// Start of the trip's times in `offsets`, or with `LITERAL` set, in
        /// `literal`.
        times: u32,
        base: f64,
    }
    const LITERAL: u32 = 1 << 31;

    /// Store rows compacted: trips share stop patterns and time profiles.
    #[derive(Default)]
    struct Tables {
        routes: Interner,
        directions: Interner,
        services: Interner,
        stops: Interner,
        /// Every trip identifier, concatenated in primary-key order.
        ids: String,
        trips: Vec<StoredTrip>,
        patterns: Vec<Pattern>,
        steps: Vec<Step>,
        pattern_index: Map<Box<[Step]>, u32>,
        /// The last pattern to start at each stop.
        started: Vec<u32>,
        /// Departure and arrival offsets from a trip's first departure.
        offsets: Vec<[i32; 2]>,
        profile_index: Map<Box<[i32]>, u32>,
        /// Times that offsets cannot reproduce bit for bit.
        literal: Vec<[f64; 2]>,
    }
    impl Tables {
        fn pattern(&mut self, steps: &[Step]) -> u32 {
            let stop = steps[0].from as usize;
            if self.started.len() <= stop {
                self.started.resize(self.stops.names.len(), UNKNOWN);
            }
            // Another trip of the line often started here before this one.
            if let Some(pattern) = self.patterns.get(self.started[stop] as usize)
                && self.steps[pattern.start as usize..pattern.end as usize] == *steps
            {
                return self.started[stop];
            }
            let id = self.search_pattern(steps);
            self.started[stop] = id;
            id
        }
        fn search_pattern(&mut self, steps: &[Step]) -> u32 {
            if let Some(&id) = self.pattern_index.get(steps) {
                return id;
            }
            let start = self.steps.len() as u32;
            self.steps.extend_from_slice(steps);
            let mut services: Vec<u32> = steps.iter().map(|s| s.service).collect();
            services.sort_unstable();
            services.dedup();
            let id = self.patterns.len() as u32;
            self.patterns.push(Pattern {
                start,
                end: self.steps.len() as u32,
                services: services.into(),
            });
            self.pattern_index.insert(steps.into(), id);
            id
        }
        // Hash the contiguous values in one pass. The retained column
        // still indexes pairs, including negative offsets.
        fn profile(&mut self, offsets: &[[i32; 2]]) -> u32 {
            let key = offsets.as_flattened();
            if let Some(&start) = self.profile_index.get(key) {
                return start;
            }
            let start = self.offsets.len() as u32;
            self.offsets.extend_from_slice(offsets);
            self.profile_index.insert(key.into(), start);
            start
        }
        /// Fails before an index would reach a reserved bit.
        fn check(&self) -> Result<()> {
            let limit = (LITERAL - 1) as usize;
            if self.ids.len() > u32::MAX as usize
                || self.steps.len() > limit
                || self.offsets.len() > limit
                || self.literal.len() > limit
                || self.stops.names.len() > limit
            {
                return Err(source_error("store too large for one service timetable"));
            }
            Ok(())
        }
    }

    /// Exact integer offset of `value` from `base`, when adding it back
    /// reproduces `value` bit for bit.
    fn offset(base: f64, value: f64) -> Option<i32> {
        let delta = value - base;
        let offset = delta as i32;
        (f64::from(offset) == delta && (base + f64::from(offset)).to_bits() == value.to_bits())
            .then_some(offset)
    }

    /// The rows of one trip-id range, in primary-key order.
    struct Builder<'a> {
        tables: Tables,
        permissions: &'a Map<String, Map<u64, (bool, bool)>>,
        trip_permissions: Option<&'a Map<u64, (bool, bool)>>,
        trip_id: Vec<u8>,
        open: bool,
        steps: Vec<Step>,
        times: Vec<[f64; 2]>,
        profile: Vec<[i32; 2]>,
        /// The stop last seen after each stop.
        next: Vec<u32>,
    }
    impl<'a> Builder<'a> {
        fn new(permissions: &'a Map<String, Map<u64, (bool, bool)>>) -> Self {
            Self {
                tables: Tables::default(),
                permissions,
                trip_permissions: None,
                trip_id: vec![],
                open: false,
                steps: vec![],
                times: vec![],
                profile: vec![],
                next: vec![],
            }
        }
        fn row(&mut self, row: &rusqlite::Row) -> Result<()> {
            let bytes = |i| -> Result<&[u8]> {
                row.get_ref(i)
                    .map_err(source_error)?
                    .as_bytes()
                    .map_err(source_error)
            };
            let direction = match row.get_ref(5).map_err(source_error)? {
                rusqlite::types::ValueRef::Null => &[][..],
                value => value.as_bytes().map_err(source_error)?,
            };
            self.push(
                [
                    bytes(2)?,
                    bytes(3)?,
                    bytes(4)?,
                    direction,
                    bytes(6)?,
                    bytes(7)?,
                ],
                row.get(8).map_err(source_error)?,
                [
                    row.get(0).map_err(source_error)?,
                    row.get(1).map_err(source_error)?,
                ],
                row.get(9).map_err(source_error)?,
            )
        }
        #[inline(always)]
        fn push(
            &mut self,
            [id, route, service, direction, from, to]: [&[u8]; 6],
            sequence: f64,
            times: [f64; 2],
            headway: bool,
        ) -> Result<()> {
            if !self.open || !same(id, &self.trip_id) {
                self.finish_trip()?;
                let text = std::str::from_utf8(id).map_err(source_error)?;
                self.trip_permissions = self.permissions.get(text);
                self.trip_id.clear();
                self.trip_id.extend_from_slice(id);
                self.open = true;
            }
            let service = self.tables.services.intern(service)?;
            let route = self.tables.routes.intern(route)?;
            let direction = self.tables.directions.intern(direction)?;
            // A trip's next row usually starts where the last one ended,
            // which the stop interner returns without hashing.
            let from = self.tables.stops.intern(from)?;
            let next = self.next.get(from as usize).copied();
            let to = self
                .tables
                .stops
                .intern_likely(to, next.filter(|&id| id != UNKNOWN))?;
            if next != Some(to) {
                if next.is_none() {
                    self.next.resize(self.tables.stops.names.len(), UNKNOWN);
                }
                self.next[from as usize] = to;
            }
            let (board, alight) = self
                .trip_permissions
                .and_then(|p| p.get(&key(sequence)).copied())
                .unwrap_or((true, true));
            self.steps.push(Step {
                route,
                service,
                direction,
                from,
                to,
                sequence: sequence.to_bits(),
                flags: (u8::from(board) * BOARD)
                    | (u8::from(alight) * ALIGHT)
                    | (u8::from(headway) * HEADWAY),
            });
            self.times.push(times);
            Ok(())
        }

        fn finish_trip(&mut self) -> Result<()> {
            if !self.open {
                return Ok(());
            }
            let tables = &mut self.tables;
            let pattern = tables.pattern(&self.steps);
            let base = self.times[0][0];
            self.profile.clear();
            let exact = self.times.iter().all(|&[departure, arrival]| {
                match (offset(base, departure), offset(base, arrival)) {
                    (Some(d), Some(a)) => {
                        self.profile.push([d, a]);
                        true
                    }
                    _ => false,
                }
            });
            let times = if exact {
                tables.profile(&self.profile)
            } else {
                let start = tables.literal.len() as u32 | LITERAL;
                tables.literal.extend_from_slice(&self.times);
                start
            };
            // The identifier was checked when the trip began.
            tables
                .ids
                .push_str(std::str::from_utf8(&self.trip_id).map_err(source_error)?);
            tables.trips.push(StoredTrip {
                id_end: tables.ids.len() as u32,
                pattern,
                times,
                base,
            });
            tables.check()?;
            self.steps.clear();
            self.times.clear();
            self.open = false;
            Ok(())
        }
    }

    /// Every row of one unchanged store, compacted for replay. A read of any
    /// service set then walks memory instead of SQLite.
    pub(super) struct Store {
        /// Sorted service IDs read in full, including services with no trips.
        /// None means every calendar is available.
        coverage: Option<Vec<String>>,
        routes: Vec<String>,
        directions: Vec<String>,
        services: Vec<String>,
        stops: Vec<String>,
        ids: String,
        trips: Vec<StoredTrip>,
        patterns: Vec<Pattern>,
        steps: Vec<Step>,
        offsets: Vec<[i32; 2]>,
        literal: Vec<[f64; 2]>,
        frequencies: Map<String, Vec<f64>>,
        blocks: Option<Blocks>,
    }

    /// Trips with a block, as (trip, calendar, block rank) in trip order.
    /// Ranks follow identifier byte order, so they compare as identifiers do.
    #[derive(Default)]
    struct Blocks {
        services: Vec<String>,
        trips: Vec<[u32; 3]>,
    }

    /// Block rows as read, before they are matched to stored trips.
    #[derive(Default)]
    struct BlockRows {
        services: Vec<String>,
        ids: String,
        /// (end of the trip identifier in `ids`, calendar, block rank).
        rows: Vec<[u32; 3]>,
    }
    impl BlockRows {
        /// Each row's stored trip. Both lists are in identifier byte order,
        /// so one forward walk matches them; a row without connections has
        /// no stored trip and is dropped.
        fn resolve(self, store: &Store) -> Blocks {
            let mut trips = Vec::with_capacity(self.rows.len());
            let mut cursor = 0;
            let mut start = 0;
            for &[end, service, block] in &self.rows {
                let id = &self.ids[start..end as usize];
                start = end as usize;
                while cursor < store.trips.len() && store.id(cursor) < id {
                    cursor += 1;
                }
                if cursor < store.trips.len() && store.id(cursor) == id {
                    trips.push([cursor as u32, service, block]);
                }
            }
            Blocks {
                services: self.services,
                trips,
            }
        }
    }

    /// The blocks of the trips in `store`, from the pages of their table. Both
    /// are in identifier byte order. None if a trip has several calendars or
    /// the table is not as expected.
    fn page_blocks(pages: &pages::Whole, store: &Store) -> Option<Blocks> {
        if store.patterns.iter().any(|p| p.services.len() != 1) {
            return None;
        }
        let (mut cursor, mut names, mut trips) = (0, Interner::default(), Vec::new());
        pages.rows("trip_operations", &mut |[trip, block, _]| {
            let (pages::Value::Text(trip), true) = (trip, cursor < store.trips.len()) else {
                return Ok(());
            };
            while store.id(cursor).as_bytes() < trip {
                cursor += 1;
                if cursor == store.trips.len() {
                    return Ok(());
                }
            }
            if let pages::Value::Text(block) = block
                && same(store.id(cursor).as_bytes(), trip)
            {
                let pattern = &store.patterns[store.trips[cursor].pattern as usize];
                trips.push([cursor as u32, pattern.services[0], names.intern(block)?]);
            }
            Ok(())
        })?;
        // Renumber calendars and blocks by identifier.
        let ranks = |names: &[String]| {
            let mut order: Vec<u32> = (0..names.len() as u32).collect();
            order.sort_unstable_by_key(|&id| &names[id as usize]);
            let mut rank = vec![0; names.len()];
            for (position, &id) in order.iter().enumerate() {
                rank[id as usize] = position as u32;
            }
            rank
        };
        let (services, blocks) = (ranks(&store.services), ranks(&names.names));
        for [_, service, block] in &mut trips {
            *service = services[*service as usize];
            *block = blocks[*block as usize];
        }
        let mut services = store.services.clone();
        services.sort_unstable();
        Some(Blocks { services, trips })
    }

    /// Every block trip of the store, or None when its tables cannot be read
    /// as text, which callers then query themselves.
    fn read_blocks(path: &str, selected: Option<&str>) -> Option<BlockRows> {
        let db = crate::open_reader(path).ok()?;
        let _ = db.execute_batch("PRAGMA mmap_size=268435456;");
        let table: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='trip_operations')",
                [],
                |r| r.get(0),
            )
            .ok()?;
        if !table {
            return Some(BlockRows::default());
        }
        let sql = if selected.is_some() {
            "SELECT t.trip_id,t.service_id,o.block_id FROM trips t INDEXED BY trips_service
             CROSS JOIN trip_operations o USING(trip_id)
             WHERE t.service_id IN (SELECT value FROM json_each(?1)) AND o.block_id IS NOT NULL ORDER BY t.trip_id"
        } else {
            "SELECT o.trip_id,t.service_id,o.block_id FROM trip_operations o
             JOIN trips t USING(trip_id) WHERE o.block_id IS NOT NULL ORDER BY o.trip_id"
        };
        let mut statement = db.prepare(sql).ok()?;
        let mut rows = statement.query(rusqlite::params_from_iter(selected)).ok()?;
        let (mut services, mut blocks) = (Map::<String, u32>::default(), Map::default());
        let mut read = BlockRows::default();
        let mut previous = String::new();
        while let Some(row) = rows.next().ok()? {
            let text = |i| row.get_ref(i).ok()?.as_str().ok();
            let id = |names: &mut Map<String, u32>, name: &str| match names.get(name) {
                Some(&id) => id,
                None => {
                    let id = names.len() as u32;
                    names.insert(name.to_owned(), id);
                    id
                }
            };
            let trip = text(0)?;
            // The forward match needs byte order; any other collation
            // leaves the rows to the caller's own query.
            if trip <= previous.as_str() && !read.rows.is_empty() {
                return None;
            }
            previous.clear();
            previous.push_str(trip);
            read.ids.push_str(trip);
            let service = id(&mut services, text(1)?);
            let block = id(&mut blocks, text(2)?);
            read.rows
                .push([u32::try_from(read.ids.len()).ok()?, service, block]);
        }
        // Renumber calendars and blocks by identifier.
        let ranks = |names: Map<String, u32>| {
            let mut names: Vec<(String, u32)> = names.into_iter().collect();
            names.sort_unstable();
            let mut rank = vec![0; names.len()];
            for (position, (_, id)) in names.iter().enumerate() {
                rank[*id as usize] = position as u32;
            }
            (
                names.into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
                rank,
            )
        };
        let (names, service_rank) = ranks(services);
        let (_, block_rank) = ranks(blocks);
        for [_, service, block] in &mut read.rows {
            *service = service_rank[*service as usize];
            *block = block_rank[*block as usize];
        }
        read.services = names;
        read.ids.shrink_to_fit();
        Some(read)
    }

    impl Store {
        /// Joins range tables in key order and renumbers them as one.
        fn assemble(ranges: Vec<Tables>, frequencies: Map<String, Vec<f64>>) -> Result<Self> {
            let mut all = Tables::default();
            all.ids
                .reserve_exact(ranges.iter().map(|r| r.ids.len()).sum());
            all.trips
                .reserve_exact(ranges.iter().map(|r| r.trips.len()).sum());
            all.profile_index
                .reserve(ranges.iter().map(|r| r.profile_index.len()).sum());
            all.pattern_index
                .reserve(ranges.iter().map(|r| r.patterns.len()).sum());
            let mut remapped = Vec::new();
            for range in ranges {
                let renumber = |from: &Interner, to: &mut Interner| -> Result<Vec<u32>> {
                    from.names.iter().map(|n| to.intern(n.as_bytes())).collect()
                };
                let routes = renumber(&range.routes, &mut all.routes)?;
                let directions = renumber(&range.directions, &mut all.directions)?;
                let services = renumber(&range.services, &mut all.services)?;
                let stops = renumber(&range.stops, &mut all.stops)?;
                let patterns: Vec<u32> = range
                    .patterns
                    .iter()
                    .map(|p| {
                        remapped.clear();
                        remapped.extend(range.steps[p.start as usize..p.end as usize].iter().map(
                            |s| Step {
                                route: routes[s.route as usize],
                                service: services[s.service as usize],
                                direction: directions[s.direction as usize],
                                from: stops[s.from as usize],
                                to: stops[s.to as usize],
                                ..*s
                            },
                        ));
                        all.pattern(&remapped)
                    })
                    .collect();
                // Profile starts already index the range's offset column.
                // A dense remap avoids building a second hash table per range.
                let mut profiles = vec![0; range.offsets.len()];
                for (offsets, &start) in &range.profile_index {
                    let (pairs, tail) = offsets.as_chunks::<2>();
                    debug_assert!(tail.is_empty());
                    profiles[start as usize] = all.profile(pairs);
                }
                let literal = all.literal.len() as u32;
                all.literal.extend_from_slice(&range.literal);
                let id_base = all.ids.len() as u32;
                all.ids.push_str(&range.ids);
                all.trips.extend(range.trips.iter().map(|t| StoredTrip {
                    id_end: id_base + t.id_end,
                    pattern: patterns[t.pattern as usize],
                    times: if t.times & LITERAL != 0 {
                        (literal + (t.times & !LITERAL)) | LITERAL
                    } else {
                        profiles[t.times as usize]
                    },
                    base: t.base,
                }));
                all.check()?;
            }
            Ok(Self::new(all, frequencies))
        }
        fn new(all: Tables, frequencies: Map<String, Vec<f64>>) -> Self {
            let mut store = Self {
                coverage: None,
                routes: all.routes.names,
                directions: all.directions.names,
                services: all.services.names,
                stops: all.stops.names,
                ids: all.ids,
                trips: all.trips,
                patterns: all.patterns,
                steps: all.steps,
                offsets: all.offsets,
                literal: all.literal,
                frequencies,
                blocks: None,
            };
            store.ids.shrink_to_fit();
            store.trips.shrink_to_fit();
            store.steps.shrink_to_fit();
            store.offsets.shrink_to_fit();
            store
        }

        fn covers(&self, wanted: Option<&[String]>) -> bool {
            self.coverage.as_ref().is_none_or(|ids| {
                wanted
                    .is_some_and(|services| services.iter().all(|id| ids.binary_search(id).is_ok()))
            })
        }
        fn id(&self, trip: usize) -> &str {
            let start = trip
                .checked_sub(1)
                .map_or(0, |previous| self.trips[previous].id_end as usize);
            &self.ids[start..self.trips[trip].id_end as usize]
        }

        /// A trip's first and last `connections` row as SQLite packs them,
        /// or None when it has only `headway_connections` rows.
        fn ends(&self, index: usize) -> Option<(i64, i64)> {
            // SQLite converts a stored real to an integer by truncation, then
            // shifts and combines it as a 64-bit integer.
            let integer = |value: f64| value as i64;
            let pack = |sequence: u64, value: f64| {
                ((integer(f64::from_bits(sequence)) as u64) << 32) as i64 | integer(value)
            };
            let trip = &self.trips[index];
            let pattern = &self.patterns[trip.pattern as usize];
            let steps = &self.steps[pattern.start as usize..pattern.end as usize];
            let first = steps.iter().position(|s| s.flags & HEADWAY == 0)?;
            let last = steps.iter().rposition(|s| s.flags & HEADWAY == 0)?;
            Some((
                pack(steps[first].sequence, self.time(trip, first)[0]),
                pack(steps[last].sequence, self.time(trip, last)[1]),
            ))
        }

        fn time(&self, trip: &StoredTrip, step: usize) -> [f64; 2] {
            if trip.times & LITERAL != 0 {
                self.literal[(trip.times & !LITERAL) as usize + step]
            } else {
                let [departure, arrival] = self.offsets[trip.times as usize + step];
                [
                    trip.base + f64::from(departure),
                    trip.base + f64::from(arrival),
                ]
            }
        }

        fn bytes(&self) -> usize {
            let strings = |values: &[String]| {
                values
                    .iter()
                    .map(|v| v.capacity() + size_of::<String>())
                    .sum::<usize>()
            };
            self.coverage.as_ref().map_or(0, |c| strings(c))
                + strings(&self.routes)
                + strings(&self.directions)
                + strings(&self.services)
                + strings(&self.stops)
                + self.ids.capacity()
                + self.trips.capacity() * size_of::<StoredTrip>()
                + self
                    .patterns
                    .iter()
                    .map(|p| size_of::<Pattern>() + 4 * p.services.len())
                    .sum::<usize>()
                + self.steps.capacity() * size_of::<Step>()
                + self.offsets.capacity() * size_of::<[i32; 2]>()
                + self.literal.capacity() * size_of::<[f64; 2]>()
                + self
                    .frequencies
                    .iter()
                    .map(|(k, v)| k.capacity() + 8 * v.capacity() + 48)
                    .sum::<usize>()
                + self.blocks.as_ref().map_or(0, |b| {
                    strings(&b.services) + b.trips.capacity() * size_of::<[u32; 3]>()
                })
        }
    }

    struct Retained {
        path: String,
        generation: String,
        permissions: bool,
        bytes: usize,
        store: Arc<Store>,
    }
    static STORES: Mutex<Vec<Retained>> = Mutex::new(vec![]);
    /// A collection's members each keep their own store; the least recently
    /// used beyond either bound is read from SQLite again when next needed.
    const RETAINED_STORES: usize = 8;
    const RETAINED_STORE_BYTES: usize = 512 * 1024 * 1024;

    pub(super) fn release() -> bool {
        STORES
            .lock()
            .is_ok_and(|mut stores| !std::mem::take(&mut *stores).is_empty())
    }

    pub(super) fn retained_bytes(path: &str) -> usize {
        STORES
            .lock()
            .map(|stores| {
                stores
                    .iter()
                    .filter(|r| r.path == path)
                    .map(|r| r.bytes)
                    .sum()
            })
            .unwrap_or(0)
    }

    /// The retained compaction of the file as it is now.
    fn current(path: &str, services: &[String]) -> Option<Arc<Store>> {
        let generation = generation(path)?;
        Some(
            STORES
                .lock()
                .ok()?
                .iter()
                .find(|r| {
                    r.path == path && r.generation == generation && r.store.covers(Some(services))
                })?
                .store
                .clone(),
        )
    }

    pub(super) fn block_trips(path: &str, services: &[String]) -> Option<StoredBlockTrips> {
        let store = current(path, services)?;
        let blocks = store.blocks.as_ref()?;
        let mut wanted = vec![false; blocks.services.len()];
        for service in services {
            if let Ok(index) = blocks.services.binary_search(service) {
                wanted[index] = true;
            }
        }
        let trips = blocks
            .trips
            .iter()
            .filter(|[_, service, _]| wanted[*service as usize])
            .filter_map(|&[trip, service, block]| {
                let (head, tail) = store.ends(trip as usize)?;
                Some(StoredBlockTrip {
                    trip: store.id(trip as usize).to_owned(),
                    service,
                    block,
                    head,
                    tail,
                })
            })
            .collect();
        Some(StoredBlockTrips {
            services: blocks.services.clone(),
            trips,
        })
    }

    /// The store file's identity, or None when commits could change rows
    /// without changing it (a WAL journal).
    pub(super) fn generation(path: &str) -> Option<String> {
        use std::io::Read;
        if std::path::Path::new(&format!("{path}-wal")).exists() {
            return None;
        }
        let metadata = std::fs::metadata(path).ok()?;
        let mut header = [0u8; 100];
        std::fs::File::open(path)
            .ok()?
            .read_exact(&mut header)
            .ok()?;
        if header[18] == 2 || header[19] == 2 {
            return None;
        }
        let modified = metadata
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some(format!(
            "{}:{modified}:{:?}:{:?}:{:?}",
            metadata.len(),
            &header[24..28],
            &header[40..44],
            &header[92..96]
        ))
    }

    /// Held while a store is built, so a concurrent read of the same file
    /// (a background warm-up and a query) waits for it instead of scanning
    /// SQLite twice.
    static BUILDING: Mutex<()> = Mutex::new(());

    fn retained(
        path: &str,
        generation: &str,
        permissions: bool,
        services: Option<&[String]>,
    ) -> Option<Arc<Store>> {
        let mut stores = STORES.lock().ok()?;
        let index = stores.iter().position(|r| {
            r.path == path
                && r.generation == generation
                && r.permissions == permissions
                && r.store.covers(services)
        })?;
        // Most recently used last.
        let retained = stores.remove(index);
        let store = retained.store.clone();
        stores.push(retained);
        Some(store)
    }

    /// The compacted store, from memory while its file is unchanged.
    pub(super) fn store(
        path: &str,
        permissions: bool,
        threads: usize,
        services: Option<&[String]>,
    ) -> Result<Arc<Store>> {
        let generation = generation(path);
        if let Some(generation) = &generation
            && let Some(store) = retained(path, generation, permissions, services)
        {
            return Ok(store);
        }
        let _building = generation.as_ref().map(|_| BUILDING.lock());
        if let Some(generation) = &generation
            && let Some(store) = retained(path, generation, permissions, services)
        {
            return Ok(store);
        }
        let store = Arc::new(build(path, permissions, threads, services)?);
        if let Some(generation) = generation
            && let Ok(mut stores) = STORES.lock()
        {
            // Keep other dates under the same LRU and memory limits. Drop
            // stale generations and slices subsumed by this read.
            stores.retain(|r| {
                r.path != path
                    || (r.generation == generation
                        && (r.permissions != permissions
                            || !store.covers(r.store.coverage.as_deref())))
            });
            stores.push(Retained {
                path: path.to_owned(),
                generation,
                permissions,
                bytes: store.bytes(),
                store: store.clone(),
            });
            while stores.len() > 1
                && (stores.len() > RETAINED_STORES
                    || stores.iter().map(|r| r.bytes).sum::<usize>() > RETAINED_STORE_BYTES)
            {
                stores.remove(0);
            }
        }
        Ok(store)
    }

    /// Restrict large compiled stores to whole active trips. Small stores,
    /// missing indexes and broad selections keep the sequential range scan.
    fn service_filter(db: &Connection, services: &[String]) -> Option<String> {
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM trips INDEXED BY trips_service",
                [],
                |r| r.get(0),
            )
            .ok()?;
        if count < 20_000 {
            return None;
        }
        let selected = serde_json::to_string(services).ok()?;
        let active: i64 = db
            .query_row(
                "SELECT count(*) FROM trips INDEXED BY trips_service
             WHERE service_id IN (SELECT value FROM json_each(?1))",
                [&selected],
                |r| r.get(0),
            )
            .ok()?;
        if active >= count / 2 {
            return None;
        }
        Some(selected)
    }

    fn selected_trips(db: &Connection, selected: &str) -> Option<Vec<String>> {
        let mut stmt = db
            .prepare(
                "SELECT trip_id FROM trips INDEXED BY trips_service
            WHERE service_id IN (SELECT value FROM json_each(?1))",
            )
            .ok()?;
        let mut trips = stmt
            .query_map([&selected], |r| r.get(0))
            .ok()?
            .collect::<rusqlite::Result<Vec<String>>>()
            .ok()?;
        // Connections use byte order. Sort the owned identifiers in place
        // instead of having SQLite build a temporary B-tree as well.
        trips.sort_unstable();
        Some(trips)
    }

    fn build(
        path: &str,
        has_permissions: bool,
        threads: usize,
        services: Option<&[String]>,
    ) -> Result<Store> {
        let db = crate::open_reader(path).map_err(source_error)?;
        let _ = db.execute_batch("PRAGMA mmap_size=268435456;");
        if crate::departures::is_compact(&db).map_err(source_error)?
            && let Some(store) = build_compact(&db, path, has_permissions, services)?
        {
            return Ok(store);
        }
        // The block dictionary and trip selection read independent tables.
        // Overlap both with permission resolution and the connection scan.
        let selected = services.and_then(|ids| service_filter(&db, ids));
        let pending = selected.as_ref().and_then(|filter| {
            let filter = filter.clone();
            let store = path.to_owned();
            std::thread::Builder::new()
                .name("vigo-trip-blocks".into())
                .spawn(move || read_blocks(&store, Some(&filter)))
                .ok()
        });
        let mut permissions: Map<String, Map<u64, (bool, bool)>> = Map::default();
        if has_permissions {
            let mut statement = db
                .prepare(
                    "SELECT trip_id,stop_sequence,can_board,can_alight FROM connection_permissions",
                )
                .map_err(source_error)?;
            let mut rows = statement.query([]).map_err(source_error)?;
            while let Some(row) = rows.next().map_err(source_error)? {
                let flag = |i| row.get::<_, f64>(i).map(|v| v == 1.0);
                permissions
                    .entry(row.get::<_, String>(0).map_err(source_error)?)
                    .or_default()
                    .entry(key(row.get::<_, f64>(1).map_err(source_error)?))
                    // A duplicate join row cannot occur: (trip, sequence) is the key.
                    .or_insert((
                        flag(2).map_err(source_error)?,
                        flag(3).map_err(source_error)?,
                    ));
            }
        }
        // Several ranges per thread: efficiency cores and contended
        // threads then take fewer of them instead of finishing last.
        let frequencies = frequency_departures(&db)?;
        if let Some(trips) = selected
            .as_deref()
            .and_then(|filter| selected_trips(&db, filter))
        {
            let transaction = db.unchecked_transaction().map_err(source_error)?;
            let tree = pages::Tree::open(&transaction, path, Some(&trips));
            let chunks: Vec<_> = trips
                .chunks(trips.len().div_ceil(threads * 4).max(1))
                .collect();
            let tables = on_workers(&chunks, threads, |ids| {
                if let Some(rows) = tree
                    .as_ref()
                    .and_then(|index| index.read(path, &permissions, pages::Trips(ids)))
                {
                    return Ok(rows);
                }
                let ids = serde_json::to_string(ids).map_err(source_error)?;
                read_range(path, &permissions, (None, None), Some(&ids))
            })?;
            let mut store = Store::assemble(tables, frequencies)?;
            let blocks = pending.and_then(|h| h.join().ok().flatten());
            store.blocks = blocks.map(|rows| rows.resolve(&store));
            store.coverage = services.map(|ids| {
                let mut ids = ids.to_vec();
                ids.sort_unstable();
                ids.dedup();
                ids
            });
            return Ok(store);
        }
        let transaction = db.unchecked_transaction().map_err(source_error)?;
        let bounds = trip_bounds(&transaction, threads * 4)?;
        let tree = pages::Tree::open(&transaction, path, None);
        let ranges: Vec<(Option<&str>, Option<&str>)> = (0..=bounds.len())
            .map(|i| {
                (
                    i.checked_sub(1).map(|j| bounds[j].as_str()),
                    bounds.get(i).map(String::as_str),
                )
            })
            .collect();
        let permissions = &permissions;
        // Block rows join two other tables; read them beside the ranges.
        let (tables, blocks) = std::thread::scope(|scope| {
            let blocks = scope.spawn(|| read_blocks(path, None));
            let tables = on_workers(&ranges, threads, |&range| {
                let wanted = pages::Between::new(range.0, range.1);
                match tree
                    .as_ref()
                    .and_then(|tree| tree.read(path, permissions, wanted))
                {
                    Some(rows) => Ok(rows),
                    None => read_range(path, permissions, range, None),
                }
            });
            (tables, blocks.join().ok().flatten())
        });
        let mut store = Store::assemble(tables?, frequencies)?;
        store.blocks = blocks.map(|rows| rows.resolve(&store));
        Ok(store)
    }

    /// The same store from compact departures. Their few rows leave nothing
    /// to split between threads.
    fn build_compact(
        db: &Connection,
        path: &str,
        has_permissions: bool,
        services: Option<&[String]>,
    ) -> Result<Option<Store>> {
        let transaction = db.unchecked_transaction().map_err(source_error)?;
        let pages = pages::Whole::open(&transaction, path);
        let tables = compact::read(&transaction, pages.as_ref(), has_permissions, services)?;
        let Some(tables) = tables else {
            return Ok(None);
        };
        let mut store = Store::new(tables, frequency_departures(&transaction)?);
        store.blocks = match pages.and_then(|pages| page_blocks(&pages, &store)) {
            Some(blocks) => Some(blocks),
            None => {
                let filter = services.map(serde_json::to_string).transpose();
                read_blocks(path, filter.map_err(source_error)?.as_deref())
                    .map(|rows| rows.resolve(&store))
            }
        };
        store.coverage = services.map(|ids| {
            let mut ids = ids.to_vec();
            ids.sort_unstable();
            ids.dedup();
            ids
        });
        Ok(Some(store))
    }

    /// Runs `job` for every item on up to `workers` threads, each taking
    /// the next item when it finishes one; results keep the items' order.
    fn on_workers<I: Sync, T: Send>(
        items: &[I],
        workers: usize,
        job: impl Fn(&I) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
        let work = || -> Result<Vec<(usize, T)>> {
            let mut done = vec![];
            while !failed.load(Ordering::Relaxed) {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(index) else {
                    break;
                };
                match job(item) {
                    Ok(value) => done.push((index, value)),
                    Err(error) => {
                        failed.store(true, Ordering::Relaxed);
                        return Err(error);
                    }
                }
            }
            Ok(done)
        };
        let parts = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers.clamp(1, items.len().max(1)))
                .map(|_| scope.spawn(work))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(source_error("reader thread panicked")))
                })
                .collect::<Vec<_>>()
        });
        let mut results = Vec::with_capacity(items.len());
        for part in parts {
            results.extend(part?);
        }
        results.sort_unstable_by_key(|&(index, _)| index);
        Ok(results.into_iter().map(|(_, value)| value).collect())
    }

    fn in_parallel<T: Send>(
        jobs: impl Iterator<Item = impl FnOnce() -> Result<T> + Send>,
    ) -> Result<Vec<T>> {
        std::thread::scope(|scope| {
            let handles: Vec<_> = jobs.map(|job| scope.spawn(job)).collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(source_error("reader thread panicked")))
                })
                .collect()
        })
    }

    fn trip_bounds(db: &Connection, parts: usize) -> Result<Vec<String>> {
        let has_trips: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='trips')",
                [],
                |r| r.get(0),
            )
            .map_err(source_error)?;
        if parts < 2 || !has_trips {
            return Ok(vec![]);
        }
        // Bounds only partition the key space, so any sample of trip
        // identifiers is exact; a rowid stride keeps the sample small.
        let Ok(mut sample) = db
            .prepare(
                "SELECT trip_id FROM trips WHERE rowid % \
                 MAX(1, (SELECT MAX(rowid) FROM trips) / ?1) = 0",
            )
            .and_then(|mut s| {
                s.query_map([parts as i64 * 16], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()
            })
        else {
            return Ok(vec![]);
        };
        sample.sort_unstable();
        sample.dedup();
        if sample.len() < parts * 4 {
            return Ok(vec![]);
        }
        Ok((1..parts)
            .map(|i| sample[i * sample.len() / parts].clone())
            .collect())
    }

    fn columns(db: &Connection) -> Result<String> {
        let headway: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='headway_connections')",
                [],
                |r| r.get(0),
            )
            .map_err(source_error)?;
        let headway = headway
            && db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM headway_connections)",
                    [],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(source_error)?;
        let source = if headway {
            "(SELECT *,0 AS headway FROM connections UNION ALL SELECT *,1 AS headway FROM headway_connections)"
        } else {
            "(SELECT *,0 AS headway FROM connections)"
        };
        Ok(format!(
            "SELECT departure,arrival,trip_id,route_id,service_id,direction_id,from_stop_id,to_stop_id,stop_sequence,headway FROM {source}"
        ))
    }

    /// Every row of a trip-id range.
    fn read_range(
        path: &str,
        permissions: &Map<String, Map<u64, (bool, bool)>>,
        (low, high): (Option<&str>, Option<&str>),
        trips: Option<&str>,
    ) -> Result<Tables> {
        let db = crate::open_reader(path).map_err(source_error)?;
        // Bound the file mapping independently of the SQLite page cache.
        // The OS can reclaim these shared, file-backed pages.
        db.execute_batch("PRAGMA mmap_size=268435456; PRAGMA cache_size=-8192;")
            .map_err(source_error)?;
        let mut sql = columns(&db)?;
        let mut parameters = vec![];
        if let Some(ids) = trips {
            sql.push_str(" WHERE trip_id IN (SELECT value FROM json_each(?1))");
            parameters.push(ids);
        }
        for (bound, comparison) in [(low, ">="), (high, "<")] {
            if let Some(bound) = bound {
                sql.push_str(if parameters.is_empty() {
                    " WHERE "
                } else {
                    " AND "
                });
                sql.push_str(&format!("trip_id{comparison}?{}", parameters.len() + 1));
                parameters.push(bound);
            }
        }
        sql.push_str(" ORDER BY trip_id,stop_sequence");
        let mut statement = db.prepare(&sql).map_err(source_error)?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(parameters))
            .map_err(source_error)?;
        let mut builder = Builder::new(permissions);
        while let Some(row) = rows.next().map_err(source_error)? {
            builder.row(row)?;
        }
        builder.finish_trip()?;
        Ok(builder.tables)
    }

    /// What one read resolves against the store's identifiers.
    struct Context<'a> {
        store: &'a Store,
        instances: Vec<&'a [Instance]>,
        maximum: f64,
    }

    pub(super) fn workers() -> usize {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8)
    }

    pub(super) fn read(input: ServiceTimetableInput, city: bool) -> Result<ServiceTimetableResult> {
        let threads = workers();
        let mut instances: Map<String, Vec<Instance>> = Map::default();
        let mut add = |service: &str, offset: i32, date: &str| {
            let list = instances.entry(service.to_owned()).or_default();
            // The SQL reader's (service, offset) key keeps the first date.
            if !list.iter().any(|i| i.offset == offset) {
                list.push(Instance {
                    offset,
                    date: date.to_owned(),
                });
            }
        };
        match &input.service_instances {
            Some(list) => list
                .iter()
                .for_each(|i| add(&i.service_id, i.offset_seconds, &i.service_date)),
            None => input.service_ids.iter().for_each(|id| add(id, 0, "")),
        }
        instances
            .values_mut()
            .for_each(|list| list.sort_by_key(|i| i.offset));
        let services = city.then(|| instances.keys().cloned().collect::<Vec<_>>());
        let store = store(
            &input.store_path,
            input.has_connection_permissions,
            threads,
            services.as_deref(),
        )?;
        let context = Context {
            store: &store,
            instances: store
                .services
                .iter()
                .map(|name| instances.get(name).map_or(&[][..], Vec::as_slice))
                .collect(),
            maximum: f64::from(input.maximum_departure_seconds.unwrap_or(u32::MAX)),
        };
        // The caller's stop numbers; others take pending numbers in store order.
        let dictionary: Map<&str, u32> = input
            .stop_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i as u32))
            .collect();
        let mut pending = vec![];
        let stops: Vec<u32> = store
            .stops
            .iter()
            .map(|id| match dictionary.get(id.as_str()) {
                Some(&index) => index,
                None => {
                    pending.push(id.clone());
                    UNKNOWN | (pending.len() as u32 - 1)
                }
            })
            .collect();
        drop(dictionary);
        let active: Vec<bool> = store
            .patterns
            .iter()
            .map(|p| {
                p.services
                    .iter()
                    .any(|&s| !context.instances[s as usize].is_empty())
            })
            .collect();
        let rows = |trip: &StoredTrip| -> u64 {
            let pattern = &store.patterns[trip.pattern as usize];
            if active[trip.pattern as usize] {
                u64::from(pattern.end - pattern.start)
            } else {
                0
            }
        };
        // Consecutive trips split between threads at similar row counts.
        let total: u64 = store.trips.iter().map(rows).sum();
        let mut groups = vec![];
        let (mut filled, mut start) = (0u64, 0usize);
        for (i, trip) in store.trips.iter().enumerate() {
            if filled * threads as u64 > total * (groups.len() as u64 + 1)
                && groups.len() + 1 < threads
            {
                groups.push(start..i);
                start = i;
            }
            filled += rows(trip);
        }
        groups.push(start..store.trips.len());
        let (context, stops, active, rows) = (&context, &stops, &active, &rows);
        let chunks = in_parallel(groups.into_iter().map(|range| {
            move || {
                let store = context.store;
                let mut chunk = Chunk::default();
                let mut trip_rows = vec![];
                // Most trips run once. Others make the columns grow.
                let count = range.clone().map(|i| rows(&store.trips[i])).sum::<u64>() as usize;
                for column in [
                    &mut chunk.departure,
                    &mut chunk.arrival,
                    &mut chunk.from,
                    &mut chunk.to,
                    &mut chunk.sequence,
                ] {
                    column.reserve_exact(count);
                }
                for column in [&mut chunk.breaks, &mut chunk.board, &mut chunk.alight] {
                    column.reserve_exact(count);
                }
                for index in range {
                    let trip = &store.trips[index];
                    if !active[trip.pattern as usize] {
                        continue;
                    }
                    let pattern = &store.patterns[trip.pattern as usize];
                    trip_rows.clear();
                    let steps = &store.steps[pattern.start as usize..pattern.end as usize];
                    for (k, step) in steps.iter().enumerate() {
                        // Rows of services without an active instance never join.
                        if context.instances[step.service as usize].is_empty() {
                            continue;
                        }
                        let [departure, arrival] = store.time(trip, k);
                        trip_rows.push(Row {
                            departure,
                            arrival,
                            route: step.route,
                            service: step.service,
                            direction: step.direction,
                            from: stops[step.from as usize],
                            to: stops[step.to as usize],
                            sequence: f64::from_bits(step.sequence),
                            board: step.flags & BOARD != 0,
                            alight: step.flags & ALIGHT != 0,
                            headway: step.flags & HEADWAY != 0,
                        });
                    }
                    emit(context, &mut chunk, store.id(index), &trip_rows);
                }
                Ok(chunk)
            }
        }))?;
        merge(chunks, input.stop_ids, pending, input.segment_count)
    }

    /// One trip's rows for each active instance, in (offset, sequence) order,
    /// through the same continuity rules as the SQL reader.
    fn emit(context: &Context, chunk: &mut Chunk, trip_id: &str, rows: &[Row]) {
        let Some(first) = rows.first() else {
            return;
        };
        let store = context.store;
        let instances = |row: &Row| context.instances[row.service as usize];
        let single = rows.iter().all(|r| r.service == first.service);
        // Most trips use one service. Walk its instances directly, without
        // building a list of offsets or searching it for each segment.
        let mut mixed = Vec::new();
        if !single {
            mixed.extend(
                rows.iter()
                    .flat_map(|r| instances(r).iter().map(|i| i.offset)),
            );
            mixed.sort_unstable();
            mixed.dedup();
        }
        // A frequency template becomes one trip per departure of its windows,
        // shifted from its own first departure; without a window it runs none.
        let starts: &[f64] = if first.headway {
            store
                .frequencies
                .get(trip_id)
                .map_or(&[][..], Vec::as_slice)
        } else {
            std::slice::from_ref(&first.departure)
        };
        // The previous emitted row's state, for continuity.
        let mut previous: Option<(u32, u32, u32, f64, f64)> = None;
        let direct = if single { instances(first) } else { &[] };
        let offsets = direct
            .iter()
            .map(|i| (i.offset, Some(i)))
            .chain(mixed.into_iter().map(|offset| (offset, None)));
        for (offset, instance) in offsets {
            for &start in starts {
                // Each frequency departure is its own vehicle.
                let mut fresh = first.headway || previous.is_none();
                let shift = f64::from(offset) + (start - first.departure);
                let mut last_service = None;
                for row in rows {
                    let Some(instance) =
                        instance.or_else(|| instances(row).iter().find(|i| i.offset == offset))
                    else {
                        continue;
                    };
                    let departure = row.departure + shift;
                    if !(departure >= 0.0 && departure <= context.maximum) {
                        continue;
                    }
                    let arrival = row.arrival + shift;
                    let new_trip = std::mem::take(&mut fresh)
                        || (last_service != Some(row.service)
                            && chunk
                                .trip_service_dates
                                .last()
                                .is_none_or(|day| *day != instance.date));
                    last_service = Some(row.service);
                    let unsafe_gap = !new_trip
                        && previous.is_some_and(|(to, route, service, sequence, arrival)| {
                            to != row.from
                                && !(row.sequence - sequence > 1.0
                                    && route == row.route
                                    && service == row.service
                                    && departure >= arrival)
                        });
                    if new_trip {
                        chunk.trip_start.push(chunk.departure.len() as u32);
                        chunk.trip_offsets.push(offset);
                        chunk.trip_ids.push(trip_id.to_owned());
                        chunk.trip_service_dates.push(instance.date.clone());
                        chunk
                            .route_ids
                            .push(store.routes[row.route as usize].clone());
                        chunk
                            .service_ids
                            .push(store.services[row.service as usize].clone());
                        chunk
                            .direction_ids
                            .push(store.directions[row.direction as usize].clone());
                    }
                    // Already bounded by the departure horizon.
                    chunk.departure.push(departure as u32);
                    chunk.arrival.push(seconds(arrival));
                    chunk.from.push(row.from);
                    chunk.to.push(row.to);
                    chunk.sequence.push(seconds(row.sequence));
                    chunk.breaks.push(u8::from(unsafe_gap));
                    chunk.board.push(u8::from(row.board));
                    chunk.alight.push(u8::from(row.alight));
                    previous = Some((row.to, row.route, row.service, row.sequence, arrival));
                }
            }
        }
    }

    /// Merge directly in the SQL join's (offset, trip, sequence) order.
    /// Worker ranges are already in trip order, including the departures of
    /// each frequency template. Sort just their trip references, stably.
    fn merge(
        mut chunks: Vec<Chunk>,
        mut stop_ids: Vec<String>,
        pending: Vec<String>,
        segment_count: Option<u32>,
    ) -> Result<ServiceTimetableResult> {
        let total: usize = chunks.iter().map(|c| c.departure.len()).sum();
        if segment_count.is_some_and(|count| count as usize != total) || total >= u32::MAX as usize
        {
            return Err(source_error("service slice changed while reading"));
        }
        let trips = chunks.iter().map(|c| c.trip_ids.len()).sum::<usize>();
        let mut order = Vec::with_capacity(trips);
        for (worker, chunk) in chunks.iter_mut().enumerate() {
            chunk.trip_start.push(chunk.departure.len() as u32);
            order.extend(
                chunk
                    .trip_offsets
                    .iter()
                    .enumerate()
                    .map(|(trip, &offset)| (offset, worker, trip)),
            );
        }
        order.sort_by_key(|entry| entry.0);

        let mut out = Chunk::default();
        macro_rules! reserve {
            ($count:expr, $($field:ident),*) => {$(out.$field.reserve_exact($count);)*};
        }
        reserve!(
            total, departure, arrival, from, to, sequence, breaks, board, alight
        );
        reserve!(
            trips,
            trip_ids,
            route_ids,
            service_ids,
            direction_ids,
            trip_service_dates
        );
        out.trip_start.reserve_exact(trips + 1);
        let mut segment_trip = Vec::with_capacity(total);
        let mut segment_run = Vec::with_capacity(total);
        let mut run_count = 0u32;
        for (_, worker, trip) in order {
            let chunk = &mut chunks[worker];
            let range = chunk.trip_start[trip] as usize..chunk.trip_start[trip + 1] as usize;
            out.trip_start.push(out.departure.len() as u32);
            segment_trip.extend(std::iter::repeat_n(out.trip_ids.len() as u32, range.len()));
            for (i, &broken) in chunk.breaks[range.clone()].iter().enumerate() {
                run_count += u32::from(i == 0 || broken != 0);
                segment_run.push(run_count - 1);
            }
            macro_rules! copy_segments {
                ($($field:ident),*) => {$(out.$field.extend_from_slice(&chunk.$field[range.clone()]);)*};
            }
            copy_segments!(
                departure, arrival, from, to, sequence, breaks, board, alight
            );
            macro_rules! move_names {
                ($($field:ident),*) => {$(out.$field.push(std::mem::take(&mut chunk.$field[trip]));)*};
            }
            move_names!(
                trip_ids,
                route_ids,
                service_ids,
                direction_ids,
                trip_service_dates
            );
        }
        out.trip_start.push(total as u32);
        // Pending ids are unique across all workers. Only number stops that
        // survived filtering, in first-encounter order after the fixed prefix.
        if !pending.is_empty() {
            let mut resolved = vec![u32::MAX; pending.len()];
            for (from, to) in out.from.iter_mut().zip(&mut out.to) {
                for stop in [from, to] {
                    if *stop & UNKNOWN != 0 {
                        let index = (*stop & !UNKNOWN) as usize;
                        if resolved[index] == u32::MAX {
                            resolved[index] = stop_ids.len() as u32;
                            stop_ids.push(pending[index].clone());
                        }
                        *stop = resolved[index];
                    }
                }
            }
        }
        Ok(ServiceTimetableResult {
            stop_count: stop_ids.len() as u32,
            stop_ids,
            run_count,
            departure_seconds: out.departure.into(),
            arrival_seconds: out.arrival.into(),
            from_stop: out.from.into(),
            to_stop: out.to.into(),
            sequence: out.sequence.into(),
            segment_trip: segment_trip.into(),
            segment_run: segment_run.into(),
            continuity_break: out.breaks.into(),
            can_board: out.board.into(),
            can_alight: out.alight.into(),
            trip_start: out.trip_start.into(),
            trip_ids: out.trip_ids,
            route_ids: out.route_ids,
            service_ids: out.service_ids,
            direction_ids: out.direction_ids,
            trip_service_dates: out.trip_service_dates,
        })
    }
}

/// The SQL join the scan reproduces; kept as the reference for tests.
#[cfg(test)]
fn read_service_timetable_sql(input: ServiceTimetableInput) -> Result<ServiceTimetableResult> {
    let db = crate::open_reader(&input.store_path).map_err(source_error)?;
    db.execute_batch("PRAGMA mmap_size=0; PRAGMA cache_size=-8192; PRAGMA temp_store=MEMORY; CREATE TEMP TABLE active_kernel_services(service_id TEXT,offset_seconds INTEGER,service_date TEXT,PRIMARY KEY(service_id,offset_seconds)) WITHOUT ROWID;").map_err(source_error)?;
    {
        let mut insert = db
            .prepare("INSERT OR IGNORE INTO active_kernel_services VALUES(?,?,?)")
            .map_err(source_error)?;
        if let Some(instances) = &input.service_instances {
            for instance in instances {
                insert
                    .execute(rusqlite::params![
                        instance.service_id,
                        instance.offset_seconds,
                        instance.service_date
                    ])
                    .map_err(source_error)?;
            }
        } else {
            for id in &input.service_ids {
                insert
                    .execute(rusqlite::params![id, 0, ""])
                    .map_err(source_error)?;
            }
        }
    }
    let permission = if input.has_connection_permissions {
        (
            "LEFT JOIN connection_permissions p ON p.trip_id=c.trip_id AND p.stop_sequence=c.stop_sequence",
            "COALESCE(p.can_board,1), COALESCE(p.can_alight,1)",
        )
    } else {
        ("", "1,1")
    };
    let sql = format!(
        "SELECT c.departure+a.offset_seconds,c.arrival+a.offset_seconds,c.trip_id,c.route_id,c.service_id,c.direction_id,c.from_stop_id,c.to_stop_id,c.stop_sequence,{},a.service_date FROM connections c JOIN active_kernel_services a ON a.service_id=c.service_id {} WHERE c.departure+a.offset_seconds>=0 AND c.departure+a.offset_seconds<=?1 ORDER BY a.offset_seconds,c.trip_id,c.stop_sequence",
        permission.1, permission.0
    );
    let mut statement = db.prepare(&sql).map_err(source_error)?;
    let mut rows = statement
        .query([input.maximum_departure_seconds.unwrap_or(u32::MAX)])
        .map_err(source_error)?;
    let expected = input.segment_count.map(|count| count as usize);
    let capacity = expected.unwrap_or(8192);
    let mut stop_ids = input.stop_ids;
    let mut stops: HashMap<String, u32> = stop_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.clone(), i as u32))
        .collect();
    let mut departure = Vec::with_capacity(capacity);
    let mut arrival = Vec::with_capacity(capacity);
    let mut from = Vec::with_capacity(capacity);
    let mut to = Vec::with_capacity(capacity);
    let mut sequence = Vec::with_capacity(capacity);
    let mut trip = Vec::with_capacity(capacity);
    let mut run = Vec::with_capacity(capacity);
    let mut breaks = Vec::with_capacity(capacity);
    let mut board = Vec::with_capacity(capacity);
    let mut alight = Vec::with_capacity(capacity);
    let mut trip_start = Vec::new();
    let mut trip_ids = Vec::<String>::new();
    let mut route_ids = Vec::<String>::new();
    let mut service_ids = Vec::<String>::new();
    let mut direction_ids = Vec::new();
    let mut trip_service_dates = Vec::<String>::new();
    let mut run_count = 0;
    let mut previous_to = String::new();
    let mut previous_route = String::new();
    let mut previous_service = String::new();
    let mut previous_sequence = 0.0;
    let mut previous_arrival = 0.0;
    while let Some(row) = rows.next().map_err(source_error)? {
        if expected.is_some_and(|count| departure.len() >= count)
            || departure.len() >= u32::MAX as usize
        {
            return Err(source_error("service slice changed while reading"));
        }
        let text = |i| -> Result<&str> {
            row.get_ref(i)
                .map_err(source_error)?
                .as_str()
                .map_err(source_error)
        };
        let number = |i| -> Result<f64> { row.get::<_, f64>(i).map_err(source_error) };
        let departure_value = number(0)?;
        let arrival_value = number(1)?;
        let trip_id = text(2)?;
        let route_id = text(3)?;
        let service_id = text(4)?;
        let from_id = text(6)?;
        let to_id = text(7)?;
        let sequence_value = number(8)?;
        let service_date = text(11)?;
        let new_trip = trip_ids.last().is_none_or(|id| id != trip_id)
            || trip_service_dates
                .last()
                .is_none_or(|day| day != service_date);
        let unsafe_gap = !new_trip
            && previous_to != from_id
            && !(sequence_value - previous_sequence > 1.0
                && previous_route == route_id
                && previous_service == service_id
                && departure_value >= previous_arrival);
        if new_trip {
            trip_start.push(departure.len() as u32);
            trip_ids.push(trip_id.to_owned());
            trip_service_dates.push(service_date.to_owned());
            route_ids.push(route_id.to_owned());
            service_ids.push(service_id.to_owned());
            direction_ids.push(
                row.get::<_, Option<String>>(5)
                    .map_err(source_error)?
                    .unwrap_or_default(),
            );
        }
        if new_trip || unsafe_gap {
            run_count += 1;
        }
        departure.push(seconds(departure_value));
        arrival.push(seconds(arrival_value));
        from.push(stop_index(&mut stop_ids, &mut stops, from_id));
        to.push(stop_index(&mut stop_ids, &mut stops, to_id));
        sequence.push(seconds(sequence_value));
        trip.push(trip_ids.len() as u32 - 1);
        run.push(run_count - 1);
        breaks.push(u8::from(unsafe_gap));
        board.push(u8::from(number(9)? == 1.0));
        alight.push(u8::from(number(10)? == 1.0));
        previous_to.clear();
        previous_to.push_str(to_id);
        previous_route.clear();
        previous_route.push_str(route_id);
        previous_service.clear();
        previous_service.push_str(service_id);
        previous_sequence = sequence_value;
        previous_arrival = arrival_value;
    }
    if expected.is_some_and(|count| departure.len() != count) {
        return Err(source_error("service slice changed while reading"));
    }
    trip_start.push(departure.len() as u32);
    let result = ServiceTimetableResult {
        stop_count: stop_ids.len() as u32,
        stop_ids,
        run_count,
        departure_seconds: departure.into(),
        arrival_seconds: arrival.into(),
        from_stop: from.into(),
        to_stop: to.into(),
        sequence: sequence.into(),
        segment_trip: trip.into(),
        segment_run: run.into(),
        continuity_break: breaks.into(),
        can_board: board.into(),
        can_alight: alight.into(),
        trip_start: trip_start.into(),
        trip_ids,
        route_ids,
        service_ids,
        direction_ids,
        trip_service_dates,
    };
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OpenFlags;

    #[test]
    fn seconds_preserves_unsigned_wrapping_and_truncation() {
        for value in [
            -4294967297.75_f64,
            -1.5,
            -0.5,
            0.,
            7.75,
            4294967295.5,
            4294967296.,
            4294967297.25,
            f64::INFINITY,
            f64::NAN,
        ] {
            assert_eq!(seconds(value), value.trunc().rem_euclid(4294967296.) as u32);
        }
    }

    #[test]
    fn city_slices_match_sql_and_never_mask_another_calendar() {
        let path =
            std::env::temp_dir().join(format!("vigo-active-trips-{}.sqlite", std::process::id()));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE trips(trip_id TEXT PRIMARY KEY,service_id TEXT);
             CREATE INDEX trips_service ON trips(service_id);
             CREATE TABLE connections(departure INTEGER,arrival INTEGER,
                trip_id TEXT,route_id TEXT,service_id TEXT,direction_id TEXT,
                from_stop_id TEXT,to_stop_id TEXT,stop_sequence INTEGER,
                PRIMARY KEY(trip_id,stop_sequence)) WITHOUT ROWID;
             CREATE TABLE trip_operations(trip_id TEXT PRIMARY KEY,block_id TEXT);
             CREATE TABLE connection_permissions(trip_id TEXT,stop_sequence INTEGER,
                can_board INTEGER,can_alight INTEGER,PRIMARY KEY(trip_id,stop_sequence));
             WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<20000)
                INSERT INTO trips SELECT 'trip-'||n, CASE WHEN n<101 THEN 'first' WHEN n<201 THEN 'second' ELSE 'other' END FROM ids;
             INSERT INTO connections SELECT 87000,87100,trip_id,'R',service_id,'0','A','B',1 FROM trips WHERE service_id!='other';
             INSERT INTO trip_operations SELECT trip_id,'block' FROM trips WHERE service_id!='other';
             INSERT INTO connection_permissions VALUES('trip-15',1,0,1);"
        ).unwrap();
        let file = path.to_str().unwrap();
        let services = ["first", "second", "first", "absent"];
        for (round, id) in services.iter().chain(&services).enumerate() {
            let id = *id;
            if round == services.len() {
                assert!(crate::departures::compact(&db).unwrap());
            }
            let input = || ServiceTimetableInput {
                store_path: file.into(),
                stop_ids: vec!["A".into(), "B".into()],
                service_ids: vec![],
                has_connection_permissions: true,
                segment_count: None,
                service_instances: Some(vec![ServiceInstance {
                    service_id: id.into(),
                    offset_seconds: -86400,
                    service_date: "2026-12-17".into(),
                }]),
                maximum_departure_seconds: None,
            };
            assert!(
                read_city_service_timetable(input()).unwrap()
                    == read_service_timetable_sql(input()).unwrap()
            );
            let blocks = stored_block_trips(file, &[id.into()]).unwrap();
            assert_eq!(blocks.trips.len(), if id == "absent" { 0 } else { 100 });
            assert!(stored_block_trips(file, &["other".into()]).is_none());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn compact_departures_read_as_the_original_tables() {
        // Patterns run on several calendars, or each on its own.
        for (case, service) in ["n%3", "n%5%3"].into_iter().enumerate() {
            compact_departures_of_calendars_read_as_the_original_tables(case, service);
        }
    }

    fn compact_departures_of_calendars_read_as_the_original_tables(case: usize, service: &str) {
        let path =
            std::env::temp_dir().join(format!("vigo-compact-{}-{case}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Connection::open(&path).unwrap();
        let columns =
            "(departure INTEGER,arrival INTEGER,trip_id TEXT,route_id TEXT,service_id TEXT,
            direction_id TEXT,from_stop_id TEXT,to_stop_id TEXT,stop_sequence INTEGER,
            PRIMARY KEY(trip_id,stop_sequence)) WITHOUT ROWID";
        db.execute_batch(&format!(
            "CREATE TABLE connections{columns}; CREATE TABLE headway_connections{columns};
             CREATE TABLE connection_permissions(trip_id TEXT,stop_sequence INTEGER,can_board INTEGER,
               can_alight INTEGER,PRIMARY KEY(trip_id,stop_sequence)) WITHOUT ROWID;
             CREATE TABLE frequencies(trip_id TEXT,start_time INTEGER,end_time INTEGER,headway_secs INTEGER,exact_times INTEGER);
             CREATE TABLE trips(trip_id TEXT PRIMARY KEY,service_id TEXT);
             CREATE TABLE trip_operations(trip_id TEXT PRIMARY KEY, block_id TEXT,
               bikes_allowed INTEGER NOT NULL CHECK(bikes_allowed IN (0,1,2))) WITHOUT ROWID;
             WITH RECURSIVE t(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM t WHERE n<499), c(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM c WHERE i<5)
               INSERT INTO connections SELECT 20000+n*150+i*(300+n%7*20),20250+n*150+i*(300+n%7*20),printf('t%03d',n),'r'||(n%5),
                 'day'||({service}),CASE n%5 WHEN 1 THEN NULL ELSE n%2 END,'s'||(i+n%4),'s'||(i+n%4+1+(n%11=0)),i*2+n%2 FROM t,c;
             INSERT INTO headway_connections SELECT departure,arrival,trip_id||'h',route_id,service_id,direction_id,
                 from_stop_id,to_stop_id,stop_sequence FROM connections WHERE trip_id LIKE 't%7' OR trip_id='t000';
             INSERT INTO frequencies SELECT DISTINCT trip_id,30000,33600,900,0 FROM headway_connections;
             INSERT INTO connection_permissions SELECT trip_id,stop_sequence,0,1 FROM connections WHERE stop_sequence=4 AND trip_id>'t3';
             INSERT INTO connection_permissions SELECT trip_id,stop_sequence,1,0 FROM headway_connections WHERE stop_sequence=3;
             INSERT INTO trips SELECT DISTINCT trip_id,service_id FROM connections UNION SELECT DISTINCT trip_id,service_id FROM headway_connections;
             INSERT INTO trip_operations SELECT trip_id,CASE WHEN trip_id LIKE '%3' THEN NULL ELSE 'b'||(9-substr(trip_id,3,1)) END,1 FROM trips;"
        ))
        .unwrap();
        let days: [&[(&str, i32)]; 4] = [
            &[("day0", 0), ("day1", 0), ("day2", 0)],
            &[("day0", 0), ("day2", -86_400), ("day0", 86_400)],
            &[("day1", 0)],
            &[("day2", 0), ("absent", 0)],
        ];
        type Trips = Option<Vec<(String, u32, u32, i64, i64)>>;
        let read = |city: bool| -> Vec<(ServiceTimetableResult, Trips)> {
            let mut results = vec![];
            for day in days {
                for (permissions, horizon) in
                    [(true, None), (false, Some(60_000)), (true, Some(108_000))]
                {
                    let input = ServiceTimetableInput {
                        store_path: path.to_str().unwrap().to_owned(),
                        stop_ids: vec!["fixed".into(), "s2".into()],
                        service_ids: vec![],
                        has_connection_permissions: permissions,
                        segment_count: None,
                        service_instances: Some(
                            day.iter()
                                .map(|&(service, offset_seconds)| ServiceInstance {
                                    service_id: service.into(),
                                    offset_seconds,
                                    service_date: format!("day{offset_seconds}"),
                                })
                                .collect(),
                        ),
                        maximum_departure_seconds: horizon,
                    };
                    let result = if city {
                        read_city_service_timetable(input)
                    } else {
                        read_service_timetable(input)
                    };
                    let services: Vec<String> = day.iter().map(|d| d.0.to_owned()).collect();
                    let blocks = stored_block_trips(path.to_str().unwrap(), &services).map(|b| {
                        b.trips
                            .into_iter()
                            .map(|t| (t.trip, t.service, t.block, t.head, t.tail))
                            .collect()
                    });
                    results.push((result.unwrap(), blocks));
                }
            }
            results
        };
        let original = [read(false), read(true)];
        assert!(original[0][0].0.departure_seconds.len() > 3_000);
        assert!(crate::departures::compact(&db).unwrap());
        for (city, original) in [false, true].into_iter().zip(&original) {
            for (i, (compact, original)) in read(city).iter().zip(original).enumerate() {
                assert!(compact.0 == original.0, "city={city}, read {i}");
                // Without a slice's coverage the names' numbers are the store's.
                let (Some(compact), Some(original)) = (&compact.1, &original.1) else {
                    assert!(compact.1.is_none() && original.1.is_none());
                    continue;
                };
                assert_eq!(compact.len(), original.len());
                let mut names = HashMap::new();
                for (a, b) in compact.iter().zip(original) {
                    assert_eq!((&a.0, a.3, a.4), (&b.0, b.3, b.4));
                    assert_eq!(*names.entry((0, a.1)).or_insert(b.1), b.1);
                    assert_eq!(*names.entry((1, a.2)).or_insert(b.2), b.2);
                }
            }
        }
        // A trip in both tables is left to SQLite, which joins its rows.
        assert!(crate::departures::expand(&db).unwrap());
        db.execute_batch(
            "INSERT INTO headway_connections SELECT departure+9000,arrival+9000,trip_id,route_id,service_id,direction_id,from_stop_id,to_stop_id,stop_sequence+40 FROM connections WHERE trip_id='t123';",
        )
        .unwrap();
        let original = read(false);
        assert!(crate::departures::compact(&db).unwrap());
        assert!(read(false).iter().zip(&original).all(|(a, b)| a.0 == b.0));
        // Damage is reported, not routed.
        db.execute_batch("UPDATE connection_times SET arrivals=substr(arrivals,2) WHERE profile=1")
            .unwrap();
        let input = ServiceTimetableInput {
            store_path: path.to_str().unwrap().to_owned(),
            stop_ids: vec![],
            service_ids: vec!["day0".into(), "day1".into()],
            has_connection_permissions: true,
            segment_count: None,
            service_instances: None,
            maximum_departure_seconds: None,
        };
        assert!(read_service_timetable(input).is_err());
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn trip_block_read_matches_full_row_sort() {
        let path = std::env::temp_dir().join(format!(
            "vigo-source-order-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE connections(departure INTEGER,arrival INTEGER,
            trip_id TEXT,route_id TEXT,service_id TEXT,direction_id TEXT,
            from_stop_id TEXT,to_stop_id TEXT,stop_sequence INTEGER,
            PRIMARY KEY(trip_id,stop_sequence)) WITHOUT ROWID;
            CREATE TABLE connection_permissions(trip_id TEXT,stop_sequence INTEGER,
            can_board INTEGER,can_alight INTEGER,PRIMARY KEY(trip_id,stop_sequence)) WITHOUT ROWID;
            CREATE TABLE trips(trip_id TEXT PRIMARY KEY,service_id TEXT);
            CREATE TABLE trip_operations(trip_id TEXT PRIMARY KEY,block_id TEXT) WITHOUT ROWID;",
        )
        .unwrap();
        for trip in (0..60).rev() {
            for sequence in 0..4 {
                let departure =
                    1_000 + trip * 100 + sequence * 600 + if trip % 3 == 0 { 86_400 } else { 0 };
                db.execute(
                    "INSERT INTO connections VALUES(?,?,?,?,?,?,?,?,?)",
                    rusqlite::params![
                        departure,
                        departure + 600,
                        format!("trip-{trip:02}"),
                        "route",
                        if trip % 2 == 0 { "weekday" } else { "weekend" },
                        if trip % 2 == 0 { Some("0") } else { None },
                        format!("s{}", sequence + if trip % 7 == 0 { 1 } else { 0 }),
                        format!("s{}", sequence + 1),
                        sequence,
                    ],
                )
                .unwrap();
            }
        }
        // One trip whose rows belong to two services.
        for (sequence, service) in [(0, "weekday"), (1, "weekend"), (2, "weekday")] {
            db.execute(
                "INSERT INTO connections VALUES(?,?,'trip-mixed','route',?,NULL,?,?,?)",
                rusqlite::params![
                    40_000 + sequence * 60,
                    40_060 + sequence * 60,
                    service,
                    format!("s{sequence}"),
                    format!("s{}", sequence + 1),
                    sequence,
                ],
            )
            .unwrap();
        }
        // Times that no whole-second offset reproduces exactly.
        for sequence in 0..3 {
            let shift = f64::from(sequence) * 90.5;
            db.execute(
                "INSERT INTO connections VALUES(?,?,'trip-fraction','route','weekday','1',?,?,?)",
                rusqlite::params![
                    50_000.25 + shift,
                    50_060.75 + shift,
                    format!("s{sequence}"),
                    format!("s{}", sequence + 1),
                    sequence,
                ],
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO connection_permissions VALUES('trip-03',1,0,1)",
            [],
        )
        .unwrap();
        // Split the scan into several trip ranges.
        db.execute_batch(
            "INSERT INTO trips SELECT trip_id,MIN(service_id) FROM connections
              GROUP BY trip_id ORDER BY random();
            INSERT INTO trips VALUES('trip-unrun','weekday');
            INSERT INTO trip_operations SELECT trip_id,CASE WHEN trip_id LIKE '%5' THEN NULL
              ELSE 'block-' || (length(trip_id) % 3) || substr(trip_id,-1) END FROM trips;
            INSERT INTO trip_operations VALUES('trip-unknown','block-9');",
        )
        .unwrap();
        drop(db);
        for instances in [false, true] {
            for permissions in [false, true] {
                for horizon in [Some(108_000), Some(0), None] {
                    let input = || ServiceTimetableInput {
                        store_path: path.to_str().unwrap().to_owned(),
                        stop_ids: vec!["fixed".into(), "s2".into()],
                        service_ids: vec!["weekday".into(), "weekend".into()],
                        has_connection_permissions: permissions,
                        segment_count: None,
                        service_instances: instances.then(|| {
                            [-86_400, 0, 86_400]
                                .into_iter()
                                .flat_map(|offset| {
                                    ["weekday", "weekend"].into_iter().map(move |service| {
                                        ServiceInstance {
                                            service_id: service.into(),
                                            offset_seconds: offset,
                                            service_date: format!(
                                                "2026-10-{:02}",
                                                5 + offset / 86_400
                                            ),
                                        }
                                    })
                                })
                                .collect()
                        }),
                        maximum_departure_seconds: horizon,
                    };
                    let reference = read_service_timetable_sql(input()).unwrap();
                    let reference = serde_json::to_value(reference).unwrap();
                    assert_eq!(
                        serde_json::to_value(read_service_timetable(input()).unwrap()).unwrap(),
                        reference,
                        "scan: instances={instances}, permissions={permissions}, horizon={horizon:?}"
                    );
                }
            }
        }
        // Changing dates must not hide service after a cached read. Repeated
        // reads exercise both cold loading and the cached trip ranges.
        for services in [
            vec!["weekday"],
            vec!["weekend"],
            vec![],
            vec!["weekday", "weekend"],
            vec!["weekday"],
        ] {
            for _ in 0..2 {
                let input = || ServiceTimetableInput {
                    store_path: path.to_str().unwrap().to_owned(),
                    stop_ids: vec!["fixed".into(), "s2".into()],
                    service_ids: services.iter().map(|s| (*s).into()).collect(),
                    has_connection_permissions: true,
                    segment_count: None,
                    service_instances: None,
                    maximum_departure_seconds: Some(108_000),
                };
                assert_eq!(
                    serde_json::to_value(read_service_timetable(input()).unwrap()).unwrap(),
                    serde_json::to_value(read_service_timetable_sql(input()).unwrap()).unwrap()
                );
            }
        }
        // Block trips from the compacted rows equal the block-inference SQL.
        let db = Connection::open(&path).unwrap();
        let blocks: Vec<String> = db
            .prepare(
                "SELECT DISTINCT block_id FROM trip_operations JOIN trips USING(trip_id)
                WHERE block_id IS NOT NULL ORDER BY block_id",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for services in [
            vec!["weekday"],
            vec!["weekend", "no-such-service"],
            vec!["weekday", "weekend"],
            vec![],
        ] {
            let services: Vec<String> = services.into_iter().map(String::from).collect();
            let expected: Vec<(String, String, String, i64, i64)> = db
                .prepare(
                    "SELECT * FROM (SELECT t.trip_id,t.service_id,o.block_id,
                      (SELECT (stop_sequence<<32)|departure FROM connections WHERE trip_id=t.trip_id
                        ORDER BY stop_sequence LIMIT 1) AS head,
                      (SELECT (stop_sequence<<32)|arrival FROM connections WHERE trip_id=t.trip_id
                        ORDER BY stop_sequence DESC LIMIT 1) AS tail
                    FROM trip_operations o JOIN trips t USING(trip_id)
                    WHERE o.block_id IS NOT NULL AND t.service_id IN (SELECT value FROM json_each(?1)))
                    WHERE head IS NOT NULL ORDER BY trip_id",
                )
                .unwrap()
                .query_map([serde_json::to_string(&services).unwrap()], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let stored = stored_block_trips(path.to_str().unwrap(), &services).unwrap();
            let actual: Vec<(String, String, String, i64, i64)> = stored
                .trips
                .into_iter()
                .map(|t| {
                    (
                        t.trip,
                        stored.services[t.service as usize].clone(),
                        blocks[t.block as usize].clone(),
                        t.head,
                        t.tail,
                    )
                })
                .collect();
            assert_eq!(actual, expected, "{services:?}");
            assert_eq!(services.is_empty(), expected.is_empty());
        }
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    /// `VIGO_FORMAT_STORE=<routing sqlite> cargo test -- --ignored`: the scan
    /// equals the SQL join on a real store, for every service on three days.
    #[test]
    #[ignore]
    fn scan_matches_sql_on_store() {
        let Ok(path) = std::env::var("VIGO_FORMAT_STORE") else {
            return;
        };
        let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let services: Vec<String> = db
            .prepare("SELECT DISTINCT service_id FROM connections ORDER BY service_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let stops: Vec<String> = db
            .prepare("SELECT stop_id FROM stops ORDER BY stop_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let permissions: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='connection_permissions')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for (instances, horizon) in [(false, None), (true, Some(129_600)), (true, None)] {
            let input = || ServiceTimetableInput {
                store_path: path.clone(),
                stop_ids: stops.clone(),
                service_ids: services.clone(),
                has_connection_permissions: permissions,
                segment_count: None,
                service_instances: instances.then(|| {
                    [-86_400, 0, 86_400]
                        .into_iter()
                        .flat_map(|offset| {
                            services
                                .iter()
                                .enumerate()
                                .filter(move |(i, _)| !(i + offset as usize / 3).is_multiple_of(3))
                                .map(move |(_, service)| ServiceInstance {
                                    service_id: service.clone(),
                                    offset_seconds: offset,
                                    service_date: format!("day{offset}"),
                                })
                        })
                        .collect()
                }),
                maximum_departure_seconds: horizon,
            };
            let started = std::time::Instant::now();
            let reference = read_service_timetable_sql(input()).unwrap();
            let sql = started.elapsed();
            let started = std::time::Instant::now();
            let candidate = read_service_timetable(input()).unwrap();
            let scan = started.elapsed();
            eprintln!(
                "instances={instances} horizon={horizon:?}: {} segments, SQL {sql:?}, scan {scan:?}",
                candidate.departure_seconds.len()
            );
            // Comparing native columns avoids two multi-million-row JSON trees.
            assert!(
                candidate == reference,
                "instances={instances}, horizon={horizon:?}"
            );
        }
    }
}
