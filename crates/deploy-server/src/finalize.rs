use crate::{
    plans::{self, bad, io, Result},
    storage,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use deploy_core::*;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    sync::Arc,
};

pub(crate) fn verify(root: &File, expected: &ReleaseManifest) -> Result<()> {
    let public = storage::open_directory(root, "public").map_err(bad)?;
    let actual = storage::inventory(&public).map_err(bad)?;
    if actual
        != expected
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    for file in &expected.files {
        if hash_reader(storage::read(&public, &file.path).map_err(bad)?).map_err(io)?
            != (file.size, file.sha256.clone())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    let metadata: ReleaseManifest =
        serde_json::from_reader(storage::read(root, "release.json").map_err(bad)?).map_err(bad)?;
    if metadata != *expected {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

pub async fn finalize(
    State(state): State<Arc<plans::State>>,
    Path(id): Path<String>,
) -> Result<Json<ReleaseManifest>> {
    let _collection = state.collection.read().await;
    let plan = state.get(&id).await?;
    // The exclusive guard is the finalizing state. An error drops it back to pending.
    let mut lifecycle = plan.lifecycle.write().await;
    plan.open()?;
    if let Some(manifest) = lifecycle.as_ref() {
        return Ok(Json(manifest.clone()));
    }
    let expected = manifest_for(&id, &plan.request, &plan.response.assets);
    for asset in &plan.response.assets {
        if hash_reader(storage::read(&state.cdn, &asset.key).map_err(bad)?).map_err(io)?
            != (asset.size, asset.sha256.clone())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    // A rename can succeed before its directory sync fails. Reconcile that
    // complete envelope on retry without rebuilding or replacing it.
    match storage::open_directory(&state.candidates, &id) {
        Ok(root) => {
            verify(&root, &expected)?;
            storage::sync_tree(&root).map_err(io)?;
            state.candidates.sync_all().map_err(io)?;
            state.work.sync_all().map_err(io)?;
            plan.open()?;
            *lifecycle = Some(expected.clone());
            return Ok(Json(expected));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(bad(e)),
    }
    // Count serialized metadata without allocating a second manifest buffer.
    struct Counter(u64);
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| std::io::Error::other("metadata size overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(1); // final newline
    serde_json::to_writer(&mut counter, &expected).map_err(io)?;
    let bytes = expected
        .files
        .iter()
        .try_fold(counter.0, |sum, file| sum.checked_add(file.size))
        .ok_or(StatusCode::PAYLOAD_TOO_LARGE)?;
    let reservation = state.candidate(bytes)?;
    let mut candidate = storage::Candidate::new(&state.work).map_err(io)?;
    candidate.reservation = Some(reservation);
    let public = storage::subdirectory(&candidate.root, "public").map_err(io)?;
    let mut buffer = [0u8; 64 * 1024];
    for file in &expected.files {
        plan.open()?;
        let mut source = storage::blob(&state.cas, &file.sha256, file.size)
            .map_err(bad)?
            .ok_or(StatusCode::BAD_REQUEST)?;
        let mut temp = storage::Temporary::new(&public).map_err(io)?;
        let mut count = 0u64;
        loop {
            let n = source.read(&mut buffer).map_err(io)?;
            if n == 0 {
                break;
            }
            plan.open()?;
            count += n as u64;
            if count > file.size {
                return Err(StatusCode::BAD_REQUEST);
            }
            temp.file.write_all(&buffer[..n]).map_err(io)?;
        }
        temp.file.seek(SeekFrom::Start(0)).map_err(io)?;
        if hash_reader(&mut temp.file).map_err(io)? != (file.size, file.sha256.clone()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        plan.open()?;
        temp.install(&public, &file.path).map_err(io)?;
    }
    plan.open()?;
    let mut metadata = storage::Temporary::new(&candidate.root).map_err(io)?;
    serde_json::to_writer(&mut metadata.file, &expected).map_err(io)?;
    metadata.file.write_all(b"\n").map_err(io)?;
    metadata
        .install(&candidate.root, "release.json")
        .map_err(io)?;
    verify(&candidate.root, &expected)?;
    plan.open()?;
    let published = candidate.publish(&state.candidates, &id, plan.expires);
    // A rename followed by a failed sync still leaves physical evidence. Keep
    // its charge until explicit cleanup, even when this request reports failure.
    if candidate.published() {
        state.retain(&id, candidate.reservation.take().unwrap());
    }
    plan.open()?;
    published.map_err(io)?;
    *lifecycle = Some(expected.clone());
    Ok(Json(expected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    async fn setup() -> (tempfile::TempDir, Arc<plans::State>) {
        let d = tempfile::tempdir().unwrap();
        let s = Arc::new(
            plans::State::new(
                storage::directory(&d.path().join("root")).unwrap(),
                storage::directory(&d.path().join("cdn")).unwrap(),
                "http://127.0.0.1:1".into(),
            )
            .unwrap(),
        );
        (d, s)
    }
    fn entry(path: &str, bytes: &[u8]) -> FileEntry {
        let (size, sha256) = hash_reader(bytes).unwrap();
        FileEntry {
            path: path.into(),
            size,
            sha256,
            role: AssetRole::SiteFile,
        }
    }
    async fn plan(s: &Arc<plans::State>, files: Vec<FileEntry>) -> PlanResponse {
        plans::plan(
            State(s.clone()),
            Json(PlanRequest {
                site: "local".into(),
                target: "live".into(),
                files,
            }),
        )
        .await
        .unwrap()
        .0
    }
    async fn upload(s: &Arc<plans::State>, p: &PlanResponse, bytes: &'static str) {
        crate::uploads::site(
            State(s.clone()),
            Path((p.plan_id.clone(), hash_reader(bytes.as_bytes()).unwrap().1)),
            Body::from(bytes),
        )
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn exact_envelopes_retry_deletion_and_copy_independence() {
        use std::os::unix::fs::MetadataExt;
        let (d, s) = setup().await;
        let a = plan(
            &s,
            vec![
                entry("release.json", b"user"),
                entry("nested/alias", b"user"),
                entry("obsolete", b"old"),
            ],
        )
        .await;
        upload(&s, &a, "user").await;
        upload(&s, &a, "old").await;
        let ma = finalize(State(s.clone()), Path(a.plan_id.clone()))
            .await
            .unwrap()
            .0;
        let root_a = d.path().join("root/staging").join(&a.plan_id);
        let manifest_inode = std::fs::metadata(root_a.join("release.json"))
            .unwrap()
            .ino();
        assert_eq!(
            std::fs::read(root_a.join("public/release.json")).unwrap(),
            b"user"
        );
        let b = plan(
            &s,
            vec![
                entry("release.json", b"new"),
                entry("nested/alias", b"user"),
            ],
        )
        .await;
        upload(&s, &b, "new").await;
        assert_eq!(
            finalize(State(s.clone()), Path(b.plan_id.clone()))
                .await
                .unwrap()
                .0
                .files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["nested/alias", "release.json"]
        );
        let root_b = d.path().join("root/staging").join(&b.plan_id);
        assert!(!root_b.join("public/obsolete").exists());
        assert_eq!(
            std::fs::read(root_a.join("public/obsolete")).unwrap(),
            b"old"
        );
        assert_eq!(
            finalize(State(s.clone()), Path(a.plan_id.clone()))
                .await
                .unwrap()
                .0,
            ma
        );
        assert_eq!(
            std::fs::metadata(root_a.join("release.json"))
                .unwrap()
                .ino(),
            manifest_inode
        );
        std::fs::write(root_b.join("public/nested/alias"), b"changed").unwrap();
        assert_eq!(
            std::fs::read(root_a.join("public/nested/alias")).unwrap(),
            b"user"
        );
        assert_eq!(
            hash_reader(
                storage::blob(&s.cas, &hash_reader(&b"user"[..]).unwrap().1, 4)
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            hash_reader(&b"user"[..]).unwrap()
        );
        let empty = plan(&s, vec![]).await;
        assert!(finalize(State(s.clone()), Path(empty.plan_id.clone()))
            .await
            .unwrap()
            .0
            .files
            .is_empty());
        assert!(storage::inventory(
            &storage::open_directory(&s.candidates, &format!("{}/public", empty.plan_id)).unwrap()
        )
        .unwrap()
        .is_empty());
    }
    #[tokio::test]
    async fn visible_incomplete_envelopes_are_never_completed_or_overwritten() {
        for (metadata, complete_public) in [
            (b"{".as_slice(), true),
            (b"{}".as_slice(), true),
            (b"{".as_slice(), false),
        ] {
            let (d, s) = setup().await;
            let p = plan(&s, vec![entry("index.html", b"abc")]).await;
            upload(&s, &p, "abc").await;
            let envelope = d.path().join("root/staging").join(&p.plan_id);
            std::fs::create_dir_all(envelope.join("public")).unwrap();
            std::fs::write(envelope.join("release.json"), metadata).unwrap();
            if complete_public {
                std::fs::write(envelope.join("public/index.html"), b"abc").unwrap();
            }
            // Neither invalid metadata nor missing site bytes may be repaired
            // inside a visible candidate. Preserve evidence and fail closed.
            assert_eq!(
                finalize(State(s.clone()), Path(p.plan_id.clone()))
                    .await
                    .err(),
                Some(StatusCode::BAD_REQUEST)
            );
            assert_eq!(
                std::fs::read(envelope.join("release.json")).unwrap(),
                metadata
            );
            assert_eq!(envelope.join("public/index.html").exists(), complete_public);
            assert!(s.get(&p.plan_id).await.unwrap().pending().await.is_ok());
        }
    }
    #[tokio::test]
    async fn missing_and_corrupt_content_clean_attempt_and_allow_retry() {
        let (d, s) = setup().await;
        let p = plan(&s, vec![entry("a", b"abc"), entry("z/missing", b"zzz")]).await;
        upload(&s, &p, "abc").await;
        assert_eq!(
            finalize(State(s.clone()), Path(p.plan_id.clone()))
                .await
                .err(),
            Some(StatusCode::BAD_REQUEST)
        );
        assert!(!d.path().join("root/staging").join(&p.plan_id).exists());
        assert_eq!(
            std::fs::read_dir(d.path().join("root/work"))
                .unwrap()
                .count(),
            1
        ); // multipart only
        assert!(s.get(&p.plan_id).await.unwrap().pending().await.is_ok());
        upload(&s, &p, "zzz").await;
        let hash = hash_reader(&b"abc"[..]).unwrap().1;
        let path = d
            .path()
            .join("root/blobs/sha256")
            .join(storage::blob_path(&hash).unwrap());
        std::fs::write(&path, b"bad").unwrap();
        assert!(finalize(State(s.clone()), Path(p.plan_id.clone()))
            .await
            .is_err());
        std::fs::write(&path, b"abc").unwrap(); // fixture repair, never automatic service repair
        assert_eq!(
            finalize(State(s.clone()), Path(p.plan_id))
                .await
                .unwrap()
                .0
                .files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["a", "z/missing"]
        );
    }
    #[tokio::test]
    async fn finalize_waits_for_site_body_and_freezes_writes() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        use tokio::io::AsyncWriteExt;
        let (_d, s) = setup().await;
        let p = plan(&s, vec![entry("a", b"abc")]).await;
        let digest = p.missing_blobs[0].sha256.clone();
        let (mut writer, reader) = tokio::io::duplex(3);
        let mut incoming = Box::pin(crate::uploads::site(
            State(s.clone()),
            Path((p.plan_id.clone(), digest.clone())),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        let mut finishing = Box::pin(finalize(State(s.clone()), Path(p.plan_id.clone())));
        assert!(finishing.as_mut().poll(&mut cx).is_pending());
        writer.write_all(b"abc").await.unwrap();
        writer.shutdown().await.unwrap();
        incoming.await.unwrap();
        assert_eq!(finishing.await.unwrap().0.files[0].sha256, digest);
        assert_eq!(
            crate::uploads::site(State(s), Path((p.plan_id, digest)), Body::from("abc"))
                .await
                .err(),
            Some(StatusCode::CONFLICT)
        );
    }
    #[tokio::test]
    async fn finalize_waits_for_cdn_body_and_rejects_missing_or_corrupt_asset() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        use tokio::io::AsyncWriteExt;
        let (_d, s) = setup().await;
        let mut asset = entry("cdn/asset", b"abc");
        asset.role = AssetRole::CdnAsset;
        let p = plan(&s, vec![asset]).await;
        assert!(finalize(State(s.clone()), Path(p.plan_id.clone()))
            .await
            .is_err());
        let CdnUploadPlan::SinglePut { key, put_url, .. } = &p.cdn_uploads[0] else {
            panic!()
        };
        let mut t = storage::Temporary::new(&s.cdn).unwrap();
        t.file.write_all(b"bad").unwrap();
        t.install(&s.cdn, key).unwrap();
        assert!(finalize(State(s.clone()), Path(p.plan_id.clone()))
            .await
            .is_err());
        let query = axum::extract::Query(std::collections::HashMap::from([(
            "upload_token".into(),
            put_url.split("upload_token=").nth(1).unwrap().into(),
        )]));
        let (mut writer, reader) = tokio::io::duplex(3);
        let mut incoming = Box::pin(crate::uploads::object(
            State(s.clone()),
            Path(key.clone()),
            query,
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        let mut finishing = Box::pin(finalize(State(s.clone()), Path(p.plan_id.clone())));
        assert!(finishing.as_mut().poll(&mut cx).is_pending());
        writer.write_all(b"abc").await.unwrap();
        writer.shutdown().await.unwrap();
        incoming.await.unwrap();
        assert_eq!(
            finishing.await.unwrap().0.assets,
            p.assets.iter().map(|a| a.url.clone()).collect::<Vec<_>>()
        );
    }
    #[tokio::test]
    async fn reconcile_completed_rename_without_replacing_candidate() {
        use std::os::unix::fs::MetadataExt;
        let (d, s) = setup().await;
        let p = plan(&s, vec![entry("a", b"abc")]).await;
        upload(&s, &p, "abc").await;
        let expected = finalize(State(s.clone()), Path(p.plan_id.clone()))
            .await
            .unwrap()
            .0;
        let root = d.path().join("root/staging").join(&p.plan_id);
        let inode = std::fs::metadata(root.join("release.json")).unwrap().ino();
        let saved = s.get(&p.plan_id).await.unwrap();
        // Model directory-sync failure after the atomic rename but before the
        // in-memory outcome was recorded. A bad envelope must not be accepted.
        *saved.lifecycle.write().await = None;
        std::fs::write(root.join("public/a"), b"bad").unwrap();
        assert_eq!(
            finalize(State(s.clone()), Path(p.plan_id.clone()))
                .await
                .err(),
            Some(StatusCode::BAD_REQUEST)
        );
        std::fs::write(root.join("public/a"), b"abc").unwrap();
        assert_eq!(
            finalize(State(s.clone()), Path(p.plan_id.clone()))
                .await
                .unwrap()
                .0,
            expected
        );
        assert_eq!(
            std::fs::metadata(root.join("release.json")).unwrap().ino(),
            inode
        );
        assert_eq!(
            crate::uploads::site(
                State(s),
                Path((p.plan_id, expected.files[0].sha256.clone())),
                Body::from("abc")
            )
            .await
            .err(),
            Some(StatusCode::CONFLICT)
        );
    }
}
