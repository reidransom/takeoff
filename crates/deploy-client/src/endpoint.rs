use crate::{
    credentials::{self, TokenMode},
    git_guard,
    prepare::Expected,
    PushError,
};
use deploy_core::{boundary::strict_json, validate_site};
use reqwest::{
    blocking::{Client, RequestBuilder},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use std::{fmt::Write, io::Read, time::Duration};

pub(crate) const DEADLINE: Duration = Duration::from_secs(30);
const MAX_RESPONSE: u64 = 32 * 1024 * 1024;
pub(crate) struct Endpoint<'a> {
    root: String,
    token: String,
    intent: Option<reqwest::header::HeaderValue>,
    pub site: &'a str,
    pub options: String,
}
impl<'a> Endpoint<'a> {
    fn new(origin: &str, site: &'a str, token: &str, daemon: bool) -> Result<Self, PushError> {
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
                && (daemon || url.path().trim_end_matches('/') != "/api/v1"))
            || (url.scheme() != "https" && !loopback)
        {
            return Err(PushError::new("endpoint", "use an HTTPS service origin (loopback HTTP permitted), without credentials, query or fragment; /v0 is unsupported"));
        }
        if token.is_empty() || token.len() > 8192 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(PushError::new("credentials", "Dash API key required: set DASH_API_TOKEN or api_key in ~/.config/dash/credentials.toml"));
        }
        url.set_path("/");
        let origin = url.as_str().trim_end_matches('/');
        let root = if daemon {
            format!("{origin}/v1/websites/{site}")
        } else {
            format!("{origin}/api/v1/sites/{site}")
        };
        Ok(Self {
            root,
            token: token.to_owned(),
            intent: None,
            site,
            options: format!("--url {} --site {}", shell_quote(origin), shell_quote(site)),
        })
    }
    #[cfg(test)]
    fn daemon(origin: &str, site: &'a str, token: &str) -> Result<Self, PushError> {
        Self::new(origin, site, token, true)
    }
    pub fn dash(origin: &str, site: &'a str, token: &str) -> Result<Self, PushError> {
        Self::new(origin, site, token, false)
    }
    /// Only deployment commands opt in. Site status, history, releases and
    /// rollback continue to use the ordinary credential path.
    pub fn publication(
        origin: &str,
        site: &'a str,
        branch: &str,
        api_key_env: Option<&str>,
        mode: TokenMode,
        daemon: bool,
    ) -> Result<Self, PushError> {
        let invalid = || {
            PushError::new("approval", "One-time publication requires the original live pfly publish environment")
        };
        let intent = match std::env::var("R2WARE_PUBLISH_INTENT") {
            Err(std::env::VarError::NotPresent) => {
                let token = credentials::token_for_origin(api_key_env, origin, mode)
                    .map_err(|e| PushError::new("credentials", e))?;
                return Self::new(origin, site, &token, daemon);
            }
            Ok(id) if deploy_core::publication::canonical_uuid(&id) => id,
            _ => return Err(invalid()),
        };
        if !Expected::from_env(origin, branch)?.is_some_and(|e| e.is_live()) {
            return Err(invalid());
        }
        git_guard::verify_destination(origin, site)?;
        let token = credentials::approved_token(api_key_env, origin)
            .map_err(|e| PushError::new("credentials", e))?;
        let mut endpoint = Self::new(origin, site, &token, daemon)?;
        let mut value = reqwest::header::HeaderValue::from_str(&intent).map_err(|_| invalid())?;
        value.set_sensitive(true);
        endpoint.intent = Some(value);
        Ok(endpoint)
    }
    pub fn dash_for_upload(&self, origin: &str) -> Result<Self, PushError> {
        let mut dash = Self::dash(origin, self.site, &self.token)?;
        dash.intent = self.intent.clone();
        Ok(dash)
    }
    pub fn publication_error(&self, error: PushError) -> PushError {
        if self.intent.is_none() {
            return error;
        }
        PushError::new("approval", format!(
            "{error}. Check the original publication status before retrying. Recovery requires the original approval and Git session. If approval expired or was denied, confirm a fresh pfly publish plan after checking the live release."
        ))
    }
    pub fn context(mut self, target: Option<&str>, api_key_env: Option<&str>) -> Self {
        if let Some(target) = target {
            write!(&mut self.options, " --target {}", shell_quote(target)).expect("String write");
        }
        if let Some(name) = api_key_env {
            write!(&mut self.options, " --api-key-env {}", shell_quote(name)).expect("String write");
        }
        self
    }
    pub fn route(&self, suffix: &str) -> String {
        if suffix.is_empty() { self.root.clone() } else { format!("{}/{suffix}", self.root) }
    }
    fn request(&self, client: &Client, method: reqwest::Method, suffix: &str) -> RequestBuilder {
        let mut request = client.request(method, self.route(suffix))
            .bearer_auth(&self.token)
            .header("X-Website-Protocol-Version", "1");
        // Keep the approval off unrelated endpoints such as the optional
        // releases snapshot that follows direct publication inspection.
        if let Some(intent) = &self.intent {
            if matches!(suffix, "" | "external/branches" | "plan" | "uploads")
                || suffix.starts_with("uploads/")
                || suffix.starts_with("publications/")
            {
                request = request.header(deploy_core::boundary::PUBLISH_INTENT, intent);
            }
        }
        request
    }
    pub fn get(&self, client: &Client, suffix: &str) -> RequestBuilder {
        self.request(client, reqwest::Method::GET, suffix)
    }
    pub fn post(&self, client: &Client, suffix: &str) -> RequestBuilder {
        self.request(client, reqwest::Method::POST, suffix)
    }
    pub fn put(&self, client: &Client, suffix: &str) -> RequestBuilder {
        self.request(client, reqwest::Method::PUT, suffix)
    }
}
pub(crate) fn executable() -> String {
    shell_quote(&std::env::args().next().unwrap_or_else(|| "takeoff".into()))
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
pub(crate) struct Reply<T> {
    pub value: T,
    pub retry_after: Option<Duration>,
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let mut values = headers.get_all("retry-after").iter();
    let raw = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let text = raw.to_str().ok()?.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok().map(Duration::from_secs)
}

const MAX_SERVER_TIMING_BYTES: usize = 2048;

fn extract_server_timing(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let mut joined = String::new();
    for raw in headers.get_all("server-timing") {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        for entry in text.split(',').map(str::trim) {
            let Some((name, duration)) = entry.split_once(";dur=") else {
                continue;
            };
            let (whole, fraction) = duration.split_once('.').unwrap_or((duration, "0"));
            if name.is_empty()
                || name.len() > 53
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || whole.is_empty()
                || fraction.is_empty()
                || duration.len() > 16
                || !whole.bytes().chain(fraction.bytes()).all(|b| b.is_ascii_digit())
            {
                continue;
            }
            let separator = if joined.is_empty() { "" } else { ", " };
            if joined.len() + separator.len() + entry.len() > MAX_SERVER_TIMING_BYTES {
                return Some(joined);
            }
            joined.push_str(separator);
            joined.push_str(entry);
        }
    }
    (!joined.is_empty()).then_some(joined)
}

pub(crate) fn report_timing(headers: &reqwest::header::HeaderMap, phase: Option<&str>) {
    if let Some(phase) = phase {
        if let Some(metrics) = extract_server_timing(headers) {
            eprintln!("  {phase} [server-timing: {metrics}]");
        }
    }
}

pub(crate) fn json<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, PushError> {
    timed_json_reply(request, None).map(|reply| reply.value)
}
pub(crate) fn timed_json_reply<T: DeserializeOwned>(
    request: RequestBuilder,
    phase: Option<&str>,
) -> Result<Reply<T>, PushError> {
    parse_json_reply(send(request)?, phase)
}

pub(crate) fn send(request: RequestBuilder) -> Result<reqwest::blocking::Response, PushError> {
    request
        .send()
        .map_err(|_| PushError::new("HTTP", "transport unavailable or timed out"))
}

pub(crate) fn parse_json_reply<T: DeserializeOwned>(
    response: reqwest::blocking::Response,
    phase: Option<&str>,
) -> Result<Reply<T>, PushError> {
    let status = response.status();
    let retry_after = parse_retry_after(response.headers());
    report_timing(response.headers(), phase);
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
        .map(|value| Reply {
            value,
            retry_after,
        })
        .map_err(|_| PushError::new("HTTP", "invalid protocol response"))
}
pub(crate) fn empty(request: RequestBuilder, phase: Option<&str>) -> Result<(), PushError> {
    let response = send(request)?;
    report_timing(response.headers(), phase);
    if response.status() != reqwest::StatusCode::NO_CONTENT {
        return Err(response_error(response));
    }
    Ok(())
}
fn rejection(bytes: &[u8], status: reqwest::StatusCode) -> PushError {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ErrorEnvelope { version: u64, error: deploy_core::boundary::BoundaryError }
    if let Ok(envelope) = strict_json::<ErrorEnvelope>(bytes) {
        if envelope.version == 1 && deploy_core::publication::validate_safe_error(&envelope.error).is_ok() {
            return PushError::new("HTTP", format!("HTTP {}: {}", status.as_u16(), serde_json::to_string(&envelope.error).expect("safe JSON")));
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
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_time_approval_is_sensitive_and_limited_to_deployment_requests() {
        use deploy_core::boundary::PUBLISH_INTENT;
        let id = "32317240-4c86-4a90-beb2-b2d5edf55617";
        let origin = "https://example.test";
        let client = client().unwrap();
        let mut upload = Endpoint::daemon(origin, "site", "git-session").unwrap();
        let mut value = reqwest::header::HeaderValue::from_static(id);
        value.set_sensitive(true);
        upload.intent = Some(value);
        let dash = upload.dash_for_upload(origin).unwrap();
        for request in [
            upload.get(&client, ""),
            upload.post(&client, "plan"),
            upload.post(&client, "uploads"),
            upload.put(&client, "uploads/id/files/public/index.html"),
            upload.put(&client, "uploads/id/assets/entry/single"),
            upload.post(&client, "uploads/id/finalize"),
            upload.get(&client, "uploads/id"),
            upload.post(&client, "uploads/id/recover"),
            dash.get(&client, "external/branches"),
            dash.get(&client, "publications/id"),
            dash.post(&client, "publications/id/recover"),
        ] {
            let request = request.build().unwrap();
            let headers = request.headers();
            assert_eq!(headers[PUBLISH_INTENT], id);
            assert_eq!(headers["authorization"], "Bearer git-session");
            assert_eq!(headers["x-website-protocol-version"], "1");
            for sensitive in [id, "git-session"] {
                assert!(!format!("{request:?}").contains(sensitive));
            }
        }
        for route in ["releases", "rollbacks", "publication-history/id"] {
            let request = dash.get(&client, route).build().unwrap();
            assert!(!request.headers().contains_key(PUBLISH_INTENT));
        }
    }

    #[test]
    fn authentication_and_origins_have_no_suffix_bypass() {
        for url in [
            "http://remote.example",
            "https://user:secret@example.test",
            "https://example.test/v0",
            "http://localhost/v0",
            "https://example.test/api/v1",
            "https://example.test/api/v2",
            "https://example.test/?token=x",
        ] {
            assert!(Endpoint::daemon(url, "site", "token").is_err());
        }
        assert!(Endpoint::dash("https://example.test/api/v2", "site", "token").is_err());
        assert!(Endpoint::daemon("http://localhost:1234", "site", "").is_err());
        let e = Endpoint::daemon("http://localhost:1234/", "site", "token").unwrap();
        assert_eq!(
            e.route("uploads"),
            "http://localhost:1234/v1/websites/site/uploads"
        );
        assert!(!e.options.contains("token"));
        assert_eq!(
            Endpoint::dash("https://example.test/api/v1", "site", "token")
                .unwrap()
                .route("manifest"),
            "https://example.test/api/v1/sites/site/manifest"
        );
        assert_eq!(
            Endpoint::dash("https://example.test/api/v1/", "site", "token")
                .unwrap()
                .route("releases"),
            "https://example.test/api/v1/sites/site/releases"
        );
        assert_eq!(
            Endpoint::dash("https://example.test", "site", "token")
                .unwrap()
                .route("rollbacks"),
            "https://example.test/api/v1/sites/site/rollbacks"
        );
    }
    #[test]
    fn safe_error_details_require_an_exact_current_envelope() {
        let value = serde_json::json!({"version":1,"error":{"code":"branch_unavailable","stage":"authorization","message":"Branch unavailable","details":{"reason":"obsolete_branch"}}});
        let error = rejection(&serde_json::to_vec(&value).unwrap(), reqwest::StatusCode::CONFLICT);
        assert!(error.to_string().contains("obsolete_branch"));
        let mut old = value.clone(); old["version"] = serde_json::json!(2);
        assert!(!rejection(&serde_json::to_vec(&old).unwrap(), reqwest::StatusCode::CONFLICT).to_string().contains("obsolete_branch"));
        let mut mixed = value; mixed["target"] = serde_json::json!("live");
        assert!(!rejection(&serde_json::to_vec(&mixed).unwrap(), reqwest::StatusCode::CONFLICT).to_string().contains("obsolete_branch"));
    }
    #[test]
    fn parse_retry_after_returns_some_only_for_valid_single_integer() {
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
        assert_eq!(parse_one(&["0"]), Some(Duration::from_secs(0)));
        assert_eq!(parse_one(&["2"]), Some(Duration::from_secs(2)));
        assert_eq!(parse_one(&[" 30 "]), Some(Duration::from_secs(30)));
        for bad in [
            &["-1"][..],
            &["+1"][..],
            &["1.5"][..],
            &[""][..],
            &["abc"][..],
            &["1", "2"][..],
        ] {
            assert_eq!(parse_one(bad), None, "expected {bad:?} to yield None");
        }
    }
}
