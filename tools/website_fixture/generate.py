"""Deterministic, owned static fixture. No server or deployment configuration lives here."""
import argparse
import hashlib
from html import escape
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import stat
import tempfile
from urllib.parse import quote, unquote, urlsplit
import xml.etree.ElementTree as ET

REPO = Path(__file__).resolve().parents[2]
LIMIT = 16 * 1024 * 1024
CDN_PREFIX = "assets/cdn/"
REVISIONS = ("A", "B", "rename")


def payload(label, size):
    block = (label + "\n").encode()
    return (block * (size // len(block) + 1))[:size]


def page(title, body, revision="A", nested=False):
    prefix = "../" if nested else ""
    nav = " · ".join(f'<a href="{prefix}{path}">{name}</a>' for path, name in (
        ("index.html", "Home"), ("about.html", "About"),
        ("docs/index.html", "Docs"), ("downloads.html", "Downloads")))
    return f'''<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{escape(title)} — Takeoff fixture</title><link rel="icon" href="{prefix}favicon.svg" type="image/svg+xml">
<link rel="stylesheet" href="{prefix}assets/site/style.css"><script defer src="{prefix}assets/site/app.js"></script></head>
<body><header><img src="{prefix}assets/site/logo.svg" alt="Takeoff paper plane" width="96" height="64">
<p class="revision">Fixture revision {revision}</p><nav aria-label="Main">{nav}</nav></header>
<main><h1>{escape(title)}</h1>{body}</main><footer>Local deterministic deployment fixture. No external dependencies.</footer></body></html>
'''.encode()


def contents(revision):
    if revision not in REVISIONS:
        raise ValueError("unknown revision")
    changed = revision != "A"
    mark = "B" if changed else "A"
    small = payload("takeoff-cdn-small-" + mark, 1024)
    files = {
        "assets/boundaries/site-exact-16m.bin": payload("takeoff-site-boundary", LIMIT),
        "assets/cdn/exact-16m.bin": payload("takeoff-cdn-boundary", LIMIT),
        "assets/cdn/multipart.bin": payload("takeoff-multipart-" + mark, LIMIT + 1),
        "assets/cdn/small.bin": small,
        "assets/cdn/aliases/small.bin": small,
        "assets/cdn/renamed-small.bin": small,
        "assets/site/empty.txt": b"",
        "assets/site/duplicate-a.txt": b"Identical site bytes, distinct paths.\n",
        "assets/site/duplicate-b.txt": b"Identical site bytes, distinct paths.\n",
        "assets/site/names/café 100%.txt": "UTF-8 café, a space, and a literal percent.\n".encode(),
        "assets/site/names/MixedCase.txt": b"Case is preserved.\n",
        "assets/site/data.json": (json.dumps({"revision": mark, "values": [1, 2, 3]}, sort_keys=True) + "\n").encode(),
        "release.json": b'{"kind":"ordinary-public-content","name":"Takeoff fixture"}\n',
        "robots.txt": b"User-agent: *\nDisallow: /\n",
        "favicon.svg": b'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="6" fill="#123b53"/><path d="M5 16 27 5 19 27 15 18Z" fill="#fff"/></svg>\n',
        "assets/site/logo.svg": b'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 96 64" role="img"><title>Takeoff paper plane</title><rect width="96" height="64" rx="12" fill="#123b53"/><path d="M12 32 82 9 59 55 46 37Z" fill="#fff"/><path d="m46 37 36-28" stroke="#68c9df" stroke-width="3"/></svg>\n',
        "assets/site/style.css": b'body{max-width:58rem;margin:2rem auto;padding:0 1rem;font:1.05rem/1.6 system-ui,sans-serif;color:#163448;background:#f5f9fb}a{color:#075f83}header,footer{padding:1rem 0}nav{margin:1rem 0}.revision{font-weight:700;border-left:5px solid #075f83;padding-left:.8rem}table{border-collapse:collapse;width:100%}th,td{border:1px solid #9db4c1;padding:.5rem;text-align:left;overflow-wrap:anywhere}code{font-size:.9em}footer{margin-top:2rem;border-top:1px solid #9db4c1}.table-scroll{overflow-x:auto}\n',
        "assets/site/app.js": b'"use strict";\n// Optional enhancement; all content and links are already in HTML.\ndocument.documentElement.dataset.enhanced = "true";\n',
    }
    files["index.html"] = page("Takeoff deployment laboratory", f'<p>This is revision {mark}: {"updated content" if changed else "the initial release"}.</p><p>Use this small site to inspect ordinary pages, exact upload boundaries, duplicate content, and encoded paths. All navigation works without JavaScript.</p><p>Read the <a href="docs/details.html">fixture details</a> or inspect ordinary <a href="release.json">public JSON</a>.</p>', mark)
    files["about.html"] = page("About this fixture", '<p>A readable, framework-free website for repeatable local deployment checks. It has no application backend, remote fonts, analytics, or external images.</p><p>Files under <code>assets/cdn/</code> are routed separately. Takeoff does not rewrite page references.</p>')
    files["docs/index.html"] = page("Fixture documentation", '<p>This nested page shares local styling and navigation.</p><p><a href="details.html">Details in this directory</a> · <a href="../downloads.html">Ordinary downloads</a></p>', nested=True)
    files["docs/details.html"] = page("Boundary and routing details", '<p>Site files stop at 16,777,216 bytes. CDN files at that size use a single PUT; 16,777,217 bytes uses two multipart parts.</p><p>CDN URLs come from the deployment manifest, not from their original source paths.</p><p><a href="index.html">Back to nested documentation</a></p>', nested=True)
    downloads = ["assets/site/empty.txt", "assets/site/duplicate-a.txt", "assets/site/duplicate-b.txt", "assets/site/names/café 100%.txt", "assets/site/names/MixedCase.txt", "assets/site/data.json", "assets/boundaries/site-exact-16m.bin"]
    if revision == "rename":
        files["assets/site/duplicate-renamed.txt"] = files.pop("assets/site/duplicate-b.txt")
        downloads[2] = "assets/site/duplicate-renamed.txt"
    rows = "".join(f'<tr><td><a href="{quote(path)}">{escape(path)}</a></td><td>{len(files[path]):,}</td></tr>' for path in downloads)
    cdn_rows = "".join(f'<tr><td><code>{path}</code></td><td>{len(data):,}</td><td><code>{hashlib.sha256(data).hexdigest()}</code></td></tr>' for path, data in sorted(files.items()) if path.startswith(CDN_PREFIX))
    files["downloads.html"] = page("Downloads and content boundaries", f'<h2>Ordinary site downloads</h2><table><tr><th>File</th><th>Bytes</th></tr>{rows}</table><h2>CDN inventory (not source-path links)</h2><p>Use the canonical URLs returned by the deployment manifest. The two small.bin paths share bytes and basename; renamed-small.bin shares bytes but has a different basename/key. Multipart uploads send whole parts, not binary deltas.</p><div class="table-scroll"><table><tr><th>Source path</th><th>Bytes</th><th>SHA-256</th></tr>{cdn_rows}</table></div>')
    if changed:
        files["new.html"] = page("New in revision B", '<p>This page was added in revision B.</p>', "B")
    else:
        files["obsolete.html"] = page("Revision A only", '<p>This page is intentionally removed in revision B.</p>')
    validate(files)
    return files


class References(HTMLParser):
    def __init__(self):
        super().__init__()
        self.urls = []

    def handle_starttag(self, tag, attrs):
        self.urls.extend(value for key, value in attrs if key in ("href", "src") and value)


def validate(files):
    """Check generated documents directly, including URL encoding and local routing."""
    for path, data in files.items():
        if path.endswith(".json"):
            json.loads(data)
        if path.endswith(".svg"):
            assert ET.fromstring(data).tag == "{http://www.w3.org/2000/svg}svg"
        if not path.endswith(".html"):
            continue
        parser = References()
        parser.feed(data.decode("utf-8"))
        for url in parser.urls:
            parsed = urlsplit(url)
            assert not parsed.scheme and not parsed.netloc, (path, url)
            assert parsed.path == quote(unquote(parsed.path), safe="/"), (path, url)
            target = os.path.normpath(str(Path(path).parent / unquote(parsed.path)))
            assert target in files and not target.startswith(CDN_PREFIX), (path, url)


def inventory(files):
    return {path: {"size": len(data), "sha256": hashlib.sha256(data).hexdigest(),
                   "route": "cdn" if path.startswith(CDN_PREFIX) else "site"}
            for path, data in sorted(files.items())}


def safe_path(path):
    """Reject links in every existing component, including dangling links."""
    path = Path(os.path.abspath(path))
    for component in (*reversed(path.parents), path):
        if component.is_symlink():
            raise ValueError(f"symlinked destination: {component}")
    return path


def scan(root):
    found = {}
    for directory, dirs, names in os.walk(root, followlinks=False):
        for name in dirs + names:
            path = Path(directory) / name
            mode = path.lstat().st_mode
            if not (stat.S_ISDIR(mode) or stat.S_ISREG(mode)):
                raise ValueError(f"nonregular fixture entry: {path}")
        for name in names:
            path = Path(directory) / name
            with path.open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            found[path.relative_to(root).as_posix()] = (path.stat().st_size, digest)
    return found


def check_owned(root):
    actual = scan(root)
    directories = {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_dir()}
    for revision in REVISIONS:
        expected = inventory(contents(revision))
        # A clean checkout contains the complete small tree but no generated binaries.
        for omit_binary in (False, True):
            selected = {p: (v["size"], v["sha256"]) for p, v in expected.items()
                        if not (omit_binary and p.endswith(".bin"))}
            allowed_dirs = {parent.as_posix() for p in expected for parent in Path(p).parents if parent != Path(".")}
            if actual == selected and directories <= allowed_dirs:
                return
    raise ValueError("refusing unowned or modified fixture; preserve edits and choose a fresh destination")


def generate(destination, revision, inventory_path):
    destination = safe_path(destination)
    inventory_path = safe_path(inventory_path)
    if inventory_path == destination or destination in inventory_path.parents:
        raise ValueError("inventory must be outside the public fixture")
    if inventory_path in destination.parents:
        raise ValueError("inventory cannot contain the public fixture")
    files = contents(revision)
    if destination.exists():
        if not destination.is_dir():
            raise ValueError("fixture destination must be a directory")
        check_owned(destination)
    destination.parent.mkdir(parents=True, exist_ok=True)
    # Build completely before changing any existing owned output.
    with tempfile.TemporaryDirectory(prefix=".takeoff-fixture-", dir=destination.parent) as temporary:
        new = Path(temporary) / "new"
        new.mkdir()
        for path, data in files.items():
            target = new / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
        old = Path(temporary) / "old"
        if destination.exists():
            destination.rename(old)
        try:
            new.rename(destination)
        except OSError:
            if old.exists():
                old.rename(destination)
            raise
    inventory_path.parent.mkdir(parents=True, exist_ok=True)
    inventory_path.write_text(json.dumps({"revision": revision, "cdn_prefix": CDN_PREFIX,
                                          "files": inventory(files)}, indent=2, sort_keys=True) + "\n")
    return inventory(files)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", choices=REVISIONS, default="A")
    parser.add_argument("--destination", type=Path, default=REPO / "takeoff-test")
    parser.add_argument("--inventory", type=Path, required=True)
    args = parser.parse_args()
    try:
        result = generate(args.destination, args.revision, args.inventory)
    except (ValueError, OSError) as error:
        parser.exit(1, f"{error}\n")
    print(f"Generated {args.revision}: {len(result)} files, {sum(v['size'] for v in result.values())} bytes; inventory: {args.inventory}")


if __name__ == "__main__":
    main()
