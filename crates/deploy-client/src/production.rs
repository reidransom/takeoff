use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub(super) struct Endpoint<'a> {
    root: String,
    local: bool,
    token: Option<&'a str>,
    command_options: String,
}
impl<'a> Endpoint<'a> {
    pub fn new(url: &str, site: &str, token: Option<&'a str>) -> Result<Self, &'static str> {
        let url = reqwest::Url::parse(url).map_err(|_| "invalid endpoint URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("endpoint must be an HTTP(S) URL without credentials, query, or fragment");
        }
        let root = url.as_str().trim_end_matches('/');
        let root = root.strip_suffix("/api/v2").unwrap_or(root);
        let local = url.path().trim_end_matches('/').ends_with("/v0");
        let loopback = url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(&['[', ']'][..])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if !local && url.scheme() != "https" && !loopback {
            return Err("Dash endpoint requires HTTPS unless its host is localhost or a literal loopback IP");
        }
        let token = if local {
            None
        } else {
            Some(
                token
                    .filter(|t| !t.trim().is_empty())
                    .ok_or("Dash API key required: set api_key in ~/.config/dash/credentials.toml or DASH_API_TOKEN")?,
            )
        };
        Ok(Self {
            command_options: format!("--url {} --site {}", shell_quote(root), shell_quote(site)),
            root: if local {
                root.to_owned()
            } else {
                format!("{root}/api/v2/websites/{site}/sync")
            },
            local,
            token,
        })
    }
    pub fn production(&self) -> bool {
        !self.local
    }
    pub fn token(&self) -> Option<&str> {
        self.token
    }
    pub fn route(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.root)
    }
    pub fn get(&self, client: &Client, url: &str) -> reqwest::blocking::RequestBuilder {
        client.get(url).bearer_auth(self.token.unwrap_or_default())
    }
    pub fn command_options(&self) -> &str {
        &self.command_options
    }
    pub fn post(&self, client: &Client, url: &str) -> reqwest::blocking::RequestBuilder {
        let request = client.post(url);
        if let Some(token) = self.token {
            request.bearer_auth(token)
        } else {
            request
        }
    }
    pub fn inspect_url(&self) -> String {
        format!("{}/plan", self.root)
    }
    pub fn plan_url(&self) -> String {
        format!(
            "{}/{}",
            self.root,
            if self.local { "plan" } else { "deployments" }
        )
    }
    pub fn blob_url(&self, id: &str, digest: &str) -> String {
        format!(
            "{}/{}/{id}/blobs/{digest}",
            self.root,
            if self.local { "plans" } else { "deployments" }
        )
    }
    pub fn complete_url(&self, id: &str) -> String {
        if self.local {
            format!("{}/multipart/complete", self.root)
        } else {
            format!("{}/deployments/{id}/multipart/complete", self.root)
        }
    }
    pub fn commit_url(&self, id: &str) -> String {
        if self.local {
            format!("{}/plans/{id}/finalize", self.root)
        } else {
            format!("{}/deployments/{id}/commit", self.root)
        }
    }
}

pub(super) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// Whole-file and multipart digests share a single bounded streaming scan.
pub(super) fn hash_source(mut source: File, cdn: bool) -> io::Result<(u64, String, Vec<String>)> {
    let multipart = cdn && source.metadata()?.len() > CHUNK_BYTES;
    let mut whole = Sha256::new();
    let mut part = Sha256::new();
    let mut parts = vec![];
    let mut size = 0u64;
    let mut part_bytes = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = source.read(&mut buffer[..((CHUNK_BYTES - part_bytes) as usize).min(64 * 1024)])?;
        if n == 0 {
            break;
        }
        whole.update(&buffer[..n]);
        if multipart {
            part.update(&buffer[..n]);
        }
        size = size
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::other("size overflow"))?;
        part_bytes += n as u64;
        if part_bytes == CHUNK_BYTES {
            if multipart {
                parts.push(format!("{:x}", part.finalize_reset()));
            }
            part_bytes = 0;
        }
    }
    if multipart && part_bytes > 0 {
        parts.push(format!("{:x}", part.finalize()));
    }
    Ok((size, format!("{:x}", whole.finalize()), parts))
}

#[derive(Serialize)]
pub(super) struct DeploymentRequest<'a> {
    manifest: DeploymentManifest<'a>,
}
#[derive(Serialize)]
struct DeploymentManifest<'a> {
    version: u32,
    site: &'a str,
    target: &'a str,
    upload_id: &'a str,
    files: Vec<ManifestFile>,
    assets: Vec<String>,
    cdn_blobs: Vec<CdnBlob<'a>>,
}
#[derive(Serialize)]
struct CdnBlob<'a> {
    path: &'a str,
    size: u64,
    sha256: &'a str,
    content_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    parts_sha256: Option<&'a Vec<String>>,
}
pub(super) fn deployment_request<'a>(
    upload_id: &'a str,
    request: &'a PlanRequest,
    checksums: &'a BTreeMap<String, Vec<String>>,
) -> DeploymentRequest<'a> {
    DeploymentRequest {
        manifest: DeploymentManifest {
            version: 1,
            site: &request.site,
            target: &request.target,
            upload_id,
            files: request
                .files
                .iter()
                .filter(|f| f.role == AssetRole::SiteFile)
                .map(|f| ManifestFile {
                    path: f.path.clone(),
                    size: f.size,
                    sha256: f.sha256.clone(),
                })
                .collect(),
            assets: vec![],
            cdn_blobs: request
                .files
                .iter()
                .filter(|f| f.role == AssetRole::CdnAsset)
                .map(|f| CdnBlob {
                    path: &f.path,
                    size: f.size,
                    sha256: &f.sha256,
                    content_type: mime_guess::from_path(&f.path)
                        .first_raw()
                        .unwrap_or("application/octet-stream"),
                    parts_sha256: checksums.get(&f.path),
                })
                .collect(),
        },
    }
}

pub(super) fn checksum_header(digest: &str) -> String {
    fn nibble(b: u8) -> u8 {
        if b <= b'9' {
            b - b'0'
        } else {
            b - b'a' + 10
        }
    }
    let bytes: [u8; 32] = std::array::from_fn(|i| {
        let pair = &digest.as_bytes()[i * 2..i * 2 + 2];
        nibble(pair[0]) * 16 + nibble(pair[1])
    });
    STANDARD.encode(bytes)
}
fn validate_headers(
    headers: &BTreeMap<String, String>,
    digest: &str,
    production: bool,
) -> Result<(), &'static str> {
    if headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie"))
    {
        return Err("credential header in storage upload plan");
    }
    let mut values = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("x-amz-checksum-sha256"))
        .map(|(_, v)| v);
    if production && (values.next() != Some(&checksum_header(digest)) || values.next().is_some()) {
        return Err("storage upload checksum differs from scanned source");
    }
    Ok(())
}
fn storage_url(url: &str) -> Result<(), &'static str> {
    let url = reqwest::Url::parse(url).map_err(|_| "invalid storage upload URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("invalid storage upload URL");
    }
    Ok(())
}
pub(super) fn validate_plan<'a>(
    request: &'a PlanRequest,
    checksums: &BTreeMap<String, Vec<String>>,
    plan: &PlanResponse,
    production: bool,
) -> Result<Vec<&'a FileEntry>, &'static str> {
    validate_site(&plan.plan_id).map_err(|_| "invalid deployment plan identifier")?;
    let mut uploaded = BTreeSet::new();
    for upload in &plan.cdn_uploads {
        let (path, key, url) = match upload {
            CdnUploadPlan::SinglePut { path, key, url, .. }
            | CdnUploadPlan::Multipart { path, key, url, .. } => (path, key, url),
        };
        let entry = request
            .files
            .iter()
            .find(|f| &f.path == path && f.role == AssetRole::CdnAsset)
            .ok_or("unplanned CDN source")?;
        if !plan.assets.iter().any(|a| {
            &a.path == path
                && &a.key == key
                && &a.url == url
                && a.size == entry.size
                && a.sha256 == entry.sha256
        }) || !uploaded.insert(key)
        {
            return Err("inconsistent or duplicate CDN upload descriptor");
        }
        match upload {
            CdnUploadPlan::SinglePut {
                put_url,
                size,
                sha256,
                headers,
                ..
            } => {
                if *size != entry.size || sha256 != &entry.sha256 || entry.size > CHUNK_BYTES {
                    return Err("inconsistent single upload descriptor");
                }
                storage_url(put_url)?;
                validate_headers(headers, sha256, production)?;
            }
            CdnUploadPlan::Multipart {
                upload_id,
                part_size,
                parts,
                ..
            } => {
                if entry.size <= CHUNK_BYTES || *part_size != CHUNK_BYTES || upload_id.is_empty() {
                    return Err("inconsistent multipart descriptor");
                }
                let expected =
                    plan_parts(entry.size, CHUNK_BYTES).map_err(|_| "invalid multipart layout")?;
                let digests = checksums
                    .get(path)
                    .ok_or("missing scanned part checksums")?;
                if parts.len() != expected.len() || digests.len() != expected.len() {
                    return Err("incomplete multipart descriptor");
                }
                for ((part, expected), digest) in parts.iter().zip(expected).zip(digests) {
                    if part.part_number != expected.part_number
                        || part.offset != expected.offset
                        || part.length != expected.length
                    {
                        return Err("inconsistent multipart layout");
                    }
                    storage_url(&part.put_url)?;
                    validate_headers(&part.headers, digest, production)?;
                }
            }
        }
    }
    // Resolve every CDN source, including objects omitted from upload work.
    let expected_paths: BTreeSet<_> = request
        .files
        .iter()
        .filter(|f| f.role == AssetRole::CdnAsset)
        .map(|f| f.path.as_str())
        .collect();
    if plan.assets.len() != expected_paths.len()
        || plan
            .assets
            .iter()
            .map(|a| a.path.as_str())
            .collect::<BTreeSet<_>>()
            != expected_paths
        || plan.assets.iter().any(|a| {
            !request
                .files
                .iter()
                .any(|f| f.path == a.path && f.size == a.size && f.sha256 == a.sha256)
        })
    {
        return Err("incomplete or inconsistent asset resolution");
    }
    missing_sources(request, plan)
}
fn missing_sources<'a>(
    request: &'a PlanRequest,
    plan: &PlanResponse,
) -> Result<Vec<&'a FileEntry>, &'static str> {
    let mut seen = std::collections::BTreeSet::new();
    plan.missing_blobs
        .iter()
        .map(|blob| {
            if !seen.insert(&blob.sha256) {
                return Err("duplicate missing blob");
            }
            request
                .files
                .iter()
                .find(|f| {
                    f.role == AssetRole::SiteFile && f.sha256 == blob.sha256 && f.size == blob.size
                })
                .ok_or("foreign or inconsistent missing blob")
        })
        .collect()
}
#[derive(Deserialize)]
pub(super) struct CommitResponse {
    pub manifest: ReleaseManifest,
    pub release_id: u64,
    pub state: String,
}
pub(super) fn validate_commit(committed: &CommitResponse) -> Result<(), &'static str> {
    if committed.state != "committed" || committed.release_id == 0 {
        return Err("deployment was not committed to a release");
    }
    Ok(())
}

#[cfg(test)]
mod acceptance_tests {
    use super::*;

    fn inventory() -> (PlanRequest, PlanResponse) {
        let file = FileEntry {
            path: "assets/a".into(),
            size: 3,
            sha256: "a".repeat(64),
            role: AssetRole::CdnAsset,
        };
        let asset = ResolvedAsset {
            path: file.path.clone(),
            size: file.size,
            sha256: file.sha256.clone(),
            key: "key".into(),
            url: "https://cdn.example/a".into(),
        };
        (
            PlanRequest {
                site: "site".into(),
                target: "live".into(),
                files: vec![file],
            },
            PlanResponse {
                plan_id: "plan".into(),
                missing_blobs: vec![],
                assets: vec![asset],
                cdn_uploads: vec![],
            },
        )
    }

    #[test]
    fn reused_assets_require_exact_inventory() {
        let (request, plan) = inventory();
        assert!(validate_plan(&request, &BTreeMap::new(), &plan, true)
            .unwrap()
            .is_empty());
        for fault in 0..5 {
            let mut invalid = plan.clone();
            match fault {
                0 => invalid.assets.clear(),
                1 => invalid.assets.push(invalid.assets[0].clone()),
                2 => invalid.assets[0].path = "foreign".into(),
                3 => invalid.assets[0].size += 1,
                _ => invalid.assets[0].sha256 = "b".repeat(64),
            }
            assert_eq!(
                validate_plan(&request, &BTreeMap::new(), &invalid, true).unwrap_err(),
                "incomplete or inconsistent asset resolution"
            );
        }
    }

    #[test]
    fn missing_blobs_resolve_first_site_alias_and_reject_bad_descriptors() {
        let (mut request, mut plan) = inventory();
        let site = FileEntry {
            path: "index.html".into(),
            role: AssetRole::SiteFile,
            ..request.files[0].clone()
        };
        request.files.push(site.clone());
        request.files.push(FileEntry {
            path: "alias.html".into(),
            ..site.clone()
        });
        plan.missing_blobs.push(Blob {
            sha256: site.sha256.clone(),
            size: site.size,
        });
        let sources = validate_plan(&request, &BTreeMap::new(), &plan, true).unwrap();
        assert_eq!(sources, vec![&request.files[1]]);
        for fault in 0..3 {
            let mut invalid = plan.clone();
            let expected = match fault {
                0 => {
                    invalid.missing_blobs[0].sha256 = "b".repeat(64);
                    "foreign or inconsistent missing blob"
                }
                1 => {
                    invalid.missing_blobs[0].size += 1;
                    "foreign or inconsistent missing blob"
                }
                _ => {
                    invalid.missing_blobs.push(invalid.missing_blobs[0].clone());
                    "duplicate missing blob"
                }
            };
            assert_eq!(
                validate_plan(&request, &BTreeMap::new(), &invalid, true).unwrap_err(),
                expected
            );
        }
        // CDN content alone does not authorize a site-blob transfer.
        request.files.retain(|f| f.role == AssetRole::CdnAsset);
        assert_eq!(
            validate_plan(&request, &BTreeMap::new(), &plan, true).unwrap_err(),
            "foreign or inconsistent missing blob"
        );
    }
}
