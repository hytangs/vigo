// A Reach answer holds the time of every place it shades, so any earlier time
// can be read from it without asking again.
import type { LngLat } from './domain'
import { contoursFromAreas, decodeTimes, reachesTransitStops, type ReachMapTimes, type ReachResult, type ScenarioSurface } from './reach'

type Polygon = LngLat[][]
type CellTimes = {
  /** Minutes times `scale`; Infinity where nothing is shaded. */
  steps: Float64Array
  /** Cells within each step of time: all of those shaded, and those a street was sampled in. */
  shaded: Uint32Array
  streets: Uint32Array
}

const surfaces = ['baseline', 'scenario'] as const
const cellTimes = new WeakMap<ReachMapTimes, CellTimes>()

function cellTimesOf(times: ReachMapTimes): CellTimes {
  const known = cellTimes.get(times)
  if (known) return known
  const codes = decodeTimes(times.values)
  const steps = new Float64Array(codes.length).fill(Infinity)
  let longest = 0
  for (let index = 0; index < codes.length; index += 1) {
    if (codes[index] === times.nodata) continue
    steps[index] = codes[index] & ~times.offStreetBit
    longest = Math.max(longest, steps[index])
  }
  const shaded = new Uint32Array(longest + 1)
  const streets = new Uint32Array(longest + 1)
  for (let index = 0; index < codes.length; index += 1) {
    if (codes[index] === times.nodata) continue
    shaded[steps[index]] += 1
    if (!(codes[index] & times.offStreetBit)) streets[steps[index]] += 1
  }
  for (let step = 1; step <= longest; step += 1) {
    shaded[step] += shaded[step - 1]
    streets[step] += streets[step - 1]
  }
  const decoded = { steps, shaded, streets }
  cellTimes.set(times, decoded)
  return decoded
}

const within = (counts: Uint32Array, minutes: number, scale: number) => counts[Math.min(counts.length - 1, Math.floor(minutes * scale))]

/** The longest time a Reach was asked for. */
export const reachBudget = (result: ReachResult) => Math.max(...result.request.cutoffsMinutes)

/** Whether an answer already holds what is reached within a time. */
export function reachHolds(result: ReachResult | null | undefined, minutes: number): boolean {
  if (!result) return false
  if (result.request.cutoffsMinutes.includes(minutes)) return true
  // Stops are counted for every quarter minute, the step of the time slider.
  return minutes > 0 && minutes <= reachBudget(result) && Number.isInteger(minutes * 4)
    && Boolean(result.surface.mapTimes && result.surface.areaMetrics)
    && (!reachesTransitStops(result) || Boolean(result.summary.transitStopsByQuarterMinute))
}

/** The land shaded within every whole minute up to the time asked for, which ends the list. */
export function reachAreaCurve(result: ReachResult, surface: ScenarioSurface): Array<{ minutes: number; areaKm2: number }> {
  const { mapTimes, areaMetrics } = result.surface
  if (!mapTimes || !areaMetrics) return []
  const { shaded } = cellTimesOf(mapTimes[surface])
  const budget = reachBudget(result)
  return [...Array.from({ length: Math.ceil(budget) - 1 }, (_, index) => index + 1), budget]
    .map((minutes) => ({ minutes, areaKm2: within(shaded, minutes, mapTimes[surface].scale) * areaMetrics[surface].pixelAreaKm2 }))
}

const latest = new WeakMap<ReachResult, { minutes: number; result: ReachResult }>()

/**
 * The same answer with what is reached within `minutes` filled in: its area,
 * outline and counts, exactly as if that time had been asked for as well.
 */
export function reachAt(result: ReachResult, minutes: number): ReachResult
export function reachAt(result: ReachResult | null | undefined, minutes: number): ReachResult | null
export function reachAt(result: ReachResult | null | undefined, minutes: number): ReachResult | null {
  if (!result) return null
  if (result.request.cutoffsMinutes.includes(minutes) || !reachHolds(result, minutes)) return result
  const known = latest.get(result)
  if (known?.minutes === minutes) return known.result
  const { mapTimes, areaMetrics, areas, contours } = result.surface
  const filled = { areas: { ...areas! }, contours: { ...contours }, areaMetrics: { ...areaMetrics! } }
  for (const surface of surfaces) {
    const { shaded, streets } = cellTimesOf(mapTimes![surface])
    const { scale } = mapTimes![surface]
    const metrics = areaMetrics![surface]
    const id = `${surface}-area-${minutes}`
    const polygons = reachPolygons(mapTimes![surface], minutes)
    const traced = { type: 'FeatureCollection' as const, features: polygons.length ? [{
      type: 'Feature' as const, id, properties: { id, surface, cutoffMinutes: minutes },
      geometry: { type: 'MultiPolygon' as const, coordinates: polygons },
    }] : [] }
    filled.areas[surface] = { ...areas![surface], features: [...areas![surface].features, ...traced.features] }
    filled.contours[surface] = { ...contours[surface], features: [...contours[surface].features, ...contoursFromAreas(traced).features] }
    filled.areaMetrics[surface] = { ...metrics, byCutoff: [...metrics.byCutoff, {
      cutoffMinutes: minutes, reachablePixels: within(streets, minutes, scale), areaKm2: within(shaded, minutes, scale) * metrics.pixelAreaKm2,
    }] }
  }
  const { summary } = result
  const stops = summary.transitStopsByQuarterMinute?.[minutes * 4]
  const scenarioStops = (summary.scenarioTransitStopsByQuarterMinute ?? summary.transitStopsByQuarterMinute)?.[minutes * 4]
  const at: ReachResult = {
    ...result,
    summary: {
      ...summary,
      ...(stops === undefined ? {} : { transitStopsByCutoff: [...summary.transitStopsByCutoff ?? [], { cutoffMinutes: minutes, stops }] }),
      ...(scenarioStops === undefined ? {} : { scenarioTransitStopsByCutoff: [...summary.scenarioTransitStopsByCutoff ?? [], { cutoffMinutes: minutes, stops: scenarioStops }] }),
    },
    surface: { ...result.surface, ...filled },
  }
  latest.set(result, { minutes, result: at })
  return at
}

// Marching squares, as the engine traces its bands: for each square of four
// cell centres, the crossings [from, to, …] of its top 0, right 1, bottom 2 and
// left 3 sides, with the reached side on the left. Reached cells that meet only
// at a corner stay apart.
const crossings: readonly (readonly number[])[] = [
  [], [3, 0], [0, 1], [3, 1], [1, 2], [3, 0, 1, 2], [0, 2], [3, 2],
  [2, 3], [2, 0], [0, 1, 2, 3], [2, 1], [1, 3], [1, 0], [0, 3], [],
]

/** The land a Reach shades within a time, as polygons with their holes. */
export function reachPolygons(times: ReachMapTimes, minutes: number): Polygon[] {
  const { width, height, bounds: [west, south, east, north] } = times
  const { steps } = cellTimesOf(times)
  const cutoff = minutes * times.scale
  // One empty cell all round closes every outline within the grid.
  const row = width + 2
  const padded = new Float64Array(row * (height + 2)).fill(Infinity)
  for (let y = 0; y < height; y += 1) padded.set(steps.subarray(y * width, (y + 1) * width), (y + 1) * row + 1)
  // An outline crosses between a cell and the next one right (even) or down (odd).
  // Each crossing leads to one other, so outlines are read by following them.
  const next = new Int32Array(padded.length * 2).fill(-1)
  for (let y = 0; y <= height; y += 1) {
    for (let cell = y * row, end = cell + row - 1; cell < end; cell += 1) {
      const state = Number(padded[cell] <= cutoff) | Number(padded[cell + 1] <= cutoff) << 1
        | Number(padded[cell + row + 1] <= cutoff) << 2 | Number(padded[cell + row] <= cutoff) << 3
      if (state === 0 || state === 15) continue
      const sides = [cell * 2, (cell + 1) * 2 + 1, (cell + row) * 2, cell * 2 + 1]
      const pairs = crossings[state]
      for (let index = 0; index < pairs.length; index += 2) next[sides[pairs[index]]] = sides[pairs[index + 1]]
    }
  }
  const place = (crossing: number): LngLat => {
    const cell = crossing >> 1
    const down = crossing & 1
    const [here, there] = [padded[cell], padded[cell + (down ? row : 1)]]
    // Just clear of the cells' centres, so a cell reached at the very last moment lies inside.
    const share = here === Infinity || there === Infinity ? 0.5
      : Math.min(1 - 1e-6, Math.max(1e-6, (cutoff - here) / (there - here)))
    const x = Math.min(width, Math.max(0, cell % row - 0.5 + (down ? 0 : share)))
    const y = Math.min(height, Math.max(0, Math.floor(cell / row) - 0.5 + (down ? share : 0)))
    return [west + x / width * (east - west), north - y / height * (north - south)]
  }
  const outlineOf = new Int32Array(next.length).fill(-1)
  const outlines: Array<{ ring: LngLat[]; leftmost: number; hole: boolean }> = []
  for (let first = 0; first < next.length; first += 1) {
    if (next[first] < 0 || outlineOf[first] >= 0) continue
    const ring: LngLat[] = []
    let area = 0
    let leftmost = -1
    let crossing = first
    do {
      outlineOf[crossing] = outlines.length
      const at = place(crossing)
      // Measured from the outline's start, or the smallest islands are lost to rounding.
      if (ring.length) {
        const [[x, y], [lastX, lastY]] = [ring[0], ring[ring.length - 1]]
        area += (lastX - x) * (at[1] - y) - (at[0] - x) * (lastY - y)
      }
      ring.push(at)
      if (!(crossing & 1) && (leftmost < 0 || (crossing >> 1) % row < (leftmost >> 1) % row)) leftmost = crossing
      crossing = next[crossing]
    } while (crossing !== first)
    ring.push(ring[0])
    outlines.push({ ring, leftmost, hole: area < 0 })
  }
  // Left of a hole lies reached land; the next outline that way bounds the same
  // land, either as its outer edge or as another hole in it.
  const outer = new Int32Array(outlines.length).fill(-1)
  const outerOf = (index: number): number => {
    if (!outlines[index].hole) return index
    if (outer[index] < 0) {
      let crossing = outlines[index].leftmost - 2
      while (next[crossing] < 0) crossing -= 2
      outer[index] = outerOf(outlineOf[crossing])
    }
    return outer[index]
  }
  const polygons = new Map<number, Polygon>()
  outlines.forEach(({ ring, hole }, index) => { if (!hole) polygons.set(index, [ring]) })
  outlines.forEach(({ ring, hole }, index) => { if (hole) polygons.get(outerOf(index))!.push(ring) })
  return [...polygons.values()]
}
