import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { NativeRuntime, PresentedRoute, nativeLayout } from '../src/server/runtime/native-runtime.mjs'
import { decorateRoutingPlan, nativeRouteRequest, onServiceDate, presentedStudioBody, studioPresentation, studioRouteResponse } from '../src/server/studio-route-plans.mjs'
import { standaloneBinary } from './helpers/standalone-runtime.mjs'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'

// Studio's server sends a plain scheduled Route with its presentation inputs,
// and the runtime answers with Studio's response body itself. That body must
// be byte for byte what the server would write from the detailed Result.

// The runtime's port names the presenter it reproduces; a change to the
// presenter needs the same change in the port.
const presenter = await fs.readFile(new URL('../src/server/studio-route-plans.mjs', import.meta.url))
const port = await fs.readFile(new URL('../crates/vigo-runtime/src/standalone/studio.rs', import.meta.url), 'utf8')
const presenterHash = createHash('sha256').update(presenter).digest('hex')
const portedHash = port.match(/studio-route-plans\.mjs` at SHA-256 ([0-9a-f]{64})/)?.[1]
assert.equal(portedHash, presenterHash, 'src/server/studio-route-plans.mjs changed: make the same change in '
  + `crates/vigo-runtime/src/standalone/studio.rs, then record SHA-256 ${presenterHash} in its header`)

const root = await fs.mkdtemp(path.join(os.tmpdir(), 'vigo-studio-presentation-'))
const runtime = new NativeRuntime({ executable: standaloneBinary, maxProcesses: 1 })
try {
  const { gtfsPath, osmPath } = await writeCliFixtureInputs(root)
  const city = path.join(root, 'city')
  execFileSync(process.execPath, ['public/vigo.mjs', 'build', '--gtfs', gtfsPath, '--osm', osmPath, '--street-modes=walk,drive,bike', '--output', city], { stdio: 'pipe' })
  const layout = nativeLayout(city)
  // A single OD on the scheduled network, with resident updates. Verify
  // both changed predictions and a scheduled query between live requests.
  const od = { kind: 'route', mode: 'transit', routingDataMode: 'realtime',
    requireTransitRide: true, serviceDate: '2026-07-15', time: '07:55',
    origin: { stopId: 'A' }, destination: { stopId: 'B' }, maxWalkKm: 0.2 }
  const installed = (id, tripUpdates, request = od) => {
    const line = JSON.stringify({ kind: 'realtimeInstall', warm: false, id,
      snapshot: { feedTimestamp: Math.floor(Date.now() / 1000), tripUpdates } }) + '\n'
    return runtime.query(layout, request, undefined, { publication: { id, line, bytes: Buffer.byteLength(line) } })
  }
  const delay = [{ tripId: 'T2', delaySeconds: 600 }]
  await installed('delay', delay, { kind: 'native', operation: 'timetable.prepare',
    routingDataMode: 'realtime', serviceDate: od.serviceDate, time: od.time })
  assert.equal((await installed('delay', delay)).arrivalMinutes, 520)
  assert.equal((await runtime.query(layout, { ...od, routingDataMode: 'scheduled' })).arrivalMinutes, 510)
  assert.equal((await installed('delay', delay)).arrivalMinutes, 520)
  assert.equal((await installed('change', [{ tripId: 'T2', delaySeconds: 300 }])).arrivalMinutes, 515)
  await assert.rejects(installed('invalid', 'bad'), /tripUpdates/)
  assert.equal((await installed('cancel', [{ tripId: 'T1', scheduleRelationship: 'CANCELED' }])).status, 'blocked')
  const context = {
    timeZone: 'America/New_York',
    staticTimetableIdentity: 'fixture-timetable',
    streetIdentity: null,
    dataSemantics: { transferSemanticsVersion: 2, limitations: ['fixture "quoted"   text'], blockingFeatures: [] },
  }
  // A Studio body after the server's normalization. Free coordinates reach the
  // network through snapped connectors; labels carry text JSON must escape.
  const body = (changes = {}) => ({
    feedId: 'fixture', mode: 'transit', routingDataMode: 'scheduled',
    origin: { coordinate: [-77.0499, 38.9001], label: 'Start "here"', source: 'map' },
    waypoints: [],
    destination: { coordinate: [-77.0302, 38.9099], label: 'Bravo\tend', source: 'map' },
    departMinutes: 470, arriveMinutes: 470, timePreference: 'depart', serviceDay: 'weekday', serviceDate: '2026-07-15',
    allowServiceDateFallback: false, requireTransitRide: false, maxWalkKm: 1.2, autoExpandWalking: false, allowLongWalk: false,
    allowStreetTransfers: true, wheelchair: false, minimumTransferBufferMinutes: 1, objective: 'earliest_arrival', maxStreetKm: 50,
    departureWindowMinutes: 0, ...changes,
  })
  const studio = { departureWindowMinutes: 20, includeRankedAlternatives: true, sharedLegs: true, includeEarliestTransit: true }
  const cases = {
    transit: body(),
    window: body(studio),
    rideRequired: body({ ...studio, requireTransitRide: true, minimumTransferBufferMinutes: 0 }),
    stopsByName: body({ origin: { stopId: 'A', label: 'Alpha' }, destination: { stopId: 'B', label: 'Bravo' } }),
    arriveBy: body({ timePreference: 'arrive', arriveMinutes: 515 }),
    afterService: body({ departMinutes: 1300, arriveMinutes: 1300 }),
    unreachable: body({ destination: { coordinate: [-76.5, 38.5], label: 'Far away', source: 'map' } }),
    walk: body({ mode: 'walk' }),
    walkTooFar: body({ mode: 'walk', maxStreetKm: 0.05 }),
    drive: body({ mode: 'drive' }),
    bike: body({ mode: 'bike', bike: { profile: 'balanced' } }),
    // Presented by the server: earlier arrivals and a deadline that runs on
    // the previous service day's clock.
    earlierArrivals: body({ ...studio, timePreference: 'arrive', arriveMinutes: 515 }),
    previousDay: body({ timePreference: 'arrive', arriveMinutes: 20 }),
  }
  // Timing differs between the two runs of one request.
  const timeless = text => text.replace(/"([A-Za-z]*Ms)":[0-9.e+-]+/g, '"$1":0')
  const presented = new Set()
  let connectors = 0
  for (const [name, studioBody] of Object.entries(cases)) {
    const request = nativeRouteRequest(studioBody)
    const trace = await runtime.query(layout, request)
    assert(!(trace instanceof PresentedRoute), `${name}: a request without inputs gets its Result`)
    // What the server sends: each plan decorated with its routing status.
    const response = studioRouteResponse(onServiceDate(trace, studioBody.serviceDate, context.timeZone), studioBody, context)
    const expected = JSON.stringify({ ...response, choices: response.choices.map(decorateRoutingPlan) })
    const answer = await runtime.query(layout, { ...request, studio: studioPresentation(studioBody, context) })
    if (answer instanceof PresentedRoute) {
      presented.add(name)
      connectors += answer.connectors.length
      assert.equal(timeless(presentedStudioBody(answer).toString('utf8')), timeless(expected), `${name}: the runtime presents Studio's bytes`)
    } else {
      assert.equal(answer.queryFingerprint, trace.queryFingerprint, `${name}: an unpresented answer is the same query's Result`)
    }
  }
  for (const name of ['transit', 'window', 'rideRequired', 'stopsByName', 'arriveBy', 'afterService', 'unreachable', 'walk', 'walkTooFar', 'drive', 'bike']) {
    assert(presented.has(name), `${name}: the runtime presents a plain scheduled Result`)
  }
  for (const name of ['earlierArrivals', 'previousDay']) {
    assert(!presented.has(name), `${name}: the server presents what the runtime does not`)
  }
  assert(connectors > 0, 'Snapped endpoints are measured by the server')
  for (const [name, changes, selection] of [['departNow', { departNow: true }], ['live', { routingDataMode: 'realtime' }],
    ['wheelchair', { wheelchair: true }], ['wheelchairCity', {}, { wheelchair: true }], ['scenario', {}, { scenario: true }],
    ['waypoints', { waypoints: [{ coordinate: [-77.04, 38.905] }] }]]) {
    assert.equal(studioPresentation(body(changes), context, selection), undefined, `${name}: the server presents it`)
  }
  console.log(`Studio presentation: ${presented.size} of ${Object.keys(cases).length} Results presented by the runtime, byte-identical.`)
} finally {
  await runtime.shutdown()
  await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
