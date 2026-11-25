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
