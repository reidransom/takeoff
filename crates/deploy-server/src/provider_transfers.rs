use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    provider::Completion,
    server_timing,
    storage, streaming,
    upload_sessions::{self, Record, Session},
};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use deploy_core::{boundary::Action, transfer::{multipart_count, CdnBlob}};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Instant};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    #[default]
    Pending,
    Initiating {
        operation_id: String,
    },
    Single {
        operation_id: String,
    },
    Multipart {
        operation_id: String,
        upload_id: String,
        etags: Vec<String>,
    },
    Completing {
        operation_id: String,
        upload_id: String,
        etags: Vec<String>,
    },
    #[serde(rename = "verified")]
    Available,
    Aborted,
}
impl Operation {
    pub fn cleanable(&self) -> bool {
        matches!(self, Self::Pending | Self::Available | Self::Aborted)
    }
    pub fn valid(&self, blob: &CdnBlob) -> bool {
        let part_count = multipart_count(blob.size);
        match self {
            Self::Initiating { operation_id } => {
                part_count != 0 && upload_sessions::valid_uuid(operation_id)
            }
            Self::Single { operation_id } => {
                part_count == 0 && upload_sessions::valid_uuid(operation_id)
            }
            Self::Multipart {
                operation_id,
                upload_id,
                etags,
            }
            | Self::Completing {
                operation_id,
                upload_id,
                etags,
            } => {
                upload_sessions::valid_uuid(operation_id)
                    && !upload_id.is_empty()
                    && upload_id.len() <= 1024
                    && !upload_id.chars().any(char::is_control)
                    && part_count != 0
                    && etags.len() as u64 == part_count
                    && (!matches!(self, Self::Completing { .. }) || etags.iter().all(|s| !s.is_empty()))
                    && etags
                        .iter()
                        .all(|s| s.len() <= 256 && !s.chars().any(char::is_control))
            }
            _ => true,
        }
    }
}
pub(crate) fn checkpoint(
    session: &Session,
    record: &mut Record,
    index: usize,
    operation: Operation,
) -> Result<()> {
    let mut next = record.clone();
    next.provider[index] = operation;
    upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
    *record = next;
    Ok(())
}
fn index(session: &Session, entry_id: &str) -> Result<usize> {
    session.asset_indices.get(entry_id).copied().ok_or_else(Error::invalid)
}
async fn bound(
    state: &Boundary,
    headers: &HeaderMap,
    website: &str,
    id: &str,
) -> Result<Arc<Session>> {
    crate::dash_authorization::Dash::client_header(headers)?;
    let session = state.session(headers, website, id).await?;
    state
        .authorize_bound(headers, &session, Action::Upload)
        .await?;
    Ok(session)
}
pub async fn single(
    State(state): State<Arc<Boundary>>,
    Path((website, id, entry_id)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let auth_started = Instant::now();
    let session = bound(&state, &headers, &website, &id).await?;
    server_timing::record("auth", auth_started.elapsed());
    let storage_started = Instant::now();
    let mut record = session.record.write().await;
    session.open(&record)?;
    let _permit = state
        .sessions
        .uploads
        .try_acquire()
        .map_err(|_| Error::limit())?;
    let i = index(&session, &entry_id)?;
    let blob = record.inventory.cdn_blobs[i].clone();
    if multipart_count(blob.size) != 0 {
        return Err(Error::invalid());
    }
    if matches!(record.provider[i], Operation::Available) {
        server_timing::record("storage", storage_started.elapsed());
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let spool = storage::subdirectory(&session.root, "spool").map_err(Error::storage)?;
    let (temp, payload) = streaming::receive_for_session(
        &session, &record, body, blob.size, blob.sha256.as_deref(), &spool,
    )
    .await?;
    server_timing::record("storage", storage_started.elapsed());
    let provider_started = Instant::now();
    let reusable = state.provider.reusable(&blob).await?;
    server_timing::record("provider", provider_started.elapsed());
    state.recheck_upload(&headers, &session).await?;
    if reusable {
        let storage_started = Instant::now();
        checkpoint(&session, &mut record, i, Operation::Available)?;
        server_timing::record("storage", storage_started.elapsed());
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let storage_started = Instant::now();
    match &record.provider[i] {
        Operation::Pending => checkpoint(
            &session,
            &mut record,
            i,
            Operation::Single {
                operation_id: upload_sessions::uuid(),
            },
        )?,
        Operation::Single { .. } => {}
        _ => return Err(Error::conflict("provider_unresolved")),
    }
    server_timing::record("storage", storage_started.elapsed());
    let provider_started = Instant::now();
    state.provider.put(&blob, temp.file, &payload).await?;
    if blob.sha256.is_some() {
        state.provider.require_reusable(&blob).await?;
    }
    server_timing::record("provider", provider_started.elapsed());
    let storage_started = Instant::now();
    checkpoint(&session, &mut record, i, Operation::Available)?;
    server_timing::record("storage", storage_started.elapsed());
    Ok(StatusCode::NO_CONTENT.into_response())
}
pub async fn part(
    State(state): State<Arc<Boundary>>,
    Path((website, id, entry_id, number)): Path<(String, String, String, u32)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let auth_started = Instant::now();
    let session = bound(&state, &headers, &website, &id).await?;
    server_timing::record("auth", auth_started.elapsed());
    let storage_started = Instant::now();
    let mut record = session.record.write().await;
    session.open(&record)?;
    let _permit = state
        .sessions
        .uploads
        .try_acquire()
        .map_err(|_| Error::limit())?;
    let i = index(&session, &entry_id)?;
    let blob = record.inventory.cdn_blobs[i].clone();
    let part_index = number.checked_sub(1).ok_or_else(Error::invalid)? as usize;
    let (size, part_digest) = blob.part(part_index).ok_or_else(Error::invalid)?;
    if matches!(record.provider[i], Operation::Available) {
        server_timing::record("storage", storage_started.elapsed());
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let spool = storage::subdirectory(&session.root, "spool").map_err(Error::storage)?;
    let (temp, payload) =
        streaming::receive_for_session(&session, &record, body, size, part_digest, &spool).await?;
    server_timing::record("storage", storage_started.elapsed());
    if matches!(record.provider[i], Operation::Pending) {
        let provider_started = Instant::now();
        let reusable = state.provider.reusable(&blob).await?;
        server_timing::record("provider", provider_started.elapsed());
        state.recheck_upload(&headers, &session).await?;
        if reusable {
            let storage_started = Instant::now();
            checkpoint(&session, &mut record, i, Operation::Available)?;
            server_timing::record("storage", storage_started.elapsed());
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let operation_id = upload_sessions::uuid();
        let storage_started = Instant::now();
        checkpoint(
            &session,
            &mut record,
            i,
            Operation::Initiating {
                operation_id: operation_id.clone(),
            },
        )?;
        server_timing::record("storage", storage_started.elapsed());
        let provider_started = Instant::now();
        let upload_id = state.provider.initiate(&blob).await?;
        server_timing::record("provider", provider_started.elapsed());
        let storage_started = Instant::now();
        checkpoint(
            &session,
            &mut record,
            i,
            Operation::Multipart {
                operation_id,
                upload_id,
                etags: vec![String::new(); multipart_count(blob.size) as usize],
            },
        )?;
        server_timing::record("storage", storage_started.elapsed());
    }
    let Operation::Multipart {
        operation_id,
        upload_id,
        mut etags,
    } = record.provider[i].clone()
    else {
        return Err(Error::conflict("provider_unresolved"));
    };
    let provider_started = Instant::now();
    state.recheck_upload(&headers, &session).await?;
    etags[part_index] = state
        .provider
        .part(&blob, &upload_id, number, temp.file, &payload)
        .await?;
    server_timing::record("provider", provider_started.elapsed());
    let storage_started = Instant::now();
    checkpoint(
        &session,
        &mut record,
        i,
        Operation::Multipart {
            operation_id,
            upload_id,
            etags,
        },
    )?;
    server_timing::record("storage", storage_started.elapsed());
    Ok(StatusCode::NO_CONTENT.into_response())
}
pub async fn complete(
    State(state): State<Arc<Boundary>>,
    Path((website, id, entry_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let auth_started = Instant::now();
    let session = bound(&state, &headers, &website, &id).await?;
    server_timing::record("auth", auth_started.elapsed());
    let storage_started = Instant::now();
    let mut record = session.record.write().await;
    session.open(&record)?;
    let i = index(&session, &entry_id)?;
    let blob = record.inventory.cdn_blobs[i].clone();
    if multipart_count(blob.size) == 0 {
        return Err(Error::invalid());
    }
    if matches!(record.provider[i], Operation::Available) {
        server_timing::record("storage", storage_started.elapsed());
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if matches!(record.provider[i], Operation::Initiating { .. }) {
        return Err(Error::conflict("provider_unresolved"));
    }
    let (operation_id, upload_id, etags) = match record.provider[i].clone() {
        Operation::Multipart {
            operation_id,
            upload_id,
            etags,
        }
        | Operation::Completing {
            operation_id,
            upload_id,
            etags,
        } => (operation_id, upload_id, etags),
        _ => return Err(Error::conflict("provider_unresolved")),
    };
    if etags.iter().any(String::is_empty) {
        return Err(Error::conflict("transfer_incomplete"));
    }
    server_timing::record("storage", storage_started.elapsed());
    // A different session may have published the key since planning or part
    // upload, or our own completion may have succeeded without a response.
    let provider_started = Instant::now();
    let reusable = state.provider.reusable(&blob).await?;
    state.recheck_upload(&headers, &session).await?;
    if reusable {
        state.provider.abort(&blob, &upload_id).await?;
        server_timing::record("provider", provider_started.elapsed());
        let storage_started = Instant::now();
        checkpoint(&session, &mut record, i, Operation::Available)?;
        server_timing::record("storage", storage_started.elapsed());
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    server_timing::record("provider", provider_started.elapsed());
    let storage_started = Instant::now();
    checkpoint(
        &session,
        &mut record,
        i,
        Operation::Completing {
            operation_id,
            upload_id: upload_id.clone(),
            etags: etags.clone(),
        },
    )?;
    server_timing::record("storage", storage_started.elapsed());
    let provider_started = Instant::now();
    let outcome = state.provider.complete(&blob, &upload_id, &etags).await?;
    server_timing::record("provider", provider_started.elapsed());
    if outcome == Completion::UploadGone {
        // Completion may have consumed the upload ID without a response.
        // If the key still cannot be reused, allow the parts to be restaged.
        let storage_started = Instant::now();
        checkpoint(&session, &mut record, i, Operation::Pending)?;
        record.planned_provider_keys.remove(&blob.key);
        server_timing::record("storage", storage_started.elapsed());
    }
    if outcome == Completion::UploadGone || blob.sha256.is_some() {
        let provider_started = Instant::now();
        state.provider.require_reusable(&blob).await?;
        server_timing::record("provider", provider_started.elapsed());
    }
    let storage_started = Instant::now();
    checkpoint(&session, &mut record, i, Operation::Available)?;
    server_timing::record("storage", storage_started.elapsed());
    Ok(StatusCode::NO_CONTENT.into_response())
}
pub async fn cleanup(state: &Boundary, session: &Session) -> Result<()> {
    let mut record = session.record.write().await;
    if matches!(record.state, upload_sessions::UploadState::Finalizing) {
        return Err(Error::conflict("build_finalizing"));
    }
    for i in 0..record.provider.len() {
        match record.provider[i].clone() {
            Operation::Multipart { upload_id, .. } | Operation::Completing { upload_id, .. } => {
                state
                    .provider
                    .abort(&record.inventory.cdn_blobs[i], &upload_id)
                    .await?;
                checkpoint(session, &mut record, i, Operation::Aborted)?;
            }
            Operation::Single { .. } => {
                // There are no staged parts to release, and an object a
                // PUT may have created is not ours to delete.
                checkpoint(session, &mut record, i, Operation::Aborted)?;
            }
            Operation::Initiating { .. } => return Err(Error::conflict("provider_unresolved")),
            _ => {}
        }
    }
    Ok(())
}
