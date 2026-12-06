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
import re
import threading
import time
from urllib.parse import urlsplit

from . import config

KEYRING_SCHEMA_NAME = "dev.darpan.Darpan.ViewerKey"
KEYRING_TIMEOUT_MS = 1200
_HOST_RE = re.compile(r"^[a-z0-9._-]+$")


def _is_loopback_host(host):
    h = (host or "").strip().lower().strip("[]")
    if h == "localhost" or h.endswith(".localhost"):
        return True
    try:
        return ipaddress.ip_address(h).is_loopback
    except ValueError:
        return False


def _validate_host(host):
    if not host or any(c in host for c in ("\r", "\n", " ", "\t", "/", "\\")):
        raise ValueError("invalid host")
    try:
        ipaddress.ip_address(host)
        return
    except ValueError:
        pass
    # Allow optional IPv6 zone suffix or standard DNS label chars
    if "%" in host:
        addr_part, _, zone = host.partition("%")
        try:
            ipaddress.ip_address(addr_part)
            if zone and re.fullmatch(r"[A-Za-z0-9._-]+", zone):
                return
        except ValueError:
            pass
    if not _HOST_RE.fullmatch(host) or ".." in host or host.startswith("-") or host.endswith("-"):
        raise ValueError("invalid hostname: %r" % host)


def normalize_origin(raw):
    """Canonicalize a user-entered address into 'scheme://host[:port]'.

    Enforces PROTOCOL.md §1: cleartext http:// (or ws://) is permitted ONLY for loopback hosts;
    remote addresses must use https:// (or wss://, normalized to https://). Rejects userinfo,
    port 0 / out-of-range ports, and invalid host characters.
    """
    s = (raw or "").strip()
    if not s:
        raise ValueError("address is empty")
    if any(c in s for c in ("\r", "\n", "\0")):
        raise ValueError("invalid control characters in address")
    if "://" not in s:
        hostport = s.split("/", 1)[0]
        if "@" in hostport:
            raise ValueError("userinfo is not allowed in address")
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
    if scheme == "ws":
        scheme = "http"
    elif scheme == "wss":
        scheme = "https"
    if scheme not in ("http", "https"):
        raise ValueError("unsupported scheme: %s" % scheme)
    if parts.username is not None or parts.password is not None or "@" in parts.netloc:
        raise ValueError("userinfo is not allowed in address")
    host = parts.hostname
    if not host:
        raise ValueError("missing host in address")
    host = host.lower().rstrip(".")
    _validate_host(host)

    try:
        port = parts.port
    except ValueError as e:
        raise ValueError("invalid port") from e
    if port is not None and not (1 <= port <= 65535):
        raise ValueError("port out of range: %d" % port)
    # Catch explicit ":0" or empty trailing ":" when urlsplit returns None or 0
    netloc_tail = parts.netloc.rsplit("]", 1)[-1] if parts.netloc.startswith("[") else parts.netloc
    if ":" in netloc_tail:
        port_txt = netloc_tail.rsplit(":", 1)[1]
        if not port_txt.isdigit() or not (1 <= int(port_txt) <= 65535):
            raise ValueError("invalid port: %r" % port_txt)

    if scheme == "http" and not _is_loopback_host(host):
        raise ValueError("HTTPS is required for non-loopback hosts")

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
    port = parts.port if parts.port is not None else (443 if use_tls else 80)
    return origin, parts.hostname, port, use_tls


class _Keyring:
    """Async libsecret wrapper bounded by Gio.Cancellable so headless/locked keyrings never hang."""

    def __init__(self):
        self._init_lock = threading.Lock()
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
        with self._init_lock:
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
        result = {"ok": False, "val": None, "done": False}

        def on_done(_src, res):
            try:
                result["val"] = finish_fn(res)
                result["ok"] = True
            except Exception:
                result["ok"] = False
            finally:
                result["done"] = True
                if loop.is_running():
                    loop.quit()

        def on_timeout(*_args):
            cancellable.cancel()
            if loop.is_running():
                loop.quit()
            return False

        timeout_src = GLib.timeout_source_new(KEYRING_TIMEOUT_MS)
        timeout_src.set_callback(on_timeout)
        timeout_src.attach(ctx)

        ctx.push_thread_default()
        try:
            start_fn(cancellable, on_done)
            if not result["done"]:
                loop.run()
            # Briefly drain the thread-default context to reap a cancelled GTask cleanly.
            if not result["done"]:
                reap_end = time.monotonic() + 0.15
                while not result["done"] and time.monotonic() < reap_end:
                    if not ctx.iteration(False):
                        time.sleep(0.01)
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
        """Return (ok, secret_or_None). ok=False indicates transient timeout/keyring error."""
        if not self.available():
            return False, None
        Secret = self._secret
        return self._run_async(
            lambda cancel, cb: Secret.password_lookup(
                self._schema,
                {"origin": origin},
                cancel,
                cb,
            ),
            Secret.password_lookup_finish,
        )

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


def _safe_int(val, default=0):
    if isinstance(val, bool) or not isinstance(val, (int, float, str)):
        return default
    try:
        return int(val)
    except (TypeError, ValueError):
        return default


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
                    raw_prefs = d.get("prefs")
                    raw_hosts = d.get("hosts")
                    prefs = dict(raw_prefs) if isinstance(raw_prefs, dict) else {}
                    hosts = {}
                    if isinstance(raw_hosts, dict):
                        for k, v in raw_hosts.items():
                            if isinstance(k, str) and isinstance(v, dict):
                                hosts[k] = dict(v)
                    self._data = {"version": 1, "prefs": prefs, "hosts": hosts}
                    return
            except (FileNotFoundError, ValueError, OSError):
                pass
            self._data = {"version": 1, "prefs": {}, "hosts": {}}

    def _save_locked(self):
        # ASCII-escaped JSON ensures safe writing regardless of locale encoding.
        config.write_private(self.path, json.dumps(self._data, indent=2, ensure_ascii=True) + "\n")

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
                if not isinstance(rec, dict):
                    continue
                item = dict(rec)
                item["origin"] = origin
                item["has_key"] = bool(rec.get("salt") and (rec.get("key_storage") == "keyring" or rec.get("key_b64")))
                item.pop("key_b64", None)
                out.append(item)
            out.sort(key=lambda r: (-_safe_int(r.get("last_connected"), 0),
                                    str(r.get("custom_name") or r.get("host") or r["origin"]).casefold()))
            return out

    def get(self, origin):
        try:
            origin = normalize_origin(origin)
        except ValueError:
            return None
        with self._lock:
            rec = self._data["hosts"].get(origin)
            if not isinstance(rec, dict):
                return None
            item = dict(rec)
            item["origin"] = origin
            item["has_key"] = bool(rec.get("salt") and (rec.get("key_storage") == "keyring" or rec.get("key_b64")))
            item.pop("key_b64", None)
            return item

    def get_key_status(self, origin, salt, iterations):
        """Return (key_bytes_or_None, status) where status is 'ok' | 'none' | 'mismatch' | 'keyring_error'."""
        try:
            origin = normalize_origin(origin)
        except ValueError:
            return None, "none"
        with self._lock:
            rec = self._data["hosts"].get(origin)
            if not isinstance(rec, dict):
                return None, "none"
            stored_salt = rec.get("salt")
            stored_iter = _safe_int(rec.get("iter"), 0)
            storage = rec.get("key_storage")
            key_b64 = rec.get("key_b64")
            has_key = bool(stored_salt and (storage == "keyring" or key_b64))
        if not has_key:
            return None, "none"
        if stored_salt != salt or stored_iter != _safe_int(iterations, -1):
            return None, "mismatch"
        if storage == "keyring":
            ok, val = self._keyring.lookup(origin)
            if not ok:
                return None, "keyring_error"
            key_b64 = val
        if not isinstance(key_b64, str) or not key_b64:
            return None, "none"
        try:
            raw = base64.b64decode(key_b64, validate=True)
            return (raw, "ok") if len(raw) == 32 else (None, "none")
        except (ValueError, TypeError):
            return None, "none"

    def get_key(self, origin, salt, iterations):
        """Return saved 32-byte derived key if salt and iter still match, else None."""
        key, _status = self.get_key_status(origin, salt, iterations)
        return key

    def save_key(self, origin, key, salt, iterations, host=""):
        origin = normalize_origin(origin)
        key_b64 = base64.b64encode(key).decode("ascii")
        stored_in_keyring = self._keyring.store(origin, key_b64)
        with self._lock:
            rec = dict(self._data["hosts"].get(origin) or {}) if isinstance(self._data["hosts"].get(origin), dict) else {}
            if host:
                rec["host"] = str(host)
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
            rec = dict(self._data["hosts"].get(origin) or {}) if isinstance(self._data["hosts"].get(origin), dict) else {}
            if host:
                rec["host"] = str(host)
            elif not rec.get("host"):
                rec["host"] = parse_origin(origin)[1]
            rec["last_connected"] = int(time.time())
            self._data["hosts"][origin] = rec
            self._save_locked()

    def update_host(self, origin, *, custom_name=None, emoji=None, host=None, settings=None):
        origin = normalize_origin(origin)
        with self._lock:
            rec = dict(self._data["hosts"].get(origin) or {}) if isinstance(self._data["hosts"].get(origin), dict) else {}
            if host is not None:
                rec["host"] = str(host)
            elif not rec.get("host"):
                rec["host"] = parse_origin(origin)[1]
            if custom_name is not None:
                name = str(custom_name).strip()
                if name:
                    rec["custom_name"] = name
                else:
                    rec.pop("custom_name", None)
            if emoji is not None:
                em = str(emoji).strip()
                if em:
                    rec["emoji"] = em
                else:
                    rec.pop("emoji", None)
            if settings is not None:
                cur = dict(rec.get("settings") or {}) if isinstance(rec.get("settings"), dict) else {}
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
            if not isinstance(rec, dict):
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
