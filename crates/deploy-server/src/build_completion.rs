//! Finish and seal the direct build before Dash receives publication authority.
use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    provider_transfers::Operation,
    storage,
    upload_sessions::{self, Record, Session, UploadState},
};
use deploy_core::hash_reader;
use std::{fs::File, io::Write};

fn verify(root: &File, record: &Record) -> Result<()> {
    let mut expected = record
        .request
        .files
        .iter()
        .map(upload_sessions::file_path)
        .collect::<Vec<_>>();
    expected.push("release.json".into());
    expected.sort();
    if storage::inventory(root).map_err(Error::storage)? != expected {
        return Err(Error::conflict("invalid_build"));
    }
    for file in &record.request.files {
        if hash_reader(
            storage::read(root, &upload_sessions::file_path(file)).map_err(Error::storage)?,
        )
        .map_err(Error::storage)?
            != (file.size, file.sha256.clone())
        {
            return Err(Error::conflict("integrity_failed"));
        }
    }
    let manifest: deploy_core::boundary::BoundaryManifest =
        serde_json::from_reader(storage::read(root, "release.json").map_err(Error::storage)?)
            .map_err(|_| Error::conflict("invalid_build"))?;
    if manifest != record.inventory.manifest {
        return Err(Error::conflict("invalid_build"));
    }
    Ok(())
}
fn complete_inputs(session: &Session, record: &Record) -> Result<()> {
    let paths = storage::inventory(&session.build()?).map_err(Error::storage)?;
    if record.request.files.iter().any(|file| {
        paths
            .binary_search(&upload_sessions::file_path(file))
            .is_err()
    }) {
        return Err(Error::conflict("transfer_incomplete"));
    }
    for operation in &record.provider {
        if !matches!(operation, Operation::Available) {
            return Err(Error::conflict("transfer_incomplete"));
        }
    }
    Ok(())
}
pub async fn finalize(
    state: &Boundary,
    session: &Session,
    headers: &axum::http::HeaderMap,
) -> Result<()> {
    // This gate drains file/provider writers and excludes cleanup while sealing.
    let mut record = session.record.write().await;
    if record.state == UploadState::Completed {
        drop(record);
        let _drain = session.active_writes.write().await;
        return Ok(());
    }
    state.recheck_upload(headers, session).await?;
    let root = session.build()?;
    if record.state != UploadState::Finalizing {
        session.open(&record)?;
        complete_inputs(session, &record)?;
        let mut metadata = storage::Temporary::new(&root).map_err(Error::storage)?;
        serde_json::to_writer(&mut metadata.file, &record.inventory.manifest)
            .map_err(Error::storage)?;
        metadata.file.flush().map_err(Error::storage)?;
        let metadata_bytes = metadata.file.metadata().map_err(Error::storage)?.len();
        let next_reserved =
            reserve_metadata_in_memory(state, session, &record, metadata_bytes).await?;
        let mut next = record.clone();
        next.reserved_bytes = next_reserved;
        next.metadata_bytes = metadata_bytes;
        next.state = UploadState::Finalizing;
        let commit_result: Result<()> = (|| {
            metadata
                .install_build_file(&root, "release.json")
                .map_err(Error::storage)?;
            verify(&root, &record)?;
            upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
            Ok(())
        })();
        if let Err(error) = commit_result {
            *session.charge.lock().unwrap() = (record.reserved_bytes, record.cleanup_complete);
            return Err(error);
        }
        *record = next;
        session.closed.send_replace(true);
    } else {
        // A crash resumes verification/sealing, never metadata or upload writes.
        verify(&root, &record)?;
    }
    session.build()?;
    storage::sealing::seal_tree(&root).map_err(Error::storage)?;
    let mut next = record.clone();
    next.state = UploadState::Completed;
    upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
    *record = next;
    drop(record);
    let _drain = session.active_writes.write().await;
    Ok(())
}

async fn reserve_metadata_in_memory(
    state: &Boundary,
    session: &Session,
    record: &Record,
    bytes: u64,
) -> Result<u64> {
    let extra = bytes.saturating_sub(record.metadata_bytes);
    let entries = state.sessions.entries.lock().await;
    let occupied = entries
        .values()
        .try_fold(0u64, |sum, s| sum.checked_add(s.charge.lock().unwrap().0))
        .ok_or_else(Error::limit)?;
    if extra
        > state
            .sessions
            .limits
            .max_temporary_bytes
            .saturating_sub(occupied)
    {
        return Err(Error::limit());
    }
    let next_reserved = record
        .reserved_bytes
        .checked_add(extra)
        .ok_or_else(Error::limit)?;
    *session.charge.lock().unwrap() = (next_reserved, false);
    Ok(next_reserved)
}
