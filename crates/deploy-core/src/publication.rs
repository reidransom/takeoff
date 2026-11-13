//! Strict Dash publication outcomes. Transfer completion is never publication success.
use crate::{
    boundary::{strict_json, BoundaryError, BoundaryManifest, MAX_SAFE_INTEGER},
    transfer::manifest_digest,
    validate_digest, validate_relative_path, validate_site, PathError,
};
use serde::{Deserialize, Serialize};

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
    pub target: String,
    pub manifest_id: String,
    pub expected_generation: u64,
    pub state: String,
    pub result: String,
    #[serde(deserialize_with = "required_nullable")]
    pub release_id: Option<u64>,
    #[serde(deserialize_with = "required_nullable")]
    pub generation: Option<u64>,
    pub manifest: BoundaryManifest,
    #[serde(deserialize_with = "required_nullable")]
    pub error: Option<BoundaryError>,
    pub attempt: u64,
}

/// The caller's original immutable publication binding and completed manifest.
pub struct PublicationExpectation<'a> {
    pub operation_id: &'a str,
    pub deploy_id: &'a str,
    pub website_id: u64,
    pub target: &'a str,
    pub manifest_id: &'a str,
    pub expected_generation: u64,
    pub manifest: &'a BoundaryManifest,
}

impl Publication {
    pub fn parse(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        strict_json(bytes)
    }

    pub fn succeeded(&self) -> bool {
        self.state == "committed" && self.result == "succeeded"
    }

    pub fn validate(&self, expected: &PublicationExpectation<'_>) -> Result<(), PathError> {
        if self.version != 1
            || !canonical_uuid(&self.deploy_id)
            || !canonical_uuid(&self.operation_id)
            || self.deploy_id == self.operation_id
            || self.operation_id != expected.operation_id
            || self.deploy_id != expected.deploy_id
            || self.website_id == 0
            || self.website_id > MAX_SAFE_INTEGER
            || self.website_id != expected.website_id
            || self.target != expected.target
            || validate_site(&self.target).is_err()
            || self.manifest_id != expected.manifest_id
            || validate_digest(&self.manifest_id).is_err()
            || self.expected_generation != expected.expected_generation
            || self.expected_generation > MAX_SAFE_INTEGER
            || self.attempt == 0
            || self.attempt > MAX_SAFE_INTEGER
            || self
                .release_id
                .is_some_and(|id| id == 0 || id > MAX_SAFE_INTEGER)
            || self.generation.is_some_and(|n| n > MAX_SAFE_INTEGER)
            || &self.manifest != expected.manifest
            || self.manifest.version != 1
            || validate_site(&self.manifest.site).is_err()
            || self.manifest.deploy_id != self.deploy_id
            || self.manifest.target != self.target
            || manifest_digest(&self.manifest) != self.manifest_id
        {
            return Err(PathError("publication binding mismatch"));
        }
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
        "website_not_found" | "operation_not_found" => 404,
        "identity_conflict" | "generation_conflict" | "policy_changed" | "target_unavailable" => {
            409
        }
        "upload_limit" => 413,
        "invalid_request" | "invalid_build" | "invalid_release" | "private_input_invalid" => 422,
        "caddy_rejected" | "symlink_failed" => 502,
        "authorization_unavailable" | "publication_unavailable" | "activation_unresolved" => 503,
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
