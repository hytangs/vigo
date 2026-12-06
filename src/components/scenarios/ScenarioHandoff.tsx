import { ArrowUpRight } from 'lucide-react'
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
  useEffect(() => () => operation.current?.abort(), [])
  useEffect(() => { setNeedsFile(false); setFile(undefined); setStatus('') }, [feed?.id])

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
      if (event.data.type === 'vtfs-error') { setStatus('VTFS could not import the timetable. Save the ZIP to try a file import.'); abort.abort() }
    }
    window.addEventListener('message', listen, { signal: abort.signal })
    try {
      let source: Blob
      if (file) source = file
      else {
        const response = await fetch('/api/projects/' + encodeURIComponent(project.id) + '/vtfs-timetable?feedId=' + encodeURIComponent(feed.id), { signal: abort.signal })
        if (response.status === 404) { setNeedsFile(true); throw Error('Choose the original GTFS ZIP, then send it again.') }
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
        window.setTimeout(() => {
          if (!abort.signal.aborted) {
            setStatus('VTFS has not confirmed the import. Use Save ZIP for desktop or another VTFS address.')
            abort.abort()
          }
        }, 60000)
        return
      }
    } catch (error) {
      if (!abort.signal.aborted) setStatus(error instanceof Error ? error.message : 'Handoff failed.')
    } finally {
      if (!peer || !archive || abort.signal.aborted) abort.abort()
      const finish = () => { operation.current = null; setBusy(false) }
      if (abort.signal.aborted) finish()
      else abort.signal.addEventListener('abort', finish, { once: true })
    }
  }
  async function importEdits(input?: File) {
    if (!input || operation.current) return
    const abort = new AbortController()
    operation.current = abort
    setBusy(true)
    try {
      if (input.size > 4_000_000) throw Error('Choose a scenario return file under 4 MB.')
      const result = await apiJson<{ group: CityDataGroup; scenario: ScenarioDraft }>(
        '/api/projects/' + encodeURIComponent(project.id) + '/vtfs-return',
        { method: 'POST', signal: abort.signal, body: await input.text() })
      if (selectedProject().id !== project.id) return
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
    } catch (error) {
      if (!abort.signal.aborted) setStatus(error instanceof Error ? error.message : 'Could not import scenario edits.')
    } finally { operation.current = null; setBusy(false) }
  }
  return <details className="scenario-change-library">
    <summary><ArrowUpRight size={14} aria-hidden="true" /> Advanced edits in VTFS</summary>
    {feed ? <>
      {feeds.length > 1 && <label className="reach-field">Timetable<select value={feed.id} disabled={busy} onChange={e => choose(e.target.value)}>
        {feeds.map(entry => <option key={entry.id} value={entry.id}>{entry.name}</option>)}</select></label>}
      <p className="scenario-hint">Send this timetable and its VIGO scenario. VTFS edits the GTFS timetable.</p>
      {feed.handoff && <p className="scenario-hint">From VTFS · {feed.handoff.project}{feed.handoff.scenario && ' · ' + feed.handoff.scenario}</p>}
      {needsFile && <label className="reach-field">Original GTFS ZIP<input type="file" accept=".zip" disabled={busy} onChange={e => setFile(e.target.files?.[0])} /></label>}
      <button className="kit-button" type="button" disabled={busy} onClick={() => void send(true)}>Send to VTFS</button>{' '}
      <button className="kit-text-button" type="button" disabled={busy} onClick={() => void send(false)}>Save ZIP</button>
    </> : <p className="scenario-hint">Add a timetable to this scenario to edit it in VTFS.</p>}
    <label className="reach-field">Import VTFS scenario edits as a copy<input type="file" accept=".json" disabled={busy}
      onChange={e => { const picked = e.target.files?.[0]; e.target.value = ''; void importEdits(picked) }} /></label>
    {status && <p className="scenario-hint" role="status">{status}</p>}
  </details>
}
