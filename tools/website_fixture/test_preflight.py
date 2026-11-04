"""Reject disposable invalid website copies before contacting either protocol."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import unittest

import generate as fixture


class Tripwire(BaseHTTPRequestHandler):
    """An observable network boundary, not a replacement deployment service."""
    def log_message(self, *args):
        pass

    def handle_one_request(self):
        # Count even malformed/unsupported requests, before dispatching a method.
        self.server.requests.append(self.client_address)
        super().handle_one_request()


def check_preflight(client):
    client = client.resolve()
    if not client.is_file():
        raise RuntimeError(f"missing actual CLI: {client}; run cargo build --workspace")
    env = {key: value for key, value in os.environ.items()
           if key in {"PATH", "HOME", "USER", "LANG", "LC_ALL"}}
    env["DASH_API_TOKEN"] = "inert-preflight-token"
    observations = []
    with tempfile.TemporaryDirectory(prefix="takeoff-negative-") as temporary:
        work = Path(temporary)
        pristine = work / "pristine"
        expected = fixture.generate(pristine, "A", work / "inventory.json")
        boundary = ThreadingHTTPServer(("127.0.0.1", 0), Tripwire)
        boundary.requests = []
        thread = threading.Thread(target=boundary.serve_forever, daemon=True)
        thread.start()
        try:
            for case in ("omitted-prefix", "root-symlink", "root-file", "file-symlink",
                         "directory-symlink", "fifo", "backslash"):
                # Each case has its own full copy, never the user's public fixture.
                source = work / case
                shutil.copytree(pristine, source)
                argument = source
                if case == "root-symlink":
                    argument = work / "linked-root"
                    argument.symlink_to(source, target_is_directory=True)
                elif case == "root-file":
                    argument = source / "index.html"
                elif case == "file-symlink":
                    (source / "linked-file").symlink_to(pristine / "index.html")
                elif case == "directory-symlink":
                    (source / "linked-directory").symlink_to(pristine / "docs", target_is_directory=True)
                elif case == "fifo":
                    os.mkfifo(source / "pipe")
                elif case == "backslash":
                    (source / "unsafe\\name.txt").write_bytes(b"not a wire path")
                for protocol, suffix in (("Dash", ""), ("private", "/v0")):
                    command = [str(client), "push", str(argument), "--url",
                               f"http://127.0.0.1:{boundary.server_port}{suffix}",
                               "--site", "takeoff-fixture"]
                    if case == "omitted-prefix":
                        # Explicitly omit CDN routing rather than inherit assets/.
                        command += ["--no-cdn"]
                    else:
                        command += ["--cdn-prefix", fixture.CDN_PREFIX]
                    result = subprocess.run(command, cwd=work, env=env, capture_output=True,
                                            text=True, timeout=15)
                    assert result.returncode != 0, (case, protocol, result.stdout)
                    assert boundary.requests == [], (case, protocol, boundary.requests)
                    assert env["DASH_API_TOKEN"] not in result.stdout + result.stderr
                    observations.append({"case": case, "protocol": protocol, "command": command,
                                         "returncode": result.returncode, "requests": 0,
                                         "stderr": result.stderr.strip()})
            assert fixture.scan(pristine) == {p: (v["size"], v["sha256"]) for p, v in expected.items()}
        finally:
            boundary.shutdown()
            boundary.server_close()
            thread.join()
    return {"cases": observations, "requests": 0, "pristine_unchanged": True,
            "limitations": "Preflight only; publication/admission use existing Dash regressions"}


class PreflightTests(unittest.TestCase):
    def test_actual_cli_rejects_invalid_copies_without_network(self):
        check_preflight(fixture.REPO / "target/debug/takeoff")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", type=Path, default=fixture.REPO / "target/debug/takeoff")
    parser.add_argument("--evidence", type=Path, required=True)
    args = parser.parse_args()
    evidence = fixture.safe_path(args.evidence)
    public = fixture.REPO / "takeoff-test"
    if evidence == public or public in evidence.parents:
        parser.error("evidence must stay outside the public fixture")
    result = check_preflight(args.client)
    evidence.parent.mkdir(parents=True, exist_ok=True)
    evidence.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    print(f"Rejected {len(result['cases'])} actual CLI cases with zero network requests; evidence: {evidence}")
