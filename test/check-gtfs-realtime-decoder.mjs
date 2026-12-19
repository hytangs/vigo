import assert from 'node:assert/strict'
import { PbfWriter } from 'pbf'
import { realtimeSnapshotFromFeed, realtimeSnapshotFromFeeds } from '../src/server/realtime-snapshot.mjs'
import { decodeGtfsRealtimeFeed, gtfsRealtimeEnums } from '../src/server/gtfs-realtime-decoder.mjs'

function writeHeader(value, pbf) {
  pbf.writeStringField(1, value.version)
  pbf.writeVarintField(2, value.incrementality)
  pbf.writeVarintField(3, value.timestamp)
  pbf.writeStringField(4, value.feedVersion)
}

function writeTrip(value, pbf) {
  pbf.writeStringField(1, value.tripId)
  pbf.writeStringField(5, value.routeId)
  pbf.writeVarintField(4, value.scheduleRelationship)
}

function writeVehicleDescriptor(value, pbf) {
  pbf.writeStringField(1, value.id)
  pbf.writeStringField(2, value.label)
}

function writePosition(value, pbf) {
  pbf.writeFloatField(1, value.latitude)
  pbf.writeFloatField(2, value.longitude)
  pbf.writeFloatField(3, value.bearing)
  pbf.writeFloatField(5, value.speed)
}

function writeVehicle(value, pbf) {
  pbf.writeMessage(1, writeTrip, value.trip)
  pbf.writeMessage(2, writePosition, value.position)
  pbf.writeVarintField(4, value.currentStatus)
  pbf.writeVarintField(5, value.timestamp)
  pbf.writeStringField(7, value.stopId)
  pbf.writeMessage(8, writeVehicleDescriptor, value.vehicle)
  pbf.writeVarintField(9, value.occupancyStatus)
  pbf.writeVarintField(10, value.occupancyPercentage)
  pbf.writeMessage(11, (_, car) => {
    car.writeStringField(2, '1462')
    car.writeVarintField(3, 2)
    car.writeVarintField(4, -1)
    car.writeVarintField(5, 1)
  }, {})
}

function writeStopTimeEvent(value, pbf) {
  pbf.writeVarintField(1, value.delay)
  pbf.writeVarintField(2, value.time)
}

function writeStopTimeUpdate(value, pbf) {
  pbf.writeVarintField(1, value.stopSequence)
  pbf.writeMessage(2, writeStopTimeEvent, value.arrival)
  pbf.writeMessage(3, writeStopTimeEvent, value.departure)
  pbf.writeStringField(4, value.stopId)
  pbf.writeVarintField(5, value.scheduleRelationship)
  pbf.writeMessage(6, (_, properties) => { properties.writeVarintField(3, 1); properties.writeVarintField(4, 2) }, {})
}

function writeTripUpdate(value, pbf) {
  pbf.writeMessage(1, writeTrip, value.trip)
  pbf.writeMessage(2, writeStopTimeUpdate, value.stopTimeUpdate)
  pbf.writeVarintField(4, value.timestamp)
  pbf.writeVarintField(5, value.delay)
}

function writeTranslation(value, pbf) {
  pbf.writeStringField(1, value.text)
  pbf.writeStringField(2, value.language)
}

function writeTranslatedString(value, pbf) {
  pbf.writeMessage(1, writeTranslation, value)
}

function writeTimeRange(value, pbf) {
  pbf.writeVarintField(1, value.start)
  pbf.writeVarintField(2, value.end)
}

function writeSelector(value, pbf) {
  pbf.writeStringField(2, value.routeId)
  pbf.writeStringField(5, value.stopId)
}

function writeAlert(value, pbf) {
  pbf.writeMessage(1, writeTimeRange, value.activePeriod)
  pbf.writeMessage(5, writeSelector, value.selector)
  pbf.writeVarintField(6, value.cause)
  pbf.writeVarintField(7, value.effect)
  pbf.writeMessage(10, writeTranslatedString, value.header)
  pbf.writeMessage(11, writeTranslatedString, value.description)
  pbf.writeVarintField(14, value.severity)
}

function writeEntity(value, pbf) {
  pbf.writeStringField(1, value.id)
  if (value.tripUpdate) pbf.writeMessage(3, writeTripUpdate, value.tripUpdate)
  if (value.vehicle) pbf.writeMessage(4, writeVehicle, value.vehicle)
  if (value.alert) pbf.writeMessage(5, writeAlert, value.alert)
}

const trip = {
  tripId: 'trip-7',
  routeId: 'route-A',
  scheduleRelationship: gtfsRealtimeEnums.TripDescriptor.ScheduleRelationship.SCHEDULED,
}
const writer = new PbfWriter()
writer.writeMessage(1, writeHeader, {
  version: '2.0',
  incrementality: gtfsRealtimeEnums.FeedHeader.Incrementality.FULL_DATASET,
  timestamp: 1_700_000_000,
  feedVersion: 'fixture-1',
})
writer.writeMessage(2, writeEntity, {
  id: 'vehicle-entity',
  vehicle: {
    trip,
    position: { latitude: 42.355, longitude: -71.06, bearing: 90, speed: 8.5 },
    currentStatus: gtfsRealtimeEnums.VehiclePosition.VehicleStopStatus.IN_TRANSIT_TO,
    timestamp: 1_700_000_010,
    stopId: 'place-dwnxg',
    vehicle: { id: 'vehicle-7', label: '1707' },
    occupancyStatus: gtfsRealtimeEnums.VehiclePosition.OccupancyStatus.MANY_SEATS_AVAILABLE,
    occupancyPercentage: 24,
  },
})
writer.writeMessage(2, writeEntity, {
  id: 'trip-update-entity',
  tripUpdate: {
    trip,
    timestamp: 1_700_000_011,
    delay: -45,
    stopTimeUpdate: {
      stopSequence: 8,
      stopId: 'place-pktrm',
      arrival: { delay: 75 },
      departure: { time: 1_700_001_311 },
      scheduleRelationship: gtfsRealtimeEnums.StopTimeUpdate.ScheduleRelationship.SCHEDULED,
    },
  },
})
writer.writeMessage(2, writeEntity, {
  id: 'alert-entity',
  alert: {
    activePeriod: { start: 1_700_000_000, end: 1_700_003_600 },
    selector: { routeId: 'route-A', stopId: 'place-dwnxg' },
    cause: gtfsRealtimeEnums.Alert.Cause.MAINTENANCE,
    effect: gtfsRealtimeEnums.Alert.Effect.REDUCED_SERVICE,
    severity: gtfsRealtimeEnums.Alert.SeverityLevel.WARNING,
    header: { text: 'Service change', language: 'en' },
    description: { text: 'Use the adjacent platform.', language: 'en' },
  },
})

const feed = decodeGtfsRealtimeFeed(writer.finish())
assert.equal(feed.header.gtfsRealtimeVersion, '2.0')
assert.equal(feed.header.feedVersion, 'fixture-1')
assert.equal(feed.entity.length, 3)
assert.equal(feed.entity[0].vehicle.vehicle.id, 'vehicle-7')
assert.equal(feed.entity[0].vehicle.position.latitude.toFixed(3), '42.355')
assert.equal(feed.entity[1].tripUpdate.delay, -45)
assert.equal(feed.entity[1].tripUpdate.stopTimeUpdate[0].arrival.delay, 75)
assert.equal(feed.entity[1].tripUpdate.stopTimeUpdate[0].departure.time, 1_700_001_311)
assert.equal(
  feed.entity[1].tripUpdate.stopTimeUpdate[0].scheduleRelationship,
  gtfsRealtimeEnums.StopTimeUpdate.ScheduleRelationship.SCHEDULED,
)
assert.equal(feed.entity[2].alert.headerText.translation[0].text, 'Service change')
assert.deepEqual(feed.entity[2].alert.informedEntity[0], {
  routeId: 'route-A',
  stopId: 'place-dwnxg',
})
assert.throws(
  () => decodeGtfsRealtimeFeed(new Uint8Array()),
  /missing required FeedHeader/,
)

const differentialWriter = new PbfWriter()
differentialWriter.writeMessage(1, writeHeader, {
  version: '2.0',
  incrementality: gtfsRealtimeEnums.FeedHeader.Incrementality.DIFFERENTIAL,
  timestamp: 1_700_000_000,
  feedVersion: 'fixture-differential',
})
assert.throws(
  () => decodeGtfsRealtimeFeed(differentialWriter.finish()),
  /unsupported GTFS-Realtime DIFFERENTIAL/,
)

console.log('GTFS-Realtime decoder check passed (full-dataset vehicle, trip update, alert, signed delay, required header, and differential rejection).')

assert.deepEqual(feed.entity.find(entity => entity.vehicle).vehicle.multiCarriageDetails, [{ label: '1462', occupancyStatus: 2, occupancyPercentage: -1, carriageSequence: 1 }])

const deletedWriter = new PbfWriter()
deletedWriter.writeMessage(1, writeHeader, { version: '2.0', incrementality: 0, timestamp: 1_700_000_000 })
deletedWriter.writeMessage(2, (_, out) => { out.writeStringField(1, 'deleted'); out.writeBooleanField(2, true) })
assert.throws(() => decodeGtfsRealtimeFeed(deletedWriter.finish()), /is_deleted requires unsupported DIFFERENTIAL/)

{
  const records = realtimeSnapshotFromFeed(feed, 'fixture', Date.now(), 'application/x-protobuf').tripUpdates[0].stopTimeUpdates
  const [stop] = records
  assert.deepEqual(stop.stopTimeProperties, { pickupType: 1, dropOffType: 2 })
  for (const value of [records, stop, stop.stopTimeProperties, stop.arrival, stop.departure]) assert(Object.isFrozen(value))
  const calls = [{ stopSequence: 0, stopId: '', scheduleRelationship: 0,
    arrival: { delay: -1, time: 0, uncertainty: 0, scheduledTime: 17 }, departure: { delay: NaN, time: Infinity } }]
  const raw = { entity: [{ tripUpdate: { stopTimeUpdate: calls } }] }
  const [row] = realtimeSnapshotFromFeed(raw, 'fixture', Date.now(), 'application/x-protobuf').tripUpdates
  calls[0].arrival.delay = 42
  assert.deepEqual(row.stopTimeUpdates, [{ stopSequence: 0, scheduleRelationship: 'SCHEDULED',
    arrival: { delay: -1, time: 0, uncertainty: 0, scheduledTime: 17 }, departure: {} }])
}

// Only unchanged, byte-identical trip entities can share validated data.
{
  const cache = {}
  const encode = (time, delay, swapped = false) => {
    const p = new PbfWriter()
    p.writeMessage(1, writeHeader, { version: '2.0', incrementality: 0, timestamp: time, feedVersion: 'v' })
    for (const id of swapped ? ['b', 'a'] : ['a', 'b']) {
      p.writeMessage(2, (_, entity) => {
        entity.writeStringField(1, id)
        entity.writeMessage(3, (_, update) => {
          update.writeMessage(1, (_, trip) => trip.writeStringField(1, id), {})
          update.writeVarintField(5, id === 'a' ? delay : 30)
        }, {})
      }, {})
    }
    return p.finish()
  }
  const initial = decodeGtfsRealtimeFeed(encode(100, 10), cache)
  // A caller must not be able to poison a later poll through a shared
  // validated record. Decoding without a cache keeps the normal editable API.
  assert.throws(() => { initial.entity[1].tripUpdate.delay = 99 }, TypeError)
  const editable = decodeGtfsRealtimeFeed(encode(100, 10))
  const recorded = () => realtimeSnapshotFromFeed(editable, 'fixture', 100000).tripUpdates[1].delaySeconds
  assert.equal(recorded(), 30)
  editable.entity[1].tripUpdate.delay = 99
  assert.equal(recorded(), 99)
  const changed = decodeGtfsRealtimeFeed(encode(101, 11), cache)
  assert.notEqual(changed.entity[0], initial.entity[0])
  assert.equal(changed.entity[1], initial.entity[1])
  assert.deepEqual(changed, decodeGtfsRealtimeFeed(encode(101, 11)))
  assert.throws(() => decodeGtfsRealtimeFeed(encode(101, 11).slice(0, -1), cache))
  assert.equal(decodeGtfsRealtimeFeed(encode(101, 11), cache).entity[1], changed.entity[1])
  assert.deepEqual(decodeGtfsRealtimeFeed(encode(102, 11, true), cache), decodeGtfsRealtimeFeed(encode(102, 11, true)))
  const { routingPublication } = await import('../src/server/runtime/live-publication.mjs')
  const publish = (feed, previous) => routingPublication(realtimeSnapshotFromFeed(feed, 'fixture', Date.now(), 'application/x-protobuf'), previous)
  const first = publish(initial)
  const next = publish(changed, first)
  const { delta } = JSON.parse(next.delta.line(1))
  assert.equal(delta.feedTimestamp, 101)
  assert.deepEqual(delta.rows.map(([i]) => i), [0])
  assert.equal(delta.rows[0][1].delaySeconds, 11)
  assert.deepEqual(JSON.parse(next.line).snapshot, JSON.parse(publish(changed).line).snapshot)
  // Later polls cannot change an older observation. Caller edits or a new
  // order must bypass the previous position's cached wire row.
  const snapshot = () => realtimeSnapshotFromFeed(changed, 'fixture', new Date().toISOString(), 'application/x-protobuf')
  const delayed = Object.freeze(snapshot())
  const single = realtimeSnapshotFromFeeds([{ snapshot: delayed }])
  assert.deepEqual(JSON.parse(routingPublication(single).line).snapshot.tripUpdates, JSON.parse(next.line).snapshot.tripUpdates)
  const override = snapshot()
  override.tripUpdates = [{ tripId: 'override' }]
  assert.deepEqual(JSON.parse(routingPublication(override).line).snapshot.tripUpdates, override.tripUpdates)
  const redefined = snapshot()
  Object.defineProperty(redefined, 'tripUpdates', { value: [] })
  assert.deepEqual(JSON.parse(routingPublication(redefined).line).snapshot.tripUpdates, [])
  const newHeader = snapshot()
  newHeader.feedTimestamp = 999
  assert.equal(JSON.parse(routingPublication(newHeader).line).snapshot.tripUpdates[0].sourceFeedTimestamp, 101)
  assert.equal(delayed.tripUpdates[0].sourceFeedTimestamp, 101)
  assert.notEqual(delayed.tripUpdates, single.tripUpdates)
  assert.deepEqual(delayed.tripUpdates, single.tripUpdates)
  const prior = realtimeSnapshotFromFeed(changed, 'fixture', Date.now(), 'application/x-protobuf')
  const later = realtimeSnapshotFromFeed({ ...changed, header: { ...changed.header, timestamp: 103 } }, 'fixture', Date.now(), 'application/x-protobuf')
  assert.equal(prior.tripUpdates[1].sourceFeedTimestamp, 101)
  assert.equal(later.tripUpdates[1].sourceFeedTimestamp, 103)
  assert.deepEqual(JSON.parse(routingPublication(prior).line).snapshot, JSON.parse(next.line).snapshot)
  const merged = realtimeSnapshotFromFeeds([{ snapshot: later }])
  merged.tripUpdates.reverse()
  merged.tripUpdates[1] = { ...merged.tripUpdates[1], delaySeconds: 45 }
  const serialized = JSON.parse(routingPublication(merged).line).snapshot
  assert.equal(serialized.tripUpdates[0].tripId, 'b')
  assert.equal(serialized.tripUpdates[1].delaySeconds, 45)
}

// Runs may span neither a new header nor a changed length-delimited entity.
{
  const cache = {}
  const order = Array.from({ length: 96 }, (_, i) => i)
  const encode = (change, delay, header, ids = order) => {
    const p = new PbfWriter()
    const write = incrementality => p.writeMessage(1, writeHeader, { version: '2.0', incrementality, timestamp: 100, feedVersion: 'v' })
    write(0)
    for (const i of ids) {
      if (i === 12 && header != null) write(header)
      p.writeMessage(2, (_, entity) => {
        entity.writeStringField(1, String(i))
        entity.writeMessage(3, (_, update) => {
          update.writeMessage(1, (_, trip) => trip.writeStringField(1, String(i)), {})
          const changed = Array.isArray(change) ? change.includes(i) : i === change
          update.writeVarintField(5, changed ? delay : 1)
        }, {})
      }, {})
    }
    return p.finish()
  }
  const { routingPublication } = await import('../src/server/runtime/live-publication.mjs')
  const project = (value, scope, prefixes) => realtimeSnapshotFromFeed(value, 'fixture', 100000, 'application/x-protobuf', scope, prefixes)
  // Check every partial publication against a fresh decode, including a
  // skipped poll, an unrelated base, source changes and a moved suffix.
  const stream = {}
  const next = (bytes, base, scope, prefixes) => {
    const input = project(decodeGtfsRealtimeFeed(bytes, stream), scope, prefixes)
    const publication = routingPublication(input, base)
    const fresh = routingPublication(project(decodeGtfsRealtimeFeed(bytes), scope, prefixes))
    const expected = JSON.parse(fresh.line).snapshot
    assert.deepEqual(JSON.parse(publication.line).snapshot, expected)
    assert.equal(publication.bytes, Buffer.byteLength(publication.line))
    if (publication.delta) {
      const patch = JSON.parse(publication.delta.line(5)).delta
      assert.equal(patch.baseId, base.id)
      const applied = JSON.parse(base.line).snapshot
      for (const [index, row] of patch.rows) applied.tripUpdates[index] = row
      assert.deepEqual(applied, expected)
    }
    return publication
  }
  const a = next(encode())
  const b = next(encode(32, 150), a)
  assert.deepEqual(JSON.parse(b.delta.line(3)).delta.rows.map(([i]) => i), [32])
  const c = next(encode(32, 150), a)
  assert.deepEqual(JSON.parse(c.delta.line(3)).delta.rows.map(([i]) => i), [32])
  const prefixes = ['32']
  const d = next(encode(32, 150), c, 'one', prefixes)
  assert.equal(d.delta, undefined)
  prefixes[0] = '31'
  const e = next(encode(32, 150), d, 'one', prefixes)
  assert.deepEqual(JSON.parse(e.delta.line(3)).delta.rows.map(([i]) => i), [31, 32])
  const f = next(encode(32, 150, undefined, order.toReversed()), e, 'one', prefixes)
  assert.equal(f.delta, undefined)
  next(encode(32, 160), routingPublication(project(decodeGtfsRealtimeFeed(encode(23, 100), {}))))
  for (const count of [63, 64, 65, 96]) {
    const original = next(encode())
    const revised = next(encode(order.slice(0, count), 234), original)
    if (count > 64) assert.equal(revised.delta, undefined)
    else assert.equal(JSON.parse(revised.delta.line(3)).delta.rows.length, count)
  }
  let previous = decodeGtfsRealtimeFeed(encode(), cache)
  const initial = project(previous)
  const published = routingPublication(initial)
  const same = project(decodeGtfsRealtimeFeed(encode(), cache))
  assert.equal(initial.tripUpdates[32], same.tripUpdates[32])
  assert.deepEqual(JSON.parse(routingPublication(same, published).delta.line(1)).delta.rows, [])
  const scoped = project(previous, 'agency', ['32'])
  const changed = JSON.parse(routingPublication(scoped, published).line).snapshot.tripUpdates[32]
  assert.equal(changed.sourceScope, 'agency')
  assert.equal(changed.nonRevenue, true)
  assert.equal(initial.tripUpdates[32].nonRevenue, undefined)
  assert.deepEqual(JSON.parse(routingPublication(project(previous)).line).snapshot, JSON.parse(published.line).snapshot)
  // A growing or shrinking varint changes all later byte offsets. Both
  // individual and batched matches retain their normalized observations.
  const stable = project(previous).tripUpdates
  for (const delay of [200, 1]) {
    const bytes = encode(0, delay)
    const shifted = decodeGtfsRealtimeFeed(bytes, cache)
    assert.deepEqual(shifted, decodeGtfsRealtimeFeed(bytes))
    const now = project(shifted)
    for (const i of [1, 31, 32, 95]) assert.equal(now.tripUpdates[i], stable[i])
    assert.throws(() => decodeGtfsRealtimeFeed(bytes.slice(0, -1), cache))
    assert.deepEqual(decodeGtfsRealtimeFeed(bytes, cache), shifted)
  }
  for (const [index, delay] of [[51, 2], [51, 200], [95, 3], [0, 5]]) {
    const bytes = encode(index, delay)
    const current = decodeGtfsRealtimeFeed(bytes, cache)
    assert.deepEqual(current, decodeGtfsRealtimeFeed(bytes))
    assert.equal(current.entity[32], previous.entity[32])
    assert.notEqual(current.entity[index], previous.entity[index])
    assert.throws(() => decodeGtfsRealtimeFeed(bytes.slice(0, -1), cache))
    previous = current
  }
  decodeGtfsRealtimeFeed(encode(0, 5, 0), cache)
  assert.throws(() => decodeGtfsRealtimeFeed(encode(0, 5, 1), cache), /DIFFERENTIAL/)
  // Insertions, removals and duplicates can move a whole run without
  // changing the predictions. Compare the entire wire output with a fresh read.
  const base = decodeGtfsRealtimeFeed(encode(), cache)
  const stableRows = project(base).tripUpdates
  for (const ids of [[100, ...order], order, order.slice(2), order, [0, ...order]]) {
    const bytes = encode(47, 3, undefined, ids)
    const current = decodeGtfsRealtimeFeed(bytes, cache)
    const fresh = decodeGtfsRealtimeFeed(bytes)
    assert.deepEqual(current, fresh)
    assert.equal(new Set(current.entity).size, ids.length)
    const snapshot = project(current)
    assert.deepEqual(JSON.parse(routingPublication(snapshot).line).snapshot, JSON.parse(routingPublication(project(fresh)).line).snapshot)
    for (const id of [3, 32, 48, 65, 95]) assert.equal(snapshot.tripUpdates[ids.indexOf(id)], stableRows[id])
    assert.throws(() => decodeGtfsRealtimeFeed(bytes.slice(0, -1), cache))
  }
}
