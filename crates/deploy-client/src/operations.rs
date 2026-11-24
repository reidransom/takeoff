//! Observational Dash inspection and explicit same-identity publication recovery.
use crate::{
    endpoint::{self, Endpoint},
    outcomes, PushError,
};
use deploy_core::{
    boundary::MAX_SAFE_INTEGER,
    publication::{canonical_uuid, Publication},
    validate_digest, validate_site,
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
    validate_site(branch).map_err(|e| PushError::new("Dash", e))?;
    let response: crate::responses::Releases = endpoint::json(
        endpoint.get(client, "sync/releases").query(&[("branch", branch)]),
    )?;
    response.validate(endpoint.site, branch)?;
    Ok(crate::responses::value(response))
}
pub fn releases(
    url: &str,
    site: &str,
    branch: &str,
    api_key_env: Option<&str>,
    target: Option<&str>,
) -> Result<Value, PushError> {
    let token =
        crate::credentials::token(api_key_env).map_err(|e| PushError::new("credentials", e))?;
    selection(
        &endpoint::client()?,
        &Endpoint::dash(url, site, &token)?.context(target, api_key_env),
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
    PushError::new("Dash", format!("unknown publication outcome; operation_id: {id}; inspect: {} status --publication {id} {} --branch {}; explicit recover requires the original deploy and manifest IDs", endpoint::executable(), endpoint.options, endpoint::shell_quote(branch)))
}
pub fn status(
    url: &str,
    site: &str,
    branch: &str,
    id: &str,
    rollback: bool,
    api_key_env: Option<&str>,
    target: Option<&str>,
) -> Result<OperationResult, PushError> {
    identifier(id)?;
    let token =
        crate::credentials::token(api_key_env).map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::dash(url, site, &token)?.context(target, api_key_env);
    let client = endpoint::client()?;
    let outcome = if rollback {
        let response: crate::responses::Rollback = endpoint::json(endpoint.get(&client, &format!("sync/rollbacks/{id}")))?;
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
    pub deploy_id: &'a str,
    pub manifest_id: &'a str,
}

/// Explicit recovery only; no scan, creation, generation rebase or replacement ID.
pub fn recover(
    url: &str,
    site: &str,
    request: &RecoveryRequest<'_>,
    api_key_env: Option<&str>,
    target: Option<&str>,
) -> Result<OperationResult, PushError> {
    let RecoveryRequest {
        branch,
        operation_id: id,
        deploy_id,
        manifest_id,
    } = *request;
    identifier(id)?;
    identifier(deploy_id)?;
    validate_digest(manifest_id).map_err(|e| PushError::new("Dash", e))?;
    let token =
        crate::credentials::token(api_key_env).map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::dash(url, site, &token)?.context(target, api_key_env);
    let client = endpoint::client()?;
    // Inspect first so a wrong supplied build/digest can never trigger recovery.
    let original = publication_status(&client, &endpoint, branch, id)?;
    if original.original_evidence.is_some() { return Err(PushError::new("Dash", "historical_operation: historical publications are observational only")); }
    if original.deploy_id != deploy_id || original.manifest_id.as_deref() != Some(manifest_id) {
        return Err(PushError::new("Dash", "recovery identity mismatch"));
    }
    let reply = endpoint::json::<Publication>(
        endpoint
            .post(&client, &format!("publications/{id}/recover"))
            .json(&json!({"version":1,"deploy_id":deploy_id,"manifest_id":manifest_id})),
    );
    let publication = match reply {
        Ok(publication) => publication,
        Err(error) if !error.uncertain_transport() => return Err(error),
        Err(_) => publication_status(&client, &endpoint, branch, id)
            .map_err(|error| if error.uncertain_transport() { unknown(&endpoint, branch, id) } else { error })?,
    };
    validate_publication(&publication, site, branch, id)?;
    if publication.deploy_id != deploy_id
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
    api_key_env: Option<&str>,
    target: Option<&str>,
) -> Result<OperationResult, PushError> {
    identifier(request.operation_id)?;
    validate_site(request.branch).map_err(|e| PushError::new("Dash", e))?;
    if request.version != 1 || request.release_id == 0
        || request.release_id > MAX_SAFE_INTEGER
        || request.expected_generation >= MAX_SAFE_INTEGER
    {
        return Err(PushError::new("Dash", "invalid release/generation"));
    }
    let token =
        crate::credentials::token(api_key_env).map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::dash(url, site, &token)?.context(target, api_key_env);
    let client = endpoint::client()?;
    let executable = endpoint::executable();
    let branch = endpoint::shell_quote(request.branch);
    eprintln!("operation_id: {}; inspect: {executable} status --operation {} {} --branch {branch}; retry: {executable} rollback {} --branch {branch} --release {} --expected-generation {} --operation-id {}", request.operation_id, request.operation_id, endpoint.options, endpoint.options, request.release_id, request.expected_generation, request.operation_id);
    let reply = endpoint::json::<crate::responses::Rollback>(endpoint.post(&client, "sync/rollbacks").json(request));
    let outcome = match reply {
        Ok(value) => value,
        Err(error) if !error.uncertain_transport() => return Err(error),
        Err(_) => endpoint::json(
            endpoint.get(&client, &format!("sync/rollbacks/{}", request.operation_id)),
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

fn bound_upload(
    client: &Client,
    endpoint: &Endpoint<'_>,
    branch: &str,
    id: &str,
) -> Result<crate::upload::View, PushError> {
    let view: crate::upload::View = endpoint::json(endpoint.get(client, &format!("uploads/{id}")))?;
    view.validate(None, None)?;
    if view.upload_id != id
        || view.branch != branch
        || view.inventory.manifest.site != endpoint.site
    {
        return Err(PushError::new("takeoffd", "upload binding mismatch"));
    }
    Ok(view)
}
/// Read through the daemon; its embedded outcome is still authoritative Dash data.
pub fn upload_status(
    url: &str,
    site: &str,
    branch: &str,
    id: &str,
    api_key_env: Option<&str>,
    target: Option<&str>,
) -> Result<Value, PushError> {
    identifier(id)?;
    let token =
        crate::credentials::token(api_key_env).map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::daemon(url, site, &token)?.context(target, api_key_env);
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
    api_key_env: Option<&str>,
    target: Option<&str>,
) -> Result<Publication, PushError> {
    identifier(id)?;
    let token =
        crate::credentials::token(api_key_env).map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::daemon(url, site, &token)?.context(target, api_key_env);
    let client = endpoint::client()?;
    let view = bound_upload(&client, &endpoint, branch, id)?;
    outcomes::mutate(&client, &endpoint, &view, "/recover")
}

/// Observe immutable publication history without recovery, rehashing or replacement IDs.
pub fn history(url: &str, site: &str, branch: &str, id: &str, api_key_env: Option<&str>, target: Option<&str>) -> Result<Value, PushError> {
    identifier(id)?;
    let token = crate::credentials::token(api_key_env).map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::dash(url, site, &token)?.context(target, api_key_env);
    let response: crate::responses::History = endpoint::json(endpoint.get(&endpoint::client()?, &format!("publication-history/{id}")))?;
    response.validate(site, branch, id)?;
    Ok(crate::responses::value(response))
}
