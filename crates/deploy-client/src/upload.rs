use crate::{
    endpoint::{self, Endpoint},
    outcomes,
    transfer::{self, Slice},
    PushError, PushOptions, PushSummary,
};
use deploy_core::{
    boundary::{upload_manifest, FileRole, UploadFile, UploadRequest, MAX_SAFE_INTEGER},
    encode_path,
    publication::{canonical_uuid, Publication, PublicationExpectation},
    transfer::{inventory_digest, manifest_digest, multipart_count, Inventory, PART_BYTES},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    path::Path,
    time::{Duration, Instant},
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
        self.validate_inventory()?;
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
            let mut expected = upload_manifest(site, &self.upload_id, request);
            expected.assets = self
                .inventory
                .cdn_blobs
                .iter()
                .map(|b| b.url.clone())
                .collect();
            expected.assets.sort_unstable();
            if self.inventory.manifest != expected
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
            let mut files = self.received.clone();
            files.extend(self.missing_files.clone());
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let mut expected = request.files.clone();
            expected.sort_by(|a, b| a.path.cmp(&b.path));
            if files != expected {
                return Err(invalid());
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
            || deploy_core::validate_branch(&self.branch).is_err()
            || self.reserved_bytes > MAX_SAFE_INTEGER
        {
            return Err(PushError::new("takeoffd", "invalid upload identity"));
        }
        Ok(())
    }
    fn validate_inventory(&self) -> Result<(), PushError> {
        let mut ids = BTreeSet::new();
        let mut keys = BTreeSet::new();
        if !crate::responses::timestamp(&self.expires_at)
            || !matches!(
                self.state.as_str(),
                "uploading" | "cancelled" | "expired" | "finalizing" | "completed"
            )
            || inventory_digest(&self.inventory) != self.inventory_id
            || manifest_digest(&self.inventory.manifest) != self.manifest_id
            || self.inventory.manifest.deploy_id != self.upload_id
            || self.inventory.manifest.version != 1
            || deploy_core::validate_site(&self.inventory.manifest.site).is_err()
            || self.received.iter().chain(&self.missing_files).any(|f| f.size > MAX_SAFE_INTEGER || deploy_core::validate_digest(&f.sha256).is_err() || deploy_core::validate_relative_path(&f.path).is_err())
            || self.inventory.manifest.branch != self.branch
            || self.provider.len() != self.inventory.cdn_blobs.len()
            || self.inventory.cdn_blobs.iter().zip(&self.provider).any(|(b, p)| {
                !keys.insert(&b.key)
                    || !ids.insert(&b.entry_id)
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
        {
            return Err(PushError::new("takeoffd", "invalid upload inventory"));
        }
        Ok(())
    }
    pub fn validate_publication(&self, p: &Publication) -> Result<(), PushError> {
        if self.state != "completed" {
            return Err(PushError::new("takeoffd", "publication before completion"));
        }
        p.validate(&PublicationExpectation {
            operation_id: &self.operation_id,
            deploy_id: &self.upload_id,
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
struct WebsiteBranch { name: String, url: String }
impl Website {
    fn url(&self, site: &str, branch: &str) -> Result<String, PushError> {
        let value = if branch == self.default_branch {
            Some(self.live_url.as_str())
        } else {
            self.branches.iter().find(|b| b.name == branch).map(|b| b.url.as_str())
        }.ok_or_else(|| PushError::new("website", "no authoritative URL for selected branch"))?;
        let url = reqwest::Url::parse(value)
            .map_err(|_| PushError::new("website", "invalid authoritative live URL"))?;
        if self.slug != site || !matches!(url.scheme(), "https" | "http")
            || url.host_str().is_none() || !url.username().is_empty() || url.password().is_some()
            || value.chars().any(char::is_control)
        {
            return Err(PushError::new("website", "invalid authoritative website metadata"));
        }
        Ok(value.to_owned())
    }
}
struct UploadTimings {
    plan: Duration,
    plan_server_timing: Option<String>,
    upload_files: Duration,
    upload_cdn: Duration,
}
struct PushTimings {
    scan: Duration,
    website: Duration,
    website_server_timing: Option<String>,
    create: Duration,
    create_server_timing: Option<String>,
    upload: UploadTimings,
    finalize: Duration,
    finalize_polls: usize,
    finalize_sleep: Duration,
    finalize_server_timing: Option<String>,
    finalize_poll_server_timing: Option<String>,
    total: Duration,
}
impl PushTimings {
    fn format(&self) -> String {
        fn ms(duration: Duration) -> f64 {
            duration.as_secs_f64() * 1000.0
        }
        fn push_line(out: &mut String, name: &str, duration: Duration, header: Option<&str>) {
            match header {
                Some(header) => {
                    let _ = writeln!(out, "  {name}: {:.1} [server-timing: {header}]", ms(duration));
                }
                None => {
                    let _ = writeln!(out, "  {name}: {:.1}", ms(duration));
                }
            }
        }
        let mut out = String::from("timings (ms):\n");
        push_line(&mut out, "scan", self.scan, None);
        push_line(
            &mut out,
            "website",
            self.website,
            self.website_server_timing.as_deref(),
        );
        push_line(
            &mut out,
            "create",
            self.create,
            self.create_server_timing.as_deref(),
        );
        push_line(
            &mut out,
            "plan",
            self.upload.plan,
            self.upload.plan_server_timing.as_deref(),
        );
        push_line(&mut out, "upload_files", self.upload.upload_files, None);
        push_line(&mut out, "upload_cdn", self.upload.upload_cdn, None);
        let _ = write!(
            &mut out,
            "  finalize: {:.1} (polls={}, sleep={:.1}ms)",
            ms(self.finalize),
            self.finalize_polls,
            ms(self.finalize_sleep),
        );
        if let Some(header) = self.finalize_server_timing.as_deref() {
            let _ = write!(&mut out, " [server-timing: {header}]");
        }
        if let Some(header) = self.finalize_poll_server_timing.as_deref() {
            let _ = write!(&mut out, " [poll-server-timing: {header}]");
        }
        out.push('\n');
        push_line(&mut out, "total", self.total, None);
        out
    }
}
pub(crate) fn push(
    directory: &Path,
    endpoint: &Endpoint<'_>,
    options: &PushOptions,
    request: &UploadRequest,
    scan_elapsed: Duration,
    total_started: Instant,
) -> Result<PushSummary, PushError> {
    let client = endpoint::client()?;
    // Resolve output metadata before creating any upload/publication mutation.
    let website_started = Instant::now();
    let website_reply = endpoint::json_reply::<Website>(endpoint.get(&client, ""))?;
    let website_elapsed = website_started.elapsed();
    let website = website_reply.value;
    let live_url = website.url(endpoint.site, &options.branch)?;
    let create_started = Instant::now();
    let create_reply =
        endpoint::json_reply::<View>(endpoint.post(&client, "uploads").json(request))?;
    let create_elapsed = create_started.elapsed();
    let initial = create_reply.value;
    initial.validate(None, Some((endpoint.site, request)))?;
    if initial.website_id != website.id {
        return Err(outcomes::unresolved(&endpoint.options, &initial, "website identity mismatch"));
    }
    let (uploaded, reused, upload_timings) =
        push_upload(directory, endpoint, options, request, &client, &initial)
            .map_err(|error| outcomes::unresolved(&endpoint.options, &initial, &error.to_string()))?;
    let finalize_started = Instant::now();
    let finalize = outcomes::mutate_timed(&client, endpoint, &initial, "/finalize")?;
    let finalize_elapsed = finalize_started.elapsed();
    if options.timings {
        let report = PushTimings {
            scan: scan_elapsed,
            website: website_elapsed,
            website_server_timing: website_reply.server_timing,
            create: create_elapsed,
            create_server_timing: create_reply.server_timing,
            upload: upload_timings,
            finalize: finalize_elapsed,
            finalize_polls: finalize.polls,
            finalize_sleep: finalize.sleep,
            finalize_server_timing: finalize.server_timing,
            finalize_poll_server_timing: finalize.poll_server_timing,
            total: total_started.elapsed(),
        };
        eprint!("{}", report.format());
    }
    Ok(PushSummary {
        upload_id: initial.upload_id,
        operation_id: initial.operation_id,
        site: endpoint.site.to_owned(),
        branch: initial.branch,
        release_id: finalize
            .publication
            .release_id
            .expect("validated succeeded release"),
        live_url,
        cdn_uploaded: uploaded,
        cdn_reused: reused,
    })
}
fn push_upload(
    directory: &Path,
    endpoint: &Endpoint<'_>,
    options: &PushOptions,
    request: &UploadRequest,
    client: &reqwest::blocking::Client,
    initial: &View,
) -> Result<(usize, usize, UploadTimings), PushError> {
    let plan_started = Instant::now();
    let plan_reply = endpoint::json_reply::<View>(endpoint.post(client, &initial.route("/plan")))?;
    let plan_elapsed = plan_started.elapsed();
    let plan = plan_reply.value;
    plan.validate(Some(initial), Some((endpoint.site, request)))?;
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
    transfer::parallel(client, endpoint, directory, &jobs, options.concurrency)?;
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
            transfer::parallel(client, endpoint, directory, &jobs, options.concurrency)?;
            // Completion is same-identity and idempotent in the daemon, never provider URLs.
            endpoint::empty(endpoint.post(client, &format!("{route}/complete")))?;
        }
    }
    let upload_cdn = cdn_started.elapsed();
    Ok((
        uploaded,
        reused,
        UploadTimings {
            plan: plan_elapsed,
            plan_server_timing: plan_reply.server_timing,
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
