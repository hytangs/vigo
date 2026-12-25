//! Ordered range scan for the immutable, canonical WITHOUT ROWID connections
//! table, and whole scans of the tables of a compact store. SQLite still
//! selects the calendars, owns the read transaction and handles every other
//! layout. No page pointers escape a read. Unsupported records, overflow
//! pages and read failures retry the whole range via SQL.
use super::*;
use std::{collections::HashSet, fs::File, io::Read};

pub(super) struct Tree {
    root: u32,
    size: usize,
    /// The rows of frequency templates in the store's order. SQLite reads
    /// them from their own table, which rarely holds more than a few trips.
    headway: Vec<Headway>,
}
/// Which trips to read. Every row asks, so each kind gets its own scan.
pub(super) trait Wanted: Copy {
    /// Whether none are left.
    fn done(&self) -> bool;
    /// Go on to `trip`: which are wanted before it, and whether it is one.
    /// `None` if it comes before them all.
    fn reach(&mut self, trip: &[u8], inner: bool) -> Option<(Self, bool)>;
    /// The frequency templates among them.
    fn headway(self, rows: &[Headway]) -> &[Headway];
}
/// Some trips, in byte order.
#[derive(Clone, Copy)]
pub(super) struct Trips<'a>(pub &'a [String]);
/// All trips from one on and before another.
#[derive(Clone, Copy)]
pub(super) struct Between<'a> {
    low: Option<&'a str>,
    high: Option<&'a str>,
    past: bool,
}
impl<'a> Between<'a> {
    pub(super) fn new(low: Option<&'a str>, high: Option<&'a str>) -> Self {
        Self {
            low,
            high,
            past: false,
        }
    }
}
fn headway_from(rows: &[Headway], trip: &str) -> usize {
    rows.partition_point(|row| row.names[0].as_slice() < trip.as_bytes())
}
impl Wanted for Trips<'_> {
    #[inline(always)]
    fn done(&self) -> bool {
        self.0.is_empty()
    }
    // Index interior cells carry real connections. A trip may straddle both
    // children and the separator itself. A leaf advances past each selected ID
    // at most once. Only interior separators can skip a large set of whole
    // trips.
    #[inline(always)]
    fn reach(&mut self, trip: &[u8], inner: bool) -> Option<(Self, bool)> {
        let ids = self.0;
        let id = ids[0].as_bytes();
        let (before, matched) = if same(id, trip) {
            (0, true)
        } else if id > trip {
            (0, false)
        } else {
            let before = if inner {
                ids.partition_point(|id| id.as_bytes() < trip)
            } else {
                let rest = ids[1..].iter();
                1 + rest.take_while(|id| id.as_bytes() < trip).count()
            };
            let next = ids.get(before);
            (before, next.is_some_and(|id| id.as_bytes() == trip))
        };
        self.0 = &ids[before..];
        Some((Self(&ids[..before + usize::from(matched)]), matched))
    }
    fn headway(self, rows: &[Headway]) -> &[Headway] {
        let [first, .., last] = self.0 else {
            let Some(only) = self.0.first() else {
                return &[];
            };
            return Self::between(rows, only, only);
        };
        Self::between(rows, first, last)
    }
}
impl Trips<'_> {
    fn between<'r>(rows: &'r [Headway], first: &str, last: &str) -> &'r [Headway] {
        let rows = &rows[headway_from(rows, first)..];
        &rows[..rows.partition_point(|row| row.names[0].as_slice() <= last.as_bytes())]
    }
}
impl Wanted for Between<'_> {
    #[inline(always)]
    fn done(&self) -> bool {
        self.past
    }
    #[inline(always)]
    fn reach(&mut self, trip: &[u8], _inner: bool) -> Option<(Self, bool)> {
        if self.low.is_some_and(|low| trip < low.as_bytes()) {
            return None;
        }
        let left = *self;
        // Everything after the last is too late as well.
        self.past = self.high.is_some_and(|high| trip >= high.as_bytes());
        Some((left, !self.past))
    }
    fn headway(self, rows: &[Headway]) -> &[Headway] {
        let from = |trip| headway_from(rows, trip);
        let start = self.low.map_or(0, from);
        &rows[start..self.high.map_or(rows.len(), from).max(start)]
    }
}
pub(super) struct Headway {
    /// Trip, route, service, direction, from and to.
    names: [Vec<u8>; 6],
    sequence: f64,
    times: [f64; 2],
}
impl Tree {
    /// `trips` are the ones to read, in byte order, unless all are.
    pub(super) fn open(db: &Connection, path: &str, trips: Option<&[String]>) -> Option<Self> {
        // This reader is only used for the exact VIGO schema, without WAL,
        // alternate collations or generated columns.
        let (root, sql): (u32, String) = db
            .query_row(
                "SELECT rootpage,sql FROM sqlite_master WHERE type='table' AND name='connections'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        let normalized: String = sql.split_ascii_whitespace().collect();
        if !normalized.eq_ignore_ascii_case(concat!(
            "CREATETABLEconnections(departureINTEGERNOTNULL,arrivalINTEGERNOTNULL,",
            "trip_idTEXTNOTNULL,route_idTEXTNOTNULL,service_idTEXTNOTNULL,direction_idTEXT,",
            "from_stop_idTEXTNOTNULL,to_stop_idTEXTNOTNULL,stop_sequenceINTEGERNOTNULL,",
            "PRIMARYKEY(trip_id,stop_sequence))WITHOUTROWID"
        )) {
            return None;
        }
        let size = page_size(path)?;
        let headway = if columns(db).ok()?.contains("UNION") {
            Self::headway(db, trips)?
        } else {
            Vec::new()
        };
        Some(Self {
            root,
            size,
            headway,
        })
    }
    fn headway(db: &Connection, trips: Option<&[String]>) -> Option<Vec<Headway>> {
        let mut statement = db
            .prepare(
                "SELECT trip_id,route_id,service_id,direction_id,from_stop_id,to_stop_id,
                 stop_sequence,departure,arrival FROM headway_connections
                 ORDER BY trip_id,stop_sequence",
            )
            .ok()?;
        let mut rows = statement.query([]).ok()?;
        let mut kept = Vec::new();
        while let Some(row) = rows.next().ok()? {
            let trip = row.get_ref(0).ok()?.as_str().ok()?;
            if trips.is_some_and(|ids| ids.binary_search_by(|id| id.as_str().cmp(trip)).is_err()) {
                continue;
            }
            let mut names = <[Vec<u8>; 6]>::default();
            for (i, name) in names.iter_mut().enumerate() {
                match row.get_ref(i).ok()? {
                    rusqlite::types::ValueRef::Null if i == 3 => {}
                    value => name.extend_from_slice(value.as_bytes().ok()?),
                }
            }
            kept.push(Headway {
                names,
                sequence: row.get(6).ok()?,
                times: [row.get(7).ok()?, row.get(8).ok()?],
            });
        }
        Some(kept)
    }
    pub(super) fn read(
        &self,
        path: &str,
        permissions: &Map<String, Map<u64, (bool, bool)>>,
        wanted: impl Wanted,
    ) -> Option<Tables> {
        let mut scan = Scan {
            headway: wanted.headway(&self.headway),
            pages: Pages::open(path, self.size)?,
            builder: Builder::new(permissions),
        };
        scan.visit(self.root, wanted, 0)?;
        scan.headway_before(None)?;
        scan.builder.finish_trip().ok()?;
        Some(scan.builder.tables)
    }
}

struct Scan<'a> {
    pages: Pages,
    builder: Builder<'a>,
    /// Those not yet built.
    headway: &'a [Headway],
}

/// The size of the file's pages, if they hold everything it says: UTF-8 text
/// and no journal, log or reserved bytes.
fn page_size(path: &str) -> Option<usize> {
    if generation(path).is_none() || std::path::Path::new(&format!("{path}-journal")).exists() {
        return None;
    }
    let mut header = [0; 100];
    File::open(path).ok()?.read_exact(&mut header).ok()?;
    let size = u16::from_be_bytes([header[16], header[17]]) as usize;
    (size.is_power_of_two()
        && size >= 512
        && header[18..21] == [1, 1, 0]
        && word(&header[56..])? == 1)
        .then_some(size)
}

/// The pages of one tree, each read once.
struct Pages {
    file: File,
    size: usize,
    seen: HashSet<u32>,
    buffers: Vec<Vec<u8>>,
}
impl Pages {
    fn open(path: &str, size: usize) -> Option<Self> {
        Some(Self {
            file: File::open(path).ok()?,
            size,
            seen: HashSet::new(),
            buffers: Vec::new(),
        })
    }
    /// A page to give back to `buffers`. There is one per level. Child visits
    /// never overwrite the parent while its separator and record slices are
    /// still borrowed.
    fn load(&mut self, page: u32, depth: u8) -> Option<Vec<u8>> {
        if page <= 1 || depth > 12 || !self.seen.insert(page) {
            return None;
        }
        let mut bytes = self.buffers.pop().unwrap_or_else(|| vec![0; self.size]);
        let offset = u64::from(page - 1) * self.size as u64;
        #[cfg(unix)]
        std::os::unix::fs::FileExt::read_exact_at(&self.file, &mut bytes, offset).ok()?;
        #[cfg(not(unix))]
        {
            use std::io::{Seek, SeekFrom};
            self.file.seek(SeekFrom::Start(offset)).ok()?;
            self.file.read_exact(&mut bytes).ok()?;
        }
        Some(bytes)
    }
    /// Give `each` the rows below `page` in key order.
    fn rows<const N: usize>(
        &mut self,
        page: u32,
        depth: u8,
        each: &mut impl FnMut([Value; N]) -> Result<()>,
    ) -> Option<()> {
        let bytes = self.load(page, depth)?;
        // Interior pages of a table with row numbers only separate its leaves.
        let (inner, numbered) = match bytes[0] {
            2 => (true, false),
            5 => (true, true),
            10 => (false, false),
            13 => (false, true),
            _ => return None,
        };
        let count = pair(&bytes[3..])?;
        let start = if inner { 12 } else { 8 };
        let end = start + 2 * count;
        let max_local = if numbered {
            self.size - 35
        } else {
            (self.size - 12) * 64 / 255 - 23
        };
        for slot in bytes.get(start..end)?.chunks_exact(2) {
            let offset = pair(slot)?;
            if offset < end {
                return None;
            }
            let mut cell = bytes.get(offset..)?;
            if inner {
                self.rows(word(cell)?, depth + 1, each)?;
                if numbered {
                    continue;
                }
                cell = &cell[4..];
            }
            let len = length(&mut cell)?;
            if len > max_local {
                return None;
            }
            let number = numbered.then(|| length(&mut cell));
            let payload = cell.get(..len)?;
            let mut header = payload;
            let hlen = length(&mut header)?;
            let mut data = payload.get(hlen..)?;
            let mut row = [Value::Null; N];
            for value in &mut row {
                *value = match length(&mut header)? {
                    0 => Value::Null,
                    kind if kind >= 13 => Value::Text(text(kind, &mut data)?),
                    kind => Value::Number(self::number(kind, &mut data)?),
                };
            }
            // The row's number is its first column, which is stored as null.
            if let Some(number) = number {
                if !matches!(row[0], Value::Null) {
                    return None;
                }
                row[0] = Value::Number(number? as f64);
            }
            if !data.is_empty() || payload.len() - header.len() != hlen {
                return None;
            }
            each(row).ok()?;
        }
        if inner {
            self.rows(word(&bytes[8..])?, depth + 1, each)?;
        }
        self.buffers.push(bytes);
        Some(())
    }
}

/// A stored value, with text as its bytes.
#[derive(Clone, Copy)]
pub(super) enum Value<'a> {
    Null,
    Number(f64),
    Text(&'a [u8]),
}

/// The tables of a compact store and the vehicle blocks of any, to be read in
/// full. Their root pages stay good while the caller's transaction is open.
pub(super) struct Whole<'a> {
    path: &'a str,
    size: usize,
    roots: Map<String, u32>,
}
impl<'a> Whole<'a> {
    pub(super) fn open(db: &Connection, path: &'a str) -> Option<Self> {
        let size = page_size(path)?;
        let mut statement = db
            .prepare("SELECT name,rootpage,sql FROM sqlite_master WHERE type='table'")
            .ok()?;
        let mut rows = statement.query([]).ok()?;
        let mut roots = Map::default();
        while let Some(row) = rows.next().ok()? {
            // A table made otherwise may keep its columns in another order.
            let sql = row.get_ref(2).ok()?.as_str().ok()?;
            if crate::departures::declares(sql) || same_words(sql, OPERATIONS) {
                roots.insert(row.get(0).ok()?, row.get(1).ok()?);
            }
        }
        Some(Self { path, size, roots })
    }
    /// None if the table is not as expected, or `each` fails.
    pub(super) fn rows<const N: usize>(
        &self,
        table: &str,
        each: &mut impl FnMut([Value; N]) -> Result<()>,
    ) -> Option<()> {
        let root = *self.roots.get(table)?;
        Pages::open(self.path, self.size)?.rows(root, 0, each)
    }
}
const OPERATIONS: &str = "CREATE TABLE trip_operations(
      trip_id TEXT PRIMARY KEY, block_id TEXT,
      bikes_allowed INTEGER NOT NULL CHECK(bikes_allowed IN (0,1,2))
    ) WITHOUT ROWID";
fn same_words(a: &str, b: &str) -> bool {
    let words = |text: &str| text.split_ascii_whitespace().collect::<String>();
    words(a) == words(b)
}
fn word(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?))
}
fn pair(bytes: &[u8]) -> Option<usize> {
    Some(u16::from_be_bytes(bytes.get(..2)?.try_into().ok()?) as usize)
}
// For a local record the length and serial types fit in three bytes.
#[inline(always)]
fn length(bytes: &mut &[u8]) -> Option<usize> {
    let mut n = 0;
    for _ in 0..3 {
        let (&b, rest) = bytes.split_first()?;
        *bytes = rest;
        n = (n << 7) | usize::from(b & 127);
        if b < 128 {
            return Some(n);
        }
    }
    None
}
#[inline(always)]
fn text<'a>(kind: usize, data: &mut &'a [u8]) -> Option<&'a [u8]> {
    if kind < 13 || kind.is_multiple_of(2) {
        return None;
    }
    let (value, rest) = data.split_at_checked((kind - 13) / 2)?;
    *data = rest;
    Some(value)
}
#[inline(always)]
fn number(kind: usize, data: &mut &[u8]) -> Option<f64> {
    fn take<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
        let (value, rest) = data.split_first_chunk::<N>()?;
        *data = rest;
        Some(*value)
    }
    Some(match kind {
        8 | 9 => (kind - 8) as f64,
        1 => i8::from_be_bytes(take(data)?) as f64,
        2 => i16::from_be_bytes(take(data)?) as f64,
        3 => {
            let [a, b, c] = take(data)?;
            (i32::from_be_bytes([a, b, c, 0]) >> 8) as f64
        }
        4 => i32::from_be_bytes(take(data)?) as f64,
        5 => {
            let [a, b, c, d, e, f] = take(data)?;
            (i64::from_be_bytes([a, b, c, d, e, f, 0, 0]) >> 16) as f64
        }
        6 => i64::from_be_bytes(take(data)?) as f64,
        7 => {
            let n = f64::from_be_bytes(take(data)?);
            return n.is_finite().then_some(n);
        }
        _ => return None,
    })
}

impl Scan<'_> {
    /// Build the frequency templates that come before `trip`, or all of them.
    /// A trip with rows of both kinds is left to SQLite.
    fn headway_before(&mut self, trip: Option<&[u8]>) -> Option<()> {
        while let Some((row, rest)) = self.headway.split_first() {
            match trip.map(|trip| trip.cmp(&row.names[0])) {
                Some(std::cmp::Ordering::Less) => break,
                Some(std::cmp::Ordering::Equal) => return None,
                _ => {}
            }
            let names = row.names.each_ref().map(Vec::as_slice);
            self.builder
                .push(names, row.sequence, row.times, true)
                .ok()?;
            self.headway = rest;
        }
        Some(())
    }
    fn visit(&mut self, page: u32, mut wanted: impl Wanted, depth: u8) -> Option<()> {
        if wanted.done() {
            return Some(());
        }
        let bytes = self.pages.load(page, depth)?;
        let inner = match bytes[0] {
            2 => true,
            10 => false,
            _ => return None,
        };
        let count = pair(&bytes[3..])?;
        let start = if inner { 12 } else { 8 };
        let end = start + 2 * count;
        let max_local = (self.pages.size - 12) * 64 / 255 - 23;
        for slot in bytes.get(start..end)?.chunks_exact(2) {
            let offset = pair(slot)?;
            if offset < end {
                return None;
            }
            let cell = bytes.get(offset..)?;
            let mut value = cell.get(if inner { 4 } else { 0 }..)?;
            let len = length(&mut value)?;
            if len > max_local {
                return None;
            }
            let payload = value.get(..len)?;
            let mut header = payload;
            let hlen = length(&mut header)?;
            let mut data = payload.get(hlen..)?;
            let trip = text(length(&mut header)?, &mut data)?;
            let Some((left, matched)) = wanted.reach(trip, inner) else {
                continue;
            };
            if inner {
                self.visit(word(cell)?, left, depth + 1)?;
            }
            if wanted.done() {
                break;
            }
            if !matched {
                continue;
            }
            let seq = number(length(&mut header)?, &mut data)?;
            let departure = number(length(&mut header)?, &mut data)?;
            let arrival = number(length(&mut header)?, &mut data)?;
            let route = text(length(&mut header)?, &mut data)?;
            let service = text(length(&mut header)?, &mut data)?;
            let direction = match length(&mut header)? {
                0 => &[][..],
                k => text(k, &mut data)?,
            };
            let from = text(length(&mut header)?, &mut data)?;
            let to = text(length(&mut header)?, &mut data)?;
            if !data.is_empty() || payload.len() - header.len() != hlen {
                return None;
            }
            if !self.headway.is_empty() {
                self.headway_before(Some(trip))?;
            }
            self.builder
                .push(
                    [trip, route, service, direction, from, to],
                    seq,
                    [departure, arrival],
                    false,
                )
                .ok()?;
        }
        if inner {
            self.visit(word(&bytes[8..])?, wanted, depth + 1)?;
        }
        self.pages.buffers.push(bytes);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sqlite_numbers_preserve_sign_width_and_payload_boundaries() {
        for (kind, width) in [(1, 1), (2, 2), (3, 3), (4, 4), (5, 6), (6, 8)] {
            for value in [
                -1i64,
                -128,
                0,
                127,
                i64::MIN >> (64 - 8 * width),
                i64::MAX >> (64 - 8 * width),
            ] {
                let mut bytes = value.to_be_bytes()[8 - width..].to_vec();
                bytes.push(33);
                let mut input = bytes.as_slice();
                assert_eq!(number(kind, &mut input), Some(value as f64));
                assert_eq!(input, &[33]);
                assert_eq!(number(kind, &mut &bytes[..width - 1]), None);
            }
        }
        assert_eq!(number(7, &mut &0.125f64.to_be_bytes()[..]), Some(0.125));
        assert_eq!(number(7, &mut &f64::INFINITY.to_be_bytes()[..]), None);
        assert_eq!(number(8, &mut &[][..]), Some(0.));
        assert_eq!(number(9, &mut &[][..]), Some(1.));
        assert_eq!(number(10, &mut &[][..]), None);
    }
    #[test]
    fn split_trips_interior_rows_and_overflow_fallback() {
        let path =
            std::env::temp_dir().join(format!("vigo-scan-pages-{}.sqlite", std::process::id()));
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA page_size=1024;
        CREATE TABLE trips(trip_id TEXT PRIMARY KEY,service_id TEXT);
        CREATE INDEX trips_service ON trips(service_id);
        CREATE TABLE connections(departure INTEGER NOT NULL, arrival INTEGER NOT NULL,
          trip_id TEXT NOT NULL, route_id TEXT NOT NULL, service_id TEXT NOT NULL,
          direction_id TEXT, from_stop_id TEXT NOT NULL, to_stop_id TEXT NOT NULL,
          stop_sequence INTEGER NOT NULL, PRIMARY KEY(trip_id, stop_sequence)) WITHOUT ROWID;
        WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<20000)
          INSERT INTO trips SELECT printf('t%05d',n), CASE WHEN n%3=1 AND n<300 THEN 'day' ELSE 'other' END FROM ids;
        WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<55)
          INSERT INTO connections SELECT 36000+i*100,36001+i*100,trip_id,'route', service_id,NULL,
          'stop'||i,'stop'||(i+1),i FROM trips,seq WHERE trip_id<'t00300';
        CREATE TABLE connection_permissions(trip_id TEXT,stop_sequence INTEGER,can_board INTEGER,can_alight INTEGER);
        INSERT INTO connection_permissions VALUES('t00001',30,0,1);").unwrap();
        let file = path.to_str().unwrap();
        let ids = selected_trips(&db, &service_filter(&db, &["day".into()]).unwrap()).unwrap();
        let table = Tree::open(&db, file, Some(&ids)).unwrap();
        let some = Trips(&ids);
        let data = table.read(file, &Map::default(), some).unwrap();
        assert_eq!(data.trips.len(), 100);
        assert_eq!(data.steps.len(), 55);
        let input = || ServiceTimetableInput {
            store_path: file.into(),
            stop_ids: vec![],
            service_ids: vec!["day".into()],
            has_connection_permissions: true,
            segment_count: None,
            service_instances: None,
            maximum_departure_seconds: None,
        };
        assert!(
            read_city_service_timetable(input()).unwrap()
                == read_service_timetable_sql(input()).unwrap()
        );
        // Frequency templates before, between and after the other trips, one
        // of another calendar and one with a missing direction.
        db.execute_batch(
            "CREATE TABLE headway_connections AS SELECT * FROM connections WHERE 0;
        CREATE TABLE frequencies(trip_id TEXT,start_time INTEGER,end_time INTEGER,
          headway_secs INTEGER,exact_times INTEGER);
        INSERT INTO trips VALUES('a','day'),('t00004x','day'),('t00005x','other'),('z','day');
        WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<4)
          INSERT INTO headway_connections SELECT 30000+i*60,30050+i*60,trip_id,'loop',service_id,
          CASE WHEN trip_id='z' THEN NULL ELSE '1' END,'stop'||i,'other'||i,i FROM trips,seq
          WHERE trip_id IN ('a','t00004x','t00005x','z');
        INSERT INTO frequencies SELECT trip_id,30000,33600,600,0 FROM trips
          WHERE trip_id IN ('a','t00004x','t00005x','z');",
        )
        .unwrap();
        let ids = selected_trips(&db, &service_filter(&db, &["day".into()]).unwrap()).unwrap();
        let table = Tree::open(&db, file, Some(&ids)).unwrap();
        assert_eq!(table.headway.len(), 12);
        let some = Trips(&ids);
        let data = table.read(file, &Map::default(), some).unwrap();
        assert_eq!(data.trips.len(), 103);
        assert!(data.ids.starts_with("at00001") && data.ids.contains("t00004t00004xt00007"));
        // SQLite finds the same rows in the same order.
        let json = serde_json::to_string(&ids).unwrap();
        let rows = read_range(file, &Map::default(), (None, None), Some(&json)).unwrap();
        let all = |t: &Tables| {
            let names = [&t.routes, &t.directions, &t.services, &t.stops];
            let trips = t.trips.iter();
            let trips = trips.map(|t| (t.id_end, t.pattern, t.times, t.base.to_bits()));
            let steps = t.steps.iter().map(|s| {
                let place = [s.route, s.service, s.direction, s.from, s.to];
                (place, s.sequence, s.flags)
            });
            (
                t.ids.clone(),
                names.map(|names| names.names.clone()),
                trips.collect::<Vec<_>>(),
                t.patterns
                    .iter()
                    .map(|p| [p.start, p.end])
                    .collect::<Vec<_>>(),
                steps.collect::<Vec<_>>(),
                t.offsets.clone(),
            )
        };
        assert!(all(&data) == all(&rows));
        // The same goes for whole ranges, whether they begin or end at a trip,
        // between two or beyond them all.
        let table = Tree::open(&db, file, None).unwrap();
        assert_eq!(table.headway.len(), 16);
        let ends = [
            None,
            Some("a"),
            Some("t00004x"),
            Some("t00005"),
            Some("t00170x"),
            Some("zz"),
        ];
        for low in ends {
            for high in ends {
                let data = table.read(file, &Map::default(), Between::new(low, high));
                let rows = read_range(file, &Map::default(), (low, high), None).unwrap();
                assert!(all(&data.unwrap()) == all(&rows), "{low:?} {high:?}");
            }
        }
        // A trip with rows of both kinds is left to SQLite.
        db.execute_batch(
            "INSERT INTO headway_connections SELECT departure+1,arrival+1,trip_id,route_id,
             service_id,direction_id,from_stop_id,to_stop_id,stop_sequence+100
             FROM connections WHERE trip_id='t00007' AND stop_sequence<3;",
        )
        .unwrap();
        let table = Tree::open(&db, file, Some(&ids)).unwrap();
        assert!(table.read(file, &Map::default(), some).is_none());
        let whole = Between::new(None, None);
        assert!(table.read(file, &Map::default(), whole).is_none());
        db.execute_batch("DELETE FROM headway_connections; UPDATE connections SET route_id=hex(zeroblob(3000)) WHERE trip_id='t00001' AND stop_sequence=1;").unwrap();
        assert!(
            Tree::open(&db, file, Some(&ids))
                .unwrap()
                .read(file, &Map::default(), some)
                .is_none()
        );
        assert!(
            read_city_service_timetable(input()).unwrap()
                == read_service_timetable_sql(input()).unwrap()
        );
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}
