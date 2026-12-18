//! Exact deployment targets, independent of the fallback selection used by site-status.
use crate::{
    credentials::{CredentialSource, TokenMode},
    endpoint::{self, Endpoint},
    git_guard,
    operations::{branch_cdn_url, list_branches, ExternalBranchSummary, ExternalBranches},
    PushError,
};
use reqwest::{blocking::Client, StatusCode, Url};
use serde::Deserialize;
use std::{env, path::Path};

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

/// A pFly request must match the resolved settings. It never overrides them.
pub(crate) struct Expected<'a> {
    url: &'a str,
    branch: &'a str,
    target: Option<Url>,
}

impl<'a> Expected<'a> {
    pub(crate) fn from_env(url: &'a str, branch: &'a str) -> Result<Option<Self>, PushError> {
        let get = |name| match env::var(name) {
            Ok(s) => Ok(Some(s)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(invalid_target()),
        };
        let revision = get("PFLY_REVISION")?;
        let expected_branch = get("PFLY_BRANCH")?;
        let environment = get("PFLY_ENVIRONMENT")?;
        let target = get("PFLY_TARGET_URL")?;
        if revision.is_none()
            && expected_branch.is_none()
            && environment.is_none()
            && target.is_none()
        {
            return Ok(None);
        }
        let role = if branch == "main" { "live" } else { "preview" };
        if revision.is_none()
            || expected_branch.as_deref() != Some(branch)
            || environment.as_deref() != Some(role)
            || (target.is_some() && branch != "main")
        {
            return Err(invalid_target());
        }
        Ok(Some(Self {
            url,
            branch,
            target: target.as_deref().map(destination).transpose()?,
        }))
    }

    pub(crate) fn is_live(&self) -> bool {
        self.branch == "main"
            && self.target.as_ref().is_some_and(|url| url.scheme() == "https")
            && env::var("PFLY_REVISION").is_ok_and(|id| {
                matches!(id.len(), 40 | 64)
                    && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    && id.bytes().any(|b| b != b'0')
            })
    }

    pub(crate) fn verify_write(
        &self,
        client: &Client,
        daemon: &Endpoint<'_>,
        default_branch: &str,
        selected_url: &str,
    ) -> Result<(), PushError> {
        if default_branch != "main" {
            return Err(invalid_target());
        }
        let dash = daemon.dash_for_upload(self.url)?;
        let branches = list_branches(client, &dash)?;
        let selected = exact_target(&branches, self.branch, self.target.as_ref())?;
        if destination(selected_url)? != destination(&selected.url)? {
            return Err(invalid_target());
        }
        let cwd = env::current_dir().map_err(|e| PushError::new("git", e))?;
        git_guard::verify(&cwd, self.branch)
    }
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

fn check_host(entry: &ExternalBranchSummary) -> Result<Url, PushError> {
    let url = destination(&entry.url)?;
    if !entry
        .host
        .eq_ignore_ascii_case(url.host_str().unwrap_or_default())
    {
        return Err(invalid_target());
    }
    Ok(url)
}

fn exact_target<'a>(
    branches: &'a ExternalBranches,
    branch: &str,
    expected_url: Option<&Url>,
) -> Result<&'a ExternalBranchSummary, PushError> {
    let live = live_branch(branches)?;
    let cdn = branch_cdn_url(branches, branch)?;
    deploy_core::validate_cdn_base_url(&cdn).map_err(|e| PushError::new("Dash", e))?;
    let entry = branches
        .branches
        .iter()
        .find(|b| b.name == branch)
        .ok_or_else(invalid_target)?;
    let url = check_host(entry)?;
    if expected_url.is_some_and(|expected| *expected != url)
        || (!entry.is_default
            && (entry.host.eq_ignore_ascii_case(&live.host)
                || live.cdn_base_url.as_ref() == Some(&cdn)))
    {
        return Err(invalid_target());
    }
    Ok(entry)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Created {
    version: u64,
    name: String,
    host: String,
}

pub fn prepare_deploy(
    cwd: &Path,
    url: &str,
    site: &str,
    branch: &str,
    source: &CredentialSource,
    verify_git: bool,
) -> Result<(), PushError> {
    deploy_core::validate_branch(branch).map_err(|e| PushError::new("Dash", e))?;
    let expected = Expected::from_env(url, branch)?;
    let verify = || -> Result<(), PushError> {
        if verify_git || expected.is_some() {
            git_guard::verify(cwd, branch)?;
        }
        Ok(())
    };
    verify()?;
    let dash = Endpoint::publication(url, site, branch, source, TokenMode::Interactive, false)?;
    let client = endpoint::client()?;
    let mut branches = list_branches(&client, &dash)?;
    live_branch(&branches)?;
    let mut created = None;
    if branch == "preview" && !branches.branches.iter().any(|b| b.name == branch) {
        verify()?;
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
    let selected = exact_target(
        &branches,
        branch,
        expected.as_ref().and_then(|e| e.target.as_ref()),
    )?;
    if created.is_some_and(|c| c.version != 1 || c.name != branch || c.host != selected.host) {
        return Err(invalid_target());
    }
    Ok(())
}

/// Resolve the CDN using the very same approval and target as preflight.
pub fn cdn_url(
    url: &str,
    site: &str,
    branch: &str,
    source: &CredentialSource,
) -> Result<String, PushError> {
    let dash = Endpoint::publication(url, site, branch, source, TokenMode::ReadOnly, false)?;
    let branches = list_branches(&endpoint::client()?, &dash)?;
    if let Some(expected) = Expected::from_env(url, branch)? {
        exact_target(&branches, branch, expected.target.as_ref())?;
    }
    branch_cdn_url(&branches, branch)
}
