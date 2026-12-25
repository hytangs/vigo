//! Journey choices for trip planning, composed from exact searches.
//!
//! These route options are opt-in; without them a Route keeps its 0.5 answer.
//!
//! `windowChoices: "supported"` lists the journeys a rider could prefer when
//! leaving within `windowMinutes` after the requested time:
//!
//! - Every minute of the window is a sample. A sample's earliest-arrival
//!   journey stays optimal until the last minute that still catches its first
//!   vehicle, so those samples reuse it, retimed, instead of searching again.
//!   Reuse is sound while the journey's arrival plus the alternative slack lies
//!   inside the sample's own scan horizon; a later horizon could otherwise
//!   admit an earlier-arriving trip. A direct walk that beats transit is reused
//!   the same way until transit could arrive first.
//! - Endpoint access and the direct walk do not depend on the clock, so each
//!   is searched once per window.
//! - Every search also contributes its bounded Pareto alternatives (arriving
//!   up to 15 minutes later with no more boardings), retimed to the latest
//!   minute in the window that still catches them.
//! - The pool keeps journeys that are nondominated in elapsed time from the
//!   requested departure, journey time, boardings and walking, and that
//!   minimize elapsed + a·journey + b·boardings + c·walking for some
//!   nonnegative a, b, c. At most five remain, one per public line family,
//!   each labeled by the criterion it wins.
//!
//! `windowChoices: "tradeoffs"` weighs leaving later as well, for departures
//! and arrival deadlines alike; see `tradeoffs`.
//!
//! `alternatives` with supported windows adds the ranked alternatives at the
//! requested time; the combined list keeps distinct, nondominated services.
//! `expandedWalkKm` adds transit journeys that a wider walking limit makes
//! strictly faster: they arrive at least a minute before every ordinary
//! choice. `includeEarliestTransit` reports the earliest scheduled boarding,
//! searching transit alone when walking wins every choice.
use super::point::{self, WINDOW_ARRIVAL_SLACK_SECONDS};
use super::query::{Candidates, Options, Point};
use super::shared_legs::{DEFERRED_SHARED_LEGS, DeferredSharedLegs, SharedLegsContext};
use super::{City, Result, fail, flag, materialize::MatrixMaterializationCache, number};
use crate::route_alternatives::RouteAlternativeRequest;
use crate::{TimetableMatrixJourney, TimetableMatrixLeg};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

mod tradeoffs;

/// Options this module owns; a fixed-departure search never sees them.
const OPTIONS: [&str; 3] = ["windowChoices", "expandedWalkKm", "includeEarliestTransit"];
const MAXIMUM_WINDOW_CHOICES: usize = 5;
const MAXIMUM_MERGED_CHOICES: usize = 10;

/// Whether a route request asks for composed journey choices.
pub(super) fn requested(q: &Value) -> bool {
    ["supported", "tradeoffs"]
        .iter()
        .any(|choices| q["windowChoices"] == *choices)
        || q.get("expandedWalkKm").is_some()
        || q["includeEarliestTransit"] == true
}

pub(super) fn validate(q: &Value) -> Result<()> {
    if let Some(choices) = q.get("windowChoices")
        && choices != "supported"
        && choices != "frontier"
        && choices != "tradeoffs"
    {
        return fail("windowChoices must be frontier, supported or tradeoffs");
    }
    flag(q, "includeEarliestTransit", false)?;
    if q.get("expandedWalkKm").is_some() {
        let km = number(q, "expandedWalkKm", 2.4, 0.2, 5.)?;
        if km <= number(q, "maxWalkKm", 1.2, 0., 100.)? {
            return fail("expandedWalkKm must exceed maxWalkKm");
        }
    }
    if q["windowChoices"] == "tradeoffs" {
        tradeoffs::validate(q)?;
    }
    if q["windowChoices"] == "supported" {
        let window = number(q, "windowMinutes", 0., 0., 60.)?;
        if window > 0. && matches!(q["timePreference"].as_str(), Some("arrive_by" | "arrive")) {
            return fail("Supported window choices list later departures; use depart_at");
        }
        if window.fract() != 0. {
            return fail("Supported window choices require whole windowMinutes up to 60");
        }
        if window > 0. && via(q).is_some_and(|points| !points.is_empty()) {
            return fail(
                "Supported window choices search waypoints at their exact clocks; omit windowMinutes",
            );
        }
    }
    Ok(())
}

struct Endpoints {
    origin: Point,
    destination: Point,
    a: Candidates,
    b: Candidates,
}

/// A certified sample: its journey, whether that journey still detours
/// through a turnaround, and its frontier without detours.
type Sample = (TimetableMatrixJourney, bool, Vec<TimetableMatrixJourney>);

/// A window sample searched ahead of the window's sequential pass, with the
/// frontier-collection setting it searched with and the one it left.
struct Prefetched {
    collect_before: bool,
    collect_after: bool,
    sample: Result<Option<Sample>>,
}

/// Simplify a sample's journey and frontier, which only reads the timetable.
fn settle_sample(
    t: &super::city::Timetable,
    input: &crate::TimetableMatrixQueryInput,
    mut best: TimetableMatrixJourney,
    mut frontier: Vec<TimetableMatrixJourney>,
) -> Result<Sample> {
    super::corridor::simplify(t, input, &mut best)?;
    let detours = super::corridor::detours(&t.kernel, &t.links, input, &best);
    super::corridor::settle(t, input, &mut frontier)?;
    Ok((best, detours, frontier))
}

/// Primary samples also report station cycles. Frontier tradeoffs do not.
#[derive(Clone, Copy)]
enum DeferredWindowJourney {
    Sample,
    Tradeoff,
}

/// A candidate journey and, for transit, the exact search that proved it.
struct Plan {
    value: Value,
    source: Option<(TimetableMatrixJourney, f64)>,
    /// The source was materialized with the expanded walking limit's
    /// endpoint evidence (a walk-the-rest replacement); rebuilding it, for
    /// interchanges or shared services, needs that evidence too.
    wide: bool,
    deferred: Option<DeferredWindowJourney>,
}

#[derive(Default)]
struct Search {
    alternatives: Vec<TimetableMatrixJourney>,
    unsupported: Option<String>,
}

/// Choices compare clocks and durations at display precision, a thousandth
/// of a minute, so equal journeys tie instead of differing by float noise.
fn minutes(v: &Value, key: &str) -> f64 {
    v[key]
        .as_f64()
        .map_or(f64::INFINITY, |m| (m * 1000.).round() / 1000.)
}
/// The requested departure clock, when a depart-at Route states one.
fn departure_minutes(q: &Value) -> Option<f64> {
    if q["timePreference"]
        .as_str()
        .is_some_and(|p| p != "depart_at")
    {
        return None;
    }
    if let Some(m) = q["timeMinutes"].as_f64().or_else(|| q["time"].as_f64()) {
        return Some(m);
    }
    let (h, m) = q["time"].as_str()?.split_once(':')?;
    Some(h.parse::<f64>().ok()? * 60. + m.get(..2)?.parse::<f64>().ok()?)
}
fn depart(v: &Value) -> f64 {
    minutes(v, "departureMinutes")
}
fn arrive(v: &Value) -> f64 {
    if v["arrivalMinutes"].is_number() {
        minutes(v, "arrivalMinutes")
    } else {
        depart(v) + minutes(v, "durationMinutes")
    }
}
fn journey_minutes(v: &Value) -> f64 {
    let (start, end) = (depart(v), arrive(v));
    if end.is_finite() && end >= start {
        end - start
    } else {
        minutes(v, "durationMinutes")
    }
}
fn elapsed(v: &Value, center: f64) -> f64 {
    journey_minutes(v) + (depart(v) - center).max(0.)
}
fn legs(v: &Value) -> &[Value] {
    v["legs"].as_array().map_or(&[], Vec::as_slice)
}
fn rides(v: &Value) -> impl Iterator<Item = &Value> {
    legs(v).iter().filter(|leg| leg["kind"] == "ride")
}
fn boardings(v: &Value) -> usize {
    rides(v).count()
}
/// Walking as a rider reads it: the sum of the displayed walking legs.
fn walking(v: &Value) -> f64 {
    let total: f64 = legs(v)
        .iter()
        .filter(|leg| leg["kind"] == "walk")
        .map(|leg| minutes(leg, "durationMinutes"))
        .filter(|m| m.is_finite())
        .sum();
    (total * 1000.).round() / 1000.
}
fn text(v: &Value) -> &str {
    v.as_str().map_or("", str::trim)
}
/// The line a rider reads: short name, else long name, else route ID.
pub(super) fn route_label(leg: &Value) -> String {
    [
        &leg["route"]["shortName"],
        &leg["route"]["longName"],
        &leg["routeId"],
    ]
    .into_iter()
    .map(text)
    .find(|label| !label.is_empty())
    .unwrap_or("")
    .to_owned()
}
fn mode_sequence(v: &Value) -> String {
    let mode = text(&v["mode"]);
    if mode.is_empty() {
        "unknown".into()
    } else {
        mode.into()
    }
}
/// Boarding sequence by line and stops; repeat departures share it.
fn sequence(v: &Value) -> String {
    let sequence: Vec<_> = rides(v)
        .map(|leg| {
            format!(
                "{}:{}:{}",
                text(&leg["routeId"]),
                text(&leg["fromStopId"]),
                text(&leg["toStopId"])
            )
        })
        .collect();
    if sequence.is_empty() {
        mode_sequence(v)
    } else {
        sequence.join("|")
    }
}
/// Consecutive public line labels, the family a rider recognizes.
fn family(v: &Value) -> String {
    let mut labels: Vec<String> = rides(v)
        .map(route_label)
        .filter(|l| !l.is_empty())
        .collect();
    labels.dedup();
    if labels.is_empty() {
        let routes: Vec<_> = rides(v)
            .map(|leg| text(&leg["routeId"]).to_owned())
            .collect();
        if routes.is_empty() {
            mode_sequence(v)
        } else {
            routes.join(">")
        }
    } else {
        labels.join(">")
    }
}
/// The exact vehicles and clocks of a journey; equal only for one witness.
fn witness(v: &Value) -> String {
    let rides: Vec<_> = rides(v)
        .map(|leg| {
            json!([
                leg["tripId"],
                leg["fromStopId"],
                leg["toStopId"],
                leg["departureMinutes"],
                leg["arrivalMinutes"]
            ])
        })
        .collect();
    if rides.is_empty() {
        format!("{}:{}", mode_sequence(v), depart(v))
    } else {
        serde_json::to_string(&rides).unwrap()
    }
}
/// The last minute that still catches the first vehicle, from leg clocks at
/// display precision.
fn latest_catch(v: &Value) -> Option<f64> {
    let legs = legs(v);
    let first = legs.iter().position(|leg| leg["kind"] == "ride")?;
    let before: f64 = legs[..first]
        .iter()
        .map(|leg| minutes(leg, "durationMinutes"))
        .filter(|m| m.is_finite())
        .sum();
    Some(minutes(&legs[first], "departureMinutes") - before)
}
fn shift(leg: &mut Value, delta: f64) {
    for (key, scale) in [
        ("departureMinutes", 1.),
        ("arrivalMinutes", 1.),
        ("departure", 60.),
        ("arrival", 60.),
    ] {
        if let Some(value) = leg[key].as_f64() {
            leg[key] = json!(value + delta * scale);
        }
    }
}
/// Leave `delta` minutes later: only the legs before the first boarding move,
/// and the wait at the first stop absorbs the change. A walk moves entirely.
fn move_start(v: &mut Value, delta: f64) {
    let first = legs(v).iter().position(|leg| leg["kind"] == "ride");
    if let Some(items) = v["legs"].as_array_mut() {
        for leg in items.iter_mut().take(first.unwrap_or(usize::MAX)) {
            shift(leg, delta);
        }
    }
    if first.is_none() {
        shift(v, delta);
        return;
    }
    let arrival = v["arrivalMinutes"].as_f64().unwrap_or_else(|| arrive(v));
    for (key, scale) in [("departureMinutes", 1.), ("departure", 60.)] {
        if let Some(value) = v[key].as_f64() {
            v[key] = json!(value + delta * scale);
        }
    }
    if let Some(start) = v["departureMinutes"].as_f64() {
        v["durationMinutes"] = json!(arrival - start);
    }
    if let Some(wait) = v["waitMinutes"].as_f64() {
        v["waitMinutes"] = json!((wait - delta).max(0.));
    }
    if let Some(wait) = v["waitingSeconds"].as_f64() {
        v["waitingSeconds"] = json!((wait - delta * 60.).max(0.));
    }
}
/// The same journey left at `start`.
pub(super) fn retime(plan: &Value, start: f64, latest_catch: Option<f64>) -> Value {
    let mut v = plan.clone();
    // Shift from the exact clock: a rounded source would offset every moved
    // leg by the rounding error.
    let source = plan["departureMinutes"]
        .as_f64()
        .unwrap_or_else(|| depart(plan));
    move_start(&mut v, start - source);
    v["windowSample"] = json!({"sourceSearchMinutes":source,"sampleMinutes":start,
        "reused":(start - source).abs() > 1e-9,"latestCatchMinutes":latest_catch});
    v
}

fn compare_fastest(l: &Value, r: &Value, center: f64) -> Ordering {
    elapsed(l, center)
        .total_cmp(&elapsed(r, center))
        .then(choice_journey_minutes(l).total_cmp(&choice_journey_minutes(r)))
        .then(boardings(l).cmp(&boardings(r)))
        .then(walking(l).total_cmp(&walking(r)))
        .then(journey_minutes(l).total_cmp(&journey_minutes(r)))
        .then(
            (depart(l) - center)
                .abs()
                .total_cmp(&(depart(r) - center).abs()),
        )
        .then(depart(r).total_cmp(&depart(l)))
        .then_with(|| witness(l).cmp(&witness(r)))
}
fn compare_fewest_transfers(l: &Value, r: &Value, center: f64) -> Ordering {
    boardings(l)
        .cmp(&boardings(r))
        .then(elapsed(l, center).total_cmp(&elapsed(r, center)))
        .then(journey_minutes(l).total_cmp(&journey_minutes(r)))
        .then(walking(l).total_cmp(&walking(r)))
        .then(
            (depart(l) - center)
                .abs()
                .total_cmp(&(depart(r) - center).abs()),
        )
        .then_with(|| witness(l).cmp(&witness(r)))
}
fn compare_least_walking(l: &Value, r: &Value, center: f64) -> Ordering {
    walking(l)
        .total_cmp(&walking(r))
        .then(elapsed(l, center).total_cmp(&elapsed(r, center)))
        .then(journey_minutes(l).total_cmp(&journey_minutes(r)))
        .then(boardings(l).cmp(&boardings(r)))
        .then(
            (depart(l) - center)
                .abs()
                .total_cmp(&(depart(r) - center).abs()),
        )
        .then_with(|| witness(l).cmp(&witness(r)))
}
fn compare_shortest(l: &Value, r: &Value, center: f64) -> Ordering {
    journey_minutes(l)
        .total_cmp(&journey_minutes(r))
        .then_with(|| compare_fastest(l, r, center))
}
fn strictly_dominates(l: &Value, r: &Value, center: f64) -> bool {
    let left = [
        elapsed(l, center),
        journey_minutes(l),
        boardings(l) as f64,
        walking(l),
    ];
    let right = [
        elapsed(r, center),
        journey_minutes(r),
        boardings(r) as f64,
        walking(r),
    ];
    left.iter().zip(&right).all(|(a, b)| a <= b) && left.iter().zip(&right).any(|(a, b)| a < b)
}

/// Weights under which `candidate` minimizes elapsed + a·journey +
/// b·boardings + c·walking over `pool`, if any nonnegative ones exist. The
/// feasible set is a three-variable polyhedron; the origin and every triple
/// boundary intersection are tested.
fn supporting_weights(candidate: usize, pool: &[&Value], center: f64) -> Option<[f64; 3]> {
    let c = pool[candidate];
    let (elapsed_c, journey_c) = (elapsed(c, center), journey_minutes(c));
    let (boardings_c, walking_c) = (boardings(c) as f64, walking(c));
    // Each row is [journey, boarding, walking coefficients, upper bound].
    let mut rows = vec![[-1., 0., 0., 0.], [0., -1., 0., 0.], [0., 0., -1., 0.]];
    for (i, other) in pool.iter().enumerate() {
        if i != candidate {
            rows.push([
                journey_c - journey_minutes(other),
                boardings_c - boardings(other) as f64,
                walking_c - walking(other),
                elapsed(other, center) - elapsed_c,
            ]);
        }
    }
    let feasible = |p: [f64; 3]| {
        p.iter().all(|&w| w >= 0.)
            && rows.iter().all(|[a, b, c, bound]| {
                let value = a * p[0] + b * p[1] + c * p[2];
                let tolerance = f64::EPSILON * 64. * value.abs().max(bound.abs()).max(1.);
                value <= bound + tolerance
            })
    };
    if feasible([0.; 3]) {
        return Some([0.; 3]);
    }
    for i in 0..rows.len() {
        for j in i + 1..rows.len() {
            for k in j + 1..rows.len() {
                let ([a, b, c, x], [d, e, f, y], [g, h, l, z]) = (rows[i], rows[j], rows[k]);
                let determinant = a * (e * l - f * h) - b * (d * l - f * g) + c * (d * h - e * g);
                if determinant.abs() <= f64::EPSILON * 128. {
                    continue;
                }
                let p = [
                    (x * (e * l - f * h) - b * (y * l - f * z) + c * (y * h - e * z)) / determinant,
                    (a * (y * l - f * z) - x * (d * l - f * g) + c * (d * z - y * g)) / determinant,
                    (a * (e * z - y * h) - b * (d * z - y * g) + x * (d * h - e * g)) / determinant,
                ];
                if p.iter().all(|w| w.is_finite()) && feasible(p) {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// The supported, labeled window choices; see the module documentation.
fn select_supported(plans: Vec<Plan>, center: f64, limit: usize) -> Vec<Plan> {
    let exact = |v: &Value| (depart(v) - center).abs() < 1e-6;
    let mut representatives: Vec<Plan> = vec![];
    let mut by_sequence = HashMap::new();
    for plan in plans.into_iter().filter(|p| p.value["status"] == "ready") {
        let key = sequence(&plan.value);
        match by_sequence.get(&key) {
            None => {
                by_sequence.insert(key, representatives.len());
                representatives.push(plan);
            }
            Some(&index) => {
                let current = &representatives[index].value;
                let (new, old) = (exact(&plan.value), exact(current));
                if (new && !old)
                    || (new == old && compare_fastest(&plan.value, current, center).is_lt())
                {
                    representatives[index] = plan;
                }
            }
        }
    }
    representatives.sort_by(|l, r| compare_fastest(&l.value, &r.value, center));
    let nondominated: Vec<Plan> = {
        let values: Vec<&Value> = representatives.iter().map(|p| &p.value).collect();
        let keep: Vec<bool> = values
            .iter()
            .map(|c| {
                !values
                    .iter()
                    .any(|o| !std::ptr::eq(*o, *c) && strictly_dominates(o, c, center))
            })
            .collect();
        representatives
            .into_iter()
            .zip(keep)
            .filter_map(|(plan, keep)| keep.then_some(plan))
            .collect()
    };
    let weights: Vec<Option<[f64; 3]>> = {
        let pool: Vec<&Value> = nondominated.iter().map(|p| &p.value).collect();
        (0..pool.len())
            .map(|i| supporting_weights(i, &pool, center))
            .collect()
    };
    let mut supported: Vec<(Plan, [f64; 3])> = nondominated
        .into_iter()
        .zip(weights)
        .filter_map(|(plan, weights)| Some((plan, weights?)))
        .collect();
    supported.sort_by(|l, r| compare_fastest(&l.0.value, &r.0.value, center));
    if supported.is_empty() {
        return vec![];
    }
    let values: Vec<&Value> = supported.iter().map(|(p, _)| &p.value).collect();
    let best = |compare: fn(&Value, &Value, f64) -> Ordering| {
        (0..values.len())
            .min_by(|&l, &r| compare(values[l], values[r], center))
            .unwrap()
    };
    let roles = [
        0,
        best(compare_shortest),
        best(compare_fewest_transfers),
        best(compare_least_walking),
    ];
    let families: Vec<String> = values.iter().map(|v| family(v)).collect();
    let mut selected: Vec<usize> = vec![];
    let add_family = |selected: &mut Vec<usize>, index: usize| {
        if selected.len() < limit
            && !selected.contains(&index)
            && !selected.iter().any(|&s| families[s] == families[index])
        {
            selected.push(index);
        }
    };
    for index in roles {
        add_family(&mut selected, index);
    }
    // The requested clock keeps a choice, replacing its own family's journey.
    if let Some(exact) = (0..values.len()).find(|&i| exact(values[i]))
        && !selected.contains(&exact)
    {
        if let Some(same) = selected
            .iter()
            .position(|&s| families[s] == families[exact])
        {
            selected[same] = exact;
        } else if selected.len() >= limit {
            *selected.last_mut().unwrap() = exact;
        } else {
            selected.push(exact);
        }
    }
    for index in 0..values.len() {
        add_family(&mut selected, index);
    }
    // Distinct boarding stations on one line remain choices only when each
    // survives the frontier; never refill from dominated journeys.
    for index in 0..values.len() {
        if selected.len() >= limit {
            break;
        }
        if !selected.contains(&index) {
            selected.push(index);
        }
    }
    selected.sort_by(|&l, &r| compare_fastest(values[l], values[r], center));
    let ordered: Vec<&Value> = selected.iter().map(|&i| values[i]).collect();
    let visible = |compare: fn(&Value, &Value, f64) -> Ordering| {
        (0..ordered.len())
            .min_by(|&l, &r| compare(ordered[l], ordered[r], center))
            .unwrap()
    };
    let (shortest, fewest, least) = (
        visible(compare_shortest),
        visible(compare_fewest_transfers),
        visible(compare_least_walking),
    );
    let labels: Vec<String> = {
        let mut alternate = 0;
        (0..ordered.len())
            .map(|i| {
                if ordered[i]["mode"] == "walk" {
                    "Walk only".into()
                } else if i == 0 {
                    "Earliest arrival".into()
                } else if i == shortest {
                    "Shortest journey".into()
                } else if i == fewest {
                    "Fewest transfers".into()
                } else if i == least {
                    "Least walking".into()
                } else {
                    alternate += 1;
                    if alternate == 1 {
                        "Alternate".into()
                    } else {
                        format!("Alternate {alternate}")
                    }
                }
            })
            .collect()
    };
    let mut slots: Vec<Option<(Plan, [f64; 3])>> = supported.into_iter().map(Some).collect();
    selected
        .iter()
        .zip(labels)
        .enumerate()
        .map(|(rank, (&index, label))| {
            let (mut plan, weights) = slots[index].take().unwrap();
            plan.value["choiceLabel"] = json!(label);
            plan.value["recommended"] = json!(rank == 0);
            plan.value["choiceSupport"] = json!({
                "objective":"elapsed_plus_journey_plus_weighted_boardings_plus_weighted_walking",
                "elapsedWeight":1,"journeyWeight":weights[0],
                "boardingPenaltyMinutesPerBoarding":weights[1],"walkingReluctance":weights[2],
                "nonnegativeWeightFeasibility":"exact_half_plane_intersection"});
            plan.value["selectedTimeChoice"] = json!(exact(&plan.value));
            plan
        })
        .collect()
}

/// A ride sequence that returns to a station it already used: the first
/// such return, by station (parent) group.
fn returned_station_cycle(city: &City, v: &Value) -> Option<Value> {
    let group = |stop: &str| -> String {
        city.stop(stop)
            .ok()
            .map(|s| s.parent.trim().to_owned())
            .filter(|parent| !parent.is_empty())
            .unwrap_or_else(|| stop.to_owned())
    };
    let mut seen: HashMap<String, (String, usize, usize)> = HashMap::new();
    let mut previous: Option<String> = None;
    for (ride, (leg_index, leg)) in legs(v)
        .iter()
        .enumerate()
        .filter(|(_, leg)| leg["kind"] == "ride")
        .enumerate()
    {
        let listed: Vec<&str> = leg["stopIds"]
            .as_array()
            .map(|ids| ids.iter().map(text).collect())
            .filter(|ids: &Vec<&str>| !ids.is_empty())
            .unwrap_or_else(|| vec![text(&leg["fromStopId"]), text(&leg["toStopId"])]);
        for stop in listed {
            if stop.is_empty() {
                continue;
            }
            let station = group(stop);
            if previous.as_deref() == Some(station.as_str()) {
                continue;
            }
            if let Some((first_stop, first_leg, first_ride)) = seen.get(&station) {
                let mut cycle = json!({"policy":"represented","advisory":true,
                    "firstLegIndex":first_leg,"lastLegIndex":leg_index,
                    "firstRideIndex":first_ride,"lastRideIndex":ride,
                    "departureStopId":first_stop,"returnedStopId":stop,
                    "stationGroupId":station,"exactStopReturn":first_stop == stop,
                    "cycleBoardings":ride - first_ride + 1});
                if *first_ride == ride {
                    cycle["withinSingleRide"] = json!(true);
                }
                return Some(cycle);
            }
            seen.insert(station.clone(), (stop.to_owned(), leg_index, ride));
            previous = Some(station);
        }
    }
    None
}

// Match the displayed feasible leave time: defer a leading walk to the
// first boarding, without altering the exact query or returned leg clocks.
fn choice_depart(v: &Value) -> f64 {
    if legs(v).first().is_some_and(|leg| leg["kind"] == "walk") {
        latest_catch(v).unwrap_or_else(|| depart(v)).max(depart(v))
    } else {
        depart(v)
    }
}

/// Journey time after deferring access walking, matching the Studio cards.
fn choice_journey_minutes(v: &Value) -> f64 {
    arrive(v) - choice_depart(v)
}

fn compare_arrival(l: &Value, r: &Value) -> Ordering {
    arrive(l)
        .total_cmp(&arrive(r))
        .then(choice_journey_minutes(l).total_cmp(&choice_journey_minutes(r)))
        .then(boardings(l).cmp(&boardings(r)))
        .then(walking(l).total_cmp(&walking(r)))
}

fn useful_against_walk(plan: &Value, walk_minutes: f64) -> bool {
    rides(plan).next().is_none()
        || walking(plan) + 1e-6 < walk_minutes
        || arrive(plan) - choice_depart(plan) + 1e-6 < walk_minutes
}

/// Distinct, nondominated services from a window's choices and ranked
/// alternatives. The first plan, the exact primary witness, always stays.
fn merge_services(plans: &[Value], limit: usize) -> Vec<usize> {
    let mut candidates: Vec<usize> = (0..plans.len())
        .filter(|&i| plans[i]["status"] == "ready")
        .collect();
    // Compute each journey's rider-visible metrics once. Pairwise dominance
    // compares the rounded display minutes, then exact clocks break family ties.
    let metrics: Vec<_> = plans
        .iter()
        .map(|v| {
            let exact = [arrive(v), walking(v), -choice_depart(v)];
            (exact.map(f64::round), boardings(v), exact, family(v))
        })
        .collect();
    candidates.retain(|&i| {
        if i == 0 {
            return true;
        }
        let (b, boards_b, exact_b, family_b) = &metrics[i];
        !plans.iter().enumerate().any(|(j, other)| {
            if j == i || other["status"] != "ready" {
                return false;
            }
            let (a, boards_a, exact_a, family_a) = &metrics[j];
            if boards_a > boards_b || !a.iter().zip(b).all(|(a, b)| a <= b) {
                return false;
            }
            if a != b || boards_a < boards_b {
                return true;
            }
            family_a == family_b
                && exact_a[0]
                    .total_cmp(&exact_b[0])
                    .then(exact_a[1].total_cmp(&exact_b[1]))
                    .then(exact_a[2].total_cmp(&exact_b[2]))
                    .then(j.cmp(&i))
                    .is_lt()
        })
    });
    candidates.sort_by(|&a, &b| compare_arrival(&plans[a], &plans[b]).then(a.cmp(&b)));
    let mut witnesses = HashSet::new();
    candidates.retain(|&i| witnesses.insert(witness(&plans[i])));
    let mut families = HashSet::new();
    let mut selected = vec![];
    // Distinct line, boarding and alighting combinations come before repeat
    // departures of one, which the UI can group.
    for &i in &candidates {
        let line: Vec<_> = rides(&plans[i])
            .map(|leg| json!([leg["routeId"], leg["fromStopId"], leg["toStopId"]]))
            .collect();
        let key = if line.is_empty() {
            witness(&plans[i])
        } else {
            serde_json::to_string(&line).unwrap()
        };
        if families.insert(key) && selected.len() < limit {
            selected.push(i);
        }
    }
    for &i in &candidates {
        if selected.len() >= limit {
            break;
        }
        if !selected.contains(&i) {
            selected.push(i);
        }
    }
    selected.sort_by_key(|i| candidates.iter().position(|c| c == i).unwrap());
    selected
}
/// The earliest first boarding among ready transit plans.
fn earliest_transit<'a>(plans: impl IntoIterator<Item = &'a Value>) -> Option<Value> {
    let mut earliest: Option<(f64, f64, f64, Value)> = None;
    for plan in plans {
        if plan["status"] != "ready" || plan["mode"] != "transit" {
            continue;
        }
        let Some(first) = rides(plan).next() else {
            continue;
        };
        let (Some(boarding), arrival) = (first["departureMinutes"].as_f64(), arrive(plan)) else {
            continue;
        };
        if !arrival.is_finite() {
            continue;
        }
        let transfers = boardings(plan).saturating_sub(1) as f64;
        let better = earliest.as_ref().is_none_or(|(b, a, t, _)| {
            boarding < *b || (boarding == *b && (arrival < *a || (arrival == *a && transfers < *t)))
        });
        if better {
            let label = route_label(first);
            earliest = Some((
                boarding,
                arrival,
                transfers,
                json!({"status":"ready",
                "departMinutes":depart(plan),"firstBoardingMinutes":boarding,"arriveMinutes":arrival,
                "routeShortName":if label.is_empty() { Value::Null } else { json!(label) },
                "transfers":transfers}),
            ));
        }
    }
    earliest.map(|(.., evidence)| evidence)
}

fn via(q: &Value) -> Option<&Vec<Value>> {
    q.get("via")
        .or_else(|| q.get("waypoints"))
        .and_then(Value::as_array)
}

fn without_options(q: &Value) -> Value {
    let mut request = q.clone();
    if let Some(object) = request.as_object_mut() {
        for key in OPTIONS {
            object.remove(key);
        }
    }
    request
}

/// `journey` ending with a walk from where its last ride but one leaves the
/// rider, when that walk (`egress` seconds per stop) reaches the destination
/// at least a minute earlier than the final ride and its wait. The walk may
/// exceed the ordinary limit; callers decide whether it is admitted.
fn walk_the_rest(
    journey: &TimetableMatrixJourney,
    egress: &HashMap<u32, f64>,
) -> Option<TimetableMatrixJourney> {
    let rides: Vec<usize> = (0..journey.legs.len())
        .filter(|&i| journey.legs[i].trip.is_some())
        .collect();
    let &kept = rides.iter().rev().nth(1)?;
    let leave = &journey.legs[kept];
    let walk = *egress.get(&leave.to_stop?)?;
    let arrival = leave.arrival + walk;
    if arrival + 60. > journey.arrival {
        return None;
    }
    let mut legs = journey.legs[..=kept].to_vec();
    legs.push(TimetableMatrixLeg {
        in_seat_seconds: None,
        kind: "walk".into(),
        from_stop: leave.to_stop,
        to_stop: None,
        trip: None,
        board_sequence: None,
        alight_sequence: None,
        departure: leave.arrival,
        arrival,
    });
    let seconds = |ride: bool| -> f64 {
        legs.iter()
            .filter(|l| l.trip.is_some() == ride)
            .map(|l| l.arrival - l.departure)
            .sum()
    };
    let (walking_seconds, ride_seconds) = (seconds(false), seconds(true));
    Some(TimetableMatrixJourney {
        departure: journey.departure,
        arrival,
        boardings: journey.boardings.saturating_sub(1),
        walking_seconds,
        ride_seconds,
        waiting_seconds: (arrival - journey.departure - walking_seconds - ride_seconds).max(0.),
        legs,
    })
}

impl City {
    /// The earliest-arrival journey at one clock, from the window's endpoints.
    fn window_search(
        &mut self,
        ends: &Endpoints,
        opt: &Options,
        scalar: Option<crate::TimetableQueryResult>,
    ) -> Result<Option<TimetableMatrixJourney>> {
        if ends.a.stops.is_empty() || ends.b.stops.is_empty() {
            return Ok(None);
        }
        let input = Self::matrix_input(
            std::slice::from_ref(&ends.a),
            std::slice::from_ref(&ends.b),
            opt,
            true,
        );
        let t = self.timetable.as_mut().ok_or("Timetable is not active")?;
        let mut result = match point::route_with_scalar(&mut t.kernel, &input, scalar)? {
            Some(result) => result,
            None => t.kernel.route_matrix_csa(input.clone())?,
        };
        let mut journey = result
            .journeys
            .take()
            .and_then(|mut rows| rows.pop().flatten());
        if let Some(j) = journey.as_mut() {
            super::corridor::simplify(t, &input, j)?;
        }
        Ok(journey)
    }

    /// A sample's certified journey, whether it still detours through a
    /// turnaround after boarding on its last pass, and the sample's bounded
    /// Pareto frontier without detours.
    fn window_sample(
        &mut self,
        ends: &Endpoints,
        opt: &Options,
        collect: &mut bool,
        retain_scalar: Option<&mut Option<crate::TimetableQueryResult>>,
    ) -> Result<Option<Sample>> {
        if ends.a.stops.is_empty() || ends.b.stops.is_empty() {
            return Ok(None);
        }
        let input = Self::matrix_input(
            std::slice::from_ref(&ends.a),
            std::slice::from_ref(&ends.b),
            opt,
            true,
        );
        let t = self.timetable.as_mut().ok_or("Timetable is not active")?;
        let Some((best, frontier)) =
            point::window_sample(&mut t.kernel, &input, collect, retain_scalar)?
        else {
            return Ok(None);
        };
        settle_sample(t, &input, best, frontier).map(Some)
    }

    /// Search the window samples at `minutes` ahead, on the endpoint pool and
    /// the calling thread. Each lane searches with its own fork of the
    /// timetable kernel. A sample depends only on its clock, the endpoints and
    /// whether frontiers are still collected, which each result records.
    /// Without the pool nothing is searched ahead.
    fn prefetch_samples(
        &self,
        ends: &Endpoints,
        opt: &Options,
        horizon: f64,
        minutes: &[f64],
        collect: bool,
    ) -> Result<HashMap<u64, Prefetched>> {
        let Some(pool) = crate::ENDPOINT_ACCESS_POOL.as_ref() else {
            return Ok(HashMap::new());
        };
        if ends.a.stops.is_empty() || ends.b.stops.is_empty() {
            return Ok(HashMap::new());
        }
        let t = self.timetable.as_ref().ok_or("Timetable is not active")?;
        let lanes = (pool.current_num_threads() + 1).min(minutes.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let found = std::sync::Mutex::new(HashMap::new());
        let lane = || {
            let mut kernel = t.kernel.fork(None);
            while let Some(&minute) =
                minutes.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
            {
                let at = opt.at_minute(minute, horizon);
                let input = Self::matrix_input(
                    std::slice::from_ref(&ends.a),
                    std::slice::from_ref(&ends.b),
                    &at,
                    true,
                );
                let mut after = collect;
                let sample = point::window_sample(&mut kernel, &input, &mut after, None).and_then(
                    |sample| {
                        sample
                            .map(|(best, frontier)| settle_sample(t, &input, best, frontier))
                            .transpose()
                    },
                );
                let mut found = found.lock().unwrap_or_else(|e| e.into_inner());
                found.insert(
                    minute.to_bits(),
                    Prefetched {
                        collect_before: collect,
                        collect_after: after,
                        sample,
                    },
                );
            }
        };
        pool.in_place_scope(|scope| {
            for _ in 1..lanes {
                scope.spawn(|_| lane());
            }
            lane();
        });
        Ok(found.into_inner().unwrap_or_else(|e| e.into_inner()))
    }

    /// Ranked alternatives around `best` at the requested time.
    fn window_alternatives(
        &mut self,
        ends: &Endpoints,
        opt: &Options,
        best: &TimetableMatrixJourney,
        request: Option<&RouteAlternativeRequest>,
    ) -> Result<Search> {
        let input = Self::matrix_input(
            std::slice::from_ref(&ends.a),
            std::slice::from_ref(&ends.b),
            opt,
            true,
        );
        let t = self.timetable.as_mut().ok_or("Timetable is not active")?;
        let (mut alternatives, unsupported) =
            point::alternatives(&mut t.kernel, &input, best, request)?;
        super::corridor::settle(t, &input, &mut alternatives)?;
        Ok(Search {
            alternatives,
            unsupported,
        })
    }

    /// A materialized journey. Searched journeys carry a station-return
    /// advisory; frontier tradeoffs are shown as found.
    fn window_journey(
        &mut self,
        ends: &Endpoints,
        journey: &TimetableMatrixJourney,
        opt: &Options,
        cache: &mut MatrixMaterializationCache,
        advisory: bool,
    ) -> Result<Value> {
        let mut value = self.materialize(
            journey,
            [&ends.origin, &ends.destination],
            true,
            opt,
            [&ends.a, &ends.b],
            Some(cache),
        )?;
        value["status"] = json!("ready");
        value["mode"] = json!("transit");
        if advisory && let Some(cycle) = returned_station_cycle(self, &value) {
            value["returnedStationCycle"] = cycle;
        }
        Ok(value)
    }

    /// Replace each transit choice whose last ride `walk_the_rest` beats. The
    /// replacements park in the window's `parking` cache with its other choices.
    #[allow(clippy::too_many_arguments)]
    fn walk_the_rest_choices(
        &mut self,
        ends: &Endpoints,
        opt: &Options,
        horizon: f64,
        km: f64,
        plans: &mut [Plan],
        tradeoffs: &mut [Plan],
        parking: &mut MatrixMaterializationCache,
    ) -> Result<[Candidates; 2]> {
        let wide = Options {
            walk_m: km * 1000.,
            ..*opt
        };
        let (a, b) = self.point_candidates(&ends.origin, &ends.destination, &wide)?;
        let egress: HashMap<u32, f64> =
            b.stops
                .iter()
                .zip(&b.seconds)
                .fold(HashMap::new(), |mut out, (&stop, &walk)| {
                    let entry = out.entry(stop).or_insert(f64::INFINITY);
                    *entry = entry.min(walk);
                    out
                });
        let wide_ends = Endpoints {
            origin: ends.origin.clone(),
            destination: ends.destination.clone(),
            a,
            b,
        };
        let mut cache = MatrixMaterializationCache::default();
        let mut found: HashMap<String, Option<(TimetableMatrixJourney, Value)>> = HashMap::new();
        for plan in plans.iter_mut().chain(tradeoffs.iter_mut()) {
            let Some((journey, t)) = &plan.source else {
                continue;
            };
            let key = format!("{t}:{}", serde_json::to_string(&journey.legs)?);
            if !found.contains_key(&key) {
                let at = opt.at_minute(*t, horizon);
                let shorter = match walk_the_rest(journey, &egress) {
                    // Materialization proves the wider endpoint evidence covers
                    // the whole journey; otherwise the choice stays as it was.
                    Some(shorter) => self
                        .window_journey(&wide_ends, &shorter, &at, &mut cache, true)
                        .ok()
                        .map(|mut value| {
                            parking.park(&mut value);
                            (shorter, value)
                        }),
                    None => None,
                };
                found.insert(key.clone(), shorter);
            }
            let Some((shorter, value)) = &found[&key] else {
                continue;
            };
            let mut value = if (depart(value) - depart(&plan.value)).abs() < 1e-9 {
                value.clone()
            } else {
                retime(value, depart(&plan.value), latest_catch(value))
            };
            let ordinary = shorter
                .legs
                .last()
                .and_then(|l| l.from_stop)
                .is_some_and(|stop| ends.b.stops.contains(&stop));
            if !ordinary {
                value["expandedWalkingLimitKm"] = json!(km);
            }
            plan.value = value;
            plan.source = Some((shorter.clone(), *t));
            plan.wide = true;
        }
        Ok([wide_ends.a, wide_ends.b])
    }

    /// Composed journey choices for a Route; see the module documentation.
    pub(super) fn route_journeys(&mut self, q: &Value) -> Result<Value> {
        let mut result = self.route_journeys_inner(q)?;
        // Optional transit choices must buy something over the actual walking
        // path. A tiny bus detour that walks at least as long and takes at least
        // as long has no benefit, even if its vehicle chain is distinct.
        if q["requireTransitRide"] != true && via(q).is_none_or(|v| v.is_empty()) {
            let origin = self.point(&q["origin"])?;
            let destination = self.point(&q["destination"])?;
            let opt = Options::parse(q)?;
            // A street walk is never shorter than the straight line between
            // the endpoints (less a margin for edge lengths measured another
            // way). When every choice beats that bound and the first is
            // selected, the walk cannot change the result: skip its search.
            let bound = vigo_route::geo::haversine_km(origin.coordinate, destination.coordinate)
                / opt.walk_speed.unwrap_or(self.speed)
                * 60.
                * 0.99;
            let settled = result["choices"].as_array().is_none_or(|plans| {
                result["selectedChoice"].as_u64() == Some(0)
                    && plans.iter().all(|plan| useful_against_walk(plan, bound))
            });
            if !settled {
                let mut walkq = q.clone();
                walkq["allowLongWalk"] = json!(true);
                // Only how long the walk takes matters, even if it would have
                // to begin before the day does.
                let mut opt = opt;
                if opt.arrive {
                    opt.time += 86_400.;
                    opt.end = opt.time;
                    opt.start = opt.time - number(q, "horizonMinutes", 480., 1., 2880.)? * 60.;
                }
                if let Ok(walk) = self.street_route(&walkq, &origin, &destination, &opt, "walk")
                    && walk["status"] == "ready"
                    && let Some(duration) = walk["durationMinutes"].as_f64()
                    && let Some(plans) = result["choices"].as_array_mut()
                {
                    let selected = plans.first().cloned();
                    plans.retain(|p| useful_against_walk(p, duration));
                    // Preserve a useful primary when no optional choices
                    // survived; the ordinary walking limit still governs
                    // walk-only results.
                    if plans.is_empty()
                        && let Some(selected) = selected
                    {
                        plans.push(selected);
                    }
                    result["selectedChoice"] = json!(0);
                }
            }
        }
        Ok(result)
    }

    fn route_journeys_inner(&mut self, q: &Value) -> Result<Value> {
        validate(q)?;
        if q["windowChoices"] == "tradeoffs" {
            return self.tradeoff_window(q);
        }
        let evidence = flag(q, "includeEarliestTransit", false)?;
        let km = q
            .get("expandedWalkKm")
            .map(|_| number(q, "expandedWalkKm", 2.4, 0.2, 5.))
            .transpose()?;
        let Some(km) = km.filter(|_| {
            q["mode"].as_str().unwrap_or("transit") == "transit"
                && self.metadata["accessibility"]["profile"] != "wheelchair-strict-v1"
        }) else {
            return self.journeys_once(q, evidence);
        };
        let mut wider = q.clone();
        let object = wider.as_object_mut().unwrap();
        object.remove("expandedWalkKm");
        object.remove("includeEarliestTransit");
        object.insert("maxWalkKm".into(), json!(km));
        object.insert("requireTransitRide".into(), json!(true));
        object.insert("allowLongWalk".into(), json!(false));
        // Few wider choices survive the merge below: search shared services
        // only for those. A scheduled request keeps one timetable throughout,
        // as the preferred search needs no longer coverage than the wider one.
        let defer = flag(q, "sharedLegs", false)?
            && q.get("realtimeSnapshot").is_none()
            && self.query_live.is_none()
            && self.window_shared_legs.is_none();
        if defer {
            self.window_shared_legs = Some(vec![]);
        }
        let searched = self.journeys_once(&wider, false);
        let deferred = if defer {
            self.window_shared_legs.take()
        } else {
            None
        };
        // A failed wider search leaves the ordinary choices unchanged.
        let Ok(wider) = searched else {
            return self.journeys_once(q, evidence);
        };
        let preferred_m = number(q, "maxWalkKm", 1.2, 0., 100.)? * 1000.;
        let walk_m = |leg: Option<&Value>| {
            leg.filter(|leg| leg["kind"] == "walk")
                .and_then(|leg| leg["distanceMeters"].as_f64())
                .unwrap_or(0.)
        };
        let walks_farther =
            |plan: &Value| walk_m(legs(plan).first()).max(walk_m(legs(plan).last())) > preferred_m;
        // The date is wrong for a preferred search that would find no ride. The
        // wider one tells, unless what it found takes a longer walk.
        if self.ride_on_the_day {
            let choices = wider["choices"].as_array().into_iter().flatten();
            let mut today = choices
                .filter(|p| p["status"] == "ready" && rides(p).next().is_some())
                .filter(|p| depart(p) >= 0.)
                .peekable();
            if today.peek().is_none()
                || today.all(walks_farther) && !self.ride_leaves_on_the_day(q)?
            {
                return fail("No ride leaves on the requested date");
            }
        }
        // Search the preferred walking limit only as far as a choice could
        // still matter: arriving more than one wider journey (at least 30
        // minutes) after the best wider arrival is never worth the saved
        // walk. Without this bound a sparse late service at the walking limit
        // was listed hours after a slightly longer walk, and every window
        // sample searched the whole default horizon to find it.
        let deadline = wider["choices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["status"] == "ready" && rides(p).next().is_some())
            .map(|p| arrive(p) + minutes(p, "durationMinutes").max(30.))
            .fold(f64::INFINITY, f64::min);
        let mut preferred = q.clone();
        if let Some(time) = departure_minutes(q)
            && deadline.is_finite()
        {
            let horizon = number(q, "horizonMinutes", 480., 1., 2880.)?;
            let bounded = (deadline - time).ceil().clamp(60., horizon);
            preferred["horizonMinutes"] = json!(bounded);
        }
        let mut result = self.journeys_once(&preferred, evidence)?;
        if let Some(choices) = result["choices"].as_array_mut() {
            choices.retain(|plan| plan["status"] != "ready" || arrive(plan) <= deadline);
        }
        // The same vehicles left or reached at other minutes are another choice.
        let key = |plan: &Value| format!("{}-{}@{}", depart(plan), arrive(plan), witness(plan));
        let mut baseline: Vec<Value> = vec![];
        let mut seen = HashSet::new();
        for plan in result["choices"].as_array().into_iter().flatten() {
            if plan["status"] == "ready" && seen.insert(key(plan)) {
                baseline.push(plan.clone());
            }
        }
        let best_arrival = baseline.iter().map(arrive).fold(f64::INFINITY, f64::min);
        let best_duration = baseline
            .iter()
            .map(|p| minutes(p, "durationMinutes"))
            .fold(f64::INFINITY, f64::min);
        // The wider search also finds journeys within the preferred limit,
        // often the same vehicles retimed to another window minute. Those
        // are not walking tradeoffs: drop repeated vehicle chains and mark
        // only journeys whose first or last walk exceeds the preferred limit.
        let vehicles: HashSet<_> = baseline.iter().map(witness).collect();
        let mut extra = vec![];
        for plan in wider["choices"].as_array().into_iter().flatten() {
            if plan["status"] != "ready" || rides(plan).next().is_none() || !seen.insert(key(plan))
            {
                continue;
            }
            let expanded = walks_farther(plan);
            if !expanded && vehicles.contains(&witness(plan)) {
                continue;
            }
            // More walking must buy a strictly earlier arrival, by at least
            // the displayed minute; a shorter but later journey is not offered.
            // Journeys within the preferred limit keep the shorter-journey case.
            let improves = if expanded {
                arrive(plan) <= best_arrival - 1.
            } else {
                arrive(plan) < best_arrival || minutes(plan, "durationMinutes") < best_duration
            };
            if improves {
                let mut plan = plan.clone();
                plan["recommended"] = json!(false);
                if expanded {
                    plan["expandedWalkingLimitKm"] = json!(km);
                }
                extra.push(plan);
            }
        }
        if extra.is_empty() {
            return Ok(result);
        }
        // The preferred walking limit is the rider's rule: its journeys stay
        // and one of them is selected. Wider walking only adds the earliest
        // arrival, the shortest journey and the fewest boardings it makes
        // possible, rather than crowding the list with every line that a
        // longer walk reaches.
        let by = |key: fn(&Value) -> f64| {
            move |l: &&Value, r: &&Value| {
                key(l)
                    .total_cmp(&key(r))
                    .then(depart(r).total_cmp(&depart(l)))
            }
        };
        let (wider_only, within): (Vec<_>, Vec<_>) = extra
            .into_iter()
            .partition(|plan| plan["expandedWalkingLimitKm"].is_number());
        let fewest = baseline.iter().map(boardings).min().unwrap_or(usize::MAX);
        let mut kept: Vec<&Value> = vec![];
        for plan in [
            wider_only.iter().min_by(by(arrive)),
            wider_only
                .iter()
                .min_by(by(|p| minutes(p, "durationMinutes"))),
            wider_only
                .iter()
                .filter(|p| boardings(p) < fewest)
                .min_by(by(|p| boardings(p) as f64 * 1e4 + arrive(p))),
        ]
        .into_iter()
        .flatten()
        {
            if !kept.iter().any(|k| std::ptr::eq(*k, plan)) {
                kept.push(plan);
            }
        }
        let combined: Vec<Value> = baseline
            .into_iter()
            .chain(within)
            .chain(kept.into_iter().cloned())
            .collect();
        let mut choices: Vec<Value> = merge_services(&combined, MAXIMUM_MERGED_CHOICES)
            .into_iter()
            .map(|i| combined[i].clone())
            .collect();
        choices.sort_by(compare_arrival);
        if let Some(deferred) = &deferred {
            self.resolve_shared_legs(choices.iter_mut(), deferred)?;
        }
        let selected = choices
            .iter()
            .position(|plan| !plan["expandedWalkingLimitKm"].is_number())
            .unwrap_or(0);
        result["choices"] = Value::Array(choices);
        result["selectedChoice"] = json!(selected);
        Ok(result)
    }

    /// Whether an arrive-by request reaches its point by a ride that leaves on
    /// the requested date, or this is not known without a full search.
    fn ride_leaves_on_the_day(&mut self, q: &Value) -> Result<bool> {
        let opt = Options::parse(q)?;
        self.activate(&without_options(q))?;
        let origin = self.point(&q["origin"])?;
        let destination = self.point(&q["destination"])?;
        let (a, b) = self.point_candidates(&origin, &destination, &opt)?;
        if a.stops.is_empty() || b.stops.is_empty() {
            return Ok(false);
        }
        let input = Self::matrix_input(&[a], &[b], &opt, true);
        let t = self.timetable.as_mut().ok_or("Timetable is not active")?;
        Ok(point::may_arrive(&mut t.kernel, &input))
    }

    fn journeys_once(&mut self, q: &Value, evidence: bool) -> Result<Value> {
        let window = number(q, "windowMinutes", 0., 0., 240.)?;
        if q["windowChoices"] == "supported"
            && let Some(points) = via(q).filter(|points| !points.is_empty())
        {
            return self.supported_via(q, points);
        }
        let mut result = if window > 0. && q["windowChoices"] == "supported" {
            self.supported_window(q, window)?
        } else if window > 0. {
            // A frontier window keeps its own sampled choices.
            let mut result = self.route_options(&without_options(q), false)?;
            if result["choices"].is_null() {
                result["choices"] = json!([result.clone()]);
            }
            result["selectedChoice"] = json!(0);
            result
        } else {
            let request = without_options(q);
            let mut result = self.route_options(&request, false)?;
            let alternatives = result
                .as_object_mut()
                .and_then(|o| o.remove("choices"))
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            result.as_object_mut().unwrap().remove("alternativeSearch");
            let mut plans = vec![result.clone()];
            plans.extend(alternatives);
            let selected = merge_services(&plans, MAXIMUM_MERGED_CHOICES);
            let choices: Vec<Value> = if selected.is_empty() {
                vec![result.clone()]
            } else {
                selected.iter().map(|&i| plans[i].clone()).collect()
            };
            let position = choices.iter().position(|c| c == &result).unwrap_or(0);
            result["choices"] = Value::Array(choices);
            result["selectedChoice"] = json!(position);
            result
        };
        if evidence {
            let mut found = result
                .get_mut("window")
                .and_then(|w| w.get_mut("earliestTransit"))
                .map_or(Value::Null, Value::take);
            if found.is_null() {
                found = earliest_transit(result["choices"].as_array().into_iter().flatten())
                    .unwrap_or(Value::Null);
            }
            if found.is_null() {
                // Walking wins every choice: search transit alone.
                let mut probe = without_options(q);
                probe["requireTransitRide"] = json!(true);
                if window > 0. && q["windowChoices"] == "supported" {
                    probe["windowChoices"] = json!("supported");
                }
                found = match self.journeys_once(&probe, false) {
                    Ok(probed) => earliest_transit(probed["choices"].as_array().into_iter().flatten())
                        .unwrap_or_else(|| json!({"status":"none",
                            "detail":"No scheduled transit option was found in the selected search window."})),
                    Err(error) => json!({"status":"unavailable","detail":error.to_string()}),
                };
            }
            result["earliestTransit"] = found;
        }
        if let Some(window) = result.get_mut("window").and_then(Value::as_object_mut) {
            window.remove("earliestTransit");
        }
        Ok(result)
    }

    fn supported_window(&mut self, q: &Value, window: f64) -> Result<Value> {
        let started = std::time::Instant::now();
        let opt = Options::parse(q)?;
        let step = number(q, "windowStepMinutes", 1., 1., 60.)?;
        let center = opt.time / 60.;
        let end = center + window;
        let horizon = opt.end - opt.start;
        let samples: Vec<f64> = (0..)
            .map(|i| center + f64::from(i) * step)
            .take_while(|&m| m <= end + 1e-9)
            .collect();
        // One activation for the latest sample covers every sample's horizon.
        let mut activation = without_options(q);
        let object = activation.as_object_mut().unwrap();
        object.remove("time");
        object.insert("timeMinutes".into(), json!(end));
        self.activate(&activation)?;
        let origin = self.point(&q["origin"])?;
        let destination = self.point(&q["destination"])?;
        let (a, b) = self.point_candidates(&origin, &destination, &opt)?;
        let ends = Endpoints {
            origin,
            destination,
            a,
            b,
        };
        let ride_required = flag(q, "requireTransitRide", false)?;
        // Candidates are retimed, ranked and mostly discarded; only the
        // returned choices need their lines, calls and endpoint details.
        let mut cache = MatrixMaterializationCache::parking();
        // The direct walk does not depend on the clock: search it once.
        let mut walk: Option<Option<Value>> = None;
        let mut plans: Vec<Plan> = vec![];
        let mut tradeoffs: Vec<Plan> = vec![];
        let mut detour_samples = HashSet::new();
        let mut collect_frontier = true;
        let (mut searches, mut walk_reuses) = (0, 0);
        // Expanded-walk replacements inspect endpoint evidence during selection.
        // Other windows only need native clocks, stop IDs and public line names.
        let defer_display = q.get("expandedWalkKm").is_none();
        let mut first_blocked = None;
        let ranked_request =
            crate::route_alternatives::parse(q)?.map(|request| RouteAlternativeRequest {
                limit: Some(64),
                ..request
            });
        let mut ranked = None;
        let mut prefetched: HashMap<u64, Prefetched> = HashMap::new();
        let mut prefetching = true;
        let mut index = 0;
        while index < samples.len() {
            let t = samples[index];
            let at = opt.at_minute(t, horizon);
            let mut scalar = None;
            let retain = (index == 0
                && ranked_request.is_some()
                && !opt.arrive
                && opt.max_boardings.is_none()
                && at.start == opt.start
                && at.end == opt.end)
                .then_some(&mut scalar);
            let sample = match prefetched.remove(&t.to_bits()) {
                // A sample searched ahead with the same collection setting
                // is the one this pass would search now.
                Some(ahead) if retain.is_none() && ahead.collect_before == collect_frontier => {
                    collect_frontier = ahead.collect_after;
                    ahead.sample?
                }
                _ => self.window_sample(&ends, &at, &mut collect_frontier, retain)?,
            };
            let (journey, frontier) = match sample {
                Some((journey, detours, frontier)) => {
                    if detours {
                        detour_samples.insert(t.to_bits());
                    }
                    (Some(journey), frontier)
                }
                None => (None, vec![]),
            };
            if index == 0
                && let Some(request) = ranked_request.as_ref()
            {
                // A retained scalar means this sample searched the requested
                // clock. Its certified journey has the lexicographic least
                // arrival, boardings and walking, which a certification
                // without slack finds again. Simplifying keeps arrival and
                // boardings, the only values the ranked search reads at a
                // fixed departure. A scan without a ride takes the Matrix
                // rounds instead, so it is searched as before.
                let reusable = matches!((&scalar, &journey), (Some(witness), Some(best))
                    if witness.best_boardings.is_some_and(|b| b > 0)
                        && witness.best_arrival.is_some_and(|a| best.arrival <= a + 0.1));
                let certified = if reusable {
                    journey.clone()
                } else {
                    self.window_search(&ends, &opt, scalar)?
                };
                ranked = Some(match certified {
                    Some(best) => self.window_alternatives(&ends, &opt, &best, Some(request))?,
                    None => Search::default(),
                });
            }
            searches += 1;
            let transit = match &journey {
                Some(journey) if defer_display => Some(self.window_ranking_journey(journey)?),
                Some(journey) => Some(self.window_journey(&ends, journey, &at, &mut cache, true)?),
                None => None,
            };
            let considers_walk = !ride_required
                && (transit.is_some()
                    || (ends.origin.stop.is_none() && ends.destination.stop.is_none()));
            let walk_plan = if considers_walk {
                if walk.is_none() {
                    let mut found =
                        self.street_route(q, &ends.origin, &ends.destination, &opt, "walk")?;
                    cache.park(&mut found);
                    walk = Some((found["status"] == "ready").then_some(found));
                }
                walk.clone().flatten()
            } else {
                None
            };
            if let Some(w) = walk_plan.filter(|w| {
                transit
                    .as_ref()
                    .is_none_or(|j| t + minutes(w, "durationMinutes") <= arrive(j))
            }) {
                // Later departures cannot arrive before this transit arrival
                // inside the original horizon; walking wins until then.
                let through = transit
                    .as_ref()
                    .map_or(f64::INFINITY, |j| arrive(j) * 60.)
                    .min(at.end)
                    / 60.
                    - minutes(&w, "durationMinutes");
                plans.push(Plan {
                    value: retime(&w, t, None),
                    source: None,
                    wide: false,
                    deferred: None,
                });
                index += 1;
                while index < samples.len() && samples[index] <= through {
                    plans.push(Plan {
                        value: retime(&w, samples[index], None),
                        source: None,
                        wide: false,
                        deferred: None,
                    });
                    index += 1;
                    walk_reuses += 1;
                }
                continue;
            }
            let (Some(journey), Some(value)) = (journey, transit) else {
                first_blocked.get_or_insert(t);
                plans.push(Plan {
                    value: json!({"status":"blocked","departureMinutes":t}),
                    source: None,
                    wide: false,
                    deferred: None,
                });
                index += 1;
                continue;
            };
            // Transit wins this sample: its bounded Pareto alternatives are
            // tradeoffs, shown at the latest window minute that catches them.
            for alternative in frontier {
                let value = if defer_display {
                    self.window_ranking_journey(&alternative)?
                } else {
                    self.window_journey(&ends, &alternative, &at, &mut cache, false)?
                };
                let Some(catch) = latest_catch(&value) else {
                    continue;
                };
                // Keep the requested clock when boardable.
                let start = if center >= t && center <= catch {
                    center
                } else {
                    end.min(catch)
                };
                tradeoffs.push(Plan {
                    value: retime(&value, start, Some(catch)),
                    source: Some((alternative, t)),
                    wide: false,
                    deferred: defer_display.then_some(DeferredWindowJourney::Tradeoff),
                });
            }
            let Some(catch) = latest_catch(&value) else {
                plans.push(Plan {
                    value,
                    source: Some((journey, t)),
                    wide: false,
                    deferred: defer_display.then_some(DeferredWindowJourney::Sample),
                });
                index += 1;
                continue;
            };
            let sound = (arrive(&value) + 0.001) * 60. + WINDOW_ARRIVAL_SLACK_SECONDS
                <= (t * 60.).round() + horizon;
            let mut filled = 0;
            while index < samples.len() && samples[index] <= catch + 1e-9 && (filled == 0 || sound)
            {
                plans.push(Plan {
                    value: retime(&value, samples[index], Some(catch)),
                    source: Some((journey.clone(), t)),
                    wide: false,
                    deferred: defer_display.then_some(DeferredWindowJourney::Sample),
                });
                index += 1;
                filled += 1;
            }
            if filled == 0 {
                plans.push(Plan {
                    value,
                    source: Some((journey, t)),
                    wide: false,
                    deferred: defer_display.then_some(DeferredWindowJourney::Sample),
                });
                index += 1;
            }
            // A journey arriving near the end of its scan horizon cannot
            // stand for later minutes, which see further. Each later minute
            // that still catches it needs its own search, as usually do the
            // minutes after: search the rest of the window ahead, together.
            // Results never depend on which searches ran ahead.
            if prefetching && !sound && index + 1 < samples.len() && samples[index] <= catch + 1e-9
            {
                prefetching = false;
                prefetched = self.prefetch_samples(
                    &ends,
                    &opt,
                    horizon,
                    &samples[index..],
                    collect_frontier,
                )?;
            }
        }
        let earliest = earliest_transit(plans.iter().map(|p| &p.value));
        let ready_count = plans
            .iter()
            .filter(|p| p.value["status"] == "ready")
            .count();
        // A complete walk is a peer choice, not only an access leg, up to the
        // preferred walking limit.
        let mut direct = vec![];
        if !ride_required {
            let preferred_km = if flag(q, "allowLongWalk", true)? {
                number(q, "maxWalkKm", 1.2, 0., 100.)?.clamp(0.05, 100.)
            } else {
                number(q, "maxWalkKm", 1.2, 0., 100.)?.clamp(0.2, 5.)
            };
            let limit_m = (preferred_km * 1000.)
                .min(horizon / 3600. * opt.walk_speed.unwrap_or(self.speed) * 1000.);
            if walk.is_none() {
                let mut found =
                    self.street_route(q, &ends.origin, &ends.destination, &opt, "walk")?;
                cache.park(&mut found);
                walk = Some((found["status"] == "ready").then_some(found));
            }
            if let Some(w) = walk.clone().flatten()
                && w["distanceMeters"]
                    .as_f64()
                    .is_some_and(|d| d <= limit_m + 1e-6)
            {
                let mut value = retime(&w, center, None);
                value["alternativeStrategy"] = json!("long_walk_direct");
                direct.push(Plan {
                    value,
                    source: None,
                    wide: false,
                    deferred: None,
                });
            }
        }
        let primary_center = plans
            .iter()
            .find(|p| (depart(&p.value) - center).abs() < 1e-6)
            .map(|p| p.value.clone());
        // A final ride that only shortens an over-limit walk, at the cost of
        // its wait, gives way to that walk when the wider-walk setup allows
        // it: the choice is replaced, never added.
        // The expanded walking limit's endpoint evidence, which a walk-the-rest
        // source needs when it is rebuilt.
        let mut wide_access: Option<[Candidates; 2]> = None;
        if let Some(km) = q
            .get("expandedWalkKm")
            .map(|_| number(q, "expandedWalkKm", 2.4, 0.2, 5.))
            .transpose()?
            .filter(|_| self.metadata["accessibility"]["profile"] != "wheelchair-strict-v1")
        {
            wide_access = Some(self.walk_the_rest_choices(
                &ends,
                &opt,
                horizon,
                km,
                &mut plans,
                &mut tradeoffs,
                &mut cache,
            )?);
        }
        // A sample's own journey that still detours through a turnaround is
        // left out while the window offers any other transit journey.
        let detoured = |plan: &Plan| {
            plan.source
                .as_ref()
                .is_some_and(|(_, t)| detour_samples.contains(&t.to_bits()))
        };
        let other_transit = plans
            .iter()
            .chain(&tradeoffs)
            .any(|p| p.value["status"] == "ready" && p.value["mode"] == "transit" && !detoured(p));
        if other_transit {
            plans.retain(|p| !detoured(p));
        }
        let pool: Vec<Plan> = plans.into_iter().chain(tradeoffs).chain(direct).collect();
        let mut choices = select_supported(pool, center, MAXIMUM_WINDOW_CHOICES);
        // Ranked alternatives at the requested time join the window's choices.
        let mut ranked_search = None;
        if let Some(search) = ranked {
            let at = Options { ..opt };
            ranked_search = Some(match &search.unsupported {
                None => json!({"status":"complete"}),
                Some(reason) => json!({"status":"unavailable","reason":reason}),
            });
            let window_count = choices.len();
            let (mut values, mut sources): (Vec<_>, Vec<_>) = choices
                .into_iter()
                .map(|plan| (plan.value, (plan.source, plan.wide, plan.deferred)))
                .unzip();
            for alternative in search.alternatives {
                values.push(self.window_ranking_journey(&alternative)?);
                sources.push((Some((alternative, center)), false, None));
            }
            let selected = merge_services(&values, MAXIMUM_MERGED_CHOICES);
            choices = Vec::with_capacity(selected.len());
            for index in selected {
                let (source, wide, deferred) = &mut sources[index];
                let mut value = values[index].take();
                if index >= window_count {
                    let (candidate, _) = source.as_ref().unwrap();
                    value = self.window_journey(&ends, candidate, &at, &mut cache, true)?;
                    value["recommended"] = json!(false);
                    value["choiceLabel"] = json!("Another route");
                }
                choices.push(Plan {
                    value,
                    source: source.take(),
                    wide: *wide,
                    deferred: *deferred,
                });
            }
        }
        let shared_legs = flag(q, "sharedLegs", false)?;
        let window_record = json!({"minutes":window,"stepMinutes":step,"searches":searches,
            "coverage":"sampled_with_catch_reuse","direction":"later_departures",
            "choices":"supported","maximumJourneys":if ranked_search.is_some() {MAXIMUM_MERGED_CHOICES} else {MAXIMUM_WINDOW_CHOICES},
            "readyCount":ready_count,"sampleCount":samples.len(),"directWalkSampleReuses":walk_reuses,
            "startMinutes":center,"endMinutes":end,"windowQueryMs":started.elapsed().as_secs_f64() * 1000.,
            "earliestTransit":earliest});
        let mut values = vec![];
        // A caller that keeps only some choices searches their shared services.
        let base = self.window_shared_legs.as_ref().map(Vec::len);
        let mut deferred = vec![];
        for mut plan in choices {
            if let (Some(role), Some((journey, t))) = (plan.deferred, plan.source.as_ref()) {
                let at = opt.at_minute(*t, horizon);
                let mut full = self.window_journey(
                    &ends,
                    journey,
                    &at,
                    &mut cache,
                    matches!(role, DeferredWindowJourney::Sample),
                )?;
                if let Some(sample) = plan.value["windowSample"]["sampleMinutes"].as_f64() {
                    let departure = full["departureMinutes"].as_f64().unwrap();
                    move_start(&mut full, sample - departure);
                }
                if let Value::Object(fields) = full {
                    plan.value.as_object_mut().unwrap().extend(fields);
                }
            }
            cache.unpark(&mut plan.value);
            // Refine only selected witnesses. Changing the best journey before
            // collecting its frontier can hide a later, shorter departure.
            // Preserve the selected endpoint clocks and all ranking metadata.
            if let Some((journey, t)) = plan.source.as_mut()
                && self
                    .timetable
                    .as_ref()
                    .unwrap()
                    .kernel
                    .improve_interchanges(journey)
            {
                let at = opt.at_minute(*t, horizon);
                let access = match (&wide_access, plan.wide) {
                    (Some([a, b]), true) => [a, b],
                    _ => [&ends.a, &ends.b],
                };
                let mut refined = self.materialize(
                    journey,
                    [&ends.origin, &ends.destination],
                    true,
                    &at,
                    access,
                    Some(&mut cache),
                )?;
                cache.unpark(&mut refined);
                let delta = depart(&plan.value) - depart(&refined);
                move_start(&mut refined, delta);
                if let Value::Object(fields) = refined {
                    plan.value.as_object_mut().unwrap().extend(fields);
                }
            }
            if shared_legs
                && plan.value["mode"] == "transit"
                && let Some((journey, t)) = plan.source.take()
            {
                let at = opt.at_minute(t, horizon);
                let wide = plan.wide && wide_access.is_some();
                if let Some(base) = base {
                    plan.value[DEFERRED_SHARED_LEGS] = json!(base + deferred.len());
                    deferred.push((journey, at, wide));
                } else {
                    let access = match (&wide_access, wide) {
                        (Some([a, b]), true) => [a, b],
                        _ => [&ends.a, &ends.b],
                    };
                    plan.value["sharedLegAlternatives"] = self.shared_leg_alternatives(
                        &plan.value,
                        &journey,
                        [&ends.origin, &ends.destination],
                        &at,
                        access,
                    )?;
                }
            }
            values.push(plan.value);
        }
        let mut output = match values.first() {
            Some(first) => first.clone(),
            None => {
                // No journey: the requested clock's failure, with its access evidence.
                let reason = if ends.a.stops.is_empty() || ends.b.stops.is_empty() {
                    "no_access"
                } else {
                    "no_path"
                };
                let mut blocked = primary_center
                    .filter(|p| p["status"] == "blocked")
                    .unwrap_or_else(|| json!({"status":"blocked"}));
                blocked["reason"] = json!(reason);
                blocked["mode"] = json!("transit");
                blocked["departureMinutes"] = json!(first_blocked.unwrap_or(center));
                blocked["access"] = json!({"origin":self.access_status(&ends.origin,"origin",&ends.a,&opt,true)?,
                    "destination":self.access_status(&ends.destination,"destination",&ends.b,&opt,true)?});
                blocked
            }
        };
        // A window without a journey reports its failure as the only choice.
        output["choices"] = if values.is_empty() {
            json!([output.clone()])
        } else {
            Value::Array(values)
        };
        output["selectedChoice"] = json!(0);
        output["window"] = window_record;
        if let Some(search) = ranked_search {
            output["window"]["alternativeSearch"] = search;
        }
        output["serviceDate"] = q["serviceDate"].clone();
        output["diagnostics"]["realtime"] = self.realtime_diagnostics();
        output["diagnostics"]["originAccess"] = json!({"candidateCount":ends.a.stops.len()});
        output["diagnostics"]["destinationAccess"] = json!({"candidateCount":ends.b.stops.len()});
        output["warnings"] = self.metadata["routingLimitations"].clone();
        output["dataMode"] = json!(if q.get("realtimeSnapshot").is_some()
            || self.query_live.is_some()
        {
            "realtime"
        } else {
            "scheduled"
        });
        if !deferred.is_empty() {
            let timetable = self.timetable_identity();
            let Endpoints {
                origin,
                destination,
                a,
                b,
            } = ends;
            // Each deferred journey keeps the endpoint evidence it was
            // materialized with: the ordinary limit's, or the expanded one's.
            let context = |access: [Candidates; 2]| {
                Rc::new(SharedLegsContext {
                    origin: origin.clone(),
                    destination: destination.clone(),
                    access,
                    timetable: timetable.clone(),
                    refresh_access: false,
                })
            };
            let ordinary = context([a, b]);
            let wide = wide_access.map(context);
            let buffer = self.window_shared_legs.as_mut().unwrap();
            buffer.extend(deferred.into_iter().map(|(journey, opt, expanded)| {
                DeferredSharedLegs {
                    journey,
                    opt,
                    context: match (&wide, expanded) {
                        (Some(wide), true) => wide.clone(),
                        _ => ordinary.clone(),
                    },
                }
            }));
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ride(trip: &str, route: &str, from: &str, to: &str, start: f64, end: f64) -> Value {
        json!({"kind":"ride","tripId":trip,"routeId":route,"route":{"shortName":route},
            "fromStopId":from,"toStopId":to,"departureMinutes":start,"arrivalMinutes":end,
            "durationMinutes":end - start})
    }
    fn walk(start: f64, end: f64) -> Value {
        json!({"kind":"walk","departureMinutes":start,"arrivalMinutes":end,"durationMinutes":end - start})
    }
    fn plan(depart: f64, legs: Vec<Value>) -> Value {
        let arrival = legs.last().unwrap()["arrivalMinutes"].as_f64().unwrap();
        let walk: f64 = legs
            .iter()
            .filter(|l| l["kind"] == "walk")
            .map(|l| l["durationMinutes"].as_f64().unwrap())
            .sum();
        json!({"status":"ready","mode":"transit","departureMinutes":depart,"arrivalMinutes":arrival,
            "durationMinutes":arrival - depart,"walkMinutes":walk,"waitMinutes":0,"legs":legs})
    }

    fn kernel_leg(
        trip: Option<u32>,
        from: Option<u32>,
        to: Option<u32>,
        at: [f64; 2],
    ) -> TimetableMatrixLeg {
        TimetableMatrixLeg {
            in_seat_seconds: None,
            kind: if trip.is_some() { "ride" } else { "walk" }.into(),
            from_stop: from,
            to_stop: to,
            trip,
            board_sequence: trip.map(|_| 0.),
            alight_sequence: trip.map(|_| 1.),
            departure: at[0],
            arrival: at[1],
        }
    }

    #[test]
    fn a_short_final_ride_gives_way_to_walking_the_rest() {
        // Rail to stop 2 at 600 s, walk to stop 3, wait 8 min, 2 min bus to
        // stop 4, then walk: arrival 1800 s.
        let journey = TimetableMatrixJourney {
            departure: 0.,
            arrival: 1800.,
            boardings: 2,
            walking_seconds: 600.,
            ride_seconds: 720.,
            waiting_seconds: 480.,
            legs: vec![
                kernel_leg(None, None, Some(1), [0., 60.]),
                kernel_leg(Some(7), Some(1), Some(2), [60., 660.]),
                kernel_leg(None, Some(2), Some(3), [660., 900.]),
                kernel_leg(Some(8), Some(3), Some(4), [1380., 1500.]),
                kernel_leg(None, Some(4), None, [1500., 1800.]),
            ],
        };
        // Walking on from stop 2 takes 1080 s: arrival 1740 s, a minute sooner.
        let shorter = walk_the_rest(&journey, &HashMap::from([(2, 1080.), (4, 300.)])).unwrap();
        assert_eq!((shorter.arrival, shorter.boardings), (1740., 1));
        assert_eq!(shorter.legs.len(), 3);
        assert_eq!(
            (shorter.legs[2].from_stop, shorter.legs[2].to_stop),
            (Some(2), None)
        );
        assert_eq!(
            (shorter.walking_seconds, shorter.ride_seconds),
            (1140., 600.)
        );
        // Under a minute sooner, or out of reach, keeps the ride.
        assert!(walk_the_rest(&journey, &HashMap::from([(2, 1100.)])).is_none());
        assert!(walk_the_rest(&journey, &HashMap::from([(4, 300.)])).is_none());
    }

    #[test]
    fn retiming_moves_only_the_legs_before_the_first_boarding() {
        let journey = plan(
            480.,
            vec![
                walk(480., 485.),
                ride("t", "1", "A", "B", 492., 500.),
                walk(500., 503.),
            ],
        );
        assert_eq!(latest_catch(&journey), Some(487.));
        let later = retime(&journey, 486., Some(487.));
        assert_eq!(later["departureMinutes"], 486.);
        assert_eq!(later["legs"][0]["departureMinutes"], 486.);
        assert_eq!(later["legs"][1]["departureMinutes"], 492.);
        assert_eq!(later["durationMinutes"], 17.);
        assert_eq!(later["windowSample"]["reused"], true);
    }

    #[test]
    fn supported_choices_keep_a_shorter_later_departure_and_label_roles() {
        let center = 480.;
        let early = plan(
            480.,
            vec![
                walk(480., 482.),
                ride("a", "1", "A", "B", 485., 520.),
                walk(520., 522.),
            ],
        );
        // Leaves later, arrives later, but rides much shorter: a real choice.
        let short = plan(
            500.,
            vec![
                walk(500., 502.),
                ride("b", "2", "C", "D", 503., 525.),
                walk(525., 526.),
            ],
        );
        // Dominated in every criterion by `early`.
        let worse = plan(
            480.,
            vec![
                walk(480., 484.),
                ride("c", "3", "E", "F", 486., 530.),
                walk(530., 534.),
            ],
        );
        let pool = [early, short, worse].map(|value| Plan {
            value,
            source: None,
            wide: false,
            deferred: None,
        });
        let chosen = select_supported(pool.into_iter().collect(), center, 5);
        let labels: Vec<_> = chosen
            .iter()
            .map(|p| p.value["choiceLabel"].clone())
            .collect();
        assert_eq!(
            labels,
            vec![json!("Earliest arrival"), json!("Shortest journey")]
        );
        assert_eq!(chosen[0].value["recommended"], true);
        assert_eq!(chosen[0].value["selectedTimeChoice"], true);
    }

    #[test]
    fn one_representative_per_line_sequence_prefers_the_requested_clock() {
        let center = 480.;
        let exact = plan(
            480.,
            vec![walk(480., 482.), ride("a1", "1", "A", "B", 490., 500.)],
        );
        let later = plan(
            486.,
            vec![walk(486., 488.), ride("a1", "1", "A", "B", 490., 500.)],
        );
        let chosen = select_supported(
            vec![
                Plan {
                    value: later,
                    source: None,
                    wide: false,
                    deferred: None,
                },
                Plan {
                    value: exact,
                    source: None,
                    wide: false,
                    deferred: None,
                },
            ],
            center,
            5,
        );
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].value["departureMinutes"], 480.);
    }

    #[test]
    fn choices_rank_arrival_then_displayed_journey_before_walking() {
        let option = |route: &str, start: f64, end: f64, walking: f64| {
            plan(
                start,
                vec![
                    walk(start, start + walking),
                    ride(route, route, "A", "B", start + walking, end),
                ],
            )
        };
        let plans = vec![
            option("Red", 484., 522., 26.),
            option("69", 481., 526., 16.),
            option("85", 484., 526., 21.),
            option("91", 494., 535., 15.),
            option("83", 496., 535., 16.),
        ];
        assert_eq!(merge_services(&plans, 10), vec![0, 2, 1, 4, 3]);
        let mut order: Vec<usize> = (0..plans.len()).collect();
        order.sort_by(|&a, &b| compare_fastest(&plans[a], &plans[b], 480.));
        assert_eq!(order, vec![0, 2, 1, 4, 3]);
        let supported = select_supported(
            plans[1..3]
                .iter()
                .cloned()
                .map(|value| Plan {
                    value,
                    source: None,
                    wide: false,
                    deferred: None,
                })
                .collect(),
            480.,
            5,
        );
        assert_eq!(family(&supported[0].value), "85");
        assert_eq!(supported[0].value["recommended"], true);

        // Both queries start at 08:00, but access can wait until 08:04
        // for the second journey, so its displayed duration is shorter.
        let early = plan(
            480.,
            vec![walk(480., 485.), ride("a", "A", "A", "B", 485., 526.)],
        );
        let deferred = plan(
            480.,
            vec![walk(480., 488.), ride("b", "B", "A", "B", 492., 526.)],
        );
        assert_eq!(choice_journey_minutes(&deferred), 42.);
        assert_eq!(
            merge_services(&[early.clone(), deferred.clone()], 10),
            vec![1, 0]
        );
        assert!(compare_fastest(&deferred, &early, 480.).is_lt());
    }

    #[test]
    fn merged_services_keep_distinct_lines_before_repeat_departures() {
        let primary = plan(480., vec![ride("m1", "M", "A", "B", 480., 504.)]);
        let repeat = plan(482., vec![ride("m2", "M", "A", "B", 482., 506.)]);
        let rail = plan(483., vec![ride("r", "Rail", "A", "B", 483., 507.)]);
        assert_eq!(
            merge_services(&[primary.clone(), repeat, rail], 2),
            vec![0, 2]
        );
        // A dominated detour that rides the same final vehicle is dropped.
        let detour = plan(
            480.,
            vec![
                ride("x", "X", "A", "C", 480., 490.),
                ride("m1", "M", "C", "B", 491., 510.),
            ],
        );
        assert_eq!(merge_services(&[primary, detour], 10), vec![0]);
    }

    #[test]
    fn merged_services_drop_dominated_stop_variants_but_keep_walking_tradeoffs() {
        let best = plan(
            480.,
            vec![
                ride("bus", "86", "A", "X", 481., 495.),
                ride("rail", "Red", "X", "Y", 499., 520.),
                ride("last", "15", "Y", "B", 522., 540.),
                walk(540., 550.),
            ],
        );
        let worse = plan(
            480.,
            vec![
                ride("bus", "86", "A", "X", 481., 495.),
                ride("rail", "Red", "X", "Y", 499., 520.),
                ride("later", "15", "Y", "C", 524., 544.),
                walk(544., 556.),
            ],
        );
        let less_walk = plan(
            480.,
            vec![
                ride("bus", "86", "A", "X", 481., 495.),
                ride("rail", "Red", "X", "Y", 499., 520.),
                ride("closest", "15", "Y", "D", 524., 550.),
                walk(550., 552.),
            ],
        );
        assert_eq!(merge_services(&[best, worse, less_walk], 10), vec![0, 2]);
    }

    #[test]
    fn merged_services_collapse_subminute_variants_without_changing_primary() {
        let primary = plan(
            480.,
            vec![ride("a", "15", "A", "B", 481., 500.), walk(500., 510.2)],
        );
        let variant = plan(
            480.,
            vec![ride("a", "15", "A", "C", 481., 500.5), walk(500.5, 510.4)],
        );
        let later = plan(
            482.,
            vec![ride("b", "15", "A", "B", 483., 502.), walk(502., 512.4)],
        );
        let less_walk = plan(
            480.,
            vec![ride("a", "15", "A", "D", 481., 503.), walk(503., 511.)],
        );
        let other_line = plan(
            480.,
            vec![ride("c", "17", "A", "C", 481., 500.5), walk(500.5, 510.4)],
        );
        let duplicate = primary.clone();
        assert_eq!(
            merge_services(
                &[primary, variant, later, less_walk, other_line, duplicate],
                10
            ),
            vec![0, 4, 3, 2]
        );
    }

    #[test]
    fn merged_services_drop_cross_family_detours_and_keep_real_tradeoffs() {
        let better = plan(
            484.,
            vec![
                walk(484., 488.),
                ride("red", "Red", "Kendall", "Harvard", 488., 500.),
                walk(500., 503.),
                ride("bus", "66", "X", "Y", 504., 506.),
                walk(506., 513.),
            ],
        );
        let change = plan(
            484.,
            vec![
                walk(484., 488.),
                ride("red", "Red", "Kendall", "Central", 488., 490.),
                ride("later", "Red", "Central", "Harvard", 494., 498.),
                walk(498., 522.),
            ],
        );
        let fewer = plan(
            484.,
            vec![
                walk(484., 488.),
                ride("one", "Red", "Kendall", "Central", 488., 490.),
                walk(490., 517.),
            ],
        );
        let less_walk = plan(
            484.,
            vec![
                walk(484., 486.),
                ride("shuttle", "Shuttle", "A", "B", 486., 520.),
                walk(520., 522.),
            ],
        );
        let later = plan(
            490.,
            vec![
                walk(490., 494.),
                ride("late", "Other", "A", "B", 494., 500.),
                walk(500., 524.),
            ],
        );
        assert_eq!(
            merge_services(&[better, change, fewer, less_walk, later], 10),
            vec![0, 2, 3, 4]
        );
    }

    #[test]
    fn tiny_rides_must_improve_on_walking() {
        let detour = plan(
            480.,
            vec![
                walk(480., 496.),
                ride("bus", "83", "A", "B", 496., 497.),
                walk(497., 522.),
            ],
        );
        assert!(!useful_against_walk(&detour, 34.));
        let useful = plan(
            480.,
            vec![
                walk(480., 482.),
                ride("bus", "83", "A", "B", 482., 483.),
                walk(483., 487.),
            ],
        );
        assert!(useful_against_walk(&useful, 34.));
        let blocked_walk = f64::INFINITY;
        assert!(useful_against_walk(&detour, blocked_walk));
    }

    #[test]
    fn merged_services_compare_displayed_leave_times_and_rounded_clocks() {
        let primary = plan(480., vec![ride("p", "Rail", "A", "B", 480., 530.)]);
        let more_walk = plan(
            480.,
            vec![
                walk(480., 482.),
                ride("a", "51", "A", "B", 490., 534.9),
                walk(534.9, 549.9),
            ],
        );
        let less_walk = plan(
            488.,
            vec![
                walk(488., 490.),
                ride("a", "51", "A", "C", 490., 542.1),
                walk(542.1, 550.1),
            ],
        );
        assert_eq!(choice_depart(&more_walk), choice_depart(&less_walk));
        assert_eq!(
            merge_services(&[primary, more_walk, less_walk], 10),
            vec![0, 2]
        );
    }

    #[test]
    fn merged_services_drop_useless_extra_rides_but_keep_later_departures() {
        let best = plan(
            480.,
            vec![ride("bus", "14", "A", "B", 481., 500.), walk(500., 510.)],
        );
        let extra = plan(
            480.,
            vec![
                ride("bus", "14", "A", "B", 481., 500.),
                ride("extra", "22", "B", "C", 502., 505.),
                walk(505., 515.),
            ],
        );
        let later = plan(
            490.,
            vec![ride("later", "14", "A", "B", 491., 505.), walk(505., 515.)],
        );
        assert_eq!(merge_services(&[best, extra, later], 10), vec![0, 2]);
    }

    #[test]
    fn earliest_transit_prefers_the_first_boarding() {
        let a = plan(
            480.,
            vec![walk(480., 490.), ride("a", "1", "A", "B", 495., 510.)],
        );
        let b = plan(
            480.,
            vec![walk(480., 482.), ride("b", "2", "C", "D", 485., 520.)],
        );
        let evidence = earliest_transit([&a, &b]).unwrap();
        assert_eq!(evidence["firstBoardingMinutes"], 485.);
        assert_eq!(evidence["routeShortName"], "2");
    }
}

/// Ordered waypoints with supported choices: every segment offers the
/// choices a fixed-clock Route would, the user's point order is kept, and a
/// bounded frontier of complete prefixes carries alternatives forward.
mod ordered {
    use super::*;
    use std::sync::Arc;

    const PREFIX_LIMIT: usize = 8;
    const FINAL_LIMIT: usize = 5;

    pub(super) struct Prefix {
        pub components: Vec<Arc<Value>>,
        pub plan: Value,
        key: String,
    }

    fn no_op_walk(leg: &Value) -> bool {
        leg["kind"] == "walk"
            && leg["durationMinutes"].as_f64().unwrap_or(0.).max(0.) <= 0.01
            && leg["distanceMeters"].as_f64().unwrap_or(0.).max(0.) <= 0.001
    }

    /// One vehicle continuing through a waypoint is one ride.
    fn through_ride(left: &Value, right: &Value) -> Option<Value> {
        if left["kind"] != "ride"
            || right["kind"] != "ride"
            || !left["tripId"].is_string()
            || left["tripId"] != right["tripId"]
            || left["toStopId"] != right["fromStopId"]
            || (left["arrivalMinutes"].as_f64()? - right["departureMinutes"].as_f64()?).abs() > 0.01
        {
            return None;
        }
        let mut merged = left.clone();
        let object = merged.as_object_mut()?;
        // Extending the endpoints invalidates a boarding quote for the shorter leg.
        object.remove("fare");
        for key in [
            "toStopId",
            "to",
            "toStop",
            "arrival",
            "arrivalMinutes",
            "alightSequence",
        ] {
            object.insert(key.into(), right[key].clone());
        }
        let duration = right["arrivalMinutes"].as_f64()? - left["departureMinutes"].as_f64()?;
        object.insert("durationMinutes".into(), json!(duration.max(0.)));
        for key in ["distanceMeters", "stopCount"] {
            let total = left[key].as_f64().unwrap_or(0.).max(0.)
                + right[key].as_f64().unwrap_or(0.).max(0.);
            object.insert(key.into(), json!(total));
        }
        if let (Some(a), Some(b)) = (left["stopIds"].as_array(), right["stopIds"].as_array()) {
            object.insert(
                "stopIds".into(),
                json!(a.iter().chain(b.iter().skip(1)).collect::<Vec<_>>()),
            );
        }
        if let (Some(a), Some(b)) = (
            left["coordinates"].as_array(),
            right["coordinates"].as_array(),
        ) {
            let mut coordinates = a.clone();
            for point in b {
                if coordinates.last() != Some(point) {
                    coordinates.push(point.clone());
                }
            }
            object.insert("coordinates".into(), json!(coordinates));
        }
        Some(merged)
    }

    /// The complete journey through `components`, in point order.
    pub(super) fn compose(components: &[Arc<Value>]) -> Value {
        let mut legs: Vec<Value> = vec![];
        for (segment, plan) in components.iter().enumerate() {
            for leg in plan["legs"].as_array().into_iter().flatten() {
                if no_op_walk(leg) {
                    continue;
                }
                if let Some(merged) = legs.last().and_then(|last| through_ride(last, leg)) {
                    *legs.last_mut().unwrap() = merged;
                } else {
                    let mut leg = leg.clone();
                    leg["orderedSegmentIndex"] = json!(segment);
                    legs.push(leg);
                }
            }
        }
        let mode = if legs.iter().any(|leg| leg["kind"] == "ride") {
            "transit"
        } else if legs.iter().any(|leg| leg["kind"] == "drive") {
            "drive"
        } else {
            "walk"
        };
        // Exact clocks: the next segment starts at this arrival.
        let departure = components[0]["departureMinutes"]
            .as_f64()
            .unwrap_or(f64::NAN);
        let arrival = components.last().unwrap()["arrivalMinutes"]
            .as_f64()
            .unwrap_or(f64::NAN);
        let walking: f64 = legs
            .iter()
            .filter(|leg| leg["kind"] == "walk")
            .map(|leg| leg["durationMinutes"].as_f64().unwrap_or(0.).max(0.))
            .sum();
        json!({"status":"ready","mode":mode,"departureMinutes":departure,"arrivalMinutes":arrival,
            "durationMinutes":(arrival - departure).max(0.),"walkMinutes":(walking * 1000.).round() / 1000.,
            "legs":legs,"orderedSegments":components.len()})
    }

    impl Prefix {
        pub fn new(components: Vec<Arc<Value>>) -> Self {
            // The empty prefix only carries the requested clock.
            let plan = if components.is_empty() {
                Value::Null
            } else {
                compose(&components)
            };
            let key = components
                .iter()
                .map(|c| format!("{}-{}@{}", depart(c), arrive(c), witness(c)))
                .collect::<Vec<_>>()
                .join("|");
            Self {
                components,
                plan,
                key,
            }
        }
        fn metrics(&self, arrive_by: bool) -> [f64; 3] {
            [
                if arrive_by {
                    -depart(&self.plan)
                } else {
                    arrive(&self.plan)
                },
                boardings(&self.plan) as f64,
                walking(&self.plan),
            ]
        }
        fn boundary(&self, arrive_by: bool) -> String {
            let legs = legs(&self.plan);
            let leg = if arrive_by { legs.first() } else { legs.last() };
            leg.filter(|leg| leg["kind"] == "ride")
                .map_or(String::new(), |leg| {
                    format!(
                        "{}|{}",
                        text(&leg["tripId"]),
                        text(&leg[if arrive_by { "fromStopId" } else { "toStopId" }])
                    )
                })
        }
        fn family(&self) -> String {
            serde_json::to_string(
                &legs(&self.plan)
                    .iter()
                    .map(|leg| {
                        json!([
                            leg["orderedSegmentIndex"],
                            leg["kind"],
                            leg["routeId"],
                            leg["fromStopId"],
                            leg["toStopId"]
                        ])
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        }
    }

    fn compare(a: &Prefix, b: &Prefix, arrive_by: bool) -> Ordering {
        let (x, y) = (a.metrics(arrive_by), b.metrics(arrive_by));
        x[0].total_cmp(&y[0])
            .then(x[1].total_cmp(&y[1]))
            .then(x[2].total_cmp(&y[2]))
            .then(
                minutes(&a.plan, "durationMinutes").total_cmp(&minutes(&b.plan, "durationMinutes")),
            )
            .then_with(|| a.key.cmp(&b.key))
    }

    /// The bounded frontier of prefixes; at the last point, of whole journeys.
    pub(super) fn frontier(
        mut candidates: Vec<Prefix>,
        arrive_by: bool,
        last: bool,
    ) -> Vec<Prefix> {
        candidates.sort_by(|a, b| compare(a, b, arrive_by));
        let mut keys = HashSet::new();
        candidates.retain(|c| keys.insert(c.key.clone()));
        let keep: Vec<bool> = (0..candidates.len())
            .map(|i| {
                !(0..candidates.len()).any(|j| {
                    if i == j
                        || (!last
                            && candidates[i].boundary(arrive_by)
                                != candidates[j].boundary(arrive_by))
                    {
                        return false;
                    }
                    let (a, b) = (
                        candidates[j].metrics(arrive_by),
                        candidates[i].metrics(arrive_by),
                    );
                    a.iter().zip(&b).all(|(x, y)| x <= y)
                        && (a.iter().zip(&b).any(|(x, y)| x < y) || j < i)
                })
            })
            .collect();
        let frontier: Vec<Prefix> = candidates
            .into_iter()
            .zip(keep)
            .filter_map(|(c, keep)| keep.then_some(c))
            .collect();
        let limit = if last { FINAL_LIMIT } else { PREFIX_LIMIT };
        let mut selected: Vec<usize> = vec![];
        let add = |selected: &mut Vec<usize>, index: Option<usize>| {
            let Some(index) = index else { return };
            if selected.contains(&index) || selected.len() >= limit {
                return;
            }
            if last
                && selected
                    .iter()
                    .any(|&s| frontier[s].family() == frontier[index].family())
            {
                return;
            }
            selected.push(index);
        };
        // The earliest-arrival (latest-departure) witness, then fewest
        // boardings and least walking, then the rest of the frontier.
        add(&mut selected, (!frontier.is_empty()).then_some(0));
        for metric in [1, 2] {
            let best = (0..frontier.len()).min_by(|&a, &b| {
                frontier[a].metrics(arrive_by)[metric]
                    .total_cmp(&frontier[b].metrics(arrive_by)[metric])
                    .then_with(|| compare(&frontier[a], &frontier[b], arrive_by))
            });
            add(&mut selected, best);
        }
        for index in 0..frontier.len() {
            add(&mut selected, Some(index));
        }
        let mut slots: Vec<Option<Prefix>> = frontier.into_iter().map(Some).collect();
        let mut chosen: Vec<Prefix> = selected.iter().filter_map(|&i| slots[i].take()).collect();
        chosen.sort_by(|a, b| compare(a, b, arrive_by));
        chosen
    }
}

impl City {
    /// One waypoint segment at an exact clock: its plan and the choices a
    /// fixed-clock Studio Route offers for it.
    fn via_segment(
        &mut self,
        q: &Value,
        origin: &Value,
        destination: &Value,
        clock: f64,
        arrive_by: bool,
    ) -> Result<Value> {
        let mut request = without_options(q);
        let object = request.as_object_mut().unwrap();
        for key in ["via", "waypoints", "time", "timeMinutes", "windowMinutes"] {
            object.remove(key);
        }
        // Every segment leaves (or arrives) at the exact clock, so no leg
        // starts before the previous one ends.
        object.insert("timeMinutes".into(), json!(clock));
        object.insert("origin".into(), origin.clone());
        object.insert("destination".into(), destination.clone());
        let transit = q["mode"].as_str().unwrap_or("transit") == "transit";
        if transit && !arrive_by {
            return self.supported_window(&request, 0.);
        }
        let mut plan = self.route_options(&request, false)?;
        let mut choices = vec![plan.clone()];
        // A complete walk remains a choice beside an arrive-by transit segment.
        if transit
            && plan["status"] == "ready"
            && rides(&plan).next().is_some()
            && !flag(q, "requireTransitRide", false)?
        {
            let opt = Options::parse(&request)?;
            let (a, b) = (self.point(origin)?, self.point(destination)?);
            let walk = self.street_route(&request, &a, &b, &opt, "walk")?;
            if walk["status"] == "ready" {
                choices.push(walk);
            }
        }
        plan["choices"] = Value::Array(choices);
        Ok(plan)
    }

    fn supported_via(&mut self, q: &Value, via: &[Value]) -> Result<Value> {
        let opt = Options::parse(q)?;
        let arrive_by = opt.arrive;
        let mut points = vec![q["origin"].clone()];
        points.extend(via.iter().cloned());
        points.push(q["destination"].clone());
        if points.len() > 8 {
            return fail("Ordered routing requires 2-8 points");
        }
        let resolved = points
            .iter()
            .map(|p| self.point(p))
            .collect::<Result<Vec<_>>>()?;
        if let Some(i) =
            (1..resolved.len()).find(|&i| resolved[i].coordinate == resolved[i - 1].coordinate)
        {
            return fail(format!("Routing points {i} and {} are duplicates", i + 1));
        }
        if q["mode"].as_str().unwrap_or("transit") == "transit" {
            if q.get("maxTransfers").is_some() {
                return fail(
                    "maxTransfers with ordered transit waypoints is not supported; omit the waypoints or the cap",
                );
            }
            if number(q, "minimumTransferBufferMinutes", 0., 0., 60.)? > 0. {
                return fail(
                    "minimumTransferBufferMinutes with ordered transit waypoints is not supported; omit the waypoints or set the buffer to zero",
                );
            }
        }
        let indices: Vec<usize> = if arrive_by {
            (0..points.len() - 1).rev().collect()
        } else {
            (0..points.len() - 1).collect()
        };
        let mut states = vec![ordered::Prefix::new(vec![])];
        let (mut searches, mut peak) = (0, 1);
        for (step, &index) in indices.iter().enumerate() {
            let mut responses: HashMap<u64, Arc<Value>> = HashMap::new();
            let mut candidates = vec![];
            let mut failure: Option<Value> = None;
            for state in &states {
                // A later segment starts at the prefix's displayed
                // (thousandth-minute) clock.
                let clock = if state.components.is_empty() {
                    opt.time / 60.
                } else if arrive_by {
                    depart(&state.plan)
                } else {
                    arrive(&state.plan)
                };
                let key = clock.to_bits();
                if let std::collections::hash_map::Entry::Vacant(entry) = responses.entry(key) {
                    let response =
                        self.via_segment(q, &points[index], &points[index + 1], clock, arrive_by)?;
                    entry.insert(Arc::new(response));
                    searches += 1;
                }
                let response = responses[&key].clone();
                failure.get_or_insert_with(|| response.as_ref().clone());
                for plan in response["choices"].as_array().into_iter().flatten() {
                    if plan["status"] != "ready" {
                        continue;
                    }
                    let mut components = state.components.clone();
                    let plan = Arc::new(plan.clone());
                    if arrive_by {
                        components.insert(0, plan);
                    } else {
                        components.push(plan);
                    }
                    candidates.push(ordered::Prefix::new(components));
                }
            }
            if candidates.is_empty() {
                let mut leg = failure.unwrap_or_else(|| json!({"status":"blocked"}));
                if let Some(object) = leg.as_object_mut() {
                    object.remove("choices");
                }
                return Ok(
                    json!({"status":"blocked","reason":"via_leg_blocked","mode":q["mode"].as_str().unwrap_or("transit"),
                    "legIndex":index,"leg":leg,"via":via,"choices":[]}),
                );
            }
            states = ordered::frontier(candidates, arrive_by, step + 1 == indices.len());
            peak = peak.max(states.len());
        }
        let choices: Vec<Value> = states
            .iter()
            .enumerate()
            .map(|(rank, state)| {
                let mut plan = state.plan.clone();
                plan["recommended"] = json!(rank == 0);
                plan["choiceLabel"] = json!(if plan["mode"] == "walk" {
                    "Walk only"
                } else if rank > 0 {
                    "Alternative journey"
                } else if arrive_by {
                    "Latest departure"
                } else {
                    "Earliest arrival"
                });
                plan["via"] = json!(via);
                plan
            })
            .collect();
        let mut result = choices[0].clone();
        result["choices"] = Value::Array(choices);
        result["selectedChoice"] = json!(0);
        result["serviceDate"] = q["serviceDate"].clone();
        result["diagnostics"]["orderedSearch"] = json!({"segmentQueries":searches,"peakCandidates":peak,
            "candidateLimit":8,"alternatives":"bounded_waypoint_frontier"});
        Ok(result)
    }
}
