// Seconds after a trip's first departure are one character each: the code
// points from 1 up to the surrogates, then those from U+10000.
const LOW = 0xd800 - 1, HIGH = 0x10000
const seconds = (text) => Array.from(text, (character) => {
  const code = character.codePointAt(0)
  return code < HIGH ? code - 1 : code - (HIGH - LOW)
})
const bounds = (values) => values.reduce(([least, most], value) => [Math.min(least, value), Math.max(most, value)], [Infinity, -Infinity])

/** Whether the store keeps patterns and running times once (`docs/reference/city-format.md`). */
export function compactDepartures(db) {
  return db.prepare(`SELECT 1 FROM sqlite_schema WHERE type='table' AND name='connection_trips'
    AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type='view' AND name='connections')`).get() !== undefined
}

/**
 * Reads the timetable of a store trip by trip. `connections` gives the same
 * rows for both layouts; from a compact store this is several times faster.
 * - `calls(tripId)`: the departures in order
 * - `span(tripId)`: its first and last departure and last arrival, null without any
 */
export function departureReader(db) {
  if (!compactDepartures(db)) {
    const calls = db.prepare('SELECT departure, arrival, from_stop_id, to_stop_id, stop_sequence FROM connections WHERE trip_id=? ORDER BY stop_sequence')
    const span = db.prepare('SELECT MIN(departure) AS first, MAX(departure) AS last, MAX(arrival) AS end FROM connections WHERE trip_id=?')
    return {
      calls: (tripId) => calls.all(tripId),
      span: (tripId) => span.get(tripId),
    }
  }
  const trip = db.prepare('SELECT pattern, departure, departures, arrivals FROM connection_trips JOIN connection_times USING(profile) WHERE trip_id=?')
  const pattern = db.prepare('SELECT position, from_stop_id, to_stop_id, stop_sequence FROM connection_calls WHERE pattern=? ORDER BY stop_sequence')
  const start = db.prepare('SELECT profile, departure FROM connection_trips WHERE trip_id=?')
  const times = db.prepare('SELECT departures, arrivals FROM connection_times WHERE profile=?')
  const patterns = new Map(), runs = new Map()
  return {
    calls(tripId) {
      const row = trip.get(tripId)
      if (!row) return []
      let calls = patterns.get(row.pattern)
      if (!calls) patterns.set(row.pattern, calls = pattern.all(row.pattern))
      const departures = seconds(row.departures), arrivals = seconds(row.arrivals)
      return calls.map(({ position, from_stop_id, to_stop_id, stop_sequence }) => ({
        departure: row.departure + departures[position - 1], arrival: row.departure + arrivals[position - 1],
        from_stop_id, to_stop_id, stop_sequence,
      }))
    },
    span(tripId) {
      const row = start.get(tripId)
      if (!row) return { first: null, last: null, end: null }
      let run = runs.get(row.profile)
      if (!run) {
        const { departures, arrivals } = times.get(row.profile)
        runs.set(row.profile, run = [...bounds(seconds(departures)), bounds(seconds(arrivals))[1]])
      }
      return { first: row.departure + run[0], last: row.departure + run[1], end: row.departure + run[2] }
    },
  }
}
