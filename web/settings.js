'use strict';
/* claude-manager UI - Settings dialog (sources, icon/text mode, what to show, default view) and the per-tab Help panel.
   Backend: GET/PUT /api/settings. Feature-detected: without it the UI options still work and are kept in localStorage. */
(() => {
  const CM = window.CM;
  const { $, $$, esc, api, toast, store, T } = CM;

  // [group title key, [hide-key, ...]]; labels are settings.hide_<key with _ for ->
  const HIDE_GROUPS = [
    ['settings.group_filters', ['filter-source', 'filter-project', 'filter-model', 'filter-tag']],
    ['settings.group_stats', ['cards-sessions', 'cards-usage']],
    ['settings.group_columns', ['col-tags', 'col-proj', 'col-source', 'col-status', 'col-tokens', 'col-cost', 'col-total', 'col-size', 'col-model']],
    ['settings.group_usage_panels', ['usage-blocks', 'usage-chart', 'usage-active', 'usage-heat', 'usage-top', 'usage-tables']],
  ];
  const ALL_KEYS = new Set(HIDE_GROUPS.flatMap((g) => g[1]));
  const STATUS = ['active', 'archived', 'trashed', 'all'];
  const LANGS = ['vi', 'en'];

  const S = { ok: false, notify: null, sources: [], models: [], efforts: [], ui: { mode: 'text', hidden: [], defaults: { status: 'active', group: '', starredOnly: false }, lang: I18N.lang, preferSelection: false } };
  /** defaults.group contract: '' (flat) or 'project'; older stored values may be booleans. */
  const grpVal = (g) => (g === true || g === 'project' ? 'project' : '');

  function cleanUi(u) {
    const d = (u && u.defaults) || {};
    return {
      mode: u && u.mode === 'icon' ? 'icon' : 'text',
      hidden: Array.isArray(u && u.hidden) ? [...new Set(u.hidden.filter((k) => typeof k === 'string' && ALL_KEYS.has(k)))] : [],
      defaults: { status: STATUS.includes(d.status) ? d.status : 'active', group: grpVal(d.group), starredOnly: !!d.starredOnly },
      lang: u && LANGS.includes(u.lang) ? u.lang : I18N.lang,   // an older server without ui.lang: keep the local choice
      preferSelection: !!(u && u.preferSelection),
    };
  }
  try { const l = JSON.parse(store.get('cm-ui') || 'null'); if (l) S.ui = cleanUi(l); } catch { /* ignore */ }

  /** notify contract: {enabled, channel, server, topic, tokenSet?, events:{done,waiting,failed}, desktop}; null when the server has no notifications (section hidden). */
  function cleanNotify(n) {
    if (!n || typeof n !== 'object') return null;
    const ev = n.events && typeof n.events === 'object' ? n.events : {};
    return {
      enabled: !!n.enabled, server: typeof n.server === 'string' && n.server ? n.server : 'https://ntfy.sh', topic: typeof n.topic === 'string' ? n.topic : '',
      tokenSet: !!(n.token || n.tokenSet), events: { done: ev.done !== false, waiting: ev.waiting !== false, failed: ev.failed !== false }, desktop: !!n.desktop,
    };
  }
  const newTopic = () => {
    const a = new Uint8Array(24); crypto.getRandomValues(a);
    return btoa(String.fromCharCode(...a)).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '').slice(0, 32);
  };
  const notifyBody = (n) => {
    const o = { enabled: n.enabled, channel: 'ntfy', server: n.server.trim() || 'https://ntfy.sh', topic: n.topic.trim(), events: n.events, desktop: n.desktop };
    // An empty field means "keep the stored token", so clearing needs its own explicit flag ("" tells the server to remove it).
    if (n.clearToken) o.token = ''; else if (n.token) o.token = n.token;
    return o;
  };

  function applyUi() {
    const b = document.body;
    b.classList.toggle('mode-icon', S.ui.mode === 'icon');
    for (const c of [...b.classList]) if (c.startsWith('hide-')) b.classList.remove(c);
    for (const k of S.ui.hidden) b.classList.add('hide-' + k);
  }
  applyUi();

  CM.settings = {
    get: () => S,
    isHidden: (k) => S.ui.hidden.includes(k),
    models: () => S.models,
    efforts: () => S.efforts,
    open: openSettings,
  };

  async function load(first) {
    try {
      const r = await api('/api/settings', { quiet: true });
      if (r && typeof r === 'object') {
        S.ok = true;
        S.sources = Array.isArray(r.sources) ? r.sources : [];
        S.models = Array.isArray(r.models) ? r.models.filter((m) => typeof m === 'string') : [];
        S.efforts = Array.isArray(r.efforts) ? r.efforts.filter((m) => typeof m === 'string') : [];
        if (r.ui && typeof r.ui === 'object') S.ui = cleanUi(r.ui);
        S.notify = cleanNotify(r.notify);
        store.set('cm-ui', JSON.stringify(S.ui));
        if (S.ui.lang !== I18N.lang) { I18N.setLang(S.ui.lang); location.reload(); return; }   // server language differs from this browser's
      }
    } catch { S.ok = false; }
    applyUi();
    document.dispatchEvent(new CustomEvent('cm:settings', { detail: { first: !!first } }));
  }

  const dlg = $('#settingsDlg'), body = $('#stBody'), err = $('#stErr');
  let draft = null, hooks = null, curTab = 'general';   // hooks: null = loading, false = unsupported, else [{source, installed, lastEventMs}]

  // Small layout helpers: every control is "label + one-line helper", rows never mix unrelated controls.
  const hintP = (k) => (k ? `<small class="st-hint">${esc(T(k))}</small>` : '');
  /** checkbox row: the whole row is the label, so the click target is large and the text wraps next to the box */
  const chkRow = (id, attrs, checked, labelKey, hintKey) => `<label class="st-row st-chk"><input type="checkbox" ${id ? `id="${id}"` : ''} ${attrs} ${checked ? 'checked' : ''}>
      <span class="st-txt"><b>${esc(T(labelKey))}</b>${hintP(hintKey)}</span></label>`;
  const group = (title, inner, cls) => `<div class="st-group${cls ? ' ' + cls : ''}">${title ? `<h3>${esc(T(title))}</h3>` : ''}${inner}</div>`;
  const TABS = ['general', 'sources', 'display', 'terminal', 'notify', 'hooks'];

  function sourceRow(s, i) {
    return `<div class="src-row" data-i="${i}">
      <label>${esc(T('settings.src_name'))}<input type="text" data-f="name" value="${esc(s.name || '')}" placeholder="${esc(T('settings.src_name_ph'))}"></label>
      <label>${esc(T('settings.src_distro'))}<input type="text" data-f="distro" value="${esc(s.distro || '')}" placeholder="${esc(T('settings.src_distro_ph'))}"></label>
      <label class="wide">${esc(T('settings.src_dir'))}<input type="text" data-f="dir" value="${esc(s.dir || '')}" placeholder="${esc(T('settings.src_dir_ph'))}" spellcheck="false"></label>
      <div class="src-act"><button type="button" class="danger" data-rm="${i}" title="${esc(T('settings.src_remove_tip'))}" aria-label="${esc(T('settings.src_remove_label', { name: s.name || '' }))}">${esc(T('settings.src_remove'))}</button></div>
    </div>`;
  }
  function hookRows() {
    if (hooks === null) return `<p class="muted small">${esc(T('notify.hooks_loading'))}</p>`;
    if (!hooks.length) return `<p class="muted small">${esc(T('notify.hooks_none'))}</p>`;
    return hooks.map((h) => `<div class="hook-row"><b>${esc(h.source)}</b>
      <span class="badge ${h.installed ? 'agent-st st-done' : 'agent-st st-idle'}">${esc(T(h.installed ? 'notify.hook_installed' : 'notify.hook_missing'))}</span>
      <span class="muted small">${h.lastEventMs ? esc(T('notify.hook_last', { ago: CM.ago(h.lastEventMs) })) : esc(T('notify.hook_never'))}</span>
      <button type="button" data-hook="${h.installed ? 'uninstall' : 'install'}" data-src="${esc(h.source)}"${h.installed ? ' class="danger"' : ''}>${esc(T(h.installed ? 'notify.hook_uninstall' : 'notify.hook_install'))}</button></div>`).join('');
  }
  function notifyPanels(n) {
    const t = n.topic.trim(), host = (n.server.replace(/^https?:\/\//, '').replace(/\/+$/, '')) || 'ntfy.sh';
    const web = n.server.replace(/\/+$/, '') + '/' + t;
    const ev = (k) => chkRow('', `data-nev="${k}"`, n.events[k], 'notify.ev_' + k);
    const topic = group('notify.topic', `<div class="st-field"><label for="ntTopic">${esc(T('notify.topic'))}</label>
        <input type="text" id="ntTopic" value="${esc(n.topic)}" spellcheck="false" autocomplete="off">${hintP('notify.topic_hint')}</div>
      <div class="st-btns"><button type="button" id="ntCopy"${t ? '' : ' disabled'}>${esc(T('notify.copy'))}</button>
        <button type="button" id="ntRegen" class="danger">${esc(T('notify.regen'))}</button></div>
      ${t ? `<div class="st-note"><p>${esc(T('notify.subscribe'))}</p><p><code>ntfy://${esc(host)}/${esc(t)}</code></p><p><code>${esc(web)}</code></p>
        <p class="muted small">${esc(T('notify.android_note'))}</p></div>` : ''}`);
    const conn = group('notify.conn_title', `<div class="st-field"><label for="ntServer">${esc(T('notify.server'))}</label>
        <input type="text" id="ntServer" value="${esc(n.server)}" spellcheck="false">${hintP('notify.server_hint')}</div>
      <div class="st-field"><label for="ntToken">${esc(T('notify.token'))}</label>
        <input type="password" id="ntToken" name="cm-ntfy-token" autocomplete="new-password" data-lpignore="true" data-1p-ignore placeholder="${esc(n.tokenSet ? T('notify.token_set') : T('notify.token_ph'))}">${hintP('notify.token_hint')}</div>
      ${n.tokenSet ? chkRow('ntTokenClear', '', n.clearToken, 'notify.token_clear') : ''}`);
    const when = group('', `<fieldset><legend>${esc(T('notify.events'))}</legend>${ev('done')}${ev('waiting')}${ev('failed')}</fieldset>`);
    const desk = group('notify.desktop_title', chkRow('ntDesktop', '', n.desktop, 'notify.desktop', 'notify.desktop_hint'));
    const test = group('notify.test_title', `<div class="st-row"><span class="st-txt"><b>${esc(T('notify.test'))}</b>${hintP('notify.test_hint')}</span>
      <button type="button" id="ntTest">${esc(T('notify.test'))}</button></div>`);
    const main = group('', chkRow('ntEnabled', '', n.enabled, 'notify.enable', 'notify.enable_hint'));
    return { notify: main + topic + conn + when + desk + test,
      hooks: group('notify.hooks_title', `<p class="st-hint">${esc(T('notify.hooks_hint'))}</p><div id="ntHooks">${hookRows()}</div>`) };
  }
  function renderSettings() {
    const d = draft;
    const keepScroll = $('.st-panels', body) ? $('.st-panels', body).scrollTop : 0;
    const grp = HIDE_GROUPS.map(([tk, items]) => `<fieldset><legend>${esc(T(tk))}</legend><div class="chk-grid">` +
      items.map((k) => `<label class="chk"><input type="checkbox" data-show="${k}" ${d.ui.hidden.includes(k) ? '' : 'checked'}> <span>${esc(T('settings.hide_' + k.replace(/-/g, '_')))}</span></label>`).join('') + '</div></fieldset>').join('');
    const np = d.notify ? notifyPanels(d.notify) : null;
    const panels = {
      general: group('settings.lang_title', `<div class="st-row"><label class="st-txt" for="stLang"><b>${esc(T('settings.lang_label'))}</b>${hintP('settings.lang_hint')}</label>
          <select id="stLang">${LANGS.map((v) => `<option value="${v}" ${d.ui.lang === v ? 'selected' : ''}>${esc(T('settings.lang_' + v))}</option>`).join('')}</select></div>`) +
        group('settings.mode_title', `<p class="st-hint">${esc(T('settings.mode_hint'))}</p>
          <div class="seg" id="stMode" role="group" aria-label="${esc(T('settings.mode_label'))}">
            <button type="button" data-mode="text" aria-pressed="${d.ui.mode === 'text'}">${esc(T('settings.mode_text'))}</button>
            <button type="button" data-mode="icon" aria-pressed="${d.ui.mode === 'icon'}">${esc(T('settings.mode_icon'))}</button>
          </div>`),
      sources: group('settings.sources_title', S.ok ? `<p class="st-hint">${T('settings.sources_help_html')}</p>
        <div id="stSources">${d.sources.map(sourceRow).join('') || `<p class="muted small">${esc(T('settings.sources_none'))}</p>`}</div>
        <div><button type="button" id="stAddSrc"${d.sources.length >= 10 ? ' disabled' : ''}>${esc(T('settings.sources_add'))}</button></div>`
        : `<p class="st-hint">${T('settings.sources_unsupported_html')}</p>`),
      display: group('settings.showhide_title', `<p class="st-hint">${esc(T('settings.showhide_hint'))}</p>${grp}`) +
        group('settings.defaults_title', `<div class="st-row"><label class="st-txt" for="stStatus"><b>${esc(T('settings.defaults_status'))}</b></label>
          <select id="stStatus">${STATUS.map((v) => `<option value="${v}" ${d.ui.defaults.status === v ? 'selected' : ''}>${esc(T('sessions.status_' + v))}</option>`).join('')}</select></div>
          ${chkRow('stGroup', '', d.ui.defaults.group === 'project', 'settings.defaults_group')}
          ${chkRow('stStar', '', d.ui.defaults.starredOnly, 'settings.defaults_starred')}
          <p class="st-hint">${esc(T('settings.defaults_hint'))}</p>`),
      terminal: group('settings.selection_title', chkRow('stPrefSel', '', d.ui.preferSelection, 'settings.prefer_selection', 'settings.prefer_selection_hint')),
    };
    if (np) { panels.notify = np.notify; panels.hooks = np.hooks; }
    if (!panels[curTab]) curTab = 'general';
    const tabs = TABS.filter((k) => panels[k]);
    body.innerHTML = `<nav class="st-nav" role="tablist" aria-orientation="vertical" aria-label="${esc(T('settings.title'))}">${tabs.map((k) =>
      `<button type="button" role="tab" id="sttab-${k}" data-tab="${k}" aria-selected="${k === curTab}" aria-controls="stp-${k}" tabindex="${k === curTab ? 0 : -1}">${esc(T('settings.tab_' + k))}</button>`).join('')}</nav>
      <div class="st-panels">${tabs.map((k) => `<section class="st-panel" role="tabpanel" id="stp-${k}"${k === 'notify' ? ' data-nt="1"' : ''} aria-labelledby="sttab-${k}"${k === curTab ? '' : ' hidden'}>${panels[k]}</section>`).join('')}</div>`;
    $('.st-panels', body).scrollTop = keepScroll;
  }
  function showTab(k, focus) {
    curTab = k;
    $$('.st-nav [data-tab]', body).forEach((b) => { const on = b.dataset.tab === k; b.setAttribute('aria-selected', String(on)); b.tabIndex = on ? 0 : -1; if (on && focus) b.focus(); });
    $$('.st-panel', body).forEach((p) => { p.hidden = p.id !== 'stp-' + k; });
    $('.st-panels', body).scrollTop = 0;
  }
  async function loadHooks() {
    try {
      const r = await api('/api/hooks/status', { quiet: true });
      const m = r && (r.hooks || r.sources || r);
      const list = Array.isArray(m) ? m : Object.entries(m && typeof m === 'object' ? m : {}).filter(([, v]) => v && typeof v === 'object').map(([k, v]) => ({ source: k, ...v }));
      hooks = list.filter((h) => typeof h.source === 'string').map((h) => ({ source: h.source, installed: !!h.installed, lastEventMs: Number(h.lastEventMs) || 0 }));
    } catch { hooks = []; }
    if (dlg.open && $('#ntHooks')) $('#ntHooks').innerHTML = hookRows();
  }
  /** Save the notify draft so Send test and the hooks use what is on screen. */
  async function saveNotify() {
    const r = await api('/api/settings', { method: 'PUT', body: { notify: notifyBody(draft.notify) }, quiet: true });
    S.notify = cleanNotify(r && r.notify) || { ...draft.notify, tokenSet: S.notify.tokenSet || !!draft.notify.token };
    draft.notify.token = '';
    draft.notify.tokenSet = S.notify.tokenSet;
  }
  async function notifyAction(e) {
    const t = e.target, n = draft.notify;
    if (t.id === 'ntRegen') { n.topic = newTopic(); renderSettings(); return true; }
    if (t.id === 'ntCopy') {
      try { await navigator.clipboard.writeText(n.topic.trim()); toast(T('notify.copied')); } catch { $('#ntTopic').select(); toast(T('notify.copy_failed'), 'err'); }
      return true;
    }
    if (t.id === 'ntTest') {
      t.disabled = true;
      try { await saveNotify(); await api('/api/notify/test', { method: 'POST', quiet: true }); toast(T('notify.test_sent')); }
      catch (ex) { toast(T('notify.test_failed', { detail: ex.detail || ex.message }), 'err'); }
      finally { t.disabled = false; }
      return true;
    }
    const hb = t.closest('[data-hook]');
    if (hb) {
      const act = hb.dataset.hook, source = hb.dataset.src;
      if (!(await CM.confirm(T('notify.hook_confirm_' + act, { source }), { okText: T('notify.hook_' + act), danger: act === 'uninstall' }))) return true;
      hb.disabled = true;
      try { await api('/api/hooks/' + act, { method: 'POST', body: { source }, quiet: true }); toast(T('notify.hook_done_' + act, { source })); }
      catch (ex) { toast(T('notify.hook_failed', { detail: ex.detail || ex.message }), 'err'); }
      await loadHooks();
      return true;
    }
    return false;
  }
  function openSettings() {
    if (dlg.open) return;
    draft = { notify: S.notify ? { ...S.notify, events: { ...S.notify.events }, token: '' } : null, sources: S.sources.map((s) => ({ name: s.name || '', dir: s.dir || '', distro: s.distro || '' })), ui: JSON.parse(JSON.stringify(S.ui)) };
    err.hidden = true;
    hooks = null;
    curTab = 'general';
    renderSettings();
    dlg.showModal();
    if (draft.notify) loadHooks();
  }
  body.addEventListener('input', (e) => {
    const row = e.target.closest('.src-row');
    if (draft.notify && e.target.id === 'ntTopic') { draft.notify.topic = e.target.value; return; }
    if (draft.notify && e.target.id === 'ntServer') { draft.notify.server = e.target.value; return; }
    if (draft.notify && e.target.id === 'ntToken') { draft.notify.token = e.target.value; return; }
    if (row && e.target.dataset.f) draft.sources[+row.dataset.i][e.target.dataset.f] = e.target.value;
  });
  body.addEventListener('change', (e) => {
    const t = e.target;
    if (draft.notify && t.id === 'ntTokenClear') { draft.notify.clearToken = t.checked; return; }
    if (t.dataset.show) {
      const h = draft.ui.hidden, k = t.dataset.show;
      if (t.checked) draft.ui.hidden = h.filter((x) => x !== k); else if (!h.includes(k)) h.push(k);
    } else if (t.id === 'stLang') draft.ui.lang = t.value;
    else if (t.id === 'stPrefSel') draft.ui.preferSelection = t.checked;
    else if (t.id === 'stStatus') draft.ui.defaults.status = t.value;
    else if (t.id === 'stGroup') draft.ui.defaults.group = t.checked ? 'project' : '';
    else if (t.id === 'stStar') draft.ui.defaults.starredOnly = t.checked;
    else if (draft.notify && t.id === 'ntEnabled') draft.notify.enabled = t.checked;
    else if (draft.notify && t.dataset.nev) draft.notify.events[t.dataset.nev] = t.checked;
    else if (draft.notify && t.id === 'ntDesktop') desktopToggle(t);
  });
  async function desktopToggle(t) {
    draft.notify.desktop = t.checked;
    if (!t.checked) return;
    // Permission must be requested from a user gesture, i.e. right here
    let p = typeof Notification === 'undefined' ? 'denied' : Notification.permission;
    if (p === 'default') { try { p = await Notification.requestPermission(); } catch { p = 'denied'; } }
    if (p !== 'granted') { t.checked = false; draft.notify.desktop = false; toast(T('notify.desktop_denied'), 'err'); }
  }
  body.addEventListener('click', (e) => {
    if (draft.notify) notifyAction(e);   // async; its ids never overlap the handlers below
    const tb = e.target.closest('[data-tab]');
    if (tb) { showTab(tb.dataset.tab); return; }
    const m = e.target.closest('[data-mode]');
    if (m) { draft.ui.mode = m.dataset.mode; $$('#stMode button').forEach((b) => b.setAttribute('aria-pressed', String(b === m))); return; }
    const rm = e.target.closest('[data-rm]');
    if (rm) { draft.sources.splice(+rm.dataset.rm, 1); renderSettings(); return; }
    if (e.target.id === 'stAddSrc') { draft.sources.push({ name: '', dir: '', distro: '' }); renderSettings(); const r = $$('.src-row input[data-f=name]', body); if (r.length) r[r.length - 1].focus(); }
  });
  // Arrow keys move between section tabs (roving tabindex), as in the ARIA tabs pattern
  body.addEventListener('keydown', (e) => {
    const tb = e.target.closest('[data-tab]');
    if (!tb || !['ArrowDown', 'ArrowUp', 'ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) return;
    const ids = $('.st-nav [data-tab]', body).map((b) => b.dataset.tab), i = ids.indexOf(tb.dataset.tab);
    const j = e.key === 'Home' ? 0 : e.key === 'End' ? ids.length - 1 : (i + (/Down|Right/.test(e.key) ? 1 : -1) + ids.length) % ids.length;
    e.preventDefault(); showTab(ids[j], true);
  });
  $('#stCancel').addEventListener('click', () => dlg.close());

  $('#stForm').addEventListener('submit', async (e) => {
    e.preventDefault();
    const btn = $('#stSave');
    err.hidden = true;
    const ui = cleanUi(draft.ui);
    let sources = null;
    if (S.ok) {
      sources = draft.sources.map((s) => { const o = { name: s.name.trim(), dir: s.dir.trim() }; if (s.distro.trim()) o.distro = s.distro.trim(); return o; });
      const bad = sources.findIndex((s) => !s.name || !s.dir);
      if (bad >= 0) { err.textContent = T('settings.err_source_incomplete', { n: bad + 1 }); err.hidden = false; showTab('sources'); return; }
      if (new Set(sources.map((s) => s.name.toLowerCase())).size !== sources.length) { err.textContent = T('settings.err_source_dup'); err.hidden = false; showTab('sources'); return; }
    }
    const srcChanged = S.ok && JSON.stringify(sources.map((s) => [s.name, s.dir, s.distro || ''])) !== JSON.stringify(S.sources.map((s) => [s.name || '', s.dir || '', s.distro || '']));
    const defChanged = JSON.stringify(ui.defaults) !== JSON.stringify(S.ui.defaults);
    const langChanged = ui.lang !== I18N.lang;
    const nt = S.ok && draft.notify ? draft.notify : null;
    if (nt && nt.enabled && !nt.topic.trim()) nt.topic = newTopic();
    btn.disabled = true;
    try {
      if (S.ok) {
        const r = await api('/api/settings', { method: 'PUT', body: Object.assign(srcChanged ? { sources, ui } : { ui }, nt ? { notify: notifyBody(nt) } : {}), quiet: true });
        if (nt) { const cn = cleanNotify(r && r.notify); S.notify = cn || { ...nt, tokenSet: S.notify.tokenSet || !!nt.token }; }
        if (r && r.ui) { S.sources = Array.isArray(r.sources) ? r.sources : S.sources; S.ui = cleanUi(r.ui); }
        else { if (srcChanged) S.sources = sources; S.ui = ui; }
      } else S.ui = ui;
      store.set('cm-ui', JSON.stringify(S.ui));
      applyUi();
      document.dispatchEvent(new CustomEvent('cm:settings', { detail: {} }));
      if (defChanged) CM.applyDefaultView(true);
      dlg.close();
      if (langChanged) { I18N.setLang(ui.lang); location.reload(); return; }   // re-render everything in the new language
      toast(T('toast.settings_saved'));
      if (srcChanged) { const rf = $('#refresh'); if (rf) rf.click(); }
    } catch (ex) {
      err.textContent = ex.detail || ex.message || T('settings.save_failed');
      err.hidden = false;
      if (S.ok && /source|projects|exist|absolute/i.test(err.textContent)) showTab('sources');
    } finally { btn.disabled = false; }
  });

  const hdlg = $('#helpDlg');
  // help.* values are trusted markup (<b> <u> <code> <kbd>): items go in unescaped, params are esc()'d by the caller
  const sec = (title, items) => `<section class="st-sec"><h3>${esc(title)}</h3><ul class="help-list">${items.map((i) => `<li>${i}</li>`).join('')}</ul></section>`;
  const hs = (area, group, n) => sec(T('help.' + area + '.' + group + '_title'), Array.from({ length: n }, (_, i) => T('help.' + area + '.' + group + '_' + (i + 1))));

  function helpSessions() {
    return hs('sessions', 'table', 5) + hs('sessions', 'filters', 2) + hs('sessions', 'expiring', 1) + hs('sessions', 'shortcuts', 2);
  }
  function helpUsage() {
    const d = CM.usageInfo ? CM.usageInfo() : null;
    const tz = d && d.tz ? 'UTC' + d.tz : T('help.usage.calc_tz_local');
    const rt = d && d.retention;
    return hs('usage', 'modes', 2) + sec(T('help.usage.calc_title'), [
      T('help.usage.calc_1'), T('help.usage.calc_2'), T('help.usage.calc_3', { tz: esc(tz) }), T('help.usage.calc_4'), T('help.usage.calc_5'),
    ]) + sec(T('help.usage.old_title'), [
      rt ? T('help.usage.old_retention', { days: esc(rt.cleanupPeriodDays) }) + (rt.oldestLiveDay ? T('help.usage.old_oldest', { day: esc(rt.oldestLiveDay) }) : '') +
        (Number(rt.frozenDays) > 0 ? T('help.usage.old_frozen', { n: esc(rt.frozenDays) }) : '') + T('help.usage.old_archive')
        : T('help.usage.old_generic'),
    ]);
  }
  function helpWorkspace() {
    return hs('workspace', 'shortcuts', 3) + hs('workspace', 'mouse', 3) + hs('workspace', 'newpane', 2) + hs('workspace', 'cli', 2);
  }
  const helpNotify = () => !S.notify ? '' : hs('notify', 'status', 3) + hs('notify', 'push', 3) + hs('notify', 'remote', 2);
  function openHelp() {
    if (hdlg.open || document.querySelector('dialog[open]')) return;
    const tab = CM.getTab();
    const names = { sessions: 'header.tab_sessions', usage: 'header.tab_usage', workspace: 'header.tab_workspace' };
    $('#hpTitle').textContent = T('help.title_tab', { tab: names[tab] ? T(names[tab]) : '' });
    $('#hpBody').innerHTML = (tab === 'usage' ? helpUsage() : tab === 'workspace' ? helpWorkspace() + helpNotify() : helpSessions() + helpNotify()) +
      sec(T('help.general.title'), [T('help.general.1'), T('help.general.2'), T('help.general.3')]);
    hdlg.showModal();
  }
  $('#helpBtn').addEventListener('click', openHelp);
  $('#hpClose').addEventListener('click', () => hdlg.close());
  hdlg.addEventListener('click', (e) => { if (e.target === hdlg) hdlg.close(); });
  $('#settingsBtn').addEventListener('click', openSettings);

  load(true);
})();
