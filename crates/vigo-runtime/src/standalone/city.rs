use super::live_cache::Slot;
use super::predictions::Predictions;
use super::{Result, access::AccessContext, fail, flag, number};
use crate::realtime::{self, TimetableNames};
use crate::*;
use chrono::{Datelike, NaiveDate};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use vigo_format::IdMap;

pub(crate) fn routing_source_identity(metadata: &Value) -> Value {
    let mut identity = json!({"identityVersion":"vigo.routing.static-topology-source.v3"});
    for key in [
        "storeId",
        "schemaVersion",
        "transferSemanticsVersion",
        "transferGeneration",
    ] {
        identity[key] = metadata[key].clone();
    }
    if !metadata["accessibility"].is_null() {
        identity["accessibility"] = metadata["accessibility"]["profile"].clone();
    }
    // Match the City compiler's staticTopologySourceIdentity defaults. Older
    // valid Cities can omit optional counts; their persisted identity uses -1,
    // whereas null would incorrectly reject the unchanged database.
    for key in [
        "connectionCount",
        "transferCount",
        "stopCount",
        "bridgedUntimedGapCount",
    ] {
        identity[key] = metadata
            .get(key)
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(json!(-1));
    }
    identity
}

pub(crate) use vigo_format::Snapshot as Image;

fn str_path(p: &Path) -> Result<String> {
    Ok(p.to_str().ok_or("City paths must be UTF-8")?.to_owned())
}
fn read_json(p: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(p)?)?)
}
fn member_file(dir: &Path, entry: &Value) -> Result<String> {
    let name = entry["file"].as_str().ok_or("Missing CCH file")?;
    if !matches!(
        Path::new(name).components().collect::<Vec<_>>().as_slice(),
        [std::path::Component::Normal(_)]
    ) {
        return fail("CCH files must be adjacent to their snapshot");
    }
    let path = dir.join(name);
    if !fs::canonicalize(&path)?.starts_with(fs::canonicalize(dir)?) {
        return fail("CCH file must remain inside the City snapshot directory");
    }
    let size = entry["bytes"]
        .as_u64()
        .or_else(|| entry["bytes"].as_str()?.parse().ok())
        .ok_or("Missing CCH file size")?;
    if fs::metadata(&path)?.len() != size {
        return fail("CCH file size mismatch");
    }
    str_path(&path)
}
/// Read mapped routing files once, so the first queries in any region find
/// their pages in the operating system's (reclaimable) file cache.
fn prefetch(paths: impl IntoIterator<Item = impl AsRef<Path>>) {
    use std::io::Read;
    let mut buffer = vec![0; 1 << 20];
    for path in paths {
        if let Ok(mut file) = fs::File::open(path) {
            while matches!(file.read(&mut buffer), Ok(n) if n > 0) {}
        }
    }
}

pub(crate) fn cch_files(path: &Path, kind: &str) -> Result<(String, String, Option<String>)> {
    // Resolve the shared snapshot before admitting its adjacent hierarchy.
    // Legacy readers use the equivalent City-local hard links.
    let resolved = fs::canonicalize(path)?;
    let path = resolved.as_path();
    let image = Image::open(path, false)?;
    let dir = path.parent().ok_or("Missing snapshot directory")?;
    let format = if kind == "street" {
        "street-cch-v2-u10000"
    } else {
        "drive-cch-v2-t100-d100"
    };
    let prefix = format!("{}.{format}.", path.file_name().unwrap().to_string_lossy());
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&prefix) || !name.ends_with(".manifest.json") {
            continue;
        }
        let m = read_json(&entry.path())?;
        if m["schemaVersion"] != "vigo.native-cch-manifest.v1"
            || m["kind"] != kind
            || m["format"] != format
        {
            continue;
        }
        if [
            "magic",
            "version",
            "identity",
            "nodeCount",
            "edgeCount",
            "byteLength",
        ]
        .iter()
        .any(|k| m["sourceSnapshot"][k] != image.header[k])
        {
            continue;
        }
        let structure = member_file(dir, &m["structure"])?;
        let metric = member_file(
            dir,
            &m["metrics"][if kind == "street" { "walk" } else { "time" }],
        )?;
        let distance = if kind == "drive" {
            Some(member_file(dir, &m["metrics"]["distance"])?)
        } else {
            None
        };
        return Ok((structure, metric, distance));
    }
    fail(format!(
        "No source-matched {kind} CCH manifest; rebuild the City"
    ))
}

/// A store's prepared access profile for `key`.
fn access_profile_path(layout: &super::project::Layout, key: &str) -> PathBuf {
    let suffix = crate::route_materialization::stable_key_suffix(key.encode_utf16().collect());
    layout.sidecar(&format!(".native-access-profile.{suffix}.bin"))
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Stop {
    pub id: String,
    pub name: String,
    pub lon: f64,
    pub lat: f64,
    pub parent: String,
    pub location: u32,
}
pub(crate) struct Timetable {
    pub kernel: TimetableKernel,
    pub links: super::linked_trips::Links,
    pub stop_ids: Arc<[String]>,
    pub index: Arc<IdMap<String, u32>>,
    pub trip_ids: Arc<[String]>,
    pub route_ids: Arc<[String]>,
    pub trip_service_dates: Arc<[String]>,
    pub key: String,
    pub realtime: Value,
    /// Service calendar or resolved realtime changes for equivalent-view lookup.
    pub reuse_fingerprint: Option<[u8; 32]>,
    pub preparation: &'static str,
    pub complete_service_coverage: bool,
    pub coverage_end: Option<u32>,
    /// The resolved calls belong to this exact kernel, including when
    /// a scheduled query temporarily moves it to the timetable cache.
    pub(super) predictions: Option<Predictions>,
    /// Trips whose calls carry realtime predictions, ascending.
    pub realtime_trips: Arc<[u32]>,
    pub alerts: Option<Arc<crate::realtime::alerts::Alerts>>,
    /// For a realtime view: the clock its snapshot's freshness was read at
    /// and that reading's digest. The view's key names only the snapshot.
    pub realtime_validity: Option<RealtimeValidity>,
    /// Retained heap size. Reusing a view with new date labels or diagnostics invalidates it.
    pub heap: OnceLock<usize>,
}
#[derive(Clone, Copy)]
pub(crate) struct RealtimeValidity {
    pub digest: [u8; 32],
    pub observed_at: f64,
    next_change: Option<f64>,
}
impl RealtimeValidity {
    fn covers(self, now: f64) -> bool {
        now >= self.observed_at && self.next_change.is_none_or(|at| now < at)
    }
}
/// The realtime view the last live or snapshot query used, so that the
/// stream can derive it again while idle when its snapshot's freshness
/// changes. An inline snapshot is retained once its query has answered.
pub(crate) struct RealtimeTarget {
    /// None until a requested warm-up first activates the view.
    pub key: Option<String>,
    /// The activation's scalar options and source scopes.
    pub request: Value,
    pub start_date: Option<String>,
    /// The installed live snapshot the view derives from, by identifier.
    pub live: Option<String>,
    pub snapshot: Option<Value>,
    /// After a refresh that did not produce a current view, when to retry.
    pub retry_at: Option<f64>,
}
/// How long a realtime view keeps answering for an unchanged snapshot after
/// one of its records' freshness changes: `VIGO_REALTIME_GRACE_SECONDS`,
/// 30 by default. A stream derives the view again as soon as it is idle.
pub(crate) fn realtime_grace_seconds() -> f64 {
    static GRACE: OnceLock<f64> = OnceLock::new();
    *GRACE.get_or_init(|| {
        std::env::var("VIGO_REALTIME_GRACE_SECONDS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.)
            .unwrap_or(30.)
    })
}
/// Stop-domain inputs of timetable index preparation. They depend only on the
/// City's stops and access context, never on the active service, so every
/// scheduled and realtime view of the City shares them.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct TransferInputs {
    pub index: Arc<IdMap<String, u32>>,
    // Stops kept for direct service even when no trip in the view serves them.
    pub direct: Vec<u8>,
    pub coords: Vec<f64>,
    pub forbidden_from: Vec<u32>,
    pub forbidden_to: Vec<u32>,
    pub forbidden_same_stop: Vec<u8>,
    pub same_stop_transfer_minimum: Vec<u32>,
    pub transfer_from: Vec<u32>,
    pub transfer_to: Vec<u32>,
    pub transfer_seconds: Vec<f64>,
    pub station_offset: Vec<u32>,
    pub station_members: Vec<u32>,
    /// Each stop's parent station index, or `u32::MAX`.
    pub parents: Vec<u32>,
}
/// One SQLite read of a service-day view. It is retained so that each new
/// realtime snapshot derives its view without reading the schedule again.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ScheduleSource {
    pub key: String,
    #[serde(with = "super::live_cache::columns")]
    pub arrays: ServiceTimetableResult,
    pub names: TimetableNames,
}
impl ScheduleSource {
    pub fn new(key: String, mut arrays: ServiceTimetableResult) -> Self {
        fn shared(values: &mut Vec<String>) -> Arc<[String]> {
            std::mem::take(values).into()
        }
        let names = TimetableNames::new(
            shared(&mut arrays.stop_ids),
            shared(&mut arrays.trip_ids),
            shared(&mut arrays.route_ids),
            shared(&mut arrays.direction_ids),
            shared(&mut arrays.trip_service_dates),
        );
        // Service identifiers only select rows during the read.
        arrays.service_ids = Vec::new();
        Self { key, arrays, names }
    }
    pub fn schedule(&self) -> realtime::Schedule<'_> {
        let a = &self.arrays;
        realtime::Schedule {
            stop_count: a.stop_count,
            departure_seconds: &a.departure_seconds,
            arrival_seconds: &a.arrival_seconds,
            from_stop: &a.from_stop,
            to_stop: &a.to_stop,
            sequence: &a.sequence,
            segment_run: &a.segment_run,
            continuity_break: &a.continuity_break,
            can_board: &a.can_board,
            can_alight: &a.can_alight,
            trip_start: &a.trip_start,
            names: &self.names,
        }
    }
    pub fn heap_bytes(&self) -> usize {
        use super::memory::Heap;
        let a = &self.arrays;
        let n = &self.names;
        4 * (a.departure_seconds.len()
            + a.arrival_seconds.len()
            + a.from_stop.len()
            + a.to_stop.len()
            + a.sequence.len()
            + a.segment_trip.len()
            + a.segment_run.len()
            + a.trip_start.len())
            + a.continuity_break.len()
            + a.can_board.len()
            + a.can_alight.len()
            + n.stop_ids.heap_bytes()
            + n.trip_ids.heap_bytes()
            + n.route_ids.heap_bytes()
            + n.direction_ids.heap_bytes()
            + n.trip_service_dates.heap_bytes()
            + n.trip_index_bytes()
    }
}
/// The scalar options and source scopes timetable activation reads, without
/// the request's places or snapshot.
fn activation_options(request: &Value) -> Value {
    let mut options: serde_json::Map<String, Value> = request
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, v)| !v.is_array() && !v.is_object())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(scopes) = request.get("sourceScopes") {
        options.insert("sourceScopes".into(), scopes.clone());
    }
    Value::Object(options)
}
/// The query's service date and, when one is known, the City clock's zone.
fn realtime_clock(
    snapshot: &Value,
    request: &Value,
    metadata: &Value,
    city_zone: Option<&str>,
) -> Result<realtime::Clock> {
    let date = NaiveDate::parse_from_str(
        request["serviceDate"]
            .as_str()
            .ok_or("Missing serviceDate")?,
        "%Y-%m-%d",
    )?;
    let timezone = snapshot["timezone"]
        .as_str()
        .or_else(|| metadata["agencyTimezone"].as_str())
        .or(city_zone);
    Ok(realtime::Clock {
        date,
        zone: timezone.map(str::parse).transpose()?,
    })
}
/// Relative service days and their elapsed offsets both matter across DST.
fn schedule_fingerprint(
    date: NaiveDate,
    services: &BTreeSet<String>,
    instances: Option<&[ServiceInstance]>,
    end: Option<u32>,
    scopes: &str,
    allow: bool,
) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(
        "scheduled",
        services,
        end,
        scopes,
        allow,
        instances.is_some(),
    ))?);
    let mut last_day = "";
    for item in instances.into_iter().flatten() {
        if item.service_date != last_day {
            let day = NaiveDate::parse_from_str(&item.service_date, "%Y-%m-%d")?;
            hash.update([1]);
            hash.update((day - date).num_days().to_le_bytes());
            last_day = &item.service_date;
        }
        hash.update([0]);
        hash.update(item.offset_seconds.to_le_bytes());
        hash.update((item.service_id.len() as u64).to_le_bytes());
        hash.update(item.service_id.as_bytes());
    }
    Ok(hash.finalize().into())
}

pub(crate) struct Drive {
    pub automatic_traffic: Option<std::sync::Arc<vigo_traffic::Snapshot>>,
    pub kernel: DriveKernel,
    pub image: Arc<Image>,
}

/// The last walking-transfer index and what it was prepared from: the
/// transfer inputs, retained stops and walking speed. Timetable views that
/// differ only in departures, such as realtime snapshots, reuse it.
struct SharedTransferIndex {
    inputs: Arc<TransferInputs>,
    retained: Vec<u8>,
    speed: u64,
    index: Arc<vigo_route::timetable::TransferIndex>,
}

impl TransferInputs {
    fn retained(&self, source: &ServiceTimetableResult) -> Vec<u8> {
        let mut retained = self.direct.clone();
        for &s in source.from_stop.iter().chain(&source.to_stop) {
            retained[s as usize] = 1;
        }
        retained
    }
}
impl SharedTransferIndex {
    fn build(transfers: Arc<TransferInputs>, speed: f64, retained: Vec<u8>) -> Result<Self> {
        let view = crate::TimetablePreparationView {
            // Only the retained stop mask depends on the active services.
            // The kernel constructor validates the timetable columns.
            departure_seconds: &[],
            from_stop: &[],
            can_board: &[],
            retained_stops: &retained,
            coordinates: &transfers.coords,
            transfer_from: &transfers.transfer_from,
            transfer_to: &transfers.transfer_to,
            transfer_seconds: &transfers.transfer_seconds,
            forbidden_from: &transfers.forbidden_from,
            forbidden_to: &transfers.forbidden_to,
            station_offset: &transfers.station_offset,
            station_members: &transfers.station_members,
            walking_speed_kph: speed,
        };

        let index = Arc::new(vigo_route::timetable::prepare_transfer_index_view(&view)?);
        Ok(Self {
            inputs: transfers,
            retained,
            speed: speed.to_bits(),
            index,
        })
    }
}

// Reuse the bounded endpoint pool. Index construction finishes before
// endpoint searches start, and the caller computes the forward scan.
struct TimetableExecutor;
impl vigo_route::timetable::IndexExecutor for TimetableExecutor {
    fn join<A: Send, B: Send>(
        &self,
        forward: impl FnOnce() -> A + Send,
        reverse: impl FnOnce() -> B + Send,
    ) -> (A, B) {
        crate::join_endpoint_access(forward, reverse)
    }
}

/// An opening worker can either restore a projection or build it from
/// SQLite before the access context supplies the definitive stop order.
struct OpeningSchedule {
    source: ScheduleSource,
    persisted: bool,
}

// The default scheduled view runs through 06:00 on the following day.
// Keep a longer requested horizon in the same six-hour bands.
fn scheduled_horizon(end: f64) -> u32 {
    ((end.max(108_000.) / 21_600.).ceil() * 21_600.) as u32
}

/// A through service depends on every trip in its active calendars, including
/// trips beyond the query horizon and ones that a prediction cancels.
fn active_calendars(
    services: &BTreeSet<String>,
    instances: Option<&[ServiceInstance]>,
) -> Vec<String> {
    match instances {
        None => services.iter().cloned().collect(),
        Some(items) => items
            .iter()
            .map(|i| &i.service_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect(),
    }
}

impl OpeningSchedule {
    fn key(day: NaiveDate, coverage: Option<u32>, instances: Option<&[ServiceInstance]>) -> String {
        let days = instances.map(City::instance_days);
        match coverage {
            Some(end) => format!("{day}:scheduled:{end}:{days:?}"),
            None => format!("{day}:{days:?}"),
        }
    }

    fn new(source: ScheduleSource, live: bool, persisted: bool) -> Self {
        if live {
            source.names.trip_index();
        }
        Self { source, persisted }
    }

    fn hint(
        hint: &str,
        zones: &super::zones::ServiceZones,
        live: bool,
    ) -> Option<(NaiveDate, f64)> {
        let mut clock = std::env::var("VIGO_LIVE_CLOCK")
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let day = if hint == "now" {
            let (day, minutes) = super::clock::next_minute(zones.clock().ok()?).ok()?;
            clock.as_object_mut()?.remove("time");
            clock["timeMinutes"] = json!(minutes);
            clock["timePreference"] = json!("depart_at");
            day
        } else {
            NaiveDate::parse_from_str(hint, "%Y-%m-%d").ok()?
        };
        let end = if live {
            super::query::Options::parse(&clock).map_or(108000., |o| o.end)
        } else {
            f64::from(scheduled_horizon(0.))
        };
        Some((day, end))
    }

    fn build(mut input: ServiceTimetableInput, expected: u64, key: String) -> Option<Self> {
        let db = Connection::open_with_flags(&input.store_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
        input.stop_ids = db
            .prepare("SELECT stop_id FROM stops ORDER BY stop_id")
            .ok()?
            .query_map([], |r| r.get(0))
            .ok()?
            .collect::<rusqlite::Result<_>>()
            .ok()?;
        if input.stop_ids.len() as u64 != expected {
            return None;
        }
        let live = input.maximum_departure_seconds.is_none();
        let arrays = vigo_format::read_city_service_timetable(input).ok()?;
        let source = ScheduleSource::new(key, arrays);
        Some(Self::new(source, live, false))
    }

    fn matches(&self, key: &str, stops: &[Stop]) -> bool {
        self.source.key == key
            && self
                .source
                .names
                .stop_ids
                .iter()
                .eq(stops.iter().map(|s| &s.id))
    }
}

type Opening<T> = Option<std::thread::JoinHandle<Option<T>>>;
type PedestrianBundles = (Arc<cch::CchBundle>, Arc<cch::MetricBundle>);
pub struct City {
    live_cache: Option<super::live_cache::Cache>,
    opening_source: Opening<OpeningSchedule>,
    opening_hierarchy: Opening<PedestrianBundles>,
    pub(crate) path: PathBuf,
    /// The routing store; a City's is `routing/project.sqlite`.
    pub(crate) routing_db: PathBuf,
    pub(crate) db: Connection,
    pub(crate) manifest: Value,
    pub(crate) metadata: Value,
    /// The City clock and the zones of feeds whose service days it shifts.
    pub(crate) zones: super::zones::ServiceZones,
    pub(crate) street_bounds: Value,
    pub(crate) street_directory: PathBuf,
    pub(crate) context: Image,
    pub(crate) access: Arc<AccessContext>,
    pub(crate) stops: Vec<Stop>,
    pub(crate) stop_index: HashMap<String, usize>,
    pub(crate) members: Vec<String>,
    pub(crate) street: CoordinateKernel,
    pending_pedestrian_profile: Option<(PathBuf, String)>,
    pub(crate) drive: Option<Drive>,
    // Keep unused bicycle bookkeeping out of every transit-only City.
    pub(crate) bike: Option<Arc<crate::bike::BikeKernel>>,
    /// The bicycle network a background preparation is opening, if any.
    bike_opening: Option<std::sync::mpsc::Receiver<Option<Arc<crate::bike::BikeKernel>>>>,
    /// The driving network a background preparation is opening, if any.
    drive_opening: Option<std::sync::mpsc::Receiver<Option<Drive>>>,
    /// Today's timetable a background preparation is activating, by date.
    timetable_opening: Option<(String, std::sync::mpsc::Receiver<Option<Timetable>>)>,
    pub(crate) polling_enabled: bool,
    pub(crate) timetable: Option<Timetable>,
    /// What the active scenario view adds: new stops and planned services.
    pub(crate) scenario_view: Option<Arc<super::scenario_route::ScenarioPresentation>>,
    pub(crate) scenario_views: HashMap<String, Arc<super::scenario_route::ScenarioPresentation>>,
    /// A scenario Route keeps its view for the whole request.
    pub(crate) pinned_timetable: bool,
    pub(crate) frequency_sample: Option<(u64, u64)>,
    /// Whether the installed scenario has non-exact frequency runs to sample.
    pub(crate) scenario_random_runs: bool,
    /// Linked-trip candidates retained across timetables and date switches.
    pub(super) linked_candidates: super::linked_trips::CandidateCache,
    pub(crate) timetable_cache: super::timetable_cache::TimetableCache,
    pub(crate) query_workspace: Option<crate::timetable::TimetableQueryWorkspace>,
    pub(crate) timetable_preparations: u64,
    pub(crate) timetable_activation_ms: f64,
    pub(crate) timetable_preparation_profile: Value,
    pub(crate) flex_catalog: OnceLock<Arc<Value>>,
    /// Heap of the stop dictionary, access and manifest data, which never
    /// change after opening; measured once for the memory ledger.
    pub(crate) static_heap_bytes: OnceLock<usize>,
    /// Indices of stops with direct (origin) and arrival (destination)
    /// service, computed on the first straight-line access diagnosis.
    pub(crate) served_stop_indices: OnceLock<[Vec<u32>; 2]>,
    pub(super) flex_index: OnceLock<Arc<super::flex_index::FlexIndex>>,
    /// One-shot optimistic Flex access and egress per timetable stop for the
    /// next transit search, and whether that search's winner used them.
    pub(super) planned_flex: Option<Vec<super::planned_flex::Zone>>,
    pub(super) flex_overlay: Option<(HashMap<u32, f64>, HashMap<u32, f64>)>,
    pub(super) flex_witness: Option<super::flex_search::Witness>,
    /// While an arrive-by window samples, its choices' deferred shared services.
    pub(super) window_shared_legs: Option<Vec<super::shared_legs::DeferredSharedLegs>>,
    /// How many seconds later the last collected depart-at search could start
    /// and still find and settle the same journeys.
    pub(super) window_catch: f64,
    pub(crate) calendar: std::sync::OnceLock<super::calendar::CalendarIndex>,
    pub(crate) transfer_inputs: OnceLock<Arc<TransferInputs>>,
    transfer_index: Option<SharedTransferIndex>,
    pub(crate) route_types: OnceLock<Arc<HashMap<String, i64>>>,
    // The server's installed live snapshot, the one this query uses, and the
    // last live query, whose view a new snapshot derives ahead of demand.
    pub(crate) live: Option<Arc<super::realtime_poll::LiveSnapshot>>,
    pub(crate) query_live: Option<Arc<super::realtime_poll::LiveSnapshot>>,
    pub(crate) live_request: Option<(Value, Option<String>)>,
    pub(crate) query_start_date: Option<String>,
    /// Inline feed shared only within one composed route and its fixed start date.
    pub(super) query_inline: Option<Arc<Value>>,
    pub(super) query_inline_key: Option<String>,
    /// The realtime diagnostics of the last activation when they are not its
    /// view's own: an inert snapshot answered by the scheduled view, or a view
    /// kept within its grace while its snapshot's freshness has changed.
    pub(crate) realtime_report: Option<Value>,
    pub(crate) realtime_target: Option<RealtimeTarget>,
    /// Set while the stream derives a realtime view again: no grace applies.
    realtime_exact: bool,
    /// Trace and detailed results keep the complete endpoint access evidence;
    /// public results publish only its counts and timings.
    pub(crate) full_access_evidence: bool,
    pub(crate) indexed_matrix_journeys: bool,
    pub(crate) public_matrix_encoding: Option<vigo_model::MatrixArrayEncoding>,
    /// Only the outer public fixed-time Route may discard unpublished candidates.
    pub(super) select_public_choices: bool,
    pub(super) profile_point_search: bool,
    pub(super) omit_leg_lines: bool,
    pub(super) omit_intermediate_stops: bool,
    pub(crate) timetable_blocks: Option<TimetableBlockPool>,
    pub(crate) speed: f64,
    pub(crate) padding: f64,
    pub(crate) overhead: f64,
    pub(crate) shapes: ShapeGeometrySource,
    pub(crate) shape_cache: super::materialize::ShapeCache,
    // Immutable source metadata, shared by journeys in this City. These are
    // bounded by the City's routes/trips and never contain query answers.
    pub(crate) route_metadata: HashMap<String, Value>,
    pub(crate) trip_shape_ids: HashMap<String, Option<String>>,
    pub(crate) trip_details: HashMap<String, Value>,
    pub(crate) fare_engines: HashMap<String, Option<crate::fares::FareEngine>>,
    pub(crate) transfer_rows: HashMap<String, usize>,
    pub(crate) transfer_shortcut_rows: HashMap<String, usize>,
}
impl City {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_shared(path.as_ref(), &[])
    }
    /// Opens one routing store of a Studio project.
    pub fn open_project(path: impl AsRef<Path>, store: Option<&Path>) -> Result<Self> {
        let path = fs::canonicalize(path)?;
        Self::open_layout(super::project::Layout::project(&path, store)?, &[], None)
    }
    pub(crate) fn open_shared(
        path: &Path,
        residents: &[(&Path, &CoordinateKernel)],
    ) -> Result<Self> {
        let path = fs::canonicalize(path)?;
        Self::open_layout(super::project::Layout::city(&path)?, residents, None)
    }
    /// On a cold live query the street hierarchy and timetable source are
    /// independent. Start the source read while loading pedestrian access.
    /// Activation rechecks the exact slice, including freshness and scopes.
    pub(super) fn ensure_route_streets(&mut self, request: &Value) -> Result<()> {
        if self.pending_pedestrian_profile.is_none()
            || self.timetable.is_some()
            || (request.get("realtimeSnapshot").is_none()
                && request["routingDataMode"] != "realtime"
                && request["dataMode"] != "realtime")
            || request.get("sourceScopes").is_some()
        {
            return self.ensure_pedestrian_hierarchy();
        }
        let date = Self::validated_service_date(request)?;
        let services: BTreeSet<String> = match self.service_instances(request, date, None)? {
            Some(items) => items.into_iter().map(|i| i.service_id).collect(),
            None => self.services_on(date)?,
        };
        let services: Vec<_> = services.into_iter().collect();
        let permissions: bool = Self::connection_permissions(&self.db)?;
        let path = str_path(&self.routing_db)?;
        std::thread::scope(|scope| {
            let _ = std::thread::Builder::new()
                .name("vigo-live-source".into())
                .spawn_scoped(scope, || {
                    vigo_format::preload_city_services(&path, permissions, &services);
                });
            self.ensure_pedestrian_hierarchy()
        })
    }

    /// The timetable needs service and transfer metadata but never
    /// touches the pedestrian graph. Validate and load that graph while the
    /// caller builds the entire first timetable, including its search indexes.
    pub(super) fn activate_with_streets(
        &mut self,
        request: &Value,
        materialize: bool,
    ) -> Result<()> {
        if self.pending_pedestrian_profile.is_none()
            || self.timetable.is_some()
            || !std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            self.ensure_pedestrian_hierarchy()?;
            return self.activate(request);
        }
        let directory = self.path.clone();
        let member_count = self.members.len();
        let placeholder = CoordinateKernel::from_shared_snapshot(self.street.snapshot.clone());
        let mut street = std::mem::replace(&mut self.street, placeholder);
        let mut pending = self.pending_pedestrian_profile.take();
        let opening = self.opening_hierarchy.take();
        let (streets, timetable) = std::thread::scope(|scope| {
            let load = || -> Result<()> {
                Self::load_pedestrian(
                    &mut street,
                    &directory,
                    &mut pending,
                    member_count,
                    opening,
                )?;
                // The first point route needs the inverse pedestrian ranks
                // to unpack its walks. Build them alongside the timetable.
                if materialize {
                    street.prepare_street_path_query();
                }
                Ok(())
            };
            let worker = std::thread::Builder::new()
                .name("vigo-pedestrian".into())
                .spawn_scoped(scope, load)
                .ok();
            let timetable = self.activate(request);
            (
                worker.map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e))),
                timetable,
            )
        });
        self.street = street;
        self.pending_pedestrian_profile = pending;
        match streets {
            Some(result) => result?,
            None => self.ensure_pedestrian_hierarchy()?,
        }
        timetable
    }

    pub(crate) fn ensure_pedestrian_hierarchy(&mut self) -> Result<()> {
        Self::load_pedestrian(
            &mut self.street,
            &self.path,
            &mut self.pending_pedestrian_profile,
            self.members.len(),
            self.opening_hierarchy.take(),
        )
    }
    fn load_pedestrian(
        street: &mut CoordinateKernel,
        directory: &Path,
        pending: &mut Option<(PathBuf, String)>,
        member_count: usize,
        opening: Opening<PedestrianBundles>,
    ) -> Result<()> {
        if let Some((structure, metric)) = opening.and_then(|h| h.join().ok().flatten()) {
            street.install_shared_street_cch(structure, metric)?;
        }
        if street.street_cch_load_diagnostics().is_none() {
            let snapshot = directory.join("osm/street-index.sqlite.street-accelerator-v7.bin");
            let (structure_path, metric_path, _) = cch_files(&snapshot, "street")?;
            street.load_street_cch_index(StreetCchLoadInput {
                structure_path,
                metric_path,
            })?;
        }
        if let Some((path, key)) = &*pending {
            street.load_access_profile_snapshot(str_path(path)?, key.clone())?;
            if street
                .profile
                .as_ref()
                .is_none_or(|p| p.member_lons.len() != member_count)
            {
                return fail("Coordinate access member count mismatch");
            }
            *pending = None;
        }
        Ok(())
    }
    pub(super) fn open_layout(
        layout: super::project::Layout,
        residents: &[(&Path, &CoordinateKernel)],
        requested_day: Option<&OnceLock<String>>,
    ) -> Result<Self> {
        let path = layout.root.clone();
        // File-level links let each City keep its own terminal overlay while
        // the base snapshot and hierarchy live in one shared directory.
        let street_directory =
            fs::canonicalize(path.join("osm/street-index.sqlite.street-accelerator-v7.bin"))?
                .parent()
                .ok_or("Street snapshot has no parent directory")?
                .to_path_buf();
        let mut manifest = layout.manifest.clone();
        if manifest["schemaVersion"] != "vigo.city.v1" {
            return fail("Expected a prepared vigo.city.v1 City");
        }
        // Load the shared graph alongside routing metadata. The pedestrian
        // hierarchy and access profile are opened only for pedestrian queries;
        // Drive uses its own hierarchy and must not depend on those files.
        let street_path = path.join("osm/street-index.sqlite.street-accelerator-v7.bin");
        let first_day = std::env::var("VIGO_LIVE_START")
            .or_else(|_| std::env::var("VIGO_TRANSIT_START"))
            .ok()
            .or_else(|| requested_day.and_then(OnceLock::get).cloned())
            .filter(|_| residents.is_empty());
        let live_first = first_day.is_some() && std::env::var_os("VIGO_LIVE_START").is_some();
        let opening_hierarchy = if first_day.is_some() {
            let snapshot = street_path.clone();
            std::thread::Builder::new()
                .name("vigo-transit-hierarchy".into())
                .spawn(move || {
                    let (structure_path, metric_path, _) = cch_files(&snapshot, "street").ok()?;
                    open_street_cch_bundles(&StreetCchLoadInput {
                        structure_path,
                        metric_path,
                    })
                    .ok()
                })
                .ok()
        } else {
            None
        };
        let street_load = (!residents
            .iter()
            .any(|(directory, _)| *directory == street_directory))
        .then(|| {
            let street_path = street_path.clone();
            std::thread::spawn(move || {
                CoordinateKernel::new(street_path.to_string_lossy().into_owned())
                    .map_err(|error| error.to_string())
            })
        });
        let db_path = layout.routing.clone();
        let live_cache = first_day
            .as_ref()
            .and_then(|_| super::live_cache::Cache::for_store(&db_path));
        let mut opening_source = None;
        let mut opening_links = live_cache.as_ref().and_then(|c| c.opening(Slot::Links));
        let opening_transfers = live_cache.as_ref().and_then(|c| c.opening(Slot::Transfers));
        if db_path.with_extension("sqlite-wal").exists() {
            return fail("City must be immutable and checkpointed (unexpected SQLite WAL)");
        }
        let db = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-2048;")?;
        let mut metadata = json!({});
        for row in db
            .prepare("SELECT key,value FROM metadata")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        {
            let (k, v) = row?;
            metadata[k] = serde_json::from_str(&v).unwrap_or(Value::String(v));
        }
        // Inexact frequency templates are read as departures every headway;
        // Cities compiled earlier describe the former waiting estimate.
        if let Some(limitations) = metadata["routingLimitations"].as_array_mut() {
            for limitation in limitations {
                if limitation["code"] == "frequency_based_service" {
                    limitation["detail"] = json!(
                        "Frequency-based trips (GTFS exact_times=0) depart every headway from each window's start. Actual departures may differ; times are estimates."
                    );
                }
            }
        }
        if metadata["maximumServiceTimeSeconds"].as_f64().is_none()
            || metadata["minimumServiceTimeSeconds"].as_f64().is_none()
        {
            let (minimum, maximum) = db.query_row(
                "SELECT COALESCE(MIN(departure),0),COALESCE(MAX(arrival),0) FROM connections",
                [],
                |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?)),
            )?;
            metadata["minimumServiceTimeSeconds"] = json!(minimum);
            metadata["maximumServiceTimeSeconds"] = json!(maximum);
        }
        if metadata["schemaVersion"] != "vigo.routing.store.v4"
            || metadata["transferSemanticsVersion"] != "vigo.routing.transfers.v4"
        {
            return fail("Rebuild City with the current routing/transfer format");
        }
        if !matches!(
            metadata["serviceModel"].as_str(),
            Some("exact-date" | "exact-date-multi-feed")
        ) {
            return fail("Rebuild City from GTFS; only exact-date service models are supported");
        }
        let zones = super::zones::ServiceZones::admit(&metadata)?;
        let mut linked_candidates = super::linked_trips::CandidateCache::default();
        let calendar = OnceLock::new();
        // A first transit request can arrive while the routing store opens.
        // Decode its likely service slice alongside the graph and stops.
        // The actual query still selects its exact services. The store checks
        // generation and coverage and reads any missing slice normally.
        if let Some(hint) = first_day.or_else(|| requested_day.and_then(OnceLock::get).cloned())
            && !zones.shifted()
            && let Some((day, end)) = OpeningSchedule::hint(&hint, &zones, live_first)
            && let Ok(index) = super::calendar::CalendarIndex::load(&db)
            && let Ok(permissions) = Self::connection_permissions(&db)
            && let Ok(store) = str_path(&db_path)
        {
            if opening_links.is_none() {
                linked_candidates.prefetch(&db_path);
            }
            let maximum = metadata["maximumServiceTimeSeconds"]
                .as_f64()
                .unwrap_or_default();
            let expected = metadata["stopCount"].as_u64().unwrap_or_default();
            let minimum = if live_first {
                0.
            } else {
                metadata["minimumServiceTimeSeconds"]
                    .as_f64()
                    .unwrap_or_default()
            };
            let instances = zones.clock().ok().and_then(|zone| {
                Self::dated_instances(&index, zone, day, minimum, maximum, end)
                    .ok()
                    .flatten()
            });
            let coverage = (!live_first).then_some(end as u32);
            let key = OpeningSchedule::key(day, coverage, instances.as_deref());
            if let Some(cache) = &live_cache {
                // A horizon-limited prefix is never a complete feed base.
                let slot = if live_first {
                    Slot::schedule(&key)
                } else {
                    Slot::prefix(&key)
                };
                opening_source = cache.open_with(slot, move |source| {
                    OpeningSchedule::new(source, live_first, true)
                });
            }
            if opening_source.is_some() && opening_links.is_none() {
                // A restored timetable skips the connection scan that normally
                // supplies block boundaries. Recover missing links alongside
                // City loading. Activation still checks the requested services.
                let ids = active_calendars(&index.services_on(day), instances.as_deref());
                opening_links = linked_candidates.prepare_first(&db_path, &ids, live_cache.clone());
            }
            if opening_source.is_none() {
                let services = index.services_on(day);
                opening_source = std::thread::Builder::new()
                    .name("vigo-transit-prefetch".into())
                    .spawn(move || {
                        // A single scheduled day can use the prepared City
                        // timetable directly. Avoid expanding a duplicate.
                        if expected < 1000 || (!live_first && instances.is_none()) {
                            let ids = active_calendars(&services, instances.as_deref());
                            vigo_format::preload_city_services(&store, permissions, &ids);
                            return None;
                        }
                        OpeningSchedule::build(
                            ServiceTimetableInput {
                                store_path: store,
                                stop_ids: vec![],
                                service_ids: services.into_iter().collect(),
                                has_connection_permissions: permissions,
                                segment_count: None,
                                service_instances: instances,
                                maximum_departure_seconds: coverage,
                            },
                            expected,
                            key,
                        )
                    })
                    .ok();
            }
            let _ = calendar.set(index);
        }
        let access_path = layout.sidecar(".access-context.bin");
        let (context, mut access, cached_stops) =
            match live_cache.as_ref().and_then(|c| c.access(&access_path)) {
                Some((context, access, stops)) => (context, access, Some(stops)),
                None => {
                    let (context, access) =
                        Image::open_projected(&access_path, AccessContext::decode)?;
                    (context, access, None)
                }
            };
        if access.schema_version != "vigo.routing.access-context.v2"
            || !access.materialized.stop_access_index.ready
        {
            return fail("A prepared access context is required; rebuild the City");
        }
        let identity = routing_source_identity(&metadata);
        let mut header = [0u8; 100];
        File::open(&db_path)?.read_exact(&mut header)?;
        let mut generation = fs::metadata(&db_path)?.len().to_string();
        for offset in [24, 28, 40, 92] {
            generation.push_str(&format!(
                ":{}",
                u32::from_be_bytes(header[offset..offset + 4].try_into()?)
            ));
        }
        let expected = format!("{}\n{}|", serde_json::to_string(&identity)?, generation);
        if access.source_artifact_identity != expected {
            return fail("Prepared access context does not match the routing database");
        }
        if layout.derived {
            // A project store carries its own accessibility profile, and its
            // revision is the store generation every sidecar was prepared for.
            manifest["accessibility"] = metadata["accessibility"].clone();
            manifest["revisionId"] = json!(format!(
                "store-{}",
                &format!("{:x}", Sha256::digest(expected.as_bytes()))[..16]
            ));
        }
        let policy: Value = serde_json::from_str(&access.access_policy_identity)?;
        if policy["transferWalkingTimeFloor"] != "distance-at-configured-speed-v1"
            || policy["unpricedPathways"] != "typed-estimates-otherwise-excluded-v2"
            || policy["pathwayCostModel"]["id"]
                != "stairs-one-second-per-step-gates-five-seconds-v1"
            || policy["pathwayCostModel"]["secondsPerStair"] != 1
            || policy["pathwayCostModel"]["gateSeconds"] != 5
            || policy["stationStreetAnchors"] != "declared-entrances-v1"
            || policy["stationStreetTransfers"] != "entrance-pathway-chain-v1"
            || policy["streetAttachment"] != "nearest-vertex-or-reciprocal-edge-v3"
        {
            return fail(
                "Prepared station walking times are stale; prepare the City with the current VIGO runtime",
            );
        }
        let speed = number(&policy, "walkingSpeedKph", 4.8, 1., 8.)?;
        let padding = number(&policy, "accessPaddingFactor", 1., 0.75, 3.)?;
        let overhead = number(&policy, "accessOverheadSeconds", 0., 0., 900.)?;
        let save_access = cached_stops.is_none();
        let stops = if let Some(stops) = cached_stops {
            stops
        } else {
            let records = std::mem::take(&mut access.materialized.stop_records);
            let mut stops = Vec::with_capacity(records.len());
            for (id, s) in records {
                let location = s.location_type.as_u64().unwrap_or(0) as u32;
                let coordinate = |value: &Value| -> Result<f64> {
                    match value.as_f64() {
                        Some(value) => Ok(value),
                        None if value.is_null() && [3, 4].contains(&location) => Ok(f64::NAN),
                        _ => fail("Invalid stop coordinate"),
                    }
                };
                stops.push(Stop {
                    id,
                    name: s.name.as_str().unwrap_or("").to_owned(),
                    lon: coordinate(&s.lon)?,
                    lat: coordinate(&s.lat)?,
                    parent: s.parent_station.as_str().unwrap_or("").to_owned(),
                    location,
                });
            }
            stops
        };
        if Some(stops.len() as u64) != metadata["stopCount"].as_u64() {
            return fail("Prepared stop count mismatch");
        }
        let access = Arc::new(access);
        if save_access
            && let Some(cache) = &live_cache
            && let Ok(header) = serde_json::to_vec(&context.header)
        {
            cache.save_background(Slot::Access, (header, access.clone(), stops.clone()));
        }
        let stop_index: HashMap<_, _> = stops
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id.clone(), i))
            .collect();
        let eligible: HashSet<&str> = access
            .materialized
            .stop_access_index
            .departure_service_stop_ids
            .iter()
            .chain(
                &access
                    .materialized
                    .stop_access_index
                    .arrival_service_stop_ids,
            )
            .map(String::as_str)
            .collect();
        let members: Vec<String> = stops
            .iter()
            .filter(|s| s.location != 1 && (eligible.contains(s.id.as_str()) || s.location != 0))
            .map(|s| s.id.clone())
            .collect();
        let street_db = Connection::open_with_flags(
            path.join("osm/street-index.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let street_profile: Option<String> = street_db
            .query_row(
                "SELECT value FROM metadata WHERE key='accessibility'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let street_accessibility: Value = street_profile
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or(Value::Null);
        let profile = &metadata["accessibility"]["profile"];
        if profile != &manifest["accessibility"]["profile"]
            || profile != &street_accessibility["profile"]
            || (!profile.is_null() && profile != "wheelchair-strict-v1")
        {
            return fail("City accessibility profiles do not match; rebuild the complete City");
        }
        // A street store built without a basemap has no coverage bounds; its
        // endpoints are then judged by street attachment alone.
        let basemap: Option<String> = street_db
            .query_row(
                "SELECT value FROM metadata WHERE key='localBasemap'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let street_bounds = match basemap {
            Some(basemap) => serde_json::from_str::<Value>(&basemap)?["bounds"].clone(),
            None => Value::Null,
        };
        drop(street_db);
        let street_header = Image::open(&street_path, false)?;
        if street_header.header["identity"]["schemaVersion"] != "vigo.street.store.v6" {
            return fail(
                "Street pedestrian restrictions are stale; rebuild the City from the source OSM PBF",
            );
        }
        let mut street = match street_load {
            Some(load) => load.join().map_err(|_| "Street graph loader panicked")??,
            None => residents
                .iter()
                .find(|(directory, _)| *directory == street_directory)
                .ok_or("Missing resident street graph")?
                .1
                .share_streets()?,
        };
        let terminal = path.join("osm/street-index.sqlite.terminal-access-v1.json");
        if terminal.exists() && street.terminal_access.is_none() {
            street.configure_terminal_access(str_path(&terminal)?)?;
        } else if !terminal.exists()
            && ["endpoints", "authorized_endpoints"]
                .iter()
                .any(|m| manifest["streetStore"]["terminalAccess"]["model"] == *m)
        {
            return fail("Missing terminal-access artifact for private endpoints City");
        }
        // A City's street build always carries its source fingerprint. A
        // Studio store's streets may not, and its profile then records none.
        let fingerprint = match street_header.header["identity"]["sourceFingerprint"].as_str() {
            Some(fingerprint) => fingerprint,
            None if layout.derived => "",
            None => return fail("Missing street source fingerprint"),
        };
        if layout.derived {
            // The newest prepared profile for this store, street and policy.
            let key = super::project::profile_key(&layout, |key| {
                let parts: Vec<_> = key.split(':').collect();
                Ok(parts.len() == 6
                    && parts[0] == "coordinate-access-v11"
                    && percent_decode(parts[1])? == expected
                    && percent_decode(parts[5])? == access.access_policy_identity
                    && parts[3].parse::<usize>().ok() == Some(members.len())
                    && percent_decode(parts[2])?
                        .split('|')
                        .any(|v| v == fingerprint))
            })?;
            manifest["routingStore"]["nativeCoordinateAccess"]["profileKey"] = json!(key);
        }
        let key = manifest["routingStore"]["nativeCoordinateAccess"]["profileKey"]
            .as_str()
            .ok_or("Missing prepared coordinate access profile")?;
        let key_parts: Vec<_> = key.split(':').collect();
        if key_parts.len() != 6
            || key_parts[0] != "coordinate-access-v11"
            || percent_decode(key_parts[1])? != expected
            || percent_decode(key_parts[5])? != access.access_policy_identity
            || key_parts[3].parse::<usize>()? != members.len()
        {
            return fail("Prepared coordinate access profile identity is stale");
        }
        if street_header.header["identity"]["accessibility"] != metadata["accessibility"]["profile"]
        {
            return fail("Street snapshot accessibility profile does not match the City");
        }
        if !percent_decode(key_parts[2])?
            .split('|')
            .any(|v| v == fingerprint)
        {
            return fail("Coordinate profile belongs to another street source");
        }
        let pending_pedestrian_profile = Some((access_profile_path(&layout, key), key.to_owned()));
        let transfer_rows = access
            .materialized
            .transfers
            .origins()
            .enumerate()
            .map(|(i, id)| (id.clone(), i))
            .collect();
        let transfer_shortcut_rows = access
            .materialized
            .transfer_shortcuts
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (id.clone(), i))
            .collect();
        let transfer_inputs = OnceLock::new();
        if let Some(inputs) = opening_transfers.and_then(|h| h.join().ok().flatten()) {
            let _ = transfer_inputs.set(Arc::new(inputs));
        }
        if let Some(links) = opening_links.and_then(|h| h.join().ok().flatten()) {
            linked_candidates = links;
        }
        Ok(Self {
            live_cache,
            opening_source,
            opening_hierarchy,
            shapes: ShapeGeometrySource::new(str_path(&db_path)?)?,
            shape_cache: super::materialize::ShapeCache::default(),
            route_metadata: HashMap::new(),
            trip_shape_ids: HashMap::new(),
            trip_details: HashMap::new(),
            fare_engines: HashMap::new(),
            path,
            routing_db: db_path,
            db,
            manifest,
            metadata,
            zones,
            street_bounds,
            street_directory,
            context,
            access,
            stops,
            stop_index,
            members,
            street,
            pending_pedestrian_profile,
            drive: None,
            bike: None,
            bike_opening: None,
            drive_opening: None,
            timetable_opening: None,
            polling_enabled: false,
            timetable: None,
            scenario_view: None,
            scenario_views: HashMap::new(),
            pinned_timetable: false,
            frequency_sample: None,
            scenario_random_runs: false,
            linked_candidates,
            static_heap_bytes: OnceLock::new(),
            served_stop_indices: OnceLock::new(),
            timetable_cache: super::timetable_cache::TimetableCache::from_env()?,
            query_workspace: None,
            timetable_preparations: 0,
            timetable_activation_ms: 0.,
            timetable_preparation_profile: Value::Null,
            flex_catalog: Default::default(),
            flex_index: Default::default(),
            planned_flex: None,
            flex_overlay: None,
            flex_witness: None,
            window_shared_legs: None,
            window_catch: 0.,
            calendar,
            transfer_inputs,
            transfer_index: None,
            route_types: OnceLock::new(),
            live: None,
            query_live: None,
            live_request: None,
            query_start_date: None,
            query_inline: None,
            query_inline_key: None,
            realtime_report: None,
            realtime_target: None,
            realtime_exact: false,
            full_access_evidence: false,
            indexed_matrix_journeys: false,
            public_matrix_encoding: None,
            select_public_choices: false,
            profile_point_search: false,
            omit_leg_lines: false,
            omit_intermediate_stops: false,
            timetable_blocks: Some(Default::default()),
            speed,
            padding,
            overhead,
            transfer_rows,
            transfer_shortcut_rows,
        })
    }
    pub fn info(&self) -> Value {
        let mut access =
            serde_json::to_value(self.street.profile_diagnostics()).unwrap_or(Value::Null);
        if let Some(object) = access.as_object_mut() {
            object.remove("profileKey");
        }
        json!({"schemaVersion":"vigo.standalone.city.v1","name":self.manifest["name"],"revisionId":self.manifest["revisionId"],"sources":self.manifest["sources"],"runtime":"rust","resourcePolicy":{"memoryCapacityBytes":crate::resources::memory_capacity(),"swapCountsAsRam":false},"accessibility":self.metadata["accessibility"],"routing":self.manifest["routingStore"],"streets":self.manifest["streetStore"],"warnings":self.metadata["routingLimitations"],"memory":{
            "ledger":self.memory_ledger(),"sharedStreetOwners":self.street.shared_street_owners(),"street":self.street.diagnostics(),"access":access,
            "timetable":self.timetable.as_ref().map(|t| t.kernel.diagnostics()),
            "timetablePreparations":self.timetable_preparations,
            "calendarIndexBytes":self.calendar.get().map_or(0, |c| c.heap_bytes()),
            "timetableSharedColumns":self.timetable_blocks.as_ref().map(|p| json!({
                "uniqueBytes":p.unique_bytes(), "indexBytes":p.index_bytes(),
                "uniqueBlocks":p.unique_blocks(),
                "references":self.timetable.iter().chain(self.timetable_cache.entries()).map(|t| t.kernel.source_block_references()).sum::<usize>()})),
            "timetableCache":{"entries":self.timetable_cache.entries().count(),
                "retainedBytes":self.timetable_cache.bytes,"budgetBytes":self.timetable_cache.budget,
                "hits":self.timetable_cache.hits,"evictions":self.timetable_cache.evictions},
            "timetableCoverageEndSeconds":self.timetable.as_ref().and_then(|t|t.coverage_end),
            "geometry":self.shape_cache.diagnostics(),"driveLoaded":self.drive.is_some(),
            "scope":"estimated retained native allocations and mapped file sizes; not RSS or container peak"}})
    }
    pub(crate) fn stop(&self, id: &str) -> Result<&Stop> {
        self.stop_index
            .get(id)
            .map(|&i| &self.stops[i])
            .or_else(|| self.scenario_view.as_ref()?.stops.get(id))
            .ok_or_else(|| format!("Unknown stopId: {id}").into())
    }
    fn calendar(&self) -> Result<&super::calendar::CalendarIndex> {
        if self.calendar.get().is_none() {
            let index = super::calendar::CalendarIndex::load(&self.db)?;
            let _ = self.calendar.set(index);
        }
        Ok(self.calendar.get().unwrap())
    }
    pub(super) fn complete_service_coverage(
        &self,
        services: &BTreeSet<String>,
        scopes: &Option<BTreeSet<String>>,
    ) -> Result<bool> {
        Ok(match scopes {
            // Every selected source must run on the date.
            Some(selected) => {
                selected.len() <= 1
                    || selected.iter().all(|scope| {
                        services
                            .iter()
                            .any(|id| id.split_once('\u{1f}').is_some_and(|(s, _)| s == scope))
                    })
            }
            None => self.calendar()?.complete(services),
        })
    }
    pub(super) fn services_on(&self, date: NaiveDate) -> Result<BTreeSet<String>> {
        Ok(self.calendar()?.services_on(date))
    }
    fn service_instances(
        &self,
        request: &Value,
        date: NaiveDate,
        coverage_end: Option<u32>,
    ) -> Result<Option<Vec<ServiceInstance>>> {
        if request.get("time").is_none() && request.get("timeMinutes").is_none() {
            return self.feed_service_instances(date, None);
        }
        let opt = super::query::Options::parse(request)?;
        let zone = self.zones.clock()?;
        let maximum = self.metadata["maximumServiceTimeSeconds"]
            .as_f64()
            .unwrap_or(0.);
        let minimum = if coverage_end.is_some() {
            self.metadata["minimumServiceTimeSeconds"]
                .as_f64()
                .unwrap_or(0.)
        } else {
            0.
        };
        let end = coverage_end.map_or(opt.end, f64::from);
        if self.zones.shifted() {
            return self.feed_service_instances(date, Some((minimum, maximum, end)));
        }
        Self::dated_instances(self.calendar()?, zone, date, minimum, maximum, end)
    }
    fn instance_days(instances: &[ServiceInstance]) -> BTreeSet<(&String, i32)> {
        instances
            .iter()
            .map(|v| (&v.service_date, v.offset_seconds))
            .collect()
    }
    fn dated_instances(
        index: &super::calendar::CalendarIndex,
        zone: chrono_tz::Tz,
        date: NaiveDate,
        minimum: f64,
        maximum: f64,
        end: f64,
    ) -> Result<Option<Vec<ServiceInstance>>> {
        let epoch = |day: NaiveDate| super::calendar::service_epoch(zone, day);
        let origin = epoch(date)?;
        let mut days = vec![];
        for delta in -3..=5 {
            let Some(day) = date.checked_add_signed(chrono::Duration::days(delta)) else {
                continue;
            };
            let offset = epoch(day)? - origin;
            // Keep the previous service days' overnight tails throughout the
            // clock date. Otherwise changing depart/arrive horizons repeatedly
            // discards and rebuilds an almost identical timetable.
            if delta != 0 && ((offset as f64) + minimum > end || (offset as f64) + maximum < 0.) {
                continue;
            }
            days.push((day, offset as i32));
        }
        if days.len() == 1 && days[0].0 == date {
            return Ok(None);
        }
        let mut instances = vec![];
        for (day, offset_seconds) in days {
            for service_id in index.services_on(day) {
                instances.push(ServiceInstance {
                    service_id,
                    offset_seconds,
                    service_date: day.to_string(),
                });
            }
        }
        Ok(Some(instances))
    }
    /// Every feed's service days on the City clock of `date`, when some
    /// feed keeps another zone's; see [`super::zones::ServiceZones::instances`].
    fn feed_service_instances(
        &self,
        date: NaiveDate,
        reach: Option<(f64, f64, f64)>,
    ) -> Result<Option<Vec<ServiceInstance>>> {
        if !self.zones.shifted() {
            return Ok(None);
        }
        self.zones
            .instances(date, reach, |day| self.services_on(day))
    }
    pub(crate) fn validated_service_date(request: &Value) -> Result<NaiveDate> {
        let date_text = request["serviceDate"]
            .as_str()
            .ok_or("serviceDate (YYYY-MM-DD) is required for transit")?;
        let date = NaiveDate::parse_from_str(date_text, "%Y-%m-%d")?;
        if date.format("%Y-%m-%d").to_string() != date_text || !(1..=9999).contains(&date.year()) {
            return fail("Invalid serviceDate");
        }
        let day = [
            "monday",
            "tuesday",
            "wednesday",
            "thursday",
            "friday",
            "saturday",
            "sunday",
        ][date.weekday().num_days_from_monday() as usize];
        let service_day = if day == "saturday" || day == "sunday" {
            day
        } else {
            "weekday"
        };
        if request.get("serviceDay").is_some_and(|v| v != service_day) {
            return fail("serviceDay disagrees with serviceDate");
        }
        Ok(date)
    }
    /// Stop-level GTFS transfer rules at one stop, ranked as GTFS ranks them:
    /// a platform's own rule before the rule it inherits from its station.
    /// Route- and trip-scoped rules are not applied.
    fn resolve_stop_transfer_rules(
        &self,
        index: &IdMap<String, u32>,
        forbidden_same_stop: &mut [u8],
        same_stop_transfer_minimum: &mut [u32],
    ) {
        let rules = (|| -> rusqlite::Result<Vec<(String, String, u8, u32)>> {
            let exists: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='transfer_rules')",
                [],
                |r| r.get(0),
            )?;
            if !exists {
                return Ok(vec![]);
            }
            let mut statement = self.db.prepare(
                "SELECT from_stop_id,to_stop_id,transfer_type,COALESCE(min_transfer_time,0) FROM transfer_rules \
                 WHERE transfer_type<4 AND from_stop_id=to_stop_id AND from_route_id IS NULL AND to_route_id IS NULL \
                 AND from_trip_id IS NULL AND to_trip_id IS NULL",
            )?;
            statement
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
        })()
        .unwrap_or_default();
        if rules.is_empty() {
            return;
        }
        // Each stop under itself and every ancestor station, with its hops.
        let mut members = HashMap::<&str, Vec<(u32, u8)>>::new();
        for (id, &stop) in index {
            let mut current = id.as_str();
            for depth in 0..=8u8 {
                members.entry(current).or_default().push((stop, depth));
                match self.stop(current).ok().map(|s| s.parent.as_str()) {
                    Some(parent) if !parent.is_empty() && parent != current => current = parent,
                    _ => break,
                }
            }
        }
        // (depth, kind, minimum): the shallowest rule governs; among equally
        // specific ones the stricter (forbidden, then the longer minimum).
        let mut governing = HashMap::<u32, (u8, u8, u32)>::new();
        for (stop_id, _, kind, minimum) in &rules {
            for &(stop, depth) in members.get(stop_id.as_str()).map_or(&[][..], Vec::as_slice) {
                let rule = (depth, *kind, *minimum);
                governing
                    .entry(stop)
                    .and_modify(|best| {
                        let stricter = (rule.1 == 3, rule.2) > (best.1 == 3, best.2);
                        if rule.0 < best.0 || (rule.0 == best.0 && stricter) {
                            *best = rule;
                        }
                    })
                    .or_insert(rule);
            }
        }
        for (stop, (_, kind, minimum)) in governing {
            let stop = stop as usize;
            forbidden_same_stop[stop] = u8::from(kind == 3);
            same_stop_transfer_minimum[stop] = if kind == 2 { minimum } else { 0 };
        }
    }
    fn transfer_inputs_for(&self, stop_ids: &[String]) -> TransferInputs {
        let index: IdMap<String, u32> = stop_ids
            .iter()
            .enumerate()
            .map(|(i, s)| (s.clone(), i as u32))
            .collect();
        let n = stop_ids.len();
        let saved = &self.access.materialized;
        let direct: HashSet<&str> = saved
            .stop_access_index
            .direct_service_stop_ids
            .iter()
            .map(String::as_str)
            .collect();
        let direct = stop_ids
            .iter()
            .map(|s| u8::from(direct.contains(s.as_str())))
            .collect();
        let coords = stop_ids
            .iter()
            .flat_map(|id| {
                self.stop(id)
                    .map(|s| [s.lon, s.lat])
                    .unwrap_or([f64::NAN; 2])
            })
            .collect();
        let forbidden: HashSet<&str> = saved
            .forbidden_transfer_pairs
            .iter()
            .map(String::as_str)
            .collect();
        let mut forbidden_from = vec![];
        let mut forbidden_to = vec![];
        let mut forbidden_same_stop = vec![0; n];
        let mut same_stop_transfer_minimum = vec![0; n];
        for pair in &forbidden {
            if let Some((a, b)) = pair.split_once('\0')
                && let (Some(&a), Some(&b)) = (index.get(a), index.get(b))
            {
                forbidden_from.push(a);
                forbidden_to.push(b);
                if a == b {
                    forbidden_same_stop[a as usize] = 1;
                }
            }
        }
        let edges = saved.transfers.edge_count()
            + saved
                .transfer_shortcuts
                .iter()
                .map(|(_, rows)| rows.len())
                .sum::<usize>();
        let mut transfer_from = Vec::with_capacity(edges);
        let mut transfer_to = Vec::with_capacity(edges);
        let mut transfer_seconds = Vec::with_capacity(edges);
        for (row, from) in saved.transfers.origins().enumerate() {
            let Some(&a) = index.get(from) else {
                continue;
            };
            for edge in saved.transfers.row(row) {
                if let Some(&b) = index.get(edge.to_stop_id) {
                    // The shared transfer index applies forbidden pairs to
                    // all edges, including station shortcuts and fallbacks.
                    let duration = edge.min_transfer_time.unwrap_or(0.);
                    // Staying at a stop is governed by its minimum. A self-loop
                    // walk would let a cheaper inherited rule bypass it.
                    if a == b {
                        if forbidden_same_stop[a as usize] == 0 {
                            same_stop_transfer_minimum[a as usize] = duration.max(0.) as u32;
                        }
                        continue;
                    }
                    transfer_from.push(a);
                    transfer_to.push(b);
                    transfer_seconds.push(duration);
                }
            }
        }
        self.resolve_stop_transfer_rules(
            &index,
            &mut forbidden_same_stop,
            &mut same_stop_transfer_minimum,
        );
        let mut station_offset = vec![0];
        let mut station_members = vec![];
        for (from, shortcuts) in &saved.transfer_shortcuts {
            let Some(&a) = index.get(from) else {
                continue;
            };
            for edge in shortcuts {
                if let Some(&b) = index.get(&*edge.to_stop_id) {
                    transfer_from.push(a);
                    transfer_to.push(b);
                    transfer_seconds.push(edge.min_transfer_time);
                }
            }
        }
        let declared: HashSet<_> = saved.declared_pathway_stops.iter().collect();
        for (_, members) in &saved.station_members {
            if members.iter().any(|id| declared.contains(id)) {
                continue;
            }
            for id in members {
                if let Some(&i) = index.get(id) {
                    station_members.push(i);
                }
            }
            station_offset.push(station_members.len() as u32);
        }
        let parents = stop_ids
            .iter()
            .map(|id| {
                self.stop(id)
                    .ok()
                    .and_then(|s| index.get(&s.parent).copied())
                    .unwrap_or(u32::MAX)
            })
            .collect();
        TransferInputs {
            parents,
            index: Arc::new(index),
            direct,
            coords,
            forbidden_from,
            forbidden_to,
            forbidden_same_stop,
            same_stop_transfer_minimum,
            transfer_from,
            transfer_to,
            transfer_seconds,
            station_offset,
            station_members,
        }
    }
    fn connection_permissions(db: &Connection) -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='connection_permissions')",
            [],
            |r| r.get(0),
        )?)
    }
    /// Consume the speculative read only for the actual service days and
    /// stop order. On a miss, rebuild from the City and repair the slot.
    fn read_schedule(
        &mut self,
        services: BTreeSet<String>,
        instances: Option<Vec<ServiceInstance>>,
        coverage_end: Option<u32>,
        key: String,
        publish: Option<Slot>,
    ) -> Result<ScheduleSource> {
        let prepared = self
            .opening_source
            .take()
            .and_then(|job| job.join().ok().flatten())
            .filter(|entry| entry.matches(&key, &self.stops));
        let persisted = prepared.as_ref().is_some_and(|entry| entry.persisted);
        let mut source = match prepared {
            Some(entry) => entry.source,
            None => {
                // The reader retains complete trips for these service IDs. Another
                // horizon can replay them without reopening SQLite.
                let has_permissions: bool = Self::connection_permissions(&self.db)?;
                let arrays = vigo_format::read_city_service_timetable(ServiceTimetableInput {
                    store_path: str_path(&self.routing_db)?,
                    stop_ids: self.stops.iter().map(|s| s.id.clone()).collect(),
                    service_ids: services.into_iter().collect(),
                    has_connection_permissions: has_permissions,
                    segment_count: None,
                    service_instances: instances,
                    maximum_departure_seconds: coverage_end,
                })?;
                ScheduleSource::new(key, arrays)
            }
        };
        let writer = publish.filter(|_| !persisted).zip(self.live_cache.as_ref());
        // Live views retain the immutable source. A scheduled prefix only
        // needs shared columns while a writer is taking a snapshot.
        if coverage_end.is_none() || writer.is_some() {
            source = source.share_columns();
        }
        if let Some((slot, cache)) = writer {
            cache.save_background(slot, source.clone());
        }
        Ok(source)
    }
    /// The transfer buffer is a search parameter, not part of the timetable:
    /// every buffer reuses the same resident, cached or scenario timetable.
    pub(super) fn apply_transfer_buffer(&mut self, request: &Value) -> Result<()> {
        let buffer = number(request, "minimumTransferBufferMinutes", 0., 0., 60.)?;
        if let Some(timetable) = self.timetable.as_mut() {
            timetable
                .kernel
                .set_minimum_transfer_buffer_seconds(buffer as u32 * 60);
        }
        Ok(())
    }
    /// The requested source feeds of a merged City, or None for all of them.
    pub(super) fn selected_scopes(&self, request: &Value) -> Result<Option<BTreeSet<String>>> {
        let Some(value) = request.get("sourceScopes") else {
            return Ok(None);
        };
        let available: BTreeSet<String> = self.metadata["sourceStores"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|store| store["scope"].as_str())
            .filter(|scope| !scope.trim().is_empty())
            .map(str::to_owned)
            .collect();
        let selected: BTreeSet<String> = value
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or("sourceScopes must be a nonempty array of source feed scopes")?
            .iter()
            .map(|v| {
                v.as_str()
                    .filter(|scope| available.contains(*scope))
                    .map(str::to_owned)
                    .ok_or_else(|| format!("Unknown source scope: {v}"))
            })
            .collect::<std::result::Result<_, _>>()?;
        Ok((selected.len() < available.len()).then_some(selected))
    }
    pub(crate) fn activate(&mut self, request: &Value) -> Result<()> {
        if self.pinned_timetable {
            return Ok(());
        }
        // A scheduled warm-up cannot answer a live request. Its compacted
        // source is shared independently, without waiting for a second kernel.
        if self.query_live.is_some() || request.get("realtimeSnapshot").is_some() {
            self.timetable_opening = None;
        } else {
            self.adopt_prepared_timetable(request["serviceDate"].as_str());
        }
        let started = std::time::Instant::now();
        let result = self
            .activate_inner(request)
            .and_then(|()| self.apply_transfer_buffer(request));
        if result.is_ok() {
            self.scenario_view = None;
        }
        self.timetable_activation_ms += started.elapsed().as_secs_f64() * 1000.;
        result
    }
    fn activate_inner(&mut self, request: &Value) -> Result<()> {
        let started = std::time::Instant::now();
        let date = Self::validated_service_date(request)?;
        let date_text = request["serviceDate"].as_str().unwrap();
        let allow = flag(request, "allowStreetTransfers", true)?;
        let buffer = number(request, "minimumTransferBufferMinutes", 0., 0., 60.)?;
        if buffer.fract() != 0. {
            return fail("minimumTransferBufferMinutes must be an integer");
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs_f64();
        let complete_coverage = flag(request, "requireCompleteServiceCoverage", false)?;
        // Ordinary morning/evening requests share a stable prefix through
        // 06:00 the next day. Longer searches grow it in six-hour blocks;
        // narrower queries reuse the already loaded superset. Clipping avoids
        // loading an entire next day for a horizon that only reaches midnight.
        let clocked = request.get("time").is_some() || request.get("timeMinutes").is_some();
        // A supplied snapshot overrides the server's live one for this query.
        let live = self.query_live.clone();
        let start_date = self.query_start_date.clone();
        let shared = self.query_inline.clone();
        let inline_snapshot = request
            .get("realtimeSnapshot")
            .map(|s| shared.as_deref().unwrap_or(s));
        let snapshot = inline_snapshot.or(live.as_deref().map(|l| &l.snapshot));
        self.realtime_report = None;
        // A snapshot with no fresh update and no alert changes no trip: the
        // scheduled view answers for it, with the realtime diagnostics it
        // would have reported.
        let inert = snapshot.and_then(|s| realtime::inert(s, now));
        if let (Some(stale), Some(s)) = (inert, snapshot) {
            let mut diagnostics = realtime::inert_diagnostics(stale, s);
            if let Some(live) = live
                .as_deref()
                .filter(|_| request.get("realtimeSnapshot").is_none())
            {
                diagnostics["snapshot"] = json!({"source":"server","id":live.id,
                    "generation":live.generation,"feeds":s["feeds"]});
            }
            self.realtime_report = Some(diagnostics);
        }
        let snapshot = snapshot.filter(|_| inert.is_none());
        let live = live.as_ref().filter(|_| inert.is_none());
        let coverage_end = if clocked && snapshot.is_none() {
            Some(scheduled_horizon(
                super::query::Options::parse(request)?.end,
            ))
        } else {
            None
        };
        // A resident scheduled prefix already establishes the active services.
        // Resolve calendars only when it grows or the service date changes.
        // A realtime view derives from the retained source read of the same
        // service days. Its key excludes the snapshot, transfers and buffer.
        // A City case routes on some source feeds of a merged City.
        let scopes = self.selected_scopes(request)?;
        let scoped = |id: &str| {
            scopes.as_ref().is_none_or(|s| {
                id.split_once('\u{1f}')
                    .is_some_and(|(scope, _)| s.contains(scope))
            })
        };
        let scope_key = scopes.as_ref().map_or(String::new(), |s| {
            format!(
                ":scopes={}",
                s.iter().cloned().collect::<Vec<_>>().join("\u{1f}")
            )
        });
        // Limit the search index, never the scheduled source or feed resolution.
        // Both the view key and correction context include these bounds.
        let live_bounds = if clocked
            && snapshot.is_some()
            && inline_snapshot.is_none()
            && self.stops.len() >= 1000
        {
            super::live_window::bounds(request)
        } else {
            None
        };
        let (key, instances, source_key) = if coverage_end.is_some() {
            (
                format!("{date_text}:{allow}:scheduled{scope_key}"),
                None,
                None,
            )
        } else {
            let instances = self.service_instances(request, date, None)?.map(|all| {
                all.into_iter()
                    .filter(|v| scoped(&v.service_id))
                    .collect::<Vec<_>>()
            });
            let days_key = instances.as_deref().map(Self::instance_days);
            // A live snapshot is named by its content identifier, so a large
            // feed is not serialized again for every query. Freshness, which
            // changes with the clock, is not part of the key: the view records
            // the reading it was built with.
            let inline = if snapshot.is_some() {
                inline_snapshot.unwrap_or(&Value::Null)
            } else {
                &Value::Null
            };
            let live_id = live
                .as_ref()
                .filter(|_| inline.is_null())
                .map(|l| &l.cache_key);
            let realtime_key = match self
                .query_inline_key
                .as_ref()
                .filter(|_| inline.is_object())
            {
                Some(key) => key.clone(),
                None => {
                    let key = format!(
                        "{:x}",
                        Sha256::digest(serde_json::to_vec(&(
                            realtime::routing_identity(inline),
                            live_id,
                            &start_date
                        ))?)
                    );
                    if shared.is_some() && inline.is_object() {
                        self.query_inline_key = Some(key.clone());
                    }
                    key
                }
            };
            let source_key = snapshot
                .is_some()
                .then(|| format!("{date_text}:{days_key:?}{scope_key}"));
            (
                format!(
                    "{date_text}:{allow}:{realtime_key}:{days_key:?}{scope_key}:{live_bounds:?}"
                ),
                instances,
                source_key,
            )
        };
        // A realtime view answers while its snapshot's freshness reading is
        // unchanged, and within the grace after it changes.
        // Within the immutable snapshot's next clock boundary there is
        // no need to walk every record again. A backwards clock or an
        // elapsed boundary always requires an independent reading.
        let publication = live.filter(|_| inline_snapshot.is_none());
        // A scheduled query can intervene between two live observations.
        // Bring back the exact base, subject to the same validity and context
        // checks as a correction of the active view.
        if let Some(delta) = publication.and_then(|l| l.correction.as_ref())
            && self
                .timetable
                .as_ref()
                .is_none_or(|t| t.realtime_validity.is_none())
            && let Some(index) = self.timetable_cache.find_publication(delta.previous)
        {
            self.restore_timetable(index);
        }
        let saved = snapshot.and_then(|_| {
            self.timetable
                .iter()
                .chain(self.timetable_cache.entries())
                .find(|t| t.key == key)
                .and_then(|t| t.realtime_validity)
                .filter(|saved| saved.covers(now))
        });
        // Only a correction of the resident publication can inherit its
        // freshness reading. A clock boundary, skipped generation or a
        // different service view goes through normal resolution.
        let correction = publication.and_then(|l| {
            let d = l.correction.as_ref()?;
            let active = self.timetable.as_ref()?;
            let mut reading = active.realtime_validity?;
            if active.predictions.as_ref()?.publication != Some(d.previous) || !reading.covers(now)
            {
                return None;
            }
            if let Some(clock) = &d.old_clock {
                let new = &l.snapshot["feedTimestamp"];
                if !realtime::fresh(clock, now) || !realtime::fresh(new, now) {
                    return None;
                }
                let expiry = (new.as_f64()? + 180.).next_up();
                reading.next_change = Some(reading.next_change.map_or(expiry, |v| v.min(expiry)));
            }
            Some((d, reading))
        });
        let saved = saved.or_else(|| correction.map(|(_, v)| v));
        let validity = snapshot.map(|s| {
            saved.map_or_else(
                || Sha256::digest(realtime::validity(s, now)).into(),
                |v| v.digest,
            )
        });
        let grace = if self.realtime_exact {
            0.
        } else {
            realtime_grace_seconds()
        };
        let current = |t: &Timetable| match (t.realtime_validity, validity) {
            (Some(saved), Some(digest)) => {
                saved.digest == digest || (now - saved.observed_at).abs() <= grace
            }
            _ => true,
        };
        if inert.is_some() {
            self.realtime_target = None;
        } else if snapshot.is_some() {
            self.realtime_target = Some(RealtimeTarget {
                key: Some(key.clone()),
                request: activation_options(request),
                start_date: start_date.clone(),
                live: live
                    .as_ref()
                    .filter(|_| request.get("realtimeSnapshot").is_none())
                    .map(|l| l.id.clone()),
                snapshot: self
                    .realtime_target
                    .take()
                    .filter(|t| t.key.as_deref() == Some(key.as_str()))
                    .and_then(|t| t.snapshot),
                retry_at: None,
            });
        }
        if self.timetable.as_ref().is_some_and(|t| {
            t.key == key
                && coverage_end.is_none_or(|end| t.coverage_end.is_some_and(|saved| saved >= end))
                && current(t)
        }) {
            self.report_lag(validity, now);
            if complete_coverage && !self.timetable.as_ref().unwrap().complete_service_coverage {
                return fail(
                    "Incomplete service coverage across source feeds on the requested date",
                );
            }
            self.install_query_workspace();
            return Ok(());
        }
        if let Some(index) = self
            .timetable_cache
            .find(&key, coverage_end)
            .filter(|&index| current(self.timetable_cache.get(index)))
        {
            if complete_coverage && !self.timetable_cache.get(index).complete_service_coverage {
                return fail(
                    "Incomplete service coverage across source feeds on the requested date",
                );
            }
            self.restore_timetable(index);
            self.install_query_workspace();
            self.report_lag(validity, now);
            return Ok(());
        }
        let instances = if coverage_end.is_some() {
            self.service_instances(request, date, coverage_end)?
                .map(|all| all.into_iter().filter(|v| scoped(&v.service_id)).collect())
        } else {
            instances
        };
        let mut services = self.services_on(date)?;
        services.retain(|id| scoped(id));
        let complete_service_coverage = self.complete_service_coverage(&services, &scopes)?;
        if complete_coverage && !complete_service_coverage {
            return fail("Incomplete service coverage across source feeds on the requested date");
        }
        let mut reuse_fingerprint = None;
        if snapshot.is_none() {
            let fingerprint = schedule_fingerprint(
                date,
                &services,
                instances.as_deref(),
                coverage_end,
                &scope_key,
                allow,
            )?;
            reuse_fingerprint = Some(fingerprint);
            if let Some(resident) = self.equivalent_timetable(fingerprint) {
                // The fingerprint agrees on relative days, UTC offsets and
                // calendar exceptions. Rewrite the few distinct absolute
                // date labels carried by physical and through-running trips.
                let old = NaiveDate::parse_from_str(&resident.key[..10], "%Y-%m-%d")?;
                let shift = date - old;
                if let Some(instances) = instances.as_ref() {
                    let mut dates = HashMap::new();
                    for item in instances {
                        if !dates.contains_key(item.service_date.as_str()) {
                            let new = NaiveDate::parse_from_str(&item.service_date, "%Y-%m-%d")?;
                            dates.insert(item.service_date.as_str(), (new - shift).to_string());
                        }
                    }
                    let labels: HashMap<_, _> =
                        dates.into_iter().map(|(new, old)| (old, new)).collect();
                    for day in Arc::make_mut(&mut resident.trip_service_dates) {
                        if let Some(&label) = labels.get(day.as_str()) {
                            day.clear();
                            day.push_str(label);
                        }
                    }
                }
                resident.key = key;
                resident.heap.take();
                self.install_query_workspace();
                return Ok(());
            }
        }
        // On a live miss, compare the resolved predictions before retiring
        // the current view. A rejected update expiring can change diagnostics
        // alone, while a real prediction or closure change must rebuild.
        if source_key.is_none() {
            self.retire_timetable();
            self.timetable_preparations += 1;
        }
        if allow
            && instances.is_none()
            && snapshot.is_none()
            && let Ok(mut timetable) = self.prepared_timetable(
                &services,
                key.clone(),
                buffer as u32 * 60,
                complete_service_coverage,
            )
        {
            self.opening_source.take();
            timetable.coverage_end = coverage_end;
            timetable.reuse_fingerprint = reuse_fingerprint;
            self.timetable = Some(timetable);
            self.install_query_workspace();
            return Ok(());
        }
        let linked_services = active_calendars(&services, instances.as_deref());
        let calendar_ms = started.elapsed().as_secs_f64() * 1000.;
        let source_started = std::time::Instant::now();
        // Construct the shared transfer inputs while the first service read is
        // still in flight. A schedule with extra stops builds its own inputs.
        if self.transfer_inputs.get().is_none()
            && self
                .opening_source
                .as_ref()
                .is_some_and(|job| !job.is_finished())
        {
            let ids: Vec<_> = self.stops.iter().map(|stop| stop.id.clone()).collect();
            self.transfers_for(&ids);
        }
        let mut source_reused = false;
        let source_read_ms;
        let mut realtime_overlay_ms = 0.;
        let mut realtime_alerts_ms = 0.;
        let mut realtime_trips: Arc<[u32]> = Arc::new([]);
        let mut alerts = None;
        let mut predictions = None;
        let mut pending_transfers = None;
        let mut pending_dates = None;
        let mut pending_links = None;
        let (mut source, mut names, realtime) = if let Some(source_key) = source_key {
            let base = match self.timetable_cache.source(&source_key) {
                Some(base) => {
                    source_reused = true;
                    base
                }
                None => {
                    let slot =
                        (scopes.is_none() && self.timetable.is_none() && self.live_cache.is_some())
                            .then(|| Slot::schedule(&source_key));
                    let source =
                        self.read_schedule(services, instances, coverage_end, source_key, slot)?;
                    let base = Arc::new(source);
                    if self.timetable_cache.insert_source(base.clone())
                        && let Some(pool) = &mut self.timetable_blocks
                    {
                        pool.prune();
                    }
                    base
                }
            };
            source_read_ms = source_started.elapsed().as_secs_f64() * 1000.;
            let overlay_started = std::time::Instant::now();
            let stations = self.transfers_for(&base.names.stop_ids);
            // Predictions usually preserve the scheduled stop set. Overlap walking
            // preparation with the first overlay and check the exact final inputs below.
            if self.transfer_index.is_none()
                && self.timetable.is_none()
                && base.arrays.stop_count >= 1000
                && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
            {
                pending_links = self.linked_candidates.prepare_first(
                    &self.routing_db,
                    &linked_services,
                    self.live_cache.clone(),
                );
                if live_bounds.is_some() {
                    let schedule = base.clone();
                    pending_dates = std::thread::Builder::new()
                        .name("vigo-live-dates".into())
                        .spawn(move || {
                            super::linked_trips::DatedTrips::new(&schedule.arrays, &schedule.names)
                        })
                        .ok();
                }
                let base = base.clone();
                let inputs = stations.clone();
                let speed = self.speed;
                pending_transfers = std::thread::Builder::new()
                    .name("vigo-live-transfers".into())
                    .spawn(move || {
                        let retained = inputs.retained(&base.arrays);
                        SharedTransferIndex::build(inputs, speed, retained).ok()
                    })
                    .ok();
            }
            let input = realtime::Input {
                snapshot: snapshot.ok_or("Realtime view requires a snapshot")?,
                start_date: start_date.as_deref(),
                stations: &stations.parents,
                routes: &[],
            };
            let clock = realtime_clock(input.snapshot, request, &self.metadata, self.zones.name())?;
            let mut hash = Sha256::new();
            hash.update(serde_json::to_vec(&(
                "realtime",
                live_bounds,
                &base.key,
                &start_date,
                allow,
                clock.zone.map(|zone| zone.name()),
                (
                    input.snapshot.get("alerts").is_some(),
                    &input.snapshot["alerts"],
                ),
                realtime::alert_validity(input.snapshot, now),
            ))?);
            let context: [u8; 32] = hash.clone().finalize().into();
            let publication_key = publication.map(|l| l.cache_key);
            if let Some((delta, reading)) = correction
                && let (Some(active), Some(pool)) =
                    (&mut self.timetable, &mut self.timetable_blocks)
                && let Some(n) = active.with_predictions(|previous, view| {
                    let n = previous.correct(
                        context,
                        (delta, &input, clock),
                        &base.schedule(),
                        view,
                        pool,
                    )?;
                    previous.publication = publication_key;
                    Some(n)
                })
            {
                if active.kernel.source_block_references() > 0 {
                    pool.prune();
                }
                active.key = key;
                active.realtime_validity = Some(RealtimeValidity {
                    observed_at: now,
                    ..reading
                });
                active.realtime["observedAt"] = json!(now.floor() as i64);
                let live = publication.unwrap();
                active.realtime["snapshot"] = json!({"source":"server","id":live.id,"generation":live.generation,"feeds":input.snapshot["feeds"]});
                active.heap.take();
                self.timetable_preparation_profile = json!({"incremental":true,"resolvedUpdates":delta.indices.len(),"retimedSegments":n,"sourceReused":source_reused,"realtimeOverlayMs":overlay_started.elapsed().as_secs_f64()*1000.});
                self.install_query_workspace();
                return Ok(());
            }
            let route_types = self.route_types()?;
            let routes: Vec<&str> = route_types.keys().map(String::as_str).collect();
            let input = realtime::Input {
                routes: &routes,
                ..input
            };
            let headways: Vec<String> = self
                .db
                .prepare("SELECT DISTINCT trip_id FROM frequencies WHERE exact_times=0")?
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            let mut changes =
                realtime::resolve_updates(&base.schedule(), &input, clock, now, &headways)?;
            // Compiled replacement trips are indexed in schedule order.
            changes.replacements.sort_unstable_by_key(|r| r.trip);
            let mut diagnostics =
                realtime::Counts::of(&changes.outcomes).diagnostics(input.snapshot);
            diagnostics["observedAt"] = json!(now.floor() as i64);
            if let Some(live) = live.filter(|_| request.get("realtimeSnapshot").is_none()) {
                diagnostics["snapshot"] = json!({"source":"server","id":live.id,"generation":live.generation,
                    "feeds":input.snapshot["feeds"]});
            }
            changes.fingerprint(&mut hash);
            let fingerprint = hash.finalize().into();
            reuse_fingerprint = Some(fingerprint);
            let eligible = input
                .snapshot
                .get("alerts")
                .is_none_or(|a| a.as_array().is_some_and(Vec::is_empty));
            let reused = self.equivalent_timetable(fingerprint).is_some();
            let mut patched = None;
            if !reused
                && eligible
                && let (Some(active), Some(pool)) =
                    (&mut self.timetable, &mut self.timetable_blocks)
            {
                patched = active.with_predictions(|previous, view| {
                    previous.patch(context, &changes, &base.schedule(), view, pool)
                });
                if patched.is_some() && active.kernel.source_block_references() > 0 {
                    pool.prune();
                }
            }
            if reused || patched.is_some() {
                let resident = self.timetable.as_mut().unwrap();
                if let Some(alerts) = resident.realtime.get("alerts") {
                    diagnostics["alerts"] = alerts.clone();
                }
                resident.key = key;
                resident.reuse_fingerprint = Some(fingerprint);
                resident.realtime = diagnostics;
                resident.realtime_validity = validity.map(|digest| RealtimeValidity {
                    digest,
                    observed_at: now,
                    next_change: snapshot.and_then(|s| realtime::next_validity_change(s, now)),
                });
                resident.heap.take();
                resident.predictions = if eligible {
                    Predictions::retain(context, fingerprint, changes, publication_key)
                } else {
                    None
                };
                if let Some(n) = patched {
                    self.timetable_preparation_profile = json!({"incremental":true,"retimedSegments":n,"sourceReused":source_reused,"realtimeOverlayMs":overlay_started.elapsed().as_secs_f64()*1000.});
                }
                self.install_query_workspace();
                return Ok(());
            }
            let mut compiled = match base.retimed(&changes) {
                Some(view) => view,
                None => changes.compile(&base.schedule())?,
            };
            let names = changes.names(&base.names);
            if eligible {
                predictions = Predictions::retain(context, fingerprint, changes, publication_key);
            }
            realtime_overlay_ms = overlay_started.elapsed().as_secs_f64() * 1000.;
            // A replacement may introduce calls absent from the scheduled trip.
            // Reapply the prepared accessibility profile to those new calls.
            if self.metadata["accessibility"]["profile"] == "wheelchair-strict-v1" {
                let mut statement = self
                    .db
                    .prepare("SELECT stop_id FROM wheelchair_stops WHERE boarding=1")?;
                let accessible: HashSet<String> = statement
                    .query_map([], |r| r.get(0))?
                    .collect::<std::result::Result<_, _>>()?;
                for i in 0..compiled.from_stop.len() {
                    if !accessible.contains(&base.names.stop_ids[compiled.from_stop[i] as usize]) {
                        compiled.can_board[i] = 0;
                    }
                    if !accessible.contains(&base.names.stop_ids[compiled.to_stop[i] as usize]) {
                        compiled.can_alight[i] = 0;
                    }
                }
            }

            let alerts_started = std::time::Instant::now();
            if input.snapshot.get("alerts").is_some() {
                alerts = realtime::apply_alerts(
                    &mut compiled,
                    &names,
                    input.snapshot,
                    clock,
                    now,
                    &stations.parents,
                    Arc::clone(&route_types),
                    &mut diagnostics,
                )?
                .map(Arc::new);
            }
            realtime_alerts_ms = alerts_started.elapsed().as_secs_f64() * 1000.;
            realtime_trips = compiled.realtime_trip_indices.to_vec().into();
            let arrays = realtime_arrays(compiled, base.arrays.stop_count);
            (arrays, names, diagnostics)
        } else {
            // A scoped query or an unbounded read cannot use a prefix.
            let prefix =
                (self.opening_source.is_some() && scopes.is_none() && coverage_end.is_some())
                    .then(|| OpeningSchedule::key(date, coverage_end, instances.as_deref()));
            let slot = prefix.as_deref().map(Slot::prefix);
            let ScheduleSource { arrays, names, .. } = self.read_schedule(
                services,
                instances,
                coverage_end,
                prefix.unwrap_or_default(),
                slot,
            )?;
            source_read_ms = source_started.elapsed().as_secs_f64() * 1000.;
            if self.timetable.is_none() && arrays.stop_count >= 1000 {
                pending_links = self.linked_candidates.prepare_first(
                    &self.routing_db,
                    &linked_services,
                    self.live_cache.clone(),
                );
                self.transfers_for(&names.stop_ids);
            }
            (arrays, names, Value::Null)
        };
        let linked_started = std::time::Instant::now();
        if let Some(links) = pending_links.and_then(|worker| worker.join().ok().flatten()) {
            self.linked_candidates = links;
        }
        let (candidates, linked_candidates_reused) = self.linked_candidates.candidates(
            &self.db,
            &str_path(&self.routing_db)?,
            &linked_services,
        )?;
        if !linked_candidates_reused && let Some(cache) = &self.live_cache {
            self.linked_candidates.save_background(cache);
        }
        let linked_candidates_ms = linked_started.elapsed().as_secs_f64() * 1000.;
        // Retained transfer stops must come from the complete service. Every
        // physical trip appears in at least one run before window filtering.
        let transfers = self.transfers_for(&names.stop_ids);
        let retained = transfers.retained(&source);
        if pending_transfers.is_none()
            && self.transfer_index.is_none()
            && source.stop_count >= 1000
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            // The scheduled service is already final. Resolve its footpaths
            // while compiling through trips, before assembling the scan.
            let inputs = transfers.clone();
            let stops = retained.clone();
            let speed = self.speed;
            pending_transfers = std::thread::Builder::new()
                .name("vigo-scheduled-transfers".into())
                .spawn(move || SharedTransferIndex::build(inputs, speed, stops).ok())
                .ok();
        }
        let selected =
            live_bounds.map(|span| super::live_window::selected(&source, &realtime_trips, span));
        let links = super::linked_trips::compile_with_previous(
            &candidates,
            &mut source,
            &mut names,
            self.timetable.as_ref(),
            predictions.is_some(),
            selected.as_deref(),
            pending_dates.and_then(|job| job.join().ok()),
        )?;
        if snapshot.is_some() {
            self.retire_timetable();
            self.timetable_preparations += 1;
        }
        let linked_ms = linked_started.elapsed().as_secs_f64() * 1000.;
        let source_ms = source_started.elapsed().as_secs_f64() * 1000.;
        let index_started = std::time::Instant::now();
        let n = source.stop_count as usize;
        if let Some(task) = pending_transfers {
            self.transfer_index = task.join().ok().flatten();
        }
        let speed = self.speed.to_bits();
        let walking = match &self.transfer_index {
            Some(shared)
                if Arc::ptr_eq(&shared.inputs, &transfers)
                    && shared.retained == retained
                    && shared.speed == speed =>
            {
                shared.index.clone()
            }
            _ => {
                let shared = SharedTransferIndex::build(transfers.clone(), self.speed, retained)?;
                self.transfer_index.insert(shared).index.clone()
            }
        };
        let mut p = (*walking).clone();
        if !allow {
            let group = |id: &String| {
                let mut id = id.clone();
                let mut seen = HashSet::new();
                while seen.insert(id.clone()) {
                    let parent = self.stop(&id).map(|s| s.parent.clone()).unwrap_or_default();
                    if parent.is_empty() {
                        break;
                    }
                    id = parent;
                }
                id
            };
            let groups: Vec<String> = names.stop_ids.iter().map(group).collect();
            let mut offsets = vec![0];
            let mut to = vec![];
            let mut duration = vec![];
            for a in 0..n {
                for e in p.transfer_offset[a]..p.transfer_offset[a + 1] {
                    let e = e as usize;
                    if groups[a] == groups[p.transfer_to[e] as usize] {
                        to.push(p.transfer_to[e]);
                        duration.push(p.transfer_duration[e]);
                    }
                }
                offsets.push(to.len() as u32);
            }
            p.transfer_offset = offsets.into();
            p.transfer_to = to.into();
            p.transfer_duration = duration.into();
        }
        let index_ms = index_started.elapsed().as_secs_f64() * 1000.;
        let kernel_started = std::time::Instant::now();
        // The retired timetable's workspace serves this one.
        let kernel = TimetableKernel::from_unindexed_departures_on(
            TimetableKernelInput {
                stop_count: source.stop_count,
                run_count: source.run_count,
                departure_seconds: source.departure_seconds,
                arrival_seconds: source.arrival_seconds,
                from_stop: source.from_stop,
                to_stop: source.to_stop,
                sequence: source.sequence,
                segment_trip: source.segment_trip,
                segment_run: source.segment_run,
                continuity_break: source.continuity_break,
                can_board: source.can_board,
                can_alight: source.can_alight,
                trip_start: source.trip_start,
                departure_offset: Vec::new().into(),
                departure_order: Vec::new().into(),
                transfer_offset: p.transfer_offset,
                transfer_to: p.transfer_to,
                transfer_duration: p.transfer_duration,
                forbidden_same_stop: transfers.forbidden_same_stop.clone().into(),
                same_stop_transfer_minimum: Some(
                    transfers.same_stop_transfer_minimum.clone().into(),
                ),
                minimum_transfer_buffer_seconds: Some(buffer as u32 * 60),
            },
            self.query_workspace.take(),
            TimetableExecutor,
        )?;
        self.timetable_preparation_profile = json!({"setupMs":calendar_ms,"sourceAndRealtimeMs":source_ms,"sourceReused":source_reused,
            "sourceReadMs":source_read_ms,"realtimeOverlayMs":realtime_overlay_ms,"realtimeAlertsMs":realtime_alerts_ms,
            "linkedCandidatesReused":linked_candidates_reused,"linkedCandidatesMs":linked_candidates_ms,"linkedTripsMs":linked_ms,
            "indexMs":index_ms,"kernelMs":kernel_started.elapsed().as_secs_f64()*1000.});
        self.timetable = Some(Timetable {
            predictions,
            heap: Default::default(),
            kernel,
            links,
            stop_ids: names.stop_ids,
            index: transfers.index.clone(),
            trip_ids: names.trip_ids,
            route_ids: names.route_ids,
            trip_service_dates: names.trip_service_dates,
            key,
            realtime,
            reuse_fingerprint,
            preparation: "source",
            complete_service_coverage,
            coverage_end,
            realtime_trips,
            alerts,
            realtime_validity: validity.map(|digest| RealtimeValidity {
                digest,
                observed_at: now,
                next_change: snapshot.and_then(|s| realtime::next_validity_change(s, now)),
            }),
        });
        self.install_query_workspace();
        Ok(())
    }
    /// A realtime view kept within its grace reports how far its freshness
    /// reading lags the query's clock.
    fn report_lag(&mut self, validity: Option<[u8; 32]>, now: f64) {
        if let (Some(t), Some(digest)) = (&self.timetable, validity)
            && let Some(saved) = t.realtime_validity
            && saved.digest != digest
        {
            let mut report = t.realtime.clone();
            report["validityLagSeconds"] = json!((now - saved.observed_at).max(0.).round());
            report["refreshPending"] = json!(true);
            self.realtime_report = Some(report);
        }
    }
    /// The realtime diagnostics a query reports for its view.
    pub(crate) fn realtime_diagnostics(&self) -> Value {
        self.realtime_report.clone().unwrap_or_else(|| {
            self.timetable
                .as_ref()
                .map_or(Value::Null, |t| t.realtime.clone())
        })
    }
    /// The snapshot of the last realtime view: the installed live one, or
    /// the inline one retained after its query answered.
    fn target_snapshot(&self) -> Option<&Value> {
        let target = self.realtime_target.as_ref()?;
        match &target.live {
            Some(id) => self
                .live
                .as_deref()
                .filter(|l| &l.id == id)
                .map(|l| &l.snapshot),
            None => target.snapshot.as_ref(),
        }
    }
    /// Keeps the inline snapshot of the query that just answered when it is
    /// the last realtime view's, so the stream can derive that view again.
    pub(crate) fn retain_realtime_snapshot(&mut self, request: &mut Value) {
        if let Some(target) = &mut self.realtime_target
            && target.live.is_none()
            && target.snapshot.is_none()
            && request.get("realtimeSnapshot").is_some()
        {
            target.snapshot = Some(request["realtimeSnapshot"].take());
        }
    }
    /// Seconds until the last realtime view's freshness reading changes, or
    /// 0 when it already has; None while there is nothing to derive.
    pub(crate) fn realtime_refresh_in(&self) -> Option<f64> {
        let target = self.realtime_target.as_ref()?;
        let snapshot = self.target_snapshot()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        let retry = target.retry_at.map_or(0., |at| (at - now).max(0.));
        let Some(key) = &target.key else {
            // A requested warm-up of a newly installed snapshot.
            return Some(retry);
        };
        let view = self
            .timetable
            .iter()
            .chain(self.timetable_cache.entries())
            .find(|t| &t.key == key)?;
        let saved = view.realtime_validity?;
        // Refreshes are spaced a third of the grace apart, at most 10 s, so
        // records that turn stale one after another cost one rebuild, not one
        // each.
        let spaced = (saved.observed_at + (realtime_grace_seconds() / 3.).min(10.) - now).max(0.);
        if saved.covers(now) {
            return saved.next_change.map(|at| (at - now).max(spaced));
        }
        let digest: [u8; 32] = Sha256::digest(realtime::validity(snapshot, now)).into();
        if digest != saved.digest {
            return Some(retry.max(spaced));
        }
        realtime::next_validity_change(snapshot, now).map(|at| (at - now).max(spaced))
    }
    /// Derives the last realtime view again at the current clock. Best
    /// effort: a failure reappears on the next query.
    pub(crate) fn refresh_realtime(&mut self) {
        let Some(target) = self.realtime_target.as_mut() else {
            return;
        };
        let mut request = target.request.clone();
        let start_date = target.start_date.clone();
        let live = target.live.is_some();
        if !live {
            match target.snapshot.take() {
                Some(snapshot) => request["realtimeSnapshot"] = snapshot,
                None => return,
            }
        }
        self.query_live = if live { self.live.clone() } else { None };
        self.query_start_date = start_date;
        self.realtime_exact = true;
        let _ = self.activate(&request);
        self.realtime_exact = false;
        self.query_live = None;
        self.query_start_date = None;
        self.realtime_report = None;
        // A warm-up that activated nothing is left to the next query.
        if self
            .realtime_target
            .as_ref()
            .is_some_and(|t| t.key.is_none())
        {
            self.realtime_target = None;
            return;
        }
        if !live && let Some(target) = self.realtime_target.as_mut() {
            target.snapshot = Some(request["realtimeSnapshot"].take());
        }
        // A view that is still not current waits before the next attempt.
        if self.realtime_refresh_in() == Some(0.)
            && let Some(target) = self.realtime_target.as_mut()
        {
            target.retry_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|now| now.as_secs_f64() + 5.);
        }
    }
    fn transfers_for(&self, stop_ids: &[String]) -> Arc<TransferInputs> {
        if stop_ids.len() == self.stops.len() {
            self.transfer_inputs
                .get_or_init(|| {
                    let inputs = self.transfer_inputs_for(stop_ids);
                    let inputs = Arc::new(inputs);
                    if let Some(cache) = &self.live_cache {
                        cache.save_background(Slot::Transfers, inputs.clone());
                    }
                    inputs
                })
                .clone()
        } else {
            Arc::new(self.transfer_inputs_for(stop_ids))
        }
    }
    fn route_types(&self) -> Result<Arc<HashMap<String, i64>>> {
        if let Some(types) = self.route_types.get() {
            return Ok(types.clone());
        }
        let mut types = HashMap::new();
        let mut statement = self.db.prepare("SELECT route_id,route_type FROM routes")?;
        for row in statement.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })? {
            if let (id, Some(kind)) = row? {
                types.insert(id, kind);
            }
        }
        Ok(self.route_types.get_or_init(|| Arc::new(types)).clone())
    }
    fn equivalent_timetable(&mut self, fingerprint: [u8; 32]) -> Option<&mut Timetable> {
        if !self
            .timetable
            .as_ref()
            .is_some_and(|t| t.reuse_fingerprint == Some(fingerprint))
        {
            let index = self.timetable_cache.find_fingerprint(fingerprint)?;
            self.restore_timetable(index);
        }
        self.timetable.as_mut()
    }
    pub(super) fn restore_timetable(&mut self, index: usize) {
        let view = self.timetable_cache.take(index);
        self.retire_timetable();
        self.timetable = Some(view);
    }
    pub(super) fn retire_timetable(&mut self) {
        if let Some(mut timetable) = self.timetable.take() {
            // Only an installed base can receive another indexed correction.
            if timetable.predictions.as_ref().is_some_and(|p| {
                p.publication.is_none() || p.publication != self.live.as_ref().map(|l| l.cache_key)
            }) {
                timetable.predictions = None;
                timetable.heap.take();
            }
            let workspace = timetable.kernel.take_query_workspace();
            if self.query_workspace.is_none() {
                self.query_workspace = Some(workspace);
            }
            if self.timetable_cache.budget > 0
                && timetable.coverage_end.is_some()
                && let Some(pool) = &mut self.timetable_blocks
            {
                timetable.kernel.share_source_columns(pool);
            }
            let released = self.timetable_cache.insert(timetable);
            if released && let Some(pool) = &mut self.timetable_blocks {
                pool.prune();
            }
        }
    }
    pub(super) fn install_query_workspace(&mut self) {
        if let Some(pool) = &mut self.timetable_blocks {
            // Keep the first-date hot path contiguous. Sharing starts only
            // when another date is retained and may reuse these columns.
            if self.timetable_cache.entries().next().is_some()
                && let Some(timetable) = &mut self.timetable
                && timetable.kernel.share_source_columns(pool)
            {
                pool.prune();
            }
        }
        if let (Some(timetable), Some(query)) = (&mut self.timetable, self.query_workspace.take()) {
            timetable.kernel.install_query_workspace(query);
        }
    }
    pub(crate) fn take_query_workspace(
        &mut self,
    ) -> Option<crate::timetable::TimetableQueryWorkspace> {
        self.query_workspace.take().or_else(|| {
            self.timetable
                .as_mut()
                .map(|t| t.kernel.take_query_workspace())
        })
    }
    fn bike_source(&self) -> Result<String> {
        Ok(self
            .street_directory
            .join("street-index.sqlite")
            .to_str()
            .ok_or("City path must be UTF-8")?
            .to_owned())
    }
    pub(crate) fn load_bike(&mut self) -> Result<()> {
        if self.bike.is_some() {
            return Ok(());
        }
        // A background preparation that opened the network hands it over; one
        // that failed leaves the error to this open, as without preparation.
        if let Some(Ok(Some(bike))) = self.bike_opening.take().map(|opening| opening.recv()) {
            self.bike = Some(bike);
            return Ok(());
        }
        self.bike = Some(Arc::new(crate::bike::BikeKernel::open(
            &self.bike_source()?,
        )?));
        Ok(())
    }
    /// Takes over a bicycle network the background preparation has opened,
    /// so the memory ledger counts it from the first request after it is
    /// ready. A failed preparation leaves the next bicycle query to open it.
    /// Takes over whatever background preparation has finished.
    pub(crate) fn adopt_prepared(&mut self) {
        self.adopt_prepared_bike();
        if let Some(opening) = &self.drive_opening {
            match opening.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Ok(drive) => {
                    if self.drive.is_none() {
                        self.drive = drive;
                    }
                    self.drive_opening = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.drive_opening = None,
            }
        }
    }
    pub(crate) fn adopt_prepared_bike(&mut self) {
        let Some(opening) = &self.bike_opening else {
            return;
        };
        match opening.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Ok(bike) => {
                self.bike = bike;
                self.bike_opening = None;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.bike_opening = None,
        }
    }
    /// Opens the bicycle network and prepares its default hierarchy on a
    /// background thread, so the first bicycle request finds it ready or
    /// waits only for what remains. Results are those of an on-demand open.
    pub(crate) fn prepare_bike_in_background(&mut self) -> Result<()> {
        // A built City declares its modes. A Studio project's derived manifest
        // never lists bicycles, so its street index decides.
        let without_bike = self.manifest["kind"] != "studio-project"
            && self.manifest["modes"]
                .as_array()
                .is_some_and(|modes| !modes.iter().any(|mode| mode == "bike"));
        if without_bike || self.bike.is_some() || self.bike_opening.is_some() {
            return Ok(());
        }
        let source = self.bike_source()?;
        let (opened, opening) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("vigo-bike-prepare".into())
            .spawn(move || {
                let Ok(bike) = crate::bike::BikeKernel::open(&source).map(Arc::new) else {
                    let _ = opened.send(None);
                    return;
                };
                let _ = opened.send(Some(bike.clone()));
                // Best effort: a failure here reappears on the bicycle query.
                let _ = bike.prepare_cch(crate::bike::BikeOptions::default());
                crate::bike::prefetch_graph(&source);
                bike.warm_up();
            })?;
        self.bike_opening = Some(opening);
        Ok(())
    }
    pub(crate) fn load_drive(&mut self) -> Result<()> {
        if self.manifest["modes"]
            .as_array()
            .is_some_and(|m| !m.iter().any(|v| v == "drive"))
            && !(self.manifest["flexVehicleEstimates"] == true
                && self.metadata["accessibility"]["profile"] == "wheelchair-strict-v1")
        {
            return fail(
                "Driving is not prepared in this City; rebuild with street-modes walk,drive",
            );
        }
        if self.drive.is_some() {
            return Ok(());
        }
        // A background preparation that opened the network hands it over; one
        // that failed leaves the error to this open, as without preparation.
        if let Some(Ok(Some(drive))) = self.drive_opening.take().map(|opening| opening.recv()) {
            self.drive = Some(drive);
            return Ok(());
        }
        self.drive = Some(open_drive(&self.path)?);
        Ok(())
    }
    /// Takes over a prepared timetable: a request for its date waits for what
    /// remains of the preparation. A worker asked for another date has no use
    /// for it, so a finished one is released without touching the cache.
    fn adopt_prepared_timetable(&mut self, date: Option<&str>) {
        let Some((prepared_date, opening)) = &self.timetable_opening else {
            return;
        };
        if date != Some(prepared_date.as_str()) {
            if !matches!(
                opening.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ) {
                self.timetable_opening = None;
            }
            return;
        }
        let timetable = opening.recv().ok().flatten();
        self.timetable_opening = None;
        let Some(timetable) = timetable else {
            return;
        };
        self.retire_timetable();
        self.timetable = Some(timetable);
        self.install_query_workspace();
    }
    /// Opens the driving network on a background thread; the first driving
    /// request takes it over or waits only for what remains.
    pub(crate) fn prepare_drive_in_background(&mut self) -> Result<()> {
        let without_drive = self.manifest["modes"]
            .as_array()
            .is_some_and(|modes| !modes.iter().any(|mode| mode == "drive"));
        if without_drive || self.drive.is_some() || self.drive_opening.is_some() {
            return Ok(());
        }
        let path = self.path.clone();
        let (opened, opening) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("vigo-drive-prepare".into())
            .spawn(move || {
                let drive = open_drive(&path).ok().map(|mut drive| {
                    drive.kernel.prepare_road_index();
                    drive.kernel.prepare_path_query();
                    let snapshot = path.join("osm/street-index.sqlite.drive-accelerator-v2.bin");
                    if let Ok((structure, time, distance)) = cch_files(&snapshot, "drive") {
                        prefetch(
                            [Some(structure), Some(time), distance]
                                .into_iter()
                                .flatten(),
                        );
                    }
                    drive
                });
                let _ = opened.send(drive);
            })?;
        self.drive_opening = Some(opening);
        Ok(())
    }
    /// Takes over a timetable a background preparation activated.
    pub(crate) fn set_timetable_opening(
        &mut self,
        date: String,
        opening: std::sync::mpsc::Receiver<Option<Timetable>>,
    ) {
        self.timetable_opening = Some((date, opening));
    }
    pub(crate) fn take_timetable(&mut self) -> Option<Timetable> {
        self.timetable.take()
    }
    /// Today's service date and minute in the agency's timezone, for which a
    /// worker prepares the timetable when it opens; none without stops.
    pub(crate) fn preparation_request(&self) -> Option<Value> {
        use chrono::Timelike;
        if self.stops.is_empty() || self.timetable.is_some() || self.timetable_opening.is_some() {
            return None;
        }
        let zone = self.zones.clock().unwrap_or(chrono_tz::UTC);
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let now =
            chrono::DateTime::from_timestamp(i64::try_from(seconds).ok()?, 0)?.with_timezone(&zone);
        Some(json!({"serviceDate": now.format("%Y-%m-%d").to_string(),
            "timeMinutes": now.hour() * 60 + now.minute()}))
    }
    /// Loads the pedestrian hierarchy and its path query before a request.
    pub(crate) fn prepare_streets(&mut self) -> Result<()> {
        self.ensure_pedestrian_hierarchy()?;
        self.street.prepare_street_path_query();
        Ok(())
    }
}

fn open_drive(city: &Path) -> Result<Drive> {
    let path = city.join("osm/street-index.sqlite.drive-accelerator-v2.bin");
    let image = Arc::new(Image::open(&path, false)?);
    if image.header["magic"] != "vigo.drive.accelerator" || image.header["version"] != 2 {
        return fail("Unsupported drive snapshot");
    }
    let (structure, time, distance) = cch_files(&path, "drive")?;
    // The kernel reads the graph in place from the immutable accelerator
    // and owns its coordinates for attaching free points to roads.
    use crate::exact_routing::{F64Column, U32Column};
    let lons = F64Column::mapped(&image, "nodeLons")?;
    let kernel = DriveKernel::new(DriveKernelInput {
        node_count: lons.len() as u32,
        node_lons: lons,
        node_lats: F64Column::mapped(&image, "nodeLats")?,
        edge_offsets: U32Column::mapped(&image, "edgeOffsets")?,
        edge_targets: U32Column::mapped(&image, "edgeTargets")?,
        edge_distances: None,
        edge_travel_times: None,
        edge_distance_units: Some(U32Column::mapped(&image, "edgeDistanceUnits")?),
        edge_time_units: Some(U32Column::mapped(&image, "edgeTimeUnits")?),
        cch_structure_path: Some(structure),
        cch_time_metric_path: Some(time),
        cch_distance_metric_path: distance,
    })?;
    Ok(Drive {
        automatic_traffic: None,
        kernel,
        image,
    })
}

// Realtime views keep every original trip, so the source's tables still apply.
fn realtime_arrays(view: RealtimeTimetableResult, stop_count: u32) -> ServiceTimetableResult {
    ServiceTimetableResult {
        stop_ids: Vec::new(),
        departure_seconds: view.departure_seconds,
        arrival_seconds: view.arrival_seconds,
        from_stop: view.from_stop,
        to_stop: view.to_stop,
        sequence: view.sequence,
        segment_trip: view.segment_trip,
        segment_run: view.segment_run,
        continuity_break: view.continuity_break,
        can_board: view.can_board,
        can_alight: view.can_alight,
        trip_start: view.trip_start,
        trip_ids: Vec::new(),
        route_ids: Vec::new(),
        service_ids: Vec::new(),
        direction_ids: Vec::new(),
        trip_service_dates: Vec::new(),
        run_count: view.run_count,
        stop_count,
    }
}

fn percent_decode(value: &str) -> Result<String> {
    let mut output = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let pair = std::str::from_utf8(
                bytes
                    .get(i + 1..i + 3)
                    .ok_or("Invalid profile percent encoding")?,
            )?;
            output.push(u8::from_str_radix(pair, 16)?);
            i += 3;
        } else {
            output.push(bytes[i]);
            i += 1;
        }
    }
    Ok(String::from_utf8(output)?)
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn cached_reading_expires_at_clock_boundary_and_on_rollback() {
        let reading = RealtimeValidity {
            digest: [0; 32],
            observed_at: 100.,
            next_change: Some(120.),
        };
        assert!(!reading.covers(99.));
        assert!(reading.covers(100.));
        assert!(reading.covers(120_f64.next_down()));
        assert!(!reading.covers(120.));
        assert!(
            RealtimeValidity {
                next_change: None,
                ..reading
            }
            .covers(500.)
        );
    }

    #[test]
    fn older_city_optional_counts_match_compiler_identity() {
        let metadata = json!({"connectionCount": 10, "transferCount": 3, "stopCount": 4});
        let expected = routing_source_identity(&metadata);
        assert_eq!(expected["bridgedUntimedGapCount"], -1);
        let mut explicit_null = metadata.clone();
        explicit_null["bridgedUntimedGapCount"] = Value::Null;
        assert_eq!(routing_source_identity(&explicit_null), expected);
        let mut zero = metadata.clone();
        zero["bridgedUntimedGapCount"] = json!(0);
        assert_ne!(routing_source_identity(&zero), expected);
        let mut changed = metadata;
        changed["connectionCount"] = json!(11);
        assert_ne!(routing_source_identity(&changed), expected);
    }
}
