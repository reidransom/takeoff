use crate::PushError;
use deploy_core::{boundary::strict_json, validate_site};
use reqwest::{
    blocking::{Client, RequestBuilder},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use std::{io::Read, time::Duration};

pub(crate) const DEADLINE: Duration = Duration::from_secs(30);
const MAX_RESPONSE: u64 = 32 * 1024 * 1024;
pub(crate) struct Endpoint<'a> {
    root: String,
    pub token: &'a str,
    pub site: &'a str,
    pub options: String,
}
impl<'a> Endpoint<'a> {
    fn new(origin: &str, site: &'a str, token: &'a str, daemon: bool) -> Result<Self, PushError> {
        validate_site(site).map_err(|e| PushError::new("endpoint", e))?;
        let mut url = reqwest::Url::parse(origin)
            .map_err(|_| PushError::new("endpoint", "invalid endpoint URL"))?;
        let loopback = url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(&['[', ']'][..])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (!matches!(url.path(), "" | "/")
                && (daemon || url.path().trim_end_matches('/') != "/api/v2"))
            || (url.scheme() != "https" && !loopback)
        {
            return Err(PushError::new("endpoint", "use an HTTPS service origin (loopback HTTP permitted), without credentials, query or fragment; /v0 is unsupported"));
        }
        if token.is_empty() || token.len() > 8192 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(PushError::new("credentials", "Dash API key required: set DASH_API_TOKEN or api_key in ~/.config/dash/credentials.toml"));
        }
        url.set_path("/");
        let origin = url.as_str().trim_end_matches('/');
        Ok(Self {
            root: format!(
                "{origin}/{}/websites/{site}",
                if daemon { "v1" } else { "api/v2" }
            ),
            token,
            site,
            options: format!("--url {} --site {}", shell_quote(origin), shell_quote(site)),
        })
    }
    pub fn daemon(origin: &str, site: &'a str, token: &'a str) -> Result<Self, PushError> {
        Self::new(origin, site, token, true)
    }
    pub fn dash(origin: &str, site: &'a str, token: &'a str) -> Result<Self, PushError> {
        Self::new(origin, site, token, false)
    }
    pub fn route(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.root)
    }
    pub fn get(&self, client: &Client, suffix: &str) -> RequestBuilder {
        client.get(self.route(suffix)).bearer_auth(self.token).header("X-Website-Protocol-Version", "2")
    }
    pub fn post(&self, client: &Client, suffix: &str) -> RequestBuilder {
        client.post(self.route(suffix)).bearer_auth(self.token).header("X-Website-Protocol-Version", "2")
    }
}
pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
pub(crate) fn client() -> Result<Client, PushError> {
    Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .timeout(DEADLINE)
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| PushError::new("HTTP", "cannot construct HTTP client"))
}
pub(crate) fn json<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, PushError> {
    json_reply(request).map(|(value, _)| value)
}
pub(crate) fn json_reply<T: DeserializeOwned>(
    request: RequestBuilder,
) -> Result<(T, Duration), PushError> {
    let response = request
        .send()
        .map_err(|_| PushError::new("HTTP", "transport unavailable or timed out"))?;
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(1));
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PushError::new("HTTP", "response interrupted"))?;
    if bytes.len() as u64 > MAX_RESPONSE {
        return Err(PushError::new("HTTP", "response exceeds byte limit"));
    }
    if !status.is_success() {
        return Err(rejection(&bytes, status));
    }
    strict_json(&bytes)
        .map(|value| (value, retry_after))
        .map_err(|_| PushError::new("HTTP", "invalid protocol response"))
}
pub(crate) fn empty(request: RequestBuilder) -> Result<(), PushError> {
    let response = request
        .send()
        .map_err(|_| PushError::new("HTTP", "transport unavailable or timed out"))?;
    if response.status() != reqwest::StatusCode::NO_CONTENT {
        return Err(response_error(response));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn authentication_and_origins_have_no_suffix_bypass() {
        for url in [
            "http://remote.example",
            "https://user:secret@example.test",
            "https://example.test/v0",
            "http://localhost/v0",
            "https://example.test/api/v2",
            "https://example.test/?token=x",
        ] {
            assert!(Endpoint::daemon(url, "site", "token").is_err());
        }
        assert!(Endpoint::daemon("http://localhost:1234", "site", "").is_err());
        let e = Endpoint::daemon("http://localhost:1234/", "site", "token").unwrap();
        assert_eq!(
            e.route("uploads"),
            "http://localhost:1234/v1/websites/site/uploads"
        );
        assert!(!e.options.contains("token"));
        assert_eq!(
            Endpoint::dash("https://example.test/api/v2", "site", "token")
                .unwrap()
                .route("manifest"),
            "https://example.test/api/v2/websites/site/manifest"
        );
    }
    #[test]
    fn every_json_and_bodyless_request_declares_revision_two() {
        let client = client().unwrap();
        for endpoint in [Endpoint::dash("https://example.test", "site", "token").unwrap(), Endpoint::daemon("https://example.test", "site", "token").unwrap()] {
            for request in [endpoint.get(&client, "uploads/id"), endpoint.post(&client, "uploads/id/recover")] {
                let request = request.build().unwrap();
                assert_eq!(request.headers()["x-website-protocol-version"], "2");
                assert_eq!(request.headers()["authorization"], "Bearer token");
            }
        }
    }
    #[test]
    fn safe_error_details_require_an_exact_revision_two_envelope() {
        let value = serde_json::json!({"version":2,"error":{"code":"branch_unavailable","stage":"authorization","message":"Branch unavailable","details":{"reason":"obsolete_branch"}}});
        let error = rejection(&serde_json::to_vec(&value).unwrap(), reqwest::StatusCode::CONFLICT);
        assert!(error.to_string().contains("obsolete_branch"));
        let mut old = value.clone(); old["version"] = serde_json::json!(1);
        assert!(!rejection(&serde_json::to_vec(&old).unwrap(), reqwest::StatusCode::CONFLICT).to_string().contains("obsolete_branch"));
        let mut mixed = value; mixed["target"] = serde_json::json!("live");
        assert!(!rejection(&serde_json::to_vec(&mixed).unwrap(), reqwest::StatusCode::CONFLICT).to_string().contains("obsolete_branch"));
    }
}
fn rejection(bytes: &[u8], status: reqwest::StatusCode) -> PushError {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ErrorEnvelope { version: u64, error: deploy_core::boundary::BoundaryError }
    if let Ok(envelope) = strict_json::<ErrorEnvelope>(bytes) {
        if envelope.version == 2 && deploy_core::publication::validate_safe_error(&envelope.error).is_ok() {
            return PushError::new("HTTP", serde_json::to_string(&envelope.error).expect("safe JSON"));
        }
    }
    PushError::new("HTTP", format!("request rejected: HTTP {}", status.as_u16()))
}
pub(crate) fn response_error(response: reqwest::blocking::Response) -> PushError {
    let status = response.status();
    let mut bytes = Vec::new();
    if response.take(MAX_RESPONSE + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_RESPONSE {
        return rejection(&[], status);
    }
    rejection(&bytes, status)
}
