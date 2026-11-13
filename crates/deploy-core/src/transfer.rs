//! Canonical transfer metadata derived only from the authorized storage policy.
use crate::boundary::{
    upload_manifest, validate_upload, BoundaryManifest, StoragePolicy, UploadRequest,
    MAX_SAFE_INTEGER,
};
use crate::{encode_path, validate_digest, PathError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const PART_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetUpload {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub content_type: String,
    pub parts_sha256: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CdnBlob {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub content_type: String,
    pub parts_sha256: Vec<String>,
    pub key: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub manifest: BoundaryManifest,
    pub cdn_blobs: Vec<CdnBlob>,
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

pub(crate) fn validate_assets(assets: &[AssetUpload]) -> Result<(), PathError> {
    let mut identities = BTreeMap::new();
    for asset in assets {
        if asset.size > MAX_SAFE_INTEGER {
            return Err(PathError("asset size is not a safe integer"));
        }
        if asset.path.split('/').any(|part| part == "_emails") {
            return Err(PathError("private input cannot be CDN content"));
        }
        if !valid_content_type(&asset.content_type) {
            return Err(PathError("invalid asset content type"));
        }
        let count = if asset.size > PART_BYTES {
            asset.size.div_ceil(PART_BYTES)
        } else {
            0
        };
        if count > 10_000 || asset.parts_sha256.len() as u64 != count {
            return Err(PathError("checksums must match ordered 16 MiB parts"));
        }
        for digest in &asset.parts_sha256 {
            validate_digest(digest)?;
        }
        // Prefix is common to every asset, so digest/basename identifies the
        // provider key before policy is available to validate_upload.
        let identity = (
            &asset.sha256,
            asset.path.rsplit('/').next().unwrap_or_default(),
        );
        if let Some(previous) = identities.insert(identity, asset) {
            if previous.size != asset.size
                || previous.content_type != asset.content_type
                || previous.parts_sha256 != asset.parts_sha256
            {
                return Err(PathError("conflicting metadata for the same object key"));
            }
        }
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
    let mut manifest = upload_manifest(site, id, request);
    let mut cdn_blobs = Vec::with_capacity(request.cdn_blobs.len());
    let mut urls = BTreeSet::new();
    for asset in &request.cdn_blobs {
        let basename = asset.path.rsplit('/').next().expect("validated asset path");
        let key = format!("{}{}-{basename}", policy.asset_prefix, asset.sha256);
        if key.len() > 1024 {
            return Err(PathError("asset object key exceeds 1024 bytes"));
        }
        let url = format!("{}/{}", policy.cdn_base_url, encode_path(&key));
        urls.insert(url.clone());
        cdn_blobs.push(CdnBlob {
            path: asset.path.clone(),
            size: asset.size,
            sha256: asset.sha256.clone(),
            content_type: asset.content_type.clone(),
            parts_sha256: asset.parts_sha256.clone(),
            key,
            url,
        });
    }
    manifest.assets = urls.into_iter().collect();
    Ok(Inventory {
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
