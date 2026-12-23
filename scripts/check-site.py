#!/usr/bin/env python3
"""Checks the built website, so it can't fall behind the app or break quietly.

    python3 scripts/check-site.py <built site>

Fails when the current version has no release notes (docs/_releases/<version>.md), when a release note is
malformed, when a link or picture on the site leads nowhere, or when a download isn't something the release
workflow makes."""
import datetime
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SITE = Path(sys.argv[1])
problems = []


def need(ok, message):
    if not ok:
        problems.append(message)


# the notes: one file per release, and one for the version the app says it is
version = re.search(r'^VERSION\s*=\s*"([^"]+)"', (ROOT / "linux/darpan/config.py").read_text(), re.M)[1]
notes = {}
for f in (ROOT / "docs/_releases").glob("*.md"):
    m = re.fullmatch(r'---\nversion: "([\d.]+)"\ndate: (\d{4}-\d\d-\d\d)\ntitle: \S.*\n---\n(.+)', f.read_text(), re.S)
    if not m:
        problems.append(f"{f.name}: start with version (in quotes), date (YYYY-MM-DD) and title, like the others")
        continue
    need(m[1] == f.stem, f"{f.name}: the version inside is {m[1]}")
    datetime.date.fromisoformat(m[2])
    groups = re.findall(r"^#+ (.+)$", m[3], re.M)
    need(groups and set(groups) <= {"New", "Improved", "Fixed"}, f"{f.name}: use the headings New, Improved and Fixed")
    notes[m[1]] = m[2]
need(version in notes, f"no release notes for {version}: add docs/_releases/{version}.md")

pages = {p.name: p.read_text() for p in SITE.glob("*.html")}
newest = re.search(r'class="release" id="v([\d.]+)"', pages["changelog.html"])
need(newest and newest[1] == version, f"the changelog starts with {newest and newest[1]}, and the app is {version}")
need(pages["changelog.html"].count('class="release"') == len(notes), "some release notes are missing from the changelog")

# every link, picture and download leads somewhere
made = (ROOT / ".github/workflows/release.yml").read_text()
for name, html in pages.items():
    for icon in ("favicon.ico", "logo.svg", "apple-touch-icon.png"):
        need(re.search(rf'<link rel="[^"]*icon" href="{icon}"', html), f"{name}: no link to {icon}, so some browsers show another site's icon")
    need("{{" not in html and "{%" not in html, f"{name}: a template tag was left unfilled")
    for link in re.findall(r'(?:href|src)="([^"]+)"|url\(([^)]+)\)', html):
        link = (link[0] or link[1]).split("?")[0]
        if "/releases/latest/download/" in link:
            need(link.rsplit("/", 1)[1] in made, f"{name}: {link} isn't made by the release workflow")
        elif not re.match(r"https?:", link):
            path, _, anchor = link.partition("#")
            target = name if not path else "index.html" if path == "./" else path
            need((SITE / target).is_file(), f"{name}: {link} doesn't exist")
            if anchor and target in pages:
                need(f'id="{anchor}"' in pages[target], f"{name}: {link} points at nothing")
for link in re.findall(r"url\(([^)]+)\)", (SITE / "site.css").read_text()):
    need((SITE / link).is_file(), f"site.css: {link} doesn't exist")

print("\n".join(problems) or f"The website is in order, with {len(notes)} releases up to {version}.")
sys.exit(bool(problems))
