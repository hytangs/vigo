import { vehicleOccupancyIndicator, bunchingPartner, vehicleAlerts, vehicleAlert, vehicleReportFresh } from './agency/vehicleIndicators'
import type { OperationalEvent } from './agency/types'
import type { LngLat, MapPreview, RealtimeSnapshot, RouteMetric, ScheduledTrip, StopMetric } from './domain'
import { arrivalMinutes } from './app/scheduledTrips'
import { unknownRouteColor } from './map/vehicleShapes'
import { scopedRouteServiceKey } from './routeServices'
import { formatScheduleClock, formatServiceTime, type ScheduledVehicle } from './scheduledVehicles'

export type ServiceVehicleMode = 'live' | 'schedule'

export type ServiceVehicleCard = {
  eyebrow: string
  title: string
  subtitle: string
  journey: {
    destination: string
    nextStop: string
    arrival: string
    arrivalLabel: string
  }
  metrics: Array<{ value: string; label: string }>
  schedule?: {
    tripId: string
    serviceDate: string
    clock: string
    stateLabel: string
    frequencyBased?: boolean
    progress: number
    elapsedMinutes: number
    runtimeMinutes: number
  }
}

export type ServiceVehicle = {
  id: string
  sourceUrl?: string
  source: ServiceVehicleMode
  coordinate: LngLat
  bearing?: number
  serviceKey: string
  routeFeatureId?: string
  routeId: string
  routeShortName: string
  routeColor: string
  tripId: string
  nextStopFeatureId?: string
  bunchingLinks?: Array<{ id: string; coordinate: LngLat; severity: OperationalEvent['severity'] }>
  delaySeverity?: string
  gapSeverity?: string
  indicatorLabel?: string
  /** Not reporting now, so it may no longer be here. */
  stale?: boolean
  /** At or on its way to the first stop of its trip, so not yet carrying riders. */
  waiting?: boolean
  crowded?: boolean
  card: ServiceVehicleCard
}

export type ServiceVehicleFrame = {
  mode: ServiceVehicleMode
  vehicles: ServiceVehicle[]
  fetchedAt?: string
  tripUpdateCount: number
  alertCount: number
  freshness?: RealtimeSnapshot['freshness']
}

type PreviewVehicleIndex = {
  routes: Map<string, RouteMetric>
  selectableRoutes: Map<string, RouteMetric>
  patternCounts: Map<string, number>
  directions: Map<string, RouteMetric | null>
  routeCandidates: Map<string, Map<string, RouteMetric>>
  stops: Map<string, StopMetric>
}

type TripAssignment = { trip: ScheduledTrip; route: RouteMetric }

const previewIndexCache = new WeakMap<MapPreview, PreviewVehicleIndex>()
const previewTripsCache = new WeakMap<MapPreview, Map<string, TripAssignment | null>>()

function unscopedId(value: string) {
  return value.split(/::|\u001f/).at(-1) ?? value
}

function indexValue<T>(index: Map<string, T>, keys: Array<string | undefined>, value: T) {
  for (const key of keys) {
    if (!key) continue
    if (!index.has(key)) index.set(key, value)
    const unscoped = unscopedId(key)
    if (!index.has(unscoped)) index.set(unscoped, value)
  }
}

function indexCandidate<T>(index: Map<string, Map<string, T>>, key: string, identity: string, value: T) {
  if (!key) return
  const candidates = index.get(key) ?? new Map<string, T>()
  candidates.set(identity, value)
  index.set(key, candidates)
}

function uniqueCandidate<T>(candidates: Map<string, T> | undefined) {
  return candidates?.size === 1 ? candidates.values().next().value as T : undefined
}

export function serviceKeyForRoute(route: RouteMetric) {
  return scopedRouteServiceKey(route)
}

function previewVehicleIndex(preview: MapPreview) {
  const cached = previewIndexCache.get(preview)
  if (cached) return cached

  const routes = new Map<string, RouteMetric>()
  const selectableRoutes = new Map<string, RouteMetric>()
  const patternCounts = new Map<string, number>()
  const directions = new Map<string, RouteMetric | null>()
  const routeCandidates: PreviewVehicleIndex['routeCandidates'] = new Map()
  const stops = new Map<string, StopMetric>()

  for (const route of preview.routes) {
    for (const key of [route.id, route.patternId]) {
      if (key && !selectableRoutes.has(key)) selectableRoutes.set(key, route)
    }
    const serviceKey = serviceKeyForRoute(route)
    patternCounts.set(serviceKey, (patternCounts.get(serviceKey) ?? 0) + 1)
    if (route.directionId !== undefined) {
      const directionKey = JSON.stringify([serviceKey, String(route.directionId)])
      directions.set(directionKey, directions.has(directionKey) ? null : route)
    }
    indexValue(routes, [route.id, route.patternId, route.routeId, route.shortName], route)
    const scope = route.id.includes('::') ? route.id.slice(0, route.id.indexOf('::')) : ''
    for (const alias of [route.id, route.patternId, route.routeId, route.shortName]) {
      if (!alias) continue
      indexCandidate(routeCandidates, alias, serviceKey, route)
      indexCandidate(routeCandidates, unscopedId(alias), serviceKey, route)
      if (scope) indexCandidate(routeCandidates, `${scope}::${unscopedId(alias)}`, serviceKey, route)
    }
  }
  for (const stop of preview.stops) indexValue(stops, [stop.id], stop)

  const index = { routes, routeCandidates, stops, patternCounts, directions, selectableRoutes }
  previewIndexCache.set(preview, index)
  return index
}

/**
 * Trips by every name a live report may use; null marks a name that several
 * trips share. Only live vehicles need it, so timetable playback never builds it.
 */
function previewTrips(preview: MapPreview) {
  const cached = previewTripsCache.get(preview)
  if (cached) return cached
  const trips = new Map<string, TripAssignment | null>()
  for (const route of preview.routes) {
    const serviceKey = serviceKeyForRoute(route)
    const scope = route.id.includes('::') ? route.id.slice(0, route.id.indexOf('::')) : ''
    for (const trip of route.scheduledTrips ?? []) {
      const tripKey = unscopedId(trip.tripId)
      const assignment = { trip, route }
      for (const alias of [trip.tripId, tripKey, `${serviceKey}:${tripKey}`, scope ? `${scope}::${tripKey}` : '']) {
        if (!alias) continue
        const known = trips.get(alias)
        const same = known === undefined || (known?.route.id === route.id && known.trip.tripId === trip.tripId)
        trips.set(alias, same ? assignment : null)
      }
    }
  }
  previewTripsCache.set(preview, trips)
  return trips
}

function stopFor(index: PreviewVehicleIndex, stopId: string | undefined) {
  return stopId ? index.stops.get(stopId) ?? (stopId.includes('::') ? undefined : index.stops.get(unscopedId(stopId))) : undefined
}

function stopName(index: PreviewVehicleIndex, stopId: string | undefined) {
  if (!stopId) return 'Not encoded'
  return stopFor(index, stopId)?.name || unscopedId(stopId)
}

function tripFor(index: PreviewVehicleIndex, trips: Map<string, TripAssignment | null>, route: RouteMetric | undefined, tripId: string, routeId: string) {
  if (!tripId) return undefined
  const tripKey = unscopedId(tripId)
  const exact = trips.get(tripId) ?? undefined
  if (route) {
    const serviceKey = serviceKeyForRoute(route)
    if (tripId.includes('::')) {
      if (exact && serviceKeyForRoute(exact.route) !== serviceKey) return undefined
      const routeScope = route.id.includes('::') ? route.id.slice(0, route.id.indexOf('::')) : ''
      if (routeScope && tripId.slice(0, tripId.indexOf('::')) !== routeScope) return undefined
    }
    return trips.get(`${serviceKey}:${tripKey}`) ?? undefined
  }
  const candidate = exact ?? trips.get(tripKey)
  if (!candidate) return undefined
  // A unique trip can disambiguate duplicate route IDs across feeds, but it
  // cannot override an explicitly contradictory route identity.
  if (routeId && !index.routeCandidates.get(routeId)?.has(serviceKeyForRoute(candidate.route))) return undefined
  return candidate
}

function realtimeClock(timestamp: number | undefined) {
  if (!timestamp) return '--'
  return new Date(timestamp * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
}

function codeLabel(value: string | undefined) {
  if (!value) return '--'
  return value.toLowerCase().split('_').map((part) => part ? `${part[0].toUpperCase()}${part.slice(1)}` : '').join(' ')
}

function delayLabel(delaySeconds: number | undefined) {
  if (delaySeconds === undefined) return '--'
  if (Math.abs(delaySeconds) < 30) return 'On time'
  const minutes = Math.round(delaySeconds / 60)
  return `${minutes > 0 ? '+' : ''}${minutes}m`
}

/** Follow the matched GTFS shape when its direction is available. */
export function routeDirectionBearing(coordinate: LngLat, route: RouteMetric | undefined, trip?: ScheduledTrip, sequence?: number, stopped = false) {
  const points = route?.coordinates
  if (!points || points.length < 2) return undefined
  const stops = trip?.stops
  const stopIndex = sequence === undefined ? -1 : stops?.findIndex(stop => stop.sequence === sequence) ?? -1
  const fromStop = stops?.[Math.max(0, stopIndex - (stopped ? 0 : 1))]
  const toStop = stops?.[stopIndex + (stopped ? 1 : 0)]
  const start = stopIndex >= 0 && fromStop?.shapeIndex !== undefined ? fromStop.shapeIndex : 0
  const end = stopIndex >= 0 && toStop?.shapeIndex !== undefined ? toStop.shapeIndex : points.length - 1
  const reverse = (stops?.at(-1)?.progress ?? 1) < (stops?.[0]?.progress ?? 0)
  const scale = Math.cos(coordinate[1] * Math.PI / 180)
  let best = Infinity
  let bearing: number | undefined
  // Adjacent stops can project onto the same vertex in a simplified shape.
  // Keep a real segment at that vertex, including the arriving terminal leg.
  const firstSegment = Math.max(0, Math.min(points.length - 2, Math.min(start, end)))
  const segmentEnd = Math.min(points.length - 1, Math.max(firstSegment + 1, Math.max(start, end)))
  for (let i = firstSegment; i < segmentEnd; i++) {
    const a = points[i], b = points[i + 1]
    const dx = (b[0] - a[0]) * scale, dy = b[1] - a[1]
    const length = dx * dx + dy * dy
    if (!Number.isFinite(length) || length === 0) continue
    const x = (coordinate[0] - a[0]) * scale, y = coordinate[1] - a[1]
    const t = Math.max(0, Math.min(1, (x * dx + y * dy) / length))
    const distance = (x - t * dx) ** 2 + (y - t * dy) ** 2
    if (distance < best) {
      best = distance
      bearing = (Math.atan2(dx, dy) * 180 / Math.PI + (reverse ? 180 : 0) + 360) % 360
    }
  }
  return bearing
}

function realtimeVehicles(snapshot: RealtimeSnapshot | null, preview: MapPreview, events: OperationalEvent[] = [], nowSeconds = Date.now() / 1000): ServiceVehicle[] {
  if (!snapshot) return []
  const index = previewVehicleIndex(preview)
  const trips = previewTrips(preview)
  const tripUpdates = new Map<string, RealtimeSnapshot['tripUpdates']>()
  const instanceKey = (record: { sourceScope?: string; tripId?: string; startDate?: string; startTime?: string }) =>
    JSON.stringify([record.sourceScope, record.tripId, record.startDate?.replaceAll('-', ''), record.startTime])
  for (const update of snapshot.tripUpdates) {
    const key = instanceKey(update)
    const reports = tripUpdates.get(key) ?? []
    reports.push(update); tripUpdates.set(key, reports)
  }

  return snapshot.vehicles.flatMap((vehicle) => {
    if (typeof vehicle.lon !== 'number' || !Number.isFinite(vehicle.lon) || Math.abs(vehicle.lon) > 180) return []
    if (typeof vehicle.lat !== 'number' || !Number.isFinite(vehicle.lat) || Math.abs(vehicle.lat) > 90) return []

    const scoped = (id: string | undefined) => id ? vehicle.sourceScope ? `${vehicle.sourceScope}::${unscopedId(id)}` : id.replaceAll('\u001f', '::') : ''
    const routeId = scoped(vehicle.routeId)
    const tripId = scoped(vehicle.tripId)
    const serviceRoute = uniqueCandidate(index.routeCandidates.get(routeId))
    const reports = (tripUpdates.get(instanceKey(vehicle)) ?? []).filter(update => !update.vehicleId || update.vehicleId === vehicle.id)
    const tripUpdate = reports.length === 1 ? reports[0] : undefined
    const assignment = tripFor(index, trips, serviceRoute, tripId, routeId)
    const scheduledTrip = assignment?.trip
    const patternRoute = scheduledTrip?.patternId
      ? index.routes.get(scheduledTrip.patternId)
      : assignment?.route
    const exactPattern = patternRoute && assignment
      && serviceKeyForRoute(patternRoute) === serviceKeyForRoute(assignment.route)
      ? patternRoute
      : undefined
    const route = exactPattern ?? assignment?.route ?? serviceRoute
    const directionId = scheduledTrip?.directionId ?? vehicle.directionId ?? tripUpdate?.directionId
    const directionRoute = exactPattern ?? (serviceRoute && directionId !== undefined
      ? index.directions.get(JSON.stringify([serviceKeyForRoute(serviceRoute), String(directionId)])) ?? undefined
      : undefined)
    const nextStopId = scoped(vehicle.stopId || tripUpdate?.nextStopId)
    const nextStopUpdate = tripUpdate?.stopTimeUpdates?.find((update) => (
      Boolean(update.stopId && nextStopId && unscopedId(update.stopId) === unscopedId(nextStopId))
      || (tripUpdate.nextStopSequence !== undefined && update.stopSequence === tripUpdate.nextStopSequence)
    )) ?? tripUpdate?.stopTimeUpdates?.[0]
    const scheduledStopIndex = scheduledTrip?.stops.findIndex((stop) => (
      unscopedId(stop.stopId) === unscopedId(nextStopId ?? '')
    )) ?? -1
    const scheduledArrivalMinutes = scheduledTrip && scheduledStopIndex >= 0
      ? arrivalMinutes(scheduledTrip, scheduledStopIndex) ?? undefined : undefined
    const realtimeArrivalTimestamp = nextStopUpdate?.arrival?.time ?? nextStopUpdate?.departure?.time
    const delaySeconds = tripUpdate?.delaySeconds
      ?? nextStopUpdate?.arrival?.delay
      ?? nextStopUpdate?.departure?.delay
    const destinationStopId = scoped(scheduledTrip?.stops.at(-1)?.stopId
      ?? tripUpdate?.stopTimeUpdates?.at(-1)?.stopId)
    const expectedArrival = realtimeArrivalTimestamp
      ? realtimeClock(realtimeArrivalTimestamp)
      : scheduledArrivalMinutes === undefined
        ? 'Not encoded'
        : formatScheduleClock(scheduledArrivalMinutes + Math.round((delaySeconds ?? 0) / 60))
    const stop = stopFor(index, nextStopId)
    const gaps = vehicleAlerts(vehicle, snapshot, events, 'spacing', nowSeconds)
    const gap = gaps[0]
    const delay = vehicleAlert(vehicle, snapshot, events, 'delay', nowSeconds)
    const partner = bunchingPartner(vehicle, snapshot, gap, nowSeconds)
    const links = new Map<string, NonNullable<ServiceVehicle['bunchingLinks']>[number]>()
    for (const event of gaps) {
      if (event.vehicleId !== vehicle.id) continue
      const other = bunchingPartner(vehicle, snapshot, event, nowSeconds)
      if (!other || !Number.isFinite(other.lon) || !Number.isFinite(other.lat) || Math.abs(other.lon!) > 180 || Math.abs(other.lat!) > 90) continue
      const id = JSON.stringify([other.sourceUrl, other.id, other.tripId, other.startDate, other.startTime])
      if (!links.has(id)) links.set(id, { id, coordinate: [other.lon!, other.lat!], severity: event.severity })
    }
    const occupancy = vehicleOccupancyIndicator(vehicle.occupancyStatus, vehicle.carriages)
    const fresh = vehicleReportFresh(vehicle, snapshot, nowSeconds)
    const spacingTime = (seconds: number) => seconds < 60 ? `${Math.round(seconds)} sec` : `${Number((seconds / 60).toFixed(1))} min`
    const gapLabel = gap ? `${spacingTime(gap.evidence.observedHeadwaySeconds || 0)} ${gap.type === 'bunching' ? 'spacing' : 'gap'} · ${gap.evidence.comparisonBasis ? 'local scheduled interval' : 'scheduled'} ${spacingTime(gap.evidence.scheduledHeadwaySeconds || 0)}` : ''
    const routeShortName = route?.shortName || routeId || 'Unassigned'

    return [{
      id: vehicle.id,
      sourceUrl: vehicle.sourceUrl,
      source: 'live' as const,
      coordinate: [vehicle.lon, vehicle.lat] as LngLat,
      bearing: routeDirectionBearing([vehicle.lon, vehicle.lat], directionRoute, scheduledTrip,
        vehicle.currentStopSequence ?? scheduledTrip?.stops[scheduledStopIndex]?.sequence ?? tripUpdate?.nextStopSequence, vehicle.currentStatus === 'STOPPED_AT')
        ?? (typeof vehicle.bearing === 'number' && Number.isFinite(vehicle.bearing) && vehicle.bearing >= 0 && vehicle.bearing <= 360
          ? vehicle.bearing % 360 : undefined),
      serviceKey: route ? serviceKeyForRoute(route) : routeId,
      // A route_id identifies the whole service. Without trip membership,
      // selecting the first indexed pattern would invent a branch match.
      routeFeatureId: exactPattern?.id,
      routeId,
      routeShortName,
      routeColor: route?.color ?? unknownRouteColor,
      tripId,
      bunchingLinks: [...links.values()],
      delaySeverity: delay?.severity,
      gapSeverity: gap?.severity,
      crowded: fresh && occupancy.crowded,
      stale: !fresh,
      waiting: Boolean(scheduledTrip?.stops.length) && (vehicle.currentStopSequence ?? tripUpdate?.nextStopSequence) === scheduledTrip?.stops[0].sequence,
      indicatorLabel: [gap && gap.severity !== 'info' ? gap.type === 'bunching' ? '↔' : '↔ !' : '', delay && delay.severity !== 'info' ? '!' : ''].filter(Boolean).join(' '),
      nextStopFeatureId: stop?.id,
      card: {
        eyebrow: 'Live vehicle',
        title: vehicle.label ?? vehicle.id,
        subtitle: [routeShortName, tripId ? `Trip ${unscopedId(tripId)}` : '', codeLabel(vehicle.currentStatus)].filter(Boolean).join(' · '),
        journey: {
          destination: stopName(index, destinationStopId),
          nextStop: stopName(index, nextStopId),
          arrival: expectedArrival,
          arrivalLabel: realtimeArrivalTimestamp || delaySeconds !== undefined ? 'Expected arrival' : 'Scheduled arrival',
        },
        metrics: [
          { value: `${occupancy.label}${fresh ? '' : ' (not current)'}`, label: 'reported occupancy' },
          ...(delay && delay.severity !== 'info' ? [{ value: `${Math.round((delay.evidence.delaySeconds || 0) / 60)} min late`, label: `Predicted at ${delay.stopName || delay.stopId}; ${delay.evidence.alertReason}` }] : []),
          ...(gap ? [{ value: gapLabel, label: `Predicted at ${gap.stopName || gap.stopId}${partner ? ` · vehicles ${partner.label || partner.id} ↔ ${vehicle.label || vehicle.id}` : ''}; direction ${gap.directionId ?? 'unknown'}${gap.evidence.predictedOrderReversed ? '; predicted trip order reversed' : ''}${gap.evidence.alertReason ? `; ${gap.evidence.alertReason}` : ''}` }] : []),
          { value: delayLabel(delaySeconds), label: 'delay' },
          { value: realtimeClock(vehicle.timestamp), label: 'seen' },
        ],
      },
    }]
  })
}

function scheduledServiceVehicles(vehicles: ScheduledVehicle[], preview: MapPreview): ServiceVehicle[] {
  const index = previewVehicleIndex(preview)
  return vehicles.map((vehicle) => {
    const route = index.routes.get(vehicle.routeFeatureId)
      ?? index.routes.get(vehicle.routeId)
      ?? index.routes.get(vehicle.routeShortName)
    const stateLabel = vehicle.state === 'arrived'
      ? `Arrived at ${stopName(index, vehicle.currentStopId)}`
      : vehicle.state === 'dwelling'
        ? `At ${stopName(index, vehicle.currentStopId)}${vehicle.currentStopDepartureMinutes === undefined ? '' : ` · Departs ${formatServiceTime(vehicle.currentStopDepartureMinutes)}`}`
        : 'Between stops · Estimated position'
    return {
      id: vehicle.id,
      source: 'schedule' as const,
      coordinate: vehicle.coordinate,
      bearing: vehicle.bearing,
      serviceKey: route ? serviceKeyForRoute(route) : vehicle.routeId,
      routeFeatureId: route?.id ?? vehicle.routeFeatureId,
      routeId: vehicle.routeId,
      routeShortName: vehicle.routeShortName,
      routeColor: vehicle.routeColor,
      tripId: vehicle.tripId,
      nextStopFeatureId: stopFor(index, vehicle.nextStopId)?.id,
      card: {
        eyebrow: vehicle.frequencyBased ? 'Frequency estimate' : 'Schedule simulation',
        title: vehicle.routeShortName,
        subtitle: `Trip ${unscopedId(vehicle.tripId)} · ${vehicle.serviceDate} ${formatServiceTime(vehicle.scheduleTimeMinutes)} · ${stateLabel}`,
        schedule: {
          tripId: unscopedId(vehicle.tripId), serviceDate: vehicle.serviceDate, frequencyBased: vehicle.frequencyBased,
          clock: formatServiceTime(vehicle.scheduleTimeMinutes), stateLabel,
          progress: vehicle.progress, elapsedMinutes: vehicle.elapsedMinutes, runtimeMinutes: vehicle.runtimeMinutes,
        },
        journey: {
          destination: stopName(index, vehicle.destinationStopId),
          nextStop: stopName(index, vehicle.nextStopId),
          arrival: vehicle.nextStopArrivalMinutes === undefined
            ? 'Not encoded'
            : formatServiceTime(vehicle.nextStopArrivalMinutes),
          arrivalLabel: vehicle.frequencyBased ? 'Estimated arrival' : 'Scheduled arrival',
        },
        metrics: [
          { value: `${Math.round(vehicle.progress * 100)}%`, label: 'trip' },
          { value: `${Math.round(vehicle.elapsedMinutes)}m`, label: 'elapsed' },
          { value: `${Math.round(vehicle.runtimeMinutes)}m`, label: 'runtime' },
        ],
      },
    }
  })
}

export function buildServiceVehicleFrame({
  mode,
  preview,
  realtimeSnapshot,
  scheduledVehicles,
  operationalEvents = [],
  observationSeconds = Date.now() / 1000,
}: {
  mode: ServiceVehicleMode
  preview: MapPreview
  realtimeSnapshot: RealtimeSnapshot | null
  observationSeconds?: number
  operationalEvents?: OperationalEvent[]
  scheduledVehicles: ScheduledVehicle[]
}): ServiceVehicleFrame {
  return {
    mode,
    vehicles: mode === 'live'
      ? realtimeVehicles(realtimeSnapshot, preview, operationalEvents, observationSeconds)
      : scheduledServiceVehicles(scheduledVehicles, preview),
    fetchedAt: mode === 'live' ? realtimeSnapshot?.fetchedAt : undefined,
    tripUpdateCount: mode === 'live' ? realtimeSnapshot?.counts.tripUpdates ?? 0 : 0,
    alertCount: mode === 'live' ? realtimeSnapshot?.counts.alerts ?? 0 : 0,
    freshness: mode === 'live' ? realtimeSnapshot?.freshness : undefined,
  }
}

export function serviceVehicleIsVisible(vehicle: ServiceVehicle, preview: MapPreview, selectedRouteId = '') {
  if (!selectedRouteId) return true
  const index = previewVehicleIndex(preview)
  const selectedRoute = index.selectableRoutes.get(selectedRouteId)
  if (!selectedRoute || (selectedRoute.id !== selectedRouteId && selectedRoute.patternId !== selectedRouteId)) return false
  const serviceKey = serviceKeyForRoute(selectedRoute)
  if (vehicle.serviceKey !== serviceKey) return false
  const patternOnly = index.patternCounts.get(serviceKey) === 1 && (selectedRoute.serviceVariantCount ?? 1) > 1
  return !patternOnly || vehicle.routeFeatureId === selectedRoute.id
}

export function serviceVehicleCount(frame: ServiceVehicleFrame, route?: RouteMetric, preview?: MapPreview) {
  if (!route) return frame.vehicles.length
  const serviceKey = serviceKeyForRoute(route)
  let count = 0
  for (const vehicle of frame.vehicles) {
    if (preview ? serviceVehicleIsVisible(vehicle, preview, route.id) : vehicle.serviceKey === serviceKey) count++
  }
  return count
}
