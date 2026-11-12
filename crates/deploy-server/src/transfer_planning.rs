use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    provider_transfers::{checkpoint, Operation},
    storage,
    upload_sessions::{self, Binding, UploadState},
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use deploy_core::{
    boundary::{Action, UploadFile},
    hash_reader,
};
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    sync::Arc,
};

pub async fn plan(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>> {
    Dash::client_header(&headers)?;
    let session = state.sessions.get(&website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Upload)
        .await?;
    let wanted = session.record.read().await.request.files.clone();
    let sources = sources(&state, &session.binding, &wanted, &session.upload_id).await?;
    let mut record = session.record.write().await;
    session.open(&record)?;
    state.pre_upload(&headers, &session, &mut record).await?;
    let payload = storage::subdirectory(&session.root, "payload").map_err(Error::storage)?;
    for entry in &record.request.files {
        if valid_file(&payload, &upload_sessions::file_path(entry), entry)?.is_some() {
            continue;
        }
        let own = record
            .request
            .files
            .iter()
            .find_map(|f| {
                if f.size != entry.size || f.sha256 != entry.sha256 {
                    return None;
                }
                valid_file(&payload, &upload_sessions::file_path(f), entry).transpose()
            })
            .transpose()?;
        let source = own.or_else(|| {
            sources
                .iter()
                .find(|(f, _)| f.size == entry.size && f.sha256 == entry.sha256)
                .and_then(|(_, f)| f.try_clone().ok())
        });
        if let Some(mut source) = source {
            source.seek(SeekFrom::Start(0)).map_err(Error::storage)?;
            let mut temporary = storage::Temporary::new(&payload).map_err(Error::storage)?;
            std::io::copy(&mut source, &mut temporary.file).map_err(Error::storage)?;
            temporary
                .file
                .seek(SeekFrom::Start(0))
                .map_err(Error::storage)?;
            if hash_reader(&mut temporary.file).map_err(Error::storage)?
                != (entry.size, entry.sha256.clone())
            {
                return Err(Error::conflict("integrity_failed"));
            }
            temporary
                .install(&payload, &upload_sessions::file_path(entry))
                .map_err(Error::storage)?;
        }
    }
    for i in 0..record.inventory.cdn_blobs.len() {
        if !record.provider[i].cleanable()
            || record.inventory.cdn_blobs[..i]
                .iter()
                .any(|b| b.key == record.inventory.cdn_blobs[i].key)
        {
            continue;
        }
        if state
            .provider
            .verify(&record.inventory.cdn_blobs[i])
            .await?
        {
            checkpoint(&session, &mut record, i, Operation::Verified)?;
        } else if matches!(record.provider[i], Operation::Verified) {
            checkpoint(&session, &mut record, i, Operation::Pending)?;
        }
    }
    Ok(Json(crate::authenticated_uploads::view(&session, &record)?))
}
fn valid_file(root: &File, path: &str, entry: &UploadFile) -> Result<Option<File>> {
    match storage::read(root, path) {
        Ok(mut file) => {
            if hash_reader(&mut file).map_err(Error::storage)? != (entry.size, entry.sha256.clone())
            {
                return Err(Error::conflict("integrity_failed"));
            }
            file.seek(SeekFrom::Start(0)).map_err(Error::storage)?;
            Ok(Some(file))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::storage(e)),
    }
}
pub(crate) async fn sources(
    state: &Boundary,
    binding: &Binding,
    wanted: &[UploadFile],
    exclude: &str,
) -> Result<Vec<(UploadFile, File)>> {
    let sessions = state
        .sessions
        .entries
        .lock()
        .await
        .values()
        .filter(|s| s.upload_id != exclude)
        .cloned()
        .collect::<Vec<_>>();
    let mut sources = Vec::new();
    for other in sessions {
        if other.binding.user_id != binding.user_id
            || other.binding.website_id != binding.website_id
            || other.binding.target != binding.target
            || other.binding.storage_policy != binding.storage_policy
        {
            continue;
        }
        let record = other.record.read().await;
        let root = match record.state {
            UploadState::Held => {
                storage::open_directory(&state.sessions.staging, &record.upload_id)
            }
            UploadState::Uploading | UploadState::Released
                if record.expires_at > upload_sessions::now() =>
            {
                storage::open_directory(&other.root, "payload")
            }
            _ => continue,
        };
        let root = match root {
            Ok(root) => root,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::storage(e)),
        };
        for entry in &record.request.files {
            if !wanted
                .iter()
                .any(|f| f.size == entry.size && f.sha256 == entry.sha256)
                || sources.iter().any(|(f, _): &(UploadFile, File)| {
                    f.size == entry.size && f.sha256 == entry.sha256
                })
            {
                continue;
            }
            let path = if record.state == UploadState::Held {
                crate::handoff::tree_path(entry)
            } else {
                upload_sessions::file_path(entry)
            };
            if let Some(file) = valid_file(&root, &path, entry)? {
                sources.push((entry.clone(), file));
            }
        }
    }
    Ok(sources)
}
