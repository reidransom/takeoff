"""Run Takeoff's website lifecycle using read-only Dash fixtures and owned local DB."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import uuid

REPO = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent

# Reuse the dependency's deterministic faults, not website-specific fault controls.
NEGATIVE_REGRESSIONS = [
    "testdb/test_external_sync.py::test_every_session_route_requires_owner_and_enabled_target",
    "testdb/test_external_sync.py::test_finalized_source_mutation_cannot_cross_admission_boundary",
    "testdb/test_external_sync.py::test_stale_reuse_rejection_preserves_prior_selection_and_activation",
    "testdb/test_external_sync.py::test_admitted_retry_rechecks_multipart_metadata_without_object_get",
    "testdb/test_external_sync.py::test_multipart_rollback_rechecks_cdn_availability_without_object_get",
    "testdb/test_external_sync.py::test_retained_release_rollback_reselection_and_historical_replay",
    "testdb/test_external_sync.py::test_rollback_and_inspection_authority_and_scope",
    "testdb/test_external_sync_client.py::test_actual_publication_waits_for_rollback_then_rejects_stale_generation",
    "testfs/test_sync_spaces_http.py::test_real_single_put_bad_bytes_are_rejected_and_not_committable",
    "testfs/test_sync_spaces_http.py::test_real_multipart_bad_part_rejected_and_abort_is_idempotent",
    "testfs/test_sync_spaces_http.py::test_existing_corrupt_or_ambiguous_object_fails_closed",
    "testfs/test_sync_spaces_http.py::test_metadata_identity_trusts_authorized_producer_without_body_verification",
    "testfs/test_sync_spaces_http.py::test_metadata_only_publish_and_reuse_without_native_checksum_or_get",
]


def worker(dash, temporary):
    sys.path[:0] = [str(dash), str(HERE)]
    import pytest
    import testdb.conftest as database_fixtures

    spec = importlib.util.spec_from_file_location("website_dash_fixtures", dash / "conftest.py")
    fixtures = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fixtures)
    return pytest.main([
        "-q", "-s", "-p", "no:cacheprovider", "--confcutdir", str(HERE),
        "--basetemp", str(temporary / "l"),
        str(HERE / "dash_lifecycle.py"),
    ], plugins=[fixtures, database_fixtures])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dash-root", type=Path, required=True)
    parser.add_argument("--evidence", type=Path)
    parser.add_argument("--caddy-directory", type=Path,
                        help="Prepend the native caddy directory (avoid inactive version-manager shims)")
    parser.add_argument("--regressions", action="store_true",
                        help="Also run existing Dash actual-client/admission/activation/contract regressions")
    parser.add_argument("--negative-regressions", action="store_true",
                        help="Also reuse Dash's source/CDN integrity, authorization and stale-generation cases")
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    dash = args.dash_root.resolve()
    if args.worker:
        return worker(dash, args.worker)
    if not args.evidence:
        parser.error("--evidence is required")
    evidence = args.evidence.resolve()
    if evidence == REPO / "takeoff-test" or REPO / "takeoff-test" in evidence.parents:
        parser.error("evidence must stay outside the public fixture")
    required = [dash / p for p in (
        ".venv/bin/python", "conftest.py", "testdb/conftest.py",
        "testdb/test_external_sync_client.py", "testdb/sync_http.py",
        "testfs/sync_s3_fixture.py", "justfile",
    )] + [REPO / "target/debug" / name for name in ("takeoff", "takeoffd")]
    for path in required:
        if not path.is_file():
            parser.error(f"missing prerequisite: {path}; install Dash dependencies/build Takeoff first")
    path = os.environ["PATH"]
    if args.caddy_directory:
        path = str(args.caddy_directory.resolve()) + os.pathsep + path
    for name in ("createdb", "psql", "dropdb", "just", "caddy"):
        if not shutil.which(name, path=path):
            parser.error(f"missing prerequisite executable: {name}")
    # Never inherit credentials, application configuration, Python hooks or proxies.
    env = {key: value for key, value in os.environ.items()
           if key in {"PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM"}}
    env["PATH"] = path
    name = "dashdb_test_takeoff_website_" + uuid.uuid4().hex
    url = f"postgresql://dashu:password@127.0.0.1:5432/{name}"
    env.update(DW_CONFIG_CLS="app.config.TestConfig", TEST_DBSTRING=url,
               GOOSE_DBSTRING=url, PGPASSWORD="password", PYTHONDONTWRITEBYTECODE="1",
               TAKEOFF_CLIENT_BINARY=str(REPO / "target/debug/takeoff"),
               TAKEOFF_SERVER_BINARY=str(REPO / "target/debug/takeoffd"),
               PYTHONPATH=str(dash), NO_PROXY="127.0.0.1,localhost", UV_OFFLINE="1",
               UV_NO_SYNC="1", UV_FROZEN="1")
    commands = []

    def run(command, cwd=REPO):
        commands.append([str(part) for part in command])
        subprocess.run(command, cwd=cwd, env=env, check=True)

    # Keep Caddy's Unix admin-socket paths below Linux's 108-byte limit.
    local = REPO / ".scratch"
    local.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="tw-", dir=local) as directory:
        temporary = Path(directory)
        run(["createdb", "-h", "127.0.0.1", "-U", "dashu", name])
        try:
            run(["psql", "-h", "127.0.0.1", "-U", "dashu", "-d", name,
                 "-v", "ON_ERROR_STOP=1", "-c", "CREATE SCHEMA app;"])
            run(["just", "migrate"], cwd=dash)
            run([str(dash / ".venv/bin/python"), "-B", str(Path(__file__).resolve()),
                 "--dash-root", str(dash), "--worker", str(temporary)])
            result = json.loads(next((temporary / "l").glob("*/evidence.json")).read_text())
            if args.regressions:
                run([str(dash / ".venv/bin/python"), "-B", "-m", "pytest", "-q", "-s",
                     "-p", "no:cacheprovider", "--basetemp", str(temporary / "r"),
                     "testdb/test_external_sync_client.py::test_actual_client_repeat_sync",
                     "testdb/test_external_sync_client.py::test_actual_client_config_and_read_only_dry_run",
                     "testdb/test_external_admission.py", "testdb/test_external_activation.py",
                     "testdb/test_external_release_contract.py"], cwd=dash)
            if args.negative_regressions:
                run([str(dash / ".venv/bin/python"), "-B", "-m", "pytest", "-v", "-s",
                     "-p", "no:cacheprovider", "--basetemp", str(temporary / "n"),
                     *NEGATIVE_REGRESSIONS], cwd=dash)
            result.update(database=name, commands=commands,
                          existing_regressions=args.regressions,
                          negative_regressions=NEGATIVE_REGRESSIONS if args.negative_regressions else [],
                          limitations="No browser/visual, cloud/provider or deployed-topology acceptance")
        finally:
            run(["dropdb", "-h", "127.0.0.1", "-U", "dashu", name])
        evidence.parent.mkdir(parents=True, exist_ok=True)
        evidence.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    print(f"Publication lifecycle passed; owned database dropped; evidence: {evidence}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
