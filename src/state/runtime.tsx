import { wheelchairSelectionKey } from './route'
import { publicRouting } from '../app/publicRouting'
import { startTransition, useEffect, useLayoutEffect, useMemo, useRef } from 'react'
import { apiJson } from '../app/api'
import { subscribeDesktopCommands, syncDesktopChromeState } from '../app/desktopBridge'
import { mergeGtfsRouteAnalysis, routeHasCompleteGtfsAnalysis } from '../app/gtfsAnalysis'
import { rememberRoute } from '../app/navigationMemory'
import type { NetworkScheduleResult } from '../app/networkScheduleCollection'
import { findNetworkRoute, findNetworkStop } from '../app/networkSelection'
import { startPolling } from '../app/polling'
import type { PreparationTask } from '../app/preparation'
import { bundleFeedId, emptyCityId, needsProjectDetail } from '../app/projectState'
import { realtimeRefreshMs } from '../app/realtime'
import { saveRoutingDataModePreference } from '../app/routingDataMode'
import { shallowEqual, useStore } from '../app/store'
import { useNationalRouting } from '../app/useNationalRouting'
import { useReachInspection } from '../app/useReachInspection'
import { useScenarioLibrary } from '../app/useScenarioLibrary'
import { useStreetPreparation } from '../app/useStreetPreparation'
import { quietMapLabel } from '../components/studio/presentation'
import { formatNumber } from '../domain'
import { scenarioStopsForRoute } from '../reach'
import {
  analyze,
  invalidateAnalyzeResult,
  reachInputIdentity,
  resetAnalyze,
} from './analyze'
import { city, refreshImportedProject, resetCity, routingMerge, setActiveFeedId, setOsmStreetMessage, updatePendingPreparations, updateProjects } from './city'
import { changeServiceDate, clock, resetClock, serviceDay } from './clock'
import { useStudio, useStudioRecord, usePublish } from './hooks'
import { beginCitySelection, handleCityShortcut, handleDesktopCommand, loadProjects } from './navigation'
import {
  loadGtfsRouteAnalysis,
  missingScheduleRequests,
  network,
  refreshRealtimeRequest,
  resetNetwork,
  scheduleLoadRequests,
  scheduleRequestsKey,
  selectedRoute,
} from './network'
import { followActivePreparationJobs, registerStreetRetry, resetPreparation, syncImportFlags, waitForImportJob } from './preparation'
import { registerRouteEngineReset, resetRoute, route, routeDateAlignment, routingStreetState, routeScenario } from './route'
import { resetScenarioEditor } from './scenarioEditor'
import { activeScenarioChange, cityGroupsValue, resetScenarios, scenarios, scenarioLibrary } from './scenarios'
import { activePreparationJobIds, importJobs, preparationJobs, preview, routingScope, selectedProject } from './scope'
import { navigation, resetShell, routeToolStorageKey, setApiError, shell } from './shell'

/**
 * Studio's background work: requests, leases, polling and document sync. Each
 * runtime subscribes only to the inputs its effects need and renders nothing,
 * so this work never re-renders the map or the panels.
 */
export function StudioRuntime() {
  return (
    <>
      <ShellRuntime />
      <CityRuntime />
      {publicRouting ? null : <ScenarioRuntime />}
      <NetworkRuntime />
      <RouteRuntime />
      <AnalyzeRuntime />
      <StudioLifetime />
    </>
  )
}

/**
 * A remounted Studio starts from its initial state, as a remounted App did.
 * Rendered last, so the reset follows every other runtime's cleanup.
 */
function StudioLifetime() {
  useEffect(() => resetStudio, [])
  return null
}

/** Return every store to its initial state and cancel this Studio's requests. */
function resetStudio() {
  resetCity()
  resetNetwork()
  resetRoute()
  resetAnalyze()
  resetScenarioEditor()
  resetPreparation()
  resetScenarios()
  resetClock()
  resetShell()
}

function scrollWorkbenchToTop() {
  requestAnimationFrame(() => {
    document.querySelector('.workbench')?.scrollTo({ top: 0, left: 0, behavior: 'smooth' })
  })
}

function latestCoverageDateForWeekday(completeEndDate: string, weekday: number) {
  const end = new Date(`${completeEndDate}T12:00:00`)
  if (Number.isNaN(end.getTime())) return completeEndDate
  for (let offset = 0; offset < 7; offset += 1) {
    const candidate = new Date(end)
    candidate.setDate(end.getDate() - offset)
    if (candidate.getDay() !== weekday) continue
    const year = candidate.getFullYear()
    const month = String(candidate.getMonth() + 1).padStart(2, '0')
    const day = String(candidate.getDate()).padStart(2, '0')
    return `${year}-${month}-${day}`
  }
  return completeEndDate
}

function latestCoverageDateMatchingWeekday(completeEndDate: string, preferredDate: string) {
  const preferred = new Date(`${preferredDate}T12:00:00`)
  return Number.isNaN(preferred.getTime())
    ? completeEndDate
    : latestCoverageDateForWeekday(completeEndDate, preferred.getDay())
}

function latestMidweekCoverageDate(completeEndDate: string) {
  return latestCoverageDateForWeekday(completeEndDate, 3)
}

function ShellRuntime() {
  const appearance = useStore(shell, (state) => state.appearance)
  const accent = useStore(shell, (state) => state.accent)
  const page = useStore(shell, (state) => state.page)
  const activeRouteTool = useStore(shell, (state) => state.activeRouteTool)
  const chrome = useStudioRecord(() => {
    const project = selectedProject()
    return {
      title: page === 'projects' ? 'Cities' : quietMapLabel(project.name),
      canChooseCity: page === 'project',
      canOpenSettings: page !== 'project' || activeRouteTool !== 'data' || shell.get().dataSection !== 'preferences',
    }
  })

  useEffect(() => {
    document.documentElement.dataset.appearance = appearance
    document.documentElement.style.colorScheme = appearance
  }, [appearance])

  useEffect(() => {
    syncDesktopChromeState({
      appearance,
      title: chrome.title,
      canChooseCity: chrome.canChooseCity,
      canOpenSettings: chrome.canOpenSettings,
    })
  }, [appearance, chrome])

  useEffect(() => subscribeDesktopCommands(handleDesktopCommand), [])

  useEffect(() => {
    document.documentElement.dataset.accent = accent
  }, [accent])

  useEffect(() => {
    sessionStorage.setItem(routeToolStorageKey, activeRouteTool)
  }, [activeRouteTool])

  useEffect(() => {
    void loadProjects()
  }, [])

  useEffect(() => {
    if (page === 'project') scrollWorkbenchToTop()
  }, [page])

  useEffect(() => {
    window.addEventListener('keydown', handleCityShortcut)
    return () => window.removeEventListener('keydown', handleCityShortcut)
  }, [])

  return null
}

function CityRuntime() {
  const project = useStudio(selectedProject)
  const page = useStore(shell, (state) => state.page)
  const activeRouteTool = useStore(shell, (state) => state.activeRouteTool)
  const dataSection = useStore(shell, (state) => state.dataSection)
  const activeFeedId = useStore(city, (state) => state.activeFeedId)
  const isOsmImporting = useStore(city, (state) => state.isOsmImporting)
  const routingMergeRetryNonce = useStore(city, (state) => state.routingMergeRetryNonce)
  const routingMode = useStore(route, (state) => state.routingMode)
  const serviceDate = useStore(clock, (state) => state.serviceDate)
  const { readyBundleFeedCount, routingMergeSourceIdentity } = useStudio(routingScope)

  const street = useStreetPreparation({
    active: page === 'project' && activeRouteTool !== 'data' && project.osmStreetIndex?.status === 'ready' && !isOsmImporting,
    projectId: project.id,
    identity: `${project.osmStreetIndex?.builtAt ?? ''}:${project.osmStreetIndex?.bytes ?? ''}`,
    refreshKey: activeRouteTool === 'pathfinder' ? routingMode : '',
    prepareDrive: activeRouteTool === 'pathfinder' && routingMode === 'drive',
  })
  usePublish(city, 'streetPreparation', { task: street.task, walkReady: street.walkReady, ready: street.ready, error: street.error })
  useEffect(() => registerStreetRetry(street.retry), [street.retry])

  const jobs = useStudioRecord(() => ({
    ...importJobs(),
    gtfsImportJobId: city.get().gtfsImportJobId,
    osmImportJobId: city.get().osmImportJobId,
  }))
  useEffect(syncImportFlags, [jobs])

  useEffect(() => {
    const street = project.osmStreetIndex
    if (street?.status === 'ready') {
      setOsmStreetMessage(street.schemaVersion === 'vigo.street.store.v6'
        ? `${street.fileName} indexed / ${formatNumber(street.edgeCount)} walk + ${formatNumber(street.driveEdgeCount ?? 0)} drive edges`
        : `${street.fileName} indexed / ${formatNumber(street.edgeCount)} walk edges / rebuild for Drive`)
    } else if (street?.status === 'building') {
      setOsmStreetMessage(`${street.fileName} / building SQLite street index`)
    } else {
      setOsmStreetMessage('')
    }
  }, [project.osmStreetIndex])

  // Several ready feeds route through one combined store, built on demand.
  const routingStoreStatus = project.routingStore?.status
  useEffect(() => {
    if (
      page !== 'project'
      || activeRouteTool === 'data' && dataSection === 'preferences'
      || activeFeedId !== bundleFeedId
      || readyBundleFeedCount < 2
      || routingStoreStatus === 'ready'
      || !routingMergeSourceIdentity
    ) return
    const projectId = project.id
    const requestKey = `${projectId}:${routingMergeSourceIdentity}`
    if (routingMerge.requestKey === requestKey) return
    routingMerge.requestKey = requestKey
    let cancelled = false
    void apiJson<{ job: { id: string; status?: string } }>(
      `/api/projects/${encodeURIComponent(projectId)}/national-routing-merge`,
      {
        method: 'POST',
        body: JSON.stringify({
          preloadServiceDate: serviceDate,
          preloadServiceDay: serviceDay(),
        }),
      },
    ).then(async ({ job }) => {
      if (cancelled) return
      await refreshImportedProject(projectId, false)
      if (job.status !== 'complete') {
        await waitForImportJob(projectId, job.id, () => {}, 'Combined GTFS routing build failed')
      }
      if (!cancelled) await refreshImportedProject(projectId, true)
    }).catch((error) => {
      if (cancelled) return
      const message = error instanceof Error ? error.message : 'Combined GTFS routing build failed'
      if (/already has a GTFS import in progress|At least two ready GTFS feeds/i.test(message)) return
      setApiError(message)
    })
    return () => {
      cancelled = true
    }
    // The project object changes with every job tick; its id and store status are the inputs.
  }, [activeFeedId, activeRouteTool, dataSection, page, readyBundleFeedCount, routingMergeSourceIdentity, serviceDate, project.id, routingStoreStatus, routingMergeRetryNonce])

  useEffect(() => {
    if (activeRouteTool === 'data' && dataSection === 'preferences') return
    const current = selectedProject()
    if (page !== 'project' || !current.id || !needsProjectDetail(current)) return
    if (city.get().cityPreviewLoadingProjectId === current.id) return
    beginCitySelection(current.id)
    // Completion/failure clears the loading flag; it must not start another
    // request automatically. Explicit City navigation can retry.
  }, [page, activeRouteTool, dataSection, project.id])

  useEffect(() => {
    if (activeFeedId !== bundleFeedId && !project.feeds.some((feed) => feed.id === activeFeedId)) {
      setActiveFeedId(bundleFeedId)
    }
  }, [activeFeedId, project])

  const activeJobIds = useStudio(activePreparationJobIds)
  useEffect(followActivePreparationJobs, [activeJobIds, project.id])


  return null
}

function NetworkRuntime() {
  const projectId = useStudio(() => selectedProject().id)
  const projectName = useStudio(() => selectedProject().name)
  const currentPreview = useStudio(preview)
  const focusedRoute = useStudio(selectedRoute)
  const page = useStore(shell, (state) => state.page)
  const activeRouteTool = useStore(shell, (state) => state.activeRouteTool)
  const activeFeedId = useStore(city, (state) => state.activeFeedId)
  const cityPreviewLoading = useStore(city, (state) => Boolean(state.cityPreviewLoadingProjectId))
  const serviceDate = useStore(clock, (state) => state.serviceDate)
  const { mapScope, vehicleMode, isRealtimeLoading, selectedRouteId, selectedStopId, realtimeRequest, scheduleLoadRequest, scheduleLoadRetry } = useStore(network, (state) => ({
    mapScope: state.mapScope,
    vehicleMode: state.vehicleMode,
    isRealtimeLoading: state.isRealtimeLoading,
    selectedRouteId: state.selectedRouteId,
    selectedStopId: state.selectedStopId,
    realtimeRequest: state.realtimeRequest,
    scheduleLoadRequest: state.scheduleLoadRequest,
    scheduleLoadRetry: state.scheduleLoadRetry,
  }), shallowEqual)
  const requestsKey = useStudio(scheduleRequestsKey)
  const needsSchedules = page === 'project' && activeRouteTool === 'agency'
    && vehicleMode === 'schedule' && !cityPreviewLoading && !isRealtimeLoading
  const allSchedulesReady = useMemo(() => currentPreview.routes.length > 0
    && currentPreview.routes.every(entry => routeHasCompleteGtfsAnalysis(entry, currentPreview, serviceDate)), [currentPreview, serviceDate])

  // Network shows a full day of scheduled vehicles; load every route's day at once.
  useEffect(() => {
    if (!needsSchedules || allSchedulesReady) return
    const requests = (JSON.parse(requestsKey) as Array<{ feedId: string; routeId: string }>).filter((request) => request.feedId)
    if (!requests.length) return
    const key = JSON.stringify([projectId, serviceDate, requestsKey])
    network.set(({ scheduleLoadRequest: current }) => ({
      scheduleLoadRequest: current?.key === key ? current : { key, projectId, label: projectName, serviceDate, requests },
    }))
  }, [needsSchedules, allSchedulesReady, projectId, projectName, serviceDate, requestsKey])

  useEffect(() => {
    if (!needsSchedules || allSchedulesReady || !scheduleLoadRequest || scheduleLoadRequest.projectId !== projectId) return
    const { label } = scheduleLoadRequest
    // A retry, or a return to Network, keeps the routes that are already loaded.
    const requests = missingScheduleRequests(scheduleLoadRequest)
    if (!requests.length) return
    const total = scheduleLoadRequest.requests.length
    const loaded = total - requests.length
    const requestProjectId = scheduleLoadRequest.projectId
    const requestServiceDate = scheduleLoadRequest.serviceDate
    const controller = new AbortController()
    const taskKey = `${requestProjectId}:vehicle-schedules`
    scheduleLoadRequests.set(taskKey, scheduleLoadRequest)
    const task: PreparationTask = { id: taskKey, kind: 'vehicle-schedules', label: `${label} · ${requestServiceDate}`, status: 'running', progress: loaded / total,
      work: { completed: loaded, total, unit: 'routes' }, phase: 'Loading full-day schedules', createdAt: new Date().toISOString() }
    updatePendingPreparations((current) => ({ ...current, [taskKey]: task }))
    network.set({ scheduleLoadStatus: task.phase || '' })
    const worker = new Worker(new URL('../app/networkSchedules.worker.ts', import.meta.url), { type: 'module' })
    const fail = (error: string) => {
      if (controller.signal.aborted) return
      worker.terminate()
      network.set({ scheduleLoadStatus: 'Schedule loading failed' })
      updatePendingPreparations((current) => ({ ...current, [taskKey]: { ...task, status: 'failed', error } }))
    }
    worker.onerror = () => fail('The background schedule worker could not finish. Retry loading.')
    worker.onmessage = (event: MessageEvent<{ type: string; completed: number; failures: number; firstError?: string; results?: NetworkScheduleResult[]; error?: string }>) => {
      if (controller.signal.aborted) return
      const { type, failures, firstError, results } = event.data
      const completed = loaded + event.data.completed
      if (type === 'error') { fail(event.data.error || 'Could not load vehicle schedules.'); return }
      const done = type === 'complete'
      const phase = !done ? 'Loading full-day schedules'
        : failures ? `${failures} route schedules unavailable; ${completed - failures} loaded${firstError ? `. ${firstError}` : ''}`
          : `Full-day schedule ready · ${completed} routes`
      // No partial timetable enters project/map state. Publish the entire day once.
      if (done && results) {
        startTransition(() => updateProjects((current) => controller.signal.aborted ? current : current.map((project) => project.id === requestProjectId
          ? results.reduce((next, result) => mergeGtfsRouteAnalysis(next, result.feedId, result.analysis), project) : project)))
        worker.terminate()
      }
      network.set({ scheduleLoadStatus: phase })
      updatePendingPreparations((current) => ({ ...current, [taskKey]: { ...task, phase, progress: completed / total,
        work: { completed, total, unit: 'routes' }, updatedAt: new Date().toISOString(),
        status: !done ? 'running' : failures ? 'failed' : 'complete' } }))
    }
    worker.postMessage({ endpoint: new URL(`/api/projects/${encodeURIComponent(requestProjectId)}/gtfs-route-analysis`, window.location.href).href, requests, serviceDate: requestServiceDate })
    return () => {
      controller.abort()
      worker.terminate()
      updatePendingPreparations((current) => {
        if (current[taskKey]?.createdAt !== task.createdAt || current[taskKey]?.status !== 'running') return current
        const next = { ...current }; delete next[taskKey]; return next
      })
    }
  }, [needsSchedules, allSchedulesReady, scheduleLoadRequest, projectId, scheduleLoadRetry])

  // A focused route in Network shows every pattern; load its full analysis.
  useEffect(() => {
    const needsRouteDetail = activeRouteTool === 'agency' && mapScope === 'route'
    if (page !== 'project' || !needsRouteDetail || !focusedRoute) return
    if (routeHasCompleteGtfsAnalysis(focusedRoute, currentPreview, serviceDate)) return
    void loadGtfsRouteAnalysis(focusedRoute, focusedRoute.id)
  }, [activeFeedId, activeRouteTool, mapScope, page, currentPreview, serviceDate, projectId, focusedRoute])

  // Drop a selection the scoped preview no longer contains.
  useEffect(() => {
    if (cityPreviewLoading || projectId === emptyCityId) return
    if (selectedRouteId && !findNetworkRoute(currentPreview.routes, selectedRouteId)) {
      network.set({ selectedRouteId: '' })
      navigation.memory = rememberRoute(projectId, '')
    }
    if (activeRouteTool !== 'agency' && selectedStopId && !findNetworkStop(currentPreview.stops, selectedStopId)) network.set({ selectedStopId: '' })
  }, [currentPreview, projectId, selectedRouteId, selectedStopId, cityPreviewLoading, activeRouteTool])

  // Analyze uses scheduled service; resume live polling on return.
  const pollingActive = page === 'project' && activeRouteTool !== 'analyze'
  const resume = useRef(false)
  useEffect(() => {
    if (!realtimeRequest || !pollingActive) {
      if (realtimeRequest) resume.current = true
      return
    }
    const immediate = resume.current
    resume.current = false
    const polling = startPolling(signal => refreshRealtimeRequest(realtimeRequest, { background: true, signal }), realtimeRefreshMs, { immediate })
    return polling.stop
  }, [pollingActive, realtimeRequest])



  return null
}

function RouteRuntime() {
  const page = useStore(shell, (state) => state.page)
  const activeRouteTool = useStore(shell, (state) => state.activeRouteTool)
  const reachTravelMode = useStore(analyze, (state) => state.reachTravelMode)
  const reachTimePreference = useStore(analyze, (state) => state.reachTimePreference)
  const project = useStudioRecord(() => {
    const current = selectedProject()
    return { id: current.id, streetKey: `${current.osmStreetIndex?.builtAt ?? ''}:${current.osmStreetIndex?.bytes ?? ''}` }
  })
  const { nationalRoutingFeed, nationalRoutingStoreKey } = useStudio(routingScope)
  const { serviceDate, scheduleTimeMinutes } = useStore(clock, (state) => state, shallowEqual)
  const settings = useStore(route, (state) => ({
    routeScenarioId: state.routeScenarioId,
    routingOrigin: state.routingOrigin,
    routingWaypoints: state.routingWaypoints,
    routingDestination: state.routingDestination,
    routingMode: state.routingMode,
    routingBike: state.routingBike,
    routingDataMode: state.routingDataMode,
    routingTimePreference: state.routingTimePreference,
    routingMaxWalkKm: state.routingMaxWalkKm,
    routingAllowMoreWalking: state.routingAllowMoreWalking,
    routingMaxTransfers: state.routingMaxTransfers,
    routingAllowLongWalk: state.routingAllowLongWalk,
    routingAllowStreetTransfers: state.routingAllowStreetTransfers,
    routingWheelchair: state.routingWheelchair,
    routingMinimumTransferBufferMinutes: state.routingMinimumTransferBufferMinutes,
    routingDepartureWindowMinutes: state.routingDepartureWindowMinutes,
    routingResidencyCoverage: state.routingResidencyCoverage,
    selectedRoutingPlanId: state.selectedRoutingPlanId,
  }), shallowEqual)
  const realtimeSnapshot = useStore(network, (state) => state.realtimeSnapshot)
  const scenario = useStudio(routeScenario)
  const routeAllowed = useStudio(() => routingStreetState() === 'ready') && !(settings.routingMode === 'transit' && settings.routeScenarioId && !scenario.request)
  const routingServiceDay = serviceDay()

  const wheelchairKey = useStudio(wheelchairSelectionKey)
  const availableKey = useStore(route, state => state.wheelchairAvailableKey)
  const wheelchairReady = wheelchairKey === availableKey
  const checkedWheelchairKey = useRef('')
  const wheelchairCompleted = useStudio(() => preparationJobs().filter(job => job.kind === 'wheelchair-prepare' && job.status === 'complete').map(job => job.id).join(','))
  useEffect(() => {
    const controller = new AbortController()
    if (checkedWheelchairKey.current !== wheelchairKey) {
      checkedWheelchairKey.current = wheelchairKey
      route.set({ wheelchairAvailableKey: '', wheelchairPrepareKey: '', wheelchairReason: '', routingWheelchair: false })
    }
    if (!project.id || !nationalRoutingFeed || (settings.routeScenarioId && !scenario.request)) return
    void apiJson<{ available: boolean; canPrepare?: boolean; reason?: string; preparing?: string }>(`/api/projects/${encodeURIComponent(project.id)}/wheelchair-availability`, {
      method: 'POST', signal: controller.signal,
      body: JSON.stringify({ ...(scenario.request ? { feedIds: scenario.request.feedIds, scenario: scenario.request.scenario } : { feedId: nationalRoutingFeed.id }),
        mode: settings.routingMode, waypoints: settings.routingWaypoints }),
    }).then(result => {
      // The City prepares wheelchair routing by default; list the job in Tasks.
      if (result.preparing && !preparationJobs().some(job => job.id === result.preparing)) void refreshImportedProject(project.id, false).catch(() => {})
      if (!controller.signal.aborted && wheelchairSelectionKey() === wheelchairKey) {
        route.set({ wheelchairAvailableKey: result.available ? wheelchairKey : '',
          wheelchairPrepareKey: result.canPrepare ? wheelchairKey : '', wheelchairReason: result.reason ?? '' })
      }
    }).catch(() => { /* Unknown capability stays hidden; routing still validates every request. */ })
    return () => controller.abort()
  }, [wheelchairKey, wheelchairCompleted])

  const engine = useNationalRouting({
    active: Boolean(page === 'project' && nationalRoutingFeed && activeRouteTool === 'pathfinder'),
    projectId: project.id,
    feedId: nationalRoutingFeed?.id ?? '',
    storeKey: nationalRoutingStoreKey,
    streetKey: project.streetKey,
    origin: settings.routingOrigin,
    waypoints: settings.routingWaypoints,
    destination: settings.routingDestination,
    mode: settings.routingMode,
    bike: settings.routingBike,
    routingDataMode: settings.routingDataMode,
    departMinutes: scheduleTimeMinutes,
    timePreference: settings.routingTimePreference,
    serviceDay: routingServiceDay,
    serviceDate,
    maxWalkKm: settings.routingMaxWalkKm,
    autoExpandWalking: settings.routingAllowMoreWalking,
    maxTransfers: settings.routingMaxTransfers,
    allowLongWalk: settings.routingAllowLongWalk,
    allowStreetTransfers: settings.routingAllowStreetTransfers,
    wheelchair: settings.routingWheelchair && wheelchairReady,
    minimumTransferBufferMinutes: settings.routingMinimumTransferBufferMinutes,
    departureWindowMinutes: settings.routingDepartureWindowMinutes,
    realtimeSnapshot,
    routeAllowed,
    scenario: settings.routeScenarioId ? scenario.request : null,
  })
  usePublish(route, 'engine', {
    choices: engine.choices,
    loading: engine.loading,
    alternativesLoading: engine.alternativesLoading,
    error: engine.error,
    errorStatus: engine.errorStatus,
    ready: engine.ready,
    serviceCoverage: engine.serviceCoverage,
    serviceDateAvailability: engine.serviceDateAvailability,
    serviceDateOptions: engine.serviceDateOptions,
  })
  useEffect(() => registerRouteEngineReset(engine.reset), [engine.reset])

  useEffect(() => { saveRoutingDataModePreference(settings.routingDataMode) }, [settings.routingDataMode])

  // Hold the routing store resident while a workspace can route against it.
  const cityRoutingActive = page === 'project' && activeRouteTool !== 'data' && Boolean(nationalRoutingFeed)
  const residencyMode = activeRouteTool === 'analyze' ? reachTravelMode : settings.routingMode
  const residencyTimePreference = activeRouteTool === 'analyze' ? reachTimePreference : settings.routingTimePreference
  const feedId = nationalRoutingFeed?.id
  useEffect(() => {
    if (!cityRoutingActive || !feedId) {
      route.set({ routingResidencyCoverage: null })
      return
    }
    let active = true
    const leaseId = `desktop-surface-${crypto.randomUUID()}`
    const endpoint = `/api/projects/${encodeURIComponent(project.id)}/routing-residency`
    const request = (resident: boolean, keepalive = false) => fetch(endpoint, {
      method: 'POST',
      keepalive,
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        feedId,
        resident,
        leaseId,
        mode: residencyMode,
        timePreference: residencyTimePreference,
        routingDataMode: settings.routingDataMode,
        departNow: activeRouteTool === 'pathfinder' && settings.routingMode === 'transit' && settings.routingDataMode === 'realtime' || undefined,
        serviceDate,
        serviceDay: routingServiceDay,
      }),
    }).then((response) => response.ok ? response.json() : null).catch(() => null)
    const acquisition = request(true)
    void acquisition.then((result: {
      residency?: { serviceCoverage?: typeof settings.routingResidencyCoverage }
    } | null) => {
      if (active) route.set({ routingResidencyCoverage: result?.residency?.serviceCoverage ?? null })
    })
    return () => {
      active = false
      // Registration may still be opening a store when the view changes.
      // Release after it settles so a late acquisition cannot retain a worker.
      void acquisition.then(() => request(false, true))
    }
  }, [cityRoutingActive, feedId, project.id, serviceDate, routingServiceDay, activeRouteTool, residencyMode, residencyTimePreference, settings.routingMode, settings.routingDataMode])

  // Keep a prepared wheelchair City open and its date's timetable active while
  // Route is open, beside the ordinary City, so switching profiles is
  // immediate. Studio's workers open with only the timetable, so the second
  // City adds about half a gigabyte for a large metro.
  useEffect(() => {
    if (!cityRoutingActive || activeRouteTool !== 'pathfinder' || !feedId || !wheelchairReady) return
    const leaseId = `desktop-wheelchair-${crypto.randomUUID()}`
    const endpoint = `/api/projects/${encodeURIComponent(project.id)}/routing-residency`
    const request = (resident: boolean, keepalive = false) => fetch(endpoint, {
      method: 'POST', keepalive,
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        ...(scenario.request ? { feedIds: scenario.request.feedIds } : { feedId }),
        wheelchair: true, resident, leaseId, mode: 'transit', routingDataMode: 'scheduled',
        serviceDate, serviceDay: routingServiceDay,
        allowStreetTransfers: settings.routingAllowStreetTransfers,
        minimumTransferBufferMinutes: settings.routingMinimumTransferBufferMinutes,
        timePreference: settings.routingTimePreference,
      }),
    }).catch(() => null)
    const acquisition = request(true)
    return () => { void acquisition.then(() => request(false, true)) }
  }, [cityRoutingActive, activeRouteTool, feedId, project.id, wheelchairKey, wheelchairReady,
    serviceDate, routingServiceDay, settings.routingAllowStreetTransfers,
    settings.routingMinimumTransferBufferMinutes, settings.routingTimePreference])

  // Analyze opens on a midweek date inside the store's complete coverage.
  const coverage = settings.routingResidencyCoverage
  useEffect(() => {
    if (activeRouteTool !== 'analyze') return
    const latest = coverage?.completeEndDate
    if (
      latest
      && (
        serviceDate < String(coverage.completeStartDate ?? latest)
        || serviceDate > latest
      )
    ) changeServiceDate(latestMidweekCoverageDate(latest))
  }, [activeRouteTool, coverage, serviceDate])

  // A newly opened store moves an uncovered date into coverage once.
  const hasJourneyPoint = Boolean(settings.routingOrigin || settings.routingDestination)
  const completeEndDate = engine.serviceCoverage?.completeEndDate
  useEffect(() => {
    if (
      !nationalRoutingStoreKey
      || (activeRouteTool === 'pathfinder' && hasJourneyPoint)
    ) return
    if (!completeEndDate || engine.serviceDateAvailability !== 'outside') return
    if (routeDateAlignment.storeKey === nationalRoutingStoreKey) return
    routeDateAlignment.storeKey = nationalRoutingStoreKey
    changeServiceDate(
      activeRouteTool === 'pathfinder'
        ? latestCoverageDateMatchingWeekday(completeEndDate, serviceDate)
        : latestMidweekCoverageDate(completeEndDate),
    )
  }, [activeRouteTool, completeEndDate, engine.serviceDateAvailability, nationalRoutingStoreKey, settings.routingDestination, settings.routingOrigin, serviceDate, hasJourneyPoint])

  useEffect(() => {
    if (settings.selectedRoutingPlanId && !engine.choices.some((plan) => plan.id === settings.selectedRoutingPlanId
      || plan.sharedLegAlternatives?.options.some(option => option.plan.id === settings.selectedRoutingPlanId))) {
      route.set({ selectedRoutingPlanId: '' })
    }
  }, [engine.choices, settings.selectedRoutingPlanId])

  return null
}

function AnalyzeRuntime() {
  const page = useStore(shell, (state) => state.page)
  const activeRouteTool = useStore(shell, (state) => state.activeRouteTool)
  const selectedProjectId = useStore(city, (state) => state.selectedProjectId)
  const projectId = useStudio(() => selectedProject().id)
  const activeFeedId = useStore(city, (state) => state.activeFeedId)
  const serviceDate = useStore(clock, (state) => state.serviceDate)
  const feedId = useStudio(() => routingScope().nationalRoutingFeed?.id ?? '')
  const reachResult = useStore(analyze, (state) => state.reachResult)
  const currentPreview = useStudio(preview)
  const change = useStudio(activeScenarioChange)

  const inspection = useReachInspection({
    active: page === 'project' && activeRouteTool === 'analyze',
    projectId: selectedProjectId, feedId,
    result: reachResult,
  })
  useLayoutEffect(() => {
    if (analyze.get().inspection !== inspection) analyze.set({ inspection })
  })

  // A result describes one City scope, feed group and set of inputs.
  const groups = useStudio(cityGroupsValue)
  useEffect(() => { invalidateAnalyzeResult() }, [groups])
  const inputIdentity = useStudio(reachInputIdentity)
  useEffect(() => { invalidateAnalyzeResult() }, [inputIdentity])

  // An edited route needs its full timetable before its stops can be changed.
  const changeRouteId = change?.routeId
  useEffect(() => {
    if (page !== 'project' || activeRouteTool !== 'scenarios') return
    if (!changeRouteId) return
    const scenarioRoute = currentPreview.routes.find((candidate) => (
      candidate.id === changeRouteId || candidate.patternId === changeRouteId
    ))
    if (!scenarioRoute || routeHasCompleteGtfsAnalysis(scenarioRoute, currentPreview, serviceDate)) return
    void loadGtfsRouteAnalysis(scenarioRoute, scenarioRoute.id)
  }, [changeRouteId, activeFeedId, activeRouteTool, page, currentPreview, serviceDate, projectId])

  // Replace an unedited route's provisional stops once its full pattern loads.
  useEffect(() => {
    if (page !== 'project' || activeRouteTool !== 'scenarios') return
    const intervention = change
    if (!intervention?.routeId) return
    if (intervention.stops.some((stop) => stop.editStatus && stop.editStatus !== 'baseline')) return
    const scenarioRoute = currentPreview.routes.find((candidate) => (
      candidate.id === intervention.routeId || candidate.patternId === intervention.routeId
    ))
    if (!scenarioRoute?.analysisSource || scenarioRoute.analysisSource !== 'focused') return
    const currentBaselineIds = intervention.stops.map((stop) => stop.baselineStopId ?? stop.stopId)
    if (
      currentBaselineIds.length === scenarioRoute.stopIds.length
      && currentBaselineIds.every((stopId, index) => stopId === scenarioRoute.stopIds[index])
    ) return
    const nextStops = scenarioStopsForRoute(scenarioRoute, currentPreview)
    if (nextStops.length < 2) return
    scenarioLibrary().setScenarioDrafts((current) => current.map((entry) => ({
      ...entry,
      interventions: entry.interventions.map((candidate) => (
        candidate.id === intervention.id
          && candidate.routeId === intervention.routeId
          && candidate.stops.every((stop) => !stop.editStatus || stop.editStatus === 'baseline')
          ? { ...candidate, stops: nextStops }
          : candidate
      )),
    })))
  }, [change, activeRouteTool, page, currentPreview])


  return null
}

/** Keep persistence in one lifecycle owner and publish only library changes. */
function ScenarioRuntime() {
  const project = useStudio(selectedProject)
  const library = useScenarioLibrary(project)
  useLayoutEffect(() => {
    const current = scenarios.get()
    if (current.projectId !== project.id || !shallowEqual(current.library, library)) scenarios.set({ projectId: project.id, library })
  })
  return null
}
