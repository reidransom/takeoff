"""Loopback-only actual Rust/client staging and ordinary HTTP preview; no publication."""
import argparse
from collections import Counter
from functools import partial
import hashlib
from http.server import BaseHTTPRequestHandler, SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import subprocess
import tempfile
import threading
from urllib.error import HTTPError
from urllib.parse import quote, urlsplit
from urllib.request import build_opener, ProxyHandler, Request

import generate as fixture

HTTP = build_opener(ProxyHandler({}))


def fetch(url):
    # Refuse non-loopback URLs even if returned by an unexpected service.
    assert urlsplit(url).hostname in ("127.0.0.1", "localhost", "::1"), url
    with HTTP.open(url, timeout=30) as response:
        return response.read(), response.headers.get_content_type()


class QuietPreview(SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


class Recorder(BaseHTTPRequestHandler):
    """Record the real plan without replacing the service or its upload URLs."""
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.forward()

    def do_PUT(self):
        self.forward()

    def do_GET(self):
        self.forward()

    def forward(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        headers = {k: v for k, v in self.headers.items() if k.lower() not in ("host", "connection", "content-length")}
        request = Request(self.server.upstream + self.path, data=body if body else None,
                          headers=headers, method=self.command)
        try:
            response = HTTP.open(request, timeout=60)
        except HTTPError as error:
            response = error
        with response:
            data = response.read()
            self.server.requests.append({"method": self.command, "path": self.path,
                                         "bytes": len(body), "status": response.status})
            if self.path == "/v0/plan" and response.status == 200:
                self.server.plans.append(json.loads(data))
            self.send_response(response.status)
            self.send_header("Content-Type", response.headers.get("Content-Type", "application/octet-stream"))
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)


def serve(server):
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return thread


def snapshot(root):
    return {p.relative_to(root).as_posix(): (p.stat().st_ino, p.stat().st_size, p.stat().st_mtime_ns)
            for p in root.rglob("*") if p.is_file()}


def run(source, evidence, client, server):
    expected = fixture.inventory(fixture.contents("A"))
    assert fixture.scan(source) == {p: (v["size"], v["sha256"]) for p, v in expected.items()}
    evidence = fixture.safe_path(evidence)
    source = fixture.safe_path(source)
    assert evidence != source and source not in evidence.parents
    evidence.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="takeoff-website-smoke-") as temporary:
        work = Path(temporary)
        command = [str(server), "--listen", "127.0.0.1:0", "--root", str(work / "transfer"), "--cdn-root", str(work / "cdn")]
        process = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        proxy = preview = None
        try:
            # The server binds first, then announces its actual ephemeral port.
            line = process.stderr.readline().strip()
            match = re.fullmatch(r"listening on (127\.0\.0\.1:\d+)", line)
            assert match, line
            upstream = "http://" + match[1]
            proxy = ThreadingHTTPServer(("127.0.0.1", 0), Recorder)
            proxy.upstream, proxy.requests, proxy.plans = upstream, [], []
            serve(proxy)
            base = f"http://127.0.0.1:{proxy.server_port}"
            push = [str(client), "push", str(source), "--url", base + "/v0", "--site", "takeoff-fixture", "--cdn-prefix", fixture.CDN_PREFIX]
            summaries = []
            manifests = []
            storage_before_repeat = None
            for iteration in range(2):
                result = subprocess.run(push, capture_output=True, text=True, check=True, timeout=120, cwd=work)
                summary = result.stdout.strip()
                assert summary.startswith("staged "), summary
                summaries.append(summary)
                candidates = sorted((work / "transfer/staging").iterdir())
                assert len(candidates) == iteration + 1
                envelopes = {p.name: p for p in candidates}
                plan = proxy.plans[iteration]
                envelope = envelopes[plan["plan_id"]]
                manifest = json.loads((envelope / "release.json").read_text())
                manifests.append(manifest)
                assert {p.name for p in envelope.iterdir()} == {"public", "release.json"}
                site_expected = {p: (v["size"], v["sha256"]) for p, v in expected.items() if v["route"] == "site"}
                assert fixture.scan(envelope / "public") == site_expected
                assert {f["path"]: (f["size"], f["sha256"]) for f in manifest["files"]} == site_expected
                assert json.loads((envelope / "public/release.json").read_text())["kind"] == "ordinary-public-content"
                assert set(manifest["assets"]) == {a["url"] for a in plan["assets"]}
                assert len(plan["assets"]) == 5 and len(manifest["assets"]) == 4
                assert {a["path"] for a in plan["assets"]} == {p for p, v in expected.items() if v["route"] == "cdn"}
                by_path = {a["path"]: a for a in plan["assets"]}
                assert by_path["assets/cdn/small.bin"]["key"] == by_path["assets/cdn/aliases/small.bin"]["key"]
                assert by_path["assets/cdn/small.bin"]["key"] != by_path["assets/cdn/renamed-small.bin"]["key"]
                for asset in plan["assets"]:
                    data, _ = fetch(asset["url"])
                    assert (len(data), hashlib.sha256(data).hexdigest()) == (expected[asset["path"]]["size"], expected[asset["path"]]["sha256"])
                storage = {"cas": snapshot(work / "transfer/blobs"), "cdn": snapshot(work / "cdn")}
                if iteration == 0:
                    assert len(plan["missing_blobs"]) == len({v["sha256"] for v in expected.values() if v["route"] == "site"})
                    uploads = plan["cdn_uploads"]
                    assert Counter(next(iter(u)) for u in uploads) == {"SinglePut": 3, "Multipart": 1}
                    assert len({next(iter(u.values()))["key"] for u in uploads}) == 4
                    parts = next(u["Multipart"]["parts"] for u in uploads if "Multipart" in u)
                    assert [p["length"] for p in parts] == [16777216, 1]
                    assert "(2 multipart chunks)" in summary
                    storage_before_repeat = storage
                else:
                    assert plan["missing_blobs"] == [] and plan["cdn_uploads"] == []
                    assert "(0 blobs uploaded)" in summary and "(0 multipart chunks)" in summary
                    assert storage == storage_before_repeat
            preview = ThreadingHTTPServer(("127.0.0.1", 0), partial(QuietPreview, directory=str(source)))
            serve(preview)
            preview_base = f"http://127.0.0.1:{preview.server_port}"
            responses = []
            for path, item in expected.items():
                if item["route"] != "site":
                    continue
                data, content_type = fetch(preview_base + "/" + quote(path))
                assert (len(data), hashlib.sha256(data).hexdigest()) == (item["size"], item["sha256"])
                if path.endswith(".html"):
                    assert content_type == "text/html"
                if path.endswith(".css"):
                    assert content_type == "text/css"
                if path.endswith(".svg"):
                    assert content_type == "image/svg+xml"
                responses.append({"path": path, "bytes": len(data), "content_type": content_type})
            assert fetch(preview_base + "/")[0] == (source / "index.html").read_bytes()
            result = {"scope": "private local staging, not Dash publication", "push_command": push,
                      "server_command": command, "summaries": summaries, "files": len(expected),
                      "source_bytes": sum(v["size"] for v in expected.values()),
                      "site_files": len(site_expected), "site_bytes": sum(s for s, _ in site_expected.values()),
                      "first_missing_site_blobs": len(proxy.plans[0]["missing_blobs"]),
                      "first_missing_site_bytes": sum(b["size"] for b in proxy.plans[0]["missing_blobs"]),
                      "first_cdn_single_puts": 3, "first_cdn_multipart_parts": [16777216, 1],
                      "repeat_missing_site_blobs": 0, "repeat_cdn_upload_plans": 0,
                      "repeat_storage_unchanged": True, "preview_responses": responses,
                      "plans": [{"plan_id": p["plan_id"], "assets": p["assets"]} for p in proxy.plans],
                      "manifests": manifests, "proxied_requests": proxy.requests,
                      "limitations": ["Visual appearance unverified; no browser opened", "No Dash publication or cloud/provider proof", "Proxy records control/site requests, CDN upload URLs go directly to Rust"]}
            evidence.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
            print("\n".join(summaries))
            print(f"Verified {len(site_expected)} preview files plus /; all 5 CDN associations and exact candidate trees; repeat zero upload plans. Evidence: {evidence}")
        finally:
            for running in (preview, proxy):
                if running:
                    running.shutdown()
                    running.server_close()
            process.terminate()
            try:
                process.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.communicate()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=fixture.REPO / "takeoff-test")
    parser.add_argument("--client", type=Path, default=fixture.REPO / "target/debug/deploy-client")
    parser.add_argument("--server", type=Path, default=fixture.REPO / "target/debug/deploy-server")
    parser.add_argument("--evidence", type=Path, required=True)
    args = parser.parse_args()
    run(args.source.absolute(), args.evidence, args.client.absolute(), args.server.absolute())


if __name__ == "__main__":
    main()
