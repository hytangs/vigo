import type { CircleLayerSpecification, ExpressionSpecification, LayerSpecification, Map as MapLibreMap } from 'maplibre-gl'
import { relativeLuminance } from '../app/presentation'

/** The layers a vehicle is clicked in, topmost first. */
export const vehicleHitLayerIds = ['vigo-vehicle-headings', 'vigo-vehicle-fronts', 'vigo-vehicles']

/** What a vehicle is drawn as, from its route's GTFS type. */
export type VehicleMode = 'bus' | 'rail' | 'ferry' | 'unknown'
export function vehicleMode(routeType: number | undefined): VehicleMode {
  if (routeType === undefined) return 'unknown'
  if ([3, 11].includes(routeType) || (routeType >= 200 && routeType < 300) || (routeType >= 700 && routeType < 900)) return 'bus'
  if ([0, 1, 2, 5, 7, 12].includes(routeType) || (routeType >= 100 && routeType < 200) || (routeType >= 400 && routeType < 700) || (routeType >= 900 && routeType < 1000)) return 'rail'
  if (routeType === 4 || (routeType >= 1000 && routeType < 1100) || routeType === 1200) return 'ferry'
  return 'unknown'
}

const zoom = (...stops: unknown[]) => ['interpolate', ['linear'], ['zoom'], ...stops] as unknown as ExpressionSpecification
const flagged = (...levels: string[]) => ['any',
  ['in', ['get', 'delaySeverity'], ['literal', levels]],
  ['in', ['get', 'gapSeverity'], ['literal', levels]]] as unknown as ExpressionSpecification
const problem = flagged('warning', 'critical')
const onSelectedRoute = ['==', ['get', 'selectedRoute'], true] as ExpressionSpecification
/** The line that joins two bunched vehicles shares their source and is no vehicle. */
const isVehicle = ['!', ['has', 'pair']] as ExpressionSpecification
/** A vehicle whose route is unknown is neutral, never a colour that reads as a state. */
export const unknownRouteColor = '#8b95a3'
const routeColor = ['coalesce', ['get', 'routeColor'], unknownRouteColor] as ExpressionSpecification

// Zoomed out, every vehicle is a plain dot: a City of discs, arrows and rings
// reads as noise. Between these zooms dots grow into discs and glyphs appear.
const dotsUntil = 10.4
const discsFrom = 11.2

/** A vehicle that is not reporting now may no longer be where it last said. */
const vehicleOpacity = ['case', ['==', ['get', 'stale'], true], 0.4, problem, 1, 0.78] as ExpressionSpecification

const marker: CircleLayerSpecification = {
  id: 'vigo-vehicles',
  type: 'circle',
  source: 'vigo-service-vehicles',
  filter: isVehicle,
  paint: {
    'circle-color': zoom(
      dotsUntil, ['case', flagged('critical'), '#dc2626', flagged('warning'), '#d97706', routeColor],
      discsFrom, routeColor),
    // Vehicles in normal service stay small at City scale, so problems read first.
    'circle-radius': zoom(
      5, ['case', onSelectedRoute, 3.6, problem, 2.6, 1.5],
      dotsUntil, ['case', onSelectedRoute, 4.6, problem, 3.4, 2.3],
      discsFrom, ['case', onSelectedRoute, 5.9, 5.2],
      13, 6.5, 16, 8.5),
    'circle-opacity': vehicleOpacity,
    'circle-stroke-opacity': vehicleOpacity,
    'circle-pitch-alignment': 'map',
    'circle-pitch-scale': 'viewport',
  },
}

/**
 * A disc's edge. An agency's colour is drawn as published; where it has less
 * than 3:1 contrast with the map beneath (WCAG 2.2, 1.4.11), an edge in the
 * opposite tone carries its shape.
 */
function markerEdge(ground: string): NonNullable<CircleLayerSpecification['paint']> {
  const beneath = (relativeLuminance(ground) ?? 1) + 0.05
  const own = ['+', ['number', ['get', 'luminance'], 0.5], 0.05]
  const lost = ['all', ['<', own, beneath * 3], ['>', own, beneath / 3]]
  return {
    'circle-stroke-color': ['case',
      flagged('critical'), '#dc2626',
      flagged('warning'), '#d97706',
      lost, beneath < 0.22 ? '#d5dde6' : '#02060a',
      onSelectedRoute, '#ffffff',
      'rgba(4, 7, 12, 0.55)'] as unknown as ExpressionSpecification,
    'circle-stroke-width': zoom(
      5, ['case', onSelectedRoute, 1, problem, 0.5, lost, 0.5, 0],
      dotsUntil, ['case', onSelectedRoute, 1.2, problem, 0.75, lost, 0.75, 0],
      discsFrom, ['case', problem, 2, onSelectedRoute, 1.5, 1],
      13, ['case', problem, 2, 1.5]),
  }
}

type Pen = CanvasRenderingContext2D
/** What stands inside a disc: white with a dark edge, so it shows on any route colour. */
function glyph(draw: (pen: Pen) => void) {
  const size = 48
  const canvas = document.createElement('canvas')
  canvas.width = canvas.height = size
  const pen = canvas.getContext('2d')!
  pen.lineJoin = pen.lineCap = 'round'
  pen.fillStyle = '#ffffff'
  draw(pen)
  return pen.getImageData(0, 0, size, size)
}

function edged(pen: Pen) {
  pen.strokeStyle = '#152632'
  pen.lineWidth = 1.5
  pen.stroke()
  pen.fill()
}

/** Rails beneath a train, water beneath a ferry. */
function drawGround(pen: Pen, mode: VehicleMode, top: number) {
  if (mode !== 'rail' && mode !== 'ferry') return
  pen.beginPath()
  if (mode === 'rail') {
    pen.moveTo(19, top); pen.lineTo(16, top + 6)
    pen.moveTo(29, top); pen.lineTo(32, top + 6)
  } else {
    pen.moveTo(12, top + 2)
    pen.quadraticCurveTo(18, top + 8, 24, top + 2)
    pen.quadraticCurveTo(30, top + 8, 36, top + 2)
  }
  pen.lineWidth = 3.5
  pen.strokeStyle = '#ffffff'
  pen.stroke()
}

/** An arrow pointing north; the layer turns it to the heading. */
const headingGlyph = (mode: VehicleMode) => glyph((pen) => {
  pen.beginPath()
  pen.moveTo(24, 12); pen.lineTo(33, 33); pen.lineTo(24, 28); pen.lineTo(15, 33)
  pen.closePath()
  edged(pen)
  drawGround(pen, mode, 34)
})

/** The vehicle from the front, for an unknown heading; a dot when its kind is unknown too. */
const frontGlyph = (mode: VehicleMode) => glyph((pen) => {
  pen.beginPath()
  if (mode === 'unknown') pen.arc(24, 24, 6, 0, 2 * Math.PI)
  else pen.roundRect(16, 14, 16, 18, 4)
  edged(pen)
  if (mode === 'unknown') return
  if (mode === 'bus') {
    pen.fillRect(17.5, 31, 3.5, 4)
    pen.fillRect(27, 31, 3.5, 4)
  }
  drawGround(pen, mode, 32)
  // The windscreen and lamps are the route colour showing through.
  pen.globalCompositeOperation = 'destination-out'
  pen.beginPath()
  pen.roundRect(18.5, 17, 11, 7, 1.5)
  pen.arc(20, 28, 1.5, 0, 2 * Math.PI)
  pen.arc(28, 28, 1.5, 0, 2 * Math.PI)
  pen.fill()
})

const modes: VehicleMode[] = ['bus', 'rail', 'ferry', 'unknown']
const glyphs = (headed: boolean): LayerSpecification => ({
  id: headed ? 'vigo-vehicle-headings' : 'vigo-vehicle-fronts',
  type: 'symbol',
  source: 'vigo-service-vehicles',
  minzoom: dotsUntil,
  filter: ['all', isVehicle, [headed ? '==' : '!=', ['get', 'hasBearing'], true]] as ExpressionSpecification,
  layout: {
    'icon-image': ['concat', headed ? 'vigo-vehicle-heading-' : 'vigo-vehicle-front-', ['coalesce', ['get', 'mode'], 'unknown']] as ExpressionSpecification,
    'icon-size': zoom(dotsUntil, 0.5, discsFrom, 0.58, 13, 0.8, 16, 1),
    // A heading turns with the map; a vehicle without one stays upright.
    ...(headed
      ? { 'icon-rotate': ['get', 'bearing'] as ExpressionSpecification, 'icon-rotation-alignment': 'map' as const }
      : { 'icon-rotation-alignment': 'viewport' as const }),
    'icon-pitch-alignment': 'map',
    'icon-allow-overlap': true,
    'icon-ignore-placement': true,
  },
  paint: { 'icon-opacity': zoom(dotsUntil, 0, discsFrom, 1) },
})

const grounds = new WeakMap<MapLibreMap, string>()

/** Every vehicle: a dot when zoomed out, closer a disc in its route's colour under its glyph. */
export function ensureVehicleMarkers(map: MapLibreMap) {
  for (const mode of modes) for (const [kind, draw] of [['heading', headingGlyph], ['front', frontGlyph]] as const) {
    const id = `vigo-vehicle-${kind}-${mode}`
    if (!map.hasImage(id)) map.addImage(id, draw(mode), { pixelRatio: 2 })
  }
  if (!map.getLayer(marker.id)) map.addLayer({ ...marker, paint: { ...marker.paint, ...markerEdge(grounds.get(map) ?? '#eceef1') } })
  for (const layer of [glyphs(true), glyphs(false)]) if (!map.getLayer(layer.id)) map.addLayer(layer)
}

/** Edges the vehicles for the colour of the map now beneath them. */
export function setVehicleGround(map: MapLibreMap, ground: string) {
  if (grounds.get(map) === ground) return
  grounds.set(map, ground)
  if (!map.getLayer(marker.id)) return
  for (const [name, value] of Object.entries(markerEdge(ground))) {
    map.setPaintProperty(marker.id, name as Parameters<MapLibreMap['setPaintProperty']>[1], value)
  }
}
