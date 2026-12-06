import JSZip from 'jszip'
import Papa from 'papaparse'
import type { FeedSummary } from '../domain'
import type { ScenarioDraft } from '../reach'
import type { CityDataGroup } from './cityDataGroups'

export type ScenarioSession = {
  schema: 'vigo.vtfs.scenario.v1'
  city: { id: string; name: string }
  scenario: ScenarioDraft
  group: CityDataGroup
  feed: { id: string; name: string }
  serviceDate: string
}

export async function scenarioArchive(source: Blob, feed: FeedSummary, session: ScenarioSession) {
  const bytes = await source.arrayBuffer()
  const store = feed.routingStore
  const expected = store?.sourceStores?.length
    ? store.sourceStores.find(source => source.scope === feed.id)?.sourceFingerprint
    : store?.sourceFingerprint
  if (!expected) throw Error('This timetable has no recorded source fingerprint. Import its original GTFS ZIP in City data.')
  const digest = Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256', bytes)), byte => byte.toString(16).padStart(2, '0')).join('')
  if (digest !== expected) throw Error('That ZIP differs from the timetable imported into this City.')
  const archive = await JSZip.loadAsync(bytes)
  const agencies = archive.file(/^(?!__MACOSX\/)(?:.*\/)?agency\.txt$/)
  if (agencies.length !== 1) throw Error('VTFS needs one GTFS dataset per ZIP.')
  const root = agencies[0].name.slice(0, -'agency.txt'.length)
  archive.file(root + 'vigo-scenario.json', JSON.stringify(session))
  const fields = ['id', 'name', 'kind', 'startMinutes', 'endMinutes', 'headwayMinutes', 'averageSpeedKph', 'bidirectional']
  archive.file(root + 'vigo_changes.txt', Papa.unparse({ fields, data: session.scenario.interventions }))
  return archive.generateAsync({ type: 'blob', compression: 'DEFLATE', mimeType: 'application/zip' })
}
