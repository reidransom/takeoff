use super::*;
use axum::routing::post;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    os::unix::fs::symlink,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
};
use tokio::task::JoinHandle;

const SECRET: &str = "synthetic-service-secret-longer-than-32-characters";
struct Policy {
    denied: AtomicBool,
    generation: AtomicU64,
    profile: Mutex<String>,
    fault: Mutex<Option<(StatusCode, String)>>,
    seen: Mutex<Vec<(HeaderMap, Value)>>,
    publication: Mutex<Option<Value>>,
    ack_reads: AtomicU64,
    root: std::path::PathBuf,
    hook_fault: Mutex<Option<String>>,
    hook_seen: Mutex<Vec<Value>>,
}
struct Fixture {
    directory: tempfile::TempDir,
    policy: Arc<Policy>,
    dash_origin: String,
    _dash: JoinHandle<()>,
    boundary: Arc<Boundary>,
    origin: String,
    server: JoinHandle<()>,
    client: reqwest::Client,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        self._dash.abort();
        let root = storage::directory(self.directory.path()).unwrap();
        for name in ["staging", "sessions"] {
            let _ = storage::handoff::remove_sealed_tree(&root, name);
        }
    }
}
async fn authorize(
    State(policy): State<Arc<Policy>>,
    Path(site): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assert_eq!(headers["x-takeoff-service-id"], "test-daemon");
    assert_eq!(
        headers["x-takeoff-service-authorization"],
        format!("Bearer {SECRET}")
    );
    assert!(headers.get("x-client-untrusted").is_none());
    assert!(!body.to_string().contains("Bearer"));
    policy
        .seen
        .lock()
        .unwrap()
        .push((headers.clone(), body.clone()));
    if let Some((status, body)) = &*policy.fault.lock().unwrap() {
        return (*status, body.clone()).into_response();
    }
    if policy.denied.load(Ordering::SeqCst) || headers["authorization"] == "Bearer invalid" {
        return (StatusCode::UNAUTHORIZED,Json(json!({"version":1,"error":{"code":"invalid_token","stage":"authorization","message":"Invalid client credential","details":{}}}))).into_response();
    }
    let user_id = if headers["authorization"] == "Bearer another-owner" {
        2
    } else {
        1
    };
    Json(json!({"version":1,"user_id":user_id,"website_id":if site == "example" {3}else{4},"website":site,"target":body["target"],"action":body["action"],"upload_id":body["upload_id"],"expected_generation":policy.generation.load(Ordering::SeqCst),"token_expires_at":"2026-11-12T21:02:03.123456Z","storage_policy":{"provider_profile":policy.profile.lock().unwrap().clone(),"environment":"test","asset_prefix":format!("{site}/test/assets-rev/"),"cdn_base_url":"http://127.0.0.1:9","handoff_namespace":"takeoff-v1"}})).into_response()
}
async fn publication(State(policy): State<Arc<Policy>>, headers: HeaderMap) -> Response {
    assert!(!headers.contains_key("authorization"));
    assert_eq!(headers["x-takeoff-service-id"], "test-daemon");
    assert_eq!(
        headers["x-takeoff-service-authorization"],
        format!("Bearer {SECRET}")
    );
    policy.ack_reads.fetch_add(1, Ordering::SeqCst);
    match policy.publication.lock().unwrap().clone() {
        Some(value) => Json(value).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
async fn hook(
    State(policy): State<Arc<Policy>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assert_eq!(headers["x-takeoff-service-id"], "test-daemon");
    assert_eq!(
        headers["x-takeoff-service-authorization"],
        format!("Bearer {SECRET}")
    );
    assert_eq!(headers["authorization"], "Bearer owner-token");
    assert!(!body.to_string().contains("owner-token"));
    let event = body["event"].as_str().unwrap();
    let root = policy
        .root
        .join("sessions")
        .join(body["upload_id"].as_str().unwrap())
        .join("payload");
    if event != "files.post_upload" {
        assert!(
            !root.exists(),
            "veto hooks precede actual payload allocation"
        );
    } else {
        for entry in body["data"]["files"].as_array().unwrap() {
            if entry["role"] == "asset" {
                continue;
            }
            let path = root
                .join(entry["role"].as_str().unwrap())
                .join(entry["path"].as_str().unwrap());
            let bytes = std::fs::read(path).unwrap();
            assert_eq!(entry["size"], bytes.len());
            assert_eq!(entry["sha256"], format!("{:x}", Sha256::digest(&bytes)));
        }
    }
    policy.hook_seen.lock().unwrap().push(body.clone());
    if policy.hook_fault.lock().unwrap().as_deref() == Some(event) {
        let stage = match event {
            "site.pre_upload" => "pre_site",
            "files.pre_upload" => "pre_files",
            _ => "post_files",
        };
        return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"version":1,"error":{"code":"hook_rejected","stage":stage,"message":"An upload precondition was rejected","details":{"reason":"upload_rejected"}}}))).into_response();
    }
    Json(json!({"version":1,"event_id":body["event_id"],"decision":"allow"})).into_response()
}
async fn ready() -> Response {
    // This transfer-only fixture has no publisher. A missing response must be
    // visible as unknown, never upload-only publication success.
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}
impl Fixture {
    async fn new(limits: crate::limits::Limits) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let policy = Arc::new(Policy {
            denied: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            profile: Mutex::new("local".into()),
            fault: Mutex::new(None),
            seen: Mutex::new(vec![]),
            publication: Mutex::new(None),
            ack_reads: AtomicU64::new(0),
            root: directory.path().to_path_buf(),
            hook_fault: Mutex::new(None),
            hook_seen: Mutex::new(vec![]),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dash_origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/api/v2/websites/{site}/takeoff/authorize", post(authorize))
            .route("/api/v2/websites/{site}/takeoff/events", post(hook))
            .route("/api/v2/websites/{site}/takeoff/site-ready", post(ready))
            .route(
                "/api/v2/websites/{site}/takeoff/publications/{operation}",
                axum::routing::get(publication),
            )
            .with_state(policy.clone());
        let dash = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = storage::directory(directory.path()).unwrap();
        let sessions = Sessions::open(&root, limits, "test-daemon").unwrap();
        let boundary = Arc::new(Boundary {
            dash: Dash::new(
                &dash_origin,
                "test-daemon",
                SECRET,
                "local",
                "takeoff-v1",
                None,
            )
            .unwrap(),
            sessions,
            provider: Arc::new(
                crate::provider::Provider::from_configuration(crate::provider::test_configuration(
                    directory.path(),
                ))
                .unwrap(),
            ),
        });
        let (origin, server) = serve(boundary.clone()).await;
        Self {
            directory,
            policy,
            dash_origin,
            _dash: dash,
            boundary,
            origin,
            server,
            client: reqwest::Client::new(),
        }
    }
    fn url(&self, path: &str) -> String {
        format!("{}/v1/websites/example/uploads{path}", self.origin)
    }
    async fn create(&self) -> Value {
        let response = self
            .client
            .post(self.url(""))
            .bearer_auth("owner-token")
            .header("x-client-untrusted", "not forwarded")
            .json(&request())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        response.json().await.unwrap()
    }
    async fn restart(&mut self) {
        self.server.abort();
        let root = storage::directory(self.directory.path()).unwrap();
        let sessions =
            Sessions::open(&root, self.boundary.sessions.limits.clone(), "test-daemon").unwrap();
        self.boundary = Arc::new(Boundary {
            dash: Dash::new(
                &self.dash_origin,
                "test-daemon",
                SECRET,
                "local",
                "takeoff-v1",
                None,
            )
            .unwrap(),
            sessions,
            provider: self.boundary.provider.clone(),
        });
        (self.origin, self.server) = serve(self.boundary.clone()).await;
    }
}
async fn serve(boundary: Arc<Boundary>) -> (String, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = router(boundary, 4096);
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (origin, server)
}
fn request() -> Value {
    json!({"version":1,"target":"live","files":[{"role":"public","path":"index.html","size":3,"sha256":format!("{:x}",Sha256::digest(b"abc"))},{"role":"private","path":"_emails/receipt.html","size":3,"sha256":format!("{:x}",Sha256::digest(b"def"))}]})
}
async fn code(response: reqwest::Response, status: StatusCode, code: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        code
    );
}
#[tokio::test]
async fn mixed_upload_restarts_without_credentials_and_reauthorizes_every_write() {
    let mut f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    for (path, bytes) in [
        ("public/index.html", "abc"),
        ("private/_emails/receipt.html", "def"),
    ] {
        assert_eq!(
            f.client
                .put(f.url(&format!("/{id}/files/{path}")))
                .bearer_auth("owner-token")
                .body(bytes)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    let record = std::fs::read(
        f.directory
            .path()
            .join(format!("sessions/{id}/record.json")),
    )
    .unwrap();
    assert!(!String::from_utf8_lossy(&record).contains("owner-token"));
    assert!(!String::from_utf8_lossy(&record).contains(SECRET));
    assert_eq!(
        std::fs::read(f.directory.path().join(format!(
            "sessions/{id}/payload/private/_emails/receipt.html"
        )))
        .unwrap(),
        b"def"
    );
    f.restart().await;
    code(
        f.client.get(f.url(&format!("/{id}"))).send().await.unwrap(),
        StatusCode::UNAUTHORIZED,
        "invalid_token",
    )
    .await;
    let resumed: Value = f
        .client
        .get(f.url(&format!("/{id}")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed["received"].as_array().unwrap().len(), 2);
    assert_eq!(resumed["operation_id"], created["operation_id"]);
    assert_eq!(resumed["reserved_bytes"], 12);
    f.policy.denied.store(true, Ordering::SeqCst);
    code(
        f.client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap(),
        StatusCode::UNAUTHORIZED,
        "invalid_token",
    )
    .await;
    assert_eq!(
        f.policy.seen.lock().unwrap().last().unwrap().1["action"],
        "upload"
    );
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer owner-token".parse().unwrap());
    assert!(f
        .boundary
        .authorize_bound(&headers, &session, Action::Publish)
        .await
        .is_err());
    assert_eq!(
        f.policy.seen.lock().unwrap().last().unwrap().1["action"],
        "publish"
    );
}
#[tokio::test]
async fn ownership_generation_policy_and_integrity_are_enforced() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    code(
        f.client
            .get(f.url(&format!("/{id}")))
            .bearer_auth("another-owner")
            .send()
            .await
            .unwrap(),
        StatusCode::NOT_FOUND,
        "upload_not_found",
    )
    .await;
    code(
        f.client
            .get(format!("{}/v1/websites/other/uploads/{id}", f.origin))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap(),
        StatusCode::NOT_FOUND,
        "upload_not_found",
    )
    .await;
    code(
        f.client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("bad")
            .send()
            .await
            .unwrap(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "integrity_failed",
    )
    .await;
    f.policy.generation.store(1, Ordering::SeqCst);
    assert_eq!(
        f.client
            .get(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    code(
        f.client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap(),
        StatusCode::CONFLICT,
        "generation_conflict",
    )
    .await;
    f.policy.generation.store(0, Ordering::SeqCst);
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let mut decision:Authorization = serde_json::from_value(json!({"version":1,"user_id":1,"website_id":3,"website":"example","target":"live","action":"publish","upload_id":id,"expected_generation":0,"token_expires_at":null,"storage_policy":session.binding.storage_policy})).unwrap();
    decision.storage_policy.environment = "changed".into();
    assert_eq!(
        session
            .binding
            .check(&decision, Action::Publish)
            .err()
            .unwrap()
            .body
            .code,
        "policy_changed"
    );
}
#[tokio::test]
async fn rejects_untrusted_headers_and_malformed_or_unavailable_authorizer() {
    let f = Fixture::new(Default::default()).await;
    for header in [
        "x-takeoff-service-id",
        "x-takeoff-service-authorization",
        "x-takeoff-service-callback",
    ] {
        code(
            f.client
                .post(f.url(""))
                .bearer_auth("owner-token")
                .header(header, "forged")
                .json(&request())
                .send()
                .await
                .unwrap(),
            StatusCode::UNAUTHORIZED,
            "invalid_service",
        )
        .await;
    }
    assert!(f.policy.seen.lock().unwrap().is_empty());
    code(
        f.client
            .post(f.url(""))
            .bearer_auth("invalid")
            .json(&request())
            .send()
            .await
            .unwrap(),
        StatusCode::UNAUTHORIZED,
        "invalid_token",
    )
    .await;
    for (status, body) in [
        (StatusCode::OK, "{}".into()),
        (StatusCode::OK, "{\"version\":1,\"version\":1}".into()),
        (StatusCode::FOUND, "redirect".into()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "private diagnostics".into(),
        ),
        (StatusCode::OK, "x".repeat(65537)),
    ] {
        *f.policy.fault.lock().unwrap() = Some((status, body));
        code(
            f.client
                .post(f.url(""))
                .bearer_auth("owner-token")
                .json(&request())
                .send()
                .await
                .unwrap(),
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization_unavailable",
        )
        .await;
    }
    *f.policy.fault.lock().unwrap() = None;
    *f.policy.profile.lock().unwrap() = "unknown-profile".into();
    code(
        f.client
            .post(f.url(""))
            .bearer_auth("owner-token")
            .json(&request())
            .send()
            .await
            .unwrap(),
        StatusCode::SERVICE_UNAVAILABLE,
        "authorization_unavailable",
    )
    .await;
    f._dash.abort();
    code(
        f.client
            .post(f.url(""))
            .bearer_auth("owner-token")
            .json(&request())
            .send()
            .await
            .unwrap(),
        StatusCode::SERVICE_UNAVAILABLE,
        "authorization_unavailable",
    )
    .await;
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
}
#[tokio::test]
async fn durable_reservations_hold_until_failed_cleanup_completes() {
    let mut f = Fixture::new(crate::limits::Limits {
        max_temporary_bytes: 12,
        ..Default::default()
    })
    .await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let payload = f.directory.path().join(format!("sessions/{id}/payload"));
    // Substitution of the payload root blocks cleanup and must not free quota.
    let outside = f.directory.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("protected"), b"protected").unwrap();
    symlink(&outside, &payload).unwrap();
    code(
        f.client
            .delete(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "storage_unavailable",
    )
    .await;
    let root = storage::directory(f.directory.path()).unwrap();
    // Unsafe evidence fails startup closed instead of freeing quota.
    assert!(Sessions::open(&root, f.boundary.sessions.limits.clone(), "test-daemon").is_err());
    std::fs::remove_file(&payload).unwrap();
    std::fs::create_dir(&payload).unwrap();
    std::fs::write(payload.join("leftover"), b"abc").unwrap();
    f.restart().await;
    code(
        f.client
            .post(f.url(""))
            .bearer_auth("owner-token")
            .json(&request())
            .send()
            .await
            .unwrap(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "upload_limit",
    )
    .await;
    assert_eq!(
        std::fs::read(outside.join("protected")).unwrap(),
        b"protected"
    );
    f.boundary.cleanup_once().await;
    assert!(!payload.exists());
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    assert_eq!(session.record.read().await.reserved_bytes, 0);
    f.create().await;
}
#[tokio::test]
async fn cancellation_interrupts_a_stalled_stream_and_releases_only_after_drain() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let (send, receive) = tokio::io::duplex(64);
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(receive));
    let boundary = f.boundary.clone();
    let id = id.to_owned();
    let writer = tokio::spawn(async move {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer owner-token".parse().unwrap());
        write(
            State(boundary),
            Path(("example".into(), id, "public".into(), "index.html".into())),
            headers,
            body,
        )
        .await
    });
    // The write gate is an event proving the stream began, not a timing sleep.
    while session.record.try_write().is_ok() {
        tokio::task::yield_now().await;
    }
    // New admission cannot hold the registry while waiting for this writer;
    // otherwise authenticated cancellation would be unable to find it.
    tokio::time::timeout(std::time::Duration::from_secs(3), f.create())
        .await
        .unwrap();
    f.boundary
        .sessions
        .close(&session, UploadState::Cancelled)
        .await
        .unwrap_or_else(|_| panic!("cancel failed"));
    assert_eq!(
        writer.await.unwrap().err().unwrap().body.code,
        "upload_expired"
    );
    drop(send);
    assert!(session.record.read().await.cleanup_complete);
}

#[tokio::test]
async fn restart_does_not_revive_expired_sessions_and_get_is_observational() {
    let mut f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    assert_eq!(
        f.client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let path = f
        .directory
        .path()
        .join(format!("sessions/{id}/record.json"));
    let mut stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    stored["expires_at"] = json!(upload_sessions::now() - 1);
    std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
    f.restart().await;
    let before = std::fs::read(&path).unwrap();
    let inspected: Value = f
        .client
        .get(f.url(&format!("/{id}")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(inspected["state"], "expired");
    assert_eq!(inspected["reserved_bytes"], 12);
    assert_eq!(before, std::fs::read(&path).unwrap());
    code(
        f.client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap(),
        StatusCode::GONE,
        "upload_expired",
    )
    .await;
    f.boundary.cleanup_once().await;
    assert!(!f
        .directory
        .path()
        .join(format!("sessions/{id}/payload"))
        .exists());
    let root = storage::directory(f.directory.path()).unwrap();
    assert!(Sessions::open(&root, Default::default(), "different-daemon").is_err());
}

#[tokio::test]
async fn mismatched_authorization_scope_never_grants_a_write() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let base = json!({"version":1,"user_id":1,"website_id":3,"website":"example","target":"live","action":"upload","upload_id":id,"expected_generation":0,"token_expires_at":null,"storage_policy":session.binding.storage_policy});
    for (field, value) in [
        ("website", json!("other")),
        ("target", json!("staging")),
        ("action", json!("inspect")),
        ("upload_id", json!(upload_sessions::uuid())),
        ("user_id", json!(0)),
        ("version", json!(2)),
    ] {
        let mut reply = base.clone();
        reply[field] = value;
        *f.policy.fault.lock().unwrap() = Some((StatusCode::OK, reply.to_string()));
        code(
            f.client
                .put(f.url(&format!("/{id}/files/public/index.html")))
                .bearer_auth("owner-token")
                .body("abc")
                .send()
                .await
                .unwrap(),
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization_unavailable",
        )
        .await;
    }
    assert!(session
        .received(&*session.record.read().await)
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn framework_rejections_are_safe_versioned_errors_and_v0_is_unreachable() {
    let f = Fixture::new(Default::default()).await;
    code(
        f.client
            .post(f.url(""))
            .bearer_auth("owner-token")
            .header("content-type", "application/json")
            .body("x".repeat(4097))
            .send()
            .await
            .unwrap(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "upload_limit",
    )
    .await;
    for endpoint in [
        "inspect",
        "plan",
        "gc",
        "plans/old",
        "plans/old/finalize",
        "s3/object/old",
        "multipart/complete",
    ] {
        code(
            f.client
                .post(format!("{}/v0/{endpoint}", f.origin))
                .json(&request())
                .send()
                .await
                .unwrap(),
            StatusCode::NOT_FOUND,
            "upload_not_found",
        )
        .await;
    }
    code(
        f.client
            .post(f.url(""))
            .bearer_auth("owner-token")
            .header("content-type", "application/json")
            .body(r#"{"version":1,"version":1,"target":"live","files":[]}"#)
            .send()
            .await
            .unwrap(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
}

mod hooks_tests;
mod transfer_tests;

#[tokio::test]
async fn unix_listener_rejects_every_legacy_endpoint() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let f = Fixture::new(Default::default()).await;
    let path = f.directory.path().join("boundary.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let app = router(f.boundary.clone(), 4096);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for endpoint in [
        "inspect",
        "plan",
        "gc",
        "plans/old",
        "plans/old/finalize",
        "s3/object/old",
        "multipart/complete",
    ] {
        let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
        stream.write_all(format!("POST /v0/{endpoint} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(
            response.starts_with("HTTP/1.1 404"),
            "{endpoint}: {response}"
        );
    }
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
    server.abort();
}
