//! Authenticated inspection and bounded, same-identity publication recovery.
use crate::{production::Endpoint, PushError};
use deploy_core::validate_site;
use reqwest::{blocking::Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Serialize, Deserialize, Debug)]
pub struct OperationResult {
    pub kind: String,
    pub id: String,
    /// A recorded operation result, not an assertion about the current selection.
    pub historical_outcome: Value,
    /// A separate snapshot; null means current selection could not be established.
    pub current_selection: Option<Value>,
}

#[derive(Serialize)]
pub struct RollbackRequest<'a> {
    pub operation_id: &'a str,
    pub target: &'a str,
    pub release_id: u64,
    pub expected_generation: u64,
}

fn client() -> Result<Client, PushError> {
    Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| PushError::new("Dash", "cannot construct HTTP client"))
}
fn endpoint<'a>(url: &str, site: &str, token: Option<&'a str>) -> Result<Endpoint<'a>, PushError> {
    validate_site(site).map_err(|_| PushError::new("Dash", "invalid site"))?;
    let endpoint = Endpoint::new(url, site, token).map_err(|e| PushError::new("Dash", e))?;
    if !endpoint.production() {
        return Err(PushError::new(
            "Dash",
            "inspection and recovery require Dash, not /v0",
        ));
    }
    Ok(endpoint)
}
fn identifier(id: &str) -> Result<(), PushError> {
    uuid::Uuid::parse_str(id)
        .map(|_| ())
        .map_err(|_| PushError::new("Dash", "operation/deployment identifier must be a UUID"))
}

struct Failure {
    status: Option<reqwest::StatusCode>,
    code: String,
}
impl Failure {
    fn terminal(&self) -> bool {
        self.status.is_some_and(|status| status.is_client_error())
    }
    fn error(&self) -> PushError {
        PushError::new(
            "Dash",
            format!("request rejected/unavailable: {}", self.code),
        )
    }
}
fn response(request: reqwest::blocking::RequestBuilder) -> Result<Value, Failure> {
    let failed = || Failure {
        status: None,
        code: "transport_or_invalid_response".into(),
    };
    let response = request.send().map_err(|_| failed())?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        // Never echo response text, URLs, credentials or capabilities into diagnostics.
        let body = response.json::<Value>().unwrap_or(Value::Null);
        let code = body
            .pointer("/error/code")
            .and_then(Value::as_str)
            .filter(|s| s.len() <= 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        return Err(Failure {
            status: Some(status),
            code,
        });
    }
    response.json().map_err(|_| failed())
}
fn selection(client: &Client, endpoint: &Endpoint<'_>, target: &str) -> Result<Value, Failure> {
    response(
        endpoint
            .get(client, &endpoint.route("releases"))
            .query(&[("target", target)]),
    )
}

pub fn releases(url: &str, site: &str, target: &str) -> Result<Value, PushError> {
    validate_site(target).map_err(|_| PushError::new("Dash", "invalid target"))?;
    let token = crate::credentials::token(url).map_err(|e| PushError::new("Dash", e))?;
    let endpoint = endpoint(url, site, token.as_deref())?;
    selection(&client()?, &endpoint, target).map_err(|e| e.error())
}
fn result(
    client: &Client,
    endpoint: &Endpoint<'_>,
    kind: &str,
    id: &str,
    target: &str,
    outcome: Value,
) -> OperationResult {
    let current_selection = selection(client, endpoint, target_of(&outcome, target)).ok();
    OperationResult {
        kind: kind.into(),
        id: id.into(),
        historical_outcome: outcome,
        current_selection,
    }
}
fn status_route(kind: &str, id: &str) -> String {
    format!(
        "{}/{id}",
        if kind == "deployment" {
            "deployments"
        } else {
            "rollbacks"
        }
    )
}
fn hint(endpoint: &Endpoint<'_>, kind: &str, id: &str) -> String {
    format!(
        "takeoff status --{kind} {id} {}",
        endpoint.command_options()
    )
}
fn unknown(endpoint: &Endpoint<'_>, kind: &str, id: &str, failure: &str) -> PushError {
    PushError::new(
        "Dash",
        format!(
            "unknown/unresolved {kind} outcome ({failure}); identifier {id}; inspect: {}",
            hint(endpoint, kind, id)
        ),
    )
}
fn target_of<'a>(outcome: &'a Value, fallback: &'a str) -> &'a str {
    outcome
        .get("target")
        .or_else(|| outcome.pointer("/manifest/target"))
        .and_then(Value::as_str)
        .unwrap_or(fallback)
}

pub fn status(
    url: &str,
    site: &str,
    target: &str,
    id: &str,
    rollback: bool,
) -> Result<OperationResult, PushError> {
    identifier(id)?;
    let token = crate::credentials::token(url).map_err(|e| PushError::new("Dash", e))?;
    let endpoint = endpoint(url, site, token.as_deref())?;
    let client = client()?;
    let kind = if rollback { "operation" } else { "deployment" };
    let outcome = response(endpoint.get(&client, &endpoint.route(&status_route(kind, id))))
        .map_err(|e| {
            if e.status.is_some_and(|s| matches!(s.as_u16(), 409 | 410)) {
                e.error()
            } else {
                unknown(&endpoint, kind, id, &e.code)
            }
        })?;
    Ok(result(&client, &endpoint, kind, id, target, outcome))
}

// Two mutation attempts at most, each followed by one authoritative status query.
// Only a proven retryable persisted state (or rollback not yet created) permits replay.
fn mutate(
    client: &Client,
    endpoint: &Endpoint<'_>,
    kind: &str,
    id: &str,
    body: Option<&RollbackRequest<'_>>,
) -> Result<Value, PushError> {
    let route = status_route(kind, id);
    let mutation = if kind == "deployment" {
        format!("{route}/commit")
    } else {
        "rollbacks".into()
    };
    eprintln!(
        "{kind} identifier: {id}; inspect: {}",
        hint(endpoint, kind, id)
    );
    for attempt in 0..2 {
        let request = endpoint
            .post(client, &endpoint.route(&mutation))
            .timeout(Duration::from_secs(30));
        let request = if let Some(body) = body {
            request.json(body)
        } else {
            request
        };
        match response(request) {
            Ok(value) if value["state"] == "committed" => return Ok(value),
            Ok(_) => {
                return Err(unknown(
                    endpoint,
                    kind,
                    id,
                    "response did not establish completion",
                ))
            }
            Err(e)
                if e.terminal()
                    && (attempt == 0
                        || e.status.is_some_and(|s| matches!(s.as_u16(), 409 | 410))) =>
            {
                return Err(e.error())
            }
            Err(e) if e.terminal() => return Err(unknown(endpoint, kind, id, &e.code)),
            _ => {}
        }
        match response(
            endpoint
                .get(client, &endpoint.route(&route))
                .timeout(Duration::from_secs(30)),
        ) {
            Ok(value) if value["state"] == "committed" => return Ok(value),
            Ok(value)
                if attempt == 0
                    && matches!(
                        value["state"].as_str(),
                        Some("planned" | "admitted" | "prepared")
                    ) =>
            {
                continue
            }
            Err(e)
                if attempt == 0
                    && kind == "operation"
                    && e.status == Some(reqwest::StatusCode::NOT_FOUND) =>
            {
                continue
            }
            Err(e) if e.status.is_some_and(|s| matches!(s.as_u16(), 409 | 410)) => {
                return Err(e.error())
            }
            Err(e) => return Err(unknown(endpoint, kind, id, &e.code)),
            _ => {
                return Err(unknown(
                    endpoint,
                    kind,
                    id,
                    "status did not establish completion",
                ))
            }
        }
    }
    unreachable!("bounded recovery returns on its final status")
}

pub(super) fn commit(
    client: &Client,
    endpoint: &Endpoint<'_>,
    id: &str,
) -> Result<Value, PushError> {
    validate_site(id).map_err(|_| PushError::new("Dash", "invalid deployment identifier"))?;
    mutate(client, endpoint, "deployment", id, None)
}
pub fn retry_commit(
    url: &str,
    site: &str,
    target: &str,
    id: &str,
) -> Result<OperationResult, PushError> {
    identifier(id)?;
    let token = crate::credentials::token(url).map_err(|e| PushError::new("Dash", e))?;
    let endpoint = endpoint(url, site, token.as_deref())?;
    let client = client()?;
    let outcome = commit(&client, &endpoint, id)?;
    if outcome["release_id"].as_u64().is_none_or(|id| id == 0) || !outcome["manifest"].is_object() {
        return Err(unknown(
            &endpoint,
            "deployment",
            id,
            "invalid committed result",
        ));
    }
    Ok(result(
        &client,
        &endpoint,
        "deployment",
        id,
        target,
        outcome,
    ))
}
pub fn rollback(
    url: &str,
    site: &str,
    request: &RollbackRequest<'_>,
) -> Result<OperationResult, PushError> {
    identifier(request.operation_id)?;
    validate_site(request.target).map_err(|_| PushError::new("Dash", "invalid target"))?;
    if request.release_id == 0
        || request.release_id >= (1u64 << 63)
        || request.expected_generation >= (1u64 << 63) - 1
    {
        return Err(PushError::new("Dash", "invalid release/generation"));
    }
    let token = crate::credentials::token(url).map_err(|e| PushError::new("Dash", e))?;
    let endpoint = endpoint(url, site, token.as_deref())?;
    let client = client()?;
    eprintln!("retry: takeoff rollback {} --target {} --release {} --expected-generation {} --operation-id {}", endpoint.command_options(), request.target, request.release_id, request.expected_generation, request.operation_id);
    let outcome = mutate(
        &client,
        &endpoint,
        "operation",
        request.operation_id,
        Some(request),
    )?;
    if outcome["operation_id"] != request.operation_id
        || outcome["release_id"] != json!(request.release_id)
        || outcome["target"] != request.target
        || outcome["generation"] != json!(request.expected_generation + 1)
    {
        return Err(unknown(
            &endpoint,
            "operation",
            request.operation_id,
            "inconsistent rollback result",
        ));
    }
    Ok(result(
        &client,
        &endpoint,
        "operation",
        request.operation_id,
        request.target,
        outcome,
    ))
}

#[cfg(test)]
mod tests;
