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
const OTHER: &str = "00000000-0000-4000-8000-000000000003";

fn storage_policy(origin: &str) -> StoragePolicy {
    StoragePolicy {
        environment: "test".into(),
        cdn_base_url: format!("{origin}/provider-tripwire/"),
        bucket_key_prefix: Some("site/test/assets-rev/".into()),
    }
}

fn website(fault: &str, allocated: bool) -> Value {
    let mut site = json!({
        "id": 1, "slug": "site", "default_branch": "main",
        "live_url": "https://actual.example.test:8444/",
        "branches": [{"name": "preview", "url": "https://preview.example.test/"}]
    });
    match fault {
        "unsafe_metadata" => site["live_url"] = json!("https://token@actual.example.test/"),
        "website_changed" if allocated => site["id"] = json!(2),
        "preview_removed" if allocated => site["branches"] = json!([]),
        "preview_is_live" if allocated => {
            site["branches"][0]["url"] = json!("https://actual.example.test/preview/")
        }
        "ambiguous_preview" if allocated => {
            let preview = site["branches"][0].clone();
            site["branches"].as_array_mut().unwrap().push(preview);
        }
        "unsafe_destination" if allocated => {
            site["live_url"] = json!("https://actual.example.test/?token=test-token")
        }
        _ => {}
    }
    site
}

fn bound_response(mut view: Value, fault: &str) -> Value {
    match fault {
        "cancelled" | "expired" | "finalizing" | "completed" => view["state"] = json!(fault),
        "past_deadline" => view["expires_at"] = json!("2000-01-01T00:00:00Z"),
        "incomplete" => {
            let file = view["received"].as_array_mut().unwrap().pop().unwrap();
            view["missing_files"] = json!([file]);
        }
        "omitted_file" => view["received"] = json!([]),
        "bad_received" => view["received"][0]["sha256"] = json!("f".repeat(64)),
        "provider_pending" => view["provider"][0] = json!({"state":"pending"}),
        "provider_aborted" => view["provider"][0] = json!({"state":"aborted"}),
        "wrong_site" => view["inventory"]["manifest"]["site"] = json!("another"),
        "wrong_branch" => {
            view["branch"] = json!("preview");
            view["inventory"]["manifest"]["branch"] = json!("preview");
        }
        "wrong_upload" => {
            view["upload_id"] = json!(OTHER);
            view["inventory"]["manifest"]["upload_id"] = json!(OTHER);
        }
        "wrong_manifest_upload" => view["inventory"]["manifest"]["upload_id"] = json!(OTHER),
        "bad_operation_id" => view["operation_id"] = json!("test-token"),
        "same_operation_id" => view["operation_id"] = json!(UPLOAD),
        "bad_bound_manifest" => view["manifest_id"] = json!("test-token"),
        _ => {}
    }
    // Keep the altered inventory internally consistent to exercise binding checks.
    if fault.starts_with("wrong_") {
        let inventory = serde_json::from_value(view["inventory"].clone()).unwrap();
        view["inventory_id"] = json!(inventory_digest(&inventory));
        view["manifest_id"] = json!(manifest_digest(&inventory.manifest));
    }
    view
}

fn recovery_response(fault: &str, original: &Value) -> Value {
    let mut publication = original.clone();
    match fault {
        "recovery_upload" => publication["upload_id"] = json!(OTHER),
        "recovery_manifest_upload" => publication["manifest"]["upload_id"] = json!(OTHER),
        "recovery_digest" => publication["manifest_id"] = json!("f".repeat(64)),
        _ => {}
    }
    publication
}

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
                assert!(!headers.contains("x-r2ware-publish-intent"));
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
                        website(fault, !view.is_null())
                    }
                } else if fault == "branch_unavailable" && route.ends_with("/uploads") {
                    code = 409;
                    json!({"version":1,"error":{"code":"branch_unavailable","stage":"authorization","message":"Branch unavailable","details":{"reason":"unknown_branch"}}})
                } else if fault == "revoked" && route.ends_with("/finalize") {
                    code = 401;
                    json!({"version":1,"error":{"code":"invalid_token","stage":"authorization","message":"Token revoked","details":{}}})
                } else if fault == "unconfirmed" && route.ends_with("/finalize") {
                    code = 403;
                    json!({"version":1,"error":{"code":"deploy_forbidden","stage":"authorization","message":"Confirmation required","details":{}}})
                } else if route == "POST /v1/websites/site/uploads" {
                    finalized = false;
                    polls = 0;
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
                        &storage_policy(&url),
                    )
                    .unwrap();
                    if fault == "integrated" {
                        assert_eq!(inventory.cdn_blobs.len(), 1);
                        let asset = &inventory.cdn_blobs[0];
                        assert_eq!(asset.path, "static/revised/file.1234.bin");
                        assert_eq!(asset.key, "site/test/assets-rev/file.1234.bin");
                        assert_eq!(asset.url, format!("{url}/provider-tripwire/file.1234.bin"));
                    }
                    view = json!({"version":1,"upload_id":UPLOAD,"operation_id":OP,"inventory_id":inventory_digest(&inventory),"manifest_id":manifest_digest(&inventory.manifest),"website_id":1,"branch":request.branch,"expected_generation":0,"state":"uploading","expires_at":"2099-01-01T00:00:00Z","reserved_bytes":100,"received":[],"missing_files":request.files,"inventory":inventory,"provider":[{"state":"pending"}],"publication":null});
                    code = 201;
                    if fault == "unsupported_response" { view["version"] = json!(2); }
                    if fault == "mixed_response" { view["target"] = json!("live"); }
                    if fault == "lost_create" { continue; }
                    if fault == "invalid_created_id" { view["upload_id"] = json!("test-token"); }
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
                    if fault == "cancelled_plan" {
                        view["state"] = json!("cancelled");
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
                            view["provider"][0] = json!({"state":"verified"});
                        } else {
                            let number: u64 = route.strip_prefix(&format!("{base}/parts/")).unwrap().parse().unwrap();
                            assert_eq!(bytes.len() as u64, (size - (number - 1) * deploy_core::transfer::PART_BYTES).min(deploy_core::transfer::PART_BYTES));
                        }
                    } else {
                        let files = view["missing_files"].as_array_mut().unwrap();
                        let index = files.iter().position(|file| {
                            route == format!(
                                "PUT /v1/websites/site/uploads/{UPLOAD}/files/{}/{}",
                                file["role"].as_str().unwrap(),
                                deploy_core::encode_path(file["path"].as_str().unwrap()),
                            )
                        }).expect("only one write per missing file");
                        let file = files.remove(index);
                        assert_eq!(file["size"], bytes.len());
                        view["received"].as_array_mut().unwrap().push(file);
                    }
                    code = match fault {
                        "lost_put" => continue,
                        "write_rejected" => 422,
                        "write_unavailable" => 503,
                        _ => 204,
                    };
                    Value::Null
                } else if route.ends_with("/complete") {
                    let entry = view["inventory"]["cdn_blobs"][0]["entry_id"].as_str().unwrap();
                    assert_eq!(route, format!("POST /v1/websites/site/uploads/{UPLOAD}/assets/{entry}/complete"));
                    view["provider"][0] = json!({"state":"verified"});
                    code = 204;
                    Value::Null
                } else if !finalized && route == format!("GET /v1/websites/site/uploads/{UPLOAD}") {
                    bound_response(view.clone(), fault)
                } else if route.ends_with("/finalize")
                    || route == format!("GET /v1/websites/site/uploads/{UPLOAD}")
                {
                    if route.ends_with("/finalize") {
                        assert!(!finalized, "a publication can only be submitted once");
                        assert_eq!(view["missing_files"], json!([]));
                        assert_eq!(view["provider"][0]["state"], "verified");
                        finalized = true;
                        if matches!(fault, "lost" | "lost_pending" | "lost_observation") {
                            continue;
                        }
                        if fault == "truncated" {
                            write!(reader.into_inner(), "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{").unwrap();
                            continue;
                        }
                    }
                    assert!(finalized);
                    if route.starts_with("GET ") {
                        polls += 1;
                        if fault == "lost_observation" { continue; }
                    }
                    let result = if fault == "failed" {
                        "failed"
                    } else if fault == "unknown" {
                        "unknown"
                    } else if (fault == "pending" && route.ends_with("/finalize"))
                        || (fault == "timings" && polls < 2)
                        || (fault == "lost_pending" && polls == 1)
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
                    let mut p = json!({"version":1,"operation_id":OP,"upload_id":UPLOAD,"website_id":1,"branch":"main","manifest_id":view["manifest_id"],"expected_generation":0,"state":if result == "succeeded" {"committed"} else if result == "failed" {"rejected"} else {"prepared"},"result":result,"release_id":if result == "succeeded" {json!(7)} else {Value::Null},"generation":if result == "succeeded" {json!(1)} else {Value::Null},"manifest":view["inventory"]["manifest"],"error":if result == "failed" {json!({"code":"private_input_invalid","stage":"parse","message":"Private input could not be parsed","details":{"path":"_emails/receipt.html","reason":"invalid_template"}})} else {Value::Null},"attempt":1,"original_evidence":null});
                    p["branch"] = view["branch"].clone();
                    if fault == "wrong_manifest" {
                        p["manifest"]["private_files"] = json!([]);
                    }
                    if fault == "wrong_operation" {
                        p["operation_id"] = json!(UPLOAD);
                    }
                    if fault == "wrong_publication_upload" {
                        p["upload_id"] = json!(OTHER);
                    }
                    if fault == "wrong_publication_manifest_upload" {
                        p["manifest"]["upload_id"] = json!(OTHER);
                    }
                    if fault == "premature_publication" {
                        view["state"] = json!("finalizing");
                    }
                    view["publication"] = p;
                    view.clone()
                } else if route == format!("POST /v1/websites/site/uploads/{UPLOAD}/recover") {
                    let mut response = view.clone();
                    response["publication"] = recovery_response(fault, &view["publication"]);
                    response
                } else if route == format!("POST /api/v1/sites/site/publications/{OP}/recover") {
                    recovery_response(fault, &view["publication"])
                } else if route == format!("GET /api/v1/sites/site/publications/{OP}") {
                    view["publication"].clone()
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
            .env("PATH", self.home.path());
        command
    }
    fn command_for(&self, operation: Option<&str>) -> Command {
        self.command_for_branch(operation, "main")
    }
    fn command_for_branch(&self, operation: Option<&str>, branch: &str) -> Command {
        let mut command = self.project_command();
        if let Some(operation) = operation {
            command.arg(operation);
        }
        command.args(["--site", "site", "--url", &self.origin, "--branch", branch]);
        if matches!(operation, None | Some("push" | "upload")) {
            command.args(["--concurrency", "1"]);
        }
        command
    }
    fn take_routes(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
            .into_iter()
            .map(|(route, _)| route)
            .collect()
    }
    fn upload(&self, branch: &str, json: bool) -> String {
        let mut command = self.command_for_branch(Some("upload"), branch);
        if json {
            command.arg("--json");
        }
        let output = command.args(["--checksum", "--timings"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let expected = if json {
            format!("{{\"upload_id\":\"{UPLOAD}\"}}\n")
        } else {
            format!("{UPLOAD}\n")
        };
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(stderr.contains("upload_cdn:") && !stderr.contains("finalize:"));
        assert!(!stderr.contains("test-token"));

        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        assert_eq!(calls[0].0, "GET /v1/websites/site");
        assert_eq!(calls[1].0, "POST /v1/websites/site/uploads");
        let mut request: UploadRequest = serde_json::from_value(calls[1].1.clone()).unwrap();
        assert!(request.checksum);
        assert_eq!(request.branch, branch);
        let inventory =
            prepare_inventory("site", UPLOAD, &mut request, &storage_policy(&self.origin)).unwrap();
        let manifest = manifest_digest(&inventory.manifest);
        for id in [UPLOAD, OP, &manifest] {
            assert!(stderr.contains(id), "{stderr}");
        }
        assert_eq!(
            calls[2].0,
            format!("POST /v1/websites/site/uploads/{UPLOAD}/plan")
        );
        assert!(calls[3..].iter().all(|(r, _)| r.starts_with("PUT ")));
        assert_eq!(
            calls.iter().filter(|(r, _)| r.contains("/files/")).count(),
            2
        );
        assert!(calls.iter().all(|(r, _)| !r.contains("provider-tripwire")));
        manifest
    }
    fn finalize(&self, branch: &str) -> std::process::Output {
        self.command_for_branch(Some("finalize"), branch)
            .args(["--upload", UPLOAD, "--json"])
            .output()
            .unwrap()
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
fn split_publication_matches_push_after_removing_the_build_directory() {
    for (branch, json, fault) in [("main", false, "success"), ("preview", true, "reused")] {
        let fixture = Fixture::new(fault);
        let manifest = fixture.upload(branch, json);
        std::fs::remove_dir_all(fixture.home.path().join("_site")).unwrap();
        let output = fixture.finalize(branch);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(!stderr.contains("test-token"));
        let finalized: Value = strict_json(&output.stdout).unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap().lines().count(), 1);
        let inspect = format!("GET /v1/websites/site/uploads/{UPLOAD}");
        assert_eq!(
            fixture.take_routes(),
            [
                inspect.clone(),
                "GET /v1/websites/site".to_owned(),
                format!("POST /v1/websites/site/uploads/{UPLOAD}/finalize"),
            ]
        );
        // A second invocation cannot submit an already sealed transfer.
        let second = fixture.finalize(branch);
        assert!(!second.status.success() && second.stdout.is_empty());
        assert_eq!(fixture.take_routes(), [inspect]);

        let standalone = Fixture::new(fault);
        let pushed = standalone
            .command_for_branch(Some("push"), branch)
            .args(["--checksum", "--json"])
            .output()
            .unwrap();
        assert!(
            pushed.status.success(),
            "{}",
            String::from_utf8_lossy(&pushed.stderr)
        );
        let pushed: Value = strict_json(&pushed.stdout).unwrap();
        assert_eq!(pushed["cdn_uploaded"], usize::from(fault != "reused"));
        assert_eq!(pushed["cdn_reused"], usize::from(fault == "reused"));
        assert_eq!(
            finalized,
            json!({
                "url": pushed["url"], "branch": branch, "environment": pushed["environment"],
                "upload_id": UPLOAD, "operation_id": OP, "manifest_id": manifest
            })
        );
    }
}

#[test]
fn failed_uploads_do_not_replay_writes_or_submit_a_publication() {
    for fault in [
        "invalid_created_id",
        "lost_create",
        "cancelled_plan",
        "lost_put",
        "write_unavailable",
        "write_rejected",
    ] {
        let fixture = Fixture::new(fault);
        let output = fixture
            .command_for(Some("upload"))
            .arg("--json")
            .output()
            .unwrap();
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{fault}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("test-token"), "{fault}: {stderr}");
        let routes = fixture.take_routes();
        assert_eq!(routes.iter().filter(|r| r.ends_with("/uploads")).count(), 1);
        assert!(routes
            .iter()
            .all(|r| !r.ends_with("/finalize") && !r.ends_with("/recover")));
        let writes = routes.iter().filter(|r| r.starts_with("PUT ")).count();
        if matches!(fault, "invalid_created_id" | "lost_create") {
            assert_eq!(routes.len(), 2);
        } else {
            assert!(
                stderr.contains(UPLOAD) && stderr.contains(OP) && stderr.contains("manifest_id")
            );
            assert_eq!(writes, usize::from(fault != "cancelled_plan"), "{routes:?}");
        }
    }
}

#[test]
fn finalize_checks_the_original_transfer_and_current_destination_before_mutation() {
    for fault in [
        "cancelled",
        "expired",
        "past_deadline",
        "finalizing",
        "completed",
        "incomplete",
        "omitted_file",
        "bad_received",
        "provider_pending",
        "provider_aborted",
        "wrong_site",
        "wrong_branch",
        "wrong_upload",
        "wrong_manifest_upload",
        "bad_operation_id",
        "same_operation_id",
        "bad_bound_manifest",
        "website_changed",
        "preview_removed",
        "preview_is_live",
        "ambiguous_preview",
        "unsafe_destination",
    ] {
        let fixture = Fixture::new(fault);
        let branch = if fault.contains("preview") {
            "preview"
        } else {
            "main"
        };
        let manifest = fixture.upload(branch, true);
        let output = fixture.finalize(branch);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{fault}"
        );
        assert!(
            !stderr.contains("test-token") && stderr.contains(UPLOAD),
            "{fault}: {stderr}"
        );
        if matches!(
            fault,
            "incomplete" | "provider_pending" | "website_changed" | "expired"
        ) {
            assert!(
                stderr.contains(OP) && stderr.contains(&manifest),
                "{fault}: {stderr}"
            );
        }
        let routes = fixture.take_routes();
        assert_eq!(routes[0], format!("GET /v1/websites/site/uploads/{UPLOAD}"));
        assert!(
            routes.iter().all(|r| r.starts_with("GET ")),
            "{fault}: {routes:?}"
        );
    }
}

#[test]
fn finalize_observes_lost_replies_and_pending_results_without_replaying_or_recovering() {
    for (fault, observed) in [
        ("lost", 1),
        ("truncated", 1),
        ("lost_pending", 2),
        ("lost_observation", 1),
        ("unconfirmed", 0),
        ("revoked", 0),
        ("failed", 0),
        ("unknown", 0),
        ("wrong_operation", 0),
        ("wrong_publication_upload", 0),
        ("wrong_publication_manifest_upload", 0),
        ("premature_publication", 0),
    ] {
        let fixture = Fixture::new(fault);
        let manifest = fixture.upload("main", true);
        let output = fixture.finalize("main");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("test-token"), "{stderr}");
        if matches!(fault, "lost" | "truncated" | "lost_pending") {
            assert!(output.status.success(), "{fault}: {stderr}");
            let result: Value = strict_json(&output.stdout).unwrap();
            assert_eq!(result["upload_id"], UPLOAD);
            assert_eq!(result["manifest_id"], manifest);
        } else {
            assert!(
                !output.status.success() && output.stdout.is_empty(),
                "{fault}"
            );
            for field in [OP, UPLOAD, &manifest, "API token"] {
                assert!(stderr.contains(field), "{fault}: {stderr}");
            }
            if fault == "unconfirmed" {
                assert!(stderr.contains("deploy_forbidden"), "{stderr}");
            } else if matches!(fault, "unknown" | "lost_observation") {
                assert!(stderr.contains("unknown"), "{stderr}");
            }
        }
        let inspect = format!("GET /v1/websites/site/uploads/{UPLOAD}");
        let mut expected = vec![
            inspect.clone(),
            "GET /v1/websites/site".to_owned(),
            format!("POST /v1/websites/site/uploads/{UPLOAD}/finalize"),
        ];
        expected.extend(vec![inspect; observed]);
        assert_eq!(fixture.take_routes(), expected, "{fault}");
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
    for args in [&["push", "--dry-run"][..], &["push"], &[], &["releases"]] {
        let out = fixture.project_command().args(args).output().unwrap();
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
        format!("api_endpoint = '{}/api/v1'\napi_key = 'test-token'\n", fixture.origin),
    )
    .unwrap();
    let mut cmd = fixture.command_for(Some("releases"));
    cmd.env_remove("TAKEOFF_API_TOKEN");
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
            command.env_remove("TAKEOFF_API_TOKEN");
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
    let mut command = fixture.project_command();
    command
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
fn explicit_branch_and_token_override_the_target_and_never_fall_back() {
    let fixture = Fixture::new("alternate");
    std::fs::write(
        fixture.home.path().join("project.toml"),
        "[takeoff.dev]\nbranch = 'preview'\napi_key_env = 'DEV_TOKEN'\n",
    )
    .unwrap();
    for operation in ["push", "releases"] {
        let mut command = fixture.command_for(Some(operation));
        command
            .args(["--target", "dev", "--api-key-env", "PFLY_API_TOKEN"])
            .env("DEV_TOKEN", "configured-token");
        for value in [None, Some("secret with spaces")] {
            if let Some(value) = value {
                command.env("PFLY_API_TOKEN", value);
            }
            let output = command.output().unwrap();
            assert!(!output.status.success(), "{operation}");
            assert!(output.stdout.is_empty());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("PFLY_API_TOKEN"), "{stderr}");
            assert!(!stderr.contains("secret"), "{stderr}");
            assert!(fixture.calls.lock().unwrap().is_empty());
        }
        let output = command
            .env("PFLY_API_TOKEN", "alternate-token")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = std::mem::take(&mut *fixture.calls.lock().unwrap());
        if operation == "push" {
            let upload = calls.iter().find(|(r, _)| r.ends_with("/uploads")).unwrap();
            assert_eq!(upload.1["branch"], "main");
        } else {
            assert_eq!(calls[0].0, "GET /api/v1/sites/site/releases?branch=main");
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
fn recover_uses_the_same_upload_via_the_daemon_or_with_both_dash_identifiers() {
    let fixture = Fixture::new("success");
    let deployed = fixture.command().output().unwrap();
    assert!(
        deployed.status.success(),
        "{}",
        String::from_utf8_lossy(&deployed.stderr)
    );
    fixture.calls.lock().unwrap().clear();

    let mut recover = fixture.command_for(Some("recover"));
    recover.args(["--upload", UPLOAD]);
    let output = recover.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let publication: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(publication["upload_id"], UPLOAD);
    assert_eq!(publication["operation_id"], OP);
    assert_eq!(publication["manifest"]["upload_id"], UPLOAD);
    let manifest = publication["manifest_id"].as_str().unwrap();
    assert_eq!(
        manifest,
        manifest_digest(&serde_json::from_value(publication["manifest"].clone()).unwrap())
    );
    let calls = std::mem::take(&mut *fixture.calls.lock().unwrap());
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0].0,
        format!("GET /v1/websites/site/uploads/{UPLOAD}")
    );
    assert_eq!(
        calls[1].0,
        format!("POST /v1/websites/site/uploads/{UPLOAD}/recover")
    );

    let output = recover
        .args(["--publication", OP, "--manifest", manifest])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["historical_outcome"], publication);
    let calls = fixture.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[0].0,
        format!("GET /api/v1/sites/site/publications/{OP}")
    );
    assert_eq!(
        calls[1].0,
        format!("POST /api/v1/sites/site/publications/{OP}/recover")
    );
    assert_eq!(
        calls[1].1,
        json!({"version":1,"upload_id":UPLOAD,"manifest_id":manifest})
    );
    assert_eq!(calls[2].0, "GET /api/v1/sites/site/releases?branch=main");
}

#[test]
fn neither_recovery_path_accepts_a_substituted_transfer_or_manifest() {
    for fault in [
        "recovery_upload",
        "recovery_manifest_upload",
        "recovery_digest",
    ] {
        let fixture = Fixture::new(fault);
        let manifest = fixture.upload("main", true);
        assert!(fixture.finalize("main").status.success());
        fixture.take_routes();
        for direct in [false, true] {
            let mut command = fixture.command_for(Some("recover"));
            command.args(["--upload", UPLOAD]);
            if direct {
                command.args(["--publication", OP, "--manifest", &manifest]);
            }
            let output = command.output().unwrap();
            assert!(
                !output.status.success() && output.stdout.is_empty(),
                "{fault}: {direct}"
            );
            assert!(!String::from_utf8_lossy(&output.stderr).contains("test-token"));
            let root = if direct {
                format!("/api/v1/sites/site/publications/{OP}")
            } else {
                format!("/v1/websites/site/uploads/{UPLOAD}")
            };
            assert_eq!(
                fixture.take_routes(),
                [format!("GET {root}"), format!("POST {root}/recover")]
            );
        }
    }
}

#[test]
fn incomplete_recovery_arguments_and_unknown_options_fail_before_network() {
    let fixture = Fixture::new("success");
    let manifest = "a".repeat(64);
    for args in [
        &[][..],
        &["--publication", OP],
        &["--manifest", &manifest],
        &["--publication", OP, "--manifest", &manifest],
        &["--upload", UPLOAD, "--publication", OP],
        &["--upload", UPLOAD, "--manifest", &manifest],
    ] {
        let out = fixture
            .command_for(Some("recover"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty());
    }
    for (operation, flag) in [
        (None, "--verify-git"),
        (Some("push"), "--verify-git"),
        (Some("prepare-deploy"), "--verify-git"),
        (Some("recover"), "--deploy"),
    ] {
        let out = fixture.command_for(operation).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{operation:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("unexpected argument '{flag}'")),
            "{stderr}"
        );
    }
    assert!(fixture.calls.lock().unwrap().is_empty());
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
            .args(["push", name, "--dry-run", "--branch", "main"])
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

    run_project(
        &default,
        &["push", "--target", "dev", "--dry-run", "--branch", "main"],
    );
    assert_plan(&dev, "index.html");
    run_project(
        &default,
        &["push", "./dev", "--dry-run", "--branch", "main"],
    );
    assert_plan(&default, "local.html");
}

#[test]
fn managed_targets_route_pushes_and_inspection_to_the_selected_origin() {
    let (default, dev) = target_project();
    let home = default.home.path();
    let project = home.join("project.toml");
    let initial = std::fs::read_to_string(&project).unwrap();
    for (args, server) in [
        (&["push", "--branch", "main"][..], &default),
        (&["push", "dev", "--branch", "main"][..], &dev),
        (&["push", "--target", "dev", "--branch", "main"][..], &dev),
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
        &[
            "push",
            "dev",
            "--directory",
            "dist",
            "--dry-run",
            "--branch",
            "main",
        ],
    );
    assert_plan(&dev, "alternate.html");
    run_project(
        &default,
        &["releases", "--target", "dev", "--branch", "main"],
    );
    let calls = std::mem::take(&mut *dev.calls.lock().unwrap());
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "GET /api/v1/sites/site/releases?branch=main");
    assert_eq!(std::fs::read_to_string(&project).unwrap(), initial);

    run_project(&default, &["target", "rename", "dev", "staging"]);
    let staging = Fixture::new("success");
    let destination = format!("{}/site", staging.origin);
    run_project(&default, &["target", "set-url", "staging", &destination]);
    run_project(
        &default,
        &["push", "staging", "--dry-run", "--branch", "main"],
    );
    assert_plan(&staging, "index.html");
    run_project(&default, &["target", "remove", "staging"]);
    let output = default
        .project_command()
        .args([
            "push",
            "--target",
            "staging",
            "--dry-run",
            "--branch",
            "main",
        ])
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
