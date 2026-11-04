#!/usr/bin/env python3
"""Publish the two Linux/amd64 packages to an existing Forgejo version tag."""

import argparse
import hashlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import stat
import sys
import tarfile
import io
import urllib.error
import urllib.parse
import urllib.request


class PublicationError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise PublicationError(message)


def version_tag(value):
    require(re.fullmatch(r"v[0-9][A-Za-z0-9_.-]*", value) is not None
            and len(value) <= 128, "invalid version tag")
    return value


def regular_bytes(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as source:
            require(stat.S_ISREG(os.fstat(source.fileno()).st_mode),
                    "assets must be regular files")
            return source.read()
    except OSError:
        raise PublicationError("cannot read a regular package file") from None


def load_assets(directory, tag):
    """Snapshot and validate all bytes before any release mutation."""
    root = Path(directory)
    require(not root.is_symlink() and root.is_dir(), "assets directory must be a real directory")
    names = [f"{binary}-{tag}-linux-amd64.tar.gz" for binary in ("takeoff", "takeoffd")]
    require({entry.name for entry in root.iterdir()} == set(names + ["SHA256SUMS"]),
            "assets directory must contain exactly the two versioned archives and SHA256SUMS")
    assets = {name: regular_bytes(root / name) for name in names + ["SHA256SUMS"]}
    try:
        lines = assets["SHA256SUMS"].decode("ascii").splitlines()
    except UnicodeError:
        raise PublicationError("SHA256SUMS must be ASCII") from None
    checksums = {}
    for line in lines:
        match = re.fullmatch(r"([0-9a-f]{64})  ([A-Za-z0-9_.-]+)", line)
        require(match is not None, "invalid SHA256SUMS entry")
        digest, name = match.groups()
        require(name in names and name not in checksums, "unexpected or duplicate checksum filename")
        checksums[name] = digest
    require(set(checksums) == set(names), "SHA256SUMS must cover both archives exactly")
    for binary, name in zip(("takeoff", "takeoffd"), names):
        require(hashlib.sha256(assets[name]).hexdigest() == checksums[name],
                "package SHA256 does not match SHA256SUMS")
        try:
            with tarfile.open(fileobj=io.BytesIO(assets[name]), mode="r:gz") as archive:
                members = archive.getmembers()
                require(len(members) == 1 and members[0].name == binary
                        and members[0].isreg() and members[0].mode == 0o755
                        and members[0].size > 0, "archive must contain only its root executable, mode 0755")
                # Read the payload too: tar headers alone do not establish a complete archive.
                with archive.extractfile(members[0]) as executable:
                    require(len(executable.read()) == members[0].size, "truncated package executable")
        except (tarfile.TarError, OSError, EOFError):
            raise PublicationError("invalid package archive") from None
    return assets


def origin(url):
    try:
        parts = urllib.parse.urlsplit(url)
        require(parts.scheme in ("http", "https") and parts.hostname is not None
                and parts.username is None and parts.password is None,
                "unsafe API or download URL")
        return parts.scheme, parts.hostname.lower(), parts.port or (443 if parts.scheme == "https" else 80)
    except ValueError:
        raise PublicationError("invalid API or download URL") from None


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class Forgejo:
    def __init__(self, api_url, repository, token):
        self.api_url = api_url.rstrip("/")
        self.origin = origin(self.api_url)
        parts = urllib.parse.urlsplit(self.api_url)
        require(not parts.query and not parts.fragment and parts.path.endswith("/api/v1")
                and not any(ord(c) < 33 or ord(c) > 126 for c in self.api_url),
                "API URL must end in /api/v1 without query, fragment, or credentials")
        if parts.scheme == "http":
            try:
                loopback = ipaddress.ip_address(parts.hostname).is_loopback
            except ValueError:
                loopback = parts.hostname == "localhost"
            require(loopback, "HTTP is allowed only for loopback API tests")
        require(re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository) is not None
                and all(component not in (".", "..") for component in repository.split("/")),
                "repository must be owner/repo")
        require(bool(token) and all(33 <= ord(c) <= 126 for c in token),
                "FORGEJO_TOKEN must contain a nonempty token")
        self.repo = "/repos/" + repository
        self.token = token
        self.opener = urllib.request.build_opener(NoRedirect())

    def request(self, method, url, data=None, content_type=None, missing_ok=False, download=False):
        # Never let urllib forward Authorization, including to an object-store URL.
        for hop in range(6):
            require(origin(url) == self.origin, "cross-origin API/download URL refused")
            parts = urllib.parse.urlsplit(url)
            require(not parts.fragment and not any(ord(c) < 33 or ord(c) > 126 for c in url),
                    "unsafe API or download URL")
            headers = {"Authorization": "Bearer " + self.token,
                       "Accept": "application/octet-stream" if download else "application/json"}
            if content_type:
                headers["Content-Type"] = content_type
            request = urllib.request.Request(url, data=data, headers=headers, method=method)
            try:
                with self.opener.open(request, timeout=60) as response:
                    expected_status = 201 if method == "POST" else 200
                    require(response.status == expected_status, "unexpected Forgejo HTTP status")
                    return response.read()
            except urllib.error.HTTPError as error:
                if error.code == 404 and missing_ok:
                    error.close()
                    return None
                location = error.headers.get("Location")
                status = error.code
                error.close()
                if download and status in (301, 302, 303, 307, 308) and location:
                    require(hop < 5, "too many asset download redirects")
                    url = urllib.parse.urljoin(url, location)
                    continue
                # Response bodies/URLs can contain credentials or storage capabilities.
                raise PublicationError(f"Forgejo request failed (HTTP {status}); response details suppressed") from None
            except (urllib.error.URLError, OSError, http.client.HTTPException, ValueError):
                raise PublicationError("Forgejo transport failed; details suppressed") from None
        raise PublicationError("too many asset download redirects")

    def json(self, method, path, payload=None, missing_ok=False):
        data = None if payload is None else json.dumps(payload).encode("utf-8")
        raw = self.request(method, self.api_url + self.repo + path, data,
                           "application/json" if data is not None else None, missing_ok)
        if raw is None:
            return None
        try:
            return json.loads(raw)
        except (ValueError, UnicodeError):
            raise PublicationError("Forgejo returned invalid JSON") from None

    def verify_tag(self, tag, commit):
        result = self.json("GET", "/tags/" + urllib.parse.quote(tag, safe=""))
        require(isinstance(result, dict) and result.get("name") == tag
                and isinstance(result.get("commit"), dict)
                and result["commit"].get("sha") == commit,
                "existing repository tag does not match the requested commit")

    def verify_asset(self, asset, name, expected):
        require(isinstance(asset, dict) and asset.get("name") == name
                and type(asset.get("id")) is int and asset["id"] > 0
                and asset.get("type", "attachment") == "attachment"
                and asset.get("size") == len(expected), "conflicting release asset metadata")
        url = asset.get("browser_download_url")
        require(isinstance(url, str) and bool(url), "asset has no download URL")
        actual = self.request("GET", url, download=True)
        require(hashlib.sha256(actual).digest() == hashlib.sha256(expected).digest(),
                "conflicting release asset bytes")

    def upload(self, release_id, name, payload):
        boundary = "takeoff-" + secrets.token_hex(24)
        body = (f'--{boundary}\r\nContent-Disposition: form-data; name="attachment"; '
                f'filename="{name}"\r\nContent-Type: application/octet-stream\r\n\r\n').encode("ascii")
        body += payload + f"\r\n--{boundary}--\r\n".encode("ascii")
        url = self.api_url + self.repo + f"/releases/{release_id}/assets?" + urllib.parse.urlencode({"name": name})
        raw = self.request("POST", url, body, "multipart/form-data; boundary=" + boundary)
        try:
            result = json.loads(raw)
        except (ValueError, UnicodeError):
            raise PublicationError("Forgejo returned invalid upload JSON") from None
        self.verify_asset(result, name, payload)
        return result


def release_identity(release, tag, commit):
    require(isinstance(release, dict) and release.get("tag_name") == tag
            and release.get("target_commitish") == commit
            and type(release.get("id")) is int and release["id"] > 0
            and type(release.get("draft")) is bool,
            "release tag/commit identity does not match the requested publication")
    return release["id"]


def asset_index(items):
    require(isinstance(items, list), "invalid release asset list")
    result = {}
    for item in items:
        require(isinstance(item, dict) and isinstance(item.get("name"), str), "invalid release asset entry")
        require(item["name"] not in result, "duplicate release asset names")
        result[item["name"]] = item
    return result


def publish(api, tag, commit, assets):
    api.verify_tag(tag, commit)  # This tool never creates or moves a Git tag.
    tag_path = "/releases/tags/" + urllib.parse.quote(tag, safe="")
    release = api.json("GET", tag_path, missing_ok=True)
    if release is None:
        release = api.json("POST", "/releases", {"tag_name": tag, "target_commitish": commit,
                           "name": tag, "draft": True, "prerelease": False})
        require(isinstance(release, dict) and release.get("draft") is True, "new release was not created as a draft")
    release_id = release_identity(release, tag, commit)
    path = f"/releases/{release_id}"
    existing = asset_index(api.json("GET", path + "/assets"))
    missing = [name for name in assets if name not in existing]
    require(release["draft"] or not missing,
            "published release is missing required assets; refusing to modify it")
    # Check every conflict before uploading anything. Unrelated attachments are untouched.
    verified = {}
    for name, payload in assets.items():
        if name in existing:
            api.verify_asset(existing[name], name, payload)
            verified[name] = existing[name]
    for name in missing:
        verified[name] = api.upload(release_id, name, assets[name])
    current = asset_index(api.json("GET", path + "/assets"))
    identity_fields = ("id", "name", "size", "type", "browser_download_url")
    require(all(name in current and all(current[name].get(field) == verified[name].get(field)
                for field in identity_fields) for name in assets),
            "release assets changed during publication")
    api.verify_tag(tag, commit)
    current_release = api.json("GET", tag_path)
    require(release_identity(current_release, tag, commit) == release_id
            and current_release["draft"] == release["draft"], "release changed during publication")
    if release["draft"]:
        published = api.json("PATCH", path, {"draft": False})
        require(release_identity(published, tag, commit) == release_id and published["draft"] is False,
                "Forgejo did not finalize the release")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--api-url", required=True)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--assets-dir", required=True)
    args = parser.parse_args(argv)
    try:
        tag = version_tag(args.tag)
        require(re.fullmatch(r"[0-9a-f]{40}", args.commit) is not None, "commit must be a full lowercase SHA-1")
        assets = load_assets(args.assets_dir, tag)
        api = Forgejo(args.api_url, args.repository, os.environ.get("FORGEJO_TOKEN", ""))
        publish(api, tag, args.commit, assets)
    except (PublicationError, OSError) as error:
        # Filesystem errors can expose paths, so keep those diagnostics generic too.
        message = str(error) if isinstance(error, PublicationError) else "cannot read the assets directory"
        print("Release publication refused: " + message, file=sys.stderr)
        return 1
    print(f"Verified release {tag}: two Linux/amd64 archives and SHA256SUMS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
