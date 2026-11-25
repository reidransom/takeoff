pub mod credentials;
mod endpoint;
pub mod operations;
mod outcomes;
mod responses;
mod source;
mod transfer;
mod upload;

use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub struct PushError {
    path: PathBuf,
    source: Box<dyn Error + Send + Sync>,
}
impl PushError {
    pub(crate) fn uncertain_transport(&self) -> bool {
        self.path == Path::new("HTTP") && matches!(self.source.to_string().as_str(), "transport unavailable or timed out" | "response interrupted")
    }
    fn new(path: impl AsRef<Path>, source: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self {
            path: path.as_ref().to_owned(),
            source: source.into(),
        }
    }
}
impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.path, self.source)
    }
}
impl Error for PushError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}
#[derive(Debug)]
pub struct PushSummary {
    pub upload_id: String,
    pub operation_id: String,
    pub site: String,
    pub branch: String,
    pub release_id: u64,
    pub live_url: String,
    pub cdn_uploaded: usize,
    pub cdn_reused: usize,
}
#[derive(Debug)]
pub struct PushOptions {
    pub site: String,
    pub branch: String,
    pub cdn_prefixes: Vec<String>,
    pub checksum: bool,
    pub concurrency: usize,
    pub api_key_env: Option<String>,
    pub target: Option<String>,
    pub timings: bool,
}
#[derive(Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DryRunSummary {
    pub version: u64,
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    pub missing_bytes: u64,
}
/// Observe the daemon's transfer comparison without creating an upload or publication.
pub fn dry_run_directory(
    directory: impl AsRef<Path>,
    base_url: &str,
    options: &PushOptions,
) -> Result<DryRunSummary, PushError> {
    let total_started = std::time::Instant::now();
    let scan_started = std::time::Instant::now();
    let request = source::scan(directory.as_ref(), options)?;
    let scan_elapsed = scan_started.elapsed();
    let token = credentials::token(options.api_key_env.as_deref())
        .map_err(|e| PushError::new("credentials", e))?;
    let endpoint = endpoint::Endpoint::daemon(base_url, &options.site, &token)?
        .context(options.target.as_deref(), options.api_key_env.as_deref());
    let inspect_started = std::time::Instant::now();
    let reply = endpoint::json_reply::<DryRunSummary>(
        endpoint.post(&endpoint::client()?, "plan").json(&request),
    )?;
    let inspect_elapsed = inspect_started.elapsed();
    let summary = reply.value;
    if summary.version != 1 || summary.missing_bytes > deploy_core::boundary::MAX_SAFE_INTEGER
        || summary.added.iter().chain(&summary.changed).chain(&summary.removed).any(|p| deploy_core::validate_relative_path(p).is_err()) {
        return Err(PushError::new("takeoffd", "unsupported comparison version"));
    }
    if options.timings {
        eprintln!("timings (ms):");
        eprintln!("  scan: {:.1}", scan_elapsed.as_secs_f64() * 1000.0);
        if let Some(header) = &reply.server_timing {
            eprintln!(
                "  inspect: {:.1} [server-timing: {header}]",
                inspect_elapsed.as_secs_f64() * 1000.0
            );
        } else {
            eprintln!("  inspect: {:.1}", inspect_elapsed.as_secs_f64() * 1000.0);
        }
        eprintln!("  total: {:.1}", total_started.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(summary)
}
/// Transfer through the authenticated daemon, then require Dash's committed outcome.
pub fn push_directory(
    directory: impl AsRef<Path>,
    base_url: &str,
    options: &PushOptions,
) -> Result<PushSummary, PushError> {
    let total_started = std::time::Instant::now();
    let scan_started = std::time::Instant::now();
    let request = source::scan(directory.as_ref(), options)?;
    let scan_elapsed = scan_started.elapsed();
    let token = credentials::token(options.api_key_env.as_deref())
        .map_err(|e| PushError::new("credentials", e))?;
    let endpoint = endpoint::Endpoint::daemon(base_url, &options.site, &token)?
        .context(options.target.as_deref(), options.api_key_env.as_deref());
    upload::push(
        directory.as_ref(),
        &endpoint,
        options,
        &request,
        scan_elapsed,
        total_started,
    )
}
