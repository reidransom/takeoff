"""Exercise an explicitly selected, already-running native Dash development fixture.

No servers, databases, provider policies, or pytest fixtures are created or reset.
The fixture target must have one writer. Failures preserve private run diagnostics.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import uuid
from urllib.parse import quote, urlsplit

import requests

from assertions import check_http
from generate import CDN_PREFIX, LIMIT, generate, safe_path

CA_BUNDLE = "/etc/ssl/certs/ca-certificates.crt"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def private_text(path):
    path = safe_path(path)
    info = path.stat()
    require(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid()
            and stat.S_IMODE(info.st_mode) == 0o600, "private input must be owned mode 0600")
    return path.read_text()


def scrub(text, token):
    text = text.replace(token, "[REDACTED]") if token else text
    # No URL from subprocess diagnostics is necessary evidence; even an unsigned
    # URL may contain a storage capability in its path or query.
    text = re.sub(r"https?://[^\s\"'<>]+", "[URL REDACTED]", text)
    return re.sub(r"(?i)(bearer\s+|(?:authorization|secret|token|x-amz-[\w-]+)[=:]\s*)\S+",
                  r"\1[REDACTED]", text)


def public_inventory(expected):
    return {p: {k: v[k] for k in ("size", "sha256")}
            for p, v in expected.items() if v["route"] == "site"}


def files_by_path(files):
    result = {entry["path"]: {k: entry[k] for k in ("size", "sha256")} for entry in files}
    require(len(result) == len(files), "duplicate manifest paths")
    return result


def assert_history(before, after):
    retained = {row["release_id"]: row for row in after["releases"]}
    for row in before["releases"]:
        require(retained.get(row["release_id"]) == row, "historical sealed release changed or disappeared")


def assert_publication(descriptor, expected, before, after):
    selection = after["selection"]
    require(selection["generation"] == before["selection"]["generation"] + 1,
            "publication generation race: expected exactly one increment")
    previous = {row["deployment_id"] for row in before["deployments"]}
    new = [row for row in after["deployments"] if row["deployment_id"] not in previous]
    require(len(new) == 1, "expected exactly one new fixture deployment (single-writer race)")
    deployment = new[0]
    require(deployment["deployment_id"] == selection["deployment_id"]
            and deployment["state"] == "committed"
            and deployment["admitted_release_id"] == selection["release_id"]
            and selection["release_id"] > 0
            and deployment["expected_generation"] == before["selection"]["generation"]
            and deployment["prior_release_id"] == before["selection"]["release_id"],
            "publication does not match inspected intent/selected admitted release")
    inventory = deployment["inventory"]
    manifest = inventory["manifest"]
    require(manifest["version"] == 1 and manifest["site"] == descriptor["site"]
            and manifest["target"] == "live" and manifest["upload_id"] == deployment["upload_id"],
            "canonical manifest identity mismatch")
    require(files_by_path(manifest["files"]) == public_inventory(expected), "exact site manifest mismatch")
    blobs = inventory["cdn_blobs"]
    require(files_by_path(blobs) == {p: {k: v[k] for k in ("size", "sha256")}
                                   for p, v in expected.items() if v["route"] == "cdn"},
            "exact CDN inventory mismatch")
    assets = inventory["assets"]
    require(len(assets) == 5 and {a["path"] for a in assets} == {b["path"] for b in blobs},
            "canonical source associations incomplete")
    for asset in assets:
        entry = expected[asset["path"]]
        key = descriptor["provider"]["prefix"] + entry["sha256"] + "-" + Path(asset["path"]).name
        require(asset == {"path": asset["path"], "key": key,
                          "url": descriptor["provider"]["cdn_origin"] + "/" + quote(key, safe="/"),
                          "size": entry["size"], "sha256": entry["sha256"]},
                "canonical association escaped approved prefix or differs from inventory")
    require(manifest["assets"] == sorted({a["url"] for a in assets}), "manifest canonical URLs mismatch")
    outcome = deployment["outcome"]
    require(outcome == {"state": "committed", "release_id": selection["release_id"], "manifest": manifest},
            "committed outcome differs from exact canonical manifest")
    release = next(row for row in after["releases"] if row["release_id"] == selection["release_id"])
    require(release["manifest"] == manifest and release["deployment_id"] == deployment["deployment_id"],
            "sealed manifest does not match deployment")
    snapshot = release["snapshot"]
    require(set(snapshot) == {"release.json"} | {"public/" + p for p in public_inventory(expected)},
            "private/config bytes leaked into sealed envelope")
    require({p.removeprefix("public/"): {k: v[k] for k in ("size", "sha256")}
             for p, v in snapshot.items() if p.startswith("public/")} == public_inventory(expected),
            "sealed public tree differs from deterministic inventory")
    require(snapshot["release.json"]["sha256"] != expected["release.json"]["sha256"],
            "internal envelope confused with ordinary public release.json")
    work = deployment["planned_work"]
    require(work["accounting"] == "planned_not_measured_wire_bytes", "unknown accounting contract")
    missing = work["missing_site_blobs"]
    allowed = {v["sha256"]: v["size"] for v in expected.values() if v["route"] == "site"}
    require(len({b["sha256"] for b in missing}) == len(missing)
            and all(allowed.get(b["sha256"]) == b["size"] for b in missing)
            and work["site_bytes"] == sum(b["size"] for b in missing), "invalid planned site work")
    by_key = {a["key"]: a for a in assets}
    require(len({u["key"] for u in work["cdn_uploads"]}) == len(work["cdn_uploads"]), "duplicate CDN work")
    for upload in work["cdn_uploads"]:
        asset = by_key[upload["key"]]
        require(all(upload[k] == asset[k] for k in ("size", "sha256")), "CDN work mismatch")
        multipart = upload["size"] > LIMIT
        require(upload["kind"] == ("Multipart" if multipart else "SinglePut"), "wrong upload boundary")
        require(upload["parts"] == ([{"part_number": 1, "offset": 0, "length": LIMIT},
                                      {"part_number": 2, "offset": LIMIT, "length": 1}] if multipart else []),
                "wrong multipart boundary lengths")
    require(work["cdn_bytes"] == sum(u["size"] for u in work["cdn_uploads"]), "invalid planned CDN bytes")
    assert_history(before, after)
    return deployment


def provider_observations(descriptor_path, deployment_id):
    """Read-only diagnosis of ONE inspector-correlated owned deployment.

    Called under Dash's interpreter/environment after failure, never as a
    fallback admission path. Native checksum absence remains a hard failure.
    """
    from contextlib import closing

    from app.config import c
    from app.database import db
    from app.main import app
    from app.publishing.sync_models import SyncDeployment
    from app.publishing.sync_spaces import storage_client
    from botocore.exceptions import ClientError
    from scripts.setup_takeoff_e2e import configuration, owned, private_file

    descriptor = json.loads(private_file(Path(descriptor_path)))
    identity = configuration(c, descriptor["identity"]["instance"], descriptor["identity"]["database"]["name"])
    require(identity == descriptor["identity"], "provider diagnosis instance mismatch")
    record = json.loads(private_file(Path(descriptor_path).with_name("ownership.json")))
    require(record["ownership_id"] == descriptor["ownership_id"], "provider diagnosis ownership mismatch")
    result = {"deployment_id": deployment_id, "read_only": True, "objects": [],
              "native_checksum_prerequisite_missing": False}
    with app.app_context(), db.connection_context(), db.atomic():
        db.execute_sql("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        owner, site, target = owned(record)
        deployment = SyncDeployment.get_by_id(deployment_id)
        require(deployment.target_id == target.id and deployment.upload.site_id == site.id
                and deployment.upload.created_by_id == owner.id, "provider diagnosis escaped owned fixture")
        prefix = site.slug + "/dev/assets-rev/"
        require(target.storage_environment == "dev" and prefix == descriptor["provider"]["prefix"],
                "provider diagnosis escaped approved environment")
        require(c.S3_BUCKET == descriptor["provider"]["bucket"] == "r2ware-public-html"
                and c.S3_CLIENT["endpoint_url"] == descriptor["provider"]["endpoint"] == "https://nyc3.digitaloceanspaces.com"
                and c.EXTERNAL_SYNC_CDN_URL.rstrip("/") == descriptor["provider"]["cdn_origin"] == "https://cdn.r2ware.dev",
                "provider diagnosis differs from authorized backend")
        result["state"] = deployment.state
        with closing(storage_client()) as client, requests.Session() as session:
            session.trust_env = False
            session.verify = CA_BUNDLE
            objects = {blob["key"]: blob for blob in deployment.inventory["cdn_blobs"]}
            for key, blob in objects.items():
                require(key.startswith(prefix) and blob["url"] == descriptor["provider"]["cdn_origin"] + "/" + quote(key, safe="/"),
                        "provider diagnosis escaped canonical owned object")
                observed = {"path": blob["path"], "key": key}
                result["objects"].append(observed)
                try:
                    head = client.head_object(Bucket=c.S3_BUCKET, Key=key, ChecksumMode="ENABLED")
                    observed["head"] = {"status": head["ResponseMetadata"]["HTTPStatusCode"],
                                        "size": head.get("ContentLength"), "content_type": head.get("ContentType"),
                                        "native_checksum_sha256": head.get("ChecksumSHA256"),
                                        "native_checksum_header": head["ResponseMetadata"]["HTTPHeaders"].get("x-amz-checksum-sha256"),
                                        "metadata_sha256": head.get("Metadata", {}).get("sha256")}
                    result["native_checksum_prerequisite_missing"] |= not bool(head.get("ChecksumSHA256"))
                    response = client.get_object(Bucket=c.S3_BUCKET, Key=key, ChecksumMode="ENABLED",
                                                 IfMatch=head["ETag"])
                    digest, size = hashlib.sha256(), 0
                    with closing(response["Body"]) as body:
                        for chunk in iter(lambda: body.read(1024 * 1024), b""):
                            digest.update(chunk)
                            size += len(chunk)
                    observed["authenticated_get"] = {
                        "status": response["ResponseMetadata"]["HTTPStatusCode"], "size": size,
                        "sha256": digest.hexdigest(), "native_checksum_sha256": response.get("ChecksumSHA256"),
                        "native_checksum_header": response["ResponseMetadata"]["HTTPHeaders"].get("x-amz-checksum-sha256"),
                        "matches_expected": size == blob["size"] and digest.hexdigest() == blob["sha256"]}
                except ClientError as error:
                    observed["provider_error"] = {"code": str(error.response["Error"]["Code"]),
                                                  "status": error.response["ResponseMetadata"]["HTTPStatusCode"]}
                response = session.get(blob["url"], timeout=30, allow_redirects=False)
                observed["public_cdn_get"] = {
                    "status": response.status_code, "size": len(response.content),
                    "sha256": hashlib.sha256(response.content).hexdigest(),
                    "content_type": response.headers.get("Content-Type", ""),
                    "matches_expected": response.status_code == 200 and len(response.content) == blob["size"]
                    and hashlib.sha256(response.content).hexdigest() == blob["sha256"]}
    return result


class AttachedRun:
    def __init__(self, args):
        self.args = args
        self.token = ""
        self.evidence = {"schema": "takeoff.attached-dev-evidence", "schema_version": 1,
                         "status": "running", "phase": "inputs", "commands": [], "scenarios": [],
                         "accounting": "planned_not_measured_wire_bytes; CLI completed upload counts; not packet capture"}

    def save(self):
        path = self.args.evidence
        temporary = path.with_name(path.name + ".tmp")
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as stream:
            json.dump(self.evidence, stream, indent=2, sort_keys=True)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        temporary.replace(path)
        fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)

    def command(self, argv, *, cwd, token=False):
        env = {**os.environ, "REQUESTS_CA_BUNDLE": CA_BUNDLE, "SSL_CERT_FILE": CA_BUNDLE,
               "AWS_CA_BUNDLE": CA_BUNDLE}
        env.pop("DASH_API_TOKEN", None)
        if token:
            env["DASH_API_TOKEN"] = self.token
        try:
            result = subprocess.run([str(v) for v in argv], cwd=cwd, env=env, capture_output=True,
                                    text=True, timeout=600)
        except subprocess.TimeoutExpired:
            self.evidence["commands"].append({"argv": list(map(str, argv)), "timeout": True})
            self.save()
            raise ValueError("command timed out; outcome may be ambiguous; inspect recorded operation, do not repeat push") from None
        record = {"argv": list(map(str, argv)), "returncode": result.returncode,
                  "stdout": scrub(result.stdout, self.token), "stderr": scrub(result.stderr, self.token)}
        self.evidence["commands"].append(record)
        self.save()
        require(result.returncode == 0, "command failed; see scrubbed command diagnostics; no runner retry attempted")
        return result.stdout

    def inspect(self, generation=None):
        argv = ["overmind", "run", *self.inspector]
        if generation is not None:
            argv += ["--expected-generation", str(generation)]
        value = json.loads(self.command(argv, cwd=self.args.dash_root))
        require(value["schema"] == "dash.takeoff-e2e.inspection" and value["schema_version"] == 1
                and value["read_only"] is True and value["identity"] == self.descriptor["identity"]
                and all(value[k] == self.descriptor[k] for k in ("site", "site_id", "target", "target_id", "storage_environment"))
                and value["provider_prefix"] == self.descriptor["provider"]["prefix"], "inspector identity/schema mismatch")
        self.evidence.setdefault("inspections", []).append(value)
        self.save()
        return value

    def cli(self, command, *arguments):
        return self.command([self.args.client, command, *arguments, "--url", self.args.dash_origin,
                             "--site", self.descriptor["site"], "--target", "live"],
                            cwd=self.args.run_dir, token=True)

    def http(self, expected, assets):
        try:
            with requests.Session() as session:
                session.trust_env = False
                session.verify = CA_BUNDLE
                return check_http((self.descriptor["site_origin"], {}), expected, assets, session=session)
        except requests.RequestException as error:
            raise ValueError("public site/CDN HTTP prerequisite failed (" + type(error).__name__ + ")") from None

    def failure_diagnostics(self):
        if not hasattr(self, "inspector"):
            return
        observed = self.inspect()
        if not hasattr(self, "pending_before"):
            return
        previous = {row["deployment_id"] for row in self.pending_before["deployments"]}
        new = [row for row in observed["deployments"] if row["deployment_id"] not in previous]
        if len(new) != 1:
            return
        code = (f"import json, sys; sys.path.insert(0, {str(Path(__file__).resolve().parent)!r}); "
                "from dev_instance import provider_observations; "
                f"print(json.dumps(provider_observations({str(self.args.descriptor)!r}, {new[0]['deployment_id']!r})))")
        diagnostics = json.loads(self.command(["overmind", "run", self.inspector[0], "-c", code],
                                             cwd=self.args.dash_root))
        self.evidence["failure_provider_observations"] = diagnostics
        if diagnostics["native_checksum_prerequisite_missing"]:
            self.evidence["error"]["provider_prerequisite"] = (
                "Spaces returned existing objects without native ChecksumSHA256 for authenticated "
                "ChecksumMode=ENABLED HEAD; fail-closed storage_checksum_unsupported. "
                "Correct metadata or full GET digest is not a substitute for the required native checksum.")

    def execute(self):
        args = self.args
        descriptor = self.descriptor = json.loads(private_text(args.descriptor))
        require(descriptor["schema"] == "dash.takeoff-e2e.fixture" and descriptor["schema_version"] == 1,
                "unsupported private descriptor")
        require(args.dash_root.is_absolute() and args.client.is_absolute() and args.descriptor.is_absolute(),
                "Dash root, client and descriptor paths must be absolute")
        require(descriptor["identity"]["dash_root"] == str(args.dash_root)
                and descriptor["dash_origin"] == args.dash_origin == descriptor["identity"]["dash_origin"]
                and descriptor["storage_environment"] == "dev" and descriptor["target"] == "live"
                and descriptor["provider"]["prefix"] == descriptor["site"] + "/dev/assets-rev/"
                and descriptor["provider"]["cdn_origin"] == "https://cdn.r2ware.dev",
                "explicit attachment differs from owned dev descriptor")
        parsed = urlsplit(args.dash_origin)
        require(parsed.scheme == "https" and parsed.netloc and not parsed.path
                and not parsed.query and not parsed.fragment and not parsed.username, "requires trusted Dash ROOT origin, never /v0")
        require(args.client.is_file() and os.access(args.client, os.X_OK), "explicit current takeoff executable unavailable")
        self.token = os.environ.get("DASH_API_TOKEN") or private_text(Path(descriptor["token_file"])).strip()
        require(bool(self.token), "fixture token missing")
        self.inspector = [str(args.dash_root / ".venv/bin/python"),
                          str(args.dash_root / "scripts/setup_takeoff_e2e.py"), "inspect",
                          "--instance", descriptor["identity"]["instance"], "--database",
                          descriptor["identity"]["database"]["name"], "--descriptor", str(args.descriptor)]
        require(descriptor["inspector"]["argv"] == self.inspector, "descriptor inspector invocation mismatch")
        self.evidence.update(fixture={k: descriptor[k] for k in ("site", "site_id", "owner_id", "target_id", "target", "storage_environment", "dash_origin", "site_origin")},
                             provider={k: descriptor["provider"][k] for k in ("prefix", "bucket", "cdn_origin")},
                             client=str(args.client), client_sha256=hashlib.sha256(args.client.read_bytes()).hexdigest())
        self.evidence["phase"] = "preflight"
        self.save()
        # Reuse task03's nonmutating runtime/provider checks under the same effective
        # Overmind environment. This is not setup and cannot create/renew resources.
        code = ("import json; from app.config import c; from scripts.setup_takeoff_e2e import configuration, runtime_preflight, provider_preflight; "
                f"configuration(c, {descriptor['identity']['instance']!r}, {descriptor['identity']['database']['name']!r}); "
                f"print(json.dumps(dict(runtime=runtime_preflight(c), provider=provider_preflight(c, {descriptor['provider']['prefix']!r}))))")
        checks = json.loads(self.command(["overmind", "run", self.inspector[0], "-c", code], cwd=args.dash_root))
        self.evidence["preflight"] = checks
        current = self.inspect()
        listing = json.loads(self.cli("releases"))
        require(all(listing[k] == current["selection"][k] for k in ("release_id", "generation")), "authenticated release selection mismatch")
        if args.preflight_only:
            self.evidence.update(status="preflight-passed", phase="preflight",
                                 selection=current["selection"], publication_attempted=False,
                                 limitations="Read-only readiness only; provider checksum/write compatibility and native lifecycle remain unproven")
            self.save()
            return
        known_site, known_cdn = set(), set()
        initial_a = None
        dry_comparison = None
        previous_expected = None
        for label, revision in (("initial-A", "A"), ("repeat-A", "A"), ("revision-B", "B"), ("rename", "rename")):
            self.evidence["phase"] = label
            expected = generate(args.run_dir / "source", revision, args.run_dir / f"inventory-{revision}.json")
            self.evidence.setdefault("inventories", {})[revision] = expected
            before = self.inspect(current["selection"]["generation"])
            require(before == current, "fixture changed between phases")
            if revision == "B":
                self.evidence["phase"] = "dry-run-B"
                dry_comparison = json.loads(self.cli("push", str(args.run_dir / "source"), "--cdn-prefix", CDN_PREFIX, "--dry-run"))
                delta = {"added": sorted(expected.keys() - previous_expected.keys()),
                         "removed": sorted(previous_expected.keys() - expected.keys()),
                         "changed": sorted(p for p in expected.keys() & previous_expected.keys() if expected[p] != previous_expected[p])}
                require(set(dry_comparison) == set(delta) | {"missing_bytes"}
                        and all(dry_comparison[k] == v for k, v in delta.items()), "dry-run exact path delta mismatch")
                after = self.inspect(before["selection"]["generation"])
                require(before == after, "dry run changed fixture selection/deployments/sealed releases")
                http = self.http(initial_a[0], initial_a[1])
                require(self.inspect(before["selection"]["generation"]) == before, "dry-run/readback race")
                self.evidence["scenarios"].append({"scenario": "dry-run-B", "comparison": dry_comparison, "selection": after["selection"], "http": http})
                self.save()
                self.evidence["phase"] = label
            self.pending_before = before
            stdout = self.cli("push", str(args.run_dir / "source"), "--cdn-prefix", CDN_PREFIX)
            match = re.fullmatch(r"published (\d+) site files \((\d+) blobs uploaded\), (\d+) cdn assets \((\d+) multipart chunks\)\s*", stdout)
            require(match is not None, "CLI did not acknowledge published success (staged is not acceptance)")
            after = self.inspect(before["selection"]["generation"] + 1)
            deployment = assert_publication(descriptor, expected, before, after)
            work = deployment["planned_work"]
            require(tuple(map(int, match.groups())) == (len(public_inventory(expected)), len(work["missing_site_blobs"]), 5,
                    sum(len(u["parts"]) for u in work["cdn_uploads"])), "CLI completion counts differ from canonical planned work")
            require(not any(b["sha256"] in known_site for b in work["missing_site_blobs"])
                    and not any(u["key"] in known_cdn for u in work["cdn_uploads"]), "already verified content uploaded again")
            if label == "repeat-A":
                require(work["site_bytes"] == work["cdn_bytes"] == 0 and not work["missing_site_blobs"] and not work["cdn_uploads"], "repeat uploaded file payload")
            if revision == "B":
                require(dry_comparison["missing_bytes"] == work["site_bytes"] + work["cdn_bytes"], "dry-run missing bytes differ from actual stored plan")
            if revision == "rename":
                allowed = expected["downloads.html"]["sha256"]
                require(all(b["sha256"] == allowed for b in work["missing_site_blobs"]) and not work["cdn_uploads"], "rename uploaded reused content")
            http = self.http(expected, deployment["inventory"]["assets"])
            require(self.inspect(after["selection"]["generation"]) == after, "publication/readback race")
            self.evidence["scenarios"].append({"scenario": label, "selection": after["selection"], "deployment_id": deployment["deployment_id"], "stdout": stdout.strip(), "planned_work": work, "http": http})
            self.save()
            known_site.update(v["sha256"] for v in expected.values() if v["route"] == "site")
            known_cdn.update(a["key"] for a in deployment["inventory"]["assets"])
            if initial_a is None:
                initial_a = (expected, deployment["inventory"]["assets"], after["selection"])
            previous_expected, current = expected, after
        self.evidence["phase"] = "rollback-A"
        listing = json.loads(self.cli("releases"))
        require(all(listing[k] == current["selection"][k] for k in ("release_id", "generation"))
                and initial_a[2]["release_id"] in {r["release_id"] for r in listing["releases"]}, "retained-A/current generation mismatch")
        before = self.inspect(current["selection"]["generation"])
        require(before == current, "fixture changed before rollback")
        operation = str(uuid.uuid4())
        intent = {"operation_id": operation, "release_id": initial_a[2]["release_id"], "expected_generation": listing["generation"]}
        self.evidence["rollback_intent"] = intent
        self.save()  # fsync durable identity BEFORE the selection mutation.
        rolled = json.loads(self.cli("rollback", "--release", str(intent["release_id"]), "--expected-generation", str(intent["expected_generation"]), "--operation-id", operation))
        after = self.inspect(intent["expected_generation"] + 1)
        require(after["selection"]["release_id"] == intent["release_id"], "rollback did not select retained A")
        require(after["deployments"] == before["deployments"] and after["releases"] == before["releases"], "rollback created upload/release work or changed sealed history")
        http = self.http(initial_a[0], initial_a[1])
        require(self.inspect(after["selection"]["generation"]) == after, "rollback/readback race")
        self.evidence["scenarios"].append({"scenario": "rollback-A", "intent": intent, "selection": after["selection"], "outcome": rolled, "http": http, "new_deployments": 0, "new_releases": 0, "upload_payload": 0, "upload_accounting": "retained selection only; unchanged fixture deployment/release observations; not packet capture"})
        # Warm CAS/provider reruns must not force uploads. Report whether each
        # transfer shape was exercised this run, separately from prior committed
        # fixture plans; never call planned bytes measured network traffic.
        def kinds(rows):
            return sorted({u["kind"] for row in rows if row["state"] == "committed" for u in row["planned_work"]["cdn_uploads"]})
        run_ids = {s.get("deployment_id") for s in self.evidence["scenarios"]}
        self.evidence["provider_transfer_coverage"] = {"this_run_committed_plan_kinds": kinds([d for d in after["deployments"] if d["deployment_id"] in run_ids]), "fixture_historical_committed_plan_kinds": kinds(after["deployments"]), "warm_reuse_allowed": True}
        require(kinds(after["deployments"]) == ["Multipart", "SinglePut"], "provider single-PUT/multipart prerequisite remains unproven in this owned fixture")
        self.evidence.update(status="passed", phase="complete")
        self.save()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dash-root", required=True, type=Path)
    parser.add_argument("--dash-origin", required=True, help="exact trusted Dash ROOT origin, without trailing slash")
    parser.add_argument("--descriptor", required=True, type=Path)
    parser.add_argument("--client", required=True, type=Path, help="absolute current takeoff executable")
    parser.add_argument("--run-dir", required=True, type=Path, help="fresh absolute private run directory; never reused")
    parser.add_argument("--evidence", required=True, type=Path, help="new absolute JSON path outside generated source")
    parser.add_argument("--preflight-only", action="store_true",
                        help="check descriptor, runtime/provider readiness and authenticated selection without generating or publishing")
    args = parser.parse_args()
    try:
        require(args.run_dir.is_absolute() and args.evidence.is_absolute(), "run/evidence paths must be absolute")
        args.run_dir = safe_path(args.run_dir)
        args.evidence = safe_path(args.evidence)
        require(not args.run_dir.exists() and not args.evidence.exists(), "run directory and evidence must be fresh")
        source = args.run_dir / "source"
        require(args.evidence != source and source not in args.evidence.parents, "evidence must be outside public source")
        repo = Path(__file__).resolve().parents[2]
        require(args.run_dir != repo and repo / "takeoff-test" not in args.run_dir.parents, "never mutate committed fixture tree")
        args.run_dir.mkdir(parents=True, mode=0o700)
        args.evidence.parent.mkdir(parents=True, exist_ok=True)
        os.umask(0o077)
        run = AttachedRun(args)
        try:
            run.execute()
        except Exception as error:
            run.evidence.update(status="failed", error={"type": type(error).__name__, "message": scrub(str(error), run.token) if isinstance(error, (ValueError, AssertionError)) else "prerequisite/operation failed; see phase and scrubbed command diagnostics"})
            try:
                run.failure_diagnostics()
            except Exception as diagnostic_error:
                run.evidence["failure_diagnostics_unavailable"] = type(diagnostic_error).__name__
            run.save()
            print(f"attached-dev failed in {run.evidence['phase']}; diagnostics: {args.evidence}", file=sys.stderr)
            return 1
    except (OSError, ValueError) as error:
        parser.exit(1, f"attached-dev: {error}\n")
    print(f"attached-dev {run.evidence['status']}: {args.evidence}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
