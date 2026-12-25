import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'
import { buildNationalGtfsStore, disposeAllNationalGtfsStores } from '../src/server/national-gtfs-store.mjs'
import { buildNationalOsmStore, compactNationalOsmRuntimeStore, disposeNationalOsmStore } from '../src/server/national-osm-store.mjs'
import { buildNativeStreetCchIndex } from '../src/server/native-routing-kernel.mjs'
import { nativeRouteRequest, onServiceDate } from '../src/server/studio-route-plans.mjs'
import { startInMemoryVigoApi } from './helpers/in-memory-vigo-api.mjs'

// Arrive-by "Earlier arrivals": every journey worth choosing that arrives in
// the 20 minutes before the requested arrival, answered by the native runtime.

// A service day starts at local noon minus 12 hours, so it lasts 23 or 25
// hours across a daylight-saving change.
const shifted = (from, to, zone) => onServiceDate({ serviceDate: from, departureMinutes: 1500, legs: [{ arrivalMinutes: 1530 }] }, to, zone)
assert.equal(shifted('2026-10-20', '2026-10-21', 'America/New_York').departureMinutes, 60)
assert.equal(shifted('2026-10-31', '2026-11-01', 'America/New_York').departureMinutes, 0, 'The day clocks fall back is 25 hours')
assert.equal(shifted('2026-03-07', '2026-03-08', 'America/New_York').departureMinutes, 120, 'The day clocks spring forward is 23 hours')
assert.equal(shifted('2026-10-31', '2026-11-01', 'America/New_York').legs[0].arrivalMinutes, 30)
assert.equal(shifted('2026-10-31', '2026-11-01').departureMinutes, 60, 'Without a zone the clock moves by whole days')

// Windows offer every journey worth choosing, for either clock.
const body = { mode: 'transit', timePreference: 'arrive', arriveMinutes: 510, departMinutes: 510, serviceDate: '2026-07-15',
  origin: { coordinate: [-77.0501, 38.9001] }, destination: { coordinate: [-77.0299, 38.9099] }, departureWindowMinutes: 20 }
assert.equal(nativeRouteRequest(body).windowMinutes, 20)
assert.equal(nativeRouteRequest(body).windowChoices, 'tradeoffs')
assert.equal(nativeRouteRequest({ ...body, departureWindowMinutes: 0 }).windowMinutes, undefined)
assert.equal(nativeRouteRequest({ ...body, departureWindowMinutes: 0 }).windowChoices, undefined)
assert.equal(nativeRouteRequest({ ...body, timePreference: 'depart' }).windowChoices, 'tradeoffs')

const root = await fs.mkdtemp(path.join(os.tmpdir(), 'vigo-earlier-arrivals-'))
const meta = path.join(root, 'cities', 'fixture', '.vigo')
const store = path.join(meta, 'routing', 'feed.sqlite'), street = path.join(meta, 'osm', 'street-index.sqlite')
let api
try {
  const inputs = await writeCliFixtureInputs(root)
  await buildNationalGtfsStore({ zipPath: inputs.gtfsPath, outputPath: store })
  await buildNationalOsmStore({ pbfPath: inputs.osmPath, outputPath: street })
  compactNationalOsmRuntimeStore(street, { requireDrive: true }); buildNativeStreetCchIndex(street)
  disposeNationalOsmStore(street); disposeAllNationalGtfsStores()
  await fs.writeFile(path.join(meta, 'project.json'), JSON.stringify({ schemaVersion: 'vigo.project.v1', id: 'fixture', name: 'Fixture',
    routingStore: { status: 'ready', fileName: 'feed.sqlite' }, feeds: [{ id: 'feed', routingStore: { status: 'ready', fileName: 'feed.sqlite' } }],
    jobs: [], artifacts: [], osmStreetIndex: { status: 'ready', cch: { ready: true } } }))
  api = await startInMemoryVigoApi({ repositoryRoot: path.resolve(import.meta.dirname, '..'),
    environment: { VIGO_PROJECTS_DIR: path.join(root, 'cities'), VIGO_CONFIG_DIR: path.join(root, 'config') } })
  const post = async (action, request) => {
    const response = await api.requestJson(`/api/projects/fixture/${action}`, { method: 'POST', body: request })
    assert.equal(response.status, 200, JSON.stringify(response.body))
    return response.body
  }
  const route = { ...body, feedId: 'feed', serviceDay: 'weekday', routingDataMode: 'scheduled', waypoints: [],
    maxWalkKm: 1.2, allowLongWalk: true, allowStreetTransfers: true, minimumTransferBufferMinutes: 0,
    sharedLegs: true, includeEarliestTransit: true, objective: 'earliest_arrival' }

  // Drive keeps its Rust walk-to-road connectors and the complete road path.
  for (const timePreference of ['depart', 'arrive']) {
    const driveBody = { ...route, mode: 'drive', timePreference, departureWindowMinutes: 0, sharedLegs: false, includeEarliestTransit: false,
      origin: { coordinate: [-77.0502, 38.9001], label: 'Off-road origin' },
      destination: { coordinate: [-77.0298, 38.9101], label: 'Off-road destination' },
      departMinutes: 480, arriveMinutes: 510, maxStreetKm: 50, routingDataMode: 'realtime', walkSpeedKph: 3 }
    const drive = (await post('national-route', driveBody)).choices[0]
    assert.equal(drive.status, 'ready')
    assert.equal(drive.diagnostics.runtime, 'rust')
    assert.deepEqual(drive.legs.map(leg => leg.type), ['walk', 'drive', 'walk'])
    assert.deepEqual(drive.legs.map(leg => leg.streetPathVerified), [false, true, false])
    assert(drive.legs[1].coordinates.length >= 2)
    assert(drive.walkMinutes > 0)
    assert(Math.abs(drive.durationMinutes - drive.legs.reduce((sum, leg) => sum + leg.durationMinutes, 0)) < 0.002)
    assert.equal(drive.diagnostics.traffic, undefined)
    assert.equal(drive.diagnostics.roadMetricMode, 'free-flow')
    assert.equal((await post('national-route', { ...driveBody, maxWalkKm: 0 })).choices[0].status, 'blocked')
  }

  // Choosing Arrive by opens the timetable before the first request.
  await post('national-ready', { feedId: 'feed', mode: 'transit', routingDataMode: 'scheduled', serviceDate: '2026-07-15',
    serviceDay: 'weekday', allowStreetTransfers: true, minimumTransferBufferMinutes: 0, timePreference: 'arrive' })

  const exact = await post('national-route', { ...route, departureWindowMinutes: 0 })
  const window = await post('national-route', route)
  const options = window.choices
  assert(options.length > 1, 'Earlier arrivals offers more than the exact deadline')
  assert(options.every(plan => plan.diagnostics.runtime === 'rust'))
  assert(options.every(plan => plan.timePreference === 'arrive' && plan.arriveMinutes <= 510 + 1e-6), 'Every option arrives by the deadline')
  assert(options.every(plan => plan.departMinutes >= 0), 'Options stay on the requested day')
  assert(options.every(plan => plan.diagnostics.arrivalWindow?.windowMinutes === 20 && plan.diagnostics.arrivalWindow.deadlineMinutes === 510))
  assert(options.every(plan => plan.diagnostics.departureWindow === undefined), 'An arrival window is not a departure window')
  assert.equal(window.selectedPlanId, options[0].id)
  assert.deepEqual(options.map(plan => plan.recommended), options.map((_, index) => index === 0))
  assert.equal(options[0].departMinutes, Math.max(...options.map(plan => plan.departMinutes)), 'The latest departure leads')
  assert(options.some(plan => plan.travelMode === 'transit' && plan.choiceLabel !== undefined))
  assert.equal(new Set(options.map(plan => plan.id)).size, options.length)
  const transit = options.find(plan => plan.travelMode === 'transit')
  assert.equal(transit.departMinutes, exact.choices.find(plan => plan.travelMode === 'transit')?.departMinutes ?? transit.departMinutes)

  // A deadline within the search horizon of midnight runs on the preceding
  // service day's clock; Studio presents the same options on the asked day.
  const early = await post('national-route', { ...route, horizonMinutes: 600 })
  const clock = plan => [plan.choiceLabel, plan.travelMode, Number(plan.departMinutes.toFixed(6)), Number(plan.arriveMinutes.toFixed(6)),
    plan.legs.map(leg => [leg.type, leg.tripId ?? null, Number(leg.startMinutes.toFixed(6)), Number(leg.endMinutes.toFixed(6))])]
  assert.deepEqual(early.choices.map(clock), options.map(clock))
  const flexZones=[{ id:'planned-zone',name:'Planned shuttle',geometry:{type:'Polygon',coordinates:[[[-77.06,38.89],[-77.02,38.89],[-77.02,38.92],[-77.06,38.92],[-77.06,38.89]]]},startMinutes:420,endMinutes:600,averageSpeedKph:60,waitMinutes:1 }]
  const flexScenario={id:'with-flex',name:'With Flex',services:[],flexZones}
  const flexRoute=await post('national-route',{...route,scenario:flexScenario,timePreference:'depart',departMinutes:480,departureWindowMinutes:0})
  assert(flexRoute.choices.some(p=>p.legs.some(l=>l.flexEstimate?.assumption==='planned_zone_distance_and_wait')),'Studio must receive a planned Flex ride')
  const flexReach=await post('reach',{feedId:'feed',origin:route.origin,serviceDate:route.serviceDate,serviceDay:'weekday',departMinutes:480,maxWalkKm:0.2,walkSpeedKph:4.8,radiusKm:3,rasterSize:48,cutoffsMinutes:[10],includePreliminary:false,includeStreetEdges:false,scenario:flexScenario})
  assert.notEqual(flexReach.result.surface.raster.scenario,flexReach.result.surface.raster.baseline,'Planned zones must change the Studio Reach surface')
  console.log('Earlier arrivals: native options by the deadline, latest departure first, preceding-day clock and daylight-saving service days passed.')
} finally {
  await api?.stop(); disposeAllNationalGtfsStores(); disposeNationalOsmStore(street)
  await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
