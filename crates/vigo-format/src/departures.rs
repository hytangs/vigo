//! Compact departures of a routing store.
//!
//! Trips of a timetable repeat each other: a few hundred stop patterns and a
//! few thousand running times make millions of departures. A compact store
//! keeps each pattern and each set of times once, and for every trip only its
//! first departure. `connections` becomes a view that gives the rows of the
//! original table, so anything that reads it with SQL, published engines
//! included, reads the same timetable. `connection_permissions` stays a table;
//! the patterns repeat what it says about their calls.
use rusqlite::{Connection, Result, Row, Statement, params, types::ValueRef};
use std::{cmp::Ordering, collections::HashMap};

/// `position` counts a pattern's calls from one: call `n` leaves and arrives
/// at the `n`-th character of a profile. The permissions are null where
/// `connection_permissions` has no row.
const TABLES: &str = "
    CREATE TABLE connection_patterns(pattern INTEGER PRIMARY KEY, route_id TEXT NOT NULL, direction_id TEXT);
    CREATE TABLE connection_calls(
      pattern INTEGER NOT NULL, stop_sequence INTEGER NOT NULL, position INTEGER NOT NULL,
      from_stop_id TEXT NOT NULL, to_stop_id TEXT NOT NULL, can_board INTEGER, can_alight INTEGER,
      PRIMARY KEY(pattern, stop_sequence)
    ) WITHOUT ROWID;
    CREATE TABLE connection_times(profile INTEGER PRIMARY KEY, departures TEXT NOT NULL, arrivals TEXT NOT NULL);
    CREATE TABLE connection_trips(
      trip_id TEXT PRIMARY KEY, service_id TEXT NOT NULL,
      pattern INTEGER NOT NULL, profile INTEGER NOT NULL, departure INTEGER NOT NULL
    ) WITHOUT ROWID;";
const ORIGINAL_TABLE: &str = "(departure INTEGER NOT NULL, arrival INTEGER NOT NULL, trip_id TEXT NOT NULL, route_id TEXT NOT NULL, service_id TEXT NOT NULL, direction_id TEXT, from_stop_id TEXT NOT NULL, to_stop_id TEXT NOT NULL, stop_sequence INTEGER NOT NULL, PRIMARY KEY(trip_id, stop_sequence)) WITHOUT ROWID";
const DROP_TABLES: &str = "
    DROP TABLE IF EXISTS connection_patterns; DROP TABLE IF EXISTS connection_calls;
    DROP TABLE IF EXISTS connection_times; DROP TABLE IF EXISTS connection_trips;";

/// SQL for the seconds in a profile's column at the call `s`.
fn seconds_at(column: &str) -> String {
    let character = format!("unicode(substr(c.{column},s.position,1))");
    format!(
        "{character}-CASE WHEN {character}<{HIGH} THEN 1 ELSE {} END",
        HIGH - LOW
    )
}

/// The rows of the original table. Its order costs no sort: trips come by
/// identifier and each trip's calls by sequence.
fn original_rows() -> String {
    format!(
        "SELECT t.departure+{} AS departure,t.departure+{} AS arrival,t.trip_id,p.route_id,t.service_id,p.direction_id,
             s.from_stop_id,s.to_stop_id,s.stop_sequence
           FROM connection_trips t CROSS JOIN connection_patterns p ON p.pattern=t.pattern
             CROSS JOIN connection_times c ON c.profile=t.profile
             CROSS JOIN connection_calls s ON s.pattern=t.pattern",
        seconds_at("departures"),
        seconds_at("arrivals")
    )
}
fn view() -> String {
    format!(
        "CREATE VIEW connections(departure,arrival,trip_id,route_id,service_id,direction_id,from_stop_id,to_stop_id,stop_sequence) AS
           {};",
        original_rows()
    )
}

/// Seconds after a trip's first departure are one character each: the code
/// points from 1 up to the surrogates, then those from U+10000.
const LOW: u32 = 0xD800 - 1;
const HIGH: u32 = 0x10000;

fn character(seconds: i64) -> Option<char> {
    let seconds = u32::try_from(seconds).ok()?;
    char::from_u32(if seconds < LOW {
        seconds + 1
    } else {
        seconds.checked_add(HIGH - LOW)?
    })
}

/// The seconds after the first departure that `text` stands for.
pub(crate) fn seconds(text: &str) -> impl Iterator<Item = i32> {
    text.chars().map(|c| {
        let c = c as u32;
        if c < HIGH {
            c as i32 - 1
        } else {
            (c - (HIGH - LOW)) as i32
        }
    })
}

/// Whether `sql` creates one of the tables above, exactly.
pub(crate) fn declares(sql: &str) -> bool {
    let words = |text: &str| text.split_ascii_whitespace().collect::<String>();
    let sql = words(sql);
    TABLES.split(';').any(|table| words(table) == sql)
}

/// Whether the store's departures are compact.
pub fn is_compact(db: &Connection) -> Result<bool> {
    compact_in(db, "main")
}

fn compact_in(db: &Connection, schema: &str) -> Result<bool> {
    db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_master WHERE type='view' AND name='connections')
               AND EXISTS(SELECT 1 FROM {schema}.sqlite_master WHERE type='table' AND name='connection_trips')"
        ),
        [],
        |row| row.get(0),
    )
}

fn has_permissions(db: &Connection, schema: &str) -> Result<bool> {
    db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_master WHERE name='connection_permissions')"),
        [],
        |row| row.get(0),
    )
}

fn original_table(db: &Connection) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='connections')",
        [],
        |row| row.get(0),
    )
}

/// Reads single trips of a compact store.
pub struct Trips<'a> {
    trip: Statement<'a>,
    calls: Statement<'a>,
}
/// Where one trip runs and, call by call, when.
pub struct TripTimes {
    pub pattern: i64,
    pub departures: Vec<i64>,
    pub arrivals: Vec<i64>,
}
impl<'a> Trips<'a> {
    /// None for a store of the original layout.
    pub fn open(db: &'a Connection) -> Result<Option<Self>> {
        if !is_compact(db)? {
            return Ok(None);
        }
        Ok(Some(Self {
            trip: db.prepare(
                "SELECT t.pattern,t.departure,c.departures,c.arrivals
                 FROM connection_trips t CROSS JOIN connection_times c ON c.profile=t.profile WHERE t.trip_id=?",
            )?,
            calls: db.prepare(
                "SELECT position,stop_sequence,from_stop_id,to_stop_id FROM connection_calls WHERE pattern=? ORDER BY stop_sequence",
            )?,
        }))
    }
    pub fn times(&mut self, trip: &str) -> Result<Option<TripTimes>> {
        let mut rows = self.trip.query([trip])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let start: i64 = row.get(1)?;
        let clocks = |column| -> Result<Vec<i64>> {
            Ok(seconds(row.get_ref(column)?.as_str()?)
                .map(|s| start + i64::from(s))
                .collect())
        };
        Ok(Some(TripTimes {
            pattern: row.get(0)?,
            departures: clocks(2)?,
            arrivals: clocks(3)?,
        }))
    }
    /// The calls of a pattern in order: position in the times from zero,
    /// sequence, and stops.
    pub fn calls(&mut self, pattern: i64) -> Result<Vec<(usize, i64, String, String)>> {
        self.calls
            .query_map([pattern], |row| {
                let position: u32 = row.get(0)?;
                Ok((
                    position.saturating_sub(1) as usize,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                ))
            })?
            .collect()
    }
}

/// SQL for the first and the last `stop_sequence` of the trip that `trip`
/// names in the enclosing query, null if it has no departures.
pub fn terminal_sequences(db: &Connection, trip: &str) -> Result<[String; 2]> {
    let compact = is_compact(db)?;
    Ok(["MIN", "MAX"].map(|end| {
        if compact {
            format!(
                "(SELECT (SELECT {end}(stop_sequence) FROM connection_calls WHERE pattern=t.pattern)
                   FROM connection_trips t WHERE t.trip_id={trip})"
            )
        } else {
            format!("(SELECT {end}(stop_sequence) FROM connections WHERE trip_id={trip})")
        }
    }))
}

/// Every call of the timetable as a table expression for queries that read all
/// of them. A compact store gives each pattern and profile once: `trips` counts
/// the trips that run it, and their clocks are `departure` and `arrival` after
/// a first departure between `earliest` and `latest`. `trip_id` only tells the
/// runs apart, and `service_id` the parts of one that change service. The
/// permissions are null where nothing restricts them.
pub fn all_calls(db: &Connection) -> Result<String> {
    if !is_compact(db)? {
        // Early stores restrict no calls and lack the table.
        let (permissions, join) = if has_permissions(db, "main")? {
            (
                "p.can_board,p.can_alight",
                "LEFT JOIN connection_permissions p ON p.trip_id=c.trip_id AND p.stop_sequence=c.stop_sequence",
            )
        } else {
            ("NULL AS can_board,NULL AS can_alight", "")
        };
        return Ok(format!(
            "(SELECT c.departure,c.arrival,c.trip_id,c.route_id,c.service_id,c.from_stop_id,c.to_stop_id,c.stop_sequence,
                1 AS trips,0 AS earliest,0 AS latest,{permissions}
              FROM connections c {join})"
        ));
    }
    Ok(format!(
        "(SELECT {} AS departure,{} AS arrival,t.pattern||'/'||t.profile AS trip_id,p.route_id,'' AS service_id,s.from_stop_id,s.to_stop_id,
            s.stop_sequence,t.trips,t.earliest,t.latest,s.can_board,s.can_alight
          FROM (SELECT pattern,profile,COUNT(*) AS trips,MIN(departure) AS earliest,MAX(departure) AS latest
              FROM connection_trips GROUP BY pattern,profile) t
            CROSS JOIN connection_patterns p ON p.pattern=t.pattern
            CROSS JOIN connection_times c ON c.profile=t.profile
            CROSS JOIN connection_calls s ON s.pattern=t.pattern)",
        seconds_at("departures"),
        seconds_at("arrivals")
    ))
}

/// The number of departures.
pub fn count(db: &Connection) -> Result<i64> {
    db.query_row(
        if is_compact(db)? {
            "SELECT COALESCE(SUM(trips*calls),0)
             FROM (SELECT pattern,COUNT(*) AS trips FROM connection_trips GROUP BY pattern) t
             JOIN (SELECT pattern,COUNT(*) AS calls FROM connection_calls GROUP BY pattern) s USING(pattern)"
        } else {
            "SELECT COUNT(*) FROM connections"
        },
        [],
        |row| row.get(0),
    )
}

/// Replace a store's departure table by the compact ones. False, with the
/// store as it was, if it is compact already or holds a row the compact
/// tables cannot give back exactly. The caller owns the file and its
/// transaction; without a journal, a failure leaves an unusable store.
pub fn compact(db: &Connection) -> Result<bool> {
    if !original_table(db)? {
        return Ok(false);
    }
    db.execute_batch(TABLES)?;
    if !Rows::new(db)?.convert("main", "")? {
        db.execute_batch(DROP_TABLES)?;
        return Ok(false);
    }
    db.execute_batch("DROP TABLE connections;")?;
    db.execute_batch(&view())?;
    Ok(true)
}

/// Give a compact store the table of the original layout again, with the
/// same rows. False if it has it already.
pub fn expand(db: &Connection) -> Result<bool> {
    if !is_compact(db)? {
        return Ok(false);
    }
    // The text is that of the published table.
    db.execute_batch(&format!(
        "DROP VIEW connections;
         CREATE TABLE connections{ORIGINAL_TABLE};
         INSERT INTO connections {} ORDER BY t.trip_id,s.stop_sequence;
         {DROP_TABLES}",
        original_rows()
    ))?;
    Ok(true)
}

/// Numbers identifiers in the order they appear.
#[derive(Default)]
struct Names {
    list: Vec<String>,
    index: HashMap<String, u32>,
    last: u32,
}
impl Names {
    fn number(&mut self, name: &str) -> u32 {
        if self.list.get(self.last as usize).is_none_or(|n| n != name) {
            self.last = match self.index.get(name) {
                Some(&number) => number,
                None => {
                    let number = self.list.len() as u32;
                    self.list.push(name.to_owned());
                    self.index.insert(name.to_owned(), number);
                    number
                }
            };
        }
        self.last
    }
}

/// One call of a trip: a `connections` row and, if boarding or alighting is
/// restricted, its `connection_permissions` row.
pub struct Call<'a> {
    pub sequence: i64,
    pub departure: i64,
    pub arrival: i64,
    pub from: &'a str,
    pub to: &'a str,
    pub permission: Option<(i64, i64)>,
}

/// What every call of a trip shares.
#[derive(Clone, Copy)]
pub struct Trip<'a> {
    pub route: &'a str,
    pub service: &'a str,
    pub direction: Option<&'a str>,
}

/// What a permission row says about boarding and alighting.
type Permission = Option<(i64, i64)>;
/// Sequence, stops and permission of one call.
type Step = (i64, u32, u32, Permission);
/// Route, direction and calls.
type Pattern = (u32, Option<u32>, Box<[Step]>);
/// Sequence, departure and arrival, permission, and stops of a call being read.
type ReadCall = ([i64; 3], Permission, String, String);
/// A permission row being read: its trip, sequence and values.
type Restriction = (String, [i64; 3]);

/// Writes the compact tables, each pattern and profile once.
struct Rows<'a> {
    db: &'a Connection,
    names: Names,
    patterns: HashMap<Pattern, i64>,
    /// Departures, a zero character, and arrivals.
    profiles: HashMap<Box<str>, i64>,
    next_pattern: i64,
    pattern: Statement<'a>,
    call: Statement<'a>,
    profile: Statement<'a>,
    trip: Statement<'a>,
    steps: Vec<Step>,
    times: String,
}

impl<'a> Rows<'a> {
    /// Continues after the patterns and profiles the tables hold already.
    fn new(db: &'a Connection) -> Result<Self> {
        let profiles = db
            .prepare("SELECT profile,departures,arrivals FROM connection_times")?
            .query_map([], |row| {
                let (departures, arrivals): (String, String) = (row.get(1)?, row.get(2)?);
                Ok((format!("{departures}\0{arrivals}").into(), row.get(0)?))
            })?
            .collect::<Result<_>>()?;
        Ok(Self {
            db,
            names: Names::default(),
            patterns: HashMap::new(),
            profiles,
            next_pattern: db.query_row(
                "SELECT COALESCE(MAX(pattern),0)+1 FROM connection_patterns",
                [],
                |row| row.get(0),
            )?,
            pattern: db.prepare("INSERT INTO connection_patterns VALUES(?,?,?)")?,
            call: db.prepare("INSERT INTO connection_calls VALUES(?,?,?,?,?,?,?)")?,
            profile: db.prepare("INSERT INTO connection_times VALUES(?,?,?)")?,
            trip: db.prepare("INSERT INTO connection_trips VALUES(?,?,?,?,?)")?,
            steps: Vec::new(),
            times: String::new(),
        })
    }

    /// The numbers of the pattern and profile of these calls, or None if a time
    /// does not fit a profile.
    fn place(&mut self, trip: Trip, calls: &[Call]) -> Result<Option<(i64, i64)>> {
        let start = calls[0].departure;
        self.times.clear();
        for side in [|c: &Call| c.departure, |c: &Call| c.arrival] {
            if !self.times.is_empty() {
                self.times.push('\0');
            }
            for call in calls {
                let Some(c) = side(call).checked_sub(start).and_then(character) else {
                    return Ok(None);
                };
                self.times.push(c);
            }
        }
        let profile = self.profile()?;
        let route = self.names.number(trip.route);
        let direction = trip.direction.map(|d| self.names.number(d));
        self.steps.clear();
        for call in calls {
            let (from, to) = (self.names.number(call.from), self.names.number(call.to));
            self.steps.push((call.sequence, from, to, call.permission));
        }
        let key = (route, direction, self.steps.as_slice().into());
        if let Some(&pattern) = self.patterns.get(&key) {
            return Ok(Some((pattern, profile)));
        }
        let pattern = self.next_pattern;
        self.next_pattern += 1;
        self.pattern
            .execute((pattern, trip.route, trip.direction))?;
        for (i, call) in calls.iter().enumerate() {
            self.call.execute((
                pattern,
                call.sequence,
                i as i64 + 1,
                call.from,
                call.to,
                call.permission.map(|p| p.0),
                call.permission.map(|p| p.1),
            ))?;
        }
        self.patterns.insert(key, pattern);
        Ok(Some((pattern, profile)))
    }

    /// The number of the profile in `times`.
    fn profile(&mut self) -> Result<i64> {
        if let Some(&profile) = self.profiles.get(self.times.as_str()) {
            return Ok(profile);
        }
        let profile = self.profiles.len() as i64 + 1;
        let (departures, arrivals) = self.times.split_once('\0').expect("both sides are written");
        self.profile.execute((profile, departures, arrivals))?;
        self.profiles.insert(self.times.as_str().into(), profile);
        Ok(profile)
    }

    /// Read the original tables of `schema` once, in key order, putting
    /// `prefix` before each identifier. False at the first row the compact
    /// tables could not give back exactly.
    fn convert(&mut self, schema: &str, prefix: &str) -> Result<bool> {
        let db = self.db;
        let scoped = |id: &str| [prefix, id].concat();
        let mut read = db.prepare(&format!(
            "SELECT trip_id,stop_sequence,departure,arrival,route_id,service_id,direction_id,from_stop_id,to_stop_id
             FROM {schema}.connections ORDER BY trip_id,stop_sequence"
        ))?;
        let mut restrictions = db.prepare(&if has_permissions(db, schema)? {
            format!(
                "SELECT trip_id,stop_sequence,can_board,can_alight FROM {schema}.connection_permissions ORDER BY trip_id,stop_sequence"
            )
        } else {
            "SELECT 1 WHERE 0".into()
        })?;
        let mut restrictions = restrictions.query([])?;
        // The next permission row, None at the end, or Err if it is not whole
        // numbers and text.
        let mut advance = || -> Result<std::result::Result<Option<Restriction>, ()>> {
            let Some(row) = restrictions.next()? else {
                return Ok(Ok(None));
            };
            let row = (text(row, 0), whole(row, 1), whole(row, 2), whole(row, 3));
            Ok(match row {
                (Some(trip), Some(s), Some(b), Some(a)) => Ok(Some((trip.to_owned(), [s, b, a]))),
                _ => Err(()),
            })
        };
        let Ok(mut restriction) = advance()? else {
            return Ok(false);
        };
        // The trip being read: its identifiers and its calls.
        let mut trip: Option<[String; 3]> = None;
        let mut direction: Option<String> = None;
        let mut calls: Vec<ReadCall> = Vec::new();
        let mut rows = read.query([])?;
        loop {
            let row = rows.next()?;
            let id = match row {
                Some(row) => match text(row, 0) {
                    Some(id) => Some(id),
                    None => return Ok(false),
                },
                None => None,
            };
            if trip.as_ref().map(|t| t[0].as_str()) != id {
                if let Some([id, route, service]) = &trip {
                    let calls: Vec<Call> = calls
                        .iter()
                        .map(|(numbers, permission, from, to)| Call {
                            sequence: numbers[0],
                            departure: numbers[1],
                            arrival: numbers[2],
                            from,
                            to,
                            permission: *permission,
                        })
                        .collect();
                    let shared = Trip {
                        route: &scoped(route),
                        service,
                        direction: direction.as_deref(),
                    };
                    let Some((pattern, profile)) = self.place(shared, &calls)? else {
                        return Ok(false);
                    };
                    self.trip.execute((
                        scoped(id),
                        scoped(service),
                        pattern,
                        profile,
                        calls[0].departure,
                    ))?;
                }
                calls.clear();
                trip = None;
            }
            let (Some(row), Some(id)) = (row, id) else {
                break;
            };
            let (Some(sequence), Some(departure), Some(arrival)) =
                (whole(row, 1), whole(row, 2), whole(row, 3))
            else {
                return Ok(false);
            };
            let (Some(route), Some(service), Some(from), Some(to)) =
                (text(row, 4), text(row, 5), text(row, 7), text(row, 8))
            else {
                return Ok(false);
            };
            let toward = text(row, 6);
            if toward.is_none() && row.get_ref(6)? != ValueRef::Null {
                return Ok(false);
            }
            match &trip {
                None => {
                    trip = Some([id, route, service].map(str::to_owned));
                    direction = toward.map(str::to_owned);
                }
                Some([_, r, s]) if r == route && s == service && direction.as_deref() == toward => {
                }
                Some(_) => return Ok(false),
            }
            // Both tables come in key order, so one walk pairs them.
            let mut here = None;
            while let Some((owner, [s, b, a])) = &restriction {
                match (owner.as_str(), *s).cmp(&(id, sequence)) {
                    Ordering::Greater => break,
                    Ordering::Equal => here = Some((*b, *a)),
                    // A frequency template's, or of a call that has no times.
                    Ordering::Less => {}
                }
                let Ok(next) = advance()? else {
                    return Ok(false);
                };
                restriction = next;
            }
            calls.push((
                [sequence, departure, arrival],
                here,
                scoped(from),
                scoped(to),
            ));
        }
        Ok(true)
    }

    /// Copy the compact tables of `source`, putting `prefix` before each
    /// identifier.
    fn copy(&mut self, source: &str, prefix: &str) -> Result<()> {
        let db = self.db;
        let first = self.next_pattern - 1;
        let added = db.execute(
            &format!("INSERT INTO connection_patterns SELECT ?1+pattern,?2||route_id,direction_id FROM {source}.connection_patterns ORDER BY pattern"),
            (first, prefix),
        )?;
        self.next_pattern += added as i64;
        db.execute(
            &format!("INSERT INTO connection_calls SELECT ?1+pattern,stop_sequence,position,?2||from_stop_id,?2||to_stop_id,can_board,can_alight FROM {source}.connection_calls ORDER BY pattern,stop_sequence"),
            (first, prefix),
        )?;
        // Feeds repeat each other's times too.
        let mut profiles = HashMap::new();
        let mut read = db
            .prepare(&format!("SELECT profile,departures||char(0)||arrivals FROM {source}.connection_times ORDER BY profile"))?;
        let mut cursor = read.query([])?;
        while let Some(row) = cursor.next()? {
            self.times.clear();
            self.times.push_str(row.get_ref(1)?.as_str()?);
            profiles.insert(row.get::<_, i64>(0)?, self.profile()?);
        }
        let mut read = db
            .prepare(&format!("SELECT ?1||trip_id,?1||service_id,?2+pattern,profile,departure FROM {source}.connection_trips ORDER BY trip_id"))?;
        let mut cursor = read.query((prefix, first))?;
        while let Some(row) = cursor.next()? {
            let profile: i64 = row.get(3)?;
            let profile = profiles
                .get(&profile)
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            self.trip.execute(params![
                row.get_ref(0)?,
                row.get_ref(1)?,
                row.get::<_, i64>(2)?,
                profile,
                row.get::<_, i64>(4)?
            ])?;
        }
        Ok(())
    }
}

/// Writes a feed's trips to a store under construction: compact, or to the
/// original table if a trip of this or an earlier feed needs it.
pub struct Writer<'a> {
    db: &'a Connection,
    layout: Layout<'a>,
    permission: Statement<'a>,
}
enum Layout<'a> {
    Compact(Box<Rows<'a>>),
    Original(Statement<'a>),
}

impl<'a> Writer<'a> {
    pub fn new(db: &'a Connection) -> Result<Self> {
        if original_table(db)?
            && !db.query_row("SELECT EXISTS(SELECT 1 FROM connections)", [], |row| {
                row.get(0)
            })?
        {
            db.execute_batch("DROP TABLE connections;")?;
            db.execute_batch(TABLES)?;
            db.execute_batch(&view())?;
        }
        Ok(Self {
            db,
            layout: if is_compact(db)? {
                Layout::Compact(Box::new(Rows::new(db)?))
            } else {
                Layout::Original(db.prepare(INSERT_ORIGINAL)?)
            },
            permission: db.prepare("INSERT INTO connection_permissions VALUES(?,?,?,?)")?,
        })
    }

    /// Trips that make the same calls, each shifted by its own seconds.
    pub fn trips<'i>(
        &mut self,
        trip: Trip,
        calls: &[Call],
        shifted: impl Iterator<Item = (&'i str, i64)>,
    ) -> Result<()> {
        let Some(first) = calls.first() else {
            return Ok(());
        };
        let mut place = None;
        if let Layout::Compact(rows) = &mut self.layout {
            place = rows.place(trip, calls)?;
            if place.is_none() {
                self.use_original()?;
            }
        }
        for (id, shift) in shifted {
            match &mut self.layout {
                Layout::Compact(rows) => {
                    let (pattern, profile) = place.expect("a compact trip has its place");
                    let departure = first.departure + shift;
                    rows.trip
                        .execute((id, trip.service, pattern, profile, departure))?;
                }
                Layout::Original(insert) => {
                    for call in calls {
                        insert.execute(params![
                            call.departure + shift,
                            call.arrival + shift,
                            id,
                            trip.route,
                            trip.service,
                            trip.direction,
                            call.from,
                            call.to,
                            call.sequence
                        ])?;
                    }
                }
            }
            for call in calls {
                if let Some(permission) = call.permission {
                    self.permission(id, call.sequence, permission)?;
                }
            }
        }
        Ok(())
    }

    /// The permissions of one call. `trips` writes those of its own calls.
    pub fn permission(
        &mut self,
        trip: &str,
        sequence: i64,
        (board, alight): (i64, i64),
    ) -> Result<()> {
        self.permission.execute((trip, sequence, board, alight))?;
        Ok(())
    }

    fn use_original(&mut self) -> Result<()> {
        // The statements on the compact tables end before those are dropped.
        self.layout = Layout::Original(self.db.prepare("SELECT 1")?);
        expand(self.db)?;
        self.layout = Layout::Original(self.db.prepare(INSERT_ORIGINAL)?);
        Ok(())
    }

    /// Copy the departures and permissions of the store attached as `source`,
    /// in either layout, with `prefix` before each identifier.
    pub fn copy(&mut self, source: &str, prefix: &str) -> Result<()> {
        if has_permissions(self.db, source)? {
            self.db.execute(
                &format!(
                    "INSERT INTO connection_permissions SELECT ?1||trip_id,stop_sequence,can_board,can_alight
                     FROM {source}.connection_permissions"
                ),
                [prefix],
            )?;
        }
        if let Layout::Compact(rows) = &mut self.layout {
            if compact_in(self.db, source)? {
                return rows.copy(source, prefix);
            }
            if rows.convert(source, prefix)? {
                return Ok(());
            }
            self.use_original()?;
            self.db.execute(
                "DELETE FROM connections WHERE substr(trip_id,1,length(?1))=?1",
                [prefix],
            )?;
        }
        self.db.execute(
            &format!(
                "INSERT INTO connections SELECT departure,arrival,?1||trip_id,?1||route_id,?1||service_id,direction_id,
                   ?1||from_stop_id,?1||to_stop_id,stop_sequence FROM {source}.connections"
            ),
            [prefix],
        )?;
        Ok(())
    }
}
const INSERT_ORIGINAL: &str = "INSERT INTO connections VALUES(?,?,?,?,?,?,?,?,?)";

fn text<'r>(row: &'r Row, index: usize) -> Option<&'r str> {
    match row.get_ref(index) {
        Ok(ValueRef::Text(bytes)) => std::str::from_utf8(bytes).ok(),
        _ => None,
    }
}
fn whole(row: &Row, index: usize) -> Option<i64> {
    match row.get_ref(index) {
        Ok(ValueRef::Integer(value)) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGINAL: &str = "
        CREATE TABLE connections(departure INTEGER NOT NULL, arrival INTEGER NOT NULL, trip_id TEXT NOT NULL, route_id TEXT NOT NULL, service_id TEXT NOT NULL, direction_id TEXT, from_stop_id TEXT NOT NULL, to_stop_id TEXT NOT NULL, stop_sequence INTEGER NOT NULL, PRIMARY KEY(trip_id, stop_sequence)) WITHOUT ROWID;
        CREATE TABLE connection_permissions(trip_id TEXT NOT NULL, stop_sequence INTEGER NOT NULL, can_board INTEGER NOT NULL, can_alight INTEGER NOT NULL, PRIMARY KEY(trip_id, stop_sequence)) WITHOUT ROWID;
        WITH RECURSIVE t(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM t WHERE n<299), c(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM c WHERE i<7)
          INSERT INTO connections SELECT 20000+n*60+i*(100+n%3), 20050+n*60+i*(100+n%3), printf('t%04d',n), 'r'||(n%2), 'day'||(n%4),
          CASE n%2 WHEN 0 THEN '0' END, 's'||(i+n%2), 's'||(i+n%2+1), i*2+1 FROM t,c;
        INSERT INTO connection_permissions SELECT trip_id,stop_sequence,0,1 FROM connections WHERE stop_sequence=5 AND trip_id>'t0200';
        -- A frequency template has its calls in another table.
        INSERT INTO connection_permissions VALUES('a',3,1,0),('t0100x',1,0,0),('z',9,0,1);";

    type Row = Vec<rusqlite::types::Value>;
    fn rows(db: &Connection, table: &str) -> Vec<Row> {
        let mut read = db
            .prepare(&format!(
                "SELECT * FROM {table} ORDER BY trip_id,stop_sequence"
            ))
            .unwrap();
        let columns = read.column_count();
        read.query_map([], |r| (0..columns).map(|i| r.get(i)).collect())
            .unwrap()
            .collect::<Result<_>>()
            .unwrap()
    }
    fn both(db: &Connection) -> [Vec<Row>; 2] {
        ["connections", "connection_permissions"].map(|table| rows(db, table))
    }

    #[test]
    fn compact_departures_give_back_every_row_and_expand_again() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(ORIGINAL).unwrap();
        // Times on both sides of every change in the characters' encoding.
        for (n, after) in [
            0, 126, 127, 2046, 2047, 55_294, 55_295, 55_296, 65_533, 65_534, 1_000_000,
        ]
        .iter()
        .enumerate()
        {
            db.execute(
                "INSERT INTO connections VALUES(100,?1+100,?2,'r0','day0','0','s0','s1',1),(?1+100,?1+100,?2,'r0','day0','0','s1','s2',2)",
                (after, format!("long{n:02}")),
            )
            .unwrap();
        }
        let original = both(&db);
        assert!(!is_compact(&db).unwrap());
        assert!(compact(&db).unwrap() && is_compact(&db).unwrap());
        assert!(both(&db) == original);
        let count = |table: &str| -> i64 {
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("connection_trips"), 311);
        assert_eq!(
            (
                count("connection_patterns"),
                count("connection_permissions")
            ),
            (5, 102)
        );
        // A trip is found by its key, and its calls are not sorted again.
        let plan: Vec<String> = db
            .prepare("EXPLAIN QUERY PLAN SELECT * FROM connections WHERE trip_id='t0007' ORDER BY stop_sequence")
            .unwrap()
            .query_map([], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().all(|step| step.starts_with("SEARCH")),
            "{plan:?}"
        );
        assert!(!compact(&db).unwrap());
        assert!(expand(&db).unwrap() && !is_compact(&db).unwrap());
        assert!(both(&db) == original && !expand(&db).unwrap());
        assert!(compact(&db).unwrap() && both(&db) == original);
    }

    #[test]
    fn feeds_merge_from_either_layout_and_fall_back_together() {
        for (compacted, unusual) in [(true, false), (false, false), (true, true), (false, true)] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(ORIGINAL).unwrap();
            db.execute_batch("DELETE FROM connections; DELETE FROM connection_permissions; ATTACH ':memory:' AS a; ATTACH ':memory:' AS b;")
                .unwrap();
            let expected = Connection::open_in_memory().unwrap();
            expected.execute_batch(ORIGINAL).unwrap();
            if unusual {
                expected
                    .execute_batch("UPDATE connections SET arrival=20060.5 WHERE trip_id='t0150' AND stop_sequence=1")
                    .unwrap();
            }
            let [connections, permissions] = both(&expected);
            for (schema, compacted) in [("a", true), ("b", compacted)] {
                // Attached stores are written as a store of their own.
                let file = std::env::temp_dir().join(format!(
                    "vigo-departures-{schema}-{}-{compacted}-{unusual}.sqlite",
                    std::process::id()
                ));
                let _ = std::fs::remove_file(&file);
                let store = Connection::open(&file).unwrap();
                store.execute_batch(ORIGINAL).unwrap();
                if unusual && schema == "b" {
                    store
                        .execute_batch("UPDATE connections SET arrival=20060.5 WHERE trip_id='t0150' AND stop_sequence=1")
                        .unwrap();
                }
                if compacted {
                    assert_eq!(compact(&store).unwrap(), !(unusual && schema == "b"));
                }
                drop(store);
                db.execute_batch(&format!(
                    "DETACH {schema}; ATTACH '{}' AS {schema};",
                    file.display()
                ))
                .unwrap();
            }
            let mut writer = Writer::new(&db).unwrap();
            writer.copy("a", "one:").unwrap();
            writer.copy("b", "two:").unwrap();
            let call = Call {
                sequence: 1,
                departure: 10,
                arrival: 20,
                from: "x",
                to: "y",
                permission: Some((1, 0)),
            };
            let trip = Trip {
                route: "r",
                service: "s",
                direction: None,
            };
            writer
                .trips(trip, &[call], [("z1", 0), ("z2", 60)].into_iter())
                .unwrap();
            writer.permission("z3", 4, (0, 1)).unwrap();
            drop(writer);
            assert_eq!(is_compact(&db).unwrap(), !unusual);
            let count = |rows: &[Row]| rows.len() as i64;
            let [all, restricted] = both(&db);
            assert_eq!(count(&all), 2 * count(&connections) + 2);
            assert_eq!(count(&restricted), 2 * count(&permissions) + 3);
            assert_eq!(super::count(&db).unwrap(), count(&all));
            // The second feed's rows, without the prefix, are the original ones.
            db.execute_batch(
                "CREATE TEMP TABLE second AS SELECT departure,arrival,substr(trip_id,5) AS trip_id,substr(route_id,5),substr(service_id,5),direction_id,substr(from_stop_id,5),substr(to_stop_id,5),stop_sequence FROM connections WHERE trip_id LIKE 'two:%';",
            )
            .unwrap();
            assert!(rows(&db, "second") == connections);
            db.execute_batch("DETACH a; DETACH b;").unwrap();
        }
    }

    #[test]
    fn every_call_counts_once_for_each_of_its_trips() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(ORIGINAL).unwrap();
        let summary = |db: &Connection| -> Vec<Vec<rusqlite::types::Value>> {
            let calls = all_calls(db).unwrap();
            let mut read = db
                .prepare(&format!(
                    "SELECT from_stop_id,to_stop_id,route_id,stop_sequence,can_board,can_alight,SUM(trips),
                       MIN(earliest+departure),MAX(latest+arrival),MIN(arrival-departure)
                     FROM {calls} GROUP BY 1,2,3,4,5,6 ORDER BY 1,2,3,4,5,6"
                ))
                .unwrap();
            read.query_map([], |row| (0..10).map(|i| row.get(i)).collect())
                .unwrap()
                .collect::<Result<_>>()
                .unwrap()
        };
        let original = (summary(&db), super::count(&db).unwrap());
        assert!(compact(&db).unwrap());
        assert!((summary(&db), super::count(&db).unwrap()) == original);
        // An early store without the table of permissions restricts no call.
        for layout in ["compact", "original"] {
            if layout == "original" {
                assert!(expand(&db).unwrap());
                db.execute_batch("DROP TABLE connection_permissions")
                    .unwrap();
            } else {
                db.execute_batch("UPDATE connection_calls SET can_board=NULL,can_alight=NULL")
                    .unwrap();
            }
            let calls = summary(&db);
            assert!(!calls.is_empty());
            assert!(
                calls
                    .iter()
                    .all(|c| c[4] == rusqlite::types::Value::Null && c[5] == c[4])
            );
        }
    }

    #[test]
    fn a_store_the_compact_tables_cannot_give_back_stays_as_it_is() {
        for change in [
            "UPDATE connections SET departure=20000.5 WHERE trip_id='t0000' AND stop_sequence=1",
            "UPDATE connections SET departure=1 WHERE trip_id='t0290' AND stop_sequence=9",
            "UPDATE connections SET service_id='other' WHERE trip_id='t0299' AND stop_sequence=15",
            "UPDATE connections SET route_id=x'00' WHERE trip_id='t0150'",
            "UPDATE connections SET arrival=99999999 WHERE trip_id='t0299' AND stop_sequence=15",
            "UPDATE connection_permissions SET can_board=0.5 WHERE trip_id='z'",
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(ORIGINAL).unwrap();
            db.execute_batch(change).unwrap();
            let original = both(&db);
            assert!(!compact(&db).unwrap(), "{change}");
            assert!(both(&db) == original && original_table(&db).unwrap());
            let left: i64 = db
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(left, 2);
        }
    }
}
