//! Every trip of one route, grouped by direction, shape and ordered stops.
//! A route repeats a few patterns over thousands of trips, so each pattern's
//! stops are returned once beside its trips' clocks. Names, geometry, ordering
//! and rounding stay with the Studio caller.
use rusqlite::{CachedStatement, Connection, types::ValueRef};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const CALLS: &str =
    "SELECT departure, arrival, stop_sequence, from_stop_id, to_stop_id FROM connections
    WHERE trip_id=? ORDER BY stop_sequence, from_stop_id, to_stop_id";
const ABSENT: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Call {
    departure: i64,
    arrival: i64,
    sequence: i64,
    from: u32,
    to: u32,
}

struct Stop {
    id: String,
    record: Value,
    placed: bool,
}

/// Stops by identifier, read once each. Calls at a stop the City lacks are
/// left out, as in an inner join.
struct Stops<'a> {
    statement: CachedStatement<'a>,
    index: HashMap<String, u32>,
    rows: Vec<Stop>,
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn value(cell: ValueRef) -> Result<Value, String> {
    Ok(match cell {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(v) => json!(v),
        ValueRef::Real(v) => json!(v),
        ValueRef::Text(v) => json!(std::str::from_utf8(v).map_err(message)?),
        ValueRef::Blob(_) => return Err("Unexpected binary value in a City stop".into()),
    })
}
/// Whether the Studio caller will read this coordinate as a finite number.
fn finite(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            text.trim().is_empty() || text.trim().parse::<f64>().is_ok_and(f64::is_finite)
        }
        _ => true,
    }
}

impl Stops<'_> {
    /// `likely` is the stop another trip of the route called at here.
    fn find(&mut self, id: &[u8], likely: u32) -> Result<u32, String> {
        if let Some(stop) = self.rows.get(likely as usize)
            && stop.id.as_bytes() == id
        {
            return Ok(likely);
        }
        let id = std::str::from_utf8(id).map_err(message)?;
        if let Some(&known) = self.index.get(id) {
            return Ok(known);
        }
        let mut rows = self.statement.query([id]).map_err(message)?;
        let found = match rows.next().map_err(message)? {
            None => ABSENT,
            Some(row) => {
                let record = (0..7)
                    .map(|i| value(row.get_ref(i).map_err(message)?))
                    .collect::<Result<Vec<_>, _>>()?;
                self.rows.push(Stop {
                    id: id.into(),
                    placed: finite(&record[2]) && finite(&record[3]),
                    record: Value::Array(record),
                });
                self.rows.len() as u32 - 1
            }
        };
        self.index.insert(id.into(), found);
        Ok(found)
    }

    fn read(
        &mut self,
        statement: &mut CachedStatement,
        trip: &str,
        calls: &mut Vec<Call>,
    ) -> Result<(), String> {
        // `calls` still holds the previous trip, usually of the same pattern.
        let mut rows = statement.query([trip]).map_err(message)?;
        let mut count = 0;
        let mut previous = ABSENT;
        while let Some(row) = rows.next().map_err(message)? {
            let likely = calls.get(count).map_or(ABSENT, |c| c.to);
            let text = |i| row.get_ref(i).map_err(message)?.as_bytes().map_err(message);
            let from = self.find(text(3)?, previous)?;
            let to = self.find(text(4)?, likely)?;
            previous = to;
            if from == ABSENT || to == ABSENT {
                continue;
            }
            let call = Call {
                departure: row.get(0).map_err(message)?,
                arrival: row.get(1).map_err(message)?,
                sequence: row.get(2).map_err(message)?,
                from,
                to,
            };
            if count < calls.len() {
                calls[count] = call;
            } else {
                calls.push(call);
            }
            count += 1;
        }
        calls.truncate(count);
        Ok(())
    }

    /// Consecutive calls at one stop are separate timetable occurrences; the
    /// shared end of two joined connections is one.
    fn path(&self, calls: &[Call], path: &mut Vec<u32>) {
        path.clear();
        let mut previous = None;
        for call in calls {
            for (stop, used) in [(call.from, previous != Some(call.from)), (call.to, true)] {
                if used && self.rows[stop as usize].placed {
                    path.push(stop);
                }
            }
            previous = Some(call.to);
        }
    }
}

struct Pattern {
    direction: Option<String>,
    shape: Option<String>,
    path: Vec<u32>,
    calls: Vec<Call>,
    seconds: Vec<Vec<i64>>,
    services: Vec<String>,
    // Service position, first departure and last arrival of each trip.
    trips: Vec<[i64; 3]>,
    ids: Vec<String>,
    windows: Vec<Value>,
    active: Vec<Value>,
}

fn middle(values: &mut [i64]) -> f64 {
    values.sort_unstable();
    let half = values.len() / 2;
    match values.len() {
        0 => 0.,
        n if n % 2 == 1 => values[half] as f64,
        _ => (values[half - 1] + values[half]) as f64 / 2.,
    }
}

fn exists(db: &Connection, table: &str) -> Result<bool, String> {
    db.prepare_cached("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?")
        .and_then(|mut statement| statement.exists([table]))
        .map_err(message)
}

/// Published headway windows by trip. Some stores have no frequency index, so
/// the route's windows are read in one scan rather than one for each trip.
fn headways(db: &Connection, route: &str) -> Result<HashMap<String, Vec<[i64; 3]>>, String> {
    let mut windows = HashMap::<String, Vec<[i64; 3]>>::new();
    if !exists(db, "frequencies")? {
        return Ok(windows);
    }
    let mut statement = db
        .prepare(
            "SELECT trip_id, start_time, end_time, headway_secs FROM frequencies
            WHERE COALESCE(exact_times,0)=0 AND trip_id IN (SELECT trip_id FROM trips WHERE route_id=?)
            ORDER BY trip_id, start_time",
        )
        .map_err(message)?;
    let mut rows = statement.query([route]).map_err(message)?;
    while let Some(row) = rows.next().map_err(message)? {
        let whole = |i| match row.get_ref(i) {
            Ok(ValueRef::Integer(v)) => Some(v),
            _ => None,
        };
        let (Some(start), Some(end), Some(headway)) = (whole(1), whole(2), whole(3)) else {
            continue;
        };
        if start < 0 || headway <= 0 {
            continue;
        }
        let departures = ((end - start) as f64 / headway as f64).ceil();
        if (1. ..=100_000.).contains(&departures) {
            windows
                .entry(row.get(0).map_err(message)?)
                .or_default()
                .push([start, headway, departures as i64]);
        }
    }
    Ok(windows)
}

pub fn read(
    store: &str,
    route: &str,
    services: &HashSet<String>,
    with_ids: bool,
) -> Result<String, String> {
    let db = vigo_format::open_reader(store).map_err(message)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(message)?;
    db.execute_batch("PRAGMA mmap_size=1073741824; BEGIN")
        .map_err(message)?;
    let mut connections = db.prepare_cached(CALLS).map_err(message)?;
    let mut templates = exists(&db, "headway_connections")?
        .then(|| db.prepare_cached(&CALLS.replace("connections", "headway_connections")))
        .transpose()
        .map_err(message)?;
    let windows = match templates {
        Some(_) => headways(&db, route)?,
        None => HashMap::new(),
    };
    let mut stops = Stops {
        statement: db
            .prepare_cached(
                "SELECT stop_id, name, lat, lon, parent_station, location_type, platform_code
                FROM stops WHERE stop_id=?",
            )
            .map_err(message)?,
        index: HashMap::new(),
        rows: vec![],
    };
    let mut patterns: Vec<Pattern> = vec![];
    let (mut calls, mut path, mut scanned, mut last) = (vec![], vec![], 0, 0);
    let mut statement = db
        .prepare(
            "SELECT trip.trip_id, trip.service_id, trip.direction_id, shape.shape_id
            FROM trips AS trip INDEXED BY trips_route
            LEFT JOIN trip_shapes AS shape ON shape.trip_id=trip.trip_id
            WHERE trip.route_id=? ORDER BY trip.trip_id",
        )
        .map_err(message)?;
    let mut rows = statement.query([route]).map_err(message)?;
    while let Some(row) = rows.next().map_err(message)? {
        let text = |i| {
            row.get_ref(i)
                .map_err(message)?
                .as_str_or_null()
                .map_err(message)
        };
        let id = text(0)?.unwrap_or_default();
        let service = text(1)?.unwrap_or_default();
        let direction = text(2)?;
        let shape = text(3)?.filter(|s| !s.is_empty());
        // A prepared trip in the ordinary table already has its own times.
        let mut headway = windows.get(id);
        if let (Some(_), Some(template)) = (headway, &mut templates) {
            stops.read(template, id, &mut calls)?;
            if calls.is_empty() {
                headway = None;
            }
        }
        if headway.is_none() {
            stops.read(&mut connections, id, &mut calls)?;
        }
        let (Some(first), Some(end)) = (calls.first(), calls.last()) else {
            continue;
        };
        scanned += calls.len();
        stops.path(&calls, &mut path);
        if path.len() < 2 {
            continue;
        }
        let same = |p: &Pattern| {
            p.path == path
                && p.shape.as_deref() == shape
                && p.direction.as_deref().unwrap_or("") == direction.unwrap_or("")
        };
        let position = if patterns.get(last).is_some_and(same) {
            last
        } else if let Some(found) = patterns.iter().position(same) {
            found
        } else {
            patterns.push(Pattern {
                direction: direction.map(str::to_owned),
                shape: shape.map(str::to_owned),
                path: path.clone(),
                calls: calls.clone(),
                seconds: vec![vec![]; calls.len()],
                services: vec![],
                trips: vec![],
                ids: vec![],
                windows: vec![],
                active: vec![],
            });
            patterns.len() - 1
        };
        last = position;
        let pattern = &mut patterns[position];
        let service_at = pattern
            .services
            .iter()
            .position(|s| s == service)
            .unwrap_or_else(|| {
                pattern.services.push(service.into());
                pattern.services.len() - 1
            });
        if let Some(headway) = headway {
            pattern.windows.push(json!([pattern.trips.len(), headway]));
        }
        pattern
            .trips
            .push([service_at as i64, first.departure, end.arrival]);
        if with_ids {
            pattern.ids.push(id.into());
        }
        // Equal paths can still differ in calls where a trip is disconnected.
        if pattern.seconds.len() < calls.len() {
            pattern.seconds.resize(calls.len(), vec![]);
        }
        for (seconds, call) in pattern.seconds.iter_mut().zip(&calls) {
            seconds.push((call.arrival - call.departure).max(0));
        }
        if services.contains(service) {
            let connected = path.len() == calls.len() + 1
                && calls.windows(2).all(|pair| pair[0].to == pair[1].from);
            let clocks: Vec<i64> = if connected {
                calls
                    .iter()
                    .flat_map(|c| [c.departure, c.arrival, c.sequence])
                    .collect()
            } else {
                vec![]
            };
            pattern
                .active
                .push(json!([pattern.trips.len() - 1, id, clocks, headway]));
        }
    }
    let patterns: Vec<_> = patterns
        .into_iter()
        .map(|mut p| {
            json!({"directionId":p.direction,"shapeId":p.shape,
                "calls":p.calls.iter().map(|c| [c.from, c.to]).collect::<Vec<_>>(),
                "pairSeconds":p.seconds.iter_mut().map(|s| middle(s)).collect::<Vec<_>>(),
                "services":p.services,"trips":p.trips,"tripIds":p.ids,"windows":p.windows,"active":p.active})
        })
        .collect();
    let stops: Vec<_> = stops.rows.into_iter().map(|s| s.record).collect();
    serde_json::to_string(&json!({"scanned":scanned,"stops":stops,"patterns":patterns}))
        .map_err(message)
}

#[cfg(feature = "node")]
pub mod node {
    use napi::bindgen_prelude::*;
    use napi_derive::napi;
    #[napi]
    pub fn route_patterns(
        path: String,
        route: String,
        services: Vec<String>,
        trip_ids: bool,
    ) -> Result<String> {
        super::read(&path, &route, &services.into_iter().collect(), trip_ids)
            .map_err(|e| Error::new(Status::GenericFailure, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trips_share_a_pattern_and_disconnected_calls_keep_no_clocks() {
        let file = std::env::temp_dir().join(format!(
            "vigo-route-patterns-{}-{:?}.sqlite",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&file);
        let db = Connection::open(&file).unwrap();
        db.execute_batch(
            "CREATE TABLE stops(stop_id TEXT PRIMARY KEY,name TEXT,lat REAL,lon REAL,parent_station TEXT,location_type INTEGER,platform_code TEXT);
            CREATE TABLE trips(trip_id TEXT PRIMARY KEY,route_id TEXT,service_id TEXT,direction_id TEXT);
            CREATE INDEX trips_route ON trips(route_id,trip_id);
            CREATE TABLE trip_shapes(trip_id TEXT PRIMARY KEY,shape_id TEXT);
            CREATE TABLE connections(departure INTEGER,arrival INTEGER,trip_id TEXT,from_stop_id TEXT,to_stop_id TEXT,stop_sequence INTEGER,PRIMARY KEY(trip_id,stop_sequence)) WITHOUT ROWID;
            INSERT INTO stops VALUES('A','a',1,1,NULL,0,NULL),('B','b',1,2,'P',0,'2'),('C','',1,3,NULL,NULL,NULL);
            INSERT INTO trips VALUES('t1','R','S','0'),('t2','R','S','0'),('t3','R','W','0'),('t4','R','S','0'),('t5','R','S','0'),('u','Q','S','0');
            INSERT INTO connections VALUES
              (0,60,'t1','A','B',1),(70,100,'t1','B','C',2),
              (600,700,'t2','A','B',1),(700,790,'t2','B','C',5),
              (900,980,'t3','A','B',1),(980,1000,'t3','B','C',2),
              (0,60,'t4','A','B',1),(60,90,'t4','C','A',2),
              (0,60,'t5','A','gone',1);",
        )
        .unwrap();
        drop(db);
        let active = HashSet::from(["S".to_owned()]);
        let result = read(file.to_str().unwrap(), "R", &active, true).unwrap();
        std::fs::remove_file(&file).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["scanned"], 8);
        assert_eq!(v["patterns"].as_array().unwrap().len(), 2);
        let p = &v["patterns"][0];
        assert_eq!(p["calls"], json!([[0, 1], [1, 2]]));
        assert_eq!(p["pairSeconds"], json!([80., 30.]));
        assert_eq!(
            p["trips"],
            json!([[0, 0, 100], [0, 600, 790], [1, 900, 1000]])
        );
        assert_eq!(p["tripIds"], json!(["t1", "t2", "t3"]));
        assert_eq!(
            p["active"][1],
            json!([1, "t2", [600, 700, 1, 700, 790, 5], null])
        );
        // A gap in the published calls never becomes an invented timetable.
        assert_eq!(v["patterns"][1]["active"], json!([[0, "t4", [], null]]));
        assert_eq!(v["stops"][1], json!(["B", "b", 1., 2., "P", 0, "2"]));
        assert_eq!(v["stops"].as_array().unwrap().len(), 3);
    }
}
