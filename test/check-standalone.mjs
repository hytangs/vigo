// Node is the development fixture builder only. Every query executes the Rust
// binary with no PATH or NODE_PATH, against a portable, public synthetic City.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import crypto from 'node:crypto'
import { spawn, spawnSync, execFileSync } from 'node:child_process'
import { once } from 'node:events'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'

const root = path.resolve(import.meta.dirname, '..')
import { checkRealtimeTransfers } from './helpers/realtime-transfers.mjs'
import { standaloneBinary as binary } from './helpers/standalone-runtime.mjs'
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-rust-check-'))
const city = path.join(directory, 'city')
const env = { PATH: '', NODE_PATH: '', VIGO_API_TOKEN: 'standalone-test-token-12345', RAYON_NUM_THREADS: '2' }
const base = { requireTransitRide: true, serviceDate: '2026-07-15', time: '07:55', origin: { stopId: 'A' }, destination: { stopId: 'B' }, maxWalkKm: 0.2 }
let count = 0
let server
const invoke = (kind, request, extra = []) => spawnSync(binary, [kind, '--city', city, ...(kind === 'info' ? [] : ['--request', '-']), ...extra], { input: JSON.stringify({ ...(['route', 'matrix'].includes(kind) ? { requireTransitRide: true } : {}), ...request, diagnostics: "trace" }), env, encoding: 'utf8', maxBuffer: 32 * 1024 * 1024 })
function run(kind, request) {
  const p = invoke(kind, request)
  assert.equal(p.status, 0, p.stderr)
  count++
  const result = JSON.parse(p.stdout)
  return result.trace ?? result
}
function rejects(kind, request, pattern) {
  const p = invoke(kind, request)
  assert.equal(p.status, 2)
  assert.match(p.stderr, pattern)
  count++
}
function fingerprint(directory) {
  const hash = crypto.createHash('sha256')
  const visit = location => {
    for (const name of fs.readdirSync(location).sort()) {
      const file = path.join(location, name)
      if (fs.statSync(file).isDirectory()) visit(file)
      else { hash.update(path.relative(directory, file)); hash.update(fs.readFileSync(file)) }
    }
  }
  visit(directory)
  return hash.digest('hex')
}
try {
  const { gtfsPath, osmPath } = await writeCliFixtureInputs(directory)
  execFileSync(process.execPath, [path.join(root, 'public/vigo.mjs'), 'build', `--gtfs=${gtfsPath}`, `--osm=${osmPath}`, `--output=${city}`], { stdio: ['ignore', 'ignore', 'pipe'] })
  const original = fingerprint(city)
  assert.equal(run('info', {}).schema, 'vigo.info.v1')
  for (const operation of ['street.prepare', 'drive.prepare']) {
    const preparation = run('native', { operation }).result
    assert.equal(preparation.ready, true)
    assert.equal(preparation.journeys, undefined)
  }
  const prepared = run('native', { operation: 'timetable.prepare', serviceDate: base.serviceDate, time: '08:00' })
  assert.equal(prepared.result.ready, true)
  assert.equal(prepared.result.journeys, undefined, 'Preparation activates data without running a route')
  const publicRoute = JSON.parse(invoke('route', base).stdout)
  assert.equal(publicRoute.meta.queryFingerprint, publicRoute.trace.queryFingerprint,
    'Public metadata and Studio detailed traces share the engine query identity')
  const alternativesIdentity = JSON.parse(invoke('route', { ...base, alternatives: 2 }).stdout)
  assert.notEqual(publicRoute.meta.queryFingerprint, alternativesIdentity.meta.queryFingerprint)
  const forward = run('route', base)
  assert.equal(forward.status, 'ready')
  assert.equal(forward.diagnostics.native.journeys, null, 'Route diagnostics must not duplicate the materialized journey')
  assert.equal(forward.arrivalMinutes, 510)
  assert.deepEqual(forward.legs.filter(l => l.kind === 'ride').map(l => l.tripId), ['T1', 'T2'])
  assert.equal(run('route', { ...base, time: '08:30', timePreference: 'arrive_by' }).departureMinutes, 480)
  assert.equal(run('route', { ...base, maxTransfers: 0 }).status, 'blocked')
  assert.equal(run('route', { ...base, minimumTransferBufferMinutes: 6 }).status, 'blocked')
  // A retained scenario view takes each request's buffer, like any timetable.
  const unrelated = { id: 'reverse', name: 'Reverse', services: [{ id: 'reverse', name: 'Reverse', operation: 'add', timeModel: 'preserve-scheduled',
    scheduleMode: 'frequency', bidirectional: false, stops: [{ stopId: 'B' }, { stopId: 'X' }], startMinutes: 475, endMinutes: 600, headwayMinutes: 5, segmentRuntimeMinutes: [5] }] }
  const buffered = spawnSync(binary, ['stream', '--city', city, '--stream-output=detailed'], { env, encoding: 'utf8',
    input: [0, 6, 0].map(minimumTransferBufferMinutes => JSON.stringify({ kind: 'route', ...base, scenario: unrelated, minimumTransferBufferMinutes })).join('\n') + '\n' })
  assert.deepEqual(buffered.stdout.trim().split('\n').map(line => JSON.parse(line).trace.status), ['ready', 'blocked', 'ready'])
  assert.equal(run('route', { ...base, minimumTransferBufferMinutes: 5, allowStreetTransfers: false }).status, 'ready')
  assert.equal(run('route', { ...base, serviceDate: '2026-07-19' }).status, 'blocked')
  const coordinate = { ...base, origin: { coordinate: [-77.05, 38.9] }, destination: { coordinate: [-77.03, 38.91] } }
  assert.equal(run('route', coordinate).arrivalMinutes, forward.arrivalMinutes)
  assert.equal(run('route', { ...coordinate, disableCache: true }).arrivalMinutes, forward.arrivalMinutes)
  for (const timePreference of ['depart_at', 'arrive_by']) {
    const noAccess = { ...coordinate, timePreference, time: '08:30', maxWalkKm: .01,
      origin: { coordinate: [-77.0498, 38.9001] }, destination: { coordinate: [-77.0495, 38.90025] } }
    const transit = run('route', { ...noAccess, requireTransitRide: true })
    assert.equal(transit.status, 'blocked')
    assert.equal(transit.reason, 'no_access')
    assert.equal(transit.diagnostics.native.scannedDepartures, 0, 'Empty access cannot board transit')
    const fallback = run('route', { ...noAccess, requireTransitRide: false })
    assert.equal(fallback.status, 'ready', 'No transit access must still allow the requested direct-walk comparison')
    assert.equal(fallback.mode, 'walk')
  }
  // Policy composition must preserve independently queried direct/transit/walk results.
  for (const timePreference of ['depart_at', 'arrive_by']) {
    const q = { ...coordinate, timePreference, time: timePreference === 'arrive_by' ? '08:30' : '07:55', requireTransitRide: false, allowLongWalk: true, maxStreetKm: 5 }
    const composed = run('route', { ...q, journeyPolicy: 'alternatives-v1', sharedLegs: true })
    const choices = [composed, ...(composed.choices || [])].filter(p => p.status === 'ready')
    for (const options of [{}, { maxTransfers: 0, requireTransitRide: true }, { mode: 'walk' }]) {
      const independent = run('route', { ...q, ...options })
      if (independent.status === 'ready') assert(choices.some(p => p.arrivalMinutes === independent.arrivalMinutes &&
        p.departureMinutes === independent.departureMinutes && p.mode === independent.mode), 'Independent witness retained')
    }
    if (timePreference === 'depart_at' && composed.status === 'ready') {
      // The planner offers the latest departure that still makes its earliest arrival.
      const { time: _time, ...rest } = q
      const latest = run('route', { ...rest, timePreference: 'arrive_by', timeMinutes: composed.arrivalMinutes, requireTransitRide: true })
      if (latest.status === 'ready' && latest.departureMinutes > composed.departureMinutes)
        assert(choices.some(p => p.departureMinutes >= latest.departureMinutes && p.arrivalMinutes <= composed.arrivalMinutes),
          'A later departure for the same arrival is offered')
      assert(choices.every(p => p.expandedWalkingLimitKm || p.arrivalMinutes > composed.arrivalMinutes
        || p.departureMinutes <= composed.departureMinutes || p.legs.every(l => l.kind !== 'ride')),
        'The primary journey leaves latest among equal arrivals')
    }
    const noWalk = run('route', { ...q, maxWalkKm: 0, allowLongWalk: false, journeyPolicy: 'alternatives-v1' })
    assert([noWalk, ...(noWalk.choices || [])].every(p => p.status !== 'ready' || p.legs.some(l => l.kind === 'ride')))
  }
  rejects('route', { ...base, journeyPolicy: 'unknown' }, /journeyPolicy/)
  rejects('route', { ...base, journeyPolicy: 'alternatives-v1', alternatives: 2 }, /owns alternatives/)
  const walk = run('route', { ...coordinate, mode: 'walk' })
  for (const timePreference of ['depart_at', 'arrive_by']) {
    const walkOnly = { ...coordinate, mode: 'walk', allowLongWalk: false,
      maxWalkKm: 0.01, maxStreetKm: 50, timePreference }
    const unrestricted = run('route', { ...walkOnly, allowLongWalk: true })
    const restricted = run('route', walkOnly)
    assert.equal(restricted.status, 'ready', 'Transit access limits must not constrain Walk mode')
    assert.equal(restricted.durationMinutes, unrestricted.durationMinutes)
    assert.equal(run('route', { ...walkOnly, maxWalkKm: 0 }).status, 'ready')
    for (const maxStreetKm of [0, 0.001, 0.049]) {
      rejects('route', { ...walkOnly, maxStreetKm }, /maxStreetKm/)
      rejects('matrix', { ...walkOnly, maxStreetKm, origin: undefined, destination: undefined,
        origins: [coordinate.origin], destinations: [coordinate.destination] }, /maxStreetKm/)
    }
    assert.equal(run('route', { ...walkOnly, maxStreetKm: 0.05 }).status, 'blocked')
    assert.equal(run('route', { ...walkOnly, horizonMinutes: 1 }).durationMinutes, restricted.durationMinutes,
      'A transit scan horizon must not shorten an explicit Walk route')
    assert.equal(run('route', { ...walkOnly, via: [{ stopId: 'X' }] }).status, 'ready')
    const walkingMatrix = run('matrix', { ...walkOnly, horizonMinutes: 1, origin: undefined, destination: undefined,
      origins: [coordinate.origin], destinations: [coordinate.destination] })
    assert(Math.abs(walkingMatrix.durationsMinutes[0][0] - restricted.durationMinutes) < 1e-6)
    assert.equal(run('route', { ...walkOnly, mode: 'transit', requireTransitRide: false,
      serviceDate: '2026-07-19' }).status, 'blocked', 'Transit must retain the direct-walk limit')
  }
  const longBound = run('route', { ...coordinate, mode: 'walk', maxStreetKm: 1000, walkSpeedKph: 1, time: '00:00', timePreference: 'arrive_by' })
  assert.equal(longBound.status, 'ready', 'A large walk bound must not overflow the internal service clock')
  const drive = run('route', { ...coordinate, mode: 'drive' })
  const driveAccess = { ...coordinate, mode: 'drive', maxWalkKm: 1.2,
    origin: { coordinate: [-77.0502, 38.9001] }, destination: { coordinate: [-77.0298, 38.9101] } }
  for (const timePreference of ['depart_at', 'arrive_by']) {
    const slow = run('route', { ...driveAccess, timePreference, walkSpeedKph: 2 })
    const fast = run('route', { ...driveAccess, timePreference, walkSpeedKph: 4 })
    assert.equal(slow.status, 'ready')
    assert.deepEqual(slow.legs.map(l => l.kind), ['walk', 'drive', 'walk'])
    assert(slow.durationMinutes > fast.durationMinutes)
    assert.equal(slow.legs[1].durationMinutes, fast.legs[1].durationMinutes)
    for (const index of [0, 2]) assert(Math.abs(slow.legs[index].durationMinutes - 2 * fast.legs[index].durationMinutes) < 1e-6)
    const matrix = run('matrix', { ...driveAccess, timePreference, walkSpeedKph: 2,
      origin: undefined, destination: undefined, origins: [driveAccess.origin], destinations: [driveAccess.destination] })
    // Drive matrices quantize the two road-access walks to centiseconds.
    assert(Math.abs(matrix.durationsMinutes[0][0] - slow.durationMinutes) <= 0.02 / 60, JSON.stringify({ timePreference, matrix: matrix.durationsMinutes, route: slow.durationMinutes, legs: slow.legs.map(l => ({ kind: l.kind, duration: l.durationMinutes, distance: l.distanceMeters })) }))
    assert.equal(run('route', { ...driveAccess, timePreference, maxWalkKm: 0 }).status, 'blocked')
    assert.equal(run('route', { ...driveAccess, timePreference, maxStreetKm: 0.05 }).status, 'blocked')
  }
  assert.equal(walk.status, 'ready')
  assert.equal(drive.status, 'ready')
  assert(drive.durationMinutes < walk.durationMinutes)
  assert.equal(run('route', { ...coordinate, requireTransitRide: false }).mode, 'walk')
  assert.equal(run('route', { ...coordinate, mode: 'walk', via: [{ stopId: 'X' }] }).segments.length, 2)
  for (const timePreference of ['depart_at', 'arrive_by']) {
    const via = run('route', { ...coordinate, mode: 'transit', via: [{ stopId: 'X' }],
      timePreference, time: timePreference === 'arrive_by' ? '08:30' : base.time, requireTransitRide: false })
    assert.equal(via.status, 'ready')
    assert(via.segments.some(segment => segment.mode === 'walk'),
      'Ordered Transit must allow a walking segment instead of forcing a boarding.')
    const allWalk = run('route', { ...coordinate, mode: 'walk', via: [{ stopId: 'X' }],
      timePreference, time: timePreference === 'arrive_by' ? '08:30' : base.time })
    const clock = (result, key) => result[key] + (Date.parse(result.clockDate ?? base.serviceDate) - Date.parse(base.serviceDate)) / 60_000
    assert(timePreference === 'arrive_by' ? clock(via, 'departureMinutes') + 1e-9 >= clock(allWalk, 'departureMinutes')
      : clock(via, 'arrivalMinutes') <= clock(allWalk, 'arrivalMinutes') + 1e-9, `The selected multi-stop result must be no worse in time than walking: ${JSON.stringify({direction: timePreference, via: [via.clockDate, via.departureMinutes, via.arrivalMinutes], walk: [allWalk.clockDate, allWalk.departureMinutes, allWalk.arrivalMinutes]})}`)
    assert(via.choices.some(choice => choice.mode === 'walk'), 'Retain the complete walking option')
    assert(via.diagnostics.orderedSearch.segmentQueries <= 9)
  }
  assert(run('route', { ...base, windowMinutes: 10 }).choices.length > 0)
  const matrix = run('matrix', { serviceDate: base.serviceDate, time: base.time, origins: [base.origin, { stopId: 'X' }], destinations: [base.destination], maxWalkKm: .2, includeJourneys: true })
  assert.deepEqual(matrix.durationsMinutes, [[35], [35]])
  assert.equal(matrix.journeys[0][0].arrivalMinutes, forward.arrivalMinutes)
  assert.equal(matrix.diagnostics.journeys, null, 'Matrix diagnostics must not duplicate every journey')
  assert.deepEqual(matrix.diagnostics.times, [510 * 60, 510 * 60], 'Native clock diagnostics remain available')
  for (const mode of ['transit', 'walk', 'drive']) {
    const q = { serviceDate: base.serviceDate, time: '08:30', timePreference: 'arrive_by', mode, origins: [coordinate.origin], destinations: [coordinate.destination], maxWalkKm: .2 }
    const m = run('matrix', q)
    assert(m.durationsMinutes[0][0] > 0)
  }
  const feedTimestamp = Math.floor(Date.now() / 1000)
  count += checkRealtimeTransfers(binary, city, base, env)
  const realtimeSnapshot = { incrementality: 'FULL_DATASET', feedTimestamp, tripUpdates: [{ tripId: 'T2', delaySeconds: 600 }] }
  assert.equal(run('route', { ...base, realtimeSnapshot }).arrivalMinutes, 520)
  assert.equal(run('route', { ...base, realtimeSnapshot: { feedTimestamp, tripUpdates: [{ tripId: 'T1', scheduleRelationship: 'CANCELED' }] } }).status, 'blocked')
  assert.equal(run('route', { ...base, realtimeSnapshot: { feedTimestamp, tripUpdates: ['T1', 'T2'].map(tripId => ({ tripId, scheduleRelationship: 'CANCELED' })) } }).status, 'blocked')
  const traffic = { observedAt: Date.now(), observations: [{ fromCoordinate: [-77.05, 38.9], toCoordinate: [-77.04, 38.905], delayFactor: 3 }] }
  const congested = run('route', { ...coordinate, mode: 'drive', traffic })
  assert(congested.durationMinutes > drive.durationMinutes)
  const reachQuery = { serviceDate: base.serviceDate, time: base.time, origin: coordinate.origin, maxWalkKm: 1.2, rasterSize: 48, cutoffsMinutes: [15, 30, 45], includeStreetEdges: true }
  const reach = run('reach', reachQuery)
  assert.equal(reach.surface.values.length, 48 * 48)
  assert.equal(reach.surface.fullValues.length, 48 * 48)
  // Both directions of each reached street interval count, including clipped edges.
  assert.equal(reach.diagnostics.surface.reachedEdgeCount, 4)
  assert.equal(reach.diagnostics.surface.edgeEvidenceTruncated, false)
  assert.equal(reach.surface.edges.schemaVersion, 'vigo.standalone.street-edges.v2')
  assert.equal(reach.surface.edges.endpoints.length, reach.surface.edges.count * 2)
  assert.equal(reach.surface.edges.durationMinutes.length, reach.surface.edges.count)
  assert(reach.areas.features.length > 0)
  assert.equal(run('reach', { ...reachQuery, mode: 'walk' }).stops.length, 0)
  // Without the display surface, only the reached extent's surface and areas remain.
  const reached = run('reach', { ...reachQuery, includeDisplaySurface: false })
  assert.equal(reached.surface.values, null)
  assert.deepEqual(reached.surface.fullValues, reach.surface.fullValues)
  assert.equal(reached.areas, undefined)
  assert.equal(reached.contours, undefined)
  assert.deepEqual(reached.fullAreas, reach.fullAreas)
  // Public output must not recreate an incomplete display grid for evidence.
  for (const evidence of [false, true]) {
    const publicReach = JSON.parse(invoke('reach', { ...reachQuery, includeDisplaySurface: false,
      includeNodes: evidence, includeStreetEdges: evidence }).stdout)
    assert.equal(publicReach.surface, undefined)
    assert.equal(publicReach.areas, undefined)
    assert.equal(publicReach.contours, undefined)
    assert.deepEqual(publicReach.fullSurface.valuesSeconds,
      reach.surface.fullValues.map(v => v === null ? null : Math.round(v * 60)))
    if (evidence) {
      assert.deepEqual(publicReach.fullSurface.edges, publicReach.trace.surface.edges)
      assert.deepEqual(publicReach.fullSurface.nodes, publicReach.trace.surface.nodes)
      assert(publicReach.fullSurface.nodes.length > 0)
    } else {
      assert.equal(publicReach.fullSurface.nodes, undefined)
      assert.equal(publicReach.fullSurface.edges, undefined)
    }
  }
  const scenario = { services: [{ operation: 'add', timeModel: 'preserve-scheduled', stops: [base.origin, base.destination], startMinutes: 475, endMinutes: 600, headwayMinutes: 5, segmentRuntimeMinutes: [5] }] }
  const proposed = run('reach', { ...reachQuery, scenario })
  assert(proposed.stops.some(stop => stop.stopId === 'B' && stop.durationMinutes <= 5))
  const comparison = run('compare', { before: reach, after: proposed })
  assert(comparison.commonCells > 0)
  assert(comparison.meanChangeMinutes <= 0)
  const noBaseService = run('reach', { ...reachQuery, serviceDate: '2026-07-19', scenario })
  assert(noBaseService.stops.some(stop => stop.stopId === 'B' && stop.durationMinutes <= 5))
  const preserved = run('reach', { ...reachQuery, scenario: { services: [{ operation: 'replace', scheduleMode: 'preserve-trips', stops: [{ stopId: 'X' }, { stopId: 'B' }], scheduledTrips: [{ tripId: 'T2', departureSeconds: 495 * 60, arrivalOffsetsSeconds: [0, 600], departureOffsetsSeconds: [0, 600], canBoard: [1, 0], canAlight: [0, 1] }] }] } })
  assert(preserved.stops.some(stop => stop.stopId === 'B' && stop.durationMinutes <= 30))
  // Generated trips arrive, dwell, then depart, and never dwell at the terminus.
  const line = (dwellMinutes) => ({ id: 'line', name: 'Line', services: [{ id: 'line', name: 'Line', operation: 'add', scheduleMode: 'frequency',
    bidirectional: false, stops: [{ stopId: 'A' }, { stopId: 'X' }, { stopId: 'B' }], startMinutes: 475, endMinutes: 600, headwayMinutes: 10, dwellMinutes }] })
  const ride = (dwellMinutes, stopId) => run('route', { ...base, destination: { stopId }, scenario: line(dwellMinutes) }).arrivalMinutes
  assert.equal(ride(5, 'X'), ride(0, 'X'), 'Riders alight before the dwell')
  assert(Math.abs(ride(5, 'B') - ride(0, 'B') - 5) < 1e-9, 'One intermediate dwell and none at the terminus')
  // Frequency service runs on every service day, as scheduled service does:
  // the previous day's 05:00–25:00 runs continue after midnight, and the
  // next day's runs begin at its midnight.
  const daily = (startMinutes, endMinutes) => ({ id: 'daily', name: 'Daily', services: [{ id: 'daily', name: 'Daily', operation: 'add',
    scheduleMode: 'frequency', bidirectional: false, timeModel: 'preserve-scheduled', stops: [{ stopId: 'A' }, { stopId: 'B' }],
    startMinutes, endMinutes, headwayMinutes: 10, segmentRuntimeMinutes: [5] }] })
  const tail = run('route', { ...base, serviceDate: '2026-07-16', time: '00:20', scenario: daily(300, 1500) })
  assert.equal(tail.arrivalMinutes, 25, 'The previous service day’s 24:20 run')
  assert.equal(run('route', { ...base, time: '23:55', scenario: daily(0, 360) }).arrivalMinutes, 1445, 'The next service day’s 00:00 run')
  const night = run('reach', { ...reachQuery, serviceDate: '2026-07-16', time: '00:20', scenario: daily(300, 1500) })
  assert(night.stops.some(stop => stop.stopId === 'B' && stop.durationMinutes <= 15), 'Reach reaches the overnight tail too')
  // A kept trip of the previous service day runs on that day's clock and is
  // boarded on the query date after midnight; its calls before it are gone.
  const kept = (stops, trip) => ({ id: 'kept', name: 'Kept', services: [{ id: 'kept', name: 'Kept', operation: 'add',
    scheduleMode: 'preserve-trips', stops: stops.map(stopId => ({ stopId })), scheduledTrips: [{ serviceDayOffset: -1, ...trip }] }] })
  assert.equal(run('route', { ...base, serviceDate: '2026-07-16', time: '00:20', scenario: kept(['A', 'B'],
    { departureSeconds: 88_200, departureOffsetsSeconds: [0, 600], arrivalOffsetsSeconds: [0, 600] }) }).arrivalMinutes, 40,
  'The previous day’s 24:30 trip')
  const straddling = kept(['A', 'X', 'B'], { departureSeconds: 85_800, departureOffsetsSeconds: [0, 1_200, 2_400], arrivalOffsetsSeconds: [0, 1_200, 2_400] })
  assert.equal(run('route', { ...base, serviceDate: '2026-07-16', time: '00:05', origin: { stopId: 'X' }, scenario: straddling }).arrivalMinutes, 30,
    'A trip that left at 23:50 is boarded after midnight')
  assert.equal(run('route', { ...base, serviceDate: '2026-07-16', time: '00:00', destination: { stopId: 'X' }, scenario: straddling }).status, 'blocked',
    'Its calls before midnight are not offered')
  rejects('route', { ...base, scenario: kept(['A', 'B'], { departureSeconds: 0, departureOffsetsSeconds: [0, 60], arrivalOffsetsSeconds: [0, 60], serviceDayOffset: 4 }) },
    /serviceDayOffset must be an integer from -3 through 3/)
  rejects('route', { ...base, scenario: kept(['A', 'B'], { departureSeconds: 0, departureOffsetsSeconds: [0, 60], arrivalOffsetsSeconds: [0, 60], serviceDayOfset: -1 }) },
    /Unknown scheduledTrip field: serviceDayOfset/)
  const replacement = { operation: 'replace', scheduleMode: 'preserve-trips', stops: [{ stopId: 'X' }, { stopId: 'B' }],
    scheduledTrips: [{ tripId: 'T2', departureSeconds: 495 * 60, arrivalOffsetsSeconds: [0, 600], departureOffsetsSeconds: [0, 600] }] }
  rejects('reach', { ...reachQuery, scenario: { services: [replacement, replacement] } }, /T2 is replaced by more than one planned service/)
  rejects('reach', { ...reachQuery, serviceDate: '2026-07-19', scenario: { services: [replacement] } }, /T2 is not active on the service date/)
  // The fixture has no service after midnight, so no timetable holds the previous day's T2.
  rejects('reach', { ...reachQuery, serviceDate: '2026-07-16', scenario: { services: [{ ...replacement,
    scheduledTrips: replacement.scheduledTrips.map(trip => ({ ...trip, serviceDayOffset: -1 })) }] } }, /T2 is not active on 2026-07-15/)
  const places = run('native', { operation: 'places.describe', input: { longitudes: [-77.05, 0], latitudes: [38.9, 0] } }).result
  assert.deepEqual(places, { labels: ['Near Alpha', null], kinds: ['stop', null] })
  rejects('native', { operation: 'places.describe', input: { longitudes: [181], latitudes: [0] } }, /finite longitude/)
  rejects('native', { operation: 'places.describe', input: { longitudes: [0], latitudes: [] } }, /equal lengths/)
  rejects('native', { operation: 'places.describe', input: { longitudes: Array(257).fill(0), latitudes: Array(257).fill(0) } }, /at most 256/)
  const identifiers = run('native', { serviceDate: base.serviceDate, operation: 'timetable.identifiers' }).result
  assert.deepEqual(identifiers.stopIds, ['A', 'B', 'X'])
  const rawMatrix = run('native', { serviceDate: base.serviceDate, operation: 'timetable.matrix', input: {
    originOffsets: [0, 1], originStops: [0], originWalkSeconds: [0], allowPreRideTransfers: [true],
    destinationOffsets: [0, 1], destinationStops: [1], destinationWalkSeconds: [0], allowPostRideTransfers: [true],
    departure: 475 * 60, horizon: 600 * 60, arriveBy: false, maximumBoardings: 3, includeJourneys: true,
  } }).result
  assert.equal(rawMatrix.journeys[0].arrival, 510 * 60, 'The explicit native operation keeps its full raw result')
  const removed = run('reach', { ...reachQuery, scenario: { excludedTripIds: ['T2'] }, maxWalkKm: .2 })
  assert(!removed.stops.some(stop => stop.stopId === 'B'))
  rejects('route', { ...base, maxTransfers: 1.5 }, /maxTransfers/)
  rejects('route', { ...base, serviceDate: '2026-02-30' }, /range|invalid/i)
  rejects('route', { ...base, serviceDay: 'sunday' }, /disagrees/)
  rejects('route', { ...base, includeIntermediateStops: 'false' }, /includeIntermediateStops must be boolean/)
  rejects('route', { ...base, surprise: true }, /Unknown route option/)
  rejects('route', { ...base, time: null }, /time/)
  rejects('route', { ...base, mode: false }, /mode/)
  rejects('route', { ...base, timePreference: 123 }, /timePreference/)
  rejects('route', { ...base, timeMinutes: 475 }, /not both/)
  rejects('route', { ...base, origin: { stopId: 'A', typo: true } }, /Unknown point field/)
  rejects('route', { ...base, allowStreetTransfers: 'false' }, /boolean/)
  rejects('route', { ...base, maxTransfers: 0, via: [{ stopId: 'X' }] }, /via points/)
  rejects('reach', { ...reachQuery, timePreference: 'arrive_by' }, /takes a destination/)
  rejects('reach', { ...reachQuery, mode: 'bicycle' }, /transit, walk, drive, or bike/)
  rejects('reach', { ...reachQuery, scenario: { excludedPatternIds: ['unsupported-editor-id'] } }, /Unsupported scenario field/)
  rejects('reach', { ...reachQuery, scenario: { services: true } }, /services must be an array/)
  rejects('reach', { ...reachQuery, bounds: [1, 2, 0, 3] }, /bounds/)
  rejects('reach', { ...reachQuery, scenario: { services: [{ ...scenario.services[0], typo: 1 }] } }, /Unknown planned service field/)
  rejects('native', { operation: 'drive.route', input: { traffic: [] } }, /traffic must be an object/)
  rejects('compare', { before: { ...reach, surface: { ...reach.surface, width: 1 } }, after: { ...reach, surface: { ...reach.surface, width: 1 } } }, /dimensions/)
  const privateOutput = path.join(directory, 'private-result.json')
  fs.writeFileSync(privateOutput, 'previous', { mode: 0o600 })
  const saved = invoke('route', base, ['--output', privateOutput])
  assert.equal(saved.status, 0, saved.stderr)
  assert.equal(JSON.parse(fs.readFileSync(privateOutput, 'utf8')).trace.arrivalMinutes, 510)
  if (process.platform !== 'win32') assert.equal(fs.statSync(privateOutput).mode & 0o777, 0o600)
  assert.equal(fs.readdirSync(directory).some(name => name.endsWith('.tmp')), false)
  count++
  const largeRequest = path.join(directory, 'too-large.json')
  for (const [command, options] of [['route', ['--port', '9999']], ['serve', ['--pretty']], ['capabilities', ['--city', city]], ['stream', ['--output', 'ignored.json']], ['not-a-command', []]]) {
    const rejected = spawnSync(binary, [command, ...options], { env, encoding: 'utf8' })
    assert.equal(rejected.status, 2)
    assert.match(rejected.stderr, /does not apply|Unknown command/)
    count++
  }
  fs.writeFileSync(largeRequest, ' '.repeat(8 * 1024 * 1024 + 1))
  const tooLarge = spawnSync(binary, ['route', '--city', city, '--request', largeRequest], { env, encoding: 'utf8' })
  assert.equal(tooLarge.status, 2)
  assert.match(tooLarge.stderr, /8 MiB/)
  count++
  const streetHeader = JSON.parse(fs.readFileSync(path.join(city, 'osm/street-index.sqlite.drive-accelerator-v2.bin')).subarray(0, 4096).toString().replace(/[\0\s]+$/g, ''))
  const driveBytes = fs.readFileSync(path.join(city, 'osm/street-index.sqlite.drive-accelerator-v2.bin'))
  const weights = Array.from({ length: streetHeader.arrays.edgeTimeUnits.length }, (_, i) => driveBytes.readUInt32LE(streetHeader.arrays.edgeTimeUnits.offset + i * 4))
  const observedAt = Date.now()
  const rawTraffic = factor => ({ observedAt, snapshotKey: 'same-client-key', streetSourceFingerprint: streetHeader.identity.sourceFingerprint, edgeIndices: weights.map((_, i) => i), edgeTimeUnits: weights.map(v => v * factor) })
  const trafficRequests = [4, 1].map(factor => ({ ...coordinate, mode: 'drive', kind: 'route', traffic: rawTraffic(factor) }))
  const trafficStream = spawnSync(binary, ['stream', '--city', city], { input: trafficRequests.map(JSON.stringify).join('\n') + '\n', env, encoding: 'utf8' })
  assert.equal(trafficStream.status, 0, trafficStream.stderr)
  const trafficResults = trafficStream.stdout.trim().split('\n').map(JSON.parse)
  for (const result of trafficResults) assert.equal(result.status, 'ok', JSON.stringify(result))
  assert(trafficResults[0].journey.durationSeconds > trafficResults[1].journey.durationSeconds, 'Traffic cache identity must bind the actual weights, not a caller key')
  count++
  const lines = [{ kind: 'route', id: 1, ...base, realtimeSnapshot }, [], { kind: 'route', id: 2, ...base }]
  const stream = spawnSync(binary, ['stream', '--city', city], { input: lines.map(q => JSON.stringify(q)).join('\n') + '\n', env, encoding: 'utf8' })
  assert.equal(stream.status, 0, stream.stderr)
  const results = stream.stdout.trim().split('\n').map(s => JSON.parse(s))
  assert(results[1].error)
  assert.deepEqual(results.filter(r => !r.error).map(r => [r.id, r.journey.arrivalTime]), [[1, "08:40:00"], [2, "08:30:00"]])
  count++
  // Every sample sees the same inline feed. The next window has its own
  // predictions, even after a rejected request in the same stream.
  const windowQuery = { kind: 'route', ...base, windowMinutes: 3, realtimeSnapshot }
  const windowStream = spawnSync(binary, ['stream', '--city', city], { input: [
    windowQuery,
    { ...windowQuery, realtimeSnapshot: { tripUpdates: 'invalid' } },
    { ...windowQuery, windowChoices: 'supported', includeEarliestTransit: true,
      realtimeSnapshot: { feedTimestamp, tripUpdates: [{ tripId: 'T2', delaySeconds: 300 }] } },
    { kind: 'route', ...base },
  ].map(q => JSON.stringify(q)).join('\n') + '\n', env, encoding: 'utf8' })
  assert.equal(windowStream.status, 0, windowStream.stderr)
  const windows = windowStream.stdout.trim().split('\n').map(s => JSON.parse(s))
  assert(windows[1].error)
  assert.deepEqual(windows.filter(r => !r.error).map(r => r.journey.arrivalTime), ['08:40:00', '08:35:00', '08:30:00'])
  count++
  // A snapshot with no fresh trip update changes no trip: the scheduled view
  // answers it, and the realtime diagnostics say what was received.
  for (const [snapshot, status] of [[{ feedTimestamp, tripUpdates: [] }, 'no_matches'],
    [{ feedTimestamp: feedTimestamp - 3600, tripUpdates: [{ tripId: 'T2', delaySeconds: 600 }] }, 'stale_fallback']]) {
    const inert = run('route', { ...base, realtimeSnapshot: snapshot })
    assert.equal(inert.arrivalMinutes, 510, JSON.stringify(inert.diagnostics?.realtime))
    assert.equal(inert.dataMode, 'realtime')
    assert.equal(inert.diagnostics.realtime.status, status)
    assert.equal(inert.diagnostics.realtime.view, 'scheduled')
    assert.equal(inert.diagnostics.realtime.staleTrips, snapshot.tripUpdates.length)
  }
  rejects('route', { ...base, realtimeSnapshot: { incrementality: 'DIFFERENTIAL', tripUpdates: [] } }, /FULL_DATASET/)
  // `vigo stream` installs a live snapshot ahead of its queries. A realtime
  // query without a snapshot routes on it and may name its generation.
  const installed = spawnSync(binary, ['stream', '--city', city], { input: [
    { kind: 'realtimeInstall', generation: 3, id: 'live-3', snapshot: realtimeSnapshot },
    { kind: 'route', id: 1, ...base, routingDataMode: 'realtime', realtimeGeneration: 3 },
    { kind: 'route', id: 2, ...base, routingDataMode: 'realtime', realtimeGeneration: 2 },
    { kind: 'route', id: 3, ...base },
    { kind: 'realtimeInstall', snapshot: { feedTimestamp, tripUpdates: [] }, warm: false },
    { kind: 'route', id: 4, ...base, routingDataMode: 'realtime', realtimeGeneration: 4 },
    { kind: 'realtimeInstall', snapshot: { tripUpdates: 'none' } },
    { kind: 'route', id: 5, ...base, deadlineMs: 0 },
  ].map(q => JSON.stringify(q)).join('\n') + '\n', env, encoding: 'utf8' })
  assert.equal(installed.status, 0, installed.stderr)
  const live = installed.stdout.trim().split('\n').map(s => JSON.parse(s))
  assert.deepEqual([live[0].installed, live[0].generation, live[0].id, live[0].sequence], [true, 3, 'live-3', 1])
  assert.equal(live[1].journey.arrivalTime, '08:40:00')
  assert.equal(live[1].query.dataMode, 'realtime')
  assert.equal(live[1].meta.realtime.snapshot.generation, 3)
  assert.equal(live[2].error.code, 'invalid_request')
  assert.match(live[2].error.message, /realtimeGeneration 2 is not installed; the installed generation is 3/)
  assert.equal(live[3].journey.arrivalTime, '08:30:00')
  assert.deepEqual([live[4].installed, live[4].generation, live[4].warm], [true, 4, false])
  assert.equal(live[5].journey.arrivalTime, '08:30:00')
  assert.equal(live[5].meta.realtime.status, 'no_matches')
  assert.equal(live[6].error.code, 'invalid_request')
  assert.match(live[7].error.message, /deadlineMs must be an integer/)
  count++
  // An upstream feed can reuse both its name and its generation. Installing
  // a new snapshot must change the actual route, even with warming disabled.
  const replace = { kind: 'realtimeInstall', id: 'feed', generation: 8, warm: false }
  const ask = { kind: 'route', ...base, routingDataMode: 'realtime' }
  const replay = spawnSync(binary, ['stream', '--city', city], { input: [
    { ...replace, generation: 7, snapshot: realtimeSnapshot }, ask,
    { ...replace, snapshot: { feedTimestamp, tripUpdates: [{ tripId: 'T1', scheduleRelationship: 'CANCELED' }] } }, ask,
    { ...replace, snapshot: { feedTimestamp, tripUpdates: [{ tripId: 'T2', delaySeconds: 300 }] } }, ask,
    { ...replace, snapshot: { incrementality: 'DIFFERENTIAL', tripUpdates: [] } }, ask,
    { ...ask, realtimeSnapshot }, ask,
  ].map(q => JSON.stringify(q)).join('\n') + '\n', env, encoding: 'utf8' })
  assert.equal(replay.status, 0, replay.stderr)
  const answers = replay.stdout.trim().split('\n').map(line => JSON.parse(line))
  assert.equal(answers[1].journey.arrivalTime, '08:40:00')
  assert.equal(answers[3].meta.realtime.snapshot.generation, 8)
  assert.equal(answers[3].meta.realtime.canceledTrips, 1)
  assert.equal(answers[3].status, 'not_found')
  assert.equal(answers[5].journey.arrivalTime, '08:35:00')
  assert.equal(answers[6].error.code, 'invalid_request')
  assert.equal(answers[7].journey.arrivalTime, '08:35:00')
  assert.equal(answers[8].journey.arrivalTime, '08:40:00')
  assert.equal(answers[9].journey.arrivalTime, '08:35:00')
  count++
  // A rejected correction (including a bad second index) cannot mutate the
  // installed publication. Re-resolve only changed trips while clocks agree.
  {
    const row = delaySeconds => ({ tripId: 'T2', delaySeconds })
    const initial = { feedTimestamp, tripUpdates: [row(300), { tripId: 'unknown' }] }
    const install = { kind: 'realtimeInstall', id: 'start', warm: false, snapshot: initial }
    const change = (id, baseId, baseGeneration, rows, stamp) => ({
      kind: 'realtimeInstall', id, warm: false, delta: { baseId, baseGeneration, rows, feedTimestamp: stamp },
    })
    const profile = { ...ask, diagnostics: 'profile' }
    const updates = [
      change('b', 'start', 1, [[0, row(600)]], feedTimestamp + 1),
      change('c', 'b', 2, [[0, row(30)]]),
      change('d', 'c', 3, [[0, row(35)]]),
      change('e', 'd', 4, [[0, row(40)]]),
    ]
    const messages = [
      install, profile,
      change('bad', 'start', 1, [[0, row(1)], [2, row(500)]]), profile,
      change('bad', 'start', 1, [[0, row(1)], [0, row(2)]]),
      change('bad', 'start', 1, [[0, { tripId: 'T1' }]]),
      updates[0], profile,
      change('bad', 'start', 1, [[0, row(100)]]),
      change('bad', 'b', 1, [[0, row(100)]]),
      updates[1], { ...profile, timePreference: 'arrive_by', time: '08:45' },
      updates[2], updates[3], profile,
      change('expired', 'e', 5, [], feedTimestamp - 600), profile,
      change('fresh', 'expired', 6, [[0, row(120)]], feedTimestamp), profile,
    ]
    const result = spawnSync(binary, ['stream', '--city', city, '--stream-output=detailed'], {
      env, encoding: 'utf8', input: messages.map(q => JSON.stringify(q)).join('\n') + '\n' })
    assert.equal(result.status, 0, result.stderr)
    const lines = result.stdout.trim().split('\n').map(line => JSON.parse(line))
    // Studio pipelines a delta and its generation-pinned query. Preserve
    // both responses even when the next line is stale, malformed or absent.
    const pipeline = spawnSync(binary, ['stream', '--city', city, '--stream-output=detailed'], {
      env: { ...env, VIGO_LIVE_START: base.serviceDate }, encoding: 'utf8', timeout: 15000,
      input: [install, updates[0], { ...profile, realtimeGeneration: 2 },
        updates[1], { ...profile, realtimeGeneration: 2 },
        updates[2], '{', updates[3]].map(q => typeof q === 'string' ? q : JSON.stringify(q)).join('\n') + '\n',
    })
    assert.equal(pipeline.status, 0, pipeline.stderr)
    const replies = pipeline.stdout.trim().split('\n').map(line => JSON.parse(line))
    assert.deepEqual(replies.map(r => r.sequence), [1, 2, 3, 4, 5, 6, 7, 8])
    assert.deepEqual([0, 1, 3, 5, 7].map(i => replies[i].generation), [1, 2, 3, 4, 5])
    assert.equal(replies[2].trace.diagnostics.realtime.snapshot.generation, 2)
    assert.deepEqual(replies[2].trace.legs, lines[7].trace.legs)
    assert.equal(replies[4].status, 'error')
    assert.equal(replies[6].status, 'error')
    for (const i of [2, 4, 5, 8, 9]) assert.equal(lines[i].status, 'error', JSON.stringify(lines[i]))
    for (const [i, delay, generation, stamp] of [
      [1, 300, 1], [3, 300, 1], [7, 600, 2, feedTimestamp + 1], [11, 30, 3, feedTimestamp + 1],
      [14, 40, 5, feedTimestamp + 1], [16, 40, 6, feedTimestamp - 600], [18, 120, 7],
    ]) {
      const answer = lines[i].trace
      assert.ok(answer, JSON.stringify(lines[i]))
      assert.equal(answer.diagnostics.realtime.snapshot.generation, generation)
      // Message 11 is the first to arrive by a time. It needs the whole day,
      // which the live view of a departure does not hold.
      assert.equal(answer.timing.timetablePreparation?.resolvedUpdates, i === 7 ? 1 : undefined, JSON.stringify(answer.timing))
      const { kind, ...q } = messages[i]
      const fresh = run(kind, { ...q, realtimeSnapshot: { feedTimestamp: stamp ?? feedTimestamp, tripUpdates: [row(delay), initial.tripUpdates[1]] } })
      const signature = r => [r.status, r.departureMinutes, r.arrivalMinutes, r.legs,
        r.diagnostics.realtime.appliedTrips, r.diagnostics.realtime.staleTrips, r.diagnostics.realtime.unmatchedTrips]
      assert.deepEqual(signature(answer), signature(fresh))
    }
    // A scheduled query may borrow the worker between publications. When
    // the base fits in the cache its next correction still visits one row.
    for (const budget of [0, 128 * 1024 * 1024]) {
      const scheduled = { ...profile, routingDataMode: 'scheduled' }
      const mixed = spawnSync(binary, ['stream', '--city', city, '--stream-output=detailed'], {
        env: { ...env, VIGO_TIMETABLE_CACHE_BYTES: String(budget) }, encoding: 'utf8',
        input: [install, profile, scheduled, updates[0], profile, scheduled].map(q => JSON.stringify(q)).join('\n') + '\n',
      })
      assert.equal(mixed.status, 0, mixed.stderr)
      const replies = mixed.stdout.trim().split('\n').map(line => JSON.parse(line))
      assert.deepEqual(replies[2].trace.legs, replies[5].trace.legs)
      assert.deepEqual(replies[4].trace.legs, lines[7].trace.legs)
      assert.equal(replies[4].trace.diagnostics.realtime.snapshot.generation, 2)
      assert.equal(replies[4].trace.timing.timetablePreparation?.resolvedUpdates, budget ? 1 : undefined)
    }
    // An extra service can win after a scheduled train is delayed. Retiming
    // the train must preserve that service until the feed changes it.
    const extra = minute => ({
      tripId: 'extra', routeId: 'R1', scheduleRelationship: 'ADDED',
      stopTimeUpdates: [
        { stopId: 'A', departure: { time: Date.parse('2026-07-15T08:05:00-04:00') / 1000 } },
        { stopId: 'B', arrival: { time: Date.parse('2026-07-15T08:00:00-04:00') / 1000 + minute * 60 } },
      ],
    })
    const full = tripUpdates => ({ feedTimestamp, tripUpdates })
    const states = [[row(300), extra(37)], [row(600), extra(37)], [row(600), extra(42)], [row(600)]]
    const mixed = spawnSync(binary, ['stream', '--city', city, '--stream-output=detailed'], {
      env, encoding: 'utf8', input: [
        { ...install, snapshot: full(states[0]) }, profile,
        change('later', 'start', 1, [[0, row(600)]]), profile,
        change('extra-later', 'later', 2, [[1, extra(42)]]), profile,
        { ...install, id: 'removed', snapshot: full(states[3]) }, profile,
      ].map(q => JSON.stringify(q)).join('\n') + '\n',
    })
    assert.equal(mixed.status, 0, mixed.stderr)
    const answers = mixed.stdout.trim().split('\n').map(line => JSON.parse(line))
    assert.equal(answers.length, 8)
    assert.ok(answers.every(r => r.installed || r.trace), mixed.stdout)
    const traces = answers.filter(r => r.trace).map(r => r.trace)
    assert.deepEqual(traces.map(t => t.diagnostics.realtime.addedTrips), [1, 1, 1, 0])
    assert.deepEqual(traces.map(t => t.arrivalMinutes), [515, 517, 520, 520])
    assert.deepEqual(traces.map(t => t.timing.timetablePreparation?.resolvedUpdates), [undefined, 1, undefined, undefined])
    assert.deepEqual(traces.map(t => t.timing.timetablePreparation?.incremental === true), [false, true, false, false])
    for (const [i, tripUpdates] of states.entries()) {
      const fresh = run('route', { ...base, realtimeSnapshot: full(tripUpdates) })
      assert.deepEqual(traces[i].legs, fresh.legs)
    }
  }
  // Each installed prediction replaces the preceding full observation.
  // Check the fast path itself and compare both clock directions with
  // independent full builds. A canceled trip must leave the fast path.
  const corrections = [600, 300, 1, 0, 65, null, 120, 121]
  const departing = { ...ask, diagnostics: 'profile' }
  const arriving = { ...departing, timePreference: 'arrive_by', time: '08:45' }
  // Each direction keeps its own view, so a feed corrects one that is in use.
  for (const requests of [[departing], [arriving], [departing, arriving]]) {
    const corrected = corrections.map((delaySeconds, i) => {
      const tripUpdates = [delaySeconds == null
        ? { tripId: 'T2', scheduleRelationship: 'CANCELED' } : { tripId: 'T2', delaySeconds }]
      return { ...replace, id: 'correction-' + i, generation: i + 1, snapshot: { feedTimestamp, tripUpdates, alerts: [] } }
    })
    const lines = corrected.flatMap(install => [install,
      ...requests.map(request => ({ ...request, realtimeGeneration: install.generation }))])
    const correctionRun = spawnSync(binary, ['stream', '--city', city, '--stream-output=detailed'], {
      env, encoding: 'utf8', input: lines.map(q => JSON.stringify(q)).join('\n') + '\n' })
    assert.equal(correctionRun.status, 0, correctionRun.stderr)
    const replies = correctionRun.stdout.trim().split('\n').map(line => JSON.parse(line))
    for (const [i, delay] of corrections.entries()) for (const [j, { kind, ...request }] of requests.entries()) {
      const answer = replies[(requests.length + 1) * i + 1 + j].trace
      const incremental = i > 0 && delay != null && corrections[i - 1] != null
      if (requests.length === 1) {
        assert.equal(answer.timing.timetablePreparation?.incremental === true, incremental, JSON.stringify(answer.timing))
      }
      const fresh = run(kind, { ...request, realtimeSnapshot: corrected[i].snapshot })
      assert.equal(answer.diagnostics.realtime.snapshot.generation, i + 1)
      assert.deepEqual([answer.status, answer.departureMinutes, answer.arrivalMinutes, answer.legs],
        [fresh.status, fresh.departureMinutes, fresh.arrivalMinutes, fresh.legs])
      count++
    }
  }
  // A reader that goes away ends the stream quietly, also when the response
  // is larger than the stream's write buffer and reaches the pipe directly.
  const large = JSON.stringify({ kind: 'matrix', ...base, origin: undefined, destination: undefined, includeJourneys: true,
    origins: Array.from({ length: 24 }, () => ({ stopId: 'A' })), destinations: Array.from({ length: 24 }, () => ({ stopId: 'B' })) }) + '\n'
  const answered = spawnSync(binary, ['stream', '--city', city], { input: large, env, encoding: 'utf8', maxBuffer: 32 * 1024 * 1024 })
  assert.equal(answered.status, 0, answered.stderr)
  assert.equal(JSON.parse(answered.stdout).status, 'ok')
  assert(answered.stdout.length > 64 * 1024, 'The response must exceed the stream buffer')
  const abandoned = spawn(binary, ['stream', '--city', city], { env, stdio: ['pipe', 'pipe', 'pipe'] })
  let abandonedStderr = ''
  abandoned.stderr.on('data', chunk => { abandonedStderr += chunk })
  abandoned.stdout.destroy()
  abandoned.stdin.end(large)
  const [abandonedStatus] = await once(abandoned, 'close')
  assert.equal(abandonedStatus, 0, abandonedStderr)
  assert.doesNotMatch(abandonedStderr, /city_unavailable/)
  count++
  // Commands that print help, a version or text end the same way, not with a panic.
  for (const args of [['--help'], ['--version'], ['build', '--help'], ['build-scenarios', '--help'],
    ['route', '--city', city, '--format', 'text', '--from', 'stop:A', '--to', 'stop:B', '--service-date', base.serviceDate, '--time', base.time]]) {
    const closed = spawn(binary, args, { env, stdio: ['ignore', 'pipe', 'pipe'] })
    let closedStderr = ''
    closed.stderr.on('data', chunk => { closedStderr += chunk })
    closed.stdout.destroy()
    const [closedStatus] = await once(closed, 'close')
    assert.equal(closedStatus, 0, `${args.join(' ')}: ${closedStderr}`)
    assert.doesNotMatch(closedStderr, /panicked/)
    count++
  }
  server = spawn(binary, ['serve', '--city', city, '--port', '0', '--max-body-bytes', '1024'], { env, stdio: ['ignore', 'pipe', 'pipe'] })
  const address = await new Promise((resolve, reject) => {
    let text = ''
    const timer = setTimeout(() => reject(new Error('Server did not start')), 20000)
    server.stderr.on('data', chunk => { text += chunk; const match = text.match(/listening on (127\.0\.0\.1:\d+)/); if (match) { clearTimeout(timer); resolve(`http://${match[1]}`) } })
    server.once('exit', code => { clearTimeout(timer); reject(new Error(`Server exited: ${code} ${text}`)) })
  })
  assert.equal((await fetch(`${address}/healthz`)).status, 200)
  assert.equal((await fetch(`${address}/v1/info`)).status, 401)
  const headers = { authorization: `Bearer ${env.VIGO_API_TOKEN}`, 'content-type': 'application/json' }
  const response = await fetch(`${address}/v1/route`, { method: 'POST', headers, body: JSON.stringify(base) })
  assert.equal(response.status, 200)
  assert.equal((await response.json()).journey.arrivalTime, "08:30:00")
  assert.equal((await fetch(`${address}/v1/route`, { method: 'POST', headers, body: '{' })).status, 400)
  assert.equal((await fetch(`${address}/v1/route`, { method: 'POST', headers, body: ' '.repeat(1025) })).status, 413)
  assert.equal((await fetch(`${address}/v1/no-such-command`, { method: 'POST', headers, body: '{}' })).status, 404)
  count += 6
  assert.equal(fingerprint(city), original, 'Runtime changed immutable City artifacts')
  console.log(`Standalone Rust checks passed (${count} queries/checks, empty PATH, immutable synthetic City, authenticated HTTP).`)
} finally {
  if (server && server.exitCode === null) { server.kill('SIGTERM'); await once(server, 'exit') }
  if (process.env.VIGO_KEEP_STANDALONE_FIXTURE) console.log(`Retained synthetic fixture: ${city}`)
  else fs.rmSync(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
