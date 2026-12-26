import type { LngLat } from '../domain'
import type { ReachResult, ScenarioRaster, ScenarioSurface } from '../reach'
import type { RoutingPoint } from '../routingModel'

export type ReachPointSample = { status: 'sampled'; minutes: number; estimatedBlock?: boolean } | { status: 'outside' | 'unsampled' }

export function reachPointSample(result: ReachResult, coordinate: LngLat, surface: ScenarioSurface): ReachPointSample {
  const { raster, mapTimes } = result.surface
  const sample = sampleRaster(raster, raster[surface], coordinate)
  if (sample.status === 'sampled' || !mapTimes) return sample
  // The map shades the land beside streets, and streets beyond the raster.
  const shaded = mapTimes[surface]
  const code = sampleRaster({ ...shaded, scale: 1 }, shaded.values, coordinate)
  if (code.status !== 'sampled') return code
  return { status: 'sampled', minutes: (code.minutes & ~shaded.offStreetBit) / shaded.scale, ...(code.minutes & shaded.offStreetBit ? { estimatedBlock: true } : {}) }
}

function sampleRaster(raster: Pick<ScenarioRaster, 'bounds' | 'width' | 'height' | 'scale' | 'nodata'>, encoded: string, coordinate: LngLat): ReachPointSample {
  const [west, south, east, north] = raster.bounds
  const [lon, lat] = coordinate
  if (!Number.isFinite(lon) || !Number.isFinite(lat)) return { status: 'unsampled' }
  if (lon < west || lon > east || lat < south || lat > north) return { status: 'outside' }
  if (!(east > west && north > south && raster.width > 0 && raster.height > 0 && raster.scale > 0)) return { status: 'unsampled' }
  const x = Math.min(raster.width - 1, Math.floor((lon - west) / (east - west) * raster.width))
  const y = Math.min(raster.height - 1, Math.floor((north - lat) / (north - south) * raster.height))
  // Decode only the two bytes for this cell, never another full raster copy.
  const byte = 2 * (y * raster.width + x), block = Math.floor(byte / 3), offset = byte % 3
  const bytes = atob(encoded.slice(block * 4, (block + 2) * 4))
  if (bytes.length < offset + 2) return { status: 'unsampled' }
  const value = bytes.charCodeAt(offset) | (bytes.charCodeAt(offset + 1) << 8)
  return value === raster.nodata ? { status: 'unsampled' } : { status: 'sampled', minutes: value / raster.scale }
}

export type ReachInspectionSource = { id: string; label: string; result: ReachResult; feedId?: string }

export function reachInspectionSources(result: ReachResult | null): ReachInspectionSource[] {
  return result ? [{ id: result.request.baselineIdentity, label: { transit: 'Scheduled service', walk: 'Walking', drive: 'Driving', bike: 'Bicycle' }[result.request.mode ?? 'transit'], result }] : []
}

export function reachHasServiceChanges(result: ReachResult) {
  const scenario = result.request.scenario
  return Boolean(scenario.serviceCount || scenario.flexZoneCount || scenario.excludedRouteCount || scenario.excludedTripCount || scenario.excludedPatternCount)
}

/**
 * The journey that explains a clicked point: from the Reach origin to it, or
 * for arrive-by from it to the Reach destination by the same deadline.
 */
export function reachPointRouteRequest(source: ReachInspectionSource, point: RoutingPoint, fallbackFeedId: string) {
  const request = source.result.request
  const arriveBy = request.timePreference === 'arrive'
  return {
    ...(request.feedIds?.length ? { feedIds: request.feedIds } : { feedId: source.feedId ?? fallbackFeedId }),
    ...(arriveBy ? { origin: point, destination: request.destination } : { origin: request.origin, destination: point }),
    mode: request.mode ?? 'transit', ...(request.mode === 'bike' ? {bike:request.bike} : {}), routingDataMode: 'scheduled', timePreference: arriveBy ? 'arrive' : 'depart',
    departMinutes: request.departMinutes, ...(arriveBy ? { arriveMinutes: request.departMinutes } : {}),
    serviceDate: request.serviceDate, serviceDay: request.serviceDay,
    maxWalkKm: request.maxWalkKm, maxTransfers: request.maxTransfers,
    ...(request.mode === 'bike' ? {maxStreetKm:750,walkSpeedKph:request.walkSpeedKph} : {}),
    // A point past the budget still says how far past it lies.
    ...(request.mode === 'walk' ? {maxStreetKm:50,walkSpeedKph:request.walkSpeedKph} : {}),
    allowServiceDateFallback: false, objective: 'earliest_arrival', departureWindowMinutes: 0,
    // Inspect destinations under the map's walking limit, including direct walks.
    allowLongWalk: false, requireTransitRide: false,
    // Point routing's transfer graph uses the City's prepared walking speed.
    // Do not submit an unsupported speed or silently ignore a scenario overlay.
  }
}

/** Read the stored distribution at the pin; never substitute a single-time journey. */
export function reachPointDistribution(result: ReachResult, coordinate: LngLat, surface: ScenarioSurface) {
  const distribution = result.distributions?.[surface]
  if (!distribution || !('width' in distribution.layout)) return null
  const { bounds: [west, south, east, north], width, height } = distribution.layout
  const [lon, lat] = coordinate
  if (![lon, lat].every(Number.isFinite) || lon < west || lon > east || lat < south || lat > north) return null
  const x = Math.min(width - 1, Math.floor((lon - west) / (east - west) * width))
  const y = Math.min(height - 1, Math.floor((north - lat) / (north - south) * height))
  const index = y * width + x
  return { percentiles: distribution.percentiles, seconds: distribution.durationsSeconds.map(values => values[index]),
    reachableSamples: distribution.reachableSamples[index], sampleCount: distribution.sampling.sampleCount }
}
