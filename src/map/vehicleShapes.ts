// The vehicles, drawn straight on the GPU. Each is a small circle in its route's
// colour, cut out of the lines beneath and worked out for every pixel, so it is
// crisp at any zoom and screen; close up, a small mark beside it says where it
// heads. Moving the map sends nothing. A source of points stays beneath for
// picking and names.
import type { CustomLayerInterface, Map as MapLibreMap } from 'maplibre-gl'
import { relativeLuminance } from '../app/presentation'
import type { FeatureCollection } from './featureGeometry'
import { anchoredMatrix, corners, createProgram, paintOver, worldX, worldY, type GpuProgram } from './gpuLayer'

export const vehicleShapesLayerId = 'vigo-vehicle-shapes'
/** A vehicle whose route is unknown is neutral, never a colour that reads as a state. */
export const unknownRouteColor = '#8b95a3'
const severityInk = { warning: '#d97706', critical: '#dc2626' }

const channels = (hex: string) => [1, 3, 5].map((at) => Number.parseInt(hex.slice(at, at + 2), 16))
const unit = (hex: string) => channels(hex).map((part) => part / 255)
const luminance = (hex: string) => relativeLuminance(hex) ?? 0.5
const isDark = (ground: string) => luminance(ground) < luminance('#777777')
/** The ink of words on this ground, and of the mark of a heading. */
export const inkOn = (ground: string) => (isDark(ground) ? '#d5dde6' : '#02060a')
/** Whether a colour has less than 3:1 contrast with the ground (WCAG 2.2, 1.4.11). */
function isLostOn(ground: string, color: string) {
  const [a, b] = [luminance(ground) + 0.05, luminance(color) + 0.05]
  return Math.max(a, b) / Math.min(a, b) < 3
}
/** A lost colour's edge: a deeper or paler shade of itself. */
const edgeOf = (ground: string, color: string) => unit(color).map((part) => (isDark(ground) ? 0.48 : 0) + 0.52 * part)

/** A vehicle's radius in pixels by zoom: in ordinary service, with a problem, on the chosen route. */
const sizes = [
  [5, 1.1, 2, 2.4],
  [10.5, 1.6, 2.6, 3],
  [12, 2.6, 2.9, 4],
  [14, 3.8, 3.8, 5.2],
  [17, 5.5, 5.5, 7],
]
const between = (from: number, to: number, zoom: number) => Math.max(0, Math.min(1, (zoom - from) / (to - from)))

/** The radii at a zoom, how close up (0 to 1: an edge, a ring and a shadow) and how strong a heading. */
export function vehicleSize(zoom: number) {
  const at = sizes.findIndex(([from]) => from > zoom)
  const next = sizes[at] ?? sizes.at(-1)!
  const last = at === 0 ? next : (sizes[at - 1] ?? next)
  const along = next === last ? 0 : between(last[0], next[0], zoom)
  const [plain, problem, chosen] = [1, 2, 3].map((i) => last[i] + (next[i] - last[i]) * along)
  return { plain, problem, chosen, close: between(11, 12.5, zoom), heading: between(13, 14, zoom) }
}

type Feature = FeatureCollection['features'][number]

/** Bits of what a shape says besides its route, as the shader reads them. */
const SAYS = { warning: 1, critical: 2, chosen: 4, resting: 8, silent: 16, lost: 32 }
const vertex = `#version 300 es
in vec2 a_corner;
in vec3 a_pos;
in vec4 a_fill;
in vec2 a_look;
in vec3 a_edge;
uniform mat4 u_matrix;
uniform vec2 u_viewport;
uniform vec3 u_size;
uniform float u_bearing;
uniform float u_heading;
out vec2 v_px;
flat out vec4 v_fill;
flat out vec3 v_edge;
flat out vec3 v_shape;
flat out int v_says;
void main() {
  v_says = int(a_look.x);
  float r = (v_says & 4) != 0 ? u_size.z : (v_says & 3) != 0 ? u_size.y : u_size.x;
  // Room for its edge, a ring and the mark of its heading.
  float reach = 1.5 * r + 9.0;
  vec4 at = u_matrix * vec4(a_pos.xy, 0.0, 1.0);
  v_px = a_corner * reach;
  gl_Position = at + vec4(v_px * 2.0 / u_viewport * at.w, 0.0, 0.0);
  v_fill = a_fill;
  v_edge = a_edge;
  v_shape = vec3(r, a_pos.z - u_bearing, a_look.y * u_heading);
}`

const fragment = `#version 300 es
precision highp float;
in vec2 v_px;
flat in vec4 v_fill;
flat in vec3 v_edge;
flat in vec3 v_shape;
flat in int v_says;
uniform float u_pixel;
uniform float u_close;
uniform float u_dark;
uniform vec3 u_ground;
uniform vec3 u_words;
uniform vec3 u_warning;
uniform vec3 u_critical;
out vec4 colour;
vec4 over(vec4 top, vec4 under) { return top + under * (1.0 - top.a); }
float within(float d) { return 1.0 - smoothstep(-0.5 * u_pixel, 0.5 * u_pixel, d); }
vec4 ink(vec3 c, float a) { return vec4(c * a, a); }
void main() {
  float r = v_shape.x, d = length(v_px) - r;
  bool resting = (v_says & 8) != 0, lost = (v_says & 32) != 0;
  int problem = v_says & 3;
  vec3 tone = problem >= 2 ? u_critical : u_warning;
  // A faint shadow lifts it off the lines, close up.
  float fall = length(v_px + vec2(0.0, 0.75)) - r;
  vec4 c = ink(vec3(0.0), u_close * mix(0.18, 0.4, u_dark) * (1.0 - smoothstep(0.0, 3.5, fall)));
  // Its own edge first, where its colour would be lost on the ground; then what is wrong rings it,
  // clear of its body; and the whole is cut out of whatever lies beneath, its own route included.
  float cut = mix(0.7, 1.4, u_close), far = problem != 0 ? 0.0 : 0.4;
  float edge = lost ? mix(far, 0.8, u_close) : 0.0;
  float ring = problem != 0 ? edge + 1.25 * u_close : 0.0;
  float outer = d - max(edge, ring + (problem != 0 ? 1.5 * u_close : 0.0)) - cut;
  c = over(ink(u_ground, within(outer)), c);
  if (problem != 0) {
    c = over(ink(tone, within(outer + cut)), c);
    c = over(ink(u_ground, within(d - ring)), c);
  }
  if (lost) c = over(ink(v_edge, within(d - edge)), c);
  // Where it heads: a small mark just clear of it, in the map's word colour to read on its own route.
  if (v_shape.z > 0.0) {
    float s = sin(v_shape.y), k = cos(v_shape.y), wide = 0.42 * r + 0.9, tall = 0.45 * r + 1.1;
    vec2 p = vec2(abs(v_px.x * k - v_px.y * s), v_px.x * s + v_px.y * k - (d - outer) - r - 0.9);
    vec2 side = normalize(vec2(tall, wide));
    float mark = max(-p.y, dot(p - vec2(wide, 0.0), side));
    c = over(ink(u_ground, v_shape.z * within(mark - 1.0)), c);
    c = over(ink(u_words, v_shape.z * within(mark)), c);
  }
  // Zoomed out, a problem fills its dot: a ring that small would not be seen.
  vec3 fill = problem != 0 ? mix(tone, v_fill.rgb, u_close) : v_fill.rgb;
  c = over(ink(fill, within(d)), c);
  // Resting (laying over, parked, not yet out), it is an open circle: there, and not in service.
  if (resting) c = over(ink(u_ground, within(d + mix(0.8, 1.4, u_close))), c);
  colour = c * v_fill.a;
}`

/** Floats a vehicle takes: its route's colour and strength; what it says, whether headed; its edge. */
const LOOK = 9
/** Floats its place takes: across and down the world, and its heading, which turns as it moves. */
const PLACE = 3
/** A vehicle silent for minutes may no longer be there: drawn at this strength. */
const SILENT = 0.45

export type VehicleShapes = {
  layer: CustomLayerInterface
  /** This frame's vehicles. */
  set(features: Feature[]): void
  /** The ground now beneath them. */
  repaint(ground: string): void
}

/** Which are drawn last, and so on top: problems, then the chosen route's. */
const rank = (says: number) => (says & SAYS.chosen ? 4 : 0) + (says & 3)

export function createVehicleShapes(ground: string): VehicleShapes {
  let map: MapLibreMap | null = null
  let gl: WebGL2RenderingContext | null = null
  let gpu: GpuProgram | null = null
  let array: WebGLVertexArrayObject | null = null
  let positionBuffer: WebGLBuffer | null = null
  let lookBuffer: WebGLBuffer | null = null
  let given: Feature[] = []
  let count = 0
  // Places are offsets from one of them.
  let anchor: [number, number] = [0, 0]
  let places = new Float32Array(0)
  let looks = new Float32Array(0)
  let placesChanged = false
  let looksChanged = false

  /** What a report says, in the bits the shader reads. */
  const saysOf = (p: NonNullable<Feature['properties']>, colour: string) => {
    const severity = (level: string) => p.delaySeverity === level || p.gapSeverity === level
    const problem = severity('critical') ? SAYS.critical : severity('warning') ? SAYS.warning : 0
    return (
      problem +
      (p.selectedRoute === true ? SAYS.chosen : 0) +
      (p.waiting && !problem ? SAYS.resting : 0) +
      (p.stale ? SAYS.silent : 0) +
      (isLostOn(ground, colour) ? SAYS.lost : 0)
    )
  }

  function lay() {
    const seen = given.flatMap((feature) => {
      if (feature.geometry.type !== 'Point') return []
      const p = feature.properties ?? {}
      const colour = /^#[0-9a-f]{6}$/iu.test(String(p.routeColor)) ? String(p.routeColor) : unknownRouteColor
      const at = feature.geometry.coordinates as [number, number]
      return [{ p, colour, at, says: saysOf(p, colour) }]
    })
    seen.sort((a, b) => rank(a.says) - rank(b.says))
    count = seen.length
    if (places.length !== count * PLACE) {
      places = new Float32Array(count * PLACE)
      looks = new Float32Array(count * LOOK)
    }
    if (count) anchor = [worldX(seen[0].at[0]), worldY(seen[0].at[1])]
    seen.forEach(({ p, colour, at, says }, i) => {
      places.set([worldX(at[0]) - anchor[0], worldY(at[1]) - anchor[1], ((Number(p.bearing) || 0) * Math.PI) / 180], i * PLACE)
      looks.set(
        [
          ...unit(colour),
          says & SAYS.silent ? SILENT : 1,
          says,
          p.hasBearing === true ? 1 : 0,
          ...edgeOf(ground, colour),
        ],
        i * LOOK,
      )
    })
    placesChanged = looksChanged = true
  }

  function build(context: WebGL2RenderingContext) {
    gpu = createProgram(context, vertex, fragment)
    array = context.createVertexArray()
    context.bindVertexArray(array)
    gpu.buffer()
    context.bufferData(context.ARRAY_BUFFER, corners, context.STATIC_DRAW)
    gpu.attribute('a_corner', 2, 0, 0, 0)
    positionBuffer = gpu.buffer()
    gpu.attribute('a_pos', PLACE)
    lookBuffer = gpu.buffer()
    gpu.attribute('a_fill', 4, LOOK)
    gpu.attribute('a_look', 2, LOOK, 4)
    gpu.attribute('a_edge', 3, LOOK, 6)
    context.bindVertexArray(null)
  }

  const layer: CustomLayerInterface = {
    id: vehicleShapesLayerId,
    type: 'custom',
    renderingMode: '2d',
    onAdd(added, context) {
      map = added
      gl = context as WebGL2RenderingContext
      build(gl)
      placesChanged = looksChanged = true
    },
    onRemove() {
      gl?.deleteProgram(gpu?.program ?? null)
      gl?.deleteBuffer(positionBuffer)
      gl?.deleteBuffer(lookBuffer)
      gl?.deleteVertexArray(array)
      map = gl = null
    },
    render(_context, options) {
      if (!gl || !map || !gpu || !count) return
      const zoom = map.getZoom()
      const size = vehicleSize(zoom)
      const canvas = map.getCanvas()
      gl.useProgram(gpu.program)
      gl.bindVertexArray(array)
      if (placesChanged) {
        gl.bindBuffer(gl.ARRAY_BUFFER, positionBuffer)
        gl.bufferData(gl.ARRAY_BUFFER, places, gl.DYNAMIC_DRAW)
      }
      if (looksChanged) {
        gl.bindBuffer(gl.ARRAY_BUFFER, lookBuffer)
        gl.bufferData(gl.ARRAY_BUFFER, looks, gl.DYNAMIC_DRAW)
      }
      placesChanged = looksChanged = false
      gl.uniformMatrix4fv(gpu.uniform('u_matrix'), false, anchoredMatrix(options.modelViewProjectionMatrix as ArrayLike<number>, zoom, anchor))
      gl.uniform2f(gpu.uniform('u_viewport'), canvas.clientWidth, canvas.clientHeight)
      gl.uniform3f(gpu.uniform('u_size'), size.plain, size.problem, size.chosen)
      gl.uniform1f(gpu.uniform('u_heading'), size.heading)
      gl.uniform1f(gpu.uniform('u_bearing'), (map.getBearing() * Math.PI) / 180)
      gl.uniform1f(gpu.uniform('u_pixel'), canvas.clientWidth / canvas.width)
      gl.uniform1f(gpu.uniform('u_close'), size.close)
      gl.uniform1f(gpu.uniform('u_dark'), isDark(ground) ? 1 : 0)
      gl.uniform3fv(gpu.uniform('u_ground'), unit(ground))
      gl.uniform3fv(gpu.uniform('u_words'), unit(inkOn(ground)))
      gl.uniform3fv(gpu.uniform('u_warning'), unit(severityInk.warning))
      gl.uniform3fv(gpu.uniform('u_critical'), unit(severityInk.critical))
      paintOver(gl)
      gl.drawArraysInstanced(gl.TRIANGLE_STRIP, 0, 4, count)
      gl.bindVertexArray(null)
    },
  }

  return {
    layer,
    set(features) {
      given = features
      lay()
      map?.triggerRepaint()
    },
    repaint(now) {
      if (ground === now) return
      ground = now
      lay()
      map?.triggerRepaint()
    },
  }
}
