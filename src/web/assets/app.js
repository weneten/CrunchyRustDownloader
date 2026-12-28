(() => {
  'use strict';

  // =========================================================================
  // Constants & Application State
  // =========================================================================

  const MAX_LOGS = 2000;
  const PRESET_TEMPLATES = {
    default: '{series}/Season {season:02}/{series} - S{season:02}E{episode:02} - {title}.mkv',
    jellyfin: '{series}/Season {season:02}/{series} - S{season:02}E{episode:02} - {title}.mkv',
    plex: '{series}/Season {season:02}/{series} - S{season:02}E{episode:02} - {title}.mkv',
    short: '{series}/Season {season:02}/{episode:02} - {title}.mkv',
  };

  function resolveTemplateDisplay(template, resolved) {
    const raw = (template || '').trim();
    const key = raw.toLowerCase();
    if (PRESET_TEMPLATES[key]) return PRESET_TEMPLATES[key];
    return raw || resolved || PRESET_TEMPLATES.default;
  }

  const state = {
    version: '0.1.0',
    configPath: '',
    config: null,
    activeTab: 'discover',

    // Discover
    lastSearchQuery: '',
    searchResults: [],
    browseData: null,
    openSeasons: new Set(),
    selectedEpisodes: new Set(),
    expandedTrackIds: new Set(),
    episodeFilter: '',

    // Per-download options (initialized from config)
    dlOpts: {
      audioAll: false,
      audioLangs: [],
      subsAll: false,
      subsLangs: [],
      ccAll: false,
      ccLangs: [],
      mainAudioLang: '',
      mainSubsLang: '',
      trackNameLang: 'english',
      metadataLang: '',
      videoQuality: '1080p',
      videoCodec: 'auto',
      audioQuality: '192k',
      outputTemplate: '',
      outputDir: '',
      cleanSeasonTitles: true,
      filenameChars: 'native',
      embedChapters: true,
      embedCover: false,
      autoFonts: false,
      overwrite: false,
      noResume: false,
      debugManifest: false,
      customAudioPool: [],
      customSubsPool: [],
      customCcPool: [],
    },

    // Queue
    queue: [],
    paused: false,
    nextStartSecs: 0,
    queueFilter: 'all',

    // Archive
    archiveLoaded: false,
    archiveOutputDir: '',
    archiveEntries: [],
    archiveFilter: '',
    archiveStatusFilter: 'all',

    // Settings
    settingsDirty: false,
    settingsAttachments: [],

    // Logs
    logs: [],
    logFilter: '',
    logLevel: 'all',
    logAutoScroll: true,

    // SSE & Preview sequencing
    sseConnected: false,
    sseHadDisconnect: false,
    discoverPreviewSeq: 0,
    settingsPreviewSeq: 0,
    discoverPreviewTimer: null,
    settingsPreviewTimer: null,
  };

  // =========================================================================
  // Utilities (XSS-safe escaping, formatting, fetch wrapper)
  // =========================================================================

  const $ = (sel, root = document) => root.querySelector(sel);
  const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));

  function esc(val) {
    if (val === null || val === undefined) return '';
    return String(val)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function safeUrl(url) {
    if (!url || typeof url !== 'string') return '';
    const trimmed = url.trim();
    if (/^https?:\/\//i.test(trimmed)) return trimmed;
    return '';
  }

  function parseCsvList(str) {
    if (!str || typeof str !== 'string') return [];
    const seen = new Set();
    const out = [];
    for (const part of str.split(',')) {
      const v = part.trim();
      if (!v) continue;
      const key = v.toLowerCase();
      if (key === 'none') continue;
      if (!seen.has(key)) {
        seen.add(key);
        out.push(v);
      }
    }
    return out;
  }

  function uniqMerge(...lists) {
    const seen = new Set();
    const out = [];
    for (const list of lists) {
      if (!Array.isArray(list)) continue;
      for (const item of list) {
        if (!item) continue;
        const v = String(item).trim();
        if (!v || v.toLowerCase() === 'all' || v.toLowerCase() === 'none') continue;
        const k = v.toLowerCase();
        if (!seen.has(k)) {
          seen.add(k);
          out.push(v);
        }
      }
    }
    return out;
  }

  function formatSpeed(bytesPerSec) {
    const bps = Number(bytesPerSec) || 0;
    if (bps <= 0) return '0 B/s';
    const units = ['B/s', 'KB/s', 'MB/s', 'GB/s'];
    let i = 0;
    let val = bps;
    while (val >= 1024 && i < units.length - 1) {
      val /= 1024;
      i++;
    }
    return `${val >= 100 || i === 0 ? val.toFixed(0) : val.toFixed(1)} ${units[i]}`;
  }

  function formatBytes(bytes) {
    const b = Number(bytes) || 0;
    if (b <= 0) return '0 B';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let i = 0;
    let val = b;
    while (val >= 1024 && i < units.length - 1) {
      val /= 1024;
      i++;
    }
    return `${val >= 100 || i === 0 ? val.toFixed(0) : val.toFixed(1)} ${units[i]}`;
  }

  function isBrowseUrl(text) {
    const v = (text || '').trim();
    return /^https?:\/\//i.test(v) && (/\/series\//i.test(v) || /\/watch\//i.test(v));
  }

  async function apiFetch(url, opts = {}) {
    const init = { ...opts };
    if (init.json !== undefined) {
      init.body = JSON.stringify(init.json);
      init.headers = { 'Content-Type': 'application/json', ...(init.headers || {}) };
      delete init.json;
    }
    const res = await fetch(url, init);
    const text = await res.text();
    let data = null;
    if (text) {
      try {
        data = JSON.parse(text);
      } catch {
        data = { error: text };
      }
    }
    if (!res.ok) {
      const msg = (data && (data.error || data.message)) || `HTTP ${res.status} ${res.statusText}`;
      throw new Error(msg);
    }
    return data;
  }

  function toast(message, type = 'info', duration = 4200) {
    const container = $('#toast-container');
    const el = document.createElement('div');
    el.className = `toast ${type}`;
    el.textContent = message;
    container.appendChild(el);
    setTimeout(() => {
      el.style.opacity = '0';
      el.style.transform = 'translateY(6px)';
      el.style.transition = 'opacity 0.2s, transform 0.2s';
      setTimeout(() => el.remove(), 220);
    }, duration);
  }

  function setDiscoverStatus(kind, message) {
    const box = $('#discover-status');
    if (!kind) {
      box.className = 'inline-status hidden';
      box.innerHTML = '';
      return;
    }
    box.className = `inline-status ${kind}`;
    if (kind === 'loading') {
      box.innerHTML = `<span class="spinner" aria-hidden="true"></span><span>${esc(message)}</span>`;
    } else {
      box.textContent = message;
    }
  }

  // =========================================================================
  // Tab Navigation
  // =========================================================================

  function switchTab(tabName) {
    if (!['discover', 'queue', 'archive', 'settings', 'logs'].includes(tabName)) return;
    state.activeTab = tabName;
    for (const btn of $$('.nav-tab')) {
      const isActive = btn.dataset.tab === tabName;
      btn.classList.toggle('active', isActive);
      if (isActive) btn.setAttribute('aria-current', 'page');
      else btn.removeAttribute('aria-current');
    }
    for (const panel of $$('.tab-panel')) {
      panel.classList.toggle('active', panel.id === `tab-${tabName}`);
    }
    if (tabName === 'archive' && !state.archiveLoaded) {
      loadArchive();
    }
    if (tabName === 'logs') {
      renderLogs();
    }
    if (tabName === 'settings') {
      scheduleSettingsPreview();
    }
  }

  // =========================================================================
  // Bootstrap & Config Sync
  // =========================================================================

  /** The configured directory, or '' for the default (stored as "."). */
  function explicitDir(dir) {
    const value = (dir || '').trim();
    return value === '.' ? '' : value;
  }

  /** Host path of a folder inside the container's /downloads, else null. */
  function hostPath(dir) {
    const host = state.config && state.config.host_downloads;
    if (!host || !(dir === '/downloads' || dir.startsWith('/downloads/'))) return null;
    return host.replace(/\/+$/, '') + dir.slice('/downloads'.length);
  }

  /** Shows the effective directory as placeholder and explains it below the field. */
  function updateDirField(inputId, fallback) {
    const input = document.getElementById(inputId);
    const hint = document.getElementById(`${inputId}-hint`);
    const host = state.config && state.config.host_downloads;
    input.placeholder = fallback || '';
    const dir = input.value.trim() || fallback || '';
    const mapped = hostPath(dir);
    const sameFolder = host && `${dir}/`.startsWith(`${host.replace(/\/+$/, '')}/`);
    if (mapped) hint.textContent = `Folder on the server: ${mapped}`;
    else if (host && dir && !sameFolder) {
      hint.textContent = hostPath(fallback || '')
        ? `Fixed path. Clear the field to use the CRDL_DOWNLOADS folder (${host}).`
        : `Not the CRDL_DOWNLOADS folder (${host}): a fixed path is set under Settings.`;
    }
    else hint.textContent = '';
    hint.classList.toggle('hidden', !hint.textContent);
  }

  function updateDirFields() {
    const cfg = state.config;
    if (!cfg) return;
    updateDirField('opt-output-dir', cfg.resolved_output_dir);
    updateDirField('cfg-output-dir', cfg.default_output_dir);
  }

  function applyConfigToDlOpts(cfg) {
    if (!cfg) return;
    const o = state.dlOpts;
    const audioRaw = (cfg.audio_lang || '').trim();
    const subsRaw = (cfg.subs_lang || '').trim();
    const ccRaw = (cfg.cc_lang || '').trim();

    o.audioAll = audioRaw.toLowerCase() === 'all';
    o.audioLangs = o.audioAll ? [] : parseCsvList(audioRaw);

    o.subsAll = subsRaw.toLowerCase() === 'all';
    o.subsLangs = o.subsAll ? [] : parseCsvList(subsRaw);

    o.ccAll = ccRaw.toLowerCase() === 'all';
    o.ccLangs = o.ccAll ? [] : parseCsvList(ccRaw);

    o.mainAudioLang = cfg.main_audio_lang || cfg.main_language || '';
    o.mainSubsLang = cfg.main_subs_lang || cfg.main_language || '';
    o.trackNameLang = cfg.track_name_lang || 'english';
    o.metadataLang = cfg.metadata_lang || '';
    o.videoQuality = cfg.video_quality || '1080p';
    o.videoCodec = cfg.video_codec || 'auto';
    o.audioQuality = cfg.audio_quality || '192k';
    o.outputTemplate = resolveTemplateDisplay(cfg.output_template, cfg.resolved_output_template);
    // Empty means: the directory from the settings (shown as placeholder).
    o.outputDir = explicitDir(cfg.output_dir);
    o.cleanSeasonTitles = cfg.clean_season_titles !== false;
    o.filenameChars = cfg.filename_chars || 'native';
    o.embedChapters = cfg.embed_chapters !== false;
    o.embedCover = Boolean(cfg.embed_cover);
    o.autoFonts = Boolean(cfg.auto_fonts);
  }

  function renderSetupBanner() {
    const missing = (state.config && Array.isArray(state.config.missing_setup))
      ? state.config.missing_setup
      : [];
    const banner = $('#setup-banner');
    const dot = $('#badge-settings');
    if (missing.length > 0) {
      $('#setup-banner-items').textContent = missing.join(' · ');
      banner.classList.remove('hidden');
      dot.classList.remove('hidden');
    } else {
      banner.classList.add('hidden');
      dot.classList.add('hidden');
    }
  }

  async function bootstrap({ isReconnect = false } = {}) {
    try {
      const data = await apiFetch('/api/bootstrap');
      state.version = data.version || '0.1.0';
      state.configPath = data.config_path || '';
      state.config = data.config || {};
      state.queue = Array.isArray(data.queue) ? data.queue : [];
      state.paused = Boolean(data.paused);
      state.nextStartSecs = Number(data.next_start_secs) || 0;
      state.logs = Array.isArray(data.logs) ? data.logs.slice(-MAX_LOGS) : [];

      $('#app-version').textContent = `v${state.version}`;
      renderSetupBanner();

      if (!isReconnect) {
        applyConfigToDlOpts(state.config);
        renderDownloadOptions();
      }
      if (!state.settingsDirty) {
        populateSettingsForm(state.config);
      }

      renderQueue();
      renderLogs();
      updateTopbarStatus();
      syncBrowseQueuedFlags();
      // The Library badge shows the archive size from the start, not only
      // after the Library tab was opened once.
      loadArchive();

      if (!isReconnect && data.initial_url) {
        $('#discover-input').value = data.initial_url;
        updateDiscoverSubmitLabel();
        await browseUrl(data.initial_url);
      } else if (!isReconnect) {
        scheduleDiscoverPreview();
      }
    } catch (err) {
      toast(`Failed to load bootstrap state: ${err.message}`, 'error');
    }
  }

  // =========================================================================
  // Live SSE Event Stream
  // =========================================================================

  let eventSource = null;

  function setSseUi(live, label) {
    const dot = $('#sse-dot');
    const text = $('#sse-label');
    dot.classList.toggle('live', live);
    dot.classList.toggle('connecting', !live);
    text.textContent = label;
  }

  function connectSse() {
    if (eventSource) {
      try { eventSource.close(); } catch { /* noop */ }
    }
    setSseUi(false, 'Connecting');
    eventSource = new EventSource('/api/events');

    eventSource.onopen = () => {
      const shouldResync = state.sseHadDisconnect;
      state.sseConnected = true;
      state.sseHadDisconnect = false;
      setSseUi(true, 'Live');
      if (shouldResync) {
        bootstrap({ isReconnect: true });
      }
    };

    eventSource.onerror = () => {
      state.sseConnected = false;
      state.sseHadDisconnect = true;
      setSseUi(false, 'Reconnecting...');
    };

    eventSource.onmessage = (ev) => {
      if (!ev.data) return;
      let msg;
      try {
        msg = JSON.parse(ev.data);
      } catch {
        return;
      }
      switch (msg.type) {
        case 'queue_snapshot': {
          state.queue = Array.isArray(msg.queue) ? msg.queue : [];
          state.paused = Boolean(msg.paused);
          state.nextStartSecs = Number(msg.next_start_secs) || 0;
          renderQueue();
          updateTopbarStatus();
          syncBrowseQueuedFlags();
          break;
        }
        case 'job_updated': {
          if (msg.job && msg.job.id !== undefined) {
            const idx = state.queue.findIndex((j) => j.id === msg.job.id);
            const wasDone = idx >= 0 && state.queue[idx].status === 'done';
            if (idx >= 0) {
              state.queue[idx] = msg.job;
            } else {
              state.queue.push(msg.job);
            }
            if (msg.job.status === 'done' && state.browseData) {
              markEpisodeArchivedInBrowse(msg.job.episode_id);
            }
            if (msg.job.status === 'done' && !wasDone) {
              scheduleArchiveReload();
            }
            renderQueue();
            updateTopbarStatus();
            syncBrowseQueuedFlags();
          }
          break;
        }
        case 'log': {
          if (msg.entry) {
            state.logs.push(msg.entry);
            if (state.logs.length > MAX_LOGS) {
              state.logs.splice(0, state.logs.length - MAX_LOGS);
            }
            appendLogEntry(msg.entry);
            updateLogsBadge();
          }
          break;
        }
        case 'config_updated': {
          if (msg.config) {
            state.config = msg.config;
            updateDirFields();
            renderSetupBanner();
            if (!state.settingsDirty) {
              populateSettingsForm(state.config);
            }
          }
          break;
        }
        case 'ping':
        default:
          break;
      }
    };
  }

  // Smooth local countdown tick between SSE updates
  setInterval(() => {
    let changed = false;
    if (state.nextStartSecs > 0 && !state.paused) {
      state.nextStartSecs = Math.max(0, state.nextStartSecs - 1);
      changed = true;
    }
    for (const job of state.queue) {
      if (job.status === 'running' && job.cooldown > 0) {
        job.cooldown = Math.max(0, job.cooldown - 1);
        changed = true;
      }
    }
    if (changed) {
      updateQueueCountdownUi();
    }
  }, 1000);

  function updateQueueCountdownUi() {
    const nextEl = $('#queue-next-start');
    if (state.nextStartSecs > 0 && !state.paused) {
      nextEl.textContent = `Next start in ${state.nextStartSecs}s`;
      nextEl.classList.remove('hidden');
    } else {
      nextEl.classList.add('hidden');
    }
    for (const el of $$('[data-job-cooldown]')) {
      const id = Number(el.dataset.jobCooldown);
      const job = state.queue.find((j) => j.id === id);
      if (job && job.cooldown > 0) {
        el.textContent = `Cooldown ${job.cooldown}s`;
        el.classList.remove('hidden');
      } else {
        el.classList.add('hidden');
      }
    }
  }

  // =========================================================================
  // Tab 1: Discover — Search & Browse
  // =========================================================================

  function updateDiscoverSubmitLabel() {
    const val = $('#discover-input').value.trim();
    $('#discover-clear').classList.toggle('hidden', !val);
    $('#discover-submit').textContent = isBrowseUrl(val) ? 'Open URL' : 'Search';
  }

  async function runDiscoverSearch(query) {
    setDiscoverStatus('loading', `Searching Crunchyroll for "${query}"...`);
    try {
      const data = await apiFetch(`/api/search?q=${encodeURIComponent(query)}&limit=20`);
      state.lastSearchQuery = query;
      state.searchResults = Array.isArray(data.results) ? data.results : [];
      setDiscoverStatus(null);
      renderSearchResults();
    } catch (err) {
      setDiscoverStatus('error', `Search failed: ${err.message}`);
    }
  }

  function renderSearchResults() {
    $('#discover-empty').classList.add('hidden');
    $('#browse-section').classList.add('hidden');
    $('#search-results-section').classList.remove('hidden');

    const count = state.searchResults.length;
    $('#search-results-meta').textContent =
      `${count} result${count === 1 ? '' : 's'} for "${state.lastSearchQuery}"`;

    const grid = $('#search-results-grid');
    if (count === 0) {
      grid.innerHTML = `<div class="empty-state" style="grid-column:1/-1"><h2>No results found</h2><p>Try a different search term or paste a direct Crunchyroll URL.</p></div>`;
      return;
    }

    grid.innerHTML = state.searchResults.map((item, idx) => {
      const thumb = safeUrl(item.thumbnail_url);
      const initials = (item.title || '?').trim().slice(0, 2).toUpperCase();
      const kind = item.kind === 'episode' ? 'episode' : 'series';
      const metaParts = [];
      if (item.season_count != null) {
        metaParts.push(`${item.season_count} season${item.season_count === 1 ? '' : 's'}`);
      }
      if (item.episode_count != null) {
        metaParts.push(`${item.episode_count} ep${item.episode_count === 1 ? '' : 's'}`);
      }
      return `
        <button type="button" class="poster-card" data-search-idx="${idx}">
          <div class="poster-media">
            ${thumb
              ? `<img src="${esc(thumb)}" alt="" referrerpolicy="no-referrer" loading="lazy" data-fallback-text="${esc(initials)}">`
              : `<div class="poster-fallback">${esc(initials)}</div>`}
            <span class="poster-kind ${kind}">${esc(kind)}</span>
          </div>
          <div class="poster-body">
            <div class="poster-title">${esc(item.title)}</div>
            ${item.description ? `<div class="poster-desc">${esc(item.description)}</div>` : ''}
            ${metaParts.length ? `<div class="poster-meta">${esc(metaParts.join(' · '))}</div>` : ''}
          </div>
        </button>
      `;
    }).join('');
  }

  async function browseUrl(url, { preserveSelection = false } = {}) {
    const cleanUrl = (url || '').trim();
    if (!cleanUrl) return;
    setDiscoverStatus('loading', 'Fetching series & episode metadata...');
    try {
      const params = new URLSearchParams({ url: cleanUrl });
      const metaLang = (state.dlOpts.metadataLang || '').trim();
      if (metaLang) params.set('metadata_lang', metaLang);

      const data = await apiFetch(`/api/browse?${params.toString()}`);
      state.browseData = data;
      state.expandedTrackIds.clear();

      if (!preserveSelection) {
        state.selectedEpisodes.clear();
        state.openSeasons.clear();
        const seasons = Array.isArray(data.seasons) ? data.seasons : [];
        seasons.forEach((s, i) => {
          if (i === 0 || seasons.length <= 2) state.openSeasons.add(i);
        });
        // If single episode URL was pasted, auto-select it
        const allEps = getAllBrowsedEpisodes();
        if (allEps.length === 1) {
          state.selectedEpisodes.add(allEps[0].id);
        }
      }

      setDiscoverStatus(null);
      syncBrowseQueuedFlags();
      renderBrowseView();
      renderDownloadOptions();
      scheduleDiscoverPreview();
    } catch (err) {
      setDiscoverStatus('error', `Failed to load URL: ${err.message}`);
    }
  }

  function getAllBrowsedEpisodes() {
    if (!state.browseData || !Array.isArray(state.browseData.seasons)) return [];
    const out = [];
    for (const s of state.browseData.seasons) {
      if (Array.isArray(s.episodes)) {
        for (const ep of s.episodes) out.push(ep);
      }
    }
    return out;
  }

  function getActiveQueuedEpisodeIds() {
    const set = new Set();
    for (const job of state.queue) {
      if (job.status === 'waiting' || job.status === 'running' || job.status === 'cancelling') {
        set.add(job.episode_id);
      }
    }
    return set;
  }

  function syncBrowseQueuedFlags() {
    if (!state.browseData || !Array.isArray(state.browseData.seasons)) return;
    const queuedSet = getActiveQueuedEpisodeIds();
    let changed = false;
    for (const s of state.browseData.seasons) {
      for (const ep of s.episodes || []) {
        const nowQueued = queuedSet.has(ep.id);
        if (Boolean(ep.queued) !== nowQueued) {
          ep.queued = nowQueued;
          changed = true;
        }
      }
    }
    if (changed) renderSeasonsList();
  }

  function markEpisodeArchivedInBrowse(episodeId) {
    if (!state.browseData || !Array.isArray(state.browseData.seasons)) return;
    for (const s of state.browseData.seasons) {
      for (const ep of s.episodes || []) {
        if (ep.id === episodeId) {
          ep.archived = true;
        }
      }
    }
    renderSeasonsList();
    updateSelectionSummary();
  }

  function unmarkEpisodesArchivedInBrowse(ids) {
    if (!state.browseData || !Array.isArray(state.browseData.seasons) || !Array.isArray(ids) || ids.length === 0) return;
    const idSet = new Set(ids);
    let changed = false;
    for (const s of state.browseData.seasons) {
      for (const ep of s.episodes || []) {
        if (idSet.has(ep.id) && ep.archived) {
          ep.archived = false;
          changed = true;
        }
      }
    }
    if (changed) {
      renderSeasonsList();
      updateSelectionSummary();
    }
  }

  function renderBrowseView() {
    const data = state.browseData;
    if (!data) return;

    $('#discover-empty').classList.add('hidden');
    $('#search-results-section').classList.add('hidden');
    $('#browse-section').classList.remove('hidden');

    $('#browse-back-search').classList.toggle('hidden', state.searchResults.length === 0);
    $('#browse-series-title').textContent = data.series_title || 'Series';
    $('#browse-locale-badge').textContent = data.locale || '';
    const srcHref = safeUrl(data.source_url);
    const linkEl = $('#browse-source-link');
    if (srcHref) {
      linkEl.href = srcHref;
      linkEl.classList.remove('hidden');
    } else {
      linkEl.classList.add('hidden');
    }

    renderSeasonsList();
    updateSelectionSummary();
  }

  function matchesEpisodeFilter(ep, season, filterText) {
    if (!filterText) return true;
    const q = filterText.toLowerCase();
    return (
      (ep.title || '').toLowerCase().includes(q) ||
      String(ep.episode_number || '').toLowerCase().includes(q) ||
      (ep.id || '').toLowerCase().includes(q) ||
      (season.title || '').toLowerCase().includes(q) ||
      (season.clean_title || '').toLowerCase().includes(q)
    );
  }

  function renderSeasonsList() {
    const container = $('#seasons-container');
    const data = state.browseData;
    if (!data || !Array.isArray(data.seasons) || data.seasons.length === 0) {
      container.innerHTML = `<div class="empty-state"><h2>No episodes available</h2><p>This URL returned no playable episodes.</p></div>`;
      return;
    }

    const filterText = state.episodeFilter.trim();
    const useCleanTitle = state.dlOpts.cleanSeasonTitles;

    // Re-rendering replaces the focused control, so remember it for keyboard users.
    const focused = container.contains(document.activeElement) ? document.activeElement : null;
    const focusAttr = focused && ['data-ep-check', 'data-season-check', 'data-season-toggle', 'data-ep-tracks']
      .find((name) => focused.hasAttribute(name));
    const focusValue = focusAttr ? focused.getAttribute(focusAttr) : '';

    container.innerHTML = data.seasons.map((season, sIdx) => {
      const eps = Array.isArray(season.episodes) ? season.episodes : [];
      const visibleEps = eps.filter((ep) => matchesEpisodeFilter(ep, season, filterText));
      if (filterText && visibleEps.length === 0) return '';

      const isOpen = filterText ? true : state.openSeasons.has(sIdx);
      const selectedCount = eps.filter((ep) => state.selectedEpisodes.has(ep.id)).length;
      const archivedCount = eps.filter((ep) => ep.archived).length;
      const allSelected = eps.length > 0 && selectedCount === eps.length;
      const seasonTitle = (useCleanTitle && season.clean_title) ? season.clean_title : (season.title || `Season ${season.number}`);

      const epRowsHtml = visibleEps.map((ep) => {
        const isSel = state.selectedEpisodes.has(ep.id);
        const isTracksOpen = state.expandedTrackIds.has(ep.id);
        const thumb = safeUrl(ep.thumbnail_url);
        const code = `S${ep.season_number ?? season.number}E${ep.episode_number || '?'}`;
        const audioCount = Array.isArray(ep.audio_locales) ? ep.audio_locales.length : 0;
        const subCount = Array.isArray(ep.subtitle_locales) ? ep.subtitle_locales.length : 0;

        let tracksHtml = '';
        if (isTracksOpen) {
          const versions = Array.isArray(ep.audio_versions) && ep.audio_versions.length > 0
            ? ep.audio_versions
            : (ep.audio_locales || []).map((loc) => ({ locale: loc, guid: '' }));
          const subs = Array.isArray(ep.subtitle_locales) ? ep.subtitle_locales : [];
          const ccs = Array.isArray(ep.cc_candidates) ? ep.cc_candidates : [];

          tracksHtml = `
            <div class="ep-tracks-drawer">
              ${ep.description ? `<p class="tracks-desc">${esc(ep.description)}</p>` : ''}
              <div class="tracks-grid">
                <div class="tracks-col">
                  <h4>Audio Versions (${versions.length})</h4>
                  <div class="tracks-pills">
                    ${versions.length
                      ? versions.map((v) => `<span class="track-version-item mono">${esc(v.locale)}${v.guid ? ` <span class="track-guid">${esc(v.guid)}</span>` : ''}</span>`).join('')
                      : '<span class="muted-text">None</span>'}
                  </div>
                </div>
                <div class="tracks-col">
                  <h4>Subtitles (${subs.length})</h4>
                  <div class="tracks-pills">
                    ${subs.length
                      ? subs.map((l) => `<span class="pill pill-neutral mono">${esc(l)}</span>`).join('')
                      : '<span class="muted-text">None</span>'}
                  </div>
                </div>
                <div class="tracks-col">
                  <h4>Closed Captions ${ep.closed_captions_available ? '(Available)' : '(Unavailable)'}</h4>
                  <div class="tracks-pills">
                    ${ccs.length
                      ? ccs.map((l) => `<span class="pill pill-neutral mono">${esc(l)}</span>`).join('')
                      : '<span class="muted-text">None</span>'}
                  </div>
                </div>
              </div>
              <div class="mt-sm muted-text text-xs mono">Episode ID: ${esc(ep.id)}${ep.season_id ? ` · Season ID: ${esc(ep.season_id)}` : ''}${ep.series_id ? ` · Series ID: ${esc(ep.series_id)}` : ''}</div>
            </div>
          `;
        }

        return `
          <div class="ep-row${isSel ? ' selected' : ''}${isTracksOpen ? ' expanded' : ''}" data-ep-id="${esc(ep.id)}">
            <div class="ep-main">
              <input type="checkbox" class="ep-check" data-ep-check="${esc(ep.id)}" ${isSel ? 'checked' : ''} aria-label="Select ${esc(code)} ${esc(ep.title)}">
              <div class="ep-thumb" data-ep-toggle="${esc(ep.id)}">
                ${thumb
                  ? `<img src="${esc(thumb)}" alt="" referrerpolicy="no-referrer" loading="lazy" data-fallback-text="${esc(code)}">`
                  : `<div class="ep-thumb-fallback">${esc(code)}</div>`}
              </div>
              <div class="ep-info" data-ep-toggle="${esc(ep.id)}">
                <div class="ep-title-line">
                  <span class="ep-code">${esc(code)}</span>
                  <span class="ep-title">${esc(ep.title || 'Untitled')}</span>
                </div>
                <div class="ep-subline">
                  <span class="mono">${audioCount} audio · ${subCount} sub${ep.closed_captions_available ? ' · CC' : ''}</span>
                  ${ep.archived ? '<span class="pill pill-green">&#10003; Archived</span>' : ''}
                  ${ep.queued ? '<span class="pill pill-blue">In Queue</span>' : ''}
                </div>
              </div>
              <div class="ep-actions">
                <button type="button" class="btn btn-ghost btn-xs" data-ep-tracks="${esc(ep.id)}">${isTracksOpen ? 'Hide tracks' : 'Tracks'}</button>
              </div>
            </div>
            ${tracksHtml}
          </div>
        `;
      }).join('');

      return `
        <div class="season-card${isOpen ? ' open' : ''}" data-season-idx="${sIdx}">
          <div class="season-head">
            <input type="checkbox" class="season-checkbox" data-season-check="${sIdx}" ${allSelected ? 'checked' : ''} aria-label="Select all episodes in ${esc(seasonTitle)}">
            <button type="button" class="season-toggle-btn" data-season-toggle="${sIdx}">
              <div class="season-title-wrap">
                <span class="season-num">Season ${esc(season.number)}</span>
                <span class="season-name" title="${esc(season.title || '')}">${esc(seasonTitle)}</span>
              </div>
              <div class="season-meta">
                <span>${eps.length} ep${eps.length === 1 ? '' : 's'}${archivedCount > 0 ? ` · ${archivedCount} archived` : ''}${selectedCount > 0 ? ` · ${selectedCount} sel` : ''}</span>
                <span class="season-chevron" aria-hidden="true">&#9656;</span>
              </div>
            </button>
          </div>
          <div class="season-episodes">${epRowsHtml}</div>
        </div>
      `;
    }).join('');

    // Apply indeterminate state to partially-selected season checkboxes
    data.seasons.forEach((season, sIdx) => {
      const cb = container.querySelector(`input[data-season-check="${sIdx}"]`);
      if (!cb) return;
      const eps = season.episodes || [];
      const sel = eps.filter((ep) => state.selectedEpisodes.has(ep.id)).length;
      cb.indeterminate = sel > 0 && sel < eps.length;
    });

    if (focusAttr) {
      const next = container.querySelector(`[${focusAttr}="${CSS.escape(focusValue)}"]`);
      if (next) next.focus({ preventScroll: true });
    }
  }

  function updateSelectionSummary() {
    const allEps = getAllBrowsedEpisodes();
    const selectedEps = allEps.filter((ep) => state.selectedEpisodes.has(ep.id));
    const count = selectedEps.length;
    const archivedSelected = selectedEps.filter((ep) => ep.archived).length;

    $('#selected-count-pill').textContent = `${count} of ${allEps.length} selected`;

    const cta = $('#btn-enqueue-selected');
    cta.disabled = count === 0;
    cta.textContent = count === 0
      ? 'Select episodes to download'
      : `Download ${count} episode${count === 1 ? '' : 's'}`;

    const owBtn = $('#btn-enqueue-overwrite');
    if (archivedSelected > 0) {
      owBtn.classList.remove('hidden');
      owBtn.textContent = `Download ${count}, overwrite ${archivedSelected} archived`;
    } else {
      owBtn.classList.add('hidden');
    }
  }

  function applyEpisodeRange(rangeStr) {
    const raw = (rangeStr || '').trim();
    if (!raw || !state.browseData) return;

    const tokens = raw.split(',').map((t) => t.trim()).filter(Boolean);
    if (tokens.length === 0) return;

    const seasons = state.browseData.seasons || [];
    // Target expanded seasons; if none expanded, target all seasons
    const targetSeasons = state.openSeasons.size > 0
      ? seasons.filter((_, idx) => state.openSeasons.has(idx))
      : seasons;

    const matchers = tokens.map((tok) => {
      const m = tok.match(/^(\d+(?:\.\d+)?)\s*-\s*(\d+(?:\.\d+)?)$/);
      if (m) {
        const a = parseFloat(m[1]);
        const b = parseFloat(m[2]);
        const lo = Math.min(a, b);
        const hi = Math.max(a, b);
        return (epNumStr) => {
          const n = parseFloat(epNumStr);
          return !Number.isNaN(n) && n >= lo && n <= hi;
        };
      }
      const lower = tok.toLowerCase();
      const num = parseFloat(tok);
      const isPureNum = /^\d+(?:\.\d+)?$/.test(tok);
      return (epNumStr) => {
        const s = String(epNumStr || '').trim();
        if (s.toLowerCase() === lower) return true;
        if (isPureNum && /^\d+(?:\.\d+)?$/.test(s) && parseFloat(s) === num) return true;
        return false;
      };
    });

    let matched = 0;
    state.selectedEpisodes.clear();
    for (const season of targetSeasons) {
      for (const ep of season.episodes || []) {
        if (matchers.some((fn) => fn(ep.episode_number))) {
          state.selectedEpisodes.add(ep.id);
          matched++;
        }
      }
    }
    renderSeasonsList();
    updateSelectionSummary();
    scheduleDiscoverPreview();
    toast(`Selected ${matched} episode${matched === 1 ? '' : 's'} matching "${raw}"`, matched > 0 ? 'info' : 'warn');
  }

  // =========================================================================
  // Tab 1: Download Options Panel & Live Preview
  // =========================================================================

  const languageNames = new Intl.DisplayNames(['en'], { type: 'language' });

  function languageName(code) {
    try {
      return languageNames.of(code) || code;
    } catch {
      return code;
    }
  }

  // The tabs hide part of the options, so the footer always states the essentials.
  function updateOptionsSummary() {
    const o = state.dlOpts;
    const describe = (all, langs) => {
      if (all) return 'all';
      if (langs.length === 0) return 'none';
      return langs.length <= 2 ? langs.join(', ') : `${langs.length} languages`;
    };
    const parts = [
      ['Video', o.videoQuality],
      ['Audio', describe(o.audioAll, o.audioLangs)],
      ['Subs', describe(o.subsAll, o.subsLangs)],
    ];
    if (o.ccAll || o.ccLangs.length > 0) parts.push(['CC', describe(o.ccAll, o.ccLangs)]);
    if (o.overwrite) parts.push(['Overwrite', 'on']);
    $('#options-summary').innerHTML = parts
      .map(([label, value]) => `<span>${esc(label)} <strong>${esc(value)}</strong></span>`)
      .join('');
  }

  function switchOptionsTab(name, { focus = false } = {}) {
    for (const tab of $$('.inspector-tab')) {
      const active = tab.dataset.optTab === name;
      tab.classList.toggle('active', active);
      tab.setAttribute('aria-selected', String(active));
      tab.tabIndex = active ? 0 : -1;
      if (active && focus) tab.focus();
      $(`#opt-panel-${tab.dataset.optTab}`).classList.toggle('active', active);
    }
    $('#inspector-body').scrollTop = 0;
  }

  function renderLangChipGroup({ containerId, allBtnId, allActive, selected, pool, mainLang, kind }) {
    const allBtn = $(allBtnId);
    allBtn.classList.toggle('active', allActive);
    allBtn.setAttribute('aria-pressed', String(allActive));

    const container = $(containerId);
    const items = uniqMerge(pool, selected, mainLang ? [mainLang] : []);
    if (items.length === 0) {
      container.innerHTML = `<span class="muted-text text-xs">Open a series to see its languages, or add a code.</span>`;
      return;
    }

    const selLower = new Set(selected.map((s) => s.toLowerCase()));
    const mainLower = (mainLang || '').toLowerCase();
    const supportsStar = kind === 'audio' || kind === 'subs';

    container.innerHTML = items.map((lang) => {
      const isSel = allActive || selLower.has(lang.toLowerCase());
      const isDefault = supportsStar && mainLower && mainLower === lang.toLowerCase();
      return `
        <span class="lang-chip${isSel ? ' selected' : ''}${isDefault ? ' is-default' : ''}">
          <button type="button" class="lang-chip-btn" data-lang-kind="${kind}" data-lang-code="${esc(lang)}" title="${esc(languageName(lang))}" aria-pressed="${isSel}">${esc(lang)}</button>
          ${supportsStar && isSel
            ? `<button type="button" class="lang-star-btn${isDefault ? ' active' : ''}" data-star-kind="${kind}" data-lang-code="${esc(lang)}" title="${isDefault ? 'Default track (click to unset)' : 'Set as default track'}" aria-label="${esc(lang)}: default track" aria-pressed="${Boolean(isDefault)}">&#9733;</button>`
            : ''}
        </span>
      `;
    }).join('');
  }

  function renderDownloadOptions() {
    const o = state.dlOpts;
    const browse = state.browseData;

    renderLangChipGroup({
      containerId: '#opt-audio-chips',
      allBtnId: '#opt-audio-all',
      allActive: o.audioAll,
      selected: o.audioLangs,
      pool: uniqMerge(browse ? browse.audio_langs : [], o.customAudioPool),
      mainLang: o.mainAudioLang,
      kind: 'audio',
    });

    renderLangChipGroup({
      containerId: '#opt-subs-chips',
      allBtnId: '#opt-subs-all',
      allActive: o.subsAll,
      selected: o.subsLangs,
      pool: uniqMerge(browse ? browse.sub_langs : [], o.customSubsPool),
      mainLang: o.mainSubsLang,
      kind: 'subs',
    });

    renderLangChipGroup({
      containerId: '#opt-cc-chips',
      allBtnId: '#opt-cc-all',
      allActive: o.ccAll,
      selected: o.ccLangs,
      pool: uniqMerge(browse ? browse.cc_langs : [], o.customCcPool),
      mainLang: '',
      kind: 'cc',
    });

    ensureSelectOption($('#opt-video-quality'), o.videoQuality);
    ensureSelectOption($('#opt-video-codec'), o.videoCodec);
    ensureSelectOption($('#opt-audio-quality'), o.audioQuality);
    $('#opt-track-name-lang').value = o.trackNameLang;
    $('#opt-metadata-lang').value = o.metadataLang;

    $('#opt-overwrite').checked = o.overwrite;
    $('#opt-no-resume').checked = o.noResume;
    $('#opt-embed-chapters').checked = o.embedChapters;
    $('#opt-embed-cover').checked = o.embedCover;
    $('#opt-auto-fonts').checked = o.autoFonts;
    $('#opt-debug-manifest').checked = o.debugManifest;

    $('#opt-output-dir').value = o.outputDir;
    updateDirFields();
    $('#opt-output-template').value = o.outputTemplate;
    $('#opt-clean-season').checked = o.cleanSeasonTitles;
    $('#opt-filename-chars').value = o.filenameChars;

    updateOptionsSummary();
  }

  function buildEnqueueOptionsPayload({ overwriteOverride = null } = {}) {
    const o = state.dlOpts;
    return {
      audio_langs: o.audioAll ? ['all'] : [...o.audioLangs],
      subs_langs: o.subsAll ? ['all'] : [...o.subsLangs],
      cc_langs: o.ccAll ? ['all'] : [...o.ccLangs],
      main_audio_lang: o.mainAudioLang ? o.mainAudioLang : null,
      main_subs_lang: o.mainSubsLang ? o.mainSubsLang : null,
      track_name_lang: o.trackNameLang || 'english',
      metadata_lang: o.metadataLang || '',
      video_quality: o.videoQuality || '1080p',
      video_codec: o.videoCodec || 'auto',
      audio_quality: o.audioQuality || '192k',
      output_template: o.outputTemplate || '',
      output_dir: (o.outputDir || '').trim() || null,
      clean_season_titles: Boolean(o.cleanSeasonTitles),
      filename_chars: o.filenameChars || 'native',
      embed_chapters: Boolean(o.embedChapters),
      embed_cover: Boolean(o.embedCover),
      auto_fonts: Boolean(o.autoFonts),
      attachments: (state.config && Array.isArray(state.config.attachments)) ? [...state.config.attachments] : [],
      overwrite: overwriteOverride !== null ? overwriteOverride : Boolean(o.overwrite),
      no_resume: Boolean(o.noResume),
      debug_manifest: Boolean(o.debugManifest),
    };
  }

  function getPreviewSampleEpisode() {
    const all = getAllBrowsedEpisodes();
    const firstSelected = all.find((ep) => state.selectedEpisodes.has(ep.id));
    if (firstSelected) return { ep: firstSelected, label: `Preview (${firstSelected.episode_number ? `S${firstSelected.season_number}E${firstSelected.episode_number}` : firstSelected.id})` };
    if (all.length > 0) return { ep: all[0], label: `Preview (first episode: S${all[0].season_number}E${all[0].episode_number})` };
    return {
      ep: {
        id: 'GE001',
        series_title: 'Solo Leveling',
        season_number: 1,
        season_title: 'Solo Leveling',
        episode_number: '1',
        title: "I'm Used to It",
        series_id: 'GDKHZEJ0K',
        season_id: 'GR19V7816',
      },
      label: 'Preview (sample episode)',
    };
  }

  function scheduleDiscoverPreview() {
    clearTimeout(state.discoverPreviewTimer);
    state.discoverPreviewTimer = setTimeout(runDiscoverPreview, 180);
  }

  async function runDiscoverPreview() {
    const seq = ++state.discoverPreviewSeq;
    const { ep, label } = getPreviewSampleEpisode();
    const o = state.dlOpts;
    $('#discover-preview-label').textContent = label;

    try {
      const res = await apiFetch('/api/preview', {
        method: 'POST',
        json: {
          episode_id: ep.id || null,
          series_title: ep.series_title || (state.browseData && state.browseData.series_title) || null,
          season_number: ep.season_number != null ? Number(ep.season_number) : null,
          season_title: ep.season_title || null,
          episode_number: ep.episode_number != null ? String(ep.episode_number) : null,
          title: ep.title || null,
          series_id: ep.series_id || null,
          season_id: ep.season_id || null,
          output_dir: (o.outputDir || '').trim() || null,
          output_template: o.outputTemplate || 'default',
          clean_season_titles: Boolean(o.cleanSeasonTitles),
          filename_chars: o.filenameChars || 'native',
          video_quality: o.videoQuality || '1080p',
        },
      });
      if (seq !== state.discoverPreviewSeq) return;
      const el = $('#discover-preview-path');
      if (res.error) {
        el.textContent = res.error;
        el.classList.add('error');
      } else {
        el.textContent = res.path || '—';
        el.classList.remove('error');
      }
    } catch (err) {
      if (seq !== state.discoverPreviewSeq) return;
      const el = $('#discover-preview-path');
      el.textContent = err.message;
      el.classList.add('error');
    }
  }

  async function enqueueSelectedEpisodes({ overwrite = false } = {}) {
    const ids = Array.from(state.selectedEpisodes);
    if (ids.length === 0) return;

    const btn = overwrite ? $('#btn-enqueue-overwrite') : $('#btn-enqueue-selected');
    const origText = btn.textContent;
    btn.disabled = true;
    btn.textContent = 'Enqueuing...';
    try {
      const res = await apiFetch('/api/queue/enqueue', {
        method: 'POST',
        json: {
          episode_ids: ids,
          source_url: state.browseData ? state.browseData.source_url : null,
          urls: [],
          season: null,
          all_seasons: false,
          episode: null,
          options: buildEnqueueOptionsPayload({ overwriteOverride: overwrite ? true : null }),
        },
      });
      const added = res.added || 0;
      const skipped = res.skipped_already_queued || 0;
      const errs = Array.isArray(res.errors) ? res.errors : [];

      if (added > 0) {
        toast(`Added ${added} episode${added === 1 ? '' : 's'} to queue${skipped ? ` (${skipped} already queued)` : ''}`, 'success');
      } else if (skipped > 0) {
        toast(`Skipped ${skipped} episode${skipped === 1 ? '' : 's'} already in queue`, 'warn');
      }
      if (errs.length > 0) {
        toast(`Errors: ${errs.join('; ')}`, 'error', 6500);
      }
    } catch (err) {
      toast(`Enqueue failed: ${err.message}`, 'error');
    } finally {
      btn.disabled = false;
      btn.textContent = origText;
      updateSelectionSummary();
    }
  }

  async function saveLanguagesAsDefault() {
    const o = state.dlOpts;
    const payload = {
      audio_lang: o.audioAll ? 'all' : o.audioLangs.join(','),
      subs_lang: o.subsAll ? 'all' : o.subsLangs.join(','),
      cc_lang: o.ccAll ? 'all' : o.ccLangs.join(','),
      main_language: '',
      main_audio_lang: o.mainAudioLang || '',
      main_subs_lang: o.mainSubsLang || '',
    };
    try {
      const res = await apiFetch('/api/config', { method: 'PUT', json: payload });
      if (res && res.config) {
        state.config = res.config;
        renderSetupBanner();
        if (!state.settingsDirty) populateSettingsForm(state.config);
      }
      toast('Saved language preferences as default', 'success');
    } catch (err) {
      toast(`Failed to save defaults: ${err.message}`, 'error');
    }
  }

  // =========================================================================
  // Batch URLs Modal
  // =========================================================================

  function openBatchModal() {
    const o = state.dlOpts;
    const audioStr = o.audioAll ? 'ALL' : (o.audioLangs.join(', ') || 'none');
    const subsStr = o.subsAll ? 'ALL' : (o.subsLangs.join(', ') || 'none');
    const ccStr = o.ccAll ? 'ALL' : (o.ccLangs.join(', ') || 'none');
    $('#batch-options-summary').innerHTML =
      `Using current options: <strong>${esc(o.videoQuality)}</strong> (${esc(o.videoCodec)}) · Audio: <code>${esc(audioStr)}</code> · Subs: <code>${esc(subsStr)}</code> · CC: <code>${esc(ccStr)}</code> · Dir: <code>${esc(o.outputDir || (state.config && state.config.resolved_output_dir) || '')}</code>`;
    $('#batch-modal').classList.remove('hidden');
    $('#batch-urls').focus();
  }

  function closeModals() {
    for (const m of $$('.modal-backdrop')) {
      m.classList.add('hidden');
    }
  }

  // -------------------------------------------------------------------------
  // Folder browser (pick a directory on the machine running crdl)
  // -------------------------------------------------------------------------

  const folderBrowser = { target: null, path: '', parent: null, loading: false };

  function setFolderStatus(kind, message) {
    const el = $('#folder-status');
    el.className = `folder-status ${kind || ''}`;
    el.textContent = message || '';
  }

  async function loadFolder(path) {
    folderBrowser.loading = true;
    setFolderStatus('', 'Loading…');
    const params = new URLSearchParams();
    if (path) params.set('path', path);
    if ($('#folder-show-hidden').checked) params.set('hidden', 'true');
    try {
      const res = await apiFetch(`/api/fs/list?${params}`);
      folderBrowser.path = res.path;
      folderBrowser.parent = res.parent;
      $('#folder-path').value = res.path;
      $('#folder-up').disabled = !res.parent;

      $('#folder-places').innerHTML = res.places
        .map((p) => `<button type="button" class="btn btn-ghost btn-xs" data-folder-path="${esc(p.path)}" title="${esc(p.path)}">${esc(p.label)}</button>`)
        .join('');

      const list = $('#folder-list');
      list.innerHTML = res.entries.length
        ? res.entries
          .map((e) => `<li role="option" tabindex="0" data-folder-path="${esc(e.path)}"><span class="folder-icon" aria-hidden="true">📁</span><span>${esc(e.name)}</span></li>`)
          .join('')
        : '<li class="folder-empty">No subfolders</li>';
      list.scrollTop = 0;

      if (res.writable) setFolderStatus('ok', `✓ Writable · ${res.entries.length} subfolder(s)`);
      else setFolderStatus('warn', '⚠ crdl cannot write here (missing permissions). Downloads to this folder will fail.');
    } catch (err) {
      setFolderStatus('error', err.message);
    } finally {
      folderBrowser.loading = false;
    }
  }

  function openFolderBrowser(targetId) {
    const input = document.getElementById(targetId);
    if (!input) return;
    folderBrowser.target = input;
    $('#folder-new-name').value = '';
    $('#folder-modal').classList.remove('hidden');
    loadFolder(input.value.trim() || input.placeholder.startsWith('/') && input.placeholder || '');
    $('#folder-list').focus();
  }

  function selectCurrentFolder() {
    const input = folderBrowser.target;
    if (!input || !folderBrowser.path) return;
    input.value = folderBrowser.path;
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.dispatchEvent(new Event('change', { bubbles: true }));
    closeModals();
    toast(`Folder selected: ${folderBrowser.path}`, 'success');
  }

  async function createFolder(ev) {
    ev.preventDefault();
    const name = $('#folder-new-name').value.trim();
    if (!name || !folderBrowser.path) return;
    try {
      const res = await apiFetch('/api/fs/mkdir', { method: 'POST', json: { parent: folderBrowser.path, name } });
      $('#folder-new-name').value = '';
      await loadFolder(res.path);
    } catch (err) {
      setFolderStatus('error', err.message);
    }
  }

  function bindFolderBrowser() {
    for (const btn of $$('[data-browse-target]')) {
      btn.addEventListener('click', () => openFolderBrowser(btn.dataset.browseTarget));
    }
    const modal = $('#folder-modal');
    modal.addEventListener('click', (ev) => {
      if (ev.target === ev.currentTarget) { closeModals(); return; }
      const item = ev.target.closest('[data-folder-path]');
      if (item && !folderBrowser.loading) loadFolder(item.dataset.folderPath);
    });
    $('#folder-list').addEventListener('keydown', (ev) => {
      const item = ev.target.closest('[data-folder-path]');
      if (!item) return;
      if (ev.key === 'Enter' || ev.key === ' ') {
        ev.preventDefault();
        loadFolder(item.dataset.folderPath);
      } else if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') {
        ev.preventDefault();
        const sibling = ev.key === 'ArrowDown' ? item.nextElementSibling : item.previousElementSibling;
        if (sibling) sibling.focus();
      } else if (ev.key === 'Backspace' && folderBrowser.parent) {
        ev.preventDefault();
        loadFolder(folderBrowser.parent);
      }
    });
    $('#folder-up').addEventListener('click', () => {
      if (folderBrowser.parent) loadFolder(folderBrowser.parent);
    });
    $('#folder-path-form').addEventListener('submit', (ev) => {
      ev.preventDefault();
      loadFolder($('#folder-path').value.trim());
    });
    $('#folder-show-hidden').addEventListener('change', () => loadFolder(folderBrowser.path));
    $('#folder-mkdir-form').addEventListener('submit', createFolder);
    $('#folder-select').addEventListener('click', selectCurrentFolder);
  }

  async function submitBatchUrls(ev) {
    ev.preventDefault();
    const raw = $('#batch-urls').value;
    const urls = raw
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter((l) => l && !l.startsWith('#'));

    if (urls.length === 0) {
      toast('Paste at least one Crunchyroll URL', 'warn');
      return;
    }

    const season = $('#batch-season').value.trim() || null;
    const episode = $('#batch-episode').value.trim() || null;
    const allSeasons = $('#batch-all-seasons').checked;

    const btn = $('#btn-batch-submit');
    btn.disabled = true;
    btn.textContent = 'Resolving & Enqueuing...';

    try {
      const res = await apiFetch('/api/queue/enqueue', {
        method: 'POST',
        json: {
          episode_ids: [],
          source_url: null,
          urls,
          season,
          all_seasons: allSeasons,
          episode,
          options: buildEnqueueOptionsPayload(),
        },
      });
      const added = res.added || 0;
      const skipped = res.skipped_already_queued || 0;
      const errs = Array.isArray(res.errors) ? res.errors : [];

      if (added > 0) {
        toast(`Batch added ${added} episode${added === 1 ? '' : 's'} to queue${skipped ? ` (${skipped} already queued)` : ''}`, 'success');
        $('#batch-urls').value = '';
        closeModals();
        switchTab('queue');
      } else if (skipped > 0 && errs.length === 0) {
        toast(`All ${skipped} episode(s) were already in queue`, 'warn');
        closeModals();
      }
      if (errs.length > 0) {
        toast(`Batch errors: ${errs.join(' | ')}`, 'error', 7000);
      }
    } catch (err) {
      toast(`Batch enqueue failed: ${err.message}`, 'error');
    } finally {
      btn.disabled = false;
      btn.textContent = 'Enqueue URLs';
    }
  }

  // =========================================================================
  // Tab 2: Queue & Header Status
  // =========================================================================

  function updateTopbarStatus() {
    let activeCount = 0;
    let totalSpeed = 0;
    let runningCount = 0;

    for (const job of state.queue) {
      if (job.status === 'running' || job.status === 'cancelling') {
        activeCount++;
        runningCount++;
        totalSpeed += Number(job.total_bytes_per_sec) || 0;
      } else if (job.status === 'waiting') {
        activeCount++;
      }
    }

    const qBadge = $('#badge-queue');
    if (activeCount > 0) {
      qBadge.textContent = String(activeCount);
      qBadge.classList.remove('hidden');
    } else {
      qBadge.classList.add('hidden');
    }

    const speedPill = $('#header-speed-pill');
    const speedText = $('#header-speed-text');
    if (runningCount > 0 || (state.paused && activeCount > 0)) {
      speedPill.classList.remove('hidden');
      speedPill.classList.toggle('paused', state.paused && runningCount === 0);
      if (state.paused && runningCount === 0) {
        speedText.textContent = 'Paused';
      } else {
        speedText.textContent = formatSpeed(totalSpeed);
      }
    } else {
      speedPill.classList.add('hidden');
    }
  }

  function statusBadgeHtml(status) {
    const map = {
      running: ['pill-accent', 'Running'],
      waiting: ['pill-blue', 'Waiting'],
      cancelling: ['pill-amber', 'Cancelling'],
      done: ['pill-green', 'Done'],
      skipped: ['pill-neutral', 'Skipped'],
      failed: ['pill-red', 'Failed'],
      cancelled: ['pill-neutral', 'Cancelled'],
    };
    const [cls, label] = map[status] || ['pill-neutral', status || 'Unknown'];
    return `<span class="pill ${cls}">${esc(label)}</span>`;
  }

  function renderQueue() {
    let running = 0;
    let waiting = 0;
    let done = 0;
    let failed = 0;
    let combinedSpeed = 0;

    for (const j of state.queue) {
      if (j.status === 'running' || j.status === 'cancelling') {
        running++;
        combinedSpeed += Number(j.total_bytes_per_sec) || 0;
      } else if (j.status === 'waiting') {
        waiting++;
      } else if (j.status === 'done' || j.status === 'skipped') {
        done++;
      } else if (j.status === 'failed' || j.status === 'cancelled') {
        failed++;
      }
    }

    $('#queue-stat-running').textContent = String(running);
    $('#queue-stat-waiting').textContent = String(waiting);
    $('#queue-stat-done').textContent = String(done);
    $('#queue-stat-failed').textContent = String(failed);
    $('#queue-speed-display').textContent = formatSpeed(combinedSpeed);

    const pauseBtn = $('#btn-queue-pause');
    pauseBtn.textContent = state.paused ? 'Resume queue' : 'Pause queue';
    pauseBtn.className = state.paused ? 'btn btn-warning btn-sm' : 'btn btn-secondary btn-sm';

    updateQueueCountdownUi();

    const filtered = state.queue.filter((j) => {
      if (state.queueFilter === 'active') return j.status === 'running' || j.status === 'waiting' || j.status === 'cancelling';
      if (state.queueFilter === 'done') return j.status === 'done' || j.status === 'skipped';
      if (state.queueFilter === 'failed') return j.status === 'failed' || j.status === 'cancelled';
      return true;
    });

    const listEl = $('#queue-list');
    const emptyEl = $('#queue-empty');

    if (filtered.length === 0) {
      listEl.innerHTML = '';
      emptyEl.classList.remove('hidden');
      return;
    }
    emptyEl.classList.add('hidden');

    // Reconcile existing <article> cards in place so <img> thumbnails and
    // interactive buttons are never destroyed/reloaded on every SSE tick.
    const existingById = new Map();
    for (const el of listEl.children) {
      if (el.dataset && el.dataset.jobCard) {
        existingById.set(el.dataset.jobCard, el);
      }
    }
    const desiredIds = new Set(filtered.map((j) => String(j.id)));
    for (const [idKey, el] of existingById.entries()) {
      if (!desiredIds.has(idKey)) {
        el.remove();
        existingById.delete(idKey);
      }
    }

    filtered.forEach((job, idx) => {
      const idKey = String(job.id);
      let card = existingById.get(idKey);
      if (!card) {
        card = createJobCardElement(job);
        existingById.set(idKey, card);
      }
      updateJobCardElement(card, job);
      const currentAtIdx = listEl.children[idx];
      if (currentAtIdx !== card) {
        listEl.insertBefore(card, currentAtIdx || null);
      }
    });
  }

  function createJobCardElement(job) {
    const card = document.createElement('article');
    card.className = `job-card status-${job.status}`;
    card.dataset.jobCard = String(job.id);
    card.innerHTML = `
      <div class="job-top">
        <div class="job-thumb"></div>
        <div class="job-meta"></div>
        <div class="job-controls"></div>
      </div>
      <div class="job-progress-wrap hidden">
        <div class="job-stage-row">
          <div class="job-stage-text">
            <span class="spinner" aria-hidden="true"></span>
            <span data-ref="stage"></span>
            <span class="pill pill-amber hidden" data-job-cooldown="${Number(job.id)}"></span>
          </div>
          <div class="job-speed-pct">
            <span data-ref="speed"></span>
            <strong data-ref="pct"></strong>
          </div>
        </div>
        <div class="progress-track" data-ref="bar"><div class="progress-fill"></div></div>
        <div class="job-tracks"></div>
      </div>
      <div class="job-error-slot"></div>
    `;
    return card;
  }

  // Progress elements are updated in place. Replacing them would restart the
  // CSS transitions on every server update, so the bars would jump.
  function setText(el, text) {
    if (el.textContent !== text) el.textContent = text;
  }

  function setBar(trackEl, pct, stateClass = '') {
    const fill = trackEl.firstElementChild;
    const cls = `progress-fill${stateClass ? ` ${stateClass}` : ''}`;
    if (fill.className !== cls) fill.className = cls;
    fill.style.transform = stateClass === 'indeterminate' ? '' : `translateX(${(pct - 100).toFixed(2)}%)`;
  }

  function trackPercent(tr) {
    if (tr.status === 'done') return 100;
    return tr.total > 0 ? Math.min(100, (tr.done / tr.total) * 100) : 0;
  }

  function trackInfoText(tr, isActive) {
    const bytes = Number(tr.bytes_done) > 0 ? formatBytes(tr.bytes_done) : '';
    if (tr.status === 'done') return bytes || 'Done';
    const pct = `${Math.floor(trackPercent(tr))}%`;
    if (!isActive) return bytes ? `${pct} · ${bytes}` : 'Not started';
    switch (tr.status) {
      case 'preparing': return 'Preparing';
      case 'decrypting': return 'Decrypting';
      case 'downloading': {
        const speed = Number(tr.bytes_per_sec) > 0 ? formatSpeed(tr.bytes_per_sec) : '';
        return [pct, bytes, speed].filter(Boolean).join(' · ');
      }
      default: return tr.done > 0 ? `${pct} · Waiting` : 'Waiting';
    }
  }

  function jobStageText(job, tracks) {
    if (job.status === 'running') {
      if (job.cooldown > 0) return 'Crunchyroll limit reached, retrying after the cooldown';
      const isBusy = tracks.some((tr) => tr.status === 'downloading' || tr.status === 'decrypting');
      if (isBusy) {
        const done = tracks.filter((tr) => tr.status === 'done').length;
        return `Downloading, ${done} of ${tracks.length} tracks done`;
      }
      const preparing = tracks.find((tr) => tr.key !== 'video' && tr.status === 'preparing');
      if (preparing) return `Preparing ${preparing.track}`;
    }
    return job.stage || (job.status === 'done' ? 'Completed' : '');
  }

  function updateJobTracks(container, tracks, isActive) {
    const existing = new Map(Array.from(container.children, (el) => [el.dataset.trackKey, el]));
    tracks.forEach((tr, idx) => {
      let el = existing.get(tr.key);
      if (!el) {
        el = document.createElement('div');
        el.className = 'track-progress-item';
        el.dataset.trackKey = tr.key;
        el.innerHTML = `
          <div class="track-progress-head">
            <span class="track-name"></span>
            <span class="track-nums"></span>
          </div>
          <div class="progress-track slim"><div class="progress-fill"></div></div>
        `;
      }
      existing.delete(tr.key);
      if (container.children[idx] !== el) container.insertBefore(el, container.children[idx] || null);

      const nameEl = el.querySelector('.track-name');
      setText(nameEl, tr.track);
      if (nameEl.title !== tr.track) nameEl.title = tr.track;
      setText(el.querySelector('.track-nums'), trackInfoText(tr, isActive));
      el.classList.toggle('idle', isActive && tr.status === 'waiting' && !(tr.done > 0));
      setBar(el.querySelector('.progress-track'), trackPercent(tr), tr.status === 'done' ? 'done' : '');
    });
    for (const el of existing.values()) el.remove();
  }

  function updateJobCardElement(card, job) {
    const nextClass = `job-card status-${job.status}`;
    if (card.className !== nextClass) card.className = nextClass;

    // 1. Thumbnail: only touch DOM when URL/fallback actually changes.
    const thumb = safeUrl(job.thumbnail_url);
    const thumbKey = thumb ? `img:${thumb}` : `fb:${job.episode_id || 'EP'}`;
    const thumbEl = card.querySelector('.job-thumb');
    if (thumbEl && thumbEl.dataset.thumbKey !== thumbKey) {
      thumbEl.dataset.thumbKey = thumbKey;
      thumbEl.innerHTML = thumb
        ? `<img src="${esc(thumb)}" alt="" referrerpolicy="no-referrer" data-fallback-text="${esc(job.episode_id || '')}">`
        : `<div class="ep-thumb-fallback">${esc(job.episode_id || 'EP')}</div>`;
    }

    const isActive = job.status === 'running' || job.status === 'cancelling';
    const isWaiting = job.status === 'waiting';
    const isTerminal = !isActive && !isWaiting;

    // 2. Meta (title, status badge, tags, output path): only rewrite if changed.
    const tags = [];
    if (job.video_quality) tags.push(`${job.video_quality}${job.video_codec && job.video_codec !== 'auto' ? ` (${job.video_codec})` : ''}`);
    if (job.audio_summary && job.audio_summary !== 'none') tags.push(`Audio: ${job.audio_summary}`);
    if (job.subs_summary && job.subs_summary !== 'none') tags.push(`Subs: ${job.subs_summary}`);
    if (job.cc_summary && job.cc_summary !== 'none') tags.push(`CC: ${job.cc_summary}`);
    if (job.embed_chapters) tags.push('Chapters');
    if (job.embed_cover) tags.push('Cover');
    if (job.auto_fonts) tags.push('Auto-Fonts');
    if (job.overwrite) tags.push('Overwrite');
    if (job.no_resume) tags.push('No-Resume');

    const metaHtml = `
      <div class="job-title-row">
        ${statusBadgeHtml(job.status)}
        <span class="job-title">${esc(job.title || job.episode_id)}</span>
        <span class="muted-text text-xs mono">${esc(job.episode_id)}</span>
      </div>
      <div class="job-tags">
        ${tags.map((t) => `<span class="job-tag">${esc(t)}</span>`).join('')}
      </div>
      ${job.output ? `<div class="job-output mono" title="${esc(job.output)}">${esc(job.output)}</div>` : ''}
      ${job.status === 'done' && job.output ? fontWarningHtml(job.missing_fonts, job.output) : ''}
    `;
    const metaEl = card.querySelector('.job-meta');
    if (metaEl && metaEl.dataset.sig !== metaHtml) {
      metaEl.dataset.sig = metaHtml;
      metaEl.innerHTML = metaHtml;
    }

    // 3. Controls: only rewrite if changed so clicks are never interrupted.
    let controlsHtml = '';
    if (isWaiting) {
      controlsHtml = `
        <button type="button" class="btn btn-ghost btn-xs" data-job-move="up" data-job-id="${job.id}" title="Move up">&#8593;</button>
        <button type="button" class="btn btn-ghost btn-xs" data-job-move="down" data-job-id="${job.id}" title="Move down">&#8595;</button>
        <button type="button" class="btn btn-danger-outline btn-xs" data-job-cancel="${job.id}">Cancel</button>
      `;
    } else if (job.status === 'running') {
      controlsHtml = `<button type="button" class="btn btn-danger-outline btn-xs" data-job-cancel="${job.id}">Cancel</button>`;
    } else if (isTerminal) {
      controlsHtml = `
        <button type="button" class="btn btn-secondary btn-xs" data-job-retry="${job.id}" data-retry-overwrite="0">Retry</button>
        <button type="button" class="btn btn-ghost btn-xs" data-job-retry="${job.id}" data-retry-overwrite="1" title="Retry with overwrite">Overwrite</button>
        ${job.output ? `<button type="button" class="btn btn-danger-outline btn-xs" data-job-delete="${job.id}" data-delete-file="1" title="Delete downloaded file from disk and remove from archive">Delete File</button>` : ''}
        <button type="button" class="btn btn-ghost btn-xs" data-job-delete="${job.id}" data-delete-file="0" title="Remove from queue list (keep file)">&times;</button>
      `;
    }
    const controlsEl = card.querySelector('.job-controls');
    if (controlsEl && controlsEl.dataset.sig !== controlsHtml) {
      controlsEl.dataset.sig = controlsHtml;
      controlsEl.innerHTML = controlsHtml;
    }

    // 4. Progress & per-track bars
    const pct = job.overall_progress != null ? Math.max(0, Math.min(100, job.overall_progress * 100)) : null;
    const tracks = Array.isArray(job.tracks) ? job.tracks : [];
    const showBar = isActive || job.status === 'done' || (pct !== null && pct > 0);
    const wrap = card.querySelector('.job-progress-wrap');
    const ref = (name) => wrap.querySelector(`[data-ref="${name}"]`);

    wrap.classList.toggle('hidden', !(showBar || job.stage || job.cooldown > 0));
    wrap.querySelector('.spinner').classList.toggle('hidden', !isActive);
    setText(ref('stage'), jobStageText(job, tracks));
    setText(ref('speed'), job.total_bytes_per_sec > 0 ? formatSpeed(job.total_bytes_per_sec) : '');
    setText(ref('pct'), pct !== null ? `${pct.toFixed(1)}%` : '');

    const cooldownEl = wrap.querySelector('[data-job-cooldown]');
    cooldownEl.classList.toggle('hidden', !(job.cooldown > 0));
    setText(cooldownEl, `Cooldown ${job.cooldown}s`);

    let barState = '';
    if (job.status === 'done') barState = 'done';
    else if (job.status === 'failed') barState = 'failed';
    else if (isActive && pct === null) barState = 'indeterminate';
    ref('bar').classList.toggle('hidden', !showBar);
    setBar(ref('bar'), pct !== null ? pct : 0, barState);
    updateJobTracks(wrap.querySelector('.job-tracks'), tracks, isActive);

    // 5. Error banner
    const errorHtml = job.error ? `<div class="job-error mono">${esc(job.error)}</div>` : '';
    const errorSlot = card.querySelector('.job-error-slot');
    if (errorSlot && errorSlot.dataset.sig !== errorHtml) {
      errorSlot.dataset.sig = errorHtml;
      errorSlot.innerHTML = errorHtml;
    }
  }

  // =========================================================================
  // Tab 3: Library / Archive & MKV Import
  // =========================================================================

  // A finished episode lands in the archive; reload it once, a moment later,
  // so a burst of job updates causes one request.
  let archiveReloadTimer = null;
  function scheduleArchiveReload() {
    clearTimeout(archiveReloadTimer);
    archiveReloadTimer = setTimeout(loadArchive, 1500);
  }

  async function loadArchive() {
    try {
      const data = await apiFetch('/api/archive');
      state.archiveLoaded = true;
      state.archiveOutputDir = data.output_dir || '';
      state.archiveEntries = Array.isArray(data.entries) ? data.entries : [];
      renderArchive();
    } catch (err) {
      toast(`Failed to load archive: ${err.message}`, 'error');
    }
  }

  function fontWarningHtml(fonts, path) {
    if (!Array.isArray(fonts) || fonts.length === 0) return '';
    return `
      <div class="font-warning" role="status">
        <span class="font-warning-text">⚠ Subtitle font${fonts.length === 1 ? '' : 's'} not embedded as original: <strong>${esc(fonts.join(', '))}</strong>. Upload the .ttf/.otf under Settings → MKV Attachments (or put it in the fonts folder), then retry. Only the fonts are added; nothing is downloaded again.</span>
        ${path ? `<button type="button" class="btn btn-secondary btn-xs" data-fonts-retry="${esc(path)}">Retry fonts</button>` : ''}
      </div>`;
  }

  async function retryFonts(body, btn) {
    const buttons = btn ? [btn] : [];
    const global = $('#btn-archive-fonts');
    buttons.push(global);
    const labels = buttons.map((b) => b.textContent);
    for (const b of buttons) b.disabled = true;
    if (btn) btn.textContent = 'Checking…';
    global.textContent = 'Checking fonts…';
    try {
      const res = await apiFetch('/api/archive/fonts', { method: 'POST', json: body });
      const results = Array.isArray(res.results) ? res.results : [];
      if (results.length === 0) {
        toast('No episodes with missing fonts', 'info');
      } else {
        const added = results.reduce((n, r) => n + (r.added ? r.added.length : 0), 0);
        const replaced = results.reduce((n, r) => n + (r.replaced ? r.replaced.length : 0), 0);
        const stillMissing = results.filter((r) => r.missing_fonts && r.missing_fonts.length).length;
        const failed = results.filter((r) => r.error).length;
        let msg = `Fonts checked in ${results.length} file(s): ${added} font file(s) added`;
        if (replaced) msg += `, ${replaced} updated to a new version`;
        if (stillMissing) msg += `, ${stillMissing} still incomplete`;
        if (failed) msg += `, ${failed} failed (see Logs)`;
        toast(msg, failed ? 'error' : (stillMissing ? 'info' : 'success'), 6000);
        // Queue cards reflect the new state as well.
        for (const r of results) {
          for (const job of state.queue || []) {
            if (job.output && (job.output === r.path || job.output.endsWith(`/${r.path}`))) {
              job.missing_fonts = r.missing_fonts || [];
            }
          }
        }
        if (typeof renderQueue === 'function') renderQueue();
      }
      await loadArchive();
    } catch (err) {
      toast(`Font retry failed: ${err.message}`, 'error');
    } finally {
      buttons.forEach((b, i) => { b.disabled = false; b.textContent = labels[i]; });
    }
  }

  function renderArchive() {
    const entries = state.archiveEntries;
    const missingCount = entries.filter((e) => !e.exists).length;

    const dir = state.archiveOutputDir || '';
    $('#archive-location').innerHTML = dir ? `, in <code>${esc(hostPath(dir) || dir)}</code>` : '';
    $('#archive-count').textContent = String(entries.length);
    $('#archive-missing-count').textContent = String(missingCount);
    const fontIssues = entries.filter((e) => e.exists && e.missing_fonts && e.missing_fonts.length).length;
    const fontsBtn = $('#btn-archive-fonts');
    if (!fontsBtn.disabled) {
      fontsBtn.textContent = fontIssues ? `Retry missing fonts (${fontIssues})` : 'Retry missing fonts';
    }

    const badge = $('#badge-archive');
    if (entries.length > 0) {
      badge.textContent = String(entries.length);
      badge.classList.remove('hidden');
    } else {
      badge.classList.add('hidden');
    }

    const q = state.archiveFilter.trim().toLowerCase();
    const filtered = entries.filter((e) => {
      if (state.archiveStatusFilter === 'exists' && !e.exists) return false;
      if (state.archiveStatusFilter === 'missing' && e.exists) return false;
      if (state.archiveStatusFilter === 'fonts' && !(e.missing_fonts && e.missing_fonts.length)) return false;
      if (!q) return true;
      const hay = [
        e.path,
        e.resolved_path,
        ...(e.ids || []),
        ...(e.audio || []),
        ...(e.subtitles || []),
        ...(e.cc || []),
      ].join(' ').toLowerCase();
      return hay.includes(q);
    });

    const list = $('#archive-list');
    const empty = $('#archive-empty');
    if (filtered.length === 0) {
      list.innerHTML = '';
      empty.classList.remove('hidden');
      return;
    }
    empty.classList.add('hidden');

    list.innerHTML = filtered.map((e) => {
      const ids = Array.isArray(e.ids) ? e.ids : [];
      const audio = Array.isArray(e.audio) ? e.audio : [];
      const subs = Array.isArray(e.subtitles) ? e.subtitles : [];
      const cc = Array.isArray(e.cc) ? e.cc : [];
      return `
        <div class="archive-card">
          <div class="archive-main">
            <div class="archive-path mono" title="${esc(e.resolved_path || e.path)}">${esc(e.path)}</div>
            <div class="archive-meta-row">
              ${ids.map((id) => `<span class="pill pill-neutral mono">${esc(id)}</span>`).join('')}
              ${e.is_other_cut ? '<span class="job-tag">Different cut</span>' : ''}
              ${audio.length ? `<span class="job-tag">Audio: ${esc(audio.join(', '))}</span>` : ''}
              ${(e.other_cuts || []).length ? `<span class="job-tag">Cut differently, not in this file: ${esc(e.other_cuts.join(', '))}</span>` : ''}
              ${subs.length ? `<span class="job-tag">Subs: ${esc(subs.join(', '))}</span>` : ''}
              ${cc.length ? `<span class="job-tag">CC: ${esc(cc.join(', '))}</span>` : ''}
            </div>
            ${e.exists ? fontWarningHtml(e.missing_fonts, e.path) : ''}
          </div>
          <div class="archive-card-actions">
            ${e.exists
              ? '<span class="pill pill-green">On Disk</span>'
              : '<span class="pill pill-red">Missing</span>'}
            ${e.exists
              ? `<button type="button" class="btn btn-danger-outline btn-xs" data-archive-delete="1" data-archive-path="${esc(e.path)}" data-archive-resolved="${esc(e.resolved_path || e.path)}" data-archive-ids="${esc(ids.join(','))}" title="Delete file from disk and remove from archive">Delete File</button>`
              : `<button type="button" class="btn btn-ghost btn-xs" data-archive-delete="0" data-archive-path="${esc(e.path)}" data-archive-resolved="${esc(e.resolved_path || e.path)}" data-archive-ids="${esc(ids.join(','))}" title="Remove missing entry from archive">Remove</button>`}
          </div>
        </div>
      `;
    }).join('');
  }

  async function pruneArchive() {
    const btn = $('#btn-archive-prune');
    btn.disabled = true;
    try {
      const res = await apiFetch('/api/archive/prune', { method: 'POST' });
      const removed = res.removed || 0;
      toast(`Pruned ${removed} missing archive entr${removed === 1 ? 'y' : 'ies'}`, removed > 0 ? 'success' : 'info');
      await loadArchive();
    } catch (err) {
      toast(`Prune failed: ${err.message}`, 'error');
    } finally {
      btn.disabled = false;
    }
  }

  async function runMkvImport(ev) {
    ev.preventDefault();
    const btn = $('#btn-run-import');
    btn.disabled = true;
    btn.textContent = 'Importing...';
    const resultEl = $('#import-result');

    try {
      const dir = $('#import-dir').value.trim() || null;
      const outputDir = $('#import-output-dir').value.trim() || null;
      const force = $('#import-force').checked;

      const res = await apiFetch('/api/import', {
        method: 'POST',
        json: { dir, output_dir: outputDir, force },
      });

      const details = Array.isArray(res.details) ? res.details : [];
      resultEl.classList.remove('hidden');
      resultEl.innerHTML = `
        <div>
          <strong>Import complete:</strong>
          <span class="pill pill-green">${esc(res.imported || 0)} imported</span>
          <span class="pill pill-neutral">${esc(res.skipped || 0)} skipped</span>
          <span class="pill pill-amber">${esc(res.ignored || 0)} ignored</span>
        </div>
        ${details.length ? `<ul class="import-details-list">${details.map((d) => `<li>${esc(d)}</li>`).join('')}</ul>` : ''}
      `;
      toast(`MKV import finished: ${res.imported || 0} imported`, 'success');
      await loadArchive();
    } catch (err) {
      toast(`MKV import failed: ${err.message}`, 'error');
    } finally {
      btn.disabled = false;
      btn.textContent = 'Run Import';
    }
  }

  // =========================================================================
  // Tab 4: Settings, Uploads & Doctor
  // =========================================================================

  function setSettingsDirty(dirty) {
    state.settingsDirty = dirty;
    const pill = $('#settings-dirty-pill');
    if (dirty) {
      pill.textContent = 'Unsaved changes';
      pill.className = 'pill pill-amber';
    } else {
      pill.textContent = 'Saved';
      pill.className = 'pill pill-green';
    }
  }

  function populateSettingsForm(cfg) {
    if (!cfg) return;
    $('#settings-config-path').textContent = state.configPath || 'config.toml';

    const rtStatus = $('#cfg-etp-rt-status');
    if (cfg.etp_rt_set) {
      rtStatus.textContent = 'Configured';
      rtStatus.className = 'pill pill-green';
    } else {
      rtStatus.textContent = 'Not set';
      rtStatus.className = 'pill pill-red';
    }
    $('#cfg-etp-rt').value = '';
    $('#cfg-device-id').value = cfg.device_id || '';
    $('#cfg-api-base-url').value = cfg.api_base_url || '';
    $('#cfg-wvd').value = cfg.wvd || '';
    $('#cfg-client-id').value = cfg.client_id || '';
    $('#cfg-private-key').value = cfg.private_key || '';

    $('#cfg-audio-lang').value = cfg.audio_lang || '';
    $('#cfg-subs-lang').value = cfg.subs_lang || '';
    $('#cfg-cc-lang').value = cfg.cc_lang || '';
    $('#cfg-main-language').value = cfg.main_language || '';
    $('#cfg-main-audio-lang').value = cfg.main_audio_lang || '';
    $('#cfg-main-subs-lang').value = cfg.main_subs_lang || '';
    $('#cfg-track-name-lang').value = cfg.track_name_lang || 'english';
    $('#cfg-metadata-lang').value = cfg.metadata_lang || '';
    $('#cfg-request-locale').value = cfg.request_locale || '';

    const displayTemplate = resolveTemplateDisplay(cfg.output_template, cfg.resolved_output_template);
    $('#cfg-output-dir').value = explicitDir(cfg.output_dir);
    updateDirFields();
    $('#cfg-output-template').value = displayTemplate;
    $('#cfg-clean-season-titles').checked = cfg.clean_season_titles !== false;
    $('#cfg-filename-chars').value = cfg.filename_chars || 'native';
    $('#cfg-different-cuts').value = cfg.different_cuts || 'separate';
    highlightActivePreset(displayTemplate);

    ensureSelectOption($('#cfg-video-quality'), cfg.video_quality || '1080p');
    ensureSelectOption($('#cfg-video-codec'), cfg.video_codec || 'auto');
    ensureSelectOption($('#cfg-audio-quality'), cfg.audio_quality || '192k');
    $('#cfg-embed-chapters').checked = cfg.embed_chapters !== false;
    $('#cfg-embed-cover').checked = Boolean(cfg.embed_cover);
    $('#cfg-auto-fonts').checked = Boolean(cfg.auto_fonts);
    $('#cfg-ffmpeg').value = cfg.ffmpeg || '';
    $('#cfg-font-dirs').value = Array.isArray(cfg.font_dirs) ? cfg.font_dirs.join('\n') : '';

    state.settingsAttachments = Array.isArray(cfg.attachments) ? [...cfg.attachments] : [];
    renderAttachmentsList();

    $('#cfg-workers').value = cfg.workers != null ? cfg.workers : 10;
    $('#cfg-parallel-episodes').value = cfg.parallel_episodes != null ? cfg.parallel_episodes : 1;
    $('#cfg-parallel-tracks').value = cfg.parallel_tracks != null ? cfg.parallel_tracks : 3;
    $('#cfg-max-retries').value = cfg.max_retries != null ? cfg.max_retries : 5;
    $('#cfg-download-delay').value = cfg.download_delay || '0s';
    $('#cfg-cooldown').value = cfg.cooldown || '60s';
    $('#cfg-segment-retry-base-ms').value = cfg.segment_retry_base_ms != null ? cfg.segment_retry_base_ms : 500;
    $('#cfg-resume').checked = cfg.resume !== false;
    $('#cfg-autosave').checked = cfg.autosave !== false;

    setSettingsDirty(false);
    scheduleSettingsPreview();
  }

  function highlightActivePreset(templateValue) {
    const raw = (templateValue || '').trim();
    const lower = raw.toLowerCase();
    for (const btn of $$('.preset-btn')) {
      const preset = btn.dataset.preset;
      const presetTpl = PRESET_TEMPLATES[preset];
      const matches = lower === preset
        || (preset === 'default' && (lower === 'jellyfin' || lower === 'plex'))
        || raw === presetTpl;
      btn.classList.toggle('active', matches);
    }
  }

  function renderAttachmentsList() {
    const el = $('#cfg-attachments-list');
    if (state.settingsAttachments.length === 0) {
      el.innerHTML = `<div class="attachment-empty">No custom attachments configured.</div>`;
      return;
    }
    el.innerHTML = state.settingsAttachments.map((path, idx) => `
      <div class="attachment-item">
        <span class="mono" style="word-break:break-all">${esc(path)}</span>
        <button type="button" class="btn btn-ghost btn-xs" data-remove-attachment="${idx}">Remove</button>
      </div>
    `).join('');
  }

  function scheduleSettingsPreview() {
    clearTimeout(state.settingsPreviewTimer);
    state.settingsPreviewTimer = setTimeout(runSettingsPreview, 180);
  }

  async function runSettingsPreview() {
    const seq = ++state.settingsPreviewSeq;
    try {
      const res = await apiFetch('/api/preview', {
        method: 'POST',
        json: {
          episode_id: 'GE001',
          series_title: 'Solo Leveling',
          season_number: 1,
          season_title: 'Solo Leveling (German Dub)',
          episode_number: '1',
          title: "I'm Used to It",
          series_id: 'GDKHZEJ0K',
          season_id: 'GR19V7816',
          output_dir: $('#cfg-output-dir').value.trim() || '.',
          output_template: $('#cfg-output-template').value.trim() || 'default',
          clean_season_titles: $('#cfg-clean-season-titles').checked,
          filename_chars: $('#cfg-filename-chars').value || 'native',
          video_quality: $('#cfg-video-quality').value || '1080p',
        },
      });
      if (seq !== state.settingsPreviewSeq) return;
      const el = $('#settings-preview-path');
      if (res.error) {
        el.textContent = res.error;
        el.classList.add('error');
      } else {
        el.textContent = res.path || '—';
        el.classList.remove('error');
      }
    } catch (err) {
      if (seq !== state.settingsPreviewSeq) return;
      const el = $('#settings-preview-path');
      el.textContent = err.message;
      el.classList.add('error');
    }
  }

  function ensureSelectOption(selectEl, value) {
    if (!selectEl) return;
    const v = String(value ?? '');
    if (v && !Array.from(selectEl.options).some((opt) => opt.value === v)) {
      const opt = document.createElement('option');
      opt.value = v;
      opt.textContent = v;
      selectEl.appendChild(opt);
    }
    selectEl.value = v;
  }

  let settingsAutosaveTimer = null;

  function scheduleSettingsAutosave(delayMs = 0) {
    clearTimeout(settingsAutosaveTimer);
    if (!$('#cfg-autosave').checked) return;
    if (delayMs <= 0) {
      saveSettings(null, { silent: true });
    } else {
      settingsAutosaveTimer = setTimeout(() => {
        if ($('#cfg-autosave').checked && state.settingsDirty) {
          saveSettings(null, { silent: true });
        }
      }, delayMs);
    }
  }

  async function saveSettings(ev, opts = {}) {
    if (ev && typeof ev.preventDefault === 'function') ev.preventDefault();
    clearTimeout(settingsAutosaveTimer);
    const silent = Boolean(opts.silent);
    const saveBtns = [$('#btn-settings-save')];
    saveBtns.forEach((b) => { b.disabled = true; });

    const fontDirs = $('#cfg-font-dirs').value
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean);

    const parseNum = (selector, fallback) => {
      const parsed = Number.parseInt($(selector).value, 10);
      return Number.isFinite(parsed) ? parsed : fallback;
    };

    const payload = {
      device_id: $('#cfg-device-id').value.trim(),
      api_base_url: $('#cfg-api-base-url').value.trim() || 'https://www.crunchyroll.com',
      wvd: $('#cfg-wvd').value.trim(),
      client_id: $('#cfg-client-id').value.trim(),
      private_key: $('#cfg-private-key').value.trim(),
      audio_lang: $('#cfg-audio-lang').value.trim(),
      subs_lang: $('#cfg-subs-lang').value.trim(),
      cc_lang: $('#cfg-cc-lang').value.trim(),
      main_language: $('#cfg-main-language').value.trim(),
      main_audio_lang: $('#cfg-main-audio-lang').value.trim(),
      main_subs_lang: $('#cfg-main-subs-lang').value.trim(),
      track_name_lang: $('#cfg-track-name-lang').value,
      metadata_lang: $('#cfg-metadata-lang').value.trim(),
      output_dir: $('#cfg-output-dir').value.trim() || '.',
      output_template: $('#cfg-output-template').value.trim(),
      clean_season_titles: $('#cfg-clean-season-titles').checked,
      filename_chars: $('#cfg-filename-chars').value,
      different_cuts: $('#cfg-different-cuts').value,
      video_quality: $('#cfg-video-quality').value,
      video_codec: $('#cfg-video-codec').value,
      audio_quality: $('#cfg-audio-quality').value,
      embed_chapters: $('#cfg-embed-chapters').checked,
      embed_cover: $('#cfg-embed-cover').checked,
      auto_fonts: $('#cfg-auto-fonts').checked,
      ffmpeg: $('#cfg-ffmpeg').value.trim(),
      font_dirs: fontDirs,
      attachments: [...state.settingsAttachments],
      workers: parseNum('#cfg-workers', 10),
      parallel_episodes: parseNum('#cfg-parallel-episodes', 1),
      parallel_tracks: parseNum('#cfg-parallel-tracks', 3),
      max_retries: Math.max(0, parseNum('#cfg-max-retries', 5)),
      download_delay: $('#cfg-download-delay').value.trim() || '0s',
      cooldown: $('#cfg-cooldown').value.trim() || '60s',
      segment_retry_base_ms: Math.max(50, parseNum('#cfg-segment-retry-base-ms', 500)),
      resume: $('#cfg-resume').checked,
      autosave: $('#cfg-autosave').checked,
    };

    const newCookie = $('#cfg-etp-rt').value.trim();
    if (newCookie) {
      payload.etp_rt = newCookie;
    }

    try {
      const res = await apiFetch('/api/config', { method: 'PUT', json: payload });
      if (res && res.config) {
        state.config = res.config;
        renderSetupBanner();
        if (silent) {
          // Keep user's focus/cursor intact during auto-save, only refresh derived fields.
          $('#cfg-device-id').value = state.config.device_id || '';
          $('#cfg-request-locale').value = state.config.request_locale || '';
          const statusEl = $('#cfg-etp-rt-status');
          if (state.config.etp_rt_set) {
            statusEl.textContent = 'Set (stored securely)';
            statusEl.className = 'pill pill-green';
          } else {
            statusEl.textContent = 'Not set';
            statusEl.className = 'pill pill-red';
          }
          if (newCookie) $('#cfg-etp-rt').value = '';
          setSettingsDirty(false);
        } else {
          populateSettingsForm(state.config);
        }
        applyConfigToDlOpts(state.config);
        renderDownloadOptions();
        scheduleDiscoverPreview();
      }
      toast(silent ? 'Settings auto-saved' : 'Settings saved successfully', 'success');
    } catch (err) {
      toast(`Failed to save settings: ${err.message}`, 'error');
    } finally {
      saveBtns.forEach((b) => { b.disabled = false; });
    }
  }

  async function reloadSettings() {
    try {
      const res = await apiFetch('/api/config');
      state.configPath = res.config_path || state.configPath;
      state.config = res.config || {};
      renderSetupBanner();
      populateSettingsForm(state.config);
      toast('Reloaded settings from disk', 'info');
    } catch (err) {
      toast(`Failed to reload config: ${err.message}`, 'error');
    }
  }

  async function clearCookie() {
    try {
      const res = await apiFetch('/api/config', {
        method: 'PUT',
        json: { clear_etp_rt: true },
      });
      if (res && res.config) {
        state.config = res.config;
        renderSetupBanner();
        populateSettingsForm(state.config);
      }
      toast('Login cookie cleared', 'warn');
    } catch (err) {
      toast(`Failed to clear cookie: ${err.message}`, 'error');
    }
  }

  // POST one file to /api/upload, reporting upload progress (fetch cannot).
  function uploadWithProgress(kind, file, onProgress) {
    return new Promise((resolve, reject) => {
      const xhr = new XMLHttpRequest();
      xhr.open('POST', `/api/upload?kind=${encodeURIComponent(kind)}&filename=${encodeURIComponent(file.name)}`);
      xhr.setRequestHeader('Content-Type', 'application/octet-stream');
      xhr.upload.onprogress = (ev) => { if (ev.lengthComputable) onProgress(ev.loaded / ev.total); };
      xhr.onload = () => {
        let data = null;
        try { data = xhr.responseText ? JSON.parse(xhr.responseText) : null; } catch { data = { error: xhr.responseText }; }
        if (xhr.status >= 200 && xhr.status < 300) resolve(data);
        else reject(new Error((data && (data.error || data.message)) || `HTTP ${xhr.status}`));
      };
      xhr.onerror = () => reject(new Error('network error'));
      xhr.send(file);
    });
  }

  function setUploadBar(fill, fraction, stateClass) {
    fill.className = `progress-fill${stateClass ? ` ${stateClass}` : ''}`;
    fill.style.transform = `translateX(${(Math.min(1, fraction) * 100 - 100).toFixed(2)}%)`;
  }

  // Uploads several fonts/attachments one after another (each request updates the config,
  // so they must not overlap) with a bar per file and one for the whole batch.
  async function uploadAttachments(files) {
    files = [...files].filter((f) => f && f.size >= 0);
    if (!files.length) return;
    const box = $('#attachment-upload');
    const list = $('#attachment-upload-files');
    const total = $('#attachment-upload-total');
    const totalBytes = files.reduce((n, f) => n + f.size, 0) || 1;
    list.innerHTML = files.map((f, i) => `
      <div class="upload-file" data-upload="${i}">
        <span class="upload-file-name mono" title="${esc(f.name)}">${esc(f.name)}</span>
        <span class="upload-file-status">waiting</span>
        <div class="progress-track slim"><div class="progress-fill"></div></div>
      </div>`).join('');
    box.classList.remove('hidden');
    $('#attachment-upload-label').textContent = 'Uploading…';
    setUploadBar(total, 0);
    let doneBytes = 0;
    const ok = [];
    const failed = [];
    for (let i = 0; i < files.length; i++) {
      const f = files[i];
      const row = list.querySelector(`[data-upload="${i}"]`);
      const status = row.querySelector('.upload-file-status');
      const fill = row.querySelector('.progress-fill');
      $('#attachment-upload-count').textContent = `${i + 1} / ${files.length}`;
      row.scrollIntoView({ block: 'nearest' });
      try {
        const res = await uploadWithProgress('attachment', f, (frac) => {
          setUploadBar(fill, frac);
          status.textContent = `${Math.round(frac * 100)}%`;
          setUploadBar(total, (doneBytes + frac * f.size) / totalBytes);
        });
        if (res && res.config) state.config = res.config;
        setUploadBar(fill, 1, 'done');
        status.textContent = 'uploaded';
        status.className = 'upload-file-status ok';
        ok.push(f.name);
      } catch (err) {
        setUploadBar(fill, 1, 'failed');
        status.textContent = err.message;
        status.className = 'upload-file-status fail';
        failed.push(f.name);
      }
      doneBytes += f.size;
      setUploadBar(total, doneBytes / totalBytes, failed.length ? 'failed' : '');
    }
    if (state.config) {
      renderSetupBanner();
      populateSettingsForm(state.config);
    }
    if (!failed.length) setUploadBar(total, 1, 'done');
    $('#attachment-upload-count').textContent = '';
    $('#attachment-upload-label').textContent = failed.length
      ? `${ok.length} of ${files.length} uploaded, ${failed.length} failed`
      : `${ok.length} file(s) uploaded`;
    toast($('#attachment-upload-label').textContent, failed.length ? 'error' : 'success');
    if (!failed.length) setTimeout(() => box.classList.add('hidden'), 6000);
    // New fonts (or new versions) can also fix episodes that are already finished.
    const fonts = ok.filter((n) => /\.(ttf|otf|ttc)$/i.test(n));
    if (fonts.length && window.confirm(`${fonts.length} font file(s) uploaded.\n\nUpdate the fonts of finished episodes in the Library now? Episodes that need these fonts get them added, or swapped if they contain an older version. Nothing is downloaded again.`)) {
      retryFonts({ all: true }, null);
    }
  }

  async function uploadAssetFile(kind, inputEl) {
    const file = inputEl.files && inputEl.files[0];
    if (!file) return;
    try {
      const url = `/api/upload?kind=${encodeURIComponent(kind)}&filename=${encodeURIComponent(file.name)}`;
      const res = await apiFetch(url, {
        method: 'POST',
        headers: { 'Content-Type': 'application/octet-stream' },
        body: file,
      });
      if (res && res.config) {
        state.config = res.config;
        renderSetupBanner();
        populateSettingsForm(state.config);
      }
      toast(`Uploaded ${file.name} -> ${res.path || 'saved'}`, 'success');
    } catch (err) {
      toast(`Upload failed: ${err.message}`, 'error');
    } finally {
      inputEl.value = '';
    }
  }

  async function runDoctor(offline) {
    const btnOn = $('#btn-doctor-online');
    const btnOff = $('#btn-doctor-offline');
    btnOn.disabled = true;
    btnOff.disabled = true;

    const summaryEl = $('#doctor-summary');
    const checksEl = $('#doctor-checks');
    summaryEl.className = 'doctor-summary';
    summaryEl.innerHTML = `<span class="spinner" style="display:inline-block;vertical-align:middle;margin-right:8px"></span>Running ${offline ? 'offline' : 'full online'} diagnostics...`;
    summaryEl.classList.remove('hidden');

    try {
      const res = await apiFetch('/api/doctor', {
        method: 'POST',
        json: { offline },
      });
      const checks = Array.isArray(res.checks) ? res.checks : [];
      summaryEl.className = `doctor-summary ${res.ok ? 'ok' : 'fail'}`;
      summaryEl.textContent = res.ok
        ? `All ${checks.length} diagnostic checks passed (${offline ? 'offline' : 'online'}).`
        : `Diagnostics found issues — review details below.`;

      checksEl.classList.remove('hidden');
      checksEl.innerHTML = checks.map((c) => {
        const badgeCls = c.status === 'ok' ? 'pill-green' : c.status === 'warn' ? 'pill-amber' : 'pill-red';
        const label = c.status === 'ok' ? 'OK' : c.status === 'warn' ? 'WARN' : 'FAIL';
        return `
          <div class="doctor-check-row">
            <span><span class="pill ${badgeCls}">${label}</span></span>
            <span class="doctor-check-name">${esc(c.name)}</span>
            <span class="doctor-check-detail mono">${esc(c.detail)}</span>
          </div>
        `;
      }).join('');
    } catch (err) {
      summaryEl.className = 'doctor-summary fail';
      summaryEl.textContent = `Diagnostics request failed: ${err.message}`;
      checksEl.classList.add('hidden');
    } finally {
      btnOn.disabled = false;
      btnOff.disabled = false;
    }
  }

  // =========================================================================
  // Tab 5: Real-Time Logs
  // =========================================================================

  function logMatchesFilter(entry) {
    if (state.logLevel !== 'all' && entry.level !== state.logLevel) return false;
    if (state.logFilter) {
      const q = state.logFilter.toLowerCase();
      if (!(entry.message || '').toLowerCase().includes(q) && !(entry.ts || '').toLowerCase().includes(q)) {
        return false;
      }
    }
    return true;
  }

  function createLogRowElement(entry) {
    const row = document.createElement('div');
    row.className = 'log-row';
    const lvl = (entry.level === 'warn' || entry.level === 'error') ? entry.level : 'info';
    row.innerHTML = `
      <span class="log-ts">${esc(entry.ts || '')}</span>
      <span class="log-lvl ${lvl}">${esc(lvl)}</span>
      <span class="log-msg">${esc(entry.message || '')}</span>
    `;
    return row;
  }

  function updateLogsBadge() {
    const badge = $('#badge-logs');
    const errCount = state.logs.filter((l) => l.level === 'error').length;
    if (errCount > 0) {
      badge.textContent = String(errCount);
      badge.className = 'nav-badge';
      badge.style.background = 'var(--red)';
      badge.style.color = '#fff';
    } else if (state.logs.length > 0) {
      badge.textContent = String(state.logs.length);
      badge.className = 'nav-badge muted';
      badge.style.background = '';
      badge.style.color = '';
    } else {
      badge.classList.add('hidden');
    }
  }

  function renderLogs() {
    updateLogsBadge();
    const viewport = $('#logs-container');
    const empty = $('#logs-empty');
    const matched = state.logs.filter(logMatchesFilter);

    $('#logs-count').textContent = `${matched.length} / ${state.logs.length} entries`;

    if (matched.length === 0) {
      viewport.innerHTML = '';
      empty.classList.remove('hidden');
      return;
    }
    empty.classList.add('hidden');

    const frag = document.createDocumentFragment();
    for (const entry of matched) {
      frag.appendChild(createLogRowElement(entry));
    }
    viewport.innerHTML = '';
    viewport.appendChild(frag);
    if (state.logAutoScroll) {
      viewport.scrollTop = viewport.scrollHeight;
    }
  }

  function appendLogEntry(entry) {
    if (state.activeTab !== 'logs') return;
    if (!logMatchesFilter(entry)) {
      $('#logs-count').textContent = `${state.logs.filter(logMatchesFilter).length} / ${state.logs.length} entries`;
      return;
    }
    const viewport = $('#logs-container');
    $('#logs-empty').classList.add('hidden');
    viewport.appendChild(createLogRowElement(entry));
    while (viewport.childElementCount > MAX_LOGS) {
      viewport.firstElementChild.remove();
    }
    $('#logs-count').textContent = `${viewport.childElementCount} / ${state.logs.length} entries`;
    if (state.logAutoScroll) {
      viewport.scrollTop = viewport.scrollHeight;
    }
  }

  // =========================================================================
  // Global Event Wiring
  // =========================================================================

  function bindEvents() {
    // Graceful image fallback for any poster/episode/job thumbnail
    document.addEventListener('error', (ev) => {
      const img = ev.target;
      if (!(img instanceof HTMLImageElement)) return;
      const text = img.dataset.fallbackText || '';
      const parent = img.parentElement;
      if (!parent) return;
      const fallback = document.createElement('div');
      fallback.className = parent.classList.contains('poster-media') ? 'poster-fallback' : 'ep-thumb-fallback';
      fallback.textContent = text;
      img.replaceWith(fallback);
    }, true);

    // Navigation tabs
    for (const btn of $$('.nav-tab')) {
      btn.addEventListener('click', () => switchTab(btn.dataset.tab));
    }
    $('#header-speed-pill').addEventListener('click', () => switchTab('queue'));
    $('#btn-goto-setup').addEventListener('click', () => {
      switchTab('settings');
      $('#settings-auth-section').scrollIntoView({ block: 'start' });
    });

    // Keyboard shortcuts: / focuses search, Esc closes modals
    document.addEventListener('keydown', (ev) => {
      if (ev.key === 'Escape') {
        closeModals();
        return;
      }
      if (ev.key === '/' && !ev.ctrlKey && !ev.metaKey && !ev.altKey) {
        const tag = (document.activeElement && document.activeElement.tagName || '').toLowerCase();
        if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
        ev.preventDefault();
        switchTab('discover');
        const input = $('#discover-input');
        input.focus();
        input.select();
      }
    });

    // Discover search / URL form
    const discoverInput = $('#discover-input');
    discoverInput.addEventListener('input', updateDiscoverSubmitLabel);
    $('#discover-clear').addEventListener('click', () => {
      discoverInput.value = '';
      updateDiscoverSubmitLabel();
      discoverInput.focus();
    });
    $('#discover-form').addEventListener('submit', async (ev) => {
      ev.preventDefault();
      const val = discoverInput.value.trim();
      if (!val) return;
      if (isBrowseUrl(val)) {
        await browseUrl(val);
      } else {
        await runDiscoverSearch(val);
      }
    });

    // Click poster card -> browse URL
    $('#search-results-grid').addEventListener('click', (ev) => {
      const card = ev.target.closest('[data-search-idx]');
      if (!card) return;
      const item = state.searchResults[Number(card.dataset.searchIdx)];
      if (!item || !item.url) return;
      discoverInput.value = item.url;
      updateDiscoverSubmitLabel();
      browseUrl(item.url);
    });

    // Browse header controls
    $('#browse-back-search').addEventListener('click', () => renderSearchResults());
    $('#browse-refresh').addEventListener('click', () => {
      if (state.browseData && state.browseData.source_url) {
        browseUrl(state.browseData.source_url, { preserveSelection: true });
      }
    });

    // Selection toolbar
    $('#btn-sel-all').addEventListener('click', () => {
      for (const ep of getAllBrowsedEpisodes()) state.selectedEpisodes.add(ep.id);
      renderSeasonsList();
      updateSelectionSummary();
      scheduleDiscoverPreview();
    });
    $('#btn-sel-none').addEventListener('click', () => {
      state.selectedEpisodes.clear();
      renderSeasonsList();
      updateSelectionSummary();
      scheduleDiscoverPreview();
    });
    $('#btn-sel-unarchived').addEventListener('click', () => {
      state.selectedEpisodes.clear();
      for (const ep of getAllBrowsedEpisodes()) {
        if (!ep.archived) state.selectedEpisodes.add(ep.id);
      }
      renderSeasonsList();
      updateSelectionSummary();
      scheduleDiscoverPreview();
    });
    $('#btn-apply-range').addEventListener('click', () => applyEpisodeRange($('#range-input').value));
    $('#range-input').addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') {
        ev.preventDefault();
        applyEpisodeRange(ev.target.value);
      }
    });
    $('#episode-filter-input').addEventListener('input', (ev) => {
      state.episodeFilter = ev.target.value;
      renderSeasonsList();
    });

    // Delegated season & episode interactions
    $('#seasons-container').addEventListener('click', (ev) => {
      const toggleBtn = ev.target.closest('[data-season-toggle]');
      if (toggleBtn) {
        const sIdx = Number(toggleBtn.dataset.seasonToggle);
        if (state.openSeasons.has(sIdx)) state.openSeasons.delete(sIdx);
        else state.openSeasons.add(sIdx);
        renderSeasonsList();
        return;
      }

      const tracksBtn = ev.target.closest('[data-ep-tracks]');
      if (tracksBtn) {
        const epId = tracksBtn.dataset.epTracks;
        if (state.expandedTrackIds.has(epId)) state.expandedTrackIds.delete(epId);
        else state.expandedTrackIds.add(epId);
        renderSeasonsList();
        return;
      }

      const infoArea = ev.target.closest('[data-ep-toggle]');
      if (infoArea) {
        const epId = infoArea.dataset.epToggle;
        if (state.selectedEpisodes.has(epId)) state.selectedEpisodes.delete(epId);
        else state.selectedEpisodes.add(epId);
        renderSeasonsList();
        updateSelectionSummary();
        scheduleDiscoverPreview();
      }
    });

    $('#seasons-container').addEventListener('change', (ev) => {
      const seasonCb = ev.target.closest('[data-season-check]');
      if (seasonCb) {
        const sIdx = Number(seasonCb.dataset.seasonCheck);
        const season = state.browseData && state.browseData.seasons[sIdx];
        if (!season) return;
        for (const ep of season.episodes || []) {
          if (seasonCb.checked) state.selectedEpisodes.add(ep.id);
          else state.selectedEpisodes.delete(ep.id);
        }
        renderSeasonsList();
        updateSelectionSummary();
        scheduleDiscoverPreview();
        return;
      }

      const epCb = ev.target.closest('[data-ep-check]');
      if (epCb) {
        const epId = epCb.dataset.epCheck;
        if (epCb.checked) state.selectedEpisodes.add(epId);
        else state.selectedEpisodes.delete(epId);
        renderSeasonsList();
        updateSelectionSummary();
        scheduleDiscoverPreview();
      }
    });

    // Download options: tabs, small-screen sheet, summary
    const optTabs = $$('.inspector-tab');
    optTabs.forEach((tab, idx) => {
      tab.addEventListener('click', () => switchOptionsTab(tab.dataset.optTab));
      tab.addEventListener('keydown', (ev) => {
        const step = ev.key === 'ArrowRight' ? 1 : ev.key === 'ArrowLeft' ? -1 : 0;
        if (!step) return;
        ev.preventDefault();
        const next = optTabs[(idx + step + optTabs.length) % optTabs.length];
        switchOptionsTab(next.dataset.optTab, { focus: true });
      });
    });
    $('#btn-toggle-options').addEventListener('click', (ev) => {
      const open = $('#download-options-panel').classList.toggle('open');
      ev.currentTarget.setAttribute('aria-expanded', String(open));
      ev.currentTarget.textContent = open ? 'Close' : 'Options';
    });
    $('#download-options-panel').addEventListener('change', updateOptionsSummary);

    // Download options: language chips
    $('#download-options-panel').addEventListener('click', (ev) => {
      const starBtn = ev.target.closest('[data-star-kind]');
      if (starBtn) {
        const kind = starBtn.dataset.starKind;
        const code = starBtn.dataset.langCode;
        if (kind === 'audio') {
          state.dlOpts.mainAudioLang = state.dlOpts.mainAudioLang.toLowerCase() === code.toLowerCase() ? '' : code;
        } else if (kind === 'subs') {
          state.dlOpts.mainSubsLang = state.dlOpts.mainSubsLang.toLowerCase() === code.toLowerCase() ? '' : code;
        }
        renderDownloadOptions();
        return;
      }

      const chipBtn = ev.target.closest('[data-lang-kind]');
      if (chipBtn) {
        const kind = chipBtn.dataset.langKind;
        const code = chipBtn.dataset.langCode;
        const o = state.dlOpts;
        const keyAll = kind === 'audio' ? 'audioAll' : kind === 'subs' ? 'subsAll' : 'ccAll';
        const keyList = kind === 'audio' ? 'audioLangs' : kind === 'subs' ? 'subsLangs' : 'ccLangs';

        if (o[keyAll]) {
          // Leaving ALL mode: select only this clicked chip
          o[keyAll] = false;
          o[keyList] = [code];
        } else {
          const idx = o[keyList].findIndex((c) => c.toLowerCase() === code.toLowerCase());
          if (idx >= 0) o[keyList].splice(idx, 1);
          else o[keyList].push(code);
        }
        renderDownloadOptions();
      }
    });

    $('#opt-audio-all').addEventListener('click', () => {
      state.dlOpts.audioAll = !state.dlOpts.audioAll;
      renderDownloadOptions();
    });
    $('#opt-subs-all').addEventListener('click', () => {
      state.dlOpts.subsAll = !state.dlOpts.subsAll;
      renderDownloadOptions();
    });
    $('#opt-cc-all').addEventListener('click', () => {
      state.dlOpts.ccAll = !state.dlOpts.ccAll;
      renderDownloadOptions();
    });

    function wireCustomLangInput(inputId, listKey, poolKey, allKey) {
      $(inputId).addEventListener('keydown', (ev) => {
        if (ev.key !== 'Enter') return;
        ev.preventDefault();
        const codes = parseCsvList(ev.target.value);
        if (codes.length === 0) return;
        state.dlOpts[allKey] = false;
        state.dlOpts[poolKey] = uniqMerge(state.dlOpts[poolKey], codes);
        state.dlOpts[listKey] = uniqMerge(state.dlOpts[listKey], codes);
        ev.target.value = '';
        renderDownloadOptions();
      });
    }
    wireCustomLangInput('#opt-audio-custom', 'audioLangs', 'customAudioPool', 'audioAll');
    wireCustomLangInput('#opt-subs-custom', 'subsLangs', 'customSubsPool', 'subsAll');
    wireCustomLangInput('#opt-cc-custom', 'ccLangs', 'customCcPool', 'ccAll');

    $('#btn-save-langs-default').addEventListener('click', saveLanguagesAsDefault);

    $('#opt-video-quality').addEventListener('change', (ev) => {
      state.dlOpts.videoQuality = ev.target.value;
      scheduleDiscoverPreview();
    });
    $('#opt-video-codec').addEventListener('change', (ev) => { state.dlOpts.videoCodec = ev.target.value; });
    $('#opt-audio-quality').addEventListener('change', (ev) => { state.dlOpts.audioQuality = ev.target.value; });
    $('#opt-track-name-lang').addEventListener('change', (ev) => { state.dlOpts.trackNameLang = ev.target.value; });
    $('#opt-metadata-lang').addEventListener('change', (ev) => {
      state.dlOpts.metadataLang = ev.target.value.trim();
      if (state.browseData && state.browseData.source_url) {
        browseUrl(state.browseData.source_url, { preserveSelection: true });
      }
    });

    $('#opt-overwrite').addEventListener('change', (ev) => { state.dlOpts.overwrite = ev.target.checked; });
    $('#opt-no-resume').addEventListener('change', (ev) => { state.dlOpts.noResume = ev.target.checked; });
    $('#opt-embed-chapters').addEventListener('change', (ev) => { state.dlOpts.embedChapters = ev.target.checked; });
    $('#opt-embed-cover').addEventListener('change', (ev) => { state.dlOpts.embedCover = ev.target.checked; });
    $('#opt-auto-fonts').addEventListener('change', (ev) => { state.dlOpts.autoFonts = ev.target.checked; });
    $('#opt-debug-manifest').addEventListener('change', (ev) => { state.dlOpts.debugManifest = ev.target.checked; });

    $('#opt-output-dir').addEventListener('input', (ev) => {
      state.dlOpts.outputDir = ev.target.value;
      updateDirFields();
      scheduleDiscoverPreview();
    });
    $('#opt-output-template').addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') ev.preventDefault();
    });
    $('#opt-output-template').addEventListener('input', (ev) => {
      // The textarea only exists so long templates wrap; a path is always one line.
      if (/[\r\n]/.test(ev.target.value)) ev.target.value = ev.target.value.replace(/[\r\n]+/g, '');
      state.dlOpts.outputTemplate = ev.target.value;
      scheduleDiscoverPreview();
    });
    $('#opt-clean-season').addEventListener('change', (ev) => {
      state.dlOpts.cleanSeasonTitles = ev.target.checked;
      renderSeasonsList();
      scheduleDiscoverPreview();
    });
    $('#opt-filename-chars').addEventListener('change', (ev) => {
      state.dlOpts.filenameChars = ev.target.value;
      scheduleDiscoverPreview();
    });

    $('#btn-enqueue-selected').addEventListener('click', () => enqueueSelectedEpisodes({ overwrite: false }));
    $('#btn-enqueue-overwrite').addEventListener('click', () => enqueueSelectedEpisodes({ overwrite: true }));

    // Batch modal
    $('#btn-open-batch').addEventListener('click', openBatchModal);
    for (const btn of $$('[data-close-modal]')) {
      btn.addEventListener('click', closeModals);
    }
    $('#batch-modal').addEventListener('click', (ev) => {
      if (ev.target === ev.currentTarget) closeModals();
    });
    $('#batch-form').addEventListener('submit', submitBatchUrls);
    bindFolderBrowser();

    // Queue controls
    $('#btn-queue-pause').addEventListener('click', async () => {
      try {
        const res = await apiFetch('/api/queue/pause', { method: 'POST', json: { paused: !state.paused } });
        state.paused = Boolean(res.paused);
        renderQueue();
        updateTopbarStatus();
        toast(state.paused ? 'Queue paused' : 'Queue resumed', 'info');
      } catch (err) {
        toast(`Failed to toggle pause: ${err.message}`, 'error');
      }
    });

    $('#btn-queue-retry-all').addEventListener('click', async () => {
      try {
        const res = await apiFetch('/api/queue/retry-all', { method: 'POST' });
        toast(`Re-queued ${res.retried || 0} failed job(s)`, (res.retried || 0) > 0 ? 'success' : 'info');
      } catch (err) {
        toast(`Retry all failed: ${err.message}`, 'error');
      }
    });

    $('#btn-queue-clear').addEventListener('click', async () => {
      try {
        const res = await apiFetch('/api/queue/clear', { method: 'POST' });
        toast(`Cleared ${res.removed || 0} finished job(s)`, 'info');
      } catch (err) {
        toast(`Clear failed: ${err.message}`, 'error');
      }
    });

    for (const btn of $$('.queue-filter-btn')) {
      btn.addEventListener('click', () => {
        state.queueFilter = btn.dataset.filter;
        for (const b of $$('.queue-filter-btn')) b.classList.toggle('active', b === btn);
        renderQueue();
      });
    }

    $('#queue-list').addEventListener('click', async (ev) => {
      const cancelBtn = ev.target.closest('[data-job-cancel]');
      if (cancelBtn) {
        const id = cancelBtn.dataset.jobCancel;
        try {
          await apiFetch(`/api/queue/${id}/cancel`, { method: 'POST' });
          toast(`Cancellation requested for job #${id}`, 'info');
        } catch (err) {
          toast(`Cancel failed: ${err.message}`, 'error');
        }
        return;
      }

      const retryBtn = ev.target.closest('[data-job-retry]');
      if (retryBtn) {
        const id = retryBtn.dataset.jobRetry;
        const overwrite = retryBtn.dataset.retryOverwrite === '1';
        try {
          await apiFetch(`/api/queue/${id}/retry`, { method: 'POST', json: { overwrite } });
          toast(`Re-queued job #${id}${overwrite ? ' (overwrite)' : ''}`, 'success');
        } catch (err) {
          toast(`Retry failed: ${err.message}`, 'error');
        }
        return;
      }

      const moveBtn = ev.target.closest('[data-job-move]');
      if (moveBtn) {
        const id = moveBtn.dataset.jobId;
        const direction = moveBtn.dataset.jobMove;
        try {
          await apiFetch(`/api/queue/${id}/move`, { method: 'POST', json: { direction } });
        } catch (err) {
          toast(`Move failed: ${err.message}`, 'error');
        }
        return;
      }

      const deleteBtn = ev.target.closest('[data-job-delete]');
      if (deleteBtn) {
        const id = deleteBtn.dataset.jobDelete;
        const deleteFile = deleteBtn.dataset.deleteFile === '1';
        const job = state.queue.find((j) => String(j.id) === String(id));
        if (deleteFile) {
          const targetLabel = (job && job.output) ? job.output : `job #${id}`;
          if (!window.confirm(`Delete downloaded file from disk and remove from archive?\n\n${targetLabel}`)) {
            return;
          }
        }
        deleteBtn.disabled = true;
        try {
          const res = await apiFetch(`/api/queue/${id}/delete`, {
            method: 'POST',
            json: { delete_file: deleteFile },
          });
          if (deleteFile) {
            if (Array.isArray(res.removed_ids) && res.removed_ids.length > 0) {
              unmarkEpisodesArchivedInBrowse(res.removed_ids);
            }
            if (state.archiveLoaded) loadArchive();
            toast(
              res.file_deleted
                ? `Deleted file and removed from archive`
                : `File was already missing; removed from queue & archive`,
              'success'
            );
          } else {
            toast(`Removed job #${id} from queue`, 'info');
          }
        } catch (err) {
          toast(`Delete failed: ${err.message}`, 'error');
          deleteBtn.disabled = false;
        }
      }
    });

    // Archive & Import controls
    $('#btn-archive-refresh').addEventListener('click', loadArchive);
    $('#btn-archive-prune').addEventListener('click', pruneArchive);
    $('#btn-archive-fonts').addEventListener('click', (ev) => {
      // Shift+click checks every file, also ones from before this feature.
      retryFonts(ev.shiftKey ? { all: true } : {}, null);
    });
    document.addEventListener('click', (ev) => {
      const btn = ev.target.closest('[data-fonts-retry]');
      if (!btn || btn.disabled) return;
      retryFonts({ paths: [btn.dataset.fontsRetry] }, btn);
    });
    $('#archive-list').addEventListener('click', async (ev) => {
      const delBtn = ev.target.closest('[data-archive-delete]');
      if (!delBtn) return;
      const deleteFile = delBtn.dataset.archiveDelete === '1';
      const path = delBtn.dataset.archivePath || '';
      const resolved = delBtn.dataset.archiveResolved || path;
      const ids = (delBtn.dataset.archiveIds || '').split(',').filter(Boolean);

      if (deleteFile) {
        if (!window.confirm(`Delete downloaded file from disk and remove from archive?\n\n${resolved}`)) {
          return;
        }
      }
      delBtn.disabled = true;
      try {
        const res = await apiFetch('/api/archive/delete', {
          method: 'POST',
          json: { path, ids, delete_file: deleteFile },
        });
        if (Array.isArray(res.removed_ids) && res.removed_ids.length > 0) {
          unmarkEpisodesArchivedInBrowse(res.removed_ids);
        }
        await loadArchive();
        toast(
          deleteFile
            ? (res.file_deleted ? `Deleted file: ${path}` : `File already missing; removed from archive`)
            : `Removed archive entry: ${path}`,
          'success'
        );
      } catch (err) {
        toast(`Delete failed: ${err.message}`, 'error');
        delBtn.disabled = false;
      }
    });
    $('#btn-toggle-import').addEventListener('click', (ev) => {
      const hidden = $('#import-panel').classList.toggle('hidden');
      ev.currentTarget.setAttribute('aria-expanded', String(!hidden));
      if (!hidden) $('#import-panel').scrollIntoView({ block: 'nearest' });
    });
    $('#import-form').addEventListener('submit', runMkvImport);
    $('#archive-filter-input').addEventListener('input', (ev) => {
      state.archiveFilter = ev.target.value;
      renderArchive();
    });
    for (const btn of $$('.archive-status-btn')) {
      btn.addEventListener('click', () => {
        state.archiveStatusFilter = btn.dataset.status;
        for (const b of $$('.archive-status-btn')) b.classList.toggle('active', b === btn);
        renderArchive();
      });
    }

    // Settings section navigation
    const settingsScroll = $('#settings-scroll');
    const jumpBtns = $$('[data-settings-jump]');
    const markJump = (id) => {
      for (const b of jumpBtns) b.classList.toggle('active', b.dataset.settingsJump === id);
    };
    let jumpTarget = null;
    for (const btn of jumpBtns) {
      btn.addEventListener('click', () => {
        jumpTarget = btn.dataset.settingsJump;
        markJump(jumpTarget);
        $(`#${jumpTarget}`).scrollIntoView({ block: 'start' });
      });
    }
    settingsScroll.addEventListener('scroll', () => {
      if (jumpTarget) {
        // Short last sections cannot reach the top; keep the clicked one highlighted.
        jumpTarget = null;
        return;
      }
      const top = settingsScroll.getBoundingClientRect().top + 80;
      let current = jumpBtns[0].dataset.settingsJump;
      for (const b of jumpBtns) {
        if ($(`#${b.dataset.settingsJump}`).getBoundingClientRect().top <= top) current = b.dataset.settingsJump;
      }
      markJump(current);
    }, { passive: true });

    // Settings & Doctor controls
    $('#btn-doctor-online').addEventListener('click', () => runDoctor(false));
    $('#btn-doctor-offline').addEventListener('click', () => runDoctor(true));
    $('#settings-form').addEventListener('submit', saveSettings);
    $('#btn-settings-reload').addEventListener('click', reloadSettings);
    $('#btn-clear-etp-rt').addEventListener('click', clearCookie);

    $('#settings-form').addEventListener('input', (ev) => {
      if (ev.target.type === 'file') return;
      setSettingsDirty(true);
      if (['cfg-output-dir', 'cfg-output-template', 'cfg-filename-chars', 'cfg-video-quality'].includes(ev.target.id)) {
        if (ev.target.id === 'cfg-output-template') highlightActivePreset(ev.target.value);
        if (ev.target.id === 'cfg-output-dir') updateDirFields();
        scheduleSettingsPreview();
      }
      scheduleSettingsAutosave(700);
    });
    $('#settings-form').addEventListener('change', (ev) => {
      if (ev.target.type === 'file') return;
      setSettingsDirty(true);
      if (['cfg-clean-season-titles', 'cfg-filename-chars', 'cfg-video-quality'].includes(ev.target.id)) {
        scheduleSettingsPreview();
      }
      // Persist toggling autosave itself even when turning it off, and
      // immediately save checkboxes/selects when autosave is on.
      if (ev.target.id === 'cfg-autosave') {
        saveSettings(null, { silent: true });
      } else if (ev.target.type === 'checkbox' || ev.target.tagName === 'SELECT') {
        scheduleSettingsAutosave(0);
      } else {
        scheduleSettingsAutosave(300);
      }
    });

    for (const btn of $$('.preset-btn')) {
      btn.addEventListener('click', () => {
        const preset = btn.dataset.preset;
        const tpl = PRESET_TEMPLATES[preset] || preset;
        $('#cfg-output-template').value = tpl;
        highlightActivePreset(tpl, preset);
        setSettingsDirty(true);
        scheduleSettingsPreview();
        scheduleSettingsAutosave(0);
      });
    }

    for (const chip of $$('.tpl-var-chip')) {
      chip.addEventListener('click', () => {
        const input = $('#cfg-output-template');
        const token = chip.dataset.var;
        const start = input.selectionStart ?? input.value.length;
        const end = input.selectionEnd ?? input.value.length;
        input.value = input.value.slice(0, start) + token + input.value.slice(end);
        input.focus();
        input.setSelectionRange(start + token.length, start + token.length);
        highlightActivePreset(input.value);
        setSettingsDirty(true);
        scheduleSettingsPreview();
        scheduleSettingsAutosave(700);
      });
    }

    $('#cfg-attachments-list').addEventListener('click', (ev) => {
      const btn = ev.target.closest('[data-remove-attachment]');
      if (!btn) return;
      const idx = Number(btn.dataset.removeAttachment);
      state.settingsAttachments.splice(idx, 1);
      renderAttachmentsList();
      setSettingsDirty(true);
      scheduleSettingsAutosave(0);
    });

    $('#file-wvd').addEventListener('change', (ev) => uploadAssetFile('wvd', ev.target));
    $('#file-client-id').addEventListener('change', (ev) => uploadAssetFile('client_id', ev.target));
    $('#file-private-key').addEventListener('change', (ev) => uploadAssetFile('private_key', ev.target));
    $('#file-attachment').addEventListener('change', async (ev) => {
      const input = ev.target;
      const files = [...(input.files || [])];
      input.value = '';
      await uploadAttachments(files);
    });
    const dropZone = $('#cfg-attachments-list');
    dropZone.addEventListener('dragover', (ev) => {
      if (!ev.dataTransfer || ![...ev.dataTransfer.types].includes('Files')) return;
      ev.preventDefault();
      dropZone.classList.add('drop-target');
    });
    dropZone.addEventListener('dragleave', () => dropZone.classList.remove('drop-target'));
    dropZone.addEventListener('drop', (ev) => {
      if (!ev.dataTransfer || !ev.dataTransfer.files.length) return;
      ev.preventDefault();
      dropZone.classList.remove('drop-target');
      uploadAttachments(ev.dataTransfer.files);
    });

    // Logs controls
    $('#logs-filter-input').addEventListener('input', (ev) => {
      state.logFilter = ev.target.value;
      renderLogs();
    });
    for (const btn of $$('.log-level-btn')) {
      btn.addEventListener('click', () => {
        state.logLevel = btn.dataset.level;
        for (const b of $$('.log-level-btn')) b.classList.toggle('active', b === btn);
        renderLogs();
      });
    }
    $('#logs-autoscroll').addEventListener('change', (ev) => {
      state.logAutoScroll = ev.target.checked;
      if (state.logAutoScroll) {
        const vp = $('#logs-container');
        vp.scrollTop = vp.scrollHeight;
      }
    });
    $('#btn-logs-copy').addEventListener('click', async () => {
      const text = state.logs
        .filter(logMatchesFilter)
        .map((l) => `[${l.ts}] [${(l.level || 'info').toUpperCase()}] ${l.message}`)
        .join('\n');
      if (!text) {
        toast('No logs to copy', 'warn');
        return;
      }
      try {
        await navigator.clipboard.writeText(text);
        toast('Copied visible logs to clipboard', 'success');
      } catch {
        toast('Clipboard access denied by browser', 'error');
      }
    });
    $('#btn-logs-clear').addEventListener('click', async () => {
      try {
        await apiFetch('/api/logs/clear', { method: 'POST' });
        state.logs = [];
        renderLogs();
        toast('Logs cleared', 'info');
      } catch (err) {
        toast(`Failed to clear logs: ${err.message}`, 'error');
      }
    });
  }

  function bindInfoTooltips() {
    const tip = $('#floating-tooltip');
    if (!tip) return;
    let activeTarget = null;

    const show = (el) => {
      const text = el.dataset.tip;
      if (!text) return;
      activeTarget = el;
      tip.textContent = text;
      tip.classList.remove('hidden');
      const rect = el.getBoundingClientRect();
      const tipRect = tip.getBoundingClientRect();
      const pad = 10;
      let left = rect.left + rect.width / 2 - tipRect.width / 2;
      left = Math.max(pad, Math.min(left, window.innerWidth - tipRect.width - pad));
      let top = rect.top - tipRect.height - 8;
      if (top < pad) {
        top = rect.bottom + 8;
      }
      tip.style.left = `${Math.round(left)}px`;
      tip.style.top = `${Math.round(top)}px`;
    };

    const hide = () => {
      activeTarget = null;
      tip.classList.add('hidden');
    };

    document.addEventListener('mouseover', (ev) => {
      const el = ev.target.closest('.info-tip');
      if (el) show(el);
    });
    document.addEventListener('mouseout', (ev) => {
      if (ev.target.closest('.info-tip')) hide();
    });
    document.addEventListener('focusin', (ev) => {
      const el = ev.target.closest('.info-tip');
      if (el) show(el);
    });
    document.addEventListener('focusout', (ev) => {
      if (ev.target.closest('.info-tip')) hide();
    });
    document.addEventListener('click', (ev) => {
      const el = ev.target.closest('.info-tip');
      if (el) {
        ev.preventDefault();
        ev.stopPropagation();
        if (activeTarget === el && !tip.classList.contains('hidden')) {
          hide();
        } else {
          show(el);
        }
      } else if (activeTarget) {
        hide();
      }
    });
    // Capture phase: panes scroll, not the window, and scroll events do not bubble.
    window.addEventListener('scroll', hide, { passive: true, capture: true });
    window.addEventListener('resize', hide, { passive: true });
  }

  // =========================================================================
  // Initialization
  // =========================================================================

  document.addEventListener('DOMContentLoaded', () => {
    bindEvents();
    bindInfoTooltips();
    bootstrap();
    connectSse();
  });
})();
