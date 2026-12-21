import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { execFileSync, spawnSync } from 'node:child_process'
import Papa from 'papaparse'
import { checkAnalysisStream } from './helpers/analysis-stream.mjs'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'
import { inspectNationalStaticTopologySidecar } from '../src/server/national-gtfs-store.mjs'
import { DatabaseSync } from 'node:sqlite'
import { readGtfsRouteAnalysis } from '../src/server/gtfs-analysis-store.mjs'

const root = path.resolve(import.meta.dirname, '..')
const cliPath = process.env.VIGO_CLI_PATH ? path.resolve(process.env.VIGO_CLI_PATH) : path.join(root, 'public', 'vigo.mjs')
const executable = cliPath.endsWith('.mjs') ? process.execPath : cliPath
const prefix = cliPath.endsWith('.mjs') ? [cliPath] : []
const parseResult = text => { const value = JSON.parse(text); return value.trace ?? value }
const traceArguments = args => ['route','matrix','reach','stream'].includes(args[0]) ? [...args, '--diagnostics=trace'] : args
const run = (args) => execFileSync(executable, [...prefix, ...traceArguments(args)], { encoding: 'utf8' })
const invoke = (args) => spawnSync(executable, [...prefix, ...traceArguments(args)], { encoding: 'utf8' })

assert(fs.existsSync(cliPath), 'Built CLI is missing.')

const temporaryRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-cli-'))
try {
  const { gtfsPath, osmPath } = await writeCliFixtureInputs(temporaryRoot)
  const cityPath = path.join(temporaryRoot, 'fixture-city')
  const city = parseResult(run(['build', `--gtfs=${gtfsPath}`, `--osm=${osmPath}`, `--output=${cityPath}`]))

  assert.equal(city.schemaVersion, 'vigo.city.v1')
  assert.equal(city.kind, 'city')
  assert.match(city.builtAt, /^\d{4}-\d{2}-\d{2}T/u)
  assert.match(city.revisionId, /^\d{8}T\d{6}-\d{3}Z$/u)
  assert.equal(city.name, 'fixture-city')
  assert.match(city.inputs.gtfs[0].sha256, /^[a-f0-9]{64}$/)
  assert(city.inputs.gtfs[0].bytes > 0)
  assert.deepEqual(city.inputs.gtfs.map((source) => Object.keys(source).sort()), [['bytes', 'name', 'scope', 'sha256']])
  assert.deepEqual(Object.keys(city.inputs.osmPbf), ['name'])
  assert.equal(city.routingStore.connectionCount, 2)
  assert.equal(city.streetStore.edgeCount, 4)
  assert.equal(typeof city.timing.rawCompilerConcurrency.gtfsAndOsmParallel, 'boolean')
  assert(fs.existsSync(path.join(cityPath, 'network.json')))
  assert(fs.existsSync(path.join(cityPath, 'routing', 'project.sqlite')))
  assert(fs.existsSync(path.join(cityPath, 'osm', 'street-index.sqlite')))
  assert.equal(inspectNationalStaticTopologySidecar(path.join(cityPath, 'routing', 'project.sqlite')).ready, true,
    'The CLI must publish current topology without needing a repair on the first query.')

  checkAnalysisStream(cityPath, executable, prefix)

  const originalManifest = fs.readFileSync(path.join(cityPath, 'network.json'), 'utf8')
  const buildArguments = ['build', `--gtfs=${gtfsPath}`, `--osm=${osmPath}`, `--output=${cityPath}`]
  assert.equal(invoke(buildArguments).status, 2, 'Replacing a City requires explicit --replace.')
  const invalidGtfsPath = path.join(temporaryRoot, 'invalid.zip')
  fs.writeFileSync(invalidGtfsPath, 'not a GTFS archive')
  const failedReplacement = invoke([
    'build', `--gtfs=${invalidGtfsPath}`, `--osm=${osmPath}`, `--output=${cityPath}`, '--replace',
  ])
  assert.equal(failedReplacement.status, 2, 'A failed compiler must fail the build.')
  assert.equal(fs.readFileSync(path.join(cityPath, 'network.json'), 'utf8'), originalManifest)
  const replacement = parseResult(run([...buildArguments, '--replace']))
  assert.equal(replacement.name, city.name)
  assert.notEqual(replacement.revisionId, city.revisionId)
  assert.deepEqual(parseResult(fs.readFileSync(path.join(cityPath, 'network.json'), 'utf8')), replacement)
  assert(!fs.readdirSync(temporaryRoot).some((name) => name.startsWith('.fixture-city.vigo-')),
    'Successful and failed compilation must release and clean staging directories.')

  const merged = parseResult(run([
    'build', `--gtfs=${gtfsPath}`, `--gtfs=${gtfsPath}`, '--gtfs-scope=east', '--gtfs-scope=west',
    `--osm=${osmPath}`, `--output=${path.join(temporaryRoot, 'merged city')}`,
  ]))
  assert.equal(merged.name, 'merged city')
  assert.deepEqual(merged.sources.gtfs.map((source) => source.scope), ['east', 'west'])
  assert.equal(merged.routingStore.connectionCount, city.routingStore.connectionCount * 2)

  const privateInputs = path.join(temporaryRoot, 'private-inputs')
  fs.mkdirSync(privateInputs)
  const terminalFixture = await writeCliFixtureInputs(privateInputs, { terminalAccess: true })
  const terminalCityPath = path.join(temporaryRoot, 'terminal-city')
  const terminalCity = parseResult(run(['build', `--gtfs=${terminalFixture.gtfsPath}`,
    `--osm=${terminalFixture.osmPath}`, `--output=${terminalCityPath}`, '--private-access=endpoints']))
  assert.equal(terminalCity.streetStore.terminalAccess.model, 'authorized_endpoints')
  assert.equal(terminalCity.streetStore.terminalAccess.privateWays, 2)
  const terminalRequest = path.join(temporaryRoot, 'terminal-route.json')
  fs.writeFileSync(terminalRequest, JSON.stringify({ origin: { coordinate: [-77.054, 38.9] }, destination: 'B', allowLongWalk: false }))
  const terminalRoute = parseResult(run(['route', `--city=${terminalCityPath}`, `--request=${terminalRequest}`,
    '--time=08:30', '--time-preference=arrive', '--service-date=2026-07-15', '--max-walk=0.6', '--max-transfers=1']))
  assert.equal(terminalRoute.status, 'ready')
  assert.equal(terminalRoute.result.diagnostics.walkingAccessPermission, 'authorized_endpoints')
  assert.equal(terminalRoute.result.transfers, 1)

  const help = run(['--help'])
  for (const command of ['build', 'capabilities', 'inspect', 'route', 'matrix', 'reach', 'compare']) {
    assert(help.includes(`vigo ${command}`), `Help is missing ${command}.`)
  }
  for (const removed of ['build-network', 'one-to-many', 'isochrone', 'route-ndjson', 'prepare']) {
    assert(!help.includes(`vigo ${removed}`), `Help still exposes ${removed}.`)
    assert.notEqual(invoke([removed, '--help']).status, 0, `${removed} still runs.`)
  }

  const inspected = parseResult(run(['inspect', `--city=${cityPath}`]))
  assert.equal(inspected.schema, 'vigo.info.v1')
  assert.equal(inspected.revision, replacement.revisionId)
  assert.equal(inspected.sources.gtfs[0].name, path.basename(gtfsPath))
  assert.equal(inspected.sources.osm.name, path.basename(osmPath))

  const routeRequest = path.join(temporaryRoot, 'route.json')
  fs.writeFileSync(routeRequest, JSON.stringify({ origin: 'A', destination: 'B', requireTransitRide: true }))
  const route = parseResult(run([
    'route', `--city=${cityPath}`, `--request=${routeRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2',
  ]))
  const pipedRoute = parseResult(execFileSync(executable, [...prefix, 'route', '--diagnostics=trace', `--city=${cityPath}`, '--request=-',
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2', '--output=-'], {
    encoding: 'utf8', cwd: temporaryRoot, input: fs.readFileSync(routeRequest, 'utf8'),
  }))
  assert.deepEqual(pipedRoute.query, route.query)
  assert.equal(pipedRoute.result.durationMinutes, route.result.durationMinutes)
  assert.equal(pipedRoute.status, route.status)
  assert(!fs.existsSync(path.join(temporaryRoot, '-')), '--output=- must not create a file named -')
  const inspectPath = path.join(temporaryRoot, 'inspect.json')
  const savedInspection = parseResult(run(['inspect', `--city=${cityPath}`, `--output=${inspectPath}`]))
  assert.deepEqual(savedInspection, inspected)
  assert.deepEqual(parseResult(fs.readFileSync(inspectPath, 'utf8')), inspected)
  assert.equal(route.schemaVersion, 'vigo.result.route.v1')
  assert.equal(route.kind, 'route')
  assert.equal(route.status, 'ready')
  assert.equal(route.result.status, 'ready')
  assert.equal(route.query.routingDataMode, 'scheduled')
  assert.equal(route.result.diagnostics.routingDataMode, 'scheduled')
  assert(!Object.hasOwn(route.result.diagnostics.searchStats, 'resultCachePolicy'))
  assert(Number.isFinite(route.timing.openMs) && Number.isFinite(route.timing.computeMs))
  const removedRouteOption = invoke([
    'route', `--city=${cityPath}`, `--request=${routeRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--routing-preference=fastest',
  ])
  assert.equal(removedRouteOption.status, 2)
  assert(removedRouteOption.stderr.includes('--objective=earliest_arrival'))

  const windowRequest = path.join(temporaryRoot, 'window-route.json')
  const windowArgs = ['route', `--city=${cityPath}`, `--request=${windowRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2']
  const windowBase = { origin: 'A', destination: 'B', requireTransitRide: true }
  fs.writeFileSync(windowRequest, JSON.stringify({ ...windowBase, departureWindowMinutes: 5 }))
  const windowRoute = parseResult(run(windowArgs))
  assert.equal(windowRoute.query.departureWindowMinutes, 5)
  assert.equal(windowRoute.result.diagnostics.departureWindow.sampleCount, 11)
  assert.equal(parseResult(run([...windowArgs, '--departure-window=0'])).query.departureWindowMinutes, 0)
  assert.equal(invoke([...windowArgs, '--time-preference=arrive']).status, 2)
  for (const unsupported of [{ windowMinutes: 5 }, { windowStepMinutes: 1 }]) {
    fs.writeFileSync(windowRequest, JSON.stringify({ ...windowBase, ...unsupported }))
    const response = invoke(windowArgs)
    assert.equal(response.status, 2)
    assert.match(response.stderr, /require the standalone Rust CLI/)
  }

  const modeRequest = path.join(temporaryRoot, 'mode-route.json')
  const realtimeSnapshot = {
    sourceUrl: 'https://example.test/cli-trip-updates.pb',
    feedTimestamp: Math.floor(Date.now() / 1000),
    tripUpdates: ['T1', 'T2'].map(tripId => ({ tripId, startDate: '20260715', scheduleRelationship: 'CANCELED' })),
  }
  for (const timePreference of ['depart', 'arrive']) {
    const modeArgs = ['route', `--city=${cityPath}`, `--request=${modeRequest}`,
      `--time=${timePreference === 'arrive' ? '08:30' : '07:55'}`, `--time-preference=${timePreference}`,
      '--service-date=2026-07-15', '--max-walk=0.2']
    const fixture = { origin: 'A', destination: 'B', requireTransitRide: true, realtimeSnapshot }
    fs.writeFileSync(modeRequest, JSON.stringify({ ...fixture, routingDataMode: 'realtime' }))
    const live = parseResult(run(modeArgs))
    assert.equal(live.query.routingDataMode, 'realtime')
    assert.equal(live.result.diagnostics.routingDataMode, 'realtime')
    assert.equal(live.result.diagnostics.realtimeRouting.canceledTrips, 2)
    assert.equal(live.status, 'blocked', 'Both canceled rides must be absent from the CLI result.')
    const scheduled = parseResult(run([...modeArgs, '--data-mode=scheduled']))
    assert.equal(scheduled.query.routingDataMode, 'scheduled', 'The flag overrides the JSON request mode.')
    assert.equal(scheduled.status, 'ready')
    assert.equal(scheduled.result.diagnostics.realtimeRouting, undefined)
    assert.equal(scheduled.result.diagnostics.routingDataProvenance.realtimeApplied, false)
    assert.equal(scheduled.result.diagnostics.routingDataProvenance.serviceDate, '2026-07-15')
    fs.writeFileSync(modeRequest, JSON.stringify({ ...fixture, traffic: { invalid: 'ignored in scheduled research' } }))
    const defaultScheduled = parseResult(run(modeArgs))
    assert.equal(defaultScheduled.query.routingDataMode, 'scheduled')
    assert.equal(defaultScheduled.result.durationMinutes, scheduled.result.durationMinutes)
    assert.deepEqual(defaultScheduled.result.diagnostics.routingDataProvenance, scheduled.result.diagnostics.routingDataProvenance)
    fs.writeFileSync(modeRequest, JSON.stringify(fixture))
    assert.equal(parseResult(run([...modeArgs, '--data-mode=realtime'])).status, 'blocked')
  }
  for (const routingDataMode of ['live', '', null, 1]) {
    fs.writeFileSync(modeRequest, JSON.stringify({ origin: 'A', destination: 'B', routingDataMode }))
    const invalid = invoke(['route', `--city=${cityPath}`, `--request=${modeRequest}`, '--service-date=2026-07-15'])
    assert.equal(invalid.status, 2)
    assert.match(invalid.stderr, /routingDataMode must be realtime or scheduled/u)
  }
  const modeStreamInput = [
    { id: 'default', origin: 'A', destination: 'B', realtimeSnapshot },
    { id: 'live', origin: 'A', destination: 'B', routingDataMode: 'realtime', realtimeSnapshot },
    { id: 'research', origin: 'A', destination: 'B', routingDataMode: 'scheduled', realtimeSnapshot },
    { id: 'bad-mode', origin: 'A', destination: 'B', routingDataMode: 'live' },
    { id: 'live-matrix', kind: 'matrix', origins: ['A'], destinations: ['B'], routingDataMode: 'realtime', realtimeSnapshot },
  ].map(request => JSON.stringify({ kind: 'route', requireTransitRide: true, ...request })).join('\n') + '\n'
  const modeStream = execFileSync(executable, [...prefix, 'stream', '--diagnostics=trace', `--city=${cityPath}`,
    '--service-date=2026-07-15', '--time=07:55', '--max-walk=0.2'], {
    encoding: 'utf8', input: modeStreamInput,
  }).trim().split('\n').map(line => parseResult(line))
  const residentRequests = [
    ...['walk', 'drive', 'transit'].flatMap(mode => [
      { kind: 'route', mode, origin: 'A', destination: 'B', time: '07:55', maxWalkKm: 0.2 },
      { kind: 'route', mode, origin: 'A', destination: 'B', time: '07:55', maxWalkKm: 0.2 },
    ]),
    { kind: 'route', mode: 'walk', origin: 'A', destination: 'B', waypoints: ['X'], time: '08:30', timePreference: 'arrive' },
    { kind: 'reach', origin: 'A', time: '07:55', maxWalkKm: 0.2, rasterSize: 48, extentRadiusKm: 2 },
    { kind: 'reach', origin: 'A', time: '07:55', maxWalkKm: 0.2, rasterSize: 48, extentRadiusKm: 2 },
    { kind: 'unknown' },
    { kind: 'route', mode: 'walk', origin: 'A', destination: 'B' },
  ]
  const resident = execFileSync(executable, [...prefix, 'stream', '--diagnostics=trace', `--city=${cityPath}`,
    '--service-date=2026-07-15'], {
    encoding: 'utf8', input: residentRequests.map(input => JSON.stringify(input)).join('\n') + '\n',
  }).trim().split('\n').map(line => parseResult(line))
  assert.deepEqual(resident.map(row => row.status), [...Array(9).fill('ready'), 'error', 'ready'])
  // All query modes share the same resident Rust runtime.
  for (const index of [1, 3, 5, 6, 8, 10]) assert.equal(resident[index].timing.openMs, 0)
  for (const index of [0, 2, 4]) assert.equal(resident[index].result.durationMinutes, resident[index + 1].result.durationMinutes)
  assert.equal(resident[6].result.arriveMinutes + (Date.parse(resident[6].result.diagnostics.clockDate ?? '2026-07-15') - Date.parse('2026-07-15')) / 60_000, 510)
  assert.deepEqual(resident[7].surface.values, resident[8].surface.values)
  // The full opening response and pre-encoded resident response have
  // the same public plan. Escaped caller text cannot split a stream record.
  const ids = ['first', 'a\\b"\n},"trace":{"result":"injected"} 🚌']
  const details = execFileSync(executable, [...prefix, 'stream', '--stream-output=detailed', '--service-date=2026-07-15',
    '--time=07:55', '--max-walk=0.2', `--city=${cityPath}`], {
    encoding: 'utf8', input: ids.map(id => JSON.stringify({ id, kind: 'route', mode: 'transit', origin: 'A', destination: 'B' })).join('\n') + '\n',
  }).trim().split('\n').map(line => JSON.parse(line))
  assert.deepEqual(details.map(row => row.id), ids)
  assert.deepEqual(details.map(row => row.sequence), [1, 2])
  assert.equal(details[1].trace.timing.openMs, 0)
  const plans = details.map(({ trace }) => {
    assert.equal(trace.status, 'ready')
    const plan = trace.result
    delete plan.diagnostics.searchStats.queryMs
    delete plan.diagnostics.searchStats.engineQueryMs
    return plan
  })
  assert.deepEqual(plans[1], plans[0])

  const calendarDates = ['2026-07-15', '2026-07-18', '2026-07-19', '2026-07-15']
  const calendarStream = execFileSync(executable, [...prefix, 'stream', '--stream-output=detailed', `--city=${cityPath}`], {
    encoding: 'utf8', input: calendarDates.map(serviceDate => JSON.stringify({
      kind: 'route', origin: 'A', destination: 'B', time: '07:55', maxWalkKm: 0.2, serviceDate,
    })).join('\n') + '\n',
  }).trim().split('\n').map(line => parseResult(line))
  for (const [index, serviceDate] of calendarDates.entries()) {
    const expected = parseResult(execFileSync(executable, [...prefix, 'route', '--diagnostics=trace',
      `--city=${cityPath}`, '--request=-', '--time=07:55', '--max-walk=0.2', `--service-date=${serviceDate}`], {
      encoding: 'utf8', input: JSON.stringify({ origin: 'A', destination: 'B' }),
    }))
    assert.equal(calendarStream[index].query.serviceDate, serviceDate)
    assert.equal(calendarStream[index].status, expected.status)
    assert.equal(calendarStream[index].result?.durationMinutes, expected.result?.durationMinutes)
  }
  assert.deepEqual(modeStream.map(record => record.status), ['ready', 'blocked', 'ready', 'error', 'error'])
  assert.deepEqual(modeStream.slice(0, 3).map(record => record.query.routingDataMode), ['scheduled', 'realtime', 'scheduled'])
  assert.deepEqual(modeStream.slice(0, 3).map(record => record.result.status), ['ready', 'blocked', 'ready'])
  assert.deepEqual(modeStream[0].result.diagnostics.routingDataProvenance, modeStream[2].result.diagnostics.routingDataProvenance)
  assert.match(modeStream[4].error.message, /currently uses scheduled service/u)

  const waypointRequest = path.join(temporaryRoot, 'waypoint-route.json')
  fs.writeFileSync(waypointRequest, JSON.stringify({
    origin: 'A',
    waypoints: ['X'],
    destination: 'B',
  }))
  const waypointRoute = parseResult(run([
    'route', `--city=${cityPath}`, `--request=${waypointRequest}`,
    '--mode=walk', '--time=07:55', '--service-date=2026-07-15',
  ]))
  assert.equal(waypointRoute.status, 'ready')
  assert.equal(waypointRoute.result.waypoints.length, 1)
  assert.equal(waypointRoute.result.diagnostics.orderedPointCount, 3)
  for (const mode of ['walk', 'drive']) {
    for (const time of ['08:30', '00:00']) {
      const arrival = parseResult(run([
        'route', `--city=${cityPath}`, `--request=${waypointRequest}`,
        `--mode=${mode}`, `--time=${time}`, '--time-preference=arrive', '--service-date=2026-07-15',
      ]))
      assert.equal(arrival.status, 'ready')
      const dayOffset = (Date.parse(arrival.result.diagnostics.clockDate ?? '2026-07-15') - Date.parse('2026-07-15')) / 60_000
      assert.equal(arrival.result.arriveMinutes + dayOffset, time === '08:30' ? 510 : 0)
    }
  }

  const streetDirectory = path.join(cityPath, 'osm')
  const streetFiles = fs.readdirSync(streetDirectory)
  const driveArtifacts = streetFiles.filter(name => name.includes('.drive-cch-'))
  assert.equal(driveArtifacts.length, 4, 'City build must publish the drive hierarchy, two metrics and manifest.')
  const walkStructure = path.join(streetDirectory, streetFiles.find(name => name.includes('.street-cch-') && name.endsWith('.structure')))
  fs.renameSync(walkStructure, `${walkStructure}.held`)
  try {
    const independentDrive = parseResult(run(['route', `--city=${cityPath}`, `--request=${routeRequest}`,
      '--mode=drive', '--time=08:00', '--service-date=2026-07-15']))
    assert.equal(independentDrive.status, 'ready', 'Drive startup must not load the pedestrian hierarchy.')
    assert(independentDrive.result.legs.some(leg => leg.type === 'drive'))
    const matrices = execFileSync(executable, [...prefix, 'stream', '--diagnostics=trace', `--city=${cityPath}`,
      '--service-date=2026-07-15'], { encoding: 'utf8', input: [0, 1].map(id => JSON.stringify({
        id, kind: 'matrix', mode: 'drive', origins: [{ coordinate: [-77.05, 38.9] }],
        destinations: [{ coordinate: [-77.03, 38.91] }],
      })).join('\n') + '\n' }).trim().split('\n').map(line => parseResult(line))
    assert(matrices.every(result => result.rows[0].status === 'ready'))
    assert.equal(matrices[1].timing.openMs, 0)
  } finally { fs.renameSync(`${walkStructure}.held`, walkStructure) }
  for (const name of driveArtifacts) fs.renameSync(path.join(streetDirectory, name), path.join(streetDirectory, `${name}.held`))
  try {
    const missing = invoke(['route', `--city=${cityPath}`, `--request=${routeRequest}`,
      '--mode=drive', '--time=08:00', '--service-date=2026-07-15'])
    assert.equal(missing.status, 2)
    assert.match(missing.stderr, /No source-matched drive CCH manifest/)
    assert(driveArtifacts.every(name => !fs.existsSync(path.join(streetDirectory, name))),
      'Queries must not silently regenerate missing required hierarchies.')
  } finally {
    for (const name of driveArtifacts) fs.renameSync(path.join(streetDirectory, `${name}.held`), path.join(streetDirectory, name))
  }

  const matrixRequest = path.join(temporaryRoot, 'matrix.json')
  fs.writeFileSync(matrixRequest, JSON.stringify({
    requireTransitRide: true,
    origins: [{ id: 'a', point: 'A' }],
    destinations: [{ id: 'x', point: 'X' }, { id: 'b', point: 'B' }],
  }))
  const matrixPath = path.join(temporaryRoot, 'matrix-result.json')
  const matrix = parseResult(run([
    'matrix', `--city=${cityPath}`, `--request=${matrixRequest}`,
    `--output=${matrixPath}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2', '--horizon=90',
  ]))
  assert.equal(matrix.schemaVersion, 'vigo.result.matrix.v1')
  assert.equal(matrix.kind, 'matrix')
  assert.equal(matrix.query.routingDataMode, 'scheduled')
  assert.deepEqual(matrix.rows.map((row) => row.destinationId), ['x', 'b'])
  assert(matrix.rows.every((row) => row.status === 'ready'))
  assert(Number.isFinite(matrix.timing.openMs) && Number.isFinite(matrix.timing.computeMs))
  assert.deepEqual(parseResult(fs.readFileSync(matrixPath, 'utf8')), matrix)
  assert(Math.abs(matrix.rows[1].durationMinutes - route.result.durationMinutes) < 0.001,
    'Public transit Route and Matrix must select the same transit journey.')
  assert(route.result.legs.some(leg => leg.type === 'ride'))
  const matrixPublicArgs = ['matrix', `--city=${cityPath}`, `--request=${matrixRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2', '--horizon=90']
  const matrixPublic = JSON.parse(execFileSync(executable, [...prefix, ...matrixPublicArgs], { encoding: 'utf8' }))
  const matrixTraced = JSON.parse(run(matrixPublicArgs))
  assert.deepEqual(matrixPublic.durationsSeconds, matrixTraced.durationsSeconds,
    'Direct native arrays and detailed Matrix output must preserve cell values.')
  assert.deepEqual(matrixPublic.query, matrixTraced.query,
    'Matrix endpoint IDs and ordering must survive direct native presentation.')
  const earlyMatrixRequest = path.join(temporaryRoot, 'early-matrix.json')
  fs.writeFileSync(earlyMatrixRequest, JSON.stringify({ origins: ['A'], destinations: ['B'],
    requireTransitRide: true, includeJourneys: true }))
  const earlyMatrix = JSON.parse(run(['matrix', `--city=${cityPath}`, `--request=${earlyMatrixRequest}`,
    '--time=01:00', '--time-preference=arrive', '--service-date=2026-07-16', '--horizon=1440', '--max-walk=0.2']))
  assert.equal(earlyMatrix.journeys[0][0].clockDate, '2026-07-15')
  assert.equal(earlyMatrix.journeys[0][0].departureTime, '08:00:00')


  for (const timePreference of ['depart', 'arrive']) {
    for (const maxTransfers of [0, 1]) {
      const options = [`--time-preference=${timePreference}`, '--time=08:00',
        '--service-date=2026-07-15', '--max-walk=0.2', `--max-transfers=${maxTransfers}`]
      const capped = parseResult(run(['route', `--city=${cityPath}`, `--request=${routeRequest}`, ...options]))
      assert.equal(capped.query.maxTransfers, maxTransfers)
      if (capped.result.status === 'ready') assert(capped.result.transfers <= maxTransfers)
      const cappedMatrix = parseResult(run(['matrix', `--city=${cityPath}`, `--request=${matrixRequest}`, ...options]))
      assert.equal(cappedMatrix.query.maxTransfers, maxTransfers)
      assert.equal(cappedMatrix.rows[1].status, capped.result.status)
      if (capped.result.status === 'ready') {
        const field = timePreference === 'arrive' ? 'departMinutes' : 'arriveMinutes'
        assert(Math.abs(cappedMatrix.rows[1][field] - capped.result[field]) <= 0.002)
      }
    }
  }
  for (const maximum of ['-1', '0.5', '32', 'no']) {
    assert.equal(invoke(['route', `--city=${cityPath}`, `--request=${routeRequest}`,
      '--service-date=2026-07-15', `--max-transfers=${maximum}`]).status, 2)
  }

  const largeMatrixRequest = path.join(temporaryRoot, 'large-matrix.json')
  fs.writeFileSync(largeMatrixRequest, JSON.stringify({
    requireTransitRide: true,
    origins: [{ id: 'a', point: 'A' }],
    destinations: Array.from({ length: 1024 }, (_, i) => ({ id: `point_${i}`, point: i % 2 ? 'B' : 'X' })),
  }))
  const largeMatrix = parseResult(run([
    'matrix', `--city=${cityPath}`, `--request=${largeMatrixRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2', '--horizon=90',
  ]))
  assert.equal(largeMatrix.rows.length, 1024)
  for (const [index, row] of largeMatrix.rows.entries()) {
    assert.equal(row.destinationId, `point_${index}`)
    assert.equal(row.status, matrix.rows[index % 2].status)
    assert.equal(row.durationMinutes, matrix.rows[index % 2].durationMinutes)
  }

  for (const timePreference of ['depart', 'arrive']) {
    for (const manyOrigins of [false, true]) {
      fs.writeFileSync(largeMatrixRequest, JSON.stringify({
        requireTransitRide: true,
        origins: Array.from({ length: manyOrigins ? 1024 : 1 }, (_, i) => ({ id: `origin_${i}`, point: 'A' })),
        destinations: Array.from({ length: manyOrigins ? 1 : 1024 }, (_, i) => ({ id: `destination_${i}`, point: 'B' })),
        timePreference,
      }))
      const result = parseResult(run(['matrix', `--city=${cityPath}`, `--request=${largeMatrixRequest}`,
        '--time=08:30', '--service-date=2026-07-15', '--max-walk=0.2', '--horizon=90']))
      assert.equal(result.query.timePreference, timePreference)
      assert.equal(result.rows.length, 1024)
      for (const row of result.rows) {
        assert.equal(row.status, result.rows[0].status)
        assert.equal(row.departMinutes, result.rows[0].departMinutes)
        assert.equal(row.arriveMinutes, result.rows[0].arriveMinutes)
        assert.equal(row.originId, `origin_${row.originIndex}`)
        assert.equal(row.destinationId, `destination_${row.destinationIndex}`)
      }
      if (timePreference === 'arrive') {
        assert.equal(result.rows[0].status, 'ready')
        assert.equal(result.rows[0].arriveMinutes, 510)
        assert(result.rows[0].departMinutes <= 510)
      }
    }
  }

  const streamedMatrices = execFileSync(executable, [...prefix, 'stream', '--diagnostics=trace', `--city=${cityPath}`,
    '--service-date=2026-07-15'], {
    encoding: 'utf8', maxBuffer: 4 * 1024 * 1024,
    input: [
      { id: 'morning', kind: 'matrix', origins: Array.from({ length: 1024 }, (_, i) => ({ id: `point_${i}`, point: 'A' })),
        destinations: [{ id: 'school', point: 'B' }], timePreference: 'arrive', time: '08:30', maxWalkKm: 0.2 },
      { id: 'invalid', kind: 'matrix', origins: [], destinations: [{ id: 'school', point: 'B' }] },
      { id: 'afternoon', kind: 'matrix', origins: [{ id: 'school', point: 'A' }],
        destinations: Array.from({ length: 1024 }, (_, i) => ({ id: `point_${i}`, point: 'B' })),
        timePreference: 'depart', time: '07:55', maxWalkKm: 0.2 },
      { id: 'uncached-route', kind: 'route', origin: 'A', destination: 'B', time: '07:55', disableCache: true,
        horizonMinutes: 240, requireTransitRide: true },
      ...[false, true].map(disableCache => ({ id: `coordinate-matrix-${disableCache}`, kind: 'matrix',
        origins: [{ id: 'home', coordinate: [-77.05, 38.9] }],
        destinations: [{ id: 'near', coordinate: [-77.04, 38.905] }, { id: 'same', coordinate: [-77.05, 38.9] },
          { id: 'duplicate', coordinate: [-77.04, 38.905] }],
        time: '07:55', maxWalkKm: 0.2, disableCache, requireTransitRide: false, includeJourneys: true, includeGeometry: true })),
    ].map(value => JSON.stringify(value)).join('\n') + '\n',
  }).trim().split('\n').map(line => parseResult(line))
  assert.deepEqual(streamedMatrices.map(result => result.status), ['ready', 'error', 'ready', 'ready', 'ready', 'ready'])
  assert.equal(streamedMatrices[3].result.status, 'ready')
  assert.equal(streamedMatrices[3].result.diagnostics.runtime, 'rust')
  assert.equal(streamedMatrices[3].query.horizonMinutes, 240)
  assert.equal(streamedMatrices[3].query.horizonScope, 'timetable_scan')
  assert.equal(streamedMatrices[3].query.requireTransitRide, true)
  assert.equal(streamedMatrices[3].query.disableCache, true)
  assert.equal(streamedMatrices[0].rows.length, 1024)
  assert.equal(streamedMatrices[0].query.timePreference, 'arrive')
  assert.equal(streamedMatrices[0].query.timeMinutes, 510)
  assert.equal(streamedMatrices[0].diagnostics.reverseSearches, 1)
  assert.equal(streamedMatrices[2].rows.length, 1024)
  assert.equal(streamedMatrices[2].query.timeMinutes, 475)
  assert.equal(streamedMatrices[2].timing.openMs, 0, 'Later Matrix requests must reuse the loaded City.')
  assert.equal(streamedMatrices[2].diagnostics.forwardSearches, 1)
  const [cachedMatrix, uncachedMatrix] = streamedMatrices.slice(4)
  assert.equal(uncachedMatrix.query.disableCache, true)
  assert.deepEqual(uncachedMatrix.diagnostics.matrixReuse, { requestedPairs: 3, searchPairs: 2, uniqueOrigins: 1, uniqueDestinations: 2 })
  const stripTiming = value => parseResult(JSON.stringify(value, (key, item) => /Ms$/.test(key) ? undefined : item))
  assert.deepEqual(stripTiming(uncachedMatrix.rows), stripTiming(cachedMatrix.rows))
  assert.deepEqual(uncachedMatrix.rows.map(row => row.destinationId), ['near', 'same', 'duplicate'])
  assert.equal(uncachedMatrix.rows[1].durationMinutes, 0)

  const analyticalRequest = { kind: 'matrix', origins: ['A', 'A'], destinations: ['B'],
    includeJourneys: true, includeGeometry: false, requireTransitRide: true, time: '07:55' }
  const analyticalResults = execFileSync(executable, [...prefix, 'stream', '--stream-output=detailed',
    `--city=${cityPath}`, '--service-date=2026-07-15'], { encoding: 'utf8',
    input: [analyticalRequest, { ...analyticalRequest, journeyFormat: 'full' }].map(JSON.stringify).join('\n')+'\n'
  }).trim().split('\n').map(line => JSON.parse(line).trace)
  const [lean, display] = analyticalResults.map(result => result.rows[0].journey)
  assert(lean.legs.some(leg => leg.type === 'ride'))
  assert.equal(lean.diagnostics, undefined, 'Analytical journeys do not repeat Studio diagnostics per cell')
  assert(lean.legs.filter(leg => leg.type === 'ride').every(leg => leg.boardSequence !== undefined))
  for (const key of ['departMinutes', 'arriveMinutes', 'durationMinutes', 'transfers', 'walkMinutes', 'rideMinutes', 'waitMinutes']) {
    assert.equal(lean[key], display[key], key)
  }
  const legClocks = journey => journey.legs.map(leg => [leg.type, leg.fromStopId ?? null,
    leg.toStopId ?? null, leg.tripId ?? null, leg.startMinutes, leg.endMinutes])
  assert.deepEqual(legClocks(lean), legClocks(display))

  // Worker scheduling must preserve ordered responses, errors and full journeys.
  const workerInput = [
    { kind: 'matrix', origins: [{ id: 'a', point: 'A' }, { id: 'copy', point: 'A' }],
      destinations: [{ id: 'b', point: 'B' }], includeJourneys: true, time: '07:55', maxWalkKm: 0.2 },
    { id: 'bad', kind: 'matrix', origins: [], destinations: ['B'] },
    { id: 'last', kind: 'route', origin: 'A', destination: 'B', time: '07:55', maxWalkKm: 0.2 },
  ].map(JSON.stringify).join('\n') + '\n'
  const workerResults = [1, 2].map(workers => execFileSync(executable,
    [...prefix, 'stream', `--workers=${workers}`, `--city=${cityPath}`, '--service-date=2026-07-15'],
    { input: workerInput, encoding: 'utf8', maxBuffer: 8 * 1024 * 1024 }).trim().split('\n').map(JSON.parse))
  const semantic = result => JSON.parse(JSON.stringify(result, (key, value) =>
    ['timing', 'diagnostics', 'generatedAt', 'createdAt', 'computeUs', 'requestId'].includes(key) ? undefined : value))
  assert.deepEqual(workerResults[1].map(semantic), workerResults[0].map(semantic))
  assert.deepEqual(workerResults[1].map(result => result.sequence), [1, 2, 3])
  assert.deepEqual(workerResults[1].map(result => result.id), [undefined, 'bad', 'last'])

  const reachRequest = path.join(temporaryRoot, 'reach.json')
  fs.writeFileSync(reachRequest, JSON.stringify({ origin: 'A', cutoffsMinutes: [1.25, 15, 40], extentRadiusKm: 2, rasterSize: 48 }))
  const reachPath = path.join(temporaryRoot, 'reach-result.json')
  const reach = parseResult(run([
    'reach', `--city=${cityPath}`, `--request=${reachRequest}`, `--output=${reachPath}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2',
  ]))
  assert.equal(reach.schemaVersion, 'vigo.result.reach.v1')
  assert.equal(reach.kind, 'reach')
  assert.deepEqual(reach.query.cutoffsMinutes, [1.25, 15, 40], 'CLI preserves exact cutoffs, including budgets below five minutes')
  assert.equal(reach.query.routingDataMode, 'scheduled')
  assert.equal(reach.surface.values.length, 48 * 48)
  assert.equal(reach.contours.type, 'FeatureCollection')
  assert(Array.isArray(reach.surface.fullValues), 'The full-network raster must serialize as a JSON array.')
  assert.equal(reach.surface.fullValues.length, 48 * 48)
  assert.equal(reach.fullContours.type, 'FeatureCollection')
  assert.equal(reach.diagnostics.owner, 'rust_standalone_runtime', 'CLI Reach runs in the vigo executable')
  assert(Number.isFinite(reach.timing.openMs) && Number.isFinite(reach.timing.computeMs))
  assert(fs.existsSync(reachPath))
  const streetReach = parseResult(run([
    'reach', `--city=${cityPath}`, `--request=${reachRequest}`, '--street-edges',
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=1.2',
  ]))
  const areaReach = parseResult(run([
    'reach', `--city=${cityPath}`, `--request=${reachRequest}`, '--street-edges=false',
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=1.2',
  ]))
  assert.equal(streetReach.surface.edges.schemaVersion, 'vigo.street.edge-bundle.v2')
  assert(streetReach.surface.edges.count > 0)
  assert(streetReach.surface.edges.count >= streetReach.surface.diagnostics.reachedEdgeCount,
    'CLI must retain every reached directed street edge.')
  assert.equal(streetReach.surface.diagnostics.edgeEvidenceTruncated, false)
  assert(streetReach.fullAreas.features.length > 0, 'Sparse reachable streets must still produce area polygons.')
  for (const collection of [streetReach.areas, streetReach.fullAreas]) {
    assert.equal(collection.type, 'FeatureCollection')
    for (const feature of collection.features) {
      assert(['Polygon', 'MultiPolygon'].includes(feature.geometry.type))
      const polygons = feature.geometry.type === 'Polygon' ? [feature.geometry.coordinates] : feature.geometry.coordinates
      for (const polygon of polygons) for (const ring of polygon) {
        assert(ring.length >= 4)
        assert.deepEqual(ring[0], ring.at(-1), 'Reach area rings must close for GIS export.')
      }
    }
  }
  assert.deepEqual(streetReach.surface.values, areaReach.surface.values, 'Requesting edges must preserve the numerical surface.')
  assert.deepEqual(streetReach.fullContours, areaReach.fullContours)
  assert.deepEqual(streetReach.fullAreas, areaReach.fullAreas)
  const streamQueries = [
    { id: 'numeric-clock', kind: 'route', origin: 'A', destination: 'B', time: 475 },
    { id: 'minutes-clock', kind: 'route', origin: 'A', destination: 'B', timeMinutes: 475 },
    { id: 'matrix', kind: 'matrix', origins: ['A'], destinations: ['B'], time: '07:55' },
    { id: 'surface', kind: 'reach', origin: 'A', cutoffsMinutes: [1.25, 15, 40], extentRadiusKm: 2,
      rasterSize: 48, includeStreetEdges: true, maxWalkKm: 1.2, time: '07:55' },
    { id: 'wrong-date', kind: 'route', origin: 'A', destination: 'B', serviceDate: '2026-07-16' },
    { id: 'missing-kind', origin: 'A', destination: 'B' },
    { id: 'bad-edges', kind: 'reach', origin: 'A', includeStreetEdges: 'yes' },
    { id: 'null-clock', kind: 'route', origin: 'A', destination: 'B', time: null },
    { id: 'recovery', kind: 'route', origin: 'A', destination: 'B', time: '07:55' },
  ]
  const streamed = execFileSync(executable, [...prefix, 'stream', '--diagnostics=trace', `--city=${cityPath}`,
    '--max-walk=0.2'], {
    encoding: 'utf8', input: streamQueries.map(query => JSON.stringify({ serviceDate: '2026-07-15', ...(['route', 'matrix'].includes(query.kind) ? { requireTransitRide: true } : {}), ...query })).join('\n') + '\n',
    maxBuffer: 8 * 1024 * 1024,
  }).trim().split('\n').map(line => parseResult(line))
  assert.deepEqual(streamed.map(result => result.id), streamQueries.map(query => query.id))
  assert.deepEqual(streamed.map(result => result.sequence), streamQueries.map((_, index) => index + 1))
  assert.deepEqual(streamed.map(result => result.status), ['ready', 'ready', 'ready', 'ready', 'ready', 'error', 'error', 'error', 'ready'])
  for (const index of [0, 1, 8]) assert.equal(streamed[index].result.durationMinutes, route.result.durationMinutes)
  assert.equal(streamed[2].rows[0].durationMinutes, route.result.durationMinutes)
  assert.deepEqual(streamed[3].surface.values, streetReach.surface.values)
  assert.deepEqual(streamed[3].surface.edges, streetReach.surface.edges)
  assert.deepEqual(streamed[3].fullContours, streetReach.fullContours)
  assert.deepEqual(streamed[3].fullAreas, streetReach.fullAreas)
  // Reach opens its own resident vigo runtime on first use.
  for (const index of [1, 2]) assert.equal(streamed[index].timing.openMs, 0, 'Mixed queries reuse the resident transit preparation.')
  assert.equal(streamed[4].query.serviceDate, '2026-07-16')
  assert.match(streamed[5].error.message, /requires kind/u)
  assert.match(streamed[6].error.message, /must be a boolean/u)
  assert.match(streamed[7].error.message, /expected HH:MM/u)
  for (const [command, contents] of [['matrix', { origins: ['A'], destinations: ['B'] }], ['reach', { origin: 'A' }]]) {
    const unsupportedPath = path.join(temporaryRoot, `${command}-realtime.json`)
    fs.writeFileSync(unsupportedPath, JSON.stringify({ ...contents, routingDataMode: 'realtime', realtimeSnapshot }))
    const unsupported = invoke([command, `--city=${cityPath}`, `--request=${unsupportedPath}`, '--service-date=2026-07-15'])
    assert.equal(unsupported.status, 2)
    assert.match(unsupported.stderr, /currently uses scheduled service/u)
  }
  assert.equal(invoke([
    'reach', `--city=${cityPath}`, `--request=${reachRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--mode=bicycle',
  ]).status, 2, 'Unsupported Reach modes must not silently run transit.')
  const removedReachOption = invoke([
    'reach', `--city=${cityPath}`, `--request=${reachRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--radius=2',
  ])
  assert.equal(removedReachOption.status, 2)
  assert(removedReachOption.stderr.includes('--extent-radius'))

  const scenarioReachRequest = path.join(temporaryRoot, 'scenario-reach.json')
  fs.writeFileSync(scenarioReachRequest, JSON.stringify({
    origin: 'A',
    cutoffsMinutes: [15, 40],
    extentRadiusKm: 2,
    rasterSize: 48,
    scenario: {
      name: 'Crosstown service',
      services: [{
        name: 'Crosstown',
        headwayMinutes: 10,
        stops: [
          { label: 'Alpha', coordinate: [-77.050, 38.900] },
          { label: 'Bravo', coordinate: [-77.030, 38.910] },
        ],
      }],
    },
  }))
  const scenarioReach = parseResult(run([
    'reach', `--city=${cityPath}`, `--request=${scenarioReachRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2',
  ]))
  assert.equal(scenarioReach.query.scenario.name, 'Crosstown service')
  assert.equal(scenarioReach.query.scenario.services.length, 1)
  assert.equal(scenarioReach.scenarioStops.length, 2)
  assert.equal(scenarioReach.surface.values.length, 48 * 48)

  const timetablePath = path.join(cityPath, 'routing', 'project.sqlite')
  const timetable = new DatabaseSync(timetablePath, { readOnly: true })
  const scheduledRouteId = timetable.prepare('SELECT route_id FROM routes ORDER BY route_id LIMIT 1').get().route_id
  timetable.close()
  const scheduledPattern = readGtfsRouteAnalysis(timetablePath, scheduledRouteId, { includeTripIds: true }).routes[0]
  fs.writeFileSync(scenarioReachRequest, JSON.stringify({
    ...parseResult(fs.readFileSync(reachRequest, 'utf8')),
    scenario: { services: [{ operation: 'replace', sourceRouteId: scheduledRouteId,
      sourcePatternId: scheduledPattern.patternId, routeScope: 'pattern' }] },
  }))
  const preserved = parseResult(run([
    'reach', `--city=${cityPath}`, `--request=${scenarioReachRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2',
  ]))
  assert.equal(preserved.query.scenario.services[0].scheduleMode, 'preserve-trips')
  assert.equal(preserved.query.scenario.services[0].scheduledTrips.length, scheduledPattern.tripIds.length,
    'CLI service-date flags must hydrate the exact active trips even when JSON omits a date.')
  assert.deepEqual(preserved.surface.values, reach.surface.values, 'A no-op CLI replacement keeps the baseline accessibility.')

  const replacementRequest = { ...parseResult(fs.readFileSync(reachRequest, 'utf8')),
    scenario: { services: [{ headwayMinutes: 10, stops: [
      { label: 'Alpha', coordinate: [-77.050, 38.900] },
      { label: 'Bravo', coordinate: [-77.030, 38.910] },
    ] }] } }
  replacementRequest.scenario.services[0].operation = 'replace'
  replacementRequest.scenario.services[0].scheduleMode = 'frequency'
  replacementRequest.scenario.services[0].sourceRouteId = 'R1'
  fs.writeFileSync(scenarioReachRequest, JSON.stringify(replacementRequest))
  const replaced = parseResult(run([
    'reach', `--city=${cityPath}`, `--request=${scenarioReachRequest}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2',
  ]))
  assert.equal(replaced.query.scenario.excludedRouteIds.length, 1,
    'Replacing service must remove its scheduled baseline in CLI and Python Reach.')
  assert.match(replaced.query.scenario.excludedRouteIds[0], /R1$/)
  replacementRequest.scenario.services.push({ ...replacementRequest.scenario.services[0] })
  fs.writeFileSync(scenarioReachRequest, JSON.stringify(replacementRequest))
  const conflicting = invoke([
    'reach', `--city=${cityPath}`, `--request=${scenarioReachRequest}`,
    '--time=07:55', '--service-date=2026-07-15',
  ])
  assert.equal(conflicting.status, 2)
  assert.match(conflicting.stderr, /Conflicting replacement services/)
  replacementRequest.scenario.services.pop()
  replacementRequest.scenario.services[0].sourceRouteId = 'missing-route'
  fs.writeFileSync(scenarioReachRequest, JSON.stringify(replacementRequest))
  assert.equal(invoke([
    'reach', `--city=${cityPath}`, `--request=${scenarioReachRequest}`,
    '--time=07:55', '--service-date=2026-07-15',
  ]).status, 2, 'A missing source route cannot silently turn replacement into added service.')

  const odPath = path.join(temporaryRoot, 'od.csv')
  const routesPath = path.join(temporaryRoot, 'routes.csv')
  fs.writeFileSync(odPath, 'id,origin_stop_id,destination_stop_id\nfirst,A,B\nsecond,A,B\n')
  const batch = parseResult(run([
    'route', `--city=${cityPath}`, `--input=${odPath}`, `--output=${routesPath}`,
    '--time=07:55', '--service-date=2026-07-15', '--max-walk=0.2',
  ]))
  const rows = Papa.parse(fs.readFileSync(routesPath, 'utf8'), { header: true, skipEmptyLines: true }).data
  assert.equal(batch.schemaVersion, 'vigo.result.route.v1')
  assert.equal(batch.query.routingDataMode, 'scheduled')
  assert(batch.results.every(result => result.plan.diagnostics.routingDataMode === 'scheduled'))
  assert.equal(batch.rows.ready, 2)
  assert.equal(batch.results.length, 2)
  assert(rows.every((row) => !Object.hasOwn(row, 'cache_hit') && !Object.hasOwn(row, 'cache_key')))

  const before = path.join(temporaryRoot, 'before.json')
  const after = path.join(temporaryRoot, 'after.json')
  fs.writeFileSync(before, JSON.stringify({ kind: 'route', result: { status: 'ready', durationMinutes: 20, transfers: 1 } }))
  fs.writeFileSync(after, JSON.stringify({ kind: 'route', result: { status: 'ready', durationMinutes: 17, transfers: 0 } }))
  const comparison = parseResult(run(['compare', `--before=${before}`, `--after=${after}`]))
  assert.equal(comparison.schemaVersion, 'vigo.result.comparison.v1')
  assert.equal(comparison.change.durationChangeMinutes, -3)
  assert.equal(comparison.change.transferChange, -1)

  const noCity = invoke(['route', `--request=${routeRequest}`, '--service-date=2026-07-15'])
  assert.equal(noCity.status, 2)
  assert(noCity.stderr.includes('requires --city'))

  console.log('Canonical VIGO CLI passed.')
} finally {
  fs.rmSync(temporaryRoot, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
