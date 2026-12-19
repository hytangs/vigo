import { ArrowUpRight, Download, FileInput } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import type { ScenarioDraft } from '../../reach'
import { useStudio } from '../../state/hooks'
import { selectedProject } from '../../state/scope'
import { desktopVtfsSender } from '../../app/desktopBridge'
import { apiJson } from '../../app/api'
import { maximumScenarios } from '../../app/scenarioLibrary'
import type { CityDataGroup } from '../../app/cityDataGroups'
import { activeCaseFeeds, scenarioLibrary } from '../../state/scenarios'
import { clock } from '../../state/clock'
import type { ScenarioSession } from '../../app/vtfsScenario'

const vtfsOrigin = 'http://127.0.0.1:4173'

function download(blob: Blob, name: string) {
  const url = URL.createObjectURL(blob)
  const link = document.createElement('a')
  link.href = url
  link.download = name
  link.click()
  window.setTimeout(() => URL.revokeObjectURL(url), 30000)
}

function FileAction({ label, accept, disabled, onPick }: {
  label: string
  accept: '.zip' | '.json'
  disabled: boolean
  onPick: (file: File) => void
}) {
  const input = useRef<HTMLInputElement>(null)
  return <>
    <button className="kit-text-button" type="button" disabled={disabled} onClick={() => input.current?.click()}>
      <FileInput size={14} aria-hidden="true" />{label}
    </button>
    <input hidden ref={input} type="file" accept={accept} aria-label={label} disabled={disabled} onChange={event => {
      const picked = event.target.files?.[0]
      event.target.value = ''
      if (picked) onPick(picked)
    }} />
  </>
}

export function ScenarioHandoff({ scenario }: { scenario: ScenarioDraft }) {
  const project = useStudio(selectedProject)
  const selection = useStudio(activeCaseFeeds)
  const feeds = project.feeds.filter(feed => selection.feedIds.includes(feed.id))
  const [chosen, choose] = useState('')
  const feed = feeds.find(entry => entry.id === chosen) ?? feeds[0]
  const [status, setStatus] = useState('')
  const [busy, setBusy] = useState(false)
  const [needsFile, setNeedsFile] = useState(false)
  const [file, setFile] = useState<File>()
  const operation = useRef<AbortController | null>(null)
  useEffect(() => {
    setNeedsFile(false)
    setFile(undefined)
    setStatus('')
    return () => operation.current?.abort()
  }, [feed?.id])

  async function send(direct: boolean) {
    if (!feed || !selection.group || operation.current) return
    const abort = new AbortController()
    operation.current = abort
    setBusy(true)
    setStatus('Preparing the timetable…')
    const session: ScenarioSession = { schema: 'vigo.vtfs.scenario.v1', city: { id: project.id, name: project.name },
      scenario, group: selection.group, feed: { id: feed.id, name: feed.name }, serviceDate: clock.get().serviceDate }
    // A separate VTFS window accepts the file only after identifying its origin and session.
    const token = crypto.randomUUID()
    const native = direct && desktopVtfsSender()
    const peer = direct && !native && location.protocol !== 'vigo:' ? window.open(vtfsOrigin + '/#vigo-handoff=' + token, '_blank') : null
    let ready = false
    let archive: Blob | undefined
    const name = (scenario.name + ' - ' + feed.name).replace(/[^\p{L}\p{N} ._-]/gu, '-').slice(0, 140) + '.zip'
    const deliver = () => { if (ready && archive) peer?.postMessage({ type: 'vigo-scenario-file', token, name, file: archive }, vtfsOrigin) }
    const listen = (event: MessageEvent) => {
      if (!peer || event.source !== peer || event.origin !== vtfsOrigin || event.data?.token !== token) return
      if (event.data.type === 'vtfs-ready') { ready = true; deliver() }
      if (event.data.type === 'vtfs-imported') { setStatus('Opened in VTFS.'); abort.abort() }
      if (event.data.type === 'vtfs-error') { setStatus('VTFS couldn’t open this timetable. Try Save ZIP.'); abort.abort() }
    }
    window.addEventListener('message', listen, { signal: abort.signal })
    let timeout: number | undefined
    abort.signal.addEventListener('abort', () => {
      window.clearTimeout(timeout)
      operation.current = null
      setBusy(false)
    }, { once: true })
    try {
      let source: Blob
      if (file) source = file
      else {
        const response = await fetch('/api/projects/' + encodeURIComponent(project.id) + '/vtfs-timetable?feedId=' + encodeURIComponent(feed.id), { signal: abort.signal })
        if (response.status === 404) {
          setNeedsFile(true)
          setStatus('This City has no source ZIP.')
          return
        }
        if (!response.ok) throw Error('Could not read the timetable from this City.')
        source = await response.blob()
      }
      const { scenarioArchive } = await import('../../app/vtfsScenario')
      archive = await scenarioArchive(source, feed, session)
      abort.signal.throwIfAborted()
      if (native) {
        setStatus(await native(new Uint8Array(await archive.arrayBuffer()), name.replace(/\.zip$/, '')))
      } else if (!peer) {
        download(archive, name)
        setStatus('Open the saved ZIP with Import GTFS in VTFS.')
      } else {
        setStatus('Waiting for local VTFS…')
        deliver()
        timeout = window.setTimeout(() => {
          setStatus('No reply from VTFS. Try Save ZIP.')
          abort.abort()
        }, 60000)
      }
    } catch (error) {
      if (!abort.signal.aborted) setStatus(error instanceof Error ? error.message : 'Handoff failed.')
    } finally {
      if (timeout === undefined) abort.abort()
    }
  }
  async function importEdits(input: File) {
    if (operation.current) return
    const abort = new AbortController()
    operation.current = abort
    setBusy(true)
    setStatus('Importing edits…')
    try {
      if (input.size > 4_000_000) throw Error('Choose a scenario return file under 4 MB.')
      const result = await apiJson<{ group: CityDataGroup; scenario: ScenarioDraft }>(
        '/api/projects/' + encodeURIComponent(project.id) + '/vtfs-return',
        { method: 'POST', signal: abort.signal, body: await input.text() })
      if (abort.signal.aborted || selectedProject().id !== project.id) return
      const live = scenarioLibrary()
      if (!['saved', 'unsaved', 'saving'].includes(live.saveState) || live.scenarioDrafts.length >= maximumScenarios) throw Error('A writable scenario slot is required.')
      const groups = live.grouping.value.groups
      const match = groups.find(g => g.id === result.group.id && g.feedIds.length === result.group.feedIds.length && g.feedIds.every(id => result.group.feedIds.includes(id)))
      if (!match && groups.length >= 64) throw Error('The City has reached its timetable group limit.')
      const groupId = match?.id ?? 'network-' + result.scenario.id
      if (!match) live.grouping.saveGroup(groupId, result.group.name, result.group.feedIds)
      live.setScenarioDrafts(current => [...current, { ...result.scenario, groupId }])
      live.setActiveScenarioId(result.scenario.id)
      live.setActiveScenarioChangeId('')
      setStatus('')
    } catch (error) {
      if (!abort.signal.aborted) setStatus(error instanceof Error ? error.message : 'Could not import scenario edits.')
    } finally { operation.current = null; setBusy(false) }
  }
  const unavailable = busy || (needsFile && !file)
  return <details className="studio-disclosure scenario-handoff">
    <summary>Edit in VTFS</summary>
    <div className="scenario-handoff-body">
      {feed && <>
        {feeds.length > 1 && <label className="reach-field">Timetable
          <select value={feed.id} disabled={busy} onChange={event => choose(event.target.value)}>
            {feeds.map(entry => <option key={entry.id} value={entry.id}>{entry.name}</option>)}
          </select>
        </label>}
        {feed.handoff && <p className="scenario-hint">From VTFS · {feed.handoff.project}{feed.handoff.scenario && ' · ' + feed.handoff.scenario}</p>}
        {needsFile && <>
          <FileAction label={file ? 'Change GTFS ZIP' : 'Choose original GTFS ZIP'} accept=".zip" disabled={busy}
            onPick={picked => { setFile(picked); setStatus('') }} />
          {file && <p className="scenario-hint">{file.name}</p>}
        </>}
        <div className="scenario-handoff-actions">
          <button className="kit-button" type="button" disabled={unavailable} onClick={() => void send(true)}>
            Send to VTFS<ArrowUpRight size={14} aria-hidden="true" />
          </button>
          <button className="kit-button" type="button" disabled={unavailable} onClick={() => void send(false)}>
            <Download size={14} aria-hidden="true" />Save ZIP
          </button>
        </div>
      </>}
      <FileAction label="Import edits as a copy" accept=".json" disabled={busy} onPick={importEdits} />
      <p className="scenario-hint" role="status">{status}</p>
    </div>
  </details>
}
