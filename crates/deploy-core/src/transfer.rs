//! Canonical transfer metadata derived only from the authorized storage policy.
use crate::boundary::{
    upload_manifest, validate_upload, BoundaryManifest, StoragePolicy, UploadRequest,
    MAX_SAFE_INTEGER,
};
use crate::{
    storage_policy::validate_basename,
    validate_digest, PathError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const PART_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetUpload {
    pub path: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts_sha256: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CdnBlob {
    pub entry_id: String,
    pub path: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts_sha256: Vec<String>,
    pub key: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub checksum: bool,
    pub manifest: BoundaryManifest,
    pub cdn_blobs: Vec<CdnBlob>,
}

/// Multipart layout is determined by length, not by the presence of checksums.
pub fn multipart_count(size: u64) -> u64 {
    if size > PART_BYTES {
        size.div_ceil(PART_BYTES)
    } else {
        0
    }
}

fn entry_id(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

impl CdnBlob {
    pub fn validate_transfer(&self, checksum: bool) -> Result<(), PathError> {
        if self.entry_id != entry_id(&self.key) {
            return Err(PathError("invalid asset entry ID"));
        }
        validate_checksums(self.size, checksum, self.sha256.as_deref(), &self.parts_sha256)
    }

    /// The expected length and optional digest of a zero-based multipart slice.
    pub fn part(&self, index: usize) -> Option<(u64, Option<&str>)> {
        if index as u64 >= multipart_count(self.size) {
            return None;
        }
        let length = (self.size - index as u64 * PART_BYTES).min(PART_BYTES);
        let digest = self.parts_sha256.get(index).map(String::as_str);
        Some((length, digest))
    }
}

fn valid_content_type(value: &str) -> bool {
    if value.len() > 255 {
        return false;
    }
    let (media, parameters) = match value.split_once(';') {
        Some((media, parameters)) => (media, Some(parameters)),
        None => (value, None),
    };
    if let Some(parameters) = parameters {
        if parameters.is_empty() || !parameters.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return false;
        }
    }
    let Some((kind, subtype)) = media.split_once('/') else {
        return false;
    };
    let token = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                    )
            })
    };
    token(kind) && token(subtype)
}

pub(crate) fn validate_assets(assets: &[AssetUpload], checksum: bool) -> Result<(), PathError> {
    let mut basenames = BTreeSet::new();
    for asset in assets {
        crate::boundary::check_page_role(&asset.path, false)?;
        if asset.path.split('/').any(|part| part == "_emails") {
            return Err(PathError("private input cannot be CDN content"));
        }
        let basename = asset.path.rsplit('/').next().expect("path has a basename");
        validate_basename(basename)?;
        if !basenames.insert(basename) {
            return Err(PathError("duplicate asset object key"));
        }
        if !valid_content_type(&asset.content_type) {
            return Err(PathError("invalid asset content type"));
        }
        validate_checksums(asset.size, checksum, asset.sha256.as_deref(), &asset.parts_sha256)?;
    }
    Ok(())
}

fn validate_checksums(
    size: u64,
    checksum: bool,
    digest: Option<&str>,
    parts: &[String],
) -> Result<(), PathError> {
    let count = multipart_count(size);
    if size > MAX_SAFE_INTEGER || count > 10_000 {
        return Err(PathError("asset size exceeds the multipart limit"));
    }
    if checksum != digest.is_some() || parts.len() as u64 != if checksum { count } else { 0 } {
        return Err(PathError("asset checksums must match the requested mode and ordered 16 MiB parts"));
    }
    for value in digest.into_iter().chain(parts.iter().map(String::as_str)) {
        validate_digest(value)?;
    }
    Ok(())
}

/// Validate and sort source entries, deriving all provider identities from policy.
pub fn prepare_inventory(
    site: &str,
    id: &str,
    request: &mut UploadRequest,
    policy: &StoragePolicy,
) -> Result<Inventory, PathError> {
    validate_upload(site, request)?;
    let namespace = policy.asset_namespace(site)?;
    let mut manifest = upload_manifest(site, id, request);
    let mut cdn_blobs = Vec::with_capacity(request.cdn_blobs.len());
    manifest.assets.reserve(request.cdn_blobs.len());
    for asset in &request.cdn_blobs {
        let basename = asset.path.rsplit('/').next().expect("validated asset path");
        let (key, url) = namespace.destination(basename)?;
        manifest.assets.push(url.clone());
        cdn_blobs.push(CdnBlob {
            entry_id: entry_id(&key),
            path: asset.path.clone(),
            size: asset.size,
            sha256: asset.sha256.clone(),
            content_type: asset.content_type.clone(),
            parts_sha256: asset.parts_sha256.clone(),
            key,
            url,
        });
    }
    manifest.assets.sort_unstable();
    Ok(Inventory {
        checksum: request.checksum,
        manifest,
        cdn_blobs,
    })
}

/// RFC 8785 hash of a prepared inventory. All schema keys are ASCII and all
/// numbers are safe integers; sorted Value maps provide its canonical encoding.
pub fn inventory_digest(inventory: &Inventory) -> String {
    let value = serde_json::to_value(inventory).expect("typed inventory");
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&value).expect("typed inventory"))
    )
}

/// RFC 8785 digest of the completed manifest alone, excluding transfer plans.
/// Schema keys are ASCII and sizes are safe integers, so sorted Value maps
/// provide the canonical encoding without changing literal Unicode paths.
pub fn manifest_digest(manifest: &BoundaryManifest) -> String {
    let value = serde_json::to_value(manifest).expect("typed manifest");
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&value).expect("typed manifest"))
    )
}
