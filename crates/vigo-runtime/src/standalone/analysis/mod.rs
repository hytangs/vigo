//! The versioned analytical stream used by the Python SDK. It shares the
//! standalone City's query path with HTTP and the CLI. Resolve stop labels
//! from the open City once per endpoint and present the detailed result here.
mod matrix;
mod reach;
mod route;
mod scenario;

use super::{City, Result, fail, query::Options};
use chrono::{Datelike, NaiveDate, Weekday};
use serde_json::{Value, json};
use std::time::Instant;

fn copy_fields(to: &mut Value, from: &Value, keys: &[&str]) {
    for k in keys {
        if let Some(value) = from.get(*k) {
            to[*k] = value.clone();
        }
    }
}

fn point(city: &City, raw: &Value, label: &str) -> Result<Value> {
    let name = raw["label"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if let Some(id) = raw
        .as_str()
        .or(raw["stopId"].as_str())
        .or(raw["stop"].as_str())
    {
        let id = id.trim();
        let stop = city.stop(id)?;
        if !stop.lon.is_finite() || !stop.lat.is_finite() {
            return fail("Selected stop has no source coordinate");
        }
        let fallback = if stop.name.is_empty() { id } else { &stop.name };
        Ok(
            json!({"stopId":id, "coordinate":[numeric(stop.lon),numeric(stop.lat)],
            "label":name.unwrap_or(fallback), "source":"stop"}),
        )
    } else {
        let coordinate = city.point(raw)?.coordinate;
        let source = match raw["source"].as_str() {
            Some("search") => "search",
            Some("stop") => "stop",
            _ => "map",
        };
        Ok(
            json!({"coordinate":coordinate.map(numeric),"label":name.unwrap_or(label),"source":source}),
        )
    }
}

fn elapsed(start: Instant) -> Value {
    numeric((start.elapsed().as_secs_f64() * 1e6).round() / 1000.)
}

fn remove(v: &mut Value, key: &str) -> Option<Value> {
    v.as_object_mut()?.remove(key)
}

fn default(v: &mut Value, key: &str, value: impl Into<Value>) {
    if v.get(key).is_none() {
        v[key] = value.into();
    }
}

// The analytical CLI serializes integral floats as integers. Keep request
// identity stable across e.g. Python 3.0 and JSON 3, without rounding a
// fractional distance or changing numbers outside the safe integer range.
pub(super) fn numeric(n: f64) -> Value {
    integer(n).map_or_else(|| Value::from(n), Value::from)
}

fn integer(n: f64) -> Option<i64> {
    (n.fract() == 0. && n.abs() < 9_007_199_254_740_992.).then_some(n as i64)
}

fn normalize_numbers(value: &mut Value) {
    match value {
        Value::Number(n) if n.is_f64() => {
            if let Some(i) = n.as_f64().and_then(integer) {
                *value = Value::from(i);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_numbers),
        Value::Object(fields) => fields.values_mut().for_each(normalize_numbers),
        _ => (),
    }
}

fn common_query(q: &mut Value) -> Result<Value> {
    let date: NaiveDate = q["serviceDate"]
        .as_str()
        .ok_or("serviceDate is required")?
        .parse()?;
    let day = match date.weekday() {
        Weekday::Sat => "saturday",
        Weekday::Sun => "sunday",
        _ => "weekday",
    };
    let opt = Options::parse_limited(q, 4319.)?;
    remove(q, "time");
    q["timeMinutes"] = numeric(opt.time / 60.);
    default(q, "mode", "transit");
    default(q, "routingDataMode", "scheduled");
    default(q, "maxWalkKm", 1.2);
    let mut query = json!({"timePreference":if opt.arrive {"arrive"}else{"depart"},
        "serviceDay":day});
    copy_fields(
        &mut query,
        q,
        &[
            "mode",
            "serviceDate",
            "timeMinutes",
            "routingDataMode",
            "maxWalkKm",
            "maxTransfers",
        ],
    );
    if q["kind"] != "reach" {
        if q["kind"] == "matrix"
            && let Some(limit) = remove(q, "maxDistanceKm")
        {
            default(q, "maxStreetKm", limit);
        }
        default(
            q,
            "maxStreetKm",
            if q["mode"] == "drive" { 750 } else { 50 },
        );
        default(q, "horizonMinutes", 480);
        default(q, "disableCache", false);
        query["objective"] = json!("earliest_arrival");
        copy_fields(
            &mut query,
            q,
            &[
                "horizonMinutes",
                "disableCache",
                "allowStreetTransfers",
                "minimumTransferBufferMinutes",
                "arrivalBufferMinutes",
            ],
        );
    }
    Ok(query)
}

fn distribution(city: &mut City, kind: &str, q: &mut Value) -> Result<Value> {
    // The simulation's request fingerprint includes caller IDs. Don't add
    // labels or ordinary query defaults to a sampled distribution.
    if kind == "matrix" {
        for key in ["origins", "destinations"] {
            for entry in q[key]
                .as_array_mut()
                .ok_or("Matrix requires point arrays")?
            {
                if let Some(mut p) = remove(entry, "point") {
                    if p.is_string() {
                        p = json!({"stopId":p});
                    }
                    if !p.is_object() {
                        return fail("Invalid Matrix point");
                    }
                    if let Some(id) = remove(&mut p, "stop") {
                        p["stopId"] = id;
                    }
                    if let Some(id) = remove(entry, "id") {
                        p["id"] = id;
                    }
                    *entry = p;
                }
            }
        }
    }
    city.execute_detailed(kind, q)
}

pub(super) fn execute(
    runtime: &mut super::collection::Runtime,
    kind: &str,
    q: &mut Value,
    sequence: u64,
    open_ms: f64,
) -> Result<Value> {
    let super::collection::Runtime::Single(city) = runtime else {
        return fail("Analysis requires a single prepared City");
    };
    city.adopt_prepared();
    let started = Instant::now();
    if !matches!(kind, "route" | "matrix" | "reach") {
        return fail("Analysis requires route, matrix or reach");
    }
    let id = remove(q, "id");
    normalize_numbers(q);
    if crate::presentation::names_stops(q) {
        crate::presentation::normalize_points(q)?;
    }
    if remove(q, "objective").is_some_and(|v| v != "earliest_arrival") {
        return fail("objective must be earliest_arrival");
    }
    let mut result = if q.get("monteCarlo").is_some() {
        distribution(city, kind, q)?
    } else {
        let query = common_query(q)?;
        let mut trace = json!({"schemaVersion":format!("vigo.result.{kind}.v1"),
            "productVersion":env!("CARGO_PKG_VERSION"),"apiVersion":"1.0","resultSchemaVersion":1,
            "kind":kind,"status":"ready","warnings":[],"timing":{}});
        let mut identity = json!({});
        copy_fields(
            &mut identity,
            &city.manifest,
            &["name", "revisionId", "accessibility"],
        );
        trace["city"] = identity;
        trace["query"] = query;
        match kind {
            "route" => route::run(city, q, &mut trace)?,
            "matrix" => matrix::run(city, q, &mut trace, started)?,
            _ => reach::run(city, q, &mut trace)?,
        }
        let mut envelope = json!({"status":"ok"});
        envelope["trace"] = trace;
        envelope
    };
    result["schema"] = json!("vigo.analysis.v1");
    let trace = &mut result["trace"];
    trace["sequence"] = json!(sequence);
    if let Some(id) = id {
        if trace["schema"] == "vigo.distribution.v1" {
            trace["meta"]["requestId"] = id.clone();
        }
        trace["id"] = id;
    }
    // Preserve the Python types of counters and whole-minute fields
    // even for native arrays and diagnostics copied through without edits.
    normalize_numbers(trace);
    trace["timing"]["openMs"] = numeric(open_ms);
    if kind != "matrix" || q.get("monteCarlo").is_some() {
        trace["timing"]["endToEndMs"] = elapsed(started);
    }
    Ok(result)
}
