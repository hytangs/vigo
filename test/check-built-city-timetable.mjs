// A City prepared from raw GTFS in one build keeps its whole timetable in
// project.sqlite, the store of its only feed. Studio must never combine another
// feed with it (that dropped a real City's timetable), and once Studio replaces
// or removes that store, the build's network.json must stop describing it.
import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { promisify } from 'node:util'
import { startInMemoryVigoApi } from './helpers/in-memory-vigo-api.mjs'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'

const execFileAsync = promisify(execFile)
const repositoryRoot = path.resolve(import.meta.dirname, '..')
const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'vigo-built-timetable-'))
const cities = path.join(directory, 'cities')
let runtime
try {
  const inputs = await writeCliFixtureInputs(directory)
  const railPath = path.join(directory, 'rail.zip')
  const busPath = path.join(directory, 'bus.zip')
  await fs.copyFile(inputs.gtfsPath, railPath)
  await fs.copyFile(inputs.gtfsPath, busPath)
  const build = (project, feeds) => execFileAsync(process.execPath, [
    path.join(repositoryRoot, 'scripts/rebuild-vigo-project-from-raw.mjs'),
    `--project=${project}`,
    ...feeds.map((feed) => `--gtfs=${feed}`),
    `--osm=${inputs.osmPath}`,
    '--sequential-raw-build',
  ], { env: { ...process.env, VIGO_PROJECTS_ROOT: cities }, maxBuffer: 4 * 1024 * 1024, timeout: 120_000 })
  await build('built', [`rail:${railPath}`, `bus:${busPath}`])
  await build('solo', [`rail:${railPath}`])
  const meta = (id) => path.join(cities, id, '.vigo')
  // The build manifest a sealed City carries beside project.sqlite.
  for (const id of ['built', 'solo']) {
    await fs.writeFile(path.join(meta(id), 'network.json'), JSON.stringify({ schemaVersion: 'vigo.city.v1', kind: 'fixture', routingStore: { fileName: 'project.sqlite' } }))
  }

  runtime = await startInMemoryVigoApi({ repositoryRoot, environment: {
    VIGO_CONFIG_DIR: path.join(directory, 'config'), VIGO_PROJECTS_DIR: cities,
  } })
  const request = async (url, method = 'GET', body, status = 200) => {
    const response = await runtime.fetch(url, { method, headers: { 'content-type': 'application/json' }, ...(body ? { body: JSON.stringify(body) } : {}) })
    const result = await response.json()
    assert.equal(response.status, status, `${method} ${url}: ${JSON.stringify(result)}`)
    return result
  }
  const waitForJob = async (base, job) => {
    const deadline = Date.now() + 90_000
    while (['running', 'queued'].includes(job.status) && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 30))
      job = (await request(`${base}/national-gtfs-job?jobId=${job.id}`)).job
    }
    assert.equal(job.status, 'complete', JSON.stringify(job))
    return job
  }
  const digest = async (file) => createHash('sha256').update(await fs.readFile(file)).digest('hex')
  const snapshot = async (id) => ({
    project: await fs.readFile(path.join(meta(id), 'project.json'), 'utf8'),
    store: await digest(path.join(meta(id), 'routing', 'project.sqlite')),
    routing: (await fs.readdir(path.join(meta(id), 'routing'))).sort(),
    manifest: await fs.readFile(path.join(meta(id), 'network.json'), 'utf8'),
  })

  // 1. Adding a GTFS to a built City is refused before anything changes.
  const city = (await request('/api/projects/built')).project
  assert.equal(city.feeds.length, 1)
  const builtFeed = city.feeds[0]
  assert.equal(builtFeed.routingStore.fileName, 'project.sqlite')
  const untouched = await snapshot('built')
  const refused = await request('/api/projects/built/national-gtfs-import', 'POST', { sourcePath: inputs.gtfsPath }, 409)
  assert.match(refused.error, /prepared as one combined file/)
  assert.match(refused.error, /Import (bus\.zip, rail\.zip|rail\.zip, bus\.zip) as separate feeds/, 'The refusal names the source ZIPs to import')
  assert.deepEqual(await snapshot('built'), untouched, 'A refused import leaves the built City unchanged')
  await request('/api/projects/solo/national-gtfs-import', 'POST', { sourcePath: inputs.gtfsPath }, 409)

  // 2. A City that already holds a built timetable beside other feeds (what an
  // import did before this fix) refuses merges and deletions that would drop it.
  const { project: plain } = await request('/api/projects', 'POST', { name: 'Separate feeds' }, 201)
  const plainBase = `/api/projects/${plain.id}`
  await waitForJob(plainBase, (await request(`${plainBase}/national-osm-import`, 'POST', { sourcePath: inputs.osmPath }, 202)).job)
  const extras = []
  for (let index = 0; index < 2; index++) {
    const { job } = await request(`${plainBase}/national-gtfs-import`, 'POST', { sourcePath: inputs.gtfsPath, preloadServiceDate: '2026-07-16' }, 202)
    extras.push((await waitForJob(plainBase, job)).result.feedId)
  }
  const plainProject = JSON.parse(await fs.readFile(path.join(meta(plain.id), 'project.json'), 'utf8'))
  const builtProject = JSON.parse(untouched.project)
  for (const feedId of extras) {
    for (const name of await fs.readdir(path.join(meta(plain.id), 'routing'))) {
      if (name.startsWith(`${feedId}.sqlite`)) await fs.copyFile(path.join(meta(plain.id), 'routing', name), path.join(meta('built'), 'routing', name))
    }
    builtProject.feeds.push(plainProject.feeds.find((feed) => feed.id === feedId))
  }
  await fs.writeFile(path.join(meta('built'), 'project.json'), JSON.stringify(builtProject, null, 2))
  const mixed = await snapshot('built')
  const conflict = await request('/api/projects/built/national-routing-merge', 'POST', {}, 409)
  assert.match(conflict.error, /prepared as one combined file/)
  await request('/api/projects/built/city-source', 'DELETE', { kind: 'gtfs', feedId: extras[0], confirmation: extras[0] }, 409)
  assert.deepEqual(await snapshot('built'), mixed, 'Refused merges and deletions leave the City unchanged')

  // 3. Deleting the built timetable itself is allowed: the remaining feeds are
  // combined and the build manifest is retired, not left describing a new store.
  const removed = (await request('/api/projects/built/city-source', 'DELETE', { kind: 'gtfs', feedId: builtFeed.id, confirmation: builtFeed.id })).city
  assert.deepEqual(removed.feeds.map((feed) => feed.id).sort(), [...extras].sort())
  await assert.rejects(fs.access(path.join(meta('built'), 'network.json')))
  assert.equal(await fs.readFile(path.join(meta('built'), 'network.built.json'), 'utf8'), untouched.manifest)
  await waitForJob('/api/projects/built', removed.jobs.find((job) => job.kind === 'national-gtfs-merge'))
  const combined = (await request('/api/projects/built')).project
  assert.equal(combined.routingStore.status, 'ready')
  assert.deepEqual(combined.routingStore.sourceStores.map((source) => source.scope).sort(), [...extras].sort())

  // 4. Replacing a built City's whole schedule is deliberate: it proceeds and
  // retires the manifest of the store it replaced.
  const { job: replacement } = await request('/api/projects/solo/national-gtfs-import', 'POST', { sourcePath: inputs.gtfsPath, replaceProjectSchedule: true, preloadServiceDate: '2026-07-16' }, 202)
  const replaced = await waitForJob('/api/projects/solo', replacement)
  const solo = (await request('/api/projects/solo')).project
  assert.deepEqual(solo.feeds.map((feed) => feed.id), [replaced.result.feedId])
  assert.equal(solo.routingStore.status, 'ready')
  await assert.rejects(fs.access(path.join(meta('solo'), 'network.json')))
  await fs.access(path.join(meta('solo'), 'network.built.json'))

  console.log('Built City timetable passed: imports, merges and deletions that would drop a combined built timetable are refused unchanged; deleting it or replacing the schedule retires network.json.')
} catch (error) {
  console.error(runtime?.log().slice(-6000))
  throw error
} finally {
  await runtime?.stop()
  await fs.rm(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}
