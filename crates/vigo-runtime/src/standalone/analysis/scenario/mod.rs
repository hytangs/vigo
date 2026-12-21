//! Resolve public Reach edits before calling the shared overlay compiler.
//! Preserve display metadata separately: a replacement removes its resolved
//! scope once, then contributes a service without any further exclusions.
mod pattern;
mod schedule;

use super::{City, Result, default, fail, remove};
use crate::standalone::number;
use chrono::NaiveDate;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn normalize(city: &City, service: &mut Value, i: usize, preserve: bool) -> Result<()> {
    default(service, "id", format!("service-{}", i + 1));
    default(service, "name", format!("Service {}", i + 1));
    if preserve {
        service["bidirectional"] = json!(false);
    } else {
        let both = service["operation"] == "add" || text(service, "sourcePatternId").is_none();
        default(service, "bidirectional", both);
        for (key, start, low, high) in [
            ("headwayMinutes", 12., 2., 180.),
            ("startMinutes", 300., 0., 2880.),
            ("endMinutes", 1500., 0., 2880.),
        ] {
            service[key] = json!(number(service, key, start, low, high)?);
        }
        if service.get("timetables").is_none()
            && service["startMinutes"].as_f64() >= service["endMinutes"].as_f64()
        {
            return fail("endMinutes must be after startMinutes");
        }
    }
    for (key, start, low, high) in [
        ("averageSpeedKph", 22., 4., 160.),
        ("dwellMinutes", 0.35, 0., 10.),
        (
            "addedStopDwellMinutes",
            if preserve { 0.35 } else { 0. },
            0.,
            10.,
        ),
    ] {
        service[key] = json!(number(service, key, start, low, high)?);
    }
    default(
        service,
        "timeModel",
        if preserve {
            "preserve-scheduled"
        } else {
            "estimate-distance"
        },
    );
    if !matches!(
        text(service, "timeModel"),
        Some("preserve-scheduled" | "infer-road" | "estimate-distance")
    ) {
        return fail("Invalid planned service timeModel");
    }
    if let Some(line) = service.get("geometry") {
        for point in line
            .as_array()
            .filter(|a| (2..=16384).contains(&a.len()))
            .ok_or("Invalid service geometry")?
        {
            if !point.is_array() || city.point(point)?.coordinate[1].abs() > 85. {
                return fail("Invalid service geometry coordinate");
            }
        }
        default(service, "geometrySource", "shape");
    }
    let stops = service["stops"]
        .as_array_mut()
        .filter(|a| a.len() >= 2)
        .ok_or("Each planned service requires at least two stops")?;
    let count = stops.len();
    for (j, p) in stops.iter_mut().enumerate() {
        if !p.is_object() {
            return fail("Invalid planned stop");
        }
        default(p, "id", format!("stop-{}", j + 1));
        default(p, "label", format!("stop-{}", j + 1));
        default(p, "source", "map");
        if let Some(id) = text(p, "stopId")
            && id.contains("::")
        {
            let stored = id.replacen("::", "\u{1f}", 1);
            if city.stop(&stored).is_ok() {
                p["stopId"] = json!(stored);
            } else if let Some((_, local)) = id.split_once("::")
                && city.stop(local).is_ok()
            {
                p["stopId"] = json!(local);
            }
        }
        if city.point(&p["coordinate"])?.coordinate[1].abs() > 85. {
            return fail("Invalid planned stop latitude");
        }
    }
    for (key, max) in [
        ("segmentRuntimeMinutes", 1440.),
        ("segmentDistancesKm", 1500.),
    ] {
        if let Some(v) = service.get(key)
            && !v.as_array().is_some_and(|a| {
                a.len() == count - 1
                    && a.iter()
                        .all(|n| n.as_f64().is_some_and(|n| (0.0..=max).contains(&n)))
            })
        {
            return fail(format!("Invalid {key} for planned service"));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Selection {
    patterns: HashMap<String, Vec<pattern::Pattern>>,
    replacements: HashMap<String, HashSet<Option<String>>>,
    routes: Vec<String>,
    trips: Vec<String>,
}

impl Selection {
    fn select(
        &mut self,
        city: &City,
        route: &str,
        branch: Option<&str>,
    ) -> Result<&pattern::Pattern> {
        if !self.patterns.contains_key(route) {
            self.patterns
                .insert(route.to_string(), pattern::read(&city.db, route)?);
        }
        self.patterns[route]
            .iter()
            .find(|p| branch.is_none_or(|id| pattern::matches(&p.id, id)))
            .ok_or_else(|| {
                format!(
                    "Unable to resolve GTFS branch {} on {route}",
                    branch.unwrap_or(route)
                )
                .into()
            })
    }
    fn reserve(&mut self, route: &str, branch: Option<String>) -> Result<()> {
        let used = self.replacements.entry(route.to_owned()).or_default();
        if used.contains(&None) || (branch.is_none() && !used.is_empty()) || !used.insert(branch) {
            return fail(format!(
                "Conflicting replacement services for GTFS route {route}"
            ));
        }
        Ok(())
    }
    fn resolve_service(
        &mut self,
        city: &City,
        date: NaiveDate,
        i: usize,
        s: &mut Value,
    ) -> Result<()> {
        if !s.is_object() {
            return fail("Invalid planned service");
        }
        default(s, "operation", "add");
        let replace = s["operation"] == "replace";
        default(
            s,
            "scheduleMode",
            if replace {
                "preserve-trips"
            } else {
                "frequency"
            },
        );
        let preserve = s["scheduleMode"] == "preserve-trips";
        let branch = text(s, "sourcePatternId").map(str::to_owned);
        let scoped =
            s["routeScope"] == "pattern" || (s["routeScope"] != "route" && branch.is_some());
        if preserve && !(replace && scoped && branch.is_some()) {
            return fail(
                "Keeping scheduled departures requires sourcePatternId and selected-branch scope",
            );
        }
        if replace && s["routeScope"] == "edge" {
            return fail("Expand exact-edge edits into branch replacements");
        }
        if replace && scoped && branch.is_none() {
            return fail("A branch replacement requires sourcePatternId");
        }
        if let Some(source) = text(s, "sourceRouteId") {
            let route = pattern::resolve(&city.db, source)?;
            let pattern = self.select(city, &route, branch.as_deref())?;
            pattern.fill(city, &route, s)?;
            normalize(city, s, i, preserve)?;
            if replace {
                if preserve {
                    s["scheduledTrips"] = schedule::trips(city, date, s, pattern)?;
                }
                let (id, trips) = if scoped {
                    (Some(pattern.id.clone()), pattern.trips.clone())
                } else {
                    (None, Vec::new())
                };
                self.reserve(&route, id)?;
                if scoped {
                    self.trips.extend(trips);
                } else {
                    self.routes.push(route);
                }
            }
        } else if replace || branch.is_some() {
            return fail("A replacement service requires sourceRouteId");
        } else {
            normalize(city, s, i, preserve)?;
        }
        for p in s["stops"].as_array_mut().unwrap() {
            remove(p, "baselineStopId");
            remove(p, "baselineStopIndex");
        }
        Ok(())
    }
}

fn unique(mut ids: Vec<String>, limit: usize) -> Result<Value> {
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.to_owned()));
    if ids.len() > limit {
        return fail(format!("Scenario exceeds {limit} exclusions"));
    }
    Ok(json!(ids))
}

pub(super) fn prepare(city: &City, q: &mut Value) -> Result<Value> {
    let mut value = remove(q, "scenario").unwrap_or_else(|| json!({}));
    if !value.is_object() {
        return fail("Invalid Reach scenario");
    }
    default(&mut value, "id", "scenario");
    default(&mut value, "name", "Scenario");
    for key in [
        "services",
        "excludedRouteIds",
        "excludedTripIds",
        "flexZones",
        "excludedPatternIds",
    ] {
        default(&mut value, key, json!([]));
        if !value[key].is_array() {
            return fail(format!("Invalid scenario {key}"));
        }
    }
    let mut selection = Selection::default();
    for route in value["excludedRouteIds"].as_array().unwrap() {
        selection.routes.push(pattern::resolve(
            &city.db,
            route.as_str().ok_or("Invalid route ID")?,
        )?);
    }
    for trip in value["excludedTripIds"].as_array().unwrap() {
        selection
            .trips
            .push(trip.as_str().ok_or("Invalid trip ID")?.trim().to_string());
    }
    let refs = value["excludedPatternIds"].as_array().unwrap();
    if refs.len() > 512 {
        return fail("Too many excluded patterns");
    }
    for reference in refs {
        let route = pattern::resolve(
            &city.db,
            text(reference, "routeId").ok_or("Missing routeId")?,
        )?;
        let branch = text(reference, "patternId").ok_or("Missing patternId")?;
        let trips = selection.select(city, &route, Some(branch))?.trips.clone();
        selection.trips.extend(trips);
    }
    let date: NaiveDate = q["serviceDate"]
        .as_str()
        .ok_or("Missing serviceDate")?
        .parse()?;
    let services = value["services"].as_array_mut().unwrap();
    if services.len() > 128 {
        return fail("At most 128 planned services per query");
    }
    for (i, s) in services.iter_mut().enumerate() {
        selection.resolve_service(city, date, i, s)?;
    }
    value["excludedRouteIds"] = unique(selection.routes, 512)?;
    value["excludedTripIds"] = unique(selection.trips, 50_000)?;
    if [
        "services",
        "excludedRouteIds",
        "excludedTripIds",
        "flexZones",
    ]
    .iter()
    .any(|k| !value[*k].as_array().unwrap().is_empty())
    {
        let mut prepared = value.clone();
        remove(&mut prepared, "excludedPatternIds");
        if prepared["flexZones"].as_array().unwrap().is_empty() {
            remove(&mut prepared, "flexZones");
        }
        for s in prepared["services"].as_array_mut().unwrap() {
            if !matches!(s["operation"].as_str(), Some("add" | "augment" | "replace")) {
                return fail("Unknown planned service operation");
            }
            s["operation"] = json!("add");
            // An explicit GTFS join takes priority in the executable request.
            // The public query still records the user's point source.
            for stop in s["stops"].as_array_mut().unwrap() {
                if stop["source"] == "map" && text(stop, "stopId").is_some() {
                    stop["source"] = json!("stop");
                }
            }
            for key in [
                "sourceRouteId",
                "sourcePatternId",
                "routeScope",
                "geometry",
                "geometrySource",
            ] {
                remove(s, key);
            }
        }
        if prepared["services"].as_array().unwrap().is_empty() {
            remove(&mut prepared, "services");
        }
        q["scenario"] = prepared;
    }
    Ok(value)
}
