//! Read-only site inspection through the CLI, with a strict loopback Dash fixture.
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const UPLOAD: &str = "afbcd123-0000-4000-8000-000000000001";
const OP: &str = "afbcd123-0000-4000-8000-000000000002";
const TOKEN: &str = "selected-secret";

fn branches() -> Value {
    let branch = |name: &str, release_id: Option<u64>| {
        let generation = u64::from(release_id.is_some());
        json!({
            "name": name, "is_default": name == "main", "enabled": true,
            "url": format!("https://{name}.test"), "host": format!("{name}.test"),
            "cdn_base_url": null, "release_id": release_id, "generation": generation,
            "deployed_at": release_id.map(|_| "2026-12-01T00:00:00Z"),
            "inspection": {
                "state": "ready", "edge_state": "unverified", "edge_release_id": null,
                "pointer_release_id": release_id, "recorded_release_id": release_id,
                "generation": generation, "unresolved_activations": []
            }
        })
    };
    json!({
        "version": 1, "site": "site", "default_branch": "main",
        "branches": [branch("main", None), branch("preview", Some(7)), branch("draft", Some(9))]
    })
}

fn outcome() -> Value {
    json!({
        "version": 1, "upload_id": UPLOAD, "branch": "original",
        "operation_id": OP, "state": "committed", "result": "succeeded"
    })
}

// Assert the complete sequence of authorized GETs, including zero requests.
fn run(args: &[&str], token: Option<&str>, replies: &[(u16, Value)]) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("local.json"), r#"{"running":true}"#).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_takeoff"));
    cmd.current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .env("TAKEOFF_API_TOKEN", "fallback-secret")
        .args([
            "site-status",
            "--url",
            &origin,
            "--site",
            "site",
            "--api-key-env",
            "SITE_TOKEN",
        ])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(token) = token {
        cmd.env("SITE_TOKEN", token);
    }
    let mut child = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut calls = Vec::new();
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "site-status timed out");
        let (mut socket, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            Err(e) => panic!("{e}"),
        };
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut lines = BufReader::new(&socket).lines().map(Result::unwrap);
        let first = lines.next().unwrap();
        let headers = lines
            .take_while(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
            .to_ascii_lowercase();
        assert!(headers
            .lines()
            .any(|h| h == format!("authorization: bearer {TOKEN}")));
        assert!(headers
            .lines()
            .any(|h| h == "x-website-protocol-version: 1"));
        assert!(!headers.contains("fallback-secret"));
        assert!(!headers.contains("content-length") && !headers.contains("transfer-encoding"));
        let (code, body) = replies
            .get(calls.len())
            .unwrap_or_else(|| panic!("unexpected call {first}"));
        calls.push(first);
        let body = body.to_string();
        write!(socket, "HTTP/1.1 {code} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let expected = [
        "GET /api/v1/sites/site/external/branches HTTP/1.1".to_owned(),
        format!("GET /api/v1/sites/site/publication-outcomes/{UPLOAD} HTTP/1.1"),
    ];
    assert_eq!(calls, expected[..replies.len()], "{output:?}");
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("secret"));
    }
    output
}

fn status(output: &Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1);
    serde_json::from_str(stdout).unwrap()
}

#[test]
fn current_branch_is_independent_of_original_evidence() {
    for (args, expected_branch) in [
        (&["--json"][..], "preview"),
        (&["--json", "--branch", "draft"][..], "draft"),
    ] {
        let current = run(args, Some(TOKEN), &[(200, branches())]);
        assert!(current.stderr.is_empty());
        let mut expected = status(&current);
        assert!(expected.get("outcome").is_none());
        assert_eq!(expected["shared_preview"]["branch"], expected_branch);
        assert_eq!(expected["live_website"]["url"], "https://main.test");
        assert_eq!(expected["live_website"]["deployed"], false);

        let args = [args, &["--upload", UPLOAD]].concat();
        let selected = run(&args, Some(TOKEN), &[(200, branches()), (200, outcome())]);
        assert!(selected.stderr.is_empty());
        expected["outcome"] = json!({
            "upload_id": UPLOAD, "branch": "original", "operation_id": OP,
            "state": "committed", "result": "succeeded"
        });
        assert_eq!(status(&selected), expected);
    }
}

#[test]
fn human_status_labels_the_original_upload_and_operation_separately() {
    let output = run(
        &["--branch", "draft", "--upload", UPLOAD],
        Some(TOKEN),
        &[(200, branches()), (200, outcome())],
    );
    assert!(output.status.success() && output.stderr.is_empty());
    let text = std::str::from_utf8(&output.stdout).unwrap();
    for expected in [
        "draft",
        "main",
        "original",
        UPLOAD,
        OP,
        "committed",
        "succeeded",
    ] {
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn missing_pending_and_failed_evidence_never_use_current_selection_as_proof() {
    for (state, result, op) in [
        ("unknown", "unknown", None),
        ("unknown", "unknown", Some(OP)),
        ("activating", "unknown", Some(OP)),
        ("admitted", "pending", Some(OP)),
        ("prepared", "failed", Some(OP)),
        ("conflicted", "failed", Some(OP)),
        ("rejected", "failed", Some(OP)),
    ] {
        let mut reply = outcome();
        reply["branch"] = json!("preview");
        reply["operation_id"] = json!(op);
        reply["state"] = json!(state);
        reply["result"] = json!(result);
        let output = run(
            &["--json", "--upload", UPLOAD],
            Some(TOKEN),
            &[(200, branches()), (200, reply.clone())],
        );
        let value = status(&output);
        assert_eq!(value["shared_preview"]["deployed"], true);
        reply.as_object_mut().unwrap().remove("version");
        assert_eq!(value["outcome"], reply);
    }
}

#[test]
fn denied_or_invalid_evidence_warns_and_preserves_local_and_current_status() {
    let mut missing = outcome();
    missing.as_object_mut().unwrap().remove("operation_id");
    missing["state"] = json!("unknown");
    missing["result"] = json!("unknown");
    let mut replies = vec![
        (403, json!({"error": TOKEN})),
        (404, json!({})),
        (202, outcome()),
        (200, missing),
    ];
    for (field, value) in [
        ("version", json!(2)),
        ("upload_id", json!("00000000-0000-4000-8000-000000000003")),
        ("operation_id", json!(UPLOAD)),
        ("operation_id", json!("invalid")),
        ("operation_id", Value::Null),
        ("branch", json!("wrong/branch")),
        ("state", json!("prepared")),
        ("result", json!("failed")),
        ("manifest", json!(TOKEN)),
    ] {
        let mut invalid = outcome();
        invalid[field] = value;
        replies.push((200, invalid));
    }
    for reply in replies {
        let output = run(
            &[
                "--json",
                "--upload",
                UPLOAD,
                "--local-preview",
                "local.json",
            ],
            Some(TOKEN),
            &[(200, branches()), reply],
        );
        let value = status(&output);
        let warning = String::from_utf8_lossy(&output.stderr);
        assert!(warning.contains("warning: upload outcome unknown") && warning.contains(UPLOAD));
        assert!(value.get("outcome").is_none());
        assert_eq!(value["local_preview"], json!({"running": true}));
        assert_eq!(value["shared_preview"]["branch"], "preview");
        assert_eq!(value["live_website"]["branch"], "main");
    }
}

#[test]
fn failed_snapshot_preserves_original_evidence_and_both_warnings_when_needed() {
    for reply in [(200, outcome()), (403, json!({}))] {
        let available = reply.0 == 200;
        let output = run(
            &["--json", "--upload", UPLOAD],
            Some(TOKEN),
            &[(503, json!({})), reply],
        );
        let value = status(&output);
        assert!(value["shared_preview"].is_null() && value["live_website"].is_null());
        let warnings = String::from_utf8_lossy(&output.stderr);
        assert!(warnings.contains("remote status unavailable"));
        assert_eq!(warnings.contains("upload outcome unknown"), !available);
        assert_eq!(value.get("outcome").is_some(), available);
    }
}

#[test]
fn invalid_selector_or_unavailable_selected_key_never_contacts_dash() {
    for invalid in [
        "not-an-id",
        &UPLOAD.to_uppercase(),
        &UPLOAD.replace('-', ""),
        "afbcd123-0000-1000-8000-000000000001",
        "afbcd123-0000-4000-1000-000000000001",
    ] {
        let output = run(&["--json", "--upload", invalid], Some(TOKEN), &[]);
        assert!(!output.status.success() && output.stdout.is_empty());
    }
    let args = [
        "--json",
        "--upload",
        UPLOAD,
        "--local-preview",
        "local.json",
    ];
    let missing = run(&args, None, &[]);
    assert!(String::from_utf8_lossy(&missing.stderr).contains("not authenticated"));
    assert_eq!(
        status(&missing),
        json!({"local_preview":{"running":true},"shared_preview":null,"live_website":null})
    );
    let invalid = run(&args, Some("invalid secret"), &[]);
    assert!(!invalid.status.success() && invalid.stdout.is_empty());
}
