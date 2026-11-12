//! Observational Dash inspection and explicit same-identity publication recovery.
use crate::{
    endpoint::{self, Endpoint},
    outcomes, PushError,
};
use deploy_core::{
    boundary::{BoundaryManifest, MAX_SAFE_INTEGER},
    publication::{canonical_uuid, Publication, PublicationExpectation},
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
    pub operation_id: &'a str,
    pub target: &'a str,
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
fn selection(client: &Client, endpoint: &Endpoint<'_>, target: &str) -> Result<Value, PushError> {
    validate_site(target).map_err(|e| PushError::new("Dash", e))?;
    endpoint::json(
        endpoint
            .get(client, "sync/releases")
            .query(&[("target", target)]),
    )
}
pub fn releases(url: &str, site: &str, target: &str) -> Result<Value, PushError> {
    let token = crate::credentials::token().map_err(|e| PushError::new("credentials", e))?;
    selection(
        &endpoint::client()?,
        &Endpoint::dash(url, site, &token)?,
        target,
    )
}
fn result(
    client: &Client,
    endpoint: &Endpoint<'_>,
    kind: &str,
    id: &str,
    target: &str,
    outcome: Value,
) -> OperationResult {
    OperationResult {
        kind: kind.into(),
        id: id.into(),
        historical_outcome: outcome,
        current_selection: selection(client, endpoint, target).ok(),
    }
}
fn validate_publication(
    publication: &Publication,
    site: &str,
    target: &str,
    operation_id: &str,
) -> Result<(), PushError> {
    let empty = BoundaryManifest {
        version: 1,
        site: site.into(),
        target: target.into(),
        upload_id: publication.upload_id.clone(),
        files: vec![],
        private_files: vec![],
        assets: vec![],
    };
    let manifest = publication.manifest.as_ref().unwrap_or(&empty);
    if publication.operation_id != operation_id
        || publication.target != target
        || manifest.site != site
        || manifest.target != target
        || manifest.upload_id != publication.upload_id
        || manifest.version != 1
    {
        return Err(PushError::new("Dash", "publication binding mismatch"));
    }
    publication
        .validate(&PublicationExpectation {
            operation_id,
            upload_id: &publication.upload_id,
            website_id: publication.website_id,
            target,
            inventory_id: &publication.inventory_id,
            expected_generation: publication.expected_generation,
            namespace: &publication.handoff.namespace,
            manifest,
        })
        .map_err(|_| PushError::new("Dash", "invalid publication outcome"))
}
fn publication_status(
    client: &Client,
    endpoint: &Endpoint<'_>,
    target: &str,
    id: &str,
) -> Result<Publication, PushError> {
    let publication = endpoint::json(endpoint.get(client, &format!("takeoff/publications/{id}")))?;
    validate_publication(&publication, endpoint.site, target, id)?;
    Ok(publication)
}
fn unknown(endpoint: &Endpoint<'_>, id: &str) -> PushError {
    PushError::new("Dash", format!("unknown publication outcome; operation_id: {id}; inspect: takeoff status --publication {id} {}", endpoint.options))
}
pub fn status(
    url: &str,
    site: &str,
    target: &str,
    id: &str,
    rollback: bool,
) -> Result<OperationResult, PushError> {
    identifier(id)?;
    let token = crate::credentials::token().map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::dash(url, site, &token)?;
    let client = endpoint::client()?;
    let outcome = if rollback {
        endpoint::json(endpoint.get(&client, &format!("sync/rollbacks/{id}")))?
    } else {
        serde_json::to_value(
            publication_status(&client, &endpoint, target, id)
                .map_err(|_| unknown(&endpoint, id))?,
        )
        .expect("publication JSON")
    };
    Ok(result(
        &client,
        &endpoint,
        if rollback { "rollback" } else { "publication" },
        id,
        target,
        outcome,
    ))
}
/// Explicit recovery only; no scan, creation, generation rebase or replacement ID.
pub fn recover(
    url: &str,
    site: &str,
    target: &str,
    id: &str,
    upload_id: &str,
    inventory_id: &str,
) -> Result<OperationResult, PushError> {
    identifier(id)?;
    identifier(upload_id)?;
    validate_digest(inventory_id).map_err(|e| PushError::new("Dash", e))?;
    let token = crate::credentials::token().map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::dash(url, site, &token)?;
    let client = endpoint::client()?;
    // Inspect first so a wrong supplied upload/digest can never trigger recovery.
    let original = publication_status(&client, &endpoint, target, id)?;
    if original.upload_id != upload_id || original.inventory_id != inventory_id {
        return Err(PushError::new("Dash", "recovery identity mismatch"));
    }
    let reply = endpoint::json::<Publication>(
        endpoint
            .post(&client, &format!("takeoff/publications/{id}/recover"))
            .json(&json!({"version":1,"upload_id":upload_id,"inventory_id":inventory_id})),
    );
    let publication = match reply {
        Ok(publication) => publication,
        Err(_) => publication_status(&client, &endpoint, target, id)
            .map_err(|_| unknown(&endpoint, id))?,
    };
    validate_publication(&publication, site, target, id)?;
    if publication.upload_id != upload_id
        || publication.inventory_id != inventory_id
        || publication.expected_generation != original.expected_generation
        || publication.website_id != original.website_id
        || publication
            .manifest
            .as_ref()
            .zip(original.manifest.as_ref())
            .is_some_and(|(a, b)| a != b)
    {
        return Err(unknown(&endpoint, id));
    }
    outcomes::require_success(&publication)?;
    Ok(result(
        &client,
        &endpoint,
        "publication",
        id,
        target,
        serde_json::to_value(publication).expect("publication JSON"),
    ))
}
pub fn rollback(
    url: &str,
    site: &str,
    request: &RollbackRequest<'_>,
) -> Result<OperationResult, PushError> {
    identifier(request.operation_id)?;
    validate_site(request.target).map_err(|e| PushError::new("Dash", e))?;
    if request.release_id == 0
        || request.release_id > MAX_SAFE_INTEGER
        || request.expected_generation >= MAX_SAFE_INTEGER
    {
        return Err(PushError::new("Dash", "invalid release/generation"));
    }
    let token = crate::credentials::token().map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::dash(url, site, &token)?;
    let client = endpoint::client()?;
    eprintln!("operation_id: {}; inspect: takeoff status --operation {} {}; retry: takeoff rollback {} --release {} --expected-generation {} --operation-id {}", request.operation_id, request.operation_id, endpoint.options, endpoint.options, request.release_id, request.expected_generation, request.operation_id);
    let reply = endpoint::json::<Value>(endpoint.post(&client, "sync/rollbacks").json(request));
    let outcome = match reply {
        Ok(value) => value,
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
    if outcome["state"] != "committed"
        || outcome["operation_id"] != request.operation_id
        || outcome["release_id"] != json!(request.release_id)
        || outcome["target"] != request.target
        || outcome["generation"] != json!(request.expected_generation + 1)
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
        request.target,
        outcome,
    ))
}

fn bound_upload(
    client: &Client,
    endpoint: &Endpoint<'_>,
    target: &str,
    id: &str,
) -> Result<crate::upload::View, PushError> {
    let view: crate::upload::View = endpoint::json(endpoint.get(client, &format!("uploads/{id}")))?;
    view.validate(None, None)?;
    if view.upload_id != id
        || view.target != target
        || view.inventory.manifest.site != endpoint.site
    {
        return Err(PushError::new("takeoffd", "upload binding mismatch"));
    }
    Ok(view)
}
/// Read through the daemon; its embedded outcome is still authoritative Dash data.
pub fn upload_status(url: &str, site: &str, target: &str, id: &str) -> Result<Value, PushError> {
    identifier(id)?;
    let token = crate::credentials::token().map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::daemon(url, site, &token)?;
    let client = endpoint::client()?;
    let view = bound_upload(&client, &endpoint, target, id)?;
    Ok(
        json!({"upload_id":view.upload_id,"operation_id":view.operation_id,"state":view.state,"publication":view.publication}),
    )
}
/// Delegate explicit recovery of this immutable upload's original Dash operation.
pub fn recover_upload(
    url: &str,
    site: &str,
    target: &str,
    id: &str,
) -> Result<Publication, PushError> {
    identifier(id)?;
    let token = crate::credentials::token().map_err(|e| PushError::new("credentials", e))?;
    let endpoint = Endpoint::daemon(url, site, &token)?;
    let client = endpoint::client()?;
    let view = bound_upload(&client, &endpoint, target, id)?;
    outcomes::mutate(&client, &endpoint, &view, "/recover")
}
