use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    provider::ConditionalPut,
};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use deploy_core::{
    artifact::{
        decode_bundle, validate_artifact_name, validate_artifact_version, ArtifactAuthRequest,
        ArtifactFile, ArtifactManifest, ArtifactPublishResponse, ARTIFACT_BUNDLE_CONTENT_TYPE,
        IMMUTABLE_CACHE_CONTROL, MAX_ARTIFACT_MANIFEST_BYTES,
    },
    validate_site,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn already_published(release_url: String) -> Error {
    let mut err = Error::new(
        StatusCode::CONFLICT,
        "artifact_already_published",
        "publish",
        "Artifact version is already published",
    );
    err.body.details.insert("url".into(), release_url.into());
    err
}

fn artifact_conflict(code: &str, message: &str) -> Error {
    Error::new(StatusCode::CONFLICT, code, "publish", message)
}

fn unconfigured() -> Error {
    Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "artifact_storage_unconfigured",
        "transfer",
        "Artifact object storage is not configured",
    )
}

fn site_header(headers: &HeaderMap) -> Result<String> {
    let mut values = headers.get_all("x-takeoff-site").iter();
    let Some(first) = values.next() else {
        return Err(Error::invalid());
    };
    if values.next().is_some() {
        return Err(Error::invalid());
    }
    let site = first.to_str().map_err(|_| Error::invalid())?;
    validate_site(site).map_err(|_| Error::invalid())?;
    Ok(site.to_owned())
}

fn verify_stored(bytes: &[u8], expected: &ArtifactFile) -> Result<()> {
    if bytes.len() as u64 != expected.size || sha256_hex(bytes) != expected.sha256 {
        return Err(artifact_conflict(
            "artifact_corrupted_storage",
            "Existing storage object does not match manifest",
        ));
    }
    Ok(())
}

pub async fn publish(
    State(state): State<Arc<Boundary>>,
    Path((name, version)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    body: std::result::Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Response> {
    // Require a syntactically valid client bearer token and reject Git intent headers first.
    Dash::client_header(&headers)?;
    if uri.query().is_some() {
        return Err(Error::invalid());
    }
    if headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        != Some(ARTIFACT_BUNDLE_CONTENT_TYPE)
    {
        return Err(Error::invalid());
    }
    validate_artifact_name(&name).map_err(|_| Error::invalid())?;
    validate_artifact_version(&version).map_err(|_| Error::invalid())?;
    let site = site_header(&headers)?;

    let raw = body.map_err(|_| Error::limit())?;
    let (manifest, bodies) = decode_bundle(&raw).map_err(|_| Error::invalid())?;

    let auth_request = ArtifactAuthRequest {
        site,
        artifact: name.clone(),
        version: version.clone(),
        publish_last: manifest.publish_last.clone(),
    };
    let decision = state
        .dash
        .authorize_artifact(&headers, &auth_request)
        .await?;

    let r2 = state.artifact_provider.as_deref().ok_or_else(unconfigured)?;

    // 1. Atomically claim the canonical manifest lock before touching any asset key.
    let canonical_manifest = manifest.canonical_json().map_err(|_| Error::invalid())?;
    let manifest_sha = sha256_hex(&canonical_manifest);
    match r2
        .put_if_none_match(
            &decision.manifest_key,
            "application/json",
            None,
            &manifest_sha,
            canonical_manifest,
        )
        .await?
    {
        ConditionalPut::Created => {}
        ConditionalPut::PreconditionFailed => {
            let Some(existing_bytes) = r2
                .get_bytes(&decision.manifest_key, MAX_ARTIFACT_MANIFEST_BYTES as u64)
                .await?
            else {
                return Err(Error::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "provider_unavailable",
                    "transfer",
                    "Object storage is unavailable",
                ));
            };
            let existing = ArtifactManifest::parse_json(&existing_bytes).map_err(|_| {
                artifact_conflict(
                    "artifact_conflict",
                    "Stored artifact manifest is invalid or incompatible",
                )
            })?;
            if existing != manifest {
                return Err(artifact_conflict(
                    "artifact_conflict",
                    "Artifact version is already bound to a different inventory",
                ));
            }
        }
    }

    // 2. Inspect the complete release prefix.
    let release_url = decision.release_url();
    let existing_keys = r2.list_prefix(&decision.prefix).await?;
    let mut expected_by_path: BTreeMap<&str, (&ArtifactFile, &[u8])> = BTreeMap::new();
    for (file, content) in manifest.files.iter().zip(bodies.iter()) {
        expected_by_path.insert(file.path.as_str(), (file, content.as_slice()));
    }

    let mut verified_existing = BTreeSet::new();
    for full_key in &existing_keys {
        let Some(rel) = full_key.strip_prefix(&decision.prefix) else {
            return Err(artifact_conflict(
                "artifact_unexpected_key",
                "Release prefix contains unknown objects",
            ));
        };
        if rel == manifest.publish_last {
            return Err(already_published(release_url));
        }
        let Some((expected_file, _)) = expected_by_path.get(rel) else {
            return Err(artifact_conflict(
                "artifact_unexpected_key",
                "Release prefix contains unknown objects",
            ));
        };
        let Some(stored) = r2.get_bytes(full_key, expected_file.size).await? else {
            return Err(artifact_conflict(
                "artifact_corrupted_storage",
                "Existing storage object disappeared during verification",
            ));
        };
        verify_stored(&stored, expected_file)?;
        verified_existing.insert(rel.to_owned());
    }

    // 3. Upload missing non-final assets unconditionally guarded by If-None-Match: *.
    let mut marker: Option<(&ArtifactFile, &[u8])> = None;
    for (file, content) in manifest.files.iter().zip(bodies.iter()) {
        if file.path == manifest.publish_last {
            marker = Some((file, content.as_slice()));
            continue;
        }
        if verified_existing.contains(&file.path) {
            continue;
        }
        let key = format!("{}{}", decision.prefix, file.path);
        match r2
            .put_if_none_match(
                &key,
                &file.content_type,
                Some(IMMUTABLE_CACHE_CONTROL),
                &file.sha256,
                content.clone(),
            )
            .await?
        {
            ConditionalPut::Created => {}
            ConditionalPut::PreconditionFailed => {
                let Some(stored) = r2.get_bytes(&key, file.size).await? else {
                    return Err(artifact_conflict(
                        "artifact_conflict",
                        "Conflicting object could not be verified",
                    ));
                };
                verify_stored(&stored, file)?;
            }
        }
    }

    // 4. Write the release marker last.
    let (marker_file, marker_bytes) = marker.ok_or_else(Error::invalid)?;
    let marker_key = format!("{}{}", decision.prefix, marker_file.path);
    match r2
        .put_if_none_match(
            &marker_key,
            &marker_file.content_type,
            Some(IMMUTABLE_CACHE_CONTROL),
            &marker_file.sha256,
            marker_bytes.to_vec(),
        )
        .await?
    {
        ConditionalPut::Created => {}
        ConditionalPut::PreconditionFailed => {
            return Err(already_published(release_url));
        }
    }

    let response = ArtifactPublishResponse {
        artifact: name,
        version,
        url: release_url,
        publish_last: manifest.publish_last,
        files: manifest.files,
    };
    Ok((StatusCode::OK, Json(response)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        authenticated_uploads::router,
        provider::{ArtifactConfiguration, Provider},
        storage,
        upload_sessions::Sessions,
    };
    use axum::{
        body::{to_bytes, Body as AxumBody},
        extract::Request,
        response::Response as AxumResponse,
        routing::post,
        Router,
    };
    use deploy_core::artifact::{encode_bundle, ArtifactAuthDecision};
    use std::sync::Mutex;
    use tokio::task::JoinHandle;

    const SECRET: &str = "synthetic-service-secret-longer-than-32-characters";
    const R2_ACCESS: &str = "SYNTHETIC_R2_ACCESS";
    const R2_SECRET: &str = "synthetic-r2-secret";

    #[derive(Default)]
    struct R2Fixture {
        objects: BTreeMap<String, Vec<u8>>,
        put_order: Vec<String>,
        fail_on_key: Option<String>,
        page_size: usize,
    }

    #[derive(Default)]
    struct DashFixture {
        deny: bool,
        reserved: bool,
        token: String,
    }

    async fn start_r2(state: Arc<Mutex<R2Fixture>>) -> (Provider, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(move |State(st): State<Arc<Mutex<R2Fixture>>>, req: Request| async move {
                let (parts, body) = req.into_parts();
                let body = to_bytes(body, 4 * 1024 * 1024).await.unwrap();
                let path = parts.uri.path().to_owned();
                if path == "/r2-bucket" && parts.method == axum::http::Method::GET {
                    let parsed = reqwest::Url::parse(&format!("http://localhost{}", parts.uri)).unwrap();
                    let query: BTreeMap<String, String> = parsed
                        .query_pairs()
                        .map(|(k, v)| (k.into_owned(), v.into_owned()))
                        .collect();
                    let prefix = query.get("prefix").cloned().unwrap_or_default();
                    let guard = st.lock().unwrap();
                    let matching: Vec<String> = guard
                        .objects
                        .keys()
                        .filter(|k| k.starts_with(&prefix))
                        .cloned()
                        .collect();
                    let page_size = if guard.page_size == 0 { usize::MAX } else { guard.page_size };
                    let start: usize = query
                        .get("continuation-token")
                        .and_then(|t| t.parse().ok())
                        .unwrap_or(0);
                    let end = (start + page_size).min(matching.len());
                    let truncated = end < matching.len();
                    let mut xml = String::from(r#"<?xml version="1.0"?><ListBucketResult>"#);
                    xml.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>"));
                    if truncated {
                        xml.push_str(&format!("<NextContinuationToken>{end}</NextContinuationToken>"));
                    }
                    for k in &matching[start..end] {
                        xml.push_str(&format!("<Contents><Key>{k}</Key></Contents>"));
                    }
                    xml.push_str("</ListBucketResult>");
                    return AxumResponse::builder()
                        .status(200)
                        .header("content-type", "application/xml")
                        .body(AxumBody::from(xml))
                        .unwrap();
                }
                let key = path.strip_prefix("/r2-bucket/").unwrap().to_owned();
                match parts.method {
                    axum::http::Method::PUT => {
                        assert_eq!(parts.headers["if-none-match"], "*");
                        assert!(!parts.headers.contains_key("x-amz-acl"));
                        let mut guard = st.lock().unwrap();
                        if guard.fail_on_key.as_deref() == Some(key.as_str()) {
                            return AxumResponse::builder()
                                .status(503)
                                .body(AxumBody::empty())
                                .unwrap();
                        }
                        if guard.objects.contains_key(&key) {
                            return AxumResponse::builder()
                                .status(412)
                                .body(AxumBody::empty())
                                .unwrap();
                        }
                        guard.put_order.push(key.clone());
                        guard.objects.insert(key, body.to_vec());
                        AxumResponse::builder()
                            .status(200)
                            .body(AxumBody::empty())
                            .unwrap()
                    }
                    axum::http::Method::GET => {
                        let guard = st.lock().unwrap();
                        match guard.objects.get(&key) {
                            Some(data) => AxumResponse::builder()
                                .status(200)
                                .body(AxumBody::from(data.clone()))
                                .unwrap(),
                            None => AxumResponse::builder()
                                .status(404)
                                .body(AxumBody::empty())
                                .unwrap(),
                        }
                    }
                    _ => AxumResponse::builder()
                        .status(405)
                        .body(AxumBody::empty())
                        .unwrap(),
                }
            })
            .with_state(state);
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let provider = Provider::from_artifact_environment(
            ArtifactConfiguration {
                artifact_provider_endpoint: Some(format!("http://{addr}")),
                artifact_provider_bucket: Some("r2-bucket".into()),
                artifact_provider_region: Some("auto".into()),
                artifact_provider_ca_file: None,
            },
            |name| match name {
                "TAKEOFF_ARTIFACT_PROVIDER_ACCESS_KEY" => Ok(R2_ACCESS.into()),
                "TAKEOFF_ARTIFACT_PROVIDER_SECRET_KEY" => Ok(R2_SECRET.into()),
                _ => Err(std::env::VarError::NotPresent),
            },
        )
        .unwrap()
        .unwrap();
        (provider, handle)
    }

    async fn start_dash(state: Arc<Mutex<DashFixture>>) -> (String, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/api/v1/artifacts/authorize",
                post(
                    |State(st): State<Arc<Mutex<DashFixture>>>,
                     headers: HeaderMap,
                     Json(req): Json<ArtifactAuthRequest>| async move {
                        let guard = st.lock().unwrap();
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some(&format!("Bearer {}", guard.token))
                        {
                            return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})));
                        }
                        if guard.deny {
                            return (StatusCode::FORBIDDEN, Json(serde_json::json!({})));
                        }
                        if guard.reserved {
                            return (StatusCode::CONFLICT, Json(serde_json::json!({})));
                        }
                        let decision = ArtifactAuthDecision {
                            site: req.site,
                            artifact: req.artifact.clone(),
                            version: req.version.clone(),
                            prefix: format!("{}/{}/", req.artifact, req.version),
                            manifest_key: format!("_manifests/{}/{}.json", req.artifact, req.version),
                            public_base_url: "https://themes.fixture.invalid/".into(),
                            publish_last: req.publish_last,
                        };
                        (StatusCode::OK, Json(serde_json::to_value(decision).unwrap()))
                    },
                ),
            )
            .with_state(state);
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, handle)
    }

    fn make_bundle(files: &[(&str, &[u8], &str)], publish_last: &str) -> Vec<u8> {
        let mut entries: Vec<(ArtifactFile, &[u8])> = files
            .iter()
            .map(|(p, b, ct)| {
                (
                    ArtifactFile {
                        path: (*p).into(),
                        size: b.len() as u64,
                        sha256: sha256_hex(b),
                        content_type: (*ct).into(),
                    },
                    *b,
                )
            })
            .collect();
        entries.sort_by(|a, b| a.0.path.cmp(&b.0.path));
        let manifest = ArtifactManifest::new(
            publish_last.into(),
            entries.iter().map(|(f, _)| f.clone()).collect(),
        )
        .unwrap();
        let bodies: Vec<&[u8]> = entries.iter().map(|(_, b)| *b).collect();
        encode_bundle(&manifest, &bodies).unwrap()
    }

    async fn spawn_daemon(
        dash_origin: &str,
        r2: Option<Arc<Provider>>,
    ) -> (String, tempfile::TempDir, JoinHandle<()>) {
        let dir = tempfile::tempdir().unwrap();
        let root = storage::directory(&dir.path().join("root")).unwrap();
        let sites = storage::directory(&dir.path().join("sites")).unwrap();
        let sessions = Sessions::open(&root, &sites, crate::limits::Limits::default()).unwrap();
        let spaces = Arc::new(
            Provider::from_environment(crate::provider::test_configuration(), crate::provider::test_environment)
                .unwrap(),
        );
        let boundary = Arc::new(Boundary {
            dash: Dash::new(dash_origin, SECRET, None).unwrap(),
            sessions,
            provider: spaces,
            artifact_provider: r2,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = router(boundary, 4096);
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, dir, handle)
    }

    #[tokio::test]
    async fn resumes_after_interruption_writes_marker_last_and_rejects_repeat_and_conflicts() {
        let r2_state = Arc::new(Mutex::new(R2Fixture {
            fail_on_key: Some("pfly-theme/v1.0.1/assets/themes/index.json".into()),
            page_size: 1,
            ..Default::default()
        }));
        let (r2, _r2_h) = start_r2(r2_state.clone()).await;
        let r2 = Arc::new(r2);
        let dash_state = Arc::new(Mutex::new(DashFixture {
            token: "owner-token".into(),
            ..Default::default()
        }));
        let (dash_origin, _dash_h) = start_dash(dash_state.clone()).await;

        let bundle = make_bundle(
            &[
                ("assets/other/index.json", b"{\"other\":1}", "application/json"),
                ("assets/themes/index.json", b"{\"pfly\":1}", "application/json"),
                ("theme.tar.gz", b"gzip-archive", "application/gzip"),
            ],
            "theme.tar.gz",
        );

        let (origin, _dir1, daemon1) = spawn_daemon(&dash_origin, Some(r2.clone())).await;
        let client = reqwest::Client::new();

        // First attempt fails halfway after uploading manifest + assets/other/index.json.
        let first = client
            .post(format!("{origin}/v1/artifacts/pfly-theme/v1.0.1"))
            .bearer_auth("owner-token")
            .header("x-takeoff-site", "pfly")
            .header("content-type", ARTIFACT_BUNDLE_CONTENT_TYPE)
            .body(bundle.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::SERVICE_UNAVAILABLE);
        {
            let guard = r2_state.lock().unwrap();
            assert!(guard.objects.contains_key("_manifests/pfly-theme/v1.0.1.json"));
            assert!(guard.objects.contains_key("pfly-theme/v1.0.1/assets/other/index.json"));
            assert!(!guard.objects.contains_key("pfly-theme/v1.0.1/theme.tar.gz"));
        }

        // Restart daemon; a competing inventory must fail with 409 and zero writes.
        daemon1.abort();
        r2_state.lock().unwrap().fail_on_key = None;
        let (origin2, _dir2, _daemon2) = spawn_daemon(&dash_origin, Some(r2.clone())).await;
        let competing = make_bundle(
            &[
                ("assets/other/index.json", b"{\"other\":999}", "application/json"),
                ("theme.tar.gz", b"other-archive", "application/gzip"),
            ],
            "theme.tar.gz",
        );
        let puts_before = r2_state.lock().unwrap().put_order.len();
        let conflict = client
            .post(format!("{origin2}/v1/artifacts/pfly-theme/v1.0.1"))
            .bearer_auth("owner-token")
            .header("x-takeoff-site", "pfly")
            .header("content-type", ARTIFACT_BUNDLE_CONTENT_TYPE)
            .body(competing)
            .send()
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(r2_state.lock().unwrap().put_order.len(), puts_before);

        // Resume with the original bundle: only the missing asset and marker are written, marker last.
        let resumed = client
            .post(format!("{origin2}/v1/artifacts/pfly-theme/v1.0.1"))
            .bearer_auth("owner-token")
            .header("x-takeoff-site", "pfly")
            .header("content-type", ARTIFACT_BUNDLE_CONTENT_TYPE)
            .body(bundle.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resumed.status(), StatusCode::OK);
        let reply: ArtifactPublishResponse = resumed.json().await.unwrap();
        assert_eq!(reply.url, "https://themes.fixture.invalid/pfly-theme/v1.0.1/");
        assert_eq!(
            r2_state.lock().unwrap().put_order,
            vec![
                "_manifests/pfly-theme/v1.0.1.json",
                "pfly-theme/v1.0.1/assets/other/index.json",
                "pfly-theme/v1.0.1/assets/themes/index.json",
                "pfly-theme/v1.0.1/theme.tar.gz",
            ]
        );

        // Repeat publication returns 409 with release URL and zero writes.
        let puts_after = r2_state.lock().unwrap().put_order.len();
        let repeat = client
            .post(format!("{origin2}/v1/artifacts/pfly-theme/v1.0.1"))
            .bearer_auth("owner-token")
            .header("x-takeoff-site", "pfly")
            .header("content-type", ARTIFACT_BUNDLE_CONTENT_TYPE)
            .body(bundle)
            .send()
            .await
            .unwrap();
        assert_eq!(repeat.status(), StatusCode::CONFLICT);
        let body: serde_json::Value = repeat.json().await.unwrap();
        assert_eq!(body["error"]["code"], "artifact_already_published");
        assert_eq!(
            body["error"]["details"]["url"],
            "https://themes.fixture.invalid/pfly-theme/v1.0.1/"
        );
        assert_eq!(r2_state.lock().unwrap().put_order.len(), puts_after);
    }

    #[tokio::test]
    async fn rejects_corrupted_storage_unknown_keys_and_unconfigured_r2() {
        let r2_state = Arc::new(Mutex::new(R2Fixture {
            page_size: 1,
            ..Default::default()
        }));
        let (r2, _r2_h) = start_r2(r2_state.clone()).await;
        let r2 = Arc::new(r2);
        let dash_state = Arc::new(Mutex::new(DashFixture {
            token: "owner-token".into(),
            ..Default::default()
        }));
        let (dash_origin, _dash_h) = start_dash(dash_state.clone()).await;

        let bundle = make_bundle(
            &[
                ("assets/pfly.css", b"body{}", "text/css"),
                ("theme.tar.gz", b"gzip-archive", "application/gzip"),
            ],
            "theme.tar.gz",
        );

        // Unconfigured R2 never falls back to Spaces.
        let (origin_no_r2, _d0, _h0) = spawn_daemon(&dash_origin, None).await;
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{origin_no_r2}/v1/artifacts/pfly-theme/v1.0.2"))
            .bearer_auth("owner-token")
            .header("x-takeoff-site", "pfly")
            .header("content-type", ARTIFACT_BUNDLE_CONTENT_TYPE)
            .body(bundle.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Unknown key on a later listing page blocks publication with zero asset writes.
        {
            let mut guard = r2_state.lock().unwrap();
            guard.objects.insert("pfly-theme/v1.0.2/assets/pfly.css".into(), b"body{}".to_vec());
            guard.objects.insert("pfly-theme/v1.0.2/assets/stray.js".into(), b"stray".to_vec());
        }
        let (origin, _d1, _h1) = spawn_daemon(&dash_origin, Some(r2.clone())).await;
        let stray_resp = client
            .post(format!("{origin}/v1/artifacts/pfly-theme/v1.0.2"))
            .bearer_auth("owner-token")
            .header("x-takeoff-site", "pfly")
            .header("content-type", ARTIFACT_BUNDLE_CONTENT_TYPE)
            .body(bundle.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(stray_resp.status(), StatusCode::CONFLICT);
        assert!(!r2_state.lock().unwrap().objects.contains_key("pfly-theme/v1.0.2/theme.tar.gz"));

        // Corrupted existing asset blocks publication without overwriting.
        {
            let mut guard = r2_state.lock().unwrap();
            guard.objects.clear();
            guard.objects.insert("pfly-theme/v1.0.3/assets/pfly.css".into(), b"CORRUPT".to_vec());
        }
        let corrupt_resp = client
            .post(format!("{origin}/v1/artifacts/pfly-theme/v1.0.3"))
            .bearer_auth("owner-token")
            .header("x-takeoff-site", "pfly")
            .header("content-type", ARTIFACT_BUNDLE_CONTENT_TYPE)
            .body(bundle)
            .send()
            .await
            .unwrap();
        assert_eq!(corrupt_resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            r2_state.lock().unwrap().objects["pfly-theme/v1.0.3/assets/pfly.css"],
            b"CORRUPT"
        );
        assert!(!r2_state.lock().unwrap().objects.contains_key("pfly-theme/v1.0.3/theme.tar.gz"));
    }
}
