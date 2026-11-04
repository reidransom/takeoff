#!/usr/bin/env bash
# Run only after Bash has read the complete wrapper, including the Python body.
main() {
    command -v curl >/dev/null 2>&1 || { printf '%s\n' 'takeoff: curl is required' >&2; return 1; }
    command -v python3 >/dev/null 2>&1 || { printf '%s\n' 'takeoff: Python 3 is required' >&2; return 1; }
    python3 - "$@" <<'PY'
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

ORIGIN = "https://src.r2ware.dev"
REPOSITORY = "reid/takeoff"


def download(url, destination):
    subprocess.run([
        "curl", "--fail", "--silent", "--show-error", "--location",
        "--proto", "=https", "--proto-redir", "=https",
        "--connect-timeout", "15", "--max-time", "300",
        "--output", str(destination), url,
    ], check=True)


def install():
    parser = argparse.ArgumentParser(description="Install the Takeoff client from Forgejo releases")
    parser.add_argument("--version", default="latest", help="release tag, e.g. v1.2.3 (default: latest)")
    parser.add_argument("--install-dir", type=Path, default=Path.home() / ".local/bin")
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() not in ("x86_64", "amd64"):
        raise ValueError("release binaries support Linux/amd64 only")
    version = args.version
    if version != "latest" and not re.fullmatch(r"v[0-9][A-Za-z0-9_.-]{0,126}", version, flags=re.ASCII):
        raise ValueError("--version must be a release tag such as v1.2.3")
    with tempfile.TemporaryDirectory(prefix="takeoff-install-") as work:
        work = Path(work)
        if version == "latest":
            metadata = work / "release.json"
            download(f"{ORIGIN}/api/v1/repos/{REPOSITORY}/releases/latest", metadata)
            release = json.loads(metadata.read_text())
            if not isinstance(release, dict) or release.get("draft") or release.get("prerelease"):
                raise ValueError("latest release is not a published stable release")
            version = release.get("tag_name")
            if not isinstance(version, str) or not re.fullmatch(r"v[0-9][A-Za-z0-9_.-]{0,126}", version, flags=re.ASCII):
                raise ValueError("latest release returned an invalid version tag")
        name = f"takeoff-{version}-linux-amd64.tar.gz"
        base = f"{ORIGIN}/{REPOSITORY}/releases/download/{version}"
        checksums = work / "SHA256SUMS"
        archive = work / name
        download(f"{base}/SHA256SUMS", checksums)
        expected = []
        for line in checksums.read_text(encoding="ascii").splitlines():
            match = re.fullmatch(r"([0-9a-fA-F]{64}) [ *](.+)", line)
            if match and match[2] == name:
                expected.append(match[1].lower())
        if len(expected) != 1:
            raise ValueError("SHA256SUMS must contain exactly one checksum for the client archive")
        download(f"{base}/{name}", archive)
        digest = hashlib.sha256()
        with archive.open("rb") as source:
            for chunk in iter(lambda: source.read(1024 * 1024), b""):
                digest.update(chunk)
        if digest.hexdigest() != expected[0]:
            raise ValueError("archive checksum mismatch; existing installation unchanged")
        with tarfile.open(archive, "r:gz") as package:
            members = package.getmembers()
            if len(members) != 1 or members[0].name != "takeoff" or not members[0].isfile():
                raise ValueError("release archive must contain only the regular file takeoff")
            source = package.extractfile(members[0])
            if source is None or members[0].size == 0 or not members[0].mode & 0o111:
                raise ValueError("release archive has no executable client")
            args.install_dir.mkdir(parents=True, exist_ok=True)
            destination = args.install_dir / "takeoff"
            staged = None
            try:
                with source, tempfile.NamedTemporaryFile(dir=args.install_dir, prefix=".takeoff-", delete=False) as output:
                    staged = Path(output.name)
                    shutil.copyfileobj(source, output)
                    output.flush()
                    os.fchmod(output.fileno(), 0o755)
                os.replace(staged, destination)
            finally:
                if staged is not None:
                    staged.unlink(missing_ok=True)
    print(f"Installed Takeoff {version} to {destination}")
    directory = str(args.install_dir.resolve())
    if directory not in [str(Path(entry).resolve()) for entry in os.get_exec_path()]:
        print(f"Add {directory} to PATH to run takeoff.")
    print("Run takeoff --help to get started.")


try:
    install()
except (OSError, ValueError, tarfile.TarError, subprocess.CalledProcessError) as error:
    print(f"takeoff: installation failed: {error}", file=sys.stderr)
    sys.exit(1)
PY
}
main "$@"
