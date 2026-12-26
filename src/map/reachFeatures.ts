import type { Geometry } from 'geojson'
import { emptyCollection, type FeatureCollection } from './featureGeometry'

import type { LngLat } from '../domain'
import {
  reachBandColor,
  reachDisplayedBands,
  type ReachResult,
  type ScenarioStopDraft,
  type ScenarioView,
} from '../reach'

/**
 * The change being edited: its stops (or a zone's corners) as draggable
 * points, and its path or outline. A zone also carries its filled area;
 * `fresh` marks a new line, whose stops all share the change's color.
 */
export function scenarioSketchFeatures(
  stops: ScenarioStopDraft[],
  geometry: LngLat[] = [],
  { zone = false, fresh = false, color = '#cde67c' }: { zone?: boolean; fresh?: boolean; color?: string } = {},
): FeatureCollection {
  const features: FeatureCollection['features'] = stops.map((stop, index) => ({
    type: 'Feature',
    id: stop.id,
    properties: {
      id: stop.id,
      label: stop.label,
      sequenceLabel: String(index + 1),
      stopNumber: index + 1,
      index,
      kind: 'stop',
      source: stop.source,
      // A new line's stops and a zone's corners have no published original.
      editStatus: zone || fresh ? 'new' : stop.editStatus ?? 'baseline',
      color,
    },
    geometry: { type: 'Point', coordinates: stop.coordinate },
  }))
  if (stops.length >= 2) {
    features.unshift({
      type: 'Feature',
      id: 'scenario-sketch-line',
      properties: { id: 'scenario-sketch-line', kind: 'line', color },
      geometry: { type: 'LineString', coordinates: geometry.length >= 2 ? geometry : stops.map((stop) => stop.coordinate) },
    })
  }
  if (zone && geometry.length >= 4) {
    features.unshift({
      type: 'Feature',
      id: 'scenario-sketch-zone',
      properties: { id: 'scenario-sketch-zone', kind: 'zone', color },
      geometry: { type: 'Polygon', coordinates: [geometry] },
    })
  }
  return { type: 'FeatureCollection', features }
}

export function scenarioContourFeatures(
  analysis: ReachResult | null | undefined,
  view: ScenarioView,
  cutoffMinutes: number,
): FeatureCollection {
  if (!analysis) return emptyCollection
  if (view !== 'comparison') {
    const color = reachBandColor(analysis, cutoffMinutes)
    return {
      type: 'FeatureCollection',
      features: analysis.surface.contours[view].features
        .filter((feature) => Number(feature.properties?.cutoffMinutes) === cutoffMinutes)
        .map((feature) => ({ ...feature, properties: { ...feature.properties, color } })),
    }
  }
  return {
    type: 'FeatureCollection',
    features: (['baseline', 'scenario'] as const).flatMap((surface) => (
      analysis.surface.contours[surface].features.filter((feature) => (
        Number(feature.properties?.cutoffMinutes) === cutoffMinutes
      ))
    )),
  }
}

type AreaRing = LngLat[]
type AreaPolygon = AreaRing[]

function areaPolygons(geometry: Geometry | undefined): AreaPolygon[] {
  if (geometry?.type === 'Polygon') return [geometry.coordinates as AreaPolygon]
  if (geometry?.type === 'MultiPolygon') return geometry.coordinates as AreaPolygon[]
  return []
}

const mercatorX = (lng: number) => (lng + 180) / 360
const mercatorY = (lat: number) => (1 - Math.log(Math.tan(Math.PI / 4 + lat * Math.PI / 360)) / Math.PI) / 2
const mercatorLat = (y: number) => Math.atan(Math.sinh(Math.PI * (1 - 2 * y))) * 180 / Math.PI

export type ReachBandImage = {
  canvas: HTMLCanvasElement
  /** Top-left, top-right, bottom-right, bottom-left corners for a MapLibre canvas source. */
  coordinates: [LngLat, LngLat, LngLat, LngLat]
}

/**
 * Paints nested travel-time bands into one image, nearest band last, so each
 * place shows exactly one band colour. Rasterizing avoids triangulating rings
 * from different cutoffs, which can touch along water and unreachable cells.
 */
export function reachBandImage(
  analysis: ReachResult | null | undefined,
  view: ScenarioView,
  cutoffMinutes: number,
  // About 6.5 MB of canvas: crisp at City zoom without holding a 10 MB bitmap.
  longestSidePx = 1280,
): ReachBandImage | null {
  if (!analysis?.surface.areas || view === 'comparison' || typeof document === 'undefined') return null
  const bands = reachDisplayedBands(analysis, cutoffMinutes)
  const features = analysis.surface.areas[view].features
  // Every band is as strong as the next, so each one matches its legend colour.
  const layers = bands.map((band) => ({
    color: reachBandColor(analysis, band),
    polygons: areaPolygons(features.find((feature) => Number(feature.properties?.cutoffMinutes) === band)?.geometry),
  })).filter((layer) => layer.polygons.length)
  if (!layers.length) return null
  let [west, north, east, south] = [Infinity, Infinity, -Infinity, -Infinity]
  for (const ring of layers.at(-1)!.polygons.map(([exterior]) => exterior)) {
    for (const [lng, lat] of ring) {
      const x = mercatorX(lng)
      const y = mercatorY(lat)
      west = Math.min(west, x); east = Math.max(east, x)
      north = Math.min(north, y); south = Math.max(south, y)
    }
  }
  const spanX = east - west
  const spanY = south - north
  if (!(spanX > 0 && spanY > 0)) return null
  const scale = longestSidePx / Math.max(spanX, spanY)
  const canvas = document.createElement('canvas')
  canvas.width = Math.max(1, Math.ceil(spanX * scale))
  canvas.height = Math.max(1, Math.ceil(spanY * scale))
  const context = canvas.getContext('2d')
  if (!context) return null
  for (const layer of [...layers].reverse()) {
    context.fillStyle = layer.color
    context.beginPath()
    for (const polygon of layer.polygons) {
      for (const ring of polygon) {
        ring.forEach(([lng, lat], index) => {
          const x = (mercatorX(lng) - west) * scale
          const y = (mercatorY(lat) - north) * scale
          if (index) context.lineTo(x, y)
          else context.moveTo(x, y)
        })
        context.closePath()
      }
    }
    context.fill('evenodd')
  }
  const left = west * 360 - 180
  const right = east * 360 - 180
  const top = mercatorLat(north)
  const bottom = mercatorLat(south)
  return { canvas, coordinates: [[left, top], [right, top], [right, bottom], [left, bottom]] }
}

export function scenarioAreaFeatures(
  analysis: ReachResult | null | undefined,
  view: ScenarioView,
  cutoffMinutes: number,
): FeatureCollection {
  // Single-surface views are painted as time bands by reachBandImage.
  if (!analysis?.surface.areas || view !== 'comparison') return emptyCollection
  const surfaces = ['baseline', 'scenario'] as const
  return {
    type: 'FeatureCollection',
    features: surfaces.flatMap((surface) => (
      analysis.surface.areas?.[surface].features
        .filter((feature) => Number(feature.properties?.cutoffMinutes) === cutoffMinutes)
        .map((feature) => ({
          ...feature,
          properties: {
            ...feature.properties,
            color: surface === 'scenario' ? '#35d0a1' : '#6da8ff',
          },
        })) ?? []
    )),
  }
}
