//! Observational Dash inspection and explicit same-identity publication recovery.
use crate::{
    credentials::CredentialSource,
    endpoint::{self, Endpoint},
    outcomes, PushError,
};
pub use crate::responses::{ExternalBranchSummary, ExternalBranches, Inspection};
use deploy_core::{
    boundary::MAX_SAFE_INTEGER,
    publication::{canonical_uuid, Publication},
    validate_branch, validate_digest,
};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, Deserialize, Debug)]
pub struct OperationResult {
    pub kind: String,
    pub id: String,
    pub historical_outcome: Value,
    pub current_selection: Option<Value>,
}
#[derive(Serialize)]
pub struct RollbackRequest<'a> {
    pub version: u64,
    pub operation_id: &'a str,
    pub branch: &'a str,
    pub release_id: u64,
    pub expected_generation: u64,
}
fn identifier(id: &str) -> Result<(), PushError> {
    if !canonical_uuid(id) {
        return Err(PushError::new(
            "Dash",
            "operation identifier must be a canonical UUID v4",
        ));
    }
    Ok(())
}
fn selection(client: &Client, endpoint: &Endpoint<'_>, branch: &str) -> Result<Value, PushError> {
    validate_branch(branch).map_err(|e| PushError::new("Dash", e))?;
    let response: crate::responses::Releases = endpoint::json(
        endpoint.get(client, "releases").query(&[("branch", branch)]),
    )?;
    response.validate(endpoint.site, branch)?;
    Ok(crate::responses::value(response))
}
pub fn releases(
    url: &str,
    site: &str,
    branch: &str,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<Value, PushError> {
    selection(
        &endpoint::client()?,
        &Endpoint::dash(url, site, &source.token()?)?.context(target, source),
        branch,
    )
}
fn result(
    client: &Client,
    endpoint: &Endpoint<'_>,
    kind: &str,
    id: &str,
    branch: &str,
    outcome: Value,
) -> OperationResult {
    OperationResult {
        kind: kind.into(),
        id: id.into(),
        historical_outcome: outcome,
        current_selection: selection(client, endpoint, branch).ok(),
    }
}
fn validate_publication(
    publication: &Publication,
    site: &str,
    branch: &str,
    operation_id: &str,
) -> Result<(), PushError> {
    publication.validate_read(site, branch, operation_id)
        .map_err(|_| PushError::new("Dash", "invalid publication identity or outcome"))
}
fn publication_status(
    client: &Client,
    endpoint: &Endpoint<'_>,
    branch: &str,
    id: &str,
) -> Result<Publication, PushError> {
    let publication = endpoint::json(endpoint.get(client, &format!("publications/{id}")))?;
    validate_publication(&publication, endpoint.site, branch, id)?;
    Ok(publication)
}
fn unknown(endpoint: &Endpoint<'_>, branch: &str, id: &str) -> PushError {
    PushError::new("Dash", format!("unknown publication outcome; operation_id: {id}; inspect: {} status --publication {id} {} --branch {}; explicit recover requires the original upload and manifest IDs", endpoint::executable(), endpoint.options, endpoint::shell_quote(branch)))
}
pub fn status(
    url: &str,
    site: &str,
    branch: &str,
    id: &str,
    rollback: bool,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<OperationResult, PushError> {
    identifier(id)?;
    let endpoint = Endpoint::dash(url, site, &source.token()?)?.context(target, source);
    let client = endpoint::client()?;
    let outcome = if rollback {
        let response: crate::responses::Rollback = endpoint::json(endpoint.get(&client, &format!("rollbacks/{id}")))?;
        response.validate(branch, id)?;
        crate::responses::value(response)
    } else {
        serde_json::to_value(
            publication_status(&client, &endpoint, branch, id)?,
        )
        .expect("publication JSON")
    };
    Ok(result(
        &client,
        &endpoint,
        if rollback { "rollback" } else { "publication" },
        id,
        branch,
        outcome,
    ))
}

pub struct RecoveryRequest<'a> {
    pub branch: &'a str,
    pub operation_id: &'a str,
    pub upload_id: &'a str,
    pub manifest_id: &'a str,
}

/// Explicit recovery only; no scan, creation, generation rebase or replacement ID.
pub fn recover(
    url: &str,
    site: &str,
    request: &RecoveryRequest<'_>,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<OperationResult, PushError> {
    let RecoveryRequest {
        branch,
        operation_id: id,
        upload_id,
        manifest_id,
    } = *request;
    identifier(id)?;
    identifier(upload_id)?;
    validate_digest(manifest_id).map_err(|e| PushError::new("Dash", e))?;
    let endpoint = Endpoint::dash(url, site, &source.token()?)?.context(target, source);
    let client = endpoint::client()?;
    // Inspect first so a wrong supplied build/digest can never trigger recovery.
    let original = publication_status(&client, &endpoint, branch, id)?;
    if original.original_evidence.is_some() { return Err(PushError::new("Dash", "historical_operation: historical publications are observational only")); }
    if original.upload_id != upload_id || original.manifest_id.as_deref() != Some(manifest_id) {
        return Err(PushError::new("Dash", "recovery identity mismatch"));
    }
    let reply = endpoint::json::<Publication>(
        endpoint
            .post(&client, &format!("publications/{id}/recover"))
            .json(&json!({"version":1,"upload_id":upload_id,"manifest_id":manifest_id})),
    );
    let publication = match reply {
        Ok(publication) => publication,
        Err(error) if !error.uncertain_transport() => return Err(error),
        Err(_) => publication_status(&client, &endpoint, branch, id)
            .map_err(|error| if error.uncertain_transport() { unknown(&endpoint, branch, id) } else { error })?,
    };
    validate_publication(&publication, site, branch, id)?;
    if publication.upload_id != upload_id
        || publication.manifest_id.as_deref() != Some(manifest_id)
        || publication.expected_generation != original.expected_generation
        || publication.website_id != original.website_id
        || serde_json::to_value(&publication.manifest).ok() != serde_json::to_value(&original.manifest).ok()
    {
        return Err(unknown(&endpoint, branch, id));
    }
    outcomes::require_success(&publication)?;
    Ok(result(
        &client,
        &endpoint,
        "publication",
        id,
        branch,
        serde_json::to_value(publication).expect("publication JSON"),
    ))
}
pub fn rollback(
    url: &str,
    site: &str,
    request: &RollbackRequest<'_>,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<OperationResult, PushError> {
    identifier(request.operation_id)?;
    validate_branch(request.branch).map_err(|e| PushError::new("Dash", e))?;
    if request.version != 1 || request.release_id == 0
        || request.release_id > MAX_SAFE_INTEGER
        || request.expected_generation >= MAX_SAFE_INTEGER
    {
        return Err(PushError::new("Dash", "invalid release/generation"));
    }
    let endpoint = Endpoint::dash(url, site, &source.token()?)?.context(target, source);
    let client = endpoint::client()?;
    let executable = endpoint::executable();
    let branch = endpoint::shell_quote(request.branch);
    eprintln!("operation_id: {}; inspect: {executable} status --operation {} {} --branch {branch}; retry: {executable} rollback {} --branch {branch} --release {} --expected-generation {} --operation-id {}", request.operation_id, request.operation_id, endpoint.options, endpoint.options, request.release_id, request.expected_generation, request.operation_id);
    let reply = endpoint::json::<crate::responses::Rollback>(endpoint.post(&client, "rollbacks").json(request));
    let outcome = match reply {
        Ok(value) => value,
        Err(error) if !error.uncertain_transport() => return Err(error),
        Err(_) => endpoint::json(
            endpoint.get(&client, &format!("rollbacks/{}", request.operation_id)),
        )
        .map_err(|_| {
            PushError::new(
                "Dash",
                format!(
                    "unknown rollback outcome; operation_id: {}",
                    request.operation_id
                ),
            )
        })?,
    };
    outcome.validate(request.branch, request.operation_id)?;

    if outcome.state != "committed"
        || outcome.operation_id != request.operation_id
        || outcome.release_id != request.release_id
        || outcome.branch != request.branch
        || outcome.generation != Some(request.expected_generation + 1)
        || outcome.expected_generation != request.expected_generation
        || outcome.original_evidence.is_some()
    {
        return Err(PushError::new(
            "Dash",
            format!(
                "rollback unresolved; operation_id: {}",
                request.operation_id
            ),
        ));
    }
    Ok(result(
        &client,
        &endpoint,
        "rollback",
        request.operation_id,
        request.branch,
        crate::responses::value(outcome),
    ))
}

pub(crate) fn bound_upload(
    client: &Client,
    endpoint: &Endpoint<'_>,
    branch: &str,
    id: &str,
) -> Result<crate::upload::View, PushError> {
    identifier(id)?;
    validate_branch(branch).map_err(|e| PushError::new("takeoffd", e))?;
    let view: crate::upload::View = endpoint::json(endpoint.get(client, &format!("uploads/{id}")))
        .map_err(|e| outcomes::with_upload(e, id, None))?;
    view.validate(None, None)
        .map_err(|e| outcomes::with_upload(e, id, Some(&view)))?;
    if view.upload_id != id
        || view.branch != branch
        || view.inventory.manifest.site != endpoint.site
    {
        return Err(outcomes::with_upload(
            PushError::new("takeoffd", "upload binding mismatch"),
            id,
            Some(&view),
        ));
    }
    Ok(view)
}
/// Read through the daemon; its embedded outcome is still authoritative Dash data.
pub fn upload_status(
    url: &str,
    site: &str,
    branch: &str,
    id: &str,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<Value, PushError> {
    identifier(id)?;
    let endpoint = Endpoint::daemon(url, site, &source.token()?)?.context(target, source);
    let client = endpoint::client()?;
    let view = bound_upload(&client, &endpoint, branch, id)?;
    Ok(
        json!({"upload_id":view.upload_id,"operation_id":view.operation_id,"state":view.state,"publication":view.publication}),
    )
}
/// Delegate explicit recovery of this immutable upload's original Dash operation.
pub fn recover_upload(
    url: &str,
    site: &str,
    branch: &str,
    id: &str,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<Publication, PushError> {
    identifier(id)?;
    let endpoint = Endpoint::daemon(url, site, &source.token()?)?.context(target, source);
    let client = endpoint::client()?;
    let view = bound_upload(&client, &endpoint, branch, id)?;
    outcomes::mutate(&client, &endpoint, &view, "/recover")
}

/// Observe immutable publication history without recovery, rehashing or replacement IDs.
pub fn history(url: &str, site: &str, branch: &str, id: &str, source: &CredentialSource, target: Option<&str>) -> Result<Value, PushError> {
    identifier(id)?;
    let endpoint = Endpoint::dash(url, site, &source.token()?)?.context(target, source);
    let response: crate::responses::History = endpoint::json(endpoint.get(&endpoint::client()?, &format!("publication-history/{id}")))?;
    response.validate(site, branch, id)?;
    Ok(crate::responses::value(response))
}

fn dash_session<'a>(
    url: &str,
    site: &'a str,
    token: &str,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<(Client, Endpoint<'a>), PushError> {
    let endpoint = Endpoint::dash(url, site, token)?.context(target, source);
    Ok((endpoint::client()?, endpoint))
}

pub(crate) fn list_branches(
    client: &Client,
    endpoint: &Endpoint<'_>,
) -> Result<ExternalBranches, PushError> {
    branch_snapshot(endpoint.get(client, "external/branches"), endpoint.site)
}

pub(crate) fn branch_snapshot(
    request: reqwest::blocking::RequestBuilder,
    site: &str,
) -> Result<ExternalBranches, PushError> {
    let reply = endpoint::send(request)?;
    if reply.status() != reqwest::StatusCode::OK {
        return Err(endpoint::response_error(reply));
    }
    let response: ExternalBranches = endpoint::parse_json_reply(reply, None)?.value;
    response.validate(site)?;
    Ok(response)
}

/// Inspect all Dash external branches for `site` in read-only mode.
pub fn branches(
    url: &str,
    site: &str,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<ExternalBranches, PushError> {
    let (client, endpoint) = dash_session(url, site, &source.token()?, source, target)?;
    list_branches(&client, &endpoint)
}

/// Return the authorized `cdn_base_url` for an enabled branch in `branches`.
pub fn branch_cdn_url(branches: &ExternalBranches, branch: &str) -> Result<String, PushError> {
    validate_branch(branch).map_err(|e| PushError::new("Dash", e))?;
    let entry = branches
        .branches
        .iter()
        .find(|entry| entry.name == branch)
        .ok_or_else(|| {
            PushError::new(
                "Dash",
                format!("branch {branch:?} is not configured for site {:?}", branches.site),
            )
        })?;
    if !entry.enabled {
        return Err(PushError::new(
            "Dash",
            format!("branch {branch:?} is disabled"),
        ));
    }
    entry
        .cdn_base_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            PushError::new(
                "Dash",
                format!("branch {branch:?} does not have a configured cdn_base_url"),
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalPreviewStatus {
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteEnvironmentStatus {
    pub branch: String,
    pub url: String,
    pub deployed: bool,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployed_at: Option<String>,
}

impl RemoteEnvironmentStatus {
    fn from_branch(branch: &ExternalBranchSummary) -> Self {
        Self {
            branch: branch.name.clone(),
            url: branch.url.clone(),
            deployed: branch.release_id.is_some(),
            state: branch.inspection.state().to_owned(),
            deployed_at: branch.deployed_at.clone(),
        }
    }
}

/// Evidence for a single transfer, independent of the current branch selections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadOutcome {
    pub upload_id: String,
    pub branch: String,
    #[serde(deserialize_with = "crate::responses::nullable")]
    pub operation_id: Option<String>,
    pub state: String,
    pub result: String,
}

impl UploadOutcome {
    fn from_reply(mut fields: serde_json::Map<String, Value>, id: &str) -> Result<Self, PushError> {
        let invalid = || PushError::new("Dash", "invalid upload outcome");
        if fields.remove("version") != Some(json!(1)) {
            return Err(invalid());
        }
        let outcome: Self = serde_json::from_value(Value::Object(fields)).map_err(|_| invalid())?;
        if outcome.upload_id != id || validate_branch(&outcome.branch).is_err() {
            return Err(invalid());
        }
        match &outcome.operation_id {
            Some(op) if op == id || !canonical_uuid(op) => return Err(invalid()),
            None if outcome.state != "unknown" => return Err(invalid()),
            _ => {}
        }
        match (outcome.state.as_str(), outcome.result.as_str()) {
            ("committed", "succeeded")
            | ("conflicted" | "rejected", "failed")
            | ("prepared" | "admitted" | "activating", "pending" | "unknown" | "failed")
            | ("unknown", "unknown") => Ok(outcome),
            _ => Err(invalid()),
        }
    }
}

fn publication_outcome(
    client: &Client,
    endpoint: &Endpoint<'_>,
    id: &str,
) -> Result<UploadOutcome, PushError> {
    let reply = endpoint::send(endpoint.get(client, &format!("publication-outcomes/{id}")))?;
    if reply.status() != reqwest::StatusCode::OK {
        return Err(PushError::new(
            "Dash",
            format!("HTTP {}", reply.status().as_u16()),
        ));
    }
    UploadOutcome::from_reply(endpoint::parse_json_reply(reply, None)?.value, id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_preview: Option<LocalPreviewStatus>,
    pub shared_preview: Option<RemoteEnvironmentStatus>,
    pub live_website: Option<RemoteEnvironmentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<UploadOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteStatusReport {
    pub status: SiteStatus,
    pub warning: Option<String>,
}

/// Parse a local preview status JSON object (e.g. from `jigyll status --json`),
/// requiring `running: bool` and optional `url: string` while ignoring additive fields.
pub fn parse_local_preview(raw: &str) -> Result<LocalPreviewStatus, PushError> {
    let mut parsed: LocalPreviewStatus = serde_json::from_str(raw)
        .map_err(|_| PushError::new("local-preview", "expected a JSON object with boolean \"running\" and optional string \"url\""))?;
    if let Some(url) = &parsed.url {
        if url.is_empty() {
            parsed.url = None;
        } else if url.chars().any(char::is_control) {
            return Err(PushError::new("local-preview", "local preview URL contains control characters"));
        }
    }
    Ok(parsed)
}

/// Select `shared_preview` and `live_website` from Dash's `external/branches` snapshot.
pub fn select_remote_status(
    branches: &ExternalBranches,
    current_branch: Option<&str>,
) -> (Option<RemoteEnvironmentStatus>, Option<RemoteEnvironmentStatus>) {
    let live_website = branches
        .branches
        .iter()
        .find(|branch| branch.is_default)
        .map(RemoteEnvironmentStatus::from_branch);
    let shared_preview = current_branch
        .and_then(|current| {
            branches
                .branches
                .iter()
                .find(|branch| !branch.is_default && branch.enabled && branch.name == current)
        })
        .or_else(|| {
            branches
                .branches
                .iter()
                .find(|branch| !branch.is_default && branch.enabled && branch.name == "preview")
        })
        .or_else(|| {
            branches
                .branches
                .iter()
                .find(|branch| !branch.is_default && branch.enabled)
        })
        .map(RemoteEnvironmentStatus::from_branch);
    (shared_preview, live_website)
}

/// Keep local status when credentials are absent or Dash is unreachable.
/// An invalid credential setting is a configuration error.
pub fn site_status(
    url: &str,
    site: &str,
    current_branch: Option<&str>,
    source: &CredentialSource,
    target: Option<&str>,
    local_preview: Option<LocalPreviewStatus>,
    upload_id: Option<&str>,
) -> Result<SiteStatusReport, PushError> {
    if upload_id.is_some_and(|id| !canonical_uuid(id)) {
        return Err(PushError::new(
            "Dash",
            "upload identifier must be a canonical UUID v4",
        ));
    }
    let mut status = SiteStatus {
        local_preview,
        shared_preview: None,
        live_website: None,
        outcome: None,
    };
    let connection = source
        .optional_token()?
        .ok_or_else(|| "not authenticated".to_owned())
        .and_then(|token| {
            dash_session(url, site, &token, source, target).map_err(|e| e.to_string())
        });
    let (client, endpoint) = match connection {
        Ok(session) => session,
        Err(reason) => {
            return Ok(SiteStatusReport {
                status,
                warning: Some(format!("remote status unavailable: {reason}")),
            });
        }
    };

    // One failed read must not hide evidence returned by the other.
    let mut warnings = Vec::new();
    match list_branches(&client, &endpoint) {
        Ok(branches) => {
            (status.shared_preview, status.live_website) =
                select_remote_status(&branches, current_branch);
        }
        Err(error) => warnings.push(format!("remote status unavailable: {error}")),
    }
    if let Some(id) = upload_id {
        match publication_outcome(&client, &endpoint, id) {
            Ok(outcome) => status.outcome = Some(outcome),
            Err(error) => warnings.push(format!("upload outcome unknown for {id}: {error}")),
        }
    }
    Ok(SiteStatusReport {
        status,
        warning: (!warnings.is_empty()).then(|| warnings.join(". ")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_branches() -> ExternalBranches {
        serde_json::from_value(json!({
            "version": 1,
            "site": "expfly",
            "default_branch": "main",
            "branches": [
                {
                    "name": "disabled-preview",
                    "host": "expfly-disabled.r2ware.app",
                    "url": "https://expfly-disabled.r2ware.app",
                    "cdn_base_url": "https://cdn.r2ware.dev/expfly/disabled/assets-rev/",
                    "enabled": false,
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
                },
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
                    "cdn_base_url": "https://cdn.r2ware.dev/expfly/preview/assets-rev/",
                    "enabled": true,
                    "is_default": false,
                    "release_id": 45,
                    "deployed_at": "2026-12-10T15:30:00Z",
                    "generation": 3,
                    "inspection": {
                        "state": "ready",
                        "edge_state": "unverified",
                        "edge_release_id": null,
                        "pointer_release_id": 45,
                        "recorded_release_id": 45,
                        "generation": 3,
                        "unresolved_activations": []
                    }
                },
                {
                    "name": "staging",
                    "host": "expfly-staging.r2ware.app",
                    "url": "https://expfly-staging.r2ware.app",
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
        }))
        .unwrap()
    }

    #[test]
    fn branch_cdn_url_selects_enabled_branch_and_rejects_missing_or_disabled() {
        let branches = sample_branches();
        assert_eq!(
            branch_cdn_url(&branches, "main").unwrap(),
            "https://cdn.r2ware.dev/expfly/prod/assets-rev/"
        );
        assert_eq!(
            branch_cdn_url(&branches, "preview").unwrap(),
            "https://cdn.r2ware.dev/expfly/preview/assets-rev/"
        );
        assert!(branch_cdn_url(&branches, "disabled-preview").is_err());
        assert!(branch_cdn_url(&branches, "staging").is_err());
        assert!(branch_cdn_url(&branches, "unknown").is_err());
    }

    #[test]
    fn select_remote_status_follows_branch_priority_and_maps_fields() {
        let branches = sample_branches();

        // Current branch is non-default enabled branch `staging`
        let (shared, live) = select_remote_status(&branches, Some("staging"));
        assert_eq!(
            live.unwrap(),
            RemoteEnvironmentStatus {
                branch: "main".into(),
                url: "https://expfly.com".into(),
                deployed: true,
                state: "ready".into(),
                deployed_at: Some("2026-12-09T18:10:00Z".into()),
            }
        );
        assert_eq!(
            shared.unwrap(),
            RemoteEnvironmentStatus {
                branch: "staging".into(),
                url: "https://expfly-staging.r2ware.app".into(),
                deployed: false,
                state: "ready".into(),
                deployed_at: None,
            }
        );

        for current in [None, Some("main"), Some("disabled-preview"), Some("unknown")] {
            let (shared, _) = select_remote_status(&branches, current);
            assert_eq!(shared.unwrap().branch, "preview");
        }

        // Without `preview` branch -> falls back to first enabled non-default branch (`staging`, skipping disabled)
        let mut without_preview = branches;
        without_preview.branches.retain(|b| b.name != "preview");
        let (shared, _) = select_remote_status(&without_preview, Some("main"));
        assert_eq!(shared.unwrap().branch, "staging");
    }

    #[test]
    fn only_site_status_allows_an_unset_selected_key() {
        let name = format!("TAKEOFF_TEST_{}", uuid::Uuid::new_v4().simple());
        let source = CredentialSource::Environment(name.clone());
        let local = LocalPreviewStatus {
            running: false,
            url: None,
        };
        let report =
            site_status("", "site", None, &source, None, Some(local.clone()), None).unwrap();
        assert_eq!(report.status.local_preview, Some(local));
        assert!(report.status.shared_preview.is_none());
        assert!(report.status.live_website.is_none());
        assert!(report.warning.unwrap().contains("not authenticated"));
        assert!(source.token().unwrap_err().to_string().contains(&name));
        assert!(site_status("", "site", None, &source, None, None, Some("invalid")).is_err());

        let invalid = CredentialSource::Environment("invalid name".into());
        assert!(site_status("", "site", None, &invalid, None, None, None).is_err());
    }

    #[test]
    fn parse_local_preview_ignores_additive_fields_and_rejects_invalid_json() {
        let parsed = parse_local_preview(
            r#"{"url":"http://127.0.0.1:4000/","running":true,"log":"/tmp/x.log"}"#,
        )
        .unwrap();
        assert_eq!(
            parsed,
            LocalPreviewStatus {
                running: true,
                url: Some("http://127.0.0.1:4000/".into()),
            }
        );
        let stopped = parse_local_preview(r#"{"running":false}"#).unwrap();
        assert_eq!(
            stopped,
            LocalPreviewStatus {
                running: false,
                url: None,
            }
        );
        for bad in ["", "[]", "{}", r#"{"running":"yes"}"#, r#"{"running":true,"url":123}"#] {
            assert!(parse_local_preview(bad).is_err(), "{bad}");
        }
    }
}
