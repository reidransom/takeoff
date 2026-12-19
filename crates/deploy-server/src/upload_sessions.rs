//! Revision-1 transfer state only. Startup rejects incompatible records globally;
//! inspect and archive old records byte-for-byte outside the active transfer root
//! with writers stopped. Never reinterpret old inventories or store bearer tokens.
use crate::{
    boundary_error::{Error, Result},
    limits::Limits,
    storage,
};
use deploy_core::transfer::{
    inventory_digest, manifest_digest, multipart_count, prepare_inventory, Inventory,
};
use deploy_core::{boundary::*, hash_reader};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::Write,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{watch, Mutex, RwLock, Semaphore};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_secs()
}
pub fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub fn valid_uuid(id: &str) -> bool {
    deploy_core::publication::canonical_uuid(id)
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadState {
    Uploading,
    Cancelled,
    Expired,
    Finalizing,
    Completed,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    #[serde(deserialize_with = "required_nullable")]
    pub grant_id: Option<String>,
    pub user_id: u64,
    pub website_id: u64,
    pub website: String,
    pub branch: String,
    pub expected_generation: u64,
    pub storage_policy: StoragePolicy,
}
impl From<Authorization> for Binding {
    fn from(a: Authorization) -> Self {
        Self {
            grant_id: a.grant_id,
            user_id: a.user_id,
            website_id: a.website_id,
            website: a.website,
            branch: a.branch,
            expected_generation: a.expected_generation,
            storage_policy: a.storage_policy,
        }
    }
}
impl Binding {
    pub fn check(&self, a: &Authorization, action: Action) -> Result<()> {
        if self.grant_id != a.grant_id
            || self.user_id != a.user_id
            || self.website_id != a.website_id
            || self.website != a.website
            || self.branch != a.branch
            || a.action != action
        {
            return Err(Error::missing());
        }
        // Recovery reconciles the original publication in Dash, which alone
        // decides whether a newer generation conflicts or is this operation.
        if matches!(action, Action::Upload | Action::Publish)
            && self.expected_generation != a.expected_generation
        {
            return Err(Error::conflict("generation_conflict"));
        }
        if action != Action::Inspect && self.storage_policy != a.storage_policy {
            return Err(Error::conflict("policy_changed"));
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub version: u64,
    pub upload_id: String,
    pub operation_id: String,
    pub submission_started: bool,
    pub inventory_id: String,
    pub manifest_id: String,
    pub build_identity: crate::build_paths::BuildIdentity,
    pub binding: Binding,
    pub request: UploadRequest,
    pub expires_at: u64,
    pub state: UploadState,
    pub reserved_bytes: u64,
    pub metadata_bytes: u64,
    pub cleanup_complete: bool,
    pub inventory: Inventory,
    pub provider: Vec<crate::provider_transfers::Operation>,
    // Transient operation decisions: restarting an interrupted session may recheck.
    #[serde(skip)]
    pub planned_provider_keys: HashSet<String>,
}
pub struct Session {
    pub root: File,
    pub sites: File,
    pub build_identity: crate::build_paths::BuildIdentity,
    pub binding: Binding,
    pub upload_id: String,
    pub(crate) asset_indices: HashMap<String, usize>,
    pub record: RwLock<Record>,
    pub(crate) active_writes: RwLock<()>,
    pub closed: watch::Sender<bool>,
    pub(crate) charge: std::sync::Mutex<(u64, bool)>,
}
pub struct Sessions {
    pub(crate) root: File,
    pub sites: File,
    pub entries: Mutex<BTreeMap<String, Arc<Session>>>,
    pub(crate) claiming: std::sync::Mutex<Usage>,
    pub uploads: Semaphore,
    pub limits: Limits,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Usage {
    bytes: u64,
    pending: usize,
}

/// Reserve space before spending a grant. Dropping a disconnected or failed
/// claim releases its quota without having to await the sessions lock.
pub(crate) struct Reservation<'a> {
    claiming: &'a std::sync::Mutex<Usage>,
    bytes: u64,
    expires_at: u64,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut claiming = self.claiming.lock().unwrap();
        claiming.bytes -= self.bytes;
        claiming.pending -= 1;
    }
}

pub(crate) fn record_limit(limits: &Limits) -> usize {
    limits
        .max_manifest_bytes
        .saturating_mul(4)
        .saturating_add(65536)
}

/// Check the recovery reader's budget before claiming a grant. The fixed
/// fields, UUIDs, digests and counters in Record take less than 1 KiB.
pub(crate) fn plan_inventory(
    limits: &Limits,
    id: &str,
    request: &mut UploadRequest,
    plan: &Authorization,
) -> Result<Inventory> {
    let mut budget = record_limit(limits).saturating_sub(1024);
    for blob in &request.cdn_blobs {
        // Allow the largest future Operation, including its JSON delimiters.
        // Non-control upload IDs and ETags can double in length when escaped.
        let parts = multipart_count(blob.size) as usize;
        let receipt = if parts == 0 {
            80
        } else {
            128 + 2 * 1024 + parts * (2 * 256 + 3)
        };
        budget = budget.checked_sub(receipt).ok_or_else(Error::limit)?;
    }
    // Each URL occurs in both the manifest and the asset entry. Bound this
    // expansion before materializing copies of a potentially long prefix.
    let policy = &plan.storage_policy;
    let prefixes =
        2 * policy.cdn_base_url.len() + policy.bucket_key_prefix.as_ref().map_or(0, String::len);
    if prefixes.saturating_mul(request.cdn_blobs.len()) > budget {
        return Err(Error::limit());
    }
    let inventory =
        prepare_inventory(&plan.website, id, request, policy).map_err(|_| Error::invalid())?;
    let payload = serde_json::to_vec(&(request, &inventory, plan)).map_err(Error::storage)?;
    if payload.len() > budget {
        return Err(Error::limit());
    }
    Ok(inventory)
}

pub(crate) fn asset_indices(inventory: &Inventory) -> HashMap<String, usize> {
    inventory
        .cdn_blobs
        .iter()
        .enumerate()
        .map(|(index, blob)| (blob.entry_id.clone(), index))
        .collect()
}
#[cfg(test)]
fn save_counts() -> &'static std::sync::Mutex<HashMap<String, u64>> {
    static COUNTS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, u64>>> =
        std::sync::OnceLock::new();
    COUNTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) fn save_count(upload_id: &str) -> u64 {
    save_counts()
        .lock()
        .unwrap()
        .get(upload_id)
        .copied()
        .unwrap_or(0)
}

pub(crate) fn save(root: &File, record: &Record) -> std::io::Result<()> {
    let mut temporary = storage::Temporary::new(root)?;
    serde_json::to_writer(&mut temporary.file, record)?;
    temporary.file.flush()?;
    temporary.install(root, "record.json")?;
    #[cfg(test)]
    {
        // Temporary session directories can reuse inodes across tests.
        let mut counts = save_counts().lock().unwrap();
        if let Some(count) = counts.get_mut(&record.upload_id) {
            *count += 1;
        } else {
            counts.insert(record.upload_id.clone(), 1);
        }
    }
    Ok(())
}
impl Sessions {
    // All increases, including build metadata, are serialized by entries.
    // Cancellation and cleanup can only reduce the total while we hold it.
    fn usage(&self, entries: &BTreeMap<String, Arc<Session>>) -> Result<Usage> {
        let mut usage = *self.claiming.lock().unwrap();
        for session in entries.values() {
            let (bytes, cleaned) = *session.charge.lock().unwrap();
            usage.bytes = usage.bytes.checked_add(bytes).ok_or_else(Error::limit)?;
            usage.pending += usize::from(!cleaned);
        }
        Ok(usage)
    }
    pub(crate) fn occupied_bytes(&self, entries: &BTreeMap<String, Arc<Session>>) -> Result<u64> {
        Ok(self.usage(entries)?.bytes)
    }
    pub(crate) async fn reserve(&self, bytes: u64) -> Result<Reservation<'_>> {
        let entries = self.entries.lock().await;
        let usage = self.usage(&entries)?;
        if bytes > self.limits.max_temporary_bytes.saturating_sub(usage.bytes)
            || usage.pending >= self.limits.max_pending_plans
        {
            return Err(Error::limit());
        }
        let expires_at = now()
            .checked_add(self.limits.plan_ttl_seconds)
            .filter(|n| *n <= 253402300799)
            .ok_or_else(Error::limit)?;
        let mut claiming = self.claiming.lock().unwrap();
        claiming.bytes += bytes;
        claiming.pending += 1;
        Ok(Reservation {
            claiming: &self.claiming,
            bytes,
            expires_at,
        })
    }
    pub(crate) async fn create(
        &self,
        reservation: Reservation<'_>,
        request: UploadRequest,
        inventory: Inventory,
        authorization: Authorization,
    ) -> Result<Arc<Session>> {
        let upload_id = inventory.manifest.upload_id.clone();
        let provider = inventory
            .cdn_blobs
            .iter()
            .map(|_| crate::provider_transfers::Operation::default())
            .collect();
        let inventory_id = inventory_digest(&inventory);
        let manifest_id = manifest_digest(&inventory.manifest);
        let mut entries = self.entries.lock().await;
        crate::dash_authorization::expiry(authorization.token_expires_at.as_deref())?;
        if reservation.expires_at <= now() {
            return Err(Error::expired());
        }
        if entries.contains_key(&upload_id)
            || authorization.grant_id.is_some()
                && entries
                    .values()
                    .any(|s| s.binding.grant_id == authorization.grant_id)
        {
            return Err(Error::conflict("identity_conflict"));
        }
        let record = Record {
            version: 1,
            upload_id: upload_id.clone(),
            operation_id: uuid(),
            submission_started: false,
            inventory_id,
            manifest_id,
            build_identity: crate::build_paths::allocate(
                &self.sites,
                &authorization.website,
                &upload_id,
            )?,
            binding: Binding::from(authorization),
            request,
            expires_at: reservation.expires_at,
            state: UploadState::Uploading,
            reserved_bytes: reservation.bytes,
            metadata_bytes: 0,
            cleanup_complete: false,
            inventory,
            provider,
            planned_provider_keys: HashSet::new(),
        };
        let root = storage::subdirectory(&self.root, &upload_id).map_err(Error::storage)?;
        // Persist identity before accepting any build bytes.
        save(&root, &record).map_err(Error::storage)?;
        let (closed, _) = watch::channel(false);
        let session = Arc::new(Session {
            root,
            sites: self.sites.try_clone().map_err(Error::storage)?,
            build_identity: record.build_identity,
            binding: record.binding.clone(),
            upload_id: record.upload_id.clone(),
            asset_indices: asset_indices(&record.inventory),
            charge: std::sync::Mutex::new((record.reserved_bytes, record.cleanup_complete)),
            record: RwLock::new(record),
            active_writes: RwLock::new(()),
            closed,
        });
        entries.insert(upload_id, session.clone());
        drop(reservation);
        Ok(session)
    }
    pub async fn get(&self, website: &str, id: &str) -> Result<Arc<Session>> {
        if !valid_uuid(id) {
            return Err(Error::missing());
        }
        let session = self
            .entries
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(Error::missing)?;
        if session.binding.website != website {
            return Err(Error::missing());
        }
        Ok(session)
    }
}
impl Session {
    pub fn build(&self) -> Result<File> {
        crate::build_paths::open(
            &self.sites,
            &self.binding.website,
            &self.upload_id,
            self.build_identity,
        )
        .map_err(Error::storage)
    }
    pub fn open(&self, record: &Record) -> Result<()> {
        if *self.closed.borrow()
            || record.expires_at <= now()
            || record.state != UploadState::Uploading
        {
            return Err(Error::expired());
        }
        Ok(())
    }
    pub async fn stopped(&self, expires_at: u64) {
        let mut closed = self.closed.subscribe();
        if *closed.borrow() {
            return;
        }
        tokio::select! {_ = closed.changed() => {}, _ = tokio::time::sleep(std::time::Duration::from_secs(expires_at.saturating_sub(now()))) => {}}
    }
    pub fn received(&self, record: &Record) -> Result<Vec<UploadFile>> {
        let mut received = Vec::new();
        let payload = match self.build() {
            Ok(payload) => payload,
            Err(_) if record.cleanup_complete => return Ok(received),
            Err(error) => return Err(error),
        };
        for f in &record.request.files {
            match storage::read(&payload, &file_path(f)) {
                Ok(file) => {
                    if hash_reader(file).map_err(Error::storage)? != (f.size, f.sha256.clone()) {
                        return Err(Error::new(
                            axum::http::StatusCode::CONFLICT,
                            "integrity_failed",
                            "transfer",
                            "Stored upload failed integrity verification",
                        ));
                    }
                    received.push(f.clone());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::storage(e)),
            }
        }
        Ok(received)
    }
}
pub fn file_path(f: &UploadFile) -> String {
    match f.role {
        FileRole::Public => format!("public/{}", f.path),
        FileRole::Private => f.path.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_accounts_for_derived_urls_and_future_multipart_receipts() {
        let limits = Limits {
            max_manifest_bytes: 2048,
            ..Default::default()
        };
        let mut request: UploadRequest = serde_json::from_value(serde_json::json!({
            "version":1, "branch":"main", "files":[],
            "cdn_blobs":[{"path":"a.bin","size":1,"content_type":"application/octet-stream"}]
        }))
        .unwrap();
        let policy = StoragePolicy {
            environment: "test".into(),
            cdn_base_url: "https://cdn.invalid/public/".into(),
            bucket_key_prefix: Some("example/test/".into()),
        };
        let mut plan = Authorization {
            version: 1,
            action: Action::Plan,
            website: "example".into(),
            website_id: 3,
            user_id: 1,
            branch: "main".into(),
            grant_id: None,
            token_expires_at: None,
            upload_id: None,
            expected_generation: 0,
            policy_fingerprint: policy_fingerprint(&policy),
            storage_policy: policy,
        };
        let id = uuid();
        assert!(plan_inventory(&limits, &id, &mut request, &plan).is_ok());
        request.cdn_blobs[0].size = 200 * deploy_core::transfer::PART_BYTES;
        assert_eq!(
            plan_inventory(&limits, &id, &mut request, &plan)
                .unwrap_err()
                .body
                .code,
            "upload_limit"
        );
        request.cdn_blobs[0].size = 1;
        plan.storage_policy.cdn_base_url = format!("https://cdn.invalid/{}/", "a".repeat(40_000));
        plan.policy_fingerprint = policy_fingerprint(&plan.storage_policy);
        assert_eq!(
            plan_inventory(&limits, &id, &mut request, &plan)
                .unwrap_err()
                .body
                .code,
            "upload_limit"
        );
    }

    #[tokio::test]
    async fn outstanding_claims_reserve_capacity_without_exposing_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let root = storage::directory(temp.path()).unwrap();
        let sites = storage::subdirectory(&root, "sites").unwrap();
        let limits = Limits {
            max_temporary_bytes: 12,
            max_pending_plans: 2,
            ..Default::default()
        };
        let sessions = Sessions::open(&root, &sites, limits).unwrap();
        let first = sessions.reserve(8).await.unwrap();
        {
            let entries = sessions.entries.try_lock().unwrap();
            assert!(entries.is_empty());
            assert_eq!(sessions.occupied_bytes(&entries).unwrap(), 8);
        }
        assert!(sessions.reserve(5).await.is_err());
        let second = sessions.reserve(4).await.unwrap();
        assert!(sessions.reserve(0).await.is_err());
        drop(first);
        assert!(sessions.reserve(8).await.is_ok());
        drop(second);
        assert!(sessions.reserve(12).await.is_ok());
        assert!(storage::directories(&sessions.root).unwrap().is_empty());
        assert!(storage::directories(&sites).unwrap().is_empty());
    }
}
