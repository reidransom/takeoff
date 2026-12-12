use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    provider::Provider,
    provider_transfers::Operation,
    server_timing,
    storage,
    upload_sessions::{self, Binding, UploadState},
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use deploy_core::{
    boundary::{Action, UploadFile},
    hash_reader,
    transfer::CdnBlob,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    sync::Arc,
    time::Instant,
};
use tokio::{sync::Semaphore, task::JoinSet};

pub(crate) const MAX_CONCURRENT_PROVIDER_PROBES: usize = 8;

pub(crate) async fn probe_reusable(
    provider: &Arc<Provider>,
    targets: Vec<(usize, CdnBlob)>,
) -> Result<Vec<(usize, bool)>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    if targets.len() == 1 {
        let (index, blob) = targets.into_iter().next().unwrap();
        let available = provider.reusable(&blob).await?;
        return Ok(vec![(index, available)]);
    }
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_PROVIDER_PROBES));
    let mut tasks = JoinSet::new();
    for (index, blob) in targets {
        let provider = Arc::clone(provider);
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits
                .acquire_owned()
                .await
                .expect("provider probe semaphore closed");
            let available = provider.reusable(&blob).await?;
            Ok::<_, Error>((index, available))
        });
    }
    let mut results = Vec::with_capacity(tasks.len());
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(outcome)) => results.push(outcome),
            Ok(Err(error)) => {
                tasks.abort_all();
                return Err(error);
            }
            Err(error) => {
                tasks.abort_all();
                return Err(Error::storage(error));
            }
        }
    }
    Ok(results)
}

pub async fn plan(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let auth_started = Instant::now();
    Dash::client_header(&headers)?;
    let session = state.session(&headers, &website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Upload)
        .await?;
    server_timing::record("auth", auth_started.elapsed());
    let storage_started = Instant::now();
    let wanted = session.record.read().await.request.files.clone();
    let sources = sources(&state, &session.binding, &wanted, &session.upload_id).await?;
    let record = session.record.write().await;
    state.recheck_upload(&headers, &session).await?;
    session.open(&record)?;
    let payload = session.build()?;
    let mut dirty_dirs: HashMap<(u64, u64), File> = HashMap::new();
    let mut verified = vec![false; record.request.files.len()];
    let install_result: Result<()> = (|| {
        for (idx, entry) in record.request.files.iter().enumerate() {
            if valid_file(&payload, &upload_sessions::file_path(entry), entry)?.is_some() {
                verified[idx] = true;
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
                copy_and_install(&payload, &mut source, entry, &mut dirty_dirs)?;
                verified[idx] = true;
            }
        }
        Ok(())
    })();
    drop(sources);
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

    let expires_at = record.expires_at;
    let pending_probes: Vec<(usize, CdnBlob)> = record
        .inventory
        .cdn_blobs
        .iter()
        .enumerate()
        .filter(|(i, blob)| {
            matches!(record.provider[*i], Operation::Pending)
                && !record.planned_provider_keys.contains(&blob.key)
        })
        .map(|(i, blob)| (i, blob.clone()))
        .collect();
    server_timing::record("storage", storage_started.elapsed());

    if pending_probes.is_empty() {
        let view_started = Instant::now();
        let received = verified_files(&record.request.files, &verified);
        let body = crate::authenticated_uploads::view_with_received(&record, received);
        server_timing::record("storage", view_started.elapsed());
        return Ok(Json(body).into_response());
    }

    drop(payload);
    drop(record);
    let provider_started = Instant::now();
    let probe_results = tokio::select! {
        biased;
        _ = session.stopped(expires_at) => return Err(Error::expired()),
        result = probe_reusable(&state.provider, pending_probes) => result?,
    };
    server_timing::record("provider", provider_started.elapsed());

    let post_started = Instant::now();
    let mut record = session.record.write().await;
    state.recheck_upload(&headers, &session).await?;
    session.open(&record)?;
    let mut next: Option<upload_sessions::Record> = None;
    let mut checked_keys = Vec::with_capacity(probe_results.len());
    for (i, available) in probe_results {
        checked_keys.push(record.inventory.cdn_blobs[i].key.clone());
        if available && matches!(record.provider[i], Operation::Pending) {
            let target = next.get_or_insert_with(|| record.clone());
            target.provider[i] = Operation::Available;
        }
    }
    if let Some(mut next) = next {
        next.planned_provider_keys.extend(checked_keys);
        upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
        *record = next;
    } else {
        record.planned_provider_keys.extend(checked_keys);
    }
    if verified.iter().any(|v| !*v) {
        let payload = session.build()?;
        for (idx, entry) in record.request.files.iter().enumerate() {
            if !verified[idx]
                && valid_file(&payload, &upload_sessions::file_path(entry), entry)?.is_some()
            {
                verified[idx] = true;
            }
        }
    }
    let received = verified_files(&record.request.files, &verified);
    let body = crate::authenticated_uploads::view_with_received(&record, received);
    server_timing::record("storage", post_started.elapsed());
    Ok(Json(body).into_response())
}

fn verified_files(files: &[UploadFile], verified: &[bool]) -> Vec<UploadFile> {
    files
        .iter()
        .enumerate()
        .filter(|&(idx, _)| verified[idx])
        .map(|(_, f)| f.clone())
        .collect()
}

fn copy_and_hash(source: &mut impl Read, dest: &mut impl Write) -> std::io::Result<(u64, String)> {
    let mut buffer = [0u8; 64 * 1024];
    let mut hash = Sha256::new();
    let mut size = 0u64;
    loop {
        let n = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        size = size
            .checked_add(n as u64)
            .ok_or_else(|| std::io::Error::other("size overflow"))?;
        dest.write_all(&buffer[..n])?;
        hash.update(&buffer[..n]);
    }
    Ok((size, format!("{:x}", hash.finalize())))
}

fn copy_and_install(
    payload: &File,
    source: &mut File,
    entry: &UploadFile,
    dirty_dirs: &mut HashMap<(u64, u64), File>,
) -> Result<()> {
    source.seek(SeekFrom::Start(0)).map_err(Error::storage)?;
    let mut temporary = storage::Temporary::new(payload).map_err(Error::storage)?;
    let (copied, digest) =
        copy_and_hash(source, &mut temporary.file).map_err(Error::storage)?;
    if copied != entry.size || digest != entry.sha256 {
        return Err(Error::conflict("integrity_failed"));
    }
    let dir = temporary
        .install_build_file_unsynced(payload, &upload_sessions::file_path(entry))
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
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use deploy_core::boundary::FileRole;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn single_pass_copy_and_install_verifies_multichunk_and_fails_closed_on_mismatch() {
        let base = tempfile::tempdir().unwrap();
        let payload = storage::directory(&base.path().join("payload")).unwrap();
        let data: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        let digest = format!("{:x}", Sha256::digest(&data));
        let entry = UploadFile {
            role: FileRole::Public,
            path: "assets/large.bin".into(),
            size: data.len() as u64,
            sha256: digest,
        };

        let mut source = storage::Temporary::new(&payload).unwrap().file;
        source.write_all(&data).unwrap();
        let mut dirty_dirs = HashMap::new();
        copy_and_install(&payload, &mut source, &entry, &mut dirty_dirs).unwrap();
        assert_eq!(dirty_dirs.len(), 1);
        for dir in dirty_dirs.into_values() {
            dir.sync_all().unwrap();
        }
        let installed = base.path().join("payload/public/assets/large.bin");
        assert_eq!(std::fs::read(&installed).unwrap(), data);
        assert_eq!(
            std::fs::metadata(&installed)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o440
        );

        // Digest mismatch (same length, flipped byte) fails closed without installing.
        let mut corrupted = data.clone();
        corrupted[70_000] ^= 0xff;
        let mut bad_digest_src = storage::Temporary::new(&payload).unwrap().file;
        bad_digest_src.write_all(&corrupted).unwrap();
        let bad_entry = UploadFile {
            role: FileRole::Public,
            path: "assets/bad-digest.bin".into(),
            ..entry.clone()
        };
        let mut dirty = HashMap::new();
        let err = copy_and_install(&payload, &mut bad_digest_src, &bad_entry, &mut dirty)
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.body.code, "integrity_failed");
        assert!(dirty.is_empty());
        assert!(!base
            .path()
            .join("payload/public/assets/bad-digest.bin")
            .exists());

        // Size mismatch (truncated source) fails closed without installing.
        let mut short_src = storage::Temporary::new(&payload).unwrap().file;
        short_src.write_all(&data[..1024]).unwrap();
        let short_entry = UploadFile {
            role: FileRole::Public,
            path: "assets/bad-size.bin".into(),
            ..entry
        };
        let err = copy_and_install(&payload, &mut short_src, &short_entry, &mut dirty)
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.body.code, "integrity_failed");
        assert!(dirty.is_empty());
        assert!(!base
            .path()
            .join("payload/public/assets/bad-size.bin")
            .exists());
    }
}
