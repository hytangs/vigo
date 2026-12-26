//! Read-only City overview construction. SQLite traversal and geometry remain
//! on the libuv pool for Studio; no new prepared-data tables are required.
#[path = "network_overview_sql.rs"]
mod sql;
use crate::decimal_rounding::rounded;
use rusqlite::{Connection, Params, types::ValueRef};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;
const MAX_ROWS: usize = 1_000_000;
const MAX_COORDINATES: usize = 4_000_000;
fn rows(db: &Connection, sql: &str, params: impl Params) -> Result<Vec<Value>, String> {
    let mut statement = db.prepare_cached(sql).map_err(|e| e.to_string())?;
    let mut rows = statement.query(params).map_err(|e| e.to_string())?;
    let mut output = vec![];
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        if output.len() >= MAX_ROWS {
            return Err("City overview exceeds the row budget".into());
        }
        let mut fields = Map::new();
        for i in 0..row.as_ref().column_count() {
            let value = match row.get_ref(i).map_err(|e| e.to_string())? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(v) => json!(v),
                ValueRef::Real(v) => json!(v),
                ValueRef::Text(v) => {
                    Value::String(std::str::from_utf8(v).map_err(|e| e.to_string())?.into())
                }
                ValueRef::Blob(_) => return Err("Unexpected binary value in City overview".into()),
            };
            fields.insert(
                row.as_ref()
                    .column_name(i)
                    .map_err(|e| e.to_string())?
                    .into(),
                value,
            );
        }
        output.push(Value::Object(fields));
    }
    Ok(output)
}
/// One trip's service day and the ends of its published calls.
struct Trip {
    id: Box<str>,
    route: u32,
    service: u32,
    first: i64,
    last: i64,
    /// The most calls its first and last sequence numbers leave room for; 0
    /// for a trip without published calls.
    room: i64,
}

fn read_trips(db: &Connection, routes: &[&str]) -> Result<Vec<Trip>, String> {
    let fail = |e: rusqlite::Error| e.to_string();
    let shown: HashMap<_, _> = routes
        .iter()
        .zip(0_u32..)
        .map(|(&id, at)| (id, at))
        .collect();
    let mut services = HashMap::<String, u32>::new();
    let mut trips = vec![];
    // The table itself, not its route index: nearly every trip is shown.
    let mut statement = db
        .prepare("SELECT trip_id, route_id, service_id FROM trips NOT INDEXED")
        .map_err(fail)?;
    let mut rows = statement.query([]).map_err(fail)?;
    while let Some(row) = rows.next().map_err(fail)? {
        let text = |i| {
            let cell = row.get_ref(i).map_err(fail)?;
            cell.as_str().map_err(|e| e.to_string())
        };
        let Some(&route) = shown.get(text(1)?) else {
            continue;
        };
        let day = text(2)?;
        let next = services.len() as u32;
        let service = match services.get(day) {
            Some(&known) => known,
            None => *services.entry(day.into()).or_insert(next),
        };
        trips.push(Trip {
            id: text(0)?.into(),
            route,
            service,
            first: 0,
            last: 0,
            room: 0,
        });
    }
    // Searching in the timetable's order revisits pages already in memory.
    trips.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(trips)
}

/// Decoding all of a trip's calls costs far more than finding its two ends.
fn read_ends(db: &Connection, trips: &mut [Trip]) -> Result<(), String> {
    let fail = |e: rusqlite::Error| e.to_string();
    let mut first = db.prepare(sql::FIRST_CALL).map_err(fail)?;
    let mut last = db.prepare(sql::LAST_CALL).map_err(fail)?;
    for trip in trips {
        let end = |statement: &mut rusqlite::Statement| {
            let mut rows = statement.query([&*trip.id]).map_err(fail)?;
            match rows.next().map_err(fail)? {
                Some(row) => Ok(Some((
                    row.get::<_, i64>(0).map_err(fail)?,
                    row.get::<_, i64>(1).map_err(fail)?,
                ))),
                None => Ok::<_, String>(None),
            }
        };
        if let (Some((departure, low)), Some((arrival, high))) = (end(&mut first)?, end(&mut last)?)
        {
            (trip.first, trip.last) = (departure, arrival);
            trip.room = high.saturating_sub(low).saturating_add(1);
        }
    }
    Ok(())
}

/// Service statistics over a route's trips, sorted by service day.
fn service_stats(trips: &[Trip]) -> Value {
    let (mut first, mut last) = (None::<i64>, None::<i64>);
    let (mut runtime, mut count, mut span, mut gaps) = (0, 0, 0, 0);
    for day in trips.chunk_by(|a, b| a.service == b.service) {
        let day = || day.iter().filter(|t| t.room > 0);
        let n = day().count() as i64;
        let (Some(start), Some(latest)) =
            (day().map(|t| t.first).min(), day().map(|t| t.first).max())
        else {
            continue;
        };
        first = Some(first.map_or(start, |v| v.min(start)));
        last = last.max(day().map(|t| t.last).max());
        runtime += day().map(|t| (t.last - t.first).max(0)).sum::<i64>();
        count += n;
        span += latest - start;
        gaps += n - 1;
    }
    let some = |value: i64| (count > 0).then_some(value);
    json!({"first_departure":first,"last_arrival":last,"runtime_seconds":some(runtime),
        "trip_count":some(count),"headway_span_seconds":some(span),"headway_gap_count":some(gaps)})
}

/// The trip with the most calls, then one with a published shape, then the
/// first by identifier. A lexically early depot run or short turn must not
/// hide the rest of a line. Trips are counted in order of the calls they have
/// room for, until none left could be longer or win a tie.
fn representative(
    db: &Connection,
    trips: &mut [Trip],
    shapes: bool,
) -> Result<Option<Value>, String> {
    let fail = |e: rusqlite::Error| e.to_string();
    trips.sort_unstable_by(|a, b| b.room.cmp(&a.room).then_with(|| a.id.cmp(&b.id)));
    let mut count = db.prepare_cached(sql::CALL_COUNT).map_err(fail)?;
    let mut best: Option<(i64, bool, &str, Value)> = None;
    for trip in trips.iter() {
        if let Some((calls, shaped, id, _)) = &best {
            if trip.room < *calls {
                break;
            }
            if trip.room == *calls && (*shaped || !shapes) && *id < &*trip.id {
                continue;
            }
        }
        let calls: i64 = match trip.room {
            0 => 0,
            _ => count.query_row([&*trip.id], |r| r.get(0)).map_err(fail)?,
        };
        if best.as_ref().is_some_and(|b| calls < b.0) {
            continue;
        }
        let Some(row) = rows(db, sql::TRIP, [&*trip.id])?.into_iter().next() else {
            continue;
        };
        let shaped = !text(&row, "shape_id").is_empty();
        if best.as_ref().is_none_or(|(c, s, id, _)| {
            (calls, shaped, std::cmp::Reverse(&*trip.id)) > (*c, *s, std::cmp::Reverse(*id))
        }) {
            best = Some((calls, shaped, &trip.id, row));
        }
    }
    Ok(best.map(|b| b.3))
}

fn shape_points(db: &Connection, shape: &str) -> Result<Vec<[f64; 2]>, String> {
    let fail = |e: rusqlite::Error| e.to_string();
    let mut statement = db.prepare_cached(sql::SHAPE_POINTS).map_err(fail)?;
    let mut rows = statement.query([shape]).map_err(fail)?;
    let mut points = vec![];
    while let Some(row) = rows.next().map_err(fail)? {
        if points.len() >= MAX_ROWS {
            return Err("City overview exceeds the row budget".into());
        }
        let point = [row.get(0).map_err(fail)?, row.get(1).map_err(fail)?];
        if valid(&point) {
            points.push(point);
        }
    }
    Ok(points)
}

/// A route with its line written directly, without a JSON value per number.
struct Route<'a>(&'a Value, &'a [[f64; 2]]);
impl serde::Serialize for Route<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        for (key, value) in self.0.as_object().into_iter().flatten() {
            map.serialize_entry(key, value)?;
        }
        map.serialize_entry("coordinates", self.1)?;
        map.end()
    }
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Overview<'a> {
    routes: Vec<Route<'a>>,
    stops: &'a [Value],
    stop_pairs: [Value; 0],
    coverage: Value,
}

fn text<'a>(v: &'a Value, name: &str) -> &'a str {
    v[name].as_str().unwrap_or("")
}
fn number(v: &Value, name: &str, fallback: f64) -> f64 {
    match v.get(name) {
        None => fallback,
        Some(Value::Null) => 0.,
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                0.
            } else {
                s.parse().unwrap_or(fallback)
            }
        }
        Some(v) => v.as_f64().filter(|v| v.is_finite()).unwrap_or(fallback),
    }
}
fn stop(row: &Value, prefix: &str) -> Option<Value> {
    let lon = number(row, &format!("{prefix}_lon"), f64::NAN);
    let lat = number(row, &format!("{prefix}_lat"), f64::NAN);
    if !lon.is_finite() || !lat.is_finite() {
        return None;
    }
    let id = text(row, &format!("{prefix}_stop_id"));
    let name = text(row, &format!("{prefix}_name"));
    let mut s = json!({"id":id,"name":if name.is_empty(){id}else{name},"lon":lon,"lat":lat,"x":0,"y":0,"locationType":row.get(format!("{prefix}_location_type")).filter(|v|!v.is_null()).unwrap_or(&json!(0)),"routes":[],"tripCount":0,"transferScore":0});
    for (source, target) in [
        ("parent_station", "parentStationId"),
        ("platform_code", "platformCode"),
    ] {
        let value = text(row, &format!("{prefix}_{source}"));
        if !value.is_empty() {
            s[target] = json!(value);
        }
    }
    Some(s)
}
fn path(rows: &[Value]) -> Vec<Value> {
    let mut result = vec![];
    for (i, row) in rows.iter().enumerate() {
        if (i == 0 || row["from_stop_id"] != rows[i - 1]["to_stop_id"])
            && let Some(s) = stop(row, "from")
        {
            result.push(s);
        }
        if let Some(s) = stop(row, "to") {
            result.push(s);
        }
    }
    result
}
fn valid(p: &[f64; 2]) -> bool {
    p[0].is_finite()
        && p[1].is_finite()
        && (-180. ..=180.).contains(&p[0])
        && (-90. ..=90.).contains(&p[1])
}
fn distance(line: &[[f64; 2]]) -> f64 {
    line.windows(2)
        .map(|pair| vigo_route::geo::haversine_km(pair[0], pair[1]))
        .fold(0., |total, value| total + value)
}
pub fn read(store: &str, scope: &str) -> Result<String, String> {
    if scope.len() > 4096 {
        return Err("City overview source scope is too long".into());
    }
    let db = vigo_format::open_reader(store).map_err(|e| e.to_string())?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    db.execute_batch("PRAGMA mmap_size=1073741824; BEGIN")
        .map_err(|e| e.to_string())?;
    // Older Cities may not contain frequency templates. They describe stop
    // geometry, but their offset clocks are not published departures.
    let has_headways = !rows(
        &db,
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='headway_connections'",
        [],
    )?
    .is_empty();
    let headway_sql =
        sql::CONNECTIONS.replace("FROM connections AS", "FROM headway_connections AS");
    let trip_connections = |trip_id: &str| -> Result<(Vec<Value>, bool), String> {
        let scheduled = rows(&db, sql::CONNECTIONS, [trip_id])?;
        if scheduled.is_empty() && has_headways {
            Ok((rows(&db, &headway_sql, [trip_id])?, true))
        } else {
            Ok((scheduled, false))
        }
    };
    let current = rows(
        &db,
        "SELECT value FROM metadata WHERE key='routeServiceCatalogVersion'",
        [],
    )
    .ok()
    .and_then(|v| v.first().cloned())
    .and_then(|v| serde_json::from_str::<String>(text(&v, "value")).ok())
    .is_some_and(|v| v == "vigo.routing.route-services.v2");
    let services = if current {
        rows(&db, sql::SERVICES, [scope])?
    } else {
        rows(
            &db,
            sql::SERVICES_LEGACY,
            [
                scope,
                &format!("{scope}\u{1f}"),
                &format!("{scope}\u{1f}\u{ffff}"),
            ],
        )?
    };
    let total: f64 = services
        .iter()
        .map(|s| number(s, "trip_count", 0.))
        .fold(0., |total, value| total + value);
    let ids: Vec<_> = services
        .iter()
        .map(|s| text(s, "representative_route_id"))
        .collect();
    let mut trips = read_trips(&db, &ids)?;
    read_ends(&db, &mut trips)?;
    trips.sort_by_key(|t| (t.route, t.service));
    let has_shapes = !rows(&db, "SELECT 1 FROM trip_shapes LIMIT 1", [])?.is_empty();
    let mut shapes = HashMap::<String, Rc<[[f64; 2]]>>::new();
    let mut lines: Vec<Rc<[[f64; 2]]>> = vec![];
    let mut shape_total = 0;
    let mut stop_ids = HashMap::<String, usize>::new();
    let mut stops: Vec<Value> = vec![];
    let mut routes = vec![];
    let (mut scanned, mut geometry_count, mut shape_count, mut coordinates_count) = (0, 0, 0, 0);
    for (at, service) in services.iter().enumerate() {
        let id = text(service, "representative_route_id");
        let range = trips.partition_point(|t| (t.route as usize) < at)
            ..trips.partition_point(|t| t.route as usize <= at);
        let route_trips = &mut trips[range];
        let stats = &service_stats(route_trips);
        let Some(mut trip) = representative(&db, route_trips, has_shapes)? else {
            continue;
        };
        let (mut connections, mut frequency_template) = trip_connections(text(&trip, "trip_id"))?;
        let mut path_stops = path(&connections);
        if path_stops.len() < 2 {
            for candidate in rows(&db, sql::CANDIDATE_TRIPS, [id])? {
                if candidate["trip_id"] == trip["trip_id"] {
                    continue;
                }
                let (candidate_rows, candidate_frequency) =
                    trip_connections(text(&candidate, "trip_id"))?;
                let candidate_stops = path(&candidate_rows);
                if candidate_stops.len() < 2 {
                    continue;
                }
                trip = candidate;
                connections = candidate_rows;
                frequency_template = candidate_frequency;
                path_stops = candidate_stops;
                break;
            }
        }
        scanned += connections.len();
        let shape_id = text(&trip, "shape_id");
        if !shape_id.is_empty() && !shapes.contains_key(shape_id) {
            let points = shape_points(&db, shape_id)?;
            shape_total += points.len();
            if shape_total > MAX_COORDINATES {
                return Err("City overview exceeds the shape budget".into());
            }
            shapes.insert(shape_id.into(), points.into());
        }
        let shape = shapes.get(shape_id).filter(|p| p.len() >= 2);
        let coordinates = shape.cloned().unwrap_or_else(|| {
            path_stops
                .iter()
                .map(|p| [number(p, "lon", f64::NAN), number(p, "lat", f64::NAN)])
                .filter(valid)
                .collect()
        });
        coordinates_count += coordinates.len();
        if coordinates_count > MAX_COORDINATES {
            return Err("City overview exceeds the coordinate budget".into());
        }
        geometry_count += usize::from(coordinates.len() >= 2);
        shape_count += usize::from(shape.is_some());
        let first = connections
            .first()
            .map_or(f64::NAN, |r| number(r, "departure", f64::NAN));
        let last = connections
            .last()
            .map_or(f64::NAN, |r| number(r, "arrival", f64::NAN));
        let start = if frequency_template && stats["first_departure"].is_null() {
            f64::NAN
        } else {
            number(stats, "first_departure", first)
        };
        let end = if frequency_template && stats["last_arrival"].is_null() {
            f64::NAN
        } else {
            number(stats, "last_arrival", last)
        };
        let trip_count = number(service, "trip_count", 0.);
        let scheduled = number(stats, "trip_count", trip_count).max(1.);
        let runtime = number(stats, "runtime_seconds", 0.).max(0.);
        let average = if runtime > 0. {
            runtime / scheduled
        } else {
            (last - first).max(0.)
        };
        let gaps = number(stats, "headway_gap_count", 0.).max(0.);
        let headway = if gaps > 0. {
            (number(stats, "headway_span_seconds", 0.) / gaps / 60.)
                .round()
                .max(1.)
        } else {
            0.
        };
        let span = if start.is_finite() && end.is_finite() {
            (end - start).max(0.) / 3600.
        } else {
            0.
        };
        let km = distance(&coordinates);
        let short = text(service, "short_name");
        let long = text(service, "long_name");
        let mut route = json!({"id":id,"routeId":id,"patternId":id,"routeType":number(service,"route_type",3.),"shortName":if !short.is_empty(){short}else if !long.is_empty(){long}else{id},
            "color":service["color"],"tripCount":trip_count,"stopCount":path_stops.len(),"headwayMinutes":headway,"spanHours":rounded(span,2),"serviceHours":rounded(runtime/3600.,2),"serviceShare":if total>0.{trip_count/total}else{0.},
            "frequencyClass":if headway>0. && headway<=15.{"high"}else if headway>0. && headway<=30.{"medium"}else{"low"},"patternRank":routes.len()+1,"serviceVariantCount":number(service,"variant_count",1.).max(1.),
            "geometrySource":if shape.is_some(){"shape"}else{"stop_sequence"},"distanceKm":rounded(km,2),"scheduledSpeedKph":if average>0.{rounded(km/(average/3600.),1)}else{0.},
            "stopPairCount":path_stops.len().saturating_sub(1),"segmentCount":path_stops.len().saturating_sub(1),"status":"baseline","points":[],"stopIds":path_stops.iter().map(|s|&s["id"]).collect::<Vec<_>>(),
            "_display":[short,long,path_stops.first().map(|s|text(s,"name")).unwrap_or(""),path_stops.last().map(|s|text(s,"name")).unwrap_or("")]});
        if !trip["direction_id"].is_null() {
            route["directionId"] = trip["direction_id"].clone();
        }
        if shape.is_some() {
            route["shapeId"] = json!(shape_id);
        }
        if start.is_finite() {
            route["firstDepartureMinutes"] = json!(rounded(start / 60., 3));
        }
        if end.is_finite() {
            route["lastArrivalMinutes"] = json!(rounded(end / 60., 3));
        }
        routes.push(route);
        lines.push(coordinates);
        for source in path_stops {
            let sid = text(&source, "id");
            let index = *stop_ids.entry(sid.into()).or_insert_with(|| {
                stops.push(source.clone());
                stops.len() - 1
            });
            let stop = &mut stops[index];
            if !stop["routes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some(id))
            {
                stop["routes"].as_array_mut().unwrap().push(json!(id));
                stop["tripCount"] = json!(number(stop, "tripCount", 0.) + trip_count);
            }
        }
        if stops.len() > MAX_ROWS {
            return Err("City overview exceeds the stop budget".into());
        }
    }
    for stop in &mut stops {
        stop["transferScore"] = json!(
            (stop["routes"].as_array().unwrap().len() as f64 * 24.
                + number(stop, "tripCount", 0.).max(1.).log10() * 18.)
                .min(100.)
        );
    }
    let trips: f64 = routes
        .iter()
        .map(|r| number(r, "tripCount", 0.))
        .fold(0., |total, value| total + value);
    let mut coverage = json!({"rawRouteRows":services.len(),"publicRouteIdentities":routes.len(),"tripsIndexed":trips,"stopTimesScanned":scanned,"stopsIndexed":stops.len(),"stopPairsIndexed":0,"capped":false,"timetableDeferred":false,"previewStrategy":"sqlite-complete-service-atlas-v1","tripCountStrategy":"route-identity-catalog","routeGeometryIndexed":geometry_count,"routeGeometryComplete":geometry_count==routes.len(),"shapeGeometryIndexed":shape_count});
    if !scope.is_empty() {
        coverage["sourceScope"] = json!(scope);
    }
    serde_json::to_string(&Overview {
        routes: routes
            .iter()
            .zip(&lines)
            .map(|(r, l)| Route(r, l))
            .collect(),
        stops: &stops,
        stop_pairs: [],
        coverage,
    })
    .map_err(|e| e.to_string())
}
#[cfg(feature = "node")]
pub mod node {
    use napi::{Env, Task, bindgen_prelude::*};
    use napi_derive::napi;
    pub struct NetworkOverviewTask {
        path: String,
        scope: String,
    }
    #[napi]
    impl Task for NetworkOverviewTask {
        type Output = String;
        type JsValue = String;
        fn compute(&mut self) -> Result<String> {
            super::read(&self.path, &self.scope).map_err(|e| Error::new(Status::GenericFailure, e))
        }
        fn resolve(&mut self, _env: Env, output: String) -> Result<String> {
            Ok(output)
        }
    }
    #[napi]
    pub fn network_overview(path: String, scope: String) -> AsyncTask<NetworkOverviewTask> {
        AsyncTask::new(NetworkOverviewTask { path, scope })
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn missing_store_is_not_created() {
        let file = std::env::temp_dir().join(format!(
            "vigo-missing-overview-{}.sqlite",
            std::process::id()
        ));
        assert!(super::read(file.to_str().unwrap(), "").is_err());
        assert!(!file.exists());
    }
}
