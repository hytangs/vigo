//! Stream admitted stop times into a routing store's departures.
//! The caller must close its SQLite handles before transferring ownership here.
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use vigo_format::departures::{self, Call, Writer};
use vigo_route::types::*;

type CompileResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GtfsConnectionInput {
    pub store_path: String,
    pub stop_times_path: String,
    pub excluded_trip_ids: Vec<String>,
    pub cache_kib: u32,
    #[serde(default)]
    pub invalid_time_policy: Option<String>,
}

#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GtfsConnectionResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantined_time_trip_count: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantined_time_trip_samples: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired_time_trip_count: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired_time_trip_samples: Option<Vec<String>>,
    pub connection_count: f64,
    pub bridged_untimed_gap_count: f64,
    pub exact_frequency_expanded_trip_count: f64,
    pub exact_frequency_expanded_connection_count: f64,
}

// Do not invent a new timetable. Identify whole malformed trips before writing
// any of their connections, so a valid prefix cannot remain routable.
fn backward_time_trips(stage: &Connection) -> CompileResult<HashSet<String>> {
    let mut statement = stage.prepare(
        "SELECT trip_id,arrival,departure FROM stop_times ORDER BY trip_id,stop_sequence",
    )?;
    let mut rows = statement.query([])?;
    let mut trip = String::new();
    let mut previous: Option<f64> = None;
    let mut invalid = HashSet::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if id != trip {
            trip = id;
            previous = None;
        }
        let arrival: Option<f64> = row.get(1)?;
        let departure: Option<f64> = row.get(2)?;
        if arrival.zip(departure).is_some_and(|(a, d)| d < a)
            || previous
                .zip(arrival.or(departure))
                .is_some_and(|(p, a)| a < p)
        {
            invalid.insert(trip.clone());
        }
        if let Some(time) = departure.or(arrival) {
            previous = Some(time);
        }
    }
    Ok(invalid)
}

// A bounded cumulative maximum repairs overlapping clocks without advancing
// any event. Validate the whole trip first: never route a repaired prefix of
// a trip that exceeds the bound later. Null times remain null.
fn repair_times(
    arrival: &mut Option<f64>,
    departure: &mut Option<f64>,
    previous: Option<f64>,
) -> bool {
    let mut valid = true;
    let mut floor = previous;
    for value in [arrival, departure] {
        if let Some(raw) = *value {
            let corrected = floor.map_or(raw, |p| raw.max(p));
            valid &= corrected - raw <= 600.0;
            *value = Some(corrected);
            floor = Some(corrected);
        }
    }
    valid
}

fn unrepairable_time_trips(stage: &Connection) -> CompileResult<HashSet<String>> {
    let mut statement = stage.prepare(
        "SELECT trip_id,arrival,departure FROM stop_times ORDER BY trip_id,stop_sequence",
    )?;
    let mut rows = statement.query([])?;
    let mut trip = String::new();
    let mut previous = None;
    let mut invalid = HashSet::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if id != trip {
            trip = id;
            previous = None;
        }
        let mut arrival = row.get(1)?;
        let mut departure = row.get(2)?;
        if !repair_times(&mut arrival, &mut departure, previous) {
            invalid.insert(trip.clone());
        }
        previous = departure.or(arrival).or(previous);
    }
    Ok(invalid)
}

struct StopTime {
    trip_id: String,
    sequence: f64,
    stop_id: String,
    arrival: Option<f64>,
    departure: Option<f64>,
    can_board: bool,
    can_alight: bool,
}
struct Instance {
    trip_id: String,
    offset: f64,
}
struct Trip {
    id: String,
    route: String,
    service: String,
    direction: Option<String>,
    instances: Option<Vec<Instance>>,
    /// The trip's own calls, which each instance makes at its offset.
    calls: Vec<Ride>,
}
/// A ride between two calls. A feed's clocks and sequences are whole.
struct Ride {
    sequence: i64,
    departure: i64,
    arrival: i64,
    from: String,
    to: String,
    permission: Option<(i64, i64)>,
}

// GTFS end_time is exclusive: no departure is invented when service ceases
// or changes headway. Existing Cities keep their stored expanded trips.
fn frequency_instances(db: &Connection, trip: &str, start: f64) -> CompileResult<Vec<Instance>> {
    let mut statement = db.prepare_cached("SELECT start_time,end_time,headway_secs FROM frequencies WHERE trip_id=? AND exact_times=1 ORDER BY start_time,end_time,headway_secs")?;
    let mut rows = statement.query([trip])?;
    let mut instances = Vec::new();
    let mut seen = HashSet::new();
    while let Some(row) = rows.next()? {
        let from: f64 = row.get(0)?;
        let to: f64 = row.get(1)?;
        let headway: f64 = row.get(2)?;
        let count = ((to - from) / headway).ceil();
        if !from.is_finite()
            || !to.is_finite()
            || !headway.is_finite()
            || headway <= 0.0
            || to <= from
            || !count.is_finite()
            || !(1.0..=100_000.0).contains(&count)
        {
            return Err(format!("GTFS exact frequency window for trip {trip} is outside the supported expansion bound.").into());
        }
        for i in 0..count as usize {
            let departure = from + i as f64 * headway;
            let id = format!("{trip}#frequency-{departure}");
            if seen.insert(id.clone()) {
                instances.push(Instance {
                    trip_id: id,
                    offset: departure - start,
                });
            }
        }
    }
    Ok(instances)
}

/// Write a trip once all its calls are read.
fn finish(
    trip: Trip,
    headway: bool,
    writer: &mut Writer,
    insert_headway: &mut rusqlite::Statement,
    result: &mut GtfsConnectionResult,
) -> CompileResult<()> {
    let instances = trip.instances.unwrap_or_default();
    if trip.calls.is_empty() {
        return Ok(());
    }
    let written = (trip.calls.len() * instances.len()) as f64;
    result.connection_count += written;
    if instances.iter().any(|i| i.trip_id != trip.id) {
        result.exact_frequency_expanded_connection_count += written;
    }
    if !headway {
        let calls: Vec<Call> = trip
            .calls
            .iter()
            .map(|c| Call {
                sequence: c.sequence,
                departure: c.departure,
                arrival: c.arrival,
                from: &c.from,
                to: &c.to,
                permission: c.permission,
            })
            .collect();
        let shared = departures::Trip {
            route: &trip.route,
            service: &trip.service,
            direction: trip.direction.as_deref(),
        };
        let shifted = instances
            .iter()
            .map(|i| (i.trip_id.as_str(), i.offset as i64));
        writer.trips(shared, &calls, shifted)?;
        return Ok(());
    }
    for instance in &instances {
        for call in &trip.calls {
            insert_headway.execute(params![
                call.departure + instance.offset as i64,
                call.arrival + instance.offset as i64,
                instance.trip_id,
                trip.route,
                trip.service,
                trip.direction,
                call.from,
                call.to,
                call.sequence
            ])?;
            if let Some(permission) = call.permission {
                writer.permission(&instance.trip_id, call.sequence, permission)?;
            }
        }
    }
    Ok(())
}

fn compile(
    db: &Connection,
    stage: &Connection,
    excluded: &HashSet<&str>,
    quarantined: &HashSet<String>,
    repair: bool,
) -> CompileResult<GtfsConnectionResult> {
    let known_stops = db
        .prepare("SELECT stop_id FROM stops")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    let mut trip_lookup =
        db.prepare("SELECT route_id,service_id,direction_id FROM trips WHERE trip_id=?")?;
    let mut insert_trip = db.prepare("INSERT OR IGNORE INTO trips VALUES(?,?,?,?)")?;
    let mut shape_lookup = db.prepare("SELECT shape_id FROM trip_shapes WHERE trip_id=?")?;
    let mut insert_shape = db.prepare("INSERT OR IGNORE INTO trip_shapes VALUES(?,?)")?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS trip_origins(trip_id TEXT PRIMARY KEY, source_trip_id TEXT NOT NULL) WITHOUT ROWID")?;
    let mut origin = db.prepare("INSERT OR IGNORE INTO trip_origins VALUES(?,?)")?;
    let mut copy_details = db.prepare(
        "INSERT INTO trip_details SELECT ?,headsign,short_name FROM trip_details WHERE trip_id=?",
    )?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS headway_connections AS SELECT * FROM connections WHERE 0",
    )?;
    let headway_trips: HashMap<String, f64> = db
        .prepare(
            "SELECT trip_id,MIN(start_time) FROM frequencies WHERE exact_times=0 GROUP BY trip_id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut insert_headway =
        db.prepare("INSERT INTO headway_connections VALUES(?,?,?,?,?,?,?,?,?)")?;
    let mut writer = Writer::new(db)?;
    let mut source = stage.prepare("SELECT trip_id,stop_sequence,stop_id,arrival,departure,can_board,can_alight FROM stop_times ORDER BY trip_id,stop_sequence")?;
    let mut rows = source.query([])?;
    let mut previous: Option<StopTime> = None;
    let mut trip: Option<Trip> = None;
    let mut frequency_trip_ids = HashSet::new();
    let mut result = GtfsConnectionResult::default();
    while let Some(row) = rows.next()? {
        let mut row = StopTime {
            trip_id: row.get(0)?,
            sequence: row.get(1)?,
            stop_id: row.get(2)?,
            arrival: row.get(3)?,
            departure: row.get(4)?,
            can_board: row.get::<_, i64>(5)? == 1,
            can_alight: row.get::<_, i64>(6)? == 1,
        };
        if repair && !quarantined.contains(&row.trip_id) {
            let floor = previous
                .as_ref()
                .filter(|p| p.trip_id == row.trip_id)
                .and_then(|p| p.departure.or(p.arrival));
            repair_times(&mut row.arrival, &mut row.departure, floor);
        }
        if !known_stops.contains(&row.stop_id) {
            return Err(format!(
                "Broken GTFS reference stop_times.stop_id -> stops.stop_id: trip {} references {}.",
                if row.trip_id.is_empty() {
                    "(missing)"
                } else {
                    &row.trip_id
                },
                if row.stop_id.is_empty() {
                    "(missing)"
                } else {
                    &row.stop_id
                }
            )
            .into());
        }
        if previous
            .as_ref()
            .is_none_or(|prev| prev.trip_id != row.trip_id)
        {
            if let Some(trip) = trip.take() {
                let headway = headway_trips.contains_key(&trip.id);
                finish(trip, headway, &mut writer, &mut insert_headway, &mut result)?;
            }
            let referenced = trip_lookup
                .query_row([&row.trip_id], |r| {
                    Ok(Trip {
                        id: row.trip_id.clone(),
                        route: r.get(0)?,
                        service: r.get(1)?,
                        direction: r.get(2)?,
                        instances: None,
                        calls: Vec::new(),
                    })
                })
                .optional()?;
            if referenced.is_none() {
                return Err(format!(
                    "Broken GTFS reference stop_times.trip_id -> trips.trip_id: {}.",
                    if row.trip_id.is_empty() {
                        "(missing)"
                    } else {
                        &row.trip_id
                    }
                )
                .into());
            }
            trip = if excluded.contains(row.trip_id.as_str()) || quarantined.contains(&row.trip_id)
            {
                None
            } else {
                referenced
            };
            previous = Some(row);
            continue;
        }
        let prev = previous.as_ref().expect("trip has a previous stop");
        if row.sequence <= prev.sequence {
            return Err(format!(
                "Non-increasing or duplicate GTFS stop_sequence for trip {} at {}.",
                row.trip_id, row.sequence
            )
            .into());
        }
        let departure = prev.departure.or(prev.arrival);
        let arrival = row.arrival.or(row.departure);
        if let (Some(departure), Some(arrival)) = (departure, arrival)
            && arrival < departure
            && !quarantined.contains(&row.trip_id)
        {
            return Err(format!(
                "Non-monotone GTFS trip time for trip {} between stop_sequence {} and {}.",
                row.trip_id, prev.sequence, row.sequence
            )
            .into());
        }
        if let Some(trip) = trip.as_mut() {
            if trip.instances.is_none() {
                // Number(null) is zero in the retained JS compiler.
                let mut instances =
                    frequency_instances(db, &row.trip_id, departure.unwrap_or(0.0))?;
                for instance in &instances {
                    if !frequency_trip_ids.insert(instance.trip_id.clone()) {
                        continue;
                    }
                    insert_trip.execute(params![
                        instance.trip_id,
                        trip.route,
                        trip.service,
                        trip.direction
                    ])?;
                    origin.execute(params![instance.trip_id, row.trip_id])?;
                    copy_details.execute(params![instance.trip_id, row.trip_id])?;
                    let shape: Option<String> = shape_lookup
                        .query_row([&row.trip_id], |r| r.get(0))
                        .optional()?;
                    if let Some(shape) = shape.filter(|s| !s.is_empty()) {
                        insert_shape.execute(params![instance.trip_id, shape])?;
                    }
                    result.exact_frequency_expanded_trip_count += 1.0;
                }
                if instances.is_empty() {
                    instances.push(Instance {
                        trip_id: row.trip_id.clone(),
                        offset: headway_trips
                            .get(&row.trip_id)
                            .map_or(0.0, |start| start - departure.unwrap_or(0.0)),
                    });
                }
                trip.instances = Some(instances);
            }
            if let (Some(departure), Some(arrival)) = (departure, arrival) {
                let restricted = !prev.can_board || !row.can_alight;
                trip.calls.push(Ride {
                    sequence: prev.sequence as i64,
                    departure: departure as i64,
                    arrival: arrival as i64,
                    from: prev.stop_id.clone(),
                    to: row.stop_id.clone(),
                    permission: restricted
                        .then(|| (i64::from(prev.can_board), i64::from(row.can_alight))),
                });
                if row.sequence > prev.sequence + 1.0 {
                    result.bridged_untimed_gap_count += 1.0;
                }
            }
        }
        if row.arrival.is_some() || row.departure.is_some() {
            previous = Some(row);
        }
    }
    if let Some(trip) = trip {
        let headway = headway_trips.contains_key(&trip.id);
        finish(trip, headway, &mut writer, &mut insert_headway, &mut result)?;
    }
    Ok(result)
}

fn compile_files(input: GtfsConnectionInput) -> CompileResult<GtfsConnectionResult> {
    if std::fs::canonicalize(&input.store_path)? == std::fs::canonicalize(&input.stop_times_path)? {
        return Err("GTFS compiler requires distinct routing and stop-time databases.".into());
    }
    if input.cache_kib == 0 || input.cache_kib > 1_048_576 {
        return Err("GTFS compiler cacheKiB must be between 1 and 1048576.".into());
    }
    let mut db = Connection::open_with_flags(
        &input.store_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let stage = Connection::open_with_flags(
        &input.stop_times_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // Roll back this unpublished operator on error. Never create missing inputs.
    db.execute_batch(&format!(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=OFF; PRAGMA cache_size=-{};",
        input.cache_kib
    ))?;
    stage.execute_batch(&format!("PRAGMA cache_size=-{};", input.cache_kib))?;
    let transaction = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let excluded = input.excluded_trip_ids.iter().map(String::as_str).collect();
    let quarantined = match input.invalid_time_policy.as_deref().unwrap_or("reject") {
        "reject" => HashSet::new(),
        "quarantine" => backward_time_trips(&stage)?,
        "repair" => unrepairable_time_trips(&stage)?,
        _ => return Err("invalidTimePolicy must be reject, quarantine or repair".into()),
    };
    let repair = input.invalid_time_policy.as_deref() == Some("repair");
    let mut result = compile(&transaction, &stage, &excluded, &quarantined, repair)?;
    if repair {
        let mut repaired: Vec<_> = backward_time_trips(&stage)?
            .difference(&quarantined)
            .cloned()
            .collect();
        repaired.retain(|id| !excluded.contains(id.as_str()));
        repaired.sort();
        if !repaired.is_empty() {
            result.repaired_time_trip_count = Some(repaired.len() as f64);
            repaired.truncate(32);
            result.repaired_time_trip_samples = Some(repaired);
        }
    }
    if !quarantined.is_empty() {
        result.quarantined_time_trip_count = Some(quarantined.len() as f64);
    }
    let mut samples: Vec<_> = quarantined.into_iter().collect();
    samples.sort();
    samples.truncate(32);
    if !samples.is_empty() {
        result.quarantined_time_trip_samples = Some(samples);
    }
    transaction.commit()?;
    Ok(result)
}
pub fn compile_gtfs_connections(input: GtfsConnectionInput) -> Result<GtfsConnectionResult> {
    compile_files(input)
        .map_err(|error| Error::from_reason(format!("GTFS connection compiler: {error}")))
}
