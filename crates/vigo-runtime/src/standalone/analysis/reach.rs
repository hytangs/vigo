use super::super::encoding;
use super::{City, Result, copy_fields, default, elapsed, fail, point, remove};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Instant;

fn stops(trace: &mut Value, output: &mut Value) {
    let mut scheduled = vec![];
    let mut planned = vec![];
    let services = &output["query"]["scenario"]["services"];
    let names: HashMap<_, _> = services
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["stops"].as_array().into_iter().flatten())
        .filter_map(|p| Some((p["id"].as_str()?, p.get("stopId"))))
        .collect();
    if let Some(stops) = trace["stops"].as_array_mut() {
        for stop in stops {
            let id = stop["stopId"].as_str().unwrap_or_default();
            let mut p = json!({"coordinate":stop["coordinate"],"label":stop["name"],"durationMinutes":stop["durationMinutes"]});
            let generated = id.split_once('\u{1f}').is_some_and(|(feed, _)| {
                feed.strip_prefix("scenario-")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_hexdigit()))
            });
            if names.contains_key(id) || generated {
                p["id"] = json!(id.rsplit('\u{1f}').next());
                p["source"] = json!("scenario-stop");
                if let Some(Some(v)) = names.get(id) {
                    p["stopId"] = (*v).clone();
                }
                planned.push(p);
            } else {
                p["id"] = json!(format!("transit-stop:{id}"));
                p["source"] = json!("stop");
                p["stopId"] = json!(id);
                scheduled.push(p);
            }
        }
    }
    output["stops"] = Value::Array(scheduled);
    output["scenarioStops"] = Value::Array(planned);
}

fn numbers(values: &Value) -> Result<Vec<f64>> {
    Ok(values
        .as_array()
        .ok_or("Missing Reach grid values")?
        .iter()
        .map(|n| n.as_f64().unwrap_or(f64::INFINITY))
        .collect())
}

fn bundle(edges: &mut Value) -> Result<()> {
    if edges["schemaVersion"] != "vigo.standalone.street-edges.v2" {
        *edges = json!([]);
        return Ok(());
    }
    edges["schemaVersion"] = json!("vigo.street.edge-bundle.v2");
    edges["encoding"] = json!("indexed-f64-le");
    for key in [
        "nodes",
        "durationMinutes",
        "fromDurationMinutes",
        "startFractions",
        "endFractions",
        "walkDistanceM",
        "transitArrivalMinutes",
    ] {
        edges[key] = Value::String(encoding::f64s(&numbers(&edges[key])?));
    }
    for key in ["endpoints", "edgeIds"] {
        let ids = edges[key]
            .as_array()
            .ok_or("Missing street edge indices")?
            .iter()
            .map(|v| {
                v.as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or("Invalid edge index")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        edges[key] = Value::String(encoding::u32s(&ids));
    }
    Ok(())
}

fn layers(values: &Value, bounds: &Value, cutoffs: &[f64], size: usize) -> Result<(Value, Value)> {
    let bounds = numbers(bounds)?;
    let cells = numbers(values)?;
    let make = |fill| {
        crate::reach_boundaries::raster_areas(&cells, size, size, &bounds, cutoffs, "reach", fill)
    };
    let mut lines = make(false)?;
    for feature in lines["features"].as_array_mut().unwrap() {
        let id = format!(
            "reach-{}",
            feature["properties"]["cutoffMinutes"].as_f64().unwrap()
        );
        feature["id"] = json!(id);
        feature["properties"]["id"] = json!(id);
        let g = &mut feature["geometry"];
        if g["type"] == "MultiPolygon" {
            let rings = g["coordinates"].take();
            g["coordinates"] = Value::Array(
                rings
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|poly| poly.as_array().unwrap().iter().cloned())
                    .collect(),
            );
        }
        g["type"] = json!("MultiLineString");
    }
    Ok((lines, make(true)?))
}

pub(super) fn run(city: &mut City, q: &mut Value, output: &mut Value) -> Result<()> {
    let query = &mut output["query"];
    let arrive = query["timePreference"] == "arrive";
    let (endpoint, label) = if arrive {
        ("destination", "Destination")
    } else {
        ("origin", "Origin")
    };
    q[endpoint] = point(city, &q[endpoint], label)?;
    q["timePreference"] = json!(if arrive { "arrive_by" } else { "depart_at" });
    if q["mode"] == "bike" || q["mode"] == "drive" {
        q["surfaceSampling"] = json!("cell-center");
    }
    default(q, "surfaceSampling", "street");
    default(q, "includeStreetEdges", false);
    default(q, "includeNodes", false);
    default(q, "extentRadiusKm", 8);
    default(q, "rasterSize", 96);
    default(q, "walkSpeedKph", 4.8);
    default(q, "cutoffsMinutes", json!([15, 30, 45, 60]));
    copy_fields(
        query,
        q,
        &[
            "surfaceSampling",
            "bike",
            endpoint,
            "timePreference",
            "cutoffsMinutes",
            "rasterSize",
            "extentRadiusKm",
            "walkSpeedKph",
            "includeStreetEdges",
        ],
    );
    query["scenario"] = super::scenario::prepare(city, q)?;
    let geometry = match q.get("reachFormat").and_then(Value::as_str) {
        None | Some("full") => {
            q["reachFormat"] = json!("surface");
            true
        }
        Some("surface" | "stops") => false,
        _ => return fail("Unsupported analysis Reach format"),
    };
    let started = Instant::now();
    let mut result = city.execute_detailed("reach", q)?;
    let trace = &mut result["trace"];
    let compute = elapsed(started);
    let started = Instant::now();
    stops(trace, output);
    output["diagnostics"] = trace["diagnostics"].take();
    output["diagnostics"]["owner"] = json!("rust_standalone_runtime");
    if let Some(mut s) = remove(trace, "surface") {
        remove(&mut s, "arrayEncoding");
        s["schemaVersion"] = json!("vigo.street.network-raster.v1");
        s["diagnostics"] = output["diagnostics"]
            .get("surface")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if s["sampling"] == "cell-center" {
            s["edges"] = Value::Null;
        } else {
            remove(&mut s, "sampling");
            bundle(&mut s["edges"])?;
        }
        if geometry {
            let cutoffs = numbers(&q["cutoffsMinutes"])?;
            let size = s["width"].as_u64().ok_or("Invalid Reach width")? as usize;
            for (key, bounds, lines, areas) in [
                ("values", "bounds", "contours", "areas"),
                ("fullValues", "fullBounds", "fullContours", "fullAreas"),
            ] {
                let (l, a) = layers(&s[key], &s[bounds], &cutoffs, size)?;
                output[lines] = l;
                output[areas] = a;
            }
        }
        output["surface"] = s;
    }
    output["timing"] = json!({"computeMs":compute,"contourMs":elapsed(started)});
    Ok(())
}
