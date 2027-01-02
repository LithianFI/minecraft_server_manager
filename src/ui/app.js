// ─── State ───────────────────────────────────────────────────────────────────
const instances  = new Map()   // id → InstanceInfo
const logs       = new Map()   // id → [{line, timestamp}]
const backups    = new Map()   // id → [BackupInfo]
const modsData       = new Map()   // id → { mods: [], updates: null }
const datapacksData  = new Map()   // id → { datapacks: [], updates: null }
let   detailId   = null        // the server on screen
let   _opensNewServer = false  // a modpack import was started here; show its server once added
let   logPinned  = true
let   logFilter  = 'all'
let   logSearch  = ''
let   logRegex   = false

// ─── Command history & macros ─────────────────────────────────────────────────
let cmdHistory    = JSON.parse(localStorage.getItem('cmd_history') || '[]')
let cmdHistoryPos = -1
let cmdMacros     = JSON.parse(localStorage.getItem('cmd_macros')  || '[]')
let macrosOpen    = false

// ─── Toasts ───────────────────────────────────────────────────────────────────
let _toastId = 0

// ─── Boot ─────────────────────────────────────────────────────────────────────
window.addEventListener('DOMContentLoaded', () => { setupSSE(); loadSession() })

// ─── Session ─────────────────────────────────────────────────────────────────
async function loadSession() {
  try {
    const s = await api('GET', '/api/session')
    document.getElementById('btn-logout').classList.toggle('hidden', !s.auth_enabled)
  } catch { /* api() already redirects to /login when logged out */ }
}

async function logout() {
  try { await api('POST', '/api/logout') } finally { location.href = '/login' }
}

// ─── SSE ─────────────────────────────────────────────────────────────────────
function setupSSE() {
  const es = new EventSource('/events')
  es.onmessage = (e) => {
    try { handleEvent(JSON.parse(e.data)) } catch { /* ignore malformed */ }
  }
  // EventSource reconnects automatically on error; if that's because the session
  // expired, loadSession() gets a 401 and api() sends us to the login page
  es.onerror = () => loadSession()
}

function handleEvent(ev) {
  switch (ev.type) {
    case 'init':
      instances.clear()
      ev.instances.forEach(i => instances.set(i.id, i))
      instancesReady = true
      renderDiskBanner(ev.low_disks)
      loadCloudStatus()
      renderServerList()
      refreshDetail(instances.get(detailId))
      applyRoute()
      break

    case 'log_history':
      logs.set(ev.instance_id, ev.lines)
      if (detailId === ev.instance_id) renderLogs()
      break

    case 'log_line': {
      const buf = logs.get(ev.instance_id) ?? []
      if (buf.length >= 1000) buf.shift()
      buf.push({ line: ev.line, timestamp: ev.timestamp })
      logs.set(ev.instance_id, buf)
      if (detailId === ev.instance_id) appendLogLine(ev.line, ev.timestamp)
      break
    }

    case 'state_changed': {
      const inst = instances.get(ev.instance_id)
      if (!inst) break
      const prevStatus = inst.status
      inst.status = ev.status
      if (ev.status === 'starting') inst.started_at = Math.floor(Date.now() / 1000)
      if (ev.status !== 'running') {
        inst.ram_mb  = null
        inst.tps     = null
        inst.cpu_pct = null
        inst.players = []
      }
      renderServerList()
      // The open server's buttons depend on whether another one is running
      refreshDetail(instances.get(detailId))
      onPowerStatus(ev.instance_id, ev.status)
      if (ev.status === 'crashed') {
        showToast(inst.display_name, 'Server crashed', 'error')
      } else if (ev.status === 'running' && prevStatus === 'starting') {
        showToast(inst.display_name, 'Server started', 'success')
      }
      break
    }

    case 'crash_detected':
    case 'crash_cleared': {
      const inst = instances.get(ev.instance_id)
      if (!inst) break
      inst.last_crash = ev.type === 'crash_detected' ? ev.summary : null
      if (detailId === ev.instance_id) refreshCrashPanel(inst)
      break
    }

    case 'player_joined': {
      const inst = instances.get(ev.instance_id)
      if (!inst || inst.players.includes(ev.player)) break
      inst.players.push(ev.player)
      if (detailId === ev.instance_id) refreshPlayers(inst)
      else showToast(ev.player + ' joined', inst.display_name, 'info', 4000)
      break
    }

    case 'player_left': {
      const inst = instances.get(ev.instance_id)
      if (!inst) break
      inst.players = inst.players.filter(p => p !== ev.player)
      if (detailId === ev.instance_id) refreshPlayers(inst)
      else showToast(ev.player + ' left', inst.display_name, 'info', 4000)
      break
    }

    case 'backup_done': {
      if (ev.instance_id === detailId) {
        setBackupMsg(`Backup created (${fmtSize(ev.size_bytes)})`, 'success')
        setBackupBusy(false)
        loadBackups(detailId)
      }
      showToast(instances.get(ev.instance_id)?.display_name ?? ev.instance_id, `Backup created · ${fmtSize(ev.size_bytes)}`, 'success')
      break
    }

    case 'backup_failed': {
      if (ev.instance_id === detailId) {
        setBackupMsg(`Backup failed: ${ev.error}`, 'error')
        setBackupBusy(false)
      }
      showToast(instances.get(ev.instance_id)?.display_name ?? ev.instance_id, `Backup failed: ${ev.error}`, 'error')
      break
    }

    case 'backup_checked':
      if (ev.instance_id === detailId) loadBackups(detailId)
      break
    case 'backup_warning':
      showToast(instances.get(ev.instance_id)?.display_name ?? ev.instance_id, ev.message, 'warning', 20000)
      break
    case 'cloud_changed':
      loadCloudStatus()
      break

    case 'metrics': {
      const inst = instances.get(ev.instance_id)
      if (!inst) break
      inst.ram_mb = ev.ram_mb
      if (ev.tps != null) inst.tps = ev.tps
      if (ev.cpu_pct != null) inst.cpu_pct = ev.cpu_pct
      if (detailId === ev.instance_id) refreshTiles(inst)
      break
    }

    case 'auto_restarting': {
      const inst = instances.get(ev.instance_id)
      if (detailId === ev.instance_id) {
        const ts = Math.floor(Date.now() / 1000)
        appendLogLine(`[MSM] Auto-restarting… (attempt ${ev.attempt}/${ev.max_attempts})`, ts)
      }
      showToast(inst?.display_name ?? ev.instance_id, `Auto-restarting… (${ev.attempt}/${ev.max_attempts})`, 'warning')
      break
    }

    case 'update_log':
      if (ev.instance_id === _updateId) appendUpdateLog(ev.message)
      break
    case 'update_phase':
      if (ev.instance_id === _updateId) renderUpdatePhase(ev.phase)
      break
    case 'update_done': {
      const inst = instances.get(ev.instance_id)
      if (inst) {
        inst.minecraft_version = ev.minecraft_version
        inst.loader_version    = ev.loader_version
      }
      onUpdateFinished(ev.instance_id, null)
      break
    }
    case 'update_failed':
      onUpdateFinished(ev.instance_id, ev.error)
      break

    case 'low_disks':
      renderDiskBanner(ev.disks)
      break

    case 'instance_updated': {
      const inst = ev.instance
      instances.set(inst.id, inst)
      renderServerList()
      if (detailId === inst.id) refreshDetail(inst)
      break
    }

    case 'instance_added': {
      instances.set(ev.instance.id, ev.instance)
      logs.set(ev.instance.id, [])
      renderServerList()
      if (_opensNewServer) { _opensNewServer = false; navigate(ev.instance.id, 'overview') }
      else applyRoute()
      break
    }

    case 'instance_removed':
      onInstanceRemoved(ev.instance_id)
      break

    case 'setup_log':
      appendSetupLog(ev.message)
      break
    case 'setup_done':
      onSetupDone(ev.server_path, ev.java_path)
      break
    case 'setup_failed':
      onSetupFailed(ev.error)
      break

    case 'modpack_log':
      if (!document.getElementById('ftb-step-2').classList.contains('hidden')) {
        appendFtbLog(ev.message)
      } else {
        appendImportLog(ev.message)
      }
      break
    case 'modpack_done':
      if (!document.getElementById('ftb-step-2').classList.contains('hidden')) {
        onFtbDone()
      } else {
        onModpackDone()
      }
      break
    case 'modpack_failed':
      if (!document.getElementById('ftb-step-2').classList.contains('hidden')) {
        onFtbFailed(ev.error)
      } else {
        onModpackFailed(ev.error)
      }
      break
  }
}

// ─── Navigation ───────────────────────────────────────────────────────────────
// The address is #/<server>/<page>[/<section>], so back, forward and refresh all work.
const PAGES            = ['overview', 'console', 'players', 'content', 'backups', 'settings']
const CONTENT_SECTIONS = ['mods', 'datapacks', 'files']
const PHONE_LAYOUT     = matchMedia('(max-width: 820px)')

let currentPage    = null
let currentSection = 'mods'   // open section of the Content page
let instancesReady = false    // the first list of servers has arrived

function pageHash(id, page, section) {
  return `#/${encodeURIComponent(id)}/${page}${page === 'content' ? '/' + section : ''}`
}

function navigate(id, page = currentPage ?? 'overview', section = currentSection) {
  const hash = pageHash(id, page, section)
  if (location.hash === hash) applyRoute()
  else location.hash = hash
}

function goPage(page, section) {
  if (detailId) navigate(detailId, page, section)
}

function parseRoute() {
  const [id, page, section] = location.hash.replace(/^#\/?/, '').split('/').map(part => {
    try { return decodeURIComponent(part) } catch { return '' }
  })
  return {
    id:      instances.has(id) ? id : defaultServerId(),
    page:    PAGES.includes(page) ? page : 'overview',
    section: CONTENT_SECTIONS.includes(section) ? section : currentSection,
  }
}

function defaultServerId() {
  const last = localStorage.getItem('last_server')
  return (activeInstance() ?? instances.get(last) ?? sortedInstances()[0])?.id ?? null
}

async function applyRoute() {
  if (!instancesReady) return
  document.getElementById('empty-state').classList.toggle('hidden', instances.size > 0)
  document.getElementById('view-server').classList.toggle('hidden', instances.size === 0)
  if (instances.size === 0) { detailId = null; currentPage = null; return }

  let route = parseRoute()
  const isSameSection = route.page !== 'content' || route.section === currentSection
  if (route.id === detailId && route.page === currentPage && isSameSection) return

  if (hasUnsavedEdits(route)) {
    // Stay put, address included, until the user has decided
    history.replaceState(null, '', pageHash(detailId, currentPage, currentSection))
    if (!await confirmDiscardEdits()) return
    clearUnsavedEdits()
  }
  history.replaceState(null, '', pageHash(route.id, route.page, route.section))
  if (route.id !== detailId) selectServer(route.id)
  showPage(route.page, route.section)
}

function hasUnsavedEdits(route) {
  const leavesServer = route.id !== detailId
  return (settingsAreDirty() && (leavesServer || route.page !== 'settings')) || (filesDirty() && leavesServer)
}

function confirmDiscardEdits() {
  return askConfirm({
    title: 'Discard unsaved changes?',
    body: settingsAreDirty() ? 'Your changes to the settings haven\'t been saved.' : `Your changes to ${_filesPath} haven't been saved.`,
    action: 'Discard',
    isDanger: true,
  })
}

function clearUnsavedEdits() {
  clearSettingsDirty()
  if (_filesPath !== null) showFile(null, '')
}

function selectServer(id) {
  detailId = id
  localStorage.setItem('last_server', id)
  logPinned = true
  logFilter = 'all'
  logSearch = ''
  logRegex  = false
  document.getElementById('log-search').value = ''
  document.getElementById('mod-search').value = ''
  document.getElementById('btn-regex').classList.remove('active')
  document.querySelectorAll('.log-filter-btn').forEach(b => b.classList.toggle('active', b.dataset.level === 'all'))
  for (const msgId of ['mods-status-msg', 'datapacks-status-msg', 'backup-status-msg', 'players-msg']) {
    document.getElementById(msgId).classList.add('hidden')
  }
  setBackupBusy(false)
  renderServerList()
  refreshDetail(instances.get(id))
  renderLogs()
  renderBackups()
  loadBackups(id)
  fetchBackupConfig(id)
  loadMods(id)
  loadDatapacks(id)
  loadPlayerData(id)
}

function showPage(page, section) {
  currentPage = page
  if (page === 'content') currentSection = section
  const panel = { console: 'logs', content: currentSection }[page] ?? page
  document.querySelectorAll('.tab-panel').forEach(p => p.classList.toggle('hidden', p.id !== 'tab-' + panel))
  document.querySelectorAll('[data-page]').forEach(b => {
    const isCurrent = b.dataset.page.split(' ').includes(page)
    b.classList.toggle('active', isCurrent)
    if (isCurrent) b.setAttribute('aria-current', 'page')
    else b.removeAttribute('aria-current')
  })
  document.getElementById('content-seg').classList.toggle('hidden', page !== 'content')
  document.querySelectorAll('[data-sub]').forEach(b => b.classList.toggle('active', b.dataset.sub === currentSection))

  if (panel === 'overview')  loadStats(detailId)
  if (panel === 'logs')      renderLogs()   // scrolling to the end needs a visible log
  if (panel === 'players')   loadPlayerData(detailId)
  if (panel === 'backups')   renderBackups()
  if (panel === 'mods')      renderMods()
  if (panel === 'datapacks') renderDatapacks()
  if (panel === 'files')     openFilesTab(detailId)
  if (panel === 'settings')  { showSettingsGroup(_settingsGroup); loadSettings(detailId) }
}

window.addEventListener('hashchange', applyRoute)

// ─── Dialogs and menus ────────────────────────────────────────────────────────
function icon(name) {
  return `<svg class="icon" aria-hidden="true"><use href="#i-${name}"/></svg>`
}

function closeOnBackdropClick(dialog) {
  dialog.addEventListener('click', e => {
    const box = dialog.getBoundingClientRect()
    const isInside = e.clientX >= box.left && e.clientX <= box.right && e.clientY >= box.top && e.clientY <= box.bottom
    // Keyboard clicks on a button have no position, but never target the dialog itself
    if (e.target === dialog && !isInside) dialog.close()
  })
}

window.addEventListener('DOMContentLoaded', () => document.querySelectorAll('dialog').forEach(closeOnBackdropClick))

// The other dialogs are plain overlays; Escape does the same as their close button
document.addEventListener('keydown', (e) => {
  if (e.key !== 'Escape' || e.defaultPrevented || document.querySelector('dialog[open]')) return
  const overlay = document.querySelector('.modal-backdrop:not(.hidden), .wl-drawer:not(.hidden)')
  overlay?.querySelector('.btn-close')?.click()
})

/** Asks the user to confirm; resolves to whether they did. */
function askConfirm({ title, body, action, isDanger = false }) {
  const dialog = document.getElementById('confirm-dialog')
  if (dialog.open) return Promise.resolve(false)   // one question at a time
  const ok     = document.getElementById('confirm-ok')
  document.getElementById('confirm-title').textContent = title
  document.getElementById('confirm-body').textContent  = body
  ok.textContent = action
  ok.className   = isDanger ? 'btn-danger' : 'btn-primary'
  dialog.returnValue = ''
  return new Promise(resolve => {
    dialog.addEventListener('close', () => resolve(dialog.returnValue === 'ok'), { once: true })
    dialog.showModal()
  })
}

/**
 * Opens a menu: next to `anchor` on wide screens, at the bottom of the screen on phones.
 * items: { label, onSelect, lead?, hint?, href?, isDanger?, isDisabled? }; `lead` is HTML.
 */
function openMenu(anchor, title, items) {
  const dialog = document.getElementById('menu-dialog')
  dialog.innerHTML = `<h2 class="menu-title">${esc(title)}</h2>`
  for (const item of items) {
    const el = document.createElement(item.href ? 'a' : 'button')
    el.className = 'menu-item' + (item.isDanger ? ' danger' : '')
    el.innerHTML = `${item.lead ?? ''}<span class="grow">${esc(item.label)}${item.hint ? `<span class="menu-hint">${esc(item.hint)}</span>` : ''}</span>`
    if (item.href) { el.href = item.href; if (item.download) el.download = item.download; else { el.target = '_blank'; el.rel = 'noopener' } }
    else el.disabled = !!item.isDisabled
    el.onclick = () => { dialog.close(); item.onSelect?.() }
    dialog.appendChild(el)
  }
  dialog.style.cssText = ''
  dialog.showModal()
  if (anchor && !PHONE_LAYOUT.matches) placeMenu(dialog, anchor)
}

function placeMenu(dialog, anchor) {
  const margin = 12
  const at  = anchor.getBoundingClientRect()
  const fit = (wanted, size, available) => Math.max(margin, Math.min(wanted, available - size - margin))
  dialog.style.margin = '0'
  dialog.style.left = fit(at.left, dialog.offsetWidth, innerWidth) + 'px'
  dialog.style.top  = fit(at.bottom + 6, dialog.offsetHeight, innerHeight) + 'px'
}

function openServerMenu(anchor) {
  const inst = instances.get(detailId)
  if (!inst) return
  // Copying or deleting a running server's files isn't safe
  const stoppedOnly = isStopped(inst) ? {} : { isDisabled: true, hint: 'Stop the server first' }
  openMenu(anchor, inst.display_name, [
    { label: 'Update version', onSelect: () => openUpdateModal('version') },
    { label: 'Share mods with players', onSelect: openShareModal },
    { label: 'Duplicate', onSelect: openDuplicateModal, ...stoppedOnly },
    { label: 'Delete server…', onSelect: openDeleteModal, isDanger: true, ...stoppedOnly },
  ])
}

// The sidebar has the same list on wide screens
function openServerSwitcher() {
  if (!PHONE_LAYOUT.matches) return
  openMenu(null, 'Servers', [
    ...sortedInstances().map(inst => ({
      label: inst.display_name, hint: statusLabel(inst.status), lead: serverIconHTML(inst.id),
      onSelect: () => navigate(inst.id),
    })),
    { label: 'Add server', lead: icon('plus'), onSelect: openAddServer },
  ])
}

function openMoreMenu(anchor) {
  const canLogOut = !document.getElementById('btn-logout').classList.contains('hidden')
  openMenu(anchor, 'More', [
    { label: 'Backups',            lead: icon('backup'),   onSelect: () => goPage('backups') },
    { label: 'Settings',           lead: icon('settings'), onSelect: () => goPage('settings') },
    { label: 'Whitelist and bans', lead: icon('shield'),   onSelect: openWhitelist },
    { label: 'Discord',            lead: icon('bell'),     onSelect: openDiscordNotifyModal },
    { label: 'Cloud backups',      lead: icon('cloud'),    onSelect: openCloudModal },
    { label: 'Add server',         lead: icon('plus'),     onSelect: openAddServer },
    ...(canLogOut ? [{ label: 'Log out', lead: icon('logout'), onSelect: logout }] : []),
  ])
}

function openAddServer() {
  document.getElementById('add-server-dialog').showModal()
}

function startAddServer(openForm) {
  document.getElementById('add-server-dialog').close()
  openForm()
}

// ─── Server list ──────────────────────────────────────────────────────────────
function sortedInstances() {
  return [...instances.values()].sort((a, b) => a.display_name.localeCompare(b.display_name))
}

/** The server that is up; only one can be at a time. */
function activeInstance() {
  return [...instances.values()].find(i => i.status === 'running' || i.status === 'starting')
}

function isStopped(inst) {
  return inst.status === 'stopped' || inst.status === 'crashed'
}

function renderServerList() {
  document.getElementById('server-list').innerHTML = sortedInstances().map(inst => `
    <button class="side-btn server-item ${inst.id === detailId ? 'active' : ''}" onclick="navigate(${jsArg(inst.id)})" ${inst.id === detailId ? 'aria-current="true"' : ''}>
      <span class="server-icon">${serverIconHTML(inst.id)}</span>
      <span class="server-item-text"><span class="server-item-name">${esc(inst.display_name)}</span>${statusHTML(inst)}</span>
      ${updateBadgeHTML(inst)}
    </button>`).join('')
  for (const id of instances.keys()) probeServerIcon(id)
}

function updateBadgeHTML(inst) {
  // All mods count as one, like in the list on the Overview page
  const count = foundUpdates(inst).length
  return count ? `<span class="update-badge" title="Updates available" aria-label="Updates available">${count}</span>` : ''
}

function statusHTML(inst) {
  return `<span class="status status-${esc(inst.status)}">${statusLabel(inst.status)}</span>`
}

// Block colours: top, left, right, left edge, right edge
const BLOCK_COLORS = [
  ['#83b84f', '#7b5539', '#5f4029', '#6da23f', '#578332'],  // grass
  ['#c9a2ef', '#8d5fc0', '#6b429b', '#b184e0', '#8d5fc0'],  // amethyst
  ['#f0dfa8', '#d1b87a', '#b0965a', '#e0ca90', '#c4aa6c'],  // sandstone
  ['#a9d8ea', '#6fb1cc', '#4d8fac', '#8cc8de', '#6aabc6'],  // ice
  ['#e58a7a', '#a8483c', '#82342b', '#cc6c5c', '#a8483c'],  // netherrack
  ['#c9ccd1', '#8b8f96', '#6b6f75', '#adb1b7', '#8b8f96'],  // stone
]

function hashText(text) {
  return [...text].reduce((hash, char) => (hash * 31 + char.charCodeAt(0)) >>> 0, 0)
}

function blockSVG(id) {
  const [top, left, right, leftEdge, rightEdge] = BLOCK_COLORS[hashText(id) % BLOCK_COLORS.length]
  return `<svg viewBox="0 0 40 40" aria-hidden="true">
    <path fill="${top}" d="M20 3l16 8-16 8-16-8z"/><path fill="${left}" d="M4 11l16 8v18L4 29z"/><path fill="${right}" d="M36 11l-16 8v18l16-8z"/>
    <path fill="${leftEdge}" d="M4 11l16 8v5l-4-2v3l-4-2v-3l-4-2v3l-4-2z"/><path fill="${rightEdge}" d="M36 11l-16 8v5l4-2v3l4-2v-3l4-2v3l4-2z"/></svg>`
}

const _hasServerIcon = new Map()   // id → whether the server has its own server-icon.png

function serverIconHTML(id) {
  return _hasServerIcon.get(id) ? `<img src="/api/instances/${encodeURIComponent(id)}/icon" alt="">` : blockSVG(id)
}

function probeServerIcon(id) {
  if (_hasServerIcon.has(id)) return
  _hasServerIcon.set(id, false)
  const img = new Image()
  img.onload = () => {
    _hasServerIcon.set(id, true)
    renderServerList()
    if (id === detailId) document.getElementById('server-icon').innerHTML = serverIconHTML(id)
  }
  img.src = `/api/instances/${encodeURIComponent(id)}/icon`
}

// ─── Server header and overview ───────────────────────────────────────────────
function refreshDetail(inst) {
  if (!inst) return
  document.title = `${inst.display_name} · MSM`
  document.getElementById('detail-name').textContent = inst.display_name
  document.getElementById('server-icon').innerHTML   = serverIconHTML(inst.id)
  const status = document.getElementById('detail-badge')
  status.className   = 'status status-' + inst.status
  status.textContent = statusLabel(inst.status)

  document.querySelectorAll('[data-server-actions]').forEach(el => { el.innerHTML = serverActionsHTML(inst) })
  document.getElementById('btn-detail-delete').disabled = !isStopped(inst)

  refreshServerMeta(inst)
  refreshTiles(inst)
  renderOnlinePlayers(inst)
  refreshCrashPanel(inst)
  refreshUpdatesPanel(inst)
}

function refreshServerMeta(inst) {
  const loader = LOADER_NAMES[inst.loader] ?? ''
  const uptime = inst.status === 'running' && inst.started_at ? `up ${fmtDuration(Date.now() / 1000 - inst.started_at)}` : null
  const meta = [uptime, `${loader} ${inst.minecraft_version}`.trim()].filter(Boolean).join(' · ')
  document.getElementById('detail-version').innerHTML =
    `${esc(meta)}<span class="desktop-only"> · port ${esc(inst.port)}</span>`
}

function serverActionsHTML(inst) {
  const id = jsArg(inst.id)
  if (inst.status === 'starting' || inst.status === 'stopping') return `<button disabled>${statusLabel(inst.status)}…</button>`
  if (inst.status === 'running') {
    return `<button onclick="doRestart(${id})">${icon('restart')}Restart</button>
            <button class="btn-danger" onclick="doStop(${id})">${icon('stop')}Stop</button>`
  }
  return `<button class="btn-primary" onclick="doStart(${id})">${icon('play')}${activeInstance() ? 'Switch to this server' : 'Start'}</button>`
}

function refreshTiles(inst) {
  const isRunning = inst.status === 'running'
  const set = (id, value, unit = '', cls = '') => {
    const el = document.getElementById(id)
    el.className = cls
    el.innerHTML = value == null ? '–' : `${esc(value)}${unit ? `<small> ${unit}</small>` : ''}`
  }
  set('tile-players', isRunning ? inst.players.length : null)
  set('tile-tps', inst.tps?.toFixed(1), '', inst.tps == null ? '' : tpsClass(inst.tps))
  set('tile-ram', inst.ram_mb == null ? null : (inst.ram_mb / 1024).toFixed(1), 'GB')
  set('tile-cpu', inst.cpu_pct == null ? null : Math.round(inst.cpu_pct), '%')
  document.getElementById('tile-ram-label').textContent =
    inst.max_ram_mb ? `Memory, server limit ${+(inst.max_ram_mb / 1024).toFixed(1)} GB` : 'Memory'
}

function tpsClass(tps) {
  if (tps >= 18) return ''
  return tps >= 14 ? 'warn' : 'bad'
}

// Keeps the uptime and charts current while the page is open
const OVERVIEW_REFRESH_MS = 60_000
setInterval(() => {
  const inst = instances.get(detailId)
  if (!inst || document.hidden) return
  refreshServerMeta(inst)
  if (currentPage === 'overview') loadStats(detailId)
}, OVERVIEW_REFRESH_MS)

function refreshCrashPanel(inst) {
  const panel = document.getElementById('crash-panel')
  const c = inst?.last_crash
  panel.classList.toggle('hidden', !c)
  if (!c) return
  const when = new Date(c.time * 1000).toLocaleString()
  const rows = [
    c.description    && `<div class="crash-desc">${esc(c.description)}</div>`,
    c.exception      && `<code class="crash-exception">${esc(c.exception)}</code>`,
    c.suspected_mods && `<div class="crash-suspects"><span>Suspected mods</span> ${esc(c.suspected_mods)}</div>`,
  ].filter(Boolean).join('')
  const report = c.report_file
    ? `<a class="btn-outline crash-report-link" href="/api/instances/${encodeURIComponent(inst.id)}/crash-report" target="_blank" rel="noopener">View report</a>`
    : `<span class="crash-no-report">No crash report was written. See the console.</span>`
  panel.innerHTML = `
    <div class="crash-head">
      <span class="crash-title">Last crash</span>
      <span class="crash-time">${esc(when)}</span>
      ${report}
    </div>
    ${rows}`
}

// ─── Available updates and disk space ─────────────────────────────────────────
const MAX_NAMED_UPDATES = 3
// This many mods with updates suggest a modpack that MSM doesn't know about
const LIKELY_PACK_UPDATES = 20

function nameSome(names) {
  const rest = names.length - MAX_NAMED_UPDATES
  return rest > 1 ? `${names.slice(0, MAX_NAMED_UPDATES).join(', ')} and ${rest} more` : names.join(', ')
}

/** The updates as lines to show: { title, detail, dialog }, with mods and datapacks grouped. */
function foundUpdates(inst) {
  const ofKind = kind => inst.available_updates.filter(u => u.kind === kind)
  const grouped = (kind, dialog) => {
    const names = ofKind(kind).map(u => u.name)
    return names.length ? [{ title: `${names.length} ${kind}${names.length === 1 ? '' : 's'}`, detail: nameSome(names), dialog }] : []
  }
  return [
    ...[...ofKind('pack'), ...ofKind('loader')].map(u => ({ title: u.name, detail: `${u.from} → ${u.to}`, dialog: 'version' })),
    ...grouped('mod', 'mods'),
    ...grouped('datapack', 'datapacks'),
  ]
}

function refreshUpdatesPanel(inst) {
  const panel = document.getElementById('updates-panel')
  const found = foundUpdates(inst)
  panel.classList.toggle('hidden', found.length === 0)
  const row = (title, detail, button) => `<div class="row">
    <div class="row-main"><div class="row-title">${esc(title)}</div><div class="row-sub">${esc(detail)}</div></div>${button}</div>`
  const rows = found.map(u => row(u.title, u.detail, `<button class="btn-outline" onclick="openFoundUpdates(this, '${u.dialog}')">Update…</button>`))
  const isLikelyPack = !inst.pack_source && inst.available_updates.filter(u => u.kind === 'mod').length >= LIKELY_PACK_UPDATES
  if (isLikelyPack) {
    rows.unshift(row('Is this server from an FTB modpack?', 'Choose the pack, and MSM looks for new pack versions instead of single mods.',
      '<button class="btn-outline" onclick="openFtbLink()">Choose pack…</button>'))
  }
  panel.innerHTML = `<h2>Updates available</h2><div class="rows">${rows.join('')}</div>`
}

async function openFtbLink() {
  await openUpdateModal('version')
  el$('update-ftb-link').open = true
  el$('update-ftb-term').focus()
}

async function openFoundUpdates(btn, dialog) {
  if (dialog === 'version') return openUpdateModal('version')
  // The dialog lists what the page's own check found
  const id = detailId
  btn.disabled = true
  await (dialog === 'mods' ? doCheckUpdates() : doCheckDatapackUpdates())
  btn.disabled = false
  if (detailId !== id) return
  const updates = (dialog === 'mods' ? modsData : datapacksData).get(id)?.updates
  if (updates?.length) openUpdateModal(dialog)
  else goPage('content', dialog)   // shows what the check said
}

function renderDiskBanner(disks) {
  const banner = document.getElementById('disk-banner')
  banner.classList.toggle('hidden', disks.length === 0)
  banner.innerHTML = disks.map(d => `<div>${icon('warning')}<span><b>Low disk space:</b> ${fmtSize(d.free_bytes)} free of ${fmtSize(d.total_bytes)} (${esc(d.path)}). Backups and updates that don't fit are refused.</span></div>`).join('')
}

// ─── Player rows and actions ──────────────────────────────────────────────────
const SKIN_TONES  = ['#d6a37e', '#b57b55', '#8a5a3c']
const HAIR_COLORS = ['#4a2f1b', '#c9853a', '#2a2a2c', '#7a7d82']

function faceSVG(name) {
  const hash = hashText(name)
  const skin = SKIN_TONES[hash % SKIN_TONES.length]
  const hair = HAIR_COLORS[(hash >>> 4) % HAIR_COLORS.length]
  return `<svg class="face" viewBox="0 0 8 8" shape-rendering="crispEdges" aria-hidden="true"><path fill="${skin}" d="M0 0h8v8H0z"/><path fill="${hair}" d="M0 0h8v2H0zM0 2h1v1H0zM7 2h1v1H7z"/><path fill="#fff" d="M1 4h2v1H1zM5 4h2v1H5z"/><path fill="#3b4f9c" d="M2 4h1v1H2zM5 4h1v1H5z"/><path fill="#6b3f2a" d="M3 6h2v1H3z"/></svg>`
}

function playerRowHTML(key, name, detail = '') {
  return `<div class="row">
    ${faceSVG(name)}
    <div class="row-main"><div class="row-title">${esc(name)}</div>${detail ? `<div class="row-sub">${detail}</div>` : ''}</div>
    <button class="btn-icon" onclick="openPlayerMenu(${jsArg(key)}, this)" aria-label="Actions for ${esc(name)}">${icon('dots')}</button>
  </div>`
}

function renderOnlinePlayers(inst) {
  const names = [...inst.players].sort((a, b) => a.localeCompare(b))
  const html  = names.map(name => playerRowHTML(name, name)).join('')
    || `<p class="empty-note">${inst.status === 'running' ? 'Nobody is online.' : 'The server is not running.'}</p>`
  document.getElementById('overview-players').innerHTML = html
  document.getElementById('players-online').innerHTML   = html
}

/** `key` is a player's name or, for saved players without a known name, their UUID. */
function openPlayerMenu(key, anchor) {
  const inst  = instances.get(detailId)
  const saved = (savedPlayers.get(detailId) ?? []).find(p => p.uuid === key || p.name === key)
  const name  = saved ? saved.name : key
  const isRunning = inst.status === 'running'
  const act = (action) => () => playerAction(inst.id, name, action)
  const items = []
  if (saved) {
    items.push({ label: 'View inventory', onSelect: () => openInventory(saved.uuid) })
    items.push({
      label: 'Move to spawn', onSelect: () => movePlayerToSpawn(saved),
      // A running server would overwrite the change
      ...(isStopped(inst) ? {} : { isDisabled: true, hint: 'Stop the server first' }),
    })
  }
  if (name && isRunning) {
    items.push({ label: 'Make operator', onSelect: act('op') }, { label: 'Remove operator', onSelect: act('deop') })
    if (inst.players.includes(name)) items.push({ label: 'Kick', onSelect: act('kick'), isDanger: true })
  }
  if (name) items.push({ label: 'Ban…', onSelect: () => confirmBanPlayer(name), isDanger: true })
  openMenu(anchor, name ?? key, items)
}

async function playerAction(instanceId, player, action) {
  const done = { kick: 'was kicked', op: 'is now an operator', deop: 'is no longer an operator' }[action]
  try {
    await api('POST', `/api/instances/${instanceId}/players/${encodeURIComponent(player)}/${action}`)
    showToast(`${player} ${done}`, '', 'success', 3000)
  } catch (e) {
    showToast(`Couldn't change ${player}`, e.message, 'error')
  }
}

async function confirmBanPlayer(name) {
  const isConfirmed = await askConfirm({
    title: `Ban ${name}?`,
    body: 'They can\'t join any of your servers until you unban them.',
    action: 'Ban player',
    isDanger: true,
  })
  if (!isConfirmed) return
  try {
    await api('POST', '/api/bans/players', { username: name })
    showToast(`${name} was banned`, '', 'success')
  } catch (e) {
    showToast(`Couldn't ban ${name}`, e.message, 'error')
  }
}

// ─── Files (config editor) ────────────────────────────────────────────────────
let _filesInstance = null
let _filesDir      = ''
let _filesPath     = null
let _filesOriginal = ''

function filesDirty() {
  return _filesPath !== null && document.getElementById('files-text').value !== _filesOriginal
}

async function confirmDiscardFile() {
  return !filesDirty() || askConfirm({
    title: 'Discard unsaved changes?', body: `Your changes to ${_filesPath} haven't been saved.`, action: 'Discard', isDanger: true,
  })
}

function openFilesTab(id) {
  if (_filesInstance !== id) {
    _filesInstance = id
    _filesDir = ''
    showFile(null, '')
  }
  loadFilesDir(_filesDir)
}

async function loadFilesDir(dir) {
  const id = detailId
  const list = document.getElementById('files-list')
  list.innerHTML = '<div class="files-empty">Loading…</div>'
  let entries
  try {
    entries = await api('GET', `/api/instances/${id}/files?path=${encodeURIComponent(dir)}`)
  } catch (e) {
    list.innerHTML = `<div class="files-empty files-error">${esc(e.message)}</div>`
    return
  }
  if (detailId !== id) return
  _filesDir = dir
  renderFilesCrumbs(dir)
  if (!entries.length) {
    list.innerHTML = `<div class="files-empty">${dir ? 'This folder is empty.' : 'No config folders found yet — they appear after the server has started once.'}</div>`
    return
  }
  list.innerHTML = entries.map((e, i) => `
    <button class="files-item ${e.is_dir ? 'is-dir' : ''} ${e.path === _filesPath ? 'active' : ''}" data-i="${i}">
      ${icon(e.is_dir ? 'folder' : 'file')}
      <span class="files-name">${esc(e.name)}</span>
      ${e.is_dir ? '' : `<span class="files-size">${fmtSize(e.size)}</span>`}
    </button>`).join('')
  list.querySelectorAll('.files-item').forEach(btn => {
    const entry = entries[Number(btn.dataset.i)]
    btn.onclick = () => entry.is_dir ? loadFilesDir(entry.path) : openFile(entry.path)
  })
}

function renderFilesCrumbs(dir) {
  const parts = dir ? dir.split('/') : []
  const crumbs = [`<button class="files-crumb" data-path="">server</button>`]
  parts.forEach((p, i) => {
    crumbs.push(`<button class="files-crumb" data-path="${esc(parts.slice(0, i + 1).join('/'))}">${esc(p)}</button>`)
  })
  const nav = document.getElementById('files-crumbs')
  nav.innerHTML = crumbs.join('<span class="files-crumb-sep">/</span>')
  nav.querySelectorAll('.files-crumb').forEach(b => { b.onclick = () => loadFilesDir(b.dataset.path) })
}

async function openFile(path) {
  if (path === _filesPath || !await confirmDiscardFile()) return
  const id = detailId
  try {
    const text = await apiText('GET', `/api/instances/${id}/files/content?path=${encodeURIComponent(path)}`)
    if (detailId !== id) return
    showFile(path, text)
    document.querySelectorAll('#files-list .files-item').forEach(b =>
      b.classList.toggle('active', b.querySelector('.files-name')?.textContent === path.split('/').pop()))
  } catch (e) {
    setFilesMsg(e.message, 'error')
  }
}

function showFile(path, text) {
  _filesPath = path
  _filesOriginal = text
  const ta = document.getElementById('files-text')
  ta.value = text
  ta.disabled = path === null
  document.getElementById('files-current').textContent = path ?? 'No file open'
  document.getElementById('files-msg').classList.add('hidden')
  onFileEdited()
}

function onFileEdited() {
  const dirty = filesDirty()
  document.getElementById('files-dirty').classList.toggle('hidden', !dirty)
  document.getElementById('btn-files-save').disabled = !dirty
  document.getElementById('btn-files-revert').disabled = !dirty
}

async function revertFile() {
  if (_filesPath !== null && await confirmDiscardFile()) showFile(_filesPath, _filesOriginal)
}

async function saveFile() {
  if (!filesDirty()) return
  const btn = document.getElementById('btn-files-save')
  const text = document.getElementById('files-text').value
  btn.disabled = true
  try {
    await apiText('PUT', `/api/instances/${detailId}/files/content?path=${encodeURIComponent(_filesPath)}`, text)
    _filesOriginal = text
    onFileEdited()
    const running = ['running', 'starting'].includes(instances.get(detailId)?.status)
    setFilesMsg(running ? 'Saved — restart the server to apply.' : 'Saved.', 'success')
  } catch (e) {
    btn.disabled = false
    setFilesMsg('Save failed: ' + e.message, 'error')
  }
}

function setFilesMsg(text, type) {
  const el = document.getElementById('files-msg')
  el.textContent = text
  el.className = 'mods-msg ' + type
}

document.addEventListener('keydown', (e) => {
  if ((e.ctrlKey || e.metaKey) && e.key === 's' && document.activeElement?.id === 'files-text') {
    e.preventDefault()
    saveFile()
  }
})
window.addEventListener('beforeunload', (e) => { if (filesDirty() || settingsAreDirty()) e.preventDefault() })

// ─── Share mods with players ──────────────────────────────────────────────────
let _share = null

async function openShareModal() {
  if (!detailId) return
  document.getElementById('share-modal-backdrop').classList.remove('hidden')
  document.getElementById('share-error').classList.add('hidden')
  document.getElementById('share-mods').innerHTML = ''
  await shareRequest('GET', `/api/instances/${detailId}/distribution`)
}

function closeShareModal() {
  document.getElementById('share-modal-backdrop').classList.add('hidden')
}

async function shareRequest(method, path, body) {
  const id = detailId
  const errEl = document.getElementById('share-error')
  errEl.classList.add('hidden')
  document.getElementById('share-summary').innerHTML = '<span class="field-hint">Working out what players need… (the first time can take a moment)</span>'
  try {
    const status = await api(method, path, body)
    if (detailId === id) renderShare(status)
  } catch (e) {
    errEl.textContent = e.message
    errEl.classList.remove('hidden')
    document.getElementById('share-summary').innerHTML = ''
  }
}

function toggleShare(enabled) {
  shareRequest('POST', `/api/instances/${detailId}/distribution`, { enabled })
}

async function newShareLink() {
  const isConfirmed = await askConfirm({
    title: 'Create a new link?',
    body: 'The current link stops working. Prism instances players already imported stop updating until they download the instance again from the new link.',
    action: 'Create new link',
    isDanger: true,
  })
  if (!isConfirmed) return
  shareRequest('POST', `/api/instances/${detailId}/distribution`, { enabled: true, new_link: true })
}

function setShareMod(key, include) {
  shareRequest('POST', `/api/instances/${detailId}/distribution/mods`, { key, include })
}

function shareBaseUrl(s) {
  if (s.public_url) return s.public_url.replace(/\/$/, '')
  if (s.pack_port) return `${location.protocol}//${location.hostname}:${s.pack_port}`
  return location.origin
}

function copyShareUrl(btn) {
  navigator.clipboard.writeText(document.getElementById('share-url').textContent)
    .then(() => { btn.textContent = 'Copied'; setTimeout(() => { btn.textContent = 'Copy' }, 1500) })
    .catch(() => {})
}

function renderShare(s) {
  _share = s
  document.getElementById('share-enabled').checked = s.enabled
  document.getElementById('share-body').classList.toggle('hidden', !s.enabled)
  if (!s.enabled) { document.getElementById('share-summary').innerHTML = ''; return }

  const url = shareBaseUrl(s) + s.join_path
  document.getElementById('share-url').textContent = url
  document.getElementById('share-open').href = url
  document.getElementById('share-url-hint').textContent = s.public_url ? '' :
    'This link uses the address you opened the dashboard on, so it only works where that address does. For players outside your network, forward a port and set [web] public_url (and pack_port to expose only the player pages).'

  if (s.error) {
    document.getElementById('share-summary').innerHTML = `<span class="files-error">Couldn't build the mod list: ${esc(s.error)}</span>`
    return
  }
  const set = s.set
  const included = set.mods.filter(m => m.included).length
  const loader = set.loader ? `${LOADER_NAMES[set.loader] ?? set.loader} ${set.loader_version ?? ''}` : 'Vanilla'
  document.getElementById('share-summary').innerHTML =
    `<b>${included}</b> of ${set.mods.length} mods go to players${set.file_count ? ` · <b>${set.file_count}</b> config files from the modpack` : ''} · MC ${esc(set.minecraft)} · ${esc(loader)}`

  document.getElementById('share-mods').innerHTML = set.mods.map((m, i) => `
    <div class="share-mod ${m.included ? '' : 'excluded'}">
      <input type="checkbox" data-i="${i}" ${m.included ? 'checked' : ''} title="${m.included ? 'Sent to players' : 'Not sent to players'}">
      <div class="share-mod-main">
        <div class="share-mod-name">${esc(m.name)} <span class="mod-tag">${m.origin === 'pack' ? 'modpack' : 'server'}</span></div>
        <div class="share-mod-reason">${esc(m.reason)}${m.overridden ? ` · <button class="share-reset" data-reset="${i}">use MSM's choice</button>` : ''}</div>
      </div>
    </div>`).join('')
  document.querySelectorAll('#share-mods input[data-i]').forEach(cb => {
    cb.onchange = () => {
      const m = set.mods[Number(cb.dataset.i)]
      setShareMod(m.key, cb.checked === m.auto ? null : cb.checked)
    }
  })
  document.querySelectorAll('#share-mods [data-reset]').forEach(b => {
    b.onclick = () => setShareMod(set.mods[Number(b.dataset.reset)].key, null)
  })
}

// ─── Players (saved player data) ──────────────────────────────────────────────
function prettyId(id) {
  const [ns, path] = id.includes(':') ? id.split(':') : ['minecraft', id]
  const name = path.split(/[_/]/).filter(Boolean).map(w => w[0].toUpperCase() + w.slice(1)).join(' ')
  return { name, mod: ns === 'minecraft' ? null : ns }
}

function prettyDimension(dim) {
  if (!dim) return 'Unknown'
  const known = { 'minecraft:overworld': 'Overworld', 'minecraft:the_nether': 'The Nether', 'minecraft:the_end': 'The End' }
  if (known[dim]) return known[dim]
  const { name, mod } = prettyId(dim)
  return mod ? `${name} (${mod})` : name
}

const savedPlayers = new Map()   // id → players with saved data

async function loadPlayerData(id) {
  const el = document.getElementById('players-list')
  if (!savedPlayers.has(id)) el.innerHTML = '<p class="empty-note">Loading…</p>'
  try {
    savedPlayers.set(id, await api('GET', `/api/instances/${id}/playerdata`))
  } catch (e) {
    if (detailId === id) el.innerHTML = `<p class="empty-note">${esc(e.message)}</p>`
    return
  }
  if (detailId === id) renderSavedPlayers()
}

function refreshPlayers(inst) {
  refreshTiles(inst)
  renderOnlinePlayers(inst)
  renderSavedPlayers()
}

function renderSavedPlayers() {
  const saved = savedPlayers.get(detailId)
  if (!saved) return
  const online  = instances.get(detailId)?.players ?? []
  const offline = saved.filter(p => !online.includes(p.name))
  document.getElementById('players-list').innerHTML = offline.map(p => {
    const pos = p.pos ? ` · ${p.pos.map(c => Math.round(c)).join(', ')}` : ''
    return playerRowHTML(p.uuid, p.name ?? p.uuid, `${esc(fmtDate(p.last_saved))} · ${esc(prettyDimension(p.dimension) + pos)}`)
  }).join('') || '<p class="empty-note">Players appear here after they have joined and left the server.</p>'
}

function setPlayersMsg(text, type) {
  const el = document.getElementById('players-msg')
  el.textContent = text
  el.className = 'mods-msg ' + type
}

async function movePlayerToSpawn(p) {
  const name = p.name ?? p.uuid
  const isConfirmed = await askConfirm({
    title: `Move ${name} to spawn?`,
    body: `They will be at the world spawn in the Overworld, for example if they are stuck. The previous player file is kept as ${p.uuid}.dat.msm-bak.`,
    action: 'Move to spawn',
  })
  if (!isConfirmed) return
  try {
    const res = await api('POST', `/api/instances/${detailId}/playerdata/${p.uuid}/move-to-spawn`)
    setPlayersMsg(`Moved ${name} to ${res.pos.map(c => Math.round(c)).join(', ')} in the Overworld.`, 'success')
    loadPlayerData(detailId)
  } catch (e) {
    showToast(`Couldn't move ${name}`, e.message, 'error')
  }
}

function invSlotHTML(item, selected = false) {
  if (!item) return `<div class="inv-slot empty ${selected ? 'selected' : ''}"></div>`
  const { name, mod } = prettyId(item.id)
  const label = item.custom_name || name
  const tip = [item.custom_name ? `“${item.custom_name}”` : null, item.id, item.count > 1 ? `×${item.count}` : null, item.enchanted ? 'enchanted' : null]
    .filter(Boolean).join(' · ')
  return `<div class="inv-slot ${item.enchanted ? 'enchanted' : ''} ${item.custom_name ? 'named' : ''} ${selected ? 'selected' : ''}" title="${esc(tip)}">
    <span class="inv-name">${esc(label)}</span>
    ${mod ? `<span class="inv-mod">${esc(mod)}</span>` : ''}
    ${item.count > 1 ? `<span class="inv-count">${item.count}</span>` : ''}
  </div>`
}

async function openInventory(uuid) {
  const id = detailId
  let p
  try {
    p = await api('GET', `/api/instances/${id}/playerdata/${uuid}`)
  } catch (e) {
    showToast('Couldn\'t open the inventory', e.message, 'error')
    return
  }
  const bySlot = (items) => new Map(items.map(it => [it.slot, it]))
  const inv = bySlot(p.inventory), ender = bySlot(p.ender_chest)
  const range = (a, b) => Array.from({ length: b - a + 1 }, (_, i) => a + i)

  document.getElementById('inv-title').textContent = `${p.name ?? p.uuid} — Inventory`
  const hearts = p.health != null ? `${(p.health / 2).toFixed(1)} ♥` : null
  document.getElementById('inv-meta').innerHTML = [
    `<span>${esc(prettyDimension(p.dimension))}${p.pos ? ` · ${esc(p.pos.map(c => Math.round(c)).join(', '))}` : ''}</span>`,
    hearts && `<span>${esc(hearts)}</span>`,
    p.xp_level != null && `<span>Level ${p.xp_level}</span>`,
    `<span class="inv-meta-note">as of ${esc(new Date(p.last_saved * 1000).toLocaleString())}</span>`,
  ].filter(Boolean).join('')
  // Helmet, chestplate, leggings, boots, then off-hand
  document.getElementById('inv-equipment').innerHTML = [103, 102, 101, 100, -106].map(s => invSlotHTML(inv.get(s))).join('')
  document.getElementById('inv-main').innerHTML = range(9, 35).map(s => invSlotHTML(inv.get(s))).join('')
  document.getElementById('inv-hotbar').innerHTML = range(0, 8).map(s => invSlotHTML(inv.get(s), s === p.selected_slot)).join('')
  document.getElementById('inv-ender').innerHTML = range(0, 26).map(s => invSlotHTML(ender.get(s))).join('')
  document.getElementById('inv-modal-backdrop').classList.remove('hidden')
}

function closeInvModal() {
  document.getElementById('inv-modal-backdrop').classList.add('hidden')
}

// ─── Log view ─────────────────────────────────────────────────────────────────
function linePassesFilter(line) {
  if (logFilter !== 'all') {
    const level = logLevel(line)
    if (logFilter === 'error' && level !== 'log-error') return false
    if (logFilter === 'warn'  && level !== 'log-warn' && level !== 'log-error') return false
    if (logFilter === 'info'  && level === 'log-debug') return false
  }
  if (logSearch) {
    if (logRegex) {
      try { if (!new RegExp(logSearch, 'i').test(line)) return false } catch { return false }
    } else {
      if (!line.toLowerCase().includes(logSearch.toLowerCase())) return false
    }
  }
  return true
}

function renderLogs() {
  const el = document.getElementById('log-output')
  el.innerHTML = ''
  const buf = detailId ? (logs.get(detailId) ?? []) : []
  buf.forEach(({ line, timestamp }) => appendLogLine(line, timestamp, false))
  el.scrollTop = el.scrollHeight
  logPinned = true
}

function appendLogLine(line, timestamp, autoScroll = true) {
  const el = document.getElementById('log-output')
  if (!el) return

  if (!linePassesFilter(line)) return

  const div = document.createElement('div')
  div.className = 'log-line ' + logLevel(line)
  // "[12:00:00] [Server thread/INFO] [mod]: " takes up most of a phone's width, so it's hidden there
  const prefix = line.match(/^(\[[^\]]*\]\s*)+:\s*/)?.[0] ?? ''
  div.innerHTML = `<span class="log-ts">${fmtTime(timestamp)}</span><span class="log-msg"><span class="log-prefix">${esc(prefix)}</span>${esc(line.slice(prefix.length))}</span>`
  el.appendChild(div)

  while (el.children.length > 1000) el.removeChild(el.firstChild)
  if (autoScroll && logPinned) el.scrollTop = el.scrollHeight
}

function setLogFilter(level) {
  logFilter = level
  document.querySelectorAll('.log-filter-btn').forEach(b => b.classList.toggle('active', b.dataset.level === level))
  renderLogs()
}

function setLogSearch(value) {
  logSearch = value
  renderLogs()
}

function toggleRegex() {
  logRegex = !logRegex
  document.getElementById('btn-regex').classList.toggle('active', logRegex)
  renderLogs()
}

function jumpToError() {
  const el = document.getElementById('log-output')
  if (!el) return
  const lines = el.querySelectorAll('.log-error')
  if (!lines.length) return
  // Find the next error after current scroll position
  const scrollTop = el.scrollTop
  let target = lines[0]
  for (const ln of lines) {
    if (ln.offsetTop > scrollTop + 10) { target = ln; break }
  }
  target.scrollIntoView({ block: 'center' })
}

function downloadLog() {
  const buf = detailId ? (logs.get(detailId) ?? []) : []
  if (!buf.length) return
  const text = buf.map(({ line }) => line).join('\n')
  const blob = new Blob([text], { type: 'text/plain' })
  const a = document.createElement('a')
  a.href = URL.createObjectURL(blob)
  a.download = `${detailId || 'server'}-log.txt`
  a.click()
  URL.revokeObjectURL(a.href)
}

// ─── Command autocomplete ─────────────────────────────────────────────────────

const MC_COMMANDS = [
  // Server management
  { cmd: 'stop',          usage: 'stop',                                              desc: 'Stop the server gracefully' },
  { cmd: 'restart',       usage: 'restart',                                           desc: 'Restart the server (if supported)' },
  { cmd: 'save-all',      usage: 'save-all [flush]',                                  desc: 'Force-save all chunks to disk' },
  { cmd: 'save-on',       usage: 'save-on',                                           desc: 'Re-enable auto-saving' },
  { cmd: 'save-off',      usage: 'save-off',                                          desc: 'Disable auto-saving (useful before backups)' },
  { cmd: 'reload',        usage: 'reload [target]',                                   desc: 'Reload datapacks / Fabric mods' },
  { cmd: 'debug',         usage: 'debug <start|stop|report|function>',                desc: 'Control the server profiler' },
  { cmd: 'perf',          usage: 'perf <start|stop>',                                 desc: 'Start/stop performance profiling' },
  { cmd: 'jfr',           usage: 'jfr <start|stop>',                                  desc: 'Control JVM Flight Recorder' },
  // Players
  { cmd: 'list',          usage: 'list [uuids]',                                      desc: 'List online players (and optionally their UUIDs)' },
  { cmd: 'say',           usage: 'say <message>',                                     desc: 'Broadcast a message to all players' },
  { cmd: 'tell',          usage: 'tell <player> <message>',                           desc: 'Send a private message to a player' },
  { cmd: 'msg',           usage: 'msg <player> <message>',                            desc: 'Send a private message (alias for tell)' },
  { cmd: 'me',            usage: 'me <action>',                                       desc: 'Broadcast an action in chat' },
  { cmd: 'kick',          usage: 'kick <player> [reason]',                            desc: 'Kick a player from the server' },
  { cmd: 'ban',           usage: 'ban <player> [reason]',                             desc: 'Ban a player by name' },
  { cmd: 'ban-ip',        usage: 'ban-ip <address|player> [reason]',                  desc: 'Ban a player by IP address' },
  { cmd: 'pardon',        usage: 'pardon <player>',                                   desc: 'Unban a player' },
  { cmd: 'pardon-ip',     usage: 'pardon-ip <address>',                               desc: 'Unban an IP address' },
  { cmd: 'op',            usage: 'op <player>',                                       desc: 'Grant operator permissions to a player' },
  { cmd: 'deop',          usage: 'deop <player>',                                     desc: 'Revoke operator permissions from a player' },
  { cmd: 'whitelist',     usage: 'whitelist <add|remove|list|on|off|reload> [player]', desc: 'Manage the server whitelist' },
  // Teleport & world
  { cmd: 'tp',            usage: 'tp <dest> | tp <x> <y> <z> | tp <from> <to>',       desc: 'Teleport a player or entity' },
  { cmd: 'teleport',      usage: 'teleport <dest> | tp <x> <y> <z>',                 desc: 'Teleport (alias for tp)' },
  { cmd: 'spawnpoint',    usage: 'spawnpoint [player] [x y z] [angle]',               desc: 'Set a player\'s spawn point' },
  { cmd: 'setworldspawn', usage: 'setworldspawn [x y z] [angle]',                     desc: 'Set the world\'s spawn point' },
  { cmd: 'time',          usage: 'time <set|add|query> <value|day|night|noon|midnight>', desc: 'Get or change the world time' },
  { cmd: 'weather',       usage: 'weather <clear|rain|thunder> [duration]',            desc: 'Change the weather' },
  { cmd: 'difficulty',    usage: 'difficulty <peaceful|easy|normal|hard>',             desc: 'Set the game difficulty' },
  { cmd: 'gamerule',      usage: 'gamerule [rule] [value]',                            desc: 'Get or set a game rule (e.g. keepInventory, doDaylightCycle)' },
  { cmd: 'worldborder',   usage: 'worldborder <add|center|damage|get|set|warning>',    desc: 'Manage the world border' },
  { cmd: 'locate',        usage: 'locate <structure|biome|poi> <type>',                desc: 'Find the nearest structure, biome, or POI' },
  { cmd: 'spreadplayers', usage: 'spreadplayers <x z> <spread> <maxRange> <teams> <targets>', desc: 'Randomly scatter players' },
  // Game mechanics
  { cmd: 'gamemode',      usage: 'gamemode <survival|creative|adventure|spectator> [player]', desc: 'Set a player\'s game mode' },
  { cmd: 'give',          usage: 'give <player> <item> [count]',                      desc: 'Give a player items' },
  { cmd: 'clear',         usage: 'clear [player] [item] [count]',                     desc: 'Clear a player\'s inventory' },
  { cmd: 'kill',          usage: 'kill [player|entity]',                              desc: 'Kill entity/player (defaults to command executor)' },
  { cmd: 'effect',        usage: 'effect <give|clear> <target> [effect] [duration] [amp] [hide]', desc: 'Apply or remove status effects' },
  { cmd: 'enchant',       usage: 'enchant <target> <enchantment> [level]',             desc: 'Enchant the held item' },
  { cmd: 'experience',    usage: 'experience <add|set|query> <player> <amount> [points|levels]', desc: 'Modify player experience' },
  { cmd: 'xp',            usage: 'xp <add|set|query> <player> <amount>',              desc: 'Modify XP (alias for experience)' },
  { cmd: 'advancement',   usage: 'advancement <grant|revoke> <player> <everything|only|from|through|until> [advancement]', desc: 'Manage advancements' },
  { cmd: 'recipe',        usage: 'recipe <give|take> <player> (*|<recipe>)',           desc: 'Unlock or lock crafting recipes' },
  { cmd: 'attribute',     usage: 'attribute <target> <attribute> <get|base|modifier>', desc: 'Query or modify entity attributes' },
  { cmd: 'trigger',       usage: 'trigger <objective> [add|set] [value]',             desc: 'Modify a trigger scoreboard objective' },
  // Blocks & entities
  { cmd: 'setblock',      usage: 'setblock <x> <y> <z> <block> [destroy|keep|replace]', desc: 'Place a single block' },
  { cmd: 'fill',          usage: 'fill <x1 y1 z1> <x2 y2 z2> <block> [mode]',         desc: 'Fill a region with a block' },
  { cmd: 'clone',         usage: 'clone <x1 y1 z1> <x2 y2 z2> <destX destY destZ>',   desc: 'Copy blocks from one region to another' },
  { cmd: 'summon',        usage: 'summon <entity> [x y z] [nbt]',                      desc: 'Spawn an entity at a location' },
  { cmd: 'data',          usage: 'data <get|merge|modify|remove> <entity|block|storage> ...', desc: 'Manipulate NBT data' },
  { cmd: 'loot',          usage: 'loot <target> <source>',                             desc: 'Drop items from a loot table' },
  // Scoreboards & teams
  { cmd: 'scoreboard',    usage: 'scoreboard <objectives|players> ...',                desc: 'Manage scoreboard objectives and scores' },
  { cmd: 'team',          usage: 'team <add|remove|empty|join|leave|list|modify> ...',  desc: 'Manage teams' },
  { cmd: 'tag',           usage: 'tag <targets> <add|remove|list> [name]',             desc: 'Manage entity tags' },
  { cmd: 'bossbar',       usage: 'bossbar <add|get|list|remove|set> ...',              desc: 'Manage boss bars' },
  { cmd: 'title',         usage: 'title <player> <clear|reset|title|subtitle|actionbar|times> ...', desc: 'Display titles on screen' },
  // Command execution
  { cmd: 'execute',       usage: 'execute <if|unless|as|at|positioned|rotated|facing|align|anchored|in|on|store|run> ...', desc: 'Conditional/contextual command execution' },
  { cmd: 'function',      usage: 'function <namespace:path>',                          desc: 'Run all commands in a .mcfunction file' },
  { cmd: 'schedule',      usage: 'schedule <function|clear> <name> [time] [append|replace]', desc: 'Schedule a function to run later' },
  // Forge / NeoForge
  { cmd: 'forge tps',     usage: 'forge tps [dim]',                                   desc: 'Show TPS per dimension (Forge/NeoForge)' },
  { cmd: 'forge gen',     usage: 'forge gen',                                          desc: 'Show chunk generation stats (Forge/NeoForge)' },
  { cmd: 'forge track',   usage: 'forge track',                                        desc: 'Toggle entity/tile tracking report (Forge/NeoForge)' },
  { cmd: 'forge config',  usage: 'forge config load <type> <id>',                     desc: 'Reload Forge config (Forge/NeoForge)' },
  // Fabric
  { cmd: 'fabric',        usage: 'fabric <dump-registry|mods|report|...>',             desc: 'Fabric server subcommands' },
]

let _acItems = []    // filtered MC_COMMANDS for current input
let _acIdx   = -1    // currently highlighted index (-1 = none)

function _acEl() { return document.getElementById('cmd-autocomplete') }

function updateAutocomplete(raw) {
  const val = raw.trimStart()

  if (!val) { hideAutocomplete(); return }

  // Match command prefix (before first space shows command list; after space shows arg hint for that command)
  const spaceIdx = val.indexOf(' ')
  const typed = spaceIdx === -1 ? val : val.slice(0, spaceIdx)
  const lower = typed.toLowerCase()

  if (spaceIdx !== -1) {
    // User has typed a full command + space — show the single matching entry as an argument hint
    const exact = MC_COMMANDS.filter(c => c.cmd.toLowerCase() === lower)
    _acItems = exact
  } else {
    // Show all commands that start with what's typed
    _acItems = MC_COMMANDS.filter(c => c.cmd.toLowerCase().startsWith(lower))
  }

  if (!_acItems.length) { hideAutocomplete(); return }

  _acIdx = -1
  _renderAutocomplete(lower)
}

function _renderAutocomplete(highlight) {
  const el = _acEl()
  if (!el) return
  el.innerHTML = _acItems.map((item, i) => {
    const hi = esc(item.cmd).replace(
      new RegExp(`^(${esc(highlight)})`, 'i'),
      '<mark>$1</mark>'
    )
    return `<div class="ac-item${i === _acIdx ? ' ac-selected' : ''}"
                 role="option"
                 onmousedown="applyAutocomplete(${i})"
                 onmouseover="_acHover(${i})">
      <span class="ac-cmd">${hi}</span>
      <span class="ac-right">
        <span class="ac-usage">${esc(item.usage)}</span>
        <span class="ac-desc">${esc(item.desc)}</span>
      </span>
    </div>`
  }).join('')
  el.classList.remove('hidden')
}

function hideAutocomplete() {
  _acItems = []
  _acIdx   = -1
  const el = _acEl()
  if (el) el.classList.add('hidden')
}

function _acHover(i) {
  if (_acIdx === i) return
  _acIdx = i
  _acEl().querySelectorAll('.ac-item').forEach((el, j) => el.classList.toggle('ac-selected', j === i))
}

function moveAutocomplete(dir) {
  if (!_acItems.length) return false
  _acIdx = (_acIdx + dir + _acItems.length) % _acItems.length
  _acEl().querySelectorAll('.ac-item').forEach((el, i) => el.classList.toggle('ac-selected', i === _acIdx))
  const sel = _acEl().querySelector('.ac-selected')
  if (sel) sel.scrollIntoView({ block: 'nearest' })
  return true
}

function applyAutocomplete(idx) {
  const item = _acItems[idx ?? _acIdx]
  if (!item) return
  const input = document.getElementById('cmd-input')
  // If user already typed past the command, only fill up to the command name + space
  const val = input.value.trimStart()
  const spaceIdx = val.indexOf(' ')
  if (spaceIdx !== -1) {
    // Already past the command word — leave what they typed after the space
    input.value = item.cmd + ' ' + val.slice(spaceIdx + 1)
  } else {
    input.value = item.cmd + ' '
  }
  hideAutocomplete()
  input.focus()
}

document.addEventListener('DOMContentLoaded', () => {
  const logEl = document.getElementById('log-output')
  if (logEl) {
    logEl.addEventListener('scroll', () => {
      const { scrollTop, scrollHeight, clientHeight } = logEl
      logPinned = scrollHeight - scrollTop - clientHeight < 40
    })
  }

  const cmdInput = document.getElementById('cmd-input')
  if (cmdInput) {
    cmdInput.addEventListener('input', e => {
      updateAutocomplete(e.target.value)
    })

    cmdInput.addEventListener('keydown', e => {
      // Autocomplete takes priority when dropdown is visible
      if (_acItems.length) {
        if (e.key === 'ArrowUp') {
          e.preventDefault()
          moveAutocomplete(-1)
          return
        }
        if (e.key === 'ArrowDown') {
          e.preventDefault()
          moveAutocomplete(1)
          return
        }
        if (e.key === 'Tab') {
          e.preventDefault()
          applyAutocomplete(_acIdx === -1 ? 0 : _acIdx)
          return
        }
        if (e.key === 'Escape') {
          e.preventDefault()
          hideAutocomplete()
          return
        }
      } else {
        // History navigation (only when autocomplete is closed)
        if (e.key === 'ArrowUp') {
          e.preventDefault()
          if (cmdHistoryPos < cmdHistory.length - 1) {
            cmdHistoryPos++
            cmdInput.value = cmdHistory[cmdHistoryPos]
            setTimeout(() => cmdInput.setSelectionRange(cmdInput.value.length, cmdInput.value.length), 0)
          }
          return
        }
        if (e.key === 'ArrowDown') {
          e.preventDefault()
          if (cmdHistoryPos > 0) {
            cmdHistoryPos--
            cmdInput.value = cmdHistory[cmdHistoryPos]
          } else if (cmdHistoryPos === 0) {
            cmdHistoryPos = -1
            cmdInput.value = ''
          }
          return
        }
      }
      if (e.key !== 'Enter' && e.key !== 'Tab') cmdHistoryPos = -1
    })

    // Close autocomplete on blur (slight delay so mousedown on item fires first)
    cmdInput.addEventListener('blur', () => setTimeout(hideAutocomplete, 120))
  }
})

function submitCmd(e) {
  e.preventDefault()
  const input = document.getElementById('cmd-input')
  const cmd = input.value.trim()
  if (!cmd || !detailId) return
  input.value = ''
  cmdHistoryPos = -1
  hideAutocomplete()
  if (cmdHistory[0] !== cmd) {
    cmdHistory.unshift(cmd)
    if (cmdHistory.length > 100) cmdHistory.pop()
    localStorage.setItem('cmd_history', JSON.stringify(cmdHistory))
  }
  api('POST', `/api/instances/${detailId}/cmd`, { command: cmd }).catch(e => showActionError(detailId, e.message))
}

// ─── Add Instance modal ───────────────────────────────────────────────────────
function openAddModal() {
  document.getElementById('add-form').reset()
  document.getElementById('id-preview').textContent = ''
  document.getElementById('add-error').classList.add('hidden')
  document.getElementById('modal-backdrop').classList.remove('hidden')
}

function closeAddModal() {
  document.getElementById('modal-backdrop').classList.add('hidden')
}

function backdropClose(e) {
  if (e.target === e.currentTarget) closeAddModal()
}

function updateIdPreview() {
  const name = document.getElementById('add-name').value
  const id   = slugify(name)
  document.getElementById('id-preview').textContent = id ? `ID: ${id}` : ''
}

async function submitAdd(e) {
  e.preventDefault()
  const btn      = document.getElementById('btn-add-submit')
  const errorEl  = document.getElementById('add-error')
  btn.disabled   = true
  btn.textContent = 'Adding…'
  errorEl.classList.add('hidden')

  const javaPath = document.getElementById('add-java').value.trim()
  const data = {
    id:                slugify(document.getElementById('add-name').value),
    display_name:      document.getElementById('add-name').value.trim(),
    server_path:       document.getElementById('add-path').value.trim(),
    minecraft_version: document.getElementById('add-ver').value.trim(),
    port:              parseInt(document.getElementById('add-port').value, 10),
    java_path:         javaPath || null,
  }

  try {
    const inst = await api('POST', '/api/instances', data)
    instances.set(inst.id, inst)
    logs.set(inst.id, [])
    renderServerList()
    closeAddModal()
    navigate(inst.id, 'overview')
  } catch (err) {
    errorEl.textContent = err.message
    errorEl.classList.remove('hidden')
  } finally {
    btn.disabled    = false
    btn.textContent = 'Add server'
  }
}

// ─── Duplicate / delete instance ─────────────────────────────────────────────
function openDuplicateModal() {
  const inst = instances.get(detailId)
  if (!inst) return
  document.getElementById('duplicate-source').textContent = inst.display_name
  document.getElementById('duplicate-name').value = `${inst.display_name} (copy)`
  document.getElementById('duplicate-error').classList.add('hidden')
  updateDuplicateIdPreview()
  document.getElementById('duplicate-modal-backdrop').classList.remove('hidden')
  document.getElementById('duplicate-name').select()
}

function closeDuplicateModal() {
  document.getElementById('duplicate-modal-backdrop').classList.add('hidden')
}

function updateDuplicateIdPreview() {
  const id = slugify(document.getElementById('duplicate-name').value)
  document.getElementById('duplicate-id-preview').textContent = id ? `ID: ${id}` : ''
}

async function submitDuplicate(e) {
  e.preventDefault()
  const btn     = document.getElementById('btn-duplicate-submit')
  const errorEl = document.getElementById('duplicate-error')
  const name    = document.getElementById('duplicate-name').value.trim()
  btn.disabled    = true
  btn.textContent = 'Copying…'
  errorEl.classList.add('hidden')
  try {
    const inst = await api('POST', `/api/instances/${detailId}/duplicate`, { id: slugify(name), display_name: name })
    instances.set(inst.id, inst)
    if (!logs.has(inst.id)) logs.set(inst.id, [])
    renderServerList()
    closeDuplicateModal()
    navigate(inst.id, 'overview')
  } catch (err) {
    errorEl.textContent = err.message
    errorEl.classList.remove('hidden')
  } finally {
    btn.disabled    = false
    btn.textContent = 'Duplicate'
  }
}

// ─── Cloud backups ───────────────────────────────────────────────────────────
let _cloud = null   // Proton Drive status

async function loadCloudStatus() {
  try {
    _cloud = await api('GET', '/api/cloud')
    renderCloud()
  } catch { /* the page works without it */ }
}

function openCloudModal() {
  document.getElementById('cloud-error').classList.add('hidden')
  document.getElementById('cloud-modal-backdrop').classList.remove('hidden')
  renderCloud()
  loadCloudStatus()
}

function closeCloudModal() {
  document.getElementById('cloud-modal-backdrop').classList.add('hidden')
}

function renderCloud() {
  const [body, actions] = !_cloud ? ['<p class="empty-note">Loading…</p>', ''] : cloudViewHTML(_cloud)
  document.getElementById('cloud-body').innerHTML    = body
  document.getElementById('cloud-actions').innerHTML = actions
}

/** The dialog's text and buttons. */
function cloudViewHTML(cloud) {
  const error = cloud.error ? `<p class="error-msg">${esc(cloud.error)}</p>` : ''
  if (!cloud.is_installed) return ['<p class="settings-hint">This needs Proton\'s Drive CLI, gpg and pass on the machine. MSM\'s Docker image has them.</p>', '']
  if (!cloud.has_password) return ['<p class="settings-hint">Set a dashboard password first (see the README). The login gives access to your whole Proton Drive, so the dashboard mustn\'t be open to everyone.</p>', '']
  if (cloud.login.state === 'signed_in') {
    return [`<p class="settings-hint">Connected to Proton Drive. Backups go to the folder <b>MSM backups</b>. Turn automatic uploads on for each server in its settings, under Automation. <b>Back up now</b> works for any server, also one that isn\'t in use.</p>
      <div class="rows">${cloud.servers.map(cloudServerHTML).join('')}</div>`,
      '<button class="btn-outline" onclick="disconnectCloud()">Disconnect</button>']
  }
  if (cloud.login.state === 'waiting') {
    const url = cloud.login.url
    return [url
      ? `<p class="settings-hint">Open Proton\'s sign-in page and log in there. This page continues by itself.</p>
         <a class="btn-primary" href="${esc(url)}" target="_blank" rel="noopener noreferrer">Open Proton sign-in</a>`
      : '<p class="empty-note">Preparing the sign-in…</p>',
      '<button class="btn-outline" onclick="cloudAction(\'DELETE\', \'/api/cloud/login\')">Cancel</button>']
  }
  return [`${error}<p class="settings-hint">Keeps copies of your verified backups in your Proton Drive, end-to-end encrypted. You sign in on Proton\'s own page; MSM never sees your password.</p>
    <p class="settings-hint">MSM then holds a login to your <b>whole</b> Proton Drive, stored on this machine. Anyone who takes over the machine could use it.</p>`,
    '<button class="btn-primary" onclick="cloudAction(\'POST\', \'/api/cloud/login\')">Connect Proton Drive</button>']
}

const CLOUD_ACTIVITIES = { backing_up: 'Backing up…', queued: 'Waiting to upload…', uploading: 'Uploading…' }

function cloudServerHTML(server) {
  const activity = CLOUD_ACTIVITIES[server.activity]
  const newest = server.newest ? `Newest upload: ${fmtDate(server.newest.created_at)} · ${fmtSize(server.newest.size_bytes)}` : 'Nothing uploaded yet'
  return `<div class="row">
    <div class="row-main">
      <div class="row-title">${esc(server.display_name)}</div>
      <div class="row-sub">${esc(newest)}</div>
      ${server.error ? `<div class="row-sub warn">Last upload failed: ${esc(server.error)}</div>` : ''}
    </div>
    ${server.is_enabled ? '<span class="tag tag-ok">Automatic</span>' : ''}
    <button class="btn-outline" ${activity ? 'disabled' : ''} onclick="cloudAction('POST', '/api/instances/${encodeURIComponent(server.instance_id)}/cloud-backup')">${activity ?? 'Back up now'}</button>
  </div>`
}

async function cloudAction(method, path) {
  const errorEl = document.getElementById('cloud-error')
  errorEl.classList.add('hidden')
  try {
    await api(method, path)
  } catch (err) {
    errorEl.textContent = err.message
    errorEl.classList.remove('hidden')
  }
  loadCloudStatus()
}

async function disconnectCloud() {
  const isConfirmed = await askConfirm({
    title: 'Disconnect Proton Drive?', body: 'Backups are no longer uploaded. The ones already there stay.', action: 'Disconnect',
  })
  if (isConfirmed) cloudAction('POST', '/api/cloud/logout')
}

// ─── New server from a backup ────────────────────────────────────────────────
const UPLOAD_SOURCE = 'upload'
let _backupSources = []   // what the select's options stand for, by index

async function openFromBackupModal(chosen) {
  const select = document.getElementById('from-backup-source')
  select.innerHTML = '<option>Loading…</option>'
  document.getElementById('from-backup-file').value = ''
  document.getElementById('from-backup-name').value = ''
  document.getElementById('from-backup-error').classList.add('hidden')
  document.getElementById('from-backup-modal-backdrop').classList.remove('hidden')
  let groups = []
  try {
    groups = await api('GET', '/api/backups')
  } catch (err) {
    showFromBackupError(err.message)
  }
  _backupSources = []
  select.innerHTML = groups.map(backupGroupOptionsHTML).join('')
    + `<option value="${UPLOAD_SOURCE}">Upload a backup file…</option>`
  const index = chosen ? _backupSources.findIndex(s => s.id === chosen.id && s.filename === chosen.filename) : -1
  if (index >= 0) select.value = String(index)
  updateFromBackupSource()
  if (_cloud?.login.state === 'signed_in') addCloudSources(select)
}

/** Listing Proton Drive takes some seconds, so those backups are added when they arrive. */
async function addCloudSources(select) {
  const placeholder = new Option('Loading backups from Proton Drive…', '')
  placeholder.disabled = true
  select.add(placeholder)
  const sources = _backupSources
  try {
    const groups = await api('GET', '/api/cloud/backups')
    if (_backupSources !== sources) return   // the dialog was opened again
    placeholder.remove()
    const html = groups.map(group => {
      const options = group.backups.map(b => {
        sources.push({ id: group.instance_id, filename: b.filename, name: instances.get(group.instance_id)?.display_name, isCloud: true })
        return `<option value="${sources.length - 1}">${esc(`${fmtDate(b.created_at)} · ${fmtSize(b.size_bytes)}`)}</option>`
      })
      return `<optgroup label="Proton Drive: ${esc(group.instance_id)}">${options.join('')}</optgroup>`
    })
    select.insertAdjacentHTML('beforeend', html.join(''))
  } catch (err) {
    placeholder.textContent = `Proton Drive: ${err.message}`
  }
}

function backupGroupOptionsHTML(group) {
  // A server can't be made from just a world
  const options = group.backups.filter(b => b.world_only !== true).map(b => {
    _backupSources.push({ id: group.instance_id, filename: b.filename, name: group.display_name })
    const details = [fmtDate(b.created_at), b.label, fmtSize(b.size_bytes), { verified: 'verified', unverified: 'not verified' }[b.health?.state]].filter(Boolean).join(' · ')
    return `<option value="${_backupSources.length - 1}">${esc(details)}</option>`
  })
  const label = group.display_name ?? `${group.instance_id} (deleted)`
  return options.length ? `<optgroup label="${esc(label)}">${options.join('')}</optgroup>` : ''
}

function updateFromBackupSource() {
  const source = _backupSources[document.getElementById('from-backup-source').value]
  const file   = document.getElementById('from-backup-file')
  document.getElementById('from-backup-file-field').classList.toggle('hidden', !!source)
  file.required = !source
  // A deleted server can have its own name back
  document.getElementById('from-backup-name').value = !source ? '' : source.name ? `${source.name} (restored)` : source.id
}

function closeFromBackupModal() {
  document.getElementById('from-backup-modal-backdrop').classList.add('hidden')
}

function showFromBackupError(message) {
  const el = document.getElementById('from-backup-error')
  el.textContent = message
  el.classList.remove('hidden')
}

async function submitFromBackup(e) {
  e.preventDefault()
  const btn    = document.getElementById('btn-from-backup-submit')
  const name   = document.getElementById('from-backup-name').value.trim()
  const source = _backupSources[document.getElementById('from-backup-source').value]
  btn.disabled = true
  btn.textContent = source?.isCloud ? 'Downloading and restoring…' : 'Restoring…'
  document.getElementById('from-backup-error').classList.add('hidden')
  try {
    const { instance, warnings } = source
      ? await api('POST', `/api/${source.isCloud ? 'cloud/' : ''}backups/${encodeURIComponent(source.id)}/${encodeURIComponent(source.filename)}/new-server`, { display_name: name })
      : await uploadBackup(document.getElementById('from-backup-file').files[0], name, sent => {
        btn.textContent = sent < 1 ? `Uploading ${Math.floor(sent * 100)}%` : 'Restoring…'
      })
    instances.set(instance.id, instance)
    if (!logs.has(instance.id)) logs.set(instance.id, [])
    renderServerList()
    closeFromBackupModal()
    navigate(instance.id, 'overview')
    showToast(`${instance.display_name} is ready`, warnings.join(' ') || 'Start it when you like.', 'info', warnings.length ? 20000 : 5000)
  } catch (err) {
    showFromBackupError(err.message)
  } finally {
    btn.disabled = false
    btn.textContent = 'Create server'
  }
}

/** Uses XMLHttpRequest because fetch can't report upload progress. */
function uploadBackup(file, name, onProgress) {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest()
    xhr.open('POST', `/api/setup/restore-upload?${new URLSearchParams({ display_name: name })}`)
    xhr.setRequestHeader('Content-Type', 'application/octet-stream')
    xhr.responseType = 'json'
    xhr.upload.onprogress = ev => { if (ev.lengthComputable) onProgress(ev.loaded / ev.total) }
    xhr.onerror = () => reject(new Error('The upload was interrupted'))
    xhr.onload = () => {
      if (xhr.status === 401) location.href = '/login'
      if (xhr.status === 200) resolve(xhr.response)
      else reject(new Error(xhr.response?.error ?? xhr.statusText))
    }
    xhr.send(file)
  })
}

function openDeleteModal() {
  const inst = instances.get(detailId)
  if (!inst) return
  document.getElementById('delete-name').textContent       = inst.display_name
  document.getElementById('delete-confirm-id').textContent = inst.id
  document.getElementById('delete-confirm').value          = ''
  document.getElementById('delete-server-files').checked   = false
  document.getElementById('delete-backups').checked        = false
  document.getElementById('delete-error').classList.add('hidden')
  updateDeleteConfirm()
  document.getElementById('delete-modal-backdrop').classList.remove('hidden')
  document.getElementById('delete-confirm').focus()
}

function closeDeleteModal() {
  document.getElementById('delete-modal-backdrop').classList.add('hidden')
}

function updateDeleteConfirm() {
  const typed = document.getElementById('delete-confirm').value.trim()
  document.getElementById('btn-delete-submit').disabled = typed !== detailId
}

async function submitDelete(e) {
  e.preventDefault()
  const id = detailId
  if (document.getElementById('delete-confirm').value.trim() !== id) return
  const btn     = document.getElementById('btn-delete-submit')
  const errorEl = document.getElementById('delete-error')
  const params  = new URLSearchParams({
    delete_server_files: document.getElementById('delete-server-files').checked,
    delete_backups:      document.getElementById('delete-backups').checked,
  })
  btn.disabled    = true
  btn.textContent = 'Deleting…'
  errorEl.classList.add('hidden')
  try {
    await api('DELETE', `/api/instances/${id}?${params}`)
    closeDeleteModal()
    onInstanceRemoved(id)
  } catch (err) {
    errorEl.textContent = err.message
    errorEl.classList.remove('hidden')
    // A partial failure still removed the server; the event has already closed its page
    if (!instances.has(id)) btn.disabled = true
    else updateDeleteConfirm()
  } finally {
    btn.textContent = 'Delete'
  }
}

function onInstanceRemoved(id) {
  instances.delete(id)
  logs.delete(id)
  backups.delete(id)
  renderServerList()
  if (detailId !== id) return
  clearUnsavedEdits()
  detailId = null
  history.replaceState(null, '', '#')
  applyRoute()
}

// ─── Backups ──────────────────────────────────────────────────────────────────
async function loadBackups(id) {
  try {
    const list = await api('GET', `/api/instances/${id}/backups`)
    backups.set(id, list)
    if (detailId === id) renderBackups()
  } catch { /* silent — instance may not exist yet */ }
}

function renderBackups() {
  const list = backups.get(detailId) ?? null
  document.getElementById('backup-list').innerHTML =
    list === null ? '<p class="empty-note">Loading…</p>'
    : list.length === 0 ? '<p class="empty-note">No backups yet.</p>'
    : list.map(backupRowHTML).join('')
  renderBackupSummary()
}

const BACKUP_HEALTH_TAGS = {
  checking: '<span class="tag" title="MSM waits to see that the server keeps running before it trusts this backup">Checking…</span>',
  verified: '<span class="tag tag-ok" title="The server ran properly with these files, and the backup can be read back completely">Verified</span>',
}

function backupRowHTML(b, index) {
  const kind = b.world_only === true ? 'World only' : b.world_only === false ? 'Whole server' : null
  const meta = [fmtSize(b.size_bytes), kind, b.label ? b.filename : null].filter(Boolean).join(' · ')
  const problem = b.health?.state === 'unverified' ? `<div class="row-sub warn">Not verified: ${esc(b.health.reason)}.</div>` : ''
  return `<div class="row">
    <div class="row-main">
      <div class="row-title">${esc(b.label || fmtDate(b.created_at))}</div>
      <div class="row-sub">${b.label ? esc(fmtDate(b.created_at)) + ' · ' : ''}${esc(meta)}</div>
      ${problem}
    </div>
    ${BACKUP_HEALTH_TAGS[b.health?.state] ?? ''}
    ${b.is_uploaded ? '<span class="tag">In cloud</span>' : ''}
    ${b.pinned ? '<span class="tag tag-warn" title="Backups from before an update or restore are kept outside the normal rotation (newest 3)">Kept</span>' : ''}
    <button class="btn-icon" onclick="openBackupMenu(${index}, this)" aria-label="Actions for this backup">${icon('dots')}</button>
  </div>`
}

function openBackupMenu(index, anchor) {
  const b = backups.get(detailId)?.[index]
  if (!b) return
  const inst = instances.get(detailId)
  const others = sortedInstances().filter(i => i.id !== detailId)
  openMenu(anchor, b.label || fmtDate(b.created_at), [
    { label: b.pinned ? 'Roll back…' : 'Restore…', onSelect: () => doRestore(b.filename),
      ...(isStopped(inst) ? {} : { isDisabled: true, hint: 'Stop the server first' }) },
    { label: 'Download', href: `/api/instances/${encodeURIComponent(detailId)}/backups/${encodeURIComponent(b.filename)}/download`, download: b.filename },
    ...(_cloud?.login.state === 'signed_in' && !b.is_uploaded ? [{ label: 'Upload to Proton Drive', onSelect: () => doUploadBackup(b) }] : []),
    ...(b.world_only ? [] : [{ label: 'Restore as new server…', onSelect: () => openFromBackupModal({ id: detailId, filename: b.filename }) }]),
    ...(others.length ? [{ label: 'Copy to another server…', onSelect: () => openCopyMenu(b, anchor, others) }] : []),
    { label: 'Delete…', onSelect: () => doDeleteBackup(b), isDanger: true },
  ])
}

function openCopyMenu(b, anchor, others) {
  openMenu(anchor, 'Copy to', others.map(inst => ({
    label: inst.display_name, lead: serverIconHTML(inst.id), onSelect: () => doCopyBackup(b.filename, inst),
  })))
}

const backupConfigs = new Map()   // id → automatic backup settings

async function fetchBackupConfig(id) {
  try {
    backupConfigs.set(id, await api('GET', `/api/instances/${id}/backup-config`))
    if (detailId === id) renderBackupSummary()
  } catch { /* the summary just leaves the schedule out */ }
}

function renderBackupSummary() {
  const cfg  = backupConfigs.get(detailId)
  const list = backups.get(detailId)
  const schedule = !cfg ? '' : cfg.enabled
    ? `Automatic: ${describeCron(cfg.schedule)}, keeping the last ${cfg.keep_count}`
    : 'Automatic backups are off'
  const latest = list?.length ? Math.max(...list.map(b => b.created_at)) : null
  document.getElementById('backup-schedule-note').textContent = schedule
  document.getElementById('overview-backup').innerHTML =
    `${latest ? `Last backup ${esc(fmtDate(latest))}` : list ? 'No backups yet' : 'Loading…'}<br><span class="dim">${esc(schedule)}</span>`
}

function describeCron(cron) {
  const daily = cron.match(/^(\d{1,2}) (\d{1,2}) \* \* \*$/)
  return daily ? `daily at ${daily[2].padStart(2, '0')}:${daily[1].padStart(2, '0')}` : `schedule ${cron}`
}

function setBackupBusy(isBusy) {
  document.querySelectorAll('[data-create-backup]').forEach(b => {
    b.disabled = isBusy
    b.textContent = isBusy ? 'Backing up…' : 'Back up now'
  })
}

async function doDeleteBackup(b) {
  const id = detailId
  const isConfirmed = await askConfirm({
    title: 'Delete this backup?', body: `${b.label || fmtDate(b.created_at)} (${b.filename}). This can't be undone.`, action: 'Delete backup', isDanger: true,
  })
  if (!isConfirmed) return
  try {
    await api('DELETE', `/api/instances/${id}/backups/${encodeURIComponent(b.filename)}`)
    backups.set(id, (backups.get(id) ?? []).filter(x => x.filename !== b.filename))
    if (detailId === id) renderBackups()
  } catch (e) {
    setBackupMsg('Delete failed: ' + e.message, 'error')
  }
}

async function doUploadBackup(b) {
  try {
    await api('POST', `/api/instances/${detailId}/backups/${encodeURIComponent(b.filename)}/upload`)
    setBackupMsg('The backup will be uploaded to Proton Drive.', 'success')
  } catch (e) {
    setBackupMsg('Upload failed: ' + e.message, 'error')
  }
}

async function doCopyBackup(filename, target) {
  setBackupMsg(`Copying to ${target.display_name}…`, '')
  try {
    await api('POST', `/api/instances/${detailId}/backups/${encodeURIComponent(filename)}/copy`, { target_instance_id: target.id })
    setBackupMsg(`Copied to ${target.display_name}.`, 'success')
  } catch (e) {
    setBackupMsg('Copy failed: ' + e.message, 'error')
  }
}

async function doCreateBackup() {
  if (!detailId) return
  setBackupBusy(true)
  setBackupMsg('Backup in progress…', '')
  try {
    await api('POST', `/api/instances/${detailId}/backups`)
    // The backup_done event re-enables the button and updates the list
  } catch (e) {
    setBackupMsg('Backup failed: ' + e.message, 'error')
    showToast('Backup failed', e.message, 'error')
    setBackupBusy(false)
  }
}

async function doRestore(filename) {
  const id = detailId
  if (!id) return
  const b = (backups.get(id) ?? []).find(x => x.filename === filename)
  const what = b?.label || (b ? `the backup from ${fmtDate(b.created_at)}` : filename)
  const scope = b?.world_only
    ? 'The world folders are replaced with the backup\'s — world changes made since then are undone. Mods and configs are left alone.'
    : 'The server folder is made to match the backup exactly: mods, configs, the loader and the world. Anything added or changed since — including world progress — is replaced. MSM\'s version, loader and Java settings are put back too.'
  if (!await askConfirm({ title: `Restore ${what}?`, body: `${scope} The current state is saved as a backup first.`, action: 'Restore', isDanger: true })) return
  setBackupMsg('Saving the current state, then restoring…', '')
  try {
    const res = await api('POST', `/api/instances/${id}/backups/${encodeURIComponent(filename)}/restore`)
    const settings = res.settings_restored
      ? ' Version, loader and Java settings restored.'
      : res.full ? ' This older backup didn\'t record MSM\'s version settings — check them in Settings.' : ''
    // The restore changed these too
    for (const data of [modsData, datapacksData]) data.delete(id)
    loadMods(id)
    loadDatapacks(id)
    if (detailId !== id) return
    const warnings = res.warnings.map(w => ' ' + w).join('')
    setBackupMsg(`Restored ${res.full ? 'the whole server' : 'the world'} from ${filename}.${settings}${warnings}`, warnings ? '' : 'success')
  } catch (e) {
    if (detailId === id) setBackupMsg('Restore failed: ' + e.message, 'error')
  }
}

let _backupMsgTimer = null
function setBackupMsg(text, type) {
  const el = document.getElementById('backup-status-msg')
  if (!el) return
  el.textContent = text
  el.className = 'mods-msg' + (type ? ' ' + type : '')
  el.classList.remove('hidden')
  if (_backupMsgTimer) clearTimeout(_backupMsgTimer)
  if (type === 'success') {
    _backupMsgTimer = setTimeout(() => el.classList.add('hidden'), 8000)
  }
}

// ─── Mods ─────────────────────────────────────────────────────────────────────
async function loadMods(id) {
  try {
    const mods = await api('GET', `/api/instances/${id}/mods`)
    modsData.set(id, { mods: mods ?? [], updates: modsData.get(id)?.updates ?? null })
    if (detailId === id) renderMods()
  } catch { /* silent */ }
}

function renderMods() {
  const data = detailId ? (modsData.get(detailId) ?? null) : null
  const container = document.getElementById('mod-list')
  if (!container) return

  const btnCheck = document.getElementById('btn-check-updates')
  const btnAll   = document.getElementById('btn-update-all')
  const query    = document.getElementById('mod-search').value.trim().toLowerCase()

  if (data === null) {
    container.innerHTML = '<p class="empty-note">Loading…</p>'
    return
  }

  const { mods, updates } = data
  const updateMap = updates ? Object.fromEntries(updates.map(u => [u.project_id, u])) : null

  if (mods.length === 0) {
    container.innerHTML = `<div class="empty-note">
      <p>No mods found yet. MSM can look for them in the server's <code>mods</code> folder.</p>
      <button class="btn-outline" onclick="doScanMods()">Scan mods folder</button>
    </div>`
    btnCheck.disabled = true
    btnAll.classList.add('hidden')
    return
  }

  btnCheck.disabled = false
  const updateCount = updates ? updates.length : 0
  btnAll.disabled   = false
  btnAll.textContent = `Update all (${updateCount})`
  btnAll.classList.toggle('hidden', updateCount === 0)

  container.innerHTML = mods
    .filter(m => m.name.toLowerCase().includes(query) || m.filename.toLowerCase().includes(query))
    .map(m => modRowHTML(m, updateMap?.[m.modrinth_project_id])).join('')
    || '<p class="empty-note">No installed mod matches.</p>'
}

function versionHTML(version, update) {
  return esc(version) + (update ? ` → <span class="new-version">${esc(update.latest_version_number)}</span>` : '')
}

function modRowHTML(mod, update) {
  const file = jsArg(encodeURIComponent(mod.filename))
  const updateBtn = update
    ? `<button class="btn-outline" onclick="openUpdateModal('mods', ${jsArg(mod.modrinth_project_id)})">Update</button>`
    : ''
  return `<div class="row ${mod.disabled ? 'row-off' : ''}">
    <div class="row-main">
      <div class="row-title">${esc(mod.name)}</div>
      <div class="row-sub">${mod.modrinth_project_id ? versionHTML(mod.version_number, update) : 'Not on Modrinth'}</div>
    </div>
    ${updateBtn}
    <input type="checkbox" ${mod.disabled ? '' : 'checked'} onchange="setModEnabled(${file}, this.checked, this)" aria-label="${esc(mod.name)} enabled">
    <button class="btn-icon" onclick="openModMenu(${file}, this)" aria-label="Actions for ${esc(mod.name)}">${icon('dots')}</button>
  </div>`
}

function openModMenu(encodedFile, anchor) {
  const mod = modsData.get(detailId)?.mods.find(m => encodeURIComponent(m.filename) === encodedFile)
  if (!mod) return
  openMenu(anchor, mod.name, [
    ...(mod.modrinth_project_id
      ? [{ label: 'View on Modrinth', href: `https://modrinth.com/mod/${encodeURIComponent(mod.modrinth_project_id)}` }] : []),
    { label: 'Remove…', hint: mod.filename, onSelect: () => removeMod(encodedFile), isDanger: true },
  ])
}

function openModsMenu(anchor) {
  openMenu(anchor, 'Mods', [
    { label: 'Scan mods folder', hint: 'After adding or removing files by hand', onSelect: doScanMods },
    { label: 'Share mods with players', onSelect: openShareModal },
  ])
}

function afterModChange(mods, message) {
  const prev = modsData.get(detailId)
  modsData.set(detailId, { mods, updates: prev?.updates ?? null })
  renderMods()
  const running = ['running', 'starting'].includes(instances.get(detailId)?.status)
  setModsMsg(running ? `${message} Restart the server to apply.` : message, 'success')
}

async function setModEnabled(encodedFile, enabled, btn) {
  if (!detailId) return
  btn.disabled = true
  try {
    const mods = await api('POST', `/api/instances/${detailId}/mods/files/${encodedFile}/${enabled ? 'enable' : 'disable'}`)
    afterModChange(mods, `${enabled ? 'Enabled' : 'Disabled'} ${decodeURIComponent(encodedFile).replace(/\.disabled$/, '')}.`)
  } catch (e) {
    btn.disabled = false
    btn.checked  = !enabled
    setModsMsg(e.message, 'error')
  }
}

async function removeMod(encodedFile) {
  if (!detailId) return
  const file = decodeURIComponent(encodedFile)
  const isConfirmed = await askConfirm({
    title: 'Remove this mod?',
    body: `${file} is deleted from the server's mods folder. Mods that depend on it may stop the server from starting.`,
    action: 'Remove mod',
    isDanger: true,
  })
  if (!isConfirmed) return
  try {
    const mods = await api('DELETE', `/api/instances/${detailId}/mods/files/${encodedFile}`)
    afterModChange(mods, `Removed ${file}.`)
  } catch (e) {
    setModsMsg(e.message, 'error')
  }
}

async function doScanMods() {
  if (!detailId) return
  const btn = document.getElementById('btn-scan-mods')
  btn.disabled = true
  setModsMsg('Scanning mods directory…', '')
  try {
    const mods = await api('POST', `/api/instances/${detailId}/mods`)
    modsData.set(detailId, { mods: mods ?? [], updates: null })
    renderMods()
    const onModrinth = mods.filter(m => m.modrinth_project_id).length
    setModsMsg(`Found ${mods.length} mod${mods.length !== 1 ? 's' : ''} (${onModrinth} on Modrinth).`, 'success')
  } catch (e) {
    setModsMsg('Scan failed: ' + e.message, 'error')
  } finally {
    btn.disabled = false
  }
}

async function doCheckUpdates() {
  if (!detailId) return
  const btn = document.getElementById('btn-check-updates')
  btn.disabled = true
  setModsMsg('Checking Modrinth for updates…', '')
  try {
    const updates = await api('GET', `/api/instances/${detailId}/mods/updates`)
    const data = modsData.get(detailId) ?? { mods: [], updates: null }
    modsData.set(detailId, { ...data, updates: updates ?? [] })
    renderMods()
    const n = (updates ?? []).length
    setModsMsg(n > 0 ? `${n} update${n !== 1 ? 's' : ''} available.` : 'All mods are up to date.', n > 0 ? '' : 'success')
  } catch (e) {
    setModsMsg('Update check failed: ' + e.message, 'error')
  } finally {
    btn.disabled = false
  }
}

let _modsMsgTimer = null
function setModsMsg(text, type) {
  const el = document.getElementById('mods-status-msg')
  if (!el) return
  el.textContent = text
  el.className = 'mods-msg' + (type ? ' ' + type : '')
  el.classList.remove('hidden')
  if (_modsMsgTimer) clearTimeout(_modsMsgTimer)
  if (type === 'success') {
    _modsMsgTimer = setTimeout(() => el.classList.add('hidden'), 8000)
  }
}

// ─── Datapacks ────────────────────────────────────────────────────────────────
async function loadDatapacks(id) {
  try {
    const datapacks = await api('GET', `/api/instances/${id}/datapacks`)
    datapacksData.set(id, { datapacks: datapacks ?? [], updates: datapacksData.get(id)?.updates ?? null })
    if (detailId === id) renderDatapacks()
  } catch { /* silent */ }
}

function renderDatapacks() {
  const data = detailId ? (datapacksData.get(detailId) ?? null) : null
  const container = document.getElementById('datapack-list')
  if (!container) return

  const btnCheck = document.getElementById('btn-check-dp-updates')
  const btnAll   = document.getElementById('btn-update-all-dp')

  if (data === null) {
    container.innerHTML = '<p class="empty-note">Loading…</p>'
    return
  }

  const { datapacks, updates } = data
  const updateMap = updates ? Object.fromEntries(updates.map(u => [u.project_id, u])) : null

  if (datapacks.length === 0) {
    container.innerHTML = '<p class="empty-note">No datapacks found yet. Scan folder looks for them in the world\'s <code>datapacks</code> folder.</p>'
    btnCheck.disabled = true
    btnAll.classList.add('hidden')
    return
  }

  btnCheck.disabled = false
  const updateCount = updates ? updates.length : 0
  btnAll.disabled   = false
  btnAll.textContent = `Update all (${updateCount})`
  btnAll.classList.toggle('hidden', updateCount === 0)

  container.innerHTML = datapacks.map(d => datapackRowHTML(d, updateMap?.[d.modrinth_project_id])).join('')
}

function datapackRowHTML(dp, update) {
  const updateBtn = update
    ? `<button class="btn-outline" onclick="openUpdateModal('datapacks', ${jsArg(dp.modrinth_project_id)})">Update</button>`
    : ''
  return `<div class="row">
    <div class="row-main"><div class="row-title">${esc(dp.name)}</div><div class="row-sub">${versionHTML(dp.version_number, update)}</div></div>
    ${updateBtn}
  </div>`
}

async function doScanDatapacks() {
  if (!detailId) return
  const btn = document.getElementById('btn-scan-datapacks')
  btn.disabled = true
  setDatapacksMsg('Scanning datapacks directory…', '')
  try {
    const datapacks = await api('POST', `/api/instances/${detailId}/datapacks`)
    datapacksData.set(detailId, { datapacks: datapacks ?? [], updates: null })
    renderDatapacks()
    setDatapacksMsg(`Found ${datapacks.length} datapack${datapacks.length !== 1 ? 's' : ''} on Modrinth.`, 'success')
  } catch (e) {
    setDatapacksMsg('Scan failed: ' + e.message, 'error')
  } finally {
    btn.disabled = false
  }
}

async function doCheckDatapackUpdates() {
  if (!detailId) return
  const btn = document.getElementById('btn-check-dp-updates')
  btn.disabled = true
  setDatapacksMsg('Checking Modrinth for updates…', '')
  try {
    const updates = await api('GET', `/api/instances/${detailId}/datapacks/updates`)
    const data = datapacksData.get(detailId) ?? { datapacks: [], updates: null }
    datapacksData.set(detailId, { ...data, updates: updates ?? [] })
    renderDatapacks()
    const n = (updates ?? []).length
    setDatapacksMsg(n > 0 ? `${n} update${n !== 1 ? 's' : ''} available.` : 'All datapacks are up to date.', n > 0 ? '' : 'success')
  } catch (e) {
    setDatapacksMsg('Update check failed: ' + e.message, 'error')
  } finally {
    btn.disabled = false
  }
}

let _dpMsgTimer = null
function setDatapacksMsg(text, type) {
  const el = document.getElementById('datapacks-status-msg')
  if (!el) return
  el.textContent = text
  el.className = 'mods-msg' + (type ? ' ' + type : '')
  el.classList.remove('hidden')
  if (_dpMsgTimer) clearTimeout(_dpMsgTimer)
  if (type === 'success') {
    _dpMsgTimer = setTimeout(() => el.classList.add('hidden'), 8000)
  }
}

let _addDpResults = []
let _addDpSelectedHit = null

function openAddDatapackModal() {
  _addDpResults = []
  _addDpSelectedHit = null
  document.getElementById('add-dp-search-input').value = ''
  document.getElementById('add-dp-results').innerHTML = ''
  document.getElementById('add-dp-results').classList.add('hidden')
  document.getElementById('add-dp-selected').classList.add('hidden')
  document.getElementById('add-dp-error').classList.add('hidden')
  document.getElementById('btn-add-dp-submit').disabled = true
  document.getElementById('add-dp-modal-backdrop').classList.remove('hidden')
  setTimeout(() => document.getElementById('add-dp-search-input').focus(), 50)
}

function closeAddDatapackModal() {
  document.getElementById('add-dp-modal-backdrop').classList.add('hidden')
}

function addDpBackdropClose(e) {
  if (e.target === document.getElementById('add-dp-modal-backdrop')) closeAddDatapackModal()
}

async function searchModrinthDatapacks() {
  if (!detailId) return
  const term = document.getElementById('add-dp-search-input').value.trim()
  if (!term) return

  const btn = document.getElementById('btn-add-dp-search')
  const errEl = document.getElementById('add-dp-error')
  const resultsEl = document.getElementById('add-dp-results')
  btn.disabled = true
  btn.textContent = '…'
  errEl.classList.add('hidden')
  document.getElementById('add-dp-selected').classList.add('hidden')
  document.getElementById('btn-add-dp-submit').disabled = true
  resultsEl.innerHTML = '<div class="ftb-result-item" style="color:var(--text-dim)">Searching…</div>'
  resultsEl.classList.remove('hidden')

  try {
    const data = await api('GET', `/api/instances/${detailId}/datapacks/search?term=${encodeURIComponent(term)}`)
    _addDpResults = data ?? []

    if (_addDpResults.length === 0) {
      resultsEl.innerHTML = '<div class="ftb-result-item" style="color:var(--text-dim)">No results found.</div>'
      return
    }

    resultsEl.innerHTML = _addDpResults.map((hit, i) => {
      const dl = hit.downloads >= 1_000_000
        ? `${(hit.downloads / 1_000_000).toFixed(1)}M`
        : hit.downloads >= 1000
          ? `${Math.round(hit.downloads / 1000)}k`
          : String(hit.downloads)
      return `
        <div class="ftb-result-item" onclick="selectAddDpHit(${i})">
          <div class="ftb-result-name">${esc(hit.title)} <span class="mod-dl-count">${dl} downloads</span></div>
          <div class="ftb-result-desc">${esc(hit.description)}</div>
        </div>`
    }).join('')
  } catch (err) {
    errEl.textContent = err.message
    errEl.classList.remove('hidden')
    resultsEl.classList.add('hidden')
  } finally {
    btn.disabled = false
    btn.textContent = 'Search'
  }
}

async function selectAddDpHit(index) {
  _addDpSelectedHit = _addDpResults[index]

  document.querySelectorAll('#add-dp-results .ftb-result-item').forEach((el, i) => {
    el.classList.toggle('selected', i === index)
  })

  const errEl = document.getElementById('add-dp-error')
  errEl.classList.add('hidden')
  document.getElementById('add-dp-title').textContent = _addDpSelectedHit.title
  document.getElementById('add-dp-desc').textContent = _addDpSelectedHit.description
  document.getElementById('add-dp-selected').classList.remove('hidden')
  document.getElementById('btn-add-dp-submit').disabled = true

  const select = document.getElementById('add-dp-version')
  select.innerHTML = '<option>Loading versions…</option>'

  try {
    const inst = instances.get(detailId)
    const mcVer = inst?.minecraft_version ?? ''
    const versionsParam = encodeURIComponent(JSON.stringify([mcVer]))

    const versions = await fetch(
      `https://api.modrinth.com/v2/project/${encodeURIComponent(_addDpSelectedHit.project_id)}/version?game_versions=${versionsParam}`,
      { headers: { 'User-Agent': 'msm/0.1' } }
    ).then(r => {
      if (!r.ok) throw new Error(`HTTP ${r.status}`)
      return r.json()
    })

    if (!versions.length) {
      select.innerHTML = '<option value="">No compatible versions</option>'
      errEl.textContent = `No versions compatible with MC ${mcVer}`
      errEl.classList.remove('hidden')
      return
    }

    select.innerHTML = versions.map(v =>
      `<option value="${esc(v.id)}">${esc(v.name || v.version_number)} — ${esc(v.version_number)}</option>`
    ).join('')
    document.getElementById('btn-add-dp-submit').disabled = false
  } catch (err) {
    select.innerHTML = ''
    errEl.textContent = 'Failed to load versions: ' + err.message
    errEl.classList.remove('hidden')
  }
}

async function submitAddDatapack() {
  if (!detailId || !_addDpSelectedHit) return
  const versionId = document.getElementById('add-dp-version').value
  if (!versionId) return

  const btn = document.getElementById('btn-add-dp-submit')
  const errEl = document.getElementById('add-dp-error')
  btn.disabled = true
  btn.textContent = 'Adding…'
  errEl.classList.add('hidden')

  try {
    await api('POST', `/api/instances/${detailId}/datapacks/add`, {
      project_id: _addDpSelectedHit.project_id,
      version_id: versionId,
    })
    const datapacks = await api('GET', `/api/instances/${detailId}/datapacks`)
    datapacksData.set(detailId, { datapacks: datapacks ?? [], updates: null })
    renderDatapacks()
    closeAddDatapackModal()
    setDatapacksMsg(`Added ${_addDpSelectedHit.title}.`, 'success')
  } catch (err) {
    errEl.textContent = 'Failed to add datapack: ' + err.message
    errEl.classList.remove('hidden')
    btn.disabled = false
    btn.textContent = 'Add Datapack'
  }
}

// ─── Setup wizard ────────────────────────────────────────────────────────────
let _setupServerPath = null
let _setupName       = null
let _setupPort       = 25565
let _setupLoader     = null
let _setupMcVer      = null
let _setupLoaderVer  = null
let _setupJavaPath   = null

const LOADER_NAMES = { neoforge: 'NeoForge', forge: 'Forge', fabric: 'Fabric' }

// ─── Loader version lists (shared by Create Server and Update Version) ───────
const _loaderVersions = {}  // loader → [{ minecraft, loaders: [...] }], newest first

function cachedLoaderVersions(loader) {
  return _loaderVersions[loader] ?? []
}

async function fetchLoaderVersions(loader) {
  if (!_loaderVersions[loader]) {
    _loaderVersions[loader] = await api('GET', `/api/setup/versions?loader=${loader}`)
  }
  return _loaderVersions[loader]
}

function setSelectLoading(...sels) {
  for (const sel of sels) { sel.innerHTML = '<option value="">Loading…</option>'; sel.disabled = true }
}

function fillSelect(sel, values) {
  sel.innerHTML = values.map(v => `<option value="${esc(v)}">${esc(v)}</option>`).join('')
  sel.disabled = false
}

// Fills a loader-version dropdown, preselecting the newest non-beta build.
function fillLoaderVersionSelect(sel, versions) {
  fillSelect(sel, versions)
  const stable = versions.find(v => !v.includes('beta'))
  if (stable) sel.value = stable
}

// Numeric comparison of Minecraft versions ("1.20.4" < "1.21" < "26.1").
function compareMcVersions(a, b) {
  const pa = a.split('.').map(Number), pb = b.split('.').map(Number)
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const d = (pa[i] ?? 0) - (pb[i] ?? 0)
    if (d) return d
  }
  return 0
}

function openSetupModal() {
  document.getElementById('setup-form').reset()
  document.getElementById('setup-error').classList.add('hidden')
  document.getElementById('setup-dir-hint').textContent = ''
  document.getElementById('setup-step-1').classList.remove('hidden')
  document.getElementById('setup-step-2').classList.add('hidden')
  document.getElementById('setup-log-output').innerHTML = ''
  document.getElementById('setup-progress-msg').textContent = ''
  document.getElementById('btn-setup-done').classList.add('hidden')
  document.getElementById('btn-setup-close').classList.add('hidden')
  document.getElementById('btn-setup-submit').disabled = false
  document.getElementById('btn-setup-submit').textContent = 'Download & Install'
  _setupServerPath = null
  document.getElementById('setup-modal-backdrop').classList.remove('hidden')
  loadSetupVersions()
}

async function loadSetupVersions() {
  const loader  = document.getElementById('setup-loader').value
  const mcSel   = document.getElementById('setup-mc-ver')
  const verSel  = document.getElementById('setup-loader-ver')
  const errorEl = document.getElementById('setup-error')
  document.getElementById('setup-loader-ver-label').textContent = `${LOADER_NAMES[loader]} Version`
  errorEl.classList.add('hidden')

  setSelectLoading(mcSel, verSel)
  let entries
  try {
    entries = await fetchLoaderVersions(loader)
  } catch (err) {
    mcSel.innerHTML = verSel.innerHTML = ''
    errorEl.textContent = `Failed to load ${LOADER_NAMES[loader]} versions: ${err.message}`
    errorEl.classList.remove('hidden')
    return
  }
  // The user may have switched loader while this was loading
  if (document.getElementById('setup-loader').value !== loader) return

  fillSelect(mcSel, entries.map(e => e.minecraft))
  // Default to the newest Minecraft version that has a non-beta loader build
  const preferred = entries.find(e => e.loaders.some(v => !v.includes('beta'))) ?? entries[0]
  if (preferred) mcSel.value = preferred.minecraft
  renderSetupLoaderVersions()
}

function renderSetupLoaderVersions() {
  const loader = document.getElementById('setup-loader').value
  const mc     = document.getElementById('setup-mc-ver').value
  const entry  = cachedLoaderVersions(loader).find(e => e.minecraft === mc)
  fillLoaderVersionSelect(document.getElementById('setup-loader-ver'), entry?.loaders ?? [])
}

function updateSetupDirHint() {
  const name = document.getElementById('setup-name').value.trim()
  const dir  = document.getElementById('setup-dir').value.trim()
  document.getElementById('setup-dir-hint').textContent =
    dir || !name ? '' : `Default: ~/.local/share/msm/instances/${slugify(name)}/server/`
}

function closeSetupModal() {
  document.getElementById('setup-modal-backdrop').classList.add('hidden')
}

function setupBackdropClose(e) {
  if (e.target === e.currentTarget) closeSetupModal()
}

async function submitSetup(e) {
  e.preventDefault()
  const btn     = document.getElementById('btn-setup-submit')
  const errorEl = document.getElementById('setup-error')
  btn.disabled  = true
  btn.textContent = 'Installing…'
  errorEl.classList.add('hidden')

  _setupName       = document.getElementById('setup-name').value.trim()
  _setupServerPath = document.getElementById('setup-dir').value.trim()
  _setupPort       = parseInt(document.getElementById('setup-port').value, 10)
  _setupLoader     = document.getElementById('setup-loader').value
  _setupMcVer      = document.getElementById('setup-mc-ver').value
  _setupLoaderVer  = document.getElementById('setup-loader-ver').value

  // Switch to progress view
  document.getElementById('setup-step-1').classList.add('hidden')
  document.getElementById('setup-step-2').classList.remove('hidden')
  document.getElementById('setup-progress-msg').textContent = `Installing ${LOADER_NAMES[_setupLoader]}…`

  try {
    await api('POST', '/api/setup/install-server', {
      loader:            _setupLoader,
      minecraft_version: _setupMcVer,
      loader_version:    _setupLoaderVer,
      server_path:       _setupServerPath,
      instance_name:     _setupName,
    })
    // Progress comes via SSE — wait for setup_done / setup_failed events
  } catch (err) {
    onSetupFailed(err.message)
  }
}

function appendSetupLog(msg) {
  const el = document.getElementById('setup-log-output')
  if (!el) return
  const line = document.createElement('div')
  line.className = 'setup-log-line'
  line.textContent = msg
  el.appendChild(line)
  el.scrollTop = el.scrollHeight
}

function onSetupDone(serverPath, javaPath) {
  _setupServerPath = serverPath
  _setupJavaPath   = javaPath
  document.getElementById('setup-progress-msg').textContent = 'Installation complete!'
  document.getElementById('btn-setup-done').classList.remove('hidden')
  document.getElementById('btn-setup-close').classList.remove('hidden')
  appendSetupLog('✓ Server files ready.')
}

function onSetupFailed(error) {
  document.getElementById('setup-progress-msg').textContent = ''
  document.getElementById('btn-setup-close').classList.remove('hidden')
  const errEl = document.createElement('div')
  errEl.className = 'setup-log-line setup-log-error'
  errEl.textContent = '✗ ' + error
  document.getElementById('setup-log-output').appendChild(errEl)
}

async function finishSetup() {
  const btn = document.getElementById('btn-setup-done')
  btn.disabled = true
  btn.textContent = 'Adding…'
  try {
    const inst = await api('POST', '/api/instances', {
      id:                slugify(_setupName),
      display_name:      _setupName,
      server_path:       _setupServerPath,
      minecraft_version: _setupMcVer,
      loader:            _setupLoader,
      loader_version:    _setupLoaderVer,
      java_path:         _setupJavaPath,
      port:              _setupPort,
    })
    instances.set(inst.id, inst)
    logs.set(inst.id, [])
    renderServerList()
    closeSetupModal()
    navigate(inst.id, 'overview')
  } catch (err) {
    btn.disabled = false
    btn.textContent = 'Add to MSM'
    document.getElementById('setup-progress-msg').textContent = 'Failed: ' + err.message
  }
}

// ─── Import Modpack modal ─────────────────────────────────────────────────────

function openImportModal() {
  document.getElementById('import-slug').value = ''
  document.getElementById('import-name').value = ''
  document.getElementById('import-dir').value = ''
  document.getElementById('import-port').value = '25565'
  document.getElementById('import-project-preview').classList.add('hidden')
  document.getElementById('import-version-field').classList.add('hidden')
  document.getElementById('import-version').innerHTML = ''
  document.getElementById('import-error').classList.add('hidden')
  document.getElementById('import-step-1').classList.remove('hidden')
  document.getElementById('import-step-2').classList.add('hidden')
  document.getElementById('import-log-output').innerHTML = ''
  document.getElementById('import-progress-msg').textContent = ''
  document.getElementById('btn-import-close').classList.add('hidden')
  document.getElementById('btn-import-submit').disabled = true
  document.getElementById('import-modal-backdrop').classList.remove('hidden')
}

function closeImportModal() {
  document.getElementById('import-modal-backdrop').classList.add('hidden')
}

function importBackdropClose(e) {
  if (e.target === document.getElementById('import-modal-backdrop')) closeImportModal()
}

function importSlugChanged() {
  document.getElementById('import-project-preview').classList.add('hidden')
  document.getElementById('import-version-field').classList.add('hidden')
  document.getElementById('btn-import-submit').disabled = true
  document.getElementById('import-error').classList.add('hidden')
}

function updateImportDirHint() {
  const name = document.getElementById('import-name').value.trim()
  const dir  = document.getElementById('import-dir').value.trim()
  const hint = document.getElementById('import-dir-hint')
  if (dir || !name) {
    hint.textContent = ''
  } else {
    const id = slugify(name)
    hint.textContent = `Default: ~/.local/share/msm/instances/${id}/server/`
  }
}

async function fetchModpackVersions() {
  const raw = document.getElementById('import-slug').value.trim()
  if (!raw) return

  // Extract slug from full Modrinth URL if pasted
  const match = raw.match(/modrinth\.com\/modpack\/([^/?#]+)/)
  const slug = match ? match[1] : raw

  const btn = document.getElementById('btn-import-fetch')
  const errEl = document.getElementById('import-error')
  btn.disabled = true
  btn.textContent = '…'
  errEl.classList.add('hidden')

  try {
    const project = await fetch(`https://api.modrinth.com/v2/project/${encodeURIComponent(slug)}`, {
      headers: { 'User-Agent': 'msm/0.1' }
    }).then(r => {
      if (!r.ok) throw new Error(`Project not found (HTTP ${r.status})`)
      return r.json()
    })

    if (project.project_type !== 'modpack') {
      throw new Error(`"${project.title}" is not a modpack (type: ${project.project_type})`)
    }

    const versions = await fetch(`https://api.modrinth.com/v2/project/${encodeURIComponent(slug)}/version`, {
      headers: { 'User-Agent': 'msm/0.1' }
    }).then(r => r.json())

    // Keep only versions that have a primary mrpack file
    const serverVersions = versions.filter(v =>
      v.files && v.files.some(f => f.primary && f.filename.endsWith('.mrpack'))
    )
    if (serverVersions.length === 0) throw new Error('No server-compatible versions found')

    document.getElementById('import-project-name').textContent = project.title
    document.getElementById('import-project-desc').textContent = project.description || ''
    document.getElementById('import-project-preview').classList.remove('hidden')

    if (!document.getElementById('import-name').value.trim()) {
      document.getElementById('import-name').value = project.title
    }

    const select = document.getElementById('import-version')
    select.innerHTML = serverVersions.map(v => {
      const mc = v.game_versions.slice(0, 2).join(', ') + (v.game_versions.length > 2 ? '…' : '')
      const loader = v.loaders.join(', ')
      const tag = v.version_type !== 'release' ? ` [${v.version_type}]` : ''
      return `<option value="${esc(v.id)}">${esc(v.name)} — MC ${esc(mc)} | ${esc(loader)}${tag}</option>`
    }).join('')

    document.getElementById('import-version-field').classList.remove('hidden')
    document.getElementById('btn-import-submit').disabled = false
  } catch (err) {
    errEl.textContent = err.message
    errEl.classList.remove('hidden')
  } finally {
    btn.disabled = false
    btn.textContent = 'Fetch'
  }
}

async function submitImport() {
  const versionId = document.getElementById('import-version').value
  const name = document.getElementById('import-name').value.trim()
  const dir = document.getElementById('import-dir').value.trim()
  const port = parseInt(document.getElementById('import-port').value, 10) || 25565

  const errEl = document.getElementById('import-error')
  if (!versionId || !name) {
    errEl.textContent = 'Please fill in all required fields.'
    errEl.classList.remove('hidden')
    return
  }

  document.getElementById('import-step-1').classList.add('hidden')
  document.getElementById('import-step-2').classList.remove('hidden')
  document.getElementById('import-progress-msg').textContent = 'Starting import…'

  try {
    _opensNewServer = true
    await api('POST', '/api/setup/import-modpack', { version_id: versionId, server_path: dir, instance_name: name, port })
    // Progress via SSE — wait for modpack_done / modpack_failed
  } catch (err) {
    appendImportLog('✗ ' + err.message, true)
    document.getElementById('import-progress-msg').textContent = ''
    document.getElementById('btn-import-close').classList.remove('hidden')
  }
}

function appendImportLog(msg, isError = false) {
  const el = document.getElementById('import-log-output')
  const line = document.createElement('div')
  line.className = 'setup-log-line' + (isError ? ' setup-log-error' : '')
  line.textContent = msg
  el.appendChild(line)
  el.scrollTop = el.scrollHeight
}

function onModpackDone() {
  document.getElementById('import-progress-msg').textContent = 'Import complete!'
  appendImportLog('✓ Server is ready. Find it in the server list.')
  document.getElementById('btn-import-close').classList.remove('hidden')
}

function onModpackFailed(error) {
  _opensNewServer = false
  appendImportLog('✗ ' + error, true)
  document.getElementById('import-progress-msg').textContent = ''
  document.getElementById('btn-import-close').classList.remove('hidden')
}

// ─── FTB Import modal ─────────────────────────────────────────────────────────

let ftbResults = []
let ftbSelectedPack = null

function openFtbModal() {
  ftbResults = []
  ftbSelectedPack = null
  document.getElementById('ftb-search-input').value = ''
  document.getElementById('ftb-results').innerHTML = ''
  document.getElementById('ftb-results').classList.add('hidden')
  document.getElementById('ftb-selected').classList.add('hidden')
  document.getElementById('ftb-name').value = ''
  document.getElementById('ftb-dir').value = ''
  document.getElementById('ftb-port').value = '25565'
  document.getElementById('ftb-error').classList.add('hidden')
  document.getElementById('ftb-step-1').classList.remove('hidden')
  document.getElementById('ftb-step-2').classList.add('hidden')
  document.getElementById('ftb-log-output').innerHTML = ''
  document.getElementById('ftb-progress-msg').textContent = ''
  document.getElementById('btn-ftb-close').classList.add('hidden')
  document.getElementById('btn-ftb-submit').disabled = true
  document.getElementById('ftb-modal-backdrop').classList.remove('hidden')
}

function closeFtbModal() {
  document.getElementById('ftb-modal-backdrop').classList.add('hidden')
}

function ftbBackdropClose(e) {
  if (e.target === document.getElementById('ftb-modal-backdrop')) closeFtbModal()
}

async function searchFtbPacks() {
  const term = document.getElementById('ftb-search-input').value.trim()
  if (!term) return

  const btn = document.getElementById('btn-ftb-search')
  const errEl = document.getElementById('ftb-error')
  const resultsEl = document.getElementById('ftb-results')
  btn.disabled = true
  btn.textContent = '…'
  errEl.classList.add('hidden')
  resultsEl.innerHTML = '<div class="ftb-result-item" style="color:var(--text-dim)">Searching…</div>'
  resultsEl.classList.remove('hidden')

  try {
    const data = await fetch(`/api/ftb/search?term=${encodeURIComponent(term)}`)
      .then(r => { if (!r.ok) throw new Error(`Search failed (HTTP ${r.status})`); return r.json() })

    ftbResults = (data.packs || []).filter(p => p && p.id)

    if (ftbResults.length === 0) {
      resultsEl.innerHTML = '<div class="ftb-result-item" style="color:var(--text-dim)">No results found.</div>'
      return
    }

    resultsEl.innerHTML = ftbResults.map((p, i) => `
      <div class="ftb-result-item" onclick="selectFtbPack(${i})">
        <div class="ftb-result-name">${esc(p.name || 'Unknown')}</div>
        <div class="ftb-result-desc">${esc(p.synopsis || '')}</div>
      </div>
    `).join('')
  } catch (err) {
    errEl.textContent = err.message
    errEl.classList.remove('hidden')
    resultsEl.classList.add('hidden')
  } finally {
    btn.disabled = false
    btn.textContent = 'Search'
  }
}

const FTB_INSTALLABLE_VERSION_TYPES = ['release', 'beta', 'alpha']

function selectFtbPack(index) {
  ftbSelectedPack = ftbResults[index]

  // Highlight selected
  document.querySelectorAll('.ftb-result-item').forEach((el, i) => {
    el.classList.toggle('selected', i === index)
  })

  // Populate version dropdown
  const versions = (ftbSelectedPack.versions || [])
    // FTB API sends lowercase types ("release"); older responses were capitalised
    .filter(v => FTB_INSTALLABLE_VERSION_TYPES.includes(String(v.type || '').toLowerCase()))
    .sort((a, b) => (b.updated || 0) - (a.updated || 0))

  const select = document.getElementById('ftb-version')
  select.innerHTML = versions.map(v =>
    `<option value="${esc(String(v.id))}">${esc(v.name || String(v.id))} [${esc(v.type || '')}]</option>`
  ).join('')

  // Pre-fill instance name
  if (!document.getElementById('ftb-name').value.trim()) {
    document.getElementById('ftb-name').value = ftbSelectedPack.name || ''
    updateFtbDirHint()
  }

  document.getElementById('ftb-pack-name').textContent = ftbSelectedPack.name || ''
  document.getElementById('ftb-pack-desc').textContent = ftbSelectedPack.synopsis || ''
  document.getElementById('ftb-selected').classList.remove('hidden')
  document.getElementById('btn-ftb-submit').disabled = versions.length === 0
}

function updateFtbDirHint() {
  const name = document.getElementById('ftb-name').value.trim()
  const dir  = document.getElementById('ftb-dir').value.trim()
  const hint = document.getElementById('ftb-dir-hint')
  if (dir || !name) {
    hint.textContent = ''
  } else {
    const id = slugify(name)
    hint.textContent = `Default: ~/.local/share/msm/instances/${id}/server/`
  }
}

async function submitFtb() {
  if (!ftbSelectedPack) return
  const versionId = parseInt(document.getElementById('ftb-version').value, 10)
  const name = document.getElementById('ftb-name').value.trim()
  const dir = document.getElementById('ftb-dir').value.trim()
  const port = parseInt(document.getElementById('ftb-port').value, 10) || 25565

  const errEl = document.getElementById('ftb-error')
  if (!name || !versionId) {
    errEl.textContent = 'Please fill in all required fields.'
    errEl.classList.remove('hidden')
    return
  }

  document.getElementById('ftb-step-1').classList.add('hidden')
  document.getElementById('ftb-step-2').classList.remove('hidden')
  document.getElementById('ftb-progress-msg').textContent = 'Starting import…'

  try {
    _opensNewServer = true
    await api('POST', '/api/setup/import-ftb', {
      pack_id: ftbSelectedPack.id,
      version_id: versionId,
      server_path: dir,
      instance_name: name,
      port,
    })
    // Progress via SSE — wait for modpack_done / modpack_failed
  } catch (err) {
    appendFtbLog('✗ ' + err.message, true)
    document.getElementById('ftb-progress-msg').textContent = ''
    document.getElementById('btn-ftb-close').classList.remove('hidden')
  }
}

function appendFtbLog(msg, isError = false) {
  const el = document.getElementById('ftb-log-output')
  const line = document.createElement('div')
  line.className = 'setup-log-line' + (isError ? ' setup-log-error' : '')
  line.textContent = msg
  el.appendChild(line)
  el.scrollTop = el.scrollHeight
}

function onFtbDone() {
  document.getElementById('ftb-progress-msg').textContent = 'Import complete!'
  appendFtbLog('✓ Server is ready. Find it in the server list.')
  document.getElementById('btn-ftb-close').classList.remove('hidden')
}

function onFtbFailed(error) {
  _opensNewServer = false
  appendFtbLog('✗ ' + error, true)
  document.getElementById('ftb-progress-msg').textContent = ''
  document.getElementById('btn-ftb-close').classList.remove('hidden')
}

// ─── Add Mod modal ────────────────────────────────────────────────────────────

let _addModResults = []
let _addModSelectedHit = null

function openAddModModal() {
  _addModResults = []
  _addModSelectedHit = null
  document.getElementById('add-mod-search-input').value = ''
  document.getElementById('add-mod-results').innerHTML = ''
  document.getElementById('add-mod-results').classList.add('hidden')
  document.getElementById('add-mod-selected').classList.add('hidden')
  document.getElementById('add-mod-error').classList.add('hidden')
  document.getElementById('btn-add-mod-submit').disabled = true
  document.getElementById('add-mod-modal-backdrop').classList.remove('hidden')
  setTimeout(() => document.getElementById('add-mod-search-input').focus(), 50)
}

function closeAddModModal() {
  document.getElementById('add-mod-modal-backdrop').classList.add('hidden')
}

function addModBackdropClose(e) {
  if (e.target === document.getElementById('add-mod-modal-backdrop')) closeAddModModal()
}

async function searchModrinthMods() {
  if (!detailId) return
  const term = document.getElementById('add-mod-search-input').value.trim()
  if (!term) return

  const btn = document.getElementById('btn-add-mod-search')
  const errEl = document.getElementById('add-mod-error')
  const resultsEl = document.getElementById('add-mod-results')
  btn.disabled = true
  btn.textContent = '…'
  errEl.classList.add('hidden')
  document.getElementById('add-mod-selected').classList.add('hidden')
  document.getElementById('btn-add-mod-submit').disabled = true
  resultsEl.innerHTML = '<div class="ftb-result-item" style="color:var(--text-dim)">Searching…</div>'
  resultsEl.classList.remove('hidden')

  try {
    const data = await api('GET', `/api/instances/${detailId}/mods/search?term=${encodeURIComponent(term)}`)
    _addModResults = data ?? []

    if (_addModResults.length === 0) {
      resultsEl.innerHTML = '<div class="ftb-result-item" style="color:var(--text-dim)">No results found.</div>'
      return
    }

    resultsEl.innerHTML = _addModResults.map((hit, i) => {
      const dl = hit.downloads >= 1_000_000
        ? `${(hit.downloads / 1_000_000).toFixed(1)}M`
        : hit.downloads >= 1000
          ? `${Math.round(hit.downloads / 1000)}k`
          : String(hit.downloads)
      const clientOnly = hit.server_side === 'unsupported'
        ? ' <span class="mod-tag mod-tag-warn">client-only</span>' : ''
      return `
        <div class="ftb-result-item" onclick="selectAddModHit(${i})">
          <div class="ftb-result-name">${esc(hit.title)}${clientOnly} <span class="mod-dl-count">${dl} downloads</span></div>
          <div class="ftb-result-desc">${esc(hit.description)}</div>
        </div>`
    }).join('')
  } catch (err) {
    errEl.textContent = err.message
    errEl.classList.remove('hidden')
    resultsEl.classList.add('hidden')
  } finally {
    btn.disabled = false
    btn.textContent = 'Search'
  }
}

async function selectAddModHit(index) {
  _addModSelectedHit = _addModResults[index]

  document.querySelectorAll('#add-mod-results .ftb-result-item').forEach((el, i) => {
    el.classList.toggle('selected', i === index)
  })

  const errEl = document.getElementById('add-mod-error')
  errEl.classList.add('hidden')
  document.getElementById('add-mod-title').textContent = _addModSelectedHit.title
  document.getElementById('add-mod-desc').textContent = _addModSelectedHit.description
  document.getElementById('add-mod-client-warning').classList.toggle('hidden', _addModSelectedHit.server_side !== 'unsupported')
  document.getElementById('add-mod-selected').classList.remove('hidden')
  document.getElementById('btn-add-mod-submit').disabled = true

  const select = document.getElementById('add-mod-version')
  select.innerHTML = '<option>Loading versions…</option>'

  try {
    const inst = instances.get(detailId)
    const loader = inst?.loader ?? 'neoforge'
    const mcVer = inst?.minecraft_version ?? ''
    const loadersParam = encodeURIComponent(JSON.stringify([loader]))
    const versionsParam = encodeURIComponent(JSON.stringify([mcVer]))

    const versions = await fetch(
      `https://api.modrinth.com/v2/project/${encodeURIComponent(_addModSelectedHit.project_id)}/version?loaders=${loadersParam}&game_versions=${versionsParam}`,
      { headers: { 'User-Agent': 'msm/0.1' } }
    ).then(r => {
      if (!r.ok) throw new Error(`HTTP ${r.status}`)
      return r.json()
    })

    if (!versions.length) {
      select.innerHTML = '<option value="">No compatible versions</option>'
      errEl.textContent = `No versions compatible with MC ${mcVer} + ${loader}`
      errEl.classList.remove('hidden')
      return
    }

    select.innerHTML = versions.map(v =>
      `<option value="${esc(v.id)}">${esc(v.name || v.version_number)} — ${esc(v.version_number)}</option>`
    ).join('')
    document.getElementById('btn-add-mod-submit').disabled = false
  } catch (err) {
    select.innerHTML = ''
    errEl.textContent = 'Failed to load versions: ' + err.message
    errEl.classList.remove('hidden')
  }
}

async function submitAddMod() {
  if (!detailId || !_addModSelectedHit) return
  const versionId = document.getElementById('add-mod-version').value
  if (!versionId) return
  if (_addModSelectedHit.server_side === 'unsupported' && !await askConfirm({
    title: `Add ${_addModSelectedHit.title} anyway?`,
    body: 'It is marked client-only on Modrinth. Servers usually crash on startup with client-only mods installed.',
    action: 'Add anyway',
    isDanger: true,
  })) return

  const btn = document.getElementById('btn-add-mod-submit')
  const errEl = document.getElementById('add-mod-error')
  btn.disabled = true
  btn.textContent = 'Adding…'
  errEl.classList.add('hidden')

  try {
    const added = await api('POST', `/api/instances/${detailId}/mods/add`, {
      project_id: _addModSelectedHit.project_id,
      version_id: versionId,
    })
    const mods = await api('GET', `/api/instances/${detailId}/mods`)
    modsData.set(detailId, { mods: mods ?? [], updates: null })
    renderMods()
    closeAddModModal()
    const depCount = (added?.length ?? 1) - 1
    const msg = depCount > 0
      ? `Added ${_addModSelectedHit.title} + ${depCount} dependenc${depCount === 1 ? 'y' : 'ies'}.`
      : `Added ${_addModSelectedHit.title}.`
    setModsMsg(msg, 'success')
  } catch (err) {
    errEl.textContent = 'Failed to add mod: ' + err.message
    errEl.classList.remove('hidden')
    btn.disabled = false
    btn.textContent = 'Add Mod'
  }
}

// ─── Whitelist + Bans drawer ──────────────────────────────────────────────────
let wlEntries  = []
let banPlayers = []
let banIps     = []

function switchWlTab(tab) {
  document.querySelectorAll('.wl-tab').forEach(b => b.classList.toggle('active', b.dataset.wltab === tab))
  document.getElementById('wl-panel-whitelist').classList.toggle('hidden', tab !== 'whitelist')
  document.getElementById('wl-panel-bans').classList.toggle('hidden', tab !== 'bans')
  if (tab === 'bans') loadBans()
}

async function openWhitelist() {
  document.getElementById('wl-overlay').classList.remove('hidden')
  document.getElementById('wl-drawer').classList.remove('hidden')
  switchWlTab('whitelist')
  document.getElementById('wl-input').value = ''
  wlHideMsg()
  await loadWhitelist()
}

function closeWhitelist() {
  document.getElementById('wl-overlay').classList.add('hidden')
  document.getElementById('wl-drawer').classList.add('hidden')
}

async function loadWhitelist() {
  try {
    wlEntries = await api('GET', '/api/whitelist') ?? []
    renderWhitelist()
  } catch (e) {
    wlShowMsg('Failed to load: ' + e.message, 'error')
  }
}

function renderWhitelist() {
  const el = document.getElementById('wl-list')
  if (wlEntries.length === 0) {
    el.innerHTML = '<div class="wl-empty">No players whitelisted yet.</div>'
    return
  }
  el.innerHTML = wlEntries
    .slice()
    .sort((a, b) => a.name.localeCompare(b.name))
    .map(e => `
      <div class="wl-row" id="wl-row-${esc(e.name)}">
        ${faceSVG(e.name)}
        <div class="wl-info">
          <span class="wl-name">${esc(e.name)}</span>
          <span class="wl-uuid">${esc(e.uuid)}</span>
        </div>
        <button class="wl-remove" onclick="removeFromWhitelist('${esc(e.name)}')" aria-label="Remove">${icon('close')}</button>
      </div>`).join('')
}

async function addToWhitelist() {
  const input = document.getElementById('wl-input')
  const btn   = document.getElementById('wl-add-btn')
  const username = input.value.trim()
  if (!username) return

  btn.disabled = true
  btn.textContent = '…'
  wlHideMsg()

  try {
    const entry = await api('POST', '/api/whitelist', { username })
    wlEntries.push(entry)
    renderWhitelist()
    input.value = ''
    wlShowMsg(`${entry.name} added and synced to all servers.`, 'success')
  } catch (e) {
    wlShowMsg(e.message, 'error')
  } finally {
    btn.disabled = false
    btn.textContent = 'Add'
    input.focus()
  }
}

async function removeFromWhitelist(name) {
  const row = document.getElementById('wl-row-' + name)
  if (row) row.style.opacity = '0.4'
  wlHideMsg()
  try {
    await api('DELETE', `/api/whitelist/${encodeURIComponent(name)}`)
    wlEntries = wlEntries.filter(e => e.name !== name)
    renderWhitelist()
    wlShowMsg(`${name} removed from all servers.`, 'success')
  } catch (e) {
    if (row) row.style.opacity = ''
    wlShowMsg(e.message, 'error')
  }
}

let _wlMsgTimer = null
function wlShowMsg(text, type) {
  const el = document.getElementById('wl-msg')
  el.textContent = text
  el.className = 'wl-msg' + (type ? ' ' + type : '')
  el.classList.remove('hidden')
  if (_wlMsgTimer) clearTimeout(_wlMsgTimer)
  if (type === 'success') _wlMsgTimer = setTimeout(wlHideMsg, 6000)
}
function wlHideMsg() {
  document.getElementById('wl-msg').classList.add('hidden')
}

// ─── Ban management ───────────────────────────────────────────────────────────
async function loadBans() {
  try {
    banPlayers = await api('GET', '/api/bans/players') ?? []
    banIps     = await api('GET', '/api/bans/ips') ?? []
    renderBanPlayers()
    renderBanIps()
  } catch (e) {
    showBanMsg(e.message, 'error')
  }
}

function renderBanPlayers() {
  const el = document.getElementById('ban-player-list')
  if (!el) return
  if (banPlayers.length === 0) { el.innerHTML = '<div class="wl-empty">No player bans.</div>'; return }
  el.innerHTML = banPlayers
    .slice().sort((a, b) => a.name.localeCompare(b.name))
    .map(p => `<div class="wl-row">
      ${faceSVG(p.name)}
      <div class="wl-info">
        <span class="wl-name">${esc(p.name)}</span>
        <span class="wl-uuid">${esc(p.reason)}</span>
      </div>
      <button class="wl-remove" onclick="unbanPlayer('${esc(p.name)}')" aria-label="Unban">${icon('close')}</button>
    </div>`).join('')
}

function renderBanIps() {
  const el = document.getElementById('ban-ip-list')
  if (!el) return
  if (banIps.length === 0) { el.innerHTML = '<div class="wl-empty">No IP bans.</div>'; return }
  el.innerHTML = banIps
    .map(e => `<div class="wl-row">
      ${icon('shield')}
      <div class="wl-info">
        <span class="wl-name">${esc(e.ip)}</span>
        <span class="wl-uuid">${esc(e.reason)}</span>
      </div>
      <button class="wl-remove" onclick="unbanIp('${esc(e.ip)}')" aria-label="Unban">${icon('close')}</button>
    </div>`).join('')
}

async function banPlayer() {
  const input = document.getElementById('ban-player-input')
  const username = input.value.trim()
  if (!username) return
  showBanMsg('Banning…', '')
  try {
    const entry = await api('POST', '/api/bans/players', { username })
    banPlayers.push(entry)
    renderBanPlayers()
    input.value = ''
    showBanMsg(`${entry.name} banned.`, 'success')
  } catch (e) { showBanMsg(e.message, 'error') }
}

async function unbanPlayer(name) {
  try {
    await api('DELETE', `/api/bans/players/${encodeURIComponent(name)}`)
    banPlayers = banPlayers.filter(p => p.name !== name)
    renderBanPlayers()
    showBanMsg(`${name} unbanned.`, 'success')
  } catch (e) { showBanMsg(e.message, 'error') }
}

async function banIp() {
  const input = document.getElementById('ban-ip-input')
  const ip = input.value.trim()
  if (!ip) return
  showBanMsg('Banning…', '')
  try {
    const entry = await api('POST', '/api/bans/ips', { ip })
    banIps.push(entry)
    renderBanIps()
    input.value = ''
    showBanMsg(`${entry.ip} banned.`, 'success')
  } catch (e) { showBanMsg(e.message, 'error') }
}

async function unbanIp(ip) {
  try {
    await api('DELETE', `/api/bans/ips/${encodeURIComponent(ip)}`)
    banIps = banIps.filter(e => e.ip !== ip)
    renderBanIps()
    showBanMsg(`${ip} unbanned.`, 'success')
  } catch (e) { showBanMsg(e.message, 'error') }
}

let _banMsgTimer = null
function showBanMsg(text, type) {
  const el = document.getElementById('ban-msg')
  if (!el) return
  el.textContent = text
  el.className = 'wl-msg' + (type ? ' ' + type : '')
  el.classList.remove('hidden')
  if (_banMsgTimer) clearTimeout(_banMsgTimer)
  if (type === 'success') _banMsgTimer = setTimeout(() => el.classList.add('hidden'), 5000)
}

// ─── Settings tab ─────────────────────────────────────────────────────────────
// `fallback` is what Minecraft uses when server.properties doesn't have the option
const SERVER_PROPS = [
  { group: 'general', key: 'motd',        label: 'Description', hint: 'Shown in the Minecraft server list', type: 'text', fallback: 'A Minecraft Server' },
  { group: 'general', key: 'max-players', label: 'Max players', type: 'number', min: 1, max: 1000, fallback: '20' },
  { group: 'general', key: 'difficulty',  label: 'Difficulty',  type: 'select', options: ['peaceful', 'easy', 'normal', 'hard'], fallback: 'easy' },
  { group: 'general', key: 'gamemode',    label: 'Game mode',   type: 'select', options: ['survival', 'creative', 'adventure', 'spectator'], fallback: 'survival' },
  { group: 'world',   key: 'pvp',                  label: 'PvP', hint: 'Players can hurt each other', type: 'boolean', fallback: 'true' },
  { group: 'world',   key: 'allow-flight',         label: 'Allow flight', hint: 'Needed by some jetpack mods', type: 'boolean', fallback: 'false' },
  { group: 'world',   key: 'allow-nether',         label: 'Nether', type: 'boolean', fallback: 'true' },
  { group: 'world',   key: 'spawn-monsters',       label: 'Spawn monsters', type: 'boolean', fallback: 'true' },
  { group: 'world',   key: 'spawn-animals',        label: 'Spawn animals', type: 'boolean', fallback: 'true' },
  { group: 'world',   key: 'spawn-npcs',           label: 'Spawn villagers', type: 'boolean', fallback: 'true' },
  { group: 'world',   key: 'enable-command-block', label: 'Command blocks', type: 'boolean', fallback: 'false' },
  { group: 'world',   key: 'spawn-protection',     label: 'Spawn protection', hint: 'Radius in blocks', type: 'number', min: 0, max: 100, fallback: '16' },
  { group: 'access',  key: 'online-mode', label: 'Online mode', hint: 'Check accounts with Mojang', type: 'boolean', fallback: 'true' },
  { group: 'access',  key: 'white-list',  label: 'Whitelist',   hint: 'Only listed players can join', type: 'boolean', fallback: 'false' },
  { group: 'performance', key: 'view-distance',       label: 'View distance', hint: 'In chunks', type: 'number', min: 3, max: 32, fallback: '10' },
  { group: 'performance', key: 'simulation-distance', label: 'Simulation distance', hint: 'In chunks', type: 'number', min: 3, max: 32, fallback: '10' },
]

// Matches the data-save attributes in index.html
const SETTINGS_SECTIONS = {
  props:   { load: loadProperties,    save: saveProperties,    needsRestart: true },
  java:    { load: loadJavaConfig,    save: saveJavaConfig,    needsRestart: true },
  restart: { load: loadRestartConfig, save: saveRestartConfig },
  backup:  { load: loadBackupConfig,  save: saveBackupConfig },
  alerts:  { load: loadAlertsConfig,  save: saveAlertsConfig },
}

let _settingsGroup = 'general'
const _dirtySections = new Set()

function settingsAreDirty() {
  return _dirtySections.size > 0
}

function clearSettingsDirty() {
  _dirtySections.clear()
  document.getElementById('save-bar').classList.add('hidden')
}

function markSettingsDirty(section) {
  _dirtySections.add(section)
  document.getElementById('save-msg').textContent = 'Unsaved changes'
  document.getElementById('save-bar').classList.remove('hidden')
}

window.addEventListener('DOMContentLoaded', () => {
  document.querySelector('.settings-body').addEventListener('input', e => {
    const section = e.target.closest('[data-save]')?.dataset.save
    if (section) markSettingsDirty(section)
  })
})

function showSettingsGroup(group) {
  _settingsGroup = group
  document.querySelectorAll('#settings-nav [data-group]').forEach(b => b.classList.toggle('active', b.dataset.group === group))
  document.querySelectorAll('.settings-body > [data-group]').forEach(s => s.classList.toggle('hidden', s.dataset.group !== group))
  document.querySelector('#settings-nav .active')?.scrollIntoView({ block: 'nearest', inline: 'nearest' })
}

function loadSettings(id) {
  clearSettingsDirty()
  for (const name of Object.keys(SETTINGS_SECTIONS)) loadSettingsSection(id, name)
  loadDiskUsage(id)
  loadSchedules(id)
}

// A section can't be edited until its values are in; saving would overwrite them with blanks
async function loadSettingsSection(id, name) {
  const cards = document.querySelectorAll(`[data-save="${name}"]`)
  cards.forEach(card => { card.inert = true })
  try {
    await SETTINGS_SECTIONS[name].load(id)
    if (detailId === id) cards.forEach(card => { card.inert = false })
  } catch (e) {
    if (detailId === id) showToast('Couldn\'t load some settings', e.message, 'error')
  }
}

function discardSettings() {
  loadSettings(detailId)
}

/** The first invalid field among the sections about to be saved, after opening its group. */
function findInvalidSetting() {
  for (const name of _dirtySections) {
    const field = document.querySelector(`[data-save="${name}"] input:invalid`)
    if (!field) continue
    showSettingsGroup(field.closest('[data-group]').dataset.group)
    return field
  }
  return null
}

async function saveSettings() {
  const invalid = findInvalidSetting()
  if (invalid) { invalid.reportValidity(); return }

  const id  = detailId
  const btn = document.getElementById('btn-save-settings')
  const warnings = [], errors = []
  let needsRestart = false
  btn.disabled = true
  for (const name of [..._dirtySections]) {
    const section = SETTINGS_SECTIONS[name]
    // Edits made while this is being saved mark the section again
    _dirtySections.delete(name)
    try {
      const warning = await section.save(id)
      if (warning) warnings.push(warning)
      if (section.needsRestart) needsRestart = true
    } catch (e) {
      _dirtySections.add(name)
      errors.push(e.message)
    }
  }
  btn.disabled = false

  if (errors.length) document.getElementById('save-msg').textContent = `Couldn't save: ${errors.join(' ')}`
  else if (!settingsAreDirty()) clearSettingsDirty()
  if (warnings.length) showToast('Saved, but check this', warnings.join(' '), 'warning', 12000)
  else if (!errors.length) {
    const isUp = instances.has(id) && !isStopped(instances.get(id))
    showToast('Settings saved', needsRestart && isUp ? 'Restart the server to apply them.' : '', 'success')
  }
}

async function loadProperties(id) {
  const forms = document.querySelectorAll('[data-props]')
  forms.forEach(form => { form.innerHTML = '<p class="empty-note">Loading…</p>' })
  try {
    const props = await api('GET', `/api/instances/${id}/properties`) ?? {}
    if (detailId !== id) return
    forms.forEach(form => {
      form.innerHTML = SERVER_PROPS.filter(def => def.group === form.dataset.props).map(def => propRowHTML(def, props[def.key])).join('')
    })
  } catch {
    if (detailId === id) forms.forEach(form => { form.innerHTML = '<p class="empty-note">These options appear after the server has started once.</p>' })
  }
}

function propRowHTML(def, saved) {
  const isMissing = saved === undefined || (saved === '' && def.type !== 'text')
  const value = isMissing ? def.fallback : saved
  const hint  = [def.hint, isMissing ? 'Not set, Minecraft\'s default is shown' : null].filter(Boolean).join('. ')
  const attrs = `data-key="${esc(def.key)}" data-initial="${esc(value)}"`
  let control
  if (def.type === 'boolean') {
    control = `<input type="checkbox" ${attrs} ${value === 'true' ? 'checked' : ''}>`
  } else if (def.type === 'select') {
    // Keep a value MSM doesn't know, such as the numbers old Minecraft versions use
    const options = def.options.includes(value) ? def.options : [value, ...def.options]
    control = `<select ${attrs}>${options.map(o => `<option value="${esc(o)}" ${o === value ? 'selected' : ''}>${esc(o[0].toUpperCase() + o.slice(1))}</option>`).join('')}</select>`
  } else {
    const limits = def.type === 'number' ? `min="${def.min}" max="${def.max}" required` : ''
    control = `<input type="${def.type}" ${attrs} value="${esc(value)}" ${limits}>`
  }
  return `<label class="prop-row ${def.type === 'boolean' ? 'prop-row-check' : ''} ${def.type === 'text' ? 'prop-row-wide' : ''}">
    <span class="prop-label">${esc(def.label)}${hint ? `<span class="prop-hint">${esc(hint)}</span>` : ''}</span>${control}
  </label>`
}

// Sends only what was changed, so options missing from server.properties stay at Minecraft's default
async function saveProperties(id) {
  const fields  = [...document.querySelectorAll('[data-props] [data-key]')]
  const current = el => el.type === 'checkbox' ? String(el.checked) : el.value
  const changed = fields.filter(el => current(el) !== el.dataset.initial)
  if (!changed.length) return
  const updates = Object.fromEntries(changed.map(el => [el.dataset.key, current(el)]))
  await api('POST', `/api/instances/${id}/properties`, updates)
  changed.forEach(el => { el.dataset.initial = updates[el.dataset.key] })
}

async function loadRestartConfig(id) {
  const cfg = await api('GET', `/api/instances/${id}/restart-config`)
  if (detailId !== id) return
  document.getElementById('cfg-auto-restart').checked = cfg.auto_restart
  document.getElementById('cfg-max-attempts').value   = cfg.max_attempts
  document.getElementById('cfg-delay-secs').value     = cfg.delay_secs
  document.getElementById('cfg-schedule').value       = cfg.schedule ?? ''
  document.getElementById('cfg-warning-secs').value   = cfg.warning_secs
}

async function saveRestartConfig(id) {
  await api('POST', `/api/instances/${id}/restart-config`, {
    auto_restart:  document.getElementById('cfg-auto-restart').checked,
    max_attempts:  parseInt(document.getElementById('cfg-max-attempts').value, 10),
    delay_secs:    parseInt(document.getElementById('cfg-delay-secs').value, 10),
    schedule:      document.getElementById('cfg-schedule').value.trim() || null,
    warning_secs:  parseInt(document.getElementById('cfg-warning-secs').value, 10),
  })
}

// ─── Java config ──────────────────────────────────────────────────────────────

function recommendedJava(mcVersion) {
  const parts = (mcVersion || '').split('.')
  if (parts[0] !== '1') return 25   // year-based versions (26.1+)
  const minor = parseInt(parts[1] || '21', 10)
  const patch = parseInt(parts[2] || '0', 10)
  if (minor <= 16) return 8
  if (minor <= 19) return 17
  if (minor === 20 && patch < 5) return 17
  return 21
}

async function loadJavaConfig(id) {
  const inst = instances.get(id)
  const currentPath = inst?.java_path ?? null
  const version = inst?.minecraft_version ?? ''

  const noteEl = document.getElementById('java-required-note')
  if (noteEl) noteEl.textContent = `Minecraft ${version} needs Java ${recommendedJava(version)}`

  const ramEl = document.getElementById('cfg-max-ram')
  if (ramEl) ramEl.value = inst?.max_ram_mb ? +(inst.max_ram_mb / 1024).toFixed(2) : ''

  const select = document.getElementById('cfg-java-select')
  if (!select) return

  select.innerHTML = '<option value="">System default</option>'

  try {
    const data = await api('GET', '/api/java/installs')
    const sysVer = data.system_version ? ` (Java ${data.system_version})` : ''
    select.options[0].textContent = `System default${sysVer}`

    for (const install of (data.installs || [])) {
      const opt = document.createElement('option')
      opt.value = install.path
      opt.textContent = `Java ${install.version} — ${install.path}`
      select.appendChild(opt)
    }

    // If current path isn't in the detected list, add it so it's visible
    if (currentPath && ![...select.options].some(o => o.value === currentPath)) {
      const opt = document.createElement('option')
      opt.value = currentPath
      opt.textContent = `Current: ${currentPath}`
      select.appendChild(opt)
    }

    const customOpt = document.createElement('option')
    customOpt.value = '__custom__'
    customOpt.textContent = 'Custom path…'
    select.appendChild(customOpt)

    select.value = currentPath || ''
    if (select.value !== (currentPath || '') && currentPath) {
      select.value = '__custom__'
      document.getElementById('cfg-java-custom').value = currentPath
    }
  } catch {
    // Leave dropdown with just "System default" — non-fatal
  }

  onJavaSelectChange()
}

function onJavaSelectChange() {
  const val = document.getElementById('cfg-java-select')?.value
  const row = document.getElementById('cfg-java-custom-row')
  if (!row) return
  row.classList.toggle('hidden', val !== '__custom__')
}

/** Returns a warning when the saved memory limit won't take effect. */
async function saveJavaConfig(id) {
  const select = document.getElementById('cfg-java-select')
  let javaPath = select.value
  if (javaPath === '__custom__') {
    javaPath = document.getElementById('cfg-java-custom').value.trim() || null
  } else if (!javaPath) {
    javaPath = null
  }

  const ramGb = parseFloat(document.getElementById('cfg-max-ram').value)
  const maxRamMb = ramGb > 0 ? Math.round(ramGb * 1024) : null

  const res = await api('POST', `/api/instances/${id}/java-config`, { java_path: javaPath, max_ram_mb: maxRamMb })
  const inst = instances.get(id)
  if (inst) {
    inst.java_path  = javaPath
    inst.max_ram_mb = maxRamMb
    if (detailId === id) refreshTiles(inst)
  }
  return res?.warning
}

const _settingsMsgTimers = {}
function showSettingsMsg(elId, text, type) {
  const el = document.getElementById(elId)
  if (!el) return
  el.textContent = text
  el.className = 'settings-msg' + (type ? ' ' + type : '')
  el.classList.remove('hidden')
  if (_settingsMsgTimers[elId]) clearTimeout(_settingsMsgTimers[elId])
  if (type === 'success') _settingsMsgTimers[elId] = setTimeout(() => el.classList.add('hidden'), 5000)
}

// ─── Update version wizard ────────────────────────────────────────────────────
const LOADERS_WITH_UPDATES = "Version updates are available for NeoForge, Forge and Fabric servers."

let _updateId   = null      // server the dialog is about
let _updateMode = 'loader'  // 'pack', 'loader', 'mods' or 'datapacks'
let _updatePack = null      // { title, installed_version_id, versions }

const el$ = id => document.getElementById(id)
const showIf = (id, isShown) => el$(id).classList.toggle('hidden', !isShown)

function showUpdateError(msg) {
  el$('update-error').textContent = msg
  showIf('update-error', !!msg)
}

/** kind: 'version', 'mods' or 'datapacks'; onlyProject ticks just that mod or datapack. */
async function openUpdateModal(kind, onlyProject = null) {
  const id = detailId
  const inst = instances.get(id)
  if (!inst) return
  _updateId = id
  let current = null
  try { current = await api('GET', `/api/instances/${id}/update`) } catch { /* starting one will tell */ }
  if (_updateId !== id) return
  if (current && isUpdateActive(current.phase)) {
    showUpdateProgress(current)
    return
  }

  showIf('update-step-1', true)
  showIf('update-step-2', false)
  showIf('update-ftb-link', false)
  showIf('update-mods', false)
  showIf('update-mc-note', false)
  showUpdateError('')
  el$('update-form').reset()
  el$('update-title').textContent = { version: 'Update version', mods: 'Update mods', datapacks: 'Update datapacks' }[kind]
  renderUpdateRunningNote(inst)
  showIf('update-modal-backdrop', true)

  showIf('update-current-ver', kind === 'version')
  if (kind !== 'version') {
    showIf('update-mode', false)
    renderContentChoices(kind, onlyProject)
    setUpdateMode(kind)
    return
  }
  const name = LOADER_NAMES[inst.loader] ?? inst.loader ?? 'Unknown loader'
  el$('update-current-ver').textContent = `Current: ${name} ${inst.loader_version ?? ''} · MC ${inst.minecraft_version}`
  el$('update-loader-ver-label').textContent = `New ${name} Version`
  openPackOrLoaderUpdate(inst)
}

function openPackOrLoaderUpdate(inst) {
  // Servers made from a modpack update the whole pack by default
  const isPack = !!inst.pack_source
  showIf('update-mode', isPack)
  showIf('update-ftb-link', !isPack)
  _updatePack = null
  setUpdateMode(isPack ? 'pack' : 'loader')
  if (isPack) loadUpdatePackVersions(inst.id)
  loadUpdateLoaderVersions(inst)
}

function renderUpdateRunningNote(inst) {
  const isUp = !isStopped(inst)
  showIf('update-running', isUp)
  const players = inst.players ?? []
  el$('update-running-note').textContent = !isUp ? ''
    : (players.length ? `Online now: ${players.join(', ')}. ` : 'Nobody is online, so there will be no wait. ') +
      'The server stops for the update and comes back by itself.'
}

async function loadUpdateLoaderVersions(inst) {
  const mcSel  = el$('update-mc-ver')
  const verSel = el$('update-loader-ver')
  const fail = (msg) => {
    mcSel.innerHTML = verSel.innerHTML = ''
    if (_updateMode === 'loader') showUpdateError(msg)   // a modpack can still be updated as a whole
    renderUpdateSubmit()
  }
  if (!LOADER_NAMES[inst.loader]) return fail(LOADERS_WITH_UPDATES)

  setSelectLoading(mcSel, verSel)
  renderUpdateSubmit()
  let entries
  try {
    entries = await fetchLoaderVersions(inst.loader)
  } catch (err) {
    return fail(`Failed to load ${LOADER_NAMES[inst.loader]} versions: ${err.message}`)
  }
  if (_updateId !== inst.id) return

  // Worlds can't be opened by older Minecraft versions, so only offer the current one and newer
  const choices = entries.filter(e => compareMcVersions(e.minecraft, inst.minecraft_version) >= 0)
  fillSelect(mcSel, choices.map(e => e.minecraft))
  if (choices.some(e => e.minecraft === inst.minecraft_version)) mcSel.value = inst.minecraft_version
  renderUpdateLoaderVersions()
}

function setUpdateMode(mode) {
  _updateMode = mode
  document.querySelectorAll('#update-mode button').forEach(b => b.classList.toggle('active', b.dataset.mode === mode))
  showIf('update-pack-section', mode === 'pack')
  showIf('update-loader-section', mode === 'loader')
  showIf('update-content-section', mode === 'mods' || mode === 'datapacks')
  _isUpdateChecked = true
  _updateCheck++
  showUpdateError('')
  // The mod check only applies to Minecraft version changes in loader mode
  if (mode === 'loader') checkUpdateMods(instances.get(_updateId), el$('update-mc-ver').value)
  if (mode === 'pack' && _updatePack) previewPackUpdate()
  renderUpdateSubmit()
}

// ── What gets updated ──

// False while the choice made is still being checked, or when that failed
let _isUpdateChecked = true
let _updateCheck = 0

function updateRequest() {
  if (_updateMode === 'pack') {
    const version_id = el$('update-pack-version').value
    const installed_version_id = _updatePack?.installed_version_id ? null : el$('update-pack-installed').value
    return version_id && _updatePack ? { kind: 'modpack', version_id, installed_version_id } : null
  }
  if (_updateMode === 'loader') {
    const minecraft_version = el$('update-mc-ver').value
    const loader_version    = el$('update-loader-ver').value
    return minecraft_version && loader_version ? { kind: 'version', minecraft_version, loader_version } : null
  }
  const project_ids = [...document.querySelectorAll('#update-content-section input:checked')].map(i => i.value)
  return project_ids.length ? { kind: _updateMode, project_ids } : null
}

function renderUpdateSubmit() {
  const btn = el$('btn-update-submit')
  const request = updateRequest()
  btn.disabled = !request || !_isUpdateChecked
  const count = request?.project_ids?.length
  btn.textContent = count ? `Update ${count} ${count === 1 ? _updateMode.slice(0, -1) : _updateMode}` : 'Update'
}

function renderContentChoices(kind, onlyProject) {
  const updates = (kind === 'mods' ? modsData : datapacksData).get(_updateId)?.updates ?? []
  const hasPackMods = updates.some(u => u.from_pack)
  el$('update-content-section').innerHTML = (hasPackMods
    ? '<div class="update-mods-note">Mods from the modpack are best updated with the pack: its author tests those versions together.</div>' : '') +
    `<ul>${updates.map(u => `<li class="pick">
      <label><input type="checkbox" value="${esc(u.project_id)}" onchange="renderUpdateSubmit()"
        ${(onlyProject ? u.project_id === onlyProject : !u.from_pack) ? 'checked' : ''}>
        <span class="update-mods-name">${esc(u.name)}${u.from_pack ? ' <span class="tag">from the modpack</span>' : ''}</span></label>
      <span class="update-mods-detail">${esc(u.installed_version_number)} → ${esc(u.latest_version_number)}</span></li>`).join('')}</ul>`
}

async function loadUpdatePackVersions(id) {
  const newSel = el$('update-pack-version')
  const oldSel = el$('update-pack-installed')
  setSelectLoading(newSel)
  showIf('update-pack-preview', false)
  let pack
  try {
    pack = await api('GET', `/api/instances/${id}/modpack/versions`)
  } catch (err) {
    newSel.innerHTML = ''
    if (_updateId === id && _updateMode === 'pack') showUpdateError(`Failed to load modpack versions: ${err.message}`)
    return
  }
  if (_updateId !== id) return
  _updatePack = pack

  const inst = instances.get(id)
  const known = pack.installed_version_id
  const installed = pack.versions.find(v => v.id === known)
  el$('update-current-ver').textContent =
    `Current: ${pack.title} ${installed?.version_number ?? '(version unknown)'} · ` +
    `${LOADER_NAMES[inst.loader] ?? inst.loader ?? ''} ${inst.loader_version ?? ''} · MC ${inst.minecraft_version}`

  // Unknown installed version: ask, suggesting the newest one for the current Minecraft version
  showIf('update-pack-installed-field', !known)
  if (!known) {
    oldSel.innerHTML = pack.versions.map(v => packVersionOption(v)).join('')
    oldSel.disabled = false
    const guess = pack.versions.find(v => v.game_versions.includes(inst.minecraft_version))
    if (guess) oldSel.value = guess.id
  }
  renderUpdatePackChoices()
}

function packVersionOption(v) {
  return `<option value="${esc(v.id)}">${esc(v.version_number)} — MC ${esc(v.game_versions.join(', '))}</option>`
}

function renderUpdatePackChoices() {
  const newSel = document.getElementById('update-pack-version')
  if (!_updatePack) return
  const installedId = _updatePack.installed_version_id ?? document.getElementById('update-pack-installed').value
  // Versions are newest first: offer the ones published after the installed version
  const idx = _updatePack.versions.findIndex(v => v.id === installedId)
  const newer = idx === -1 ? _updatePack.versions : _updatePack.versions.slice(0, idx)
  newSel.innerHTML = newer.length
    ? newer.map(v => packVersionOption(v)).join('')
    : '<option value="">Already on the newest version</option>'
  newSel.disabled = !newer.length
  // Suggest the version the daily check found: the newest one may be for another Minecraft version
  const inst = instances.get(_updateId)
  const found = inst.available_updates.find(u => u.kind === 'pack')
  const suggested = found && newer.find(v => v.version_number === found.to && v.game_versions.includes(inst.minecraft_version))
  if (suggested) newSel.value = suggested.id
  previewPackUpdate()
}

function updateRowHTML(cls, name, detail) {
  return `<li class="${cls}"><span class="update-mods-name">${esc(name)}</span><span class="update-mods-detail">${detail}</span></li>`
}

// Show what the new pack version changes, and what happens to the owner's own changes
async function previewPackUpdate() {
  const box = el$('update-pack-preview')
  const check = ++_updateCheck
  const request = _updateMode === 'pack' ? updateRequest() : null
  _isUpdateChecked = !request
  showIf('update-pack-preview', !!request)
  renderUpdateSubmit()
  if (!request) return
  box.innerHTML = '<div class="update-mods-head">Checking what changes…</div>'
  const query = new URLSearchParams({ version_id: request.version_id })
  if (request.installed_version_id) query.set('installed_version_id', request.installed_version_id)
  let plan
  try {
    plan = await api('GET', `/api/instances/${_updateId}/modpack/preview?${query}`)
  } catch (err) {
    if (check === _updateCheck) box.innerHTML = `<div class="update-mods-head bad">Couldn't check the update: ${esc(err.message)}</div>`
    return
  }
  if (check !== _updateCheck) return
  _isUpdateChecked = true
  renderUpdateSubmit()

  const rows = [
    ...plan.replaced_yours.map(c => updateRowHTML('bad', c.name, `your ${esc(c.from)} becomes the pack's ${esc(c.to)}`)),
    ...plan.conflicts.map(f => updateRowHTML('bad', f, "changed by you and the pack · the pack's is used, yours is kept as .msm-old")),
    ...plan.stays_removed.map(n => updateRowHTML('unknown', n, "you removed it · stays out")),
    ...plan.stays_disabled.map(n => updateRowHTML('unknown', n, 'stays disabled')),
    ...plan.added.map(n => updateRowHTML('new', n, 'new')),
    ...plan.removed.map(n => updateRowHTML('bad', n, 'no longer in the pack · removed')),
    ...plan.updated.map(c => updateRowHTML('ok', c.name, `${esc(c.from)} → ${esc(c.to)}`)),
  ]
  const counts = [[plan.updated.length + plan.replaced_yours.length, 'updated'], [plan.added.length, 'added'], [plan.removed.length, 'removed']]
  const mods = counts.filter(([n]) => n).map(([n, what]) => `${n} ${what}`).join(', ')
  box.innerHTML = `<div class="update-mods-head">Mods: ${mods || 'no changes'}. Config and other files: ${plan.other_files || 'no'} change${plan.other_files === 1 ? '' : 's'}.</div>` +
    (rows.length ? `<ul>${rows.join('')}</ul>` : '')
}

// ── Servers imported before MSM recorded their FTB pack ──

let _ftbLinkPacks = []

async function searchFtbLink() {
  const term = el$('update-ftb-term').value.trim()
  if (!term) return
  const packSel = el$('update-ftb-pack')
  showUpdateError('')
  setSelectLoading(packSel)
  try {
    _ftbLinkPacks = ((await api('GET', `/api/ftb/search?term=${encodeURIComponent(term)}`)).packs ?? []).filter(p => p?.id)
  } catch (err) {
    _ftbLinkPacks = []
    showUpdateError(`Search failed: ${err.message}`)
  }
  packSel.innerHTML = _ftbLinkPacks.map(p => `<option value="${esc(p.id)}">${esc(p.name)}</option>`).join('') || '<option value="">No packs found</option>'
  packSel.disabled = !_ftbLinkPacks.length
  renderFtbLinkVersions()
}

function renderFtbLinkVersions() {
  const pack = _ftbLinkPacks.find(p => String(p.id) === el$('update-ftb-pack').value)
  const versions = [...(pack?.versions ?? [])].sort((a, b) => (b.updated || 0) - (a.updated || 0))
  const versionSel = el$('update-ftb-version')
  versionSel.innerHTML = versions.map(v => `<option value="${esc(v.id)}">${esc(v.name)}</option>`).join('')
  versionSel.disabled = el$('btn-ftb-link').disabled = !versions.length
  // Suggest the newest version for the same Minecraft and loader version
  const inst = instances.get(_updateId)
  const has = (v, value) => (v.targets ?? []).some(t => t.version === value)
  const guess = versions.find(v => has(v, inst.minecraft_version) && has(v, inst.loader_version)) ?? versions.find(v => has(v, inst.minecraft_version))
  if (guess) versionSel.value = guess.id
}

async function saveFtbLink() {
  const id = _updateId
  try {
    await api('POST', `/api/instances/${id}/modpack/ftb`, {
      pack_id: Number(el$('update-ftb-pack').value), version_id: Number(el$('update-ftb-version').value),
    })
  } catch (err) {
    showUpdateError(err.message)
    return
  }
  if (_updateId === id) openPackOrLoaderUpdate({ ...instances.get(id), pack_source: 'ftb' })
}

function renderUpdateLoaderVersions() {
  const inst  = instances.get(_updateId)
  const mc    = document.getElementById('update-mc-ver').value
  const entry = cachedLoaderVersions(inst?.loader).find(e => e.minecraft === mc)
  fillLoaderVersionSelect(document.getElementById('update-loader-ver'), entry?.loaders ?? [])
  document.getElementById('update-mc-note').classList.toggle('hidden', !inst || mc === inst.minecraft_version)
  if (_updateMode === 'loader') checkUpdateMods(inst, mc)
  renderUpdateSubmit()
}

// Moving to another Minecraft version brings the mods along: show what will happen to each first
async function checkUpdateMods(inst, mc) {
  const box = document.getElementById('update-mods')
  const check = ++_updateCheck
  if (!inst || !mc || mc === inst.minecraft_version) {
    box.classList.add('hidden')
    _isUpdateChecked = true
    renderUpdateSubmit()
    return
  }
  box.classList.remove('hidden')
  box.innerHTML = `<div class="update-mods-head">Checking your mods for Minecraft ${esc(mc)}…</div>`
  _isUpdateChecked = false
  renderUpdateSubmit()
  let plan
  try {
    plan = await api('GET', `/api/instances/${inst.id}/update-version/mods?minecraft_version=${encodeURIComponent(mc)}`)
  } catch (err) {
    if (check !== _updateCheck) return
    box.innerHTML = `<div class="update-mods-head bad">Couldn't check the mods: ${esc(err.message)}</div>`
    return
  }
  if (check !== _updateCheck) return

  const total = plan.updates.length + plan.compatible.length + plan.missing.length + plan.unknown.length
  _isUpdateChecked = true
  renderUpdateSubmit()
  if (!total) { box.classList.add('hidden'); return }

  const rows = [
    ...plan.updates.map(u => updateRowHTML('ok', u.name, `${esc(u.installed_version_number)} → ${esc(u.latest_version_number)}`)),
    ...plan.dependencies.map(d => updateRowHTML('new', d.name, `new · required by ${esc(d.required_by)}`)),
    ...plan.compatible.map(n => updateRowHTML('ok', n, 'already compatible')),
    ...plan.missing.map(m => updateRowHTML('bad', m.name, m.needs ? `needs ${esc(m.needs)}, which has no version yet · will be disabled` : 'no version yet · will be disabled')),
    ...plan.unknown.map(n => updateRowHTML('unknown', n, 'not on Modrinth · left as is')),
  ]
  const problems = plan.missing.length + plan.unknown.length
  let head
  if (!problems) {
    head = `<div class="update-mods-head good">✓ All ${total} mods are ready for Minecraft ${esc(mc)}</div>`
  } else {
    const parts = []
    if (plan.missing.length) parts.push(`${plan.missing.length} ${plan.missing.length === 1 ? "doesn't" : "don't"} support Minecraft ${esc(mc)} yet and will be disabled`)
    if (plan.unknown.length) parts.push(`${plan.unknown.length} can't be checked`)
    head = `<div class="update-mods-head bad">⚠ ${parts.join('; ')}.</div>` +
      `<div class="update-mods-note">Blocks and items from disabled mods disappear from the world. Wait for an update, or go ahead: the backup lets you roll back.</div>`
  }
  box.innerHTML = head + `<ul>${rows.join('')}</ul>`
}

function closeUpdateModal() {
  document.getElementById('update-modal-backdrop').classList.add('hidden')
}

function updateBackdropClose(e) {
  if (e.target === e.currentTarget) closeUpdateModal()
}

async function submitUpdate(e) {
  e.preventDefault()
  const id = _updateId
  const request = updateRequest()
  if (!request) return
  el$('btn-update-submit').disabled = true
  showUpdateError('')
  showUpdateProgress({ phase: 'preparing', lines: [], error: null })
  try {
    await api('POST', `/api/instances/${id}/update`, { ...request, warning_secs: Number(el$('update-warning-secs').value) })
  } catch (err) {
    if (_updateId !== id) return
    showIf('update-step-1', true)
    showIf('update-step-2', false)
    renderUpdateSubmit()
    showUpdateError(err.message)
  }
}

// ── Progress ──

const UPDATE_PHASES = {
  preparing: 'Checking and downloading — the server is untouched so far.',
  countdown: 'Warning players before stopping the server…',
  working:   'Updating — this can take several minutes. You can close this window.',
  done:      'Update finished.',
  failed:    'The update failed.',
  cancelled: 'Cancelled.',
}

function isUpdateActive(phase) {
  return ['preparing', 'countdown', 'working'].includes(phase)
}

function showUpdateProgress({ phase, lines, error }) {
  showIf('update-step-1', false)
  showIf('update-step-2', true)
  showIf('update-modal-backdrop', true)
  el$('update-log-output').innerHTML = ''
  lines.forEach(line => appendUpdateLog(line))
  if (error) appendUpdateLog(error, true)
  renderUpdatePhase(phase)
}

function renderUpdatePhase(phase) {
  el$('update-progress-msg').textContent = UPDATE_PHASES[phase] ?? ''
  showIf('btn-update-cancel', phase === 'preparing' || phase === 'countdown')
}

function appendUpdateLog(msg, isError = false) {
  const log = el$('update-log-output')
  const line = document.createElement('div')
  line.className = 'setup-log-line' + (isError ? ' setup-log-error' : '')
  line.textContent = msg
  log.appendChild(line)
  log.scrollTop = log.scrollHeight
}

async function cancelUpdate() {
  try {
    await api('DELETE', `/api/instances/${_updateId}/update`)
  } catch (err) {
    showToast('Update', err.message, 'warning')
  }
}

function onUpdateFinished(id, error) {
  // What's installed may have changed, even when an update was undone
  for (const [data, load] of [[modsData, loadMods], [datapacksData, loadDatapacks]]) {
    data.delete(id)
    if (detailId === id) load(id)
  }
  if (detailId === id) refreshDetail(instances.get(id))

  const isCancelled = !!error?.startsWith('Update cancelled')
  const isWatching = _updateId === id && !el$('update-modal-backdrop').classList.contains('hidden')
  if (_updateId === id) {
    if (error) appendUpdateLog(error, !isCancelled)
    renderUpdatePhase(isCancelled ? 'cancelled' : error ? 'failed' : 'done')
  }
  if (!isWatching) showToast(instances.get(id)?.display_name ?? id, error ?? 'Update finished', error ? 'error' : 'success')
}

// ─── Toasts ───────────────────────────────────────────────────────────────────
function showToast(title, msg, type = 'info', duration = type === 'error' ? 10000 : 5000) {
  const container = document.getElementById('toast-container')
  if (!container) return
  const id = ++_toastId
  const icons = { success: 'check', warning: 'warning', error: 'warning', info: 'bell' }
  const el = document.createElement('div')
  el.className = `toast toast-${type}`
  el.id = `toast-${id}`
  el.innerHTML = `
    <span class="toast-icon">${icon(icons[type])}</span>
    <div class="toast-body">
      <div class="toast-title">${esc(title)}</div>
      ${msg ? `<div class="toast-msg">${esc(msg)}</div>` : ''}
    </div>
    <button class="toast-close" onclick="dismissToast(${id})" type="button" aria-label="Dismiss">${icon('close')}</button>`
  container.appendChild(el)
  setTimeout(() => dismissToast(id), duration)
}

function dismissToast(id) {
  const el = document.getElementById('toast-' + id)
  if (!el || el.classList.contains('removing')) return
  el.classList.add('removing')
  setTimeout(() => el.remove(), 200)
}

// ─── Command macros ───────────────────────────────────────────────────────────
function toggleMacros() {
  macrosOpen = !macrosOpen
  document.getElementById('macros-panel')?.classList.toggle('hidden', !macrosOpen)
  document.getElementById('btn-macros').textContent = macrosOpen ? 'Done' : 'Edit quick commands'
  if (macrosOpen) renderMacros()
}

function renderMacroChips() {
  document.getElementById('macro-chips').innerHTML = cmdMacros.map((m, i) =>
    `<button type="button" class="chip" onclick="runMacro(${i})" title="${esc(m.cmd)}">${esc(m.name)}</button>`).join('')
}
window.addEventListener('DOMContentLoaded', renderMacroChips)

function renderMacros() {
  renderMacroChips()
  document.getElementById('macros-panel').innerHTML = `
    <div class="rows">${cmdMacros.map((m, i) => `
      <div class="row">
        <div class="row-main"><div class="row-title">${esc(m.name)}</div><div class="row-sub"><code>${esc(m.cmd)}</code></div></div>
        <button class="btn-icon" onclick="deleteMacro(${i})" type="button" aria-label="Delete ${esc(m.name)}">${icon('close')}</button>
      </div>`).join('') || '<p class="empty-note">Save commands you use often and run them with one tap.</p>'}</div>
    <div class="macros-add-row">
      <input id="macro-name-input" type="text" placeholder="Name" aria-label="Name" autocomplete="off" maxlength="24"
             onkeydown="if(event.key==='Enter')saveMacro()">
      <input id="macro-cmd-input" type="text" placeholder="Command" aria-label="Command" autocomplete="off"
             onkeydown="if(event.key==='Enter')saveMacro()">
      <button class="btn-outline" onclick="saveMacro()" type="button">Add</button>
    </div>`
}

function saveMacro() {
  const name = document.getElementById('macro-name-input')?.value.trim()
  const cmd  = document.getElementById('macro-cmd-input')?.value.trim()
  if (!name || !cmd) return
  cmdMacros.push({ name, cmd })
  localStorage.setItem('cmd_macros', JSON.stringify(cmdMacros))
  renderMacros()
}

function deleteMacro(index) {
  cmdMacros.splice(index, 1)
  localStorage.setItem('cmd_macros', JSON.stringify(cmdMacros))
  renderMacros()
}

function runMacro(index) {
  const m = cmdMacros[index]
  if (!m || !detailId) return
  api('POST', `/api/instances/${detailId}/cmd`, { command: m.cmd }).catch(e => showActionError(detailId, e.message))
}

// ─── Disk usage ───────────────────────────────────────────────────────────────
async function loadDiskUsage(id) {
  if (!id) return
  const el = document.getElementById('disk-usage-content')
  if (!el) return
  el.innerHTML = '<div class="empty-note">Computing…</div>'
  try {
    const data = await api('GET', `/api/instances/${id}/disk-usage`)
    renderDiskUsage(data)
  } catch (e) {
    el.innerHTML = `<div class="empty-note">${esc(e.message)}</div>`
  }
}

function renderDiskUsage(data) {
  const el = document.getElementById('disk-usage-content')
  if (!el) return
  const maxBytes = Math.max(data.server_dir_size_bytes, data.backup_size_bytes, 1)
  function row(label, bytes, color) {
    const pct = Math.min(100, (bytes / maxBytes) * 100).toFixed(1)
    return `<div class="disk-row">
      <span class="disk-label">${esc(label)}</span>
      <div class="disk-bar-wrap"><div class="disk-bar" style="width:${pct}%;background:${color}"></div></div>
      <span class="disk-size">${fmtSize(bytes)}</span>
    </div>`
  }
  el.innerHTML = `<div class="disk-usage">
    ${row('World',      data.world_size_bytes,      'var(--green)')}
    ${row('Server dir', data.server_dir_size_bytes, 'var(--blue)')}
    ${row('Backups',    data.backup_size_bytes,     'var(--amber)')}
  </div>${data.free_bytes == null ? '' : `<p class="settings-hint">${fmtSize(data.free_bytes)} free on this disk</p>`}`
}

// ─── Stats tab ────────────────────────────────────────────────────────────────
let statsWindow = '24h'
const _charts = {}

function setStatsWindow(w) {
  statsWindow = w
  document.querySelectorAll('.stats-window-btn').forEach(b => b.classList.toggle('active', b.dataset.w === w))
  if (detailId) loadStats(detailId)
}

async function loadStats(id) {
  if (!id) return
  const window = statsWindow
  try {
    const [data, players] = await Promise.all([
      api('GET', `/api/instances/${id}/metrics?window=${window}`),
      api('GET', `/api/instances/${id}/player-stats?window=${window}`),
    ])
    if (detailId !== id || statsWindow !== window) return
    renderStats(data)
    renderPlayerStats(players)
  } catch (e) {
    if (detailId === id) document.getElementById('stats-summary').textContent = e.message
  }
}

function renderStats(data) {
  const { metrics, events, summary } = data

  const crashes = summary.crash_count
  document.getElementById('stats-summary').innerHTML = [
    `Up <b>${summary.uptime_pct.toFixed(0)}%</b> of the time`,
    summary.avg_tps != null && `average <b>${summary.avg_tps.toFixed(1)}</b> TPS`,
    `peak <b>${summary.peak_players}</b> ${summary.peak_players === 1 ? 'player' : 'players'}`,
    `<b class="${crashes ? 'bad' : ''}">${crashes}</b> ${crashes === 1 ? 'crash' : 'crashes'}`,
  ].filter(Boolean).map(part => `<span>${part}</span>`).join('')

  const hasMetrics = metrics.length > 0
  document.getElementById('stats-no-data').classList.toggle('hidden', hasMetrics)
  document.getElementById('stats-charts').classList.toggle('hidden', !hasMetrics)
  renderEvents(events)
  if (!hasMetrics) return

  const labels = metrics.map(m => fmtChartTime(m.ts))
  renderChart('chart-tps',     labels, metrics.map(m => m.tps),     'TPS',        '#5fd38d', 20)
  renderChart('chart-ram',     labels, metrics.map(m => m.ram_mb == null ? null : +(m.ram_mb / 1024).toFixed(2)), 'Memory, GB', '#8db7e8', null)
  renderChart('chart-players', labels, metrics.map(m => m.players), 'Players',    '#f3b95f', null, { precision: 0 })
  renderChart('chart-cpu',     labels, metrics.map(m => m.cpu_pct), 'CPU, %',     '#c9a2ef', 100)
}

const RECENT_EVENTS = 6
const EVENT_LABELS  = { started: 'Server started', stopped: 'Server stopped', crashed: 'Server crashed' }

function renderEvents(events) {
  const latest = [...events].sort((a, b) => b.ts - a.ts).slice(0, RECENT_EVENTS)
  document.getElementById('stats-events').innerHTML = latest.map(e => `
    <div class="row row-compact">
      <div class="row-main"><div class="row-title ${e.event === 'crashed' ? 'bad' : ''}">${esc(EVENT_LABELS[e.event] ?? e.event)}</div>
      <div class="row-sub">${esc(fmtDate(e.ts))}</div></div>
    </div>`).join('') || '<p class="empty-note">Nothing in this period.</p>'
}

function renderChart(canvasId, labels, rawData, label, color, suggestedMax, yTicks = {}) {
  // Destroy old chart instance if it exists
  if (_charts[canvasId]) { _charts[canvasId].destroy() }

  const canvas = document.getElementById(canvasId)
  if (!canvas) return

  // Replace nulls with NaN so Chart.js draws gaps
  const data = rawData.map(v => (v == null ? NaN : v))

  _charts[canvasId] = new Chart(canvas, {
    type: 'line',
    data: {
      labels,
      datasets: [{
        label,
        data,
        borderColor: color,
        backgroundColor: hexToRgba(color, 0.12),
        borderWidth: 1.5,
        pointRadius: 0,
        pointHoverRadius: 3,
        fill: true,
        tension: 0.3,
        spanGaps: false,
      }]
    },
    options: {
      responsive: true,
      maintainAspectRatio: false,
      animation: false,
      plugins: {
        legend: { display: false },
        tooltip: {
          mode: 'index',
          intersect: false,
          backgroundColor: '#161719',
          titleColor: '#b4b7bb',
          bodyColor: '#f1f1ef',
          borderColor: '#36393e',
          borderWidth: 1,
        },
      },
      scales: {
        x: {
          ticks: { color: '#b4b7bb', maxTicksLimit: 5, maxRotation: 0, font: { size: 12 } },
          grid:  { color: 'rgba(255,255,255,.07)' },
        },
        y: {
          min: 0,
          suggestedMax: suggestedMax || undefined,
          ticks: { color: '#b4b7bb', font: { size: 12 }, ...yTicks },
          grid:  { color: 'rgba(255,255,255,.07)' },
        },
      },
    }
  })
}

function fmtChartTime(ts) {
  const d = new Date(ts * 1000)
  const h = d.getHours().toString().padStart(2, '0')
  const m = d.getMinutes().toString().padStart(2, '0')
  if (statsWindow === '7d') {
    return `${(d.getMonth()+1)}/${d.getDate()} ${h}:${m}`
  }
  return `${h}:${m}`
}

function hexToRgba(hex, alpha) {
  const r = parseInt(hex.slice(1, 3), 16)
  const g = parseInt(hex.slice(3, 5), 16)
  const b = parseInt(hex.slice(5, 7), 16)
  return `rgba(${r},${g},${b},${alpha})`
}

function renderPlayerStats(data) {
  const el = document.getElementById('stats-players')
  if (!el) return
  if (!data || data.stats.length === 0) { el.innerHTML = '<p class="empty-note">Nobody has played in this period.</p>'; return }

  function fmtTs(ts) {
    return new Date(ts * 1000).toLocaleDateString()
  }

  const rows = data.stats.map(s => `
    <tr>
      <td class="stats-player-name">${esc(s.player)}</td>
      <td>${s.sessions}</td>
      <td>${s.total_secs ? fmtDuration(s.total_secs) : '–'}</td>
      <td>${fmtTs(s.last_seen)}</td>
    </tr>`).join('')

  el.innerHTML = `
    <table class="stats-player-table">
      <thead><tr><th>Player</th><th>Sessions</th><th>Time</th><th>Last seen</th></tr></thead>
      <tbody>${rows}</tbody>
    </table>`
}

// ─── Backup and alert settings ────────────────────────────────────────────────────────────

async function loadBackupConfig(id) {
  const data = await api('GET', `/api/instances/${id}/backup-config`)
  if (detailId !== id) return
  document.getElementById('backup-enabled').checked    = !!data.enabled
  document.getElementById('backup-schedule').value     = data.schedule ?? ''
  document.getElementById('backup-keep').value         = data.keep_count ?? 10
  document.getElementById('backup-world-only').checked = !!data.world_only
  document.getElementById('backup-cloud').checked      = data.cloud
  document.getElementById('backup-cloud-keep').value   = data.cloud_keep
}

async function saveBackupConfig(id) {
  await api('POST', `/api/instances/${id}/backup-config`, {
    enabled:    document.getElementById('backup-enabled').checked,
    schedule:   document.getElementById('backup-schedule').value.trim() || null,
    keep_count: parseInt(document.getElementById('backup-keep').value, 10),
    world_only: document.getElementById('backup-world-only').checked,
    cloud:      document.getElementById('backup-cloud').checked,
    cloud_keep: parseInt(document.getElementById('backup-cloud-keep').value, 10),
  })
  fetchBackupConfig(id)
}

async function loadAlertsConfig(id) {
  const data = await api('GET', `/api/instances/${id}/alerts-config`)
  if (detailId !== id) return
  document.getElementById('alert-enabled').checked = !!data.enabled
  document.getElementById('alert-tps-min').value = data.tps_min ?? 15
  document.getElementById('alert-tps-consecutive').value = data.tps_consecutive ?? 3
  document.getElementById('alert-ram-pct').value = data.ram_pct_max ?? 90
  document.getElementById('alert-max-ram').value = data.max_ram_mb ?? 0
}

async function saveAlertsConfig(id) {
  const body = {
    enabled:          document.getElementById('alert-enabled').checked,
    tps_min:          parseFloat(document.getElementById('alert-tps-min').value),
    tps_consecutive:  parseInt(document.getElementById('alert-tps-consecutive').value, 10),
    ram_pct_max:      parseInt(document.getElementById('alert-ram-pct').value, 10),
    max_ram_mb:       parseInt(document.getElementById('alert-max-ram').value, 10) || 0,
  }
  await api('POST', `/api/instances/${id}/alerts-config`, body)
}

// ─── Scheduled commands ───────────────────────────────────────────────────────

async function loadSchedules(id) {
  if (!id) return
  try {
    const data = await api('GET', `/api/instances/${id}/schedules`)
    renderSchedules(data)
  } catch { /* silent */ }
}

function renderSchedules(list) {
  const el = document.getElementById('schedules-list')
  if (!el) return
  if (!list || list.length === 0) { el.innerHTML = ''; return }
  el.innerHTML = list.map(s => `
    <div class="row">
      <div class="row-main"><div class="row-title">${esc(s.name)}</div><div class="row-sub"><code>${esc(s.command)}</code> every ${fmtInterval(s.interval_secs)}</div></div>
      <input type="checkbox" ${s.enabled ? 'checked' : ''} aria-label="${esc(s.name)} enabled"
        onchange="toggleSchedule(${jsArg(s.name)}, this.checked, ${s.interval_secs}, ${jsArg(s.command)})">
      <button class="btn-icon" onclick="deleteSchedule(${jsArg(s.name)})" aria-label="Delete ${esc(s.name)}">${icon('close')}</button>
    </div>`).join('')
}

function fmtInterval(secs) {
  if (secs < 60) return `${secs}s`
  if (secs < 3600) return `${Math.round(secs / 60)}m`
  return `${Math.round(secs / 3600)}h`
}

async function addSchedule() {
  if (!detailId) return
  const name     = document.getElementById('sched-name').value.trim()
  const cmd      = document.getElementById('sched-cmd').value.trim()
  const interval = parseInt(document.getElementById('sched-interval').value, 10)
  if (!name || !cmd || !interval || interval < 10) {
    showSettingsMsg('schedules-msg', 'Name, command and interval (≥10s) are required.', 'error')
    return
  }
  try {
    await api('POST', `/api/instances/${detailId}/schedules`, { name, command: cmd, interval_secs: interval, enabled: true })
    document.getElementById('sched-name').value = ''
    document.getElementById('sched-cmd').value = ''
    document.getElementById('sched-interval').value = ''
    await loadSchedules(detailId)
    showSettingsMsg('schedules-msg', 'Schedule added.', 'success')
  } catch (e) {
    showSettingsMsg('schedules-msg', e.message, 'error')
  }
}

async function toggleSchedule(name, enabled, interval_secs, command) {
  if (!detailId) return
  try {
    await api('POST', `/api/instances/${detailId}/schedules`, { name, command, interval_secs, enabled })
  } catch (e) {
    showSettingsMsg('schedules-msg', e.message, 'error')
    loadSchedules(detailId)
  }
}

async function deleteSchedule(name) {
  if (!detailId) return
  try {
    await api('DELETE', `/api/instances/${detailId}/schedules/${encodeURIComponent(name)}`)
    await loadSchedules(detailId)
    showSettingsMsg('schedules-msg', 'Schedule deleted.', 'success')
  } catch (e) {
    showSettingsMsg('schedules-msg', e.message, 'error')
  }
}

// ─── Starting, stopping, switching ────────────────────────────────────────────
function describeOnlinePlayers(inst) {
  const count = inst.players?.length ?? 0
  if (!count) return 'Nobody is online.'
  return `${count} ${count === 1 ? 'player' : 'players'} will be disconnected: ${inst.players.join(', ')}.`
}

function showActionError(id, message) {
  showToast(instances.get(id)?.display_name ?? id, message, 'error')
}

// Only one server can run, so starting a second one means switching to it
async function doStart(id) {
  const running = activeInstance()
  if (running && running.id !== id) return doSwitch(running, instances.get(id))
  try {
    await api('POST', `/api/instances/${id}/start`)
  } catch (err) {
    showActionError(id, err.message)
  }
}

async function doSwitch(from, to) {
  const isConfirmed = await askConfirm({
    title: `Switch to ${to.display_name}?`,
    body: `${from.display_name} is saved and stopped first. ${describeOnlinePlayers(from)}`,
    action: 'Switch',
  })
  if (isConfirmed) runPowerChange({ title: `Switching to ${to.display_name}`, from, to, path: `/api/instances/${to.id}/switch` })
}

async function doRestart(id) {
  const inst = instances.get(id)
  const isConfirmed = await askConfirm({
    title: `Restart ${inst.display_name}?`,
    body: `The world is saved first. ${describeOnlinePlayers(inst)}`,
    action: 'Restart',
  })
  if (isConfirmed) runPowerChange({ title: `Restarting ${inst.display_name}`, from: inst, to: inst, path: `/api/instances/${id}/restart` })
}

async function doStop(id) {
  const inst = instances.get(id)
  const isConfirmed = await askConfirm({
    title: `Stop ${inst.display_name}?`,
    body: `The world is saved first. ${describeOnlinePlayers(inst)}`,
    action: 'Stop server',
    isDanger: true,
  })
  if (!isConfirmed) return
  try {
    await api('POST', `/api/instances/${id}/stop`)
  } catch (err) {
    showActionError(id, err.message)
  }
}

// Progress of a switch or restart, followed through the servers' status events
const POWER_STOPPING = 0, POWER_STARTING = 1, POWER_DONE = 2
let _power = null   // { title, fromId, toId, steps, step, hasStarted, error }

async function runPowerChange({ title, from, to, path }) {
  const power = _power = {
    title, fromId: from.id, toId: to.id, step: POWER_STOPPING, hasStarted: false, error: null,
    steps: [`Saving and stopping ${from.display_name}`, `Starting ${to.display_name}`, 'Ready to join'],
  }
  renderPowerDialog()
  document.getElementById('power-dialog').showModal()
  try {
    await api('POST', path)
  } catch (err) {
    power.error = err.message
    if (_power !== power) return
    renderPowerDialog()
    if (!document.getElementById('power-dialog').open) showActionError(to.id, err.message)
  }
}

function onPowerStatus(id, status) {
  const power = _power
  if (!power || power.error || power.step === POWER_DONE) return
  const isDown = status === 'stopped' || status === 'crashed'
  if (power.step === POWER_STOPPING && id === power.fromId && isDown) {
    power.step = POWER_STARTING
  } else if (power.step === POWER_STARTING && id === power.toId) {
    if (status === 'starting') power.hasStarted = true
    if (status === 'running') power.step = POWER_DONE
    if (isDown && power.hasStarted) power.error = 'The server stopped while starting. Check the console for the reason.'
  }
  renderPowerDialog()
}

function renderPowerDialog() {
  const { title, steps, step, error } = _power
  const isFinished = error || step === POWER_DONE
  document.getElementById('power-dialog').innerHTML = `
    <h2>${esc(title)}</h2>
    <ol class="steps">${steps.map((label, i) => {
      const isDone = i < step || step === POWER_DONE
      const state  = isDone ? 'done' : i > step ? '' : error ? 'failed' : 'current'
      return `<li class="${state}"><span class="step-dot">${isDone ? icon('check') : state === 'failed' ? icon('close') : ''}</span>${esc(label)}</li>`
    }).join('')}</ol>
    ${error ? `<p class="error-msg">${esc(error)}</p>` : ''}
    <form method="dialog" class="dialog-actions"><button class="btn-outline">${isFinished ? 'Close' : 'Hide'}</button></form>`
}

// ─── Utilities ────────────────────────────────────────────────────────────────
async function api(method, path, body) {
  const opts = { method, headers: {} }
  if (body) { opts.headers['Content-Type'] = 'application/json'; opts.body = JSON.stringify(body) }
  const res = await fetch(path, opts)
  if (res.status === 401 && path !== '/api/logout') {
    location.href = '/login'
    throw new Error('Not logged in')
  }
  if (res.status === 204) return
  const json = await res.json().catch(() => ({ error: res.statusText }))
  if (!res.ok) throw new Error(json.error ?? res.statusText)
  return json
}

// Like api(), for endpoints that send or return plain text
async function apiText(method, path, body) {
  const opts = { method, headers: {} }
  if (body !== undefined) { opts.headers['Content-Type'] = 'text/plain; charset=utf-8'; opts.body = body }
  const res = await fetch(path, opts)
  if (res.status === 401) { location.href = '/login'; throw new Error('Not logged in') }
  if (!res.ok) {
    const json = await res.json().catch(() => ({ error: res.statusText }))
    throw new Error(json.error ?? res.statusText)
  }
  return res.status === 204 ? '' : res.text()
}

function statusLabel(s) {
  return { running: 'Running', stopped: 'Stopped', starting: 'Starting', stopping: 'Stopping', crashed: 'Crashed' }[s] ?? s
}

function logLevel(line) {
  if (/\/(ERROR|FATAL)\]/.test(line)) return 'log-error'
  if (/\/WARN\]/.test(line))          return 'log-warn'
  if (/\/DEBUG\]/.test(line))         return 'log-debug'
  return 'log-info'
}

function fmtTime(ts) {
  return new Date(ts * 1000).toLocaleTimeString('en-GB', { hour12: false })
}

function esc(str) {
  return String(str).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;')
}

// A string as a JavaScript argument inside a double-quoted onclick="…" attribute
function jsArg(str) {
  return esc(JSON.stringify(str))
}

function slugify(s) {
  return s.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '')
}

function fmtSize(bytes) {
  if (bytes >= 1_073_741_824) return (bytes / 1_073_741_824).toFixed(1) + ' GB'
  if (bytes >= 1_048_576)     return (bytes / 1_048_576).toFixed(1) + ' MB'
  if (bytes >= 1_024)         return Math.round(bytes / 1_024) + ' KB'
  return bytes + ' B'
}

function fmtDuration(secs) {
  const hours   = Math.floor(secs / 3600)
  const minutes = Math.floor((secs % 3600) / 60)
  if (hours >= 24) return `${Math.floor(hours / 24)} d ${hours % 24} h`
  return hours > 0 ? `${hours} h ${minutes} min` : `${minutes} min`
}

function fmtDate(ts) {
  return new Date(ts * 1000).toLocaleString('en-GB', { dateStyle: 'medium', timeStyle: 'short' })
}

// ─── Discord notification toggles ────────────────────────────────────────────

async function openDiscordNotifyModal() {
  const res = await fetch('/api/discord-notify')
  if (!res.ok) {
    showToast('Discord isn\'t set up', 'Add a [discord] section to config.toml first.', 'warning')
    return
  }
  const cfg = await res.json()
  document.getElementById('dn-started').checked      = cfg.server_started
  document.getElementById('dn-stopped').checked      = cfg.server_stopped
  document.getElementById('dn-crashed').checked      = cfg.server_crashed
  document.getElementById('dn-backup-done').checked  = cfg.backup_done
  document.getElementById('dn-backup-failed').checked = cfg.backup_failed
  document.getElementById('dn-health-alerts').checked = cfg.health_alerts
  document.getElementById('dn-mods-installed').checked = cfg.mods_installed
  document.getElementById('dn-updates-available').checked = cfg.updates_available
  document.getElementById('discord-notify-msg').classList.add('hidden')
  document.getElementById('discord-notify-modal').classList.remove('hidden')
}

function closeDiscordNotifyModal() {
  document.getElementById('discord-notify-modal').classList.add('hidden')
}

function discordNotifyBackdropClose(e) {
  if (e.target === document.getElementById('discord-notify-modal')) closeDiscordNotifyModal()
}

async function saveDiscordNotify() {
  const body = {
    server_started:  document.getElementById('dn-started').checked,
    server_stopped:  document.getElementById('dn-stopped').checked,
    server_crashed:  document.getElementById('dn-crashed').checked,
    backup_done:     document.getElementById('dn-backup-done').checked,
    backup_failed:   document.getElementById('dn-backup-failed').checked,
    health_alerts:   document.getElementById('dn-health-alerts').checked,
    mods_installed:  document.getElementById('dn-mods-installed').checked,
    updates_available: document.getElementById('dn-updates-available').checked,
  }
  const res = await fetch('/api/discord-notify', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
  if (res.ok) {
    closeDiscordNotifyModal()
    showToast('Discord notifications saved', '', 'success')
  } else {
    const msg = document.getElementById('discord-notify-msg')
    msg.textContent = 'Failed to save'
    msg.classList.remove('hidden')
  }
}
