use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

pub(super) async fn complete(f: &Fixture, id: &str) -> Value {
    for (path, bytes) in [
        ("public/index.html", "abc"),
        ("private/_emails/receipt.html", "def"),
    ] {
        assert_eq!(
            f.client
                .put(f.url(&format!("/{id}/files/{path}")))
                .bearer_auth("owner-token")
                .body(bytes)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    f.client
        .post(f.url(&format!("/{id}/finalize")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}
#[tokio::test]
async fn unavailable_publication_keeps_original_build_and_observational_status() {
    let mut f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let root = f.directory.path().join("sites/example/builds").join(id);
    let inode = std::fs::metadata(&root).unwrap().ino();
    let result = complete(&f, id).await;
    assert_eq!(result["state"], "completed");
    assert_eq!(result["publication"]["result"], "unknown");
    assert_eq!(
        result["publication"]["operation_id"],
        created["operation_id"]
    );
    assert_eq!(std::fs::metadata(&root).unwrap().ino(), inode);
    let path = f
        .directory
        .path()
        .join(format!("sessions/{id}/record.json"));
    let persisted = std::fs::read(&path).unwrap();
    assert!(!String::from_utf8_lossy(&persisted).contains("owner-token"));
    assert!(!String::from_utf8_lossy(&persisted).contains(SECRET));
    f.restart().await;
    let before = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        let status: Value = f
            .client
            .get(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["publication"]["result"], "unknown");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    let reads = f.policy.ack_reads.load(Ordering::SeqCst);
    f.boundary.cleanup_once().await;
    assert_eq!(f.policy.ack_reads.load(Ordering::SeqCst), reads);
    assert_eq!(std::fs::metadata(&root).unwrap().ino(), inode);
    code(
        f.client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap(),
        StatusCode::GONE,
        "upload_expired",
    )
    .await;
    assert_eq!(
        std::fs::read(root.join("public/index.html")).unwrap(),
        b"abc"
    );
    assert!(!f.directory.path().join("staging").exists());
    assert!(!f
        .directory
        .path()
        .join(format!("sessions/{id}/payload"))
        .exists());
}
#[tokio::test]
async fn allocation_is_exclusive_and_unsafe_paths_never_reach_site_keys() {
    let f = Fixture::new(Default::default()).await;
    let sites = &f.boundary.sessions.sites;
    let id = upload_sessions::uuid();
    crate::build_paths::allocate(sites, "example", &id).unwrap();
    assert!(crate::build_paths::allocate(sites, "example", &id).is_err());
    for site in ["../example", "example/keys", "/example"] {
        assert!(crate::build_paths::allocate(sites, site, &upload_sessions::uuid()).is_err());
    }
    assert!(crate::build_paths::allocate(sites, "example", "../keys").is_err());
    let outside = f.directory.path().join("protected");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("key"), b"secret").unwrap();
    symlink(&outside, f.directory.path().join("sites/linked")).unwrap();
    assert!(crate::build_paths::allocate(sites, "linked", &upload_sessions::uuid()).is_err());
    let parent = f.directory.path().join("sites/other/builds");
    symlink(&outside, parent).unwrap();
    assert!(crate::build_paths::allocate(sites, "other", &upload_sessions::uuid()).is_err());
    assert_eq!(std::fs::read(outside.join("key")).unwrap(), b"secret");
}
#[tokio::test]
async fn completion_rejects_changed_inventory_hardlinks_and_substituted_builds() {
    for fault in ["extra", "hardlink", "symlink", "substitution"] {
        let f = Fixture::new(Default::default()).await;
        let created = f.create().await;
        let id = created["upload_id"].as_str().unwrap();
        let root = f.directory.path().join("sites/example/builds").join(id);
        let session = f.boundary.sessions.get("example", id).await.unwrap();
        if fault == "substitution" {
            std::fs::rename(&root, root.with_file_name("original")).unwrap();
            std::fs::create_dir(&root).unwrap();
            assert!(session.build().is_err());
            continue;
        }
        for (path, bytes) in [
            ("public/index.html", "abc"),
            ("private/_emails/receipt.html", "def"),
        ] {
            assert_eq!(
                f.client
                    .put(f.url(&format!("/{id}/files/{path}")))
                    .bearer_auth("owner-token")
                    .body(bytes)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NO_CONTENT
            );
        }
        match fault {
            "extra" => std::fs::write(root.join("untracked"), b"extra").unwrap(),
            "hardlink" => std::fs::hard_link(
                root.join("public/index.html"),
                f.directory.path().join("link"),
            )
            .unwrap(),
            _ => {
                std::fs::remove_file(root.join("public/index.html")).unwrap();
                symlink(
                    f.directory.path().join("key"),
                    root.join("public/index.html"),
                )
                .unwrap();
            }
        }
        assert!(crate::build_completion::finalize(&f.boundary, &session, &HeaderMap::new())
            .await
            .is_err());
        assert!(!session.record.read().await.submission_started);
    }
}
#[tokio::test]
async fn completed_cleanup_and_restart_ignore_dash_collection_and_never_unseal() {
    let mut f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    complete(&f, id).await;
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let root = f.directory.path().join("sites/example/builds").join(id);
    let (a, b) = tokio::join!(
        f.boundary.sessions.close(&session, UploadState::Cancelled),
        f.boundary.sessions.close(&session, UploadState::Expired)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o550
    );
    assert_eq!(
        std::fs::read(root.join("_emails/receipt.html")).unwrap(),
        b"def"
    );
    // Simulate Dash collection only in this fixture; daemon restart cannot require
    // retained builds to exist or recreate a tree Dash has legitimately removed.
    storage::sealing::remove_sealed_tree(
        &f.boundary.sessions.sites,
        &format!("example/builds/{id}"),
    )
    .unwrap();
    f.restart().await;
    f.boundary.cleanup_once().await;
    assert!(!root.exists());
    assert_eq!(
        f.boundary
            .sessions
            .get("example", id)
            .await
            .unwrap()
            .record
            .read()
            .await
            .state,
        UploadState::Completed
    );
}
#[tokio::test]
async fn uploaded_build_files_preseal_overwrite_and_cleanup_on_abort_and_expiry() {
    let f = Fixture::new(Default::default()).await;
    // Session 1: verify 0o440 on upload, same-path overwrite during Uploading, and abort cleanup.
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let root = f.directory.path().join("sites/example/builds").join(id);
    for (path, bytes) in [
        ("public/index.html", "abc"),
        ("private/_emails/receipt.html", "def"),
    ] {
        assert_eq!(
            f.client
                .put(f.url(&format!("/{id}/files/{path}")))
                .bearer_auth("owner-token")
                .body(bytes)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    for path in ["public/index.html", "_emails/receipt.html"] {
        assert_eq!(
            std::fs::metadata(root.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o440
        );
    }
    assert_eq!(
        std::fs::metadata(root.join("public"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    assert_eq!(
        std::fs::metadata(
            f.directory
                .path()
                .join(format!("sessions/{id}/record.json"))
        )
        .unwrap()
        .permissions()
        .mode()
            & 0o777,
        0o600
    );
    // Overwrite the exact same path twice while Uploading.
    assert_eq!(
        f.client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        std::fs::metadata(root.join("public/index.html"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o440
    );
    // Abort removes 0o440 files cleanly.
    assert_eq!(
        f.client
            .delete(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(!root.exists());

    // Session 2: verify expiry cleanup removes 0o440 files cleanly.
    let second = f.create().await;
    let second_id = second["upload_id"].as_str().unwrap();
    let second_root = f
        .directory
        .path()
        .join("sites/example/builds")
        .join(second_id);
    assert_eq!(
        f.client
            .put(f.url(&format!("/{second_id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        std::fs::metadata(second_root.join("public/index.html"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o440
    );
    let session = f.boundary.sessions.get("example", second_id).await.unwrap();
    session.record.write().await.expires_at = 0;
    f.boundary.cleanup_once().await;
    assert!(!second_root.exists());
    assert!(session.record.read().await.cleanup_complete);
}
#[tokio::test]
async fn finalize_enforces_metadata_quota_and_recovers_across_uploading_finalizing_and_completed() {
    // 1. max_temporary_bytes rejects release.json before linking it or inflating session charge.
    let tight = Fixture::new(crate::limits::Limits {
        max_temporary_bytes: 64,
        ..Default::default()
    })
    .await;
    let created = tight.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let root = tight.directory.path().join("sites/example/builds").join(id);
    for (path, bytes) in [
        ("public/index.html", "abc"),
        ("private/_emails/receipt.html", "def"),
    ] {
        assert_eq!(
            tight
                .client
                .put(tight.url(&format!("/{id}/files/{path}")))
                .bearer_auth("owner-token")
                .body(bytes)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    code(
        tight
            .client
            .post(tight.url(&format!("/{id}/finalize")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "upload_limit",
    )
    .await;
    assert!(!root.join("release.json").exists());
    let session = tight.boundary.sessions.get("example", id).await.unwrap();
    assert_eq!(session.record.read().await.state, UploadState::Uploading);
    assert_eq!(*session.charge.lock().unwrap(), (12, false));

    // 2. Restart recovery across Uploading (with release.json already installed before Finalizing
    //    save), Finalizing (with a crash-recovered 0o600 file), and Completed.
    let mut f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let root = f.directory.path().join("sites/example/builds").join(id);
    for (path, bytes) in [
        ("public/index.html", "abc"),
        ("private/_emails/receipt.html", "def"),
    ] {
        assert_eq!(
            f.client
                .put(f.url(&format!("/{id}/files/{path}")))
                .bearer_auth("owner-token")
                .body(bytes)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    // Simulate crash after release.json install but before Finalizing save.
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    {
        let record = session.record.read().await;
        let build = session.build().unwrap();
        let mut metadata = storage::Temporary::new(&build).unwrap();
        serde_json::to_writer(&mut metadata.file, &record.inventory.manifest).unwrap();
        metadata.install_build_file(&build, "release.json").unwrap();
    }
    f.restart().await;
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    assert_eq!(session.record.read().await.state, UploadState::Uploading);
    let finalized: Value = f
        .client
        .post(f.url(&format!("/{id}/finalize")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(finalized["state"], "completed");
    for path in ["public/index.html", "_emails/receipt.html", "release.json"] {
        assert_eq!(
            std::fs::metadata(root.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o440
        );
    }
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o550
    );

    // Simulate crash during Finalizing with a legacy 0o600 build file.
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    {
        let build = session.build().unwrap();
        storage::sealing::writable_tree(&build).unwrap();
        std::fs::set_permissions(
            root.join("public/index.html"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let mut record = session.record.write().await;
        record.state = UploadState::Finalizing;
        record.submission_started = false;
        upload_sessions::save(&session.root, &record).unwrap();
    }
    f.restart().await;
    let resumed: Value = f
        .client
        .post(f.url(&format!("/{id}/finalize")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed["state"], "completed");
    assert_eq!(resumed["operation_id"], finalized["operation_id"]);
    assert_eq!(
        std::fs::metadata(root.join("public/index.html"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o440
    );
    assert_eq!(
        std::fs::metadata(root.join("public"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o550
    );
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o550
    );

    // Restart in Completed state remains idempotent.
    f.restart().await;
    let completed: Value = f
        .client
        .post(f.url(&format!("/{id}/finalize")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(completed["state"], "completed");
    assert_eq!(completed["operation_id"], finalized["operation_id"]);
}
