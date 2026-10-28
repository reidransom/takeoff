use crate::{
    plans::{self, bad, io, Result},
    storage,
};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use deploy_core::*;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Seek, SeekFrom, Write},
    sync::Arc,
};

pub async fn receive(
    mut body: Body,
    expected: u64,
    digest: Option<&str>,
    staging: &std::fs::File,
) -> Result<(storage::Temporary, String)> {
    let mut temp = storage::Temporary::new(staging).map_err(io)?;
    let mut count = 0u64;
    let mut hash = Sha256::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(bad)?;
        if let Ok(bytes) = frame.into_data() {
            if bytes.len() as u64 > expected.saturating_sub(count)
                || bytes.len() as u64 > CHUNK_BYTES.saturating_sub(count)
            {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            count += bytes.len() as u64;
            hash.update(&bytes);
            temp.file.write_all(&bytes).map_err(io)?;
        }
    }
    if count != expected {
        return Err(StatusCode::BAD_REQUEST);
    }
    let hash = format!("{:x}", hash.finalize());
    if digest.is_some_and(|d| d != hash) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((temp, format!("\"{hash}\"")))
}
fn only(query: &HashMap<String, String>, field: &str) -> Result<String> {
    if query.len() != 1 {
        return Err(StatusCode::BAD_REQUEST);
    }
    query.get(field).cloned().ok_or(StatusCode::BAD_REQUEST)
}
pub async fn site(
    State(state): State<Arc<plans::State>>,
    Path(path): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Body,
) -> Result<StatusCode> {
    let plan = state.get(&only(&query, "plan_id")?).await?;
    let entry = plan
        .request
        .files
        .iter()
        .find(|f| f.path == path && f.role == AssetRole::SiteFile)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let _guard = state.writes.lock().await;
    let (temp, _) = receive(body, entry.size, Some(&entry.sha256), &state.root).await?;
    temp.install(&state.root, &entry.path).map_err(bad)?;
    Ok(StatusCode::NO_CONTENT)
}
pub async fn object(
    State(state): State<Arc<plans::State>>,
    Path(key): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Body,
) -> Result<(StatusCode, HeaderMap)> {
    let token = only(&query, "upload_token")?;
    let entry = {
        let registry = state.registry.lock().await;
        registry
            .plans
            .values()
            .find_map(|p| {
                p.singles
                    .get(&token)
                    .map(|f| (p.request.site.clone(), f.clone()))
            })
            .ok_or(StatusCode::NOT_FOUND)?
    };
    if cdn_object_key(&entry.0, &entry.1.path, &entry.1.sha256).map_err(bad)? != key {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (temp, etag) = receive(body, entry.1.size, Some(&entry.1.sha256), &state.cdn).await?;
    let _guard = state.writes.lock().await;
    temp.install(&state.cdn, &key).map_err(bad)?;
    let mut headers = HeaderMap::new();
    headers.insert("etag", HeaderValue::from_str(&etag).map_err(io)?);
    Ok((StatusCode::OK, headers))
}
pub async fn get_object(
    State(state): State<Arc<plans::State>>,
    Path(key): Path<String>,
) -> Result<Response> {
    validate_relative_path(&key).map_err(bad)?;
    // Only content resolved by a saved plan belongs to the public object namespace.
    let entry = {
        let registry = state.registry.lock().await;
        registry
            .plans
            .values()
            .flat_map(|p| p.response.assets.iter())
            .find(|a| a.key == key)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?
    };
    let mut file = storage::read(&state.cdn, &key).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            StatusCode::NOT_FOUND
        } else {
            bad(e)
        }
    })?;
    if hash_reader(&mut file).map_err(io)? != (entry.size, entry.sha256) {
        return Err(StatusCode::BAD_REQUEST);
    }
    file.seek(SeekFrom::Start(0)).map_err(io)?;
    let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));
    Ok(Response::builder()
        .header("content-length", entry.size)
        .body(Body::from_stream(stream))
        .map_err(io)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    #[tokio::test]
    async fn cancelled_stream_removes_temporary() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        let dir = tempfile::tempdir().unwrap();
        let staging = storage::directory(dir.path()).unwrap();
        let (_writer, reader) = tokio::io::duplex(3);
        let body = Body::from_stream(tokio_util::io::ReaderStream::new(reader));
        let mut pending = Box::pin(receive(body, 3, None, &staging));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(pending.as_mut().poll(&mut cx).is_pending());
        drop(pending);
        assert!(storage::inventory(&staging).unwrap().is_empty());
    }
    #[tokio::test]
    async fn verified_bodies_and_preservation() {
        let dir = tempfile::tempdir().unwrap();
        let staging = storage::directory(&dir.path().join("stage")).unwrap();
        let root = storage::directory(&dir.path().join("root")).unwrap();
        let digest = hash_reader(&b"old"[..]).unwrap().1;
        let (t, _) = receive(Body::from("old"), 3, Some(&digest), &staging)
            .await
            .unwrap();
        t.install(&root, "file").unwrap();
        for body in ["bad", "ol", "long"] {
            assert!(receive(Body::from(body), 3, Some(&digest), &staging)
                .await
                .is_err());
        }
        let mut bytes = vec![];
        storage::read(&root, "file")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"old");
        assert!(storage::inventory(&staging).unwrap().is_empty());
        assert!(receive(
            Body::empty(),
            0,
            Some(&hash_reader(&b""[..]).unwrap().1),
            &staging
        )
        .await
        .is_ok());
        let bytes = vec![42; CHUNK_BYTES as usize];
        let digest = hash_reader(&bytes[..]).unwrap().1;
        assert!(
            receive(Body::from(bytes), CHUNK_BYTES, Some(&digest), &staging)
                .await
                .is_ok()
        );
        assert_eq!(
            receive(
                Body::from(vec![0; CHUNK_BYTES as usize + 1]),
                CHUNK_BYTES,
                None,
                &staging
            )
            .await
            .err(),
            Some(StatusCode::PAYLOAD_TOO_LARGE)
        );
    }
}
