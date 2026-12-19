//! Generic completed-build publication. Only the live request owns its user token.
use crate::{
    boundary_error::{Error, Result},
    dash_authorization::{safe_denial, Dash},
    upload_sessions::Record,
};
use axum::http::{HeaderMap, StatusCode};
use deploy_core::{
    boundary::BoundaryManifest,
    publication::{canonical_uuid, error_http_status, Publication, PublicationExpectation},
    validate_site,
};
use reqwest::{Method, RequestBuilder, Url};
use serde::Serialize;

// Mixed public/private manifests can legitimately exceed the authorization bound.
const MAX_PUBLICATION_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_RETRY_AFTER_SECS: u64 = 30;

pub struct DashPublication {
    pub publication: Publication,
    pub server_timing: Vec<String>,
    pub retry_after: Option<u64>,
}

#[derive(Serialize)]
struct Publish<'a> {
    version: u64,
    operation_id: &'a str,
    upload_id: &'a str,
    branch: &'a str,
    expected_generation: u64,
    manifest_id: &'a str,
    manifest: &'a BoundaryManifest,
}

#[derive(Serialize)]
struct Recovery<'a> {
    version: u64,
    upload_id: &'a str,
    manifest_id: &'a str,
}

fn unavailable() -> Error {
    Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "publication_unavailable",
        "build",
        "Dash publication is unavailable",
    )
}

fn at_stage(mut error: Error, stage: &str) -> Error {
    if error.body.code == "publication_unavailable" {
        error.body.stage = stage.into();
    }
    error
}

fn expectation(record: &Record) -> PublicationExpectation<'_> {
    PublicationExpectation {
        operation_id: &record.operation_id,
        upload_id: &record.upload_id,
        website_id: record.binding.website_id,
        branch: &record.binding.branch,
        manifest_id: &record.manifest_id,
        expected_generation: record.binding.expected_generation,
        manifest: &record.inventory.manifest,
    }
}

struct ResponseMeta {
    status: StatusCode,
    timings: Vec<String>,
    retry_after: Option<u64>,
    bytes: Vec<u8>,
}

pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let mut values = headers.get_all("retry-after").iter();
    let raw = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let text = raw.to_str().ok()?.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds = text.parse::<u64>().ok()?;
    (seconds <= MAX_RETRY_AFTER_SECS).then_some(seconds)
}

async fn bounded_response_meta(request: RequestBuilder) -> Result<ResponseMeta> {
    let response = request.send().await.map_err(|_| unavailable())?;
    let status = response.status();
    let timings = response
        .headers()
        .get_all("server-timing")
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    let retry_after = parse_retry_after(response.headers());
    let bytes = bounded_response_bytes(response).await?;
    Ok(ResponseMeta {
        status,
        timings,
        retry_after,
        bytes,
    })
}

#[cfg(test)]
async fn bounded_response(request: RequestBuilder) -> Result<(StatusCode, Vec<u8>)> {
    let meta = bounded_response_meta(request).await?;
    Ok((meta.status, meta.bytes))
}

pub(crate) async fn bounded_response_bytes(mut response: reqwest::Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_PUBLICATION_RESPONSE_BYTES as u64)
    {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        if chunk.len() > MAX_PUBLICATION_RESPONSE_BYTES.saturating_sub(bytes.len()) {
            return Err(unavailable());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn publication_response(
    status: StatusCode,
    bytes: &[u8],
    expected: &PublicationExpectation<'_>,
    inspecting: bool,
) -> Result<Publication> {
    // Error statuses can carry a fully bound durable outcome, not just a denial.
    let publication = match Publication::parse(bytes) {
        Ok(publication) => publication,
        Err(_) if status.is_client_error() || status.is_server_error() => {
            return Err(safe_denial(status, bytes).unwrap_or_else(unavailable))
        }
        Err(_) => return Err(unavailable()),
    };
    publication.validate(expected).map_err(|_| unavailable())?;
    let consistent = if inspecting {
        status == StatusCode::OK
    } else {
        match publication.result.as_str() {
            "succeeded" => status == StatusCode::OK,
            "pending" => status == StatusCode::ACCEPTED,
            "unknown" => status == StatusCode::SERVICE_UNAVAILABLE,
            "failed" => publication
                .error
                .as_ref()
                .is_some_and(|e| error_http_status(&e.code) == Some(status.as_u16())),
            _ => false,
        }
    };
    if !consistent {
        return Err(unavailable());
    }
    Ok(publication)
}

impl Dash {
    fn publication_url(&self, record: &Record, suffix: &str) -> Result<Url> {
        if validate_site(&record.binding.website).is_err()
            || !canonical_uuid(&record.operation_id)
            || !canonical_uuid(&record.upload_id)
        {
            return Err(Error::conflict("identity_conflict"));
        }
        self.origin
            .join(&format!(
                "api/v1/sites/{}/{suffix}",
                record.binding.website
            ))
            .map_err(|_| unavailable())
    }

    fn publication_request(
        &self,
        method: Method,
        url: Url,
        headers: &HeaderMap,
    ) -> Result<RequestBuilder> {
        self.client_request(self.client.request(method, url), headers)
    }

    pub async fn publish(
        &self,
        headers: &HeaderMap,
        record: &Record,
    ) -> Result<DashPublication> {
        let request = self
            .publication_request(
                Method::POST,
                self.publication_url(record, "publications")?,
                headers,
            )?
            .json(&Publish {
                version: 1,
                operation_id: &record.operation_id,
                upload_id: &record.upload_id,
                branch: &record.binding.branch,
                expected_generation: record.binding.expected_generation,
                manifest_id: &record.manifest_id,
                manifest: &record.inventory.manifest,
            });
        let meta = bounded_response_meta(request).await?;
        let publication = publication_response(meta.status, &meta.bytes, &expectation(record), false)?;
        let retry_after = (publication.result == "pending")
            .then_some(meta.retry_after)
            .flatten();
        Ok(DashPublication {
            publication,
            server_timing: meta.timings,
            retry_after,
        })
    }

    /// Observing a lost response requires both the client and service credentials.
    pub async fn publication(&self, headers: &HeaderMap, record: &Record) -> Result<Option<DashPublication>> {
        let url = self.publication_url(record, &format!("publications/{}", record.operation_id))?;
        let meta =
            bounded_response_meta(self.publication_request(Method::GET, url, headers)?).await?;
        if meta.status == StatusCode::NOT_FOUND
            && safe_denial(meta.status, &meta.bytes)
                .is_some_and(|e| e.body.code == "operation_not_found")
        {
            return Ok(None);
        }
        let publication =
            publication_response(meta.status, &meta.bytes, &expectation(record), true)?;
        let retry_after = (publication.result == "pending")
            .then_some(meta.retry_after)
            .flatten();
        Ok(Some(DashPublication {
            publication,
            server_timing: meta.timings,
            retry_after,
        }))
    }

    pub async fn recover(
        &self,
        headers: &HeaderMap,
        record: &Record,
    ) -> Result<DashPublication> {
        let url = self.publication_url(
            record,
            &format!("publications/{}/recover", record.operation_id),
        )?;
        let request = self
            .publication_request(Method::POST, url, headers)?
            .json(&Recovery {
                version: 1,
                upload_id: &record.upload_id,
                manifest_id: &record.manifest_id,
            });
        let meta = bounded_response_meta(request)
            .await
            .map_err(|e| at_stage(e, "recovery"))?;
        let publication =
            publication_response(meta.status, &meta.bytes, &expectation(record), false)
                .map_err(|e| at_stage(e, "recovery"))?;
        let retry_after = (publication.result == "pending")
            .then_some(meta.retry_after)
            .flatten();
        Ok(DashPublication {
            publication,
            server_timing: meta.timings,
            retry_after,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deploy_core::transfer::manifest_digest;
    use serde_json::{json, Value};

    const UPLOAD: &str = "7ce8d243-dbad-4e16-85ba-4c0ff94527f9";
    const OPERATION: &str = "9d8297c5-6554-4b37-9299-e3aa73ee8dea";

    fn manifest() -> BoundaryManifest {
        BoundaryManifest {
            version: 1,
            site: "example".into(),
            branch: "main".into(),
            upload_id: UPLOAD.into(),
            files: vec![],
            private_files: vec![],
            assets: vec![],
        }
    }

    fn expected<'a>(manifest: &'a BoundaryManifest, digest: &'a str) -> PublicationExpectation<'a> {
        PublicationExpectation {
            operation_id: OPERATION,
            upload_id: UPLOAD,
            website_id: 42,
            branch: "main",
            manifest_id: digest,
            expected_generation: 3,
            manifest,
        }
    }

    fn outcome() -> Value {
        let manifest = manifest();
        json!({"version":1,"operation_id":OPERATION,"upload_id":UPLOAD,"website_id":42,
            "branch":"main","manifest_id":manifest_digest(&manifest),"expected_generation":3,
            "state":"committed","result":"succeeded","release_id":101,"generation":4,
            "manifest":manifest,"error":null,"attempt":1,"original_evidence":null})
    }

    #[test]
    fn publication_and_recovery_have_exact_generic_bodies() {
        let manifest = manifest();
        let digest = manifest_digest(&manifest);
        let publish = serde_json::to_value(Publish {
            version: 1,
            operation_id: OPERATION,
            upload_id: UPLOAD,
            branch: "main",
            expected_generation: 3,
            manifest_id: &digest,
            manifest: &manifest,
        })
        .unwrap();
        assert_eq!(
            publish,
            json!({"version":1,"operation_id":OPERATION,"upload_id":UPLOAD,
            "branch":"main","expected_generation":3,"manifest_id":digest,"manifest":manifest})
        );
        // Shared with Dash test_takeoff_protocol.py, including nested identity.
        use sha2::{Digest, Sha256};
        assert_eq!(
            format!("{:x}", Sha256::digest(serde_json::to_vec(&publish).unwrap())),
            "17686024c3cea724d849ff7d30c497979d06293fe8a4071d9607ccbca3e76b76"
        );
        assert_eq!(
            serde_json::to_value(Recovery {
                version: 1,
                upload_id: UPLOAD,
                manifest_id: &digest,
            })
            .unwrap(),
            json!({"version":1,"upload_id":UPLOAD,"manifest_id":digest})
        );
    }

    #[test]
    fn http_status_never_overrides_the_bound_publication_outcome() {
        let manifest = manifest();
        let digest = manifest_digest(&manifest);
        let expected = expected(&manifest, &digest);
        let mut value = outcome();
        assert!(publication_response(
            StatusCode::OK,
            &serde_json::to_vec(&value).unwrap(),
            &expected,
            false
        )
        .unwrap()
        .succeeded());
        assert!(publication_response(
            StatusCode::ACCEPTED,
            &serde_json::to_vec(&value).unwrap(),
            &expected,
            false
        )
        .is_err());
        value["state"] = json!("prepared");
        value["result"] = json!("pending");
        value["release_id"] = Value::Null;
        value["generation"] = Value::Null;
        let bytes = serde_json::to_vec(&value).unwrap();
        assert!(
            !publication_response(StatusCode::ACCEPTED, &bytes, &expected, false)
                .unwrap()
                .succeeded()
        );
        assert!(publication_response(StatusCode::OK, &bytes, &expected, false).is_err());
        value["result"] = json!("unknown");
        let bytes = serde_json::to_vec(&value).unwrap();
        assert!(
            publication_response(StatusCode::SERVICE_UNAVAILABLE, &bytes, &expected, false).is_ok()
        );
        assert!(publication_response(StatusCode::ACCEPTED, &bytes, &expected, false).is_err());
        assert!(publication_response(StatusCode::OK, &bytes, &expected, true).is_ok());
        value["state"] = json!("rejected");
        value["result"] = json!("failed");
        value["error"] = json!({"code":"invalid_build","stage":"build",
            "message":"Completed build changed during validation","details":{}});
        let bytes = serde_json::to_vec(&value).unwrap();
        let failure =
            publication_response(StatusCode::UNPROCESSABLE_ENTITY, &bytes, &expected, false)
                .unwrap();
        assert_eq!(
            failure.error.unwrap().message,
            "Completed build changed during validation"
        );
        assert!(publication_response(StatusCode::OK, &bytes, &expected, true).is_ok());
        assert!(publication_response(StatusCode::ACCEPTED, &bytes, &expected, false).is_err());
    }

    #[test]
    fn mismatched_identity_and_safe_unbound_denials_cannot_become_outcomes() {
        let manifest = manifest();
        let digest = manifest_digest(&manifest);
        let expected = expected(&manifest, &digest);
        for (field, replacement) in [
            ("upload_id", json!(OPERATION)),
            ("operation_id", json!(UPLOAD)),
            ("manifest_id", json!("a".repeat(64))),
            ("website_id", json!(43)),
            ("expected_generation", json!(4)),
        ] {
            let mut value = outcome();
            value[field] = replacement;
            assert!(publication_response(
                StatusCode::OK,
                &serde_json::to_vec(&value).unwrap(),
                &expected,
                true
            )
            .is_err());
        }
        let denial = br#"{"version":1,"error":{"code":"identity_conflict","stage":"build","message":"Publication identity conflicts","details":{"reason":"request_changed"}}}"#;
        let error =
            publication_response(StatusCode::CONFLICT, denial, &expected, false).unwrap_err();
        assert_eq!(error.body.message, "Publication identity conflicts");
        assert_eq!(error.body.details["reason"], "request_changed");
        assert_eq!(
            publication_response(StatusCode::UNAUTHORIZED, denial, &expected, false)
                .unwrap_err()
                .body
                .code,
            "publication_unavailable"
        );
        let unsafe_body = String::from_utf8(denial.to_vec())
            .unwrap()
            .replace("Publication identity conflicts", "Bearer sensitive-token");
        assert_eq!(
            publication_response(
                StatusCode::CONFLICT,
                unsafe_body.as_bytes(),
                &expected,
                false
            )
            .unwrap_err()
            .body
            .code,
            "publication_unavailable"
        );
    }

    async fn fixture(
        response: Vec<u8>,
    ) -> (
        Url,
        tokio::sync::oneshot::Receiver<Vec<u8>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let count = socket.read(&mut chunk).await.unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if let Some(end) = request.windows(4).position(|s| s == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length:")
                                .map(|n| n.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let _ = tx.send(request);
            let _ = socket.write_all(&response).await;
        });
        (url, rx, task)
    }

    fn configured_dash(origin: &str) -> Dash {
        Dash::new(
            origin,
            "synthetic-service-secret-at-least-32-bytes",
            None,
        )
        .unwrap()
    }

    fn client_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer current-client-token".parse().unwrap());
        headers
    }

    #[tokio::test]
    async fn generic_requests_scope_credentials_and_never_follow_redirects() {
        let headers = client_headers();
        for method in [Method::POST, Method::GET] {
            let (url, request, task) = fixture(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
            )
            .await;
            let dash = configured_dash(url.as_str());
            let submit = method == Method::POST;
            let request_builder = dash.publication_request(method, url, &headers).unwrap();
            let request_builder = if submit {
                request_builder.json(&json!({"version":1}))
            } else {
                request_builder
            };
            bounded_response(request_builder).await.unwrap();
            let request = String::from_utf8(request.await.unwrap()).unwrap();
            let head = request.to_ascii_lowercase();
            assert!(!head.contains("x-dash-service-id:"));
            assert!(head.contains("x-website-protocol-version: 1\r\n"));
            assert!(head.contains("x-dash-service-authorization: bearer synthetic-service-secret-at-least-32-bytes\r\n"));
            assert!(!head.contains("x-takeoff-"));
            assert!(head.contains("\r\nauthorization: bearer current-client-token\r\n"));
            let expected_body = if submit { r#"{"version":1}"# } else { "" };
            assert_eq!(request.split_once("\r\n\r\n").unwrap().1, expected_body);
            task.await.unwrap();
        }
        let (url, request, task) = fixture(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()).await;
        let dash = configured_dash(url.as_str());
        assert_eq!(
            bounded_response(dash.publication_request(Method::GET, url, &client_headers()).unwrap())
                .await
                .unwrap()
                .0,
            StatusCode::TEMPORARY_REDIRECT
        );
        request.await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn response_bound_permits_full_manifests_and_rejects_excessive_lengths() {
        let length = 16 * 1024 * 1024 + 1024;
        let mut response =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
                .into_bytes();
        response.resize(response.len() + length, b' ');
        let (url, request, task) = fixture(response).await;
        let dash = configured_dash(url.as_str());
        assert_eq!(
            bounded_response(dash.publication_request(Method::GET, url, &client_headers()).unwrap())
                .await
                .unwrap()
                .1
                .len(),
            length
        );
        request.await.unwrap();
        task.await.unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_PUBLICATION_RESPONSE_BYTES + 1
        )
        .into_bytes();
        let (url, request, task) = fixture(response).await;
        let dash = configured_dash(url.as_str());
        assert_eq!(
            bounded_response(dash.publication_request(Method::GET, url, &client_headers()).unwrap())
                .await
                .unwrap_err()
                .body
                .code,
            "publication_unavailable"
        );
        request.await.unwrap();
        task.await.unwrap();
    }
    #[test]
    fn callbacks_reject_incomplete_mixed_or_historical_current_operation_envelopes() {
        let manifest = manifest();
        let digest = manifest_digest(&manifest);
        let expected = expected(&manifest, &digest);
        let mut invalid = Vec::new();
        for field in ["original_evidence", "manifest", "manifest_id", "generation", "release_id", "error"] {
            let mut value = outcome();
            value.as_object_mut().unwrap().remove(field);
            invalid.push(value);
        }
        for (pointer, replacement) in [
            ("/version", json!(2)), ("/version", json!(true)),
            ("/branch", json!("preview")), ("/manifest/version", json!(2)),
            ("/manifest/branch", json!("preview")), ("/manifest_id", Value::Null),
            ("/manifest", Value::Null), ("/manifest/files", Value::Null),
            ("/manifest/private_files", Value::Null), ("/attempt", json!(0)),
            ("/generation", json!(true)), ("/website_id", json!(9007199254740992u64)),
            ("/original_evidence", json!({"protocol":"completed_build","version":1,"destination":"live",
                "manifest_id":digest,"request_fingerprint":null,"release_json_sha256":null})),
        ] {
            let mut value = outcome();
            *value.pointer_mut(pointer).unwrap() = replacement;
            invalid.push(value);
        }
        let mut mixed = outcome();
        mixed["target"] = json!("live");
        invalid.push(mixed);
        let mut historical = outcome();
        historical["manifest"]["target"] = json!("live");
        historical["manifest"]["version"] = json!(1);
        historical["manifest"].as_object_mut().unwrap().remove("branch");
        invalid.push(historical);
        for value in invalid {
            for inspecting in [true, false] {
                assert_eq!(publication_response(StatusCode::OK,
                    &serde_json::to_vec(&value).unwrap(), &expected, inspecting)
                    .unwrap_err().body.code, "publication_unavailable", "{value}");
            }
        }
        let bytes = serde_json::to_string(&outcome()).unwrap()
            .replacen("\"version\":1", "\"version\":1,\"version\":1", 1);
        assert!(publication_response(StatusCode::OK, bytes.as_bytes(), &expected, true).is_err());
    }

    #[test]
    fn parse_retry_after_accepts_only_single_ascii_integers_in_range() {
        let parse_one = |values: &[&str]| {
            let mut headers = reqwest::header::HeaderMap::new();
            for value in values {
                headers.append(
                    reqwest::header::RETRY_AFTER,
                    reqwest::header::HeaderValue::from_str(value).unwrap(),
                );
            }
            parse_retry_after(&headers)
        };
        assert_eq!(parse_one(&[]), None);
        assert_eq!(parse_one(&["0"]), Some(0));
        assert_eq!(parse_one(&["1"]), Some(1));
        assert_eq!(parse_one(&[" 15 "]), Some(15));
        assert_eq!(parse_one(&["30"]), Some(30));
        for bad in [
            &["31"][..],
            &["-1"][..],
            &["+1"][..],
            &["1.5"][..],
            &[""][..],
            &["   "][..],
            &["abc"][..],
            &["1, 2"][..],
            &["Wed, 21 Oct 2015 07:28:00 GMT"][..],
            &["1", "2"][..],
        ] {
            assert_eq!(parse_one(bad), None, "expected {bad:?} to be dropped");
        }
    }
}
