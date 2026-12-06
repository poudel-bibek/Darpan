#!/usr/bin/env python3
"""End-to-end tests for Darpan's dual-package (.deb) APT index, upgrades, switching,
maintainer scripts (postrm purge vs prerm remove), and active-package updater detection.

Runs completely unprivileged against private temporary APT/dpkg state and touches nothing global.
Needs apt-get, apt-cache, apt-ftparchive, dpkg-deb, dpkg-query, and gpg.
Usage: python3 linux/tools/apt_test.py
"""
import http.server
import importlib.machinery
import importlib.util
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, ROOT)
failed = False


def ok(name, cond, detail=""):
    global failed
    failed |= not cond
    print("  %s %-48s %s" % ("PASS" if cond else "FAIL", name, detail))


def run(*cmd, env=None, cwd=None):
    return subprocess.run(cmd, capture_output=True, text=True, env=env, cwd=cwd)


def key(home, uid):
    os.makedirs(home, mode=0o700)
    env = dict(os.environ, GNUPGHOME=home)
    run("gpg", "--batch", "--passphrase", "", "--quick-generate-key", uid, "ed25519", "sign", "never", env=env)
    return env


def build_stub_deb(base_dir, pkg, version, conflicts_with):
    pkg_dir = os.path.join(base_dir, "pkg-%s-%s" % (pkg, version))
    os.makedirs(os.path.join(pkg_dir, "DEBIAN"), exist_ok=True)
    os.makedirs(os.path.join(pkg_dir, "etc", "apt", "sources.list.d"), exist_ok=True)
    with open(os.path.join(pkg_dir, "etc", "apt", "sources.list.d", "darpan.sources"), "w") as f:
        f.write("Types: deb\nURIs: https://example.com/darpan/\nSuites: ./\n")
    with open(os.path.join(pkg_dir, "DEBIAN", "conffiles"), "w") as f:
        f.write("/etc/apt/sources.list.d/darpan.sources\n")
    with open(os.path.join(pkg_dir, "DEBIAN", "control"), "w") as f:
        f.write(
            "Package: %s\n"
            "Version: %s\n"
            "Architecture: amd64\n"
            "Maintainer: nobody <nobody@example.com>\n"
            "Conflicts: porthole, %s\n"
            "Replaces: porthole, %s\n"
            "Description: Darpan test stub (%s)\n" % (pkg, version, conflicts_with, conflicts_with, pkg)
        )
    out = os.path.join(base_dir, "%s_%s_amd64.deb" % (pkg, version))
    r = run("dpkg-deb", "--root-owner-group", "--build", pkg_dir, out)
    if r.returncode != 0:
        raise RuntimeError("dpkg-deb failed: %s" % r.stderr)
    return out


def make_dpkg_status(admindir, entries):
    """Write a minimal valid dpkg status file under admindir/status."""
    os.makedirs(os.path.join(admindir, "info"), exist_ok=True)
    os.makedirs(os.path.join(admindir, "updates"), exist_ok=True)
    status_path = os.path.join(admindir, "status")
    blocks = []
    for pkg, status_str, version, conflicts in entries:
        blk = [
            "Package: " + pkg,
            "Status: " + status_str,
            "Priority: optional",
            "Section: net",
            "Installed-Size: 100",
            "Maintainer: nobody <nobody@example.com>",
            "Architecture: amd64",
            "Version: " + version,
        ]
        if conflicts:
            blk.append("Conflicts: " + conflicts)
            blk.append("Replaces: " + conflicts)
        blk.append("Description: stub")
        blocks.append("\n".join(blk) + "\n")
    with open(status_path, "w", encoding="utf-8") as f:
        f.write("\n".join(blocks))
    return status_path


def test_postrm_purge_and_prerm(t):
    print("\npostrm purge vs prerm remove (login-screen preservation)")
    prerm_text = open(os.path.join(ROOT, "packaging", "debian", "prerm"), encoding="utf-8").read()
    ok("prerm does not tear down login-screen on remove", "login-screen-setup" not in prerm_text)

    # Load xorg_on from login-screen-setup so we test against its exact output
    spec = importlib.util.spec_from_loader(
        "login_screen_setup",
        importlib.machinery.SourceFileLoader("login_screen_setup", os.path.join(ROOT, "packaging", "login-screen-setup")),
    )
    lss = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(lss)

    orig_gdm = "# GDM config\n[daemon]\nWaylandEnable=true\nAutomaticLoginEnable=false\n"
    marked_gdm = lss.xorg_on(orig_gdm)
    ok("login-screen-setup xorg_on sets WaylandEnable=false",
       "WaylandEnable=false" in marked_gdm and "# Darpan kept: WaylandEnable=true" in marked_gdm)

    fake_root = os.path.join(t, "dpkg-root")
    mark_dir = os.path.join(fake_root, "etc", "darpan", "login-screen.d")
    gdm_dir = os.path.join(fake_root, "etc", "gdm3")
    os.makedirs(mark_dir, exist_ok=True)
    os.makedirs(gdm_dir, exist_ok=True)
    mark_file = os.path.join(mark_dir, "testuser")
    gdm_file = os.path.join(gdm_dir, "custom.conf")
    with open(mark_file, "w") as f:
        f.write("linger\n")
    with open(gdm_file, "w") as f:
        f.write(marked_gdm)
    os.chmod(gdm_file, 0o644)

    postrm = os.path.join(ROOT, "packaging", "debian", "postrm")
    env = dict(os.environ, DPKG_ROOT=fake_root)

    # On 'remove' (as happens when switching darpan <-> darpan-host), login-screen config MUST stay intact.
    r = run("sh", postrm, "remove", env=env)
    ok("postrm remove preserves login-screen marks & GDM",
       r.returncode == 0 and os.path.exists(mark_file) and "WaylandEnable=false" in open(gdm_file).read(),
       r.stderr.strip()[-80:])

    # On 'purge' of the old edition while the companion edition is actively installed, preserve shared login-screen config!
    adm_companion = os.path.join(t, "adm-purge-companion")
    make_dpkg_status(adm_companion, [
        ("darpan", "deinstall ok config-files", "2.1.0", "porthole, darpan-host"),
        ("darpan-host", "install ok installed", "2.1.0", "porthole, darpan"),
    ])
    env_companion = dict(env, DPKG_MAINTSCRIPT_PACKAGE="darpan", DPKG_ADMINDIR=adm_companion)
    r = run("sh", postrm, "purge", env=env_companion)
    ok("postrm purge skips cleanup when companion edition installed",
       r.returncode == 0 and os.path.exists(mark_file) and "WaylandEnable=false" in open(gdm_file).read(),
       r.stderr.strip()[-80:])

    # On 'purge' when neither edition remains installed, remove marks and restore GDM custom.conf exactly.
    adm_none = os.path.join(t, "adm-purge-none")
    make_dpkg_status(adm_none, [
        ("darpan", "deinstall ok config-files", "2.1.0", "porthole, darpan-host"),
    ])
    env_none = dict(env, DPKG_MAINTSCRIPT_PACKAGE="darpan", DPKG_ADMINDIR=adm_none)
    r = run("sh", postrm, "purge", env=env_none)
    restored = open(gdm_file).read() if os.path.exists(gdm_file) else ""
    ok("postrm purge removes marks & restores GDM config",
       r.returncode == 0 and not os.path.exists(mark_dir) and restored == orig_gdm,
       r.stderr.strip()[-80:] if r.returncode else ("" if restored == orig_gdm else "differs: %r" % restored))


def test_updater_active_package(t, apt_opts_for):
    from darpan import update

    print("\nactive-package updater detection (rc-state safe)")
    # Case A: darpan in rc (config-files), darpan-host actively installed
    adm_a = os.path.join(t, "adm-a")
    st_a = make_dpkg_status(adm_a, [
        ("darpan", "deinstall ok config-files", "2.0.0", "porthole, darpan-host"),
        ("darpan-host", "install ok installed", "2.0.0", "porthole, darpan"),
    ])
    ok("installed_package ignores darpan rc -> darpan-host",
       update.installed_package(admindir=adm_a) == "darpan-host",
       str(update.installed_package(admindir=adm_a)))
    avail_a = update.available(admindir=adm_a, apt_opts=apt_opts_for(st_a))
    ok("update.available offers 2.1.0 for darpan-host", avail_a == "2.1.0", str(avail_a))

    # Case B: darpan actively installed, darpan-host in rc
    adm_b = os.path.join(t, "adm-b")
    st_b = make_dpkg_status(adm_b, [
        ("darpan", "install ok installed", "2.0.0", "porthole, darpan-host"),
        ("darpan-host", "deinstall ok config-files", "2.0.0", "porthole, darpan"),
    ])
    ok("installed_package ignores darpan-host rc -> darpan",
       update.installed_package(admindir=adm_b) == "darpan",
       str(update.installed_package(admindir=adm_b)))
    avail_b = update.available(admindir=adm_b, apt_opts=apt_opts_for(st_b))
    ok("update.available offers 2.1.0 for darpan", avail_b == "2.1.0", str(avail_b))

    # Case C: already up to date (2.1.0) -> None
    adm_c = os.path.join(t, "adm-c")
    st_c = make_dpkg_status(adm_c, [
        ("darpan-host", "install ok installed", "2.1.0", "porthole, darpan"),
    ])
    ok("update.available returns None when already 2.1.0",
       update.available(admindir=adm_c, apt_opts=apt_opts_for(st_c)) is None)

    # Case D: verify packaging/update shell script picks darpan-host over rc darpan
    fake_bin = os.path.join(t, "fake-bin")
    os.makedirs(fake_bin, exist_ok=True)
    log_file = os.path.join(t, "apt-get-args.txt")
    dq = os.path.join(fake_bin, "dpkg-query")
    with open(dq, "w") as f:
        f.write("#!/bin/sh\nexec /usr/bin/dpkg-query --admindir=%s \"$@\"\n" % adm_a)
    os.chmod(dq, stat.S_IRWXU)
    ag = os.path.join(fake_bin, "apt-get")
    with open(ag, "w") as f:
        f.write("#!/bin/sh\nprintf '%%s\\n' \"$@\" > %s\n" % log_file)
    os.chmod(ag, stat.S_IRWXU)
    env = dict(os.environ, PATH=fake_bin + ":" + os.environ.get("PATH", ""))
    r = run("sh", os.path.join(ROOT, "packaging", "update"), env=env)
    args_used = open(log_file).read().splitlines() if os.path.exists(log_file) else []
    ok("packaging/update upgrades darpan-host (ignores rc)",
       r.returncode == 0 and args_used and args_used[-1] == "darpan-host" and "--only-upgrade" in args_used,
       str(args_used[-3:]))


def main():
    t = tempfile.mkdtemp(prefix="darpan-apt-")
    srv = None
    try:
        full_deb = build_stub_deb(t, "darpan", "2.1.0", "darpan-host")
        host_deb = build_stub_deb(t, "darpan-host", "2.1.0", "darpan")
        good = key(os.path.join(t, "good"), "Darpan test")
        other = key(os.path.join(t, "other"), "Someone else")
        keyring = os.path.join(t, "keyring.gpg")
        with open(keyring, "wb") as f:
            f.write(subprocess.run(["gpg", "--export"], capture_output=True, env=good).stdout)
        objects = os.path.join(t, "objects")
        index = os.path.join(ROOT, "packaging", "apt-index.sh")

        class H(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                u = urllib.parse.urlsplit(self.path)
                if u.path.startswith("/releases/latest/download/"):
                    self.send_response(302)
                    self.send_header("Location", "/objects/" + u.path.rsplit("/", 1)[1] + "?X-Amz-Signature=x")
                    self.end_headers()
                    return
                p = os.path.join(objects, os.path.basename(u.path))
                if u.path.startswith("/objects/") and os.path.isfile(p):
                    data = open(p, "rb").read()
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                self.send_response(404)
                self.end_headers()

            def log_message(self, *a):
                pass

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        parts = os.path.join(t, "parts")
        os.makedirs(parts)
        with open(os.path.join(parts, "darpan.sources"), "w") as f:
            f.write("Types: deb\nURIs: http://127.0.0.1:%d/releases/latest/download/\nSuites: ./\nSigned-By: %s\n"
                    % (srv.server_address[1], keyring))

        def apt_opts_for(status_file="/dev/null"):
            state = os.path.join(t, "state")
            for d in ("state/lists/partial", "cache/archives/partial"):
                os.makedirs(os.path.join(t, d), exist_ok=True)
            return [
                "-o", "Dir::Etc::SourceList=/dev/null",
                "-o", "Dir::Etc::SourceParts=" + parts,
                "-o", "Dir::State=" + state,
                "-o", "Dir::State::Lists=" + os.path.join(state, "lists"),
                "-o", "Dir::Cache=" + os.path.join(t, "cache"),
                "-o", "Dir::State::status=" + status_file,
                "-o", "Debug::NoLocking=1",
                "-o", "APT::Architecture=amd64",
                "-o", "APT::Sandbox::User=" + os.environ.get("USER", "nobody"),
            ]

        def apt(*args, status_file="/dev/null"):
            return run(args[0], *apt_opts_for(status_file), *args[1:], cwd=t)

        print("dual-package apt index (packaging/apt-index.sh)")
        r = run(index, full_deb, host_deb, objects, env=good)
        ok("dual index written (darpan + darpan-host)",
           r.returncode == 0 and all(os.path.exists(os.path.join(objects, n))
                                     for n in ("darpan_amd64.deb", "darpan-host_amd64.deb", "Packages", "InRelease")),
           r.stderr.strip()[-80:])
        pkgs_txt = open(os.path.join(objects, "Packages")).read()
        ok("Packages lists both canonical .debs",
           "Filename: ./darpan_amd64.deb" in pkgs_txt and "Filename: ./darpan-host_amd64.deb" in pkgs_txt)
        listed = [l.split()[-1] for l in open(os.path.join(objects, "InRelease")) if l.startswith(" ") and len(l.split()) == 3]
        ok("InRelease lists Packages only", set(listed) == {"Packages"}, str(sorted(set(listed))))
        r = apt("apt-get", "update")
        ok("apt update through redirects", r.returncode == 0 and "InRelease" in r.stdout, (r.stderr or r.stdout).strip()[-80:])
        r_full = apt("apt-cache", "policy", "darpan")
        r_host = apt("apt-cache", "policy", "darpan-host")
        ok("both darpan & darpan-host offer 2.1.0",
           "Candidate: 2.1.0" in r_full.stdout and "Candidate: 2.1.0" in r_host.stdout)
        r_dl1 = apt("apt-get", "download", "darpan")
        r_dl2 = apt("apt-get", "download", "darpan-host")
        ok("both packages download cleanly",
           r_dl1.returncode == 0 and r_dl2.returncode == 0
           and os.path.exists(os.path.join(t, "darpan_2.1.0_amd64.deb"))
           and os.path.exists(os.path.join(t, "darpan-host_2.1.0_amd64.deb")))

        print("\nupgrade & edition switching (APT solver simulation)")
        st_upgrade = make_dpkg_status(os.path.join(t, "adm-upg"), [
            ("darpan", "install ok installed", "1.4.10", "porthole"),
        ])
        r_upg = apt("apt-get", "-s", "upgrade", status_file=st_upgrade)
        ok("1.4.10 -> 2.1.0 upgrade not held back",
           r_upg.returncode == 0 and "Inst darpan [1.4.10] (2.1.0" in r_upg.stdout and "0 not upgraded" in r_upg.stdout,
           r_upg.stdout.strip().splitlines()[-1] if r_upg.stdout.strip() else r_upg.stderr.strip()[-80:])

        st_sw1 = make_dpkg_status(os.path.join(t, "adm-sw1"), [
            ("darpan-host", "install ok installed", "2.1.0", "porthole, darpan"),
        ])
        r_sw1 = apt("apt-get", "-s", "install", "darpan", status_file=st_sw1)
        ok("switch darpan-host -> darpan resolves cleanly",
           r_sw1.returncode == 0 and "Remv darpan-host" in r_sw1.stdout and "Inst darpan (2.1.0" in r_sw1.stdout,
           r_sw1.stderr.strip()[-80:])

        st_sw2 = make_dpkg_status(os.path.join(t, "adm-sw2"), [
            ("darpan", "install ok installed", "2.1.0", "porthole, darpan-host"),
        ])
        r_sw2 = apt("apt-get", "-s", "install", "darpan-host", status_file=st_sw2)
        ok("switch darpan -> darpan-host resolves cleanly",
           r_sw2.returncode == 0 and "Remv darpan" in r_sw2.stdout and "Inst darpan-host (2.1.0" in r_sw2.stdout,
           r_sw2.stderr.strip()[-80:])

        test_updater_active_package(t, apt_opts_for)
        test_postrm_purge_and_prerm(t)

        print("\nuntrusted signing key rejection")
        run(index, full_deb, host_deb, objects, env=other)
        for d in ("state", "cache"):
            shutil.rmtree(os.path.join(t, d), ignore_errors=True)
        r = apt("apt-get", "update")
        ok("index signed by another key refused",
           "is not signed" in r.stderr or "NO_PUBKEY" in r.stderr, r.stderr.strip()[-60:])
        r = apt("apt-cache", "policy", "darpan")
        ok("no candidate from a bad index", "Candidate: 2.1.0" not in r.stdout)
    finally:
        if srv is not None:
            srv.shutdown()
        shutil.rmtree(t, ignore_errors=True)

    print("\nRESULT:", "FAILED" if failed else "ALL PASS")
    sys.exit(1 if failed else 0)


main()
