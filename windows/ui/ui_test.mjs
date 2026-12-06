// Headless Chromium CDP test suite for Windows Fluent Connect & Files dialogs.
// Zero npm dependencies: uses Node's built-in HTTP server and WebSocket client.
//   node windows/ui/ui_test.mjs
import { spawn, spawnSync } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, extname, join, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

const UI_DIR = resolve(dirname(fileURLToPath(import.meta.url)));
const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.js': 'application/javascript; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
};

function findChrome() {
  if (process.env.CHROME) return process.env.CHROME;
  for (const name of ['google-chrome', 'google-chrome-stable', 'chromium', 'chromium-browser', 'brave-browser']) {
    const r = spawnSync('sh', ['-c', `command -v ${name}`], { encoding: 'utf8' });
    if (r.status === 0 && r.stdout.trim()) return r.stdout.trim();
  }
  const r = spawnSync(
    'sh',
    ['-c', 'ls -d "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux*/chrome "$HOME"/.*/puppeteer/chrome/linux-*/chrome-linux64/chrome 2>/dev/null | tail -1'],
    { encoding: 'utf8' },
  );
  if (r.stdout.trim()) return r.stdout.trim();
  throw new Error('no Chrome/Chromium found: set CHROME=/path/to/chrome');
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];
const ok = (name, cond, detail = '') => {
  results.push(!!cond);
  console.log(`  ${cond ? 'PASS' : 'FAIL'} ${name.padEnd(48)} ${detail}`);
};

function lines(stream, onLine) {
  let buf = '';
  stream.on('data', (d) => {
    buf += d;
    let i;
    while ((i = buf.indexOf('\n')) >= 0) {
      onLine(buf.slice(0, i));
      buf = buf.slice(i + 1);
    }
  });
}

// 1) Local static server for windows/ui/
const server = createServer((req, res) => {
  const clean = (req.url || '/').split('?')[0].replace(/^\/+/, '') || 'connect.html';
  const file = resolve(UI_DIR, clean);
  if (!file.startsWith(UI_DIR + sep)) {
    res.writeHead(403);
    res.end();
    return;
  }
  try {
    const body = readFileSync(file);
    res.writeHead(200, { 'Content-Type': MIME[extname(file)] || 'application/octet-stream' });
    res.end(body);
  } catch {
    res.writeHead(404);
    res.end('not found');
  }
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const port = server.address().port;
const baseUrl = `http://127.0.0.1:${port}`;

// 2) Headless Chromium
const CHROME = findChrome();
const profile = mkdtempSync(join(tmpdir(), 'darpan-win-ui-'));
const chrome = spawn(
  CHROME,
  [
    '--headless=new',
    '--no-sandbox',
    '--remote-debugging-port=0',
    `--user-data-dir=${profile}`,
    '--no-first-run',
    '--no-default-browser-check',
    '--window-size=900,700',
    'about:blank',
  ],
  { stdio: ['ignore', 'ignore', 'pipe'] },
);

let cleaned = false;
const cleanup = () => {
  if (cleaned) return;
  cleaned = true;
  try { server.close(); } catch {}
  try { chrome.kill('SIGKILL'); } catch {}
  try { rmSync(profile, { recursive: true, force: true, maxRetries: 5 }); } catch {}
};
process.on('exit', cleanup);
process.on('SIGINT', () => process.exit(2));

const wsUrl = await new Promise((resolveUrl, reject) => {
  lines(chrome.stderr, (l) => {
    const m = l.match(/DevTools listening on (ws:\/\/\S+)/);
    if (m) resolveUrl(m[1]);
  });
  setTimeout(() => reject(new Error('chrome did not start')), 20000);
});

// 3) Minimal CDP client
const cdp = new WebSocket(wsUrl);
await new Promise((r) => cdp.addEventListener('open', r, { once: true }));
let msgId = 0;
const waiters = new Map();
const pageErrors = [];
cdp.addEventListener('message', (ev) => {
  const m = JSON.parse(ev.data);
  if (m.id && waiters.has(m.id)) {
    waiters.get(m.id)(m);
    waiters.delete(m.id);
  } else if (m.method === 'Runtime.exceptionThrown') {
    pageErrors.push(m.params?.exceptionDetails?.text || 'exception');
  } else if (m.method === 'Runtime.consoleAPICalled' && m.params?.type === 'error') {
    pageErrors.push((m.params.args || []).map((a) => a.value || a.description).join(' '));
  }
});
const call = (method, params = {}, sessionId) => new Promise((res, rej) => {
  const id = ++msgId;
  waiters.set(id, (m) => (m.error ? rej(new Error(`${method}: ${m.error.message}`)) : res(m.result)));
  cdp.send(JSON.stringify({ id, method, params, sessionId }));
});

const { targetInfos } = await call('Target.getTargets');
const page = targetInfos.find((t) => t.type === 'page');
const { sessionId: sid } = await call('Target.attachToTarget', { targetId: page.targetId, flatten: true });
await call('Page.enable', {}, sid);
await call('Runtime.enable', {}, sid);

// Install mock bridge before every page load so init messages are captured.
await call('Page.addScriptToEvaluateOnNewDocument', {
  source: `window.__DARPAN_MOCK__ = { sent: [] };`,
}, sid);

const ev = async (expr) => {
  const r = await call('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true }, sid);
  if (r.exceptionDetails) throw new Error(r.exceptionDetails.text + ': ' + (r.exceptionDetails.exception?.description || ''));
  return r.result.value;
};

const navigate = async (file, width, height, dpr = 1) => {
  await call('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: dpr, mobile: false }, sid);
  await call('Page.navigate', { url: `${baseUrl}/${file}` }, sid);
  for (let i = 0; i < 40; i++) {
    const ready = await ev(`document.readyState === 'complete' && typeof window.__darpanReceive === 'function'`);
    if (ready) break;
    await sleep(50);
  }
  await sleep(60);
};

const receive = (msg) => ev(`window.__darpanReceive(${JSON.stringify(msg)}); true`);
const sent = () => ev(`window.__DARPAN_MOCK__.sent`);
const clearSent = () => ev(`window.__DARPAN_MOCK__.sent.length = 0; true`);

// WCAG 2.1 relative luminance & contrast ratio helpers (evaluated in page)
const measureContrastExpr = `((fgSel, bgSel) => {
  function parseRgba(str) {
    const m = String(str).match(/rgba?\\((\\d+),\\s*(\\d+),\\s*(\\d+)(?:,\\s*([\\d.]+))?\\)/);
    if (!m) return [0, 0, 0, 1];
    return [+m[1], +m[2], +m[3], m[4] === undefined ? 1 : +m[4]];
  }
  function blend(fg, bg) {
    const a = fg[3];
    return [
      fg[0] * a + bg[0] * (1 - a),
      fg[1] * a + bg[1] * (1 - a),
      fg[2] * a + bg[2] * (1 - a),
      1,
    ];
  }
  function effectiveBg(el) {
    const chain = [];
    for (let cur = el; cur; cur = cur.parentElement) chain.push(cur);
    let col = parseRgba(getComputedStyle(document.documentElement).backgroundColor);
    for (let i = chain.length - 1; i >= 0; i--) {
      const bg = parseRgba(getComputedStyle(chain[i]).backgroundColor);
      if (bg[3] > 0) col = blend(bg, col);
    }
    return col;
  }
  function lum([r, g, b]) {
    const f = (v) => {
      const s = v / 255;
      return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
    };
    return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
  }
  const el = document.querySelector(fgSel);
  if (!el) return null;
  const bg = bgSel ? effectiveBg(document.querySelector(bgSel)) : effectiveBg(el);
  const fg = blend(parseRgba(getComputedStyle(el).color), bg);
  const l1 = Math.max(lum(fg), lum(bg));
  const l2 = Math.min(lum(fg), lum(bg));
  return +((l1 + 0.05) / (l2 + 0.05)).toFixed(2);
})`;

const maybeShot = async (name) => {
  if (!process.env.DARPAN_UI_SHOTS) return;
  const { data } = await call('Page.captureScreenshot', { format: 'png' }, sid);
  writeFileSync(join(process.env.DARPAN_UI_SHOTS, `${name}.png`), Buffer.from(data, 'base64'));
};

try {
  // =========================================================================
  // PART 1: Connect Dialog (connect.html)
  // =========================================================================
  console.log('Connect dialog:');
  await navigate('connect.html', 440, 640, 1);

  const initMsgs = await sent();
  ok('connect sends init on load', initMsgs.length === 1 && initMsgs[0].t === 'init', JSON.stringify(initMsgs));

  // 1a) Onboarding / needs_login state
  await clearSent();
  await receive({
    t: 'state',
    version: '1.5.0',
    theme: 'dark',
    network: 'tailnet',
    tailnet: { state: 'needs_login', authUrl: 'https://login.tailscale.com/a/example', account: '', device: 'darpan-pc' },
    computers: [],
    update: null,
  });
  ok('onboarding view visible on needs_login', await ev(`!document.getElementById('viewSignin').hidden && document.getElementById('viewComputers').hidden`));
  await ev(`document.getElementById('btnTailnetLogin').click()`);
  const loginSent = await sent();
  ok('Sign in sends open_url + tailnet_login',
    loginSent.some((m) => m.t === 'open_url' && m.url === 'https://login.tailscale.com/a/example')
    && loginSent.some((m) => m.t === 'tailnet_login'),
    JSON.stringify(loginSent));

  await clearSent();
  await ev(`document.getElementById('btnUseSystemNet').click()`);
  const sysSent = await sent();
  ok('Use this PC network sends set_network:system', sysSent.some((m) => m.t === 'set_network' && m.mode === 'system'));

  // 1b) Running state with discovered computers + update banner
  await clearSent();
  const runningState = {
    t: 'state',
    version: '1.5.0',
    theme: 'dark',
    network: 'tailnet',
    tailnet: { state: 'running', authUrl: '', account: 'user@example.com', device: 'darpan-pc' },
    computers: [
      { origin: 'https://workstation.example.ts.net', name: 'Workstation', emoji: '🐧', online: true, connected: false, hasSavedKey: true, version: '1.4.10' },
      { origin: 'https://lab.example.ts.net', name: 'Lab Box', emoji: '', online: true, connected: false, hasSavedKey: false, version: '1.4.10' },
      { origin: 'https://studio.example.ts.net', name: 'Studio', emoji: '🖥️', online: false, connected: false, hasSavedKey: true, version: '1.4.10' },
    ],
    update: { available: true, version: '1.5.1', notes: 'Faster Windows decode.' },
  };
  await receive(runningState);
  const compCount = await ev(`document.querySelectorAll('#computersList .comp-item').length`);
  ok('renders 3 computers in running state', compCount === 3, `count=${compCount}`);
  ok('shows saved key indicator & update banner', await ev(`
    document.querySelector('#computersList .comp-item').textContent.includes('Saved key')
    && !document.getElementById('updateBar').hidden
    && document.getElementById('updateTitle').textContent.includes('1.5.1')
  `));

  // One-click connect on saved computer
  await ev(`document.querySelector('#computersList .comp-item:nth-child(1) .comp-main').click()`);
  let msgs = await sent();
  ok('saved computer connects with useSaved:true',
    msgs[0]?.t === 'connect' && msgs[0]?.origin === 'https://workstation.example.ts.net' && msgs[0]?.useSaved === true,
    JSON.stringify(msgs[0]));

  // Unsaved computer opens inline password drawer, preserves draft/focus across SSE state pushes, & submits
  await clearSent();
  await ev(`document.querySelector('#computersList .comp-item:nth-child(2) .comp-main').click()`);
  const pwFocused = await ev(`document.activeElement?.dataset?.pwOrigin === 'https://lab.example.ts.net'`);
  ok('unsaved computer opens & focuses password drawer', pwFocused);
  await ev(`(() => {
    const inp = document.querySelector('[data-pw-origin="https://lab.example.ts.net"]');
    inp.value = 'test-pass-';
    inp.setSelectionRange(10, 10);
  })()`);
  await receive(runningState);
  const pwPreserved = await ev(`(() => {
    const inp = document.querySelector('[data-pw-origin="https://lab.example.ts.net"]');
    return { val: inp?.value, focused: document.activeElement === inp, sel: inp?.selectionStart };
  })()`);
  ok('SSE state push preserves password draft & focus',
    pwPreserved.val === 'test-pass-' && pwPreserved.focused && pwPreserved.sel === 10,
    JSON.stringify(pwPreserved));
  await ev(`(() => {
    const inp = document.querySelector('[data-pw-origin="https://lab.example.ts.net"]');
    inp.value = 'test-pass-123';
    inp.closest('form').requestSubmit();
  })()`);
  msgs = await sent();
  ok('password drawer sends connect payload',
    msgs[0]?.t === 'connect' && msgs[0]?.origin === 'https://lab.example.ts.net' && msgs[0]?.password === 'test-pass-123' && msgs[0]?.useSaved === false && msgs[0]?.remember === true,
    JSON.stringify(msgs[0]));

  // Inline rename & emoji editor focuses name input, survives state pushes, & sends rename IPC
  await clearSent();
  await ev(`document.querySelector('#computersList .comp-item:nth-child(1) [data-action="rename"]').click()`);
  const renameFocused = await ev(`document.activeElement?.dataset?.renameName === 'https://workstation.example.ts.net'`);
  ok('rename button focuses rename name input', renameFocused);
  await ev(`(() => {
    document.querySelector('[data-emoji="🚀"]').click();
    const inp = document.querySelector('[data-rename-name="https://workstation.example.ts.net"]');
    inp.value = 'Main Rig';
    inp.focus();
  })()`);
  await receive(runningState);
  const renamePreserved = await ev(`(() => {
    const n = document.querySelector('[data-rename-name="https://workstation.example.ts.net"]');
    const e = document.querySelector('[data-rename-emoji="https://workstation.example.ts.net"]');
    return { name: n?.value, emoji: e?.value, focused: document.activeElement === n };
  })()`);
  ok('SSE state push preserves rename draft & focus',
    renamePreserved.name === 'Main Rig' && renamePreserved.emoji === '🚀' && renamePreserved.focused,
    JSON.stringify(renamePreserved));
  await ev(`document.querySelector('[data-rename-name="https://workstation.example.ts.net"]').closest('form').requestSubmit()`);
  msgs = await sent();
  ok('inline rename sends rename IPC',
    msgs[0]?.t === 'rename' && msgs[0]?.origin === 'https://workstation.example.ts.net' && msgs[0]?.name === 'Main Rig' && msgs[0]?.emoji === '🚀',
    JSON.stringify(msgs[0]));

  // Forget saved key
  await clearSent();
  await ev(`document.querySelector('#computersList .comp-item:nth-child(1) [data-action="forget"]').click()`);
  msgs = await sent();
  ok('forget button sends forget IPC', msgs[0]?.t === 'forget' && msgs[0]?.origin === 'https://workstation.example.ts.net');

  // Install update
  await clearSent();
  await ev(`document.getElementById('btnInstallUpdate').click()`);
  msgs = await sent();
  ok('Install & Relaunch sends install_update', msgs[0]?.t === 'install_update');

  // Lockout countdown on connect_error
  await receive({ t: 'connect_error', origin: 'https://lab.example.ts.net', message: 'Wrong password.', retryAfter: 3 });
  const lockedNow = await ev(`({
    shown: !document.getElementById('errorBar').hidden,
    text: document.getElementById('errorText').textContent,
    disabled: document.querySelector('#computersList .comp-main').disabled,
  })`);
  ok('connect_error displays countdown & locks connect',
    lockedNow.shown && /Wrong password/.test(lockedNow.text) && /3 s/.test(lockedNow.text) && lockedNow.disabled,
    JSON.stringify(lockedNow));
  await sleep(1150);
  const tickedText = await ev(`document.getElementById('errorText').textContent`);
  ok('lockout countdown ticks down', /2 s/.test(tickedText), tickedText);

  // Clear error cleanly with empty message, and verify omitted tailnet fields reset stale account
  await receive({ t: 'connect_error', origin: '', message: '', retryAfter: 0 });
  ok('empty connect_error clears error bar', await ev(`document.getElementById('errorBar').hidden`));
  await receive({ ...runningState, tailnet: { state: 'needs_login' } });
  ok('omitted tailnet fields clear stale account on logout',
    await ev(`document.getElementById('menuAccountGroup').hidden && document.getElementById('accountLabel').hidden`));
  await receive(runningState);
  await clearSent();
  await ev(`document.getElementById('btnToggleManual').click()`);
  await ev(`
    document.getElementById('manualAddress').value = 'workstation.example.ts.net';
    document.getElementById('manualAddress').dispatchEvent(new Event('input'));
  `);
  ok('manual entry recognizes saved key for typed host',
    await ev(`document.getElementById('manualPassword').placeholder === 'Saved on this PC' && !document.getElementById('btnManualForget').hidden`));
  await ev(`document.getElementById('manualForm').requestSubmit()`);
  msgs = await sent();
  ok('manual entry allows saved-key one-click connect',
    msgs[0]?.t === 'connect' && msgs[0]?.origin === 'https://workstation.example.ts.net' && msgs[0]?.useSaved === true,
    JSON.stringify(msgs[0]));

  await clearSent();
  await ev(`document.getElementById('btnMenu').click()`);
  await ev(`document.getElementById('menuCheckUpdate').click()`);
  await ev(`document.getElementById('btnMenu').click()`);
  await ev(`document.getElementById('menuLogout').click()`);
  msgs = await sent();
  ok('gear menu sends check_update & tailnet_logout',
    msgs.some((m) => m.t === 'check_update') && msgs.some((m) => m.t === 'tailnet_logout'),
    JSON.stringify(msgs));

  // Switch back to computers view for layout/contrast checks across Dark/Light & 100%/150% DPR
  await ev(`document.getElementById('btnToggleManual').click()`);
  for (const theme of ['dark', 'light']) {
    for (const dpr of [1, 1.5]) {
      await call('Emulation.setDeviceMetricsOverride', { width: 440, height: 640, deviceScaleFactor: dpr, mobile: false }, sid);
      await receive({ ...runningState, theme });
      await sleep(160);
      await maybeShot(`connect-${theme}-${dpr}x`);
      const layout = await ev(`(() => {
        const overflow = document.documentElement.scrollWidth > document.documentElement.clientWidth;
        const cPrimary = (${measureContrastExpr})('.brand-title');
        const cSecondary = (${measureContrastExpr})('.comp-sub');
        const cAccent = (${measureContrastExpr})('#btnInstallUpdate');
        return { overflow, cPrimary, cSecondary, cAccent };
      })()`);
      ok(`connect layout & contrast (${theme} ${dpr * 100}% DPR)`,
        !layout.overflow && layout.cPrimary >= 7 && layout.cSecondary >= 4.5 && layout.cAccent >= 4.5,
        JSON.stringify(layout));
    }
  }

  // 1c) "Share this PC" host panel (shown ONLY when capabilities.canHost === true)
  console.log('\nShare this PC tab:');
  await call('Emulation.setDeviceMetricsOverride', { width: 440, height: 680, deviceScaleFactor: 1, mobile: false }, sid);
  ok('Share tab hidden when capabilities.canHost omitted/false',
    await ev(`document.getElementById('modeTabs').hidden && document.getElementById('viewShare').hidden`));

  const hostOffState = {
    ...runningState,
    version: '2.0.0',
    update: null,
    capabilities: { canHost: true },
    host: {
      installed: true,
      running: false,
      serveState: 'off',
      url: '',
      serveError: '',
      helpUrl: '',
      authUrl: '',
      hasPassword: true,
      autostart: false,
      sessions: [],
    },
  };
  await receive(hostOffState);
  ok('Share tab bar visible when capabilities.canHost is true',
    await ev(`!document.getElementById('modeTabs').hidden && document.getElementById('viewShare').hidden`));

  await clearSent();
  await ev(`document.getElementById('tabShare').click()`);
  ok('clicking Share this PC opens host panel & hides manual toggle',
    await ev(`!document.getElementById('viewShare').hidden && document.getElementById('viewComputers').hidden && document.getElementById('btnToggleManual').hidden && document.getElementById('hostStatusPill').textContent === 'Off' && document.getElementById('btnHostCopyUrl').hidden`));

  await ev(`document.getElementById('toggleHostRunning').click()`);
  msgs = await sent();
  ok('master toggle when off sends host_start', msgs[0]?.t === 'host_start', JSON.stringify(msgs));

  // needs_https & waiting_login states with 1-click help/sign-in link
  await clearSent();
  await receive({
    ...hostOffState,
    host: {
      ...hostOffState.host,
      running: true,
      serveState: 'needs_https',
      serveError: 'Enable HTTPS certificates in Tailscale admin.',
      helpUrl: 'https://login.tailscale.com/admin/dns',
    },
  });
  await ev(`document.getElementById('btnHostNoticeAction').click()`);
  msgs = await sent();
  ok('needs_https shows Enable HTTPS pill & sends host_open_url',
    await ev(`document.getElementById('hostStatusPill').textContent === 'Enable HTTPS'`)
    && msgs[0]?.t === 'host_open_url' && msgs[0]?.url === 'https://login.tailscale.com/admin/dns',
    JSON.stringify(msgs));

  await clearSent();
  await receive({
    ...hostOffState,
    host: {
      ...hostOffState.host,
      running: true,
      serveState: 'waiting_login',
      authUrl: 'https://login.tailscale.com/a/host-example',
    },
  });
  await ev(`document.getElementById('btnHostNoticeAction').click()`);
  msgs = await sent();
  ok('waiting_login shows Sign in pill & sends host_open_url',
    await ev(`document.getElementById('hostStatusPill').textContent === 'Sign in to Tailscale'`)
    && msgs[0]?.t === 'host_open_url' && msgs[0]?.url === 'https://login.tailscale.com/a/host-example',
    JSON.stringify(msgs));

  // Running / Sharing state with empty sessions
  const hostSharingState = {
    ...hostOffState,
    host: {
      ...hostOffState.host,
      running: true,
      serveState: 'running',
      url: 'https://darpan-pc.example.ts.net',
      hasPassword: true,
      autostart: false,
      sessions: [],
    },
  };
  await receive(hostSharingState);
  ok('Sharing state shows address, masked password & 0% idle empty state',
    await ev(`
      document.getElementById('hostStatusPill').textContent === 'Sharing'
      && document.getElementById('hostUrlValue').textContent === 'https://darpan-pc.example.ts.net'
      && !document.getElementById('btnHostCopyUrl').hidden
      && document.getElementById('hostPwValue').textContent.includes('•')
      && !document.getElementById('hostSessionsEmpty').hidden
      && document.getElementById('hostSessionsEmpty').textContent.includes('0% idle')
      && document.getElementById('btnHostKickAll').hidden
    `));

  await clearSent();
  await ev(`document.getElementById('toggleHostRunning').click()`);
  await ev(`document.getElementById('toggleHostAutostart').click()`);
  await ev(`document.getElementById('btnHostCopyPw').click()`);
  await ev(`document.getElementById('btnHostGenPw').click()`);
  msgs = await sent();
  ok('host controls send host_stop, host_set_autostart, host_copy_password, host_generate_password',
    msgs.some((m) => m.t === 'host_stop')
    && msgs.some((m) => m.t === 'host_set_autostart' && m.enabled === true)
    && msgs.some((m) => m.t === 'host_copy_password')
    && msgs.some((m) => m.t === 'host_generate_password'),
    JSON.stringify(msgs));

  // Reveal password round-trip + survives SSE push omitting password + Hide masks it again
  await clearSent();
  await ev(`document.getElementById('btnHostReveal').click()`);
  msgs = await sent();
  await receive({ ...hostSharingState, host: { ...hostSharingState.host, password: 'amber-river-72' } });
  const revealedText = await ev(`document.getElementById('hostPwValue').textContent`);
  await receive(hostSharingState); // SSE tick without password field
  const stillRevealed = await ev(`document.getElementById('hostPwValue').textContent`);
  await ev(`document.getElementById('btnHostReveal').click()`);
  const maskedAgain = await ev(`document.getElementById('hostPwValue').textContent`);
  ok('host_reveal_password reveals, survives SSE tick, and Hide re-masks',
    msgs[0]?.t === 'host_reveal_password' && revealedText === 'amber-river-72'
    && stillRevealed === 'amber-river-72' && maskedAgain.includes('•'),
    JSON.stringify({ msgs, revealedText, stillRevealed, maskedAgain }));

  // Change password drawer: live validation, SSE draft/focus preservation, & submit
  await clearSent();
  await ev(`document.getElementById('btnHostChangePw').click()`);
  await ev(`(() => {
    const a = document.getElementById('hostNewPw');
    const b = document.getElementById('hostConfirmPw');
    a.value = 'short';
    a.dispatchEvent(new Event('input'));
    b.value = '';
    b.dispatchEvent(new Event('input'));
  })()`);
  const shortInvalid = await ev(`document.getElementById('btnHostPwSave').disabled && /8 characters/.test(document.getElementById('hostPwValidation').textContent)`);
  await ev(`(() => {
    const a = document.getElementById('hostNewPw');
    const b = document.getElementById('hostConfirmPw');
    a.value = 'cedar-brook-9';
    a.dispatchEvent(new Event('input'));
    b.value = 'cedar-brook-';
    b.dispatchEvent(new Event('input'));
    b.focus();
    b.setSelectionRange(12, 12);
  })()`);
  const mismatchInvalid = await ev(`document.getElementById('btnHostPwSave').disabled && /match/i.test(document.getElementById('hostPwValidation').textContent)`);
  await receive(hostSharingState); // incoming SSE state push while typing
  const hostDraft = await ev(`(() => {
    const a = document.getElementById('hostNewPw');
    const b = document.getElementById('hostConfirmPw');
    return { a: a.value, b: b.value, focused: document.activeElement === b, sel: b.selectionStart };
  })()`);
  ok('change password validates live & preserves draft/focus across SSE pushes',
    shortInvalid && mismatchInvalid && hostDraft.a === 'cedar-brook-9' && hostDraft.b === 'cedar-brook-' && hostDraft.focused && hostDraft.sel === 12,
    JSON.stringify({ shortInvalid, mismatchInvalid, hostDraft }));

  await ev(`(() => {
    const b = document.getElementById('hostConfirmPw');
    b.value = 'cedar-brook-9';
    b.dispatchEvent(new Event('input'));
    document.getElementById('hostPwDrawer').requestSubmit();
  })()`);
  msgs = await sent();
  ok('valid password submit sends host_set_password & closes drawer',
    msgs[0]?.t === 'host_set_password' && msgs[0]?.password === 'cedar-brook-9'
    && await ev(`document.getElementById('hostPwDrawer').hidden && document.getElementById('hostNewPw').value === ''`),
    JSON.stringify(msgs));

  // Active sessions rendering, tabular-nums, per-viewer kick, & Disconnect all
  const hostActiveState = {
    ...hostSharingState,
    host: {
      ...hostSharingState.host,
      autostart: true,
      sessions: [
        { sid: 's1', client: 'MacBook Pro', user: 'alex@example.com', source: '192.0.2.10', watching: true, fps: 60, kbps: 14200 },
        { sid: 's2', client: 'Chrome on iPad', user: 'alex@example.com', source: '192.0.2.11', watching: false, fps: 0, kbps: 0 },
      ],
    },
  };
  await clearSent();
  await receive(hostActiveState);
  const sessOk = await ev(`(() => {
    const items = document.querySelectorAll('#hostSessionsList .session-item');
    const sub = items[0]?.querySelector('.session-sub');
    const tabular = sub ? getComputedStyle(sub).fontVariantNumeric.includes('tabular-nums') : false;
    return {
      count: items.length,
      text0: sub?.textContent || '',
      text1: items[1]?.querySelector('.session-sub')?.textContent || '',
      tabular,
      kickAllShown: !document.getElementById('btnHostKickAll').hidden,
    };
  })()`);
  await ev(`document.querySelector('[data-kick-sid="s1"]').click()`);
  await ev(`document.getElementById('btnHostKickAll').click()`);
  msgs = await sent();
  ok('active sessions render tabular metrics & send host_kick (single & all)',
    sessOk.count === 2 && /60 fps/.test(sessOk.text0) && /14\.2 Mbit\/s/.test(sessOk.text0)
    && /paused/.test(sessOk.text1) && sessOk.tabular && sessOk.kickAllShown
    && msgs[0]?.t === 'host_kick' && msgs[0]?.sid === 's1'
    && msgs[1]?.t === 'host_kick' && msgs[1]?.sid === null,
    JSON.stringify({ sessOk, msgs }));

  // Share tab layout & contrast across Dark/Light & 100%/150% DPR
  for (const theme of ['dark', 'light']) {
    for (const dpr of [1, 1.5]) {
      await call('Emulation.setDeviceMetricsOverride', { width: 440, height: 700, deviceScaleFactor: dpr, mobile: false }, sid);
      await receive({ ...hostActiveState, theme });
      await sleep(160);
      await maybeShot(`share-${theme}-${dpr}x`);
      const layout = await ev(`(() => {
        const overflow = document.documentElement.scrollWidth > document.documentElement.clientWidth;
        const cTitle = (${measureContrastExpr})('.setting-title');
        const cSub = (${measureContrastExpr})('.setting-sub');
        const cPill = (${measureContrastExpr})('#hostStatusPill');
        return { overflow, cTitle, cSub, cPill };
      })()`);
      ok(`share layout & contrast (${theme} ${dpr * 100}% DPR)`,
        !layout.overflow && layout.cTitle >= 7 && layout.cSub >= 4.5 && layout.cPill >= 4.5,
        JSON.stringify(layout));
    }
  }

  // =========================================================================
  // PART 2: Dual-Pane Files Dialog (files.html)
  // =========================================================================
  console.log('\nFiles dialog:');
  await navigate('files.html', 820, 560, 1);

  const filesInit = await sent();
  ok('files sends files_init on load', filesInit.length === 1 && filesInit[0].t === 'files_init', JSON.stringify(filesInit));

  await clearSent();
  const sampleFilesState = {
    t: 'files_state',
    hostName: 'workstation',
    theme: 'dark',
    localPath: 'C:\\Users\\demo\\Documents',
    remotePath: '/srv/demo/Projects',
    localEntries: [
      { name: 'notes.txt', kind: 'f', size: 2048, modified: '2026-10-01T12:00:00Z' },
      { name: 'Alpha', kind: 'd', size: 0, modified: '2026-10-02T09:00:00Z' },
      { name: 'archive.zip', kind: 'f', size: 15_728_640, modified: '2026-09-20T08:30:00Z' },
      { name: '.env', kind: 'f', size: 128, modified: '2026-10-03T10:00:00Z' },
    ],
    remoteEntries: [
      { name: 'build', kind: 'Directory', size: 0, modified: '2026-10-04T15:00:00Z' },
      { name: 'README.md', kind: 'File', size: 4096, modified: '2026-10-03T11:00:00Z' },
      { name: 'video.mp4', kind: 'File', size: 52_428_800, modified: '2026-10-05T14:00:00Z' },
    ],
    transfers: [
      { id: 1, name: 'archive.zip', dir: 'upload', done: 7_864_320, total: 15_728_640, state: 'running', error: '' },
      { id: 2, name: 'README.md', dir: 'download', done: 4096, total: 4096, state: 'done', error: '' },
    ],
  };
  await receive(sampleFilesState);

  const localOrder = await ev(`[...document.querySelectorAll('#listLocal .file-row')].map(r => r.dataset.name)`);
  ok('local pane lists folders first & hides dotfiles',
    JSON.stringify(localOrder) === JSON.stringify(['Alpha', 'archive.zip', 'notes.txt']),
    JSON.stringify(localOrder));

  const crumbs = await ev(`({
    local: [...document.querySelectorAll('#crumbsLocal .crumb')].map(b => b.textContent),
    remote: [...document.querySelectorAll('#crumbsRemote .crumb')].map(b => b.textContent),
  })`);
  ok('breadcrumbs render Windows & POSIX paths',
    JSON.stringify(crumbs.local) === JSON.stringify(['C:\\', 'Users', 'demo', 'Documents'])
    && JSON.stringify(crumbs.remote) === JSON.stringify(['/', 'srv', 'demo', 'Projects']),
    JSON.stringify(crumbs));

  // Sorting by size keeps folders first
  await ev(`document.querySelector('.col-btn[data-side="local"][data-sort="size"]').click()`);
  const bySizeAsc = await ev(`[...document.querySelectorAll('#listLocal .file-row')].map(r => r.dataset.name)`);
  await ev(`document.querySelector('.col-btn[data-side="local"][data-sort="size"]').click()`);
  const bySizeDesc = await ev(`[...document.querySelectorAll('#listLocal .file-row')].map(r => r.dataset.name)`);
  ok('column sort toggles asc/desc with folders first',
    JSON.stringify(bySizeAsc) === JSON.stringify(['Alpha', 'notes.txt', 'archive.zip'])
    && JSON.stringify(bySizeDesc) === JSON.stringify(['Alpha', 'archive.zip', 'notes.txt']),
    JSON.stringify({ bySizeAsc, bySizeDesc }));

  // Show hidden toggle
  await clearSent();
  await ev(`document.getElementById('hiddenLocal').click()`);
  msgs = await sent();
  const withHidden = await ev(`[...document.querySelectorAll('#listLocal .file-row')].map(r => r.dataset.name)`);
  ok('Show hidden sends list & reveals dotfiles',
    msgs[0]?.t === 'list' && msgs[0]?.side === 'local' && msgs[0]?.showHidden === true && withHidden.includes('.env'),
    JSON.stringify(msgs[0]));

  // Breadcrumb navigation & Up button (drive, POSIX, and UNC network share paths)
  await clearSent();
  await ev(`document.querySelector('#crumbsRemote .crumb:nth-child(3)').click()`);
  await ev(`document.querySelector('button[data-side="local"][data-act="up"]').click()`);
  msgs = await sent();
  ok('breadcrumb & Up send list with parent paths',
    msgs[0]?.t === 'list' && msgs[0]?.side === 'remote' && msgs[0]?.path === '/srv'
    && msgs[1]?.t === 'list' && msgs[1]?.side === 'local' && msgs[1]?.path === 'C:\\Users\\demo',
    JSON.stringify(msgs));

  await clearSent();
  await receive({ ...sampleFilesState, localPath: '\\\\fileserver\\share\\folder\\sub' });
  const uncCrumbs = await ev(`[...document.querySelectorAll('#crumbsLocal .crumb')].map(b => b.textContent)`);
  await ev(`document.querySelector('#crumbsLocal .crumb:nth-child(1)').click()`);
  await ev(`document.querySelector('button[data-side="local"][data-act="up"]').click()`);
  msgs = await sent();
  await receive({ ...sampleFilesState, localPath: '\\\\fileserver\\share' });
  const uncRootUpDisabled = await ev(`document.querySelector('button[data-side="local"][data-act="up"]').disabled`);
  ok('UNC breadcrumbs & Up preserve \\\\server\\share prefix',
    JSON.stringify(uncCrumbs) === JSON.stringify(['\\\\fileserver\\share', 'folder', 'sub'])
    && msgs[0]?.path === '\\\\fileserver\\share'
    && msgs[1]?.path === '\\\\fileserver\\share\\folder'
    && uncRootUpDisabled,
    JSON.stringify({ uncCrumbs, msgs, uncRootUpDisabled }));
  await receive(sampleFilesState);

  // New folder modal
  await clearSent();
  await ev(`document.querySelector('button[data-side="remote"][data-act="mkdir"]').click()`);
  await ev(`
    document.getElementById('mkdirInput').value = 'releases';
    document.getElementById('mkdirForm').requestSubmit();
  `);
  msgs = await sent();
  ok('New folder sends mkdir with joined path',
    msgs[0]?.t === 'mkdir' && msgs[0]?.side === 'remote' && msgs[0]?.path === '/srv/demo/Projects/releases',
    JSON.stringify(msgs[0]));

  // Multi-select + Send (upload)
  await clearSent();
  await ev(`(() => {
    const rows = document.querySelectorAll('#listLocal .file-row');
    rows[1].click();
    rows[2].dispatchEvent(new MouseEvent('click', { ctrlKey: true, bubbles: true }));
    document.getElementById('btnUpload').click();
  })()`);
  msgs = await sent();
  ok('multi-select Upload sends transfer IPC',
    msgs[0]?.t === 'transfer' && msgs[0]?.dir === 'upload' && msgs[0]?.items?.length === 2
    && msgs[0]?.destDir === '/srv/demo/Projects' && msgs[0]?.conflict === 'ask',
    JSON.stringify(msgs[0]));

  // Receive (download)
  await clearSent();
  await ev(`
    document.querySelector('#listRemote .file-row[data-name="video.mp4"]').click();
    document.getElementById('btnDownload').click();
  `);
  msgs = await sent();
  ok('Receive sends download transfer IPC',
    msgs[0]?.t === 'transfer' && msgs[0]?.dir === 'download'
    && JSON.stringify(msgs[0]?.items) === JSON.stringify(['/srv/demo/Projects/video.mp4'])
    && msgs[0]?.destDir === 'C:\\Users\\demo\\Documents',
    JSON.stringify(msgs[0]));

  // Drag-and-drop local -> remote
  await clearSent();
  await ev(`(() => {
    const dt = new DataTransfer();
    const src = document.querySelector('#listLocal .file-row[data-name="notes.txt"]');
    src.dispatchEvent(new DragEvent('dragstart', { dataTransfer: dt, bubbles: true }));
    const target = document.querySelector('#paneRemote .table-wrap');
    target.dispatchEvent(new DragEvent('dragover', { dataTransfer: dt, bubbles: true, cancelable: true }));
    target.dispatchEvent(new DragEvent('drop', { dataTransfer: dt, bubbles: true, cancelable: true }));
    src.dispatchEvent(new DragEvent('dragend', { bubbles: true }));
  })()`);
  msgs = await sent();
  ok('drag local → remote sends upload transfer',
    msgs[0]?.t === 'transfer' && msgs[0]?.dir === 'upload' && msgs[0]?.destDir === '/srv/demo/Projects',
    JSON.stringify(msgs[0]));

  // Conflict modal: queue an unrelated download (B) after upload (A), then resolve A's conflict
  await clearSent();
  await ev(`
    document.querySelector('#listRemote .file-row[data-name="video.mp4"]').click();
    document.getElementById('btnDownload').click();
  `);
  await clearSent();
  await receive({ t: 'conflict', transferId: 1, name: 'archive.zip', destPath: '/srv/demo/Projects/archive.zip' });
  ok('conflict message opens dialog', await ev(`!document.getElementById('conflictModal').hidden && document.getElementById('conflictBody').textContent.includes('archive.zip')`));
  await ev(`document.querySelector('#conflictModal [data-conflict="rename"]').click()`);
  msgs = await sent();
  ok('conflict Keep both sends matching transfer request',
    msgs[0]?.t === 'transfer' && msgs[0]?.dir === 'upload' && msgs[0]?.conflict === 'rename' && msgs[0]?.transferId === 1
    && msgs[0]?.destDir === '/srv/demo/Projects'
    && Array.isArray(msgs[0]?.items) && msgs[0].items.includes('C:\\Users\\demo\\Documents\\archive.zip')
    && !msgs[0].items.some((p) => p.includes('video.mp4'))
    && await ev(`document.getElementById('conflictModal').hidden`),
    JSON.stringify(msgs[0]));

  // Transfer queue cancel & clear finished
  await clearSent();
  await ev(`document.querySelector('.xfer-row[data-transfer-id="1"] .xfer-cancel').click()`);
  await ev(`document.getElementById('btnClearFinished').click()`);
  msgs = await sent();
  ok('transfer cancel & clear_finished IPC',
    msgs[0]?.t === 'cancel_transfer' && msgs[0]?.id === 1 && msgs[1]?.t === 'clear_finished',
    JSON.stringify(msgs));

  // Tabular-nums check on sizes, dates, transfer percentages
  const tabularOk = await ev(`
    ['.file-size', '.file-mod', '.xfer-status'].every((s) =>
      getComputedStyle(document.querySelector(s)).fontVariantNumeric.includes('tabular-nums'))
  `);
  ok('numeric columns use tabular-nums', tabularOk);

  // Layout, overflow, contrast across Dark/Light, 100%/150% DPR, normal & narrow
  for (const [w, h, label] of [[820, 560, '820x560'], [680, 440, 'narrow 680x440']]) {
    for (const theme of ['dark', 'light']) {
      for (const dpr of [1, 1.5]) {
        await call('Emulation.setDeviceMetricsOverride', { width: w, height: h, deviceScaleFactor: dpr, mobile: false }, sid);
        await receive({ ...sampleFilesState, theme });
        await sleep(160);
        if (w === 820) await maybeShot(`files-${theme}-${dpr}x`);
        const layout = await ev(`(() => {
          const overflow = document.documentElement.scrollWidth > document.documentElement.clientWidth;
          const up = document.getElementById('btnUpload').getBoundingClientRect();
          const dn = document.getElementById('btnDownload').getBoundingClientRect();
          const inBounds = up.right <= innerWidth && dn.right <= innerWidth && up.bottom <= innerHeight && dn.bottom <= innerHeight;
          const cPrimary = (${measureContrastExpr})('.pane-title');
          const cSecondary = (${measureContrastExpr})('.file-size');
          const cAccent = (${measureContrastExpr})('#btnUpload');
          return { overflow, inBounds, cPrimary, cSecondary, cAccent };
        })()`);
        ok(`files layout & contrast (${label} ${theme} ${dpr * 100}%)`,
          !layout.overflow && layout.inBounds && layout.cPrimary >= 7 && layout.cSecondary >= 4.5 && layout.cAccent >= 4.5,
          JSON.stringify(layout));
      }
    }
  }

  ok('zero JS runtime/console errors', pageErrors.length === 0, pageErrors.join(' | '));
} catch (err) {
  ok('test runner crashed', false, err.stack || String(err));
}

console.log('\nRESULT:', results.every(Boolean) ? `ALL PASS (${results.length} checks)` : `FAILURES (${results.filter((x) => !x).length} of ${results.length})`);
cdp.close();
cleanup();
process.exit(results.every(Boolean) ? 0 : 1);
