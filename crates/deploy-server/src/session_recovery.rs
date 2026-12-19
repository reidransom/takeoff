//! Restore durable transfer evidence before accepting new reservations.
use crate::{
    limits::Limits,
    storage,
    upload_sessions::{
        asset_indices, now, record_limit, save, valid_uuid, Record, Session, Sessions, UploadState,
    },
};
use deploy_core::{
    boundary::*,
    transfer::{inventory_digest, manifest_digest, prepare_inventory},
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
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let maximum = record_limit(limits);
    let mut bytes = Vec::new();
    metadata
        .take(maximum.saturating_add(1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(io::Error::other("oversized session record"));
    }
    let incompatible = || {
        io::Error::other(
            "incompatible session record: inspect offline and archive byte-for-byte \
             outside the active transfer root",
        )
    };
    // A positional array could otherwise decode as a Binding without an explicit grant_id key.
    let value: serde_json::Value = strict_json(&bytes).map_err(|_| incompatible())?;
    if !value["binding"].is_object() {
        return Err(incompatible());
    }
    let mut record: Record = serde_json::from_value(value).map_err(|_| incompatible())?;
    validate_record(id, &mut record).map_err(io::Error::other)?;
    Ok(Some((directory, record)))
}
fn account(directory: &File, sites: &File, record: &mut Record) -> io::Result<()> {
    let mut physical = 0u64;
    match storage::open_directory(directory, "spool") {
        Ok(spool) => physical = physical_bytes(&spool)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if !record.cleanup_complete && record.state != UploadState::Completed {
        match crate::build_paths::open(
            sites,
            &record.binding.website,
            &record.upload_id,
            record.build_identity,
        ) {
            Ok(build) => {
                physical = physical
                    .checked_add(physical_bytes(&build)?)
                    .ok_or_else(|| io::Error::other("byte count overflow"))?
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && matches!(record.state, UploadState::Cancelled | UploadState::Expired) => {}
            Err(error) => return Err(error),
        }
    }
    if physical > record.reserved_bytes {
        record.reserved_bytes = physical;
        record.cleanup_complete = false;
    }
    Ok(())
}
impl Sessions {
    pub fn open(root: &File, sites: &File, limits: Limits) -> io::Result<Self> {
        let root = storage::subdirectory(root, "sessions")?;
        // Validate every persisted binding before any accounting, rewriting or
        // orphan cleanup. A later incompatible record must leave earlier ones intact.
        let loaded = storage::directories(&root)?
            .into_iter()
            .map(|id| load(&root, &id, &limits).map(|record| (id, record)))
            .collect::<io::Result<Vec<_>>>()?;
        let mut identities = std::collections::BTreeSet::new();
        for (_, loaded) in &loaded {
            if let Some((_, record)) = loaded {
                if !identities.insert(&record.upload_id)
                    || !identities.insert(&record.operation_id)
                    || record
                        .binding
                        .grant_id
                        .as_ref()
                        .is_some_and(|id| !identities.insert(id))
                {
                    return Err(io::Error::other("duplicate stored publication identity"));
                }
            }
        }
        let mut entries = BTreeMap::new();
        for (id, loaded) in loaded {
            let Some((directory, mut record)) = loaded else {
                storage::remove_tree(&root, &id)?;
                root.sync_all()?;
                continue;
            };
            account(&directory, sites, &mut record)?;
            save(&directory, &record)?;
            let (closed, _) = watch::channel(
                record.state != UploadState::Uploading || record.expires_at <= now(),
            );
            entries.insert(
                id,
                Arc::new(Session {
                    root: directory,
                    sites: sites.try_clone()?,
                    build_identity: record.build_identity,
                    binding: record.binding.clone(),
                    upload_id: record.upload_id.clone(),
                    asset_indices: asset_indices(&record.inventory),
                    charge: std::sync::Mutex::new((record.reserved_bytes, record.cleanup_complete)),
                    record: RwLock::new(record),
                    active_writes: RwLock::new(()),
                    closed,
                }),
            );
        }
        Ok(Self {
            root,
            sites: sites.try_clone()?,
            entries: Mutex::new(entries),
            claiming: Default::default(),
            uploads: Semaphore::new(limits.max_concurrent_uploads),
            limits,
        })
    }
}
fn validate_record(id: &str, record: &mut Record) -> std::result::Result<(), &'static str> {
    let b = &record.binding;
    if record.version != 1 {
        return Err("unsupported session revision: inspect offline and archive outside the active transfer root");
    }
    if record.upload_id != id
        || !valid_uuid(&record.operation_id)
        || record.operation_id == id
        || record.submission_started && record.state != UploadState::Completed
        || b.grant_id.as_ref().is_some_and(|id| !valid_uuid(id))
        || b.user_id == 0
        || b.website_id == 0
        || b.user_id > MAX_SAFE_INTEGER
        || b.website_id > MAX_SAFE_INTEGER
        || b.expected_generation > MAX_SAFE_INTEGER
        || record.expires_at > 253402300799
        || record.metadata_bytes > MAX_SAFE_INTEGER
        || record.cleanup_complete && record.reserved_bytes != 0
        || !record
            .request
            .files
            .windows(2)
            .all(|w| w[0].path < w[1].path)
        || !record
            .request
            .cdn_blobs
            .windows(2)
            .all(|w| w[0].path < w[1].path)
        || b.branch != record.request.branch
        || record.reserved_bytes > MAX_SAFE_INTEGER
    {
        return Err("invalid stored session binding");
    }
    crate::dash_authorization::validate_policy(&b.website, &b.storage_policy)
        .map_err(|_| "invalid stored storage policy")?;
    let bytes =
        validate_upload(&b.website, &mut record.request).map_err(|_| "invalid stored inventory")?;
    let inventory = prepare_inventory(&b.website, id, &mut record.request, &b.storage_policy)
        .map_err(|_| "invalid stored provider inventory")?;
    if record.inventory != inventory
        || record.inventory_id != inventory_digest(&inventory)
        || record.manifest_id != manifest_digest(&inventory.manifest)
        || record.provider.len() != inventory.cdn_blobs.len()
        || record
            .provider
            .iter()
            .zip(&inventory.cdn_blobs)
            .any(|(op, blob)| !op.valid(blob))
        || !record.cleanup_complete
            && record.reserved_bytes
                < bytes
                    .saturating_mul(2)
                    .saturating_add(record.metadata_bytes)
    {
        return Err("invalid stored reservation or inventory");
    }
    Ok(())
}
