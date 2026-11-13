use super::*;
use crate::{
    provider_transfers::{checkpoint, Operation},
    upload_sessions::UploadState,
};
use std::os::unix::fs::PermissionsExt;
async fn create_value(f: &Fixture, value: &Value) -> Value {
    let response = f
        .client
        .post(f.url(""))
        .bearer_auth("owner-token")
        .json(value)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    response.json().await.unwrap()
}
async fn upload(f: &Fixture, id: &str) {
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
}
async fn mutation(f: &Fixture, id: &str, action: &str) -> reqwest::Response {
    f.client
        .post(f.url(&format!("/{id}/{action}")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
}
#[tokio::test]
async fn exact_cold_warm_partial_rename_delete_trees_and_held_restart() {
    let mut f = Fixture::new(Default::default()).await;
    let first = f.create().await;
    let id = first["upload_id"].as_str().unwrap();
    let cold: Value = mutation(&f, id, "plan").await.json().await.unwrap();
    assert_eq!(cold["missing_files"].as_array().unwrap().len(), 2);
    code(
        mutation(&f, id, "finalize").await,
        StatusCode::CONFLICT,
        "transfer_incomplete",
    )
    .await;
    upload(&f, id).await;
    let held: Value = mutation(&f, id, "finalize").await.json().await.unwrap();
    assert_eq!(held["state"], "completed");
    let root = f.directory.path().join("sites/example/builds").join(id);
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o550
    );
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
    assert!(!root.join("private").exists());
    assert_eq!(
        std::fs::read(root.join("_emails/receipt.html")).unwrap(),
        b"def"
    );
    let second = f.create().await;
    let warm: Value = mutation(&f, second["upload_id"].as_str().unwrap(), "plan")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(warm["missing_files"], json!([]));
    let mut changed = request();
    changed["files"][0]["path"] = json!("renamed.html");
    changed["files"].as_array_mut().unwrap().truncate(1);
    changed["files"].as_array_mut().unwrap().push(json!({"role":"public","path":"new.html","size":3,"sha256":format!("{:x}",Sha256::digest(b"new"))}));
    let third = create_value(&f, &changed).await;
    let third_id = third["upload_id"].as_str().unwrap();
    let partial: Value = mutation(&f, third_id, "plan").await.json().await.unwrap();
    assert_eq!(partial["missing_files"].as_array().unwrap().len(), 1);
    assert_eq!(partial["missing_files"][0]["path"], "new.html");
    assert_eq!(
        f.client
            .put(f.url(&format!("/{third_id}/files/public/new.html")))
            .bearer_auth("owner-token")
            .body("new")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        mutation(&f, third_id, "finalize").await.status(),
        StatusCode::OK
    );
    let third_root = f
        .directory
        .path()
        .join("sites/example/builds")
        .join(third_id);
    assert!(!third_root.join("public/index.html").exists());
    assert!(!third_root.join("_emails").exists());
    assert_eq!(
        std::fs::read(third_root.join("public/renamed.html")).unwrap(),
        b"abc"
    );
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    session.record.write().await.expires_at = 0;
    f.boundary.cleanup_once().await;
    assert!(root.exists());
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
    f.restart().await;
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    assert_eq!(session.record.read().await.state, UploadState::Completed);
    assert_eq!(session.record.read().await.reserved_bytes, 0);
    assert!(root.exists());
    assert!(third_root.exists());
    assert_eq!(
        mutation(&f, id, "finalize")
            .await
            .json::<Value>()
            .await
            .unwrap()["inventory_id"],
        first["inventory_id"]
    );
}
#[tokio::test]
async fn provider_intent_survives_restart_and_refuses_cleanup_and_capacity() {
    let mut f = Fixture::new(crate::limits::Limits {
        max_pending_plans: 1,
        ..Default::default()
    })
    .await;
    let mut value = request();
    value["cdn_blobs"] = json!([{"path":"asset.bin","size":3,"sha256":format!("{:x}",Sha256::digest(b"xyz")),"content_type":"application/octet-stream","parts_sha256":[]}]);
    let created = create_value(&f, &value).await;
    let id = created["upload_id"].as_str().unwrap();
    let operation_id = upload_sessions::uuid();
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    {
        let mut record = session.record.write().await;
        checkpoint(
            &session,
            &mut record,
            0,
            Operation::Initiating {
                operation_id: operation_id.clone(),
            },
        )
        .unwrap();
    }
    f.restart().await;
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let record = session.record.read().await;
    assert!(
        matches!(&record.provider[0],Operation::Initiating{operation_id:id} if id == &operation_id)
    );
    assert_eq!(record.reserved_bytes, 18);
    drop(record);
    code(
        f.client
            .delete(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap(),
        StatusCode::CONFLICT,
        "provider_unresolved",
    )
    .await;
    code(
        f.client
            .post(f.url(""))
            .bearer_auth("owner-token")
            .json(&request())
            .send()
            .await
            .unwrap(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "upload_limit",
    )
    .await;
    assert_eq!(session.record.read().await.reserved_bytes, 18);
}
#[tokio::test]
async fn finalizing_after_install_reconciles_same_tree_and_metadata_reservation() {
    let mut f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    upload(&f, id).await;
    let held: Value = mutation(&f, id, "finalize").await.json().await.unwrap();
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    {
        let mut record = session.record.write().await;
        record.state = UploadState::Finalizing;
        record.submission_started = false;
        upload_sessions::save(&session.root, &record).unwrap();
    }
    f.restart().await;
    let resumed: Value = mutation(&f, id, "finalize").await.json().await.unwrap();
    assert_eq!(resumed["state"], "completed");
    assert_eq!(resumed["operation_id"], held["operation_id"]);
    assert_eq!(resumed["reserved_bytes"], held["reserved_bytes"]);
}
