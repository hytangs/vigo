use super::super::studio;
use super::{City, Result, copy_fields, default, elapsed, fail, point, remove};
use serde_json::{Value, json};
use std::time::Instant;

pub(super) fn run(city: &mut City, q: &mut Value, output: &mut Value) -> Result<()> {
    let alternatives = crate::route_alternatives::parse(q)?;
    let window = remove(q, "departureWindowMinutes")
        .unwrap_or(json!(0))
        .as_u64()
        .filter(|v| *v <= 30)
        .ok_or("departureWindowMinutes must be an integer 0..30")?;
    let points = remove(q, "waypoints").unwrap_or(json!([]));
    let via = points
        .as_array()
        .ok_or("waypoints must be an array")?
        .iter()
        .enumerate()
        .map(|(i, p)| point(city, p, &format!("Waypoint {}", i + 1)))
        .collect::<Result<Vec<_>>>()?;
    q["origin"] = point(city, &q["origin"], "Origin")?;
    q["destination"] = point(city, &q["destination"], "Destination")?;
    if !via.is_empty() {
        q["via"] = Value::Array(via);
        q["windowChoices"] = json!("supported");
    }
    let started = Instant::now();
    let query = &mut output["query"];
    let day = remove(query, "serviceDay").unwrap();
    let arrive = query["timePreference"] == "arrive";
    q["timePreference"] = json!(if arrive { "arrive_by" } else { "depart_at" });
    default(q, "allowLongWalk", true);
    default(q, "requireTransitRide", false);
    copy_fields(
        query,
        q,
        &["origin", "destination", "requireTransitRide", "sharedLegs"],
    );
    query["horizonScope"] = json!("timetable_scan");
    query["departureWindowMinutes"] = json!(window);
    query["waypoints"] = q.get("via").cloned().unwrap_or_else(|| json!([]));
    if let Some(args) = &alternatives {
        q["alternativeRanking"] = json!(args.ranking);
        q["alternativeSlackMinutes"] = super::numeric(args.arrival_slack_seconds / 60.);
        copy_fields(
            query,
            q,
            &[
                "alternatives",
                "alternativeRanking",
                "alternativeSlackMinutes",
            ],
        );
    }
    let mut body = query.clone();
    body["serviceDay"] = day;
    body["departMinutes"] = query["timeMinutes"].clone();
    body["arriveMinutes"] = query["timeMinutes"].clone();
    body["routingPreference"] = json!("fastest");
    copy_fields(
        &mut body,
        q,
        &["bike", "maxStreetKm", "allowLongWalk", "flex"],
    );
    if window > 0 {
        if arrive {
            return fail("A centered departure window requires depart_at");
        }
        let time = query["timeMinutes"].as_f64().unwrap();
        let start = (time - window as f64).max(0.);
        q["timeMinutes"] = super::numeric(start);
        q["windowMinutes"] = super::numeric(time + window as f64 - start);
        q["windowChoices"] = json!("supported");
    }
    if q["mode"] != "transit" {
        remove(q, "requireTransitRide");
        if q["mode"] != "drive" && q["routingDataMode"] == "scheduled" {
            remove(q, "routingDataMode");
        }
    }
    let mut envelope = city.execute_detailed("route", q)?;
    let trace = &mut envelope["trace"];
    let raw_choices = trace["choices"].as_array().filter(|a| !a.is_empty());
    let raws = raw_choices.map_or_else(|| std::slice::from_ref(&*trace), Vec::as_slice);
    let mut choices = Vec::with_capacity(raws.len());
    for raw in raws {
        let Some(mut plan) = present(raw, trace, &body)? else {
            continue;
        };
        if let Some(date) = trace.get("clockDate") {
            plan["diagnostics"]["clockDate"] = date.clone();
        }
        if let Some(w) = trace.get("window") {
            let center = body["departMinutes"].as_f64().unwrap();
            plan["diagnostics"]["departureWindow"] = json!({
                "centerMinutes":center,"beforeMinutes":center-w["startMinutes"].as_f64().unwrap_or(center),
                "afterMinutes":w["endMinutes"].as_f64().unwrap_or(center)-center,
                "sampleCount":w["sampleCount"]});
        }
        choices.push(plan);
    }
    let selected = trace["selectedChoice"].as_u64().unwrap_or(0) as usize;
    let index = if selected < choices.len() {
        selected
    } else {
        0
    };
    let keep = trace.get("choices").is_some() || alternatives.is_some();
    let primary = match choices.get_mut(index) {
        None => Value::Null,
        Some(value) if keep => value.clone(),
        Some(value) => value.take(),
    };
    output["status"] = primary.get("status").cloned().unwrap_or(json!("blocked"));
    output["result"] = primary;
    if alternatives.is_some() {
        let (indices, search) = crate::presentation::select_detailed_indices(
            q,
            output["result"].clone(),
            &mut choices.clone(),
            &trace["alternativeSearch"],
        )?;
        output["choices"] = Value::Array(indices.into_iter().map(|i| choices[i].take()).collect());
        output["alternativeSearch"] = search;
    } else {
        if keep {
            output["choices"] = Value::Array(choices);
        }
        copy_fields(output, trace, &["alternativeSearch"]);
    }
    output["timing"]["buildMs"] = Value::Null;
    output["timing"]["computeMs"] = elapsed(started);
    crate::defer_drop(envelope);
    Ok(())
}

fn present(raw: &Value, trace: &Value, body: &Value) -> Result<Option<Value>> {
    let Some(via) = body["waypoints"].as_array().filter(|arr| !arr.is_empty()) else {
        return studio::analysis_plan(body, raw, trace);
    };
    let points = std::iter::once(&body["origin"])
        .chain(via)
        .chain(std::iter::once(&body["destination"]))
        .collect::<Vec<_>>();
    let labels: Vec<_> = points
        .iter()
        .map(|p| p["label"].as_str().unwrap_or(""))
        .collect();
    if raw["reason"] == "via_leg_blocked" {
        let i = raw["legIndex"].as_u64().unwrap_or(0) as usize;
        if i >= points.len() - 1 {
            return fail("Invalid blocked segment index");
        }
        let mut segment = body.clone();
        segment["origin"] = points[i].clone();
        segment["destination"] = points[i + 1].clone();
        segment["waypoints"] = json!([]);
        let mut plan =
            studio::analysis_failure(&segment, &raw["leg"])?.ok_or("Missing blocked segment")?;
        plan["id"] = json!(format!(
            "ordered-blocked-{}-{}",
            i + 1,
            plan["id"].as_str().unwrap_or("")
        ));
        copy_fields(&mut plan, body, &["origin", "waypoints", "destination"]);
        plan["title"] = json!(format!("No route for leg {}", i + 1));
        plan["detail"] = json!(format!(
            "{} to {}: {}",
            labels[i],
            labels[i + 1],
            plan["detail"].as_str().unwrap_or("")
        ));
        let d = &mut plan["diagnostics"];
        d["searchStrategy"] = json!("exact_waypoint_composition");
        d["algorithm"] = json!("ordered_waypoint_composition");
        d["optimality"] = json!("blocked_component_leg");
        d["failedOrderedSegmentIndex"] = json!(i);
        return Ok(Some(plan));
    }
    let Some(mut plan) = studio::analysis_plan(body, raw, trace)? else {
        return Ok(None);
    };
    if plan["status"] != "ready" {
        return Ok(Some(plan));
    }
    let mode = raw["mode"].as_str().unwrap_or("transit");
    let legs = plan["legs"]
        .as_array()
        .ok_or("Missing ordered legs")?
        .iter()
        .map(|leg| {
            json!([
                leg["type"],
                leg["tripId"].as_str().unwrap_or(""),
                leg["fromStopId"].as_str().unwrap_or(""),
                leg["toStopId"].as_str().unwrap_or(""),
                leg["startMinutes"],
                leg["endMinutes"]
            ])
        })
        .collect::<Vec<_>>();
    plan["id"] = json!(studio::ordered_id(
        &json!({"mode":mode,"timePreference":plan["timePreference"],"legs":legs,
        "points":points.iter().map(|p|&p["coordinate"]).collect::<Vec<_>>()})
    ));
    let name = match mode {
        "drive" => "Drive",
        "bike" => "Bike",
        "walk" => "Walk",
        _ => "Transit",
    };
    plan["choiceLabel"] = raw
        .get("choiceLabel")
        .cloned()
        .unwrap_or_else(|| json!(format!("Ordered {}-point route", points.len())));
    plan["recommended"] = raw.get("recommended").cloned().unwrap_or(json!(true));
    plan["title"] = json!(format!(
        "{name} via {} stop{}",
        via.len(),
        if via.len() == 1 { "" } else { "s" }
    ));
    plan["detail"] = json!(labels.join(" → "));
    plan["waypoints"] = body["waypoints"].clone();
    let d = &mut plan["diagnostics"];
    remove(d, "departureWindow");
    d["searchStrategy"] = json!(if mode == "bike" {
        "sequential_with_turn_history"
    } else {
        "exact_waypoint_composition"
    });
    d["algorithm"] = json!("ordered_waypoint_composition");
    d["optimality"] = json!(if mode == "bike" {
        "sequential_segment_choices"
    } else {
        "best_objective_within_bounded_waypoint_frontier"
    });
    d["sequenceOptimization"] = json!("user_order_preserved");
    d["orderedPointCount"] = json!(points.len());
    d["waypointCount"] = json!(via.len());
    copy_fields(d, &trace["diagnostics"], &["orderedSearch"]);
    Ok(Some(plan))
}
