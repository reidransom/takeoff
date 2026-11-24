use super::signing::escape;
use super::*;
use axum::{
    body::{to_bytes, Body as AxumBody},
    extract::{Request, State},
    response::Response as AxumResponse,
    Router,
};
use deploy_core::transfer::PART_BYTES;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Seek, Write},
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Default)]
pub(crate) enum Fault {
    #[default]
    None,
    Redirect,
    Checksum,
    NoChecksum,
    MissingEtag,
    Status(u16),
    GetStatus(u16),
    CreateError(u16, &'static str),
    LostResponse,
    EmbeddedError,
    OversizedXml,
}
#[derive(Clone)]
struct Object {
    bytes: Vec<u8>,
    metadata: Option<String>,
    checksum: Option<(&'static str, String)>,
    content_type: String,
}
#[derive(Default)]
struct FixtureState {
    key: String,
    checksum: bool,
    object: Option<Object>,
    pending: Option<String>,
    parts: BTreeMap<u32, Vec<u8>>,
    methods: Vec<String>,
    requests: usize,
    fault: Fault,
}
const ACCESS: &str = "SYNTHETIC_ACCESS";
const SECRET: &str = "synthetic-secret-never-a-client-capability";
const ID: &str = "opaque/+&=?";
fn response(status: u16, headers: &[(&str, &str)], body: impl Into<AxumBody>) -> AxumResponse {
    let mut builder = AxumResponse::builder().status(status);
    for (key, value) in headers {
        builder = builder.header(*key, *value);
    }
    builder.body(body.into()).unwrap()
}
type Objects = Arc<BTreeMap<String, Arc<Mutex<FixtureState>>>>;

async fn handle(State(objects): State<Objects>, request: Request) -> AxumResponse {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, PART_BYTES as usize + 65536).await.unwrap();
    let url = Url::parse(&format!(
        "http://{}{}",
        parts.headers["host"].to_str().unwrap(),
        parts.uri
    ))
    .unwrap();
    let wire_key = url.path().strip_prefix("/bucket/").unwrap();
    let mut state = objects.get(wire_key)
        .unwrap_or_else(|| panic!("unexpected provider key: {wire_key}"))
        .lock().unwrap();
    assert!(!url.as_str().contains(ACCESS));
    assert!(!url.as_str().contains(SECRET));
    assert!(!parts.headers.contains_key("cookie"));
    assert!(!parts
        .headers
        .keys()
        .any(|key| key.as_str().starts_with("x-dash")));
    let authorization = parts.headers["authorization"].to_str().unwrap();
    assert!(authorization.starts_with(&format!("AWS4-HMAC-SHA256 Credential={ACCESS}/")));
    let signed = authorization
        .split("SignedHeaders=")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap();
    let mut headers = HeaderMap::new();
    for name in signed.split(';') {
        headers.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            parts.headers[name].clone(),
        );
    }
    let checksum_mode = state.checksum;
    let payload = if parts.method == Method::PUT && !checksum_mode {
        "UNSIGNED-PAYLOAD".into()
    } else {
        hash(&body)
    };
    assert_eq!(parts.headers["x-amz-content-sha256"], payload);
    if !checksum_mode {
        for name in ["x-amz-meta-sha256", "x-amz-checksum-sha256", "x-amz-checksum-algorithm", "content-md5"] {
            assert!(!parts.headers.contains_key(name), "{name}");
        }
    }
    if parts.method == Method::PUT {
        assert_eq!(parts.headers["content-length"], body.len().to_string());
        assert!(signed.split(';').any(|name| name == "content-length"));
    }
    let signing = Signing {
        access_key: ACCESS.into(),
        secret_key: SECRET.into(),
        region: "test-region".into(),
    };
    signing
        .sign_at(
            &parts.method,
            &url,
            &mut headers,
            &payload,
            parts.headers["x-amz-date"].to_str().unwrap(),
        )
        .unwrap();
    assert_eq!(headers["authorization"], parts.headers["authorization"]);
    let query = url.query_pairs().into_owned().collect::<BTreeMap<_, _>>();
    let conditional = (parts.method == Method::PUT && !query.contains_key("uploadId"))
        || (parts.method == Method::POST && query.contains_key("uploadId"));
    if conditional {
        assert_eq!(parts.headers["if-none-match"], "*");
        assert!(signed.split(';').any(|name| name == "if-none-match"));
    } else {
        assert!(!parts.headers.contains_key("if-none-match"));
    }
    state.requests += 1;
    if matches!(state.fault, Fault::Redirect) {
        return response(
            307,
            &[("location", "/do-not-follow")],
            "provider private diagnostic",
        );
    }
    state.methods.push(parts.method.to_string());
    if let Fault::Status(status) = state.fault {
        return response(status, &[], "private provider diagnostic");
    }
    if let Fault::CreateError(status, code) = state.fault {
        if conditional {
            return response(status, &[], format!("<Error><Code>{code}</Code></Error>"));
        }
    }
    match (parts.method.as_str(), query.get("uploadId")) {
        ("HEAD" | "GET", _) => {
            assert!(!parts.headers.contains_key("x-amz-acl"));
            if parts.method == Method::HEAD && checksum_mode {
                assert_eq!(parts.headers["x-amz-checksum-mode"], "ENABLED");
                assert!(signed.split(';').any(|name| name == "x-amz-checksum-mode"));
            } else {
                assert!(!parts.headers.contains_key("x-amz-checksum-mode"));
            }
            if let ("GET", Fault::GetStatus(status)) = (parts.method.as_str(), state.fault) {
                return response(status, &[], "");
            }
            let Some(object) = state.object.as_ref() else {
                return response(404, &[], "");
            };
            let length = object.bytes.len().to_string();
            let mut headers = vec![("content-length", length.as_str()), ("content-type", object.content_type.as_str())];
            if let Some(digest) = &object.metadata {
                headers.push(("x-amz-meta-sha256", digest));
            }
            if let ("HEAD", true, Some((kind, digest))) =
                (parts.method.as_str(), checksum_mode, &object.checksum)
            {
                headers.push(("x-amz-checksum-type", kind));
                headers.push(("x-amz-checksum-sha256", digest));
            }
            response(200, &headers, if parts.method == Method::HEAD { Vec::new() } else { object.bytes.clone() })
        }
        ("PUT", None) => {
            assert!(signed.split(';').any(|name| name == "x-amz-acl"));
            assert_eq!(parts.headers["x-amz-acl"], "public-read");
            assert!(signed.contains("content-type"));
            if state.object.is_some() {
                return response(412, &[], "<Error><Code>PreconditionFailed</Code></Error>");
            }
            let expected = checksum_mode.then(|| {
                let expected = checksum(&payload).unwrap();
                assert_eq!(parts.headers["x-amz-checksum-sha256"], expected);
                expected
            });
            state.object = Some(Object {
                bytes: body.to_vec(),
                metadata: None,
                checksum: expected.as_ref().map(|checksum| ("FULL_OBJECT", checksum.clone())),
                content_type: parts.headers["content-type"].to_str().unwrap().into(),
            });
            if matches!(state.fault, Fault::LostResponse) {
                return response(503, &[], "");
            }
            let Some(expected) = expected.filter(|_| !matches!(state.fault, Fault::NoChecksum)) else {
                return response(200, &[], "");
            };
            response(
                200,
                &[(
                    "x-amz-checksum-sha256",
                    if matches!(state.fault, Fault::Checksum) {
                        "wrong"
                    } else {
                        &expected
                    },
                )],
                "",
            )
        }
        ("POST", None) => {
            assert!(signed.split(';').any(|name| name == "x-amz-acl"));
            assert_eq!(parts.headers["x-amz-acl"], "public-read");
            assert_eq!(url.query(), Some("uploads="));
            if checksum_mode {
                assert_eq!(parts.headers["x-amz-checksum-algorithm"], "SHA256");
                assert!(signed.contains("x-amz-checksum-algorithm"));
            }
            state.pending = Some(parts.headers["content-type"].to_str().unwrap().into());
            if matches!(state.fault, Fault::OversizedXml) {
                return response(200, &[], "x".repeat(65537));
            }
            response(200, &[], format!("<InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Bucket>bucket</Bucket><Key>{}</Key><UploadId>{}</UploadId></InitiateMultipartUploadResult>", escape(&state.key), escape(ID)))
        }
        (method, Some(id)) => {
            assert!(!parts.headers.contains_key("x-amz-acl"));
            assert_eq!(id, ID);
            assert!(url
                .query()
                .unwrap()
                .contains("uploadId=opaque%2F%2B%26%3D%3F"));
            match method {
                "PUT" => {
                    let number: u32 = query["partNumber"].parse().unwrap();
                    let expected = checksum_mode.then(|| {
                        let expected = checksum(&payload).unwrap();
                        assert_eq!(parts.headers["x-amz-checksum-sha256"], expected);
                        assert!(signed.contains("x-amz-checksum-sha256"));
                        expected
                    });
                    state.parts.insert(number, body.to_vec());
                    if matches!(state.fault, Fault::MissingEtag) {
                        return response(200, &[], "");
                    }
                    let Some(expected) = expected.filter(|_| !matches!(state.fault, Fault::NoChecksum)) else {
                        return response(200, &[("etag", &format!("\"part-{number}\""))], "");
                    };
                    response(
                        200,
                        &[
                            ("etag", &format!("\"part-{number}\"")),
                            (
                                "x-amz-checksum-sha256",
                                if matches!(state.fault, Fault::Checksum) {
                                    "wrong"
                                } else {
                                    &expected
                                },
                            ),
                        ],
                        "",
                    )
                }
                "POST" => {
                    if state.object.is_some() {
                        return response(412, &[], "<Error><Code>PreconditionFailed</Code></Error>");
                    }
                    if state.pending.is_none() {
                        return response(404, &[], "<Error><Code>NoSuchUpload</Code></Error>");
                    }
                    if matches!(state.fault, Fault::EmbeddedError) {
                        return response(
                            200,
                            &[],
                            "<Error><Code>SecretUpstreamDiagnostic</Code></Error>",
                        );
                    }
                    let document = std::str::from_utf8(&body).unwrap();
                    if !checksum_mode {
                        assert!(!document.contains("ChecksumSHA256"));
                    }
                    let mut bytes = Vec::new();
                    for (number, part) in &state.parts {
                        let checksums = if checksum_mode {
                            format!("<ChecksumSHA256>{}</ChecksumSHA256>", checksum(&hash(part)).unwrap())
                        } else {
                            String::new()
                        };
                        assert!(document.contains(&format!("<PartNumber>{number}</PartNumber><ETag>&quot;part-{number}&quot;</ETag>{checksums}</Part>")));
                        bytes.extend_from_slice(part);
                    }
                    let content_type = state.pending.take().unwrap();
                    state.parts.clear();
                    state.object = Some(Object {
                        bytes,
                        metadata: None,
                        checksum: None,
                        content_type,
                    });
                    if matches!(state.fault, Fault::LostResponse) {
                        return response(503, &[], "");
                    }
                    response(200, &[], format!("<CompleteMultipartUploadResult><Bucket>bucket</Bucket><Key>{}</Key><ETag>&quot;composite-1&quot;</ETag></CompleteMultipartUploadResult>", escape(&state.key)))
                }
                "DELETE" => {
                    if state.pending.take().is_none() {
                        return response(404, &[], "<Error><Code>NoSuchUpload</Code></Error>");
                    }
                    state.parts.clear();
                    response(204, &[], "")
                }
                _ => panic!("unexpected provider operation"),
            }
        }
        _ => panic!("unexpected provider request"),
    }
}
pub(crate) struct Fixture {
    pub(crate) provider: Arc<Provider>,
    shared: Arc<Mutex<FixtureState>>,
    objects: Objects,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    async fn new(checksum: bool) -> Self {
        Self::for_object(checksum, "assets/blob.bin").await
    }

    pub(crate) async fn for_object(checksum: bool, key: &str) -> Self {
        Self::for_objects(checksum, &[(key, key)]).await
    }

    pub(crate) async fn for_objects(checksum: bool, keys: &[(&str, &str)]) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let provider = Arc::new(Provider::from_environment(configuration(endpoint), environment).unwrap());
        let objects = Arc::new(keys.iter().map(|&(key, wire_key)| {
            (wire_key.to_owned(), Arc::new(Mutex::new(FixtureState {
                key: key.into(),
                checksum,
                ..Default::default()
            })))
        }).collect::<BTreeMap<_, _>>());
        let shared = objects[keys[0].1].clone();
        let app = Router::new().fallback(handle).with_state(objects.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            provider,
            shared,
            objects,
            task,
        }
    }

    pub(crate) fn seed(&self, bytes: &[u8]) {
        self.shared.lock().unwrap().object = Some(Object {
            bytes: bytes.to_vec(),
            metadata: None,
            checksum: None,
            content_type: "application/octet-stream".into(),
        });
    }

    pub(crate) fn object_is(&self, bytes: &[u8]) -> bool {
        self.shared.lock().unwrap().object.as_ref().is_some_and(|object| object.bytes == bytes)
    }

    pub(crate) fn methods(&self) -> Vec<String> {
        self.shared.lock().unwrap().methods.clone()
    }

    pub(crate) fn object_trace(&self, wire_key: &str) -> (Vec<String>, Option<Vec<u8>>) {
        let state = self.objects[wire_key].lock().unwrap();
        (state.methods.clone(), state.object.as_ref().map(|object| object.bytes.clone()))
    }

    pub(crate) fn set_checksum(&self, checksum: bool) {
        for state in self.objects.values() {
            state.lock().unwrap().checksum = checksum;
        }
    }

    pub(crate) fn set_fault(&self, fault: Fault) {
        self.shared.lock().unwrap().fault = fault;
    }
}
fn configuration(endpoint: String) -> Configuration {
    Configuration {
        provider_endpoint: endpoint,
        provider_bucket: "bucket".into(),
        provider_region: "test-region".into(),
        provider_ca_file: None,
    }
}
fn blob(bytes: &[u8], checksum: bool) -> CdnBlob {
    CdnBlob {
        entry_id: hash(b"assets/blob.bin"),
        path: "asset.bin".into(),
        key: "assets/blob.bin".into(),
        url: "https://cdn.invalid/assets/blob.bin".into(),
        size: bytes.len() as u64,
        sha256: checksum.then(|| hash(bytes)),
        content_type: "application/octet-stream".into(),
        parts_sha256: if checksum && bytes.len() as u64 > PART_BYTES {
            bytes.chunks(PART_BYTES as usize).map(hash).collect()
        } else {
            vec![]
        },
    }
}
fn spool(bytes: &[u8]) -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(bytes).unwrap();
    file.rewind().unwrap();
    file
}
#[tokio::test]
async fn single_upload_checks_length_and_never_replaces_an_existing_key() {
    let fixture = Fixture::new(false).await;
    let blob = blob(b"abc", false);
    assert!(!fixture.provider.reusable(&blob).await.unwrap());
    for wrong_length in [b"ab".as_slice(), b"abcd"] {
        assert_eq!(fixture.provider.put(&blob, spool(wrong_length)).await.unwrap_err().body.code, "integrity_failed");
    }
    assert_eq!(fixture.provider.put(&blob, spool(b"abc")).await.unwrap(), CreateOutcome::Created);
    fixture.seed(b"different bytes and length");
    assert_eq!(fixture.provider.put(&blob, spool(b"abc")).await.unwrap(), CreateOutcome::Contended);
    assert!(fixture.provider.reusable(&blob).await.unwrap());
    assert!(fixture.object_is(b"different bytes and length"));
    assert_eq!(fixture.methods(), ["HEAD", "PUT", "PUT", "HEAD"]);
}

#[tokio::test]
async fn checksum_reuse_requires_a_trusted_full_digest_or_matching_stream() {
    let fixture = Fixture::new(true).await;
    let blob = blob(b"abc", true);
    assert_eq!(fixture.provider.put(&blob, spool(b"abc")).await.unwrap(), CreateOutcome::Created);
    assert!(fixture.provider.reusable(&blob).await.unwrap());
    assert_eq!(fixture.methods(), ["PUT", "HEAD"]);

    fixture.seed(b"abc");
    assert!(fixture.provider.reusable(&blob).await.unwrap());
    assert!(fixture.methods().ends_with(&["HEAD".into(), "GET".into()]));

    fixture.seed(b"xyz");
    {
        let mut state = fixture.shared.lock().unwrap();
        let object = state.object.as_mut().unwrap();
        object.metadata = blob.sha256.clone();
        object.checksum = Some(("COMPOSITE", checksum(&hash(b"abc")).unwrap()));
        state.methods.clear();
    }
    assert_eq!(fixture.provider.reusable(&blob).await.unwrap_err().body.code, "integrity_failed");
    assert_eq!(fixture.methods(), ["HEAD", "GET"]);

    {
        let mut state = fixture.shared.lock().unwrap();
        state.object.as_mut().unwrap().checksum = Some(("FULL_OBJECT", checksum(&hash(b"xyz")).unwrap()));
        state.methods.clear();
    }
    assert_eq!(fixture.provider.reusable(&blob).await.unwrap_err().body.code, "integrity_failed");
    assert_eq!(fixture.methods(), ["HEAD"]);

    fixture.seed(b"abc");
    fixture.shared.lock().unwrap().object.as_mut().unwrap().checksum = Some(("FULL_OBJECT", "malformed".into()));
    assert!(fixture.provider.reusable(&blob).await.unwrap());
    assert!(fixture.methods().ends_with(&["HEAD".into(), "GET".into()]));
    for (status, code) in [(404, "integrity_failed"), (403, "provider_unavailable"), (206, "provider_unavailable")] {
        fixture.set_fault(Fault::GetStatus(status));
        assert_eq!(fixture.provider.reusable(&blob).await.unwrap_err().body.code, code);
    }
}
#[tokio::test]
async fn multipart_binds_id_part_number_length_digest_and_completion() {
    let mut bytes = vec![b'a'; PART_BYTES as usize];
    bytes.extend_from_slice(b"tail");
    for checksum in [false, true] {
        let fixture = Fixture::new(checksum).await;
        let blob = blob(&bytes, checksum);
        let id = fixture.provider.initiate(&blob).await.unwrap();
        assert_eq!(id, ID);
        let mut etags = Vec::new();
        for (index, bytes) in bytes.chunks(PART_BYTES as usize).enumerate() {
            etags.push(fixture.provider.part(&blob, &id, index as u32 + 1, spool(bytes)).await.unwrap());
        }
        assert_eq!(fixture.provider.complete(&blob, &id, &etags).await.unwrap(), CreateOutcome::Created);
        assert!(fixture.provider.reusable(&blob).await.unwrap());
        let requests = fixture.shared.lock().unwrap().requests;
        for (number, body) in [(0, b"tail".as_slice()), (2, b"tai"), (3, b"tail")] {
            assert_eq!(
                fixture.provider.part(&blob, &id, number, spool(body)).await.unwrap_err().body.code,
                "integrity_failed"
            );
        }
        if checksum {
            assert_eq!(
                fixture.provider.part(&blob, &id, 2, spool(b"fail")).await.unwrap_err().body.code,
                "integrity_failed"
            );
        }
        assert_eq!(fixture.shared.lock().unwrap().requests, requests);
    }
}
#[tokio::test]
async fn failures_are_safe_and_do_not_follow_redirects() {
    let fixture = Fixture::new(true).await;
    let single = blob(b"abc", true);
    assert_eq!(
        fixture
            .provider
            .put(&single, spool(b"bad"))
            .await
            .unwrap_err()
            .body
            .code,
        "integrity_failed"
    );
    assert_eq!(fixture.shared.lock().unwrap().requests, 0);
    fixture.shared.lock().unwrap().fault = Fault::Redirect;
    let error = fixture.provider.reusable(&single).await.unwrap_err();
    assert_eq!(error.body.code, "provider_unavailable");
    assert!(!format!("{error:?}").contains("private diagnostic"));
    assert_eq!(fixture.shared.lock().unwrap().requests, 1);
    let blob = blob(&vec![b'a'; PART_BYTES as usize + 1], true);
    fixture.shared.lock().unwrap().fault = Fault::MissingEtag;
    let id = fixture.provider.initiate(&blob).await.unwrap();
    assert_eq!(
        fixture.provider.part(&blob, &id, 2, spool(b"a"))
            .await.unwrap_err().body.code,
        "integrity_failed"
    );
    fixture.shared.lock().unwrap().fault = Fault::EmbeddedError;
    let error = fixture
        .provider
        .complete(&blob, &id, &["\"part-1\"".into(), "\"part-2\"".into()])
        .await
        .unwrap_err();
    assert_eq!(error.body.code, "provider_unavailable");
    assert!(!format!("{error:?}").contains("SecretUpstreamDiagnostic"));
    fixture.shared.lock().unwrap().fault = Fault::OversizedXml;
    assert_eq!(
        fixture
            .provider
            .initiate(&blob)
            .await
            .unwrap_err()
            .body
            .code,
        "provider_unavailable"
    );
    fixture.shared.lock().unwrap().fault = Fault::None;
    fixture.provider.abort(&blob, &id).await.unwrap();
    assert!(fixture.shared.lock().unwrap().pending.is_none());
}
#[tokio::test]
async fn checksum_parts_require_agreement_with_any_provider_checksum_echo() {
    let fixture = Fixture::new(true).await;
    let blob = blob(&vec![b'a'; PART_BYTES as usize + 1], true);
    let id = fixture.provider.initiate(&blob).await.unwrap();
    fixture.set_fault(Fault::Checksum);
    assert_eq!(fixture.provider.part(&blob, &id, 2, spool(b"a")).await.unwrap_err().body.code, "integrity_failed");
    fixture.set_fault(Fault::NoChecksum);
    assert_eq!(fixture.provider.part(&blob, &id, 2, spool(b"a")).await.unwrap(), "\"part-2\"");
}

#[tokio::test]
async fn conditional_conflicts_are_distinct_from_other_provider_errors() {
    let fixture = Fixture::new(false).await;
    let single = blob(b"abc", false);
    let multi = blob(&vec![b'a'; PART_BYTES as usize + 1], false);
    let etags = ["\"part-1\"".into(), "\"part-2\"".into()];
    for (status, code, contended) in [
        (412, "PreconditionFailed", true),
        (409, "ConditionalRequestConflict", true),
        (409, "OperationAborted", false),
        (503, "ConditionalRequestConflict", false),
    ] {
        fixture.set_fault(Fault::CreateError(status, code));
        for result in [
            fixture.provider.put(&single, spool(b"abc")).await,
            fixture.provider.complete(&multi, ID, &etags).await,
        ] {
            if contended {
                assert_eq!(result.unwrap(), CreateOutcome::Contended);
            } else {
                assert_eq!(result.unwrap_err().body.code, "provider_unavailable");
            }
        }
    }
    fixture.set_fault(Fault::CreateError(200, "PreconditionFailed"));
    assert_eq!(fixture.provider.complete(&multi, ID, &etags).await.unwrap(), CreateOutcome::Contended);
    fixture.set_fault(Fault::None);
    assert_eq!(fixture.provider.complete(&multi, ID, &etags).await.unwrap(), CreateOutcome::UploadGone);
}

#[tokio::test]
async fn head_errors_never_mean_missing_and_upload_http_errors_remain_errors() {
    let mut fixture = Fixture::new(true).await;
    let single = blob(b"abc", true);
    for status in [201, 204, 301, 302, 403, 429, 500, 503] {
        fixture.shared.lock().unwrap().fault = Fault::Status(status);
        assert_eq!(fixture.provider.reusable(&single).await.unwrap_err().body.code, "provider_unavailable");
    }
    assert!(fixture.shared.lock().unwrap().methods.iter().all(|method| method == "HEAD"));
    fixture.shared.lock().unwrap().fault = Fault::Status(503);
    assert_eq!(fixture.provider.put(&single, spool(b"abc")).await.unwrap_err().body.code, "provider_unavailable");
    let blob = blob(&vec![b'a'; PART_BYTES as usize + 1], true);
    assert_eq!(fixture.provider.part(&blob, ID, 2, spool(b"a")).await.unwrap_err().body.code, "provider_unavailable");
    fixture.task.abort();
    // No listening server remains: a transport error is not a missing object.
    (&mut fixture.task).await.as_ref().unwrap_err();
    assert_eq!(fixture.provider.reusable(&blob).await.unwrap_err().body.code, "provider_unavailable");
}
fn environment(name: &str) -> std::result::Result<String, std::env::VarError> {
    match name {
        "TAKEOFF_PROVIDER_ACCESS_KEY" => Ok(ACCESS.into()),
        "TAKEOFF_PROVIDER_SECRET_KEY" => Ok(SECRET.into()),
        _ => Err(std::env::VarError::NotPresent),
    }
}

#[test]
fn administrator_configuration_rejects_unsafe_endpoints() {
    for endpoint in [
        "http://provider.invalid/",
        "https://user:password@provider.invalid/",
        "https://provider.invalid/?token=secret",
        "https://provider.invalid/#fragment",
        "https://provider.invalid/prefix",
    ] {
        assert!(Provider::from_environment(configuration(endpoint.into()), environment).is_err());
    }
    let directory = tempfile::tempdir().unwrap();
    let mut config = configuration("https://provider.invalid/".into());
    let ca = directory.path().join("empty-ca");
    std::fs::write(&ca, b"").unwrap();
    config.provider_ca_file = Some(ca);
    assert!(Provider::from_environment(config, environment).is_err());
}

#[test]
fn provider_environment_rejects_missing_and_invalid_secrets_without_disclosure() {
    use std::os::unix::ffi::OsStringExt;
    for key in ["TAKEOFF_PROVIDER_ACCESS_KEY", "TAKEOFF_PROVIDER_SECRET_KEY"] {
        for value in [
            Err(std::env::VarError::NotPresent),
            Err(std::env::VarError::NotUnicode(std::ffi::OsString::from_vec(vec![255]))),
            Ok(String::new()),
            Ok("private invalid value".into()),
            Ok("x".repeat(1025)),
        ] {
            let result = Provider::from_environment(
                configuration("https://provider.invalid/".into()),
                |name| if name == key { value.clone() } else { environment(name) },
            );
            let error = result.err().expect("invalid secret must fail");
            assert_eq!(error.to_string(), "invalid or unavailable provider configuration");
        }
    }
    assert!(Provider::from_environment(configuration("https://provider.invalid/".into()), environment).is_ok());
}
