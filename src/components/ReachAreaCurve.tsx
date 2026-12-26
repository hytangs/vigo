import { useMemo } from 'react'
import { reachTransitStops } from '../app/resultSummary'
import { formatNumber } from '../domain'
import { reachBandColor, scenarioReachedAreaKm2, type ReachResult, type ScenarioView } from '../reach'
import { reachAreaCurve, reachAt, reachBudget } from '../reachAt'

const areaText = (km2: number) => km2.toLocaleString('en-US', { minimumFractionDigits: km2 < 100 ? 1 : 0, maximumFractionDigits: km2 < 100 ? 1 : 0 })

/** What an answer reaches within a time, in words: before and after a compared change. */
export function reachWithin(analysis: ReachResult, view: ScenarioView, minutes: number): string {
  const at = reachAt(analysis, minutes)
  const sides = view === 'comparison' ? ['baseline', 'scenario'] as const : [view]
  const areas = sides.map((side) => areaText(scenarioReachedAreaKm2(at, side, minutes)))
  const stops = sides.map((side) => reachTransitStops(at, side, minutes))
  return `${areas.join(' → ')} km²${stops.includes(null) ? '' : ` · ${stops.map((count) => formatNumber(count!)).join(' → ')} stops`}`
}

/**
 * The area reached within every minute of an answer, drawn over the time slider
 * and on its axis. The land below the line has the map's colours up to the time
 * shown; a comparison draws a line for each side in its map colour.
 */
export function ReachAreaCurve({ analysis, view, minutes }: { analysis: ReachResult; view: ScenarioView; minutes: number }) {
  const longest = reachBudget(analysis)
  const curves = useMemo(() => {
    const sides = view === 'comparison' ? ['baseline', 'scenario'] as const : [view]
    const areas = sides.map((side) => reachAreaCurve(analysis, side))
    // A little air keeps the line inside the picture at its highest.
    const top = Math.max(...areas.map((area) => area.at(-1)?.areaKm2 ?? 0), Number.EPSILON) * 1.05
    return sides.map((side, index) => ({ side, points: areas[index].map((point) => ({
      minutes: point.minutes, x: (point.minutes - 1) / (longest - 1) * 100, y: 100 - point.areaKm2 / top * 100,
    })) }))
  }, [analysis, longest, view])
  const line = (points: typeof curves[number]['points']) => points.map(({ x, y }) => `${x},${y}`).join('L')
  const shown = (minutes - 1) / (longest - 1) * 100
  return <div className="reach-area-curve">
    <svg viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true">
      {view !== 'comparison' ? <>
        <clipPath id="reach-area-shown"><rect x="0" y="0" width={shown} height="100" /></clipPath>
        <g clipPath="url(#reach-area-shown)">
          {analysis.request.cutoffsMinutes.map((band, index, bands) => {
            const points = curves[0].points.filter((point) => point.minutes >= (bands[index - 1] ?? 1) && point.minutes <= band)
            return points.length ? <path key={band} fill={reachBandColor(analysis, band)} d={`M${points[0].x},100L${line(points)}L${points.at(-1)!.x},100Z`} /> : null
          })}
        </g>
      </> : null}
      {curves.map(({ side, points }) => <path key={side} className={view !== 'comparison' ? 'is-line' : side === 'baseline' ? 'is-line is-baseline' : 'is-line is-scenario'} d={`M${line(points)}`} />)}
    </svg>
    <i style={{ left: `${shown}%` }} aria-hidden="true" />
    <span>{reachWithin(analysis, view, minutes)}</span>
  </div>
}
