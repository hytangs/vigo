//! Versioned public results. Routing structs and research witnesses are private
//! implementation details; only an explicit trace request exports them.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};

fn pick<'a>(v: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter()
        .find_map(|k| v.get(k).filter(|v| !v.is_null()))
        .unwrap_or(&Value::Null)
}
fn integer(v: &Value) -> Value {
    v.as_f64()
        .filter(|n| n.is_finite())
        .map_or(Value::Null, |n| json!(n.round() as i64))
}
fn seconds(v: &Value, sec: &[&str], min: &[&str]) -> Value {
    let n = pick(v, sec)
        .as_f64()
        .or_else(|| pick(v, min).as_f64().map(|n| n * 60.));
    n.map_or(Value::Null, |n| json!(n.round() as i64))
}
pub(crate) fn clock(seconds: &Value) -> Value {
    seconds.as_i64().map_or(Value::Null, |s| {
        // Service days stay below 100 hours; write their digits directly.
        if (0..100 * 3600).contains(&s) {
            let digits = [
                s / 36000,
                s / 3600 % 10,
                s % 3600 / 600,
                s % 600 / 60,
                s % 60 / 10,
                s % 10,
            ];
            let mut text = String::with_capacity(8);
            for (index, digit) in digits.into_iter().enumerate() {
                if index == 2 || index == 4 {
                    text.push(':');
                }
                text.push(char::from(b'0' + digit as u8));
            }
            return Value::String(text);
        }
        json!(format!(
            "{:02}:{:02}:{:02}",
            s / 3600,
            s % 3600 / 60,
            s % 60
        ))
    })
}
fn clean(v: &mut Value) {
    // JavaScript cannot distinguish 1200 from 1200.0. Publish the integral form
    // so every runtime writes the same bytes for the same value.
    if let Value::Number(n) = v
        && n.is_f64()
        && let Some(number) = n.as_f64()
        && number.fract() == 0.
        && number.abs() <= 9_007_199_254_740_991.
    {
        *v = json!(number as i64);
    }
    match v {
        Value::Number(n) if n.as_u64() == Some(u32::MAX as u64) => *v = Value::Null,
        Value::Array(a) => match values_per_task(a) {
            // Each value is cleaned on its own.
            Some(count) => drop(shared_across(a, 0, count, &|_, value| clean(value))),
            None => a.iter_mut().for_each(clean),
        },
        Value::Object(o) => o.values_mut().for_each(clean),
        _ => (),
    }
}

/// Results one endpoint-pool task handles.
pub(crate) const RESULTS_PER_TASK: usize = 64;

/// How many of `items` one endpoint-pool task handles: some results, which are
/// objects, or one row of them. The numbers and points within one result stay
/// with it. This decides only where work runs, never what it produces.
pub(crate) fn values_per_task(items: &[Value]) -> Option<usize> {
    fn first(items: &[Value]) -> Option<&Value> {
        items.iter().find(|item| !item.is_null())
    }
    let mut rows = items.iter().map_while(|item| match item {
        Value::Array(row) => Some(first(row)),
        Value::Null => Some(None),
        _ => None,
    });
    if first(items)?.is_object() {
        Some(RESULTS_PER_TASK)
    } else {
        rows.find_map(|result| result)?.is_object().then_some(1)
    }
}
pub fn identifier(v: &Value) -> Value {
    let Some(s) = v.as_str().filter(|s| !s.is_empty()) else {
        return Value::Null;
    };
    match s.split_once('\u{1f}') {
        Some((feed, id)) => json!({"feed":feed,"id":id}),
        None => json!({"feed":null,"id":s}),
    }
}
fn coordinate(v: &Value) -> bool {
    v.as_array()
        .is_some_and(|a| a.len() == 2 && a.iter().all(|x| x.as_f64().is_some_and(f64::is_finite)))
}
fn point(v: &Value) -> Value {
    let mut p = json!({});
    if v["stop"].is_object() {
        p["stop"] = v["stop"].clone();
    }
    if v.is_string() {
        p["stop"] = identifier(v);
    }
    if let Some(s) = v.get("stopId") {
        p["stop"] = identifier(s);
    }
    // Requests name a free endpoint with the documented `label`.
    if let Some(name) = ["name", "label"]
        .iter()
        .find_map(|k| v.get(*k).filter(|x| !x.is_null()))
    {
        p["name"] = name.clone();
    }
    if coordinate(&v["coordinate"]) {
        p["coordinate"] = v["coordinate"].clone();
    } else if coordinate(v) {
        p["coordinate"] = v.clone();
    }
    p
}
/// `point` for a raw value the caller owns and no longer reads: the stop,
/// name and coordinate move out instead of being copied.
fn point_take(v: &mut Value) -> Value {
    if !v.is_object() {
        return point(v);
    }
    let mut p = json!({});
    if let Some(stop) = v.get_mut("stop").filter(|stop| stop.is_object()) {
        p["stop"] = stop.take();
    }
    if let Some(s) = v.get("stopId") {
        p["stop"] = identifier(s);
    }
    for key in ["name", "label"] {
        if let Some(name) = v.get_mut(key).filter(|x| !x.is_null()) {
            p["name"] = name.take();
            break;
        }
    }
    if coordinate(&v["coordinate"]) {
        p["coordinate"] = v["coordinate"].take();
    }
    p
}
fn endpoint(leg: &mut Value, side: &str) -> Value {
    let mut p = match leg.get_mut(side) {
        Some(value) => point_take(value),
        None => point(&Value::Null),
    };
    let id = &leg[format!("{side}StopId")];
    if !id.is_null() {
        p["stop"] = identifier(id);
    }
    if let Some(name) = leg.get(format!("{side}Name")) {
        p["name"] = name.clone();
    }
    p
}
fn leg(v: &mut Value, view: JourneyView) -> Value {
    if let Some(ride) = view.shared_ride(v) {
        return ride.outline.clone();
    }
    let geometry = view.geometry;
    let raw_kind = pick(v, &["kind", "type"]).as_str().unwrap_or("walk");
    let kind = if raw_kind == "ride" {
        "transit".to_owned()
    } else {
        raw_kind.to_owned()
    };
    let kind = kind.as_str();
    let departure = seconds(v, &["departure"], &["departureMinutes", "startMinutes"]);
    let arrival = seconds(v, &["arrival"], &["arrivalMinutes", "endMinutes"]);
    let from = endpoint(v, "from");
    let to = endpoint(v, "to");
    let mut out = json!({"type":kind,
        "departureTime":clock(&departure),"arrivalTime":clock(&arrival),
        "durationSeconds":seconds(v,&[],&["durationMinutes"])});
    out["from"] = from;
    out["to"] = to;
    if let (Some(a), Some(b)) = (departure.as_i64(), arrival.as_i64()) {
        out["durationSeconds"] = json!(b - a);
    }
    if let Some(d) = v["distanceMeters"]
        .as_f64()
        .or_else(|| v["distanceKm"].as_f64().map(|d| d * 1000.))
    {
        out["distanceMeters"] = json!(d.round() as i64);
    }
    let source = v["geometrySource"].as_str().unwrap_or("unknown").to_owned();
    let source = source.as_str();
    let street = if v["streetSegmentVerified"] == true || v["streetPathVerified"] == true {
        "verified"
    } else {
        "unverified"
    };
    if kind == "transit" {
        out["route"] = json!({"id":identifier(&v["routeId"]),
            "name":pick(&v["route"], &["shortName","longName"]),
            "color":pick(&v["route"], &["color"]),"type":pick(&v["route"], &["type"])});
        for (dst, src) in [
            ("name", "routeShortName"),
            ("color", "routeColor"),
            ("type", "routeType"),
        ] {
            if out["route"][dst].is_null() {
                out["route"][dst] = v[src].clone();
            }
        }
        if out["route"]["name"] == "" {
            out["route"]["name"] = v["route"]["longName"].clone();
        }
        out["trip"] = identifier(&v["tripId"]);
        out["service"] = identifier(&v["serviceId"]);
        out["serviceDate"] = v["serviceDate"].clone();
        out["directionId"] = v["directionId"].clone();
        out["headsign"] = v["headsign"].clone();
        if let Some(seconds) = v.get("inSeatSeconds") {
            out["continuation"] = json!({"type":"stay_aboard", "durationSeconds":seconds});
        }
        out["tripShortName"] = v["tripShortName"].clone();
        out["route"]["shortName"] = pick(&v["route"], &["shortName"]).clone();
        out["route"]["longName"] = pick(&v["route"], &["longName"]).clone();
        if let Some(stops) = v.get_mut("intermediateStops").and_then(Value::as_array_mut) {
            out["intermediateStops"] = Value::Array(
                stops
                    .iter_mut()
                    .map(|s| {
                        let mut stop = point_take(s);
                        stop["arrivalTime"] = clock(&integer(&s["arrival"]));
                        stop["departureTime"] = clock(&integer(&s["departure"]));
                        stop
                    })
                    .collect::<Vec<_>>(),
            );
        }
        // Realtime predictions replace the source times of the whole ride.
        let schedule = if !v["flexEstimate"].is_null() {
            if v["flexEstimate"]["assumption"] == "published_timetable" {
                "timetable"
            } else {
                "flex_estimate"
            }
        } else if v["realtimeTrip"] == true {
            "realtime"
        } else if v["sourceEqualTime"] == true
            || v["bridgedUntimedGapCount"].as_f64().unwrap_or(0.) > 0.
        {
            "source_time_limitations"
        } else {
            "timetable"
        };
        out["quality"] = json!({"geometry":source,"schedule":schedule});
        if let Some(estimate) = v.get("flexEstimate") {
            out["quality"]["flex"] = estimate.clone();
        }
        if let Some(fare) = v.get("fare") {
            out["fare"] = fare.clone();
        }
        if let Some(alerts) = v.get("alerts") {
            out["alerts"] = alerts.clone();
        }
    } else {
        out["quality"] = json!({"streetGeometry":street,"geometrySource":source});
        if !v["stationAccessStatus"].is_null() {
            out["quality"]["stationPath"] = json!(if v["stationAccessStatus"] == "source_path" {
                "source_path"
            } else {
                "inferred"
            });
        }
        let estimated_station_time = v["transferSource"] == "gtfs_pathway_estimated"
            || [
                &v["stationPathSources"],
                &v["accessCost"]["station"]["sources"],
            ]
            .iter()
            .any(|sources| {
                sources.as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|source| source == "gtfs_pathway_estimated")
                })
            });
        if estimated_station_time {
            out["quality"]["stationTime"] = json!("estimated");
        }
        if v["accessCost"].is_object() {
            let mut components = vec![];
            for part in ["street", "station"] {
                let c = &v["accessCost"][part];
                if c.is_object() {
                    let mut component = json!({"type":part,"durationSeconds":integer(&c["seconds"]),
                        "distanceMeters":c["distanceKm"].as_f64().map(|d|(d*1000.).round() as i64)});
                    if let Some(a) = c["sources"].as_array() {
                        let mut sources = a.clone();
                        sources.sort_by_key(Value::to_string);
                        sources.dedup();
                        component["sources"] = json!(sources);
                    }
                    components.push(component);
                }
            }
            out["components"] = Value::Array(components);
        }
    }
    // The straight hop between a free coordinate and its street attachment.
    // Runtimes supply only its points; sub-micrometer gaps are rounding noise.
    if let Some(points) = v["endpointConnector"]["coordinates"]
        .as_array()
        .filter(|a| a.len() == 2 && a.iter().all(coordinate))
    {
        let point = |p: &Value| [p[0].as_f64().unwrap(), p[1].as_f64().unwrap()];
        let (a, b) = (point(&points[0]), point(&points[1]));
        if (a[0] - b[0]).abs() >= 1e-10 || (a[1] - b[1]).abs() >= 1e-10 {
            let mut connector = json!({"source":"coordinate-snap","streetPathVerified":false,
                "distanceKm":vigo_route::geo::haversine_km(a, b)});
            if geometry {
                connector["coordinates"] = json!([a, b]);
            }
            out["endpointConnector"] = connector;
        }
    }
    // Missing station-node coordinates are valid source data, but not valid
    // GeoJSON. Do not bridge missing vertices or invent an interior path.
    if geometry
        && v["coordinates"]
            .as_array()
            .is_some_and(|a| a.len() >= 2 && a.iter().all(coordinate))
    {
        let mut line = json!({"type":"LineString"});
        line["coordinates"] = v["coordinates"].take();
        out["geometry"] = line;
    }
    out
}
/// Numbers a leg that stands for one of the rides its Matrix shares.
pub(crate) const SHARED_RIDE: &str = "\u{0}ride";

/// A public ride that many journeys of a Matrix take. While a journey is put
/// together it holds only the outline, and its text takes the ride's whole.
struct SharedRide {
    ride: Value,
    outline: Value,
    text: Vec<u8>,
}
impl SharedRide {
    fn new(number: usize, raw: &mut Value, view: JourneyView) -> Self {
        let mut ride = leg(raw, view);
        clean(&mut ride);
        let mut outline = json!({"type":ride["type"],"durationSeconds":ride["durationSeconds"]});
        if let Some(continuation) = ride.get("continuation") {
            outline["continuation"] = continuation.clone();
        }
        outline[SHARED_RIDE] = json!(number);
        let text = serde_json::to_vec(&ride).expect("JSON values serialize");
        Self {
            ride,
            outline,
            text,
        }
    }
}

/// The journeys of a Matrix as compact JSON: a row for each origin, a cell for
/// each destination. The same bytes as its journeys would serialize to.
#[cfg_attr(feature = "node", allow(dead_code))]
pub(crate) struct WrittenJourneys(Vec<Vec<Vec<u8>>>);
#[cfg_attr(feature = "node", allow(dead_code))]
impl WrittenJourneys {
    fn new(rows: &mut [Value], query: &Value, date: &Value, view: JourneyView) -> Self {
        let rows = rows.iter_mut().enumerate().map(|(i, row)| {
            let origin = &query["origins"][i];
            let cells = row.as_array_mut().map_or(&mut [][..], |cells| cells);
            shared_across(cells, 0, RESULTS_PER_TASK, &|j, cell| {
                write_journey(cell, origin, &query["destinations"][j], date, view)
            })
        });
        Self(rows.collect())
    }

    /// Write `"journeys":` and its value.
    pub(crate) fn write(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(b"\"journeys\":[")?;
        for (i, row) in self.0.iter().enumerate() {
            out.write_all(if i > 0 { b",[" } else { b"[" })?;
            for (j, cell) in row.iter().enumerate() {
                if j > 0 {
                    out.write_all(b",")?;
                }
                out.write_all(cell)?;
            }
            out.write_all(b"]")?;
        }
        out.write_all(b"]")
    }
}
fn write_journey(
    cell: &mut Value,
    origin: &Value,
    destination: &Value,
    date: &Value,
    view: JourneyView,
) -> Vec<u8> {
    let mut journey = journey(cell, view);
    if let Some(legs) = journey.get_mut("legs").and_then(Value::as_array_mut)
        && !legs.is_empty()
    {
        // The journey's own ends may name these rides' stops differently.
        for index in [0, legs.len() - 1] {
            if let Some(ride) = view.shared_ride(&legs[index]) {
                legs[index] = ride.ride.clone();
            }
        }
    }
    complete_journey_endpoints(&mut journey, origin, destination);
    finish_journey(&mut journey, date, true);
    clean(&mut journey);
    let mut out = Vec::new();
    let write = |out: &mut Vec<u8>, value: &Value| {
        serde_json::to_writer(out, value).expect("JSON values serialize");
    };
    let Some(fields) = journey.as_object() else {
        write(&mut out, &journey);
        return out;
    };
    for (index, (key, value)) in fields.iter().enumerate() {
        out.push(if index == 0 { b'{' } else { b',' });
        serde_json::to_writer(&mut out, key).expect("JSON values serialize");
        out.push(b':');
        let Some(legs) = value.as_array().filter(|_| key == "legs") else {
            write(&mut out, value);
            continue;
        };
        out.push(b'[');
        for (index, leg) in legs.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            match view.shared_ride(leg) {
                Some(ride) => out.extend_from_slice(&ride.text),
                None => write(&mut out, leg),
            }
        }
        out.push(b']');
    }
    out.push(b'}');
    out
}

#[derive(Clone, Copy)]
struct JourneyView<'a> {
    geometry: bool,
    arrive_by: bool,
    rides: &'a [SharedRide],
}

impl<'a> JourneyView<'a> {
    fn shared_ride(&self, leg: &Value) -> Option<&'a SharedRide> {
        // Most views share none.
        if self.rides.is_empty() {
            return None;
        }
        self.rides.get(leg.get(SHARED_RIDE)?.as_u64()? as usize)
    }
    fn new(q: &Value, geometry: bool) -> Self {
        Self {
            geometry,
            arrive_by: matches!(q["timePreference"].as_str(), Some("arrive" | "arrive_by")),
            rides: &[],
        }
    }
}

// Matrix cells are independent after routing. Reuse the bounded routing pool
// to project large rows/columns in parallel, retaining their exact order.
fn project_values(
    values: &mut [Value],
    view: JourneyView,
    project: fn(&mut Value, JourneyView) -> Value,
) -> Vec<Value> {
    shared_across(values, 0, RESULTS_PER_TASK, &|_, value| {
        project(value, view)
    })
}
/// What `work` makes of each value and its index, which counts from `first`,
/// in tasks of at most `count` values.
fn shared_across<T: Send>(
    values: &mut [Value],
    first: usize,
    count: usize,
    work: &(impl Fn(usize, &mut Value) -> T + Sync),
) -> Vec<T> {
    if values.len() <= count {
        let values = values.iter_mut().enumerate();
        return values.map(|(i, value)| work(first + i, value)).collect();
    }
    let middle = values.len() / 2;
    let (left, right) = values.split_at_mut(middle);
    let (mut left, right) = crate::join_endpoint_access(
        || shared_across(left, first, count, work),
        || shared_across(right, first + middle, count, work),
    );
    left.extend(right);
    left
}
fn journey_row(row: &mut Value, view: JourneyView) -> Value {
    row.as_array_mut().map_or(Value::Null, |cells| {
        Value::Array(project_values(cells, view, journey))
    })
}
// Routing records one walk per pathway or street edge. A rider walks the
// whole stretch, so back-to-back walks become one leg whose components keep
// the street and station costs and whose quality keeps the weakest evidence.
fn mergeable(a: &Value, b: &Value) -> bool {
    a["type"] == "walk"
        && b["type"] == "walk"
        && a["arrivalTime"] == b["departureTime"]
        && (a["endpointConnector"].is_null() || b["endpointConnector"].is_null())
}
fn merge_walk(mut a: Value, mut b: Value) -> Value {
    let part = |l: &Value| -> Vec<Value> {
        if let Some(c) = l["components"].as_array() {
            return c.clone();
        }
        let source = l["quality"]["geometrySource"].as_str().unwrap_or("");
        let kind = if source == "gtfs_pathway" {
            "station"
        } else {
            "street"
        };
        let mut c = json!({"type":kind,"durationSeconds":l["durationSeconds"],
            "distanceMeters":l["distanceMeters"]});
        if source == "osm" || source == "gtfs_pathway" {
            c["sources"] = json!([source]);
        }
        vec![c]
    };
    if !a["components"].is_null() || !b["components"].is_null() {
        let mut components = vec![];
        for kind in ["street", "station"] {
            let parts: Vec<_> = part(&a)
                .into_iter()
                .chain(part(&b))
                .filter(|c| c["type"] == kind)
                .collect();
            if parts.is_empty() {
                continue;
            }
            let total = |key: &str| {
                parts
                    .iter()
                    .map(|c| c[key].as_i64())
                    .sum::<Option<i64>>()
                    .map_or(Value::Null, |n| json!(n))
            };
            let mut component = json!({"type":kind,"durationSeconds":total("durationSeconds"),
                "distanceMeters":total("distanceMeters")});
            let mut sources: Vec<Value> = parts
                .iter()
                .filter_map(|c| c["sources"].as_array())
                .flatten()
                .cloned()
                .collect();
            if !sources.is_empty() {
                sources.sort_by_key(Value::to_string);
                sources.dedup();
                component["sources"] = json!(sources);
            }
            components.push(component);
        }
        a["components"] = json!(components);
    }
    for key in ["durationSeconds", "distanceMeters"] {
        match (a[key].as_i64(), b[key].as_i64()) {
            (Some(x), Some(y)) => a[key] = json!(x + y),
            _ => {
                a.as_object_mut().unwrap().remove(key);
            }
        }
    }
    a["to"] = b["to"].take();
    a["arrivalTime"] = b["arrivalTime"].take();
    let (qa, qb) = (&a["quality"], &b["quality"]);
    let verified = qa["streetGeometry"] == "verified" && qb["streetGeometry"] == "verified";
    let source = match (qa["geometrySource"].as_str(), qb["geometrySource"].as_str()) {
        (Some(x), Some(y)) if x == y => x.to_owned(),
        (Some(x), Some(y)) => {
            let weak = ["unknown", "unverified_transfer"];
            weak.iter()
                .find(|w| x == **w || y == **w)
                .map_or("osm_and_station_path", |w| w)
                .to_owned()
        }
        _ => "unknown".to_owned(),
    };
    let station_path = match (qa["stationPath"].as_str(), qb["stationPath"].as_str()) {
        (Some("source_path") | None, Some("source_path") | None)
            if !qa["stationPath"].is_null() || !qb["stationPath"].is_null() =>
        {
            json!("source_path")
        }
        (None, None) => Value::Null,
        _ => json!("inferred"),
    };
    let estimated = qa["stationTime"] == "estimated" || qb["stationTime"] == "estimated";
    let quality = &mut a["quality"];
    quality["streetGeometry"] = json!(if verified { "verified" } else { "unverified" });
    quality["geometrySource"] = json!(source);
    let fields = quality.as_object_mut().unwrap();
    fields.remove("stationPath");
    fields.remove("stationTime");
    if !station_path.is_null() {
        fields.insert("stationPath".into(), station_path);
    }
    if estimated {
        fields.insert("stationTime".into(), json!("estimated"));
    }
    if a["endpointConnector"].is_null() && !b["endpointConnector"].is_null() {
        a["endpointConnector"] = b["endpointConnector"].take();
    }
    // `get_mut`: indexing an absent geometry mutably would create one.
    let coordinates = |l: &mut Value| {
        l.get_mut("geometry")
            .and_then(|g| g.get_mut("coordinates"))
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
    };
    match (coordinates(&mut a), coordinates(&mut b)) {
        (Some(mut x), Some(y)) => {
            let skip = usize::from(x.last() == y.first());
            x.extend(y.into_iter().skip(skip));
            a["geometry"]["coordinates"] = Value::Array(x);
        }
        _ => {
            // Missing station geometry does not interrupt a continuous walk.
            // Omit the combined line rather than bridge or publish a partial path.
            a.as_object_mut().unwrap().remove("geometry");
        }
    }
    a
}
fn merge_walks(legs: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(legs.len());
    for leg in legs {
        match out.last() {
            Some(last) if mergeable(last, &leg) => {
                let last = out.pop().unwrap();
                out.push(merge_walk(last, leg));
            }
            _ => out.push(leg),
        }
    }
    out
}
fn journey_clocks(v: &Value) -> Option<(i64, i64)> {
    if v.is_null() || v["status"] == "blocked" {
        return None;
    }
    Some((
        seconds(v, &["departure"], &["departureMinutes", "departMinutes"]).as_i64()?,
        seconds(v, &["arrival"], &["arrivalMinutes", "arriveMinutes"]).as_i64()?,
    ))
}

// A waypoint owns one clock for both adjacent pieces. Project only the legs
// of a piece so its endpoints are never rounded as separate direct walks.
fn journey_legs(v: &mut Value, view: JourneyView) -> Vec<Value> {
    let mut legs = merge_walks(
        v["legs"]
            .as_array_mut()
            .map(|items| items.iter_mut().map(|item| leg(item, view)).collect())
            .unwrap_or_default(),
    );
    if let Some(segments) = v["segments"].as_array_mut() {
        for segment in segments {
            if journey_clocks(segment).is_some() {
                legs.extend(journey_legs(segment, view));
            }
        }
    }
    legs
}

fn journey(v: &mut Value, view: JourneyView) -> Value {
    let Some((mut departure, mut arrival)) = journey_clocks(v) else {
        return Value::Null;
    };
    // A direct walk has one fixed clock and one continuous duration. Round
    // the duration exactly as Matrix does. Rounding the other clock instead
    // loses half-second ties on arrive-by trips and on some minute sums.
    if v["mode"] == "walk"
        && v["segments"].is_null()
        && let Some(duration) = v["durationMinutes"].as_f64().and_then(duration_seconds)
        && arrival - departure != duration
        && let Some([walk]) = v["legs"].as_array_mut().map(Vec::as_mut_slice)
        && walk["kind"] == "walk"
        && walk["durationMinutes"].as_f64().and_then(duration_seconds) == Some(duration)
    {
        if view.arrive_by {
            departure = arrival - duration;
            walk["departure"] = json!(departure);
        } else {
            arrival = departure + duration;
            walk["arrival"] = json!(arrival);
        }
    }
    let legs = journey_legs(v, view);
    let boardings = v["boardings"]
        .as_f64()
        .map(|n| n as u64)
        .unwrap_or_else(|| {
            legs.iter()
                .filter(|l| l["type"] == "transit" && l["continuation"].is_null())
                .count() as u64
        });
    let mut out = json!({"departureTime":clock(&json!(departure)),"arrivalTime":clock(&json!(arrival)),
        "durationSeconds":arrival - departure,
        "walkingSeconds":seconds(v,&["walkingSeconds"],&["walkMinutes"]),
        "waitingSeconds":seconds(v,&["waitingSeconds"],&["waitMinutes"]),
        "ridingSeconds":seconds(v,&["rideSeconds"],&["rideMinutes"]),
        "boardings":boardings,"transfers":boardings.saturating_sub(1)});
    // These legs already own their geometry and stop values. Move them into
    // the response rather than serializing and allocating the tree again.
    out["legs"] = Value::Array(legs);
    // Rounded public clocks determine elapsed durations. Component rounding
    // is independent; retain unknown values instead of inventing evidence.
    let mut walking = 0i64;
    let mut riding = 0i64;
    let mut driving = 0i64;
    let mut cycling = 0i64;
    for l in out["legs"].as_array().unwrap() {
        let duration = l["durationSeconds"].as_i64().unwrap_or(0);
        match l["type"].as_str() {
            Some("walk") => walking += duration,
            Some("transit") => {
                riding += duration
                    + l["continuation"]["durationSeconds"]
                        .as_f64()
                        .unwrap_or(0.)
                        .round() as i64
            }
            Some("drive") => driving += duration,
            Some("bike") => cycling += duration,
            _ => (),
        }
    }
    if !out["legs"].as_array().unwrap().is_empty() {
        out["walkingSeconds"] = json!(walking);
        out["ridingSeconds"] = json!(riding);
        out["waitingSeconds"] = json!(
            (out["durationSeconds"].as_i64().unwrap() - walking - riding - driving - cycling)
                .max(0)
        );
        if cycling > 0 {
            out["cyclingSeconds"] = json!(cycling);
        }
        if driving > 0 {
            out["drivingSeconds"] = json!(driving);
        }
    }
    if let Some(t) = v.get("transfers") {
        out["transfers"] = integer(t);
    }
    out
}
fn projected_ride_index(raw: &Value, projected: &Value, index: &Value) -> Option<usize> {
    let index = usize::try_from(index.as_u64()?).ok()?;
    let legs = raw["legs"].as_array()?;
    let is_ride = |l: &Value| {
        matches!(
            pick(l, &["kind", "type"]).as_str(),
            Some("ride" | "transit")
        )
    };
    if !is_ride(legs.get(index)?) {
        return None;
    }
    let ordinal = legs[..index].iter().filter(|l| is_ride(l)).count();
    projected["legs"]
        .as_array()?
        .iter()
        .enumerate()
        .filter(|(_, l)| l["type"] == "transit")
        .nth(ordinal)
        .map(|(index, _)| index)
}
fn route_journey(v: &mut Value, q: &Value, view: JourneyView) -> Value {
    let mut shared = v["sharedLegAlternatives"].take();
    let mut result = journey(v, view);
    if result.is_object() && v["expandedWalkingLimitKm"].is_number() {
        result["expandedWalkingLimitKm"] = v["expandedWalkingLimitKm"].clone();
    }
    complete_journey_endpoints(&mut result, &q["origin"], &q["destination"]);
    if result.is_object() && shared.is_object() {
        if let Some(options) = shared["options"].as_array_mut() {
            for option in options {
                let raw_index = option["legIndex"].clone();
                let plan = &mut option["plan"];
                let alternative = route_journey(plan, q, view);
                let index = projected_ride_index(plan, &alternative, &raw_index);
                option.as_object_mut().unwrap().remove("plan");
                option["journey"] = alternative;
                if let Some(index) = index {
                    option["legIndex"] = json!(index);
                }
            }
        }
        if let Some(frequencies) = shared["frequencies"].as_array_mut() {
            for frequency in frequencies {
                if let Some(index) = projected_ride_index(v, &result, &frequency["legIndex"]) {
                    frequency["legIndex"] = json!(index);
                }
            }
        }
        result["sharedLegAlternatives"] = shared;
    }
    result
}
fn finish_journey(journey: &mut Value, date: &Value, include_stops: bool) {
    if !journey.is_object() {
        return;
    }
    journey["clockDate"] = date.clone();
    // Filter after ranking and deduplication. Two ride variants that differ
    // in their calls must retain the same positions in either projection.
    if !include_stops && let Some(legs) = journey.get_mut("legs").and_then(Value::as_array_mut) {
        for leg in legs {
            if let Some(fields) = leg.as_object_mut() {
                fields.remove("intermediateStops");
            }
        }
    }
    if let Some(options) = journey
        .get_mut("sharedLegAlternatives")
        .and_then(|v| v.get_mut("options"))
        .and_then(Value::as_array_mut)
    {
        for option in options {
            finish_journey(&mut option["journey"], date, include_stops);
        }
    }
}
fn complete_journey_endpoints(result: &mut Value, origin: &Value, destination: &Value) {
    if let Some(legs) = result.get_mut("legs").and_then(Value::as_array_mut)
        && !legs.is_empty()
    {
        for (index, side, endpoint) in [(0, "from", origin), (legs.len() - 1, "to", destination)] {
            let current = &mut legs[index][side];
            let resolved = point(endpoint);
            // An endpoint at another stop keeps that stop's own details. The
            // requested point carries the caller's stop reference and label;
            // otherwise a stop keeps its name and a free coordinate has none.
            let own_stop = !current["stop"].is_null();
            if own_stop && current["stop"] != resolved["stop"] {
                continue;
            }
            if !own_stop && !resolved["stop"].is_null() {
                current["stop"] = resolved["stop"].clone();
            }
            if let Some(fields) = current.as_object_mut() {
                match resolved.get("name") {
                    Some(name) => {
                        fields.insert("name".into(), name.clone());
                    }
                    None if fields.get("stop").is_none_or(Value::is_null) => {
                        fields.remove("name");
                    }
                    None => (),
                }
            }
            if !own_stop && !coordinate(&current["coordinate"]) {
                for (key, value) in resolved.as_object().unwrap() {
                    if current[key].is_null() {
                        current[key] = value.clone();
                    }
                }
            }
        }
    }
}
/// Identity of the complete query, independent of transport and display switches.
pub(crate) fn query_fingerprint(
    kind: &str,
    request: &Value,
    revision: &Value,
    raw: &Value,
) -> String {
    // Hash the caller's request (stop references canonicalized), so the same
    // request has one fingerprint in every runtime. Output switches are excluded.
    const EXCLUDED: [&str; 11] = [
        "arrayEncoding",
        "id",
        "kind",
        "diagnostics",
        "includeGeometry",
        "includeIntermediateStops",
        "reachFormat",
        "includeLimitations",
        "includeDisplaySurface",
        "deadlineMs",
        "realtimeGeneration",
    ];
    let excluded = if kind == "matrix" {
        &EXCLUDED[..]
    } else {
        &EXCLUDED[1..]
    };
    let kind = if kind == "isochrone" { "reach" } else { kind };
    let live = raw["diagnostics"]["realtime"]["snapshot"]["id"].as_str();
    if let Some(bytes) = borrowed_identity(kind, request, revision, excluded, live, false) {
        return format!("{:x}", Sha256::digest(bytes));
    }
    let identity = |query: Value| {
        let mut identity =
            json!({"kind":kind,"cityRevision":revision,"engineVersion":env!("CARGO_PKG_VERSION")});
        identity["query"] = query;
        if let Some(id) = live {
            identity["liveSnapshotId"] = json!(id);
        }
        identity
    };
    // A large inline realtime snapshot is serialized into the hashed bytes in
    // place instead of being copied into the identity first.
    const HOLE: &str = "\u{0}vigo.fingerprint.snapshot\u{0}";
    if let Some(snapshot) = request.get("realtimeSnapshot").filter(|v| !names_stops(v))
        && let Some(mut query) = without(request, excluded)
    {
        query["realtimeSnapshot"] = json!(HOLE);
        let _ = normalize_points(&mut query);
        let bytes = serde_json::to_vec(&identity(query)).unwrap();
        let hole = serde_json::to_vec(HOLE).unwrap();
        let mut at = bytes
            .windows(hole.len())
            .enumerate()
            .filter(|(_, w)| *w == hole.as_slice());
        if let (Some((start, _)), None) = (at.next(), at.next()) {
            let mut hash = Sha256::new();
            hash.update(&bytes[..start]);
            hash.update(serde_json::to_vec(snapshot).unwrap());
            hash.update(&bytes[start + hole.len()..]);
            return format!("{:x}", hash.finalize());
        }
    }
    let mut fingerprint_query = request.clone();
    let _ = normalize_points(&mut fingerprint_query);
    if let Some(o) = fingerprint_query.as_object_mut() {
        for k in excluded {
            o.remove(*k);
        }
    }
    digest(&identity(fingerprint_query))
}

/// Whether [`normalize_points`] could change or reject this value.
pub(crate) fn names_stops(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.contains_key("stop") || o.values().any(names_stops),
        Value::Array(a) => a.iter().any(names_stops),
        _ => false,
    }
}

// Most public requests already use coordinates or stopId. Serialize their
// identity with borrowed values and canonical JSON key order. The fallback
// preserves historical partial-normalization behavior for malformed stops.
fn borrowed_identity(
    kind: &str,
    request: &Value,
    revision: &Value,
    excluded: &[&str],
    live: Option<&str>,
    assumptions: bool,
) -> Option<Vec<u8>> {
    let fields = request.as_object()?;
    if names_stops(request) {
        return None;
    }
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Identity<'a> {
        city_revision: &'a Value,
        engine_version: &'a str,
        kind: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        live_snapshot_id: Option<&'a str>,
        query: std::collections::BTreeMap<&'a String, &'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        version: Option<&'a str>,
    }
    let identity = Identity {
        city_revision: revision,
        engine_version: env!("CARGO_PKG_VERSION"),
        kind,
        live_snapshot_id: live,
        query: fields
            .iter()
            .filter(|(k, _)| !excluded.contains(&k.as_str()))
            .collect(),
        version: assumptions.then_some("vigo.assumptions.v1"),
    };
    Some(serde_json::to_vec(&identity).expect("JSON identity"))
}

/// `request` without the `excluded` keys, copying only what remains. Absent
/// when normalizing an excluded value first could differ: normalization
/// stops at the first invalid stop reference in key order.
fn without(request: &Value, excluded: &[&str]) -> Option<Value> {
    let o = request.as_object()?;
    if excluded.iter().any(|k| o.get(*k).is_some_and(names_stops)) {
        return None;
    }
    Some(Value::Object(
        o.iter()
            .filter(|(k, _)| !excluded.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    ))
}

pub(crate) fn digest(v: &Value) -> String {
    format!("{:x}", Sha256::digest(serde_json::to_vec(v).unwrap()))
}
pub(crate) fn request_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "vigo-{:x}-{time:x}-{:x}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}
pub fn validate(request: &Value) -> Result<(), String> {
    if request.get("diagnostics").is_some_and(|v| {
        !["none", "summary", "profile", "trace"]
            .iter()
            .any(|s| v == s)
    }) {
        return Err("diagnostics must be none, summary, profile, or trace".into());
    }
    if request
        .get("reachFormat")
        .is_some_and(|v| !matches!(v.as_str(), Some("full" | "map" | "surface" | "stops")))
    {
        return Err("reachFormat must be full, map, surface, or stops".into());
    }
    if request["reachFormat"] == "map"
        && (request["includeStreetEdges"] == true || request["includeNodes"] == true)
    {
        return Err("Street edges and nodes require reachFormat full".into());
    }
    for key in [
        "includeGeometry",
        "includeIntermediateStops",
        "includeLimitations",
        "includeDisplaySurface",
    ] {
        if request.get(key).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("{key} must be boolean"));
        }
    }
    Ok(())
}
/// Accept public stop references without changing the kernel's scoped IDs.
pub fn normalize_points(v: &mut Value) -> Result<(), String> {
    match v {
        Value::Array(a) => {
            for x in a {
                normalize_points(x)?;
            }
        }
        Value::Object(o) => {
            if let Some(stop) = o.remove("stop") {
                let id = stop["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("stop.id must be a nonempty string")?;
                if o.contains_key("stopId") {
                    return Err("Supply stop or stopId, not both".into());
                }
                let feed = stop
                    .get("feed")
                    .filter(|f| !f.is_null())
                    .map(|f| f.as_str().ok_or("stop.feed must be a string or null"))
                    .transpose()?;
                if id.contains('\u{1f}')
                    || feed.is_some_and(|f| f.is_empty() || f.contains('\u{1f}'))
                {
                    return Err("Invalid public stop reference".into());
                }
                o.insert(
                    "stopId".into(),
                    json!(feed.map_or_else(|| id.to_owned(), |f| format!("{f}\u{1f}{id}"))),
                );
            }
            for x in o.values_mut() {
                normalize_points(x)?;
            }
        }
        _ => (),
    }
    Ok(())
}
fn summary(raw: &Value) -> Value {
    let d = if raw["result"]["diagnostics"].is_object() {
        &raw["result"]["diagnostics"]
    } else {
        &raw["diagnostics"]
    };
    let nested = pick(d, &["native", "transit", "searchStats"]);
    let n = if nested.is_null() { d } else { nested };
    let mut out = json!({});
    for key in [
        "scannedDepartures",
        "expandedTripRuns",
        "relaxedStops",
        "dominatedTripBoardings",
        "explicitTransferChecks",
        "forwardSearches",
        "reverseSearches",
    ] {
        if let Some(v) = n
            .get(key)
            .or_else(|| d.get(key))
            .or_else(|| d["searchStats"]["tripExpansion"].get(key))
        {
            out[key] = integer(v);
        }
    }
    for (dst, src) in [
        ("originCandidates", "originAccess"),
        ("destinationCandidates", "destinationAccess"),
    ] {
        if let Some(a) = d[src]["memberIndices"].as_array() {
            out[dst] = json!(a.len());
        }
    }
    for (dst, src) in [
        ("originCandidates", "originStopCandidates"),
        ("destinationCandidates", "destinationStopCandidates"),
    ] {
        if out.get(dst).is_none() {
            if let Some(a) = d[src].as_array() {
                out[dst] = json!(a.len());
            } else if d[src].is_number() {
                out[dst] = integer(&d[src]);
            }
        }
    }
    if let Some(algorithm) = d["algorithm"].as_str().or_else(|| n["algorithm"].as_str()) {
        out["algorithm"] = json!(algorithm);
    }
    if d["originAccess"]["cchAccelerated"].is_boolean() {
        out["cchAccelerated"] = d["originAccess"]["cchAccelerated"].clone();
    }
    out
}
fn profile(v: &Value, prefix: &str, out: &mut Value) {
    if let Some(obj) = v.as_object() {
        for (k, v) in obj {
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            if (k.ends_with("Ms") || k.ends_with("Ns")) && v.is_number() {
                let us = v.as_f64().unwrap() * if k.ends_with("Ms") { 1000. } else { 0.001 };
                out[format!("{}Us", &path[..path.len() - 2])] = json!(us.round() as i64);
            } else if v.is_object() {
                profile(v, &path, out);
            }
        }
    }
}
pub(crate) fn duration_seconds(minutes: f64) -> Option<i64> {
    (minutes.is_finite() && minutes >= 0.).then(|| (minutes * 60.).round() as i64)
}

pub(crate) fn pack_durations(
    cells: impl Iterator<Item = Option<i64>>,
) -> Result<Value, &'static str> {
    // Encode complete groups of three bytes so only the last block is padded.
    let mut text = String::with_capacity(cells.size_hint().0.saturating_mul(4).div_ceil(3) * 4);
    let mut bytes = Vec::with_capacity(3072);
    for cell in cells {
        let seconds = i32::try_from(cell.unwrap_or(-1))
            .map_err(|_| "Matrix duration exceeds the i32le-base64 range")?;
        bytes.extend_from_slice(&seconds.to_le_bytes());
        if bytes.len() == 3072 {
            STANDARD.encode_string(&bytes, &mut text);
            bytes.clear();
        }
    }
    STANDARD.encode_string(bytes, &mut text);
    Ok(Value::String(text))
}

fn convert_minutes(v: &Value) -> Value {
    if let Some(a) = v.as_array() {
        Value::Array(a.iter().map(convert_minutes).collect())
    } else {
        Value::from(v.as_f64().and_then(duration_seconds))
    }
}
/// Move the raster into the public result and convert its cells in place.
/// A trace keeps its own copy of the original minute values.
fn reach_surface(source: &mut Value, bounds: &str, values: &str) -> Value {
    let mut surface =
        json!({"width":source["width"],"height":source["height"],"bounds":source[bounds]});
    let mut raster = source.get_mut(values).map(Value::take).unwrap_or_default();
    if let Some(cells) = raster.as_array_mut() {
        for cell in cells {
            *cell = convert_minutes(cell);
        }
    } else {
        raster = convert_minutes(&raster);
    }
    surface["valuesSeconds"] = raster;
    surface
}

/// Standalone callers that retain the raw result use a borrowing projection.
/// Node transfers ownership to `format_owned` instead of cloning its payload.
#[cfg(any(feature = "standalone", test))]
pub fn format(kind: &str, request: &Value, raw: &Value) -> Value {
    format_owned(kind, request, raw.clone())
}

fn plan_of(raw: &mut Value) -> &mut Value {
    if raw["result"].is_object() {
        &mut raw["result"]
    } else {
        raw
    }
}

fn take_first(v: &mut Value, keys: &[&str]) -> Value {
    keys.iter()
        .find(|k| v.get(**k).is_some_and(|x| !x.is_null()))
        .map_or(Value::Null, |k| v[*k].take())
}

/// The public projection of an owned raw result. Bulky geometry, alternatives
/// and Reach evidence move into the output instead of being copied.
pub fn format_owned(kind: &str, request: &Value, raw: Value) -> Value {
    format_written(kind, request, raw).0
}
/// The public Result. A Matrix whose rides are shared (`rides`) has its
/// journeys written out instead of among the Result's fields.
pub(crate) fn format_written(
    kind: &str,
    request: &Value,
    raw: Value,
) -> (Value, Option<WrittenJourneys>) {
    let mut written = None;
    let result = format_into(kind, request, raw, &mut written);
    (result, written)
}
fn format_into(
    kind: &str,
    request: &Value,
    mut raw: Value,
    written: &mut Option<WrittenJourneys>,
) -> Value {
    if kind == "native" {
        return raw;
    }
    if kind == "compare" {
        if raw.get("before").is_some() {
            return compare(&raw["before"], &raw["after"]).unwrap_or_else(|e| error(&e));
        }
        let mut result = json!({"schema":"vigo.compare.v1","status":"ok","counts":{"comparable":raw["commonCells"],"newlyReachable":raw["newlyReachableCells"],"noLongerReachable":raw["noLongerReachableCells"]},"meanChangeSeconds":raw["meanChangeMinutes"].as_f64().map(|n|n*60.)});
        if request["diagnostics"] == "trace" {
            result["trace"] = raw;
        }
        return result;
    }
    // A trace is the lossless internal result, captured before anything moves.
    let trace = (request["diagnostics"] == "trace").then(|| raw.clone());
    let kind = if kind == "isochrone" { "reach" } else { kind };
    let runtime_query = if raw["query"].is_object() {
        raw["query"].take()
    } else {
        Value::Null
    };
    let q = if runtime_query.is_object() {
        &runtime_query
    } else {
        request
    };
    let geometry = request["includeGeometry"]
        .as_bool()
        .unwrap_or(kind == "route");
    let view = JourneyView::new(q, geometry);
    // One scope for every runtime: service-date activation, search and
    // materialization. Node reports its activation separately as openMs.
    let compute = pick(&raw["timing"], &["computeMs", "totalMs"])
        .as_f64()
        .map(|ms| ms + raw["timing"]["openMs"].as_f64().unwrap_or(0.));
    let revision = pick(&raw, &["cityRevision", "revisionId"])
        .as_str()
        .or_else(|| raw["city"]["revisionId"].as_str())
        .map(str::to_owned);
    let assumptions_fingerprint = comparison_fingerprint(kind, request, &json!(revision));
    let mut meta = json!({"engineVersion":env!("CARGO_PKG_VERSION"),"cityRevision":revision,
        "requestId":request.get("id").cloned().unwrap_or_else(||json!(request_id())),
        "assumptionsFingerprint":assumptions_fingerprint,
        "queryFingerprint":raw.get("queryFingerprint").cloned().unwrap_or_else(||json!(query_fingerprint(kind, request, &json!(revision), &raw))),
        "computeUs":compute.map(|n|(n*1000.).round() as i64),
        "computeScope":"query_dispatch_including_materialization"});
    for key in ["realtimeSnapshot", "scenario"] {
        if let Some(v) = request.get(key).filter(|v| !v.is_null()) {
            meta[format!("{key}Fingerprint")] = json!(digest(v));
        }
    }
    let requested = if let Some(t) = q["time"].as_str() {
        json!(if t.len() == 5 {
            format!("{t}:00")
        } else {
            t.to_owned()
        })
    } else {
        let t = seconds(q, &[], &["timeMinutes", "time"]);
        clock(&if t.is_null() { json!(28800) } else { t })
    };
    let mut query = json!({"serviceDate":pick(q,&["serviceDate"]),"timePreference":if view.arrive_by {"arrive_by"} else {"depart_at"},"requestedTime":requested});
    if query["serviceDate"].is_null() {
        query["serviceDate"] = raw["serviceDate"].clone();
    }
    query["dataMode"] = pick(q, &["routingDataMode", "dataMode"])
        .as_str()
        .map_or(json!("scheduled"), |s| json!(s));
    // Echo endpoints as the caller sent them; runtime defaults never name them.
    let endpoints = json!({
        "origin": if request["origin"].is_null() { &q["origin"] } else { &request["origin"] },
        "destination": if request["destination"].is_null() { &q["destination"] } else { &request["destination"] },
    });
    for key in ["origin", "destination"] {
        if !endpoints[key].is_null() {
            query[key] = point(&endpoints[key]);
        }
    }
    let mut out =
        json!({"schema":format!("vigo.{kind}.v1"),"status":"ok","mode":pick(q,&["mode"])});
    out["query"] = query;
    out["meta"] = meta;
    let plan_mode = pick(plan_of(&mut raw), &["mode", "travelMode"]).clone();
    if !plan_mode.is_null() {
        out["mode"] = plan_mode;
    }
    if out["mode"].is_null() {
        out["mode"] = json!("transit");
    }
    match kind {
        "route" => {
            // A journey window describes its sampling. Opt-in alternatives
            // report a search status; the request supplies the rest.
            let ranked_search = raw
                .get_mut("alternativeSearch")
                .filter(|w| w.is_object())
                .and_then(|status| {
                    let alternatives = crate::route_alternatives::parse(request).ok()??;
                    Some(alternatives.descriptor(status))
                });
            let window = raw
                .get_mut("window")
                .filter(|w| w.is_object())
                .map(Value::take)
                .or_else(|| ranked_search.clone());
            let mut choices = take_first(&mut raw, &["choices", "journeys"]);
            let plan = plan_of(&mut raw);
            // Node's detailed response retains the selected plan in choices too.
            // It cannot become a distinct alternative; compare before moving.
            let selected: Vec<bool> = choices
                .as_array()
                .map_or(vec![], |items| items.iter().map(|c| c == &*plan).collect());
            let best_found = plan["diagnostics"]["distanceLimitSearch"] == "best_found";
            out["journey"] = route_journey(plan, &endpoints, view);
            if out["journey"].is_null() {
                out["status"] = json!("not_found");
                if plan["access"].is_object() {
                    out["access"] = plan["access"].take();
                }
                out["reason"] = json!({"code":pick(plan,&["reason"]).as_str().unwrap_or("no_path"),"message":"No journey found within the requested constraints."});
            } else {
                let inferred = out["journey"]["legs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|l| l["quality"]["stationPath"] == "inferred");
                if inferred {
                    out["warnings"] = json!([{"code":"station_path_inferred","message":"Part of this journey uses inferred station access; physical passage is not fully verified."}]);
                }
                if best_found {
                    let warning = json!({"code":"distance_limit_shortest_route","message":"This route fits the distance limit but may not be the best one for this preference; raise the limit for a full comparison."});
                    match out["warnings"].as_array_mut() {
                        Some(warnings) => warnings.push(warning),
                        None => out["warnings"] = json!([warning]),
                    }
                }
            }
            if let Some(window) = window {
                out["alternativeSearch"] = window;
            }
            if let Some(choices) = choices.as_array_mut() {
                let mut alternatives = Vec::new();
                for (choice, selected) in choices.iter_mut().zip(selected) {
                    if selected {
                        continue;
                    }
                    let candidate = route_journey(choice, &endpoints, view);
                    if !candidate.is_null()
                        && candidate != out["journey"]
                        && !alternatives.contains(&candidate)
                    {
                        alternatives.push(candidate);
                    }
                }
                if let Some(search) = &ranked_search {
                    alternatives =
                        crate::route_alternatives::select(&out["journey"], alternatives, search);
                }
                if !alternatives.is_empty() {
                    out["alternatives"] = Value::Array(alternatives);
                }
            }
        }
        "matrix" => {
            if let Some(distances) = raw.get_mut("distancesMeters") {
                out["distancesMeters"] = distances.take();
            }

            for key in ["origins", "destinations"] {
                if let Some(a) = q[key].as_array() {
                    out["query"][key] = Value::Array(
                        a.iter()
                            .map(|v| {
                                let p = if v["point"].is_null() { v } else { &v["point"] };
                                let mut result = point(p);
                                if let Some(id) = v.get("id") {
                                    result["id"] = id.clone();
                                }
                                result
                            })
                            .collect::<Vec<_>>(),
                    );
                }
            }
            if raw["access"].is_object() {
                out["access"] = raw["access"].take();
            }
            if !raw["publicDurationsSeconds"].is_null() {
                out["durationsSeconds"] = raw["publicDurationsSeconds"].take();
                if out["durationsSeconds"].is_string() {
                    out["arrayEncoding"] = json!("i32le-base64");
                }
            } else if raw["durationsMinutes"].is_array() {
                let mut durations = raw["durationsMinutes"].take();
                let cells = durations
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .filter_map(Value::as_array_mut)
                    .flatten();
                if request["arrayEncoding"] == "base64" {
                    out["durationsSeconds"] = match pack_durations(
                        cells.map(|v| v.as_f64().and_then(duration_seconds)),
                    ) {
                        Ok(packed) => packed,
                        Err(message) => return error(message),
                    };
                    out["arrayEncoding"] = json!("i32le-base64");
                } else {
                    for cell in cells {
                        *cell = convert_minutes(cell);
                    }
                    out["durationsSeconds"] = durations;
                }
            } else if let Some(rows) = raw["rows"].as_array_mut() {
                let origin_count = q["origins"].as_array().map_or(0, Vec::len);
                let destination_count = q["destinations"].as_array().map_or(0, Vec::len);
                let mut durations = vec![vec![Value::Null; destination_count]; origin_count];
                let mut journeys = None;
                for row in rows {
                    if let (Some(i), Some(j)) = (
                        row["originIndex"].as_u64(),
                        row["destinationIndex"].as_u64(),
                    ) && i < origin_count as u64
                        && j < destination_count as u64
                    {
                        durations[i as usize][j as usize] =
                            convert_minutes(&row["durationMinutes"]);
                        if let Some(v) = row.get_mut("journey") {
                            let grid = journeys.get_or_insert_with(|| {
                                vec![vec![Value::Null; destination_count]; origin_count]
                            });
                            grid[i as usize][j as usize] = journey(v, view);
                        }
                    }
                }
                out["durationsSeconds"] =
                    Value::Array(durations.into_iter().map(Value::Array).collect());
                if let Some(journeys) = journeys {
                    out["journeys"] =
                        Value::Array(journeys.into_iter().map(Value::Array).collect());
                }
            }
            let rides = raw.get_mut("rides").map(Value::take);
            if let Some(Value::Array(mut rides)) = rides {
                let date = raw.get("clockDate").filter(|date| date.is_string());
                let date = date.unwrap_or(&out["query"]["serviceDate"]).clone();
                let rides = shared_across(&mut rides, 0, RESULTS_PER_TASK, &|number, raw| {
                    SharedRide::new(number, raw, view)
                });
                let view = JourneyView {
                    rides: &rides,
                    ..view
                };
                if let Some(rows) = raw["journeys"].as_array_mut() {
                    *written = Some(WrittenJourneys::new(rows, &out["query"], &date, view));
                }
            } else if let Some(rows) = raw["journeys"].as_array_mut() {
                out["journeys"] = Value::Array(project_values(rows, view, journey_row));
            }
            let mut journeys = out.as_object_mut().unwrap().remove("journeys");
            let endpoints = &out["query"];
            if let Some(rows) = journeys.as_mut().and_then(Value::as_array_mut) {
                for (i, row) in rows.iter_mut().enumerate() {
                    if let Some(cells) = row.as_array_mut() {
                        for (j, cell) in cells.iter_mut().enumerate() {
                            complete_journey_endpoints(
                                cell,
                                &endpoints["origins"][i],
                                &endpoints["destinations"][j],
                            );
                            finish_journey(
                                cell,
                                raw.get("clockDate")
                                    .filter(|date| date.is_string())
                                    .unwrap_or(&endpoints["serviceDate"]),
                                true,
                            );
                        }
                    }
                }
            }
            if let Some(journeys) = journeys {
                out["journeys"] = journeys;
            }
            if request["arrayEncoding"] == "base64" && out["durationsSeconds"].is_array() {
                let rows = out["durationsSeconds"].as_array().unwrap();
                let cells = rows
                    .iter()
                    .filter_map(Value::as_array)
                    .flatten()
                    .map(Value::as_i64);
                out["durationsSeconds"] = match pack_durations(cells) {
                    Ok(packed) => packed,
                    Err(message) => return error(message),
                };
                out["arrayEncoding"] = json!("i32le-base64");
            }
        }
        "reach" => {
            out["cutoffsSeconds"] = convert_minutes(pick(&raw, &["cutoffsMinutes"]));
            if out["cutoffsSeconds"].is_null() {
                out["cutoffsSeconds"] = convert_minutes(&q["cutoffsMinutes"]);
            }
            if request["reachFormat"] == "map" {
                out["areas"] = take_first(&mut raw, &["fullAreas", "areas"]);
                out["bounds"] = pick(&raw, &["mapBounds"]).clone();
                if out["bounds"].is_null() {
                    out["bounds"] = pick(&raw["surface"], &["fullBounds", "bounds"]).clone();
                }
            } else {
                for key in ["stops", "scenarioStops"] {
                    if let Some(a) = raw[key].as_array() {
                        out[key] = Value::Array(
                            a.iter()
                                .map(|v| {
                                    let mut p = point(v);
                                    p["durationSeconds"] = seconds(v, &[], &["durationMinutes"]);
                                    p
                                })
                                .collect::<Vec<_>>(),
                        );
                    }
                }

                for key in ["contours", "areas", "fullContours", "fullAreas"] {
                    if let Some(v) = raw.get_mut(key) {
                        out[key] = v.take();
                    }
                }
                if request["reachFormat"] != "stops" {
                    let s = &mut raw["surface"];
                    let display = request["includeDisplaySurface"] != false;
                    if display {
                        out["surface"] = reach_surface(s, "bounds", "values");
                    }
                    if s["fullValues"].is_array() {
                        out["fullSurface"] = reach_surface(s, "fullBounds", "fullValues");
                    }
                    // Attach street evidence only to an actual raster. Indexing
                    // a missing display surface would recreate it as {nodes: []}.
                    let target = if display { "surface" } else { "fullSurface" };
                    if let Some(surface) = out.get_mut(target) {
                        for key in ["edges", "nodes"] {
                            if let Some(value) = s.get_mut(key).filter(|v| !v.is_null())
                                && (display
                                    || key != "nodes"
                                    || request["includeNodes"] == true
                                    || value.as_array().is_none_or(|nodes| !nodes.is_empty()))
                            {
                                surface[key] = value.take();
                            }
                        }
                    }
                }
            }
        }
        "info" | "inspect" => {
            out = json!({"schema":"vigo.info.v1","status":"ok","name":raw["name"],"revision":revision,
                "memory":raw["memory"],"counts":raw["counts"],"sources":public_sources(&raw["sources"]),"datasetLimitations":pick(&raw,&["datasetLimitations","warnings"]),"engineVersion":env!("CARGO_PKG_VERSION")});
            if let Some(policy) = raw.get("resourcePolicy") {
                out["resourcePolicy"] = policy.clone();
            }
            if out["counts"].is_null() {
                out["counts"] = json!({"routes":raw["routing"]["routeCount"],"stops":raw["routing"]["stopCount"],"trips":raw["routing"]["tripCount"],"connections":raw["routing"]["connectionCount"],"streetNodes":raw["streets"]["nodeCount"],"streetEdges":raw["streets"]["edgeCount"]});
            }
        }
        _ => return trace.unwrap_or(raw),
    }
    let raw = raw;
    let plan = if raw["result"].is_object() {
        &raw["result"]
    } else {
        &raw
    };
    if matches!(kind, "route" | "matrix" | "reach") {
        let realtime = pick(&plan["diagnostics"], &["realtime", "realtimeRouting"]);
        if !realtime.is_null() {
            out["meta"]["realtime"] = realtime.clone();
        }
        if !raw["dataMode"].is_null() {
            out["query"]["dataMode"] = raw["dataMode"].clone();
        }
        let traffic = &plan["diagnostics"]["traffic"];
        if traffic.is_object() {
            out["meta"]["traffic"] = traffic.clone();
        }
        let reserves = &plan["diagnostics"]["timeReserves"];
        if reserves.is_object() {
            out["query"]["arrivalReserveSeconds"] =
                seconds(reserves, &[], &["arrivalBufferMinutes"]);
            out["query"]["planningArrivalTime"] =
                clock(&seconds(reserves, &[], &["planningArrivalMinutes"]));
        }
    }
    let level = request["diagnostics"].as_str().unwrap_or("none");
    if level != "none" {
        out["diagnostics"] = summary(&raw);
    }
    if ["profile", "trace"].contains(&level) {
        let mut timings = json!({});
        profile(&raw["timing"], "timing", &mut timings);
        profile(&plan["diagnostics"], "diagnostics", &mut timings);
        out["profile"] = json!({"timingsUs":timings,"note":"Measured scopes may overlap. Compute excludes public formatting, JSON serialization, queueing and network time."});
        if let Some(count) = plan["diagnostics"]["search"].get("alternativeCandidates") {
            out["profile"]["alternativeCandidates"] = count.clone();
            out["profile"]["materializedAlternatives"] =
                plan["diagnostics"]["search"]["materializedAlternatives"].clone();
        }
        if raw["timing"]["routingDispatch"].is_object() {
            out["profile"]["routingDispatch"] = raw["timing"]["routingDispatch"].clone();
        }
    }
    if request["includeLimitations"] == true {
        out["datasetLimitations"] = raw.get("warnings").cloned().unwrap_or(json!([]));
    }
    clean(&mut out);
    // Trace is intentionally an unstable, lossless copy of the internal ABI.
    if let Some(trace) = trace {
        out["trace"] = trace;
    }
    if let Some(id) = request.get("id") {
        out["id"] = id.clone();
    }
    // A resident stream numbers its request lines; keep that in sorted order.
    if let Some(sequence) = raw.get("sequence").filter(|v| v.is_u64()) {
        out["sequence"] = sequence.clone();
    }
    if kind == "route" {
        let date = raw
            .get("clockDate")
            .filter(|d| d.is_string())
            .or_else(|| plan["diagnostics"].get("clockDate"))
            .or_else(|| out["query"].get("serviceDate"))
            .cloned()
            .unwrap_or(Value::Null);
        let include_stops = request["includeIntermediateStops"] != false;
        finish_journey(&mut out["journey"], &date, include_stops);
        if let Some(choices) = out.get_mut("alternatives").and_then(Value::as_array_mut) {
            for choice in choices {
                finish_journey(choice, &date, include_stops);
            }
        }
    }
    // What remains of the raw tree is freed off the request's critical path.
    crate::defer_drop(raw);
    out
}

#[cfg(test)]
mod tests {
    fn walk(
        from: &str,
        to: &str,
        start: &str,
        end: &str,
        source: &str,
        line: Option<Value>,
    ) -> Value {
        let mut leg = json!({"type":"walk","from":{"name":from},"to":{"name":to},
            "departureTime":start,"arrivalTime":end,"durationSeconds":60,"distanceMeters":50,
            "quality":{"streetGeometry":if source == "osm" {"verified"} else {"unverified"},
                "geometrySource":source}});
        if source == "gtfs_pathway" {
            leg["components"] = json!([{"type":"station","durationSeconds":60,
                "distanceMeters":50,"sources":["gtfs_pathway"]}]);
            leg["quality"]["stationPath"] = json!("source_path");
        }
        if let Some(line) = line {
            leg["geometry"] = json!({"type":"LineString","coordinates":line});
        }
        leg
    }

    #[test]
    fn matrix_packing_matches_one_shot_encoding_across_block_boundaries() {
        for count in [0, 1, 767, 768, 769, 1538] {
            let cells = (0..count).map(|i| (i % 5 != 0).then_some(i));
            let expected = cells
                .clone()
                .flat_map(|cell| (cell.unwrap_or(-1) as i32).to_le_bytes())
                .collect::<Vec<_>>();
            assert_eq!(pack_durations(cells).unwrap(), STANDARD.encode(expected));
        }
        assert!(pack_durations([Some(i64::MAX)].into_iter()).is_err());
    }

    #[test]
    fn direct_walk_uses_the_matrix_duration_at_half_seconds() {
        // At 08:00 the absolute clock can round down even though elapsed
        // minutes round up. Reverse searches must keep the arrival fixed.
        let minutes = 2734. / 4.8 * 3.6 / 60.;
        for (preference, start, end, departure, arrival) in [
            ("depart_at", 480., 480. + minutes, "08:00:00", "08:34:11"),
            ("arrive_by", 480. - minutes, 480., "07:25:49", "08:00:00"),
        ] {
            let plan = json!({"mode":"walk","departureMinutes":start,
                "arrivalMinutes":end,"durationMinutes":minutes,"legs":[{
                    "kind":"walk","departureMinutes":start,"arrivalMinutes":end,
                    "durationMinutes":minutes,"distanceMeters":2734.}]});
            let mut q = json!({"origins":[{}],"destinations":[{}],"time":"08:00",
                "timePreference":preference,"includeJourneys":true,"diagnostics":"trace"});
            let raw = json!({"durationsMinutes":[[minutes]],"journeys":[[plan]]});
            let result = format("matrix", &q, &raw);
            assert_eq!(result["trace"], raw);
            assert_eq!(result["durationsSeconds"][0][0], 2051);
            let walk = &result["journeys"][0][0];
            assert_eq!(walk["walkingSeconds"], 2051);
            assert_eq!(walk["waitingSeconds"], 0);
            for part in [walk, &walk["legs"][0]] {
                assert_eq!(part["durationSeconds"], 2051);
                assert_eq!(part["departureTime"], departure);
                assert_eq!(part["arrivalTime"], arrival);
            }
            q["arrayEncoding"] = json!("base64");
            let packed = format("matrix", &q, &raw);
            assert_eq!(
                packed["durationsSeconds"],
                STANDARD.encode(2051_i32.to_le_bytes())
            );
            assert_eq!(packed["journeys"][0][0], *walk);
            let route = format("route", &q, &plan);
            assert_eq!(route["journey"]["durationSeconds"], 2051);
            assert_eq!(route["trace"], plan);
        }
    }

    #[test]
    fn waypoint_walks_share_the_same_clock_at_the_boundary() {
        // Each half is 2,050.5 s. Rounding each piece up would invent a second.
        let span = 2734. / 4.8 * 3.6 / 60.;
        let piece = |start: f64| {
            json!({
                "mode":"walk", "departureMinutes":start, "arrivalMinutes":start+span,
                "durationMinutes":span, "legs":[{"kind":"walk", "departureMinutes":start,
                    "arrivalMinutes":start+span, "durationMinutes":span}]
            })
        };
        for (pref, start) in [("depart_at", 480.), ("arrive_by", 480. - 2. * span)] {
            let plan = json!({"mode":"walk","departureMinutes":start,
                "arrivalMinutes":start+2.*span,"durationMinutes":2.*span,
                "segments":[piece(start),piece(start+span)]});
            let request = json!({"time":"08:00","timePreference":pref,"via":[{}]});
            let result = format("route", &request, &plan);
            let journey = &result["journey"];
            let legs = journey["legs"].as_array().unwrap();
            assert_eq!(legs.len(), 2);
            assert_eq!(journey["durationSeconds"], 4101);
            assert_eq!(journey["walkingSeconds"], 4101);
            assert_eq!(journey["waitingSeconds"], 0);
            assert_eq!(legs[0]["departureTime"], journey["departureTime"]);
            assert_eq!(legs[0]["arrivalTime"], legs[1]["departureTime"]);
            assert_eq!(legs[1]["arrivalTime"], journey["arrivalTime"]);
        }
    }

    #[test]
    fn direct_walk_keeps_the_requested_clock_across_midnight() {
        for (preference, fixed, expected) in [
            ("depart_at", "departureTime", "23:59:59"),
            ("arrive_by", "arrivalTime", "24:00:01"),
        ] {
            for ticks in [0, 1, 2, 3, 4, 7, 10, 14, 62, 123, 767, 4_999, 8_234] {
                let span = f64::from(ticks) / 4. / 60.;
                let (begin, end) = if preference == "depart_at" {
                    let t = 86399. / 60.;
                    (t, t + span)
                } else {
                    let t = 86401. / 60.;
                    (t - span, t)
                };
                let plan = json!({"mode":"walk", "departureMinutes":begin,
                  "arrivalMinutes":end, "durationMinutes":span, "legs":[{"kind":"walk",
                  "departureMinutes":begin,"arrivalMinutes":end,"durationMinutes":span}]});
                let raw = json!({"durationsMinutes":[[span]],"journeys":[[plan]]});
                let q = json!({"origins":[{}],"destinations":[{}],"time":expected,
                              "timePreference":preference,"includeJourneys":true});
                let projected = format("matrix", &q, &raw);
                let travel = &projected["journeys"][0][0];
                assert_eq!(travel[fixed], expected);
                assert_eq!(
                    travel["durationSeconds"],
                    projected["durationsSeconds"][0][0]
                );
                assert_eq!(
                    travel["durationSeconds"],
                    travel["legs"][0]["durationSeconds"]
                );
                assert_eq!(travel["durationSeconds"], travel["walkingSeconds"]);
                assert_eq!(travel["waitingSeconds"], 0);
            }
        }
    }

    #[test]
    fn duration_rows_create_a_journey_grid_only_for_journey_results() {
        let query = json!({"origins":[{},{}],"destinations":[{},{}]});
        let mut raw =
            json!({"rows":[{"originIndex":1,"destinationIndex":0,"durationMinutes":2.5}]});
        let result = format("matrix", &query, &raw);
        assert_eq!(
            result["durationsSeconds"],
            json!([[null, null], [150, null]])
        );
        assert!(result.get("journeys").is_none());
        raw["rows"][0]["journey"] = json!({"departure":10,"arrival":160,"legs":[]});
        let result = format_owned("matrix", &query, raw);
        assert_eq!(result["journeys"][1][0]["durationSeconds"], 150);
        assert_eq!(result["journeys"][0], json!([null, null]));
    }

    #[test]
    fn contiguous_walks_merge_with_components_and_weakest_quality() {
        let legs = vec![
            walk(
                "Park",
                "Concourse",
                "09:00:00",
                "09:01:00",
                "gtfs_pathway",
                Some(json!([[0, 0], [1, 0]])),
            ),
            walk(
                "Concourse",
                "Exit",
                "09:01:00",
                "09:02:00",
                "gtfs_pathway",
                Some(json!([[1, 0], [2, 0]])),
            ),
            walk(
                "Exit",
                "South",
                "09:02:00",
                "09:03:00",
                "osm",
                Some(json!([[2, 0], [3, 0]])),
            ),
        ];
        let merged = merge_walks(legs);
        assert_eq!(merged.len(), 1);
        let leg = &merged[0];
        assert_eq!(leg["from"]["name"], "Park");
        assert_eq!(leg["to"]["name"], "South");
        assert_eq!(leg["departureTime"], "09:00:00");
        assert_eq!(leg["arrivalTime"], "09:03:00");
        assert_eq!(leg["durationSeconds"], 180);
        assert_eq!(leg["distanceMeters"], 150);
        assert_eq!(leg["quality"]["geometrySource"], "osm_and_station_path");
        assert_eq!(leg["quality"]["streetGeometry"], "unverified");
        assert_eq!(leg["quality"]["stationPath"], "source_path");
        assert_eq!(
            leg["geometry"]["coordinates"],
            json!([[0, 0], [1, 0], [2, 0], [3, 0]])
        );
        assert_eq!(
            leg["components"],
            json!([{"type":"street","durationSeconds":60,"distanceMeters":50,"sources":["osm"]},
                {"type":"station","durationSeconds":120,"distanceMeters":100,"sources":["gtfs_pathway"]}])
        );
    }

    #[test]
    fn walks_stay_separate_across_waits_and_rides() {
        let gap = vec![
            walk("A", "B", "09:00:00", "09:01:00", "osm", None),
            walk("B", "C", "09:03:00", "09:04:00", "osm", None),
        ];
        assert_eq!(
            merge_walks(gap).len(),
            2,
            "a wait between walks stays visible"
        );
        let mixed = merge_walks(vec![
            walk(
                "A",
                "B",
                "09:00:00",
                "09:01:00",
                "osm",
                Some(json!([[0, 0], [1, 0]])),
            ),
            walk("B", "C", "09:01:00", "09:02:00", "gtfs_pathway", None),
        ]);
        assert_eq!(mixed.len(), 1, "missing geometry is not a break in walking");
        assert!(
            mixed[0].get("geometry").is_none(),
            "no partial path is published"
        );
        assert_eq!(mixed[0]["durationSeconds"], 120);
        assert_eq!(mixed[0]["distanceMeters"], 100);
        assert_eq!(mixed[0]["components"].as_array().unwrap().len(), 2);
        let unmapped = merge_walks(vec![
            walk("A", "B", "09:00:00", "09:01:00", "gtfs_pathway", None),
            walk("B", "C", "09:01:00", "09:02:00", "gtfs_pathway", None),
        ]);
        assert_eq!(unmapped.len(), 1);
        assert!(
            unmapped[0].get("geometry").is_none(),
            "absent geometry stays absent"
        );
        let ride = json!({"type":"transit","departureTime":"09:01:00","arrivalTime":"09:05:00"});
        let around = merge_walks(vec![
            walk("A", "B", "09:00:00", "09:01:00", "osm", None),
            ride,
            walk("C", "D", "09:05:00", "09:06:00", "osm", None),
        ]);
        assert_eq!(around.len(), 3);
    }

    #[test]
    fn merged_access_walks_keep_shared_services_on_the_transit_leg() {
        let mut raw = json!({"departure":0,"arrival":300,"legs":[
            {"kind":"walk","departure":0,"arrival":60,"geometrySource":"osm",
                "geometry":{"type":"LineString","coordinates":[[0,0],[1,0]]}},
            {"kind":"walk","departure":60,"arrival":120,"geometrySource":"gtfs_pathway"},
            {"kind":"ride","departure":120,"arrival":300,"routeId":"F"}
        ]});
        let mut alternative = raw.clone();
        alternative["legs"][2]["routeId"] = json!("E");
        raw["sharedLegAlternatives"] = json!({
            "options":[{"legIndex":2,"plan":alternative}],
            "frequencies":[{"legIndex":2,"departureCount":2}]
        });
        let result = route_journey(&mut raw, &json!({}), JourneyView::new(&json!({}), true));
        assert_eq!(result["legs"].as_array().unwrap().len(), 2);
        assert_eq!(
            result["sharedLegAlternatives"]["frequencies"][0]["legIndex"],
            1
        );
        let option = &result["sharedLegAlternatives"]["options"][0];
        assert_eq!(option["legIndex"], 1);
        assert_eq!(option["journey"]["legs"][1]["route"]["id"]["id"], "E");
        assert_eq!(option["journey"]["durationSeconds"], 300);
        assert!(option["journey"]["legs"][0].get("geometry").is_none());
    }

    /// Journeys written out around their shared rides are, byte for byte, the
    /// journeys of the ordinary Result.
    #[test]
    fn written_matrix_journeys_equal_the_ordinary_ones() {
        let ride = |trip: usize, from: &str, to: &str| {
            let at = 28_800 + 60 * trip;
            let mut ride = json!({"kind":"ride","departure":at,"arrival":at + 600,
                "routeId":"feed\u{1f}R","tripId":format!("feed\u{1f}{trip}"),"serviceId":"feed\u{1f}S",
                "route":{"type":3,"shortName":"","longName":"Long \"name\"","color":"FF0000"},
                "fromStopId":from,"toStopId":to,
                "from":{"stopId":from,"name":"From","coordinate":[-77.,38.]},
                "to":{"stopId":to,"name":"To","coordinate":[-77.01,38.01]},
                "intermediateStops":[{"stopId":"feed\u{1f}m","name":"M","coordinate":[-77.,38.],
                    "arrival":at + 60,"departure":at + 61}],
                "coordinates":[[-77.,38.],[-77.01,38.01]],"geometrySource":"gtfs_shape"});
            if trip % 2 == 1 {
                ride["inSeatSeconds"] = json!(30);
            }
            ride
        };
        let walk = |at: usize| {
            json!({"kind":"walk","departure":at,"arrival":at + 60,"distanceMeters":70.4,
                "from":{"coordinate":[-77.,38.]},"to":{"coordinate":[-77.001,38.]}})
        };
        let rides = vec![
            ride(0, "feed\u{1f}a", "feed\u{1f}b"),
            ride(1, "feed\u{1f}b", "feed\u{1f}c"),
            ride(2, "feed\u{1f}a", "feed\u{1f}c"),
        ];
        let outline = |number: usize| {
            json!({"kind":"ride","fromStopId":rides[number]["fromStopId"],
                "toStopId":rides[number]["toStopId"],"route":{"type":3},SHARED_RIDE:number})
        };
        // A ride at either end, between walks, alone, after another, or none.
        let shapes: [&[Option<usize>]; 6] = [
            &[Some(0)],
            &[Some(0), Some(1)],
            &[None, Some(2), None],
            &[Some(0), None, Some(2)],
            &[None, None, Some(1)],
            &[None],
        ];
        let journeys = |shared: bool, rows: usize, columns: usize| {
            let cell = |i: usize| {
                if i % 7 == 6 {
                    return Value::Null;
                }
                let legs = shapes[i % 7].iter().enumerate().map(|(at, leg)| match leg {
                    Some(ride) if shared => outline(*ride),
                    Some(ride) => rides[*ride].clone(),
                    None => walk(28_000 + 60 * at),
                });
                json!({"departure":28_000,"arrival":30_000,"transfers":0,
                    "legs":legs.collect::<Vec<_>>()})
            };
            Value::Array(
                (0..rows)
                    .map(|row| (0..columns).map(|j| cell(row * columns + j)).collect())
                    .collect(),
            )
        };
        for (rows, columns) in [(3, 7), (1, 131)] {
            // Named stops, a stop of another feed, and free coordinates.
            let end = |i: usize| match i % 4 {
                0 => json!({"stopId":"feed\u{1f}a","name":"Origin \u{e9}"}),
                1 => json!({"stopId":"feed\u{1f}c"}),
                2 => json!({"coordinate":[-77.,38.],"name":"Home"}),
                _ => json!({"coordinate":[-77.02,38.]}),
            };
            for geometry in [false, true] {
                for encoding in ["json", "base64"] {
                    let request = json!({"origins":(0..rows).map(end).collect::<Vec<_>>(),
                        "destinations":(0..columns).map(end).collect::<Vec<_>>(),
                        "includeJourneys":true,"includeGeometry":geometry,
                        "arrayEncoding":encoding,"serviceDate":"2026-01-05"});
                    let raw = |shared: bool| {
                        json!({"kind":"matrix","mode":"transit",
                            "durationsMinutes":vec![vec![5; columns]; rows],
                            "journeys":journeys(shared, rows, columns)})
                    };
                    let mut expected = format_owned("matrix", &request, raw(false));
                    let expected_journeys = expected
                        .as_object_mut()
                        .unwrap()
                        .remove("journeys")
                        .unwrap();
                    assert!(expected_journeys[0][1]["legs"][0]["route"].is_object());
                    let mut shared = raw(true);
                    shared["rides"] = json!(rides);
                    let (mut result, written) = format_written("matrix", &request, shared);
                    // Every Result has an identifier of its own.
                    result["meta"]["requestId"] = expected["meta"]["requestId"].clone();
                    assert_eq!(result, expected);
                    let mut text = Vec::new();
                    written.unwrap().write(&mut text).unwrap();
                    assert_eq!(
                        String::from_utf8(text).unwrap(),
                        format!("\"journeys\":{expected_journeys}")
                    );
                }
            }
        }
        // An ordinary Matrix writes nothing beside its Result.
        let request = json!({"origins":[],"destinations":[]});
        assert!(format_written("matrix", &request, json!({})).1.is_none());
    }

    #[test]
    fn parallel_matrix_projection_preserves_order_nulls_and_geometry() {
        for (rows, columns) in [(128, 1), (1, 128), (17, 17)] {
            for geometry in [false, true] {
                let view = JourneyView::new(&Value::Null, geometry);
                let mut input = (0..rows).map(|row| Value::Array((0..columns).map(|column| {
                    let i = row * columns + column;
                    if i % 7 == 0 { return Value::Null; }
                    json!({"departureMinutes":i,"arrivalMinutes":i + 2,"transfers":0,
                        "legs":[{"kind":"ride","departureMinutes":i,"arrivalMinutes":i + 2,
                            "fromStopId":"feed\u{1f}a","toStopId":"feed\u{1f}b","tripId":format!("trip-{i}"),
                            "coordinates":[[-77.,38.],[-77.01,38.01]]}]})
                }).collect())).collect::<Vec<_>>();
                let expected = input
                    .clone()
                    .iter_mut()
                    .map(|row| {
                        Value::Array(
                            row.as_array_mut()
                                .unwrap()
                                .iter_mut()
                                .map(|cell| journey(cell, view))
                                .collect(),
                        )
                    })
                    .collect::<Vec<_>>();
                assert_eq!(project_values(&mut input, view, journey_row), expected);
            }
        }
    }

    use super::*;
    #[test]
    fn complete_query_identity() {
        let q = json!({"origin":{"stopId":"A"},"destination":{"stopId":"B"},
            "scenario":{"services":[{"id":"S","headwayMinutes":10}]},
            "via":[{"stopId":"C"},{"stopId":"D"}],"alternatives":3});
        let identity = |request: &Value, revision: &Value, raw: &Value| {
            query_fingerprint("route", request, revision, raw)
        };
        let revision = json!("city-1");
        let base = identity(&q, &revision, &Value::Null);
        for (field, value) in [
            (
                "scenario",
                json!({"services":[{"id":"S","headwayMinutes":15}]}),
            ),
            ("via", json!([{"stopId":"D"},{"stopId":"C"}])),
            ("alternatives", json!(4)),
            ("realtimeSnapshot", json!({"tripUpdates":[]})),
            ("alternativeRanking", json!("fewest_transfers")),
        ] {
            let mut changed = q.clone();
            changed[field] = value;
            assert_ne!(base, identity(&changed, &revision, &Value::Null), "{field}");
        }
        assert_ne!(base, identity(&q, &json!("city-2"), &Value::Null));
        let live = |id| json!({"diagnostics":{"realtime":{"snapshot":{"id":id}}}});
        assert_ne!(
            identity(&q, &revision, &live("one")),
            identity(&q, &revision, &live("two"))
        );
        let mut display = q.clone();
        display["id"] = json!("another display id");
        display["diagnostics"] = json!("trace");
        display["includeGeometry"] = json!(false);
        display["includeIntermediateStops"] = json!(false);
        assert_eq!(base, identity(&display, &revision, &Value::Null));
    }
    #[test]
    fn missing_station_coordinates_and_walking_alternatives() {
        let q = json!({"origin":{"coordinate":[-77.,39.]},"destination":{"stopId":"B"}});
        let walk = json!({"status":"ready","departureMinutes":480,"arrivalMinutes":510,
            "legs":[{"kind":"walk","departureMinutes":480,"arrivalMinutes":510,
                "coordinates":[[-77.,39.],[-77.01,39.01]]}]});
        let mut transit = json!({"status":"ready","departureMinutes":480,"arrivalMinutes":500,
            "legs":[{"kind":"ride","fromStopId":"A","toStopId":"B",
                "from":{"coordinate":[null,null]},"to":{"coordinate":[-77.01,39.01]},
                "coordinates":[[-77.,39.],[null,null],[-77.01,39.01]],
                "intermediateStops":[{"stopId":"interior","name":"Concourse","coordinate":[null,null],"arrival":29400,"departure":29400}],
                "departureMinutes":480,"arrivalMinutes":500}]});
        transit["choices"] = json!([transit.clone(), walk.clone(), walk]);
        let result = format("route", &q, &transit);
        let ride = &result["journey"]["legs"][0];
        assert_eq!(ride["from"]["stop"]["id"], "A");
        assert!(ride["from"].get("coordinate").is_none());
        assert!(ride.get("geometry").is_none());
        assert_eq!(ride["intermediateStops"][0]["stop"]["id"], "interior");
        assert!(ride["intermediateStops"][0].get("coordinate").is_none());
        assert_eq!(result["alternatives"].as_array().unwrap().len(), 1);
        let alternative = &result["alternatives"][0]["legs"][0];
        // Public numbers use their integral form; compare like with like.
        let public = |mut v: Value| {
            clean(&mut v);
            v
        };
        assert_eq!(alternative["from"], public(point(&q["origin"])));
        assert_eq!(alternative["to"], public(point(&q["destination"])));
        assert_eq!(
            alternative["geometry"]["coordinates"],
            public(walk["legs"][0]["coordinates"].clone())
        );
        let mut walking_primary = walk.clone();
        walking_primary["choices"] = json!([walk]);
        assert!(
            format("route", &q, &walking_primary)
                .get("alternatives")
                .is_none()
        );
    }
    #[test]
    fn parallel_clean_matches_cleaning_each_value() {
        let cell = |i: usize, points: usize| {
            json!({"durationSeconds":i as f64,"distance":i as f64 + 0.25,"trip":4294967295u64,
                "legs":[{"coordinates":vec![[1.0, 2.5]; points],"seconds":[60.0, 61.5]}],"n":i})
        };
        for points in [0, 100] {
            for n in [2_usize, 127, 128, 129, 1000, 4097] {
                let items: Vec<Value> = (0..n)
                    .map(|i| {
                        if i.is_multiple_of(5) {
                            Value::Null
                        } else {
                            cell(i, points)
                        }
                    })
                    .collect();
                assert_eq!(values_per_task(&items), Some(RESULTS_PER_TASK));
                assert_eq!(values_per_task(&[json!([null]), json!(items)]), Some(1));
                let mut expected = items.clone();
                for item in &mut expected {
                    clean(item);
                }
                let mut actual = json!({"journeys":[items.clone()],"rows":items});
                clean(&mut actual);
                assert_eq!(
                    actual,
                    json!({"journeys":[expected.clone()],"rows":expected})
                );
                assert_eq!(actual["rows"][1]["durationSeconds"].as_u64(), Some(1));
                assert_eq!(
                    actual["rows"][1]["legs"][0]["seconds"][0].as_u64(),
                    Some(60)
                );
            }
        }
        // A route's coordinate pairs stay on the calling thread.
        for inner in [
            json!([-71.05, 42.36]),
            json!([[-71.05, 42.36]]),
            json!(1),
            json!(null),
        ] {
            assert_eq!(values_per_task(&vec![inner; 5000]), None);
        }
    }
    #[test]
    fn clean_journey_and_opt_in_trace() {
        let q =
            json!({"time":"25:00","serviceDate":"2026-10-05","origin":{"stopId":"mbta\u{001f}A"}});
        let raw = json!({"status":"ready","departure":90000,"arrival":90660,"walkingSeconds":60,"waitingSeconds":0,"rideSeconds":600,"boardings":1,"legs":[{"kind":"ride","fromStopId":"mbta\u{001f}A","toStopId":"mbta\u{001f}B","tripId":"mbta\u{001f}T","routeId":"mbta\u{001f}R","departure":90060,"arrival":90660,"trip":4294967295u64}],"diagnostics":{"native":{"scannedDepartures":12.0}},"warnings":["global limitation"]});
        let out = format("route", &q, &raw);
        assert_eq!(out["journey"]["arrivalTime"], "25:11:00");
        assert_eq!(out["journey"]["durationSeconds"], 660);
        assert_eq!(
            out["journey"]["legs"][0]["from"]["stop"],
            json!({"feed":"mbta","id":"A"})
        );
        assert!(out.get("diagnostics").is_none());
        assert!(out.get("warnings").is_none());
        assert!(!out.to_string().contains("4294967295"));
        assert!(!out.to_string().contains("\\u001f"));
        let mut debug = q.clone();
        debug["diagnostics"] = json!("trace");
        let trace = format("route", &debug, &raw);
        assert_eq!(trace["trace"], raw);
        assert_eq!(trace["diagnostics"]["scannedDepartures"].as_u64(), Some(12));
        assert_eq!(
            trace["meta"]["queryFingerprint"],
            out["meta"]["queryFingerprint"]
        );
        assert_ne!(trace["meta"]["requestId"], out["meta"]["requestId"]);
        let mut with_choices = raw.clone();
        let mut later = raw.clone();
        later["arrival"] = json!(90720);
        with_choices["choices"] = json!([raw.clone(), raw, later.clone(), later]);
        let choices = format("route", &q, &with_choices);
        assert_eq!(choices["journey"], out["journey"]);
        assert_eq!(choices["alternatives"].as_array().unwrap().len(), 1);
        assert_eq!(choices["alternatives"][0]["arrivalTime"], "25:12:00");
    }
    #[test]
    fn public_ids_round_trip_and_options_validate() {
        let mut q = json!({"origin":{"stop":{"feed":"mbta","id":"A:B"}}});
        normalize_points(&mut q).unwrap();
        assert_eq!(q["origin"]["stopId"], "mbta\u{001f}A:B");
        assert!(validate(&json!({"diagnostics":true})).is_err());
        assert!(validate(&json!({"includeGeometry":"false"})).is_err());
    }
}

pub fn error(message: &str) -> Value {
    let (code, public_message) = if message.starts_with("Wheelchair routing is unsupported")
        || message.starts_with("Driving is not prepared")
    {
        ("unsupported_mode", message)
    } else if message.contains(crate::deadline::MESSAGE) {
        ("deadline_exceeded", message)
    } else if message.starts_with("Unknown scenarioId") {
        ("scenario_not_found", message)
    } else if message.starts_with("Unknown stop") {
        (
            "stop_not_found",
            "A requested stop is not present in this City.",
        )
    } else if message.contains("No such file") || message.contains("file not found") {
        (
            "file_not_found",
            "The requested input or City file was not found.",
        )
    } else if message.contains("Permission denied") {
        (
            "permission_denied",
            "VIGO cannot read or write a required file.",
        )
    } else if message.contains("os error")
        || message.contains("SQLite")
        || message.contains("SQLITE")
    {
        (
            "city_unavailable",
            "The City could not be opened. Check its files and rebuild if necessary.",
        )
    } else {
        ("invalid_request", message)
    };
    json!({"schema":"vigo.error.v1","status":"error","error":{"code":code,"message":public_message}})
}

pub fn compare(before: &Value, after: &Value) -> Result<Value, String> {
    if before["schema"] != after["schema"] {
        return Err("compare requires results from the same query family".into());
    }
    let assumptions = &before["meta"]["assumptionsFingerprint"];
    if assumptions.as_str().is_none_or(str::is_empty)
        || assumptions != &after["meta"]["assumptionsFingerprint"]
    {
        return Err("Comparison requires matching routing assumptions; recompute older results with the same request settings".into());
    }
    let schema = before["schema"].as_str().unwrap_or("");
    let mut out = json!({"schema":"vigo.compare.v1","status":"ok","beforeStatus":before["status"],"afterStatus":after["status"],
        "cityRevisions":{"before":before["meta"]["cityRevision"],"after":after["meta"]["cityRevision"]}});
    if schema == "vigo.route.v1" {
        out["durationChangeSeconds"] = match (
            before["journey"]["durationSeconds"].as_i64(),
            after["journey"]["durationSeconds"].as_i64(),
        ) {
            (Some(a), Some(b)) => json!(b - a),
            _ => Value::Null,
        };
        out["transferChange"] = match (
            before["journey"]["transfers"].as_i64(),
            after["journey"]["transfers"].as_i64(),
        ) {
            (Some(a), Some(b)) => json!(b - a),
            _ => Value::Null,
        };
        return Ok(out);
    }
    let (a, b) = match schema {
        "vigo.reach.v1" => {
            for key in ["width", "height", "bounds"] {
                if before["surface"][key] != after["surface"][key] {
                    return Err("Reach results require the same grid".into());
                }
            }
            (
                &before["surface"]["valuesSeconds"],
                &after["surface"]["valuesSeconds"],
            )
        }
        "vigo.matrix.v1" => {
            for key in ["origins", "destinations"] {
                if before["query"][key] != after["query"][key] {
                    return Err("Matrix results require the same ordered endpoints".into());
                }
            }
            (&before["durationsSeconds"], &after["durationsSeconds"])
        }
        _ => return Err("Unsupported public result schema for compare".into()),
    };
    fn flatten(v: &Value, out: &mut Vec<Option<i64>>) -> Result<(), String> {
        if let Some(a) = v.as_array() {
            for x in a {
                flatten(x, out)?;
            }
        } else if v.is_null() {
            out.push(None);
        } else if let Some(n) = v.as_i64().filter(|n| *n >= 0) {
            out.push(Some(n));
        } else {
            return Err("Comparison values must be nonnegative integer seconds or null".into());
        }
        Ok(())
    }
    let read = |result: &Value, cells: &Value| -> Result<Vec<Option<i64>>, String> {
        if schema == "vigo.matrix.v1" && result["arrayEncoding"] == "i32le-base64" {
            let count = ["origins", "destinations"]
                .iter()
                .try_fold(1usize, |n, key| {
                    n.checked_mul(result["query"][key].as_array()?.len())
                })
                .ok_or("Invalid packed matrix dimensions")?;
            let text = cells.as_str().ok_or("Missing packed matrix")?;
            let len = count
                .checked_mul(4)
                .ok_or("Invalid packed matrix dimensions")?;
            if base64::encoded_len(len, true) != Some(text.len()) {
                return Err("Packed matrix dimensions differ".into());
            }
            let bytes = STANDARD
                .decode(text)
                .map_err(|_| "Invalid packed matrix base64")?;
            if bytes.len() != len {
                return Err("Packed matrix dimensions differ".into());
            }
            return bytes
                .chunks_exact(4)
                .map(|part| match i32::from_le_bytes(part.try_into().unwrap()) {
                    -1 => Ok(None),
                    n if n >= 0 => Ok(Some(i64::from(n))),
                    _ => Err("Invalid packed duration".into()),
                })
                .collect();
        }
        if !cells.is_array() {
            return Err("Comparison requires result arrays".into());
        }
        let mut values = Vec::new();
        flatten(cells, &mut values)?;
        Ok(values)
    };
    let (av, bv) = (read(before, a)?, read(after, b)?);
    if av.len() != bv.len() || av.is_empty() {
        return Err("Comparison dimensions differ or are empty".into());
    }
    if schema == "vigo.reach.v1"
        && before["surface"]["width"]
            .as_u64()
            .zip(before["surface"]["height"].as_u64())
            .is_none_or(|(w, h)| w == 0 || h == 0 || w.checked_mul(h) != Some(av.len() as u64))
    {
        return Err("Invalid Reach dimensions".into());
    }
    let (mut common, mut newly, mut lost, mut faster, mut slower, mut sum) = (0, 0, 0, 0, 0, 0i64);
    for (a, b) in av.into_iter().zip(bv) {
        match (a, b) {
            (Some(a), Some(b)) => {
                common += 1;
                sum += b - a;
                if b < a {
                    faster += 1;
                } else if b > a {
                    slower += 1;
                }
            }
            (None, Some(_)) => newly += 1,
            (Some(_), None) => lost += 1,
            _ => (),
        }
    }
    out["counts"] = json!({"comparable":common,"faster":faster,"slower":slower,"unchanged":common-faster-slower,"newlyReachable":newly,"noLongerReachable":lost});
    out["meanChangeSeconds"] = if common > 0 {
        json!(sum as f64 / common as f64)
    } else {
        Value::Null
    };
    Ok(out)
}

fn public_sources(v: &Value) -> Value {
    let gtfs = v["gtfs"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|s| json!({"name":s["name"],"feed":pick(s,&["scope","feed"])}))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({"gtfs":gtfs,"osm":if v["osm"].is_object() {json!({"name":v["osm"]["name"]})}else{Value::Null}})
}

#[cfg(test)]
mod regressions {
    use super::*;
    #[test]
    fn no_journey_stays_null() {
        let result = format(
            "route",
            &json!({}),
            &json!({"status":"blocked","reason":"no_path"}),
        );
        assert_eq!(result["status"], "not_found");
        assert!(result["journey"].is_null());
    }
    #[test]
    fn compare_rejects_incompatible_grids() {
        let a = json!({"schema":"vigo.reach.v1","meta":{"assumptionsFingerprint":"fixture"},"surface":{"width":1,"height":1,"bounds":[0,0,1,1],"valuesSeconds":[100]}});
        let mut b = a.clone();
        b["surface"]["valuesSeconds"] = json!([80]);
        assert_eq!(compare(&a, &b).unwrap()["meanChangeSeconds"], -20.);
        b["surface"]["width"] = json!(2);
        assert!(compare(&a, &b).is_err());
    }
}

/// A terminal view over the public result, never over engine structs.
pub fn text(result: &Value) -> Option<String> {
    if result["schema"] != "vigo.route.v1" || result.get("diagnostics").is_some() {
        return None;
    }
    if result["status"] == "not_found" {
        return Some("No journey found within the requested constraints.\n".into());
    }
    let j = &result["journey"];
    let mut text = format!(
        "{} → {} · {:.1} min · {} transfer(s)\n",
        j["departureTime"].as_str()?,
        j["arrivalTime"].as_str()?,
        j["durationSeconds"].as_f64()? / 60.,
        j["transfers"]
    );
    for leg in j["legs"].as_array()? {
        if leg["durationSeconds"] == 0 {
            continue;
        }
        let label = if leg["type"] == "transit" {
            leg["route"]["name"].as_str().unwrap_or("Transit")
        } else {
            leg["type"].as_str().unwrap_or("Travel")
        };
        let from = leg["from"]["name"].as_str().unwrap_or("Origin");
        let to = leg["to"]["name"].as_str().unwrap_or("Destination");
        text.push_str(&format!(
            "  {}  {}  {} → {} ({:.1} min)\n",
            leg["departureTime"].as_str().unwrap_or(""),
            label,
            from,
            to,
            leg["durationSeconds"].as_f64().unwrap_or(0.) / 60.
        ));
    }
    if let Some(warnings) = result["warnings"].as_array() {
        for warning in warnings {
            if let Some(message) = warning["message"].as_str() {
                text.push_str(&format!("Note: {message}\n"));
            }
        }
    }
    Some(text)
}

#[cfg(any(feature = "node", feature = "standalone", test))]
pub(crate) fn select_detailed_indices(
    request: &Value,
    mut primary: Value,
    choices: &mut [Value],
    status: &Value,
) -> Result<(Vec<usize>, Value), String> {
    let options = crate::route_alternatives::parse(request)?.ok_or("alternatives are required")?;
    let search = options.descriptor(status);
    let view = JourneyView::new(request, true);
    let primary = route_journey(&mut primary, request, view);
    let mut projected = Vec::with_capacity(choices.len());
    for (index, choice) in choices.iter_mut().enumerate() {
        let mut public = route_journey(choice, request, view);
        if public.is_null() || public == primary {
            continue;
        }
        // The selector deduplicates ride identities in stable rank order,
        // so an identical public candidate can never displace its first copy.
        public["__detailIndex"] = json!(index);
        projected.push(public);
    }
    let selected = crate::route_alternatives::select(&primary, projected, &search);
    let indices = selected
        .iter()
        .map(|public| {
            public["__detailIndex"]
                .as_u64()
                .expect("selector preserves index") as usize
        })
        .collect();
    Ok((indices, search))
}

/// The Node caller already owns every raw journey. Return only positions.
#[cfg(any(feature = "node", test))]
pub(crate) fn detailed_choice_indices(input: &mut Value) -> Result<Value, String> {
    let choices = input["choices"].take();
    let Value::Array(mut choices) = choices else {
        return Err("choices must be an array".into());
    };
    let primary = if let Some(i) = input["primaryChoiceIndex"].as_u64() {
        let i = usize::try_from(i).map_err(|_| "Invalid primary choice index")?;
        choices
            .get_mut(i)
            .ok_or("Invalid primary choice index")?
            .take()
    } else {
        input["primary"].take()
    };
    let (indices, search) = select_detailed_indices(
        &input["request"],
        primary,
        &mut choices,
        &input["alternativeSearch"],
    )?;
    Ok(json!({"indices":indices,"alternativeSearch":search}))
}

#[cfg(test)]
mod detailed_choice_tests {
    use super::*;

    #[test]
    fn selected_choices_retain_raw_details_and_public_order() {
        let plan = |trip: &str, arrival: u64| {
            json!({
                "status":"ready","departure":28800,"arrival":arrival,
                "walkingSeconds":0,"waitingSeconds":0,"rideSeconds":arrival-28800,"boardings":1,
                "legs":[{"kind":"ride","fromStopId":"A","toStopId":"B","tripId":trip,
                    "routeId":"R","departure":28800,"arrival":arrival}],
                "retainedDetail":{"nested":[1,2,3]}
            })
        };
        let primary = plan("first", 29400);
        let later = plan("later", 30000);
        let latest = plan("latest", 30600);
        let raw = json!({"kind":"route","result":primary,
            "choices":[latest,later,primary,later],"alternativeSearch":{"status":"complete"}});
        let request = json!({"alternatives":1,"alternativeRanking":"ranked"});
        let mut input = json!({"request":request,"alternativeSearch":raw["alternativeSearch"],
            "choices":raw["choices"],"primaryChoiceIndex":2});
        let indices = detailed_choice_indices(&mut input).unwrap();
        let chosen: Vec<Value> = indices["indices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| raw["choices"][i.as_u64().unwrap() as usize].clone())
            .collect();
        let selected = json!({"choices":chosen,"alternativeSearch":indices["alternativeSearch"]});
        assert_eq!(selected["choices"], json!([later]));
        assert_eq!(selected["alternativeSearch"]["maximumJourneys"], 2);
        assert!(!selected.to_string().contains("__detailIndex"));
        let mut projected = raw.clone();
        projected["choices"] = selected["choices"].clone();
        projected["alternativeSearch"] = selected["alternativeSearch"].clone();
        assert_eq!(
            format_owned("route", &request, raw)["alternatives"],
            format_owned("route", &request, projected)["alternatives"]
        );
    }
}

/// Routing assumptions shared by raw and public comparisons. Scenario and live
/// observations are the compared interventions; output options do not affect costs.
pub(crate) fn comparison_fingerprint(kind: &str, request: &Value, revision: &Value) -> String {
    const EXCLUDED: [&str; 20] = [
        "arrayEncoding",
        "id",
        "kind",
        "diagnostics",
        "includeGeometry",
        "includeIntermediateStops",
        "includeLimitations",
        "scenario",
        "scenarioId",
        "realtimeSnapshot",
        "trafficSnapshot",
        "traffic",
        "dataMode",
        "routingDataMode",
        "includeJourneys",
        "reachFormat",
        "surfaceReuse",
        "includeDisplaySurface",
        "deadlineMs",
        "realtimeGeneration",
    ];
    let excluded = if kind == "matrix" {
        &EXCLUDED[..]
    } else {
        &EXCLUDED[1..]
    };
    if let Some(bytes) = borrowed_identity(kind, request, revision, excluded, None, true) {
        return format!("{:x}", Sha256::digest(bytes));
    }
    // Snapshots and scenarios are excluded, so they are never copied.
    let assumptions = without(request, excluded).map_or_else(
        || {
            let mut assumptions = request.clone();
            let _ = normalize_points(&mut assumptions);
            if let Some(values) = assumptions.as_object_mut() {
                for key in excluded {
                    values.remove(*key);
                }
            }
            assumptions
        },
        |mut assumptions| {
            let _ = normalize_points(&mut assumptions);
            assumptions
        },
    );
    let mut identity = json!({"version":"vigo.assumptions.v1","kind":kind,"cityRevision":revision,"engineVersion":env!("CARGO_PKG_VERSION")});
    identity["query"] = assumptions;
    digest(&identity)
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;

    // The fingerprints as first defined: copy the whole request, canonicalize
    // stop references, then drop the excluded keys.
    fn reference(kind: &str, request: &Value, revision: &Value, raw: &Value) -> [String; 2] {
        let mut query = request.clone();
        let _ = normalize_points(&mut query);
        for k in [
            "id",
            "kind",
            "diagnostics",
            "includeGeometry",
            "includeIntermediateStops",
            "reachFormat",
            "includeLimitations",
        ] {
            query.as_object_mut().unwrap().remove(k);
        }
        let kind_name = if kind == "isochrone" { "reach" } else { kind };
        let mut identity = json!({"kind":kind_name,"query":query,"cityRevision":revision,"engineVersion":env!("CARGO_PKG_VERSION")});
        if let Some(id) = raw["diagnostics"]["realtime"]["snapshot"]["id"].as_str() {
            identity["liveSnapshotId"] = json!(id);
        }
        let mut assumptions = request.clone();
        let _ = normalize_points(&mut assumptions);
        for k in [
            "id",
            "kind",
            "diagnostics",
            "includeGeometry",
            "includeIntermediateStops",
            "includeLimitations",
            "scenario",
            "scenarioId",
            "realtimeSnapshot",
            "trafficSnapshot",
            "traffic",
            "dataMode",
            "routingDataMode",
            "includeJourneys",
            "reachFormat",
            "surfaceReuse",
        ] {
            assumptions.as_object_mut().unwrap().remove(k);
        }
        [
            digest(&identity),
            digest(
                &json!({"version":"vigo.assumptions.v1","kind":kind,"query":assumptions,"cityRevision":revision,"engineVersion":env!("CARGO_PKG_VERSION")}),
            ),
        ]
    }

    #[test]
    fn fingerprints_match_their_whole_request_definition() {
        let snapshot = json!({"feedTimestamp":1,"tripUpdates":[{"tripId":"T","delaySeconds":60,
            "stopTimeUpdates":[{"stopId":"A","arrival":{"delay":60}}]}]});
        let stop = json!({"stop":{"feed":"f","id":"A"}});
        let requests = [
            json!({"origin":[0,0],"destination":stop,"realtimeSnapshot":snapshot,"id":"x","diagnostics":"trace"}),
            json!({"origin":stop,"destination":[1,1],"realtimeSnapshot":null}),
            json!({"origin":stop,"realtimeSnapshot":snapshot,"scenario":{"services":[{"stops":[stop]}]}}),
            json!({"origin":{"stop":{"id":""}},"realtimeSnapshot":snapshot,"zone":stop}),
            json!({"origin":[0,0],"realtimeSnapshot":{"stop":{"id":"A"}}}),
            json!({"origin":[0,0],"note":"\u{0}vigo.fingerprint.snapshot\u{0}","realtimeSnapshot":snapshot}),
            json!({"origin":[0,0],"diagnostics":{"stop":{"id":""}},"realtimeSnapshot":snapshot}),
            json!({"origin":[0,0]}),
        ];
        let raw = json!({"diagnostics":{"realtime":{"snapshot":{"id":"live-1"}}}});
        for request in &requests {
            for (kind, raw) in [("route", &json!({})), ("isochrone", &raw)] {
                let revision = json!("rev");
                assert_eq!(
                    [
                        query_fingerprint(kind, request, &revision, raw),
                        comparison_fingerprint(kind, request, &revision),
                    ],
                    reference(kind, request, &revision, raw),
                    "{request}"
                );
            }
        }
    }
}
