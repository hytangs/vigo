import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { importTestModules } from './helpers/import-test-modules.mjs'
import { readGtfsRouteAnalyses, readGtfsRouteAnalysis } from '../src/server/gtfs-analysis-store.mjs'

const [{ scheduledVehiclesAtTime, scheduledVehicleDiagnostics, scheduledServiceEndMinutes }, { buildServiceVehicleFrame, serviceVehicleCount, serviceVehicleIsVisible }, { gtfsPatternTimetable }, { arrivalMinutes, departureMinutes, openRouteAnalysis }, { scopePreviewToFeed }, { scheduleBatches }] = await importTestModules('scheduledVehicles.ts', 'serviceVehicles.ts', 'app/gtfsPresentation.ts', 'app/scheduledTrips.ts', 'networkTruth.ts', 'app/networkSchedule.ts')

{
  // A day keeps one stop list, one list of times and one line for the trips and patterns that share them.
  const stopIds = ['A', 'B', 'C']
  const day = openRouteAnalysis({
    memberRouteIds: ['R'], lines: { L: [100000, 0, 0, 100000, 100000], M: [0, 1.5, 2.25, 1.75, 2.5] },
    routes: [
      { id: 'P', routeId: 'R', patternId: 'P', directionId: '0', stopIds, line: 'L', pairMinutes: [5, 3], schedule: {
        services: ['S'], progress: [0, 0.5, 1], sequences: [[1, 2, 3], []], clocks: [[0, 0, 300, 360, 540, 540], []],
        trips: [['T1', 0, 3600, 4140, 0, 0], ['T2', 0, 5400, 5940, 0, 0, [{ startSeconds: 5400, headwaySeconds: 600, departures: 2 }]], ['gap', 0, 0, 60, 1, 1]],
      } },
      { id: 'Q', routeId: 'R', stopIds, line: 'L' }, { id: 'M', stopIds, line: 'M' }, { id: 'N', stopIds, coordinates: [[0, 0], [1, 0]] },
    ],
    stops: [], stopPairs: [],
  })
  const [first, second, gap] = day.routes[0].scheduledTrips
  assert.equal(first.stops, second.stops)
  assert.equal(first.times, second.times)
  assert.deepEqual(first.stops[1], { stopId: 'B', sequence: 2, progress: 0.5 })
  assert.deepEqual([arrivalMinutes(second, 1), departureMinutes(second, 1), arrivalMinutes(second, 3)], [95, 96, null])
  assert.deepEqual([first.serviceId, first.directionId, first.firstDepartureMinutes, second.frequencyWindows.length], ['S', '0', 60, 1])
  assert.deepEqual([gap.stops, gap.times], [[], []], 'A disconnected trip shows no invented times')
  assert.deepEqual(day.routes.map((route) => route.coordinates), [[[0, 0], [1, 1]], [[0, 0], [1, 1]], [[1.5, 2.25], [1.75, 2.5]], [[0, 0], [1, 0]]])
  assert.equal(day.routes[0].coordinates, day.routes[1].coordinates)
  assert.equal('scheduledTrips' in day.routes[1], false, 'A pattern without a timetable still asks for one')
  assert.deepEqual(day.stopPairs, [
    { id: 'P--segment-1', patternId: 'P', fromStopId: 'A', toStopId: 'B', sequence: 1, medianRuntimeMinutes: 5 },
    { id: 'P--segment-2', patternId: 'P', fromStopId: 'B', toStopId: 'C', sequence: 2, medianRuntimeMinutes: 3 },
  ])
  const [scoped, scopedSecond] = scopePreviewToFeed({ id: 'feed', name: 'Feed' }, day).routes[0].scheduledTrips
  assert.deepEqual(scoped.stops.map((item) => item.stopId), ['feed::A', 'feed::B', 'feed::C'])
  assert.equal(scoped.stops, scopedSecond.stops)
  assert.equal(scoped.times, first.times)

  assert.deepEqual(scheduleBatches([...'abc'].map((routeId) => ({ feedId: 'one', routeId })).concat({ feedId: 'two', routeId: 'a' }), 2), [
    { feedId: 'one', routeIds: ['a', 'b'] }, { feedId: 'one', routeIds: ['c'] }, { feedId: 'two', routeIds: ['a'] },
  ])
}

/** The compact day, checked against the analysis with an object for every stop time. */
const readRouteAnalysis = (storePath, routeId, options = {}) => {
  const plain = readGtfsRouteAnalysis(storePath, routeId, options)
  const day = openRouteAnalysis(JSON.parse(JSON.stringify(readGtfsRouteAnalyses(storePath, [routeId], { ...options, compact: true })[0])), options.serviceDate)
  const read = (value) => JSON.parse(JSON.stringify(value))
  assert.deepEqual(read(day.routes.map(({ scheduledTrips, ...route }) => ({ ...route, scheduledTrips: scheduledTrips?.map(({ stops, times, ...trip }) => ({
    ...trip, stopTimes: stops.map((stop, index) => ({ ...stop, arrivalMinutes: arrivalMinutes({ ...trip, times }, index), departureMinutes: departureMinutes({ ...trip, times }, index) })),
  })) }))), read(plain.routes.map(({ scheduledTrips, ...route }) => ({ ...route, scheduledTrips: scheduledTrips?.map(({ serviceDays, ...trip }) => trip) }))))
  assert.deepEqual([...day.stopPairs].sort((a, b) => a.id.localeCompare(b.id)), plain.stopPairs.map(({ id, patternId, fromStopId, toStopId, sequence, medianRuntimeMinutes }) => (
    { id, patternId, fromStopId, toStopId, sequence, medianRuntimeMinutes })).sort((a, b) => a.id.localeCompare(b.id)))
  assert.deepEqual([read(day.stops), day.coverage.stopPairsIndexed], [read(plain.stops), plain.stopPairs.length])
  return day
}
const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'vigo-schedule-projection-'))
const storePath = path.join(directory, 'schedule.sqlite')
const serviceDate = '2026-09-12'
const near = (actual, expected, message) => assert(Math.abs(actual - expected) < 1e-6, `${message}: ${actual} != ${expected}`)

try {
  const db = new DatabaseSync(storePath)
  db.exec(`
    CREATE TABLE routes(route_id TEXT PRIMARY KEY, short_name TEXT, long_name TEXT, route_type INTEGER, color TEXT);
    CREATE TABLE trips(trip_id TEXT PRIMARY KEY, route_id TEXT, service_id TEXT, direction_id TEXT);
    CREATE INDEX trips_route ON trips(route_id, trip_id);
    CREATE TABLE stops(stop_id TEXT PRIMARY KEY, name TEXT, lat REAL, lon REAL, parent_station TEXT, location_type INTEGER, platform_code TEXT);
    CREATE TABLE connections(departure INTEGER, arrival INTEGER, trip_id TEXT, route_id TEXT, service_id TEXT, direction_id TEXT, from_stop_id TEXT, to_stop_id TEXT, stop_sequence INTEGER, PRIMARY KEY(trip_id, stop_sequence));
    CREATE TABLE trip_shapes(trip_id TEXT PRIMARY KEY, shape_id TEXT);
    CREATE TABLE shape_points(shape_id TEXT, sequence INTEGER, lat REAL, lon REAL, PRIMARY KEY(shape_id, sequence));
    CREATE TABLE calendar_dates(service_id TEXT, date INTEGER, exception_type INTEGER);
    INSERT INTO calendar_dates VALUES('ACTIVE', 20260912, 1);
  `)
  const stopInsert = db.prepare('INSERT INTO stops VALUES(?,?,?,?,NULL,0,NULL)')
  const stop = (id, lon, lat = 42) => stopInsert.run(id, `Stop ${id}`, lat, lon)
  stop('A', -71.01)
  stop('B', -71)
  stop('C', -70.99)
  stop('D', -70.98)
  stop('L', -71)
  stop('M', -70.99, 42.01)
  stop('OA', 0, -0.0001)
  stop('OB', 0.01, 0)
  stop('OC', 0.02, 0.01)
  stop('OD', 0.02, -0.01)
  const route = (id) => db.prepare('INSERT INTO routes VALUES(?,?,?,3,?)').run(id, id, id, '3377CC')
  const shape = (id, coordinates) => coordinates.forEach(([lon, lat], index) => (
    db.prepare('INSERT INTO shape_points VALUES(?,?,?,?)').run(id, index + 1, lat, lon)
  ))
  const trip = (id, routeId, shapeId, stops, start = 480) => {
    db.prepare('INSERT INTO trips VALUES(?,?,?,?)').run(id, routeId, 'ACTIVE', '0')
    db.prepare('INSERT INTO trip_shapes VALUES(?,?)').run(id, shapeId)
    stops.slice(1).forEach((to, index) => db.prepare('INSERT INTO connections VALUES(?,?,?,?,?,?,?,?,?)').run(
      (start + index * 12) * 60, (start + index * 12 + 10) * 60,
      id, routeId, 'ACTIVE', '0', stops[index], to, (index + 1) * 10,
    ))
  }
  route('SPARSE')
  shape('SPARSE', [[-71.02, 42], [-70.98, 42]])
  trip('SPARSE-TRIP', 'SPARSE', 'SPARSE', ['A', 'B', 'C'])
  trip('OVERNIGHT', 'SPARSE', 'SPARSE', ['A', 'B', 'C'], 1500)
  route('DETOUR')
  shape('DIRECT', [[-71.01, 42], [-70.99, 42]])
  shape('NORTH', [[-71.01, 42], [-71, 42.02], [-70.99, 42]])
  trip('DIRECT-TRIP', 'DETOUR', 'DIRECT', ['A', 'C'])
  trip('DETOUR-TRIP', 'DETOUR', 'NORTH', ['A', 'C'])
  route('LOOP')
  shape('LOOP', [[-71, 42], [-70.99, 42], [-70.99, 42.01], [-71, 42.01], [-71, 42]])
  trip('LOOP-TRIP', 'LOOP', 'LOOP', ['L', 'M', 'L'])
  route('OFFSHAPE-LOOP')
  shape('OFFSHAPE-LOOP', [[0, 0], [0.01, 0], [0.02, 0.01], [0, 0], [0.01, 0], [0.02, -0.01]])
  trip('OFFSHAPE-LOOP-TRIP', 'OFFSHAPE-LOOP', 'OFFSHAPE-LOOP', ['OA', 'OB', 'OC', 'OA', 'OB', 'OD'])
  route('REPEAT')
  trip('REPEAT-TRIP', 'REPEAT', 'DIRECT', ['A', 'A', 'C'])
  route('BROKEN')
  trip('BROKEN-TRIP', 'BROKEN', 'SPARSE', ['A', 'B', 'C'])
  db.prepare("UPDATE connections SET from_stop_id='C',to_stop_id='D' WHERE trip_id='BROKEN-TRIP' AND stop_sequence=20").run()
  route('FREQUENT')
  trip('TEMPLATE', 'FREQUENT', 'SPARSE', ['A', 'B', 'C'], 360)
  trip('FIXED', 'FREQUENT', 'SPARSE', ['A', 'B', 'C'], 720)
  db.exec(`
    CREATE TABLE headway_connections AS SELECT * FROM connections WHERE trip_id='TEMPLATE';
    DELETE FROM connections WHERE trip_id='TEMPLATE';
    CREATE TABLE frequencies(trip_id TEXT, start_time INTEGER, end_time INTEGER, headway_secs INTEGER, exact_times INTEGER);
    INSERT INTO frequencies VALUES ('TEMPLATE', 28800, 30000, 600, 0), ('TEMPLATE', 30000, 30660, 450, NULL),
      ('TEMPLATE', 89700, 90420, 600, 0), ('FIXED', 43200, 43800, 600, 1),
      ('SPARSE-TRIP', 28800, 30000, 300, 0);
  `)
  db.close()

  const frequent = readRouteAnalysis(storePath, 'FREQUENT', { serviceDate })
  const active = time => scheduledVehiclesAtTime(frequent, time, serviceDate)
  assert.equal(frequent.routes[0].scheduledTrips.length, 2, 'One stop-time sequence suffices for all six headway instances')
  assert.equal(active(361).length, 0, 'A template time is not an extra departure')
  assert.equal(active(499).length, 2)
  const boundary = active(500)
  assert.equal(boundary.length, 3, 'Two earlier buses are still running when the new window begins')
  assert.equal(new Set(boundary.map(v => v.id)).size, 3)
  assert.ok(boundary.every(v => v.frequencyBased && v.tripId === 'TEMPLATE'))
  const atB = boundary.find(v => v.currentStopId === 'B')
  assert.equal(atB.currentStopDepartureMinutes, 502)
  assert.equal(atB.nextStopArrivalMinutes, 512)
  assert.equal(atB.id, active(501).find(v => v.currentStopId === 'B').id)
  const frequencyCard = buildServiceVehicleFrame({ mode: 'schedule', preview: frequent, scheduledVehicles: [atB], realtimeSnapshot: null }).vehicles[0].card
  assert.equal(frequencyCard.journey.arrivalLabel, 'Estimated arrival')
  assert.equal(frequencyCard.journey.arrival, '08:32')
  assert.equal(active(531).length, 0)
  assert.equal(active(721).length, 1, 'An exact prepared trip is never expanded again')
  assert.ok(!active(721)[0].frequencyBased)
  assert.equal(active(1506).length, 2)
  assert.equal(scheduledServiceEndMinutes(frequent, serviceDate), 1527)
  assert.equal(gtfsPatternTimetable(frequent.routes[0]).tripCount, 7)
  assert.equal(gtfsPatternTimetable(frequent.routes[0]).spanLabel, '08:00–25:27')
  const offDay = readRouteAnalysis(storePath, 'FREQUENT', { serviceDate: '2026-09-13' })
  assert.equal(scheduledVehiclesAtTime(offDay, 500, '2026-09-13').length, 0)

  const sparse = readRouteAnalysis(storePath, 'SPARSE', { serviceDate })
  assert.equal(scheduledVehiclesAtTime(sparse, 490, serviceDate).length, 1, 'A prepared fixed trip without headway edges keeps its original departure')
  const sparseTrip = sparse.routes[0].scheduledTrips[0]
  sparseTrip.stops.forEach((stop, index) => near(stop.progress, [0.25, 0.5, 0.75][index], 'Stops project inside a sparse shape segment'))
  assert.deepEqual(sparseTrip.stops.map((stop) => stop.sequence), [10, 20, 21], 'Indexed source sequences are retained; terminal sequence uses the store successor convention.')
  const vehicle = scheduledVehiclesAtTime(sparse, 485, serviceDate)[0]
  near(vehicle.coordinate[0], -71.005, 'Movement follows time between projected stop positions')
  near(vehicle.progress, 0.25, 'Trip progress excludes shape tails beyond passenger stops')
  assert.equal(vehicle.state, 'moving')
  const dwell = scheduledVehiclesAtTime(sparse, 491, serviceDate)[0]
  near(dwell.coordinate[0], -71, 'Scheduled dwell stays at the stop')
  assert.equal(dwell.state, 'dwelling')
  assert.equal(dwell.currentStopId, 'B')
  assert.equal(dwell.currentStopDepartureMinutes, 492)
  assert.equal(dwell.nextStopId, 'C')
  assert.equal(scheduledVehiclesAtTime(sparse, 502, serviceDate)[0].state, 'arrived')
  assert.equal(scheduledVehiclesAtTime(sparse, 503, serviceDate).length, 0)
  assert.equal(scheduledVehiclesAtTime(sparse, 485, '2026-09-13').length, 0)

  const overnight = scheduledVehiclesAtTime(sparse, 1505, serviceDate)
  const overnightFrame = buildServiceVehicleFrame({ mode: 'schedule', preview: sparse, scheduledVehicles: overnight, realtimeSnapshot: null })
  assert.match(overnightFrame.vehicles[0].card.subtitle, /2026-09-12 25:05/)
  assert.equal(overnightFrame.vehicles[0].card.journey.arrival, '25:10')
  assert.equal(overnightFrame.vehicles[0].card.eyebrow, 'Schedule simulation')
  const dwellFrame = buildServiceVehicleFrame({ mode: 'schedule', preview: sparse, scheduledVehicles: [dwell], realtimeSnapshot: null })
  assert.match(dwellFrame.vehicles[0].card.subtitle, /At Stop B · Departs 08:12/)

  const detour = readRouteAnalysis(storePath, 'DETOUR', { serviceDate })
  assert.equal(detour.routes.length, 2, 'Different published shapes remain separate patterns even with identical stops and direction')
  const detourVehicles = new Map(scheduledVehiclesAtTime(detour, 485, serviceDate).map((entry) => [entry.tripId, entry]))
  near(detourVehicles.get('DIRECT-TRIP').coordinate[1], 42, 'Direct trip uses its own shape')
  near(detourVehicles.get('DETOUR-TRIP').coordinate[1], 42.02, 'Detour trip follows its published branch')
  const liveSnapshot = (vehicles) => ({
    fetchedAt: '2026-09-12T12:00:00Z', counts: { vehicles: vehicles.length, tripUpdates: 0, alerts: 0, other: 0 },
    vehicles: vehicles.map((vehicle) => ({ lon: -71, lat: 42, ...vehicle })), tripUpdates: [], alerts: [],
  })
  const liveBranches = buildServiceVehicleFrame({
    mode: 'live', preview: detour, scheduledVehicles: [],
    realtimeSnapshot: liveSnapshot([
      { id: 'LIVE-DIRECT', routeId: 'DETOUR', tripId: 'DIRECT-TRIP' },
      { id: 'LIVE-DETOUR', routeId: 'DETOUR', tripId: 'DETOUR-TRIP' },
      { id: 'LIVE-UNKNOWN', routeId: 'DETOUR', tripId: 'ADDED-UNKNOWN' },
    ]),
  })
  const directPattern = detour.routes.find((route) => route.shapeId === 'DIRECT')
  const detourPattern = detour.routes.find((route) => route.shapeId === 'NORTH')
  assert.equal(liveBranches.vehicles[0].routeFeatureId, directPattern.id)
  assert.equal(liveBranches.vehicles[1].routeFeatureId, detourPattern.id, 'Realtime trip membership selects its exact pattern rather than the first service route')
  assert.equal(liveBranches.vehicles[2].routeFeatureId, undefined, 'An unknown live trip must not inherit a representative branch')
  const branchPreview = { ...detour, routes: [detourPattern] }
  assert.equal(serviceVehicleCount(liveBranches, detourPattern, branchPreview), 1, 'Pattern counts include only known membership in the selected branch')
  assert.deepEqual(liveBranches.vehicles.filter((vehicle) => serviceVehicleIsVisible(vehicle, branchPreview, detourPattern.id)).map((vehicle) => vehicle.id), ['LIVE-DETOUR'])
  assert.equal(serviceVehicleCount(liveBranches, detourPattern, detour), 3, 'Full-service counts retain live vehicles with unknown branch membership')
  assert(liveBranches.vehicles.every((vehicle) => serviceVehicleIsVisible(vehicle, branchPreview)), 'Network mode retains every valid position')

  const scopedRoutes = (scope) => detour.routes.map((route) => ({
    ...route, id: `${scope}::${route.id}`, patternId: `${scope}::${route.patternId}`,
    scheduledTrips: route.scheduledTrips.map((trip) => ({ ...trip, patternId: `${scope}::${trip.patternId}` })),
  }))
  const multiFeed = { ...detour, routes: [...scopedRoutes('feed-a'), ...scopedRoutes('feed-b')] }
  const multiFeedFrame = buildServiceVehicleFrame({
    mode: 'live', preview: multiFeed, scheduledVehicles: [],
    realtimeSnapshot: liveSnapshot([
      { id: 'SCOPED', routeId: 'DETOUR', tripId: 'feed-b::DETOUR-TRIP' },
      { id: 'AMBIGUOUS', routeId: 'DETOUR', tripId: 'DETOUR-TRIP' },
      { id: 'SOURCE', sourceScope: 'feed-b', routeId: 'DETOUR', tripId: 'DETOUR-TRIP' },
      { id: 'CONTRADICTORY', routeId: 'feed-a::DETOUR', tripId: 'feed-b::DETOUR-TRIP' },
    ]),
  })
  assert.equal(multiFeedFrame.vehicles[0].routeFeatureId, `feed-b::${detourPattern.id}`, 'A scoped trip distinguishes same-ID services in multiple feeds')
  assert.equal(multiFeedFrame.vehicles[1].routeFeatureId, undefined, 'Ambiguous unscoped trips must not be assigned to the first feed')
  assert.equal(multiFeedFrame.vehicles[3].routeFeatureId, undefined, 'Contradictory feed scopes cannot establish branch membership')
  assert.equal(multiFeedFrame.vehicles[2].routeFeatureId, `feed-b::${detourPattern.id}`, 'Source metadata binds a raw GTFS-RT trip to its own timetable')
  const feedBPattern = multiFeed.routes.find((route) => route.id === `feed-b::${detourPattern.id}`)
  assert.equal(serviceVehicleCount(multiFeedFrame, feedBPattern, { ...multiFeed, routes: [feedBPattern] }), 2)
  const loop = readRouteAnalysis(storePath, 'LOOP', { serviceDate })
  assert.equal(loop.routes[0].scheduledTrips[0].stops.at(-1).progress, 1, 'A returning loop terminal projects after the intermediate stop')
  assert(Math.abs(scheduledVehiclesAtTime(loop, 491, serviceDate)[0].bearing - 270) < 1, 'A dwelling vehicle at a corner faces its departing segment')
  const offshapeLoop = readRouteAnalysis(storePath, 'OFFSHAPE-LOOP', { serviceDate })
  const offshapeProgress = offshapeLoop.routes[0].scheduledTrips[0].stops.map((stop) => stop.progress)
  assert(offshapeProgress[0] < 0.01 && offshapeProgress[2] < offshapeProgress[3], 'Whole-sequence alignment keeps a slightly offset origin on its first loop occurrence')
  assert(offshapeProgress.every((progress, index) => index === 0 || progress > offshapeProgress[index - 1]), 'Every ordered call on the repeated loop retains its own forward position')
  near(scheduledVehiclesAtTime(offshapeLoop, 502, serviceDate)[0].coordinate[0], 0.02, 'The first loop reaches C before revisiting A')
  near(scheduledVehiclesAtTime(offshapeLoop, 502, serviceDate)[0].coordinate[1], 0.01, 'The first loop reaches C before revisiting A')
  const repeat = readRouteAnalysis(storePath, 'REPEAT', { serviceDate })
  assert.deepEqual(repeat.routes[0].stopIds, ['A', 'A', 'C'], 'Consecutive calls at a repeated stop remain separate occurrences')
  assert.deepEqual(repeat.routes[0].scheduledTrips[0].stops.map((stop) => stop.progress), [0, 0, 1])
  const broken = readRouteAnalysis(storePath, 'BROKEN', { serviceDate })
  assert.equal(scheduledVehiclesAtTime(broken, 485, serviceDate).length, 0, 'Disconnected indexed edges cannot manufacture a continuous trip')
  assert.equal(scheduledVehicleDiagnostics(broken, [], 485, serviceDate).title, 'Vehicle path unavailable')

  const malformedCases = [
    { patternId: 'another-pattern' },
    { directionId: '1' },
    { stops: sparseTrip.stops.map((stop, index) => ({ ...stop, progress: index === 1 ? -0.2 : stop.progress })) },
    { times: sparseTrip.times.map((minutes, index) => (index === 3 ? 489 : minutes)) },
    { times: sparseTrip.times.map((minutes, index) => (index === 2 ? Number.NaN : minutes)) },
  ]
  for (const changes of malformedCases) {
    const malformed = { ...sparse, routes: [{ ...sparse.routes[0], scheduledTrips: [{ ...sparseTrip, ...changes }] }] }
    assert.equal(scheduledVehiclesAtTime(malformed, 485, serviceDate).length, 0, 'Invalid trip membership or timed progress must not yield a marker')
  }
  assert.deepEqual(scheduledVehiclesAtTime(sparse, Number.NaN, serviceDate), [])
  const malformedBounds = { ...sparse, routes: [{ ...sparse.routes[0], scheduledTrips: [
    { ...sparseTrip, tripId: 'INVALID-BOUNDS', firstDepartureMinutes: Number.NaN }, sparseTrip,
  ] }] }
  assert.equal(scheduledVehiclesAtTime(malformedBounds, 485, serviceDate).length, 1, 'One malformed trip bound must not poison the active-trip index for valid trips')
  const mixed = { ...sparse, routes: [...sparse.routes, ...broken.routes] }
  assert.equal(scheduledVehicleDiagnostics(mixed, scheduledVehiclesAtTime(mixed, 485, serviceDate), 485, serviceDate).tone, 'watch', 'Partial projection remains visible when some active trips cannot be located')

  const firstArrival = 1_788_000_000
  const nextArrival = firstArrival + 600
  const realtime = buildServiceVehicleFrame({
    mode: 'live', preview: sparse, scheduledVehicles: [],
    realtimeSnapshot: {
      fetchedAt: '2026-09-12T12:00:00Z', counts: { vehicles: 1, tripUpdates: 1, alerts: 0, other: 0 },
      vehicles: [{ id: 'LIVE', routeId: 'SPARSE', tripId: 'SPARSE-TRIP', lon: -71, lat: 42 }],
      tripUpdates: [{ tripId: 'SPARSE-TRIP', nextStopId: 'C', stopTimeUpdates: [
        { stopId: 'A', arrival: { time: firstArrival } },
        { stopId: 'C', arrival: { time: nextArrival } },
      ] }], alerts: [],
    },
  })
  assert.equal(realtime.vehicles[0].card.journey.arrival, new Date(nextArrival * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' }), 'Absent sequence fields must not match the wrong realtime stop update')
  const clock = Date.now() / 1000
  const pairVehicles = ['1816', '1867'].map((id, index) => ({ id, label: id, tripId: `trip-${id}`, routeId: 'SPARSE', startDate: '20260918', timestamp: clock, sourceFeedTimestamp: clock, lon: -71 + index / 1000, lat: 42 }))
  const bunchingFrame = buildServiceVehicleFrame({
    mode: 'live', preview: sparse, scheduledVehicles: [],
    realtimeSnapshot: { vehicles: pairVehicles, tripUpdates: [], alerts: [], counts: { vehicles: 2, tripUpdates: 0, alerts: 0, other: 0 } },
    operationalEvents: [{ type: 'bunching', severity: 'warning', vehicleId: '1867', tripId: 'trip-1867', routeId: 'SPARSE', serviceDate: '2026-09-18', observedAt: new Date(clock * 1000).toISOString(), stopId: 'A', evidence: { leadingVehicleId: '1816', tripIds: ['trip-1816', 'trip-1867'], observedHeadwaySeconds: 90, scheduledHeadwaySeconds: 600, predictedOrderReversed: true } }],
  })
  assert.deepEqual(bunchingFrame.vehicles.map(vehicle => vehicle.indicatorLabel), ['↔', '↔'], 'The shared map and line frame marks both bunching members')
  assert.equal(bunchingFrame.vehicles.flatMap(vehicle => vehicle.bunchingLinks).length, 1, 'Draw each pair link once')
  for (const vehicle of bunchingFrame.vehicles) {
    assert.match(vehicle.card.metrics.find(metric => metric.label.startsWith('Predicted at ')).label, /vehicles (1816 ↔ 1867|1867 ↔ 1816).*predicted trip order reversed/, 'Each vehicle card explains the same pair and its reversed prediction order')
  }
  console.log('Scheduled vehicle audit passed (shape variants, sparse shapes, dwell, loops, service dates, extended hours, malformed schedules, and realtime stop matching).')
} finally {
  await fs.rm(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
