#!/usr/bin/env python3
"""Controlled HTTP contract tests: no Docker, external API, or real release."""

import copy
from email import policy
from email.parser import BytesParser
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
import urllib.parse


TAG = "v1.2.3"
COMMIT = "a" * 40
TOKEN = "local-test-secret"
REPO = "/api/v1/repos/owner/takeoff"
SCRIPT = Path(__file__).with_name("publish_release.py")


def packages(root):
    result = {}
    for binary in ("takeoff", "takeoffd"):
        content = (binary + " executable payload\n").encode() + bytes(range(256))
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
            member = tarfile.TarInfo(binary)
            member.mode = 0o755
            member.size = len(content)
            archive.addfile(member, io.BytesIO(content))
        result[f"{binary}-{TAG}-linux-amd64.tar.gz"] = buffer.getvalue()
    result["SHA256SUMS"] = "".join(f"{hashlib.sha256(data).hexdigest()}  {name}\n"
                                  for name, data in result.items()).encode()
    for name, payload in result.items():
        (root / name).write_bytes(payload)
    return result


class LocalForgejo:
    """Store release state independently of requests; validate mutations and MIME."""

    def __init__(self):
        self.release = None
        self.assets = {}
        self.payloads = {}
        self.events = []
        self.errors = []
        self.tag_commit = COMMIT
        self.fail_upload = None
        self.corrupt_upload = None
        self.redirect = None
        self.download_redirect = None
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), self.handler())
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def seed_release(self, draft=True):
        self.release = {"id": 17, "tag_name": TAG, "target_commitish": COMMIT,
                        "name": "Retain administrator title", "body": "Retain administrator notes",
                        "prerelease": False, "draft": draft}

    def add_asset(self, name, payload):
        asset_id = len(self.assets) + 1
        asset = {"id": asset_id, "uuid": f"00000000-0000-0000-0000-{asset_id:012d}",
                 "name": name, "size": len(payload), "type": "attachment",
                 "download_count": 0,
                 "browser_download_url": f"{self.url}/owner/takeoff/releases/download/{TAG}/{name}"}
        self.assets[name] = asset
        self.payloads[name] = payload
        return asset

    def handler(self):
        state = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def respond(self, status, payload, headers=None):
                if isinstance(payload, (dict, list)):
                    payload = json.dumps(payload).encode()
                self.send_response(status)
                for key, value in (headers or {}).items():
                    self.send_header(key, value)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_GET(self):
                self.handle_request()

            def do_POST(self):
                self.handle_request()

            def do_PATCH(self):
                self.handle_request()

            def handle_request(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                state.events.append((self.command, self.path, dict(self.headers), body))
                try:
                    self.route(body)
                except Exception as error:
                    state.errors.append(repr(error))
                    self.respond(500, b"fixture contract violation")

            def route(self, body):
                assert self.headers.get("Authorization") == "Bearer " + TOKEN
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                if state.redirect and path == REPO + "/tags/" + TAG:
                    self.respond(302, b"", {"Location": state.redirect})
                elif self.command == "GET" and path == REPO + "/tags/" + TAG:
                    self.respond(200, {"name": TAG, "commit": {"sha": state.tag_commit}})
                elif self.command == "GET" and path == REPO + "/releases/tags/" + TAG:
                    self.respond(404, b"missing") if state.release is None else self.respond(200, state.release)
                elif self.command == "POST" and path == REPO + "/releases":
                    assert state.release is None
                    assert self.headers.get_content_type() == "application/json"
                    payload = json.loads(body)
                    assert payload == {"tag_name": TAG, "target_commitish": COMMIT,
                                       "name": TAG, "draft": True, "prerelease": False}
                    state.release = {"id": 17, **payload}
                    self.respond(201, state.release)
                elif self.command == "GET" and path == REPO + "/releases/17/assets":
                    assert state.release is not None
                    self.respond(200, list(state.assets.values()))
                elif self.command == "POST" and path == REPO + "/releases/17/assets":
                    assert state.release is not None and state.release["draft"]
                    query = urllib.parse.parse_qs(parsed.query)
                    assert set(query) == {"name"} and len(query["name"]) == 1
                    name = query["name"][0]
                    assert name not in state.assets
                    assert self.headers.get_content_type() == "multipart/form-data"
                    message = BytesParser(policy=policy.default).parsebytes(
                        b"Content-Type: " + self.headers["Content-Type"].encode() + b"\r\nMIME-Version: 1.0\r\n\r\n" + body)
                    assert message.is_multipart()
                    parts = list(message.iter_parts())
                    assert len(parts) == 1
                    part = parts[0]
                    assert part.get_content_disposition() == "form-data"
                    assert part.get_param("name", header="Content-Disposition") == "attachment"
                    assert part.get_filename() == name
                    assert part.get_content_type() == "application/octet-stream"
                    payload = part.get_payload(decode=True)
                    if state.fail_upload == name:
                        self.respond(500, (TOKEN + " https://storage.invalid/?signature=private-capability").encode())
                        return
                    if state.corrupt_upload == name:
                        payload = b"!" + payload[1:]
                    asset = state.add_asset(name, payload)
                    # Forgejo's upload response uses the UUID route; lists use tag/name.
                    self.respond(201, {**asset, "browser_download_url":
                                      f"{state.url}/attachments/{asset['uuid']}"})
                elif self.command == "GET" and (path.startswith(f"/owner/takeoff/releases/download/{TAG}/")
                                               or path.startswith("/attachments/")):
                    if path.startswith("/attachments/"):
                        uuid = path.rsplit("/", 1)[1]
                        name = next(name for name, asset in state.assets.items() if asset["uuid"] == uuid)
                    else:
                        name = urllib.parse.unquote(path.rsplit("/", 1)[1])
                    assert name in state.assets
                    location = (state.download_redirect.get(name) if isinstance(state.download_redirect, dict)
                                else state.download_redirect)
                    if location and location != path:
                        self.respond(302, b"", {"Location": location})
                    else:
                        state.assets[name]["download_count"] += 1
                        self.respond(200, state.payloads[name])
                elif self.command == "PATCH" and path == REPO + "/releases/17":
                    assert state.release is not None and state.release["draft"]
                    assert self.headers.get_content_type() == "application/json"
                    assert json.loads(body) == {"draft": False}
                    assert all(name in state.assets for name in (f"takeoff-{TAG}-linux-amd64.tar.gz",
                                                                 f"takeoffd-{TAG}-linux-amd64.tar.gz", "SHA256SUMS"))
                    assert all(asset["download_count"] > 0 for name, asset in state.assets.items()
                               if name != "administrator.txt")
                    state.release["draft"] = False
                    self.respond(200, state.release)
                else:
                    raise AssertionError("unexpected method/path")

        return Handler


class PublisherTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        self.expected = packages(self.directory)
        self.api = LocalForgejo()
        self.addCleanup(self.api.close)

    def invoke(self, *, token=TOKEN, tag=TAG, commit=COMMIT):
        environment = os.environ.copy()
        environment["FORGEJO_TOKEN"] = token
        environment["NO_PROXY"] = environment["no_proxy"] = "127.0.0.1,localhost"
        result = subprocess.run([sys.executable, str(SCRIPT), "--api-url", self.api.url + "/api/v1",
                                 "--repository", "owner/takeoff", "--tag", tag, "--commit", commit,
                                 "--assets-dir", str(self.directory)], env=environment,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=15)
        self.assertEqual(self.api.errors, [])
        self.assertNotIn(TOKEN, result.stdout + result.stderr)
        self.assertNotIn("private-capability", result.stdout + result.stderr)
        return result

    def mutations(self):
        return [(method, path) for method, path, _, _ in self.api.events if method != "GET"]

    def test_first_publish_verifies_exact_multipart_bytes_then_finalizes(self):
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.api.release["draft"])
        self.assertEqual(self.api.payloads, self.expected)
        self.assertEqual(self.mutations()[0], ("POST", REPO + "/releases"))
        self.assertEqual(self.mutations()[-1], ("PATCH", REPO + "/releases/17"))
        self.assertEqual(len(self.mutations()), 5)

    def test_partial_failure_remains_draft_and_identical_rerun_resumes(self):
        self.api.fail_upload = f"takeoffd-{TAG}-linux-amd64.tar.gz"
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertTrue(self.api.release["draft"])
        self.assertEqual(list(self.api.assets), [f"takeoff-{TAG}-linux-amd64.tar.gz"])
        self.assertNotIn("PATCH", [method for method, _ in self.mutations()])
        self.api.fail_upload = None
        self.api.events.clear()
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.api.release["draft"])
        self.assertEqual(self.api.payloads, self.expected)
        self.assertEqual(len(self.mutations()), 3)

    def test_published_rerun_preserves_release_and_unrelated_assets(self):
        self.api.seed_release(draft=False)
        for name, payload in self.expected.items():
            self.api.add_asset(name, payload)
        self.api.add_asset("administrator.txt", b"unrelated")
        before = copy.deepcopy(self.api.release)
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.api.release, before)
        self.assertEqual(self.api.payloads, {**self.expected, "administrator.txt": b"unrelated"})
        self.assertEqual(self.mutations(), [])
        self.assertTrue(all(asset["download_count"] == 1 for name, asset in self.api.assets.items()
                            if name in self.expected))

    def test_existing_draft_preserves_administrator_assets_and_notes(self):
        self.api.seed_release()
        self.api.add_asset("administrator.txt", b"keep this")
        before = copy.deepcopy(self.api.release)
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.api.release, {**before, "draft": False})
        self.assertEqual(self.api.payloads, {**self.expected, "administrator.txt": b"keep this"})

    def test_equal_size_conflict_is_detected_before_any_missing_upload(self):
        self.api.seed_release()
        name = f"takeoffd-{TAG}-linux-amd64.tar.gz"
        payload = self.expected[name]
        self.api.add_asset(name, b"!" + payload[1:])
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertIn("conflicting release asset bytes", result.stderr)
        self.assertEqual(self.mutations(), [])
        self.assertTrue(self.api.release["draft"])
        self.assertEqual(self.api.payloads[name], b"!" + payload[1:])

    def test_corrupted_upload_response_bytes_leave_draft(self):
        self.api.corrupt_upload = f"takeoff-{TAG}-linux-amd64.tar.gz"
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertTrue(self.api.release["draft"])
        self.assertEqual(len(self.api.assets), 1)
        self.assertNotIn("PATCH", [method for method, _ in self.mutations()])

    def test_wrong_existing_git_tag_commit_creates_nothing(self):
        self.api.tag_commit = "b" * 40
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertIsNone(self.api.release)
        self.assertEqual(self.mutations(), [])

    def test_wrong_existing_release_commit_is_not_modified(self):
        self.api.seed_release()
        self.api.release["target_commitish"] = "b" * 40
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.mutations(), [])

    def test_wrong_existing_release_tag_is_not_modified(self):
        self.api.seed_release()
        self.api.release["tag_name"] = "v9.9.9"
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.mutations(), [])

    def test_published_incomplete_release_is_not_modified(self):
        self.api.seed_release(draft=False)
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.mutations(), [])
        self.assertFalse(self.api.release["draft"])

    def test_checksummed_unsafe_archive_is_rejected_before_network(self):
        name = f"takeoff-{TAG}-linux-amd64.tar.gz"
        with tarfile.open(self.directory / name, mode="w:gz") as archive:
            member = tarfile.TarInfo("../takeoff")
            member.mode = 0o755
            member.size = 1
            archive.addfile(member, io.BytesIO(b"x"))
        self.expected[name] = (self.directory / name).read_bytes()
        (self.directory / "SHA256SUMS").write_text("".join(
            f"{hashlib.sha256(payload).hexdigest()}  {filename}\n"
            for filename, payload in self.expected.items() if filename != "SHA256SUMS"))
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.api.events, [])

    def test_bad_checksum_is_rejected_before_network(self):
        name = f"takeoff-{TAG}-linux-amd64.tar.gz"
        (self.directory / name).write_bytes(b"not the checksummed bytes")
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.api.events, [])

    def test_other_tag_package_directory_is_rejected_before_network(self):
        result = self.invoke(tag="v2.0.0")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.api.events, [])

    def test_symlink_asset_is_rejected_before_network(self):
        name = f"takeoff-{TAG}-linux-amd64.tar.gz"
        (self.directory / name).unlink()
        (self.directory / name).symlink_to("SHA256SUMS")
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.api.events, [])

    def test_missing_token_and_invalid_identifiers_are_local_failures(self):
        for kwargs in ({"token": ""}, {"tag": "v1\ninjection"}, {"commit": "main"}):
            with self.subTest(kwargs=kwargs):
                result = self.invoke(**kwargs)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(self.api.events, [])

    def test_api_redirect_never_forwards_token(self):
        other = LocalForgejo()
        self.addCleanup(other.close)
        self.api.redirect = other.url + "/stolen?signature=private-capability"
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(other.events, [])
        self.assertEqual(self.mutations(), [])

    def test_download_redirect_never_forwards_token_cross_origin(self):
        other = LocalForgejo()
        self.addCleanup(other.close)
        self.api.download_redirect = other.url + "/stolen?signature=private-capability"
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(other.events, [])
        self.assertTrue(self.api.release["draft"])
        self.assertNotIn("PATCH", [method for method, _ in self.mutations()])

    def test_direct_cross_origin_asset_url_is_refused(self):
        other = LocalForgejo()
        self.addCleanup(other.close)
        self.api.seed_release()
        name = next(iter(self.expected))
        asset = self.api.add_asset(name, self.expected[name])
        asset["browser_download_url"] = other.url + "/stolen?signature=private-capability"
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(other.events, [])
        self.assertEqual(self.mutations(), [])

    def test_same_origin_download_redirect_reads_actual_bytes(self):
        self.api.seed_release()
        self.api.download_redirect = {}
        for name, payload in self.expected.items():
            asset = self.api.add_asset(name, payload)
            self.api.download_redirect[name] = "/attachments/" + asset["uuid"]
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.api.release["draft"])
        self.assertEqual(self.mutations(), [("PATCH", REPO + "/releases/17")])


if __name__ == "__main__":
    unittest.main()
