//! GTFS-Realtime overlays (RFC 0002) for the standalone runtime. A snapshot never edits the schedule it describes: clock-only corrections
//! can repair a resident view. Structural changes compile from the retained
//! schedule arrays. Predictions replace the calls of
//! their trips and cancellations remove trips; [`alerts`] closes service.
//! Views keep the original trip indices and so share the schedule's names;
//! trips a feed adds follow them, with names of their own.
pub(crate) mod alerts;

use chrono::NaiveDate;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use vigo_route::timetable::{
    RealtimeCallInput, RealtimeTimetableResult, RealtimeTimetableView, RealtimeTripInput,
    compile_realtime_timetable_view,
};

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into()).into())
}

/// GTFS service time starts twelve elapsed hours before local noon, even on DST days.
pub(crate) use crate::bike_time::service_epoch;

/// The service date a query reads a snapshot against and, when one is known,
/// the City clock's zone. Absolute event times need the zone.
#[derive(Clone, Copy)]
pub(crate) struct Clock {
    pub date: NaiveDate,
    pub zone: Option<chrono_tz::Tz>,
}

/// Feed trip identifiers resolved against one schedule source. Both orders
/// index the shared trip table, so building it copies no identifiers.
pub(crate) struct TripIndex {
    exact: Vec<u32>,
    local: Vec<u32>,
    // Distinct dated service instances; most views hold only a few.
    instance_dates: HashMap<String, NaiveDate>,
}
fn local_id(id: &str) -> &str {
    id.rsplit('\u{1f}').next().unwrap()
}
/// Feed records name local identifiers; a scoped identifier must match exactly.
fn same_id(supplied: &str, actual: &str) -> bool {
    // Few identifiers end alike, so settle most by that alone.
    actual.strip_suffix(supplied).is_some_and(|scope| {
        scope.is_empty() || (scope.ends_with('\u{1f}') && !supplied.contains('\u{1f}'))
    })
}
impl TripIndex {
    fn new(trip_ids: &[String], trip_service_dates: &[String]) -> Self {
        let mut exact: Vec<u32> = (0..trip_ids.len() as u32).collect();
        // Stable ordering preserves the original trip index on tied days and
        // lets a schedule already ordered by ID take the linear path.
        exact.sort_by(|&a, &b| trip_ids[a as usize].cmp(&trip_ids[b as usize]));
        // An unscoped City has the same numeric order for both lookups.
        // Scoped IDs use a stable sort to keep their exact tie order.
        let mut local = Vec::new();
        if trip_ids.iter().any(|id| id.contains('\u{1f}')) {
            local.clone_from(&exact);
            local.sort_by(|&a, &b| {
                local_id(&trip_ids[a as usize]).cmp(local_id(&trip_ids[b as usize]))
            });
        }
        // Service days normally occupy contiguous runs. Parse each day here
        // so a full feed needn't parse it for each candidate trip.
        let mut instance_dates = HashMap::new();
        for run in trip_service_dates.chunk_by(|a, b| a == b) {
            let day = &run[0];
            if !day.is_empty()
                && !instance_dates.contains_key(day)
                && let Ok(date) = NaiveDate::parse_from_str(day, "%Y-%m-%d")
            {
                instance_dates.insert(day.clone(), date);
            }
        }
        Self {
            exact,
            local,
            instance_dates,
        }
    }
    pub(crate) fn matches<'a>(
        &'a self,
        trip_ids: &'a [String],
        id: &'a str,
    ) -> impl Iterator<Item = usize> + 'a {
        let (order, key): (&[u32], fn(&str) -> &str) =
            if self.local.is_empty() || id.contains('\u{1f}') {
                (&self.exact, |s| s)
            } else {
                (&self.local, local_id)
            };
        let start = order.partition_point(|&i| key(&trip_ids[i as usize]) < id);
        order[start..]
            .iter()
            .take_while(move |&&i| key(&trip_ids[i as usize]) == id)
            .map(|&i| i as usize)
    }
}

/// String tables of one service-day view. Realtime views keep the original
/// trip indices, so every view derived from one source shares these tables.
#[derive(Clone)]
#[cfg_attr(feature = "standalone", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct TimetableNames {
    pub stop_ids: Arc<[String]>,
    pub trip_ids: Arc<[String]>,
    pub route_ids: Arc<[String]>,
    pub direction_ids: Arc<[String]>,
    pub trip_service_dates: Arc<[String]>,
    #[cfg_attr(feature = "standalone", serde(skip))]
    trip_index: Arc<OnceLock<TripIndex>>,
    #[cfg_attr(feature = "standalone", serde(skip))]
    route_trips: Arc<OnceLock<HashMap<String, Vec<u32>>>>,
}
impl TimetableNames {
    pub fn new(
        stop_ids: Arc<[String]>,
        trip_ids: Arc<[String]>,
        route_ids: Arc<[String]>,
        direction_ids: Arc<[String]>,
        trip_service_dates: Arc<[String]>,
    ) -> Self {
        Self {
            stop_ids,
            trip_ids,
            route_ids,
            direction_ids,
            trip_service_dates,
            trip_index: Arc::default(),
            route_trips: Arc::default(),
        }
    }
    pub fn trip_index(&self) -> &TripIndex {
        self.trip_index
            .get_or_init(|| TripIndex::new(&self.trip_ids, &self.trip_service_dates))
    }
    #[cfg(feature = "standalone")]
    pub(crate) fn trip_index_bytes(&self) -> usize {
        self.trip_index.get().map_or(0, |index| {
            (index.exact.capacity() + index.local.capacity()) * size_of::<u32>()
                + index.instance_dates.capacity() * size_of::<(String, NaiveDate)>()
                + index
                    .instance_dates
                    .keys()
                    .map(String::capacity)
                    .sum::<usize>()
        })
    }
    /// Trips by local route identifier, for alerts that select a route.
    pub fn route_trips(&self) -> &HashMap<String, Vec<u32>> {
        self.route_trips.get_or_init(|| {
            let mut routes: HashMap<String, Vec<u32>> = HashMap::new();
            for (trip, route) in self.route_ids.iter().enumerate() {
                let id = local_id(route);
                if let Some(trips) = routes.get_mut(id) {
                    trips.push(trip as u32);
                } else {
                    routes.insert(id.to_owned(), vec![trip as u32]);
                }
            }
            routes
        })
    }
}

/// Borrowed scheduled segments of one service-day view, trip by trip.
pub(crate) struct Schedule<'a> {
    pub stop_count: u32,
    pub departure_seconds: &'a [u32],
    pub arrival_seconds: &'a [u32],
    pub from_stop: &'a [u32],
    pub to_stop: &'a [u32],
    pub sequence: &'a [u32],
    pub segment_run: &'a [u32],
    pub continuity_break: &'a [u8],
    pub can_board: &'a [u8],
    pub can_alight: &'a [u8],
    pub trip_start: &'a [u32],
    pub names: &'a TimetableNames,
}

/// The realtime input of one query.
pub(crate) struct Input<'a> {
    pub snapshot: &'a Value,
    /// The service date of updates without a startDate. An early arrive-by
    /// search runs on the preceding date, yet its updates still describe the
    /// requested one.
    pub start_date: Option<&'a str>,
    /// Each stop's parent station index, or `u32::MAX`; empty when unknown.
    /// A reported platform of the scheduled call's station names that call.
    pub stations: &'a [u32],
    /// The City's route identifiers. An added trip names exactly one.
    pub routes: &'a [&'a str],
}

/// What became of one trip update.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Outcome {
    /// The feed or record clock is missing, invalid or stale.
    Stale,
    /// The update's start date is not a service day of the view.
    DateMismatch,
    /// No single trip of the view has the update's identity.
    Unmatched,
    /// Another fresh update names the same trip.
    Duplicate,
    Invalid,
    /// A valid record of a relationship routing does not model, such as
    /// DUPLICATED.
    Unsupported,
    Canceled {
        trip: u32,
    },
    /// Predictions replace the trip's calls; `omitted` unreported calls
    /// before an earlier-running first prediction have unknown times.
    Applied {
        trip: u32,
        omitted: u32,
    },
    /// A trip absent from the schedule, routed on its reported calls. `trip`
    /// numbers it after the schedule's trips.
    Added {
        trip: u32,
    },
    /// A record marked `nonRevenue`: a vehicle that carries no passengers.
    NonRevenue,
}

/// One snapshot compiled against one schedule. Callers that prepare their own
/// stop indexes receive a view without a departure index.
#[cfg(any(feature = "node", test))]
pub(crate) struct Overlay {
    pub view: RealtimeTimetableResult,
    /// One outcome per trip update, in feed order.
    pub outcomes: Vec<Outcome>,
}

/// A summary of trip update outcomes.
#[derive(Clone, Copy, Default)]
pub(crate) struct Counts {
    pub feed_updates: u64,
    pub applied: u64,
    pub canceled: u64,
    pub stale: u64,
    pub date_mismatches: u64,
    pub unmatched: u64,
    pub duplicate: u64,
    pub invalid: u64,
    pub unsupported: u64,
    pub added: u64,
    pub non_revenue: u64,
    pub past_prefix_trips: u64,
    pub omitted_past_prefix_stops: u64,
}
impl Counts {
    /// A Result's `meta.realtime` for these outcomes of `snapshot`.
    pub(crate) fn diagnostics(&self, snapshot: &Value) -> Value {
        let applied = self.applied + self.canceled + self.added;
        // Non-revenue records are left out by design, not rejected.
        let rejected = self.feed_updates - applied - self.non_revenue;
        let status = if applied > 0 {
            if rejected > 0 { "partial" } else { "applied" }
        } else if self.stale > 0 {
            "stale_fallback"
        } else {
            "no_matches"
        };
        // Relationships that routing does not model are reported as invalid.
        json!({"mode":"full-snapshot","feedTripUpdates":self.feed_updates,"appliedTrips":self.applied,
            "addedTrips":self.added,"nonRevenueTrips":self.non_revenue,"canceledTrips":self.canceled,
            "staleTrips":self.stale,"unmatchedTrips":self.unmatched,
            "invalidTrips":self.invalid + self.unsupported,"duplicateTrips":self.duplicate,
            "dateMismatches":self.date_mismatches,"pastPrefixTrips":self.past_prefix_trips,
            "omittedPastPrefixStops":self.omitted_past_prefix_stops,"status":status,
            "coverage":{"appliedUpdates":applied,"rejectedUpdates":rejected,
                "complete":rejected == 0 && snapshot["failedFeeds"].as_u64().unwrap_or(0) == 0}})
    }
    pub(crate) fn of(outcomes: &[Outcome]) -> Self {
        let mut counts = Counts {
            feed_updates: outcomes.len() as u64,
            ..Counts::default()
        };
        for outcome in outcomes {
            match *outcome {
                Outcome::Stale => counts.stale += 1,
                Outcome::DateMismatch => counts.date_mismatches += 1,
                Outcome::Unmatched => counts.unmatched += 1,
                Outcome::Duplicate => counts.duplicate += 1,
                Outcome::Invalid => counts.invalid += 1,
                Outcome::Unsupported => counts.unsupported += 1,
                Outcome::Canceled { .. } => counts.canceled += 1,
                Outcome::Added { .. } => counts.added += 1,
                Outcome::NonRevenue => counts.non_revenue += 1,
                Outcome::Applied { omitted, .. } => {
                    counts.applied += 1;
                    if omitted > 0 {
                        counts.past_prefix_trips += 1;
                        counts.omitted_past_prefix_stops += u64::from(omitted);
                    }
                }
            }
        }
        counts
    }
}

/// Why one trip update was not applied.
#[derive(Debug, PartialEq)]
enum Rejection {
    Invalid,
    Unsupported,
}
use Rejection::{Invalid, Unsupported};
impl From<Rejection> for Outcome {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Invalid => Outcome::Invalid,
            Unsupported => Outcome::Unsupported,
        }
    }
}

/// Packed native event times are 20-bit service seconds.
const MAXIMUM_TIME: f64 = 1_048_575.;

/// Compiles the realtime view of `schedule`. The schedule stays unchanged, so
/// every later snapshot reuses the same resident source.
#[cfg(any(feature = "node", test))]
pub(crate) fn apply(schedule: &Schedule, input: &Input, clock: Clock, now: f64) -> Result<Overlay> {
    apply_with_headways(schedule, input, clock, now, &[])
}

/// Vehicle-instance updates cannot retime a whole frequency template.
#[cfg(any(feature = "node", test))]
pub(crate) fn apply_with_headways(
    schedule: &Schedule,
    input: &Input,
    clock: Clock,
    now: f64,
    headways: &[String],
) -> Result<Overlay> {
    let changes = resolve_updates(schedule, input, clock, now, headways)?;
    let view = changes.compile(schedule)?;
    Ok(Overlay {
        view,
        outcomes: changes.outcomes,
    })
}

const MAX_STOP_UPDATES: usize = 500_000;

pub(crate) struct ResolvedUpdates {
    pub(crate) outcomes: Vec<Outcome>,
    pub(crate) canceled: Vec<u8>,
    pub(crate) replacements: Vec<RealtimeTripInput>,
    /// Added trips in view order, and their trip, route, direction and
    /// service date names.
    pub(crate) added: Vec<RealtimeTripInput>,
    added_names: Vec<[String; 4]>,
}

fn relationship(update: &Value) -> Option<&Value> {
    update.get("scheduleRelationship").or_else(|| {
        update
            .get("trip")
            .and_then(|v| v.get("scheduleRelationship"))
    })
}
/// ADDED, or NEW, which supersedes it: an extra trip absent from the schedule.
fn is_added(update: &Value) -> bool {
    relationship(update).is_some_and(|v| v == "ADDED" || v == "NEW" || v == 1 || v == 8)
}
pub(crate) fn trip_id(update: &Value) -> Option<&str> {
    update["tripId"]
        .as_str()
        .or_else(|| update["trip"]["tripId"].as_str())
}
fn scope_of(id: &str) -> Option<&str> {
    id.rsplit_once('\u{1f}').map(|(scope, _)| scope)
}
/// The only item, or None for none or several.
fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

/// Where a fresh update on the view's service days points.
enum Target {
    Trip(usize),
    /// An added trip, by its supplied identity.
    Added(String),
}

// GTFS direction IDs may be JSON strings or numbers.
fn direction_text(id: &Value) -> std::borrow::Cow<'_, str> {
    match id.as_str() {
        Some(text) => text.into(),
        None => id.to_string().into(),
    }
}

pub(crate) fn resolve_updates(
    schedule: &Schedule,
    input: &Input,
    clock: Clock,
    now: f64,
    headways: &[String],
) -> Result<ResolvedUpdates> {
    let snapshot = input.snapshot;
    let start_date = input.start_date;
    let names = schedule.names;
    let updates = validate_snapshot(snapshot)?;
    let date = clock.date;
    // Resolved once: every absolute event time is read on this origin.
    let origin = clock.zone.and_then(|zone| service_epoch(zone, date).ok());
    let service_seconds = |epoch: i64| origin.and_then(|s| epoch.checked_sub(s)).map(|t| t as f64);
    let trips = names.trip_index();
    let stations = Stations::new(input.stations, &names.stop_ids);
    let resolve = |update: &Value| -> Option<usize> {
        let id = trip_id(update)?;
        only(trips.matches(&names.trip_ids, id).filter(|&i| {
            let instance_date = names
                .trip_service_dates
                .get(i)
                .and_then(|day| trips.instance_dates.get(day))
                .copied()
                .unwrap_or(date);
            (if supplied_start(update).is_some() || start_date.is_some() {
                date_matches(update, &instance_date, start_date)
            } else {
                instance_date == date
            }) && update["sourceScope"]
                .as_str()
                .is_none_or(|scope| names.trip_ids[i].split('\u{1f}').next() == Some(scope))
        }))
    };
    // Resolve each fresh ID and service day once. Count all identities
    // before applying anything, so duplicate rejection is order independent.
    let mut identities = vigo_format::IdMap::default();
    let mut added_identities = HashMap::new();
    let resolved: Vec<_> = updates
        .iter()
        .map(|update| {
            if !record_fresh(snapshot, update, now) {
                return Err(Outcome::Stale);
            }
            if update["nonRevenue"] == true {
                return Err(Outcome::NonRevenue);
            }
            if !date_matches(update, &date, start_date)
                && !trips
                    .instance_dates
                    .values()
                    .any(|day| date_matches(update, day, start_date))
            {
                return Err(Outcome::DateMismatch);
            }
            // An added trip needs an identity of its own. One the schedule
            // uses would run a scheduled trip again, which is unsupported.
            if let Some(id) = trip_id(update).filter(|id| {
                is_added(update)
                    && !id.is_empty()
                    && trips.matches(&names.trip_ids, id).next().is_none()
            }) {
                let key = format!(
                    "{}\u{1f}{}\u{1f}{}",
                    update["sourceScope"]
                        .as_str()
                        .or(scope_of(id))
                        .unwrap_or(""),
                    local_id(id),
                    supplied_start(update)
                        .and_then(Value::as_str)
                        .map_or_else(|| date.format("%Y%m%d").to_string(), |s| s.replace('-', ""))
                );
                *added_identities.entry(key.clone()).or_insert(0) += 1;
                return Ok(Target::Added(key));
            }
            let trip = resolve(update).ok_or(Outcome::Unmatched)?;
            *identities.entry(trip).or_insert(0) += 1;
            Ok(Target::Trip(trip))
        })
        .collect();
    // Identities are global. Once counted, the updates of one part of a feed
    // resolve without the others.
    let headways: vigo_format::IdSet<&str> = headways.iter().map(String::as_str).collect();
    let batch = |range: &std::ops::Range<usize>| {
        let mut replacements = Vec::new();
        let mut added = Vec::new();
        let mut added_names = Vec::new();
        let mut total = 0;
        let outcome = |index: usize| -> Outcome {
            let update = &updates[index];
            let resolved = &resolved[index];
            let trip = match resolved {
                Ok(Target::Trip(trip)) => *trip,
                Ok(Target::Added(key)) => {
                    if added_identities[key] > 1 {
                        return Outcome::Duplicate;
                    }
                    let route = update["routeId"]
                        .as_str()
                        .or_else(|| update["trip"]["routeId"].as_str());
                    let added_trip = route
                        .and_then(|route| {
                            only(input.routes.iter().copied().filter(|r| {
                                same_id(route, r)
                                    && update["sourceScope"]
                                        .as_str()
                                        .is_none_or(|scope| scope_of(r) == Some(scope))
                            }))
                        })
                        .ok_or(Invalid)
                        .and_then(|route| {
                            let scope = scope_of(route);
                            let id = trip_id(update).unwrap_or_default();
                            if id.contains('\u{1f}') && scope_of(id) != scope {
                                return Err(Invalid);
                            }
                            let calls = added_calls(
                                &stations,
                                update,
                                &service_seconds,
                                &mut total,
                                scope,
                            )?;
                            let direction = match update.get("directionId") {
                                None | Some(Value::Null) => String::new(),
                                Some(id) => direction_text(id).into_owned(),
                            };
                            let day = supplied_start(update)
                                .and_then(Value::as_str)
                                .and_then(|s| {
                                    NaiveDate::parse_from_str(&s.replace('-', ""), "%Y%m%d").ok()
                                })
                                .unwrap_or(date);
                            let local = local_id(id);
                            let name = scope
                                .map_or_else(|| local.to_owned(), |s| format!("{s}\u{1f}{local}"));
                            Ok((calls, [name, route.to_owned(), direction, day.to_string()]))
                        });
                    return match added_trip {
                        Ok((stops, trip_names)) => {
                            let trip = (names.trip_ids.len() + added.len()) as u32;
                            added.push(RealtimeTripInput { trip, stops });
                            added_names.push(trip_names);
                            Outcome::Added { trip }
                        }
                        Err(rejection) => rejection.into(),
                    };
                }
                Err(reason) => return *reason,
            };
            let trip_id = &names.trip_ids[trip];
            if headways.contains(trip_id.as_str()) {
                return Outcome::Unsupported;
            }
            if identities[&trip] > 1 {
                return Outcome::Duplicate;
            }
            let matches_id = |supplied: &Value, actual: &str| {
                supplied.is_null() || supplied.as_str().is_some_and(|id| same_id(id, actual))
            };
            // A timetable without direction_id cannot contradict a supplied one.
            let direction = names.direction_ids.get(trip).map_or("", String::as_str);
            if !matches_id(&update["routeId"], &names.route_ids[trip])
                || (!direction.is_empty()
                    && update
                        .get("directionId")
                        .is_some_and(|id| direction_text(id) != direction))
            {
                return Outcome::Invalid;
            }
            let relationship = relationship(update);
            if relationship.is_some_and(|v| v == "CANCELED" || v == "DELETED" || v == 3 || v == 7) {
                return Outcome::Canceled { trip: trip as u32 };
            }
            let predicted = resolve_calls(
                schedule,
                trip,
                &stations,
                update,
                &service_seconds,
                &mut total,
            );
            match predicted {
                Ok((stops, omitted)) => {
                    replacements.push(RealtimeTripInput {
                        trip: trip as u32,
                        stops,
                    });
                    Outcome::Applied {
                        trip: trip as u32,
                        omitted: omitted as u32,
                    }
                }
                Err(rejection) => rejection.into(),
            }
        };
        let outcomes = range.clone().map(outcome).collect();
        ResolvedUpdates {
            canceled: Vec::new(),
            replacements,
            outcomes,
            added,
            added_names,
        }
    };
    // Past its budget a feed rejects further calls in order, as one part.
    let calls: usize = updates
        .iter()
        .map(|u| u["stopTimeUpdates"].as_array().map_or(0, Vec::len))
        .sum();
    let parts = if calls <= MAX_STOP_UPDATES {
        crate::ENDPOINT_ACCESS_THREAD_COUNT
    } else {
        1
    };
    let ranges: Vec<_> = (0..parts)
        .map(|i| updates.len() * i / parts..updates.len() * (i + 1) / parts)
        .collect();
    let mut batches = crate::map_on_endpoint_pool(&ranges, batch).into_iter();
    let mut result = batches.next().unwrap();
    for mut part in batches {
        // Added trips are numbered in the order of the feed.
        let before = result.added.len() as u32;
        for outcome in &mut part.outcomes {
            if let Outcome::Added { trip } = outcome {
                *trip += before;
            }
        }
        result
            .added
            .extend(part.added.into_iter().map(|added| RealtimeTripInput {
                trip: added.trip + before,
                ..added
            }));
        result.added_names.extend(part.added_names);
        result.replacements.extend(part.replacements);
        result.outcomes.extend(part.outcomes);
    }
    result.canceled.resize(names.trip_ids.len(), 0);
    for outcome in &result.outcomes {
        if let Outcome::Canceled { trip } = *outcome {
            result.canceled[trip as usize] = 1;
        }
    }
    Ok(result)
}

fn resolve_calls(
    schedule: &Schedule,
    trip: usize,
    stations: &Stations,
    update: &Value,
    service_seconds: &dyn Fn(i64) -> Option<f64>,
    total: &mut usize,
) -> std::result::Result<(Vec<RealtimeCallInput>, usize), Rejection> {
    let names = schedule.names;
    let relationship = relationship(update);
    let replacement = relationship.is_some_and(|v| v == "REPLACEMENT" || v == 5);
    if !replacement && relationship.is_some_and(|v| v != "SCHEDULED" && v != 0) {
        return Err(Rejection::Unsupported);
    }
    if replacement {
        replacement_calls(
            stations,
            update,
            service_seconds,
            total,
            scope_of(&names.trip_ids[trip]),
        )
    } else {
        scheduled_calls(schedule, trip).and_then(|calls| {
            predict(
                calls,
                &names.stop_ids,
                stations,
                update,
                service_seconds,
                total,
            )
        })
    }
}

/// The publisher checked identity, clocks and aggregate call counts, and
/// the caller checked the publication, service view and freshness. Resolve
/// only changed calls against their original trips. Any different outcome
/// requires full resolution before the resident view can be touched.
#[cfg(feature = "standalone")]
pub(crate) fn corrected_calls(
    outcomes: &[Outcome],
    schedule: &Schedule,
    input: &Input,
    clock: Clock,
    indices: &[usize],
) -> Option<Vec<RealtimeTripInput>> {
    let updates = input.snapshot["tripUpdates"].as_array()?;
    let origin = clock
        .zone
        .and_then(|zone| service_epoch(zone, clock.date).ok());
    let stations = Stations::new(input.stations, &schedule.names.stop_ids);
    let mut total = 0;
    let mut changed = Vec::with_capacity(indices.len());
    for &index in indices {
        let &Outcome::Applied { trip, omitted } = outcomes.get(index)? else {
            return None;
        };
        let (stops, skipped) = resolve_calls(
            schedule,
            trip as usize,
            &stations,
            updates.get(index)?,
            &|epoch| origin.and_then(|s| epoch.checked_sub(s)).map(|t| t as f64),
            &mut total,
        )
        .ok()?;
        if skipped != omitted as usize {
            return None;
        }
        changed.push(RealtimeTripInput { trip, stops });
    }
    Some(changed)
}

impl ResolvedUpdates {
    /// Hash the routing changes using bounded storage, without copying the
    /// scheduled timetable. A fresh rejection and its stale fallback have
    /// the same effective operations but different diagnostics.
    #[cfg(feature = "standalone")]
    pub(crate) fn fingerprint(&self, hash: &mut sha2::Sha256) {
        use sha2::Digest;
        hash.update((self.canceled.len() as u64).to_le_bytes());
        hash.update(&self.canceled);
        for name in self.added_names.iter().flatten() {
            hash.update((name.len() as u64).to_le_bytes());
            hash.update(name.as_bytes());
        }
        for trip in self.replacements.iter().chain(&self.added) {
            hash.update(trip.trip.to_le_bytes());
            hash.update((trip.stops.len() as u64).to_le_bytes());
            for call in &trip.stops {
                hash.update(call.stop.to_le_bytes());
                hash.update(call.arrival.to_le_bytes());
                hash.update(call.departure.to_le_bytes());
                hash.update(call.sequence.to_le_bytes());
                hash.update([call.can_board as u8, call.can_alight as u8]);
            }
        }
    }

    pub(crate) fn compile(&self, schedule: &Schedule) -> Result<RealtimeTimetableResult> {
        Ok(compile_realtime_timetable_view(RealtimeTimetableView {
            stop_count: schedule.stop_count,
            departure_seconds: schedule.departure_seconds,
            arrival_seconds: schedule.arrival_seconds,
            from_stop: schedule.from_stop,
            to_stop: schedule.to_stop,
            sequence: schedule.sequence,
            segment_run: schedule.segment_run,
            continuity_break: schedule.continuity_break,
            can_board: schedule.can_board,
            can_alight: schedule.can_alight,
            trip_start: schedule.trip_start,
            canceled: &self.canceled,
            replacements: &self.replacements,
            added: &self.added,
            // Alerts may still close boardings; callers index the final view.
            index_departures: false,
        })?)
    }

    /// The names of the compiled view: the schedule's, then added trips'.
    pub(crate) fn names(&self, schedule: &TimetableNames) -> TimetableNames {
        if self.added_names.is_empty() {
            return schedule.clone();
        }
        let column = |names: &[String], field: usize| -> Arc<[String]> {
            names
                .iter()
                .cloned()
                .chain(self.added_names.iter().map(|n| n[field].clone()))
                .collect()
        };
        TimetableNames::new(
            schedule.stop_ids.clone(),
            column(&schedule.trip_ids, 0),
            column(&schedule.route_ids, 1),
            column(&schedule.direction_ids, 2),
            column(&schedule.trip_service_dates, 3),
        )
    }
}

/// The calls of one trip in schedule order. Connections record each boarding
/// sequence but not the terminal's, which therefore follows the last one.
fn scheduled_calls(
    schedule: &Schedule,
    trip: usize,
) -> std::result::Result<Vec<RealtimeCallInput>, Rejection> {
    let first = schedule.trip_start[trip] as usize;
    let end = schedule.trip_start[trip + 1] as usize;
    // An empty trip or one beyond the native run limit cannot be replaced.
    if first == end || end - first > 32768 {
        return Err(Invalid);
    }
    // Nor can an update bridge disconnected scheduled runs.
    if (first + 1..end).any(|i| {
        schedule.from_stop[i] != schedule.to_stop[i - 1]
            || schedule.continuity_break[i] != 0
            || schedule.segment_run[i] != schedule.segment_run[i - 1]
    }) {
        return Err(Invalid);
    }
    let mut calls = Vec::with_capacity(end - first + 1);
    for i in first..end {
        calls.push(RealtimeCallInput {
            stop: schedule.from_stop[i],
            arrival: if i == first {
                schedule.departure_seconds[i] as f64
            } else {
                schedule.arrival_seconds[i - 1] as f64
            },
            departure: schedule.departure_seconds[i] as f64,
            sequence: schedule.sequence[i] as f64,
            can_board: schedule.can_board[i] != 0,
            can_alight: i == first || schedule.can_alight[i - 1] != 0,
        });
    }
    calls.push(RealtimeCallInput {
        stop: schedule.to_stop[end - 1],
        arrival: schedule.arrival_seconds[end - 1] as f64,
        departure: schedule.arrival_seconds[end - 1] as f64,
        sequence: schedule.sequence[end - 1] as f64 + 1.,
        can_board: true,
        can_alight: schedule.can_alight[end - 1] != 0,
    });
    Ok(calls)
}

/// A replacement is a complete new stop sequence, not delays applied to the
/// old calls. Require absolute clocks and known, unambiguous City stops. This
/// also prevents an incomplete replacement from silently retaining old service.
fn replacement_calls(
    stations: &Stations,
    update: &Value,
    service_seconds: &dyn Fn(i64) -> Option<f64>,
    total: &mut usize,
    scope: Option<&str>,
) -> std::result::Result<(Vec<RealtimeCallInput>, usize), Rejection> {
    let rows = update["stopTimeUpdates"].as_array().ok_or(Invalid)?;
    *total += rows.len();
    if rows.len() < 2 || rows.len() > 32768 || *total > MAX_STOP_UPDATES {
        return Err(Invalid);
    }
    let mut calls = Vec::with_capacity(rows.len());
    let mut sequence = None;
    for row in rows {
        if row
            .get("scheduleRelationship")
            .is_some_and(|v| v != "SCHEDULED" && v != 0)
        {
            return Err(Unsupported);
        }
        let id = row["stopId"].as_str().ok_or(Invalid)?;
        let stop = stations.stop(id, scope).ok_or(Invalid)?;
        let seq = row["stopSequence"]
            .as_u64()
            .filter(|n| *n <= u32::MAX as u64)
            .ok_or(Invalid)?;
        if sequence.is_some_and(|last| seq <= last) {
            return Err(Invalid);
        }
        sequence = Some(seq);
        let arrival = event_time(row, "arrival", service_seconds)?.ok_or(Invalid)?;
        let departure = event_time(row, "departure", service_seconds)?.ok_or(Invalid)?;
        push_reported(&mut calls, row, id, stop, seq, arrival, departure)?;
    }
    Ok((calls, 0))
}

/// A reported call's absolute `arrival` or `departure` in service seconds.
fn event_time(
    row: &Value,
    key: &str,
    service_seconds: &dyn Fn(i64) -> Option<f64>,
) -> std::result::Result<Option<f64>, Rejection> {
    row.get(key)
        .map(|event| service_seconds(event["time"].as_i64().ok_or(Invalid)?).ok_or(Invalid))
        .transpose()
}

/// Appends a call a feed reported in full: its stop, reported as `id`, and
/// its clock, which follows the calls before it and fits a packed event time.
fn push_reported(
    calls: &mut Vec<RealtimeCallInput>,
    row: &Value,
    id: &str,
    stop: u32,
    sequence: u64,
    arrival: f64,
    departure: f64,
) -> std::result::Result<(), Rejection> {
    let properties = &row["stopTimeProperties"];
    if properties
        .get("assignedStopId")
        .is_some_and(|v| v.as_str() != Some(id))
        || !arrival.is_finite()
        || !departure.is_finite()
        || calls.last().is_some_and(|last| arrival < last.departure)
        || arrival < 0.
        || departure < arrival
        || departure > MAXIMUM_TIME
        || arrival.fract() != 0.
        || departure.fract() != 0.
    {
        return Err(Invalid);
    }
    calls.push(RealtimeCallInput {
        stop,
        arrival,
        departure,
        sequence: sequence as f64,
        can_board: permitted(properties, "pickupType")?,
        can_alight: permitted(properties, "dropOffType")?,
    });
    Ok(())
}

/// Whether a stop time property allows boarding or alighting.
fn permitted(properties: &Value, key: &str) -> std::result::Result<bool, Rejection> {
    match properties.get(key) {
        None => Ok(true),
        Some(value) => match value.as_u64() {
            // Fixed flag stops require signaling the driver, not booking.
            Some(0 | 3) => Ok(true),
            Some(1 | 2) => Ok(false),
            _ => Err(Invalid),
        },
    }
}

/// An added trip has no schedule: each call names a City stop and its clock,
/// as for a replacement. A call reporting only its arrival or departure
/// keeps that one time; skipped and unpredicted calls are left out, so the
/// trip serves the rest at their reported times. Sequences are all given or
/// all absent, which numbers the calls in feed order. A trip with one call
/// left, as at its last stop, has nothing to ride but is not invalid.
fn added_calls(
    stations: &Stations,
    update: &Value,
    service_seconds: &dyn Fn(i64) -> Option<f64>,
    total: &mut usize,
    scope: Option<&str>,
) -> std::result::Result<Vec<RealtimeCallInput>, Rejection> {
    let rows = update["stopTimeUpdates"].as_array().ok_or(Invalid)?;
    *total += rows.len();
    if rows.len() > 32768 || *total > MAX_STOP_UPDATES {
        return Err(Invalid);
    }
    let numbered = rows
        .iter()
        .filter(|r| r.get("stopSequence").is_some())
        .count();
    if numbered != 0 && numbered != rows.len() {
        return Err(Invalid);
    }
    let mut calls: Vec<RealtimeCallInput> = Vec::with_capacity(rows.len());
    let mut last_sequence = None;
    for (index, row) in rows.iter().enumerate() {
        let sequence = match row.get("stopSequence") {
            Some(value) => value
                .as_u64()
                .filter(|n| *n <= u64::from(u32::MAX))
                .ok_or(Invalid)?,
            None => index as u64 + 1,
        };
        if last_sequence.is_some_and(|last| sequence <= last) {
            return Err(Invalid);
        }
        last_sequence = Some(sequence);
        let state = row.get("scheduleRelationship");
        if state.is_some_and(|v| v == "SKIPPED" || v == "NO_DATA" || v == 1 || v == 2) {
            continue;
        }
        if state.is_some_and(|v| v != "SCHEDULED" && v != 0) {
            return Err(Unsupported);
        }
        let id = row["stopId"].as_str().ok_or(Invalid)?;
        let stop = stations.stop(id, scope).ok_or(Invalid)?;
        let (arrival, departure) = match (
            event_time(row, "arrival", service_seconds)?,
            event_time(row, "departure", service_seconds)?,
        ) {
            (Some(arrival), Some(departure)) => (arrival, departure),
            (Some(time), None) | (None, Some(time)) => (time, time),
            (None, None) => return Err(Invalid),
        };
        push_reported(&mut calls, row, id, stop, sequence, arrival, departure)?;
    }
    if calls.is_empty() {
        return Err(Invalid);
    }
    Ok(calls)
}

/// Parent stations of a City's stops. Feeds commonly report the platform or
/// track a vehicle actually uses, a sibling of the scheduled stop.
pub(crate) struct Stations<'a> {
    parents: &'a [u32],
    stop_ids: &'a [String],
    // Built on the first reconciliation; most snapshots need none.
    index: OnceLock<HashMap<&'a str, Vec<u32>>>,
}
impl<'a> Stations<'a> {
    pub(crate) fn new(parents: &'a [u32], stop_ids: &'a [String]) -> Self {
        Self {
            parents,
            stop_ids,
            index: OnceLock::new(),
        }
    }
    fn parent(&self, stop: u32) -> Option<u32> {
        self.parents
            .get(stop as usize)
            .copied()
            .filter(|&p| p != u32::MAX)
    }
    /// The City stops a reported identifier names, as [`same_id`] matches.
    fn named(&self, id: &str) -> &[u32] {
        let index = self.index.get_or_init(|| {
            let mut index: HashMap<&str, Vec<u32>> = HashMap::new();
            for (i, name) in self.stop_ids.iter().enumerate() {
                index.entry(name).or_default().push(i as u32);
                if name.contains('\u{1f}') {
                    index.entry(local_id(name)).or_default().push(i as u32);
                }
            }
            index
        });
        index.get(id).map_or(&[], Vec::as_slice)
    }
    /// The one stop of the feed `scope` that `id` names.
    fn stop(&self, id: &str, scope: Option<&str>) -> Option<u32> {
        only(self.named(id).iter().copied().filter(|&stop| {
            scope.is_none_or(|scope| scope_of(&self.stop_ids[stop as usize]) == Some(scope))
        }))
    }
    /// Whether the reported stop `id` is the station of the scheduled stop or
    /// another of its platforms. Identifiers match as [`same_id`] does.
    fn shared(&self, id: &str, scheduled: u32) -> bool {
        let Some(station) = self.parent(scheduled) else {
            return false;
        };
        self.named(id)
            .iter()
            .any(|&stop| stop == station || self.parent(stop) == Some(station))
    }
}

/// The parts of a reported stop update that a prediction uses, found in one
/// pass over the update.
#[derive(Clone, Copy, Default)]
struct StopUpdate<'a> {
    relationship: Option<&'a Value>,
    sequence: Option<&'a Value>,
    stop: Option<&'a Value>,
    arrival: Option<&'a Value>,
    departure: Option<&'a Value>,
}
impl<'a> StopUpdate<'a> {
    fn read(update: &'a Value) -> Self {
        let mut read = Self::default();
        for (key, value) in update.as_object().into_iter().flatten() {
            *match key.as_str() {
                "scheduleRelationship" => &mut read.relationship,
                "stopSequence" => &mut read.sequence,
                "stopId" => &mut read.stop,
                "arrival" => &mut read.arrival,
                "departure" => &mut read.departure,
                _ => continue,
            } = Some(value);
        }
        read
    }
}

/// Applies one trip update to its scheduled calls. Arrival and departure stay
/// distinct; a delay propagates forward until a new prediction or NO_DATA.
/// A feed may leave out the calls a vehicle has already passed. When the
/// first prediction is earlier than those unreported calls, they have unknown
/// times and are omitted. Returns the predicted calls and how many were.
fn predict(
    mut calls: Vec<RealtimeCallInput>,
    stop_ids: &[String],
    stations: &Stations,
    update: &Value,
    service_seconds: &dyn Fn(i64) -> Option<f64>,
    total: &mut usize,
) -> std::result::Result<(Vec<RealtimeCallInput>, usize), Rejection> {
    let stop_updates = match update.get("stopTimeUpdates") {
        Some(value) => value.as_array().ok_or(Invalid)?.as_slice(),
        None => &[],
    };
    *total += stop_updates.len();
    if *total > MAX_STOP_UPDATES {
        return Err(Invalid);
    }
    // A prediction binds to exactly one call. A stop sequence identifies one
    // call on a loop; a stop alone must not be ambiguous.
    let mut matched = vec![None; calls.len()];
    // Both sequences normally increase. Advance a single cursor across the
    // trip, keeping the full ambiguity check for unnumbered or irregular calls.
    let increasing = calls
        .windows(2)
        .all(|pair| pair[0].sequence < pair[1].sequence);
    let mut cursor = 0;
    let mut last_sequence = None;
    // Numbered updates use the cursor. The first unnumbered or shifted one
    // indexes each exact and local ID. A loop makes a key ambiguous even if
    // the earlier visit already received a prediction.
    let mut by_stop = None;
    let mut unique_call = |id: &str, calls: &[RealtimeCallInput]| {
        let index = by_stop.get_or_insert_with(|| {
            let mut index =
                vigo_format::IdMap::with_capacity_and_hasher(calls.len(), Default::default());
            for (i, call) in calls.iter().enumerate() {
                let name = stop_ids[call.stop as usize].as_str();
                let mut insert = |key| {
                    index
                        .entry(key)
                        .and_modify(|entry| *entry = None)
                        .or_insert(Some(i));
                };
                insert(name);
                if name.contains('\u{1f}') {
                    insert(local_id(name));
                }
            }
            index
        });
        index.get(id).copied().flatten()
    };
    let mut last_index = None;
    for u in stop_updates {
        let u = StopUpdate::read(u);
        if u.relationship.is_some_and(|v| {
            v != "SCHEDULED" && v != "SKIPPED" && v != "NO_DATA" && v != 0 && v != 1 && v != 2
        }) {
            return Err(Unsupported);
        }
        // GTFS stop sequences are native 32-bit values.
        let sequence = u
            .sequence
            .map(|v| {
                v.as_u64()
                    .filter(|&n| n <= u64::from(u32::MAX))
                    .ok_or(Invalid)
            })
            .transpose()?;
        if let Some(n) = sequence {
            if last_sequence.is_some_and(|last| last >= n) {
                return Err(Invalid);
            }
            last_sequence = Some(n);
        }
        let stop_id = u
            .stop
            .map(|id| id.as_str().filter(|s| !s.is_empty()).ok_or(Invalid))
            .transpose()?;
        let stop_matches = |c: &RealtimeCallInput| {
            stop_id.is_none_or(|id| same_id(id, &stop_ids[c.stop as usize]))
        };
        let exact = if sequence.is_none() {
            unique_call(stop_id.ok_or(Invalid)?, &calls)
        } else if let Some(n) = sequence.filter(|_| increasing) {
            while cursor < calls.len() && calls[cursor].sequence < n as f64 {
                cursor += 1;
            }
            (cursor < calls.len()
                && calls[cursor].sequence == n as f64
                && stop_matches(&calls[cursor]))
            .then_some(cursor)
        } else {
            let mut matches = (0..calls.len()).filter(|&i| {
                sequence.is_none_or(|n| calls[i].sequence == n as f64) && stop_matches(&calls[i])
            });
            let first = matches.next();
            if matches.next().is_some() {
                return Err(Invalid);
            }
            first
        };
        let index = if let Some(i) = exact {
            i
        } else {
            let (Some(n), Some(id)) = (sequence, stop_id) else {
                return Err(Invalid);
            };
            let terminal = calls.len() - 1;
            // The terminal has an inferred sequence. Its own platform or a
            // sibling platform may supply its actual sequence.
            if n as f64 > calls[terminal - 1].sequence
                && (stop_matches(&calls[terminal]) || stations.shared(id, calls[terminal].stop))
            {
                calls[terminal].sequence = n as f64;
                terminal
            } else {
                // A disagreement can only resolve to a unique sibling at
                // that sequence, or a unique stop if no such sequence exists.
                if increasing {
                    if cursor < calls.len() && calls[cursor].sequence == n as f64 {
                        stations.shared(id, calls[cursor].stop).then_some(cursor)
                    } else {
                        unique_call(id, &calls)
                    }
                } else {
                    let at_sequence = (0..calls.len()).filter(|&i| calls[i].sequence == n as f64);
                    if at_sequence.clone().next().is_some() {
                        only(at_sequence.filter(|&i| stations.shared(id, calls[i].stop)))
                    } else {
                        unique_call(id, &calls)
                    }
                }
                .ok_or(Invalid)?
            }
        };
        // The feed must follow travel order, including mixed and ID-only updates.
        if last_index.is_some_and(|last| last >= index) {
            return Err(Invalid);
        }
        matched[index] = Some(u);
        last_index = Some(index);
    }
    let mut delay = update
        .get("delaySeconds")
        .map(|v| v.as_i64().map(|v| v as f64).ok_or(Invalid))
        .transpose()?;
    let trip_delay = update.get("delaySeconds").is_some();
    let mut output: Vec<RealtimeCallInput> = Vec::with_capacity(calls.len());
    // How many output calls precede the calls left out since the last update.
    let mut reported = None;
    let mut used = 0;
    let mut omitted = 0;
    for (mut call, update) in calls.into_iter().zip(matched) {
        used += usize::from(update.is_some());
        let state = update.and_then(|u: StopUpdate| u.relationship);
        let no_data = state.is_some_and(|v| v == "NO_DATA" || v == 2);
        if no_data {
            delay = None;
        }
        // An absolute time takes precedence over a conflicting delay.
        let event = |event: Option<&Value>,
                     scheduled: f64|
         -> std::result::Result<Option<f64>, Rejection> {
            let Some(e) = event.filter(|_| !no_data) else {
                return Ok(None);
            };
            if !e.is_object() {
                return Err(Invalid);
            }
            if let Some(time) = e.get("time") {
                let time = service_seconds(time.as_i64().ok_or(Invalid)?).ok_or(Invalid)?;
                return Ok(Some(time - scheduled));
            }
            e.get("delay")
                .map(|v| v.as_i64().map(|n| n as f64).ok_or(Invalid))
                .transpose()
        };
        let arrival_delay = event(update.and_then(|u| u.arrival), call.arrival)?;
        if arrival_delay.is_some() {
            delay = arrival_delay;
        }
        call.arrival += delay.unwrap_or(0.);
        let departure_delay = event(update.and_then(|u| u.departure), call.departure)?;
        if departure_delay.is_some() {
            delay = departure_delay;
        }
        call.departure += delay.unwrap_or(0.);
        // An observed departure bounds an arrival inferred from an earlier
        // delay: a vehicle making up time cannot leave before it arrives.
        if arrival_delay.is_none() && departure_delay.is_some() {
            call.arrival = call.arrival.min(call.departure);
        }
        // A skipped call is not a routing vertex. Its event may still update
        // the propagated delay; connecting the remaining calls preserves
        // through travel without inventing a passing time.
        if state.is_some_and(|v| v == "SKIPPED" || v == 1) {
            if [call.arrival, call.departure]
                .iter()
                .any(|n| !n.is_finite() || n.fract() != 0. || !(0. ..=MAXIMUM_TIME).contains(n))
            {
                return Err(Invalid);
            }
            reported = Some(output.len());
            continue;
        }
        // A vehicle that reaches its first predicted call before the calls the
        // feed left out were scheduled has passed them, or will, at unknown
        // times. Omit them instead of inventing a history; a trip delay or an
        // earlier explicit update describes them, so neither is repaired.
        if !output.is_empty()
            && update.is_some()
            && !no_data
            && used == 1
            && !trip_delay
            && call.arrival < output.last().unwrap().departure
        {
            omitted = output.len();
            output.clear();
        }
        // Calls the feed leaves out after an update carry its delay. When that
        // runs past the next prediction, as at a stop the vehicle no longer
        // serves, their times are unknown as well: they leave the trip like
        // skipped calls instead of rejecting it.
        if update.is_some() && !no_data {
            while reported.is_some_and(|n| output.len() > n)
                && call.arrival < output.last().unwrap().departure
            {
                output.pop();
            }
        }
        // There is no incoming ride at the first call. A departure-only early
        // prediction must not conflict with an arrival kept from the schedule.
        if output.is_empty() && arrival_delay.is_none() {
            call.arrival = call.arrival.min(call.departure);
        }
        output.push(call);
        if update.is_some() {
            reported = Some(output.len());
        }
    }
    // Contradictory observations must not introduce backwards ride segments.
    let mut previous = -1.;
    let mut previous_sequence = -1.;
    for call in &output {
        if call.sequence <= previous_sequence
            || !call.arrival.is_finite()
            || !call.departure.is_finite()
            || call.arrival < previous
            || call.arrival < 0.
            || call.departure < call.arrival
            || call.departure > MAXIMUM_TIME
            || call.arrival.fract() != 0.
            || call.departure.fract() != 0.
        {
            return Err(Invalid);
        }
        previous = call.departure;
        previous_sequence = call.sequence;
    }
    Ok((output, omitted))
}

/// Compiles the snapshot's Service Alerts and applies NO_SERVICE to `view`,
/// recording them under `diagnostics.alerts`. Alerts are only evaluated
/// against a known City clock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_alerts(
    view: &mut RealtimeTimetableResult,
    names: &TimetableNames,
    snapshot: &Value,
    clock: Clock,
    now: f64,
    parents: &[u32],
    route_types: Arc<HashMap<String, i64>>,
    diagnostics: &mut Value,
) -> Result<Option<alerts::Alerts>> {
    let Some(records) = snapshot.get("alerts") else {
        return Ok(None);
    };
    let Some(zone) = clock.zone else {
        diagnostics["alerts"] =
            json!({"received":records.as_array().map_or(0, Vec::len),"status":"timezone_required"});
        return Ok(None);
    };
    let day_start = service_epoch(zone, clock.date)?;
    let fresh = |record: &Value| {
        fresh(
            record
                .get("sourceFeedTimestamp")
                .unwrap_or(&snapshot["feedTimestamp"]),
            now,
        )
    };
    let alerts = alerts::Alerts::compile(
        records,
        names,
        route_types,
        parents,
        day_start,
        fresh,
        diagnostics,
    )?;
    alerts.apply(
        alerts::Service {
            departure_seconds: &view.departure_seconds,
            arrival_seconds: &view.arrival_seconds,
            from_stop: &view.from_stop,
            to_stop: &view.to_stop,
            trip_start: &view.trip_start,
            can_board: &mut view.can_board,
            can_alight: &mut view.can_alight,
        },
        diagnostics,
    );
    Ok((!alerts.is_empty()).then_some(alerts))
}
fn supplied_start(update: &Value) -> Option<&Value> {
    update
        .get("startDate")
        .or_else(|| update.get("trip").and_then(|t| t.get("startDate")))
}
fn same_day(text: &str, date: &NaiveDate) -> bool {
    // A feed repeats the same service date for thousands of trips. Compare
    // its eight digits directly, retaining the accepted hyphenated form.
    use chrono::Datelike;
    if !(0..=9999).contains(&date.year()) {
        return text.replace('-', "") == date.format("%Y%m%d").to_string();
    }
    let mut digits = text.bytes().filter(|&b| b != b'-');
    let mut value = 0;
    for _ in 0..8 {
        let Some(b) = digits.next().filter(u8::is_ascii_digit) else {
            return false;
        };
        value = 10 * value + u32::from(b - b'0');
    }
    digits.next().is_none() && value == date.year() as u32 * 10000 + date.month() * 100 + date.day()
}
fn date_matches(update: &Value, date: &NaiveDate, start_date: Option<&str>) -> bool {
    match supplied_start(update) {
        Some(supplied) => supplied.as_str().is_some_and(|s| same_day(s, date)),
        None => start_date.is_none_or(|s| same_day(s, date)),
    }
}
pub(crate) fn fresh(v: &Value, now: f64) -> bool {
    v.as_f64()
        .is_some_and(|t| t > 0. && t.fract() == 0. && now - t <= 180. && t - now <= 60.)
}
fn record_fresh(snapshot: &Value, update: &Value, now: f64) -> bool {
    fresh(
        update
            .get("sourceFeedTimestamp")
            .unwrap_or(&snapshot["feedTimestamp"]),
        now,
    ) && update.get("timestamp").is_none_or(|v| fresh(v, now))
}
/// Identity of the fields consumed by routing and its realtime diagnostics.
/// Poll timestamps, freshness summaries and vehicle positions are presentation
/// data: changing them must not rebuild an otherwise identical timetable.
/// Keep validity's wall-clock checks separate so retained observations expire.
/// Borrow the potentially large update arrays rather than cloning them.
#[cfg(feature = "standalone")]
pub(crate) fn routing_identity(snapshot: &Value) -> impl serde::Serialize + '_ {
    (
        snapshot.is_object(),
        (!snapshot.is_object()).then_some(snapshot),
        &snapshot["tripUpdates"],
        (snapshot.get("alerts").is_some(), &snapshot["alerts"]),
        &snapshot["feedTimestamp"],
        (
            snapshot.get("incrementality").is_some(),
            &snapshot["incrementality"],
        ),
        &snapshot["timezone"],
        &snapshot["failedFeeds"],
    )
}

/// Everything about `snapshot` that changes with the observation time. A view
/// is reusable for an unchanged snapshot while this stays the same.
pub(crate) fn validity(snapshot: &Value, now: f64) -> Vec<u8> {
    // One byte per record. Alert bytes cannot collide with a trip byte.
    let updates = snapshot["tripUpdates"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut reading = Vec::with_capacity(updates.len());
    for update in updates {
        reading.push(u8::from(record_fresh(snapshot, update, now)));
    }
    if let Some(alerts) = alert_validity(snapshot, now) {
        reading.extend(alerts.into_iter().map(|fresh| 4 | u8::from(fresh)));
    }
    reading
}

pub(crate) fn alert_validity(snapshot: &Value, now: f64) -> Option<Vec<bool>> {
    let alerts = snapshot.get("alerts").and_then(Value::as_array)?;
    Some(
        alerts
            .iter()
            .map(|a| {
                fresh(
                    a.get("sourceFeedTimestamp")
                        .unwrap_or(&snapshot["feedTimestamp"]),
                    now,
                )
            })
            .collect(),
    )
}
pub(crate) fn validate_snapshot(snapshot: &Value) -> Result<&[Value]> {
    if !snapshot.is_object() {
        return fail("realtimeSnapshot must be an object");
    }
    if snapshot
        .get("incrementality")
        .is_some_and(|v| v != "FULL_DATASET" && v != 0)
    {
        return fail("Realtime requires a FULL_DATASET snapshot");
    }
    let updates = snapshot["tripUpdates"]
        .as_array()
        .ok_or("realtimeSnapshot.tripUpdates must be an array")?;
    if updates.len() > 100_000 {
        return fail("Realtime snapshot exceeds 100000 updates");
    }
    Ok(updates)
}

/// The number of trip updates in `snapshot` when none of them is fresh at
/// `now` and it carries no Service Alerts. Such a snapshot changes nothing:
/// every update is [`Outcome::Stale`], so the scheduled view answers for it.
pub(crate) fn inert(snapshot: &Value, now: f64) -> Option<u64> {
    if snapshot
        .get("alerts")
        .is_some_and(|alerts| alerts.as_array().is_none_or(|a| !a.is_empty()))
    {
        return None;
    }
    let updates = validate_snapshot(snapshot).ok()?;
    if updates.iter().any(|u| record_fresh(snapshot, u, now)) {
        return None;
    }
    Some(updates.len() as u64)
}

/// The realtime diagnostics of an [`inert`] snapshot of `stale` updates.
pub(crate) fn inert_diagnostics(stale: u64, snapshot: &Value) -> Value {
    let mut diagnostics = Counts {
        feed_updates: stale,
        stale,
        ..Counts::default()
    }
    .diagnostics(snapshot);
    diagnostics["view"] = json!("scheduled");
    diagnostics
}

/// The earliest moment after `now` at which [`validity`] of `snapshot` can
/// change, or None when it never changes again. A record turns fresh 60
/// seconds before its clock and turns stale at the first instant after 180
/// seconds past it.
pub(crate) fn next_validity_change(snapshot: &Value, now: f64) -> Option<f64> {
    let mut next = f64::INFINITY;
    let mut clock = |value: &Value| {
        let Some(t) = value.as_f64().filter(|t| *t > 0. && t.fract() == 0.) else {
            return;
        };
        for instant in [t - 60., (t + 180.).next_up()] {
            if instant > now {
                next = next.min(instant);
            }
        }
    };
    for update in snapshot["tripUpdates"].as_array().into_iter().flatten() {
        clock(
            update
                .get("sourceFeedTimestamp")
                .unwrap_or(&snapshot["feedTimestamp"]),
        );
        if let Some(record) = update.get("timestamp") {
            clock(record);
        }
    }
    for alert in snapshot["alerts"].as_array().into_iter().flatten() {
        clock(
            alert
                .get("sourceFeedTimestamp")
                .unwrap_or(&snapshot["feedTimestamp"]),
        );
    }
    next.is_finite().then_some(next)
}

/// The fields of `snapshot` that [`validity`] reads, so that a retained
/// identity can be revalidated without the snapshot's predictions.
#[cfg(any(feature = "node", test))]
pub(crate) fn clocks(snapshot: &Value) -> Value {
    let pick = |record: &Value, keys: &[&str]| {
        let mut picked = json!({});
        for &key in keys {
            if let Some(value) = record.get(key) {
                picked[key] = value.clone();
            }
        }
        picked
    };
    let mut retained = pick(snapshot, &["feedTimestamp"]);
    let records = |key: &str, fields: &[&str]| {
        snapshot[key]
            .as_array()
            .map(|records| Value::Array(records.iter().map(|r| pick(r, fields)).collect()))
    };
    if let Some(trips) = records("tripUpdates", &["sourceFeedTimestamp", "timestamp"]) {
        retained["tripUpdates"] = trips;
    }
    if let Some(alerts) = records("alerts", &["sourceFeedTimestamp"]) {
        retained["alerts"] = alerts;
    }
    retained
}

#[cfg(test)]
mod tests;
