// What the layers drawn straight on the GPU share: their programs, their places
// and the colours they mix.
import type { Map as MapLibreMap } from 'maplibre-gl'

/** Web Mercator, from 0 to 1 across the world and down it. */
export const worldX = (lon: number) => (lon + 180) / 360
export const worldY = (lat: number) => 0.5 - Math.log(Math.tan(Math.PI / 4 + (lat * Math.PI) / 360)) / (2 * Math.PI)

/**
 * The map's matrix for places given as offsets from an anchor, across and down
 * the world. It carries the anchor and the scale in double precision, so single
 * precision holds each place to a fraction of a pixel and moving the map sends
 * nothing.
 */
export function anchoredMatrix(viewProjection: ArrayLike<number>, zoom: number, [x, y]: readonly [number, number]) {
  const m = viewProjection
  const world = 512 * 2 ** zoom
  const matrix = new Float32Array(16)
  for (let row = 0; row < 4; row += 1) {
    matrix[row] = m[row] * world
    matrix[4 + row] = m[4 + row] * world
    matrix[8 + row] = m[8 + row]
    matrix[12 + row] = (m[row] * x + m[4 + row] * y) * world + m[12 + row]
  }
  return matrix
}

export type GpuProgram = {
  program: WebGLProgram
  uniform(name: string): WebGLUniformLocation | null
  /** A new buffer, bound. */
  buffer(): WebGLBuffer
  /** A shader input read from the bound buffer, by default once for each shape. */
  attribute(name: string, size: number, stride?: number, offset?: number, divisor?: number): void
}

export function createProgram(gl: WebGL2RenderingContext, vertex: string, fragment: string): GpuProgram {
  const program = gl.createProgram()!
  for (const [type, text] of [[gl.VERTEX_SHADER, vertex], [gl.FRAGMENT_SHADER, fragment]] as const) {
    const shader = gl.createShader(type)!
    gl.shaderSource(shader, text)
    gl.compileShader(shader)
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(shader) || 'A map shader did not compile.')
    gl.attachShader(program, shader)
  }
  gl.linkProgram(program)
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(program) || 'A map shader did not link.')
  const uniforms = new Map<string, WebGLUniformLocation | null>()
  return {
    program,
    uniform(name) {
      if (!uniforms.has(name)) uniforms.set(name, gl.getUniformLocation(program, name))
      return uniforms.get(name)!
    },
    buffer() {
      const made = gl.createBuffer()!
      gl.bindBuffer(gl.ARRAY_BUFFER, made)
      return made
    },
    attribute(name, size, stride = 0, offset = 0, divisor = 1) {
      const at = gl.getAttribLocation(program, name)
      gl.enableVertexAttribArray(at)
      gl.vertexAttribPointer(at, size, gl.FLOAT, false, stride * 4, offset * 4)
      gl.vertexAttribDivisor(at, divisor)
    },
  }
}

/** The four corners of a shape, from -1 to 1, as a strip. */
export const corners = new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1])

/** Painting over the map in order, with colours already multiplied by their strength. */
export function paintOver(gl: WebGL2RenderingContext) {
  gl.disable(gl.DEPTH_TEST)
  gl.disable(gl.STENCIL_TEST)
  gl.enable(gl.BLEND)
  gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA)
}

/** After lost graphics MapLibre brings back every layer but those drawn by hand. */
export function restoreLayers(map: MapLibreMap, ensure: (map: MapLibreMap) => void) {
  map.on('webglcontextrestored', () => map.once('style.load', () => ensure(map)))
}
