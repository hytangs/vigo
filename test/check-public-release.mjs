#!/usr/bin/env node

import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { publicationContentFindings } from '../scripts/lib/package-audit.mjs'

const root = path.resolve(import.meta.dirname, '..')
const ignoredDirectories = new Set([
  '.git',
  'node_modules',
  'release',
  'target',
  'temp',
])

function walk(directory) {
  return fs.readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    if (entry.isDirectory() && ignoredDirectories.has(entry.name)) return []
    if (entry.isFile() && entry.name.endsWith('.node')) return []
    const absolute = path.join(directory, entry.name)
    return entry.isDirectory() ? walk(absolute) : [path.relative(root, absolute)]
  })
}

function existsOnDisk(file) {
  try {
    fs.lstatSync(path.join(root, file))
    return true
  } catch {
    return false
  }
}

function publicFiles() {
  const result = spawnSync(
    'git',
    ['ls-files', '-z', '--cached', '--others', '--exclude-standard'],
    { cwd: root, encoding: 'buffer' },
  )
  if (result.status === 0 && result.stdout.length) {
    return result.stdout.toString('utf8').split('\0').filter((file) => file && existsOnDisk(file))
  }
  return walk(root)
}

const files = publicFiles().map((file) => file.split(path.sep).join('/')).sort()
const bannedRoots = [
  'bench/',
  'benchmarks/',
  'paper/',
  'release/',
  'tmp/',
  'output/',
  'results/',
  'vigo-' + 'bench/',
  'vigo-' + 'paper/',
  'docs/release_nodes/',
  'docs/tutorials/python/',
]
const bannedFiles = new Set([
  'scripts/benchmark-reach-workload.mjs',
  'scripts/differential-routing-harness.mjs',
  'scripts/run-routing-adversarial-oracle.mjs',
  'scripts/run-routing-permission-oracle.mjs',
  'test/check-routing-adversarial.mjs',
  'test/check-routing-properties.mjs',
  'test/check-walking-policy-config.mjs',
  'scripts/repair-national-gtfs-untimed-gaps.mjs',
])
const bannedExtensions = new Set([
  '.dmg',
  '.ipynb',
  '.jsonl',
  '.node',
  '.pbf',
  '.pdf',
  '.sqlite',
  '.zip',
])

// The compatibility contract retains exactly these published synthetic inputs.
// Their frozen hashes exempt them from the general private-data extension ban.
const frozenInputs = new Map([
  ['test/fixtures/format-0.5.0/fixture.osm.pbf', '1f08be1101519cba0bc989d0f6942defc76ad723ddae74dbf1c897a810a2ad06'],
  ['test/fixtures/format-0.5.0/fixture.zip', 'f551b1cae5b94c507e25268a30b25497242f67663b12621f1908ad2686e75383'],
])

for (const file of files) {
  const absolute = path.join(root, file)
  assert(!fs.lstatSync(absolute).isSymbolicLink(), `Symlink is not allowed in public source: ${file}`)
  assert(!bannedRoots.some((prefix) => file.startsWith(prefix)), `Excluded public path is present: ${file}`)
  assert(!bannedFiles.has(file), `Internal experiment or repair script is present: ${file}`)
  if (frozenInputs.has(file)) {
    assert.equal(createHash('sha256').update(fs.readFileSync(absolute)).digest('hex'), frozenInputs.get(file),
      `Frozen synthetic input changed: ${file}`)
  } else {
    const pythonNotebook = /^python\/examples\/[^/]+\.ipynb$/u.test(file)
    if (pythonNotebook) {
      const notebook = JSON.parse(fs.readFileSync(absolute, 'utf8'))
      assert.equal(notebook.nbformat, 4)
      for (const cell of notebook.cells) if (cell.cell_type === 'code') {
        assert.equal(cell.execution_count, null, `Executed notebook: ${file}`)
        assert.deepEqual(cell.outputs, [], `Stored notebook output: ${file}`)
      }
    }
    assert(pythonNotebook || !bannedExtensions.has(path.extname(file).toLowerCase()), `Generated or private data file is present: ${file}`)
  }
  assert(!/(?:^|\/)\.env(?:\.|$)/u.test(file), `Environment file is present: ${file}`)
  assert(!/(?:^|\/)(?:debug|scratch)(?:[._-]|$)/iu.test(file), `Debug or scratch file is present: ${file}`)
}

for (const file of files) {
  const findings = publicationContentFindings(fs.readFileSync(path.join(root, file)), { forbiddenRoots: [root] })
  assert.equal(findings.length, 0, `${file}: ${findings.join(', ')}`)
}

const packageJson = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8'))
assert.match(packageJson.version, /^\d+\.\d+\.\d+(?:-(?:alpha|beta|rc)\.[1-9]\d*)?$/u, 'Public package must have a release version.')
if (process.env.GITHUB_REF_TYPE === 'tag') {
  assert.equal(process.env.GITHUB_REF_NAME, `v${packageJson.version}`, 'Release tag must match the package version.')
}
assert(fs.existsSync(path.join(root, 'docs', 'releases', `${packageJson.version}.md`)), 'Current release notes are missing.')
assert.equal(packageJson.license, 'Apache-2.0', 'Public package must use Apache-2.0.')

// Every external build dependency must resolve from a public registry. Local
// Rust dependencies are allowed only when their complete sources ship here.
const lock = JSON.parse(fs.readFileSync(path.join(root, 'package-lock.json'), 'utf8'))
for (const [name, entry] of Object.entries(lock.packages)) {
  if (!name) continue
  assert.equal(entry.link, undefined, `Linked dependency is not allowed: ${name}`)
  const resolved = new URL(entry.resolved)
  assert.equal(resolved.origin, 'https://registry.npmjs.org', `Non-public npm source: ${name}`)
  assert.equal(resolved.username + resolved.password + resolved.search, '', `Credential-bearing npm source: ${name}`)
  assert.match(entry.integrity, /^sha(?:256|384|512)-/u, `Dependency integrity is missing: ${name}`)
}
for (const file of files.filter(file => file.endsWith('/Cargo.toml'))) {
  const text = fs.readFileSync(path.join(root, file), 'utf8')
  assert(!/\b(?:git|registry)\s*=/u.test(text), `Non-registry Cargo dependency: ${file}`)
  for (const [, relative] of text.matchAll(/\bpath\s*=\s*"([^"]+)"/gu)) {
    const resolved = path.resolve(root, path.dirname(file), relative)
    const local = path.relative(root, resolved).split(path.sep).join('/')
    assert(!local.startsWith('../') && !path.isAbsolute(local), `External Cargo path: ${file}`)
    assert(files.includes(local) || files.includes(`${local}/Cargo.toml`), `Untracked Cargo path: ${file}`)
  }
}
for (const file of files.filter(file => file === 'Cargo.lock' || file.endsWith('/Cargo.lock'))) {
  const text = fs.readFileSync(path.join(root, file), 'utf8')
  for (const [, source] of text.matchAll(/^source = "([^"]+)"/gmu)) {
    assert.equal(source, 'registry+https://github.com/rust-lang/crates.io-index', `Non-public Cargo source: ${file}`)
  }
}

const workflowFiles = files.filter((file) => file.startsWith('.github/workflows/'))
for (const file of workflowFiles) {
  const source = fs.readFileSync(path.join(root, file), 'utf8')
  for (const match of source.matchAll(/\buses:\s*[^\s@]+@([^\s#]+)/gu)) {
    assert.match(
      match[1],
      /^[a-f0-9]{40}$/u,
      `${file} must pin ${match[0]} to an immutable commit SHA.`,
    )
  }
}

const releaseWorkflow = fs.readFileSync(
  path.join(root, '.github', 'workflows', 'release.yml'),
  'utf8',
)
assert.equal(releaseWorkflow.match(/release_tag:\s*\n(?:[^\n]*\n)*?\s+default: (\S+)/u)?.[1], `v${packageJson.version}`,
  'Manual release workflow must default to the current package version.')
const [releaseBuildSection, releaseAttestationSection = ''] = releaseWorkflow.split(/\r?\n  attest:\r?\n/u)
assert(!releaseBuildSection.includes('id-token: write'), 'The release build job must not receive an OIDC token.')
assert(!releaseBuildSection.includes('attestations: write'), 'The release build job must not receive attestation write access.')
const attestationDependencies = releaseAttestationSection.match(/^    needs: \[([^\]]+)\]/mu)?.[1].split(',').map(value => value.trim()) ?? []
for (const job of ['checks', 'standalone-tests', 'build', 'deployment', 'portability']) {
  assert(attestationDependencies.includes(job), `Attestation must wait for ${job} verification.`)
}
assert(releaseAttestationSection.includes('id-token: write'), 'The isolated attestation job requires OIDC access.')
assert(releaseAttestationSection.includes('attestations: write'), 'The isolated attestation job requires attestation write access.')

console.log(JSON.stringify({
  status: 'passed',
  version: packageJson.version,
  files: files.length,
  scannedContentFiles: files.length,
  excludedPublicationMaterial: true,
  excludedPrivateData: true,
  excludedExperimentScripts: true,
  pythonPackageIncluded: true,
  publicDependencySources: true,
  immutableWorkflowActions: true,
  isolatedReleaseAttestation: true,
}, null, 2))
