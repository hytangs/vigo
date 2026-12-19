//! Build the first departure search index for complete trips intersecting
//! the search horizon. Resolve the whole feed and assemble through runs first.
//! Never clip a trip, change its identifier or discard a mutable prediction.
use super::query::Options;
use serde_json::Value;
use vigo_format::ServiceTimetableResult;

pub(super) fn bounds(q: &Value) -> Option<(u32, u32)> {
    if q["kind"] != "route"
        || super::window::requested(q)
        || [
            "scenario",
            "via",
            "waypoints",
            "flex",
            "journeyPolicy",
            "departureWindowMinutes",
        ]
        .iter()
        .any(|key| q.get(key).is_some())
        || q["windowMinutes"].as_f64().unwrap_or(0.) > 0.
    {
        return None;
    }
    let options = Options::parse(q).ok()?;
    if options.arrive {
        return None;
    }
    // Nearby departure clocks share an outward-rounded view.
    const BAND: f64 = 10800.;
    Some((
        ((options.start / BAND).floor() * BAND) as u32,
        ((options.end / BAND).ceil() * BAND) as u32,
    ))
}

/// Mark physical trips before assembling runs. A through path is retained
/// in its entirety if any of its physical trips is marked.
pub(super) fn selected(
    a: &ServiceTimetableResult,
    predictions: &[u32],
    (first, last): (u32, u32),
) -> Vec<bool> {
    let mut keep: Vec<_> = a
        .trip_start
        .windows(2)
        .map(|pair| {
            a.departure_seconds[pair[0] as usize..pair[1] as usize]
                .iter()
                .any(|&d| (first..=last).contains(&d))
        })
        .collect();
    for &trip in predictions {
        keep[trip as usize] = true;
    }
    keep
}
