//! Selected-manifest reads discriminate immutable history from current admission.
use crate::{
    boundary::{BoundaryManifest, StoragePolicy, MAX_SAFE_INTEGER},
    publication::{canonical_uuid, OriginalEvidence, PublicationManifest},
    validate_digest, validate_relative_path, PathError,
};
use serde::{Deserialize, Serialize};

fn required_nullable<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where D: serde::Deserializer<'de>, T: Deserialize<'de> {
    Option::<T>::deserialize(d)
}

/// Validate a trusted historical read without rehashing or converting its identity.
pub fn validate_original_manifest(
    value: &serde_json::Value,
    evidence: &OriginalEvidence,
    site: &str,
    branch: &str,
    deploy_id: Option<&str>,
) -> Result<(), PathError> {
    evidence.validate(branch)?;
    let object = value.as_object().ok_or(PathError("historical manifest is not an object"))?;
    let id_key = match evidence.protocol.as_str() {
        "completed_build" => "deploy_id",
        "retained_upload" => "upload_id",
        _ => return Err(PathError("invalid historical manifest protocol")),
    };
    let required = ["version", "site", "target", id_key, "files", "assets"];
    if required.iter().any(|key| !object.contains_key(*key))
        || object.keys().any(|key| !required.contains(&key.as_str()) && key != "private_files")
        || (id_key == "deploy_id" && !object.contains_key("private_files"))
        || value["version"].as_u64() != Some(1)
        || value["site"].as_str() != Some(site)
        || value["target"].as_str() != Some(evidence.destination.as_str())
        || !value[id_key].as_str().is_some_and(canonical_uuid)
        || deploy_id.is_some_and(|id| value[id_key].as_str() != Some(id))
    {
        return Err(PathError("historical manifest identity differs"));
    }
    for key in ["files", "private_files"] {
        if key == "private_files" && !object.contains_key(key) { continue; }
        let entries = value[key].as_array().ok_or(PathError("historical file inventory missing"))?;
        let mut prior: Option<&str> = None;
        for entry in entries {
            let fields = entry.as_object().ok_or(PathError("invalid historical file"))?;
            let path = entry["path"].as_str().ok_or(PathError("invalid historical file path"))?;
            if fields.len() != 3 || !fields.contains_key("size") || !fields.contains_key("sha256")
                || validate_relative_path(path).is_err() || prior.is_some_and(|p| p >= path)
                || !entry["size"].as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER)
                || !entry["sha256"].as_str().is_some_and(|s| validate_digest(s).is_ok())
            { return Err(PathError("invalid historical file inventory")); }
            prior = Some(path);
        }
    }
    let assets = value["assets"].as_array().ok_or(PathError("historical asset inventory missing"))?;
    let mut prior: Option<&str> = None;
    for asset in assets {
        let url = asset.as_str().ok_or(PathError("invalid historical asset"))?;
        if url.is_empty() || prior.is_some_and(|p| p >= url) {
            return Err(PathError("invalid historical asset inventory"));
        }
        prior = Some(url);
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedManifest {
    pub version: u64,
    pub website_id: u64,
    pub branch: String,
    pub generation: u64,
    #[serde(deserialize_with = "required_nullable")]
    pub manifest: Option<PublicationManifest>,
    #[serde(deserialize_with = "required_nullable")]
    pub original_evidence: Option<OriginalEvidence>,
}

impl SelectedManifest {
    pub fn validate(&self, site: &str, branch: &str, website_id: u64) -> Result<(), PathError> {
        if self.version != 2 || self.website_id != website_id || website_id == 0
            || website_id > MAX_SAFE_INTEGER || self.branch != branch
            || crate::validate_branch(branch).is_err() || self.generation > MAX_SAFE_INTEGER
        { return Err(PathError("selected manifest binding mismatch")); }
        match (&self.manifest, &self.original_evidence) {
            (None, None) if self.generation == 0 => Ok(()),
            (Some(PublicationManifest::Current(manifest)), None)
                if manifest.version == 2 && manifest.site == site && manifest.branch == branch
                    && canonical_uuid(&manifest.deploy_id) => validate_manifest_inventory(manifest),
            (Some(PublicationManifest::Historical(value)), Some(evidence)) =>
                validate_original_manifest(value, evidence, site, branch, None),
            _ => Err(PathError("selected manifest evidence mismatch")),
        }
    }

    /// Scope provider references to the separately authorized storage namespace.
    pub fn validate_asset_policy(&self, policy: &StoragePolicy) -> Result<(), PathError> {
        match self.manifest.as_ref() {
            None => Ok(()),
            Some(PublicationManifest::Current(manifest)) =>
                validate_asset_urls(manifest.assets.iter().map(String::as_str), policy),
            Some(PublicationManifest::Historical(value)) => {
                let assets = value["assets"].as_array()
                    .ok_or(PathError("historical assets missing"))?;
                validate_asset_urls(assets.iter().map(|url| url.as_str().unwrap_or("")), policy)
            }
        }
    }
}

pub(crate) fn validate_manifest_inventory(manifest: &BoundaryManifest) -> Result<(), PathError> {
    for (private, files) in [(false, &manifest.files), (true, &manifest.private_files)] {
        let mut prior: Option<&str> = None;
        let mut prior_alias: Option<&str> = None;
        if private && files.len() > 100 {
            return Err(PathError("too many private inputs"));
        }
        for file in files {
            if validate_relative_path(&file.path).is_err() || validate_digest(&file.sha256).is_err()
                || file.size > crate::MAX_SITE_FILE_BYTES
                || prior.is_some_and(|p| p >= file.path.as_str()
                    || file.path.strip_prefix(p).is_some_and(|rest| rest.starts_with('/')))
            { return Err(PathError("invalid manifest inventory")); }
            if private {
                let name = file.path.strip_prefix("_emails/")
                    .ok_or(PathError("invalid private input path"))?;
                let alias = name.strip_suffix(".html").or_else(|| name.strip_suffix(".mjml"))
                    .ok_or(PathError("invalid private input type"))?;
                if alias.is_empty() || alias.len() > 64
                    || !alias.as_bytes()[0].is_ascii_lowercase() && !alias.as_bytes()[0].is_ascii_digit()
                    || !alias.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
                    || prior_alias == Some(alias)
                { return Err(PathError("invalid private input alias")); }
                prior_alias = Some(alias);
            } else if file.path.split('/').any(|part| part == "_emails") {
                return Err(PathError("private input cannot be public"));
            }
            prior = Some(&file.path);
        }
    }
    if manifest.assets.iter().any(|url| url.is_empty())
        || manifest.assets.windows(2).any(|pair| pair[0] >= pair[1])
    { return Err(PathError("invalid manifest asset inventory")); }
    Ok(())
}

fn validate_asset_urls<'a>(
    urls: impl Iterator<Item = &'a str>, policy: &StoragePolicy,
) -> Result<(), PathError> {
    let mut decoded = Vec::new();
    for url in urls {
        let key = url.strip_prefix(&policy.cdn_base_url).and_then(|rest| rest.strip_prefix('/'))
            .and_then(|rest| rest.strip_prefix(&policy.asset_prefix))
            .ok_or(PathError("asset URL outside authorized policy"))?;
        if key.len() < 66 || key.as_bytes()[64] != b'-'
            || !key.get(..64).is_some_and(|digest| validate_digest(digest).is_ok())
        { return Err(PathError("invalid asset URL identity")); }
        let name = &key.as_bytes()[65..];
        let unreserved = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~');
        if name.iter().all(unreserved) {
            if matches!(name, b"." | b".." | b"_emails")
                || policy.asset_prefix.len() + key.len() > 1024
            { return Err(PathError("invalid asset URL basename")); }
            continue;
        }
        decoded.clear();
        let mut index = 0;
        while index < name.len() {
            let byte = name[index];
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                decoded.push(byte);
                index += 1;
            } else if byte == b'%' && index + 2 < name.len() {
                let hex = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                let value = hex(name[index + 1]).zip(hex(name[index + 2]))
                    .map(|(high, low)| high * 16 + low)
                    .ok_or(PathError("noncanonical asset URL escape"))?;
                if value.is_ascii_alphanumeric() || matches!(value, 0 | b'/' | b'\\' | b'-' | b'_' | b'.' | b'~') {
                    return Err(PathError("noncanonical asset URL name"));
                }
                decoded.push(value);
                index += 3;
            } else {
                return Err(PathError("noncanonical asset URL"));
            }
        }
        if std::str::from_utf8(&decoded).is_err()
            || policy.asset_prefix.len() + 65 + decoded.len() > 1024
            || matches!(decoded.as_slice(), b"." | b".." | b"_emails")
        { return Err(PathError("invalid asset URL basename")); }
    }
    Ok(())
}
