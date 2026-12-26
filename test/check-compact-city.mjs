// A City keeps its departures and access context compactly. Everything that
// reads one must find the timetable of the original layout in it.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'
import { standaloneBinary as binary } from './helpers/standalone-runtime.mjs'
import { compactDepartures, departureReader } from '../src/server/gtfs/departures.mjs'
import { admitNationalRoutingStore } from '../src/server/gtfs/store-metadata.mjs'

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-compact-city-'))
const engine = (args, input) => execFileSync(binary, args, { input, env: { PATH: '', RAYON_NUM_THREADS: '2' }, encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'] })
const files = (city) => {
  const store = path.join(city, 'routing', 'project.sqlite')
  return { store, columns: `${store}.access-context.columns.bin`, manifest: path.join(city, 'network.json') }
}
const volatile = new Set(['timing', 'diagnostics', 'meta'])
const plain = (value) => Array.isArray(value) ? value.map(plain) : value && typeof value === 'object'
  ? Object.fromEntries(Object.entries(value).filter(([key]) => !volatile.has(key)).map(([key, member]) => [key, plain(member)])) : value
const base = { kind: 'route', serviceDate: '2026-07-15', time: '07:55', origin: { stopId: 'A' }, destination: { stopId: 'B' }, maxWalkKm: .2, requireTransitRide: true }
const queries = ['07:30', '07:55', '08:30', '25:10'].flatMap((time) => ['depart_at', 'arrive_by'].map((timePreference) => ({ ...base, time, timePreference })))
const answers = (city) => engine(['stream', '--city', city], queries.map((query) => `${JSON.stringify(query)}\n`).join('')).trim().split('\n').map((line) => plain(JSON.parse(line)))
const timetable = (store) => {
  const db = new DatabaseSync(store, { readOnly: true })
  try {
    admitNationalRoutingStore(db, store)
    const all = (sql) => db.prepare(sql).all()
    const reader = departureReader(db)
    const trips = [...all('SELECT trip_id FROM trips ORDER BY trip_id').map((row) => row.trip_id), 'no such trip']
    return {
      compact: compactDepartures(db),
      rows: { connections: all('SELECT * FROM connections ORDER BY trip_id, stop_sequence'), permissions: all('SELECT * FROM connection_permissions ORDER BY 1, 2') },
      read: plain({ calls: trips.map(reader.calls), span: trips.map(reader.span) }),
    }
  } finally { db.close() }
}
try {
  const inputs = await writeCliFixtureInputs(directory)
  const city = path.join(directory, 'city'), original = path.join(directory, 'original')
  engine(['build', `--gtfs=${inputs.gtfsPath}`, `--osm=${inputs.osmPath}`, `--output=${city}`])
  const compact = timetable(files(city).store)
  assert.equal(compact.compact, true, 'A City is built with compact departures')
  assert(compact.rows.connections.length > 0)
  const expected = answers(city)
  assert(expected.some((answer) => JSON.stringify(answer).includes('"boardings":2')), 'The queries must ride')

  // The original layout and back again.
  const convert = (target, ...options) => JSON.parse(engine(['_repack-gtfs-store', '--store', files(target).store,
    '--street-store', path.join(target, 'osm', 'street-index.sqlite'), '--manifest', files(target).manifest, ...options]))
  fs.cpSync(city, original, { recursive: true })
  assert.equal(convert(original, '--original').changed, true)
  const expanded = timetable(files(original).store)
  assert.equal(expanded.compact, false)
  assert.deepEqual(expanded.rows, compact.rows)
  assert.deepEqual(expanded.read, compact.read)
  assert.deepEqual(answers(original), expected)
  assert.equal(convert(original).changed, true)
  assert.deepEqual(timetable(files(original).store), compact)
  assert.deepEqual(answers(original), expected)
  assert.equal(convert(original).changed, false, 'A compact store stays as it is')
  assert.deepEqual(answers(original), expected)

  // The ready columns of the access context are only ever a copy of it.
  const { columns } = files(city), bytes = fs.readFileSync(columns)
  const damaged = Buffer.from(bytes)
  damaged[bytes.length - 40] ^= 1
  const foreign = Buffer.from(bytes)
  foreign[20] ^= 1
  for (const [name, content] of [['damaged', damaged], ['of another context', foreign], ['cut short', bytes.subarray(0, bytes.length - 3)], ['empty', Buffer.alloc(0)]]) {
    fs.writeFileSync(columns, content)
    assert.deepEqual(answers(city), expected, `Columns ${name} are left aside`)
  }
  fs.rmSync(columns)
  assert.deepEqual(answers(city), expected, 'A City needs no columns')
  assert(!fs.existsSync(columns), 'Queries never write to a City')
  console.log(`Compact City checks passed: ${compact.rows.connections.length} departures, ${queries.length} queries in both layouts and with every kind of column file.`)
} finally { fs.rmSync(directory, { recursive: true, force: true }) }
