use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    provider_transfers::{checkpoint, Operation},
    server_timing::ServerTiming,
    storage,
    upload_sessions::{self, Binding, UploadState},
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::Response,
    Json,
};
use deploy_core::{
    boundary::{Action, UploadFile},
    hash_reader,
};
use std::{
    collections::HashMap,
    fs::File,
    io::{Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    sync::Arc,
    time::Instant,
};

pub async fn plan(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let mut timing = ServerTiming::new();
    let auth_started = Instant::now();
    Dash::client_header(&headers)?;
    let session = state.session(&headers, &website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Upload)
        .await?;
    timing.record("auth", auth_started.elapsed());
    let storage_started = Instant::now();
    let wanted = session.record.read().await.request.files.clone();
    let sources = sources(&state, &session.binding, &wanted, &session.upload_id).await?;
    let mut record = session.record.write().await;
    session.open(&record)?;
    let payload = session.build()?;
    let mut dirty_dirs: HashMap<(u64, u64), File> = HashMap::new();
    let install_result: Result<()> = (|| {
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
                let dir = temporary
                    .install_build_file_unsynced(&payload, &upload_sessions::file_path(entry))
                    .map_err(Error::storage)?;
                match dir.metadata() {
                    Ok(meta) => {
                        dirty_dirs.entry((meta.dev(), meta.ino())).or_insert(dir);
                    }
                    Err(error) => {
                        let _ = dir.sync_all();
                        return Err(Error::storage(error));
                    }
                }
            }
        }
        Ok(())
    })();
    let mut sync_result = Ok(());
    for dir in dirty_dirs.into_values() {
        if let Err(error) = dir.sync_all() {
            if sync_result.is_ok() {
                sync_result = Err(Error::storage(error));
            }
        }
    }
    install_result?;
    sync_result?;
    timing.record("storage", storage_started.elapsed());
    for i in 0..record.inventory.cdn_blobs.len() {
        if !matches!(record.provider[i], Operation::Pending)
            || record.planned_provider_keys.contains(&record.inventory.cdn_blobs[i].key)
        {
            continue;
        }
        let provider_started = Instant::now();
        let available = state
            .provider
            .reusable(&record.inventory.cdn_blobs[i])
            .await?;
        timing.record("provider", provider_started.elapsed());
        let key = record.inventory.cdn_blobs[i].key.clone();
        if available {
            let checkpoint_started = Instant::now();
            checkpoint(&session, &mut record, i, Operation::Available)?;
            timing.record("storage", checkpoint_started.elapsed());
        }
        record.planned_provider_keys.insert(key);
    }
    let view_started = Instant::now();
    let body = crate::authenticated_uploads::view(&session, &record)?;
    timing.record("storage", view_started.elapsed());
    Ok(timing.into_response(Json(body)))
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
            || other.binding.branch != binding.branch
            || other.binding.storage_policy != binding.storage_policy
        {
            continue;
        }
        let record = other.record.read().await;
        if !matches!(
            record.state,
            UploadState::Completed | UploadState::Uploading
        ) {
            continue;
        }
        let root = match other.build() {
            Ok(root) => root,
            Err(_) if record.state == UploadState::Completed => continue,
            Err(error) => return Err(error),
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
            let path = upload_sessions::file_path(entry);
            if let Some(file) = valid_file(&root, &path, entry)? {
                sources.push((entry.clone(), file));
            }
        }
    }
    Ok(sources)
}
