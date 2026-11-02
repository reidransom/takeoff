"""Consumer-visible website publication; loaded only by publication.py's safe runner."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
from urllib.parse import quote

import requests

from app import caddy
from app.api.models import ApiToken
from app.publishing import sync_proxy
from app.publishing.external_releases import ExternalRelease
from app.publishing.external_targets import ExternalTarget, target_pointer
from app.publishing.external_transfers import ExternalUpload, release_path, staging_path
from app.publishing.sync_models import SyncDeployment, SyncRollback
from app.sites.lifecycle import create_external_site
from testdb.sync_http import sync_runtime
from testdb.test_external_sync_client import dash_http, local_edge
from testfs.sync_s3_fixture import request_trace
from generate import CDN_PREFIX, generate


def tree(root):
    return {path.relative_to(root).as_posix(): {
        "size": path.stat().st_size,
        "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
    } for path in root.rglob("*") if path.is_file()}


def stable_tree(root):
    return {path: (value, (root / path).stat().st_ino, (root / path).stat().st_mtime_ns)
            for path, value in tree(root).items()}


def selected(site):
    target = ExternalTarget.get(site=site, name="live")
    return {"release_id": target.selected_release_id, "generation": target.generation,
            "activation": target.last_activation_request}


def check_http(edge, expected, assets):
    origin, headers = edge
    checked = []
    for path, entry in expected.items():
        response = requests.get(origin + quote(path), headers=headers, timeout=15)
        if entry["route"] == "cdn":
            assert response.status_code == 404, path
            continue
        assert response.status_code == 200, (path, response.status_code)
        assert len(response.content) == entry["size"], path
        assert hashlib.sha256(response.content).hexdigest() == entry["sha256"], path
        mime = response.headers.get("Content-Type", "")
        expected_mime = {".html": "text/html", ".css": "text/css", ".js": "javascript",
                         ".svg": "image/svg+xml", ".json": "application/json"}.get(Path(path).suffix)
        if expected_mime:
            assert expected_mime in mime, (path, mime)
        checked.append({"path": path, "bytes": len(response.content), "content_type": mime})
    root = requests.get(origin, headers=headers, timeout=15)
    assert root.status_code == 200
    assert hashlib.sha256(root.content).hexdigest() == expected["index.html"]["sha256"]
    for path in ("obsolete.html", "new.html", "assets/site/duplicate-b.txt", "assets/site/duplicate-renamed.txt"):
        if path not in expected:
            assert requests.get(origin + path, headers=headers, timeout=5).status_code == 404
    for path in ("public/index.html", "deploy.toml", "_emails/secret.txt", "staging/release.json"):
        assert requests.get(origin + path, headers=headers, timeout=5).status_code == 404
    assert json.loads(requests.get(origin + "release.json", headers=headers, timeout=5).content) == {
        "kind": "ordinary-public-content", "name": "Takeoff fixture"}
    assert {asset["path"] for asset in assets} == {p for p, v in expected.items() if v["route"] == "cdn"}
    by_path = {asset["path"]: asset for asset in assets}
    assert by_path["assets/cdn/small.bin"]["key"] == by_path["assets/cdn/aliases/small.bin"]["key"]
    assert by_path["assets/cdn/small.bin"]["key"] != by_path["assets/cdn/renamed-small.bin"]["key"]
    assert len({asset["key"] for asset in assets}) == 4
    for asset in assets:
        # The returned URL is authoritative; never reconstruct an environment/key URL.
        response = requests.get(asset["url"], timeout=15)
        assert response.status_code == 200
        entry = expected[asset["path"]]
        assert len(response.content) == entry["size"]
        assert hashlib.sha256(response.content).hexdigest() == entry["sha256"]
    return checked


def test_website_publication_lifecycle(committed_database, user, monkeypatch, tmp_path):
    binary = Path(os.environ["TAKEOFF_CLIENT_BINARY"])
    with monkeypatch.context() as setup:
        # No edge exists during site provisioning; real Caddy handles every activation below.
        setup.setattr(caddy, "reload", lambda **kwargs: None)
        site = create_external_site(user.id, "takeoff-website")
    token = ApiToken.create_for_user(user, name="website-local-only").token
    source = tmp_path / "source"
    private_calls = []
    call = sync_proxy._call

    def observed(method, path, **kwargs):
        private_calls.append({"method": method, "path": path,
                              "bytes": int((kwargs.get("headers") or {}).get("Content-Length", 0))})
        return call(method, path, **kwargs)

    monkeypatch.setattr(sync_proxy, "_call", observed)
    evidence = {"scenarios": [], "inventories": {}}
    known_site, known_cdn = set(), set()
    old_releases = {}

    with (
        sync_runtime(monkeypatch, tmp_path) as (provider, private_root),
        local_edge(monkeypatch, tmp_path, site) as edge,
        dash_http(monkeypatch, provider) as (origin, plans, discovery),
    ):
        config = tmp_path / "deploy.toml"
        config.write_text(f'[deploy]\nurl = "{origin}"\nsite = "{site.slug}"\n'
                          f'directory = "{source}"\ncdn_prefixes = ["{CDN_PREFIX}"]\n')

        def cli(*arguments):
            result = subprocess.run([str(binary), *arguments], cwd=tmp_path,
                                    env={**os.environ, "DASH_API_TOKEN": token},
                                    capture_output=True, text=True, timeout=120)
            assert result.returncode == 0, result.stdout + result.stderr
            assert token not in result.stdout + result.stderr
            return result

        def rows():
            return [model.select().count() for model in
                    (SyncDeployment, ExternalUpload, ExternalRelease, SyncRollback)]

        def unchanged_releases():
            for release_id, snapshot in old_releases.items():
                assert stable_tree(release_path(release_id)) == snapshot

        a_expected = None
        a_assets = None
        a_selection = None
        previous_expected = None
        for number, (label, revision) in enumerate((
            ("initial-A", "A"), ("unchanged-A", "A"), ("revision-B", "B"), ("rename", "rename")
        )):
            expected = generate(source, revision, tmp_path / f"inventory-{revision}.json")
            evidence["inventories"][revision] = expected
            if revision == "B":
                before = len(provider.requests)
                calls = len(private_calls)
                private_before = stable_tree(private_root)
                storage_before = dict(provider.objects)
                row_counts = rows()
                selection = selected(site)
                plan_count = len(plans)
                comparison = json.loads(cli("push", "--dry-run").stdout)
                site_missing = {v["sha256"]: v["size"] for v in expected.values()
                                if v["route"] == "site" and v["sha256"] not in known_site}
                cdn_missing = {(Path(p).name, v["sha256"]): v["size"] for p, v in expected.items()
                               if v["route"] == "cdn" and (Path(p).name, v["sha256"]) not in known_cdn}
                assert comparison == {
                    "added": sorted(expected.keys() - previous_expected.keys()),
                    "removed": sorted(previous_expected.keys() - expected.keys()),
                    "changed": sorted(p for p in expected.keys() & previous_expected.keys()
                                      if expected[p] != previous_expected[p]),
                    "missing_bytes": sum(site_missing.values()) + sum(cdn_missing.values()),
                }
                assert selected(site) == selection
                assert rows() == row_counts and len(plans) == plan_count
                assert stable_tree(private_root) == private_before
                assert provider.objects == storage_before and not provider.multipart
                assert [(r["method"], r["path"]) for r in private_calls[calls:]] == [("POST", "inspect")]
                records = provider.requests[before:]
                assert all(r["method"] in {"GET", "HEAD"} for r in records)
                # A remains live while B exists only in the disposable source tree.
                check_http(edge, a_expected, a_assets)
                evidence["scenarios"].append({"scenario": "dry-run-B", "comparison": comparison,
                    "selection": selection, "rows": row_counts,
                    "trace": request_trace(records, discovery=records), "private_calls": private_calls[calls:]})
            before = len(provider.requests)
            calls = len(private_calls)
            discovery.clear()
            result = cli("push")
            planned = plans[-1]
            deployment = SyncDeployment.get_by_id(planned["plan_id"])
            selection = selected(site)
            assert deployment.state == "committed"
            assert selection["release_id"] == deployment.upload.admitted_release_id
            assert selection["generation"] == number + 1
            assert target_pointer(site, "live").resolve() == release_path(selection["release_id"]) / "public"
            public = {p: {"size": v["size"], "sha256": v["sha256"]}
                      for p, v in expected.items() if v["route"] == "site"}
            assert {e["path"]: {"size": e["size"], "sha256": e["sha256"]}
                    for e in deployment.inventory["manifest"]["files"]} == public
            envelopes = [staging_path(deployment.id), release_path(selection["release_id"]),
                         private_root / "staging" / deployment.private_plan_id]
            for envelope in envelopes:
                assert set(tree(envelope)) == {"release.json"} | {"public/" + p for p in public}
                assert tree(envelope / "public") == public
                metadata = json.loads((envelope / "release.json").read_bytes())
                assert metadata["site"] == site.slug and metadata["target"] == "live"
                assert metadata != json.loads((source / "release.json").read_bytes())
            sealed = ExternalRelease.get_by_id(selection["release_id"])
            assert set(sealed.manifest["assets"]) == {asset["url"] for asset in planned["assets"]}
            assert len(sealed.manifest["assets"]) == 4
            assert deployment.inventory["assets"] == planned["assets"]
            uploads = planned["cdn_uploads"]
            assert len({next(iter(u.values()))["key"] for u in uploads}) == len(uploads)
            missing = {v["sha256"]: v["size"] for v in expected.values()
                       if v["route"] == "site" and v["sha256"] not in known_site}
            assert {v["sha256"]: v["size"] for v in planned["missing_blobs"]} == missing
            blob_calls = [r for r in private_calls[calls:] if r["method"] == "PUT"]
            assert len(blob_calls) == len(missing)
            assert sum(r["bytes"] for r in blob_calls) == sum(missing.values())
            new_cdn = {(Path(p).name, v["sha256"]): v["size"] for p, v in expected.items()
                       if v["route"] == "cdn" and (Path(p).name, v["sha256"]) not in known_cdn}
            assert len(uploads) == len(new_cdn)
            http = check_http(edge, expected, planned["assets"])
            records = provider.requests[before:]
            trace = request_trace(records, discovery=discovery)
            singles = sum(size <= 16 * 1024 * 1024 for size in new_cdn.values())
            multipart = len(new_cdn) - singles
            assert (trace["single_PUT"], trace["multipart_create"], trace["multipart_part"],
                    trace["multipart_complete"]) == (singles, multipart, multipart * 2, multipart)
            assert trace["sdk_retry_attempts"] == trace["multipart_abort"] == 0
            assert trace["LIST"] == 1
            assert trace["targeted_HEAD"] == len(new_cdn)
            upload_records = [r for r in records if r["method"] == "PUT"]
            def content_length(record):
                return int({name.lower(): value for name, value in record["headers"].items()}["content-length"])

            uploaded_bytes = sum(content_length(r) for r in upload_records)
            assert uploaded_bytes == sum(new_cdn.values())
            parts = sorted(content_length(r) for r in upload_records if "uploadId" in r["query"])
            assert parts == ([1, 16777216] if multipart else [])
            if label == "unchanged-A":
                assert missing == {} and uploads == []
                assert "0 blobs uploaded" in result.stdout and "0 multipart chunks" in result.stdout
            if revision == "rename":
                assert expected["assets/site/duplicate-renamed.txt"]["sha256"] in known_site
                assert len(missing) == 1 and not uploads  # updated downloads.html, not renamed bytes
            unchanged_releases()
            old_releases[selection["release_id"]] = stable_tree(release_path(selection["release_id"]))
            evidence["scenarios"].append({"scenario": label, "selection": selection,
                "stdout": result.stdout.strip(), "site_upload_blobs": len(missing),
                "site_upload_bytes": sum(missing.values()), "cdn_upload_bytes": uploaded_bytes,
                "multipart_lengths": parts, "assets": planned["assets"], "http": http,
                "trace": trace, "private_calls": private_calls[calls:], "rows": rows()})
            known_site.update(v["sha256"] for v in expected.values() if v["route"] == "site")
            known_cdn.update((Path(p).name, v["sha256"]) for p, v in expected.items() if v["route"] == "cdn")
            previous_expected = expected
            if number == 0:
                a_expected, a_assets, a_selection = expected, planned["assets"], selection
        listing = json.loads(cli("releases").stdout)
        assert listing["release_id"] == selection["release_id"] and listing["generation"] == selection["generation"]
        assert a_selection["release_id"] in {entry["release_id"] for entry in listing["releases"]}
        before, calls = len(provider.requests), len(private_calls)
        private_before = stable_tree(private_root)
        counts = rows()
        rolled = json.loads(cli("rollback", "--release", str(a_selection["release_id"]),
                                "--expected-generation", str(listing["generation"])).stdout)
        after = selected(site)
        assert after["release_id"] == a_selection["release_id"]
        assert after["generation"] == listing["generation"] + 1
        assert target_pointer(site, "live").resolve() == release_path(after["release_id"]) / "public"
        http = check_http(edge, a_expected, a_assets)
        assert stable_tree(private_root) == private_before and len(private_calls) == calls
        assert rows() == counts[:3] + [counts[3] + 1]
        unchanged_releases()
        trace = request_trace(provider.requests[before:])
        assert trace["single_PUT"] == trace["multipart_part"] == trace["multipart_create"] == 0
        assert trace["LIST"] == trace["targeted_HEAD"] == 0
        evidence["scenarios"].append({"scenario": "rollback-A", "selection": after,
            "outcome": rolled, "http": http, "trace": trace, "private_calls": [], "rows": rows()})
        assert not provider.multipart
    (tmp_path / "evidence.json").write_text(json.dumps(evidence, indent=2, sort_keys=True) + "\n")
