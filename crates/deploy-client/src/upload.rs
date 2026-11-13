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
    transfer::{inventory_digest, manifest_digest, Inventory, PART_BYTES},
};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct View {
    pub version: u64,
    pub upload_id: String,
    pub operation_id: String,
    pub inventory_id: String,
    pub manifest_id: String,
    pub website_id: u64,
    pub target: String,
    pub expected_generation: u64,
    pub state: String,
    pub expires_at: String,
    pub reserved_bytes: u64,
    pub received: Vec<UploadFile>,
    pub missing_files: Vec<UploadFile>,
    pub inventory: Inventory,
    pub provider: Vec<Value>,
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
                || self.target != old.target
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
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if self.inventory.manifest != expected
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
            || self.reserved_bytes > MAX_SAFE_INTEGER
        {
            return Err(PushError::new("takeoffd", "invalid upload identity"));
        }
        Ok(())
    }
    fn validate_inventory(&self) -> Result<(), PushError> {
        if self.expires_at.is_empty()
            || !matches!(
                self.state.as_str(),
                "uploading" | "cancelled" | "expired" | "finalizing" | "completed"
            )
            || inventory_digest(&self.inventory) != self.inventory_id
            || manifest_digest(&self.inventory.manifest) != self.manifest_id
            || self.inventory.manifest.deploy_id != self.upload_id
            || self.inventory.manifest.target != self.target
            || self.provider.len() != self.inventory.cdn_blobs.len()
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
            target: &self.target,
            manifest_id: &self.manifest_id,
            expected_generation: self.expected_generation,
            manifest: &self.inventory.manifest,
        })
        .map_err(|_| PushError::new("takeoffd", "invalid publication identity or outcome"))
    }
}
pub(crate) fn push(
    directory: &Path,
    endpoint: &Endpoint<'_>,
    options: &PushOptions,
    request: &UploadRequest,
) -> Result<PushSummary, PushError> {
    let client = endpoint::client()?;
    let initial: View = endpoint::json(endpoint.post(&client, "uploads").json(request))?;
    initial.validate(None, Some((endpoint.site, request)))?;
    eprintln!(
        "upload_id: {}; operation_id: {}; manifest_id: {}; {}",
        initial.upload_id,
        initial.operation_id,
        initial.manifest_id,
        outcomes::hint(&endpoint.options, &initial)
    );
    let plan: View = endpoint::json(endpoint.post(&client, &initial.route("/plan")))?;
    plan.validate(Some(&initial), Some((endpoint.site, request)))?;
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
            digest: &file.sha256,
        });
    }
    transfer::parallel(&client, endpoint, directory, &jobs, options.concurrency)?;
    let mut parts = 0;
    let mut keys = BTreeSet::new();
    for (i, blob) in plan.inventory.cdn_blobs.iter().enumerate() {
        if !keys.insert(&blob.key) || plan.provider[i]["state"] == "verified" {
            continue;
        }
        let route = format!("{}/assets/{i}", plan.route(""));
        if blob.parts_sha256.is_empty() {
            transfer::send(
                &client,
                endpoint,
                directory,
                &Slice {
                    path: &blob.path,
                    route: format!("{route}/single"),
                    offset: 0,
                    length: blob.size,
                    size: blob.size,
                    digest: &blob.sha256,
                },
            )?;
        } else {
            let jobs = blob
                .parts_sha256
                .iter()
                .enumerate()
                .filter(|(n, _)| {
                    plan.provider[i]["etags"]
                        .get(*n)
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                })
                .map(|(n, digest)| Slice {
                    path: &blob.path,
                    route: format!("{route}/parts/{}", n + 1),
                    offset: n as u64 * PART_BYTES,
                    length: PART_BYTES.min(blob.size - n as u64 * PART_BYTES),
                    size: blob.size,
                    digest,
                })
                .collect::<Vec<_>>();
            transfer::parallel(&client, endpoint, directory, &jobs, options.concurrency)?;
            parts += jobs.len();
            // Completion is same-identity and idempotent in the daemon, never provider URLs.
            endpoint::empty(endpoint.post(&client, &format!("{route}/complete")))?;
        }
    }
    outcomes::mutate(&client, endpoint, &initial, "/finalize")?;
    Ok(PushSummary {
        site_files: request.files.len(),
        site_blobs_uploaded: plan.missing_files.len(),
        cdn_assets: plan.inventory.manifest.assets.len(),
        multipart_parts: parts,
        upload_id: initial.upload_id,
        operation_id: initial.operation_id,
    })
}
