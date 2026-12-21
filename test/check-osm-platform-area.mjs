import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { execFileSync } from 'node:child_process'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'
import { standaloneBinary } from './helpers/standalone-runtime.mjs'

const root = path.resolve(import.meta.dirname, '..')
const read = file => JSON.parse(fs.readFileSync(file, 'utf8'))
function buildNative({ gtfsPath, osmPath }, city, access) {
  const network = JSON.parse(execFileSync(standaloneBinary, ['build', '--gtfs', gtfsPath, '--osm', osmPath,
    '--private-access', access, '--street-modes', 'walk', '--output', city],
    { cwd: root, stdio: ['ignore', 'pipe', 'pipe'], timeout: 60000 }))
  const terminal = network.streetStore.terminalAccess
  if (access === 'public') {
    assert.deepEqual(terminal, { model: 'public' })
    assert(!fs.readdirSync(path.join(city, 'osm')).some(file => file.endsWith('.terminal-access-v1.json')))
    return
  }
  assert.equal(terminal.sourceNodeIdentityVerified, true)
  assert.equal(terminal.throughPrivateStreets, false)
  const overlay = read(path.join(city, 'osm', terminal.artifact))
  assert.equal(overlay.publicNodeCount, network.streetStore.walkNodeCount)
  assert.equal(overlay.sourceFingerprint, network.sources.osm.sha256)
  return overlay
}
const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-platform-area-'))
try {
  for (const outline of ['platform', 'elevator']) {
    const { gtfsPath, osmPath } = await writeCliFixtureInputs(folder, { platformOutline: outline,
      ...(outline === 'elevator' ? { terminalWayTags: { 14: { wheelchair: 'yes' } } } : {}) })
    const city = path.join(folder, outline)
    execFileSync(process.execPath, ['public/vigo.mjs', 'build', '--gtfs', gtfsPath, '--osm', osmPath, '--output', city],
      { cwd: root, stdio: ['ignore', 'ignore', 'pipe'] })
    const endpoints = city + '-endpoints'
    buildNative({ gtfsPath, osmPath }, city + '-public', 'public')
    const overlay = buildNative({ gtfsPath, osmPath }, endpoints, 'endpoints')
    assert.equal(overlay.publicNodeCount, 3)
    assert.deepEqual(overlay.edgeWayIds, [])
    const durations = []
    for (const runtime of ['node', 'rust', 'endpoints']) {
      const prefix = runtime === 'node' ? [process.execPath, 'public/vigo.mjs'] : [standaloneBinary]
      const request = { origin: { coordinate: [-77.0501, 38.90005] }, destination: { coordinate: [-77.04, 38.905] },
        serviceDate: '2026-07-15', time: '08:00', mode: 'walk', diagnostics: 'trace' }
      const response = JSON.parse(execFileSync(prefix[0], [...prefix.slice(1), 'route', '--city', runtime === 'endpoints' ? endpoints : city, '--request', '-'],
        { cwd: root, input: JSON.stringify(request), encoding: 'utf8', timeout: 30000 })).trace
      const journey = runtime === 'node' ? response.result : response
      assert.equal(journey.status, 'ready', `${runtime}: A ${outline} outline must not capture the origin in an isolated walking loop.`)
      assert(journey.durationMinutes > 10 && journey.durationMinutes < 20)
      durations.push(journey.durationMinutes)
    }
    assert(durations.every(value => Math.abs(value - durations[0]) < 0.001))
  }
  // The public way (11) and authorized one-way lift (13) are open.
  // A private cabin outline must never become an endpoint path.
  const lifts = await writeCliFixtureInputs(folder, { platformOutline: 'elevator', terminalAccess: true,
    terminalWayTags: { 11: { highway: 'elevator' }, 13: { highway: 'elevator', 'oneway:foot': 'yes' },
      14: { area: 'no', access: 'private' } } })
  const overlay = buildNative(lifts, path.join(folder, 'lifts'), 'endpoints')
  assert.equal(overlay.publicNodeCount, 5)
  assert.deepEqual(overlay.sourceWays.map(way => way.id), [12, 13])
  assert.deepEqual(overlay.edgeWayIds, [12, 12, 13])
  for (const [name, options, count] of [
    ['long-public', { terminalNodeCoordinates: { 3: [-76.90, 38.91] } }, 3],
    ['missing-id', { terminalAccess: true, nodeIdOffset: -4 }, 3],
    ['coincident', { terminalNodeCoordinates: { 3: [-77.04, 38.905] } }, 2],
  ]) {
    const inputs = await writeCliFixtureInputs(folder, options)
    assert.equal(buildNative(inputs, path.join(folder, name), 'endpoints').publicNodeCount, count, name)
  }
  for (const direction of ['forward', 'backward']) {
    const inputs = await writeCliFixtureInputs(folder, { terminalAccess: true,
      terminalWayTags: { 13: { [`foot:${direction}:conditional`]: 'no @ (Su)' } } })
    const paths = buildNative(inputs, path.join(folder, 'restricted-' + direction), 'endpoints')
    assert.deepEqual(paths.edgeWayIds, [12, 12, 13])
    const start = paths.nodeLons[paths.edgeSources[2]]
    assert(Math.abs(start - (direction === 'forward' ? -77.05 : -77.052)) < 1e-9)
  }
  const gate = { barrier: 'gate', access: 'private' }
  const locked = { ...gate, locked: 'yes' }
  for (const [order, declarations] of [[0, [gate, locked]], [1, [locked, gate]]]) {
    const inputs = await writeCliFixtureInputs(folder, { terminalAccess: true, terminalNodeTags: { 6: declarations } })
    const gates = buildNative(inputs, path.join(folder, 'duplicate-gate-' + order), 'endpoints')
    assert.deepEqual(gates.edgeWayIds, [], 'A second declaration cannot reopen a locked gate')
    assert.deepEqual(gates.authorizedGateNodeIds, [])
  }
  console.log('Platform and elevator outlines cannot trap coordinate walking; both runtimes retain the mapped street route.')
} finally { fs.rmSync(folder, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 }) }
