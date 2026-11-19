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
        assert!(crate::build_completion::finalize(&f.boundary, &session)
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
