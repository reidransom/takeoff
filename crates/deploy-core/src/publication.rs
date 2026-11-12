//! Strict Dash publication outcomes. Transfer completion is never publication success.
use crate::{
    boundary::{strict_json, BoundaryError, BoundaryManifest, MAX_SAFE_INTEGER},
    validate_digest, validate_relative_path, PathError,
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
    pub upload_id: String,
    pub website_id: u64,
    pub target: String,
    pub inventory_id: String,
    pub expected_generation: u64,
    pub state: String,
    pub result: String,
    #[serde(deserialize_with = "required_nullable")]
    pub release_id: Option<u64>,
    #[serde(deserialize_with = "required_nullable")]
    pub generation: Option<u64>,
    #[serde(deserialize_with = "required_nullable")]
    pub manifest: Option<BoundaryManifest>,
    #[serde(deserialize_with = "required_nullable")]
    pub error: Option<BoundaryError>,
    pub attempt: u64,
    pub handoff: PublicationHandoff,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationHandoff {
    pub namespace: String,
    pub upload_id: String,
    pub inventory_id: String,
    pub state: String,
}

/// The caller's original, immutable upload binding and canonical manifest.
pub struct PublicationExpectation<'a> {
    pub operation_id: &'a str,
    pub upload_id: &'a str,
    pub website_id: u64,
    pub target: &'a str,
    pub inventory_id: &'a str,
    pub expected_generation: u64,
    pub namespace: &'a str,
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
            || !canonical_uuid(&self.upload_id)
            || !canonical_uuid(&self.operation_id)
            || self.upload_id == self.operation_id
            || self.operation_id != expected.operation_id
            || self.upload_id != expected.upload_id
            || self.website_id == 0
            || self.website_id > MAX_SAFE_INTEGER
            || self.website_id != expected.website_id
            || self.target != expected.target
            || self.inventory_id != expected.inventory_id
            || validate_digest(&self.inventory_id).is_err()
            || self.expected_generation != expected.expected_generation
            || self.expected_generation > MAX_SAFE_INTEGER
            || self.handoff.namespace != expected.namespace
            || self.handoff.upload_id != self.upload_id
            || self.handoff.inventory_id != self.inventory_id
            || !matches!(self.handoff.state.as_str(), "held" | "released")
            || self.attempt == 0
            || self.attempt > MAX_SAFE_INTEGER
            || self
                .release_id
                .is_some_and(|id| id == 0 || id > MAX_SAFE_INTEGER)
            || self.generation.is_some_and(|n| n > MAX_SAFE_INTEGER)
            || self
                .manifest
                .as_ref()
                .is_some_and(|m| m != expected.manifest)
        {
            return Err(PathError("publication binding mismatch"));
        }
        if let Some(error) = &self.error {
            validate_safe_error(error)?;
        }
        let admitted = matches!(self.state.as_str(), "admitted" | "activating" | "committed");
        if admitted && (self.release_id.is_none() || self.manifest.is_none()) {
            return Err(PathError("publication admission evidence missing"));
        }
        let consistent = match (self.state.as_str(), self.result.as_str()) {
            ("committed", "succeeded") => {
                self.release_id.is_some()
                    && self.manifest.is_some()
                    && self.error.is_none()
                    && self.handoff.state == "released"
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

/// Stable boundary codes and their HTTP statuses; never forward native diagnostics.
pub fn error_http_status(code: &str) -> Option<u16> {
    Some(match code {
        "invalid_service" | "invalid_token" => 401,
        "deploy_forbidden" => 403,
        "website_not_found" | "operation_not_found" => 404,
        "identity_conflict" | "generation_conflict" | "policy_changed" | "target_unavailable" => {
            409
        }
        "upload_limit" => 413,
        "invalid_request"
        | "hook_rejected"
        | "invalid_handoff"
        | "invalid_release"
        | "private_input_invalid" => 422,
        "caddy_rejected" => 502,
        "authorization_unavailable" | "publication_unavailable" | "activation_unresolved" => 503,
        _ => return None,
    })
}

/// The version-one producer's public messages are deliberately finite. A new
/// native exception or diagnostic cannot accidentally become client-visible.
pub fn validate_safe_error(error: &BoundaryError) -> Result<(), PathError> {
    if error_http_status(&error.code).is_none()
        || !matches!(
            error.stage.as_str(),
            "authorization"
                | "pre_site"
                | "pre_files"
                | "transfer"
                | "post_files"
                | "handoff"
                | "parse"
                | "admission"
                | "activation"
                | "caddy_validate"
                | "caddy_reload"
                | "recovery"
        )
        || !matches!(
            error.message.as_str(),
            "Invalid service credential"
                | "Invalid client credential"
                | "Deployment is not permitted"
                | "Website not found"
                | "Target is unavailable"
                | "Storage policy is unavailable"
                | "Authorization is unavailable"
                | "Invalid boundary request"
                | "Boundary message exceeds its byte limit"
                | "Upload binding not found"
                | "Publication not found"
                | "Callback identity conflicts with its binding"
                | "Storage policy changed"
                | "Target generation changed"
                | "An upload precondition was rejected"
                | "Upload policy rejected the event"
                | "Inventory identity does not match"
                | "Inventory digest does not match"
                | "Publication callback conflicts"
                | "Recovery identity conflicts"
                | "Invalid finalized handoff"
                | "Finalized handoff is invalid"
                | "Private input could not be parsed"
                | "Public configuration could not be parsed"
                | "Release could not be admitted"
                | "Edge configuration was rejected"
                | "Publication requires recovery"
                | "Publication outcome requires explicit recovery"
                | "Publication is unavailable"
        )
    {
        return Err(PathError("unsafe publication error"));
    }
    for (key, value) in &error.details {
        let safe = match (key.as_str(), value) {
            ("path", serde_json::Value::String(path)) => {
                path.len() <= 4096 && validate_relative_path(path).is_ok()
            }
            ("field" | "reason", serde_json::Value::String(text)) => {
                !text.is_empty()
                    && text.len() <= 128
                    && text.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'_' | b'-' | b'.')
                    })
            }
            (
                "line" | "column" | "index" | "count" | "limit" | "size" | "expected" | "actual",
                serde_json::Value::Number(number),
            ) => number.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER),
            _ => false,
        };
        if !safe {
            return Err(PathError("unsafe publication error details"));
        }
    }
    Ok(())
}
