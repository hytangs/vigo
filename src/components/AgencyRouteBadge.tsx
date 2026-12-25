import { ChevronRight } from 'lucide-react'
import type { CSSProperties, ReactNode } from 'react'
import type { AgencyRoute } from '../agency/types'
import { routingLegTextColor } from '../app/presentation'

const modeLabels: Record<number, string> = {
  0: 'Tram', 1: 'Subway', 2: 'Rail', 3: 'Bus', 4: 'Ferry', 5: 'Cable car', 6: 'Gondola', 7: 'Funicular', 11: 'Trolleybus', 12: 'Monorail',
}

export function routeModeLabel(mode: number | undefined) {
  return mode === undefined ? '' : modeLabels[mode] ?? 'Transit'
}

/** A route as riders see it on signs: its own color, its short name, its mode. */
export function AgencyRouteBadge({ name, color, mode, showMode = false }: {
  name: string
  color: string
  mode?: number
  showMode?: boolean
}) {
  const style = { '--line-color': color || '#8b95a4', '--line-ink': routingLegTextColor(color || '#8b95a4') } as CSSProperties
  return (
    <span className="agency-route-label" style={style}>
      <b>{name}</b>
      {showMode && mode !== undefined ? <small>{routeModeLabel(mode)}</small> : null}
    </span>
  )
}

/**
 * A route as one compact row: its sign, what it serves (or its mode when the
 * sign already names it), and its current state underneath when it has one.
 */
export function AgencyRouteRow({ route, severity, detailClassName, onSelect, children }: {
  route: Pick<AgencyRoute, 'id' | 'name' | 'longName' | 'color' | 'mode'>
  severity?: string
  detailClassName: string
  onSelect: () => void
  children?: ReactNode
}) {
  const named = Boolean(route.longName && route.longName !== route.name)
  return (
    <button type="button" className="agency-route-row" data-route-id={route.id} data-severity={severity} onClick={onSelect}>
      <span className="agency-route-row-head">
        <AgencyRouteBadge name={route.name} color={route.color} />
        <span className={named ? 'agency-route-row-title' : 'agency-route-row-title is-mode'}>{named ? route.longName : routeModeLabel(route.mode)}</span>
      </span>
      {children ? <span className={detailClassName}>{children}</span> : null}
      <ChevronRight size={14} aria-hidden="true" />
    </button>
  )
}
