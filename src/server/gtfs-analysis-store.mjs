import { nativeNetworkOverview, nativeRoutePatterns } from './native-routing-kernel.mjs'
import { DatabaseSync } from 'node:sqlite'
import { haversineKm } from './geometry-utils.mjs'
import { numeric } from './number-utils.mjs'
import { routeDisplayLongName, routePreviewColor } from './route-presentation.mjs'
import { serviceDayForDate } from './service-day.mjs'
import { readerBusyTimeoutMs } from './sqlite-readers.mjs'

function validCoordinate(coordinate) {
  return Array.isArray(coordinate)
    && coordinate.length === 2
    && Number.isFinite(coordinate[0])
    && Number.isFinite(coordinate[1])
    && coordinate[0] >= -180
    && coordinate[0] <= 180
    && coordinate[1] >= -90
    && coordinate[1] <= 90
}

function median(values) {
  if (!values.length) return 0
  const ordered = [...values].sort((left, right) => left - right)
  const middle = Math.floor(ordered.length / 2)
  return ordered.length % 2
    ? ordered[middle]
    : (ordered[middle - 1] + ordered[middle]) / 2
}

function medianServiceHeadwayMinutes(departuresByServiceId) {
  const withinServiceGaps = [...departuresByServiceId.values()].flatMap((departures) => {
    const ordered = [...new Set(departures.map((value) => Math.round(value)))]
      .sort((left, right) => left - right)
    return ordered.slice(1)
      .map((value, index) => value - ordered[index])
      .filter((gap) => gap > 0 && gap <= 6 * 60 * 60)
  })
  return withinServiceGaps.length
    ? Math.max(1, Math.round(median(withinServiceGaps) / 60))
    : 0
}

function frequencyClass(headwayMinutes) {
  if (headwayMinutes > 0 && headwayMinutes <= 15) return 'high'
  if (headwayMinutes > 0 && headwayMinutes <= 30) return 'medium'
  return 'low'
}

function patternToken(value) {
  let hash = 2166136261
  for (const character of value) {
    hash ^= character.charCodeAt(0)
    hash = Math.imul(hash, 16777619)
  }
  return (hash >>> 0).toString(36)
}

// One native pass reads every trip of the routes and places their stops along
// the published shapes. Rebuild each pattern's calls as rows once; its trips
// differ only in service and clocks.
function readRoutePatterns(storePath, routeIds, services, tripIds) {
  const fields = ['stop_id', 'name', 'lat', 'lon', 'parent_station', 'location_type', 'platform_code']
  return JSON.parse(nativeRoutePatterns(storePath, routeIds, services ? [...services] : [], tripIds)).map(({ scanned, stops, shapes, patterns }) => {
    const row = ([from, to]) => Object.fromEntries([['from', from], ['to', to]].flatMap(([prefix, stop]) =>
      fields.map((field, index) => [`${prefix}_${field}`, stops[stop][index]])))
    return { scanned, shapes, patterns: patterns.map(pattern => ({ ...pattern, rows: pattern.calls.map(row) })) }
  })
}

function patternService(pattern) {
  const windows = new Map(pattern.windows)
  const departuresByServiceId = new Map(pattern.services.map(id => [id, []]))
  let firstDepartureSeconds = Number.POSITIVE_INFINITY
  let lastArrivalSeconds = Number.NEGATIVE_INFINITY
  let serviceSeconds = 0
  pattern.trips.forEach(([service, first, last], index) => {
    const departures = departuresByServiceId.get(pattern.services[service])
    for (const [start, headway, count] of windows.get(index) ?? [[first, 0, 1]]) {
      for (let i = 0; i < count; i++) departures.push(start + i * headway)
      firstDepartureSeconds = Math.min(firstDepartureSeconds, start)
      lastArrivalSeconds = Math.max(lastArrivalSeconds, start + (count - 1) * headway + last - first)
    }
    serviceSeconds += Math.max(0, last - first)
  })
  return { departuresByServiceId, firstDepartureSeconds, lastArrivalSeconds, serviceSeconds }
}

function stopRecord(row, prefix) {
  const longitude = numeric(row[`${prefix}_lon`], NaN)
  const latitude = numeric(row[`${prefix}_lat`], NaN)
  if (!Number.isFinite(longitude) || !Number.isFinite(latitude)) return null
  return {
    id: String(row[`${prefix}_stop_id`]),
    name: String(row[`${prefix}_name`] || row[`${prefix}_stop_id`]),
    lon: longitude,
    lat: latitude,
    x: 0,
    y: 0,
    parentStationId: row[`${prefix}_parent_station`] || undefined,
    locationType: row[`${prefix}_location_type`] ?? 0,
    platformCode: row[`${prefix}_platform_code`] || undefined,
    routes: [],
    tripCount: 0,
    transferScore: 0,
  }
}

function tripPath(connectionRows) {
  const stops = []
  for (const [index, row] of connectionRows.entries()) {
    // Connections repeat the shared stop between edges, but two consecutive
    // calls at the same stop are separate timetable occurrences.
    if (index === 0 || connectionRows[index - 1].to_stop_id !== row.from_stop_id) {
      const from = stopRecord(row, 'from')
      if (from) stops.push(from)
    }
    const to = stopRecord(row, 'to')
    if (to) stops.push(to)
  }
  return stops
}

function mergeStop(stopMap, source, routeId, tripCount) {
  const stop = stopMap.get(source.id) ?? { ...source, routes: [], tripCount: 0, transferScore: 0 }
  if (!stop.routes.includes(routeId)) {
    stop.routes.push(routeId)
    stop.tripCount += tripCount
  }
  stopMap.set(stop.id, stop)
}

function finalizedStops(stopMap) {
  return [...stopMap.values()]
    .map((stop) => ({
      ...stop,
      transferScore: Math.min(100, stop.routes.length * 24 + Math.log10(Math.max(1, stop.tripCount)) * 18),
    }))
    .sort((left, right) => right.transferScore - left.transferScore || right.tripCount - left.tripCount || left.id.localeCompare(right.id))
}

function tableExists(db, table) {
  return Boolean(db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?").get(table))
}

function activeServiceIdsForDate(db, serviceDate) {
  if (!serviceDate) return null
  const normalized = String(serviceDate).trim()
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(normalized)
  if (!match) throw new Error('GTFS route analysis serviceDate must use YYYY-MM-DD.')
  const serviceDay = serviceDayForDate(normalized)
  const date = Number(`${match[1]}${match[2]}${match[3]}`)
  const parsed = new Date(`${normalized}T12:00:00Z`)
  const weekday = ['sunday', 'monday', 'tuesday', 'wednesday', 'thursday', 'friday', 'saturday'][parsed.getUTCDay()]
  const services = new Set()
  if (tableExists(db, 'calendar')) {
    for (const row of db.prepare(`
      SELECT service_id
      FROM calendar
      WHERE start_date<=? AND end_date>=? AND ${weekday}=1
    `).all(date, date)) services.add(String(row.service_id))
  }
  if (tableExists(db, 'calendar_dates')) {
    for (const row of db.prepare('SELECT service_id, exception_type FROM calendar_dates WHERE date=?').all(date)) {
      if (Number(row.exception_type) === 1) services.add(String(row.service_id))
      else if (Number(row.exception_type) === 2) services.delete(String(row.service_id))
    }
  }
  return { services, serviceDay, serviceDate: normalized }
}

const headwayWindows = (windows) => windows.map(([startSeconds, headwaySeconds, departures]) => ({ startSeconds, headwaySeconds, departures }))

function scheduledTripRecord([index, tripId, clocks, windows], pattern, stopIds, context) {
  const [service, first, last] = pattern.trips[index]
  // Keep the active trip visible to diagnostics even if its indexed edges
  // are disconnected; never interpolate a manufactured timetable across it.
  // Clocks hold each call's departure, its arrival at the next stop and sequence.
  const stopTimes = clocks.length ? stopIds.map((stopId, stop) => {
    const call = stop * 3
    const arrival = stop ? clocks[call - 2] : clocks[0]
    return {
      stopId,
      sequence: clocks[call + 2] ?? clocks[call - 1] + 1,
      arrivalMinutes: arrival / 60,
      departureMinutes: (clocks[call] ?? arrival) / 60,
      progress: pattern.progress[stop],
    }
  }) : []
  return {
    tripId,
    serviceId: pattern.services[service],
    serviceDays: [context.serviceDay],
    routeId: context.routeId,
    patternId: context.patternId,
    directionId: pattern.directionId ?? undefined,
    firstDepartureMinutes: first / 60,
    lastArrivalMinutes: last / 60,
    ...(windows ? { frequencyWindows: headwayWindows(windows) } : {}),
    stopTimes,
  }
}

/** The points of a line sent as whole steps; see `line_steps` in route_patterns.rs. */
function lineCoordinates([scale, ...steps]) {
  const coordinates = []
  let lon = 0, lat = 0
  for (let index = 0; index < steps.length; index += 2) {
    if (!scale) { coordinates.push([steps[index], steps[index + 1]]); continue }
    lon += steps[index]
    lat += steps[index + 1]
    coordinates.push([lon / scale, lat / scale])
  }
  return coordinates
}

/**
 * The day of a pattern in the compact form: what trips share is said once. A
 * trip is its identifier, service, first departure and last arrival in seconds,
 * the stop sequences and the clocks it runs on, and its headway windows. Clocks
 * are arrival and departure at each stop, in seconds after the first departure.
 */
function compactSchedule(trips, pattern, stopIds) {
  const shared = () => {
    const known = new Map(), lists = []
    return { lists, index(values) {
      const key = values.join()
      let index = known.get(key)
      if (index === undefined) { known.set(key, index = lists.length); lists.push(values) }
      return index
    } }
  }
  const sequences = shared(), clocks = shared()
  const records = trips.map(([index, tripId, calls, windows]) => {
    const [service, first, last] = pattern.trips[index]
    const order = [], times = []
    if (calls.length) for (let stop = 0; stop < stopIds.length; stop += 1) {
      const call = stop * 3
      const arrival = stop ? calls[call - 2] : calls[0]
      order.push(calls[call + 2] ?? calls[call - 1] + 1)
      times.push(arrival - first, (calls[call] ?? arrival) - first)
    }
    return [tripId, service, first, last, sequences.index(order), clocks.index(times), ...(windows ? [headwayWindows(windows)] : [])]
  })
  return { services: pattern.services, progress: pattern.progress, sequences: sequences.lists, clocks: clocks.lists, trips: records }
}

// Locale-sensitive names/colors and UI ordering remain presentation concerns.
// SQLite traversal, geometry and service statistics are owned by Rust.
function presentNetworkOverview(serialized) {
  const overview = JSON.parse(serialized)
  for (const route of overview.routes) {
    const [short, long, first, last] = route._display
    delete route._display
    route.longName = routeDisplayLongName(short, long, [{ name: first }, { name: last }], route.id)
    route.color = routePreviewColor(route.color, route.id)
  }
  overview.stops.sort((a, b) => b.transferScore - a.transferScore || b.tripCount - a.tripCount || a.id.localeCompare(b.id))
  return overview
}

export async function readGtfsNetworkOverviewAsync(storePath, options = {}) {
  return presentNetworkOverview(await nativeNetworkOverview(storePath, String(options.sourceScope || '').trim()))
}

function resolveRouteService(db, routeId, sourceScope) {
  const route = db.prepare('SELECT route_id, short_name, long_name, route_type, color FROM routes WHERE route_id=?').get(routeId)
  if (!route) return null
  const scopeDelimiter = routeId.indexOf('\u001f')
  const routeSourceScope = scopeDelimiter > 0 ? routeId.slice(0, scopeDelimiter) : ''
  const effectiveSourceScope = routeSourceScope || sourceScope
  const serviceKey = scopeDelimiter > 0 ? routeId.slice(scopeDelimiter + 1) : routeId
  const tripCount = Number(db.prepare(
    'SELECT COUNT(*) AS count FROM trips INDEXED BY trips_route WHERE route_id=?',
  ).get(routeId)?.count ?? 0)
  return {
    source_scope: effectiveSourceScope,
    route_type: numeric(route.route_type, 3),
    service_key: serviceKey,
    representative_route_id: route.route_id,
    short_name: route.short_name,
    long_name: route.long_name,
    color: route.color,
    variant_count: 1,
    trip_count: tripCount,
  }
}

const pairMinutes = (seconds) => Number((Math.max(0, seconds ?? 0) / 60).toFixed(2))

function patternStopPairs(patternId, routeId, directionId, representativeRows, stops, pairSeconds, headwayMinutes, tripCount) {
  const stopById = new Map(stops.map((stop) => [stop.id, stop]))
  return representativeRows.map((row, index) => {
    const fromStop = stopById.get(String(row.from_stop_id))
    const toStop = stopById.get(String(row.to_stop_id))
    const fromCoordinate = fromStop ? [fromStop.lon, fromStop.lat] : null
    const toCoordinate = toStop ? [toStop.lon, toStop.lat] : null
    const distanceKm = fromCoordinate && toCoordinate ? haversineKm(fromCoordinate, toCoordinate) : 0
    const runtimeMinutes = Math.max(0, (pairSeconds[index] ?? 0) / 60)
    return {
      id: `${patternId}--segment-${index + 1}`,
      routeId,
      patternId,
      directionId: directionId ?? undefined,
      fromStopId: String(row.from_stop_id),
      toStopId: String(row.to_stop_id),
      fromStopName: String(row.from_name || row.from_stop_id),
      toStopName: String(row.to_name || row.to_stop_id),
      sequence: index + 1,
      tripCount,
      headwayMinutes,
      medianRuntimeMinutes: pairMinutes(pairSeconds[index]),
      distanceKm: Number(distanceKm.toFixed(3)),
      speedKph: runtimeMinutes > 0 ? Number((distanceKm / (runtimeMinutes / 60)).toFixed(1)) : 0,
      coordinates: fromCoordinate && toCoordinate ? [fromCoordinate, toCoordinate] : undefined,
    }
  })
}

export function readGtfsRouteAnalysis(storePath, routeId, options = {}) {
  return readGtfsRouteAnalyses(storePath, [routeId], options)[0]
}

/**
 * The analysis of each route, null for one the store lacks. Studio reads a
 * City's whole day at once in the `compact` form: lines as whole steps, a
 * `schedule` (see `compactSchedule`) for `scheduledTrips` with an object for
 * every stop time, and a pattern's median minutes between stops for
 * `stopPairs`. `src/app/scheduledTrips.ts` opens it.
 */
export function readGtfsRouteAnalyses(storePath, routeIds, options = {}) {
  const db = new DatabaseSync(storePath, { readOnly: true, timeout: readerBusyTimeoutMs })
  try {
    const sourceScope = String(options.sourceScope || '').trim()
    const services = routeIds.map((routeId) => resolveRouteService(db, String(routeId || '').trim(), sourceScope))
    const activeCalendar = activeServiceIdsForDate(db, options.serviceDate)
    const found = readRoutePatterns(storePath, services.flatMap((service) => service ? [service.representative_route_id] : []),
      activeCalendar?.services, Boolean(options.includeTripIds))
    return services.map((service) => service && routeAnalysis(service, found.shift(), activeCalendar, sourceScope, options))
  } finally {
    db.close()
  }
}

function routeAnalysis(service, { scanned: stopTimesScanned, patterns, shapes }, activeCalendar, sourceScope, options) {
  const resolvedSourceScope = String(service.source_scope || sourceScope).trim()
  const scopePrefix = resolvedSourceScope ? `${resolvedSourceScope}\u001f` : ''
  const localId = (id = '') => scopePrefix && id.startsWith(scopePrefix) ? id.slice(scopePrefix.length) : id
  const groups = patterns.map((pattern) => {
    const stops = tripPath(pattern.rows)
    const stopIds = stops.map((stop) => stop.id)
    const directionId = pattern.directionId ?? undefined
    return {
      pattern,
      // Equal stops and direction do not imply equal geometry: detours and
      // express variants can publish different shapes between those stops.
      signature: `${directionId ?? ''}\u001e${pattern.shapeId ?? ''}\u001e${stopIds.join('\u001f')}`,
      // The same pattern is analyzed in both a feed store and a merged
      // project store. Namespacing changes its IDs, not its branch identity.
      tokenSignature: `${directionId ?? ''}\u001e${localId(pattern.shapeId ?? '')}\u001e${stopIds.map(localId).join('\u001f')}`,
      directionId,
      tripCount: pattern.trips.length,
      representativeStops: stops,
      stopIds,
      ...patternService(pattern),
    }
  })

  const orderedGroups = groups.sort((left, right) => (
    right.tripCount - left.tripCount
    || String(left.directionId ?? '').localeCompare(String(right.directionId ?? ''))
    || left.signature.localeCompare(right.signature)
  ))
  const totalTrips = orderedGroups.reduce((sum, group) => sum + group.tripCount, 0)
  const stopMap = new Map()
  const stopPairs = []
  const routes = orderedGroups.map((group, index) => {
    const patternId = index === 0
      ? service.representative_route_id
      : `${service.representative_route_id}--pattern-${index + 1}-${patternToken(group.tokenSignature)}`
    const line = shapes[group.pattern.shapeId]
    const active = activeCalendar && group.pattern.active.sort(([left, leftId], [right, rightId]) =>
      group.pattern.trips[left][1] - group.pattern.trips[right][1] || leftId.localeCompare(rightId))
    const distanceKm = group.pattern.lineKm
    // A service_id defines one mutually compatible GTFS calendar. Pooling
    // departures across weekday, Saturday, Sunday, or seasonal calendars
    // creates artificial gaps that never occur on any service day. Pool
    // only the observed within-calendar gaps before taking the median.
    const headwayMinutes = medianServiceHeadwayMinutes(group.departuresByServiceId)
    const firstDepartureSeconds = Number.isFinite(group.firstDepartureSeconds) ? group.firstDepartureSeconds : 0
    const lastArrivalSeconds = Number.isFinite(group.lastArrivalSeconds) ? group.lastArrivalSeconds : firstDepartureSeconds
    const spanHours = Math.max(0, lastArrivalSeconds - firstDepartureSeconds) / 3600
    const averageRuntimeSeconds = group.tripCount ? group.serviceSeconds / group.tripCount : 0
    const route = {
      id: patternId,
      routeId: service.representative_route_id,
      patternId,
      directionId: group.directionId,
      shapeId: line && group.pattern.shapeId,
      routeType: numeric(service.route_type, 3),
      shortName: service.short_name || service.long_name || service.representative_route_id,
      longName: routeDisplayLongName(
        service.short_name,
        service.long_name,
        group.representativeStops,
        service.representative_route_id,
      ),
      color: routePreviewColor(service.color, service.representative_route_id),
      tripCount: group.tripCount,
      stopCount: group.representativeStops.length,
      headwayMinutes,
      spanHours: Number(spanHours.toFixed(2)),
      serviceHours: Number((group.serviceSeconds / 3600).toFixed(2)),
      serviceShare: totalTrips > 0 ? group.tripCount / totalTrips : 0,
      frequencyClass: frequencyClass(headwayMinutes),
      patternRank: index + 1,
      serviceVariantCount: orderedGroups.length,
      analysisServiceDate: activeCalendar?.serviceDate,
      geometrySource: line ? 'shape' : 'stop_sequence',
      distanceKm: Number(distanceKm.toFixed(2)),
      scheduledSpeedKph: averageRuntimeSeconds > 0 ? Number((distanceKm / (averageRuntimeSeconds / 3600)).toFixed(1)) : 0,
      firstDepartureMinutes: Number((firstDepartureSeconds / 60).toFixed(3)),
      lastArrivalMinutes: Number((lastArrivalSeconds / 60).toFixed(3)),
      stopPairCount: Math.max(0, group.representativeStops.length - 1),
      segmentCount: Math.max(0, group.representativeStops.length - 1),
      ...(options.includeTripIds ? { tripIds: group.pattern.tripIds } : {}),
      status: 'baseline',
      ...(options.compact && line ? { line: group.pattern.shapeId } : {
        coordinates: line ? lineCoordinates(line) : group.representativeStops.map((stop) => [stop.lon, stop.lat]).filter(validCoordinate),
      }),
      points: [],
      stopIds: group.stopIds,
      ...(active && options.compact
        ? { schedule: compactSchedule(active, group.pattern, group.stopIds) }
        : { scheduledTrips: active?.map((trip) => scheduledTripRecord(trip, group.pattern, group.stopIds,
          { serviceDay: activeCalendar.serviceDay, routeId: service.representative_route_id, patternId })) }),
    }
    for (const stop of group.representativeStops) mergeStop(stopMap, stop, patternId, group.tripCount)
    // Consecutive stops are the pairs unless a stop has no place or a trip is disconnected.
    if (options.compact && group.pattern.rows.length === group.stopIds.length - 1
      && group.pattern.rows.every((row, stop) => row.from_stop_id === group.stopIds[stop] && row.to_stop_id === group.stopIds[stop + 1])) {
      route.pairMinutes = group.pattern.rows.map((_, pair) => pairMinutes(group.pattern.pairSeconds[pair]))
    } else {
      stopPairs.push(...patternStopPairs(
        patternId,
        service.representative_route_id,
        group.directionId,
        group.pattern.rows,
        group.representativeStops,
        group.pattern.pairSeconds,
        headwayMinutes,
        group.tripCount,
      ))
    }
    return route
  })
  const stops = finalizedStops(stopMap)
  const drawn = (route) => Boolean(route.line) || route.coordinates.length >= 2

  return {
    schemaVersion: 'vigo.gtfs.route-analysis.v1',
    source: 'sqlite',
    representativeRouteId: service.representative_route_id,
    memberRouteIds: [service.representative_route_id],
    serviceKey: `${numeric(service.route_type, 3)}:${service.service_key}`,
    routes,
    ...(options.compact ? { lines: shapes } : {}),
    stops,
    stopPairs: options.compact ? stopPairs.map(({ id, patternId, fromStopId, toStopId, sequence, medianRuntimeMinutes }) => (
      { id, patternId, fromStopId, toStopId, sequence, medianRuntimeMinutes }
    )) : stopPairs,
    coverage: {
      rawRouteRows: 1,
      publicRouteIdentities: 1,
      tripsIndexed: totalTrips,
      stopTimesScanned,
      stopsIndexed: stops.length,
      stopPairsIndexed: orderedGroups.reduce((sum, { pattern }) => sum + pattern.rows.length, 0),
      capped: false,
      timetableDeferred: false,
      previewStrategy: 'sqlite-complete-route-analysis-v1',
      tripCountStrategy: 'exact-indexed',
      sourceScope: resolvedSourceScope || undefined,
      routeGeometryIndexed: routes.filter(drawn).length,
      routeGeometryComplete: routes.every(drawn),
      shapeGeometryIndexed: routes.filter((route) => route.geometrySource === 'shape').length,
    },
  }
}
