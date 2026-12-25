//! Explicit GTFS linked trips compiled once per active timetable. Original
//! trips remain available for partial journeys, exclusions and presentation.
//! Through runs reuse the ordinary Rust search in both clock directions.
use super::{Result, fail};
use crate::realtime::TimetableNames;
use rusqlite::Connection;
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
use std::iter::repeat_n;
use std::ops::Range;
use std::sync::Arc;
use vigo_format::{IdMap, ServiceTimetableResult};

/// A linked physical trip's place in its through run: the run's segments
/// numbered `first..first + len`. The timetable kernel holds their times and
/// stops; [`Links::sequence`] gives the trip's own segment numbers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Part {
    pub trip: u32,
    pub first: u32,
    pub len: u32,
    numbers: Numbers,
}
#[derive(Clone, Copy, Debug)]
enum Numbers {
    /// The trip numbers its segments consecutively from this one.
    From(u32),
    /// Its numbers start at this index of [`Links::numbers`].
    Listed(u32),
}
impl Part {
    /// A part whose physical trip numbers its segments from `number` on.
    #[cfg(test)]
    pub(crate) fn consecutive(trip: u32, first: u32, len: u32, number: u32) -> Self {
        Self {
            trip,
            first,
            len,
            numbers: Numbers::From(number),
        }
    }
    /// The last run segment of the part.
    pub(crate) fn last(&self) -> u32 {
        self.first + self.len - 1
    }
}
/// Through runs by their timetable trip, with each linked physical trip's
/// place in a run. Linked physical trips keep no segments of their own.
#[derive(Clone, Default)]
pub(crate) struct Links {
    runs: HashMap<u32, Vec<Part>>,
    physical: HashMap<u32, (u32, usize)>,
    copies: HashMap<u32, Vec<(u32, usize)>>,
    // Physical trip -> (source, target) representatives. Keep potential
    // continuations too, even when the last prediction missed the link.
    dependencies: Option<Vec<(u32, (u32, u32))>>,
    /// Segment numbers of the physical trips that skip some.
    numbers: Vec<u32>,
}

impl std::ops::Deref for Links {
    type Target = HashMap<u32, Vec<Part>>;
    fn deref(&self) -> &Self::Target {
        &self.runs
    }
}

impl<'a> IntoIterator for &'a Links {
    type Item = (&'a u32, &'a Vec<Part>);
    type IntoIter = std::collections::hash_map::Iter<'a, u32, Vec<Part>>;
    fn into_iter(self) -> Self::IntoIter {
        self.runs.iter()
    }
}

impl super::memory::Heap for Links {
    fn heap_bytes(&self) -> usize {
        self.runs.heap_bytes()
            + self.physical.heap_bytes()
            + self.copies.heap_bytes()
            + self.dependencies.heap_bytes()
            + self.numbers.heap_bytes()
    }
}

impl Links {
    pub(super) fn dependencies(&self, trip: u32) -> Option<impl Iterator<Item = (u32, u32)> + '_> {
        let entries = self.dependencies.as_ref()?;
        let first = entries.partition_point(|&(i, _)| i < trip);
        Some(
            entries[first..]
                .iter()
                .take_while(move |&&(i, _)| i == trip)
                .map(|&(_, pair)| pair),
        )
    }

    pub(super) fn occurrences(&self, trip: u32) -> impl Iterator<Item = (u32, &Part)> {
        self.physical
            .get(&trip)
            .into_iter()
            .chain(self.copies.get(&trip).into_iter().flatten())
            .map(|&(run, i)| (run, &self.runs[&run][i]))
    }
    pub(super) fn new(runs: HashMap<u32, Vec<Part>>, numbers: Vec<u32>) -> Self {
        let mut physical = HashMap::new();
        let mut copies = HashMap::<u32, Vec<_>>::new();
        for (&run, parts) in &runs {
            for (index, part) in parts.iter().enumerate() {
                if let std::collections::hash_map::Entry::Vacant(entry) = physical.entry(part.trip)
                {
                    entry.insert((run, index));
                } else {
                    copies.entry(part.trip).or_default().push((run, index));
                }
            }
        }
        Self {
            runs,
            physical,
            copies,
            dependencies: None,
            numbers,
        }
    }

    /// The physical trip's own number for segment `offset` of `part`.
    pub(crate) fn sequence(&self, part: &Part, offset: u32) -> u32 {
        match part.numbers {
            Numbers::From(number) => number + offset,
            Numbers::Listed(start) => self.numbers[(start + offset) as usize],
        }
    }

    /// The through run carrying a linked physical trip, with a call of that
    /// trip (`sequence`, possibly an x.5 bridge) and the trip's whole span,
    /// all in the run's own sequence numbering.
    /// Where a ride from `board` to `alight` on `trip` reads its calls: a
    /// linked trip rides only inside its through run, so the run, the ride's
    /// sequences there and the trip's own span; any other trip as it is.
    pub(crate) fn ride(
        &self,
        trip: u32,
        board: f64,
        alight: f64,
    ) -> (u32, f64, f64, Option<[f64; 2]>) {
        match (self.through(trip, board), self.through(trip, alight)) {
            (Some((run, board, span)), Some((_, alight, _))) => (run, board, alight, Some(span)),
            _ => (trip, board, alight, None),
        }
    }

    pub(crate) fn through(&self, trip: u32, sequence: f64) -> Option<(u32, f64, [f64; 2])> {
        let &(run, index) = self.physical.get(&trip)?;
        let part = &self.runs[&run][index];
        let whole = sequence.floor();
        let offset = (0..part.len).find(|&j| f64::from(self.sequence(part, j)) == whole)?;
        let first = f64::from(part.first);
        let last = f64::from(part.last());
        Some((
            run,
            first + offset as f64 + (sequence - whole),
            [first, last],
        ))
    }
}

pub(super) fn has_table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [name],
        |r| r.get(0),
    )?)
}

fn has_block_trips(db: &Connection) -> Result<bool> {
    Ok(has_table(db, "trip_operations")?
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM trip_operations WHERE block_id IS NOT NULL)",
            [],
            |r| r.get::<_, bool>(0),
        )?)
}

pub(super) fn present(db: &Connection) -> Result<bool> {
    let explicit = has_table(db, "trip_links")?
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM trip_links WHERE transfer_type=4)",
            [],
            |r| r.get::<_, bool>(0),
        )?;
    Ok(explicit || has_block_trips(db)?)
}

/// A through trip is named after its first physical trip. Most updates
/// change only clocks. Share a previous column only after comparing every
/// physical name and every new head, even when the chain count is unchanged.
fn expanded_names(
    column: &mut Arc<[String]>,
    chains: &[Vec<usize>],
    prior: Option<&Arc<[String]>>,
) -> Arc<[String]> {
    if chains.is_empty() {
        return column.clone();
    }
    if let Some(previous) = prior
        && previous.len() == column.len() + chains.len()
        && previous[..column.len()] == column[..]
        && chains
            .iter()
            .zip(&previous[column.len()..])
            .all(|(chain, name)| &column[chain[0]] == name)
    {
        return previous.clone();
    }
    let mut values = Vec::with_capacity(column.len() + chains.len());
    match Arc::get_mut(column) {
        Some(strings) => values.extend(strings.iter_mut().map(std::mem::take)),
        None => values.extend_from_slice(column),
    }
    for chain in chains {
        values.push(values[chain[0]].clone());
    }
    values.into()
}

fn paths(
    node: usize,
    edges: &[SmallVec<[usize; 1]>],
    path: &mut Vec<usize>,
    out: &mut Vec<Vec<usize>>,
    retained: &mut usize,
) -> Result<()> {
    if path.contains(&node) {
        return fail("GTFS linked trips contain a cycle");
    }
    if path.len() >= 512 || out.len() >= 200_000 {
        return fail("GTFS linked-trip expansion exceeds the bounded preparation limit");
    }
    path.push(node);
    if edges[node].is_empty() {
        if path.len() > 1 {
            *retained = retained.saturating_add(path.len());
            if *retained > 1_000_000 {
                return fail("GTFS linked-trip paths exceed the preparation memory budget");
            }
            out.push(path.clone());
        }
    } else {
        for &next in &edges[node] {
            paths(next, edges, path, out, retained)?;
        }
    }
    path.pop();
    Ok(())
}

/// Static adjacency for the requested service calendars. Each calendar includes
/// all its source trips, including canceled trips, so filtering calendars cannot
/// create a continuation across a missing vehicle.
#[derive(serde::Serialize, serde::Deserialize)]
struct Candidate {
    from: String,
    to: String,
    terminal: u32,
    inferred: bool,
    first: Option<u32>,
}

// Only inferred block adjacency depends on the selected calendars. Explicit
// links are static; compile still checks the active trip instances on each date.
pub(super) struct Candidates {
    explicit: Arc<Explicit>,
    inferred: Vec<Arc<Vec<Candidate>>>,
}

/// GTFS in-seat links, read once per City and shared by every calendar set:
/// the continuations themselves and the trips whose explicit links (of any
/// type) override block inference.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Explicit {
    links: Vec<Candidate>,
    from: HashSet<String>,
    to: HashSet<String>,
    pairs: HashMap<String, HashSet<String>>,
}

/// Linked-trip candidates a City keeps between timetables. Block inference
/// partitions trips by block and service_id, so each service's continuations
/// are independent of the others: consecutive dates mostly share services and
/// need no new query. Least recently used services beyond the budget are
/// dropped; the services of the active timetable always stay.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct CandidateCache {
    #[serde(skip)]
    opening: Option<std::thread::JoinHandle<Option<Arc<Explicit>>>>,
    explicit: Option<Arc<Explicit>>,
    by_service: HashMap<String, Arc<Vec<Candidate>>>,
    /// Least recently used first.
    recent: std::collections::VecDeque<String>,
    present: Option<bool>,
    has_blocks: Option<bool>,
}

/// Inferred continuations kept for services outside the active timetable.
const RETAINED_SERVICE_BYTES: usize = 8 * 1024 * 1024;

impl CandidateCache {
    // Read the immutable routing store alongside the graph. A failed speculative
    // read leaves normal loading (including its error reporting) intact.
    pub(super) fn prefetch(&mut self, path: &std::path::Path) {
        let path = path.to_owned();
        self.opening = std::thread::Builder::new()
            .name("vigo-live-links".into())
            .spawn(move || {
                let db = vigo_format::open_reader(path).ok()?;
                load_explicit(&db).ok().map(Arc::new)
            })
            .ok();
    }

    /// The link tables are immutable and shared. Copy only the service
    /// keys and their LRU order. A pending prefetch belongs to the reader.
    pub(super) fn save_background(&self, cache: &super::live_cache::Cache) {
        let snapshot = Self {
            opening: None,
            explicit: self.explicit.clone(),
            by_service: self.by_service.clone(),
            recent: self.recent.clone(),
            present: self.present,
            has_blocks: self.has_blocks,
        };
        cache.save_background(super::live_cache::Slot::Links, snapshot);
    }

    /// Resolve block adjacencies alongside the first overlay, or alongside
    /// City opening when a persisted timetable has no matching link index.
    /// The normal lookup checks coverage and retries failed speculative reads.
    pub(super) fn prepare_first(
        &mut self,
        store: &std::path::Path,
        services: &[String],
        cache: Option<super::live_cache::Cache>,
    ) -> Option<std::thread::JoinHandle<Option<Self>>> {
        if self.explicit.is_some() || self.opening.is_none() {
            return None;
        }
        let store = store.to_owned();
        let services = services.to_vec();
        let mut pending = std::mem::take(self);
        std::thread::Builder::new()
            .name("vigo-first-links".into())
            .spawn(move || {
                let db = vigo_format::open_reader(&store).ok()?;
                let _ = db.execute_batch("PRAGMA mmap_size=268435456;");
                let (_, reused) = pending.candidates(&db, store.to_str()?, &services).ok()?;
                if !reused && let Some(cache) = cache {
                    pending.save_background(&cache);
                }
                Some(pending)
            })
            .ok()
    }

    /// Candidates for `services`, and whether every part was already cached.
    /// `store` names the routing store whose compacted rows, when retained,
    /// give the block trips and their first and last calls without a query.
    pub(super) fn candidates(
        &mut self,
        db: &Connection,
        store: &str,
        services: &[String],
    ) -> Result<(Candidates, bool)> {
        let present = match self.present {
            Some(present) => present,
            None => *self.present.insert(present(db)?),
        };
        if !present {
            return Ok((
                Candidates {
                    explicit: Default::default(),
                    inferred: Vec::new(),
                },
                true,
            ));
        }
        if let Some(opening) = self.opening.take() {
            self.explicit = opening.join().ok().flatten();
        }
        let mut reused = true;
        let explicit = match &self.explicit {
            Some(explicit) => explicit.clone(),
            None => {
                reused = false;
                self.explicit.insert(Arc::new(load_explicit(db)?)).clone()
            }
        };
        let has_blocks = match self.has_blocks {
            Some(has_blocks) => has_blocks,
            None => *self.has_blocks.insert(has_block_trips(db)?),
        };
        if !has_blocks {
            return Ok((
                Candidates {
                    explicit,
                    inferred: Vec::new(),
                },
                reused,
            ));
        }
        let missing: Vec<String> = services
            .iter()
            .filter(|s| !self.by_service.contains_key(*s))
            .cloned()
            .collect();
        if !missing.is_empty() {
            reused = false;
            let mut found = infer_block_links(db, store, &missing, &explicit)?;
            for service in missing {
                let links = found.remove(&service).unwrap_or_default();
                self.by_service.insert(service, Arc::new(links));
            }
        }
        // Mark the requested services most recent, then trim older ones.
        let requested: HashSet<&String> = services.iter().collect();
        self.recent.retain(|s| !requested.contains(s));
        self.recent.extend(services.iter().cloned());
        let mut retained: usize = self.by_service.values().map(|c| candidate_bytes(c)).sum();
        while retained > RETAINED_SERVICE_BYTES {
            let Some(oldest) = self.recent.front() else {
                break;
            };
            if requested.contains(oldest) {
                break;
            }
            let oldest = self.recent.pop_front().unwrap();
            if let Some(links) = self.by_service.remove(&oldest) {
                retained -= candidate_bytes(&links);
            }
        }
        let inferred = services
            .iter()
            .filter_map(|s| self.by_service.get(s).cloned())
            .collect();
        Ok((Candidates { explicit, inferred }, reused))
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        self.explicit
            .as_deref()
            .map_or(0, Explicit::estimated_bytes)
            + self
                .by_service
                .iter()
                .map(|(service, links)| service.capacity() + candidate_bytes(links))
                .sum::<usize>()
            + self.recent.iter().map(String::capacity).sum::<usize>()
    }
}

fn candidate_bytes(candidates: &[Candidate]) -> usize {
    std::mem::size_of_val(candidates)
        + candidates
            .iter()
            .map(|c| c.from.capacity() + c.to.capacity())
            .sum::<usize>()
}

fn string_set_bytes(set: &HashSet<String>) -> usize {
    set.capacity() * (std::mem::size_of::<String>() + 1)
        + set.iter().map(String::capacity).sum::<usize>()
}

impl Explicit {
    fn estimated_bytes(&self) -> usize {
        candidate_bytes(&self.links)
            + string_set_bytes(&self.from)
            + string_set_bytes(&self.to)
            + self.pairs.capacity() * (std::mem::size_of::<(String, HashSet<String>)>() + 1)
            + self
                .pairs
                .iter()
                .map(|(k, v)| k.capacity() + string_set_bytes(v))
                .sum::<usize>()
    }
}

impl Candidates {
    fn all(&self) -> impl Iterator<Item = &Candidate> {
        self.explicit
            .links
            .iter()
            .chain(self.inferred.iter().flat_map(|links| links.iter()))
    }
}

fn load_explicit(db: &Connection) -> Result<Explicit> {
    let mut explicit = Explicit::default();
    if !has_table(db, "trip_links")? {
        return Ok(explicit);
    }
    // The (trip_id, stop_sequence) key answers MAX with an endpoint lookup.
    // Joining every connection before grouping repeatedly scanned entire
    // trips just to find their terminal sequence.
    let [_, last] = vigo_format::departures::terminal_sequences(db, "l.from_trip_id")?;
    let [first, _] = vigo_format::departures::terminal_sequences(db, "l.to_trip_id")?;
    let mut statement = db.prepare(&format!(
        "SELECT l.from_trip_id,l.to_trip_id,{last} AS terminal,{first}
          FROM trip_links l WHERE l.transfer_type=4 AND terminal IS NOT NULL
          GROUP BY l.from_trip_id,l.to_trip_id ORDER BY l.from_trip_id,l.to_trip_id"
    ))?;
    for row in statement.query_map([], |r| {
        Ok(Candidate {
            from: r.get(0)?,
            to: r.get(1)?,
            terminal: r.get(2)?,
            inferred: false,
            first: r.get(3)?,
        })
    })? {
        explicit.links.push(row?);
    }
    // Index explicit overrides once. A correlated OR subquery scans the
    // complete links table for every block pair on real regional feeds.
    let mut statement =
        db.prepare("SELECT from_trip_id,to_trip_id,transfer_type FROM trip_links")?;
    for row in statement.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, u32>(2)?,
        ))
    })? {
        let (from, to, kind) = row?;
        if kind == 4 {
            explicit.from.insert(from.clone());
            explicit.to.insert(to.clone());
        }
        explicit.pairs.entry(from).or_default().insert(to);
    }
    Ok(explicit)
}

/// Inferred block continuations of `services`, by service. Derive adjacency
/// from the static schedule, never from the surviving realtime trips:
/// canceling the middle vehicle must not bridge a gap. Shared service_id
/// establishes a common calendar. Other block models require explicit links
/// instead of guessing cross-calendar continuity.
fn infer_block_links(
    db: &Connection,
    store: &str,
    services: &[String],
    explicit: &Explicit,
) -> Result<HashMap<String, Vec<Candidate>>> {
    let mut inferred: HashMap<String, Vec<Candidate>> = HashMap::new();
    struct Bound {
        trip: String,
        service: u32,
        block: u32,
        departure: i64,
        arrival: i64,
        terminal: u32,
        first: u32,
    }
    let bound = |trip, service, block, head: i64, tail: i64| Bound {
        trip,
        service,
        block,
        departure: head & 0xffff_ffff,
        arrival: tail & 0xffff_ffff,
        terminal: (tail >> 32) as u32,
        first: (head >> 32) as u32,
    };
    // The compacted store already holds every block trip and its first and
    // last call; without it, query them through the connections key. Both
    // number calendars and blocks in identifier order.
    let (names, mut bounds) = match vigo_format::stored_block_trips(store, services) {
        Some(stored) => (
            stored.services,
            stored
                .trips
                .into_iter()
                .map(|t| bound(t.trip, t.service, t.block, t.head, t.tail))
                .collect::<Vec<_>>(),
        ),
        None => {
            // Keep the NULL test here. Filtering a correlated head subquery
            // in an outer WHERE makes SQLite seek each first connection twice.
            let mut statement = db.prepare(
                "SELECT t.trip_id,t.service_id,o.block_id,
                    (SELECT (stop_sequence<<32)|departure FROM connections WHERE trip_id=t.trip_id
                        ORDER BY stop_sequence LIMIT 1),
                    (SELECT (stop_sequence<<32)|arrival FROM connections WHERE trip_id=t.trip_id
                        ORDER BY stop_sequence DESC LIMIT 1)
                   FROM trip_operations o JOIN trips t USING(trip_id)
                  WHERE o.block_id IS NOT NULL AND t.service_id IN (SELECT value FROM json_each(?1))",
            )?;
            let mut cursor = statement.query([serde_json::to_string(services)?])?;
            let mut rows = Vec::new();
            while let Some(r) = cursor.next()? {
                if let Some(head) = r.get::<_, Option<i64>>(3)? {
                    rows.push((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        head,
                        r.get::<_, i64>(4)?,
                    ));
                }
            }
            let ranked = |column: fn(&(String, String, String, i64, i64)) -> &String| {
                let mut names: Vec<&String> = rows.iter().map(column).collect();
                names.sort_unstable();
                names.dedup();
                names
            };
            let service_names = ranked(|r| &r.1);
            let block_names = ranked(|r| &r.2);
            let rank =
                |names: &[&String], name: &String| names.binary_search(&name).unwrap() as u32;
            let bounds = rows
                .iter()
                .map(|(trip, service, block, head, tail)| {
                    bound(
                        trip.clone(),
                        rank(&service_names, service),
                        rank(&block_names, block),
                        *head,
                        *tail,
                    )
                })
                .collect();
            (service_names.into_iter().cloned().collect(), bounds)
        }
    };
    // Adjacent trips of one block and calendar, in departure order (SQL
    // binary text order breaks ties). Unique adjacent departure times are
    // equivalent to both COUNT guards; the running arrival maximum prevents
    // an earlier overlapping trip from being bridged. One sort and one pass
    // replace three SQL window functions that dominated preparation.
    bounds.sort_unstable_by(|a, b| {
        (a.block, a.service, a.departure, &a.trip).cmp(&(b.block, b.service, b.departure, &b.trip))
    });
    let mut group = 0;
    let mut previous_arrival = None::<i64>;
    for k in 0..bounds.len() {
        let row = &bounds[k];
        if k > 0 && (bounds[k - 1].block, bounds[k - 1].service) != (row.block, row.service) {
            group = k;
            previous_arrival = None;
        }
        let same = |j: usize| {
            bounds
                .get(j)
                .filter(|b| b.block == row.block && b.service == row.service)
        };
        let previous_departure = (k > group).then(|| bounds[k - 1].departure);
        if let Some(next) = same(k + 1)
            && row.arrival <= next.departure
            && row.departure < next.departure
            && previous_departure.is_none_or(|d| d < row.departure)
            && same(k + 2).is_none_or(|following| next.departure < following.departure)
            && previous_arrival.is_none_or(|a| a <= row.departure)
            && !explicit.from.contains(&row.trip)
            && !explicit.to.contains(&next.trip)
            && !explicit
                .pairs
                .get(&row.trip)
                .is_some_and(|targets| targets.contains(&next.trip))
        {
            inferred
                .entry(names[row.service as usize].clone())
                .or_default()
                .push(Candidate {
                    from: row.trip.clone(),
                    to: next.trip.clone(),
                    terminal: row.terminal,
                    inferred: true,
                    first: Some(next.first),
                });
        }
        previous_arrival = Some(previous_arrival.map_or(row.arrival, |a| a.max(row.arrival)));
    }
    Ok(inferred)
}

/// Candidates for `services` from a fresh cache; activation keeps a
/// [`CandidateCache`] per City instead.
#[cfg(test)]
fn load_candidates(db: &Connection, services: &[String]) -> Result<Candidates> {
    Ok(CandidateCache::default().candidates(db, "", services)?.0)
}

// Match the scheduled trip names while predictions are being resolved.
// Replacements can change timings and lengths. Only the table identity
// and the presence of each trip affect this lookup.
pub(super) struct DatedTrips {
    ids: Arc<[String]>,
    dates: Arc<[String]>,
    present: Vec<bool>,
    instances: IdMap<String, SmallVec<[usize; 2]>>,
    trip_dates: Vec<u32>,
    next_day: Vec<Option<u32>>,
}
impl DatedTrips {
    fn present(a: &ServiceTimetableResult) -> impl Iterator<Item = bool> + '_ {
        a.trip_start.windows(2).map(|range| range[0] < range[1])
    }
    fn matches(&self, a: &ServiceTimetableResult, names: &TimetableNames) -> bool {
        Arc::ptr_eq(&self.ids, &names.trip_ids)
            && Arc::ptr_eq(&self.dates, &names.trip_service_dates)
            && Self::present(a).eq(self.present.iter().copied())
    }
    pub(super) fn new(a: &ServiceTimetableResult, names: &TimetableNames) -> Self {
        // Most names have just one or two service days. Keep them inline.
        let mut instances: IdMap<String, SmallVec<[usize; 2]>> =
            IdMap::with_capacity_and_hasher(names.trip_ids.len(), Default::default());
        let starts = a.trip_start.as_ref();
        for (i, id) in names.trip_ids.iter().enumerate() {
            if starts[i] < starts[i + 1] {
                if let Some(days) = instances.get_mut(id) {
                    days.push(i);
                } else {
                    instances.insert(id.clone(), smallvec::smallvec![i]);
                }
            }
        }
        // Trips share a few service dates: number them, each with its next day.
        let mut date_ids: IdMap<&str, u32> = IdMap::default();
        let trip_dates: Vec<u32> = names
            .trip_service_dates
            .iter()
            .map(|date| {
                let next = date_ids.len() as u32;
                *date_ids.entry(date).or_insert(next)
            })
            .collect();
        let mut next_day = vec![None; date_ids.len()];
        for (date, &id) in &date_ids {
            next_day[id as usize] = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.succ_opt())
                .and_then(|d| date_ids.get(d.to_string().as_str()).copied());
        }
        Self {
            ids: names.trip_ids.clone(),
            dates: names.trip_service_dates.clone(),
            present: Self::present(a).collect(),
            instances,
            trip_dates,
            next_day,
        }
    }
}

#[cfg(test)]
fn compile(
    candidates: &Candidates,
    a: &mut ServiceTimetableResult,
    names: &mut TimetableNames,
) -> Result<Links> {
    compile_with_previous(candidates, a, names, None, false, None, None, &mut || false)
}

/// A timetable column holding `ranges` of `source`, then `rest`.
fn column<T: Copy>(
    source: &[T],
    ranges: &[Range<usize>],
    length: usize,
    change: impl Fn(T) -> T,
    rest: impl IntoIterator<Item = T>,
) -> Vec<T> {
    let mut column = Vec::with_capacity(length);
    for range in ranges {
        column.extend(source[range.clone()].iter().map(|&v| change(v)));
    }
    column.extend(rest);
    column
}

/// `release` gives back optional retained work, and says whether it had any.
#[allow(clippy::too_many_arguments)]
pub(super) fn compile_with_previous(
    candidates: &Candidates,
    a: &mut ServiceTimetableResult,
    names: &mut TimetableNames,
    previous: Option<&super::city::Timetable>,
    live: bool,
    selected: Option<&[bool]>,
    prepared: Option<DatedTrips>,
    release: &mut dyn FnMut() -> bool,
) -> Result<Links> {
    let mut dependencies = live.then(Vec::new);
    if candidates.all().next().is_none() && selected.is_none() {
        return Ok(Links {
            dependencies,
            ..Default::default()
        });
    }
    let DatedTrips {
        instances,
        trip_dates,
        next_day,
        ..
    } = prepared
        .filter(|index| index.matches(a, names))
        .unwrap_or_else(|| DatedTrips::new(a, names));
    // Resolve borrowed column storage once, outside the per-segment loops.
    let starts = a.trip_start.as_ref();
    let runs = a.segment_run.as_ref();
    let breaks = a.continuity_break.as_ref();
    let sequences = a.sequence.as_ref();
    let origins = a.from_stop.as_ref();
    let destinations = a.to_stop.as_ref();
    let arrivals = a.arrival_seconds.as_ref();
    let departures = a.departure_seconds.as_ref();
    // A trip broken by a cancellation, an untimed discontinuity, or a removed
    // prefix is never bridged merely because the remaining clocks fit.
    let intact: Vec<bool> = starts
        .windows(2)
        .map(|trip| {
            let (start, end) = (trip[0] as usize, trip[1] as usize);
            (start + 1..end).all(|i| runs[i] == runs[start] && breaks[i] == 0)
        })
        .collect();
    let mut edges = vec![SmallVec::new(); names.trip_ids.len()];
    let mut incoming = vec![false; edges.len()];
    for Candidate {
        from,
        to,
        terminal,
        inferred,
        first,
    } in candidates.all()
    {
        let (Some(sources), Some(targets)) =
            (instances.get(from.as_str()), instances.get(to.as_str()))
        else {
            continue;
        };
        // One pair of IDs suffices to recover all service dates via the
        // schedule index. If the index exceeds its budget, rebuild on a
        // terminal change instead of risking an incomplete dependency set.
        if let Some(index) = &mut dependencies {
            if index.len() + sources.len() + targets.len() > 524_288 {
                dependencies = None;
            } else {
                let pair = (sources[0] as u32, targets[0] as u32);
                index.extend(sources.iter().chain(targets).map(|&i| (i as u32, pair)));
            }
        }
        for &source in sources {
            let end = starts[source + 1] as usize - 1;
            // A truncated horizon or canceled tail is not the end of a trip.
            if sequences[end] != *terminal {
                continue;
            }
            let target = targets
                .iter()
                .copied()
                .filter(|&target| {
                    let start = starts[target] as usize;
                    let (date_a, date_b) = (trip_dates[source], trip_dates[target]);
                    let dates = date_a == date_b || next_day[date_a as usize] == Some(date_b);
                    dates
                        && (!*inferred || (date_a == date_b && destinations[end] == origins[start]))
                        && source != target
                        && departures[start] >= arrivals[end]
                })
                .min_by_key(|&target| departures[starts[target] as usize]);
            if let Some(target) = target
                && intact[source]
                && intact[target]
                && Some(sequences[starts[target] as usize]) == *first
            {
                edges[source].push(target);
                incoming[target] = true;
            }
        }
    }
    if let Some(index) = &mut dependencies {
        index.sort_unstable();
    }
    // Explicit splitting/coupling is represented by complete through paths.
    // Refuse pathological input instead of silently dropping continuations.
    let mut chains = Vec::new();
    let mut retained = 0;
    let mut path = Vec::new();
    for start in 0..edges.len() {
        if !incoming[start] && !edges[start].is_empty() {
            paths(start, &edges, &mut path, &mut chains, &mut retained)?;
        }
    }
    let mut reached = vec![false; edges.len()];
    for chain in &chains {
        for &trip in chain {
            reached[trip] = true;
        }
    }
    if edges
        .iter()
        .enumerate()
        .any(|(i, e)| !e.is_empty() && !reached[i])
    {
        return fail("GTFS linked trips contain a cycle");
    }
    if chains.is_empty() && selected.is_none() {
        return Ok(Links {
            dependencies,
            ..Default::default()
        });
    }
    let added: usize = chains
        .iter()
        .flatten()
        .map(|&t| (starts[t + 1] - starts[t]) as usize)
        .sum();
    if added > departures.len().max(100_000) * 4 {
        return fail("GTFS linked-trip expansion exceeds the bounded segment limit");
    }
    // A through run already serves every call of its physical trips, and a
    // rider may board or alight at any of them. Keeping the original copies
    // too doubled the scanned connections on Cities whose blocks link most
    // trips. Retain each linked trip's identity, but not its segments, as
    // for a canceled trip; presentation maps through-run rides to its parts.
    // The new columns hold the unlinked trips' segments in source order, then
    // one run per chain.
    let mut trip_start = Vec::with_capacity(starts.len() + chains.len());
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut length = 0;
    for (trip, &linked) in reached.iter().enumerate() {
        trip_start.push(length as u32);
        if !linked && selected.is_none_or(|s| s[trip]) {
            let (start, end) = (starts[trip] as usize, starts[trip + 1] as usize);
            length += end - start;
            match ranges.last_mut() {
                Some(range) if range.end == start => range.end = end,
                _ => ranges.push(start..end),
            }
        }
    }
    trip_start.push(length as u32);
    let (unlinked, unlinked_length) = (ranges.len(), length);
    // Keep stable trip slots for excluded runs and preserve all copies
    // of a predicted physical trip, including branches after a split.
    let visible = |chain: &[usize]| selected.is_none_or(|s| chain.iter().any(|&t| s[t]));
    ranges.extend(
        chains
            .iter()
            .filter(|chain| visible(chain))
            .flatten()
            .map(|&t| starts[t] as usize..starts[t + 1] as usize),
    );
    let total: usize = ranges.iter().map(Range::len).sum();
    // Count what is allocated beside the source before writing any column.
    // Each column replaces its source before the next is written, so one is
    // held twice, with what the finished ones have grown by; then the name
    // tables, and where each physical trip went. This is an allocation
    // estimate, not an RSS guarantee.
    let name_bytes = chains
        .iter()
        .map(|chain| {
            let head = chain[0];
            names.trip_ids[head].len()
                + names.route_ids[head].len()
                + names.direction_ids[head].len()
                + names.trip_service_dates[head].len()
        })
        .sum::<usize>();
    let name_slots = names.trip_ids.len() + chains.len();
    let estimated_bytes = (total * size_of::<u32>())
        .saturating_add(total.saturating_sub(departures.len()) * (7 * size_of::<u32>() + 3))
        .saturating_add(retained.saturating_mul(2 * size_of::<Part>()))
        .saturating_add(chains.len().saturating_mul(256))
        .saturating_add(name_slots.saturating_mul(4 * size_of::<String>()))
        .saturating_add(name_bytes);
    while let Some(left) = crate::resources::memory_available()
        && estimated_bytes > left
    {
        if !release() {
            return fail(format!(
                "GTFS linked-trip expansion needs an estimated {estimated_bytes} additional bytes, and {left} bytes of memory are left"
            ));
        }
    }
    // Nothing below fails: move the name strings instead of copying them.
    let original_trips = names.trip_ids.len();
    let trips = expanded_names(&mut names.trip_ids, &chains, previous.map(|t| &t.trip_ids));
    let routes = expanded_names(
        &mut names.route_ids,
        &chains,
        previous.map(|t| &t.route_ids),
    );
    let directions = expanded_names(&mut names.direction_ids, &chains, None);
    let dates = expanded_names(
        &mut names.trip_service_dates,
        &chains,
        previous.map(|t| &t.trip_service_dates),
    );
    let mut links = HashMap::with_capacity(chains.len());
    let mut numbers = vec![];
    // The trip and length of each through run, in order.
    let mut through = Vec::with_capacity(chains.len());
    for (index, chain) in chains.into_iter().enumerate() {
        if !visible(&chain) {
            trip_start.push(length as u32);
            continue;
        }
        let trip = (original_trips + index) as u32;
        let mut parts = Vec::with_capacity(chain.len());
        let mut next = 1;
        for physical in chain {
            let own = &sequences[starts[physical] as usize..starts[physical + 1] as usize];
            let count = own.len();
            let consecutive = own
                .windows(2)
                .all(|pair| pair[0].checked_add(1) == Some(pair[1]));
            parts.push(Part {
                trip: physical as u32,
                first: next,
                len: count as u32,
                numbers: match own.first() {
                    Some(&number) if consecutive => Numbers::From(number),
                    _ => {
                        numbers.extend_from_slice(own);
                        Numbers::Listed((numbers.len() - count) as u32)
                    }
                },
            });
            next += count as u32;
        }
        length += next as usize - 1;
        trip_start.push(length as u32);
        through.push((trip, next - 1));
        links.insert(trip, parts);
    }
    // Every kernel run must keep at least one segment: renumber only the unlinked runs
    // that remain, preserving their order.
    let mut run_ids = vec![u32::MAX; a.run_count as usize];
    for range in &ranges[..unlinked] {
        for &run in &runs[range.clone()] {
            run_ids[run as usize] = 0;
        }
    }
    let mut next_run = 0;
    for id in &mut run_ids {
        if *id == 0 {
            *id = next_run;
            next_run += 1;
        }
    }
    a.run_count = next_run + through.len() as u32;
    // Each column is written once at its final length, and its source goes
    // before the next is written.
    macro_rules! copy {($($field:ident),*) => {$(
        a.$field = column(a.$field.as_ref(), &ranges, total, |v| v, []).into();
    )*};}
    copy!(
        departure_seconds,
        arrival_seconds,
        from_stop,
        to_stop,
        can_board,
        can_alight
    );
    let kept = &ranges[..unlinked];
    let lengths = || through.iter().map(|&(_, n)| n);
    let numbered = lengths().flat_map(|n| 1..=n);
    a.sequence = column(a.sequence.as_ref(), kept, total, |v| v, numbered).into();
    let trips_of = through.iter().flat_map(|&(t, n)| repeat_n(t, n as usize));
    a.segment_trip = column(a.segment_trip.as_ref(), kept, total, |v| v, trips_of).into();
    let runs_of = (next_run..)
        .zip(lengths())
        .flat_map(|(run, n)| repeat_n(run, n as usize));
    let renumber = |run: u32| run_ids[run as usize];
    a.segment_run = column(a.segment_run.as_ref(), kept, total, renumber, runs_of).into();
    let whole = repeat_n(0, total - unlinked_length);
    a.continuity_break = column(a.continuity_break.as_ref(), kept, total, |v| v, whole).into();
    a.trip_start = trip_start.into();
    *names = TimetableNames::new(names.stop_ids.clone(), trips, routes, directions, dates);
    numbers.shrink_to_fit();
    Ok(Links {
        dependencies,
        ..Links::new(links, numbers)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reuse_requires_matching_physical_names_and_chain_heads() {
        let mut names: Arc<[String]> = vec!["A".into(), "B".into()].into();
        let original = names.clone();
        let prior = expanded_names(&mut names, &[vec![0, 1]], None);
        assert!(Arc::ptr_eq(
            &prior,
            &expanded_names(&mut names, &[vec![0, 1]], Some(&prior))
        ));
        let reversed = expanded_names(&mut names, &[vec![1, 0]], Some(&prior));
        assert_eq!(reversed[2], "B");
        assert!(!Arc::ptr_eq(&prior, &reversed));
        let mut changed: Arc<[String]> = vec!["A".into(), "C".into()].into();
        let updated = expanded_names(&mut changed, &[vec![0, 1]], Some(&prior));
        assert_eq!(updated[1], "C");
        assert_eq!(original[1], "B");
    }
    fn fixture(
        departures: &[u32],
        arrivals: &[u32],
        dates: &[&str],
    ) -> (Connection, ServiceTimetableResult, TimetableNames) {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE trip_links(from_trip_id TEXT,to_trip_id TEXT,transfer_type INTEGER); INSERT INTO trip_links VALUES('A','B',4); CREATE TABLE connections(trip_id TEXT,stop_sequence INTEGER); INSERT INTO connections VALUES('A',1),('B',1);").unwrap();
        let names = TimetableNames::new(
            vec!["s0".into(), "s1".into(), "s2".into()].into(),
            vec!["A".into(), "B".into()].into(),
            vec!["R".into(); 2].into(),
            vec!["0".into(); 2].into(),
            dates
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .into(),
        );
        let a = ServiceTimetableResult {
            stop_ids: vec![],
            departure_seconds: departures.to_vec().into(),
            arrival_seconds: arrivals.to_vec().into(),
            from_stop: vec![0, 1].into(),
            to_stop: vec![1, 2].into(),
            sequence: vec![1, 1].into(),
            segment_trip: vec![0, 1].into(),
            segment_run: vec![0, 1].into(),
            continuity_break: vec![1, 1].into(),
            can_board: vec![1, 1].into(),
            can_alight: vec![1, 1].into(),
            trip_start: vec![0, 1, 2].into(),
            trip_ids: vec![],
            route_ids: vec![],
            service_ids: vec![],
            direction_ids: vec![],
            trip_service_dates: vec![],
            run_count: 2,
            stop_count: 3,
        };
        (db, a, names)
    }
    #[test]
    fn live_span_keeps_whole_paths_and_all_prediction_copies() {
        for (span, predicted, expected) in [
            ((200, 300), vec![], 2),
            ((1, 99), vec![0], 2),
            ((1, 99), vec![], 0),
        ] {
            let (db, mut a, mut names) = fixture(&[100, 200], &[200, 300], &["2026-07-15"; 2]);
            let candidates = load_candidates(&db, &["S".into()]).unwrap();
            let keep = super::super::live_window::selected(&a, &predicted, span);
            let links = compile_with_previous(
                &candidates,
                &mut a,
                &mut names,
                None,
                true,
                Some(&keep),
                None,
                &mut || false,
            )
            .unwrap();
            assert_eq!(&*a.trip_start, &[0, 0, 0, expected]);
            assert_eq!(a.run_count, u32::from(expected > 0));
            assert_eq!(links.occurrences(0).count(), usize::from(expected > 0));
        }
    }
    #[test]
    fn branching_paths_stop_before_unbounded_retention() {
        // Two choices at each layer create over a million complete paths.
        let layers = 21;
        let mut edges = vec![SmallVec::new(); layers * 2 + 1];
        edges[0].extend([1, 2]);
        for layer in 0..layers - 1 {
            for node in [layer * 2 + 1, layer * 2 + 2] {
                edges[node].extend([layer * 2 + 3, layer * 2 + 4]);
            }
        }
        let mut chains = Vec::new();
        let mut retained = 0;
        let error = paths(0, &edges, &mut Vec::new(), &mut chains, &mut retained).unwrap_err();
        assert!(error.to_string().contains("memory budget"));
        assert!(chains.iter().map(Vec::len).sum::<usize>() <= 1_000_000);
        assert!(chains.len() < 200_000);
    }
    #[test]
    fn explicit_candidates_preserve_terminals_missing_trips_and_calendar_reuse() {
        let (db, _, _) = fixture(&[100, 200], &[200, 300], &["2026-07-15"; 2]);
        db.execute_batch("INSERT INTO connections VALUES('A',9),('A',3),('B',7);
          INSERT INTO trip_links VALUES('A','B',4),('missing','B',4),('A','missing',4),('B','A',5);").unwrap();
        let candidates = load_candidates(&db, &["S".into()]).unwrap();
        let actual: Vec<_> = candidates
            .all()
            .map(|c| (c.from.as_str(), c.to.as_str(), c.terminal, c.first))
            .collect();
        // Duplicate links stay deduplicated, absent source trips are excluded,
        // absent targets stay unusable, and type 5 never creates a continuation.
        assert_eq!(actual, [("A", "B", 9, Some(1)), ("A", "missing", 9, None)]);
        // Explicit links do not depend on the calendar: other dates reuse them.
        let mut cache = CandidateCache::default();
        assert!(!cache.candidates(&db, "", &["S".into()]).unwrap().1);
        assert!(
            cache
                .candidates(&db, "", &["different-calendar".into()])
                .unwrap()
                .1
        );
        assert!(cache.candidates(&db, "", &[]).unwrap().1);
        db.execute_batch(
            "CREATE TABLE trip_operations(trip_id TEXT,block_id TEXT);
          INSERT INTO trip_operations VALUES('A',NULL),('B',NULL);",
        )
        .unwrap();
        // Empty block metadata never forces a per-calendar query.
        let mut cache = CandidateCache::default();
        cache.candidates(&db, "", &["S".into()]).unwrap();
        assert!(cache.candidates(&db, "", &["other".into()]).unwrap().1);
    }
    #[test]
    fn keeps_next_service_day_clocks_and_original_sequences() {
        let (db, mut a, mut names) = fixture(
            &[85800, 86700],
            &[86400, 87600],
            &["2026-07-15", "2026-07-16"],
        );
        let links = compile(
            &load_candidates(&db, &["S".into()]).unwrap(),
            &mut a,
            &mut names,
        )
        .unwrap();
        assert_eq!(links.len(), 1);
        // Only the through run carries the calls; the linked trips keep their
        // identities and original sequences through its parts.
        assert_eq!(&*a.departure_seconds, &[85800, 86700]);
        assert_eq!(&*a.sequence, &[1, 2]);
        assert_eq!(&*a.trip_start, &[0, 0, 0, 2]);
        assert_eq!(links[&2][1].trip, 1);
        let part = &links[&2][1];
        assert_eq!(
            (0..part.len)
                .map(|j| links.sequence(part, j))
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(&*a.segment_run, &[0, 0]);
        assert_eq!(a.run_count, 1);
        assert_eq!(links.through(1, 1.), Some((2, 2., [2., 2.])));
    }
    #[test]
    fn parts_keep_skipped_and_consecutive_segment_numbers() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE trip_links(from_trip_id TEXT,to_trip_id TEXT,transfer_type INTEGER); INSERT INTO trip_links VALUES('A','B',4); CREATE TABLE connections(trip_id TEXT,stop_sequence INTEGER); INSERT INTO connections VALUES('A',10),('A',30),('B',4),('B',5);").unwrap();
        let mut names = TimetableNames::new(
            (0..5).map(|s| format!("s{s}")).collect::<Vec<_>>().into(),
            vec!["A".into(), "B".into()].into(),
            vec!["R".into(); 2].into(),
            vec!["0".into(); 2].into(),
            vec!["2026-07-15".into(); 2].into(),
        );
        let mut a = ServiceTimetableResult {
            stop_ids: vec![],
            departure_seconds: vec![100, 200, 400, 500].into(),
            arrival_seconds: vec![200, 300, 500, 600].into(),
            from_stop: vec![0, 1, 2, 3].into(),
            to_stop: vec![1, 2, 3, 4].into(),
            sequence: vec![10, 30, 4, 5].into(),
            segment_trip: vec![0, 0, 1, 1].into(),
            segment_run: vec![0, 0, 1, 1].into(),
            continuity_break: vec![1, 0, 1, 0].into(),
            can_board: vec![1; 4].into(),
            can_alight: vec![1; 4].into(),
            trip_start: vec![0, 2, 4].into(),
            trip_ids: vec![],
            route_ids: vec![],
            service_ids: vec![],
            direction_ids: vec![],
            trip_service_dates: vec![],
            run_count: 2,
            stop_count: 5,
        };
        let links = compile(
            &load_candidates(&db, &["S".into()]).unwrap(),
            &mut a,
            &mut names,
        )
        .unwrap();
        assert_eq!(&*a.sequence, &[1, 2, 3, 4]);
        let own = |index: usize| {
            let part = &links[&2][index];
            let numbers: Vec<_> = (0..part.len).map(|j| links.sequence(part, j)).collect();
            (part.trip, part.first, part.len, numbers)
        };
        assert_eq!(own(0), (0, 1, 2, vec![10, 30]));
        assert_eq!(own(1), (1, 3, 2, vec![4, 5]));
        // Only the trip that skips numbers keeps them.
        assert_eq!(links.numbers, [10, 30]);
        assert_eq!(links.through(0, 30.), Some((2, 2., [1., 2.])));
        assert_eq!(links.through(0, 10.5), Some((2, 1.5, [1., 2.])));
        assert_eq!(links.through(1, 5.), Some((2, 4., [3., 4.])));
        assert_eq!(links.through(0, 20.), None);
    }
    #[test]
    fn rejects_invalid_continuity_without_inventing_a_trip() {
        for (departures, arrivals, dates) in [
            ([100, 150], [200, 300], ["2026-07-15", "2026-07-15"]),
            ([100, 500], [200, 600], ["2026-07-15", "2026-07-17"]),
        ] {
            let (db, mut a, mut names) = fixture(&departures, &arrivals, &dates);
            assert!(
                compile(
                    &load_candidates(&db, &["S".into()]).unwrap(),
                    &mut a,
                    &mut names
                )
                .unwrap()
                .is_empty()
            );
            assert_eq!(a.run_count, 2);
        }
        let (db, mut a, mut names) = fixture(&[100, 200], &[200, 300], &["2026-07-15"; 2]);
        a.from_stop[1] = 0;
        assert_eq!(
            compile(
                &load_candidates(&db, &["S".into()]).unwrap(),
                &mut a,
                &mut names
            )
            .unwrap()
            .len(),
            1
        );
    }
    #[test]
    fn block_continuity_respects_calendar_endpoints_and_explicit_prohibition() {
        for (forbidden, other_date, other_stop) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let (db, mut a, mut names) = fixture(
                &[100, 220],
                &[200, 300],
                if other_date {
                    &["2026-07-15", "2026-07-16"]
                } else {
                    &["2026-07-15"; 2]
                },
            );
            db.execute_batch(
                "DELETE FROM trip_links;
              CREATE TABLE trips(trip_id TEXT,service_id TEXT);
              INSERT INTO trips VALUES('A','S'),('B','S');
              CREATE TABLE trip_operations(trip_id TEXT,block_id TEXT);
              INSERT INTO trip_operations VALUES('A','block'),('B','block');
              ALTER TABLE connections ADD COLUMN departure INTEGER;
              ALTER TABLE connections ADD COLUMN arrival INTEGER;
              UPDATE connections SET departure=100,arrival=200 WHERE trip_id='A';
              UPDATE connections SET departure=220,arrival=300 WHERE trip_id='B';",
            )
            .unwrap();
            if forbidden {
                db.execute("INSERT INTO trip_links VALUES('A','B',5)", [])
                    .unwrap();
            }
            if other_stop {
                a.from_stop[1] = 0;
            }
            let links = compile(
                &load_candidates(&db, &["S".into()]).unwrap(),
                &mut a,
                &mut names,
            )
            .unwrap();
            assert_eq!(
                links.len(),
                usize::from(!forbidden && !other_date && !other_stop)
            );
        }
    }
    #[test]
    fn block_candidates_keep_duplicate_and_overlap_guards() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE trips(trip_id TEXT PRIMARY KEY,service_id TEXT);
          CREATE TABLE trip_operations(trip_id TEXT PRIMARY KEY,block_id TEXT);
          CREATE TABLE connections(trip_id TEXT,stop_sequence INTEGER,departure INTEGER,arrival INTEGER);").unwrap();
        for (id, block, service, departure, arrival) in [
            ("A", "valid", "S", 100, 200),
            ("B", "valid", "S", 200, 300),
            ("C", "valid", "S", 400, 500),
            ("D", "duplicate", "S", 100, 200),
            ("E", "duplicate", "S", 100, 150),
            ("F", "duplicate", "S", 250, 300),
            ("G", "overlap", "S", 100, 500),
            ("H", "overlap", "S", 200, 250),
            ("I", "overlap", "S", 300, 350),
            ("J", "overlap", "S", 550, 600),
            ("K", "overlap", "S", 650, 700),
            ("L", "valid", "other", 200, 300),
            ("M", "valid", "other", 400, 500),
        ] {
            db.execute("INSERT INTO trips VALUES(?,?)", (id, service))
                .unwrap();
            db.execute("INSERT INTO trip_operations VALUES(?,?)", (id, block))
                .unwrap();
            db.execute(
                "INSERT INTO connections VALUES(?,1,?,?)",
                (id, departure, arrival),
            )
            .unwrap();
        }
        let candidates = load_candidates(&db, &["S".into()]).unwrap();
        let mut pairs: Vec<_> = candidates
            .all()
            .map(|c| (c.from.as_str(), c.to.as_str()))
            .collect();
        pairs.sort_unstable();
        assert_eq!(pairs, [("A", "B"), ("B", "C"), ("J", "K")]);
        // Each service's continuations are independent and cached: another
        // calendar reuses the explicit links and queries only its own service.
        let mut cache = CandidateCache::default();
        let (_, reused) = cache.candidates(&db, "", &["S".into()]).unwrap();
        assert!(!reused);
        let (other, reused) = cache.candidates(&db, "", &["other".into()]).unwrap();
        assert!(!reused);
        let (both, reused) = cache
            .candidates(&db, "", &["other".into(), "S".into()])
            .unwrap();
        assert!(reused);
        assert!(Arc::ptr_eq(&other.explicit, &both.explicit));
        assert_eq!(both.all().count(), 4);
        let other: Vec<_> = other.all().collect();
        assert_eq!(other.len(), 1);
        assert_eq!((&*other[0].from, &*other[0].to), ("L", "M"));
    }

    #[test]
    fn rejects_a_zero_time_cycle() {
        let (db, mut a, mut names) = fixture(&[100, 100], &[100, 100], &["2026-07-15"; 2]);
        a.from_stop = vec![0, 0].into();
        a.to_stop = vec![0, 0].into();
        db.execute("INSERT INTO trip_links VALUES('B','A',4)", [])
            .unwrap();
        assert!(
            compile(
                &load_candidates(&db, &["S".into()]).unwrap(),
                &mut a,
                &mut names
            )
            .is_err()
        );
    }

    /// Block inference from a retained compacted store equals its SQL lookup.
    #[test]
    fn stored_block_trips_infer_the_same_blocks() {
        let path = std::env::temp_dir().join(format!(
            "vigo-linked-store-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE connections(departure INTEGER,arrival INTEGER,trip_id TEXT,route_id TEXT,
              service_id TEXT,direction_id TEXT,from_stop_id TEXT,to_stop_id TEXT,stop_sequence INTEGER,
              PRIMARY KEY(trip_id,stop_sequence)) WITHOUT ROWID;
            CREATE TABLE trips(trip_id TEXT PRIMARY KEY,service_id TEXT);
            CREATE TABLE trip_operations(trip_id TEXT PRIMARY KEY,block_id TEXT);",
        )
        .unwrap();
        for trip in 0..40u32 {
            let service = if trip % 3 == 0 { "weekend" } else { "weekday" };
            let block = (trip % 4 != 3).then(|| format!("block-{}", trip % 5));
            let id = format!("t{trip:02}");
            db.execute("INSERT INTO trips VALUES(?,?)", (&id, service))
                .unwrap();
            db.execute("INSERT INTO trip_operations VALUES(?,?)", (&id, &block))
                .unwrap();
            let start = 20_000 + trip * 900;
            for sequence in 1..=3u32 {
                let departure = start + sequence * 120;
                db.execute(
                    "INSERT INTO connections VALUES(?,?,?,'r',?,NULL,?,?,?)",
                    rusqlite::params![
                        departure,
                        departure + 100,
                        &id,
                        service,
                        format!("s{}", (trip + sequence) % 6),
                        format!("s{}", (trip + sequence + 1) % 6),
                        sequence * 2 + trip % 2,
                    ],
                )
                .unwrap();
            }
        }
        let store = path.to_str().unwrap();
        let services = ["weekday".to_owned(), "weekend".to_owned()];
        // A trip with no usable connections must not split a block. Recover
        // missing links before the compacted store can supply the trip bounds.
        db.execute_batch(
            "INSERT INTO trips VALUES('empty','weekday');
             INSERT INTO trip_operations VALUES('empty','block-1');",
        )
        .unwrap();
        let mut cache = CandidateCache::default();
        cache.prefetch(&path);
        let mut recovered = cache
            .prepare_first(&path, &services[..1], None)
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        let (weekday, reused) = recovered.candidates(&db, store, &services[..1]).unwrap();
        assert!(reused);
        assert!(weekday.all().next().is_some());
        assert!(weekday.all().all(|c| c.from != "empty" && c.to != "empty"));
        // A request covering a second calendar must still fill the gap.
        assert!(!recovered.candidates(&db, store, &services).unwrap().1);
        vigo_format::read_service_timetable(vigo_format::ServiceTimetableInput {
            store_path: store.into(),
            stop_ids: vec![],
            service_ids: services.to_vec(),
            has_connection_permissions: false,
            segment_count: None,
            service_instances: None,
            maximum_departure_seconds: None,
        })
        .unwrap();
        let explicit = Explicit::default();
        // Candidate order within a calendar is part of the result.
        let key = |links: HashMap<String, Vec<Candidate>>| {
            links
                .into_iter()
                .map(|(service, links)| {
                    let links: Vec<_> = links
                        .into_iter()
                        .map(|c| (c.from, c.to, c.terminal, c.first))
                        .collect();
                    (service, links)
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        for services in [&services[..], &services[..1]] {
            assert!(vigo_format::stored_block_trips(store, services).is_some());
            let stored = key(infer_block_links(&db, store, services, &explicit).unwrap());
            let queried = key(infer_block_links(&db, "", services, &explicit).unwrap());
            assert_eq!(stored.len(), services.len());
            assert_eq!(stored, queried);
        }
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}
