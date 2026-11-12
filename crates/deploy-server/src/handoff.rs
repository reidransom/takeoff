use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    provider_transfers::Operation,
    storage,
    upload_sessions::{self, Record, Session, Sessions, UploadState},
};
use axum::http::HeaderMap;
use deploy_core::{
    boundary::{FileRole, UploadFile},
    hash_reader,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
};

pub fn tree_path(file: &UploadFile) -> String {
    match file.role {
        FileRole::Public => format!("public/{}", file.path),
        FileRole::Private => file.path.clone(),
    }
}
fn verify(root: &File, record: &Record) -> Result<()> {
    let mut expected = record
        .request
        .files
        .iter()
        .map(tree_path)
        .collect::<Vec<_>>();
    expected.push("release.json".into());
    expected.sort();
    if storage::inventory(root).map_err(Error::storage)? != expected {
        return Err(Error::conflict("invalid_handoff"));
    }
    for file in &record.request.files {
        if hash_reader(storage::read(root, &tree_path(file)).map_err(Error::storage)?)
            .map_err(Error::storage)?
            != (file.size, file.sha256.clone())
        {
            return Err(Error::conflict("integrity_failed"));
        }
    }
    let manifest: deploy_core::boundary::BoundaryManifest =
        serde_json::from_reader(storage::read(root, "release.json").map_err(Error::storage)?)
            .map_err(|_| Error::conflict("invalid_handoff"))?;
    if manifest != record.inventory.manifest {
        return Err(Error::conflict("invalid_handoff"));
    }
    Ok(())
}
pub async fn finalize(state: &Boundary, session: &Session, headers: &HeaderMap) -> Result<()> {
    let id = &session.upload_id;
    let mut record = session.record.write().await;
    if matches!(record.state, UploadState::Held | UploadState::Released) {
        return Ok(());
    }
    if record.state == UploadState::Finalizing {
        match storage::open_directory(&state.sessions.staging, id) {
            Ok(root) => {
                verify(&root, &record)?;
                storage::handoff::seal_tree(&root).map_err(Error::storage)?;
                state.sessions.staging.sync_all().map_err(Error::storage)?;
                return hold(session, &mut record);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::storage(e)),
        }
    } else {
        session.open(&record)?;
    }
    state.pre_upload(headers, session, &mut record).await?;
    complete_inputs(state, session, &record).await?;
    state.post_upload(headers, session, &mut record).await?;
    let metadata = serde_json::to_vec(&record.inventory.manifest).map_err(Error::storage)?;
    if record.state != UploadState::Finalizing {
        state
            .sessions
            .reserve_metadata(session, &mut record, metadata.len() as u64)
            .await?;
        let mut next = record.clone();
        next.state = UploadState::Finalizing;
        upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
        *record = next;
    }
    install(state, session, &record, &metadata)?;
    hold(session, &mut record)
}
async fn complete_inputs(state: &Boundary, session: &Session, record: &Record) -> Result<()> {
    if session.received(record)?.len() != record.request.files.len() {
        return Err(Error::conflict("transfer_incomplete"));
    }
    for (i, blob) in record.inventory.cdn_blobs.iter().enumerate() {
        if record.inventory.cdn_blobs[..i]
            .iter()
            .any(|b| b.key == blob.key)
        {
            continue;
        }
        if !matches!(record.provider[i], Operation::Verified)
            || !state.provider.verify(blob).await?
        {
            return Err(Error::conflict("transfer_incomplete"));
        }
    }
    Ok(())
}
fn install(state: &Boundary, session: &Session, record: &Record, metadata: &[u8]) -> Result<()> {
    let work = storage::subdirectory(&session.root, "handoff-work").map_err(Error::storage)?;
    for name in storage::directories(&work).map_err(Error::storage)? {
        storage::handoff::remove_sealed_tree(&work, &name).map_err(Error::storage)?;
    }
    let mut candidate = storage::Candidate::new(&work).map_err(Error::storage)?;
    let payload = storage::subdirectory(&session.root, "payload").map_err(Error::storage)?;
    storage::subdirectory(&candidate.root, "public").map_err(Error::storage)?;
    for entry in &record.request.files {
        let mut file =
            storage::read(&payload, &upload_sessions::file_path(entry)).map_err(Error::storage)?;
        let mut temp = storage::Temporary::new(&candidate.root).map_err(Error::storage)?;
        std::io::copy(&mut file, &mut temp.file).map_err(Error::storage)?;
        temp.file.seek(SeekFrom::Start(0)).map_err(Error::storage)?;
        if hash_reader(&mut temp.file).map_err(Error::storage)?
            != (entry.size, entry.sha256.clone())
        {
            return Err(Error::conflict("integrity_failed"));
        }
        temp.install(&candidate.root, &tree_path(entry))
            .map_err(Error::storage)?;
    }
    let mut temp = storage::Temporary::new(&candidate.root).map_err(Error::storage)?;
    temp.file.write_all(metadata).map_err(Error::storage)?;
    temp.install(&candidate.root, "release.json")
        .map_err(Error::storage)?;
    verify(&candidate.root, record)?;
    candidate
        .publish_sealed(
            &state.sessions.staging,
            &session.upload_id,
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .map_err(Error::storage)
}
fn hold(session: &Session, record: &mut Record) -> Result<()> {
    let mut next = record.clone();
    next.state = UploadState::Held;
    upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
    *record = next;
    session.closed.send_replace(true);
    Ok(())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Acknowledgement {
    pub namespace: String,
    pub upload_id: String,
    pub inventory_id: String,
    pub state: String,
}
impl Sessions {
    pub async fn reserve_metadata(
        &self,
        session: &Session,
        record: &mut Record,
        bytes: u64,
    ) -> Result<()> {
        let extra = bytes.saturating_sub(record.handoff_bytes);
        let entries = self.entries.lock().await;
        let occupied = entries
            .values()
            .try_fold(0u64, |sum, s| sum.checked_add(s.charge.lock().unwrap().0))
            .ok_or_else(Error::limit)?;
        if extra > self.limits.max_temporary_bytes.saturating_sub(occupied) {
            return Err(Error::limit());
        }
        let mut next = record.clone();
        next.reserved_bytes = next
            .reserved_bytes
            .checked_add(extra)
            .ok_or_else(Error::limit)?;
        next.handoff_bytes = bytes;
        upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
        *session.charge.lock().unwrap() = (next.reserved_bytes, false);
        *record = next;
        Ok(())
    }
    /// Only the later authenticated Dash outcome adapter may supply this receipt.
    /// It is not exposed as a client-selected release/cleanup route.
    pub async fn acknowledge(&self, session: &Session, ack: &Acknowledgement) -> Result<()> {
        let mut record = session.record.write().await;
        if ack.namespace != record.binding.storage_policy.handoff_namespace
            || ack.upload_id != record.upload_id
            || ack.inventory_id != record.inventory_id
            || ack.state != "released"
            || !matches!(record.state, UploadState::Held | UploadState::Released)
        {
            return Err(Error::conflict("identity_conflict"));
        }
        let mut next = record.clone();
        next.state = UploadState::Released;
        upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
        *record = next;
        storage::handoff::remove_sealed_tree(&self.staging, &record.upload_id)
            .map_err(Error::storage)?;
        // Keep only the bounded, still-charged verified payload until the original
        // deadline, so acknowledged uploads remain useful to ordinary warm sync.
        if record.expires_at > upload_sessions::now() {
            return Ok(());
        }
        storage::remove_tree(&session.root, "payload").map_err(Error::storage)?;
        storage::remove_tree(&session.root, "handoff-work").map_err(Error::storage)?;
        let mut next = record.clone();
        next.cleanup_complete = true;
        next.reserved_bytes = 0;
        upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
        *session.charge.lock().unwrap() = (0, true);
        *record = next;
        Ok(())
    }
}
