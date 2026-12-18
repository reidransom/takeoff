use deploy_core::{
    boundary::{strict_json, StoragePolicy, UploadRequest},
    transfer::{inventory_digest, manifest_digest, prepare_inventory},
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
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

struct MockServer {
    origin: String,
    calls: Arc<Mutex<Vec<String>>>,
    done: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

struct ServerConfig {
    expected_token: String,
    fail_push: bool,
    branches_status: u16,
    branches_payload: Value,
    creation: Option<(u16, Value, Value)>,
    after_upload: Option<Value>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            expected_token: "test-token".into(),
            fail_push: false,
            branches_status: 200,
            branches_payload: sample_branches_payload(),
            creation: None,
            after_upload: None,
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
    fn start(mut config: ServerConfig) -> Self {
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
                assert!(
                    headers.contains(&format!(
                        "authorization: bearer {}\r\n",
                        config.expected_token
                    )),
                    "unexpected auth headers:\n{headers}"
                );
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
                    if let Some(changed) = config.after_upload.take() {
                        config.branches_payload = changed;
                    }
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
                    code = 204;
                    Value::Null
                } else if route == format!("POST /v1/websites/expfly/uploads/{UPLOAD}/finalize") {
                    view["state"] = json!("completed");
                    view["publication"] = json!({
                        "version": 1,
                        "operation_id": OP,
                        "deploy_id": UPLOAD,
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
                } else if route == CREATE {
                    assert_eq!(strict_json::<Value>(&bytes).unwrap(), json!({"version": 1, "name":"preview"}));
                    let (status, reply, next) = config.creation.take().expect("unexpected creation");
                    code = status;
                    config.branches_payload = next;
                    reply
                } else if route == LIST {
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
        .env("PATH", std::env::var_os("PATH").unwrap());
    cmd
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

fn run_git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit_all(cwd: &Path, msg: &str) {
    run_git(cwd, &["add", "-A"]);
    run_git(
        cwd,
        &[
            "-c",
            "user.name=Takeoff Test",
            "-c",
            "user.email=takeoff@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            msg,
        ],
    );
}

fn setup_git_repo() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let bare = root.path().join("origin.git");
    let work = root.path().join("expfly");
    std::fs::create_dir(&bare).unwrap();
    std::fs::create_dir(&work).unwrap();
    run_git(&bare, &["init", "--bare", "--initial-branch=main"]);
    run_git(&work, &["init", "--initial-branch=main"]);
    run_git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
    prepare_site(&work);
    commit_all(&work, "initial");
    run_git(&work, &["push", "-u", "origin", "main"]);
    (root, work)
}

#[test]
fn push_verify_git_guards_real_repo_before_network_and_allows_synced_push() {
    // 1. Clean repo synced with origin/main passes `--verify-git --json`
    let (_root, work) = setup_git_repo();
    let server = MockServer::start(ServerConfig::default());
    let output = takeoff_cmd(&work, &work)
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "push",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--concurrency",
            "1",
            "--verify-git",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["branch"], "main");
    assert_eq!(parsed["environment"], "live");
    assert!(!server.calls.lock().unwrap().is_empty());

    // 2. Failure cases all abort BEFORE any HTTP call with empty stdout
    let assert_rejected_before_network = |dir: &Path, extra_args: &[&str], expected_err: &str| {
        let server = MockServer::start(ServerConfig::default());
        let mut cmd = takeoff_cmd(dir, dir);
        cmd.env("TAKEOFF_API_TOKEN", "test-token").args([
            "push",
            "--url",
            &server.origin,
            "--site",
            "expfly",
            "--concurrency",
            "1",
            "--verify-git",
            "--json",
        ]);
        cmd.args(extra_args);
        let output = cmd.output().unwrap();
        assert!(!output.status.success(), "expected failure for {expected_err}");
        assert!(
            output.stdout.is_empty(),
            "stdout must be empty on --verify-git failure"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(expected_err),
            "expected {expected_err:?} in stderr, got: {stderr}"
        );
        assert!(
            server.calls.lock().unwrap().is_empty(),
            "no HTTP request may be sent when --verify-git fails"
        );
    };

    // Dirty tracked file
    {
        let (_r, dir) = setup_git_repo();
        std::fs::write(dir.join("_site/index.html"), "dirty\n").unwrap();
        assert_rejected_before_network(&dir, &[], "not clean");

        // Without `--verify-git`, dirty tree still deploys normally
        let server = MockServer::start(ServerConfig::default());
        let output = takeoff_cmd(&dir, &dir)
            .env("TAKEOFF_API_TOKEN", "test-token")
            .args([
                "push",
                "--url",
                &server.origin,
                "--site",
                "expfly",
                "--concurrency",
                "1",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "omitting --verify-git must allow dirty tree: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Untracked file
    {
        let (_r, dir) = setup_git_repo();
        std::fs::write(dir.join("untracked.tmp"), "x").unwrap();
        assert_rejected_before_network(&dir, &[], "not clean");
    }

    // Detached HEAD
    {
        let (_r, dir) = setup_git_repo();
        run_git(&dir, &["switch", "--detach"]);
        assert_rejected_before_network(&dir, &["--branch", "main"], "detached HEAD");
    }

    // Wrong branch
    {
        let (_r, dir) = setup_git_repo();
        assert_rejected_before_network(&dir, &["--branch", "preview"], "does not match target branch");
    }

    // Unpushed local commit
    {
        let (_r, dir) = setup_git_repo();
        std::fs::write(dir.join("_site/index.html"), "v2\n").unwrap();
        commit_all(&dir, "local only");
        assert_rejected_before_network(&dir, &[], "does not match origin/main");
    }

    // Missing remote branch
    {
        let (_r, dir) = setup_git_repo();
        run_git(&dir, &["switch", "-c", "preview"]);
        assert_rejected_before_network(&dir, &[], "origin/preview does not exist");
    }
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
}

#[cfg(unix)]
#[test]
fn cdn_url_uses_the_configured_readonly_git_helper() {
    use std::os::unix::fs::PermissionsExt;

    let server = MockServer::start(ServerConfig {
        expected_token: "helper-token".into(),
        ..Default::default()
    });
    let work = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let log_file = bin_dir.path().join("helper.log");
    std::fs::write(
        work.path().join("project.toml"),
        "[takeoff.default]\ncredential_helper = 'git-credential-r2ware'\n",
    )
    .unwrap();
    let helper = bin_dir.path().join("git-credential-r2ware");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nif [ \"$1\" = \"whoami\" ]; then\n  exit 0\nfi\nprintf 'password=helper-token\\n\\n'\n",
            log_file.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&helper).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&helper, perms).unwrap();
    let mut path = std::ffi::OsString::from(bin_dir.path().as_os_str());
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());

    let output = takeoff_cmd(work.path(), work.path())
        .env("PATH", &path)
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
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "https://cdn.r2ware.dev/expfly/preview/assets-rev/\n"
    );
    let log = std::fs::read_to_string(&log_file).unwrap();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        vec![format!("whoami --json {}", server.origin), "get".into()]
    );
}

#[test]
fn site_status_merges_local_preview_selects_branches_and_degrades_gracefully() {
    let server = MockServer::start(ServerConfig::default());
    let work = tempfile::tempdir().unwrap();

    // 1. Pipe `jigyll status --json` into `--local-preview -` (no Git repo, no --branch -> selects `preview` fallback)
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

    // 4. Unauthenticated degrades cleanly to null remote fields + warning on stderr + exit 0
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let work = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        let log_file = bin_dir.path().join("helper.log");
        std::fs::write(
            work.path().join("project.toml"),
            "[takeoff.default]\ncredential_helper = 'git-credential-r2ware'\n",
        )
        .unwrap();
        let helper = bin_dir.path().join("git-credential-r2ware");
        std::fs::write(
            &helper,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", log_file.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&helper).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&helper, perms).unwrap();
        let mut path = std::ffi::OsString::from(bin_dir.path().as_os_str());
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());

        let mut child = takeoff_cmd(work.path(), work.path())
            .env("PATH", &path)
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
            .write_all(br#"{"running":true,"url":"http://127.0.0.1:4000/"}"#)
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("warning:"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            parsed,
            json!({
                "local_preview": {"running": true, "url": "http://127.0.0.1:4000/"},
                "shared_preview": null,
                "live_website": null
            })
        );
        // Must only call `whoami`, never `get`
        let log = std::fs::read_to_string(&log_file).unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            vec![format!("whoami --json {}", server.origin)]
        );
    }

    // 5. Unreachable Dash degrades cleanly to null remote fields + warning on stderr + exit 0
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

    // 6. Invalid `--local-preview` JSON fails cleanly with empty stdout and stderr error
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
const CREATE: &str = "POST /api/v1/sites/expfly/external/branches";

fn without_preview() -> Value {
    let mut branches = sample_branches_payload();
    branches["branches"]
        .as_array_mut()
        .unwrap()
        .retain(|b| b["name"] != "preview");
    branches
}

fn deployment(work: &Path, origin: &str, command: &str, branch: &str) -> Command {
    let head = Command::new("git")
        .current_dir(work)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    let mut cmd = takeoff_cmd(work, work);
    cmd.env("TAKEOFF_API_TOKEN", "test-token")
        .env(
            "PFLY_REVISION",
            String::from_utf8(head.stdout).unwrap().trim(),
        )
        .env("PFLY_BRANCH", branch)
        .env(
            "PFLY_ENVIRONMENT",
            if branch == "main" { "live" } else { "preview" },
        )
        .args([command, "--url", origin, "--verify-git"]);
    if branch == "main" {
        cmd.env("PFLY_TARGET_URL", "https://EXPFLY.com:443/");
    }
    cmd
}

#[test]
fn first_share_creates_once_and_requires_an_exact_enabled_target_after_creation_or_conflict() {
    let (_root, work) = setup_git_repo();
    run_git(&work, &["switch", "-c", "preview"]);
    run_git(&work, &["push", "origin", "preview"]);
    let created = json!({"version":1, "name":"preview", "host":"expfly-preview.r2ware.app"});
    let mut disabled = sample_branches_payload();
    disabled["branches"][2]["enabled"] = json!(false);
    let mut missing_cdn = sample_branches_payload();
    missing_cdn["branches"][2]["cdn_base_url"] = Value::Null;

    for (code, reply, next, ok) in [
        (201, created.clone(), sample_branches_payload(), true),
        (409, json!({}), sample_branches_payload(), true),
        (
            409,
            json!({"error":"hostname_conflict"}),
            without_preview(),
            false,
        ),
        (409, json!({}), disabled, false),
        (201, created.clone(), missing_cdn, false),
        (201, created, without_preview(), false),
        (403, json!({}), sample_branches_payload(), false),
        (201, json!({}), sample_branches_payload(), false),
    ] {
        let reread = code == 409 || (code == 201 && reply["version"] == 1);
        let server = MockServer::start(ServerConfig {
            branches_payload: without_preview(),
            creation: Some((code, reply, next)),
            ..Default::default()
        });
        let run = || {
            deployment(&work, &server.origin, "prepare-deploy", "preview")
                .output()
                .unwrap()
        };
        let out = run();
        assert_eq!(
            out.status.success(),
            ok,
            "{code}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let mut expected = vec![LIST, CREATE];
        if reread {
            expected.push(LIST);
        }
        if ok {
            assert!(run().status.success());
            expected.push(LIST);
        }
        assert_eq!(*server.calls.lock().unwrap(), expected);
    }
}

#[test]
fn prepare_never_creates_on_unknown_list_role_mismatch_or_missing_custom_target() {
    let work = tempfile::tempdir().unwrap();
    let mut wrong_default = without_preview();
    wrong_default["default_branch"] = json!("staging");
    wrong_default["branches"][1]["is_default"] = json!(false);
    wrong_default["branches"][2]["is_default"] = json!(true);
    let mut disabled = sample_branches_payload();
    disabled["branches"][2]["enabled"] = json!(false);
    let mut collision = sample_branches_payload();
    collision["branches"][2]["host"] = json!("expfly.com");
    collision["branches"][2]["url"] = json!("https://expfly.com");
    let mut no_live = without_preview();
    no_live["branches"].as_array_mut().unwrap().remove(1);
    let mut custom = sample_branches_payload();
    custom["branches"][3]["cdn_base_url"] = json!("https://cdn.example.test/staging/");
    for (status, payload, branch, ok) in [
        (401, without_preview(), "preview", false),
        (206, without_preview(), "preview", false),
        (200, json!({}), "preview", false),
        (200, no_live, "preview", false),
        (200, wrong_default, "preview", false),
        (200, disabled, "preview", false),
        (200, collision, "preview", false),
        (200, sample_branches_payload(), "feature", false),
        (200, sample_branches_payload(), "staging", false),
        (200, custom, "staging", true),
        (200, without_preview(), "main", true),
    ] {
        let server = MockServer::start(ServerConfig {
            branches_status: status,
            branches_payload: payload,
            ..Default::default()
        });
        let out = takeoff_cmd(work.path(), work.path())
            .env("TAKEOFF_API_TOKEN", "test-token")
            .args([
                "prepare-deploy",
                "--site",
                "expfly",
                "--url",
                &server.origin,
                "--branch",
                branch,
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            ok,
            "{branch}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(*server.calls.lock().unwrap(), [LIST]);
    }
    let stopped = MockServer::start(ServerConfig::default()).origin.clone();
    let out = takeoff_cmd(work.path(), work.path())
        .env("TAKEOFF_API_TOKEN", "test-token")
        .args([
            "prepare-deploy",
            "--url",
            &stopped,
            "--site",
            "expfly",
            "--branch",
            "preview",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("transport unavailable"));
}

#[test]
fn expected_revision_branch_environment_and_live_url_bind_each_write() {
    let (_root, work) = setup_git_repo();
    let server = MockServer::start(ServerConfig::default());
    for command in ["prepare-deploy", "push"] {
        for (name, value) in [
            ("PFLY_BRANCH", "preview"),
            ("PFLY_ENVIRONMENT", "preview"),
            ("PFLY_REVISION", &"0".repeat(40)),
            ("PFLY_TARGET_URL", "https://expfly.com/other"),
            ("PFLY_TARGET_URL", "https://expfly.com/?secret"),
        ] {
            let out = deployment(&work, &server.origin, command, "main")
                .env(name, value)
                .output()
                .unwrap();
            assert!(!out.status.success(), "{command} {name}");
            assert!(out.stdout.is_empty());
        }
    }
    assert!(server
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|call| call.starts_with("GET ")));
    let mut changed = sample_branches_payload();
    changed["branches"][1]["url"] = json!("https://changed.test");
    changed["branches"][1]["host"] = json!("changed.test");
    let moved = MockServer::start(ServerConfig {
        after_upload: Some(changed),
        ..Default::default()
    });
    assert!(deployment(&work, &moved.origin, "prepare-deploy", "main")
        .output()
        .unwrap()
        .status
        .success());
    let out = deployment(&work, &moved.origin, "push", "main")
        .arg("--json")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let calls = moved.calls.lock().unwrap();
    assert!(calls.iter().any(|call| call.ends_with("/uploads")));
    assert!(!calls.iter().any(|call| call.ends_with("/finalize")));
    assert_eq!(calls.last().unwrap(), LIST);
}
