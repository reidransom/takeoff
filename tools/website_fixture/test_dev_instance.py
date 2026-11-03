"""Focused, cloud-free checks for the attached runner's evidence contracts."""
import copy
import json
from pathlib import Path
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch

from assertions import check_http
from dev_instance import AttachedRun, assert_history, assert_publication, private_text, public_inventory, scrub
from generate import LIMIT, contents, inventory


class AttachedContracts(unittest.TestCase):
    def test_diagnostics_remove_capabilities_and_token(self):
        text = 'Bearer private-token https://storage.invalid/key?X-Amz-Signature=secret token=secret'
        result = scrub(text, "private-token")
        self.assertNotIn("private-token", result)
        self.assertNotIn("Signature", result)
        self.assertNotIn("secret", result)

    def test_private_input_rejects_public_mode_and_symlink(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "descriptor"
            path.write_text("{}")
            path.chmod(0o644)
            with self.assertRaises(ValueError):
                private_text(path)
            path.chmod(0o600)
            self.assertEqual(private_text(path), "{}")
            link = path.with_name("link")
            link.symlink_to(path)
            with self.assertRaises(ValueError):
                private_text(link)

    def test_history_rejects_content_mode_or_manifest_mutation(self):
        before = {"releases": [{"release_id": 8, "snapshot": {"public/a": {"mode": 0o444}}, "manifest": {}}]}
        assert_history(before, copy.deepcopy(before))
        after = copy.deepcopy(before)
        after["releases"][0]["snapshot"]["public/a"]["mode"] = 0o644
        with self.assertRaises(ValueError):
            assert_history(before, after)

    def observation(self):
        expected = inventory(contents("A"))
        descriptor = {"site": "owned", "provider": {"prefix": "owned/dev/assets-rev/", "cdn_origin": "https://cdn.r2ware.dev"}}
        assets = [{"path": p, "size": v["size"], "sha256": v["sha256"],
                   "key": descriptor["provider"]["prefix"] + v["sha256"] + "-" + Path(p).name}
                  for p, v in expected.items() if v["route"] == "cdn"]
        for asset in assets:
            asset["url"] = "https://cdn.r2ware.dev/" + asset["key"]
        manifest = {"version": 1, "site": "owned", "target": "live", "upload_id": "client-candidate",
                    "files": [{"path": p, **v} for p, v in public_inventory(expected).items()],
                    "assets": sorted({a["url"] for a in assets})}
        snapshot = {"public/" + p: {**v, "mode": 0o444} for p, v in public_inventory(expected).items()}
        snapshot["release.json"] = {"size": 4, "sha256": "internal", "mode": 0o444}
        deployment = {"deployment_id": "deployment", "upload_id": "server-upload", "state": "committed",
                      "expected_generation": 14, "prior_release_id": 5, "admitted_release_id": 19,
                      "inventory": {"manifest": manifest, "assets": assets, "cdn_blobs": assets},
                      "outcome": {"state": "committed", "release_id": 19, "manifest": manifest},
                      "planned_work": {"accounting": "planned_not_measured_wire_bytes", "missing_site_blobs": [],
                                       "cdn_uploads": [], "site_bytes": 0, "cdn_bytes": 0}}
        before = {"selection": {"generation": 14, "release_id": 5}, "deployments": [], "releases": []}
        after = {"selection": {"generation": 15, "release_id": 19, "deployment_id": "deployment"},
                 "deployments": [deployment], "releases": [{"release_id": 19, "manifest": manifest,
                                                            "upload_id": "server-upload", "candidate_id": "client-candidate",
                                                            "deployment_id": "deployment", "snapshot": snapshot}]}
        return descriptor, expected, before, after

    def test_warm_plan_is_valid_and_race_rejected(self):
        args = self.observation()
        self.assertEqual(assert_publication(*args)["planned_work"]["site_bytes"], 0)
        args[3]["selection"]["generation"] += 1
        with self.assertRaisesRegex(ValueError, "generation race"):
            assert_publication(*args)

    def test_client_candidate_and_server_upload_identities_are_correlated_separately(self):
        args = self.observation()
        deployment = assert_publication(*args)
        self.assertNotEqual(deployment["upload_id"], deployment["inventory"]["manifest"]["upload_id"])
        for field in ("candidate_id", "upload_id", "deployment_id"):
            with self.subTest(field=field):
                args = self.observation()
                args[3]["releases"][0][field] = "foreign"
                with self.assertRaisesRegex(ValueError, "client/server upload identity"):
                    assert_publication(*args)
        args = self.observation()
        args[3]["deployments"][0]["inventory"]["manifest"]["upload_id"] = ""
        with self.assertRaisesRegex(ValueError, "canonical manifest identity"):
            assert_publication(*args)

    def test_exact_manifest_and_namespace_enforced(self):
        args = self.observation()
        args[3]["deployments"][0]["inventory"]["manifest"]["files"].pop()
        with self.assertRaisesRegex(ValueError, "site manifest"):
            assert_publication(*args)
        args = self.observation()
        args[3]["deployments"][0]["inventory"]["assets"][0]["key"] = "foreign/dev/assets-rev/object"
        with self.assertRaisesRegex(ValueError, "approved prefix"):
            assert_publication(*args)

    def test_cold_plan_boundary_and_unique_payload(self):
        args = self.observation()
        work = args[3]["deployments"][0]["planned_work"]
        work["missing_site_blobs"] = [{"sha256": digest, "size": size} for digest, size in
                                      {v["sha256"]: v["size"] for v in public_inventory(args[1]).values()}.items()]
        work["site_bytes"] = sum(b["size"] for b in work["missing_site_blobs"])
        for asset in {a["key"]: a for a in args[3]["deployments"][0]["inventory"]["assets"]}.values():
            multipart = asset["size"] > LIMIT
            work["cdn_uploads"].append({**{k: asset[k] for k in ("key", "size", "sha256")},
                                       "kind": "Multipart" if multipart else "SinglePut",
                                       "parts": [{"part_number": 1, "offset": 0, "length": LIMIT},
                                                 {"part_number": 2, "offset": LIMIT, "length": 1}] if multipart else []})
        work["cdn_bytes"] = sum(u["size"] for u in work["cdn_uploads"])
        assert_publication(*args)
        next(u for u in work["cdn_uploads"] if u["kind"] == "Multipart")["parts"][1]["length"] = 2
        with self.assertRaisesRegex(ValueError, "boundary lengths"):
            assert_publication(*args)

    def test_failure_diagnostics_never_retries_mutation(self):
        with tempfile.TemporaryDirectory() as temporary:
            run = AttachedRun(SimpleNamespace(dash_root=Path(temporary), descriptor=Path(temporary) / "fixture.json"))
            run.inspector = ["python"]
            run.pending_before = {"deployments": []}
            run.evidence["error"] = {"message": "failed"}
            run.inspect = Mock(return_value={"deployments": [{"deployment_id": "owned"}]})
            diagnostics = {"read_only": True, "objects": [{
                "head": {"native_checksum_sha256": None, "metadata_sha256": "expected"},
                "authenticated_get": {"matches_expected": False},
                "public_cdn_get": {"matches_expected": False},
            }]}
            run.command = Mock(return_value=json.dumps(diagnostics))
            run.failure_diagnostics()
            self.assertEqual(run.evidence["failure_provider_observations"], diagnostics)
            self.assertEqual(run.evidence["error"], {"message": "failed"})
            run.inspect.assert_called_once_with()
            run.command.assert_called_once()
            argv = run.command.call_args.args[0]
            self.assertEqual(argv[:4], ["overmind", "run", "python", "-c"])
            self.assertIn("provider_observations", argv[4])
            self.assertNotIn("push", argv[4])

    def test_preflight_checks_authority_without_generating_or_publishing(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            client = root / "takeoff"
            client.write_text("current executable")
            client.chmod(0o700)
            token = root / "token"
            token.write_text("private-token")
            token.chmod(0o600)
            descriptor_path = root / "fixture.json"
            origin = "https://dash.invalid"
            inspector = [str(root / ".venv/bin/python"), str(root / "scripts/setup_takeoff_e2e.py"),
                         "inspect", "--instance", "owned", "--database", "dashdb_owned",
                         "--descriptor", str(descriptor_path)]
            descriptor_path.write_text(json.dumps({
                "schema": "dash.takeoff-e2e.fixture", "schema_version": 1,
                "identity": {"dash_root": str(root), "dash_origin": origin,
                             "instance": "owned", "database": {"name": "dashdb_owned"}},
                "dash_origin": origin, "site_origin": "https://owned.invalid",
                "storage_environment": "dev", "target": "live", "site": "owned",
                "site_id": 1, "owner_id": 2, "target_id": 3, "token_file": str(token),
                "provider": {"prefix": "owned/dev/assets-rev/", "cdn_origin": "https://cdn.r2ware.dev",
                             "bucket": "r2ware-public-html"},
                "inspector": {"argv": inspector},
            }))
            descriptor_path.chmod(0o600)
            run = AttachedRun(SimpleNamespace(dash_root=root, dash_origin=origin, client=client,
                                             descriptor=descriptor_path, preflight_only=True))
            run.save = Mock()
            run.command = Mock(return_value='{"runtime": {}, "provider": {}}')
            run.inspect = Mock(return_value={"selection": {"release_id": None, "generation": 0}})
            run.cli = Mock(return_value='{"release_id": null, "generation": 0}')
            with patch("dev_instance.generate", side_effect=AssertionError("must not generate")):
                run.execute()
            run.cli.assert_called_once_with("releases")
            run.inspect.assert_called_once_with()
            run.command.assert_called_once()
            self.assertFalse((root / "source").exists())
            self.assertFalse(run.evidence["publication_attempted"])
            self.assertEqual(run.evidence["status"], "preflight-passed")

    def test_shared_http_checks_aliases_mime_privacy_and_digest(self):
        descriptor, expected, _, after = self.observation()
        files = contents("A")
        assets = after["deployments"][0]["inventory"]["assets"]
        cdn = {a["url"]: files[a["path"]] for a in assets}
        from urllib.parse import unquote, urlsplit

        def get(url, **kwargs):
            if url in cdn:
                self.assertEqual(kwargs["headers"], {})
                return SimpleNamespace(status_code=200, content=cdn[url],
                                       headers={"Content-Type": "application/octet-stream"})
            path = unquote(urlsplit(url).path).lstrip("/") or "index.html"
            mime = {".html": "text/html", ".css": "text/css", ".js": "text/javascript",
                    ".svg": "image/svg+xml", ".json": "application/json", ".txt": "text/plain",
                    ".bin": "application/octet-stream"}.get(Path(path).suffix, "")
            exists = path in files and not path.startswith("assets/cdn/")
            return SimpleNamespace(status_code=200 if exists else 404, content=files[path] if exists else b"",
                                   headers={"Content-Type": mime})

        session = SimpleNamespace(get=get)
        checked = check_http(("https://site.invalid", {"Host": "site.invalid"}), expected, assets, session=session)
        self.assertEqual(len([r for r in checked if r["route"] == "cdn"]), 5)
        self.assertTrue(any(r["path"] == "assets/site/names/café 100%.txt" and r["status"] == 200 for r in checked))
        cdn[assets[0]["url"]] = b"wrong"
        with self.assertRaises(AssertionError):
            check_http(("https://site.invalid", {}), expected, assets, session=session)


if __name__ == "__main__":
    unittest.main()
