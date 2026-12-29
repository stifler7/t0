(() => {
  'use strict';

  const TOKEN_KEY = 't0_auth_token';
  const ALL_PROJECTS = '__all__';

  const state = {
    token: null,
    activeTab: 'agents',
    panes: [],
    profiles: [],
    profilesLoaded: false,
    profilesError: null,
    defaultWorkdir: '',
    selectedProject: ALL_PROJECTS,
    selectedPaneId: null,
    initialPanePending: true,
    chatReqSeq: 0,
    displayedChatPaneId: null,
    orch: {
      runs: [],
      tasks: [],
      dispatches: [],
      messages: [],
      gates: [],
    },
    bots: {
      bots: [],
      runs: [],
    },
    diffDispatchId: null,
    modalStack: [],
    ws: null,
    wsRetryMs: 1000,
    termTimer: null,
    termAutoScroll: true,
  };

  // Ingest ?token= once, store in localStorage, immediately strip from URL history.
  function bootstrapAuth() {
    const url = new URL(window.location.href);
    const qrToken = url.searchParams.get('token');
    const paneParam = url.searchParams.get('pane');

    if (qrToken && qrToken.trim().length > 0) {
      localStorage.setItem(TOKEN_KEY, qrToken.trim());
      url.searchParams.delete('token');
      const cleanSearch = url.searchParams.toString();
      const cleanUrl = url.pathname + (cleanSearch ? `?${cleanSearch}` : '') + url.hash;
      window.history.replaceState(null, '', cleanUrl);
    }

    if (paneParam) {
      state.selectedPaneId = paneParam;
      state.initialPanePending = false;
    }

    state.token = localStorage.getItem(TOKEN_KEY);
    if (!state.token) {
      openAuthModal();
    }
  }

  const $ = (id) => document.getElementById(id);

  function showToast(msg, durationMs = 2400, isError = false) {
    const el = $('toast');
    el.textContent = msg;
    el.classList.toggle('error', Boolean(isError));
    el.classList.add('visible');
    clearTimeout(showToast._t);
    showToast._t = setTimeout(() => el.classList.remove('visible'), durationMs);
  }

  function showApiErrorToast(prefix, err) {
    const message = (err && err.message) ? String(err.message) : 'Request failed';
    if (err && err.status === 429) {
      showToast(message, 5000, true);
      return;
    }
    showToast(`${prefix}: ${message}`, 2800, false);
  }

  function pushModal(id) {
    state.modalStack = state.modalStack.filter((item) => item !== id);
    state.modalStack.push(id);
  }

  function removeModal(id) {
    state.modalStack = state.modalStack.filter((item) => item !== id);
  }

  function closeTopModal() {
    const authEl = $('auth-modal');
    if (authEl && authEl.classList.contains('open')) {
      return false;
    }
    for (let i = state.modalStack.length - 1; i >= 0; i -= 1) {
      const id = state.modalStack[i];
      const el = $(id);
      if (el && el.classList.contains('open')) {
        if (id === 'auth-modal') {
          return false;
        }
        if (id === 'review-loop-modal') closeReviewLoopModal();
        else if (id === 'diff-modal') closeDiffModal();
        else if (id === 'spawn-modal') closeSpawnModal();
        else if (id === 'guide-modal') closeGuideModal();
        else {
          el.classList.remove('open');
          removeModal(id);
        }
        return true;
      }
    }
    return false;
  }

  function escapeHtml(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function formatEpoch(ts) {
    const n = Number(ts);
    if (!Number.isFinite(n) || n <= 0) return '';
    const ms = n > 1e12 ? n : n * 1000;
    const d = new Date(ms);
    if (Number.isNaN(d.getTime())) return String(ts);
    const months = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
    const mon = months[d.getMonth()];
    const day = String(d.getDate()).padStart(2, '0');
    const hh = String(d.getHours()).padStart(2, '0');
    const mm = String(d.getMinutes()).padStart(2, '0');
    return `${mon} ${day}, ${hh}:${mm}`;
  }

  function normalizeStatus(pane) {
    const raw = String(pane.status || pane.state || '').toUpperCase();
    if (raw === 'WORK' || raw === 'WORKING' || raw === 'RUNNING') return 'WORK';
    if (raw === 'APPR' || raw === 'APPROVAL' || raw === 'WAITING_APPROVAL' || raw === 'NEEDS_APPROVAL') return 'APPR';
    if (raw === 'ASK' || raw === 'WAITING' || raw === 'WAITING_QUESTION' || raw === 'INPUT') return 'ASK';
    if (raw === 'DONE' || raw === 'COMPLETED') return 'DONE';
    if (raw === 'ERR' || raw === 'ERROR' || raw === 'FAILED') return 'ERR';
    if (raw === 'IDLE') return 'IDLE';
    if (pane.kind && typeof pane.kind === 'object' && pane.kind.Agent) return 'WORK';
    return 'IDLE';
  }

  function statusText(code) {
    switch (code) {
      case 'WORK': return 'Working';
      case 'APPR': return 'Waiting for approval';
      case 'ASK': return 'Needs input';
      case 'DONE': return 'Done';
      case 'ERR': return 'Error';
      default: return 'Idle';
    }
  }

  function normalizeCwdKey(rawCwd) {
    const raw = String(rawCwd || '').trim();
    if (!raw || raw === '~') return '~';
    let normalized = raw.replace(/\\/g, '/').replace(/\/+$/, '');
    if (!normalized) return '/';
    if (/^[A-Za-z]:$/.test(normalized)) {
      normalized += '/';
    }
    return normalized;
  }

  function splitCwdSegments(key) {
    if (!key || key === '~' || key === '/') return [];
    return key.split('/').filter((seg) => seg && !/^[A-Za-z]:$/.test(seg));
  }

  function leafLabelForKey(key) {
    if (!key || key === '~') return '~';
    if (key === '/') return '/';
    const segs = splitCwdSegments(key);
    return segs.length > 0 ? segs[segs.length - 1] : key;
  }

  function parentLeafLabelForKey(key) {
    const segs = splitCwdSegments(key);
    if (segs.length >= 2) {
      return `${segs[segs.length - 2]}/${segs[segs.length - 1]}`;
    }
    return key;
  }

  function projectKeyForPane(pane) {
    const rawCwd = String((pane && pane.cwd) || '').trim();
    if (rawCwd) return normalizeCwdKey(rawCwd);
    if (pane && typeof pane.project === 'string' && pane.project.trim().length > 0) {
      return pane.project.trim();
    }
    return '~';
  }

  function groupPanesByProject(panes) {
    const map = new Map();
    for (const pane of panes) {
      const key = projectKeyForPane(pane);
      if (!map.has(key)) {
        map.set(key, {
          key,
          leaf: leafLabelForKey(key),
          label: leafLabelForKey(key),
          cwd: String((pane && pane.cwd) || '').trim() || key,
          panes: [],
        });
      }
      const entry = map.get(key);
      if ((!entry.cwd || entry.cwd === '~') && pane && pane.cwd) {
        entry.cwd = pane.cwd;
      }
      entry.panes.push(pane);
    }

    const groups = Array.from(map.values());
    const leafCounts = new Map();
    for (const g of groups) {
      leafCounts.set(g.leaf, (leafCounts.get(g.leaf) || 0) + 1);
    }

    const parentCounts = new Map();
    for (const g of groups) {
      if ((leafCounts.get(g.leaf) || 0) > 1) {
        const pl = parentLeafLabelForKey(g.key);
        g.label = pl;
        parentCounts.set(pl, (parentCounts.get(pl) || 0) + 1);
      }
    }
    for (const g of groups) {
      if ((leafCounts.get(g.leaf) || 0) > 1 && (parentCounts.get(g.label) || 0) > 1) {
        g.label = g.key;
      }
    }

    return groups;
  }

  function discoveredRepoDirs() {
    const seen = new Map();
    const addDir = (raw) => {
      const trimmed = String(raw || '').trim();
      if (!trimmed || trimmed === '~') return;
      const key = normalizeCwdKey(trimmed);
      if (!seen.has(key)) {
        seen.set(key, trimmed);
      }
    };
    addDir(state.defaultWorkdir);
    for (const pane of state.panes) {
      addDir(pane && pane.cwd);
    }
    return Array.from(seen.values());
  }

  async function apiFetch(path, options = {}) {
    const headers = Object.assign({ Accept: 'application/json' }, options.headers || {});
    if (state.token) {
      headers.Authorization = `Bearer ${state.token}`;
    }
    if (options.body && !headers['Content-Type']) {
      headers['Content-Type'] = 'application/json';
    }

    const res = await fetch(path, Object.assign({}, options, { headers }));
    if (res.status === 401) {
      openAuthModal('Token rejected. Enter pairing token.');
      throw new Error('Unauthorized');
    }

    const text = await res.text();
    let data = null;
    try {
      data = text ? JSON.parse(text) : null;
    } catch (_) {
      data = { message: text };
    }

    if (!res.ok) {
      const msg = (data && (data.error || data.message)) || `HTTP ${res.status}`;
      const err = new Error(msg);
      err.status = res.status;
      err.payload = data;
      throw err;
    }
    return data;
  }

  function setConnStatus(mode, label) {
    const pill = $('conn-pill');
    const text = $('conn-label');
    pill.classList.remove('live', 'offline');
    if (mode) pill.classList.add(mode);
    text.textContent = label;
  }

  function connectWs() {
    if (!state.token) return;
    if (state.ws && (state.ws.readyState === WebSocket.OPEN || state.ws.readyState === WebSocket.CONNECTING)) {
      return;
    }

    const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const wsUrl = `${proto}//${window.location.host}/ws/state`;

    try {
      // Pass bearer token via subprotocol so it never appears in query logs.
      const ws = new WebSocket(wsUrl, ['t0.v1', `t0-auth.${state.token}`]);
      state.ws = ws;
      setConnStatus('', 'Connecting');

      ws.addEventListener('open', () => {
        state.wsRetryMs = 1000;
        setConnStatus('live', 'Connected');
      });

      ws.addEventListener('message', (ev) => {
        try {
          const msg = JSON.parse(ev.data);
          if ((msg.type === 'snapshot' || msg.type === 'panes') && Array.isArray(msg.panes)) {
            applyPanes(msg.panes);
          } else if (msg.type === 'orch') {
            refreshOrch();
          } else if (msg.type === 'bots') {
            refreshBots();
          } else if (msg.type === 'hook') {
            refreshPanes();
            if (state.activeTab === 'chat' && state.selectedPaneId) {
              refreshChat();
            } else if (state.activeTab === 'orch') {
              refreshOrch();
            }
          }
        } catch (_) {}
      });

      ws.addEventListener('close', () => {
        setConnStatus('offline', 'Disconnected');
        state.ws = null;
        if (state.token) {
          setTimeout(connectWs, state.wsRetryMs);
          state.wsRetryMs = Math.min(state.wsRetryMs * 2, 15000);
        }
      });

      ws.addEventListener('error', () => {
        setConnStatus('offline', 'Disconnected');
      });
    } catch (_) {
      setConnStatus('offline', 'Disconnected');
    }
  }

  function switchTab(tab) {
    state.activeTab = tab;
    document.querySelectorAll('.panel').forEach((p) => {
      p.classList.toggle('active', p.id === `panel-${tab}`);
    });
    document.querySelectorAll('.tab-btn').forEach((b) => {
      const active = b.dataset.tab === tab;
      b.classList.toggle('active', active);
      if (active) {
        b.setAttribute('aria-current', 'page');
      } else {
        b.removeAttribute('aria-current');
      }
    });

    if (state.termTimer) {
      clearInterval(state.termTimer);
      state.termTimer = null;
    }

    if (tab === 'agents') {
      refreshPanes();
    } else if (tab === 'chat') {
      syncPaneSelectors();
      refreshChat();
    } else if (tab === 'orch') {
      loadProfiles();
      refreshOrch();
    } else if (tab === 'bots') {
      refreshBots();
    } else if (tab === 'term') {
      refreshTerm();
      state.termTimer = setInterval(refreshTerm, 2000);
    } else if (tab === 'usage') {
      refreshUsage();
    }
  }

  function updateApprovalButtons() {
    const ready = Boolean(
      state.selectedPaneId &&
      state.displayedChatPaneId === String(state.selectedPaneId)
    );
    const approveBtn = $('btn-approve');
    const denyBtn = $('btn-deny');
    if (approveBtn) approveBtn.disabled = !ready;
    if (denyBtn) denyBtn.disabled = !ready;
  }

  function applyPanes(panes) {
    state.panes = Array.isArray(panes) ? panes : [];
    if (
      state.selectedPaneId &&
      !state.panes.some((p) => String(p.pane_id) === String(state.selectedPaneId))
    ) {
      state.selectedPaneId = null;
      state.displayedChatPaneId = null;
      state.initialPanePending = false;
      if (state.activeTab === 'chat') {
        $('chat-stream').innerHTML = '<div class="empty-state">Selected pane is no longer available. Select a pane.</div>';
      }
    } else if (!state.selectedPaneId && state.initialPanePending && state.panes.length > 0) {
      state.selectedPaneId = String(state.panes[0].pane_id);
      state.initialPanePending = false;
    }

    renderAgents();
    syncPaneSelectors();
    syncOrchRepoList();
    updateApprovalButtons();
  }

  async function refreshPanes() {
    if (!state.token) return;
    try {
      const data = await apiFetch('/api/panes');
      applyPanes(Array.isArray(data) ? data : (data.panes || []));
    } catch (err) {
      if (err.message !== 'Unauthorized') {
        $('agents-list').innerHTML = `<div class="empty-state">${escapeHtml(err.message)}</div>`;
      }
    }
  }

  async function loadProfiles(force = false) {
    if (!state.token) return;
    if (state.profilesLoaded && !force) return;
    try {
      const data = await apiFetch('/api/profiles');
      state.profiles = (data && Array.isArray(data.profiles)) ? data.profiles : [];
      if (data && typeof data.default_workdir === 'string') {
        state.defaultWorkdir = data.default_workdir;
      }
      state.profilesLoaded = true;
      state.profilesError = null;
      renderSpawnProfileChips();
      if (state.activeTab === 'orch') {
        renderOrch();
      }
    } catch (err) {
      state.profilesError = (err && err.message) ? err.message : 'Unable to load profiles.';
      renderSpawnProfileChips();
      if (state.activeTab === 'orch') {
        renderOrch();
      }
    }
  }

  function renderPaneRow(pane) {
    const id = String(pane.pane_id);
    const code = normalizeStatus(pane);
    const title = pane.title || pane.profile || `pane ${id}`;
    const cwd = pane.cwd || '~';
    const profileTag = pane.profile || pane.provider || '';
    const reason = pane.reason ? String(pane.reason) : '';
    const classes = ['agent-row'];
    if (code === 'APPR') classes.push('needs-approval');
    if (id === String(state.selectedPaneId)) classes.push('selected');
    return `
      <div class="${classes.join(' ')}" data-pane-id="${escapeHtml(id)}">
        <div class="agent-top">
          <span class="agent-name">${escapeHtml(title)}</span>
          <span class="agent-pane-id mono">#${escapeHtml(id)}</span>
        </div>
        <div class="agent-meta">
          <span class="agent-tags">
            <span class="status-label status-${escapeHtml(code)}">
              <span class="status-dot"></span>${escapeHtml(statusText(code))}
            </span>
            ${profileTag ? `<span class="agent-profile-tag mono">${escapeHtml(profileTag)}</span>` : ''}
          </span>
          <span class="agent-cwd mono" title="${escapeHtml(cwd)}">${escapeHtml(cwd)}</span>
        </div>
        ${reason ? `<div class="agent-reason">${escapeHtml(reason)}</div>` : ''}
        <div class="agent-actions">
          <button class="btn btn-sm" type="button" data-action="chat" data-pane-id="${escapeHtml(id)}">Chat</button>
          <button class="btn btn-sm" type="button" data-action="term" data-pane-id="${escapeHtml(id)}">Terminal</button>
          ${code === 'APPR' ? `<button class="btn btn-primary btn-sm" type="button" data-action="quick-approve" data-pane-id="${escapeHtml(id)}">Approve</button>` : ''}
        </div>
      </div>
    `;
  }

  function renderAgents() {
    const list = $('agents-list');
    const filtersEl = $('agents-project-filters');
    const projectBar = $('agents-project-bar');
    const projectCwdEl = $('agents-project-cwd');
    const launchProjectBtn = $('btn-launch-project');

    const n = state.panes.length;
    $('agents-count').textContent = `${n} ${n === 1 ? 'pane' : 'panes'}`;

    const groups = groupPanesByProject(state.panes);
    if (
      state.selectedProject !== ALL_PROJECTS &&
      !groups.some((g) => g.key === state.selectedProject)
    ) {
      state.selectedProject = ALL_PROJECTS;
    }

    if (n === 0) {
      filtersEl.innerHTML = '';
      projectBar.hidden = true;
      list.innerHTML = '<div class="empty-state">No panes. Start an agent to open one.</div>';
      return;
    }

    const pillsHtml = [
      `<button class="filter-pill${state.selectedProject === ALL_PROJECTS ? ' active' : ''}" type="button" data-project="${ALL_PROJECTS}">All <span class="filter-pill-count">${n}</span></button>`,
      ...groups.map((g) => {
        const active = state.selectedProject === g.key ? ' active' : '';
        return `<button class="filter-pill${active}" type="button" data-project="${escapeHtml(g.key)}" title="${escapeHtml(g.cwd || g.key)}">${escapeHtml(g.label)} <span class="filter-pill-count">${g.panes.length}</span></button>`;
      }),
    ].join('');
    filtersEl.innerHTML = pillsHtml;

    if (state.selectedProject === ALL_PROJECTS) {
      projectBar.hidden = true;
      list.innerHTML = groups
        .map((g) => `
          <div class="project-group-header">
            <div class="project-group-title" title="${escapeHtml(g.cwd || g.key)}">
              <span>${escapeHtml(g.label)}</span>
              <span class="count-label mono">(${g.panes.length})</span>
            </div>
            <button class="btn btn-sm" type="button" data-action="launch-project" data-cwd="${escapeHtml(g.cwd || '')}">+ Launch</button>
          </div>
          ${g.panes.map(renderPaneRow).join('')}
        `)
        .join('');
    } else {
      const selectedGroup = groups.find((g) => g.key === state.selectedProject);
      if (!selectedGroup) {
        projectBar.hidden = true;
        list.innerHTML = '';
        return;
      }
      projectBar.hidden = false;
      projectCwdEl.textContent = selectedGroup.cwd || '~';
      launchProjectBtn.textContent = `+ Launch in ${selectedGroup.label}`;
      launchProjectBtn.dataset.cwd = selectedGroup.cwd || '';
      list.innerHTML = selectedGroup.panes.map(renderPaneRow).join('');
    }
  }

  function syncPaneSelectors() {
    const groups = groupPanesByProject(state.panes);
    const placeholder = !state.selectedPaneId && state.panes.length > 0
      ? '<option value="" selected>Select a pane…</option>'
      : '';
    const optionsHtml = state.panes.length
      ? placeholder + groups
          .map((g) => {
            const items = g.panes
              .map((p) => {
                const id = String(p.pane_id);
                const label = `#${id} · ${p.title || p.profile || 'pane'} · ${statusText(normalizeStatus(p))}`;
                const sel = id === String(state.selectedPaneId) ? ' selected' : '';
                return `<option value="${escapeHtml(id)}"${sel}>${escapeHtml(label)}</option>`;
              })
              .join('');
            return `<optgroup label="${escapeHtml(g.label)}">${items}</optgroup>`;
          })
          .join('')
      : '<option value="">No panes</option>';

    $('chat-pane-select').innerHTML = optionsHtml;
    $('term-pane-select').innerHTML = optionsHtml;
    updateChatSubtitle();
    updateApprovalButtons();
  }

  function updateChatSubtitle() {
    const sub = $('chat-pane-subtitle');
    if (!state.selectedPaneId || state.panes.length === 0) {
      sub.hidden = true;
      sub.textContent = '';
      return;
    }
    const pane = state.panes.find((p) => String(p.pane_id) === String(state.selectedPaneId));
    if (!pane) {
      sub.hidden = true;
      sub.textContent = '';
      return;
    }
    const groups = groupPanesByProject(state.panes);
    const paneKey = projectKeyForPane(pane);
    const group = groups.find((g) => g.key === paneKey);
    const project = group ? group.label : leafLabelForKey(paneKey);
    const profile = pane.profile || pane.provider || pane.title || `pane ${pane.pane_id}`;
    const code = normalizeStatus(pane);
    sub.hidden = false;
    sub.textContent = `${project} · ${profile} · #${pane.pane_id} · ${statusText(code)}`;
  }

  async function refreshChat() {
    const stream = $('chat-stream');
    const targetPaneId = state.selectedPaneId ? String(state.selectedPaneId) : null;
    if (!targetPaneId || state.displayedChatPaneId !== targetPaneId) {
      state.displayedChatPaneId = null;
    }
    updateChatSubtitle();
    updateApprovalButtons();

    const seq = ++state.chatReqSeq;
    if (!state.token || !targetPaneId) {
      stream.innerHTML = '<div class="empty-state">Select a pane.</div>';
      return;
    }

    try {
      const data = await apiFetch(`/api/chat/${encodeURIComponent(targetPaneId)}`);
      if (seq !== state.chatReqSeq || String(state.selectedPaneId || '') !== targetPaneId) {
        return;
      }
      const messages = Array.isArray(data) ? data : (data.messages || []);
      if (messages.length === 0) {
        const note = (data && data.note) || 'No transcript available.';
        stream.innerHTML = `<div class="empty-state">${escapeHtml(note)}</div>`;
      } else {
        stream.innerHTML = messages
          .map((m) => {
            const kind = String(m.kind || m.role || 'assistant').toLowerCase();
            if (kind === 'tool_call') {
              const ok = m.ok !== false;
              const summary = m.summary ? ` ${m.summary}` : '';
              return `
                <div class="chat-msg">
                  <div class="tool-row mono">
                    <span>${escapeHtml(m.name || 'tool')}${escapeHtml(summary)}</span>
                    <span class="${ok ? 'tool-ok' : 'tool-err'}">${ok ? 'ok' : 'err'}</span>
                  </div>
                </div>
              `;
            }
            if (kind === 'question') {
              const opts = Array.isArray(m.options) && m.options.length
                ? ` (${m.options.join(', ')})`
                : '';
              return `
                <div class="chat-msg">
                  <div class="chat-role">Question</div>
                  <div class="chat-body">${escapeHtml((m.text || m.content || '') + opts)}</div>
                </div>
              `;
            }
            const roleLabel = kind === 'user' ? 'You' : 'Assistant';
            return `
              <div class="chat-msg">
                <div class="chat-role role-${escapeHtml(kind)}">${roleLabel}</div>
                <div class="chat-body">${escapeHtml(m.text || m.content || '')}</div>
              </div>
            `;
          })
          .join('');
      }
      state.displayedChatPaneId = targetPaneId;
      updateApprovalButtons();
    } catch (err) {
      if (seq !== state.chatReqSeq) return;
      state.displayedChatPaneId = null;
      updateApprovalButtons();
      if (err.message !== 'Unauthorized') {
        stream.innerHTML = `<div class="empty-state">${escapeHtml(err.message)}</div>`;
      }
    }
  }

  async function approvePane(paneId, allow) {
    if (!paneId) return;
    const action = allow ? 'approve' : 'deny';
    try {
      await apiFetch(`/api/panes/${encodeURIComponent(paneId)}/${action}`, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      showToast(allow ? 'Approval sent' : 'Denial sent');
      refreshPanes();
      if (state.activeTab === 'chat' && String(state.selectedPaneId || '') === String(paneId)) {
        refreshChat();
      }
    } catch (err) {
      showToast(`Error: ${err.message}`);
    }
  }

  async function approveCurrent(allow) {
    if (!state.selectedPaneId || state.displayedChatPaneId !== String(state.selectedPaneId)) {
      return;
    }
    return approvePane(state.selectedPaneId, allow);
  }

  async function sendChatReply() {
    if (!state.selectedPaneId) return;
    const input = $('chat-reply-input');
    const text = input.value.trim();
    if (!text) return;
    try {
      await apiFetch(`/api/panes/${encodeURIComponent(state.selectedPaneId)}/send`, {
        method: 'POST',
        body: JSON.stringify({ text: text + '\n' }),
      });
      input.value = '';
      showToast('Reply sent');
      setTimeout(refreshChat, 400);
    } catch (err) {
      showToast(`Send failed: ${err.message}`);
    }
  }

  function badgeClassForStatus(status) {
    const s = String(status || '').toLowerCase();
    if (s === 'done' || s === 'running' || s === 'active' || s === 'reply' || s === 'resolved') {
      return 'badge-mint';
    }
    if (s === 'failed' || s === 'error' || s === 'err' || s === 'expired') {
      return 'badge-coral';
    }
    return 'badge-muted';
  }

  function syncOrchRepoList() {
    const datalist = $('orch-repo-list');
    if (!datalist) return;
    datalist.innerHTML = discoveredRepoDirs()
      .map((dir) => `<option value="${escapeHtml(dir)}"></option>`)
      .join('');
  }

  function renderOrchAccessSelect(attrName, id, labelPrefix) {
    return `
      <select class="select select-compact mono" aria-label="${escapeHtml(labelPrefix)} ${escapeHtml(id)}" ${attrName}="${escapeHtml(id)}">
        <option value="supervised" selected>supervised</option>
        <option value="read_only">read_only</option>
        <option value="full_access">full_access</option>
      </select>
    `;
  }

  function renderOrchProfileControl(taskId, attrName = 'data-orch-profile-for') {
    if (state.profiles.length > 0) {
      const options = state.profiles
        .map((p) => `<option value="${escapeHtml(p.name)}">${escapeHtml(p.name)}</option>`)
        .join('');
      return `
        <select class="select select-compact mono" aria-label="Select profile for ${escapeHtml(taskId)}" ${attrName}="${escapeHtml(taskId)}">
          ${options}
        </select>
      `;
    }
    if (state.profilesLoaded) {
      return '';
    }
    return `
      <input
        class="input input-sm mono"
        type="text"
        placeholder="Profile name"
        aria-label="Profile name for ${escapeHtml(taskId)}"
        ${attrName}="${escapeHtml(taskId)}"
        autocomplete="off"
      >
    `;
  }

  async function refreshOrch() {
    if (!state.token) return;
    try {
      const data = await apiFetch('/api/orch');
      state.orch = {
        runs: Array.isArray(data && data.runs) ? data.runs : [],
        tasks: Array.isArray(data && data.tasks) ? data.tasks : [],
        dispatches: Array.isArray(data && data.dispatches) ? data.dispatches : [],
        messages: Array.isArray(data && data.messages) ? data.messages : [],
        gates: Array.isArray(data && data.gates) ? data.gates : [],
      };
      renderOrch();
    } catch (err) {
      state.orch = { runs: [], tasks: [], dispatches: [], messages: [], gates: [] };
      $('orch-count').textContent = 'Unavailable';
      $('orch-empty').hidden = true;
      $('orch-content').hidden = false;
      $('orch-runs').innerHTML = `
        <div class="card orch-error-card">
          <div class="orch-error-text">${escapeHtml(err && err.message ? err.message : 'Unable to load orchestrator state.')}</div>
          <button class="btn btn-sm" type="button" data-action="orch-retry">Retry</button>
        </div>
      `;
      $('orch-messages').innerHTML = '<div class="empty-state">Unavailable while orchestrator data failed to load.</div>';
      $('orch-gates').innerHTML = '<div class="empty-state">Unavailable while orchestrator data failed to load.</div>';
    }
  }

  function findDispatchForTask(task, dispatches) {
    if (task.owner_dispatch_id) {
      const exact = dispatches.find((d) => String(d.id) === String(task.owner_dispatch_id));
      if (exact) return exact;
    }
    const matching = dispatches.filter((d) => String(d.task_id) === String(task.id));
    return matching.length > 0 ? matching[matching.length - 1] : null;
  }

  function accessModeBadgeClass(mode) {
    const m = String(mode || '').toLowerCase();
    if (m === 'full_access') return 'badge-coral';
    if (m === 'supervised') return 'badge-mint';
    return 'badge-muted';
  }

  function renderTaskRow(task, dispatches) {
    const dispatch = findDispatchForTask(task, dispatches);
    const taskStatus = String(task.status || 'pending');
    const isReady = taskStatus.toLowerCase() === 'ready';
    const dispatchStatus = dispatch ? String(dispatch.status || '').toLowerCase() : '';
    const hasLiveDispatch = Boolean(
      dispatch && (dispatchStatus === 'running' || dispatchStatus === 'active' || dispatchStatus === 'working')
    );
    const depsList = Array.isArray(task.deps) ? task.deps : [];
    const paneId = dispatch && dispatch.pane_id ? String(dispatch.pane_id) : '';
    const dispatchId = dispatch && dispatch.id ? String(dispatch.id) : '';
    const noConfiguredProfiles = state.profilesLoaded && state.profiles.length === 0;
    const repos = discoveredRepoDirs();
    const defaultRepo = repos[0] || '';
    const isChild = Boolean(task.parent_task_id);
    const roleTag = task.role ? String(task.role) : '';
    const accessModeTag = dispatch && dispatch.access_mode ? String(dispatch.access_mode) : '';

    return `
      <div class="orch-task-row${isChild ? ' is-child' : ''}">
        <div class="orch-task-head">
          <span class="orch-task-name">${isChild ? '↳ ' : ''}${escapeHtml(task.name || task.id)} <span class="count-label mono">(${escapeHtml(task.id)})</span></span>
          <span class="orch-msg-meta">
            ${roleTag ? `<span class="orch-badge badge-muted">${escapeHtml(roleTag)}</span>` : ''}
            <span class="orch-badge ${badgeClassForStatus(taskStatus)}">${escapeHtml(taskStatus)}</span>
          </span>
        </div>
        ${task.spec ? `<div class="orch-task-spec">${escapeHtml(task.spec)}</div>` : ''}
        ${task.summary ? `<div class="orch-task-spec">${escapeHtml(task.summary)}</div>` : ''}
        ${depsList.length > 0 ? `<div class="orch-dispatch-meta mono">deps: ${escapeHtml(depsList.join(', '))}</div>` : ''}
        ${dispatch ? `
          <div class="orch-dispatch-meta mono">
            <span>${escapeHtml(dispatch.profile || 'agent')}</span>
            ${paneId ? `<span>#${escapeHtml(paneId)}</span>` : ''}
            ${dispatch.branch ? `<span>${escapeHtml(dispatch.branch)}</span>` : ''}
            ${dispatch.status ? `<span>${escapeHtml(dispatch.status)}</span>` : ''}
            ${accessModeTag ? `<span class="orch-badge ${accessModeBadgeClass(accessModeTag)}">${escapeHtml(accessModeTag)}</span>` : ''}
          </div>
        ` : ''}
        <div class="agent-actions">
          ${paneId ? `
            <button class="btn btn-sm" type="button" data-action="orch-chat" data-pane-id="${escapeHtml(paneId)}">Chat</button>
            <button class="btn btn-sm" type="button" data-action="orch-term" data-pane-id="${escapeHtml(paneId)}">Terminal</button>
          ` : ''}
          ${dispatchId ? `
            <button class="btn btn-sm" type="button" data-action="orch-diff" data-dispatch-id="${escapeHtml(dispatchId)}">Diff</button>
          ` : ''}
          ${hasLiveDispatch && dispatchId ? `
            <button class="btn btn-sm btn-danger-sm" type="button" data-action="orch-stop" data-dispatch-id="${escapeHtml(dispatchId)}">Stop</button>
          ` : ''}
          ${isReady && !hasLiveDispatch ? (noConfiguredProfiles ? `
            <div class="orch-spawn-bar">
              <span class="orch-dispatch-meta">No profiles configured. Run t0 init.</span>
              <button class="btn btn-primary btn-sm" type="button" disabled>Spawn</button>
            </div>
          ` : `
            <div class="orch-spawn-bar">
              ${renderOrchProfileControl(task.id, 'data-orch-profile-for')}
              ${renderOrchAccessSelect('data-orch-access-for', task.id, 'Access mode for task')}
              <input
                class="input input-sm mono orch-repo-input"
                type="text"
                list="orch-repo-list"
                value="${escapeHtml(defaultRepo)}"
                placeholder="Repository directory"
                aria-label="Repository directory for task ${escapeHtml(task.id)}"
                data-orch-repo-for="${escapeHtml(task.id)}"
                autocomplete="off"
              >
              <label class="orch-checkbox">
                <input type="checkbox" checked data-orch-worktree-for="${escapeHtml(task.id)}">
                <span>Use worktree</span>
              </label>
              <button class="btn btn-primary btn-sm" type="button" data-action="orch-spawn" data-task-id="${escapeHtml(task.id)}">Spawn</button>
            </div>
          `) : ''}
        </div>
      </div>
    `;
  }

  function renderRunFanoutBar(run, runTasks, dispatches) {
    const readyCount = runTasks.filter((t) => {
      const st = String(t.status || '').toLowerCase();
      if (st !== 'ready') return false;
      const d = findDispatchForTask(t, dispatches);
      const dst = d ? String(d.status || '').toLowerCase() : '';
      return !(d && (dst === 'running' || dst === 'active' || dst === 'working'));
    }).length;
    if (readyCount === 0) return '';

    const noConfiguredProfiles = state.profilesLoaded && state.profiles.length === 0;
    const repos = discoveredRepoDirs();
    const defaultRepo = repos[0] || '';
    if (noConfiguredProfiles) {
      return `
        <div class="orch-fanout-bar">
          <span class="orch-dispatch-meta">${readyCount} ready — configure profiles with t0 init to fan-out.</span>
        </div>
      `;
    }
    return `
      <div class="orch-fanout-bar">
        ${renderOrchProfileControl(run.id, 'data-orch-fanout-profile-for')}
        ${renderOrchAccessSelect('data-orch-fanout-access-for', run.id, 'Access mode for fanout')}
        <input
          class="input input-sm mono orch-repo-input"
          type="text"
          list="orch-repo-list"
          value="${escapeHtml(defaultRepo)}"
          placeholder="Repository directory"
          aria-label="Repository directory for fanout ${escapeHtml(run.id)}"
          data-orch-fanout-repo-for="${escapeHtml(run.id)}"
          autocomplete="off"
        >
        <label class="orch-checkbox">
          <input type="checkbox" checked data-orch-fanout-worktree-for="${escapeHtml(run.id)}">
          <span>Worktree</span>
        </label>
        <button class="btn btn-primary btn-sm" type="button" data-action="orch-fanout" data-run-id="${escapeHtml(run.id)}" title="Spawn ready tasks in a batch (default 4, max 8)">Fan-out (${Math.min(readyCount, 4)}/${readyCount}, default 4, max 8)</button>
      </div>
    `;
  }

  function renderOrch() {
    const { runs, tasks, dispatches, messages, gates } = state.orch;
    const totalEmpty = runs.length === 0 && tasks.length === 0 && messages.length === 0 && gates.length === 0;

    syncOrchRepoList();
    $('orch-count').textContent = `${runs.length} ${runs.length === 1 ? 'run' : 'runs'} · ${tasks.length} ${tasks.length === 1 ? 'task' : 'tasks'}`;
    $('orch-empty').hidden = !totalEmpty;
    $('orch-content').hidden = totalEmpty;

    if (totalEmpty) return;

    const runsEl = $('orch-runs');
    if (runs.length === 0 && tasks.length === 0) {
      runsEl.innerHTML = '<div class="empty-state">No runs recorded yet.</div>';
    } else {
      const runIds = new Set(runs.map((r) => String(r.id)));
      const orphanTasks = tasks.filter((t) => !runIds.has(String(t.run_id)));
      const runCards = runs.map((run) => {
        const runTasks = tasks.filter((t) => String(t.run_id) === String(run.id));
        const runStatus = String(run.status || 'active');
        const isRunActive = !['done', 'completed', 'failed', 'cancelled', 'archived'].includes(
          runStatus.toLowerCase()
        );
        return `
          <div class="card orch-run-card">
            <div class="orch-run-head">
              <div class="orch-run-title-row">
                <span class="orch-run-name">${escapeHtml(run.name || run.id)}</span>
                <span class="orch-run-head-actions">
                  ${isRunActive ? `<button class="btn btn-sm" type="button" data-action="orch-review-loop" data-run-id="${escapeHtml(run.id)}" data-run-name="${escapeHtml(run.name || run.id)}">+ Review Loop</button>` : ''}
                  <span class="orch-badge ${badgeClassForStatus(runStatus)}">${escapeHtml(runStatus)}</span>
                </span>
              </div>
              <div class="orch-run-obj">${escapeHtml(run.objective || '')}</div>
              <div class="count-label mono">run: ${escapeHtml(run.id)}</div>
            </div>
            ${renderRunFanoutBar(run, runTasks, dispatches)}
            <div class="orch-task-list">
              ${runTasks.length > 0
                ? runTasks.map((t) => renderTaskRow(t, dispatches)).join('')
                : '<div class="empty-state">No tasks in this run yet.</div>'}
            </div>
          </div>
        `;
      });

      if (orphanTasks.length > 0) {
        runCards.push(`
          <div class="card orch-run-card">
            <div class="orch-run-head">
              <div class="orch-run-title-row">
                <span class="orch-run-name">Tasks</span>
                <span class="orch-badge badge-muted">${orphanTasks.length}</span>
              </div>
            </div>
            <div class="orch-task-list">
              ${orphanTasks.map((t) => renderTaskRow(t, dispatches)).join('')}
            </div>
          </div>
        `);
      }

      runsEl.innerHTML = runCards.join('');
    }

    const msgsEl = $('orch-messages');
    if (messages.length === 0) {
      msgsEl.innerHTML = '<div class="empty-state">No A2A messages yet.</div>';
    } else {
      const ordered = [...messages].sort((a, b) => Number(a.id || 0) - Number(b.id || 0));
      msgsEl.innerHTML = ordered
        .map((m) => {
          const kind = String(m.kind || 'ask').toLowerCase();
          const msgId = String(m.id ?? '');
          const taskId = m.task_id ? String(m.task_id) : '';
          const runId = String(m.run_id || '');
          const opts = Array.isArray(m.options) ? m.options : [];
          const canReply = kind === 'ask' && !m.consumed;

          return `
            <div class="card orch-msg-card">
              <div class="orch-msg-head">
                <span class="orch-msg-meta">
                  <span class="orch-badge ${badgeClassForStatus(kind)}">${escapeHtml(kind)}</span>
                  <span class="mono">#${escapeHtml(msgId)}</span>
                  ${taskId ? `<span class="mono">${escapeHtml(taskId)}</span>` : ''}
                  ${m.reply_to != null ? `<span class="mono">↳ #${escapeHtml(m.reply_to)}</span>` : ''}
                </span>
                ${m.created_at ? `<span class="mono">${escapeHtml(m.created_at)}</span>` : ''}
              </div>
              <div class="orch-msg-body">${escapeHtml(m.body || '')}</div>
              ${canReply && opts.length > 0 ? `
                <div class="chip-row">
                  ${opts.map((opt) => `
                    <button
                      class="chip"
                      type="button"
                      data-action="orch-reply-option"
                      data-run-id="${escapeHtml(runId)}"
                      data-task-id="${escapeHtml(taskId)}"
                      data-msg-id="${escapeHtml(msgId)}"
                      data-option="${escapeHtml(opt)}"
                    >${escapeHtml(opt)}</button>
                  `).join('')}
                </div>
              ` : ''}
              ${canReply ? `
                <div class="orch-reply-row">
                  <input
                    class="input input-sm"
                    type="text"
                    placeholder="Reply to #${escapeHtml(msgId)}"
                    data-orch-reply-input="${escapeHtml(msgId)}"
                    data-run-id="${escapeHtml(runId)}"
                    data-task-id="${escapeHtml(taskId)}"
                    autocomplete="off"
                  >
                  <button
                    class="btn btn-primary btn-sm"
                    type="button"
                    data-action="orch-reply-send"
                    data-run-id="${escapeHtml(runId)}"
                    data-task-id="${escapeHtml(taskId)}"
                    data-msg-id="${escapeHtml(msgId)}"
                  >Reply</button>
                </div>
              ` : ''}
            </div>
          `;
        })
        .join('');
    }

    const gatesEl = $('orch-gates');
    if (gates.length === 0) {
      gatesEl.innerHTML = '<div class="empty-state">No decision gates.</div>';
    } else {
      gatesEl.innerHTML = gates
        .map((g) => {
          const gateId = String(g.id || '');
          const resolved = Boolean(g.resolution);
          const opts = Array.isArray(g.options) ? g.options : [];
          return `
            <div class="card orch-gate-card">
              <div class="orch-msg-head">
                <span class="orch-msg-meta">
                  <span class="orch-badge ${resolved ? 'badge-mint' : 'badge-muted'}">${resolved ? 'resolved' : 'open'}</span>
                  <span class="mono">${escapeHtml(gateId)}</span>
                  ${g.task_id ? `<span class="mono">${escapeHtml(g.task_id)}</span>` : ''}
                </span>
                ${g.resolved_at ? `<span class="mono">${escapeHtml(g.resolved_at)}</span>` : ''}
              </div>
              <div class="orch-msg-body">${escapeHtml(g.question || '')}</div>
              ${resolved ? `
                <div class="orch-dispatch-meta mono">Resolution: ${escapeHtml(g.resolution)}</div>
              ` : `
                <div class="chip-row">
                  ${opts.map((opt) => `
                    <button
                      class="btn btn-sm"
                      type="button"
                      data-action="orch-gate-resolve"
                      data-gate-id="${escapeHtml(gateId)}"
                      data-option="${escapeHtml(opt)}"
                    >${escapeHtml(opt)}</button>
                  `).join('')}
                </div>
              `}
            </div>
          `;
        })
        .join('');
    }
  }

  async function sendOrchReply(runId, taskId, replyToId, body) {
    const trimmed = String(body || '').trim();
    if (!trimmed) return;
    try {
      await apiFetch('/api/orch/reply', {
        method: 'POST',
        body: JSON.stringify({
          run_id: runId,
          task_id: taskId || null,
          reply_to: Number(replyToId),
          body: trimmed,
        }),
      });
      showToast(`Replied to #${replyToId}`);
      refreshOrch();
    } catch (err) {
      showToast(`Reply failed: ${err.message}`);
    }
  }

  async function resolveOrchGate(gateId, resolution) {
    try {
      await apiFetch(`/api/orch/gates/${encodeURIComponent(gateId)}/resolve`, {
        method: 'POST',
        body: JSON.stringify({ resolution }),
      });
      showToast(`Gate ${gateId} resolved`);
      refreshOrch();
    } catch (err) {
      showToast(`Gate error: ${err.message}`);
    }
  }

  async function spawnOrchTask(taskId, profile, repo, worktree, accessMode) {
    const cleanProfile = String(profile || '').trim();
    const cleanRepo = String(repo || '').trim();
    if (!cleanProfile) {
      showToast('Select or enter a profile');
      return;
    }
    if (!cleanRepo) {
      showToast('Enter a repository directory');
      return;
    }
    try {
      await apiFetch('/api/orch/spawn', {
        method: 'POST',
        body: JSON.stringify({
          task_id: taskId,
          profile: cleanProfile,
          repo: cleanRepo,
          worktree: Boolean(worktree),
          access_mode: accessMode || 'supervised',
        }),
      });
      showToast(`Spawned ${taskId} on ${cleanProfile}`);
      refreshOrch();
      refreshPanes();
    } catch (err) {
      showApiErrorToast('Spawn failed', err);
    }
  }

  async function fanoutOrchRun(runId, profile, repo, worktree, accessMode) {
    const cleanProfile = String(profile || '').trim();
    const cleanRepo = String(repo || '').trim();
    if (!cleanProfile) {
      showToast('Select or enter a profile');
      return;
    }
    try {
      const res = await apiFetch('/api/orch/fanout', {
        method: 'POST',
        body: JSON.stringify({
          run_id: runId,
          profile: cleanProfile,
          repo: cleanRepo || null,
          worktree: Boolean(worktree),
          access_mode: accessMode || 'supervised',
        }),
      });
      const count = res && Array.isArray(res.spawned) ? res.spawned.length : null;
      showToast(
        count != null
          ? `Fan-out spawned ${count} task${count === 1 ? '' : 's'} for ${runId} (cap: default 4, max 8)`
          : `Fan-out started for ${runId} (cap: default 4, max 8)`
      );
      refreshOrch();
      refreshPanes();
    } catch (err) {
      showApiErrorToast('Fan-out failed', err);
    }
  }

  async function stopOrchWorker(dispatchId) {
    if (!dispatchId) return;
    try {
      await apiFetch(`/api/orch/workers/${encodeURIComponent(dispatchId)}/stop`, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      showToast(`Stopped worker ${dispatchId}`);
      refreshOrch();
      refreshPanes();
    } catch (err) {
      showToast(`Stop failed: ${err.message}`);
    }
  }

  function stripGitDiffPath(rawPath) {
    let p = String(rawPath || '').trim();
    if ((p.startsWith('"') && p.endsWith('"')) || (p.startsWith("'") && p.endsWith("'"))) {
      p = p.slice(1, -1);
    }
    if (p.startsWith('a/') || p.startsWith('b/')) {
      return p.slice(2);
    }
    return p;
  }

  function renderColoredDiff(diffText) {
    const raw = String(diffText || '');
    if (!raw.trim()) {
      return '<div class="diff-line diff-ctx">No diff changes in worktree.</div>';
    }

    const lines = raw.replace(/\r\n/g, '\n').split('\n');
    let inHunk = false;
    let oldRem = 0;
    let newRem = 0;
    let newLine = 0;
    let currentFile = '';
    let pendingOldFile = '';

    return lines
      .map((line) => {
        const escaped = escapeHtml(line);
        if (line.startsWith('diff --git ')) {
          inHunk = false;
          oldRem = 0;
          newRem = 0;
          currentFile = '';
          pendingOldFile = '';
          const m = line.match(
            /^diff --git (?:"(a\/(?:[^"\\]|\\.)+)"|(a\/.+?)|"((?:[^"\\]|\\.)+)"|(\S+)) (?:"(b\/(?:[^"\\]|\\.)+)"|(b\/.+)|"((?:[^"\\]|\\.)+)"|(\S+))$/
          );
          if (m) {
            const oldRaw = m[1] || m[2] || m[3] || m[4] || '';
            const newRaw = m[5] || m[6] || m[7] || m[8] || '';
            const candidate = (newRaw && newRaw !== '/dev/null') ? newRaw : oldRaw;
            currentFile = stripGitDiffPath(candidate);
          }
          return `<div class="diff-line diff-file">${escaped}</div>`;
        }

        if (line.startsWith('@@')) {
          const m = line.match(/^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/);
          if (m) {
            oldRem = m[2] !== undefined ? Number(m[2]) : 1;
            newLine = Number(m[3]);
            newRem = m[4] !== undefined ? Number(m[4]) : 1;
            inHunk = true;
          } else {
            inHunk = true;
            oldRem = 0;
            newRem = 0;
          }
          return `<div class="diff-line diff-hunk">${escaped}</div>`;
        }

        if (!inHunk && (line.startsWith('--- ') || line.startsWith('+++ '))) {
          if (line.startsWith('--- ')) {
            currentFile = '';
            pendingOldFile = '';
            const p = line.slice(4).split('\t')[0].trim();
            if (p && p !== '/dev/null') {
              pendingOldFile = stripGitDiffPath(p);
            }
          } else {
            const p = line.slice(4).split('\t')[0].trim();
            if (p && p !== '/dev/null') {
              currentFile = stripGitDiffPath(p);
            } else {
              currentFile = pendingOldFile;
            }
          }
          return `<div class="diff-line diff-hunk">${escaped}</div>`;
        }

        if (inHunk) {
          if (line.startsWith('+')) {
            const lineNum = newLine;
            newLine += 1;
            newRem = Math.max(0, newRem - 1);
            if (oldRem === 0 && newRem === 0) inHunk = false;
            return `<div class="diff-line diff-add diff-selectable" data-diff-line="1" data-file="${escapeHtml(currentFile)}" data-line="${escapeHtml(lineNum)}" role="button" tabindex="0">${escaped}</div>`;
          }
          if (line.startsWith('-')) {
            oldRem = Math.max(0, oldRem - 1);
            if (oldRem === 0 && newRem === 0) inHunk = false;
            return `<div class="diff-line diff-del diff-selectable" data-diff-line="1" data-file="${escapeHtml(currentFile)}" data-line="" role="button" tabindex="0">${escaped}</div>`;
          }
          if (line.startsWith('\\')) {
            return `<div class="diff-line diff-ctx">${escaped}</div>`;
          }
          const lineNum = newLine;
          newLine += 1;
          oldRem = Math.max(0, oldRem - 1);
          newRem = Math.max(0, newRem - 1);
          if (oldRem === 0 && newRem === 0) inHunk = false;
          return `<div class="diff-line diff-ctx diff-selectable" data-diff-line="1" data-file="${escapeHtml(currentFile)}" data-line="${escapeHtml(lineNum)}" role="button" tabindex="0">${escaped}</div>`;
        }

        return `<div class="diff-line diff-ctx">${escaped}</div>`;
      })
      .join('');
  }

  function selectDiffLine(lineEl) {
    if (!lineEl) return;
    $('diff-view').querySelectorAll('.diff-line.is-selected').forEach((el) => {
      el.classList.remove('is-selected');
    });
    lineEl.classList.add('is-selected');
    const filePath = lineEl.dataset.file || '';
    const lineNum = lineEl.dataset.line || '';
    $('diff-comment-file').value = filePath;
    $('diff-comment-line').value = lineNum;
  }

  async function openDiffModal(dispatchId) {
    if (!dispatchId) return;
    state.diffDispatchId = String(dispatchId);
    $('diff-dispatch-label').textContent = `dispatch: ${dispatchId}`;
    $('diff-status').textContent = '';
    $('diff-truncation-note').hidden = true;
    $('diff-comment-file').value = '';
    $('diff-comment-line').value = '';
    $('diff-comment-body').value = '';
    $('diff-view').textContent = 'Loading diff…';
    $('diff-modal').classList.add('open');
    pushModal('diff-modal');

    try {
      const data = await apiFetch(`/api/orch/diff/${encodeURIComponent(dispatchId)}`);
      if (state.diffDispatchId !== String(dispatchId)) return;
      $('diff-status').textContent = (data && data.status_short) ? String(data.status_short).trim() : '';
      $('diff-truncation-note').hidden = !(data && data.truncated);
      $('diff-view').innerHTML = renderColoredDiff(data && data.diff);
    } catch (err) {
      if (state.diffDispatchId !== String(dispatchId)) return;
      $('diff-view').textContent = `Unable to load diff: ${err.message}`;
    }
  }

  function closeDiffModal() {
    $('diff-modal').classList.remove('open');
    removeModal('diff-modal');
    state.diffDispatchId = null;
  }

  function syncReviewLoopTaskCount() {
    const roundsEl = $('review-loop-rounds');
    const badgeEl = $('review-loop-task-count');
    if (!roundsEl || !badgeEl) return;
    const rounds = Math.max(1, Math.min(3, Number(roundsEl.value) || 1));
    const taskCount = rounds * 2 + 1;
    badgeEl.textContent = `${taskCount} tasks`;
  }

  function openReviewLoopModal(runId, runName) {
    if (!runId) return;
    $('review-loop-run-id').value = String(runId);
    $('review-loop-run-label').textContent =
      runName && runName !== runId ? `${runName} (${runId})` : `run: ${runId}`;
    syncReviewLoopTaskCount();
    $('review-loop-modal').classList.add('open');
    pushModal('review-loop-modal');
    $('review-loop-name').focus();
  }

  function closeReviewLoopModal() {
    $('review-loop-modal').classList.remove('open');
    removeModal('review-loop-modal');
  }

  async function submitReviewLoop(ev) {
    ev.preventDefault();
    const runId = $('review-loop-run-id').value.trim();
    const name = $('review-loop-name').value.trim();
    const spec = $('review-loop-spec').value.trim();
    const rounds = Math.max(1, Math.min(3, Number($('review-loop-rounds').value) || 1));
    if (!runId || !name || !spec) return;
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,54}$/.test(name)) {
      showToast('Name must be 1–55 ASCII chars: letters, digits, ., _, or - (start with letter/digit).', 3200, true);
      $('review-loop-name').focus();
      return;
    }

    try {
      const res = await apiFetch('/api/orch/review-loop', {
        method: 'POST',
        body: JSON.stringify({ run_id: runId, name, spec, rounds }),
      });
      closeReviewLoopModal();
      $('review-loop-name').value = '';
      $('review-loop-spec').value = '';
      $('review-loop-rounds').value = '1';
      syncReviewLoopTaskCount();
      const totalTasks = res && Array.isArray(res.tasks) ? res.tasks.length : rounds * 2 + 1;
      showToast(`Created review loop "${(res && res.name) || name}" (${totalTasks} tasks)`);
      refreshOrch();
    } catch (err) {
      showApiErrorToast('Review loop failed', err);
    }
  }

  async function submitDiffComment(ev) {
    ev.preventDefault();
    if (!state.diffDispatchId) return;
    const filePath = $('diff-comment-file').value.trim();
    const lineRaw = $('diff-comment-line').value.trim();
    const lineNum = lineRaw ? Number(lineRaw) : null;
    const severity = $('diff-comment-severity').value || 'minor';
    const body = $('diff-comment-body').value.trim();
    const sendToPane = Boolean($('diff-comment-send').checked);
    if (!filePath || !body) return;

    try {
      const res = await apiFetch('/api/orch/comment', {
        method: 'POST',
        body: JSON.stringify({
          dispatch_id: state.diffDispatchId,
          file_path: filePath,
          line_num: Number.isFinite(lineNum) && lineNum > 0 ? lineNum : null,
          severity,
          body,
          send_to_pane: sendToPane,
        }),
      });
      $('diff-comment-body').value = '';
      if (res && res.delivered === true) {
        showToast('Comment saved and sent to pane');
      } else if (res && res.delivered === false) {
        showToast('Comment saved (pane not notified)');
      } else {
        showToast('Comment saved');
      }
      refreshOrch();
    } catch (err) {
      showToast(`Comment failed: ${err.message}`);
    }
  }

  function renderBots() {
    const listEl = $('bots-list');
    const runsEl = $('bots-runs');
    const bots = Array.isArray(state.bots.bots) ? state.bots.bots : [];
    const runs = Array.isArray(state.bots.runs) ? state.bots.runs : [];

    $('bots-count').textContent = `${bots.length} ${bots.length === 1 ? 'bot' : 'bots'}`;

    if (bots.length === 0) {
      listEl.innerHTML = '<div class="empty-state">No bots configured under ~/.t0/bots/. Run <code>t0 bot init &lt;name&gt;</code>.</div>';
    } else {
      listEl.innerHTML = bots
        .map((bot) => {
          const name = String(bot.name || '');
          const enabled = Boolean(bot.enabled);
          const sched = bot.schedule ? String(bot.schedule) : 'manual';
          const nextRun = bot.next_run ? String(bot.next_run) : '';
          return `
            <div class="card bot-card">
              <div class="bot-head">
                <span class="bot-name">${escapeHtml(name)}</span>
                <span class="orch-msg-meta">
                  <span class="orch-badge ${enabled ? 'badge-mint' : 'badge-muted'}">${enabled ? 'enabled' : 'disabled'}</span>
                  <button class="btn btn-primary btn-sm" type="button" data-action="bot-run" data-bot-name="${escapeHtml(name)}">Run</button>
                </span>
              </div>
              <div class="bot-meta mono">
                <span>profile: ${escapeHtml(bot.profile || '-')}</span>
                <span>schedule: ${escapeHtml(sched)}</span>
                ${nextRun ? `<span>next: ${escapeHtml(nextRun)}</span>` : ''}
              </div>
            </div>
          `;
        })
        .join('');
    }

    if (runs.length === 0) {
      runsEl.innerHTML = '<div class="empty-state">No bot runs yet.</div>';
    } else {
      runsEl.innerHTML = runs
        .map((run) => {
          const status = String(run.status || 'unknown');
          const paneId = run.pane_id ? String(run.pane_id) : '';
          const startedLabel = run.started_at != null ? formatEpoch(run.started_at) : '';
          return `
            <div class="card orch-msg-card">
              <div class="orch-msg-head">
                <span class="orch-msg-meta">
                  <span class="orch-badge ${badgeClassForStatus(status)}">${escapeHtml(status)}</span>
                  <strong>${escapeHtml(run.bot_name || '')}</strong>
                  <span class="mono">${escapeHtml(run.trigger || '')}</span>
                  ${paneId ? `<span class="mono">#${escapeHtml(paneId)}</span>` : ''}
                </span>
                ${startedLabel ? `<span class="mono">${escapeHtml(startedLabel)}</span>` : ''}
              </div>
              ${run.summary ? `<div class="orch-msg-body">${escapeHtml(run.summary)}</div>` : ''}
            </div>
          `;
        })
        .join('');
    }
  }

  async function refreshBots() {
    if (!state.token) return;
    try {
      const data = await apiFetch('/api/bots');
      state.bots = {
        bots: Array.isArray(data && data.bots) ? data.bots : [],
        runs: Array.isArray(data && data.runs) ? data.runs : [],
      };
      renderBots();
    } catch (err) {
      if (err.message !== 'Unauthorized') {
        $('bots-list').innerHTML = `<div class="empty-state">${escapeHtml(err.message)}</div>`;
      }
    }
  }

  async function runBot(name) {
    if (!name) return;
    try {
      await apiFetch(`/api/bots/${encodeURIComponent(name)}/run`, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      showToast(`Triggered bot ${name}`);
      refreshBots();
      refreshPanes();
    } catch (err) {
      showApiErrorToast('Bot run failed', err);
    }
  }

  async function refreshTerm() {
    const screen = $('term-screen');
    const notice = $('term-notice');
    if (!state.token || !state.selectedPaneId) {
      notice.hidden = true;
      screen.textContent = 'Select a pane.';
      return;
    }

    try {
      const data = await apiFetch(`/api/panes/${encodeURIComponent(state.selectedPaneId)}/text?lines=120`);
      if (data && data.supported === false) {
        notice.hidden = false;
        $('term-notice-msg').textContent =
          data.notice || 'This terminal cannot read or send pane text.';
        screen.textContent = '';
        return;
      }
      notice.hidden = true;
      screen.textContent = (data && typeof data.text === 'string') ? data.text : '';
      if (state.termAutoScroll) {
        screen.scrollTop = screen.scrollHeight;
      }
    } catch (err) {
      if (err.message === 'Unauthorized') return;
      const msg = String(err.message || '');
      if (msg.toLowerCase().includes('unsupported') || msg.toLowerCase().includes('not supported') || err.status === 501) {
        notice.hidden = false;
        $('term-notice-msg').textContent = 'This terminal cannot read or send pane text.';
      } else {
        notice.hidden = true;
        screen.textContent = `Unable to read pane: ${msg}`;
      }
    }
  }

  async function sendSoftKey(seq, label) {
    if (!state.selectedPaneId) return;
    try {
      await apiFetch(`/api/panes/${encodeURIComponent(state.selectedPaneId)}/send`, {
        method: 'POST',
        body: JSON.stringify({ text: seq }),
      });
      showToast(`Sent ${label}`);
      setTimeout(refreshTerm, 250);
    } catch (err) {
      showToast(`Send failed: ${err.message}`);
    }
  }

  function formatRatioPct(ratio) {
    if (ratio == null) return '—';
    const n = Number(ratio);
    if (!Number.isFinite(n)) return '—';
    return `${(n * 100).toFixed(1)}%`;
  }

  function renderSparklineSvg(days, dailyTokens) {
    const values = Array.isArray(dailyTokens) ? dailyTokens : [];
    const labels = Array.isArray(days) ? days : [];
    const count = values.length;
    if (count === 0) {
      return '<div class="empty-state">No 14-day history yet.</div>';
    }
    const svgWidth = 280;
    const svgHeight = 56;
    const padX = 2;
    const padY = 4;
    const gap = 4;
    const barWidth = Math.max(4, (svgWidth - padX * 2 - gap * Math.max(0, count - 1)) / count);
    const maxVal = values.reduce((acc, v) => Math.max(acc, Number(v) || 0), 0);

    const rects = values
      .map((rawVal, idx) => {
        const val = Math.max(0, Number(rawVal) || 0);
        const dayLabel = labels[idx] ? String(labels[idx]) : `Day ${idx + 1}`;
        const barH = maxVal > 0 && val > 0
          ? Math.max(3, Math.round((val / maxVal) * (svgHeight - padY * 2)))
          : 2;
        const x = (padX + idx * (barWidth + gap)).toFixed(1);
        const y = (svgHeight - padY - barH).toFixed(1);
        const cls = val === 0
          ? 'spark-bar-zero'
          : (idx === count - 1 ? 'spark-bar-today' : 'spark-bar');
        return `<rect class="${cls}" x="${x}" y="${y}" width="${barWidth.toFixed(1)}" height="${barH}" rx="2"><title>${escapeHtml(dayLabel)}: ${escapeHtml(val.toLocaleString())} fresh tokens</title></rect>`;
      })
      .join('');

    const firstDay = labels[0] ? String(labels[0]) : '';
    const lastDay = labels[labels.length - 1] ? String(labels[labels.length - 1]) : '';
    return `
      <div class="sparkline-wrap">
        <svg class="usage-sparkline" viewBox="0 0 ${svgWidth} ${svgHeight}" role="img" aria-label="14-day fresh token sparkline">
          ${rects}
        </svg>
        ${firstDay || lastDay ? `
          <div class="sparkline-dates mono">
            <span>${escapeHtml(firstDay)}</span>
            <span>${escapeHtml(lastDay)}</span>
          </div>
        ` : ''}
      </div>
    `;
  }

  function renderUsageAnalytics(analytics) {
    const container = $('usage-analytics');
    const asOfEl = $('usage-analytics-asof');
    if (!container) return;

    if (!analytics || typeof analytics !== 'object') {
      if (asOfEl) asOfEl.textContent = '14d · fresh I+O+W';
      container.innerHTML = '<div class="empty-state">Analytics unavailable.</div>';
      return;
    }

    if (asOfEl) {
      asOfEl.textContent = analytics.as_of_utc
        ? `as of ${String(analytics.as_of_utc)}`
        : '14d · fresh I+O+W';
    }

    const todayTokens = Number(analytics.today_tokens || 0);
    const cacheRatio = formatRatioPct(analytics.cache_hit_ratio);
    const sparkHtml = renderSparklineSvg(analytics.days, analytics.daily_tokens);
    const profiles = Array.isArray(analytics.profiles) ? analytics.profiles : [];

    const profilesHtml = profiles.length === 0
      ? ''
      : `
        <div class="analytics-profiles">
          ${profiles.map((p) => {
            const profileName = String(p.profile || 'profile');
            const billingMode = String(p.billing_mode || 'auto');
            const pToday = Number(p.today_tokens || 0);
            const budget = p.daily_token_budget != null ? Number(p.daily_token_budget) : null;
            const hasBudget = budget != null && Number.isFinite(budget) && budget > 0;
            const rawPct = p.budget_used_pct != null
              ? Number(p.budget_used_pct)
              : (hasBudget ? (pToday / budget) * 100 : 0);
            const pct = Number.isFinite(rawPct) ? Math.max(0, rawPct) : 0;
            const clampedPct = Math.min(100, pct);
            const decision = p.guardrail && p.guardrail.decision
              ? String(p.guardrail.decision).toLowerCase()
              : 'allow';
            const reason = p.guardrail && p.guardrail.reason
              ? String(p.guardrail.reason)
              : '';
            const level = decision === 'pause' || (hasBudget && pct >= 95)
              ? 'pause'
              : (decision === 'warn' || (hasBudget && pct >= 80) ? 'warn' : 'ok');

            const guardrailBadge = decision === 'pause'
              ? `<span class="orch-badge badge-coral" title="${escapeHtml(reason)}">pause</span>`
              : decision === 'warn'
                ? `<span class="orch-badge badge-warn" title="${escapeHtml(reason)}">warn</span>`
                : '';

            return `
              <div class="analytics-profile-item">
                <div class="analytics-profile-head">
                  <span class="quota-name">${escapeHtml(profileName)}</span>
                  <span class="analytics-profile-meta">
                    <span class="orch-badge badge-muted">${escapeHtml(billingMode)}</span>
                    ${guardrailBadge}
                  </span>
                </div>
                ${hasBudget ? `
                  <div class="analytics-budget-sub mono tabular">
                    <span>${escapeHtml(pToday.toLocaleString())} / ${escapeHtml(budget.toLocaleString())}</span>
                    <span>${escapeHtml(pct.toFixed(1))}%</span>
                  </div>
                  <progress class="quota-track ${escapeHtml(level)}" max="100" value="${escapeHtml(clampedPct.toFixed(1))}"></progress>
                ` : `
                  <div class="analytics-budget-sub mono tabular">
                    <span>Today: ${escapeHtml(pToday.toLocaleString())} fresh</span>
                    <span>Cache: ${escapeHtml(formatRatioPct(p.cache_hit_ratio))}</span>
                  </div>
                `}
                ${(decision === 'warn' || decision === 'pause') && reason ? `
                  <div class="count-label">${escapeHtml(reason)}</div>
                ` : ''}
              </div>
            `;
          }).join('')}
        </div>
      `;

    container.innerHTML = `
      <div class="analytics-summary">
        <div class="analytics-metric">
          <span class="analytics-label">Today's fresh tokens</span>
          <span class="analytics-value mono tabular">${escapeHtml(todayTokens.toLocaleString())}</span>
        </div>
        <div class="analytics-metric">
          <span class="analytics-label">Cache Hit Ratio</span>
          <span class="analytics-value mono tabular">${escapeHtml(cacheRatio)}</span>
        </div>
      </div>
      ${sparkHtml}
      ${profilesHtml}
    `;
  }

  async function refreshUsage() {
    const analyticsEl = $('usage-analytics');
    const quotasEl = $('usage-quotas');
    const tableBody = $('usage-daily-body');
    if (!state.token) return;

    try {
      const data = await apiFetch('/api/usage');
      renderUsageAnalytics(data && data.analytics);
      const profiles = Array.isArray(data.profiles) ? data.profiles : [];
      const daily = Array.isArray(data.daily) ? data.daily : [];

      if (profiles.length === 0) {
        quotasEl.innerHTML = '<div class="empty-state">No quota readings recorded yet.</div>';
      } else {
        quotasEl.innerHTML = profiles
          .map((p) => {
            const raw = p.used_percent ?? p.percent_used ?? p.used_pct;
            const value = raw == null ? NaN : Number(raw);
            const known = Number.isFinite(value);
            const pct = known ? Math.max(0, Math.min(100, value)) : 0;
            const rawGuardrail = p.guardrail == null ? '' : String(p.guardrail).trim().toLowerCase();
            const level = !known
              ? 'unknown'
              : (rawGuardrail === 'ok' || rawGuardrail === 'warn' || rawGuardrail === 'pause'
                  ? rawGuardrail
                  : (pct >= 95 ? 'pause' : pct >= 80 ? 'warn' : 'ok'));
            const win = p.window_name ?? p.window ?? '';
            const staleTag = p.stale ? ' · stale' : '';
            const statLabel = known
              ? `${pct.toFixed(0)}%${win ? ` · ${win}` : ''}${level === 'pause' ? ' · pause (>=95%)' : level === 'warn' ? ' · warn (>=80%)' : ''}${staleTag}`
              : 'Unavailable';
            return `
              <div class="quota-item">
                <div class="quota-head">
                  <span class="quota-name">${escapeHtml(p.profile || p.name || 'profile')}</span>
                  <span class="quota-stat mono ${escapeHtml(level)}">${escapeHtml(statLabel)}</span>
                </div>
                <progress class="quota-track ${escapeHtml(level)}" max="100" value="${pct.toFixed(1)}"></progress>
              </div>
            `;
          })
          .join('');
      }

      if (daily.length === 0) {
        tableBody.innerHTML = '<tr><td colspan="4" class="table-empty">No daily usage yet.</td></tr>';
      } else {
        tableBody.innerHTML = daily
          .map((row) => `
            <tr>
              <td class="mono tabular">${escapeHtml(row.day || row.date || '-')}</td>
              <td>${escapeHtml(row.profile || 'all')}</td>
              <td class="num tabular">${Number(row.input_tokens || 0).toLocaleString()}</td>
              <td class="num tabular">${Number(row.output_tokens || 0).toLocaleString()}</td>
            </tr>
          `)
          .join('');
      }
    } catch (err) {
      if (err.message !== 'Unauthorized') {
        if (analyticsEl) {
          analyticsEl.innerHTML = `<div class="empty-state">${escapeHtml(err.message)}</div>`;
        }
        quotasEl.innerHTML = `<div class="empty-state">${escapeHtml(err.message)}</div>`;
      }
    }
  }

  function renderSpawnProfileChips() {
    const wrap = $('spawn-profiles-wrap');
    const chipsEl = $('spawn-profile-chips');
    const noteEl = $('spawn-profiles-note');
    const submitBtn = $('btn-spawn-submit');

    if (state.profilesLoaded && state.profiles.length === 0) {
      wrap.hidden = true;
      chipsEl.innerHTML = '';
      if (noteEl) {
        noteEl.textContent = 'No profiles configured. Run t0 init.';
        noteEl.hidden = false;
      }
      if (submitBtn) submitBtn.disabled = true;
      return;
    }

    if (submitBtn) submitBtn.disabled = false;

    if (!state.profiles.length) {
      wrap.hidden = true;
      chipsEl.innerHTML = '';
      if (noteEl) {
        if (state.profilesError) {
          noteEl.textContent = 'Could not load profiles from daemon. Enter a configured profile name manually.';
          noteEl.hidden = false;
        } else {
          noteEl.hidden = true;
          noteEl.textContent = '';
        }
      }
      return;
    }

    if (noteEl) {
      noteEl.hidden = true;
      noteEl.textContent = '';
    }
    const current = $('spawn-profile').value.trim().toLowerCase();
    wrap.hidden = false;
    chipsEl.innerHTML = state.profiles
      .map((p) => {
        const active = current === String(p.name || '').toLowerCase() ? ' active' : '';
        return `<button class="chip${active}" type="button" data-action="pick-profile" data-profile="${escapeHtml(p.name)}">${escapeHtml(p.name)}</button>`;
      })
      .join('');
  }

  function syncSpawnAccessCaution() {
    const accessEl = $('spawn-access');
    const cautionEl = $('spawn-access-caution');
    if (accessEl && cautionEl) {
      cautionEl.hidden = accessEl.value !== 'full_access';
    }
  }

  async function openSpawnModal(presetWorkdir) {
    if (typeof presetWorkdir === 'string' && presetWorkdir.trim().length > 0) {
      $('spawn-workdir').value = presetWorkdir.trim();
    }
    syncSpawnAccessCaution();
    $('spawn-modal').classList.add('open');
    pushModal('spawn-modal');
    renderSpawnProfileChips();
    await loadProfiles();
    if (!$('spawn-workdir').value.trim() && state.defaultWorkdir) {
      $('spawn-workdir').value = state.defaultWorkdir;
    }
    $('spawn-profile').focus();
  }

  function closeSpawnModal() {
    $('spawn-modal').classList.remove('open');
    removeModal('spawn-modal');
  }

  function openGuideModal() {
    $('guide-modal').classList.add('open');
    pushModal('guide-modal');
  }

  function closeGuideModal() {
    $('guide-modal').classList.remove('open');
    removeModal('guide-modal');
  }

  async function submitSpawn(ev) {
    ev.preventDefault();
    if (state.profilesLoaded && state.profiles.length === 0) return;
    const profile = $('spawn-profile').value.trim();
    const workdir = $('spawn-workdir').value.trim() || null;
    const prompt = $('spawn-prompt').value.trim() || null;
    const accessMode = $('spawn-access').value || 'supervised';
    const model = $('spawn-model').value.trim() || null;
    if (!profile) return;

    try {
      const res = await apiFetch('/api/spawn', {
        method: 'POST',
        body: JSON.stringify({ profile, workdir, prompt, access_mode: accessMode, model }),
      });
      closeSpawnModal();
      $('spawn-prompt').value = '';
      $('spawn-model').value = '';
      $('spawn-access').value = 'supervised';
      syncSpawnAccessCaution();
      showToast(`Started ${profile}`);
      if (res && res.pane_id) {
        state.selectedPaneId = String(res.pane_id);
        state.initialPanePending = false;
        state.displayedChatPaneId = null;
        updateApprovalButtons();
      }
      refreshPanes();
    } catch (err) {
      showApiErrorToast(`Could not start ${profile}`, err);
    }
  }

  function openAuthModal(note) {
    if (note) $('auth-note').textContent = note;
    $('auth-modal').classList.add('open');
    pushModal('auth-modal');
    $('auth-token-input').focus();
  }

  function closeAuthModal() {
    $('auth-modal').classList.remove('open');
    removeModal('auth-modal');
  }

  function submitAuth(ev) {
    ev.preventDefault();
    const val = $('auth-token-input').value.trim();
    if (!val) return;
    localStorage.setItem(TOKEN_KEY, val);
    state.token = val;
    $('auth-token-input').value = '';
    closeAuthModal();
    connectWs();
    refreshPanes();
    loadProfiles();
  }

  function bindEvents() {
    document.querySelectorAll('.tab-btn').forEach((btn) => {
      btn.addEventListener('click', () => switchTab(btn.dataset.tab));
    });

    $('btn-guide-open').addEventListener('click', openGuideModal);
    $('btn-guide-close').addEventListener('click', closeGuideModal);
    $('guide-modal').addEventListener('click', (ev) => {
      if (ev.target === $('guide-modal')) closeGuideModal();
    });

    $('btn-spawn-open').addEventListener('click', () => openSpawnModal(''));
    $('btn-spawn-cancel').addEventListener('click', closeSpawnModal);
    $('spawn-modal').addEventListener('click', (ev) => {
      if (ev.target === $('spawn-modal')) closeSpawnModal();
    });

    $('spawn-profile-chips').addEventListener('click', (ev) => {
      const btn = ev.target.closest('button[data-action="pick-profile"]');
      if (!btn) return;
      $('spawn-profile').value = btn.dataset.profile || '';
      renderSpawnProfileChips();
    });
    $('spawn-profile').addEventListener('input', renderSpawnProfileChips);
    $('spawn-access').addEventListener('change', syncSpawnAccessCaution);

    $('spawn-form').addEventListener('submit', submitSpawn);
    $('auth-form').addEventListener('submit', submitAuth);

    $('btn-diff-close').addEventListener('click', closeDiffModal);
    $('diff-modal').addEventListener('click', (ev) => {
      if (ev.target === $('diff-modal')) closeDiffModal();
    });
    $('diff-view').addEventListener('click', (ev) => {
      const lineEl = ev.target.closest('.diff-line[data-diff-line="1"]');
      if (lineEl) selectDiffLine(lineEl);
    });
    $('diff-view').addEventListener('keydown', (ev) => {
      if (ev.key !== 'Enter' && ev.key !== ' ') return;
      const lineEl = ev.target.closest('.diff-line[data-diff-line="1"]');
      if (!lineEl) return;
      ev.preventDefault();
      selectDiffLine(lineEl);
    });
    $('diff-comment-form').addEventListener('submit', submitDiffComment);

    $('btn-review-loop-close').addEventListener('click', closeReviewLoopModal);
    $('btn-review-loop-cancel').addEventListener('click', closeReviewLoopModal);
    $('review-loop-modal').addEventListener('click', (ev) => {
      if (ev.target === $('review-loop-modal')) closeReviewLoopModal();
    });
    $('review-loop-rounds').addEventListener('change', syncReviewLoopTaskCount);
    $('review-loop-form').addEventListener('submit', submitReviewLoop);

    $('btn-bots-refresh').addEventListener('click', refreshBots);
    $('panel-bots').addEventListener('click', (ev) => {
      const btn = ev.target.closest('button[data-action="bot-run"]');
      if (!btn) return;
      runBot(btn.dataset.botName);
    });

    $('btn-launch-project').addEventListener('click', (ev) => {
      openSpawnModal(ev.currentTarget.dataset.cwd || '');
    });

    $('agents-project-filters').addEventListener('click', (ev) => {
      const pill = ev.target.closest('button[data-project]');
      if (!pill) return;
      state.selectedProject = pill.dataset.project || ALL_PROJECTS;
      renderAgents();
    });

    $('agents-list').addEventListener('click', (ev) => {
      const btn = ev.target.closest('button[data-action]');
      if (btn) {
        ev.stopPropagation();
        const action = btn.dataset.action;
        if (action === 'launch-project') {
          openSpawnModal(btn.dataset.cwd || '');
          return;
        }
        const paneId = btn.dataset.paneId;
        if (action === 'quick-approve') {
          approvePane(paneId, true);
          return;
        }
        if (String(state.selectedPaneId || '') !== String(paneId || '')) {
          state.displayedChatPaneId = null;
        }
        state.selectedPaneId = paneId;
        state.initialPanePending = false;
        syncPaneSelectors();
        if (action === 'chat') {
          switchTab('chat');
        } else if (action === 'term') {
          switchTab('term');
        }
        return;
      }

      const row = ev.target.closest('.agent-row');
      if (row) {
        const paneId = row.dataset.paneId;
        if (String(state.selectedPaneId || '') !== String(paneId || '')) {
          state.displayedChatPaneId = null;
        }
        state.selectedPaneId = paneId;
        state.initialPanePending = false;
        syncPaneSelectors();
        switchTab('chat');
      }
    });

    $('btn-orch-refresh').addEventListener('click', refreshOrch);

    $('panel-orch').addEventListener('click', (ev) => {
      const btn = ev.target.closest('button[data-action]');
      if (!btn) return;
      const action = btn.dataset.action;
      if (action === 'orch-retry') {
        refreshOrch();
      } else if (action === 'orch-chat') {
        const paneId = btn.dataset.paneId;
        if (String(state.selectedPaneId || '') !== String(paneId || '')) {
          state.displayedChatPaneId = null;
        }
        state.selectedPaneId = paneId;
        state.initialPanePending = false;
        syncPaneSelectors();
        switchTab('chat');
      } else if (action === 'orch-term') {
        const paneId = btn.dataset.paneId;
        if (String(state.selectedPaneId || '') !== String(paneId || '')) {
          state.displayedChatPaneId = null;
        }
        state.selectedPaneId = paneId;
        state.initialPanePending = false;
        syncPaneSelectors();
        switchTab('term');
      } else if (action === 'orch-spawn') {
        const taskId = btn.dataset.taskId;
        const profileEl = document.querySelector(`[data-orch-profile-for="${CSS.escape(taskId)}"]`);
        const accessEl = document.querySelector(`[data-orch-access-for="${CSS.escape(taskId)}"]`);
        const repoEl = document.querySelector(`input[data-orch-repo-for="${CSS.escape(taskId)}"]`);
        const worktreeEl = document.querySelector(`input[data-orch-worktree-for="${CSS.escape(taskId)}"]`);
        const profile = profileEl ? profileEl.value.trim() : '';
        const accessMode = accessEl ? accessEl.value : 'supervised';
        const repo = repoEl ? repoEl.value.trim() : '';
        const worktree = worktreeEl ? Boolean(worktreeEl.checked) : true;
        if (!repo && repoEl) {
          repoEl.focus();
        }
        spawnOrchTask(taskId, profile, repo, worktree, accessMode);
      } else if (action === 'orch-fanout') {
        const runId = btn.dataset.runId;
        const profileEl = document.querySelector(`[data-orch-fanout-profile-for="${CSS.escape(runId)}"]`);
        const accessEl = document.querySelector(`[data-orch-fanout-access-for="${CSS.escape(runId)}"]`);
        const repoEl = document.querySelector(`input[data-orch-fanout-repo-for="${CSS.escape(runId)}"]`);
        const worktreeEl = document.querySelector(`input[data-orch-fanout-worktree-for="${CSS.escape(runId)}"]`);
        const profile = profileEl ? profileEl.value.trim() : '';
        const accessMode = accessEl ? accessEl.value : 'supervised';
        const repo = repoEl ? repoEl.value.trim() : '';
        const worktree = worktreeEl ? Boolean(worktreeEl.checked) : true;
        fanoutOrchRun(runId, profile, repo, worktree, accessMode);
      } else if (action === 'orch-diff') {
        openDiffModal(btn.dataset.dispatchId);
      } else if (action === 'orch-review-loop') {
        openReviewLoopModal(btn.dataset.runId, btn.dataset.runName);
      } else if (action === 'orch-stop') {
        stopOrchWorker(btn.dataset.dispatchId);
      } else if (action === 'orch-reply-option') {
        sendOrchReply(
          btn.dataset.runId,
          btn.dataset.taskId,
          btn.dataset.msgId,
          btn.dataset.option
        );
      } else if (action === 'orch-reply-send') {
        const msgId = btn.dataset.msgId;
        const input = document.querySelector(`input[data-orch-reply-input="${CSS.escape(msgId)}"]`);
        if (input) {
          sendOrchReply(btn.dataset.runId, btn.dataset.taskId, msgId, input.value);
        }
      } else if (action === 'orch-gate-resolve') {
        resolveOrchGate(btn.dataset.gateId, btn.dataset.option);
      }
    });

    $('panel-orch').addEventListener('keydown', (ev) => {
      if (ev.key !== 'Enter') return;
      const input = ev.target.closest('input[data-orch-reply-input]');
      if (!input) return;
      ev.preventDefault();
      sendOrchReply(
        input.dataset.runId,
        input.dataset.taskId,
        input.dataset.orchReplyInput,
        input.value
      );
    });

    $('chat-pane-select').addEventListener('change', (ev) => {
      state.selectedPaneId = ev.target.value || null;
      state.initialPanePending = false;
      state.displayedChatPaneId = null;
      syncPaneSelectors();
      refreshChat();
    });

    $('term-pane-select').addEventListener('change', (ev) => {
      state.selectedPaneId = ev.target.value || null;
      state.initialPanePending = false;
      state.displayedChatPaneId = null;
      syncPaneSelectors();
      refreshTerm();
    });

    $('btn-approve').addEventListener('click', () => approveCurrent(true));
    $('btn-deny').addEventListener('click', () => approveCurrent(false));
    $('btn-chat-send').addEventListener('click', sendChatReply);
    $('chat-reply-input').addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter' && !ev.shiftKey) {
        ev.preventDefault();
        sendChatReply();
      }
    });

    $('btn-term-refresh').addEventListener('click', refreshTerm);
    $('soft-keys').addEventListener('click', (ev) => {
      const btn = ev.target.closest('.soft-key');
      if (!btn) return;
      const map = {
        esc: '\x1b',
        tab: '\t',
        ctrlc: '\x03',
        y: 'y\n',
        n: 'n\n',
        enter: '\n',
      };
      const seq = map[btn.dataset.key];
      if (seq !== undefined) {
        sendSoftKey(seq, btn.textContent.trim());
      }
    });

    document.addEventListener('keydown', (ev) => {
      if (ev.key === 'Escape') {
        closeTopModal();
      }
    });

    if ('serviceWorker' in navigator) {
      navigator.serviceWorker.register('/sw.js').catch(() => {});
      navigator.serviceWorker.addEventListener('message', (ev) => {
        if (ev.data && ev.data.type === 'focus_pane' && ev.data.pane_id) {
          const paneId = String(ev.data.pane_id);
          if (String(state.selectedPaneId || '') !== paneId) {
            state.displayedChatPaneId = null;
          }
          state.selectedPaneId = paneId;
          state.initialPanePending = false;
          syncPaneSelectors();
          switchTab('chat');
        }
      });
    }
    updateApprovalButtons();
  }

  bootstrapAuth();
  bindEvents();
  if (state.token) {
    connectWs();
    refreshPanes();
    loadProfiles();
  }
})();
