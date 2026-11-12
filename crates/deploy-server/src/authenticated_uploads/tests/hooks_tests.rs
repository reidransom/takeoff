use super::*;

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
async fn finalize(f: &Fixture, id: &str) -> reqwest::Response {
    f.client
        .post(f.url(&format!("/{id}/finalize")))
        .bearer_auth("owner-token")
        .send()
        .await
        .unwrap()
}
#[tokio::test]
async fn vetoes_precede_writes_and_retries_keep_identical_durable_events() {
    for rejected in ["site.pre_upload", "files.pre_upload"] {
        let mut f = Fixture::new(Default::default()).await;
        *f.policy.hook_fault.lock().unwrap() = Some(rejected.into());
        let mut inventory = request();
        inventory["cdn_blobs"] = json!([{"path":"asset.bin","size":3,"sha256":format!("{:x}",Sha256::digest(b"xyz")),"content_type":"application/octet-stream","parts_sha256":[]}]);
        let response = f
            .client
            .post(f.url(""))
            .bearer_auth("owner-token")
            .json(&inventory)
            .send()
            .await
            .unwrap();
        code(response, StatusCode::UNPROCESSABLE_ENTITY, "hook_rejected").await;
        let session = f
            .boundary
            .sessions
            .entries
            .lock()
            .await
            .values()
            .next()
            .unwrap()
            .clone();
        let id = session.upload_id.clone();
        assert!(!f
            .directory
            .path()
            .join(format!("sessions/{id}/payload"))
            .exists());
        assert!(matches!(
            session.record.read().await.provider[0],
            crate::provider_transfers::Operation::Pending
        ));
        let first = f.policy.hook_seen.lock().unwrap().last().unwrap().clone();
        f.restart().await;
        let response = f
            .client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token")
            .body("abc")
            .send()
            .await
            .unwrap();
        code(response, StatusCode::UNPROCESSABLE_ENTITY, "hook_rejected").await;
        assert_eq!(f.policy.hook_seen.lock().unwrap().last().unwrap(), &first);
        assert!(!f
            .directory
            .path()
            .join(format!("sessions/{id}/payload"))
            .exists());
        let response = f
            .client
            .put(f.url(&format!("/{id}/assets/0/single")))
            .bearer_auth("owner-token")
            .body("xyz")
            .send()
            .await
            .unwrap();
        code(response, StatusCode::UNPROCESSABLE_ENTITY, "hook_rejected").await;
        assert!(!f
            .directory
            .path()
            .join(format!("sessions/{id}/spool"))
            .exists());
    }
}
#[tokio::test]
async fn post_files_require_actual_complete_verified_bytes_and_veto_publication() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    assert_eq!(f.policy.hook_seen.lock().unwrap().len(), 2);
    code(
        finalize(&f, id).await,
        StatusCode::CONFLICT,
        "transfer_incomplete",
    )
    .await;
    assert_eq!(f.policy.hook_seen.lock().unwrap().len(), 2);
    upload(&f, id).await;
    *f.policy.hook_fault.lock().unwrap() = Some("files.post_upload".into());
    let response = finalize(&f, id).await;
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["error"],
        json!({"code":"hook_rejected","stage":"post_files","message":"An upload precondition was rejected","details":{"reason":"upload_rejected"}})
    );
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    assert!(!session.record.read().await.submission_started);
    assert!(!f.directory.path().join("staging").join(id).exists());
    assert!(!f
        .policy
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|(_, value)| value["action"] == "publish"));
}
#[tokio::test]
async fn unavailable_publication_is_unknown_and_status_never_mutates_saved_evidence() {
    let mut f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    upload(&f, id).await;
    let result: Value = finalize(&f, id).await.json().await.unwrap();
    assert_eq!(result["publication"]["result"], "unknown");
    assert_eq!(
        result["publication"]["operation_id"],
        created["operation_id"]
    );
    let record_path = f
        .directory
        .path()
        .join(format!("sessions/{id}/record.json"));
    let record = std::fs::read(&record_path).unwrap();
    assert!(!String::from_utf8_lossy(&record).contains("owner-token"));
    assert!(!String::from_utf8_lossy(&record).contains(SECRET));
    f.restart().await;
    let before = std::fs::read(&record_path).unwrap();
    for _ in 0..2 {
        let result: Value = f
            .client
            .get(f.url(&format!("/{id}")))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["publication"]["result"], "unknown");
        assert_eq!(
            result["publication"]["operation_id"],
            created["operation_id"]
        );
        assert_eq!(std::fs::read(&record_path).unwrap(), before);
    }
    f.boundary.cleanup_once().await;
    assert!(f.directory.path().join("staging").join(id).exists());
    let events = f.policy.hook_seen.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["site.pre_upload", "files.pre_upload", "files.post_upload"]
    );
    assert_eq!(events[1]["data"]["files"], events[2]["data"]["files"]);
}
