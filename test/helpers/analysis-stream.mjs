// Compare the Python wire contract against the independent detailed CLI on
// the same prepared City. Only the test driver and reference CLI need Node.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { standaloneBinary } from './standalone-runtime.mjs'

function withoutTimings(value) {
  return JSON.parse(JSON.stringify(value, (key, v) => {
    if (key === 'timing' || /(?:Ms|Ns|Us)$/.test(key) || key === 'ageSeconds') return undefined
    if (typeof v === 'number' && !Number.isInteger(v)) return Number(v.toPrecision(12))
    return v
  }))
}

export function checkAnalysisStream(city, executable, prefix) {
  const date = { serviceDate: '2026-07-15', time: '07:55', maxWalkKm: 0.2 }
  const route = { ...date, kind: 'route', origin: 'A', destination: 'B', requireTransitRide: true }
  const matrix = { ...date, kind: 'matrix',
    origins: [{ id: 'a1', point: 'A' }, { id: 'a2', point: 'A' }],
    destinations: [{ id: 'b1', point: 'B' }, { id: 'b2', point: 'B' }] }
  const reach = { ...date, kind: 'reach', rasterSize: 48, extentRadiusKm: 2, cutoffsMinutes: [15, 30] }
  const branch = { operation: 'replace', sourceRouteId: 'R1', sourcePatternId: 'R1' }
  const edit = { ...branch, stops: [
    { stopId: 'A', coordinate: [-77.05, 38.9] },
    { editStatus: 'inserted', coordinate: [-77.045, 38.902] },
    { stopId: 'X', coordinate: [-77.04, 38.905] },
  ] }
  const rejected = { ...reach, origin: 'A', scenario: { services: [branch, branch] } }
  const requests = [
    route,
    { ...route, timePreference: 'arrive', time: '08:30' },
    { ...route, origin: 'B', destination: 'A' },
    { ...route, serviceDate: '2026-07-18' },
    { ...route, time: '07:55', alternatives: 2 },
    { ...route, waypoints: ['X'] },
    { ...route, maxWalkKm: 3, time: '25:30', timePreference: 'arrive' },
    { ...route, mode: 'drive', requireTransitRide: false, origin: 'X', waypoints: ['A'],
      destination: { coordinate: [-77.65, 38.7] } },
    { ...route, routingDataMode: 'realtime', realtimeSnapshot: {
      sourceUrl: 'https://example.test/canceled.pb', feedTimestamp: Math.floor(Date.now()/1000),
      tripUpdates: [{ tripId: 'T1', startDate: '20260715', scheduleRelationship: 'CANCELED' }],
    } },
    { ...route, routingDataMode: 'realtime', realtimeSnapshot: {
      feedTimestamp: 1, tripUpdates: [{ tripId: 'T1', startDate: '20260715', delaySeconds: 60 }],
    } },
    { ...route, routingDataMode: 'realtime', realtimeSnapshot: {
      feedTimestamp: Math.floor(Date.now()/1000), tripUpdates: [{ tripId: 'unknown', delaySeconds: 60 }],
    } },
    matrix,
    { ...matrix, includeJourneys: true },
    { ...matrix, timePreference: 'arrive', time: '08:30', includeJourneys: true, includeGeometry: true },
    { ...matrix, mode: 'walk' },
    { ...matrix, mode: 'walk', maxDistanceKm: 0.1 },
    { ...matrix, timePreference: 'arrive', time: '07:55', mode: 'walk', includeJourneys: true,
      includeGeometry: true, horizonMinutes: 480 },
    { ...reach, origin: 'A', includeStreetEdges: true },
    { ...reach, destination: 'B', timePreference: 'arrive_by', time: '08:40', scenario: { services: [branch] } },
    { ...reach, origin: 'A', scenario: { services: [edit] } },
    { ...reach, origin: 'A', scenario: { excludedRouteIds: ['R1'] } },
    rejected,
    route,
  ]
  const input = requests.map((q, i) => JSON.stringify({ ...q, id: String(i) })
    .replace('"maxWalkKm":3,', '"maxWalkKm":3.0,') + '\n').join('')
  const args = ['stream', '--city=' + city]
  const options = { input, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 }
  function read(command, argv, config) {
    const start = Math.floor(Date.now() / 1000)
    const output = execFileSync(command, argv, config)
    const end = Math.floor(Date.now() / 1000)
    return output.trimEnd().split('\n').map(line => {
      const response = JSON.parse(line)
      const live = response.trace?.result?.diagnostics?.realtimeRouting
      // Separate processes can observe the same feed in different seconds.
      // Validate each timestamp against its own run before comparing the reports.
      if (live?.observedAt !== undefined || live?.status === 'applied') {
        assert(Number.isInteger(live.observedAt) && start <= live.observedAt && live.observedAt <= end)
        live.observedAt = 'within run'
      }
      return response
    })
  }
  const expected = read(executable, [...prefix, ...args, '--stream-output=detailed'], options)
  const actual = read(standaloneBinary, [...args, '--stream-output=analysis'],
    { ...options, env: { PATH: '', NODE_PATH: '' } })
  assert.equal(actual.length, requests.length)
  assert.equal(expected.length, requests.length)
  for (const [i, result] of actual.entries()) {
    const context = JSON.stringify(requests[i])
    const status = requests[i] === rejected ? 'error' : 'ok'
    assert.equal(expected[i].status, status, context + ' ' + JSON.stringify(expected[i].error))
    assert.equal(result.status, status, context + ' ' + JSON.stringify(result.error))
    assert.equal(result.id, String(i), context)
    if (status === 'error') {
      assert.equal(result.error.code, expected[i].error.code)
      continue
    }
    assert.equal(result.schema, 'vigo.analysis.v1')
    assert.deepEqual(withoutTimings(result.trace), withoutTimings(expected[i].trace), context)
  }
}
