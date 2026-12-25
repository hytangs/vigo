// windowChoices "tradeoffs" lists every journey in a window that no other
// beats on departure, arrival, boardings and walking, and only those.
import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { spawnSync } from 'node:child_process'
import JSZip from 'jszip'
import { standaloneBinary } from './helpers/standalone-runtime.mjs'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'

const root = await fs.mkdtemp(path.join(os.tmpdir(), 'vigo-tradeoffs-'))
try {
  const stops = { O: [-77.05, 38.9], A: [-77.04, 38.905], C: [-77.03, 38.91] }
  // Route, stops and clocks of each trip.
  const trips = [
    ['F', ['O', 'C'], ['08:05', '08:15']],
    ['F', ['O', 'C'], ['08:12', '08:22']],
    ['F', ['O', 'C'], ['08:19', '08:29']],
    // One ride more and quicker than the first F.
    ['T', ['O', 'A'], ['08:06', '08:07']],
    ['U', ['A', 'C'], ['08:10', '08:13']],
    // Leaves before F and arrives after it.
    ['S', ['O', 'C'], ['08:04', '08:20']],
    // What a rider who is ready by 08:20 takes next, and what nobody waits for.
    ['G', ['O', 'C'], ['08:40', '08:50']],
    ['H', ['O', 'C'], ['08:45', '08:58']],
    // On either side of midnight.
    ['N', ['O', 'C'], ['23:50', '24:00']],
    ['N', ['O', 'C'], ['24:05', '24:15']],
  ]
  const zip = new JSZip()
  const table = (name, header, rows) => zip.file(`${name}.txt`, `${header}\n${rows.join('\n')}\n`)
  table('agency', 'agency_name,agency_url,agency_timezone', ['Tradeoffs,https://example.test,America/New_York'])
  table('stops', 'stop_id,stop_name,stop_lat,stop_lon',
    Object.entries(stops).map(([id, [lon, lat]]) => `${id},${id},${lat},${lon}`))
  table('routes', 'route_id,route_short_name,route_type', [...new Set(trips.map(([route]) => route))].map(id => `${id},${id},3`))
  table('trips', 'route_id,service_id,trip_id', trips.map(([route], i) => `${route},ON,${route}${i}`))
  table('calendar_dates', 'service_id,date,exception_type', ['ON,20260715,1'])
  table('stop_times', 'trip_id,stop_id,stop_sequence,arrival_time,departure_time', trips.flatMap(([route, calls, times], i) =>
    calls.map((stop, j) => `${route}${i},${stop},${j + 1},${times[j]}:00,${times[j]}:00`)))
  const gtfs = path.join(root, 'feed.zip')
  await fs.writeFile(gtfs, await zip.generateAsync({ type: 'nodebuffer' }))
  const { osmPath } = await writeCliFixtureInputs(root)
  const city = path.join(root, 'city')
  const run = (args, input) => spawnSync(standaloneBinary, args, { input, encoding: 'utf8' })
  const built = run(['build', `--gtfs=${gtfs}`, `--osm=${osmPath}`, '--street-modes=walk', `--output=${city}`])
  assert.equal(built.status, 0, built.stderr)
  const ask = request => run(['route', '--city', city, '--request', '-'], JSON.stringify({
    origin: { stopId: 'O' }, destination: { stopId: 'C' }, serviceDate: '2026-07-15', maxWalkKm: 0.2, requireTransitRide: true, ...request }))
  const route = request => {
    const answer = ask(request)
    assert.equal(answer.status, 0, answer.stderr || answer.stdout)
    return JSON.parse(answer.stdout)
  }
  const journeys = result => [result.journey, ...(result.alternatives ?? [])].map(option => option.journey ?? option)
  const read = journey => {
    const rides = journey.legs.filter(leg => leg.type === 'transit')
    return `${rides.map(leg => leg.route.id.id ?? leg.route.id).join('+')} ${rides[0].departureTime.slice(0, 5)}-${rides.at(-1).arrivalTime.slice(0, 5)}`
  }

  const later = route({ time: '08:00', windowMinutes: 20, windowChoices: 'tradeoffs' })
  assert.equal(read(later.journey), 'T+U 08:06-08:13', 'The earliest arrival is selected')
  assert.deepEqual(journeys(later).map(read).sort(),
    ['F 08:05-08:15', 'F 08:12-08:22', 'F 08:19-08:29', 'G 08:40-08:50', 'T+U 08:06-08:13'])
  assert.equal(later.alternativeSearch.coverage, 'complete')
  assert.equal(later.alternativeSearch.direction, 'later_departures')
  assert.equal(read(later.journey), read(route({ time: '08:00' }).journey), 'The window selects the exact search\'s journey')

  const earlier = route({ time: '08:30', timePreference: 'arrive_by', windowMinutes: 10, windowChoices: 'tradeoffs' })
  assert.equal(read(earlier.journey), 'F 08:19-08:29', 'The latest departure is selected')
  // Arriving before 08:20 earns nothing more: F at 08:05 stays for its one ride.
  assert.deepEqual(journeys(earlier).map(read).sort(), ['F 08:05-08:15', 'F 08:12-08:22', 'F 08:19-08:29', 'T+U 08:06-08:13'])
  assert.equal(earlier.alternativeSearch.direction, 'earlier_arrival_deadlines')

  const direct = route({ time: '08:00', windowMinutes: 20, windowChoices: 'tradeoffs', maxTransfers: 0 })
  assert.deepEqual(journeys(direct).map(read).sort(), ['F 08:05-08:15', 'F 08:12-08:22', 'F 08:19-08:29', 'G 08:40-08:50'])

  // A deadline after midnight: a trip of the day before that leaves after
  // midnight is found on the requested date, one that leaves earlier is not.
  const night = { serviceDate: '2026-07-16', time: '00:20', timePreference: 'arrive_by' }
  const exact = route(night)
  assert.equal(exact.journey.clockDate, '2026-07-16')
  assert.equal(read(exact.journey), 'N 00:05-00:15')
  const across = route({ ...night, windowMinutes: 10, windowChoices: 'tradeoffs' })
  assert.equal(across.journey.clockDate, '2026-07-15')
  assert.deepEqual(journeys(across).map(read).sort(), ['N 23:50-24:00', 'N 24:05-24:15'])

  for (const [change, message] of [[{ windowMinutes: 0 }, /windowMinutes/], [{ alternatives: 3 }, /omit alternatives/],
    [{ windowStepMinutes: 5 }, /omit windowStepMinutes/], [{ via: [{ stopId: 'A' }] }, /waypoints/], [{ mode: 'walk' }, /transit mode/]]) {
    const answer = ask({ time: '08:00', windowMinutes: 20, windowChoices: 'tradeoffs', ...change })
    assert.match(answer.stdout + answer.stderr, message, JSON.stringify(change))
    assert.doesNotMatch(answer.stdout, /"status":"ok"/)
  }
  console.log('Journey tradeoffs: later departures, earlier arrivals and midnight list exactly the journeys no other beats.')
} finally {
  await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
