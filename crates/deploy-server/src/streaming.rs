//! Bounded anonymous-inode streaming under the authenticated session gate.
use crate::{
    boundary_error::{Error, Result},
    storage,
    upload_sessions::{Record, Session},
};
use axum::body::Body;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::{fs::File, io::Write};

pub async fn receive_for_session(
    session: &Session,
    record: &Record,
    body: Body,
    size: u64,
    digest: Option<&str>,
    destination: &File,
) -> Result<storage::Temporary> {
    session.open(record)?;
    tokio::select! {
        biased;
        _ = session.stopped(record.expires_at) => Err(Error::expired()),
        result = receive(body, size, digest, destination) => {
            session.open(record)?;
            result
        },
    }
}

async fn receive(
    mut body: Body,
    size: u64,
    digest: Option<&str>,
    destination: &File,
) -> Result<storage::Temporary> {
    let mut temporary = storage::Temporary::new(destination).map_err(Error::storage)?;
    let mut count = 0u64;
    let mut hash = digest.map(|_| Sha256::new());
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| integrity())?;
        if let Ok(bytes) = frame.into_data() {
            if bytes.len() as u64 > size.saturating_sub(count)
                || bytes.len() as u64 > deploy_core::CHUNK_BYTES.saturating_sub(count)
            {
                return Err(integrity());
            }
            count += bytes.len() as u64;
            if let Some(hash) = &mut hash {
                hash.update(&bytes);
            }
            temporary.file.write_all(&bytes).map_err(Error::storage)?;
        }
    }
    if count != size || hash.zip(digest).is_some_and(|(hash, digest)| format!("{:x}", hash.finalize()) != digest) {
        return Err(integrity());
    }
    Ok(temporary)
}
fn integrity() -> Error {
    Error::new(
        axum::http::StatusCode::CONFLICT,
        "integrity_failed",
        "transfer",
        "Upload size or checksum did not match",
    )
}
