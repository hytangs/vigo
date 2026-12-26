import { Check, ChevronsUpDown, LayoutGrid } from 'lucide-react'
import { useCallback, useEffect, useRef, useState } from 'react'
import { cityReadiness } from '../../app/cityReadiness'
import { orderedProjects } from '../../app/projectState'
import { useDismiss } from '../../app/useDismiss'
import { classNames, formatNumber, type VigoProject } from '../../domain'
import { citySignatureUrl, quietMapLabel } from './presentation'

/** The open City's name, and one step to any other. */
export function CitySwitcher({ cities, current, onOpen, onOpenData, onShowAll }: {
  cities: VigoProject[]
  current: VigoProject
  onOpen: (id: string) => void
  onOpenData: (id: string) => void
  onShowAll: () => void
}) {
  const [open, setOpen] = useState(false)
  const container = useRef<HTMLDivElement>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const close = useCallback(() => setOpen(false), [])
  useDismiss(open, container, trigger, close)
  useEffect(() => { if (open) container.current?.querySelector<HTMLElement>('[aria-current="true"]')?.focus() }, [open])
  const choose = (action: () => void) => { close(); trigger.current?.focus(); action() }
  const move = (event: React.KeyboardEvent) => {
    if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return
    event.preventDefault()
    const rows = [...container.current!.querySelectorAll<HTMLElement>('.city-switcher-menu button')]
    const at = rows.indexOf(document.activeElement as HTMLElement)
    rows[(at + (event.key === 'ArrowDown' ? 1 : rows.length - 1)) % rows.length]?.focus()
  }
  return (
    <div className="city-switcher" ref={container}>
      <button ref={trigger} type="button" className="city-switcher-trigger" aria-expanded={open} aria-controls="city-switcher-menu"
        aria-label={`${quietMapLabel(current.name)}, switch City`} onClick={() => setOpen(value => !value)}>
        <b>{quietMapLabel(current.name)}</b><ChevronsUpDown size={13} aria-hidden="true" />
      </button>
      {open ? (
        <div id="city-switcher-menu" className="city-switcher-menu" role="group" aria-label="Cities" onKeyDown={move}>
          <ul>{orderedProjects(cities).map(project => {
            const isCurrent = project.id === current.id
            const readiness = cityReadiness(project)
            const ready = readiness.state === 'ready'
            return <li key={project.id}>
              <button type="button" aria-current={isCurrent || undefined}
                onClick={() => choose(() => { if (!isCurrent) (ready ? onOpen : onOpenData)(project.id) })}>
                <span className="city-switcher-map" aria-hidden="true">{project.summary.routes ? <img src={citySignatureUrl(project.id, project.updatedAt, project.summary.routes)} alt="" decoding="async" onError={event => { event.currentTarget.hidden = true }} /> : null}</span>
                <span className="city-switcher-name"><strong>{quietMapLabel(project.name)}</strong>
                  <small className={classNames(!ready && 'is-pending')}>{ready ? `${formatNumber(project.summary.routes)} routes` : readiness.label}</small></span>
                {isCurrent ? <Check size={15} aria-hidden="true" /> : null}
              </button>
            </li>
          })}</ul>
          <button type="button" className="city-switcher-all" onClick={() => choose(onShowAll)}><LayoutGrid size={15} aria-hidden="true" />All Cities</button>
        </div>
      ) : null}
    </div>
  )
}
