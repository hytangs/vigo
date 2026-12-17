import { statSync } from 'node:fs'

// Compiler steps run in a separate `vigo` process and may hold a store's write
// lock briefly while Studio reads it. Readers wait for that lock to clear
// instead of failing with "database is locked".
export const readerBusyTimeoutMs = 5_000

// Opening a large store costs about a millisecond, so per-request readers of
// its small metadata table remember the result for the file as it stands.
// A write changes the store's or its WAL's size or modification time.
const fileReads = new Map()
const maximumFileReads = 64

function fileIdentity(filePath) {
  const identity = []
  for (const file of [filePath, `${filePath}-wal`]) {
    try {
      const stat = statSync(file, { bigint: true })
      identity.push(stat.dev, stat.ino, stat.size, stat.mtimeNs)
    } catch (error) {
      if (error?.code !== 'ENOENT') return ''
      identity.push('absent')
    }
  }
  return identity.join(':')
}

/**
 * Returns `read()` for `filePath`, reusing the last result while the file and
 * its WAL are unchanged. Every call returns its own copy; failures are not kept.
 * @template T
 * @param {string} kind
 * @param {string} filePath
 * @param {() => T} read
 * @returns {T}
 */
export function readUnchangedFile(kind, filePath, read) {
  const identity = fileIdentity(filePath)
  if (!identity) return read()
  const key = `${kind}\0${filePath}`
  const kept = fileReads.get(key)
  if (kept?.identity === identity) return structuredClone(kept.value)
  const value = read()
  fileReads.delete(key)
  fileReads.set(key, { identity, value: structuredClone(value) })
  if (fileReads.size > maximumFileReads) fileReads.delete(fileReads.keys().next().value)
  return value
}
