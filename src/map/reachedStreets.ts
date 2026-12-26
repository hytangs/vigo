// The streets a Reach walks along, drawn straight on the GPU with the minute
// they are reached at each end. Showing an earlier time sends nothing: every
// pixel of a street past that time is left out, so a street ends exactly where
// its time runs out.
import type { CustomLayerInterface, Map as MapLibreMap } from 'maplibre-gl'
import type { LngLat } from '../domain'
import {
  reachDifferenceCapMinutes,
  reachDifferenceRamp,
  reachTimeRamp,
  type ReachResult,
  type ScenarioStreetEdgeBundle,
  type ScenarioStreetEdgeSource,
  type ScenarioSurface,
  type ScenarioView,
} from '../reach'
import { reachBudget } from '../reachAt'
import { anchoredMatrix, corners, createProgram, paintOver, restoreLayers, worldX, worldY, type GpuProgram } from './gpuLayer'

export const reachedStreetsLayerId = 'vigo-scenario-access-edges'

type Bundle = {
  nodes: Float64Array
  endpoints: Uint32Array
  edgeIds: Uint32Array
  durations: Float64Array
  startDurations: Float64Array
  startFractions: Float64Array
  endFractions: Float64Array
}
type EdgeSources = Record<ScenarioSurface, ScenarioStreetEdgeSource>
/** Minutes at which a stretch of street is reached at its start and at its end. */
type Times = readonly [number, number]
/** No time a Reach can show; the stretch is not reached at all. */
const never: Times = [1e6, 1e6]

const bundles = new WeakMap<object, Bundle>()

function bytes(base64: string) {
  const binary = window.atob(base64)
  const values = new Uint8Array(binary.length)
  for (let index = 0; index < binary.length; index += 1) values[index] = binary.charCodeAt(index)
  return values.buffer
}

function decode(bundle: ScenarioStreetEdgeBundle): Bundle {
  const known = bundles.get(bundle)
  if (known) return known
  if (!['vigo.street.edge-bundle.v1', 'vigo.street.edge-bundle.v2'].includes(bundle.schemaVersion)) throw new Error('Reach street-edge bundle schema is unsupported.')
  const { count } = bundle
  const decoded: Bundle = {
    nodes: new Float64Array(bytes(bundle.nodes)),
    endpoints: new Uint32Array(bytes(bundle.endpoints)),
    edgeIds: new Uint32Array(bytes(bundle.edgeIds)),
    durations: new Float64Array(bytes(bundle.durationMinutes)),
    startDurations: new Float64Array(bytes(bundle.fromDurationMinutes ?? bundle.durationMinutes)),
    startFractions: bundle.startFractions ? new Float64Array(bytes(bundle.startFractions)) : new Float64Array(count),
    endFractions: bundle.endFractions ? new Float64Array(bytes(bundle.endFractions)) : new Float64Array(count).fill(1),
  }
  const { nodes, endpoints, edgeIds, durations, startDurations, startFractions, endFractions } = decoded
  if (
    nodes.length !== bundle.nodeCount * 2
    || endpoints.length !== count * 2
    || [edgeIds, durations, startDurations, startFractions, endFractions].some((values) => values.length !== count)
    || (bundle.schemaVersion === 'vigo.street.edge-bundle.v2'
      && (!bundle.fromDurationMinutes || !bundle.startFractions || !bundle.endFractions))
  ) throw new Error('Reach street-edge bundle has inconsistent packed lengths.')
  for (let i = 0; i < count; i += 1) {
    if (![startDurations[i], durations[i], startFractions[i], endFractions[i]].every(Number.isFinite)
      || startDurations[i] < 0 || durations[i] < startDurations[i]
      || startFractions[i] < 0 || endFractions[i] > 1 || startFractions[i] >= endFractions[i]) throw new Error('Reach has an invalid street interval.')
    if (Math.max(endpoints[i * 2], endpoints[i * 2 + 1]) >= bundle.nodeCount) throw new Error('Reach street-edge bundle references an invalid node.')
  }
  bundles.set(bundle, decoded)
  return decoded
}

function streetsOf(sources: EdgeSources, surface: ScenarioSurface) {
  let source = sources[surface]
  const seen = new Set<string>()
  while (source.schemaVersion === 'vigo.street.edge-ref.v1') {
    if (seen.has(source.source)) throw new Error('Reach street-edge reference cycle.')
    seen.add(source.source)
    if (!sources[source.source]) throw new Error(`Reach street-edge reference is missing: ${source.source}.`)
    source = sources[source.source]
  }
  return decode(source)
}

/** Where along its edge a stretch lies at a fraction, and when it is reached there. */
function placeAt({ nodes, endpoints }: Bundle, index: number, fraction: number): LngLat {
  const [from, to] = [endpoints[index * 2] * 2, endpoints[index * 2 + 1] * 2]
  return [nodes[from] + fraction * (nodes[to] - nodes[from]), nodes[from + 1] + fraction * (nodes[to + 1] - nodes[from + 1])]
}
function timeAt({ durations, startDurations, startFractions, endFractions }: Bundle, index: number, fraction: number) {
  return startDurations[index] + (durations[index] - startDurations[index])
    * (fraction - startFractions[index]) / (endFractions[index] - startFractions[index])
}

function checkOrder({ edgeIds, startFractions, endFractions }: Bundle) {
  for (let index = 1; index < edgeIds.length; index += 1) {
    if (edgeIds[index] < edgeIds[index - 1]
      || (edgeIds[index] === edgeIds[index - 1] && startFractions[index] < endFractions[index - 1])) {
      throw new Error('Reach street intervals must be ordered and non-overlapping within each edge.')
    }
  }
}

/**
 * Every stretch of street an answer reaches, with the times at its two ends: of
 * the surface shown, or for a comparison before and after the change. A
 * comparison splits a street wherever either side starts or stops reaching it.
 */
export function eachReachedStreet(
  sources: EdgeSources,
  view: ScenarioView,
  add: (from: LngLat, to: LngLat, times: Times, before: Times) => void,
) {
  if (view !== 'comparison') {
    const streets = streetsOf(sources, view)
    for (let index = 0; index < streets.edgeIds.length; index += 1) {
      add(placeAt(streets, index, streets.startFractions[index]), placeAt(streets, index, streets.endFractions[index]),
        [streets.startDurations[index], streets.durations[index]], never)
    }
    return
  }
  const [baseline, scenario] = [streetsOf(sources, 'baseline'), streetsOf(sources, 'scenario')]
  checkOrder(baseline)
  checkOrder(scenario)
  let [before, after] = [0, 0]
  while (before < baseline.edgeIds.length || after < scenario.edgeIds.length) {
    const id = Math.min(baseline.edgeIds[before] ?? Infinity, scenario.edgeIds[after] ?? Infinity)
    const [firstBefore, firstAfter] = [before, after]
    const cuts = new Set<number>()
    for (; baseline.edgeIds[before] === id; before += 1) cuts.add(baseline.startFractions[before]).add(baseline.endFractions[before])
    for (; scenario.edgeIds[after] === id; after += 1) cuts.add(scenario.startFractions[after]).add(scenario.endFractions[after])
    const ordered = [...cuts].sort((a, b) => a - b)
    let [left, right] = [firstBefore, firstAfter]
    for (let cut = 1; cut < ordered.length; cut += 1) {
      const [start, end] = [ordered[cut - 1], ordered[cut]]
      while (left < before && baseline.endFractions[left] <= start) left += 1
      while (right < after && scenario.endFractions[right] <= start) right += 1
      const was = left < before && baseline.startFractions[left] <= start
      const is = right < after && scenario.startFractions[right] <= start
      if (!was && !is) continue
      const [streets, index] = is ? [scenario, right] as const : [baseline, left] as const
      add(placeAt(streets, index, start), placeAt(streets, index, end),
        is ? [timeAt(scenario, right, start), timeAt(scenario, right, end)] : never,
        was ? [timeAt(baseline, left, start), timeAt(baseline, left, end)] : never)
    }
  }
}

const vertex = `#version 300 es
in vec2 a_corner;
in vec4 a_line;
in vec4 a_times;
uniform mat4 u_matrix;
uniform vec2 u_viewport;
uniform float u_width;
out vec2 v_at;
flat out float v_length;
flat out vec4 v_times;
void main() {
  vec4 p = u_matrix * vec4(a_line.xy, 0.0, 1.0), q = u_matrix * vec4(a_line.zw, 0.0, 1.0);
  vec2 from = p.xy / p.w * u_viewport * 0.5, to = q.xy / q.w * u_viewport * 0.5;
  v_length = length(to - from);
  vec2 along = v_length > 0.0 ? (to - from) / v_length : vec2(1.0, 0.0);
  // Room for half its width, its round ends and a soft edge.
  float room = 0.5 * u_width + 1.0;
  v_at = vec2(a_corner.x < 0.0 ? -room : v_length + room, a_corner.y * room);
  v_times = a_times;
  vec2 at = from + along * v_at.x + vec2(-along.y, along.x) * v_at.y;
  gl_Position = p.w > 0.0 && q.w > 0.0 ? vec4(at * 2.0 / u_viewport, 0.0, 1.0) : vec4(2.0, 2.0, 2.0, 1.0);
}`

const fragment = `#version 300 es
precision highp float;
in vec2 v_at;
flat in float v_length;
flat in vec4 v_times;
uniform float u_width;
uniform float u_pixel;
uniform float u_shown;
uniform float u_longest;
uniform float u_cap;
uniform bool u_difference;
uniform vec3 u_ramp[6];
uniform float u_steps;
out vec4 colour;
void main() {
  float x = clamp(v_at.x, 0.0, v_length);
  float edge = length(vec2(v_at.x - x, v_at.y)) - 0.5 * u_width;
  float strength = 0.9 * (1.0 - smoothstep(-0.5 * u_pixel, 0.5 * u_pixel, edge));
  float along = v_length > 0.0 ? x / v_length : 0.0;
  float time = mix(v_times.x, v_times.y, along), before = mix(v_times.z, v_times.w, along);
  bool reached = time <= u_shown, was = before <= u_shown;
  if (strength <= 0.0 || !(reached || was)) discard;
  // A place gained or lost has moved by at least the time shown.
  float moved = reached && was ? before - time : reached ? u_shown : -u_shown;
  float at = clamp(u_difference ? 0.5 + 0.5 * moved / u_cap : time / u_longest, 0.0, 1.0) * u_steps;
  int stop = int(min(at, u_steps - 1.0));
  colour = vec4(mix(u_ramp[stop], u_ramp[stop + 1], at - float(stop)), 1.0) * strength;
}`

/** Floats a stretch takes: its two ends, and its times after and before. */
const SIZE = 8
/** A line's width in pixels by zoom. */
const widths = [[8, 0.75], [12, 1.45], [16, 2.8]] as const
function widthAt(zoom: number) {
  const next = widths.findIndex(([at]) => at > zoom)
  if (next <= 0) return next ? widths.at(-1)![1] : widths[0][1]
  const [[from, thin], [to, wide]] = [widths[next - 1], widths[next]]
  return thin + (wide - thin) * (zoom - from) / (to - from)
}
const rampOf = (colours: ReadonlyArray<readonly number[]>) => ({
  steps: colours.length - 1,
  // The shader's six stops; those past the last are never read.
  values: new Float32Array(Array.from({ length: 6 }, (_, index) => (colours[index] ?? colours.at(-1)!).map((part) => part / 255)).flat()),
})
const timeRamp = rampOf(reachTimeRamp.map(([, colour]) => colour))
const differenceRamp = rampOf(reachDifferenceRamp)

type Drawn = { sources: EdgeSources | null; view: ScenarioView; shown: number; longest: number }

function createReachedStreets() {
  let map: MapLibreMap | null = null
  let gl: WebGL2RenderingContext | null = null
  let gpu: GpuProgram | null = null
  let array: WebGLVertexArrayObject | null = null
  let buffer: WebGLBuffer | null = null
  let drawn: Drawn = { sources: null, view: 'baseline', shown: 0, longest: 1 }
  let anchor: [number, number] = [0, 0]
  let lines = new Float32Array(0)
  let count = 0
  let changed = false

  function lay() {
    count = 0
    if (!drawn.sources) lines = new Float32Array(0)
    else eachReachedStreet(drawn.sources, drawn.view, (from, to, times, before) => {
      if (!count) anchor = [worldX(from[0]), worldY(from[1])]
      const at = count * SIZE
      if (at + SIZE > lines.length) {
        const more = new Float32Array(Math.max(8192, lines.length * 2))
        more.set(lines)
        lines = more
      }
      lines[at] = worldX(from[0]) - anchor[0]
      lines[at + 1] = worldY(from[1]) - anchor[1]
      lines[at + 2] = worldX(to[0]) - anchor[0]
      lines[at + 3] = worldY(to[1]) - anchor[1]
      lines[at + 4] = times[0]
      lines[at + 5] = times[1]
      lines[at + 6] = before[0]
      lines[at + 7] = before[1]
      count += 1
    })
    changed = true
  }

  const layer: CustomLayerInterface = {
    id: reachedStreetsLayerId,
    type: 'custom',
    renderingMode: '2d',
    onAdd(added, context) {
      map = added
      gl = context as WebGL2RenderingContext
      gpu = createProgram(gl, vertex, fragment)
      array = gl.createVertexArray()
      gl.bindVertexArray(array)
      gpu.buffer()
      gl.bufferData(gl.ARRAY_BUFFER, corners, gl.STATIC_DRAW)
      gpu.attribute('a_corner', 2, 0, 0, 0)
      buffer = gpu.buffer()
      gpu.attribute('a_line', 4, SIZE)
      gpu.attribute('a_times', 4, SIZE, 4)
      gl.bindVertexArray(null)
      changed = true
    },
    onRemove() {
      gl?.deleteProgram(gpu?.program ?? null)
      gl?.deleteBuffer(buffer)
      gl?.deleteVertexArray(array)
      map = gl = null
    },
    render(_context, options) {
      if (!gl || !map || !gpu) return
      gl.bindVertexArray(array)
      if (changed) {
        gl.bindBuffer(gl.ARRAY_BUFFER, buffer)
        gl.bufferData(gl.ARRAY_BUFFER, lines.subarray(0, count * SIZE), gl.STATIC_DRAW)
        changed = false
      }
      if (count) {
        const canvas = map.getCanvas()
        const difference = drawn.view === 'comparison'
        const ramp = difference ? differenceRamp : timeRamp
        gl.useProgram(gpu.program)
        gl.uniformMatrix4fv(gpu.uniform('u_matrix'), false, anchoredMatrix(options.modelViewProjectionMatrix as ArrayLike<number>, map.getZoom(), anchor))
        gl.uniform2f(gpu.uniform('u_viewport'), canvas.clientWidth, canvas.clientHeight)
        gl.uniform1f(gpu.uniform('u_pixel'), canvas.clientWidth / canvas.width)
        gl.uniform1f(gpu.uniform('u_width'), widthAt(map.getZoom()))
        gl.uniform1f(gpu.uniform('u_shown'), drawn.shown)
        gl.uniform1f(gpu.uniform('u_longest'), drawn.longest)
        gl.uniform1f(gpu.uniform('u_cap'), reachDifferenceCapMinutes)
        gl.uniform1i(gpu.uniform('u_difference'), Number(difference))
        gl.uniform3fv(gpu.uniform('u_ramp'), ramp.values)
        gl.uniform1f(gpu.uniform('u_steps'), ramp.steps)
        paintOver(gl)
        gl.drawArraysInstanced(gl.TRIANGLE_STRIP, 0, 4, count)
      }
      gl.bindVertexArray(null)
    },
  }
  return {
    layer,
    draw(next: Drawn) {
      const other = next.sources !== drawn.sources || next.view !== drawn.view
      if (!other && next.shown === drawn.shown && next.longest === drawn.longest) return
      drawn = next
      if (other) lay()
      map?.triggerRepaint()
    },
  }
}

const drawnOn = new WeakMap<MapLibreMap, ReturnType<typeof createReachedStreets>>()
function streetsOn(map: MapLibreMap) {
  let streets = drawnOn.get(map)
  if (!streets) {
    drawnOn.set(map, streets = createReachedStreets())
    restoreLayers(map, ensureReachedStreets)
  }
  return streets
}

/** Adds the reached streets above the shaded land and below its outlines. */
export function ensureReachedStreets(map: MapLibreMap) {
  if (map.getLayer(reachedStreetsLayerId)) return
  map.addLayer(streetsOn(map).layer, map.getLayer('vigo-scenario-contours') ? 'vigo-scenario-contours' : undefined)
}

/** Draws the streets an answer reaches within a time; no answer clears them. */
export function drawReachedStreets(map: MapLibreMap, analysis: ReachResult | null | undefined, view: ScenarioView, minutes: number) {
  streetsOn(map).draw({ sources: analysis?.surface.edges ?? null, view, shown: minutes, longest: analysis ? reachBudget(analysis) : 1 })
}
