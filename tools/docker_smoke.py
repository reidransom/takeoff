#!/usr/bin/env python3
"""Smoke real Takeoff images using only owned containers/volumes (no host binds)."""

import argparse
import hashlib
import io
import json
from pathlib import Path, PurePosixPath
import subprocess
import tarfile
import tempfile
import uuid
from urllib.parse import quote


LABEL = "dev.takeoff.docker-smoke"
HARDEN = ["--read-only", "--cap-drop=ALL", "--security-opt=no-new-privileges:true"]
SITE = "docker-smoke"
PORT = 18763

# Runs from the source-built test image; neither runtime needs a shell or Python.
# Poll a real HTTP operation with a deadline, never a fixed startup sleep.
PROBE = r'''
import http.client, json, os, socket, stat, sys, time
mode = sys.argv[1]
class UnixHTTP(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect('/run/takeoff/transfer.sock')
deadline = time.monotonic() + 20
while True:
    connection = None
    try:
        if mode == 'unix':
            parent = os.stat('/run/takeoff')
            assert stat.S_ISDIR(parent.st_mode) and stat.S_IMODE(parent.st_mode) == 0o700, parent
            assert (parent.st_uid, parent.st_gid) == (1001, 1000), parent
            endpoint = os.stat('/run/takeoff/transfer.sock')
            assert stat.S_ISSOCK(endpoint.st_mode) and stat.S_IMODE(endpoint.st_mode) == 0o660, endpoint
            assert (endpoint.st_uid, endpoint.st_gid) == (1001, 1000), endpoint
            connection = UnixHTTP('localhost', timeout=2)
        else:
            connection = http.client.HTTPConnection('127.0.0.1', int(sys.argv[2]), timeout=2)
        connection.request('POST', '/v0/inspect', json.dumps({'site': 'docker-smoke', 'target': 'live', 'files': []}), {'Content-Type': 'application/json'})
        response = connection.getresponse()
        body = response.read()
        assert response.status == 200, (response.status, body)
        assert json.loads(body) == {'missing_blobs': []}, body
        print('Verified real ' + mode + ' /v0/inspect' + ('; parent 0700 and socket 0660 owned 1001:1000' if mode == 'unix' else ''))
        break
    except (OSError, http.client.HTTPException) as error:
        if time.monotonic() >= deadline:
            raise RuntimeError('daemon did not become ready within 20 seconds') from error
        time.sleep(min(0.1, max(0, deadline - time.monotonic())))
    finally:
        if connection is not None:
            connection.close()
'''


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def docker(*args, timeout=120, check=True):
    result = subprocess.run(
        ["docker", *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout
    )
    if check and result.returncode:
        raise RuntimeError(
            f"docker {' '.join(args)} failed ({result.returncode}):\n"
            + result.stdout.decode(errors="replace")
            + result.stderr.decode(errors="replace")
        )
    return result


def digest(data):
    return hashlib.sha256(data).hexdigest()


def snapshot(container, directory):
    """Read an archive over the Docker API; never extract daemon-controlled paths."""
    raw = docker("cp", f"{container}:{directory}/.", "-").stdout
    files, directories = {}, set()
    with tarfile.open(fileobj=io.BytesIO(raw), mode="r:*") as archive:
        for member in archive.getmembers():
            path = PurePosixPath(member.name)
            require(not path.is_absolute() and ".." not in path.parts, "unsafe Docker archive path")
            name = str(path)
            if name == ".":
                continue
            if member.isdir():
                directories.add(name)
            else:
                require(member.isfile() or member.islnk(), f"unexpected archive entry {name}")
                require(name not in files, f"duplicate archive entry {name}")
                stream = archive.extractfile(member)
                require(stream is not None, f"missing archive bytes for {name}")
                files[name] = stream.read()
    return files, directories


def expected_directories(files):
    return {
        str(parent)
        for name in files
        for parent in PurePosixPath(name).parents
        if str(parent) != "."
    }


class Smoke:
    def __init__(self):
        self.owner = uuid.uuid4().hex
        self.prefix = f"takeoff-smoke-{self.owner}"
        self.containers = []
        self.volumes = []

    def volume(self, suffix):
        name = f"{self.prefix}-{suffix}"
        self.volumes.append(name)
        docker("volume", "create", "--label", f"{LABEL}={self.owner}", name)
        return name

    def create(self, suffix, *args):
        name = f"{self.prefix}-{suffix}"
        self.containers.append(name)
        docker("create", "--name", name, "--label", f"{LABEL}={self.owner}", *HARDEN, *args)
        return name

    def run(self, suffix, *args, timeout=120):
        name = self.create(suffix, *args)
        result = docker("start", "--attach", name, timeout=timeout)
        state = json.loads(docker("inspect", "--format", "{{json .State}}", name).stdout)
        require(state["ExitCode"] == 0, f"{name} exited {state['ExitCode']}: {result.stderr.decode(errors='replace')}")
        return result.stdout.decode()

    def cleanup(self):
        errors = []
        for kind, names in (("container", self.containers), ("volume", self.volumes)):
            for name in reversed(names):
                found = docker(kind, "inspect", name, check=False)
                if found.returncode:
                    continue
                item = json.loads(found.stdout)[0]
                labels = item.get("Config", {}).get("Labels", {}) if kind == "container" else item.get("Labels", {})
                if (labels or {}).get(LABEL) != self.owner:
                    errors.append(f"refusing to remove unowned {kind} {name}")
                    continue
                args = (kind, "rm", "--force", name) if kind == "container" else (kind, "rm", name)
                result = docker(*args, check=False)
                if result.returncode:
                    errors.append(result.stderr.decode(errors="replace"))
        require(not errors, "cleanup failed: " + "; ".join(errors))


def smoke(args, resources):
    for image in (args.client_image, args.daemon_image, args.test_image):
        metadata = json.loads(docker("image", "inspect", image).stdout)[0]
        print(f"Image {image}: ID={metadata['Id']} RepoDigests={metadata.get('RepoDigests', [])}", flush=True)
        if image != args.test_image:
            user = metadata["Config"].get("User", "")
            require(user and user.split(":")[0] not in ("0", "root"), f"runtime image {image} must default to nonroot")

    for suffix, image, command in (("client-help", args.client_image, "takeoff"), ("daemon-help", args.daemon_image, "takeoffd")):
        help_text = resources.run(suffix, "--network=none", image, "--help")
        require(command in help_text and "Usage:" in help_text, f"unexpected {command} --help")
        print(f"Verified {command} --help", flush=True)

    transfer = resources.volume("transfer")
    cdn = resources.volume("cdn")
    run = resources.volume("run")
    mounts = ["--mount", f"type=volume,src={transfer},dst=/transfer", "--mount", f"type=volume,src={cdn},dst=/cdn", "--mount", f"type=volume,src={run},dst=/run/takeoff"]
    # No daemon arguments: exercise the shipped Unix socket defaults unchanged.
    unix = resources.create("unix", "--network=none", *mounts, args.daemon_image)
    docker("start", unix)
    print(resources.run("unix-probe", "--network=none", "--user=1001:1000", "--mount", f"type=volume,src={run},dst=/run/takeoff,readonly", "--entrypoint=python3", args.test_image, "-c", PROBE, "unix", timeout=45).strip(), flush=True)
    docker("stop", "--time=5", unix)
    stopped = json.loads(docker("inspect", "--format", "{{json .State}}", unix).stdout)
    require(stopped["ExitCode"] == 0, "Unix daemon did not stop gracefully with SIGINT")

    # Test-only loopback listener, no published ports or external network. The
    # actual client joins only this owned daemon's otherwise isolated namespace.
    daemon = resources.create("tcp", "--network=none", *mounts, args.daemon_image, "--listen", f"127.0.0.1:{PORT}", "--root", "/transfer", "--cdn-root", "/cdn")
    docker("start", daemon)
    print(resources.run("tcp-probe", "--network", f"container:{daemon}", "--user=1001:1000", "--entrypoint=python3", args.test_image, "-c", PROBE, "tcp", str(PORT), timeout=45).strip(), flush=True)

    site_files = {
        "index.html": b"<!doctype html><title>Takeoff image smoke</title>\n",
        "nested/space name.css": b"body { color: navy; }\n",
        "release.json": b'{"kind":"ordinary-public-content"}\n',
        "empty.txt": b"",
        "alias.html": b"<!doctype html><title>Takeoff image smoke</title>\n",
    }
    asset_path = "assets/binary #%.bin"
    asset_data = bytes(range(256)) * 17
    all_files = {**site_files, asset_path: asset_data}
    source = resources.volume("source")
    seed = resources.create("seed", "--network=none", "--mount", f"type=volume,src={source},dst=/work", args.client_image, "--help")
    with tempfile.TemporaryDirectory(prefix="takeoff-image-smoke-") as temporary:
        root = Path(temporary)
        root.chmod(0o755)
        for name, data in all_files.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.parent.chmod(0o755)
            path.write_bytes(data)
            path.chmod(0o644)
        docker("cp", str(root) + "/.", f"{seed}:/work")

    expected_cas = {f"{digest(data)[:2]}/{digest(data)}": data for data in site_files.values()}
    key = f"{SITE}/assets-rev/{digest(asset_data)}-{PurePosixPath(asset_path).name}"
    expected_cdn = {key: asset_data}
    manifests = []
    for iteration in range(2):
        summary = resources.run(f"push-{iteration}", "--network", f"container:{daemon}", "--mount", f"type=volume,src={source},dst=/work,readonly", args.client_image, "push", "/work", "--url", f"http://127.0.0.1:{PORT}/v0", "--site", SITE, "--target", "live", "--cdn-prefix", "assets/").strip()
        expected_uploads = len(expected_cas) if iteration == 0 else 0
        require(summary == f"staged {len(site_files)} site files ({expected_uploads} blobs uploaded), 1 cdn assets (0 multipart chunks)", f"unexpected push summary: {summary}")
        candidates, directories = snapshot(daemon, "/transfer/staging")
        ids = sorted({name.split("/")[0] for name in candidates})
        require(len(ids) == iteration + 1, f"expected {iteration + 1} distinct candidate envelopes, got {ids}")
        expected_candidates = {}
        for identifier in ids:
            require(str(uuid.UUID(identifier)) == identifier, f"invalid candidate ID {identifier}")
            manifest_path = f"{identifier}/release.json"
            require(manifest_path in candidates, f"missing candidate manifest {identifier}")
            manifest = json.loads(candidates[manifest_path])
            expected_manifest = {
                "version": 1, "site": SITE, "target": "live", "upload_id": identifier,
                "files": [{"path": name, "size": len(data), "sha256": digest(data)} for name, data in sorted(site_files.items())],
                "assets": [f"http://127.0.0.1:{PORT}/v0/s3/object/{quote(key, safe='/-._~')}"]
            }
            require(manifest == expected_manifest, f"candidate manifest differs: {manifest}")
            expected_candidates[manifest_path] = candidates[manifest_path]
            expected_candidates.update({f"{identifier}/public/{name}": data for name, data in site_files.items()})
        require(candidates == expected_candidates, "candidate public payload/envelope differs from exact expected tree")
        require(directories == expected_directories(expected_candidates), "candidate directory tree differs")
        cas, _ = snapshot(daemon, "/transfer/blobs/sha256")
        actual_cdn, _ = snapshot(daemon, "/cdn")
        require(cas == expected_cas, "CAS persisted bytes differ or repeat added unexpected blobs")
        require(actual_cdn == expected_cdn, "CDN persisted bytes differ or repeat added unexpected objects")
        current = {name: data for name, data in candidates.items() if name.endswith("/release.json") and "/public/" not in name}
        if iteration:
            require(all(current.get(name) == data for name, data in manifests[0].items()), "repeat mutated the original candidate manifest")
        manifests.append(current)
        print(f"Verified push {iteration + 1}: {summary}; exact candidate envelope, CAS and CDN bytes", flush=True)
    print("Image smoke passed: private local staging only; no Dash/publication/provider access", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client-image", required=True)
    parser.add_argument("--daemon-image", required=True)
    parser.add_argument("--test-image", required=True, help="source-built test target with Python 3 for socket probes")
    args = parser.parse_args()
    resources = Smoke()
    try:
        smoke(args, resources)
    except BaseException:
        for name in resources.containers:
            result = docker("logs", "--tail=30", name, check=False)
            if result.returncode == 0 and (result.stdout or result.stderr):
                print(f"Logs {name}:\n" + (result.stdout + result.stderr).decode(errors="replace"), flush=True)
        raise
    finally:
        resources.cleanup()


if __name__ == "__main__":
    main()
