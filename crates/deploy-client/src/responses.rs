//! Exact revision-two observational envelopes; historical values are never rewritten.
use deploy_core::{boundary::MAX_SAFE_INTEGER, publication::{canonical_uuid, OriginalEvidence}, validate_branch};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use crate::PushError;

pub(crate) fn nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> { Option::deserialize(d) }
fn invalid() -> PushError { PushError::new("Dash", "invalid revision-2 response") }
fn id(v: Option<u64>) -> bool { v.is_none_or(|n| n > 0 && n <= MAX_SAFE_INTEGER) }
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inspection {
    state: String, edge_state: String,
    #[serde(deserialize_with="nullable")] edge_release_id: Option<u64>,
    #[serde(deserialize_with="nullable")] pointer_release_id: Option<u64>,
    #[serde(deserialize_with="nullable")] recorded_release_id: Option<u64>,
    generation: u64, unresolved_activations: Vec<Unresolved>,
    #[serde(default, skip_serializing_if="Option::is_none", deserialize_with="inspection_error")] error: Option<InspectionError>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InspectionError { code: String, message: String }
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Unresolved {
    kind: String, id: String, state: String,
    #[serde(deserialize_with="nullable")] release_id: Option<u64>,
    #[serde(deserialize_with="nullable")] prior_release_id: Option<u64>, expected_generation: u64,
}
impl Inspection {
    pub fn state(&self) -> &str {
        &self.state
    }
    fn validate(&self) -> bool {
        matches!(self.state.as_str(), "ready" | "degraded") && self.edge_state == "unverified"
            && self.edge_release_id.is_none() && id(self.pointer_release_id) && id(self.recorded_release_id)
            && self.generation <= MAX_SAFE_INTEGER
            && (self.state == "degraded") == self.error.is_some()
            && self.error.as_ref().is_none_or(|e| !e.code.is_empty() && e.code.len() <= 128 && !e.message.is_empty() && e.message.len() <= 1024)
            && self.unresolved_activations.iter().all(|u| matches!(u.kind.as_str(), "publication" | "rollback") && canonical_uuid(&u.id) && matches!(u.state.as_str(), "prepared" | "admitted" | "activating") && id(u.release_id) && id(u.prior_release_id) && u.expected_generation <= MAX_SAFE_INTEGER)
    }
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Releases {
    version: u64, site: String, branch: String,
    #[serde(deserialize_with="nullable")] release_id: Option<u64>, generation: u64,
    inspection: Inspection, releases: Vec<Release>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Release {
    release_id: u64, created_at: String,
    #[serde(deserialize_with="nullable")] selected: Option<bool>, available: bool,
    #[serde(deserialize_with="nullable")] original_evidence: Option<OriginalEvidence>,
}
impl Releases {
    pub fn validate(&self, site: &str, branch: &str) -> Result<(), PushError> {
        if self.version != 1 || self.site != site || self.branch != branch || validate_branch(branch).is_err()
            || !id(self.release_id) || self.generation > MAX_SAFE_INTEGER || !self.inspection.validate()
            || self.releases.iter().any(|r| !id(Some(r.release_id)) || !timestamp(&r.created_at) || r.original_evidence.as_ref().is_some_and(|e| e.validate(branch).is_err())) { return Err(invalid()); }
        Ok(())
    }
}
pub(crate) fn timestamp(s: &str) -> bool {
    // The contract requires UTC RFC3339, not a local-offset timestamp.
    s.ends_with('Z') && s.len() >= 20 && s.as_bytes().get(10) == Some(&b'T')
        && { let b = s.as_bytes();
            let number = |a: usize, z: usize| s.get(a..z).and_then(|x| x.parse::<u32>().ok());
            b.get(4) == Some(&b'-') && b.get(7) == Some(&b'-') && b.get(13) == Some(&b':') && b.get(16) == Some(&b':')
                && number(0,4).is_some() && number(5,7).is_some_and(|v| (1..=12).contains(&v))
                && number(8,10).is_some_and(|v| { let year = number(0,4).unwrap_or(0); let days = match number(5,7) { Some(2) => if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) { 29 } else { 28 }, Some(4 | 6 | 9 | 11) => 30, _ => 31 }; (1..=days).contains(&v) }) && number(11,13).is_some_and(|v| v < 24)
                && number(14,16).is_some_and(|v| v < 60) && number(17,19).is_some_and(|v| v < 60)
                && (s.len() == 20 || (b.get(19) == Some(&b'.') && b[20..b.len()-1].iter().all(u8::is_ascii_digit) && s.len() > 21))
        }
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rollback {
    pub version: u64, pub operation_id: String, pub branch: String, pub release_id: u64,
    pub expected_generation: u64,
    #[serde(deserialize_with="nullable")] pub generation: Option<u64>, pub state: String,
    #[serde(deserialize_with="nullable")] pub original_evidence: Option<OriginalEvidence>,
}
impl Rollback {
    pub fn validate(&self, branch: &str, operation: &str) -> Result<(), PushError> {
        if self.version != 1 || self.branch != branch || validate_branch(branch).is_err() || self.operation_id != operation || !canonical_uuid(operation)
            || !id(Some(self.release_id)) || self.expected_generation >= MAX_SAFE_INTEGER
            || !matches!(self.state.as_str(), "prepared" | "activating" | "committed" | "conflicted")
            || (if self.state == "committed" { self.generation != Some(self.expected_generation + 1) } else { self.generation.is_some() })
            || self.original_evidence.as_ref().is_some_and(|e| e.validate(branch).is_err()) { return Err(invalid()); }
        Ok(())
    }
}

pub(crate) fn value<T: Serialize>(v: T) -> Value { serde_json::to_value(v).expect("validated response JSON") }

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct History {
    version: u64, operation_id: String, upload_id: String, website_id: u64, branch: String,
    state: String,
    #[serde(deserialize_with="nullable")] release_id: Option<u64>,
    #[serde(deserialize_with="nullable")] manifest: Option<Value>,
    outcome: Value, created_at: String, updated_at: String,
    #[serde(deserialize_with="nullable")] original_evidence: Option<OriginalEvidence>,
}
impl History {
    pub fn validate(&self, site: &str, branch: &str, operation: &str) -> Result<(), PushError> {
        if self.version != 1 || self.operation_id != operation || !canonical_uuid(operation)
            || !canonical_uuid(&self.upload_id) || self.website_id == 0 || self.website_id > MAX_SAFE_INTEGER
            || self.branch != branch || validate_branch(branch).is_err() || !id(self.release_id)
            || !timestamp(&self.created_at) || !timestamp(&self.updated_at) || self.state.is_empty() { return Err(invalid()); }
        if let Some(evidence) = &self.original_evidence {
            evidence.validate(branch).map_err(|_| invalid())?;
            if let Some(manifest) = &self.manifest {
                deploy_core::publication::validate_original_manifest(manifest, evidence, site, branch, Some(&self.upload_id)).map_err(|_| invalid())?;
            }
        } else {
            if self.upload_id == operation { return Err(invalid()); }
            let publication: deploy_core::publication::Publication = deploy_core::publication::Publication::deserialize(&self.outcome).map_err(|_| invalid())?;
            publication.validate_read(site, branch, operation).map_err(|_| invalid())?;
            if publication.original_evidence.is_some() || publication.deploy_id != self.upload_id
                || publication.website_id != self.website_id || publication.state != self.state
                || publication.release_id != self.release_id || serde_json::to_value(publication.manifest).ok() != Some(serde_json::to_value(&self.manifest).expect("manifest JSON")) { return Err(invalid()); }
        }
        Ok(())
    }
}
fn inspection_error<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<InspectionError>, D::Error> {
    InspectionError::deserialize(d).map(Some)
}

fn valid_http_url(value: &str) -> bool {
    if value.is_empty() || value.chars().any(char::is_control) {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalBranches {
    pub version: u64,
    pub site: String,
    pub default_branch: String,
    pub branches: Vec<ExternalBranchSummary>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalBranchSummary {
    pub name: String,
    pub host: String,
    pub url: String,
    #[serde(default, deserialize_with = "nullable")]
    pub cdn_base_url: Option<String>,
    pub enabled: bool,
    pub is_default: bool,
    #[serde(deserialize_with = "nullable")]
    pub release_id: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    pub deployed_at: Option<String>,
    pub generation: u64,
    pub inspection: Inspection,
}

impl ExternalBranches {
    pub fn validate(&self, site: &str) -> Result<(), PushError> {
        if self.version != 1
            || self.site != site
            || validate_branch(&self.default_branch).is_err()
        {
            return Err(invalid());
        }
        let mut seen = std::collections::BTreeSet::new();
        for branch in &self.branches {
            if validate_branch(&branch.name).is_err()
                || !seen.insert(branch.name.as_str())
                || branch.host.is_empty()
                || branch.host.chars().any(char::is_control)
                || !valid_http_url(&branch.url)
                || branch
                    .cdn_base_url
                    .as_deref()
                    .is_some_and(|cdn| !valid_http_url(cdn))
                || branch.is_default != (branch.name == self.default_branch)
                || !id(branch.release_id)
                || branch.deployed_at.as_deref().is_some_and(|ts| !timestamp(ts))
                || branch.generation > MAX_SAFE_INTEGER
                || !branch.inspection.validate()
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const OP: &str = "00000000-0000-4000-8000-000000000002";
    #[test]
    fn rollback_requires_exact_revision_identity_generation_and_evidence_field() {
        let value = json!({"version":1,"operation_id":OP,"branch":"main","release_id":3,"expected_generation":4,"generation":5,"state":"committed","original_evidence":null});
        let response: Rollback = serde_json::from_value(value.clone()).unwrap();
        response.validate("main", OP).unwrap();
        for field in ["version", "branch", "expected_generation", "original_evidence"] {
            let mut missing = value.clone(); missing.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Rollback>(missing).is_err(), "{field}");
        }
        for (field, bad) in [("version", json!(2)), ("generation", json!(6)), ("branch", json!("live")), ("expected_generation", json!(true))] {
            let mut changed = value.clone(); changed[field] = bad;
            assert!(serde_json::from_value::<Rollback>(changed).map_or(true, |r| r.validate("main", OP).is_err()));
        }
        let mut mixed = value; mixed["target"] = json!("live");
        assert!(serde_json::from_value::<Rollback>(mixed).is_err());
    }
    #[test]
    fn original_upload_history_preserves_equal_ids_without_weakening_scope() {
        let value = json!({"version":1,"operation_id":OP,"upload_id":OP,"website_id":1,"branch":"main","state":"expired","release_id":2,"manifest":null,"outcome":null,"created_at":"2026-11-18T00:00:00Z","updated_at":"2026-11-18T00:00:00Z","original_evidence":{"protocol":"retained_upload","version":1,"destination":"live","manifest_id":null,"release_json_sha256":"a".repeat(64),"request_fingerprint":null}});
        let response: History = serde_json::from_value(value.clone()).unwrap();
        response.validate("site", "main", OP).unwrap();
        assert!(response.validate("site", "preview", OP).is_err());
        assert!(response.validate("site", "main", "00000000-0000-4000-8000-000000000003").is_err());
        let mut unsealed = value;
        unsealed["original_evidence"] = Value::Null;
        assert!(serde_json::from_value::<History>(unsealed).unwrap().validate("site", "main", OP).is_err());
    }
    #[test]
    fn inspection_and_retained_releases_reject_unsupported_or_mixed_envelopes() {
        let value = json!({"version":1,"site":"site","branch":"main","release_id":null,"generation":0,"inspection":{"state":"ready","edge_state":"unverified","edge_release_id":null,"pointer_release_id":null,"recorded_release_id":null,"generation":0,"unresolved_activations":[]},"releases":[{"release_id":1,"created_at":"2026-11-18T00:00:00Z","selected":null,"available":true,"original_evidence":null}]});
        serde_json::from_value::<Releases>(value.clone()).unwrap().validate("site", "main").unwrap();
        let mut old = value.clone(); old["version"] = json!(2);
        assert!(serde_json::from_value::<Releases>(old).unwrap().validate("site", "main").is_err());
        let mut mixed = value.clone(); mixed["inspection"]["target"] = json!("live");
        assert!(serde_json::from_value::<Releases>(mixed).is_err());
        let mut missing = value; missing["releases"][0].as_object_mut().unwrap().remove("original_evidence");
        assert!(serde_json::from_value::<Releases>(missing).is_err());
    }

    #[test]
    fn external_branches_validates_strict_revision_one_envelope() {
        let value = json!({
            "version": 1,
            "site": "expfly",
            "default_branch": "main",
            "branches": [
                {
                    "name": "main",
                    "host": "expfly.com",
                    "url": "https://expfly.com",
                    "cdn_base_url": "https://cdn.r2ware.dev/expfly/prod/assets-rev/",
                    "enabled": true,
                    "is_default": true,
                    "release_id": 44,
                    "deployed_at": "2026-12-09T18:10:00Z",
                    "generation": 2,
                    "inspection": {
                        "state": "ready",
                        "edge_state": "unverified",
                        "edge_release_id": null,
                        "pointer_release_id": 44,
                        "recorded_release_id": 44,
                        "generation": 2,
                        "unresolved_activations": []
                    }
                },
                {
                    "name": "preview",
                    "host": "expfly-preview.r2ware.app",
                    "url": "https://expfly-preview.r2ware.app",
                    "cdn_base_url": null,
                    "enabled": true,
                    "is_default": false,
                    "release_id": null,
                    "deployed_at": null,
                    "generation": 0,
                    "inspection": {
                        "state": "ready",
                        "edge_state": "unverified",
                        "edge_release_id": null,
                        "pointer_release_id": null,
                        "recorded_release_id": null,
                        "generation": 0,
                        "unresolved_activations": []
                    }
                }
            ]
        });
        let parsed: ExternalBranches = serde_json::from_value(value.clone()).unwrap();
        parsed.validate("expfly").unwrap();
        assert!(parsed.validate("other").is_err());

        let mut wrong_version = value.clone();
        wrong_version["version"] = json!(2);
        assert!(serde_json::from_value::<ExternalBranches>(wrong_version).unwrap().validate("expfly").is_err());

        let mut extra_field = value.clone();
        extra_field["extra"] = json!(true);
        assert!(serde_json::from_value::<ExternalBranches>(extra_field).is_err());

        let mut bad_cdn = value.clone();
        bad_cdn["branches"][0]["cdn_base_url"] = json!("https://secret@cdn.example/");
        assert!(serde_json::from_value::<ExternalBranches>(bad_cdn).unwrap().validate("expfly").is_err());

        let mut empty_cdn = value.clone();
        empty_cdn["branches"][0]["cdn_base_url"] = json!("");
        assert!(serde_json::from_value::<ExternalBranches>(empty_cdn).unwrap().validate("expfly").is_err());

        let mut bad_default = value.clone();
        bad_default["branches"][1]["is_default"] = json!(true);
        assert!(serde_json::from_value::<ExternalBranches>(bad_default).unwrap().validate("expfly").is_err());
    }
}
