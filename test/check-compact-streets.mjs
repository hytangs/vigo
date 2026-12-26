// A City keeps its bicycle network compactly. SQL readers, published engines
// among them, must find the original tables in it, and every bicycle answer
// must be that of the original layout.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'
import { standaloneBinary as binary } from './helpers/standalone-runtime.mjs'

const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-compact-streets-'))
const engine = (args, input) => execFileSync(binary, args, { input, env: { PATH: '', RAYON_NUM_THREADS: '2' }, encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'] })
const streets = (city) => path.join(city, 'osm', 'street-index.sqlite')
const volatile = new Set(['timing', 'diagnostics', 'meta'])
const plain = (value) => Array.isArray(value) ? value.map(plain) : value && typeof value === 'object'
  ? Object.fromEntries(Object.entries(value).filter(([key]) => !volatile.has(key)).map(([key, member]) => [key, plain(member)])) : value
const places = [[-77.054, 38.9], [-77.05, 38.9], [-77.04, 38.905], [-77.03, 38.91]]
const base = { mode: 'bike', serviceDate: '2026-07-15', time: '08:00', maxWalkKm: .9, maxStreetKm: 10 }
const queries = ['fast', 'quiet'].flatMap((profile) => [
  ...places.flatMap((origin) => places.filter((place) => place !== origin).map((destination) => ({ ...base, kind: 'route', bike: { profile }, origin, destination }))),
  { ...base, kind: 'matrix', bike: { profile }, origins: places, destinations: places },
])
const answers = (city) => engine(['stream', '--city', city], queries.map((query) => `${JSON.stringify(query)}\n`).join('')).trim().split('\n').map((line) => plain(JSON.parse(line)))
const read = (city, use, options = { readOnly: true }) => {
  const db = new DatabaseSync(streets(city), options)
  try { return use(db) } finally { db.close() }
}
const network = (city) => read(city, (db) => ({
  edges: db.prepare('SELECT from_node,to_node,distance_cm,way_id,attributes,stress FROM bike_edges ORDER BY rowid').all(),
  nodes: db.prepare('SELECT node_id,lon_e7,lat_e7 FROM bike_nodes ORDER BY node_id').all(),
  links: db.prepare('SELECT bike_node,walk_node FROM bike_walk_nodes ORDER BY bike_node').all(),
}))
const layout = (city) => read(city, (db) => Object.fromEntries(db.prepare("SELECT name,type FROM sqlite_master WHERE name LIKE 'bike_%'").all().map(({ name, type }) => [name, type])))
try {
  const inputs = await writeCliFixtureInputs(directory)
  const city = path.join(directory, 'city'), original = path.join(directory, 'original')
  engine(['build', `--gtfs=${inputs.gtfsPath}`, `--osm=${inputs.osmPath}`, '--street-modes=walk,drive,bike', `--output=${city}`])
  assert.deepEqual([layout(city).bike_edges, layout(city).bike_walk_nodes, layout(city).bike_runs], ['view', 'view', 'table'], 'A City is built with a compact bicycle network')
  const compact = network(city), expected = answers(city)
  assert(compact.edges.length > 0 && compact.links.length > 0)
  assert(expected.some((answer) => answer.journey?.legs.some((leg) => leg.type === 'bike')), 'The queries must ride')

  // The original tables, as earlier versions wrote them, and back again.
  fs.cpSync(city, original, { recursive: true })
  read(original, (db) => db.exec(`
    CREATE TABLE edges AS SELECT from_node,to_node,distance_cm,way_id,attributes,stress FROM bike_edges ORDER BY rowid;
    CREATE TABLE links(bike_node INTEGER PRIMARY KEY,walk_node INTEGER NOT NULL); INSERT INTO links SELECT * FROM bike_walk_nodes;
    DROP VIEW bike_edges; DROP VIEW bike_walk_nodes; DROP TABLE bike_runs; DROP TABLE bike_points;
    ALTER TABLE edges RENAME TO bike_edges; ALTER TABLE links RENAME TO bike_walk_nodes; ALTER TABLE bike_nodes DROP COLUMN walk_node;
    CREATE INDEX bike_edges_from ON bike_edges(from_node);`), {})
  assert.deepEqual(network(original), compact)
  assert.deepEqual(answers(original), expected, 'A City of the original layout gives the same answers')
  const convert = () => JSON.parse(engine(['_repack-street-store', '--street-store', streets(original)]))
  assert.equal(convert().changed, true)
  assert.deepEqual(layout(original), layout(city))
  assert.deepEqual(network(original), compact)
  assert.deepEqual(answers(original), expected)
  assert.equal(convert().changed, false, 'A compact store stays as it is')

  // A damaged network is refused, not ridden.
  read(original, (db) => db.exec('DELETE FROM bike_points WHERE point=2'), {})
  assert.throws(() => engine(['route', '--city', original, '--request', '-'], JSON.stringify(queries[0])), /Invalid bicycle runs/)
  console.log(`Compact street checks passed: ${compact.edges.length} bicycle edges, ${queries.length} queries in both layouts.`)
} finally { fs.rmSync(directory, { recursive: true, force: true }) }
