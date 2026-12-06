"""Darpan status window (GTK 4 + libadwaita): address, password, network sign-in and
connected devices. All slow calls run on a worker thread; the UI never blocks."""
import importlib.util
import os
import re
import shutil
import subprocess
import threading
import time

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
from gi.repository import Adw, Gio, GLib, Gtk  # noqa: E402

from . import auth, config, control, login_screen, tailscale, update  # noqa: E402

APP_ID = "dev.darpan.Darpan"
HAS_VIEWER = importlib.util.find_spec("darpan.viewer") is not None


def _bg(fn, done=None):
    def run():
        try:
            res = fn()
        except Exception as e:  # surfaced in the UI, never crash the window
            res = e
        if done:
            GLib.idle_add(done, res)
    threading.Thread(target=run, daemon=True).start()


HTTPS_STEP = ("Tailscale asks once to allow secure addresses for your devices. Turn it on in the page that opens; "
              "Darpan finishes by itself.")
MAGICDNS_STEP = ("Tailscale asks once to turn on MagicDNS, which gives your devices their names. Turn it on in the "
                 "page that opens; Darpan finishes by itself.")


def _open(url):
    try:
        Gio.AppInfo.launch_default_for_uri(url, None)
    except GLib.Error:
        subprocess.Popen(["xdg-open", url])


_TS_STATES = {
    "Running": "Connected",
    "stopped": "Not running",
    "NoState": "Starting…",
    "Starting": "Starting…",
    "NeedsLogin": "Sign in required",
    "NeedsMachineAuth": "Waiting for approval",
    "Stopped": "Disconnected",
    "InUseOtherUser": "In use by another user",
}


def _ts_state_label(ts):
    state = (ts or {}).get("state")
    if state == "Running":
        return "Connected%s" % (" as " + ts["user"] if ts.get("user") else "")
    return _TS_STATES.get(state, state or "Unknown")


def _session_item(s):
    since = time.strftime("%H:%M", time.localtime(s["since"]))
    sub = "%s · since %s" % (s.get("user") or s["source"], since)
    if s.get("streaming"):                     # what it's getting: size, colour, bitrate, and on what
        sub += " · %d×%d" % (s["w"], s["h"])
        if s.get("chroma") == 444:
            sub += " · full colour"
        if s.get("kbps"):
            sub += " · %d Mbit/s" % round(s["kbps"] / 1000)
        if s.get("api") == "software":
            sub += " · encoded on the processor"
    elif s.get("paused"):                      # (not just between encoders: its window is hidden)
        sub += " · paused"
    return (s["sid"], s["client"] or "Unknown device", sub)


def _validate_password(a, b):
    if not a and not b:
        return False, ""
    if len(a) < 8:
        return False, "Use at least 8 characters (%d more)" % (8 - len(a))
    if not b:
        return False, "Repeat the password to confirm"
    if a != b:
        return False, "The passwords don’t match"
    return True, "Passwords match"


class Window(Adw.ApplicationWindow):
    def __init__(self, app, has_viewer=None):
        self.has_viewer = HAS_VIEWER if has_viewer is None else bool(has_viewer)
        super().__init__(
            application=app,
            title="Darpan" if self.has_viewer else "Darpan Host",
            default_width=540 if self.has_viewer else 480,
            default_height=680,
        )
        self.cfg = config.load()
        self.reveal = False
        self.serve_url = None
        self.last = None
        self._closed = False
        self._refresh_timer_id = 0
        self._update_timer_id = 0

        self.toasts = Adw.ToastOverlay()
        view = Adw.ToolbarView()
        header = Adw.HeaderBar()
        self.skip = Gtk.Button(label="Skip", visible=False, tooltip_text="Go to the settings")   # out of the steps
        self.skip.add_css_class("flat")
        self.skip.connect("clicked", self.on_onboarding_done)
        header.pack_end(self.skip)
        view.add_top_bar(header)
        self.update = Adw.Banner(button_label="Update")      # shown when APT knows a newer Darpan
        self.update.connect("button-clicked", self.on_update)
        view.add_top_bar(self.update)
        _bg(update.available, self._update_found)
        self._update_timer_id = GLib.timeout_add_seconds(3600, self._check_update)     # the system refreshes APT's lists daily
        page = Adw.PreferencesPage()
        # First run: a few friendly steps instead of the settings (which stay one "Done" away).
        self.stack = Gtk.Stack(transition_type=Gtk.StackTransitionType.CROSSFADE)
        loading = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12,
                          halign=Gtk.Align.CENTER, valign=Gtk.Align.CENTER)
        loading.append(Gtk.Spinner(spinning=True, width_request=32, height_request=32))
        loading_lbl = Gtk.Label(label="Starting Darpan…")
        loading_lbl.add_css_class("dim-label")
        loading.append(loading_lbl)
        self.stack.add_named(loading, "blank")              # until the first refresh knows which
        self.stack.add_named(page, "main")
        self._build_onboarding()
        self.onboarding = None               # decided on the first refresh: already set up or not
        self.signing_in = False
        self.publish_at = 0.0

        self.view_stack = None
        self.view_switcher = None
        self.connect_page = None
        if self.has_viewer:
            from . import viewer
            self.view_stack = Adw.ViewStack()
            self.connect_page = viewer.ConnectPage(self)
            c_page = self.view_stack.add_titled(self.connect_page, "connect", "Connect")
            c_page.set_icon_name("computer-symbolic")
            s_page = self.view_stack.add_titled(self.stack, "share", "Share this PC")
            s_page.set_icon_name("network-workgroup-symbolic")
            self.view_switcher = Adw.ViewSwitcher(stack=self.view_stack, policy=Adw.ViewSwitcherPolicy.WIDE)
            header.set_title_widget(self.view_switcher)
            self.view_stack.set_visible_child_name("connect")
            self.view_stack.connect("notify::visible-child-name", self._on_tab_changed)
            view.set_content(self.view_stack)
        else:
            view.set_content(self.stack)

        self.toasts.set_child(view)
        self.set_content(self.toasts)

        # --- status
        g = Adw.PreferencesGroup()
        self.status = Adw.ActionRow(title="Checking…")
        self.status_icon = Gtk.Image.new_from_icon_name("content-loading-symbolic")
        self.status_icon.set_pixel_size(24)
        self.status.add_prefix(self.status_icon)
        self.status_btn = Gtk.Button(valign=Gtk.Align.CENTER, visible=False)
        self.status_btn.add_css_class("suggested-action")
        self.status_btn.connect("clicked", self.on_status_action)
        self.status.add_suffix(self.status_btn)
        g.add(self.status)
        page.add(g)

        # --- how to connect
        g = Adw.PreferencesGroup(title="Connect from another computer")
        self.addr = Adw.ActionRow(title="Address", subtitle="—", subtitle_selectable=True, use_markup=False)
        self.addr_copy = self._icon_button("edit-copy-symbolic", "Copy address", lambda *_: self._copy(self.serve_url))
        self.addr_copy.set_visible(False)
        self.addr.add_suffix(self.addr_copy)
        g.add(self.addr)
        self.pw = Adw.ActionRow(title="Password", subtitle="•" * 12)
        self.pw_eye = self._icon_button("view-reveal-symbolic", "Show password", self.on_reveal)
        self.pw_eye.set_visible(False)
        self.pw.add_suffix(self.pw_eye)
        self.pw_copy = self._icon_button("edit-copy-symbolic", "Copy password", self.on_copy_password)
        self.pw_copy.set_visible(False)
        self.pw.add_suffix(self.pw_copy)
        change = Gtk.MenuButton(icon_name="document-edit-symbolic", valign=Gtk.Align.CENTER, tooltip_text="Change password")
        change.add_css_class("flat")
        menu = Gio.Menu()
        menu.append("Choose my own…", "win.set-password")
        menu.append("Generate a new one", "win.new-password")
        change.set_menu_model(menu)
        self.pw.add_suffix(change)
        g.add(self.pw)
        page.add(g)
        for name, cb in (("set-password", self.on_set_password), ("new-password", self.on_new_password)):
            a = Gio.SimpleAction.new(name, None)
            a.connect("activate", cb)
            self.add_action(a)

        # --- network
        g = Adw.PreferencesGroup(title="Private network",
                                 description="Tailscale links this computer and your devices end-to-end encrypted. "
                                             "Nothing is exposed to the internet.")
        self.net = Adw.ActionRow(title="Tailscale", subtitle="…", use_markup=False)
        g.add(self.net)
        page.add(g)

        g = Adw.PreferencesGroup(title="After a restart")
        self.login = Adw.SwitchRow(title="Show the login screen",
                                   subtitle="Log in from your other device, with nobody at this computer",
                                   active=login_screen.on())
        if login_screen.others():
            self.login.set_subtitle("Other people log in here too: your account would see what they type "
                                    "at the login screen")
        self.login.connect("notify::active", self.on_login_screen)
        g.add(self.login)
        page.add(g)

        # --- sessions
        self.sessions = Adw.PreferencesGroup(title="Connected devices")
        self.none_row = Adw.ActionRow(title="Nobody is connected")
        self.none_row.add_css_class("dim-label")
        self.sessions.add(self.none_row)
        self.session_rows = []
        self.session_state = []
        page.add(self.sessions)

        # --- about
        g = Adw.PreferencesGroup()
        self.enc = Adw.ActionRow(title="Video encoder", subtitle="…", use_markup=False)
        g.add(self.enc)
        g.add(Adw.ActionRow(title="Version", subtitle=config.VERSION, subtitle_selectable=True))
        page.add(g)

        self.connect("close-request", self._on_close_request)
        if self._share_tab_visible():
            self.refresh(force=True)
        if self.connect_page is not None:
            self.connect_page.refresh_peers()
        self._refresh_timer_id = GLib.timeout_add_seconds(2, self.refresh)

    def _on_close_request(self, _win):
        self._closed = True
        for attr in ("_refresh_timer_id", "_update_timer_id"):
            tid = getattr(self, attr, 0)
            if tid:
                GLib.source_remove(tid)
                setattr(self, attr, 0)
        return False

    def _share_tab_visible(self):
        return self.view_stack is None or self.view_stack.get_visible_child_name() == "share"

    def _on_tab_changed(self, _stack, _pspec):
        on_share = self._share_tab_visible()
        self.skip.set_visible(bool(self.onboarding) and on_share)
        if on_share:
            self.refresh(force=True)
        elif self.connect_page is not None:
            self.connect_page.refresh_peers()

    # ---------------------------------------------------------------- onboarding
    def _step(self, name, icon, title, description, *children):
        sp = Adw.StatusPage(icon_name=icon, title=title, description=description)
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=14, halign=Gtk.Align.CENTER)
        for c in children:
            box.append(c)
        sp.set_child(box)
        self.stack.add_named(sp, name)
        return sp

    @staticmethod
    def _pill(label, cb):
        b = Gtk.Button(label=label, halign=Gtk.Align.CENTER)
        b.add_css_class("pill")
        b.add_css_class("suggested-action")
        b.connect("clicked", cb)
        return b

    @staticmethod
    def _note(markup):
        lb = Gtk.Label(wrap=True, justify=Gtk.Justification.CENTER, max_width_chars=46, use_markup=True)
        lb.set_markup(markup)
        lb.add_css_class("dim-label")
        return lb

    def _build_onboarding(self):
        self._step("welcome", "darpan", "Welcome to Darpan",
                   "Use this computer from Mac, Windows or any browser.\nPrivate, and free.",
                   self._pill("Get started", self.on_get_started),
                   self._note("No account with us. You sign in with Google, Apple, GitHub or Microsoft through "
                              "Tailscale, which links your devices privately."))
        spinner = Gtk.Spinner(spinning=True, width_request=32, height_request=32)
        again = Gtk.Button(label="Open the sign-in page again", halign=Gtk.Align.CENTER)
        again.add_css_class("flat")
        again.connect("clicked", lambda *_: self.on_get_started(None))
        self._step("signin", "web-browser-symbolic", "Finish in your browser",
                   "Tailscale's sign-in page is open in your browser. Darpan carries on by itself when you're done.",
                   spinner, again)
        self._step("working", "network-workgroup-symbolic", "Almost there",
                   "Making this computer's secure address on your private network…",
                   Gtk.Spinner(spinning=True, width_request=32, height_request=32))
        self.https_url = None
        self.https_step = self._step("https", "channel-secure-symbolic", "One last click", HTTPS_STEP,
                                     self._pill("Open the page", lambda *_: self.https_url and _open(self.https_url)))
        self.ready_pw = Gtk.Label(selectable=True)
        self.ready_pw.add_css_class("title-1")
        self.ready_pw.add_css_class("monospace")
        pw_row = Gtk.Box(spacing=6, halign=Gtk.Align.CENTER)
        pw_row.append(self.ready_pw)
        self.ready_pw_copy = self._icon_button("edit-copy-symbolic", "Copy password", self.on_copy_password)
        pw_row.append(self.ready_pw_copy)
        self.ready_dl = self._note("")
        self.ready_addr = Gtk.Label(selectable=True, wrap=True, max_width_chars=46)
        self.ready_addr.add_css_class("dim-label")
        addr_row = Gtk.Box(spacing=4, halign=Gtk.Align.CENTER)
        addr_row.append(self.ready_addr)
        self.ready_addr_copy = self._icon_button("edit-copy-symbolic", "Copy address", lambda *_: self._copy(self.serve_url))
        addr_row.append(self.ready_addr_copy)
        browser = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        browser.append(self._note("From a browser on another device:"))
        browser.append(addr_row)
        self._step("ready", "emblem-ok-symbolic", "You're set",
                   "Open Darpan on your other computer and sign in with the same account. Then click this computer and "
                   "enter this password:",
                   pw_row, self.ready_dl, browser, self._pill("Done", self.on_onboarding_done))

    @staticmethod
    def _releases_url():
        """The latest releases page of the repository this package updates from (its APT source
        names it: the releases, or the repository's Pages site)."""
        try:
            for line in open("/etc/apt/sources.list.d/darpan.sources"):
                m = (re.match(r"URIs:\s*https://github\.com/([^/\s]+)/([^/\s]+)/", line) or
                     re.match(r"URIs:\s*https://([^./\s]+)\.github\.io/([^/\s]+)/", line))
                if m:
                    return "https://github.com/%s/%s/releases/latest" % m.groups()
        except OSError:
            pass
        return None

    @staticmethod
    def _first_run(ts, served):
        """Onboarding or not, from what the network says; None while it can't tell yet."""
        state = ts.get("state")
        if state == "Running":
            return not served                           # signed in: only publishing may be left
        if state == "NoState":
            return None                                 # still starting up
        if state == "stopped":                          # its daemon isn't running: was it ever set up?
            return not os.path.exists(os.path.join(config.data_dir(), "tailscale", "tailscaled.state"))
        return state == "NeedsLogin"

    def _onboard(self, st, ts, served):
        """Which step to show while setting up; publishes by itself once signed in."""
        state = ts.get("state")
        if state == "Running" and served:
            store = auth.AuthStore()
            pw = store.visible_password()
            self.ready_pw.set_label(pw or "your own password")
            self.ready_pw_copy.set_visible(bool(pw))
            dl = self._releases_url()
            self.ready_dl.set_markup('Need the Darpan app for Mac or Windows? <a href="%s">Download it</a>.'
                                     % GLib.markup_escape_text(dl) if dl else "")
            self.ready_dl.set_visible(bool(dl))
            self.ready_addr.set_label(self.serve_url or "")
            self.ready_addr_copy.set_visible(bool(self.serve_url))
            self.stack.set_visible_child_name("ready")
            self.skip.set_visible(False)                # "Done" is right there
        elif state == "Running":
            now = time.monotonic()
            if now >= self.publish_at:           # at most every 4 s, while Tailscale waits for the user
                self.publish_at = now + 4
                _bg(lambda: tailscale.serve(control.host_port(self.cfg["port"])), self._published)
            if self.stack.get_visible_child_name() != "https":
                self.stack.set_visible_child_name("working")
        elif self.signing_in:
            self.stack.set_visible_child_name("signin")
        else:
            self.stack.set_visible_child_name("welcome")

    def _published(self, res):
        if self._closed or isinstance(res, Exception) or not self.onboarding or not self._share_tab_visible():
            return False
        ok, msg = res
        if ok:
            self.refresh()
            return False
        if "MagicDNS" in msg:                    # turned on in Tailscale's DNS page too
            url, text = "https://login.tailscale.com/admin/dns", MAGICDNS_STEP
        elif msg.startswith("https://"):
            url, text = msg, HTTPS_STEP
        else:
            return False                         # e.g. just before sign-in completes: tried again soon
        if self.https_url != url:
            _open(url)                           # once; the button opens it again
        self.https_url = url
        self.https_step.set_description(text)
        self.stack.set_visible_child_name("https")
        return False

    def on_get_started(self, _btn):
        self.signing_in = True
        self.stack.set_visible_child_name("signin")

        def start():
            if subprocess.run(["systemctl", "--user", "is-active", "--quiet", "darpan-net.service"]).returncode:
                subprocess.run(["systemctl", "--user", "start", "darpan-net.service", "darpan.service"])
                for _ in range(40):                  # the network's daemon takes a moment to answer
                    if tailscale.status() is not None:
                        break
                    time.sleep(0.25)
            return tailscale.login(config.hostname().lower())

        def opened(url):
            if isinstance(url, Exception):
                self.signing_in = False
                self.stack.set_visible_child_name("welcome")
                self._toast("Couldn't start signing in: %s" % url)
            elif url:
                _open(url)
            self.refresh()
            return False
        _bg(start, opened)

    def on_onboarding_done(self, _btn):
        self.onboarding = False
        self.skip.set_visible(False)
        self.stack.set_visible_child_name("main")

    # ---------------------------------------------------------------- helpers
    def _icon_button(self, icon, tip, cb):
        b = Gtk.Button(icon_name=icon, valign=Gtk.Align.CENTER, tooltip_text=tip)
        b.add_css_class("flat")
        b.connect("clicked", cb)
        return b

    def _toast(self, text):
        self.toasts.add_toast(Adw.Toast(title=text, timeout=3))

    def _copy(self, text):
        if text:
            self.get_clipboard().set(text)
            self._toast("Copied")

    # ---------------------------------------------------------------- refresh
    def refresh(self, force=False):
        if self._closed:
            return False
        if not force and not self._share_tab_visible():
            return True

        def collect():
            try:
                st = control.request("status")
            except OSError:
                st = None
            ts = tailscale.summary()
            served = ts.get("state") == "Running" and tailscale.serving(st["port"] if st else self.cfg["port"])
            return st, ts, served
        _bg(collect, self.apply)
        return True

    def apply(self, res):
        if self._closed or isinstance(res, Exception):
            return False
        st, ts, served = res
        self.last = res
        if self.onboarding is None and self._share_tab_visible():
            self.onboarding = self._first_run(ts, served)
            if self.onboarding is False:
                self.stack.set_visible_child_name("main")
            self.skip.set_visible(bool(self.onboarding) and self._share_tab_visible())
        store = auth.AuthStore()
        visible = store.visible_password()
        self.pw.set_subtitle((visible if self.reveal else "•" * 12) if visible else
                             ("Your own password" if store.configured else "Not set"))
        self.pw_eye.set_visible(bool(visible))
        self.pw_copy.set_visible(bool(visible))
        state = ts.get("state")
        self.serve_url = ts.get("url") if served else None
        self.addr.set_subtitle(self.serve_url or "Available after the steps above")
        self.addr_copy.set_visible(bool(self.serve_url))
        self.net.set_subtitle(_ts_state_label(ts))

        if st is None:
            self._status("dialog-warning-symbolic", "Remote access is off", "The host service is not running.", "Start")
        elif state == "stopped":
            self._status("dialog-warning-symbolic", "Private network is off", "Start it to accept connections.", "Start")
        elif state != "Running":
            self._status("network-offline-symbolic", "Sign in to finish setup",
                         "Use any Google, Microsoft, GitHub or Apple account — free.", "Sign in")
        elif not served:
            self._status("network-workgroup-symbolic", "Almost ready", "Publish the secure address on your network.", "Publish")
        else:
            n = len(st.get("sessions") or [])
            self._status("emblem-ok-symbolic", "Ready for remote connections",
                         "%d device%s connected" % (n, "" if n == 1 else "s") if n else "Waiting for a connection", None)
        if st:
            gpu = st.get("encoder")
            if st.get("restart_for_gpu"):
                self.enc.set_subtitle("Restart to use the GPU after the NVIDIA driver update")
            else:
                self.enc.set_subtitle(("NVENC hardware · " + gpu) if gpu else "Software (x264)")
            self._sessions(st.get("sessions") or [])
        else:
            self.enc.set_subtitle("Not running")
            self._sessions([])
        if self.onboarding and self._share_tab_visible():
            self._onboard(st, ts, served)
        return False

    def _status(self, icon, title, sub, action):
        self.status_icon.set_from_icon_name(icon)
        self.status.set_title(title)
        self.status.set_subtitle(sub)
        self.status_btn.set_visible(bool(action))
        if action:
            self.status_btn.set_label(action)

    def _sessions(self, sessions):
        items = [_session_item(s) for s in sessions]
        if items == self.session_state:
            return
        if [x[0] for x in items] == [x[0] for x in self.session_state]:
            for row, (_sid, title, sub), prev in zip(self.session_rows, items, self.session_state):
                if title != prev[1]:
                    row.set_title(title)
                if sub != prev[2]:
                    row.set_subtitle(sub)
            self.session_state = items
            return
        for r in self.session_rows:
            self.sessions.remove(r)
        self.session_rows = []
        self.none_row.set_visible(not items)
        for sid, title, sub in items:
            row = Adw.ActionRow(title=title, subtitle=sub, use_markup=False)
            row.add_prefix(Gtk.Image.new_from_icon_name("computer-symbolic"))
            b = Gtk.Button(label="Disconnect", valign=Gtk.Align.CENTER)
            b.add_css_class("destructive-action")
            b.connect("clicked", lambda _b, sid=sid: _bg(lambda: control.request("kick", sid=sid),
                                                         lambda _r: self.refresh() and False))
            row.add_suffix(b)
            self.sessions.add(row)
            self.session_rows.append(row)
        self.session_state = items

    # ---------------------------------------------------------------- actions
    def on_status_action(self, btn):
        label = btn.get_label()
        if label == "Start":
            _bg(lambda: subprocess.run(["systemctl", "--user", "start", "darpan-net.service", "darpan.service"]),
                lambda _r: self.refresh() and False)
        elif label == "Sign in":
            btn.set_sensitive(False)

            def login():
                return tailscale.login(config.hostname().lower())

            def opened(url):
                btn.set_sensitive(True)
                if isinstance(url, Exception):
                    self._toast("Sign-in failed: %s" % url)
                elif url:
                    _open(url)
                    self._toast("Finish signing in in your browser")
                return False
            _bg(login, opened)
        elif label == "Publish":
            def publish():
                return tailscale.serve(control.host_port(self.cfg["port"]))

            def done(res):
                if isinstance(res, Exception):
                    self._toast("Failed: %s" % res)
                    return False
                ok, msg = res
                if ok:
                    self._toast("Published")
                elif msg.startswith("https://"):
                    _open(msg)
                    self._toast("Enable HTTPS for your tailnet in the browser, then press Publish again")
                else:
                    self._toast(msg[:120])
                self.refresh()
                return False
            _bg(publish, done)

    def _check_update(self):
        if self._closed:
            return False
        if self.update.get_sensitive():                        # not while one is being installed
            _bg(update.available, self._update_found)
        return True

    def _update_found(self, version):
        if self._closed:
            return False
        if isinstance(version, str):
            name = "Darpan" if self.has_viewer else "Darpan Host"
            self.update.set_title("%s %s is available" % (name, version))
        self.update.set_revealed(isinstance(version, str))
        return False

    def on_update(self, banner):
        banner.set_sensitive(False)
        banner.set_title("Updating…")

        def done(ok):
            darpan = shutil.which("darpan")
            if ok is True and darpan:
                os.execv(darpan, [darpan, "gui"])          # the new version's window
            banner.set_sensitive(True)
            _bg(update.available, self._update_found)
            if ok is not True:
                self._toast("Not updated")
        _bg(update.install, done)

    def on_login_screen(self, row, _pspec):
        want = row.get_active()
        if want == login_screen.on():
            return
        row.set_sensitive(False)

        def done(ok):
            row.set_sensitive(True)
            row.set_active(login_screen.on())       # cancelled: back as it was
            if ok is True and want:
                self._toast("From the next restart, Darpan shows the login screen")
        _bg(lambda: login_screen.turn(want), done)

    def on_reveal(self, *_):
        self.reveal = not self.reveal
        self.pw_eye.set_icon_name("view-conceal-symbolic" if self.reveal else "view-reveal-symbolic")
        if self.last:
            self.apply(self.last)

    def on_copy_password(self, *_):
        pw = auth.AuthStore().visible_password()
        if pw:
            self._copy(pw)
        else:
            self._toast("Your own password isn't stored — nothing to copy")

    def _changed(self):
        try:
            control.request("reload")
        except OSError:
            pass
        self.refresh()

    def on_new_password(self, *_):
        auth.AuthStore().generate()
        self.reveal = True
        self._changed()
        self._toast("New password generated")

    def on_set_password(self, *_):
        d = Adw.AlertDialog(heading="Choose a password", body="At least 8 characters. Devices that remembered the old one will ask again.")
        wrap = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
        box = Gtk.ListBox(selection_mode=Gtk.SelectionMode.NONE)
        box.add_css_class("boxed-list")
        e1 = Adw.PasswordEntryRow(title="New password")
        e2 = Adw.PasswordEntryRow(title="Repeat")
        box.append(e1)
        box.append(e2)
        hint = Gtk.Label(xalign=0, wrap=True, visible=False)
        hint.add_css_class("caption")
        hint.add_css_class("dim-label")
        wrap.append(box)
        wrap.append(hint)
        d.set_extra_child(wrap)
        d.add_response("cancel", "Cancel")
        d.add_response("save", "Save")
        d.set_response_appearance("save", Adw.ResponseAppearance.SUGGESTED)
        d.set_default_response("save")
        d.set_response_enabled("save", False)

        def validate(*_):
            valid, msg = _validate_password(e1.get_text(), e2.get_text())
            d.set_response_enabled("save", valid)
            hint.set_label(msg)
            hint.set_visible(bool(msg))
            if msg and not valid and e2.get_text():
                hint.add_css_class("error")
                hint.remove_css_class("dim-label")
            else:
                hint.remove_css_class("error")
                hint.add_css_class("dim-label")

        e1.connect("changed", validate)
        e2.connect("changed", validate)

        def resp(dialog, r):
            if r != "save":
                return
            a, b = e1.get_text(), e2.get_text()
            valid, msg = _validate_password(a, b)
            if not valid:
                self._toast(msg or "Use at least 8 characters")
            else:
                auth.AuthStore().set_password(a)
                self.reveal = False
                self._changed()
                self._toast("Password changed")
        d.connect("response", resp)
        d.present(self)


class App(Adw.Application):
    def __init__(self):
        super().__init__(application_id=APP_ID, flags=Gio.ApplicationFlags.DEFAULT_FLAGS)

    def do_activate(self):
        win = next((w for w in self.get_windows() if isinstance(w, Window)), None) or Window(self)
        win.present()


def main():
    config.ensure_dirs()
    GLib.set_prgname(APP_ID)          # WM_CLASS → matches dev.darpan.Darpan.desktop
    GLib.set_application_name("Darpan" if HAS_VIEWER else "Darpan Host")
    return App().run([])
