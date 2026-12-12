use crate::boundary_error::{Error, Result};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use deploy_core::{boundary::*, validate_site};
use reqwest::{redirect::Policy, Client, RequestBuilder, Url};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    time::Duration,
};

#[derive(clap::Args)]
pub struct Configuration {
    #[arg(long)]
    pub dash_origin: String,
    #[arg(long)]
    pub dash_ca_file: Option<PathBuf>,
}
pub struct Dash {
    pub(crate) client: Client,
    pub(crate) origin: Url,
    pub(crate) service_authorization: HeaderValue,
}
fn safe_url(value: &str) -> std::result::Result<Url, &'static str> {
    let url = Url::parse(value).map_err(|_| "invalid URL")?;
    let loopback = url.host_str().is_some_and(|h| {
        h == "localhost"
            || h.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("require HTTPS (or loopback HTTP), without credentials, query or fragment");
    }
    Ok(url)
}
pub(crate) fn validate_policy(website: &str, policy: &StoragePolicy) -> Result<()> {
    policy.validate_for_site(website).map_err(|_| Error::unavailable())
}
impl Dash {
    pub fn from_configuration(
        config: Configuration,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        Self::from_environment(config, |name| std::env::var(name))
    }
    fn from_environment(
        config: Configuration,
        environment: impl Fn(&str) -> std::result::Result<String, std::env::VarError>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let secret = environment("TAKEOFF_DASH_SERVICE_SECRET")
            .map_err(|_| "missing or invalid TAKEOFF_DASH_SERVICE_SECRET")?;
        let ca = config.dash_ca_file.map(std::fs::read).transpose()?;
        Self::new(
            &config.dash_origin,
            &secret,
            ca.as_deref(),
        )
    }
    pub fn new(
        origin: &str,
        secret: &str,
        ca: Option<&[u8]>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let origin = safe_url(origin)?;
        if origin.path() != "/"
            || secret.len() < 32
            || secret.len() > 8192
            || !secret.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err("invalid Dash origin or service secret".into());
        }
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5));
        if let Some(pem) = ca {
            let certificates = reqwest::Certificate::from_pem_bundle(pem)?;
            if certificates.is_empty() {
                return Err("dash-ca-file contains no certificates".into());
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        let mut service_authorization = HeaderValue::from_str(&format!("Bearer {secret}"))?;
        service_authorization.set_sensitive(true);
        Ok(Self {
            client: builder.build()?,
            origin,
            service_authorization,
        })
    }
    pub async fn preflight(&self) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let response = self.client.get(self.origin.join("hello")?).send().await;
        if !response.is_ok_and(|reply| reply.status() == reqwest::StatusCode::OK) {
            return Err(
                "Dash API unavailable or untrusted; check --dash-origin and --dash-ca-file".into(),
            );
        }
        Ok(())
    }
    // Only the digest survives a request. Dash validates the session (including
    // refreshed tokens) and atomically binds the actual upload and operation IDs.
    pub fn intent_digest(headers: &HeaderMap) -> Result<Option<String>> {
        Ok(Self::intent(headers)?.map(|v| format!("{:x}", Sha256::digest(v.as_bytes()))))
    }
    fn intent(headers: &HeaderMap) -> Result<Option<HeaderValue>> {
        let mut values = headers.get_all(PUBLISH_INTENT).iter();
        let Some(mut intent) = values.next().cloned() else {
            return Ok(None);
        };
        if values.next().is_some()
            || !intent.to_str().is_ok_and(deploy_core::publication::canonical_uuid)
        {
            return Err(Error::invalid());
        }
        intent.set_sensitive(true);
        Ok(Some(intent))
    }
    pub(crate) fn client_request(
        request: RequestBuilder,
        headers: &HeaderMap,
    ) -> Result<RequestBuilder> {
        let mut request = request
            .header("authorization", Self::client_header(headers)?)
            .header("x-website-protocol-version", "1");
        if let Some(intent) = Self::intent(headers)? {
            request = request.header(PUBLISH_INTENT, intent);
        }
        Ok(request)
    }
    /// Read existing owner-scoped website metadata with the client credential only.
    pub async fn website(&self, headers: &HeaderMap, website: &str) -> Result<serde_json::Value> {
        validate_site(website).map_err(|_| Error::invalid())?;
        let request = self.client
            .get(self.origin.join(&format!("api/v1/sites/{website}?include=branches"))
                .map_err(|_| Error::unavailable())?);
        let mut response = Self::client_request(request, headers)?
            .send().await.map_err(|_| Error::unavailable())?;
        let status = response.status();
        if response.content_length().is_some_and(|n| n > 65536) {
            return Err(Error::unavailable());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::unavailable())? {
            if chunk.len() > 65536usize.saturating_sub(bytes.len()) {
                return Err(Error::unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        if status != StatusCode::OK {
            return Err(match status {
                StatusCode::UNAUTHORIZED => invalid_token(),
                StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Error::missing(),
                _ => Error::unavailable(),
            });
        }
        crate::server_timing::authenticated();
        Self::protocol(headers)?;
        let value: serde_json::Value = strict_json(&bytes).map_err(|_| Error::unavailable())?;
        if value["slug"].as_str() != Some(website)
            || !value["id"].as_u64().is_some_and(|id| id > 0 && id <= MAX_SAFE_INTEGER)
        {
            return Err(Error::unavailable());
        }
        // Never forward opaque metadata, private filesystem paths or Git remotes.
        Ok(serde_json::json!({
            "id": value["id"], "slug": value["slug"],
            "default_branch": value["default_branch"], "live_url": value["live_url"],
            "branches": value["branches"].as_array().map(|branches| branches.iter().map(|branch|
                serde_json::json!({"name": branch["name"], "url": branch["url"]})
            ).collect::<Vec<_>>()),
        }))
    }
    /// Error-only token check: it must not infer or resolve a publication branch.
    pub async fn authenticate(&self, headers: &HeaderMap) -> Result<()> {
        let credential = Self::client_header(headers)?;
        let response = self.client
            .get(self.origin.join("api/v1/me").map_err(|_| Error::unavailable())?)
            .header("authorization", credential)
            .send().await.map_err(|_| Error::unavailable())?;
        match response.status() {
            StatusCode::OK => {
                crate::server_timing::authenticated();
                Ok(())
            }
            StatusCode::UNAUTHORIZED => Err(invalid_token()),
            _ => Err(Error::unavailable()),
        }
    }
    pub fn protocol(headers: &HeaderMap) -> Result<()> {
        let mut values = headers.get_all("x-website-protocol-version").iter();
        if values.next().is_some_and(|v| v == "1") && values.next().is_none() {
            Ok(())
        } else {
            Err(Error::protocol())
        }
    }
    pub fn client_header(headers: &HeaderMap) -> Result<HeaderValue> {
        if headers
            .keys()
            .any(|h| h.as_str().starts_with("x-dash-service-"))
        {
            return Err(Error::new(
                StatusCode::UNAUTHORIZED,
                "invalid_service",
                "authorization",
                "Client service headers are forbidden",
            ));
        }
        let values = headers.get_all("authorization").iter().collect::<Vec<_>>();
        let value = values
            .first()
            .filter(|_| values.len() == 1)
            .ok_or_else(invalid_token)?;
        let token = value
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|v| !v.is_empty() && v.len() <= 8192 && v.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or_else(invalid_token)?;
        let mut value =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| invalid_token())?;
        value.set_sensitive(true);
        Ok(value)
    }
    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        website: &str,
        branch: &str,
        deploy_id: &str,
        action: Action,
    ) -> Result<Authorization> {
        if headers.contains_key(PUBLISH_INTENT) && branch != "main" {
            return Err(Error::invalid());
        }
        validate_site(website).map_err(|_| Error::invalid())?;
        if !deploy_core::publication::canonical_uuid(deploy_id) {
            return Err(Error::invalid());
        }
        let request = AuthorizationRequest {
            version: 1,
            action,
            branch: branch.into(),
            deploy_id: deploy_id.into(),
        };
        let post = self
            .client
            .post(
                self.origin
                    .join(&format!("api/v1/sites/{website}/authorize"))
                    .map_err(|_| Error::unavailable())?,
            );
        let mut response = Self::client_request(post, headers)?
            .header(
                "x-dash-service-authorization",
                self.service_authorization.clone(),
            )
            .json(&request)
            .send()
            .await
            .map_err(|_| Error::unavailable())?;
        let status = response.status();
        if response.content_length().is_some_and(|n| n > 65536) {
            return Err(Error::unavailable());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::unavailable())? {
            if chunk.len() > 65536usize.saturating_sub(bytes.len()) {
                return Err(Error::unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        if status != StatusCode::OK {
            let error = denial(status, &bytes);
            if !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                Self::protocol(headers)?;
            }
            return Err(error);
        }
        let decision: Authorization = strict_json(&bytes).map_err(|_| Error::unavailable())?;
        self.validate(&decision, &request, website)?;
        crate::server_timing::authenticated();
        Self::protocol(headers)?;
        if branch == "live" {
            return Err(Error::obsolete_branch());
        }
        deploy_core::validate_branch(branch).map_err(|_| Error::invalid())?;
        Ok(decision)
    }
    fn validate(
        &self,
        a: &Authorization,
        request: &AuthorizationRequest,
        website: &str,
    ) -> Result<()> {
        let p = &a.storage_policy;
        if a.version != 1
            || a.user_id == 0
            || a.website_id == 0
            || a.user_id > MAX_SAFE_INTEGER
            || a.website_id > MAX_SAFE_INTEGER
            || a.expected_generation > MAX_SAFE_INTEGER
            || a.action != request.action
            || a.deploy_id != request.deploy_id
            || a.website != website
            || a.branch != request.branch
            || validate_policy(website, p).is_err()
            || a.token_expires_at
                .as_ref()
                .is_some_and(|s| !valid_timestamp(s))
        {
            return Err(Error::unavailable());
        }
        Ok(())
    }
}
fn valid_timestamp(s: &str) -> bool {
    // Informational only: never used as a grant, deadline or authorization cache.
    let b = s.as_bytes();
    if b.len() < 20
        || b.len() > 30
        || b.last() != Some(&b'Z')
        || ![4, 7, 10, 13, 16]
            .into_iter()
            .zip(b"--T::")
            .all(|(i, c)| b[i] == *c)
        || !b[..19]
            .iter()
            .enumerate()
            .all(|(i, c)| [4, 7, 10, 13, 16].contains(&i) || c.is_ascii_digit())
    {
        return false;
    }
    if b.len() != 20
        && (b[19] != b'.' || b.len() == 21 || !b[20..b.len() - 1].iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    let number = |start, end| s[start..end].parse::<u32>().expect("ASCII digits");
    let year = number(0, 4);
    let month = number(5, 7);
    let day = number(8, 10);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    year > 0
        && day > 0
        && day <= days
        && number(11, 13) < 24
        && number(14, 16) < 60
        && number(17, 19) < 60
}
fn invalid_token() -> Error {
    Error::new(
        StatusCode::UNAUTHORIZED,
        "invalid_token",
        "authorization",
        "A current Dash bearer token is required",
    )
}
fn denial(status: StatusCode, bytes: &[u8]) -> Error {
    safe_denial(status, bytes).unwrap_or_else(Error::unavailable)
}

pub(crate) fn safe_denial(status: StatusCode, bytes: &[u8]) -> Option<Error> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Denial {
        version: u64,
        error: BoundaryError,
    }
    let body = strict_json::<Denial>(bytes).ok()?;
    if body.version != 1
        || deploy_core::publication::error_http_status(&body.error.code) != Some(status.as_u16())
        || deploy_core::publication::validate_safe_error(&body.error).is_err()
    {
        return None;
    }
    Some(Error {
        status,
        body: body.error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_rejects_unsafe_destinations_and_ca_configuration() {
        for url in [
            "http://example.invalid",
            "https://user:password@example.invalid",
            "https://example.invalid/path",
            "https://example.invalid?token=no",
            "file:///tmp/callback",
        ] {
            assert!(Dash::new(
                url,
                "synthetic-service-secret-at-least-32-bytes",
                None
            )
            .is_err());
        }
        assert!(Dash::new(
            "https://example.invalid",
            "synthetic-service-secret-at-least-32-bytes",
            Some(b"invalid CA")
        )
        .is_err());
    }
    #[test]
    fn credentials_have_exact_header_scope() {
        let mut headers = HeaderMap::new();
        headers.append("authorization", "Bearer first-token".parse().unwrap());
        headers.append("authorization", "Bearer second-token".parse().unwrap());
        assert!(Dash::client_header(&headers).is_err());
        for value in [
            "Bearer ",
            "Bearer two words",
            "Basic token",
            "Bearer token\t",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", value.parse().unwrap());
            assert!(Dash::client_header(&headers).is_err());
        }
        assert!(valid_timestamp("2026-11-12T12:30:00.123456Z"));
        assert!(!valid_timestamp("2026-02-31T12:30:00Z"));
    }

    fn configured_dash() -> Dash {
        Dash::new(
            "https://example.invalid",
            "synthetic-service-secret-at-least-32-bytes",
            None,
        )
        .unwrap()
    }

    #[test]
    fn authorization_binds_the_deploy_and_generic_storage_policy() {
        let request = AuthorizationRequest {
            version: 1,
            action: Action::Upload,
            branch: "main".into(),
            deploy_id: "7ce8d243-dbad-4e16-85ba-4c0ff94527f9".into(),
        };
        let value = serde_json::json!({
            "version":1,"user_id":17,"website_id":42,"website":"example",
            "branch":"main","action":"upload","deploy_id":request.deploy_id,
            "expected_generation":3,"token_expires_at":null,
            "storage_policy":{"environment":"prod",
                "cdn_base_url":"https://cdn.example.invalid/published/example/prod/assets-rev/",
                "bucket_key_prefix":"example/prod/assets-rev/"}
        });
        let dash = configured_dash();
        let decision: Authorization = strict_json(&serde_json::to_vec(&value).unwrap()).unwrap();
        dash.validate(&decision, &request, "example").unwrap();
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({
                "version":1,"action":"upload","branch":"main","deploy_id":request.deploy_id,
            })
        );
        for (pointer, replacement) in [
            (
                "/deploy_id",
                serde_json::json!("a6dc92c0-23f7-4a03-8a58-ad3b7f463045"),
            ),
            ("/action", serde_json::json!("publish")),
            ("/website", serde_json::json!("other")),
            ("/branch", serde_json::json!("preview")),
            ("/user_id", serde_json::json!(0)),
            (
                "/storage_policy/bucket_key_prefix",
                serde_json::json!("other/prod/assets-rev/"),
            ),
            (
                "/storage_policy/bucket_key_prefix",
                serde_json::json!("example/dev/assets-rev/"),
            ),
            (
                "/storage_policy/bucket_key_prefix",
                serde_json::Value::Null,
            ),
            (
                "/storage_policy/cdn_base_url",
                serde_json::json!("https://user:secret@example.invalid"),
            ),
            (
                "/token_expires_at",
                serde_json::json!("2026-02-31T00:00:00Z"),
            ),
        ] {
            let mut changed = value.clone();
            *changed.pointer_mut(pointer).unwrap() = replacement;
            let changed: Authorization =
                strict_json(&serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(
                dash.validate(&changed, &request, "example").is_err(),
                "{pointer}"
            );
        }
        let mut obsolete = value.clone();
        obsolete["storage_policy"]["handoff_namespace"] = serde_json::json!("old");
        assert!(strict_json::<Authorization>(&serde_json::to_vec(&obsolete).unwrap()).is_err());
        obsolete["storage_policy"].as_object_mut().unwrap().remove("handoff_namespace");
        obsolete["storage_policy"]["asset_prefix"] = serde_json::json!("example/prod/assets-rev/");
        assert!(strict_json::<Authorization>(&serde_json::to_vec(&obsolete).unwrap()).is_err());
        let mut obsolete = value;
        obsolete["upload_id"] = serde_json::json!(request.deploy_id);
        assert!(strict_json::<Authorization>(&serde_json::to_vec(&obsolete).unwrap()).is_err());
    }

    #[test]
    fn client_cannot_supply_generic_service_headers() {
        for name in [
            "x-dash-service-id",
            "x-dash-service-authorization",
            "x-dash-service-callback",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                "Bearer current-client-token".parse().unwrap(),
            );
            headers.insert(name, "untrusted".parse().unwrap());
            assert_eq!(
                Dash::client_header(&headers).unwrap_err().body.code,
                "invalid_service"
            );
        }
    }

    #[test]
    fn generic_denials_preserve_safe_details_without_pinning_message_text() {
        let body = br#"{"version":1,"error":{"code":"invalid_build","stage":"build","message":"Completed build changed during validation","details":{"reason":"identity_changed"}}}"#;
        let error = safe_denial(StatusCode::UNPROCESSABLE_ENTITY, body).unwrap();
        assert_eq!(
            error.body.message,
            "Completed build changed during validation"
        );
        assert_eq!(error.body.details["reason"], "identity_changed");
        assert!(safe_denial(StatusCode::CONFLICT, body).is_none());
        let unsafe_body = String::from_utf8(body.to_vec()).unwrap().replace(
            "Completed build changed during validation",
            "Bearer sensitive-token",
        );
        assert!(safe_denial(StatusCode::UNPROCESSABLE_ENTITY, unsafe_body.as_bytes()).is_none());
    }

    #[tokio::test]
    async fn management_endpoints_use_api_v1_and_handle_problem_json() {
        use axum::{routing::get, Router};

        let app = Router::new()
            .route(
                "/api/v1/me",
                get(|headers: HeaderMap| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        == Some("Bearer valid-token")
                    {
                        (StatusCode::OK, r#"{"id":1,"username":"owner"}"#).into_response()
                    } else {
                        (
                            StatusCode::UNAUTHORIZED,
                            [(axum::http::header::CONTENT_TYPE, "application/problem+json")],
                            r#"{"type":"about:blank","title":"Unauthorized","status":401,"detail":"Invalid or expired token","code":"invalid_token"}"#,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/api/v1/sites/{site}",
                get(|axum::extract::Path(site): axum::extract::Path<String>, headers: HeaderMap| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer valid-token")
                    {
                        return (
                            StatusCode::UNAUTHORIZED,
                            [(axum::http::header::CONTENT_TYPE, "application/problem+json")],
                            r#"{"type":"about:blank","title":"Unauthorized","status":401,"detail":"Invalid or expired token","code":"invalid_token"}"#,
                        )
                            .into_response();
                    }
                    if site == "missing" {
                        return (
                            StatusCode::NOT_FOUND,
                            [(axum::http::header::CONTENT_TYPE, "application/problem+json")],
                            r#"{"type":"about:blank","title":"Not Found","status":404,"detail":"Site not found","code":"site_not_found"}"#,
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"id":7,"slug":"example","default_branch":"main","live_url":"https://example.test/","branches":[{"name":"main","url":"https://example.test/"}]}"#,
                    )
                        .into_response()
                }),
            );
        use axum::response::IntoResponse;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dash = Dash::new(
            &origin,
            "synthetic-service-secret-at-least-32-bytes",
            None,
        )
        .unwrap();

        let mut bad = HeaderMap::new();
        bad.insert("authorization", "Bearer bad-token".parse().unwrap());
        bad.insert("x-website-protocol-version", "1".parse().unwrap());
        assert_eq!(dash.authenticate(&bad).await.unwrap_err().body.code, "invalid_token");
        assert_eq!(
            dash.website(&bad, "example").await.unwrap_err().body.code,
            "invalid_token"
        );

        let mut ok = HeaderMap::new();
        ok.insert("authorization", "Bearer valid-token".parse().unwrap());
        ok.insert("x-website-protocol-version", "1".parse().unwrap());
        dash.authenticate(&ok).await.unwrap();
        assert_eq!(
            dash.website(&ok, "missing").await.unwrap_err().body.code,
            "upload_not_found"
        );
        let site = dash.website(&ok, "example").await.unwrap();
        assert_eq!(site["id"], 7);
        assert_eq!(site["slug"], "example");

        server.abort();
    }
}

#[cfg(test)]
mod environment_tests {
    use super::*;

    fn configuration() -> Configuration {
        Configuration {
            dash_origin: "http://127.0.0.1:9".into(),
            dash_ca_file: None,
        }
    }

    #[test]
    fn rejects_missing_and_invalid_service_secrets_without_disclosure() {
        use std::os::unix::ffi::OsStringExt;
        for value in [
            Err(std::env::VarError::NotPresent),
            Err(std::env::VarError::NotUnicode(std::ffi::OsString::from_vec(vec![255]))),
            Ok(String::new()),
            Ok("short".into()),
            Ok("synthetic-secret-at-least-32-characters\n".into()),
            Ok("x".repeat(8193)),
        ] {
            let error = Dash::from_environment(configuration(), |name| {
                assert_eq!(name, "TAKEOFF_DASH_SERVICE_SECRET");
                value.clone()
            }).err().expect("invalid secret must fail");
            let message = error.to_string();
            assert!(!message.contains("synthetic-secret"));
            assert!(!message.contains("short"));
        }
        assert!(Dash::from_environment(configuration(), |_| {
            Ok("synthetic-service-secret-at-least-32-bytes".into())
        }).is_ok());
    }
}
