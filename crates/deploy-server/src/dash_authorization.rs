use crate::boundary_error::{Error, Result};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use deploy_core::{boundary::*, publication::canonical_uuid, validate_branch, validate_site};
use reqwest::{redirect::Policy, Client, RequestBuilder, Url};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, SystemTime},
};

// This header belongs exclusively to a Git push. Refuse it at ingress.
const GIT_INTENT_HEADER: &str = "x-r2ware-publish-intent";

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
    service_authorization: HeaderValue,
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
            .retry(reqwest::retry::never())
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
    pub(crate) fn client_request(
        &self,
        request: RequestBuilder,
        headers: &HeaderMap,
    ) -> Result<RequestBuilder> {
        Ok(request
            .header("authorization", Self::client_header(headers)?)
            .header("x-dash-service-authorization", &self.service_authorization)
            .header("x-website-protocol-version", "1"))
    }

    pub async fn website(&self, headers: &HeaderMap, website: &str) -> Result<Value> {
        validate_site(website).map_err(|_| Error::invalid())?;
        let url = self
            .origin
            .join(&format!("api/v1/sites/{website}/publication-site"))
            .map_err(|_| Error::unavailable())?;
        let (status, bytes) = bounded(self.client_request(self.client.get(url), headers)?).await?;
        match status {
            StatusCode::OK => {
                crate::server_timing::authenticated();
                Self::protocol(headers)?;
                site_metadata(&bytes, website)
            }
            StatusCode::UNAUTHORIZED => Err(invalid_token()),
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Err(Error::missing()),
            _ => Err(Error::unavailable()),
        }
    }

    /// Authenticate malformed or unresolvable requests before returning a local error.
    pub async fn authenticate(&self, headers: &HeaderMap) -> Result<()> {
        let url = self
            .origin
            .join("api/v1/publications/authenticate")
            .map_err(|_| Error::unavailable())?;
        let (status, bytes) = bounded(self.client_request(self.client.get(url), headers)?).await?;
        match status {
            StatusCode::NO_CONTENT if bytes.is_empty() => {
                crate::server_timing::authenticated();
                Self::protocol(headers)
            }
            StatusCode::UNAUTHORIZED => Err(invalid_token()),
            _ => Err(Error::unavailable()),
        }
    }

    pub async fn authorize_artifact(
        &self,
        headers: &HeaderMap,
        request: &deploy_core::artifact::ArtifactAuthRequest,
    ) -> Result<deploy_core::artifact::ArtifactAuthDecision> {
        request.validate().map_err(|_| Error::invalid())?;
        let url = self
            .origin
            .join("api/v1/artifacts/authorize")
            .map_err(|_| Error::unavailable())?;
        let builder = self
            .client
            .post(url)
            .header("authorization", Self::client_header(headers)?)
            .header("x-dash-service-authorization", &self.service_authorization)
            .json(request);
        let (status, bytes) = bounded(builder).await?;
        match status {
            StatusCode::OK => {
                let decision: deploy_core::artifact::ArtifactAuthDecision =
                    serde_json::from_slice(&bytes).map_err(|_| Error::unavailable())?;
                decision
                    .validate_for(
                        &request.owner,
                        &request.artifact,
                        &request.version,
                        &request.publish_last,
                    )
                    .map_err(|_| Error::unavailable())?;
                Ok(decision)
            }
            StatusCode::UNAUTHORIZED => Err(invalid_token()),
            StatusCode::FORBIDDEN => Err(Error::new(
                StatusCode::FORBIDDEN,
                "artifact_forbidden",
                "authorization",
                "Artifact publication is not permitted",
            )),
            StatusCode::NOT_FOUND => Err(Error::new(
                StatusCode::NOT_FOUND,
                "owner_not_found",
                "authorization",
                "Artifact owner not found",
            )),
            StatusCode::CONFLICT => Err(Error::new(
                StatusCode::CONFLICT,
                "version_reserved",
                "authorization",
                "Artifact version is reserved",
            )),
            StatusCode::UNPROCESSABLE_ENTITY | StatusCode::BAD_REQUEST => Err(Error::invalid()),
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
        if headers.contains_key(GIT_INTENT_HEADER) {
            return Err(Error::invalid());
        }
        let mut values = headers.get_all("authorization").iter();
        let mut value = values.next().ok_or_else(invalid_token)?.clone();
        if values.next().is_some()
            || !value
                .to_str()
                .ok()
                .and_then(|v| v.strip_prefix("Bearer "))
                .is_some_and(|v| {
                    !v.is_empty() && v.len() <= 8192 && v.bytes().all(|b| b.is_ascii_graphic())
                })
        {
            return Err(invalid_token());
        }
        value.set_sensitive(true);
        Ok(value)
    }

    pub async fn plan(
        &self,
        headers: &HeaderMap,
        website: &str,
        branch: &str,
    ) -> Result<Authorization> {
        self.decision(headers, website, AuthorizationRequest::plan(branch))
            .await
    }

    /// Only allocation may claim an upload. An uncertain result must never be replayed.
    pub async fn claim(
        &self,
        headers: &HeaderMap,
        plan: &Authorization,
        upload_id: &str,
    ) -> Result<Authorization> {
        let preflight = AuthorizationRequest::plan(&plan.branch);
        validate(plan, &preflight, &plan.website)?;
        if plan.grant_id.as_deref() == Some(upload_id) {
            return Err(Error::invalid());
        }
        let request = AuthorizationRequest {
            action: Action::Create,
            upload_id: Some(upload_id.into()),
            expected_generation: Some(plan.expected_generation),
            policy_fingerprint: Some(plan.policy_fingerprint.clone()),
            ..preflight
        };
        let claimed = self.decision(headers, &plan.website, request).await?;
        if claimed.user_id != plan.user_id
            || claimed.website_id != plan.website_id
            || claimed.grant_id != plan.grant_id
            || claimed.token_expires_at != plan.token_expires_at
            || claimed.expected_generation != plan.expected_generation
            || claimed.storage_policy != plan.storage_policy
            || claimed.policy_fingerprint != plan.policy_fingerprint
        {
            return Err(Error::unavailable());
        }
        Ok(claimed)
    }

    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        website: &str,
        branch: &str,
        upload_id: &str,
        action: Action,
    ) -> Result<Authorization> {
        let request = AuthorizationRequest {
            action,
            upload_id: Some(upload_id.into()),
            ..AuthorizationRequest::plan(branch)
        };
        self.decision(headers, website, request).await
    }

    async fn decision(
        &self,
        headers: &HeaderMap,
        website: &str,
        request: AuthorizationRequest,
    ) -> Result<Authorization> {
        Self::protocol(headers)?;
        validate_site(website).map_err(|_| Error::invalid())?;
        request.validate().map_err(|_| Error::invalid())?;
        let url = self
            .origin
            .join(&format!("api/v1/sites/{website}/authorize"))
            .map_err(|_| Error::unavailable())?;
        let post = self
            .client_request(self.client.post(url), headers)?
            .json(&request);
        let (status, bytes) = bounded(post).await?;
        if status != StatusCode::OK {
            return Err(denial(status, &bytes));
        }
        let decision = parse_decision(&bytes, &request, website)?;
        crate::server_timing::authenticated();
        Ok(decision)
    }
}

async fn bounded(request: RequestBuilder) -> Result<(StatusCode, Vec<u8>)> {
    const LIMIT: usize = 64 * 1024;
    let mut response = request.send().await.map_err(|_| Error::unavailable())?;
    if response.content_length().is_some_and(|n| n > LIMIT as u64)
        || response.status() == StatusCode::NO_CONTENT
            && (response.headers().contains_key("transfer-encoding")
                || response
                    .headers()
                    .get("content-length")
                    .is_some_and(|n| n != "0"))
    {
        return Err(Error::unavailable());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::unavailable())? {
        if chunk.len() > LIMIT - bytes.len() {
            return Err(Error::unavailable());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((response.status(), bytes))
}

fn site_metadata(bytes: &[u8], website: &str) -> Result<Value> {
    let value: Value = strict_json(bytes).map_err(|_| Error::unavailable())?;
    let default = value["default_branch"]
        .as_str()
        .ok_or_else(Error::unavailable)?;
    let live = value["live_url"].as_str().ok_or_else(Error::unavailable)?;
    let branches = value["branches"]
        .as_array()
        .ok_or_else(Error::unavailable)?;
    if value.as_object().is_none_or(|fields| fields.len() != 5)
        || value["slug"].as_str() != Some(website)
        || value["id"].as_u64().is_none_or(|id| id == 0)
        || validate_branch(default).is_err()
        || !public_url(live)
    {
        return Err(Error::unavailable());
    }
    let mut names = BTreeSet::new();
    for branch in branches {
        let name = branch["name"].as_str().ok_or_else(Error::unavailable)?;
        let url = branch["url"].as_str().ok_or_else(Error::unavailable)?;
        if branch.as_object().is_none_or(|fields| fields.len() != 2)
            || validate_branch(name).is_err()
            || !names.insert(name)
            || !public_url(url)
            || (name == default) != (url == live)
        {
            return Err(Error::unavailable());
        }
    }
    Ok(value)
}

fn public_url(value: &str) -> bool {
    let Some(("http" | "https", rest)) = value.split_once("://") else {
        return false;
    };
    !rest.starts_with('/')
        && !rest.split('/').next().unwrap_or_default().contains('@')
        && !value.contains('\\')
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
        && safe_url(value).is_ok()
}

fn parse_decision(
    bytes: &[u8],
    request: &AuthorizationRequest,
    website: &str,
) -> Result<Authorization> {
    let value: Value = strict_json(bytes).map_err(|_| Error::unavailable())?;
    // Serde structs can also decode from positional arrays and unit enum variants
    // from objects. Require the exact JSON representation before typed decoding.
    if !value["storage_policy"].is_object() || !value["action"].is_string() {
        return Err(Error::unavailable());
    }
    let decision = serde_json::from_value(value).map_err(|_| Error::unavailable())?;
    validate(&decision, request, website)?;
    Ok(decision)
}

fn validate(a: &Authorization, request: &AuthorizationRequest, website: &str) -> Result<()> {
    if a.version != 1
        || a.user_id == 0
        || a.website_id == 0
        || a.user_id > MAX_SAFE_INTEGER
        || a.website_id > MAX_SAFE_INTEGER
        || a.expected_generation > MAX_SAFE_INTEGER
        || a.action != request.action
        || a.upload_id != request.upload_id
        || a.website != website
        || a.branch != request.branch
        || a.grant_id.as_deref().is_some_and(|grant| {
            !canonical_uuid(grant)
                || a.token_expires_at.is_none()
                || a.upload_id.as_deref() == Some(grant)
        })
        || a.policy_fingerprint != policy_fingerprint(&a.storage_policy)
    {
        return Err(Error::unavailable());
    }
    validate_policy(website, &a.storage_policy)?;
    expiry(a.token_expires_at.as_deref())?;
    Ok(())
}

pub(crate) fn expiry(value: Option<&str>) -> Result<Option<SystemTime>> {
    let Some(value) = value else { return Ok(None) };
    // Dash emits UTC RFC 3339. Do not let a flexible parser silently normalize
    // offsets, leap seconds, or a fractional part more precise than SystemTime.
    if value.len() > 30 || value.as_bytes().get(10) != Some(&b'T') || !value.ends_with('Z') {
        return Err(Error::unavailable());
    }
    let parsed = chrono::DateTime::parse_from_rfc3339(value).map_err(|_| Error::unavailable())?;
    if parsed.timestamp_subsec_nanos() >= 1_000_000_000 {
        return Err(Error::unavailable());
    }
    let deadline = SystemTime::from(parsed);
    if deadline <= SystemTime::now() {
        return Err(invalid_token());
    }
    Ok(Some(deadline))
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
mod tests;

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
