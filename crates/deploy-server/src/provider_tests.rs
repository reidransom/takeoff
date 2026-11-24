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
enum Fault {
    #[default]
    None,
    Redirect,
    Checksum,
    NoChecksum,
    MissingEtag,
    Status(u16),
    EmbeddedError,
    OversizedXml,
}
#[derive(Clone)]
struct Object {
    bytes: Vec<u8>,
    digest: Option<String>,
    content_type: String,
}
#[derive(Default)]
struct FixtureState {
    key: String,
    checksum: bool,
    object: Option<Object>,
    pending: Option<(String, Option<String>)>,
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
async fn handle(State(shared): State<Arc<Mutex<FixtureState>>>, request: Request) -> AxumResponse {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, PART_BYTES as usize + 65536).await.unwrap();
    let url = Url::parse(&format!(
        "http://{}{}",
        parts.headers["host"].to_str().unwrap(),
        parts.uri
    ))
    .unwrap();
    let mut state = shared.lock().unwrap();
    assert_eq!(url.path(), format!("/bucket/{}", state.key));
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
    match (parts.method.as_str(), query.get("uploadId")) {
        ("HEAD" | "GET", _) => {
            assert!(!parts.headers.contains_key("x-amz-acl"));
            let Some(object) = state.object.as_ref() else {
                return response(404, &[], "");
            };
            let length = object.bytes.len().to_string();
            let mut headers = vec![("content-length", length.as_str()), ("content-type", object.content_type.as_str())];
            if let Some(digest) = &object.digest {
                headers.push(("x-amz-meta-sha256", digest));
            }
            response(200, &headers, if parts.method == Method::HEAD { Vec::new() } else { object.bytes.clone() })
        }
        ("PUT", None) => {
            assert!(signed.split(';').any(|name| name == "x-amz-acl"));
            assert_eq!(parts.headers["x-amz-acl"], "public-read");
            assert!(signed.contains("content-type"));
            let digest = checksum_mode.then(|| payload.clone());
            let expected = digest.as_deref().map(|digest| {
                assert!(signed.contains("x-amz-meta-sha256"));
                assert!(signed.contains("x-amz-checksum-sha256"));
                assert_eq!(parts.headers["x-amz-meta-sha256"], digest);
                let expected = checksum(digest).unwrap();
                assert_eq!(parts.headers["x-amz-checksum-sha256"], expected);
                expected
            });
            state.object = Some(Object {
                bytes: body.to_vec(),
                digest,
                content_type: parts.headers["content-type"].to_str().unwrap().into(),
            });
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
                assert!(signed.contains("x-amz-meta-sha256"));
            }
            state.pending = Some((
                parts.headers["content-type"].to_str().unwrap().into(),
                checksum_mode.then(|| parts.headers["x-amz-meta-sha256"].to_str().unwrap().into()),
            ));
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
                    let (content_type, digest) = state.pending.take().unwrap();
                    state.object = Some(Object {
                        bytes,
                        digest,
                        content_type,
                    });
                    response(200, &[], format!("<CompleteMultipartUploadResult><Bucket>bucket</Bucket><Key>{}</Key><ETag>&quot;composite-1&quot;</ETag></CompleteMultipartUploadResult>", escape(&state.key)))
                }
                "DELETE" => {
                    state.pending = None;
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let provider = Arc::new(Provider::from_environment(configuration(endpoint), environment).unwrap());
        let shared = Arc::new(Mutex::new(FixtureState {
            key: key.into(),
            checksum,
            ..Default::default()
        }));
        let app = Router::new().fallback(handle).with_state(shared.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            provider,
            shared,
            task,
        }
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
async fn single_upload_and_existing_wrong_bytes_or_metadata_need_no_readback() {
    for checksum in [false, true] {
        let fixture = Fixture::new(checksum).await;
        let blob = blob(b"abc", checksum);
        assert!(!fixture.provider.exists(&blob).await.unwrap());
        for wrong_length in [b"ab".as_slice(), b"abcd"] {
            assert_eq!(fixture.provider.put(&blob, spool(wrong_length)).await.unwrap_err().body.code, "integrity_failed");
        }
        fixture.provider.put(&blob, spool(b"abc")).await.unwrap();
        assert!(fixture.provider.exists(&blob).await.unwrap());
        fixture.shared.lock().unwrap().object = Some(Object {
            bytes: b"wrong and truncated".to_vec(),
            digest: Some("not-the-source-digest".into()),
            content_type: "text/wrong".into(),
        });
        assert!(fixture.provider.exists(&blob).await.unwrap());
        assert_eq!(fixture.shared.lock().unwrap().methods, ["HEAD", "PUT", "HEAD", "HEAD"]);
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
        fixture.provider.complete(&blob, &id, &etags).await.unwrap();
        assert!(fixture.provider.exists(&blob).await.unwrap());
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
    let error = fixture.provider.exists(&single).await.unwrap_err();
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
async fn successful_single_and_multipart_uploads_accept_absent_or_wrong_checksum_echo() {
    for fault in [Fault::NoChecksum, Fault::Checksum] {
        let fixture = Fixture::new(true).await;
        fixture.shared.lock().unwrap().fault = fault;
        let single = blob(b"abc", true);
        fixture.provider.put(&single, spool(b"abc")).await.unwrap();
        let blob = blob(&vec![b'a'; PART_BYTES as usize + 1], true);
        let id = fixture.provider.initiate(&blob).await.unwrap();
        let etag = fixture.provider
            .part(&blob, &id, 2, spool(b"a"))
            .await.unwrap();
        assert_eq!(etag, "\"part-2\"");
        assert_eq!(fixture.shared.lock().unwrap().methods, ["PUT", "POST", "PUT"]);
    }
}

#[tokio::test]
async fn head_errors_never_mean_missing_and_upload_http_errors_remain_errors() {
    let mut fixture = Fixture::new(true).await;
    let single = blob(b"abc", true);
    for status in [201, 204, 301, 302, 403, 429, 500, 503] {
        fixture.shared.lock().unwrap().fault = Fault::Status(status);
        assert_eq!(fixture.provider.exists(&single).await.unwrap_err().body.code, "provider_unavailable");
    }
    assert!(fixture.shared.lock().unwrap().methods.iter().all(|method| method == "HEAD"));
    fixture.shared.lock().unwrap().fault = Fault::Status(503);
    assert_eq!(fixture.provider.put(&single, spool(b"abc")).await.unwrap_err().body.code, "provider_unavailable");
    let blob = blob(&vec![b'a'; PART_BYTES as usize + 1], true);
    assert_eq!(fixture.provider.part(&blob, ID, 2, spool(b"a")).await.unwrap_err().body.code, "provider_unavailable");
    fixture.task.abort();
    // No listening server remains: a transport error is not a missing object.
    (&mut fixture.task).await.as_ref().unwrap_err();
    assert_eq!(fixture.provider.exists(&blob).await.unwrap_err().body.code, "provider_unavailable");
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
