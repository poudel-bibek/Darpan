/* Darpan for Windows — Connect dialog controller (frozen IPC contract). */
(() => {
  'use strict';

  const EMOJI_PICKS = ['💻', '🖥️', '🐧', '🏠', '🏢', '🧪', '🎮', '🚀', '🌙', '🔥'];
  const $ = (id) => document.getElementById(id);

  const state = {
    version: '',
    theme: 'dark',
    network: 'tailnet',
    tailnet: { state: 'starting', authUrl: '', account: '', device: '' },
    computers: [],
    update: null,
    capabilities: { canHost: false },
    activeTab: 'connect', // 'connect' | 'share'
    host: {
      installed: false,
      running: false,
      serveState: 'off',
      url: '',
      serveError: '',
      helpUrl: '',
      authUrl: '',
      hasPassword: false,
      autostart: false,
      sessions: [],
    },
    hostPasswordRevealed: false,
    hostRevealedPassword: '',
    hostPwDrawerOpen: false,
    hostCopyTimer: null,
    hostPwCopyTimer: null,
    manual: false,
    remember: true,
    passwordOrigin: null,
    renameOrigin: null,
    menuOpen: false,
    error: null, // { origin, message, retryAfter }
    countdown: 0,
    countdownTimer: null,
  };

  function normalizeOrigin(raw) {
    const s = String(raw || '').trim();
    if (!s) return '';
    if (/^[a-z][a-z0-9+.-]*:\/\//i.test(s)) return s.replace(/\/+$/, '');
    return 'https://' + s.replace(/\/+$/, '');
  }

  function hostDisplayName(origin) {
    try {
      const u = new URL(normalizeOrigin(origin));
      return u.hostname.split('.')[0] || u.hostname;
    } catch {
      return origin;
    }
  }

  function findComputer(origin) {
    const norm = normalizeOrigin(origin).toLowerCase();
    return state.computers.find((c) => normalizeOrigin(c.origin).toLowerCase() === norm) || null;
  }

  function isLocked() {
    return state.countdown > 0;
  }

  function clearCountdown() {
    if (state.countdownTimer) {
      clearInterval(state.countdownTimer);
      state.countdownTimer = null;
    }
    state.countdown = 0;
  }

  function setError(err) {
    clearCountdown();
    state.error = err;
    if (err && typeof err.retryAfter === 'number' && err.retryAfter > 0) {
      state.countdown = Math.ceil(err.retryAfter);
      state.countdownTimer = setInterval(() => {
        state.countdown = Math.max(0, state.countdown - 1);
        if (state.countdown === 0) clearCountdown();
        renderError();
        updateLockButtons();
      }, 1000);
    }
    if (err && err.origin && !state.manual && state.network === 'tailnet') {
      const c = findComputer(err.origin);
      if (c && /password|expired|changed/i.test(err.message || '')) {
        state.renameOrigin = null;
        state.passwordOrigin = c.origin;
        renderComputers();
        const input = document.querySelector(`[data-pw-origin="${CSS.escape(c.origin)}"]`);
        if (input) input.focus();
      }
    }
    renderError();
    updateLockButtons();
  }

  function renderError() {
    const bar = $('errorBar');
    const txt = $('errorText');
    if (state.activeTab === 'share' || !state.error || !state.error.message) {
      bar.hidden = true;
      txt.textContent = '';
      return;
    }
    const base = state.error.message;
    txt.textContent = state.countdown > 0
      ? `${base} Try again in ${state.countdown} s.`
      : base;
    bar.hidden = false;
  }

  function updateLockButtons() {
    const locked = isLocked();
    $('btnManualConnect').disabled = locked;
    document.querySelectorAll('.comp-main, .drawer-connect').forEach((b) => {
      b.disabled = locked;
    });
  }

  function renderUpdate() {
    const bar = $('updateBar');
    const u = state.update;
    if (!u || !u.available) {
      bar.hidden = true;
      return;
    }
    $('updateTitle').textContent = u.version ? `Darpan ${u.version} is available` : 'Update available';
    const notes = $('updateNotes');
    if (u.notes) {
      notes.textContent = u.notes;
      notes.hidden = false;
    } else {
      notes.textContent = '';
      notes.hidden = true;
    }
    bar.hidden = false;
  }

  function tailnetStatusKind() {
    const raw = String(state.tailnet?.state || '').toLowerCase();
    if (raw === 'running') return 'running';
    if (raw === 'needs_login' || raw === 'needslogin' || raw === 'needsmachineauth' || raw === 'needs_machine_auth') {
      return 'needs_login';
    }
    if (raw === 'error' || raw === 'failed') return 'error';
    return 'starting';
  }

  function renderSignin() {
    const kind = tailnetStatusKind();
    const steps = $('signinSteps');
    const starting = $('signinStarting');
    const errEl = $('signinError');
    const btn = $('btnTailnetLogin');
    const note = $('signinNote');

    if (kind === 'needs_login') {
      steps.hidden = false;
      starting.hidden = true;
      errEl.hidden = true;
      btn.hidden = false;
      btn.textContent = 'Sign in with Tailscale';
      note.hidden = false;
    } else if (kind === 'error') {
      steps.hidden = true;
      starting.hidden = true;
      errEl.textContent = state.tailnet?.error || 'Could not start the built-in Tailscale network.';
      errEl.hidden = false;
      btn.hidden = false;
      btn.textContent = 'Try again';
      note.hidden = true;
    } else {
      steps.hidden = true;
      starting.hidden = false;
      errEl.hidden = true;
      btn.hidden = true;
      note.hidden = true;
    }
  }

  function makeSvgIcon(pathD) {
    const ns = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('width', '14');
    svg.setAttribute('height', '14');
    svg.setAttribute('viewBox', '0 0 16 16');
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', '1.4');
    svg.setAttribute('aria-hidden', 'true');
    const p = document.createElementNS(ns, 'path');
    p.setAttribute('d', pathD);
    p.setAttribute('stroke-linecap', 'round');
    p.setAttribute('stroke-linejoin', 'round');
    svg.appendChild(p);
    return svg;
  }

  function snapshotDrawerDraft() {
    const draft = {
      pwOrigin: state.passwordOrigin,
      pwValue: null,
      renameOrigin: state.renameOrigin,
      renameName: null,
      renameEmoji: null,
      focus: null,
      selStart: null,
      selEnd: null,
    };
    const active = document.activeElement;
    if (active && active.dataset) {
      if (active.dataset.pwOrigin) draft.focus = { kind: 'pw', origin: active.dataset.pwOrigin };
      else if (active.dataset.renameName) draft.focus = { kind: 'renameName', origin: active.dataset.renameName };
      else if (active.dataset.renameEmoji) draft.focus = { kind: 'renameEmoji', origin: active.dataset.renameEmoji };
      if (draft.focus && typeof active.selectionStart === 'number') {
        draft.selStart = active.selectionStart;
        draft.selEnd = active.selectionEnd;
      }
    }
    if (state.passwordOrigin) {
      const inp = document.querySelector(`[data-pw-origin="${CSS.escape(state.passwordOrigin)}"]`);
      if (inp) draft.pwValue = inp.value;
    }
    if (state.renameOrigin) {
      const nameInp = document.querySelector(`[data-rename-name="${CSS.escape(state.renameOrigin)}"]`);
      const emojiInp = document.querySelector(`[data-rename-emoji="${CSS.escape(state.renameOrigin)}"]`);
      if (nameInp) draft.renameName = nameInp.value;
      if (emojiInp) draft.renameEmoji = emojiInp.value;
    }
    return draft;
  }

  function restoreDrawerFocus(draft) {
    if (!draft || !draft.focus) return;
    const { kind, origin } = draft.focus;
    const attr = kind === 'pw' ? 'data-pw-origin' : kind === 'renameName' ? 'data-rename-name' : 'data-rename-emoji';
    const el = document.querySelector(`[${attr}="${CSS.escape(origin)}"]`);
    if (!el) return;
    el.focus();
    if (draft.selStart != null && typeof el.setSelectionRange === 'function') {
      try { el.setSelectionRange(draft.selStart, draft.selEnd ?? draft.selStart); } catch {}
    }
  }

  function renderComputers() {
    const draft = snapshotDrawerDraft();
    const empty = $('computersEmpty');
    const list = $('computersList');
    list.textContent = '';

    if (!state.computers.length) {
      empty.hidden = false;
      list.hidden = true;
      return;
    }
    empty.hidden = true;
    list.hidden = false;

    for (const c of state.computers) {
      const item = document.createElement('div');
      item.className = 'comp-item';
      item.setAttribute('role', 'listitem');
      item.dataset.origin = c.origin;

      const row = document.createElement('div');
      row.className = 'comp-row';

      const main = document.createElement('button');
      main.type = 'button';
      main.className = 'comp-main';
      main.disabled = isLocked();
      main.title = c.origin;

      const dot = document.createElement('span');
      dot.className = 'status-dot' + (c.connected ? ' connected' : c.online ? ' online' : '');
      dot.setAttribute('aria-hidden', 'true');
      main.appendChild(dot);

      if (c.emoji) {
        const em = document.createElement('span');
        em.className = 'comp-emoji';
        em.textContent = c.emoji;
        em.setAttribute('aria-hidden', 'true');
        main.appendChild(em);
      }

      const meta = document.createElement('span');
      meta.className = 'comp-meta';

      const name = document.createElement('span');
      name.className = 'comp-name';
      name.textContent = c.name || hostDisplayName(c.origin);
      meta.appendChild(name);

      const sub = document.createElement('span');
      sub.className = 'comp-sub';
      if (c.connected) {
        sub.textContent = 'Connected';
      } else if (!c.online) {
        sub.textContent = 'Offline';
      } else if (c.hasSavedKey) {
        const badge = document.createElement('span');
        badge.className = 'key-badge';
        badge.textContent = 'Ready to connect · Saved key';
        sub.appendChild(badge);
      } else {
        sub.textContent = 'Needs the password once';
      }
      meta.appendChild(sub);
      main.appendChild(meta);

      main.addEventListener('click', () => handleComputerClick(c));
      row.appendChild(main);

      const actions = document.createElement('div');
      actions.className = 'comp-actions';

      const editBtn = document.createElement('button');
      editBtn.type = 'button';
      editBtn.className = 'btn-icon';
      editBtn.title = 'Rename or pick emoji';
      editBtn.setAttribute('aria-label', `Rename ${c.name || hostDisplayName(c.origin)}`);
      editBtn.dataset.action = 'rename';
      editBtn.appendChild(makeSvgIcon('M11.2 2.8l2 2L5.4 12.6L2.6 13.4l.8-2.8z'));
      editBtn.addEventListener('click', (ev) => {
        ev.stopPropagation();
        state.passwordOrigin = null;
        state.renameOrigin = state.renameOrigin === c.origin ? null : c.origin;
        renderComputers();
        if (state.renameOrigin) {
          const inp = document.querySelector(`[data-rename-name="${CSS.escape(c.origin)}"]`);
          if (inp) inp.focus();
        }
      });
      actions.appendChild(editBtn);

      if (c.hasSavedKey) {
        const forgetBtn = document.createElement('button');
        forgetBtn.type = 'button';
        forgetBtn.className = 'btn-icon';
        forgetBtn.title = 'Forget saved password';
        forgetBtn.setAttribute('aria-label', `Forget saved password for ${c.name || hostDisplayName(c.origin)}`);
        forgetBtn.dataset.action = 'forget';
        forgetBtn.appendChild(makeSvgIcon('M4 4l8 8M12 4l-8 8'));
        forgetBtn.addEventListener('click', (ev) => {
          ev.stopPropagation();
          DarpanBridge.send({ t: 'forget', origin: c.origin });
        });
        actions.appendChild(forgetBtn);
      }

      const chev = makeSvgIcon('M6 3.5L10.5 8L6 12.5');
      chev.classList.add('comp-chevron');
      actions.appendChild(chev);

      row.appendChild(actions);
      item.appendChild(row);

      if (state.passwordOrigin === c.origin) {
        item.appendChild(buildPasswordDrawer(c, draft.pwOrigin === c.origin ? draft.pwValue : null));
      } else if (state.renameOrigin === c.origin) {
        const renameDraft = draft.renameOrigin === c.origin
          ? { name: draft.renameName, emoji: draft.renameEmoji }
          : null;
        item.appendChild(buildRenameDrawer(c, renameDraft));
      }

      list.appendChild(item);
    }

    restoreDrawerFocus(draft);
  }

  function handleComputerClick(c) {
    if (isLocked()) return;
    setError(null);
    if (c.connected || c.hasSavedKey) {
      state.passwordOrigin = null;
      state.renameOrigin = null;
      DarpanBridge.send({
        t: 'connect',
        origin: c.origin,
        password: '',
        useSaved: !!c.hasSavedKey,
        remember: state.remember,
      });
      return;
    }
    state.renameOrigin = null;
    state.passwordOrigin = state.passwordOrigin === c.origin ? null : c.origin;
    renderComputers();
    if (state.passwordOrigin) {
      const inp = document.querySelector(`[data-pw-origin="${CSS.escape(c.origin)}"]`);
      if (inp) inp.focus();
    }
  }

  function buildPasswordDrawer(c, draftPw = null) {
    const form = document.createElement('form');
    form.className = 'drawer';
    form.noValidate = true;

    const input = document.createElement('input');
    input.type = 'password';
    input.className = 'input';
    input.placeholder = 'Password';
    input.autocomplete = 'current-password';
    input.dataset.pwOrigin = c.origin;
    if (draftPw !== null) input.value = draftPw;
    form.appendChild(input);

    const hint = document.createElement('p');
    hint.className = 'drawer-hint';
    hint.textContent = 'The password shown in the Darpan window on the Linux computer.';
    form.appendChild(hint);

    const foot = document.createElement('div');
    foot.className = 'drawer-row';

    const checkLabel = document.createElement('label');
    checkLabel.className = 'check';
    const cb = document.createElement('input');
    cb.type = 'checkbox';
    cb.checked = state.remember;
    cb.addEventListener('change', () => { state.remember = cb.checked; });
    const span = document.createElement('span');
    span.textContent = 'Remember on this PC';
    checkLabel.append(cb, span);
    foot.appendChild(checkLabel);

    const submit = document.createElement('button');
    submit.type = 'submit';
    submit.className = 'btn btn-accent btn-sm drawer-connect';
    submit.textContent = 'Connect';
    submit.disabled = isLocked();
    foot.appendChild(submit);

    form.appendChild(foot);
    form.addEventListener('submit', (ev) => {
      ev.preventDefault();
      if (isLocked()) return;
      const pw = input.value;
      if (!pw) {
        setError({ origin: c.origin, message: 'Enter the password.', retryAfter: 0 });
        input.focus();
        return;
      }
      setError(null);
      DarpanBridge.send({
        t: 'connect',
        origin: c.origin,
        password: pw,
        useSaved: false,
        remember: cb.checked,
      });
    });

    return form;
  }

  function buildRenameDrawer(c, draft = null) {
    const form = document.createElement('form');
    form.className = 'drawer';
    form.noValidate = true;

    let chosenEmoji = draft && draft.emoji !== null ? draft.emoji : (c.emoji || '');

    const inputs = document.createElement('div');
    inputs.className = 'rename-inputs';

    const emojiInput = document.createElement('input');
    emojiInput.type = 'text';
    emojiInput.className = 'input emoji-input';
    emojiInput.placeholder = '🙂';
    emojiInput.value = chosenEmoji;
    emojiInput.setAttribute('aria-label', 'Emoji');
    emojiInput.dataset.renameEmoji = c.origin;

    const nameInput = document.createElement('input');
    nameInput.type = 'text';
    nameInput.className = 'input';
    nameInput.placeholder = hostDisplayName(c.origin);
    nameInput.value = draft && draft.name !== null ? draft.name : (c.name || '');
    nameInput.maxLength = 40;
    nameInput.setAttribute('aria-label', 'Display name');
    nameInput.dataset.renameName = c.origin;

    inputs.append(emojiInput, nameInput);
    form.appendChild(inputs);

    const picks = document.createElement('div');
    picks.className = 'emoji-picks';
    const syncChips = () => {
      picks.querySelectorAll('.emoji-chip').forEach((btn) => {
        btn.classList.toggle('active', btn.dataset.emoji === chosenEmoji);
      });
    };
    for (const e of EMOJI_PICKS) {
      const chip = document.createElement('button');
      chip.type = 'button';
      chip.className = 'emoji-chip';
      chip.dataset.emoji = e;
      chip.textContent = e;
      chip.addEventListener('click', () => {
        chosenEmoji = chosenEmoji === e ? '' : e;
        emojiInput.value = chosenEmoji;
        syncChips();
      });
      picks.appendChild(chip);
    }
    syncChips();
    emojiInput.addEventListener('input', () => {
      chosenEmoji = emojiInput.value.trim();
      syncChips();
    });
    form.appendChild(picks);

    const foot = document.createElement('div');
    foot.className = 'drawer-row';

    const reset = document.createElement('button');
    reset.type = 'button';
    reset.className = 'btn btn-subtle btn-sm';
    reset.textContent = 'Reset';
    reset.addEventListener('click', () => {
      DarpanBridge.send({ t: 'rename', origin: c.origin, name: '', emoji: '' });
      state.renameOrigin = null;
      renderComputers();
    });

    const right = document.createElement('div');
    right.style.display = 'flex';
    right.style.gap = '6px';

    const cancel = document.createElement('button');
    cancel.type = 'button';
    cancel.className = 'btn btn-sm';
    cancel.textContent = 'Cancel';
    cancel.addEventListener('click', () => {
      state.renameOrigin = null;
      renderComputers();
    });

    const save = document.createElement('button');
    save.type = 'submit';
    save.className = 'btn btn-accent btn-sm';
    save.textContent = 'Save';

    right.append(cancel, save);
    foot.append(reset, right);
    form.appendChild(foot);

    form.addEventListener('submit', (ev) => {
      ev.preventDefault();
      DarpanBridge.send({
        t: 'rename',
        origin: c.origin,
        name: nameInput.value.trim(),
        emoji: emojiInput.value.trim(),
      });
      state.renameOrigin = null;
      renderComputers();
    });

    return form;
  }

  function renderManualMeta() {
    const addr = $('manualAddress').value;
    const match = findComputer(addr);
    const hasSaved = !!(match && match.hasSavedKey);
    const pw = $('manualPassword');
    pw.placeholder = hasSaved ? 'Saved on this PC' : 'Enter password';
    $('manualPwHint').textContent = hasSaved
      ? 'Leave blank to use the saved sign-in, or type a new password.'
      : 'Shown in the Darpan window on the Linux computer.';
    const forget = $('btnManualForget');
    forget.hidden = !hasSaved;
    forget.dataset.origin = match ? match.origin : '';
  }

  function renderMenu() {
    const isTailnet = state.network === 'tailnet';
    $('menuNetTailnet').setAttribute('aria-checked', String(isTailnet));
    $('menuNetTailnet').querySelector('.menu-check').textContent = isTailnet ? '✓' : '';
    $('menuNetSystem').setAttribute('aria-checked', String(!isTailnet));
    $('menuNetSystem').querySelector('.menu-check').textContent = !isTailnet ? '✓' : '';

    const acctGroup = $('menuAccountGroup');
    if (isTailnet && state.tailnet?.account) {
      $('menuAccountLabel').textContent = `Signed in as ${state.tailnet.account}`;
      acctGroup.hidden = false;
    } else {
      $('menuAccountLabel').textContent = '';
      acctGroup.hidden = true;
    }

    $('settingsMenu').hidden = !state.menuOpen;
    $('btnMenu').setAttribute('aria-expanded', String(state.menuOpen));
  }

  function validateHostPassword(a, b) {
    if (!a && !b) return { valid: false, tone: '', text: '' };
    if (a.length < 8) {
      return { valid: false, tone: '', text: `Use at least 8 characters (${8 - a.length} more)` };
    }
    if (!b) return { valid: false, tone: '', text: 'Repeat the password to confirm' };
    if (a !== b) return { valid: false, tone: 'invalid', text: 'The passwords don\u2019t match' };
    return { valid: true, tone: 'valid', text: 'Passwords match' };
  }

  function syncHostPwValidation() {
    const res = validateHostPassword($('hostNewPw').value, $('hostConfirmPw').value);
    const el = $('hostPwValidation');
    el.textContent = res.text;
    el.className = 'pw-validation' + (res.tone ? ' ' + res.tone : '');
    $('btnHostPwSave').disabled = !res.valid;
    return res.valid;
  }

  function formatSessionSub(s) {
    const parts = [];
    const who = s.user || s.source || '';
    if (who) parts.push(who);
    if (s.watching === false) {
      parts.push('paused');
    } else {
      if (typeof s.fps === 'number' && s.fps > 0) parts.push(`${Math.round(s.fps)} fps`);
      if (typeof s.kbps === 'number' && s.kbps > 0) {
        parts.push(s.kbps >= 1000 ? `${(s.kbps / 1000).toFixed(1)} Mbit/s` : `${Math.round(s.kbps)} kbps`);
      }
    }
    return parts.join(' \u00b7 ') || 'Connected';
  }

  function renderHost() {
    const h = state.host;
    const st = String(h.serveState || (h.running ? 'running' : 'off')).toLowerCase();

    $('toggleHostRunning').setAttribute('aria-checked', String(!!h.running));

    const pill = $('hostStatusPill');
    const sub = $('hostMasterSub');
    const notice = $('hostNotice');
    const noticeText = $('hostNoticeText');
    const noticeBtn = $('btnHostNoticeAction');
    notice.className = 'share-notice';
    notice.hidden = true;
    noticeBtn.hidden = true;
    noticeBtn.dataset.openUrl = '';
    noticeBtn.dataset.action = '';

    if (!h.running) {
      pill.textContent = 'Off';
      pill.className = 'pill';
      sub.textContent = 'Turn on to use this PC from another device.';
      if (h.serveError) {
        notice.className = 'share-notice is-error';
        noticeText.textContent = h.serveError;
        notice.hidden = false;
      }
    } else if (st === 'waiting_login' || st === 'needs_login') {
      pill.textContent = 'Sign in to Tailscale';
      pill.className = 'pill pill-warn';
      sub.textContent = 'Sign in to Tailscale to publish this PC\u2019s private address.';
      noticeText.textContent = 'Finish signing in with Tailscale; Darpan carries on by itself.';
      noticeBtn.textContent = 'Sign in';
      noticeBtn.dataset.openUrl = h.authUrl || state.tailnet?.authUrl || '';
      noticeBtn.dataset.action = 'signin';
      noticeBtn.hidden = false;
      notice.hidden = false;
    } else if (st === 'needs_https') {
      pill.textContent = 'Enable HTTPS';
      pill.className = 'pill pill-warn';
      sub.textContent = 'Tailscale asks once to enable HTTPS for your devices.';
      noticeText.textContent = h.serveError || 'Turn on HTTPS in Tailscale once; Darpan finishes by itself.';
      noticeBtn.textContent = 'Enable HTTPS';
      noticeBtn.dataset.openUrl = h.helpUrl || 'https://login.tailscale.com/admin/dns';
      noticeBtn.dataset.action = 'https';
      noticeBtn.hidden = false;
      notice.hidden = false;
    } else if (st === 'starting') {
      pill.textContent = 'Starting\u2026';
      pill.className = 'pill';
      sub.textContent = 'Publishing this PC\u2019s private address\u2026';
    } else if (st === 'error') {
      pill.textContent = 'Error';
      pill.className = 'pill pill-error';
      sub.textContent = 'Sharing ran into a problem.';
      notice.className = 'share-notice is-error';
      noticeText.textContent = h.serveError || 'Could not start sharing on this PC.';
      if (h.helpUrl) {
        noticeBtn.textContent = 'Open help';
        noticeBtn.dataset.openUrl = h.helpUrl;
        noticeBtn.dataset.action = 'help';
        noticeBtn.hidden = false;
      }
      notice.hidden = false;
    } else {
      pill.textContent = 'Sharing';
      pill.className = 'pill pill-good';
      sub.textContent = 'Private over Tailscale \u00b7 0% idle';
    }

    const urlEl = $('hostUrlValue');
    const copyUrlBtn = $('btnHostCopyUrl');
    if (h.url) {
      urlEl.textContent = h.url;
      urlEl.title = h.url;
      urlEl.classList.remove('muted');
      copyUrlBtn.hidden = false;
      copyUrlBtn.disabled = false;
    } else {
      urlEl.textContent = '\u2014';
      urlEl.title = '';
      urlEl.classList.add('muted');
      copyUrlBtn.hidden = true;
      copyUrlBtn.disabled = true;
    }

    const pwEl = $('hostPwValue');
    const revealBtn = $('btnHostReveal');
    const copyPwBtn = $('btnHostCopyPw');
    const hasPw = Boolean(h.hasPassword || state.hostRevealedPassword);
    if (state.hostPasswordRevealed && state.hostRevealedPassword) {
      pwEl.textContent = state.hostRevealedPassword;
      pwEl.classList.remove('muted');
      revealBtn.textContent = 'Hide';
    } else if (hasPw) {
      pwEl.textContent = '\u2022'.repeat(12);
      pwEl.classList.remove('muted');
      revealBtn.textContent = 'Reveal';
    } else {
      pwEl.textContent = 'Not set';
      pwEl.classList.add('muted');
      revealBtn.textContent = 'Reveal';
    }
    revealBtn.disabled = !hasPw;
    copyPwBtn.disabled = !hasPw;

    $('btnHostChangePw').setAttribute('aria-expanded', String(state.hostPwDrawerOpen));
    $('hostPwDrawer').hidden = !state.hostPwDrawerOpen;
    if (state.hostPwDrawerOpen) syncHostPwValidation();

    $('toggleHostAutostart').setAttribute('aria-checked', String(!!h.autostart));

    const sessions = Array.isArray(h.sessions) ? h.sessions : [];
    $('btnHostKickAll').hidden = sessions.length === 0;
    $('hostSessionsEmpty').hidden = sessions.length > 0;
    const sList = $('hostSessionsList');
    sList.hidden = sessions.length === 0;
    sList.textContent = '';

    for (const s of sessions) {
      const row = document.createElement('div');
      row.className = 'session-item';
      row.setAttribute('role', 'listitem');
      row.dataset.sid = String(s.sid ?? '');

      const main = document.createElement('div');
      main.className = 'session-main';

      const dot = document.createElement('span');
      dot.className = 'status-dot' + (s.watching === false ? '' : ' online');
      dot.setAttribute('aria-hidden', 'true');
      main.appendChild(dot);

      const meta = document.createElement('div');
      meta.className = 'session-meta';

      const name = document.createElement('span');
      name.className = 'session-name';
      name.textContent = s.client || 'Unknown device';
      meta.appendChild(name);

      const info = document.createElement('span');
      info.className = 'session-sub tabular';
      info.textContent = formatSessionSub(s);
      meta.appendChild(info);

      main.appendChild(meta);
      row.appendChild(main);

      const kick = document.createElement('button');
      kick.type = 'button';
      kick.className = 'btn btn-sm';
      kick.textContent = 'Disconnect';
      kick.dataset.kickSid = String(s.sid ?? '');
      kick.addEventListener('click', () => {
        DarpanBridge.send({ t: 'host_kick', sid: s.sid });
      });
      row.appendChild(kick);

      sList.appendChild(row);
    }
  }

  function render() {
    DarpanBridge.applyTheme(state.theme);
    $('versionLabel').textContent = state.version ? `v${state.version}` : '';
    const account = $('accountLabel');
    if (state.tailnet?.account) {
      account.textContent = state.tailnet.account;
      account.hidden = false;
    } else {
      account.textContent = '';
      account.hidden = true;
    }

    const canHost = Boolean(state.capabilities?.canHost);
    if (!canHost) state.activeTab = 'connect';
    const isShare = canHost && state.activeTab === 'share';

    $('modeTabs').hidden = !canHost;
    $('tabConnect').setAttribute('aria-selected', String(!isShare));
    $('tabShare').setAttribute('aria-selected', String(isShare));
    $('brandSub').textContent = isShare
      ? 'Use this PC from Mac, Windows or any browser.'
      : 'Your Linux desktop, on this PC.';

    const isTailnet = state.network === 'tailnet';
    const running = tailnetStatusKind() === 'running';
    const showManual = !isShare && (!isTailnet || state.manual);
    const showSignin = !isShare && isTailnet && !running && !state.manual;
    const showComputers = !isShare && isTailnet && running && !state.manual;

    $('tabConnect').setAttribute('aria-controls', showManual ? 'viewManual' : showSignin ? 'viewSignin' : 'viewComputers');

    $('viewSignin').hidden = !showSignin;
    $('viewComputers').hidden = !showComputers;
    $('viewManual').hidden = !showManual;
    $('viewShare').hidden = !isShare;

    const toggle = $('btnToggleManual');
    toggle.hidden = isShare || !isTailnet;
    toggle.textContent = state.manual ? 'Your computers' : 'Other address…';

    if (showSignin) renderSignin();
    if (showComputers) renderComputers();
    if (showManual) renderManualMeta();
    if (isShare) renderHost();
    renderError();
    renderUpdate();
    renderMenu();
    updateLockButtons();
  }

  // Event bindings
  $('btnTailnetLogin').addEventListener('click', () => {
    if (state.tailnet?.authUrl) {
      DarpanBridge.send({ t: 'open_url', url: state.tailnet.authUrl });
    }
    DarpanBridge.send({ t: 'tailnet_login' });
  });

  $('btnUseSystemNet').addEventListener('click', () => {
    setError(null);
    state.manual = false;
    DarpanBridge.send({ t: 'set_network', mode: 'system' });
  });

  $('btnToggleManual').addEventListener('click', () => {
    state.manual = !state.manual;
    setError(null);
    render();
    if (state.manual) $('manualAddress').focus();
  });

  $('manualAddress').addEventListener('input', () => {
    renderManualMeta();
  });

  $('manualRemember').addEventListener('change', () => {
    state.remember = $('manualRemember').checked;
  });

  $('btnManualForget').addEventListener('click', () => {
    const origin = $('btnManualForget').dataset.origin;
    if (origin) DarpanBridge.send({ t: 'forget', origin });
  });

  $('manualForm').addEventListener('submit', (ev) => {
    ev.preventDefault();
    if (isLocked()) return;
    const origin = normalizeOrigin($('manualAddress').value);
    if (!origin) {
      setError({ origin: '', message: 'Enter a computer address.', retryAfter: 0 });
      $('manualAddress').focus();
      return;
    }
    const pw = $('manualPassword').value;
    const match = findComputer(origin);
    const useSaved = !pw && !!(match && match.hasSavedKey);
    if (!pw && !useSaved) {
      setError({ origin, message: 'Enter the password.', retryAfter: 0 });
      $('manualPassword').focus();
      return;
    }
    setError(null);
    DarpanBridge.send({
      t: 'connect',
      origin,
      password: pw,
      useSaved,
      remember: $('manualRemember').checked,
    });
  });

  $('btnInstallUpdate').addEventListener('click', () => {
    DarpanBridge.send({ t: 'install_update' });
  });

  $('btnMenu').addEventListener('click', (ev) => {
    ev.stopPropagation();
    state.menuOpen = !state.menuOpen;
    renderMenu();
  });

  $('menuNetTailnet').addEventListener('click', () => {
    state.menuOpen = false;
    state.manual = false;
    renderMenu();
    DarpanBridge.send({ t: 'set_network', mode: 'tailnet' });
  });

  $('menuNetSystem').addEventListener('click', () => {
    state.menuOpen = false;
    renderMenu();
    DarpanBridge.send({ t: 'set_network', mode: 'system' });
  });

  $('menuLogout').addEventListener('click', () => {
    state.menuOpen = false;
    renderMenu();
    DarpanBridge.send({ t: 'tailnet_logout' });
  });

  $('menuCheckUpdate').addEventListener('click', () => {
    state.menuOpen = false;
    renderMenu();
    DarpanBridge.send({ t: 'check_update' });
  });

  // Mode tab switching
  function selectTab(tab) {
    if (tab === 'share' && !state.capabilities?.canHost) return;
    if (state.activeTab === tab) return;
    state.activeTab = tab;
    render();
  }

  $('tabConnect').addEventListener('click', () => selectTab('connect'));
  $('tabShare').addEventListener('click', () => selectTab('share'));
  $('modeTabs').addEventListener('keydown', (ev) => {
    if (ev.key === 'ArrowLeft' || ev.key === 'ArrowRight') {
      ev.preventDefault();
      const next = state.activeTab === 'connect' ? 'share' : 'connect';
      selectTab(next);
      $(next === 'share' ? 'tabShare' : 'tabConnect').focus();
    }
  });

  // Share this PC event bindings
  $('toggleHostRunning').addEventListener('click', () => {
    DarpanBridge.send({ t: state.host.running ? 'host_stop' : 'host_start' });
  });

  $('btnHostNoticeAction').addEventListener('click', () => {
    const btn = $('btnHostNoticeAction');
    const url = btn.dataset.openUrl;
    if (url) {
      DarpanBridge.send({ t: 'host_open_url', url });
    } else if (btn.dataset.action === 'signin') {
      DarpanBridge.send({ t: 'tailnet_login' });
    }
  });

  $('btnHostCopyUrl').addEventListener('click', () => {
    const url = state.host.url;
    if (!url) return;
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(url).catch(() => {});
    }
    const btn = $('btnHostCopyUrl');
    btn.textContent = 'Copied';
    if (state.hostCopyTimer) clearTimeout(state.hostCopyTimer);
    state.hostCopyTimer = setTimeout(() => {
      state.hostCopyTimer = null;
      btn.textContent = 'Copy';
    }, 1500);
  });

  $('btnHostReveal').addEventListener('click', () => {
    if (state.hostPasswordRevealed && state.hostRevealedPassword) {
      state.hostPasswordRevealed = false;
      state.hostRevealedPassword = '';
      renderHost();
      return;
    }
    state.hostPasswordRevealed = true;
    DarpanBridge.send({ t: 'host_reveal_password' });
  });

  $('btnHostCopyPw').addEventListener('click', () => {
    DarpanBridge.send({ t: 'host_copy_password' });
    const btn = $('btnHostCopyPw');
    btn.textContent = 'Copied';
    if (state.hostPwCopyTimer) clearTimeout(state.hostPwCopyTimer);
    state.hostPwCopyTimer = setTimeout(() => {
      state.hostPwCopyTimer = null;
      btn.textContent = 'Copy';
    }, 1500);
  });

  $('btnHostGenPw').addEventListener('click', () => {
    state.hostPasswordRevealed = false;
    state.hostRevealedPassword = '';
    renderHost();
    DarpanBridge.send({ t: 'host_generate_password' });
  });

  function closeHostPwDrawer() {
    state.hostPwDrawerOpen = false;
    $('hostNewPw').value = '';
    $('hostConfirmPw').value = '';
    syncHostPwValidation();
    renderHost();
  }

  $('btnHostChangePw').addEventListener('click', () => {
    if (state.hostPwDrawerOpen) {
      closeHostPwDrawer();
      return;
    }
    state.hostPwDrawerOpen = true;
    renderHost();
    $('hostNewPw').focus();
  });

  $('btnHostPwCancel').addEventListener('click', () => {
    closeHostPwDrawer();
    $('btnHostChangePw').focus();
  });

  $('hostNewPw').addEventListener('input', syncHostPwValidation);
  $('hostConfirmPw').addEventListener('input', syncHostPwValidation);

  $('hostPwDrawer').addEventListener('submit', (ev) => {
    ev.preventDefault();
    if (!syncHostPwValidation()) return;
    const pw = $('hostNewPw').value;
    state.hostPasswordRevealed = false;
    state.hostRevealedPassword = '';
    DarpanBridge.send({ t: 'host_set_password', password: pw });
    closeHostPwDrawer();
  });

  $('toggleHostAutostart').addEventListener('click', () => {
    DarpanBridge.send({ t: 'host_set_autostart', enabled: !state.host.autostart });
  });

  $('btnHostKickAll').addEventListener('click', () => {
    DarpanBridge.send({ t: 'host_kick', sid: null });
  });

  document.addEventListener('click', (ev) => {
    if (state.menuOpen && !$('settingsMenu').contains(ev.target) && ev.target !== $('btnMenu')) {
      state.menuOpen = false;
      renderMenu();
    }
  });

  document.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') {
      if (state.menuOpen) {
        state.menuOpen = false;
        renderMenu();
        $('btnMenu').focus();
      } else if (state.activeTab === 'share' && state.hostPwDrawerOpen) {
        closeHostPwDrawer();
        $('btnHostChangePw').focus();
      } else if (state.passwordOrigin || state.renameOrigin) {
        state.passwordOrigin = null;
        state.renameOrigin = null;
        renderComputers();
      }
      return;
    }
    if ((ev.key === 'ArrowDown' || ev.key === 'ArrowUp') && !$('viewComputers').hidden) {
      const rows = Array.from(document.querySelectorAll('#computersList .comp-main'));
      const idx = rows.indexOf(document.activeElement);
      if (idx !== -1) {
        ev.preventDefault();
        const next = ev.key === 'ArrowDown' ? (idx + 1) % rows.length : (idx - 1 + rows.length) % rows.length;
        rows[next].focus();
      }
    }
  });

  // Incoming host messages
  DarpanBridge.onMessage((msg) => {
    if (msg.t === 'state') {
      if (typeof msg.version === 'string') state.version = msg.version;
      if (typeof msg.theme === 'string') state.theme = msg.theme;
      if (msg.network === 'tailnet' || msg.network === 'system') state.network = msg.network;
      if (msg.tailnet && typeof msg.tailnet === 'object') {
        state.tailnet = { state: 'starting', authUrl: '', account: '', device: '', error: '', ...msg.tailnet };
      }
      if (Array.isArray(msg.computers)) {
        state.computers = msg.computers;
        if (state.passwordOrigin) {
          const c = findComputer(state.passwordOrigin);
          if (!c || c.hasSavedKey || c.connected) state.passwordOrigin = null;
        }
        if (state.renameOrigin && !findComputer(state.renameOrigin)) state.renameOrigin = null;
      }
      if ('update' in msg) state.update = msg.update;
      if (msg.capabilities && typeof msg.capabilities === 'object') {
        state.capabilities = { canHost: Boolean(msg.capabilities.canHost) };
        if (!state.capabilities.canHost) state.activeTab = 'connect';
      }
      if (msg.host && typeof msg.host === 'object') {
        const h = msg.host;
        state.host = {
          installed: Boolean(h.installed),
          running: Boolean(h.running),
          serveState: typeof h.serveState === 'string' ? h.serveState : (h.running ? 'running' : 'off'),
          url: typeof h.url === 'string' ? h.url : '',
          serveError: typeof h.serveError === 'string' ? h.serveError : '',
          helpUrl: typeof h.helpUrl === 'string' ? h.helpUrl : '',
          authUrl: typeof h.authUrl === 'string' ? h.authUrl : '',
          hasPassword: Boolean(h.hasPassword),
          autostart: Boolean(h.autostart),
          sessions: Array.isArray(h.sessions) ? h.sessions : [],
        };
        if ('password' in h) {
          if (typeof h.password === 'string' && h.password.length > 0) {
            state.hostRevealedPassword = h.password;
            state.hostPasswordRevealed = true;
          } else {
            state.hostRevealedPassword = '';
            state.hostPasswordRevealed = false;
          }
        } else if (!state.host.hasPassword) {
          state.hostRevealedPassword = '';
          state.hostPasswordRevealed = false;
        }
      }
      render();
    } else if (msg.t === 'connect_error') {
      if (msg.message === '') {
        setError(null);
      } else {
        setError({
          origin: msg.origin || '',
          message: msg.message == null ? 'Could not connect.' : String(msg.message),
          retryAfter: Number(msg.retryAfter) || 0,
        });
      }
    }
  });

  render();
  DarpanBridge.send({ t: 'init' });
})();
