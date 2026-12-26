import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import JSZip from 'jszip'
import { buildNationalGtfsStore } from '../src/server/national-gtfs-store.mjs'
import { readProjectPreview } from '../src/server/project-preview-cache.mjs'

const folder = await fs.mkdtemp(path.join(os.tmpdir(), 'vigo-preview-cache-'))
try {
  const zip = new JSZip()
  zip.file('agency.txt', 'agency_name,agency_url,agency_timezone\nTest,https://example.com,America/New_York\n')
  zip.file('routes.txt', 'route_id,route_short_name,route_type\nr,1,3\n')
  zip.file('stops.txt', 'stop_id,stop_name,stop_lat,stop_lon\na,A,38.9,-77.0\nb,B,38.91,-77.0\n')
  zip.file('trips.txt', 'route_id,service_id,trip_id\nr,s,t\n')
  zip.file('stop_times.txt', 'trip_id,arrival_time,departure_time,stop_id,stop_sequence\nt,08:00:00,08:00:00,a,1\nt,08:10:00,08:10:00,b,2\n')
  zip.file('calendar.txt', 'service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\ns,1,1,1,1,1,1,1,20260101,20271231\n')
  const source = path.join(folder, 'feed.zip')
  await fs.writeFile(source, await zip.generateAsync({ type: 'nodebuffer' }))
  const store = path.join(folder, 'feed.sqlite')
  await buildNationalGtfsStore({ zipPath: source, outputPath: store })

  let builds = 0
  const mapPreview = { routes: [{ id: 'r' }], stops: [{ id: 'a' }, { id: 'b' }], stopPairs: [], coverage: { capped: false } }
  const build = async () => { builds += 1; return { routeMetrics: mapPreview.routes, stopMetrics: mapPreview.stops, mapPreview } }
  const request = { sourceScope: '', routeCount: 1, stopCount: 2, tripCount: 1 }
  const open = file => readProjectPreview(file, request, build)

  const built = await open(store)
  assert.equal(builds, 1)
  assert.deepEqual(await open(store), built, 'a saved preview is the one that was built')
  assert.equal(builds, 1)

  // A restored or moved City: same contents, new file, new times.
  const restored = path.join(folder, 'restored')
  await fs.mkdir(restored)
  for (const name of await fs.readdir(folder)) if (name.startsWith('feed.sqlite')) await fs.copyFile(path.join(folder, name), path.join(restored, name))
  const copy = path.join(restored, 'feed.sqlite')
  await fs.utimes(copy, new Date(), new Date(Date.now() + 60_000))
  assert.deepEqual(await open(copy), built)
  assert.equal(builds, 1, 'a copied City keeps its preview')

  // A write that keeps the size and restores the old times still counts.
  const before = await fs.stat(copy)
  const db = new DatabaseSync(copy)
  db.exec("UPDATE stops SET name='C' WHERE stop_id='b'")
  db.close()
  await fs.utimes(copy, before.atime, before.mtime)
  assert.equal((await fs.stat(copy)).size, before.size)
  await open(copy)
  assert.equal(builds, 2, 'a changed City rebuilds its preview')

  assert.equal((await readProjectPreview(copy, { ...request, tripCount: 2 }, build)).mapPreview, mapPreview)
  assert.equal(builds, 3, 'another request does not reuse it')
  const [saved] = (await fs.readdir(folder)).filter(name => name.includes('.studio-preview-'))
  await fs.writeFile(path.join(folder, saved), '{')
  assert.deepEqual(await open(store), built, 'a damaged file is rebuilt')
  assert.equal(builds, 4)
} finally {
  await fs.rm(folder, { recursive: true, force: true })
}
console.log('Saved City previews follow store contents, not file times.')
