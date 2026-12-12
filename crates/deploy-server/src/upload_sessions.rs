//! Revision-1 transfer state only. Startup rejects incompatible records globally;
//! inspect and archive old records byte-for-byte outside the active transfer root
//! with writers stopped. Never reinterpret old inventories or store bearer tokens.
use crate::{
    boundary_error::{Error, Result},
    limits::Limits,
    storage,
};
use deploy_core::transfer::{inventory_digest, manifest_digest, prepare_inventory, Inventory};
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
    uuid::Uuid::parse_str(id).is_ok_and(|u| u.get_version_num() == 4 && u.to_string() == id)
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_digest: Option<String>,
    pub user_id: u64,
    pub website_id: u64,
    pub website: String,
    pub branch: String,
    pub expected_generation: u64,
    pub storage_policy: StoragePolicy,
}
impl Binding {
    pub fn check(&self, a: &Authorization, action: Action) -> Result<()> {
        if self.user_id != a.user_id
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
    pub uploads: Semaphore,
    pub limits: Limits,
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
    pub async fn create(
        &self,
        website: &str,
        mut request: UploadRequest,
        authorization: Authorization,
        intent_digest: Option<String>,
        upload_id: String,
        bytes: u64,
    ) -> Result<Arc<Session>> {
        let reserved_bytes = bytes.checked_mul(2).ok_or_else(Error::limit)?;
        let mut entries = self.entries.lock().await;
        let mut occupied = 0u64;
        let mut pending = 0;
        for session in entries.values() {
            let (bytes, cleaned) = *session.charge.lock().unwrap();
            occupied = occupied.checked_add(bytes).ok_or_else(Error::limit)?;
            pending += usize::from(!cleaned);
        }
        if reserved_bytes > self.limits.max_temporary_bytes.saturating_sub(occupied)
            || pending >= self.limits.max_pending_plans
        {
            return Err(Error::limit());
        }
        let inventory = prepare_inventory(
            website,
            &upload_id,
            &mut request,
            &authorization.storage_policy,
        )
        .map_err(|_| Error::invalid())?;
        let provider = inventory
            .cdn_blobs
            .iter()
            .map(|_| crate::provider_transfers::Operation::default())
            .collect();
        let record = Record {
            version: 1,
            upload_id: upload_id.clone(),
            operation_id: uuid(),
            submission_started: false,
            inventory_id: inventory_digest(&inventory),
            manifest_id: manifest_digest(&inventory.manifest),
            build_identity: crate::build_paths::allocate(&self.sites, website, &upload_id)?,
            binding: Binding {
                intent_digest,
                user_id: authorization.user_id,
                website_id: authorization.website_id,
                website: website.into(),
                branch: request.branch.clone(),
                expected_generation: authorization.expected_generation,
                storage_policy: authorization.storage_policy,
            },
            request,
            expires_at: now()
                .checked_add(self.limits.plan_ttl_seconds)
                .filter(|n| *n <= 253402300799)
                .ok_or_else(Error::limit)?,
            state: UploadState::Uploading,
            reserved_bytes,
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
