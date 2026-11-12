//! Transfer state only. Dash publication state and bearer credentials never live here.
use crate::{
    boundary_error::{Error, Result},
    plans::Limits,
    storage,
};
use deploy_core::{boundary::*, hash_reader};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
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
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub user_id: u64,
    pub website_id: u64,
    pub website: String,
    pub target: String,
    pub expected_generation: u64,
    pub storage_policy: StoragePolicy,
    pub service_id: String,
}
impl Binding {
    pub fn check(&self, a: &Authorization, action: Action) -> Result<()> {
        if self.user_id != a.user_id
            || self.website_id != a.website_id
            || self.website != a.website
            || self.target != a.target
        {
            return Err(Error::missing());
        }
        if action != Action::Inspect {
            if self.expected_generation != a.expected_generation {
                return Err(Error::conflict("generation_conflict"));
            }
            if self.storage_policy != a.storage_policy {
                return Err(Error::conflict("policy_changed"));
            }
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
    pub site_ready_event_id: String,
    pub inventory_id: String,
    pub binding: Binding,
    pub request: UploadRequest,
    pub expires_at: u64,
    pub state: UploadState,
    pub reserved_bytes: u64,
    pub cleanup_complete: bool,
}
pub struct Session {
    pub root: File,
    pub binding: Binding,
    pub upload_id: String,
    pub record: RwLock<Record>,
    pub closed: watch::Sender<bool>,
    charge: std::sync::Mutex<(u64, bool)>,
}
pub struct Sessions {
    root: File,
    service_id: String,
    pub entries: Mutex<BTreeMap<String, Arc<Session>>>,
    pub uploads: Semaphore,
    pub limits: Limits,
}
fn save(root: &File, record: &Record) -> std::io::Result<()> {
    let mut temporary = storage::Temporary::new(root)?;
    serde_json::to_writer(&mut temporary.file, record)?;
    temporary.file.flush()?;
    temporary.install(root, "record.json")
}
fn physical_bytes(root: &File) -> std::io::Result<u64> {
    let mut bytes = 0u64;
    for path in storage::inventory(root)? {
        bytes = bytes
            .checked_add(storage::read(root, &path)?.metadata()?.len())
            .ok_or_else(|| std::io::Error::other("byte count overflow"))?;
    }
    Ok(bytes)
}
impl Sessions {
    pub fn open(root: &File, limits: Limits, service_id: &str) -> std::io::Result<Self> {
        let root = storage::subdirectory(root, "sessions")?;
        let mut entries = BTreeMap::new();
        for id in storage::directories(&root)? {
            if !valid_uuid(&id) {
                return Err(std::io::Error::other("invalid session directory"));
            }
            let directory = storage::open_directory(&root, &id)?;
            let mut bytes = Vec::new();
            let metadata = match storage::read(&directory, "record.json") {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // A crash before the first metadata rename cannot have
                    // accepted payload. Only empty/anonymous-metadata attempts
                    // are ours to discard; all other evidence fails closed.
                    if !storage::directories(&directory)?.is_empty()
                        || storage::inventory(&directory)?
                            .iter()
                            .any(|p| !valid_uuid(p))
                    {
                        return Err(std::io::Error::other(
                            "unbound session contains payload evidence",
                        ));
                    }
                    storage::remove_tree(&root, &id)?;
                    root.sync_all()?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            metadata
                .take(limits.max_manifest_bytes as u64 + 65537)
                .read_to_end(&mut bytes)?;
            if bytes.len() > limits.max_manifest_bytes + 65536 {
                return Err(std::io::Error::other("oversized session record"));
            }
            let mut record: Record = strict_json(&bytes).map_err(std::io::Error::other)?;
            validate_record(&id, &mut record).map_err(std::io::Error::other)?;
            if record.binding.service_id != service_id {
                return Err(std::io::Error::other(
                    "stored sessions belong to another service identity",
                ));
            }
            // Account physical leftovers even if a crash interrupted cleanup or
            // the atomic write installation. Never infer free space from state.
            match storage::open_directory(&directory, "payload") {
                Ok(payload) => {
                    let reserved = record
                        .request
                        .files
                        .iter()
                        .map(|f| f.size)
                        .sum::<u64>()
                        .saturating_mul(2);
                    record.reserved_bytes = record
                        .reserved_bytes
                        .max(reserved)
                        .max(physical_bytes(&payload)?);
                    record.cleanup_complete = false;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            save(&directory, &record)?;
            let (closed, _) = watch::channel(
                record.state != UploadState::Uploading || record.expires_at <= now(),
            );
            entries.insert(
                id,
                Arc::new(Session {
                    root: directory,
                    binding: record.binding.clone(),
                    upload_id: record.upload_id.clone(),
                    charge: std::sync::Mutex::new((record.reserved_bytes, record.cleanup_complete)),
                    record: RwLock::new(record),
                    closed,
                }),
            );
        }
        Ok(Self {
            root,
            service_id: service_id.into(),
            entries: Mutex::new(entries),
            uploads: Semaphore::new(limits.max_concurrent_uploads),
            limits,
        })
    }
    pub async fn create(
        &self,
        website: &str,
        request: UploadRequest,
        authorization: Authorization,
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
        let manifest = upload_manifest(website, &upload_id, &request);
        let record = Record {
            version: 1,
            upload_id: upload_id.clone(),
            operation_id: uuid(),
            site_ready_event_id: uuid(),
            inventory_id: inventory_id(&manifest),
            binding: Binding {
                service_id: self.service_id.clone(),
                user_id: authorization.user_id,
                website_id: authorization.website_id,
                website: website.into(),
                target: request.target.clone(),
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
            cleanup_complete: false,
        };
        let root = storage::subdirectory(&self.root, &upload_id).map_err(Error::storage)?;
        // Commit identity and reservation before any payload directory or bytes.
        save(&root, &record).map_err(Error::storage)?;
        let (closed, _) = watch::channel(false);
        let session = Arc::new(Session {
            root,
            binding: record.binding.clone(),
            upload_id: record.upload_id.clone(),
            charge: std::sync::Mutex::new((record.reserved_bytes, record.cleanup_complete)),
            record: RwLock::new(record),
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
    pub async fn close(&self, session: &Session, state: UploadState) -> Result<()> {
        session.closed.send_replace(true);
        let mut record = session.record.write().await;
        if record.cleanup_complete {
            return Ok(());
        }
        let mut closing = record.clone();
        if closing.state == UploadState::Uploading {
            closing.state = state;
        }
        save(&session.root, &closing).map_err(Error::storage)?;
        *record = closing;
        storage::remove_tree(&session.root, "payload").map_err(Error::storage)?;
        session.root.sync_all().map_err(Error::storage)?;
        let mut cleaned = record.clone();
        cleaned.reserved_bytes = 0;
        cleaned.cleanup_complete = true;
        save(&session.root, &cleaned).map_err(Error::storage)?;
        *session.charge.lock().unwrap() = (0, true);
        *record = cleaned;
        Ok(())
    }
    pub async fn expire(&self) {
        let entries = self
            .entries
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for session in entries {
            let record = session.record.read().await;
            let needs_cleanup = !record.cleanup_complete
                && (record.expires_at <= now() || record.state != UploadState::Uploading);
            drop(record);
            if needs_cleanup {
                let _ = self.close(&session, UploadState::Expired).await;
            }
        }
    }
    pub async fn expiration_worker(&self) {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            interval.tick().await;
            self.expire().await;
        }
    }
}
impl Session {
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
        let payload = match storage::open_directory(&self.root, "payload") {
            Ok(payload) => payload,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(received),
            Err(e) => return Err(Error::storage(e)),
        };
        for f in &record.request.files {
            match storage::read(&payload, &file_path(f)) {
                Ok(file) => {
                    if hash_reader(file).map_err(Error::storage)? != (f.size, f.sha256.clone()) {
                        return Err(Error::new(
                            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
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
        FileRole::Private => format!("private/{}", f.path),
    }
}
fn validate_record(id: &str, record: &mut Record) -> std::result::Result<(), &'static str> {
    let b = &record.binding;
    if record.version != 1
        || record.upload_id != id
        || !valid_uuid(&record.operation_id)
        || !valid_uuid(&record.site_ready_event_id)
        || record.operation_id == id
        || record.site_ready_event_id == id
        || record.operation_id == record.site_ready_event_id
        || b.user_id == 0
        || b.website_id == 0
        || b.target != record.request.target
        || record.reserved_bytes > MAX_SAFE_INTEGER
    {
        return Err("invalid stored session binding");
    }
    let bytes =
        validate_upload(&b.website, &mut record.request).map_err(|_| "invalid stored inventory")?;
    if record.inventory_id != inventory_id(&upload_manifest(&b.website, id, &record.request))
        || !record.cleanup_complete && record.reserved_bytes < bytes.saturating_mul(2)
    {
        return Err("invalid stored reservation or inventory");
    }
    Ok(())
}
