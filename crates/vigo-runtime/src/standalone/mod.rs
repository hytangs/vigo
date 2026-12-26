//! Standalone City runtime. No Node, JavaScript evaluator, or external service.
mod access;
mod access_columns;
mod accessibility;
mod alternatives;
mod analysis;
pub mod build;
mod calendar;
mod city;
mod clock;
mod collection;
mod corridor;
mod encoding;
mod fare_store;
mod flex;
mod flex_index;
mod flex_search;
mod flex_transfers;
mod health;
mod http;
mod linked_trips;
pub(crate) mod live_cache;
mod live_window;
mod materialize;
pub(crate) mod memory;
mod monte_carlo;
mod ordered;
mod planned_flex;
mod planner;
mod point;
mod predictions;
mod prepared;
mod project;
mod query;
mod queue;
mod reach;
mod realtime_poll;
mod scenario;
mod scenario_route;
mod shared_legs;
mod studio;
mod timetable_cache;
mod traffic;
mod traffic_poll;
mod transport;
mod walking;
mod window;
mod zones;
pub use city::City;
pub use transport::main;

use serde_json::{Value, json};
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) fn allocator_memory() -> Value {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        #[repr(C)]
        struct Mallinfo {
            arena: usize,
            ordblks: usize,
            smblks: usize,
            hblks: usize,
            hblkhd: usize,
            usmblks: usize,
            fsmblks: usize,
            uordblks: usize,
            fordblks: usize,
            keepcost: usize,
        }
        unsafe extern "C" {
            fn mallinfo2() -> Mallinfo;
        }
        // glibc reports allocator-owned blocks; mapped data files are excluded.
        let stats = unsafe { mallinfo2() };
        json!({"allocatedBytes":stats.uordblks + stats.hblkhd,
            "reusableArenaBytes":stats.fordblks,"scope":"native worker glibc allocations, excluding mapped data files"})
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    Value::Null
}

/// Let SQLite allocate from the engine's own allocator. The platform allocator
/// would keep what SQLite frees after preparing a service day, up to a third
/// of a worker's memory, out of reach of both. Call before the first use of
/// SQLite; its memory statistics, which no caller reads, would take a lock on
/// every allocation.
pub(crate) fn share_allocator_with_sqlite() {
    use rusqlite::ffi;
    use std::ffi::{c_int, c_void};
    unsafe extern "C" {
        fn mi_malloc(size: usize) -> *mut c_void;
        fn mi_realloc(block: *mut c_void, size: usize) -> *mut c_void;
        fn mi_free(block: *mut c_void);
        fn mi_usable_size(block: *const c_void) -> usize;
        fn mi_good_size(size: usize) -> usize;
    }
    // SQLite never passes a negative size, nor one above 2^31 - 1.
    unsafe extern "C" fn malloc(size: c_int) -> *mut c_void {
        unsafe { mi_malloc(size as usize) }
    }
    unsafe extern "C" fn realloc(block: *mut c_void, size: c_int) -> *mut c_void {
        unsafe { mi_realloc(block, size as usize) }
    }
    unsafe extern "C" fn free(block: *mut c_void) {
        unsafe { mi_free(block) }
    }
    unsafe extern "C" fn size(block: *mut c_void) -> c_int {
        unsafe { mi_usable_size(block) as c_int }
    }
    unsafe extern "C" fn roundup(size: c_int) -> c_int {
        c_int::try_from(unsafe { mi_good_size(size as usize) }).unwrap_or(size)
    }
    unsafe extern "C" fn init(_: *mut c_void) -> c_int {
        ffi::SQLITE_OK
    }
    unsafe extern "C" fn shutdown(_: *mut c_void) {}
    let methods = ffi::sqlite3_mem_methods {
        xMalloc: Some(malloc),
        xFree: Some(free),
        xRealloc: Some(realloc),
        xSize: Some(size),
        xRoundup: Some(roundup),
        xInit: Some(init),
        xShutdown: Some(shutdown),
        pAppData: std::ptr::null_mut(),
    };
    // SQLite copies the table. It refuses both calls once it is in use, and
    // then keeps the platform allocator.
    unsafe {
        ffi::sqlite3_config(ffi::SQLITE_CONFIG_MALLOC, &raw const methods);
        ffi::sqlite3_config(ffi::SQLITE_CONFIG_MEMSTATUS, 0 as c_int);
    }
}

/// Fails once the request has passed its deadline.
pub(crate) fn within_deadline() -> Result<()> {
    if crate::deadline::expired() {
        return fail(crate::deadline::MESSAGE);
    }
    Ok(())
}
/// Whether earlier requests left memory behind that is worth returning.
static MEMORY_DUE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Return this request's memory once its answer is written and no other
/// request waits. Returning it takes milliseconds.
pub(crate) fn release_memory_later() {
    MEMORY_DUE.store(true, std::sync::atomic::Ordering::Relaxed);
}
pub(crate) fn memory_due() -> bool {
    MEMORY_DUE.load(std::sync::atomic::Ordering::Relaxed)
}
/// Return it now. False if there was none.
pub(crate) fn release_memory_due() -> bool {
    let due = MEMORY_DUE.swap(false, std::sync::atomic::Ordering::Relaxed);
    if due {
        release_preparation_memory();
    }
    due
}
// Timetable preparation, network opening and Reach or Matrix searches
// allocate large temporary arrays. Return their freed pages instead of
// leaving them charged to the worker. This never runs on a warm Route.
pub(crate) fn release_preparation_memory() {
    // The engine and SQLite allocate through mimalloc, which holds freed pages
    // for later use. The platform calls below reach what other libraries free.
    {
        use mimalloc as _;
        unsafe extern "C" {
            fn mi_collect(force: bool);
        }
        unsafe {
            mi_collect(true);
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // glibc's allocator owns these pages and performs its own locking.
        unsafe {
            malloc_trim(0);
        }
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // A null zone with no goal releases free pages from every zone;
        // libmalloc performs its own locking.
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
}
/// Writes `text` to standard output. Unlike `print!`, a reader that went away
/// is returned as a broken pipe instead of a panic, so the command can end
/// quietly.
pub(crate) fn print_out(text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}
pub(crate) fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into()).into())
}
pub(crate) fn number(v: &Value, key: &str, default: f64, min: f64, max: f64) -> Result<f64> {
    let n = match v.get(key) {
        None => default,
        Some(x) => x
            .as_f64()
            .ok_or_else(|| format!("{key} must be a number"))?,
    };
    if !n.is_finite() || n < min || n > max {
        return fail(format!("{key} must be between {min} and {max}"));
    }
    Ok(n)
}
pub(crate) fn flag(v: &Value, key: &str, default: bool) -> Result<bool> {
    v.get(key).map_or(Ok(default), |v| {
        v.as_bool()
            .ok_or_else(|| format!("{key} must be boolean").into())
    })
}
pub fn capabilities() -> Value {
    json!({"schemaVersion":"vigo.standalone.capabilities.v1", "version":env!("CARGO_PKG_VERSION"),
        "runtime":"rust", "standalone":true, "commands":["build","build-scenarios","traffic-import","info","route","matrix","reach","compare","native","stream","serve","health","capabilities"],
        "modes":["transit","walk","drive","bike"], "timePreferences":["depart_at","arrive_by"],
        "scenarioCollections":{"format":"vigo.scenarios.v1","selector":"scenarioId","sharedStreets":true,"boundedResidency":true},"wheelchair":{"supported":true,"requiresCityProfile":"wheelchair-strict-v1","unknownData":"exclude","modes":["transit","walk"],"dataMode":"scheduled"},"cityFormat":"vigo.city.v1","routingStoreFormat":"vigo.routing.store.v4", "requestSchema":"vigo.standalone.query.v1",
        "flex":{"commands":["route","matrix"],"optIn":true,"directOnly":false,"transitTransfers":true,"continuousStopping":true,"wheelchair":true,"conditionalBooking":true,"confirmsAvailability":false,"maximumMatrixCells":4096},
        "route":{"journeyPolicies":["alternatives-v1"],"realtime":true,"transferControls":true,"waypoints":true,"departureWindows":true,"arrivalWindows":true,"alternatives":{"coverage":"sampled","maximum":5},"requestedAlternatives":{"maximum":9,"rankings":["pareto","ranked"],"timePreferences":["depart_at"]},"transitShapes":true,"fareAnnotations":true},
        "matrix":{"journeys":true,"journeyGeometry":true,"journeyModes":["transit","walk"],"traffic":true,"realtimeTransit":true},
        "monteCarlo":{"commands":["route","matrix","reach"],"method":"frequency-phase-v1","scheduledOnly":true,"plannedServices":true,"phasing":true,"maximumDraws":10000,"maximumObservationBytes":67108864,"accessibility":true},
        "reach":{"modes":["transit","walk","drive","bike"],"timePreferences":["depart_at","arrive_by"],"raster":true,"geojson":true,"streets":true,"realtimeTransit":true,"scenarios":["frequency","explicit-scheduled-trips","compiled-overlay"]},
        "compare":{"kinds":["reach"]},
        "http":{"boundedConnections":true,"boundedQueue":true,"workerTerminationOnDeadline":true,"maxRequestBytes":8388608,"maxWorkerResponseBytes":67108864},
        "compatibility":{"studioResultEnvelope":false,"automaticEditorBranchRetiming":false},
        "nativeOperations":["places.describe","timetable.identifiers","timetable.prepare","timetable.route","timetable.arrive_by","timetable.matrix","timetable.many","timetable.arrive_by_many","timetable.pareto","timetable.overlay","access.endpoint","access.endpoints","street.prepare","bike.prepare","drive.prepare","street.path","street.matrix","street.surface","street.connectors","drive.route","drive.matrix","realtime.compile"],
        "output":{"streamFormats":["public","detailed","analysis"],"analysisSchema":"vigo.analysis.v1","analysisRealtime":["route","matrix","reach"],"requestServiceDate":true,"schemas":["vigo.route.v1","vigo.matrix.v1","vigo.reach.v1","vigo.distribution.v1"],"diagnostics":["none","summary","profile","trace"],"durationUnit":"seconds","clock":"service-day HH:MM:SS; hours can exceed 23","geometry":"opt-in includeGeometry","trace":"unstable internal ABI"},
        "dataPreparation":"Build a City from GTFS and OSM with vigo build, then load it.",
        "build":{"streetModes":["walk","walk,drive","walk,bike","walk,drive,bike"],"privateAccess":["public","endpoints"],"wheelchairStreets":["inferred","verified"],"multipleFeeds":true,"prepareDates":true,"sharedStreets":true}})
}
pub fn compare(before: &Value, after: &Value) -> Result<Value> {
    if before["cityRevision"].as_str().is_none_or(str::is_empty)
        || after["cityRevision"].as_str().is_none_or(str::is_empty)
    {
        return fail("Reach comparison requires a City revision on each result");
    }
    if before["cityRevision"] != after["cityRevision"] {
        return fail("Reach comparison requires the same City revision");
    }
    if before["assumptionsFingerprint"]
        .as_str()
        .is_none_or(str::is_empty)
        || before["assumptionsFingerprint"] != after["assumptionsFingerprint"]
    {
        return fail("Reach comparison requires matching routing assumptions");
    }
    let a = &before["surface"];
    let b = &after["surface"];
    for key in ["width", "height", "bounds"] {
        if a[key] != b[key] {
            return fail(format!("Incompatible Reach grid: {key}"));
        }
    }
    let av = a["values"]
        .as_array()
        .ok_or("Before result has no raster")?;
    let bv = b["values"].as_array().ok_or("After result has no raster")?;
    let width = a["width"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= 1024)
        .ok_or("Invalid raster width")?;
    let height = a["height"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= 1024)
        .ok_or("Invalid raster height")?;
    let bounds = a["bounds"]
        .as_array()
        .filter(|v| v.len() == 4 && v.iter().all(Value::is_number))
        .ok_or("Invalid raster bounds")?;
    if bounds[0].as_f64() >= bounds[2].as_f64()
        || bounds[1].as_f64() >= bounds[3].as_f64()
        || av.len() as u64 != width * height
    {
        return fail("Invalid raster dimensions or bounds");
    }
    if av
        .iter()
        .chain(bv)
        .any(|v| !v.is_null() && v.as_f64().is_none_or(|n| n < 0.))
    {
        return fail("Raster values must be nonnegative numbers or null");
    }
    if av.len() != bv.len() || av.is_empty() {
        return fail("Reach raster lengths differ or are empty");
    }
    let mut deltas = Vec::with_capacity(av.len());
    let mut common = 0;
    let mut newly = 0;
    let mut lost = 0;
    let mut sum = 0.;
    for (a, b) in av.iter().zip(bv) {
        match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => {
                common += 1;
                sum += b - a;
                deltas.push(json!(b - a));
            }
            (None, Some(_)) => {
                newly += 1;
                deltas.push(Value::Null);
            }
            (Some(_), None) => {
                lost += 1;
                deltas.push(Value::Null);
            }
            _ => deltas.push(Value::Null),
        }
    }
    Ok(
        json!({"schemaVersion":"vigo.standalone.comparison.v1","kind":"compare","commonCells":common,"newlyReachableCells":newly,"noLongerReachableCells":lost,"meanChangeMinutes":if common>0 {Some(sum/common as f64)}else{None},"deltaMinutes":deltas,"sign":"after-minus-before","bounds":a["bounds"],"width":a["width"],"height":a["height"]}),
    )
}

// Keep disposable cache writes off the interactive request's priority class.
#[cfg(target_os = "macos")]
#[repr(u32)]
enum ThreadClass {
    Interactive = 0x19,
    Utility = 0x11,
}

#[cfg(target_os = "macos")]
fn thread_qos(class: ThreadClass) {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
    }
    // SAFETY: pthread/qos.h accepts QOS_CLASS_USER_INITIATED and
    // QOS_CLASS_UTILITY with offset 0. A denied hint is nonfatal.
    unsafe {
        pthread_set_qos_class_self_np(class as u32, 0);
    }
}
