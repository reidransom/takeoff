//! Immutable versioned artifact wire contract and binary bundle codec.
use crate::{validate_digest, validate_relative_path, PathError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use url::Url;

pub const MAX_ARTIFACT_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_ARTIFACT_BUNDLE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_ARTIFACT_MANIFEST_BYTES: usize = 1024 * 1024;
pub const MAX_ARTIFACT_FILES: usize = 4096;
pub const ARTIFACT_BUNDLE_CONTENT_TYPE: &str = "application/vnd.takeoff.artifact-bundle";
pub const IMMUTABLE_CACHE_CONTROL: &str = "public,max-age=31536000,immutable";

pub fn validate_artifact_owner(owner: &str) -> Result<&str, PathError> {
    let bytes = owner.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !(bytes[bytes.len() - 1].is_ascii_lowercase()
            || bytes[bytes.len() - 1].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(PathError("invalid artifact owner"));
    }
    Ok(owner)
}

pub fn validate_artifact_name(name: &str) -> Result<&str, PathError> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !(bytes[bytes.len() - 1].is_ascii_lowercase()
            || bytes[bytes.len() - 1].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(PathError("invalid artifact name"));
    }
    Ok(name)
}

pub fn validate_artifact_version(version: &str) -> Result<&str, PathError> {
    let Some(rest) = version.strip_prefix('v') else {
        return Err(PathError("invalid artifact version"));
    };
    if version.len() > 64 {
        return Err(PathError("invalid artifact version"));
    }
    let mut parts = rest.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(PathError("invalid artifact version"));
    };
    for part in [major, minor, patch] {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PathError("invalid artifact version"));
        }
    }
    Ok(version)
}

pub fn validate_artifact_path(path: &str) -> Result<&str, PathError> {
    validate_relative_path(path)?;
    if path.contains('?')
        || path.contains('#')
        || path.contains('%')
        || path.chars().any(char::is_control)
    {
        return Err(PathError("unsafe artifact path"));
    }
    for segment in path.split('/') {
        if segment.starts_with('.') {
            return Err(PathError("hidden artifact path"));
        }
    }
    Ok(path)
}

pub fn validate_content_type(value: &str) -> Result<&str, PathError> {
    if value.is_empty() || value.len() > 255 {
        return Err(PathError("invalid content type"));
    }
    let (media, parameters) = match value.split_once(';') {
        Some((media, parameters)) => (media, Some(parameters)),
        None => (value, None),
    };
    if let Some(parameters) = parameters {
        if parameters.is_empty() || !parameters.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(PathError("invalid content type"));
        }
    }
    let Some((kind, subtype)) = media.split_once('/') else {
        return Err(PathError("invalid content type"));
    };
    let token = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            })
    };
    if !token(kind) || !token(subtype) {
        return Err(PathError("invalid content type"));
    }
    Ok(value)
}

pub fn validate_artifact_prefix(prefix: &str) -> Result<&str, PathError> {
    let Some(stripped) = prefix.strip_suffix('/') else {
        return Err(PathError("artifact prefix must end with /"));
    };
    validate_artifact_path(stripped)?;
    Ok(prefix)
}

pub fn validate_manifest_key(key: &str) -> Result<&str, PathError> {
    validate_relative_path(key)?;
    if key.contains('?')
        || key.contains('#')
        || key.contains('%')
        || key.chars().any(char::is_control)
    {
        return Err(PathError("unsafe manifest key"));
    }
    for segment in key.split('/') {
        if segment.starts_with('.') {
            return Err(PathError("hidden manifest key"));
        }
    }
    Ok(key)
}

pub fn validate_public_base_url(raw: &str) -> Result<String, PathError> {
    let parsed = Url::parse(raw).map_err(|_| PathError("invalid public base URL"))?;
    let host = parsed
        .host_str()
        .ok_or(PathError("invalid public base URL"))?;
    let loopback = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !(parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(PathError("invalid public base URL"));
    }
    let mut normalized = parsed.to_string();
    if !normalized.ends_with('/') {
        normalized.push('/');
    }
    Ok(normalized)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub content_type: String,
}

impl ArtifactFile {
    pub fn validate(&self) -> Result<(), PathError> {
        validate_artifact_path(&self.path)?;
        if self.size > MAX_ARTIFACT_FILE_BYTES {
            return Err(PathError("artifact file exceeds maximum size"));
        }
        validate_digest(&self.sha256)?;
        validate_content_type(&self.content_type)?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactManifest {
    pub publish_last: String,
    pub files: Vec<ArtifactFile>,
}

impl ArtifactManifest {
    pub fn new(publish_last: String, mut files: Vec<ArtifactFile>) -> Result<Self, PathError> {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let manifest = Self {
            publish_last,
            files,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), PathError> {
        validate_artifact_path(&self.publish_last)?;
        if self.files.is_empty() || self.files.len() > MAX_ARTIFACT_FILES {
            return Err(PathError("invalid artifact file count"));
        }
        let mut seen = BTreeSet::new();
        let mut prev: Option<&str> = None;
        let mut total: u64 = 0;
        let mut found_marker = false;
        for file in &self.files {
            file.validate()?;
            if let Some(previous) = prev {
                if file.path.as_str() <= previous {
                    return Err(PathError("artifact manifest is not strictly sorted"));
                }
            }
            prev = Some(&file.path);
            if !seen.insert(file.path.as_str()) {
                return Err(PathError("duplicate artifact path"));
            }
            total = total
                .checked_add(file.size)
                .ok_or(PathError("artifact size overflow"))?;
            if total > MAX_ARTIFACT_BUNDLE_BYTES as u64 {
                return Err(PathError("artifact bundle exceeds maximum size"));
            }
            if file.path == self.publish_last {
                found_marker = true;
            }
        }
        if !found_marker {
            return Err(PathError("publish_last file missing from manifest"));
        }
        Ok(())
    }

    pub fn canonical_json(&self) -> Result<Vec<u8>, PathError> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|_| PathError("failed to encode artifact manifest"))
    }

    pub fn digest(&self) -> Result<String, PathError> {
        let bytes = self.canonical_json()?;
        Ok(format!("{:x}", Sha256::digest(&bytes)))
    }

    pub fn parse_json(bytes: &[u8]) -> Result<Self, PathError> {
        if bytes.len() > MAX_ARTIFACT_MANIFEST_BYTES {
            return Err(PathError("artifact manifest exceeds maximum size"));
        }
        reject_duplicate_json_keys(bytes)?;
        let manifest: Self =
            serde_json::from_slice(bytes).map_err(|_| PathError("invalid artifact manifest"))?;
        manifest.validate()?;
        Ok(manifest)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactAuthRequest {
    pub owner: String,
    pub artifact: String,
    pub version: String,
    pub publish_last: String,
}

impl ArtifactAuthRequest {
    pub fn validate(&self) -> Result<(), PathError> {
        validate_artifact_owner(&self.owner)?;
        validate_artifact_name(&self.artifact)?;
        validate_artifact_version(&self.version)?;
        validate_artifact_path(&self.publish_last)?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactAuthDecision {
    pub owner: String,
    pub artifact: String,
    pub version: String,
    pub prefix: String,
    pub manifest_key: String,
    pub public_base_url: String,
    pub publish_last: String,
}

impl ArtifactAuthDecision {
    pub fn validate_for(
        &self,
        owner: &str,
        artifact: &str,
        version: &str,
        publish_last: &str,
    ) -> Result<(), PathError> {
        validate_artifact_owner(&self.owner)?;
        validate_artifact_name(&self.artifact)?;
        validate_artifact_version(&self.version)?;
        validate_artifact_prefix(&self.prefix)?;
        validate_manifest_key(&self.manifest_key)?;
        let normalized_base = validate_public_base_url(&self.public_base_url)?;
        if normalized_base != self.public_base_url {
            return Err(PathError("public base URL must end with /"));
        }
        validate_artifact_path(&self.publish_last)?;
        if self.manifest_key.starts_with(&self.prefix) {
            return Err(PathError("manifest key must stay outside release prefix"));
        }
        if self.owner != owner
            || self.artifact != artifact
            || self.version != version
            || self.publish_last != publish_last
        {
            return Err(PathError("authorization decision does not match request"));
        }
        Ok(())
    }

    pub fn release_url(&self) -> String {
        format!("{}{}", self.public_base_url, self.prefix)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPublishResponse {
    pub owner: String,
    pub artifact: String,
    pub version: String,
    pub url: String,
    pub publish_last: String,
    pub files: Vec<ArtifactFile>,
}

impl ArtifactPublishResponse {
    pub fn validate_for(
        &self,
        owner: &str,
        artifact: &str,
        version: &str,
        publish_last: &str,
    ) -> Result<(), PathError> {
        validate_artifact_owner(&self.owner)?;
        if self.owner != owner
            || self.artifact != artifact
            || self.version != version
            || self.publish_last != publish_last
        {
            return Err(PathError("publish response does not match request"));
        }
        let normalized = validate_public_base_url(&self.url)?;
        if normalized != self.url {
            return Err(PathError("release URL must end with /"));
        }
        let manifest = ArtifactManifest {
            publish_last: self.publish_last.clone(),
            files: self.files.clone(),
        };
        manifest.validate()?;
        Ok(())
    }
}

/// Encode a validated manifest and matching file bodies (in manifest order) into
/// the binary artifact bundle wire format:
/// `[4-byte big-endian manifest length][canonical manifest JSON][raw file bytes...]`
pub fn encode_bundle(manifest: &ArtifactManifest, bodies: &[&[u8]]) -> Result<Vec<u8>, PathError> {
    let manifest_bytes = manifest.canonical_json()?;
    if manifest_bytes.len() > MAX_ARTIFACT_MANIFEST_BYTES {
        return Err(PathError("artifact manifest exceeds maximum size"));
    }
    if bodies.len() != manifest.files.len() {
        return Err(PathError("bundle file count does not match manifest"));
    }
    let mut total_size = 4usize
        .checked_add(manifest_bytes.len())
        .ok_or(PathError("bundle size overflow"))?;
    for (file, body) in manifest.files.iter().zip(bodies.iter()) {
        if body.len() as u64 != file.size {
            return Err(PathError("bundle file size does not match manifest"));
        }
        let digest = format!("{:x}", Sha256::digest(body));
        if digest != file.sha256 {
            return Err(PathError("bundle file digest does not match manifest"));
        }
        total_size = total_size
            .checked_add(body.len())
            .ok_or(PathError("bundle size overflow"))?;
        if total_size > MAX_ARTIFACT_BUNDLE_BYTES {
            return Err(PathError("artifact bundle exceeds maximum size"));
        }
    }
    let mut out = Vec::with_capacity(total_size);
    out.extend_from_slice(&(manifest_bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&manifest_bytes);
    for body in bodies {
        out.extend_from_slice(body);
    }
    Ok(out)
}

/// Decode and strictly verify an artifact bundle, checking lengths and SHA-256
/// digests of every file.
pub fn decode_bundle(bytes: &[u8]) -> Result<(ArtifactManifest, Vec<Vec<u8>>), PathError> {
    if bytes.len() < 4 || bytes.len() > MAX_ARTIFACT_BUNDLE_BYTES {
        return Err(PathError("invalid artifact bundle size"));
    }
    let manifest_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if manifest_len == 0
        || manifest_len > MAX_ARTIFACT_MANIFEST_BYTES
        || bytes.len() < 4 + manifest_len
    {
        return Err(PathError("invalid artifact manifest framing"));
    }
    let manifest = ArtifactManifest::parse_json(&bytes[4..4 + manifest_len])?;
    let mut cursor = 4 + manifest_len;
    let mut bodies = Vec::with_capacity(manifest.files.len());
    for file in &manifest.files {
        let size = usize::try_from(file.size).map_err(|_| PathError("artifact file too large"))?;
        let end = cursor
            .checked_add(size)
            .ok_or(PathError("artifact bundle truncated"))?;
        if end > bytes.len() {
            return Err(PathError("artifact bundle truncated"));
        }
        let slice = &bytes[cursor..end];
        let digest = format!("{:x}", Sha256::digest(slice));
        if digest != file.sha256 {
            return Err(PathError("artifact file digest mismatch"));
        }
        bodies.push(slice.to_vec());
        cursor = end;
    }
    if cursor != bytes.len() {
        return Err(PathError("trailing bytes in artifact bundle"));
    }
    Ok((manifest, bodies))
}

fn reject_duplicate_json_keys(bytes: &[u8]) -> Result<(), PathError> {
    use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
    use std::fmt;

    struct UniqueKeys;
    impl<'de> Visitor<'de> for UniqueKeys {
        type Value = ();
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("JSON without duplicate keys")
        }
        fn visit_bool<E>(self, _: bool) -> Result<(), E> { Ok(()) }
        fn visit_i64<E>(self, _: i64) -> Result<(), E> { Ok(()) }
        fn visit_u64<E>(self, _: u64) -> Result<(), E> { Ok(()) }
        fn visit_f64<E>(self, _: f64) -> Result<(), E> { Ok(()) }
        fn visit_str<E>(self, _: &str) -> Result<(), E> { Ok(()) }
        fn visit_unit<E>(self) -> Result<(), E> { Ok(()) }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element::<UniqueKeysSeed>()?.is_some() {}
            Ok(())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut keys = BTreeSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !keys.insert(key) {
                    return Err(de::Error::custom("duplicate key"));
                }
                map.next_value::<UniqueKeysSeed>()?;
            }
            Ok(())
        }
    }
    struct UniqueKeysSeed;
    impl<'de> Deserialize<'de> for UniqueKeysSeed {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(UniqueKeys)?;
            Ok(UniqueKeysSeed)
        }
    }
    serde_json::from_slice::<UniqueKeysSeed>(bytes)
        .map(|_| ())
        .map_err(|_| PathError("invalid or duplicate JSON field"))
}
