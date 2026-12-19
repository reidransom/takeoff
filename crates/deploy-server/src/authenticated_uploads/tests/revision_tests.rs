use super::*;

#[tokio::test]
async fn revision_header_covers_every_method_after_fresh_authentication() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let original = std::fs::read(f.directory.path().join(format!("sessions/{id}/record.json"))).unwrap();
    let client = reqwest::Client::new();
    let endpoints = [
        ("POST", format!("{}/v1/websites/example/plan", f.origin)),
        ("POST", f.url("")),
        ("GET", f.url(&format!("/{id}"))),
        ("DELETE", f.url(&format!("/{id}"))),
        ("PUT", f.url(&format!("/{id}/files/public/index.html"))),
        ("POST", f.url(&format!("/{id}/plan"))),
        ("POST", f.url(&format!("/{id}/finalize"))),
        ("POST", f.url(&format!("/{id}/recover"))),
        ("PUT", f.url(&format!("/{id}/assets/0/single"))),
        ("PUT", f.url(&format!("/{id}/assets/0/parts/1"))),
        ("POST", f.url(&format!("/{id}/assets/0/complete"))),
    ];
    for (method, url) in endpoints {
        for declaration in [None, Some("2"), Some("3"), Some("1, 1"), Some("duplicate")] {
            let before = f.policy.token_checks.load(Ordering::SeqCst);
            let mut request = client.request(method.parse().unwrap(), &url)
                .bearer_auth("owner-token").build().unwrap();
            if let Some(value) = declaration {
                if value == "duplicate" {
                    request.headers_mut().append("x-website-protocol-version", "1".parse().unwrap());
                    request.headers_mut().append("x-website-protocol-version", "1".parse().unwrap());
                } else {
                    request.headers_mut().insert("x-website-protocol-version", value.parse().unwrap());
                }
            }
            let response = client.execute(request).await.unwrap();
            assert_eq!(response.headers()["cache-control"], "no-store");
            code(response, StatusCode::UPGRADE_REQUIRED, "protocol_version_unsupported").await;
            assert_eq!(f.policy.token_checks.load(Ordering::SeqCst), before + 1);
        }
        f.policy.denied.store(true, Ordering::SeqCst);
        code(client.request(method.parse().unwrap(), &url).bearer_auth("owner-token")
            .send().await.unwrap(), StatusCode::UNAUTHORIZED, "invalid_token").await;
        f.policy.denied.store(false, Ordering::SeqCst);
    }
    assert_eq!(f.boundary.sessions.entries.lock().await.len(), 1);
    assert_eq!(std::fs::read(f.directory.path().join(format!("sessions/{id}/record.json"))).unwrap(), original);
    assert!(f.policy.publishes.lock().unwrap().is_empty());
    assert!(f.policy.recoveries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn json_revisions_shapes_and_obsolete_branch_fail_before_allocation() {
    let f = Fixture::new(Default::default()).await;
    for version in [0, 2, 3] {
        let mut value = request();
        value["version"] = json!(version);
        code(f.client.post(f.url("")).bearer_auth("owner-token").json(&value)
            .send().await.unwrap(), StatusCode::UPGRADE_REQUIRED, "protocol_version_unsupported").await;
        code(f.client.post(f.url("")).bearer_auth("owner-token")
            .json(&json!({"version":version,"target":"live","files":[]}))
            .send().await.unwrap(), StatusCode::UPGRADE_REQUIRED, "protocol_version_unsupported").await;
    }
    let mut shapes = vec![json!([1,"main",false,[],[]]).to_string()];
    let mut object_role = request();
    object_role["files"][0]["role"] = json!({"public":null});
    shapes.push(object_role.to_string());
    for (key, value) in [
        ("action", json!("create")), ("grant_id", json!(GRANT)),
        ("upload_id", json!(upload_sessions::uuid())), ("expected_generation", json!(1)),
        ("policy_fingerprint", json!("a".repeat(64))),
    ] {
        let mut injected = request();
        injected[key] = value;
        shapes.push(injected.to_string());
    }
    for version in [json!("1"), json!(1.0), json!(true), Value::Null, json!(-1), json!(9007199254740992u64)] {
        let mut value = request();
        value["version"] = version;
        shapes.push(value.to_string());
    }
    let mut missing = request();
    missing.as_object_mut().unwrap().remove("version");
    shapes.push(missing.to_string());
    let mut mixed = request();
    mixed["target"] = json!("live");
    shapes.push(mixed.to_string());
    mixed.as_object_mut().unwrap().remove("branch");
    shapes.push(mixed.to_string());
    shapes.push(r#"{"version":1,"version":1,"branch":"main","files":[]}"#.into());
    shapes.push(r#"{"version":1,"branch":"main","files":[],"extra":null}"#.into());
    shapes.push(r#"{"version":1,"branch":"main","files":[{"role":"public","path":"index.html","size":true,"sha256":"bad"}]}"#.into());
    for body in shapes {
        let before = f.policy.token_checks.load(Ordering::SeqCst);
        code(f.client.post(f.url("")).bearer_auth("owner-token")
            .header("content-type", "application/json").body(body.clone()).send().await.unwrap(),
            StatusCode::UNPROCESSABLE_ENTITY, "invalid_request").await;
        assert_eq!(f.policy.token_checks.load(Ordering::SeqCst), before + 1);
        code(f.client.post(f.url("")).bearer_auth("invalid")
            .header("content-type", "application/json").body(body).send().await.unwrap(),
            StatusCode::UNAUTHORIZED, "invalid_token").await;
    }
    let mut obsolete = request();
    obsolete["branch"] = json!("live");
    let response = f.client.post(f.url("")).bearer_auth("owner-token").json(&obsolete).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "branch_unavailable");
    assert_eq!(body["error"]["details"], json!({"reason":"obsolete_branch"}));
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
    assert!(f.policy.publishes.lock().unwrap().is_empty());
    assert!(storage::directories(&storage::open_directory(&f.boundary.sessions.sites, "example").unwrap()).unwrap().is_empty());
}

#[tokio::test]
async fn incompatible_record_anywhere_blocks_all_rewriting_accounting_and_orphan_cleanup() {
    let f = Fixture::new(Default::default()).await;
    let first = f.create().await;
    let second = f.create().await;
    let first_id = first["upload_id"].as_str().unwrap();
    let second_id = second["upload_id"].as_str().unwrap();
    let first_path = f.directory.path().join(format!("sessions/{first_id}/record.json"));
    let second_path = f.directory.path().join(format!("sessions/{second_id}/record.json"));
    let first_value: Value = serde_json::from_slice(&std::fs::read(&first_path).unwrap()).unwrap();
    let valid_bytes = serde_json::to_vec_pretty(&first_value).unwrap();
    std::fs::write(&first_path, &valid_bytes).unwrap();
    let original: Value = serde_json::from_slice(&std::fs::read(&second_path).unwrap()).unwrap();
    let orphan = f.directory.path().join("sessions").join(upload_sessions::uuid());
    std::fs::create_dir(&orphan).unwrap();
    let root = storage::directory(f.directory.path()).unwrap();
    let mut incompatible = Vec::new();
    for pointer in ["/version", "/request/version", "/inventory/manifest/version"] {
        let mut value = original.clone();
        *value.pointer_mut(pointer).unwrap() = json!(2);
        incompatible.push(value);
    }
    for pointer in ["/binding", "/request", "/inventory/manifest"] {
        let mut value = original.clone();
        value.pointer_mut(pointer).unwrap()["target"] = json!("live");
        incompatible.push(value);
    }
    for pointer in ["/binding/branch", "/request/branch", "/inventory/manifest/branch"] {
        let mut value = original.clone();
        *value.pointer_mut(pointer).unwrap() = json!("preview");
        incompatible.push(value);
    }
    let mut positional = original.clone();
    positional["binding"] = json!([null,1,3,"example","main",0,original["binding"]["storage_policy"]]);
    incompatible.push(positional);
    let mut missing_grant = original.clone();
    missing_grant["binding"].as_object_mut().unwrap().remove("grant_id");
    incompatible.push(missing_grant);
    for (key, value) in [("grant_id", json!("invalid")), ("intent_digest", json!("a".repeat(64)))] {
        let mut obsolete = original.clone();
        obsolete["binding"][key] = value;
        incompatible.push(obsolete);
    }
    let mut duplicate_operation = original.clone();
    duplicate_operation["operation_id"] = first_value["operation_id"].clone();
    incompatible.push(duplicate_operation);
    let mut unknown = original.clone();
    unknown["unexpected"] = Value::Null;
    incompatible.push(unknown);
    for value in incompatible {
        let invalid_bytes = serde_json::to_vec_pretty(&value).unwrap();
        std::fs::write(&second_path, &invalid_bytes).unwrap();
        assert!(Sessions::open(&root, &f.boundary.sessions.sites, Default::default()).is_err());
        assert_eq!(std::fs::read(&first_path).unwrap(), valid_bytes);
        assert_eq!(std::fs::read(&second_path).unwrap(), invalid_bytes);
        assert!(orphan.exists());
    }
}

async fn inspect(f: &Fixture) -> reqwest::Response {
    f.client.post(format!("{}/v1/websites/example/plan", f.origin))
        .bearer_auth("owner-token").json(&request()).send().await.unwrap()
}

#[tokio::test]
async fn selected_historical_public_inventory_is_observed_without_rewriting_or_private_reuse() {
    let f = Fixture::new(Default::default()).await;
    f.policy.generation.store(1, Ordering::SeqCst);
    let historical = json!({"version":1,"website_id":3,"branch":"main","generation":1,
        "manifest":{"version":1,"site":"example","target":"live","upload_id":upload_sessions::uuid(),
            "files":[{"path":"index.html","size":3,"sha256":format!("{:x}",Sha256::digest(b"abc"))}],"assets":[]},
        "original_evidence":{"protocol":"retained_upload","version":1,"destination":"live",
            "manifest_id":"a".repeat(64),"request_fingerprint":null,"release_json_sha256":"b".repeat(64)}});
    *f.policy.selection.lock().unwrap() = Some(historical.clone());
    let response = inspect(&f).await;
    assert_eq!(response.status(), StatusCode::OK);
    let plan: Value = response.json().await.unwrap();
    assert_eq!(plan["version"], 1);
    assert_eq!(plan["removed"], json!([]));
    assert_eq!(plan["changed"], json!([]));
    assert_eq!(plan["missing_bytes"], 6);
    assert_eq!(f.policy.selection.lock().unwrap().as_ref(), Some(&historical));
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
    for (pointer, replacement) in [
        ("/version", json!(2)), ("/branch", json!("preview")), ("/website_id", json!(4)),
        ("/generation", json!(2)), ("/original_evidence", Value::Null),
        ("/original_evidence/destination", json!("preview")), ("/manifest/version", json!(2)),
    ] {
        let mut invalid = historical.clone();
        *invalid.pointer_mut(pointer).unwrap() = replacement;
        *f.policy.selection.lock().unwrap() = Some(invalid.clone());
        code(inspect(&f).await, StatusCode::SERVICE_UNAVAILABLE, "authorization_unavailable").await;
        assert_eq!(f.policy.selection.lock().unwrap().as_ref(), Some(&invalid));
    }
    let mut missing = historical.clone();
    missing.as_object_mut().unwrap().remove("original_evidence");
    *f.policy.selection.lock().unwrap() = Some(missing);
    code(inspect(&f).await, StatusCode::SERVICE_UNAVAILABLE, "authorization_unavailable").await;
    assert!(f.boundary.sessions.entries.lock().await.is_empty());
}

#[tokio::test]
async fn lost_publication_response_restart_and_recovery_keep_the_original_identity() {
    let mut f = Fixture::new(Default::default()).await;
    f.policy.publish_success.store(true, Ordering::SeqCst);
    f.policy.lose_publish_response.store(true, Ordering::SeqCst);
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let result = super::build_tests::complete(&f, id).await;
    assert_eq!(result["publication"]["state"], "committed");
    assert_eq!(result["publication"]["result"], "succeeded");
    assert_eq!(result["publication"]["operation_id"], created["operation_id"]);
    assert_eq!(result["publication"]["original_evidence"], Value::Null);
    f.restart().await;
    let replay: Value = f.client.post(f.url(&format!("/{id}/finalize")))
        .bearer_auth("owner-token").send().await.unwrap().json().await.unwrap();
    assert_eq!(replay["publication"], result["publication"]);
    assert_eq!(f.policy.publishes.lock().unwrap().len(), 1);
    f.policy.denied.store(true, Ordering::SeqCst);
    code(f.client.post(f.url(&format!("/{id}/recover"))).bearer_auth("owner-token")
        .send().await.unwrap(), StatusCode::UNAUTHORIZED, "invalid_token").await;
    assert!(f.policy.recoveries.lock().unwrap().is_empty());
    f.policy.denied.store(false, Ordering::SeqCst);
    let session = f.boundary.sessions.get("example", id).await.unwrap();
    let mut policy = serde_json::to_value(&session.binding.storage_policy).unwrap();
    policy["bucket_key_prefix"] = json!("example/test/changed/");
    *f.policy.storage_policy.lock().unwrap() = Some(policy);
    code(f.client.post(f.url(&format!("/{id}/recover"))).bearer_auth("owner-token")
        .send().await.unwrap(), StatusCode::CONFLICT, "policy_changed").await;
    assert!(f.policy.recoveries.lock().unwrap().is_empty());
    *f.policy.storage_policy.lock().unwrap() = None;
    f.policy.generation.store(1, Ordering::SeqCst);
    let recovered: Value = f.client.post(f.url(&format!("/{id}/recover")))
        .bearer_auth("owner-token").send().await.unwrap().json().await.unwrap();
    assert_eq!(recovered["publication"], result["publication"]);
    let recoveries = f.policy.recoveries.lock().unwrap();
    assert_eq!(recoveries.len(), 1);
    assert_eq!(recoveries[0]["upload_id"], created["upload_id"]);
    assert_eq!(recoveries[0]["manifest_id"], created["manifest_id"]);
    assert_eq!(f.policy.publishes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn extra_queries_and_bodyless_payloads_cannot_rebind_or_cause_effects() {
    let f = Fixture::new(Default::default()).await;
    let created = f.create().await;
    let id = created["upload_id"].as_str().unwrap();
    let path = f.directory.path().join(format!("sessions/{id}/record.json"));
    let before = std::fs::read(&path).unwrap();
    let endpoints = [
        ("GET", f.url(&format!("/{id}"))),
        ("DELETE", f.url(&format!("/{id}"))),
        ("POST", f.url(&format!("/{id}/plan"))),
        ("POST", f.url(&format!("/{id}/finalize"))),
        ("POST", f.url(&format!("/{id}/recover"))),
        ("POST", f.url(&format!("/{id}/assets/0/complete"))),
    ];
    for (method, url) in endpoints {
        for payload in [false, true] {
            let mut request = f.client.request(method.parse().unwrap(), &url).bearer_auth("owner-token");
            if payload {
                request = request.json(&json!({"version":1,"branch":"preview"}));
            } else {
                request = request.query(&[("branch", "preview")]);
            }
            code(request.send().await.unwrap(), StatusCode::UNPROCESSABLE_ENTITY, "invalid_request").await;
        }
    }
    for suffix in [format!("/{id}/files/public/index.html"),
        format!("/{id}/assets/0/single"), format!("/{id}/assets/0/parts/1")] {
        code(f.client.put(f.url(&suffix)).bearer_auth("owner-token")
            .query(&[("branch", "preview")]).body("abc").send().await.unwrap(),
            StatusCode::UNPROCESSABLE_ENTITY, "invalid_request").await;
    }
    f.policy.denied.store(true, Ordering::SeqCst);
    code(f.client.post(f.url(&format!("/{id}/finalize"))).bearer_auth("owner-token")
        .json(&json!({"branch":"preview"})).send().await.unwrap(),
        StatusCode::UNAUTHORIZED, "invalid_token").await;
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(f.boundary.sessions.entries.lock().await.len(), 1);
    assert!(f.policy.publishes.lock().unwrap().is_empty());
    assert!(f.policy.recoveries.lock().unwrap().is_empty());
}
