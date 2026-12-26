import type { FeedSummary, MapPreview, RouteMetric, StopMetric, VigoProject } from '../domain'
import type { StopPairMetric } from '../domain'
import { routeServiceId, scopedRouteServiceKey } from '../routeServices'

export type GtfsRouteAnalysis = {
  schemaVersion: 'vigo.gtfs.route-analysis.v1'
  source: 'sqlite'
  representativeRouteId: string
  memberRouteIds: string[]
  serviceKey: string
  routes: RouteMetric[]
  stops: StopMetric[]
  stopPairs: StopPairMetric[]
  coverage: NonNullable<MapPreview['coverage']>
  /** Routes whose timetable was read for this date and holds no stops. */
  emptyRoutes?: { serviceDate: string; routeIds: string[] }
}

function localRouteServiceKey(route: RouteMetric) {
  return routeServiceId(route)
}

function replaceAnalyzedRouteGroup(source: RouteMetric[], analysis: GtfsRouteAnalysis) {
  const analysisKeys = new Set(analysis.routes.map(localRouteServiceKey))
  const next: RouteMetric[] = []
  let inserted = false
  for (const route of source) {
    if (!analysisKeys.has(localRouteServiceKey(route))) {
      next.push(route)
      continue
    }
    if (!inserted) {
      next.push(...analysis.routes)
      inserted = true
    }
  }
  if (!inserted) next.push(...analysis.routes)
  return next
}

/** Without this a route that publishes no stop times would be asked for again and again. */
function markEmptyRoutes(routes: RouteMetric[], { emptyRoutes }: GtfsRouteAnalysis): RouteMetric[] {
  if (!emptyRoutes?.routeIds.length) return routes
  const ids = new Set(emptyRoutes.routeIds)
  return routes.map((route) => ids.has(localRouteServiceKey(route))
    ? { ...route, analysisSource: 'empty', analysisServiceDate: emptyRoutes.serviceDate, scheduledTrips: [] } : route)
}

function mergeAnalyzedStops(source: StopMetric[], analyzed: StopMetric[]) {
  const merged = new Map(source.map((stop) => [stop.id, stop]))
  for (const stop of analyzed) {
    const existing = merged.get(stop.id)
    merged.set(stop.id, existing ? {
      ...existing,
      ...stop,
      routes: [...new Set([...existing.routes, ...stop.routes])],
      tripCount: Math.max(existing.tripCount, stop.tripCount),
      transferScore: Math.max(existing.transferScore, stop.transferScore),
    } : stop)
  }
  return [...merged.values()]
}

function mergeFeedAnalysis(feed: FeedSummary, analysis: GtfsRouteAnalysis): FeedSummary {
  const mapPreview = feed.mapPreview ?? { routes: feed.routeMetrics, stops: feed.stopMetrics, stopPairs: [] }
  const focusedAnalysis: GtfsRouteAnalysis = {
    ...analysis,
    routes: analysis.routes.map((route) => ({ ...route, analysisSource: 'focused' })),
  }
  const routes = markEmptyRoutes(replaceAnalyzedRouteGroup(mapPreview.routes, focusedAnalysis), analysis)
  const stops = mergeAnalyzedStops(mapPreview.stops, analysis.stops)
  const analysisKeys = new Set(focusedAnalysis.routes.map(localRouteServiceKey))
  const analyzedPatternIds = new Set([
    ...focusedAnalysis.routes.map((route) => route.id),
    ...mapPreview.routes.filter((route) => analysisKeys.has(localRouteServiceKey(route))).map((route) => route.id),
  ])
  const stopPairs = [
    ...(mapPreview.stopPairs ?? []).filter((pair) => !analyzedPatternIds.has(pair.patternId)),
    ...focusedAnalysis.stopPairs,
  ]
  return {
    ...feed,
    routeMetrics: markEmptyRoutes(replaceAnalyzedRouteGroup(feed.routeMetrics ?? [], focusedAnalysis), analysis),
    stopMetrics: mergeAnalyzedStops(feed.stopMetrics ?? [], analysis.stops),
    mapPreview: {
      ...mapPreview,
      routes,
      stops,
      stopPairs,
      coverage: mapPreview.coverage ? {
        ...mapPreview.coverage,
        stopsIndexed: Math.max(mapPreview.coverage.stopsIndexed, stops.length),
        stopPairsIndexed: Math.max(mapPreview.coverage.stopPairsIndexed, stopPairs.length),
      } : analysis.coverage,
    },
  }
}

export function mergeGtfsRouteAnalysis(project: VigoProject, feedId: string, analysis: GtfsRouteAnalysis): VigoProject {
  return {
    ...project,
    feeds: project.feeds.map((feed) => feed.id === feedId ? mergeFeedAnalysis(feed, analysis) : feed),
  }
}

const serviceVariantCounts = new WeakMap<RouteMetric[], Map<string, number>>()

/** Patterns of each service, counted once for a preview's list of routes. */
function serviceVariantCount(routes: RouteMetric[], key: string) {
  let counts = serviceVariantCounts.get(routes)
  if (!counts) {
    counts = new Map()
    for (const route of routes) {
      const service = scopedRouteServiceKey(route)
      counts.set(service, (counts.get(service) ?? 0) + 1)
    }
    serviceVariantCounts.set(routes, counts)
  }
  return counts.get(key) ?? 0
}

export function routeHasCompleteGtfsAnalysis(route: RouteMetric, preview: MapPreview, serviceDate = '') {
  if (serviceDate && route.analysisServiceDate !== serviceDate) return false
  if (route.analysisSource === 'empty') return true
  return route.analysisSource === 'focused'
    && Array.isArray(route.scheduledTrips)
    && route.stopIds.length >= 2
    && (route.coordinates?.length ?? 0) >= 2
    && (route.spanHours > 0 || (
      Number.isFinite(route.firstDepartureMinutes)
      && Number.isFinite(route.lastArrivalMinutes)
      && route.lastArrivalMinutes! >= route.firstDepartureMinutes!
    ))
    && route.serviceVariantCount === serviceVariantCount(preview.routes, scopedRouteServiceKey(route))
}
