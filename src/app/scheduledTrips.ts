import type { LngLat, RouteMetric, ScheduledStop, ScheduledTrip } from '../domain'
import type { GtfsRouteAnalysis } from './gtfsAnalysis'

/** A trip as the route analysis API sends it, with one object per stop time. */
type SentTrip = Omit<ScheduledTrip, 'stops' | 'times'> & {
  stopTimes: Array<ScheduledStop & { arrivalMinutes?: number; departureMinutes?: number }>
}
export type SentRouteAnalysis = Omit<GtfsRouteAnalysis, 'routes'> & {
  routes: Array<Omit<RouteMetric, 'scheduledTrips'> & { scheduledTrips?: SentTrip[] }>
}

function sameStops(stops: ScheduledStop[], sent: ScheduledStop[]) {
  return stops.length === sent.length && stops.every((stop, index) => {
    const other = sent[index]
    return stop.stopId === other.stopId && stop.sequence === other.sequence && stop.progress === other.progress
      && stop.shapeIndex === other.shapeIndex && stop.shapeDistanceKm === other.shapeDistanceKm
  })
}

function compactTrips(sent: SentTrip[]): ScheduledTrip[] {
  // Trips of a pattern almost always call at the same stops, so their lists are few.
  const lists: ScheduledStop[][] = []
  return sent.map(({ stopTimes, ...trip }) => {
    let stops = lists.find((list) => sameStops(list, stopTimes))
    if (!stops) {
      stops = stopTimes.map(({ arrivalMinutes: _arrival, departureMinutes: _departure, ...stop }) => stop)
      lists.push(stops)
    }
    return {
      ...trip,
      stops,
      times: stopTimes.flatMap(({ arrivalMinutes, departureMinutes }) => (
        [arrivalMinutes ?? departureMinutes ?? null, departureMinutes ?? arrivalMinutes ?? null]
      )),
    }
  })
}

function samePath(left: LngLat[] | undefined, right: LngLat[] | undefined) {
  return left === right || Boolean(left && right && left.length === right.length
    && left.every(([lon, lat], index) => lon === right[index][0] && lat === right[index][1]))
}

/**
 * Keep an analysis in the form the page needs. A City's day has hundreds of
 * thousands of stop times, so each trip holds its times as plain numbers beside
 * a stop list its trips share. Patterns drawn along one shape share its points.
 */
export function compactRouteAnalysis(analysis: SentRouteAnalysis, serviceDate = ''): GtfsRouteAnalysis {
  const paths: Array<LngLat[] | undefined> = []
  return {
    ...analysis,
    routes: analysis.routes.map(({ scheduledTrips, ...route }) => {
      const known = paths.find((path) => samePath(path, route.coordinates))
      if (!known) paths.push(route.coordinates)
      return {
        ...route,
        coordinates: known ?? route.coordinates,
        ...(scheduledTrips ? { scheduledTrips: compactTrips(scheduledTrips) } : {}),
      }
    }),
    stopPairs: analysis.stopPairs.map(({ id, patternId, fromStopId, toStopId, sequence, medianRuntimeMinutes }) => (
      { id, patternId, fromStopId, toStopId, sequence, medianRuntimeMinutes }
    )),
    ...(analysis.routes.length ? {} : { emptyRoutes: { serviceDate, routeIds: analysis.memberRouteIds } }),
  }
}

export const arrivalMinutes = (trip: ScheduledTrip, index: number) => trip.times[index * 2] ?? null
export const departureMinutes = (trip: ScheduledTrip, index: number) => trip.times[index * 2 + 1] ?? null
