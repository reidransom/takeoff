use deploy_core::{
    boundary::{strict_json, StoragePolicy, UploadRequest},
    transfer::{inventory_digest, manifest_digest, prepare_inventory},
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const UPLOAD: &str = "00000000-0000-4000-8000-000000000001";
const OP: &str = "00000000-0000-4000-8000-000000000002";
struct Fixture {
    home: tempfile::TempDir,
    origin: String,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    done: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
    pending: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}
impl Fixture {
    fn new(fault: &'static str) -> Self {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("_site/_emails")).unwrap();
        std::fs::create_dir_all(home.path().join("_site/assets")).unwrap();
        std::fs::write(home.path().join("_site/index.html"), "public").unwrap();
        std::fs::write(home.path().join("_site/_emails/receipt.html"), "private").unwrap();
        std::fs::write(home.path().join("_site/assets/file.bin"), "asset").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = if fault == "hostname" {
            format!("http://localhost:{}", listener.local_addr().unwrap().port())
        } else {
            format!("http://{}", listener.local_addr().unwrap())
        };
        let done = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (pending_tx, pending) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let stopped = done.clone();
        let requests = calls.clone();
        let url = origin.clone();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(40);
            let mut view = Value::Null;
            let mut finalized = false;
            let mut polls = 0;
            while !stopped.load(Ordering::SeqCst) && Instant::now() < deadline {
                let (socket, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(socket);
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut headers = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse::<usize>().unwrap();
                    }
                    headers.push_str(&line.to_ascii_lowercase());
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                let expected_token = match fault {
                    "environment" => "environment-token",
                    "alternate" | "integrated" => "alternate-token",
                    _ => "test-token",
                };
                assert!(headers.contains(&format!("authorization: bearer {expected_token}\r\n")));
                assert!(headers.contains("x-website-protocol-version: 1\r\n"));
                assert!(!headers.contains("x-takeoff-service"));
                assert!(!bytes.windows(expected_token.len()).any(|s| s == expected_token.as_bytes()));
                let payload = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let route = first
                    .split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ");
                requests
                    .lock()
                    .unwrap()
                    .push((route.clone(), payload.clone()));
                let mut code = 200;
                let response = if route == "GET /v1/websites/site" {
                    if fault == "metadata_unavailable" {
                        code = 503;
                        json!({"version":1,"error":{"code":"publication_unavailable","stage":"authorization","message":"Metadata unavailable","details":{}}})
                    } else {
                        json!({"id":1,"slug":"site","default_branch":"main","live_url":if fault == "unsafe_metadata" {"https://token@actual.example.test/"} else {"https://actual.example.test:8444/"},"branches":[]})
                    }
                } else if fault == "branch_unavailable" && route.ends_with("/uploads") {
                    code = 409;
                    json!({"version":1,"error":{"code":"branch_unavailable","stage":"authorization","message":"Branch unavailable","details":{"reason":"unknown_branch"}}})
                } else if fault == "revoked" && route.ends_with("/finalize") {
                    code = 401;
                    json!({"version":1,"error":{"code":"invalid_token","stage":"authorization","message":"Token revoked","details":{}}})
                } else if route == "POST /v1/websites/site/uploads" {
                    let mut request: UploadRequest = strict_json(&bytes).unwrap();
                    assert_eq!(
                        request
                            .files
                            .iter()
                            .filter(|f| f.role == deploy_core::boundary::FileRole::Private)
                            .count(),
                        1
                    );
                    let inventory = prepare_inventory(
                        "site",
                        UPLOAD,
                        &mut request,
                        &StoragePolicy {
                            environment: "test".into(),
                            cdn_base_url: format!("{url}/provider-tripwire/"),
                            bucket_key_prefix: Some("site/test/assets-rev/".into()),
                        },
                    )
                    .unwrap();
                    if fault == "integrated" {
                        assert_eq!(inventory.cdn_blobs.len(), 1);
                        let asset = &inventory.cdn_blobs[0];
                        assert_eq!(asset.path, "static/revised/file.1234.bin");
                        assert_eq!(asset.key, "site/test/assets-rev/file.1234.bin");
                        assert_eq!(asset.url, format!("{url}/provider-tripwire/file.1234.bin"));
                    }
                    view = json!({"version":1,"upload_id":UPLOAD,"operation_id":OP,"inventory_id":inventory_digest(&inventory),"manifest_id":manifest_digest(&inventory.manifest),"website_id":1,"branch":"main","expected_generation":0,"state":"uploading","expires_at":"2099-01-01T00:00:00Z","reserved_bytes":100,"received":[],"missing_files":request.files,"inventory":inventory,"provider":[{"state":"pending"}],"publication":null});
                    code = 201;
                    if fault == "unsupported_response" { view["version"] = json!(2); }
                    if fault == "mixed_response" { view["target"] = json!("live"); }
                    view.clone()
                } else if route.ends_with("/plan")
                    && route.starts_with("POST /v1/websites/site/uploads/")
                {
                    if fault == "bad_inventory" {
                        view["inventory_id"] = json!("f".repeat(64));
                    }
                    if fault == "bad_manifest_id" {
                        view["manifest_id"] = json!("f".repeat(64));
                    }
                    if fault == "reused" {
                        view["provider"][0] = json!({"state":"verified"});
                    }
                    view.clone()
                } else if route.starts_with("PUT /v1/websites/site/uploads/") {
                    assert!(!bytes.is_empty());
                    if route.contains("/assets/") {
                        let blob = &view["inventory"]["cdn_blobs"][0];
                        let entry = blob["entry_id"].as_str().unwrap();
                        let base = format!("PUT /v1/websites/site/uploads/{UPLOAD}/assets/{entry}");
                        let size = blob["size"].as_u64().unwrap();
                        if size <= deploy_core::transfer::PART_BYTES {
                            assert_eq!(route, format!("{base}/single"));
                            assert_eq!(bytes.len() as u64, size);
                        } else {
                            let number: u64 = route.strip_prefix(&format!("{base}/parts/")).unwrap().parse().unwrap();
                            assert_eq!(bytes.len() as u64, (size - (number - 1) * deploy_core::transfer::PART_BYTES).min(deploy_core::transfer::PART_BYTES));
                        }
                    }
                    code = if fault == "write_rejected" { 422 } else { 204 };
                    Value::Null
                } else if route.ends_with("/complete") {
                    let entry = view["inventory"]["cdn_blobs"][0]["entry_id"].as_str().unwrap();
                    assert_eq!(route, format!("POST /v1/websites/site/uploads/{UPLOAD}/assets/{entry}/complete"));
                    code = 204;
                    Value::Null
                } else if route.ends_with("/finalize")
                    || route == format!("GET /v1/websites/site/uploads/{UPLOAD}")
                {
                    if route.ends_with("/finalize") {
                        finalized = true;
                        if fault == "lost" {
                            continue;
                        }
                    }
                    assert!(finalized);
                    if route.starts_with("GET ") {
                        polls += 1;
                    }
                    let result = if fault == "failed" {
                        "failed"
                    } else if fault == "unknown" {
                        "unknown"
                    } else if (fault == "pending" && route.ends_with("/finalize"))
                        || (fault == "timings" && polls < 2)
                    {
                        "pending"
                    } else {
                        "succeeded"
                    };
                    if fault == "pending" && route.starts_with("GET ") {
                        pending_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    }
                    view["state"] = json!("completed");
                    let mut p = json!({"version":1,"operation_id":OP,"deploy_id":UPLOAD,"website_id":1,"branch":"main","manifest_id":view["manifest_id"],"expected_generation":0,"state":if result == "succeeded" {"committed"} else if result == "failed" {"rejected"} else {"prepared"},"result":result,"release_id":if result == "succeeded" {json!(7)} else {Value::Null},"generation":if result == "succeeded" {json!(1)} else {Value::Null},"manifest":view["inventory"]["manifest"],"error":if result == "failed" {json!({"code":"private_input_invalid","stage":"parse","message":"Private input could not be parsed","details":{"path":"_emails/receipt.html","reason":"invalid_template"}})} else {Value::Null},"attempt":1,"original_evidence":null});
                    if fault == "wrong_manifest" {
                        p["manifest"]["private_files"] = json!([]);
                    }
                    if fault == "wrong_operation" {
                        p["operation_id"] = json!(UPLOAD);
                    }
                    if fault == "premature_publication" {
                        view["state"] = json!("finalizing");
                    }
                    view["publication"] = p;
                    view.clone()
                } else if route == "POST /v1/websites/site/plan" {
                    json!({"version":1,"added":["index.html"],"changed":[],"removed":[],"missing_bytes":6})
                } else if route == "GET /api/v1/sites/site/releases?branch=main" {
                    json!({"version":1,"site":"site","branch":"main","release_id":null,"generation":0,"inspection":{"state":"ready","edge_state":"unverified","edge_release_id":null,"pointer_release_id":null,"recorded_release_id":null,"generation":0,"unresolved_activations":[]},"releases":[]})
                } else if route == "POST /api/v1/sites/site/rollbacks"
                    || route == format!("GET /api/v1/sites/site/rollbacks/{OP}")
                {
                    json!({"version":1,"operation_id":OP,"branch":"main","release_id":3,"expected_generation":4,"generation":5,"state":"committed","original_evidence":null})
                } else {
                    panic!("unexpected route {route}");
                };
                let data = if code == 204 {
                    vec![]
                } else {
                    serde_json::to_vec(&response).unwrap()
                };
                let mut socket = reader.into_inner();
                let timing_header = if fault == "timings" {
                    if route == "GET /v1/websites/site" {
                        "Server-Timing: auth;dur=1.2, total;dur=1.4\r\n"
                    } else if route == "POST /v1/websites/site/uploads" {
                        "Server-Timing: auth;dur=2.1, storage;dur=3.4, total;dur=5.6\r\n"
                    } else if route.ends_with("/plan") {
                        "Server-Timing: auth;dur=1.9, storage;dur=0.8, provider;dur=4.5, total;dur=7.2\r\n"
                    } else if route.ends_with("/finalize") {
                        "Server-Timing: auth;dur=2.0, seal;dur=3.0, dash_publish;dur=150.0, dash_caddy_validate;dur=123.4, total;dur=156.0\r\n"
                    } else if route.starts_with("PUT ") && route.contains("/files/") {
                        "Server-Timing: storage;dur=4.0, total;dur=5.0\r\n"
                    } else if route.starts_with("PUT ") && route.contains("/assets/") {
                        "Server-Timing: provider;dur=6.0, total;dur=7.0\r\n"
                    } else if route.starts_with("GET ") && polls == 1 {
                        "Server-Timing: auth;dur=8.0, total;dur=9.0, ignored;desc=\"/private/path\"\r\n"
                    } else if route.starts_with("GET ") && polls == 2 {
                        "Server-Timing: auth;dur=10.0, total;dur=11.0\r\n"
                    } else {
                        ""
                    }
                } else {
                    ""
                };
                write!(socket, "HTTP/1.1 {code} response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nRetry-After: 0\r\n{timing_header}\r\n", data.len()).unwrap();
                socket.write_all(&data).unwrap();
            }
        });
        Self {
            home,
            origin,
            calls,
            done,
            server: Some(server),
            pending,
            release,
        }
    }
    fn command(&self) -> Command {
        self.command_for(None)
    }
    fn project_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_takeoff"));
        command
            .current_dir(self.home.path())
            .env_clear()
            .env("HOME", self.home.path())
            .env("TAKEOFF_API_TOKEN", "test-token")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("PATH", std::env::var_os("PATH").unwrap());
        command
    }
    fn command_for(&self, operation: Option<&str>) -> Command {
        let mut command = self.project_command();
        if let Some(operation) = operation {
            command.arg(operation);
        }
        command.args(["--site", "site", "--url", &self.origin, "--branch", "main"]);
        if matches!(operation, None | Some("push")) {
            command.args(["--concurrency", "1"]);
        }
        command
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            if !thread::panicking() {
                server.join().unwrap();
            }
        }
    }
}
#[test]
fn real_cli_requires_committed_publication_and_never_calls_provider_urls() {
    for fault in [
        "success",
        "reused",
        "lost",
        "environment",
        "failed",
        "unknown",
        "revoked",
        "branch_unavailable",
        "bad_inventory",
        "unsupported_response",
        "mixed_response",
        "bad_manifest_id",
        "premature_publication",
        "write_rejected",
        "wrong_manifest",
        "wrong_operation",
    ] {
        let fixture = Fixture::new(fault);
        let mut command = fixture.command();
        if fault == "environment" {
            command.env("TAKEOFF_API_TOKEN", "environment-token");
        }
        let output = command.output().unwrap();
        assert_eq!(
            output.status.success(),
            matches!(fault, "success" | "lost" | "environment" | "reused"),
            "{fault}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        if fault == "branch_unavailable" { assert!(stderr.contains("branch_unavailable") && stderr.contains("unknown_branch")); }
        let stdout = String::from_utf8_lossy(&output.stdout);
        if fault == "revoked" { assert!(stderr.contains("invalid_token")); assert!(!fixture.calls.lock().unwrap().iter().any(|(r,_)| r.contains(&format!("/uploads/{UPLOAD}")) && r.starts_with("GET "))); }
        assert!(!stderr.contains("test-token") && !stdout.contains("test-token"));
        assert!(!stderr.contains("environment-token") && !stdout.contains("environment-token"));
        if output.status.success() {
            for expected in ["site: site", "branch: main", "release: 7", "https://actual.example.test:8444/"] {
                assert!(stdout.contains(expected), "{stdout}");
            }
            let counts = if fault == "reused" { "CDN uploaded: 0; reused: 1" } else { "CDN uploaded: 1; reused: 0" };
            assert!(stdout.contains(counts), "{stdout}");
            assert!(!stderr.contains("recover") && !stderr.contains("inspect"));
        } else {
            assert!(!stdout.contains("published") && !stdout.contains("actual.example.test"));
        }
        if fault == "failed" {
            for field in ["private_input_invalid", "parse", "invalid_template", OP] {
                assert!(stderr.contains(field));
            }
        }
        if fault == "unknown" {
            assert!(
                stderr.contains("unknown") && stderr.contains(OP) && stderr.contains("recover")
            );
        }
        let calls = fixture.calls.lock().unwrap();
        assert!(calls.iter().all(|(r, _)| r.contains("/v1/")));
        assert_eq!(
            calls
                .iter()
                .filter(|(r, _)| r.ends_with("/uploads"))
                .count(),
            1
        );
        assert!(calls.iter().all(|(r, _)| !r.contains("provider-tripwire")));
        if matches!(
            fault,
            "bad_inventory" | "bad_manifest_id" | "write_rejected"
        ) {
            assert!(!calls.iter().any(|(r, _)| r.ends_with("/finalize")));
        }
    }
}
#[test]
fn pending_cli_does_not_exit_before_publication_succeeds() {
    let fixture = Fixture::new("pending");
    let mut child = fixture
        .command()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    fixture
        .pending
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    assert!(child.try_wait().unwrap().is_none());
    fixture.release.send(()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn dry_run_uses_authenticated_daemon_and_has_no_upload_side_effects() {
    for (fault, checksum) in [("success", false), ("hostname", true)] {
        let fixture = Fixture::new(fault);
        let mut command = fixture.command();
        command.arg("--dry-run");
        if checksum {
            command.arg("--checksum");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = fixture.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "POST /v1/websites/site/plan");
        let request = &calls[0].1;
        assert_eq!(request["checksum"], checksum);
        assert_eq!(request["cdn_blobs"][0].get("sha256").is_some(), checksum);
        assert!(request["cdn_blobs"][0].get("parts_sha256").is_none());
        assert!(request["files"].as_array().unwrap().iter().all(|file| file["sha256"].is_string()));
    }
}

#[test]
fn real_cli_routes_multipart_by_entry_id_in_both_checksum_modes() {
    for checksum in [false, true] {
        let fixture = Fixture::new("success");
        let path = fixture.home.path().join("_site/assets/file.bin");
        std::fs::OpenOptions::new().write(true).open(path).unwrap()
            .set_len(deploy_core::transfer::PART_BYTES + 1).unwrap();
        let mut command = fixture.command_for(Some("push"));
        if checksum {
            command.arg("--checksum");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let calls = fixture.calls.lock().unwrap();
        let request = &calls.iter().find(|(route, _)| route == "POST /v1/websites/site/uploads").unwrap().1;
        assert_eq!(request["checksum"], checksum);
        assert_eq!(request["cdn_blobs"][0].get("sha256").is_some(), checksum);
        assert_eq!(request["cdn_blobs"][0].get("parts_sha256").is_some(), checksum);
        for suffix in ["/parts/1", "/parts/2", "/complete"] {
            assert!(calls.iter().any(|(route, _)| route.contains("/assets/") && route.ends_with(suffix)));
        }
    }
}
#[test]
fn token_deployment_with_a_configured_branch_needs_no_external_programs() {
    let fixture = Fixture::new("success");
    let home = fixture.home.path();
    std::fs::write(
        home.join("project.toml"),
        format!(
            "[takeoff.default]\nurl = '{}'\nsite = 'site'\nbranch = 'main'\n",
            fixture.origin
        ),
    )
    .unwrap();
    for args in [&["push", "--dry-run"][..], &["push"], &["releases"]] {
        let out = fixture.project_command().env("PATH", home).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {}", String::from_utf8_lossy(&out.stderr));
    }
    let calls = fixture.calls.lock().unwrap();
    assert!(calls.iter().any(|(route, _)| route.ends_with("/finalize")));
}

#[test]
fn legacy_dash_settings_cannot_supply_a_token_or_override_the_default_url() {
    let fixture = Fixture::new("success");
    let dir = fixture.home.path().join(".config/dash");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("credentials.toml");
    std::fs::write(
        &file,
        format!("api_endpoint = {}/api/v1\napi_key = test-token\n", fixture.origin),
    )
    .unwrap();
    let mut cmd = fixture.command_for(Some("releases"));
    cmd.env_remove("TAKEOFF_API_TOKEN")
        .env("PATH", fixture.home.path());
    for old_env in [None, Some("test-token")] {
        if let Some(token) = old_env {
            cmd.env("DASH_API_TOKEN", token);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("TAKEOFF_API_TOKEN"));
        assert!(fixture.calls.lock().unwrap().is_empty());
    }
    // A broken file must not interfere with endpoint resolution either.
    std::fs::write(file, "invalid legacy credentials").unwrap();
    let out = fixture.project_command()
        .env_remove("TAKEOFF_API_TOKEN")
        .env("PATH", fixture.home.path())
        .args(["releases", "--site", "site", "--branch", "main"])
        .output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("TAKEOFF_API_TOKEN"));
}

#[test]
fn missing_credentials_and_v0_are_rejected_before_network() {
    for mode in ["missing", "empty", "v0", "invalid"] {
        let mut fixture = Fixture::new("success");
        if mode == "v0" {
            fixture.origin.push_str("/v0");
        }
        if mode == "invalid" {
            fixture.origin = "http://remote.invalid".into();
        }
        let mut command = fixture.command();
        if mode == "missing" {
            command.env_remove("TAKEOFF_API_TOKEN").env("PATH", fixture.home.path());
        } else {
            command.env("TAKEOFF_API_TOKEN", if mode == "empty" { "" } else { "token" });
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(fixture.calls.lock().unwrap().is_empty());
    }
}

#[test]
fn integrated_project_real_cli_uses_prepared_directory_and_authorized_policy() {
    let fixture = Fixture::new("integrated");
    let prepared = fixture.home.path().join("_site-dev");
    std::fs::create_dir_all(prepared.join("static/revised")).unwrap();
    std::fs::create_dir_all(prepared.join("_emails")).unwrap();
    std::fs::write(prepared.join("index.html"), "prepared dev").unwrap();
    std::fs::write(prepared.join("_emails/receipt.html"), "private dev").unwrap();
    std::fs::write(prepared.join("static/revised/file.1234.bin"), "dev asset").unwrap();
    std::fs::write(
        fixture.home.path().join("project.toml"),
        format!(r#"
[notifuse]
api_key_env = "UNRELATED_TOKEN"
[cdnware]
src = "./static/input"
dest = "./static/revised/"
external_hosts = []
google_fonts = false
[takeoff.default]
url = "https://production.invalid"
site = "production"
branch = "production"
directory = "./_site"
api_key_env = "PRODUCTION_TOKEN"
cdn_base_url = "https://cdn.production.invalid/production/prod/assets-rev/"
[takeoff.dev]
url = "{}"
site = "site"
branch = "main"
directory = "./_site-dev"
api_key_env = "DEVELOPMENT_TOKEN"
cdn_base_url = "https://local-hint.invalid/unauthorized/public/"
bucket_key_prefix = "unauthorized/hint/"
"#, fixture.origin),
    ).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_takeoff"));
    command.current_dir(fixture.home.path())
        .env_clear()
        .env("HOME", fixture.home.path())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("TAKEOFF_API_TOKEN", "wrong-default-token")
        .args(["--target", "dev"]);
    // A selected token is still required, regardless of offline CDN hints.
    let missing = command.output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("DEVELOPMENT_TOKEN"));
    assert!(fixture.calls.lock().unwrap().is_empty());
    let output = command.env("DEVELOPMENT_TOKEN", "alternate-token").output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let calls = fixture.calls.lock().unwrap();
    let (_, request) = calls.iter().find(|(route, _)| route == "POST /v1/websites/site/uploads").unwrap();
    let request: UploadRequest = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(request.branch, "main");
    assert_eq!(request.cdn_blobs.len(), 1);
    assert_eq!(request.cdn_blobs[0].path, "static/revised/file.1234.bin");
    assert_eq!(request.cdn_blobs[0].size, 9);
    assert_eq!(request.files.iter().find(|file| file.path == "index.html").unwrap().size, 12);
    assert!(!request.files.iter().any(|file| file.path.starts_with("assets/")));
    assert!(calls.iter().any(|(route, _)| route.ends_with("/finalize")));
    assert!(calls.iter().all(|(route, payload)| {
        !route.contains("provider-tripwire")
            && !payload.to_string().contains("local-hint.invalid")
            && !payload.to_string().contains("unauthorized/hint/")
    }));
}

#[test]
fn project_environment_selects_auth_for_push_dry_run_and_releases() {
    for operation in ["push", "dry-run", "releases"] {
        for (target, configured) in [
            ("default", "dev"),
            ("dev", "dev"),
            ("default", "default"),
            ("dev", "default"),
        ] {
            let fixture = Fixture::new(if target == configured { "alternate" } else { "success" });
            std::fs::write(
                fixture.home.path().join("project.toml"),
                format!(
                    "[takeoff.{}]\n[takeoff.{configured}]\napi_key_env = \"TAKEOFF_DEV_TOKEN\"\n",
                    if configured == "dev" {
                        "default"
                    } else {
                        "dev"
                    }
                ),
            )
            .unwrap();
            let mut command = fixture.command_for(if operation == "dry-run" {
                Some("push")
            } else {
                Some(operation)
            });
            command
                .args(["--target", target])
                .env("TAKEOFF_DEV_TOKEN", "alternate-token");
            if operation == "dry-run" {
                command.arg("--dry-run");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{operation}/{target}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let calls = fixture.calls.lock().unwrap();
            assert!(!calls.is_empty());
            if operation == "releases" {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].0, "GET /api/v1/sites/site/releases?branch=main");
            } else if operation == "dry-run" {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].0, "POST /v1/websites/site/plan");
            } else {
                assert!(calls.iter().any(|(route, _)| route.ends_with("/finalize")));
            }
            for token in ["test-token", "environment-token", "alternate-token"] {
                assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
                assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
            }
        }
    }
}

#[test]
fn configured_token_is_required_without_global_fallback() {
    for operation in ["push", "dry-run", "releases"] {
        for target in ["default", "dev"] {
            for variable in ["TAKEOFF_DEV_TOKEN", "TAKEOFF_API_TOKEN"] {
                for value in [None, Some(""), Some("invalid\ntoken")] {
                    let fixture = Fixture::new("success");
                    std::fs::write(
                        fixture.home.path().join("project.toml"),
                        format!(
                            "[takeoff.default]\napi_key_env = \"{variable}\"\n\
                             [takeoff.dev]\napi_key_env = \"{variable}\"\n"
                        ),
                    )
                    .unwrap();
                    let mut command = fixture.command_for(if operation == "dry-run" {
                        Some("push")
                    } else {
                        Some(operation)
                    });
                    command.args(["--target", target]);
                    if variable != "TAKEOFF_API_TOKEN" {
                        command.env("TAKEOFF_API_TOKEN", "environment-token");
                    }
                    command.env_remove(variable);
                    if let Some(value) = value {
                        command.env(variable, value);
                    }
                    if operation == "dry-run" {
                        command.arg("--dry-run");
                    }
                    let output = command.output().unwrap();
                    assert!(
                        !output.status.success(),
                        "{operation}/{target}/{variable}/{value:?}"
                    );
                    assert!(fixture.calls.lock().unwrap().is_empty());
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    assert!(stderr.contains(variable));
                    for token in ["test-token", "environment-token", "invalid\ntoken"] {
                        assert!(!stderr.contains(token));
                        assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
                    }
                }
            }
        }
    }
}

#[test]
fn metadata_failure_precedes_every_publication_mutation() {
    for fault in ["metadata_unavailable", "unsafe_metadata"] {
        let fixture = Fixture::new(fault);
        let output = fixture.command().output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let calls = fixture.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "GET /v1/websites/site");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("token@"));
    }
}

#[test]
fn timings_flag_prints_breakdown_to_stderr_without_changing_stdout() {
    let baseline_fixture = Fixture::new("timings");
    let baseline = baseline_fixture.command().output().unwrap();
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    assert!(
        baseline.stderr.is_empty(),
        "default push must not emit timings to stderr: {}",
        String::from_utf8_lossy(&baseline.stderr)
    );

    let timed_fixture = Fixture::new("timings");
    let mut command = timed_fixture.command();
    command.arg("--timings");
    let timed = command.output().unwrap();
    assert!(
        timed.status.success(),
        "{}",
        String::from_utf8_lossy(&timed.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&timed.stdout),
        String::from_utf8_lossy(&baseline.stdout),
        "stdout must remain identical with --timings"
    );
    let stderr = String::from_utf8_lossy(&timed.stderr);
    for expected in [
        "timings (ms):",
        "scan:",
        "website:",
        "[server-timing: auth;dur=1.2, total;dur=1.4]",
        "create:",
        "[server-timing: auth;dur=2.1, storage;dur=3.4, total;dur=5.6]",
        "plan:",
        "[server-timing: auth;dur=1.9, storage;dur=0.8, provider;dur=4.5, total;dur=7.2]",
        "upload_files:",
        "upload_cdn:",
        "CDN PUT response [server-timing: provider;dur=6.0, total;dur=7.0]",
        "finalize:",
        "(polls=2, sleep=",
        "poll response [server-timing: auth;dur=8.0, total;dur=9.0]",
        "poll response [server-timing: auth;dur=10.0, total;dur=11.0]",
        "[server-timing: auth;dur=2.0, seal;dur=3.0, dash_publish;dur=150.0, dash_caddy_validate;dur=123.4, total;dur=156.0]",
        "total:",
    ] {
        assert!(stderr.contains(expected), "missing {expected:?} in stderr:\n{stderr}");
    }
    assert!(!stderr.contains("test-token"));
    assert_eq!(
        stderr
            .matches("file PUT response [server-timing: storage;dur=4.0, total;dur=5.0]")
            .count(),
        2
    );
    assert!(!stderr.contains("/private/path"));
    assert!(!stderr.contains(timed_fixture.home.path().to_str().unwrap()));
}

#[test]
fn dash_operations_use_api_v1_sites_paths_and_reject_api_v2_base() {
    let fixture = Fixture::new("success");
    let mut rollback = fixture.command_for(Some("rollback"));
    rollback.args([
        "--release",
        "3",
        "--expected-generation",
        "4",
        "--operation-id",
        OP,
    ]);
    let output = rollback.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut status = fixture.command_for(Some("status"));
    status.args(["--operation", OP]);
    let output = status.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    std::fs::write(
        fixture.home.path().join("project.toml"),
        format!(r#"[takeoff]
default = "{}/site"
"#, fixture.origin),
    ).unwrap();
    let output = fixture.project_command()
        .args(["releases", "--branch", "main"])
        .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut releases_v1 = fixture.project_command();
    releases_v1
        .args([
            "releases",
            "--site",
            "site",
            "--url",
            &format!("{}/api/v1", fixture.origin),
            "--branch",
            "main",
        ]);
    let output = releases_v1.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let routes: Vec<String> = fixture
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(route, _)| route.clone())
        .collect();
    assert!(routes.contains(&"POST /api/v1/sites/site/rollbacks".to_owned()), "{routes:?}");
    assert!(
        routes.contains(&format!("GET /api/v1/sites/site/rollbacks/{OP}")),
        "{routes:?}"
    );
    assert_eq!(
        routes
            .iter()
            .filter(|r| *r == "GET /api/v1/sites/site/releases?branch=main")
            .count(),
        4,
        "{routes:?}"
    );

    let calls_before = fixture.calls.lock().unwrap().len();
    let mut rejected = fixture.project_command();
    rejected
        .args([
            "releases",
            "--site",
            "site",
            "--url",
            &format!("{}/api/v2", fixture.origin),
            "--branch",
            "main",
        ]);
    let output = rejected.output().unwrap();
    assert!(!output.status.success());
    assert_eq!(fixture.calls.lock().unwrap().len(), calls_before);
}

#[test]
fn credential_helper_rejects_paths_arguments_and_conflicting_settings() {
    let fixture = Fixture::new("success");
    for setting in [
        "credential_helper = ''",
        "credential_helper = 3",
        "credential_helper = 'r2ware'",
        "credential_helper = 'git-credential-'",
        "credential_helper = './git-credential-secret'",
        "credential_helper = '/tmp/git-credential-secret'",
        r"credential_helper = 'git-credential-secret\other'",
        "credential_helper = 'git-credential-secret --arg'",
        "credential_helper = 'git-credential-secret; touch secret'",
        "credential_helper = 'git-credential-r2ware'\napi_key_env = 'OTHER_TOKEN'",
    ] {
        std::fs::write(
            fixture.home.path().join("project.toml"),
            format!("[takeoff.default]\n{setting}\n"),
        )
        .unwrap();
        let output = fixture
            .command_for(Some("releases"))
            .env("PATH", fixture.home.path())
            .env("OTHER_TOKEN", "test-token")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{setting}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("project.toml") || error.contains("credential_helper"),
            "{error}"
        );
        assert!(
            !error.contains("secret") && !error.contains("test-token"),
            "{error}"
        );
    }
    assert!(fixture.calls.lock().unwrap().is_empty());
}

#[test]
fn missing_project_helper_does_not_fall_back_to_global_token() {
    let fixture = Fixture::new("success");
    std::fs::write(
        fixture.home.path().join("project.toml"),
        "[takeoff.default]\ncredential_helper = 'git-credential-unavailable'\n",
    )
    .unwrap();
    for operation in ["push", "releases"] {
        let out = fixture
            .command_for(Some(operation))
            .env("PATH", fixture.home.path())
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("helper"));
    }
    assert!(fixture.calls.lock().unwrap().is_empty());
}

#[cfg(unix)]
mod git_credential_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn configure_helper(fixture: &Fixture) {
        std::fs::write(
            fixture.home.path().join("project.toml"),
            "[takeoff.default]\ncredential_helper = 'git-credential-r2ware'\n",
        )
        .unwrap();
    }

    fn write_mock_helper(dir: &std::path::Path, name: &str, script: &str) -> std::ffi::OsString {
        let helper = dir.join(format!("git-credential-{name}"));
        std::fs::write(&helper, script).unwrap();
        let mut perms = std::fs::metadata(&helper).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&helper, perms).unwrap();
        let mut path = std::ffi::OsString::from(dir.as_os_str());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        path
    }

    fn git(home: &std::path::Path, args: &[&str]) {
        let status = Command::new("git")
            .env_clear()
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("PATH", std::env::var_os("PATH").unwrap())
            .current_dir(home)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn installed_helpers_run_only_for_the_target_that_selects_them() {
        let fixture = Fixture::new("success");
        let home = fixture.home.path();
        let bin = tempfile::tempdir().unwrap();
        write_mock_helper(
            bin.path(),
            "r2ware",
            "#!/bin/sh\ntouch unexpected\nexit 1\n",
        );
        let path = write_mock_helper(
            bin.path(),
            "team-login",
            r#"#!/bin/sh
test -z "${TAKEOFF_API_TOKEN+x}" || exit 7
echo "$@" >> calls
if [ "$1" = get ]; then
    cat >/dev/null
    printf 'password=test-token\n\n'
fi
"#,
        );
        std::fs::write(
            home.join("project.toml"),
            format!(
                r#"[takeoff]
default = "{0}/site"
dev = {{ url = "{0}", site = "site", credential_helper = "git-credential-team-login" }}
"#,
                fixture.origin
            ),
        )
        .unwrap();
        let mut default = fixture.project_command();
        default
            .env("PATH", &path)
            .env_remove("TAKEOFF_API_TOKEN")
            .args(["releases", "--branch", "main"]);
        assert!(!default.output().unwrap().status.success());
        assert!(!home.join("calls").exists());
        assert!(!home.join("unexpected").exists());
        assert!(fixture.calls.lock().unwrap().is_empty());

        for args in [
            &["releases", "--target", "dev"][..],
            &["push", "dev", "--dry-run"][..],
        ] {
            let out = fixture
                .project_command()
                .env("PATH", &path)
                .env("TAKEOFF_API_TOKEN", "wrong-global-token")
                .args(args)
                .args(["--branch", "main"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                std::fs::read_to_string(home.join("calls")).unwrap(),
                format!("whoami --json {}\nget\n", fixture.origin)
            );
            std::fs::remove_file(home.join("calls")).unwrap();
        }
        assert!(!home.join("unexpected").exists());
        assert_eq!(fixture.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn one_time_publication_requires_the_matching_live_origin_and_existing_git_session() {
        let fixture = Fixture::new("success");
        let home = fixture.home.path();
        let intent = "32317240-4c86-4a90-beb2-b2d5edf55617";
        let path = write_mock_helper(home, "r2ware", r#"#!/bin/sh
test -z "$R2WARE_PUBLISH_INTENT" || exit 7
echo "$@" >> calls
exit 1
"#);
        git(home, &["init", "-q"]);
        git(home, &["remote", "add", "origin", "https://dash.test/git/site.git"]);
        let invoke = |site: &str, url: &str| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_takeoff"));
            cmd.current_dir(home).env_clear().env("HOME", home).env("PATH", &path)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("R2WARE_PUBLISH_INTENT", intent)
                .env("PFLY_BRANCH", "main").env("PFLY_ENVIRONMENT", "live")
                .env("PFLY_REVISION", "a".repeat(40))
                .env("PFLY_TARGET_URL", "https://live.example.org")
                .args(["cdn-url", "--site", site, "--branch", "main", "--url", url]);
            cmd
        };
        let rejected = |cmd: &mut Command, expected: &str| {
            let result = cmd.output().unwrap();
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(!result.status.success() && result.stdout.is_empty());
            assert!(stderr.contains(expected), "{stderr}");
            for secret in [intent, "api-token"] {
                assert!(!stderr.contains(secret));
            }
        };
        let valid = || invoke("site", "https://dash.test");
        rejected(&mut valid(), "credential_helper");
        assert!(!home.join("calls").exists());
        configure_helper(&fixture);
        rejected(&mut invoke("site", "https://other.test"), "same HTTPS Dash");
        rejected(&mut invoke("other", "https://dash.test"), "same HTTPS Dash");
        rejected(valid().env_remove("PFLY_TARGET_URL"), "original live");
        rejected(valid().env("R2WARE_PUBLISH_INTENT", "malformed"), "original live");
        rejected(valid().env("TAKEOFF_API_TOKEN", "api-token"), "approved Git session");
        rejected(valid().args(["--api-key-env", "MY_TOKEN"]), "approved Git session");
        assert!(!home.join("calls").exists());
        rejected(valid().env("DASH_API_TOKEN", "legacy-token"), "Git session unavailable");
        assert_eq!(std::fs::read_to_string(home.join("calls")).unwrap(), "whoami --json https://dash.test\n");
    }

    #[test]
    fn explicit_api_key_env_never_falls_back_to_git_credential_r2ware() {
        let fixture = Fixture::new("success");
        let bin_dir = tempfile::tempdir().unwrap();
        let log_file = bin_dir.path().join("invocations.log");
        configure_helper(&fixture);
        let path = write_mock_helper(
            bin_dir.path(),
            "r2ware",
            &format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nprintf 'password=test-token\\n\\n'\n",
                log_file.display()
            ),
        );
        let mut cmd = fixture.command();
        cmd.env("PATH", &path)
            .args(["--api-key-env", "REQUIRED_CUSTOM_TOKEN"]);
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("REQUIRED_CUSTOM_TOKEN"));
        assert!(!log_file.exists(), "helper must never be invoked when api_key_env is set");
        assert!(fixture.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn explicit_cli_token_overrides_project_helper_and_global_token() {
        let fixture = Fixture::new("alternate");
        let bin_dir = tempfile::tempdir().unwrap();
        configure_helper(&fixture);
        let path = write_mock_helper(
            bin_dir.path(),
            "r2ware",
            "#!/bin/sh\ntouch unexpected\nexit 1\n",
        );
        for operation in ["releases", "push"] {
            let output = fixture
                .command_for(Some(operation))
                .env("PATH", &path)
                .args(["--api-key-env", "OTHER_TOKEN"])
                .env("OTHER_TOKEN", "alternate-token")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(!fixture.home.path().join("unexpected").exists());
    }

    #[test]
    fn helper_succeeds_when_global_token_is_absent() {
        let fixture = Fixture::new("success");
        let bin_dir = tempfile::tempdir().unwrap();
        let log_file = bin_dir.path().join("invocations.log");
        let stdin_file = bin_dir.path().join("stdin.txt");
        configure_helper(&fixture);
        let path = write_mock_helper(
            bin_dir.path(),
            "r2ware",
            &format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nif [ \"$1\" = \"whoami\" ]; then\n  printf '{{\"authenticated\":true}}\\n'\n  exit 0\nfi\ncat > '{}'\nprintf 'protocol=http\\nhost=localhost\\nusername=test\\npassword=test-token\\n\\n'\n",
                log_file.display(),
                stdin_file.display(),
            ),
        );

        // ReadOnly command (`releases`) runs `whoami --json <origin>` then `get`
        let mut releases_cmd = fixture.command_for(Some("releases"));
        releases_cmd.env("PATH", &path).env_remove("TAKEOFF_API_TOKEN");
        let output = releases_cmd.output().unwrap();
        assert!(
            output.status.success(),
            "releases helper failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let log = std::fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "expected whoami then get: {lines:?}");
        assert_eq!(lines[0], format!("whoami --json {}", fixture.origin));
        assert_eq!(lines[1], "get");
        let stdin_seen = std::fs::read_to_string(&stdin_file).unwrap();
        let expected_host = fixture.origin.strip_prefix("http://").unwrap();
        assert_eq!(stdin_seen, format!("protocol=http\nhost={expected_host}\n\n"));

        // Interactive command (`push`) invokes `get` directly without `whoami`
        std::fs::remove_file(&log_file).unwrap();
        let mut push_cmd = fixture.command();
        push_cmd.env("PATH", &path).env_remove("TAKEOFF_API_TOKEN");
        let output = push_cmd.output().unwrap();
        assert!(
            output.status.success(),
            "push helper failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let log = std::fs::read_to_string(&log_file).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), vec!["get"]);
    }

    #[test]
    fn readonly_mode_skips_get_when_whoami_exits_nonzero() {
        let fixture = Fixture::new("success");
        let bin_dir = tempfile::tempdir().unwrap();
        let log_file = bin_dir.path().join("invocations.log");
        configure_helper(&fixture);
        let path = write_mock_helper(
            bin_dir.path(),
            "r2ware",
            &format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nif [ \"$1\" = \"whoami\" ]; then\n  exit 1\nfi\nprintf 'password=test-token\\n\\n'\n",
                log_file.display()
            ),
        );
        let mut cmd = fixture.command_for(Some("releases"));
        cmd.env("PATH", &path);
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(fixture.calls.lock().unwrap().is_empty());
        let log = std::fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines, vec![format!("whoami --json {}", fixture.origin)]);
    }

    #[test]
    fn invalid_helper_token_never_leaks_secret_in_error_messages() {
        let fixture = Fixture::new("success");
        let bin_dir = tempfile::tempdir().unwrap();
        let secret = "super-secret-value with-space";
        configure_helper(&fixture);
        let path = write_mock_helper(
            bin_dir.path(),
            "r2ware",
            &format!("#!/bin/sh\nprintf 'password={secret}\\n\\n'\n"),
        );
        let mut cmd = fixture.command();
        cmd.env("PATH", &path).env_remove("TAKEOFF_API_TOKEN");
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("super-secret-value"), "secret leaked: {stderr}");
        assert!(stderr.contains("Git credential helper"), "{stderr}");
        assert!(fixture.calls.lock().unwrap().is_empty());
    }
}

fn run_project(fixture: &Fixture, args: &[&str]) {
    let output = fixture.project_command().args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn target_project() -> (Fixture, Fixture) {
    let default = Fixture::new("success");
    let dev = Fixture::new("success");
    let home = default.home.path();
    assert!(Command::new("git")
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .current_dir(home)
        .args(["init", "-q", "-b", "main"])
        .status()
        .unwrap()
        .success());
    std::fs::write(home.join("project.toml"), "[other]\nkeep = true\n").unwrap();
    for (name, server) in [("default", &default), ("dev", &dev)] {
        let destination = format!("{}/site", server.origin);
        run_project(&default, &["target", "add", name, &destination]);
    }
    (default, dev)
}

fn assert_plan(server: &Fixture, path: &str) {
    let calls = std::mem::take(&mut *server.calls.lock().unwrap());
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].0, "POST /v1/websites/site/plan");
    let request = &calls[0].1;
    assert_eq!(request["branch"], "main");
    assert!(request["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["path"] == path));
}

#[test]
fn positional_push_rejects_ambiguous_or_missing_names_before_connecting() {
    let (default, dev) = target_project();
    let source = default.home.path().join("dev");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("local.html"), "local").unwrap();
    for name in ["dev", "misspelled"] {
        let output = default
            .project_command()
            .args(["push", name, "--dry-run"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(name), "{stderr}");
        if name == "dev" {
            assert!(
                stderr.contains("--target dev") && stderr.contains("./dev"),
                "{stderr}"
            );
        }
    }
    assert!(default.calls.lock().unwrap().is_empty());
    assert!(dev.calls.lock().unwrap().is_empty());

    run_project(&default, &["push", "--target", "dev", "--dry-run"]);
    assert_plan(&dev, "index.html");
    run_project(&default, &["push", "./dev", "--dry-run"]);
    assert_plan(&default, "local.html");
}

#[test]
fn managed_targets_route_pushes_and_inspection_to_the_selected_origin() {
    let (default, dev) = target_project();
    let home = default.home.path();
    let project = home.join("project.toml");
    let initial = std::fs::read_to_string(&project).unwrap();
    for (args, server) in [
        (&["push"][..], &default),
        (&["push", "dev"][..], &dev),
        (&["push", "--target", "dev"][..], &dev),
    ] {
        run_project(&default, args);
        let calls = std::mem::take(&mut *server.calls.lock().unwrap());
        let (_, upload) = calls
            .iter()
            .find(|(route, _)| route == "POST /v1/websites/site/uploads")
            .expect("upload on selected origin");
        assert_eq!(upload["branch"], "main");
        assert!(upload["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "index.html"));
    }

    std::fs::create_dir(home.join("dist")).unwrap();
    std::fs::write(home.join("dist/alternate.html"), "override").unwrap();
    run_project(
        &default,
        &["push", "dev", "--directory", "dist", "--dry-run"],
    );
    assert_plan(&dev, "alternate.html");
    run_project(&default, &["releases", "--target", "dev"]);
    let calls = std::mem::take(&mut *dev.calls.lock().unwrap());
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "GET /api/v1/sites/site/releases?branch=main");
    assert_eq!(std::fs::read_to_string(&project).unwrap(), initial);

    run_project(&default, &["target", "rename", "dev", "staging"]);
    let staging = Fixture::new("success");
    let destination = format!("{}/site", staging.origin);
    run_project(&default, &["target", "set-url", "staging", &destination]);
    run_project(&default, &["push", "staging", "--dry-run"]);
    assert_plan(&staging, "index.html");
    run_project(&default, &["target", "remove", "staging"]);
    let output = default
        .project_command()
        .args(["push", "--target", "staging", "--dry-run"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    for server in [&default, &dev, &staging] {
        assert!(server.calls.lock().unwrap().is_empty());
    }
    let remaining = std::fs::read_to_string(project)
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    assert_eq!(remaining["other"]["keep"].as_bool(), Some(true));
    assert_eq!(remaining["takeoff"].as_table().unwrap().len(), 1);
    assert_eq!(
        remaining["takeoff"]["default"].as_str().unwrap(),
        format!("{}/site", default.origin)
    );
}
