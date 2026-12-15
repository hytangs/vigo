// Feeds in different timezones route on one City clock. Phoenix keeps
// standard time while Denver observes daylight saving, so a cross-feed
// transfer at X catches a different Denver trip on dates when the two zones'
// offsets differ. Links of one zone (US/Eastern, America/New_York) are one
// timezone and never block a City.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { execFileSync, spawn } from 'node:child_process'
import { createInterface } from 'node:readline'
import { once } from 'node:events'
import JSZip from 'jszip'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'
import { standaloneBinary } from './helpers/standalone-runtime.mjs'

const root = path.resolve(import.meta.dirname, '..')
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-timezones-'))
const children = []
const stops = { A: [38.9, -77.05], X: [38.905, -77.04], B: [38.91, -77.03] }

async function feed(name, zone, trips) {
  const zip = new JSZip()
  const used = [...new Set(trips.flatMap(([, calls]) => calls.map(([stop]) => stop)))]
  zip.file('agency.txt', `agency_id,agency_name,agency_url,agency_timezone\n${name},${name},https://example.test,${zone}\n`)
  zip.file('stops.txt', 'stop_id,stop_name,stop_lat,stop_lon\n' + used.map(id => `${id},${id},${stops[id].join(',')}\n`).join(''))
  zip.file('routes.txt', `route_id,agency_id,route_short_name,route_type\nR,${name},${name},3\n`)
  zip.file('calendar.txt', 'service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nALL,1,1,1,1,1,1,1,20260101,20261231\n')
  zip.file('trips.txt', 'route_id,service_id,trip_id\n' + trips.map(([id]) => `R,ALL,${id}\n`).join(''))
  zip.file('stop_times.txt', 'trip_id,arrival_time,departure_time,stop_id,stop_sequence\n' + trips.flatMap(([id, calls]) =>
    calls.map(([stop, time], index) => `${id},${time},${time},${stop},${index + 1}\n`)).join(''))
  const file = path.join(dir, `${name}.zip`)
  fs.writeFileSync(file, await zip.generateAsync({ type: 'nodebuffer' }))
  return file
}

function build(name, feeds, osm) {
  const city = path.join(dir, name)
  execFileSync(process.execPath, ['public/vigo.mjs', 'build', ...feeds.flatMap(([scope, file]) => [`--gtfs=${file}`, `--gtfs-scope=${scope}`]),
    `--osm=${osm}`, '--street-modes=walk', `--output=${city}`], { cwd: root, stdio: ['ignore', 'ignore', 'pipe'] })
  return city
}

function resident(city) {
  const child = spawn(standaloneBinary, ['stream', '--city', city], { cwd: root }); children.push(child)
  let errors = ''; child.stderr.on('data', bytes => { errors += bytes })
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  return async query => {
    child.stdin.write(JSON.stringify(query) + '\n'); let timer
    const line = await Promise.race([lines.next(), new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(errors)), 30000) })])
      .finally(() => clearTimeout(timer))
    assert(!line.done, errors); return JSON.parse(line.value)
  }
}

const rides = result => result.journey.legs.filter(leg => leg.type === 'transit')
  .map(leg => [leg.trip.id.split('\u001f').at(-1), leg.departureTime, leg.arrivalTime])

try {
  const { osmPath } = await writeCliFixtureInputs(dir)
  // Denver runs more service, so its zone is the City clock.
  const phoenix = await feed('phoenix', 'America/Phoenix', [
    ['P1', [['A', '08:00:00'], ['X', '08:10:00']]],
    ['PL', [['A', '23:30:00'], ['X', '23:40:00']]],
  ])
  const denver = await feed('denver', 'America/Denver', [
    ['D0', [['X', '07:20:00'], ['B', '07:35:00']]],
    ['D1', [['X', '08:20:00'], ['B', '08:35:00']]],
    ['D2', [['X', '09:20:00'], ['B', '09:35:00']]],
    ['D3', [['X', '10:20:00'], ['B', '10:35:00']]],
  ])
  const route = resident(build('mountain', [['phx', phoenix], ['den', denver]], osmPath))
  const trip = (serviceDate, time, destination = 'den\u001fB', extra = {}) => route({ kind: 'route', origin: { stopId: 'phx\u001fA' },
    destination: { stopId: destination }, serviceDate, time, horizonMinutes: 240, maxWalkKm: 0.5, requireTransitRide: true, ...extra })

  const first = await trip('2026-03-07', '07:30', 'den\u001fB', { includeLimitations: true })
  assert.equal(first.status, 'ok', JSON.stringify(first))
  const limitation = (first.datasetLimitations ?? []).find(item => item.code === 'multiple_agency_timezones')
  assert(limitation, `A City across timezones records its clock as a limitation: ${JSON.stringify(first)}`)
  assert.match(limitation.detail, /America\/Denver/)

  // Phoenix's 08:00 departure is 08:00 in Denver in winter and 09:00 in
  // summer, including the spring-forward day itself, and the shift reverses on
  // the fall-back day: the transfer at X catches D1 or D2 accordingly.
  for (const [serviceDate, departure, connection, arrival] of [
    ['2026-03-07', '08:00:00', 'D1', '08:35:00'],
    ['2026-03-08', '09:00:00', 'D2', '09:35:00'],
    ['2026-07-01', '09:00:00', 'D2', '09:35:00'],
    ['2026-10-31', '09:00:00', 'D2', '09:35:00'],
    ['2026-11-01', '08:00:00', 'D1', '08:35:00'],
  ]) {
    const result = await trip(serviceDate, '07:30')
    assert.equal(result.status, 'ok', JSON.stringify({ serviceDate, result }))
    assert.deepEqual(rides(result).map(([id]) => id), ['P1', connection], serviceDate)
    assert.equal(rides(result)[0][1], departure, serviceDate)
    assert.equal(result.journey.arrivalTime, arrival, serviceDate)
    const arriveBy = await trip(serviceDate, arrival.slice(0, 5), 'den\u001fB', { timePreference: 'arrive_by' })
    assert.equal(arriveBy.status, 'ok', JSON.stringify({ serviceDate, arriveBy }))
    assert.deepEqual(rides(arriveBy).map(([id]) => id), ['P1', connection], `${serviceDate} arrive-by`)
  }

  // Phoenix's 23:30 trip on July 1 is 00:30 on Denver's July 2: the City's
  // July 1 clock reads 24:30, and July 2 finds it in Phoenix's previous day.
  const late = await trip('2026-07-01', '23:50', 'phx\u001fX')
  assert.equal(late.status, 'ok', JSON.stringify(late))
  assert.deepEqual(rides(late), [['PL', '24:30:00', '24:40:00']])
  const early = await trip('2026-07-02', '00:10', 'phx\u001fX')
  assert.equal(early.status, 'ok', JSON.stringify(early))
  assert.deepEqual(rides(early), [['PL', '00:30:00', '00:40:00']])
  const winter = await trip('2026-01-08', '00:10', 'phx\u001fX')
  assert.equal(winter.status, 'not_found', 'In winter the late trip ends before Denver midnight')

  // A link and its zone are one timezone: the City routes without a limitation.
  const metro = await feed('metro', 'America/New_York', [['M1', [['A', '08:00:00'], ['X', '08:10:00']]]])
  const connector = await feed('connector', 'US/Eastern', [['C1', [['X', '08:20:00'], ['B', '08:35:00']]]])
  const eastern = resident(build('eastern', [['metro', metro], ['connector', connector]], osmPath))
  const joined = await eastern({ kind: 'route', origin: { stopId: 'metro\u001fA' }, destination: { stopId: 'connector\u001fB' },
    serviceDate: '2026-07-01', time: '07:30', horizonMinutes: 120, maxWalkKm: 0.5, requireTransitRide: true, includeLimitations: true })
  assert.equal(joined.status, 'ok', JSON.stringify(joined))
  assert.deepEqual(rides(joined).map(([id]) => id), ['M1', 'C1'])
  assert(!(joined.datasetLimitations ?? []).some(item => item.code === 'multiple_agency_timezones'))
  console.log('Agency timezones passed: cross-feed transfers across both DST changes, arrive-by, feed-local overnight days and link resolution.')
} finally {
  for (const child of children) if (child.exitCode === null) { child.kill(); await once(child, 'exit') }
  fs.rmSync(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
