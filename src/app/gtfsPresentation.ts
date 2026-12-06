import type { RouteMetric, StopMetric } from '../domain'
import { scheduledTripSpan } from '../scheduledVehicles'

export function gtfsDirectionLabel(directionId?: string) {
  return directionId === undefined || directionId.trim() === '' ? 'Direction not provided' : `Direction ${directionId}`
}

export function orderedGtfsPatterns(routes: RouteMetric[]) {
  return [...routes].sort((left, right) => (
    (left.patternRank ?? Number.MAX_SAFE_INTEGER) - (right.patternRank ?? Number.MAX_SAFE_INTEGER)
    || right.tripCount - left.tripCount
    || left.id.localeCompare(right.id, undefined, { numeric: true })
  ))
}

export function gtfsPatternStops(route: RouteMetric, stops: StopMetric[] | Map<string, StopMetric>) {
  const byId = stops instanceof Map ? stops : new Map(stops.map((stop) => [stop.id, stop]))
  // Preserve repeated stops: a loop may visit the same stop more than once.
  return route.stopIds.map((id, index) => ({
    id,
    order: index + 1,
    name: byId.get(id)?.name || id,
    platform: byId.get(id)?.platformCode,
  }))
}

export function gtfsServiceClock(minutes: number) {
  const rounded = Math.max(0, Math.round(minutes))
  return `${String(Math.floor(rounded / 60)).padStart(2, '0')}:${String(rounded % 60).padStart(2, '0')}`
}

export function gtfsPatternTimetable(route: RouteMetric) {
  const dated = Boolean(route.analysisServiceDate && Array.isArray(route.scheduledTrips))
  let first = Infinity, last = -Infinity, tripCount = 0, frequencyBased = false
  if (dated) {
    for (const trip of route.scheduledTrips!) {
      const span = scheduledTripSpan(trip)
      if (Number.isFinite(span.start)) first = Math.min(first, span.start)
      if (Number.isFinite(span.end)) last = Math.max(last, span.end)
      tripCount += span.departures
      if (trip.frequencyWindows?.length) frequencyBased = true
    }
  }
  const start = dated ? first : route.firstDepartureMinutes
  const end = dated ? last : route.lastArrivalMinutes
  const startMinutes = Number.isFinite(start) ? start : undefined
  const endMinutes = Number.isFinite(end) ? end : undefined
  return {
    dated,
    tripCount: dated ? tripCount : route.tripCount,
    frequencyBased,
    startMinutes,
    endMinutes,
    spanLabel: startMinutes !== undefined && endMinutes !== undefined
      ? `${gtfsServiceClock(startMinutes)}–${gtfsServiceClock(endMinutes)}`
      : dated && !route.scheduledTrips!.length ? 'No trips on this date' : 'Times unavailable',
  }
}
