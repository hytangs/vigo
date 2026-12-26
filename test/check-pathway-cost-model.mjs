import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { execFileSync, spawn } from 'node:child_process'
import { once } from 'node:events'
import { DatabaseSync } from 'node:sqlite'
import JSZip from 'jszip'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'
import { standaloneBinary } from './helpers/standalone-runtime.mjs'

const root = path.resolve(import.meta.dirname, '..')
const expected = new Map()
let httpChecks = 0
const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-pathway-cost-'))
try {
  const { gtfsPath, osmPath } = await writeCliFixtureInputs(folder)
  const zip = await JSZip.loadAsync(fs.readFileSync(gtfsPath))
  zip.file('stops.txt', 'stop_id,stop_name,stop_lat,stop_lon,location_type,parent_station\n'
    + 'O,Origin,38.899,-77.051,0,\nC,Bus,38.9,-77.05,0,\nS,Station,38.9,-77.05,1,\nA,Entrance,38.9,-77.05,2,S\n'
    + 'N,Inside,,,3,S\nP,Platform,38.9,-77.049,0,S\nB,Destination,38.91,-77.03,0,\n')
  zip.file('stop_times.txt', 'trip_id,arrival_time,departure_time,stop_id,stop_sequence\n'
    + 'T1,07:59:00,07:59:00,O,1\nT1,08:00:00,08:00:00,C,2\nT2,08:01:00,08:01:00,P,1\nT2,08:10:00,08:10:00,B,2\n')
  // Only 60 seconds separate the two rides. A zero supplied for a long
  // walkway or an unpriced link must not let a rider make this transfer.
  const variants = [
    // Name, first pathway, stored minimum, estimated, feasible.
    ['modeled', 'gate,A,N,6,0,,,', 5, true, true],
    ['published', 'gate,A,N,6,0,,70,', 70, false, false],
    ['unknown', 'walk,A,N,1,0,,,', null, false, false],
    ['reverse', 'gate,A,N,6,0,,,', 5, true, false],
    ['zero-gate', 'gate,A,N,6,0,0,0,', 5, true, true],
    ['zero-long', 'walk,A,N,1,0,400,0,', null, true, false],
    ['zero-short', 'walk,A,N,1,0,12,0,', null, true, true],
    ['zero-missing', 'walk,A,N,1,0,,0,', null, false, false],
    ['zero-both', 'lift,A,N,5,0,0,0,', null, false, false],
    ['unpriced-lift', 'lift,A,N,5,0,0,,', null, false, false],
    ['timed-lift', 'lift,A,N,5,0,0,15,', 15, false, true],
    ['fare-reverse', 'fare,N,A,6,1,,5,', 5, false, true],
    // Exit gates are directional. Check both row orders against a slower entrance.
    ['exit-reverse', 'exit,N,A,7,1,,5,', undefined, false, false],
    ['exit-forward', 'exit,A,N,7,1,,5,', 5, false, true],
    ['exit-first', 'exit,N,A,7,1,,5,\nentry,A,N,1,0,,100,', 100, false, false],
    ['exit-last', 'entry,A,N,1,0,,100,\nexit,N,A,7,1,,5,', 100, false, false],
    ['zero-parallel', 'walk,A,N,1,0,400,0,\nother,A,N,1,0,400,70,', 70, false, false],
    ['zero-parallel-last', 'other,A,N,1,0,400,70,\nwalk,A,N,1,0,400,0,', 70, false, false],
  ]
  for (const [variant, firstPath, minimum, estimated, ready] of variants) {
    zip.file('pathways.txt', 'pathway_id,from_stop_id,to_stop_id,pathway_mode,is_bidirectional,length,traversal_time,stair_count\n'
      + firstPath + '\n'
      + (variant === 'reverse' ? 'stairs,P,N,2,0,,,-20\n' : 'stairs,N,P,2,0,,,20\n'))
    fs.writeFileSync(gtfsPath, await zip.generateAsync({ type: 'nodebuffer' }))
    const city = path.join(folder, variant)
    execFileSync(process.execPath, ['public/vigo.mjs', 'build', '--gtfs', gtfsPath, '--osm', osmPath, '--output', city], { cwd: root, stdio: 'pipe' })
    const db = new DatabaseSync(path.join(city, 'routing/project.sqlite'), { readOnly: true })
    const gateRow = db.prepare("SELECT min_transfer_time,provenance,path_distance_m FROM transfers JOIN transfer_provenance USING(from_stop_id,to_stop_id) WHERE from_stop_id='A' AND to_stop_id='N'").get()
    const reverseRow = db.prepare("SELECT min_transfer_time FROM transfers WHERE from_stop_id='N' AND to_stop_id='A'").get()
    db.close()
    assert.equal(gateRow?.min_transfer_time, minimum, variant)
    if (gateRow) assert.equal(gateRow.provenance, estimated ? 'gtfs_pathway_estimated' : 'gtfs_pathway', variant)
    if (['zero-gate', 'timed-lift'].includes(variant)) assert.equal(gateRow.path_distance_m, 0, variant)
    if (['zero-both', 'unpriced-lift'].includes(variant)) assert.equal(gateRow.path_distance_m, null, variant)
    const bidirectionalExit = variant.startsWith('exit-')
    const reverseAllowed = variant === 'fare-reverse' || (bidirectionalExit && variant !== 'exit-forward')
    assert.equal(reverseRow?.min_transfer_time, reverseAllowed ? 5 : undefined, variant)
    for (const arrive of [false, true]) for (const runtime of ['node', 'rust']) {
      const body = { origin: { stopId: 'O' }, destination: { stopId: 'B' }, serviceDate: '2026-07-15', time: arrive ? '08:10' : '07:55', timePreference: arrive ? 'arrive_by' : 'depart_at', requireTransitRide: true, maxTransfers: 1 }
      const prefix = runtime === 'node' ? [process.execPath, 'public/vigo.mjs'] : [standaloneBinary]
      const flags = runtime === 'node' ? ['--service-date', body.serviceDate, '--time', body.time, '--time-preference', arrive ? 'arrive' : 'depart'] : []
      const raw = JSON.parse(execFileSync(prefix[0], [...prefix.slice(1), 'route', '--city', city, '--request', '-', ...flags], { cwd: root, input: JSON.stringify({ ...body, diagnostics: 'trace' }), encoding: 'utf8' }))
      expected.set(`${variant}/${runtime}/${arrive}/route`, raw)
      const trace = raw.trace ?? raw
      const result = trace.result ?? trace
      if (runtime === 'rust') {
        const warningCount = code => result.warnings?.find(w => w.code === code)?.count ?? 0
        assert.equal(warningCount('zero_pathway_traversal_time'), Number(variant.startsWith('zero-')), variant)
        assert.equal(warningCount('bidirectional_exit_gate'), Number(bidirectionalExit), variant)
        assert.equal(warningCount('unpriced_pathways'), Number(['unknown', 'zero-missing', 'zero-both', 'unpriced-lift'].includes(variant)), variant)
      }
      assert.equal(result.status, ready ? 'ready' : 'blocked', `${variant}/${runtime}/${arrive}: ${JSON.stringify(result).slice(0,400)}`)
      if (ready) {
        const text = JSON.stringify(result)
        assert(text.includes('gtfs_pathway_estimated'), 'Estimated costs remain distinguishable in the selected witness.')
        assert(text.includes('unverified'), 'Modeled traversal is not relabeled as published timing.')
        assert(raw.journey.legs.some(leg => leg.quality?.stationTime === 'estimated'), 'Public output identifies estimated station time.')
      }
      const { origin, destination, ...options } = body
      for (const includeJourneys of [false, true]) {
        const rawMatrix = JSON.parse(execFileSync(prefix[0], [...prefix.slice(1), 'matrix', '--city', city, '--request', '-', ...flags], {
          cwd: root, input: JSON.stringify({ ...options, origins: [origin], destinations: [destination], includeJourneys, includeGeometry: includeJourneys, diagnostics: 'trace' }), encoding: 'utf8' }))
        expected.set(`${variant}/${runtime}/${arrive}/matrix/${includeJourneys}`, rawMatrix)
        const matrix = rawMatrix.trace
        const duration = runtime === 'rust' ? matrix.durationsMinutes[0][0] : matrix.rows[0].durationMinutes
        assert(ready ? Number.isFinite(duration) && duration > 0 : duration == null,
          `Matrix ${variant}/${runtime}/${arrive}/${includeJourneys}`)
        if (ready && includeJourneys) assert(JSON.stringify(matrix).includes('gtfs_pathway_estimated'), `Witness ${runtime}/${arrive}: ${JSON.stringify(matrix).slice(0,1600)}`)
      }
    }
    // Check the native HTTP service against the CLI results for the same
    // newly imported City, including blocked outcomes and public provenance.
    {
      const runtime = 'rust'
      const token = 'synthetic-pathway-test-token'
      const server = spawn(standaloneBinary, ['serve', '--city', city, '--port', '0'], { env: { ...process.env, VIGO_API_TOKEN: token } })
      try {
        const port = await new Promise((resolve, reject) => {
          let log = ''
          const timer = setTimeout(() => reject(new Error(`Pathway HTTP startup timed out: ${log}`)), 15000)
          const read = data => {
            log += data
            const match = log.match(/listening on 127\.0\.0\.1:(\d+)/)
            if (match) { clearTimeout(timer); resolve(Number(match[1])) }
          }
          server.stdout.on('data', read); server.stderr.on('data', read)
          server.once('error', error => { clearTimeout(timer); reject(error) })
          server.once('exit', code => { clearTimeout(timer); reject(new Error(`Pathway HTTP exit ${code}: ${log}`)) })
        })
        const post = async (operation, body) => {
          const response = await fetch(`http://127.0.0.1:${port}/v1/${operation}`, {
            method: 'POST', headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
            body: JSON.stringify(body), signal: AbortSignal.timeout(15000),
          })
          assert.equal(response.status, 200, `${variant}/${runtime}/${operation}`)
          return response.json()
        }
        for (const arrive of [false, true]) {
          const body = { origin: { stopId: 'O' }, destination: { stopId: 'B' }, serviceDate: '2026-07-15',
            time: arrive ? '08:10' : '07:55', timePreference: arrive ? 'arrive_by' : 'depart_at',
            requireTransitRide: true, maxTransfers: 1 }
          const route = await post('route', body)
          const reference = expected.get(`${variant}/${runtime}/${arrive}/route`)
          assert.equal(route.status, reference.status)
          assert.deepEqual(route.journey, reference.journey, `${variant}/${runtime}/${arrive}: HTTP/CLI journey`)
          if (ready) assert(route.journey.legs.some(leg => leg.quality?.stationTime === 'estimated'))
          assert.equal(Object.hasOwn(route, 'trace'), false, 'Estimated station time must be visible without trace diagnostics.')
          httpChecks++
          const { origin, destination, ...options } = body
          for (const includeJourneys of [false, true]) {
            const matrix = await post('matrix', { ...options, origins: [origin], destinations: [destination],
              includeJourneys, includeGeometry: includeJourneys })
            const matrixReference = expected.get(`${variant}/${runtime}/${arrive}/matrix/${includeJourneys}`)
            assert.equal(matrix.status, matrixReference.status)
            assert.deepEqual(matrix.durationsSeconds, matrixReference.durationsSeconds)
            assert.deepEqual(matrix.journeys, matrixReference.journeys)
            if (ready && includeJourneys) {
              assert(matrix.journeys?.[0]?.[0]?.legs.some(leg => leg.quality?.stationTime === 'estimated'),
                'Detailed HTTP matrices must expose estimated station time without diagnostics.')
            }
            httpChecks++
          }
        }
      } finally {
        if (server.exitCode === null && server.signalCode === null) {
          const closed = once(server, 'exit'); server.kill(); await closed
        }
      }
    }
  }
  console.log(`Pathway HTTP: ${httpChecks} Route/Matrix checks passed through the native service.`)
  console.log('Pathway import/routing: stair counts, gates, published precedence, missing costs and direction pass in Node and Rust.')
} finally { fs.rmSync(folder, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 }) }
