(() => {
  'use strict';

  const TOKEN_KEY = 't0_auth_token';

  const state = {
    token: null,
    activeTab: 'agents',
    panes: [],
    selectedPaneId: null,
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
    }

    state.token = localStorage.getItem(TOKEN_KEY);
    if (!state.token) {
      openAuthModal();
    }
  }

  const $ = (id) => document.getElementById(id);

  function showToast(msg) {
    const el = $('toast');
    el.textContent = msg;
    el.classList.add('visible');
    clearTimeout(showToast._t);
    showToast._t = setTimeout(() => el.classList.remove('visible'), 2200);
  }

  function escapeHtml(value) {
    return String(value ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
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
          } else if (msg.type === 'hook') {
            refreshPanes();
            if (state.activeTab === 'chat' && state.selectedPaneId) {
              refreshChat();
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
      b.classList.toggle('active', b.dataset.tab === tab);
    });

    if (state.termTimer) {
      clearInterval(state.termTimer);
      state.termTimer = null;
    }

    if (tab === 'agents') {
      refreshPanes();
    } else if (tab === 'chat') {
      refreshChat();
    } else if (tab === 'term') {
      refreshTerm();
      state.termTimer = setInterval(refreshTerm, 2000);
    } else if (tab === 'usage') {
      refreshUsage();
    } else if (tab === 'bots') {
      refreshBots();
    }
  }

  function applyPanes(panes) {
    state.panes = Array.isArray(panes) ? panes : [];
    if (!state.selectedPaneId && state.panes.length > 0) {
      state.selectedPaneId = String(state.panes[0].pane_id);
    } else if (
      state.selectedPaneId &&
      state.panes.length > 0 &&
      !state.panes.some((p) => String(p.pane_id) === String(state.selectedPaneId))
    ) {
      state.selectedPaneId = String(state.panes[0].pane_id);
    }

    renderAgents();
    syncPaneSelectors();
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

  function renderAgents() {
    const list = $('agents-list');
    const n = state.panes.length;
    $('agents-count').textContent = `${n} ${n === 1 ? 'pane' : 'panes'}`;

    if (n === 0) {
      list.innerHTML = '<div class="empty-state">No panes. Start an agent to open one.</div>';
      return;
    }

    list.innerHTML = state.panes
      .map((pane) => {
        const id = String(pane.pane_id);
        const code = normalizeStatus(pane);
        const title = pane.title || pane.profile || `pane ${id}`;
        const cwd = pane.cwd || '~';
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
              <span class="status-label status-${code}">
                <span class="status-dot"></span>${escapeHtml(statusText(code))}
              </span>
              <span class="agent-cwd mono" title="${escapeHtml(cwd)}">${escapeHtml(cwd)}</span>
            </div>
            <div class="agent-actions">
              <button class="btn" type="button" data-action="chat" data-pane-id="${escapeHtml(id)}">Chat</button>
              <button class="btn" type="button" data-action="term" data-pane-id="${escapeHtml(id)}">Terminal</button>
              ${code === 'APPR' ? `<button class="btn btn-primary" type="button" data-action="quick-approve" data-pane-id="${escapeHtml(id)}">Approve</button>` : ''}
            </div>
          </div>
        `;
      })
      .join('');
  }

  function syncPaneSelectors() {
    const options = state.panes.length
      ? state.panes
          .map((p) => {
            const id = String(p.pane_id);
            const label = `#${id} · ${p.title || p.profile || 'pane'} · ${statusText(normalizeStatus(p))}`;
            const sel = id === String(state.selectedPaneId) ? ' selected' : '';
            return `<option value="${escapeHtml(id)}"${sel}>${escapeHtml(label)}</option>`;
          })
          .join('')
      : '<option value="">No panes</option>';

    $('chat-pane-select').innerHTML = options;
    $('term-pane-select').innerHTML = options;
  }

  async function refreshChat() {
    const stream = $('chat-stream');
    if (!state.token || !state.selectedPaneId) {
      stream.innerHTML = '<div class="empty-state">Select a pane.</div>';
      return;
    }

    try {
      const data = await apiFetch(`/api/chat/${encodeURIComponent(state.selectedPaneId)}`);
      const messages = Array.isArray(data) ? data : (data.messages || []);
      if (messages.length === 0) {
        const note = (data && data.note) || 'No transcript available.';
        stream.innerHTML = `<div class="empty-state">${escapeHtml(note)}</div>`;
        return;
      }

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
    } catch (err) {
      if (err.message !== 'Unauthorized') {
        stream.innerHTML = `<div class="empty-state">${escapeHtml(err.message)}</div>`;
      }
    }
  }

  async function approveCurrent(allow) {
    if (!state.selectedPaneId) return;
    const action = allow ? 'approve' : 'deny';
    try {
      await apiFetch(`/api/panes/${encodeURIComponent(state.selectedPaneId)}/${action}`, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      showToast(allow ? 'Approval sent' : 'Denial sent');
      refreshPanes();
      refreshChat();
    } catch (err) {
      showToast(`Error: ${err.message}`);
    }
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

  async function refreshUsage() {
    const quotasEl = $('usage-quotas');
    const tableBody = $('usage-daily-body');
    if (!state.token) return;

    try {
      const data = await apiFetch('/api/usage');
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
            const level = !known ? 'unknown' : (p.guardrail || (pct >= 95 ? 'pause' : pct >= 80 ? 'warn' : 'ok'));
            const win = p.window_name ?? p.window ?? '';
            const staleTag = p.stale ? ' · stale' : '';
            const statLabel = known
              ? `${pct.toFixed(0)}%${win ? ` · ${win}` : ''}${level === 'pause' ? ' · pause' : level === 'warn' ? ' · warn' : ''}${staleTag}`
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
        quotasEl.innerHTML = `<div class="empty-state">${escapeHtml(err.message)}</div>`;
      }
    }
  }

  async function refreshBots() {
    const botsList = $('bots-list');
    if (!state.token) return;

    try {
      const data = await apiFetch('/api/bots');
      const bots = Array.isArray(data) ? data : (data.bots || []);

      if (bots.length === 0) {
        botsList.innerHTML = '<div class="empty-state">No bots configured in ~/.t0/bots/.</div>';
      } else {
        botsList.innerHTML = bots
          .map((b) => {
            const name = b.name || (b.config && b.config.name) || 'bot';
            const profile = b.profile || (b.config && b.config.profile) || '';
            const sched = b.schedule || (b.config && b.config.schedule) || 'manual';
            const enabled = b.enabled !== false && (!b.config || b.config.enabled !== false);
            return `
              <div class="card bot-row">
                <div class="bot-info">
                  <span class="bot-name">${escapeHtml(name)}</span>
                  <span class="bot-sub mono">${escapeHtml(profile)} · ${escapeHtml(sched)} · ${enabled ? 'enabled' : 'paused'}</span>
                </div>
                <button class="btn" type="button" data-bot-run="${escapeHtml(name)}">Run</button>
              </div>
            `;
          })
          .join('');
      }
    } catch (err) {
      if (err.message !== 'Unauthorized') {
        botsList.innerHTML = `<div class="empty-state">${escapeHtml(err.message)}</div>`;
      }
    }
  }

  async function triggerBot(name) {
    try {
      await apiFetch(`/api/bots/${encodeURIComponent(name)}/run`, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      showToast(`Started ${name}`);
      refreshBots();
    } catch (err) {
      showToast(err.message || `Could not run ${name}`);
    }
  }

  function openSpawnModal() {
    $('spawn-modal').classList.add('open');
    $('spawn-profile').focus();
  }

  function closeSpawnModal() {
    $('spawn-modal').classList.remove('open');
  }

  async function submitSpawn(ev) {
    ev.preventDefault();
    const profile = $('spawn-profile').value.trim();
    const workdir = $('spawn-workdir').value.trim() || null;
    const prompt = $('spawn-prompt').value.trim() || null;
    if (!profile) return;

    try {
      const res = await apiFetch('/api/spawn', {
        method: 'POST',
        body: JSON.stringify({ profile, workdir, prompt }),
      });
      closeSpawnModal();
      $('spawn-prompt').value = '';
      showToast(`Started ${profile}`);
      if (res && res.pane_id) {
        state.selectedPaneId = String(res.pane_id);
      }
      refreshPanes();
    } catch (err) {
      showToast(`Could not start ${profile}: ${err.message}`);
    }
  }

  function openAuthModal(note) {
    if (note) $('auth-note').textContent = note;
    $('auth-modal').classList.add('open');
    $('auth-token-input').focus();
  }

  function closeAuthModal() {
    $('auth-modal').classList.remove('open');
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
  }

  function bindEvents() {
    document.querySelectorAll('.tab-btn').forEach((btn) => {
      btn.addEventListener('click', () => switchTab(btn.dataset.tab));
    });

    $('btn-spawn-open').addEventListener('click', openSpawnModal);
    $('btn-spawn-cancel').addEventListener('click', closeSpawnModal);
    $('spawn-form').addEventListener('submit', submitSpawn);
    $('auth-form').addEventListener('submit', submitAuth);

    $('agents-list').addEventListener('click', (ev) => {
      const btn = ev.target.closest('button[data-action]');
      if (btn) {
        ev.stopPropagation();
        const paneId = btn.dataset.paneId;
        state.selectedPaneId = paneId;
        syncPaneSelectors();
        if (btn.dataset.action === 'chat') {
          switchTab('chat');
        } else if (btn.dataset.action === 'term') {
          switchTab('term');
        } else if (btn.dataset.action === 'quick-approve') {
          approveCurrent(true);
        }
        return;
      }

      const row = ev.target.closest('.agent-row');
      if (row) {
        state.selectedPaneId = row.dataset.paneId;
        syncPaneSelectors();
        switchTab('chat');
      }
    });

    $('chat-pane-select').addEventListener('change', (ev) => {
      state.selectedPaneId = ev.target.value;
      syncPaneSelectors();
      refreshChat();
    });

    $('term-pane-select').addEventListener('change', (ev) => {
      state.selectedPaneId = ev.target.value;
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

    $('bots-list').addEventListener('click', (ev) => {
      const btn = ev.target.closest('button[data-bot-run]');
      if (btn) {
        triggerBot(btn.dataset.botRun);
      }
    });

    if ('serviceWorker' in navigator) {
      navigator.serviceWorker.register('/sw.js').catch(() => {});
      navigator.serviceWorker.addEventListener('message', (ev) => {
        if (ev.data && ev.data.type === 'focus_pane' && ev.data.pane_id) {
          state.selectedPaneId = String(ev.data.pane_id);
          syncPaneSelectors();
          switchTab('chat');
        }
      });
    }
  }

  bootstrapAuth();
  bindEvents();
  if (state.token) {
    connectWs();
    refreshPanes();
  }
})();
