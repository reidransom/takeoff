//! Strict Dash publication outcomes. Transfer completion is never publication success.
use crate::{
    boundary::{strict_json, BoundaryError, BoundaryManifest, MAX_SAFE_INTEGER},
    transfer::manifest_digest,
    validate_digest, validate_relative_path, validate_site, PathError,
};
use serde::{Deserialize, Serialize};
pub use crate::inspection::{validate_original_manifest, SelectedManifest};

fn required_nullable<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub version: u64,
    pub operation_id: String,
    pub deploy_id: String,
    pub website_id: u64,
    pub branch: String,
    #[serde(deserialize_with = "required_nullable")]
    pub manifest_id: Option<String>,
    pub expected_generation: u64,
    pub state: String,
    pub result: String,
    #[serde(deserialize_with = "required_nullable")]
    pub release_id: Option<u64>,
    #[serde(deserialize_with = "required_nullable")]
    pub generation: Option<u64>,
    #[serde(deserialize_with = "required_nullable")]
    pub manifest: Option<PublicationManifest>,
    #[serde(deserialize_with = "required_nullable")]
    pub error: Option<BoundaryError>,
    pub attempt: u64,
    #[serde(deserialize_with = "required_nullable")]
    pub original_evidence: Option<OriginalEvidence>,
}

/// The caller's original immutable publication binding and completed manifest.
pub struct PublicationExpectation<'a> {
    pub operation_id: &'a str,
    pub deploy_id: &'a str,
    pub website_id: u64,
    pub branch: &'a str,
    pub manifest_id: &'a str,
    pub expected_generation: u64,
    pub manifest: &'a BoundaryManifest,
}

/// Strict branch/target shapes distinguish current and historical manifests even
/// when both use revision 1; only sealed evidence permits a historical read.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PublicationManifest {
    Current(BoundaryManifest),
    Historical(serde_json::Value),
}

impl PublicationManifest {
    pub fn current(&self) -> Option<&BoundaryManifest> {
        match self {
            Self::Current(manifest) => Some(manifest),
            Self::Historical(_) => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalEvidence {
    pub protocol: String,
    #[serde(deserialize_with = "required_nullable")]
    pub version: Option<u64>,
    pub destination: String,
    #[serde(deserialize_with = "required_nullable")]
    pub manifest_id: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub request_fingerprint: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub release_json_sha256: Option<String>,
}

impl OriginalEvidence {
    pub fn validate(&self, branch: &str) -> Result<(), PathError> {
        let expected = if self.destination == "live" { "main" } else { &self.destination };
        if expected != branch
            || crate::validate_branch(branch).is_err()
            || !matches!((self.protocol.as_str(), self.version),
                ("completed_build" | "retained_upload", Some(1)) | ("rollback", None))
            || [&self.manifest_id, &self.request_fingerprint, &self.release_json_sha256]
                .into_iter().flatten().any(|digest| validate_digest(digest).is_err())
        {
            return Err(PathError("invalid original publication evidence"));
        }
        Ok(())
    }
}

impl Publication {
    pub fn parse(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        let publication: Self = strict_json(bytes)?;
        if publication.original_evidence.is_none()
            && publication.manifest.as_ref().is_some_and(|m| m.current().is_none())
        {
            return Err(serde::de::Error::custom("invalid current publication manifest"));
        }
        Ok(publication)
    }

    pub fn succeeded(&self) -> bool {
        self.state == "committed" && self.result == "succeeded"
    }

    pub fn validate(&self, expected: &PublicationExpectation<'_>) -> Result<(), PathError> {
        let manifest = self.manifest.as_ref().and_then(PublicationManifest::current)
            .ok_or(PathError("current publication manifest missing"))?;
        if self.version != 1
            || self.original_evidence.is_some()
            || !canonical_uuid(&self.deploy_id)
            || !canonical_uuid(&self.operation_id)
            || self.deploy_id == self.operation_id
            || self.operation_id != expected.operation_id
            || self.deploy_id != expected.deploy_id
            || self.website_id == 0
            || self.website_id > MAX_SAFE_INTEGER
            || self.website_id != expected.website_id
            || self.branch != expected.branch
            || crate::validate_branch(&self.branch).is_err()
            || self.manifest_id.as_deref() != Some(expected.manifest_id)
            || validate_digest(expected.manifest_id).is_err()
            || self.expected_generation != expected.expected_generation
            || self.expected_generation > MAX_SAFE_INTEGER
            || self.attempt == 0
            || self.attempt > MAX_SAFE_INTEGER
            || self
                .release_id
                .is_some_and(|id| id == 0 || id > MAX_SAFE_INTEGER)
            || self.generation.is_some_and(|n| n > MAX_SAFE_INTEGER)
            || manifest != expected.manifest
            || manifest.version != 1
            || validate_site(&manifest.site).is_err()
            || manifest.deploy_id != self.deploy_id
            || manifest.branch != self.branch
            || manifest_digest(manifest) != expected.manifest_id
        {
            return Err(PathError("publication binding mismatch"));
        }
        self.validate_outcome()
    }

    /// Observational status validation. Historical bodies remain original and are
    /// never hashed, converted into current manifests or admitted for mutation.
    pub fn validate_read(&self, site: &str, branch: &str, operation_id: &str) -> Result<(), PathError> {
        if let Some(evidence) = &self.original_evidence {
            evidence.validate(branch)?;
            if self.version != 1 || self.branch != branch || self.operation_id != operation_id
                || !canonical_uuid(&self.operation_id) || !canonical_uuid(&self.deploy_id)
                || self.operation_id == self.deploy_id || self.website_id == 0
                || self.website_id > MAX_SAFE_INTEGER || self.attempt == 0
                || self.attempt > MAX_SAFE_INTEGER || self.expected_generation > MAX_SAFE_INTEGER
                || self.manifest_id != evidence.manifest_id
            {
                return Err(PathError("historical publication binding mismatch"));
            }
            if let Some(manifest) = &self.manifest {
                let PublicationManifest::Historical(value) = manifest else {
                    return Err(PathError("historical publication manifest mismatch"));
                };
                validate_original_manifest(value, evidence, site, branch, Some(&self.deploy_id))?;
            }
            // The recorded old outcome, including its original error, is evidence.
            return Ok(());
        }
        let manifest = self.manifest.as_ref().and_then(PublicationManifest::current)
            .ok_or(PathError("current publication manifest missing"))?;
        if manifest.site != site {
            return Err(PathError("publication website mismatch"));
        }
        crate::inspection::validate_manifest_inventory(manifest)?;
        self.validate(&PublicationExpectation {
            operation_id, deploy_id: &self.deploy_id, website_id: self.website_id, branch,
            manifest_id: self.manifest_id.as_deref().ok_or(PathError("manifest digest missing"))?,
            expected_generation: self.expected_generation, manifest,
        })
    }

    fn validate_outcome(&self) -> Result<(), PathError> {
        if let Some(error) = &self.error {
            validate_safe_error(error)?;
        }
        if matches!(self.state.as_str(), "admitted" | "activating" | "committed")
            && self.release_id.is_none()
        {
            return Err(PathError("publication admission evidence missing"));
        }
        let consistent = match (self.state.as_str(), self.result.as_str()) {
            ("committed", "succeeded") => {
                self.release_id.is_some()
                    && self.error.is_none()
                    && self.expected_generation.checked_add(1) == self.generation
            }
            ("conflicted" | "rejected", "failed") => {
                self.error.is_some() && self.generation.is_none()
            }
            ("prepared" | "admitted" | "activating", "pending") => {
                self.error.is_none() && self.generation.is_none()
            }
            ("prepared" | "admitted" | "activating", "unknown") => self.generation.is_none(),
            ("prepared" | "admitted", "failed") => {
                self.error.is_some() && self.generation.is_none()
            }
            _ => false,
        };
        if !consistent {
            return Err(PathError("inconsistent publication outcome"));
        }
        if self
            .error
            .as_ref()
            .is_some_and(|e| e.code == "activation_unresolved" && self.result != "unknown")
        {
            return Err(PathError("uncertainty is not a definite outcome"));
        }
        Ok(())
    }
}

/// Canonical lowercase RFC 4122 UUID v4 without an additional UUID dependency.
pub fn canonical_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(b)
            }
        })
        && bytes[14] == b'4'
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
}

/// Stable generic boundary codes and their HTTP statuses.
pub fn error_http_status(code: &str) -> Option<u16> {
    Some(match code {
        "invalid_service" | "invalid_token" => 401,
        "deploy_forbidden" => 403,
        "website_not_found" | "operation_not_found" | "unknown_release"
            | "unknown_publication" | "upload_not_found" => 404,
        "identity_conflict" | "operation_conflict" | "generation_conflict" | "policy_changed"
            | "branch_unavailable" | "branch_conflict" | "hostname_conflict"
            | "default_branch_protected" | "historical_operation" | "integrity_failed"
            | "provider_unresolved" => 409,
        "upload_expired" => 410,
        "upload_limit" => 413,
        "invalid_request" | "invalid_build" | "invalid_release" | "private_input_invalid"
            | "invalid_rollback" | "invalid_branch" => 422,
        "protocol_version_unsupported" => 426,
        "storage_unavailable" => 500,
        "caddy_rejected" | "symlink_failed" => 502,
        "authorization_unavailable" | "publication_unavailable" | "activation_unresolved"
            | "provider_unavailable" => 503,
        _ => return None,
    })
}

/// Accept bounded public prose, not a finite list of producer message spellings.
/// Structured diagnostics remain restricted to safe field names and value types.
pub fn validate_safe_error(error: &BoundaryError) -> Result<(), PathError> {
    if error_http_status(&error.code).is_none()
        || !matches!(
            error.stage.as_str(),
            "authorization"
                | "build"
                | "parse"
                | "activation"
                | "symlink"
                | "caddy_validate"
                | "caddy_load"
                | "commit"
                | "recovery"
                | "transfer"
        )
        || !safe_message(&error.message)
    {
        return Err(PathError("unsafe publication error"));
    }
    for (key, value) in &error.details {
        if !safe_detail(key, value) {
            return Err(PathError("unsafe publication error details"));
        }
    }
    Ok(())
}

fn safe_message(message: &str) -> bool {
    let bounded = !message.is_empty()
        && message.len() <= 512
        && message.trim() == message
        && !message
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '<' | '>'));
    let secret = [
        "bearer ",
        "authorization:",
        "password=",
        "secret=",
        "token=",
        "traceback",
        "select * ",
        "insert into ",
        "delete from ",
    ]
    .iter()
    .any(|marker| {
        message
            .as_bytes()
            .windows(marker.len())
            .any(|part| part.eq_ignore_ascii_case(marker.as_bytes()))
    });
    bounded && !secret
}

fn safe_detail(key: &str, value: &serde_json::Value) -> bool {
    match (key, value) {
        ("path", serde_json::Value::String(path)) => {
            path.len() <= 4096 && validate_relative_path(path).is_ok()
        }
        ("field" | "reason", serde_json::Value::String(text)) => {
            !text.is_empty()
                && text.len() <= 128
                && text.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.')
                })
        }
        (
            "line" | "column" | "index" | "count" | "limit" | "size" | "expected" | "actual",
            serde_json::Value::Number(number),
        ) => number.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER),
        _ => false,
    }
}
