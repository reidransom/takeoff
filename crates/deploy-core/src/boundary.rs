//! Versioned authenticated upload messages. No credentials are serializable here.
use crate::{
    validate_digest, validate_relative_path, validate_site, PathError, MAX_SITE_FILE_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
    pub target: String,
    pub files: Vec<UploadFile>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoragePolicy {
    pub provider_profile: String,
    pub environment: String,
    pub asset_prefix: String,
    pub cdn_base_url: String,
    pub handoff_namespace: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizationRequest {
    pub version: u64,
    pub action: Action,
    pub target: String,
    pub upload_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authorization {
    pub version: u64,
    pub user_id: u64,
    pub website_id: u64,
    pub website: String,
    pub target: String,
    pub action: Action,
    pub upload_id: String,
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
    pub target: String,
    pub upload_id: String,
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

pub fn validate_upload(site: &str, request: &mut UploadRequest) -> Result<u64, PathError> {
    validate_site(site)?;
    validate_site(&request.target)?;
    if request.version != 1 {
        return Err(PathError("unsupported version"));
    }
    let mut paths = BTreeSet::new();
    let mut bytes = 0u64;
    for f in &request.files {
        validate_relative_path(&f.path)?;
        validate_digest(&f.sha256)?;
        if f.size > MAX_SITE_FILE_BYTES || !paths.insert(f.path.as_str()) {
            return Err(PathError("oversized or duplicate file"));
        }
        if f.role == FileRole::Public && (f.path == "_emails" || f.path.starts_with("_emails/")) {
            return Err(PathError("private input cannot be public"));
        }
        bytes = bytes
            .checked_add(f.size)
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
    Ok(bytes)
}
pub fn upload_manifest(site: &str, upload_id: &str, request: &UploadRequest) -> BoundaryManifest {
    BoundaryManifest {
        version: 1,
        site: site.into(),
        target: request.target.clone(),
        upload_id: upload_id.into(),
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
pub fn inventory_id(manifest: &BoundaryManifest) -> String {
    use sha2::{Digest, Sha256};
    // All object keys are ASCII schema keys, all numbers safe positive integers.
    // serde_json::Value's sorted maps therefore implement RFC 8785 for this schema.
    let inventory = serde_json::json!({"manifest": manifest, "cdn_blobs": []});
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&inventory).expect("typed inventory"))
    )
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
