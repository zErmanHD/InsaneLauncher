import { invoke } from '@tauri-apps/api/core'
import { confirmAction } from '../confirm'
import { icons } from '../controls'
import { setNotice } from '../feedback'
import { t } from '../i18n'
import { el, tx } from '../render'
import { state } from '../state'
import type { AchievementFilter, AchievementItem, AchievementsSummary } from '../types'
import { esc } from '../ui'
import { type Page, views } from '../views'

function formatUnlockDate(unixSecs: number): string {
  if (!unixSecs) return ''
  try {
    return new Date(unixSecs * 1000).toLocaleDateString(undefined, {
      year: 'numeric',
      month: 'short',
      day: 'numeric',
    })
  } catch {
    return ''
  }
}

function updateAchievementsBadge(): void {
  const badge = el('nav-badge-achievements')
  const tab = el('tab-Achievements')
  if (!badge || !tab) return
  const summary = state.achievements
  if (!summary || summary.total <= 0) {
    badge.hidden = true
    badge.textContent = ''
    tab.title = t('Achievements')
    tab.removeAttribute('aria-description')
    return
  }
  const text = `${summary.unlocked}/${summary.total}`
  badge.hidden = false
  badge.textContent = text
  badge.classList.toggle('is-complete', summary.unlocked >= summary.total)
  const detail = `${summary.unlocked}/${summary.total} · ${summary.gamerscoreUnlocked}/${summary.gamerscoreTotal} G`
  tab.title = `${t('Achievements')} · ${detail}`
  tab.setAttribute('aria-description', detail)
}

async function refreshAchievements(): Promise<void> {
  const dataDir = state.config?.paths?.dataDir
  if (!dataDir) return
  const req = ++state.achievementsRequest
  try {
    const next = await invoke<AchievementsSummary>('achievements_list', { dataDir })
    if (req !== state.achievementsRequest || dataDir !== state.config.paths.dataDir) return
    state.achievements = next
    updateAchievementsBadge()
    if (state.tab === 'Achievements') views.renderPane()
  } catch (error) {
    if (req === state.achievementsRequest && state.tab === 'Achievements') {
      setNotice(error, true)
    }
  }
}

function filterItems(items: AchievementItem[]): AchievementItem[] {
  const query = state.achievementsSearch.trim().toLowerCase()
  return items.filter(item => {
    if (state.achievementsFilter === 'unlocked' && !item.unlocked) return false
    if (state.achievementsFilter === 'locked' && item.unlocked) return false
    if (!query) return true
    return (
      item.name.toLowerCase().includes(query) ||
      item.description.toLowerCase().includes(query) ||
      item.id.toLowerCase().includes(query)
    )
  })
}

function renderItem(item: AchievementItem, busy: boolean): string {
  const date = item.unlocked ? formatUnlockDate(item.unlockedAt) : ''
  const actionLabel = item.unlocked ? tx('Lock') : tx('Unlock')
  const hiddenTag = item.hidden ? `<span class="ach-tag">${tx('Secret')}</span>` : ''
  const dateHtml = date ? `<span class="ach-date">${esc(date)}</span>` : ''
  const gsHtml = item.gamerscore > 0 ? `<span class="ach-gs">${item.gamerscore} G</span>` : ''
  return `
    <article class="ach-row${item.unlocked ? ' is-unlocked' : ''}">
      <div class="ach-icon" aria-hidden="true">${icons.trophy}</div>
      <div class="ach-body">
        <div class="ach-head">
          <strong class="ach-name">${esc(item.name)}</strong>
          ${hiddenTag}
          ${dateHtml}
        </div>
        <p class="ach-desc">${esc(item.description)}</p>
      </div>
      <div class="ach-actions">
        ${gsHtml}
        <button type="button" class="btn sm${item.unlocked ? '' : ' ghost'}"
          data-action="achievements-toggle" data-ach-id="${esc(item.id)}" data-ach-next="${item.unlocked ? 'false' : 'true'}"
          ${busy ? 'disabled' : ''}>${actionLabel}</button>
      </div>
    </article>`
}

function renderAchievementsPage(): string {
  const summary = state.achievements
  const busy = state.achievementsBusy
  const unlocked = summary?.unlocked ?? 0
  const total = summary?.total ?? 55
  const gsUnlocked = summary?.gamerscoreUnlocked ?? 0
  const gsTotal = summary?.gamerscoreTotal ?? 1000
  const percent = summary?.percent ?? 0
  const items = summary ? filterItems(summary.items) : []

  const filterBtn = (id: AchievementFilter, label: string, count: number) => `
    <button type="button" class="seg-btn" role="radio" data-action="achievements-filter"
      data-ach-filter="${id}" aria-checked="${state.achievementsFilter === id}"
      tabindex="${state.achievementsFilter === id ? 0 : -1}">${label} (${count})</button>`

  const lockedCount = Math.max(0, total - unlocked)

  return `
    <section class="achievements-page">
      <div class="ach-summary">
        <div class="ach-summary-main">
          <div class="ach-summary-icon" aria-hidden="true">${icons.trophy}</div>
          <div class="ach-summary-stats">
            <div class="ach-summary-numbers">
              <span class="ach-big">${unlocked} / ${total}</span>
              <span class="ach-percent">${percent}%</span>
              <span class="ach-gs-total">${tx('Gamerscore')}: <strong>${gsUnlocked} / ${gsTotal} G</strong></span>
            </div>
            <div class="ach-progress-track" role="progressbar" aria-valuenow="${percent}" aria-valuemin="0" aria-valuemax="100">
              <div class="ach-progress-fill" style="width:${percent}%"></div>
            </div>
          </div>
        </div>
        <div class="ach-summary-controls">
          <button type="button" class="btn sm" data-action="achievements-refresh" ${busy ? 'disabled' : ''}>${icons.refresh}<span>${tx('Refresh')}</span></button>
          <button type="button" class="btn sm" data-action="achievements-toggle-sync" aria-expanded="${state.achievementsSyncOpen}" ${busy ? 'disabled' : ''}>${icons.download}<span>${tx('Sync OpenXBL')}</span></button>
          <button type="button" class="btn sm ghost" data-action="achievements-reset" ${busy || unlocked === 0 ? 'disabled' : ''}>${icons.trash}<span>${tx('Reset progress')}</span></button>
        </div>
      </div>

      ${state.achievementsSyncOpen ? `
        <div class="ach-sync-panel">
          <p class="ach-sync-note">${tx('Enter an OpenXBL API key to download official Xbox titles and descriptions.')}</p>
          <div class="ach-sync-row">
            <input type="password" class="input" id="achievements-api-key"
              value="${esc(state.achievementsApiKey)}" placeholder="${tx('OpenXBL API key')}"
              aria-label="${tx('OpenXBL API key')}" autocomplete="off" spellcheck="false" ${busy ? 'disabled' : ''}>
            <button type="button" class="btn sm primary" data-action="achievements-sync"
              ${busy || !state.achievementsApiKey.trim() ? 'disabled' : ''}>${tx('Sync catalog')}</button>
          </div>
        </div>` : ''}

      <div class="ach-toolbar">
        <div class="segmented" role="radiogroup" aria-label="${tx('Achievements')}">
          ${filterBtn('all', tx('All'), total)}
          ${filterBtn('unlocked', tx('Unlocked'), unlocked)}
          ${filterBtn('locked', tx('Locked'), lockedCount)}
        </div>
        <div class="ach-search-wrap">
          <span class="ach-search-icon" aria-hidden="true">${icons.search}</span>
          <input type="search" class="input ach-search" id="achievements-search"
            value="${esc(state.achievementsSearch)}" placeholder="${tx('Search achievements…')}"
            aria-label="${tx('Search achievements…')}" autocomplete="off">
        </div>
      </div>

      <div class="ach-list" id="achievements-list">
        ${items.length
          ? items.map(item => renderItem(item, busy)).join('')
          : `<p class="ach-empty">${tx('No achievements match this filter.')}</p>`}
      </div>
    </section>`
}

function redrawAchievementList(): void {
  const listEl = el('achievements-list')
  if (!listEl || !state.achievements) return
  const items = filterItems(state.achievements.items)
  listEl.innerHTML = items.length
    ? items.map(item => renderItem(item, state.achievementsBusy)).join('')
    : `<p class="ach-empty">${tx('No achievements match this filter.')}</p>`
}

async function runAchievementAction(name: string, triggerBtn?: HTMLButtonElement): Promise<void> {
  const dataDir = state.config.paths.dataDir
  switch (name) {
    case 'achievements-refresh':
      await refreshAchievements()
      break
    case 'achievements-filter': {
      const next = (triggerBtn?.dataset.achFilter ?? 'all') as AchievementFilter
      state.achievementsFilter = next
      views.renderPane()
      break
    }
    case 'achievements-toggle-sync':
      state.achievementsSyncOpen = !state.achievementsSyncOpen
      views.renderPane()
      if (state.achievementsSyncOpen) el('achievements-api-key')?.focus()
      break
    case 'achievements-toggle': {
      const id = triggerBtn?.dataset.achId
      if (!id || state.achievementsBusy) return
      const unlocked = triggerBtn?.dataset.achNext === 'true'
      state.achievementsBusy = true
      views.renderPane()
      try {
        state.achievements = await invoke<AchievementsSummary>('achievements_set_unlocked', {
          dataDir,
          id,
          unlocked,
        })
        updateAchievementsBadge()
      } catch (error) {
        setNotice(error, true)
      } finally {
        state.achievementsBusy = false
        views.renderPane()
      }
      break
    }
    case 'achievements-sync': {
      const apiKey = state.achievementsApiKey.trim()
      if (!apiKey || state.achievementsBusy) return
      state.achievementsBusy = true
      views.renderPane()
      try {
        state.achievements = await invoke<AchievementsSummary>('achievements_sync_openxbl', {
          dataDir,
          apiKey,
        })
        state.achievementsApiKey = ''
        state.achievementsSyncOpen = false
        updateAchievementsBadge()
        setNotice(t('Catalog synced from OpenXBL.'))
      } catch (error) {
        setNotice(error, true)
      } finally {
        state.achievementsBusy = false
        views.renderPane()
      }
      break
    }
    case 'achievements-reset': {
      if (state.achievementsBusy) return
      const confirmed = await confirmAction(
        t('Reset progress'),
        tx('Reset all achievements for this profile?'),
        t('Reset'),
      )
      if (!confirmed) return
      state.achievementsBusy = true
      views.renderPane()
      try {
        state.achievements = await invoke<AchievementsSummary>('achievements_reset', { dataDir })
        updateAchievementsBadge()
        setNotice(t('Achievement progress reset.'))
      } catch (error) {
        setNotice(error, true)
      } finally {
        state.achievementsBusy = false
        views.renderPane()
      }
      break
    }
  }
}

const achievementsPage: Page = {
  render: renderAchievementsPage,
  restoreFocus: true,
}

export {
  achievementsPage,
  redrawAchievementList,
  refreshAchievements,
  runAchievementAction,
  updateAchievementsBadge,
}
