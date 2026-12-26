import type { RoutingPlan } from '../routingModel'

/** A ride drawn from published GTFS shape vertices, in current or saved results. */
export function shapedRideGeometry(source: string | undefined): boolean {
  return source === 'gtfs_shape' || source === 'shape' || source === 'scenario_plan'
}

export function formatRoutingMinutes(minutes: number) {
  if (minutes > 0 && minutes < 1) return '<1m'
  const rounded = Math.max(0, Math.round(minutes))
  if (rounded < 60) return `${rounded}m`
  const hours = Math.floor(rounded / 60)
  const rest = rounded % 60
  return rest ? `${hours}h ${rest}m` : `${hours}h`
}

export function formatRoutingLegDuration(leg: RoutingPlan['legs'][number]) {
  if (leg.type === 'ride' && leg.sourceEqualTime === true && leg.durationMinutes === 0) {
    return 'same minute'
  }
  return formatRoutingMinutes(leg.durationMinutes)
}

/** The leg's published GTFS route colour as `#rrggbb`, when it has a valid one. */
export function routingLegColor(leg: RoutingPlan['legs'][number]) {
  return leg.type === 'ride' && /^#?[\da-f]{6}$/i.test(leg.routeColor ?? '') ? `#${leg.routeColor!.replace('#', '')}` : undefined
}

/** The WCAG relative luminance of a `#rrggbb` colour, or undefined for anything else. */
export function relativeLuminance(color: string) {
  const hex = /^#?([0-9a-f]{6})$/iu.exec(color.trim())?.[1]
  if (!hex) return undefined
  const [red, green, blue] = [0, 2, 4].map((offset) => Number.parseInt(hex.slice(offset, offset + 2), 16) / 255)
    .map((channel) => channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4)
  return 0.2126 * red + 0.7152 * green + 0.0722 * blue
}

/** Black or white text, whichever contrasts more with a route's own color:
    at least 4.58:1 on any color, above WCAG's 4.5:1 for small text. */
export function routingLegTextColor(color: string) {
  const luminance = relativeLuminance(color)
  if (luminance === undefined) return '#ffffff'
  // Black wins once (L + 0.05) / 0.05 exceeds 1.05 / (L + 0.05).
  return (luminance + 0.05) ** 2 > 1.05 * 0.05 ? '#000000' : '#ffffff'
}

export function formatBytes(bytes: number) {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B'
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let value = bytes
  let unitIndex = 0
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024
    unitIndex += 1
  }
  return `${value.toFixed(value >= 10 || unitIndex === 0 ? 0 : 1)} ${units[unitIndex]}`
}

export function isSameStationTransfer(leg: RoutingPlan['legs'][number]) {
  if (leg.type !== 'walk' || leg.walkSource !== 'transfer') return false
  if (leg.transferSource === 'parent_station_fallback') return true
  if (leg.fromStopId && leg.toStopId && leg.fromStopId === leg.toStopId) return true
  const fromName = leg.fromName.trim().toLocaleLowerCase()
  const toName = leg.toName.trim().toLocaleLowerCase()
  return Boolean(fromName && fromName === toName)
}

export function routingLegPrimaryLabel(leg: RoutingPlan['legs'][number]) {
  if (leg.type === 'ride') return leg.routeShortName || leg.routeId || 'Transit'
  if (leg.type === 'drive') return 'Drive'
  if (leg.type === 'bike') return 'Bike'
  if (['osm-dismount', 'osm-low-stress'].includes(leg.geometrySource ?? '')) return 'Walk bike'
  if (isSameStationTransfer(leg)) {
    if (leg.transferAction === 'same-route-change' && leg.connectingRouteShortName) {
      return `Change to another ${leg.connectingRouteShortName} at ${leg.toName}`
    }
    if (leg.transferAction === 'platform-change') return `Platform change at ${leg.toName}`
    return `Change at ${leg.toName}`
  }
  return leg.walkSource === 'osm' ? 'Walk' : leg.walkSource === 'transfer' ? 'Transfer' : 'Walk'
}

export function routingPlanRouteSequence(plan: RoutingPlan) {
  const rideLabels = plan.legs
    .filter((leg) => leg.type === 'ride')
    .map((leg) => leg.routeShortName || leg.routeId)
    .filter((label): label is string => Boolean(label))
    .filter((label, index, labels) => labels.indexOf(label) === index)
  if (rideLabels.length) return rideLabels.join(' -> ')
  // A drive can begin with a short walk to its road; name the drive itself.
  const streetLeg = plan.legs.find((leg) => leg.type === plan.travelMode) ?? plan.legs[0]
  return plan.travelMode === 'transit' ? 'No scheduled ride' : routingLegPrimaryLabel(streetLeg ?? {
    type: plan.travelMode === 'bike' ? 'bike' : plan.travelMode === 'drive' ? 'drive' : 'walk',
    fromName: plan.origin.label,
    toName: plan.destination.label,
    startMinutes: plan.departMinutes,
    endMinutes: plan.arriveMinutes ?? plan.departMinutes,
    durationMinutes: plan.durationMinutes,
    distanceKm: 0,
    stopCount: 0,
    coordinates: [],
  })
}

export function routingDataModeLabel(plan: RoutingPlan) {
  const mode = plan.diagnostics?.routingDataMode ?? plan.diagnostics?.routingDataProvenance?.mode
  return mode === 'scheduled' ? 'Scheduled' : mode === 'realtime' ? 'Realtime' : ''
}
