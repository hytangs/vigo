use super::super::studio;
use super::{City, Result, copy_fields, default, elapsed, fail, point, remove};
use crate::decimal_rounding::rounded;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Instant;

fn endpoints(city: &City, q: &mut Value, key: &str, label: &str) -> Result<Value> {
    let input = q[key]
        .as_array_mut()
        .filter(|list| !list.is_empty())
        .ok_or("Empty Matrix endpoint list")?;
    let mut seen = HashSet::new();
    let mut rows = Vec::with_capacity(input.len());
    for (i, entry) in input.iter_mut().enumerate() {
        let raw = entry.get("point").unwrap_or(entry);
        let id = match entry.get("id") {
            None => raw
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{}_{}", label.to_lowercase(), i + 1)),
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Number(n)) => n.to_string(),
            _ => return fail("Invalid Matrix endpoint id"),
        };
        if id.is_empty() || (key == "destinations" && !seen.insert(id.clone())) {
            return fail("Matrix destinations require unique, nonempty IDs");
        }
        *entry = point(city, raw, &format!("{label} {id}"))?;
        rows.push(json!({"id":id,"point":entry}));
    }
    Ok(Value::Array(rows))
}

fn rename(item: &mut Value, old: &str, new: &str) {
    if let Some(value) = remove(item, old) {
        item[new] = value;
    }
}

fn round(item: &mut Value, keys: &[&str]) {
    for key in keys {
        if let Some(n) = item[*key].as_f64() {
            item[*key] = json!(rounded(n, 3));
        }
    }
}

/// Move analytical legs into the output rows. Full geometry is opt-in.
fn compact(mut j: Value) -> Result<Value> {
    rename(&mut j, "departureMinutes", "departMinutes");
    rename(&mut j, "arrivalMinutes", "arriveMinutes");
    round(
        &mut j,
        &[
            "departMinutes",
            "arriveMinutes",
            "durationMinutes",
            "walkMinutes",
            "rideMinutes",
            "waitMinutes",
        ],
    );
    for leg in j["legs"].as_array_mut().ok_or("Missing journey legs")? {
        rename(leg, "kind", "type");
        rename(leg, "departureMinutes", "startMinutes");
        rename(leg, "arrivalMinutes", "endMinutes");
        round(leg, &["startMinutes", "endMinutes", "durationMinutes"]);
        if leg["coordinates"].as_array().is_none_or(Vec::is_empty) {
            remove(leg, "coordinates");
        }
    }
    Ok(j)
}

pub(super) fn run(
    city: &mut City,
    q: &mut Value,
    output: &mut Value,
    started: Instant,
) -> Result<()> {
    let pairs = super::super::query::matrix_pair_count(
        q["origins"].as_array().map_or(0, Vec::len),
        q["destinations"].as_array().map_or(0, Vec::len),
    )?;
    let query = &mut output["query"];
    query["origins"] = endpoints(city, q, "origins", "Origin")?;
    query["destinations"] = endpoints(city, q, "destinations", "Destination")?;
    default(q, "includeGeometry", false);
    default(q, "includeJourneys", false);
    copy_fields(query, q, &["includeGeometry", "includeJourneys"]);
    let compact_journeys = q["includeJourneys"] == true
        && q["includeGeometry"] != true
        && q["journeyFormat"] != "full";
    if compact_journeys && q["mode"] == "transit" {
        default(q, "journeyFormat", "compact");
    }
    let depart = query["timeMinutes"].as_f64().unwrap();
    let arrive = query["timePreference"] == "arrive";
    let prepared = elapsed(started);
    let compute = Instant::now();
    let mut detail = city.execute_detailed("matrix", q)?;
    let trace = &mut detail["trace"];
    let origins = query["origins"].as_array().unwrap();
    let destinations = query["destinations"].as_array().unwrap();
    let mut rows = Vec::with_capacity(pairs);
    let mut journeys = remove(trace, "journeys").unwrap_or(Value::Null);
    let mut body = json!({"departMinutes":depart,"serviceDay":query["serviceDay"]});
    copy_fields(
        &mut body,
        q,
        &[
            "serviceDate",
            "mode",
            "timePreference",
            "maxWalkKm",
            "maxStreetKm",
            "maxTransfers",
            "horizonMinutes",
            "requireTransitRide",
            "routingDataMode",
            "bike",
            "allowLongWalk",
            "allowStreetTransfers",
            "minimumTransferBufferMinutes",
        ],
    );
    for (i, a) in origins.iter().enumerate() {
        for (j, b) in destinations.iter().enumerate() {
            let duration = trace["durationsMinutes"][i][j]
                .as_f64()
                .filter(|d| *d >= 0. && d.is_finite());
            let mut row = json!({"originIndex":i,"destinationIndex":j,"originId":a["id"],"destinationId":b["id"],
                "status":if duration.is_some(){"ready"}else{"blocked"},"durationMinutes":duration,
                "departMinutes":duration.map(|d|if arrive{depart-d}else{depart}),
                "arriveMinutes":duration.map(|d|if arrive{depart}else{depart+d})});
            if let Some(distances) = trace.get("distancesMeters") {
                row["distanceKm"] = json!(
                    duration
                        .and_then(|_| distances[i][j].as_f64())
                        .map(|d| d / 1000.)
                );
            }
            // Repeated endpoints share an indexed journey. Reuse its data,
            // while preserving the caller's IDs and labels for each cell.
            let mut raw = if let Some(indices) = trace.get("journeyIndices") {
                let key = indices[i][j]
                    .as_u64()
                    .ok_or("Missing Matrix journey index")? as usize;
                trace["journeyTable"]
                    .get(key)
                    .ok_or("Invalid Matrix journey index")?
                    .clone()
            } else if journeys[i][j].is_object() {
                journeys[i][j].take()
            } else {
                Value::Null
            };
            if raw.is_object() {
                if compact_journeys {
                    row["journey"] = compact(raw)?;
                } else {
                    raw["serviceDate"] = trace["serviceDate"].clone();
                    raw["status"] = json!("ready");
                    default(&mut raw, "mode", q["mode"].clone());
                    // The effective feed belongs to the whole matrix. Its
                    // diagnostic applies to each expanded journey as well.
                    if trace["dataMode"] == "realtime"
                        && trace["diagnostics"]["realtime"].is_object()
                    {
                        raw["dataMode"] = json!("realtime");
                        raw["diagnostics"]["realtime"] = trace["diagnostics"]["realtime"].clone();
                        raw["queryFingerprint"] = trace["queryFingerprint"].clone();
                    }
                    body["origin"] = a["point"].clone();
                    body["destination"] = b["point"].clone();
                    if let Some(journey) = studio::analysis_plan(&body, &raw, &raw)? {
                        row["journey"] = journey;
                    }
                }
            }
            rows.push(row);
        }
    }
    let compute_ms = elapsed(compute);
    let assembly = Instant::now();
    output["rows"] = Value::Array(rows);
    copy_fields(output, trace, &["clockDate"]);
    output["diagnostics"] = trace["diagnostics"].take();
    output["timing"] = json!({"computeMs":compute_ms,"requestPreparationMs":prepared,"resultAssemblyMs":elapsed(assembly)});
    crate::defer_drop(detail);
    Ok(())
}
