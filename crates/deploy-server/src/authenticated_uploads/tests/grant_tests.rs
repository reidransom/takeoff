use super::*;
use tokio::io::AsyncWriteExt;
use tokio::time::{timeout, Duration};

fn create(f: &Fixture, value: &Value) -> reqwest::RequestBuilder {
    f.client
        .post(f.url(""))
        .bearer_auth("owner-token")
        .json(value)
}

async fn assert_unallocated(f: &Fixture) {
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
    assert!(storage::directories(&f.boundary.sessions.root)
        .unwrap()
        .is_empty());
    assert!(!f.directory.path().join("sites/example/builds").exists());
}

async fn wait_for_calls(f: &Fixture, count: usize) {
    timeout(Duration::from_secs(3), async {
        while f.policy.seen.lock().unwrap().len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("daemon did not reach the authorizer");
}

#[tokio::test]
async fn invalid_inventory_and_derived_bucket_keys_do_not_spend_the_grant() {
    let f = Fixture::new(crate::limits::Limits {
        max_temporary_bytes: 32,
        ..Default::default()
    })
    .await;
    f.task_grant();
    let mut invalid = request();
    invalid["files"][0]["path"] = json!("../escape");
    code(
        create(&f, &invalid).send().await.unwrap(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    let mut oversized = request();
    oversized["files"][0]["size"] = json!(32);
    code(
        create(&f, &oversized).send().await.unwrap(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "upload_limit",
    )
    .await;
    f.policy.assert_requests(&[
        "GET /api/v1/publications/authenticate",
        "GET /api/v1/publications/authenticate",
    ]);

    // The prefix alone is valid. The full object name exceeds 1024 bytes.
    *f.policy.storage_policy.lock().unwrap() = Some(json!({
        "environment":"test", "cdn_base_url":"https://cdn.invalid/public/",
        "bucket_key_prefix":format!("example/test/{}/", "a".repeat(1008))
    }));
    let mut asset = request();
    asset["cdn_blobs"] =
        json!([{"path":"asset.bin","size":3,"content_type":"application/octet-stream"}]);
    for url in [f.url(""), format!("{}/v1/websites/example/plan", f.origin)] {
        code(
            f.client
                .post(url)
                .bearer_auth("owner-token")
                .json(&asset)
                .send()
                .await
                .unwrap(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
    }
    assert_eq!(f.policy.actions(), ["plan", "plan"]);
    assert!(f.policy.bound_upload.lock().unwrap().is_none());
    assert_unallocated(&f).await;
}

#[tokio::test]
async fn malformed_plan_cannot_start_a_claim() {
    let f = Fixture::new(Default::default()).await;
    f.task_grant();
    for change in [
        json!({"grant_id": "invalid"}),
        json!({"upload_id": upload_sessions::uuid()}),
        json!({"token_expires_at": null}),
        json!({"action":"create"}),
        json!({"policy_fingerprint":"0".repeat(64)}),
    ] {
        *f.policy.change_decision.lock().unwrap() = Some(("plan", change));
        code(
            create(&f, &request()).send().await.unwrap(),
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization_unavailable",
        )
        .await;
    }
    assert_eq!(f.policy.actions(), ["plan"; 5]);
    assert_unallocated(&f).await;
}

#[tokio::test]
async fn create_must_confirm_the_preflight_scope_and_fingerprint_even_with_a_bucket_override() {
    let policy = json!({
        "environment":"test","cdn_base_url":"https://cdn.invalid/public/",
        "bucket_key_prefix":"example/test/assets/"
    });
    let mut drift = policy.clone();
    drift["bucket_key_prefix"] = json!("example/test/other/");
    for change in [
        json!({"user_id":2}),
        json!({"website_id":4}),
        json!({"grant_id":OTHER_GRANT}),
        json!({"token_expires_at":timestamp(upload_sessions::now() + 120)}),
        json!({"grant_id":null}),
        json!({"upload_id":null}),
        json!({"upload_id":upload_sessions::uuid()}),
        json!({"expected_generation":12}),
        json!({"policy_fingerprint":"0".repeat(64)}),
        json!({"storage_policy":drift,"policy_fingerprint":fingerprint(&drift)}),
    ] {
        let f = Fixture::new(Default::default()).await;
        f.task_grant();
        f.policy.generation.store(11, Ordering::SeqCst);
        *f.policy.storage_policy.lock().unwrap() = Some(policy.clone());
        *f.policy.change_decision.lock().unwrap() = Some(("create", change));
        code(
            create(&f, &request()).send().await.unwrap(),
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization_unavailable",
        )
        .await;
        assert_eq!(f.policy.actions(), ["plan", "create"]);
        assert!(f.policy.bound_upload.lock().unwrap().is_some());
        assert_unallocated(&f).await;
    }
}

#[tokio::test]
async fn pending_claim_reserves_capacity_without_blocking_the_registry() {
    let f = Fixture::new(crate::limits::Limits {
        max_pending_plans: 1,
        ..Default::default()
    })
    .await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.policy.pause_create.lock().unwrap() = Some(gate.clone());
    let pending = tokio::spawn(create(&f, &request()).send());
    wait_for_calls(&f, 2).await;
    let rejected = timeout(Duration::from_secs(3), create(&f, &request()).send())
        .await
        .expect("session registry held across Dash claim")
        .unwrap();
    code(rejected, StatusCode::PAYLOAD_TOO_LARGE, "upload_limit").await;
    assert_eq!(f.policy.actions(), ["plan", "create", "plan"]);
    assert_unallocated(&f).await;
    gate.notify_one();
    assert_eq!(
        pending.await.unwrap().unwrap().status(),
        StatusCode::CREATED
    );
    assert_eq!(f.boundary.sessions.entries.lock().await.len(), 1);
}

#[tokio::test]
async fn lost_create_reply_never_retries_or_installs_a_replacement() {
    let mut f = Fixture::new(Default::default()).await;
    f.task_grant();
    f.policy.lose_create_response.store(true, Ordering::SeqCst);
    code(
        create(&f, &request()).send().await.unwrap(),
        StatusCode::SERVICE_UNAVAILABLE,
        "authorization_unavailable",
    )
    .await;
    let claimed = f.policy.bound_upload.lock().unwrap().clone().unwrap();
    assert_eq!(f.policy.seen.lock().unwrap()[1]["upload_id"], claimed);
    assert_unallocated(&f).await;
    f.restart().await;
    code(
        f.client
            .get(f.url(&format!("/{}", claimed.as_str().unwrap())))
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap(),
        StatusCode::NOT_FOUND,
        "upload_not_found",
    )
    .await;
    assert_eq!(f.policy.actions(), ["plan", "create"]);

    // A separate explicit allocation request cannot rebind the already spent grant.
    f.policy.lose_create_response.store(false, Ordering::SeqCst);
    code(
        create(&f, &request()).send().await.unwrap(),
        StatusCode::CONFLICT,
        "identity_conflict",
    )
    .await;
    assert_eq!(f.policy.actions(), ["plan", "create", "plan", "create"]);
    assert_ne!(f.policy.seen.lock().unwrap()[3]["upload_id"], claimed);
    assert_eq!(
        f.policy.bound_upload.lock().unwrap().as_ref(),
        Some(&claimed)
    );
    assert_unallocated(&f).await;
}

#[tokio::test]
async fn restart_rejects_substitutions_between_grants_and_standalone_credentials() {
    for (task, token) in [
        (false, "other-task"),
        (true, "other-task"),
        (true, "standalone"),
    ] {
        let mut f = Fixture::new(Default::default()).await;
        if task {
            f.task_grant();
        }
        let created = f.create().await;
        let id = created["upload_id"].as_str().unwrap();
        f.restart().await;
        let path = f.url(&format!("/{id}"));
        for request in [
            f.client.get(&path),
            f.client
                .put(format!("{path}/files/public/index.html"))
                .body("abc"),
            f.client.post(format!("{path}/plan")),
            f.client.post(format!("{path}/finalize")),
            f.client.post(format!("{path}/recover")),
            f.client.delete(&path),
        ] {
            code(
                request.bearer_auth(token).send().await.unwrap(),
                StatusCode::NOT_FOUND,
                "upload_not_found",
            )
            .await;
        }
        let resumed = f
            .client
            .get(&path)
            .bearer_auth("owner-token")
            .send()
            .await
            .unwrap();
        assert_eq!(resumed.status(), StatusCode::OK);
        assert_eq!(resumed.json::<Value>().await.unwrap(), created);
        assert_eq!(
            f.policy.actions(),
            [
                "plan", "create", "inspect", "upload", "upload", "upload", "recover", "upload",
                "inspect",
            ]
        );
        assert!(f.policy.publishes.lock().unwrap().is_empty());
        assert!(f.policy.recoveries.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn fast_writes_authorize_once_per_request_and_short_lived_tokens_recheck() {
    for task in [false, true] {
        let f = Fixture::new(Default::default()).await;
        if task {
            f.task_grant();
        }
        let created = f.create().await;
        let id = created["upload_id"].as_str().unwrap();
        let put = |file: &str, bytes: &'static str| {
            f.client
                .put(f.url(&format!("/{id}/files/{file}")))
                .bearer_auth("owner-token")
                .body(bytes)
        };
        for _ in 0..2 {
            assert_eq!(
                put("public/index.html", "abc")
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NO_CONTENT
            );
        }
        assert_eq!(f.policy.actions(), ["plan", "create", "upload", "upload"]);
        *f.policy.expiry.lock().unwrap() = Some(upload_sessions::now() + 30);
        assert_eq!(
            put("public/index.html", "abc")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(&f.policy.actions()[4..], ["upload", "upload"]);
        *f.policy.expiry.lock().unwrap() = Some(upload_sessions::now() - 1);
        code(
            put("private/_emails/receipt.html", "def")
                .send()
                .await
                .unwrap(),
            StatusCode::UNAUTHORIZED,
            "invalid_token",
        )
        .await;
        assert_eq!(&f.policy.actions()[6..], ["upload"]);
        assert!(!f
            .directory
            .path()
            .join(format!("sites/example/builds/{id}/_emails/receipt.html"))
            .exists());
    }
}

// Advance only this runtime's elapsed clock while a request is blocked.
pub(super) async fn elapse_six_seconds() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn slow_body_and_lock_wait_reauthorize_before_installing_a_file() {
    for blocked_lock in [false, true] {
        let f = Fixture::new(Default::default()).await;
        let created = f.create().await;
        let id = created["upload_id"].as_str().unwrap();
        let session = f.boundary.sessions.get("example", id).await.unwrap();
        let put = f
            .client
            .put(f.url(&format!("/{id}/files/public/index.html")))
            .bearer_auth("owner-token");
        let pending = if blocked_lock {
            let gate = session.active_writes.write().await;
            let pending = tokio::spawn(put.body("abc").send());
            wait_for_calls(&f, 3).await;
            elapse_six_seconds().await;
            f.policy.denied.store(true, Ordering::SeqCst);
            drop(gate);
            pending
        } else {
            let (mut tx, rx) = tokio::io::duplex(64);
            let stream = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(rx));
            let pending = tokio::spawn(put.body(stream).send());
            tx.write_all(b"a").await.unwrap();
            timeout(Duration::from_secs(3), async {
                while session.active_writes.try_write().is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            elapse_six_seconds().await;
            f.policy.denied.store(true, Ordering::SeqCst);
            tx.write_all(b"bc").await.unwrap();
            pending
        };
        code(
            pending.await.unwrap().unwrap(),
            StatusCode::UNAUTHORIZED,
            "invalid_token",
        )
        .await;
        assert_eq!(f.policy.actions(), ["plan", "create", "upload", "upload"]);
        assert!(session
            .received(&*session.record.read().await)
            .unwrap()
            .is_empty());
    }
}
