import { apiJson } from './api'
import { loadNetworkSchedules } from './networkSchedule'
import { createScheduleCollection } from './networkScheduleCollection'
import { compactRouteAnalysis, type SentRouteAnalysis } from './scheduledTrips'

self.onmessage = async (event: MessageEvent<{ endpoint: string; serviceDate: string; requests: Array<{ feedId: string; routeId: string }> }>) => {
  const { endpoint, serviceDate, requests } = event.data
  const collection = createScheduleCollection()
  let failures = 0, lastProgress = 0, firstError = ''
  try {
    await loadNetworkSchedules(requests, request => apiJson<{ feedId: string; analysis: SentRouteAnalysis }>(endpoint, {
      method: 'POST', body: JSON.stringify({ ...request, serviceDate }),
    }).then(({ feedId, analysis }) => ({ feedId, analysis: compactRouteAnalysis(analysis, serviceDate) })).catch((error: unknown) => {
      // One reason explains a failed day; the task shows it beside the count.
      firstError ||= error instanceof Error ? error.message : String(error)
      throw error
    }), (results, completed, failed) => {
      for (const result of results) collection.add(result)
      failures = failed
      if (performance.now() - lastProgress >= 1000 || completed === requests.length) {
        self.postMessage({ type: 'progress', completed, failures })
        lastProgress = performance.now()
      }
    }, new AbortController().signal, 2)
    self.postMessage({ type: 'complete', completed: requests.length, failures, firstError, results: collection.finish() })
  } catch (error) {
    self.postMessage({ type: 'error', error: error instanceof Error ? error.message : 'Could not load schedules.' })
  }
}
