// A client that sends its next request without a pause, like a Python loop,
// gets the same work done behind its answers as one that pauses: the index of
// the timetable's lines, without which every search reads unrelated trips.
import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import JSZip from 'jszip'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'
import { standaloneBinary as binary } from './helpers/standalone-runtime.mjs'

const root = path.resolve(import.meta.dirname, '..')
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-busy-stream-'))
const city = path.join(directory, 'city')
const clock = minutes => `${String(Math.floor(minutes / 60)).padStart(2, '0')}:${String(minutes % 60).padStart(2, '0')}:00`
try {
  const { gtfsPath, osmPath } = await writeCliFixtureInputs(directory)
  // A line far from the journey, which only a scan of the timetable reads.
  const zip = await JSZip.loadAsync(fs.readFileSync(gtfsPath))
  const table = async (name, rows) => {
    const text = (await zip.file(name).async('string')).trimEnd()
    const fields = text.split(/\r?\n/)[0].split(',')
    zip.file(name, `${text}\n${rows.map(row => fields.map(field => row[field] ?? '').join(',')).join('\n')}\n`)
  }
  const [header, trip] = (await zip.file('trips.txt').async('string')).trim().split(/\r?\n/).map(line => line.split(','))
  const service = trip[header.indexOf('service_id')]
  const [routeHeader, route] = (await zip.file('routes.txt').async('string')).trim().split(/\r?\n/).map(line => line.split(','))
  const stops = Array.from({ length: 10 }, (_, i) => `far-${i}`)
  await table('stops.txt', stops.map((id, i) => ({ stop_id: id, stop_name: id, stop_lat: 39.5 + i / 50, stop_lon: -76 })))
  await table('routes.txt', [{ ...Object.fromEntries(routeHeader.map((field, i) => [field, route[i]])), route_id: 'far', route_short_name: 'Far' }])
  const trips = Array.from({ length: 60 }, (_, i) => ({ id: `far-${i}`, start: 470 + i }))
  await table('trips.txt', trips.map(({ id }) => ({ route_id: 'far', service_id: service, trip_id: id })))
  await table('stop_times.txt', trips.flatMap(({ id, start }) => stops.map((stop, i) => ({
    trip_id: id, stop_id: stop, stop_sequence: i + 1, arrival_time: clock(start + i), departure_time: clock(start + i) }))))
  fs.writeFileSync(gtfsPath, await zip.generateAsync({ type: 'nodebuffer' }))
  execFileSync(process.execPath, [path.join(root, 'public/vigo.mjs'), 'build', `--gtfs=${gtfsPath}`, `--osm=${osmPath}`, `--output=${city}`], { stdio: ['ignore', 'ignore', 'pipe'] })

  const request = JSON.stringify({ kind: 'route', mode: 'transit', requireTransitRide: true, serviceDate: '2026-07-15', time: '07:55',
    origin: { coordinate: [-77.05, 38.9] }, destination: { coordinate: [-77.03, 38.91] }, maxTransfers: 3, maxWalkKm: 0.2, disableCache: true })
  // Sent at once, every request already waits when the one before is answered.
  const run = spawnSync(binary, ['stream', '--city', city, '--stream-output=detailed'],
    { env: { PATH: '', RAYON_NUM_THREADS: '2' }, encoding: 'utf8', maxBuffer: 256 * 1024 * 1024, input: `${request}\n`.repeat(2000) })
  assert.equal(run.status, 0, run.stderr)
  const answers = run.stdout.trim().split('\n').map(line => JSON.parse(line).trace)
  assert.equal(answers.length, 2000)
  for (const answer of answers) {
    assert.equal(answer.status, 'ready')
    assert.equal(answer.arrivalMinutes, 510)
  }
  const read = answers.map(answer => answer.diagnostics.native.scannedDepartures)
  assert(read[0] > 100, `The first request reads the far line too: ${read[0]}`)
  assert(read.at(-1) < 20, `Requests without a pause still read unrelated trips: ${read.at(-1)} departures after ${read.length} requests`)
  console.log(`Busy stream passed: ${read[0]} departures read at first, ${read.at(-1)} once the lines were sorted behind request ${read.findIndex(n => n === read.at(-1))}`)
} finally {
  fs.rmSync(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
