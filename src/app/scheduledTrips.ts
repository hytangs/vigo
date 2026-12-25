import type { LngLat, RouteMetric, ScheduledStop, ScheduledTrip } from '../domain'
import type { GtfsRouteAnalysis } from './gtfsAnalysis'

type FrequencyWindows = NonNullable<ScheduledTrip['frequencyWindows']>
/** Identifier, service, first departure and last arrival, sequences, clocks, headways. */
type SentTrip = [string, number, number, number, number, number, FrequencyWindows?]
type SentSchedule = {
  services: string[]
  /** Share of the line's length at each stop of the pattern. */
  progress: number[]
  sequences: number[][]
  /** Arrival and departure at each stop, in seconds after the first departure. */
  clocks: number[][]
  trips: SentTrip[]
}

/** A route analysis in the compact form of the API; see `gtfs-analysis-store.mjs`. */
export type SentRouteAnalysis = Omit<GtfsRouteAnalysis, 'routes'> & {
  /** Each line's points as a scale and whole steps, or a zero and plain degrees. */
  lines: Record<string, number[]>
  routes: Array<Omit<RouteMetric, 'scheduledTrips'> & { line?: string; pairMinutes?: number[]; schedule?: SentSchedule }>
}

function lineCoordinates([scale, ...steps]: number[]): LngLat[] {
  const coordinates: LngLat[] = []
  let lon = 0, lat = 0
  for (let index = 0; index < steps.length; index += 2) {
    if (!scale) { coordinates.push([steps[index], steps[index + 1]]); continue }
    lon += steps[index]
    lat += steps[index + 1]
    coordinates.push([lon / scale, lat / scale])
  }
  return coordinates
}

function scheduledTrips({ services, progress, sequences, clocks, trips }: SentSchedule, route: Omit<RouteMetric, 'scheduledTrips'>): ScheduledTrip[] {
  const { id, routeId = id, patternId = id, directionId, stopIds } = route
  // A trip whose published calls are disconnected has no stop times to show.
  const stops: ScheduledStop[][] = sequences.map((list) => list.map((sequence, index) => (
    { stopId: stopIds[index], sequence, progress: progress[index] }
  )))
  return trips.map(([tripId, service, first, last, sequence, clock, frequencyWindows]) => ({
    tripId,
    serviceId: services[service],
    routeId,
    patternId,
    directionId,
    firstDepartureMinutes: first / 60,
    lastArrivalMinutes: last / 60,
    ...(frequencyWindows ? { frequencyWindows } : {}),
    stops: stops[sequence],
    times: clocks[clock],
  }))
}

/**
 * Open an analysis as the page reads it. A City's day has hundreds of thousands
 * of stop times, so trips keep sharing their stop lists and clocks, and
 * patterns drawn along one line share its points.
 */
export function openRouteAnalysis({ lines, ...analysis }: SentRouteAnalysis, serviceDate = ''): GtfsRouteAnalysis {
  const paths = Object.fromEntries(Object.entries(lines).map(([id, steps]) => [id, lineCoordinates(steps)]))
  const stopPairs = [...analysis.stopPairs]
  const routes = analysis.routes.map(({ line, pairMinutes, schedule, ...route }) => {
    pairMinutes?.forEach((medianRuntimeMinutes, index) => stopPairs.push({
      id: `${route.id}--segment-${index + 1}`, patternId: route.id,
      fromStopId: route.stopIds[index], toStopId: route.stopIds[index + 1], sequence: index + 1, medianRuntimeMinutes,
    }))
    return {
      ...route,
      ...(line === undefined ? {} : { coordinates: paths[line] }),
      ...(schedule ? { scheduledTrips: scheduledTrips(schedule, route) } : {}),
    }
  })
  return {
    ...analysis,
    routes,
    stopPairs,
    ...(routes.length ? {} : { emptyRoutes: { serviceDate, routeIds: analysis.memberRouteIds } }),
  }
}

const minutesAt = ({ firstDepartureMinutes, times }: ScheduledTrip, position: number) => (
  position < times.length ? (Math.round(firstDepartureMinutes * 60) + times[position]) / 60 : null
)
export const arrivalMinutes = (trip: ScheduledTrip, index: number) => minutesAt(trip, index * 2)
export const departureMinutes = (trip: ScheduledTrip, index: number) => minutesAt(trip, index * 2 + 1)
