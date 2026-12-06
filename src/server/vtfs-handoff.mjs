import { createHash } from 'node:crypto'
import { open } from 'node:fs/promises'
import { pipeline } from 'node:stream/promises'

// Serve only the original GTFS of a completed import. Uploaded sources may have
// been removed, and a file selected by path may have since been replaced.
export async function sendTimetableSource(response, feed, jobs) {
  const fingerprint = feed?.routingStore?.sourceFingerprint
  const job = jobs.find(job => job.kind === 'national-gtfs-import' && job.status === 'complete'
    && job.result?.feedId === feed?.id && job.result?.store?.sourceFingerprint === fingerprint)
  const filename = job?.sourcePath || job?.retrySourcePath
  const file = filename && await open(filename, 'r').catch(() => null)
  const unavailable = () => Object.assign(new Error('Choose the original GTFS ZIP for this timetable.'), { statusCode: 404 })
  if (!file) throw unavailable()
  try {
    const stat = await file.stat()
    if (!stat.isFile() || stat.size !== feed.fileSize) throw unavailable()
    const hash = createHash('sha256')
    for await (const chunk of file.createReadStream({ autoClose: false })) hash.update(chunk)
    if (hash.digest('hex') !== fingerprint) throw unavailable()
    response.writeHead(200, { 'Content-Type': 'application/zip', 'Content-Length': stat.size, 'Cache-Control': 'no-store' })
    await pipeline(file.createReadStream({ start: 0, autoClose: false }), response)
  } finally { await file.close() }
}

export function vtfsOrigin(value) {
  try {
    if (typeof value === 'string' && value.length > 2400) return
    const data = typeof value === 'string' ? JSON.parse(decodeURIComponent(value)) : value
    if (data?.app !== 'VTFS' || typeof data.project !== 'string' || !data.project.trim() || data.project.length > 160) return
    return { app: 'VTFS', project: data.project,
      ...(typeof data.scenario === 'string' && data.scenario.length <= 160 && { scenario: data.scenario }),
      ...(typeof data.sourceScenario === 'string' && data.sourceScenario.length <= 96 && { sourceScenario: data.sourceScenario }),
      ...(typeof data.sourceCity === 'string' && data.sourceCity.length <= 160 && { sourceCity: data.sourceCity }) }
  } catch { return undefined }
}
