use super::*;
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::atomic::AtomicBool,
    time::Duration,
};

struct TestConfig {
    source: tempfile::TempDir,
    token: &'static str,
    options: PushOptions,
}
impl TestConfig {
    fn new(multipart: bool) -> Self {
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir(source.path().join("assets")).unwrap();
        std::fs::write(
            source.path().join("release.json"),
            b"ordinary public source",
        )
        .unwrap();
        std::fs::write(source.path().join("assets/icon.png"), b"small asset").unwrap();
        if multipart {
            File::create(source.path().join("assets/video.mp4"))
                .unwrap()
                .set_len(CHUNK_BYTES + 1)
                .unwrap();
        }
        Self {
            source,
            token: "isolated-dash-secret",
            options: PushOptions {
                site: "test-site".into(),
                target: "preview".into(),
                cdn_prefixes: vec!["assets/".into()],
                concurrency: 2,
            },
        }
    }
}
#[derive(Clone, Copy)]
enum Fault {
    None,
    Mutation,
    MissingChecksum,
    WrongChecksum,
    CredentialHeader,
    ForeignUpload,
    WrongManifestId,
    WrongAssets,
    WrongState,
    MissingRelease,
}

fn exercise(multipart: bool, fault: Fault) -> (Result<PushSummary, PushError>, Vec<String>) {
    let config = TestConfig::new(multipart);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let storage_origin = origin.clone();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let source = config.source.path().to_owned();
    let token = config.token;
    let server = std::thread::spawn(move || {
        let mut calls = vec![];
        let mut manifest = None;
        let mut complete_parts = BTreeSet::new();
        while !stop.load(Ordering::SeqCst) {
            let socket = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let method = first.split_whitespace().next().unwrap();
            let path = first.split_whitespace().nth(1).unwrap();
            calls.push(format!("{method} {path}"));
            let mut headers = BTreeMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                assert!(
                    headers
                        .insert(name.to_ascii_lowercase(), value.trim().to_owned())
                        .is_none(),
                    "duplicate request header {name}"
                );
            }
            let length = headers
                .get("content-length")
                .map(|v| v.parse::<usize>().unwrap())
                .unwrap_or(0);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let mut status = 200;
            let mut response = serde_json::json!({});
            let mut etag = None;
            if path.starts_with("/storage/") {
                assert_eq!(method, "PUT");
                assert!(
                    !headers.contains_key("authorization"),
                    "Dash credentials leaked to storage"
                );
                if path == "/storage/single" {
                    assert_eq!(
                        headers.get("content-type").map(String::as_str),
                        Some("image/png")
                    );
                }
                let digest = hash_reader(&body[..]).unwrap().1;
                if headers.get("x-amz-checksum-sha256")
                    != Some(&production::checksum_header(&digest))
                {
                    status = 400;
                } else if let Some(number) = path.strip_prefix("/storage/part/") {
                    let number: u32 = number.parse().unwrap();
                    complete_parts.insert(number);
                    etag = Some(format!("\"opaque-{number}\""));
                }
                assert_eq!(
                    headers.get("x-signed-fixture").map(String::as_str),
                    Some("storage-only")
                );
            } else {
                assert_eq!(
                    headers.get("authorization").map(String::as_str),
                    Some(format!("Bearer {token}").as_str())
                );
                assert!(!headers.contains_key("x-signed-fixture"));
                if path == "/api/v2/websites/test-site/sync/deployments" {
                    assert_eq!(method, "POST");
                    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let submitted = &payload["manifest"];
                    assert_eq!(submitted.as_object().unwrap().len(), 7);
                    assert!(
                        uuid::Uuid::parse_str(submitted["upload_id"].as_str().unwrap()).is_ok()
                    );
                    assert_eq!(submitted["target"], "preview");
                    assert_eq!(submitted["assets"], serde_json::json!([]));
                    assert_eq!(submitted["files"][0]["path"], "release.json");
                    assert!(submitted["files"][0].get("role").is_none());
                    assert_eq!(
                        submitted["cdn_blobs"].as_array().unwrap().len(),
                        if multipart { 2 } else { 1 }
                    );
                    let mut canonical = submitted.clone();
                    canonical.as_object_mut().unwrap().remove("cdn_blobs");
                    let mut resolved = vec![];
                    let mut uploads = vec![];
                    for blob in submitted["cdn_blobs"].as_array().unwrap() {
                        let path = blob["path"].as_str().unwrap();
                        let size = blob["size"].as_u64().unwrap();
                        let digest = blob["sha256"].as_str().unwrap();
                        let key = format!("test-site/preview/{digest}-{path}");
                        let url = format!("https://cdn.example/{key}");
                        resolved.push(ResolvedAsset {
                            path: path.into(),
                            key: key.clone(),
                            url: url.clone(),
                            size,
                            sha256: digest.into(),
                        });
                        let signed = |digest: &str| {
                            let mut headers = BTreeMap::from([(
                                "x-signed-fixture".into(),
                                "storage-only".into(),
                            )]);
                            if !matches!(fault, Fault::MissingChecksum) {
                                let checksum = if matches!(fault, Fault::WrongChecksum) {
                                    production::checksum_header(&"f".repeat(64))
                                } else {
                                    production::checksum_header(digest)
                                };
                                headers.insert("x-amz-checksum-sha256".into(), checksum);
                            }
                            if matches!(fault, Fault::CredentialHeader) {
                                headers
                                    .insert("authorization".into(), "must-not-be-forwarded".into());
                            }
                            headers
                        };
                        if size > CHUNK_BYTES {
                            let parts: Vec<String> =
                                serde_json::from_value(blob["parts_sha256"].clone()).unwrap();
                            assert_eq!(parts.len(), 2);
                            assert_eq!(blob["content_type"], "video/mp4");
                            let layout = plan_parts(size, CHUNK_BYTES).unwrap();
                            let mut file = File::open(source.join(path)).unwrap();
                            let planned = layout
                                .iter()
                                .zip(parts)
                                .map(|(part, digest)| {
                                    let mut bytes = vec![0; part.length as usize];
                                    file.read_exact(&mut bytes).unwrap();
                                    assert_eq!(hash_reader(&bytes[..]).unwrap().1, digest);
                                    let mut headers = signed(&digest);
                                    headers
                                        .insert("Content-Length".into(), part.length.to_string());
                                    PresignedPart {
                                        part_number: part.part_number,
                                        offset: part.offset,
                                        length: part.length,
                                        put_url: format!(
                                            "{storage_origin}/storage/part/{}",
                                            part.part_number
                                        ),
                                        headers,
                                    }
                                })
                                .collect();
                            uploads.push(CdnUploadPlan::Multipart {
                                path: path.into(),
                                key,
                                url,
                                upload_id: "storage-session".into(),
                                part_size: CHUNK_BYTES,
                                parts: planned,
                            });
                        } else {
                            assert!(blob.get("parts_sha256").is_none());
                            assert_eq!(blob["content_type"], "image/png");
                            let mut headers = signed(digest);
                            headers.insert("Content-Type".into(), "image/png".into());
                            headers.insert("Content-Length".into(), size.to_string());
                            uploads.push(CdnUploadPlan::SinglePut {
                                path: if matches!(fault, Fault::ForeignUpload) {
                                    "release.json".into()
                                } else {
                                    path.into()
                                },
                                key,
                                url,
                                put_url: format!("{storage_origin}/storage/single"),
                                size,
                                sha256: digest.into(),
                                headers,
                            });
                        }
                    }
                    canonical["assets"] =
                        serde_json::json!(resolved.iter().map(|a| &a.url).collect::<Vec<_>>());
                    manifest = Some(serde_json::from_value::<ReleaseManifest>(canonical).unwrap());
                    if matches!(fault, Fault::Mutation) {
                        let path = if multipart {
                            "assets/video.mp4"
                        } else {
                            "assets/icon.png"
                        };
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .open(source.join(path))
                            .unwrap();
                        file.write_all(b"changed").unwrap();
                    }
                    response = serde_json::to_value(PlanResponse {
                        plan_id: "deployment-123".into(),
                        missing_blobs: site_blobs(
                            &PlanRequest {
                                site: "test-site".into(),
                                target: "preview".into(),
                                files: manifest
                                    .as_ref()
                                    .unwrap()
                                    .files
                                    .iter()
                                    .map(|f| FileEntry {
                                        path: f.path.clone(),
                                        size: f.size,
                                        sha256: f.sha256.clone(),
                                        role: AssetRole::SiteFile,
                                    })
                                    .collect(),
                            }
                            .files,
                        ),
                        assets: resolved,
                        cdn_uploads: uploads,
                    })
                    .unwrap();
                    status = 201;
                } else if path.contains("/blobs/") {
                    assert_eq!(method, "PUT");
                    assert_eq!(
                        hash_reader(&body[..]).unwrap().1,
                        path.rsplit('/').next().unwrap()
                    );
                    status = 204;
                } else if path.ends_with("/multipart/complete") {
                    let completed: CompleteMultipartRequest =
                        serde_json::from_slice(&body).unwrap();
                    assert_eq!(completed.plan_id, "deployment-123");
                    assert_eq!(completed.upload_id, "storage-session");
                    assert_eq!(complete_parts, BTreeSet::from([1, 2]));
                    assert_eq!(
                        completed
                            .parts
                            .iter()
                            .map(|p| (p.part_number, p.etag.as_str()))
                            .collect::<Vec<_>>(),
                        vec![(1, "\"opaque-1\""), (2, "\"opaque-2\"")]
                    );
                } else if path.ends_with("/commit") {
                    let mut committed = manifest.clone().unwrap();
                    if matches!(fault, Fault::WrongManifestId) {
                        committed.upload_id = "deployment-123".into();
                    }
                    if matches!(fault, Fault::WrongAssets) {
                        committed.assets[0] = "https://foreign.example/asset".into();
                    }
                    response = serde_json::json!({"manifest": committed,
                        "release_id": if matches!(fault, Fault::MissingRelease) { 0 } else { 42 },
                        "state": if matches!(fault, Fault::WrongState) { "staged" } else { "committed" }});
                } else {
                    panic!("unexpected production route {path}");
                }
            }
            let body = serde_json::to_vec(&response).unwrap();
            write!(reader.get_mut(), "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n", body.len()).unwrap();
            if let Some(etag) = etag {
                write!(reader.get_mut(), "ETag: {etag}\r\n").unwrap();
            }
            write!(reader.get_mut(), "\r\n").unwrap();
            reader.get_mut().write_all(&body).unwrap();
        }
        calls
    });
    let result = push_with_token(
        config.source.path(),
        &origin,
        &config.options,
        Some(config.token),
    );
    done.store(true, Ordering::SeqCst);
    (result, server.join().unwrap())
}

#[test]
fn production_push_single_and_multipart_isolates_dash_credentials() {
    for multipart in [false, true] {
        let (result, calls) = exercise(multipart, Fault::None);
        let summary = result.unwrap();
        assert!(summary.published);
        assert_eq!(summary.site_files, 1);
        assert_eq!(summary.site_blobs_uploaded, 1);
        assert_eq!(summary.cdn_assets, if multipart { 2 } else { 1 });
        assert_eq!(summary.multipart_parts, if multipart { 2 } else { 0 });
        assert!(calls.last().unwrap().ends_with("/commit"));
        assert!(!calls.iter().any(|c| c.contains("/v0/")));
    }
}
#[test]
fn signed_checksums_reject_same_size_source_mutation_before_commit() {
    for multipart in [false, true] {
        let (result, calls) = exercise(multipart, Fault::Mutation);
        assert!(result.is_err());
        assert!(!calls.iter().any(|c| c.ends_with("/commit")));
    }
}
#[test]
fn inconsistent_production_upload_plans_never_transfer() {
    for multipart in [false, true] {
        for fault in [
            Fault::MissingChecksum,
            Fault::WrongChecksum,
            Fault::CredentialHeader,
            Fault::ForeignUpload,
        ] {
            let (result, calls) = exercise(multipart, fault);
            assert!(result.is_err());
            assert_eq!(calls, ["POST /api/v2/websites/test-site/sync/deployments"]);
        }
    }
}
#[test]
fn production_commit_requires_expected_manifest_and_committed_release() {
    for fault in [
        Fault::WrongManifestId,
        Fault::WrongAssets,
        Fault::WrongState,
        Fault::MissingRelease,
    ] {
        let (result, calls) = exercise(false, fault);
        assert!(result.is_err());
        assert!(calls.last().unwrap().ends_with("/commit"));
    }
}
#[test]
fn dash_root_requires_token_but_explicit_local_endpoint_does_not() {
    assert!(production::Endpoint::new("https://dash.example", "site", None).is_err());
    let local =
        production::Endpoint::new("http://localhost:8788/v0", "site", Some("must-not-leak"))
            .unwrap();
    assert!(!local.production());
    assert_eq!(local.token(), None);
    assert_eq!(local.plan_url(), "http://localhost:8788/v0/plan");
    let dash = production::Endpoint::new("https://dash.example", "site", Some("secret")).unwrap();
    assert_eq!(
        dash.plan_url(),
        "https://dash.example/api/v2/websites/site/sync/deployments"
    );
    for invalid in [
        "https://user:pass@dash.example",
        "https://dash.example/?token=secret",
        "file:///v0",
    ] {
        assert!(production::Endpoint::new(invalid, "site", Some("secret")).is_err());
    }
}
#[test]
fn dash_endpoint_refuses_cleartext_credentials_except_literal_loopback() {
    for url in [
        "http://dash.example",
        "http://localhost.example",
        "http://192.0.2.1:8788",
        "http://192.168.1.1",
        "http://0.0.0.0",
        "http://[2001:db8::1]",
    ] {
        let error = production::Endpoint::new(url, "site", Some("secret"))
            .err()
            .unwrap();
        assert!(error.contains("requires HTTPS"), "{url}: {error}");
        // Scheme validation happens even when credentials are absent, before
        // an authenticated request can be constructed or sent.
        let error = production::Endpoint::new(url, "site", None).err().unwrap();
        assert!(error.contains("requires HTTPS"), "{url}: {error}");
    }
    for url in [
        "http://localhost:8788",
        "http://127.0.0.1:8788",
        "http://127.0.0.2:8788",
        "http://[::1]:8788",
        "https://dash.example",
        "https://192.0.2.1",
    ] {
        let endpoint = production::Endpoint::new(url, "site", Some("secret")).unwrap();
        assert!(endpoint.production(), "{url}");
        assert_eq!(endpoint.token(), Some("secret"));
    }
}
#[test]
fn refused_storage_transport_redacts_presigned_capabilities() {
    let config = TestConfig::new(false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let url = format!(
        "http://{address}/storage/object?X-Amz-Signature=signature-secret&X-Amz-Credential=credential-secret&X-Amz-Security-Token=token-secret"
    );
    let client = Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let path = config.source.path().join("assets/icon.png");
    let size = std::fs::metadata(&path).unwrap().len();
    let error = put(
        &client,
        &url,
        &path,
        SourceSlice {
            offset: 0,
            length: size,
            source_size: size,
            sha256: &hash_reader(open_source(&path).unwrap()).unwrap().1,
        },
        StatusCode::OK,
        &BTreeMap::new(),
        None,
    )
    .unwrap_err();
    let formatted = error.to_string();
    for capability in [
        url.as_str(),
        "http://",
        "X-Amz-",
        "signature-secret",
        "credential-secret",
        "token-secret",
    ] {
        assert!(!formatted.contains(capability), "leaked {capability}");
    }
    let transport = error.source.downcast_ref::<reqwest::Error>().unwrap();
    assert!(transport.url().is_none());
    assert!(
        transport.source().is_some(),
        "transport error chain must remain available"
    );
}

#[test]
fn dry_run_uses_only_authenticated_read_only_comparison() {
    let config = TestConfig::new(false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(socket);
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        assert_eq!(
            first.trim(),
            "POST /api/v2/websites/test-site/sync/plan HTTP/1.1"
        );
        let mut headers = BTreeMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        assert_eq!(headers["authorization"], "Bearer isolated-dash-secret");
        let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
        reader.read_exact(&mut bytes).unwrap();
        let submitted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let manifest = &submitted["manifest"];
        assert_eq!(manifest["target"], "preview");
        assert_eq!(manifest["files"][0]["path"], "release.json");
        assert_eq!(manifest["cdn_blobs"][0]["path"], "assets/icon.png");
        assert!(!String::from_utf8(bytes)
            .unwrap()
            .contains("isolated-dash-secret"));
        let body = r#"{"added":["assets/icon.png"],"changed":["release.json"],"removed":["old.html"],"missing_bytes":11,"missing_blobs":[],"missing_assets":[],"assets":[]}"#;
        write!(
            reader.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let comparison = dry_run_with_token(
        config.source.path(),
        &origin,
        &config.options,
        Some(config.token),
    )
    .unwrap();
    assert_eq!(
        comparison,
        DryRunSummary {
            added: vec!["assets/icon.png".into()],
            changed: vec!["release.json".into()],
            removed: vec!["old.html".into()],
            missing_bytes: 11,
        }
    );
    server.join().unwrap();
}

#[test]
fn invalid_effective_options_and_private_dry_run_have_no_network_effects() {
    let mut config = TestConfig::new(false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    for (site, target, prefix, url, token) in [
        ("BAD", "live", "assets/", origin.clone(), Some(config.token)),
        (
            "test-site",
            "",
            "assets/",
            origin.clone(),
            Some(config.token),
        ),
        (
            "test-site",
            "live",
            "../assets/",
            origin.clone(),
            Some(config.token),
        ),
        ("test-site", "live", "", origin.clone(), Some(config.token)),
        (
            "test-site",
            "live",
            "assets//",
            origin.clone(),
            Some(config.token),
        ),
        (
            "test-site",
            "live",
            "assets/",
            format!("{origin}/v0"),
            Some(config.token),
        ),
        ("test-site", "live", "assets/", origin.clone(), None),
        (
            "test-site",
            "live",
            "assets/",
            "https://user:secret@example.invalid".into(),
            Some(config.token),
        ),
    ] {
        config.options.site = site.into();
        config.options.target = target.into();
        config.options.cdn_prefixes = vec![prefix.into()];
        let error =
            dry_run_with_token(config.source.path(), &url, &config.options, token).unwrap_err();
        assert!(!error.to_string().contains(config.token));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn literal_prefixes_preserve_directory_and_case_boundaries() {
    for (prefix, matched, unmatched) in [
        ("assets/", "assets/logo", "assets-old/logo"),
        ("assets", "assets-old/logo", "Assets/logo"),
        ("media/rev/", "media/rev/video", "media/revision/video"),
    ] {
        assert_eq!(role(matched, &[prefix.into()]), AssetRole::CdnAsset);
        assert_eq!(role(unmatched, &[prefix.into()]), AssetRole::SiteFile);
    }
}
