import { PbfReader } from 'pbf'

// VIGO only inspects the standardized GTFS-Realtime fields below. Using the
// existing PBF runtime directly avoids shipping protobufjs-cli and its build
// toolchain in the production desktop application.
export const gtfsRealtimeEnums = Object.freeze({
  FeedHeader: Object.freeze({
    Incrementality: Object.freeze({ FULL_DATASET: 0, DIFFERENTIAL: 1 }),
  }),
  TripDescriptor: Object.freeze({
    ScheduleRelationship: Object.freeze({
      SCHEDULED: 0,
      ADDED: 1,
      UNSCHEDULED: 2,
      CANCELED: 3,
      REPLACEMENT: 5,
      DUPLICATED: 6,
      DELETED: 7,
      NEW: 8,
    }),
  }),
  StopTimeUpdate: Object.freeze({
    ScheduleRelationship: Object.freeze({
      SCHEDULED: 0,
      SKIPPED: 1,
      NO_DATA: 2,
      UNSCHEDULED: 3,
    }),
  }),
  VehiclePosition: Object.freeze({
    VehicleStopStatus: Object.freeze({
      INCOMING_AT: 0,
      STOPPED_AT: 1,
      IN_TRANSIT_TO: 2,
    }),
    CongestionLevel: Object.freeze({
      UNKNOWN_CONGESTION_LEVEL: 0,
      RUNNING_SMOOTHLY: 1,
      STOP_AND_GO: 2,
      CONGESTION: 3,
      SEVERE_CONGESTION: 4,
    }),
    OccupancyStatus: Object.freeze({
      EMPTY: 0,
      MANY_SEATS_AVAILABLE: 1,
      FEW_SEATS_AVAILABLE: 2,
      STANDING_ROOM_ONLY: 3,
      CRUSHED_STANDING_ROOM_ONLY: 4,
      FULL: 5,
      NOT_ACCEPTING_PASSENGERS: 6,
      NO_DATA_AVAILABLE: 7,
      NOT_BOARDABLE: 8,
    }),
  }),
  Alert: Object.freeze({
    Cause: Object.freeze({
      UNKNOWN_CAUSE: 1,
      OTHER_CAUSE: 2,
      TECHNICAL_PROBLEM: 3,
      STRIKE: 4,
      DEMONSTRATION: 5,
      ACCIDENT: 6,
      HOLIDAY: 7,
      WEATHER: 8,
      MAINTENANCE: 9,
      CONSTRUCTION: 10,
      POLICE_ACTIVITY: 11,
      MEDICAL_EMERGENCY: 12,
    }),
    Effect: Object.freeze({
      NO_SERVICE: 1,
      REDUCED_SERVICE: 2,
      SIGNIFICANT_DELAYS: 3,
      DETOUR: 4,
      ADDITIONAL_SERVICE: 5,
      MODIFIED_SERVICE: 6,
      OTHER_EFFECT: 7,
      UNKNOWN_EFFECT: 8,
      STOP_MOVED: 9,
      NO_EFFECT: 10,
      ACCESSIBILITY_ISSUE: 11,
    }),
    SeverityLevel: Object.freeze({
      UNKNOWN_SEVERITY: 1,
      INFO: 2,
      WARNING: 3,
      SEVERE: 4,
    }),
  }),
})

function message(pbf, reader, initial) {
  const value = pbf.readMessage(reader, initial)
  // Finish cached stop predictions from the leaves up. A trip can contain
  // thousands of calls, so avoid another walk over the completed list.
  if (pbf.ranges) {
    if (reader === readStopTimeEvent || reader === readStopTimeProperties || reader === readStopTimeUpdate) {
      Object.freeze(value)
    } else if (reader === readTripUpdate) Object.freeze(value.stopTimeUpdate)
  }
  return value
}

function readTranslation(tag, result, pbf) {
  if (tag === 1) result.text = pbf.readString()
  else if (tag === 2) result.language = pbf.readString()
}

function readTranslatedString(tag, result, pbf) {
  if (tag === 1) result.translation.push(message(pbf, readTranslation, {}))
}

function translatedString(pbf) {
  return message(pbf, readTranslatedString, { translation: [] })
}

function readTimeRange(tag, result, pbf) {
  if (tag === 1) result.start = pbf.readVarint()
  else if (tag === 2) result.end = pbf.readVarint()
}

function readTripDescriptor(tag, result, pbf) {
  if (tag === 1) result.tripId = pbf.readString()
  else if (tag === 5) result.routeId = pbf.readString()
  else if (tag === 6) result.directionId = pbf.readVarint()
  else if (tag === 2) result.startTime = pbf.readString()
  else if (tag === 3) result.startDate = pbf.readString()
  else if (tag === 4) result.scheduleRelationship = pbf.readVarint()
}

function tripDescriptor(pbf) {
  return message(pbf, readTripDescriptor, {})
}

function readVehicleDescriptor(tag, result, pbf) {
  if (tag === 1) result.id = pbf.readString()
  else if (tag === 2) result.label = pbf.readString()
  else if (tag === 3) result.licensePlate = pbf.readString()
  else if (tag === 4) result.wheelchairAccessible = pbf.readVarint()
}

function vehicleDescriptor(pbf) {
  return message(pbf, readVehicleDescriptor, {})
}

function readPosition(tag, result, pbf) {
  if (tag === 1) result.latitude = pbf.readFloat()
  else if (tag === 2) result.longitude = pbf.readFloat()
  else if (tag === 3) result.bearing = pbf.readFloat()
  else if (tag === 4) result.odometer = pbf.readDouble()
  else if (tag === 5) result.speed = pbf.readFloat()
}

function readCarriage(tag, result, pbf) {
  if (tag === 1) result.id = pbf.readString()
  else if (tag === 2) result.label = pbf.readString()
  else if (tag === 3) result.occupancyStatus = pbf.readVarint()
  else if (tag === 4) result.occupancyPercentage = pbf.readVarint(true)
  else if (tag === 5) result.carriageSequence = pbf.readVarint()
}

function readVehiclePosition(tag, result, pbf) {
  if (tag === 1) result.trip = tripDescriptor(pbf)
  else if (tag === 8) result.vehicle = vehicleDescriptor(pbf)
  else if (tag === 2) result.position = message(pbf, readPosition, {})
  else if (tag === 3) result.currentStopSequence = pbf.readVarint()
  else if (tag === 7) result.stopId = pbf.readString()
  else if (tag === 4) result.currentStatus = pbf.readVarint()
  else if (tag === 5) result.timestamp = pbf.readVarint()
  else if (tag === 6) result.congestionLevel = pbf.readVarint()
  else if (tag === 9) result.occupancyStatus = pbf.readVarint()
  else if (tag === 10) result.occupancyPercentage = pbf.readVarint()
  else if (tag === 11) (result.multiCarriageDetails ??= []).push(message(pbf, readCarriage, {}))
}

function readStopTimeEvent(tag, result, pbf) {
  if (tag === 1) result.delay = pbf.readVarint(true)
  else if (tag === 2) result.time = pbf.readVarint(true)
  else if (tag === 3) result.uncertainty = pbf.readVarint(true)
  else if (tag === 4) result.scheduledTime = pbf.readVarint(true)
}

function readStopTimeProperties(tag, result, pbf) {
  if (tag === 1) result.assignedStopId = pbf.readString()
  else if (tag === 2) result.stopHeadsign = pbf.readString()
  else if (tag === 3) result.pickupType = pbf.readVarint()
  else if (tag === 4) result.dropOffType = pbf.readVarint()
}

function readStopTimeUpdate(tag, result, pbf) {
  if (tag === 1) result.stopSequence = pbf.readVarint()
  else if (tag === 2) result.arrival = message(pbf, readStopTimeEvent, {})
  else if (tag === 3) result.departure = message(pbf, readStopTimeEvent, {})
  else if (tag === 4) result.stopId = pbf.readString()
  else if (tag === 5) result.scheduleRelationship = pbf.readVarint()
  else if (tag === 6) result.stopTimeProperties = message(pbf, readStopTimeProperties, {})
}

function countStops(pbf, count) {
  pbf.vigoStopUpdates = (pbf.vigoStopUpdates ?? 0) + count
  if (pbf.vigoStopUpdates > 500_000) throw new Error('GTFS-RT feed exceeds 500,000 stop predictions.')
}

function readTripUpdate(tag, result, pbf) {
  if (tag === 1) result.trip = tripDescriptor(pbf)
  else if (tag === 2) {
    countStops(pbf, 1)
    result.stopTimeUpdate.push(message(pbf, readStopTimeUpdate, {}))
  }
  else if (tag === 3) result.vehicle = vehicleDescriptor(pbf)
  else if (tag === 4) result.timestamp = pbf.readVarint()
  else if (tag === 5) result.delay = pbf.readVarint(true)
}

function readEntitySelector(tag, result, pbf) {
  if (tag === 1) result.agencyId = pbf.readString()
  else if (tag === 2) result.routeId = pbf.readString()
  else if (tag === 3) result.routeType = pbf.readVarint(true)
  else if (tag === 4) result.trip = tripDescriptor(pbf)
  else if (tag === 5) result.stopId = pbf.readString()
  else if (tag === 6) result.directionId = pbf.readVarint()
}

function readAlert(tag, result, pbf) {
  if (tag === 1) result.activePeriod.push(message(pbf, readTimeRange, {}))
  else if (tag === 5) result.informedEntity.push(message(pbf, readEntitySelector, {}))
  else if (tag === 6) result.cause = pbf.readVarint()
  else if (tag === 7) result.effect = pbf.readVarint()
  else if (tag === 8) result.url = translatedString(pbf)
  else if (tag === 10) result.headerText = translatedString(pbf)
  else if (tag === 11) result.descriptionText = translatedString(pbf)
  else if (tag === 14) result.severityLevel = pbf.readVarint()
}

function readFeedEntity(tag, result, pbf) {
  if (tag === 1) result.id = pbf.readString()
  else if (tag === 2) result.isDeleted = pbf.readBoolean()
  else if (tag === 3) result.tripUpdate = message(pbf, readTripUpdate, { stopTimeUpdate: [] })
  else if (tag === 4) result.vehicle = message(pbf, readVehiclePosition, {})
  else if (tag === 5) result.alert = message(pbf, readAlert, { activePeriod: [], informedEntity: [] })
}

function readFeedHeader(tag, result, pbf) {
  if (tag === 1) result.gtfsRealtimeVersion = pbf.readString()
  else if (tag === 2) result.incrementality = pbf.readVarint()
  else if (tag === 3) result.timestamp = pbf.readVarint()
  else if (tag === 4) result.feedVersion = pbf.readString()
}

// Compare a run in one native buffer operation. Only skip contiguous trip
// fields, including their lengths and intervening tags. A changed group
// falls back to individual comparisons, so one edit decodes just one trip.
const batchSize = 32
const alignmentRadius = 8
const entityLimit = 100_000

// A shared trip can outlive the response that first exposed it. The cache
// owns immutable records, while a decode without a cache remains editable.
export function freezeRecord(value) {
  if (value && typeof value === 'object' && !Object.isFrozen(value)) {
    for (const child of Object.values(value)) freezeRecord(child)
    Object.freeze(value)
  }
  return value
}

// A changed varint or header can shift every following entity without
// changing any of its bytes. Keep validated, normalized records in that
// case too. Never move ranges in place before a whole feed is accepted.
function shiftedRange(row, shift) {
  if (!shift) return row
  return { lengthStart: row.lengthStart + shift, start: row.start + shift, end: row.end + shift,
    entity: row.entity, stops: row.stops, normalized: row.normalized }
}

// A trip entering or leaving the feed moves the following rows. A bounded
// search near the last alignment avoids a second index over the entire feed.
// Only an exact match of the complete payload permits reuse.
function findTrip(pbf, index, start, end) {
  const { ranges, bytes } = pbf.previous
  const expected = index + pbf.tripOffset
  const limit = Math.min(expected + alignmentRadius + 1, ranges.length)
  // Advance monotonically. Duplicate payloads must never alias two output
  // entities to the same cached object.
  for (let i = Math.max(pbf.nextTrip, expected - alignmentRadius); i < limit; i++) {
    const row = ranges[i]
    if (row && row.end - row.start === end - start &&
        bytes.compare(pbf.buf, start, end, row.start, row.end) === 0) {
      pbf.tripOffset = i - index
      pbf.nextTrip = i + 1
      return row
    }
  }
}

function reuseTrips(pbf, entities) {
  const { ranges, bytes } = pbf.previous
  const first = entities.length + pbf.tripOffset
  const limit = first + batchSize
  const last = ranges[limit - 1]
  const head = ranges[first]
  if (!head || !last || entities.length + batchSize > entityLimit) return false
  const shift = pbf.pos - head.lengthStart
  if (last.end + shift > pbf.length) return false
  let end = head.end
  let stops = head.stops
  for (let i = first + 1; i < limit; i++) {
    const row = ranges[i]
    if (!row || row.lengthStart !== end + 1 || bytes[end] !== 18) return false
    stops += row.stops
    end = row.end
  }
  if (bytes.compare(pbf.buf, pbf.pos, end + shift, head.lengthStart, end) !== 0) return false
  countStops(pbf, stops)
  for (let i = first; i < limit; i++) {
    pbf.ranges.push(shiftedRange(ranges[i], shift))
    entities.push(ranges[i].entity)
  }
  pbf.nextTrip = limit
  pbf.pos = end + shift
  return true
}

function readFeedMessage(tag, result, pbf) {
  if (tag === 1) result.header = message(pbf, readFeedHeader, {})
  else if (tag === 2) {
    if (result.entity.length >= entityLimit) throw new Error('GTFS-RT feed exceeds 100,000 entities.')
    if (!pbf.ranges) {
      result.entity.push(message(pbf, readFeedEntity, {}))
      return
    }
    if (pbf.previous && result.entity.length % batchSize === 0 && reuseTrips(pbf, result.entity)) return
    const lengthStart = pbf.pos
    // Reused records consume the same budget, including duplicate fields.
    const end = pbf.readVarint() + pbf.pos
    const start = pbf.pos
    if (!Number.isSafeInteger(end) || end < start || end > pbf.length) throw new Error('Invalid GTFS-RT entity length')
    const old = pbf.previous && findTrip(pbf, result.entity.length, start, end)
    const before = pbf.vigoStopUpdates ?? 0
    let entity
    if (old) {
      pbf.pos = end
      countStops(pbf, old.stops)
      if (old.start - old.lengthStart === start - lengthStart) {
        pbf.ranges.push(shiftedRange(old, start - old.start))
        result.entity.push(old.entity)
        return
      }
      entity = old.entity
    } else {
      entity = pbf.readFields(readFeedEntity, {}, end)
      if (pbf.pos !== end) throw new Error('Invalid GTFS-RT entity boundary')
    }
    pbf.ranges.push(entity.tripUpdate && !entity.alert && !entity.vehicle
      ? { lengthStart, start, end, entity: freezeRecord(entity), stops: (pbf.vigoStopUpdates ?? 0) - before, normalized: undefined } : null)
    result.entity.push(entity)
  }
}

// The same range object follows a byte-identical entity into the next poll.
// Its normalized row is private to the decoder and snapshot adapter.
const rangesByFeed = new WeakMap()
export function decodedTripRanges(feed) { return rangesByFeed.get(feed) }

export function decodeGtfsRealtimeFeed(bytes, cache) {
  const input = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes)
  const reader = new PbfReader(input)
  if (cache) {
    reader.tripOffset = 0
    reader.nextTrip = 0
    reader.previous = cache.previous
    reader.ranges = []
  }
  const feed = reader.readFields(readFeedMessage, { entity: [] })
  if (!feed.header?.gtfsRealtimeVersion) {
    throw new Error('missing required FeedHeader.gtfs_realtime_version')
  }
  if (feed.header.incrementality != null && feed.header.incrementality !== gtfsRealtimeEnums.FeedHeader.Incrementality.FULL_DATASET) {
    throw new Error('unsupported GTFS-Realtime DIFFERENTIAL incrementality; configure a FULL_DATASET feed')
  }
  if (feed.entity.some(entity => entity.isDeleted)) throw new Error('FeedEntity.is_deleted requires unsupported DIFFERENTIAL updates; use TripDescriptor.CANCELED or DELETED in a FULL_DATASET feed.')
  if (cache) {
    // Keep a private copy, recycling its storage only after validation.
    const saved = reader.previous?.bytes
    if (saved?.length === input.length) saved.set(input)
    // Only the current poll is retained in the decoder cache. The snapshot
    // adapter can identify its predecessor without retaining older feeds.
    const key = {}
    rangesByFeed.set(feed, { ranges: reader.ranges, key, previous: reader.previous?.key })
    cache.previous = { key, bytes: saved?.length === input.length ? saved : Buffer.from(input), ranges: reader.ranges }
  }
  return feed
}
