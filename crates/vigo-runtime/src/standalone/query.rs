use super::shared_legs::{DEFERRED_SHARED_LEGS, DeferredSharedLegs, SharedLegsContext};
use super::{City, Result, capabilities, fail, flag, number};
use crate::*;
use serde_json::{Value, json};
use std::rc::Rc;
use std::time::Instant;

pub(super) fn matrix_pair_count(origins: usize, destinations: usize) -> Result<usize> {
    let pairs = origins.saturating_mul(destinations);
    if !(1..=MAXIMUM_MATRIX_PAIRS).contains(&pairs) {
        return fail(format!(
            "Matrix must contain 1..{MAXIMUM_MATRIX_PAIRS} pairs"
        ));
    }
    Ok(pairs)
}

#[derive(Clone)]
pub(crate) struct Point {
    pub coordinate: [f64; 2],
    pub stop: Option<String>,
}
/// Request-local inputs for repeated departure times. Endpoint access and
/// direct walking do not depend on the sampled timetable realization.
pub(super) struct SampleMatrix {
    input: TimetableMatrixQueryInput,
    walk_seconds: Vec<f64>,
    exact: Vec<bool>,
    pub cells: Vec<usize>,
    pub width: usize,
}
pub(crate) struct Candidates {
    pub stops: Vec<u32>,
    pub seconds: Vec<f64>,
    pub terminal_transfers: bool,
    // Native evidence is consumed directly by walking materialization. Batch
    // endpoints are unique before this object is built; no shared allocation
    // or intermediate JSON tree is needed.
    pub evidence: Option<EndpointRoleResult>,
}
impl Candidates {
    fn diagnostics(&self, point: &Point, full: bool) -> Result<Value> {
        let Some(evidence) = &self.evidence else {
            return Ok(json!({"stopId":point.stop,"exactStopAccess":true}));
        };
        if full {
            return Ok(serde_json::to_value(evidence)?);
        }
        // What public summaries and profiles read: candidates and timings.
        Ok(
            json!({"memberIndices":evidence.member_indices,"cacheHit":evidence.cache_hit,
            "cchAccelerated":evidence.cch_accelerated,"queryNs":evidence.query_ns,
            "accessReductionNs":evidence.access_reduction_ns,"snapNs":evidence.snap_ns,
            "searchNs":evidence.search_ns}),
        )
    }
}
#[derive(Clone)]
pub(crate) struct Options {
    pub time: f64,
    pub start: f64,
    pub end: f64,
    pub arrive: bool,
    pub walk_m: f64,
    pub street_m: f64,
    pub max_boardings: Option<u32>,
    pub disable_cache: bool,
    pub walk_speed: Option<f64>,
}
impl Options {
    /// These options for a search at window minute `minute`, `horizon`
    /// seconds long.
    pub(super) fn at_minute(&self, minute: f64, horizon: f64) -> Self {
        Self {
            time: minute * 60.,
            start: minute * 60.,
            end: minute * 60. + horizon,
            ..*self
        }
    }
    pub fn parse(q: &Value) -> Result<Self> {
        // A validated arrival request may be rebased onto an earlier service
        // date. The largest supported horizon, reserve and window fit here.
        Self::parse_limited(
            q,
            if q["mode"] == "walk" {
                f64::from(u32::MAX)
            } else {
                5759.
            },
        )
    }
    pub(super) fn parse_limited(q: &Value, maximum_minutes: f64) -> Result<Self> {
        let time = if let Some(s) = q["time"].as_str() {
            let pieces: Vec<_> = s.split(':').collect();
            if !(2..=3).contains(&pieces.len()) {
                return fail("time must be HH:MM or HH:MM:SS");
            }
            let hour: u32 = pieces[0].parse()?;
            let minute: u32 = pieces[1].parse()?;
            let second: u32 = if pieces.len() == 3 {
                pieces[2].parse()?
            } else {
                0
            };
            if f64::from(hour) > (maximum_minutes / 60.).floor() || minute > 59 || second > 59 {
                return fail("Invalid time");
            }
            f64::from(hour * 3600 + minute * 60 + second)
        } else if q.get("timeMinutes").is_some() {
            number(q, "timeMinutes", 0., 0., maximum_minutes)? * 60.
        } else if q["time"].is_number() {
            number(q, "time", 0., 0., maximum_minutes)? * 60.
        } else {
            return fail("time (HH:MM) or timeMinutes is required");
        };
        let arrive = match q["timePreference"].as_str().unwrap_or("depart_at") {
            "depart_at" | "depart" => false,
            "arrive_by" | "arrive" => true,
            _ => return fail("timePreference must be depart_at or arrive_by"),
        };
        let horizon = number(q, "horizonMinutes", 480., 1., 2880.)? * 60.;
        let max_boardings = match q.get("maxTransfers") {
            None => None,
            Some(v) => {
                let n = v
                    .as_u64()
                    .filter(|&n| n <= 31)
                    .ok_or("maxTransfers must be an integer 0..31")?;
                Some(n as u32 + 1)
            }
        };
        Ok(Self {
            time,
            start: if arrive {
                (time - horizon).max(0.)
            } else {
                time
            },
            end: if arrive { time } else { time + horizon },
            arrive,
            walk_m: number(q, "maxWalkKm", 1.2, 0., 100.)? * 1000.,
            street_m: number(q, "maxStreetKm", 50., 0.05, 1000.)? * 1000.,
            max_boardings,
            disable_cache: flag(q, "disableCache", false)?,
            walk_speed: q
                .get("walkSpeedKph")
                .map(|_| number(q, "walkSpeedKph", 4.8, 1., 8.))
                .transpose()?,
        })
    }
}
/// Whether a scheduled arrive-by request can find its answer among journeys
/// that leave on the requested date. It then asks for the journey that leaves
/// last, or for those worth choosing between, which leave little earlier.
fn may_leave_on_the_day(command: &str, query: &Value) -> bool {
    let tradeoffs = query["windowChoices"] == "tradeoffs";
    command == "route"
        && query["mode"].as_str().unwrap_or("transit") == "transit"
        && !uses_live_snapshot(command, query)
        && [
            "realtimeSnapshot",
            "alternatives",
            "sharedLegs",
            "windowMinutes",
            "departureWindowMinutes",
            "windowChoices",
            "journeyPolicy",
            "scenario",
            "flex",
            "waypoints",
            "via",
        ]
        .iter()
        .all(|key| {
            let weighed = ["sharedLegs", "windowMinutes", "windowChoices"].contains(key);
            query.get(*key).is_none() || tradeoffs && weighed
        })
}
/// Journeys of a Matrix whose walk paths are searched ahead together. Each
/// window's paths are dropped before the next is searched, which bounds them.
const WALK_PATHS_AHEAD_JOURNEYS: usize = 1024;
/// Rows of walking Matrix journeys built per task on the endpoint pool.
const WALK_JOURNEY_ROWS_PER_TASK: usize = 32;

impl City {
    pub(super) fn direct_walk_limit(&self, q: &Value, opt: &Options) -> Result<f64> {
        // Explicit Walk is bounded by street distance, not the transit scan
        // horizon or the transit endpoint walking allowance.
        if q["mode"] == "walk" {
            return Ok(opt.street_m);
        }
        let allow_long_walk = flag(q, "allowLongWalk", true)?;
        let distance = if allow_long_walk {
            opt.street_m
        } else {
            opt.walk_m
        };
        Ok(distance
            .min((opt.end - opt.start) / 3600. * opt.walk_speed.unwrap_or(self.speed) * 1000.))
    }
    pub fn execute_public(&mut self, command: &str, request: &Value) -> Result<Value> {
        self.execute_output(command, request, false)
    }
    pub fn execute_detailed(&mut self, command: &str, request: &Value) -> Result<Value> {
        self.execute_output(command, request, true)
    }
    /// The public Result. The journeys of a Matrix may come beside it, written
    /// out already; it then lacks them.
    pub(crate) fn execute_written(
        &mut self,
        command: &str,
        request: &Value,
    ) -> Result<(Value, Option<crate::presentation::WrittenJourneys>)> {
        self.write_matrix_journeys = command == "matrix";
        let result = self.execute_output(command, request, false);
        self.write_matrix_journeys = false;
        let journeys = self.written_journeys.take();
        Ok((result?, journeys))
    }
    fn execute_output(&mut self, command: &str, request: &Value, detailed: bool) -> Result<Value> {
        if request.get("monteCarlo").is_some() {
            let result = self.monte_carlo(command, request, detailed);
            if let Ok(output) = &result {
                super::memory::record_output(command, &Value::Null, output);
            }
            super::release_memory_later();
            return result;
        }
        if request.get("allDay").is_some() {
            if !matches!(command, "reach" | "isochrone") {
                return fail("allDay applies only to Reach");
            }
            let result = self.reach_all_day(request, detailed);
            if let Ok(output) = &result {
                super::memory::record_output(command, &Value::Null, output);
            }
            super::release_memory_later();
            return result;
        }
        let now = super::clock::depart_now(self, request)?;
        let request = now.as_ref().unwrap_or(request);
        crate::presentation::validate(request)?;
        if !detailed && command != "matrix" && request["arrayEncoding"] == "base64" {
            return fail("arrayEncoding base64 is available with detailed output");
        }
        if command == "matrix"
            && let Some(encoding) = request.get("arrayEncoding")
        {
            if encoding != "json" && encoding != "base64" {
                return fail("Matrix arrayEncoding must be json or base64");
            }
            if encoding == "base64" && detailed {
                return fail("Matrix arrayEncoding base64 requires public output");
            }
        }
        let mut query = std::borrow::Cow::Borrowed(request);
        if crate::presentation::names_stops(request) {
            crate::presentation::normalize_points(query.to_mut())?;
        }
        // Coordinates and stopId requests already use the engine's form. In
        // particular, a large public Matrix need not clone its endpoint arrays.
        if command != "route" && request.get("includeIntermediateStops").is_some() {
            return fail("includeIntermediateStops applies only to Route");
        }
        for key in [
            "diagnostics",
            "includeLimitations",
            "includeGeometry",
            "includeIntermediateStops",
        ] {
            if (key != "includeGeometry" || command != "matrix") && request.get(key).is_some() {
                query.to_mut().as_object_mut().unwrap().remove(key);
            }
        }
        if command == "compare" && request["before"]["schema"].is_string() {
            return Ok(crate::presentation::compare(
                &request["before"],
                &request["after"],
            )?);
        }
        // A reverse search can start on the preceding civil date. Use a
        // nonnegative internal clock, and expose its date alongside the times.
        let clock_options = if matches!(command, "route" | "matrix" | "reach" | "isochrone") {
            Some(Options::parse_limited(&query, 4319.)?)
        } else if command == "native" && query["operation"] == "timetable.prepare" {
            Some(Options::parse(&query)?)
        } else {
            None
        };
        let mut clock_date = None;
        let mut preceding = None;
        if let Some(opt) = clock_options.filter(|opt| opt.arrive) {
            if may_leave_on_the_day(command, &query) {
                let mut earlier = query.as_ref().clone();
                preceding = self
                    .shift_early_arrival(command, &mut earlier, &opt)?
                    .map(|date| (date, earlier));
            } else {
                clock_date = self.shift_early_arrival(command, query.to_mut(), &opt)?;
            }
        }
        let previous_preparations = self.timetable_preparations;
        let previous_evictions = self.timetable_cache.evictions;
        let previous_networks = (self.bike.is_some(), self.drive.is_some());
        // Realtime updates without a startDate still describe the requested
        // date when the search clock starts on the preceding one.
        self.query_start_date = clock_date
            .as_ref()
            .and(request["serviceDate"].as_str())
            .map(str::to_owned);
        self.full_access_evidence = detailed || request["diagnostics"] == "trace";
        self.indexed_matrix_journeys = detailed;
        // Flex and arrival reserves adjust the matrix after the search.
        // Traces and detailed callers retain native clock and minute arrays.
        self.public_matrix_encoding = (command == "matrix"
            && !self.full_access_evidence
            && request.get("arrivalBufferMinutes").is_none()
            && request.get("flex").is_none())
        .then_some(if request["arrayEncoding"] == "base64" {
            vigo_model::MatrixArrayEncoding::Base64
        } else {
            vigo_model::MatrixArrayEncoding::Json
        });
        self.share_matrix_rides = self.write_matrix_journeys
            && self.public_matrix_encoding.is_some()
            && request["includeJourneys"] == true;
        self.profile_point_search =
            matches!(request["diagnostics"].as_str(), Some("profile" | "trace"));
        self.select_public_choices = command == "route"
            && !self.full_access_evidence
            && query["alternatives"].as_u64().is_some_and(|n| n > 0)
            && [
                "scenario",
                "flex",
                "journeyPolicy",
                "via",
                "waypoints",
                "windowMinutes",
                "departureWindowMinutes",
                "windowChoices",
                "expandedWalkKm",
                "includeEarliestTransit",
            ]
            .iter()
            .all(|key| query.get(*key).is_none());
        // Shared-service substitutions compare the actual ride paths. Policy,
        // scenario and Flex requests can issue their own nested queries.
        self.omit_leg_lines = command == "route"
            && !self.full_access_evidence
            && request["includeGeometry"] == false
            && request["sharedLegs"] != true
            && ["journeyPolicy", "scenario", "flex", "waypoints", "via"]
                .iter()
                .all(|key| request.get(*key).is_none());
        // Ordinary single journeys do not need to construct a call list
        // that the client excludes. Multi-choice selection needs the full
        // identity until the shared projection has decided the ordering,
        // except where a search has already told the choices apart.
        self.unwanted_intermediate_stops = command == "route"
            && request["includeIntermediateStops"] == false
            && request["sharedLegs"] != true
            && !self.full_access_evidence;
        self.omit_intermediate_stops = self.unwanted_intermediate_stops
            && [
                "alternatives",
                "sharedLegs",
                "windowMinutes",
                "departureWindowMinutes",
                "journeyPolicy",
                "scenario",
                "flex",
                "waypoints",
                "via",
            ]
            .iter()
            .all(|key| request.get(*key).is_none());
        // Composed routes clone their options for wider walks, probes and
        // window samples. Keep one immutable feed for these subqueries. The
        // key stays present for validation and mode selection. Projection
        // and stream retention still see the original, complete request.
        if command == "route"
            && query["realtimeSnapshot"].is_object()
            && (super::window::requested(&query) || query.get("windowMinutes").is_some())
        {
            self.query_inline = Some(std::sync::Arc::new(
                query.to_mut()["realtimeSnapshot"].take(),
            ));
        }
        let started = Instant::now();
        self.ride_on_the_day = preceding.is_some();
        let mut execution = self.execute(command, &query);
        self.ride_on_the_day = false;
        // The latest departure wins an arrive-by search. A journey that leaves
        // on the requested date therefore beats every one that left before
        // midnight, and only a search that finds none needs the preceding
        // date, whose timetable holds a whole day of service more.
        // A composed request can offer rides beside a walk that wins, and
        // those too can leave the evening before, unless the ride it reports
        // leaves on the date: that is the last one within the walking limit,
        // and a longer walk only finds later ones. Journeys to choose between
        // tell the earliest that one of them could leave.
        let composed = ["expandedWalkKm", "includeEarliestTransit"]
            .iter()
            .any(|key| request.get(*key).is_some());
        let settled = |raw: &Value| {
            if request["windowChoices"] == "tradeoffs" {
                let earliest = raw["window"]["earliestWorthMinutes"].as_f64();
                return raw["status"] == "ready" && earliest.is_some_and(|m| m >= 0.);
            }
            // Another date brings no stop into reach.
            if !composed && raw["status"] == "blocked" && raw["reason"] == "no_access" {
                return true;
            }
            raw["status"] == "ready"
                && raw["departureMinutes"].as_f64().is_some_and(|m| m >= 0.)
                && (!composed
                    || raw["mode"] == "transit"
                    || raw["earliestTransit"]["departMinutes"]
                        .as_f64()
                        .is_some_and(|m| m >= 0.))
        };
        if let Some((date, mut earlier)) = preceding
            && !execution.as_ref().is_ok_and(settled)
        {
            if let Some(limit) = earlier.get_mut("deadlineMs")
                && let Some(ms) = limit.as_u64()
            {
                *limit = json!(
                    ms.saturating_sub(started.elapsed().as_millis() as u64)
                        .max(1)
                );
            }
            execution = self.execute(command, &earlier);
            clock_date = Some(date);
        }
        self.query_inline = None;
        self.query_inline_key = None;
        self.omit_intermediate_stops = false;
        self.unwanted_intermediate_stops = false;
        self.omit_leg_lines = false;
        self.select_public_choices = false;
        self.profile_point_search = false;
        self.query_start_date = None;
        self.full_access_evidence = false;
        self.indexed_matrix_journeys = false;
        self.public_matrix_encoding = None;
        self.share_matrix_rides = false;
        let release_memory = previous_preparations != self.timetable_preparations
            || previous_evictions != self.timetable_cache.evictions
            || previous_networks != (self.bike.is_some(), self.drive.is_some())
            || matches!(command, "reach" | "isochrone" | "matrix");
        let mut raw = match execution {
            Ok(raw) => raw,
            Err(error) => {
                if release_memory {
                    super::release_memory_later();
                }
                return Err(error);
            }
        };
        if matches!(command, "route" | "matrix" | "reach" | "isochrone")
            && matches!(request["diagnostics"].as_str(), Some("profile" | "trace"))
        {
            raw["timing"]["timetableActivationMs"] = json!(self.timetable_activation_ms);
            if !self.timetable_preparation_profile.is_null() {
                raw["timing"]["timetablePreparation"] = self.timetable_preparation_profile.clone();
            }
        }
        if let Some(date) = clock_date {
            raw["clockDate"] = json!(date);
        }
        if request["includeLimitations"] == true {
            raw["warnings"] = self.metadata["routingLimitations"].clone();
        }
        if matches!(command, "route" | "matrix") {
            raw["timeZone"] = json!(self.zones.name().unwrap_or("UTC"));
            raw["walkingAccessPermission"] =
                self.manifest["streetStore"]["terminalAccess"]["model"]
                    .as_str()
                    .map_or(json!("public"), |model| json!(model));
        }
        if matches!(command, "route" | "matrix" | "reach" | "isochrone") {
            raw["queryFingerprint"] = json!(crate::presentation::query_fingerprint(
                command,
                request,
                &self.manifest["revisionId"],
                &raw
            ));
            if detailed || request["diagnostics"] == "trace" {
                raw["assumptionsFingerprint"] = json!(crate::presentation::comparison_fingerprint(
                    command,
                    request,
                    &self.manifest["revisionId"]
                ));
            }
        }
        if detailed {
            let mut result = json!({"schema":"vigo.stream.detail.v1","status":"ok"});
            result["trace"] = raw;
            super::memory::record_output(command, &Value::Null, &result);
            if release_memory {
                super::release_memory_later();
            }
            return Ok(result);
        }
        // The trace is an owned result, not a second tree to retain beside
        // it. Project its public fields first, then move the raw tree once.
        let trace = request["diagnostics"] == "trace"
            && matches!(command, "route" | "matrix" | "reach" | "isochrone");
        let mut projection_request;
        let projection = if trace {
            projection_request = request.clone();
            projection_request["diagnostics"] = json!("profile");
            &projection_request
        } else {
            request
        };
        let (mut result, retained) = if trace {
            (
                crate::presentation::format(command, projection, &raw),
                Some(raw),
            )
        } else {
            // Move the raw tree's geometry into the public result; account for
            // both trees as they existed at formatting time.
            let raw_bytes =
                super::memory::output_accounting().then(|| super::memory::Heap::heap_bytes(&raw));
            let (result, journeys) = crate::presentation::format_written(command, projection, raw);
            self.written_journeys = journeys;
            if let Some(raw_bytes) = raw_bytes {
                super::memory::record_output_bytes(command, raw_bytes, &result);
            }
            (result, None)
        };
        if !self.metadata["accessibility"].is_null() {
            result["accessibility"] = self.metadata["accessibility"].clone();
        }
        if let Some(raw) = retained {
            result["trace"] = raw;
            super::memory::record_output(command, &Value::Null, &result);
        }
        if release_memory {
            super::release_memory_later();
        }
        Ok(result)
    }
    fn shift_early_arrival(
        &self,
        command: &str,
        query: &mut Value,
        opt: &Options,
    ) -> Result<Option<String>> {
        use chrono::NaiveDate;
        // Transit Reach looks back by its cutoff. Bicycle Reach uses the same
        // default clock horizon as point Route/Matrix: a cutoff filters the
        // preferred route, and must not select a different, faster route by
        // removing a cheaper departure on the preceding date.
        let reach = matches!(command, "reach" | "isochrone");
        if reach
            && !matches!(
                query["mode"].as_str().unwrap_or("transit"),
                "transit" | "bike"
            )
        {
            return Ok(None);
        }
        let horizon = if query["mode"] == "walk" && !reach {
            opt.street_m / opt.walk_speed.unwrap_or(self.speed)
                * 3.6
                * (query["via"].as_array().map_or(0, Vec::len) + 1) as f64
        } else if reach && query["mode"] != "bike" {
            query["cutoffsMinutes"].as_array().map_or(60., |cutoffs| {
                cutoffs.iter().filter_map(Value::as_f64).fold(0., f64::max)
            }) * 60.
        } else {
            number(query, "horizonMinutes", 480., 1., 2880.)? * 60.
        };
        let planner = query["journeyPolicy"] == "alternatives-v1";
        let horizon = if planner && !flag(query, "requireTransitRide", false)? {
            let meters = if flag(query, "allowLongWalk", false)? {
                opt.street_m
            } else {
                opt.walk_m.min(opt.street_m)
            };
            horizon.max(meters / opt.walk_speed.unwrap_or(self.speed) * 3.6)
        } else {
            horizon
        };
        let reserve = number(query, "arrivalBufferMinutes", 0., 0., 120.)? * 60.;
        let window = if planner {
            15. * 60.
        } else {
            number(query, "windowMinutes", 0., 0., 240.)? * 60.
        };
        if opt.time >= horizon + reserve + window {
            return Ok(None);
        }
        if !query["serviceDate"].is_string() {
            return Ok(None);
        }
        let mut date = Self::validated_service_date(query)?;
        let zone = self.zones.clock()?;
        let epoch = |day: NaiveDate| super::calendar::service_epoch(zone, day);
        let initial = epoch(date)?;
        let mut time = opt.time;
        while time < horizon + reserve + window {
            date = date
                .pred_opt()
                .ok_or("Arrival search precedes supported dates")?;
            time = opt.time + (initial - epoch(date)?) as f64;
        }
        let object = query.as_object_mut().unwrap();
        object.remove("time");
        object.remove("serviceDay");
        object.insert("timeMinutes".into(), json!(time / 60.));
        object.insert("serviceDate".into(), json!(date.to_string()));
        // Planned fixed-service clocks belong to the requested date, just as
        // its zone hours do. Rebase them with the internal arrival clock.
        if let Some(services) = query
            .get_mut("scenario")
            .and_then(|s| s.get_mut("services"))
            .and_then(Value::as_array_mut)
        {
            let offset = time - opt.time;
            for service in services {
                if service["scheduleMode"] == "preserve-trips" {
                    if let Some(trips) = service["scheduledTrips"].as_array_mut() {
                        for trip in trips {
                            if let Some(t) = trip["departureSeconds"].as_f64() {
                                trip["departureSeconds"] = json!(t + offset);
                            }
                        }
                    }
                } else {
                    service["startMinutes"] =
                        json!(service["startMinutes"].as_f64().unwrap_or(300.) + offset / 60.);
                    service["endMinutes"] =
                        json!(service["endMinutes"].as_f64().unwrap_or(1500.) + offset / 60.);
                }
            }
        }
        Ok(Some(date.to_string()))
    }
    pub(super) fn validate_wheelchair_request(&self, request: &Value) -> Result<()> {
        if request.get("wheelchair").is_some_and(|v| !v.is_boolean()) {
            return fail("wheelchair must be boolean");
        }
        let active = self.metadata["accessibility"]["profile"] == "wheelchair-strict-v1";
        if request["wheelchair"] == true && !active {
            return fail("Wheelchair routing requires a City built with --wheelchair");
        }
        if active {
            if request
                .get("scenario")
                .is_some_and(|value| !value.is_null())
            {
                return fail(
                    "Wheelchair routing requires a prepared City; query-time scenario accessibility is not modeled",
                );
            }
            if request["wheelchair"] == false {
                return fail("This wheelchair City cannot provide unrestricted routes");
            }
            if request["mode"] == "drive" || request["mode"] == "bike" {
                return fail("Wheelchair routing supports transit and walk");
            }
            if request
                .get("routingDataMode")
                .or_else(|| request.get("dataMode"))
                .is_some_and(|mode| mode != "scheduled")
            {
                return fail(
                    "Wheelchair routing currently requires scheduled service; live accessibility changes are not modeled",
                );
            }
        }
        Ok(())
    }
    pub fn execute(&mut self, command: &str, request: &Value) -> Result<Value> {
        if !request.is_object() {
            return fail("Request must be a JSON object");
        }
        validate_request(command, request, self.polling_enabled, self.live.is_some())?;
        self.validate_wheelchair_request(request)?;
        let started = Instant::now();
        // A request may bound its own computation; the searches that can run
        // long poll it and abandon the request, keeping this process.
        let deadline = request
            .get("deadlineMs")
            .map(|v| {
                v.as_u64()
                    .filter(|ms| (1..=3_600_000).contains(ms))
                    .ok_or("deadlineMs must be an integer from 1 to 3600000")
            })
            .transpose()?;
        let _deadline = crate::deadline::Guard;
        crate::deadline::set(started, deadline.map(std::time::Duration::from_millis));
        if matches!(command, "route" | "matrix" | "reach" | "isochrone")
            && request["mode"] != "drive"
            && request["mode"] != "bike"
        {
            if command == "route" && request["mode"] != "walk" {
                // A direct transit OD activates the timetable and pedestrian
                // hierarchy together after validating the points and feed.
                if super::window::requested(request)
                    || [
                        "scenario",
                        "flex",
                        "journeyPolicy",
                        "via",
                        "waypoints",
                        "windowMinutes",
                    ]
                    .iter()
                    .any(|k| request.get(*k).is_some())
                {
                    self.ensure_route_streets(request)?;
                }
            } else {
                self.ensure_pedestrian_hierarchy()?;
            }
        }
        self.timetable_activation_ms = 0.;
        self.timetable_preparation_profile = Value::Null;
        self.realtime_report = None;
        if let Some(generation) = request.get("realtimeGeneration") {
            let generation = generation
                .as_u64()
                .ok_or("realtimeGeneration must be a nonnegative integer")?;
            if !uses_live_snapshot(command, request) {
                return fail(
                    "realtimeGeneration applies to a transit query in realtime mode without realtimeSnapshot",
                );
            }
            match &self.live {
                Some(live) if live.generation == generation => {}
                Some(live) => {
                    return fail(format!(
                        "realtimeGeneration {generation} is not installed; the installed generation is {}",
                        live.generation
                    ));
                }
                None => return fail("realtimeGeneration requires an installed live snapshot"),
            }
        }
        let reserved = arrival_reserve(command, request)?;
        let effective = reserved.as_ref().map_or(request, |(query, _)| query);
        // The live snapshot installed when this query was admitted applies to
        // every search it runs; a newer one waits for the next query.
        if uses_live_snapshot(command, request) {
            self.query_live = self.live.clone();
            // Activation reads only scalar options; places can be large.
            let activation = effective.as_object().map(|o| {
                o.iter()
                    .filter(|(_, v)| !v.is_array() && !v.is_object())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<serde_json::Map<_, _>>()
            });
            self.live_request =
                activation.map(|o| (Value::Object(o), self.query_start_date.clone()));
        }
        let dispatched = self.dispatch(command, request, effective);
        let live = self.query_live.take().is_some();
        let mut result = dispatched?;
        // Matrix and Reach search the same realtime view as Route and report it
        // the same way. Route reports its own data mode.
        if matches!(command, "matrix" | "reach" | "isochrone")
            && (live || request.get("realtimeSnapshot").is_some())
            && self.timetable.is_some()
        {
            result["diagnostics"]["realtime"] = self.realtime_diagnostics();
            result["dataMode"] = json!("realtime");
        }
        if let Some((_, diagnostics)) = reserved {
            if command == "matrix" {
                let minutes = diagnostics["arrivalBufferMinutes"].as_f64().unwrap();
                for row in result["durationsMinutes"].as_array_mut().unwrap() {
                    for duration in row.as_array_mut().unwrap() {
                        if let Some(value) = duration.as_f64() {
                            *duration = json!(value + minutes);
                        }
                    }
                }
            }
            result["diagnostics"]["timeReserves"] = diagnostics;
        }
        result["runtime"] = json!("rust");
        result["cityRevision"] = self.manifest["revisionId"].clone();
        result["timing"] = json!({"totalMs":started.elapsed().as_secs_f64()*1000.});
        if request["mode"].as_str().unwrap_or("transit") == "transit"
            && matches!(command, "route" | "matrix" | "reach" | "isochrone")
            && let Some(timetable) = &self.timetable
        {
            result["timing"]["timetableSource"] = json!(timetable.preparation);
        }
        if result.get("schemaVersion").is_none() {
            result["schemaVersion"] = json!("vigo.standalone.result.v1");
        }
        Ok(result)
    }
    fn dispatch(&mut self, command: &str, request: &Value, effective: &Value) -> Result<Value> {
        Ok(match command {
            "info" => self.info(),
            "capabilities" => capabilities(),
            "route" => self.route(effective)?,
            "matrix" => self.matrix(effective)?,
            "reach" | "isochrone" => self.reach(effective)?,
            "compare" => super::compare(&request["before"], &request["after"])?,
            "native" => self.native(request)?,
            _ => return fail(format!("Unknown command: {command}")),
        })
    }
    /// Installs the server's newest live snapshot. With `warm`, it derives the
    /// realtime view of the last live query now, so that a similar query
    /// finds it ready instead of compiling it on the query path.
    pub(crate) fn install_realtime(&mut self, message: &mut Value) -> Result<()> {
        let snapshot = message["snapshot"].take();
        if !snapshot["tripUpdates"].is_array() {
            return fail("Live GTFS-RT snapshot requires tripUpdates");
        }
        super::realtime_poll::LiveSnapshot::install(
            &mut self.live,
            message["generation"]
                .as_u64()
                .ok_or("Missing live generation")?,
            message["id"]
                .as_str()
                .ok_or("Missing live snapshot id")?
                .to_owned(),
            snapshot,
        )?;
        if message["warm"] == true
            && let Some((request, start_date)) =
                self.live_request.clone().or_else(|| self.now_request())
        {
            self.query_live = self.live.clone();
            self.query_start_date = start_date;
            // Best effort: a failure here reappears on the query itself.
            let _ = self.activate(&request);
            self.query_live = None;
            self.query_start_date = None;
        }
        Ok(())
    }
    /// Installs a live snapshot sent on `vigo stream` (`realtimeInstall`).
    /// Later realtime queries without `realtimeSnapshot` route on it. With
    /// `warm` (the default) the stream derives its view as soon as it is idle:
    /// the view of the last live query, or of a departure now.
    pub(crate) fn install_live_snapshot(&mut self, message: &mut Value) -> Result<Value> {
        for key in message.as_object().into_iter().flatten().map(|(k, _)| k) {
            if ![
                "kind",
                "id",
                "generation",
                "snapshot",
                "delta",
                "warm",
                "sequence",
            ]
            .contains(&key.as_str())
            {
                return fail(format!("Unknown realtimeInstall field: {key}"));
            }
        }
        let generation = match message.get("generation") {
            Some(value) => value
                .as_u64()
                .ok_or("generation must be a nonnegative integer")?,
            None => self
                .live
                .as_ref()
                .map_or(Some(1), |live| live.generation.checked_add(1))
                .ok_or("Live generation exhausted; supply an explicit generation")?,
        };
        let id = match message.get("id") {
            Some(value) => value
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 256)
                .ok_or("id must be a nonempty string of at most 256 characters")?
                .to_owned(),
            None => format!("generation-{generation}"),
        };
        let warm = match message.get("warm") {
            Some(value) => value.as_bool().ok_or("warm must be boolean")?,
            None => true,
        };
        let updates = if message.get("delta").is_some() {
            if message.get("snapshot").is_some() {
                return fail("Supply a snapshot or a delta");
            }
            self.live
                .as_mut()
                .and_then(std::sync::Arc::get_mut)
                .ok_or("Install a full snapshot before corrections")?
                .correct(generation, id.clone(), &mut message["delta"])?
        } else {
            if !message["snapshot"].is_object() || !message["snapshot"]["tripUpdates"].is_array() {
                return fail("realtimeInstall requires a snapshot object with tripUpdates");
            }
            let snapshot = message["snapshot"].take();
            let updates = snapshot["tripUpdates"].as_array().map_or(0, Vec::len);
            super::realtime_poll::LiveSnapshot::install(
                &mut self.live,
                generation,
                id.clone(),
                snapshot,
            )?;
            updates
        };
        if self
            .realtime_target
            .as_ref()
            .is_some_and(|target| target.live.is_some())
        {
            self.realtime_target = None;
        }
        if warm
            && let Some((request, start_date)) =
                self.live_request.clone().or_else(|| self.now_request())
        {
            self.realtime_target = Some(super::city::RealtimeTarget {
                key: None,
                request,
                start_date,
                live: Some(id.clone()),
                snapshot: None,
                retry_at: None,
            });
        }
        Ok(json!({"installed":true,"generation":generation,"id":id,
            "tripUpdates":updates,"warm":warm}))
    }
    /// Until a live query arrives, warm the view a departure now would use:
    /// the current local date and time in the City's timezone.
    fn now_request(&self) -> Option<(Value, Option<String>)> {
        let zone = self.zones.clock().ok()?;
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs() as i64;
        let (date, minutes) = super::clock::service_clock_at(seconds, zone).ok()?;
        let request = json!({"serviceDate":date.to_string(),
            "timeMinutes":minutes,"routingDataMode":"realtime"});
        Some((request, None))
    }
    pub(crate) fn point(&self, value: &Value) -> Result<Point> {
        if let Some(object) = value.as_object() {
            for key in object.keys() {
                if ![
                    "stopId",
                    "coordinate",
                    "id",
                    "name",
                    "label",
                    "source",
                    "editStatus",
                    "baselineStopId",
                    "baselineStopIndex",
                ]
                .contains(&key.as_str())
                {
                    return fail(format!("Unknown point field: {key}"));
                }
            }
            if value.get("stopId").is_some_and(|id| !id.is_string()) {
                return fail("stopId must be a string");
            }
        }
        if value["source"] != "map"
            && let Some(id) = value["stopId"].as_str().or_else(|| value.as_str())
        {
            let s = self.stop(id)?;
            if !s.lon.is_finite() || !s.lat.is_finite() {
                return fail("Selected stop has no source coordinate");
            }
            return Ok(Point {
                coordinate: [s.lon, s.lat],
                stop: Some(id.to_owned()),
            });
        }
        let coordinate = if value.is_array() {
            value
        } else {
            &value["coordinate"]
        };
        let a = coordinate
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or("Point must contain stopId or coordinate: [longitude, latitude]")?;
        let lon = a[0]
            .as_f64()
            .filter(|v| v.is_finite() && v.abs() <= 180.)
            .ok_or("Invalid longitude")?;
        let lat = a[1]
            .as_f64()
            .filter(|v| v.is_finite() && v.abs() <= 90.)
            .ok_or("Invalid latitude")?;
        Ok(Point {
            coordinate: [lon, lat],
            stop: None,
        })
    }
    pub(crate) fn candidates(
        &mut self,
        point: &Point,
        role: &str,
        opt: &Options,
    ) -> Result<Candidates> {
        if let Some(id) = &point.stop {
            let t = self.timetable.as_ref().ok_or("Timetable is not active")?;
            let selected = self.stop(id)?;
            if selected.location == 1 {
                return self.street_candidates(point, role, opt, self.padding, self.overhead);
            }
            let stops: Vec<u32> = t.index.get(id).copied().into_iter().collect();
            if stops.is_empty() {
                return fail("Stop missing from timetable");
            }
            return Ok(Candidates {
                seconds: vec![0.; stops.len()],
                stops,
                terminal_transfers: true,
                evidence: None,
            });
        }
        let candidates = self.street_candidates(point, role, opt, self.padding, self.overhead)?;
        self.with_scenario_access(point, opt, candidates)
    }
    pub(super) fn access_status(
        &mut self,
        point: &Point,
        role: &str,
        candidates: &Candidates,
        opt: &Options,
        probe: bool,
    ) -> Result<Value> {
        let mut status = json!({"coordinate":point.coordinate,"role":role,"maximumWalkMeters":opt.walk_m,
            "candidateCount":candidates.stops.len(),"code":"available"});
        if !candidates.stops.is_empty() {
            return Ok(status);
        }
        if point.stop.is_some() {
            status["code"] = json!("station_access_unavailable");
            return Ok(status);
        }
        let b = &self.street_bounds;
        let bounds =
            ["west", "south", "east", "north"].map(|key| b[key].as_f64().unwrap_or(f64::NAN));
        let code = self.street.diagnose_endpoint_street_access(
            point.coordinate[0],
            point.coordinate[1],
            bounds.to_vec(),
        )?;
        status["code"] = json!(code);
        if code == "outside_coverage" {
            status["coverageBounds"] = b.clone();
        }
        let probe_m = (opt.walk_m * 2.).max(opt.walk_m + 500.).min(5000.);
        if code != "none_within_walk_budget" {
            // No usable street attachment: a stop may still be near in a straight line.
            if probe
                && code != "outside_coverage"
                && let Some((stop, meters)) = self.nearest_service_stop(point, role, probe_m)
            {
                status["code"] = json!("street_access_unverified");
                status["probeWalkMeters"] = json!(probe_m);
                status["nearestStop"] = nearest_stop_evidence(stop, meters);
            }
            return Ok(status);
        }
        if probe && opt.walk_m < 5000. {
            let mut wider = Options::parse(
                &json!({"timeMinutes":opt.time/60.,"maxWalkKm":(opt.walk_m*2.).max(opt.walk_m+500.).min(5000.)/1000.}),
            )?;
            wider.disable_cache = opt.disable_cache;
            wider.walk_speed = opt.walk_speed;
            let result =
                self.street_candidates(point, role, &wider, self.padding, self.overhead)?;
            status["probeWalkMeters"] = json!(wider.walk_m);
            if !result.stops.is_empty() {
                status["code"] = json!("outside_selected_budget");
                status["suggestedWalkMeters"] = json!(
                    result
                        .evidence
                        .as_ref()
                        .unwrap()
                        .distances_m
                        .iter()
                        .copied()
                        .fold(f64::INFINITY, f64::min)
                );
            } else if let Some((stop, meters)) =
                self.nearest_service_stop(point, role, wider.walk_m)
            {
                // A stop is near in a straight line, but no walking path reaches it.
                status["code"] = json!("street_access_unverified");
                status["nearestStop"] = nearest_stop_evidence(stop, meters);
            }
        }
        Ok(status)
    }
    /// The nearest stop serving `role` within `radius` meters, straight-line.
    fn nearest_service_stop(
        &self,
        point: &Point,
        role: &str,
        radius: f64,
    ) -> Option<(&super::city::Stop, f64)> {
        let served = self.served_stop_indices.get_or_init(|| {
            let index = &self.access.materialized.stop_access_index;
            let positions = |ids: &[String]| {
                let ids: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
                let mut positions = self
                    .stops
                    .iter()
                    .enumerate()
                    .filter(|(_, stop)| {
                        ids.contains(stop.id.as_str())
                            && stop.lon.is_finite()
                            && stop.lat.is_finite()
                    })
                    .map(|(position, _)| position as u32)
                    .collect::<Vec<_>>();
                positions.sort_unstable_by(|&a, &b| {
                    self.stops[a as usize]
                        .lat
                        .total_cmp(&self.stops[b as usize].lat)
                });
                positions
            };
            [
                positions(&index.direct_service_stop_ids),
                positions(&index.arrival_service_stop_ids),
            ]
        });
        let served = &served[usize::from(role == "destination")];
        // Great-circle distance is at least the latitude difference times the
        // radius, so stops beyond this band cannot be within `radius`.
        let band = radius / 6371008.8 * (1. + 1e-9) + 1e-12;
        let latitude = point.coordinate[1].to_radians();
        let delta = |pos: u32| self.stops[pos as usize].lat.to_radians() - latitude;
        let start = served.partition_point(|&pos| delta(pos) < -band);
        let end = served.partition_point(|&pos| delta(pos) <= band);
        served[start..end]
            .iter()
            .map(|&position| &self.stops[position as usize])
            .map(|stop| (stop, haversine_m(point.coordinate, [stop.lon, stop.lat])))
            .filter(|(_, meters)| *meters <= radius)
            .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.id.cmp(&b.0.id)))
    }
    pub(crate) fn street_candidates(
        &mut self,
        point: &Point,
        role: &str,
        opt: &Options,
        padding: f64,
        overhead: f64,
    ) -> Result<Candidates> {
        if opt.walk_m == 0. {
            return Ok(Candidates {
                stops: vec![],
                seconds: vec![],
                terminal_transfers: false,
                evidence: None,
            });
        }
        let result = self.street.route_endpoint(EndpointRoleInput {
            longitude: point.coordinate[0],
            latitude: point.coordinate[1],
            maximum_walk_m: opt.walk_m,
            walking_speed_kph: Some(opt.walk_speed.unwrap_or(self.speed)),
            access_padding_factor: Some(padding),
            access_overhead_seconds: Some(overhead),
            role: role.into(),
            disable_cache: Some(opt.disable_cache),
        })?;
        self.project_candidates(result)
    }
    fn matrix_candidates(
        &mut self,
        points: &[Point],
        role: &str,
        opt: &Options,
    ) -> Result<Vec<Candidates>> {
        if opt.walk_m == 0. || points.iter().any(|point| point.stop.is_some()) {
            return points
                .iter()
                .map(|point| self.candidates(point, role, opt))
                .collect();
        }
        let coordinates = points
            .iter()
            .map(|point| point.coordinate)
            .collect::<Vec<_>>();
        self.street
            .route_endpoint_batch(
                &coordinates,
                EndpointRoleInput {
                    longitude: 0.,
                    latitude: 0.,
                    maximum_walk_m: opt.walk_m,
                    walking_speed_kph: Some(opt.walk_speed.unwrap_or(self.speed)),
                    access_padding_factor: Some(self.padding),
                    access_overhead_seconds: Some(self.overhead),
                    role: role.into(),
                    disable_cache: Some(opt.disable_cache),
                },
            )?
            .into_iter()
            .map(|result| self.project_candidates(result))
            .collect()
    }
    fn project_candidates(&self, result: EndpointRoleResult) -> Result<Candidates> {
        let t = self.timetable.as_ref().ok_or("Timetable is not active")?;
        let mut stops = vec![];
        let mut seconds = vec![];
        for (i, &member) in result.member_indices.iter().enumerate() {
            if let Some(&s) = self
                .members
                .get(member as usize)
                .and_then(|id| t.index.get(id))
            {
                stops.push(s);
                seconds.push(result.access_seconds[i] as f64);
            }
        }
        Ok(Candidates {
            stops,
            seconds,
            terminal_transfers: false,
            evidence: Some(result),
        })
    }
    pub(super) fn point_candidates(
        &mut self,
        origin: &Point,
        destination: &Point,
        opt: &Options,
    ) -> Result<(Candidates, Candidates)> {
        if opt.walk_m == 0. || origin.stop.is_some() || destination.stop.is_some() {
            return Ok((
                self.candidates(origin, "origin", opt)?,
                self.candidates(destination, "destination", opt)?,
            ));
        }
        let (origin_point, destination_point) = (origin.clone(), destination.clone());
        // Both roles are independent and share the native kernel's bounded
        // two-thread executor, just like the Node coordinate entry point.
        let r = self.street.route_endpoints(EndpointRouteInput {
            origin_lon: origin.coordinate[0],
            origin_lat: origin.coordinate[1],
            destination_lon: destination.coordinate[0],
            destination_lat: destination.coordinate[1],
            maximum_walk_m: opt.walk_m,
            walking_speed_kph: Some(opt.walk_speed.unwrap_or(self.speed)),
            access_padding_factor: Some(self.padding),
            access_overhead_seconds: Some(self.overhead),
            disable_cache: Some(opt.disable_cache),
        })?;
        let origin = self.project_candidates(EndpointRoleResult {
            query_token: r.query_token,
            cache_hit: r.origin_cache_hit,
            member_indices: r.origin_member_indices,
            path_member_indices: r.origin_path_member_indices,
            distances_m: r.origin_distances_m,
            access_seconds: r.origin_access_seconds,
            candidate_kinds: r.origin_candidate_kinds,
            link_from_stop_keys: r.origin_link_from_stop_keys,
            link_to_stop_keys: r.origin_link_to_stop_keys,
            link_durations: r.origin_link_durations,
            link_path_distances_m: r.origin_link_path_distances_m,
            link_street_verified: r.origin_link_street_verified,
            query_ns: r.query_ns,
            access_reduction_ns: r.origin_access_reduction_ns,
            snap_ns: r.snap_ns,
            search_ns: r.origin_search_ns,
            settled_nodes: r.origin_settled_nodes,
            relaxed_edges: r.origin_relaxed_edges,
            raw_candidates: r.origin_raw_candidates,
            linked_stations: r.origin_linked_stations,
            cch_accelerated: r.origin_cch_accelerated,
        })?;
        let destination = self.project_candidates(EndpointRoleResult {
            query_token: r.query_token,
            cache_hit: r.destination_cache_hit,
            member_indices: r.destination_member_indices,
            path_member_indices: r.destination_path_member_indices,
            distances_m: r.destination_distances_m,
            access_seconds: r.destination_access_seconds,
            candidate_kinds: r.destination_candidate_kinds,
            link_from_stop_keys: r.destination_link_from_stop_keys,
            link_to_stop_keys: r.destination_link_to_stop_keys,
            link_durations: r.destination_link_durations,
            link_path_distances_m: r.destination_link_path_distances_m,
            link_street_verified: r.destination_link_street_verified,
            query_ns: r.query_ns,
            access_reduction_ns: r.destination_access_reduction_ns,
            snap_ns: r.snap_ns,
            search_ns: r.destination_search_ns,
            settled_nodes: r.destination_settled_nodes,
            relaxed_edges: r.destination_relaxed_edges,
            raw_candidates: r.destination_raw_candidates,
            linked_stations: r.destination_linked_stations,
            cch_accelerated: r.destination_cch_accelerated,
        })?;
        Ok((
            self.with_scenario_access(&origin_point, opt, origin)?,
            self.with_scenario_access(&destination_point, opt, destination)?,
        ))
    }
    pub(crate) fn matrix_input(
        origins: &[Candidates],
        destinations: &[Candidates],
        opt: &Options,
        journeys: bool,
    ) -> TimetableMatrixQueryInput {
        let pack = |c: &[Candidates]| {
            let mut offsets = vec![0];
            let mut stops = vec![];
            let mut seconds = vec![];
            for p in c {
                stops.extend(&p.stops);
                seconds.extend(&p.seconds);
                offsets.push(stops.len() as u32);
            }
            (offsets, stops, seconds)
        };
        let (origin_offsets, origin_stops, origin_walk_seconds) = pack(origins);
        let (destination_offsets, destination_stops, destination_walk_seconds) = pack(destinations);
        TimetableMatrixQueryInput {
            origin_offsets,
            origin_stops,
            origin_walk_seconds,
            allow_pre_ride_transfers: origins.iter().map(|c| c.terminal_transfers).collect(),
            destination_offsets,
            destination_stops,
            destination_walk_seconds,
            departure: opt.start,
            horizon: opt.end,
            arrive_by: opt.arrive,
            allow_post_ride_transfers: Some(
                destinations.iter().map(|c| c.terminal_transfers).collect(),
            ),
            maximum_boardings: opt.max_boardings,
            include_journeys: Some(journeys),
        }
    }
    fn distinct_points(points: &[Point]) -> (Vec<Point>, Vec<usize>) {
        // Endpoint labels do not affect routing. Stop identity and exact
        // coordinates do: never merge co-located platforms with different IDs.
        let mut seen = std::collections::HashMap::new();
        let mut unique = Vec::new();
        let mut indices = Vec::with_capacity(points.len());
        for point in points {
            let key = (
                point.stop.as_deref(),
                point.coordinate[0].to_bits(),
                point.coordinate[1].to_bits(),
            );
            let index = *seen.entry(key).or_insert_with(|| {
                unique.push(point.clone());
                unique.len() - 1
            });
            indices.push(index);
        }
        (unique, indices)
    }
    pub fn route(&mut self, q: &Value) -> Result<Value> {
        if q.get("flex").is_some() {
            return self.route_with_flex(q);
        }
        if q.get("journeyPolicy").is_some() {
            return self.planner_route(q);
        }
        if q.get("scenario")
            .is_some_and(|scenario| !scenario.is_null())
        {
            return self.scenario_route(q);
        }
        let mut result = if super::window::requested(q) {
            self.route_journeys(q)?
        } else {
            self.route_options(q, false)?
        };
        // Every published journey prices its boardings: plain, window and ordered.
        let date = q["serviceDate"].as_str().unwrap_or_default().to_owned();
        self.annotate_fares(&mut result, &date);
        if let Some(choices) = result.get_mut("choices").and_then(Value::as_array_mut) {
            for choice in choices {
                self.annotate_fares(choice, &date);
            }
        }
        Ok(result)
    }
    pub(super) fn route_options(&mut self, q: &Value, collect: bool) -> Result<Value> {
        let opt = Options::parse(q)?;
        let shared_legs = flag(q, "sharedLegs", false)?;
        let requested = crate::route_alternatives::parse(q)?;
        let origin = self.point(&q["origin"])?;
        let destination = self.point(&q["destination"])?;
        let mode = q["mode"].as_str().unwrap_or("transit");
        if shared_legs && mode != "transit" {
            return fail("sharedLegs requires transit mode");
        }
        if let Some(via) = q.get("via").or_else(|| q.get("waypoints"))
            && !via.as_array().ok_or("via must be an array")?.is_empty()
        {
            if shared_legs {
                return fail("sharedLegs is not supported with via points");
            }
            return self.route_via(q, via);
        }
        let window = number(q, "windowMinutes", 0., 0., 240.)?;
        if window > 0. {
            return self.route_window(q, window);
        }
        if mode != "transit" {
            return self.street_route(q, &origin, &destination, &opt, mode);
        }
        self.activate_with_streets(q, true)?;
        let (a, b) = self.point_candidates(&origin, &destination, &opt)?;
        // Opt-in Flex rides this same scan as extra access and egress.
        let flexible = self.flex_overlay.take().map(|(o, d)| {
            (
                super::flex_search::merge(&a, &o),
                super::flex_search::merge(&b, &d),
            )
        });
        let (scan_a, scan_b) = flexible.as_ref().map_or((&a, &b), |(o, d)| (&o.0, &d.0));
        let input = Self::matrix_input(
            std::slice::from_ref(scan_a),
            std::slice::from_ref(scan_b),
            &opt,
            true,
        );
        // Neither direction can board and alight without both frontiers. Keep
        // the optional direct-walk comparison below, but avoid a timetable scan
        // that cannot produce a transit witness.
        let primary_started = Instant::now();
        let mut result = if scan_a.stops.is_empty() || scan_b.stops.is_empty() {
            TimetableMatrixQueryResult {
                journeys: None,
                times: vec![if opt.arrive {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                }],
                forward_searches: 0,
                reverse_searches: 0,
                query_ns: 0.,
                scanned_departures: 0.,
                relaxed_stops: 0.,
                expanded_trip_runs: 0.,
                dominated_trip_boardings: 0.,
                explicit_transfer_checks: 0.,
            }
        } else {
            let kernel = &mut self.timetable.as_mut().unwrap().kernel;
            match super::point::route(kernel, &input)? {
                Some(result) => result,
                None => kernel.route_matrix_csa(input)?,
            }
        };
        // Move the witness out before serializing diagnostics: the complete
        // materialized journey already belongs to the high-level response.
        let mut journey = result
            .journeys
            .take()
            .and_then(|mut rows| rows.pop().flatten());
        // A winner that uses Flex is resolved by the Flex planner.
        if let (Some((o, d)), Some(j)) = (flexible, journey.as_ref()) {
            let member = |set: &[u32], stop: Option<u32>| {
                stop.is_some_and(|s| set.binary_search(&s).is_ok())
            };
            let first = j.legs.first().filter(|l| l.from_stop.is_none());
            let last = j.legs.last().filter(|l| l.to_stop.is_none());
            if member(&o.1, first.and_then(|l| l.to_stop))
                || member(&d.1, last.and_then(|l| l.from_stop))
            {
                self.flex_witness = Some(super::flex_search::Witness {
                    journey: journey.unwrap(),
                    flexible: [o.1, d.1],
                    walks: [a, b],
                });
                return Ok(json!({"status":"flex_witness","mode":"transit"}));
            }
        }
        // Nothing leaves on the requested date if a walk would have to begin
        // before it does as well. A walk is never shorter than the straight
        // line, less a margin for edge lengths measured another way.
        if self.ride_on_the_day
            && journey.is_none()
            && !(a.stops.is_empty() || b.stops.is_empty())
            && vigo_route::geo::haversine_km(origin.coordinate, destination.coordinate)
                / opt.walk_speed.unwrap_or(self.speed)
                * 3600.
                * 0.99
                > opt.time
        {
            return fail("No journey leaves on the requested date");
        }
        let mut catch = f64::INFINITY;
        if let (Some(j), Some(t)) = (journey.as_mut(), self.timetable.as_ref()) {
            let input = Self::matrix_input(
                std::slice::from_ref(&a),
                std::slice::from_ref(&b),
                &opt,
                true,
            );
            catch = super::corridor::simplify(t, &input, j)?;
        }
        let primary_search_ms = primary_started.elapsed().as_secs_f64() * 1000.;
        let mut alternative_search_ms = 0.;
        let mut choices = vec![];
        let mut alternative_search = None;
        // Alternatives share one timetable, options, and endpoint witnesses.
        // Reuse immutable leg evidence within this search; clocks are refreshed.
        let mut materialization = (collect || requested.is_some())
            .then(super::materialize::MatrixMaterializationCache::default);
        // Collected choices are selected without reading shared services:
        // each keeps its journey's index, and only selected ones are searched.
        // An arrive-by window defers them further, to its own selection.
        let window_deferral = self.window_shared_legs.is_some();
        let base = self.window_shared_legs.as_ref().map_or(0, Vec::len);
        let mut deferred_shared: Vec<TimetableMatrixJourney> = vec![];
        let mut candidates = vec![];
        if (collect || requested.is_some())
            && let Some(j) = journey.as_ref()
        {
            let alternatives_started = Instant::now();
            let input = Self::matrix_input(
                std::slice::from_ref(&a),
                std::slice::from_ref(&b),
                &opt,
                true,
            );
            let unsupported;
            (candidates, unsupported) = super::point::alternatives(
                &mut self.timetable.as_mut().unwrap().kernel,
                &input,
                j,
                requested.as_ref(),
            )?;
            // A limited request does not return its whole frontier, and a
            // primary without a ride arrives later with every start.
            if !collect || requested.is_some() || opt.arrive || catch.is_infinite() {
                catch = 0.;
            }
            super::corridor::settle_while_caught(
                self.timetable.as_ref().unwrap(),
                &input,
                &mut candidates,
                &mut catch,
            )?;
            self.window_catch = catch;
            alternative_search_ms = alternatives_started.elapsed().as_secs_f64() * 1000.;
            alternative_search = requested.as_ref().map(|_| match &unsupported {
                None => json!({"status":"complete"}),
                Some(reason) => json!({"status":"unavailable","reason":reason}),
            });
            for candidate in &mut candidates {
                self.timetable
                    .as_ref()
                    .unwrap()
                    .kernel
                    .improve_interchanges(candidate);
            }
        }
        let materialization_started = self.profile_point_search.then(Instant::now);
        let candidate_count = candidates.len();
        if let Some(journey) = journey.as_mut() {
            self.timetable
                .as_ref()
                .unwrap()
                .kernel
                .improve_interchanges(journey);
        }
        let mut output = if let Some(j) = journey.as_ref() {
            let mut j = self.materialize(
                j,
                [&origin, &destination],
                true,
                &opt,
                [&a, &b],
                materialization.as_mut(),
            )?;
            j["status"] = json!("ready");
            j["mode"] = json!("transit");
            j
        } else {
            json!({"status":"blocked","reason":if a.stops.is_empty() || b.stops.is_empty() {"no_access"}else{"no_path"},"mode":"transit"})
        };
        // A street walk is never shorter than the straight line between the
        // endpoints. When that bound already loses to the transit journey, the
        // walk cannot win and, unless choices are collected, is not searched.
        let walk_cannot_win =
            !collect && output["status"] == "ready" && output["mode"] == "transit" && {
                let bound =
                    vigo_route::geo::haversine_km(origin.coordinate, destination.coordinate)
                        / opt.walk_speed.unwrap_or(self.speed)
                        * 60.;
                let transit = if opt.arrive {
                    opt.time / 60.
                        - output["departureMinutes"]
                            .as_f64()
                            .unwrap_or(f64::NEG_INFINITY)
                } else {
                    output["arrivalMinutes"].as_f64().unwrap_or(f64::INFINITY) - opt.time / 60.
                };
                // Keep a margin for edge lengths measured another way.
                bound * 0.99 > transit
            };
        let mut direct_choice = None;
        if !flag(q, "requireTransitRide", false)?
            && !walk_cannot_win
            && (output["status"] == "ready"
                || (origin.stop.is_none() && destination.stop.is_none()))
        {
            let walk = self.street_route(q, &origin, &destination, &opt, "walk")?;
            let wins = walk["status"] == "ready"
                && (output["status"] != "ready"
                    || if opt.arrive {
                        walk["departureMinutes"].as_f64() >= output["departureMinutes"].as_f64()
                    } else {
                        walk["arrivalMinutes"].as_f64() <= output["arrivalMinutes"].as_f64()
                    });
            if collect && walk["status"] == "ready" {
                direct_choice = Some(walk.clone());
            }
            if wins {
                output = walk;
            }
        }
        if self.select_public_choices
            && !collect
            && candidates.len() > 1
            && let (Some(primary), Some(request)) = (journey.as_ref(), requested.as_ref())
        {
            if output["mode"] == "transit" {
                self.retain_public_candidates(Some(primary), &mut candidates, request)?;
            } else if output["mode"] == "walk"
                && request.ranking == "ranked"
                && candidates
                    .iter()
                    .all(|j| Some(j.arrival / 60.) != output["arrivalMinutes"].as_f64())
            {
                // A strictly faster walk has no vehicle chain to merge and
                // cannot exchange places with a tied transit candidate.
                self.retain_public_candidates(None, &mut candidates, request)?;
            }
        }
        let materialized_count = candidates.len();
        for candidate in candidates {
            let mut choice = self.materialize(
                &candidate,
                [&origin, &destination],
                true,
                &opt,
                [&a, &b],
                materialization.as_mut(),
            )?;
            choice["status"] = json!("ready");
            choice["mode"] = json!("transit");
            if shared_legs && (collect || window_deferral) {
                choice[DEFERRED_SHARED_LEGS] = json!(base + deferred_shared.len());
                deferred_shared.push(candidate);
            } else if shared_legs {
                choice["sharedLegAlternatives"] = self.shared_leg_alternatives(
                    &choice,
                    &candidate,
                    [&origin, &destination],
                    &opt,
                    [&a, &b],
                )?;
            }
            choices.push(choice);
        }
        choices.extend(direct_choice);
        if shared_legs
            && output["mode"] == "transit"
            && output["status"] == "ready"
            && let Some(journey) = journey.as_ref()
        {
            if window_deferral {
                output[DEFERRED_SHARED_LEGS] = json!(base + deferred_shared.len());
                deferred_shared.push(journey.clone());
            } else {
                output["sharedLegAlternatives"] = self.shared_leg_alternatives(
                    &output,
                    journey,
                    [&origin, &destination],
                    &opt,
                    [&a, &b],
                )?;
            }
        }
        if requested.as_ref().is_some_and(|r| r.ranking == "ranked") {
            super::alternatives::promote_ranked(&mut output, &mut choices, opt.arrive);
        }
        if collect {
            if output["status"] == "ready" {
                choices.push(output.clone());
            }
            let mut selected = super::alternatives::select(choices, opt.arrive, 5);
            // A promoted ranked choice may have become the primary output.
            for choice in selected
                .iter_mut()
                .chain([&mut output])
                .filter(|_| !window_deferral)
            {
                let Some(index) = choice
                    .as_object_mut()
                    .and_then(|fields| fields.remove(DEFERRED_SHARED_LEGS))
                    .and_then(|index| index.as_u64())
                else {
                    continue;
                };
                choice["sharedLegAlternatives"] = self.shared_leg_alternatives(
                    choice,
                    &deferred_shared[index as usize],
                    [&origin, &destination],
                    &opt,
                    [&a, &b],
                )?;
            }
            output["choices"] = Value::Array(selected);
        } else if let Some(search) = alternative_search {
            // Transit alternatives only; the shared public projection selects.
            output["choices"] = Value::Array(choices);
            output["alternativeSearch"] = search;
        }
        output["diagnostics"] = json!({"search":{"startSeconds":opt.start,"endSeconds":opt.end,"horizonScope":"timetable_scan","maxTransfers":q["maxTransfers"],"allowStreetTransfers":q.get("allowStreetTransfers").unwrap_or(&Value::Bool(true)),"minimumTransferBufferMinutes":q.get("minimumTransferBufferMinutes").unwrap_or(&json!(0))},"native":result});
        if let Some(started) = materialization_started {
            output["diagnostics"]["search"]["journeyAssemblyMs"] =
                json!(started.elapsed().as_secs_f64() * 1000.);
            output["diagnostics"]["search"]["alternativeCandidates"] = json!(candidate_count);
            output["diagnostics"]["search"]["materializedAlternatives"] = json!(materialized_count);
            output["diagnostics"]["search"]["primaryMs"] = json!(primary_search_ms);
            output["diagnostics"]["search"]["alternativesMs"] = json!(alternative_search_ms);
        }
        output["diagnostics"]["originAccess"] =
            a.diagnostics(&origin, self.full_access_evidence)?;
        output["diagnostics"]["destinationAccess"] =
            b.diagnostics(&destination, self.full_access_evidence)?;
        if output["status"] == "blocked" {
            output["access"] = json!({"origin":self.access_status(&origin,"origin",&a,&opt,true)?,
                "destination":self.access_status(&destination,"destination",&b,&opt,true)?});
        }
        output["serviceDate"] = q["serviceDate"].clone();
        output["diagnostics"]["realtime"] = self.realtime_diagnostics();
        output["warnings"] = self.metadata["routingLimitations"].clone();
        output["dataMode"] = json!(if q.get("realtimeSnapshot").is_some()
            || self.query_live.is_some()
        {
            "realtime"
        } else {
            "scheduled"
        });
        if window_deferral && !deferred_shared.is_empty() {
            let context = Rc::new(SharedLegsContext {
                origin,
                destination,
                access: [a, b],
                timetable: self.timetable_identity(),
                refresh_access: !collect,
            });
            self.window_shared_legs
                .as_mut()
                .unwrap()
                .extend(
                    deferred_shared
                        .into_iter()
                        .map(|journey| DeferredSharedLegs {
                            journey,
                            opt: Options { ..opt },
                            context: context.clone(),
                        }),
                );
        }
        Ok(output)
    }
    fn route_via(&mut self, q: &Value, via: &Value) -> Result<Value> {
        let via = via.as_array().ok_or("via must be an array")?;
        if via.len() > 16 {
            return fail("At most 16 via points are supported");
        }
        if q["mode"].as_str().unwrap_or("transit") == "transit"
            && (q.get("maxTransfers").is_some()
                || number(q, "minimumTransferBufferMinutes", 0., 0., 60.)? > 0.)
        {
            return fail(
                "Transit via points cannot certify a global transfer cap or boundary buffer",
            );
        }
        let opt = Options::parse(q)?;
        let mut points = vec![q["origin"].clone()];
        points.extend(via.iter().cloned());
        points.push(q["destination"].clone());
        if q["mode"] == "bike" {
            return self.bike_via(q, &points, via, &opt);
        }
        let mut states = vec![super::ordered::Candidate::start(opt.time / 60.)];
        let mut searches = 0;
        let indices: Vec<usize> = if opt.arrive {
            (0..points.len() - 1).rev().collect()
        } else {
            (0..points.len() - 1).collect()
        };
        for (step, i) in indices.iter().copied().enumerate() {
            let mut cache = std::collections::HashMap::<u64, Vec<std::sync::Arc<Value>>>::new();
            let mut candidates = vec![];
            let mut failure = None;
            for state in &states {
                let key = state.clock.to_bits();
                if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(key) {
                    let mut request = q.clone();
                    let m = request.as_object_mut().unwrap();
                    for k in ["via", "waypoints", "time", "windowMinutes"] {
                        m.remove(k);
                    }
                    m.insert("timeMinutes".into(), json!(state.clock));
                    m.insert("origin".into(), points[i].clone());
                    m.insert("destination".into(), points[i + 1].clone());
                    let mut result = self.route_options(&request, true)?;
                    searches += 1;
                    let choices = result
                        .as_object_mut()
                        .unwrap()
                        .remove("choices")
                        .and_then(|v| v.as_array().cloned())
                        .unwrap_or_else(|| vec![result.clone()]);
                    failure.get_or_insert(result);
                    entry.insert(
                        choices
                            .into_iter()
                            .filter(|v| v["status"] == "ready")
                            .map(std::sync::Arc::new)
                            .collect(),
                    );
                }
                for piece in &cache[&key] {
                    candidates.push(state.extend(piece.clone(), opt.arrive));
                }
            }
            if candidates.is_empty() {
                return Ok(
                    json!({"status":"blocked","reason":"via_leg_blocked","legIndex":i,"leg":failure}),
                );
            }
            states = super::ordered::select(candidates, opt.arrive, step + 1 == indices.len());
        }
        let choices: Vec<Value> = states
            .iter()
            .map(|state| state.finish(&json!(via)))
            .collect();
        let mut result = choices[0].clone();
        result["choices"] = Value::Array(choices);
        result["diagnostics"]["orderedSearch"] = json!({"segmentQueries":searches,
            "candidateLimit":super::ordered::LIMIT,"alternatives":"bounded_waypoint_frontier"});
        Ok(result)
    }
    fn route_window(&mut self, q: &Value, window: f64) -> Result<Value> {
        let opt = Options::parse(q)?;
        let step = number(q, "windowStepMinutes", 1., 1., 60.)?;
        // A scheduled window searches shared services only for its final
        // choices when every sample uses the first one's timetable, so the
        // deferred journeys keep their trip indices. `activate` covers a
        // search's end in six-hour blocks from 30:00: earlier arrive-by
        // deadlines never need more, and later departures need none while the
        // last one ends in the first one's block.
        let block = |end: f64| (end.max(108_000.) / 21_600.).ceil();
        let last_end = opt.end + (window / step).floor() * step * 60.;
        let defer = (opt.arrive || block(last_end) <= block(opt.end))
            && flag(q, "sharedLegs", false)?
            && q.get("realtimeSnapshot").is_none()
            && self.query_live.is_none()
            && self.window_shared_legs.is_none();
        if defer {
            self.window_shared_legs = Some(vec![]);
        }
        let sampled = self.route_window_samples(q, window, &opt, step);
        let deferred = if defer {
            self.window_shared_legs.take()
        } else {
            None
        };
        let (choices, first, searches, reused) = sampled?;
        let mut choices = super::alternatives::select(choices, opt.arrive, 5);
        if let Some(deferred) = &deferred {
            self.resolve_shared_legs(choices.iter_mut(), deferred)?;
        }
        // An unsuccessful window retains the original endpoint evidence and
        // failure class instead of fabricating a generic timetable failure.
        let mut result = choices.first().cloned().unwrap_or_else(|| first.unwrap());
        if let Some(deferred) = &deferred {
            self.resolve_shared_legs([&mut result], deferred)?;
        }
        result["choices"] = Value::Array(choices);
        result["window"] = json!({"minutes":window,"stepMinutes":step,"searches":searches,"reusedSamples":reused,
            "coverage":"sampled","direction":if opt.arrive {"earlier_arrival_deadlines"} else {"later_departures"},
            "arrivalSlackMinutes":15,"maximumJourneys":5});
        Ok(result)
    }
    /// Whether a later start that still catches every vehicle of a depart-at
    /// sample adds nothing to it. The later traveler has a subset of the same
    /// journeys, and the earliest arrival is still among them. The sample must
    /// have seen every arrival within the slack. A walk that wins arrives
    /// later with every minute, and may then lose.
    fn reusable_departure(result: &Value) -> bool {
        result["status"] == "ready"
            && result["mode"] == "transit"
            && result["arrivalMinutes"]
                .as_f64()
                .zip(result["diagnostics"]["search"]["endSeconds"].as_f64())
                .is_some_and(|(arrival, end)| {
                    arrival * 60. + super::point::WINDOW_ARRIVAL_SLACK_SECONDS <= end
                })
    }
    /// Each sampled clock's collected choices, the first sample's answer,
    /// and how many samples were searched and reused.
    fn route_window_samples(
        &mut self,
        q: &Value,
        window: f64,
        opt: &Options,
        step: f64,
    ) -> Result<(Vec<Value>, Option<Value>, u32, u32)> {
        let mut choices = vec![];
        let mut first = None;
        let mut searches = 0;
        let mut sample = 0_u32;
        let mut reused = 0_u32;
        // Only the clock varies. Keep the snapshot and its content key local
        // to this window. Activation still checks freshness and service days.
        let mut request = q.clone();
        request.as_object_mut().unwrap().remove("time");
        request["windowMinutes"] = json!(0);
        while sample <= (window / step).floor() as u32 {
            let seconds =
                opt.time + if opt.arrive { -1. } else { 1. } * f64::from(sample) * step * 60.;
            if !(0. ..=345_540.).contains(&seconds) {
                sample += 1;
                continue;
            }
            request["timeMinutes"] = json!(seconds / 60.);
            self.window_catch = 0.;
            let mut result = self.route_options(&request, true)?;
            searches += 1;
            // The latest departure remains optimal for every tighter deadline
            // that this same witness still meets. Every journey found remains
            // the answer for each later start that still catches them all. No
            // timetable or alternative search is needed until then.
            let mut next = sample + 1;
            if opt.arrive
                && result["status"] == "ready"
                && result["legs"]
                    .as_array()
                    .is_some_and(|ls| ls.iter().any(|l| l["kind"] == "ride"))
                && let Some(arrival) = result["arrivalMinutes"].as_f64()
            {
                next = next.max(((opt.time / 60. - arrival) / step).floor().max(0.) as u32 + 1);
            } else if !opt.arrive && Self::reusable_departure(&result) {
                next += (self.window_catch / (step * 60.)).floor() as u32;
            }
            next = next.min((window / step).floor() as u32 + 1);
            reused += next - sample - 1;
            sample = next;
            if let Some(items) = result
                .as_object_mut()
                .unwrap()
                .remove("choices")
                .and_then(|v| match v {
                    Value::Array(items) => Some(items),
                    _ => None,
                })
            {
                choices.extend(items);
            }
            if first.is_none() {
                first = Some(result);
            }
        }
        Ok((choices, first, searches, reused))
    }
    pub fn matrix(&mut self, q: &Value) -> Result<Value> {
        self.matrix_with(q, true)
    }
    pub(super) fn sample_matrix_plan(
        &mut self,
        q: &Value,
        maximum_pairs: usize,
    ) -> Result<SampleMatrix> {
        let opt = Options::parse(q)?;
        let points = |key: &str| -> Result<Vec<Point>> {
            q[key]
                .as_array()
                .ok_or("Matrix endpoints must be arrays")?
                .iter()
                .map(|p| self.point(p))
                .collect()
        };
        let origins = points("origins")?;
        let destinations = points("destinations")?;
        matrix_pair_count(origins.len(), destinations.len())?;
        let (origins, ai) = Self::distinct_points(&origins);
        let (destinations, bi) = Self::distinct_points(&destinations);
        let width = destinations.len();
        if origins.len() * width > maximum_pairs {
            return fail("monteCarlo exceeds the 64 MiB observation limit; reduce pairs or draws");
        }
        let cells = ai
            .iter()
            .flat_map(|&a| bi.iter().map(move |&b| a * width + b))
            .collect();
        let a = self.matrix_candidates(&origins, "origin", &opt)?;
        let b = self.matrix_candidates(&destinations, "destination", &opt)?;
        let walk_seconds = if flag(q, "requireTransitRide", false)? {
            vec![f64::INFINITY; origins.len() * width]
        } else {
            self.matrix_walk_distances(q, &origins, &destinations, &opt)?
                .into_iter()
                .map(|d| d / self.speed * 3.6)
                .collect()
        };
        let exact = origins
            .iter()
            .flat_map(|a| {
                destinations
                    .iter()
                    .map(move |b| a.stop.is_some() || b.stop.is_some())
            })
            .collect();
        Ok(SampleMatrix {
            input: Self::matrix_input(&a, &b, &opt, false),
            walk_seconds,
            exact,
            cells,
            width: origins.len() * width,
        })
    }
    pub(super) fn sample_matrix(&mut self, plan: &SampleMatrix, opt: &Options) -> Result<Vec<f64>> {
        let mut input = plan.input.clone();
        input.departure = opt.start;
        input.horizon = opt.end;
        let result = self
            .timetable
            .as_mut()
            .unwrap()
            .kernel
            .route_matrix_csa(input)?;
        Ok(result
            .times
            .iter()
            .enumerate()
            .map(|(i, &time)| {
                let duration = time - opt.time;
                let walk = plan.walk_seconds[i];
                if !(plan.exact[i] && !duration.is_finite()) && walk <= opt.end - opt.start {
                    duration.min(walk)
                } else {
                    duration
                }
            })
            .collect())
    }
    fn matrix_walk_distances(
        &mut self,
        q: &Value,
        origins: &[Point],
        destinations: &[Point],
        opt: &Options,
    ) -> Result<Vec<f64>> {
        let limit = self.direct_walk_limit(q, opt)?;
        // A street walk cannot beat the straight-line distance. The margin
        // covers quantized street lengths.
        let near = |points: &[Point], others: &[Point]| -> Vec<usize> {
            (0..points.len())
                .filter(|&i| {
                    others.iter().any(|other| {
                        haversine_m(points[i].coordinate, other.coordinate) <= limit * 1.01 + 1.
                    })
                })
                .collect()
        };
        let a = near(origins, destinations);
        let b = near(destinations, origins);
        let mut distances = vec![f64::INFINITY; origins.len() * destinations.len()];
        if !a.is_empty() && !b.is_empty() {
            let walk = self.street.route_street_matrix(StreetMatrixInput {
                origin_coordinates: a.iter().flat_map(|&i| origins[i].coordinate).collect(),
                destination_coordinates: b
                    .iter()
                    .flat_map(|&i| destinations[i].coordinate)
                    .collect(),
                maximum_distance_m: limit,
                disable_cache: Some(opt.disable_cache),
            })?;
            for (k, &distance) in walk.distances_m.iter().enumerate() {
                distances[a[k / b.len()] * destinations.len() + b[k % b.len()]] = distance;
            }
        }
        Ok(distances)
    }
    /// A Matrix; without `evidence`, unreached endpoints are not explained,
    /// as a caller reading durations alone (a Reach grid) needs no reasons.
    pub(super) fn matrix_with(&mut self, q: &Value, evidence: bool) -> Result<Value> {
        if q.get("flex").is_some() {
            return self.matrix_with_flex(q, evidence);
        }
        let opt = Options::parse(q)?;
        let origins = q["origins"].as_array().ok_or("origins must be an array")?;
        let destinations = q["destinations"]
            .as_array()
            .ok_or("destinations must be an array")?;
        matrix_pair_count(origins.len(), destinations.len())?;
        let origins = origins
            .iter()
            .map(|p| self.point(p))
            .collect::<Result<Vec<_>>>()?;
        let destinations = destinations
            .iter()
            .map(|p| self.point(p))
            .collect::<Result<Vec<_>>>()?;
        let mode = q["mode"].as_str().unwrap_or("transit");
        if mode != "transit" {
            return self.street_matrix(q, &origins, &destinations, &opt, mode);
        }
        self.activate(q)?;
        let (search_origins, origin_indices) = Self::distinct_points(&origins);
        let (search_destinations, destination_indices) = Self::distinct_points(&destinations);
        let search_width = search_destinations.len();
        let cells = (search_origins.len() != origins.len()
            || search_destinations.len() != destinations.len())
        .then(|| {
            origin_indices
                .iter()
                .flat_map(|&a| {
                    destination_indices
                        .iter()
                        .map(move |&b| a * search_width + b)
                })
                .collect::<Vec<_>>()
        });
        let a = self.matrix_candidates(&search_origins, "origin", &opt)?;
        let b = self.matrix_candidates(&search_destinations, "destination", &opt)?;
        let include = flag(q, "includeJourneys", false)?;
        let mut result = self
            .timetable
            .as_mut()
            .unwrap()
            .kernel
            .route_matrix_csa(Self::matrix_input(&a, &b, &opt, include))?;
        let mut durations: Vec<f64> = result
            .times
            .iter()
            .map(|t| {
                if opt.arrive {
                    (opt.time - t) / 60.
                } else {
                    (t - opt.time) / 60.
                }
            })
            .collect();
        let include_geometry = flag(q, "includeGeometry", false)?;
        let compact = q["journeyFormat"] == "compact";
        // Compare with walking first, so that no journey is built where the
        // direct walk is as quick. Its distance, if it is taken.
        let walked: Vec<Option<f64>> = if flag(q, "requireTransitRide", false)? {
            vec![None; durations.len()]
        } else {
            self.matrix_walk_distances(q, &search_origins, &search_destinations, &opt)?
                .into_iter()
                .enumerate()
                .map(|(i, distance)| {
                    let minutes = distance / self.speed * 3.6 / 60.;
                    let exact = search_origins[i / search_width].stop.is_some()
                        || search_destinations[i % search_width].stop.is_some();
                    let taken = !(exact && !durations[i].is_finite())
                        && minutes.is_finite()
                        && minutes <= durations[i]
                        && minutes <= (opt.end - opt.start) / 60.;
                    taken.then_some(distance)
                })
                .collect()
        };
        let mut materialization = if self.share_matrix_rides && !compact {
            super::materialize::MatrixMaterializationCache::sharing_rides()
        } else {
            super::materialize::MatrixMaterializationCache::default()
        };
        let mut journeys = result
            .journeys
            .take()
            .map(|mut rows| -> Result<Vec<Value>> {
                // Adjust every journey before materializing any, so the walk
                // paths of many journeys are searched together. Adjusting
                // reads only the timetable, which materializing never changes,
                // and an adjustment error still surfaces at its own row.
                let adjusted: Vec<Result<()>> = rows
                    .iter_mut()
                    .map(|j| {
                        if let Some(journey) = j.as_mut() {
                            let t = self.timetable.as_ref().unwrap();
                            super::corridor::alight_before_return(&t.kernel, &t.links, journey);
                            super::shared_legs::depart_later(t, journey)?;
                            t.kernel.improve_interchanges(journey);
                        }
                        Ok(())
                    })
                    .collect();
                let usable: Vec<bool> = adjusted.iter().map(Result::is_ok).collect();
                let width = search_destinations.len();
                let endpoints = |i: usize| {
                    (
                        [&search_origins[i / width], &search_destinations[i % width]],
                        [&a[i / width], &b[i % width]],
                    )
                };
                let mut values = Vec::with_capacity(rows.len());
                for (i, (j, adjusted)) in rows.iter().zip(adjusted).enumerate() {
                    if include_geometry && !compact && i % WALK_PATHS_AHEAD_JOURNEYS == 0 {
                        let window =
                            (i..rows.len().min(i + WALK_PATHS_AHEAD_JOURNEYS)).filter_map(|k| {
                                let built = usable[k] && walked[k].is_none();
                                let journey = rows[k].as_ref().filter(|_| built)?;
                                let (points, access) = endpoints(k);
                                Some((journey, points, access))
                            });
                        self.search_walk_paths_ahead(window, &opt, &mut materialization);
                    }
                    adjusted?;
                    let Some(j) = j.as_ref().filter(|_| walked[i].is_none()) else {
                        values.push(Value::Null);
                        continue;
                    };
                    values.push(if compact {
                        self.compact_journey(j)?
                    } else {
                        let (points, access) = endpoints(i);
                        self.materialize(
                            j,
                            points,
                            include_geometry,
                            &opt,
                            access,
                            Some(&mut materialization),
                        )?
                    });
                }
                Ok(values)
            })
            .transpose()?;
        for (i, distance) in walked.into_iter().enumerate() {
            let Some(distance) = distance else {
                continue;
            };
            let minutes = distance / self.speed * 3.6 / 60.;
            durations[i] = minutes;
            if let Some(ref mut journeys) = journeys {
                let departure = if opt.arrive {
                    opt.time / 60. - minutes
                } else {
                    opt.time / 60.
                };
                let mut leg = json!({"kind":"walk","fromStopId":null,"toStopId":null,
                    "departureMinutes":departure,"arrivalMinutes":departure+minutes,"durationMinutes":minutes});
                if !compact {
                    leg["distanceMeters"] = json!(distance);
                }
                if include_geometry {
                    let origin = &search_origins[i / search_width];
                    let destination = &search_destinations[i % search_width];
                    let path = self.street.route_path(StreetPathInput {
                        origin_lon: origin.coordinate[0],
                        origin_lat: origin.coordinate[1],
                        destination_lon: destination.coordinate[0],
                        destination_lat: destination.coordinate[1],
                        maximum_distance_m: self.direct_walk_limit(q, &opt)?,
                        maximum_points: 512,
                    })?;
                    if !path.found {
                        return fail("Matrix selected walk could not be materialized");
                    }
                    leg["coordinates"] = json!(walking_coordinates(
                        &path.coordinates,
                        origin.coordinate,
                        destination.coordinate
                    ));
                }
                journeys[i] = json!({"mode":"walk","departureMinutes":departure,"arrivalMinutes":departure+minutes,
                    "durationMinutes":minutes,"distanceMeters":distance,"transfers":0,
                    "walkMinutes":minutes,"rideMinutes":0,"waitMinutes":0,"legs":[leg]});
            }
        }
        // Resolve both transit and direct walking once per distinct pair.
        // Expand only finished answers, retaining the caller's original order.
        if let Some(cells) = &cells {
            if self.public_matrix_encoding.is_none() {
                result.times = cells.iter().map(|&i| result.times[i]).collect();
            }
            durations = cells.iter().map(|&i| durations[i]).collect();
        }
        if let (Some(cells), Some(rows)) = (&cells, &mut journeys)
            && !self.indexed_matrix_journeys
        {
            let mut uses = vec![0usize; rows.len()];
            for &i in cells {
                uses[i] += 1;
            }
            *rows = cells
                .iter()
                .map(|&i| {
                    uses[i] -= 1;
                    if uses[i] == 0 {
                        std::mem::take(&mut rows[i])
                    } else {
                        rows[i].clone()
                    }
                })
                .collect();
        }
        let mut origin_access = serde_json::Map::new();
        for (i, point) in origins.iter().enumerate().filter(|_| evidence) {
            let candidates = &a[origin_indices[i]];
            if candidates.stops.is_empty() {
                origin_access.insert(
                    i.to_string(),
                    self.access_status(point, "origin", candidates, &opt, false)?,
                );
            }
        }
        let mut destination_access = serde_json::Map::new();
        for (i, point) in destinations.iter().enumerate().filter(|_| evidence) {
            let candidates = &b[destination_indices[i]];
            if candidates.stops.is_empty() {
                destination_access.insert(
                    i.to_string(),
                    self.access_status(point, "destination", candidates, &opt, false)?,
                );
            }
        }
        let mut output = json!({"kind":"matrix","mode":mode,"originCount":origins.len(),"destinationCount":destinations.len(),"warnings":self.metadata["routingLimitations"]});
        if let Some(encoding) = self.public_matrix_encoding {
            result.times.clear();
            output["publicDurationsSeconds"] = match encoding {
                vigo_model::MatrixArrayEncoding::Base64 => crate::presentation::pack_durations(
                    durations
                        .iter()
                        .copied()
                        .map(crate::presentation::duration_seconds),
                )?,
                vigo_model::MatrixArrayEncoding::Json => Value::Array(
                    durations
                        .chunks(destinations.len())
                        .map(|row| {
                            Value::Array(
                                row.iter()
                                    .map(|&minutes| {
                                        Value::from(crate::presentation::duration_seconds(minutes))
                                    })
                                    .collect(),
                            )
                        })
                        .collect(),
                ),
            };
        } else {
            output["durationsMinutes"] =
                json!(durations.chunks(destinations.len()).collect::<Vec<_>>());
        }
        output["diagnostics"] = json!(result);
        output["diagnostics"]["matrixReuse"] = json!({
            "requestedPairs":origins.len() * destinations.len(),
            "searchPairs":search_origins.len() * search_destinations.len(),
            "uniqueOrigins":search_origins.len(),
            "uniqueDestinations":search_destinations.len()});
        if let Some(rides) = materialization.take_rides() {
            output["rides"] = Value::Array(rides);
        }
        if !origin_access.is_empty() || !destination_access.is_empty() {
            output["access"] = json!({"origins":origin_access,"destinations":destination_access});
        }
        // Moving Values into rows avoids cloning every leg twice (once for
        // chunking and once through json!'s borrowed serializer).
        if self.indexed_matrix_journeys
            && let (Some(cells), Some(rows)) = (&cells, &mut journeys)
        {
            // Keep the already materialized unique cells across the internal
            // stream boundary. The public projection remains fully expanded.
            output["journeyTable"] = Value::Array(std::mem::take(rows));
            output["journeyIndices"] = json!(cells.chunks(destinations.len()).collect::<Vec<_>>());
            return Ok(output);
        }
        output["journeys"] = journeys.map_or(Value::Null, |journeys| {
            let mut values = journeys.into_iter();
            Value::Array(
                (0..origins.len())
                    .map(|_| Value::Array(values.by_ref().take(destinations.len()).collect()))
                    .collect(),
            )
        });
        Ok(output)
    }
    pub(super) fn street_route(
        &mut self,
        q: &Value,
        origin: &Point,
        destination: &Point,
        opt: &Options,
        mode: &str,
    ) -> Result<Value> {
        // A street trip is one routed path, or for driving a road path between
        // two straight walks from each free endpoint to its road.
        let (legs, diagnostics) = match mode {
            "walk" => {
                let speed = opt.walk_speed.unwrap_or(self.speed);
                let limit = self.direct_walk_limit(q, opt)?;
                let r = self.street.route_path_reusing(
                    StreetPathInput {
                        origin_lon: origin.coordinate[0],
                        origin_lat: origin.coordinate[1],
                        destination_lon: destination.coordinate[0],
                        destination_lat: destination.coordinate[1],
                        maximum_distance_m: limit,
                        maximum_points: 512,
                    },
                    !opt.disable_cache,
                )?;
                if !r.found {
                    return Ok(json!({"status":"blocked","reason":"no_path","mode":mode}));
                }
                (
                    vec![StreetLeg {
                        kind: "walk",
                        seconds: r.distance_m / speed * 3.6,
                        meters: r.distance_m,
                        coordinates: walking_coordinates(
                            &r.coordinates,
                            origin.coordinate,
                            destination.coordinate,
                        ),
                        source: "osm",
                        verified: true,
                        wait_before: 0.,
                    }],
                    serde_json::to_value(&r)?,
                )
            }
            "bike" => {
                self.load_bike()?;
                let clock = self.bike_clock(q, opt)?;
                let bike = self.bike.as_ref().unwrap();
                let route = |bike: &crate::bike::BikeKernel,
                             origin,
                             destination,
                             options,
                             walk,
                             speed,
                             distance,
                             clock| {
                    if opt.arrive {
                        bike.route_arrive_limited(
                            origin,
                            destination,
                            options,
                            walk,
                            speed,
                            distance,
                            clock,
                            Some(opt.time),
                        )
                    } else {
                        bike.route_at(origin, destination, options, walk, speed, distance, clock)
                    }
                };
                let r = route(
                    bike,
                    origin.coordinate,
                    destination.coordinate,
                    bike_options(q)?,
                    opt.walk_m,
                    opt.walk_speed.unwrap_or(self.speed),
                    opt.street_m,
                    clock,
                )?;
                return Self::bike_result(r, opt);
            }
            "drive" => {
                self.load_drive()?;
                let walking_speed_kph = opt.walk_speed.unwrap_or(self.speed);
                let d = self.drive.as_mut().unwrap();
                let (traffic, traffic_diagnostics) =
                    d.traffic(q.get("traffic"), realtime_drive(q))?;
                let r = d.kernel.route_coordinates(DriveCoordinateRouteInput {
                    origin_lon: origin.coordinate[0],
                    origin_lat: origin.coordinate[1],
                    destination_lon: destination.coordinate[0],
                    destination_lat: destination.coordinate[1],
                    maximum_walk_meters: opt.walk_m,
                    walking_speed_kph,
                    maximum_distance_meters: opt.street_m,
                    traffic,
                    nearest_road_only: None,
                })?;
                let mut diagnostics = serde_json::to_value(&r.search)?;
                diagnostics["originRoadMeters"] = json!(r.origin_road_meters);
                diagnostics["destinationRoadMeters"] = json!(r.destination_road_meters);
                diagnostics["maximumWalkMeters"] = json!(opt.walk_m);
                let diagnostics = drive_diagnostics(diagnostics, traffic_diagnostics);
                if r.status != "ready" {
                    return Ok(
                        json!({"status":"blocked","reason":r.reason,"mode":mode,"diagnostics":diagnostics}),
                    );
                }
                let road: Vec<[f64; 2]> = r
                    .drive_coordinates
                    .chunks_exact(2)
                    .map(|p| [p[0], p[1]])
                    .collect();
                let walk = |seconds: Option<f64>, meters: Option<f64>, from, to| StreetLeg {
                    kind: "walk",
                    seconds: seconds.unwrap_or(0.),
                    meters: meters.unwrap_or(0.),
                    coordinates: vec![from, to],
                    source: "coordinate-snap",
                    verified: false,
                    wait_before: 0.,
                };
                let first = walk(
                    r.origin_walk_seconds,
                    r.origin_walk_meters,
                    origin.coordinate,
                    road[0],
                );
                let last = walk(
                    r.destination_walk_seconds,
                    r.destination_walk_meters,
                    road[road.len() - 1],
                    destination.coordinate,
                );
                let drive = StreetLeg {
                    kind: "drive",
                    seconds: r.drive_seconds.ok_or("Missing drive duration")?,
                    meters: r.drive_meters.ok_or("Missing drive distance")?,
                    coordinates: road,
                    source: "osm",
                    verified: true,
                    wait_before: 0.,
                };
                // Sub-meter gaps are rounding, not walks; keep their seconds.
                let mut legs = vec![];
                let mut drive = drive;
                for gap in [&first, &last] {
                    if gap.meters < MINIMUM_CONNECTOR_METERS {
                        drive.seconds += gap.seconds;
                        drive.meters += gap.meters;
                    }
                }
                if first.meters >= MINIMUM_CONNECTOR_METERS {
                    legs.push(first);
                }
                legs.push(drive);
                if last.meters >= MINIMUM_CONNECTOR_METERS {
                    legs.push(last);
                }
                (legs, diagnostics)
            }
            _ => return fail("mode must be transit, walk, drive, or bike"),
        };
        Self::street_result(legs, diagnostics, opt, mode)
    }
    fn street_result(
        legs: Vec<StreetLeg>,
        diagnostics: Value,
        opt: &Options,
        mode: &str,
    ) -> Result<Value> {
        let seconds: f64 = legs.iter().map(|leg| leg.seconds + leg.wait_before).sum();
        let distance: f64 = legs.iter().map(|leg| leg.meters).sum();
        let (departure, arrival) = if opt.arrive {
            (opt.time - seconds, opt.time)
        } else {
            (opt.time, opt.time + seconds)
        };
        if departure < 0. {
            return Ok(json!({"status":"blocked","reason":"before_service_day","mode":mode}));
        }
        let mut clock = departure;
        let legs: Vec<Value> = legs
            .into_iter()
            .map(|leg| {
                clock += leg.wait_before;
                let start = clock;
                clock += leg.seconds;
                json!({"kind":leg.kind,"departureMinutes":start/60.,"arrivalMinutes":clock/60.,
                    "durationMinutes":leg.seconds/60.,"distanceMeters":leg.meters,
                    "coordinates":leg.coordinates,"geometrySource":leg.source,
                    "streetPathVerified":leg.verified})
            })
            .collect();
        Ok(
            json!({"status":"ready","mode":mode,"departureMinutes":departure/60.,"arrivalMinutes":arrival/60.,"durationMinutes":seconds/60.,"distanceMeters":distance,"transfers":0,"legs":legs,"diagnostics":diagnostics}),
        )
    }
    fn bike_result(r: crate::bike::BikeResult, opt: &Options) -> Result<Value> {
        let diagnostics = json!({"algorithm":"bike_movement_cch", "preferenceCost":r.cost,
            "originRoadMeters":r.origin_road_meters,
            "destinationRoadMeters":r.destination_road_meters,
            "unsupportedRestrictions":r.unsupported_restrictions, "elevationModel":"osm_incline_only",
            "timingPolicy":r.timing_policy});
        let mut diagnostics = diagnostics;

        if let Some(limit) = r.max_lts {
            diagnostics["trafficStress"] = json!({"model":"osm_estimated_lts_v1",
                "maximumCyclingLevel":limit,"aboveLimit":"walk_if_permitted"});
        }
        if r.status != "ready" {
            return Ok(
                json!({"status":"blocked","reason":r.reason,"mode":"bike","diagnostics":diagnostics}),
            );
        }
        let legs = r
            .legs
            .into_iter()
            .map(|leg| StreetLeg {
                kind: leg.kind,
                seconds: leg.seconds,
                meters: leg.meters,
                coordinates: leg.coordinates,
                source: leg.source,
                verified: leg.verified,
                wait_before: leg.wait_before_seconds,
            })
            .collect();
        let mut adjusted = opt.clone();
        if opt.arrive && r.end_wait_seconds > 0. {
            adjusted.time -= r.end_wait_seconds;
            diagnostics["arrivalDeadlineMinutes"] = json!(opt.time / 60.);
            diagnostics["earlyArrivalSeconds"] = json!(r.end_wait_seconds);
        }
        Self::street_result(legs, diagnostics, &adjusted, "bike")
    }

    fn bike_via(
        &mut self,
        q: &Value,
        points: &[Value],
        via: &[Value],
        opt: &Options,
    ) -> Result<Value> {
        let coordinates = points
            .iter()
            .map(|p| self.point(p).map(|p| p.coordinate))
            .collect::<Result<Vec<_>>>()?;
        self.load_bike()?;
        let parts = self.bike.as_ref().unwrap().route_through(
            &coordinates,
            bike_options(q)?,
            opt.walk_m,
            opt.walk_speed.unwrap_or(self.speed),
            opt.street_m,
            if opt.arrive {
                None
            } else {
                self.bike_clock(q, opt)?
            },
        )?;
        let seconds = parts
            .iter()
            .flat_map(|r| &r.legs)
            .map(|l| l.seconds + l.wait_before_seconds)
            .sum::<f64>();
        // Arrive-by remains conservative and therefore time-independent. Route
        // forward with full history, then anchor the complete path at arrival.
        let mut time = if opt.arrive {
            opt.time - seconds
        } else {
            opt.time
        };
        let mut state = super::ordered::Candidate::start(time / 60.);
        for (i, part) in parts.into_iter().enumerate() {
            let segment_opt = Options {
                time,
                arrive: false,
                ..*opt
            };
            let piece = Self::bike_result(part, &segment_opt)?;
            if piece["status"] != "ready" {
                return Ok(
                    json!({"status":"blocked","reason":"via_leg_blocked","legIndex":i,"leg":piece}),
                );
            }
            time = piece["arrivalMinutes"].as_f64().unwrap() * 60.;
            state = state.extend(std::sync::Arc::new(piece), false);
        }
        let mut result = state.finish(&json!(via));
        result["diagnostics"]["orderedSearch"] = json!({"segmentQueries":points.len()-1,
            "candidateLimit":1,"alternatives":"sequential_bike_history"});
        result["choices"] = json!([result.clone()]);
        Ok(result)
    }

    pub(super) fn bike_clock(
        &self,
        q: &Value,
        opt: &Options,
    ) -> Result<Option<crate::bike_time::BikeClock>> {
        let Some(date) = q["serviceDate"].as_str() else {
            return Ok(None);
        };
        let zone = self.metadata["agencyTimezone"]
            .as_str()
            .or_else(|| self.zones.name());
        let Some(zone) = zone else {
            return Ok(None);
        };
        Ok(Some(crate::bike_time::BikeClock::service(
            date, zone, opt.time,
        )?))
    }
    fn street_matrix(
        &mut self,
        q: &Value,
        origins: &[Point],
        destinations: &[Point],
        opt: &Options,
        mode: &str,
    ) -> Result<Value> {
        let mut journeys = None;
        let (distances, durations, diagnostics) = match mode {
            "walk" => {
                let speed = opt.walk_speed.unwrap_or(self.speed);
                let input = StreetMatrixInput {
                    origin_coordinates: origins.iter().flat_map(|p| p.coordinate).collect(),
                    destination_coordinates: destinations
                        .iter()
                        .flat_map(|p| p.coordinate)
                        .collect(),
                    maximum_distance_m: self.direct_walk_limit(q, opt)?,
                    disable_cache: Some(opt.disable_cache),
                };
                let (r, paths) = if flag(q, "includeGeometry", false)? {
                    let (r, paths) = self.street.street_matrix_paths(input, 512)?;
                    (r, Some(paths))
                } else {
                    (self.street.route_street_matrix(input)?, None)
                };
                if flag(q, "includeJourneys", false)? {
                    journeys = Some(Self::walk_matrix_journeys(
                        &r.distances_m,
                        paths.as_deref(),
                        [origins, destinations],
                        opt,
                        speed,
                    )?);
                }
                (
                    r.distances_m.clone(),
                    r.distances_m
                        .iter()
                        .map(|d| d / speed * 3.6 / 60.)
                        .collect::<Vec<_>>(),
                    serde_json::to_value(r)?,
                )
            }
            "bike" => {
                self.load_bike()?;
                let clock = self.bike_clock(q, opt)?;
                let bike = self.bike.as_ref().unwrap();
                let options = bike_options(q)?;
                let r = bike.matrix(
                    &origins.iter().map(|p| p.coordinate).collect::<Vec<_>>(),
                    &destinations
                        .iter()
                        .map(|p| p.coordinate)
                        .collect::<Vec<_>>(),
                    options,
                    opt.walk_m,
                    opt.walk_speed.unwrap_or(self.speed),
                    opt.street_m,
                    clock,
                    opt.arrive,
                    // An arrival can start no earlier than its service day.
                    // A departure has no such limit.
                    opt.arrive.then_some(opt.time),
                )?;
                let diagnostics = json!({"algorithm":"bike_movement_cch_matrix",
                    "sharedFields":r.shared_fields,
                    "certifiedPairs":r.certified_pairs,"pointQueries":r.point_queries,
                    "uniqueOrigins":r.unique_origins,"uniqueDestinations":r.unique_destinations,
                    "unsupportedRestrictions":bike.unsupported_restrictions,
                    "elevationModel":"osm_incline_only",
                    "timingPolicy":if clock.is_some() { if opt.arrive {"dated_arrive_by"} else {"dated_roads_and_turns"} } else {"conservative"}});
                (
                    r.meters,
                    r.seconds.into_iter().map(|s| s / 60.).collect(),
                    diagnostics,
                )
            }
            "drive" => {
                self.load_drive()?;
                let walking_speed_kph = opt.walk_speed.unwrap_or(self.speed);
                let d = self.drive.as_mut().unwrap();
                let (traffic, traffic_diagnostics) =
                    d.traffic(q.get("traffic"), realtime_drive(q))?;
                let r = d
                    .kernel
                    .route_coordinate_matrix(DriveCoordinateMatrixInput {
                        origin_coordinates: origins.iter().flat_map(|p| p.coordinate).collect(),
                        destination_coordinates: destinations
                            .iter()
                            .flat_map(|p| p.coordinate)
                            .collect(),
                        maximum_walk_meters: opt.walk_m,
                        walking_speed_kph,
                        maximum_distance_meters: opt.street_m,
                        traffic,
                        durations_only: Some(q["durationsOnly"] == true),
                    })?;
                (
                    r.distances_m.clone(),
                    r.durations_s.iter().map(|v| v / 60.).collect(),
                    drive_diagnostics(serde_json::to_value(r)?, traffic_diagnostics),
                )
            }
            _ => return fail("mode must be transit, walk, drive, or bike"),
        };
        let mut output = json!({"kind":"matrix","mode":mode,"originCount":origins.len(),"destinationCount":destinations.len(),"durationsMinutes":durations.chunks(destinations.len()).collect::<Vec<_>>(),"distancesMeters":distances.chunks(destinations.len()).collect::<Vec<_>>(),"diagnostics":diagnostics});
        if let Some(journeys) = journeys {
            output["journeys"] = Value::Array(journeys);
        }
        Ok(output)
    }
    /// Rows of walking journeys, null where the Matrix reaches no cell. Each
    /// is the walk a Route answers, with the Matrix's own distance; with
    /// `paths`, its line is the cell's street path.
    fn walk_matrix_journeys(
        distances: &[f64],
        paths: Option<&[Option<Vec<f64>>]>,
        [origins, destinations]: [&[Point]; 2],
        opt: &Options,
        speed: f64,
    ) -> Result<Vec<Value>> {
        let journey = |row: usize| -> Result<Value> {
            let width = destinations.len();
            let cells = (row * width..(row + 1) * width).map(|cell| {
                let distance = distances[cell];
                if !distance.is_finite() {
                    return Ok(Value::Null);
                }
                let coordinates = match paths.map(|paths| &paths[cell]) {
                    Some(Some(path)) => walking_coordinates(
                        path,
                        origins[row].coordinate,
                        destinations[cell % width].coordinate,
                    ),
                    Some(None) => return fail("Matrix selected walk could not be materialized"),
                    None => vec![],
                };
                let leg = StreetLeg {
                    kind: "walk",
                    seconds: distance / speed * 3.6,
                    meters: distance,
                    coordinates,
                    source: "osm",
                    verified: true,
                    wait_before: 0.,
                };
                let mut journey = Self::street_result(vec![leg], Value::Null, opt, "walk")?;
                if let Some(fields) = journey.as_object_mut() {
                    fields.remove("diagnostics");
                }
                Ok(journey)
            });
            Ok(Value::Array(cells.collect::<Result<_>>()?))
        };
        // Lines are most of a large Matrix; build its rows in parallel.
        let tasks = (0..origins.len())
            .step_by(WALK_JOURNEY_ROWS_PER_TASK)
            .map(|start| start..origins.len().min(start + WALK_JOURNEY_ROWS_PER_TASK))
            .collect::<Vec<_>>();
        let mut rows = Vec::with_capacity(origins.len());
        for task in crate::map_on_endpoint_pool(&tasks, |rows| {
            rows.clone().map(journey).collect::<Result<Vec<_>>>()
        }) {
            rows.extend(task?);
        }
        Ok(rows)
    }
    fn native(&mut self, q: &Value) -> Result<Value> {
        let mut input = q["input"].clone();
        macro_rules! call {
            ($kernel:expr,$method:ident) => {
                serde_json::to_value($kernel.$method(serde_json::from_value(input)?)?)?
            };
        }
        let operation = q["operation"].as_str().ok_or("native requires operation")?;
        if operation.starts_with("street.")
            || operation.starts_with("access.")
            || (operation.starts_with("timetable.") && operation != "timetable.prepare")
        {
            self.ensure_pedestrian_hierarchy()?;
        }
        let result = match operation {
            "street.prepare" => json!({"ready":true}),
            "bike.prepare" => {
                self.load_bike()?;
                self.bike
                    .as_ref()
                    .unwrap()
                    .prepare_cch(bike_options(&input)?)?;
                json!({"ready":true})
            }
            "drive.prepare" => {
                self.load_drive()?;
                json!({"ready":true})
            }
            "places.describe" => serde_json::to_value(crate::place_describe::describe_batch(
                self.street_directory
                    .join("street-index.sqlite")
                    .to_str()
                    .ok_or("City path must be UTF-8")?,
                self.routing_db.to_str().ok_or("City path must be UTF-8")?,
                serde_json::from_value(input)?,
            )?)?,
            "street.path" => call!(self.street, route_path),
            "street.matrix" => call!(self.street, route_street_matrix),
            "street.surface" => call!(self.street, street_surface),
            "street.connectors" => call!(self.street, timed_connectors),
            "access.endpoint" => call!(self.street, route_endpoint),
            "access.endpoints" => call!(self.street, route_endpoints),
            "drive.route" | "drive.matrix" => {
                self.load_drive()?;
                let drive = self.drive.as_mut().unwrap();
                if input.get("traffic").is_some_and(|v| !v.is_null()) {
                    let (traffic, _) = drive.traffic(input.get("traffic"), false)?;
                    input["traffic"] = serde_json::to_value(traffic)?;
                }
                let k = &mut drive.kernel;
                if operation == "drive.route" {
                    call!(k, route_exact)
                } else {
                    call!(k, route_matrix)
                }
            }
            "realtime.compile" => {
                serde_json::to_value(compile_realtime_timetable(serde_json::from_value(input)?)?)?
            }
            _ => {
                if operation == "timetable.prepare" {
                    self.activate_with_streets(q, false)?;
                } else {
                    self.activate(q)?;
                }
                let t = self.timetable.as_mut().unwrap();
                match operation {
                    "timetable.prepare" => json!({"ready":true,
                        "activationMs":self.timetable_activation_ms,
                        "preparation":self.timetable_preparation_profile}),
                    "timetable.identifiers" => {
                        json!({"stopIds":&*t.stop_ids,"tripIds":&*t.trip_ids,"routeIds":&*t.route_ids,"accessMemberStopIds":self.members})
                    }
                    "timetable.route" => call!(t.kernel, route_scalar_csa),
                    "timetable.arrive_by" => call!(t.kernel, route_arrive_by_csa),
                    "timetable.matrix" => call!(t.kernel, route_matrix_csa),
                    "timetable.many" => call!(t.kernel, route_many_csa),
                    "timetable.arrive_by_many" => call!(t.kernel, route_arrive_by_many_csa),
                    "timetable.pareto" => call!(t.kernel, route_pareto_round_csa),
                    "timetable.overlay" => call!(t.kernel, route_overlay_many_csa),
                    _ => return fail("Unknown native operation"),
                }
            }
        };
        Ok(json!({"operation":operation,"result":result}))
    }
}

impl super::city::Drive {
    fn traffic(
        &mut self,
        value: Option<&Value>,
        automatic: bool,
    ) -> Result<(Option<DriveTrafficInput>, Value)> {
        let snapshot = if let Some(value) = value.filter(|v| !v.is_null()) {
            let fingerprint = self.image.header["identity"]["sourceFingerprint"]
                .as_str()
                .ok_or("Missing street fingerprint")?;
            self.kernel.compile_traffic(value, fingerprint)?
        } else if automatic && value.is_none() {
            let Some(snapshot) = &self.automatic_traffic else {
                return Ok((
                    None,
                    json!({"status":"unavailable_fallback","source":"ndw-datex2-v3-avg"}),
                ));
            };
            snapshot.clone()
        } else {
            return Ok((None, Value::Null));
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis() as i64;
        let mut admission = snapshot.admission(now).map_err(std::io::Error::other)?;
        let input = (admission["status"] == "applied").then(|| DriveTrafficInput {
            snapshot_key: snapshot.weights.snapshot_key.clone(),
            edge_indices: snapshot.weights.edge_indices.clone(),
            edge_time_units: snapshot.weights.edge_time_units.clone(),
        });
        admission.as_object_mut().unwrap().remove("cacheKey");
        Ok((input, admission))
    }
}
// Reserve time at the final destination without modifying vehicle events or
// moving the query's earliest departure. This is deliberately not a calibrated
// probability model. Matrix durations retain deadline minus departure.
fn arrival_reserve(command: &str, q: &Value) -> Result<Option<(Value, Value)>> {
    let Some(value) = q.get("arrivalBufferMinutes") else {
        return Ok(None);
    };
    let minutes = value
        .as_u64()
        .filter(|&n| n <= 60)
        .ok_or("arrivalBufferMinutes must be an integer from 0 to 60")?;
    if minutes == 0 {
        return Ok(None);
    }
    if !["route", "matrix"].contains(&command)
        || q["mode"].as_str().unwrap_or("transit") != "transit"
        || !matches!(q["timePreference"].as_str(), Some("arrive" | "arrive_by"))
    {
        return fail("arrivalBufferMinutes requires an arrive-by Transit Route or Matrix");
    }
    if ["via", "waypoints"].iter().any(|key| {
        q.get(key)
            .is_some_and(|v| v.as_array().is_none_or(|v| !v.is_empty()))
    }) {
        return fail("arrivalBufferMinutes with transit waypoints is not supported");
    }
    let opt = Options::parse(q)?;
    let seconds = minutes as f64 * 60.;
    let horizon = number(q, "horizonMinutes", 480., 1., 2880.)?;
    if opt.time < seconds {
        return fail("The arrival deadline must be at least arrivalBufferMinutes");
    }
    if horizon - (minutes as f64) < 1. {
        return fail("horizonMinutes must exceed arrivalBufferMinutes by at least one minute");
    }
    let mut effective = q.clone();
    if q["time"].is_string() {
        // Keep an integral-second clock exact. Converting 08:32:03 through
        // floating-point minutes can turn its deadline into 30722.999999999996
        // and incorrectly exclude a vehicle arriving at that very second.
        let target = (opt.time - seconds) as u32;
        effective["time"] = json!(format!(
            "{}:{:02}:{:02}",
            target / 3600,
            target / 60 % 60,
            target % 60
        ));
    } else {
        effective.as_object_mut().unwrap().remove("time");
        let time = q.get("timeMinutes").unwrap_or(&q["time"]).as_f64().unwrap();
        effective["timeMinutes"] = json!(time - minutes as f64);
    }
    effective["horizonMinutes"] = json!(horizon - minutes as f64);
    effective["arrivalBufferMinutes"] = json!(0);
    let diagnostics = json!({"method":"explicit_time_reserves","calibratedProbability":false,
        "arrivalBufferMinutes":minutes,"minimumTransferBufferMinutes":q.get("minimumTransferBufferMinutes").unwrap_or(&json!(0)),
        "requestedArrivalMinutes":opt.time/60.,"planningArrivalMinutes":(opt.time-seconds)/60.});
    Ok(Some((effective, diagnostics)))
}

// Realtime transit queries without their own snapshot use the server's.
fn uses_live_snapshot(command: &str, q: &Value) -> bool {
    (matches!(command, "route" | "matrix" | "reach" | "isochrone")
        || (command == "native" && q["operation"] == "timetable.prepare"))
        && q.get("realtimeSnapshot").is_none()
        && q["mode"].as_str().unwrap_or("transit") == "transit"
        && q.get("routingDataMode")
            .or_else(|| q.get("dataMode"))
            .is_some_and(|v| v == "realtime")
}
/// A stop no walking path reached, with its straight-line distance to the point.
fn nearest_stop_evidence(stop: &super::city::Stop, meters: f64) -> Value {
    let name = if stop.name.is_empty() {
        &stop.id
    } else {
        &stop.name
    };
    json!({"id":stop.id,"name":name,"distanceKm":meters.round() / 1000.,"distanceKind":"straight_line"})
}
pub(super) fn validate_request(command: &str, q: &Value, polling: bool, live: bool) -> Result<()> {
    let common = [
        "kind",
        "monteCarlo",
        "wheelchair",
        "flex",
        "bike",
        "id",
        "serviceDate",
        "serviceDay",
        "time",
        "timeMinutes",
        "timePreference",
        "mode",
        "maxWalkKm",
        "maxStreetKm",
        "maxTransfers",
        "horizonMinutes",
        "allowStreetTransfers",
        "minimumTransferBufferMinutes",
        "arrivalBufferMinutes",
        "disableCache",
        "requireTransitRide",
        "allowLongWalk",
        "walkSpeedKph",
        "routingDataMode",
        "dataMode",
        "realtimeSnapshot",
        "realtimeGeneration",
        "traffic",
        "requireCompleteServiceCoverage",
        "sourceScopes",
        "deadlineMs",
    ];
    let specific: &[&str] = match command {
        "route" => &[
            "origin",
            "destination",
            "via",
            "waypoints",
            "windowMinutes",
            "windowStepMinutes",
            "alternatives",
            "alternativeRanking",
            "journeyPolicy",
            "alternativeSlackMinutes",
            "sharedLegs",
            "windowChoices",
            "expandedWalkKm",
            "includeEarliestTransit",
            "scenario",
        ],
        "matrix" => &[
            "arrayEncoding",
            "origins",
            "destinations",
            "includeJourneys",
            "includeGeometry",
            "journeyFormat",
        ],
        "reach" | "isochrone" => &[
            "reachFormat",
            "origin",
            "destination",
            "cutoffsMinutes",
            "rasterSize",
            "extentRadiusKm",
            "bounds",
            "walkSpeedKph",
            "includeStreetEdges",
            "surfaceSampling",
            "includeNodes",
            "scenario",
            "surfaceReuse",
            "arrayEncoding",
            "includeDisplaySurface",
        ],
        "native" => &["operation", "input"],
        "compare" => &["before", "after"],
        _ => &[],
    };
    for key in q.as_object().unwrap().keys() {
        if !common.contains(&key.as_str()) && !specific.contains(&key.as_str()) {
            return fail(format!("Unknown {command} option: {key}"));
        }
    }
    if let Some(flex) = q.get("flex") {
        let _: vigo_model::FlexOptions = serde_json::from_value(flex.clone())?;
        if !matches!(command, "route" | "matrix") {
            return fail("Flex currently supports Route and Matrix; Reach is not yet supported");
        }
    }
    for (left, right) in [
        ("time", "timeMinutes"),
        ("via", "waypoints"),
        ("dataMode", "routingDataMode"),
    ] {
        if q.get(left).is_some() && q.get(right).is_some() {
            return fail(format!("Supply {left} or {right}, not both"));
        }
    }
    for key in ["mode", "timePreference", "serviceDate", "serviceDay"] {
        if q.get(key).is_some_and(|v| !v.is_string()) {
            return fail(format!("{key} must be a string"));
        }
    }
    if q.get("mode")
        .is_some_and(|v| !["transit", "walk", "drive", "bike"].iter().any(|m| v == *m))
    {
        return fail("mode must be transit, walk, drive, or bike");
    }
    if q.get("timePreference").is_some_and(|v| {
        !["depart_at", "arrive_by", "depart", "arrive"]
            .iter()
            .any(|m| v == *m)
    }) {
        return fail("timePreference must be depart_at or arrive_by");
    }
    if !["route", "matrix", "reach", "isochrone", "native"].contains(&command) {
        for key in q.as_object().unwrap().keys() {
            if !["kind", "id"].contains(&key.as_str()) && !specific.contains(&key.as_str()) {
                return fail(format!("{key} does not apply to {command}"));
            }
        }
    }
    for name in [
        "allowStreetTransfers",
        "disableCache",
        "requireTransitRide",
        "allowLongWalk",
        "requireCompleteServiceCoverage",
    ] {
        flag(q, name, true)?;
    }
    let mode = q["mode"].as_str().unwrap_or("transit");
    if q.get("bike").is_some() || mode == "bike" {
        if mode != "bike" || !matches!(command, "route" | "matrix" | "reach" | "isochrone") {
            return fail("bike options require Bike Route, Matrix or Reach");
        }
        bike_options(q)?;
    }
    if command == "matrix" {
        let journeys = flag(q, "includeJourneys", false)?;
        let geometry = flag(q, "includeGeometry", false)?;
        if journeys && !matches!(mode, "transit" | "walk") {
            return fail("Matrix journeys require transit or walk mode");
        }
        if geometry && !journeys {
            return fail("includeGeometry requires includeJourneys");
        }
        if let Some(format) = q.get("journeyFormat") {
            if format != "full" && format != "compact" {
                return fail("journeyFormat must be full or compact");
            }
            if !journeys || mode != "transit" {
                return fail("journeyFormat requires transit includeJourneys");
            }
            if geometry && format == "compact" {
                return fail("Compact journeys do not include geometry; use journeyFormat full");
            }
        }
    }
    if !["walk", "drive", "bike"].contains(&mode)
        && !["reach", "isochrone"].contains(&command)
        && q.get("walkSpeedKph").is_some()
    {
        return fail("walkSpeedKph applies to Walk/Drive Route/Matrix and Reach");
    }
    if ["reach", "isochrone"].contains(&command) {
        for key in [
            "horizonMinutes",
            "maxStreetKm",
            "requireTransitRide",
            "allowLongWalk",
        ] {
            if q.get(key).is_some() {
                return fail(format!("{key} does not apply to Reach"));
            }
        }
    }
    if q.get("realtimeSnapshot").is_some()
        && (!matches!(command, "route" | "matrix" | "reach" | "isochrone") || mode != "transit")
    {
        return fail("Realtime transit snapshots are supported by transit Route, Matrix and Reach");
    }
    if q.get("traffic").is_some() && (mode != "drive" || !["route", "matrix"].contains(&command)) {
        return fail("Traffic is supported by Drive Route and Drive Matrix");
    }
    let data_mode = q.get("routingDataMode").or_else(|| q.get("dataMode"));
    if let Some(value) = data_mode {
        if value != "scheduled" && value != "realtime" {
            return fail("dataMode must be scheduled or realtime");
        }
        if value == "scheduled"
            && (q.get("realtimeSnapshot").is_some() || q.get("traffic").is_some())
        {
            return fail("Scheduled mode cannot apply realtime or traffic input");
        }
        if value == "realtime"
            && q.get("realtimeSnapshot").is_none()
            && q.get("traffic").is_none()
            && !(polling && mode == "drive" && matches!(command, "route" | "matrix"))
            && !(live && uses_live_snapshot(command, q))
        {
            return fail("Realtime mode requires a supplied snapshot");
        }
    }
    Ok(())
}

// Street kernels return graph geometry. Public walking journeys also retain
// the requested endpoints, including a valid two-point zero-length line.
/// Gaps shorter than this between a point and its road are not published as
/// separate walks.
const MINIMUM_CONNECTOR_METERS: f64 = 0.5;

struct StreetLeg {
    kind: &'static str,
    seconds: f64,
    meters: f64,
    coordinates: Vec<[f64; 2]>,
    source: &'static str,
    verified: bool,
    wait_before: f64,
}

fn walking_coordinates(raw: &[f64], origin: [f64; 2], destination: [f64; 2]) -> Vec<[f64; 2]> {
    let mut points = Vec::with_capacity(raw.len() / 2 + 2);
    points.push(origin);
    for point in raw
        .chunks_exact(2)
        .map(|p| [p[0], p[1]])
        .chain([destination])
    {
        if points
            .last()
            .is_none_or(|p| (p[0] - point[0]).abs() > 1e-10 || (p[1] - point[1]).abs() > 1e-10)
        {
            points.push(point);
        }
    }
    *points.last_mut().unwrap() = destination;
    if points.len() == 1 {
        points.push(destination);
    }
    points
}

fn realtime_drive(q: &Value) -> bool {
    q.get("routingDataMode")
        .or_else(|| q.get("dataMode"))
        .is_some_and(|v| v == "realtime")
}
fn drive_diagnostics(mut value: Value, traffic: Value) -> Value {
    if !traffic.is_null() {
        value["traffic"] = traffic;
    }
    value
}

pub(super) fn bike_options(q: &Value) -> Result<crate::bike::BikeOptions> {
    let options: crate::bike::BikeOptions = match q.get("bike") {
        Some(value) => serde_json::from_value(value.clone())?,
        None => Default::default(),
    };
    options.validate()?;
    Ok(options)
}

#[cfg(test)]
mod reserve_tests {
    use super::*;

    #[test]
    fn arrival_reserves_preserve_second_precision_and_original_start() {
        for clock in ["08:37:03", "08:37:01", "24:37:59", "71:59:59"] {
            let q = json!({"time":clock,"timePreference":"arrive_by","horizonMinutes":120,"arrivalBufferMinutes":5});
            let before = Options::parse(&q).unwrap();
            let (effective, _) = arrival_reserve("route", &q).unwrap().unwrap();
            let after = Options::parse(&effective).unwrap();
            assert_eq!(after.end, before.end - 300.);
            assert_eq!(after.start, before.start);
        }
    }
}

#[cfg(test)]
mod window_reuse_tests {
    use super::*;

    #[test]
    fn only_a_transit_sample_that_saw_its_whole_slack_is_reused() {
        let sample = |mode: &str, end: f64| {
            json!({"status":"ready","mode":mode,"arrivalMinutes":520.,
                "diagnostics":{"search":{"endSeconds":end}}})
        };
        let end = 520. * 60. + 900.;
        assert!(City::reusable_departure(&sample("transit", end)));
        assert!(!City::reusable_departure(&sample("transit", end - 1.)));
        assert!(!City::reusable_departure(&sample("walk", end)));
        assert!(!City::reusable_departure(
            &json!({"status":"blocked","mode":"transit"})
        ));
    }
}
