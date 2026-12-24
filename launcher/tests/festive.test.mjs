import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { registerHooks } from 'node:module'
import test from 'node:test'

registerHooks({
  resolve(specifier, context, next) {
    return next(specifier.startsWith('.') && !specifier.endsWith('.ts') ? specifier + '.ts' : specifier, context)
  },
})
const { festiveSeason, readFestive, writeFestive } = await import('../src/festive.ts')

test('the decorations run from 1 December to 6 January', () => {
  for (const [month, day, on] of [[10, 30, false], [11, 1, true], [11, 31, true], [0, 6, true], [0, 7, false], [6, 24, false]]) {
    assert.equal(festiveSeason(new Date(2026, month, day, 12)), on, `${month + 1}/${day}`)
  }
})

test('the switch is on until turned off, and is kept', () => {
  const values = new Map()
  globalThis.localStorage = { getItem: k => values.get(k) ?? null, setItem: (k, v) => values.set(k, v), removeItem: k => values.delete(k) }
  assert.equal(readFestive(), true)
  writeFestive(false)
  assert.equal(readFestive(), false)
  writeFestive(true)
  assert.equal(readFestive(), true)
  assert.equal(values.size, 0)
})

test('the decorations move whatever the system animation setting is', () => {
  const css = name => readFileSync(new URL(`../src/${name}`, import.meta.url), 'utf8')
  assert.doesNotMatch(css('festive.css'), /prefers-reduced-motion/)
  assert.match(css('style.css'), /:where\(:not\(\.festive-flake, \.festive-santa, \.festive-glow\)\)/)
})
