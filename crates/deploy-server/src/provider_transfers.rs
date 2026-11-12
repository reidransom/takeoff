use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    storage, streaming,
    upload_sessions::{self, Record, Session},
};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use deploy_core::{
    boundary::{Action, FileRole, UploadFile},
    transfer::PART_BYTES,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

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
    Verified,
    Aborted,
}
impl Operation {
    pub fn cleanable(&self) -> bool {
        matches!(self, Self::Pending | Self::Verified | Self::Aborted)
    }
    pub fn valid(&self, blob: &deploy_core::transfer::CdnBlob) -> bool {
        match self {
            Self::Initiating { operation_id } | Self::Single { operation_id } => {
                upload_sessions::valid_uuid(operation_id)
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
                    && etags.len() == blob.parts_sha256.len()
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
    let key = next.inventory.cdn_blobs[index].key.clone();
    for (i, blob) in next.inventory.cdn_blobs.iter().enumerate() {
        if blob.key == key {
            next.provider[i] = operation.clone();
        }
    }
    upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
    *record = next;
    Ok(())
}
fn index(record: &Record, asset: &str) -> Result<usize> {
    let i = asset
        .parse::<usize>()
        .ok()
        .filter(|i| *i < record.inventory.cdn_blobs.len())
        .ok_or_else(Error::invalid)?;
    Ok(record
        .inventory
        .cdn_blobs
        .iter()
        .position(|b| b.key == record.inventory.cdn_blobs[i].key)
        .expect("inventory member"))
}
async fn bound(
    state: &Boundary,
    headers: &HeaderMap,
    website: &str,
    id: &str,
) -> Result<Arc<Session>> {
    crate::dash_authorization::Dash::client_header(headers)?;
    let session = state.sessions.get(website, id).await?;
    state
        .authorize_bound(headers, &session, Action::Upload)
        .await?;
    Ok(session)
}
pub async fn single(
    State(state): State<Arc<Boundary>>,
    Path((website, id, digest)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode> {
    let session = bound(&state, &headers, &website, &id).await?;
    let mut record = session.record.write().await;
    session.open(&record)?;
    state.pre_upload(&headers, &session, &mut record).await?;
    let _permit = state
        .sessions
        .uploads
        .try_acquire()
        .map_err(|_| Error::limit())?;
    let i = index(&record, &digest)?;
    let blob = record.inventory.cdn_blobs[i].clone();
    if !blob.parts_sha256.is_empty() {
        return Err(Error::invalid());
    }
    if matches!(record.provider[i], Operation::Verified) {
        return Ok(StatusCode::NO_CONTENT);
    }
    let spool = storage::subdirectory(&session.root, "spool").map_err(Error::storage)?;
    let entry = UploadFile {
        role: FileRole::Public,
        path: blob.path.clone(),
        size: blob.size,
        sha256: blob.sha256.clone(),
    };
    let temp = streaming::receive_for_session(&session, &record, body, &entry, &spool).await?;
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
    if !state.provider.verify(&blob).await? {
        state.provider.put(&blob, temp.file).await?;
    }
    if !state.provider.verify(&blob).await? {
        return Err(Error::conflict("provider_unresolved"));
    }
    mark_verified(&session, &mut record, i)?;
    Ok(StatusCode::NO_CONTENT)
}
fn mark_verified(session: &Session, record: &mut Record, index: usize) -> Result<()> {
    let key = record.inventory.cdn_blobs[index].key.clone();
    let mut next = record.clone();
    for (i, blob) in next.inventory.cdn_blobs.iter().enumerate() {
        if blob.key == key {
            next.provider[i] = Operation::Verified;
        }
    }
    upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
    *record = next;
    Ok(())
}
pub async fn part(
    State(state): State<Arc<Boundary>>,
    Path((website, id, digest, number)): Path<(String, String, String, u32)>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode> {
    let session = bound(&state, &headers, &website, &id).await?;
    let mut record = session.record.write().await;
    session.open(&record)?;
    state.pre_upload(&headers, &session, &mut record).await?;
    let _permit = state
        .sessions
        .uploads
        .try_acquire()
        .map_err(|_| Error::limit())?;
    let i = index(&record, &digest)?;
    let blob = record.inventory.cdn_blobs[i].clone();
    let part_digest = number
        .checked_sub(1)
        .and_then(|n| blob.parts_sha256.get(n as usize))
        .ok_or_else(Error::invalid)?
        .clone();
    let size = PART_BYTES.min(blob.size - (u64::from(number) - 1) * PART_BYTES);
    let spool = storage::subdirectory(&session.root, "spool").map_err(Error::storage)?;
    let entry = UploadFile {
        role: FileRole::Public,
        path: blob.path.clone(),
        size,
        sha256: part_digest.clone(),
    };
    let temp = streaming::receive_for_session(&session, &record, body, &entry, &spool).await?;
    if matches!(record.provider[i], Operation::Pending) {
        let operation_id = upload_sessions::uuid();
        checkpoint(
            &session,
            &mut record,
            i,
            Operation::Initiating {
                operation_id: operation_id.clone(),
            },
        )?;
        let upload_id = state.provider.initiate(&blob).await?;
        checkpoint(
            &session,
            &mut record,
            i,
            Operation::Multipart {
                operation_id,
                upload_id,
                etags: vec![String::new(); blob.parts_sha256.len()],
            },
        )?;
    }
    let Operation::Multipart {
        operation_id,
        upload_id,
        mut etags,
    } = record.provider[i].clone()
    else {
        return Err(Error::conflict("provider_unresolved"));
    };
    etags[number as usize - 1] = state
        .provider
        .part(&blob, &upload_id, number, temp.file, size, &part_digest)
        .await?;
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
    Ok(StatusCode::NO_CONTENT)
}
pub async fn complete(
    State(state): State<Arc<Boundary>>,
    Path((website, id, digest)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    let session = bound(&state, &headers, &website, &id).await?;
    let mut record = session.record.write().await;
    session.open(&record)?;
    state.pre_upload(&headers, &session, &mut record).await?;
    let i = index(&record, &digest)?;
    let blob = record.inventory.cdn_blobs[i].clone();
    if matches!(record.provider[i], Operation::Verified) {
        return Ok(StatusCode::NO_CONTENT);
    }
    if matches!(record.provider[i], Operation::Initiating { .. }) {
        return Err(Error::conflict("provider_unresolved"));
    }
    if state.provider.verify(&blob).await? {
        if let Operation::Multipart { upload_id, .. } | Operation::Completing { upload_id, .. } =
            &record.provider[i]
        {
            state.provider.abort(&blob, upload_id).await?;
        }
        mark_verified(&session, &mut record, i)?;
        return Ok(StatusCode::NO_CONTENT);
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
    state.provider.complete(&blob, &upload_id, &etags).await?;
    if !state.provider.verify(&blob).await? {
        return Err(Error::conflict("provider_unresolved"));
    }
    mark_verified(&session, &mut record, i)?;
    Ok(StatusCode::NO_CONTENT)
}
pub async fn cleanup(state: &Boundary, session: &Session) -> Result<()> {
    let mut record = session.record.write().await;
    if matches!(
        record.state,
        upload_sessions::UploadState::Finalizing | upload_sessions::UploadState::Held
    ) {
        return Err(Error::conflict("handoff_held"));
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
                // A bounded single PUT may have completed after its response was lost.
                // Its content-addressed object is not a cleanup target.
                if !state
                    .provider
                    .verify(&record.inventory.cdn_blobs[i])
                    .await?
                {
                    return Err(Error::conflict("provider_unresolved"));
                }
                checkpoint(session, &mut record, i, Operation::Verified)?;
            }
            Operation::Initiating { .. } => return Err(Error::conflict("provider_unresolved")),
            _ => {}
        }
    }
    Ok(())
}
