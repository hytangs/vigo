import { gtfsRealtimeEnums as gtfsRealtime } from './gtfs-realtime-decoder.mjs'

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

function stopTimeEventToRecord(event) {
  if (!event) return undefined
  return compactObject({
    delay: numeric(event.delay),
    time: numeric(event.time),
    uncertainty: numeric(event.uncertainty),
    scheduledTime: numeric(event.scheduledTime),
  })
}

function stopTimeUpdateToRecord(update) {
  return compactObject({
    stopSequence: numeric(update?.stopSequence),
    stopTimeProperties: update?.stopTimeProperties,
    stopId: update?.stopId,
    scheduleRelationship: enumLabel(
      gtfsRealtime.StopTimeUpdate.ScheduleRelationship,
      update?.scheduleRelationship,
    ),
    arrival: stopTimeEventToRecord(update?.arrival),
    departure: stopTimeEventToRecord(update?.departure),
  })
}

// A decoder cache hit returns the same validated entity. Keep the immutable
// predictions independent from the header clock, which advances on each poll.
const decodedTrips = new WeakMap()
const inherited = new WeakMap()
export function inheritedTrip(record) { return inherited.get(record) }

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
    stopTimeUpdates: (tripUpdate?.stopTimeUpdate ?? []).map(stopTimeUpdateToRecord),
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
  const nonRevenue = (record) => typeof record.tripId === 'string' && nonRevenueTripIdPrefixes.some(prefix => record.tripId.startsWith(prefix))
    ? { ...record, nonRevenue: true } : record
  const vehicles = [], tripUpdates = [], alerts = []
  let entityCount = 0
  for (const entity of feed.entity ?? []) {
    if (entity.isDeleted) continue
    entityCount++
    // Retain each supported record, even if a source supplies multiple kinds
    // in one entity; unknown kinds still contribute to the entity count.
    if (entity.vehicle) vehicles.push(identity(vehiclePositionToRecord(entity)))
    if (entity.tripUpdate) {
      const cached = decodedTrips.get(entity)
      let row = cached?.row
      if (!row || row.sourceUrl !== sourceUrl || row.sourceScope !== sourceScope ||
          Boolean(row.nonRevenue) !== nonRevenueTripIdPrefixes.some(prefix => row.tripId?.startsWith(prefix))) {
        row = freezeRecord(nonRevenue({ ...tripUpdateToRecord(entity), ...(sourceScope ? { sourceScope } : {}), sourceUrl }))
      }
      if (cached?.row === row && cached.observation.sourceFeedTimestamp === feedTimestamp) {
        tripUpdates.push(cached.observation)
      } else {
        const observation = Object.freeze({ ...row, sourceFeedTimestamp: feedTimestamp })
        decodedTrips.set(entity, { row, observation })
        inherited.set(observation, row)
        tripUpdates.push(observation)
      }
    }
    if (entity.alert) alerts.push(identity(alertToRecord(entity)))
  }
  const classified = vehicles.length + tripUpdates.length + alerts.length
  const ageSeconds = Number.isFinite(feedTimestamp)
    ? Date.parse(fetchedAt) / 1000 - feedTimestamp
    : undefined

  return {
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
      tripUpdates: tripUpdates.length,
      alerts: alerts.length,
      other: Math.max(0, entityCount - classified),
    },
    vehicles,
    tripUpdates,
    alerts,
  }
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
  const tripUpdates = snapshots.flatMap((snapshot) => snapshot.tripUpdates)
  const alerts = snapshots.flatMap((snapshot) => snapshot.alerts)
  const other = snapshots.reduce((total, snapshot) => total + snapshot.counts.other, 0)
  return {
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
      tripUpdates: tripUpdates.length,
      alerts: alerts.length,
      other,
    },
    vehicles,
    tripUpdates,
    alerts,
  }
}
