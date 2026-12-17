//! Studio's Route response, presented by the engine.
//!
//! Studio's server presents a detailed Route Result as Studio's journey plans
//! (`src/server/studio-route-plans.mjs`). A Studio request may carry that
//! presentation's inputs as `studio`: the engine then writes the plans
//! itself, byte for byte what the server's `JSON.stringify` writes, and the
//! server forwards them without parsing the Result and serializing the plans
//! again. A Result outside what this module reproduces is answered as before,
//! and the server presents it.
//!
//! Studio measures a coordinate snap's straight hop with JavaScript's
//! trigonometry, which Rust's does not match bit for bit. The body holds a
//! placeholder for each such distance and the answer lists the hop's
//! endpoints, for the server to measure and write in.

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write as _;

/// A presented response: Studio's body, with a placeholder for the distance of
/// each coordinate snap in `connectors` (origin and attachment, longitude
/// first).
pub(crate) struct Presented {
    pub body: Vec<u8>,
    pub connectors: Vec<[f64; 4]>,
}

/// Studio's plans for the detailed `trace`, or `None` when the server must
/// present it. `inputs` is the JSON the server sends as `studio`.
pub(crate) fn present(trace: &Value, inputs: &str) -> Option<Presented> {
    let inputs: Inputs = serde_json::from_str(inputs).ok()?;
    let studio = Studio {
        body: Fields::new(&inputs.body)?,
        context: Fields::new(&inputs.context)?,
        policy: serde_json::from_str(inputs.walking_policy.get()).ok()?,
        policy_text: inputs.walking_policy.get(),
        direct_walk_limit_km: inputs.direct_walk_limit_km.get(),
        horizon_minutes: inputs.horizon_minutes.get(),
        connectors: RefCell::default(),
    };
    let response = studio.response(trace)?;
    let mut body = Vec::with_capacity(64 << 10);
    write_object(&mut body, &response);
    Some(Presented {
        body,
        connectors: studio.connectors.into_inner(),
    })
}

/// The server's presentation inputs. Every value keeps the text the server
/// wrote, so a value it echoes keeps its key order and number spelling.
#[derive(Deserialize)]
struct Inputs<'a> {
    #[serde(borrow)]
    body: HashMap<Cow<'a, str>, &'a RawValue>,
    #[serde(borrow)]
    context: HashMap<Cow<'a, str>, &'a RawValue>,
    #[serde(borrow, rename = "walkingPolicy")]
    walking_policy: &'a RawValue,
    #[serde(borrow, rename = "directWalkLimitKm")]
    direct_walk_limit_km: &'a RawValue,
    #[serde(borrow, rename = "horizonMinutes")]
    horizon_minutes: &'a RawValue,
}

/// An input object's fields, as text to echo and as values to read.
struct Fields<'a>(HashMap<Cow<'a, str>, (&'a str, Value)>);

impl<'a> Fields<'a> {
    fn new(raw: &HashMap<Cow<'a, str>, &'a RawValue>) -> Option<Self> {
        raw.iter()
            .map(|(key, text)| {
                let value = serde_json::from_str(text.get()).ok()?;
                Some((key.clone(), (text.get(), value)))
            })
            .collect::<Option<_>>()
            .map(Self)
    }
    /// The field's value; `None` is JavaScript's `undefined`.
    fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).map(|(_, value)| value)
    }
    /// The field as the server would write it.
    fn echo(&self, key: &str) -> J<'_> {
        self.0.get(key).map_or(J::Undef, |(text, _)| J::Text(text))
    }
    /// `field ?? fallback`, as the server would write it.
    fn echo_or<'s>(&'s self, key: &str, fallback: J<'s>) -> J<'s> {
        match self.0.get(key) {
            Some((text, value)) if !value.is_null() => J::Text(text),
            _ => fallback,
        }
    }
    /// A primitive nested field as the server would write it; objects are not
    /// echoed, since their key order is lost.
    fn primitive<'s>(&'s self, value: Option<&'s Value>) -> Option<J<'s>> {
        match value {
            None => Some(J::Undef),
            Some(Value::Array(_) | Value::Object(_)) => None,
            Some(value) => Some(J::Raw(value)),
        }
    }
}

/// A JavaScript value as the server builds it. Objects keep insertion order
/// and overwrite a key in place; a key set to `undefined` keeps its place but
/// is not written.
#[derive(Clone)]
enum J<'s> {
    Undef,
    Null,
    Bool(bool),
    Num(f64),
    Str(Cow<'s, str>),
    Arr(Vec<J<'s>>),
    Obj(Obj<'s>),
    /// A value of the detailed Result.
    Raw(&'s Value),
    /// JSON text the server wrote.
    Text(&'s str),
    /// The distance of the numbered coordinate snap.
    Connector(usize),
}

#[derive(Clone, Default)]
struct Obj<'s>(Vec<(&'s str, J<'s>)>);

impl<'s> Obj<'s> {
    fn set(&mut self, key: &'s str, value: J<'s>) {
        match self.0.iter_mut().find(|(name, _)| *name == key) {
            Some(slot) => slot.1 = value,
            None => self.0.push((key, value)),
        }
    }
    fn get(&self, key: &str) -> &J<'s> {
        self.0
            .iter()
            .find(|(name, _)| *name == key)
            .map_or(&J::Undef, |(_, value)| value)
    }
    /// `{...this, ...other}`.
    fn spread(&mut self, other: Obj<'s>) {
        for (key, value) in other.0 {
            self.set(key, value);
        }
    }
    /// `{...this, ...value}` for a value of the Result. Strings and arrays
    /// would spread their indices; they are not presented here.
    fn spread_raw(&mut self, value: Option<&'s Value>) -> Option<()> {
        match value {
            None | Some(Value::Null | Value::Bool(_) | Value::Number(_)) => Some(()),
            Some(Value::Object(map)) => {
                for (key, item) in js_entries(map) {
                    self.set(key, J::Raw(item));
                }
                Some(())
            }
            Some(_) => None,
        }
    }
}

macro_rules! obj {
    ($($key:literal : $value:expr),* $(,)?) => {{
        let mut object = Obj::default();
        $(object.set($key, $value);)*
        object
    }};
}

impl<'s> J<'s> {
    fn s(text: &'static str) -> Self {
        J::Str(Cow::Borrowed(text))
    }
    fn raw(value: Option<&'s Value>) -> Self {
        value.map_or(J::Undef, J::Raw)
    }
    fn is_nullish(&self) -> bool {
        match self {
            J::Undef | J::Null => true,
            J::Raw(value) => value.is_null(),
            J::Text(text) => *text == "null",
            _ => false,
        }
    }
    /// `this ?? fallback`.
    fn or(self, fallback: J<'s>) -> J<'s> {
        if self.is_nullish() { fallback } else { self }
    }
    fn truthy(&self) -> bool {
        match self {
            J::Undef | J::Null => false,
            J::Bool(b) => *b,
            J::Num(x) => *x != 0.0 && !x.is_nan(),
            J::Str(s) => !s.is_empty(),
            J::Raw(value) => truthy(Some(value)),
            J::Arr(_) | J::Obj(_) | J::Text(_) | J::Connector(_) => true,
        }
    }
    /// `Number(this)`, for the numbers Studio adds up.
    fn number(&self) -> f64 {
        match self {
            J::Num(x) => *x,
            J::Raw(value) => number(Some(value)).unwrap_or(f64::NAN),
            J::Bool(b) => f64::from(u8::from(*b)),
            J::Null => 0.,
            _ => f64::NAN,
        }
    }
    /// `this === text`.
    fn is(&self, text: &str) -> bool {
        match self {
            J::Str(s) => s == text,
            J::Raw(Value::String(s)) => s == text,
            _ => false,
        }
    }
    /// `this === true`.
    fn is_true(&self) -> bool {
        matches!(self, J::Bool(true) | J::Raw(Value::Bool(true)))
    }
    /// `String(this)` for a primitive.
    fn string(&self) -> Option<String> {
        match self {
            J::Undef => Some("undefined".into()),
            J::Null => Some("null".into()),
            J::Bool(b) => Some(b.to_string()),
            J::Num(x) => Some(number_string(*x)),
            J::Str(s) => Some(s.to_string()),
            J::Raw(value) => value_string(value),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// The server's presentation, function by function.

const WALKING_SPEED_KPH: f64 = 4.8;

struct Studio<'a> {
    body: Fields<'a>,
    context: Fields<'a>,
    policy: Value,
    policy_text: &'a str,
    direct_walk_limit_km: &'a str,
    horizon_minutes: &'a str,
    connectors: RefCell<Vec<[f64; 4]>>,
}

const MODES: [&str; 3] = ["walk", "drive", "bike"];

impl Studio<'_> {
    fn mode_is(&self, mode: &str) -> bool {
        self.body.get("mode").is_some_and(|m| m == mode)
    }
    fn arrive(&self) -> bool {
        self.body
            .get("timePreference")
            .is_some_and(|p| p == "arrive")
    }
    fn point(&self, key: &str) -> Option<&Value> {
        self.body.get(key)
    }

    /// `studioRouteResponse(onServiceDate(trace, …))`, with each plan decorated.
    fn response<'s>(&'s self, trace: &'s Value) -> Option<Obj<'s>> {
        let trace_ref = Some(trace);
        if !trace.is_object() {
            return None;
        }
        // A Result whose clocks run on another service day is shifted onto
        // the requested one; the server does that.
        let executed =
            nullish(at(trace_ref, "clockDate")).or(nullish(at(trace_ref, "serviceDate")));
        let requested = self.body.get("serviceDate");
        if truthy(executed) && truthy(requested) && !strict_eq(executed, requested) {
            return None;
        }
        // Arrival windows, live data, waypoints, depart-now and wheelchair
        // decoration are presented by the server.
        if earlier_arrivals(trace)
            || at(trace_ref, "dataMode").is_some_and(|m| m == "realtime")
            || self
                .body
                .get("routingDataMode")
                .is_some_and(|m| m == "realtime")
            || self
                .body
                .get("waypoints")
                .is_some_and(|w| !w.is_null() && w.as_array().is_none_or(|w| !w.is_empty()))
            || self.body.get("departNow").is_some_and(|d| d == true)
            || truthy(self.body.get("wheelchair"))
        {
            return None;
        }
        let raws: Vec<&Value> = match at(trace_ref, "choices") {
            Some(Value::Array(choices)) if !choices.is_empty() => choices.iter().collect(),
            _ => vec![trace],
        };
        let mut plans = Vec::with_capacity(raws.len());
        for raw in raws {
            if let Some(plan) = self.studio_plan(raw, trace)? {
                plans.push(plan);
            }
        }
        // Each plan already reports its routing status and its schema, so
        // the server's decoration leaves it as it is.
        for plan in &plans {
            let J::Obj(diagnostics) = plan.get("diagnostics") else {
                return None;
            };
            if diagnostics.get("routingStatus").is_nullish()
                || !diagnostics
                    .get("routingStatusSchemaVersion")
                    .is("vigo.routing.status.v1")
            {
                return None;
            }
        }
        let index = number(Some(
            nullish(at(trace_ref, "selectedChoice")).unwrap_or(&*ZERO),
        ))?;
        // `choices[index] ?? choices[0]`.
        let selected = if index.fract() == 0. && index >= 0. && index < plans.len() as f64 {
            index as usize
        } else {
            0
        };
        let selected_id = plans
            .get(selected)
            .map_or(J::Undef, |plan| plan.get("id").clone());
        let mut response = obj! {
            "choices": J::Arr(plans.into_iter().map(J::Obj).collect()),
            "selectedPlanId": selected_id,
        };
        if truthy(at(trace_ref, "earliestTransit")) {
            response.set("earliestTransit", J::raw(at(trace_ref, "earliestTransit")));
        }
        Some(response)
    }

    /// `studioPlan`. The inner `None` is a plan the server filters out.
    fn studio_plan<'s>(&'s self, raw: &'s Value, trace: &'s Value) -> Option<Option<Obj<'s>>> {
        let raw = (!raw.is_null()).then_some(raw);
        let ready = at(raw, "status").is_some_and(|s| s == "ready");
        if (self.mode_is("walk") || self.mode_is("drive")) && !ready {
            return self.street_failure(raw, trace).map(Some);
        }
        if !ready {
            return self.blocked_plan(raw, trace).map(Some);
        }
        let raw = raw?;
        if MODES
            .iter()
            .any(|mode| at(Some(raw), "mode").is_some_and(|m| m == *mode))
        {
            return self.street_plan(raw, trace);
        }
        match self.transit_plan(raw, trace, false)? {
            Some(plan) => Some(Some(plan)),
            None => self.blocked_plan(Some(raw), trace).map(Some),
        }
    }

    /// `realtimeRouting` is not presented here; `resultDiagnostics`.
    fn result_diagnostics<'s>(&'s self, trace: &'s Value) -> Option<Obj<'s>> {
        let trace_ref = Some(trace);
        let arrive = self.arrive();
        let service_date = J::raw(at(trace_ref, "serviceDate"))
            .or(self.body.echo("serviceDate"))
            .or(J::Null);
        let mut out = obj! {
            "serviceDay": self.body.echo_or("serviceDay", J::s("weekday")),
            "serviceDate": service_date.clone(),
            "requestedServiceDate": service_date.clone(),
            "resolvedServiceDate": service_date.clone(),
            "serviceDateFallbackApplied": J::Bool(false),
            "walkingNetwork": J::s("osm"),
        };
        if truthy(at(trace_ref, "walkingAccessPermission")) {
            out.set(
                "walkingAccessPermission",
                J::raw(at(trace_ref, "walkingAccessPermission")),
            );
        }
        out.set("walkingSpeedKph", J::Num(WALKING_SPEED_KPH));
        out.set("routingDataMode", J::s("scheduled"));
        out.set(
            "routingDataProvenance",
            J::Obj(self.provenance(trace, service_date, arrive)?),
        );
        out.set(
            "dataSemantics",
            self.context
                .echo_or("dataSemantics", J::Obj(Obj::default())),
        );
        let total = number(Some(
            nullish(at(at(trace_ref, "timing"), "totalMs")).unwrap_or(&*ZERO),
        ))?;
        let mut stats = obj! { "queryMs": J::Num(fixed_number(total, 3)) };
        if let Some(Value::Number(ns)) = at(at(at(trace_ref, "diagnostics"), "native"), "queryNs")
            && let Some(ns) = ns.as_f64()
            && ns.is_finite()
        {
            stats.set("engineQueryMs", J::Num(fixed_number(ns / 1e6, 3)));
        }
        out.set("searchStats", J::Obj(stats));
        out.set("routingStatus", J::s("ready"));
        out.set("routingStatusSchemaVersion", J::s("vigo.routing.status.v1"));
        out.set("methodState", J::s("complete"));
        out.set("runtime", J::s("rust"));
        Some(out)
    }

    /// `provenance` for a scheduled request.
    fn provenance<'s>(
        &'s self,
        trace: &'s Value,
        service_date: J<'s>,
        arrive: bool,
    ) -> Option<Obj<'s>> {
        let trace_ref = Some(trace);
        let body = &self.body;
        let bike = self.mode_is("bike");
        let mut search = obj! {
            "travelMode": body.echo_or("mode", J::s("transit")),
            "objective": J::s(if bike { "minimum_bicycle_preference_cost" } else { "earliest_arrival" }),
        };
        if bike {
            let options = body.get("bike");
            search.set(
                "bike",
                J::Obj(obj! {
                    "profile": body.primitive(nullish(at(options, "profile")))?.or(J::s("balanced")),
                    "speedKph": body.primitive(nullish(at(options, "speedKph")))?.or(J::Num(18.)),
                }),
            );
        }
        search.set("maxWalkKm", body.echo("maxWalkKm"));
        search.set("directWalkLimitKm", J::Text(self.direct_walk_limit_km));
        search.set(
            "requireTransitRide",
            J::Bool(body.get("requireTransitRide").is_some_and(|v| v == true)),
        );
        search.set("maxTransfers", body.echo_or("maxTransfers", J::Null));
        search.set(
            "allowStreetTransfers",
            J::Bool(body.get("allowStreetTransfers").is_none_or(|v| v != false)),
        );
        search.set(
            "minimumTransferBufferMinutes",
            body.echo_or("minimumTransferBufferMinutes", J::Num(0.)),
        );
        search.set("horizonMinutes", J::Text(self.horizon_minutes));
        search.set(
            "serviceDateFallbackAllowed",
            J::Bool(
                body.get("allowServiceDateFallback")
                    .is_some_and(|v| v == true),
            ),
        );
        search.set("requireCompleteServiceCoverage", J::Bool(true));
        let semantics = self.context.get("dataSemantics");
        search.set(
            "transferSemanticsVersion",
            self.context
                .primitive(nullish(at(semantics, "transferSemanticsVersion")))?
                .or(J::Null),
        );
        let requested_time = if arrive {
            body.echo("arriveMinutes").or(body.echo("departMinutes"))
        } else {
            body.echo("departMinutes")
        };
        Some(obj! {
            "schemaVersion": J::s("vigo.routing.data-provenance.v1"),
            "mode": J::s("scheduled"),
            "engineVersion": J::s("vigo.routing.timetable.v1"),
            "staticTimetableIdentity": self.context.echo_or("staticTimetableIdentity", J::Null),
            "streetIdentity": self.context.echo_or("streetIdentity", J::Null),
            "serviceDate": service_date,
            "timeZone": self.context.echo_or("timeZone", J::raw(nullish(at(trace_ref, "timeZone"))).or(J::s("UTC"))),
            "serviceDay": body.echo("serviceDay"),
            "timePreference": J::s(if arrive { "arrive" } else { "depart" }),
            "requestedTimeMinutes": requested_time,
            "walkingPolicy": J::Text(self.policy_text),
            "searchParameters": J::Obj(search),
            "realtimeApplied": J::Bool(false),
            "cityRevision": J::raw(nullish(at(trace_ref, "cityRevision"))).or(J::Null),
            "reproducibilityKey": J::raw(nullish(at(trace_ref, "queryFingerprint"))).or(J::Null),
        })
    }

    /// `windowDiagnostics`.
    fn window_diagnostics<'s>(&'s self, trace: &'s Value, plan: Option<&'s Value>) -> Obj<'s> {
        let mut out = Obj::default();
        let window = at(Some(trace), "window");
        if truthy(window) && !earlier_arrivals(trace) {
            out.set(
                "departureWindow",
                J::Obj(obj! {
                    "centerMinutes": J::raw(at(window, "startMinutes")),
                    "beforeMinutes": J::Num(0.),
                    "afterMinutes": J::raw(at(window, "minutes")),
                }),
            );
        }
        for key in ["windowSample", "choiceSupport"] {
            if truthy(at(plan, key)) {
                out.set(key, J::raw(at(plan, key)));
            }
        }
        if let Some(choice) = at(plan, "selectedTimeChoice") {
            out.set("selectedTimeChoice", J::Raw(choice));
        }
        for key in ["returnedStationCycle", "expandedWalkingLimitKm"] {
            if truthy(at(plan, key)) {
                out.set(key, J::raw(at(plan, key)));
            }
        }
        out
    }

    /// `studioLeg`.
    fn studio_leg<'s>(&'s self, leg: &'s Value, index: usize, count: usize) -> Option<Obj<'s>> {
        let leg_ref = Some(leg);
        let field = |key: &str| at(leg_ref, key);
        let departure_minutes = number(field("departureMinutes"))?;
        let arrival_minutes = number(field("arrivalMinutes"))?;
        let end_name = |end: &str, point: &str, stop: &str, last: bool| {
            J::raw(nullish(at(field(end), "name")))
                .or(if last {
                    J::raw(at(self.point(point), "label"))
                } else {
                    J::raw(field(stop))
                })
                .or(J::s(""))
        };
        let distance = match field("distanceMeters") {
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|d| d.is_finite())
                .map_or(0., |d| d / 1000.),
            _ => 0.,
        };
        let mut shared = obj! {
            "from": J::raw(field("from")),
            "to": J::raw(field("to")),
            "departure": J::raw(field("departure")),
            "arrival": J::raw(field("arrival")),
            "fromName": end_name("from", "origin", "fromStopId", index == 0),
            "toName": end_name("to", "destination", "toStopId", index + 1 == count),
            "startMinutes": J::Num(minutes(departure_minutes)),
            "endMinutes": J::Num(minutes(arrival_minutes)),
            "durationMinutes": J::Num(minutes(arrival_minutes - departure_minutes)),
            "distanceKm": J::Num(distance),
            "coordinates": J::raw(nullish(field("coordinates"))).or(J::Arr(vec![])),
        };
        if truthy(field("geometrySource")) {
            shared.set("geometrySource", J::raw(field("geometrySource")));
        }
        if let Some(Value::Number(n)) = field("orderedSegmentIndex")
            && n.as_f64().is_some_and(|i| i.fract() == 0.)
        {
            shared.set("orderedSegmentIndex", J::raw(field("orderedSegmentIndex")));
        }
        let kind = field("kind");
        if kind.is_some_and(|k| k == "drive" || k == "bike") {
            let mut out = obj! { "type": J::raw(kind), "travelMode": J::raw(kind) };
            out.spread(shared);
            out.set("stopCount", J::Num(0.));
            out.set("streetPathVerified", J::Bool(true));
            return Some(out);
        }
        if !kind.is_some_and(|k| k == "ride") {
            let mut out = obj! {
                "type": J::s("walk"),
                "travelMode": J::s("walk"),
                "walkSource": J::s(walk_source(leg, index, count)),
            };
            for key in ["fromStopId", "toStopId"] {
                if truthy(field(key)) {
                    out.set(key, J::raw(field(key)));
                }
            }
            out.spread(shared);
            out.set("stopCount", J::Num(0.));
            for key in [
                "transferSource",
                "streetPathVerified",
                "streetSegmentVerified",
                "stationAccessStatus",
                "stationAccessStopIds",
                "stationPathSources",
                "accessCost",
                "stationGeometryStatus",
                "stationDistanceStatus",
            ] {
                if let Some(value) = nullish(field(key)) {
                    out.set(key, J::Raw(value));
                }
            }
            let connector = at(field("endpointConnector"), "coordinates");
            // A string of two characters would pass the server's length test.
            if connector.is_some_and(Value::is_string) {
                return None;
            }
            if let Some(connector) = connector
                && let Some(points) = connector.as_array()
                && points.len() == 2
            {
                let pair = |p: &Value| Some([p.get(0)?.as_f64()?, p.get(1)?.as_f64()?]);
                let ([a0, a1], [b0, b1]) = (pair(&points[0])?, pair(&points[1])?);
                let mut connectors = self.connectors.borrow_mut();
                connectors.push([a0, a1, b0, b1]);
                out.set(
                    "endpointConnector",
                    J::Obj(obj! {
                        "source": J::s("coordinate-snap"),
                        "streetPathVerified": J::Bool(false),
                        "coordinates": J::Raw(connector),
                        "distanceKm": J::Connector(connectors.len() - 1),
                    }),
                );
            }
            return Some(out);
        }
        let route = nullish(field("route"));
        let route_field = |key| at(route, key);
        let flex = field("flexEstimate");
        let schedule_mode = if truthy(flex) {
            if at(flex, "assumption").is_some_and(|a| a == "published_timetable") {
                "conditional-booking"
            } else {
                "flex-estimate"
            }
        } else if truthy(field("realtimeTrip")) {
            "realtime-adjusted"
        } else if truthy(field("bridgedUntimedGapCount")) {
            "interpolated-stop-time-gap"
        } else {
            "exact"
        };
        // Calls whose arrival repeats the previous call's departure at
        // another stop.
        let mut calls: Vec<(Option<&Value>, Option<&Value>, Option<&Value>)> =
            vec![(field("fromStopId"), field("departure"), None)];
        match nullish(field("intermediateStops")) {
            None => {}
            Some(Value::Array(stops)) => calls.extend(stops.iter().map(|stop| {
                let s = Some(stop);
                (at(s, "stopId"), at(s, "departure"), at(s, "arrival"))
            })),
            Some(_) => return None,
        }
        calls.push((field("toStopId"), None, field("arrival")));
        let equal_time = calls
            .windows(2)
            .filter(|pair| strict_eq(pair[1].2, pair[0].1) && !strict_eq(pair[1].0, pair[0].0))
            .count();
        let mut out = obj! {
            "type": J::s("ride"),
            "travelMode": J::s("transit"),
            "scheduleMode": J::s(schedule_mode),
            "fromStopId": J::raw(field("fromStopId")),
            "toStopId": J::raw(field("toStopId")),
        };
        for key in ["fromStationGroupId", "toStationGroupId"] {
            if truthy(field(key)) {
                out.set(key, J::raw(field(key)));
            }
        }
        out.set("route", J::raw(field("route")));
        out.set("serviceId", J::raw(field("serviceId")));
        out.set("serviceDate", J::raw(field("serviceDate")));
        out.set("tripShortName", J::raw(field("tripShortName")));
        out.set("routeFeatureId", J::raw(field("routeId")));
        out.set("routeId", J::raw(field("routeId")));
        out.set("routeType", J::raw(nullish(route_field("type"))));
        let short_name = [route_field("shortName"), route_field("longName")]
            .into_iter()
            .find(|v| truthy(*v))
            .map_or(J::raw(field("routeId")), J::raw);
        out.set("routeShortName", short_name);
        out.set(
            "routeColor",
            if truthy(route_field("color")) {
                J::raw(route_field("color"))
            } else {
                J::Undef
            },
        );
        out.set("tripId", J::raw(field("tripId")));
        out.set("directionId", J::raw(nullish(field("directionId"))));
        out.set("headsign", J::raw(nullish(field("headsign"))));
        if truthy(flex) {
            out.set("flexEstimate", J::raw(flex));
        }
        if let Some(seconds) = nullish(field("inSeatSeconds")) {
            out.set("inSeatSeconds", J::Raw(seconds));
        }
        out.spread(shared);
        out.set("stopIds", J::raw(field("stopIds")));
        out.set("stopCount", J::raw(field("stopCount")));
        for key in ["intermediateStops", "shapeId", "bridgedUntimedGapCount"] {
            if truthy(field(key)) {
                out.set(key, J::raw(field(key)));
            }
        }
        if equal_time > 0 {
            out.set("sourceEqualTimeConnectionCount", J::Num(equal_time as f64));
        }
        if field("sourceEqualTime").is_some_and(|v| v == true) {
            let whole = |key| number(field(key)).is_some_and(|t| t % 60. == 0.);
            out.set("sourceEqualTime", J::Bool(true));
            out.set(
                "sourceTimestampQuality",
                J::s(if whole("departure") && whole("arrival") {
                    "equal-whole-minute"
                } else {
                    "equal-time"
                }),
            );
        }
        if truthy(field("scenarioService")) {
            out.set("scenarioService", J::raw(field("scenarioService")));
            out.set("geometrySource", J::s("scenario_plan"));
        }
        if truthy(field("realtimeTrip")) {
            out.set("realtimeTrip", J::Bool(true));
        }
        for key in ["alerts", "fare"] {
            if truthy(field(key)) {
                out.set(key, J::raw(field(key)));
            }
        }
        Some(out)
    }

    /// `streetPlan`; the inner `None` is a plan without legs.
    fn street_plan<'s>(&'s self, raw: &'s Value, trace: &'s Value) -> Option<Option<Obj<'s>>> {
        let raw_ref = Some(raw);
        let raw_legs = match at(raw_ref, "legs") {
            Some(Value::Array(legs)) if !legs.is_empty() => legs,
            Some(Value::String(_)) => return None,
            _ => return Some(None),
        };
        let raw_mode = at(raw_ref, "mode");
        let mode = ["drive", "bike"]
            .into_iter()
            .find(|mode| raw_mode.is_some_and(|m| m == *mode))
            .unwrap_or("walk");
        let arrive = self.arrive();
        let time_preference = if arrive { "arrive" } else { "depart" };
        let departure = number(at(raw_ref, "departureMinutes"))?;
        let arrival = number(at(raw_ref, "arrivalMinutes"))?;
        let (depart_minutes, arrive_minutes) = (minutes(departure), minutes(arrival));
        let duration_minutes = minutes(arrival - departure);
        let mut legs = Vec::with_capacity(raw_legs.len());
        for (index, leg) in raw_legs.iter().enumerate() {
            let mut studio = self.studio_leg(leg, index, raw_legs.len())?;
            if at(Some(leg), "kind").is_some_and(|k| k == "walk") {
                let verified = at(Some(leg), "streetPathVerified").is_some_and(|v| v == true);
                studio.set("walkSource", J::s(if verified { "osm" } else { "direct" }));
            }
            legs.push(studio);
        }
        let distance_km = legs
            .iter()
            .fold(0., |sum, leg| sum + leg.get("distanceKm").number());
        let duration_of = |types: &[&str]| {
            minutes(
                legs.iter()
                    .filter(|leg| types.iter().any(|t| leg.get("type").is(t)))
                    .fold(0., |sum, leg| sum + leg.get("durationMinutes").number()),
            )
        };
        let walk_minutes = duration_of(&["walk"]);
        let drive_minutes = duration_of(&["drive", "bike"]);
        let destination = self.point("destination");
        let to_name = J::raw(nullish(at(destination, "label")))
            .or(J::s("Destination"))
            .string()?;
        let street_mode = MODES.iter().any(|m| self.mode_is(m));
        let traffic = at(at(raw_ref, "diagnostics"), "traffic");
        let traffic_applied =
            mode == "drive" && at(traffic, "status").is_some_and(|s| s == "applied");
        let rounded = number_string(js_max(1., js_round(duration_minutes)));
        let (label, title, detail) = if street_mode {
            (
                match mode {
                    "bike" => "Bike route",
                    "drive" if traffic_applied => "Fastest drive · live traffic",
                    "drive" => "Fastest drive",
                    _ => "Direct walk",
                }
                .to_owned(),
                format!(
                    "{} to {to_name}",
                    match mode {
                        "bike" => "Bike",
                        "drive" => "Drive",
                        _ => "Walk",
                    }
                ),
                format!(
                    "{} km · {rounded} min",
                    to_fixed(distance_km, if distance_km < 10. { 2 } else { 1 })
                ),
            )
        } else {
            let only = truthy(at(raw_ref, "alternativeStrategy"));
            let label = if only { "Walk only" } else { "Walk instead" };
            (
                label.to_owned(),
                label.to_owned(),
                format!("{rounded} min / direct OSM walk"),
            )
        };
        let mode_value = if mode == "walk" {
            J::s("walk")
        } else {
            J::raw(raw_mode)
        };
        let payload = obj! {
            "serviceDate": self.body.echo_or("serviceDate", J::s("")),
            "timePreference": J::s(time_preference),
            "departMinutes": J::Num(depart_minutes),
            "arriveMinutes": J::Num(arrive_minutes),
            "origin": self.body.echo("origin"),
            "destination": self.body.echo("destination"),
            "coordinates": J::Arr(legs.iter().map(|leg| leg.get("coordinates").clone()).collect()),
        };
        let id = plan_id(&format!("national-{mode}"), &payload)?;
        let max_walk = if street_mode && mode == "walk" {
            self.body
                .echo_or("maxStreetKm", self.body.echo("maxWalkKm"))
        } else {
            self.body.echo("maxWalkKm")
        };
        let first_verified = legs
            .first()
            .is_some_and(|leg| leg.get("streetPathVerified").is_true());
        let last_verified = legs
            .last()
            .is_some_and(|leg| leg.get("streetPathVerified").is_true());
        let mut diagnostics = self.result_diagnostics(trace)?;
        diagnostics.spread(self.window_diagnostics(trace, raw_ref));
        diagnostics.set("scheduleMode", J::s("none"));
        diagnostics.set(
            "searchProfile",
            if mode == "bike" {
                self.body
                    .primitive(nullish(at(self.body.get("bike"), "profile")))?
                    .or(J::s("balanced"))
            } else {
                J::s("fastest")
            },
        );
        diagnostics.set("searchStrategy", J::s("exact"));
        if mode == "walk" {
            diagnostics.set(
                "walkingPolicyId",
                J::s("vigo-national-direct-physical-walk"),
            );
        }
        diagnostics.set(
            "algorithm",
            J::s(match mode {
                "bike" => "bike_movement_cch",
                "drive" => "rust_exact_drive_search",
                _ => "rust_direct_walk",
            }),
        );
        if mode == "bike" {
            diagnostics.set("bike", J::raw(at(raw_ref, "diagnostics")));
        }
        diagnostics.set(
            "optimality",
            J::s(match mode {
                "bike" => "exact_stored_bike_preference_cost",
                "drive" => "exact_drive_time",
                _ => "graph_verified_direct_walk",
            }),
        );
        diagnostics.set("originStreetPathVerified", J::Bool(first_verified));
        diagnostics.set("destinationStreetPathVerified", J::Bool(last_verified));
        if mode == "walk" {
            diagnostics.set("directWalkDistanceKm", J::Num(distance_km));
        }
        if mode == "drive" {
            diagnostics.set(
                "roadMetricMode",
                J::s(if traffic_applied {
                    "traffic-adjusted"
                } else {
                    "free-flow"
                }),
            );
            if truthy(traffic) {
                diagnostics.set("traffic", J::raw(traffic));
            }
        }
        let wait = if mode == "bike" {
            js_max(0., minutes(duration_minutes - walk_minutes - drive_minutes))
        } else {
            0.
        };
        Some(Some(obj! {
            "id": J::Str(id.into()),
            "status": J::s("ready"),
            "travelMode": mode_value,
            "timePreference": J::s(time_preference),
            "maxWalkKm": max_walk,
            "scheduleMode": J::s("none"),
            "choiceLabel": J::raw(nullish(at(raw_ref, "choiceLabel"))).or(J::Str(label.into())),
            "recommended": J::raw(nullish(at(raw_ref, "recommended"))).or(J::Bool(true)),
            "title": J::Str(title.into()),
            "detail": J::Str(detail.into()),
            "departMinutes": J::Num(depart_minutes),
            "arriveMinutes": J::Num(arrive_minutes),
            "durationMinutes": J::Num(duration_minutes),
            "waitMinutes": J::Num(wait),
            "walkMinutes": J::Num(walk_minutes),
            "rideMinutes": J::Num(drive_minutes),
            "transfers": J::Num(0.),
            "origin": self.body.echo("origin"),
            "destination": self.body.echo("destination"),
            "legs": J::Arr(legs.into_iter().map(J::Obj).collect()),
            "diagnostics": J::Obj(diagnostics),
        }))
    }

    /// `transitPlan`; the inner `None` is a Result without a ride.
    fn transit_plan<'s>(
        &'s self,
        raw: &'s Value,
        trace: &'s Value,
        substitute: bool,
    ) -> Option<Option<Obj<'s>>> {
        let raw_ref = Some(raw);
        let Some(Value::Array(raw_legs)) = at(raw_ref, "legs") else {
            return Some(None);
        };
        if !raw_legs
            .iter()
            .any(|leg| at(Some(leg), "kind").is_some_and(|k| k == "ride"))
        {
            return Some(None);
        }
        let arrive = self.arrive();
        let mut legs = Vec::with_capacity(raw_legs.len());
        for (index, leg) in raw_legs.iter().enumerate() {
            legs.push(self.studio_leg(leg, index, raw_legs.len())?);
        }
        transfer_semantics(&mut legs)?;
        let is_ride = |leg: &Obj| leg.get("type").is("ride");
        let walk_minutes = minutes(
            legs.iter()
                .filter(|leg| leg.get("type").is("walk"))
                .fold(0., |sum, leg| sum + leg.get("durationMinutes").number()),
        );
        let ride_minutes = minutes(legs.iter().filter(|leg| is_ride(leg)).fold(0., |sum, leg| {
            sum + leg.get("durationMinutes").number()
                + leg.get("inSeatSeconds").clone().or(J::Num(0.)).number() / 60.
        }));
        let departure = number(at(raw_ref, "departureMinutes"))?;
        let arrival = number(at(raw_ref, "arrivalMinutes"))?;
        if (legs[0].get("startMinutes").number() - departure).abs() < 0.001 {
            legs[0].set("startMinutes", J::Num(departure));
        }
        let arrive_minutes = minutes(arrival);
        let duration_minutes = minutes(arrival - departure);
        let wait_minutes = js_max(0., minutes(duration_minutes - walk_minutes - ride_minutes));
        let rides: Vec<&Obj> = legs.iter().filter(|leg| is_ride(leg)).collect();
        let bridged = rides.iter().fold(0., |sum, leg| {
            sum + leg
                .get("bridgedUntimedGapCount")
                .clone()
                .or(J::Num(0.))
                .number()
        });
        let equal_time_rides = rides
            .iter()
            .filter(|leg| leg.get("sourceEqualTime").truthy())
            .count();
        let conditional = rides.iter().any(|leg| leg.get("flexEstimate").truthy());
        let schedule_mode = if conditional {
            let estimated = rides.iter().any(|leg| match leg.get("flexEstimate") {
                J::Raw(flex) => {
                    truthy(Some(flex))
                        && !at(Some(flex), "assumption").is_some_and(|a| a == "published_timetable")
                }
                other => other.truthy(),
            });
            if estimated {
                "flex-estimate"
            } else {
                "conditional-booking"
            }
        } else if rides.iter().any(|leg| leg.get("realtimeTrip").truthy()) {
            "realtime-adjusted"
        } else if bridged != 0. && !bridged.is_nan() {
            "interpolated-stop-time-gap"
        } else {
            "exact"
        };
        let station_legs = legs
            .iter()
            .filter(|leg| leg.get("stationAccessStatus").truthy())
            .count();
        let unverified = legs
            .iter()
            .filter(|leg| leg.get("stationAccessStatus").is("unverified"))
            .count();
        let (title, transfers) = boarding_summary(&legs)?;
        let objective = if arrive {
            "latest_departure"
        } else {
            "earliest_arrival"
        };
        let leg_keys = legs
            .iter()
            .map(|leg| {
                J::Arr(vec![
                    leg.get("type").clone(),
                    leg.get("walkSource").clone().or(J::s("")),
                    leg.get("tripId").clone().or(J::s("")),
                    leg.get("fromStopId").clone().or(J::s("")),
                    leg.get("toStopId").clone().or(J::s("")),
                    leg.get("startMinutes").clone(),
                    leg.get("endMinutes").clone(),
                ])
            })
            .collect();
        let payload = obj! {
            "serviceDate": J::raw(nullish(at(Some(trace), "serviceDate"))).or(self.body.echo("serviceDate")),
            "timePreference": J::s(if arrive { "arrive" } else { "depart" }),
            "departMinutes": J::Num(departure),
            "arriveMinutes": J::Num(arrive_minutes),
            "origin": self.body.echo("origin"),
            "destination": self.body.echo("destination"),
            "legs": J::Arr(leg_keys),
        };
        let id = plan_id("national-rust", &payload)?;
        let detail = timing_detail(
            duration_minutes,
            schedule_mode,
            unverified,
            bridged,
            equal_time_rides,
        );
        let first = &legs[0];
        let last = &legs[legs.len() - 1];
        let verified = |leg: &Obj| {
            !leg.get("type").is("walk")
                || leg.get("walkSource").is("station-selection")
                || leg.get("streetPathVerified").is_true()
        };
        let native = at(at(Some(trace), "diagnostics"), "native");
        let mut diagnostics = obj! {
            "walkingPolicyId": J::raw(at(Some(&self.policy), "id")),
            "stationAccessStatus": J::s(if unverified > 0 { "unverified" } else if station_legs > 0 { "source_path" } else { "not_required" }),
            "stationAccessLegs": J::Num(station_legs as f64),
            "unverifiedStationAccessLegs": J::Num(unverified as f64),
        };
        if first.get("type").is("walk") {
            diagnostics.set("originWalkKm", first.get("distanceKm").clone());
        }
        if last.get("type").is("walk") {
            diagnostics.set("destinationWalkKm", last.get("distanceKm").clone());
        }
        diagnostics.set(
            "scannedDepartures",
            J::raw(nullish(at(native, "scannedDepartures"))).or(J::Num(0.)),
        );
        diagnostics.set(
            "relaxedStops",
            J::raw(nullish(at(native, "relaxedStops"))).or(J::Num(0.)),
        );
        diagnostics.spread(self.result_diagnostics(trace)?);
        diagnostics.spread(self.window_diagnostics(trace, raw_ref));
        diagnostics.set("scheduleMode", J::s(schedule_mode));
        diagnostics.set(
            "timingPrecision",
            J::s(if conditional {
                "estimated"
            } else if bridged != 0. && !bridged.is_nan() {
                "degraded"
            } else if equal_time_rides > 0 {
                "source-equal-time"
            } else {
                "exact"
            }),
        );
        diagnostics.set("sourceEqualTimeRideCount", J::Num(equal_time_rides as f64));
        diagnostics.set("bridgedUntimedGapCount", J::Num(bridged));
        diagnostics.set("originStreetPathVerified", J::Bool(verified(first)));
        diagnostics.set("destinationStreetPathVerified", J::Bool(verified(last)));
        diagnostics.set(
            "searchProfile",
            J::s(if truthy(at(raw_ref, "windowSample")) {
                "pareto"
            } else {
                "fastest"
            }),
        );
        diagnostics.set("searchStrategy", J::s("exact"));
        diagnostics.set(
            "algorithm",
            J::s(if conditional {
                "rust_gtfs_flex_and_osm"
            } else {
                "rust_standalone_connection_scan"
            }),
        );
        diagnostics.set(
            "optimality",
            if conditional {
                J::s("conditional_flex_with_declared_time_model")
            } else if substitute {
                J::s("feasible_shared_leg_substitution")
            } else {
                J::Str(
                    format!("lexicographic_{objective}_then_boardings_then_walking_within_active_service_and_access_model")
                        .into(),
                )
            },
        );
        diagnostics.set("methodRequested", J::s("rust_standalone_runtime"));
        diagnostics.set("methodUsed", J::s("rust_standalone_runtime"));
        let label = if substitute {
            "Shared-leg service"
        } else if arrive {
            "Latest departure"
        } else {
            "Earliest arrival"
        };
        let mut plan = obj! {
            "id": J::Str(id.into()),
            "status": J::s("ready"),
            "travelMode": J::s("transit"),
            "timePreference": J::s(if arrive { "arrive" } else { "depart" }),
            "maxWalkKm": J::raw(nullish(at(raw_ref, "expandedWalkingLimitKm"))).or(self.body.echo("maxWalkKm")),
            "scheduleMode": J::s(schedule_mode),
            "choiceLabel": J::raw(nullish(at(raw_ref, "choiceLabel"))).or(J::s(label)),
            "recommended": J::raw(nullish(at(raw_ref, "recommended"))).or(J::Bool(!substitute)),
            "title": if title.is_empty() { J::s("Transit") } else { J::Str(title.into()) },
            "detail": J::Str(detail.into()),
            "departMinutes": J::Num(departure),
            "arriveMinutes": J::Num(arrive_minutes),
            "durationMinutes": J::Num(duration_minutes),
            "waitMinutes": J::Num(wait_minutes),
            "walkMinutes": J::Num(walk_minutes),
            "rideMinutes": J::Num(ride_minutes),
            "transfers": J::Num(transfers),
            "origin": self.body.echo("origin"),
            "destination": self.body.echo("destination"),
            "legs": J::Arr(legs.into_iter().map(J::Obj).collect()),
        };
        let shared = at(raw_ref, "sharedLegAlternatives");
        if truthy(shared) {
            let mut alternatives = Obj::default();
            alternatives.spread_raw(shared)?;
            let mut options = vec![];
            match nullish(at(shared, "options")) {
                None => {}
                Some(Value::Array(items)) => {
                    for option in items {
                        // `option.plan.legs` throws in the server.
                        let inner = nullish(at(Some(option), "plan"))?;
                        if let Some(substituted) = self.transit_plan(inner, trace, true)? {
                            let mut entry = Obj::default();
                            entry.spread_raw(Some(option))?;
                            entry.set("plan", J::Obj(substituted));
                            options.push(J::Obj(entry));
                        }
                    }
                }
                Some(_) => return None,
            }
            alternatives.set("options", J::Arr(options));
            plan.set("sharedLegAlternatives", J::Obj(alternatives));
        }
        plan.set("diagnostics", J::Obj(diagnostics));
        Some(Some(plan))
    }

    /// `accessAvailability`.
    fn access_availability<'s>(&'s self, trace: &'s Value) -> Option<Vec<Obj<'s>>> {
        let mut out = vec![];
        for role in ["origin", "destination"] {
            let access = at(at(Some(trace), "access"), role);
            if !truthy(access) || at(access, "code").is_some_and(|c| c == "available") {
                continue;
            }
            let code = at(access, "code");
            let status = match code.and_then(Value::as_str) {
                Some(s @ ("outside_selected_budget" | "street_access_unverified")) => {
                    J::Str(s.into())
                }
                _ => J::s("none_within_probe"),
            };
            let selected = number(Some(
                nullish(self.body.get("maxWalkKm")).unwrap_or(&*DEFAULT_WALK_KM),
            ))?;
            let probe = number(Some(
                nullish(at(access, "probeWalkMeters"))
                    .or(nullish(at(access, "maximumWalkMeters")))
                    .unwrap_or(&*ZERO),
            ))?;
            let mut hint = obj! {
                "role": J::s(role),
                "status": status,
                "selectedWalkKm": J::Num(selected),
                "probeWalkKm": J::Num(probe / 1000.),
            };
            if let Some(Value::Number(n)) = at(access, "suggestedWalkMeters")
                && let Some(meters) = n.as_f64()
                && meters.is_finite()
            {
                hint.set("requiredWalkKm", J::Num(meters / 1000.));
                hint.set(
                    "suggestedMaxWalkKm",
                    J::Num(js_min(5., (meters / 100.).ceil() / 10.)),
                );
            }
            let nearest = at(access, "nearestStop");
            if truthy(nearest) {
                hint.set("nearestStop", J::raw(nearest));
            }
            hint.set(
                "strategy",
                J::s(if truthy(nearest) {
                    "stop-index-plus-street-frontier"
                } else {
                    "osm-street-frontier-probe"
                }),
            );
            out.push(hint);
        }
        Some(out)
    }

    /// `blockedPlan` for a Result without a journey.
    fn blocked_plan<'s>(&'s self, raw: Option<&'s Value>, trace: &'s Value) -> Option<Obj<'s>> {
        let availability = self.access_availability(trace)?;
        let statuses: Vec<&J> = availability.iter().map(|hint| hint.get("status")).collect();
        let access = if statuses.is_empty() {
            None
        } else if statuses.iter().all(|s| s.is("outside_selected_budget")) {
            Some("access_budget_exceeded")
        } else if statuses.iter().any(|s| s.is("street_access_unverified"))
            && statuses
                .iter()
                .all(|s| s.is("street_access_unverified") || s.is("outside_selected_budget"))
        {
            Some("street_access_unverified")
        } else {
            Some("access_unreachable")
        }
        .or_else(|| {
            at(raw, "reason")
                .is_some_and(|r| r == "no_access")
                .then_some("access_unreachable")
        });
        let (code, title, detail) = match access {
            Some("access_budget_exceeded") => (
                "access_budget_exceeded",
                "Walking limit exceeded",
                "A station access candidate exists beyond the selected walking limit. Increasing the limit may allow a journey; a complete transit itinerary has not been verified.",
            ),
            Some("street_access_unverified") => (
                "street_access_unverified",
                "Street access unverified",
                "Nearby transit stops exist, but no pedestrian access path was verified within the diagnostic search limit. A longer path or missing street connections may explain this result.",
            ),
            Some(_) => (
                "access_unreachable",
                "No access within search limits",
                "At least one endpoint has no station access candidate within the bounded diagnostic search. This does not establish that no longer path exists.",
            ),
            None => (
                "no_path",
                "No scheduled path",
                "No exact itinerary was found within the selected search limits.",
            ),
        };
        let arrive = self.arrive();
        let body = &self.body;
        let depart_minutes = if arrive {
            let deadline = number(Some(
                nullish(body.get("arriveMinutes"))
                    .or(nullish(body.get("departMinutes")))
                    .unwrap_or(&*ZERO),
            ))?;
            let horizon = number(Some(
                nullish(body.get("horizonMinutes")).unwrap_or(&*DEFAULT_HORIZON),
            ))?;
            js_max(0., deadline - horizon)
        } else {
            number(Some(
                nullish(at(raw, "departureMinutes"))
                    .or(nullish(body.get("departMinutes")))
                    .unwrap_or(&*ZERO),
            ))?
        };
        let category = match code {
            "no_path" => "routing",
            _ => "access",
        };
        let payload = obj! {
            "failure": J::s(code),
            "serviceDate": body.echo("serviceDate"),
            "departMinutes": J::Num(depart_minutes),
            "maxWalkKm": body.echo("maxWalkKm"),
            "origin": body.echo("origin"),
            "destination": body.echo("destination"),
        };
        let id = plan_id("national-blocked", &payload)?;
        let travel_mode = if MODES.iter().any(|m| self.mode_is(m)) {
            body.echo("mode")
        } else {
            J::s("transit")
        };
        let mut diagnostics = self.result_diagnostics(trace)?;
        diagnostics.spread(self.window_diagnostics(trace, raw));
        for (key, value) in [
            ("scannedDepartures", J::Num(0.)),
            ("relaxedStops", J::Num(0.)),
            ("scheduleMode", J::s("none")),
            ("searchProfile", J::s("fastest")),
            ("searchStrategy", J::s("not_run")),
            ("algorithm", J::s("rust_standalone_connection_scan")),
            ("optimality", J::s("not_applicable")),
            ("routingStatus", J::s("blocked")),
            ("methodState", J::s("failed")),
            ("failureCode", J::s(code)),
            ("failureCategory", J::s(category)),
        ] {
            diagnostics.set(key, value);
        }
        diagnostics.set(
            "failure",
            J::Obj(obj! {
                "code": J::s(code),
                "category": J::s(category),
                "retryable": J::Bool(false),
                "message": J::s(detail),
            }),
        );
        let traffic = at(at(raw, "diagnostics"), "traffic");
        if self.mode_is("drive") && truthy(traffic) {
            diagnostics.set("traffic", J::raw(traffic));
        }
        if !availability.is_empty() {
            diagnostics.set(
                "accessAvailability",
                J::Arr(availability.into_iter().map(J::Obj).collect()),
            );
        }
        Some(obj! {
            "id": J::Str(id.into()),
            "status": J::s("blocked"),
            "travelMode": travel_mode,
            "timePreference": J::s(if arrive { "arrive" } else { "depart" }),
            "maxWalkKm": body.echo("maxWalkKm"),
            "choiceLabel": J::s(if arrive { "No arrive-by itinerary" } else { "No exact itinerary" }),
            "recommended": J::Bool(true),
            "title": J::s(title),
            "detail": J::s(detail),
            "departMinutes": J::Num(depart_minutes),
            "durationMinutes": J::Num(0.),
            "waitMinutes": J::Num(0.),
            "walkMinutes": J::Num(0.),
            "rideMinutes": J::Num(0.),
            "transfers": J::Num(0.),
            "origin": body.echo("origin"),
            "destination": body.echo("destination"),
            "legs": J::Arr(vec![]),
            "diagnostics": J::Obj(diagnostics),
        })
    }

    /// `streetFailure` for a walk or drive request without a street path.
    fn street_failure<'s>(&'s self, raw: Option<&'s Value>, trace: &'s Value) -> Option<Obj<'s>> {
        let body = &self.body;
        let drive = self.mode_is("drive");
        let mode = if drive { "drive" } else { "walk" };
        let street = number(body.get("maxStreetKm"))?;
        let or = |value: f64, fallback: f64| {
            if value == 0. || value.is_nan() {
                fallback
            } else {
                value
            }
        };
        let max_street_km = if drive {
            js_max(0.25, js_min(1_500., or(street, 750.)))
        } else {
            js_max(0.05, js_min(100., or(street, 50.)))
        };
        let reason = at(raw, "reason");
        let failure_code = if reason.is_some_and(|r| r == "no_path") || !truthy(reason) {
            J::s("no_path")
        } else {
            J::Str(value_string(reason?)?.into())
        };
        let detail = if failure_code.is("no_path") {
            format!(
                "No {mode} path was found within {} km.",
                to_fixed(max_street_km, 1)
            )
        } else {
            format!("The {mode} graph does not reach one of these points.")
        };
        let max_walk = if drive {
            J::Num(0.)
        } else {
            J::Num(number(Some(
                nullish(body.get("maxStreetKm"))
                    .or(nullish(body.get("maxWalkKm")))
                    .unwrap_or(&*DEFAULT_STREET_KM),
            ))?)
        };
        let mut diagnostics = self.result_diagnostics(trace)?;
        diagnostics.set("scannedDepartures", J::Num(0.));
        diagnostics.set("relaxedStops", J::Num(0.));
        diagnostics.set("scheduleMode", J::s("none"));
        diagnostics.set("walkingNetwork", J::s(if drive { "direct" } else { "osm" }));
        diagnostics.set(
            "algorithm",
            J::s(if drive {
                "rust_exact_drive_search"
            } else {
                "rust_cch_walk_exact"
            }),
        );
        diagnostics.set("routingStatus", J::s("blocked"));
        diagnostics.set("failureCode", failure_code);
        let traffic = at(at(raw, "diagnostics"), "traffic");
        if drive && truthy(traffic) {
            diagnostics.set("traffic", J::raw(traffic));
        }
        Some(obj! {
            "id": J::Str(format!("street-{mode}-blocked").into()),
            "status": J::s("blocked"),
            "travelMode": J::s(mode),
            "timePreference": J::s(if self.arrive() { "arrive" } else { "depart" }),
            "maxWalkKm": max_walk,
            "origin": body.echo("origin"),
            "destination": body.echo("destination"),
            "title": J::s(if drive { "Driving route unavailable" } else { "Walking route unavailable" }),
            "detail": J::Str(detail.into()),
            "departMinutes": body.echo("departMinutes"),
            "arriveMinutes": J::Null,
            "durationMinutes": J::Null,
            "waitMinutes": J::Num(0.),
            "walkMinutes": J::Num(0.),
            "rideMinutes": J::Num(0.),
            "transfers": J::Num(0.),
            "legs": J::Arr(vec![]),
            "diagnostics": J::Obj(diagnostics),
        })
    }
}

static ZERO: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| serde_json::json!(0));

static DEFAULT_WALK_KM: std::sync::LazyLock<Value> =
    std::sync::LazyLock::new(|| serde_json::json!(1.2));
static DEFAULT_HORIZON: std::sync::LazyLock<Value> =
    std::sync::LazyLock::new(|| serde_json::json!(480));
static DEFAULT_STREET_KM: std::sync::LazyLock<Value> =
    std::sync::LazyLock::new(|| serde_json::json!(50));

fn earlier_arrivals(trace: &Value) -> bool {
    at(at(Some(trace), "window"), "direction").is_some_and(|d| d == "earlier_arrival_deadlines")
}

/// `walkSource`.
fn walk_source(leg: &Value, index: usize, count: usize) -> &'static str {
    let field = |key: &str| at(Some(leg), key);
    match field("geometrySource").and_then(Value::as_str) {
        Some("coordinate-snap") => "direct",
        Some("station_selection") => "station-selection",
        _ if truthy(field("transferSource"))
            || (truthy(field("fromStopId")) && truthy(field("toStopId"))) =>
        {
            "transfer"
        }
        _ if index == 0 || index + 1 == count => "osm-rust",
        _ => "transfer",
    }
}

/// `String(leg.routeShortName || leg.routeId || '').trim()`.
fn line_label(leg: &Obj) -> Option<String> {
    let name = leg.get("routeShortName");
    let value = if name.truthy() {
        name
    } else if leg.get("routeId").truthy() {
        leg.get("routeId")
    } else {
        return Some(String::new());
    };
    Some(js_trim(&value.string()?).to_owned())
}

/// `transferSemantics`.
fn transfer_semantics(legs: &mut [Obj]) -> Option<()> {
    let rides: Vec<bool> = legs.iter().map(|leg| leg.get("type").is("ride")).collect();
    for index in 0..legs.len() {
        if !legs[index].get("type").is("walk") || !legs[index].get("walkSource").is("transfer") {
            continue;
        }
        let previous = (0..index).rev().find(|&i| rides[i]);
        let next = (index + 1..legs.len()).find(|&i| rides[i]);
        let (Some(previous), Some(next)) = (previous, next) else {
            continue;
        };
        let previous_label = line_label(&legs[previous])?;
        let next_label = line_label(&legs[next])?;
        let action = if !previous_label.is_empty() && previous_label == next_label {
            "same-route-change"
        } else {
            "interchange"
        };
        legs[index].set("transferAction", J::s(action));
        legs[index].set(
            "connectingRouteShortName",
            if next_label.is_empty() {
                J::Undef
            } else {
                J::Str(next_label.into())
            },
        );
    }
    Some(())
}

/// `boardingSummary`: the title and the transfer count.
fn boarding_summary(legs: &[Obj]) -> Option<(String, f64)> {
    let rides: Vec<&Obj> = legs
        .iter()
        .filter(|leg| leg.get("type").is("ride"))
        .collect();
    let mut labels = vec![];
    for ride in &rides {
        let label = line_label(ride)?;
        if !label.is_empty() {
            labels.push(label);
        }
    }
    let boardings = rides
        .iter()
        .filter(|ride| ride.get("inSeatSeconds").is_nullish())
        .count() as f64;
    Some((labels.join(" -> "), js_max(0., boardings - 1.)))
}

/// `timingDetail`.
fn timing_detail(
    duration: f64,
    mode: &str,
    unverified: usize,
    bridged: f64,
    equal_time: usize,
) -> String {
    let rounded = number_string(js_round(duration));
    let station = if unverified > 0 {
        " / station access unverified"
    } else {
        ""
    };
    match mode {
        "conditional-booking" => {
            return format!("{rounded} min / booking required / published timetable{station}");
        }
        "flex-estimate" => {
            return format!(
                "{rounded} min / conditional booking / estimated on-demand timing{station}"
            );
        }
        _ => {}
    }
    if bridged != 0. && !bridged.is_nan() {
        return format!(
            "{rounded} min / interpolated stop-time gap / degraded timing precision{station}"
        );
    }
    let timetable = if mode == "realtime-adjusted" {
        format!("{rounded} min / live predictions and scheduled times")
    } else {
        format!("{rounded} min / exact local timetable")
    };
    if equal_time == 0 {
        return timetable + station;
    }
    let rides = if equal_time == 1 { "ride" } else { "rides" };
    format!("{timetable}{station} / {equal_time} {rides} published within one timestamp")
}

// ---------------------------------------------------------------------------
// JavaScript semantics.

fn at<'v>(value: Option<&'v Value>, key: &str) -> Option<&'v Value> {
    value?.as_object()?.get(key)
}

fn nullish(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0. && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `a === b` for values of the Result; distinct objects are never equal.
fn strict_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Null), Some(Value::Null)) => true,
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x == y,
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(Value::String(x)), Some(Value::String(y))) => x == y,
        (Some(x), Some(y)) => std::ptr::eq(x, y) && (x.is_array() || x.is_object()),
        _ => false,
    }
}

/// `Number(value)`; `None` for a value this module does not convert.
fn number(value: Option<&Value>) -> Option<f64> {
    match value {
        None => Some(f64::NAN),
        Some(Value::Null) => Some(0.),
        Some(Value::Bool(b)) => Some(f64::from(u8::from(*b))),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let s = js_trim(s);
            if s.is_empty() {
                Some(0.)
            } else if s
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+' | b'e' | b'E'))
                && s.bytes().any(|b| b.is_ascii_digit())
            {
                Some(s.parse().unwrap_or(f64::NAN))
            } else {
                None
            }
        }
        Some(_) => None,
    }
}

/// `String(value)` for a primitive.
fn value_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".into()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(number_string(n.as_f64()?)),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// `String.prototype.trim`.
fn js_trim(text: &str) -> &str {
    let space = |c: char| {
        matches!(c, '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
    };
    text.trim_matches(space)
}

fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}

/// `Math.round`: the nearest integer, halves toward positive infinity.
fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let floor = x.floor();
    if x - floor >= 0.5 { floor + 1. } else { floor }
}

/// `Number(Number(value).toFixed(3))`, Studio's `minutes`.
fn minutes(value: f64) -> f64 {
    fixed_number(value, 3)
}

fn fixed_number(value: f64, digits: usize) -> f64 {
    to_fixed(value, digits).parse().unwrap_or(f64::NAN)
}

/// `Number.prototype.toFixed`: the exact value rounded to `digits`
/// decimals, an exact half rounded away from zero.
fn to_fixed(x: f64, digits: usize) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.abs() >= 1e21 {
        return number_string(x);
    }
    let x = if x == 0. { 0. } else { x };
    match half_rounded_up(x.abs(), digits) {
        Some(scaled) => {
            let mut text = scaled.to_string();
            if text.len() <= digits {
                text = format!("{}{text}", "0".repeat(digits + 1 - text.len()));
            }
            if digits > 0 {
                text.insert(text.len() - digits, '.');
            }
            if x < 0. {
                text.insert(0, '-');
            }
            text
        }
        None => format!("{x:.digits$}"),
    }
}

/// The magnitude `a × 10^digits` rounded up, when it lies exactly halfway
/// between two integers: there Rust rounds to even and JavaScript up.
fn half_rounded_up(a: f64, digits: usize) -> Option<u128> {
    let bits = a.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = u128::from(bits & ((1 << 52) - 1));
    let (mantissa, power) = if exponent == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), exponent - 1075)
    };
    if power >= 0 || -power > 120 {
        return None;
    }
    let shift = (-power) as u32;
    let scaled = mantissa * 10u128.pow(digits as u32);
    let remainder = scaled & ((1u128 << shift) - 1);
    (remainder == 1u128 << (shift - 1)).then_some((scaled >> shift) + 1)
}

/// `String(number)`.
fn number_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0. { "Infinity" } else { "-Infinity" }.into();
    }
    let mut out = Vec::with_capacity(24);
    write_number(&mut out, x);
    String::from_utf8(out).unwrap()
}

/// The planned journey's identity: `prefix-` and the base-36 first eight
/// bytes of the SHA-256 of the payload's sorted-key JSON.
fn plan_id(prefix: &str, payload: &Obj) -> Option<String> {
    let mut text = String::new();
    stable_object(&mut text, payload)?;
    let digest = Sha256::digest(text.as_bytes());
    let mut value = u64::from_be_bytes(digest[..8].try_into().unwrap());
    let mut digits = vec![];
    loop {
        digits.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(value % 36) as usize]);
        value /= 36;
        if value == 0 {
            break;
        }
    }
    digits.reverse();
    Some(format!("{prefix}-{}", String::from_utf8(digits).unwrap()))
}

/// Studio's `stableJson`: sorted keys, and `undefined` written as such.
fn stable(out: &mut String, value: &J) -> Option<()> {
    match value {
        J::Undef => out.push_str("undefined"),
        J::Obj(object) => stable_object(out, object)?,
        J::Arr(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                // `join` writes an undefined element as nothing.
                if !matches!(item, J::Undef) {
                    stable(out, item)?;
                }
            }
            out.push(']');
        }
        J::Raw(value) => stable_value(out, value),
        J::Text(text) => stable_value(out, &serde_json::from_str(text).ok()?),
        J::Connector(_) => return None,
        primitive => {
            let mut bytes = vec![];
            write_j(&mut bytes, primitive);
            out.push_str(std::str::from_utf8(&bytes).ok()?);
        }
    }
    Some(())
}

fn stable_object(out: &mut String, object: &Obj) -> Option<()> {
    let mut entries: Vec<&(&str, J)> = object.0.iter().collect();
    entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    out.push('{');
    for (index, (key, value)) in entries.into_iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(key).ok()?);
        out.push(':');
        stable(out, value)?;
    }
    out.push('}');
    Some(())
}

fn stable_value(out: &mut String, value: &Value) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap());
                out.push(':');
                stable_value(out, &map[key]);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                stable_value(out, item);
            }
            out.push(']');
        }
        scalar => {
            let mut bytes = vec![];
            write_value(&mut bytes, scalar);
            out.push_str(std::str::from_utf8(&bytes).unwrap());
        }
    }
}

// ---------------------------------------------------------------------------
// `JSON.stringify`.

const SAFE_INTEGER: f64 = 9_007_199_254_740_992.;

fn write_j(out: &mut Vec<u8>, value: &J) {
    match value {
        J::Undef | J::Null => out.extend_from_slice(b"null"),
        J::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        J::Num(x) => write_number(out, *x),
        J::Str(s) => serde_json::to_writer(&mut *out, s.as_ref()).unwrap(),
        J::Arr(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_j(out, item);
            }
            out.push(b']');
        }
        J::Obj(object) => write_object(out, object),
        J::Raw(value) => write_value(out, value),
        J::Text(text) => out.extend_from_slice(text.as_bytes()),
        J::Connector(index) => {
            out.push(0);
            write!(out, "{index}").unwrap();
            out.push(0);
        }
    }
}

fn write_object(out: &mut Vec<u8>, object: &Obj) {
    out.push(b'{');
    let mut first = true;
    let mut write = |out: &mut Vec<u8>, key: &str, value: &J| {
        if matches!(value, J::Undef) {
            return;
        }
        if !first {
            out.push(b',');
        }
        first = false;
        serde_json::to_writer(&mut *out, key).unwrap();
        out.push(b':');
        write_j(out, value);
    };
    if object.0.iter().any(|(key, _)| array_index(key).is_some()) {
        let mut indices: Vec<_> = object
            .0
            .iter()
            .filter_map(|(k, v)| Some((array_index(k)?, *k, v)))
            .collect();
        indices.sort_by_key(|(index, _, _)| *index);
        for (_, key, value) in indices {
            write(out, key, value);
        }
        for (key, value) in object
            .0
            .iter()
            .filter(|(key, _)| array_index(key).is_none())
        {
            write(out, key, value);
        }
    } else {
        for (key, value) in &object.0 {
            write(out, key, value);
        }
    }
    out.push(b'}');
}

/// A value of the Result as JavaScript writes it after parsing it.
fn write_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) if (i as f64).abs() < SAFE_INTEGER => write!(out, "{i}").unwrap(),
            (_, Some(u)) if (u as f64) < SAFE_INTEGER => write!(out, "{u}").unwrap(),
            _ => write_number(out, n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => serde_json::to_writer(&mut *out, s).unwrap(),
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_value(out, item);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            out.push(b'{');
            for (index, (key, item)) in js_entries(map).enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, key).unwrap();
                out.push(b':');
                write_value(out, item);
            }
            out.push(b'}');
        }
    }
}

/// An object's own keys in JavaScript's order: array indices ascending,
/// then the rest as written.
fn js_entries(map: &Map<String, Value>) -> Box<dyn Iterator<Item = (&str, &Value)> + '_> {
    if map.keys().all(|key| array_index(key).is_none()) {
        return Box::new(map.iter().map(|(k, v)| (k.as_str(), v)));
    }
    let mut indices: Vec<_> = map
        .iter()
        .filter_map(|(k, v)| Some((array_index(k)?, k.as_str(), v)))
        .collect();
    indices.sort_by_key(|(index, _, _)| *index);
    Box::new(
        indices.into_iter().map(|(_, k, v)| (k, v)).chain(
            map.iter()
                .filter(|(k, _)| array_index(k).is_none())
                .map(|(k, v)| (k.as_str(), v)),
        ),
    )
}

/// The key's value as an array index: a canonical integer below 2^32 − 1.
fn array_index(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 10 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes.len() > 1 && bytes[0] == b'0' {
        return None;
    }
    key.parse::<u64>()
        .ok()
        .filter(|&n| n < u64::from(u32::MAX))
        .map(|n| n as u32)
}

/// `JSON.stringify(number)`: `null` unless finite, otherwise the shortest
/// round-trip digits in JavaScript's notation.
fn write_number(out: &mut Vec<u8>, x: f64) {
    if !x.is_finite() {
        out.extend_from_slice(b"null");
        return;
    }
    if x == 0. {
        out.push(b'0');
        return;
    }
    if x.fract() == 0. && x.abs() < SAFE_INTEGER {
        write!(out, "{}", x as i64).unwrap();
        return;
    }
    let start = out.len();
    serde_json::to_writer(&mut *out, &x).unwrap();
    let written = &out[start..];
    // JavaScript writes a magnitude from 10^-6 below 10^21 positionally.
    if x.abs() >= 1e-6 && x.abs() < 1e21 && !written.contains(&b'e') && !written.ends_with(b".0") {
        return;
    }
    let text = String::from_utf8(written.to_vec()).unwrap();
    out.truncate(start);
    let negative = text.starts_with('-');
    let text = text.trim_start_matches('-');
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().unwrap()),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits: Vec<u8> = whole.bytes().chain(fraction.bytes()).collect();
    let mut point = whole.len() as i32 + exponent;
    let leading = digits.iter().take_while(|&&d| d == b'0').count();
    digits.drain(..leading);
    point -= leading as i32;
    while digits.last() == Some(&b'0') {
        digits.pop();
    }
    let k = digits.len() as i32;
    let n = point;
    if negative {
        out.push(b'-');
    }
    if k <= n && n <= 21 {
        out.extend_from_slice(&digits);
        out.extend(std::iter::repeat_n(b'0', (n - k) as usize));
    } else if 0 < n && n <= 21 {
        out.extend_from_slice(&digits[..n as usize]);
        out.push(b'.');
        out.extend_from_slice(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.extend_from_slice(b"0.");
        out.extend(std::iter::repeat_n(b'0', (-n) as usize));
        out.extend_from_slice(&digits);
    } else {
        out.push(digits[0]);
        if k > 1 {
            out.push(b'.');
            out.extend_from_slice(&digits[1..]);
        }
        let e = n - 1;
        write!(out, "e{}{}", if e >= 0 { '+' } else { '-' }, e.abs()).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn js(x: f64) -> String {
        number_string(x)
    }

    #[test]
    fn numbers_read_as_javascript_writes_them() {
        for (x, text) in [
            (5., "5"),
            (-0., "0"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (123_456_789_012_345_680_000., "123456789012345680000"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (-71.0589123, "-71.0589123"),
            (2f64.powi(60), "1152921504606847000"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (5e-324, "5e-324"),
        ] {
            assert_eq!(js(x), text, "{x:e}");
        }
    }

    #[test]
    fn to_fixed_rounds_exact_halves_away_from_zero() {
        assert_eq!(to_fixed(0.0625, 3), "0.063");
        assert_eq!(to_fixed(-0.0625, 3), "-0.063");
        assert_eq!(to_fixed(0.1875, 3), "0.188");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(-0., 3), "0.000");
        assert_eq!(to_fixed(-0.0001, 3), "-0.000");
        assert_eq!(to_fixed(480.0166666, 3), "480.017");
        assert!(minutes(f64::NAN).is_nan());
    }

    #[test]
    fn math_round_halves_toward_positive_infinity() {
        assert_eq!(js_round(2.5), 3.);
        assert_eq!(js_round(-2.5), -2.);
        assert_eq!(js_round(0.49999999999999994), 0.);
    }

    #[test]
    fn integer_keys_come_first() {
        let value: Value = serde_json::from_str(r#"{"b":1,"10":2,"9":3,"a":4,"01":5}"#).unwrap();
        let mut out = vec![];
        write_value(&mut out, &value);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            r#"{"9":3,"10":2,"01":5,"a":4,"b":1}"#
        );
    }

    #[test]
    fn plan_ids_hash_sorted_json() {
        let payload =
            obj! { "b": J::Num(1.5), "a": J::Undef, "c": J::Arr(vec![J::s("x"), J::Undef]) };
        let mut text = String::new();
        stable_object(&mut text, &payload).unwrap();
        assert_eq!(text, r#"{"a":undefined,"b":1.5,"c":["x",]}"#);
        assert!(plan_id("p", &payload).unwrap().starts_with("p-"));
    }
}
