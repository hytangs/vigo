//! Ordered range scan for the immutable, canonical WITHOUT ROWID connections
//! table. SQLite still selects the calendars, owns the read transaction and
//! handles every other layout. No page pointers escape a read. Unsupported
//! records, overflow pages and read failures retry the whole range via SQL.
use super::*;
use std::{collections::HashSet, fs::File, io::Read};

pub(super) struct Tree {
    root: u32,
    size: usize,
}
impl Tree {
    pub(super) fn open(db: &Connection, path: &str) -> Option<Self> {
        // This reader is only used for the exact VIGO schema, without WAL,
        // alternate collations, generated columns or headway rows.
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
        )) || columns(db).ok()?.contains("UNION")
        {
            return None;
        }
        if generation(path).is_none() || std::path::Path::new(&format!("{path}-journal")).exists() {
            return None;
        }
        let mut header = [0; 100];
        File::open(path).ok()?.read_exact(&mut header).ok()?;
        let size = u16::from_be_bytes([header[16], header[17]]) as usize;
        if !size.is_power_of_two()
            || size < 512
            || header[18..21] != [1, 1, 0]
            || word(&header[56..])? != 1
        {
            return None;
        }
        Some(Self { root, size })
    }
    pub(super) fn read(
        &self,
        path: &str,
        permissions: &Map<String, Map<u64, (bool, bool)>>,
        trips: &[String],
    ) -> Option<Tables> {
        let mut scan = Scan {
            file: File::open(path).ok()?,
            builder: Builder::new(permissions),
            seen: HashSet::new(),
            buffers: Vec::new(),
            size: self.size,
        };
        scan.visit(self.root, trips, 0)?;
        scan.builder.finish_trip().ok()?;
        Some(scan.builder.tables)
    }
}

struct Scan<'a> {
    file: File,
    builder: Builder<'a>,
    seen: HashSet<u32>,
    buffers: Vec<Vec<u8>>,
    size: usize,
}
fn word(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?))
}
fn pair(bytes: &[u8]) -> Option<usize> {
    Some(u16::from_be_bytes(bytes.get(..2)?.try_into().ok()?) as usize)
}
// For a local record the length and serial types fit in three bytes.
#[inline]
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
#[inline]
fn text<'a>(kind: usize, data: &mut &'a [u8]) -> Option<&'a [u8]> {
    if kind < 13 || kind.is_multiple_of(2) {
        return None;
    }
    let (value, rest) = data.split_at_checked((kind - 13) / 2)?;
    *data = rest;
    Some(value)
}
#[inline]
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
    fn visit(&mut self, page: u32, mut ids: &[String], depth: u8) -> Option<()> {
        if ids.is_empty() {
            return Some(());
        }
        if page <= 1 || depth > 12 || !self.seen.insert(page) {
            return None;
        }
        // Reuse a page per level. Child visits never overwrite the parent
        // while its separator and record slices are still borrowed.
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
        let inner = match bytes[0] {
            2 => true,
            10 => false,
            _ => return None,
        };
        let count = pair(&bytes[3..])?;
        let start = if inner { 12 } else { 8 };
        let end = start + 2 * count;
        let max_local = (self.size - 12) * 64 / 255 - 23;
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
            // Index interior cells carry real connections. A trip may
            // straddle both children and the separator itself.
            // A leaf advances past each selected ID at most once. Only
            // interior separators can skip a large set of whole trips.
            let (before, matched) = match ids.first()?.as_bytes().cmp(trip) {
                std::cmp::Ordering::Equal => (0, true),
                std::cmp::Ordering::Greater => (0, false),
                std::cmp::Ordering::Less => {
                    let before = if inner {
                        ids.partition_point(|id| id.as_bytes() < trip)
                    } else {
                        1 + ids[1..]
                            .iter()
                            .take_while(|id| id.as_bytes() < trip)
                            .count()
                    };
                    (
                        before,
                        ids.get(before).is_some_and(|id| id.as_bytes() == trip),
                    )
                }
            };
            if inner {
                self.visit(
                    word(cell)?,
                    &ids[..before + usize::from(matched)],
                    depth + 1,
                )?;
            }
            ids = &ids[before..];
            if ids.is_empty() {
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
            self.builder
                .push(
                    [trip, route, service, direction, from, to],
                    seq,
                    [departure, arrival],
                    false,
                )
                .ok()?;
        }
        if inner && !ids.is_empty() {
            self.visit(word(&bytes[8..])?, ids, depth + 1)?;
        }
        self.buffers.push(bytes);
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
        let table = Tree::open(&db, file).unwrap();
        let data = table.read(file, &Map::default(), &ids).unwrap();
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
        db.execute_batch("UPDATE connections SET route_id=hex(zeroblob(3000)) WHERE trip_id='t00001' AND stop_sequence=1;").unwrap();
        assert!(
            Tree::open(&db, file)
                .unwrap()
                .read(file, &Map::default(), &ids)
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
