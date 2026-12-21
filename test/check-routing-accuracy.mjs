import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { execFileSync } from 'node:child_process'
import { createRequire } from 'node:module'
import JSZip from 'jszip'
import { nativeGridFixture, loadGridStreetIndex } from './helpers/native-grid-fixture.mjs'
import { standaloneBinary } from './helpers/standalone-runtime.mjs'

// The parent owns cleanup so Windows never unlinks a live native memory map.
if (process.argv[2] !== '--worker') {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-routing-accuracy-'))
  try {
    execFileSync(process.execPath, [import.meta.filename, '--worker', directory], {
      stdio: 'inherit', env: process.env,
    })
    fs.rmSync(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
  } catch (error) {
    console.error(`Accuracy fixtures retained for reproduction: ${directory}`)
    throw error
  }
} else {
  await checkAccuracy(process.argv[3])
}

function randomGenerator(seed) {
  let value = seed >>> 0
  return (limit) => {
    value = (Math.imul(value, 1664525) + 1013904223) >>> 0
    return Math.floor(value / 4294967296 * limit)
  }
}

// Independent all-pairs dynamic programming. It does not call VIGO's graph
// search, contraction code, path unpacker, or query caches.
function floydWarshall(nodeCount, offsets, targets, weights) {
  const distances = Array.from({ length: nodeCount }, (_, from) =>
    Array.from({ length: nodeCount }, (_, to) => from === to ? 0 : Infinity))
  for (let from = 0; from < nodeCount; from += 1) {
    for (let edge = offsets[from]; edge < offsets[from + 1]; edge += 1) {
      distances[from][targets[edge]] = Math.min(distances[from][targets[edge]], weights[edge])
    }
  }
  for (let via = 0; via < nodeCount; via += 1) {
    for (let from = 0; from < nodeCount; from += 1) {
      for (let to = 0; to < nodeCount; to += 1) {
        distances[from][to] = Math.min(distances[from][to], distances[from][via] + distances[via][to])
      }
    }
  }
  return distances
}

// Independent itinerary enumeration: board a raw trip at any legal stop and
// alight at any later legal stop. This enumerates whole rides, rather than
// reproducing the engine's connection scan or compiled transfer graph.
function enumerateArrival(trips, origin, destination, departure, count, minimums) {
  return enumerateArrivals(trips, origin, departure, count, minimums)[destination]
}

function enumerateArrivals(trips, origin, departure, count, minimums) {
  const best = new Array(count).fill(Infinity)
  const queue = [{ stop: origin, time: departure, initial: true }]
  while (queue.length) {
    queue.sort((left, right) => right.time - left.time)
    const current = queue.pop()
    if (!current.initial && current.time !== best[current.stop]) continue
    for (const trip of trips) {
      for (let board = 0; board < trip.length - 1; board += 1) {
        const ready = current.time + (current.initial ? 0 : (minimums[current.stop] ?? 0))
        if (trip[board].stop !== current.stop || !trip[board].pickup || trip[board].departure < ready) continue
        for (let alight = board + 1; alight < trip.length; alight += 1) {
          const stop = trip[alight]
          if (!stop.dropoff || stop.arrival >= best[stop.stop]) continue
          best[stop.stop] = stop.arrival
          queue.push({ stop: stop.stop, time: stop.arrival, initial: false })
        }
      }
    }
  }
  // A transit exact-stop query must contain a ride, including O == D.
  return best
}

function enumerateDeparture(trips, origin, destination, deadline, count, minimums) {
  const candidates = [...new Set(trips.flatMap((trip) => trip.slice(0, -1)
    .filter((stop) => stop.stop === origin && stop.pickup && stop.departure <= deadline)
    .map((stop) => stop.departure)))].sort((a, b) => b - a)
  return candidates.find((departure) => enumerateArrival(trips, origin, destination, departure, count, minimums) <= deadline)
    ?? -Infinity
}

// Query the production engine in one resident stream per fixture. Only a
// valid blocked result represents no itinerary. Compiler and query errors fail.
function queryFixture(zipPath, requests) {
  const city = zipPath + '.city'
  execFileSync(standaloneBinary, ['build', '--gtfs', zipPath, '--osm',
    path.join(import.meta.dirname, 'fixtures/format-0.5.0/fixture.osm.pbf'),
    '--street-modes', 'walk', '--output', city], { stdio: ['ignore', 'ignore', 'pipe'], timeout: 60000 })
  const defaults = { kind: 'route', serviceDate: '2026-07-15', maxWalkKm: 0,
    minimumTransferBufferMinutes: 0, requireTransitRide: true, includeGeometry: false }
  const output = execFileSync(standaloneBinary, ['stream', '--city', city, '--stream-output=detailed'], {
    encoding: 'utf8', timeout: 120000, maxBuffer: 32 * 1024 * 1024,
    input: requests.map(q => JSON.stringify({ ...defaults, ...q })).join('\n') + '\n',
  }).trim().split('\n')
  assert.equal(output.length, requests.length)
  return output.map((line, i) => {
    const item = JSON.parse(line)
    assert.equal(item.sequence, i + 1)
    assert.equal(item.status, 'ok', `${zipPath}: ${line.slice(0, 500)}`)
    return item.trace
  })
}

function verifyJourney(result, expected, reverse, trips, minimums, request, label) {
  assert.equal(result.status, Number.isFinite(expected) ? 'ready' : 'blocked', label)
  if (!Number.isFinite(expected)) return 0
  assert.equal(reverse ? result.departureMinutes : result.arrivalMinutes, expected, label)
  const rides = result.legs.filter(leg => leg.kind === 'ride')
  assert(rides.length > 0, label)
  let stop = request.origin.stopId
  let ready = reverse ? expected : request.timeMinutes
  for (const leg of rides) {
    assert.equal(leg.fromStopId, stop, label)
    const trip = trips[Number(leg.tripId.slice(1))]
    const board = trip.findIndex(call => 'S' + call.stop === stop)
    const exit = trip.findIndex(call => 'S' + call.stop === leg.toStopId)
    assert(board >= 0 && exit > board && trip[board].pickup && trip[exit].dropoff, label)
    assert.equal(leg.departureMinutes, trip[board].departure, label)
    assert.equal(leg.arrivalMinutes, trip[exit].arrival, label)
    assert(leg.departureMinutes >= ready, label)
    ready = leg.arrivalMinutes + (minimums[trip[exit].stop] ?? 0)
    stop = leg.toStopId
  }
  assert.equal(stop, request.destination.stopId, label)
  assert.equal(rides.at(-1).arrivalMinutes, result.arrivalMinutes, label)
  if (reverse) assert(result.arrivalMinutes <= request.timeMinutes, label)
  return rides.length
}

async function checkAccuracy(directory) {
  const seeds = Number(process.env.VIGO_ACCURACY_SEEDS ?? 8)
  assert(Number.isInteger(seeds) && seeds >= 1 && seeds <= 100)
  const binding = createRequire(import.meta.url)('../crates/vigo-runtime/vigo-routing-kernel.node')
  const counts = { streetDistances: 0, driveDurations: 0, unreachableDriveCells: 0, driveWitnesses: 0, blockedDriveQueries: 0, transitDepart: 0, transitArrive: 0, transitWitnesses: 0, departCells: 0, arriveCells: 0, calendarChecks: 0, blockedTransit: 0 }
  for (let iteration = 0; iteration < seeds; iteration += 1) {
    const seed = 20260904 + iteration
    const random = randomGenerator(seed)
    const fixtureDirectory = path.join(directory, String(seed))
    fs.mkdirSync(fixtureDirectory)
    const grid = nativeGridFixture(fixtureDirectory, 8, { forwardOnly: iteration % 2 === 1 })
    const { edgeOffsets, edgeTargets, edgeDistances } = grid.values
    for (let edge = 0; edge < edgeDistances.length; edge += 1) edgeDistances[edge] = 100 + random(900)
    // Update the synthetic input snapshot, before any native kernel opens it.
    const snapshot = fs.readFileSync(grid.snapshotPath)
    const header = JSON.parse(snapshot.subarray(0, 4096).toString().trim())
    Buffer.from(edgeDistances.buffer).copy(snapshot, header.arrays.edgeDistances.offset)
    fs.writeFileSync(grid.snapshotPath, snapshot)
    const street = loadGridStreetIndex(binding, grid, fixtureDirectory)
    const expectedDistances = floydWarshall(grid.nodeCount, edgeOffsets, edgeTargets, edgeDistances)
    const targets = Array.from({ length: grid.nodeCount }, (_, i) => i)
    for (let source = 0; source < grid.nodeCount; source += 1) {
      const actual = street.probeStreetCch({ sourceNodes: [source], sourceDistancesM: [0], targetNodes: targets })
      assert.deepEqual(actual.distancesM, expectedDistances[source].map((distance) => Number.isFinite(distance) ? distance : -1), `Walk oracle seed=${seed} source=${source}`)
      counts.streetDistances += targets.length
    }
    const travelTimes = Float64Array.from(edgeDistances, () => 1 + random(120))
    const drive = new binding.DriveKernel({ ...grid.driveInput, edgeTravelTimes: travelTimes })
    const expectedTimes = floydWarshall(grid.nodeCount, edgeOffsets, edgeTargets, travelTimes)
    const matrix = drive.routeMatrix({
      originOffsets: targets.concat(targets.length), originNodes: targets,
      originSnapMeters: targets.map(() => 0), targetOffsets: targets.concat(targets.length),
      targetNodes: targets, targetSnapMeters: targets.map(() => 0), maximumDistanceMeters: 1_000_000,
    })
    assert.deepEqual(matrix.durationsS, expectedTimes.flat(), `Drive matrix oracle seed=${seed}`)
    counts.driveDurations += targets.length ** 2
    counts.unreachableDriveCells += expectedTimes.flat().filter((time) => !Number.isFinite(time)).length
    for (let sample = 0; sample < 32; sample += 1) {
      const source = random(grid.nodeCount), target = random(grid.nodeCount)
      const routed = drive.routeExact({
        originNodes: [source], originSnapMeters: [0], targetNodes: [target],
        targetSnapMeters: [0], maximumDistanceMeters: 1_000_000,
      })
      if (!Number.isFinite(expectedTimes[source][target])) {
        assert.equal(routed.status, 'blocked', `Drive reachability seed=${seed} ${source}->${target}`)
        counts.blockedDriveQueries += 1
        continue
      }
      assert.equal(routed.status, 'ready')
      assert.equal(routed.durationSeconds, expectedTimes[source][target], `Drive oracle seed=${seed} ${source}->${target}`)
      let seconds = 0, meters = 0
      for (let i = 1; i < routed.nodeIndices.length; i += 1) {
        const from = routed.nodeIndices[i - 1], to = routed.nodeIndices[i]
        let edge = edgeOffsets[from]
        while (edge < edgeOffsets[from + 1] && edgeTargets[edge] !== to) edge += 1
        assert(edge < edgeOffsets[from + 1], 'Materialized path must use a directed input edge')
        seconds += travelTimes[edge]
        meters += edgeDistances[edge]
      }
      assert.equal(seconds, routed.durationSeconds)
      assert.equal(meters, routed.distanceMeters)
      counts.driveWitnesses += 1
    }

    const stopCount = 10
    const baseMinutes = iteration % 2 ? 24 * 60 : 8 * 60
    const trips = Array.from({ length: 28 }, () => {
      let minutes = baseMinutes + random(100)
      const selected = []
      const trip = []
      const length = 2 + random(4)
      for (let index = 0; index < length; index += 1) {
        let stop = random(stopCount)
        while (selected.includes(stop)) stop = random(stopCount)
        selected.push(stop)
        const arrival = minutes
        minutes += random(3)
        trip.push({ stop, arrival, departure: minutes, pickup: random(5) !== 0, dropoff: random(5) !== 0 })
        minutes += 2 + random(12)
      }
      return trip
    })
    // Explicit cases guarantee coverage of staying aboard a stop at which
    // neither boarding nor alighting is permitted, and
    // a vehicle change with exactly zero waiting time.
    trips.push([
      { stop: 0, arrival: baseMinutes, departure: baseMinutes, pickup: true, dropoff: true },
      { stop: 1, arrival: baseMinutes + 1, departure: baseMinutes + 1, pickup: false, dropoff: false },
      { stop: 2, arrival: baseMinutes + 2, departure: baseMinutes + 2, pickup: true, dropoff: true },
    ], [
      { stop: 2, arrival: baseMinutes + 2, departure: baseMinutes + 2, pickup: true, dropoff: true },
      { stop: 3, arrival: baseMinutes + 3, departure: baseMinutes + 3, pickup: true, dropoff: true },
    ], [
      { stop: 4, arrival: baseMinutes + 4, departure: baseMinutes + 4, pickup: true, dropoff: true },
      { stop: 6, arrival: baseMinutes + 4, departure: baseMinutes + 4, pickup: true, dropoff: true },
    ], [
      { stop: 3, arrival: baseMinutes + 4, departure: baseMinutes + 4, pickup: true, dropoff: true },
      { stop: 4, arrival: baseMinutes + 4, departure: baseMinutes + 4, pickup: true, dropoff: true },
    ])
    const sameStopMinimum = []
    if (iteration % 4 !== 0) {
      sameStopMinimum[2] = [0, 0.5, 1.5, Infinity][iteration % 4]
      sameStopMinimum[5] = 4
      sameStopMinimum[7] = Infinity
      // A 30-second rule is exactly boardable; a 90-second rule misses.
      trips[29][0].arrival += 0.5
      trips[29][0].departure += 0.5
    }
    const zip = new JSZip()
    const table = (name, header, rows) => zip.file(name, `${header}\n${rows.join('\n')}\n`, { date: new Date('2026-01-01T00:00:00Z') })
    const clock = (minute) => `${String(Math.floor(minute / 60)).padStart(2, '0')}:${String(Math.floor(minute % 60)).padStart(2, '0')}:${String(Math.round(minute * 60) % 60).padStart(2, '0')}`
    table('agency.txt', 'agency_name,agency_url,agency_timezone', ['Oracle Fixture,https://example.test,America/New_York'])
    // Stops are far apart so the compiler cannot add implicit nearby transfers.
    table('stops.txt', 'stop_id,stop_name,stop_lat,stop_lon', Array.from({ length: stopCount }, (_, i) => `S${i},Stop ${i},38,${-77 + i * 0.05}`))
    table('routes.txt', 'route_id,route_short_name,route_type', trips.map((_, i) => `R${i},R${i},3`))
    table('trips.txt', 'route_id,service_id,trip_id', trips.map((_, i) => `R${i},ACTIVE,T${i}`))
    if (sameStopMinimum.length) table('transfers.txt', 'from_stop_id,to_stop_id,transfer_type,min_transfer_time',
      Object.entries(sameStopMinimum).map(([stop, minimum]) => `S${stop},S${stop},${Number.isFinite(minimum) ? 2 : 3},${Number.isFinite(minimum) ? minimum * 60 : 0}`))
    table('calendar_dates.txt', 'service_id,date,exception_type', ['ACTIVE,20260715,1'])
    // Mix regular and driver-coordinated flag stops, and prohibited/phone-booking
    // events. The independent oracle keeps its raw booleans: compiling enum 3 as
    // unavailable must change results and fail this check, including reverse Matrix.
    const permission = (allowed, index) => allowed ? (index % 2 ? 3 : 0) : (index % 2 ? 2 : 1)
    table('stop_times.txt', 'trip_id,stop_id,stop_sequence,arrival_time,departure_time,pickup_type,drop_off_type',
      trips.flatMap((trip, i) => trip.map((stop, j) => `T${i},S${stop.stop},${j + 1},${clock(stop.arrival)},${clock(stop.departure)},${permission(stop.pickup, i + j)},${permission(stop.dropoff, i + j + 1)}`)))
    const gtfsPath = path.join(fixtureDirectory, 'oracle.zip')
    fs.writeFileSync(gtfsPath, await zip.generateAsync({ type: 'nodebuffer' }))
    fs.writeFileSync(path.join(fixtureDirectory, 'oracle-trips.json'), JSON.stringify(trips))
    const requests = [], checks = []
    const point = n => ({ stopId: 'S' + n })
    const add = (query, verify) => { requests.push(query); checks.push(verify) }
    for (let sample = 0; sample < 24; sample += 1) {
      const from = sample < 2 ? 0 : random(stopCount), to = sample === 0 ? 3 : sample === 1 ? 6 : random(stopCount)
      if (from === to) continue
      for (const reverse of [false, true]) {
        const timeMinutes = baseMinutes + (reverse ? (sample === 1 ? 4 : random(165)) : (sample < 2 ? 0 : random(160)))
        const expected = (reverse ? enumerateDeparture : enumerateArrival)(trips, from, to, timeMinutes, stopCount, sameStopMinimum)
        const request = { origin: point(from), destination: point(to), timeMinutes, timePreference: reverse ? 'arrive_by' : 'depart_at' }
        add(request, result => {
          counts.transitWitnesses += verifyJourney(result, expected, reverse, trips, sameStopMinimum, request, `seed=${seed} ${JSON.stringify(request)}`)
          if (!Number.isFinite(expected)) counts.blockedTransit += 1
          if (reverse) counts.transitArrive += 1
          else counts.transitDepart += 1
        })
      }
    }
    const stops = Array.from({ length: stopCount }, (_, i) => i)
    const destinations = [...stops.toReversed(), 3]
    const origins = [...stops, 2]
    // Reversing complete trips and negating clocks turns each alighting
    // deadline into a boarding boundary for the same independent enumerator.
    const backward = trips.map(trip => trip.toReversed().map(call => ({
      stop: call.stop, departure: -call.arrival, arrival: -call.departure,
      pickup: call.dropoff, dropoff: call.pickup,
    })))
    for (const reverse of [false, true]) {
      const timetable = reverse ? backward : trips
      const boundaries = new Set(timetable.flatMap(trip => trip.slice(0, -1).filter(call => call.pickup).map(call => call.departure)))
      for (const start of boundaries) {
        const query = { kind: 'matrix', timeMinutes: reverse ? -start : start, timePreference: reverse ? 'arrive_by' : 'depart_at',
          origins: origins.map(point), destinations: destinations.map(point) }
        add(query, result => {
          const times = stops.map(from => enumerateArrivals(timetable, from, start, stopCount, sameStopMinimum))
          const expected = origins.map(from => destinations.map(to => {
            const end = reverse ? times[to][from] : times[from][to]
            return Number.isFinite(end) ? end - start : null
          }))
          assert.deepEqual(result.durationsMinutes, expected, `Matrix seed=${seed} ${query.timePreference}=${query.timeMinutes}`)
          counts[reverse ? 'arriveCells' : 'departCells'] += origins.length * destinations.length
        })
      }
    }
    for (const serviceDate of ['2026-07-16', '2026-07-15', '2026-07-16']) {
      add({ serviceDate, timeMinutes: baseMinutes, origin: point(0), destination: point(2) }, result => {
        assert.equal(result.status, serviceDate === '2026-07-15' ? 'ready' : 'blocked', `Calendar seed=${seed} date=${serviceDate}`)
        counts.calendarChecks += 1
      })
    }
    queryFixture(gtfsPath, requests).forEach((result, i) => checks[i](result))
  }
  counts.publishedPlatformRules = await checkPublishedPlatformTransfers(directory)
  const report = { status: 'passed', seedStart: 20260904, seeds, counts,
    oracles: ['independent Floyd-Warshall on directed distances and travel times', 'whole-trip boarding/alighting enumeration from generated raw GTFS with published same-stop transfer rules'],
    transitPolicy: { transferBoardSlackSeconds: 0, explicitStopEndpoints: true, requiresTransitRide: true },
    limitations: ['synthetic networks', 'no coordinate snapping oracle', 'no route/trip-specific transfer-rule oracle', 'no live provider or delivered-service validation'] }
  if (process.env.VIGO_ACCURACY_REPORT) fs.writeFileSync(process.env.VIGO_ACCURACY_REPORT, JSON.stringify(report, null, 2) + '\n', { flag: 'wx' })
  console.log(JSON.stringify(report, null, 2))
}

async function checkPublishedPlatformTransfers(directory) {
  let checks = 0
  for (const [index, minimum] of [0, 30, 90, 300, Infinity].entries()) {
    const zip = new JSZip()
    zip.file('stops.txt', [
      'stop_id,stop_name,stop_lat,stop_lon,location_type,parent_station',
      'O,Origin,38,-77,0,', 'P,Station,38,-76.9,1,',
      'A,Arriving platform,38,-76.9,0,P', 'B,Departing platform,38,-76.9,0,P',
      'D,Destination,38,-76.8,0,',
    ].join('\n'))
    zip.file('routes.txt', 'route_id,route_short_name,route_type\nR,R,3')
    zip.file('trips.txt', 'route_id,service_id,trip_id\nR,S,F\nR,S,E\nR,S,M\nR,S,L')
    zip.file('stop_times.txt', [
      'trip_id,stop_id,stop_sequence,arrival_time,departure_time',
      'F,O,1,08:00:00,08:00:00', 'F,A,2,08:10:00,08:10:00',
      'E,B,1,08:10:30,08:10:30', 'E,D,2,08:20:00,08:20:00',
      'M,B,1,08:12:00,08:12:00', 'M,D,2,08:22:00,08:22:00',
      'L,B,1,08:16:00,08:16:00', 'L,D,2,08:26:00,08:26:00',
    ].join('\n'))
    // Exercise direct platform rules and parent-station expansion.
    const from = index === 3 ? 'P' : 'A', to = index === 3 ? 'P' : 'B'
    zip.file('transfers.txt', `from_stop_id,to_stop_id,transfer_type,min_transfer_time\n${from},${to},${Number.isFinite(minimum) ? 2 : 3},${Number.isFinite(minimum) ? minimum : 0}`)
    zip.file('calendar_dates.txt', 'service_id,date,exception_type\nS,20260715,1')
    const zipPath = path.join(directory, `platform-${index}.zip`)
    fs.writeFileSync(zipPath, await zip.generateAsync({ type: 'nodebuffer' }))
    const origin = { stopId: 'O' }, destination = { stopId: 'D' }
    const expected = [[30, 500], [120, 502], [360, 506]].find(([gap]) => gap >= minimum)?.[1] ?? null
    const [forward, reverse, matrix] = queryFixture(zipPath, [
      { origin, destination, timeMinutes: 480 },
      { origin, destination, timeMinutes: 506, timePreference: 'arrive_by' },
      { kind: 'matrix', origins: [origin], destinations: [destination], timeMinutes: 480 },
    ])
    for (const result of [forward, reverse]) {
      assert.equal(result.status, expected === null ? 'blocked' : 'ready', `Platform rule ${minimum}`)
      if (expected !== null) assert.equal(result.arrivalMinutes, expected)
    }
    assert.deepEqual(matrix.durationsMinutes, [[expected === null ? null : expected - 480]])
    checks += 3
  }
  return checks
}
