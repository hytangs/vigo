//! One optional GTFS-Realtime producer per server. Downloads and protobuf
//! decoding never run in the query worker; each poll publishes one immutable
//! snapshot that every query admitted after it sees in full.
use super::{Result, fail};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Read,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const WIRE_LIMIT: u64 = 32 * 1024 * 1024;
const DECODED_LIMIT: u64 = 128 * 1024 * 1024;
const MAXIMUM_SOURCES: usize = 16;
const MAX_SNAPSHOT_GROWTH: i64 = 8 * 1024 * 1024;
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
fn kind() -> String {
    "feed".into()
}
fn interval() -> u64 {
    30
}
fn timeout() -> u64 {
    10
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Source {
    url: String,
    /// `feed` (trip updates and alerts), `tripUpdates` or `alerts`.
    #[serde(default = "kind")]
    kind: String,
    /// The static feed this source describes, in a City built from several.
    source_scope: Option<String>,
    /// Request headers such as an API key. They are never echoed.
    #[serde(default)]
    headers: BTreeMap<String, String>,
    /// Trip ID prefixes the source gives vehicles that carry no passengers.
    /// Feeds have no field for them; their updates are marked `nonRevenue`.
    #[serde(default)]
    non_revenue_trip_id_prefixes: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    sources: Vec<Source>,
    #[serde(default = "interval")]
    interval_seconds: u64,
    #[serde(default = "timeout")]
    timeout_seconds: u64,
}
fn header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        && !["host", "content-length", "transfer-encoding", "connection"]
            .contains(&name.to_ascii_lowercase().as_str())
}
impl Settings {
    fn read(path: &str) -> Result<Self> {
        let bytes = fs::read(path)?;
        if bytes.len() > 64 * 1024 {
            return fail("GTFS-RT settings exceed 64 KiB");
        }
        let s: Self = serde_json::from_slice(&bytes)?;
        if s.sources.is_empty() || s.sources.len() > MAXIMUM_SOURCES {
            return fail(format!(
                "GTFS-RT settings need 1 to {MAXIMUM_SOURCES} sources"
            ));
        }
        if !(5..=3600).contains(&s.interval_seconds) || !(1..=60).contains(&s.timeout_seconds) {
            return fail("Invalid GTFS-RT interval (5..3600) or timeout (1..60 seconds)");
        }
        let mut urls = HashSet::new();
        for source in &s.sources {
            let uri: ureq::http::Uri = source.url.parse()?;
            let local = uri
                .host()
                .is_some_and(|h| matches!(h, "127.0.0.1" | "[::1]" | "localhost"));
            if source.url.len() > 8192
                || uri.authority().is_none_or(|a| a.as_str().contains('@'))
                || !(uri.scheme_str() == Some("https") || local && uri.scheme_str() == Some("http"))
            {
                return fail(
                    "GTFS-RT URLs require HTTPS (HTTP is allowed only on loopback), without credentials",
                );
            }
            if !urls.insert(&source.url) {
                return fail("Each GTFS-RT URL may appear once");
            }
            if !["feed", "tripUpdates", "alerts"].contains(&source.kind.as_str()) {
                return fail("GTFS-RT source kind must be feed, tripUpdates or alerts");
            }
            if source
                .source_scope
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.len() > 160 || s.chars().any(char::is_control))
            {
                return fail("Invalid GTFS-RT sourceScope");
            }
            if source.headers.len() > 8
                || source.headers.iter().any(|(name, value)| {
                    !header_name(name)
                        || value.len() > 4096
                        || value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
                })
            {
                return fail("GTFS-RT headers must be at most 8 valid name/value pairs");
            }
            if source.non_revenue_trip_id_prefixes.len() > 16
                || source
                    .non_revenue_trip_id_prefixes
                    .iter()
                    .any(|p| p.is_empty() || p.len() > 160 || p.chars().any(char::is_control))
            {
                return fail("GTFS-RT nonRevenueTripIdPrefixes must be at most 16 valid prefixes");
            }
        }
        Ok(s)
    }
}

/// One publication as installed in a query worker.
pub(crate) struct LiveSnapshot {
    pub generation: u64,
    pub id: String,
    pub snapshot: Value,
    // Timetables live in this City only. Client IDs and generation
    // numbers may be reused, but a local publication number never is.
    pub cache_key: u64,
    pub(super) correction: Option<Correction>,
    // Difference in encoded size from the last full install. Smaller
    // replacements return their space to this snapshot.
    growth_bytes: i64,
}

/// Count just the changed rows, without allocating serialized copies.
fn encoded_size(value: &Value) -> serde_json::Result<i64> {
    struct Size(i64);
    impl std::io::Write for Size {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as i64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut size = Size(0);
    serde_json::to_writer(&mut size, value)?;
    Ok(size.0)
}

pub(super) struct Correction {
    pub previous: u64,
    pub indices: Vec<usize>,
    pub old_clock: Option<Value>,
}

impl LiveSnapshot {
    /// An indexed replacement is relative to one acknowledged stream state.
    /// Check the entire batch before borrowing any mutable row.
    pub(super) fn correct(
        &mut self,
        generation: u64,
        id: String,
        delta: &mut Value,
    ) -> Result<usize> {
        if delta["baseId"].as_str() != Some(&self.id)
            || delta["baseGeneration"].as_u64() != Some(self.generation)
            || generation <= self.generation
            || id == self.id
        {
            return fail("Realtime correction requires the installed base and a new identity");
        }
        if delta.as_object().is_none_or(|d| {
            d.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "baseId" | "baseGeneration" | "feedTimestamp" | "rows"
                )
            })
        }) {
            return fail("Invalid realtime correction fields");
        }
        let key = self
            .cache_key
            .checked_add(1)
            .ok_or("Live publication counter exhausted")?;
        let mut growth = self.growth_bytes;
        let updates = self.snapshot["tripUpdates"].as_array().unwrap();
        let count = updates.len();
        let rows = delta["rows"]
            .as_array()
            .filter(|a| a.len() <= 64)
            .ok_or("Expected at most 64 corrected updates")?;
        let mut indices = Vec::with_capacity(rows.len());
        for pair in rows {
            let pair = pair
                .as_array()
                .filter(|p| p.len() == 2)
                .ok_or("Expected [index, trip update]")?;
            let i = pair[0]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&i| i < count)
                .ok_or("Invalid correction index")?;
            if indices.last().is_some_and(|&last| i <= last) {
                return fail("Expected increasing correction indices");
            }
            let before = updates[i].as_object().ok_or("Invalid base update")?;
            let after = pair[1].as_object().ok_or("Invalid corrected update")?;
            // No change in identity, freshness clocks or call budget. This
            // preserves global duplicate and aggregate limit decisions.
            if before.keys().chain(after.keys()).any(|k| {
                !matches!(
                    k.as_str(),
                    "stopTimeUpdates" | "delaySeconds" | "tripDelaySeconds"
                ) && before.get(k) != after.get(k)
            }) || updates[i]["stopTimeUpdates"].as_array().map(Vec::len)
                != pair[1]["stopTimeUpdates"].as_array().map(Vec::len)
            {
                return fail("Structural update requires a full snapshot");
            }
            growth += encoded_size(&pair[1])? - encoded_size(&updates[i])?;
            indices.push(i);
        }
        if let Some(t) = delta.get("feedTimestamp") {
            if t.as_u64().is_none() {
                return fail("Invalid corrected feed clock");
            }
            growth += encoded_size(t)?
                + match self.snapshot.get("feedTimestamp") {
                    Some(old) => -encoded_size(old)?,
                    None => br#","feedTimestamp":"#.len() as i64,
                };
        }
        if growth > MAX_SNAPSHOT_GROWTH {
            return fail("Refresh the full realtime snapshot");
        }
        let old_clock = delta
            .get("feedTimestamp")
            .map(|t| std::mem::replace(&mut self.snapshot["feedTimestamp"], t.clone()));
        for (&i, pair) in indices.iter().zip(delta["rows"].as_array_mut().unwrap()) {
            self.snapshot["tripUpdates"][i] = pair[1].take();
        }
        self.correction = Some(Correction {
            previous: self.cache_key,
            indices,
            old_clock,
        });
        self.cache_key = key;
        self.growth_bytes = growth;
        self.id = id;
        self.generation = generation;
        Ok(count)
    }

    pub(super) fn install(
        current: &mut Option<Arc<Self>>,
        generation: u64,
        id: String,
        snapshot: Value,
    ) -> Result<()> {
        crate::realtime::validate_snapshot(&snapshot)?;
        // Comparing the contents is necessary only on a retry with the same
        // public identity. Normal publications never serialize the feed.
        if let Some(live) = current.as_ref()
            && live.generation == generation
            && live.id == id
            && live.snapshot == snapshot
        {
            crate::defer_drop(snapshot);
            return Ok(());
        }
        let cache_key = current
            .as_ref()
            .map_or(Some(1), |live| live.cache_key.checked_add(1))
            .ok_or("Live publication counter exhausted")?;
        let next = Arc::new(Self {
            generation,
            id,
            snapshot,
            cache_key,
            correction: None,
            growth_bytes: 0,
        });
        if let Some(previous) = current.replace(next).and_then(Arc::into_inner) {
            crate::defer_drop(previous.snapshot);
        }
        Ok(())
    }
}

/// One published live state. Queries name it by `id`; `generation` orders
/// publications for installation in the query worker.
#[derive(Clone)]
pub(crate) struct Publication {
    pub generation: u64,
    pub id: String,
    pub snapshot: Arc<Value>,
}

#[derive(Default)]
struct SourceState {
    trip_updates: Vec<Value>,
    alerts: Vec<Value>,
    feed_timestamp: Option<u64>,
    counts: Value,
    last_success: Option<i64>,
    error: Option<String>,
}

struct Status {
    publication: Option<Publication>,
    generation: u64,
    sources: Vec<SourceState>,
    attempts: u64,
    failures: u32,
    last_attempt: Option<i64>,
    next_attempt: Option<i64>,
    poll_ms: Option<f64>,
}

impl Status {
    /// Rebuilds the published snapshot from every source's latest good read.
    /// A failed source keeps its previous records; their own timestamps make
    /// routing treat them as stale once they age out.
    fn publish(&mut self, settings: &Settings) -> Result<()> {
        let mut trip_updates = vec![];
        let mut alerts = vec![];
        let mut feeds = vec![];
        let mut timestamps = vec![];
        for (index, (source, state)) in settings.sources.iter().zip(&self.sources).enumerate() {
            if let Some(timestamp) = state.feed_timestamp {
                timestamps.push(timestamp);
            }
            let stamp = |record: &Value| {
                let mut record = record.clone();
                if let Some(scope) = &source.source_scope {
                    record["sourceScope"] = json!(scope);
                }
                if let Some(timestamp) = state.feed_timestamp {
                    record["sourceFeedTimestamp"] = json!(timestamp);
                }
                record
            };
            trip_updates.extend(state.trip_updates.iter().map(|update| {
                let mut record = stamp(update);
                if crate::realtime::trip_id(update).is_some_and(|id| {
                    source
                        .non_revenue_trip_id_prefixes
                        .iter()
                        .any(|prefix| id.starts_with(prefix.as_str()))
                }) {
                    record["nonRevenue"] = json!(true);
                }
                record
            }));
            alerts.extend(state.alerts.iter().map(stamp));
            feeds.push(
                json!({"index":index,"kind":source.kind,"sourceScope":source.source_scope,
                "feedTimestamp":state.feed_timestamp,"failed":state.error.is_some()}),
            );
        }
        if trip_updates.len() > vigo_gtfs::realtime::MAXIMUM_ENTITIES {
            return fail("GTFS-RT sources together exceed 100000 trip updates");
        }
        let failed = self.sources.iter().filter(|s| s.error.is_some()).count();
        let received = self.sources.iter().any(|s| s.last_success.is_some());
        let mut snapshot = json!({"incrementality":"FULL_DATASET","tripUpdates":trip_updates,
            "alerts":alerts,"failedFeeds":failed,"feeds":feeds,
            "inputCoverage":{"received":received,"complete":received && failed == 0}});
        if let Some(&oldest) = timestamps.iter().min() {
            snapshot["feedTimestamp"] = json!(oldest);
        }
        let digest = Sha256::digest(serde_json::to_vec(&snapshot)?);
        let id = format!("live-{:x}", digest)[..21].to_owned();
        if self.publication.as_ref().is_none_or(|p| p.id != id) {
            self.generation += 1;
            self.publication = Some(Publication {
                generation: self.generation,
                id,
                snapshot: Arc::new(snapshot),
            });
        }
        Ok(())
    }

    fn view(&self, settings: &Settings) -> Value {
        let clock = now() / 1000;
        let sources: Vec<_> = settings
            .sources
            .iter()
            .zip(&self.sources)
            .enumerate()
            .map(|(index, (source, state))| {
                json!({"index":index,"kind":source.kind,"sourceScope":source.source_scope,
                    "status":if state.error.is_some() { "failed" } else if state.last_success.is_some() { "ok" } else { "pending" },
                    "feedTimestamp":state.feed_timestamp,
                    "ageSeconds":state.feed_timestamp.map(|t| clock - t as i64),
                    "lastSuccessAtMs":state.last_success,"entities":state.counts,"lastError":state.error})
            })
            .collect();
        let snapshot = self.publication.as_ref().map(|p| &p.snapshot);
        let oldest = snapshot.and_then(|s| s["feedTimestamp"].as_i64());
        // Matches the routing freshness bound for feed timestamps.
        let status = match oldest {
            None => "unavailable_fallback",
            Some(t) if clock - t > 180 => "stale_fallback",
            _ => "fresh",
        };
        json!({"enabled":true,"status":status,"generation":self.publication.as_ref().map(|p| p.generation),
            "snapshotId":self.publication.as_ref().map(|p| &p.id),
            "tripUpdates":snapshot.map(|s| s["tripUpdates"].as_array().map_or(0, Vec::len)),
            "alerts":snapshot.map(|s| s["alerts"].as_array().map_or(0, Vec::len)),
            "intervalSeconds":settings.interval_seconds,"attempts":self.attempts,
            "consecutiveFailures":self.failures,"lastAttemptAtMs":self.last_attempt,
            "nextAttemptAtMs":self.next_attempt,"pollMs":self.poll_ms,"sources":sources})
    }
}

pub(crate) struct Poller {
    settings: Arc<Settings>,
    state: Arc<Mutex<Status>>,
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Drop for Poller {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Poller {
    pub fn start(city: &str, options: &HashMap<String, String>) -> Result<Option<Self>> {
        let Some(path) = options.get("realtime-poll") else {
            return Ok(None);
        };
        if Path::new(city).join("scenarios.json").exists() {
            return fail("GTFS-RT polling currently requires a single City");
        }
        let settings = Arc::new(Settings::read(path)?);
        let state = Arc::new(Mutex::new(Status {
            publication: None,
            generation: 0,
            sources: settings
                .sources
                .iter()
                .map(|_| SourceState::default())
                .collect(),
            attempts: 0,
            failures: 0,
            last_attempt: None,
            next_attempt: None,
            poll_ms: None,
        }));
        let (shared, polled) = (state.clone(), settings.clone());
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("vigo-gtfs-rt".into())
            .spawn(move || {
                let agent = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(polled.timeout_seconds)))
                    .max_redirects(0)
                    .build()
                    .new_agent();
                loop {
                    let started = Instant::now();
                    shared.lock().unwrap().last_attempt = Some(now());
                    let reads: Vec<_> = polled.sources.iter().map(|s| read(&agent, s)).collect();
                    let delay = {
                        let mut state = shared.lock().unwrap();
                        state.attempts += 1;
                        let mut any = false;
                        for (source, read) in state.sources.iter_mut().zip(reads) {
                            match read {
                                Ok(read) => {
                                    *source = SourceState {
                                        last_success: Some(now()),
                                        error: None,
                                        ..read
                                    };
                                    any = true;
                                }
                                Err(error) => {
                                    source.error =
                                        Some(error.to_string().chars().take(256).collect());
                                }
                            }
                        }
                        if let Err(error) = state.publish(&polled) {
                            for source in &mut state.sources {
                                source.error.get_or_insert_with(|| error.to_string());
                            }
                            any = false;
                        }
                        state.failures = if any {
                            0
                        } else {
                            state.failures.saturating_add(1)
                        };
                        state.poll_ms = Some(started.elapsed().as_secs_f64() * 1000.);
                        let delay = polled
                            .interval_seconds
                            .saturating_mul(1u64 << state.failures.min(5))
                            .min(3600);
                        state.next_attempt = Some(now() + delay as i64 * 1000);
                        Duration::from_secs(delay)
                    };
                    if stopped.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout) {
                        break;
                    }
                }
            })?;
        Ok(Some(Self {
            settings,
            state,
            stop,
            thread: Some(thread),
        }))
    }
    pub fn publication(&self) -> Option<Publication> {
        self.state.lock().unwrap().publication.clone()
    }
    pub fn status(&self) -> Value {
        self.state.lock().unwrap().view(&self.settings)
    }
}

fn read(agent: &ureq::Agent, source: &Source) -> Result<SourceState> {
    // Do not echo URLs, query strings, headers or response bodies into status.
    let mut request = agent
        .get(&source.url)
        .header("Accept", "application/x-protobuf, application/octet-stream")
        .header("Accept-Encoding", "identity");
    for (name, value) in &source.headers {
        request = request.header(name, value);
    }
    let mut response = request
        .call()
        .map_err(|_| "GTFS-RT HTTP request failed (transport, timeout or status)")?;
    if response.status().as_u16() != 200 {
        return fail("GTFS-RT endpoint did not return HTTP 200");
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(WIRE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "GTFS-RT download failed or timed out")?;
    if bytes.len() as u64 > WIRE_LIMIT {
        return fail("GTFS-RT download exceeds 32 MiB");
    }
    // Some publishers serve gzip files without a Content-Encoding header.
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decoded = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes.as_slice())
            .take(DECODED_LIMIT + 1)
            .read_to_end(&mut decoded)
            .map_err(|_| "GTFS-RT gzip body is invalid")?;
        if decoded.len() as u64 > DECODED_LIMIT {
            return fail("GTFS-RT feed exceeds 128 MiB when decompressed");
        }
        bytes = decoded;
    }
    let feed = vigo_gtfs::realtime::decode(&bytes)?;
    let trips = source.kind != "alerts";
    let alerts = source.kind != "tripUpdates";
    Ok(SourceState {
        trip_updates: if trips {
            feed.trip_updates.iter().map(|u| u.record()).collect()
        } else {
            vec![]
        },
        alerts: if alerts {
            feed.alerts.iter().map(|a| a.record()).collect()
        } else {
            vec![]
        },
        feed_timestamp: feed.header.timestamp.filter(|&t| t > 0),
        counts: feed.counts(),
        ..SourceState::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn correction_budget_tracks_the_installed_snapshot() {
        let mut current = None;
        let initial = json!({"tripUpdates":[{"tripId":"T","delaySeconds":1}]});
        let bytes = encoded_size(&initial).unwrap();
        LiveSnapshot::install(&mut current, 1, "a".into(), initial).unwrap();
        let live = Arc::get_mut(current.as_mut().unwrap()).unwrap();
        for n in 2..102 {
            let delay = if n % 2 == 0 { -125 } else { 2 };
            let mut delta = json!({"baseId":live.id, "baseGeneration":n-1,
                "rows":[[0,{"tripId":"T","delaySeconds":delay}]],"feedTimestamp":n});
            live.correct(n, n.to_string(), &mut delta).unwrap();
            assert_eq!(
                live.growth_bytes,
                encoded_size(&live.snapshot).unwrap() - bytes
            );
        }

        // At the boundary a same-size replacement still fits. Reject a
        // larger batch before changing either its clock or any installed row.
        live.growth_bytes = MAX_SNAPSHOT_GROWTH;
        let mut delta = json!({"baseId":"101", "baseGeneration":101,
            "rows":[[0,{"tripId":"T","delaySeconds":3}]],"feedTimestamp":1000});
        let before = live.snapshot.clone();
        assert!(live.correct(102, "b".into(), &mut delta).is_err());
        assert_eq!(live.snapshot, before);
        assert_eq!(live.generation, 101);
        assert_eq!(live.growth_bytes, MAX_SNAPSHOT_GROWTH);
        delta["feedTimestamp"] = json!(102);
        live.correct(102, "b".into(), &mut delta).unwrap();
        assert_eq!(live.growth_bytes, MAX_SNAPSHOT_GROWTH);
    }

    #[test]
    fn install_distinguishes_retries_changes_and_reverts() {
        let mut current = None;
        let updates = json!({"tripUpdates":[{"tripId":"T","delaySeconds":90}]});
        let canceled = json!({"tripUpdates":[{"tripId":"T","scheduleRelationship":"CANCELED"}]});
        let mut install = |snapshot| {
            LiveSnapshot::install(&mut current, 7, "same".into(), snapshot).unwrap();
            current.as_ref().unwrap().cache_key
        };
        let first = install(updates.clone());
        assert_eq!(install(updates.clone()), first);
        let replacement = install(canceled);
        assert_ne!(replacement, first);
        let reverted = install(updates.clone());
        assert_ne!(reverted, first);
        assert_ne!(reverted, replacement);
        assert!(LiveSnapshot::install(&mut current, 8, "bad".into(), json!({})).is_err());
        let retained = current.unwrap();
        assert_eq!(retained.cache_key, reverted);
        assert_eq!(retained.snapshot, updates);
    }

    fn settings(text: &str) -> Result<Settings> {
        let path = std::env::temp_dir().join(format!(
            "vigo-gtfs-rt-settings-{}-{}.json",
            std::process::id(),
            Sha256::digest(text.as_bytes())[0]
        ));
        fs::write(&path, text).unwrap();
        let result = Settings::read(path.to_str().unwrap());
        fs::remove_file(path).unwrap();
        result
    }
    #[test]
    fn settings_require_safe_sources() {
        assert!(settings(r#"{"sources":[{"url":"https://example.test/trips.pb","sourceScope":"mbta","headers":{"x-api-key":"k"}}]}"#).is_ok());
        assert!(settings(r#"{"sources":[{"url":"http://127.0.0.1:9/trips.pb","kind":"alerts"}],"intervalSeconds":5}"#).is_ok());
        for bad in [
            r#"{"sources":[]}"#,
            r#"{"sources":[{"url":"http://example.test/trips.pb"}]}"#,
            r#"{"sources":[{"url":"https://user:secret@example.test/trips.pb"}]}"#,
            r#"{"sources":[{"url":"https://example.test/a.pb","kind":"vehicles"}]}"#,
            r#"{"sources":[{"url":"https://example.test/a.pb"},{"url":"https://example.test/a.pb"}]}"#,
            r#"{"sources":[{"url":"https://example.test/a.pb","headers":{"Host":"evil"}}]}"#,
            r#"{"sources":[{"url":"https://example.test/a.pb","headers":{"x-key":"a\r\nInjected: 1"}}]}"#,
            r#"{"sources":[{"url":"https://example.test/a.pb"}],"intervalSeconds":1}"#,
            r#"{"sources":[{"url":"https://example.test/a.pb","extra":true}]}"#,
            r#"{"sources":[{"url":"https://example.test/a.pb","nonRevenueTripIdPrefixes":[""]}]}"#,
        ] {
            assert!(settings(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn configured_prefixes_mark_non_revenue_trips() {
        let settings = settings(
            r#"{"sources":[{"url":"https://example.test/a.pb","nonRevenueTripIdPrefixes":["YARD-"]}]}"#,
        )
        .unwrap();
        let mut status = Status {
            publication: None,
            generation: 0,
            sources: vec![SourceState {
                trip_updates: vec![
                    json!({"tripId":"YARD-1","scheduleRelationship":"ADDED"}),
                    json!({"trip":{"tripId":"YARD-2"}}),
                    json!({"tripId":"T-YARD-3"}),
                ],
                last_success: Some(1),
                ..SourceState::default()
            }],
            attempts: 0,
            failures: 0,
            last_attempt: None,
            next_attempt: None,
            poll_ms: None,
        };
        status.publish(&settings).unwrap();
        let snapshot = &status.publication.unwrap().snapshot;
        let marked: Vec<_> = (0..3)
            .map(|i| snapshot["tripUpdates"][i]["nonRevenue"] == true)
            .collect();
        assert_eq!(marked, [true, true, false]);
    }
    #[test]
    fn publication_changes_only_with_content_and_keeps_failed_sources() {
        let settings = settings(
            r#"{"sources":[{"url":"https://example.test/a.pb","sourceScope":"a"},{"url":"https://example.test/b.pb","kind":"alerts"}]}"#,
        )
        .unwrap();
        let mut status = Status {
            publication: None,
            generation: 0,
            sources: vec![SourceState::default(), SourceState::default()],
            attempts: 0,
            failures: 0,
            last_attempt: None,
            next_attempt: None,
            poll_ms: None,
        };
        status.sources[0] = SourceState {
            trip_updates: vec![json!({"tripId":"T1","delaySeconds":60})],
            feed_timestamp: Some(1_000),
            last_success: Some(1),
            ..SourceState::default()
        };
        status.publish(&settings).unwrap();
        let first = status.publication.clone().unwrap();
        assert_eq!(first.generation, 1);
        assert_eq!(first.snapshot["tripUpdates"][0]["sourceScope"], "a");
        assert_eq!(
            first.snapshot["tripUpdates"][0]["sourceFeedTimestamp"],
            1_000
        );
        status.publish(&settings).unwrap();
        assert_eq!(status.publication.as_ref().unwrap().generation, 1);
        // A failed read keeps the last good records and marks the gap.
        status.sources[0].error = Some("timeout".into());
        status.publish(&settings).unwrap();
        let failed = status.publication.clone().unwrap();
        assert_eq!(failed.generation, 2);
        assert_eq!(failed.snapshot["tripUpdates"].as_array().unwrap().len(), 1);
        assert_eq!(failed.snapshot["failedFeeds"], 1);
        assert_eq!(failed.snapshot["inputCoverage"]["complete"], false);
        assert!(
            status
                .view(&settings)
                .to_string()
                .find("example.test")
                .is_none()
        );
    }
}
