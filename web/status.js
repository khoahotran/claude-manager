'use strict';
/* claude-manager UI - agent status (running / waiting / done / failed / idle / unknown) and browser desktop notifications.
   Backend: GET /api/status (M3 spec). Feature-detected: on 404 nothing is shown and nothing is polled.
   Refreshed whenever app.js sees /api/changes move (it fires `cm:changed`). Fires `cm:status` when the map changed. */
(() => {
  const CM = window.CM;
  const { api, esc, T } = CM;

  const KNOWN = ['running', 'waiting', 'done', 'failed', 'idle', 'unknown'];
  const norm = (v) => (typeof v === 'string' && KNOWN.includes(v) ? v : '');
  const ST = { ok: true, sessions: {}, hooks: {}, prev: null };

  function badge(status, cls) {
    const s = norm(status);
    if (!s) return '';
    const label = T('status.' + s);
    return `<span class="badge agent-st st-${s}${cls ? ' ' + cls : ''}" title="${esc(T('status.tip_' + s))}">${esc(label)}</span>`;
  }

  const bySession = (id) => (id && ST.sessions[id] ? norm(ST.sessions[id].status) : '');
  function byPane(paneId) {
    if (paneId == null || paneId === '') return '';
    for (const k of Object.keys(ST.sessions)) {
      const e = ST.sessions[k];
      if (e && e.paneId != null && String(e.paneId) === String(paneId)) return norm(e.status);
    }
    return '';
  }
  /** True once any hook data exists, so "unknown" badges are not shown on every row of a setup without hooks. */
  const active = () => Object.values(ST.sessions).some((e) => e && norm(e.status) && e.status !== 'unknown') ||
    Object.values(ST.hooks).some((h) => h && h.installed);

  const projectOf = (cwd) => String(cwd || '').replace(/[\\/]+$/, '').split(/[\\/]/).pop() || '';

  function desktopNotify(id, e, prevStatus) {
    const n = CM.settings && CM.settings.get().notify;
    if (!n || !n.desktop || !n.events || !n.events[e.status]) return;
    if (typeof Notification === 'undefined' || Notification.permission !== 'granted') return;
    if (!document.hidden && document.hasFocus()) return;   // the badge already tells you when the tab is in front
    // Fixed templates only (same rule as the phone push): never any session content.
    const key = e.status === 'waiting' ? 'notify.desktop_waiting' : 'notify.desktop_' + e.status;
    try { new Notification(projectOf(e.cwd) || T('notify.desktop_app'), { body: T(key), tag: 'cm-' + id }); } catch { /* blocked */ }
  }

  async function refresh() {
    if (!ST.ok) return;
    let r;
    try { r = await api('/api/status', { quiet: true }); }
    catch (e) { if (e.status === 404 || e.status === 405) ST.ok = false; return; }
    if (!r || typeof r !== 'object' || !r.sessions || typeof r.sessions !== 'object') return;
    const before = JSON.stringify(Object.entries(ST.sessions).map(([k, v]) => [k, v && v.status, v && v.paneId]));
    const prev = ST.prev;
    ST.sessions = r.sessions;
    ST.hooks = r.hooks && typeof r.hooks === 'object' ? r.hooks : {};
    ST.prev = {};
    for (const [id, e] of Object.entries(ST.sessions)) {
      if (!e) continue;
      ST.prev[id] = norm(e.status);
      if (prev && ST.prev[id] !== prev[id] && ['waiting', 'done', 'failed'].includes(ST.prev[id])) desktopNotify(id, e, prev[id]);
    }
    const after = JSON.stringify(Object.entries(ST.sessions).map(([k, v]) => [k, v && v.status, v && v.paneId]));
    if (before !== after) document.dispatchEvent(new CustomEvent('cm:status'));
  }

  CM.agentStatus = { badge, norm, get: bySession, forPane: byPane, active, refresh, hooks: () => ST.hooks, supported: () => ST.ok };
  document.addEventListener('cm:changed', refresh);
  refresh();
})();
