import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { NativeRuntime, PresentedRoute, nativeLayout } from '../src/server/runtime/native-runtime.mjs'
import { nativeRouteRequest, onServiceDate, presentedStudioBody, studioPresentation, studioRouteResponse } from '../src/server/studio-route-plans.mjs'
import { standaloneBinary } from './helpers/standalone-runtime.mjs'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'

// Studio's server sends a plain scheduled Route with its presentation inputs,
// and the runtime answers with Studio's response body itself. That body must
// be byte for byte what the server would write from the detailed Result.

const root = await fs.mkdtemp(path.join(os.tmpdir(), 'vigo-studio-presentation-'))
const runtime = new NativeRuntime({ executable: standaloneBinary, maxProcesses: 1 })
try {
  const { gtfsPath, osmPath } = await writeCliFixtureInputs(root)
  const city = path.join(root, 'city')
  execFileSync(process.execPath, ['public/vigo.mjs', 'build', '--gtfs', gtfsPath, '--osm', osmPath, '--street-modes=walk,drive,bike', '--output', city], { stdio: 'pipe' })
  const layout = nativeLayout(city)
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
    const response = studioRouteResponse(onServiceDate(trace, studioBody.serviceDate, context.timeZone), studioBody, context)
    for (const plan of response.choices) {
      assert.equal(typeof plan.diagnostics.routingStatus, 'string', `${name}: the server's decoration keeps each plan`)
      assert.equal(plan.diagnostics.routingStatusSchemaVersion, 'vigo.routing.status.v1')
    }
    const expected = JSON.stringify(response)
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
  console.log(`Studio presentation: ${presented.size} of ${Object.keys(cases).length} Results presented by the runtime, byte-identical.`)
} finally {
  await runtime.shutdown()
  await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
