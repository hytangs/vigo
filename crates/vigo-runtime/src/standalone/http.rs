//! Bounded HTTP/1.1 transport. Timetable work runs in a supervised copy of the
//! same executable so deadlines can actually stop computation and reclaim it.
use super::{Result, capabilities, fail, transport::error as json_error};
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::{HashMap, VecDeque},
    env,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

// Bound retained wire data independently of connection and queue counts. A
// request lease covers upload, queuing and worker dispatch; response leases
// remain live until the socket writer finishes, including slow readers.
const REQUEST_BYTES: usize = 64 * 1024 * 1024;
const RESPONSE_BYTES: usize = 128 * 1024 * 1024;
const WORKER_LINE_BYTES: usize = 8 * 1024 * 1024;
// Live snapshots come from the server's own poller, never from a client body.
pub(crate) const WORKER_INSTALL_BYTES: usize = 64 * 1024 * 1024;
// Connections beyond --max-connections reserved for health, readiness,
// status and cancellation, so they answer while data requests saturate.
const CONTROL_CONNECTIONS: usize = 4;
// Allow a second for in-flight reuse beyond the four seconds advertised to clients.
const KEEP_ALIVE_HINT: Duration = Duration::from_secs(4);
const KEEP_ALIVE_GRACE: Duration = Duration::from_secs(1);
const KEEP_ALIVE_REQUESTS: usize = 100;
// How often a request waiting for its query checks that its client is still
// connected; a client that went away cancels its query.
const DISCONNECT_POLL: Duration = Duration::from_millis(25);
#[derive(Default)]
struct ByteBudget(AtomicUsize);
struct ByteLease {
    budget: Arc<ByteBudget>,
    bytes: usize,
}
impl ByteBudget {
    fn reserve(self: &Arc<Self>, bytes: usize, limit: usize) -> Option<ByteLease> {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&total| total <= limit)
            })
            .ok()?;
        Some(ByteLease {
            budget: self.clone(),
            bytes,
        })
    }
}
impl ByteLease {
    /// Extend this lease to cover `bytes` in total, within `limit`.
    fn cover(&mut self, bytes: usize, limit: usize) -> bool {
        let Some(extra) = bytes.checked_sub(self.bytes) else {
            return true;
        };
        if extra == 0 {
            return true;
        }
        let grown = self
            .budget
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(extra).filter(|&total| total <= limit)
            })
            .is_ok();
        if grown {
            self.bytes = bytes;
        }
        grown
    }
}
impl Drop for ByteLease {
    fn drop(&mut self) {
        self.budget.0.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

// Keep nested request fields encoded. Only the single worker expands a query
// into a Value tree; queued matrices and unknown nested fields cannot multiply
// their decoded heap cost across HTTP threads.
struct Request {
    bytes: Vec<u8>,
    id: Option<String>,
    short: bool,
}
fn array_len(raw: Option<&&RawValue>) -> Option<usize> {
    struct Count;
    impl<'de> serde::de::Visitor<'de> for Count {
        type Value = usize;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an array")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<usize, A::Error> {
            let mut n = 0usize;
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                n += 1;
            }
            Ok(n)
        }
    }
    let mut parser = serde_json::Deserializer::from_str(raw?.get());
    serde::de::Deserializer::deserialize_seq(&mut parser, Count).ok()
}
impl Request {
    fn read(body: &[u8], kind: &str, parameters: &str) -> std::result::Result<Self, String> {
        let mut fields: HashMap<String, &RawValue> =
            serde_json::from_slice(body).map_err(|_| "Request must be a valid JSON object")?;
        let mut flags = json!({});
        for key in [
            "diagnostics",
            "reachFormat",
            "includeStreetEdges",
            "includeNodes",
            "includeGeometry",
            "includeIntermediateStops",
            "includeLimitations",
        ] {
            if let Some(raw) = fields.get(key) {
                // These options are scalar and short. Do not decode arbitrarily
                // large objects supplied in their place.
                if raw.get().len() > 128 {
                    return Err(format!("Invalid {key}"));
                }
                flags[key] = serde_json::from_str(raw.get()).map_err(|e| e.to_string())?;
            }
        }
        for pair in parameters.split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let key = if key == "vigo_diagnostics" {
                "diagnostics"
            } else {
                key
            };
            let value = match key {
                "diagnostics" => json!(value),
                "includeGeometry" | "includeIntermediateStops" | "includeLimitations" => {
                    match value {
                        "true" => json!(true),
                        "false" => json!(false),
                        _ => return Err("Output query flags must be true or false".into()),
                    }
                }
                _ => return Err("Unknown URL query option".into()),
            };
            if flags.get(key).is_some_and(|old| old != &value) {
                return Err("Conflicting body and URL output options".into());
            }
            flags[key] = value;
        }
        crate::presentation::validate(&flags)?;
        let id = fields.get("id").map(|raw| {
            if raw.get().len() > 770 { return Err("Invalid request id".to_owned()); }
            let id: String = serde_json::from_str(raw.get()).map_err(|_| "Request id must be a string")?;
            if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
                return Err("Request id must contain 1 to 128 letters, digits, hyphens, underscores or periods".into());
            }
            Ok(id)
        }).transpose()?;
        let short = matches!(kind, "route" | "info")
            || kind == "matrix"
                && array_len(fields.get("origins"))
                    .zip(array_len(fields.get("destinations")))
                    .is_some_and(|(a, b)| a.saturating_mul(b) <= 1024);
        let kind = serde_json::value::to_raw_value(kind).map_err(|e| e.to_string())?;
        fields.insert("kind".into(), &kind);
        let options: Vec<_> = flags
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::value::to_raw_value(v).unwrap()))
            .collect();
        for (k, v) in &options {
            fields.insert(k.clone(), v);
        }
        // Match the ingress reservation instead of retaining Vec's geometric
        // growth slack in every queued request.
        let mut bytes = Vec::with_capacity(body.len() + 1024);
        serde_json::to_writer(&mut bytes, &fields).map_err(|e| e.to_string())?;
        // RawValue retains whitespace, including newlines. Compact only outside
        // strings so pretty JSON remains one worker-protocol line.
        let (mut quoted, mut escaped) = (false, false);
        bytes.retain(|&b| {
            if quoted {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    quoted = false;
                }
                true
            } else if b == b'"' {
                quoted = true;
                true
            } else {
                !b.is_ascii_whitespace()
            }
        });
        bytes.push(b'\n');
        if bytes.len() > WORKER_LINE_BYTES {
            return Err("Normalized request exceeds worker line limit".into());
        }
        Ok(Self { bytes, id, short })
    }
}

// The supervisor owns only the encoded response, never a second journey or
// raster object tree. Deserialization below validates/skips nested fields.
struct EncodedOutput {
    bytes: Vec<u8>,
    failed: bool,
    compute_us: Option<f64>,
    /// The retained-response lease that covered this line while it was read.
    lease: Option<ByteLease>,
    /// The line did not fit the retained-response budget and was discarded.
    over_budget: bool,
}
impl EncodedOutput {
    fn read(bytes: Vec<u8>) -> std::result::Result<Self, String> {
        #[derive(serde::Deserialize, Default)]
        #[serde(rename_all = "camelCase")]
        struct Meta {
            compute_us: Option<f64>,
        }
        fn present<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
            <serde::de::IgnoredAny as serde::Deserialize>::deserialize(d).map(|_| true)
        }
        #[derive(serde::Deserialize)]
        struct Envelope {
            #[serde(default, deserialize_with = "present")]
            error: bool,
            #[serde(default)]
            meta: Option<Meta>,
        }
        let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        Ok(Self {
            bytes,
            failed: envelope.error,
            compute_us: envelope.meta.and_then(|v| v.compute_us),
            lease: None,
            over_budget: false,
        })
    }
}

/// Every worker belongs to one kill-on-close Job Object that the server
/// creates and holds open for its whole life. When the server process ends,
/// however it ends, Windows closes the job and terminates its workers, which
/// releases the City files they map.
#[cfg(windows)]
mod server_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;

    type Handle = *mut c_void;
    // JOBOBJECT_BASIC_LIMIT_INFORMATION, IO_COUNTERS and
    // JOBOBJECT_EXTENDED_LIMIT_INFORMATION from winnt.h.
    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }
    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(std::mem::size_of::<BasicLimitInformation>() == 64);
        assert!(std::mem::size_of::<IoCounters>() == 48);
        assert!(std::mem::size_of::<ExtendedLimitInformation>() == 144);
    };
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            class: i32,
            info: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    struct Job(Handle);
    // SAFETY: a job handle can be used from any thread; it is never closed.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    fn job() -> std::io::Result<&'static Job> {
        static JOB: OnceLock<Option<Job>> = OnceLock::new();
        JOB.get_or_init(|| {
            // SAFETY: plain Win32 calls; the information block outlives the call.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let mut information = ExtendedLimitInformation::default();
                information.basic_limit_information.limit_flags =
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&raw const information).cast(),
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                ) == 0
                {
                    CloseHandle(handle);
                    return None;
                }
                Some(Job(handle))
            }
        })
        .as_ref()
        .ok_or_else(std::io::Error::last_os_error)
    }

    /// Put a just-started worker in the server's job. A failure is logged
    /// once; the worker still ends when its input closes.
    pub(super) fn bind(child: &std::process::Child) {
        static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let result = job().and_then(|job| {
            // SAFETY: both handles are valid for the duration of the call.
            if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
        if let Err(error) = result
            && !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            eprintln!("VIGO could not bind City workers to the server's lifetime: {error}");
        }
    }
}

/// The retained-response budget a worker's output lines are read against.
#[derive(Clone)]
struct ResponseBudget {
    budget: Arc<ByteBudget>,
    limit: usize,
}

/// Read one worker output line. With a budget, every allocation the line
/// grows into is leased first, so a large response can never be held beyond
/// the budget even transiently; a line that does not fit is drained and
/// reported as over budget, keeping the stream aligned.
fn read_worker_line(
    reader: &mut impl BufRead,
    budget: Option<&ResponseBudget>,
) -> std::io::Result<Option<std::result::Result<EncodedOutput, String>>> {
    const MAXIMUM: usize = 64 * 1024 * 1024;
    let mut line = Vec::new();
    let mut lease: Option<ByteLease> = None;
    let mut total = 0usize;
    let (mut over_budget, mut too_long) = (false, false);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((total > 0).then(|| Err("City worker output ended mid-line".into())));
        }
        let (take, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (available.len(), false),
        };
        total += take;
        if !over_budget && !too_long {
            if total > MAXIMUM {
                too_long = true;
                line = Vec::new();
                lease = None;
            } else {
                line.extend_from_slice(&available[..take]);
                if let Some(budget) = budget {
                    let covered = match lease.as_mut() {
                        Some(lease) => lease.cover(line.capacity(), budget.limit),
                        None => match budget.budget.reserve(line.capacity(), budget.limit) {
                            Some(reserved) => {
                                lease = Some(reserved);
                                true
                            }
                            None => false,
                        },
                    };
                    if !covered {
                        over_budget = true;
                        line = Vec::new();
                        lease = None;
                    }
                }
            }
        }
        reader.consume(take);
        if done {
            break;
        }
    }
    Ok(Some(if too_long {
        Err("Worker output exceeds 64 MiB".into())
    } else if over_budget {
        Ok(EncodedOutput {
            bytes: Vec::new(),
            failed: true,
            compute_us: None,
            lease: None,
            over_budget: true,
        })
    } else {
        EncodedOutput::read(line).map(|mut output| {
            output.lease = lease;
            output
        })
    }))
}
enum BodyData {
    Json(Value),
    Encoded(EncodedOutput),
}
struct Body {
    data: BodyData,
    queue_us: Option<u64>,
    _lease: Option<ByteLease>,
}
impl From<Value> for Body {
    fn from(value: Value) -> Self {
        Self {
            data: BodyData::Json(value),
            queue_us: None,
            _lease: None,
        }
    }
}
fn error(error: impl std::fmt::Display) -> Body {
    json_error(error).into()
}

struct Worker {
    traffic_generation: Option<u64>,
    realtime_generation: Option<u64>,
    child: Child,
    input: SyncSender<Vec<u8>>,
    output: Receiver<std::result::Result<EncodedOutput, String>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Worker {
    fn open(
        city: &str,
        timeout: Duration,
        budget: Option<ResponseBudget>,
        workers: usize,
    ) -> Result<(Self, Value)> {
        Self::open_with(city, timeout, budget, workers, |task| {
            thread::Builder::new().spawn(task).map(|_| ())
        })
    }
    fn open_with(
        city: &str,
        timeout: Duration,
        budget: Option<ResponseBudget>,
        workers: usize,
        mut spawn: impl FnMut(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) -> Result<(Self, Value)> {
        let mut command = Command::new(env::current_exe()?);
        if workers > 1 {
            // The loaded City is private to each worker. Keep the service's
            // default geometry and per-role endpoint caches within the same
            // aggregate byte budget as a single City. Explicit limits win.
            let share = crate::resources::cache_budget(64 * 1024 * 1024, 64) / workers;
            for key in [
                "VIGO_SHAPE_GEOMETRY_CACHE_MAX_BYTES",
                "VIGO_ENDPOINT_CACHE_MAX_BYTES",
            ] {
                if env::var_os(key).is_none() {
                    command.env(key, share.to_string());
                }
            }
        }
        let child = command
            .args(["_worker", "--city", city])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        // A worker ends when its input closes; on Windows it is also bound to
        // the server, so a terminated server never leaves it running.
        #[cfg(windows)]
        server_job::bind(&child);
        let (input, writes) = mpsc::sync_channel::<Vec<u8>>(1);
        let (sender, output) = mpsc::sync_channel(1);
        // Own the child before any fallible setup. Every error below kills and
        // reaps it; dropping the channels also releases any started I/O thread.
        let mut worker = Self {
            traffic_generation: None,
            realtime_generation: None,
            child,
            input,
            output,
        };
        let mut stdin = worker.child.stdin.take().ok_or("Missing worker input")?;
        // A stopped child can fill its stdin pipe. Keep that blocking write off
        // the supervisor so the same deadline covers dispatch and computation.
        spawn(Box::new(move || {
            for bytes in writes {
                if stdin
                    .write_all(&bytes)
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    break;
                }
            }
        }))?;
        let stdout = worker.child.stdout.take().ok_or("Missing worker output")?;
        spawn(Box::new(move || {
            let mut reader = BufReader::with_capacity(64 * 1024, stdout);
            loop {
                let (message, ended) = match read_worker_line(&mut reader, budget.as_ref()) {
                    Ok(None) => break,
                    Ok(Some(message)) => (message, false),
                    Err(e) => (Err(e.to_string()), true),
                };
                if sender.send(message).is_err() || ended {
                    break;
                }
            }
        }))?;
        let startup = worker
            .output
            .recv_timeout(timeout)
            .map_err(|_| "City worker startup timed out or exited")??;
        let startup: Value = serde_json::from_slice(&startup.bytes)?;
        if startup["ready"] != true {
            return fail("City worker did not become ready");
        }
        Ok((worker, startup["info"].clone()))
    }
    fn install_traffic(
        &mut self,
        publication: super::traffic_poll::Publication,
        timeout: Duration,
        canceled: &AtomicBool,
    ) -> Result<()> {
        if self.traffic_generation == Some(publication.generation) {
            return Ok(());
        }
        let mut bytes = serde_json::to_vec(
            &json!({"kind":"_traffic_install","snapshot":publication.snapshot.as_ref()}),
        )?;
        bytes.push(b'\n');
        if bytes.len() > WORKER_LINE_BYTES {
            return fail("NDW snapshot exceeds worker update limit");
        }
        let response = self.query(bytes, timeout, canceled)?;
        if response.failed {
            return fail("Worker rejected NDW snapshot");
        }
        self.traffic_generation = Some(publication.generation);
        Ok(())
    }
    /// Installs a newer live snapshot. With `warm`, the worker also derives
    /// the realtime view its last live query used, so the next one finds it
    /// ready instead of compiling it on the query path.
    fn install_realtime(
        &mut self,
        publication: Option<super::realtime_poll::Publication>,
        timeout: Duration,
        canceled: &AtomicBool,
        warm: bool,
    ) -> Result<bool> {
        let Some(publication) = publication else {
            return Ok(false);
        };
        if self.realtime_generation == Some(publication.generation) {
            return Ok(false);
        }
        let mut bytes = serde_json::to_vec(&json!({"kind":"_realtime_install",
            "generation":publication.generation,"id":publication.id,"warm":warm,
            "snapshot":publication.snapshot.as_ref()}))?;
        bytes.push(b'\n');
        if bytes.len() > WORKER_INSTALL_BYTES {
            return fail("GTFS-RT snapshot exceeds worker update limit");
        }
        let response = self.query(bytes, timeout, canceled)?;
        if response.failed {
            return fail("Worker rejected GTFS-RT snapshot");
        }
        self.realtime_generation = Some(publication.generation);
        Ok(true)
    }
    fn query(
        &mut self,
        bytes: Vec<u8>,
        timeout: Duration,
        canceled: &AtomicBool,
    ) -> Result<EncodedOutput> {
        let deadline = Instant::now() + timeout;
        self.input
            .try_send(bytes)
            .map_err(|_| "City worker input is unavailable")?;
        loop {
            if canceled.load(Ordering::Acquire) {
                return fail("Query canceled");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return fail("Query deadline exceeded");
            }
            match self
                .output
                .recv_timeout(remaining.min(Duration::from_millis(20)))
            {
                Ok(value) => return Ok(value?),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return fail("City worker exited"),
            }
        }
    }
}
struct Job {
    queued_at: Instant,
    query: Request,
    _lease: Option<ByteLease>,
    deadline: Instant,
    response: SyncSender<(u16, Body)>,
    canceled: Arc<AtomicBool>,
}
// Route requests and small matrices can pass waiting analytical jobs. A bounded
// burst is followed by the oldest analytical job, so a sustained
// route stream cannot starve Reach. Running queries are never interrupted.
fn next_job(pending: &mut VecDeque<Job>, short_streak: &mut usize, short_time: Duration) -> Job {
    let now = Instant::now();
    if let Some(index) = pending
        .iter()
        .position(|job| job.canceled.load(Ordering::Acquire) || job.deadline <= now)
    {
        return pending.remove(index).expect("expired pending job");
    }
    let desired_short = *short_streak < 32 && short_time < Duration::from_millis(250);
    let index = pending
        .iter()
        .position(|job| job.query.short == desired_short)
        .unwrap_or(0);
    let job = pending.remove(index).expect("nonempty pending queue");
    *short_streak = if job.query.short {
        (*short_streak + 1).min(32)
    } else {
        0
    };
    job
}
// Consecutive-failure pacing: each failure doubles the wait up to a cap, and
// callers report only the first failure of a streak so a persistent fault
// cannot flood stderr.
struct Backoff {
    base: Duration,
    cap: Duration,
    failures: u32,
    retry_at: Option<Instant>,
}
impl Backoff {
    fn new(base: Duration, cap: Duration) -> Self {
        Self {
            base,
            cap,
            failures: 0,
            retry_at: None,
        }
    }
    fn ready(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|at| now >= at)
    }
    fn fail(&mut self, now: Instant) -> Duration {
        let delay = self
            .base
            .saturating_mul(1 << self.failures.min(16))
            .min(self.cap);
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now + delay);
        delay
    }
    fn succeed(&mut self) -> u32 {
        self.retry_at = None;
        std::mem::take(&mut self.failures)
    }
}
const WORKER_RETRY_BASE: Duration = Duration::from_millis(250);
const WORKER_RETRY_CAP: Duration = Duration::from_secs(10);
// Replace a missing worker unless a failed start is still backing off.
// Readiness stays false until a replacement reports ready.
fn restart(
    worker: &mut Option<Worker>,
    backoff: &mut Backoff,
    city: &str,
    timeout: Duration,
    ready: &AtomicBool,
    budget: &ResponseBudget,
    workers: usize,
) {
    if worker.is_none() && backoff.ready(Instant::now()) {
        match Worker::open(city, timeout, Some(budget.clone()), workers) {
            Ok((replacement, _)) => {
                let failures = backoff.succeed();
                if failures > 0 {
                    eprintln!("VIGO City worker recovered after {failures} failed starts");
                }
                *worker = Some(replacement);
            }
            Err(e) => {
                let delay = backoff.fail(Instant::now());
                if backoff.failures == 1 {
                    eprintln!(
                        "VIGO City worker failed to start: {e}; retrying with backoff (next in {} ms, at most {} s)",
                        delay.as_millis(),
                        backoff.cap.as_secs()
                    );
                }
            }
        }
    }
    ready.store(worker.is_some(), Ordering::Release);
}
#[derive(Default)]
struct JobQueue {
    pending: VecDeque<Job>,
    idle: usize,
}
struct State {
    traffic: Option<super::traffic_poll::Poller>,
    realtime: Option<super::realtime_poll::Poller>,
    token: Option<String>,
    maximum: usize,
    io_timeout: Duration,
    query_timeout: Duration,
    jobs: Mutex<JobQueue>,
    work_available: Condvar,
    queue_limit: usize,
    ready: Vec<AtomicBool>,
    requests: Mutex<HashMap<String, Arc<AtomicBool>>>,
    request_bytes: Arc<ByteBudget>,
    response_bytes: Arc<ByteBudget>,
    request_capacity: usize,
    response_capacity: usize,
    /// Data requests in progress, bounded by --max-connections. Further
    /// connections stay available to health, readiness, status and
    /// cancellation requests while data requests saturate the server.
    data_active: Arc<AtomicUsize>,
    data_limit: usize,
    persistent: AtomicUsize,
}
fn setting(
    o: &HashMap<String, String>,
    name: &str,
    default: usize,
    minimum: usize,
    maximum: usize,
) -> Result<usize> {
    let n = o
        .get(name)
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(default);
    if !(minimum..=maximum).contains(&n) {
        return fail(format!("{name} must be {minimum}..{maximum}"));
    }
    Ok(n)
}
pub(crate) fn serve(city: &str, o: &HashMap<String, String>) -> Result<()> {
    let host: IpAddr = o
        .get("host")
        .map(String::as_str)
        .unwrap_or("127.0.0.1")
        .parse()?;
    let port: u16 = o
        .get("port")
        .cloned()
        .or_else(|| env::var("PORT").ok())
        .unwrap_or("8080".into())
        .parse()?;
    let token = env::var("VIGO_API_TOKEN").ok().filter(|s| !s.is_empty());
    if !host.is_loopback() && token.as_ref().is_none_or(|s| s.len() < 16) {
        return fail("Non-loopback HTTP requires VIGO_API_TOKEN with at least 16 characters");
    }
    let maximum = setting(o, "max-body-bytes", 8 * 1024 * 1024, 1024, 8 * 1024 * 1024)?;
    let io_timeout =
        Duration::from_millis(setting(o, "request-timeout-ms", 10_000, 50, 60_000)? as u64);
    let query_timeout =
        Duration::from_millis(setting(o, "query-timeout-ms", 30_000, 1, 600_000)? as u64);
    let connections = setting(o, "max-connections", 32, 2, 256)?;
    let queue = setting(o, "max-queue", 8, 0, 128)?;
    let startup_timeout = Duration::from_secs(60);
    let traffic = super::traffic_poll::Poller::start(city, o)?;
    let realtime = super::realtime_poll::Poller::start(city, o)?;
    let response_bytes = Arc::<ByteBudget>::default();
    let response_capacity =
        crate::resources::cache_budget(RESPONSE_BYTES, 16).max(WORKER_LINE_BYTES);
    // Worker output is leased while it is read, not after it is buffered.
    let response_budget = ResponseBudget {
        budget: response_bytes.clone(),
        limit: response_capacity,
    };
    // Default to one resident City. Operators can trade private City memory
    // for parallel requests explicitly, without running independent servers.
    let workers = setting(o, "workers", 1, 1, 32)?;
    let mut residents = Vec::with_capacity(workers);
    for _ in 0..workers {
        residents.push(Worker::open(
            city,
            startup_timeout,
            Some(response_budget.clone()),
            workers,
        )?);
    }
    let name = residents[0].1["name"].clone();
    let state = Arc::new(State {
        traffic,
        realtime,
        token,
        maximum,
        io_timeout,
        query_timeout,
        jobs: Mutex::default(),
        work_available: Condvar::new(),
        queue_limit: queue,
        ready: (0..workers).map(|_| AtomicBool::new(true)).collect(),
        requests: Mutex::new(HashMap::new()),
        request_bytes: Arc::default(),
        response_bytes,
        request_capacity: crate::resources::cache_budget(REQUEST_BYTES, 32).max(maximum + 1024),
        response_capacity,
        data_active: Arc::default(),
        data_limit: connections,
        persistent: AtomicUsize::new(0),
    });
    for (index, (worker, _)) in residents.into_iter().enumerate() {
        let supervisor = state.clone();
        let city = city.to_owned();
        let response_budget = response_budget.clone();
        thread::Builder::new()
            .name(format!("vigo-supervisor-{index}"))
            .spawn(move || {
                supervise(
                    &supervisor,
                    index,
                    worker,
                    &city,
                    startup_timeout,
                    &response_budget,
                )
            })?;
    }
    let server = TcpListener::bind((host, port))?;
    eprintln!(
        "VIGO Rust listening on {} (City: {})",
        server.local_addr()?,
        name
    );
    let active = Arc::new(AtomicUsize::new(0));
    // Accept and per-socket failures (EMFILE, ECONNABORTED, a reset before
    // setup) affect one connection, not the service. Pause after accept
    // errors so descriptor exhaustion cannot spin, and log once per streak.
    let mut accept_errors = Backoff::new(Duration::from_millis(10), Duration::from_secs(1));
    let mut socket_errors = Backoff::new(Duration::ZERO, Duration::ZERO);
    for stream in server.incoming() {
        let mut stream = match stream {
            Ok(stream) => {
                let failures = accept_errors.succeed();
                if failures > 1 {
                    eprintln!("VIGO HTTP accept recovered after {failures} errors");
                }
                stream
            }
            Err(e) => {
                let delay = accept_errors.fail(Instant::now());
                if accept_errors.failures == 1 {
                    eprintln!("VIGO HTTP accept failed: {e}; retrying");
                }
                thread::sleep(delay);
                continue;
            }
        };
        if let Err(e) = stream.set_write_timeout(Some(io_timeout)) {
            socket_errors.fail(Instant::now());
            if socket_errors.failures == 1 {
                eprintln!("VIGO HTTP connection setup failed: {e}; dropping connection");
            }
            continue;
        }
        if active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < connections + CONTROL_CONNECTIONS + state.persistent.load(Ordering::Acquire))
                    .then_some(n + 1)
            })
            .is_err()
        {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
            let _ = respond(
                &mut stream,
                503,
                error("Connection capacity reached"),
                &WireOptions::default(),
            );
            close_after_response(stream);
            continue;
        }
        struct Lease(Arc<AtomicUsize>);
        impl Drop for Lease {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        // The lease moves into the handler, so a refused thread spawn drops
        // it with the connection and returns the slot.
        let lease = Lease(active.clone());
        let state = state.clone();
        let spawned = thread::Builder::new().spawn(move || {
            let _lease = lease;
            let _ = stream.set_nodelay(true);
            let mut reader = BufReader::new(DeadlineReader {
                stream: &mut stream,
                deadline: Instant::now() + state.io_timeout,
            });
            let mut persistent = false;
            // An idle persistent socket occupies one handler. Limit both
            // resident sockets and requests per socket; preserve control slots.
            for sequence in 0..KEEP_ALIVE_REQUESTS {
                if sequence > 0 {
                    reader.get_mut().deadline = Instant::now() + KEEP_ALIVE_HINT + KEEP_ALIVE_GRACE;
                    if !matches!(reader.fill_buf(), Ok(b) if !b.is_empty()) {
                        break;
                    }
                }
                reader.get_mut().deadline = Instant::now() + state.io_timeout;
                let mut wire = WireOptions::default();
                let mut data_slot = None;
                let result = handle(&mut reader, &state, &mut data_slot, &mut wire);
                let response = result.unwrap_or_else(|e| {
                    Response::Json((
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                        ) {
                            408
                        } else {
                            400
                        },
                        error("Invalid or incomplete HTTP request"),
                    ))
                });
                let ok = matches!(
                    &response,
                    Response::Static(..) | Response::Json((200..=299, _))
                );
                wire.requests_remaining = KEEP_ALIVE_REQUESTS - sequence - 1;
                wire.keep_alive &= ok && wire.requests_remaining > 0;
                if wire.keep_alive && !persistent {
                    persistent = state
                        .persistent
                        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                            (n < state.data_limit / 2).then_some(n + 1)
                        })
                        .is_ok();
                    wire.keep_alive = persistent;
                }
                let socket = &mut *reader.get_mut().stream;
                let wrote = match response {
                    Response::Json((status, value)) => respond(socket, status, value, &wire),
                    Response::Static(content_type, bytes) => {
                        respond_with_headers(socket, 200, content_type, bytes, "", &wire)
                    }
                };
                drop(data_slot);
                if wrote.is_err() || !wire.keep_alive {
                    break;
                }
            }
            if persistent {
                state.persistent.fetch_sub(1, Ordering::AcqRel);
            }
            drop(_lease);
            linger_close(stream);
        });
        match spawned {
            Ok(_) => {
                socket_errors.succeed();
            }
            Err(e) => {
                socket_errors.fail(Instant::now());
                if socket_errors.failures == 1 {
                    eprintln!(
                        "VIGO HTTP connection thread failed to start: {e}; dropping connection"
                    );
                }
            }
        }
    }
    Ok(())
}
fn supervise(
    supervisor: &State,
    index: usize,
    worker: Worker,
    city: &str,
    startup_timeout: Duration,
    response_budget: &ResponseBudget,
) {
    let ready = &supervisor.ready[index];
    let mut worker = Some(worker);
    let mut backoff = Backoff::new(WORKER_RETRY_BASE, WORKER_RETRY_CAP);
    let mut short_streak = 0;
    let mut short_time = Duration::ZERO;
    loop {
        if worker.is_none() {
            restart(
                &mut worker,
                &mut backoff,
                city,
                startup_timeout,
                ready,
                response_budget,
                supervisor.ready.len(),
            );
            if worker.is_none() {
                thread::sleep(WORKER_RETRY_BASE);
                continue;
            }
        }
        let mut jobs = supervisor.jobs.lock().expect("worker queue");
        if jobs.pending.is_empty() {
            jobs.idle += 1;
            let (guard, _) = supervisor
                .work_available
                .wait_timeout_while(jobs, Duration::from_millis(250), |q| q.pending.is_empty())
                .expect("worker queue");
            jobs = guard;
            jobs.idle -= 1;
        }
        if jobs.pending.is_empty() {
            drop(jobs);
            if worker
                .as_mut()
                .is_some_and(|w| !matches!(w.child.try_wait(), Ok(None)))
            {
                ready.store(false, Ordering::Release);
                drop(worker.take());
            }
            // Idle: install a new live snapshot now and derive
            // its view before any query asks for it.
            if let (Some(poller), Some(w)) = (&supervisor.realtime, worker.as_mut())
                && w.install_realtime(
                    poller.publication(),
                    supervisor.query_timeout,
                    &AtomicBool::new(false),
                    true,
                )
                .is_err()
            {
                drop(worker.take());
                ready.store(false, Ordering::Release);
            }
            continue;
        }
        let job = next_job(&mut jobs.pending, &mut short_streak, short_time);
        drop(jobs);
        if job.canceled.load(Ordering::Acquire) {
            let _ = job.response.send((499, error("Query canceled")));
            continue;
        }
        if Instant::now() >= job.deadline {
            let _ = job.response.send((504, error("Query expired in queue")));
            continue;
        }
        if let (Some(poller), Some(w)) = (&supervisor.traffic, worker.as_mut())
            && let Err(e) = w.install_traffic(
                poller.publication(),
                job.deadline.saturating_duration_since(Instant::now()),
                &job.canceled,
            )
        {
            drop(worker.take());
            ready.store(false, Ordering::Release);
            let _ = job.response.send((503, error(e.to_string())));
            continue;
        }
        // Every admitted query sees the newest complete live snapshot.
        if let (Some(poller), Some(w)) = (&supervisor.realtime, worker.as_mut())
            && let Err(e) = w.install_realtime(
                poller.publication(),
                job.deadline.saturating_duration_since(Instant::now()),
                &job.canceled,
                false,
            )
        {
            drop(worker.take());
            ready.store(false, Ordering::Release);
            let _ = job.response.send((503, error(e.to_string())));
            continue;
        }
        let queue_us = job.queued_at.elapsed().as_micros() as u64;
        let compute_started = Instant::now();
        let mut response = match worker.as_mut() {
            None => (503, error("City worker is unavailable")),
            Some(w) => match w.query(
                job.query.bytes,
                job.deadline.saturating_duration_since(Instant::now()),
                &job.canceled,
            ) {
                Ok(v) if v.over_budget => (503, error("Response memory capacity reached")),
                Ok(mut v) => match v.lease.take().or_else(|| {
                    supervisor
                        .response_bytes
                        .reserve(v.bytes.capacity(), supervisor.response_capacity)
                }) {
                    Some(lease) => (
                        if v.failed { 400 } else { 200 },
                        Body {
                            data: BodyData::Encoded(v),
                            queue_us: None,
                            _lease: Some(lease),
                        },
                    ),
                    None => (503, error("Response memory capacity reached")),
                },
                Err(_) => {
                    ready.store(false, Ordering::Release);
                    drop(worker.take());
                    (
                        if job.canceled.load(Ordering::Acquire) {
                            499
                        } else {
                            504
                        },
                        error(if job.canceled.load(Ordering::Acquire) {
                            "Query canceled; worker discarded"
                        } else {
                            "Query deadline exceeded or City worker exited; worker discarded"
                        }),
                    )
                }
            },
        };
        short_time = if job.query.short {
            short_time.saturating_add(compute_started.elapsed())
        } else {
            Duration::ZERO
        };
        response.1.queue_us = Some(queue_us);
        let _ = job.response.send(response);
    }
}
fn invalid() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid HTTP framing")
}
fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (i, &x) in a.iter().enumerate() {
        diff |= usize::from(x ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}
// Normalize a loopback `host[:port]` authority; other names yield None.
// Port 80 is dropped so `localhost` and `localhost:80` compare equal.
fn loopback_authority(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    let (name, port) = match value.strip_prefix('[') {
        Some(rest) => rest.split_once(']')?,
        None => value.split_at(value.find(':').unwrap_or(value.len())),
    };
    let port = match port {
        "" => None,
        port => {
            let digits = port.strip_prefix(':')?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(digits.parse::<u16>().ok()?).filter(|&port| port != 80)
        }
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    let name = match name {
        "127.0.0.1" | "localhost" => name.to_owned(),
        "::1" => "[::1]".to_owned(),
        _ => return None,
    };
    Some(port.map_or(name.clone(), |port| format!("{name}:{port}")))
}
// Without a token the loopback bind is the only boundary. Mirror the Studio
// API (src/server/local-http-security.mjs): the request must be addressed to
// a loopback name, which defeats DNS rebinding, and a browser Origin must be
// that same loopback origin.
fn local_request_access(
    host: Option<&[u8]>,
    origin: Option<&[u8]>,
) -> std::result::Result<(), &'static str> {
    let host = host
        .and_then(|v| std::str::from_utf8(v).ok())
        .and_then(loopback_authority)
        .ok_or("VIGO only accepts requests addressed to the local runtime")?;
    let Some(origin) = origin else {
        return Ok(());
    };
    let same = std::str::from_utf8(origin)
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .and_then(|v| {
            let authority = v.strip_prefix("http://")?;
            let authority = authority.strip_suffix('/').unwrap_or(authority);
            if authority.contains(['/', '?', '#', '@']) {
                return None;
            }
            loopback_authority(authority)
        })
        .is_some_and(|origin| origin == host);
    if same {
        Ok(())
    } else {
        Err("VIGO only accepts browser requests from the same local origin")
    }
}
fn remaining(stream: &TcpStream, deadline: Instant) -> std::io::Result<()> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))?;
    stream.set_read_timeout(Some(remaining))
}
enum Response {
    Json((u16, Body)),
    Static(&'static str, &'static [u8]),
}
/// A data request's share of --max-connections, held until its response is
/// written.
struct DataSlot(Arc<AtomicUsize>);
impl Drop for DataSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
/// Health, readiness, status and cancellation: cheap requests that may use
/// the reserved connections.
fn control_request(method: &str, path: &str) -> bool {
    (method == "GET"
        && [
            "/healthz",
            "/readyz",
            "/v1/capabilities",
            "/v1/realtime",
            "/v1/traffic",
        ]
        .contains(&path))
        || (method == "DELETE" && path.starts_with("/v1/requests/"))
}
#[derive(Default)]
struct WireOptions {
    keep_alive: bool,
    requests_remaining: usize,
    gzip: Option<ResponseBudget>,
}

fn handle(
    reader: &mut BufReader<DeadlineReader<'_>>,
    state: &State,
    data_slot: &mut Option<DataSlot>,
    wire: &mut WireOptions,
) -> std::io::Result<Response> {
    let mut bytes = Vec::new();
    loop {
        let previous = bytes.len();
        let n = reader
            .by_ref()
            .take((16 * 1024 + 1 - previous) as u64)
            .read_until(b'\n', &mut bytes)?;
        if n == 0 {
            return Err(invalid());
        }
        if bytes.len() > 16 * 1024 {
            return Ok(Response::Json((431, error("HTTP headers exceed 16 KiB"))));
        }
        if &bytes[previous..] == b"\r\n" {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    request.parse(&bytes).map_err(|_| invalid())?;
    let target = request.path.ok_or_else(invalid)?;
    let (path, _parameters) = target.split_once('?').unwrap_or((target, ""));
    let method = request.method.ok_or_else(invalid)?;
    let get = |name: &str| -> std::io::Result<Option<&[u8]>> {
        let mut values = request
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let value = values.next().map(|v| v.value);
        if values.next().is_some() {
            return Err(invalid());
        }
        Ok(value)
    };
    if request.version == Some(1) && get("Host")?.is_none() {
        return Err(invalid());
    }
    let tokens = |value: &[u8], name: &[u8]| {
        value
            .split(|b| *b == b',')
            .any(|part| part.trim_ascii().eq_ignore_ascii_case(name))
    };
    let connection = get("Connection")?.unwrap_or_default();
    // HTTP/1.1 persists unless the client asks to close.
    wire.keep_alive = request.version == Some(1)
        && !tokens(connection, b"close")
        && (method == "POST"
            || (get("Content-Length")?.is_none_or(|n| n == b"0")
                && get("Transfer-Encoding")?.is_none()));
    if accepts_gzip(get("Accept-Encoding")?.unwrap_or_default()) {
        wire.gzip = Some(ResponseBudget {
            budget: state.response_bytes.clone(),
            limit: state.response_capacity,
        });
    }
    if !control_request(method, path) {
        if state
            .data_active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < state.data_limit).then_some(n + 1)
            })
            .is_err()
        {
            return Ok(Response::Json((503, error("Connection capacity reached"))));
        }
        *data_slot = Some(DataSlot(state.data_active.clone()));
    }
    // These immutable assets contain no City, query, or authentication data.
    // Embedding them keeps both the local and deployed manual fully standalone.
    if method == "GET" {
        if ["/", "/docs", "/docs/"].contains(&path) {
            return Ok(Response::Static(
                "text/html; charset=utf-8",
                include_bytes!("../../../../docs/guide.html"),
            ));
        }
        if [
            "/openapi.json",
            "/docs/openapi.json",
            "/standalone-openapi.json",
            "/docs/standalone-openapi.json",
        ]
        .contains(&path)
        {
            return Ok(Response::Static(
                "application/json; charset=utf-8",
                include_bytes!("../../../../docs/standalone-openapi.json"),
            ));
        }
    }
    handle_api(reader, state, &request).map(Response::Json)
}
fn handle_api(
    reader: &mut BufReader<DeadlineReader<'_>>,
    state: &State,
    request: &httparse::Request<'_, '_>,
) -> std::io::Result<(u16, Body)> {
    let target = request.path.ok_or_else(invalid)?;
    let (path, parameters) = target.split_once('?').unwrap_or((target, ""));
    let method = request.method.ok_or_else(invalid)?;
    let get = |name: &str| -> std::io::Result<Option<&[u8]>> {
        let mut values = request
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let value = values.next().map(|v| v.value);
        if values.next().is_some() {
            return Err(invalid());
        }
        Ok(value)
    };
    if request.version == Some(1) && get("Host")?.is_none() {
        return Err(invalid());
    }
    if method == "GET" && ["/healthz", "/readyz"].contains(&path) {
        let ready = state.ready.iter().any(|w| w.load(Ordering::Acquire));
        return Ok((
            if path == "/readyz" && !ready {
                503
            } else {
                200
            },
            json!({"status":if ready {"ready"} else {"recovering"},"runtime":"rust","version":env!("CARGO_PKG_VERSION")}).into(),
        ));
    }
    match &state.token {
        Some(t) => {
            if !constant_eq(
                get("Authorization").ok().flatten().unwrap_or(&[]),
                format!("Bearer {t}").as_bytes(),
            ) {
                return Ok((401, error("Bearer authentication required")));
            }
        }
        None => {
            if let Err(message) = local_request_access(get("Host")?, get("Origin")?) {
                return Ok((403, error(message)));
            }
        }
    }
    if method == "GET" && path == "/v1/realtime" {
        return Ok((
            200,
            state
                .realtime
                .as_ref()
                .map_or(json!({"enabled":false}), |p| p.status())
                .into(),
        ));
    }
    if method == "GET" && path == "/v1/traffic" {
        return Ok((
            200,
            state
                .traffic
                .as_ref()
                .map_or(json!({"enabled":false}), |p| p.status())
                .into(),
        ));
    }
    if method == "GET" && path == "/v1/capabilities" {
        return Ok((200, capabilities().into()));
    }
    if method == "GET" && path == "/v1/info" {
        return dispatch(
            state,
            Request::read(b"{}", "info", "").map_err(|_| invalid())?,
            None,
            Some(reader.get_ref().stream),
        );
    }
    if method == "DELETE" && path.starts_with("/v1/requests/") {
        let id = path.trim_start_matches("/v1/requests/");
        let requests = state.requests.lock().map_err(|_| invalid())?;
        if let Some(canceled) = requests.get(id) {
            canceled.store(true, Ordering::Release);
            return Ok((202, json!({"status":"canceling","requestId":id}).into()));
        }
        return Ok((404, error("No active request with this ID")));
    }
    if method != "POST"
        || ![
            "/v1/route",
            "/v1/matrix",
            "/v1/reach",
            "/v1/isochrone",
            "/v1/compare",
            "/v1/native",
        ]
        .contains(&path)
    {
        return Ok((404, error("Endpoint not found")));
    }
    let kind = path.trim_start_matches("/v1/").to_owned();
    let length = get("Content-Length")?
        .map(|v| {
            std::str::from_utf8(v).map_err(|_| invalid()).and_then(|s| {
                if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                    s.parse::<usize>().map_err(|_| invalid())
                } else {
                    Err(invalid())
                }
            })
        })
        .transpose()?;
    let chunked = get("Transfer-Encoding")?;
    if chunked.is_some_and(|v| !v.eq_ignore_ascii_case(b"chunked"))
        || (chunked.is_some() && length.is_some())
    {
        return Err(invalid());
    }
    if length.is_some_and(|n| n > state.maximum) {
        return Ok((413, error("Request body exceeds configured limit")));
    }
    // Reserve before accepting/uploading the body, even for chunked framing.
    // Leave small normalization headroom for endpoint kind and URL flags.
    let Some(lease) = state.request_bytes.reserve(
        length.unwrap_or(state.maximum).saturating_add(1024),
        state.request_capacity,
    ) else {
        return Ok((503, error("Request memory capacity reached")));
    };
    if let Some(expect) = get("Expect")? {
        if !expect.eq_ignore_ascii_case(b"100-continue") {
            return Ok((417, error("Unsupported expectation")));
        }
        reader
            .get_mut()
            .stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let mut body = Vec::new();
    if chunked.is_some() {
        loop {
            // Update the socket deadline even when reading a chunked body.

            let mut line = Vec::new();
            reader.by_ref().take(1025).read_until(b'\n', &mut line)?;
            if line.len() > 1024 || !line.ends_with(b"\r\n") {
                return Err(invalid());
            }
            let text = std::str::from_utf8(&line[..line.len() - 2]).map_err(|_| invalid())?;
            let digits = text.split(';').next().unwrap_or("");
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            let size = usize::from_str_radix(digits, 16).map_err(|_| invalid())?;
            if size > state.maximum - body.len() {
                return Ok((413, error("Request body exceeds configured limit")));
            }
            if size == 0 {
                let mut trailer = Vec::new();
                loop {
                    let mut line = Vec::new();
                    reader.by_ref().take(1025).read_until(b'\n', &mut line)?;
                    if line.len() > 1024 || !line.ends_with(b"\r\n") {
                        return Err(invalid());
                    }
                    trailer.extend(&line);
                    if trailer.len() > 16 * 1024 {
                        return Err(invalid());
                    }
                    if line == b"\r\n" {
                        break;
                    }
                }
                let mut headers = [httparse::EMPTY_HEADER; 64];
                httparse::parse_headers(&trailer, &mut headers).map_err(|_| invalid())?;
                break;
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader.read_exact(&mut body[start..])?;
            let mut end = [0; 2];
            reader.read_exact(&mut end)?;
            if end != *b"\r\n" {
                return Err(invalid());
            }
        }
    } else {
        let size = length.unwrap_or(0);
        body.resize(size, 0);
        reader.read_exact(&mut body)?;
    }
    let query = match Request::read(&body, &kind, parameters) {
        Ok(query) => query,
        Err(e) => return Ok((400, error(e))),
    };
    drop(body);
    dispatch(state, query, Some(lease), Some(reader.get_ref().stream))
}

/// Whether the client has closed or reset its connection. Bytes it already
/// sent (a pipelined request) are only peeked, never consumed. A client that
/// half-closes its sending side counts as gone, as in most HTTP servers.
fn client_gone(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut probe = [0u8; 1];
    let gone = match stream.peek(&mut probe) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
    };
    let _ = stream.set_nonblocking(false);
    gone
}

fn dispatch(
    state: &State,
    query: Request,
    lease: Option<ByteLease>,
    client: Option<&TcpStream>,
) -> std::io::Result<(u16, Body)> {
    if !state.ready.iter().any(|w| w.load(Ordering::Acquire)) {
        return Ok((503, error("City worker is recovering")));
    }
    let canceled = Arc::new(AtomicBool::new(false));
    let id = query.id.clone();
    if let Some(id) = &id {
        let mut requests = state.requests.lock().map_err(|_| invalid())?;
        if requests.contains_key(id) {
            return Ok((409, error("Request id is already active")));
        }
        requests.insert(id.clone(), canceled.clone());
    }
    let run = || {
        let (sender, receiver) = mpsc::sync_channel(1);
        let job = Job {
            queued_at: Instant::now(),
            query,
            _lease: lease,
            deadline: Instant::now() + state.query_timeout,
            response: sender,
            canceled: canceled.clone(),
        };
        {
            let mut jobs = state.jobs.lock().expect("worker queue");
            // With no queue, hand off only to an idle supervisor.
            let capacity = if state.queue_limit == 0 {
                jobs.idle
            } else {
                state.queue_limit
            };
            if jobs.pending.len() >= capacity {
                return (503, error("Query queue is full"));
            }
            jobs.pending.push_back(job);
            state.work_available.notify_one();
        }
        // A client that disconnects cancels its query as the request-ID
        // endpoint does: removed while queued, the worker stopped and
        // replaced while it runs.
        let give_up = Instant::now() + state.query_timeout + Duration::from_millis(100);
        loop {
            let left = give_up.saturating_duration_since(Instant::now());
            if left.is_zero() {
                canceled.store(true, Ordering::Release);
                break (504, error("Query deadline exceeded"));
            }
            match receiver.recv_timeout(left.min(DISCONNECT_POLL)) {
                Ok(result) => break result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    canceled.store(true, Ordering::Release);
                    break (504, error("Query deadline exceeded"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if client.is_some_and(client_gone) {
                        canceled.store(true, Ordering::Release);
                        break (499, error("Client disconnected; query canceled"));
                    }
                }
            }
        }
    };
    let result = run();
    if let Some(id) = id {
        state.requests.lock().map_err(|_| invalid())?.remove(&id);
    }
    Ok(result)
}

/// Close a connection without resetting the response just written. A request
/// can still be arriving (an early 413, 431 or 503 is sent before its body
/// is read), and closing a socket with unread input sends a TCP reset that
/// can discard the response in flight. Shut down the write side, discard
/// what the client still sends for a short, bounded time, then close.
fn linger_close(mut stream: TcpStream) {
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut sink = [0u8; 8192];
    let mut drained = 0usize;
    while drained < 1 << 20 {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if stream
            .set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .is_err()
        {
            break;
        }
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

/// Linger-close a refused connection off the accept thread; past a small
/// bound of concurrent closers, close it at once.
fn close_after_response(stream: TcpStream) {
    static CLOSING: AtomicUsize = AtomicUsize::new(0);
    if CLOSING
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < 32).then_some(n + 1)
        })
        .is_err()
    {
        return;
    }
    let spawned = thread::Builder::new()
        .name("vigo-http-close".into())
        .spawn(move || {
            linger_close(stream);
            CLOSING.fetch_sub(1, Ordering::AcqRel);
        });
    if spawned.is_err() {
        CLOSING.fetch_sub(1, Ordering::AcqRel);
    }
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    body: Body,
    wire: &WireOptions,
) -> std::io::Result<()> {
    let queue_us = body.queue_us;
    let mut value = match body.data {
        BodyData::Json(value) => value,
        BodyData::Encoded(output) => {
            let mut timing = String::from("Server-Timing: serialize;dur=0");
            if let Some(us) = queue_us {
                timing.push_str(&format!(", queue;dur={:.3}", us as f64 / 1000.));
            }
            if let Some(us) = output.compute_us {
                timing.push_str(&format!(", compute;dur={:.3}", us / 1000.));
            }
            timing.push_str("\r\n");
            return respond_with_headers(
                stream,
                status,
                "application/json; charset=utf-8",
                &output.bytes,
                &timing,
                wire,
            );
        }
    };
    if value["error"]["code"] == "invalid_request" {
        let code = match status {
            401 => "unauthorized",
            403 => "forbidden",
            404 => "endpoint_not_found",
            408 => "request_timeout",
            409 => "request_id_conflict",
            499 => "query_canceled",
            413 => "request_too_large",
            431 => "headers_too_large",
            503 => "service_unavailable",
            504 => "query_timeout",
            _ => "invalid_request",
        };
        value["error"]["code"] = json!(code);
    }
    let started = Instant::now();
    let body = serde_json::to_vec(&value)?;
    let serialization_ms = started.elapsed().as_secs_f64() * 1000.;
    let mut timing = format!("Server-Timing: serialize;dur={serialization_ms:.3}");
    if let Some(us) = queue_us {
        timing.push_str(&format!(", queue;dur={:.3}", us as f64 / 1000.));
    }
    if let Some(us) = value["meta"]["computeUs"].as_f64() {
        timing.push_str(&format!(", compute;dur={:.3}", us / 1000.));
    }
    timing.push_str("\r\n");
    respond_with_headers(
        stream,
        status,
        "application/json; charset=utf-8",
        &body,
        &timing,
        wire,
    )
}

fn accepts_gzip(value: &[u8]) -> bool {
    let mut wildcard = false;
    for coding in value.split(|&b| b == b',') {
        let mut fields = coding.split(|&b| b == b';');
        let name = fields.next().unwrap_or_default().trim_ascii();
        let enabled = fields.all(|param| {
            std::str::from_utf8(param.trim_ascii())
                .ok()
                .and_then(|p| p.split_once('='))
                .filter(|(key, _)| key.trim().eq_ignore_ascii_case("q"))
                .and_then(|(_, q)| q.trim().parse::<f32>().ok())
                .is_some_and(|q| q > 0. && q <= 1.)
        });
        if name.eq_ignore_ascii_case(b"gzip") {
            return enabled;
        }
        if name == b"*" {
            wildcard = enabled;
        }
    }
    wildcard
}
fn respond_with_headers(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    headers: &str,
    wire: &WireOptions,
) -> std::io::Result<()> {
    // Bound retained compressed bytes with the same budget as worker output.
    // Incompressible responses simply use their original representation.
    let lease = wire
        .gzip
        .as_ref()
        .filter(|_| body.len() >= 8192)
        .and_then(|budget| budget.budget.reserve(body.len(), budget.limit));
    let mut compressed = Vec::new();
    let (body, encoding) = if lease.is_some() {
        compressed.resize(body.len(), 0);
        let mut encoder = flate2::write::GzEncoder::new(
            std::io::Cursor::new(&mut compressed[..]),
            flate2::Compression::fast(),
        );
        let size = encoder
            .write_all(body)
            .and_then(|()| encoder.finish())
            .ok()
            .map(|c| c.position() as usize);
        match size.filter(|n| *n < body.len()) {
            Some(n) => (&compressed[..n], "Content-Encoding: gzip\r\n"),
            None => (body, ""),
        }
    } else {
        (body, "")
    };
    let (connection, keep_alive) = if wire.keep_alive {
        (
            "keep-alive",
            format!(
                "Keep-Alive: timeout={}, max={}\r\n",
                KEEP_ALIVE_HINT.as_secs(),
                wire.requests_remaining
            ),
        )
    } else {
        ("close", String::new())
    };
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        413 => "Content Too Large",
        417 => "Expectation Failed",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {connection}\r\n{keep_alive}Vary: Accept-Encoding\r\n{encoding}Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; connect-src 'self'; img-src data:; style-src 'unsafe-inline'; script-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\r\n{headers}\r\n",
        body.len()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut written = 0;
    while written < head.len() + body.len() {
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))?;
        stream.set_write_timeout(Some(timeout))?;
        let n = if written < head.len() {
            stream.write_vectored(&[
                std::io::IoSlice::new(&head.as_bytes()[written..]),
                std::io::IoSlice::new(body),
            ])?
        } else {
            stream.write(&body[written - head.len()..])?
        };
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        written += n;
    }
    Ok(())
}
struct DeadlineReader<'a> {
    stream: &'a mut TcpStream,
    deadline: Instant,
}
impl Read for DeadlineReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        remaining(self.stream, self.deadline)?;
        self.stream.read(buffer)
    }
}

#[cfg(test)]
mod scheduling_tests {
    use super::*;
    #[test]
    fn worker_thread_refusal_returns_an_error_at_either_startup_stage() {
        for failed_stage in [1, 2] {
            let mut attempts = 0;
            let result = Worker::open_with(
                "missing-test-city",
                Duration::from_millis(100),
                None,
                1,
                |task| {
                    attempts += 1;
                    if attempts == failed_stage {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "injected thread limit",
                        ))
                    } else {
                        thread::Builder::new().spawn(task).map(|_| ())
                    }
                },
            );
            assert_eq!(attempts, failed_stage);
            assert!(
                result
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("injected thread limit")
            );
        }
    }

    #[test]
    fn response_forwarding_validates_without_rebuilding_the_body() {
        let bytes = br#"{"journey":{"legs":[{"geometry":[1,2.123456789,3]}]},"meta":{"computeUs":1234},"status":"ok"}"#.to_vec();
        let pointer = bytes.as_ptr();
        let response = EncodedOutput::read(bytes).unwrap();
        assert_eq!(response.bytes.as_ptr(), pointer);
        assert!(!response.failed);
        assert_eq!(response.compute_us, Some(1234.));
        assert!(
            EncodedOutput::read(br#"{"error":null}"#.to_vec())
                .unwrap()
                .failed
        );
        assert!(EncodedOutput::read(br#"{"journey":[1,broken]}"#.to_vec()).is_err());
    }
    #[test]
    fn routes_pass_waiting_surfaces_without_starving_them() {
        let mut queue = VecDeque::new();
        let mut push = |kind: &str, id: usize| {
            let (response, _) = mpsc::sync_channel(1);
            queue.push_back(Job {
                queued_at: Instant::now(),
                query: Request::read(
                    serde_json::to_string(&json!({"id":id.to_string()}))
                        .unwrap()
                        .as_bytes(),
                    kind,
                    "",
                )
                .unwrap(),
                _lease: None,
                deadline: Instant::now() + Duration::from_secs(60),
                response,
                canceled: Arc::new(AtomicBool::new(false)),
            });
        };
        for id in 0..3 {
            push("reach", id);
        }
        for id in 3..72 {
            push("route", id);
        }
        let mut streak = 0;
        let mut order = Vec::new();
        while !queue.is_empty() {
            order.push(
                next_job(&mut queue, &mut streak, Duration::ZERO)
                    .query
                    .id
                    .unwrap()
                    .parse::<usize>()
                    .unwrap(),
            );
        }
        assert_eq!(
            order,
            (3..35)
                .chain([0])
                .chain(35..67)
                .chain([1])
                .chain(67..72)
                .chain([2])
                .collect::<Vec<_>>()
        );
    }
    #[test]
    fn expired_work_is_reclaimed_without_consuming_priority_burst() {
        let mut pending = VecDeque::new();
        for (kind, expired, canceled) in [
            ("route", false, false),
            ("reach", true, false),
            ("route", false, true),
        ] {
            let (response, _) = mpsc::sync_channel(1);
            pending.push_back(Job {
                queued_at: Instant::now(),
                query: Request::read(b"{}", kind, "").unwrap(),
                _lease: None,
                deadline: if expired {
                    Instant::now()
                } else {
                    Instant::now() + Duration::from_secs(60)
                },
                response,
                canceled: Arc::new(AtomicBool::new(canceled)),
            });
        }
        let mut streak = 5;
        assert!(next_job(&mut pending, &mut streak, Duration::ZERO).deadline <= Instant::now());
        assert_eq!(streak, 5);
        assert!(
            next_job(&mut pending, &mut streak, Duration::ZERO)
                .canceled
                .load(Ordering::Acquire)
        );
        assert_eq!(streak, 5);
        assert!(
            next_job(&mut pending, &mut streak, Duration::ZERO)
                .query
                .short
        );
        assert_eq!(streak, 6);
    }

    #[test]
    fn encoded_queries_preserve_values_and_priority() {
        for (origins, short) in [(1, true), (2, false)] {
            let body = serde_json::to_vec_pretty(
                &json!({"origins":vec![0;origins],"destinations":vec![0;1024], "text":"a\n\\\" b"}),
            )
            .unwrap();
            let query = Request::read(&body, "matrix", "includeGeometry=false").unwrap();
            assert_eq!(query.short, short);
            assert_eq!(query.bytes.iter().filter(|&&b| b == b'\n').count(), 1);
            let value: Value = serde_json::from_slice(&query.bytes).unwrap();
            assert_eq!(value["text"], "a\n\\\" b");
            assert_eq!(value["includeGeometry"], false);
        }
        assert!(
            !Request::read(br#"{"operation":"street.surface"}"#, "native", "")
                .unwrap()
                .short
        );
        assert!(Request::read(br#"{"id":7}"#, "route", "").is_err());
        assert!(
            Request::read(
                br#"{"includeGeometry":true}"#,
                "route",
                "includeGeometry=false"
            )
            .is_err()
        );
        assert!(Request::read(b"[]", "route", "").is_err());
    }
    #[test]
    fn worker_lines_are_leased_while_read_and_never_exceed_the_budget() {
        let budget = ResponseBudget {
            budget: Arc::default(),
            limit: 64 * 1024,
        };
        let small = format!("{{\"result\":\"{}\"}}\n", "a".repeat(1000));
        let large = format!("{{\"result\":\"{}\"}}\n", "b".repeat(200 * 1024));
        let input = [
            small.as_bytes(),
            large.as_bytes(),
            small.as_bytes(),
            b"{\"partial\"",
        ]
        .concat();
        // A small buffer makes every line arrive in many pieces.
        let mut reader = BufReader::with_capacity(4096, std::io::Cursor::new(input));
        let first = read_worker_line(&mut reader, Some(&budget))
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!first.over_budget && !first.failed);
        assert_eq!(first.bytes, small.as_bytes());
        let held = first.lease.as_ref().map_or(0, |lease| lease.bytes);
        assert!(held >= small.len());
        assert_eq!(budget.budget.0.load(Ordering::Acquire), held);
        // Larger than the whole budget: drained, never retained, and the
        // next line is still read intact.
        let refused = read_worker_line(&mut reader, Some(&budget))
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(refused.over_budget && refused.bytes.is_empty() && refused.lease.is_none());
        assert_eq!(budget.budget.0.load(Ordering::Acquire), held);
        drop(first);
        assert_eq!(budget.budget.0.load(Ordering::Acquire), 0);
        let third = read_worker_line(&mut reader, Some(&budget))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(third.bytes, small.as_bytes());
        drop(third);
        assert!(
            read_worker_line(&mut reader, Some(&budget))
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(
            read_worker_line(&mut reader, Some(&budget))
                .unwrap()
                .is_none()
        );
        assert_eq!(budget.budget.0.load(Ordering::Acquire), 0);
    }
    #[test]
    fn control_requests_are_the_cheap_status_and_cancel_endpoints() {
        for (method, path) in [
            ("GET", "/healthz"),
            ("GET", "/readyz"),
            ("GET", "/v1/capabilities"),
            ("GET", "/v1/realtime"),
            ("GET", "/v1/traffic"),
            ("DELETE", "/v1/requests/abc"),
        ] {
            assert!(control_request(method, path), "{method} {path}");
        }
        for (method, path) in [
            ("POST", "/v1/route"),
            ("GET", "/v1/info"),
            ("GET", "/"),
            ("GET", "/docs"),
            ("POST", "/healthz"),
            ("GET", "/v1/requests/abc"),
        ] {
            assert!(!control_request(method, path), "{method} {path}");
        }
    }
    #[test]
    fn tokenless_loopback_accepts_only_local_host_and_same_origin() {
        let allowed = |host: Option<&str>, origin: Option<&str>| {
            local_request_access(host.map(str::as_bytes), origin.map(str::as_bytes)).is_ok()
        };
        for host in [
            "127.0.0.1",
            "127.0.0.1:8080",
            "LOCALHOST:8080",
            "localhost.",
            "[::1]",
            "[::1]:9",
            "localhost:80",
        ] {
            assert!(allowed(Some(host), None), "{host}");
        }
        for host in [
            "",
            "evil.example",
            "evil.example:8080",
            "127.0.0.2",
            "localhost.evil.example",
            "::1",
            "[::1]x",
            "localhost:",
            "localhost:99999",
            "localhost:8080:1",
            "localhost:+80",
            "127.0.0.1@evil.example",
        ] {
            assert!(!allowed(Some(host), None), "{host}");
        }
        assert!(!allowed(None, None));
        assert!(local_request_access(Some(b"\xff"), None).is_err());
        for (host, origin) in [
            ("127.0.0.1:8080", "http://127.0.0.1:8080"),
            ("127.0.0.1:8080", "HTTP://127.0.0.1:8080/"),
            ("localhost", "http://localhost:80"),
            ("[::1]:8080", "http://[::1]:8080"),
        ] {
            assert!(allowed(Some(host), Some(origin)), "{host} {origin}");
        }
        for (host, origin) in [
            ("127.0.0.1:8080", "http://evil.example"),
            ("127.0.0.1:8080", "null"),
            ("127.0.0.1:8080", ""),
            ("127.0.0.1:8080", "https://127.0.0.1:8080"),
            ("127.0.0.1:8080", "http://127.0.0.1:8081"),
            ("127.0.0.1:8080", "http://localhost:8080"),
            ("127.0.0.1:8080", "http://127.0.0.1:8080/docs"),
            ("127.0.0.1:8080", "http://user@127.0.0.1:8080"),
            ("127.0.0.1:8080", "http://127.0.0.1:8080?x"),
            ("evil.example", "http://evil.example"),
        ] {
            assert!(!allowed(Some(host), Some(origin)), "{host} {origin}");
        }
    }
    #[test]
    fn backoff_doubles_to_cap_and_resets_after_success() {
        let start = Instant::now();
        let mut backoff = Backoff::new(Duration::from_millis(250), Duration::from_secs(2));
        assert!(backoff.ready(start));
        let delays: Vec<_> = (0..6).map(|_| backoff.fail(start).as_millis()).collect();
        assert_eq!(delays, [250, 500, 1000, 2000, 2000, 2000]);
        assert_eq!(backoff.failures, 6);
        assert!(!backoff.ready(start + Duration::from_millis(1999)));
        assert!(backoff.ready(start + Duration::from_secs(2)));
        assert_eq!(backoff.succeed(), 6);
        assert!(backoff.ready(start));
        assert_eq!(backoff.fail(start), Duration::from_millis(250));
        assert_eq!(backoff.failures, 1);
        let mut long = Backoff::new(Duration::from_secs(1), Duration::from_secs(10));
        for _ in 0..100 {
            long.fail(start);
        }
        assert_eq!(long.fail(start), Duration::from_secs(10));
    }
    #[test]
    fn failed_worker_start_keeps_readiness_false_and_backs_off() {
        let ready = AtomicBool::new(true);
        let mut worker = None;
        let mut backoff = Backoff::new(Duration::from_secs(60), Duration::from_secs(60));
        // The test harness rejects the worker arguments, so the start fails.
        restart(
            &mut worker,
            &mut backoff,
            "/nonexistent-city",
            Duration::from_secs(5),
            &ready,
            &ResponseBudget {
                budget: Arc::default(),
                limit: usize::MAX,
            },
            1,
        );
        assert!(worker.is_none());
        assert!(!ready.load(Ordering::Acquire));
        assert_eq!(backoff.failures, 1);
        // A second call inside the backoff window does not spawn again.
        ready.store(true, Ordering::Release);
        restart(
            &mut worker,
            &mut backoff,
            "/nonexistent-city",
            Duration::from_secs(5),
            &ready,
            &ResponseBudget {
                budget: Arc::default(),
                limit: usize::MAX,
            },
            1,
        );
        assert_eq!(backoff.failures, 1);
        assert!(!ready.load(Ordering::Acquire));
    }
    #[test]
    fn byte_budget_rejects_overflow_and_reclaims_every_lease() {
        let budget = Arc::new(ByteBudget::default());
        let first = budget.reserve(4, 10).unwrap();
        let second = budget.reserve(6, 10).unwrap();
        assert!(budget.reserve(1, 10).is_none());
        assert!(budget.reserve(usize::MAX, usize::MAX).is_none());
        drop(first);
        assert!(budget.reserve(5, 10).is_none());
        drop(second);
        assert_eq!(budget.0.load(Ordering::Acquire), 0);
        assert!(budget.reserve(10, 10).is_some());
    }
}
