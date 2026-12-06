"""Saved viewer hosts, display metadata (custom name/emoji/settings), and derived auth keys.

Keys are PBKDF2-derived 32-byte secrets (never plaintext passwords) stored in GNOME Keyring via
libsecret asynchronously with a short timeout so a locked/headless keyring can never stall the
app or CI. When libsecret is unavailable, disabled (`DARPAN_NO_KEYRING=1`), or times out, keys
fall back transparently to the 0600 JSON file `~/.config/darpan/saved-hosts.json`.
"""
import base64
import ipaddress
import json
import os
import threading
import time
from urllib.parse import urlsplit

from . import config

KEYRING_SCHEMA_NAME = "dev.darpan.Darpan.ViewerKey"
KEYRING_TIMEOUT_MS = 1200


def _is_loopback_host(host):
    h = (host or "").strip().lower().strip("[]")
    if h in ("localhost",) or h.endswith(".localhost"):
        return True
    try:
        return ipaddress.ip_address(h).is_loopback
    except ValueError:
        return False


def normalize_origin(raw):
    """Canonicalize a user-entered address into 'scheme://host[:port]'."""
    s = (raw or "").strip()
    if not s:
        raise ValueError("address is empty")
    if "://" not in s:
        # Strip any accidental trailing path before inspecting host for default scheme.
        hostport = s.split("/", 1)[0]
        if hostport.startswith("["):
            host_only = hostport[1:hostport.find("]")] if "]" in hostport else hostport
        elif hostport.count(":") == 1:
            host_only = hostport.split(":", 1)[0]
        else:
            host_only = hostport
        scheme = "http" if _is_loopback_host(host_only) else "https"
        s = "%s://%s" % (scheme, s)
    parts = urlsplit(s)
    scheme = parts.scheme.lower()
    if scheme not in ("http", "https"):
        raise ValueError("unsupported scheme: %s" % scheme)
    host = parts.hostname
    if not host:
        raise ValueError("missing host in address")
    host = host.lower().rstrip(".")
    port = parts.port
    default_port = 443 if scheme == "https" else 80
    host_fmt = "[%s]" % host if ":" in host else host
    if port is None or port == default_port:
        return "%s://%s" % (scheme, host_fmt)
    return "%s://%s:%d" % (scheme, host_fmt, port)


def parse_origin(raw):
    """Return (canonical_origin, host, port, use_tls)."""
    origin = normalize_origin(raw)
    parts = urlsplit(origin)
    use_tls = parts.scheme == "https"
    port = parts.port or (443 if use_tls else 80)
    return origin, parts.hostname, port, use_tls


class _Keyring:
    """Async libsecret wrapper bounded by Gio.Cancellable so headless/locked keyrings never hang."""

    def __init__(self):
        self._ready = None
        self._secret = None
        self._gio = None
        self._glib = None
        self._schema = None

    def available(self):
        if os.environ.get("DARPAN_NO_KEYRING") == "1":
            return False
        if not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
            return False
        if self._ready is not None:
            return self._ready
        try:
            import gi
            gi.require_version("Secret", "1")
            from gi.repository import Gio, GLib, Secret
            self._secret = Secret
            self._gio = Gio
            self._glib = GLib
            self._schema = Secret.Schema.new(
                KEYRING_SCHEMA_NAME,
                Secret.SchemaFlags.NONE,
                {"origin": Secret.SchemaAttributeType.STRING},
            )
            self._ready = True
        except Exception:
            self._ready = False
        return self._ready

    def _run_async(self, start_fn, finish_fn):
        if not self.available():
            return False, None
        GLib = self._glib
        Gio = self._gio
        ctx = GLib.MainContext.new()
        loop = GLib.MainLoop.new(ctx, False)
        cancellable = Gio.Cancellable.new()
        result = {"ok": False, "val": None}

        def on_done(_src, res):
            try:
                result["val"] = finish_fn(res)
                result["ok"] = True
            except Exception:
                result["ok"] = False
            finally:
                loop.quit()

        def on_timeout():
            cancellable.cancel()
            loop.quit()
            return False

        timeout_src = GLib.timeout_source_new(KEYRING_TIMEOUT_MS)
        timeout_src.set_callback(on_timeout)
        timeout_src.attach(ctx)

        ctx.push_thread_default()
        try:
            start_fn(cancellable, on_done)
            loop.run()
        except Exception:
            return False, None
        finally:
            timeout_src.destroy()
            ctx.pop_thread_default()
        return result["ok"], result["val"]

    def store(self, origin, key_b64):
        if not self.available():
            return False
        Secret = self._secret
        ok, val = self._run_async(
            lambda cancel, cb: Secret.password_store(
                self._schema,
                {"origin": origin},
                Secret.COLLECTION_DEFAULT,
                "Darpan (%s)" % origin,
                key_b64,
                cancel,
                cb,
            ),
            Secret.password_store_finish,
        )
        return bool(ok and val)

    def lookup(self, origin):
        if not self.available():
            return None
        Secret = self._secret
        ok, val = self._run_async(
            lambda cancel, cb: Secret.password_lookup(
                self._schema,
                {"origin": origin},
                cancel,
                cb,
            ),
            Secret.password_lookup_finish,
        )
        return val if ok else None

    def clear(self, origin):
        if not self.available():
            return
        Secret = self._secret
        self._run_async(
            lambda cancel, cb: Secret.password_clear(
                self._schema,
                {"origin": origin},
                cancel,
                cb,
            ),
            Secret.password_clear_finish,
        )


class SavedHosts:
    """Persistent store for saved viewer hosts, custom names/emojis, prefs, and derived keys."""

    def __init__(self, path=None):
        self.path = path or os.path.join(config.config_dir(), "saved-hosts.json")
        self._lock = threading.Lock()
        self._keyring = _Keyring()
        self._data = {"version": 1, "prefs": {}, "hosts": {}}
        self.reload()

    def reload(self):
        with self._lock:
            try:
                with open(self.path, encoding="utf-8") as f:
                    d = json.load(f)
                if isinstance(d, dict):
                    self._data = {
                        "version": 1,
                        "prefs": dict(d.get("prefs") or {}),
                        "hosts": dict(d.get("hosts") or {}),
                    }
            except (FileNotFoundError, ValueError, OSError):
                self._data = {"version": 1, "prefs": {}, "hosts": {}}

    def _save_locked(self):
        config.write_private(self.path, json.dumps(self._data, indent=2, ensure_ascii=False) + "\n")

    def get_pref(self, key, default=None):
        with self._lock:
            return self._data["prefs"].get(key, default)

    def set_pref(self, key, value):
        with self._lock:
            self._data["prefs"][key] = value
            self._save_locked()

    def list_hosts(self):
        with self._lock:
            out = []
            for origin, rec in self._data["hosts"].items():
                item = dict(rec)
                item["origin"] = origin
                item["has_key"] = bool(rec.get("salt") and (rec.get("key_storage") == "keyring" or rec.get("key_b64")))
                item.pop("key_b64", None)
                out.append(item)
            out.sort(key=lambda r: (-(r.get("last_connected") or 0), (r.get("custom_name") or r.get("host") or r["origin"]).casefold()))
            return out

    def get(self, origin):
        try:
            origin = normalize_origin(origin)
        except ValueError:
            return None
        with self._lock:
            rec = self._data["hosts"].get(origin)
            if not rec:
                return None
            item = dict(rec)
            item["origin"] = origin
            item["has_key"] = bool(rec.get("salt") and (rec.get("key_storage") == "keyring" or rec.get("key_b64")))
            item.pop("key_b64", None)
            return item

    def get_key(self, origin, salt, iterations):
        """Return saved 32-byte derived key if salt and iter still match, else None."""
        try:
            origin = normalize_origin(origin)
        except ValueError:
            return None
        with self._lock:
            rec = self._data["hosts"].get(origin)
            if not rec:
                return None
            if rec.get("salt") != salt or int(rec.get("iter") or 0) != int(iterations):
                return None
            storage = rec.get("key_storage")
            key_b64 = rec.get("key_b64")
        if storage == "keyring":
            key_b64 = self._keyring.lookup(origin)
        if not key_b64:
            return None
        try:
            raw = base64.b64decode(key_b64)
            return raw if len(raw) == 32 else None
        except (ValueError, TypeError):
            return None

    def save_key(self, origin, key, salt, iterations, host=""):
        origin = normalize_origin(origin)
        key_b64 = base64.b64encode(key).decode("ascii")
        stored_in_keyring = self._keyring.store(origin, key_b64)
        with self._lock:
            rec = dict(self._data["hosts"].get(origin) or {})
            if host:
                rec["host"] = host
            elif not rec.get("host"):
                rec["host"] = parse_origin(origin)[1]
            rec["salt"] = salt
            rec["iter"] = int(iterations)
            rec["last_connected"] = int(time.time())
            if stored_in_keyring:
                rec["key_storage"] = "keyring"
                rec.pop("key_b64", None)
            else:
                rec["key_storage"] = "file"
                rec["key_b64"] = key_b64
            self._data["hosts"][origin] = rec
            self._save_locked()
        return "keyring" if stored_in_keyring else "file"

    def touch(self, origin, host=""):
        origin = normalize_origin(origin)
        with self._lock:
            rec = dict(self._data["hosts"].get(origin) or {})
            if host:
                rec["host"] = host
            elif not rec.get("host"):
                rec["host"] = parse_origin(origin)[1]
            rec["last_connected"] = int(time.time())
            self._data["hosts"][origin] = rec
            self._save_locked()

    def update_host(self, origin, *, custom_name=None, emoji=None, host=None, settings=None):
        origin = normalize_origin(origin)
        with self._lock:
            rec = dict(self._data["hosts"].get(origin) or {})
            if host is not None:
                rec["host"] = host
            elif not rec.get("host"):
                rec["host"] = parse_origin(origin)[1]
            if custom_name is not None:
                name = custom_name.strip()
                if name:
                    rec["custom_name"] = name
                else:
                    rec.pop("custom_name", None)
            if emoji is not None:
                em = emoji.strip()
                if em:
                    rec["emoji"] = em
                else:
                    rec.pop("emoji", None)
            if settings is not None:
                cur = dict(rec.get("settings") or {})
                cur.update(settings)
                rec["settings"] = cur
            self._data["hosts"][origin] = rec
            self._save_locked()

    def forget_key(self, origin):
        try:
            origin = normalize_origin(origin)
        except ValueError:
            return
        self._keyring.clear(origin)
        with self._lock:
            rec = self._data["hosts"].get(origin)
            if not rec:
                return
            for k in ("salt", "iter", "key_storage", "key_b64"):
                rec.pop(k, None)
            self._save_locked()

    def forget(self, origin):
        try:
            origin = normalize_origin(origin)
        except ValueError:
            return
        self._keyring.clear(origin)
        with self._lock:
            if origin in self._data["hosts"]:
                del self._data["hosts"][origin]
                self._save_locked()
