import crypto from 'node:crypto'
import fs from 'node:fs/promises'
import { readNationalGtfsStoreMetadata, sqliteStoreGeneration } from './gtfs/store-metadata.mjs'

const schema = 'vigo.studio.preview.v2'

// What the store holds, not where or when it was copied: its build, and the
// change counter SQLite advances on every later write. A City restored from a
// backup or moved to another disk keeps its preview.
function identity(storePath, request) {
  const { builtAt, sourceFingerprint } = readNationalGtfsStoreMetadata(storePath)
  return JSON.stringify([schema, builtAt, sourceFingerprint, sqliteStoreGeneration(storePath), request])
}

// The route and stop lists are the map's own, so the file keeps them once.
const opened = mapPreview => ({ routeMetrics: mapPreview.routes, stopMetrics: mapPreview.stops, mapPreview })

/** Optional, source-matched display data. Missing/stale caches never require a City rebuild. */
export async function readProjectPreview(storePath, request, build) {
  const source = identity(storePath, request)
  const scope = crypto.createHash('sha256').update(request.sourceScope || '').digest('hex').slice(0, 16)
  const file = `${storePath}.studio-preview-${scope}.json`
  try {
    const cached = JSON.parse(await fs.readFile(file, 'utf8'))
    if (cached.source === source && Array.isArray(cached.mapPreview?.routes) && Array.isArray(cached.mapPreview.stops)) {
      return opened(cached.mapPreview)
    }
  } catch { /* A display cache is disposable; the prepared database is authoritative. */ }
  const preview = await build(request)
  if (!preview || source !== identity(storePath, request)) return preview
  const temporary = `${file}.${crypto.randomUUID()}.tmp`
  try {
    await fs.writeFile(temporary, JSON.stringify({ source, mapPreview: preview.mapPreview }))
    await fs.rename(temporary, file)
  } catch { /* A read-only City still opens without a persistent display cache. */ }
  finally { await fs.rm(temporary, { force: true }).catch(() => {}) }
  return preview
}
