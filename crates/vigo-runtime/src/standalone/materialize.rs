use super::query::{Candidates, Options, Point};
use super::walking::{WalkPaths, street_path_key};
use super::{City, Result, memory::Heap};
use crate::presentation::SHARED_RIDE;
use crate::{ShapeGeometry, StreetPathResult, TimetableMatrixJourney, TimetableMatrixLeg};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Eq, Hash, PartialEq)]
enum LegKey {
    Ride(u32, Option<u32>, Option<u32>, u64, u64, Option<u64>),
    Walk(Option<u32>, Option<u32>, u64, [usize; 2]),
}

/// Leg fields that neither window ranking nor station-walk annotation reads:
/// the drawn line, intermediate calls, displayed endpoints, access evidence
/// and descriptive trip details.
const PARKED_FIELDS: [&str; 18] = [
    "coordinates",
    "intermediateStops",
    "from",
    "to",
    "accessCost",
    "endpointConnector",
    "headsign",
    "serviceId",
    "tripShortName",
    "directionId",
    "alerts",
    "geometrySource",
    "scenarioService",
    "realtimeTrip",
    "bridgedUntimedGapCount",
    "sourceEqualTime",
    "components",
    "boardSequence",
];
/// A parked leg's index of its moved fields in the cache's arena.
const PARKED_MARKER: &str = "\u{0}parked";

/// Immutable evidence shared only inside one Route search or Matrix request. Timetable, options,
/// and endpoint candidates cannot change during that request. No route answers
/// or mutable street frontiers survive it; output clocks are always refreshed.
#[derive(Default)]
pub(crate) struct MatrixMaterializationCache {
    entries: HashMap<LegKey, Value>,
    trip_details: HashMap<String, Value>,
    bytes: usize,
    parked: Option<Vec<Value>>,
    rides: Option<SharedRides>,
    /// Walk paths searched ahead for this request, by exact search input.
    paths: HashMap<[u64; 6], StreetPathResult>,
}

/// The rides of a Matrix whose journeys are written out, each built once. A
/// journey holds what its walks need to know of a ride, and the ride's number.
#[derive(Default)]
struct SharedRides {
    /// By leg, departure and arrival.
    numbers: HashMap<(LegKey, [u64; 2]), usize>,
    outlines: Vec<Value>,
    rides: Vec<Value>,
}
impl SharedRides {
    fn key(leg: &TimetableMatrixLeg, access: [&Candidates; 2]) -> (LegKey, [u64; 2]) {
        (
            MatrixMaterializationCache::key(leg, access),
            [leg.departure, leg.arrival].map(f64::to_bits),
        )
    }
    fn keep(&mut self, key: (LegKey, [u64; 2]), ride: Value) -> Value {
        let number = self.rides.len();
        let mut outline = json!({"kind":"ride","route":{"type":ride["route"]["type"]}});
        for end in ["fromStopId", "toStopId"] {
            outline[end] = ride[end].clone();
        }
        outline[SHARED_RIDE] = json!(number);
        self.numbers.insert(key, number);
        self.outlines.push(outline.clone());
        self.rides.push(ride);
        outline
    }
}

/// A request's cached journeys are freed with its response trees, off the
/// request path: a departure window caches thousands of small legs.
impl Drop for MatrixMaterializationCache {
    fn drop(&mut self) {
        let values: Vec<Value> = std::mem::take(&mut self.entries)
            .into_values()
            .chain(std::mem::take(&mut self.trip_details).into_values())
            .chain(self.parked.take().into_iter().flatten())
            .collect();
        if !values.is_empty() {
            crate::defer_drop(Value::Array(values));
        }
    }
}
impl MatrixMaterializationCache {
    /// A cache whose journeys keep each leg's `PARKED_FIELDS` aside until
    /// `unpark`. A departure window copies, retimes and discards many
    /// candidate journeys and ranks them without reading those fields.
    pub(crate) fn parking() -> Self {
        let mut cache = Self::default();
        cache.parked = Some(vec![]);
        cache
    }

    /// A cache that keeps each ride once, for journeys that are written out.
    pub(crate) fn sharing_rides() -> Self {
        let mut cache = Self::default();
        cache.rides = Some(SharedRides::default());
        cache
    }

    /// The rides kept, by number, if this cache shares them.
    pub(crate) fn take_rides(&mut self) -> Option<Vec<Value>> {
        Some(self.rides.take()?.rides)
    }

    /// Move a journey's `PARKED_FIELDS` aside, when parking.
    pub(crate) fn park(&mut self, journey: &mut Value) {
        for leg in journey
            .get_mut("legs")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            self.park_leg(leg);
        }
    }

    fn park_leg(&mut self, leg: &mut Value) {
        let (Some(parked), Some(fields)) = (self.parked.as_mut(), leg.as_object_mut()) else {
            return;
        };
        if fields.contains_key(PARKED_MARKER) {
            return;
        }
        let moved: serde_json::Map<String, Value> = PARKED_FIELDS
            .iter()
            .filter_map(|&field| fields.remove_entry(field))
            .collect();
        if !moved.is_empty() {
            fields.insert(PARKED_MARKER.into(), json!(parked.len()));
            parked.push(Value::Object(moved));
        }
    }

    /// Restore the fields `park` moved aside.
    pub(crate) fn unpark(&self, journey: &mut Value) {
        let Some(parked) = &self.parked else {
            return;
        };
        for fields in journey
            .get_mut("legs")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            let Some(index) = fields.remove(PARKED_MARKER).and_then(|i| i.as_u64()) else {
                continue;
            };
            if let Value::Object(moved) = &parked[index as usize] {
                fields.extend(moved.clone());
            }
        }
    }

    fn key(leg: &TimetableMatrixLeg, access: [&Candidates; 2]) -> LegKey {
        if let Some(trip) = leg.trip {
            LegKey::Ride(
                trip,
                leg.from_stop,
                leg.to_stop,
                leg.board_sequence.unwrap_or(f64::NAN).to_bits(),
                leg.alight_sequence.unwrap_or(f64::NAN).to_bits(),
                leg.in_seat_seconds.map(f64::to_bits),
            )
        } else {
            // Candidate identity retains the exact selected entrance/pathway
            // witness. Endpoint vectors live unchanged for the whole request.
            let endpoints = [leg.from_stop, leg.to_stop].map(|stop| stop.is_none());
            LegKey::Walk(
                leg.from_stop,
                leg.to_stop,
                (leg.arrival - leg.departure).to_bits(),
                std::array::from_fn(|i| {
                    if endpoints[i] {
                        access[i] as *const Candidates as usize
                    } else {
                        0
                    }
                }),
            )
        }
    }
    const MAX_BYTES: usize = 16 * 1024 * 1024;

    fn reserve(&mut self, bytes: usize) -> bool {
        if bytes > Self::MAX_BYTES.saturating_sub(self.bytes) {
            return false;
        }
        self.bytes += bytes;
        true
    }

    fn insert(&mut self, key: LegKey, value: &Value) {
        if self.entries.len() >= 4096 || self.entries.contains_key(&key) {
            return;
        }
        let bytes = value.heap_bytes() + std::mem::size_of::<(LegKey, Value)>() + 128;
        if self.reserve(bytes) {
            self.entries.insert(key, value.clone());
        }
    }

    fn insert_trip_details(&mut self, trip_id: &str, value: &Value) {
        if self.trip_details.len() >= 1024 || self.trip_details.contains_key(trip_id) {
            return;
        }
        let bytes =
            value.heap_bytes() + trip_id.len() + std::mem::size_of::<(String, Value)>() + 128;
        if self.reserve(bytes) {
            self.trip_details.insert(trip_id.to_owned(), value.clone());
        }
    }
}

fn leg_clocks(value: &mut Value, leg: &TimetableMatrixLeg) {
    value["departure"] = json!(leg.departure);
    value["arrival"] = json!(leg.arrival);
    value["departureMinutes"] = json!(leg.departure / 60.);
    value["arrivalMinutes"] = json!(leg.arrival / 60.);
    value["durationMinutes"] = json!((leg.arrival - leg.departure) / 60.);
}

/// Compiled immutable GTFS shapes, owned by one City. No route or timetable
/// answers are retained. Account again after alignment grows candidate data.
pub(crate) struct ShapeCache {
    entries: VecDeque<(String, CompiledShape, usize)>,
    bytes: usize,
    maximum_bytes: usize,
    maximum_entries: usize,
}

struct CompiledShape {
    geometry: ShapeGeometry,
    // A shape can serve several active stop sequences (including skipped
    // realtime calls). Key the complete coordinates, never only the trip ID.
    alignments: VecDeque<(Vec<[u64; 2]>, Vec<u32>)>,
}
impl CompiledShape {
    fn new(geometry: ShapeGeometry) -> Self {
        Self {
            geometry,
            alignments: VecDeque::new(),
        }
    }
    fn align(&mut self, stops: &[[f64; 2]]) -> Result<&[u32]> {
        // Compare coordinates in place. Warm legs only borrow the cached indices.
        if let Some(index) = self.alignments.iter().position(|(key, _)| {
            key.len() == stops.len()
                && key
                    .iter()
                    .zip(stops)
                    .all(|(k, s)| *k == s.map(f64::to_bits))
        }) {
            let entry = self.alignments.remove(index).unwrap();
            self.alignments.push_back(entry);
        } else {
            let indices = self
                .geometry
                .align_stops(stops.iter().flatten().copied().collect())?;
            let key = stops.iter().map(|s| s.map(f64::to_bits)).collect();
            if self.alignments.len() == 8 {
                self.alignments.pop_front();
            }
            self.alignments.push_back((key, indices));
        }
        Ok(&self.alignments.back().unwrap().1)
    }
    fn estimated_bytes(&self) -> usize {
        self.geometry.estimated_bytes() as usize
            + self.alignments.capacity() * std::mem::size_of::<(Vec<[u64; 2]>, Vec<u32>)>()
            + self
                .alignments
                .iter()
                .map(|(key, indices)| key.capacity() * 16 + indices.capacity() * 4)
                .sum::<usize>()
    }
}

impl Default for ShapeCache {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            maximum_bytes: std::env::var("VIGO_SHAPE_GEOMETRY_CACHE_MAX_BYTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| crate::resources::cache_budget(64 * 1024 * 1024, 64))
                .min(256 * 1024 * 1024),
            maximum_entries: std::env::var("VIGO_SHAPE_GEOMETRY_CACHE_MAX_ENTRIES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1024usize)
                .min(4096),
        }
    }
}

impl ShapeCache {
    pub(crate) fn partition_budget(&mut self, residents: usize) {
        self.maximum_bytes /= residents.max(1);
    }
    pub(crate) fn retained_bytes(&self) -> usize {
        self.bytes + self.entries.capacity() * std::mem::size_of::<(String, CompiledShape, usize)>()
    }
    pub(crate) fn diagnostics(&self) -> Value {
        json!({"entries":self.entries.len(),"estimatedBytes":self.retained_bytes(),
            "maximumBytes":self.maximum_bytes,"maximumEntries":self.maximum_entries})
    }
    fn take(&mut self, id: &str) -> Option<CompiledShape> {
        let index = self.entries.iter().rposition(|entry| entry.0 == id)?;
        let (_, shape, bytes) = self.entries.remove(index)?;
        self.bytes -= bytes;
        Some(shape)
    }

    fn put(&mut self, id: String, shape: CompiledShape) {
        let bytes = id.capacity() + shape.estimated_bytes();
        if bytes > self.maximum_bytes || self.maximum_entries == 0 {
            return;
        }
        self.bytes += bytes;
        self.entries.push_back((id, shape, bytes));
        while self.retained_bytes() > self.maximum_bytes
            || self.entries.len() > self.maximum_entries
        {
            let Some((_, _, removed)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= removed;
            if self.entries.is_empty() {
                self.entries.shrink_to_fit();
            }
        }
    }
}

pub(super) fn route_details(
    db: &rusqlite::Connection,
    cache: &mut HashMap<String, Value>,
    id: &str,
) -> Result<Value> {
    if let Some(route) = cache.get(id) {
        return Ok(route.clone());
    }
    let route = db.prepare_cached("SELECT short_name,long_name,route_type,color FROM routes WHERE route_id=?")?
        .query_row([id], |r| Ok(json!({"shortName":r.get::<_,Option<String>>(0)?,"longName":r.get::<_,Option<String>>(1)?,"type":r.get::<_,Option<i32>>(2)?,"color":r.get::<_,Option<String>>(3)?})))
        .optional()?.unwrap_or(Value::Null);
    cache.insert(id.to_owned(), route.clone());
    Ok(route)
}

/// A ride's displayed line, its length when known, and its geometry source.
type RideLine = (Vec<[f64; 2]>, Option<f64>, &'static str);

impl City {
    fn expand_transfer_journey<'a>(
        &self,
        journey: &'a TimetableMatrixJourney,
    ) -> Result<Cow<'a, TimetableMatrixJourney>> {
        let t = self.timetable.as_ref().ok_or("Timetable not active")?;
        let mut expanded: Option<Vec<TimetableMatrixLeg>> = None;
        for (i, leg) in journey.legs.iter().enumerate() {
            let shortcut = if leg.kind == "walk" {
                leg.from_stop.zip(leg.to_stop).and_then(|(a, b)| {
                    self.transfer_shortcut_rows
                        .get(&t.stop_ids[a as usize])
                        .and_then(|&row| {
                            self.access.materialized.transfer_shortcuts[row]
                                .1
                                .iter()
                                .find(|e| {
                                    *e.to_stop_id == *t.stop_ids[b as usize]
                                        && (e.min_transfer_time - (leg.arrival - leg.departure))
                                            .abs()
                                            < 0.001
                                })
                        })
                })
            } else {
                None
            };
            if let Some((run, parts)) = leg
                .trip
                .and_then(|trip| t.links.get(&trip).map(|parts| (trip, parts)))
            {
                let legs = expanded.get_or_insert_with(|| journey.legs[..i].to_vec());
                let board = leg.board_sequence.ok_or("Missing linked-trip boarding")?;
                let alight = leg.alight_sequence.ok_or("Missing linked-trip alighting")?;
                let mut previous_arrival = None;
                // Only visit physical trips intersecting this ride. Its
                // endpoints can be half-integer exits across untimed gaps.
                let start = parts.partition_point(|p| f64::from(p.last()) < board);
                for part in &parts[start..] {
                    if f64::from(part.first) > alight {
                        break;
                    }
                    let mut selected = t.kernel.ride_segments(
                        run,
                        part.first.max(board.ceil() as u32),
                        part.last().min(alight as u32),
                    );
                    let Some(first) = selected.next() else {
                        continue;
                    };
                    let last = selected.next_back().unwrap_or(first);
                    let departure = f64::from(first.departure);
                    let arrival = f64::from(last.arrival);
                    let own = |segment: vigo_route::timetable::RideSegment| {
                        f64::from(t.links.sequence(part, segment.sequence - part.first))
                    };
                    legs.push(TimetableMatrixLeg {
                        kind: "ride".into(),
                        trip: Some(part.trip),
                        board_sequence: Some(own(first)),
                        alight_sequence: Some(own(last)),
                        from_stop: Some(first.from),
                        to_stop: Some(last.to),
                        departure,
                        arrival,
                        in_seat_seconds: previous_arrival.map(|previous| departure - previous),
                    });
                    previous_arrival = Some(arrival);
                }
            } else if let Some(shortcut) = shortcut {
                let legs = expanded.get_or_insert_with(|| journey.legs[..i].to_vec());
                let mut clock = leg.departure;
                for step in &shortcut.steps {
                    let from = *t
                        .index
                        .get(&*step.from_stop_id)
                        .ok_or("Unknown transfer witness origin")?;
                    let to = *t
                        .index
                        .get(&*step.to_stop_id)
                        .ok_or("Unknown transfer witness destination")?;
                    legs.push(TimetableMatrixLeg {
                        from_stop: Some(from),
                        to_stop: Some(to),
                        departure: clock,
                        arrival: clock + step.min_transfer_time,
                        ..leg.clone()
                    });
                    clock += step.min_transfer_time;
                }
            } else if let Some(legs) = &mut expanded {
                legs.push(leg.clone());
            }
        }
        Ok(if let Some(legs) = expanded {
            Cow::Owned(TimetableMatrixJourney { legs, ..*journey })
        } else {
            Cow::Borrowed(journey)
        })
    }
    /// The exact native witness for analytical matrices. Full display and
    /// walking-evidence materialization remains the default response format.
    pub(crate) fn compact_journey(&self, journey: &TimetableMatrixJourney) -> Result<Value> {
        self.compact_journey_fields(journey, false)
    }

    /// A window merge compares public line names in addition to the native
    /// clocks and stop IDs. Fetch calls, street evidence and shapes for winners.
    pub(super) fn window_ranking_journey(
        &mut self,
        journey: &TimetableMatrixJourney,
    ) -> Result<Value> {
        let mut plan = self.compact_journey_fields(journey, true)?;
        for leg in plan["legs"].as_array_mut().unwrap() {
            if let Some(id) = leg["routeId"].as_str() {
                leg["route"] = route_details(&self.db, &mut self.route_metadata, id)?;
            }
        }
        plan["mode"] = json!("transit");
        plan["status"] = json!("ready");
        Ok(plan)
    }

    fn compact_journey_fields(
        &self,
        journey: &TimetableMatrixJourney,
        include_route_ids: bool,
    ) -> Result<Value> {
        let journey = self.expand_transfer_journey(journey)?;
        let t = self.timetable.as_ref().ok_or("Timetable not active")?;
        let mut value = json!({
            "departureMinutes": journey.departure / 60.,
            "arrivalMinutes": journey.arrival / 60.,
            "durationMinutes": (journey.arrival - journey.departure) / 60.,
            "walkMinutes": journey.walking_seconds / 60.,
            "rideMinutes": journey.ride_seconds / 60.,
            "waitMinutes": journey.waiting_seconds / 60.,
            "transfers": journey.boardings.saturating_sub(1),
            "boardings": journey.boardings,
        });
        value["legs"] = Value::Array(
            journey
                .legs
                .iter()
                .map(|leg| {
                    let mut v = json!({
                        "kind": leg.kind,
                        "fromStopId": leg.from_stop.map(|i| &t.stop_ids[i as usize]),
                        "toStopId": leg.to_stop.map(|i| &t.stop_ids[i as usize]),
                        "departureMinutes": leg.departure / 60.,
                        "arrivalMinutes": leg.arrival / 60.,
                        "durationMinutes": (leg.arrival - leg.departure) / 60.,
                    });
                    if let Some(trip) = leg.trip {
                        if let Some(seconds) = leg.in_seat_seconds {
                            v["inSeatSeconds"] = json!(seconds);
                        }
                        if include_route_ids {
                            v["routeId"] = json!(t.route_ids[trip as usize]);
                        }
                        v["tripId"] = json!(t.trip_ids[trip as usize]);
                        v["boardSequence"] = json!(leg.board_sequence);
                        v["alightSequence"] = json!(leg.alight_sequence);
                        if t.realtime_trips.binary_search(&trip).is_ok() {
                            v["realtimeTrip"] = json!(true);
                        }
                    }
                    v
                })
                .collect(),
        );
        Ok(value)
    }
    /// Run the public selector on exactly the fields it compares. Linked rides and
    /// station shortcuts must be expanded first: they determine vehicle identity
    /// and the sum of independently rounded public walking-leg durations.
    fn selection_metrics(
        &self,
        journey: &TimetableMatrixJourney,
        ranked: bool,
    ) -> Result<Option<crate::route_alternatives::Metrics>> {
        use crate::presentation::{clock, identifier};
        let journey = self.expand_transfer_journey(journey)?;
        let t = self.timetable.as_ref().ok_or("Timetable not active")?;
        let time = |seconds: f64| clock(&json!(seconds.round() as i64));
        let id = |value: &str| identifier(&Value::String(value.to_owned()));
        let mut rides = Vec::with_capacity(journey.boardings as usize);
        let mut routes = Vec::new();
        let mut walking = 0i64;
        for leg in &journey.legs {
            if leg.kind == "walk" {
                walking += leg.arrival.round() as i64 - leg.departure.round() as i64;
            } else if let ("ride", Some(trip), Some(from), Some(to)) =
                (leg.kind.as_str(), leg.trip, leg.from_stop, leg.to_stop)
            {
                if !ranked {
                    routes.push(id(&t.route_ids[trip as usize]).to_string());
                }
                rides.push([
                    id(&t.trip_ids[trip as usize]),
                    id(&t.stop_ids[from as usize]),
                    id(&t.stop_ids[to as usize]),
                    time(leg.departure),
                    time(leg.arrival),
                ]);
            } else {
                return Ok(None);
            }
        }
        if rides.is_empty() {
            return Ok(None);
        }
        let fields: Vec<_> = rides.iter().map(|ride| ride.each_ref()).collect();
        Ok(Some(crate::route_alternatives::Metrics::from_rides(
            journey.arrival.round(),
            f64::from(journey.boardings),
            walking as f64,
            &fields,
            routes,
        )))
    }

    pub(super) fn retain_public_candidates(
        &self,
        primary: Option<&TimetableMatrixJourney>,
        candidates: &mut Vec<TimetableMatrixJourney>,
        request: &crate::route_alternatives::RouteAlternativeRequest,
    ) -> Result<()> {
        let ranked = request.ranking == "ranked";
        let mut winner = None;
        let mut first = if let Some(journey) = primary {
            let Some(metrics) = self.selection_metrics(journey, ranked)? else {
                return Ok(());
            };
            Some(metrics)
        } else {
            None
        };
        let mut summaries = Vec::with_capacity(candidates.len());
        for (index, journey) in candidates.iter().enumerate() {
            let Some(summary) = self.selection_metrics(journey, ranked)? else {
                return Ok(());
            };
            summaries.push((summary, Some(index)));
        }
        // Match promote_ranked before rounding the public walking durations.
        if ranked
            && let Some(primary) = primary
            && let Some(i) = super::alternatives::promotion(
                primary.arrival / 60.,
                primary.walking_seconds / 60.,
                candidates.iter().enumerate().map(|(i, j)| {
                    (
                        i,
                        j.arrival / 60.,
                        j.walking_seconds / 60.,
                        f64::from(j.boardings),
                    )
                }),
            )
        {
            let (metrics, index) = &mut summaries[i];
            std::mem::swap(first.as_mut().unwrap(), metrics);
            std::mem::swap(&mut winner, index);
        }
        let search = request.descriptor(&Value::Null);
        let mut keep = vec![false; candidates.len()];
        for index in crate::route_alternatives::select_metrics(first, summaries, &search)
            .into_iter()
            .flatten()
            .chain(winner)
        {
            keep[index] = true;
        }
        // Keep native order, including the winner of any tied-primary promotion.
        let mut keep = keep.into_iter();
        candidates.retain(|_| keep.next().unwrap());
        Ok(())
    }
    /// Search ahead, in parallel, the street paths the walk legs of
    /// `journeys` will need with geometry, so `materialize` with `cache` finds
    /// each by its exact input. Paths searched ahead earlier are dropped. The
    /// same leg code plans each search; a leg whose path was not searched
    /// ahead searches it as before.
    pub(crate) fn search_walk_paths_ahead<'a>(
        &mut self,
        journeys: impl Iterator<
            Item = (
                &'a TimetableMatrixJourney,
                [&'a Point; 2],
                [&'a Candidates; 2],
            ),
        >,
        opt: &Options,
        cache: &mut MatrixMaterializationCache,
    ) {
        cache.paths.clear();
        let mut inputs = vec![];
        let mut planned = HashSet::new();
        for (journey, endpoints, access) in journeys {
            let Ok(journey) = self.expand_transfer_journey(journey) else {
                continue;
            };
            for leg in journey.legs.iter().filter(|leg| leg.trip.is_none()) {
                if planned.insert(MatrixMaterializationCache::key(leg, access)) {
                    let collect = WalkPaths::Collect(&mut inputs);
                    let _ = self.walk_evidence(leg, endpoints, access, opt, true, collect);
                }
            }
        }
        let mut searched = HashSet::new();
        inputs.retain(|input| searched.insert(street_path_key(input)));
        let paths = self.street.route_paths(&inputs);
        for (input, path) in inputs.iter().zip(paths) {
            if let Some(path) = path {
                cache.paths.insert(street_path_key(input), path);
            }
        }
    }

    /// Each stop as `[longitude, latitude]`.
    pub(super) fn stop_coordinates(
        &self,
        stop_ids: &[String],
        stops: impl IntoIterator<Item = u32>,
    ) -> Result<Vec<[f64; 2]>> {
        stops
            .into_iter()
            .map(|stop| self.stop(&stop_ids[stop as usize]).map(|s| [s.lon, s.lat]))
            .collect()
    }

    /// The line a ride draws from call `first` to call `last` of its trip:
    /// the trip's GTFS shape where its calls align with it, else the stop
    /// sequence. Returns the line, its length when known, and its source.
    pub(super) fn ride_line(
        &mut self,
        trip_id: &str,
        trip_coordinates: &[[f64; 2]],
        first: usize,
        last: usize,
    ) -> Result<RideLine> {
        let located = |point: [f64; 2]| point.iter().all(|v| v.is_finite());
        let mut shaped = None;
        let shape_id = match self.trip_shape_ids.entry(trip_id.to_owned()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let id = self
                    .db
                    .prepare_cached("SELECT shape_id FROM trip_shapes WHERE trip_id=?")?
                    .query_row([trip_id], |r| r.get::<_, String>(0))
                    .optional()?;
                entry.insert(id)
            }
        }
        .clone();
        if let Some(id) = shape_id {
            let shape = match self.shape_cache.take(&id) {
                Some(shape) => Some(shape),
                None => self.shapes.read_shape(id.clone())?.map(CompiledShape::new),
            };
            if let Some(mut shape) = shape {
                let alignment = shape.align(trip_coordinates)?;
                if alignment.len() == trip_coordinates.len() && alignment[first] < alignment[last] {
                    // One line definition for every runtime: the
                    // stops plus every distinct aligned shape vertex.
                    let (start, end) = (alignment[first] as usize, alignment[last] as usize);
                    let (line, meters) = shape.geometry.clip_leg(
                        start,
                        end,
                        Some(trip_coordinates[first]).filter(|p| located(*p)),
                        Some(trip_coordinates[last]).filter(|p| located(*p)),
                        !self.omit_leg_lines,
                    )?;
                    shaped = Some((line, Some(meters), "gtfs_shape"));
                }
                self.shape_cache.put(id, shape);
            }
        }
        Ok(shaped.unwrap_or_else(|| {
            let (line, distance) = crate::route_materialization::stop_sequence_polyline(
                &trip_coordinates[first..=last],
            );
            (line, distance, "stop_sequence")
        }))
    }

    pub(crate) fn materialize(
        &mut self,
        journey: &TimetableMatrixJourney,
        endpoints: [&Point; 2],
        geometry: bool,
        opt: &Options,
        access: [&Candidates; 2],
        mut cache: Option<&mut MatrixMaterializationCache>,
    ) -> Result<Value> {
        let [origin, destination] = endpoints;
        let journey = self.expand_transfer_journey(journey)?;
        let TimetableMatrixJourney {
            departure,
            arrival,
            boardings,
            walking_seconds,
            ride_seconds,
            waiting_seconds,
            legs,
        } = journey.as_ref();
        let mut value = json!({"departure":departure,"arrival":arrival,"boardings":boardings,
            "walkingSeconds":walking_seconds,"rideSeconds":ride_seconds,
            "waitingSeconds":waiting_seconds});
        let mut values: Vec<Value> = Vec::with_capacity(legs.len());
        for (i, leg) in legs.iter().enumerate() {
            let t = self.timetable.as_ref().ok_or("Timetable not active")?;
            let shared = cache
                .as_ref()
                .and_then(|c| c.rides.as_ref())
                .filter(|_| leg.trip.is_some())
                .map(|rides| (rides, SharedRides::key(leg, access)));
            if let Some((rides, key)) = &shared
                && let Some(&number) = rides.numbers.get(key)
            {
                values.push(rides.outlines[number].clone());
                continue;
            }
            let shared = shared.map(|(_, key)| key);
            values.push(serde_json::to_value(leg)?);
            let v = values.last_mut().unwrap();
            // A small ranked response normally uses each ride once. With
            // lines disabled, copying and weighing its entire call list costs
            // more than reusing the City metadata. Still share street paths.
            let key = cache
                .as_ref()
                .filter(|_| shared.is_none())
                .filter(|_| {
                    leg.trip.is_none() || !self.select_public_choices || !self.omit_leg_lines
                })
                .map(|_| MatrixMaterializationCache::key(leg, access));
            if let Some(saved) = key
                .as_ref()
                .and_then(|k| cache.as_ref().unwrap().entries.get(k))
            {
                *v = saved.clone();
                leg_clocks(v, leg);
                continue;
            }
            let mut coordinates = [origin.coordinate, destination.coordinate];
            let last = journey.legs.len() - 1;
            for (j, (key, index)) in [("from", leg.from_stop), ("to", leg.to_stop)]
                .into_iter()
                .enumerate()
            {
                if let Some(id) = index.and_then(|n| t.stop_ids.get(n as usize)) {
                    let s = self.stop(id)?;
                    coordinates[j] = [s.lon, s.lat];
                    v[key] = json!({"stopId":id,"name":s.name,"coordinate":coordinates[j]});
                    v[format!("{key}StopId")] = json!(id);
                } else {
                    v[key] = json!({"coordinate":coordinates[j]});
                    // A journey that starts or ends at a selected stop names it.
                    let endpoint = if j == 0 && i == 0 {
                        origin.stop.as_ref()
                    } else if j == 1 && i == last {
                        destination.stop.as_ref()
                    } else {
                        None
                    };
                    if let Some(id) = endpoint {
                        v[key]["name"] = json!(self.stop(id)?.name);
                    }
                }
            }
            if let Some(trip) = leg.trip {
                let trip_id = &t.trip_ids[trip as usize];
                let route_id = &t.route_ids[trip as usize];
                v["tripId"] = json!(trip_id);
                v["routeId"] = json!(route_id);
                v["route"] = route_details(&self.db, &mut self.route_metadata, route_id)?;
                if let Some(service) = self
                    .scenario_view
                    .as_ref()
                    .and_then(|view| view.services.get(route_id))
                {
                    v["scenarioService"] = service.clone();
                }
                let details = if let Some(value) = cache
                    .as_ref()
                    .and_then(|c| c.trip_details.get(trip_id))
                    .or_else(|| self.trip_details.get(trip_id))
                {
                    value.clone()
                } else {
                    let value = self.db.prepare_cached("SELECT t.service_id,t.direction_id,d.headsign,d.short_name FROM trips t LEFT JOIN trip_details d ON d.trip_id=t.trip_id WHERE t.trip_id=?")?
                    .query_row([trip_id], |r| Ok(json!({"service":r.get::<_,String>(0)?,"direction":r.get::<_,Option<String>>(1)?,
                        "headsign":r.get::<_,Option<String>>(2)?,"shortName":r.get::<_,Option<String>>(3)?}))).optional()?.unwrap_or(Value::Null);
                    if let Some(cache) = cache.as_mut() {
                        cache.insert_trip_details(trip_id, &value);
                    }
                    // Trip descriptions are immutable City data, like route
                    // metadata; keep a bounded City-wide copy.
                    if self.trip_details.len() >= 65_536 {
                        self.trip_details.clear();
                    }
                    self.trip_details.insert(trip_id.clone(), value.clone());
                    value
                };
                v["serviceId"] = details["service"].clone();
                v["serviceDate"] = json!(
                    t.trip_service_dates
                        .get(trip as usize)
                        .filter(|s| !s.is_empty())
                        .map(String::as_str)
                        .unwrap_or(&t.key[..10])
                );
                v["directionId"] = details["direction"].clone();
                v["headsign"] = details["headsign"].clone();
                v["tripShortName"] = details["shortName"].clone();
                let board = leg.board_sequence.ok_or("Missing board sequence")?;
                let alight = leg.alight_sequence.ok_or("Missing alight sequence")?;
                let (ride_trip, ride_board, ride_alight, span) = t.links.ride(trip, board, alight);
                let (calls, first, last) =
                    t.kernel
                        .ride_leg_calls(ride_trip, ride_board, ride_alight, span)?;
                // Source timing limitations, flagged exactly as Node flags them.
                let gaps = t
                    .kernel
                    .ride_bridged_gaps(ride_trip, ride_board, ride_alight);
                if gaps > 0 {
                    v["bridgedUntimedGapCount"] = json!(gaps);
                }
                if leg.arrival == leg.departure && leg.from_stop != leg.to_stop {
                    v["sourceEqualTime"] = json!(true);
                }
                if !self.select_public_choices {
                    v["stopIds"] = Value::Array(
                        calls[first..=last]
                            .iter()
                            .map(|c| json!(t.stop_ids[c.stop as usize]))
                            .collect(),
                    );
                    v["stopCount"] = json!(last - first);
                }
                if t.realtime_trips.binary_search(&trip).is_ok() {
                    v["realtimeTrip"] = json!(true);
                }
                if let Some(alerts) = &t.alerts {
                    let stops: Vec<_> = calls[first..=last].iter().map(|c| c.stop).collect();
                    let ride = alerts.for_ride(trip, &stops, leg.departure, leg.arrival);
                    if !ride.is_empty() {
                        v["alerts"] = Value::Array(ride);
                    }
                }
                if !self.omit_intermediate_stops {
                    v["intermediateStops"] = Value::Array(calls[first + 1..last].iter().map(|c| {
                    let id = &t.stop_ids[c.stop as usize];
                    let stop = self.stop(id)?;
                    Ok(json!({"stopId":id,"name":stop.name,"coordinate":[stop.lon,stop.lat],
                        "arrival":c.arrival,"departure":c.departure}))
                }).collect::<Result<Vec<Value>>>()?);
                }
                if geometry {
                    let trip_coordinates =
                        self.stop_coordinates(&t.stop_ids, calls.iter().map(|c| c.stop))?;
                    let trip_id = trip_id.clone();
                    let (selected, distance, source) =
                        self.ride_line(&trip_id, &trip_coordinates, first, last)?;
                    if let Some(distance) = distance {
                        v["distanceMeters"] = json!(distance);
                    }
                    if !self.omit_leg_lines {
                        v["coordinates"] = json!(selected);
                    }
                    v["geometrySource"] = json!(source);
                }
            } else {
                let paths = match cache.as_deref() {
                    Some(cache) if !cache.paths.is_empty() => WalkPaths::Ahead(&cache.paths),
                    _ => WalkPaths::Search,
                };
                let evidence =
                    self.walk_evidence(leg, [origin, destination], access, opt, geometry, paths)?;
                if let Value::Object(evidence) = evidence {
                    v.as_object_mut().unwrap().extend(evidence);
                }
            }
            leg_clocks(v, leg);
            if let (Some(rides), Some(key)) =
                (cache.as_mut().and_then(|c| c.rides.as_mut()), shared)
            {
                *v = rides.keep(key, v.take());
                continue;
            }
            if let (Some(cache), Some(key)) = (cache.as_deref_mut(), key) {
                // A parking cache saves and returns the light leg.
                cache.park_leg(v);
                cache.insert(key, v);
            }
        }
        value["legs"] = Value::Array(values);
        value["departureMinutes"] = json!(journey.departure / 60.);
        value["arrivalMinutes"] = json!(journey.arrival / 60.);
        value["durationMinutes"] = json!((journey.arrival - journey.departure) / 60.);
        value["walkMinutes"] = json!(journey.walking_seconds / 60.);
        value["rideMinutes"] = json!(journey.ride_seconds / 60.);
        value["waitMinutes"] = json!(journey.waiting_seconds / 60.);
        value["transfers"] = json!(journey.boardings.saturating_sub(1));
        self.annotate_station_walks(&mut value, [origin, destination])?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parking_restores_display_fields_exactly() {
        let journey = json!({"status":"ready","departureMinutes":480.,"legs":[
            {"kind":"walk","durationMinutes":2.,"coordinates":[[0.,0.],[1.,1.]],
                "from":{"coordinate":[0.,0.]},"to":{"stopId":"A","name":"A"},
                "accessCost":{"seconds":5},"endpointConnector":{"coordinates":[[0.,0.],[0.,1.]]}},
            {"kind":"ride","routeId":"R","tripId":"T","stopIds":["A","B","C"],
                "coordinates":[[1.,1.],[2.,2.]],"intermediateStops":[{"stopId":"B"}],
                "from":{"stopId":"A"},"to":{"stopId":"C"}}]});
        let mut cache = MatrixMaterializationCache::parking();
        let mut parked = journey.clone();
        cache.park(&mut parked);
        for leg in parked["legs"].as_array().unwrap() {
            assert!(leg[PARKED_MARKER].is_u64());
            for field in PARKED_FIELDS {
                assert!(leg.get(field).is_none());
            }
        }
        // Ranking fields stay in place.
        assert_eq!(parked["legs"][1]["stopIds"], journey["legs"][1]["stopIds"]);
        assert_eq!(parked["legs"][0]["durationMinutes"], 2.);
        // Copies share the parked fields; parking a copy again keeps them.
        let mut copy = parked.clone();
        cache.park(&mut copy);
        cache.unpark(&mut copy);
        assert_eq!(copy, journey);
        let mut blocked = json!({"status":"blocked"});
        cache.park(&mut blocked);
        cache.unpark(&mut blocked);
        assert_eq!(blocked, json!({"status":"blocked"}));
        let mut ordinary = journey.clone();
        MatrixMaterializationCache::default().park(&mut ordinary);
        assert_eq!(ordinary, journey);
    }

    #[test]
    fn matrix_evidence_keeps_endpoints_and_run_clocks_separate() {
        let candidate = || Candidates {
            stops: vec![],
            seconds: vec![],
            terminal_transfers: false,
            evidence: None,
        };
        let (origin, a, b) = (candidate(), candidate(), candidate());
        let mut leg = TimetableMatrixLeg {
            in_seat_seconds: None,
            kind: "walk".into(),
            from_stop: None,
            to_stop: None,
            trip: None,
            board_sequence: None,
            alight_sequence: None,
            departure: 0.,
            arrival: 60.,
        };
        assert_ne!(
            MatrixMaterializationCache::key(&leg, [&origin, &a]),
            MatrixMaterializationCache::key(&leg, [&origin, &b])
        );
        leg.from_stop = Some(1);
        leg.to_stop = Some(2);
        leg.trip = Some(3);
        leg.board_sequence = Some(1.);
        leg.alight_sequence = Some(2.);
        let key = MatrixMaterializationCache::key(&leg, [&origin, &a]);
        leg.departure = 120.;
        leg.arrival = 210.;
        assert_eq!(key, MatrixMaterializationCache::key(&leg, [&origin, &a]));
        let mut evidence = json!({"coordinates":[[1.,2.],[3.,4.]],"departure":0.,"arrival":60.});
        leg_clocks(&mut evidence, &leg);
        assert_eq!(evidence["departure"], 120.);
        assert_eq!(evidence["arrival"], 210.);
        assert_eq!(evidence["durationMinutes"], 1.5);
        assert_eq!(evidence["coordinates"], json!([[1., 2.], [3., 4.]]));
    }

    #[test]
    fn matrix_evidence_is_bounded_and_does_not_survive_requests() {
        let mut cache = MatrixMaterializationCache::default();
        for i in 0..5000 {
            cache.insert(
                LegKey::Ride(i, None, None, 0, 0, None),
                &json!({"source":"GTFS"}),
            );
        }
        assert_eq!(cache.entries.len(), 4096);
        assert!(cache.bytes <= 16 * 1024 * 1024);
        let empty = MatrixMaterializationCache::default();
        assert!(empty.entries.is_empty());
        let mut cache = MatrixMaterializationCache::default();
        cache.insert(
            LegKey::Ride(0, None, None, 0, 0, None),
            &json!("x".repeat(16 * 1024 * 1024)),
        );
        assert!(cache.entries.is_empty());
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn matrix_metadata_and_legs_share_one_budget_without_duplicate_charges() {
        let mut cache = MatrixMaterializationCache::default();
        let details = json!({"headsign":"Downtown"});
        cache.insert_trip_details("trip", &details);
        let metadata_bytes = cache.bytes;
        cache.insert_trip_details("trip", &details);
        assert_eq!(cache.bytes, metadata_bytes);
        cache.insert(LegKey::Ride(0, None, None, 0, 0, None), &Value::Null);
        let both_bytes = cache.bytes;
        cache.insert(LegKey::Ride(0, None, None, 0, 0, None), &Value::Null);
        assert_eq!(cache.bytes, both_bytes);
        assert!(both_bytes > metadata_bytes);
        // Neither store can bypass the budget consumed by the other.
        let oversized = json!("x".repeat(MatrixMaterializationCache::MAX_BYTES - both_bytes));
        cache.insert_trip_details("large", &oversized);
        cache.insert(LegKey::Ride(1, None, None, 0, 0, None), &oversized);
        assert_eq!(cache.trip_details.len(), 1);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.bytes, both_bytes);
    }

    fn shape() -> CompiledShape {
        CompiledShape::new(ShapeGeometry::new(vec![-77.0, 38.0, -77.001, 38.001]).unwrap())
    }

    #[test]
    fn shape_retention_is_bounded_and_recent_use_survives_eviction() {
        let mut cache = ShapeCache {
            maximum_entries: 2,
            ..ShapeCache::default()
        };
        cache.put("a".into(), shape());
        cache.put("b".into(), shape());
        let mut a = cache.take("a").unwrap();
        let points = a.geometry.leg_polyline(0, 1, None, None).unwrap().0;
        let stops = points.clone();
        assert_eq!(a.align(&stops).unwrap(), vec![0, 1]);
        cache.put("a".into(), a);
        cache.put("c".into(), shape());
        assert!(cache.take("b").is_none());
        assert_eq!(
            cache
                .take("a")
                .unwrap()
                .geometry
                .leg_polyline(0, 1, None, None)
                .unwrap()
                .0,
            points
        );
        assert!(cache.take("c").is_some());
        assert_eq!(cache.bytes, 0);

        cache.maximum_bytes = 1;
        cache.put("too-large".into(), shape());
        assert!(cache.entries.is_empty());
        assert_eq!(cache.bytes, 0);
        cache.maximum_bytes = 32 * 1024 * 1024;
        cache.put("first".into(), shape());
        cache.maximum_bytes = cache.bytes;
        cache.put("other".into(), shape());
        assert!(cache.entries.len() <= 1);
        assert!(cache.bytes <= cache.maximum_bytes);
    }

    #[test]
    fn alignment_reuse_is_exact_bounded_and_accounted() {
        let mut cached = shape();
        let original = [[-77.0, 38.0], [-77.001, 38.001]];
        let before = cached.estimated_bytes();
        assert_eq!(cached.align(&original).unwrap(), vec![0, 1]);
        let after = cached.estimated_bytes();
        assert!(after > before);
        assert_eq!(cached.align(&original).unwrap(), vec![0, 1]);
        assert_eq!(cached.alignments.len(), 1);
        assert_eq!(cached.estimated_bytes(), after);
        for i in 0..12 {
            let stops = [[-77.0 + f64::from(i) * 1e-6, 38.0], [-77.001, 38.001]];
            let expected = shape()
                .geometry
                .align_stops(stops.into_iter().flatten().collect())
                .unwrap();
            assert_eq!(cached.align(&stops).unwrap(), expected);
        }
        assert_eq!(cached.alignments.len(), 8);
        // A realtime skipped call changes the full sequence and cannot reuse
        // an alignment belonging to the scheduled trip.
        let skipped = [original[1]];
        assert!(cached.align(&skipped).unwrap().is_empty());
        assert_eq!(cached.align(&original).unwrap(), vec![0, 1]);
    }
}
