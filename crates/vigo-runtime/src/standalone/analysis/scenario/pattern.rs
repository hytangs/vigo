//! Match a Studio branch ID against this exact prepared GTFS store. Group
//! only the selected route, and keep one stop sequence per distinct pattern.
use super::{City, Result, fail};
use crate::standalone::linked_trips::has_table;
use rusqlite::{Connection, Statement};
use serde_json::{Value, json};
use std::collections::HashMap;
use vigo_format::js::locale_compare;

fn parts(id: &str) -> (&str, &str) {
    id.split_once("::")
        .or_else(|| id.split_once('\u{1f}'))
        .unwrap_or(("", id))
}

pub(super) fn matches(left: &str, right: &str) -> bool {
    let (a, x) = parts(left);
    let (b, y) = parts(right);
    !x.is_empty() && x == y && (a.is_empty() || b.is_empty() || a == b)
}

pub(super) fn resolve(db: &Connection, raw: &str) -> Result<String> {
    let (scope, local) = parts(raw.trim());
    let stored = format!("{scope}\u{1f}{local}");
    let mut stmt = db.prepare_cached("SELECT 1 FROM routes WHERE route_id=?")?;
    if !scope.is_empty() && stmt.exists([&stored])? {
        return Ok(stored);
    }
    if !local.is_empty() && stmt.exists([local])? {
        return Ok(local.to_string());
    }
    fail(format!("Unable to resolve GTFS route {raw}"))
}

// JS iterates code points, hashing the first UTF-16 unit of each. The token
// must stay identical in a single-feed store and a merged City.
fn token(signature: &str) -> String {
    let mut hash = signature.chars().fold(2166136261u32, |h, c| {
        (h ^ u32::from(c.encode_utf16(&mut [0; 2])[0])).wrapping_mul(16777619)
    });
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit(hash % 36, 36).unwrap());
        hash /= 36;
        if hash == 0 {
            break;
        }
    }
    digits.into_iter().rev().collect()
}

pub(super) struct Pattern {
    pub id: String,
    pub stops: Vec<String>,
    pub trips: Vec<String>,
    shape: String,
    direction: String,
    signature: String,
}

fn path(stmt: &mut Statement<'_>, trip: &str) -> Result<Vec<String>> {
    let mut rows = stmt.query([trip])?;
    let mut stops = Vec::new();
    while let Some(row) = rows.next()? {
        let from: String = row.get(0)?;
        if stops.is_empty() {
            stops.push(from);
        } else if stops.last() != Some(&from) {
            return fail(format!("Disconnected stop sequence for trip {trip}"));
        }
        stops.push(row.get(1)?);
    }
    Ok(stops)
}

pub(super) fn read(db: &Connection, route: &str) -> Result<Vec<Pattern>> {
    let mut trips=db.prepare("SELECT t.trip_id, COALESCE(t.direction_id,''), COALESCE(s.shape_id,'')
        FROM trips t LEFT JOIN trip_shapes s ON s.trip_id=t.trip_id WHERE t.route_id=? ORDER BY t.trip_id")?;
    let sql =
        "SELECT from_stop_id,to_stop_id FROM connections WHERE trip_id=? ORDER BY stop_sequence";
    let mut ordinary = db.prepare(sql)?;
    let mut headway = if has_table(db, "headway_connections")? {
        Some(db.prepare(&sql.replace("FROM connections", "FROM headway_connections"))?)
    } else {
        None
    };
    let mut index = HashMap::new();
    let mut patterns: Vec<Pattern> = vec![];
    let mut rows = trips.query([route])?;
    while let Some(row) = rows.next()? {
        let trip: String = row.get(0)?;
        let mut stops = path(&mut ordinary, &trip)?;
        if stops.is_empty()
            && let Some(stmt) = headway.as_mut()
        {
            stops = path(stmt, &trip)?;
        }
        if stops.is_empty() {
            continue;
        }
        let direction: String = row.get(1)?;
        let shape: String = row.get(2)?;
        let signature = format!("{direction}\u{1e}{shape}\u{1e}{}", stops.join("\u{1f}"));
        let id = *index.entry(signature.clone()).or_insert_with(|| {
            patterns.push(Pattern {
                id: route.to_owned(),
                stops,
                trips: vec![],
                shape,
                direction,
                signature,
            });
            patterns.len() - 1
        });
        patterns[id].trips.push(trip);
    }
    patterns.sort_by(|a, b| {
        b.trips
            .len()
            .cmp(&a.trips.len())
            .then_with(|| locale_compare(&a.direction, &b.direction))
            .then_with(|| locale_compare(&a.signature, &b.signature))
    });
    let prefix = route
        .split_once('\u{1f}')
        .map_or(String::new(), |(scope, _)| format!("{scope}\u{1f}"));
    for (i, p) in patterns.iter_mut().enumerate().skip(1) {
        let local_shape = p.shape.strip_prefix(&prefix).unwrap_or(&p.shape);
        let local_stops = p
            .stops
            .iter()
            .map(|id| id.strip_prefix(&prefix).unwrap_or(id))
            .collect::<Vec<_>>()
            .join("\u{1f}");
        let key = format!("{}\u{1e}{local_shape}\u{1e}{local_stops}", p.direction);
        p.id = format!("{route}--pattern-{}-{}", i + 1, token(&key));
    }
    Ok(patterns)
}

impl Pattern {
    pub(super) fn fill(&self, city: &City, route: &str, s: &mut Value) -> Result<()> {
        let needs_stops =
            s["operation"] != "add" && s["stops"].as_array().is_none_or(|stops| stops.len() < 2);
        if !needs_stops && !s["geometry"].is_null() {
            return Ok(());
        }
        let mut stops = vec![];
        let mut geometry = vec![];
        if s["geometry"].is_null() && !self.shape.is_empty() {
            let mut stmt = city.db.prepare_cached(
                "SELECT lon,lat FROM shape_points WHERE shape_id=? ORDER BY sequence",
            )?;
            let mut rows = stmt.query([&self.shape])?;
            while let Some(row) = rows.next()? {
                let x: f64 = row.get(0)?;
                let y: f64 = row.get(1)?;
                if x.abs() <= 180. && y.abs() <= 90. {
                    geometry.push(json!([x, y]));
                }
            }
        }
        let shape = geometry.len() >= 2;
        if !shape {
            geometry.clear();
        }
        if needs_stops || !shape {
            for (i, id) in self.stops.iter().enumerate() {
                let stop = city.stop(id)?;
                let coord = [stop.lon, stop.lat];
                if !shape {
                    geometry.push(json!(coord));
                }
                if needs_stops {
                    let label = if stop.name.is_empty() {
                        format!("Stop {}", i + 1)
                    } else {
                        stop.name.clone()
                    };
                    stops.push(json!({"id":format!("{route}:stop:{}",i+1),"label":label,"coordinate":coord,
                        "source":"route","stopId":id,"baselineStopIndex":i,"editStatus":"baseline"}));
                }
            }
        }
        if needs_stops {
            s["stops"] = Value::Array(stops);
        }
        if s["geometry"].is_null() {
            s["geometry"] = Value::Array(geometry);
            s["geometrySource"] = json!(if shape { "shape" } else { "stop_sequence" });
        }
        Ok(())
    }
}
