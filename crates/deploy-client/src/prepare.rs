//! Exact deployment targets, independent of the fallback selection used by site-status.
use crate::{
    credentials::CredentialSource,
    endpoint::{self, Endpoint},
    operations::{branch_cdn_url, list_branches, ExternalBranchSummary, ExternalBranches},
    PushError,
};
use reqwest::{StatusCode, Url};
use serde::Deserialize;

fn invalid_target() -> PushError {
    PushError::new(
        "Dash",
        "deployment destination does not match the expected branch, role or URL",
    )
}

fn destination(raw: &str) -> Result<Url, PushError> {
    let url = Url::parse(raw).map_err(|_| invalid_target())?;
    let authority = raw.split_once("://").ok_or_else(invalid_target)?.1;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || raw.contains(['?', '#', '\\'])
        || authority
            .split('/')
            .next()
            .is_none_or(|s| s.is_empty() || s.contains('@'))
        || authority
            .split_once('/')
            .is_some_and(|(_, path)| &url.path()[1..] != path)
    {
        return Err(invalid_target());
    }
    Ok(url)
}

fn live_branch(branches: &ExternalBranches) -> Result<&ExternalBranchSummary, PushError> {
    let live = branches
        .branches
        .iter()
        .find(|b| b.is_default && b.name == "main" && b.enabled)
        .ok_or_else(|| PushError::new("Dash", "expected main to be the enabled default branch"))?;
    check_host(live)?;
    Ok(live)
}

fn check_host(entry: &ExternalBranchSummary) -> Result<(), PushError> {
    let url = destination(&entry.url)?;
    if !entry
        .host
        .eq_ignore_ascii_case(url.host_str().unwrap_or_default())
    {
        return Err(invalid_target());
    }
    Ok(())
}

fn exact_target<'a>(
    branches: &'a ExternalBranches,
    branch: &str,
) -> Result<(&'a ExternalBranchSummary, String), PushError> {
    let live = live_branch(branches)?;
    let cdn = branch_cdn_url(branches, branch)?;
    deploy_core::validate_cdn_base_url(&cdn).map_err(|e| PushError::new("Dash", e))?;
    let entry = branches
        .branches
        .iter()
        .find(|b| b.name == branch)
        .ok_or_else(invalid_target)?;
    check_host(entry)?;
    if !entry.is_default
        && (entry.host.eq_ignore_ascii_case(&live.host) || live.cdn_base_url.as_ref() == Some(&cdn))
    {
        return Err(invalid_target());
    }
    Ok((entry, cdn))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Created {
    version: u64,
    name: String,
    host: String,
}

pub fn prepare_deploy(
    url: &str,
    site: &str,
    branch: &str,
    source: &CredentialSource,
) -> Result<(), PushError> {
    deploy_core::validate_branch(branch).map_err(|e| PushError::new("Dash", e))?;
    let dash = Endpoint::dash(url, site, &source.token()?)?;
    let client = endpoint::client()?;
    let mut branches = list_branches(&client, &dash)?;
    live_branch(&branches)?;
    let mut created = None;
    if branch == "preview" && !branches.branches.iter().any(|b| b.name == branch) {
        let request = dash
            .post(&client, "external/branches")
            .json(&serde_json::json!({"version": 1, "name": "preview"}));
        let response = endpoint::send(request)?;
        match response.status() {
            StatusCode::CREATED => {
                created = Some(endpoint::parse_json_reply::<Created>(response, None)?.value)
            }
            StatusCode::CONFLICT => (),
            _ => return Err(endpoint::response_error(response)),
        }
        // A conflict may be a concurrent winner or an unrelated hostname reservation.
        branches = list_branches(&client, &dash)?;
    }
    let (selected, _) = exact_target(&branches, branch)?;
    if created.is_some_and(|c| c.version != 1 || c.name != branch || c.host != selected.host) {
        return Err(invalid_target());
    }
    Ok(())
}

/// Read the authorized CDN for the exact branch without provisioning a preview.
pub fn cdn_url(
    url: &str,
    site: &str,
    branch: &str,
    source: &CredentialSource,
) -> Result<String, PushError> {
    deploy_core::validate_branch(branch).map_err(|e| PushError::new("Dash", e))?;
    let dash = Endpoint::dash(url, site, &source.token()?)?;
    let branches = list_branches(&endpoint::client()?, &dash)?;
    exact_target(&branches, branch).map(|(_, cdn)| cdn)
}
