use crate::{
    credentials::{self, CredentialSource},
    PushError,
};
use deploy_core::{boundary::strict_value, validate_site};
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
    pub site: &'a str,
    pub options: String,
}
impl<'a> Endpoint<'a> {
    fn new(origin: &str, site: &'a str, token: &str, daemon: bool) -> Result<Self, PushError> {
        validate_site(site).map_err(|e| PushError::new("endpoint", e))?;
        let origin = credentials::normalize_origin(origin, daemon).ok_or_else(|| {
            PushError::new(
                "endpoint",
                "use an HTTPS service origin (loopback HTTP permitted), without credentials, query or fragment",
            )
        })?;
        if !credentials::is_valid_token(token) {
            return Err(PushError::new(
                "credentials",
                "A valid Takeoff API token is required",
            ));
        }
        let root = if daemon {
            format!("{origin}/v1/websites/{site}")
        } else {
            format!("{origin}/api/v1/sites/{site}")
        };
        Ok(Self {
            root,
            token: token.to_owned(),
            site,
            options: format!(
                "--url {} --site {}",
                shell_quote(&origin),
                shell_quote(site)
            ),
        })
    }
    pub fn daemon(origin: &str, site: &'a str, token: &str) -> Result<Self, PushError> {
        Self::new(origin, site, token, true)
    }
    pub fn dash(origin: &str, site: &'a str, token: &str) -> Result<Self, PushError> {
        Self::new(origin, site, token, false)
    }
    pub fn context(mut self, target: Option<&str>, source: &CredentialSource) -> Self {
        if let Some(target) = target {
            write!(&mut self.options, " --target {}", shell_quote(target)).expect("String write");
        }
        if let CredentialSource::Environment(name) = source {
            write!(&mut self.options, " --api-key-env {}", shell_quote(name))
                .expect("String write");
        }
        self
    }
    pub fn route(&self, suffix: &str) -> String {
        if suffix.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{suffix}", self.root)
        }
    }
    fn request(&self, client: &Client, method: reqwest::Method, suffix: &str) -> RequestBuilder {
        client
            .request(method, self.route(suffix))
            .bearer_auth(&self.token)
            .header("X-Website-Protocol-Version", "1")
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
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || whole.is_empty()
                || fraction.is_empty()
                || duration.len() > 16
                || !whole
                    .bytes()
                    .chain(fraction.bytes())
                    .all(|b| b.is_ascii_digit())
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

// Keep the sensitive header alongside its response, including failed PUTs.
// Server-controlled text must never reflect this request's bare credential.
pub(crate) struct Response {
    raw: reqwest::blocking::Response,
    authorization: reqwest::header::HeaderValue,
}

impl Response {
    pub fn status(&self) -> reqwest::StatusCode {
        self.raw.status()
    }

    fn token(&self) -> &str {
        self.authorization
            .to_str()
            .ok()
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default()
    }

    pub fn report_timing(&self, phase: Option<&str>) {
        if let Some(phase) = phase {
            if let Some(metrics) = extract_server_timing(self.raw.headers()) {
                if !metrics.contains(self.token()) {
                    eprintln!("  {phase} [server-timing: {metrics}]");
                }
            }
        }
    }

    fn body(mut self) -> Result<serde_json::Value, PushError> {
        let mut bytes = Vec::new();
        self.raw
            .by_ref()
            .take(MAX_RESPONSE + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| PushError::new("HTTP", "response interrupted"))?;
        if bytes.len() as u64 > MAX_RESPONSE {
            return Err(PushError::new("HTTP", "response exceeds byte limit"));
        }
        checked_json(&bytes, self.token())
    }
}

fn checked_json(bytes: &[u8], token: &str) -> Result<serde_json::Value, PushError> {
    use serde_json::Value;
    fn reflects(value: &Value, token: &str) -> bool {
        match value {
            Value::String(s) => s.contains(token),
            Value::Array(items) => items.iter().any(|item| reflects(item, token)),
            Value::Object(fields) => fields
                .iter()
                .any(|(key, item)| key.contains(token) || reflects(item, token)),
            _ => false,
        }
    }
    strict_value(bytes)
        .ok()
        .filter(|value| !reflects(value, token))
        .ok_or_else(|| PushError::new("HTTP", "invalid protocol response"))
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

pub(crate) fn send(request: RequestBuilder) -> Result<Response, PushError> {
    let (client, request) = request.build_split();
    let request = request.map_err(|_| PushError::new("HTTP", "invalid request"))?;
    let authorization = request
        .headers()
        .get(reqwest::header::AUTHORIZATION)
        .ok_or_else(|| PushError::new("HTTP", "missing authorization"))?
        .clone();
    let raw = client
        .execute(request)
        .map_err(|_| PushError::new("HTTP", "transport unavailable or timed out"))?;
    Ok(Response { raw, authorization })
}

pub(crate) fn parse_json_reply<T: DeserializeOwned>(
    response: Response,
    phase: Option<&str>,
) -> Result<Reply<T>, PushError> {
    let retry_after = parse_retry_after(response.raw.headers());
    response.report_timing(phase);
    if !response.status().is_success() {
        return Err(response_error(response));
    }
    serde_json::from_value(response.body()?)
        .map(|value| Reply { value, retry_after })
        .map_err(|_| PushError::new("HTTP", "invalid protocol response"))
}
pub(crate) fn empty(request: RequestBuilder, phase: Option<&str>) -> Result<(), PushError> {
    let response = send(request)?;
    response.report_timing(phase);
    if response.status() != reqwest::StatusCode::NO_CONTENT {
        return Err(response_error(response));
    }
    Ok(())
}
fn rejection(body: serde_json::Value, status: reqwest::StatusCode) -> PushError {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ErrorEnvelope {
        version: u64,
        error: deploy_core::boundary::BoundaryError,
    }
    if let Ok(envelope) = serde_json::from_value::<ErrorEnvelope>(body) {
        if envelope.version == 1
            && deploy_core::publication::validate_safe_error(&envelope.error).is_ok()
        {
            return PushError::new(
                "HTTP",
                format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    serde_json::to_string(&envelope.error).expect("safe JSON")
                ),
            );
        }
    }
    PushError::new(
        "HTTP",
        format!("request rejected: HTTP {}", status.as_u16()),
    )
}
pub(crate) fn response_error(response: Response) -> PushError {
    let status = response.status();
    rejection(response.body().unwrap_or_default(), status)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requests_set_only_the_bearer_and_protocol_and_redact_the_token() {
        let origin = "https://example.test";
        let client = client().unwrap();
        let upload = Endpoint::daemon(origin, "site", "secret-token").unwrap();
        let dash = Endpoint::dash(origin, "site", "secret-token").unwrap();
        for request in [
            upload.get(&client, ""),
            upload.post(&client, "uploads"),
            upload.put(&client, "uploads/id/files/public/index.html"),
            upload.post(&client, "uploads/id/finalize"),
            dash.get(&client, "external/branches"),
            dash.post(&client, "publications/id/recover"),
        ] {
            let request = request.build().unwrap();
            let headers = request.headers();
            assert_eq!(headers.len(), 2);
            assert_eq!(headers["authorization"], "Bearer secret-token");
            assert_eq!(headers["x-website-protocol-version"], "1");
            assert!(!format!("{request:?}").contains("secret-token"));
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
    fn reject_bare_credentials_in_decoded_replies_and_errors() {
        for body in [
            r#"{"error":{"message":"private-value"}}"#,
            r#"{"branches":[{"url":"https://example.com/private\u002dvalue"}]}"#,
            r#"{"details":{"private-value":true}}"#,
        ] {
            let err = checked_json(body.as_bytes(), "private-value").unwrap_err();
            assert_eq!(err.to_string(), r#""HTTP": invalid protocol response"#);
        }
    }

    #[test]
    fn safe_error_details_require_an_exact_current_envelope() {
        let value = serde_json::json!({"version":1,"error":{"code":"branch_unavailable","stage":"authorization","message":"Branch unavailable","details":{"reason":"obsolete_branch"}}});
        let error = rejection(value.clone(), reqwest::StatusCode::CONFLICT);
        assert!(error.to_string().contains("obsolete_branch"));
        let mut old = value.clone();
        old["version"] = serde_json::json!(2);
        assert!(!rejection(old.clone(), reqwest::StatusCode::CONFLICT)
            .to_string()
            .contains("obsolete_branch"));
        let mut mixed = value;
        mixed["target"] = serde_json::json!("live");
        assert!(!rejection(mixed.clone(), reqwest::StatusCode::CONFLICT)
            .to_string()
            .contains("obsolete_branch"));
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
