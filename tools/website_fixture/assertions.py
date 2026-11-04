"""Consumer-visible fixture assertions, independent of Dash or pytest fixtures."""
import hashlib
import json
from pathlib import Path
from urllib.parse import quote

import requests


def check_http(edge, expected, assets, *, session=None):
    origin, headers = edge
    origin = origin.rstrip("/") + "/"
    get = (session or requests).get
    checked = []

    def fetch(path, entry=None, *, url=None, status=200, route="site"):
        response = get(url or origin + quote(path, safe="/"), headers={} if url else headers, timeout=30,
                       allow_redirects=False)
        assert response.status_code == status, (path, response.status_code, status)
        record = {"path": path, "route": route, "status": response.status_code}
        if entry is not None:
            digest = hashlib.sha256(response.content).hexdigest()
            assert len(response.content) == entry["size"], path
            assert digest == entry["sha256"], path
            mime = response.headers.get("Content-Type", "")
            expected_mime = {".html": "text/html", ".css": "text/css", ".js": "javascript",
                             ".svg": "image/svg+xml", ".json": "application/json",
                             ".txt": "text/plain", ".bin": "application/octet-stream"}.get(Path(path).suffix)
            if expected_mime:
                assert expected_mime in mime, (path, mime)
            record.update(bytes=len(response.content), sha256=digest, content_type=mime)
        checked.append(record)
        return response

    for path, entry in expected.items():
        if entry["route"] == "cdn":
            fetch(path, status=404)
        else:
            fetch(path, entry)
    fetch("", expected["index.html"])
    for path in ("obsolete.html", "new.html", "assets/site/duplicate-b.txt", "assets/site/duplicate-renamed.txt"):
        if path not in expected:
            fetch(path, status=404)
    for path in ("public/index.html", "project.toml", "_emails/secret.txt", "staging/release.json",
                 "inventory-A.json", "evidence.json", "fixture.json", "token"):
        fetch(path, status=404)
    assert json.loads(fetch("release.json").content) == {
        "kind": "ordinary-public-content", "name": "Takeoff fixture"}
    assert len(assets) == 5
    assert {asset["path"] for asset in assets} == {p for p, v in expected.items() if v["route"] == "cdn"}
    by_path = {asset["path"]: asset for asset in assets}
    assert by_path["assets/cdn/small.bin"]["key"] == by_path["assets/cdn/aliases/small.bin"]["key"]
    assert by_path["assets/cdn/small.bin"]["key"] != by_path["assets/cdn/renamed-small.bin"]["key"]
    assert len({asset["key"] for asset in assets}) == 4
    for asset in assets:
        # Canonical returned associations are authoritative, never guessed URLs.
        fetch(asset["path"], expected[asset["path"]], url=asset["url"], route="cdn")
    return checked
