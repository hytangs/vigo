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
//! The port follows the server's functions one by one; keep the two in step.
//! `test/check-studio-presentation.mjs` compares their bytes, and fails once
//! the server's file differs from the one ported here:
//! `src/server/studio-route-plans.mjs` at SHA-256 8b3c7aaf375612c75b346340ac49957f2fd466adc4a95118c8e584f7d200d35a.
//!
//! Studio measures a coordinate snap's straight hop with JavaScript's
//! trigonometry, which Rust's does not match bit for bit. The body holds a
//! placeholder for each such distance and the answer lists the hop's
//! endpoints, for the server to measure and write in.

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write as _;
use vigo_format::js::{number_string, write_number};
use vigo_gtfs::jsval::{array_index, to_number, trim as js_trim};

use crate::decimal_rounding::to_fixed;

/// A presented response: Studio's body, with a placeholder for the distance of
/// each coordinate snap in `connectors` (origin and attachment, longitude
/// first).
pub(crate) struct Presented {
    pub body: Vec<u8>,
    pub connectors: Vec<[f64; 4]>,
}

/// Studio's plans for the detailed `trace`, or `None` when the server must
/// present it. The CLI prefixes the same inputs with `plan:` for one
/// ready plan. Everything else keeps the ordinary detailed response.
pub(crate) fn present(trace: &Value, inputs: &str) -> Option<Presented> {
    let plan = inputs.strip_prefix("plan:");
    let single = plan.is_some();
    let inputs = plan.unwrap_or(inputs);
    if single
        && (trace["status"] != "ready"
            || ["choices", "alternativeSearch", "window", "clockDate"]
                .iter()
                .any(|key| trace.get(key).is_some()))
    {
        return None;
    }
    let inputs: Inputs = serde_json::from_str(inputs).ok()?;
    let studio = Studio {
        body: Fields::new(&inputs.body)?,
        context: Fields::new(&inputs.context)?,
        policy: Cow::Owned(serde_json::from_str(inputs.walking_policy.get()).ok()?),
        policy_text: Some(inputs.walking_policy.get()),
        direct_walk_limit_km: inputs.direct_walk_limit_km.get(),
        horizon_minutes: inputs.horizon_minutes.get(),
        connectors: RefCell::default(),
    };
    let response = studio.response(trace)?;
    // A detailed CLI point has one plan. Forward its original bytes so the
    // adapter need not decode and re-encode every geometry coordinate.
    let value = if single {
        let J::Arr(choices) = response.get("choices") else {
            return None;
        };
        let [J::Obj(plan)] = choices.as_slice() else {
            return None;
        };
        if !plan.get("status").is("ready") {
            return None;
        }
        plan
    } else {
        &response
    };
    let mut body = Vec::with_capacity(if single { 48 << 10 } else { 256 << 10 });
    write_object(&mut body, value);
    Some(Presented {
        body,
        connectors: studio.connectors.into_inner(),
    })
}

/// Build the same plan from native inputs without encoding a Studio request
/// or round-tripping the answer through a second JSON parser.
pub(super) fn analysis_plan(
    body: &Value,
    raw: &Value,
    trace: &Value,
) -> super::Result<Option<Value>> {
    present_analysis(body, raw, trace, false)
}

// A failed waypoint leg is a component of the whole ordered query. It
// reports the leg's search horizon even for a walking or driving query.
pub(super) fn analysis_failure(body: &Value, leg: &Value) -> super::Result<Option<Value>> {
    present_analysis(body, leg, leg, true)
}

fn present_analysis(
    body: &Value,
    raw: &Value,
    trace: &Value,
    blocked_leg: bool,
) -> super::Result<Option<Value>> {
    static POLICY: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        serde_json::from_str(&super::build::policy::POLICY.identity)
            .expect("walking policy is a JSON object")
    });
    let horizon = body["horizonMinutes"].as_f64().unwrap_or(480.);
    let minutes = if body["timePreference"] == "arrive" {
        horizon.min(
            body["arriveMinutes"]
                .as_f64()
                .or_else(|| body["timeMinutes"].as_f64())
                .or_else(|| body["departMinutes"].as_f64())
                .unwrap_or(480.)
                .max(0.),
        )
    } else {
        horizon
    };
    let distance = if body["allowLongWalk"] == false {
        body["maxWalkKm"].as_f64().unwrap_or(1.6).clamp(0.2, 5.)
    } else {
        body["maxStreetKm"]
            .as_f64()
            .unwrap_or(50.)
            .clamp(0.05, 100.)
    };
    let limit = distance.min(minutes / 60. * WALKING_SPEED_KPH);
    let studio = Studio {
        body: Fields::Direct(body),
        context: Fields::Direct(&Value::Null),
        policy: Cow::Borrowed(&*POLICY),
        policy_text: None,
        direct_walk_limit_km: &number_string(limit),
        horizon_minutes: &number_string(horizon),
        connectors: RefCell::default(),
    };
    let plan = if blocked_leg {
        studio.blocked_plan(Some(raw), trace).map(Some)
    } else {
        studio.studio_plan(raw, trace)
    }
    .ok_or("Invalid analytical journey returned by engine")?;
    let Some(plan) = plan else { return Ok(None) };
    let mut value = owned(J::Obj(plan), &studio.connectors.borrow())?;
    if body["routingDataMode"] == "realtime" || trace["dataMode"] == "realtime" {
        let d = &mut value["diagnostics"];
        d["routingDataMode"] = json!("realtime");
        d["routingDataProvenance"]["mode"] = json!("realtime");
        let live_status = trace["diagnostics"]["realtime"]["status"].as_str();
        d["routingDataProvenance"]["realtimeApplied"] = json!(
            trace["dataMode"] == "realtime"
                && live_status.is_none_or(|status| matches!(
                    status,
                    "applied" | "partial" | "cancellations_only"
                ))
        );
        if trace["dataMode"] != "realtime" {
            d["realtimeRouting"] = json!({"mode":"full-snapshot","status":"scheduled_fallback",
                "fallbackReason":"realtime_snapshot_unavailable","appliedTrips":0,"canceledTrips":0,
                "coverage":{"inputUpdates":0,"appliedUpdates":0,"rejectedUpdates":0,"prunedUpdates":0,"complete":false}});
        } else if trace["diagnostics"]["realtime"].is_object() {
            let mut live = trace["diagnostics"]["realtime"].clone();
            let updates = live["feedTripUpdates"].as_u64().unwrap_or(0);
            if let Some(c) = live["coverage"].as_object_mut() {
                c.entry("inputUpdates").or_insert(json!(updates));
                c.entry("prunedUpdates").or_insert(json!(0));
            }
            d["realtimeRouting"] = live;
        }
    }
    Ok(Some(value))
}

/// Preserve the ready-plan ID algorithm for ordered journeys too.
pub(super) fn ordered_id(payload: &Value) -> String {
    let mut bytes = Vec::new();
    stable_value(&mut bytes, payload);
    hash_id("ordered", &bytes)
}

fn owned(j: J, connectors: &[[f64; 4]]) -> super::Result<Value> {
    Ok(match j {
        J::Undef | J::Null => Value::Null,
        J::Bool(b) => Value::Bool(b),
        J::Num(n) => super::analysis::numeric(n),
        J::Str(s) => Value::String(s.into_owned()),
        J::Arr(items) => Value::Array(
            items
                .into_iter()
                .map(|item| owned(item, connectors))
                .collect::<super::Result<_>>()?,
        ),
        J::Obj(object) => {
            let mut v = serde_json::Map::new();
            for (key, item) in object.0 {
                if !matches!(item, J::Undef) {
                    v.insert(key.to_owned(), owned(item, connectors)?);
                }
            }
            Value::Object(v)
        }
        J::Raw(value) => value.clone(),
        J::Text(text) => serde_json::from_str(text)?,
        J::Connector(index) => {
            let [a, b, c, d] = connectors[index];
            Value::from(vigo_format::js_math::haversine_km(a, b, c, d))
        }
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
enum Fields<'a> {
    Wire(HashMap<Cow<'a, str>, (&'a str, Value)>),
    Direct(&'a Value),
}

impl<'a> Fields<'a> {
    fn new(raw: &HashMap<Cow<'a, str>, &'a RawValue>) -> Option<Self> {
        raw.iter()
            .map(|(key, text)| {
                let value = serde_json::from_str(text.get()).ok()?;
                Some((key.clone(), (text.get(), value)))
            })
            .collect::<Option<_>>()
            .map(Self::Wire)
    }
    /// The field's value; `None` is JavaScript's `undefined`.
    fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Self::Wire(values) => values.get(key).map(|(_, value)| value),
            Self::Direct(values) => values.get(key),
        }
    }
    /// The field as the server would write it.
    fn echo(&self, key: &str) -> J<'_> {
        match self {
            Self::Wire(values) => values.get(key).map_or(J::Undef, |(text, _)| J::Text(text)),
            Self::Direct(values) => J::raw(values.get(key)),
        }
    }
    /// `field ?? fallback`, as the server would write it.
    fn echo_or<'s>(&'s self, key: &str, fallback: J<'s>) -> J<'s> {
        if self.get(key).is_some_and(|v| !v.is_null()) {
            self.echo(key)
        } else {
            fallback
        }
    }
}

/// A primitive nested input as the server would write it; objects are not
/// echoed, since their key order is lost.
fn primitive(value: Option<&Value>) -> Option<J<'_>> {
    match value {
        None => Some(J::Undef),
        Some(Value::Array(_) | Value::Object(_)) => None,
        Some(value) => Some(J::Raw(value)),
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
                js_order(
                    map.iter().map(|(key, item)| (key.as_str(), item)),
                    |key, item| self.set(key, J::Raw(item)),
                );
                Some(())
            }
            Some(_) => None,
        }
    }
    /// `...(from.key ? { key: from.key } : {})` for each key.
    fn copy_truthy(&mut self, from: Option<&'s Value>, keys: &[&'s str]) {
        for &key in keys {
            if let Some(value) = at(from, key).filter(|value| truthy(Some(value))) {
                self.set(key, J::Raw(value));
            }
        }
    }
    /// `...(from.key != null ? { key: from.key } : {})` for each key.
    fn copy_present(&mut self, from: Option<&'s Value>, keys: &[&'s str]) {
        for &key in keys {
            if let Some(value) = nullish(at(from, key)) {
                self.set(key, J::Raw(value));
            }
        }
    }
}

/// An object literal; its keys are distinct.
macro_rules! obj {
    ($($key:literal : $value:expr),* $(,)?) => {{
        let entries = vec![$(($key, $value)),*];
        debug_assert!(entries.iter().enumerate().all(|(i, (key, _))| entries[..i].iter().all(|(k, _)| k != key)));
        Obj(entries)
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
            J::Num(x) => truthy_number(*x),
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
    policy: Cow<'a, Value>,
    policy_text: Option<&'a str>,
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
    fn time_preference(&self) -> J<'static> {
        J::s(if self.arrive() { "arrive" } else { "depart" })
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
        // The server presents arrival windows, live data, waypoints,
        // depart-now and wheelchair Results. It sends no inputs for those it
        // can tell from the request (`studioPresentation`); they are checked
        // again here.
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
        // Every plan reports its routing status and that status's schema
        // (`resultDiagnostics`), so `decorateRoutingPlan` leaves it as it is.
        let index = number_or(at(trace_ref, "selectedChoice"), 0.)?;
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
        response.copy_truthy(trace_ref, &["earliestTransit"]);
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
        out.copy_truthy(trace_ref, &["walkingAccessPermission"]);
        out.set("walkingSpeedKph", J::Num(WALKING_SPEED_KPH));
        out.set("routingDataMode", J::s("scheduled"));
        out.set(
            "routingDataProvenance",
            J::Obj(self.provenance(trace, service_date)?),
        );
        out.set(
            "dataSemantics",
            self.context
                .echo_or("dataSemantics", J::Obj(Obj::default())),
        );
        let total = number_or(at(at(trace_ref, "timing"), "totalMs"), 0.)?;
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
    fn provenance<'s>(&'s self, trace: &'s Value, service_date: J<'s>) -> Option<Obj<'s>> {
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
                    "profile": primitive(at(options, "profile"))?.or(J::s("balanced")),
                    "speedKph": primitive(at(options, "speedKph"))?.or(J::Num(18.)),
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
            primitive(at(semantics, "transferSemanticsVersion"))?.or(J::Null),
        );
        let requested_time = if self.arrive() {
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
            "timeZone": self.context.echo_or("timeZone", J::raw(at(trace_ref, "timeZone")).or(J::s("UTC"))),
            "serviceDay": body.echo("serviceDay"),
            "timePreference": self.time_preference(),
            "requestedTimeMinutes": requested_time,
            "walkingPolicy": self.policy_text.map_or(J::Raw(&self.policy),J::Text),
            "searchParameters": J::Obj(search),
            "realtimeApplied": J::Bool(false),
            "cityRevision": J::raw(at(trace_ref, "cityRevision")).or(J::Null),
            "reproducibilityKey": J::raw(at(trace_ref, "queryFingerprint")).or(J::Null),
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
        out.copy_truthy(plan, &["windowSample", "choiceSupport"]);
        if let Some(choice) = at(plan, "selectedTimeChoice") {
            out.set("selectedTimeChoice", J::Raw(choice));
        }
        out.copy_truthy(plan, &["returnedStationCycle", "expandedWalkingLimitKm"]);
        out
    }

    /// `studioLeg`.
    fn studio_leg<'s>(&'s self, leg: &'s Value, index: usize, count: usize) -> Option<Obj<'s>> {
        let leg_ref = Some(leg);
        let field = |key: &str| at(leg_ref, key);
        let departure_minutes = number(field("departureMinutes"))?;
        let arrival_minutes = number(field("arrivalMinutes"))?;
        let end_name = |end: &str, point: &str, stop: &str, last: bool| {
            J::raw(at(field(end), "name"))
                .or(if last {
                    J::raw(at(self.body.get(point), "label"))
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
            "coordinates": J::raw(field("coordinates")).or(J::Arr(vec![])),
        };
        shared.copy_truthy(leg_ref, &["geometrySource"]);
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
            out.copy_truthy(leg_ref, &["fromStopId", "toStopId"]);
            out.spread(shared);
            out.set("stopCount", J::Num(0.));
            out.copy_present(
                leg_ref,
                &[
                    "transferSource",
                    "streetPathVerified",
                    "streetSegmentVerified",
                    "stationAccessStatus",
                    "stationAccessStopIds",
                    "stationPathSources",
                    "accessCost",
                    "stationGeometryStatus",
                    "stationDistanceStatus",
                ],
            );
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
        out.copy_truthy(leg_ref, &["fromStationGroupId", "toStationGroupId"]);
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
        out.copy_truthy(leg_ref, &["flexEstimate"]);
        out.copy_present(leg_ref, &["inSeatSeconds"]);
        out.spread(shared);
        out.set("stopIds", J::raw(field("stopIds")));
        out.set("stopCount", J::raw(field("stopCount")));
        out.copy_truthy(
            leg_ref,
            &["intermediateStops", "shapeId", "bridgedUntimedGapCount"],
        );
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
        out.copy_truthy(leg_ref, &["alerts", "fare"]);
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
        let destination = self.body.get("destination");
        let to_name = J::raw(at(destination, "label"))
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
            "timePreference": self.time_preference(),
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
                primitive(at(self.body.get("bike"), "profile"))?.or(J::s("balanced"))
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
            diagnostics.copy_truthy(at(raw_ref, "diagnostics"), &["traffic"]);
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
            "timePreference": self.time_preference(),
            "maxWalkKm": max_walk,
            "scheduleMode": J::s("none"),
            "choiceLabel": J::raw(at(raw_ref, "choiceLabel")).or(J::Str(label.into())),
            "recommended": J::raw(at(raw_ref, "recommended")).or(J::Bool(true)),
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
        } else if truthy_number(bridged) {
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
            "serviceDate": J::raw(at(Some(trace), "serviceDate")).or(self.body.echo("serviceDate")),
            "timePreference": self.time_preference(),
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
            J::raw(at(native, "scannedDepartures")).or(J::Num(0.)),
        );
        diagnostics.set(
            "relaxedStops",
            J::raw(at(native, "relaxedStops")).or(J::Num(0.)),
        );
        diagnostics.spread(self.result_diagnostics(trace)?);
        diagnostics.spread(self.window_diagnostics(trace, raw_ref));
        diagnostics.set("scheduleMode", J::s(schedule_mode));
        diagnostics.set(
            "timingPrecision",
            J::s(if conditional {
                "estimated"
            } else if truthy_number(bridged) {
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
            "timePreference": self.time_preference(),
            "maxWalkKm": J::raw(at(raw_ref, "expandedWalkingLimitKm")).or(self.body.echo("maxWalkKm")),
            "scheduleMode": J::s(schedule_mode),
            "choiceLabel": J::raw(at(raw_ref, "choiceLabel")).or(J::s(label)),
            "recommended": J::raw(at(raw_ref, "recommended")).or(J::Bool(!substitute)),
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
            let selected = number_or(self.body.get("maxWalkKm"), 1.2)?;
            let probe = number_or(
                nullish(at(access, "probeWalkMeters")).or(at(access, "maximumWalkMeters")),
                0.,
            )?;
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
            hint.copy_truthy(access, &["nearestStop"]);
            hint.set(
                "strategy",
                J::s(if truthy(at(access, "nearestStop")) {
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
            let deadline = number_or(
                nullish(body.get("arriveMinutes")).or(body.get("departMinutes")),
                0.,
            )?;
            let horizon = number_or(body.get("horizonMinutes"), 480.)?;
            js_max(0., deadline - horizon)
        } else {
            number_or(
                nullish(at(raw, "departureMinutes")).or(body.get("departMinutes")),
                0.,
            )?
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
        if self.mode_is("drive") {
            diagnostics.copy_truthy(at(raw, "diagnostics"), &["traffic"]);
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
            "timePreference": self.time_preference(),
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
            J::Num(number_or(
                nullish(body.get("maxStreetKm")).or(body.get("maxWalkKm")),
                50.,
            )?)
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
        if drive {
            diagnostics.copy_truthy(at(raw, "diagnostics"), &["traffic"]);
        }
        Some(obj! {
            "id": J::Str(format!("street-{mode}-blocked").into()),
            "status": J::s("blocked"),
            "travelMode": J::s(mode),
            "timePreference": self.time_preference(),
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
    if truthy_number(bridged) {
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
        Some(Value::Number(n)) => n.as_f64().is_some_and(truthy_number),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn truthy_number(x: f64) -> bool {
    x != 0. && !x.is_nan()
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
        Some(Value::String(s)) => Some(to_number(s)),
        Some(_) => None,
    }
}

/// `Number(value ?? fallback)`.
fn number_or(value: Option<&Value>, fallback: f64) -> Option<f64> {
    match nullish(value) {
        None => Some(fallback),
        value => number(value),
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

/// The planned journey's identity: `prefix-` and the base-36 first eight
/// bytes of the SHA-256 of the payload's sorted-key JSON.
fn plan_id(prefix: &str, payload: &Obj) -> Option<String> {
    let mut text = Vec::with_capacity(1 << 10);
    stable_object(&mut text, payload)?;
    Some(hash_id(prefix, &text))
}

fn hash_id(prefix: &str, text: &[u8]) -> String {
    let digest = Sha256::digest(text);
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
    format!("{prefix}-{}", String::from_utf8(digits).unwrap())
}

/// Studio's `stableJson`: sorted keys, and `undefined` written as such.
fn stable(out: &mut Vec<u8>, value: &J) -> Option<()> {
    match value {
        J::Undef => out.extend_from_slice(b"undefined"),
        J::Obj(object) => stable_object(out, object)?,
        J::Arr(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                // `join` writes an undefined element as nothing.
                if !matches!(item, J::Undef) {
                    stable(out, item)?;
                }
            }
            out.push(b']');
        }
        J::Raw(value) => stable_value(out, value),
        J::Text(text) => stable_value(out, &serde_json::from_str(text).ok()?),
        J::Connector(_) => return None,
        primitive => write_j(out, primitive),
    }
    Some(())
}

fn stable_object(out: &mut Vec<u8>, object: &Obj) -> Option<()> {
    let mut entries: Vec<&(&str, J)> = object.0.iter().collect();
    entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    out.push(b'{');
    for (index, (key, value)) in entries.into_iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write_key(out, key);
        stable(out, value)?;
    }
    out.push(b'}');
    Some(())
}

fn stable_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            out.push(b'{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_key(out, key);
                stable_value(out, item);
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                stable_value(out, item);
            }
            out.push(b']');
        }
        scalar => write_value(out, scalar),
    }
}

// ---------------------------------------------------------------------------
// `JSON.stringify`.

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
    js_order(
        object.0.iter().map(|(key, value)| (*key, value)),
        |key, value| {
            if matches!(value, J::Undef) {
                return;
            }
            if !first {
                out.push(b',');
            }
            first = false;
            write_key(out, key);
            write_j(out, value);
        },
    );
    out.push(b'}');
}

/// A value of the Result as JavaScript writes it after parsing it.
fn write_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Value::Number(n) => write_number(out, n.as_f64().unwrap_or(f64::NAN)),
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
            let mut first = true;
            js_order(
                map.iter().map(|(key, item)| (key.as_str(), item)),
                |key, item| {
                    if !first {
                        out.push(b',');
                    }
                    first = false;
                    write_key(out, key);
                    write_value(out, item);
                },
            );
            out.push(b'}');
        }
    }
}

/// `"key":`.
fn write_key(out: &mut Vec<u8>, key: &str) {
    serde_json::to_writer(&mut *out, key).unwrap();
    out.push(b':');
}

/// Visits an object's entries in JavaScript's order: array indices ascending,
/// then the other keys as inserted.
fn js_order<'k, V>(
    entries: impl Iterator<Item = (&'k str, V)> + Clone,
    mut each: impl FnMut(&'k str, V),
) {
    if entries.clone().all(|(key, _)| array_index(key).is_none()) {
        entries.for_each(|(key, value)| each(key, value));
        return;
    }
    let mut indices: Vec<_> = entries
        .clone()
        .filter_map(|(key, value)| Some((array_index(key)?, key, value)))
        .collect();
    indices.sort_by_key(|(index, _, _)| *index);
    for (_, key, value) in indices {
        each(key, value);
    }
    for (key, value) in entries.filter(|(key, _)| array_index(key).is_none()) {
        each(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_round_as_to_fixed_then_number() {
        assert_eq!(minutes(480.0166666), 480.017);
        assert_eq!(minutes(0.0625), 0.063);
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
        let mut text = vec![];
        stable_object(&mut text, &payload).unwrap();
        assert_eq!(text, br#"{"a":undefined,"b":1.5,"c":["x",]}"#);
        assert!(plan_id("p", &payload).unwrap().starts_with("p-"));
    }
}
