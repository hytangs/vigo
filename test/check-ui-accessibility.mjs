// WCAG 2.2 AA guards that need no browser: theme text contrast (1.4.3),
// icon contrast (1.4.11), route-colour text, and names only on elements
// that can carry one (4.1.2).
import assert from 'node:assert/strict'
import { readFileSync, readdirSync } from 'node:fs'
import path from 'node:path'
import postcss from 'postcss'
import { routingLegTextColor } from '../src/app/presentation.ts'

const root = path.resolve(import.meta.dirname, '..')

function color(value) {
  const text = value.trim()
  const hex = /^#([0-9a-f]{6})$/iu.exec(text)?.[1]
  if (hex) return { r: parseInt(hex.slice(0, 2), 16), g: parseInt(hex.slice(2, 4), 16), b: parseInt(hex.slice(4, 6), 16), a: 1 }
  const parts = /^rgba?\(([^)]+)\)$/u.exec(text)?.[1].split(/[\s,/]+/u).filter(Boolean).map(Number)
  assert.ok(parts && parts.length >= 3, `Unreadable colour ${value}`)
  return { r: parts[0], g: parts[1], b: parts[2], a: parts[3] ?? 1 }
}

const over = (top, bottom) => ({
  r: top.r * top.a + bottom.r * (1 - top.a),
  g: top.g * top.a + bottom.g * (1 - top.a),
  b: top.b * top.a + bottom.b * (1 - top.a),
  a: 1,
})

function luminance({ r, g, b }) {
  const [red, green, blue] = [r, g, b].map((channel) => {
    const value = channel / 255
    return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4
  })
  return 0.2126 * red + 0.7152 * green + 0.0722 * blue
}

function contrast(first, second) {
  const [light, dark] = [luminance(first), luminance(second)].sort((a, b) => b - a)
  return (light + 0.05) / (dark + 0.05)
}

/** Custom properties declared by the rule whose selector list matches exactly. */
function tokens(file, selectors) {
  const found = {}
  postcss.parse(readFileSync(path.join(root, file), 'utf8')).walkRules((rule) => {
    if (rule.parent?.type !== 'root') return
    const list = rule.selector.split(',').map((selector) => selector.trim()).sort().join(',')
    if (list !== [...selectors].sort().join(',')) return
    rule.walkDecls(/^--/u, (declaration) => { found[declaration.prop] = declaration.value })
  })
  assert.ok(Object.keys(found).length, `${file} has no ${selectors.join(', ')} tokens`)
  return found
}

function expectContrast(theme, foreground, backgrounds, minimum) {
  for (const [name, background] of Object.entries(backgrounds)) {
    const value = contrast(color(theme[foreground]), background)
    assert.ok(value >= minimum, `${foreground} ${theme[foreground]} on ${name} is ${value.toFixed(2)}:1, below ${minimum}:1`)
  }
}

// Studio themes: dark tokens apply to every shell, light ones override them.
const studioBase = { ...tokens('src/styles/foundation.css', ['.app-shell']), ...tokens('src/styles/foundation.css', ['.app-shell', '.app-shell.appearance-dark']) }
const studioThemes = {
  dark: studioBase,
  light: { ...studioBase, ...tokens('src/styles/foundation.css', ['.app-shell.appearance-light']) },
}
for (const theme of Object.values(studioThemes)) {
  // Every ink is a background; fills tint the panels and cards (inks 1-3).
  const surfaces = {}
  for (let ink = 0; ink <= 4; ink += 1) {
    const base = color(theme[`--ink-${ink}`])
    surfaces[`--ink-${ink}`] = base
    if (ink < 1 || ink > 3) continue
    for (let fill = 1; fill <= 3; fill += 1) surfaces[`--fill-${fill} on --ink-${ink}`] = over(color(theme[`--fill-${fill}`]), base)
  }
  for (const text of ['--text-1', '--text-2', '--text-3', '--signal-text', '--good', '--watch', '--alert', '--info']) {
    expectContrast(theme, text, surfaces, 4.5)
  }
  // The faintest ink marks icons, separators and disabled controls only.
  expectContrast(theme, '--text-4', surfaces, 3)
  // Text inside a selected segment sits on its thumb.
  for (const text of ['--text-1', '--text-2']) expectContrast(theme, text, { '--seg-thumb': color(theme['--seg-thumb']) }, 4.5)
}

// Text drawn on a route's own colour.
for (let r = 0; r <= 255; r += 17) {
  for (let g = 0; g <= 255; g += 17) {
    for (let b = 0; b <= 255; b += 17) {
      const route = `#${[r, g, b].map((channel) => channel.toString(16).padStart(2, '0')).join('')}`
      const value = contrast(color(routingLegTextColor(route)), color(route))
      assert.ok(value >= 4.5, `Route text on ${route} is ${value.toFixed(2)}:1`)
    }
  }
}
assert.equal(routingLegTextColor('#FFFFFF'), '#000000')
assert.equal(routingLegTextColor('377eb8'), '#000000')
assert.equal(routingLegTextColor('#4daf4a'), '#000000')
assert.equal(routingLegTextColor('#0b3d91'), '#ffffff')

// Documentation guide themes, standalone and embedded in Studio.
const guideLight = tokens('scripts/docs.css', [':root'])
const guideThemes = {
  light: guideLight,
  dark: { ...guideLight, ...tokens('scripts/docs.css', [':root[data-theme="dark"]']) },
  'embedded light': { ...guideLight, ...tokens('scripts/docs.css', [':root[data-embedded]']) },
}
guideThemes['embedded dark'] = { ...guideThemes.dark, ...tokens('scripts/docs.css', [':root[data-embedded]']), ...tokens('scripts/docs.css', [':root[data-embedded][data-theme="dark"]']) }
for (const theme of Object.values(guideThemes)) {
  const backgrounds = Object.fromEntries(['--bg', '--bg-subtle', '--bg-muted', '--surface', '--code-bg'].map((name) => [name, color(theme[name])]))
  for (const text of ['--text-strong', '--text', '--text-soft', '--text-muted']) expectContrast(theme, text, backgrounds, 4.5)
}

// aria-label and aria-labelledby are prohibited on generic, paragraph,
// time and inline text roles: screen readers ignore them there.
const unnamed = /^(?:b|code|div|em|i|kbd|p|small|span|strong|time)$/u
function openingTags(source) {
  const tags = []
  for (const match of source.matchAll(/<([a-z]+)\b/gu)) {
    if (!unnamed.test(match[1])) continue
    let depth = 0
    let quote = ''
    let index = match.index + match[0].length
    for (; index < source.length; index += 1) {
      const character = source[index]
      if (quote) { if (character === quote) quote = ''; continue }
      if (character === '"' || character === "'" || character === '`') quote = character
      else if (character === '{') depth += 1
      else if (character === '}') depth -= 1
      else if (character === '>' && depth === 0) break
    }
    tags.push({ name: match[1], text: source.slice(match.index, index + 1), offset: match.index })
  }
  return tags
}
function sourceFiles(directory) {
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const entryPath = path.join(directory, entry.name)
    return entry.isDirectory() ? sourceFiles(entryPath) : entry.name.endsWith('.tsx') ? [entryPath] : []
  })
}
const misnamed = []
for (const file of sourceFiles(path.join(root, 'src'))) {
  const source = readFileSync(file, 'utf8')
  for (const tag of openingTags(source)) {
    if (!/\saria-label(?:ledby)?=/u.test(tag.text) || /\srole=/u.test(tag.text)) continue
    misnamed.push(`${path.relative(root, file)}:${source.slice(0, tag.offset).split('\n').length} <${tag.name}>`)
  }
}
assert.deepEqual(misnamed, [], 'Give these elements a role that takes a name, or use visible or visually hidden text')

console.log('UI accessibility: Studio and guide theme contrast, route text, icon contrast and element names passed.')
