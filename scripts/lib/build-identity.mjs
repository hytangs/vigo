import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

const root = path.resolve(import.meta.dirname, '../..')
const git = (...args) => {
  try { return execFileSync('git', args, { cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim() } catch { return null }
}

/**
 * What was measured: the hash of each binary, and the commit of this checkout
 * and whether files differ from it. Builds between releases share a version
 * number, so that cannot tell two results apart.
 */
export function buildIdentity(...binaries) {
  const changed = git('status', '--porcelain', '--untracked-files=normal')
  return {
    sourceCommit: git('rev-parse', 'HEAD'), locallyModified: changed === null ? null : changed !== '',
    binaries: binaries.map(file => ({ name: path.basename(file), sha256: createHash('sha256').update(fs.readFileSync(file)).digest('hex') })),
  }
}
