type PreparedStore = { routingStore?: { status?: string } | null }

/**
 * Feeds whose route schedules can be read now, as a stable key: `*` once the
 * City's combined timetable is ready, otherwise each feed with a ready store.
 * A feed still being imported is left out until its store is written, so a new
 * City does not fail every route and then wait for a manual retry.
 */
export function readyScheduleFeeds(project: PreparedStore & { feeds: Array<PreparedStore & { id: string }> }): string {
  if (project.routingStore?.status === 'ready') return '*'
  return project.feeds.filter(feed => feed.routingStore?.status === 'ready').map(feed => feed.id).sort().join('\n')
}

export function scheduleFeedReady(readyFeeds: string, feedId: string) {
  return readyFeeds === '*' || readyFeeds.split('\n').includes(feedId)
}

/** One read of a day: routes of one feed, so a large City still shows progress. */
export function scheduleBatches(requests: Array<{ feedId: string; routeId: string }>, size = 250) {
  const feeds = new Map<string, string[]>()
  for (const { feedId, routeId } of requests) {
    const routeIds = feeds.get(feedId)
    if (routeIds) routeIds.push(routeId)
    else feeds.set(feedId, [routeId])
  }
  return [...feeds].flatMap(([feedId, routeIds]) => Array.from({ length: Math.ceil(routeIds.length / size) }, (_, index) => (
    { feedId, routeIds: routeIds.slice(index * size, (index + 1) * size) }
  )))
}

// Keep `concurrency` reads going, starting the next as soon as one ends, so a
// slow route does not hold up the rest. Results arrive in the order requested,
// whichever is read first.
export async function loadNetworkSchedules<T, R>(
  requests: T[], load: (request: T) => Promise<R>,
  receive: (results: R[], completed: number, failures: number) => void,
  signal: AbortSignal, concurrency = 4,
) {
  const early = new Map<number, R[]>()
  let next = 0, due = 0, completed = 0, failures = 0
  const read = async () => {
    while (next < requests.length && !signal.aborted) {
      const index = next++
      const results = await load(requests[index]).then(result => [result], () => [])
      if (signal.aborted) return
      completed++
      if (!results.length) failures++
      early.set(index, results)
      const ready: R[] = []
      for (let found = early.get(due); found; found = early.get(++due)) {
        early.delete(due)
        ready.push(...found)
      }
      receive(ready, completed, failures)
    }
  }
  await Promise.all(Array.from({ length: Math.min(concurrency, requests.length) }, read))
}
