"""Native GTK 4 + libadwaita viewer for Darpan (Full App edition only).

Contains:
* `VideoCanvas`: HiDPI-aware Gtk.Widget subclass painting decoded BGRx Gdk.MemoryTextures via
  `snapshot.append_scaled_texture` (NEAREST on 1:1 / integer physical match, TRILINEAR/LINEAR
  otherwise) with client-drawn remote cursors.
* `ViewerWindow`: full interactive remote desktop session (keyboard via evdev+8 inverted from
  keymap.py, mouse/scroll, clipboard sync with 0 Hz idle overhead, floating overlay toolbar for
  display/fit/monitors/quality/4:4:4/audio/fullscreen, drag-and-drop file upload, and Files dialog).
* `FilesDialog`: dual-pane local <-> remote /fs/ file browser with conflict prompt, progress, cancel.
* `ConnectPage`: native Adwaita peer list + saved hosts + manual connect embedded in `gui.py`.
"""
import logging
import os
import posixpath
import subprocess
import threading
import time

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
gi.require_version("Gsk", "4.0")
gi.require_version("Graphene", "1.0")
from gi.repository import Adw, Gdk, Gio, GLib, Graphene, Gsk, Gtk  # noqa: E402

from . import config, keymap, tailscale, viewer_keys, viewer_media, viewer_net  # noqa: E402

log = logging.getLogger("darpan.viewer")

# Invert keymap.EVDEV preserving first-seen canonical names so trailing aliases (OSLeft, Volume*)
# never clobber MetaLeft/MetaRight/AudioVolume*.
EVDEV_TO_W3C = {}
for _w3c_code, _evdev_code in keymap.EVDEV.items():
    EVDEV_TO_W3C.setdefault(_evdev_code, _w3c_code)

# GTK button numbering -> DOM MouseEvent.button numbering (PROTOCOL.md §5).
_GTK_TO_DOM_BUTTON = {1: 0, 2: 1, 3: 2, 8: 3, 9: 4}

_EMOJIS = ("", "💻", "🖥️", "🚀", "🏠", "🏢", "⚡", "🎮", "🛠️")

_HAS_BGRX_FORMAT = hasattr(Gdk.MemoryFormat, "B8G8R8X8")
_PIXEL_FORMAT = "BGRx" if _HAS_BGRX_FORMAT else "BGRA"
_GDK_MEMORY_FORMAT = getattr(Gdk.MemoryFormat, "B8G8R8X8", Gdk.MemoryFormat.B8G8R8A8_PREMULTIPLIED)

_CSS_LOADED = False


def _ensure_css():
    global _CSS_LOADED
    if _CSS_LOADED:
        return
    _CSS_LOADED = True
    css = b"""
    .darpan-pill {
        background-color: alpha(@window_bg_color, 0.88);
        border-radius: 999px;
        padding: 4px 10px;
        box-shadow: 0 2px 10px rgba(0, 0, 0, 0.35);
    }
    .darpan-card {
        background-color: alpha(@window_bg_color, 0.94);
        border-radius: 14px;
        padding: 20px 24px;
        box-shadow: 0 4px 20px rgba(0, 0, 0, 0.45);
    }
    """
    provider = Gtk.CssProvider()
    provider.load_from_data(css)
    display = Gdk.Display.get_default()
    if display is not None:
        Gtk.StyleContext.add_provider_for_display(display, provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)


def keycode_to_w3c(keycode):
    """Map GTK4 hardware keycode (evdev + 8 on both X11 and Wayland) to W3C KeyboardEvent.code."""
    return EVDEV_TO_W3C.get(int(keycode) - 8)


def _bg(fn, done=None):
    def run():
        try:
            res = fn()
        except Exception as e:
            res = e
        if done:
            GLib.idle_add(done, res)
    threading.Thread(target=run, daemon=True).start()


def _format_size(n):
    if n < 1024:
        return "%d B" % n
    for unit in ("KB", "MB", "GB", "TB"):
        n /= 1024.0
        if n < 1024.0:
            return "%.1f %s" % (n, unit)
    return "%.1f PB" % n


def _open_url(url):
    try:
        Gio.AppInfo.launch_default_for_uri(url, None)
    except GLib.Error:
        subprocess.Popen(["xdg-open", url])


# ---------------------------------------------------------------- VideoCanvas

class VideoCanvas(Gtk.Widget):
    """HiDPI-aware video surface rendering decoded BGRx frames with zero extra copies."""

    def __init__(self):
        super().__init__(can_focus=True, focusable=True, hexpand=True, vexpand=True)
        self.set_overflow(Gtk.Overflow.HIDDEN)
        self._texture = None
        self._video_w = 0
        self._video_h = 0
        self._draw_rect = (0.0, 0.0, 0.0, 0.0)
        self._scale_1to1 = False
        self._cursor_cache = {}
        self._hidden_cursor = Gdk.Cursor.new_from_name("none", None)
        self._bg_rgba = Gdk.RGBA()
        self._bg_rgba.parse("#000000")

    def set_frame(self, frame):
        tex = Gdk.MemoryTexture.new(frame.width, frame.height, _GDK_MEMORY_FORMAT, frame.gbytes, frame.stride)
        self._texture = tex
        self._video_w = frame.width
        self._video_h = frame.height
        self.queue_draw()

    def clear_frame(self):
        self._texture = None
        self._video_w = 0
        self._video_h = 0
        self.queue_draw()

    def set_scale_1to1(self, enabled):
        self._scale_1to1 = bool(enabled)
        self.queue_draw()

    def physical_size(self):
        sf = max(1, int(self.get_scale_factor() or 1))
        return max(2, int(self.get_width()) * sf), max(2, int(self.get_height()) * sf)

    def clear_cursor_cache(self):
        self._cursor_cache.clear()
        self.set_cursor(None)

    def set_remote_cursor(self, cur_id, cur_info):
        if cur_id == 0 or cur_info is None:
            self.set_cursor(self._hidden_cursor)
            return
        cursor = self._cursor_cache.get(cur_id)
        if cursor is None:
            try:
                tex = Gdk.Texture.new_from_bytes(GLib.Bytes.new(cur_info["png_bytes"]))
                tw = max(1, tex.get_width())
                th = max(1, tex.get_height())
                hx = max(0, min(tw - 1, int(cur_info.get("hx") or 0)))
                hy = max(0, min(th - 1, int(cur_info.get("hy") or 0)))
                cursor = Gdk.Cursor.new_from_texture(tex, hx, hy, None)
                self._cursor_cache[cur_id] = cursor
            except Exception as e:
                log.debug("cursor texture decode failed: %s", e)
                return
        self.set_cursor(cursor)

    def widget_to_remote(self, wx, wy):
        dx, dy, dw, dh = self._draw_rect
        if self._video_w <= 0 or self._video_h <= 0 or dw <= 0 or dh <= 0:
            return None
        rx = int((wx - dx) * self._video_w / dw)
        ry = int((wy - dy) * self._video_h / dh)
        rx = max(0, min(self._video_w - 1, rx))
        ry = max(0, min(self._video_h - 1, ry))
        return rx, ry

    def do_snapshot(self, snapshot):
        w = float(self.get_width())
        h = float(self.get_height())
        if w <= 0 or h <= 0:
            return
        full = Graphene.Rect()
        full.init(0.0, 0.0, w, h)
        snapshot.append_color(self._bg_rgba, full)
        tex = self._texture
        if tex is None or self._video_w <= 0 or self._video_h <= 0:
            self._draw_rect = (0.0, 0.0, 0.0, 0.0)
            return

        vw, vh = float(self._video_w), float(self._video_h)
        sf = max(1, int(self.get_scale_factor() or 1))
        if self._scale_1to1:
            scale = 1.0 / sf
        else:
            scale = min(w / vw, h / vh)
        dw = vw * scale
        dh = vh * scale
        dx = (w - dw) * 0.5
        dy = (h - dh) * 0.5
        self._draw_rect = (dx, dy, dw, dh)

        phys_w = round(dw * sf)
        phys_h = round(dh * sf)
        if (phys_w == self._video_w and phys_h == self._video_h) or (
            phys_w > 0 and phys_h > 0 and phys_w % self._video_w == 0 and phys_h % self._video_h == 0
        ):
            filt = Gsk.ScalingFilter.NEAREST
        elif phys_w < self._video_w or phys_h < self._video_h:
            filt = Gsk.ScalingFilter.TRILINEAR
        else:
            filt = Gsk.ScalingFilter.LINEAR

        dst = Graphene.Rect()
        dst.init(dx, dy, dw, dh)
        snapshot.append_scaled_texture(tex, filt, dst)


# ---------------------------------------------------------------- FilesDialog

class FilesDialog(Adw.Window):
    """Dual-pane local <-> remote /fs/ browser with drag-and-drop, conflict prompt, and cancel."""

    def __init__(self, parent, session):
        super().__init__(
            transient_for=parent,
            title="Files — %s" % session.client.host_name,
            default_width=860,
            default_height=560,
        )
        self.parent_win = parent
        self.session = session
        self.fs_client = None
        self.local_dir = os.path.expanduser("~")
        self.remote_dir = "/"
        self._cancel_ev = None
        self._busy = False

        self.toasts = Adw.ToastOverlay()
        toolbar = Adw.ToolbarView()
        header = Adw.HeaderBar()
        toolbar.add_top_bar(header)

        root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=0)

        paned = Gtk.Paned(orientation=Gtk.Orientation.HORIZONTAL, wide_handle=True, hexpand=True, vexpand=True)
        paned.set_position(420)

        # Left pane: local files
        self.local_path_lbl = Gtk.Label(xalign=0, ellipsize=3, hexpand=True)
        self.local_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.SINGLE)
        self.local_list.connect("row-activated", self._on_local_activated)
        left = self._build_pane(
            "This computer",
            self.local_path_lbl,
            self.local_list,
            on_up=self._local_up,
            on_refresh=self._refresh_local,
            extra_btn=("go-next-symbolic", "Upload selected file", self._upload_selected),
        )
        paned.set_start_child(left)

        # Right pane: remote files
        self.remote_path_lbl = Gtk.Label(xalign=0, ellipsize=3, hexpand=True)
        self.remote_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.SINGLE)
        self.remote_list.connect("row-activated", self._on_remote_activated)
        right = self._build_pane(
            session.client.host_name,
            self.remote_path_lbl,
            self.remote_list,
            on_up=self._remote_up,
            on_refresh=self._refresh_remote,
            extra_btn=("go-previous-symbolic", "Download selected file", self._download_selected),
            mkdir_cb=self._remote_mkdir,
        )
        # Allow dropping local files directly onto the remote list to upload.
        drop = Gtk.DropTarget.new(Gdk.FileList, Gdk.DragAction.COPY)
        drop.connect("drop", self._on_remote_drop)
        right.add_controller(drop)
        paned.set_end_child(right)

        root.append(paned)

        # Transfer progress bar (hidden while idle)
        self.xfer_revealer = Gtk.Revealer(reveal_child=False)
        xfer_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=10, margin_start=12, margin_end=12, margin_top=8, margin_bottom=8)
        self.xfer_lbl = Gtk.Label(xalign=0, ellipsize=3, hexpand=True)
        self.xfer_bar = Gtk.ProgressBar(valign=Gtk.Align.CENTER, width_request=180)
        self.xfer_cancel = Gtk.Button(label="Cancel")
        self.xfer_cancel.connect("clicked", self._on_cancel_xfer)
        xfer_box.append(self.xfer_lbl)
        xfer_box.append(self.xfer_bar)
        xfer_box.append(self.xfer_cancel)
        self.xfer_revealer.set_child(xfer_box)
        root.append(self.xfer_revealer)

        toolbar.set_content(root)
        self.toasts.set_child(toolbar)
        self.set_content(self.toasts)

        self._refresh_local()
        self._init_remote()

    def _build_pane(self, title, path_lbl, listbox, *, on_up, on_refresh, extra_btn, mkdir_cb=None):
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, margin_start=8, margin_end=8, margin_top=8, margin_bottom=8)
        top = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=4)
        hdr = Gtk.Label(label=title, xalign=0)
        hdr.add_css_class("heading")
        top.append(hdr)
        box.append(top)

        bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=4)
        up = Gtk.Button(icon_name="go-up-symbolic", tooltip_text="Parent folder")
        up.add_css_class("flat")
        up.connect("clicked", lambda *_: on_up())
        bar.append(up)
        path_lbl.add_css_class("dim-label")
        bar.append(path_lbl)
        if mkdir_cb:
            mk = Gtk.Button(icon_name="folder-new-symbolic", tooltip_text="New folder")
            mk.add_css_class("flat")
            mk.connect("clicked", lambda *_: mkdir_cb())
            bar.append(mk)
        ref = Gtk.Button(icon_name="view-refresh-symbolic", tooltip_text="Refresh")
        ref.add_css_class("flat")
        ref.connect("clicked", lambda *_: on_refresh())
        bar.append(ref)
        act_icon, act_tip, act_cb = extra_btn
        act = Gtk.Button(icon_name=act_icon, tooltip_text=act_tip)
        act.add_css_class("suggested-action")
        act.connect("clicked", lambda *_: act_cb())
        bar.append(act)
        box.append(bar)

        scr = Gtk.ScrolledWindow(hexpand=True, vexpand=True)
        scr.set_child(listbox)
        box.append(scr)
        return box

    def _toast(self, text):
        self.toasts.add_toast(Adw.Toast(title=text, timeout=3))

    def _clear_list(self, lb):
        while (row := lb.get_first_child()) is not None:
            lb.remove(row)

    def _make_entry_row(self, name, kind, size):
        row = Gtk.ListBoxRow()
        row._entry = (name, kind, size)
        box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8, margin_start=8, margin_end=8, margin_top=5, margin_bottom=5)
        icon = "folder-symbolic" if kind == "d" else "text-x-generic-symbolic"
        box.append(Gtk.Image.new_from_icon_name(icon))
        lbl = Gtk.Label(label=name, xalign=0, ellipsize=3, hexpand=True)
        box.append(lbl)
        if kind == "f":
            sz = Gtk.Label(label=_format_size(size))
            sz.add_css_class("dim-label")
            sz.add_css_class("caption")
            box.append(sz)
        row.set_child(box)
        return row

    # ---- local pane
    def _refresh_local(self):
        self.local_path_lbl.set_label(self.local_dir)
        self._clear_list(self.local_list)
        try:
            entries = []
            with os.scandir(self.local_dir) as it:
                for de in it:
                    if de.name.startswith("."):
                        continue
                    try:
                        st = de.stat()
                        kind = "d" if de.is_dir() else "f"
                        size = st.st_size if kind == "f" else 0
                    except OSError:
                        continue
                    entries.append((de.name, kind, size))
            entries.sort(key=lambda e: (e[1] != "d", e[0].casefold()))
            for name, kind, size in entries:
                self.local_list.append(self._make_entry_row(name, kind, size))
        except OSError as e:
            self._toast("Cannot read folder: %s" % e)

    def _local_up(self):
        parent = os.path.dirname(self.local_dir.rstrip("/")) or "/"
        if parent != self.local_dir:
            self.local_dir = parent
            self._refresh_local()

    def _on_local_activated(self, _lb, row):
        name, kind, _ = row._entry
        if kind == "d":
            self.local_dir = os.path.join(self.local_dir, name)
            self._refresh_local()
        elif kind == "f":
            self._start_upload(os.path.join(self.local_dir, name))

    # ---- remote pane
    def _init_remote(self):
        def fetch():
            fut = self.session.call_coro(self.session.client.request_fs())
            return fut.result(timeout=10.0)

        def done(res):
            if isinstance(res, Exception):
                self._toast("File access unavailable: %s" % res)
                return False
            self.fs_client, info = res
            self.remote_dir = info.get("home") or "/"
            self._refresh_remote()
            return False

        _bg(fetch, done)

    def _refresh_remote(self):
        if self.fs_client is None:
            return
        target = self.remote_dir
        self.remote_path_lbl.set_label(target)

        def fetch():
            return self.session.call_coro(self.fs_client.list_dir(target)).result(timeout=20.0)

        def done(res):
            if isinstance(res, Exception):
                self._toast("Cannot list remote folder: %s" % res)
                return False
            self._clear_list(self.remote_list)
            for ent in res.get("entries") or []:
                name = ent.get("name") or ""
                if name.startswith("."):
                    continue
                self.remote_list.append(self._make_entry_row(name, ent.get("type", "f"), int(ent.get("size") or 0)))
            return False

        _bg(fetch, done)

    def _remote_up(self):
        parent = posixpath.dirname(self.remote_dir.rstrip("/")) or "/"
        if parent != self.remote_dir:
            self.remote_dir = parent
            self._refresh_remote()

    def _on_remote_activated(self, _lb, row):
        name, kind, _ = row._entry
        if kind == "d":
            self.remote_dir = posixpath.join(self.remote_dir, name)
            self._refresh_remote()
        elif kind == "f":
            self._start_download(posixpath.join(self.remote_dir, name), name)

    def _remote_mkdir(self):
        if self.fs_client is None:
            return
        d = Adw.AlertDialog(heading="New remote folder")
        entry = Adw.EntryRow(title="Folder name")
        lb = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
        lb.add_css_class("boxed-list")
        lb.append(entry)
        d.set_extra_child(lb)
        d.add_response("cancel", "Cancel")
        d.add_response("create", "Create")
        d.set_response_appearance("create", Adw.ResponseAppearance.SUGGESTED)
        d.set_default_response("create")

        def on_resp(_dlg, resp):
            if resp != "create":
                return
            name = entry.get_text().strip()
            if not name or "/" in name:
                self._toast("Invalid folder name")
                return
            target = posixpath.join(self.remote_dir, name)

            def mk():
                return self.session.call_coro(self.fs_client.mkdir(target)).result(timeout=15.0)

            def done(res):
                if isinstance(res, Exception):
                    self._toast("Couldn't create folder: %s" % res)
                else:
                    self._refresh_remote()
                return False

            _bg(mk, done)

        d.connect("response", on_resp)
        d.present(self)

    # ---- transfers
    def _begin_xfer(self, label):
        self._busy = True
        self._cancel_ev = threading.Event()
        self.xfer_lbl.set_label(label)
        self.xfer_bar.set_fraction(0.0)
        self.xfer_revealer.set_reveal_child(True)

    def _end_xfer(self):
        self._busy = False
        self._cancel_ev = None
        self.xfer_revealer.set_reveal_child(False)

    def _on_cancel_xfer(self, _btn):
        if self._cancel_ev:
            self._cancel_ev.set()

    def _upload_selected(self):
        row = self.local_list.get_selected_row()
        if not row:
            return
        name, kind, _ = row._entry
        if kind == "f":
            self._start_upload(os.path.join(self.local_dir, name))

    def _download_selected(self):
        row = self.remote_list.get_selected_row()
        if not row:
            return
        name, kind, _ = row._entry
        if kind == "f":
            self._start_download(posixpath.join(self.remote_dir, name), name)

    def _on_remote_drop(self, _target, val, _x, _y):
        if self.fs_client is None or not isinstance(val, Gdk.FileList):
            return False
        files = [f.get_path() for f in val.get_files() if f.get_path() and os.path.isfile(f.get_path())]
        if not files:
            return False
        self._start_upload(files[0])
        return True

    def _start_upload(self, local_path, exists="fail"):
        if self.fs_client is None or self._busy:
            return
        name = os.path.basename(local_path)
        remote_path = posixpath.join(self.remote_dir, name)
        self._begin_xfer("Uploading %s…" % name)
        cancel_ev = self._cancel_ev

        def progress(sent, total):
            frac = (sent / total) if total > 0 else 1.0
            GLib.idle_add(self.xfer_bar.set_fraction, min(1.0, frac))

        def work():
            return self.session.call_coro(
                self.fs_client.upload_file(local_path, remote_path, exists=exists, progress_cb=progress, cancel_ev=cancel_ev)
            ).result()

        def done(res):
            self._end_xfer()
            if isinstance(res, viewer_net.FsError) and res.status == 409 and res.code == "exists":
                self._prompt_conflict(local_path, name)
                return False
            if isinstance(res, Exception):
                if cancel_ev and cancel_ev.is_set():
                    self._toast("Upload cancelled")
                else:
                    self._toast("Upload failed: %s" % res)
                return False
            self._toast("Uploaded %s" % os.path.basename(res.get("path") or name))
            self._refresh_remote()
            return False

        _bg(work, done)

    def _prompt_conflict(self, local_path, name):
        d = Adw.AlertDialog(
            heading="File already exists",
            body="“%s” is already in %s." % (name, self.remote_dir),
        )
        d.add_response("cancel", "Cancel")
        d.add_response("rename", "Keep both")
        d.add_response("replace", "Replace")
        d.set_response_appearance("replace", Adw.ResponseAppearance.DESTRUCTIVE)
        d.set_response_appearance("rename", Adw.ResponseAppearance.SUGGESTED)
        d.set_default_response("rename")

        def on_resp(_dlg, resp):
            if resp in ("rename", "replace"):
                self._start_upload(local_path, exists=resp)

        d.connect("response", on_resp)
        d.present(self)

    def _start_download(self, remote_path, name):
        if self.fs_client is None or self._busy:
            return
        local_path = os.path.join(self.local_dir, name)
        self._begin_xfer("Downloading %s…" % name)
        cancel_ev = self._cancel_ev

        def progress(got, total):
            frac = (got / total) if total > 0 else 1.0
            GLib.idle_add(self.xfer_bar.set_fraction, min(1.0, frac))

        def work():
            return self.session.call_coro(
                self.fs_client.download_file(remote_path, local_path, progress_cb=progress, cancel_ev=cancel_ev)
            ).result()

        def done(res):
            self._end_xfer()
            if isinstance(res, Exception):
                if cancel_ev and cancel_ev.is_set():
                    self._toast("Download cancelled")
                else:
                    self._toast("Download failed: %s" % res)
                return False
            self._toast("Downloaded %s" % name)
            self._refresh_local()
            return False

        _bg(work, done)


# ---------------------------------------------------------------- ViewerWindow

class ViewerWindow(Adw.ApplicationWindow):
    """Interactive native GTK4 remote desktop viewer window."""

    def __init__(
        self,
        app,
        origin,
        *,
        password=None,
        saved_hosts=None,
        network_mode="tailscale",
        headless_audio=False,
        auto_connect=True,
    ):
        _ensure_css()
        self.origin = viewer_keys.normalize_origin(origin)
        self.saved_hosts = saved_hosts or viewer_keys.SavedHosts()
        self.network_mode = network_mode
        self._headless_audio = headless_audio
        rec = self.saved_hosts.get(self.origin) or {}
        host_label = rec.get("custom_name") or rec.get("host") or viewer_keys.parse_origin(self.origin)[1]
        super().__init__(application=app, title="%s — Darpan" % host_label, default_width=1200, default_height=760)

        prefs = rec.get("settings") or {}
        self.bitrate = int(prefs.get("bitrate", self.saved_hosts.get_pref("bitrate", 15000)))
        self.fps = int(prefs.get("fps", self.saved_hosts.get_pref("fps", 60)))
        self.full_gpu = bool(prefs.get("full_gpu", False))
        self.allow_444 = bool(prefs.get("allow_444", True))
        self.audio_on = bool(prefs.get("audio", True))
        self.show_stats = bool(prefs.get("stats", False))
        self._fit_scale = int(prefs.get("fit_scale", 100))

        # Observable session state (also inspected by automated E2E tests)
        self.connected = False
        self.frames_rendered = 0
        self.frames_acked = 0
        self.last_stream = None
        self.last_modes = None
        self.last_cursor_id = None
        self.last_rtt_ms = None
        self.last_latency_ms = None
        self._paint_scheduled = False
        self._paint_lock = threading.Lock()
        self._held_keys = set()
        self._pending_move = None
        self._move_tick_id = 0
        self._remote_clip = ""
        self._last_sent_clip = None
        self._clip_handler_id = 0
        self._files_dialog = None
        self._fullscreen = False
        self._closed = False
        self._paused_for_suspend = False

        self.decoder = viewer_media.VideoDecoder(
            on_frame=self._on_decoded_frame,
            on_error=self._on_decoder_error,
            pixel_format=_PIXEL_FORMAT,
        )
        self.audio_player = viewer_media.AudioPlayer(headless=self._headless_audio)
        self.session = None

        # --- UI layout
        self.toasts = Adw.ToastOverlay()
        self.overlay = Gtk.Overlay()
        self.canvas = VideoCanvas()
        self.overlay.set_child(self.canvas)

        # Floating pill toolbar
        self.pill = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6, halign=Gtk.Align.CENTER, valign=Gtk.Align.START)
        self.pill.set_margin_top(10)
        self.pill.add_css_class("darpan-pill")

        self.host_lbl = Gtk.Label(label=host_label)
        self.host_lbl.add_css_class("heading")
        self.pill.append(self.host_lbl)

        self.stats_lbl = Gtk.Label(visible=self.show_stats)
        self.stats_lbl.add_css_class("dim-label")
        self.stats_lbl.add_css_class("caption")
        self.stats_lbl.add_css_class("numeric")
        self.pill.append(self.stats_lbl)

        self.display_btn = Gtk.MenuButton(icon_name="video-display-symbolic", tooltip_text="Display & quality", can_focus=False)
        self.display_btn.add_css_class("flat")
        self.display_popover = Gtk.Popover()
        self.display_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, margin_start=8, margin_end=8, margin_top=8, margin_bottom=8)
        self.display_popover.set_child(self.display_box)
        self.display_btn.set_popover(self.display_popover)
        self.pill.append(self.display_btn)

        self.audio_btn = Gtk.ToggleButton(
            icon_name="audio-volume-high-symbolic" if self.audio_on else "audio-volume-muted-symbolic",
            active=self.audio_on,
            tooltip_text="Sound",
            can_focus=False,
            sensitive=False,
        )
        self.audio_btn.add_css_class("flat")
        self.audio_btn.connect("toggled", self._on_audio_toggled)
        self.pill.append(self.audio_btn)

        self.files_btn = Gtk.Button(icon_name="folder-symbolic", tooltip_text="Files", can_focus=False, sensitive=False)
        self.files_btn.add_css_class("flat")
        self.files_btn.connect("clicked", self._on_open_files)
        self.pill.append(self.files_btn)

        self.fs_btn = Gtk.Button(icon_name="view-fullscreen-symbolic", tooltip_text="Fullscreen", can_focus=False)
        self.fs_btn.add_css_class("flat")
        self.fs_btn.connect("clicked", self._on_toggle_fullscreen)
        self.pill.append(self.fs_btn)

        disc_btn = Gtk.Button(icon_name="window-close-symbolic", tooltip_text="Disconnect", can_focus=False)
        disc_btn.add_css_class("flat")
        disc_btn.connect("clicked", lambda *_: self.close())
        self.pill.append(disc_btn)

        self.overlay.add_overlay(self.pill)

        # Center status / inline password card
        self.card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12, halign=Gtk.Align.CENTER, valign=Gtk.Align.CENTER)
        self.card.add_css_class("darpan-card")
        self.card.set_size_request(340, -1)
        self.card_spinner = Gtk.Spinner(spinning=True, width_request=28, height_request=28)
        self.card_title = Gtk.Label(label="Connecting to %s…" % host_label)
        self.card_title.add_css_class("title-3")
        self.card_sub = Gtk.Label(wrap=True, max_width_chars=42, justify=Gtk.Justification.CENTER)
        self.card_sub.add_css_class("dim-label")

        # Inline password box (hidden unless auth_required)
        self.pw_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, visible=False)
        pw_list = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
        pw_list.add_css_class("boxed-list")
        self.pw_entry = Adw.PasswordEntryRow(title="Password")
        self.pw_entry.connect("entry-activated", self._on_submit_password)
        pw_list.append(self.pw_entry)
        self.remember_row = Adw.SwitchRow(title="Remember on this computer", active=True)
        pw_list.append(self.remember_row)
        self.pw_box.append(pw_list)
        pw_submit = Gtk.Button(label="Connect")
        pw_submit.add_css_class("suggested-action")
        pw_submit.add_css_class("pill")
        pw_submit.connect("clicked", self._on_submit_password)
        self.pw_box.append(pw_submit)

        self.retry_btn = Gtk.Button(label="Reconnect", halign=Gtk.Align.CENTER, visible=False)
        self.retry_btn.add_css_class("suggested-action")
        self.retry_btn.add_css_class("pill")
        self.retry_btn.connect("clicked", lambda *_: self.connect_session())

        self.card.append(self.card_spinner)
        self.card.append(self.card_title)
        self.card.append(self.card_sub)
        self.card.append(self.pw_box)
        self.card.append(self.retry_btn)
        self.overlay.add_overlay(self.card)

        self.toasts.set_child(self.overlay)
        self.set_content(self.toasts)

        self._rebuild_display_menu()
        self._wire_input()
        self.connect("close-request", self._on_close_request)
        if self.find_property("suspended") is not None:
            self.connect("notify::suspended", self._on_suspended_changed)

        if auto_connect:
            self.connect_session(password=password)

    # ---------------------------------------------------------------- session lifecycle

    def connect_session(self, password=None, remember=True):
        if self.session is not None:
            self.session.stop()
            self.session = None
        self.connected = False
        self.decoder.reset()
        self.audio_player.stop()
        self._show_status("Connecting…", self.origin, spinning=True)

        callbacks = {
            "on_state": lambda st, detail: GLib.idle_add(self._on_net_state, st, detail),
            "on_ok": lambda msg: GLib.idle_add(self._on_ok, msg),
            "on_denied": lambda reason, retry: GLib.idle_add(self._on_denied, reason, retry),
            "on_stream": self._on_stream_bg,
            "on_video": self._on_video_bg,
            "on_audio_packet": self._on_audio_packet_bg,
            "on_audio_state": lambda active, info: GLib.idle_add(self._on_audio_state, active, info),
            "on_modes": lambda msg: GLib.idle_add(self._on_modes, msg),
            "on_cursor": lambda cid, cur: GLib.idle_add(self._on_cursor, cid, cur),
            "on_clip": lambda text, initial: GLib.idle_add(self._on_remote_clip, text, initial),
            "on_stats": lambda msg: GLib.idle_add(self._on_stats, msg),
            "on_latency": lambda rtt, offset: GLib.idle_add(self._on_latency, rtt, offset),
            "on_notice": lambda level, text: GLib.idle_add(self._on_notice, level, text),
            "on_bye": lambda reason, _c: GLib.idle_add(self._on_bye, reason),
        }
        self.session = viewer_net.ViewerSession(
            self.origin,
            password=password,
            saved_hosts=self.saved_hosts,
            remember=remember,
            network_mode=self.network_mode,
            fps=self.fps,
            bitrate=self.bitrate,
            gpu="full" if self.full_gpu else "lean",
            audio=self.audio_on,
            allow_444=self.allow_444,
            callbacks=callbacks,
        )
        self.session.start()

    def _show_status(self, title, sub="", spinning=False, ask_pw=False, show_retry=False):
        self.card_title.set_label(title)
        self.card_sub.set_label(sub)
        self.card_sub.set_visible(bool(sub))
        self.card_spinner.set_visible(spinning)
        self.card_spinner.set_spinning(spinning)
        self.pw_box.set_visible(ask_pw)
        self.retry_btn.set_visible(show_retry)
        self.card.set_visible(True)
        if ask_pw:
            self.pw_entry.set_text("")
            self.pw_entry.grab_focus()

    def _on_submit_password(self, *_):
        pw = self.pw_entry.get_text()
        if not pw:
            return
        self.connect_session(password=pw, remember=self.remember_row.get_active())

    def _on_net_state(self, state, detail):
        if self._closed:
            return False
        if state == "connecting":
            self._show_status("Connecting…", str(detail or self.origin), spinning=True)
        elif state == "authenticating":
            self._show_status("Signing in…", str(detail or ""), spinning=True)
        elif state == "auth_required":
            info = detail if isinstance(detail, dict) else {}
            host = info.get("host") or self.host_lbl.get_label()
            reason = info.get("reason")
            if reason == "password":
                sub = "That password didn’t match. Try again."
            elif reason == "changed":
                sub = "This computer’s password changed. Enter the new password:"
            else:
                sub = "Enter the access password for %s:" % host
            self._show_status("Password required", sub, spinning=False, ask_pw=True)
        elif state == "reconnecting":
            self.connected = False
            self._show_status("Reconnecting…", "Waiting for host…", spinning=True)
        elif state == "disconnected":
            self.connected = False
            self._detach_clipboard()
            info = detail if isinstance(detail, dict) else {}
            reason = info.get("reason") or ("Disconnected by host" if info.get("code") == 4003 else "Connection closed")
            self._show_status("Disconnected", reason, spinning=False, show_retry=True)
        elif state == "error":
            self.connected = False
            self._detach_clipboard()
            if isinstance(detail, dict):
                reason = detail.get("reason") or "error"
                retry = detail.get("retry") or 0
                sub = "Locked out for %d s" % retry if reason == "locked" else str(reason)
            else:
                sub = str(detail)
            self._show_status("Couldn’t connect", sub, spinning=False, show_retry=True)
        return False

    def _on_ok(self, msg):
        if self._closed:
            return False
        self.connected = True
        caps = set(msg.get("caps") or [])
        self.audio_btn.set_sensitive("audio" in caps)
        self.files_btn.set_sensitive("fs" in caps)
        self.canvas.clear_cursor_cache()
        self._attach_clipboard()
        self.canvas.grab_focus()
        return False

    def _on_denied(self, reason, retry):
        if reason == "locked":
            self._toast("Too many attempts — wait %d s" % retry)
        elif reason == "busy":
            self._toast("Host already has the maximum number of viewers")
        return False

    def _on_stream_bg(self, msg):
        # Reset decoder cleanly on the network thread before frames of the new stream arrive.
        sid = int(msg.get("id") or 0)
        self.decoder.reset(stream_id=sid)
        GLib.idle_add(self._on_stream_ui, msg)

    def _on_stream_ui(self, msg):
        self.last_stream = msg
        self._update_stats_label()
        return False

    def _on_video_bg(self, stream_id, seq, flags, capture_us, payload):
        if self._closed:
            return
        self.decoder.push(payload, stream_id=stream_id, seq=seq, flags=flags, capture_us=capture_us)

    def _on_decoded_frame(self, frame):
        # Zero-queue flow control: ack ONLY after the frame has been decoded!
        if self.session is not None and not self._closed:
            self.session.call(self.session.client.send_ack, frame.stream_id, frame.seq)
            self.frames_acked += 1
        # Update capture->decode latency excluding REFRESH frames (PROTOCOL.md §3.4).
        if not (frame.flags & viewer_net.FLAG_REFRESH) and self.session is not None:
            off = self.session.client.clock_offset_us
            if off is not None and frame.capture_us > 0:
                now_host_us = time.monotonic() * 1_000_000.0 + off
                lat = (now_host_us - frame.capture_us) / 1000.0
                if 0.0 <= lat <= 2000.0:
                    self.last_latency_ms = lat
        with self._paint_lock:
            if not self._paint_scheduled:
                self._paint_scheduled = True
                GLib.idle_add(self._paint_latest)

    def _paint_latest(self):
        with self._paint_lock:
            self._paint_scheduled = False
        if self._closed:
            return False
        frame = self.decoder.take_latest()
        if frame is not None:
            self.canvas.set_frame(frame)
            self.frames_rendered += 1
            if self.card.get_visible():
                self.card.set_visible(False)
        return False

    def _on_decoder_error(self, _text):
        if self.session is not None and self.connected:
            self.session.call(self.session.client.send_kf)

    def _on_audio_packet_bg(self, flags, _slot, _capture_us, payload):
        if self._closed or not self.audio_on:
            return
        self.audio_player.push(payload, first=bool(flags & viewer_net.FLAG_AUDIO_FIRST))

    def _on_audio_state(self, active, _info):
        if not active:
            self.audio_player.stop()
        return False

    def _on_modes(self, msg):
        self.last_modes = msg
        self._rebuild_display_menu()
        return False

    def _on_cursor(self, cid, cur):
        self.last_cursor_id = cid
        self.canvas.set_remote_cursor(cid, cur)
        return False

    def _on_remote_clip(self, text, initial):
        self._remote_clip = text
        if initial:
            return False  # PROTOCOL.md §6: do not overwrite local clipboard with initial snapshot
        if self.connected and text != self._last_sent_clip:
            self._last_sent_clip = text
            self.get_clipboard().set(text)
        return False

    def _on_stats(self, msg):
        self._last_stats = msg
        self._update_stats_label()
        return False

    def _on_latency(self, rtt, _offset):
        self.last_rtt_ms = rtt
        self._update_stats_label()
        return False

    def _update_stats_label(self):
        if not self.show_stats:
            self.stats_lbl.set_visible(False)
            return
        parts = []
        st = getattr(self, "_last_stats", None)
        if st:
            parts.append("%d fps" % int(st.get("fps") or 0))
            parts.append("%.1f Mbit/s" % ((st.get("kbps") or 0) / 1000.0))
        if self.last_stream and self.last_stream.get("chroma") == 444:
            parts.append("4:4:4")
        if self.last_latency_ms is not None:
            parts.append("%d ms" % round(self.last_latency_ms))
        elif self.last_rtt_ms is not None:
            parts.append("RTT %d ms" % round(self.last_rtt_ms))
        self.stats_lbl.set_label(" · ".join(parts))
        self.stats_lbl.set_visible(bool(parts))

    def _on_notice(self, _level, text):
        if text:
            self._toast(text)
        return False

    def _on_bye(self, reason):
        if reason:
            self._toast(reason)
        return False

    def _toast(self, text):
        self.toasts.add_toast(Adw.Toast(title=text, timeout=3))

    # ---------------------------------------------------------------- clipboard (0 Hz idle)

    def _attach_clipboard(self):
        if self._clip_handler_id:
            return
        cb = self.get_clipboard()
        self._clip_handler_id = cb.connect("changed", self._on_local_clip_changed)

    def _detach_clipboard(self):
        if self._clip_handler_id:
            try:
                self.get_clipboard().disconnect(self._clip_handler_id)
            except Exception:
                pass
            self._clip_handler_id = 0

    def _on_local_clip_changed(self, cb):
        if not self.connected or self._closed or not self.is_active():
            return
        self._sync_local_clipboard(cb)

    def _sync_local_clipboard(self, cb=None):
        if not self.connected or self._closed:
            return
        cb = cb or self.get_clipboard()

        def on_read(source, res):
            try:
                text = source.read_text_finish(res)
            except GLib.Error:
                return
            if text and text != self._remote_clip and text != self._last_sent_clip:
                self._last_sent_clip = text
                if self.session is not None:
                    self.session.call(self.session.client.send_clip, text)

        cb.read_text_async(None, on_read)

    # ---------------------------------------------------------------- display & settings popover

    def _save_host_setting(self, **kwargs):
        self.saved_hosts.update_host(self.origin, settings=kwargs)

    def _rebuild_display_menu(self):
        while (child := self.display_box.get_first_child()) is not None:
            self.display_box.remove(child)

        def add_section(label):
            lb = Gtk.Label(label=label, xalign=0)
            lb.add_css_class("caption-heading")
            lb.add_css_class("dim-label")
            self.display_box.append(lb)

        def add_btn(label, cb, active=False):
            b = Gtk.Button(label=("✓ " if active else "   ") + label)
            b.add_css_class("flat")
            b.set_halign(Gtk.Align.FILL)
            b.connect("clicked", lambda *_: (cb(), self.display_popover.popdown(), self.canvas.grab_focus()))
            self.display_box.append(b)

        modes = self.last_modes or {}
        monitors = modes.get("monitors") or []
        if len(monitors) > 1:
            add_section("Monitor")
            cur_mon = modes.get("monitor")
            for m in monitors:
                name = m.get("name", "")
                lbl = "%s (%dx%d)%s" % (name, m.get("w", 0), m.get("h", 0), " · primary" if m.get("primary") else "")
                add_btn(lbl, lambda n=name: self.session and self.session.call(self.session.client.send_monitor, n), active=(cur_mon == name))
            add_btn("All monitors", lambda: self.session and self.session.call(self.session.client.send_monitor, "all"), active=(cur_mon == "all"))
            self.display_box.append(Gtk.Separator())

        fit_scales = modes.get("fit_scales") or []
        if fit_scales:
            add_section("Fit to this window")
            fitted = modes.get("fitted")
            for sc in fit_scales:
                is_cur = bool(fitted and len(fitted) >= 3 and fitted[2] == sc)
                add_btn("Fit this window (%d%%)" % sc, lambda s=sc: self._send_fit(s), active=is_cur)
            self.display_box.append(Gtk.Separator())

        res_list = modes.get("modes") or []
        if res_list:
            add_section("Resolution")
            cur = modes.get("current") or []
            for r in res_list[:6]:
                if len(r) == 2:
                    add_btn("%d×%d" % (r[0], r[1]), lambda w=r[0], h=r[1]: self.session and self.session.call(self.session.client.send_res_mode, w, h), active=(cur == r and not modes.get("fitted")))
            if modes.get("changed"):
                add_btn("Restore native", lambda: self.session and self.session.call(self.session.client.send_res_native))
            self.display_box.append(Gtk.Separator())

        add_section("Quality")
        for label, kbps in viewer_net.QUALITY_PRESETS:
            add_btn("%s (%d Mbit/s)" % (label, kbps // 1000), lambda k=kbps: self._set_bitrate(k), active=(self.bitrate == kbps))
        self.display_box.append(Gtk.Separator())

        add_section("Frame rate & options")
        fps_row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=4)
        for f in (30, 60, 120):
            b = Gtk.ToggleButton(label="%d fps" % f, active=(self.fps == f))
            b.add_css_class("flat")
            b.connect("toggled", lambda btn, val=f: btn.get_active() and self._set_fps(val))
            fps_row.append(b)
        self.display_box.append(fps_row)

        chk_444 = Gtk.CheckButton(label="Full colour (4:4:4 at 30+ Mbit/s)", active=self.allow_444)
        chk_444.connect("toggled", self._on_toggle_444)
        self.display_box.append(chk_444)

        chk_gpu = Gtk.CheckButton(label="Use more host GPU (CUDA)", active=self.full_gpu)
        chk_gpu.connect("toggled", self._on_toggle_gpu)
        self.display_box.append(chk_gpu)

        chk_stats = Gtk.CheckButton(label="Show live stats", active=self.show_stats)
        chk_stats.connect("toggled", self._on_toggle_stats)
        self.display_box.append(chk_stats)

    def _send_fit(self, scale):
        if self.session is None:
            return
        self._fit_scale = int(scale)
        self._save_host_setting(fit_scale=self._fit_scale)
        pw, ph = self.canvas.physical_size()
        self.session.call(self.session.client.send_res_fit, pw, ph, self._fit_scale)

    def _set_bitrate(self, kbps):
        self.bitrate = int(kbps)
        self._save_host_setting(bitrate=self.bitrate)
        if self.session is not None and self.connected:
            self.session.call(self.session.client.send_cfg, bitrate=self.bitrate)
        self._rebuild_display_menu()

    def _set_fps(self, fps):
        self.fps = int(fps)
        self._save_host_setting(fps=self.fps)
        if self.session is not None and self.connected:
            self.session.call(self.session.client.send_cfg, fps=self.fps)
        self._rebuild_display_menu()

    def _on_toggle_444(self, btn):
        self.allow_444 = btn.get_active()
        self._save_host_setting(allow_444=self.allow_444)
        if self.connected:
            self._toast("Full colour preference saved (applies on reconnect)")

    def _on_toggle_gpu(self, btn):
        self.full_gpu = btn.get_active()
        self._save_host_setting(full_gpu=self.full_gpu)
        if self.session is not None and self.connected:
            self.session.call(self.session.client.send_cfg, gpu="full" if self.full_gpu else "lean")

    def _on_toggle_stats(self, btn):
        self.show_stats = btn.get_active()
        self._save_host_setting(stats=self.show_stats)
        self._update_stats_label()

    def _on_audio_toggled(self, btn):
        self.audio_on = btn.get_active()
        btn.set_icon_name("audio-volume-high-symbolic" if self.audio_on else "audio-volume-muted-symbolic")
        self._save_host_setting(audio=self.audio_on)
        if not self.audio_on:
            self.audio_player.stop()
        if self.session is not None and self.connected:
            self.session.call(self.session.client.set_audio, self.audio_on)
        self.canvas.grab_focus()

    def _on_open_files(self, _btn):
        if self.session is None or not self.connected:
            return
        if self._files_dialog is None:
            self._files_dialog = FilesDialog(self, self.session)
            self._files_dialog.connect("close-request", lambda *_: setattr(self, "_files_dialog", None) or False)
        self._files_dialog.present()

    def _on_toggle_fullscreen(self, _btn):
        if self._fullscreen:
            self.unfullscreen()
            self._fullscreen = False
            self.fs_btn.set_icon_name("view-fullscreen-symbolic")
        else:
            self.fullscreen()
            self._fullscreen = True
            self.fs_btn.set_icon_name("view-restore-symbolic")
        self.canvas.grab_focus()

    # ---------------------------------------------------------------- input wiring

    def _wire_input(self):
        # Keyboard (evdev + 8 -> W3C code)
        key_ctrl = Gtk.EventControllerKey()
        key_ctrl.connect("key-pressed", self._on_key_pressed)
        key_ctrl.connect("key-released", self._on_key_released)
        self.canvas.add_controller(key_ctrl)

        # Focus enter/leave -> release all held keys on blur, sync clipboard on focus
        focus_ctrl = Gtk.EventControllerFocus()
        focus_ctrl.connect("leave", self._on_focus_leave)
        focus_ctrl.connect("enter", lambda *_: self._sync_local_clipboard())
        self.canvas.add_controller(focus_ctrl)

        # Pointer motion (coalesced at display frame rate; zero idle tick)
        motion = Gtk.EventControllerMotion()
        motion.connect("motion", self._on_pointer_motion)
        self.canvas.add_controller(motion)

        # Mouse buttons (all buttons)
        click = Gtk.GestureClick(button=0)
        click.connect("pressed", self._on_mouse_pressed)
        click.connect("released", self._on_mouse_released)
        self.canvas.add_controller(click)

        # Scroll wheel (1/120 notch units)
        scroll = Gtk.EventControllerScroll(flags=Gtk.EventControllerScrollFlags.BOTH_AXES)
        scroll.connect("scroll", self._on_scroll)
        self.canvas.add_controller(scroll)

        # Drag-and-drop local files directly onto the desktop canvas -> upload to inbox
        drop = Gtk.DropTarget.new(Gdk.FileList, Gdk.DragAction.COPY)
        drop.connect("drop", self._on_canvas_drop)
        self.canvas.add_controller(drop)

    def _on_key_pressed(self, _ctrl, _keyval, keycode, _state):
        if not self.connected or self.session is None:
            return False
        code = keycode_to_w3c(keycode)
        if not code:
            return False
        self._held_keys.add(code)
        self.session.call(self.session.client.send_key, code, True)
        return True

    def _on_key_released(self, _ctrl, _keyval, keycode, _state):
        if not self.connected or self.session is None:
            return False
        code = keycode_to_w3c(keycode)
        if not code:
            return False
        self._held_keys.discard(code)
        self.session.call(self.session.client.send_key, code, False)
        return True

    def _on_focus_leave(self, _ctrl):
        if self._held_keys or self.connected:
            self._held_keys.clear()
            if self.session is not None and self.connected:
                self.session.call(self.session.client.send_rel)

    def _on_pointer_motion(self, _ctrl, x, y):
        if not self.connected or self.session is None:
            return
        pt = self.canvas.widget_to_remote(x, y)
        if pt is None:
            return
        self._pending_move = pt
        if not self._move_tick_id:
            self._move_tick_id = self.canvas.add_tick_callback(self._flush_move)

    def _flush_move(self, _widget, _clock):
        self._move_tick_id = 0
        pt = self._pending_move
        self._pending_move = None
        if pt is not None and self.connected and self.session is not None:
            self.session.call(self.session.client.send_mouse_move, pt[0], pt[1])
        return GLib.SOURCE_REMOVE

    def _on_mouse_pressed(self, gesture, _n_press, x, y):
        self.canvas.grab_focus()
        if not self.connected or self.session is None:
            return
        dom = _GTK_TO_DOM_BUTTON.get(gesture.get_current_button())
        if dom is None:
            return
        pt = self.canvas.widget_to_remote(x, y)
        if pt is not None:
            self.session.call(self.session.client.send_mouse_button, dom, True, pt[0], pt[1])

    def _on_mouse_released(self, gesture, _n_press, x, y):
        if not self.connected or self.session is None:
            return
        dom = _GTK_TO_DOM_BUTTON.get(gesture.get_current_button())
        if dom is None:
            return
        pt = self.canvas.widget_to_remote(x, y)
        if pt is not None:
            self.session.call(self.session.client.send_mouse_button, dom, False, pt[0], pt[1])

    def _on_scroll(self, _ctrl, dx, dy):
        if not self.connected or self.session is None:
            return False
        sx = int(round(dx * 120.0))
        sy = int(round(dy * 120.0))
        if sx or sy:
            self.session.call(self.session.client.send_wheel, sx, sy)
        return True

    def _on_canvas_drop(self, _target, val, _x, _y):
        if not self.connected or self.session is None or not isinstance(val, Gdk.FileList):
            return False
        paths = [f.get_path() for f in val.get_files() if f.get_path() and os.path.isfile(f.get_path())]
        if not paths:
            return False

        def upload_all():
            fs_client, info = self.session.call_coro(self.session.client.request_fs()).result(timeout=10.0)
            inbox = info.get("inbox") or info.get("home") or "/"
            uploaded = []
            for p in paths:
                remote = posixpath.join(inbox, os.path.basename(p))
                res = self.session.call_coro(fs_client.upload_file(p, remote, exists="rename")).result()
                uploaded.append(os.path.basename(res.get("path") or remote))
            return uploaded

        def done(res):
            if isinstance(res, Exception):
                self._toast("Upload failed: %s" % res)
            else:
                self._toast("Sent %d file%s to Desktop" % (len(res), "" if len(res) == 1 else "s"))
            return False

        self._toast("Uploading %d file%s…" % (len(paths), "" if len(paths) == 1 else "s"))
        _bg(upload_all, done)
        return True

    def _on_suspended_changed(self, _win, _pspec):
        if not self.connected or self.session is None:
            return
        suspended = bool(self.get_property("suspended"))
        if suspended and not self._paused_for_suspend:
            self._paused_for_suspend = True
            self.session.call(self.session.client.send_stop)
        elif not suspended and self._paused_for_suspend:
            self._paused_for_suspend = False
            self.session.call(self.session.client.send_start, self.fps, self.bitrate, "full" if self.full_gpu else "lean")

    def _on_close_request(self, _win):
        self.teardown()
        return False

    def teardown(self):
        if self._closed:
            return
        self._closed = True
        self._detach_clipboard()
        if self._files_dialog is not None:
            self._files_dialog.close()
            self._files_dialog = None
        if self.session is not None:
            if self.connected:
                self.session.call(self.session.client.send_rel)
            self.session.stop()
            self.session = None
        self.decoder.close()
        self.audio_player.stop()


# ---------------------------------------------------------------- ConnectPage (for gui.py)

class ConnectPage(Gtk.Box):
    """Native Adwaita Connect tab embedded in Darpan's main window (Full App only)."""

    def __init__(self, main_window, saved_hosts=None):
        super().__init__(orientation=Gtk.Orientation.VERTICAL)
        self.main_window = main_window
        self.saved_hosts = saved_hosts or viewer_keys.SavedHosts()
        self._discovered = []
        self._host_rows = []
        self._discovering = False

        page = Adw.PreferencesPage()
        self.append(page)

        # --- network selector
        net_group = Adw.PreferencesGroup(
            title="Network",
            description="Darpan connects directly through its bundled Tailscale network, or through this computer’s own network.",
        )
        self.net_status = Adw.ActionRow(title="Private network", subtitle="Checking…")
        self.net_signin_btn = Gtk.Button(label="Sign in", valign=Gtk.Align.CENTER, visible=False)
        self.net_signin_btn.add_css_class("suggested-action")
        self.net_signin_btn.connect("clicked", self._on_signin)
        self.net_status.add_suffix(self.net_signin_btn)
        net_group.add(self.net_status)

        self.net_mode = Adw.ComboRow(title="Connect using")
        self.net_mode.set_model(Gtk.StringList.new(["Darpan private network (Tailscale)", "This PC’s network"]))
        cur_mode = self.saved_hosts.get_pref("network_mode", "tailscale")
        self.net_mode.set_selected(1 if cur_mode == "system" else 0)
        self.net_mode.connect("notify::selected", self._on_network_mode_changed)
        net_group.add(self.net_mode)
        page.add(net_group)

        # --- discovered & saved computers
        self.hosts_group = Adw.PreferencesGroup(title="Computers")
        self.refresh_btn = Gtk.Button(icon_name="view-refresh-symbolic", tooltip_text="Refresh computers", valign=Gtk.Align.CENTER)
        self.refresh_btn.add_css_class("flat")
        self.refresh_btn.connect("clicked", lambda *_: self.refresh_peers())
        self.hosts_group.set_header_suffix(self.refresh_btn)

        self.empty_row = Adw.ActionRow(
            title="No computers yet",
            subtitle="Sign in to Tailscale to find your computers automatically, or enter an address below.",
        )
        self.empty_row.add_css_class("dim-label")
        self.hosts_group.add(self.empty_row)
        page.add(self.hosts_group)

        # --- connect by address
        manual = Adw.PreferencesGroup(title="Connect by address")
        self.addr_entry = Adw.EntryRow(title="Address (e.g. workstation.example.ts.net)")
        self.addr_entry.connect("entry-activated", self._on_manual_connect)
        go_btn = Gtk.Button(label="Connect", valign=Gtk.Align.CENTER)
        go_btn.add_css_class("suggested-action")
        go_btn.connect("clicked", self._on_manual_connect)
        self.addr_entry.add_suffix(go_btn)
        manual.add(self.addr_entry)
        page.add(manual)

        self._render_hosts()

    def current_network_mode(self):
        return "system" if self.net_mode.get_selected() == 1 else "tailscale"

    def _on_network_mode_changed(self, _row, _pspec):
        self.saved_hosts.set_pref("network_mode", self.current_network_mode())

    def _on_signin(self, btn):
        btn.set_sensitive(False)

        def login():
            if subprocess.run(["systemctl", "--user", "is-active", "--quiet", "darpan-net.service"]).returncode:
                subprocess.run(["systemctl", "--user", "start", "darpan-net.service"])
                for _ in range(30):
                    if tailscale.status() is not None:
                        break
                    time.sleep(0.25)
            return tailscale.login(config.hostname().lower())

        def done(url):
            btn.set_sensitive(True)
            if isinstance(url, Exception):
                self.main_window._toast("Sign-in failed: %s" % url)
            elif url:
                _open_url(url)
                self.main_window._toast("Finish signing in in your browser")
            self.refresh_peers()
            return False

        _bg(login, done)

    def refresh_peers(self):
        if self._discovering:
            return
        self._discovering = True
        self.refresh_btn.set_sensitive(False)
        mode = self.current_network_mode()

        def work():
            return viewer_net.discover_peers(network_mode=mode, timeout=2.5)

        def done(res):
            self._discovering = False
            self.refresh_btn.set_sensitive(True)
            if isinstance(res, Exception):
                self.net_status.set_subtitle("Error: %s" % res)
                return False
            ts = res.get("tailscale") or {}
            st = ts.get("state")
            if st == "Running":
                self.net_status.set_subtitle("Connected%s" % (" as " + ts["user"] if ts.get("user") else ""))
                self.net_signin_btn.set_visible(False)
            elif st == "stopped":
                self.net_status.set_subtitle("Not running")
                self.net_signin_btn.set_visible(True)
            else:
                self.net_status.set_subtitle("Sign in required" if st == "NeedsLogin" else str(st or "Unknown"))
                self.net_signin_btn.set_visible(True)
            self._discovered = [p for p in (res.get("peers") or []) if p.get("darpan")]
            self._render_hosts()
            return False

        _bg(work, done)

    def _render_hosts(self):
        for r in self._host_rows:
            self.hosts_group.remove(r)
        self._host_rows = []

        merged = {}
        for saved in self.saved_hosts.list_hosts():
            merged[saved["origin"]] = {
                "origin": saved["origin"],
                "host": saved.get("host") or viewer_keys.parse_origin(saved["origin"])[1],
                "custom_name": saved.get("custom_name") or "",
                "emoji": saved.get("emoji") or "",
                "has_key": bool(saved.get("has_key")),
                "saved": True,
                "online": None,
                "direct": None,
                "relay": "",
                "ver": None,
            }
        for peer in self._discovered:
            orig = viewer_keys.normalize_origin(peer["origin"])
            rec = merged.get(orig) or {
                "origin": orig,
                "host": peer.get("host") or orig,
                "custom_name": "",
                "emoji": "",
                "has_key": False,
                "saved": False,
            }
            rec["online"] = bool(peer.get("online"))
            rec["direct"] = bool(peer.get("direct"))
            rec["relay"] = peer.get("relay") or ""
            rec["ver"] = peer.get("ver")
            merged[orig] = rec

        items = sorted(
            merged.values(),
            key=lambda r: (not bool(r.get("online")), not r.get("has_key"), (r.get("custom_name") or r["host"]).casefold()),
        )
        self.empty_row.set_visible(not items)

        for rec in items:
            title = rec.get("custom_name") or rec["host"]
            sub_parts = [rec["origin"]]
            if rec.get("online") is True:
                sub_parts.append("direct" if rec.get("direct") else ("relay " + rec["relay"] if rec.get("relay") else "online"))
            if rec.get("has_key"):
                sub_parts.append("password saved")
            row = Adw.ActionRow(title=title, subtitle=" · ".join(sub_parts))
            if rec.get("emoji"):
                em = Gtk.Label(label=rec["emoji"])
                em.add_css_class("title-2")
                row.add_prefix(em)
            else:
                row.add_prefix(Gtk.Image.new_from_icon_name("computer-symbolic"))

            conn_btn = Gtk.Button(label="Connect", valign=Gtk.Align.CENTER)
            conn_btn.add_css_class("suggested-action")
            conn_btn.connect("clicked", lambda _b, o=rec["origin"]: self.open_viewer(o))
            row.add_suffix(conn_btn)

            more = Gtk.MenuButton(icon_name="view-more-symbolic", valign=Gtk.Align.CENTER, tooltip_text="Options")
            more.add_css_class("flat")
            pop = Gtk.Popover()
            pbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4, margin_start=6, margin_end=6, margin_top=6, margin_bottom=6)

            def add_opt(lbl, cb, destructive=False):
                b = Gtk.Button(label=lbl)
                b.add_css_class("flat")
                if destructive:
                    b.add_css_class("destructive-action")
                b.connect("clicked", lambda *_: (pop.popdown(), cb()))
                pbox.append(b)

            add_opt("Rename…", lambda o=rec["origin"], cur=title: self._rename_host(o, cur))
            add_opt("Choose icon…", lambda o=rec["origin"], cur=rec.get("emoji", ""): self._choose_emoji(o, cur))
            if rec.get("has_key"):
                add_opt("Forget saved password", lambda o=rec["origin"]: (self.saved_hosts.forget_key(o), self._render_hosts()))
            if rec.get("saved"):
                add_opt("Remove", lambda o=rec["origin"]: (self.saved_hosts.forget(o), self._render_hosts()), destructive=True)
            pop.set_child(pbox)
            more.set_popover(pop)
            row.add_suffix(more)

            self.hosts_group.add(row)
            self._host_rows.append(row)

    def _rename_host(self, origin, current):
        d = Adw.AlertDialog(heading="Rename computer")
        entry = Adw.EntryRow(title="Display name", text=current)
        lb = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
        lb.add_css_class("boxed-list")
        lb.append(entry)
        d.set_extra_child(lb)
        d.add_response("cancel", "Cancel")
        d.add_response("save", "Save")
        d.set_response_appearance("save", Adw.ResponseAppearance.SUGGESTED)
        d.set_default_response("save")

        def on_resp(_dlg, resp):
            if resp == "save":
                self.saved_hosts.update_host(origin, custom_name=entry.get_text())
                self._render_hosts()

        d.connect("response", on_resp)
        d.present(self.main_window)

    def _choose_emoji(self, origin, _current):
        d = Adw.AlertDialog(heading="Choose an icon")
        flow = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6, halign=Gtk.Align.CENTER)
        for em in _EMOJIS:
            b = Gtk.Button(label=em or "Default")
            b.add_css_class("flat")
            b.connect("clicked", lambda _b, val=em: (self.saved_hosts.update_host(origin, emoji=val), self._render_hosts(), d.close()))
            flow.append(b)
        d.set_extra_child(flow)
        d.add_response("cancel", "Cancel")
        d.present(self.main_window)

    def _on_manual_connect(self, *_):
        raw = self.addr_entry.get_text().strip()
        if not raw:
            return
        try:
            origin = viewer_keys.normalize_origin(raw)
        except ValueError as e:
            self.main_window._toast("Invalid address: %s" % e)
            return
        self.open_viewer(origin)

    def open_viewer(self, origin, password=None):
        win = ViewerWindow(
            self.main_window.get_application(),
            origin,
            password=password,
            saved_hosts=self.saved_hosts,
            network_mode=self.current_network_mode(),
        )
        win.connect("close-request", lambda *_: GLib.idle_add(self._render_hosts) and False)
        win.present()
        return win


def run_connect(origin, password=None, network_mode="tailscale"):
    """Standalone entry point for `darpan connect <origin>`."""
    config.ensure_dirs()
    norm = viewer_keys.normalize_origin(origin)
    GLib.set_prgname("dev.darpan.Darpan")
    GLib.set_application_name("Darpan")

    class _ConnectApp(Adw.Application):
        def __init__(self):
            super().__init__(application_id="dev.darpan.Darpan.Viewer", flags=Gio.ApplicationFlags.NON_UNIQUE)

        def do_activate(self):
            win = ViewerWindow(self, norm, password=password, network_mode=network_mode)
            win.present()

    return _ConnectApp().run([])
