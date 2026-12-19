use crate::boundary_error::{Error, Result};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use deploy_core::transfer::CdnBlob;
use reqwest::{redirect::Policy, Body, Client, Method, Response, Url};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    time::Duration,
};
#[path = "provider_signing.rs"]
mod signing;
use signing::{checksum, encode, hash, hex, xml, Signing};
#[path = "provider_uploads.rs"]
mod uploads;
#[path = "provider_artifacts.rs"]
mod artifacts;
#[allow(unused_imports)]
pub use artifacts::{ArtifactConfiguration, ConditionalPut};

#[derive(clap::Args)]
#[group(id = "provider")]
pub struct Configuration {
    #[arg(long)]
    pub provider_endpoint: String,
    #[arg(long)]
    pub provider_bucket: String,
    #[arg(long)]
    pub provider_region: String,
    #[arg(long)]
    pub provider_ca_file: Option<PathBuf>,
}
struct Credentials {
    access_key: String,
    secret_key: String,
}
pub struct Provider {
    client: Client,
    endpoint: Url,
    bucket: String,
    signing: Signing,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Completion {
    Completed,
    UploadGone,
}

fn unavailable() -> Error {
    Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "provider_unavailable",
        "transfer",
        "Object storage is unavailable",
    )
}
fn integrity() -> Error {
    Error::new(
        StatusCode::CONFLICT,
        "integrity_failed",
        "transfer",
        "Object integrity verification failed",
    )
}
fn header(headers: &mut HeaderMap, name: &'static str, value: &str) -> Result<()> {
    headers.insert(name, HeaderValue::from_str(value).map_err(|_| integrity())?);
    Ok(())
}
impl Provider {
    pub fn from_configuration(
        config: Configuration,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        Self::from_environment(config, |name| std::env::var(name))
    }
    pub(crate) fn from_environment(
        config: Configuration,
        environment: impl Fn(&str) -> std::result::Result<String, std::env::VarError>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        Self::configure(config, environment)
            .map_err(|_| "invalid or unavailable provider configuration".into())
    }
    fn configure(
        config: Configuration,
        environment: impl Fn(&str) -> std::result::Result<String, std::env::VarError>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        Self::configure_with_env_names(
            config,
            "TAKEOFF_PROVIDER_ACCESS_KEY",
            "TAKEOFF_PROVIDER_SECRET_KEY",
            environment,
        )
    }
    fn configure_with_env_names(
        config: Configuration,
        access_key_env: &str,
        secret_key_env: &str,
        environment: impl Fn(&str) -> std::result::Result<String, std::env::VarError>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let credentials = Credentials {
            access_key: environment(access_key_env)
                .map_err(|_| "missing or invalid provider access key")?,
            secret_key: environment(secret_key_env)
                .map_err(|_| "missing or invalid provider secret key")?,
        };
        if credentials.access_key.is_empty()
            || credentials.access_key.len() > 128
            || !credentials
                .access_key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || credentials.secret_key.is_empty()
            || credentials.secret_key.len() > 1024
            || !credentials.secret_key.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err("invalid credentials".into());
        }
        let endpoint = Url::parse(&config.provider_endpoint)?;
        let loopback = endpoint.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if !(endpoint.scheme() == "https" || endpoint.scheme() == "http" && loopback)
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.path() != "/"
        {
            return Err("invalid endpoint".into());
        }
        if config.provider_bucket.is_empty()
            || config.provider_bucket.len() > 63
            || !config
                .provider_bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
            || config.provider_bucket == "."
            || config.provider_bucket == ".."
            || config.provider_region.is_empty()
            || config.provider_region.len() > 64
            || !config
                .provider_region
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("invalid bucket or region".into());
        }
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300));
        if let Some(path) = config.provider_ca_file {
            let certificates = reqwest::Certificate::from_pem_bundle(&std::fs::read(path)?)?;
            if certificates.is_empty() {
                return Err("empty CA bundle".into());
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        Ok(Self {
            client: builder.build()?,
            endpoint,
            bucket: config.provider_bucket,
            signing: Signing {
                access_key: credentials.access_key,
                secret_key: credentials.secret_key,
                region: config.provider_region,
            },
        })
    }
    fn url(&self, blob: &CdnBlob, query: &[(&str, &str)]) -> Result<Url> {
        if blob.key.is_empty()
            || blob.key.starts_with('/')
            || blob.key.split('/').any(|p| p == "." || p == "..")
            || blob.key.chars().any(char::is_control)
        {
            return Err(integrity());
        }
        let mut url = self.endpoint.clone();
        url.set_path(&format!(
            "/{}/{}",
            encode(&self.bucket, false),
            encode(&blob.key, true)
        ));
        if !query.is_empty() {
            let mut pairs = query
                .iter()
                .map(|(key, value)| (encode(key, false), encode(value, false)))
                .collect::<Vec<_>>();
            pairs.sort();
            url.set_query(Some(
                &pairs
                    .into_iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join("&"),
            ));
        }
        Ok(url)
    }
    async fn send(
        &self,
        method: Method,
        blob: &CdnBlob,
        query: &[(&str, &str)],
        mut headers: HeaderMap,
        payload: &str,
        body: Body,
    ) -> Result<Response> {
        let url = self.url(blob, query)?;
        self.signing
            .sign(&method, &url, &mut headers, payload)
            .map_err(|_| unavailable())?;
        self.client
            .request(method, url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|_| unavailable())
    }
    /// Decide whether this key can be reused, without writing to the provider.
    pub async fn reusable(&self, blob: &CdnBlob) -> Result<bool> {
        let mut headers = HeaderMap::new();
        if blob.sha256.is_some() {
            header(&mut headers, "x-amz-checksum-mode", "ENABLED")?;
        }
        let response = self
            .send(
                Method::HEAD,
                blob,
                &[],
                headers,
                &hash(b""),
                Body::from(""),
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if response.status() != StatusCode::OK {
            return Err(unavailable());
        }
        let Some(digest) = blob.sha256.as_deref() else {
            return Ok(true);
        };
        let length = single_header(response.headers(), "content-length")
            .and_then(|value| value.parse::<u64>().ok());
        if length.is_some_and(|length| length != blob.size) {
            return Err(integrity());
        }
        // User metadata and composite multipart checksums do not prove the
        // full-object digest. Only accept a provider checksum typed as such.
        if length.is_some()
            && single_header(response.headers(), "x-amz-checksum-type") == Some("FULL_OBJECT")
        {
            if let Some(actual) = single_header(response.headers(), "x-amz-checksum-sha256")
                .filter(|value| is_sha256_checksum(value))
            {
                let expected = checksum(digest).ok_or_else(integrity)?;
                return if actual == expected { Ok(true) } else { Err(integrity()) };
            }
        }
        self.verify_readback(blob, digest).await?;
        Ok(true)
    }

    async fn verify_readback(&self, blob: &CdnBlob, digest: &str) -> Result<()> {
        let mut response = self
            .send(Method::GET, blob, &[], HeaderMap::new(), &hash(b""), Body::from(""))
            .await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Err(integrity()),
            _ => return Err(unavailable()),
        }
        if response.content_length().is_some_and(|length| length != blob.size) {
            return Err(integrity());
        }
        let mut remaining = blob.size;
        let mut state = Sha256::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            remaining = remaining.checked_sub(chunk.len() as u64).ok_or_else(integrity)?;
            state.update(&chunk);
        }
        if remaining != 0 || hex(&state.finalize()) != digest {
            return Err(integrity());
        }
        Ok(())
    }

    pub async fn require_reusable(&self, blob: &CdnBlob) -> Result<()> {
        if self.reusable(blob).await? {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &'static str) -> Option<&'a str> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn is_sha256_checksum(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 44
        && bytes[43] == b'='
        && b"AEIMQUYcgkosw048".contains(&bytes[42])
        && bytes[..42].iter().all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
}
#[cfg(test)]
#[path = "provider_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
pub fn test_configuration() -> Configuration {
    Configuration {
        provider_endpoint: "http://127.0.0.1:9".into(),
        provider_bucket: "synthetic-test-bucket".into(),
        provider_region: "synthetic-test-region".into(),
        provider_ca_file: None,
    }
}

#[cfg(test)]
pub(crate) fn test_environment(name: &str) -> std::result::Result<String, std::env::VarError> {
    match name {
        "TAKEOFF_PROVIDER_ACCESS_KEY" => Ok("SYNTHETIC_TEST_ACCESS".into()),
        "TAKEOFF_PROVIDER_SECRET_KEY" => Ok("synthetic-test-secret-not-a-client-token".into()),
        _ => Err(std::env::VarError::NotPresent),
    }
}
