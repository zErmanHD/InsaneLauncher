import { icons } from './controls'
import { t } from './i18n'
import { formatBytes } from './render'
import type { CatalogMod, DiscoverView, ModProgress } from './types'
import { esc } from './ui'

const categories: Record<string, string> = {
  gameplay: 'Gameplay', vehicles: 'Vehicles', tools: 'Tools', music: 'Music', menus: 'Menus', trainers: 'Menus',
  characters: 'Characters', camera: 'Camera', coop: 'Co-op',
}

/** Adult mods are listed only when asked for, or to remove one that is installed. */
export function filterCatalog(mods: CatalogMod[], search: string, filter: string, adult: boolean): CatalogMod[] {
  const words = search.toLowerCase().split(/\s+/).filter(Boolean)
  return mods
    .filter(mod => {
      if (mod.adult && !adult && !mod.installed) return false
      if (filter === 'installed' ? !mod.installed
        : filter === 'updates' ? !mod.update && !mod.broken
          : filter !== 'all' && !mod.category.some(id => id === filter || (!!categories[id] && categories[id] === categories[filter]))) return false
      const text = `${mod.name} ${mod.author} ${mod.summary}`.toLowerCase()
      return words.every(word => text.includes(word))
    })
    .sort((a, b) => (b.downloads ?? 0) - (a.downloads ?? 0) || a.name.localeCompare(b.name))
}

const blockedText = {
  installer: 'Has its own installer, which the launcher does not run. Install it from its page.',
  setup: 'Needs setup steps the launcher does not do. Install it from its page.',
  included: 'VISE already includes it.',
  hook: 'Not compatible with VISE: it needs a newer ViceHook than the one VISE brings.',
  needs: 'Needs another mod that cannot be installed here.',
}

/** What the player agrees to before a mod that brings programs is installed. */
export function programWarning(mod: CatalogMod): string {
  return `<p>${esc(t('{0} contains programs (.exe) that it uses while you play. They can do anything on your PC.', mod.name))}</p>
    ${mod.programs?.length ? `<p><bdi>${mod.programs.map(esc).join(', ')}</bdi></p>` : ''}
    <p>${esc(t('The launcher checks that they are the listed files, not that they are safe, and never starts them itself. Continue only if you trust the author.'))}</p>`
}

export function adultWarning(): string {
  return `<p>${esc(t('These mods contain nudity or sexual content between fictional adults. Insane does not make or endorse them.'))}</p>
    <p>${esc(t('Continue only if you are 18 or older.'))}</p>`
}

function card(mod: CatalogMod, view: DiscoverView): string {
  const working = view.working === mod.id
  const off = view.locked || !!view.working ? 'disabled' : ''
  const button = (action: string, label: string, primary = false) =>
    `<button type="button" id="mod-${action}-${esc(mod.id)}" class="btn sm${primary ? ' primary' : ''}" data-action="catalog-${action}" data-mod="${esc(mod.id)}"
      aria-label="${esc(`${label}: ${mod.name}`)}" ${action === 'page' ? '' : off}>${esc(label)}</button>`
  const install = !mod.installable ? ''
    : !mod.installed ? button('install', t('Install'), true)
      : mod.broken ? button('install', t('Repair'), true)
        : mod.update ? button('install', t('Update'), true) : ''
  const facts = [
    mod.installed && mod.installed !== mod.version ? `${mod.installed} → ${mod.version}` : mod.version,
    mod.size ? formatBytes(mod.size) : '',
    mod.downloads ? t('{0} downloads', mod.downloads.toLocaleString()) : '',
  ].filter(Boolean)
  const badge = mod.broken ? t('Needs repair') : mod.installed ? t('Installed') : mod.works ? t('Reported working') : ''
  return `<article class="catalog-card${mod.installed ? ' is-installed' : ''}">
    <div class="catalog-shot" aria-hidden="true"><b>${esc(mod.name.slice(0, 1).toUpperCase())}</b>${mod.image && !mod.adult
      ? `<img src="${esc(mod.image)}" alt="" loading="lazy" decoding="async" referrerpolicy="no-referrer">` : ''}</div>
    <div class="catalog-text">
      <h2><bdi>${esc(mod.name)}</bdi>${mod.adult ? '<span class="catalog-badge warn">18+</span>' : ''}${badge ? `<span class="catalog-badge${mod.broken ? ' warn' : ''}">${esc(badge)}</span>` : ''}</h2>
      ${mod.author ? `<small><bdi>${esc(mod.author)}</bdi></small>` : ''}
      <p dir="auto">${esc(mod.summary)}</p>
      <small>${facts.map(esc).join(' · ')}</small>
      ${mod.needs.length && mod.installable ? `<small>${esc(t('Also installs {0}', mod.needs.join(', ')))}</small>` : ''}
      ${mod.blocked && !mod.installed ? `<small>${esc(t(blockedText[mod.blocked]))}</small>` : ''}
      ${mod.programs && mod.installable ? `<small>${esc(t('Contains programs (.exe)'))}</small>` : ''}
      ${mod.start.length && (mod.installable || mod.installed) ? `<small>${esc(t('Start it yourself from the mods folder: {0}', mod.start.join(', ')))}</small>` : ''}
      ${mod.howTo ? `<details><summary>${esc(t('How to use'))}</summary><p dir="auto">${esc(mod.howTo)}</p></details>` : ''}
    </div>
    <div class="catalog-buttons">${working
      ? `<span class="catalog-progress" role="status">${esc(progressText(view.progress))}</span>`
      : install + (mod.installed ? button('remove', t('Remove')) : '') + (mod.homepage ? button('page', t('Mod page')) : '')}</div>
  </article>`
}

export function progressText(progress: ModProgress | undefined): string {
  if (!progress?.total) return t('Working…')
  return `${progress.name} ${Math.floor(progress.done / progress.total * 100)}%`
}

export function renderCatalogResults(view: DiscoverView): string {
  if (!view.catalog) return ''
  const mods = filterCatalog(view.catalog.mods, view.search, view.filter, view.adult)
  return mods.length ? mods.map(mod => card(mod, view)).join('') : `<p class="mod-note">${esc(t('No mods match.'))}</p>`
}

export function renderDiscover(view: DiscoverView): string {
  const { catalog } = view
  const refresh = `<button type="button" class="btn" id="catalog-refresh" data-action="catalog-refresh" ${view.working ? 'disabled' : ''}>${icons.refresh}${esc(t('Refresh'))}</button>`
  const present = new Set(catalog?.mods.flatMap(mod => mod.category))
  const updates = catalog?.mods.filter(mod => mod.update || mod.broken).length ?? 0
  const options: [string, string][] = [
    ['all', t('All')],
    ['installed', t('Installed')],
    ['updates', `${t('Updates')} (${updates})`],
    // Two ids may share a name: only the first is offered.
    ...Object.entries(categories).filter(([id, label], i, all) => present.has(id) && all.findIndex(c => c[1] === label && present.has(c[0])) === i)
      .map(([id, label]): [string, string] => [id, t(label)]),
  ]
  return `<div class="mods-page catalog">
    <div class="page-head">
      <div><h1>${esc(t('Discover mods'))}</h1>
        <p>${esc(t('Mods are made by other people and most are untested with Insane. Save your game first.'))}</p></div>
      ${refresh}
    </div>
    ${view.error ? `<p class="callout" role="alert">${esc(view.error)}</p>` : ''}
    ${catalog?.stale ? `<p class="callout" role="status">${esc(t('The list could not be refreshed. This is the last one downloaded.'))}</p>` : ''}
    ${catalog ? `<div class="catalog-tools">
      <input type="search" id="catalog-search" value="${esc(view.search)}" placeholder="${esc(t('Search mods…'))}" aria-label="${esc(t('Search mods…'))}" autocomplete="off">
      <select id="catalog-filter" class="select-native" aria-label="${esc(t('Category'))}">${options.map(([id, label]) =>
        `<option value="${id}"${view.filter === id ? ' selected' : ''}>${esc(label)}</option>`).join('')}</select>
      <button type="button" class="btn" id="catalog-adult" data-action="catalog-adult" aria-pressed="${view.adult}">${esc(view.adult ? t('Hide 18+ mods') : t('Show 18+ mods'))}</button>
    </div>
    <div id="catalog-results" class="catalog-grid">${renderCatalogResults(view)}</div>
    <p class="mod-note">${esc(t('Mod list by aVIary. Files come from each author and are checked before they are installed.'))}</p>`
    : view.error ? '' : `<p class="mod-note" role="status">${esc(t('Loading the mod list…'))}</p>`}
  </div>`
}
