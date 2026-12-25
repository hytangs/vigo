import { apiJson } from './api'
import { loadNetworkSchedules, scheduleBatches } from './networkSchedule'
import { createScheduleCollection } from './networkScheduleCollection'
import { openRouteAnalysis, type SentRouteAnalysis } from './scheduledTrips'

self.onmessage = async (event: MessageEvent<{ endpoint: string; serviceDate: string; requests: Array<{ feedId: string; routeId: string }> }>) => {
  const { endpoint, serviceDate, requests } = event.data
  const collection = createScheduleCollection()
  const batches = scheduleBatches(requests)
  let completed = 0, failures = 0, firstError = ''
  try {
    await loadNetworkSchedules(batches, async ({ feedId, routeIds }) => {
      try {
        const day = await apiJson<{ feedId: string; analyses: Array<SentRouteAnalysis | null> }>(endpoint, {
          method: 'POST', body: JSON.stringify({ feedId, routeIds, serviceDate }),
        })
        const missing = day.analyses.filter((analysis) => !analysis).length
        if (missing) {
          failures += missing
          firstError ||= 'No scheduled service patterns were found for this route.'
        }
        return day.analyses.flatMap((analysis) => analysis ? [{ feedId: day.feedId, analysis: openRouteAnalysis(analysis, serviceDate) }] : [])
      } catch (error) {
        // One reason explains a failed day; the task shows it beside the count.
        failures += routeIds.length
        firstError ||= error instanceof Error ? error.message : String(error)
        return []
      } finally {
        completed += routeIds.length
      }
    }, (results) => {
      for (const result of results.flat()) collection.add(result)
      self.postMessage({ type: 'progress', completed, failures })
    }, new AbortController().signal, 2)
    self.postMessage({ type: 'complete', completed: requests.length, failures, firstError, results: collection.finish() })
  } catch (error) {
    self.postMessage({ type: 'error', error: error instanceof Error ? error.message : 'Could not load schedules.' })
  }
}
