import { confirmAction } from '../confirm'
import { adultWarning, programWarning, progressText, renderCatalogResults, renderDiscover } from '../discover'
import { setNotice } from '../feedback'
import { t } from '../i18n'
import { renderMods, type ModChange, type ModList } from '../mods'
import { saveConfig } from '../persistence'
import { el, isBusyProcess } from '../render'
import { state } from '../state'
import type { Catalog, DiscoverView } from '../types'
import { type Page, views } from '../views'
import { invoke } from '@tauri-apps/api/core'
import { open } from '@tauri-apps/plugin-dialog'

function modsLocked(): boolean {
  return state.modsBusy || isBusyProcess() || state.stopping || state.runtimeBusy || state.updateInstalling
}

async function refreshMods(): Promise<void> {
  const id = ++state.modsRequest
  const root = state.config.paths.larpExe
  const extra = state.config.paths.modsDir
  try {
    const next = await invoke<ModList>('list_mods', { config: state.config })
    if (id !== state.modsRequest || root !== state.config.paths.larpExe || extra !== state.config.paths.modsDir) return
    state.mods = next
    if (state.tab === 'Mods') views.renderPane()
  } catch (error) {
    if (id === state.modsRequest && state.tab === 'Mods') setNotice(error, true)
  }
}

async function changeMods(action: () => Promise<unknown>): Promise<void> {
  if (modsLocked()) { views.renderPane(); return }
  state.modsBusy = true
  ++state.modsRequest
  const focusId = document.activeElement?.id
  if (state.tab === 'Mods') views.renderPane()
  try {
    await action()
  } catch (error) {
    setNotice(error, true)
  } finally {
    state.modsBusy = false
    state.runtimeAuto?.settled()
    await refreshMods()
    if (state.tab === 'Mods' && focusId && document.activeElement === document.body) el(focusId)?.focus({ preventScroll: true })
  }
}

async function setMod(change: ModChange, enabled: boolean): Promise<void> {
  switch (change.kind) {
    case 'native': {
      const previous = state.config.launch.disableNativeMods
      state.config.launch.disableNativeMods = !enabled
      try { await saveConfig('Native mods') }
      catch (error) { state.config.launch.disableNativeMods = previous; throw error }
      break
    }
    case 'spotify': {
      const previous = state.config.launch.spotifyRadio
      state.config.launch.spotifyRadio = enabled
      try { await saveConfig('Spotify Radio') }
      catch (error) { state.config.launch.spotifyRadio = previous; throw error }
      break
    }
    case 'file':
      await invoke('toggle_mod', { config: state.config, path: change.path, enabled })
      break
    case 'vise':
      await invoke('toggle_vise', { config: state.config, enabled })
      break
    case 'plugin':
    case 'script':
      await invoke('toggle_vise_item', { config: state.config, kind: change.kind, name: change.name, enabled })
  }
}

async function chooseModFolder(clear: boolean): Promise<void> {
  const old = state.config.paths.modsDir
  const selected = clear ? '' : await open({ directory: true, multiple: false, defaultPath: old || undefined })
  if (typeof selected !== 'string') return
  state.config.paths.modsDir = selected ? await invoke<string>('check_mods_dir', { config: state.config, path: selected }) : ''
  try { await saveConfig('Extra mods folder') }
  catch (error) { state.config.paths.modsDir = old; throw error }
}

const discovering = () => state.tab === 'Mods' && state.subTab === 'Discover'

function discoverView(): DiscoverView {
  return { ...state.discover, locked: modsLocked() }
}

async function loadCatalog(refresh = false): Promise<void> {
  const view = state.discover
  view.error = ''
  try {
    view.catalog = await invoke<Catalog>('mod_catalog', { config: state.config, refresh })
  } catch (error) {
    view.error = String(error)
  }
  if (discovering()) views.renderPane()
}

export function redrawCatalog(): void {
  const results = el('catalog-results')
  if (results) results.innerHTML = renderCatalogResults(discoverView())
}

export function drawModProgress(): void {
  const line = document.querySelector('.catalog-progress')
  if (line) line.textContent = progressText(state.discover.progress)
}

async function changeCatalogMod(command: 'install_catalog_mod' | 'remove_catalog_mod', id: string): Promise<void> {
  const view = state.discover
  if (view.working || modsLocked()) return
  const mod = view.catalog?.mods.find(mod => mod.id === id)
  const programs = command === 'install_catalog_mod' && !!mod?.programs
  if (programs && (!await confirmAction(t('This mod contains programs'), programWarning(mod), t('Install')) || view.working || modsLocked())) return
  view.working = id
  view.progress = undefined
  setNotice()
  await changeMods(async () => {
    try { await invoke(command, { config: state.config, id, programs }) }
    finally {
      view.working = ''
      await loadCatalog()
    }
  })
}

function renderModsPage(): string {
  if (state.subTab === 'Discover') return renderDiscover(discoverView())
  return renderMods(
    state.mods,
    state.config.paths.modsDir,
    state.config.launch.disableNativeMods,
    modsLocked(),
    state.config.launch.spotifyRadio ?? true,
  )
}

function wireModKeys(): void {
  for (const row of document.querySelectorAll<HTMLElement>('.mods-page .mod-row')) {
    row.onkeydown = event => {
      if (event.key === 'ArrowLeft' || event.key === 'ArrowRight' || event.key === 'Enter') {
        event.preventDefault()
        row.querySelector('input')?.click()
      } else if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
        event.preventDefault()
        const controls = [...document.querySelectorAll<HTMLInputElement>('.mods-page [data-mod]:enabled')]
        const index = controls.indexOf(event.target as HTMLInputElement)
        controls[(index + (event.key === 'ArrowUp' ? -1 : 1) + controls.length) % controls.length]?.focus()
      }
    }
  }
}

const modsPage: Page = {
  render: renderModsPage, restoreFocus: true, mounted: wireModKeys,
}

async function runModAction(name: string, triggerBtn?: HTMLButtonElement): Promise<void> {
  const id = triggerBtn?.dataset.mod ?? ''
  switch (name) {
    case 'catalog-refresh':
      await loadCatalog(true)
      break
    case 'catalog-install':
      await changeCatalogMod('install_catalog_mod', id)
      break
    case 'catalog-remove':
      await changeCatalogMod('remove_catalog_mod', id)
      break
    case 'catalog-adult':
      if (!state.discover.adult && !await confirmAction(t('Mods for adults (18+)'), adultWarning(), t('I am 18 or older'))) break
      state.discover.adult = !state.discover.adult
      if (discovering()) views.renderPane()
      break
    case 'catalog-page':
      try { await invoke('open_mod_page', { id }) }
      catch (error) { setNotice(error, true) }
      break
    case 'mods-refresh':
      await refreshMods()
      break
    case 'mods-open':
      await invoke('open_mods_folder', { config: state.config, kind: triggerBtn?.dataset.folder })
      break
    case 'mods-clear':
    case 'mods-browse':
      await changeMods(() => chooseModFolder(name === 'mods-clear'))
      break
  }
}

export { changeMods, loadCatalog, modsPage, refreshMods, runModAction, setMod }
