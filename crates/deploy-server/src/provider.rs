use crate::boundary_error::{Error, Result};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use deploy_core::transfer::CdnBlob;
use reqwest::{redirect::Policy, Body, Client, Method, Response, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
    time::Duration,
};
#[path = "provider_signing.rs"]
mod signing;
use signing::{checksum, encode, hash, hex, xml, Signing};
#[path = "provider_uploads.rs"]
mod uploads;

#[derive(clap::Args)]
#[group(id = "provider")]
pub struct Configuration {
    #[arg(long)]
    pub provider_endpoint: String,
    #[arg(long)]
    pub provider_bucket: String,
    #[arg(long)]
    pub provider_region: String,
    /// Private owned JSON file containing access_key and secret_key.
    #[arg(long)]
    pub provider_credentials_file: PathBuf,
    #[arg(long)]
    pub provider_ca_file: Option<PathBuf>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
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
fn matches(headers: &HeaderMap, name: &str, expected: &str) -> bool {
    let mut values = headers.get_all(name).iter();
    values.next().and_then(|v| v.to_str().ok()) == Some(expected) && values.next().is_none()
}
impl Provider {
    pub fn from_configuration(
        config: Configuration,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        Self::configure(config).map_err(|_| "invalid or unavailable provider configuration".into())
    }
    fn configure(config: Configuration) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&config.provider_credentials_file)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err("private owned credentials required".into());
        }
        let mut bytes = Vec::new();
        file.take(8193).read_to_end(&mut bytes)?;
        if bytes.len() > 8192 {
            return Err("oversized credentials".into());
        }
        let credentials: Credentials = serde_json::from_slice(&bytes)?;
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
    fn check_metadata(response: &Response, blob: &CdnBlob) -> Result<()> {
        if !matches(response.headers(), "content-length", &blob.size.to_string())
            || !matches(response.headers(), "content-type", &blob.content_type)
            || !matches(response.headers(), "x-amz-meta-sha256", &blob.sha256)
        {
            return Err(integrity());
        }
        Ok(())
    }
    pub async fn verify(&self, blob: &CdnBlob) -> Result<bool> {
        checksum(&blob.sha256).ok_or_else(integrity)?;
        let response = self
            .send(
                Method::HEAD,
                blob,
                &[],
                HeaderMap::new(),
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
        Self::check_metadata(&response, blob)?;
        let mut response = self
            .send(
                Method::GET,
                blob,
                &[],
                HeaderMap::new(),
                &hash(b""),
                Body::from(""),
            )
            .await?;
        if response.status() != StatusCode::OK {
            return Err(unavailable());
        }
        Self::check_metadata(&response, blob)?;
        let mut count = 0u64;
        let mut digest = Sha256::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            count = count
                .checked_add(chunk.len() as u64)
                .filter(|n| *n <= blob.size)
                .ok_or_else(integrity)?;
            digest.update(&chunk);
        }
        if count != blob.size || hex(&digest.finalize()) != blob.sha256 {
            return Err(integrity());
        }
        Ok(true)
    }
}
#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;

#[cfg(test)]
pub fn test_configuration(directory: &std::path::Path) -> Configuration {
    use std::os::unix::fs::PermissionsExt;
    let path = directory.join("provider-credentials.json");
    std::fs::write(&path, br#"{"access_key":"SYNTHETIC_TEST_ACCESS","secret_key":"synthetic-test-secret-not-a-client-token"}"#).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    Configuration {
        provider_endpoint: "http://127.0.0.1:9".into(),
        provider_bucket: "synthetic-test-bucket".into(),
        provider_region: "synthetic-test-region".into(),
        provider_credentials_file: path,
        provider_ca_file: None,
    }
}
