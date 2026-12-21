//! Project a selected GTFS pattern onto the edited stop visits. A repeated
//! stop ID denotes distinct occurrences. Hold running time between retained
//! visits per trip, preserving dwell and pickup/drop-off permissions.
use super::{
    City, Result, fail,
    pattern::{Pattern, matches},
};
use crate::standalone::{linked_trips::has_table, number};
use chrono::NaiveDate;
use serde_json::{Value, json};
use vigo_format::js_math::{cos, hypot};

fn visits(stops: &[Value], baseline: &[String]) -> Result<Vec<Option<usize>>> {
    let mut minimum = 0;
    stops
        .iter()
        .map(|stop| {
            if matches!(stop["editStatus"].as_str(), Some("added" | "inserted")) {
                return Ok(None);
            }
            let Some(id) = stop["baselineStopId"].as_str().or(stop["stopId"].as_str()) else {
                return Ok(None);
            };
            let chosen = if let Some(i) = stop.get("baselineStopIndex") {
                Some(i.as_u64().ok_or("Invalid baselineStopIndex")? as usize)
            } else if let Some(n) = stop["id"]
                .as_str()
                .and_then(|s| s.rsplit_once(":stop:"))
                .and_then(|(_, n)| n.parse::<usize>().ok())
            {
                Some(n.checked_sub(1).ok_or("Invalid stop occurrence")?)
            } else {
                None
            };
            let index = chosen
                .or_else(|| (minimum..baseline.len()).find(|&i| matches(&baseline[i], id)))
                .filter(|&i| i >= minimum && baseline.get(i).is_some_and(|s| matches(s, id)))
                .ok_or("The edited stops must retain their original GTFS occurrence order")?;
            minimum = index + 1;
            Ok(Some(index))
        })
        .collect()
}

struct Leg {
    departure: f64,
    arrival: f64,
    board: u8,
    alight: u8,
}

struct Span {
    segments: std::ops::Range<usize>,
    original: std::ops::Range<usize>,
    weights: Vec<f64>,
}

struct Edit {
    indexes: Vec<Option<usize>>,
    spans: Vec<Span>,
    runtimes: Vec<f64>,
    dwell: f64,
    first: (usize, usize),
}

impl Edit {
    // The interpolation weights, unlike a trip's times, are shared by
    // every departure. Resolve them once per edit.
    fn prepare(city: &City, s: &Value, stops: &[Value], baseline: &[String]) -> Result<Self> {
        let indexes = visits(stops, baseline)?;
        let anchors: Vec<_> = indexes
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.map(|b| (i, b)))
            .collect();
        let &first = anchors
            .first()
            .ok_or("Keeping scheduled departures requires an original timing anchor")?;
        let speed = number(s, "averageSpeedKph", 22., 4., 160.)?;
        let dwell = number(s, "addedStopDwellMinutes", 0.35, 0., 10.)? * 60.;
        let coords: Vec<_> = stops
            .iter()
            .map(|p| city.point(&p["coordinate"]).map(|p| p.coordinate))
            .collect::<Result<_>>()?;
        let mut distances = vec![];
        let mut runtimes = vec![];
        for (j, pair) in coords.windows(2).enumerate() {
            let [a, b] = [pair[0], pair[1]];
            let latitude = (b[1] + a[1]) / 2. * std::f64::consts::PI / 180.;
            let distance = s["segmentDistancesKm"][j].as_f64().unwrap_or_else(|| {
                hypot(&[
                    (b[0] - a[0]) * 111.32 * cos(latitude),
                    (b[1] - a[1]) * 111.32,
                ])
            });
            distances.push(distance);
            runtimes.push(
                s["segmentRuntimeMinutes"][j]
                    .as_f64()
                    .unwrap_or(distance / speed * 60.)
                    * 60.,
            );
        }
        let unchanged = |(i, b): (usize, usize)| {
            stops[i]["editStatus"] != "replaced"
                && city.stop(&baseline[b]).is_ok_and(|x| {
                    (x.lon - coords[i][0]).abs() < 1e-7 && (x.lat - coords[i][1]).abs() < 1e-7
                })
        };
        let mut spans = vec![];
        for pair in anchors.windows(2) {
            let [(a, x), (b, y)] = [pair[0], pair[1]];
            if s["timeModel"] == "estimate-distance"
                && !(b == a + 1 && y == x + 1 && unchanged(pair[0]) && unchanged(pair[1]))
            {
                continue;
            }
            let source = if s.get("segmentRuntimeMinutes").is_some() {
                &runtimes
            } else {
                &distances
            };
            let total: f64 = source[a..b].iter().sum();
            let weights = source[a..b]
                .iter()
                .map(|n| {
                    if total > 0. {
                        n / total
                    } else {
                        1. / (b - a) as f64
                    }
                })
                .collect();
            spans.push(Span {
                segments: a..b,
                original: x..y,
                weights,
            });
        }
        Ok(Self {
            indexes,
            spans,
            runtimes,
            dwell,
            first,
        })
    }

    fn retime(&self, id: &str, rows: &[Leg]) -> Result<Value> {
        if rows.iter().any(|r| r.arrival < r.departure)
            || rows.windows(2).any(|p| p[1].departure < p[0].arrival)
        {
            return fail(format!("Inconsistent times in trip {id}"));
        }
        let mut runs = self.runtimes.clone();
        for span in &self.spans {
            let seconds: f64 = rows[span.original.clone()]
                .iter()
                .map(|r| r.arrival - r.departure)
                .sum();
            for (j, w) in span.segments.clone().zip(&span.weights) {
                runs[j] = seconds * w;
            }
        }
        let mut arrivals = vec![0.];
        let mut departures = vec![0.];
        let mut board = vec![];
        let mut alight = vec![];
        for (i, &visit) in self.indexes.iter().enumerate() {
            let inbound = visit
                .and_then(|j| j.checked_sub(1))
                .and_then(|k| rows.get(k));
            let outbound = visit.and_then(|j| rows.get(j));
            if i > 0 {
                let arrival = departures[i - 1] + runs[i - 1];
                let dwell = if visit.is_none() {
                    self.dwell
                } else {
                    inbound
                        .zip(outbound)
                        .map_or(0., |(a, b)| b.departure - a.arrival)
                };
                arrivals.push(arrival);
                departures.push(arrival + dwell);
            }
            board.push(if i + 1 == self.indexes.len() {
                0
            } else {
                outbound.map_or(1, |r| r.board)
            });
            alight.push(if i == 0 {
                0
            } else {
                inbound.map_or(1, |r| r.alight)
            });
        }
        let (position, original) = self.first;
        let start = rows
            .get(original)
            .map_or_else(|| rows.last().unwrap().arrival, |r| r.departure)
            - departures[position];
        if start < 0. {
            return fail("Extension departs before the start of the service date");
        }
        Ok(
            json!({"tripId":id,"departureSeconds":start,"arrivalOffsetsSeconds":arrivals,
            "departureOffsetsSeconds":departures,"canBoard":board,"canAlight":alight}),
        )
    }
}

pub(super) fn trips(city: &City, date: NaiveDate, s: &Value, pattern: &Pattern) -> Result<Value> {
    let stops = s["stops"].as_array().ok_or("Missing planned stops")?;
    if pattern.trips.len() > 50_000 {
        return fail("Scheduled replacement exceeds 50000 trips");
    }
    let today = city.services_on(date)?;
    let previous = city.services_on(date.pred_opt().ok_or("Invalid service date")?)?;
    let mut stmt=city.db.prepare_cached(if has_table(&city.db,"connection_permissions")? {
        "SELECT c.service_id,c.departure,c.arrival,COALESCE(p.can_board,1),COALESCE(p.can_alight,1)
         FROM connections c LEFT JOIN connection_permissions p USING(trip_id, stop_sequence)
         WHERE c.trip_id=? ORDER BY c.stop_sequence"
    } else {
        "SELECT service_id,departure,arrival,1,1 FROM connections WHERE trip_id=? ORDER BY stop_sequence"
    })?;
    let mut scheduled = Vec::new();
    let mut edit = None;
    let mut legs = vec![];
    for id in &pattern.trips {
        let mut rows = stmt.query([id])?;
        legs.clear();
        let mut active = false;
        let mut overnight = false;
        while let Some(row) = rows.next()? {
            if legs.is_empty() {
                let service: String = row.get(0)?;
                active = today.contains(&service);
                overnight = previous.contains(&service);
                if !active && !overnight {
                    break;
                }
            }
            legs.push(Leg {
                departure: row.get(1)?,
                arrival: row.get(2)?,
                board: row.get(3)?,
                alight: row.get(4)?,
            });
        }
        let Some(last) = legs.last() else { continue };
        // The native clock handles the actual DST offset. Keep candidates
        // from a 23-hour service day, too.
        overnight &= last.departure >= 23. * 3600.;
        if !active && !overnight {
            continue;
        }
        if legs.len() + 1 != pattern.stops.len() {
            return fail("Inconsistent trip stop sequence");
        }
        if edit.is_none() {
            edit = Some(Edit::prepare(city, s, stops, &pattern.stops)?);
        }
        let mut trip = edit.as_ref().unwrap().retime(id, &legs)?;
        if overnight {
            if active {
                scheduled.push(trip.clone());
            }
            trip["serviceDayOffset"] = json!(-1);
        }
        scheduled.push(trip);
        if scheduled.len() * stops.len() > 1_000_000 {
            return fail("Scheduled replacement exceeds one million stop events");
        }
    }
    Ok(Value::Array(scheduled))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn occurrences_are_ordered_and_inserted_visits_do_not_consume_a_stop() {
        let baseline = ["A", "B", "A"].map(String::from);
        let visit = |id| json!({"stopId":id});
        let stops = [
            visit("A"),
            json!({"stopId":"B","editStatus":"inserted"}),
            visit("B"),
            visit("A"),
        ];
        assert_eq!(
            visits(&stops, &baseline).unwrap(),
            [Some(0), None, Some(1), Some(2)]
        );
        assert!(
            visits(
                &[json!({"stopId":"A","baselineStopIndex":2}), visit("B")],
                &baseline
            )
            .is_err()
        );
    }
}
