use crate::boundary_error::{Error, Result};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use deploy_core::{boundary::*, validate_site};
use reqwest::{redirect::Policy, Client, Url};
use std::{
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
    time::Duration,
};

#[derive(clap::Args)]
pub struct Configuration {
    #[arg(long)]
    pub dash_origin: String,
    #[arg(long)]
    pub dash_service_id: String,
    /// Owned 0600/0400 file; never pass the service secret on the command line.
    #[arg(long)]
    pub dash_service_secret_file: PathBuf,
    #[arg(long)]
    pub provider_profile: String,
    #[arg(long)]
    pub handoff_namespace: String,
    #[arg(long)]
    pub dash_ca_file: Option<PathBuf>,
}
pub struct Dash {
    client: Client,
    origin: Url,
    service_id: HeaderValue,
    service_authorization: HeaderValue,
    profile: String,
    namespace: String,
}
fn name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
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
impl Dash {
    pub fn from_configuration(
        config: Configuration,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&config.dash_service_secret_file)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err("dash-service-secret-file must be a private owned regular file".into());
        }
        let mut secret = String::new();
        file.take(8193).read_to_string(&mut secret)?;
        if secret.len() > 8192 {
            return Err("dash-service-secret-file is oversized".into());
        }
        let ca = config.dash_ca_file.map(std::fs::read).transpose()?;
        Self::new(
            &config.dash_origin,
            &config.dash_service_id,
            secret.trim_end_matches('\n'),
            &config.provider_profile,
            &config.handoff_namespace,
            ca.as_deref(),
        )
    }
    pub fn new(
        origin: &str,
        service: &str,
        secret: &str,
        profile: &str,
        namespace: &str,
        ca: Option<&[u8]>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let origin = safe_url(origin)?;
        if origin.path() != "/"
            || !name(service)
            || !name(profile)
            || !name(namespace)
            || secret.len() < 32
            || !secret.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err("invalid Dash origin, service identity, secret, provider profile or handoff namespace".into());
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
            service_id: HeaderValue::from_str(service)?,
            service_authorization,
            profile: profile.into(),
            namespace: namespace.into(),
        })
    }
    pub fn service_id(&self) -> &str {
        self.service_id
            .to_str()
            .expect("validated service identifier")
    }
    pub fn client_header(headers: &HeaderMap) -> Result<HeaderValue> {
        if headers
            .keys()
            .any(|h| h.as_str().starts_with("x-takeoff-service-"))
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
        target: &str,
        upload_id: &str,
        action: Action,
    ) -> Result<Authorization> {
        let credential = Self::client_header(headers)?;
        validate_site(website)
            .and_then(|_| validate_site(target))
            .map_err(|_| Error::invalid())?;
        let request = AuthorizationRequest {
            version: 1,
            action,
            target: target.into(),
            upload_id: upload_id.into(),
        };
        let mut response = self
            .client
            .post(
                self.origin
                    .join(&format!("api/v2/websites/{website}/takeoff/authorize"))
                    .map_err(|_| Error::unavailable())?,
            )
            .header("authorization", credential)
            .header("x-takeoff-service-id", self.service_id.clone())
            .header(
                "x-takeoff-service-authorization",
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
            return Err(denial(status, &bytes));
        }
        let decision: Authorization = strict_json(&bytes).map_err(|_| Error::unavailable())?;
        self.validate(&decision, &request, website)?;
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
            || a.upload_id != request.upload_id
            || a.website != website
            || a.target != request.target
            || p.provider_profile != self.profile
            || p.handoff_namespace != self.namespace
            || !name(&p.environment)
            || p.asset_prefix != format!("{website}/{}/assets-rev/", p.environment)
            || safe_url(&p.cdn_base_url).is_err()
            || a.token_expires_at
                .as_ref()
                .is_some_and(|s| !valid_timestamp(s))
        {
            return Err(Error::unavailable());
        }
        Ok(())
    }
    pub async fn handoff_ack(
        &self,
        record: &crate::upload_sessions::Record,
    ) -> Result<Option<crate::handoff::Acknowledgement>> {
        let url = self
            .origin
            .join(&format!(
                "api/v2/websites/{}/takeoff/publications/{}",
                record.binding.website, record.operation_id
            ))
            .map_err(|_| Error::unavailable())?;
        let mut response = self
            .client
            .get(url)
            .header("x-takeoff-service-id", self.service_id.clone())
            .header(
                "x-takeoff-service-authorization",
                self.service_authorization.clone(),
            )
            .send()
            .await
            .map_err(|_| Error::unavailable())?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if response.status() != StatusCode::OK {
            return Err(Error::unavailable());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::unavailable())? {
            if chunk.len() > 65536usize.saturating_sub(bytes.len()) {
                return Err(Error::unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: serde_json::Value = strict_json(&bytes).map_err(|_| Error::unavailable())?;
        if value["version"] != 1
            || value["operation_id"] != record.operation_id
            || value["upload_id"] != record.upload_id
            || value["inventory_id"] != record.inventory_id
            || value["website_id"] != record.binding.website_id
            || value["target"] != record.binding.target
            || value["expected_generation"] != record.binding.expected_generation
        {
            return Err(Error::conflict("identity_conflict"));
        }
        let ack: crate::handoff::Acknowledgement =
            serde_json::from_value(value["handoff"].clone()).map_err(|_| Error::unavailable())?;
        if ack.namespace != record.binding.storage_policy.handoff_namespace
            || ack.upload_id != record.upload_id
            || ack.inventory_id != record.inventory_id
        {
            return Err(Error::conflict("identity_conflict"));
        }
        match ack.state.as_str() {
            "released" => Ok(Some(ack)),
            "held" => Ok(None),
            _ => Err(Error::unavailable()),
        }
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
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Denial {
        version: u64,
        error: BoundaryError,
    }
    let Ok(body) = strict_json::<Denial>(bytes) else {
        return Error::unavailable();
    };
    let expected = match body.error.code.as_str() {
        "invalid_token" | "invalid_service" => StatusCode::UNAUTHORIZED,
        "deploy_forbidden" => StatusCode::FORBIDDEN,
        "website_not_found" => StatusCode::NOT_FOUND,
        "target_unavailable" | "generation_conflict" | "policy_changed" => StatusCode::CONFLICT,
        "invalid_request" => StatusCode::UNPROCESSABLE_ENTITY,
        _ => return Error::unavailable(),
    };
    if body.version != 1 || status != expected || body.error.stage != "authorization" {
        return Error::unavailable();
    }
    // Reconstruct safe authorization errors rather than echo upstream diagnostics.
    Error::new(
        status,
        &body.error.code,
        "authorization",
        "Dash denied authorization",
    )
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
                "daemon",
                "synthetic-service-secret-at-least-32-bytes",
                "local",
                "takeoff-v1",
                None
            )
            .is_err());
        }
        assert!(Dash::new(
            "https://example.invalid",
            "daemon",
            "synthetic-service-secret-at-least-32-bytes",
            "local",
            "takeoff-v1",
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
}
