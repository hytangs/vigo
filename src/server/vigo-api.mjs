import { sendTimetableSource, vtfsOrigin } from './vtfs-handoff.mjs'
import { searchStudioAddresses } from './studio-address-search.mjs'
import { studioWheelchairAccessibility, studioWheelchairAvailability, studioWheelchairSelection } from './studio-wheelchair.mjs'
import { buildStudioWheelchair, wheelchairBuildSources } from './studio-wheelchair-build.mjs'
import { cityCaseFeedIds, assertCaseRouteSources } from './gtfs/source-selection.mjs'
import packageJson from '../../package.json' with { type: 'json' }
import { NationalRouteWorkerPool, makeAbortError, maxNationalRouteWorkerStores } from './runtime/route-worker-pool.mjs'
import { NativeCityUnavailableError, NativeQueryError, NativeRuntime, PresentedRoute, nativeLayout } from './runtime/native-runtime.mjs'
import { createRetiredRouting } from './runtime/retired-routing.mjs'
import { decorateRoutingPlan, nativeRouteRequest, onServiceDate, presentedStudioBody, studioBlockedResponse, studioPresentation, studioRouteResponse } from './studio-route-plans.mjs'
import { nativePreliminaryRequest, nativeReachRangeRequest, nativeSurface, plannedService, studioReachRange } from './studio-reach-ranges.mjs'
import { nativeStoreContext } from './native-store-context.mjs'

import { AsyncLocalStorage } from 'node:async_hooks'
import crypto from 'node:crypto'
import { constants, createReadStream, existsSync } from 'node:fs'
import fs from 'node:fs/promises'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { jobProgressUpdate } from './runtime/job-progress.mjs'
import { DatabaseSync } from 'node:sqlite'
import { Duplex, PassThrough } from 'node:stream'
import { PreparationProcess } from './runtime/preparation-process.mjs'
import { createAgencyService } from './agency-api.mjs'
import { readProjectPreview } from './project-preview-cache.mjs'
import { applyLocalCors, assertLocalBindHost, localRequestAccess } from './local-http-security.mjs'
import {
  disposeNationalGtfsStore,
  nationalFeedSummary,
  readNationalGtfsStoreMetadata,
  removeNationalGtfsOsmStopTransfers,
} from './national-gtfs-store.mjs'
import { describeNativePlaces, prepareNativeResultRendering } from './native-routing-kernel.mjs'
import { readNationalOsmStoreMetadata } from './national-osm-store.mjs'
import { readLocalBasemap, localBasemapBudgets } from './local-basemap-store.mjs'
import { networkSignatureVersion } from './network-signature.mjs'
import { renderNativeLocalBasemapTile } from './native-routing-kernel.mjs'
import { routingMinute } from './number-utils.mjs'
import { compactReachResult, compileReachScenario, computeReachResult, reachPlace } from './reach.mjs'
import { normalizeScenarioLibrary, readScenarioLibrary, scenarioLibraryFileName, writeScenarioLibrary } from './scenario-library.mjs'
import { inspectRealtimeFeed } from './realtime-inspector.mjs'
import { normalizeRoutingDataRequest } from './routing-data-mode.mjs'
import { resolveDepartNowRequest } from './routing-depart-now.mjs'
import { normalizeRoutingPointIdentities } from './routing-point-identity.mjs'
import { hydrateScenarioRouteServices } from './scenario-services.mjs'
import { resolveServiceDay, serviceDayForDate } from './service-day.mjs'
import { createStreetPreparationManager, prepareStreetsInWorker } from './street-preparation.mjs'
import { allocateProjectTransportAtlasBudgets, compactTransportPreview } from './transport-atlas.mjs'
import { bundleNetworkScope, createTransitNetworkTiles, transitNetworkCatalog } from './transit-network-tiles.mjs'
import { readerBusyTimeoutMs } from './sqlite-readers.mjs'

const defaultHost = '127.0.0.1'
const defaultPort = 5179
const appVersion = packageJson.version
const host = (process.env.VIGO_HOST || defaultHost).trim() || defaultHost
const port = normalizePort(process.env.VIGO_PORT ?? process.env.VIGO_API_PORT, defaultPort)
const apiTransport = String(process.env.VIGO_API_TRANSPORT ?? 'tcp').trim().toLowerCase()
const unsafeNonLoopback = process.env.VIGO_UNSAFE_ALLOW_NON_LOOPBACK === '1'
// Tests only: while this file exists, a Studio route waits just before it
// reaches the native runtime, after writing `<file>.reached`.
const testRouteBarrier = process.env.VIGO_TEST_ROUTE_BARRIER ? path.resolve(process.env.VIGO_TEST_ROUTE_BARRIER) : ''
const staticRoot = process.env.VIGO_DIST_DIR ? path.resolve(process.env.VIGO_DIST_DIR) : ''
const envStorageRoot = process.env.VIGO_PROJECTS_DIR ? path.resolve(process.env.VIGO_PROJECTS_DIR) : ''
const maxJsonBodyBytes = Math.max(1e6, Math.min(64e6, Number(process.env.VIGO_MAX_JSON_BODY_BYTES) || 8e6))
const maxSourceUploadBytes = Math.max(1e9, Number(process.env.VIGO_MAX_SOURCE_UPLOAD_BYTES) || 8e9)

const configSchemaVersion = 'vigo.config.v1'
const projectSchemaVersion = 'vigo.project.v1'
const artifactSchemaVersion = 'vigo.artifact.v1'
const jobSchemaVersion = 'vigo.job.v2'
const routingStatusSchemaVersion = 'vigo.routing.status.v1'
const maxTransportStopPairs = 2_000
const nationalImportJobs = new Map()
const nationalImportProjects = new Map()
const projectWriteQueues = new Map()
const cityMaintenance = new Set()
const nationalPreviewRefreshes = new Map()
const gtfsRouteAnalysisCache = new Map()
const networkSignatureCache = new Map()
const transitNetworkTiles = createTransitNetworkTiles({ readProject })
const routingStoreSourceScopesCache = new Map()
const nationalJobProgressPersistedAt = new WeakMap()
const nationalRoutingServiceCoverageCache = new Map()
const nationalRoutingServiceCoverageCacheMaxEntries = 8

function defaultStorageRoot() {
  return path.join(os.homedir(), 'Documents', 'Vigo Projects')
}

function defaultConfigDir() {
  if (process.platform === 'darwin') return path.join(os.homedir(), 'Library', 'Application Support', 'VIGO')
  if (process.platform === 'win32') return path.join(process.env.APPDATA || os.homedir(), 'VIGO')
  return path.join(process.env.XDG_CONFIG_HOME || path.join(os.homedir(), '.config'), 'vigo')
}

function normalizeUserPath(value, fallback = defaultStorageRoot()) {
  const raw = String(value || fallback).trim() || fallback
  const expanded = raw === '~' || raw.startsWith('~/')
    ? path.join(os.homedir(), raw.slice(raw === '~' ? 1 : 2))
    : raw
  return path.resolve(expanded)
}

const configDir = process.env.VIGO_CONFIG_DIR ? path.resolve(process.env.VIGO_CONFIG_DIR) : defaultConfigDir()
const configFile = path.join(configDir, 'config.json')
let configLoadedFromDisk = false
let runtimeConfig = {
  schemaVersion: configSchemaVersion,
  storageRoot: envStorageRoot || defaultStorageRoot(),
  appearance: 'dark',
  accent: 'blue',
  basemap: 'offline',
  createdAt: '',
  updatedAt: '',
}
let storageRoot = normalizeUserPath(runtimeConfig.storageRoot)
let storageAccessRequired = process.platform === 'darwin' && !envStorageRoot

function storageStateFile() {
  return path.join(storageRoot, '.vigo-storage.json')
}

function normalizePort(value, fallback) {
  if (value === undefined || value === null || value === '') return fallback
  const parsed = Number(value)
  return Number.isInteger(parsed) && parsed >= 0 && parsed <= 65535 ? parsed : fallback
}

function isAbortError(error) {
  return error?.name === 'AbortError'
}

async function nationalRouteArtifactIdentity(filePath, kind = 'routing') {
  const resolvedPath = path.resolve(filePath)
  const stats = await fs.stat(resolvedPath, { bigint: true })
  if (!stats.isFile()) throw new Error(`${kind} store is not a file: ${resolvedPath}`)
  return {
    path: resolvedPath,
    storageGeneration: [
      stats.dev,
      stats.ino,
      stats.size,
      stats.mtimeNs,
      stats.ctimeNs,
    ].map(String).join(':'),
  }
}

async function cachedNationalRoutingServiceCoverage(storePath) {
  const identity = await nationalRouteArtifactIdentity(storePath)
  const cacheKey = [
    identity.path,
    identity.storageGeneration,
  ].join('\u0000')
  const retained = nationalRoutingServiceCoverageCache.get(cacheKey)
  if (retained) {
    nationalRoutingServiceCoverageCache.delete(cacheKey)
    nationalRoutingServiceCoverageCache.set(cacheKey, retained)
    return retained.coverage
  }

  const coverage = nationalRoutingServiceCoverage(storePath)
  for (const [key, entry] of nationalRoutingServiceCoverageCache) {
    if (entry.storePath === identity.path) nationalRoutingServiceCoverageCache.delete(key)
  }
  nationalRoutingServiceCoverageCache.set(cacheKey, { storePath: identity.path, coverage })
  while (nationalRoutingServiceCoverageCache.size > nationalRoutingServiceCoverageCacheMaxEntries) {
    nationalRoutingServiceCoverageCache.delete(nationalRoutingServiceCoverageCache.keys().next().value)
  }
  return coverage
}

// Each API request runs under the library that was open when it arrived, and
// so does every job, warm-up and continuation it starts (they inherit the
// async context). After a library switch, work begun under the previous
// library may finish what it is doing, but it can no longer open, query or
// prepare anything in either runtime: a City of the old library is never
// reopened, however late that work reaches a runtime.
const libraryScope = new AsyncLocalStorage()
let libraryGeneration = 0
function admitLibraryWork() {
  const scope = libraryScope.getStore()
  if (scope && scope.generation !== libraryGeneration) {
    throw new NativeCityUnavailableError('The Studio library changed while this work was running.')
  }
}

const nationalRouteWorkerPool = new NationalRouteWorkerPool(
  maxNationalRouteWorkerStores,
  new URL('./national-route-worker.mjs', import.meta.url),
  { admit: admitLibraryWork },
)
// Studio's queries run in the native runtime; the worker pool prepares City artifacts.
const nativeRuntime = new NativeRuntime({ admit: admitLibraryWork })

// Every routing file replacement goes through this fence (see retired-routing.mjs).
const withRetiredRouting = createRetiredRouting(nativeRuntime, nationalRouteWorkerPool)

const streetPreparationManager = createStreetPreparationManager({
  walking: (preparation) => prepareStudioStreets(preparation, false),
  driving: (preparation) => prepareStudioStreets(preparation, true),
  onJob: (job) => nationalImportJobs.set(job.id, job),
})

function now() {
  return new Date().toISOString()
}

function makeId(prefix) {
  return `${prefix}_${crypto.randomBytes(5).toString('hex')}`
}

// Every departure of a merged City names its feed five times, so new names are
// short. AnalysisOriginPicker recognizes this form.
async function newFeedId(projectId, feeds) {
  for (;;) {
    const id = `f${crypto.randomInt(10)}${crypto.randomInt(36 ** 3).toString(36).padStart(3, '0')}`
    if (!feeds.some((feed) => feed.id === id) && !await exists(routingStoreFile(projectId, id))) return id
  }
}

function slugify(value) {
  const slug = value
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')

  return slug || 'untitled-project'
}

function integralRoutingMinute(value, label, fallback = 8 * 60) {
  try { return routingMinute(value, label, fallback) }
  catch (error) { throw Object.assign(error, { statusCode: 400, code: 'invalid_routing_time' }) }
}

async function exists(target) {
  try {
    await fs.access(target)
    return true
  } catch {
    return false
  }
}

function normalizeAppearance(value) {
  return value === 'light' ? 'light' : 'dark'
}

function normalizeAccent(value) {
  return ['teal', 'blue', 'graphite'].includes(value) ? value : 'blue'
}

function normalizeBasemap(value) {
  return ['none', 'offline', 'minimal', 'streets', 'dark', 'terrain'].includes(value) ? value : 'offline'
}

async function loadRuntimeConfig() {
  if (envStorageRoot) {
    storageRoot = normalizeUserPath(envStorageRoot)
    runtimeConfig = {
      ...runtimeConfig,
      storageRoot,
      configuredAt: runtimeConfig.configuredAt || now(),
      updatedAt: runtimeConfig.updatedAt || now(),
    }
    return
  }

  if (!(await exists(configFile))) {
    storageRoot = normalizeUserPath(runtimeConfig.storageRoot)
    return
  }

  try {
    const stored = await readJson(configFile)
    configLoadedFromDisk = true
    runtimeConfig = {
      ...runtimeConfig,
      ...stored,
      schemaVersion: configSchemaVersion,
      storageRoot: normalizeUserPath(stored.storageRoot),
      appearance: normalizeAppearance(stored.appearance),
      accent: normalizeAccent(stored.accent),
      basemap: normalizeBasemap(stored.basemap),
    }
    storageRoot = runtimeConfig.storageRoot
    // Reading config is safe; do not probe a saved external library until the
    // user opens it. macOS may treat each ad-hoc build as a new application.
    storageAccessRequired = process.platform === 'darwin'
  } catch {
    storageRoot = normalizeUserPath(runtimeConfig.storageRoot)
  }
}

async function saveRuntimeConfig(config) {
  await writeJsonAtomic(configFile, config)
  configLoadedFromDisk = true
}

async function canWriteDirectory(directory) {
  const testFile = path.join(directory, `.vigo-write-test-${process.pid}-${Date.now()}`)
  try {
    await fs.mkdir(directory, { recursive: true })
    await fs.writeFile(testFile, 'ok')
    await fs.rm(testFile, { force: true })
    return { ok: true }
  } catch (error) {
    return {
      ok: false,
      error: error instanceof Error ? error.message : 'Storage folder is not writable.',
    }
  }
}

async function setupRequired() {
  if (storageAccessRequired) return !configLoadedFromDisk
  if (envStorageRoot || configLoadedFromDisk || await exists(storageStateFile())) return false
  const projects = await listProjectsRaw({ hydrate: false })
  return projects.length === 0
}

async function offlineStatus() {
  const appIndex = staticRoot ? path.join(staticRoot, 'index.html') : ''
  let storage = { ok: false, error: 'Open your saved library folder to allow access. Existing Cities remain in that folder.' }
  if (!storageAccessRequired) {
    try {
      await fs.access(storageRoot, constants.R_OK | constants.W_OK)
      storage = { ok: true, error: undefined }
    } catch (error) {
      storage = { ok: false, error: error instanceof Error ? error.message : 'Storage folder is unavailable.' }
    }
  }

  return {
    localServer: true,
    bundledApp: Boolean(staticRoot && await exists(appIndex)),
    storageWritable: storage.ok,
    storageError: storage.error,
    gtfsImport: true,
    offlineBasemap: true,
    remoteFeedUrlsRequireNetwork: true,
    realtimeUrlsRequireNetwork: true,
  }
}

async function configStatus() {
  return {
    schemaVersion: configSchemaVersion,
    configured: Boolean(envStorageRoot || configLoadedFromDisk || !storageAccessRequired && await exists(storageStateFile())),
    setupRequired: await setupRequired(),
    storageRoot,
    storageAccessRequired,
    defaultStorageRoot: defaultStorageRoot(),
    configFile,
    canChangeStorageRoot: !envStorageRoot,
    appearance: normalizeAppearance(runtimeConfig.appearance),
    accent: normalizeAccent(runtimeConfig.accent),
    basemap: normalizeBasemap(runtimeConfig.basemap),
    offline: await offlineStatus(),
  }
}

async function updateRuntimeConfig(body = {}) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    const error = new Error('Configuration must be a JSON object.')
    error.statusCode = 400
    throw error
  }
  const selectsFolder = Object.hasOwn(body, 'storageRoot')
  if (selectsFolder && (typeof body.storageRoot !== 'string' || !body.storageRoot.trim())) {
    const error = new Error('storageRoot must be a non-empty folder path.')
    error.statusCode = 400
    throw error
  }
  const timestamp = now()
  const nextConfig = {
    ...runtimeConfig,
    appearance: normalizeAppearance(body.appearance ?? runtimeConfig.appearance),
    accent: normalizeAccent(body.accent ?? runtimeConfig.accent),
    basemap: normalizeBasemap(body.basemap ?? runtimeConfig.basemap),
    updatedAt: timestamp,
  }
  if (!selectsFolder) {
    if (!envStorageRoot) await saveRuntimeConfig(nextConfig)
    runtimeConfig = nextConfig
    return configStatus()
  }

  const requestedStorageRoot = envStorageRoot ? storageRoot : normalizeUserPath(body.storageRoot)
  const writable = await canWriteDirectory(requestedStorageRoot)
  if (!writable.ok) {
    const error = new Error(writable.error || 'Storage folder is not writable.')
    error.statusCode = 400
    throw error
  }
  const openingLibrary = storageAccessRequired || requestedStorageRoot !== storageRoot
  if (requestedStorageRoot !== storageRoot) {
    // Switching library resets both runtimes: work admitted for the old
    // library is refused and cannot retry into it, and both keep serving.
    // Work of the old library that has not reached a runtime yet is refused
    // when it does (admitLibraryWork); this request continues in the new one.
    libraryGeneration += 1
    const scope = libraryScope.getStore()
    if (scope) scope.generation = libraryGeneration
    await Promise.all([nativeRuntime.reset(), nationalRouteWorkerPool.reset()])
    nationalRoutingServiceCoverageCache.clear()
    nationalPreviewRefreshes.clear()
    gtfsRouteAnalysisCache.clear()
  }
  nextConfig.storageRoot = requestedStorageRoot
  nextConfig.configuredAt = runtimeConfig.configuredAt || timestamp
  if (!envStorageRoot) await saveRuntimeConfig(nextConfig)
  runtimeConfig = nextConfig
  storageRoot = requestedStorageRoot
  storageAccessRequired = false
  if (openingLibrary) {
    stagingCleanupCompleted = false
    const cleanup = removeAbandonedStaging()
    storageMaintenance = cleanup.catch(() => {})
    await cleanup
  }
  await markStorageInitialized('configure-storage')
  return configStatus()
}

function assertStorageAccess() {
  if (!storageAccessRequired) return
  const error = new Error('Open the saved City library folder before accessing its contents.')
  error.statusCode = 409
  error.code = 'storage_access_required'
  throw error
}

async function ensureStorage() {
  assertStorageAccess()
  await fs.mkdir(storageRoot, { recursive: true })
}

function projectDir(projectId) {
  assertStorageAccess()
  if (!/^[a-zA-Z0-9][a-zA-Z0-9._-]*$/.test(projectId)) {
    const error = new Error('Project id is invalid.')
    error.statusCode = 400
    throw error
  }

  const resolvedPath = path.resolve(storageRoot, projectId)
  const relativePath = path.relative(storageRoot, resolvedPath)
  if (relativePath.startsWith('..') || path.isAbsolute(relativePath)) {
    const error = new Error('Project path is outside Vigo Projects.')
    error.statusCode = 400
    throw error
  }

  return resolvedPath
}

function projectMetaDir(projectId) {
  return path.join(projectDir(projectId), '.vigo')
}

function routingStoreFile(projectId, feedId) {
  return path.join(projectMetaDir(projectId), 'routing', `${feedId}.sqlite`)
}

function feedRoutingStoreFile(projectId, feed) {
  return path.join(
    projectMetaDir(projectId),
    'routing',
    path.basename(feed?.routingStore?.fileName || `${feed?.id}.sqlite`),
  )
}

function projectRoutingStoreFile(projectId, project) {
  return path.join(projectMetaDir(projectId), 'routing', path.basename(project.routingStore?.fileName || 'project.sqlite'))
}

function routingStoreSelection(projectId, project, requestedFeedId) {
  const projectStore = project.routingStore?.status === 'ready'
    ? projectRoutingStoreFile(projectId, project)
    : null
  const feed = project.feeds.find((item) => (
    item.id === requestedFeedId
    && item.routingStore?.status === 'ready'
  ))
  const feedStore = feed ? feedRoutingStoreFile(projectId, feed) : null
  return {
    projectStore,
    feed,
    // A requested feed must stay isolated when its own store is available.
    // The project store is reserved for the explicit bundle/project scope;
    // otherwise a multi-feed Reachability comparison could silently analyze the
    // merged timetable for every selected side.
    storePath: feedStore || projectStore,
  }
}

async function requireRoutingStore(projectId, project, requestedFeedId) {
  const selection = routingStoreSelection(projectId, project, requestedFeedId)
  if (!selection.storePath) {
    const timetableJobs = (project.jobs ?? []).filter(job => (
      ['national-gtfs-import', 'national-gtfs-merge'].includes(job.kind)
      && (!requestedFeedId || !job.feedId || job.feedId === requestedFeedId)
    ))
    const preparing = timetableJobs.find(job => ['queued', 'running'].includes(job.status))
    const latest = [...timetableJobs].sort((a, b) => String(b.createdAt ?? '').localeCompare(String(a.createdAt ?? '')))[0]
    const message = preparing
      ? `Timetable still preparing${preparing.phase ? `: ${preparing.phase}` : ''}. Wait for GTFS preparation to finish, then try again.`
      : latest?.status === 'failed' || latest?.status === 'cancelled'
        ? 'Timetable preparation did not finish. Retry the GTFS import in City data.'
        : 'No ready timetable is available. Add a GTFS ZIP in City data and wait for preparation to finish.'
    const error = new Error(message)
    error.statusCode = 409
    throw error
  }
  if (!await exists(selection.storePath)) {
    const error = new Error('The local routing store is missing. Rebuild the GTFS feed.')
    error.statusCode = 409
    throw error
  }
  return selection
}

async function routingStoreSourceScopes(storePath) {
  const storeStats = await fs.stat(storePath).catch(() => null)
  if (!storeStats?.isFile()) return []
  const cacheKey = [storePath, storeStats.size, storeStats.mtimeMs].join(':')
  const cached = routingStoreSourceScopesCache.get(cacheKey)
  if (cached) return cached

  let scopes = []
  const db = new DatabaseSync(storePath, { readOnly: true, timeout: readerBusyTimeoutMs })
  try {
    const hasMetadata = db.prepare(`
      SELECT 1 AS present
      FROM sqlite_master
      WHERE type='table' AND name='metadata'
    `).get()?.present === 1
    const sourceStoresValue = hasMetadata
      ? db.prepare("SELECT value FROM metadata WHERE key='sourceStores'").get()?.value
      : undefined
    const sourceStores = sourceStoresValue ? JSON.parse(sourceStoresValue) : []
    scopes = Array.isArray(sourceStores)
      ? [...new Set(sourceStores.map((source) => String(source?.scope || '').trim()).filter(Boolean))]
      : []
  } catch {
    scopes = []
  } finally {
    db.close()
  }

  routingStoreSourceScopesCache.set(cacheKey, scopes)
  while (routingStoreSourceScopesCache.size > 16) {
    routingStoreSourceScopesCache.delete(routingStoreSourceScopesCache.keys().next().value)
  }
  return scopes
}

async function feedRoutingStoreContext(projectId, project, feed) {
  const projectStorePath = project.routingStore?.status === 'ready'
    ? projectRoutingStoreFile(projectId, project)
    : ''
  const projectStoreReady = Boolean(projectStorePath) && await exists(projectStorePath)
  const declaredFeedStorePath = feed?.routingStore?.status === 'ready'
    ? feedRoutingStoreFile(projectId, feed)
    : ''
  const feedStoreReady = Boolean(declaredFeedStorePath) && await exists(declaredFeedStorePath)

  if (projectStoreReady) {
    if ((project.feeds ?? []).length === 1) {
      return { routingStore: project.routingStore, storePath: projectStorePath, sourceScope: '' }
    }
    const projectSourceScopes = await routingStoreSourceScopes(projectStorePath)
    if (projectSourceScopes.includes(feed.id)) {
      return { routingStore: project.routingStore, storePath: projectStorePath, sourceScope: feed.id }
    }
    if (feedStoreReady && path.resolve(declaredFeedStorePath) === path.resolve(projectStorePath)) {
      return { routingStore: feed.routingStore, storePath: projectStorePath, sourceScope: '' }
    }
  }

  if (feedStoreReady) {
    return { routingStore: feed.routingStore, storePath: declaredFeedStorePath, sourceScope: '' }
  }
  return null
}

function projectNationalRoutingStorePaths(projectId, project) {
  const storePaths = new Set()
  if (project?.routingStore?.status === 'ready') {
    storePaths.add(projectRoutingStoreFile(projectId, project))
  }
  for (const feed of project?.feeds ?? []) {
    if (feed?.routingStore?.status !== 'ready') continue
    storePaths.add(path.join(
      projectMetaDir(projectId),
      'routing',
      path.basename(feed.routingStore.fileName || `${feed.id}.sqlite`),
    ))
  }
  return [...storePaths]
}

function currentNationalRoutingServiceContext(date = new Date()) {
  const serviceDate = [
    date.getFullYear(),
    String(date.getMonth() + 1).padStart(2, '0'),
    String(date.getDate()).padStart(2, '0'),
  ].join('-')
  return {
    serviceDate,
    serviceDay: serviceDayForDate(serviceDate),
    // Exact service dates are the default. A representative timetable is used
    // only after the user explicitly requests the nearest available date.
    allowServiceDateFallback: false,
    requireCompleteServiceCoverage: true,
  }
}

function streetStoreFile(projectId) {
  return path.join(projectMetaDir(projectId), 'osm', 'street-index.sqlite')
}

function queryNumber(url, name) {
  const raw = url.searchParams.get(name)
  if (raw === null || raw.trim() === '') return null
  const value = Number(raw)
  return Number.isFinite(value) ? value : null
}

const maximumPlacePoints = 256

/**
 * Short place names for map points ("Washington St & Massachusetts Ave") from
 * the City's street names, named areas and stops. `points=lon,lat;lon,lat`;
 * no points only loads the City's place index so the first click is warm.
 */
async function describeProjectPlaces(projectId, url) {
  const project = await readProjectMetadata(projectId)
  const raw = String(url.searchParams.get('points') ?? '').trim()
  const points = raw ? raw.split(';').map((pair) => pair.split(',').map((value) => value.trim() ? Number(value) : NaN)) : []
  if (points.length > maximumPlacePoints || points.some((point) => point.length !== 2
    || !point.every(Number.isFinite) || Math.abs(point[0]) > 180 || Math.abs(point[1]) > 90)) {
    const error = new Error(`Place names take up to ${maximumPlacePoints} lon,lat points separated by semicolons.`)
    error.statusCode = 400
    throw error
  }
  // A street index being replaced is skipped; stops still name the point.
  const streetPath = project.osmStreetIndex?.status === 'ready' && !nationalImportProjects.get(projectId)?.has('osm')
    && await exists(streetStoreFile(projectId)) ? streetStoreFile(projectId) : ''
  const routingPath = project.routingStore?.status === 'ready' && await exists(projectRoutingStoreFile(projectId, project))
    ? projectRoutingStoreFile(projectId, project) : ''
  if (!streetPath && !routingPath) return { places: points.map(() => null) }
  return { places: await describeNativePlaces(streetPath, routingPath, points) }
}

async function readProjectBasemap(projectId, url) {
  const project = await readProjectMetadata(projectId)
  if (project.osmStreetIndex?.status !== 'ready' || !await exists(streetStoreFile(projectId))) {
    const error = new Error('This City has no ready OSM street index. Import an .osm.pbf file first.')
    error.statusCode = 409
    throw error
  }

  const requested = {
    west: queryNumber(url, 'west'),
    south: queryNumber(url, 'south'),
    east: queryNumber(url, 'east'),
    north: queryNumber(url, 'north'),
  }
  if (Object.values(requested).some((value) => value === null)) {
    const error = new Error('Local basemap requires west, south, east, and north.')
    error.statusCode = 400
    throw error
  }
  if (requested.east <= requested.west || requested.north <= requested.south) {
    const error = new Error('Local basemap bounds are invalid.')
    error.statusCode = 400
    throw error
  }

  // Generalized geometry and hard feature/vertex budgets keep overview queries
  // bounded without silently cropping the map to a 2.5-degree square.
  const bbox = {
    west: Math.max(-180, requested.west),
    south: Math.max(-85.051129, requested.south),
    east: Math.min(180, requested.east),
    north: Math.min(85.051129, requested.north),
  }
  if (bbox.west >= bbox.east || bbox.south >= bbox.north) {
    throw Object.assign(new Error('Local map bounds are outside the supported world extent.'), { statusCode: 400 })
  }
  const limitValue = Math.floor(queryNumber(url, 'limit') ?? localBasemapBudgets.features)
  const limit = Math.max(1, Math.min(localBasemapBudgets.features, limitValue))
  const runtimeGeometry = readLocalBasemap(streetStoreFile(projectId), bbox, { limit, zoom: queryNumber(url, 'zoom') ?? 12 })
  return {
    ...runtimeGeometry,
    metadata: {
      ...runtimeGeometry.metadata,
      requestedBbox: requested,
    },
  }
}

async function readJson(filePath) {
  return JSON.parse(await fs.readFile(filePath, 'utf8'))
}

// Windows refuses to replace a file while another handle has it open, such as
// a status read of the same job or a virus scan; such handles close within
// moments, so the replacement is retried briefly.
async function replaceFile(from, to) {
  for (let attempt = 1; ; attempt++) {
    try {
      return await fs.rename(from, to)
    } catch (error) {
      if (process.platform !== 'win32' || !['EPERM', 'EACCES', 'EBUSY'].includes(error.code) || attempt === 20) throw error
      await new Promise(resolve => setTimeout(resolve, 10 * attempt))
    }
  }
}

async function writeJsonAtomic(filePath, value, options = {}) {
  await fs.mkdir(path.dirname(filePath), { recursive: true })
  const tempPath = `${filePath}.${process.pid}.${Date.now()}.${makeId('tmp')}`
  try {
    await fs.writeFile(tempPath, `${options.pretty === false ? JSON.stringify(value) : JSON.stringify(value, null, 2)}\n`)
    await replaceFile(tempPath, filePath)
  } catch (error) {
    await fs.rm(tempPath, { force: true }).catch(() => {})
    throw error
  }
}

function projectVisibleManifest(project) {
  const feeds = (project.feeds ?? []).map((feed) => ({
    id: feed.id,
    name: feed.name,
    fileName: feed.fileName,
    provider: feed.provider,
    routeCount: Number(feed.routeCount ?? 0),
    stopCount: Number(feed.stopCount ?? 0),
    tripCount: Number(feed.tripCount ?? 0),
    routingStore: feed.routingStore
      ? {
        status: feed.routingStore.status,
        connectionCount: Number(feed.routingStore.connectionCount ?? 0),
        bytes: Number(feed.routingStore.bytes ?? 0),
        storedAt: `.vigo/routing/${feed.id}.sqlite`,
      }
      : null,
  }))
  const street = project.osmStreetIndex?.status === 'ready' ? project.osmStreetIndex : null

  return {
    schemaVersion: 'vigo.project.visible_manifest.v1',
    generatedAt: now(),
    project: {
      id: project.id,
      name: project.name,
      region: project.region,
      storagePath: projectDir(project.id),
    },
    summary: project.summary ?? summaryFromFeeds(project.feeds ?? [], {}),
    feeds,
    osmStreetIndex: street
      ? {
        fileName: street.fileName,
        sourceModel: street.sourceModel,
        sourceFingerprint: street.sourceFingerprint,
        nodeCount: Number(street.nodeCount ?? 0),
        edgeCount: Number(street.edgeCount ?? 0),
        bytes: Number(street.bytes ?? 0),
        storedAt: '.vigo/osm/street-index.sqlite',
      }
      : null,
    storageLayout: {
      implementationDirectory: '.vigo',
      routingStores: '.vigo/routing',
      osmStreetIndex: '.vigo/osm/street-index.sqlite',
      artifacts: '.vigo/artifacts',
    },
  }
}

function projectVisibleReadme(project, manifest) {
  const feedLines = manifest.feeds.length
    ? manifest.feeds.map((feed) => `- ${feed.name ?? feed.id}: ${feed.routeCount.toLocaleString()} routes, ${feed.stopCount.toLocaleString()} stops, ${feed.tripCount.toLocaleString()} trips, exact routing at \`${feed.routingStore?.storedAt ?? 'not stored'}\`.`).join('\n')
    : '- No GTFS feeds imported yet.'
  const osmLine = manifest.osmStreetIndex
    ? `OSM street index: ${manifest.osmStreetIndex.fileName}, ${manifest.osmStreetIndex.edgeCount.toLocaleString()} directed edges, stored at \`${manifest.osmStreetIndex.storedAt}\`.`
    : 'OSM street index: not loaded.'

  return `# ${project.name ?? project.id}

This is a VIGO local project stored on disk, not in browser session storage.

Most data lives under the hidden \`.vigo\` implementation folder so the app can keep SQLite routing and street indexes with project metadata. Finder may hide that folder by default; this visible README and \`DATA_MANIFEST.json\` are here so the project never looks empty.

${feedLines}

${osmLine}

Visible manifest: \`DATA_MANIFEST.json\`
Internal project metadata: \`.vigo/project.json\`
`
}

async function writeProjectVisibleFiles(project) {
  const manifest = projectVisibleManifest(project)
  const root = projectDir(project.id)
  await fs.mkdir(root, { recursive: true })
  await Promise.all([
    fs.writeFile(path.join(root, 'README.md'), projectVisibleReadme(project, manifest)),
    fs.writeFile(path.join(root, 'DATA_MANIFEST.json'), `${JSON.stringify(manifest, null, 2)}\n`),
  ])
}

async function readJsonRecords(dirPath) {
  if (!(await exists(dirPath))) return []

  const entries = await fs.readdir(dirPath, { withFileTypes: true })
  const records = []

  for (const entry of entries) {
    if (!entry.isFile() || !entry.name.endsWith('.json')) continue
    try {
      records.push(await readJson(path.join(dirPath, entry.name)))
    } catch {
      // One broken sidecar should not hide the whole project.
    }
  }

  return records
}

function mergeRecords(primary = [], secondary = []) {
  const seen = new Set()

  return [...primary, ...secondary].filter((record) => {
    if (!record?.id || seen.has(record.id)) return false
    seen.add(record.id)
    return true
  })
}

function summaryFromFeeds(feeds, fallback) {
  if (!feeds.length) return fallback

  return {
    feeds: feeds.length,
    routes: feeds.reduce((sum, feed) => sum + Number(feed.routeCount ?? 0), 0),
    stops: feeds.reduce((sum, feed) => sum + Number(feed.stopCount ?? 0), 0),
    transferCandidates: feeds.reduce((sum, feed) => sum + Number(feed.transferCandidates ?? 0), 0),
    qualityScore: Math.round(feeds.reduce((sum, feed) => sum + Number(feed.qualityScore ?? 0), 0) / feeds.length),
  }
}

function compactFeedMetadata(feed) {
  return {
    id: feed.id,
    name: feed.name,
    provider: feed.provider,
    versionLabel: feed.versionLabel,
    importedAt: feed.importedAt,
    source: feed.source,
    fileName: feed.fileName,
    fileSize: feed.fileSize,
    hash: feed.hash,
    ...(feed.handoff && { handoff: feed.handoff }),
    qualityScore: feed.qualityScore,
    routeCount: feed.routeCount,
    stopCount: feed.stopCount,
    tripCount: feed.tripCount,
    transferCandidates: feed.transferCandidates,
    requiredTables: feed.requiredTables,
    optionalTables: feed.optionalTables,
    tableProfiles: feed.tableProfiles,
    tides: feed.tides,
    warnings: feed.warnings ?? [],
    routingStore: feed.routingStore,
  }
}

function compactIndexedFeed(feed) {
  return {
    ...compactFeedMetadata(feed),
    routeMetrics: feed.routeMetrics ?? [],
    stopMetrics: feed.stopMetrics ?? [],
    mapPreview: feed.mapPreview ?? { routes: [], stops: [], stopPairs: [] },
  }
}

function compactRouteCatalog(routes) {
  return (routes ?? []).map((route) => ({
    ...route,
    coordinates: [],
    points: [],
    stopIds: [],
    scheduledTrips: undefined,
  }))
}

function compactFeedForClient(feed, { routingReady = false, budgets } = {}) {
  const hasMapPreview = Boolean(feed.mapPreview?.routes?.length || feed.mapPreview?.stops?.length)
  const stopPairs = feed.mapPreview?.stopPairs ?? []
  const transportStopPairs = stopPairs.length > maxTransportStopPairs ? stopPairs.slice(0, maxTransportStopPairs) : stopPairs
  const mapPreview = routingReady
    ? compactTransportPreview(feed.mapPreview, { routingReady: true, budgets })
    : feed.mapPreview
      ? {
      ...feed.mapPreview,
      stopPairs: transportStopPairs,
      coverage: feed.mapPreview.coverage
        ? {
          ...feed.mapPreview.coverage,
          stopPairsIndexed: feed.mapPreview.coverage.stopPairsIndexed ?? stopPairs.length,
          capped: Boolean(feed.mapPreview.coverage.capped || stopPairs.length > maxTransportStopPairs),
        }
        : undefined,
      }
      : undefined

  return {
    ...compactIndexedFeed(feed),
    routeMetrics: compactRouteCatalog(feed.routeMetrics?.length ? feed.routeMetrics : hasMapPreview ? feed.mapPreview.routes ?? [] : []),
    stopMetrics: hasMapPreview ? [] : feed.stopMetrics ?? [],
    mapPreview,
  }
}

function missingRoutingStoreWarning(feed) {
  return {
    id: 'routing-store-missing',
    severity: 'error',
    table: 'stop_times.txt',
    message: `${feed.fileName ?? feed.name ?? 'GTFS feed'} has no ready SQLite routing store. Re-import the source ZIP.`,
    rows: [feed.id ?? feed.fileName ?? 'feed'],
  }
}

async function normalizeFeedRoutingMetadata(projectId, feed, options = {}) {
  const routingStore = options.routingStore ?? feed?.routingStore
  const storePath = options.storePath ?? routingStoreFile(projectId, feed.id)
  if (routingStore?.status === 'ready' && await exists(storePath)) {
    try {
      readNationalGtfsStoreMetadata(storePath)
    } catch (error) {
      return {
        ...feed,
        routingStore: { ...routingStore, status: 'error', error: error.message },
        warnings: [
          ...(feed.warnings ?? []).filter((warning) => warning.id !== 'routing-store-missing'),
          { ...missingRoutingStoreWarning(feed), message: 'This timetable index is outdated or unreadable. Re-import the source GTFS ZIP.' },
        ],
      }
    }
    const storeStats = await fs.stat(storePath)
    return {
      ...feed,
      routingStore: { ...routingStore, bytes: storeStats.size },
      warnings: (feed.warnings ?? []).filter((warning) => warning.id !== 'routing-store-missing'),
    }
  }
  return {
    ...feed,
    routingStore: undefined,
    warnings: [
      ...(feed.warnings ?? []).filter((warning) => warning.id !== 'routing-store-missing'),
      missingRoutingStoreWarning(feed),
    ],
  }
}

async function refreshNationalFeedPreview(projectId, feed, options = {}) {
  if (feed?.routingStore?.status !== 'ready') return feed
  const routingStore = options.routingStore ?? feed?.routingStore
  if (routingStore?.status !== 'ready') return feed
  const storePath = options.storePath ?? routingStoreFile(projectId, feed.id)
  const storeStats = await fs.stat(storePath).catch(() => null)
  if (!storeStats?.isFile()) return feed

  const sourceScope = String(options.sourceScope || '')
  const cacheKey = [projectId, feed.id, sourceScope, storeStats.size, storeStats.mtimeMs, feed.routeCount, feed.tripCount].join(':')
  let refresh = nationalPreviewRefreshes.get(cacheKey)
  if (!refresh) {
    refresh = Promise.resolve().then(async () => {
      return readProjectPreview(storePath, { sourceScope, routeCount: feed.routeCount, stopCount: feed.stopCount, tripCount: feed.tripCount },
        request => nationalRouteWorkerPool.dispatch(storePath, 'gtfs-feed-preview', request))
    })
    nationalPreviewRefreshes.set(cacheKey, refresh)
    while (nationalPreviewRefreshes.size > 8) nationalPreviewRefreshes.delete(nationalPreviewRefreshes.keys().next().value)
  }

  try {
    const previewFields = await refresh
    return previewFields
      ? { ...feed, ...previewFields, routingStore: feed.routingStore ? { ...feed.routingStore, bytes: storeStats.size } : undefined }
      : feed
  } catch (error) {
    nationalPreviewRefreshes.delete(cacheKey)
    throw error
  }
}

async function gtfsAnalysisStoreContext(projectId, feedId) {
  const project = await readProjectMetadata(projectId)
  const feed = project.feeds.find((candidate) => candidate.id === feedId)
  if (!feed) {
    const error = new Error('The selected GTFS feed was not found in this project.')
    error.statusCode = 404
    throw error
  }
  const context = await feedRoutingStoreContext(projectId, project, feed)
  if (!context) {
    const error = new Error('The selected feed does not have a ready SQLite analysis store.')
    error.statusCode = 409
    throw error
  }
  return {
    feed,
    storePath: context.storePath,
    sourceScope: context.sourceScope,
  }
}

/**
 * The compact analyses of a feed's routes as response text, null for a route
 * the feed lacks. Studio's Network page asks for a City's whole day this way.
 */
async function analyzeGtfsRoutes(projectId, body, signal) {
  const feedId = String(body.feedId || '').trim()
  const routeIds = body.routeIds.map((id) => String(id ?? '').trim())
  if (!feedId || !routeIds.length || routeIds.length > 1000 || routeIds.some((id) => !id)) {
    const error = new Error('feedId and 1 to 1000 routeIds are required for GTFS route analysis.')
    error.statusCode = 400
    throw error
  }
  const context = await gtfsAnalysisStoreContext(projectId, feedId)
  const { json } = await nationalRouteWorkerPool.dispatch(context.storePath, 'gtfs-route-analysis', {
    routeIds, sourceScope: context.sourceScope, compact: true,
    serviceDate: String(body.serviceDate || '').trim() || undefined,
  }, signal)
  return `{"feedId":${JSON.stringify(context.feed.id)},"analyses":${json}}`
}

async function analyzeGtfsRoute(projectId, body = {}, signal) {
  const feedId = String(body.feedId || '').trim()
  const routeId = String(body.routeId || '').trim()
  const serviceDate = String(body.serviceDate || '').trim()
  if (!feedId || !routeId) {
    const error = new Error('feedId and routeId are required for GTFS route analysis.')
    error.statusCode = 400
    throw error
  }
  const context = await gtfsAnalysisStoreContext(projectId, feedId)
  const storeStats = await fs.stat(context.storePath)
  const cacheKey = [context.storePath, storeStats.size, storeStats.mtimeMs, context.sourceScope, routeId, serviceDate].join(':')
  let analysis = gtfsRouteAnalysisCache.get(cacheKey)
  if (!analysis) {
    // Full-day pattern traversal must not block map tiles, readiness or routing.
    // Reuse the bounded preparation pool; no second analysis runtime is needed.
    analysis = await nationalRouteWorkerPool.dispatch(context.storePath, 'gtfs-route-analysis', {
      routeIds: [routeId], sourceScope: context.sourceScope,
      serviceDate: serviceDate || undefined,
    }, signal)
    if (!analysis) {
      const error = new Error('No scheduled service patterns were found for this route.')
      error.statusCode = 404
      throw error
    }
    gtfsRouteAnalysisCache.set(cacheKey, analysis)
    while (gtfsRouteAnalysisCache.size > 64) gtfsRouteAnalysisCache.delete(gtfsRouteAnalysisCache.keys().next().value)
  }
  return { feedId: context.feed.id, analysis }
}

function compactProjectMetadata(project) {
  return {
    schemaVersion: project.schemaVersion,
    id: project.id,
    name: project.name,
    region: project.region,
    createdAt: project.createdAt,
    updatedAt: project.updatedAt,
    storagePath: project.storagePath,
    summary: project.summary,
    defaultRoutingFeedId: project.defaultRoutingFeedId,
    feeds: (project.feeds ?? []).map(compactFeedMetadata),
    jobs: project.jobs ?? [],
    artifacts: project.artifacts ?? [],
    routingStore: project.routingStore,
    osmStreetIndex: project.osmStreetIndex,
  }
}

async function hydrateProjectSidecars(projectId, project) {
  const metaDir = projectMetaDir(projectId)
  const [jobRecords, artifactRecords] = await Promise.all([
    recoverPersistedNationalJobs(projectId),
    readJsonRecords(path.join(metaDir, 'artifacts')),
  ])
  const hydratedFeeds = await Promise.all(
    (project.feeds ?? []).map(async (storedFeed) => {
      const feed = compactFeedMetadata(storedFeed)
      const context = await feedRoutingStoreContext(projectId, project, feed)
      const normalized = await normalizeFeedRoutingMetadata(projectId, feed, context ?? {})
      return refreshNationalFeedPreview(projectId, normalized, context ?? {})
    }),
  )
  const projectAtlasBudgets = hydratedFeeds.some((feed) => feed.routingStore?.status === 'ready')
    ? allocateProjectTransportAtlasBudgets(hydratedFeeds)
    : new Map()
  const feeds = hydratedFeeds.map((feed) => compactFeedForClient(feed, {
    routingReady: feed.routingStore?.status === 'ready',
    budgets: projectAtlasBudgets.get(feed.id),
  }))
  return {
    ...project,
    feeds,
    jobs: mergeRecords(jobRecords, project.jobs),
    artifacts: mergeRecords(artifactRecords, project.artifacts),
    summary: summaryFromFeeds(feeds, project.summary),
  }
}

async function markStorageInitialized(reason) {
  await writeJsonAtomic(storageStateFile(), {
    schemaVersion: 'vigo.storage.v1',
    reason,
    updatedAt: now(),
  })
}

// Every request reads its City's record, and one with saved map previews takes
// megabytes. Keep the part that requests need for as long as the file is the
// same, as text: each reader gets its own copy.
const compactProjectTexts = new Map()

async function readCompactProject(projectFile) {
  const identity = stats => [stats.dev, stats.ino, stats.size, stats.mtimeNs, stats.ctimeNs].join(':')
  const current = identity(await fs.stat(projectFile, { bigint: true }))
  const known = compactProjectTexts.get(projectFile)
  if (known?.identity === current) return compactProjectMetadata(JSON.parse(known.text))
  const project = compactProjectMetadata(await readJson(projectFile))
  // A record replaced while it was read is not kept.
  if (identity(await fs.stat(projectFile, { bigint: true })) === current) {
    compactProjectTexts.set(projectFile, { identity: current, text: JSON.stringify(project) })
  }
  return project
}

async function readProjectMetadata(projectId) {
  const projectFile = path.join(projectMetaDir(projectId), 'project.json')
  if (!(await exists(projectFile))) {
    compactProjectTexts.delete(projectFile)
    const error = new Error(`Project ${projectId} was not found.`)
    error.statusCode = 404
    throw error
  }

  const project = await readCompactProject(projectFile)
  project.feeds = await Promise.all((project.feeds ?? []).map(async (feed) => {
    // Keep each feed's own store metadata authoritative in the project record.
    // Hydrated previews may use the merged project store below, but replacing a
    // source feed's fileName with project.sqlite would make a later merge lose
    // the individual GTFS inputs and provenance.
    return normalizeFeedRoutingMetadata(projectId, feed, {
      routingStore: feed.routingStore,
      storePath: feedRoutingStoreFile(projectId, feed),
    })
  }))
  return normalizeProjectStoreMetadata(projectId, project)
}

async function normalizeProjectStoreMetadata(projectId, project) {
  const projectStorePath = projectRoutingStoreFile(projectId, project)
  if (project.routingStore?.status === 'ready') {
    try {
      readNationalGtfsStoreMetadata(projectStorePath)
      const storeStats = await fs.stat(projectStorePath)
      project.routingStore = { ...project.routingStore, bytes: storeStats.size }
    } catch (error) {
      project.routingStore = { ...project.routingStore, status: 'error', error: error.message }
    }
  }
  if (project.osmStreetIndex?.status === 'ready') {
    try {
      const metadata = readNationalOsmStoreMetadata(streetStoreFile(projectId))
      const streetStats = await fs.stat(streetStoreFile(projectId))
      project.osmStreetIndex = { ...project.osmStreetIndex, schemaVersion: metadata.schemaVersion, bytes: streetStats.size }
    } catch (error) {
      project.osmStreetIndex = { ...project.osmStreetIndex, status: 'error', error: error.message }
    }
  }
  return project
}

async function listProjectsRaw({ hydrate = true } = {}) {
  if (storageAccessRequired) return []
  await ensureStorage()
  const entries = await fs.readdir(storageRoot, { withFileTypes: true })
  const projectReads = entries.filter((entry) => entry.isDirectory()).map(async (entry) => {
    const projectFile = path.join(storageRoot, entry.name, '.vigo', 'project.json')
    if (!(await exists(projectFile))) return null

    try {
      // The City library needs saved summaries only. Opening a City still
      // validates its stores before exposing them to routing or analysis.
      return hydrate ? await readProject(entry.name) : await readCompactProject(projectFile)
    } catch {
      // Corrupt project metadata should not prevent the workbench opening.
      return null
    }
  })
  const projects = (await Promise.all(projectReads)).filter(Boolean)

  return projects.sort((a, b) => String(b.updatedAt ?? '').localeCompare(String(a.updatedAt ?? '')))
}

function listProjects() {
  return listProjectsRaw({ hydrate: false })
}

async function readProject(projectId) {
  const projectFile = path.join(projectMetaDir(projectId), 'project.json')
  if (!(await exists(projectFile))) {
    const error = new Error(`Project ${projectId} was not found.`)
    error.statusCode = 404
    throw error
  }

  const project = await hydrateProjectSidecars(projectId, await normalizeProjectStoreMetadata(projectId, await readJson(projectFile)))
  cacheProjectSignature(projectId, project)
  return project
}

function projectSignatureRevision(project) {
  return [networkSignatureVersion, project.updatedAt, ...project.feeds.map(feed =>
    `${feed.id}:${feed.importedAt ?? ''}:${feed.routingStore?.builtAt ?? ''}`)].join('|')
}

// Library thumbnails never hydrate unopened Cities. Prepare the optional mark
// when a City is actually opened, and reuse it on subsequent library launches.
function cacheProjectSignature(projectId, project) {
  const revision = projectSignatureRevision(project)
  if (networkSignatureCache.get(projectId)?.revision === revision) return
  const feed = project.feeds.find(feed => feed.routingStore?.status === 'ready')
  if (!feed) return
  const entry = { revision, svg: null }
  networkSignatureCache.set(projectId, entry)
  while (networkSignatureCache.size > 32) networkSignatureCache.delete(networkSignatureCache.keys().next().value)
  const file = path.join(projectMetaDir(projectId), 'network-signature.json')
  entry.pending = readJson(file).catch(() => null).then(async (known) => {
    if (known?.revision === revision) { entry.svg = known.svg; return }
    const { svg } = await nationalRouteWorkerPool.dispatch(feedRoutingStoreFile(projectId, feed), 'network-signature', {
      previews: project.feeds.map(feed => feed.mapPreview),
    })
    if (networkSignatureCache.get(projectId) !== entry) return
    entry.svg = svg
    const saved = await readJson(path.join(projectMetaDir(projectId), 'project.json'))
    if (projectSignatureRevision(saved) === revision) await writeJsonAtomic(file, { revision, svg })
  }).catch(() => {}).finally(() => { delete entry.pending })
}

async function writeProject(project) {
  const next = {
    ...project,
    schemaVersion: projectSchemaVersion,
    updatedAt: now(),
    storagePath: projectDir(project.id),
  }

  await writeJsonAtomic(path.join(projectMetaDir(project.id), 'project.json'), compactProjectMetadata(next))
  await writeProjectVisibleFiles(next)
  return next
}

function enqueueProjectWrite(projectId, mutation) {
  const previous = projectWriteQueues.get(projectId) ?? Promise.resolve()
  const next = previous.catch(() => {}).then(mutation)
  projectWriteQueues.set(projectId, next)
  void next.finally(() => {
    if (projectWriteQueues.get(projectId) === next) projectWriteQueues.delete(projectId)
  }).catch(() => {})
  return next
}

async function createProject(body) {
  const name = typeof body.name === 'string' && body.name.trim() ? body.name.trim() : 'Untitled Project'
  const region = typeof body.region === 'string' && body.region.trim() ? body.region.trim() : 'Unassigned region'
  const baseId = slugify(name)
  let id = baseId
  let index = 2

  while (await exists(projectDir(id))) {
    id = `${baseId}-${index}`
    index += 1
  }

  const createdAt = now()
  const project = {
    schemaVersion: projectSchemaVersion,
    id,
    name,
    region,
    createdAt,
    updatedAt: createdAt,
    storagePath: projectDir(id),
    summary: {
      feeds: 0,
      routes: 0,
      stops: 0,
      transferCandidates: 0,
      qualityScore: 0,
    },
    feeds: [],
    jobs: [],
    artifacts: [],
  }

  await fs.mkdir(path.join(projectMetaDir(id), 'jobs'), { recursive: true })
  await fs.mkdir(path.join(projectMetaDir(id), 'artifacts'), { recursive: true })
  await fs.mkdir(path.join(projectMetaDir(id), 'osm'), { recursive: true })
  await fs.mkdir(path.join(projectMetaDir(id), 'routing'), { recursive: true })
  await writeJsonAtomic(path.join(projectMetaDir(id), 'project.json'), project)
  await writeProjectVisibleFiles(project)
  await markStorageInitialized('create-project')
  return project
}

async function updateProject(projectId, body) {
  const project = await readProjectMetadata(projectId)
  const next = { ...project }

  if (Object.prototype.hasOwnProperty.call(body, 'name')) {
    if (typeof body.name !== 'string' || !body.name.trim()) {
      const error = new Error('Project name is required.')
      error.statusCode = 400
      throw error
    }
    next.name = body.name.trim()
  }

  if (Object.prototype.hasOwnProperty.call(body, 'region')) {
    if (typeof body.region !== 'string' || !body.region.trim()) {
      const error = new Error('Project region is required.')
      error.statusCode = 400
      throw error
    }
    next.region = body.region.trim()
  }

  const updated = await writeProject(next)
  return updated
}

async function deleteProject(projectId) {
  if (cityMaintenance.has(projectId)) {
    const error = new Error('This City is already being modified.')
    error.statusCode = 409
    throw error
  }
  if (nationalImportProjects.has(projectId)) {
    const error = new Error('Wait for the active GTFS or OSM import to finish before removing this City.')
    error.statusCode = 409
    throw error
  }

  cityMaintenance.add(projectId)
  try {
    const project = await readProjectMetadata(projectId)
    streetPreparationManager.invalidate(streetStoreFile(projectId))
    await withRetiredRouting({
      files: [streetStoreFile(projectId), ...projectNationalRoutingStorePaths(projectId, project)],
      cities: [projectMetaDir(projectId)],
    }, async () => {
      invalidateProjectRuntimeCaches(projectId)
      await fs.rm(projectDir(project.id), { recursive: true, force: true })
    })
    await markStorageInitialized('delete-project')
    return listProjects()
  } finally {
    cityMaintenance.delete(projectId)
  }
}

function addStorageMeasures(...measures) {
  return measures.reduce((total, measure) => ({
    bytes: total.bytes + Number(measure?.bytes ?? 0),
    fileCount: total.fileCount + Number(measure?.fileCount ?? 0),
  }), { bytes: 0, fileCount: 0 })
}

async function measureStoragePath(targetPath) {
  const stats = await fs.lstat(targetPath).catch((error) => {
    if (error?.code === 'ENOENT') return null
    throw error
  })
  if (!stats) return { bytes: 0, fileCount: 0 }
  if (!stats.isDirectory()) {
    return { bytes: Number(stats.size ?? 0), fileCount: 1 }
  }
  const entries = await fs.readdir(targetPath, { withFileTypes: true })
  const children = await Promise.all(entries.map((entry) => (
    measureStoragePath(path.join(targetPath, entry.name))
  )))
  return addStorageMeasures(...children)
}

let stagingCleanupCompleted = false

async function removeAbandonedStaging() {
  if (stagingCleanupCompleted) return
  stagingCleanupCompleted = true
  const entries = await fs.readdir(storageRoot, { withFileTypes: true }).catch((error) => {
    if (error?.code === 'ENOENT') return []
    throw error
  })
  const targets = []

  for (const entry of entries) {
    if (!entry.isDirectory()) continue
    if (nationalImportProjects.has(entry.name)) continue
    const targetPath = path.join(storageRoot, entry.name, '.vigo', 'staging')
    if (!await exists(targetPath)) continue
    // Failed, cancelled and interrupted uploads remain retryable after a
    // restart. Only orphaned staging entries belong to startup housekeeping.
    const jobs = await readJsonRecords(path.join(storageRoot, entry.name, '.vigo', 'jobs'))
    // Windows paths compare case-insensitively, so a recorded D:\ path still protects d:\ uploads.
    const key = file => process.platform === 'win32' ? path.resolve(file).toLowerCase() : path.resolve(file)
    const retained = new Set(jobs.filter(job => job.status !== 'complete')
      .flatMap(job => [job.retrySourcePath, job.sourcePath]).filter(Boolean).map(key))
    const children = await fs.readdir(targetPath)
    const protectedNames = children.filter(name => [...retained].some(file => {
      const child = key(path.join(targetPath, name))
      return file === child || file.startsWith(`${child}${path.sep}`)
    }))
    if (!protectedNames.length) targets.push(targetPath)
    else for (const name of children) {
      if (!protectedNames.includes(name)) targets.push(path.join(targetPath, name))
    }
  }
  await Promise.all(targets.map((targetPath) => fs.rm(targetPath, { recursive: true, force: true })))
}

function invalidateProjectRuntimeCaches(projectId) {
  networkSignatureCache.delete(projectId)
  const projectMetaRoot = `${path.resolve(projectMetaDir(projectId))}${path.sep}`
  for (const [key, entry] of nationalRoutingServiceCoverageCache) {
    if (String(entry?.storePath ?? '').startsWith(projectMetaRoot)) {
      nationalRoutingServiceCoverageCache.delete(key)
    }
  }
  for (const key of nationalPreviewRefreshes.keys()) {
    if (String(key).startsWith(`${projectId}:`)) nationalPreviewRefreshes.delete(key)
  }
  for (const key of gtfsRouteAnalysisCache.keys()) {
    if (String(key).startsWith(projectMetaRoot)) gtfsRouteAnalysisCache.delete(key)
  }
  for (const key of routingStoreSourceScopesCache.keys()) {
    if (String(key).startsWith(projectMetaRoot)) routingStoreSourceScopesCache.delete(key)
  }
  transitNetworkTiles.invalidate(projectId)
}

async function inspectCityData(projectId) {
  const project = await readProjectMetadata(projectId)
  const metaRoot = projectMetaDir(projectId)
  const [timetables, streets, jobs, artifacts, identity, scenarios] = await Promise.all([
    measureStoragePath(path.join(metaRoot, 'routing')),
    measureStoragePath(path.join(metaRoot, 'osm')),
    measureStoragePath(path.join(metaRoot, 'jobs')),
    measureStoragePath(path.join(metaRoot, 'artifacts')),
    measureStoragePath(path.join(metaRoot, 'project.json')),
    measureStoragePath(path.join(metaRoot, scenarioLibraryFileName)),
  ])
  const knownEntries = new Set(['routing', 'osm', 'jobs', 'artifacts', 'project.json', scenarioLibraryFileName])
  const entries = await fs.readdir(metaRoot, { withFileTypes: true }).catch((error) => {
    if (error?.code === 'ENOENT') return []
    throw error
  })
  const other = addStorageMeasures(...await Promise.all(
    entries
      .filter((entry) => !knownEntries.has(entry.name))
      .map((entry) => measureStoragePath(path.join(metaRoot, entry.name))),
  ))
  const activity = addStorageMeasures(jobs, artifacts)
  // A reset removes saved scenarios with the timetables they refer to.
  const cleanable = addStorageMeasures(timetables, streets, activity, scenarios, other)

  return {
    schemaVersion: 'vigo.city.data.preview.v1',
    city: {
      id: project.id,
      name: project.name,
      region: project.region,
    },
    estimatedFreedBytes: cleanable.bytes,
    fileCount: cleanable.fileCount,
    managedBytes: cleanable.bytes + identity.bytes,
    activeImport: nationalImportProjects.has(projectId),
    hasData: cleanable.fileCount > 0
      || (project.feeds ?? []).length > 0
      || (project.jobs ?? []).length > 0
      || (project.artifacts ?? []).length > 0
      || Boolean(project.routingStore)
      || Boolean(project.osmStreetIndex),
    counts: {
      feeds: Number(project.summary?.feeds ?? project.feeds?.length ?? 0),
      routes: Number(project.summary?.routes ?? 0),
      stops: Number(project.summary?.stops ?? 0),
    },
    categories: {
      timetables,
      streets,
      activity,
      scenarios,
      other,
    },
  }
}

async function resetCityData(projectId, body = {}) {
  if (cityMaintenance.has(projectId)) {
    const error = new Error('This City is already being reset.')
    error.statusCode = 409
    throw error
  }
  cityMaintenance.add(projectId)

  try {
    const project = await readProjectMetadata(projectId)
    if (body.confirmation !== project.name) {
      const error = new Error('Type the exact City name to confirm the reset.')
      error.statusCode = 400
      throw error
    }
    if (nationalImportProjects.has(projectId)) {
      const error = new Error('Wait for the active GTFS or OSM import to finish before resetting this City.')
      error.statusCode = 409
      throw error
    }

    const before = await inspectCityData(projectId)
    streetPreparationManager.invalidate(streetStoreFile(projectId))
    const root = projectDir(projectId)
    const metaRoot = projectMetaDir(projectId)
    await withRetiredRouting({
      files: [streetStoreFile(projectId), ...projectNationalRoutingStorePaths(projectId, project)],
      cities: [metaRoot],
    }, async () => {
      invalidateProjectRuntimeCaches(projectId)
      for (const [jobId, job] of nationalImportJobs) {
        if (job?.projectId === projectId) nationalImportJobs.delete(jobId)
      }

      const quarantine = path.join(root, `.vigo-cleanup-${Date.now()}-${makeId('reset')}`)
      await fs.rename(metaRoot, quarantine)
      try {
        await Promise.all([
          fs.mkdir(path.join(metaRoot, 'jobs'), { recursive: true }),
          fs.mkdir(path.join(metaRoot, 'artifacts'), { recursive: true }),
          fs.mkdir(path.join(metaRoot, 'osm'), { recursive: true }),
          fs.mkdir(path.join(metaRoot, 'routing'), { recursive: true }),
        ])
        await writeProject({
          schemaVersion: projectSchemaVersion,
          id: project.id,
          name: project.name,
          region: project.region,
          createdAt: project.createdAt,
          updatedAt: now(),
          storagePath: projectDir(project.id),
          summary: {
            feeds: 0,
            routes: 0,
            stops: 0,
            transferCandidates: 0,
            qualityScore: 0,
          },
          feeds: [],
          jobs: [],
          artifacts: [],
          routingStore: null,
          osmStreetIndex: null,
        })
      } catch (error) {
        await fs.rm(metaRoot, { recursive: true, force: true }).catch(() => {})
        await fs.rename(quarantine, metaRoot).catch(() => {})
        throw error
      }

      await fs.rm(quarantine, { recursive: true, force: true })
    })
    await markStorageInitialized('reset-city-data')
    invalidateProjectRuntimeCaches(projectId)
    const cleanedProject = await readProject(projectId)
    const after = await inspectCityData(projectId)
    return {
      ok: true,
      city: cleanedProject,
      data: after,
      reset: {
        schemaVersion: 'vigo.city.data.reset.v1',
        completedAt: now(),
        removedFileCount: before.fileCount,
        freedBytes: Math.max(0, before.managedBytes - after.managedBytes),
      },
    }
  } finally {
    cityMaintenance.delete(projectId)
  }
}

async function removeRoutingStoreFamily(storePath) {
  const directory = path.dirname(storePath)
  const fileName = path.basename(storePath)
  const entries = await fs.readdir(directory, { withFileTypes: true }).catch((error) => {
    if (error?.code === 'ENOENT') return []
    throw error
  })
  await Promise.all(entries
    .filter((entry) => entry.isFile() && (entry.name === fileName || entry.name.startsWith(`${fileName}.`)))
    .map((entry) => fs.rm(path.join(directory, entry.name), { force: true })))
}

async function removeCitySource(projectId, body = {}) {
  if (!['gtfs', 'osm'].includes(body.kind)) throw Object.assign(new Error('Choose a GTFS or OSM source.'), { statusCode: 400 })
  if (cityMaintenance.has(projectId) || nationalImportProjects.has(projectId)) {
    throw Object.assign(new Error('Wait for City preparation to finish before deleting a source.'), { statusCode: 409 })
  }
  cityMaintenance.add(projectId)
  const metaRoot = projectMetaDir(projectId)
  const quarantine = path.join(metaRoot, `source-cleanup-${makeId('delete')}`)
  const moved = []
  let original
  let committed = false
  try {
    await projectWriteQueues.get(projectId)
    original = await readJson(path.join(metaRoot, 'project.json'))
    const project = await readProjectMetadata(projectId)
    const feed = project.feeds.find((entry) => entry.id === body.feedId)
    const source = body.kind === 'gtfs' ? feed : project.osmStreetIndex
    if (!source) throw Object.assign(new Error('This source is no longer in the City.'), { statusCode: 404 })
    if (body.confirmation !== (body.kind === 'gtfs' ? feed.id : source.fileName)) {
      throw Object.assign(new Error('Confirm the selected source before deleting it.'), { statusCode: 400 })
    }
    const remaining = body.kind === 'gtfs' ? project.feeds.filter((entry) => entry.id !== feed.id) : project.feeds
    const retainedPaths = new Set(remaining.map((entry) => feedRoutingStoreFile(projectId, entry)))
    const sourcePath = body.kind === 'gtfs' ? feedRoutingStoreFile(projectId, feed) : streetStoreFile(projectId)
    if (body.kind === 'gtfs' && retainedPaths.has(sourcePath)) {
      throw Object.assign(new Error('This timetable is shared by another feed. Import separate GTFS files before deleting this source.'), { statusCode: 409 })
    }
    // The remaining feeds are recombined below; a built timetable among them
    // would be dropped, so refuse before anything moves.
    if (body.kind === 'gtfs') assertBuiltTimetableAlone(projectId, remaining)
    // Deleting the built timetable, or the streets its transfers were built
    // on, changes the store network.json describes.
    const changesBuiltStore = body.kind === 'osm' || Boolean(builtTimetableFeed(projectId, [feed]))
    agency.invalidate(projectId)
    streetPreparationManager.invalidate(streetStoreFile(projectId))
    const storePaths = new Set([projectRoutingStoreFile(projectId, project), ...project.feeds.map((entry) => feedRoutingStoreFile(projectId, entry))])
    // Every replacement and its rollback run inside the fence; the merge that
    // may follow retires its own store.
    const readyFeeds = await withRetiredRouting({ files: [streetStoreFile(projectId), ...storePaths] }, async () => {
      try {
        for (const storePath of storePaths) disposeNationalGtfsStore(storePath)
        invalidateProjectRuntimeCaches(projectId)

        if (body.kind === 'osm') {
          // Corrupt stores are already unavailable; every admitted timetable must
          // lose its street-derived edges, including the merged City timetable.
          for (const storePath of new Set(projectNationalRoutingStorePaths(projectId, project))) {
            await removeNationalGtfsOsmStopTransfers(storePath)
          }
        }

        const targets = new Set([path.join(metaRoot, 'rebuild-manifest.json')])
        if (body.kind === 'osm') {
          targets.add(path.join(metaRoot, 'osm'))
          for (const file of await streetAccessProfiles(storePaths)) targets.add(file)
        }
        else {
          const obsolete = new Set([sourcePath, routingStoreFile(projectId, feed.id), projectRoutingStorePath(projectId)])
          const currentStore = projectRoutingStoreFile(projectId, project)
          if (!retainedPaths.has(currentStore)) obsolete.add(currentStore)
          const entries = await fs.readdir(path.join(metaRoot, 'routing'))
          for (const storePath of obsolete) {
            if (retainedPaths.has(storePath)) continue
            const base = path.basename(storePath)
            for (const name of entries) {
              if (name === base || name.startsWith(`${base}.`) || name === `${base}-wal` || name === `${base}-shm`) targets.add(path.join(metaRoot, 'routing', name))
            }
          }
        }
        const matchesFeed = (record) => record.feedId === feed?.id || record.result?.feedId === feed?.id || (record.sourceFeedIds ?? []).includes(feed?.id)
        const removeJob = (record) => body.kind === 'osm'
          ? record.kind === 'national-osm-import'
          : matchesFeed(record) || record.kind === 'national-gtfs-merge'
        const removeArtifact = (record) => body.kind === 'gtfs' && (record.sourceFeedIds ?? []).includes(feed.id)
        for (const [directory, predicate] of [['jobs', removeJob], ['artifacts', removeArtifact]]) {
          // Cities prepared outside Studio may have no job or artifact records yet.
          const entries = await fs.readdir(path.join(metaRoot, directory)).catch((error) => {
            if (error.code === 'ENOENT') return []
            throw error
          })
          for (const name of entries) {
            if (!name.endsWith('.json')) continue
            const recordPath = path.join(metaRoot, directory, name)
            const record = await readJson(recordPath).catch(() => null)
            if (!record || !predicate(record)) continue
            targets.add(recordPath)
            if (directory === 'jobs' && record.stagedUpload && record.retrySourcePath
              && path.dirname(path.resolve(record.retrySourcePath)) === path.join(metaRoot, 'staging')) targets.add(record.retrySourcePath)
          }
        }
        await fs.mkdir(quarantine)
        for (const target of targets) {
          const retained = path.join(quarantine, String(moved.length))
          try { await fs.rename(target, retained); moved.push([target, retained]) }
          catch (error) { if (error.code !== 'ENOENT') throw error }
        }
        await fs.mkdir(path.join(metaRoot, 'osm'), { recursive: true })
        const readyFeeds = remaining.filter((entry) => entry.routingStore?.status === 'ready')
        await writeProject({
          ...original,
          feeds: remaining,
          summary: summaryFromFeeds(remaining, { feeds: 0, routes: 0, stops: 0, transferCandidates: 0, qualityScore: 0 }),
          routingStore: body.kind === 'osm' ? original.routingStore : readyFeeds.length === 1 ? readyFeeds[0].routingStore : null,
          osmStreetIndex: body.kind === 'osm' ? null : original.osmStreetIndex,
          jobs: (original.jobs ?? []).filter((record) => !removeJob(record)),
          artifacts: (original.artifacts ?? []).filter((record) => !removeArtifact(record)),
        })
        committed = true
        if (changesBuiltStore) await retireBuiltCityManifest(projectId)
        for (const [jobId, job] of nationalImportJobs) if (job.projectId === projectId && removeJob(job)) nationalImportJobs.delete(jobId)
        await fs.rm(quarantine, { recursive: true, force: true })
        invalidateProjectRuntimeCaches(projectId)
        return readyFeeds
      } catch (error) {
        if (!committed && moved.length) {
          for (const [target, retained] of moved.reverse()) {
            await fs.rm(target, { recursive: true, force: true })
            await fs.rename(retained, target)
          }
          moved.length = 0
          await writeProject(original)
        }
        throw error
      }
    })
    if (body.kind === 'gtfs' && readyFeeds.length > 1) await startNationalGtfsMerge(projectId, {}, { duringMaintenance: true })
    return { ok: true, city: await readProject(projectId) }
  } catch (error) {
    if (!committed && moved.length) {
      for (const [target, retained] of moved.reverse()) {
        await fs.rm(target, { recursive: true, force: true })
        await fs.rename(retained, target)
      }
      await writeProject(original)
    }
    throw error
  } finally {
    if (!committed) await fs.rmdir(quarantine).catch(() => {})
    invalidateProjectRuntimeCaches(projectId)
    cityMaintenance.delete(projectId)
  }
}

async function removeFeedArtifactRecords(projectId, feedIds) {
  if (!feedIds.size) return
  const directory = path.join(projectMetaDir(projectId), 'artifacts')
  const entries = await fs.readdir(directory, { withFileTypes: true }).catch((error) => {
    if (error?.code === 'ENOENT') return []
    throw error
  })
  await Promise.all(entries.map(async (entry) => {
    if (!entry.isFile() || !entry.name.endsWith('.json')) return
    const artifactPath = path.join(directory, entry.name)
    const artifact = await readJson(artifactPath).catch(() => null)
    if (!(artifact?.sourceFeedIds ?? []).some((feedId) => feedIds.has(feedId))) return
    await fs.rm(artifactPath, { force: true })
  }))
}

function projectRoutingStorePath(projectId) {
  return path.join(projectMetaDir(projectId), 'routing', 'project.sqlite')
}

// A City prepared from raw GTFS in one build keeps its whole timetable in
// project.sqlite, which is also the store of its only feed. Studio combines
// feed stores into project.sqlite and never reads that file as an input, so
// combining any other feed with this one would rebuild the City without it.
function builtTimetableFeed(projectId, feeds) {
  const projectStore = path.resolve(projectRoutingStorePath(projectId))
  return (feeds ?? []).find((feed) => (
    feed?.routingStore?.status === 'ready'
    && path.resolve(feedRoutingStoreFile(projectId, feed)) === projectStore
  ))
}

function builtTimetableConflict(feed) {
  const sources = String(feed.fileName ?? '').split(', ')
    .map((source) => source.slice(source.indexOf(':') + 1).trim())
    .filter(Boolean)
  const name = `“${feed.name ?? feed.id}”`
  return Object.assign(new Error(
    `The timetable ${name} was prepared as one combined file, so Studio cannot combine other GTFS feeds with it without losing it. `
    + `Import ${sources.length ? sources.join(', ') : 'its source GTFS'} as separate feeds, then delete ${name}; or rebuild the City with every source.`,
  ), { statusCode: 409, code: 'built_timetable_not_combinable' })
}

// Refuse before anything changes: an import, merge or deletion that would
// leave the built timetable beside other ready feeds must not start.
function assertBuiltTimetableAlone(projectId, feeds) {
  const built = builtTimetableFeed(projectId, feeds)
  if (built && feeds.some((feed) => feed !== built && feed?.routingStore?.status === 'ready')) {
    throw builtTimetableConflict(built)
  }
  return built
}

// network.json describes the City exactly as its build sealed it, including
// the access profile prepared for that project.sqlite. Once Studio replaces or
// removes that store, readers that trust the manifest (the runtime, the CLI and
// Python) would open the new store with the old build's identity. Keep it for
// provenance under a name no reader opens.
async function retireBuiltCityManifest(projectId) {
  const metaRoot = projectMetaDir(projectId)
  try {
    await fs.rename(path.join(metaRoot, 'network.json'), path.join(metaRoot, 'network.built.json'))
    return true
  } catch (error) {
    if (error.code === 'ENOENT') return false
    throw error
  }
}

function projectRoutingInputsFingerprint(inputs) {
  return [...inputs]
    .map((input) => ({
      scope: String(input.scope ?? ''),
      sourceFingerprint: input.sourceFingerprint || null,
    }))
    .sort((left, right) => left.scope.localeCompare(right.scope))
    .map((input) => `${input.scope}:${input.sourceFingerprint ?? 'unknown'}`)
    .join('|')
}

async function readyProjectRoutingInputs(projectId, project) {
  const inputs = []
  for (const feed of project.feeds ?? []) {
    if (feed?.routingStore?.status !== 'ready') continue
    const candidates = [
      routingStoreFile(projectId, feed.id),
      feedRoutingStoreFile(projectId, feed),
    ]
    const sourcePath = [...new Set(candidates.map((candidate) => path.resolve(candidate)))].find((candidate) => (
      path.basename(candidate) !== 'project.sqlite'
      && existsSync(candidate)
    ))
    if (!sourcePath) continue
    let metadata = null
    try {
      metadata = readNationalGtfsStoreMetadata(sourcePath)
    } catch {}
    inputs.push({
      scope: feed.id,
      storePath: sourcePath,
      sourceFingerprint: String(metadata?.sourceFingerprint ?? ''),
    })
  }
  return inputs
}

async function projectRoutingStoreMatchesInputs(projectId, project, inputs) {
  if (inputs.length < 2 || project.routingStore?.status !== 'ready') return false
  if (path.basename(project.routingStore.fileName || '') !== 'project.sqlite') return false
  const outputPath = projectRoutingStorePath(projectId)
  if (!existsSync(outputPath)) return false
  let metadata
  try {
    metadata = readNationalGtfsStoreMetadata(outputPath)
  } catch {
    return false
  }
  if (metadata.serviceModel !== 'exact-date-multi-feed' || !Array.isArray(metadata.sourceStores)) return false
  const expected = new Map(inputs.map((input) => [input.scope, input.sourceFingerprint]))
  const actual = new Map(metadata.sourceStores.map((source) => [String(source.scope || ''), String(source.sourceFingerprint || '')]))
  if (expected.size !== actual.size) return false
  for (const [scope, fingerprint] of expected) {
    if (!fingerprint || actual.get(scope) !== fingerprint) return false
  }
  return true
}

function projectRoutingStoreStatusMetadata({ status, sourceFingerprint, current, error } = {}) {
  return {
    schemaVersion: 'vigo.routing.store.v4',
    status,
    routingEligibility: current?.routingEligibility,
    fileName: 'project.sqlite',
    bytes: Number(current?.bytes ?? 0),
    connectionCount: Number(current?.connectionCount ?? 0),
    builtAt: now(),
    sourceFingerprint,
    ...(current?.blockingRoutingFeatures ? { blockingRoutingFeatures: current.blockingRoutingFeatures } : {}),
    ...(current?.routingLimitations ? { routingLimitations: current.routingLimitations } : {}),
    ...(error ? { error: String(error) } : {}),
  }
}

function projectRoutingStoreMetadataFromBuild(result) {
  const blockingRoutingFeatures = Array.isArray(result.blockingRoutingFeatures)
    ? result.blockingRoutingFeatures
    : []
  const routingLimitations = Array.isArray(result.routingLimitations)
    ? result.routingLimitations
    : []
  return {
    schemaVersion: result.schemaVersion || 'vigo.routing.store.v4',
    status: 'ready',
    routingEligibility: blockingRoutingFeatures.length
      ? 'unsupported'
      : routingLimitations.length ? 'qualified' : 'exact',
    serviceModel: result.serviceModel,
    fileName: 'project.sqlite',
    bytes: Number(result.bytes ?? 0),
    connectionCount: Number(result.connectionCount ?? 0),
    builtAt: result.builtAt || now(),
    sourceFingerprint: result.sourceFingerprint,
    sourceStores: result.sourceStores,
    sourceFile: result.sourceFile,
    sourceBytes: result.sourceBytes,
    blockingRoutingFeatures,
    routingLimitations,
  }
}

function runNationalGtfsMergeWorker({ stores, outputPath, onProgress, job }) {
  return new Promise((resolve, reject) => {
    const worker = new PreparationProcess(new URL('./national-gtfs-worker.mjs', import.meta.url), {
      workerData: { mode: 'merge', stores, outputPath },
    })
    if (job) {
      Object.defineProperty(job, 'cancelWorker', {
        configurable: true,
        enumerable: false,
        value: () => worker.terminate().catch(() => {}),
      })
      if (job.cancelRequested) void worker.terminate()
    }
    let settled = false
    const settle = (callback, value) => {
      if (settled) return
      settled = true
      callback(value)
    }
    worker.on('message', (message) => {
      if (job?.cancelRequested) return
      recordPreparationMemory(job, message)
      if (message?.type === 'progress') {
        onProgress?.(message.progress)
      } else if (message?.type === 'complete') {
        settle(resolve, message.result)
      } else if (message?.type === 'failed') {
        settle(reject, new Error(message.error || 'GTFS merge failed.'))
      }
    })
    worker.on('error', (error) => settle(reject, error))
    worker.on('exit', (code) => {
      if (!settled) settle(reject, new Error(`GTFS merge worker exited before completion (code ${code}).`))
    })
  })
}

async function buildProjectRoutingStore(projectId, { job, requestedServiceDate, requestedServiceDay } = {}) {
  if (!job?.projectId) throw new Error('A project routing merge requires a persisted job.')
  const projectFile = path.join(projectMetaDir(projectId), 'project.json')
  const project = await readJson(projectFile)
  // A built timetable alone is already the City's store; beside other feeds it
  // cannot be combined (the import, merge and deletion paths refuse earlier).
  if (assertBuiltTimetableAlone(projectId, project.feeds)) {
    return { reused: true, routingStore: project.routingStore, sourceStores: [] }
  }
  const inputs = await readyProjectRoutingInputs(projectId, project)
  const sourceFingerprint = projectRoutingInputsFingerprint(inputs)

  if (inputs.length >= 2 && await projectRoutingStoreMatchesInputs(projectId, project, inputs)) {
    return {
      reused: true,
      routingStore: project.routingStore,
      sourceStores: inputs,
    }
  }
  // Every branch below replaces project.sqlite or stops using it.
  await retireBuiltCityManifest(projectId)

  if (inputs.length === 0) {
    await enqueueProjectWrite(projectId, async () => {
      const current = await readJson(projectFile)
      return writeProject({ ...current, routingStore: null })
    })
    invalidateProjectRuntimeCaches(projectId)
    return { reused: false, routingStore: null, sourceStores: [] }
  }

  if (inputs.length === 1) {
    const input = inputs[0]
    const metadata = readNationalGtfsStoreMetadata(input.storePath)
    const routingStore = {
      ...projectRoutingStoreMetadataFromBuild({ ...metadata, bytes: (await fs.stat(input.storePath)).size }),
      fileName: path.basename(input.storePath),
      sourceFingerprint: metadata.sourceFingerprint,
    }
    const outputPath = projectRoutingStorePath(projectId)
    if (path.resolve(outputPath) !== path.resolve(input.storePath)) {
      await withRetiredRouting({ files: [outputPath] }, () => removeRoutingStoreFamily(outputPath))
    }
    await enqueueProjectWrite(projectId, async () => {
      const current = await readJson(projectFile)
      return writeProject({ ...current, routingStore })
    })
    invalidateProjectRuntimeCaches(projectId)
    return { reused: false, routingStore, sourceStores: inputs }
  }

  const outputPath = projectRoutingStorePath(projectId)
  const buildingRoutingStore = projectRoutingStoreStatusMetadata({
    status: 'building',
    sourceFingerprint,
    current: project.routingStore,
  })
  await enqueueProjectWrite(projectId, async () => {
    const current = await readJson(projectFile)
    return writeProject({ ...current, routingStore: buildingRoutingStore })
  })

  try {
    Object.assign(job, {
      phase: 'Combining exact GTFS timetable stores',
      progress: 0.78,
      detail: `${inputs.length} ready GTFS feeds`,
      updatedAt: now(),
    })
    await persistNationalJob(projectId, job)
    // The merge rewrites the City store inside the fence; the transfers and
    // preload below then prepare the new file through the preparation pool,
    // while the City still reports it as building.
    const mergeResult = await withRetiredRouting({ files: [outputPath] }, () => runNationalGtfsMergeWorker({
      stores: inputs,
      outputPath,
      job,
      onProgress: (progress) => {
        Object.assign(job, {
          ...jobProgressUpdate({ ...progress, phase: progress?.phase || 'Combining exact GTFS timetable stores' }, job),
          progress: 0.78 + Math.max(0, Math.min(1, Number(progress?.progress ?? 0))) * 0.14,
          detail: progress?.detail ?? job.detail,
          updatedAt: now(),
        })
      },
    }))
    let osmStopTransfers = null
    const currentAfterMerge = await readJson(projectFile)
    const streetStorePath = currentAfterMerge.osmStreetIndex?.status === 'ready'
      && await exists(streetStoreFile(projectId))
      ? streetStoreFile(projectId)
      : ''
    if (streetStorePath) {
      Object.assign(job, {
        phase: 'Building exact pedestrian stop transfers for the combined timetable',
        progress: 0.93,
        detail: 'Linking every ready feed to the project street graph',
        updatedAt: now(),
      })
      await persistNationalJob(projectId, job)
      const prepared = await nationalRouteWorkerPool.dispatch(
        outputPath,
        'prepare-transfers',
        { streetStorePath },
        undefined,
        (progress) => {
          const fraction = Math.max(0, Math.min(1, Number(progress?.progress ?? 0)))
          Object.assign(job, {
            ...jobProgressUpdate({ ...progress, phase: progress?.phase || 'Building exact pedestrian stop transfers for the combined timetable' }, job),
            progress: 0.93 + fraction * 0.055,
            detail: progress?.detail ?? job.detail,
            updatedAt: now(),
          })
        },
      )
      osmStopTransfers = prepared.osmStopTransfers
    }
    const preload = await preloadNationalBuiltStore({
      storePath: outputPath,
      streetStorePath,
      requestedServiceDate,
      requestedServiceDay,
      job,
    })
    const routingStore = projectRoutingStoreMetadataFromBuild(mergeResult)
    await enqueueProjectWrite(projectId, async () => {
      const current = await readJson(projectFile)
      return writeProject({ ...current, routingStore })
    })
    invalidateProjectRuntimeCaches(projectId)
    return { reused: false, routingStore, sourceStores: inputs, mergeResult, osmStopTransfers, preload }
  } catch (error) {
    await withRetiredRouting({ files: [outputPath] }, () => removeRoutingStoreFamily(outputPath)).catch(() => {})
    await enqueueProjectWrite(projectId, async () => {
      const current = await readJson(projectFile).catch(() => project)
      return writeProject({
        ...current,
        routingStore: projectRoutingStoreStatusMetadata({
          status: 'failed',
          sourceFingerprint,
          current: current.routingStore,
          error: error instanceof Error ? error.message : String(error),
        }),
      })
    }).catch(() => {})
    invalidateProjectRuntimeCaches(projectId)
    throw error
  }
}

async function commitIndexedFeed(projectId, body, options = {}) {
  const project = await readProjectMetadata(projectId)
  const feedId = body.id
  const replacedFeedIds = new Set(options.replaceFeedIds ?? [])
  const importedAt = now()
  const feed = {
    ...body,
    importedAt,
    source: body.source ?? 'local-file',
  }

  const storePath = routingStoreFile(projectId, feedId)
  if (feed.routingStore?.status !== 'ready' || !await exists(storePath)) {
    const error = new Error('A verified SQLite routing store is required before a GTFS feed can be committed.')
    error.statusCode = 500
    throw error
  }
  const storeStats = await fs.stat(storePath)
  const indexedFeed = compactIndexedFeed({
    ...feed,
    routingStore: { ...feed.routingStore, fileName: path.basename(storePath), bytes: storeStats.size },
  })
  const feeds = [
    indexedFeed,
    ...project.feeds.filter((item) => item.id !== feedId && !replacedFeedIds.has(item.id)),
  ]
  const summary = {
    feeds: feeds.length,
    routes: feeds.reduce((sum, item) => sum + Number(item.routeCount ?? 0), 0),
    stops: feeds.reduce((sum, item) => sum + Number(item.stopCount ?? 0), 0),
    transferCandidates: feeds.reduce((sum, item) => sum + Number(item.transferCandidates ?? 0), 0),
    qualityScore: feeds.length
      ? Math.round(feeds.reduce((sum, item) => sum + Number(item.qualityScore ?? 0), 0) / feeds.length)
      : 0,
  }

  const artifact = {
    id: makeId('artifact'),
    schemaVersion: artifactSchemaVersion,
    type: 'validation-summary',
    title: `${feed.name ?? feed.fileName ?? 'Imported feed'} validation`,
    createdAt: importedAt,
    sourceFeedIds: [feedId],
  }

  await writeJsonAtomic(path.join(projectMetaDir(projectId), 'artifacts', `${artifact.id}.json`), {
    ...artifact,
    payload: {
      qualityScore: feed.qualityScore,
      requiredTables: feed.requiredTables,
      optionalTables: feed.optionalTables,
      warnings: feed.warnings,
      tides: feed.tides,
    },
  })

  const retainedArtifacts = (project.artifacts ?? []).filter(
    (candidate) => !(candidate.sourceFeedIds ?? []).some((sourceFeedId) => replacedFeedIds.has(sourceFeedId)),
  )
  const previousStorePaths = options.promoteToProjectStore === true
    ? projectNationalRoutingStorePaths(projectId, project)
    : []
  const updated = await writeProject({
    ...project,
    summary,
    feeds,
    artifacts: [artifact, ...retainedArtifacts],
    ...(options.promoteToProjectStore === true ? {
      routingStore: indexedFeed.routingStore,
      osmStreetIndex: project.osmStreetIndex,
    } : {}),
  })
  if (options.promoteToProjectStore === true) {
    const currentStorePath = routingStoreFile(projectId, feedId)
    const obsoleteStorePaths = previousStorePaths.filter(
      (candidate) => path.resolve(candidate) !== path.resolve(currentStorePath),
    )
    await withRetiredRouting({ files: obsoleteStorePaths }, () => Promise.all(obsoleteStorePaths.map(removeRoutingStoreFamily)))
    await removeFeedArtifactRecords(projectId, replacedFeedIds)
    await fs.rm(path.join(projectMetaDir(projectId), 'rebuild-manifest.json'), { force: true })
  }
  return updated
}

async function persistNationalJob(projectId, job) {
  updateNationalJobTelemetry(job)
  nationalImportJobs.set(job.id, job)
  await writeJsonAtomic(path.join(projectMetaDir(projectId), 'jobs', `${job.id}.json`), job, { pretty: false })
}

async function persistNationalJobProgress(projectId, job) {
  // Progress events can arrive much faster than the UI needs them. Keep the
  // live in-memory record current, but cap metadata writes to reduce preparation
  // overhead on large imports; terminal transitions always use the full writer.
  updateNationalJobTelemetry(job)
  nationalImportJobs.set(job.id, job)
  const observedAt = Date.now()
  const lastPersistedAt = nationalJobProgressPersistedAt.get(job) ?? 0
  if (observedAt - lastPersistedAt < 250) return
  nationalJobProgressPersistedAt.set(job, observedAt)
  await writeJsonAtomic(path.join(projectMetaDir(projectId), 'jobs', `${job.id}.json`), job, { pretty: false })
}

function jobIsTerminal(job) {
  return ['complete', 'failed', 'cancelled'].includes(String(job?.status ?? ''))
}

function recordPreparationMemory(job, message) {
  if (!job || !message?.preparation?.exited) return
  const previous = job.__compilerMemory
  Object.defineProperty(job, '__compilerMemory', {
    configurable: true,
    writable: true,
    enumerable: false,
    value: {
      processes: Number(previous?.processes ?? 0) + 1,
      peakRssBytes: Math.max(Number(previous?.peakRssBytes ?? 0), message.preparation.peakRssBytes),
      lastProcess: message.preparation,
    },
  })
}

function updateNationalJobTelemetry(job) {
  if (!job || typeof job !== 'object') return
  const observedAt = Date.now()
  const phase = String(job.phase || 'preparation')
  if (job.work?.phase && job.work.phase !== phase) delete job.work
  const createdAtMs = Date.parse(String(job.createdAt || ''))
  const state = job.__telemetry ?? {
    phase,
    phaseStartedAt: Number.isFinite(createdAtMs) ? createdAtMs : observedAt,
    finalized: false,
  }
  const phaseTimingsMs = { ...(job.phaseTimingsMs ?? {}) }
  if (state.phase !== phase) {
    phaseTimingsMs[state.phase] = Number(phaseTimingsMs[state.phase] ?? 0)
      + Math.max(0, observedAt - state.phaseStartedAt)
    state.phase = phase
    state.phaseStartedAt = observedAt
  }
  job.schemaVersion = jobSchemaVersion
  job.phaseTimingsMs = phaseTimingsMs
  job.phaseStartedAt = new Date(state.phaseStartedAt).toISOString()
  if (jobIsTerminal(job) && !state.finalized) {
    phaseTimingsMs[phase] = Number(phaseTimingsMs[phase] ?? 0)
      + Math.max(0, observedAt - state.phaseStartedAt)
    state.finalized = true
    const totalMs = Number.isFinite(createdAtMs)
      ? Math.max(0, observedAt - createdAtMs)
      : Object.values(phaseTimingsMs).reduce((sum, value) => sum + Number(value || 0), 0)
    job.preparation = {
      schemaVersion: 'vigo.preparation.v1',
      totalMs,
      phaseTimingsMs: { ...phaseTimingsMs },
      completedAt: job.finishedAt || new Date(observedAt).toISOString(),
      ...(job.__compilerMemory ? { compiler: job.__compilerMemory } : {}),
    }
  }
  Object.defineProperty(job, '__telemetry', {
    value: state,
    configurable: true,
    writable: true,
    enumerable: false,
  })
}

function recoverableNationalJob(job) {
  return Boolean(
    job?.retrySourcePath
    || job?.sourcePath
    || job?.kind === 'national-gtfs-merge'
    || job?.kind === 'wheelchair-prepare',
  )
}

async function recoverPersistedNationalJobs(projectId) {
  const records = await readJsonRecords(path.join(projectMetaDir(projectId), 'jobs'))
  for (const job of records) {
    if (!job?.id || !['queued', 'running'].includes(job.status) || nationalImportJobs.has(job.id)) continue
    Object.assign(job, {
      schemaVersion: jobSchemaVersion,
      status: 'failed',
      phase: 'Preparation interrupted',
      error: 'VIGO was restarted before this preparation job finished. Retry the preserved source to continue.',
      failureCode: 'preparation_interrupted',
      retryable: recoverableNationalJob(job),
      finishedAt: now(),
      updatedAt: now(),
    })
    await persistNationalJob(projectId, job)
  }
  return records
}

function activeNationalProjectJob(projectId, kind) {
  return [...nationalImportJobs.values()].find((job) => (
    job?.projectId === projectId
    && job.kind === kind
    && ['queued', 'running'].includes(job.status)
  ))
}

function reserveNationalImportProject(projectId, kind, { duringMaintenance = false } = {}) {
  if (cityMaintenance.has(projectId) && !duringMaintenance) throw Object.assign(new Error('City cleanup is in progress. Retry the import when it finishes.'), { statusCode: 409 })
  const activeKinds = nationalImportProjects.get(projectId) ?? new Set()
  if (activeKinds.has(kind)) {
    const label = kind === 'osm' ? 'OSM' : kind === 'wheelchair' ? 'wheelchair' : 'GTFS'
    const error = new Error(`This project already has a ${label} import in progress.`)
    error.statusCode = 409
    throw error
  }
  activeKinds.add(kind)
  nationalImportProjects.set(projectId, activeKinds)
}

// A street import replaces the City's street files together. Its fence holds
// both runtimes off them from launch until the job ends, however it ends.
const streetImportFences = new Map()

function releaseNationalImportProject(projectId, kind) {
  if (kind === 'osm') {
    const release = streetImportFences.get(projectId)
    streetImportFences.delete(projectId)
    release?.()
  }
  const activeKinds = nationalImportProjects.get(projectId)
  if (!activeKinds) return
  activeKinds.delete(kind)
  if (!activeKinds.size) nationalImportProjects.delete(projectId)
}

function cleanupUploadedSource(sourcePath, enabled) {
  let removed = false
  return async () => {
    if (!enabled || removed) return
    removed = true
    await fs.rm(sourcePath, { force: true }).catch(() => {})
  }
}

async function launchNationalImportWorker(projectId, kind, job, workerUrl, workerData) {
  try {
    if (kind === 'osm') {
      streetPreparationManager.invalidate(streetStoreFile(projectId))
      // Timetable workers also map this City's street files. Every owner is
      // released before the import replaces the files, and nothing may
      // reopen them until the job ends: work held by the fence (a resident
      // City's warm routes, an interrupted request, a preparation warm-up)
      // would otherwise map files the compiler is replacing, which Windows
      // refuses. releaseNationalImportProject lifts it on every outcome.
      const project = await readProjectMetadata(projectId)
      streetImportFences.set(projectId, await withRetiredRouting.retain({
        files: [streetStoreFile(projectId), ...projectNationalRoutingStorePaths(projectId, project)],
      }))
    }
    await persistNationalJob(projectId, job)
    return new PreparationProcess(workerUrl, { workerData })
  } catch (error) {
    releaseNationalImportProject(projectId, kind)
    throw error
  }
}

async function stageUploadedProjectFile(projectId, request, { kind, extensions }) {
  await readProjectMetadata(projectId)
  const url = new URL(request.url ?? '/', `http://${request.headers.host ?? '127.0.0.1'}`)
  const requestedName = path.basename(url.searchParams.get('fileName') || '')
  const fileName = requestedName.replace(/[^a-zA-Z0-9._ -]/g, '-').trim()
  if (!fileName || !extensions.some((extension) => fileName.toLowerCase().endsWith(extension))) {
    const error = new Error(`Choose a ${extensions.join(' or ')} source file.`)
    error.statusCode = 400
    throw error
  }

  const declaredBytes = Number(request.headers['content-length'] ?? 0)
  if (declaredBytes > maxSourceUploadBytes) {
    const error = new Error(`Source file exceeds the ${Math.round(maxSourceUploadBytes / 1_000_000_000)} GB local upload limit.`)
    error.statusCode = 413
    throw error
  }

  const stagingDirectory = path.join(projectMetaDir(projectId), 'staging')
  await fs.mkdir(stagingDirectory, { recursive: true })
  const stagedPath = path.join(stagingDirectory, `${makeId(kind)}-${fileName}`)
  const writingPath = `${stagedPath}.uploading`
  const handle = await fs.open(writingPath, 'wx')
  let byteLength = 0
  try {
    for await (const chunk of request) {
      const buffer = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
      byteLength += buffer.byteLength
      if (byteLength > maxSourceUploadBytes) {
        const error = new Error(`Source file exceeds the ${Math.round(maxSourceUploadBytes / 1_000_000_000)} GB local upload limit.`)
        error.statusCode = 413
        throw error
      }
      await handle.write(buffer)
    }
    if (!byteLength) {
      const error = new Error('The uploaded source file is empty.')
      error.statusCode = 400
      throw error
    }
    await handle.sync()
    await handle.close()
    await fs.rename(writingPath, stagedPath)
    return {
      sourcePath: stagedPath,
      cleanupSource: true,
      sourceBytes: byteLength,
      ...(kind === 'gtfs' && { handoff: vtfsOrigin(request.headers['x-vtfs-handoff']) }),
      fileName,
      ...(kind === 'gtfs' && url.searchParams.get('replaceProjectSchedule') === 'true'
        ? { replaceProjectSchedule: true }
        : {}),
      ...(kind === 'gtfs' && url.searchParams.get('preloadServiceDate')
        ? { preloadServiceDate: url.searchParams.get('preloadServiceDate') }
        : {}),
      ...(kind === 'gtfs' && url.searchParams.get('preloadServiceDay')
        ? { preloadServiceDay: url.searchParams.get('preloadServiceDay') }
        : {}),
      ...(kind === 'osm' ? { privateAccess: url.searchParams.get('privateAccess') ?? 'public' } : {}),
    }
  } catch (error) {
    await handle.close().catch(() => {})
    await fs.rm(writingPath, { force: true }).catch(() => {})
    throw error
  }
}

async function startNationalGtfsImport(projectId, body) {
  const sourcePath = path.resolve(String(body?.sourcePath ?? ''))
  const cleanupSource = body?.cleanupSource === true
  const sourceName = path.basename(String(body?.fileName || sourcePath))
  const sourceStats = await fs.stat(sourcePath).catch(() => null)
  if (!sourceStats?.isFile() || !/\.zip$/i.test(sourcePath)) {
    const error = new Error('Choose a readable GTFS ZIP file.')
    error.statusCode = 400
    throw error
  }
  const project = await readProjectMetadata(projectId)
  // Adding a feed would combine it with a built timetable; replacing the whole
  // schedule retires that timetable deliberately.
  const builtTimetable = body?.replaceProjectSchedule === true ? null : builtTimetableFeed(projectId, project.feeds)
  if (builtTimetable) throw builtTimetableConflict(builtTimetable)
  reserveNationalImportProject(projectId, 'gtfs')
  const streetStorePath = (
    project.osmStreetIndex?.status === 'ready'
    && await exists(streetStoreFile(projectId))
  )
    ? streetStoreFile(projectId)
    : ''
  const replaceProjectSchedule = body?.replaceProjectSchedule === true
  const replaceFeedIds = replaceProjectSchedule ? project.feeds.map((feed) => feed.id) : []
  const feedId = await newFeedId(projectId, project.feeds)
  const job = {
    schemaVersion: jobSchemaVersion,
    id: makeId('national_gtfs'),
    kind: 'national-gtfs-import',
    label: sourceName,
    status: 'running',
    phase: 'Starting GTFS routing-store build',
    progress: 0,
    detail: '',
    createdAt: now(),
    projectId,
    sourcePath: cleanupSource ? undefined : sourcePath,
    retrySourcePath: sourcePath,
    sourceFile: sourceName,
    stagedUpload: cleanupSource,
    feedId,
    ...(vtfsOrigin(body?.handoff) && { handoff: vtfsOrigin(body.handoff) }),
    preloadServiceDate: body?.preloadServiceDate,
    preloadServiceDay: body?.preloadServiceDay,
    retryable: true,
    ...(replaceProjectSchedule ? { replaceProjectSchedule, replaceFeedIds } : {}),
  }
  const outputPath = routingStoreFile(projectId, feedId)
  let committed = false
  const removeUploadedSource = cleanupUploadedSource(sourcePath, cleanupSource)
  const worker = await launchNationalImportWorker(
    projectId,
    'gtfs',
    job,
    new URL('./national-gtfs-worker.mjs', import.meta.url),
    { zipPath: sourcePath, outputPath },
  )
  let terminalMessageReceived = false
  worker.on('message', async (message) => {
    try {
      if (job.cancelRequested) return
      recordPreparationMemory(job, message)
      if (message?.type === 'progress') {
        Object.assign(job, jobProgressUpdate(message.progress, job))
        await persistNationalJobProgress(projectId, job)
      } else if (message?.type === 'complete') {
        terminalMessageReceived = true
        if (job.cancelRequested) return
        const importResult = { ...message.result, sourceFile: sourceName }
        let osmStopTransfers = null
        if (streetStorePath) {
          Object.assign(job, {
            phase: 'Building exact pedestrian stop transfers',
            progress: 0.94,
            detail: 'Preparing the imported timetable against the project street graph',
            updatedAt: now(),
          })
          await persistNationalJob(projectId, job)
          const prepared = await nationalRouteWorkerPool.dispatch(
            outputPath,
            'prepare-transfers',
            { streetStorePath },
            undefined,
            (progress) => {
              const fraction = Math.max(0, Math.min(1, Number(progress?.progress ?? 0)))
              Object.assign(job, {
                ...jobProgressUpdate({ ...progress, phase: progress?.phase || 'Building exact pedestrian stop transfers' }, job),
                progress: 0.94 + fraction * 0.055,
                detail: progress?.detail ?? job.detail,
                updatedAt: now(),
              })
            },
          )
          osmStopTransfers = prepared.osmStopTransfers
          if (job.cancelRequested) return
          Object.assign(job, {
            phase: 'Publishing routing store',
            progress: 0.995,
            detail: `${Number(osmStopTransfers?.edgeCount ?? 0).toLocaleString()} directed pedestrian transfers`,
            updatedAt: now(),
          })
          await persistNationalJob(projectId, job)
        }
        const preload = await preloadNationalBuiltStore({
          storePath: outputPath,
          streetStorePath,
          requestedServiceDate: body?.preloadServiceDate,
          requestedServiceDay: body?.preloadServiceDay,
          job,
        })
        if (job.cancelRequested) return
        const feed = nationalFeedSummary(outputPath, importResult, feedId)
        const handoff = vtfsOrigin(job.handoff ?? importResult.vtfsOrigin)
        if (handoff) feed.handoff = handoff
        await enqueueProjectWrite(projectId, () => commitIndexedFeed(projectId, feed, {
          replaceFeedIds,
          promoteToProjectStore: replaceProjectSchedule,
        }))
        committed = true
        if (job.cancelRequested) return
        const projectRouting = await buildProjectRoutingStore(projectId, {
          job,
          requestedServiceDate: body?.preloadServiceDate,
          requestedServiceDay: body?.preloadServiceDay,
        })
        // Keep the job running until cleanup finishes. Once complete is visible,
        // publish its preparation record synchronously before another poll.
        await removeUploadedSource()
        Object.assign(job, {
          status: 'complete', phase: 'Routing store ready', progress: 1,
          detail: `${Number(projectRouting.routingStore?.connectionCount ?? message.result.connectionCount).toLocaleString()} combined connections`,
          result: {
            feedId,
            store: feed.routingStore,
            combinedStore: projectRouting.routingStore,
            combinedSourceStores: projectRouting.sourceStores,
            buildSeconds: message.result.buildSeconds,
            ...(osmStopTransfers ? { osmStopTransfers } : {}),
            preload,
            ...(projectRouting.mergeResult ? { merge: projectRouting.mergeResult } : {}),
            ...(projectRouting.osmStopTransfers ? { combinedOsmStopTransfers: projectRouting.osmStopTransfers } : {}),
            ...(projectRouting.preload ? { combinedPreload: projectRouting.preload } : {}),
          },
          finishedAt: now(),
          updatedAt: now(),
        })
        // A poll can observe 'complete' now; a follow-up import must not see 409.
        releaseNationalImportProject(projectId, 'gtfs')
        await persistNationalJob(projectId, job)
        prepareWheelchairAfterImport(projectId)
      } else if (message?.type === 'failed') {
        terminalMessageReceived = true
        Object.assign(job, { status: 'failed', phase: 'Import failed', error: message.error ?? 'Unknown import error', finishedAt: now(), updatedAt: now() })
        await removeRoutingStoreFamily(outputPath)
        await persistNationalJob(projectId, job)
        releaseNationalImportProject(projectId, 'gtfs')
      }
    } catch (error) {
      if (job.cancelRequested) return
      Object.assign(job, { status: 'failed', phase: 'Import failed', error: jobFailure(error), finishedAt: now(), updatedAt: now() })
      if (!committed) await removeRoutingStoreFamily(outputPath).catch(() => {})
      await persistNationalJob(projectId, job).catch(() => {})
      releaseNationalImportProject(projectId, 'gtfs')
    }
  })
  worker.on('error', async (error) => {
    if (job.cancelRequested) return
    terminalMessageReceived = true
    Object.assign(job, { status: 'failed', phase: 'Import failed', error: jobFailure(error), finishedAt: now(), updatedAt: now() })
    if (!committed) await removeRoutingStoreFamily(outputPath).catch(() => {})
    await persistNationalJob(projectId, job).catch(() => {})
    releaseNationalImportProject(projectId, 'gtfs')
  })
  worker.on('exit', async (code) => {
    if (terminalMessageReceived || job.cancelRequested || job.status !== 'running') return
    Object.assign(job, {
      status: 'failed',
      phase: 'Import failed',
      error: `GTFS import worker exited before completion (code ${code}).`,
      finishedAt: now(),
      updatedAt: now(),
    })
    if (!committed) await removeRoutingStoreFamily(outputPath).catch(() => {})
    await persistNationalJob(projectId, job).catch(() => {})
    releaseNationalImportProject(projectId, 'gtfs')
  })
  Object.defineProperty(job, 'cancel', {
    configurable: true,
    enumerable: false,
    value: async () => {
      if (jobIsTerminal(job)) return job
      if (committed) return job
      job.cancelRequested = true
      terminalMessageReceived = true
      await worker.terminate().catch(() => {})
      if (!committed) await removeRoutingStoreFamily(outputPath).catch(() => {})
      Object.assign(job, {
        status: 'cancelled',
        phase: 'Preparation cancelled',
        error: 'Preparation was cancelled. The source was kept so it can be retried.',
        failureCode: 'preparation_cancelled',
        retryable: true,
        finishedAt: now(),
        updatedAt: now(),
      })
      await persistNationalJob(projectId, job).catch(() => {})
      releaseNationalImportProject(projectId, 'gtfs')
      return job
    },
  })
  return job
}

async function startNationalGtfsMerge(projectId, body = {}, options = {}) {
  const projectFile = path.join(projectMetaDir(projectId), 'project.json')
  const project = await readJson(projectFile)
  assertBuiltTimetableAlone(projectId, project.feeds)
  const inputs = await readyProjectRoutingInputs(projectId, project)
  if (inputs.length < 2) {
    const error = new Error('At least two ready GTFS feeds are required before building a combined routing store.')
    error.statusCode = 409
    throw error
  }
  if (await projectRoutingStoreMatchesInputs(projectId, project, inputs)) {
    const job = {
      schemaVersion: jobSchemaVersion,
      id: makeId('national_gtfs_merge'),
      kind: 'national-gtfs-merge',
      label: 'Combined GTFS routing store',
      status: 'complete',
      phase: 'Routing store ready',
      progress: 1,
      detail: `${inputs.length} GTFS feeds already combined`,
      createdAt: now(),
      finishedAt: now(),
      updatedAt: now(),
      projectId,
      preloadServiceDate: body.preloadServiceDate,
      preloadServiceDay: body.preloadServiceDay,
      result: { combinedStore: project.routingStore, combinedSourceStores: inputs },
    }
    await persistNationalJob(projectId, job)
    return job
  }
  const activeMerge = activeNationalProjectJob(projectId, 'national-gtfs-merge')
  if (activeMerge) return activeMerge
  reserveNationalImportProject(projectId, 'gtfs', options)
  const job = {
    schemaVersion: jobSchemaVersion,
    id: makeId('national_gtfs_merge'),
    kind: 'national-gtfs-merge',
    label: 'Combined GTFS routing store',
    status: 'running',
    phase: 'Preparing combined exact timetable',
    progress: 0.02,
    detail: `${inputs.length} ready GTFS feeds`,
    createdAt: now(),
    projectId,
    sourceFeedIds: inputs.map((input) => input.scope),
    preloadServiceDate: body.preloadServiceDate,
    preloadServiceDay: body.preloadServiceDay,
    retryable: true,
  }
  const buildingRoutingStore = projectRoutingStoreStatusMetadata({
    status: 'building',
    sourceFingerprint: projectRoutingInputsFingerprint(inputs),
    current: project.routingStore,
  })
  try {
    await enqueueProjectWrite(projectId, async () => {
      const current = await readJson(projectFile)
      return writeProject({ ...current, routingStore: buildingRoutingStore })
    })
    await persistNationalJob(projectId, job)
  } catch (error) {
    releaseNationalImportProject(projectId, 'gtfs')
    throw error
  }

  Object.defineProperty(job, 'cancel', {
    configurable: true,
    enumerable: false,
    value: async () => {
      if (jobIsTerminal(job)) return job
      job.cancelRequested = true
      await job.cancelWorker?.()
      Object.assign(job, {
        status: 'cancelled',
        phase: 'Preparation cancelled',
        error: 'Combined routing preparation was cancelled. Retry it when the feeds are ready.',
        failureCode: 'preparation_cancelled',
        retryable: true,
        finishedAt: now(),
        updatedAt: now(),
      })
      await persistNationalJob(projectId, job).catch(() => {})
      releaseNationalImportProject(projectId, 'gtfs')
      return job
    },
  })

  void (async () => {
    try {
      if (job.cancelRequested) return
      const result = await buildProjectRoutingStore(projectId, {
        job,
        requestedServiceDate: body.preloadServiceDate,
        requestedServiceDay: body.preloadServiceDay,
      })
      if (job.cancelRequested) return
      Object.assign(job, {
        status: 'complete',
        phase: 'Routing store ready',
        progress: 1,
        detail: `${Number(result.routingStore?.connectionCount ?? 0).toLocaleString()} combined connections`,
        result: {
          combinedStore: result.routingStore,
          combinedSourceStores: result.sourceStores,
          ...(result.mergeResult ? { merge: result.mergeResult } : {}),
          ...(result.osmStopTransfers ? { osmStopTransfers: result.osmStopTransfers } : {}),
          ...(result.preload ? { preload: result.preload } : {}),
        },
        finishedAt: now(),
        updatedAt: now(),
      })
    } catch (error) {
      if (job.cancelRequested) return
      Object.assign(job, {
        status: 'failed',
        phase: 'Combined routing-store build failed',
        error: jobFailure(error),
        finishedAt: now(),
        updatedAt: now(),
      })
    }
    await persistNationalJob(projectId, job).catch(() => {})
    releaseNationalImportProject(projectId, 'gtfs')
  })()
  return job
}

// Only the compiler's street files belong to this replacement. Leave other
// files in the City's OSM directory untouched. Roll back in reverse order
// while the routing fence and the project write queue are still held.
async function publishPreparedStreets(current, index, staged) {
  const store = streetStoreFile(current.id)
  const directory = path.dirname(store)
  const base = path.basename(store)
  const previous = path.join(projectMetaDir(current.id), path.basename(staged) + '.previous')
  const prepared = new Set(await fs.readdir(staged))
  if (!prepared.has(base)) throw new Error('Street compiler did not produce a street store.')
  const moved = []
  async function move(from, to) {
    await replaceFile(from, to)
    moved.push([from, to])
  }
  await fs.mkdir(directory, { recursive: true })
  await fs.mkdir(previous)
  let writingMetadata = false
  try {
    // A new hierarchy invalidates access profiles even for the same PBF.
    // Retire them with the old street files so rollback restores both.
    const stores = projectNationalRoutingStorePaths(current.id, current)
    for (const file of await streetAccessProfiles(stores)) {
      if (file.endsWith('.bin')) await move(file, path.join(previous, path.basename(file)))
    }
    for (const name of await fs.readdir(directory)) {
      const suffix = name.startsWith(base) ? name.slice(base.length) : ''
      if (prepared.has(name) || /^(?:-(?:wal|shm|journal)$|\.(?:street-accelerator-|drive-accelerator-|terminal-access-v))/.test(suffix)) {
        await move(path.join(directory, name), path.join(previous, name))
      }
    }
    for (const name of prepared) await move(path.join(staged, name), path.join(directory, name))
    writingMetadata = true
    const updated = await writeProject({ ...current, osmStreetIndex: index })
    await fs.rm(previous, { recursive: true, force: true }).catch(error => console.warn('Unable to remove retired street files:', error.message))
    return updated
  } catch (error) {
    // Keep the previous directory for recovery if restoring a file itself fails.
    for (const [from, to] of moved.reverse()) await replaceFile(to, from)
    await fs.rmdir(previous).catch(() => {})
    if (writingMetadata) await writeProject(current)
    throw error
  }
}

async function streetAccessProfiles(stores) {
  const directories = new Map()
  for (const store of stores) {
    const directory = path.dirname(store)
    if (!directories.has(directory)) directories.set(directory, new Set())
    directories.get(directory).add(path.basename(store))
  }
  const files = []
  for (const [directory, names] of directories) {
    for (const name of await fs.readdir(directory)) {
      const marker = name.lastIndexOf('.native-access-profile.')
      if (marker > 0 && names.has(name.slice(0, marker))) files.push(path.join(directory, name))
    }
  }
  return files
}

async function startNationalOsmImport(projectId, body) {
  const privateAccess = body?.privateAccess ?? 'public'
  if (!['public', 'endpoints'].includes(privateAccess)) {
    const error = new Error('Pedestrian access must be public or endpoints.')
    error.statusCode = 400
    throw error
  }
  const sourcePath = path.resolve(String(body?.sourcePath ?? ''))
  const cleanupSource = body?.cleanupSource === true
  const sourceName = path.basename(String(body?.fileName || sourcePath))
  const sourceStats = await fs.stat(sourcePath).catch(() => null)
  if (!sourceStats?.isFile() || !/\.pbf$/i.test(sourcePath)) {
    const error = new Error('Choose a readable OpenStreetMap PBF file.')
    error.statusCode = 400
    throw error
  }
  const project = await readProjectMetadata(projectId)
  const routingStorePath = privateAccess === 'endpoints'
    ? (await requireRoutingStore(projectId, project, '__project__')).storePath : undefined
  reserveNationalImportProject(projectId, 'osm')
  const job = {
    schemaVersion: jobSchemaVersion,
    id: makeId('national_osm'), kind: 'national-osm-import', label: sourceName, status: 'running',
    phase: 'Starting walk and drive street-index build', progress: 0, detail: '', createdAt: now(),
    sourcePath: cleanupSource ? undefined : sourcePath,
    retrySourcePath: sourcePath,
    sourceFile: sourceName,
    privateAccess,
    stagedUpload: cleanupSource,
    projectId,
    retryable: true,
  }
  const outputPath = streetStoreFile(projectId)
  // The compiler writes SQLite before the accelerators and endpoint overlay.
  // Never point a build that can still fail at a prepared City's live streets.
  const staged = path.join(projectMetaDir(projectId), 'staging', job.id)
  const removeUploadedSource = cleanupUploadedSource(sourcePath, cleanupSource)
  const worker = await launchNationalImportWorker(
    projectId,
    'osm',
    job,
    new URL('./national-osm-worker.mjs', import.meta.url),
    {
      pbfPath: sourcePath,
      outputPath: path.join(staged, path.basename(outputPath)),
      buildDrivingProfile: true,
      privateAccess,
      routingStorePath,
    },
  )
  // Exit, error and cancellation can race a terminal message. Whichever
  // arrives first owns the transition and releases the fence exactly once.
  let finishing
  let progressWrite = Promise.resolve()
  const finish = action => {
    finishing ??= Promise.resolve().then(async () => {
      let patch
      try {
        patch = await action()
      } catch (error) {
        patch = { status: 'failed', phase: 'Street indexing failed', error: jobFailure(error) }
      }
      await fs.rm(staged, { recursive: true, force: true, maxRetries: 5 }).catch(error => console.warn('Unable to remove staged streets:', error.message))
      await progressWrite
      Object.assign(job, patch, { finishedAt: now(), updatedAt: now() })
      // Release before exposing the terminal status to the next route.
      releaseNationalImportProject(projectId, 'osm')
      await persistNationalJob(projectId, job).catch(error => console.warn('Unable to save street job:', error.message))
      if (job.status === 'complete') prepareWheelchairAfterImport(projectId)
      return job
    })
    return finishing
  }
  const fail = error => finish(() => { throw error })
  worker.on('message', message => {
    if (finishing) return
    recordPreparationMemory(job, message)
    if (message?.type === 'progress') {
      Object.assign(job, jobProgressUpdate(message.progress, job))
      progressWrite = progressWrite.then(() => persistNationalJobProgress(projectId, job))
        .catch(error => console.warn('Unable to save street progress:', error.message))
      return
    }
    if (message?.type === 'failed') return fail(new Error(message.error ?? 'Unknown OSM error'))
    if (message?.type !== 'complete') return
    void finish(async () => {
      const result = { ...message.result, path: outputPath, sourceFile: sourceName }
      // The compiler reports the same drive snapshot under both summaries.
      if (result.driveSnapshot?.snapshotPath) {
        const snapshotPath = path.join(path.dirname(outputPath), path.basename(result.driveSnapshot.snapshotPath))
        result.driveSnapshot = { ...result.driveSnapshot, snapshotPath }
        result.runtimeCompaction = { ...result.runtimeCompaction, drive: result.driveSnapshot }
      }
      const detail = `${result.edgeCount.toLocaleString()} walk + ${result.driveEdgeCount.toLocaleString()} drive edges`
      const index = {
        schemaVersion: result.schemaVersion, status: 'ready', fileName: sourceName,
        sourceModel: result.sourceModel,
        sourceBytes: result.sourceBytes,
        sourceFingerprint: result.sourceFingerprint,
        bytes: result.bytes, nodeCount: result.nodeCount,
        storageLayout: result.storageLayout,
        runtimeCompaction: result.runtimeCompaction,
        walkNodeCount: result.walkNodeCount,
        edgeCount: result.edgeCount, wayCount: result.wayCount,
        driveNodeCount: result.driveNodeCount,
        driveEdgeCount: result.driveEdgeCount,
        driveWayCount: result.driveWayCount,
        drivingWeightModel: result.drivingWeightModel,
        walkAccelerator: result.walkAccelerator,
        driveAccelerator: result.driveAccelerator,
        driveSnapshot: result.driveSnapshot,
        cch: result.cch,
        terminalAccess: result.terminalAccess,
        directionRestrictedWayCount: result.directionRestrictedWayCount,
        directionExcludedWayCount: result.directionExcludedWayCount,
        uncertainConveyingWayCount: result.uncertainConveyingWayCount,
        builtAt: result.builtAt,
      }
      const project = await enqueueProjectWrite(projectId, async () => {
        const current = await readProjectMetadata(projectId)
        return publishPreparedStreets(current, index, staged)
      })
      await removeUploadedSource()
      void prepareProjectStreets(projectId, project).catch(error => {
        console.warn(`Unable to start street preparation for ${projectId}:`, error.message)
      })
      return { status: 'complete', phase: 'Street index ready', progress: 1, detail, result }
    })
  })
  worker.on('error', fail)
  worker.on('exit', code => {
    if (!finishing) void fail(new Error(`OSM import worker exited before completion (code ${code}).`))
  })
  Object.defineProperty(job, 'cancel', {
    configurable: true,
    enumerable: false,
    value: () => finish(async () => {
      job.cancelRequested = true
      await worker.terminate().catch(() => {})
      return {
        status: 'cancelled', phase: 'Preparation cancelled',
        error: 'Preparation was cancelled. The source was kept so it can be retried.',
        failureCode: 'preparation_cancelled', retryable: true,
      }
    }),
  })
  return job
}

async function startWheelchairPreparation(projectId, request) {
  const project = await readProjectMetadata(projectId)
  const directory = projectMetaDir(projectId)
  const sources = await wheelchairBuildSources(directory, project, request).catch(error => { throw Object.assign(error, { statusCode: 409 }) })
  const existing = activeNationalProjectJob(projectId, 'wheelchair-prepare')
  if (existing?.feedId === sources.feedId) return existing
  reserveNationalImportProject(projectId, 'wheelchair')
  const controller = new AbortController()
  const job = { schemaVersion: jobSchemaVersion, id: makeId('wheelchair'), kind: 'wheelchair-prepare',
    label: 'Wheelchair routing', projectId, feedId: sources.feedId, status: 'running',
    phase: 'Preparing accessible streets and transit', progress: 0, createdAt: now(), retryable: true }
  try { await persistNationalJob(projectId, job) } catch (error) { releaseNationalImportProject(projectId, 'wheelchair'); throw error }
  const completed = buildStudioWheelchair({ directory, sources, signal: controller.signal,
    // The wheelchair City is fenced by its root: its first publish, before it
    // has a network.json, must not stop the parent City's processes.
    publish: replace => withRetiredRouting({ cities: [path.join(directory, 'wheelchair')] }, replace),
    readProject: () => readProjectMetadata(projectId), onProgress: phase => {
      if (controller.signal.aborted) return
      Object.assign(job, { phase, updatedAt: now() })
      void persistNationalJobProgress(projectId, job)
    },
  }).then(result => Object.assign(job, { status: 'complete', phase: 'Wheelchair routing ready', result, progress: 1 }))
    .catch(error => Object.assign(job, { status: controller.signal.aborted ? 'cancelled' : 'failed',
      phase: 'Wheelchair preparation stopped', error: error.message }))
    .finally(async () => {
      Object.assign(job, { finishedAt: now(), updatedAt: now() })
      releaseNationalImportProject(projectId, 'wheelchair')
      await persistNationalJob(projectId, job)
    })
  Object.defineProperty(job, 'cancel', { value: async () => { controller.abort(); await completed; return job } })
  return job
}

// A prepared City includes wheelchair routing. Once the timetable and streets it
// is compiled from are imported, prepare it in the background unless a current
// profile exists or is being prepared. Opening a City without one, for example
// after VIGO stopped during preparation, starts it once per run, so a cancelled
// preparation waits for the next import or restart.
const defaultWheelchairStarts = new Set()
async function prepareDefaultWheelchair(projectId, { imported = false } = {}) {
  const active = activeNationalProjectJob(projectId, 'wheelchair-prepare')
  if (active || (!imported && defaultWheelchairStarts.has(projectId))) return active ?? null
  const project = await readProjectMetadata(projectId)
  const directory = projectMetaDir(projectId)
  if (studioWheelchairAvailability(directory, project, {}).available) return null
  const sources = await wheelchairBuildSources(directory, project, {}).catch(() => null)
  if (!sources) return null
  defaultWheelchairStarts.add(projectId)
  return startWheelchairPreparation(projectId, { feedId: sources.feedId })
}

function prepareWheelchairAfterImport(projectId) {
  void prepareDefaultWheelchair(projectId, { imported: true }).catch((error) => {
    console.warn(`Unable to start wheelchair preparation for ${projectId}:`, error.message)
  })
}

async function readNationalImportJob(projectId, jobId) {
  const memoryJob = nationalImportJobs.get(jobId)
  if (memoryJob?.projectId === projectId) return memoryJob
  if (memoryJob) {
    const error = new Error('National import job was not found for this project.')
    error.statusCode = 404
    throw error
  }
  const job = await readJson(path.join(projectMetaDir(projectId), 'jobs', `${jobId}.json`)).catch(() => null)
  if (!job) {
    const error = new Error('National preparation job was not found.')
    error.statusCode = 404
    throw error
  }
  if (['queued', 'running'].includes(job.status)) {
    Object.assign(job, {
      schemaVersion: jobSchemaVersion,
      status: 'failed',
      phase: 'Preparation interrupted',
      error: 'VIGO was restarted before this preparation job finished. Retry the preserved source to continue.',
      failureCode: 'preparation_interrupted',
      retryable: recoverableNationalJob(job),
      finishedAt: now(),
      updatedAt: now(),
    })
    await persistNationalJob(projectId, job)
  }
  return job
}

async function cancelNationalImportJob(projectId, jobId) {
  const job = await readNationalImportJob(projectId, jobId)
  if (jobIsTerminal(job)) return job
  if (typeof job.cancel === 'function') return job.cancel()
  const error = new Error('This preparation job is no longer attached to a live worker. Reload the City and retry it.')
  error.statusCode = 409
  error.code = 'preparation_worker_unavailable'
  throw error
}

async function retryNationalImportJob(projectId, jobId) {
  const previous = await readNationalImportJob(projectId, jobId)
  if (!['failed', 'cancelled'].includes(previous.status)) {
    const error = new Error('Only a failed or cancelled preparation job can be retried.')
    error.statusCode = 409
    throw error
  }
  if (previous.kind === 'wheelchair-prepare') return startWheelchairPreparation(projectId, { feedId: previous.feedId })
  if (previous.kind === 'national-gtfs-merge') {
    const retriedMerge = await startNationalGtfsMerge(projectId, {
      preloadServiceDate: previous.preloadServiceDate,
      preloadServiceDay: previous.preloadServiceDay,
    })
    retriedMerge.retryOf = previous.id
    await persistNationalJob(projectId, retriedMerge)
    return retriedMerge
  }
  const retrySourcePath = path.resolve(String(previous.retrySourcePath || previous.sourcePath || ''))
  const sourceStats = await fs.stat(retrySourcePath).catch(() => null)
  if (!sourceStats?.isFile()) {
    const error = new Error('The preserved source is no longer available. Select the GTFS ZIP or OSM PBF again.')
    error.statusCode = 409
    error.code = 'preparation_source_missing'
    throw error
  }
  const common = {
    sourcePath: retrySourcePath,
    fileName: previous.sourceFile || previous.label,
    handoff: previous.handoff,
    cleanupSource: previous.stagedUpload === true,
    preloadServiceDate: previous.preloadServiceDate,
    preloadServiceDay: previous.preloadServiceDay,
    privateAccess: previous.privateAccess,
  }
  const retried = previous.kind === 'national-osm-import'
    ? await startNationalOsmImport(projectId, common)
    : await startNationalGtfsImport(projectId, {
      ...common,
      replaceProjectSchedule: previous.replaceProjectSchedule === true,
    })
  retried.retryOf = previous.id
  await persistNationalJob(projectId, retried)
  return retried
}

async function requireCaseRoutingStore(projectId, project, body) {
  const feedIds = cityCaseFeedIds(project, body)
  // Reach comparisons need both timetable groups in the combined store.
  const independentFeed = feedIds?.length === 1 && body?.baselineFeedIds === undefined
  const feedId = feedIds ? (independentFeed ? feedIds[0] : '') : String(body?.feedId ?? project.defaultRoutingFeedId ?? '')
  if (independentFeed) return { ...await requireRoutingStore(projectId, project, feedId), feedId, feedIds }
  if (feedIds && project.feeds.length > 1 && project.routingStore?.status !== 'ready') {
    const error = new Error('Wait for the combined City timetable to finish preparing.')
    error.statusCode = 409
    throw error
  }
  const selection = await requireRoutingStore(projectId, project, feedId)
  const availableScopes = feedIds ? await routingStoreSourceScopes(selection.storePath) : []
  if (feedIds && project.feeds.length > 1 && feedIds.some(id => !availableScopes.includes(id))) {
    const error = new Error('The City timetable is out of date. Finish preparing its GTFS sources before running this case.')
    error.statusCode = 409
    throw error
  }
  return { ...selection, feedId, feedIds, sourceScopes: feedIds && availableScopes.length ? feedIds : undefined }
}

/**
 * The native City that answers a Studio Route: the wheelchair City, the City
 * case's store of a merged City, or a feed's own store.
 */
async function nativeRouteSelection(projectId, project, body) {
  const mode = ['walk', 'drive', 'bike'].includes(body?.mode) ? body.mode : 'transit'
  const wheelchair = studioWheelchairSelection(projectMetaDir(projectId), project, body)
  if (wheelchair) {
    return {
      layout: nativeLayout(path.dirname(path.dirname(wheelchair.storePath))),
      storePath: wheelchair.storePath,
      streetPath: wheelchair.streetPath,
      feed: wheelchair.feed,
      wheelchair: true,
    }
  }
  const streetPath = project.osmStreetIndex?.status === 'ready' && await exists(streetStoreFile(projectId))
    ? streetStoreFile(projectId)
    : undefined
  if (!streetPath) {
    // Studio routes on a City, and a City includes its streets.
    const error = new Error(project.osmStreetIndex
      ? 'Routing needs a ready OpenStreetMap street index. Rebuild the OpenStreetMap street index.'
      : 'Routing needs this City\'s OpenStreetMap streets. Add an OSM extract in City data.')
    error.statusCode = 409
    error.code = 'street_index_required'
    throw error
  }
  if (project.osmStreetIndex?.cch?.ready !== true) {
    const error = new Error(
      'The saved OSM street index is from an older or incomplete build. Rebuild the OpenStreetMap street index before routing between map points.',
    )
    error.statusCode = 409
    error.code = 'street_index_stale'
    error.routingStatus = 'stale'
    throw error
  }
  const selection = mode === 'transit'
    ? await requireCaseRoutingStore(projectId, project, body)
    : await requireRoutingStore(projectId, project, String(body?.feedId ?? ''))
  return {
    layout: nativeLayout(projectMetaDir(projectId), selection.storePath),
    storePath: selection.storePath,
    streetPath,
    feed: selection.feed,
    feedIds: selection.feedIds,
    sourceScopes: selection.sourceScopes,
  }
}

/**
 * Ask the native City, preparing a Studio project's derived artifacts first
 * when its stores changed since they were last prepared (the JavaScript City
 * preparation step writes them; queries never do).
 */
async function queryNativeCity(selection, request, signal, { afterPreparation = true, publication } = {}) {
  // A route sent while its City opens waits for that preparation rather than
  // opening another process and activating the date twice.
  const preparing = afterPreparation && preparingLayouts.get(selection.layout.key)
  if (preparing) await preparing.catch(() => {})
  try {
    return await nativeRuntime.query(selection.layout, request, signal, { publication })
  } catch (error) {
    if (!(error instanceof NativeCityUnavailableError) || !error.preparation || selection.wheelchair) throw error
    nativePreparationStats.repaired += 1
    await nationalRouteWorkerPool.prepareRoutingAccess(selection.storePath, {
      reason: 'native-runtime-preparation',
      signal,
      context: {
        ...currentNationalRoutingServiceContext(),
        ...(typeof request.serviceDate === 'string' ? { serviceDate: request.serviceDate, serviceDay: serviceDayForDate(request.serviceDate) } : {}),
        streetStorePath: selection.streetPath,
      },
    })
    // The prepared files are on disk; the JavaScript worker need not stay resident.
    await nationalRouteWorkerPool.retire(selection.storePath, { idleOnly: true })
    return nativeRuntime.query(selection.layout, request, signal, { publication })
  }
}

// Opening a City and activating a service date happen in the native runtime.
// Studio keeps no JavaScript copy of the streets, access profile or
// timetable: the worker only writes a project's derived files when the runtime
// reports them missing or stale, and is retired once they are on disk.
const nativePreparationStats = { started: 0, completed: 0, failed: 0, repaired: 0 }
const nativePreparations = new Map()
const preparingLayouts = new Map()
/**
 * Open the selected mode's network. Transit activates the service date
 * through 36:00 so later departures reuse it. Concurrent callers with the
 * same context share one preparation.
 */
function prepareNativeCity(selection, context, publication) {
  const mode = context.mode ?? 'transit'
  const settings = {
    allowStreetTransfers: context.allowStreetTransfers !== false,
    minimumTransferBufferMinutes: Number(context.minimumTransferBufferMinutes ?? 0),
  }
  const key = JSON.stringify([selection.layout.key, mode, ...(mode === 'transit'
    ? [context.serviceDate ?? null, settings, publication?.id] : [])])
  let preparation = nativePreparations.get(key)
  if (!preparation) {
    nativePreparationStats.started += 1
    preparation = (async () => {
      const started = performance.now()
      const activate = mode === 'transit' && Boolean(context.serviceDate)
      const operation = { walk: 'street.prepare', drive: 'drive.prepare', bike: 'bike.prepare' }[mode]
      const request = operation ? { kind: 'native', operation } : activate
        ? { kind: 'native', operation: 'timetable.prepare', serviceDate: context.serviceDate,
            timeMinutes: publication ? context.departMinutes : 1439, ...settings,
            ...(publication ? { routingDataMode: 'realtime', sourceScopes: selection.sourceScopes } : {}),
            ...(selection.wheelchair ? { wheelchair: true } : {}) }
        : { kind: 'info' }
      const [trace] = await Promise.all([
        queryNativeCity(selection, request, undefined, { afterPreparation: false, publication }),
        Promise.resolve().then(prepareNativeResultRendering),
      ])
      nativePreparationStats.completed += 1
      return {
        ready: true,
        runtime: 'rust',
        mode,
        serviceDate: context.serviceDate ?? null,
        timetableActivated: activate,
        preparationMs: Number((performance.now() - started).toFixed(1)),
        cityRevision: trace?.cityRevision ?? trace?.revisionId ?? null,
      }
    })()
    nativePreparations.set(key, preparation)
    preparingLayouts.set(selection.layout.key, preparation)
    const settle = () => {
      nativePreparations.delete(key)
      if (preparingLayouts.get(selection.layout.key) === preparation) preparingLayouts.delete(selection.layout.key)
    }
    preparation.then(settle, () => { nativePreparationStats.failed += 1; settle() })
  }
  return preparation
}

function nationalRequestServiceContext(body, defaultContext = currentNationalRoutingServiceContext()) {
  const serviceDate = String(body?.serviceDate ?? '').trim() || defaultContext.serviceDate
  try {
    return {
      serviceDate,
      serviceDay: resolveServiceDay(serviceDate, body?.serviceDay),
    }
  } catch (error) {
    if (error && typeof error === 'object' && !('statusCode' in error)) {
      error.statusCode = 400
    }
    throw error
  }
}

function resolveStoreDepartNow(storePath, body) {
  if (body?.departNow === undefined || body.departNow === false) return body
  const metadata = readNationalGtfsStoreMetadata(storePath)
  // A City whose feeds keep several zones departs on its recorded clock.
  return resolveDepartNowRequest(body, metadata.timezone ? [metadata.timezone] : metadata.agencyTimezones)
}

async function runNationalRoute(projectId, body, signal) {
  body = normalizeRoutingDataRequest(body)
  if (body?.sharedLegs !== undefined && typeof body.sharedLegs !== 'boolean') {
    throw Object.assign(new Error('sharedLegs must be a boolean.'), { statusCode: 400 })
  }
  if (body?.sharedLegs && ((body.mode ?? 'transit') !== 'transit' || body.waypoints?.length)) {
    throw Object.assign(new Error('sharedLegs requires transit mode without via points.'), { statusCode: 400 })
  }
  if (Object.prototype.hasOwnProperty.call(body ?? {}, 'waypoints') && !Array.isArray(body.waypoints)) {
    throw Object.assign(new Error('Routing waypoints must be an ordered array.'), { statusCode: 400 })
  }
  if (Object.hasOwn(body ?? {}, 'routingPreference')) {
    throw Object.assign(new Error('routingPreference is not a public option; use objective'), { statusCode: 400, code: 'invalid_objective' })
  }
  if (String(body?.objective ?? 'earliest_arrival') !== 'earliest_arrival') {
    throw Object.assign(new Error('objective must be earliest_arrival'), { statusCode: 400, code: 'invalid_objective' })
  }
  // Depart-at windows list later departures; arrive-by windows earlier arrivals.
  const windowMinutes = ['walk', 'drive', 'bike'].includes(body?.mode) || (body?.timePreference === 'arrive' && body?.waypoints?.length)
    ? 0
    : integralRoutingMinute(body?.departureWindowMinutes, 'departureWindowMinutes', 0)
  if (windowMinutes > 30) {
    throw Object.assign(new Error('departureWindowMinutes must be an integral minute in [0, 30].'), { statusCode: 400, code: 'invalid_departure_window' })
  }
  // Studio asks at whole minutes; only waypoint segments use exact clocks.
  if (body.departNow !== true) {
    const arrive = body.timePreference === 'arrive'
    integralRoutingMinute(arrive ? body.arriveMinutes ?? body.departMinutes : body.departMinutes, arrive ? 'arriveMinutes' : 'departMinutes')
  }
  const project = await readProjectMetadata(projectId)
  const selection = await nativeRouteSelection(projectId, project, body)
  const serviceContext = body.departNow === true ? {} : nationalRequestServiceContext(body)
  // A scenario changes scheduled transit service.
  const planned = body.scenario && !['walk', 'drive', 'bike'].includes(body.mode)
  const studioBody = { ...body, ...serviceContext, departureWindowMinutes: windowMinutes,
    ...(planned ? { routingDataMode: 'scheduled', realtimeSnapshot: undefined } : {}) }
  const pointed = normalizeRoutingPointIdentities(selection.storePath, studioBody,
    selection.feed?.id ?? (project.feeds.length === 1 ? project.feeds[0].id : ''))
  const context = nativeStoreContext(selection.storePath, selection.streetPath)
  const request = nativeRouteRequest(pointed, { sourceScopes: selection.sourceScopes, wheelchair: selection.wheelchair,
    scenario: planned ? await nativeRouteScenario(selection, pointed) : undefined })
  let publication
  if (!planned && body.routingDataMode === 'realtime' && body.routingSnapshotId !== undefined
    && !body.realtimeSnapshot && request.mode === 'transit') {
    publication = await agency.publication(projectId, selection.storePath, body.routingSnapshotId)
    if (!publication) throw Object.assign(new Error('The displayed observation is no longer resident.'),
      { statusCode: 409, code: 'observation_unavailable' })
    request.routingDataMode = 'realtime'
  }
  // The runtime presents a plain scheduled Result itself.
  request.studio = studioPresentation(pointed, context, { wheelchair: selection.wheelchair, scenario: Boolean(planned) })
  if (testRouteBarrier && existsSync(testRouteBarrier)) {
    await fs.writeFile(`${testRouteBarrier}.reached`, '')
    while (existsSync(testRouteBarrier)) await new Promise(resolve => setTimeout(resolve, 10))
  }
  let trace
  try {
    trace = await queryNativeCity(selection, request, signal, { publication })
  } catch (error) {
    if (error instanceof NativeQueryError && /incomplete service coverage/i.test(error.message)) {
      return studioBlockedResponse(pointed, context, ['coverage_incomplete', 'Incomplete timetable coverage',
        'At least one selected GTFS source has no service on this date. Choose a date every source covers.'])
    }
    throw error
  }
  if (trace instanceof PresentedRoute) return trace
  // Depart now resolves its own service date; otherwise the requested day stays.
  if (body.departNow === true) {
    return studioRouteResponse(trace, trace.serviceDate ? { ...pointed, serviceDate: trace.serviceDate } : pointed, context)
  }
  return studioRouteResponse(onServiceDate(trace, pointed.serviceDate, context.timeZone), pointed, context)
}

/**
 * A saved Studio scenario as a public Route scenario: its replacements
 * resolved to the trips and routes they remove, and its services, with kept
 * trips hydrated from the timetable, as planned services the runtime compiles.
 */
async function nativeRouteScenario(selection, body) {
  assertCaseRouteSources(body.scenario, selection.feedIds, Boolean(selection.sourceScopes))
  const storeIdentity = await nationalRouteArtifactIdentity(selection.storePath)
  const { scenario } = compileReachScenario(hydrateScenarioRouteServices(selection.storePath, storeIdentity, body).scenario, body.serviceDate)
  return {
    id: scenario.id,
    name: scenario.name,
    excludedRouteIds: scenario.excludedRouteIds,
    excludedTripIds: scenario.excludedTripIds,
    services: scenario.services.map(plannedService),
    ...(scenario.flexZones.length ? { flexZones: scenario.flexZones } : {}),
  }
}

async function runScenarioRoadGeometry(projectId, body, signal) {
  const project = await readProjectMetadata(projectId)
  const points = Array.isArray(body?.points) ? body.points : []
  if (points.length < 2 || points.length > 256) {
    const error = new Error('Road-following route inference requires 2 to 256 ordered stops.')
    error.statusCode = 400
    throw error
  }
  const normalizedPoints = points.map((point, index) => {
    const coordinate = Array.isArray(point?.coordinate) ? point.coordinate.map(Number) : []
    if (
      coordinate.length !== 2
      || coordinate.some((value) => !Number.isFinite(value))
      || coordinate[0] < -180
      || coordinate[0] > 180
      || coordinate[1] < -85
      || coordinate[1] > 85
    ) {
      const error = new Error(`Road-following route inference stop ${index + 1} has an invalid coordinate.`)
      error.statusCode = 400
      throw error
    }
    return {
      coordinate,
      label: String(point?.label ?? `Stop ${index + 1}`).slice(0, 120),
    }
  })
  const feedId = String(body?.feedId ?? '__project__').trim() || '__project__'
  const selection = routingStoreSelection(projectId, project, feedId)
  if (!selection.storePath || !await exists(selection.storePath)) {
    const error = new Error('The selected GTFS routing store is not ready for route inference.')
    error.statusCode = 409
    throw error
  }
  const osmPath = project.osmStreetIndex?.status === 'ready' && await exists(streetStoreFile(projectId))
    ? streetStoreFile(projectId)
    : ''
  if (!osmPath) {
    const error = new Error('Import and build the OSM street index before inferring a road-following route.')
    error.statusCode = 409
    throw error
  }
  const maxStreetKm = Math.max(0.25, Math.min(1_500, Number(body?.maxStreetKm) || 50))
  const fallbackGeometry = Array.isArray(body?.fallbackGeometry)
    && body.fallbackGeometry.length >= 2
    && body.fallbackGeometry.length <= 16_384
    ? body.fallbackGeometry.map((coordinate, index) => {
        if (
          !Array.isArray(coordinate)
          || coordinate.length !== 2
          || coordinate.some((value) => !Number.isFinite(Number(value)))
          || Number(coordinate[0]) < -180
          || Number(coordinate[0]) > 180
          || Number(coordinate[1]) < -85
          || Number(coordinate[1]) > 85
        ) {
          const error = new Error(`The published fallback geometry coordinate ${index + 1} is invalid.`)
          error.statusCode = 400
          throw error
        }
        return coordinate.map(Number)
      })
    : undefined
  const fallbackSegmentRuntimeMinutes = Array.isArray(body?.fallbackSegmentRuntimeMinutes)
    ? body.fallbackSegmentRuntimeMinutes
      .slice(0, 255)
      .map((value) => Number(value))
      .map((value) => Number.isFinite(value) && value >= 0 ? value : undefined)
    : undefined
  const publishedShapeSegmentIndexes = Array.isArray(body?.publishedShapeSegmentIndexes)
    ? [...new Set(body.publishedShapeSegmentIndexes.map((value) => Number(value)))]
      .filter((value) => Number.isInteger(value) && value >= 0 && value < normalizedPoints.length - 1)
    : undefined
  const result = await nationalRouteWorkerPool.dispatch(
    selection.storePath,
    'street-route-batch',
    {
      streetStorePath: osmPath,
      mode: 'drive',
      points: normalizedPoints,
      maxStreetKm,
      ...(fallbackGeometry ? { fallbackGeometry } : {}),
      ...(fallbackSegmentRuntimeMinutes ? { fallbackSegmentRuntimeMinutes } : {}),
      ...(publishedShapeSegmentIndexes ? { publishedShapeSegmentIndexes } : {}),
    },
    signal,
  )
  return {
    ...result,
    diagnostics: {
      feedId,
      maxStreetKm,
      pointCount: normalizedPoints.length,
      publishedShapeSegmentIndexes: publishedShapeSegmentIndexes ?? [],
      osmStore: path.basename(osmPath),
    },
  }
}

function routingStoreCalendarDate(value) {
  const date = String(Math.trunc(Number(value) || 0)).padStart(8, '0')
  if (!/^(?:19|20)\d{6}$/.test(date)) return ''
  return `${date.slice(0, 4)}-${date.slice(4, 6)}-${date.slice(6, 8)}`
}

function nationalRoutingServiceCoverage(storePath) {
  const db = new DatabaseSync(storePath, { readOnly: true, timeout: readerBusyTimeoutMs })
  try {
    const tables = new Set(db.prepare(`
      SELECT name FROM sqlite_master
      WHERE type = 'table' AND name IN ('calendar', 'calendar_dates', 'metadata')
    `).all().map((row) => String(row.name)))
    if (!tables.has('calendar') || !tables.has('calendar_dates')) {
      return { schemaVersion: 'vigo.routing.service-coverage.v1', scopeCount: 0, scopes: [] }
    }
    const sourceStoresValue = tables.has('metadata')
      ? db.prepare("SELECT value FROM metadata WHERE key='sourceStores'").get()?.value
      : undefined
    let sourceStores = []
    try {
      sourceStores = sourceStoresValue ? JSON.parse(sourceStoresValue) : []
    } catch {}
    const exceptionDateIndexReady = db.prepare(`
      SELECT 1 AS ready FROM sqlite_master
      WHERE type='index' AND name='calendar_dates_date'
    `).get()?.ready === 1
    if (!Array.isArray(sourceStores) || sourceStores.length === 0) {
      const calendar = db.prepare(`
        SELECT MIN(start_date) AS start_date, MAX(end_date) AS end_date
        FROM calendar
        WHERE start_date > 19000101 AND end_date < 29991231
      `).get()
      const firstException = exceptionDateIndexReady
        ? db.prepare(`
            SELECT date FROM calendar_dates INDEXED BY calendar_dates_date
            WHERE exception_type=1 ORDER BY date LIMIT 1
          `).get()?.date
        : db.prepare('SELECT MIN(date) AS date FROM calendar_dates WHERE exception_type=1').get()?.date
      const lastException = exceptionDateIndexReady
        ? db.prepare(`
            SELECT date FROM calendar_dates INDEXED BY calendar_dates_date
            WHERE exception_type=1 ORDER BY date DESC LIMIT 1
          `).get()?.date
        : db.prepare('SELECT MAX(date) AS date FROM calendar_dates WHERE exception_type=1').get()?.date
      const startDate = routingStoreCalendarDate(Math.min(
        ...[calendar?.start_date, firstException].map(Number).filter(Number.isFinite),
      ))
      const endDate = routingStoreCalendarDate(Math.max(
        ...[calendar?.end_date, lastException].map(Number).filter(Number.isFinite),
      ))
      if (startDate && endDate && startDate <= endDate) {
        const scope = { id: '__store__', startDate, endDate }
        return {
          schemaVersion: 'vigo.routing.service-coverage.v1',
          scopeCount: 1,
          completeStartDate: startDate,
          completeEndDate: endDate,
          scopes: [scope],
        }
      }
    }
    const rows = db.prepare(`
      SELECT service_id, MIN(start_date) AS start_date, MAX(end_date) AS end_date
      FROM (
        SELECT service_id, start_date, end_date
        FROM calendar
        WHERE start_date > 19000101 AND end_date < 29991231
        UNION ALL
        SELECT service_id, date AS start_date, date AS end_date
        FROM calendar_dates
        WHERE exception_type = 1
      )
      GROUP BY service_id
    `).all()
    const scopes = new Map()
    for (const row of rows) {
      const serviceId = String(row.service_id ?? '')
      const separator = serviceId.indexOf('\u001f')
      const scopeId = separator > 0 ? serviceId.slice(0, separator) : '__store__'
      const startDate = routingStoreCalendarDate(row.start_date)
      const endDate = routingStoreCalendarDate(row.end_date)
      if (!startDate || !endDate) continue
      const current = scopes.get(scopeId)
      scopes.set(scopeId, {
        id: scopeId,
        startDate: current?.startDate && current.startDate < startDate ? current.startDate : startDate,
        endDate: current?.endDate && current.endDate > endDate ? current.endDate : endDate,
      })
    }
    const scopeRanges = [...scopes.values()].sort((left, right) => left.id.localeCompare(right.id))
    const completeStartDate = scopeRanges.reduce(
      (latest, scope) => !latest || scope.startDate > latest ? scope.startDate : latest,
      '',
    )
    const completeEndDate = scopeRanges.reduce(
      (earliest, scope) => !earliest || scope.endDate < earliest ? scope.endDate : earliest,
      '',
    )
    return {
      schemaVersion: 'vigo.routing.service-coverage.v1',
      scopeCount: scopeRanges.length,
      completeStartDate: completeStartDate && completeEndDate && completeStartDate <= completeEndDate ? completeStartDate : undefined,
      completeEndDate: completeStartDate && completeEndDate && completeStartDate <= completeEndDate ? completeEndDate : undefined,
      scopes: scopeRanges,
    }
  } finally {
    db.close()
  }
}

function routingDateOutsideCompleteCoverage(serviceCoverage, serviceDate) {
  const requested = String(serviceDate ?? '')
  return Boolean(
    requested
    && serviceCoverage.completeStartDate
    && serviceCoverage.completeEndDate
    && (requested < serviceCoverage.completeStartDate || requested > serviceCoverage.completeEndDate),
  )
}

function nationalServiceDayForDate(serviceDate) {
  return serviceDayForDate(serviceDate)
}

async function nationalBuildPreloadContext(storePath, requestedServiceDate, requestedServiceDay) {
  const defaultContext = currentNationalRoutingServiceContext()
  const serviceCoverage = await cachedNationalRoutingServiceCoverage(storePath)
  const requestedDate = String(requestedServiceDate ?? '').trim()
  const requestedDay = requestedDate
    ? resolveServiceDay(requestedDate, requestedServiceDay)
    : defaultContext.serviceDay
  const usableRequestedDate = /^\d{4}-\d{2}-\d{2}$/.test(requestedDate)
    && !routingDateOutsideCompleteCoverage(serviceCoverage, requestedDate)
  const boundedServiceDate = requestedDate > serviceCoverage.completeEndDate
    ? serviceCoverage.completeEndDate
    : serviceCoverage.completeStartDate
  const serviceDate = usableRequestedDate
    ? requestedDate
    : boundedServiceDate || defaultContext.serviceDate
  return {
    serviceDate,
    serviceDay: usableRequestedDate ? requestedDay : nationalServiceDayForDate(serviceDate),
    allowServiceDateFallback: false,
    requireCompleteServiceCoverage: true,
    requestedServiceDate: requestedDate || undefined,
  }
}

async function preloadNationalBuiltStore({
  storePath,
  streetStorePath,
  requestedServiceDate,
  requestedServiceDay,
  job,
}) {
  let context = await nationalBuildPreloadContext(
    storePath,
    requestedServiceDate,
    requestedServiceDay,
  )
  if (Number(readNationalGtfsStoreMetadata(storePath).featureInventory?.inexactFrequencyCount ?? 0) > 0) {
    // The legacy departure kernel excludes frequency templates. It cannot
    // certify a frequency-only or mixed timetable. The import has validated
    // its source tables; the native City activates these services once its
    // streets are available, using the same timetable as Route and Reach.
    await nationalRouteWorkerPool.retire(storePath, { idleOnly: true })
    return {
      serviceDate: context.serviceDate,
      serviceDay: context.serviceDay,
      requestedServiceDate: context.requestedServiceDate,
      engine: 'rust_frequency_timetable',
      nativeTimetableReady: false,
      deferred: true,
      reason: 'activate_with_native_city',
    }
  }
  for (let attempt = 0; attempt < 3; attempt += 1) {
    Object.assign(job, {
      phase: 'Preloading exact timetable kernel',
      progress: 0.997,
      detail: `${context.serviceDate} / ${context.serviceDay}`,
      preloadServiceDate: context.serviceDate,
      preloadServiceDay: context.serviceDay,
      updatedAt: now(),
    })
    await persistNationalJob(job.projectId, job)
    const prepared = await nationalRouteWorkerPool.dispatch(
      storePath,
      'prepare',
      {
        ...context,
        streetStorePath: streetStorePath || undefined,
      },
      undefined,
      (progress) => {
        Object.assign(job, {
          ...jobProgressUpdate({ ...progress, phase: progress?.phase || 'Preloading exact timetable kernel' }, job),
          progress: 0.997 + Math.max(0, Math.min(1, Number(progress?.progress ?? 0))) * 0.002,
          detail: progress?.detail ?? job.detail,
          updatedAt: now(),
        })
      },
    )
    const activeServiceKernel = prepared?.activeServiceKernel
    if (activeServiceKernel?.ready === true) {
      if (!['written', 'loaded'].includes(String(activeServiceKernel.persistenceState ?? ''))) {
        const error = new Error(`The active-service kernel was compiled but not persisted for ${context.serviceDate}.`)
        error.code = 'VIGO_ACTIVE_KERNEL_PRELOAD_NOT_PERSISTED'
        error.activeServiceKernel = activeServiceKernel
        throw error
      }
      // The import's derived files are on disk and the native City routes
      // from them; the JavaScript worker that wrote them need not stay.
      await nationalRouteWorkerPool.retire(storePath, { idleOnly: true })
      return {
        serviceDate: context.serviceDate,
        serviceDay: context.serviceDay,
        requestedServiceDate: context.requestedServiceDate,
        persistenceState: activeServiceKernel.persistenceState,
        snapshotPath: activeServiceKernel.snapshotPath,
        snapshotBytes: activeServiceKernel.snapshotBytes,
        snapshotWriteMs: activeServiceKernel.snapshotWriteMs,
        snapshotLoadMs: activeServiceKernel.snapshotLoadMs,
        compileMs: activeServiceKernel.compileMs,
        buildMs: activeServiceKernel.buildMs,
        engine: activeServiceKernel.engine,
        heuristicMode: activeServiceKernel.heuristicMode,
        nativeTimetableReady: activeServiceKernel.nativeTimetableKernel?.ready === true,
        activeSegments: activeServiceKernel.activeSegments,
      }
    }

    const nextDate = prepared?.serviceDateOptions?.find((option) => option.recommended)?.date
      ?? prepared?.serviceDateOptions?.[0]?.date
    if (
      activeServiceKernel?.reason !== 'incomplete_service_coverage'
      || !nextDate
      || nextDate === context.serviceDate
    ) {
      const error = new Error(
        `The built timetable could not preload an exact active-service kernel for ${context.serviceDate}: ${activeServiceKernel?.detail || activeServiceKernel?.reason || 'unknown reason'}.`,
      )
      error.code = 'VIGO_ACTIVE_KERNEL_PRELOAD_FAILED'
      error.activeServiceKernel = activeServiceKernel
      throw error
    }
    context = {
      ...context,
      serviceDate: nextDate,
      serviceDay: nationalServiceDayForDate(nextDate),
    }
  }
  throw new Error('The active-service kernel could not be preloaded after selecting complete feed coverage.')
}

async function prepareNationalRouting(projectId, body, signal) {
  const project = await readProjectMetadata(projectId)
  const wheelchair = studioWheelchairSelection(projectMetaDir(projectId), project, body)
  const { storePath } = wheelchair ?? await requireCaseRoutingStore(projectId, project, body)
  if (!storePath || !await exists(storePath)) {
    const error = new Error('The selected routing database is not ready.')
    error.statusCode = 409
    throw error
  }
  const departingNow = body?.departNow === true
  body = resolveStoreDepartNow(storePath, body)
  const defaultContext = currentNationalRoutingServiceContext()
  const projectStreetStorePath = wheelchair?.streetPath ?? (project.osmStreetIndex?.status === 'ready' && await exists(streetStoreFile(projectId))
    ? streetStoreFile(projectId)
    : undefined)
  const serviceCoverage = await cachedNationalRoutingServiceCoverage(storePath)
  const routingContext = {
    ...nationalRequestServiceContext(body, defaultContext),
    ...(departingNow ? { departMinutes: body.departMinutes, timePreference: 'depart', timeZone: body.timeZone } : {}),
    allowServiceDateFallback: body?.allowServiceDateFallback === true,
    requireCompleteServiceCoverage: true,
  }
  if (routingDateOutsideCompleteCoverage(serviceCoverage, body?.serviceDate)) {
    return {
      ready: true,
      queryMs: 0,
      serviceModel: 'complete-coverage-gate',
      dateOutsideCoverage: true,
      serviceCoverage,
      requestedRoutingContext: routingContext,
    }
  }
  // The native City opens and activates the date while the person picks A
  // and B; a route sent meanwhile waits for the same preparation.
  const selection = projectStreetStorePath
    ? await nativeRouteSelection(projectId, project, { ...body, mode: 'transit' }).catch(() => null)
    : null
  const publication = selection && departingNow && body.routingSnapshotId
    ? await agency.publication(projectId, selection.storePath, body.routingSnapshotId)
    : undefined
  const preparation = selection
    ? prepareNativeCity(selection, { ...routingContext, ...transferSettings(body),
        ...(body?.timePreference === 'arrive' ? { timePreference: 'arrive' } : {}) }, publication)
    : null
  preparation?.catch((error) => {
    if (!isAbortError(error)) {
      console.warn(`Unable to prepare the native City for ${projectId}:`, error instanceof Error ? error.message : error)
    }
  })
  if (signal?.aborted) throw makeAbortError()
  return {
    ready: true,
    serviceModel: 'native',
    serviceDateOptions: [],
    serviceCoverage,
    requestedRoutingContext: routingContext,
    accessPreparation: { state: preparation ? 'warming' : 'ready', background: Boolean(preparation) },
  }
}

function transferSettings(body) {
  return {
    ...(body?.allowStreetTransfers !== undefined ? { allowStreetTransfers: body.allowStreetTransfers } : {}),
    ...(body?.minimumTransferBufferMinutes !== undefined ? { minimumTransferBufferMinutes: body.minimumTransferBufferMinutes } : {}),
  }
}

async function streetWorkerStore(projectId, project) {
  const hasTimetable = project.routingStore?.status === 'ready' || project.feeds?.some(feed => feed.routingStore?.status === 'ready')
  return hasTimetable ? (await requireRoutingStore(projectId, project)).storePath : streetStoreFile(projectId)
}

// Water around a Reach origin, read once per street build and grid.
const reachWaterCache = new Map()

function readReachWater(streetPath, streetIdentity, bounds) {
  const key = JSON.stringify([streetPath, streetIdentity, bounds])
  const retained = reachWaterCache.get(key)
  if (retained) return retained
  const [west, south, east, north] = bounds
  const water = readLocalBasemap(streetPath, { west, south, east, north }, { zoom: 15, waterOnly: true })
  reachWaterCache.set(key, water)
  if (reachWaterCache.size > 8) reachWaterCache.delete(reachWaterCache.keys().next().value)
  return water
}

// Reach ranges repeat across scenarios, reruns, remixes and Compare: the
// reference surface for every variant, and a variant when it is shown again.
// Bounded by bytes so analysis does not grow the Studio Engine's memory.
const reachBaselineCache = new Map()
const reachBaselineCacheBudgetBytes = 64 * 1024 * 1024
let reachBaselineCacheBytes = 0

function reachRangeBytes(range) {
  const surface = range?.surface
  return 8 * ((surface?.values?.length ?? 0) + (surface?.fullValues?.length ?? 0)
    + (range?.distribution?.durationsSeconds?.reduce((n, row) => n + row.length, 0) ?? 0)
    + (range?.distribution?.reachableSamples?.length ?? 0)) + 640 * (range?.stops?.length ?? 0) + 65_536
}

// Identical ranges requested together (Compare's variants share one reference)
// wait for one computation instead of repeating it.
const reachRangesInFlight = new Map()

function rememberReachBaseline(key, range) {
  const bytes = reachRangeBytes(range)
  if (bytes > reachBaselineCacheBudgetBytes / 4) return
  reachBaselineCache.set(key, { range, bytes })
  reachBaselineCacheBytes += bytes
  for (const [oldest, entry] of reachBaselineCache) {
    if (reachBaselineCacheBytes <= reachBaselineCacheBudgetBytes && reachBaselineCache.size <= 10) break
    reachBaselineCache.delete(oldest)
    reachBaselineCacheBytes -= entry.bytes
  }
}

async function runReach(projectId, body, signal, onProgress, onPreliminary) {
  if (body?.wheelchair !== undefined || body?.wheelchairAccessible !== undefined) throw Object.assign(new Error('Studio wheelchair requests currently support Route. Use a prepared wheelchair City with the public CLI for Matrix or Reach.'), { statusCode: 400 })
  const project = await readProjectMetadata(projectId)
  const serviceContext = nationalRequestServiceContext(body)
  const { storePath, feed, feedId, feedIds, sourceScopes } = await requireCaseRoutingStore(projectId, project, body)
  assertCaseRouteSources(body?.scenario, feedIds, Boolean(sourceScopes))
  // A remix compares the scenario's timetables with a different baseline set.
  const baselineFeedIds = body?.baselineFeedIds === undefined || !feedIds
    ? feedIds
    : cityCaseFeedIds(project, { feedIds: body.baselineFeedIds })
  if (baselineFeedIds !== feedIds && project.feeds.length > 1) {
    const available = await routingStoreSourceScopes(storePath)
    if (baselineFeedIds.some(id => !available.includes(id))) {
      const error = new Error('The City timetable is out of date. Finish preparing its GTFS sources before comparing remixes.')
      error.statusCode = 409
      throw error
    }
  }
  const baselineScopes = baselineFeedIds === feedIds ? sourceScopes : baselineFeedIds
  const remixed = JSON.stringify(baselineScopes ?? null) !== JSON.stringify(sourceScopes ?? null)
  body = normalizeRoutingPointIdentities(storePath, body,
    feed?.id ?? (project.feeds.length === 1 ? project.feeds[0].id : ''))
  const streetPath = project.osmStreetIndex?.status === 'ready' && await exists(streetStoreFile(projectId))
    ? streetStoreFile(projectId)
    : null
  if (!streetPath) {
    const error = new Error('Reach analysis requires a ready OSM pedestrian street index.')
    error.statusCode = 409
    throw error
  }
  const [storeIdentity, streetIdentity] = await Promise.all([
    nationalRouteArtifactIdentity(storePath),
    streetPath ? nationalRouteArtifactIdentity(streetPath, 'street') : Promise.resolve(null),
  ])
  const baselineIdentity = crypto.createHash('sha256').update(JSON.stringify({
    appVersion, store: storeIdentity, street: streetIdentity, feedIds: baselineFeedIds,
  })).digest('hex')
  const hydratedBody = hydrateScenarioRouteServices(
    storePath,
    storeIdentity,
    { ...body, ...serviceContext },
  )
  const progressWindow = (stage) => {
    switch (stage) {
      case 'preliminary-surface': return [0, 0.08]
      case 'baseline-range': return [0.08, 0.52]
      case 'scenario-range': return [0.52, 0.98]
      default: return [0, 0.98]
    }
  }
  const mapReachProgress = (stage, progress) => {
    const [start, end] = progressWindow(stage)
    const ratio = Math.max(0, Math.min(1, Number(progress ?? 0)))
    return start + ratio * (end - start)
  }
  const reachSelection = { layout: nativeLayout(projectMetaDir(projectId), storePath), storePath, streetPath }
  // Each range runs in the native runtime; Studio's Reach composition only
  // compares, encodes and draws the surfaces it returns.
  const dispatchRange = async (rangeRequest, scopes) => {
    const [start] = progressWindow(rangeRequest.stage)
    onProgress?.({ phase: 'search', progress: start, detail: rangeRequest.stage === 'scenario-range'
      ? 'Searching the scenario timetable' : rangeRequest.mode === 'bike' ? 'Searching the bicycle network' : 'Searching the reference timetable' })
    const result = await queryNativeCity(reachSelection,
      nativeReachRangeRequest(rangeRequest, { sourceScopes: scopes }), signal)
    return studioReachRange(result, rangeRequest)
  }
  return computeReachResult({
    ...hydratedBody,
    feedId,
    feedIds,
    baselineIdentity,
    remixed,
  }, {
    readDisplayWater: (bounds) => readReachWater(streetPath, streetIdentity, bounds),
    runReach: async (rangeRequest) => {
      const scopes = rangeRequest.stage === 'baseline-range' ? baselineScopes : sourceScopes
      // Street-edge bundles are large; those ranges are never retained.
      if (rangeRequest.surface?.includeEdges) return dispatchRange(rangeRequest, scopes)
      const key = crypto.createHash('sha256').update(JSON.stringify({
        store: storeIdentity, street: streetIdentity, scopes: scopes ?? null, rangeRequest,
      })).digest('hex')
      const cached = reachBaselineCache.get(key)
      if (cached) {
        reachBaselineCache.delete(key)
        reachBaselineCache.set(key, cached)
        onProgress?.({ phase: 'search', progress: mapReachProgress(rangeRequest.stage, 1), detail: 'Reused a computed surface' })
        return cached.range
      }
      const pending = reachRangesInFlight.get(key)
      if (pending) {
        const shared = await pending
        onProgress?.({ phase: 'search', progress: mapReachProgress(rangeRequest.stage, 1), detail: 'Reused a computed surface' })
        return shared
      }
      const computation = dispatchRange(rangeRequest, scopes)
      reachRangesInFlight.set(key, computation)
      try {
        const range = await computation
        rememberReachBaseline(key, range)
        return range
      } finally {
        if (reachRangesInFlight.get(key) === computation) reachRangesInFlight.delete(key)
      }
    },
    buildPreliminaryStreetRaster: async (surfaceRequest) => nativeSurface(await queryNativeCity(reachSelection,
      nativePreliminaryRequest(surfaceRequest, reachPlace(hydratedBody), serviceContext.serviceDate, hydratedBody.departMinutes),
      signal)),
    onProgress,
    onPreliminary,
  })
}

/**
 * Open a project's walking or driving network in its native City. The
 * JavaScript worker writes derived street files the runtime lacks, then is
 * retired. A street-only project, with no City to open, prepares in the worker.
 */
async function prepareStudioStreets(preparation, drive) {
  const { projectId, storePath, workerStorePath, signal } = preparation
  const prepareInWorker = () => prepareStreetsInWorker(nationalRouteWorkerPool, drive)(preparation)
  if (workerStorePath === storePath) return prepareInWorker()
  const project = await readProjectMetadata(projectId)
  const selection = await nativeRouteSelection(projectId, project, { mode: drive ? 'drive' : 'walk' })
  if (!drive) {
    // The City opens with its walking network, repairing derived files first.
    await queryNativeCity(selection, { kind: 'info' }, signal)
    return
  }
  const warm = () => nativeRuntime.query(selection.layout, { kind: 'native', operation: 'drive.prepare' }, signal)
  try {
    await warm()
  } catch (error) {
    if (signal?.aborted) throw error
    // Driving writes its derived network on first use.
    await prepareInWorker()
    await nationalRouteWorkerPool.retire(workerStorePath, { idleOnly: true })
    await warm()
  }
}

async function prepareProjectStreets(projectId, project, retry = false, prepareDrive = false) {
  const storePath = streetStoreFile(projectId)
  const stats = await fs.stat(storePath)
  return streetPreparationManager.start({
    projectId, storePath, workerStorePath: await streetWorkerStore(projectId, project), retry, prepareDrive,
    identity: `${project.osmStreetIndex?.sourceFingerprint ?? ''}:${project.osmStreetIndex?.builtAt ?? ''}:${stats.size}:${stats.mtimeMs}`,
    label: project.osmStreetIndex?.fileName || 'OpenStreetMap',
  })
}

async function setStreetResidency(projectId, body) {
  const project = await readProjectMetadata(projectId)
  const storePath = await streetWorkerStore(projectId, project)
  const layout = nativeLayout(projectMetaDir(projectId), storePath)
  if (body?.resident !== true) return { residency: nativeRuntime.setResidency(layout, false, body?.leaseId), job: null }
  if (project.osmStreetIndex?.status !== 'ready' || nationalImportProjects.get(projectId)?.has('osm')) {
    const error = new Error('The OSM street import must finish before walking and driving can be prepared.')
    error.statusCode = 409
    throw error
  }
  const residency = nativeRuntime.setResidency(layout, true, body?.leaseId)
  return { residency, job: await prepareProjectStreets(projectId, project, body?.retry === true, body?.prepareDrive === true) }
}

async function setRoutingResidency(projectId, body) {
  const project = await readProjectMetadata(projectId)
  // Releasing a lease must not require the old profile to remain valid: a
  // rebuild or source change can invalidate it while preparation is in flight.
  if (body?.resident !== true && body?.wheelchair === true) {
    return nativeRuntime.setResidency(nativeLayout(path.join(projectMetaDir(projectId), 'wheelchair')), false, body?.leaseId)
  }
  const feedId = String(body?.feedId ?? '')
  const wheelchair = studioWheelchairSelection(projectMetaDir(projectId), project, body)
  const { storePath } = wheelchair ?? await requireRoutingStore(projectId, project, feedId)
  if (body?.resident === true) body = resolveStoreDepartNow(storePath, body)
  // Lease the same profile that answers the query, never the ordinary City
  // on behalf of a wheelchair request.
  const layout = wheelchair
    ? nativeLayout(path.dirname(path.dirname(wheelchair.storePath)))
    : nativeLayout(projectMetaDir(projectId), storePath)
  const residency = nativeRuntime.setResidency(layout, body?.resident === true, body?.leaseId)
  let reachPreparation = null
  if (body?.resident === true && (['walk', 'drive', 'bike'].includes(body?.mode) || String(body?.serviceDate ?? '').trim())) {
    const selection = await nativeRouteSelection(projectId, project, body).catch(() => null)
    if (selection) {
      try {
        reachPreparation = await prepareNativeCity(selection, { ...nationalRequestServiceContext(body), ...transferSettings(body), mode: body?.mode ?? 'transit',
          ...(body?.timePreference === 'arrive' ? { timePreference: 'arrive' } : {}) })
      } catch (error) {
        reachPreparation = {
          ready: false,
          reason: error instanceof Error ? error.message : String(error),
        }
      }
    }
  }
  return {
    ...residency,
    reachPreparation,
    ...(body?.resident === true
      ? { serviceCoverage: await cachedNationalRoutingServiceCoverage(storePath) }
      : {}),
  }
}

// A job reports its failure's message; the stack stays in the server log.
function jobFailure(error) {
  if (!(error instanceof Error)) {
    console.error(error)
    return 'The job failed unexpectedly.'
  }
  if (error.stack) console.error(error.stack)
  return error.message
}

function sendJson(response, statusCode, value) {
  if (response.destroyed || response.writableEnded) return false
  return sendJsonText(response, statusCode, JSON.stringify(value))
}

/** JSON already serialized, such as a Route body the runtime presented. */
function sendJsonText(response, statusCode, serialized) {
  if (response.destroyed || response.writableEnded) return false
  response.writeHead(statusCode, {
    'Content-Type': 'application/json; charset=utf-8',
  })
  response.end(serialized)
  return true
}

function routingStatusForError(error) {
  const code = String(error?.code ?? error?.errorCode ?? '')
  if (code.includes('cancel')) return 'cancelled'
  if (code.includes('stale') || code.includes('artifact') || code === 'VIGO_NATIVE_STREET_CCH_REQUIRED') return 'stale'
  if (code.includes('unsupported')) return 'unsupported'
  return 'error'
}

function apiErrorPayload(error) {
  const message = error instanceof Error ? error.message : 'Unexpected server error'
  const code = String(error?.code ?? error?.errorCode ?? '') || undefined
  const routingStatus = routingStatusForError(error)
  return {
    error: message,
    status: routingStatus,
    routing: {
      schemaVersion: routingStatusSchemaVersion,
      status: routingStatus,
      ...(code ? { code } : {}),
      retryable: routingStatus === 'stale' || routingStatus === 'error',
      ...(routingStatus === 'stale'
        ? { remediation: 'Rebuild the affected OSM/GTFS preparation artifact, then retry routing.' }
        : {}),
    },
  }
}

async function withRequestAbort(request, response, action) {
  const controller = new AbortController()
  const abort = () => controller.abort()
  const close = () => {
    if (!response.writableEnded) controller.abort()
  }
  request.once('aborted', abort)
  response.once('close', close)
  try {
    return await action(controller.signal)
  } finally {
    request.removeListener('aborted', abort)
    response.removeListener('close', close)
  }
}

async function readBody(request) {
  const declaredBytes = Number(request.headers['content-length'] ?? 0)
  if (declaredBytes > maxJsonBodyBytes) {
    const error = new Error(`JSON request body exceeds the ${Math.round(maxJsonBodyBytes / 1_000_000)} MB limit.`)
    error.statusCode = 413
    throw error
  }
  const chunks = []
  let byteLength = 0

  for await (const chunk of request) {
    const buffer = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
    chunks.push(buffer)
    byteLength += buffer.byteLength
    if (byteLength > maxJsonBodyBytes) {
      const limitMb = Math.round(maxJsonBodyBytes / 1_000_000)
      const error = new Error(`JSON request body exceeds the ${limitMb} MB limit.`)
      error.statusCode = 413
      throw error
    }
  }

  if (!byteLength) return {}

  try {
    return JSON.parse(Buffer.concat(chunks, byteLength).toString('utf8'))
  } catch {
    const error = new Error('Request body must be valid JSON.')
    error.statusCode = 400
    throw error
  }
}

function requestPathname(request) {
  try {
    return new URL(request.url ?? '/', `http://${request.headers.host ?? '127.0.0.1'}`).pathname
  } catch {
    return '/'
  }
}

async function fileExists(filePath) {
  try {
    await fs.access(filePath)
    return true
  } catch {
    return false
  }
}

function safeDecodePathname(pathname) {
  try {
    return decodeURIComponent(pathname)
  } catch {
    return ''
  }
}

function safeStaticPath(pathname) {
  if (!staticRoot) return null
  const normalized = path.normalize(pathname.replace(/^\/+/, ''))
  const resolvedPath = path.resolve(staticRoot, normalized || 'index.html')
  const relativePath = path.relative(staticRoot, resolvedPath)

  if (relativePath.startsWith('..') || path.isAbsolute(relativePath)) return null
  return resolvedPath
}

async function resolveStaticAsset(pathname) {
  const requestedPath = safeDecodePathname(pathname)
  if (!requestedPath) return null

  const directPath = safeStaticPath(requestedPath)
  if (directPath && await fileExists(directPath) && (await fs.stat(directPath)).isFile()) {
    return directPath
  }

  const indexPath = safeStaticPath('/index.html')
  if (indexPath && await fileExists(indexPath)) return indexPath
  return null
}

function contentTypeFor(assetPath) {
  const extension = path.extname(assetPath).toLowerCase()
  const mimeTypes = {
    '.css': 'text/css; charset=utf-8',
    '.gif': 'image/gif',
    '.html': 'text/html; charset=utf-8',
    '.ico': 'image/x-icon',
    '.jpg': 'image/jpeg',
    '.jpeg': 'image/jpeg',
    '.js': 'text/javascript; charset=utf-8',
    '.json': 'application/json; charset=utf-8',
    '.map': 'application/json; charset=utf-8',
    '.png': 'image/png',
    '.svg': 'image/svg+xml; charset=utf-8',
    '.txt': 'text/plain; charset=utf-8',
    '.webp': 'image/webp',
    '.woff': 'font/woff',
    '.woff2': 'font/woff2',
  }

  return mimeTypes[extension] ?? 'application/octet-stream'
}

async function serveStaticAsset(request, response) {
  if (!staticRoot) {
    sendJson(response, 404, { error: 'Not found' })
    return
  }

  if (request.method !== 'GET' && request.method !== 'HEAD') {
    response.writeHead(405, { Allow: 'GET, HEAD' })
    response.end()
    return
  }

  const assetPath = await resolveStaticAsset(requestPathname(request))
  if (!assetPath) {
    response.writeHead(404, { 'Content-Type': 'text/plain; charset=utf-8' })
    response.end('Not found')
    return
  }

  const assetStats = await fs.stat(assetPath)
  response.writeHead(200, {
    // Local builds keep stable names such as assets/app.js and assets/index.css.
    // Revalidate them on reload so a rebuilt UI cannot retain an older bundle.
    'Cache-Control': 'no-cache',
    'Content-Length': String(assetStats.size),
    'Content-Type': contentTypeFor(assetPath),
  })

  if (request.method === 'HEAD') {
    response.end()
    return
  }

  createReadStream(assetPath).pipe(response)
}

async function route(request, response) {
  const access = localRequestAccess(request, { staticRoot })
  if (!access.allowed) {
    sendJson(response, 403, { error: access.error })
    return true
  }
  applyLocalCors(response, access.origin)

  const url = new URL(request.url ?? '/', `http://${request.headers.host ?? '127.0.0.1'}`)
  const { pathname } = url

  if (request.method === 'OPTIONS') {
    response.writeHead(204, {
      'Access-Control-Allow-Headers': 'content-type',
      'Access-Control-Allow-Methods': 'GET,POST,PATCH,DELETE,OPTIONS',
      'Access-Control-Max-Age': '600',
    })
    response.end()
    return true
  }

  if (!pathname.startsWith('/api/')) return false

  // Startup housekeeping must not block the City library or routing requests.
  // Mutations wait so cleanup cannot delete a newly uploaded source or race
  // a storage-root change, import retry, or City deletion.
  const routingRequest = request.method === 'POST'
    && /^\/api\/projects\/[^/]+\/(national-route|national-ready|reach|scenario-road-geometry|routing-residency|street-residency)$/.test(pathname)
  if (!routingRequest && !['GET', 'HEAD', 'OPTIONS'].includes(request.method)) await storageMaintenance

  if (request.method === 'GET' && pathname === '/api/health') {
    await storageInitialization
    const config = await configStatus()
    sendJson(response, 200, {
      ok: true,
      app: 'VIGO',
      version: appVersion,
      storageRoot,
      config,
      offline: config.offline,
      projectSchemaVersion,
      artifactSchemaVersion,
      routingRuntime: nationalRouteWorkerPool.snapshot(),
      nativeRuntime: nativeRuntime.snapshot(),
      nativePreparation: { ...nativePreparationStats, pending: nativePreparations.size },
    })
    return true
  }

  if (request.method === 'GET' && pathname === '/api/config') {
    sendJson(response, 200, { config: await configStatus() })
    return true
  }

  if (request.method === 'GET' && pathname === '/api/storage') {
    assertStorageAccess()
    const volume = await fs.statfs(storageRoot)
    sendJson(response, 200, {
      capacityBytes: volume.blocks * volume.bsize,
      availableBytes: volume.bavail * volume.bsize,
    })
    return true
  }

  if (request.method === 'PATCH' && pathname === '/api/config') {
    sendJson(response, 200, { config: await updateRuntimeConfig(await readBody(request)) })
    return true
  }

  if (request.method === 'GET' && pathname === '/api/projects') {
    sendJson(response, 200, { projects: await listProjects() })
    return true
  }

  if (request.method === 'POST' && pathname === '/api/projects') {
    sendJson(response, 201, { project: await createProject(await readBody(request)) })
    return true
  }

  if (request.method === 'POST' && pathname === '/api/realtime/inspect') {
    const body = await readBody(request)
    const { projectId, ...feedRequest } = body
    const snapshot = projectId ? await agency.connect(projectId, feedRequest) : await inspectRealtimeFeed(feedRequest)
    const routingSnapshotId = projectId ? agency.routingObservation(projectId, snapshot) : undefined
    sendJson(response, 200, { snapshot: routingSnapshotId ? { ...snapshot, routingSnapshotId } : snapshot })
    return true
  }

  // Offline basemap as vector tiles rendered by the Rust kernel. A revision
  // query (the street index build time) makes each tile immutable.
  const basemapTileMatch = pathname.match(/^\/api\/projects\/([^/]+)\/basemap-tiles\/(\d{1,2})\/(\d{1,7})\/(\d{1,7})\.mvt$/)
  if (request.method === 'GET' && basemapTileMatch) {
    const projectId = decodeURIComponent(basemapTileMatch[1])
    const [z, x, y] = basemapTileMatch.slice(2).map(Number)
    if (cityMaintenance.has(projectId) || nationalImportProjects.get(projectId)?.has('osm')) {
      const error = new Error('Street data is being replaced. The local map returns when the import finishes.')
      error.statusCode = 409
      throw error
    }
    const project = await readProjectMetadata(projectId)
    const storePath = streetStoreFile(projectId)
    if (project.osmStreetIndex?.status !== 'ready' || !await exists(storePath)) {
      const error = new Error('This City has no ready OSM street index. Import an .osm.pbf file first.')
      error.statusCode = 409
      throw error
    }
    if (z > 22 || x >= 2 ** z || y >= 2 ** z) {
      const error = new Error('Tile coordinates are outside the Web Mercator pyramid.')
      error.statusCode = 400
      throw error
    }
    const tile = await renderNativeLocalBasemapTile(storePath, z, x, y)
    const cacheControl = url.searchParams.get('v') ? 'private, max-age=31536000, immutable' : 'no-cache'
    if (!tile.length) {
      response.writeHead(204, { 'Cache-Control': cacheControl })
      response.end()
      return true
    }
    response.writeHead(200, { 'Content-Type': 'application/vnd.mapbox-vector-tile', 'Content-Length': tile.length, 'Cache-Control': cacheControl })
    response.end(tile)
    return true
  }

  // Transit routes and stops as vector tiles rendered by the Rust kernel. The
  // scope is the whole City or one feed; a revision query makes tiles immutable.
  const networkTileMatch = pathname.match(/^\/api\/projects\/([^/]+)\/network-tiles\/(\d{1,2})\/(\d{1,7})\/(\d{1,7})\.mvt$/)
  if (request.method === 'GET' && networkTileMatch) {
    const projectId = decodeURIComponent(networkTileMatch[1])
    const [z, x, y] = networkTileMatch.slice(2).map(Number)
    if (cityMaintenance.has(projectId)) {
      const error = new Error('This City is temporarily unavailable while cleanup finishes.')
      error.statusCode = 409
      throw error
    }
    if (z > 22 || x >= 2 ** z || y >= 2 ** z) {
      const error = new Error('Tile coordinates are outside the Web Mercator pyramid.')
      error.statusCode = 400
      throw error
    }
    const revision = url.searchParams.get('v') || ''
    const scope = url.searchParams.get('scope') || bundleNetworkScope
    const tile = await transitNetworkTiles.tile(projectId, scope, revision, z, x, y)
    const cacheControl = tile.current ? 'private, max-age=31536000, immutable' : 'no-cache'
    if (!tile.bytes.length) {
      response.writeHead(204, { 'Cache-Control': cacheControl })
      response.end()
      return true
    }
    response.writeHead(200, { 'Content-Type': 'application/vnd.mapbox-vector-tile', 'Content-Length': tile.bytes.length, 'Cache-Control': cacheControl })
    response.end(tile.bytes)
    return true
  }

  const projectMatch = pathname.match(/^\/api\/projects\/([^/]+)(?:\/([^/]+))?$/)
  if (projectMatch) {
    const projectId = decodeURIComponent(projectMatch[1])
    const action = projectMatch[2]

    if (cityMaintenance.has(projectId)) {
      const error = new Error('This City is temporarily unavailable while cleanup finishes.')
      error.statusCode = 409
      throw error
    }
    if (routingRequest && nationalImportProjects.get(projectId)?.has('osm')) {
      const error = new Error('Street data is being replaced. Retry routing when the import finishes.')
      error.statusCode = 409
      throw error
    }

    if (request.method === 'GET' && !action) {
      // The Studio opens a City from its catalog and draws the network from
      // network-tiles; the full preview remains the default for other clients.
      const detail = url.searchParams.get('detail')
      const project = detail === 'metadata'
        ? await readProjectMetadata(projectId)
        : detail === 'catalog'
          ? transitNetworkCatalog(await readProject(projectId))
          : await readProject(projectId)
      sendJson(response, 200, { project })
      return true
    }

    if (request.method === 'GET' && action === 'signature') {
      const project = await readProjectMetadata(projectId)
      const revision = projectSignatureRevision(project)
      const entry = networkSignatureCache.get(projectId)
      if (entry?.revision === revision) await entry.pending
      const saved = entry?.revision === revision ? entry
        : await readJson(path.join(projectMetaDir(projectId), 'network-signature.json')).catch(() => null)
      const svg = saved?.revision === revision ? saved.svg : null
      if (!svg) {
        response.writeHead(204, { 'Cache-Control': 'no-store' })
        response.end()
        return true
      }
      response.writeHead(200, {
        'Content-Type': 'image/svg+xml; charset=utf-8',
        'Content-Security-Policy': "default-src 'none'",
        'Cache-Control': 'private, max-age=31536000, immutable',
      })
      response.end(svg)
      return true
    }

    if (request.method === 'PATCH' && !action) {
      sendJson(response, 200, { project: await updateProject(projectId, await readBody(request)) })
      return true
    }

    if (request.method === 'DELETE' && !action) {
      sendJson(response, 200, { ok: true, projects: await deleteProject(projectId) })
      return true
    }

    if (action === 'agency') {
      if (request.method === 'GET') sendJson(response, 200, await agency.state(projectId, { routeId: url.searchParams.get('routeId') || '', stopId: url.searchParams.get('stopId') || '', eventType: url.searchParams.get('eventType') || '' }))
      else if (request.method === 'POST') sendJson(response, 200, await agency.handle(projectId, await readBody(request)))
      else sendJson(response, 405, { error: 'Method not allowed.' })
      return true
    }

    if (request.method === 'GET' && action === 'city-data') {
      sendJson(response, 200, { data: await inspectCityData(projectId) })
      return true
    }

    if (request.method === 'POST' && action === 'vtfs-return') {
      const project = await readProjectMetadata(projectId)
      const input = await readBody(request)
      if (input?.schema !== 'vtfs.vigo.return.v1' || input.city?.id !== project.id || !input.group?.id
        || !Array.isArray(input.scenario?.interventions) || input.scenario.interventions.length > 16) {
        sendJson(response, 400, { error: 'Choose a VTFS scenario returned to this City.' })
        return true
      }
      const validated = normalizeScenarioLibrary({ groups: [input.group], scenarios: [{
        ...input.scenario, groupId: input.group.id, changes: input.scenario.interventions }] })
      const group = validated.groups[0]
      if (group.feedIds.some(id => !project.feeds.some(feed => feed.id === id))) {
        sendJson(response, 409, { error: 'A timetable from the original scenario is missing in this City.' })
        return true
      }
      const scenario = validated.scenarios[0]
      sendJson(response, 200, { group, scenario: { id: makeId('scenario'), name: (scenario.name.slice(0, 73) + ' · VTFS'),
        interventions: scenario.changes.map(change => ({ ...change, id: makeId('change') })) } })
      return true
    }

    if (request.method === 'GET' && action === 'vtfs-timetable') {
      const project = await readProjectMetadata(projectId)
      const feed = project.feeds.find(entry => entry.id === url.searchParams.get('feedId'))
      await sendTimetableSource(response, feed, await readJsonRecords(path.join(projectMetaDir(projectId), 'jobs')))
      return true
    }

    if (action === 'scenarios') {
      await readProjectMetadata(projectId)
      if (request.method === 'GET') {
        sendJson(response, 200, await readScenarioLibrary(projectMetaDir(projectId)))
      } else if (request.method === 'PUT') {
        const body = await readBody(request)
        try {
          sendJson(response, 200, await writeScenarioLibrary(projectMetaDir(projectId), body?.library, body?.baseRevision, writeJsonAtomic))
        } catch (error) {
          if (error?.statusCode !== 409) throw error
          sendJson(response, 409, { error: error.message, library: error.library, revision: error.revision })
        }
      } else sendJson(response, 405, { error: 'Method not allowed.' })
      return true
    }

    if (request.method === 'POST' && action === 'address-search') {
      const project = await readProjectMetadata(projectId)
      const body = await readBody(request)
      // Typing a place contacts a geocoder only once online maps are chosen.
      sendJson(response, 200, await searchStudioAddresses(body.query, {
        streetPath: project.osmStreetIndex?.status === 'ready' ? streetStoreFile(projectId) : null,
        routingPaths: projectNationalRoutingStorePaths(projectId, project),
        remote: !['offline', 'none'].includes(runtimeConfig.basemap),
      }))
      return true
    }

    if (request.method === 'GET' && action === 'place') {
      sendJson(response, 200, await describeProjectPlaces(projectId, url))
      return true
    }

    if (request.method === 'GET' && action === 'local-basemap') {
      sendJson(response, 200, await readProjectBasemap(projectId, url))
      return true
    }

    if (request.method === 'POST' && action === 'city-data') {
      sendJson(response, 200, await resetCityData(projectId, await readBody(request)))
      return true
    }

    if (request.method === 'DELETE' && action === 'city-source') {
      sendJson(response, 200, await removeCitySource(projectId, await readBody(request)))
      return true
    }

    if (request.method === 'POST' && action === 'national-gtfs-import') {
      sendJson(response, 202, { job: await startNationalGtfsImport(projectId, await readBody(request)) })
      return true
    }

    if (request.method === 'POST' && action === 'national-routing-merge') {
      sendJson(response, 202, { job: await startNationalGtfsMerge(projectId, await readBody(request)) })
      return true
    }

    if (request.method === 'POST' && action === 'national-gtfs-upload') {
      const staged = await stageUploadedProjectFile(projectId, request, { kind: 'gtfs', extensions: ['.zip'] })
      try {
        sendJson(response, 202, { job: await startNationalGtfsImport(projectId, staged) })
      } catch (error) {
        await fs.rm(staged.sourcePath, { force: true }).catch(() => {})
        throw error
      }
      return true
    }

    if (request.method === 'GET' && action === 'national-gtfs-job') {
      sendJson(response, 200, { job: await readNationalImportJob(projectId, url.searchParams.get('jobId') || '') })
      return true
    }

    if (request.method === 'POST' && action === 'national-job-cancel') {
      const body = await readBody(request)
      sendJson(response, 200, { job: await cancelNationalImportJob(projectId, String(body?.jobId || '')) })
      return true
    }

    if (request.method === 'POST' && action === 'national-job-retry') {
      const body = await readBody(request)
      sendJson(response, 202, { job: await retryNationalImportJob(projectId, String(body?.jobId || '')) })
      return true
    }

    if (request.method === 'POST' && action === 'gtfs-route-analysis') {
      const body = await readBody(request)
      await withRequestAbort(request, response, async signal => {
        if (Array.isArray(body?.routeIds)) sendJsonText(response, 200, await analyzeGtfsRoutes(projectId, body, signal))
        else sendJson(response, 200, await analyzeGtfsRoute(projectId, body, signal))
      })
      return true
    }

    if (request.method === 'POST' && action === 'national-osm-import') {
      sendJson(response, 202, { job: await startNationalOsmImport(projectId, await readBody(request)) })
      return true
    }

    if (request.method === 'POST' && action === 'national-osm-upload') {
      const staged = await stageUploadedProjectFile(projectId, request, { kind: 'osm', extensions: ['.osm.pbf', '.pbf'] })
      try {
        sendJson(response, 202, { job: await startNationalOsmImport(projectId, staged) })
      } catch (error) {
        await fs.rm(staged.sourcePath, { force: true }).catch(() => {})
        throw error
      }
      return true
    }

    if (request.method === 'POST' && action === 'national-route') {
      await withRequestAbort(request, response, async (signal) => {
        const body = await readBody(request)
        const result = await runNationalRoute(projectId, body, signal)
        if (signal.aborted) throw makeAbortError()
        if (result instanceof PresentedRoute) {
          sendJsonText(response, 200, presentedStudioBody(result))
          return
        }
        const decorate = plan => decorateRoutingPlan(body.wheelchair
          ? { ...plan, diagnostics: { ...plan.diagnostics, accessibility: studioWheelchairAccessibility(projectMetaDir(projectId)) } } : plan)
        sendJson(response, 200, { ...result, choices: result.choices.map(decorate) })
      })
      return true
    }

    if (request.method === 'POST' && action === 'scenario-road-geometry') {
      await withRequestAbort(request, response, async (signal) => {
        const body = await readBody(request)
        const geometry = await runScenarioRoadGeometry(projectId, body, signal)
        if (signal.aborted) throw makeAbortError()
        sendJson(response, 200, { geometry })
      })
      return true
    }

    if (request.method === 'POST' && action === 'wheelchair-availability') {
      const body = await readBody(request)
      const project = await readProjectMetadata(projectId)
      const directory = projectMetaDir(projectId)
      const availability = studioWheelchairAvailability(directory, project, body)
      if (!availability.available) {
        try { await wheelchairBuildSources(directory, project, body); availability.canPrepare = true }
        catch (error) { availability.reason = error.message }
        const job = await prepareDefaultWheelchair(projectId).catch(() => null)
        if (job) availability.preparing = job.id
      }
      sendJson(response, 200, availability)
      return true
    }

    if (request.method === 'POST' && action === 'wheelchair-prepare') {
      sendJson(response, 202, { job: await startWheelchairPreparation(projectId, await readBody(request)) })
      return true
    }

    if (request.method === 'POST' && action === 'national-ready') {
      await withRequestAbort(request, response, async (signal) => {
        const body = await readBody(request)
        const routing = await prepareNationalRouting(projectId, body, signal)
        if (signal.aborted) throw makeAbortError()
        sendJson(response, 200, { routing })
      })
      return true
    }

    if (request.method === 'POST' && action === 'reach') {
      await withRequestAbort(request, response, async (signal) => {
        const body = await readBody(request)
        const streamsProgress = String(request.headers.accept ?? '').includes('application/x-ndjson')
        const shape = body?.payload === 'compact' ? compactReachResult : (result) => result
        if (!streamsProgress) {
          const result = shape(await runReach(projectId, body, signal))
          if (signal.aborted) throw makeAbortError()
          sendJson(response, 200, { result })
          return
        }
        response.writeHead(200, {
          'Content-Type': 'application/x-ndjson; charset=utf-8',
          'Cache-Control': 'no-store',
          'X-Accel-Buffering': 'no',
        })
        let latestProgress = 0
        const write = (value) => {
          if (!signal.aborted && !response.destroyed && !response.writableEnded) {
            response.write(`${JSON.stringify(value)}\n`)
          }
        }
        try {
          const result = await runReach(
            projectId,
            body,
            signal,
            (progress) => {
              latestProgress = Math.max(latestProgress, Math.min(1, Number(progress?.progress ?? latestProgress)))
              write({
                type: 'progress',
                progress: {
                  phase: String(progress?.phase ?? 'preparation'),
                  progress: latestProgress,
                  detail: String(progress?.detail ?? ''),
                  work: progress?.work,
                },
              })
            },
            (preliminary) => write({ type: 'preliminary', result: preliminary }),
          )
          if (signal.aborted) return
          write({ type: 'complete', result: shape(result) })
          response.end()
        } catch (error) {
          if (signal.aborted || isAbortError(error)) {
            if (!response.writableEnded) response.end()
            return
          }
          write({
            type: 'error',
            error: error instanceof Error ? error.message : 'Analysis failed.',
          })
          response.end()
        }
      })
      return true
    }

    if (request.method === 'POST' && action === 'routing-residency') {
      sendJson(response, 200, {
        residency: await setRoutingResidency(projectId, await readBody(request)),
      })
      return true
    }

    if (request.method === 'POST' && action === 'street-residency') {
      sendJson(response, 200, await setStreetResidency(projectId, await readBody(request)))
      return true
    }
  }

  sendJson(response, 404, { error: 'Not found' })
  return true
}

const agency = createAgencyService({
  async context(projectId) {
    const project = await readProjectMetadata(projectId)
    const { storePath } = await requireRoutingStore(projectId, project)
    if (cityMaintenance.has(projectId)) throw Object.assign(new Error('City data is being updated. Please retry.'), { statusCode: 409 })
    return { storePath, cityName: project.name, agencyDirectory: path.join(path.dirname(storePath), '..', 'agency'), feedIds: project.feeds.filter(feed => feed.routingStore?.status === 'ready').map(feed => feed.id) }
  },
  inspectRealtime: inspectRealtimeFeed,
})

const server = http.createServer((request, response) => {
  libraryScope.run({ generation: libraryGeneration }, () => route(request, response)).then((handled) => {
    if (!handled) return serveStaticAsset(request, response)
  }).catch((error) => {
    if (isAbortError(error) || response.destroyed || response.writableEnded) return
    const statusCode = Number(error.statusCode ?? 500)
    sendJson(response, statusCode, apiErrorPayload(error))
  })
})

class InMemoryHttpAgent extends http.Agent {
  constructor(targetServer) {
    super({ keepAlive: false })
    this.targetServer = targetServer
  }

  createConnection(_options, callback) {
    const clientToServer = new PassThrough()
    const serverToClient = new PassThrough()
    const clientSocket = Duplex.from({
      readable: serverToClient,
      writable: clientToServer,
    })
    const serverSocket = Duplex.from({
      readable: clientToServer,
      writable: serverToClient,
    })
    Object.defineProperties(serverSocket, {
      localAddress: { value: '127.0.0.1' },
      remoteAddress: { value: '127.0.0.1' },
    })
    this.targetServer.emit('connection', serverSocket)
    callback(null, clientSocket)
    return clientSocket
  }
}

function inMemoryParentChannel() {
  const utilityPort = process.parentPort
  if (utilityPort && typeof utilityPort.postMessage === 'function') {
    return {
      binary: true,
      onMessage(listener) {
        utilityPort.on('message', (event) => listener(event?.data))
      },
      send(message) {
        utilityPort.postMessage(message)
      },
    }
  }

  if (typeof process.send === 'function') {
    return {
      binary: false,
      onDisconnect(listener) {
        process.once('disconnect', listener)
      },
      onMessage(listener) {
        process.on('message', listener)
      },
      send(message) {
        process.send?.(message)
      },
    }
  }

  throw new Error('The in-memory HTTP transport requires a parent message channel.')
}

function startInMemoryHttpTransport() {
  const parent = inMemoryParentChannel()
  const agent = new InMemoryHttpAgent(server)
  const requests = new Map()
  parent.onMessage((message) => {
    const id = String(message?.id ?? '')
    if (message?.type === 'vigo-api-cancel') {
      requests.get(id)?.destroy(makeAbortError())
      return
    }
    if (message?.type !== 'vigo-api-request' || !id) return
    const body = message.bodyBytes instanceof Uint8Array
      ? Buffer.from(message.bodyBytes)
      : typeof message.bodyBase64 === 'string'
      ? Buffer.from(message.bodyBase64, 'base64')
      : typeof message.body === 'string'
        ? message.body
        : message.body === undefined ? '' : JSON.stringify(message.body)
    const headers = {
      ...message.headers,
      Host: '127.0.0.1',
      ...(body ? { 'Content-Length': String(Buffer.byteLength(body)) } : {}),
    }
    const startedAt = performance.now()
    let settled = false
    const sendResponse = (payload) => {
      if (settled) return
      settled = true
      requests.delete(id)
      parent.send({
        type: 'vigo-api-response',
        id,
        latencyMs: performance.now() - startedAt,
        ...payload,
      })
    }
    const request = http.request({
      host: '127.0.0.1',
      path: String(message.path || '/'),
      method: String(message.method || 'GET'),
      headers,
      agent,
    }, (response) => {
      const chunks = []
      response.on('data', (chunk) => chunks.push(Buffer.from(chunk)))
      response.on('end', () => {
        const responseBody = Buffer.concat(chunks)
        sendResponse({
          status: Number(response.statusCode || 0),
          headers: response.headers,
          ...(parent.binary
            ? { bodyBytes: responseBody }
            : { bodyBase64: responseBody.toString('base64') }),
        })
      })
    })
    requests.set(id, request)
    request.on('error', (error) => {
      sendResponse({
        status: 0,
        headers: {},
        body: '',
        error: error instanceof Error ? error.message : String(error),
      })
    })
    if (body) request.write(body)
    request.end()
  })
  parent.onDisconnect?.(() => {
    for (const request of requests.values()) request.destroy(makeAbortError())
    requests.clear()
    agent.destroy()
  })
  parent.send({
    type: 'vigo-api-ready',
    transport: 'memory-http',
    storageRoot,
  })
}

await loadRuntimeConfig()

if (!['tcp', 'memory'].includes(apiTransport)) {
  throw new Error(`Unsupported VIGO API transport "${apiTransport}".`)
}
assertLocalBindHost({ host, transport: apiTransport, unsafeNonLoopback })

const storageInitialization = storageAccessRequired ? Promise.resolve() : ensureStorage().catch(() => {})
let storageMaintenance = storageInitialization.then(() => storageAccessRequired ? undefined : removeAbandonedStaging()).catch((error) => {
  console.warn(`VIGO staging cleanup skipped: ${error instanceof Error ? error.message : String(error)}`)
})

if (apiTransport === 'memory') {
  process.title = 'VIGO'
  startInMemoryHttpTransport()
} else {
  server.listen(port, host, () => {
    const address = server.address()
    const resolvedPort = typeof address === 'object' && address ? address.port : port
    const url = `http://${host}:${resolvedPort}/`
    process.title = 'VIGO'
    if (staticRoot) console.log(`VIGO_READY ${url}`)
    console.log(`VIGO API listening on ${url}`)
    console.log(`Project storage: ${storageRoot}`)
    console.log(`VIGO config: ${configFile}`)
  })
}
