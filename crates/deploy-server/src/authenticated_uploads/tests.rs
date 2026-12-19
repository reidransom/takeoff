use super::*;
use crate::storage;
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
const GRANT: &str = "32317240-4c86-4a90-beb2-b2d5edf55617";
const OTHER_GRANT: &str = "14c3259d-5d7b-4c75-8546-fc1f03037a59";

#[derive(Default)]
struct Policy {
    task: AtomicBool,
    confirmed: AtomicBool,
    expiry: Mutex<Option<u64>>,
    pause_create: Mutex<Option<Arc<tokio::sync::Notify>>>,
    lose_create_response: AtomicBool,
    change_decision: Mutex<Option<(&'static str, Value)>>,
    bound_upload: Mutex<Option<Value>>,
    storage_policy: Mutex<Option<Value>>,
    denied: AtomicBool,
    generation: AtomicU64,
    fault: Mutex<Option<(StatusCode, String)>>,
    requests: Mutex<Vec<(String, HeaderMap)>>,
    seen: Mutex<Vec<Value>>,
    publication: Mutex<Option<Value>>,
    ack_reads: AtomicU64,
    token_checks: AtomicU64,
    selection: Mutex<Option<Value>>,
    publish_success: AtomicBool,
    publish_pending: AtomicBool,
    lose_publish_response: AtomicBool,
    publish_server_timing: Mutex<Option<String>>,
    retry_after_headers: Mutex<Vec<String>>,
    publishes: Mutex<Vec<Value>>,
    recoveries: Mutex<Vec<Value>>,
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
        for name in ["sites", "sessions"] {
            let _ = storage::sealing::remove_sealed_tree(&root, name);
        }
    }
}
impl Policy {
    fn invalid(&self, headers: &HeaderMap) -> bool {
        self.denied.load(Ordering::SeqCst) || headers["authorization"] == "Bearer invalid"
    }

    fn actions(&self) -> Vec<String> {
        self.seen.lock().unwrap().iter()
            .map(|request| request["action"].as_str().unwrap().to_owned())
            .collect()
    }

    fn assert_requests(&self, expected: &[&str]) {
        let requests = self.requests.lock().unwrap();
        assert_eq!(requests.iter().map(|(route, _)| route.as_str()).collect::<Vec<_>>(), expected);
        for (_, headers) in requests.iter() {
            assert_eq!(headers["authorization"], "Bearer owner-token");
        }
    }
}

fn denial(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({"version":1,"error":{
        "code":code,"stage":"authorization","message":"Access denied","details":{}
    }}))).into_response()
}

// Record every Dash call, including failed authentication and operation reads.
async fn record_request(
    State(policy): State<Arc<Policy>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let headers = request.headers();
    for key in ["authorization", "x-dash-service-authorization", "x-website-protocol-version"] {
        assert_eq!(headers.get_all(key).iter().count(), 1, "{key}");
    }
    assert_eq!(headers["x-website-protocol-version"], "1");
    assert_eq!(headers["x-dash-service-authorization"], format!("Bearer {SECRET}"));
    assert!(headers["authorization"].to_str().unwrap().starts_with("Bearer "));
    assert!(!headers.contains_key("x-r2ware-publish-intent"));
    assert!(!headers.contains_key("x-client-untrusted"));
    assert!(!headers.keys().any(|name| name.as_str().starts_with("x-dash-service-")
        && name != "x-dash-service-authorization"));
    if !request.uri().path().ends_with("/manifest") {
        assert!(request.uri().query().is_none());
    }
    policy.requests.lock().unwrap().push((
        format!("{} {}", request.method(), request.uri()), headers.clone(),
    ));
    let mut response = next.run(request).await;
    response.headers_mut().insert("cache-control", "private, no-store".parse().unwrap());
    response
}

async fn authenticate(State(policy): State<Arc<Policy>>, headers: HeaderMap) -> Response {
    policy.token_checks.fetch_add(1, Ordering::SeqCst);
    if policy.invalid(&headers) {
        denial(StatusCode::UNAUTHORIZED, "invalid_token")
    } else {
        StatusCode::NO_CONTENT.into_response()
    }
}

// The server committed the request but the response stream ended prematurely.
fn lost_response() -> Response {
    let stream = tokio_util::io::ReaderStream::new(&b"{"[..]);
    Response::builder()
        .header("content-length", "100")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn fingerprint(policy: &Value) -> String {
    // Dash hashes compact UTF-8 JSON with sorted keys.
    format!("{:x}", Sha256::digest(policy.to_string()))
}

async fn authorize(
    State(policy): State<Arc<Policy>>,
    Path(site): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    assert_eq!(headers["content-type"], "application/json");
    let body: Value = strict_json(&bytes).unwrap();
    let action = body["action"].as_str().unwrap();
    let storage_policy = policy.storage_policy.lock().unwrap().clone().unwrap_or_else(|| {
        json!({"environment":"test","cdn_base_url":format!("http://127.0.0.1:9/{site}/test/assets-rev/")})
    });
    let generation = policy.generation.load(Ordering::SeqCst);
    let digest = fingerprint(&storage_policy);
    let mut expected = json!({"version":1,"branch":"main","action":action});
    if action != "plan" {
        assert!(deploy_core::publication::canonical_uuid(body["upload_id"].as_str().unwrap()));
        expected["upload_id"] = body["upload_id"].clone();
    }
    match action {
        "create" => {
            expected["expected_generation"] = json!(generation);
            expected["policy_fingerprint"] = json!(digest);
        }
        "plan" | "inspect" | "upload" | "publish" | "recover" => {}
        other => panic!("unknown authorization action {other}"),
    }
    assert_eq!(body, expected);
    policy.seen.lock().unwrap().push(body.clone());
    if let Some((status, body)) = &*policy.fault.lock().unwrap() {
        return (*status, body.clone()).into_response();
    }
    if policy.invalid(&headers) {
        return denial(StatusCode::UNAUTHORIZED, "invalid_token");
    }
    // Deliberately return well-formed decisions for substitute credentials so
    // that a daemon skipping the durable binding check would accept them.
    let grant = match headers["authorization"].to_str().unwrap() {
        "Bearer other-task" => Some(OTHER_GRANT),
        "Bearer owner-token" if policy.task.load(Ordering::SeqCst) => Some(GRANT),
        _ => None,
    };
    if action == "create" {
        let gate = policy.pause_create.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.notified().await;
        }
    }
    if grant == Some(GRANT) {
        let mut bound = policy.bound_upload.lock().unwrap();
        match action {
            "plan" => {}
            "create" if bound.is_some() => return denial(StatusCode::CONFLICT, "identity_conflict"),
            "create" => *bound = Some(body["upload_id"].clone()),
            _ if bound.as_ref() != Some(&body["upload_id"]) => {
                return denial(StatusCode::FORBIDDEN, "deploy_forbidden")
            }
            "inspect" => {}
            _ if policy.publication.lock().unwrap().as_ref().is_some_and(|v| v["state"] == "committed")
                || matches!(action, "publish" | "recover") && !policy.confirmed.load(Ordering::SeqCst) => {
                return denial(StatusCode::FORBIDDEN, "deploy_forbidden")
            }
            _ => {}
        }
    }
    if action == "create" && policy.lose_create_response.load(Ordering::SeqCst) {
        return lost_response();
    }
    let user_id = if headers["authorization"] == "Bearer another-owner" { 2 } else { 1 };
    let expiry = policy.expiry.lock().unwrap().or_else(|| grant.map(|_| upload_sessions::now() + 600));
    let mut decision = json!({
        "version":1,"user_id":user_id,"website_id":if site == "example" {3}else{4},
        "website":site,"branch":body["branch"],"action":action,"upload_id":body["upload_id"],
        "grant_id":grant,"token_expires_at":expiry.map(timestamp),"expected_generation":generation,
        "storage_policy":storage_policy,"policy_fingerprint":digest,
    });
    if let Some((target, fields)) = &*policy.change_decision.lock().unwrap() {
        if action == *target {
            decision.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        }
    }
    Json(decision).into_response()
}
fn append_retry_after(policy: &Policy, response: &mut Response) {
    for raw in policy.retry_after_headers.lock().unwrap().iter() {
        response.headers_mut().append(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_str(raw).unwrap(),
        );
    }
}
async fn publication(
    State(policy): State<Arc<Policy>>,
    Path((site, operation)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer owner-token");
    assert_eq!(site, "example");
    policy.ack_reads.fetch_add(1, Ordering::SeqCst);
    match policy.publication.lock().unwrap().clone() {
        Some(value) => {
            assert_eq!(operation, value["operation_id"]);
            let mut response = Json(value).into_response();
            append_retry_after(&policy, &mut response);
            response
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
async fn ready(State(policy): State<Arc<Policy>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    assert_eq!(headers["authorization"], "Bearer owner-token");
    assert_eq!(body["version"], 1);
    assert_eq!(body["upload_id"], body["manifest"]["upload_id"]);
    assert_eq!(body.as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>(),
        ["branch", "expected_generation", "manifest", "manifest_id", "operation_id", "upload_id", "version"]);
    policy.publishes.lock().unwrap().push(body.clone());
    if !policy.publish_success.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let pending = policy.publish_pending.load(Ordering::SeqCst);
    let outcome = if pending {
        json!({"version":1,"operation_id":body["operation_id"],"upload_id":body["upload_id"],
            "website_id":3,"branch":body["branch"],"manifest_id":body["manifest_id"],
            "expected_generation":body["expected_generation"],"state":"prepared","result":"pending",
            "release_id":null,"generation":null,
            "manifest":body["manifest"],"error":null,"attempt":1,"original_evidence":null})
    } else {
        json!({"version":1,"operation_id":body["operation_id"],"upload_id":body["upload_id"],
            "website_id":3,"branch":body["branch"],"manifest_id":body["manifest_id"],
            "expected_generation":body["expected_generation"],"state":"committed","result":"succeeded",
            "release_id":101,"generation":body["expected_generation"].as_u64().unwrap()+1,
            "manifest":body["manifest"],"error":null,"attempt":1,"original_evidence":null})
    };
    *policy.publication.lock().unwrap() = Some(outcome.clone());
    if policy.lose_publish_response.load(Ordering::SeqCst) {
        lost_response()
    } else {
        let status = if pending { StatusCode::ACCEPTED } else { StatusCode::OK };
        let mut response = (status, Json(outcome)).into_response();
        if let Some(header) = policy.publish_server_timing.lock().unwrap().clone() {
            response.headers_mut().insert(
                axum::http::HeaderName::from_static("server-timing"),
                axum::http::HeaderValue::from_str(&header).unwrap(),
            );
        }
        append_retry_after(&policy, &mut response);
        response
    }
}
async fn website_metadata(
    State(policy): State<Arc<Policy>>,
    Path(site): Path<String>,
    headers: HeaderMap,
) -> Response {
    if policy.invalid(&headers) {
        return denial(StatusCode::UNAUTHORIZED, "invalid_token");
    }
    Json(json!({
        "id": if site == "example" { 3 } else { 4 },
        "slug": site,
        "default_branch": "main",
        "live_url": "https://example.test/",
        "branches": [{"name": "main", "url": "https://example.test/"}]
    }))
    .into_response()
}
async fn selected(
    State(policy): State<Arc<Policy>>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    headers: HeaderMap,
) -> Response {
    assert_eq!(query.as_deref(), Some("branch=main"));
    assert_eq!(headers["authorization"], "Bearer owner-token");
    Json(policy.selection.lock().unwrap().clone().unwrap_or_else(|| json!({
        "version":1,"website_id":3,"branch":"main","generation":0,
        "manifest":null,"original_evidence":null
    }))).into_response()
}
async fn recovery(
    State(policy): State<Arc<Policy>>,
    Path((site, operation)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer owner-token");
    assert_eq!(site, "example");
    let outcome = policy.publication.lock().unwrap().clone().expect("recorded publication");
    assert_eq!(operation, outcome["operation_id"]);
    assert_eq!(body, json!({
        "version":1,"upload_id":outcome["upload_id"],"manifest_id":outcome["manifest_id"],
    }));
    policy.recoveries.lock().unwrap().push(body);
    let status = if outcome.get("result").and_then(Value::as_str) == Some("pending") {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    let mut response = (status, Json(outcome)).into_response();
    append_retry_after(&policy, &mut response);
    response
}
impl Fixture {
    async fn new(limits: crate::limits::Limits) -> Self {
        let provider = Arc::new(
            crate::provider::Provider::from_environment(
                crate::provider::test_configuration(),
                crate::provider::test_environment,
            )
            .unwrap(),
        );
        Self::with_provider(limits, provider).await
    }

    async fn with_provider(limits: crate::limits::Limits, provider: Arc<crate::provider::Provider>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let policy = Arc::new(Policy::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dash_origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/api/v1/publications/authenticate", axum::routing::get(authenticate))
            .route("/api/v1/sites/{site}/publication-site", axum::routing::get(website_metadata))
            .route("/api/v1/sites/{site}/authorize", post(authorize))
            .route("/api/v1/sites/{site}/publications", post(ready))
            .route(
                "/api/v1/sites/{site}/publications/{operation}",
                axum::routing::get(publication),
            )
            .route("/api/v1/sites/{site}/manifest", axum::routing::get(selected))
            .route("/api/v1/sites/{site}/publications/{operation}/recover", post(recovery))
            .layer(middleware::from_fn_with_state(policy.clone(), record_request))
            .with_state(policy.clone());
        let dash = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = storage::directory(directory.path()).unwrap();
        let sites = storage::directory(&directory.path().join("sites")).unwrap();
        storage::subdirectory(&sites, "example").unwrap();
        storage::subdirectory(&sites, "other").unwrap();
        let sessions = Sessions::open(&root, &sites, limits).unwrap();
        let boundary = Arc::new(Boundary {
            dash: Dash::new(&dash_origin, SECRET, None).unwrap(),
            sessions,
            provider,
            artifact_provider: None,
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
            client: reqwest::Client::builder().default_headers(HeaderMap::from_iter([(axum::http::HeaderName::from_static("x-website-protocol-version"), axum::http::HeaderValue::from_static("1"))])).build().unwrap(),
        }
    }
    fn task_grant(&self) {
        self.policy.task.store(true, Ordering::SeqCst);
        *self.policy.expiry.lock().unwrap() = Some(upload_sessions::now() + 600);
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
        let body = response.json().await.unwrap();
        assert_public(&body);
        body
    }
    async fn restart(&mut self) {
        self.server.abort();
        let root = storage::directory(self.directory.path()).unwrap();
        let sessions = Sessions::open(
            &root,
            &self.boundary.sessions.sites,
            self.boundary.sessions.limits.clone(),
        )
        .unwrap();
        self.boundary = Arc::new(Boundary {
            dash: Dash::new(&self.dash_origin, SECRET, None).unwrap(),
            sessions,
            provider: self.boundary.provider.clone(),
            artifact_provider: self.boundary.artifact_provider.clone(),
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
    json!({"version":1,"branch":"main","files":[{"role":"public","path":"index.html","size":3,"sha256":format!("{:x}",Sha256::digest(b"abc"))},{"role":"private","path":"_emails/receipt.html","size":3,"sha256":format!("{:x}",Sha256::digest(b"def"))}]})
}
fn assert_public(body: &Value) {
    let text = body.to_string();
    for private in [SECRET, "owner-token", "other-task", GRANT, OTHER_GRANT, "grant_id",
        "token_expires_at", "private diagnostics"] {
        assert!(!text.contains(private), "private data in transfer response");
    }
}

async fn code(response: reqwest::Response, status: StatusCode, code: &str) {
    assert_eq!(response.status(), status);
    let body: Value = response.json().await.unwrap();
    assert_public(&body);
    assert_eq!(body["error"]["code"], code);
}
#[tokio::test]
async fn discovers_site_through_dash_v1_before_creating_upload() {
    let f = Fixture::new(Default::default()).await;
    let response = f
        .client
        .get(format!("{}/v1/websites/example", f.origin))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let site: Value = response.json().await.unwrap();
    assert_eq!(
        site,
        json!({
            "id": 3,
            "slug": "example",
            "default_branch": "main",
            "live_url": "https://example.test/",
            "branches": [{"name": "main", "url": "https://example.test/"}]
        })
    );

    let created = f.create().await;
    let upload_id = created["upload_id"].as_str().unwrap();
    f.policy.assert_requests(&[
        "GET /api/v1/sites/example/publication-site",
        "POST /api/v1/sites/example/authorize",
        "POST /api/v1/sites/example/authorize",
    ]);
    assert_eq!(f.policy.actions(), ["plan", "create"]);
    assert_eq!(f.policy.seen.lock().unwrap()[1]["upload_id"], upload_id);
}

#[tokio::test]
async fn authenticated_rejections_keep_timings_but_invalid_credentials_do_not() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let finalize = f.url(&format!("/{id}/finalize"));
    let rejected = f
        .client
        .post(&finalize)
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::CONFLICT);
    let timing = rejected.headers()["server-timing"].to_str().unwrap();
    for phase in ["auth", "seal", "total"] {
        assert!(timing.contains(&format!("{phase};dur=")), "{timing}");
    }
    code(rejected, StatusCode::CONFLICT, "transfer_incomplete").await;

    let unauthorized = f
        .client
        .post(&finalize)
        .bearer_auth("invalid")
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    assert!(!unauthorized.headers().contains_key("server-timing"));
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
        std::fs::read(
            f.directory
                .path()
                .join(format!("sites/example/builds/{id}/_emails/receipt.html"))
        )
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
        f.policy.seen.lock().unwrap().last().unwrap()["action"],
        "upload"
    );
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer owner-token".parse().unwrap());
    headers.insert("x-website-protocol-version", "1".parse().unwrap());
    assert!(f
        .boundary
        .authorize_bound(&headers, &session, Action::Publish)
        .await
        .is_err());
    assert_eq!(
        f.policy.seen.lock().unwrap().last().unwrap()["action"],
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
        StatusCode::CONFLICT,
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
    *f.policy.storage_policy.lock().unwrap() = Some(json!({
        "environment":"test", "cdn_base_url":"http://127.0.0.1:9/example/test/assets-rev/",
        "bucket_key_prefix":"example/test/changed/"
    }));
    code(
        f.client.put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token").body("abc").send().await.unwrap(),
        StatusCode::CONFLICT,
        "policy_changed",
    ).await;
}
#[tokio::test]
async fn rejects_untrusted_headers_and_malformed_or_unavailable_authorizer() {
    let f = Fixture::new(Default::default()).await;
    for header in [
        "x-dash-service-id",
        "x-dash-service-authorization",
        "x-dash-service-callback",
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
    for value in [upload_sessions::uuid(), "invalid".to_owned()] {
        code(
            f.client.post(f.url("")).bearer_auth("owner-token")
                .header("x-r2ware-publish-intent", value)
                .json(&request()).send().await.unwrap(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        ).await;
    }
    assert!(f.policy.requests.lock().unwrap().is_empty());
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
    let payload = f
        .directory
        .path()
        .join(format!("sites/example/builds/{id}"));
    // Substitution of the payload root blocks cleanup and must not free quota.
    let outside = f.directory.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("protected"), b"protected").unwrap();
    let original = payload.with_file_name("original-build");
    std::fs::rename(&payload, &original).unwrap();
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
    assert!(Sessions::open(
        &root,
        &f.boundary.sessions.sites,
        f.boundary.sessions.limits.clone(),
    )
    .is_err());
    std::fs::remove_file(&payload).unwrap();
    std::fs::rename(&original, &payload).unwrap();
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
    headers.insert("x-website-protocol-version", "1".parse().unwrap());
        write(
            State(boundary),
            Path(("example".into(), id, "public".into(), "index.html".into())),
            headers,
            body,
        )
        .await
    });
    // The active-write gate is an event proving the stream began, not a timing sleep.
    while session.active_writes.try_write().is_ok() {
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
        .join(format!("sites/example/builds/{id}"))
        .exists());
    let root = storage::directory(f.directory.path()).unwrap();
    assert!(Sessions::open(
        &root,
        &f.boundary.sessions.sites,
        Default::default(),
    )
    .is_ok());
}

#[tokio::test]
async fn mismatched_authorization_scope_never_grants_a_write() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let base = json!({
        "version":1,"user_id":1,"website_id":3,"website":"example","branch":"main",
        "action":"upload","upload_id":id,"expected_generation":0,"token_expires_at":null,
        "grant_id":null,"storage_policy":session.binding.storage_policy,
        "policy_fingerprint":policy_fingerprint(&session.binding.storage_policy),
    });
    let mut invalid = Vec::new();
    for field in ["grant_id", "token_expires_at", "policy_fingerprint", "upload_id"] {
        let mut reply = base.clone();
        reply.as_object_mut().unwrap().remove(field);
        invalid.push(reply);
    }
    for (field, value) in [
        ("website", json!("other")),
        ("branch", json!("staging")),
        ("action", json!("inspect")),
        ("upload_id", json!(upload_sessions::uuid())),
        ("upload_id", Value::Null),
        ("user_id", json!(0)),
        ("version", json!(2)),
        ("grant_id", json!(GRANT)), // A grant requires a deadline.
        ("token_expires_at", json!("2027-02-30T00:00:00Z")),
        ("policy_fingerprint", json!("0".repeat(64))),
        ("policy_fingerprint", Value::Null),
    ] {
        let mut reply = base.clone();
        reply[field] = value;
        invalid.push(reply);
    }
    for reply in invalid {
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
            .body(r#"{"version":1,"version":1,"branch":"main","files":[]}"#)
            .send()
            .await
            .unwrap(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
}

mod build_tests;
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

#[tokio::test]
async fn persisted_bindings_contain_only_authorization_scope_and_storage_policy() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let record = session.record.read().await;
    let binding = serde_json::to_value(&record.binding).unwrap();
    assert_eq!(
        binding.as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["branch", "expected_generation", "grant_id", "storage_policy", "user_id", "website", "website_id"]
    );
    assert_eq!(binding["grant_id"], Value::Null);
    assert_eq!(
        binding["storage_policy"].as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["cdn_base_url", "environment"]
    );
    let root = storage::directory(f.directory.path()).unwrap();
    for (pointer, field) in [("/binding", "service_id"), ("/binding/storage_policy", "provider_profile")] {
        let mut obsolete = serde_json::to_value(&*record).unwrap();
        obsolete.pointer_mut(pointer).unwrap()[field] = json!("obsolete");
        let path = f.directory.path().join(format!("sessions/{id}/record.json"));
        std::fs::write(&path, serde_json::to_vec(&obsolete).unwrap()).unwrap();
        assert!(Sessions::open(&root, &f.boundary.sessions.sites, Default::default()).is_err());
    }
}

mod revision_tests;
mod grant_tests;

#[tokio::test]
async fn server_timing_emitted_on_authenticated_endpoints_and_forwards_sanitized_dash_metrics() {
    let f = Fixture::new(Default::default()).await;
    f.policy.publish_success.store(true, Ordering::SeqCst);
    *f.policy.publish_server_timing.lock().unwrap() = Some(
        "auth;dur=2.5, admit;dur=11.0, caddy_validate;dur=123.4;desc=\"/srv/secret\", ../bad;dur=9.0, neg;dur=-1.0, total;dur=200.0"
            .into(),
    );

    // Unauthenticated request must not emit Server-Timing.
    let unauth = f
        .client
        .get(format!("{}/v1/websites/example", f.origin))
        .bearer_auth("invalid")
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert!(unauth.headers().get("server-timing").is_none());

    // GET /v1/websites/{website}
    let website_resp = f
        .client
        .get(format!("{}/v1/websites/example", f.origin))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(website_resp.status(), StatusCode::OK);
    let website_timing = website_resp.headers()["server-timing"].to_str().unwrap();
    assert!(website_timing.contains("auth;dur="), "{website_timing}");
    assert!(website_timing.contains("total;dur="), "{website_timing}");

    // POST /v1/websites/{website}/plan (inspect)
    let inspect_resp = f
        .client
        .post(format!("{}/v1/websites/example/plan", f.origin))
        .bearer_auth("owner-token")
        .json(&request())
        .send()
        .await
        .unwrap();
    assert_eq!(inspect_resp.status(), StatusCode::OK);
    let inspect_timing = inspect_resp.headers()["server-timing"].to_str().unwrap();
    assert!(inspect_timing.contains("auth;dur="), "{inspect_timing}");
    assert!(inspect_timing.contains("storage;dur="), "{inspect_timing}");
    assert!(inspect_timing.contains("total;dur="), "{inspect_timing}");

    // POST /v1/websites/{website}/uploads (create)
    let create_resp = f
        .client
        .post(f.url(""))
        .bearer_auth("owner-token")
        .json(&request())
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let create_timing = create_resp.headers()["server-timing"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(create_timing.contains("auth;dur="), "{create_timing}");
    assert!(create_timing.contains("storage;dur="), "{create_timing}");
    assert!(create_timing.contains("total;dur="), "{create_timing}");
    let created: Value = create_resp.json().await.unwrap();
    let id = created["upload_id"].as_str().unwrap();

    // POST /uploads/{id}/plan
    let plan_resp = f
        .client
        .post(f.url(&format!("/{id}/plan")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(plan_resp.status(), StatusCode::OK);
    let plan_timing = plan_resp.headers()["server-timing"].to_str().unwrap();
    assert!(plan_timing.contains("auth;dur="), "{plan_timing}");
    assert!(plan_timing.contains("storage;dur="), "{plan_timing}");
    assert!(plan_timing.contains("total;dur="), "{plan_timing}");

    // PUT /uploads/{id}/files/... (write)
    for (path, bytes) in [
        ("public/index.html", "abc"),
        ("private/_emails/receipt.html", "def"),
    ] {
        let write_resp = f
            .client
            .put(f.url(&format!("/{id}/files/{path}")))
            .bearer_auth("owner-token")
            .body(bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(write_resp.status(), StatusCode::NO_CONTENT);
        let write_timing = write_resp.headers()["server-timing"].to_str().unwrap();
        assert!(write_timing.contains("auth;dur="), "{write_timing}");
        assert!(write_timing.contains("storage;dur="), "{write_timing}");
        assert!(write_timing.contains("total;dur="), "{write_timing}");
    }

    // POST /uploads/{id}/finalize (forwards sanitized Dash sub-metrics)
    let finalize_resp = f
        .client
        .post(f.url(&format!("/{id}/finalize")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(finalize_resp.status(), StatusCode::OK);
    let finalize_timing = finalize_resp.headers()["server-timing"]
        .to_str()
        .unwrap()
        .to_owned();
    for expected in [
        "auth;dur=",
        "seal;dur=",
        "storage;dur=",
        "dash_publish;dur=",
        "dash_auth;dur=2.5",
        "dash_admit;dur=11.0",
        "dash_caddy_validate;dur=123.4",
        "dash_total;dur=200.0",
        "total;dur=",
    ] {
        assert!(
            finalize_timing.contains(expected),
            "missing {expected} in {finalize_timing}"
        );
    }
    for forbidden in ["secret", "/srv/", "../", "bad", "neg", "owner-token", SECRET] {
        assert!(
            !finalize_timing.contains(forbidden),
            "leaked {forbidden} in {finalize_timing}"
        );
    }

    // GET /uploads/{id} (status)
    let status_resp = f
        .client
        .get(f.url(&format!("/{id}")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_timing = status_resp.headers()["server-timing"].to_str().unwrap();
    assert!(status_timing.contains("auth;dur="), "{status_timing}");
    assert!(status_timing.contains("storage;dur="), "{status_timing}");
    assert!(status_timing.contains("dash_publish;dur="), "{status_timing}");
    assert!(status_timing.contains("total;dur="), "{status_timing}");

    // POST /uploads/{id}/recover (recover)
    let recover_resp = f
        .client
        .post(f.url(&format!("/{id}/recover")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(recover_resp.status(), StatusCode::OK);
    let recover_timing = recover_resp.headers()["server-timing"].to_str().unwrap();
    assert!(recover_timing.contains("auth;dur="), "{recover_timing}");
    assert!(recover_timing.contains("dash_publish;dur="), "{recover_timing}");
    assert!(recover_timing.contains("storage;dur="), "{recover_timing}");
    assert!(recover_timing.contains("total;dur="), "{recover_timing}");
}

#[tokio::test]
async fn concurrent_puts_stream_bodies_simultaneously_and_respect_upload_limit() {
    use tokio::io::AsyncWriteExt;
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap().to_owned();

    // Two concurrent PUTs synchronize on a barrier inside their body streams;
    // serializing on session.record.write() would deadlock and hit the timeout.
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let spawn_put = |role: &'static str, path: &'static str, payload: &'static [u8]| {
        let boundary = f.boundary.clone();
        let id = id.clone();
        let barrier = barrier.clone();
        let (mut tx, rx) = tokio::io::duplex(64);
        let feeder = tokio::spawn(async move {
            tx.write_all(&payload[..1]).await.unwrap();
            barrier.wait().await;
            tx.write_all(&payload[1..]).await.unwrap();
            tx.shutdown().await.unwrap();
        });
        let writer = tokio::spawn(async move {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", "Bearer owner-token".parse().unwrap());
            headers.insert("x-website-protocol-version", "1".parse().unwrap());
            let body = Body::from_stream(tokio_util::io::ReaderStream::new(rx));
            write(
                State(boundary),
                Path(("example".into(), id, role.into(), path.into())),
                headers,
                body,
            )
            .await
        });
        (feeder, writer)
    };

    let (feed_a, write_a) = spawn_put("public", "index.html", b"abc");
    let (feed_b, write_b) = spawn_put("private", "_emails/receipt.html", b"def");

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let (fa, fb, wa, wb) = tokio::join!(feed_a, feed_b, write_a, write_b);
        fa.unwrap();
        fb.unwrap();
        assert_eq!(wa.unwrap().unwrap().status(), StatusCode::NO_CONTENT);
        assert_eq!(wb.unwrap().unwrap().status(), StatusCode::NO_CONTENT);
    })
    .await
    .expect("concurrent PUT streams must not serialize on session.record.write()");

    let root = f.directory.path().join(format!("sites/example/builds/{id}"));
    assert_eq!(std::fs::read(root.join("public/index.html")).unwrap(), b"abc");
    assert_eq!(std::fs::read(root.join("_emails/receipt.html")).unwrap(), b"def");

    // max_concurrent_uploads still bounds concurrent streaming scratch.
    let bounded = Fixture::new(crate::limits::Limits {
        max_concurrent_uploads: 1,
        ..Default::default()
    })
    .await;
    let created = bounded.create().await;
    let id = created["upload_id"].as_str().unwrap().to_owned();
    let session = bounded.boundary.sessions.get("example", &id).await.unwrap();
    let (tx, rx) = tokio::io::duplex(64);
    let boundary = bounded.boundary.clone();
    let id_clone = id.clone();
    let first = tokio::spawn(async move {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer owner-token".parse().unwrap());
        headers.insert("x-website-protocol-version", "1".parse().unwrap());
        write(
            State(boundary),
            Path(("example".into(), id_clone, "public".into(), "index.html".into())),
            headers,
            Body::from_stream(tokio_util::io::ReaderStream::new(rx)),
        )
        .await
    });
    while bounded.boundary.sessions.uploads.available_permits() == 1 {
        tokio::task::yield_now().await;
    }
    code(
        bounded
            .client
            .put(bounded.url(&format!("/{id}/files/private/_emails/receipt.html")))
            .bearer_auth("owner-token")
            .body("def")
            .send()
            .await
            .unwrap(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "upload_limit",
    )
    .await;
    bounded
        .boundary
        .sessions
        .close(&session, UploadState::Cancelled)
        .await
        .unwrap();
    assert_eq!(first.await.unwrap().unwrap_err().body.code, "upload_expired");
    drop(tx);
}

#[tokio::test]
async fn finalize_and_abort_interrupt_and_block_late_inflight_puts() {
    use tokio::io::AsyncWriteExt;
    // 1. In-flight stalled PUT is interrupted cleanly when finalize seals the build.
    let f = Fixture::new(Default::default()).await;
    f.policy.publish_success.store(true, Ordering::SeqCst);
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap().to_owned();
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
    let session = f.boundary.sessions.get("example", &id).await.unwrap();
    let (mut tx, rx) = tokio::io::duplex(64);
    let boundary = f.boundary.clone();
    let id_clone = id.clone();
    let stalled = tokio::spawn(async move {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer owner-token".parse().unwrap());
        headers.insert("x-website-protocol-version", "1".parse().unwrap());
        write(
            State(boundary),
            Path(("example".into(), id_clone, "public".into(), "index.html".into())),
            headers,
            Body::from_stream(tokio_util::io::ReaderStream::new(rx)),
        )
        .await
    });
    while session.active_writes.try_write().is_ok() {
        tokio::task::yield_now().await;
    }
    tx.write_all(b"a").await.unwrap();
    let finalized = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        f.client
            .post(f.url(&format!("/{id}/finalize")))
            .bearer_auth("owner-token")
            .send(),
    )
    .await
    .expect("finalize must not hang on an in-flight PUT")
    .unwrap();
    assert_eq!(finalized.status(), StatusCode::OK);
    let body: Value = finalized.json().await.unwrap();
    assert_eq!(body["state"], "completed");
    assert_eq!(body["publication"]["result"], "succeeded");
    assert_eq!(stalled.await.unwrap().unwrap_err().body.code, "upload_expired");
    drop(tx);

    // 2. HTTP DELETE abort interrupts an in-flight PUT and removes build files cleanly.
    let second = f.create().await;
    let second_id = second["upload_id"].as_str().unwrap().to_owned();
    let second_session = f.boundary.sessions.get("example", &second_id).await.unwrap();
    let (tx2, rx2) = tokio::io::duplex(64);
    let boundary2 = f.boundary.clone();
    let second_id_clone = second_id.clone();
    let stalled2 = tokio::spawn(async move {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer owner-token".parse().unwrap());
        headers.insert("x-website-protocol-version", "1".parse().unwrap());
        write(
            State(boundary2),
            Path(("example".into(), second_id_clone, "public".into(), "index.html".into())),
            headers,
            Body::from_stream(tokio_util::io::ReaderStream::new(rx2)),
        )
        .await
    });
    while second_session.active_writes.try_write().is_ok() {
        tokio::task::yield_now().await;
    }
    let aborted = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        f.client
            .delete(f.url(&format!("/{second_id}")))
            .bearer_auth("owner-token")
            .send(),
    )
    .await
    .expect("abort must drain and interrupt in-flight PUT")
    .unwrap();
    assert_eq!(aborted.status(), StatusCode::NO_CONTENT);
    assert_eq!(stalled2.await.unwrap().unwrap_err().body.code, "upload_expired");
    drop(tx2);
    assert!(second_session.record.read().await.cleanup_complete);
    assert!(!f
        .directory
        .path()
        .join(format!("sites/example/builds/{second_id}"))
        .exists());
}

#[tokio::test]
async fn retry_after_forwarded_only_for_valid_pending_outcomes() {
    let f = Fixture::new(Default::default()).await;
    f.policy.publish_success.store(true, Ordering::SeqCst);
    f.policy.publish_pending.store(true, Ordering::SeqCst);
    *f.policy.retry_after_headers.lock().unwrap() = vec!["2".into()];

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

    // finalize forwards validated Retry-After on pending outcome.
    let finalize_resp = f
        .client
        .post(f.url(&format!("/{id}/finalize")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(finalize_resp.status(), StatusCode::OK);
    assert_eq!(finalize_resp.headers()["retry-after"], "2");
    assert_eq!(finalize_resp.headers()["cache-control"], "no-store");
    assert!(finalize_resp.headers().contains_key("server-timing"));
    let body: Value = finalize_resp.json().await.unwrap();
    assert_eq!(body["publication"]["result"], "pending");

    // status forwards boundary values 0 and 30 on pending outcome.
    for valid in ["0", "30"] {
        *f.policy.retry_after_headers.lock().unwrap() = vec![valid.into()];
        let status_resp = f
            .client
            .get(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        assert_eq!(status_resp.headers()["retry-after"], valid);
    }

    // recover forwards validated Retry-After on pending outcome.
    *f.policy.retry_after_headers.lock().unwrap() = vec!["5".into()];
    let recover_resp = f
        .client
        .post(f.url(&format!("/{id}/recover")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap();
    assert_eq!(recover_resp.status(), StatusCode::OK);
    assert_eq!(recover_resp.headers()["retry-after"], "5");
    assert_eq!(recover_resp.headers()["cache-control"], "no-store");
    assert!(recover_resp.headers().contains_key("server-timing"));

    // Invalid Retry-After values (>30, negative, non-numeric, multi-header) are dropped safely.
    for invalid in [
        vec!["31".to_owned()],
        vec!["-1".to_owned()],
        vec!["abc".to_owned()],
        vec!["1".to_owned(), "2".to_owned()],
    ] {
        *f.policy.retry_after_headers.lock().unwrap() = invalid.clone();
        let status_resp = f
            .client
            .get(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        assert!(
            status_resp.headers().get("retry-after").is_none(),
            "expected invalid retry-after {invalid:?} to be dropped"
        );
    }

    // Non-pending (succeeded) outcomes never emit Retry-After even if Dash sets one.
    let mut succeeded = f.policy.publication.lock().unwrap().clone().unwrap();
    succeeded["state"] = json!("committed");
    succeeded["result"] = json!("succeeded");
    succeeded["release_id"] = json!(101);
    succeeded["generation"] = json!(1);
    *f.policy.publication.lock().unwrap() = Some(succeeded);
    *f.policy.retry_after_headers.lock().unwrap() = vec!["2".into()];

    for resp in [
        f.client
            .get(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap(),
        f.client
            .post(f.url(&format!("/{id}/recover")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap(),
    ] {
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get("retry-after").is_none());
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["publication"]["result"], "succeeded");
    }
}
