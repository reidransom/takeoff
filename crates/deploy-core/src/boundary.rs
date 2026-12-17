//! Versioned authenticated upload messages. No credentials are serializable here.
use crate::{
    transfer::{validate_assets, AssetUpload},
    validate_digest, validate_relative_path, validate_site, PathError, MAX_SITE_FILE_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const PUBLISH_INTENT: &str = "x-r2ware-publish-intent";
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Inspect,
    Upload,
    Publish,
    Recover,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileRole {
    Public,
    Private,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadFile {
    pub role: FileRole,
    pub path: String,
    pub size: u64,
    pub sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadRequest {
    pub version: u64,
    pub branch: String,
    #[serde(default)]
    pub checksum: bool,
    pub files: Vec<UploadFile>,
    #[serde(default)]
    pub cdn_blobs: Vec<AssetUpload>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoragePolicy {
    pub environment: String,
    pub cdn_base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket_key_prefix: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizationRequest {
    pub version: u64,
    pub action: Action,
    pub branch: String,
    pub deploy_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authorization {
    pub version: u64,
    pub user_id: u64,
    pub website_id: u64,
    pub website: String,
    pub branch: String,
    pub action: Action,
    pub deploy_id: String,
    pub expected_generation: u64,
    #[serde(deserialize_with = "required_nullable")]
    pub token_expires_at: Option<String>,
    pub storage_policy: StoragePolicy,
}
fn required_nullable<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d)
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryManifest {
    pub version: u64,
    pub site: String,
    pub branch: String,
    pub deploy_id: String,
    pub files: Vec<BoundaryFile>,
    pub private_files: Vec<BoundaryFile>,
    pub assets: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}
impl From<&UploadFile> for BoundaryFile {
    fn from(f: &UploadFile) -> Self {
        Self {
            path: f.path.clone(),
            size: f.size,
            sha256: f.sha256.clone(),
        }
    }
}

/// The first segment is reserved even when a CDN selector overlaps it.
pub fn private_page_path(path: &str) -> bool {
    path.split('/').next().is_some_and(|part| part.eq_ignore_ascii_case("private"))
}

pub(crate) fn check_page_role(path: &str, private: bool) -> Result<(), PathError> {
    if !private_page_path(path) {
        return Ok(());
    }
    let valid = private && path.starts_with("private/") && path.split('/').skip(1).all(|part| {
        !matches!(part, "" | "_emails" | "_redirects")
            && !part.starts_with('.')
            && !part.contains(['%', '?', '#', ':'])
            && !part.bytes().any(|b| b.is_ascii_control())
    });
    if !valid {
        return Err(PathError("invalid private page path or role"));
    }
    Ok(())
}

pub fn validate_upload(site: &str, request: &mut UploadRequest) -> Result<u64, PathError> {
    validate_site(site)?;
    crate::validate_branch(&request.branch)?;
    if request.version != 1 {
        return Err(PathError("unsupported version"));
    }
    validate_assets(&request.cdn_blobs, request.checksum)?;
    let mut paths = BTreeSet::new();
    let mut sizes = BTreeMap::new();
    let mut bytes = 0u64;
    for f in &request.files {
        check_page_role(&f.path, f.role == FileRole::Private)?;
        validate_digest(&f.sha256)?;
        if f.size > MAX_SITE_FILE_BYTES {
            return Err(PathError("oversized site file"));
        }
        if f.role == FileRole::Public && f.path.split('/').any(|part| part == "_emails") {
            return Err(PathError("private input cannot be public"));
        }
        if f.role == FileRole::Private
            && matches!(f.path.split('/').next(), Some("public" | "release.json"))
        {
            return Err(PathError("private path collides with build layout"));
        }
    }
    for (path, size, digest) in request
        .files
        .iter()
        .map(|f| (&f.path, f.size, Some(f.sha256.as_str())))
        .chain(
            request
                .cdn_blobs
                .iter()
                .map(|f| (&f.path, f.size, f.sha256.as_deref())),
        )
    {
        validate_relative_path(path)?;
        if !paths.insert(path.as_str()) {
            return Err(PathError("duplicate path"));
        }
        if let Some(previous) = digest.and_then(|digest| sizes.insert(digest, size)) {
            if previous != size {
                return Err(PathError("conflicting hash size"));
            }
        }
        bytes = bytes
            .checked_add(size)
            .filter(|n| *n <= MAX_SAFE_INTEGER)
            .ok_or(PathError("upload too large"))?;
    }
    for path in &paths {
        for (i, _) in path.match_indices('/') {
            if paths.contains(&path[..i]) {
                return Err(PathError("file/directory collision"));
            }
        }
    }
    request.files.sort_by(|a, b| a.path.cmp(&b.path));
    request.cdn_blobs.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(bytes)
}
pub fn upload_manifest(site: &str, deploy_id: &str, request: &UploadRequest) -> BoundaryManifest {
    BoundaryManifest {
        version: 1,
        site: site.into(),
        branch: request.branch.clone(),
        deploy_id: deploy_id.into(),
        files: request
            .files
            .iter()
            .filter(|f| f.role == FileRole::Public)
            .map(BoundaryFile::from)
            .collect(),
        private_files: request
            .files
            .iter()
            .filter(|f| f.role == FileRole::Private)
            .map(BoundaryFile::from)
            .collect(),
        assets: vec![],
    }
}

/// serde_json::Value alone accepts duplicate keys. Reject them at every depth
/// before typed deserialization, including nested policy/error objects.
pub fn strict_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, serde_json::Error> {
    let unique: Unique = serde_json::from_slice(bytes)?;
    serde_json::from_value(unique.0)
}
struct Unique(serde_json::Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Unique;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("unambiguous JSON")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Unique, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some((k, v)) = map.next_entry::<String, Unique>()? {
                    if values.insert(k, v.0).is_some() {
                        return Err(serde::de::Error::custom("duplicate key"));
                    }
                }
                Ok(Unique(serde_json::Value::Object(values)))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Unique, A::Error> {
                let mut values = Vec::new();
                while let Some(v) = seq.next_element::<Unique>()? {
                    values.push(v.0);
                }
                Ok(Unique(values.into()))
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Unique, E> {
                if v > MAX_SAFE_INTEGER {
                    return Err(E::custom("integer out of range"));
                }
                Ok(Unique(v.into()))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Unique, E> {
                Err(E::custom("negative integer"))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Unique, E> {
                Err(E::custom("noninteger number"))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Unique, E> {
                Ok(Unique(serde_json::Value::Null))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Unique, E> {
                self.visit_none()
            }
        }
        d.deserialize_any(Visitor)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryError {
    pub code: String,
    pub stage: String,
    pub message: String,
    pub details: BTreeMap<String, serde_json::Value>,
}
