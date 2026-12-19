use super::*;
use crate::{
    provider::tests::{Fault, Fixture as ProviderFixture},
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
        let completion = format!("assets/{entry}/complete");
        provider.set_fault(Fault::LostResponse);
        code(mutation(&f, id, &completion).await, StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable").await;
        f.restart().await;
        provider.set_fault(Fault::None);
        let before = provider.methods().len();
        assert_eq!(mutation(&f, id, &completion).await.status(), StatusCode::NO_CONTENT);
        assert_eq!(&provider.methods()[before..], if mode { &["HEAD", "GET", "DELETE"][..] } else { &["HEAD", "DELETE"] });
        let session = f.boundary.sessions.get("example", id).await.unwrap();
        assert!(matches!(session.record.read().await.provider[0], Operation::Available));
    }
}

fn single_request(checksum: bool, bytes: &[u8]) -> Value {
    let mut value = request();
    value["checksum"] = json!(checksum);
    value["cdn_blobs"] = json!([
        {"path":"asset.bin","size":bytes.len(),"content_type":"application/octet-stream"}
    ]);
    if checksum {
        value["cdn_blobs"][0]["sha256"] = json!(format!("{:x}", Sha256::digest(bytes)));
    }
    value
}

async fn inspect_assets(f: &Fixture, value: &Value) -> reqwest::Response {
    f.client.post(format!("{}/v1/websites/example/plan", f.origin))
        .bearer_auth("owner-token").json(value).send().await.unwrap()
}

#[tokio::test]
async fn checksum_comparison_is_the_same_for_dry_run_and_upload_planning() {
    for (mode, bytes, result) in [
        (false, None, "pending"),
        (false, Some(b"xyz"), "verified"),
        (true, None, "pending"),
        (true, Some(b"abc"), "verified"),
        (true, Some(b"xyz"), "integrity_failed"),
    ] {
        let provider = ProviderFixture::for_object(mode, "example/test/assets-rev/asset.bin").await;
        let f = Fixture::with_provider(Default::default(), provider.provider.clone()).await;
        let value = single_request(mode, b"abc");
        if let Some(bytes) = bytes {
            provider.seed(bytes);
        }
        let dry_run = inspect_assets(&f, &value).await;
        assert!(f.boundary.sessions.entries.lock().await.is_empty());
        let created = create_value(&f, &value).await;
        let planned = mutation(&f, created["upload_id"].as_str().unwrap(), "plan").await;
        if result == "integrity_failed" {
            for response in [dry_run, planned] {
                code(response, StatusCode::CONFLICT, result).await;
            }
        } else {
            assert_eq!(dry_run.status(), StatusCode::OK);
            let inspection: Value = dry_run.json().await.unwrap();
            assert_eq!(inspection["missing_bytes"], if bytes.is_some() { 6 } else { 9 });
            assert_eq!(planned.status(), StatusCode::OK);
            let plan: Value = planned.json().await.unwrap();
            assert_eq!(plan["provider"][0]["state"], result);
        }
        assert_eq!(provider.methods(), if mode && bytes.is_some() {
            &["HEAD", "GET", "HEAD", "GET"][..]
        } else {
            &["HEAD", "HEAD"]
        });
    }
}

#[tokio::test]
async fn single_checks_for_an_eligible_winner_after_planning() {
    for (mode, winner, eligible) in [
        (false, b"xyz", true),
        (true, b"abc", true),
        (true, b"xyz", false),
    ] {
        let provider = ProviderFixture::for_object(mode, "example/test/assets-rev/asset.bin").await;
        let mut f = Fixture::with_provider(Default::default(), provider.provider.clone()).await;
        let created = create_value(&f, &single_request(mode, b"abc")).await;
        let id = created["upload_id"].as_str().unwrap();
        let entry = created["inventory"]["cdn_blobs"][0]["entry_id"].as_str().unwrap();
        let route = format!("/{id}/assets/{entry}/single");
        assert_eq!(mutation(&f, id, "plan").await.status(), StatusCode::OK);
        provider.seed(winner);
        let response = asset_part(&f, &route, "abc").await;
        if eligible {
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
        } else {
            code(response, StatusCode::CONFLICT, "integrity_failed").await;
            f.restart().await;
            code(asset_part(&f, &route, "abc").await, StatusCode::CONFLICT, "integrity_failed").await;
        }
        assert!(provider.object_is(winner));
        let methods = provider.methods();
        assert_eq!(methods.iter().filter(|method| *method == "PUT").count(), 0);
        assert_eq!(methods.iter().filter(|method| *method == "GET").count(),
            if !mode { 0 } else if eligible { 1 } else { 2 });
        let session = f.boundary.sessions.get("example", id).await.unwrap();
        assert_eq!(matches!(session.record.read().await.provider[0], Operation::Available), eligible);
    }
}

#[tokio::test]
async fn single_retry_after_a_lost_response_reuses_the_committed_object() {
    for mode in [false, true] {
        let provider = ProviderFixture::for_object(mode, "example/test/assets-rev/asset.bin").await;
        let mut f = Fixture::with_provider(Default::default(), provider.provider.clone()).await;
        let created = create_value(&f, &single_request(mode, b"abc")).await;
        let id = created["upload_id"].as_str().unwrap();
        let entry = created["inventory"]["cdn_blobs"][0]["entry_id"].as_str().unwrap();
        let route = format!("/{id}/assets/{entry}/single");
        provider.set_fault(Fault::LostResponse);
        code(
            asset_part(&f, &route, "abc").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "provider_unavailable",
        ).await;
        f.restart().await;
        provider.set_fault(Fault::None);
        assert_eq!(asset_part(&f, &route, "abc").await.status(), StatusCode::NO_CONTENT);
        assert_eq!(provider.methods(), ["HEAD", "PUT", "HEAD"]);
        assert!(provider.object_is(b"abc"));
        let session = f.boundary.sessions.get("example", id).await.unwrap();
        assert!(matches!(session.record.read().await.provider[0], Operation::Available));
    }
}

#[tokio::test]
async fn missing_multipart_upload_can_restage_and_completion_rechecks_the_key() {
    let mut bytes = vec![b'a'; PART_BYTES as usize];
    bytes.extend_from_slice(b"tail");
    let (first, last) = bytes.split_at(PART_BYTES as usize);
    let provider = ProviderFixture::for_object(true, "example/test/assets-rev/multi.bin").await;
    let mut f = Fixture::with_provider(Default::default(), provider.provider.clone()).await;
    let mut value = request();
    value["checksum"] = json!(true);
    value["cdn_blobs"] = json!([{
        "path":"multi.bin",
        "size":bytes.len(),
        "content_type":"application/octet-stream",
        "sha256":format!("{:x}", Sha256::digest(&bytes)),
        "parts_sha256":[format!("{:x}", Sha256::digest(first)), format!("{:x}", Sha256::digest(last))]
    }]);
    let created = create_value(&f, &value).await;
    let id = created["upload_id"].as_str().unwrap();
    let entry = created["inventory"]["cdn_blobs"][0]["entry_id"].as_str().unwrap();
    let route = format!("/{id}/assets/{entry}");
    let completion = format!("assets/{entry}/complete");
    for restart in [false, true] {
        if restart {
            f.restart().await;
        }
        assert_eq!(asset_part(&f, &format!("{route}/parts/1"), first.to_vec()).await.status(), StatusCode::NO_CONTENT);
        assert_eq!(asset_part(&f, &format!("{route}/parts/2"), last.to_vec()).await.status(), StatusCode::NO_CONTENT);
        if !restart {
            provider.expire_upload();
            code(mutation(&f, id, &completion).await, StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable").await;
            assert!(provider.methods().ends_with(&["HEAD".into(), "POST".into(), "HEAD".into()]));
            let session = f.boundary.sessions.get("example", id).await.unwrap();
            assert!(matches!(session.record.read().await.provider[0], Operation::Pending));
        }
    }
    bytes[0] = b'b';
    provider.seed(&bytes);
    code(mutation(&f, id, &completion).await, StatusCode::CONFLICT, "integrity_failed").await;
    assert!(provider.object_is(&bytes));
    assert!(provider.methods().ends_with(&["HEAD".into(), "GET".into()]));
    assert_eq!(provider.methods().iter().filter(|method| *method == "POST").count(), 3);
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    assert!(matches!(session.record.read().await.provider[0], Operation::Multipart { .. }));
    bytes[0] = b'a';
    provider.seed(&bytes);
    assert_eq!(mutation(&f, id, &completion).await.status(), StatusCode::NO_CONTENT);
    assert!(provider.methods().ends_with(&["HEAD".into(), "GET".into(), "DELETE".into()]));
    assert!(matches!(session.record.read().await.provider[0], Operation::Available));
}

#[tokio::test]
async fn cdnware_c3_cold_and_warm_publish_preserve_names_and_never_overwrite() {
    // Byte-for-byte snapshot of cdnware C3's production output and manifest.
    const PAGE: &str = include_str!("../../../tests/fixtures/cdnware-c3/prod/index.html");
    const CSS: &str = include_str!("../../../tests/fixtures/cdnware-c3/prod/published-local/app.3cf756ee.css");
    const SVG: &str = include_str!("../../../tests/fixtures/cdnware-c3/prod/published-local/é 100%+#.67f58366.svg");
    const CSS_KEY: &str = "example/prod/public/app.3cf756ee.css";
    const SVG_KEY: &str = "example/prod/public/é 100%+#.67f58366.svg";
    const SVG_WIRE: &str = "example/prod/public/%C3%A9%20100%25%2B%23.67f58366.svg";
    let manifest: Value = serde_json::from_str(include_str!("../../../tests/fixtures/cdnware-c3/prod.json")).unwrap();
    let css_url = &manifest["/assets/css/nested/app.css"];
    let svg_url = &manifest["/assets/img/é 100%+#.svg"];
    assert!(PAGE.contains(css_url.as_str().unwrap()));
    assert!(CSS.contains(&format!("{}#part", svg_url.as_str().unwrap())));

    let provider = ProviderFixture::for_objects(false, &[(CSS_KEY, CSS_KEY), (SVG_KEY, SVG_WIRE)]).await;
    let f = Fixture::with_provider(Default::default(), provider.provider.clone()).await;
    f.policy.publish_success.store(true, Ordering::SeqCst);
    *f.policy.storage_policy.lock().unwrap() = Some(json!({
        "environment":"prod","cdn_base_url":"https://cdn.invalid/example/prod/public/"
    }));
    let value = json!({
        "version":1,"branch":"main",
        "files":[{"role":"public","path":"index.html","size":PAGE.len(),"sha256":format!("{:x}", Sha256::digest(PAGE))}],
        "cdn_blobs":[
            {"path":"published-local/app.3cf756ee.css","size":CSS.len(),"content_type":"text/css"},
            {"path":"published-local/é 100%+#.67f58366.svg","size":SVG.len(),"content_type":"image/svg+xml"}
        ]
    });
    let dry = inspect_assets(&f, &value).await;
    assert_eq!(dry.status(), StatusCode::OK);
    assert_eq!(dry.json::<Value>().await.unwrap()["missing_bytes"], PAGE.len() + CSS.len() + SVG.len());
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
    for key in [CSS_KEY, SVG_WIRE] {
        assert_eq!(provider.object_trace(key), (vec!["HEAD".into()], None));
    }

    let cold = create_value(&f, &value).await;
    let contender = create_value(&f, &value).await;
    let id = cold["upload_id"].as_str().unwrap();
    let other_id = contender["upload_id"].as_str().unwrap();
    assert_eq!(cold["inventory"]["checksum"], false);
    for (blob, key, url) in [
        (&cold["inventory"]["cdn_blobs"][0], CSS_KEY, css_url),
        (&cold["inventory"]["cdn_blobs"][1], SVG_KEY, svg_url),
    ] {
        assert_eq!(blob["key"], key);
        assert_eq!(&blob["url"], url);
        assert!(blob.get("sha256").is_none());
        assert!(blob.get("parts_sha256").is_none());
    }
    let css_entry = cold["inventory"]["cdn_blobs"][0]["entry_id"].as_str().unwrap();
    let svg_entry = cold["inventory"]["cdn_blobs"][1]["entry_id"].as_str().unwrap();
    assert_eq!(contender["inventory"]["cdn_blobs"][0]["entry_id"], css_entry);
    for upload_id in [id, other_id] {
        let plan = mutation(&f, upload_id, "plan").await;
        assert_eq!(plan.status(), StatusCode::OK);
        let plan: Value = plan.json().await.unwrap();
        assert_eq!(plan["missing_files"].as_array().unwrap().len(), 1);
        assert_eq!(plan["provider"][0]["state"], "pending");
        assert_eq!(plan["provider"][1]["state"], "pending");
    }
    let css_route = format!("/{id}/assets/{css_entry}/single");
    let other_route = format!("/{other_id}/assets/{css_entry}/single");
    assert_eq!(asset_part(&f, &css_route, CSS).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(asset_part(&f, &other_route, CSS).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(provider.object_trace(CSS_KEY), (
        ["HEAD", "HEAD", "HEAD", "HEAD", "PUT", "HEAD"].map(String::from).into(), Some(CSS.as_bytes().to_vec()),
    ));
    assert_eq!(asset_part(&f, &format!("/{id}/assets/{svg_entry}/single"), SVG).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(provider.object_trace(SVG_WIRE), (
        ["HEAD", "HEAD", "HEAD", "HEAD", "PUT"].map(String::from).into(), Some(SVG.as_bytes().to_vec()),
    ));
    assert_eq!(asset_part(&f, &format!("/{id}/files/public/index.html"), PAGE).await.status(), StatusCode::NO_CONTENT);
    let published = mutation(&f, id, "finalize").await;
    assert_eq!(published.status(), StatusCode::OK);
    let published: Value = published.json().await.unwrap();
    assert_eq!(published["publication"]["state"], "committed");
    assert_eq!(published["publication"]["manifest"]["assets"], json!([svg_url, css_url]));

    let warm = create_value(&f, &value).await;
    let warm_id = warm["upload_id"].as_str().unwrap();
    let plan = mutation(&f, warm_id, "plan").await;
    assert_eq!(plan.status(), StatusCode::OK);
    let plan: Value = plan.json().await.unwrap();
    assert_eq!(plan["missing_files"], json!([]));
    for entry in plan["provider"].as_array().unwrap() {
        assert_eq!(entry["state"], "verified");
    }
    let published = mutation(&f, warm_id, "finalize").await;
    assert_eq!(published.status(), StatusCode::OK);
    assert_eq!(published.json::<Value>().await.unwrap()["publication"]["state"], "committed");

    let dry = inspect_assets(&f, &value).await;
    assert_eq!(dry.status(), StatusCode::OK);
    assert_eq!(dry.json::<Value>().await.unwrap()["missing_bytes"], 0);
    for (key, cold_requests, bytes) in [(CSS_KEY, 6, CSS), (SVG_WIRE, 5, SVG)] {
        let (trace, object) = provider.object_trace(key);
        assert_eq!(&trace[cold_requests..], ["HEAD", "HEAD"]);
        assert_eq!(object.as_deref(), Some(bytes.as_bytes()));
    }

    // Same-size different bytes produce the identical default request and are
    // skipped above. Checksum mode carries the changed digest and rejects it.
    let changed = SVG.replace("M0 0", "M1 1");
    assert_eq!(changed.len(), SVG.len());
    assert_ne!(changed, SVG);
    let prior_requests = provider.object_trace(SVG_WIRE).0.len();
    provider.set_checksum(true);
    let mut checked = value;
    checked["checksum"] = json!(true);
    checked["cdn_blobs"][0]["sha256"] = json!(format!("{:x}", Sha256::digest(CSS)));
    checked["cdn_blobs"][1]["sha256"] = json!(format!("{:x}", Sha256::digest(changed)));
    code(inspect_assets(&f, &checked).await, StatusCode::CONFLICT, "integrity_failed").await;
    let checked = create_value(&f, &checked).await;
    code(mutation(&f, checked["upload_id"].as_str().unwrap(), "plan").await,
        StatusCode::CONFLICT, "integrity_failed").await;
    let (trace, object) = provider.object_trace(SVG_WIRE);
    assert_eq!(&trace[prior_requests..], ["HEAD", "GET", "HEAD", "GET"]);
    assert_eq!(object.as_deref(), Some(SVG.as_bytes()));
}

#[tokio::test]
async fn plan_reuses_nested_files_with_presealed_modes_and_batched_dir_syncs() {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::new(Default::default()).await;
    let files = [
        ("public", "index.html", "public/index.html", b"home" as &[u8]),
        ("public", "assets/css/a.css", "public/assets/css/a.css", b"body{}"),
        ("public", "assets/css/b.css", "public/assets/css/b.css", b"a{}"),
        ("public", "assets/js/app.js", "public/assets/js/app.js", b"console.log(1)"),
        ("private", "_emails/welcome/en.html", "_emails/welcome/en.html", b"hi"),
        ("private", "_emails/welcome/fr.html", "_emails/welcome/fr.html", b"salut"),
    ];
    let payload = json!({
        "version": 1,
        "branch": "main",
        "files": files.iter().map(|(role, path, _, bytes)| json!({
            "role": role,
            "path": path,
            "size": bytes.len(),
            "sha256": format!("{:x}", Sha256::digest(bytes)),
        })).collect::<Vec<_>>()
    });

    let first = create_value(&f, &payload).await;
    let first_id = first["upload_id"].as_str().unwrap();
    for (role, path, _, bytes) in files {
        assert_eq!(
            f.client
                .put(f.url(&format!("/{first_id}/files/{role}/{path}")))
                .bearer_auth("owner-token")
                .body(bytes.to_vec())
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        mutation(&f, first_id, "finalize").await.status(),
        StatusCode::OK
    );

    let second = create_value(&f, &payload).await;
    let second_id = second["upload_id"].as_str().unwrap();
    let planned: Value = mutation(&f, second_id, "plan").await.json().await.unwrap();
    assert_eq!(planned["missing_files"], json!([]));

    let second_root = f
        .directory
        .path()
        .join("sites/example/builds")
        .join(second_id);
    for (_, _, rel, bytes) in files {
        let path = second_root.join(rel);
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o440);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    for dir in [
        "public",
        "public/assets",
        "public/assets/css",
        "public/assets/js",
        "_emails",
        "_emails/welcome",
    ] {
        assert_eq!(
            std::fs::metadata(second_root.join(dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
    }

    let finalized: Value = mutation(&f, second_id, "finalize")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(finalized["state"], "completed");
    for dir in [
        "",
        "public",
        "public/assets",
        "public/assets/css",
        "public/assets/js",
        "_emails",
        "_emails/welcome",
    ] {
        assert_eq!(
            std::fs::metadata(second_root.join(dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o550
        );
    }
}

struct HoldGate {
    entered: tokio::sync::watch::Sender<bool>,
    release: tokio::sync::watch::Sender<bool>,
}

impl HoldGate {
    fn new() -> Arc<Self> {
        let (entered, _) = tokio::sync::watch::channel(false);
        let (release, _) = tokio::sync::watch::channel(false);
        Arc::new(Self { entered, release })
    }
}

struct ProbeProviderState {
    in_flight: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    heads: std::sync::atomic::AtomicUsize,
    status: std::sync::atomic::AtomicU16,
    wave_target: std::sync::atomic::AtomicUsize,
    wave_done: tokio::sync::watch::Sender<bool>,
    hold_gate: Option<Arc<HoldGate>>,
}

struct ProbeProvider {
    state: Arc<ProbeProviderState>,
    provider: Arc<crate::provider::Provider>,
    server: JoinHandle<()>,
}

impl Drop for ProbeProvider {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl ProbeProvider {
    async fn new(status: u16, wave_target: usize, hold_gate: Option<Arc<HoldGate>>) -> Self {
        let (wave_done, _) = tokio::sync::watch::channel(false);
        let state = Arc::new(ProbeProviderState {
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
            heads: std::sync::atomic::AtomicUsize::new(0),
            status: std::sync::atomic::AtomicU16::new(status),
            wave_target: std::sync::atomic::AtomicUsize::new(wave_target),
            wave_done,
            hold_gate,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        let app = Router::new()
            .fallback(
                |State(state): State<Arc<ProbeProviderState>>,
                 request: axum::extract::Request| async move {
                    assert_eq!(request.method(), axum::http::Method::HEAD);
                    assert!(!request.headers().contains_key("x-dash-service-authorization"));
                    for value in request.headers().values() {
                        let text = value.to_str().unwrap();
                        assert!(!text.contains("owner-token") && !text.contains(SECRET));
                    }
                    let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    state.peak.fetch_max(current, Ordering::SeqCst);
                    state.heads.fetch_add(1, Ordering::SeqCst);
                    let target = state.wave_target.load(Ordering::SeqCst);
                    if target > 0 {
                        let mut rx = state.wave_done.subscribe();
                        if !*rx.borrow() {
                            if current >= target {
                                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                                state.wave_done.send_replace(true);
                            } else {
                                let _ = tokio::time::timeout(
                                    std::time::Duration::from_secs(2),
                                    rx.wait_for(|done| *done),
                                )
                                .await;
                            }
                        }
                    }
                    if let Some(gate) = &state.hold_gate {
                        gate.entered.send_replace(true);
                        let mut release = gate.release.subscribe();
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            release.wait_for(|go| *go),
                        )
                        .await;
                    }
                    state.in_flight.fetch_sub(1, Ordering::SeqCst);
                    let code = StatusCode::from_u16(state.status.load(Ordering::SeqCst)).unwrap();
                    code.into_response()
                },
            )
            .with_state(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = crate::provider::Configuration {
            provider_endpoint: origin,
            provider_bucket: "bucket".into(),
            provider_region: "test-region".into(),
            provider_ca_file: None,
        };
        let provider = Arc::new(
            crate::provider::Provider::from_environment(config, crate::provider::test_environment)
                .unwrap(),
        );
        Self {
            state,
            provider,
            server,
        }
    }

    fn reset_counts(&self) {
        self.state.in_flight.store(0, Ordering::SeqCst);
        self.state.peak.store(0, Ordering::SeqCst);
        self.state.heads.store(0, Ordering::SeqCst);
        self.state.wave_done.send_replace(false);
    }
}

fn multi_blob_request(count: usize) -> Value {
    let mut value = request();
    value["cdn_blobs"] = json!((0..count)
        .map(|i| json!({
            "path": format!("b{i:02}.bin"),
            "size": 4,
            "content_type": "application/octet-stream",
        }))
        .collect::<Vec<_>>());
    value
}

#[tokio::test]
async fn plan_and_dry_run_probe_cdn_blobs_concurrently_within_cap() {
    let cap = crate::transfer_planning::MAX_CONCURRENT_PROVIDER_PROBES;
    let count = cap + 4;
    let probe = ProbeProvider::new(200, cap, None).await;
    let f = Fixture::with_provider(Default::default(), probe.provider.clone()).await;
    let value = multi_blob_request(count);

    // Dry-run POST /plan probes concurrently within cap.
    let dry = inspect_assets(&f, &value).await;
    assert_eq!(dry.status(), StatusCode::OK);
    let dry_timing = dry.headers()["server-timing"].to_str().unwrap().to_owned();
    assert!(dry_timing.contains("provider;dur="), "{dry_timing}");
    let dry_body: Value = dry.json().await.unwrap();
    assert_eq!(dry_body["missing_bytes"], 6);
    assert_eq!(probe.state.heads.load(Ordering::SeqCst), count);
    let dry_peak = probe.state.peak.load(Ordering::SeqCst);
    assert!(dry_peak > 1 && dry_peak <= cap, "dry_peak={dry_peak}");

    // Session POST /uploads/{id}/plan probes concurrently within cap.
    probe.reset_counts();
    let created = create_value(&f, &value).await;
    let id = created["upload_id"].as_str().unwrap();
    let planned = mutation(&f, id, "plan").await;
    assert_eq!(planned.status(), StatusCode::OK);
    let plan_timing = planned.headers()["server-timing"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(plan_timing.contains("provider;dur="), "{plan_timing}");
    let plan_body: Value = planned.json().await.unwrap();
    assert_eq!(plan_body["provider"].as_array().unwrap().len(), count);
    for entry in plan_body["provider"].as_array().unwrap() {
        assert_eq!(entry["state"], "verified");
    }
    assert_eq!(probe.state.heads.load(Ordering::SeqCst), count);
    let plan_peak = probe.state.peak.load(Ordering::SeqCst);
    assert!(plan_peak > 1 && plan_peak <= cap, "plan_peak={plan_peak}");
}

#[tokio::test]
async fn plan_batches_record_save_tracks_planned_keys_and_merges_concurrent_file_put() {
    use std::os::unix::fs::MetadataExt;
    let value = multi_blob_request(4);

    // When zero CDN blobs transition to Available, skip writing record.json
    // and still populate planned_provider_keys so a repeat plan() does zero HEADs.
    let missing_probe = ProbeProvider::new(404, 0, None).await;
    let f_miss = Fixture::with_provider(Default::default(), missing_probe.provider.clone()).await;
    let created = create_value(&f_miss, &value).await;
    let id = created["upload_id"].as_str().unwrap();
    let session = f_miss.boundary.sessions.get("example", id).await.unwrap();
    let record_path = f_miss
        .directory
        .path()
        .join("sessions")
        .join(id)
        .join("record.json");
    let before_ino = std::fs::metadata(&record_path).unwrap().ino();
    assert_eq!(upload_sessions::save_count(id), 1);

    let planned: Value = mutation(&f_miss, id, "plan").await.json().await.unwrap();
    for entry in planned["provider"].as_array().unwrap() {
        assert_eq!(entry["state"], "pending");
    }
    assert_eq!(upload_sessions::save_count(id), 1);
    assert_eq!(std::fs::metadata(&record_path).unwrap().ino(), before_ino);
    assert_eq!(session.record.read().await.planned_provider_keys.len(), 4);
    assert_eq!(missing_probe.state.heads.load(Ordering::SeqCst), 4);

    assert_eq!(mutation(&f_miss, id, "plan").await.status(), StatusCode::OK);
    assert_eq!(missing_probe.state.heads.load(Ordering::SeqCst), 4);

    // When 4 CDN blobs transition to Available, persist record.json in a single
    // batched save, survive restart, and reflect a concurrent PUT /files/...
    let gate = HoldGate::new();
    let ok_probe = ProbeProvider::new(200, 0, Some(gate.clone())).await;
    let mut f_ok = Fixture::with_provider(Default::default(), ok_probe.provider.clone()).await;
    let created = create_value(&f_ok, &value).await;
    let id = created["upload_id"].as_str().unwrap().to_owned();
    let session = f_ok.boundary.sessions.get("example", &id).await.unwrap();
    assert_eq!(upload_sessions::save_count(&id), 1);

    let plan_client = f_ok.client.clone();
    let plan_url = f_ok.url(&format!("/{id}/plan"));
    let plan_task = tokio::spawn(async move {
        plan_client
            .post(plan_url)
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap()
    });

    gate.entered
        .subscribe()
        .wait_for(|entered| *entered)
        .await
        .unwrap();

    // Concurrent PUT arrives while provider HEADs are in flight (lock dropped).
    assert_eq!(
        f_ok.client
            .put(f_ok.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );

    gate.release.send_replace(true);
    let plan_response = plan_task.await.unwrap();
    assert_eq!(plan_response.status(), StatusCode::OK);
    let plan_body: Value = plan_response.json().await.unwrap();
    for entry in plan_body["provider"].as_array().unwrap() {
        assert_eq!(entry["state"], "verified");
    }
    assert_eq!(plan_body["received"].as_array().unwrap().len(), 1);
    assert_eq!(plan_body["received"][0]["path"], "index.html");
    assert_eq!(plan_body["missing_files"].as_array().unwrap().len(), 1);
    assert_eq!(plan_body["missing_files"][0]["path"], "_emails/receipt.html");
    assert_eq!(upload_sessions::save_count(&id), 2);
    assert_eq!(session.record.read().await.planned_provider_keys.len(), 4);

    // Restart verifies the single batched record.json save persisted all 4 blobs.
    drop(session);
    f_ok.restart().await;
    let status: Value = f_ok
        .client
        .get(f_ok.url(&format!("/{id}")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for entry in status["provider"].as_array().unwrap() {
        assert_eq!(entry["state"], "verified");
    }
}

#[tokio::test]
async fn delayed_provider_checks_cannot_commit_after_revocation_or_expiry() {
    for planning in [true, false] {
        let gate = HoldGate::new();
        let probe = ProbeProvider::new(200, 0, Some(gate.clone())).await;
        let f = Fixture::with_provider(Default::default(), probe.provider.clone()).await;
        f.task_grant();
        let created = create_value(&f, &single_request(false, b"abc")).await;
        let id = created["upload_id"].as_str().unwrap();
        let operation = if planning {
            f.client.post(f.url(&format!("/{id}/plan")))
        } else {
            *f.policy.expiry.lock().unwrap() = Some(upload_sessions::now() + 20);
            let entry = created["inventory"]["cdn_blobs"][0]["entry_id"].as_str().unwrap();
            f.client.put(f.url(&format!("/{id}/assets/{entry}/single"))).body("abc")
        };
        let pending = tokio::spawn(operation.bearer_auth("owner-token").send());
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            gate.entered.subscribe().wait_for(|entered| *entered).await.unwrap();
        }).await.expect("provider probe did not start");
        if planning {
            f.policy.denied.store(true, Ordering::SeqCst);
            super::grant_tests::elapse_six_seconds().await;
        } else {
            *f.policy.expiry.lock().unwrap() = Some(upload_sessions::now() - 1);
        }
        gate.release.send_replace(true);
        code(pending.await.unwrap().unwrap(), StatusCode::UNAUTHORIZED, "invalid_token").await;
        assert_eq!(f.policy.actions(), ["plan", "create", "upload", "upload"]);
        let session = f.boundary.sessions.get("example", id).await.unwrap();
        let record = session.record.read().await;
        assert!(matches!(record.provider[0], Operation::Pending));
        assert!(record.planned_provider_keys.is_empty());
    }
}

#[tokio::test]
async fn plan_aborts_and_expires_cleanly_while_provider_heads_in_flight() {
    let value = multi_blob_request(4);

    // Concurrent DELETE aborts cleanly while provider HEADs are stalled.
    let abort_gate = HoldGate::new();
    let abort_probe = ProbeProvider::new(200, 0, Some(abort_gate.clone())).await;
    let f_abort = Fixture::with_provider(Default::default(), abort_probe.provider.clone()).await;
    let created = create_value(&f_abort, &value).await;
    let id = created["upload_id"].as_str().unwrap().to_owned();
    let plan_client = f_abort.client.clone();
    let plan_url = f_abort.url(&format!("/{id}/plan"));
    let plan_task = tokio::spawn(async move {
        plan_client
            .post(plan_url)
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap()
    });
    abort_gate
        .entered
        .subscribe()
        .wait_for(|entered| *entered)
        .await
        .unwrap();
    assert_eq!(
        f_abort
            .client
            .delete(f_abort.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let response = tokio::time::timeout(std::time::Duration::from_secs(2), plan_task)
        .await
        .expect("plan did not abort promptly")
        .unwrap();
    code(response, StatusCode::GONE, "upload_expired").await;
    let session = f_abort.boundary.sessions.get("example", &id).await.unwrap();
    let record = session.record.read().await;
    assert_eq!(record.state, UploadState::Cancelled);
    assert!(record.cleanup_complete);
    assert!(record
        .provider
        .iter()
        .all(|op| matches!(op, Operation::Pending)));
    assert!(record.planned_provider_keys.is_empty());

    // Session expiry while provider HEADs are stalled fails cleanly without mutating state.
    let expiry_gate = HoldGate::new();
    let expiry_probe = ProbeProvider::new(200, 0, Some(expiry_gate.clone())).await;
    let f_exp = Fixture::with_provider(Default::default(), expiry_probe.provider.clone()).await;
    let created = create_value(&f_exp, &value).await;
    let exp_id = created["upload_id"].as_str().unwrap().to_owned();
    {
        let session = f_exp
            .boundary
            .sessions
            .get("example", &exp_id)
            .await
            .unwrap();
        session.record.write().await.expires_at = upload_sessions::now() + 1;
    }
    let exp_client = f_exp.client.clone();
    let exp_url = f_exp.url(&format!("/{exp_id}/plan"));
    let exp_task = tokio::spawn(async move {
        exp_client
            .post(exp_url)
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap()
    });
    expiry_gate
        .entered
        .subscribe()
        .wait_for(|entered| *entered)
        .await
        .unwrap();
    let response = tokio::time::timeout(std::time::Duration::from_secs(3), exp_task)
        .await
        .expect("plan did not expire promptly")
        .unwrap();
    code(response, StatusCode::GONE, "upload_expired").await;
    let session = f_exp
        .boundary
        .sessions
        .get("example", &exp_id)
        .await
        .unwrap();
    let record = session.record.read().await;
    assert!(record
        .provider
        .iter()
        .all(|op| matches!(op, Operation::Pending)));
    assert!(record.planned_provider_keys.is_empty());
}

#[tokio::test]
async fn plan_reuses_multichunk_file_and_fails_closed_on_corrupted_file() {
    let f = Fixture::new(Default::default()).await;
    let large: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
    let payload = json!({
        "version": 1,
        "branch": "main",
        "files": [{
            "role": "public",
            "path": "bundle.js",
            "size": large.len(),
            "sha256": format!("{:x}", Sha256::digest(&large)),
        }]
    });

    let first = create_value(&f, &payload).await;
    let first_id = first["upload_id"].as_str().unwrap();
    assert_eq!(
        f.client
            .put(f.url(&format!("/{first_id}/files/public/bundle.js")))
            .bearer_auth("owner-token")
            .body(large.clone())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        mutation(&f, first_id, "finalize").await.status(),
        StatusCode::OK
    );

    let second = create_value(&f, &payload).await;
    let second_id = second["upload_id"].as_str().unwrap();
    let planned: Value = mutation(&f, second_id, "plan").await.json().await.unwrap();
    assert_eq!(planned["missing_files"], json!([]));
    assert_eq!(planned["received"].as_array().unwrap().len(), 1);
    let copied = f
        .directory
        .path()
        .join("sites/example/builds")
        .join(second_id)
        .join("public/bundle.js");
    assert_eq!(std::fs::read(&copied).unwrap(), large);

    let third = create_value(&f, &payload).await;
    let third_id = third["upload_id"].as_str().unwrap();
    let third_public = f
        .directory
        .path()
        .join("sites/example/builds")
        .join(third_id)
        .join("public");
    std::fs::create_dir_all(&third_public).unwrap();
    std::fs::write(third_public.join("bundle.js"), b"corrupted").unwrap();
    code(
        mutation(&f, third_id, "plan").await,
        StatusCode::CONFLICT,
        "integrity_failed",
    )
    .await;
}

#[tokio::test]
async fn task_transfer_requires_confirmation_and_only_observes_a_lost_publish_reply() {
    let provider = ProviderFixture::for_object(false, "example/test/assets-rev/asset.bin").await;
    let mut f = Fixture::with_provider(Default::default(), provider.provider.clone()).await;
    f.task_grant();
    let value = single_request(false, b"abc");
    let site = format!("{}/v1/websites/example", f.origin);
    assert_eq!(
        f.client.get(site).bearer_auth("owner-token").send().await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(inspect_assets(&f, &value).await.status(), StatusCode::OK);
    f.policy.assert_requests(&[
        "GET /api/v1/sites/example/publication-site",
        "POST /api/v1/sites/example/authorize",
        "GET /api/v1/sites/example/manifest?branch=main",
    ]);
    assert_eq!(f.policy.actions(), ["plan"]);
    assert!(f.policy.bound_upload.lock().unwrap().is_none());
    assert!(f.boundary.sessions.entries.lock().await.is_empty());

    let created = create_value(&f, &value).await;
    assert_public(&created);
    let id = created["upload_id"].as_str().unwrap();
    let op = created["operation_id"].as_str().unwrap();
    let entry = created["inventory"]["cdn_blobs"][0]["entry_id"].as_str().unwrap();
    assert_eq!(created["inventory"]["manifest"]["upload_id"], id);
    assert_eq!(f.policy.bound_upload.lock().unwrap().as_ref(), Some(&json!(id)));
    assert_eq!(mutation(&f, id, "plan").await.status(), StatusCode::OK);
    upload(&f, id).await;
    let asset = format!("/{id}/assets/{entry}/single");
    assert_eq!(asset_part(&f, &asset, "abc").await.status(), StatusCode::NO_CONTENT);
    assert!(provider.object_is(b"abc"));
    assert_eq!(f.policy.actions(), [
        "plan", "plan", "create", "upload", "upload", "upload", "upload",
    ]);
    let record = f.directory.path().join(format!("sessions/{id}/record.json"));
    let persisted = std::fs::read_to_string(record).unwrap();
    for secret in ["owner-token", SECRET, "token_expires_at"] {
        assert!(!persisted.contains(secret));
    }
    assert_eq!(serde_json::from_str::<Value>(&persisted).unwrap()["binding"]["grant_id"], GRANT);

    f.policy.seen.lock().unwrap().clear();
    f.restart().await;
    f.policy.publish_success.store(true, Ordering::SeqCst);
    f.policy.lose_publish_response.store(true, Ordering::SeqCst);
    code(mutation(&f, id, "finalize").await, StatusCode::FORBIDDEN, "deploy_forbidden").await;
    code(mutation(&f, id, "recover").await, StatusCode::FORBIDDEN, "deploy_forbidden").await;
    assert!(f.policy.publishes.lock().unwrap().is_empty());
    assert!(f.policy.recoveries.lock().unwrap().is_empty());
    assert_eq!(f.policy.actions(), ["upload", "upload", "publish", "recover"]);

    f.policy.confirmed.store(true, Ordering::SeqCst);
    f.policy.seen.lock().unwrap().clear();
    f.policy.requests.lock().unwrap().clear();
    for _ in 0..2 {
        let result: Value = mutation(&f, id, "finalize").await.json().await.unwrap();
        assert_public(&result);
        let publication = &result["publication"];
        assert_eq!(publication["result"], "succeeded");
        assert_eq!(publication["upload_id"], id);
        assert_eq!(publication["operation_id"], op);
        assert_eq!(publication["manifest_id"], created["manifest_id"]);
    }
    let observe = format!("GET /api/v1/sites/example/publications/{op}");
    f.policy.assert_requests(&[
        "POST /api/v1/sites/example/authorize",
        "POST /api/v1/sites/example/authorize",
        "POST /api/v1/sites/example/publications",
        &observe,
        "POST /api/v1/sites/example/authorize",
        &observe,
    ]);
    assert_eq!(f.policy.actions(), ["inspect", "publish", "inspect"]);
    assert_eq!(f.policy.publishes.lock().unwrap().len(), 1);
    assert_eq!(f.policy.ack_reads.load(Ordering::SeqCst), 2);
    code(mutation(&f, id, "recover").await, StatusCode::FORBIDDEN, "deploy_forbidden").await;
    assert!(f.policy.recoveries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn changed_grant_cannot_authorize_publication_or_recovery_after_restart() {
    let mut f = Fixture::new(Default::default()).await;
    f.task_grant();
    f.policy.confirmed.store(true, Ordering::SeqCst);
    f.policy.publish_success.store(true, Ordering::SeqCst);
    f.policy.publish_pending.store(true, Ordering::SeqCst);
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    upload(&f, id).await;
    f.restart().await;
    *f.policy.change_decision.lock().unwrap() = Some(("publish", json!({"grant_id":OTHER_GRANT})));
    code(mutation(&f, id, "finalize").await, StatusCode::NOT_FOUND, "upload_not_found").await;
    assert!(f.policy.publishes.lock().unwrap().is_empty());
    *f.policy.change_decision.lock().unwrap() = None;
    let submitted: Value = mutation(&f, id, "finalize").await.json().await.unwrap();
    assert_eq!(submitted["publication"]["result"], "pending");

    f.restart().await;
    *f.policy.change_decision.lock().unwrap() = Some(("recover", json!({"grant_id":OTHER_GRANT})));
    code(mutation(&f, id, "recover").await, StatusCode::NOT_FOUND, "upload_not_found").await;
    assert!(f.policy.recoveries.lock().unwrap().is_empty());
    *f.policy.change_decision.lock().unwrap() = None;
    let recovered: Value = mutation(&f, id, "recover").await.json().await.unwrap();
    assert_eq!(recovered["publication"], submitted["publication"]);
    assert_eq!(f.policy.publishes.lock().unwrap().len(), 1);
    assert_eq!(f.policy.recoveries.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn private_page_resume_and_reuse_never_touch_public_storage() {
    let provider = ProviderFixture::for_object(true, "example/test/assets-rev/plan.pdf").await;
    let mut f = Fixture::with_provider(Default::default(), provider.provider.clone()).await;
    let path = "private/guests/files/plan.pdf";
    let mut inventory = request();
    let file = json!({"role":"private","path":path,"size":3,
                      "sha256":format!("{:x}",Sha256::digest(b"pdf"))});
    inventory["files"].as_array_mut().unwrap().push(file.clone());
    for role in ["public", "cdn"] {
        let mut wrong = inventory.clone();
        if role == "cdn" {
            wrong["files"].as_array_mut().unwrap().pop();
            wrong["cdn_blobs"] = json!([{"path":path,"size":3,"content_type":"application/pdf"}]);
        } else {
            wrong["files"][2]["role"] = json!(role);
        }
        let result = f.client.post(f.url("")).bearer_auth("owner-token")
            .json(&wrong).send().await.unwrap();
        assert!(result.status().is_client_error());
    }
    let initial = create_value(&f, &inventory).await;
    let id = initial["upload_id"].as_str().unwrap();
    upload(&f, id).await;
    code(mutation(&f, id, "finalize").await, StatusCode::CONFLICT, "transfer_incomplete").await;
    f.restart().await;
    for (role, data, accepted) in [
        ("public", "pdf", false), ("private", "bad", false), ("private", "pdf", true)
    ] {
        let response = f.client.put(f.url(&format!("/{id}/files/{role}/{path}")))
            .bearer_auth("owner-token").body(data).send().await.unwrap();
        assert_eq!(response.status() == StatusCode::NO_CONTENT, accepted);
    }
    let result: Value = mutation(&f, id, "finalize").await.json().await.unwrap();
    assert_eq!(result["state"], "completed", "{result}");
    let root = f.directory.path().join("sites/example/builds").join(id);
    let manifest: Value = serde_json::from_slice(&std::fs::read(root.join("release.json")).unwrap()).unwrap();
    assert_eq!(manifest["private_files"][1]["path"], path);
    assert_eq!(manifest["private_files"][1]["sha256"], file["sha256"]);
    assert_eq!(std::fs::read(root.join(path)).unwrap(), b"pdf");
    assert_eq!(root.join(path).metadata().unwrap().permissions().mode() & 0o777, 0o440);
    assert!(!root.join("public/private").exists());
    let next = create_value(&f, &inventory).await;
    let id = next["upload_id"].as_str().unwrap();
    let warm: Value = mutation(&f, id, "plan").await.json().await.unwrap();
    assert_eq!(warm["missing_files"], json!([]));
    assert!(provider.methods().is_empty());
}

#[tokio::test]
async fn private_only_site_keeps_an_empty_public_root() {
    let f = Fixture::new(Default::default()).await;
    let mut inventory = request();
    inventory["files"].as_array_mut().unwrap().remove(0);
    inventory["files"][0]["path"] = json!("private/team/index.html");
    let created = create_value(&f, &inventory).await;
    let id = created["upload_id"].as_str().unwrap();
    let result = f.client.put(f.url(&format!("/{id}/files/private/private/team/index.html")))
        .bearer_auth("owner-token").body("def").send().await.unwrap();
    assert_eq!(result.status(), StatusCode::NO_CONTENT);
    let result: Value = mutation(&f, id, "finalize").await.json().await.unwrap();
    assert_eq!(result["state"], "completed");
    let root = f.directory.path().join("sites/example/builds").join(id);
    assert_eq!(std::fs::read_dir(root.join("public")).unwrap().count(), 0);
    assert_eq!(std::fs::read(root.join("private/team/index.html")).unwrap(), b"def");
}
