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

#[cfg(test)]
pub async fn receive(
    body: Body,
    expected: u64,
    digest: Option<&str>,
    staging: &std::fs::File,
) -> Result<(storage::Temporary, String)> {
    receive_inner(body, expected, digest, staging, None).await
}
async fn receive_inner(
    mut body: Body,
    expected: u64,
    digest: Option<&str>,
    staging: &std::fs::File,
    plan: Option<&plans::Plan>,
) -> Result<(storage::Temporary, String)> {
    let mut temp = storage::Temporary::new(staging).map_err(io)?;
    let mut count = 0u64;
    let mut hash = Sha256::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(bad)?;
        if let Ok(bytes) = frame.into_data() {
            if let Some(plan) = plan {
                plan.open()?;
            }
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
pub async fn receive_for_plan(
    plan: &plans::Plan,
    body: Body,
    expected: u64,
    digest: Option<&str>,
    staging: &std::fs::File,
) -> Result<(storage::Temporary, String)> {
    plan.open()?;
    tokio::select! {
        biased;
        _ = plan.stopped() => Err(StatusCode::GONE),
        result = receive_inner(body, expected, digest, staging, Some(plan)) => {
            plan.open()?;
            result
        },
    }
}
/// Reuse bounded streaming/checksums without a trusted plan capability.
/// The caller holds a fresh Dash decision and the session installation gate.
pub async fn receive_for_session(
    session: &crate::upload_sessions::Session,
    record: &crate::upload_sessions::Record,
    body: Body,
    entry: &deploy_core::boundary::UploadFile,
    destination: &std::fs::File,
) -> crate::boundary_error::Result<storage::Temporary> {
    use crate::boundary_error::Error;
    session.open(record)?;
    tokio::select! {
        biased;
        _ = session.stopped(record.expires_at) => Err(Error::expired()),
        result = receive_inner(body,entry.size,Some(&entry.sha256),destination,None) => {
            session.open(record)?;
            result.map(|(temporary,_)| temporary).map_err(|status| {
                if status == StatusCode::INTERNAL_SERVER_ERROR { Error::storage("stream storage") }
                else { Error::new(StatusCode::UNPROCESSABLE_ENTITY,"integrity_failed","transfer","Upload size or checksum did not match") }
            })
        },
    }
}
fn only(query: &HashMap<String, String>, field: &str) -> Result<String> {
    if query.len() != 1 {
        return Err(StatusCode::BAD_REQUEST);
    }
    query.get(field).cloned().ok_or(StatusCode::BAD_REQUEST)
}
pub async fn site(
    State(state): State<Arc<plans::State>>,
    Path((id, digest)): Path<(String, String)>,
    body: Body,
) -> Result<StatusCode> {
    let _collection = state.collection.read().await;
    let plan = state.get(&id).await?;
    validate_digest(&digest).map_err(bad)?;
    let size = *plan.blobs.get(&digest).ok_or(StatusCode::BAD_REQUEST)?;
    let _pending = plan.pending().await?;
    let _reservation = state.upload(size)?;
    let (temp, _) = receive_for_plan(&plan, body, size, Some(&digest), &state.cas).await?;
    plan.open()?;
    storage::install_blob(temp, &state.cas, &digest, size).map_err(bad)?;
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
            .find_map(|p| p.singles.get(&token).map(|f| (p.clone(), f.clone())))
            .ok_or(StatusCode::NOT_FOUND)?
    };
    let _pending = entry.0.pending().await?;
    if cdn_object_key(&entry.0.request.site, &entry.1.path, &entry.1.sha256).map_err(bad)? != key {
        return Err(StatusCode::BAD_REQUEST);
    }
    let _reservation = state.upload(entry.1.size)?;
    let (temp, etag) = receive_for_plan(
        &entry.0,
        body,
        entry.1.size,
        Some(&entry.1.sha256),
        &state.cdn,
    )
    .await?;
    let _guard = state.writes.lock().await;
    entry.0.open()?;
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
            .filter(|p| p.open().is_ok())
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
    Response::builder()
        .header("content-length", entry.size)
        .body(Body::from_stream(stream))
        .map_err(io)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    async fn setup() -> (tempfile::TempDir, Arc<plans::State>, PlanResponse) {
        let dir = tempfile::tempdir().unwrap();
        let s = Arc::new(
            plans::State::new(
                storage::directory(&dir.path().join("root")).unwrap(),
                storage::directory(&dir.path().join("cdn")).unwrap(),
                "http://127.0.0.1:1".into(),
            )
            .unwrap(),
        );
        let entry = FileEntry {
            path: "a".into(),
            size: 3,
            sha256: hash_reader(&b"abc"[..]).unwrap().1,
            role: AssetRole::SiteFile,
        };
        let mut alias = entry.clone();
        alias.path = "b".into();
        let cdn = FileEntry {
            path: "cdn".into(),
            size: 1,
            sha256: hash_reader(&b"x"[..]).unwrap().1,
            role: AssetRole::CdnAsset,
        };
        let p = plans::plan(
            State(s.clone()),
            axum::Json(PlanRequest {
                site: "local".into(),
                target: "live".into(),
                files: vec![entry, alias, cdn],
            }),
        )
        .await
        .unwrap()
        .0;
        (dir, s, p)
    }
    #[tokio::test]
    async fn site_inventory_integrity_and_duplicate_puts() {
        use std::os::unix::fs::MetadataExt;
        let (_dir, s, p) = setup().await;
        let digest = p.missing_blobs[0].sha256.clone();
        for (id, hash, body, expected) in [
            (
                "unknown".to_owned(),
                digest.clone(),
                "abc",
                StatusCode::NOT_FOUND,
            ),
            (
                p.plan_id.clone(),
                "bad".into(),
                "abc",
                StatusCode::BAD_REQUEST,
            ),
            (
                p.plan_id.clone(),
                hash_reader(&b"x"[..]).unwrap().1,
                "x",
                StatusCode::BAD_REQUEST,
            ),
            (
                p.plan_id.clone(),
                digest.clone(),
                "ab",
                StatusCode::BAD_REQUEST,
            ),
            (
                p.plan_id.clone(),
                digest.clone(),
                "bad",
                StatusCode::BAD_REQUEST,
            ),
            (
                p.plan_id.clone(),
                digest.clone(),
                "abcd",
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
        ] {
            assert_eq!(
                site(State(s.clone()), Path((id, hash)), Body::from(body))
                    .await
                    .err(),
                Some(expected)
            );
            assert!(storage::blob(&s.cas, &digest, 3).unwrap().is_none());
        }
        let (a, b) = tokio::join!(
            site(
                State(s.clone()),
                Path((p.plan_id.clone(), digest.clone())),
                Body::from("abc")
            ),
            site(
                State(s.clone()),
                Path((p.plan_id.clone(), digest.clone())),
                Body::from("abc")
            )
        );
        assert_eq!(a.unwrap(), StatusCode::NO_CONTENT);
        assert_eq!(b.unwrap(), StatusCode::NO_CONTENT);
        let inode = storage::blob(&s.cas, &digest, 3)
            .unwrap()
            .unwrap()
            .metadata()
            .unwrap()
            .ino();
        site(
            State(s.clone()),
            Path((p.plan_id.clone(), digest.clone())),
            Body::from("abc"),
        )
        .await
        .unwrap();
        assert_eq!(
            storage::blob(&s.cas, &digest, 3)
                .unwrap()
                .unwrap()
                .metadata()
                .unwrap()
                .ino(),
            inode
        );
    }
    #[tokio::test]
    async fn different_private_sites_and_targets_keep_blob_inventories_bound() {
        let (_dir, state, first) = setup().await;
        let foreign_digest = hash_reader(&b"xyz"[..]).unwrap().1;
        let second = plans::plan(
            State(state.clone()),
            axum::Json(PlanRequest {
                site: "second-site".into(),
                target: "preview".into(),
                files: vec![
                    FileEntry {
                        path: "other".into(),
                        size: 3,
                        sha256: foreign_digest.clone(),
                        role: AssetRole::SiteFile,
                    },
                    FileEntry {
                        path: "cdn".into(),
                        size: 1,
                        sha256: hash_reader(&b"x"[..]).unwrap().1,
                        role: AssetRole::CdnAsset,
                    },
                ],
            }),
        )
        .await
        .unwrap()
        .0;
        let CdnUploadPlan::SinglePut {
            key: first_key,
            put_url: first_url,
            ..
        } = &first.cdn_uploads[0]
        else {
            panic!()
        };
        let CdnUploadPlan::SinglePut {
            key: second_key,
            put_url: second_url,
            ..
        } = &second.cdn_uploads[0]
        else {
            panic!()
        };
        let first_token = first_url.split("upload_token=").nth(1).unwrap();
        let second_token = second_url.split("upload_token=").nth(1).unwrap();
        for (key, token) in [(first_key, second_token), (second_key, first_token)] {
            assert_eq!(
                object(
                    State(state.clone()),
                    Path(key.clone()),
                    Query(HashMap::from([("upload_token".into(), token.into())])),
                    Body::from("x")
                )
                .await
                .err(),
                Some(StatusCode::BAD_REQUEST),
            );
        }
        object(
            State(state.clone()),
            Path(second_key.clone()),
            Query(HashMap::from([(
                "upload_token".into(),
                second_token.into(),
            )])),
            Body::from("x"),
        )
        .await
        .unwrap();
        assert_eq!(
            site(
                State(state.clone()),
                Path((first.plan_id.clone(), foreign_digest.clone())),
                Body::from("xyz")
            )
            .await
            .err(),
            Some(StatusCode::BAD_REQUEST),
        );
        let first_digest = first.missing_blobs[0].sha256.clone();
        assert_eq!(
            site(
                State(state.clone()),
                Path((second.plan_id.clone(), first_digest.clone())),
                Body::from("abc")
            )
            .await
            .err(),
            Some(StatusCode::BAD_REQUEST),
        );
        assert_eq!(
            site(
                State(state.clone()),
                Path((second.plan_id.clone(), foreign_digest)),
                Body::from("xyz")
            )
            .await
            .unwrap(),
            StatusCode::NO_CONTENT,
        );
        assert_eq!(
            site(
                State(state.clone()),
                Path((first.plan_id.clone(), first_digest)),
                Body::from("abc")
            )
            .await
            .unwrap(),
            StatusCode::NO_CONTENT,
        );
        let second_manifest =
            crate::finalize::finalize(State(state.clone()), Path(second.plan_id.clone()))
                .await
                .unwrap()
                .0;
        assert_eq!(second_manifest.site, "second-site");
        assert_eq!(second_manifest.target, "preview");
        assert_eq!(second_manifest.upload_id, second.plan_id);
        assert_eq!(second_manifest.files[0].path, "other");
    }
    #[tokio::test]
    async fn lifecycle_waits_for_body_and_freezes_site_and_cdn() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        use tokio::io::AsyncWriteExt;
        let (_dir, s, p) = setup().await;
        let saved = s.get(&p.plan_id).await.unwrap();
        let digest = p.missing_blobs[0].sha256.clone();
        let (mut writer, reader) = tokio::io::duplex(3);
        let mut upload = Box::pin(site(
            State(s.clone()),
            Path((p.plan_id.clone(), digest.clone())),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(upload.as_mut().poll(&mut cx).is_pending());
        let mut freeze = Box::pin(saved.lifecycle.write());
        assert!(freeze.as_mut().poll(&mut cx).is_pending());
        writer.write_all(b"abc").await.unwrap();
        writer.shutdown().await.unwrap();
        upload.await.unwrap();
        *freeze.await = Some(manifest_for(&p.plan_id, &saved.request, &p.assets));
        assert_eq!(
            site(
                State(s.clone()),
                Path((p.plan_id.clone(), digest)),
                Body::from("abc")
            )
            .await
            .err(),
            Some(StatusCode::CONFLICT)
        );
        let CdnUploadPlan::SinglePut { key, put_url, .. } = &p.cdn_uploads[0] else {
            panic!()
        };
        let token = put_url.split("upload_token=").nth(1).unwrap();
        assert_eq!(
            object(
                State(s),
                Path(key.clone()),
                Query(HashMap::from([("upload_token".into(), token.into())])),
                Body::from("x")
            )
            .await
            .err(),
            Some(StatusCode::CONFLICT)
        );
    }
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
