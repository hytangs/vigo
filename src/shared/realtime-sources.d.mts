export type RealtimeSource = { url: string; kind?: 'feed' | 'vehicles' | 'tripUpdates' | 'alerts'; sourceScope?: string; nonRevenueTripIdPrefixes?: string[] }
export const maximumRealtimeSources: number
export const maximumNonRevenuePrefixes: number
export function realtimeSources(request: unknown): RealtimeSource[]
