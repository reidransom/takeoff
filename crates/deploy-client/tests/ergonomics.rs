use deploy_core::{
    boundary::{strict_json, StoragePolicy, UploadRequest},
    transfer::{inventory_digest, manifest_digest, prepare_inventory},
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const UPLOAD: &str = "00000000-0000-4000-8000-000000000011";
const OP: &str = "00000000-0000-4000-8000-000000000012";
const INTENT: &str = "00000000-0000-4000-8000-000000000013";

struct MockServer {
    origin: String,
    calls: Arc<Mutex<Vec<String>>>,
    done: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

struct ServerConfig {
    fail_push: bool,
    branches_status: u16,
    branches_payload: Value,
    prepare_branch: &'static str,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            fail_push: false,
            branches_status: 200,
            branches_payload: sample_branches_payload(),
            prepare_branch: "main",
        }
    }
}

fn ready_inspection(release_id: Option<u64>, generation: u64) -> Value {
    json!({
        "state": "ready",
        "edge_state": "unverified",
        "edge_release_id": null,
        "pointer_release_id": release_id,
        "recorded_release_id": release_id,
        "generation": generation,
        "unresolved_activations": []
    })
}

fn sample_branches_payload() -> Value {
    json!({
        "version": 1,
        "site": "expfly",
        "default_branch": "main",
        "branches": [
            {
                "name": "disabled-branch",
                "host": "expfly-disabled.r2ware.app",
                "url": "https://expfly-disabled.r2ware.app",
                "cdn_base_url": "https://cdn.r2ware.dev/expfly/disabled/assets-rev/",
                "enabled": false,
                "is_default": false,
                "release_id": null,
                "deployed_at": null,
                "generation": 0,
                "inspection": ready_inspection(None, 0)
            },
            {
                "name": "main",
                "host": "expfly.com",
                "url": "https://expfly.com",
                "cdn_base_url": "https://cdn.r2ware.dev/expfly/prod/assets-rev/",
                "enabled": true,
                "is_default": true,
                "release_id": 44,
                "deployed_at": "2026-12-09T18:10:00Z",
                "generation": 2,
                "inspection": ready_inspection(Some(44), 2)
            },
            {
                "name": "preview",
                "host": "expfly-preview.r2ware.app",
                "url": "https://expfly-preview.r2ware.app",
                "cdn_base_url": "https://cdn.r2ware.dev/expfly/preview/assets-rev/",
                "enabled": true,
                "is_default": false,
                "release_id": 45,
                "deployed_at": "2026-12-10T15:30:00Z",
                "generation": 3,
                "inspection": ready_inspection(Some(45), 3)
            },
            {
                "name": "staging",
                "host": "expfly-staging.r2ware.app",
                "url": "https://expfly-staging.r2ware.app",
                "cdn_base_url": null,
                "enabled": true,
                "is_default": false,
                "release_id": null,
                "deployed_at": null,
                "generation": 0,
                "inspection": ready_inspection(None, 0)
            }
        ]
    })
}

impl MockServer {
    fn start(config: ServerConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let stopped = done.clone();
        let recorded = calls.clone();
        let url = origin.clone();

        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut view = Value::Null;
            let mut active_branch = String::from("main");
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
                let mut length = 0usize;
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
                assert!(headers.contains("authorization: bearer test-token\r\n"));
                assert!(!headers.contains("x-r2ware-publish-intent"));
                assert!(!headers.contains(INTENT));
                assert!(!headers.contains("foreign-token"));
                assert!(
                    headers.contains("x-website-protocol-version: 1\r\n"),
                    "missing Revision 1 protocol header:\n{headers}"
                );
                let route = first
                    .split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ");
                recorded.lock().unwrap().push(route.clone());

                let mut code = 200u16;
                let response = if route == "GET /v1/websites/expfly" {
                    json!({
                        "id": 1,
                        "slug": "expfly",
                        "default_branch": "main",
                        "live_url": "https://expfly.com",
                        "branches": [
                            {"name": "preview", "url": "https://expfly-preview.r2ware.app"}
                        ]
                    })
                } else if route == "POST /v1/websites/expfly/uploads" {
                    if config.fail_push {
                        code = 409;
                        json!({
                            "version": 1,
                            "error": {
                                "code": "branch_unavailable",
                                "stage": "authorization",
                                "message": "Branch unavailable",
                                "details": {"reason": "locked"}
                            }
                        })
                    } else {
                        let mut request: UploadRequest = strict_json(&bytes).unwrap();
                        active_branch = request.branch.clone();
                        let inventory = prepare_inventory(
                            "expfly",
                            UPLOAD,
                            &mut request,
                            &StoragePolicy {
                                environment: "test".into(),
                                cdn_base_url: format!("{url}/cdn/"),
                                bucket_key_prefix: Some("expfly/test/assets-rev/".into()),
                            },
                        )
                        .unwrap();
                        let provider: Vec<Value> = inventory
                            .cdn_blobs
                            .iter()
                            .map(|_| json!({"state": "pending"}))
                            .collect();
                        view = json!({
                            "version": 1,
                            "upload_id": UPLOAD,
                            "operation_id": OP,
                            "inventory_id": inventory_digest(&inventory),
                            "manifest_id": manifest_digest(&inventory.manifest),
                            "website_id": 1,
                            "branch": active_branch,
                            "expected_generation": 0,
                            "state": "uploading",
                            "expires_at": "2099-01-01T00:00:00Z",
                            "reserved_bytes": 100,
                            "received": [],
                            "missing_files": request.files,
                            "inventory": inventory,
                            "provider": provider,
                            "publication": null
                        });
                        code = 201;
                        view.clone()
                    }
                } else if route == format!("POST /v1/websites/expfly/uploads/{UPLOAD}/plan") {
                    view.clone()
                } else if route.starts_with(&format!("PUT /v1/websites/expfly/uploads/{UPLOAD}/")) {
                    if route.contains("/files/") {
                        let missing = view["missing_files"].as_array_mut().unwrap();
                        let index = missing
                            .iter()
                            .position(|file| route.ends_with(file["path"].as_str().unwrap()))
                            .unwrap();
                        let file = missing.remove(index);
                        view["received"].as_array_mut().unwrap().push(file);
                    } else {
                        let blobs = view["inventory"]["cdn_blobs"].as_array().unwrap();
                        let index = blobs
                            .iter()
                            .position(|blob| {
                                route.ends_with(&format!(
                                    "/{}/single",
                                    blob["entry_id"].as_str().unwrap()
                                ))
                            })
                            .unwrap();
                        view["provider"][index] = json!({"state": "verified"});
                    }
                    code = 204;
                    Value::Null
                } else if route == format!("GET /v1/websites/expfly/uploads/{UPLOAD}") {
                    view.clone()
                } else if route == format!("POST /v1/websites/expfly/uploads/{UPLOAD}/finalize") {
                    view["state"] = json!("completed");
                    view["publication"] = json!({
                        "version": 1,
                        "operation_id": OP,
                        "upload_id": UPLOAD,
                        "website_id": 1,
                        "branch": active_branch,
                        "manifest_id": view["manifest_id"],
                        "expected_generation": 0,
                        "state": "committed",
                        "result": "succeeded",
                        "release_id": 45,
                        "generation": 1,
                        "manifest": view["inventory"]["manifest"],
                        "error": null,
                        "attempt": 1,
                        "original_evidence": null
                    });
                    view.clone()
                } else if route == PREPARE || route == LIST {
                    if route == PREPARE {
                        assert_eq!(
                            strict_json::<Value>(&bytes).unwrap(),
                            json!({"version": 1, "branch": config.prepare_branch})
                        );
                    }
                    code = config.branches_status;
                    config.branches_payload.clone()
                } else {
                    panic!("unexpected route {route}");
                };

                let body = if code == 204 {
                    Vec::new()
                } else {
                    serde_json::to_vec(&response).unwrap()
                };
                let mut socket = reader.into_inner();
                write!(
                    socket,
                    "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                socket.write_all(&body).unwrap();
            }
        });

        Self {
            origin,
            calls,
            done,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            if !thread::panicking() {
                handle.join().unwrap();
            }
        }
    }
}

fn prepare_site(dir: &Path) {
    std::fs::create_dir_all(dir.join("_site/assets")).unwrap();
    std::fs::write(dir.join("_site/index.html"), "<h1>Hello</h1>\n").unwrap();
    std::fs::write(dir.join("_site/assets/app.js"), "console.log('ok');\n").unwrap();
}

fn takeoff_cmd(cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_takeoff"));
    cmd.current_dir(cwd)
        .env_clear()
        .env("HOME", home)
        .env("PATH", home);
    cmd
}

#[test]
fn every_branch_specific_command_requires_a_branch_before_connecting() {
    let server = MockServer::start(ServerConfig::default());
    let work = tempfile::tempdir().unwrap();
    prepare_site(work.path());
    std::fs::write(
        work.path().join("project.toml"),
        format!("[takeoff]\ndefault = '{}/expfly'\n", server.origin),
    )
    .unwrap();
    for args in [
        &[][..],
        &["push"],
        &["push", "--dry-run"],
        &["upload"],
        &["finalize", "--upload", UPLOAD],
        &["prepare-deploy"],
        &["cdn-url"],
        &["releases"],
        &["status", "--upload", UPLOAD],
        &["recover", "--upload", UPLOAD],
        &["rollback", "--release", "1", "--expected-generation", "0"],
    ] {
        let out = takeoff_cmd(work.path(), work.path())
            .env("TAKEOFF_API_TOKEN", "test-token")
            .env("PFLY_BRANCH", "main")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--branch"), "{args:?}: {stderr}");
        assert!(!stderr.contains("Git"), "{stderr}");
    }
    assert!(server.calls.lock().unwrap().is_empty());
}

#[test]
fn expect_site_checks_the_selected_target_even_with_an_explicit_site() {
    let server = MockServer::start(ServerConfig::default());
    let work = tempfile::tempdir().unwrap();
    prepare_site(work.path());
    std::fs::write(
        work.path().join("project.toml"),
        format!(
            "[takeoff]\ndefault = '{0}/other'\n\
             dev = {{ url = '{0}', site = 'expfly', branch = 'preview' }}\n",
            server.origin
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        takeoff_cmd(work.path(), work.path())
            .env("TAKEOFF_API_TOKEN", "test-token")
            .args(args)
            .args(["--expect-site", "expfly"])
            .output()
            .unwrap()
    };
    for args in [
        &["--branch", "main"][..],
        &["push", "--branch", "main", "--site", "expfly"],
        &["prepare-deploy", "--branch", "preview"],
        &["upload", "--branch", "preview"],
        &["finalize", "--upload", UPLOAD, "--branch", "preview"],
        &["site-status"],
        &["site-status", "--target", "dev", "--site", "other"],
        &["push", "dev", "--site", "other"],
    ] {
        let out = run(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--expect-site"), "{args:?}: {stderr}");
    }
    assert!(server.calls.lock().unwrap().is_empty());
    for args in [
        &["push", "dev", "--json"][..],
        &[
            "site-status",
            "--target",
            "dev",
            "--site",
            "expfly",
            "--json",
        ],
    ] {
        let out = run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        if args[0] == "push" {
            assert_eq!(parsed["branch"], "preview");
        } else {
            assert_eq!(parsed["live_website"]["branch"], "main");
        }
    }
}

#[cfg(unix)]
#[test]
fn standalone_commands_ignore_foreign_environment_and_never_run_git_or_helpers() {
    use std::os::unix::fs::PermissionsExt;
    let server = MockServer::start(ServerConfig::default());
    let work = tempfile::tempdir().unwrap();
    let home = work.path();
    prepare_site(home);
    std::fs::write(
        home.join("project.toml"),
        format!("[takeoff]\ndefault = '{}/expfly'\n", server.origin),
    )
    .unwrap();
    for name in ["git", "git-credential-r2ware"] {
        let stub = home.join(name);
        std::fs::write(
            &stub,
            "#!/bin/sh\necho \"$0 $*\" >> \"$HOME/invocations\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let command = |args: &[&str]| {
        let mut cmd = takeoff_cmd(home, home);
        cmd.env("TAKEOFF_API_TOKEN", "test-token")
            .env("PFLY_BRANCH", "staging")
            .env("PFLY_REVISION", "a".repeat(40))
            .env("PFLY_ENVIRONMENT", "preview")
            .env("PFLY_TARGET_URL", "https://other.invalid")
            .env("PFLY_SITE", "other")
            .env("PFLY_API_ORIGIN", format!("{}/other", server.origin))
            .env("PFLY_API_TOKEN", "foreign-token")
            .env("R2WARE_PUBLISH_INTENT", INTENT)
            .args(args);
        cmd
    };
    for args in [
        &["site-status", "--json"][..],
        &["cdn-url", "--branch", "main", "--json"],
        &["prepare-deploy", "--branch", "main", "--json"],
        &["upload", "--branch", "main", "--json"],
        &["finalize", "--upload", UPLOAD, "--branch", "main", "--json"],
        &["push", "--branch", "main", "--json"],
    ] {
        let out = command(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {stderr}");
        let parsed: Value = strict_json(&out.stdout).unwrap();
        match args[0] {
            "site-status" => assert_eq!(parsed["shared_preview"]["branch"], "preview"),
            "prepare-deploy" => assert_eq!(
                parsed,
                json!({
                    "cdn_url": "https://cdn.r2ware.dev/expfly/prod/assets-rev/"
                })
            ),
            "upload" => assert_eq!(parsed, json!({"upload_id": UPLOAD})),
            _ => assert_eq!(parsed["branch"], "main"),
        }
        for secret in [INTENT, "foreign-token", "test-token"] {
            assert!(!stderr.contains(secret));
            assert!(!String::from_utf8_lossy(&out.stdout).contains(secret));
        }
    }
    let calls = std::mem::take(&mut *server.calls.lock().unwrap());
    assert_eq!(
        calls
            .iter()
            .filter(|route| route.ends_with("/finalize"))
            .count(),
        2
    );
    assert_eq!(calls.iter().filter(|route| *route == PREPARE).count(), 1);
    let no_branch = command(&["push"]).output().unwrap();
    assert!(!no_branch.status.success());
    assert!(String::from_utf8_lossy(&no_branch.stderr).contains("--branch"));
    let no_token = command(&["push", "--branch", "main"])
        .env_remove("TAKEOFF_API_TOKEN")
        .output()
        .unwrap();
    assert!(!no_token.status.success());
    assert!(String::from_utf8_lossy(&no_token.stderr).contains("TAKEOFF_API_TOKEN"));
    assert!(server.calls.lock().unwrap().is_empty());
    assert!(!home.join("invocations").exists());
}

#[test]
fn push_json_emits_single_line_contract_for_live_and_preview_and_empty_stdout_on_failure() {
    let server = MockServer::start(ServerConfig::default());
    let work = tempfile::tempdir().unwrap();
    prepare_site(work.path());

    // 1. `takeoff push --json` on default branch (`main`) -> environment == "live"
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "push",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--branch",
            "main",
            "--concurrency",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "expected single-line JSON: {stdout}");
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        parsed,
        json!({
            "url": "https://expfly.com",
            "branch": "main",
            "environment": "live",
            "site": "expfly",
            "release_id": 45,
            "cdn_uploaded": 1,
            "cdn_reused": 0,
            "upload_id": UPLOAD,
            "operation_id": OP
        })
    );

    // 2. Root `takeoff --json` on non-default branch (`preview`) -> environment == "preview"
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--branch",
            "preview",
            "--concurrency",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "expected single-line JSON: {stdout}");
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["environment"], "preview");
    assert_eq!(parsed["branch"], "preview");
    assert_eq!(parsed["url"], "https://expfly-preview.r2ware.app");
    assert_eq!(parsed["site"], "expfly");
    assert_eq!(parsed["release_id"], 45);

    // 3. Plaintext push without `--json` preserves existing format
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "push",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--branch",
            "main",
            "--concurrency",
            "1",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let plain = String::from_utf8(output.stdout).unwrap();
    assert!(plain.starts_with("published site: expfly; branch: main; release: 45; live URL: https://expfly.com;"), "{plain}");

    // 4. Failed push with `--json` produces empty stdout, non-empty stderr, non-zero exit
    let failing = MockServer::start(ServerConfig {
        fail_push: true,
        ..Default::default()
    });
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "push",
            "--url",
            &failing.origin,
            "--site",
            "expfly",
            "--branch",
            "main",
            "--concurrency",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "expected empty stdout on failed --json push, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("branch_unavailable"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cdn_url_command_returns_branch_specific_urls_and_enforces_validation() {
    let server = MockServer::start(ServerConfig::default());
    let work = tempfile::tempdir().unwrap();

    // `main` bare output (single trailing newline)
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "cdn-url",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--branch",
            "main",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "https://cdn.r2ware.dev/expfly/prod/assets-rev/\n"
    );

    // `preview` bare output and `--json` output
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "cdn-url",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--branch",
            "preview",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "https://cdn.r2ware.dev/expfly/preview/assets-rev/\n"
    );

    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "cdn-url",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--branch",
            "preview",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        parsed,
        json!({
            "branch": "preview",
            "cdn_base_url": "https://cdn.r2ware.dev/expfly/preview/assets-rev/"
        })
    );

    // Rejects disabled, missing cdn_base_url, and unknown branch with empty stdout
    for (branch, expected) in [
        ("disabled-branch", "disabled"),
        ("staging", "cdn_base_url"),
        ("nonexistent", "not configured"),
    ] {
        let output = takeoff_cmd(work.path(), work.path())
            .env("TAKEOFF_API_TOKEN", "test-token")
            .args([
                "cdn-url",
                "--url",
                &server.origin,
                "--site",
                "expfly",
                "--branch",
                branch,
            ])
            .output()
            .unwrap();
        assert!(!output.status.success(), "expected failure for {branch}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{branch}: {stderr}");
    }

    // Rejects non-Revision-1 response
    let mut bad_payload = sample_branches_payload();
    bad_payload["version"] = json!(2);
    let bad_server = MockServer::start(ServerConfig {
        branches_payload: bad_payload,
        ..Default::default()
    });
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "cdn-url",
            "--url",
            &bad_server.origin,
            "--site",
            "expfly",
            "--branch",
            "main",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(*server.calls.lock().unwrap(), [LIST; 6]);
    assert_eq!(*bad_server.calls.lock().unwrap(), [LIST]);
}

#[test]
fn site_status_keeps_local_preview_for_an_unset_key_and_rejects_malformed_tokens() {
    let server = MockServer::start(ServerConfig::default());
    let work = tempfile::tempdir().unwrap();
    let home = work.path();
    std::fs::write(
        home.join("project.toml"),
        format!(
            "[takeoff]\ndefault = '{0}/expfly'\n\
             dev = {{ url = '{0}', site = 'expfly', api_key_env = 'DEV_TOKEN' }}\n",
            server.origin
        ),
    )
    .unwrap();
    let local = r#"{"running":true,"url":"http://127.0.0.1:4000/"}"#;
    for (args, key) in [
        (&[][..], "TAKEOFF_API_TOKEN"),
        (&["--target", "dev"][..], "DEV_TOKEN"),
        (
            &["--target", "dev", "--api-key-env", "TASK_TOKEN"][..],
            "TASK_TOKEN",
        ),
    ] {
        let mut cmd = takeoff_cmd(home, home);
        cmd.env("TAKEOFF_API_TOKEN", "test-token")
            .env("DEV_TOKEN", "test-token")
            .env_remove(key)
            .args(["site-status", "--json", "--local-preview", "-"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for malformed in [false, true] {
            if malformed {
                cmd.env(key, "invalid secret");
            }
            let mut child = cmd.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(local.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stderr.contains("secret") && !stderr.contains("test-token"));
            if malformed {
                assert!(!out.status.success(), "{key}");
                assert!(out.stdout.is_empty());
                assert!(stderr.contains(key), "{key}: {stderr}");
            } else {
                assert!(out.status.success(), "{key}: {stderr}");
                assert!(stderr.contains("warning:"), "{key}: {stderr}");
                let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(
                    parsed,
                    json!({
                        "local_preview": {"running": true, "url": "http://127.0.0.1:4000/"},
                        "shared_preview": null,
                        "live_website": null
                    })
                );
            }
            assert!(server.calls.lock().unwrap().is_empty(), "{key}");
        }
    }
}

#[test]
fn site_status_merges_local_preview_selects_branches_and_degrades_gracefully() {
    let server = MockServer::start(ServerConfig::default());
    let work = tempfile::tempdir().unwrap();

    // 1. Pipe `jigyll status --json` into `--local-preview -` without a branch to select `preview`
    let mut child = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "site-status",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--json",
            "--local-preview",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"url":"http://127.0.0.1:4000/","running":true,"log":"/tmp/x.log"}"#)
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        parsed,
        json!({
            "local_preview": {
                "running": true,
                "url": "http://127.0.0.1:4000/"
            },
            "shared_preview": {
                "branch": "preview",
                "url": "https://expfly-preview.r2ware.app",
                "deployed": true,
                "state": "ready",
                "deployed_at": "2026-12-10T15:30:00Z"
            },
            "live_website": {
                "branch": "main",
                "url": "https://expfly.com",
                "deployed": true,
                "state": "ready",
                "deployed_at": "2026-12-09T18:10:00Z"
            }
        })
    );

    // 2. Matching current non-default branch (`staging`) selects it and omits null `deployed_at`;
    //    omitting `--local-preview` omits `local_preview` key.
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "site-status",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--branch",
            "staging",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(parsed.get("local_preview").is_none());
    assert_eq!(
        parsed["shared_preview"],
        json!({
            "branch": "staging",
            "url": "https://expfly-staging.r2ware.app",
            "deployed": false,
            "state": "ready"
        })
    );
    assert!(parsed["shared_preview"].get("deployed_at").is_none());

    // 3. Human-readable mode without `--json`
    let preview_file = work.path().join("preview.json");
    std::fs::write(&preview_file, r#"{"running":true,"url":"http://127.0.0.1:4000/"}"#).unwrap();
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "site-status",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--local-preview",
            preview_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let plain = String::from_utf8(output.stdout).unwrap();
    assert!(plain.contains("local preview: running (http://127.0.0.1:4000/)"), "{plain}");
    assert!(plain.contains("shared preview: preview (https://expfly-preview.r2ware.app)"), "{plain}");
    assert!(plain.contains("live website: main (https://expfly.com)"), "{plain}");

    // 4. Unreachable Dash degrades cleanly to null remote fields + warning on stderr + exit 0
    let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_origin = format!("http://{}", closed_listener.local_addr().unwrap());
    drop(closed_listener);
    let output = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "site-status",
            "--url",
            &closed_origin,
            "--site",
            "expfly",
            "--json",
            "--local-preview",
            preview_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("warning:"));
    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        parsed,
        json!({
            "local_preview": {"running": true, "url": "http://127.0.0.1:4000/"},
            "shared_preview": null,
            "live_website": null
        })
    );

    // 5. Invalid `--local-preview` JSON fails cleanly with empty stdout and stderr error
    for bad in ["not-json", "{}", r#"{"running":"true"}"#] {
        let mut child = takeoff_cmd(work.path(), work.path())
            .env("TAKEOFF_API_TOKEN", "test-token")
            .args([
                "site-status",
                "--url",
                &server.origin,
                "--site",
                "expfly",
                "--json",
                "--local-preview",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bad.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(), "expected failure for {bad}");
        assert!(output.stdout.is_empty(), "stdout must be empty on invalid local preview");
        assert!(!output.stderr.is_empty());
    }
}

const LIST: &str = "GET /api/v1/sites/expfly/external/branches";
const PREPARE: &str = "POST /api/v1/sites/expfly/external/prepare-deploy";

fn prepare_command(work: &Path, origin: &str) -> Command {
    let mut cmd = takeoff_cmd(work, work);
    cmd.env("TAKEOFF_API_TOKEN", "foreign-token")
        .env("TASK_TOKEN", "test-token")
        .args([
            "prepare-deploy",
            "--site",
            "expfly",
            "--url",
            origin,
            "--api-key-env",
            "TASK_TOKEN",
        ]);
    cmd
}

#[test]
fn prepare_uses_one_authorized_snapshot_for_new_existing_and_concurrently_created_previews() {
    let work = tempfile::tempdir().unwrap();
    let mut first = sample_branches_payload();
    let preview = &mut first["branches"][2];
    preview["release_id"] = Value::Null;
    preview["deployed_at"] = Value::Null;
    preview["generation"] = json!(0);
    preview["inspection"] = ready_inspection(None, 0);
    let mut winner = first.clone();
    let assigned = "https://cdn.example.test/expfly/winner/assets-rev/";
    winner["branches"][2]["cdn_base_url"] = json!(assigned);
    let standard = "https://cdn.r2ware.dev/expfly/preview/assets-rev/";
    let mut live_only = sample_branches_payload();
    live_only["branches"]
        .as_array_mut()
        .unwrap()
        .retain(|b| b["name"] == "main");

    for (branch, snapshot, cdn) in [
        ("preview", first, standard),
        ("preview", sample_branches_payload(), standard),
        ("preview", winner, assigned),
        (
            "main",
            live_only,
            "https://cdn.r2ware.dev/expfly/prod/assets-rev/",
        ),
    ] {
        let server = MockServer::start(ServerConfig {
            prepare_branch: branch,
            branches_payload: snapshot,
            ..Default::default()
        });
        let out = prepare_command(work.path(), &server.origin)
            .args(["--branch", branch, "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("{}\n", json!({"cdn_url": cdn}))
        );
        assert!(out.stderr.is_empty());
        assert_eq!(*server.calls.lock().unwrap(), [PREPARE]);
    }
}

#[test]
fn prepare_resolves_custom_branch_from_target_and_prints_the_returned_cdn_without_json() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("project.toml"),
        "[takeoff.default]\nbranch = 'staging'\ncdn_base_url = 'https://ignored.example.test/'\n",
    )
    .unwrap();
    let mut snapshot = sample_branches_payload();
    snapshot["branches"][3]["cdn_base_url"] = json!("https://cdn.example.test/staging/");
    let server = MockServer::start(ServerConfig {
        prepare_branch: "staging",
        branches_payload: snapshot,
        ..Default::default()
    });
    let out = prepare_command(work.path(), &server.origin)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"https://cdn.example.test/staging/\n");
    assert_eq!(*server.calls.lock().unwrap(), [PREPARE]);
}

fn assert_prepare_rejected(status: u16, branch: &'static str, snapshot: Value) {
    let work = tempfile::tempdir().unwrap();
    let server = MockServer::start(ServerConfig {
        prepare_branch: branch,
        branches_status: status,
        branches_payload: snapshot.clone(),
        ..Default::default()
    });
    let out = prepare_command(work.path(), &server.origin)
        .args(["--branch", branch, "--json"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "accepted {branch} HTTP {status} with {snapshot}"
    );
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.is_empty());
    assert!(!stderr.contains("test-token") && !stderr.contains("foreign-token"));
    assert_eq!(*server.calls.lock().unwrap(), [PREPARE]);
}

#[test]
fn prepare_fails_without_retry_or_fallback_on_conflict_or_missing_destinations() {
    let mut no_live = sample_branches_payload();
    no_live["branches"].as_array_mut().unwrap().remove(1);
    let mut no_preview = sample_branches_payload();
    no_preview["branches"].as_array_mut().unwrap().remove(2);

    for (status, branch, snapshot) in [
        (401, "preview", sample_branches_payload()),
        (403, "preview", json!({"error":"test-token"})),
        (409, "preview", json!({"error":"branch_conflict"})),
        (
            201,
            "preview",
            json!({"version":1, "name":"preview", "host":"expfly-preview.r2ware.app"}),
        ),
        (206, "preview", sample_branches_payload()),
        (200, "preview", json!({})),
        (200, "preview", no_live),
        (200, "preview", no_preview),
        (200, "feature", sample_branches_payload()),
        (200, "staging", sample_branches_payload()),
    ] {
        assert_prepare_rejected(status, branch, snapshot);
    }

    let work = tempfile::tempdir().unwrap();
    let stopped = MockServer::start(ServerConfig::default()).origin.clone();
    let out = prepare_command(work.path(), &stopped)
        .args(["--branch", "preview", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("transport unavailable"));
}

#[test]
fn prepare_rejects_malformed_snapshots_and_preview_collisions() {
    let mut wrong_default = sample_branches_payload();
    wrong_default["default_branch"] = json!("preview");
    wrong_default["branches"][1]["is_default"] = json!(false);
    wrong_default["branches"][2]["is_default"] = json!(true);
    assert_prepare_rejected(200, "preview", wrong_default);

    let mut collision = sample_branches_payload();
    collision["branches"][2]["host"] = json!("EXPFLY.com.");
    collision["branches"][2]["url"] = json!("https://expfly.com./different-path");
    assert_prepare_rejected(200, "preview", collision);

    let mut extra = sample_branches_payload();
    extra["branches"][2]["grant_id"] = json!("test-token");
    assert_prepare_rejected(200, "preview", extra);

    for (pointer, value) in [
        ("/version", json!(2)),
        ("/site", json!("other")),
        ("/branches/3/name", json!("preview")),
        ("/branches/1/enabled", json!(false)),
        ("/branches/2/enabled", json!(false)),
        ("/branches/2/is_default", json!(true)),
        ("/branches/1/host", json!("wrong.example.test")),
        ("/branches/2/host", json!("wrong.example.test")),
        (
            "/branches/2/url",
            json!("https://expfly-preview.r2ware.app/?test-token"),
        ),
        ("/branches/1/cdn_base_url", Value::Null),
        ("/branches/2/cdn_base_url", Value::Null),
        (
            "/branches/1/cdn_base_url",
            json!("http://cdn.example.test/live/"),
        ),
        (
            "/branches/2/cdn_base_url",
            json!("https://cdn.example.test/../preview/"),
        ),
        (
            "/branches/2/cdn_base_url",
            json!("https://CDN.r2ware.dev.:443/expfly/prod/assets-rev/"),
        ),
    ] {
        let mut snapshot = sample_branches_payload();
        *snapshot.pointer_mut(pointer).unwrap() = value;
        assert_prepare_rejected(200, "preview", snapshot);
    }
}
