import { ImportJobAction } from '../ImportJobAction'
import { quietMapLabel } from './presentation'
import { Activity, ArrowUpRight, ChevronDown, Download, FileArchive, Navigation2, Radio, TableProperties } from 'lucide-react'
import { useEffect, useRef, useState, type DragEvent, type ReactNode } from 'react'
import { desktopGtfsRepair, requestDesktopGtfsFile, requestDesktopOsmFile } from '../../app/desktopBridge'
import { getTableProfiles, hasOperationsData } from '../../app/projectState'
import type { RealtimeInspectRequest } from '../../app/realtime'
import { classNames, formatNumber, type FeedSummary, type JobRecord, type RealtimeSnapshot, type VigoProject } from '../../domain'
import { RealtimePanel } from '../RealtimePanel'

export type CityImportProps = {
  cityId?: string
  staticFeeds: VigoProject['feeds']
  osmDelete?: ReactNode
  isImporting: boolean
  isOsmImporting: boolean
  gtfsJob?: JobRecord
  osmJob?: JobRecord
  importMessage: string
  gtfsError?: string
  osmError?: string
  osmStreetReady: boolean
  osmStreetMessage: string
  osmAccessModel?: 'public' | 'authorized_endpoints'
  canPrepareAuthorizedAccess?: boolean
  realtimeSnapshot: RealtimeSnapshot | null
  realtimeMessage: string
  realtimeRequest: RealtimeInspectRequest | null
  isRealtimeLoading: boolean
  onFiles: (files: FileList | File[]) => void
  onNationalGtfsPath: (path: string) => void
  onNationalOsmPath: (path: string, privateAccess?: 'public' | 'endpoints') => void
  onOsmFiles: (files: FileList | File[], privateAccess?: 'public' | 'endpoints') => void
  onConnectRealtime: (request: RealtimeInspectRequest) => void
  onDisconnectRealtime: () => void
  onCancelGtfs: () => void
  onRetryGtfs: () => void
  onCancelOsm: () => void
  onRetryOsm: () => void
}

function GtfsRepair() {
  const open = desktopGtfsRepair()
  const [state, setState] = useState<'idle' | 'choosing' | 'opened' | 'unavailable'>('idle')
  const choose = async () => {
    if (!open || state === 'choosing') return
    setState('choosing')
    try { setState(await open() === 'opened' ? 'opened' : 'idle') }
    catch { setState('unavailable') }
  }
  return <aside className="city-gtfs-repair" aria-label="Timetable repair">
    <strong>Check the feed in VTFS</strong>
    <p>Review the ZIP and save corrections as a copy. Import the new ZIP here.</p>
    <div>
      {open ? <button type="button" className="import-job-action" onClick={choose} disabled={state === 'choosing'}>
        Open ZIP in VTFS <ArrowUpRight size={14} aria-hidden="true" />
      </button> : null}
      <a href="https://github.com/hytangs/vtfs/releases/latest" target="_blank" rel="noopener noreferrer">
        Get VTFS <ArrowUpRight size={14} aria-hidden="true" />
      </a>
    </div>
    <span role="status">{state === 'opened' ? 'If the feed did not open, use Import GTFS in VTFS.'
      : state === 'unavailable' ? 'Could not open VTFS. Install the app or use Import GTFS there.' : ''}</span>
  </aside>
}

export function ImportPanel(props: CityImportProps & { library?: (chooseGtfs: () => void) => ReactNode }) {
  const { staticFeeds, osmDelete, isImporting, isOsmImporting, gtfsJob, osmJob, importMessage, gtfsError, osmError,
    osmStreetReady, osmStreetMessage, realtimeSnapshot, realtimeMessage, realtimeRequest, isRealtimeLoading,
    onFiles, onNationalGtfsPath, onNationalOsmPath, onOsmFiles, onConnectRealtime, onDisconnectRealtime,
    onCancelGtfs, onRetryGtfs, onCancelOsm, onRetryOsm, library } = props
  const fileRef = useRef<HTMLInputElement>(null)
  const osmFileRef = useRef<HTMLInputElement>(null)
  const [dropMessage, setDropMessage] = useState('')
  const [privateAccess, setPrivateAccess] = useState<'public' | 'endpoints'>(props.osmAccessModel === 'authorized_endpoints' ? 'endpoints' : 'public')
  useEffect(() => {
    setDropMessage('')
    setPrivateAccess(props.osmAccessModel === 'authorized_endpoints' ? 'endpoints' : 'public')
  }, [props.cityId, props.osmAccessModel])
  const needsTimetable = privateAccess === 'endpoints' && !props.canPrepareAuthorizedAccess
  const chooseGtfs = () => {
    if (isImporting) return
    setDropMessage('')
    if (!requestDesktopGtfsFile(onNationalGtfsPath)) fileRef.current?.click()
  }
  const chooseOsm = () => {
    if (isOsmImporting || needsTimetable) return
    setDropMessage('')
    if (!requestDesktopOsmFile(path => onNationalOsmPath(path, privateAccess))) osmFileRef.current?.click()
  }
  const gtfsFailed = gtfsJob?.status === 'failed' || gtfsJob?.status === 'cancelled'
  const gtfsProblem = gtfsError || gtfsJob?.error || importMessage
  const showRepair = !isImporting && gtfsJob?.status !== 'cancelled' && (gtfsFailed || gtfsError)
    && /(?:\.txt\b|gtfs|feed|timetable|stop[_ ]times|calendar|trip_id|route_id|missing stops)/i.test(gtfsProblem)
    && !/(?:disk|storage|permission|ENOSPC|cancelled|timed out|worker exited|network error|out of memory)/i.test(gtfsProblem)
  const osmFailed = osmJob?.status === 'failed' || osmJob?.status === 'cancelled'
  const liveAttention = Boolean(realtimeMessage || realtimeSnapshot?.feeds?.some(feed => feed.error)
    || (realtimeSnapshot && realtimeSnapshot.freshness?.status !== 'fresh'))
  const liveLabel = isRealtimeLoading ? 'Connecting…' : liveAttention ? 'Needs attention' : realtimeSnapshot ? 'Connected' : 'Optional'
  function handleDrop(event: DragEvent<HTMLElement>) {
    event.preventDefault()
    const files = event.dataTransfer.files
    if (!files.length) return
    setDropMessage('')
    if (files.length > 1) {
      setDropMessage('Drop one file at a time. Start with a GTFS ZIP, then add the street network.')
    } else if (/\.pbf$/i.test(files[0].name)) {
      if (isOsmImporting) setDropMessage('Wait for street preparation to finish.')
      else if (needsTimetable) setDropMessage('Prepare a timetable before adding authorized endpoints.')
      else if (osmStreetReady) setDropMessage('To change the shared street network, choose Replace and select the PBF.')
      else onOsmFiles(files, privateAccess)
    } else if (/\.zip$/i.test(files[0].name)) {
      if (isImporting) setDropMessage('Wait for timetable preparation to finish.')
      else onFiles(files)
    } else setDropMessage('Choose a GTFS ZIP or an OpenStreetMap PBF.')
  }
  return <section className="import-panel city-data-import" aria-label="City sources" onDragOver={event => event.preventDefault()} onDrop={handleDrop}>
    {dropMessage ? <div className="city-import-status" role="status"><span>{dropMessage}</span><button type="button" className="button button-secondary" onClick={() => setDropMessage('')}>Dismiss</button></div> : null}
    <input ref={fileRef} hidden type="file" accept=".zip,application/zip" onChange={event => {
      if (event.currentTarget.files) onFiles(event.currentTarget.files)
      event.currentTarget.value = ''
    }} />
    {library ? library(chooseGtfs) : <button type="button" className={classNames('drop-zone', isImporting && 'is-working')} onClick={chooseGtfs} disabled={isImporting}>
      <FileArchive size={22} /><span><strong>Add timetable</strong><span>Choose or drop a GTFS ZIP</span></span>
    </button>}
    {isImporting || gtfsFailed || gtfsError ? <div className="city-import-status" role="status">
      <span>{gtfsProblem || (isImporting ? 'Preparing timetable…' : 'Timetable preparation did not finish.')}</span>
      <ImportJobAction running={isImporting} label={isImporting ? 'Cancel timetable preparation' : gtfsError ? 'Choose file' : 'Retry'} onClick={isImporting ? onCancelGtfs : gtfsError ? chooseGtfs : onRetryGtfs} />
    </div> : null}
    {showRepair ? <GtfsRepair key={gtfsJob?.id ?? props.cityId} /> : null}
    <section className="city-shared-data" aria-label="Shared City data">
      <div className={classNames('osm-import-strip', osmStreetReady && 'has-osm')}>
        <Navigation2 size={19} aria-hidden="true" />
        <span className="city-shared-copy"><strong>Street network</strong><small>{isOsmImporting ? 'Preparing…' : osmFailed || osmError ? 'Needs attention' : osmStreetReady ? 'Shared by all groups' : 'Choose or drop an OSM PBF'}</small></span>
        <button type="button" onClick={chooseOsm} disabled={isOsmImporting || needsTimetable}>{osmStreetReady ? 'Replace' : 'Add streets'}</button>
        {osmDelete}
        <input ref={osmFileRef} hidden type="file" accept=".osm.pbf,.pbf,application/octet-stream" onChange={event => {
          if (!needsTimetable && event.currentTarget.files) onOsmFiles(event.currentTarget.files, privateAccess)
          event.currentTarget.value = ''
        }} />
      </div>
      <div className="city-walking-access">
        <label>Pedestrian access
          <select aria-label="Pedestrian access" aria-describedby="pedestrian-access-note" value={privateAccess} disabled={isOsmImporting}
            onChange={event => setPrivateAccess(event.target.value as 'public' | 'endpoints')}>
            <option value="public">Public paths only</option>
            <option value="endpoints" disabled={!props.canPrepareAuthorizedAccess}>Authorized endpoints</option>
          </select>
        </label>
        <small id="pedestrian-access-note">{privateAccess === 'endpoints'
          ? 'Use private paths only at trip ends. Locked gates and conditional closures stay closed.'
          : 'Use public paths. An unrestricted gate follows the path’s permission.'}
          {!props.canPrepareAuthorizedAccess ? ' Prepare a timetable to enable authorized endpoints.' : ''}
          {osmStreetReady ? ` Current network: ${props.osmAccessModel === 'authorized_endpoints' ? 'authorized endpoints' : 'public paths only'}. Choose Replace to apply a change.` : ''}
        </small>
      </div>
      {isOsmImporting || osmFailed || osmError ? <div className="city-import-status" role="status"><span>{osmError || osmStreetMessage || 'Preparing street network…'}</span>
        <ImportJobAction running={isOsmImporting} label={isOsmImporting ? 'Cancel street preparation' : osmError ? 'Choose file' : 'Retry'} onClick={isOsmImporting ? onCancelOsm : osmError ? chooseOsm : onRetryOsm} />
      </div> : null}
      <details className="city-live-disclosure">
        <summary><Radio size={19} aria-hidden="true" /><span>Live updates</span><small className={liveAttention ? 'city-data-warning' : undefined}>{liveLabel}</small><ChevronDown size={16} /></summary>
        <RealtimePanel staticFeeds={staticFeeds} snapshot={realtimeSnapshot} request={realtimeRequest} message={realtimeMessage}
          loading={isRealtimeLoading} onConnect={onConnectRealtime} onDisconnect={onDisconnectRealtime} />
      </details>
    </section>
    {!staticFeeds.length ? <details className="city-example-disclosure"><summary>Start with Boston <ChevronDown size={14} /></summary>
      <section className="network-import-example" aria-label="Boston example files">
        <p>Download, then add the files above.</p>
        <div>
          <a href="https://cdn.mbta.com/MBTA_GTFS.zip" target="_blank" rel="noopener noreferrer" download="MBTA_GTFS.zip"><Download size={16} /><span>MBTA timetable <small>GTFS ZIP</small></span></a>
          <a href="https://drive.google.com/uc?export=download&amp;id=1EiCPazDU8PNi2-swpe9poI2C5tOuJ-q7" target="_blank" rel="noopener noreferrer"><Download size={16} /><span>Boston streets <small>OSM PBF</small></span></a>
        </div>
      </section>
    </details> : null}
  </section>
}

export function EmptyOperationsStart({ project, onOpenNetwork, ...props }: Omit<CityImportProps, 'staticFeeds'> & { project: VigoProject; onOpenNetwork: () => void }) {
  const timetableReady = project.feeds.some((feed) => feed.routingStore?.status === 'ready')
  const steps = [
    { label: 'Timetable', detail: 'GTFS ZIP', state: timetableReady ? 'done' : props.isImporting ? 'working' : 'todo' },
    { label: 'Streets', detail: 'OSM extract', state: props.osmStreetReady ? 'done' : props.isOsmImporting ? 'working' : 'todo' },
  ] as const
  return <div className="workbench empty-workbench empty-intake">
    <section className="surface-source-intake" aria-labelledby="surface-source-intake-title">
      <div className="surface-source-intake-copy"><span className="eyebrow">City data</span>
        <h1 id="surface-source-intake-title">Set up {quietMapLabel(project.name)}</h1>
        <p>Add a timetable and a street network to begin.</p>
      </div>
      <ol className="city-setup-progress" aria-label="Setup progress">
        {steps.map((step, index) => <li key={step.label} data-state={step.state}>
          <b aria-hidden="true">{step.state === 'done' ? '✓' : index + 1}</b>
          <span><strong>{step.label}</strong><small>{step.state === 'done' ? 'Ready' : step.state === 'working' ? 'Preparing…' : step.detail}</small></span>
        </li>)}
        <li data-state={timetableReady && props.osmStreetReady ? 'done' : 'todo'}><b aria-hidden="true">{timetableReady && props.osmStreetReady ? '✓' : 3}</b><span><strong>Route</strong><small>{timetableReady && props.osmStreetReady ? 'Ready to open' : 'After both are ready'}</small></span></li>
      </ol>
      <ImportPanel {...props} staticFeeds={project.feeds} />
      {hasOperationsData(project) ? <button type="button" className="button button-primary" disabled={props.isImporting || props.isOsmImporting} onClick={onOpenNetwork}>Open network</button> : null}
    </section>
  </div>
}

export function FeedTables({
  activeFeed,
}: {
  activeFeed: FeedSummary
}) {
  const tableProfiles = getTableProfiles(activeFeed)
  const requiredTables = tableProfiles.filter((profile) => profile.role === 'required')
  const optionalTables = tableProfiles.filter((profile) => profile.role === 'optional')
  const requiredPresent = requiredTables.filter((profile) => profile.present).length
  const optionalPresent = optionalTables.filter((profile) => profile.present).length
  const tidesSignals = activeFeed.tides?.signals ?? []

  return (
    <section className="surface-panel feed-table-panel" aria-label="Source table inventory">
      <div className="panel-heading">
        <div>
          <h2>Tables</h2>
          <p>{requiredPresent}/{requiredTables.length} required · {optionalPresent}/{optionalTables.length} optional</p>
        </div>
        <TableProperties size={16} />
      </div>

      <div className="feed-table-list" role="list">
        {tableProfiles.map((profile) => (
          <div
            key={profile.name}
            className={classNames('feed-table-row', !profile.present && 'is-missing', profile.name.startsWith('TIDES') && 'is-tides')}
            role="listitem"
          >
            <span>
              <strong>{profile.name}</strong>
              <small>{profile.fields.length ? profile.fields.slice(0, 4).join(', ') : profile.present ? 'profiled' : 'not present'}</small>
            </span>
            <span className="feed-table-status">
              <em>{profile.role}</em>
              <b>{profile.present ? formatNumber(profile.rowCount) : 'Not in feed'}</b>
            </span>
          </div>
        ))}
      </div>

      {tidesSignals.length ? (
        <div className="tides-signal-strip">
          <Activity size={14} />
          <span>{tidesSignals.slice(0, 3).join(' / ')}</span>
        </div>
      ) : null}
    </section>
  )
}
