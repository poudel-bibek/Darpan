/* Darpan for Windows — Dual-pane Files controller (frozen IPC contract). */
(() => {
  'use strict';

  const $ = (id) => document.getElementById(id);

  const panes = {
    local: {
      side: 'local',
      path: '',
      home: '',
      entries: [],
      sorted: [],
      selected: new Set(),
      anchor: -1,
      showHidden: false,
      sortBy: 'name',
      sortAsc: true,
    },
    remote: {
      side: 'remote',
      path: '',
      home: '',
      entries: [],
      sorted: [],
      selected: new Set(),
      anchor: -1,
      showHidden: false,
      sortBy: 'name',
      sortAsc: true,
    },
  };

  const state = {
    hostName: '',
    theme: 'dark',
    transfers: [],
    mkdirSide: null,
    conflict: null,                // { transferId, name, destPath }
    transferRequests: new Map(),   // transferId -> { dir, items, destDir }
    pendingRequests: [],           // [{ dir, items, destDir }]
    dragSource: null,              // { side, items }
  };

  function isWinPath(path, side) {
    if (/^[A-Za-z]:[\\/]/.test(path) || path.includes('\\')) return true;
    return side === 'local' && !path.startsWith('/');
  }

  function joinPath(base, name, side) {
    if (!base) return name;
    const sep = isWinPath(base, side) ? '\\' : '/';
    if (base.endsWith('\\') || base.endsWith('/')) return base + name;
    return base + sep + name;
  }

  function baseName(path) {
    const clean = String(path || '').replace(/[\\/]+$/, '');
    const idx = Math.max(clean.lastIndexOf('\\'), clean.lastIndexOf('/'));
    return idx >= 0 ? clean.slice(idx + 1) : clean;
  }

  function parentPath(path, side) {
    if (!path) return '';
    if (isWinPath(path, side)) {
      const clean = path.replace(/\//g, '\\').replace(/\\+$/, '');
      if (/^[A-Za-z]:$/.test(clean)) return clean + '\\';
      if (/^\\\\[^\\]+\\[^\\]+$/.test(clean)) return clean;
      const idx = clean.lastIndexOf('\\');
      if (idx < 0) return clean;
      const up = clean.slice(0, idx);
      return /^[A-Za-z]:$/.test(up) ? up + '\\' : up;
    }
    const clean = path.replace(/\/+$/, '');
    if (!clean || clean === '/') return '/';
    const idx = clean.lastIndexOf('/');
    return idx <= 0 ? '/' : clean.slice(0, idx);
  }

  function isRootPath(path, side) {
    if (!path) return true;
    if (isWinPath(path, side)) {
      const norm = path.trim().replace(/\//g, '\\');
      return /^[A-Za-z]:\\?$/.test(norm) || /^\\\\[^\\]+\\[^\\]+\\?$/.test(norm);
    }
    return path === '/';
  }

  function splitCrumbs(path, side) {
    if (!path) return [];
    if (isWinPath(path, side)) {
      const norm = path.replace(/\//g, '\\').replace(/\\+$/, '');
      const out = [];
      let acc = '';
      if (norm.startsWith('\\\\')) {
        const parts = norm.slice(2).split('\\').filter(Boolean);
        if (parts.length >= 2) {
          acc = '\\\\' + parts[0] + '\\' + parts[1];
          out.push({ label: acc, path: acc });
          for (let i = 2; i < parts.length; i++) {
            acc += '\\' + parts[i];
            out.push({ label: parts[i], path: acc });
          }
        } else if (parts.length === 1) {
          acc = '\\\\' + parts[0];
          out.push({ label: acc, path: acc });
        }
        return out;
      }
      const parts = norm.split('\\').filter(Boolean);
      for (let i = 0; i < parts.length; i++) {
        if (i === 0 && /^[A-Za-z]:$/.test(parts[0])) {
          acc = parts[0] + '\\';
          out.push({ label: acc, path: acc });
        } else {
          acc = acc.endsWith('\\') ? acc + parts[i] : acc + '\\' + parts[i];
          out.push({ label: parts[i], path: acc });
        }
      }
      return out;
    }
    const parts = path.split('/').filter(Boolean);
    const out = [{ label: '/', path: '/' }];
    let acc = '';
    for (const part of parts) {
      acc += '/' + part;
      out.push({ label: part, path: acc });
    }
    return out;
  }

  function isDir(e) {
    const k = String(e.kind || '').toLowerCase();
    return k === 'd' || k === 'dir' || k === 'directory' || e.isDir === true || e.dir === true;
  }

  function modifiedMs(e) {
    const raw = e.modified ?? e.mtime ?? 0;
    if (typeof raw === 'number') return raw > 1e11 ? raw : raw * 1000;
    if (typeof raw === 'string' && raw) {
      const t = Date.parse(raw);
      return Number.isNaN(t) ? 0 : t;
    }
    return 0;
  }

  function formatSize(bytes) {
    if (bytes == null || Number.isNaN(Number(bytes))) return '—';
    const b = Number(bytes);
    if (b < 1024) return `${b} B`;
    const units = ['KB', 'MB', 'GB', 'TB'];
    let v = b / 1024;
    let i = 0;
    while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
    return `${v >= 100 ? Math.round(v) : v.toFixed(v >= 10 ? 1 : 2)} ${units[i]}`;
  }

  function formatDate(ms) {
    if (!ms) return '';
    const d = new Date(ms);
    if (Number.isNaN(d.getTime())) return '';
    const now = new Date();
    const sameDay = d.getFullYear() === now.getFullYear()
      && d.getMonth() === now.getMonth()
      && d.getDate() === now.getDate();
    if (sameDay) {
      return d.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
    }
    return d.toLocaleDateString(undefined, { year: 'numeric', month: '2-digit', day: '2-digit' });
  }

  function sortEntries(pane) {
    const visible = pane.showHidden
      ? pane.entries.slice()
      : pane.entries.filter((e) => !String(e.name || '').startsWith('.'));
    const dir = pane.sortAsc ? 1 : -1;
    visible.sort((a, b) => {
      const da = isDir(a) ? 0 : 1;
      const db = isDir(b) ? 0 : 1;
      if (da !== db) return da - db;
      let cmp = 0;
      if (pane.sortBy === 'size') {
        cmp = (Number(a.size) || 0) - (Number(b.size) || 0);
      } else if (pane.sortBy === 'modified') {
        cmp = modifiedMs(a) - modifiedMs(b);
      }
      if (cmp === 0) {
        cmp = String(a.name || '').localeCompare(String(b.name || ''), undefined, { numeric: true, sensitivity: 'base' });
      }
      return cmp * dir;
    });
    pane.sorted = visible;
    const valid = new Set(visible.map((e) => e.name));
    for (const name of Array.from(pane.selected)) {
      if (!valid.has(name)) pane.selected.delete(name);
    }
  }

  function requestList(side, path) {
    const p = panes[side];
    DarpanBridge.send({
      t: 'list',
      side,
      path,
      showHidden: p.showHidden,
    });
  }

  function makeIcon(dir) {
    const ns = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('viewBox', '0 0 16 16');
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', '1.35');
    svg.setAttribute('aria-hidden', 'true');
    svg.classList.add('file-icon');
    if (dir) svg.classList.add('dir');
    const p = document.createElementNS(ns, 'path');
    p.setAttribute('d', dir
      ? 'M2 4.2h4.1l1.3 1.4H14v7.2H2z'
      : 'M4 2.3h5.4l2.8 2.8v8.6H4zM9.2 2.5v2.8h2.8');
    p.setAttribute('stroke-linejoin', 'round');
    if (dir) p.setAttribute('fill', 'currentColor'), p.setAttribute('fill-opacity', '0.18');
    svg.appendChild(p);
    return svg;
  }

  function renderBreadcrumbs(side) {
    const pane = panes[side];
    const cap = side === 'local' ? 'Local' : 'Remote';
    const container = $('crumbs' + cap);
    container.textContent = '';

    const crumbs = splitCrumbs(pane.path, side);
    crumbs.forEach((c, idx) => {
      if (idx > 0) {
        const sep = document.createElement('span');
        sep.className = 'crumb-sep';
        sep.textContent = '›';
        sep.setAttribute('aria-hidden', 'true');
        container.appendChild(sep);
      }
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'crumb' + (idx === crumbs.length - 1 ? ' current' : '');
      btn.textContent = c.label;
      btn.title = c.path;
      btn.addEventListener('click', () => requestList(side, c.path));
      container.appendChild(btn);
    });

    const upBtn = document.querySelector(`button[data-side="${side}"][data-act="up"]`);
    if (upBtn) upBtn.disabled = isRootPath(pane.path, side);
  }

  function renderSortHeaders(side) {
    const pane = panes[side];
    document.querySelectorAll(`.col-btn[data-side="${side}"]`).forEach((btn) => {
      const col = btn.dataset.sort;
      const active = col === pane.sortBy;
      btn.setAttribute('aria-sort', active ? (pane.sortAsc ? 'ascending' : 'descending') : 'none');
      btn.querySelector('.sort-arrow').textContent = active ? (pane.sortAsc ? '▲' : '▼') : '';
    });
  }

  function renderSelectionFooter(side) {
    const pane = panes[side];
    const count = pane.selected.size;
    const cap = side === 'local' ? 'Local' : 'Remote';
    $('sel' + cap).textContent = count > 0 ? `${count} selected` : '';
    if (side === 'local') $('btnUpload').disabled = count === 0;
    else $('btnDownload').disabled = count === 0;
  }

  function renderPane(side) {
    const pane = panes[side];
    sortEntries(pane);
    renderBreadcrumbs(side);
    renderSortHeaders(side);

    const cap = side === 'local' ? 'Local' : 'Remote';
    const list = $('list' + cap);
    list.textContent = '';

    if (!pane.sorted.length) {
      const empty = document.createElement('div');
      empty.className = 'pane-empty';
      empty.textContent = 'This folder is empty.';
      list.appendChild(empty);
      renderSelectionFooter(side);
      return;
    }

    pane.sorted.forEach((entry, idx) => {
      const row = document.createElement('div');
      row.className = 'file-row' + (pane.selected.has(entry.name) ? ' selected' : '');
      row.setAttribute('role', 'option');
      row.setAttribute('aria-selected', String(pane.selected.has(entry.name)));
      row.draggable = true;
      row.dataset.name = entry.name;
      row.dataset.index = String(idx);

      const dir = isDir(entry);
      const nameCell = document.createElement('div');
      nameCell.className = 'file-name';
      nameCell.appendChild(makeIcon(dir));
      const label = document.createElement('span');
      label.textContent = entry.name;
      label.title = entry.name;
      nameCell.appendChild(label);

      const sizeCell = document.createElement('div');
      sizeCell.className = 'file-size tabular';
      sizeCell.textContent = dir ? '—' : formatSize(entry.size);

      const modCell = document.createElement('div');
      modCell.className = 'file-mod tabular';
      modCell.textContent = formatDate(modifiedMs(entry));

      row.append(nameCell, sizeCell, modCell);

      row.addEventListener('click', (ev) => {
        if (ev.shiftKey && pane.anchor >= 0 && pane.anchor < pane.sorted.length) {
          const lo = Math.min(pane.anchor, idx);
          const hi = Math.max(pane.anchor, idx);
          if (!(ev.ctrlKey || ev.metaKey)) pane.selected.clear();
          for (let i = lo; i <= hi; i++) pane.selected.add(pane.sorted[i].name);
        } else if (ev.ctrlKey || ev.metaKey) {
          if (pane.selected.has(entry.name)) pane.selected.delete(entry.name);
          else pane.selected.add(entry.name);
          pane.anchor = idx;
        } else {
          pane.selected.clear();
          pane.selected.add(entry.name);
          pane.anchor = idx;
        }
        syncSelectionClasses(side);
      });

      row.addEventListener('dblclick', () => {
        if (dir) {
          pane.selected.clear();
          pane.anchor = -1;
          requestList(side, joinPath(pane.path, entry.name, side));
        }
      });

      row.addEventListener('dragstart', (ev) => {
        const names = pane.selected.has(entry.name)
          ? Array.from(pane.selected)
          : [entry.name];
        const items = names.map((n) => joinPath(pane.path, n, side));
        state.dragSource = { side, items };
        if (ev.dataTransfer) {
          ev.dataTransfer.effectAllowed = 'copy';
          ev.dataTransfer.setData('application/x-darpan-files', JSON.stringify(state.dragSource));
          ev.dataTransfer.setData('text/plain', names.join('\n'));
        }
      });

      row.addEventListener('dragend', () => {
        state.dragSource = null;
        $('paneLocal').classList.remove('drop-active');
        $('paneRemote').classList.remove('drop-active');
      });

      list.appendChild(row);
    });

    renderSelectionFooter(side);
  }

  function syncSelectionClasses(side) {
    const pane = panes[side];
    const cap = side === 'local' ? 'Local' : 'Remote';
    document.querySelectorAll(`#list${cap} .file-row`).forEach((row) => {
      const sel = pane.selected.has(row.dataset.name);
      row.classList.toggle('selected', sel);
      row.setAttribute('aria-selected', String(sel));
    });
    renderSelectionFooter(side);
  }

  function findPendingRequest(dir, name, destDir) {
    const normDir = (p) => (!p ? '' : p === '/' ? '/' : p.replace(/[\\/]+$/, ''));
    const normDest = normDir(destDir);
    for (let i = state.pendingRequests.length - 1; i >= 0; i--) {
      const req = state.pendingRequests[i];
      if (dir && req.dir !== dir) continue;
      const reqDest = normDir(req.destDir);
      if (normDest && reqDest && reqDest !== normDest) continue;
      if (!name || req.items.some((p) => baseName(p) === name)) return req;
    }
    if (normDest) {
      for (let i = state.pendingRequests.length - 1; i >= 0; i--) {
        const req = state.pendingRequests[i];
        if (dir && req.dir !== dir) continue;
        if (!name || req.items.some((p) => baseName(p) === name)) return req;
      }
    }
    return null;
  }

  function bindTransferRequests(transfers) {
    const liveIds = new Set();
    for (const t of transfers) {
      liveIds.add(t.id);
      if (state.transferRequests.has(t.id)) continue;
      const match = findPendingRequest(t.dir, t.name, '');
      if (match) state.transferRequests.set(t.id, match);
    }
    for (const id of Array.from(state.transferRequests.keys())) {
      if (!liveIds.has(id)) state.transferRequests.delete(id);
    }
  }

  function startTransfer(dir, items, destDir, conflict = 'ask', extra = null) {
    if (!items || !items.length) return;
    const req = { dir, items: items.slice(), destDir };
    if (extra && extra.transferId != null) {
      state.transferRequests.set(extra.transferId, req);
    } else {
      state.pendingRequests.push(req);
      if (state.pendingRequests.length > 32) state.pendingRequests.shift();
    }
    const msg = { t: 'transfer', dir, items, destDir, conflict };
    if (extra && extra.transferId != null) msg.transferId = extra.transferId;
    DarpanBridge.send(msg);
  }

  function isTransferActive(t) {
    const s = String(t.state || '').toLowerCase();
    return s === 'running' || s === 'queued' || s === 'waiting' || s === 'active' || s === 'pending';
  }

  function renderTransfers() {
    const empty = $('xferEmpty');
    const list = $('xferList');
    const summary = $('xferSummary');
    const clearBtn = $('btnClearFinished');
    const items = state.transfers || [];

    const activeCount = items.filter(isTransferActive).length;
    const finishedCount = items.length - activeCount;
    clearBtn.hidden = finishedCount === 0;
    summary.textContent = items.length
      ? (activeCount > 0 ? `${activeCount} active` : `${items.length} finished`)
      : '';

    list.textContent = '';
    if (!items.length) {
      empty.hidden = false;
      list.hidden = true;
      return;
    }
    empty.hidden = true;
    list.hidden = false;

    for (const t of items) {
      const row = document.createElement('div');
      row.className = 'xfer-row';
      row.dataset.transferId = String(t.id);

      const dirEl = document.createElement('span');
      dirEl.className = 'xfer-dir';
      dirEl.textContent = t.dir === 'upload' ? '↑' : '↓';
      dirEl.title = t.dir === 'upload' ? 'Upload to Linux' : 'Download to this PC';

      const nameEl = document.createElement('span');
      nameEl.className = 'xfer-name';
      nameEl.textContent = t.name;
      nameEl.title = t.name;

      const barWrap = document.createElement('div');
      barWrap.className = 'xfer-bar-wrap';
      const bar = document.createElement('div');
      const st = String(t.state || '').toLowerCase();
      const total = Number(t.total) || 0;
      const done = Number(t.done) || 0;
      const pct = total > 0 ? Math.min(100, Math.round((done / total) * 100)) : (st === 'done' ? 100 : 0);
      bar.className = 'xfer-bar' + (st === 'done' ? ' done' : (st === 'failed' || st === 'error' ? ' error' : ''));
      bar.style.width = `${pct}%`;
      barWrap.appendChild(bar);

      const statusEl = document.createElement('span');
      statusEl.className = 'xfer-status tabular' + (st === 'failed' || st === 'error' ? ' error' : '');
      if (st === 'done') {
        statusEl.textContent = total > 0 ? `Done · ${formatSize(total)}` : 'Done';
      } else if (st === 'failed' || st === 'error') {
        statusEl.textContent = t.error ? `Failed: ${t.error}` : 'Failed';
      } else if (st === 'cancelled' || st === 'canceled') {
        statusEl.textContent = 'Cancelled';
      } else if (st === 'skipped') {
        statusEl.textContent = 'Skipped';
      } else if (total > 0) {
        statusEl.textContent = `${pct}% · ${formatSize(done)} / ${formatSize(total)}`;
      } else {
        statusEl.textContent = 'Transferring…';
      }

      const cancelSlot = document.createElement('div');
      if (isTransferActive(t)) {
        const x = document.createElement('button');
        x.type = 'button';
        x.className = 'btn-icon xfer-cancel';
        x.title = 'Cancel transfer';
        x.setAttribute('aria-label', `Cancel ${t.name}`);
        x.textContent = '✕';
        x.addEventListener('click', () => {
          DarpanBridge.send({ t: 'cancel_transfer', id: t.id });
        });
        cancelSlot.appendChild(x);
      }

      row.append(dirEl, nameEl, barWrap, statusEl, cancelSlot);
      list.appendChild(row);
    }
  }

  // Path bar direct editing
  function openPathEdit(side) {
    const cap = side === 'local' ? 'Local' : 'Remote';
    const crumbs = $('crumbs' + cap);
    const input = $('pathInput' + cap);
    crumbs.hidden = true;
    input.hidden = false;
    input.value = panes[side].path;
    input.focus();
    input.select();
  }

  function closePathEdit(side, commit) {
    const cap = side === 'local' ? 'Local' : 'Remote';
    const crumbs = $('crumbs' + cap);
    const input = $('pathInput' + cap);
    if (input.hidden) return;
    const val = input.value.trim();
    input.hidden = true;
    crumbs.hidden = false;
    if (commit && val && val !== panes[side].path) {
      requestList(side, val);
    }
  }

  for (const side of ['local', 'remote']) {
    const cap = side === 'local' ? 'Local' : 'Remote';
    const inp = $('pathInput' + cap);
    inp.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') { ev.preventDefault(); closePathEdit(side, true); }
      else if (ev.key === 'Escape') { ev.preventDefault(); closePathEdit(side, false); }
    });
    inp.addEventListener('blur', () => closePathEdit(side, false));
  }

  // Pane toolbar actions
  document.querySelectorAll('.pane-tools button, .path-bar button[data-act="editPath"]').forEach((btn) => {
    btn.addEventListener('click', () => {
      const side = btn.dataset.side;
      const act = btn.dataset.act;
      const pane = panes[side];
      if (act === 'up') {
        requestList(side, parentPath(pane.path, side));
      } else if (act === 'home') {
        requestList(side, pane.home || '');
      } else if (act === 'refresh') {
        requestList(side, pane.path);
      } else if (act === 'editPath') {
        openPathEdit(side);
      } else if (act === 'mkdir') {
        openMkdirModal(side);
      }
    });
  });

  // Sortable column headers
  document.querySelectorAll('.col-btn').forEach((btn) => {
    btn.addEventListener('click', () => {
      const side = btn.dataset.side;
      const col = btn.dataset.sort;
      const pane = panes[side];
      if (pane.sortBy === col) pane.sortAsc = !pane.sortAsc;
      else { pane.sortBy = col; pane.sortAsc = true; }
      renderPane(side);
    });
  });

  // Show hidden toggles
  $('hiddenLocal').addEventListener('change', () => {
    panes.local.showHidden = $('hiddenLocal').checked;
    requestList('local', panes.local.path);
    renderPane('local');
  });

  $('hiddenRemote').addEventListener('change', () => {
    panes.remote.showHidden = $('hiddenRemote').checked;
    requestList('remote', panes.remote.path);
    renderPane('remote');
  });

  // Upload & Download buttons
  $('btnUpload').addEventListener('click', () => {
    const items = Array.from(panes.local.selected).map((n) => joinPath(panes.local.path, n, 'local'));
    startTransfer('upload', items, panes.remote.path, 'ask');
  });

  $('btnDownload').addEventListener('click', () => {
    const items = Array.from(panes.remote.selected).map((n) => joinPath(panes.remote.path, n, 'remote'));
    startTransfer('download', items, panes.local.path, 'ask');
  });

  // Drag-and-drop between panes
  for (const targetSide of ['local', 'remote']) {
    const paneEl = $(targetSide === 'local' ? 'paneLocal' : 'paneRemote');
    const dropWrap = paneEl.querySelector('.table-wrap');

    dropWrap.addEventListener('dragover', (ev) => {
      let src = state.dragSource;
      if (!src && ev.dataTransfer && ev.dataTransfer.types.includes('application/x-darpan-files')) {
        src = { side: targetSide === 'local' ? 'remote' : 'local' };
      }
      if (!src || src.side === targetSide) return;
      ev.preventDefault();
      if (ev.dataTransfer) ev.dataTransfer.dropEffect = 'copy';
      paneEl.classList.add('drop-active');
    });

    dropWrap.addEventListener('dragleave', (ev) => {
      if (!paneEl.contains(ev.relatedTarget)) paneEl.classList.remove('drop-active');
    });

    dropWrap.addEventListener('drop', (ev) => {
      ev.preventDefault();
      paneEl.classList.remove('drop-active');
      let payload = state.dragSource;
      if (!payload && ev.dataTransfer) {
        const raw = ev.dataTransfer.getData('application/x-darpan-files');
        if (raw) { try { payload = JSON.parse(raw); } catch {} }
      }
      if (!payload || payload.side === targetSide || !Array.isArray(payload.items) || !payload.items.length) return;
      const dir = payload.side === 'local' ? 'upload' : 'download';
      const destDir = targetSide === 'remote' ? panes.remote.path : panes.local.path;
      startTransfer(dir, payload.items, destDir, 'ask');
    });

    // Keyboard navigation inside pane
    dropWrap.addEventListener('keydown', (ev) => {
      const pane = panes[targetSide];
      if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === 'a') {
        ev.preventDefault();
        pane.selected = new Set(pane.sorted.map((e) => e.name));
        syncSelectionClasses(targetSide);
      } else if (ev.key === 'Backspace') {
        if (!isRootPath(pane.path, targetSide)) {
          ev.preventDefault();
          requestList(targetSide, parentPath(pane.path, targetSide));
        }
      } else if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') {
        if (!pane.sorted.length) return;
        ev.preventDefault();
        const delta = ev.key === 'ArrowDown' ? 1 : -1;
        const next = Math.max(0, Math.min(pane.sorted.length - 1, (pane.anchor < 0 ? 0 : pane.anchor + delta)));
        pane.anchor = next;
        pane.selected.clear();
        pane.selected.add(pane.sorted[next].name);
        syncSelectionClasses(targetSide);
      } else if (ev.key === 'Enter' && pane.selected.size === 1) {
        const name = Array.from(pane.selected)[0];
        const entry = pane.sorted.find((e) => e.name === name);
        if (entry && isDir(entry)) {
          ev.preventDefault();
          pane.selected.clear();
          pane.anchor = -1;
          requestList(targetSide, joinPath(pane.path, entry.name, targetSide));
        }
      }
    });
  }

  // New folder modal
  function openMkdirModal(side) {
    state.mkdirSide = side;
    const p = panes[side];
    $('mkdirTitle').textContent = side === 'local' ? 'New folder on This PC' : `New folder on ${state.hostName || 'Remote Linux'}`;
    $('mkdirDest').textContent = p.path;
    $('mkdirInput').value = '';
    $('mkdirErr').hidden = true;
    $('mkdirModal').hidden = false;
    $('mkdirInput').focus();
  }

  function closeMkdirModal() {
    state.mkdirSide = null;
    $('mkdirModal').hidden = true;
  }

  $('btnMkdirCancel').addEventListener('click', closeMkdirModal);
  $('mkdirForm').addEventListener('submit', (ev) => {
    ev.preventDefault();
    if (!state.mkdirSide) return;
    const name = $('mkdirInput').value.trim();
    const err = $('mkdirErr');
    if (!name || name === '.' || name === '..' || /[\\/]/.test(name)) {
      err.textContent = 'Enter a valid folder name without slashes.';
      err.hidden = false;
      $('mkdirInput').focus();
      return;
    }
    const side = state.mkdirSide;
    const full = joinPath(panes[side].path, name, side);
    DarpanBridge.send({ t: 'mkdir', side, path: full });
    closeMkdirModal();
  });

  // Conflict resolution modal
  function openConflictModal(msg) {
    state.conflict = {
      transferId: msg.transferId,
      name: msg.name || 'This item',
      destPath: msg.destPath || '',
    };
    $('conflictBody').textContent = state.conflict.destPath
      ? `“${state.conflict.name}” already exists at ${state.conflict.destPath}. What would you like to do?`
      : `“${state.conflict.name}” already exists in the destination folder. What would you like to do?`;
    $('conflictModal').hidden = false;
    $('conflictModal').querySelector('[data-conflict="rename"]').focus();
  }

  function closeConflictModal() {
    state.conflict = null;
    $('conflictModal').hidden = true;
  }

  document.querySelectorAll('#conflictModal [data-conflict]').forEach((btn) => {
    btn.addEventListener('click', () => {
      if (!state.conflict) return;
      const choice = btn.dataset.conflict;
      const xfer = state.transfers.find((t) => t.id === state.conflict.transferId);
      const saved = state.transferRequests.get(state.conflict.transferId);
      const dir = (saved && saved.dir) || (xfer && xfer.dir) || 'upload';
      const fallbackDest = state.conflict.destPath
        ? parentPath(state.conflict.destPath, dir === 'upload' ? 'remote' : 'local')
        : '';
      const matched = saved || findPendingRequest(dir, state.conflict.name, fallbackDest);
      const items = (matched && matched.items) || [state.conflict.name];
      const destDir = (matched && matched.destDir) || fallbackDest;
      startTransfer(dir, items, destDir, choice, { transferId: state.conflict.transferId });
      closeConflictModal();
    });
  });

  $('btnClearFinished').addEventListener('click', () => {
    DarpanBridge.send({ t: 'clear_finished' });
  });

  document.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') {
      if (!$('mkdirModal').hidden) closeMkdirModal();
      else if (!$('conflictModal').hidden) closeConflictModal();
    }
  });

  // Incoming host messages
  DarpanBridge.onMessage((msg) => {
    if (msg.t === 'files_state') {
      if (typeof msg.theme === 'string') {
        state.theme = msg.theme;
        DarpanBridge.applyTheme(state.theme);
      }
      if (typeof msg.hostName === 'string') {
        state.hostName = msg.hostName;
        $('remoteTitle').textContent = msg.hostName ? `Remote — ${msg.hostName}` : 'Remote Linux';
        document.title = msg.hostName ? `Files — ${msg.hostName} — Darpan` : 'Files — Darpan';
      }
      if (typeof msg.localPath === 'string') {
        if (!panes.local.home && msg.localPath) panes.local.home = msg.localPath;
        if (panes.local.path !== msg.localPath) { panes.local.selected.clear(); panes.local.anchor = -1; }
        panes.local.path = msg.localPath;
      }
      if (typeof msg.remotePath === 'string') {
        if (!panes.remote.home && msg.remotePath) panes.remote.home = msg.remotePath;
        if (panes.remote.path !== msg.remotePath) { panes.remote.selected.clear(); panes.remote.anchor = -1; }
        panes.remote.path = msg.remotePath;
      }
      if (Array.isArray(msg.localEntries)) panes.local.entries = msg.localEntries;
      if (Array.isArray(msg.remoteEntries)) panes.remote.entries = msg.remoteEntries;
      if (Array.isArray(msg.transfers)) {
        state.transfers = msg.transfers;
        bindTransferRequests(state.transfers);
      }

      renderPane('local');
      renderPane('remote');
      renderTransfers();
    } else if (msg.t === 'conflict') {
      openConflictModal(msg);
    }
  });

  DarpanBridge.applyTheme(state.theme);
  renderPane('local');
  renderPane('remote');
  renderTransfers();
  DarpanBridge.send({ t: 'files_init' });
})();
