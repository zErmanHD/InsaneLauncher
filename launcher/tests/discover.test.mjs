import assert from 'node:assert/strict'
import { registerHooks } from 'node:module'
import test from 'node:test'

registerHooks({
  resolve(specifier, context, next) {
    return next(specifier.startsWith('.') && !/\.\w+$/.test(specifier) ? specifier + '.ts' : specifier, context)
  },
})
const { filterCatalog, programWarning, progressText, renderDiscover } = await import('../src/discover.ts')

const mod = over => ({
  id: 'a', name: 'A', author: 'x', homepage: true, license: null, category: ['tools'], summary: 'fast', howTo: '', image: null,
  version: '2.0', released: '', size: 2048, downloads: 5, works: false, installable: true, needs: [], installed: null,
  update: false, broken: false, blocked: null, programs: null, start: [], adult: false, ...over,
})
const view = (mods, over) => ({ catalog: { generated: '', stale: false, mods }, search: '', filter: 'all', working: '', progress: undefined, error: '', locked: false, adult: false, ...over })
const actions = html => [...html.matchAll(/data-action="catalog-(\w+)" data-mod/g)].map(m => m[1])

test('the list is searched, filtered and led by the most downloaded', () => {
  const mods = [mod(), mod({ id: 'b', name: 'B', downloads: 9, category: ['trainers'] }), mod({ id: 'c', name: 'C', installed: '1', update: true, category: ['menus'] })]
  const ids = (search, filter) => filterCatalog(mods, search, filter, false).map(m => m.id)
  assert.deepEqual(ids('', 'all'), ['b', 'a', 'c'])
  assert.deepEqual(ids('FAST a', 'tools'), ['a'])
  assert.deepEqual(ids('', 'menus'), ['b', 'c'])
  assert.deepEqual(ids('', 'installed'), ['c'])
  assert.deepEqual(ids('', 'updates'), ['c'])
})

test('a card offers what its mod allows, and its text cannot add markup', () => {
  assert.deepEqual(actions(renderDiscover(view([mod()]))), ['install', 'page'])
  assert.deepEqual(actions(renderDiscover(view([mod({ installable: false, blocked: 'installer' })]))), ['page'])
  assert.deepEqual(actions(renderDiscover(view([mod({ installed: '2.0' })]))), ['remove', 'page'])
  assert.deepEqual(actions(renderDiscover(view([mod({ installed: '1.0', update: true })]))), ['install', 'remove', 'page'])
  assert.deepEqual(actions(renderDiscover(view([mod()], { working: 'a' }))), [])
  const html = renderDiscover(view([mod({ name: '<img src=x>', summary: '"><script>', howTo: '<b>', author: '<i>', image: 'https://x/"onload="' })]))
  assert.doesNotMatch(html, /<img src=x>|<script>|<i>|"onload="/)
  assert.equal(progressText({ name: 'VISE', done: 1, total: 4 }), 'VISE 25%')
})

test('adult mods wait for consent, and programs are named first', () => {
  const adult = mod({ adult: true, image: 'https://x/a.png' })
  assert.deepEqual(filterCatalog([adult], '', 'all', false), [])
  assert.equal(filterCatalog([mod({ adult: true, installed: '1' })], '', 'all', false).length, 1, 'it can be removed')
  const html = renderDiscover(view([adult], { adult: true }))
  assert.match(html, />18\+</)
  assert.doesNotMatch(html, /a\.png/)
  assert.match(programWarning(mod({ name: '<b>', programs: ['helper.exe'] })), /&lt;b&gt;[^]*helper\.exe/)
})
