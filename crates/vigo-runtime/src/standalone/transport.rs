use super::{Result, capabilities, collection::Runtime, fail, print_out};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env, fs,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::Path,
    sync::{Arc, OnceLock, mpsc},
    time::Duration,
};

/// Without a request for this long, there is time for other work.
const IDLE: Duration = Duration::from_millis(20);
/// How long a stream waits for its next request before it frees its street
/// search scratch; `VIGO_IDLE_RELEASE_MS=0` keeps it.
fn idle_release_after() -> Result<Option<Duration>> {
    let milliseconds = match env::var("VIGO_IDLE_RELEASE_MS") {
        Ok(value) => value
            .trim()
            .parse::<u64>()
            .map_err(|_| "VIGO_IDLE_RELEASE_MS must be a nonnegative integer")?,
        Err(env::VarError::NotPresent) => 30_000,
        Err(error) => return Err(error.into()),
    };
    Ok((milliseconds > 0).then(|| Duration::from_millis(milliseconds)))
}

/// The modes a long-lived `stream` or worker prepares when it opens a City:
/// `VIGO_PREPARE` is `all` (the default), `none`, or a comma-separated list.
fn prepare_on_open() -> Result<Vec<&'static str>> {
    const MODES: [&str; 4] = ["transit", "walk", "drive", "bike"];
    let value = match env::var("VIGO_PREPARE") {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => return Ok(MODES.to_vec()),
        Err(error) => return Err(error.into()),
    };
    match value.trim() {
        "all" => return Ok(MODES.to_vec()),
        "none" => return Ok(vec![]),
        _ => {}
    }
    let mut modes = vec![];
    for part in value.split(',').map(str::trim) {
        let Some(&mode) = MODES.iter().find(|mode| **mode == part) else {
            return fail(
                "VIGO_PREPARE must be all, none, or a comma-separated list of transit, walk, drive and bike",
            );
        };
        if !modes.contains(&mode) {
            modes.push(mode);
        }
    }
    Ok(modes)
}

const HELP: &str = "VIGO — standalone Rust City compiler, routing and isochrones

  vigo build --gtfs feed.zip --osm region.osm.pbf --output ./city
  vigo build-scenarios --spec scenarios.source.json --output ./scenario-set
  vigo serve --city ./city --host 0.0.0.0 --port 8080 [--workers N]
  vigo serve --city ./city --ndw-poll ndw.json
  vigo health --port 8080
  vigo route --city ./city --request route.json
  vigo matrix --city ./city --request matrix.json
  vigo reach --city ./city --request reach.json
  vigo compare --city ./city --request comparison.json
  vigo stream --city ./city < requests.ndjson
  vigo stream --city ./project/.vigo --routing-store current.sqlite < requests.ndjson
  vigo serve --city ./scenario-set --port 8080
  vigo route --city ./scenario-set --scenario no-build --request route.json
  vigo info --city ./city
  vigo capabilities
  vigo traffic-import --city ./city --configuration sites.xml.gz --measurements measurements.xml.gz --output traffic.json
  vigo native --city ./city --request kernel-query.json

Use --format text|json (automatic terminal view by default).
Route, Matrix and Reach also accept --format analysis for analytical JSON.
Use --request - for stdin; --output FILE saves JSON; --pretty indents JSON.
Stream: --stream-output public|detailed|analysis (default: public; detailed is an internal ABI)
Output: --diagnostics none|summary|profile|trace (default: none)
        --include-geometry --include-limitations
Common flags: --service-date YYYY-MM-DD --time HH:MM --mode transit|walk|drive
--from lon,lat|stop:ID --to lon,lat|stop:ID --max-walk KM --arrive-by

HTTP: GET /healthz, /readyz, /v1/capabilities, /v1/info
      POST /v1/route, /v1/matrix, /v1/reach, /v1/compare, /v1/native
Set VIGO_API_TOKEN for bearer authentication. Non-loopback binds require it.
VIGO_CITY and PORT supply deployment defaults. City files are read-only.
vigo build --help and vigo build-scenarios --help list build options.
Building and routing need no Node runtime or internet connection.
";
pub(crate) fn error(error: impl std::fmt::Display) -> Value {
    crate::presentation::error(&error.to_string())
}
pub fn main() -> i32 {
    super::share_allocator_with_sqlite();
    if let Some(command) = env::args().nth(1).filter(|c| {
        [
            "build",
            "build-scenarios",
            "_build-gtfs-store",
            "_build-street-store",
            "_build-static-topology",
            "_compact-gtfs-store",
            "_repack-gtfs-store",
            "_repack-street-store",
            "_stop-access-roles",
            "_prepare-transfers",
            "_remove-stop-transfers",
            "_refresh-topology",
            "_build-drive-store",
            "_build-walk-store",
            "_backfill-place-names",
            "_compact-street-store",
            "_build-terminal-access",
        ]
        .contains(&c.as_str())
    }) {
        return super::build::main(&command, env::args().skip(2).collect());
    }
    match run() {
        Ok(()) => 0,
        Err(e) => {
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
            {
                return 0;
            }
            eprintln!("{}", error(e));
            2
        }
    }
}
enum RequestLine {
    Bytes(Vec<u8>),
    Parsed(serde_json::Result<Value>),
}

impl RequestLine {
    fn pinned_route(&self, generation: u64) -> bool {
        matches!(self, Self::Parsed(Ok(q)) if q["kind"] == "route"
            && q["realtimeGeneration"].as_u64() == Some(generation))
    }
}

// A hint can overlap immutable reads but cannot select the actual service.
// The calendar and all request options are checked again during activation.
fn transit_day(kind: &str, q: &Value, mode: Option<&str>, date: Option<&str>) -> Option<String> {
    if !matches!(kind, "route" | "matrix" | "reach" | "isochrone")
        || mode
            .or_else(|| q["mode"].as_str())
            .is_some_and(|m| m != "transit")
        || q.get("sourceScopes").is_some()
        || q.get("scenario").is_some()
    {
        return None;
    }
    if q["departNow"] == true {
        return Some("now".into());
    }
    date.or_else(|| q["serviceDate"].as_str())
        .filter(|s| s.len() == 10)
        .map(str::to_owned)
}

fn run() -> Result<()> {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or("help".into());
    if ["help", "--help", "-h"].contains(&command.as_str()) {
        print_out(HELP)?;
        return Ok(());
    }
    if ["version", "--version", "-V"].contains(&command.as_str()) {
        print_out(&format!(
            "vigo {} (standalone Rust)\n",
            env!("CARGO_PKG_VERSION")
        ))?;
        return Ok(());
    }
    let mut options = HashMap::new();
    while let Some(arg) = args.next() {
        if !arg.starts_with("--") {
            return fail(format!("Unexpected argument {arg}"));
        }
        let raw = &arg[2..];
        let (name, value) = if let Some((k, v)) = raw.split_once('=') {
            (k.to_owned(), v.to_owned())
        } else if [
            "pretty",
            "arrive-by",
            "street-edges",
            "help",
            "include-geometry",
            "include-limitations",
            "wheelchair",
        ]
        .contains(&raw)
        {
            (raw.into(), "true".into())
        } else {
            (
                raw.into(),
                args.next()
                    .ok_or_else(|| format!("Missing value for {arg}"))?,
            )
        };
        if options.insert(name.clone(), value).is_some() {
            return fail(format!("Duplicate option --{name}"));
        }
    }
    if options.contains_key("help") {
        print_out(HELP)?;
        return Ok(());
    }
    if ![
        "traffic-import",
        "capabilities",
        "info",
        "route",
        "matrix",
        "reach",
        "isochrone",
        "compare",
        "native",
        "stream",
        "serve",
        "health",
        "_worker",
    ]
    .contains(&command.as_str())
    {
        return fail(format!("Unknown command {command}"));
    }
    let known = [
        "ndw-poll",
        "realtime-poll",
        "configuration",
        "measurements",
        "ttl-seconds",
        "city",
        "routing-store",
        "scenario",
        "request",
        "output",
        "pretty",
        "format",
        "diagnostics",
        "stream-output",
        "include-geometry",
        "include-limitations",
        "wheelchair",
        "host",
        "port",
        "max-body-bytes",
        "request-timeout-ms",
        "query-timeout-ms",
        "max-connections",
        "max-queue",
        "workers",
        "service-date",
        "time",
        "mode",
        "from",
        "to",
        "max-walk",
        "max-street",
        "max-transfers",
        "alternatives",
        "alternative-ranking",
        "horizon",
        "arrive-by",
        "street-edges",
        "raster-size",
        "cutoffs",
        "radius",
    ];
    for key in options.keys() {
        if !known.contains(&key.as_str()) {
            return fail(format!("Unknown option --{key}"));
        }
        let allowed = match key.as_str() {
            "ndw-poll" | "realtime-poll" => command == "serve",
            "configuration" | "measurements" | "ttl-seconds" => command == "traffic-import",
            "city" => !["capabilities", "health"].contains(&command.as_str()),
            "routing-store" => {
                !["capabilities", "health", "serve", "traffic-import"].contains(&command.as_str())
            }
            "stream-output" => command == "stream",
            "scenario" => [
                "info",
                "route",
                "matrix",
                "reach",
                "isochrone",
                "native",
                "stream",
            ]
            .contains(&command.as_str()),
            "host" | "port" => ["serve", "health"].contains(&command.as_str()),
            "max-body-bytes" | "request-timeout-ms" | "query-timeout-ms" | "max-connections"
            | "max-queue" => command == "serve",
            "workers" => ["serve", "_worker"].contains(&command.as_str()),
            "request" => ["route", "matrix", "reach", "isochrone", "compare", "native"]
                .contains(&command.as_str()),
            "output" | "pretty" | "format" => {
                !["serve", "health", "stream", "_worker"].contains(&command.as_str())
            }
            "service-date" => ["route", "matrix", "reach", "isochrone", "native", "stream"]
                .contains(&command.as_str()),
            "from" | "to" | "arrive-by" => {
                ["route", "reach", "isochrone"].contains(&command.as_str())
                    || key == "arrive-by" && command == "matrix"
            }
            "street-edges" | "raster-size" | "cutoffs" | "radius" => {
                ["reach", "isochrone"].contains(&command.as_str())
            }
            "max-street" | "horizon" => ["route", "matrix"].contains(&command.as_str()),
            "alternatives" | "alternative-ranking" => command == "route",
            _ => ["route", "matrix", "reach", "isochrone", "stream"].contains(&command.as_str()),
        };
        if !allowed {
            return fail(format!("Option --{key} does not apply to {command}"));
        }
    }
    if command == "capabilities" {
        return output(&capabilities(), &options);
    }
    if command == "health" {
        return super::health::run(&options);
    }
    let city_path = options
        .get("city")
        .cloned()
        .or_else(|| env::var("VIGO_CITY").ok())
        .ok_or("--city or VIGO_CITY is required")?;
    if command == "serve" {
        return super::http::serve(&city_path, &options);
    }
    if command == "traffic-import" {
        return output(&super::traffic::import(&city_path, &options)?, &options);
    }
    if command != "stream" && command != "_worker" {
        let store = options.get("routing-store").map(String::as_str);
        let first_day = OnceLock::new();
        let mut request = if let Some(file) = options.get("request") {
            if file == "-" {
                request_json(io::stdin())?
            } else {
                request_json(fs::File::open(file)?)?
            }
        } else {
            json!({})
        };
        apply_flags(&mut request, &options)?;
        if let Some(day) = transit_day(&command, &request, None, None) {
            let _ = first_day.set(day);
        }
        let start = std::time::Instant::now();
        let mut city = Runtime::open_store(&city_path, store, Some(&first_day))?;
        let result = if options.get("format").is_some_and(|f| f == "analysis") {
            request["kind"] = json!(command);
            super::analysis::execute(
                &mut city,
                &command,
                &mut request,
                1,
                start.elapsed().as_secs_f64() * 1000.,
            )?
        } else {
            city.execute_public(&command, &request)?
        };
        output(&result, &options)?;
        // The OS reclaims this one-shot process's City in one pass at exit.
        std::mem::forget(city);
        return Ok(());
    }
    run_stream(&command, &city_path, &options)
}

fn run_stream(command: &str, city_path: &str, options: &HashMap<String, String>) -> Result<()> {
    let store = options.get("routing-store").map(String::as_str);
    let first_day = Arc::new(OnceLock::new());
    // The server's own worker also receives live snapshots on this pipe.
    if let Some(workers) = options.get("workers") {
        crate::resources::share_among(workers.parse()?);
    }
    let line_limit = if command == "_worker" {
        super::http::WORKER_INSTALL_BYTES
    } else {
        8 * 1024 * 1024
    };
    // Requests read but not yet answered; ending input with none
    // outstanding ends the process (see `read_requests`).
    let outstanding = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Let the live stream receive and decode its first publication while
    // opening the City. Keep queued requests as bounded byte buffers.
    let early = command == "stream" && std::env::var_os("VIGO_LIVE_START").is_some();
    #[cfg(target_os = "macos")]
    let interactive =
        early || (command == "stream" && std::env::var_os("VIGO_TRANSIT_START").is_some());
    #[cfg(target_os = "macos")]
    if interactive {
        super::thread_qos(super::ThreadClass::Interactive);
    }
    let opened = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let start_reader = || {
        let ready = opened.clone();
        let mut first = true;
        let day = first_day.clone();
        let mode = options.get("mode").cloned();
        let date = options.get("service-date").cloned();
        read_requests(
            move || {
                #[cfg(target_os = "macos")]
                if interactive {
                    super::thread_qos(super::ThreadClass::Interactive);
                }
                io::stdin().lock()
            },
            line_limit,
            outstanding.clone(),
            move || {
                if ready.load(std::sync::atomic::Ordering::Acquire) {
                    std::process::exit(0)
                }
            },
            move |bytes| {
                // Parse small live requests while the worker installs the
                // preceding observation. Keep large queued bodies bounded.
                let initial = std::mem::take(&mut first);
                if (initial || early)
                    && (bytes.len() <= 8192 || (initial && early && bytes.len() <= line_limit))
                {
                    let parsed = serde_json::from_slice::<Value>(&bytes);
                    if initial
                        && !early
                        && let Ok(q) = &parsed
                        && let Some(hint) = transit_day(
                            q["kind"].as_str().unwrap_or_default(),
                            q,
                            mode.as_deref(),
                            date.as_deref(),
                        )
                    {
                        let _ = day.set(hint);
                    }
                    RequestLine::Parsed(parsed)
                } else {
                    RequestLine::Bytes(bytes)
                }
            },
        )
    };
    let prefetch = (command == "stream").then(start_reader).transpose()?;
    let open_started = std::time::Instant::now();
    let mut city = Runtime::open_store(city_path, store, Some(&first_day))?;
    let mut analysis_open_ms = open_started.elapsed().as_secs_f64() * 1000.;
    opened.store(true, std::sync::atomic::Ordering::Release);
    if command == "_worker" {
        print_out(&format!("{}\n", json!({"ready":true,"info":city.info()})))?;
    }
    let modes = prepare_on_open()?;
    // A busy default stream should spend its cores and memory on the
    // requested network first. Explicit preparation and server workers
    // still start their transit warm-up immediately.
    let automatic = command == "stream" && env::var_os("VIGO_PREPARE").is_none();
    let (now, later): (Vec<_>, Vec<_>) = modes
        .iter()
        .partition(|mode| !automatic && !["bike", "drive"].contains(mode));
    city.prepare_in_background(&now, city_path, store)?;
    let mut deferred = (!later.is_empty()).then_some(later);
    // Streets load on this thread, so only while no request is waiting.
    let mut streets_pending = modes.iter().any(|mode| ["transit", "walk"].contains(mode));
    let stream_output = options
        .get("stream-output")
        .map(String::as_str)
        .unwrap_or("public");
    if !["public", "detailed", "analysis"].contains(&stream_output) {
        return fail("stream-output must be public, detailed or analysis");
    }
    // Bound serialization scratch even for huge matrices. Larger chunks
    // reduce pipe writes without retaining a second complete response.
    let mut stdout = io::BufWriter::with_capacity(64 * 1024, io::stdout().lock());
    // Like the Node stream, number each nonblank request line from one.
    let mut sequence = 0_u64;
    let received = match prefetch {
        Some(reader) => reader,
        None => start_reader()?,
    };
    let idle = idle_release_after()?;
    let mut idle_released = false;
    let mut pending_line = None;
    loop {
        // Behind the last answer, also when the next request already waits:
        // a client that asks without a pause leaves no idle moment.
        city.sort_lines_in_background();
        if streets_pending && pending_line.is_none() {
            match received.recv_timeout(IDLE) {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    streets_pending = false;
                    if let Some(modes) = deferred.take() {
                        city.prepare_in_background(&modes, city_path, store)?;
                    }
                    city.prepare_streets();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(line) => {
                    streets_pending = automatic;
                    pending_line = Some(line);
                }
            }
        }
        if pending_line.is_none() && super::memory_due() {
            match received.recv_timeout(IDLE) {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    super::release_memory_due();
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(line) => pending_line = Some(line),
            }
        }
        let next = if let Some(line) = pending_line.take() {
            Some(line)
        } else {
            if let Some(modes) = deferred.take() {
                city.prepare_in_background(&modes, city_path, store)?;
            }
            // While no request waits, derive the last realtime view again
            // when its snapshot's freshness changes, or warm a newly
            // installed one.
            let refresh = city
                .realtime_refresh_in()
                .map(|seconds| std::time::Duration::from_secs_f64(seconds.min(3600.)));
            let release = idle.filter(|_| !idle_released);
            match (refresh, release) {
                (None, None) => received.recv().ok(),
                (refresh, release) => {
                    let after = match (refresh, release) {
                        (Some(a), Some(b)) => a.min(b),
                        (a, b) => a.or(b).unwrap(),
                    };
                    match received.recv_timeout(after) {
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if refresh.is_some_and(|r| r <= after) {
                                city.refresh_realtime();
                            } else {
                                city.release_idle_memory();
                                idle_released = true;
                            }
                            continue;
                        }
                        line => line.ok(),
                    }
                }
            }
        };
        let Some(bytes) = next else {
            break;
        };
        idle_released = false;
        sequence += 1;
        let value = match bytes? {
            RequestLine::Parsed(parsed) => parsed,
            RequestLine::Bytes(bytes) if bytes.len() > line_limit => {
                return fail(format!("NDJSON line exceeds {} MiB", line_limit >> 20));
            }
            RequestLine::Bytes(bytes) => serde_json::from_slice(&bytes),
        };
        let result = match value {
            Ok(mut q) => {
                if command == "_worker" && q["kind"] == "_realtime_install" {
                    let result = city
                        .install_realtime(&mut q)
                        .map(|()| serde_json::json!({"installed":true}))
                        .unwrap_or_else(error);
                    write_json(&mut stdout, &result, false)?;
                    outstanding.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    continue;
                }
                if command == "stream" && q["kind"] == "realtimeInstall" {
                    let id = q.get("id").cloned();
                    let correction = early && q.get("delta").is_some();
                    let mut result = city.install_live_snapshot(&mut q).unwrap_or_else(error);
                    if result.get("error").is_some()
                        && let Some(id) = id
                    {
                        result["id"] = id;
                    }
                    result["sequence"] = json!(sequence);
                    // Studio pipelines a correction and its pinned OD in
                    // one write. Flush the two replies together only when
                    // that exact OD is already waiting. Never wait for a
                    // second line or delay a failed installation.
                    if correction && result["installed"] == true {
                        pending_line = received.try_recv().ok();
                    }
                    if let Some(Ok(line)) = &pending_line
                        && let Some(generation) = result["generation"].as_u64()
                        && line.pinned_route(generation)
                    {
                        write_compact(&mut stdout, &result)?;
                        stdout.write_all(b"\n")?;
                    } else {
                        write_json(&mut stdout, &result, false)?;
                    }
                    outstanding.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    continue;
                }
                if command == "_worker" && q["kind"] == "_traffic_install" {
                    let result = city
                        .install_traffic(&q["snapshot"])
                        .map(|()| serde_json::json!({"installed":true}))
                        .unwrap_or_else(error);
                    write_json(&mut stdout, &result, false)?;
                    outstanding.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    continue;
                }
                let kind = q["kind"].as_str().unwrap_or("").to_owned();
                let id = q.get("id").cloned();
                // Studio's presentation inputs ride along; the query
                // never sees them, so its fingerprint stays the same.
                let studio = q.as_object_mut().and_then(|fields| fields.remove("studio"));
                let mut journeys = None;
                let mut result = apply_flags(&mut q, options)
                    .and_then(|()| {
                        if stream_output == "analysis" {
                            super::analysis::execute(
                                &mut city,
                                &kind,
                                &mut q,
                                sequence,
                                std::mem::take(&mut analysis_open_ms),
                            )
                        } else if stream_output == "detailed" {
                            city.execute_detailed(&kind, &q)
                        } else {
                            let (result, written) = city.execute_written(&kind, &q)?;
                            journeys = written;
                            Ok(result)
                        }
                    })
                    .unwrap_or_else(error);
                city.retain_realtime_snapshot(&mut q);
                if early && kind == "route" && q.get("realtimeGeneration").is_some() {
                    drop(q);
                } else {
                    crate::defer_drop(q);
                }
                if command == "stream"
                    && stream_output == "detailed"
                    && let Some(Value::String(inputs)) = &studio
                    && result["status"] == "ok"
                    && let Some(presented) = super::studio::present(&result["trace"], inputs)
                {
                    write_presented(&mut stdout, &presented, id.as_ref(), sequence)?;
                    outstanding.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    crate::defer_drop(result);
                    continue;
                }
                if let Some(id) = id {
                    result["id"] = id;
                }
                (result, journeys)
            }
            Err(e) => (error(e), None),
        };
        let (mut result, journeys) = result;
        if command == "stream" {
            result["sequence"] = json!(sequence);
        }
        write_answer(&mut stdout, &result, journeys.as_ref())?;
        outstanding.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        crate::defer_drop(result);
    }
    // The process exits next and returns the City's memory at once.
    std::mem::forget(city);
    Ok(())
}

/// A Route answer as Studio's server sends it on: a header, then Studio's
/// body, `bytes` long, which the server forwards without parsing. The header
/// starts as no Result does, so the server tells the two apart by prefix.
fn write_presented(
    out: &mut impl Write,
    presented: &super::studio::Presented,
    id: Option<&Value>,
    sequence: u64,
) -> io::Result<()> {
    write!(
        out,
        "{{\"presented\":\"vigo.studio.route.v1\",\"sequence\":{sequence},"
    )?;
    if let Some(id) = id {
        out.write_all(b"\"id\":")?;
        write_compact(out, id)?;
        out.write_all(b",")?;
    }
    out.write_all(b"\"connectors\":")?;
    serde_json::to_writer(&mut *out, &presented.connectors).map_err(io::Error::from)?;
    write!(out, ",\"bytes\":{},\"body\":", presented.body.len())?;
    out.write_all(&presented.body)?;
    out.write_all(b"}\n")?;
    out.flush()
}

/// Writes one JSON value and a newline. A response larger than the buffer
/// reaches the pipe through the serializer, so its write error is returned as
/// the underlying `io::Error`: a reader that went away is a broken pipe, which
/// ends the stream quietly, not an unavailable City.
fn write_json(out: &mut impl Write, value: &Value, pretty: bool) -> io::Result<()> {
    if pretty {
        serde_json::to_writer_pretty(&mut *out, value).map_err(io::Error::from)?;
    } else {
        write_compact(out, value)?;
    }
    out.write_all(b"\n")?;
    out.flush()
}

/// Writes one Result, with its journeys in their place if they come beside it.
fn write_answer(
    out: &mut impl Write,
    result: &Value,
    journeys: Option<&crate::presentation::WrittenJourneys>,
) -> io::Result<()> {
    let (Some(journeys), Some(fields)) = (journeys, result.as_object()) else {
        return write_json(out, result, false);
    };
    const KEY: &str = "journeys";
    let mut pending = true;
    let mut separator: &[u8] = b"{";
    for (key, item) in fields {
        if pending && key.as_str() > KEY {
            pending = false;
            out.write_all(separator)?;
            journeys.write(out)?;
            separator = b",";
        }
        out.write_all(separator)?;
        serde_json::to_writer(&mut *out, key).map_err(io::Error::from)?;
        out.write_all(b":")?;
        write_compact(out, item)?;
        separator = b",";
    }
    if pending {
        out.write_all(separator)?;
        journeys.write(out)?;
    }
    out.write_all(b"}\n")?;
    out.flush()
}

/// Compact JSON, byte for byte what `serde_json::to_writer` writes: keys,
/// strings and numbers go through `serde_json` itself. A long array carrying
/// enough work, such as a matrix row of journeys, is serialized on the
/// endpoint pool in order-preserving chunks and written window by window,
/// so a large response neither waits on one thread nor doubles in memory.
fn write_compact(out: &mut impl Write, value: &Value) -> io::Result<()> {
    match value {
        Value::Array(items) => {
            out.write_all(b"[")?;
            if let Some(count) = crate::presentation::values_per_task(items) {
                for (index, items) in items.chunks(WINDOW_TASKS * count).enumerate() {
                    let tasks: Vec<_> = items.chunks(count).collect();
                    let written = crate::map_on_endpoint_pool(&tasks, |items| serialized(items));
                    for (task, bytes) in written.iter().enumerate() {
                        if index + task > 0 {
                            out.write_all(b",")?;
                        }
                        out.write_all(bytes)?;
                    }
                }
            } else {
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.write_all(b",")?;
                    }
                    write_compact(out, item)?;
                }
            }
            out.write_all(b"]")
        }
        Value::Object(fields) => {
            out.write_all(b"{")?;
            for (index, (key, item)) in fields.iter().enumerate() {
                if index > 0 {
                    out.write_all(b",")?;
                }
                serde_json::to_writer(&mut *out, key).map_err(io::Error::from)?;
                out.write_all(b":")?;
                write_compact(out, item)?;
            }
            out.write_all(b"}")
        }
        scalar => serde_json::to_writer(&mut *out, scalar).map_err(io::Error::from),
    }
}

/// Tasks of a long array whose text is held at once.
const WINDOW_TASKS: usize = 16;

/// `items` as comma-separated compact JSON.
fn serialized(items: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            bytes.push(b',');
        }
        serde_json::to_writer(&mut bytes, item).expect("JSON values serialize");
    }
    bytes
}
fn output(value: &Value, options: &HashMap<String, String>) -> Result<()> {
    let format = options.get("format").map(String::as_str).unwrap_or("auto");
    if !["auto", "text", "json"].contains(&format)
        && !(format == "analysis" && value["schema"] == "vigo.analysis.v1")
    {
        return fail("format must be text or json");
    }
    if !options.contains_key("output")
        && (format == "text" || (format == "auto" && io::stdout().is_terminal()))
        && let Some(text) = crate::presentation::text(value)
    {
        print_out(&text)?;
        return Ok(());
    }
    // Large matrices and rasters need only bounded serialization scratch.
    let pretty = enabled(options, "pretty")?;
    if let Some(path) = options.get("output").filter(|p| p.as_str() != "-") {
        let requested = Path::new(path);
        let path = if fs::symlink_metadata(requested).is_ok() {
            fs::canonicalize(requested)?
        } else {
            requested.to_owned()
        };
        let metadata = fs::metadata(&path).ok();
        if metadata.as_ref().is_some_and(|m| !m.is_file()) {
            return fail("Output must be a file");
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let temp = path.with_extension(format!("{}.{stamp}.tmp", std::process::id()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let result = (|file: fs::File| -> Result<()> {
            if let Some(metadata) = metadata {
                file.set_permissions(metadata.permissions())?;
            }
            write_json(
                &mut io::BufWriter::with_capacity(64 * 1024, &file),
                value,
                pretty,
            )?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &path)?;
            Ok(())
        })(file);
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result?;
    } else {
        let mut out = io::BufWriter::with_capacity(64 * 1024, io::stdout().lock());
        write_json(&mut out, value, pretty)?;
    }
    Ok(())
}
fn enabled(options: &HashMap<String, String>, name: &str) -> Result<bool> {
    match options.get(name).map(String::as_str) {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(_) => fail(format!("--{name} expects true or false")),
    }
}
fn request_json(reader: impl Read) -> Result<Value> {
    let mut bytes = Vec::new();
    reader.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 8 * 1024 * 1024 {
        return fail("Request exceeds 8 MiB");
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    Ok(serde_json::from_slice(bytes)?)
}
fn apply_flags(q: &mut Value, o: &HashMap<String, String>) -> Result<()> {
    if !q.is_object() {
        return fail("Request must be a JSON object");
    }
    for (cli, key) in [
        ("scenario", "scenarioId"),
        ("service-date", "serviceDate"),
        ("time", "time"),
        ("mode", "mode"),
        ("diagnostics", "diagnostics"),
        ("alternative-ranking", "alternativeRanking"),
    ] {
        if let Some(v) = o.get(cli) {
            if key == "time" {
                q.as_object_mut().unwrap().remove("timeMinutes");
            }
            q[key] = json!(v);
        }
    }
    for (cli, key) in [
        ("include-geometry", "includeGeometry"),
        ("include-limitations", "includeLimitations"),
        ("wheelchair", "wheelchair"),
    ] {
        if o.contains_key(cli) {
            q[key] = json!(enabled(o, cli)?);
        }
    }
    for (cli, key) in [
        ("max-walk", "maxWalkKm"),
        ("max-street", "maxStreetKm"),
        ("horizon", "horizonMinutes"),
        ("raster-size", "rasterSize"),
        ("radius", "extentRadiusKm"),
        ("max-transfers", "maxTransfers"),
        ("alternatives", "alternatives"),
    ] {
        if let Some(v) = o.get(cli) {
            q[key] = serde_json::from_str(v)?;
        }
    }
    for (cli, key) in [("from", "origin"), ("to", "destination")] {
        if let Some(v) = o.get(cli) {
            q[key] = if let Some(id) = v.strip_prefix("stop:") {
                json!({"stopId":id})
            } else {
                let coords = v
                    .split(',')
                    .map(str::parse::<f64>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                json!({"coordinate":coords})
            };
        }
    }
    if o.contains_key("arrive-by") {
        q["timePreference"] = json!(if enabled(o, "arrive-by")? {
            "arrive_by"
        } else {
            "depart_at"
        });
    }
    if o.contains_key("street-edges") {
        q["includeStreetEdges"] = json!(enabled(o, "street-edges")?);
    }
    if let Some(v) = o.get("cutoffs") {
        q["cutoffsMinutes"] = json!(
            v.split(',')
                .map(str::parse::<f64>)
                .collect::<std::result::Result<Vec<_>, _>>()?
        );
    }
    Ok(())
}

/// Read request lines on their own thread, so a stream waiting for its next
/// request can return idle memory; one line is read ahead at most. Each
/// nonblank line counts as outstanding until the caller answers it. When
/// input ends with nothing outstanding, the parent is gone or finished, so
/// `on_end` runs at once: a stream or server worker whose main thread is busy
/// preparing the City never outlives its parent and keeps its files open.
/// Requests already read are still answered before the stream ends.
fn read_requests<R: io::BufRead, T: Send + 'static>(
    open: impl FnOnce() -> R + Send + 'static,
    line_limit: usize,
    outstanding: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    on_end: impl FnOnce() + Send + 'static,
    mut map: impl FnMut(Vec<u8>) -> T + Send + 'static,
) -> io::Result<mpsc::Receiver<io::Result<T>>> {
    use std::sync::atomic::Ordering;
    let (lines, received) = mpsc::sync_channel::<io::Result<T>>(1);
    std::thread::Builder::new()
        .name("vigo-stream-input".into())
        .spawn(move || {
            let mut reader = open();
            loop {
                let mut bytes = Vec::new();
                match reader
                    .by_ref()
                    .take(line_limit as u64 + 1)
                    .read_until(b'\n', &mut bytes)
                {
                    Ok(0) => {
                        if outstanding.load(Ordering::Acquire) == 0 {
                            on_end();
                        }
                        return;
                    }
                    Ok(_) => {
                        // Blank lines are not requests; they are never
                        // queued, so they cannot hold this thread on a busy
                        // stream and hide the end of input.
                        if bytes.len() <= line_limit && bytes.iter().all(u8::is_ascii_whitespace) {
                            continue;
                        }
                        outstanding.fetch_add(1, Ordering::AcqRel);
                        if lines.send(Ok(map(bytes))).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = lines.send(Err(error));
                        return;
                    }
                }
            }
        })?;
    Ok(received)
}

#[cfg(test)]
mod tests {
    use super::read_requests;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn prefetch_only_hints_the_first_transit_calendar() {
        use super::transit_day;
        use serde_json::json;
        let q = json!({"serviceDate":"2026-12-18"});
        for kind in ["route", "reach", "isochrone", "matrix"] {
            assert_eq!(
                transit_day(kind, &q, None, None).as_deref(),
                Some("2026-12-18")
            );
        }
        for mode in ["bike", "drive", "walk"] {
            assert!(transit_day("route", &q, Some(mode), None).is_none());
        }
        assert!(transit_day("info", &q, None, None).is_none());
        assert!(
            transit_day(
                "route",
                &json!({"serviceDate":"2026-12-18","sourceScopes":["a"]}),
                None,
                None
            )
            .is_none()
        );
        assert_eq!(
            transit_day("route", &q, None, Some("2026-12-19")).as_deref(),
            Some("2026-12-19")
        );
        assert_eq!(
            transit_day("route", &json!({"departNow":true}), None, None).as_deref(),
            Some("now")
        );
    }

    /// Starts the input reader on `input` and reports whether it ended the
    /// stream. Nothing reads the requests it forwards, as when the main
    /// thread is busy preparing the City.
    fn read(
        input: &'static [u8],
        outstanding: &Arc<AtomicUsize>,
    ) -> (bool, mpsc::Receiver<std::io::Result<Vec<u8>>>) {
        let (end, ending) = mpsc::channel();
        let received = read_requests(
            move || input,
            1024,
            outstanding.clone(),
            move || end.send(()).unwrap(),
            std::convert::identity,
        )
        .unwrap();
        (
            ending.recv_timeout(Duration::from_secs(5)).is_ok(),
            received,
        )
    }

    #[test]
    fn closed_input_ends_a_busy_stream_at_once() {
        let outstanding = Arc::new(AtomicUsize::new(0));
        let (closed, _received) = read(b"", &outstanding);
        assert!(
            closed,
            "a parent closing input must end the stream while it prepares"
        );
        let (closed, _received) = read(b"\n  \n", &outstanding);
        assert!(closed, "blank lines are not requests");
    }

    #[test]
    fn requests_read_before_input_closes_are_answered_first() {
        let outstanding = Arc::new(AtomicUsize::new(0));
        let (closed, received) = read(b"{\"kind\":\"route\"}\n", &outstanding);
        assert!(!closed, "an unanswered request keeps the stream open");
        assert_eq!(outstanding.load(Ordering::Acquire), 1);
        assert_eq!(received.recv().unwrap().unwrap(), b"{\"kind\":\"route\"}\n");
        // The main loop then answers, and ends when input is closed.
        assert!(received.recv().is_err());
    }

    #[test]
    fn buffered_json_preserves_pretty_and_compact_output() {
        let result =
            serde_json::json!({"cells": vec![Some(600), None], "label":"a\nb".repeat(25000)});
        for pretty in [false, true] {
            let mut expected = if pretty {
                serde_json::to_vec_pretty(&result)
            } else {
                serde_json::to_vec(&result)
            }
            .unwrap();
            expected.push(b'\n');
            let mut actual = Vec::new();
            super::write_json(&mut std::io::BufWriter::new(&mut actual), &result, pretty).unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn written_journeys_take_their_place_among_the_fields() {
        let end = serde_json::json!({"coordinate":[-77., 38.]});
        let request = serde_json::json!({"origins":[end],"destinations":[end]});
        let raw =
            serde_json::json!({"journeys":[[{"departure":0,"arrival":60,"legs":[]}]],"rides":[]});
        let expected = crate::presentation::format_owned(
            "matrix",
            &request,
            serde_json::json!({"journeys":raw["journeys"]}),
        );
        let (_, written) = crate::presentation::format_written("matrix", &request, raw);
        for mut result in [
            serde_json::json!({}),
            serde_json::json!({"id":1}),
            serde_json::json!({"kind":"matrix"}),
            serde_json::json!({"id":"a\nb","kind":"matrix"}),
        ] {
            let mut actual = Vec::new();
            super::write_answer(&mut actual, &result, written.as_ref()).unwrap();
            result["journeys"] = expected["journeys"].clone();
            assert_eq!(String::from_utf8(actual).unwrap(), format!("{result}\n"));
        }
    }

    #[test]
    fn compact_json_matches_serde_json_for_long_and_nested_arrays() {
        let journey = |i: usize, points: usize| {
            let line: Vec<_> = (0..points)
                .map(|p| [-71.05 - (i + p) as f64 * 1e-7, 42.36])
                .collect();
            serde_json::json!({"legs":[{"type":"walk","coordinates":line,
                "name":format!("Stop \u{1f} \"{i}\"\n\u{e9}"),"distanceMeters":i as f64 * 0.1,"ok":i.is_multiple_of(3)}],
                "transfers":i,"fare":null,"empty":{},"none":[],"edge":[1e-9, -0.0]})
        };
        let mut values = vec![
            serde_json::json!(null),
            serde_json::json!([]),
            serde_json::json!({}),
        ];
        for points in [0, 200] {
            for n in [1_usize, 2, 63, 64, 127, 128, 129, 1000, 3000] {
                let cells: Vec<_> = (0..n)
                    .map(|i| {
                        if i.is_multiple_of(7) {
                            serde_json::Value::Null
                        } else {
                            journey(i, points)
                        }
                    })
                    .collect();
                values.push(serde_json::json!({"journeys":[cells.clone()],"durations":[(0..n).collect::<Vec<_>>()],
                    "rows":cells.iter().map(|c| vec![c.clone()]).collect::<Vec<_>>(),"numbers":(0..n).map(|i| i as f64 / 3.).collect::<Vec<_>>()}));
                values.push(serde_json::Value::Array(cells));
            }
        }
        // The cases cross task and window boundaries.
        const {
            assert!(3000 > 2 * super::WINDOW_TASKS * crate::presentation::RESULTS_PER_TASK);
        }
        for value in values {
            let mut expected = serde_json::to_vec(&value).unwrap();
            expected.push(b'\n');
            let mut actual = Vec::new();
            super::write_json(&mut actual, &value, false).unwrap();
            assert_eq!(
                String::from_utf8(actual).unwrap(),
                String::from_utf8(expected).unwrap()
            );
        }
    }

    #[test]
    fn a_closed_reader_is_a_broken_pipe_for_any_response_size() {
        struct Closed;
        impl std::io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let large = serde_json::json!({"durationsSeconds": vec![600; 100_000]});
        for buffer in [0, 64 * 1024] {
            let mut out = std::io::BufWriter::with_capacity(buffer, Closed);
            for pretty in [false, true] {
                let error = super::write_json(&mut out, &large, pretty).unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            }
        }
    }
}
