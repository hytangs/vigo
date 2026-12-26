import { localDate, serviceEpoch, validDate } from './agencyClock.mjs'
export { localDate, serviceEpoch } from './agencyClock.mjs'
import { tripDirectory } from './tripDirectory.mjs'
import { DatabaseSync } from 'node:sqlite'
import { departureReader } from '../server/gtfs/departures.mjs'
import { WeightedLruCache } from '../server/weighted-lru-cache.mjs'

const separator = '\u001f'
export const rawId = (value) => String(value ?? '').split(separator).at(-1)
export const scopeOf = (value) => String(value ?? '').includes(separator) ? String(value).split(separator)[0] : ''
const dateToken = (date) => Number(String(date).replaceAll('-', ''))
const isoDate = (token) => token ? String(token).replace(/^(\d{4})(\d{2})(\d{2})$/, '$1-$2-$3') : null
export class AgencyContext {
  constructor(storePath, cityName) {
    this.storePath = storePath
    this.cityName = cityName
    this.db = new DatabaseSync(storePath, { readOnly: true, allowExtension: false })
    try {
      const metadata = Object.fromEntries(this.db.prepare('SELECT key,value FROM metadata').all().map(({ key, value }) => {
        try { return [key, JSON.parse(value)] } catch { return [key, value] }
      }))
      this.timezone = metadata.agencyTimezones?.length === 1 ? metadata.agencyTimezones[0] : null
      // How many days a service day's last trip can reach into.
      this.serviceDays = Math.ceil((metadata.maximumServiceTimeSeconds ?? this.db.prepare('SELECT MAX(arrival) AS latest FROM connections').get().latest) / 86400)
      this.routes = this.db.prepare('SELECT * FROM routes ORDER BY short_name, route_id').all()
      this.stops = this.db.prepare('SELECT * FROM stops ORDER BY name, stop_id').all()
      this.trips = tripDirectory(this.db)
      this.tripById = this.trips.byId
      this.tripIndex = this.trips.byRawId
      this.routeIndex = new Map(this.routes.map((route) => [route.route_id, route]))
      this.stopIndex = new Map(this.stops.map((stop) => [stop.stop_id, stop]))
      this.calendar = this.db.prepare('SELECT * FROM calendar').all()
      this.exceptions = this.db.prepare('SELECT * FROM calendar_dates').all()
      const dates = [...this.calendar.flatMap(row => [row.start_date, row.end_date]), ...this.exceptions.filter(row => row.exception_type === 1).map(row => row.date)]
      this.firstDate = dates.length ? dates.reduce((a, b) => Math.min(a, b), Infinity) : null
      this.lastDate = dates.length ? dates.reduce((a, b) => Math.max(a, b), -Infinity) : null
      this.frequencyTrips = new Set(this.db.prepare('SELECT DISTINCT trip_id FROM frequencies').all().map((row) => row.trip_id))
      this.scopes = this.trips.scopes()
      this.scopeDates = new Map(this.scopes.map(scope => {
        const dates = [...this.calendar.filter(row => scopeOf(row.service_id) === scope).flatMap(row => [row.start_date, row.end_date]), ...this.exceptions.filter(row => scopeOf(row.service_id) === scope && row.exception_type === 1).map(row => row.date)]
        return [scope, dates.length ? { first: dates.reduce((a, b) => Math.min(a, b), Infinity), last: dates.reduce((a, b) => Math.max(a, b), -Infinity) } : null]
      }))
      this.departures = departureReader(this.db)
      this.activeCache = new WeightedLruCache({ maxEntries: 16 })
      this.countCache = new WeightedLruCache({ maxEntries: 16 })
      this.earlierRuns = new WeightedLruCache({ maxEntries: 16 })
      this.tripCache = new WeightedLruCache({ maxEntries: 65_536, maxBytes: 32 * 1024 * 1024 })
      this.referenceCache = new WeightedLruCache({ maxEntries: 16_384, maxBytes: 16 * 1024 * 1024 })
    } catch (error) { this.db.close(); throw error }
  }

  close() { this.tripCache.clear(); this.activeCache.clear(); this.referenceCache.clear(); this.db.close() }

  activeServices(serviceDate) {
    const cached = this.activeCache.get(serviceDate)
    if (cached) return cached
    const token = dateToken(serviceDate)
    const weekday = ['sunday', 'monday', 'tuesday', 'wednesday', 'thursday', 'friday', 'saturday'][new Date(`${serviceDate}T12:00:00Z`).getUTCDay()]
    const active = new Set(this.calendar.filter((row) => row.start_date <= token && row.end_date >= token && row[weekday] === 1).map((row) => row.service_id))
    for (const row of this.exceptions) if (row.date === token) {
      if (row.exception_type === 1) active.add(row.service_id)
      if (row.exception_type === 2) active.delete(row.service_id)
    }
    this.activeCache.set(serviceDate, active)
    return active
  }

  // Whether a trip of an earlier service day still runs: past-midnight service
  // belongs to its original GTFS day, even once the calendar has ended.
  continues(scope, serviceDate, now) {
    const key = JSON.stringify([scope, serviceDate])
    let runs = this.earlierRuns.get(key)
    if (!runs) {
      const noon = Date.parse(`${serviceDate}T12:00:00Z`)
      runs = Array.from({ length: this.serviceDays }, (_, day) => new Date(noon - (day + 1) * 86_400_000).toISOString().slice(0, 10)).flatMap(date => {
        const epoch = serviceEpoch(date, this.timezone)
        return [...this.activeServices(date)].filter(service => scopeOf(service) === scope).flatMap(service => this.trips.ofService(service))
          .filter(trip => !this.frequencyTrips.has(trip.trip_id)).map(trip => this.departures.span(trip.trip_id))
          .filter(({ first }) => first !== null).map(({ first, end }) => ({ start: epoch + first, end: epoch + end }))
      })
      this.earlierRuns.set(key, runs)
    }
    return runs.some(run => run.start < now + 1 && run.end > now)
  }

  /** Trips of each line that has any on a service day: `{ route_id, trips }`. */
  scheduledTrips(serviceDate) {
    let counts = this.countCache.get(serviceDate)
    if (!counts) this.countCache.set(serviceDate, counts = this.trips.counts(this.activeServices(serviceDate)))
    return counts
  }

  coverage(epochSeconds = Date.now() / 1000) {
    const serviceDate = this.timezone ? localDate(epochSeconds, this.timezone) : null
    const token = dateToken(serviceDate)
    const first = this.firstDate, last = this.lastDate
    const active = serviceDate ? this.activeServices(serviceDate) : new Set()
    const activeScopes = new Set([...active].map(scopeOf))
    const sources = this.scopes.map(scope => {
      const bounds = this.scopeDates.get(scope)
      const covered = bounds && token >= bounds.first && token <= bounds.last
      return { scope, status: !bounds || !this.timezone ? 'unknown' : covered ? activeScopes.has(scope) ? 'scheduled_service' : 'no_service_today' : 'outside_dates' }
    })
    for (const source of sources) {
      if (source.status === 'outside_dates' && this.continues(source.scope, serviceDate, epochSeconds)) source.status = 'continuing_service'
    }
    const valid = sources.some(source => ['scheduled_service', 'no_service_today', 'continuing_service'].includes(source.status))
    const incomplete = sources.some(source => ['unknown', 'outside_dates'].includes(source.status))
    return { valid, timezone: this.timezone, serviceDate, firstDate: isoDate(first), lastDate: isoDate(last), activeServices: active.size, sources,
      message: !this.timezone ? 'A single agency timezone is required.' : !valid ? token > last && last ? 'This timetable has expired. Import current GTFS before connecting live feeds.' : 'No source timetable covers this time. Import current GTFS before connecting live feeds.'
        : incomplete ? 'Some source timetables are outside their supported dates. Only trips with valid source and service-day matches are compared.'
          : sources.some(source => source.status === 'continuing_service') ? 'Prior-day service continues past midnight.'
            : !active.size ? 'The timetable covers today; no service is scheduled for this date.' : 'Service dates and calendar exceptions cover today.' }
  }

  // Identity checks share admission rules without loading unrelated stop times.
  matchTripIdentity(record, defaultDate) {
    const serviceDate = record.startDate ? isoDate(record.startDate) : defaultDate
    if (!serviceDate || !validDate(serviceDate)) return { reason: 'Missing or invalid service date.' }
    if (!record.tripId) return { reason: 'No exact trip identity; the indexed connections do not establish an original trip start time.' }
    const candidates = (this.tripIndex.get(rawId(record.tripId)) ?? []).filter((trip) =>
      (!record.sourceScope || scopeOf(trip.trip_id) === record.sourceScope)
      && (!String(record.tripId).includes(separator) || trip.trip_id === record.tripId)
      && (!record.routeId || (String(record.routeId).includes(separator) ? trip.route_id === record.routeId : rawId(trip.route_id) === rawId(record.routeId)))
      && (record.directionId === undefined || String(trip.direction_id) === String(record.directionId))
      && this.activeServices(serviceDate).has(trip.service_id))
    if (candidates.length !== 1) return { reason: candidates.length ? 'Trip identity is ambiguous across source scopes.' : 'Trip is absent from active scheduled service.' }
    const trip = candidates[0]
    if (this.frequencyTrips.has(trip.trip_id)) return { reason: 'Frequency trip instances need a retained start-time model.' }
    return { trip, serviceDate }
  }

  matchTrip(record, defaultDate) {
    const match = this.matchTripIdentity(record, defaultDate)
    if (!match.trip) return match
    return { ...match, departures: this.tripDepartures(match.trip.trip_id), epoch: serviceEpoch(match.serviceDate, this.timezone) }
  }

  tripDepartures(tripId) {
    let rows = this.tripCache.get(tripId)
    if (!rows) {
      // SQLite returns its own copy of every stop identifier. Refer to the
      // stop's instead: a call then takes a header, five fields and its place.
      const named = id => this.stopIndex.get(id)?.stop_id ?? id
      rows = this.departures.calls(tripId).map(({ departure, arrival, from_stop_id, to_stop_id, stop_sequence }) =>
        ({ departure, arrival, from_stop_id: named(from_stop_id), to_stop_id: named(to_stop_id), stop_sequence }))
      this.tripCache.set(tripId, rows, { bytes: rows.length * 72 })
    }
    return rows
  }

  // Trips of the same route and direction on this service day, by identifier,
  // and what leaves each stop between `from` and `to`. A list holds calls and
  // the trips that make them in turn: the calls themselves belong to the trip
  // cache, so a stop costs two references per departure.
  routeDepartures(trip, serviceDate, from, to) {
    const route = JSON.stringify([trip.route_id, trip.direction_id]), key = `${serviceDate} ${route}`
    let day = this.referenceCache.get(key)
    if (!day) {
      const active = this.activeServices(serviceDate)
      const trips = this.trips.ofRoute(trip.route_id).filter(({ direction_id, service_id }) => direction_id === trip.direction_id && active.has(service_id))
        .map(({ trip_id, service_id }) => ({ trip_id, service_id, ...this.departures.span(trip_id) }))
        .sort((a, b) => a.trip_id < b.trip_id ? -1 : a.trip_id > b.trip_id ? 1 : 0)
      day = { trips, bytes: key.length * 2 + JSON.stringify(trips).length * 2 }
      Object.assign(day, { from: Infinity, to: -Infinity, stops: new Map(), calls: 0 })
    } else if (from >= day.from && to <= day.to) return day
    const runs = ({ first, last }, start, end) => first !== null && first <= end && last >= start
    // Later questions add only the trips they need. Start over once most of
    // those listed have ended, so a day never lists more than twice its need.
    const listed = day.trips.filter(trip => runs(trip, day.from, day.to))
    if (listed.length > 2 * listed.filter(trip => runs(trip, from, to)).length) {
      Object.assign(day, { from: Infinity, to: -Infinity, stops: new Map(), calls: 0 })
    }
    const start = Math.min(from, day.from), end = Math.max(to, day.to)
    for (const added of day.trips) {
      if (!runs(added, start, end) || runs(added, day.from, day.to)) continue
      for (const call of this.tripDepartures(added.trip_id)) {
        let stop = day.stops.get(call.from_stop_id)
        if (!stop) day.stops.set(call.from_stop_id, stop = { rows: [], sorted: true })
        stop.rows.push(call, added)
        stop.sorted = false
        day.calls++
      }
    }
    day.from = start
    day.to = end
    this.referenceCache.set(key, day, { bytes: day.bytes + day.calls * 16 + day.stops.size * 128 })
    return day
  }

  expectedDepartures(trip, stopId, serviceDate, from, to) {
    const stop = this.routeDepartures(trip, serviceDate, from, to).stops.get(stopId)
    if (!stop) return []
    if (!stop.sorted) {
      const pairs = Array.from({ length: stop.rows.length / 2 }, (_, i) => stop.rows.slice(i * 2, i * 2 + 2))
      stop.rows = pairs.sort(([a, x], [b, y]) => a.departure - b.departure || (x.trip_id < y.trip_id ? -1 : x.trip_id > y.trip_id ? 1 : a.stop_sequence - b.stop_sequence)).flat()
      stop.sorted = true
    }
    const { rows } = stop
    let low = 0, high = rows.length / 2
    while (low < high) {
      const middle = (low + high) >> 1
      if (rows[middle * 2].departure < from) low = middle + 1
      else high = middle
    }
    const found = []
    for (let i = low * 2; i < rows.length && rows[i].departure <= to; i += 2) {
      const { departure, stop_sequence } = rows[i], { trip_id, service_id } = rows[i + 1]
      found.push({ trip_id, service_id, departure, stop_sequence })
    }
    return found
  }

}
