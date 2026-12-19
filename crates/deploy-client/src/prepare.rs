//! Exact deployment targets, independent of the fallback selection used by site-status.
use crate::{
    credentials::CredentialSource,
    endpoint::{self, Endpoint},
    operations::{branch_cdn_url, branch_snapshot, list_branches, ExternalBranches},
    responses::destination,
    PushError,
};

fn invalid_target() -> PushError {
    PushError::new(
        "Dash",
        "deployment destination does not match the expected branch, role or URL",
    )
}

fn same_host(a: &str, b: &str) -> bool {
    a.trim_end_matches('.')
        .eq_ignore_ascii_case(b.trim_end_matches('.'))
}

fn exact_cdn_url(branches: &ExternalBranches, branch: &str) -> Result<String, PushError> {
    let live = branches
        .branches
        .iter()
        .find(|b| b.is_default && b.name == "main" && b.enabled)
        .ok_or_else(|| PushError::new("Dash", "expected main to be the enabled default branch"))?;
    let cdn = branch_cdn_url(branches, branch)?;
    let base = destination(&cdn)?;
    if branch == live.name {
        return Ok(cdn);
    }
    let entry = branches
        .branches
        .iter()
        .find(|b| b.name == branch)
        .ok_or_else(invalid_target)?;
    let live_base = destination(live.cdn_base_url.as_deref().ok_or_else(invalid_target)?)?;
    let shared_cdn = base.scheme() == live_base.scheme()
        && base.port() == live_base.port()
        && base.path() == live_base.path()
        && same_host(
            base.host_str().unwrap_or_default(),
            live_base.host_str().unwrap_or_default(),
        );
    if same_host(&entry.host, &live.host) || shared_cdn {
        return Err(invalid_target());
    }
    Ok(cdn)
}

/// Dash provisions any missing standard preview and returns the snapshot it authorized.
pub fn prepare_deploy(
    url: &str,
    site: &str,
    branch: &str,
    source: &CredentialSource,
) -> Result<String, PushError> {
    deploy_core::validate_branch(branch).map_err(|e| PushError::new("Dash", e))?;
    let dash = Endpoint::dash(url, site, &source.token()?)?;
    let request = dash
        .post(&endpoint::client()?, "external/prepare-deploy")
        .json(&serde_json::json!({"version": 1, "branch": branch}));
    let branches = branch_snapshot(request, site)?;
    exact_cdn_url(&branches, branch)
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
    exact_cdn_url(&branches, branch)
}
