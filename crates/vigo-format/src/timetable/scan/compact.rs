//! Reads a compact store (see `departures`) straight into memory. It keeps
//! patterns and profiles apart as this module does, so nothing is searched
//! for repeats and only the trips of the wanted calendars are built.
use super::{pages::Value, *};
use crate::departures::seconds;

/// The route and direction of a stored pattern and its calls, whose service
/// is that of the trip.
struct Line {
    route: u32,
    direction: u32,
    steps: std::ops::Range<usize>,
}

fn malformed() -> Error {
    source_error("compact departures are damaged; rebuild the City")
}

/// Reads whole tables of a compact store: from its pages, or through SQLite
/// when they are not as expected.
enum Source<'a> {
    Pages(&'a pages::Whole<'a>),
    Sql(&'a Connection),
}
impl Source<'_> {
    /// Give `each` every row of `table`, in the order of its key. `columns`
    /// are all it has.
    fn rows<const N: usize>(
        &self,
        table: &str,
        columns: &str,
        order: &str,
        mut each: impl FnMut([Value; N]) -> Result<()>,
    ) -> Result<()> {
        use rusqlite::types::ValueRef;
        let db = match self {
            Self::Pages(tables) => return tables.rows(table, &mut each).ok_or_else(malformed),
            Self::Sql(db) => db,
        };
        let mut statement = db
            .prepare(&format!("SELECT {columns} FROM {table} ORDER BY {order}"))
            .map_err(source_error)?;
        let mut rows = statement.query([]).map_err(source_error)?;
        while let Some(row) = rows.next().map_err(source_error)? {
            let mut values = [Value::Null; N];
            for (i, value) in values.iter_mut().enumerate() {
                *value = match row.get_ref(i).map_err(source_error)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(number) => Value::Number(number as f64),
                    ValueRef::Text(text) => Value::Text(text),
                    ValueRef::Real(_) | ValueRef::Blob(_) => return Err(malformed()),
                };
            }
            each(values)?;
        }
        Ok(())
    }
}
fn bytes(value: Value<'_>) -> Result<&[u8]> {
    match value {
        Value::Text(text) => Ok(text),
        _ => Err(malformed()),
    }
}
fn string(value: Value<'_>) -> Result<&str> {
    std::str::from_utf8(bytes(value)?).map_err(source_error)
}
fn number(value: Value) -> Result<f64> {
    match value {
        Value::Number(number) => Ok(number),
        _ => Err(malformed()),
    }
}
/// Patterns, profiles and calls count from one.
fn index(value: Value) -> Result<usize> {
    let number = number(value)?;
    let index = number as u32;
    if index == 0 || f64::from(index) != number {
        return Err(malformed());
    }
    Ok(index as usize - 1)
}

/// None if a trip also has frequency rows, which SQLite then combines.
pub(super) fn read(
    db: &Connection,
    pages: Option<&pages::Whole>,
    has_permissions: bool,
    services: Option<&[String]>,
) -> Result<Option<Tables>> {
    let tables = pages.and_then(|p| trips(&Source::Pages(p), has_permissions, services).ok());
    let tables = match tables {
        Some(tables) => tables,
        None => trips(&Source::Sql(db), has_permissions, services)?,
    };
    templates(db, has_permissions, services, tables)
}

fn trips(source: &Source, has_permissions: bool, services: Option<&[String]>) -> Result<Tables> {
    let mut tables = Tables::default();
    let (lines, steps) = lines(source, has_permissions, &mut tables)?;
    // Each service seen so far and, if it is wanted, its number.
    let mut calendars: Vec<(Box<[u8]>, Option<u32>)> = Vec::new();
    let mut known: Map<Box<[u8]>, usize> = Map::default();
    let mut last = 0;
    let mut patterns: Map<(u32, u32), u32> = Map::default();
    // How many calls the trips of a profile make, once one needs it.
    let mut lengths: Vec<u32> = Vec::new();
    source.rows(
        "connection_trips",
        "trip_id,service_id,pattern,profile,departure",
        "trip_id",
        |[trip, service, line, profile, departure]| {
            let service = bytes(service)?;
            if !calendars
                .get(last)
                .is_some_and(|(name, _)| same(name, service))
            {
                last = match known.get(service) {
                    Some(&calendar) => calendar,
                    None => {
                        let wanted = services
                            .is_none_or(|ids| ids.iter().any(|id| id.as_bytes() == service));
                        let number = if wanted {
                            Some(tables.services.intern(service)?)
                        } else {
                            None
                        };
                        known.insert(service.into(), calendars.len());
                        calendars.push((service.into(), number));
                        calendars.len() - 1
                    }
                };
            }
            let Some(service) = calendars[last].1 else {
                return Ok(());
            };
            let (line, profile) = (index(line)?, index(profile)?);
            let pattern = match patterns.get(&(line as u32, service)) {
                Some(&pattern) => pattern,
                None => {
                    let line_steps = lines.get(line).ok_or_else(malformed)?;
                    let start = tables.steps.len() as u32;
                    let calls = steps[line_steps.steps.clone()].iter();
                    tables.steps.extend(calls.map(|step| Step {
                        route: line_steps.route,
                        direction: line_steps.direction,
                        service,
                        ..*step
                    }));
                    let pattern = tables.patterns.len() as u32;
                    tables.patterns.push(Pattern {
                        start,
                        end: tables.steps.len() as u32,
                        services: [service].into(),
                    });
                    patterns.insert((line as u32, service), pattern);
                    pattern
                }
            };
            let calls = &tables.patterns[pattern as usize];
            let calls = calls.end - calls.start;
            if lengths.len() <= profile {
                lengths.resize(profile + 1, 0);
            }
            // A profile states times for the calls of every trip that uses it.
            if !matches!(lengths[profile], 0) && lengths[profile] != calls {
                return Err(malformed());
            }
            lengths[profile] = calls;
            tables.ids.push_str(string(trip)?);
            tables.trips.push(StoredTrip {
                id_end: tables.ids.len() as u32,
                pattern,
                times: profile as u32,
                base: number(departure)?,
            });
            tables.check()
        },
    )?;
    let starts = profiles(source, &lengths, &mut tables)?;
    for trip in &mut tables.trips {
        trip.times = starts[trip.times as usize];
    }
    tables.check()?;
    Ok(tables)
}

/// Every stored pattern, in stored order, and their calls.
fn lines(
    source: &Source,
    has_permissions: bool,
    tables: &mut Tables,
) -> Result<(Vec<Line>, Vec<Step>)> {
    let mut lines = Vec::new();
    source.rows(
        "connection_patterns",
        "pattern,route_id,direction_id",
        "pattern",
        |[pattern, route, direction]| {
            if index(pattern)? != lines.len() {
                return Err(malformed());
            }
            lines.push(Line {
                route: tables.routes.intern(bytes(route)?)?,
                direction: tables.directions.intern(match direction {
                    Value::Null => &[],
                    direction => bytes(direction)?,
                })?,
                steps: 0..0,
            });
            Ok(())
        },
    )?;
    let mut steps: Vec<Step> = Vec::new();
    source.rows(
        "connection_calls",
        "pattern,stop_sequence,position,from_stop_id,to_stop_id,can_board,can_alight",
        "pattern,stop_sequence",
        |[pattern, sequence, position, from, to, board, alight]| {
            let line = lines.get_mut(index(pattern)?).ok_or_else(malformed)?;
            if line.steps.is_empty() {
                line.steps = steps.len()..steps.len();
            }
            if index(position)? != line.steps.len() {
                return Err(malformed());
            }
            line.steps.end += 1;
            let allowed = |flag| -> Result<bool> {
                Ok(!has_permissions || matches!(flag, Value::Null) || number(flag)? == 1.)
            };
            steps.push(Step {
                route: 0,
                service: 0,
                direction: 0,
                from: tables.stops.intern(bytes(from)?)?,
                to: tables.stops.intern(bytes(to)?)?,
                sequence: number(sequence)?.to_bits(),
                flags: (u8::from(allowed(board)?) * BOARD) | (u8::from(allowed(alight)?) * ALIGHT),
            });
            Ok(())
        },
    )?;
    if lines.iter().any(|line| line.steps.is_empty()) {
        return Err(malformed());
    }
    Ok((lines, steps))
}

/// Append the times of every profile with a length and say where each starts.
fn profiles(source: &Source, lengths: &[u32], tables: &mut Tables) -> Result<Vec<u32>> {
    let total: usize = lengths.iter().map(|&n| n as usize).sum();
    tables.offsets.reserve_exact(total);
    let mut starts = vec![UNKNOWN; lengths.len()];
    source.rows(
        "connection_times",
        "profile,departures,arrivals",
        "profile",
        |[profile, departures, arrivals]| {
            let profile = index(profile)?;
            let Some(&length) = lengths.get(profile).filter(|&&n| n > 0) else {
                return Ok(());
            };
            starts[profile] = tables.offsets.len() as u32;
            let (mut departures, mut arrivals) =
                (seconds(string(departures)?), seconds(string(arrivals)?));
            tables.offsets.extend(
                departures
                    .by_ref()
                    .zip(arrivals.by_ref())
                    .map(|(d, a)| [d, a]),
            );
            if tables.offsets.len() - starts[profile] as usize != length as usize
                || departures.next().is_some()
                || arrivals.next().is_some()
            {
                return Err(malformed());
            }
            Ok(())
        },
    )?;
    let mut profiles = starts.iter().zip(lengths);
    if profiles.any(|(&start, &n)| n > 0 && start == UNKNOWN) {
        return Err(malformed());
    }
    Ok(starts)
}

/// Add the frequency templates, which have rows of their own, in their place
/// among the trips. Few feeds have any.
fn templates(
    db: &Connection,
    has_permissions: bool,
    services: Option<&[String]>,
    mut tables: Tables,
) -> Result<Option<Tables>> {
    if !columns(db)?.contains("UNION") {
        return Ok(Some(tables));
    }
    let mut permissions: Map<String, Map<u64, (bool, bool)>> = Map::default();
    if has_permissions {
        let mut statement = db
            .prepare(
                "SELECT trip_id,stop_sequence,can_board,can_alight FROM connection_permissions
                 WHERE trip_id IN (SELECT trip_id FROM headway_connections)",
            )
            .map_err(source_error)?;
        let mut rows = statement.query([]).map_err(source_error)?;
        while let Some(row) = rows.next().map_err(source_error)? {
            let flag = |i| row.get::<_, f64>(i).map(|v| v == 1.0);
            permissions
                .entry(row.get(0).map_err(source_error)?)
                .or_default()
                .insert(
                    key(row.get(1).map_err(source_error)?),
                    (
                        flag(2).map_err(source_error)?,
                        flag(3).map_err(source_error)?,
                    ),
                );
        }
    }
    let mut builder = Builder::new(&permissions);
    let mut statement = db
        .prepare(
            "SELECT departure,arrival,trip_id,route_id,service_id,direction_id,from_stop_id,to_stop_id,stop_sequence,1
             FROM headway_connections ORDER BY trip_id,stop_sequence",
        )
        .map_err(source_error)?;
    let mut rows = statement.query([]).map_err(source_error)?;
    while let Some(row) = rows.next().map_err(source_error)? {
        let service = row.get_ref(4).map_err(source_error)?;
        let service = service.as_str().map_err(source_error)?;
        if services.is_none_or(|ids| ids.iter().any(|id| id == service)) {
            builder.row(row)?;
        }
    }
    builder.finish_trip()?;
    let more = builder.tables;
    if more.trips.is_empty() {
        return Ok(Some(tables));
    }
    let renumber = |from: &Interner, to: &mut Interner| -> Result<Vec<u32>> {
        from.names.iter().map(|n| to.intern(n.as_bytes())).collect()
    };
    let routes = renumber(&more.routes, &mut tables.routes)?;
    let directions = renumber(&more.directions, &mut tables.directions)?;
    let calendars = renumber(&more.services, &mut tables.services)?;
    let stops = renumber(&more.stops, &mut tables.stops)?;
    let base = (tables.steps.len() as u32, tables.patterns.len() as u32);
    tables.steps.extend(more.steps.iter().map(|s| Step {
        route: routes[s.route as usize],
        service: calendars[s.service as usize],
        direction: directions[s.direction as usize],
        from: stops[s.from as usize],
        to: stops[s.to as usize],
        ..*s
    }));
    tables
        .patterns
        .extend(more.patterns.iter().map(|p| Pattern {
            start: base.0 + p.start,
            end: base.0 + p.end,
            services: p.services.iter().map(|&s| calendars[s as usize]).collect(),
        }));
    let offsets = tables.offsets.len() as u32;
    tables.offsets.extend_from_slice(&more.offsets);
    tables.literal = more.literal;
    // Both lists are in identifier order.
    let (ids, trips) = (
        std::mem::take(&mut tables.ids),
        std::mem::take(&mut tables.trips),
    );
    tables.ids.reserve_exact(ids.len() + more.ids.len());
    tables.trips.reserve_exact(trips.len() + more.trips.len());
    let id = |ids: &'_ str, trips: &[StoredTrip], i: usize| -> std::ops::Range<usize> {
        debug_assert!(trips[i].id_end as usize <= ids.len());
        i.checked_sub(1).map_or(0, |p| trips[p].id_end as usize)..trips[i].id_end as usize
    };
    let (mut a, mut b) = (0, 0);
    while a < trips.len() || b < more.trips.len() {
        let first = (a < trips.len()).then(|| &ids[id(&ids, &trips, a)]);
        let second = (b < more.trips.len()).then(|| &more.ids[id(&more.ids, &more.trips, b)]);
        let template = match (first, second) {
            (Some(first), Some(second)) if first == second => return Ok(None),
            (Some(first), Some(second)) => second < first,
            (first, _) => first.is_none(),
        };
        let (name, trip) = if template {
            let t = &more.trips[b];
            b += 1;
            let literal = t.times & LITERAL != 0;
            (
                second,
                (
                    base.1 + t.pattern,
                    if literal { t.times } else { offsets + t.times },
                    t.base,
                ),
            )
        } else {
            let t = &trips[a];
            a += 1;
            (first, (t.pattern, t.times, t.base))
        };
        tables.ids.push_str(name.expect("a trip is left"));
        tables.trips.push(StoredTrip {
            id_end: tables.ids.len() as u32,
            pattern: trip.0,
            times: trip.1,
            base: trip.2,
        });
    }
    tables.check()?;
    Ok(Some(tables))
}
