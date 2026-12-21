import { useRef, useState } from 'react'
import { BookOpen, Download, Expand, Shrink } from 'lucide-react'
import guideUrl from '../../docs/guide.html?url'
import schemaUrl from '../../docs/standalone-openapi.json?url'
import type { Appearance } from '../domain'

export function StudioDocumentation({ appearance }: { appearance: Appearance }) {
  const frame = useRef<HTMLIFrameElement>(null)
  const [expanded, setExpanded] = useState(false)
  const [loaded, setLoaded] = useState(false)
  const [failed, setFailed] = useState(false)
  const [attempt, setAttempt] = useState(0)
  const readerOptions = new URLSearchParams({ embedded: '1', theme: appearance, schema: schemaUrl })
  function openStudioGuide() {
    const reader = frame.current?.contentWindow
    const heading = frame.current?.contentDocument?.getElementById('studio')
    if (!reader || !heading) return
    if (reader.location.hash !== '#studio') reader.location.hash = 'studio'
    else {
      reader.scrollTo(0, 0)
      heading.focus({ preventScroll: true })
    }
  }
  return <section className="settings-documentation" aria-label="Documentation" data-expanded={expanded}>
    <div className="settings-docs-toolbar">
      <button type="button" disabled={!loaded || failed} onClick={openStudioGuide}><BookOpen size={16} aria-hidden="true" />Studio guide</button>
      <a href={schemaUrl} download="standalone-openapi.json"><Download size={15} aria-hidden="true" />API schema</a>
      <button type="button" aria-pressed={expanded} onClick={() => setExpanded(value => !value)}>
        {expanded ? <Shrink size={15} aria-hidden="true" /> : <Expand size={15} aria-hidden="true" />}
        {expanded ? 'Restore' : 'Expand'}
      </button>
    </div>
    {!loaded && !failed ? <p className="settings-note" role="status">Opening documentation…</p> : null}
    {failed ? <p className="form-error" role="alert">The bundled guide could not open. <button type="button" onClick={() => { setFailed(false); setLoaded(false); setAttempt(value => value + 1) }}>Try again</button></p> : null}
    <iframe ref={frame} key={attempt} hidden={failed} title="VIGO documentation" className="settings-docs-frame" aria-busy={!loaded && !failed}
      src={`${guideUrl}?${readerOptions}#studio`}
      onLoad={event => { setLoaded(true); setFailed(!event.currentTarget.contentDocument?.querySelector('#chapters')) }}
      onError={() => { setFailed(true); setLoaded(false) }} />
  </section>
}
