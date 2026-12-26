import type { LayerSpecification, Map as MapLibreMap } from 'maplibre-gl'
import type { FeatureCollection } from './featureGeometry'
import { restoreLayers } from './gpuLayer'
import { createVehicleShapes, inkOn, unknownRouteColor, vehicleShapesLayerId, type VehicleShapes } from './vehicleShapes'

export { unknownRouteColor }

/** The unseen points a click finds; the shapes are drawn at the same places. */
export const vehiclePickLayerId = 'vigo-vehicles'
const words = { 'text-size': 11, 'text-allow-overlap': false } as const
const layers: LayerSpecification[] = [
  {
    id: vehiclePickLayerId,
    type: 'circle',
    source: 'vigo-service-vehicles',
    // The line that joins two bunched vehicles shares their source and is no vehicle.
    filter: ['!', ['has', 'pair']],
    paint: { 'circle-opacity': 0, 'circle-radius': 7 },
  },
  {
    // What is wrong with it.
    id: 'vigo-vehicle-indicator-label',
    type: 'symbol',
    source: 'vigo-service-vehicles',
    minzoom: 12,
    filter: ['all', ['has', 'indicatorLabel'], ['!=', ['get', 'indicatorLabel'], '']],
    layout: { ...words, 'text-field': ['get', 'indicatorLabel'], 'text-offset': [0, -1], 'text-anchor': 'bottom' },
  },
  {
    // The route is already chosen, so each vehicle goes by its own number.
    // A place in the timetable has none, only the route's name to repeat.
    id: 'vigo-vehicle-labels',
    type: 'symbol',
    source: 'vigo-service-vehicles',
    minzoom: 12.8,
    filter: ['all', ['==', ['get', 'selectedRoute'], true], ['!=', ['get', 'label'], ['get', 'routeShortName']]],
    layout: { ...words, 'text-field': ['get', 'label'], 'text-offset': [0, 0.9], 'text-anchor': 'top', 'text-padding': 5 },
  },
]
const labelLayerIds = layers.filter(layer => layer.type === 'symbol').map(layer => layer.id)
/** Every layer a vehicle takes, bottom to top. */
export const vehicleMarkerLayerIds = [vehiclePickLayerId, vehicleShapesLayerId, ...labelLayerIds]

const grounds = new WeakMap<MapLibreMap, string>()
const groundOf = (map: MapLibreMap) => grounds.get(map) ?? '#eceef1'
const drawn = new WeakMap<MapLibreMap, VehicleShapes>()

function shapesOf(map: MapLibreMap) {
  let shapes = drawn.get(map)
  if (!shapes) {
    drawn.set(map, shapes = createVehicleShapes(groundOf(map)))
    restoreLayers(map, ensureVehicleMarkers)
  }
  return shapes
}

/** Words in the ground's opposite tone, edged in the ground. */
function inkWords(map: MapLibreMap, id: string) {
  map.setPaintProperty(id, 'text-color', inkOn(groundOf(map)))
  map.setPaintProperty(id, 'text-halo-color', groundOf(map))
  map.setPaintProperty(id, 'text-halo-width', 1.75)
}

/** Every vehicle: a dot when zoomed out, closer a circle with a mark where it heads. */
export function ensureVehicleMarkers(map: MapLibreMap) {
  for (const layer of layers) {
    if (!map.getLayer(layer.id)) {
      map.addLayer(layer)
      if (layer.type === 'symbol') inkWords(map, layer.id)
    }
    if (layer.id === vehiclePickLayerId && !map.getLayer(vehicleShapesLayerId)) {
      map.addLayer(shapesOf(map).layer, map.getLayer(labelLayerIds[0]) ? labelLayerIds[0] : undefined)
    }
  }
}

/** Draws these vehicles from now on. */
export function drawVehicles(map: MapLibreMap, vehicles: FeatureCollection) {
  shapesOf(map).set(vehicles.features)
}

/** Draws the vehicles and their words for the colour of the map now beneath them. */
export function setVehicleGround(map: MapLibreMap, ground: string) {
  if (grounds.get(map) === ground) return
  grounds.set(map, ground)
  drawn.get(map)?.repaint(ground)
  for (const id of labelLayerIds) if (map.getLayer(id)) inkWords(map, id)
}
