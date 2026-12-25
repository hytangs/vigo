//! Every trip of a route, grouped by direction, shape and ordered stops.
//! A route repeats a few patterns over thousands of trips, so each pattern's
//! stops, and where they lie along its shape, are returned once beside its
//! trips' clocks. Names, ordering and rounding stay with the Studio caller.
use rayon::prelude::*;
use rusqlite::{CachedStatement, Connection, types::ValueRef};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::time::Duration;
use vigo_format::departures::Trips;
use vigo_format::js_math::{cos, haversine_km};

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

    /// The calls of a trip of a compact store. `patterns` keeps the stops of
    /// each stop pattern that a trip had.
    fn read_compact(
        &mut self,
        trips: &mut Trips,
        patterns: &mut HashMap<i64, Vec<(usize, i64, u32, u32)>>,
        trip: &str,
        calls: &mut Vec<Call>,
    ) -> Result<(), String> {
        calls.clear();
        let Some(times) = trips.times(trip).map_err(message)? else {
            return Ok(());
        };
        let pattern = match patterns.entry(times.pattern) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(place) => {
                let mut known = vec![];
                for (position, sequence, from, to) in trips.calls(times.pattern).map_err(message)? {
                    let from = self.find(from.as_bytes(), ABSENT)?;
                    let to = self.find(to.as_bytes(), ABSENT)?;
                    if from != ABSENT && to != ABSENT {
                        known.push((position, sequence, from, to));
                    }
                }
                place.insert(known)
            }
        };
        for &mut (position, sequence, from, to) in pattern {
            let (Some(&departure), Some(&arrival)) =
                (times.departures.get(position), times.arrivals.get(position))
            else {
                return Err("A trip's times do not match its stops".into());
            };
            calls.push(Call {
                departure,
                arrival,
                sequence,
                from,
                to,
            });
        }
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

/// The line's length in kilometers and the share of it at which each stop
/// lies, never going back.
///
/// The whole ordered stop sequence is aligned at once. A greedy nearest point
/// can put an early stop onto a later loop occurrence because of a tiny
/// coordinate offset, leaving every following stop stuck beyond its real
/// position. Prefix minima keep this pass O(stops * segments). A same-segment
/// clamp retains slight backwards stop offsets without moving the vehicle
/// backwards. Shapes can extend beyond passenger terminals; neither terminal
/// is forced to a shape endpoint.
fn progress(line: &[[f64; 2]], stops: &[[f64; 2]]) -> (f64, Vec<f64>) {
    let kilometers = |a: [f64; 2], b: [f64; 2]| haversine_km(a[0], a[1], b[0], b[1]);
    let mut distances = vec![0.];
    for pair in line.windows(2) {
        distances.push(distances[distances.len() - 1] + kilometers(pair[0], pair[1]));
    }
    let total = distances[distances.len() - 1];
    if stops.len() < 2 || total <= 0. || total.is_nan() {
        let last = stops.len().saturating_sub(1).max(1) as f64;
        return (total, (0..stops.len()).map(|i| i as f64 / last).collect());
    }
    let along = Line {
        line,
        distances: &distances,
    };
    let scales: Vec<f64> = stops.iter().map(cosine).collect();
    let exact = |stop: usize, place: [f64; 2]| {
        let offset = kilometers(place, stops[stop]);
        offset * offset
    };
    // Offsets on a flat map find a good way through; its exact cost then rules
    // out most of the line for every stop without measuring it. Only a way that
    // costs more than that needs the whole line.
    let flat = |stop: usize, [lon, lat]: [f64; 2]| {
        let (x, y) = ((lon - stops[stop][0]) * scales[stop], lat - stops[stop][1]);
        x * x + y * y
    };
    let (_, guess) = along.align(stops, &scales, flat, |_, _| 0., f64::INFINITY);
    let bound = along.cost(stops, &scales, exact, &guess);
    let cosines: Vec<f64> = line.iter().map(cosine).collect();
    let least = |stop: usize, segment: usize| {
        let product = scales[stop] * cosines[segment].min(cosines[segment + 1]);
        least_offset(stops[stop], line[segment], line[segment + 1], product)
    };
    let (cost, mut chosen) = along.align(stops, &scales, exact, least, bound);
    if cost > bound {
        chosen = along
            .align(stops, &scales, exact, |_, _| 0., f64::INFINITY)
            .1;
    }
    let mut reached = 0f64;
    let shares = (0..stops.len())
        .map(|i| {
            let start = distances[chosen[i]];
            reached = reached.max(along.place(stops[i], scales[i], chosen[i], start).0);
            reached / total
        })
        .collect();
    (total, shares)
}

const RADIAN: f64 = std::f64::consts::PI / 180.;
/// The cosine of a point's latitude.
fn cosine(point: &[f64; 2]) -> f64 {
    cos(point[1] * std::f64::consts::PI / 180.)
}

/// No point between two others is nearer to a stop than this, in square
/// kilometers. `cosines` is at most the product of the latitudes' cosines.
fn least_offset(stop: [f64; 2], from: [f64; 2], to: [f64; 2], cosines: f64) -> f64 {
    // sin(x / 2) is at least this for the x used here, up to pi.
    let half_sine = |x: f64| x / 2. * (1. - x * x / 24.);
    let apart = |axis: usize| {
        let (low, high) = (from[axis].min(to[axis]), from[axis].max(to[axis]));
        let far = (stop[axis] - low).abs().max((high - stop[axis]).abs()) * RADIAN;
        // Beyond half the globe the other way around is shorter.
        if far > 3. {
            return 0.;
        }
        half_sine((low - stop[axis]).max(stop[axis] - high).max(0.) * RADIAN)
    };
    let (lon, lat) = (apart(0), apart(1));
    // A chord is shorter than its arc; a millimeter covers the rounding.
    let offset = 2. * 6371.0088 * (lat * lat + cosines.max(0.) * lon * lon).sqrt();
    let offset = (offset * (1. - 1e-9) - 1e-6).max(0.);
    offset * offset
}

/// A line and the distance from its start to each of its points.
struct Line<'a> {
    line: &'a [[f64; 2]],
    distances: &'a [f64],
}
impl Line<'_> {
    /// Distance along the line and position of a stop put on a segment, not
    /// before the distance `minimum`.
    fn place(&self, stop: [f64; 2], scale: f64, segment: usize, minimum: f64) -> (f64, [f64; 2]) {
        let (from, to) = (self.line[segment], self.line[segment + 1]);
        let (dx, dy) = ((to[0] - from[0]) * scale, to[1] - from[1]);
        let squared = dx * dx + dy * dy;
        let start = self.distances[segment];
        let length = self.distances[segment + 1] - start;
        let least = if length > 0. {
            ((minimum - start) / length).max(0.)
        } else {
            0.
        };
        let ratio = if squared > 0. {
            ((stop[0] - from[0]) * scale * dx + (stop[1] - from[1]) * dy) / squared
        } else {
            0.
        };
        let ratio = least.max(ratio.min(1.));
        let place = [
            from[0] + (to[0] - from[0]) * ratio,
            from[1] + (to[1] - from[1]) * ratio,
        ];
        (start + length * ratio, place)
    }

    /// The segment of every stop on the way of least cost, and that cost.
    /// `least` is a lower limit of a stop's cost on a segment. A way that costs
    /// more than `bound` may be missed; the cost returned then exceeds it too.
    fn align(
        &self,
        stops: &[[f64; 2]],
        scales: &[f64],
        cost: impl Fn(usize, [f64; 2]) -> f64,
        least: impl Fn(usize, usize) -> f64,
        bound: f64,
    ) -> (f64, Vec<usize>) {
        const NONE: u32 = u32::MAX;
        let segments = self.line.len() - 1;
        // Distance along the line and least cost so far, by segment.
        let mut previous = vec![[0., f64::INFINITY]; segments];
        let mut current = previous.clone();
        let mut parents = vec![NONE; stops.len() * segments];
        for (index, (&stop, &scale)) in stops.iter().zip(scales).enumerate() {
            let parents = &mut parents[index * segments..][..segments];
            let mut prefix = None;
            for segment in 0..segments {
                current[segment] = [0., f64::INFINITY];
                if segment > 0
                    && prefix.is_none_or(|p: usize| previous[segment - 1][1] < previous[p][1])
                {
                    prefix = Some(segment - 1);
                }
                let [before, reached] = previous[segment];
                let earlier = prefix.map_or(f64::INFINITY, |p| previous[p][1]);
                let so_far = if index == 0 { 0. } else { earlier.min(reached) };
                if so_far == f64::INFINITY || so_far + least(index, segment) > bound {
                    continue;
                }
                let (along, place) = self.place(stop, scale, segment, self.distances[segment]);
                let here = cost(index, place);
                current[segment][0] = along;
                if index == 0 {
                    current[segment][1] = here;
                    continue;
                }
                if let Some(prefix) = prefix {
                    current[segment][1] = earlier + here;
                    parents[segment] = prefix as u32;
                }
                let (along, here) = if along >= before {
                    (along, here)
                } else {
                    let (along, place) = self.place(stop, scale, segment, before);
                    (along, cost(index, place))
                };
                let continued = reached + here;
                if continued < current[segment][1] {
                    current[segment] = [along, continued];
                    parents[segment] = segment as u32;
                }
            }
            std::mem::swap(&mut previous, &mut current);
        }
        let mut segment = 0;
        for index in 1..segments {
            if previous[index][1] < previous[segment][1] {
                segment = index;
            }
        }
        let cost = previous[segment][1];
        let mut chosen = vec![0; stops.len()];
        if cost < f64::INFINITY {
            for index in (0..stops.len()).rev() {
                chosen[index] = segment;
                segment = parents[index * segments + segment] as usize;
            }
        }
        (cost, chosen)
    }

    /// What it costs to have the stops on these segments.
    fn cost(
        &self,
        stops: &[[f64; 2]],
        scales: &[f64],
        cost: impl Fn(usize, [f64; 2]) -> f64,
        chosen: &[usize],
    ) -> f64 {
        let mut sum = 0.;
        let mut last = (usize::MAX, 0.);
        for (index, &segment) in chosen.iter().enumerate() {
            let (stop, scale) = (stops[index], scales[index]);
            let (mut along, mut place) = self.place(stop, scale, segment, self.distances[segment]);
            if last.0 == segment && along < last.1 {
                (along, place) = self.place(stop, scale, segment, last.1);
            }
            sum += cost(index, place);
            last = (segment, along);
        }
        sum
    }
}

/// The points of a line as `[scale, longitude, latitude, step, step, …]`: whole
/// numbers of 1/scale degree, each step from the point before, or with a scale
/// of zero the degrees themselves where whole numbers cannot give them back
/// exactly.
fn line_steps(line: &[[f64; 2]]) -> Value {
    let whole = |scale: f64| {
        let mut before = [0i64; 2];
        let mut steps = vec![scale as i64];
        for point in line {
            for axis in 0..2 {
                let at = (point[axis] * scale).round() as i64;
                if (at as f64 / scale).to_bits() != point[axis].to_bits() {
                    return None;
                }
                steps.push(at - before[axis]);
                before[axis] = at;
            }
        }
        Some(json!(steps))
    };
    [1e5, 1e6, 1e7]
        .into_iter()
        .find_map(whole)
        .unwrap_or_else(|| {
            json!(
                std::iter::once(0.)
                    .chain(line.iter().flatten().copied())
                    .collect::<Vec<_>>()
            )
        })
}

/// A number as `Number(value)` reads it.
fn number(cell: ValueRef) -> f64 {
    match cell {
        ValueRef::Null => 0.,
        ValueRef::Integer(v) => v as f64,
        ValueRef::Real(v) => v,
        ValueRef::Text(v) => match std::str::from_utf8(v).map(str::trim) {
            Ok("") => 0.,
            Ok(text) => text.parse().unwrap_or(f64::NAN),
            Err(_) => f64::NAN,
        },
        ValueRef::Blob(_) => f64::NAN,
    }
}
fn on_earth(point: &[f64; 2]) -> bool {
    (-180. ..=180.).contains(&point[0]) && (-90. ..=90.).contains(&point[1])
}
/// The usable points of a published shape, none with fewer than two.
fn shape_line(statement: &mut CachedStatement, shape: &str) -> Result<Vec<[f64; 2]>, String> {
    let mut rows = statement.query([shape]).map_err(message)?;
    let mut line = vec![];
    while let Some(row) = rows.next().map_err(message)? {
        let point = [0, 1].map(|i| row.get_ref(i).map_or(f64::NAN, number));
        if on_earth(&point) {
            line.push(point);
        }
    }
    if line.len() < 2 {
        line.clear();
    }
    Ok(line)
}
fn place(record: &Value) -> [f64; 2] {
    [3, 2].map(|i| match &record[i] {
        Value::Null => 0.,
        Value::Number(v) => v.as_f64().unwrap_or(f64::NAN),
        Value::String(v) => number(ValueRef::Text(v.as_bytes())),
        _ => f64::NAN,
    })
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

fn open(store: &str) -> Result<Connection, String> {
    let db = vigo_format::open_reader(store).map_err(message)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(message)?;
    db.execute_batch("PRAGMA mmap_size=1073741824; BEGIN")
        .map_err(message)?;
    Ok(db)
}

/// One JSON array of the routes' patterns, in the order asked.
pub fn read(
    store: &str,
    routes: &[String],
    services: &HashSet<String>,
    with_ids: bool,
) -> Result<String, String> {
    let read = |db: &mut Result<Connection, String>, route: &String| {
        route_patterns(
            db.as_ref().map_err(String::clone)?,
            route,
            services,
            with_ids,
        )
    };
    let routes: Vec<String> = match routes {
        [route] => vec![read(&mut open(store), route)?],
        _ => routes
            .par_iter()
            .with_max_len(4)
            .map_init(|| open(store), read)
            .collect::<Result<_, _>>()?,
    };
    Ok(format!("[{}]", routes.join(",")))
}

fn route_patterns(
    db: &Connection,
    route: &str,
    services: &HashSet<String>,
    with_ids: bool,
) -> Result<String, String> {
    let mut compact = Trips::open(db).map_err(message)?;
    let mut known = HashMap::new();
    let mut connections = db.prepare_cached(CALLS).map_err(message)?;
    let mut templates = exists(db, "headway_connections")?
        .then(|| db.prepare_cached(&CALLS.replace("connections", "headway_connections")))
        .transpose()
        .map_err(message)?;
    let windows = match templates {
        Some(_) => headways(db, route)?,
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
            match &mut compact {
                Some(trips) => stops.read_compact(trips, &mut known, id, &mut calls)?,
                None => stops.read(&mut connections, id, &mut calls)?,
            }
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
    let mut shapes = db
        .prepare_cached("SELECT lon, lat FROM shape_points WHERE shape_id=? ORDER BY sequence")
        .map_err(message)?;
    let mut lines = HashMap::new();
    for pattern in &patterns {
        if let Some(shape) = &pattern.shape
            && let Entry::Vacant(line) = lines.entry(shape.clone())
        {
            line.insert(shape_line(&mut shapes, shape)?);
        }
    }
    let patterns: Vec<_> = patterns
        .into_iter()
        .map(|mut p| {
            // Without a usable shape the stops themselves are the line.
            let places: Vec<_> = p.path.iter().map(|&s| place(&stops.rows[s as usize].record)).collect();
            let line = p.shape.as_ref().map_or(&[][..], |shape| &lines[shape]);
            let (line_km, progress) = if line.is_empty() {
                let line: Vec<_> = places.iter().copied().filter(on_earth).collect();
                progress(&line, &places)
            } else {
                progress(line, &places)
            };
            json!({"directionId":p.direction,"shapeId":p.shape,"lineKm":line_km,"progress":progress,
                "calls":p.calls.iter().map(|c| [c.from, c.to]).collect::<Vec<_>>(),
                "pairSeconds":p.seconds.iter_mut().map(|s| middle(s)).collect::<Vec<_>>(),
                "services":p.services,"trips":p.trips,"tripIds":p.ids,"windows":p.windows,"active":p.active})
        })
        .collect();
    let stops: Vec<_> = stops.rows.into_iter().map(|s| s.record).collect();
    let shapes: HashMap<_, _> = lines
        .iter()
        .filter(|(_, line)| !line.is_empty())
        .map(|(shape, line)| (shape, line_steps(line)))
        .collect();
    serde_json::to_string(
        &json!({"scanned":scanned,"stops":stops,"patterns":patterns,"shapes":shapes}),
    )
    .map_err(message)
}

#[cfg(feature = "node")]
pub mod node {
    use napi::bindgen_prelude::*;
    use napi_derive::napi;
    #[napi]
    pub fn route_patterns(
        path: String,
        routes: Vec<String>,
        services: Vec<String>,
        trip_ids: bool,
    ) -> Result<String> {
        super::read(&path, &routes, &services.into_iter().collect(), trip_ids)
            .map_err(|e| Error::new(Status::GenericFailure, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_whole_steps_only_when_they_give_it_back_exactly() {
        let line = [[-71.074107, 42.426565], [-71.0741, 42.4266]];
        assert_eq!(
            line_steps(&line),
            json!([1_000_000, -71074107, 42426565, 7, 35])
        );
        assert_eq!(
            line_steps(&[[-0.1, 51.5]]),
            json!([100_000, -10000, 5150000])
        );
        let fine = [[-71.07410712345, 42.0], [1. / 3., 2.]];
        assert_eq!(
            line_steps(&fine),
            json!([0., fine[0][0], 42.0, fine[1][0], 2.0])
        );
        // -0.0 is not the whole number 0.
        assert_eq!(line_steps(&[[-0.0, 1.]])[0], json!(0.));
    }

    #[test]
    fn stops_follow_the_line_and_never_go_back() {
        let line = [[0., 0.], [1., 0.], [1., 1.], [0., 1.], [0., 0.]];
        let (length, shares) = progress(&line, &[[0., 0.], [1., 0.5], [0., 0.9], [0., 0.]]);
        assert!(length > 400.);
        assert_eq!((shares[0], shares[3]), (0., 1.));
        assert!((shares[1] - 0.375).abs() < 1e-3 && (shares[2] - 0.775).abs() < 1e-3);
        // A line that turns back on itself and stops off it: ruling segments out
        // changes nothing, and no segment is nearer than its lower limit.
        let mut seed = 7u64;
        let mut random = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as f64 / (1u64 << 31) as f64
        };
        for round in 0..200 {
            let spread = [0.001, 0.05, 2., 170.][round % 4];
            let mut point = || [random() * spread * 2. - spread, (random() - 0.5) * spread];
            let line: Vec<_> = (0..12).map(|_| point()).collect();
            let stops: Vec<_> = (0..7).map(|_| point()).collect();
            let (total, shares) = progress(&line, &stops);
            let mut distances = vec![0.];
            for pair in line.windows(2) {
                let length = haversine_km(pair[0][0], pair[0][1], pair[1][0], pair[1][1]);
                distances.push(distances[distances.len() - 1] + length);
            }
            let along = Line {
                line: &line,
                distances: &distances,
            };
            let scales: Vec<f64> = stops.iter().map(cosine).collect();
            let cost = |stop: usize, place: [f64; 2]| {
                haversine_km(place[0], place[1], stops[stop][0], stops[stop][1]).powi(2)
            };
            let (_, chosen) = along.align(&stops, &scales, cost, |_, _| 0., f64::INFINITY);
            let mut reached = 0f64;
            for (i, &segment) in chosen.iter().enumerate() {
                let start = distances[segment];
                reached = reached.max(along.place(stops[i], scales[i], segment, start).0);
                assert_eq!(shares[i].to_bits(), (reached / total).to_bits());
                for other in 0..11 {
                    let (from, to) = (line[other], line[other + 1]);
                    let product = scales[i] * cosine(&from).min(cosine(&to));
                    let least = least_offset(stops[i], from, to, product);
                    for step in 0..=8 {
                        let ratio = f64::from(step) / 8.;
                        let place = [0, 1].map(|axis| from[axis] + (to[axis] - from[axis]) * ratio);
                        assert!(cost(i, place) >= least);
                    }
                }
            }
        }
        // Without a line the stops are spread evenly.
        assert_eq!(
            progress(&[], &[[0., 0.], [1., 1.], [2., 2.]]),
            (0., vec![0., 0.5, 1.])
        );
    }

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
            CREATE TABLE shape_points(shape_id TEXT,lat REAL,lon REAL,sequence INTEGER,PRIMARY KEY(shape_id,sequence)) WITHOUT ROWID;
            CREATE TABLE connections(departure INTEGER,arrival INTEGER,trip_id TEXT,route_id TEXT,service_id TEXT,direction_id TEXT,from_stop_id TEXT,to_stop_id TEXT,stop_sequence INTEGER,PRIMARY KEY(trip_id,stop_sequence)) WITHOUT ROWID;
            INSERT INTO stops VALUES('A','a',1,1,NULL,0,NULL),('B','b',1,2,'P',0,'2'),('C','',1,3,NULL,NULL,NULL);
            INSERT INTO trips VALUES('t1','R','S','0'),('t2','R','S','0'),('t3','R','W','0'),('t4','R','S','0'),('t5','R','S','0'),('u','Q','S','0');
            WITH calls(departure,arrival,trip_id,from_stop_id,to_stop_id,stop_sequence) AS (VALUES
              (0,60,'t1','A','B',1),(70,100,'t1','B','C',2),
              (600,700,'t2','A','B',1),(700,790,'t2','B','C',5),
              (900,980,'t3','A','B',1),(980,1000,'t3','B','C',2),
              (0,60,'t4','A','B',1),(60,90,'t4','C','A',2),
              (0,60,'t5','A','gone',1))
            INSERT INTO connections SELECT departure,arrival,trip_id,route_id,service_id,direction_id,from_stop_id,to_stop_id,stop_sequence FROM calls JOIN trips USING(trip_id);",
        )
        .unwrap();
        let active = HashSet::from(["S".to_owned()]);
        let result = read(file.to_str().unwrap(), &["R".into()], &active, true).unwrap();
        // A compact store gives the same patterns.
        assert!(vigo_format::departures::compact(&db).unwrap());
        assert_eq!(
            read(file.to_str().unwrap(), &["R".into()], &active, true).unwrap(),
            result
        );
        drop(db);
        std::fs::remove_file(&file).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let v = &v[0];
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
