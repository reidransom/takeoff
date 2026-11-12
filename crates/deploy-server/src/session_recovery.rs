//! Restore durable transfer evidence before accepting new reservations.
use crate::{
    limits::Limits,
    storage,
    upload_sessions::{now, save, valid_uuid, Record, Session, Sessions, UploadState},
};
use deploy_core::{
    boundary::*,
    transfer::{inventory_digest, prepare_inventory},
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    sync::Arc,
};
use tokio::sync::{watch, Mutex, RwLock, Semaphore};

fn physical_bytes(root: &File) -> io::Result<u64> {
    storage::inventory(root)?
        .iter()
        .try_fold(0u64, |bytes, path| {
            bytes
                .checked_add(storage::read(root, path)?.metadata()?.len())
                .ok_or_else(|| io::Error::other("byte count overflow"))
        })
}
fn load(root: &File, id: &str, limits: &Limits) -> io::Result<Option<(File, Record)>> {
    if !valid_uuid(id) {
        return Err(io::Error::other("invalid session directory"));
    }
    let directory = storage::open_directory(root, id)?;
    let metadata = match storage::read(&directory, "record.json") {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Unbound anonymous metadata attempts cannot have accepted bytes.
            if !storage::directories(&directory)?.is_empty()
                || storage::inventory(&directory)?
                    .iter()
                    .any(|p| !valid_uuid(p))
            {
                return Err(io::Error::other(
                    "unbound session contains payload evidence",
                ));
            }
            storage::remove_tree(root, id)?;
            root.sync_all()?;
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let maximum = limits
        .max_manifest_bytes
        .saturating_mul(4)
        .saturating_add(65536);
    let mut bytes = Vec::new();
    metadata.take(maximum as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(io::Error::other("oversized session record"));
    }
    let mut record: Record = strict_json(&bytes).map_err(io::Error::other)?;
    validate_record(id, &mut record).map_err(io::Error::other)?;
    Ok(Some((directory, record)))
}
fn account(directory: &File, staging: &File, record: &mut Record) -> io::Result<()> {
    let mut physical = 0u64;
    for path in ["payload", "spool", "handoff-work"] {
        match storage::open_directory(directory, path) {
            Ok(dir) => {
                physical = physical
                    .checked_add(physical_bytes(&dir)?)
                    .ok_or_else(|| io::Error::other("byte count overflow"))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    match storage::open_directory(staging, &record.upload_id) {
        Ok(dir) => {
            if !matches!(
                record.state,
                UploadState::Finalizing | UploadState::Held | UploadState::Released
            ) {
                return Err(io::Error::other("unbound handoff evidence"));
            }
            physical = physical
                .checked_add(physical_bytes(&dir)?)
                .ok_or_else(|| io::Error::other("byte count overflow"))?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound && record.state != UploadState::Held => {}
        Err(e) => return Err(e),
    }
    if physical > 0 {
        let bytes = validate_upload(&record.binding.website, &mut record.request)
            .map_err(io::Error::other)?;
        record.reserved_bytes = record
            .reserved_bytes
            .max(physical)
            .max(bytes.saturating_mul(2).saturating_add(record.handoff_bytes));
        record.cleanup_complete = false;
    }
    Ok(())
}
impl Sessions {
    pub fn open(root: &File, limits: Limits, service_id: &str) -> io::Result<Self> {
        let staging = storage::subdirectory(root, "staging")?;
        let root = storage::subdirectory(root, "sessions")?;
        let mut entries = BTreeMap::new();
        for id in storage::directories(&root)? {
            let Some((directory, mut record)) = load(&root, &id, &limits)? else {
                continue;
            };
            if record.binding.service_id != service_id {
                return Err(io::Error::other(
                    "stored sessions belong to another service identity",
                ));
            }
            account(&directory, &staging, &mut record)?;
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
            staging,
            service_id: service_id.into(),
            entries: Mutex::new(entries),
            uploads: Semaphore::new(limits.max_concurrent_uploads),
            limits,
        })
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
        || !record.hooks.valid()
        || record.submission_started
            && !matches!(record.state, UploadState::Held | UploadState::Released)
        || matches!(
            record.state,
            UploadState::Finalizing | UploadState::Held | UploadState::Released
        ) && !record.hooks.post_files
        || b.user_id == 0
        || b.website_id == 0
        || b.target != record.request.target
        || record.reserved_bytes > MAX_SAFE_INTEGER
    {
        return Err("invalid stored session binding");
    }
    let bytes =
        validate_upload(&b.website, &mut record.request).map_err(|_| "invalid stored inventory")?;
    let inventory = prepare_inventory(&b.website, id, &mut record.request, &b.storage_policy)
        .map_err(|_| "invalid stored provider inventory")?;
    if record.inventory != inventory
        || record.inventory_id != inventory_digest(&inventory)
        || record.provider.len() != inventory.cdn_blobs.len()
        || record
            .provider
            .iter()
            .zip(&inventory.cdn_blobs)
            .any(|(op, blob)| !op.valid(blob))
        || !record.cleanup_complete
            && record.reserved_bytes < bytes.saturating_mul(2).saturating_add(record.handoff_bytes)
    {
        return Err("invalid stored reservation or inventory");
    }
    Ok(())
}
