/* Darpan for Windows — Thin WebView2 IPC adapter with mock hook for headless testing. */
(() => {
  'use strict';

  const listeners = new Set();
  const hasWebView = !!(window.chrome && window.chrome.webview && typeof window.chrome.webview.postMessage === 'function');

  // Transparent root for native Windows 11 Mica inside WebView2; opaque Fluent fallback in browser preview.
  document.documentElement.dataset.backdrop = hasWebView ? 'mica' : 'solid';

  function parsePayload(raw) {
    if (typeof raw === 'string') {
      try { return JSON.parse(raw); } catch { return null; }
    }
    return raw && typeof raw === 'object' ? raw : null;
  }

  function dispatch(raw) {
    const msg = parsePayload(raw);
    if (!msg) return;
    for (const fn of listeners) {
      try { fn(msg); } catch (err) { console.error('DarpanBridge listener error:', err); }
    }
  }

  if (hasWebView) {
    window.chrome.webview.addEventListener('message', (ev) => dispatch(ev.data));
  }

  function applyTheme(theme) {
    if (theme === 'dark' || theme === 'light') {
      document.documentElement.dataset.theme = theme;
    } else {
      const light = window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches;
      document.documentElement.dataset.theme = light ? 'light' : 'dark';
    }
  }

  function send(msg) {
    if (!msg || typeof msg !== 'object') return;
    if (window.__DARPAN_MOCK__) {
      if (Array.isArray(window.__DARPAN_MOCK__.sent)) window.__DARPAN_MOCK__.sent.push(msg);
      if (typeof window.__DARPAN_MOCK__.send === 'function') window.__DARPAN_MOCK__.send(msg);
      return;
    }
    if (hasWebView) {
      window.chrome.webview.postMessage(msg);
    }
  }

  function onMessage(fn) {
    listeners.add(fn);
    return () => listeners.delete(fn);
  }

  // Host/test injection point.
  window.__darpanReceive = dispatch;

  window.DarpanBridge = {
    isWebView: hasWebView,
    send,
    onMessage,
    applyTheme,
  };
})();
