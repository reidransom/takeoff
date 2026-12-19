use crate::{
    credentials::CredentialSource,
    endpoint::{self, Endpoint},
    operations, outcomes, source,
    transfer::{self, Slice},
    FinalizeSummary, PushError, PushOptions, PushSummary,
};
use deploy_core::{
    boundary::{FileRole, UploadFile, UploadRequest, MAX_SAFE_INTEGER},
    encode_path,
    publication::{canonical_uuid, Publication, PublicationExpectation},
    transfer::{inventory_digest, manifest_digest, multipart_count, Inventory, PART_BYTES},
    validate_branch,
};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    path::Path,
    time::{Duration, Instant, SystemTime},
};


fn valid_provider(p: &Value) -> bool {
    let Some(object) = p.as_object() else { return false; };
    let expected: &[&str] = match p["state"].as_str() {
        Some("pending" | "verified" | "aborted") => &["state"],
        Some("initiating" | "single") => &["state", "operation_id"],
        Some("multipart" | "completing") => &["state", "operation_id", "upload_id", "etags"],
        _ => return false,
    };
    object.len() == expected.len() && expected.iter().all(|k| object.contains_key(*k))
        && (!object.contains_key("operation_id") || p["operation_id"].as_str().is_some_and(canonical_uuid))
        && (!object.contains_key("upload_id") || p["upload_id"].as_str().is_some_and(|s| !s.is_empty() && s.len() <= 8192))
        && (!object.contains_key("etags") || p["etags"].as_array().is_some_and(|tags| tags.len() <= 10000 && tags.iter().all(|v| v.as_str().is_some_and(|s| s.len() <= 8192))))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct View {
    pub version: u64,
    pub upload_id: String,
    pub operation_id: String,
    pub inventory_id: String,
    pub manifest_id: String,
    pub website_id: u64,
    pub branch: String,
    pub expected_generation: u64,
    pub state: String,
    pub expires_at: String,
    pub reserved_bytes: u64,
    pub received: Vec<UploadFile>,
    pub missing_files: Vec<UploadFile>,
    pub inventory: Inventory,
    pub provider: Vec<Value>,
    #[serde(deserialize_with = "crate::responses::nullable")]
    pub publication: Option<Publication>,
}
impl View {
    pub fn route(&self, suffix: &str) -> String {
        format!("uploads/{}{suffix}", self.upload_id)
    }
    pub fn validate(
        &self,
        original: Option<&Self>,
        source: Option<(&str, &UploadRequest)>,
    ) -> Result<(), PushError> {
        self.validate_identity()?;
        self.validate_inventory(source.map(|(_, request)| request))?;
        let invalid = || PushError::new("takeoffd", "inconsistent upload response");
        if let Some(old) = original {
            if self.upload_id != old.upload_id
                || self.operation_id != old.operation_id
                || self.website_id != old.website_id
                || self.branch != old.branch
                || self.expected_generation != old.expected_generation
                || self.inventory != old.inventory
                || self.inventory_id != old.inventory_id
                || self.manifest_id != old.manifest_id
            {
                return Err(invalid());
            }
        }
        if let Some((site, request)) = source {
            if self.inventory.manifest.site != site
                || self.branch != request.branch
                || self.inventory.checksum != request.checksum
                || self.inventory.cdn_blobs.len() != request.cdn_blobs.len()
            {
                return Err(invalid());
            }
            for (actual, expected) in self.inventory.cdn_blobs.iter().zip(&request.cdn_blobs) {
                if actual.path != expected.path
                    || actual.size != expected.size
                    || actual.sha256 != expected.sha256
                    || actual.content_type != expected.content_type
                    || actual.parts_sha256 != expected.parts_sha256
                {
                    return Err(invalid());
                }
            }
        }
        if let Some(publication) = &self.publication {
            self.validate_publication(publication)?;
        }
        Ok(())
    }
    fn validate_identity(&self) -> Result<(), PushError> {
        if self.version != 1
            || !canonical_uuid(&self.upload_id)
            || !canonical_uuid(&self.operation_id)
            || self.upload_id == self.operation_id
            || self.website_id == 0
            || self.website_id > MAX_SAFE_INTEGER
            || self.expected_generation > MAX_SAFE_INTEGER
            || validate_branch(&self.branch).is_err()
            || self.reserved_bytes > MAX_SAFE_INTEGER
        {
            return Err(PushError::new("takeoffd", "invalid upload identity"));
        }
        Ok(())
    }
    fn validate_inventory(&self, request: Option<&UploadRequest>) -> Result<(), PushError> {
        let mut ids = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut urls = BTreeSet::new();
        if !crate::responses::timestamp(&self.expires_at)
            || !matches!(
                self.state.as_str(),
                "uploading" | "cancelled" | "expired" | "finalizing" | "completed"
            )
            || inventory_digest(&self.inventory) != self.inventory_id
            || manifest_digest(&self.inventory.manifest) != self.manifest_id
            || self.inventory.manifest.upload_id != self.upload_id
            || self.inventory.manifest.version != 1
            || deploy_core::validate_site(&self.inventory.manifest.site).is_err()
            || !self.files_match_manifest(request)
            || (self.state == "completed" && !self.inputs_complete())
            || self.inventory.manifest.branch != self.branch
            || self.provider.len() != self.inventory.cdn_blobs.len()
            || self.inventory.cdn_blobs.iter().zip(&self.provider).any(|(b, p)| {
                !keys.insert(&b.key)
                    || !ids.insert(&b.entry_id)
                    || b.url.is_empty()
                    || !urls.insert(&b.url)
                    || b.validate_transfer(self.inventory.checksum).is_err()
                    || !valid_provider(p)
                    || match p["state"].as_str() {
                        Some("single") => multipart_count(b.size) != 0,
                        Some("initiating") => multipart_count(b.size) == 0,
                        Some("multipart" | "completing") => p["etags"]
                            .as_array()
                            .is_none_or(|tags| tags.is_empty() || tags.len() as u64 != multipart_count(b.size)),
                        _ => false,
                    }
            })
            || !urls.into_iter().eq(&self.inventory.manifest.assets)
        {
            return Err(PushError::new("takeoffd", "invalid upload inventory"));
        }
        Ok(())
    }
    // GET /uploads has no local scan to compare against. The two lists must
    // partition exactly the manifest's files, including roles and digests.
    fn files_match_manifest(&self, request: Option<&UploadRequest>) -> bool {
        let mut public = self.inventory.manifest.files.iter();
        let mut private = self.inventory.manifest.private_files.iter();
        let mut files: Vec<_> = self.received.iter().chain(&self.missing_files).collect();
        files.sort_unstable_by_key(|file| &file.path);
        if files.windows(2).any(|pair| pair[0].path == pair[1].path)
            || request.is_some_and(|request| files.iter().copied().ne(&request.files))
        {
            return false;
        }
        for file in files {
            let expected = match file.role {
                FileRole::Public => public.next(),
                FileRole::Private => private.next(),
            };
            if file.size > deploy_core::MAX_SITE_FILE_BYTES
                || deploy_core::validate_relative_path(&file.path).is_err()
                || deploy_core::validate_digest(&file.sha256).is_err()
                || expected.is_none_or(|entry| {
                    entry.path != file.path || entry.size != file.size || entry.sha256 != file.sha256
                })
            {
                return false;
            }
        }
        public.next().is_none() && private.next().is_none()
    }
    fn inputs_complete(&self) -> bool {
        self.missing_files.is_empty() && self.provider.iter().all(|p| p["state"] == "verified")
    }
    fn require_open(&self) -> Result<(), PushError> {
        // Sealing and submission happen together at /finalize. A completed
        // upload may already have been submitted, even if the reply was lost.
        if self.state != "uploading" {
            return Err(PushError::new("takeoffd", format!("upload is {}", self.state)));
        }
        if crate::responses::parse_timestamp(&self.expires_at)
            .is_none_or(|expiry| SystemTime::from(expiry) <= SystemTime::now())
        {
            return Err(PushError::new("takeoffd", "upload expired"));
        }
        if self.provider.iter().any(|p| p["state"] == "aborted") {
            return Err(PushError::new("takeoffd", "provider upload aborted"));
        }
        Ok(())
    }
    pub fn validate_publication(&self, p: &Publication) -> Result<(), PushError> {
        if self.state != "completed" {
            return Err(PushError::new("takeoffd", "publication before completion"));
        }
        p.validate(&PublicationExpectation {
            operation_id: &self.operation_id,
            upload_id: &self.upload_id,
            website_id: self.website_id,
            branch: &self.branch,
            manifest_id: &self.manifest_id,
            expected_generation: self.expected_generation,
            manifest: &self.inventory.manifest,
        })
        .map_err(|_| PushError::new("takeoffd", "invalid publication identity or outcome"))
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Website {
    id: u64,
    slug: String,
    default_branch: String,
    live_url: String,
    branches: Vec<WebsiteBranch>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebsiteBranch {
    name: String,
    url: String,
}
impl Website {
    fn url(&self, site: &str, branch: &str) -> Result<String, PushError> {
        let invalid = || PushError::new("website", "invalid authoritative website metadata");
        if self.id == 0
            || self.id > MAX_SAFE_INTEGER
            || self.slug != site
            || validate_branch(&self.default_branch).is_err()
        {
            return Err(invalid());
        }
        let live = crate::responses::destination(&self.live_url)?;
        let mut selected = (branch == self.default_branch).then_some(&self.live_url);
        let mut names = BTreeSet::new();
        for entry in &self.branches {
            let url = crate::responses::destination(&entry.url)?;
            let is_default = entry.name == self.default_branch;
            if validate_branch(&entry.name).is_err()
                || !names.insert(&entry.name)
                || (is_default && entry.url != self.live_url)
                || (!is_default
                    && url.host_str().map(|h| h.trim_end_matches('.'))
                        == live.host_str().map(|h| h.trim_end_matches('.')))
            {
                return Err(invalid());
            }
            if entry.name == branch {
                selected = Some(&entry.url);
            }
        }
        selected
            .cloned()
            .ok_or_else(|| PushError::new("website", "no authoritative URL for selected branch"))
    }
}

struct Destination {
    website_id: u64,
    default_branch: String,
    url: String,
}
impl Destination {
    fn read(
        client: &Client,
        endpoint: &Endpoint<'_>,
        branch: &str,
        timings: bool,
    ) -> Result<Self, PushError> {
        let website = endpoint::timed_json_reply::<Website>(
            endpoint.get(client, ""),
            timings.then_some("website response"),
        )?
        .value;
        Ok(Self {
            website_id: website.id,
            url: website.url(endpoint.site, branch)?,
            default_branch: website.default_branch,
        })
    }

    fn check(&self, view: &View) -> Result<(), PushError> {
        if view.website_id != self.website_id {
            return Err(PushError::new("takeoffd", "website identity mismatch"));
        }
        view.require_open()
    }
}

struct UploadTimings {
    plan: Duration,
    upload_files: Duration,
    upload_cdn: Duration,
}
struct PushTimings {
    started: Instant,
    scan: Duration,
    website: Duration,
    create: Duration,
    upload: UploadTimings,
}
impl PushTimings {
    fn report(&self, finalize: Option<(Duration, &outcomes::MutateOutcome)>) {
        fn ms(duration: Duration) -> f64 {
            duration.as_secs_f64() * 1000.0
        }
        fn push_line(out: &mut String, name: &str, duration: Duration) {
            let _ = writeln!(out, "  {name}: {:.1}", ms(duration));
        }
        let mut out = String::from("timings (ms):\n");
        push_line(&mut out, "scan", self.scan);
        push_line(&mut out, "website", self.website);
        push_line(&mut out, "create", self.create);
        push_line(&mut out, "plan", self.upload.plan);
        push_line(&mut out, "upload_files", self.upload.upload_files);
        push_line(&mut out, "upload_cdn", self.upload.upload_cdn);
        if let Some((elapsed, outcome)) = finalize {
            let _ = writeln!(
                &mut out,
                "  finalize: {:.1} (polls={}, sleep={:.1}ms)",
                ms(elapsed),
                outcome.polls,
                ms(outcome.sleep),
            );
        }
        push_line(&mut out, "total", self.started.elapsed());
        eprint!("{out}");
    }
}

struct Transferred<'a> {
    client: Client,
    endpoint: Endpoint<'a>,
    view: View,
    destination: Destination,
    cdn_uploaded: usize,
    cdn_reused: usize,
    timings: PushTimings,
}

fn transfer_directory<'a>(
    directory: &Path,
    base_url: &str,
    options: &'a PushOptions,
    report_id: bool,
) -> Result<Transferred<'a>, PushError> {
    let started = Instant::now();
    let request = source::scan(directory, options)?;
    let scan = started.elapsed();
    let endpoint = Endpoint::daemon(base_url, &options.site, &options.credentials.token()?)?
        .context(options.target.as_deref(), &options.credentials);
    let client = endpoint::client()?;
    // Resolve output metadata before creating any upload/publication mutation.
    let website_started = Instant::now();
    let destination = Destination::read(&client, &endpoint, &options.branch, options.timings)?;
    let website = website_started.elapsed();
    let create_started = Instant::now();
    let view = endpoint::timed_json_reply::<View>(
        endpoint.post(&client, "uploads").json(&request),
        options.timings.then_some("create response"),
    )?
    .value;
    let create = create_started.elapsed();
    let identified = |error| outcomes::with_upload(error, &view.upload_id, Some(&view));
    view.validate(None, Some((endpoint.site, &request)))
        .map_err(identified)?;
    destination.check(&view).map_err(identified)?;
    if report_id {
        // Make the original identifiers available even if transfer is interrupted.
        eprintln!(
            "upload_id: {}; operation_id: {}; manifest_id: {}",
            view.upload_id, view.operation_id, view.manifest_id
        );
    }
    let (cdn_uploaded, cdn_reused, upload) =
        push_upload(directory, &endpoint, options, &client, &view).map_err(|error| {
            if report_id {
                identified(error)
            } else {
                outcomes::unresolved(&endpoint.options, &view, &error.to_string())
            }
        })?;
    view.require_open().map_err(identified)?;
    Ok(Transferred {
        client,
        endpoint,
        view,
        destination,
        cdn_uploaded,
        cdn_reused,
        timings: PushTimings {
            started,
            scan,
            website,
            create,
            upload,
        },
    })
}

/// Transfer all required files without sealing or submitting a publication.
pub fn upload_directory(
    directory: impl AsRef<Path>,
    base_url: &str,
    options: &PushOptions,
) -> Result<String, PushError> {
    let transfer = transfer_directory(directory.as_ref(), base_url, options, true)?;
    if options.timings {
        transfer.timings.report(None);
    }
    Ok(transfer.view.upload_id)
}

/// Re-read an existing transfer and publish it without reading any local files.
pub fn finalize_upload(
    url: &str,
    site: &str,
    branch: &str,
    id: &str,
    source: &CredentialSource,
    target: Option<&str>,
) -> Result<FinalizeSummary, PushError> {
    let selected = |error| outcomes::with_upload(error, id, None);
    let token = source.token().map_err(selected)?;
    let endpoint = Endpoint::daemon(url, site, &token)
        .map_err(selected)?
        .context(target, source);
    let client = endpoint::client().map_err(selected)?;
    let view = operations::bound_upload(&client, &endpoint, branch, id)?;
    let identified = |error| outcomes::with_upload(error, id, Some(&view));
    view.require_open().map_err(identified)?;
    if !view.inputs_complete() {
        return Err(identified(PushError::new(
            "takeoffd",
            "transfer incomplete",
        )));
    }
    let destination = Destination::read(&client, &endpoint, branch, false).map_err(identified)?;
    destination.check(&view).map_err(identified)?;
    outcomes::finalize(&client, &endpoint, &view, false)?;
    Ok(FinalizeSummary {
        url: destination.url,
        environment: crate::environment(&view.branch, &destination.default_branch),
        branch: view.branch,
        upload_id: view.upload_id,
        operation_id: view.operation_id,
        manifest_id: view.manifest_id,
    })
}

/// Transfer through the authenticated daemon, then require Dash's committed outcome.
pub fn push_directory(
    directory: impl AsRef<Path>,
    base_url: &str,
    options: &PushOptions,
) -> Result<PushSummary, PushError> {
    let transfer = transfer_directory(directory.as_ref(), base_url, options, false)?;
    let finalize_started = Instant::now();
    let outcome = outcomes::finalize(
        &transfer.client,
        &transfer.endpoint,
        &transfer.view,
        options.timings,
    )?;
    if options.timings {
        transfer
            .timings
            .report(Some((finalize_started.elapsed(), &outcome)));
    }
    Ok(PushSummary {
        upload_id: transfer.view.upload_id,
        operation_id: transfer.view.operation_id,
        site: options.site.clone(),
        branch: transfer.view.branch,
        default_branch: transfer.destination.default_branch,
        release_id: outcome
            .publication
            .release_id
            .expect("validated succeeded release"),
        live_url: transfer.destination.url,
        cdn_uploaded: transfer.cdn_uploaded,
        cdn_reused: transfer.cdn_reused,
    })
}

fn push_upload(
    directory: &Path,
    endpoint: &Endpoint<'_>,
    options: &PushOptions,
    client: &Client,
    initial: &View,
) -> Result<(usize, usize, UploadTimings), PushError> {
    let plan_started = Instant::now();
    let plan_reply = endpoint::timed_json_reply::<View>(
        endpoint.post(client, &initial.route("/plan")),
        options.timings.then_some("plan response"),
    )?;
    let plan_elapsed = plan_started.elapsed();
    let plan = plan_reply.value;
    plan.validate(Some(initial), None)?;
    plan.require_open()?;
    let files_started = Instant::now();
    let mut jobs = vec![];
    for file in &plan.missing_files {
        jobs.push(Slice {
            path: &file.path,
            route: format!(
                "{}/files/{}/{}",
                plan.route(""),
                if file.role == FileRole::Public {
                    "public"
                } else {
                    "private"
                },
                encode_path(&file.path)
            ),
            offset: 0,
            length: file.size,
            size: file.size,
            digest: Some(&file.sha256),
        });
    }
    transfer::parallel(
        client,
        endpoint,
        directory,
        &jobs,
        options.concurrency,
        options.timings.then_some("file PUT response"),
    )?;
    let upload_files = files_started.elapsed();
    let cdn_started = Instant::now();
    let mut uploaded = 0;
    let mut reused = 0;
    for (i, blob) in plan.inventory.cdn_blobs.iter().enumerate() {
        if plan.provider[i]["state"] == "verified" {
            reused += 1;
            continue;
        }
        uploaded += 1;
        let route = format!("{}/assets/{}", plan.route(""), blob.entry_id);
        let parts = multipart_count(blob.size) as usize;
        if parts == 0 {
            transfer::send(
                client,
                endpoint,
                directory,
                &Slice {
                    path: &blob.path,
                    route: format!("{route}/single"),
                    offset: 0,
                    length: blob.size,
                    size: blob.size,
                    digest: blob.sha256.as_deref(),
                },
                options.timings.then_some("CDN PUT response"),
            )?;
        } else {
            let jobs = (0..parts)
                .filter(|n| {
                    plan.provider[i]["etags"]
                        .get(*n)
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                })
                .map(|n| {
                    let (length, digest) = blob.part(n).expect("validated part layout");
                    Slice {
                        path: &blob.path,
                        route: format!("{route}/parts/{}", n + 1),
                        offset: n as u64 * PART_BYTES,
                        length,
                        size: blob.size,
                        digest,
                    }
                })
                .collect::<Vec<_>>();
            transfer::parallel(
                client,
                endpoint,
                directory,
                &jobs,
                options.concurrency,
                options.timings.then_some("CDN part PUT response"),
            )?;
            // Completion is same-identity and idempotent in the daemon, never provider URLs.
            endpoint::empty(
                endpoint.post(client, &format!("{route}/complete")),
                options.timings.then_some("CDN completion response"),
            )?;
        }
    }
    let upload_cdn = cdn_started.elapsed();
    Ok((
        uploaded,
        reused,
        UploadTimings {
            plan: plan_elapsed,
            upload_files,
            upload_cdn,
        },
    ))
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    #[test]
    fn authoritative_branch_urls_are_not_guessed() {
        let website = Website {
            id: 1, slug: "site".into(), default_branch: "release".into(),
            live_url: "https://custom.example.test:8444/".into(),
            branches: vec![WebsiteBranch {
                name: "preview".into(), url: "https://actual-preview.example.test/".into(),
            }],
        };
        assert_eq!(website.url("site", "release").unwrap(), website.live_url);
        assert_eq!(website.url("site", "preview").unwrap(), website.branches[0].url);
        assert!(website.url("site", "main").is_err());
        assert!(website.url("other", "release").is_err());
    }
}
