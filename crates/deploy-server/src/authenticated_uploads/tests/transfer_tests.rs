use super::*;
use crate::{
    provider_transfers::{checkpoint, Operation},
    upload_sessions::UploadState,
};
use deploy_core::transfer::PART_BYTES;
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
    value["cdn_blobs"] = json!([{"path":"asset.bin","size":PART_BYTES + 1,"content_type":"application/octet-stream"}]);
    let reserved = (6 + PART_BYTES + 1) * 2;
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
    assert_eq!(record.reserved_bytes, reserved);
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
    assert_eq!(session.record.read().await.reserved_bytes, reserved);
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

async fn asset_part(f: &Fixture, route: &str, bytes: impl Into<reqwest::Body>) -> reqwest::Response {
    f.client.put(f.url(route)).bearer_auth("owner-token").body(bytes).send().await.unwrap()
}

#[tokio::test]
async fn multipart_restart_retains_mode_lengths_entry_identity_and_receipts() {
    let mut bytes = vec![b'a'; PART_BYTES as usize];
    bytes.extend_from_slice(b"tail");
    let (first, last) = bytes.split_at(PART_BYTES as usize);
    for mode in [false, true] {
        let provider = crate::provider::tests::Fixture::for_object(mode, "example/test/assets-rev/multi.bin").await;
        let mut f = Fixture::with_provider(Default::default(), provider.provider.clone()).await;
        let mut value = request();
        value["checksum"] = json!(mode);
        value["cdn_blobs"] = json!([
            {"path":"multi.bin","size":bytes.len(),"content_type":"application/octet-stream"},
            {"path":"single.bin","size":4,"content_type":"application/octet-stream"},
        ]);
        if mode {
            value["cdn_blobs"][0]["sha256"] = json!(format!("{:x}", Sha256::digest(&bytes)));
            value["cdn_blobs"][0]["parts_sha256"] = json!([
                format!("{:x}", Sha256::digest(first)),
                format!("{:x}", Sha256::digest(last)),
            ]);
            value["cdn_blobs"][1]["sha256"] = json!(format!("{:x}", Sha256::digest(last)));
        }
        let created = create_value(&f, &value).await;
        let id = created["upload_id"].as_str().unwrap();
        let inventory = &created["inventory"];
        let entry = inventory["cdn_blobs"][0]["entry_id"].as_str().unwrap();
        let single = inventory["cdn_blobs"][1]["entry_id"].as_str().unwrap();
        let route = format!("/{id}/assets/{entry}");
        assert_eq!(inventory["checksum"], mode);
        assert_eq!(inventory["cdn_blobs"][0].get("sha256").is_some(), mode);
        assert_eq!(inventory["cdn_blobs"][0].get("parts_sha256").is_some(), mode);
        code(
            asset_part(&f, &format!("/{id}/assets/0/parts/1"), "").await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
        for wrong_length in ["tai", "tails"] {
            code(
                asset_part(&f, &format!("/{id}/assets/{single}/single"), wrong_length).await,
                StatusCode::CONFLICT,
                "integrity_failed",
            ).await;
        }
        assert_eq!(
            asset_part(&f, &format!("{route}/parts/1"), first.to_vec()).await.status(),
            StatusCode::NO_CONTENT,
        );
        f.restart().await;
        let resumed: Value = f.client.get(f.url(&format!("/{id}")))
            .bearer_auth("owner-token").send().await.unwrap().json().await.unwrap();
        assert_eq!(&resumed["inventory"], inventory);
        assert_eq!(resumed["inventory_id"], created["inventory_id"]);
        assert_eq!(resumed["manifest_id"], created["manifest_id"]);
        assert_eq!(resumed["provider"][0]["etags"], json!(["\"part-1\"", ""]));
        let part = format!("{route}/parts/2");
        for wrong_length in ["tai", "tails"] {
            code(asset_part(&f, &part, wrong_length).await, StatusCode::CONFLICT, "integrity_failed").await;
        }
        if mode {
            code(asset_part(&f, &part, "same").await, StatusCode::CONFLICT, "integrity_failed").await;
        }
        assert_eq!(asset_part(&f, &part, if mode { "tail" } else { "same" }).await.status(), StatusCode::NO_CONTENT);
        assert_eq!(mutation(&f, id, &format!("assets/{entry}/complete")).await.status(), StatusCode::NO_CONTENT);
        let session = f.boundary.sessions.get("example", id).await.unwrap();
        assert!(matches!(session.record.read().await.provider[0], Operation::Available));
    }
}
