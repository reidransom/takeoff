//! Real-binary tests for `takeoff artifact publish` and client-side public verification.
use deploy_core::artifact::{decode_bundle, ArtifactPublishResponse, ARTIFACT_BUNDLE_CONTENT_TYPE};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

const TOKEN: &str = "synthetic-artifact-secret-token";

fn start_cdn(
    files: BTreeMap<String, (String, Vec<u8>)>,
    fault: &'static str,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() || first.is_empty() {
                continue;
            }
            let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
                    break;
                }
                assert!(
                    !line.to_ascii_lowercase().starts_with("authorization:"),
                    "public CDN request must be anonymous"
                );
            }
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let rel = path.strip_prefix("/reid/pfly-theme/v1.1.0/").unwrap_or("");
            if fault == "redirect" && rel == "assets/themes/index.json" {
                let _ = write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: http://other.invalid/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                continue;
            }
            if let Some((mime, bytes)) = files.get(rel) {
                let mime = if fault == "mime" && rel == "assets/themes/index.json" {
                    "text/plain"
                } else {
                    mime.as_str()
                };
                let mut body = bytes.clone();
                if fault == "corrupt" && rel == "assets/themes/index.json" {
                    body[0] ^= 0xff;
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            } else {
                let _ = write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        }
    });
    (origin, hits)
}

fn start_daemon(
    cdn_origin: String,
    already_published: bool,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() || first.is_empty() {
                continue;
            }
            let mut headers = BTreeMap::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let len: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            seen_clone.lock().unwrap().push(first.trim().to_owned());
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some(format!("Bearer {TOKEN}").as_str())
            );
            assert!(
                !headers.contains_key("x-takeoff-site"),
                "owner-scoped artifact publish must not send x-takeoff-site"
            );
            assert_eq!(
                headers.get("content-type").map(String::as_str),
                Some(ARTIFACT_BUNDLE_CONTENT_TYPE)
            );
            let (manifest, _bodies) = decode_bundle(&body).unwrap();
            let release_url = format!("{cdn_origin}/reid/pfly-theme/v1.1.0/");
            if already_published {
                let payload = json!({
                    "version": 1,
                    "error": {
                        "code": "artifact_already_published",
                        "stage": "publish",
                        "message": "Artifact version is already published",
                        "details": { "url": release_url }
                    }
                })
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            } else {
                let payload = serde_json::to_string(&ArtifactPublishResponse {
                    owner: "reid".into(),
                    artifact: "pfly-theme".into(),
                    version: "v1.1.0".into(),
                    url: release_url,
                    publish_last: manifest.publish_last,
                    files: manifest.files,
                })
                .unwrap();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            }
        }
    });
    (origin, seen)
}

fn prepare_project(daemon_origin: &str) -> (tempfile::TempDir, BTreeMap<String, (String, Vec<u8>)>) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("project.toml"),
        format!("[takeoff.default]\nurl = \"{daemon_origin}\"\n"),
    )
    .unwrap();
    let release = dir.path().join("candidate");
    fs::create_dir_all(release.join("assets/themes")).unwrap();
    fs::create_dir_all(release.join("assets/other")).unwrap();
    let files = BTreeMap::from([
        (
            "assets/other/index.json".to_owned(),
            ("application/json".to_owned(), b"{\"other\":1}".to_vec()),
        ),
        (
            "assets/themes/index.json".to_owned(),
            ("application/json".to_owned(), b"{\"pfly\":1}".to_vec()),
        ),
        (
            "theme.tar.gz".to_owned(),
            ("application/gzip".to_owned(), b"gzip-payload".to_vec()),
        ),
    ]);
    for (rel, (_, bytes)) in &files {
        fs::write(release.join(rel), bytes).unwrap();
    }
    (dir, files)
}

fn run_takeoff(cwd: &Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_takeoff"))
        .current_dir(cwd)
        .env_clear()
        .env("HOME", cwd)
        .env("TAKEOFF_API_TOKEN", TOKEN)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&output.stdout).contains(TOKEN));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
    output
}

#[test]
fn publishes_verifies_public_urls_and_keeps_targets_website_only() {
    let tmp = tempfile::tempdir().unwrap();
    let (cdn_origin, cdn_hits) = start_cdn(
        BTreeMap::from([
            (
                "assets/other/index.json".to_owned(),
                ("application/json".to_owned(), b"{\"other\":1}".to_vec()),
            ),
            (
                "assets/themes/index.json".to_owned(),
                ("application/json".to_owned(), b"{\"pfly\":1}".to_vec()),
            ),
            (
                "theme.tar.gz".to_owned(),
                ("application/gzip".to_owned(), b"gzip-payload".to_vec()),
            ),
        ]),
        "",
    );
    let (daemon_origin, seen) = start_daemon(cdn_origin.clone(), false);
    let (project, _) = prepare_project(&daemon_origin);
    drop(tmp);

    let out = run_takeoff(
        project.path(),
        &[
            "artifact",
            "publish",
            "reid/pfly-theme",
            "v1.1.0",
            "candidate",
            "--publish-last",
            "theme.tar.gz",
        ],
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("{cdn_origin}/reid/pfly-theme/v1.1.0/")
    );
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &["POST /v1/artifacts/reid/pfly-theme/v1.1.0 HTTP/1.1"]
    );
    assert_eq!(cdn_hits.load(Ordering::SeqCst), 3);

    // Invalid package spec or version makes zero network requests.
    for (pkg, ver) in [
        ("pfly-theme", "v1.1.0"),
        ("a/b/c", "v1.1.0"),
        ("_manifests/pfly-theme", "v1.1.0"),
        ("reid/pfly-theme", "1.1.0"),
    ] {
        let bad = run_takeoff(
            project.path(),
            &[
                "artifact",
                "publish",
                pkg,
                ver,
                "candidate",
                "--publish-last",
                "theme.tar.gz",
            ],
        );
        assert!(!bad.status.success(), "expected failure for {pkg} {ver}");
    }
    assert_eq!(seen.lock().unwrap().len(), 1);

    // `takeoff target list` lists configured targets.
    let targets = run_takeoff(project.path(), &["target", "list"]);
    assert!(targets.status.success());
    assert!(String::from_utf8_lossy(&targets.stdout).contains("default"));
}

#[test]
fn surfaces_already_published_url_and_fails_on_cdn_faults() {
    for fault in ["redirect", "mime", "corrupt"] {
        let (_, files) = prepare_project("http://127.0.0.1:1");
        let (cdn_origin, _) = start_cdn(files, fault);
        let (daemon_origin, _) = start_daemon(cdn_origin, false);
        let (project, _) = prepare_project(&daemon_origin);
        let out = run_takeoff(
            project.path(),
            &[
                "artifact",
                "publish",
                "reid/pfly-theme",
                "v1.1.0",
                "candidate",
                "--publish-last",
                "theme.tar.gz",
            ],
        );
        assert!(!out.status.success(), "expected failure for CDN fault {fault}");
        assert!(out.stdout.is_empty(), "must not print URL on failed verify");
    }

    let (_, files) = prepare_project("http://127.0.0.1:1");
    let (cdn_origin, _) = start_cdn(files, "");
    let (daemon_origin, _) = start_daemon(cdn_origin.clone(), true);
    let (project, _) = prepare_project(&daemon_origin);
    let out = run_takeoff(
        project.path(),
        &[
            "artifact",
            "publish",
            "reid/pfly-theme",
            "v1.1.0",
            "candidate",
            "--publish-last",
            "theme.tar.gz",
        ],
    );
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains(&format!("{cdn_origin}/reid/pfly-theme/v1.1.0/"))
    );
}
