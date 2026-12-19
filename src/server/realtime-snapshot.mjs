import { decodedTripRanges, gtfsRealtimeEnums as gtfsRealtime } from './gtfs-realtime-decoder.mjs'

const numeric = (value) => typeof value === 'number' && Number.isFinite(value) ? value : undefined
const enumLabels = new WeakMap()

function enumLabel(enumObject, value) {
  if (value === null || value === undefined) return undefined
  let labels = enumLabels.get(enumObject)
  if (!labels) {
    // Decoder enums are frozen. Build their reverse lookup once per enum.
    labels = new Map()
    for (const [label, code] of Object.entries(enumObject)) if (!labels.has(code)) labels.set(code, label)
    enumLabels.set(enumObject, labels)
  }
  return labels.get(value) ?? 'UNKNOWN'
}

function translatedText(value) {
  const translations = value?.translation ?? []
  return translations.find((translation) => translation.language === 'en')?.text
    ?? translations[0]?.text
    ?? ''
}

function compactObject(value) {
  const result = {}
  for (const key of Object.keys(value)) {
    const entry = value[key]
    if (entry !== undefined && entry !== null && entry !== '') result[key] = entry
  }
  return result
}

function tripFields(trip) {
  return compactObject({
    routeId: trip?.routeId,
    directionId: trip?.directionId,
    tripId: trip?.tripId,
    startDate: trip?.startDate,
    startTime: trip?.startTime,
    scheduleRelationship: enumLabel(gtfsRealtime.TripDescriptor.ScheduleRelationship, trip?.scheduleRelationship),
  })
}

function carriageRecords(details) {
  if (!details?.length) return undefined
  const ordered = [...details].sort((a, b) => a.carriageSequence - b.carriageSequence)
  if (ordered.some((car, index) => car.carriageSequence !== index + 1)) return undefined
  return ordered.map(car => compactObject({
    id: car.id, label: car.label, carriageSequence: car.carriageSequence,
    occupancyStatus: enumLabel(gtfsRealtime.VehiclePosition.OccupancyStatus, car.occupancyStatus),
    occupancyPercentage: numeric(car.occupancyPercentage) >= 0 ? car.occupancyPercentage : undefined,
  }))
}

function vehiclePositionToRecord(entity) {
  const vehicle = entity.vehicle
  const position = vehicle?.position
  return compactObject({
    id: vehicle?.vehicle?.id || entity.id,
    entityId: entity.id,
    currentStopSequence: vehicle?.currentStopSequence,
    label: vehicle?.vehicle?.label,
    licensePlate: vehicle?.vehicle?.licensePlate,
    ...tripFields(vehicle?.trip),
    stopId: vehicle?.stopId,
    currentStatus: enumLabel(gtfsRealtime.VehiclePosition.VehicleStopStatus, vehicle?.currentStatus),
    congestionLevel: enumLabel(gtfsRealtime.VehiclePosition.CongestionLevel, vehicle?.congestionLevel),
    occupancyStatus: enumLabel(gtfsRealtime.VehiclePosition.OccupancyStatus, vehicle?.occupancyStatus),
    occupancyPercentage: vehicle?.occupancyPercentage,
    carriages: carriageRecords(vehicle?.multiCarriageDetails),
    timestamp: numeric(vehicle?.timestamp),
    lat: position?.latitude,
    lon: position?.longitude,
    bearing: position?.bearing,
    speed: position?.speed,
  })
}

// Build stop predictions directly. Freezing each level as it is produced
// avoids walking the entire stop list again to freeze the trip.
function stopTimeEventToRecord(event) {
  const row = {}
  if (Number.isFinite(event.delay)) row.delay = event.delay
  if (Number.isFinite(event.time)) row.time = event.time
  if (Number.isFinite(event.uncertainty)) row.uncertainty = event.uncertainty
  if (Number.isFinite(event.scheduledTime)) row.scheduledTime = event.scheduledTime
  return Object.freeze(row)
}

function stopTimeUpdateToRecord(update) {
  const row = {}
  if (Number.isFinite(update?.stopSequence)) row.stopSequence = update.stopSequence
  if (update?.stopTimeProperties != null && update.stopTimeProperties !== '') {
    row.stopTimeProperties = freezeRecord(update.stopTimeProperties)
  }
  if (update?.stopId != null && update.stopId !== '') row.stopId = freezeRecord(update.stopId)
  if (update?.scheduleRelationship != null) {
    row.scheduleRelationship = enumLabel(gtfsRealtime.StopTimeUpdate.ScheduleRelationship, update.scheduleRelationship)
  }
  if (update?.arrival) row.arrival = stopTimeEventToRecord(update.arrival)
  if (update?.departure) row.departure = stopTimeEventToRecord(update.departure)
  return Object.freeze(row)
}

// A decoder cache hit returns the same validated entity. Keep the immutable
// predictions independent from the header clock, which advances on each poll.
const decodedTrips = new WeakMap()
const inherited = new WeakMap()
// One lookup per publication. A new header clock replaces the observation
// on the existing entry without re-indexing thousands of short-lived keys.
export function inheritedTrips(records) { return inherited.get(records) }

// A routing-only consumer needs the feed clock once. Avoid allocating a
// timestamped copy of every prediction until a caller reads the public array.
// Reading, replacing or redefining the array disables this shortcut.
const pendingTrips = new WeakMap()
export function unreadTrips(snapshot) {
  const pending = pendingTrips.get(snapshot)
  if (pending && pending.clock === snapshot.feedTimestamp &&
      Object.getOwnPropertyDescriptor(snapshot, 'tripUpdates')?.get === pending.read) return pending.entries
}

function withTrips(snapshot, entries) {
  const clock = snapshot.feedTimestamp
  let records
  const read = () => {
    if (pendingTrips.delete(snapshot)) {
      records = entries.map(entry => {
        if (!entry.observation || entry.observation.sourceFeedTimestamp !== clock) {
          entry.observation = Object.freeze({ ...entry.row, sourceFeedTimestamp: clock })
        }
        return entry.observation
      })
      inherited.set(records, entries)
    }
    return records
  }
  pendingTrips.set(snapshot, { clock, entries, read })
  return Object.defineProperty(snapshot, 'tripUpdates', {
    configurable: true, enumerable: true, get: read,
    set(value) {
      if (Object.isFrozen(snapshot)) throw new TypeError('Cannot replace trip updates on a frozen snapshot')
      pendingTrips.delete(snapshot)
      records = value
    },
  })
}

function freezeRecord(value) {
  if (value && typeof value === 'object' && !Object.isFrozen(value)) {
    for (const child of Object.values(value)) freezeRecord(child)
    Object.freeze(value)
  }
  return value
}

function tripUpdateToRecord(entity) {
  const tripUpdate = entity.tripUpdate
  const firstUpcoming = tripUpdate?.stopTimeUpdate?.find((update) => update.stopId || update.stopSequence)
  return compactObject({
    id: entity.id,
    ...tripFields(tripUpdate?.trip),
    vehicleId: tripUpdate?.vehicle?.id,
    vehicleLabel: tripUpdate?.vehicle?.label,
    tripDelaySeconds: numeric(tripUpdate?.delay),
    timestamp: numeric(tripUpdate?.timestamp),
    delaySeconds: numeric(tripUpdate?.delay),
    stopUpdateCount: tripUpdate?.stopTimeUpdate?.length ?? 0,
    nextStopId: firstUpcoming?.stopId,
    nextStopSequence: firstUpcoming?.stopSequence,
    stopTimeUpdates: Object.freeze((tripUpdate?.stopTimeUpdate ?? []).map(stopTimeUpdateToRecord)),
  })
}

function alertToRecord(entity) {
  const alert = entity.alert
  const informedEntity = alert?.informedEntity ?? []
  return compactObject({
    id: entity.id,
    cause: enumLabel(gtfsRealtime.Alert.Cause, alert?.cause),
    effect: enumLabel(gtfsRealtime.Alert.Effect, alert?.effect),
    severity: enumLabel(gtfsRealtime.Alert.SeverityLevel, alert?.severityLevel),
    header: translatedText(alert?.headerText),
    description: translatedText(alert?.descriptionText),
    url: translatedText(alert?.url),
    informedEntities: informedEntity.map((entity) => ({ ...entity, trip: entity.trip ? tripFields(entity.trip) : undefined })),
    routeIds: Array.from(new Set(informedEntity.map((entitySelector) => entitySelector.routeId).filter(Boolean))),
    stopIds: Array.from(new Set(informedEntity.map((entitySelector) => entitySelector.stopId).filter(Boolean))),
    activePeriods: (alert?.activePeriod ?? []).map((period) => compactObject({
      start: numeric(period.start),
      end: numeric(period.end),
    })),
  })
}

export function realtimeSnapshotFromFeed(feed, sourceUrl, fetchedAt, contentType, sourceScope, nonRevenueTripIdPrefixes = []) {
  const feedTimestamp = numeric(feed.header?.timestamp)
  const identity = (record) => ({ ...record, ...(sourceScope ? { sourceScope } : {}), sourceUrl, sourceFeedTimestamp: feedTimestamp })
  // Routing leaves out the trip updates of vehicles that carry no passengers.
  const excluded = id => nonRevenueTripIdPrefixes.length > 0 && typeof id === 'string' &&
    nonRevenueTripIdPrefixes.some(prefix => id.startsWith(prefix))
  const nonRevenue = record => excluded(record.tripId) ? { ...record, nonRevenue: true } : record
  const vehicles = [], alerts = [], entries = []
  let entityCount = 0
  const ranges = decodedTripRanges(feed)
  const entities = feed.entity ?? []
  for (let i = 0; i < entities.length; i++) {
    const entity = entities[i]
    if (entity.isDeleted) continue
    entityCount++
    // Retain each supported record, even if a source supplies multiple kinds
    // in one entity; unknown kinds still contribute to the entity count.
    if (entity.vehicle) vehicles.push(identity(vehiclePositionToRecord(entity)))
    if (entity.tripUpdate) {
      const range = ranges?.[i]
      const aligned = range?.entity === entity
      const cached = aligned ? range.normalized : decodedTrips.get(entity)
      let row = cached?.row
      if (!row || row.sourceUrl !== sourceUrl || row.sourceScope !== sourceScope ||
          Boolean(row.nonRevenue) !== excluded(row.tripId)) {
        row = freezeRecord(nonRevenue({ ...tripUpdateToRecord(entity), ...(sourceScope ? { sourceScope } : {}), sourceUrl }))
      }
      const entry = cached?.row === row ? cached : { row }
      if (entry !== cached) {
        if (aligned) range.normalized = entry
        else decodedTrips.set(entity, entry)
      }
      entries.push(entry)
    }
    if (entity.alert) alerts.push(identity(alertToRecord(entity)))
  }
  const classified = vehicles.length + entries.length + alerts.length
  const ageSeconds = Number.isFinite(feedTimestamp)
    ? Date.parse(fetchedAt) / 1000 - feedTimestamp
    : undefined

  return withTrips({
    sourceUrl,
    fetchedAt,
    feedTimestamp,
    freshness: {
      status: ageSeconds === undefined || ageSeconds < -60 ? 'unknown' : ageSeconds > 180 ? 'stale' : 'fresh',
      ...(ageSeconds === undefined ? {} : { ageSeconds: Number(ageSeconds.toFixed(1)) }),
      thresholdSeconds: 180,
    },
    feedVersion: feed.header?.feedVersion || undefined,
    gtfsRealtimeVersion: feed.header?.gtfsRealtimeVersion || undefined,
    incrementality: enumLabel(gtfsRealtime.FeedHeader.Incrementality, feed.header?.incrementality),
    contentType,
    entityCount,
    counts: {
      vehicles: vehicles.length,
      tripUpdates: entries.length,
      alerts: alerts.length,
      other: Math.max(0, entityCount - classified),
    },
    vehicles,
    tripUpdates: undefined,
    alerts,
  }, entries)
}

export function realtimeSnapshotFromFeeds(records) {
  const successful = records.filter((record) => record.feed || record.snapshot)
  const snapshots = successful.map((record) => record.snapshot ?? realtimeSnapshotFromFeed(
    record.feed,
    record.sourceUrl,
    record.fetchedAt,
    record.contentType,
    record.sourceScope,
    record.nonRevenueTripIdPrefixes,
  ))
  const first = snapshots[0] ?? { fetchedAt: new Date().toISOString() }
  const sourceUrls = snapshots.map((snapshot) => snapshot.sourceUrl).filter(Boolean)
  const vehicles = snapshots.flatMap((snapshot) => snapshot.vehicles)
  const unread = snapshots.length === 1 ? unreadTrips(first) : undefined
  const tripUpdates = unread ? undefined : snapshots.length === 1 ? first.tripUpdates.slice() : snapshots.flatMap((snapshot) => snapshot.tripUpdates)
  if (!unread && snapshots.length && snapshots.every(snapshot => inherited.has(snapshot.tripUpdates))) {
    inherited.set(tripUpdates, snapshots.length === 1 ? inherited.get(first.tripUpdates)
      : snapshots.flatMap(snapshot => inherited.get(snapshot.tripUpdates)))
  }
  const alerts = snapshots.flatMap((snapshot) => snapshot.alerts)
  const other = snapshots.reduce((total, snapshot) => total + snapshot.counts.other, 0)
  const combined = {
    sourceUrl: sourceUrls.length === 1 ? sourceUrls[0] : undefined,
    sourceUrls,
    feeds: records.map((record) => {
      const snapshot = record.snapshot ?? snapshots[successful.indexOf(record)]
      return { sourceUrl: record.sourceUrl, kind: record.kind, sourceScope: record.sourceScope, fetchedAt: record.fetchedAt,
        feedTimestamp: snapshot?.feedTimestamp, feedVersion: snapshot?.feedVersion,
        incrementality: snapshot?.incrementality, freshness: snapshot?.freshness,
        ...(record.error ? { error: record.error } : {}) }
    }),
    fetchedAt: records.reduce((latest, record) => record.fetchedAt > latest ? record.fetchedAt : latest, first.fetchedAt),
    feedTimestamp: snapshots.length && snapshots.every((snapshot) => Number.isFinite(snapshot.feedTimestamp)) ? Math.min(...snapshots.map((snapshot) => snapshot.feedTimestamp)) : undefined,
    freshness: {
      status: snapshots.some((snapshot) => snapshot.freshness?.status === 'stale')
        ? 'stale'
        : snapshots.length === records.length && snapshots.length > 0 && snapshots.every((snapshot) => snapshot.freshness?.status === 'fresh') ? 'fresh' : 'unknown',
      ...(snapshots.some((snapshot) => Number.isFinite(snapshot.freshness?.ageSeconds))
        ? { ageSeconds: Math.max(...snapshots.map((snapshot) => Number(snapshot.freshness?.ageSeconds ?? 0))) }
        : {}),
      thresholdSeconds: 180,
    },
    feedVersion: snapshots.length === 1 ? first.feedVersion : undefined,
    gtfsRealtimeVersion: first.gtfsRealtimeVersion,
    incrementality: first.incrementality,
    contentType: snapshots.length === 1 ? first.contentType : 'multiple',
    entityCount: snapshots.reduce((total, snapshot) => total + snapshot.entityCount, 0),
    counts: {
      vehicles: vehicles.length,
      tripUpdates: (unread ?? tripUpdates).length,
      alerts: alerts.length,
      other,
    },
    vehicles,
    tripUpdates,
    alerts,
  }
  return unread ? withTrips(combined, unread) : combined
}
