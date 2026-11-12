//! Trusted-destination callbacks. Only the live request owns its user credential.
use crate::{
    boundary_error::{Error, Result},
    dash_authorization::{safe_denial, Dash},
    upload_sessions::Record,
};
use axum::http::{HeaderMap, StatusCode};
use deploy_core::{
    boundary::strict_json,
    publication::{canonical_uuid, error_http_status, Publication, PublicationExpectation},
    transfer::Inventory,
    validate_site,
};
use reqwest::{Method, RequestBuilder, Url};
use serde::{Deserialize, Serialize};

// A full publication includes both public and private metadata. Do not impose the
// small authorization-receipt bound on realistic multi-megabyte manifests.
const MAX_PUBLICATION_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Serialize)]
struct Event<'a> {
    version: u64,
    event: &'a str,
    event_id: &'a str,
    operation_id: &'a str,
    upload_id: &'a str,
    user_id: u64,
    website_id: u64,
    target: &'a str,
    expected_generation: u64,
    inventory_id: &'a str,
    data: EventData<'a>,
}
#[derive(Serialize)]
struct EventData<'a> {
    inventory: &'a Inventory,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<&'a [serde_json::Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handoff_namespace: Option<&'a str>,
}

fn unavailable() -> Error {
    Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "publication_unavailable",
        "handoff",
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
        target: &record.binding.target,
        inventory_id: &record.inventory_id,
        expected_generation: record.binding.expected_generation,
        namespace: &record.binding.storage_policy.handoff_namespace,
        manifest: &record.inventory.manifest,
    }
}

fn event<'a>(
    record: &'a Record,
    name: &'a str,
    event_id: &'a str,
    files: Option<&'a [serde_json::Value]>,
    ready: bool,
) -> Event<'a> {
    Event {
        version: 1,
        event: name,
        event_id,
        operation_id: &record.operation_id,
        upload_id: &record.upload_id,
        user_id: record.binding.user_id,
        website_id: record.binding.website_id,
        target: &record.binding.target,
        expected_generation: record.binding.expected_generation,
        inventory_id: &record.inventory_id,
        data: EventData {
            inventory: &record.inventory,
            files,
            handoff_namespace: ready
                .then_some(record.binding.storage_policy.handoff_namespace.as_str()),
        },
    }
}

async fn bounded_response(request: RequestBuilder) -> Result<(StatusCode, Vec<u8>)> {
    let response = request.send().await.map_err(|_| unavailable())?;
    let status = response.status();
    Ok((status, bounded_response_bytes(response).await?))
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

fn hook_response(status: StatusCode, bytes: &[u8], event_id: &str, stage: &str) -> Result<()> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Decision {
        version: u64,
        event_id: String,
        decision: String,
    }
    if status != StatusCode::OK {
        let error = safe_denial(status, bytes).unwrap_or_else(unavailable);
        if error.body.code == "hook_rejected" && error.body.stage != stage {
            return Err(unavailable());
        }
        return Err(error);
    }
    let decision: Decision = strict_json(bytes).map_err(|_| unavailable())?;
    if decision.version != 1 || decision.event_id != event_id || decision.decision != "allow" {
        return Err(unavailable());
    }
    Ok(())
}

fn publication_response(
    status: StatusCode,
    bytes: &[u8],
    expected: &PublicationExpectation<'_>,
    inspecting: bool,
) -> Result<Publication> {
    // 4xx/5xx can carry a fully bound durable failure, not just a denial.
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
            "unknown" => {
                status == StatusCode::ACCEPTED
                    || (status == StatusCode::SERVICE_UNAVAILABLE
                        && publication
                            .error
                            .as_ref()
                            .is_some_and(|e| error_http_status(&e.code) == Some(503)))
            }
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
    fn callback_url(&self, record: &Record, suffix: &str) -> Result<Url> {
        if record.binding.service_id != self.service_id()
            || validate_site(&record.binding.website).is_err()
            || !canonical_uuid(&record.operation_id)
            || !canonical_uuid(&record.upload_id)
        {
            return Err(Error::conflict("identity_conflict"));
        }
        self.origin
            .join(&format!(
                "api/v2/websites/{}/takeoff/{suffix}",
                record.binding.website
            ))
            .map_err(|_| unavailable())
    }

    fn callback_request(
        &self,
        method: Method,
        url: Url,
        headers: Option<&HeaderMap>,
    ) -> Result<RequestBuilder> {
        let mut request = self
            .client
            .request(method, url)
            .header("x-takeoff-service-id", self.service_id.clone())
            .header(
                "x-takeoff-service-authorization",
                self.service_authorization.clone(),
            );
        if let Some(headers) = headers {
            request = request.header("authorization", Self::client_header(headers)?);
        }
        Ok(request)
    }

    pub async fn hook(
        &self,
        headers: &HeaderMap,
        record: &Record,
        name: &str,
        event_id: &str,
        files: Option<&[serde_json::Value]>,
    ) -> Result<()> {
        let stage = match (name, files) {
            ("site.pre_upload", None) => "pre_site",
            ("files.pre_upload", Some(files)) if !files.is_empty() => "pre_files",
            ("files.post_upload", Some(files)) if !files.is_empty() => "post_files",
            _ => return Err(Error::invalid()),
        };
        if !canonical_uuid(event_id) {
            return Err(Error::invalid());
        }
        let request = self
            .callback_request(
                Method::POST,
                self.callback_url(record, "events")?,
                Some(headers),
            )?
            .json(&event(record, name, event_id, files, false));
        let (status, bytes) = bounded_response(request)
            .await
            .map_err(|e| at_stage(e, stage))?;
        hook_response(status, &bytes, event_id, stage).map_err(|e| at_stage(e, stage))
    }

    pub async fn site_ready(&self, headers: &HeaderMap, record: &Record) -> Result<Publication> {
        if !canonical_uuid(&record.site_ready_event_id) {
            return Err(Error::invalid());
        }
        let request = self
            .callback_request(
                Method::POST,
                self.callback_url(record, "site-ready")?,
                Some(headers),
            )?
            .json(&event(
                record,
                "site.ready",
                &record.site_ready_event_id,
                None,
                true,
            ));
        let (status, bytes) = bounded_response(request).await?;
        publication_response(status, &bytes, &expectation(record), false)
    }

    /// Service-only observation. A missing operation never grants handoff release.
    pub async fn publication(&self, record: &Record) -> Result<Option<Publication>> {
        let url = self.callback_url(record, &format!("publications/{}", record.operation_id))?;
        let (status, bytes) =
            bounded_response(self.callback_request(Method::GET, url, None)?).await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        publication_response(status, &bytes, &expectation(record), true).map(Some)
    }

    /// Observe closed-scope retention, never infer release from a missing operation.
    pub async fn retention_ack(
        &self,
        record: &Record,
    ) -> Result<Option<crate::handoff::Acknowledgement>> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Retention {
            version: u64,
            operation_id: String,
            website_id: u64,
            target: String,
            handoff: deploy_core::publication::PublicationHandoff,
        }
        let url = self.callback_url(record, &format!("uploads/{}/retention", record.upload_id))?;
        let (status, bytes) =
            bounded_response(self.callback_request(Method::GET, url, None)?).await?;
        if status != StatusCode::OK {
            return Err(unavailable());
        }
        let receipt: Retention = strict_json(&bytes).map_err(|_| unavailable())?;
        let handoff = receipt.handoff;
        if receipt.version != 1
            || receipt.operation_id != record.operation_id
            || receipt.website_id != record.binding.website_id
            || receipt.target != record.binding.target
            || handoff.namespace != record.binding.storage_policy.handoff_namespace
            || handoff.upload_id != record.upload_id
            || handoff.inventory_id != record.inventory_id
            || !matches!(handoff.state.as_str(), "held" | "released")
        {
            return Err(unavailable());
        }
        Ok(
            (handoff.state == "released").then_some(crate::handoff::Acknowledgement {
                namespace: handoff.namespace,
                upload_id: handoff.upload_id,
                inventory_id: handoff.inventory_id,
                state: handoff.state,
            }),
        )
    }

    pub async fn recover(&self, headers: &HeaderMap, record: &Record) -> Result<Publication> {
        #[derive(Serialize)]
        struct Recovery<'a> {
            version: u64,
            upload_id: &'a str,
            inventory_id: &'a str,
        }
        let url = self.callback_url(
            record,
            &format!("publications/{}/recover", record.operation_id),
        )?;
        let request = self
            .callback_request(Method::POST, url, Some(headers))?
            .json(&Recovery {
                version: 1,
                upload_id: &record.upload_id,
                inventory_id: &record.inventory_id,
            });
        let (status, bytes) = bounded_response(request)
            .await
            .map_err(|e| at_stage(e, "recovery"))?;
        publication_response(status, &bytes, &expectation(record), false)
            .map_err(|e| at_stage(e, "recovery"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const EVENT: &str = "36993046-0299-4ed1-b986-98d32244a145";

    #[test]
    fn hooks_require_exact_allow_and_identity() {
        let valid = format!(r#"{{"version":1,"event_id":"{EVENT}","decision":"allow"}}"#);
        assert!(hook_response(StatusCode::OK, valid.as_bytes(), EVENT, "pre_site").is_ok());
        for invalid in [
            valid.replace("allow", "accepted"),
            valid.replace("version\":1", "version\":2"),
            valid.replace(EVENT, "36993046-0299-4ed1-b986-98d32244a146"),
            valid.replace("\"decision\"", "\"extra\":1,\"decision\""),
            valid.replace("\"version\":1", "\"version\":1,\"version\":1"),
        ] {
            assert!(hook_response(StatusCode::OK, invalid.as_bytes(), EVENT, "pre_site").is_err());
        }
        assert!(hook_response(StatusCode::ACCEPTED, valid.as_bytes(), EVENT, "pre_site").is_err());
    }

    #[test]
    fn hook_rejections_preserve_all_safe_fields_without_echoing_diagnostics() {
        let rejection = br#"{"version":1,"error":{"code":"hook_rejected","stage":"pre_files","message":"Upload policy rejected the event","details":{"reason":"invalid_inventory","path":"_emails/receipt.html","field":"sha256","line":3}}}"#;
        let error = hook_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            rejection,
            EVENT,
            "pre_files",
        )
        .unwrap_err();
        assert_eq!(error.body.code, "hook_rejected");
        assert_eq!(error.body.stage, "pre_files");
        assert_eq!(error.body.message, "Upload policy rejected the event");
        assert_eq!(error.body.details.len(), 4);
        assert_eq!(error.body.details["path"], "_emails/receipt.html");
        assert_eq!(error.body.details["line"], 3);
        assert_eq!(
            hook_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                rejection,
                EVENT,
                "post_files"
            )
            .unwrap_err()
            .body
            .code,
            "publication_unavailable"
        );
        let unsafe_body = String::from_utf8(rejection.to_vec())
            .unwrap()
            .replace("invalid_inventory", "Bearer sensitive-token");
        assert_eq!(
            hook_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                unsafe_body.as_bytes(),
                EVENT,
                "pre_files"
            )
            .unwrap_err()
            .body
            .code,
            "publication_unavailable"
        );
    }

    fn manifest() -> deploy_core::boundary::BoundaryManifest {
        deploy_core::boundary::BoundaryManifest {
            version: 1,
            site: "example".into(),
            target: "live".into(),
            upload_id: "7ce8d243-dbad-4e16-85ba-4c0ff94527f9".into(),
            files: vec![],
            private_files: vec![],
            assets: vec![],
        }
    }

    #[test]
    fn publication_http_acceptance_never_overrides_bound_outcome() {
        let manifest = manifest();
        let expected = PublicationExpectation {
            operation_id: "a6dc92c0-23f7-4a03-8a58-ad3b7f463045",
            upload_id: &manifest.upload_id,
            website_id: 42,
            target: "live",
            inventory_id: "3096d774ef57409f5f642406181241fc8958ae9511853f5ac0f2c35ff2310bb5",
            expected_generation: 3,
            namespace: "takeoff-v1",
            manifest: &manifest,
        };
        let mut value = serde_json::json!({
            "version":1,"operation_id":expected.operation_id,"upload_id":expected.upload_id,
            "website_id":42,"target":"live","inventory_id":expected.inventory_id,
            "expected_generation":3,"state":"prepared","result":"unknown",
            "release_id":null,"generation":null,"manifest":null,"error":null,"attempt":1,
            "handoff":{"namespace":"takeoff-v1","upload_id":expected.upload_id,
                "inventory_id":expected.inventory_id,"state":"held"}
        });
        let bytes = serde_json::to_vec(&value).unwrap();
        let accepted =
            publication_response(StatusCode::ACCEPTED, &bytes, &expected, false).unwrap();
        assert!(!accepted.succeeded());
        assert!(publication_response(StatusCode::OK, &bytes, &expected, true).is_ok());
        assert!(
            publication_response(StatusCode::TEMPORARY_REDIRECT, &bytes, &expected, false).is_err()
        );
        value["state"] = "admitted".into();
        value["result"] = "failed".into();
        value["release_id"] = 101.into();
        value["manifest"] = serde_json::to_value(&manifest).unwrap();
        value["error"] = serde_json::json!({"code":"caddy_rejected","stage":"caddy_validate",
            "message":"Edge configuration was rejected","details":{"reason":"configuration_invalid"}});
        let bytes = serde_json::to_vec(&value).unwrap();
        let failed =
            publication_response(StatusCode::BAD_GATEWAY, &bytes, &expected, false).unwrap();
        assert!(!failed.succeeded());
        assert_eq!(
            failed.error.unwrap().details["reason"],
            "configuration_invalid"
        );
        assert!(publication_response(StatusCode::ACCEPTED, &bytes, &expected, false).is_err());
        assert!(publication_response(StatusCode::OK, &bytes, &expected, true).is_ok());
        value["state"] = "committed".into();
        value["result"] = "succeeded".into();
        value["generation"] = 4.into();
        value["error"] = serde_json::Value::Null;
        value["handoff"]["state"] = "released".into();
        let bytes = serde_json::to_vec(&value).unwrap();
        assert!(
            publication_response(StatusCode::OK, &bytes, &expected, false)
                .unwrap()
                .succeeded()
        );
        assert!(publication_response(StatusCode::ACCEPTED, &bytes, &expected, false).is_err());
        value["manifest"]["private_files"] =
            serde_json::json!([{"path":"_emails/extra.html","size":0,"sha256":"a".repeat(64)}]);
        assert!(publication_response(
            StatusCode::OK,
            &serde_json::to_vec(&value).unwrap(),
            &expected,
            true
        )
        .is_err());
    }

    #[test]
    fn unbound_denials_are_safe_structured_errors_not_publication_results() {
        let body = br#"{"version":1,"error":{"code":"invalid_token","stage":"authorization","message":"Invalid client credential","details":{"reason":"expired"}}}"#;
        let manifest = manifest();
        let expected = PublicationExpectation {
            operation_id: EVENT,
            upload_id: &manifest.upload_id,
            website_id: 42,
            target: "live",
            inventory_id: "",
            expected_generation: 0,
            namespace: "takeoff-v1",
            manifest: &manifest,
        };
        let error =
            publication_response(StatusCode::UNAUTHORIZED, body, &expected, false).unwrap_err();
        assert_eq!(error.body.code, "invalid_token");
        assert_eq!(error.body.stage, "authorization");
        assert_eq!(error.body.message, "Invalid client credential");
        assert_eq!(error.body.details["reason"], "expired");
        assert_eq!(
            publication_response(StatusCode::FORBIDDEN, body, &expected, false)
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
            // The client intentionally disconnects on over-limit/redirect cases.
            let _ = socket.write_all(&response).await;
        });
        (url, rx, task)
    }

    fn configured_dash(origin: &str) -> Dash {
        Dash::new(
            origin,
            "daemon",
            "synthetic-service-secret-at-least-32-bytes",
            "local",
            "takeoff-v1",
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn callbacks_share_credential_scope_and_never_follow_redirects() {
        for user in [true, false] {
            let (url, request, task) = fixture(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
            )
            .await;
            let dash = configured_dash(url.as_str());
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                "Bearer current-client-token".parse().unwrap(),
            );
            let builder = dash
                .callback_request(Method::POST, url, user.then_some(&headers))
                .unwrap()
                .json(&serde_json::json!({"version":1}));
            bounded_response(builder).await.unwrap();
            let request = String::from_utf8(request.await.unwrap()).unwrap();
            let head = request.to_ascii_lowercase();
            assert!(head.contains("x-takeoff-service-id: daemon\r\n"));
            assert!(head.contains("x-takeoff-service-authorization: bearer synthetic-service-secret-at-least-32-bytes\r\n"));
            assert_eq!(
                head.contains("\r\nauthorization: bearer current-client-token\r\n"),
                user
            );
            assert_eq!(request.split("\r\n\r\n").nth(1).unwrap(), "{\"version\":1}");
            task.await.unwrap();
        }
        let (url, request, task) = fixture(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()).await;
        let dash = configured_dash(url.as_str());
        let (status, _) = bounded_response(dash.callback_request(Method::GET, url, None).unwrap())
            .await
            .unwrap();
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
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
            bounded_response(dash.callback_request(Method::GET, url, None).unwrap())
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
            bounded_response(dash.callback_request(Method::GET, url, None).unwrap())
                .await
                .unwrap_err()
                .body
                .code,
            "publication_unavailable"
        );
        request.await.unwrap();
        task.await.unwrap();
    }
}
