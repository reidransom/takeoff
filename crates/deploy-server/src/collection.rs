//! Trusted Dash supplies durable roots; private capabilities and restart evidence
//! remain additional roots even when Dash has not yet persisted a response.
use crate::{
    finalize,
    plans::{bad, io, Result, State},
    storage,
};
use axum::{extract::State as ExtractState, http::StatusCode, Json};
use deploy_core::{validate_digest, validate_site, ReleaseManifest, MAX_SITE_FILE_BYTES};
use std::{collections::BTreeSet, sync::Arc};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionRequest {
    pub blobs: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct CollectionResponse {
    pub deleted_blobs: Vec<String>,
}

pub async fn collect(
    ExtractState(state): ExtractState<Arc<State>>,
    Json(request): Json<CollectionRequest>,
) -> Result<Json<CollectionResponse>> {
    let mut roots = BTreeSet::new();
    for digest in request.blobs {
        validate_digest(&digest).map_err(bad)?;
        roots.insert(digest);
    }
    // Never acquire a plan lifecycle guard here. Writers acquire this lock
    // before lifecycle, so the exclusive guard drains every reference creator.
    let _collection = state.collection.write().await;
    {
        let registry = state.registry.lock().await;
        for plan in registry.plans.values().filter(|plan| plan.open().is_ok()) {
            roots.extend(plan.blobs.keys().cloned());
        }
    }
    // Candidates survive lost finalize responses and process restarts. Resolve
    // all evidence before the first unlink; malformed/missing metadata blocks GC.
    for id in storage::directories(&state.candidates).map_err(io)? {
        let candidate = storage::open_directory(&state.candidates, &id).map_err(io)?;
        let manifest: ReleaseManifest =
            serde_json::from_reader(storage::read(&candidate, "release.json").map_err(io)?)
                .map_err(io)?;
        if manifest.version != 1 || manifest.upload_id != id || uuid::Uuid::parse_str(&id).is_err()
        {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        validate_site(&manifest.site).map_err(io)?;
        validate_site(&manifest.target).map_err(io)?;
        for file in &manifest.files {
            validate_digest(&file.sha256).map_err(io)?;
            if file.size > MAX_SITE_FILE_BYTES {
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
        finalize::verify(&candidate, &manifest).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        roots.extend(manifest.files.into_iter().map(|file| file.sha256));
    }
    let mut obsolete = Vec::new();
    for (digest, size) in storage::cas_digests(&state.cas).map_err(io)? {
        if roots.contains(&digest) {
            continue;
        }
        if size > MAX_SITE_FILE_BYTES
            || storage::blob(&state.cas, &digest, size)
                .map_err(io)?
                .is_none()
        {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        obsolete.push(digest);
    }
    // Complete preflight above makes unresolved evidence fail closed, including
    // when an interrupted earlier collection is retried. Each unlink is synced.
    for digest in &obsolete {
        storage::remove_blob(&state.cas, digest).map_err(io)?;
    }
    Ok(Json(CollectionResponse {
        deleted_blobs: obsolete,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{plans, uploads};
    use axum::{body::Body, extract::Path};
    use deploy_core::{hash_reader, AssetRole, FileEntry, PlanRequest, PlanResponse};
    use std::{
        future::Future,
        io::Write,
        task::{Context, Waker},
        time::Duration,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn state(path: &std::path::Path) -> Arc<State> {
        Arc::new(
            State::with_limits(
                storage::directory(&path.join("root")).unwrap(),
                storage::directory(&path.join("cdn")).unwrap(),
                "http://127.0.0.1:1".into(),
                plans::Limits {
                    plan_ttl_seconds: 60,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    }

    fn request(target: &str, bytes: &[u8]) -> PlanRequest {
        let (size, sha256) = hash_reader(bytes).unwrap();
        PlanRequest {
            site: "local".into(),
            target: target.into(),
            files: vec![FileEntry {
                path: "index.html".into(),
                size,
                sha256,
                role: AssetRole::SiteFile,
            }],
        }
    }

    fn install(state: &State, bytes: &[u8]) -> String {
        let (size, digest) = hash_reader(bytes).unwrap();
        let mut temp = storage::Temporary::new(&state.cas).unwrap();
        temp.file.write_all(bytes).unwrap();
        storage::install_blob(temp, &state.cas, &digest, size).unwrap();
        digest
    }

    async fn plan(state: &Arc<State>, target: &str, bytes: &[u8]) -> PlanResponse {
        plans::plan(ExtractState(state.clone()), Json(request(target, bytes)))
            .await
            .unwrap()
            .0
    }

    async fn gc(state: &Arc<State>, roots: Vec<String>) -> Result<Vec<String>> {
        collect(
            ExtractState(state.clone()),
            Json(CollectionRequest { blobs: roots }),
        )
        .await
        .map(|response| response.0.deleted_blobs)
    }

    fn present(state: &State, bytes: &[u8]) -> bool {
        let (size, digest) = hash_reader(bytes).unwrap();
        storage::blob(&state.cas, &digest, size).unwrap().is_some()
    }

    #[tokio::test(start_paused = true)]
    async fn shared_caller_roots_live_plans_and_exact_expiry_boundary() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let retained = install(&s, b"retained shared");
        let expired = install(&s, b"expired");
        let live = install(&s, b"live shared");
        let old = plan(&s, "live", b"expired").await;
        let mut cdn = storage::Temporary::new(&s.cdn).unwrap();
        cdn.file.write_all(b"never collect CDN").unwrap();
        cdn.install(&s.cdn, "neighbor/object").unwrap();
        tokio::time::advance(Duration::from_secs(59)).await;
        let newer = plan(&s, "preview", b"live shared").await;
        let shared = plan(&s, "other", b"live shared").await;
        assert!(gc(&s, vec![retained.clone(), retained.clone()])
            .await
            .unwrap()
            .is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(s.get(&old.plan_id).await.err(), Some(StatusCode::GONE));
        assert_eq!(gc(&s, vec![retained.clone()]).await.unwrap(), vec![expired]);
        assert!(present(&s, b"retained shared"));
        assert!(present(&s, b"live shared"));
        s.close(&newer.plan_id).await.unwrap();
        assert!(gc(&s, vec![retained.clone()]).await.unwrap().is_empty());
        s.close(&shared.plan_id).await.unwrap();
        assert_eq!(gc(&s, vec![retained.clone()]).await.unwrap(), vec![live]);
        assert_eq!(gc(&s, vec![]).await.unwrap(), vec![retained]);
        assert!(gc(&s, vec![]).await.unwrap().is_empty());
        assert_eq!(
            std::fs::read(d.path().join("cdn/neighbor/object")).unwrap(),
            b"never collect CDN"
        );
    }

    #[tokio::test]
    async fn restart_keeps_visible_candidates_and_shared_durable_roots() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let digest = install(&s, b"candidate");
        let p = plan(&s, "live", b"candidate").await;
        assert!(p.missing_blobs.is_empty());
        let manifest = finalize::finalize(ExtractState(s.clone()), Path(p.plan_id.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(manifest.files[0].sha256, digest);
        let garbage = install(&s, b"garbage");
        assert_eq!(gc(&s, vec![]).await.unwrap(), vec![garbage]);
        drop(s);
        let s = state(d.path());
        assert!(s.registry.lock().await.plans.is_empty());
        assert!(gc(&s, vec![]).await.unwrap().is_empty());
        assert!(present(&s, b"candidate"));
        s.close(&p.plan_id).await.unwrap();
        assert!(gc(&s, vec![digest.clone()]).await.unwrap().is_empty());
        drop(s);
        let s = state(d.path());
        assert_eq!(gc(&s, vec![]).await.unwrap(), vec![digest]);
        assert!(gc(&s, vec![]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn unresolved_candidate_metadata_blocks_every_unlink() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let digest = install(&s, b"candidate");
        let p = plan(&s, "live", b"candidate").await;
        let manifest = finalize::finalize(ExtractState(s.clone()), Path(p.plan_id.clone()))
            .await
            .unwrap()
            .0;
        install(&s, b"garbage");
        let metadata = d
            .path()
            .join("root/staging")
            .join(&p.plan_id)
            .join("release.json");
        let mut missing_file = manifest.clone();
        missing_file.files.clear();
        let mut invalid_digest = manifest.clone();
        invalid_digest.files[0].sha256 = "not-a-digest".into();
        let mut wrong_version = manifest.clone();
        wrong_version.version = 2;
        for bytes in [
            b"{".to_vec(),
            serde_json::to_vec(&missing_file).unwrap(),
            serde_json::to_vec(&invalid_digest).unwrap(),
            serde_json::to_vec(&wrong_version).unwrap(),
        ] {
            std::fs::write(&metadata, bytes).unwrap();
            assert_eq!(
                gc(&s, vec![]).await.err(),
                Some(StatusCode::INTERNAL_SERVER_ERROR)
            );
            assert!(present(&s, b"candidate"));
            assert!(present(&s, b"garbage"));
        }
        std::fs::remove_file(&metadata).unwrap();
        assert_eq!(
            gc(&s, vec![]).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert!(present(&s, b"garbage"));
        std::fs::write(&metadata, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let unknown = d.path().join("root/staging/unresolved");
        std::fs::create_dir(&unknown).unwrap();
        assert_eq!(
            gc(&s, vec![]).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert!(present(&s, b"garbage"));
        std::fs::remove_dir(unknown).unwrap();
        assert_eq!(gc(&s, vec![]).await.unwrap().len(), 1);
        assert!(present(&s, b"candidate"));
        assert!(storage::read(&s.cas, &storage::blob_path(&digest).unwrap()).is_ok());
    }

    #[tokio::test]
    async fn only_verified_owned_digest_paths_are_deleted_without_following_links() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let digest = install(&s, b"garbage");
        let cas = d.path().join("root/blobs/sha256");
        std::fs::write(cas.join("unknown"), b"unknown evidence").unwrap();
        let foreign = d.path().join("foreign");
        std::fs::write(&foreign, b"foreign bytes").unwrap();
        let linked_digest = "f".repeat(64);
        std::fs::create_dir(cas.join("ff")).unwrap();
        let linked = cas.join("ff").join(&linked_digest);
        symlink(&foreign, &linked).unwrap();
        assert_eq!(
            gc(&s, vec![]).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert!(present(&s, b"garbage"));
        assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign bytes");
        std::fs::remove_file(&linked).unwrap();
        std::fs::write(&linked, b"wrong digest bytes").unwrap();
        assert_eq!(
            gc(&s, vec![]).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert!(present(&s, b"garbage"));
        std::fs::remove_file(&linked).unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::remove_dir(cas.join("ff")).unwrap();
        symlink(&outside, cas.join("ff")).unwrap();
        assert_eq!(
            gc(&s, vec![]).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert!(present(&s, b"garbage"));
        std::fs::remove_file(cas.join("ff")).unwrap();
        let candidate_link = d.path().join("root/staging/unknown");
        symlink(&outside, &candidate_link).unwrap();
        assert_eq!(
            gc(&s, vec![]).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        std::fs::remove_file(candidate_link).unwrap();
        assert_eq!(gc(&s, vec![]).await.unwrap(), vec![digest]);
        assert_eq!(
            std::fs::read(cas.join("unknown")).unwrap(),
            b"unknown evidence"
        );
        assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign bytes");
    }

    #[tokio::test]
    async fn preparation_missing_scan_and_registration_are_one_gc_barrier() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        install(&s, b"reusable");
        // Preparation has scanned the existing blob but cannot register yet.
        let registry = s.registry.lock().await;
        let mut preparing = Box::pin(plans::plan(
            ExtractState(s.clone()),
            Json(request("live", b"reusable")),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(preparing.as_mut().poll(&mut cx).is_pending());
        let mut collecting = Box::pin(gc(&s, vec![]));
        assert!(collecting.as_mut().poll(&mut cx).is_pending());
        drop(registry);
        let p = preparing.await.unwrap().0;
        assert!(p.missing_blobs.is_empty());
        assert!(collecting.await.unwrap().is_empty());
        let manifest = finalize::finalize(ExtractState(s.clone()), Path(p.plan_id))
            .await
            .unwrap()
            .0;
        assert_eq!(
            manifest.files[0].sha256,
            hash_reader(&b"reusable"[..]).unwrap().1
        );
        assert!(present(&s, b"reusable"));
    }

    #[tokio::test]
    async fn gc_before_preparation_reports_deleted_content_as_missing() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let digest = install(&s, b"reusable");
        let registry = s.registry.lock().await;
        let mut collecting = Box::pin(gc(&s, vec![]));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(collecting.as_mut().poll(&mut cx).is_pending());
        let mut preparing = Box::pin(plans::plan(
            ExtractState(s.clone()),
            Json(request("live", b"reusable")),
        ));
        assert!(preparing.as_mut().poll(&mut cx).is_pending());
        drop(registry);
        assert_eq!(collecting.await.unwrap(), vec![digest.clone()]);
        let p = preparing.await.unwrap().0;
        assert_eq!(p.missing_blobs[0].sha256, digest);
        uploads::site(
            ExtractState(s.clone()),
            Path((p.plan_id.clone(), digest)),
            Body::from("reusable"),
        )
        .await
        .unwrap();
        let manifest = finalize::finalize(ExtractState(s.clone()), Path(p.plan_id))
            .await
            .unwrap()
            .0;
        assert_eq!(manifest.files[0].sha256, p.missing_blobs[0].sha256);
        assert!(present(&s, b"reusable"));
    }

    #[tokio::test]
    async fn upload_install_and_finalize_drain_before_gc_marks_candidates() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let p = plan(&s, "live", b"uploaded").await;
        let garbage = install(&s, b"garbage");
        let (mut writer, reader) = tokio::io::duplex(64);
        let mut incoming = Box::pin(uploads::site(
            ExtractState(s.clone()),
            Path((p.plan_id.clone(), p.missing_blobs[0].sha256.clone())),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        let mut finalizing = Box::pin(finalize::finalize(
            ExtractState(s.clone()),
            Path(p.plan_id.clone()),
        ));
        assert!(finalizing.as_mut().poll(&mut cx).is_pending());
        let mut collecting = Box::pin(gc(&s, vec![]));
        assert!(collecting.as_mut().poll(&mut cx).is_pending());
        writer.write_all(b"uploaded").await.unwrap();
        writer.shutdown().await.unwrap();
        assert_eq!(incoming.await.unwrap(), StatusCode::NO_CONTENT);
        assert_eq!(finalizing.await.unwrap().0.files[0].size, 8);
        assert_eq!(collecting.await.unwrap(), vec![garbage]);
        assert!(present(&s, b"uploaded"));
        assert_eq!(
            std::fs::read(
                d.path()
                    .join("root/staging")
                    .join(&p.plan_id)
                    .join("public/index.html")
            )
            .unwrap(),
            b"uploaded"
        );
    }

    #[tokio::test]
    async fn close_interrupts_stalled_upload_even_with_gc_queued_first() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let p = plan(&s, "live", b"uploaded").await;
        let digest = install(&s, b"garbage");
        let (_writer, reader) = tokio::io::duplex(1);
        let mut incoming = Box::pin(uploads::site(
            ExtractState(s.clone()),
            Path((p.plan_id.clone(), p.missing_blobs[0].sha256.clone())),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        let mut collecting = Box::pin(gc(&s, vec![]));
        assert!(collecting.as_mut().poll(&mut cx).is_pending());
        let mut closing = Box::pin(s.close(&p.plan_id));
        assert!(closing.as_mut().poll(&mut cx).is_pending());
        assert_eq!(incoming.await.err(), Some(StatusCode::GONE));
        assert_eq!(collecting.await.unwrap(), vec![digest]);
        closing.await.unwrap();
        assert!(s.registry.lock().await.plans.is_empty());
    }

    #[tokio::test]
    async fn http_gc_contract_rejects_invalid_roots_before_deleting() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let retained = install(&s, b"retained");
        let obsolete = install(&s, b"obsolete");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = crate::app(s.clone(), 1024 * 1024);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        for (body, expected) in [
            (serde_json::json!({"blobs": ["bad"]}), "400"),
            (
                serde_json::json!({"blobs": [retained.clone(), "../escape"]}),
                "400",
            ),
            (
                serde_json::json!({"blobs": [retained.clone()], "unknown": true}),
                "422",
            ),
            (
                serde_json::json!({"blobs": [retained.clone(), retained.clone()]}),
                "200",
            ),
        ] {
            let body = serde_json::to_vec(&body).unwrap();
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            let headers = format!(
                "POST /v0/gc HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
                .await
                .unwrap()
                .unwrap();
            let response = String::from_utf8(response).unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {expected}")),
                "{response}"
            );
            if expected == "200" {
                let payload: serde_json::Value =
                    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(
                    payload,
                    serde_json::json!({"deleted_blobs": [obsolete.clone()]})
                );
            } else {
                assert!(present(&s, b"obsolete"));
            }
            assert!(present(&s, b"retained"));
        }
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_mark_restart_and_expired_candidate_preserve_evidence() {
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let digest = install(&s, b"candidate");
        let garbage = install(&s, b"garbage");
        let p = plan(&s, "live", b"candidate").await;
        let manifest = finalize::finalize(ExtractState(s.clone()), Path(p.plan_id.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(manifest.files[0].sha256, digest);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(s.get(&p.plan_id).await.err(), Some(StatusCode::GONE));
        // Interrupt an actual collection after exclusive coordination, before
        // its registry snapshot. No runtime fault switch or timing assumption.
        let registry = s.registry.lock().await;
        let mut collecting = Box::pin(gc(&s, vec![]));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(collecting.as_mut().poll(&mut cx).is_pending());
        drop(collecting);
        drop(registry);
        assert!(present(&s, b"candidate"));
        assert!(present(&s, b"garbage"));
        assert_eq!(gc(&s, vec![]).await.unwrap(), vec![garbage]);
        assert!(present(&s, b"candidate"));
        drop(s);
        let s = state(d.path());
        assert!(gc(&s, vec![]).await.unwrap().is_empty());
        assert!(present(&s, b"candidate"));
        s.close(&p.plan_id).await.unwrap();
        assert_eq!(gc(&s, vec![]).await.unwrap(), vec![digest]);
    }
}
