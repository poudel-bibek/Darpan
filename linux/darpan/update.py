"""Darpan's update, from the Linux window: the newer version APT already knows about (the system
refreshes its lists daily, so this makes no network request), installed with one password."""
import os
import subprocess

HELPER = "/opt/darpan/update"
PACKAGES = ("darpan", "darpan-host")


def installed_package(admindir=None):
    """Return the actively installed Darpan package ('darpan' or 'darpan-host'), or None.

    Checks db:Status-Status == 'installed' so a removed package left in config-files ('rc')
    state after switching between darpan and darpan-host is ignored.
    """
    for pkg in PACKAGES:
        cmd = ["dpkg-query"]
        if admindir:
            cmd.append("--admindir=" + admindir)
        cmd += ["-W", "-f=${db:Status-Status}\n", pkg]
        try:
            r = subprocess.run(cmd, capture_output=True, text=True, timeout=10)
        except (OSError, subprocess.TimeoutExpired):
            return None
        if r.returncode == 0 and r.stdout.strip() == "installed":
            return pkg
    return None


def available(pkg=None, admindir=None, apt_opts=()):
    """The newer version APT offers for the installed Darpan package, or None."""
    pkg = pkg or installed_package(admindir=admindir)
    if not pkg:
        return None
    env = dict(os.environ, LC_ALL="C")
    try:
        out = subprocess.run(["apt-cache", *apt_opts, "policy", pkg], capture_output=True, text=True, env=env,
                             timeout=20).stdout
    except (OSError, subprocess.TimeoutExpired):
        return None
    got = dict(l.strip().split(": ", 1) for l in out.splitlines() if l.strip().startswith(("Installed: ", "Candidate: ")))
    have, new = got.get("Installed"), got.get("Candidate")
    if not have or not new or "(none)" in (have, new) or have == new:
        return None
    return new if subprocess.run(["dpkg", "--compare-versions", new, "gt", have]).returncode == 0 else None


def install():
    """Asks for the password (polkit). True once installed."""
    return subprocess.run(["pkexec", HELPER]).returncode == 0
