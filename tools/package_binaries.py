#!/usr/bin/env python3
"""Package the source-built Linux/amd64 binaries from tested Docker runtimes."""

import argparse
from dataclasses import dataclass
import gzip
import hashlib
import io
import json
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import uuid


PLATFORM = "linux-amd64"
BINARIES = ("takeoff", "takeoffd")
LABEL = "dev.takeoff.binary-package"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def validate_version(version):
    require(
        re.fullmatch(r"v[0-9][A-Za-z0-9_.-]{0,126}", version, flags=re.ASCII) is not None,
        "version must be a Docker-safe ASCII tag starting with v and a digit (at most 128 characters)",
    )


def validate_output(output_dir):
    path = Path(output_dir)
    require(".." not in path.parts, "output directory must not contain parent traversal")
    require(not any(parent.is_symlink() for parent in path.parents), "output directory must not use symlink parents")
    require(not path.exists() and not path.is_symlink(), "output directory must not already exist")
    require(path.parent.is_dir(), "output directory parent must already exist")
    return path


@dataclass(frozen=True)
class Binary:
    data: bytes
    mode: int


def validate_binary(name, binary):
    require(binary.mode & 0o111, f"{name} is not executable in its runtime image")
    data = binary.data
    require(len(data) >= 64 and data[:4] == b"\x7fELF", f"{name} is not a complete ELF header")
    require(data[4:7] == b"\x02\x01\x01", f"{name} must be ELF64 little-endian version 1")
    require(data[7] in (0, 3), f"{name} has an unsupported ELF OS ABI")
    require(int.from_bytes(data[16:18], "little") in (2, 3), f"{name} is not an ELF executable")
    require(int.from_bytes(data[18:20], "little") == 62, f"{name} is not an amd64 ELF executable")
    require(int.from_bytes(data[20:24], "little") == 1, f"{name} has an unsupported ELF version")
    require(int.from_bytes(data[52:54], "little") == 64, f"{name} has an invalid ELF64 header size")


def docker(*args, check=True):
    result = subprocess.run(
        ["docker", *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=120
    )
    if check and result.returncode:
        raise RuntimeError(
            f"docker {' '.join(args)} failed ({result.returncode}):\n"
            + result.stderr.decode(errors="replace")
        )
    return result


def image_id(image):
    metadata = json.loads(docker("image", "inspect", "--", image).stdout)
    require(len(metadata) == 1, f"expected one runtime image for {image}")
    return validate_image_metadata(metadata[0], image)


def validate_image_metadata(metadata, image):
    require(
        (metadata.get("Os"), metadata.get("Architecture")) == ("linux", "amd64"),
        f"runtime image {image} must be linux/amd64",
    )
    identifier = metadata.get("Id", "")
    require(re.fullmatch(r"sha256:[0-9a-f]{64}", identifier) is not None, "invalid Docker image ID")
    return identifier


def read_binary(archive_bytes, name):
    """Read one regular file without extracting daemon-controlled archive paths."""
    with tarfile.open(fileobj=io.BytesIO(archive_bytes), mode="r:*") as archive:
        members = archive.getmembers()
        require(len(members) == 1, f"expected only {name} in Docker copy archive")
        member = members[0]
        require(member.name == name, f"unexpected or unsafe Docker archive path for {name}")
        require(member.isfile(), f"{name} must be a regular file, not a link")
        stream = archive.extractfile(member)
        require(stream is not None, f"missing Docker archive bytes for {name}")
        with stream:
            data = stream.read()
        require(len(data) == member.size, f"truncated Docker archive bytes for {name}")
        binary = Binary(data, member.mode)
        validate_binary(name, binary)
        return binary


class Containers:
    def __init__(self):
        self.owner = uuid.uuid4().hex
        self.names = []

    def copy(self, name, image):
        container = f"takeoff-package-{self.owner}-{name}"
        # Register before create: even a partially successful Docker invocation
        # must be cleaned up, but only after its unique ownership label matches.
        self.names.append(container)
        docker(
            "create", "--name", container, "--label", f"{LABEL}={self.owner}",
            "--platform=linux/amd64", "--network=none", "--read-only",
            "--cap-drop=ALL", "--security-opt=no-new-privileges:true", image,
        )
        return read_binary(docker("cp", f"{container}:/{name}", "-").stdout, name)

    def cleanup(self):
        errors = []
        for name in reversed(self.names):
            try:
                found = docker("container", "inspect", name, check=False)
                if found.returncode:
                    message = found.stderr.decode(errors="replace")
                    if "No such container" not in message and "No such object" not in message:
                        errors.append(f"could not inspect owned container {name}: {message}")
                    continue
                metadata = json.loads(found.stdout)[0]
                labels = metadata.get("Config", {}).get("Labels") or {}
                if labels.get(LABEL) != self.owner:
                    errors.append(f"refusing to remove unowned container {name}")
                    continue
                removed = docker("container", "rm", "--force", name, check=False)
                if removed.returncode:
                    errors.append(f"could not remove owned container {name}: " + removed.stderr.decode(errors="replace"))
            except (OSError, ValueError, IndexError, subprocess.TimeoutExpired) as error:
                errors.append(f"could not clean up owned container {name}: {error}")
        require(not errors, "container cleanup failed: " + "; ".join(errors))


def package_binaries(version, binaries, output_dir):
    """Write the complete deterministic asset set into a newly owned directory."""
    validate_version(version)
    require(set(binaries) == set(BINARIES), "exactly takeoff and takeoffd binaries are required")
    for name in BINARIES:
        validate_binary(name, binaries[name])
    output = validate_output(output_dir)
    output.mkdir(mode=0o755)
    created = []
    try:
        checksums = []
        for name in BINARIES:
            filename = f"{name}-{version}-{PLATFORM}.tar.gz"
            path = output / filename
            with path.open("xb") as destination:
                created.append(path)
                with gzip.GzipFile(filename="", mode="wb", fileobj=destination, mtime=0, compresslevel=9) as compressed:
                    with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as archive:
                        member = tarfile.TarInfo(name)
                        member.size = len(binaries[name].data)
                        member.mode = 0o755
                        member.uid = member.gid = member.mtime = 0
                        member.uname = member.gname = ""
                        archive.addfile(member, io.BytesIO(binaries[name].data))
            checksums.append(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {filename}\n")
        manifest = output / "SHA256SUMS"
        with manifest.open("x", encoding="ascii", newline="\n") as destination:
            created.append(manifest)
            destination.write("".join(checksums))
    except BaseException:
        # Never recursively remove a directory: only this invocation's files.
        for path in reversed(created):
            path.unlink()
        output.rmdir()
        raise
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True)
    parser.add_argument("--client-image", required=True)
    parser.add_argument("--daemon-image", required=True)
    parser.add_argument("--output-dir", required=True, help="new directory in an existing parent")
    args = parser.parse_args()
    try:
        validate_version(args.version)
        validate_output(args.output_dir)
        # Resolve both tags to immutable, platform-checked IDs before extraction.
        images = {"takeoff": image_id(args.client_image), "takeoffd": image_id(args.daemon_image)}
        resources = Containers()
        try:
            binaries = {name: resources.copy(name, images[name]) for name in BINARIES}
        finally:
            resources.cleanup()
        output = package_binaries(args.version, binaries, args.output_dir)
        print(f"Packaged tested runtime binaries for linux/amd64 in {output}")
    except (RuntimeError, OSError, ValueError, tarfile.TarError, subprocess.TimeoutExpired) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
