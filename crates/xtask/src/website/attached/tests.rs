use super::*;
use std::os::unix::fs::symlink;

#[path = "http_tests.rs"]
mod http_tests;

fn expected(revision: &str) -> Inventory {
    let value: Value = serde_json::from_str(match revision {
        "A" => include_str!("../../../fixtures/website/inventory-A.json"),
        "B" => include_str!("../../../fixtures/website/inventory-B.json"),
        "rename" => include_str!("../../../fixtures/website/inventory-rename.json"),
        _ => unreachable!(),
    })
    .unwrap();
    serde_json::from_value(value["files"].clone()).unwrap()
}
fn observation() -> (Value, Inventory, Value, Value) {
    let expected = expected("A");
    let descriptor = json!({"site":"owned","site_id":1,"branch":"release","default_branch":"release","provider":{"prefix":"owned/dev/assets-rev/","cdn_origin":"https://cdn.example.com"}});
    let assets = canonical_assets(&descriptor, &expected).unwrap();
    let public = public_inventory(&expected, "site");
    let files: Vec<_> = public
        .iter()
        .map(|(path, entry)| json!({"path":path,"size":entry["size"],"sha256":entry["sha256"]}))
        .collect();
    let urls: BTreeSet<_> = assets
        .iter()
        .map(|asset| asset["url"].as_str().unwrap())
        .collect();
    let deploy = "00000000-0000-4000-8000-000000000001";
    let operation = "00000000-0000-4000-8000-000000000002";
    let manifest = json!({"version":1,"site":"owned","branch":descriptor["branch"],"upload_id":deploy,
        "files":files,"private_files":[],"assets":urls});
    let mut snapshot: BTreeMap<_, _> = public
        .iter()
        .map(|(path, entry)| {
            (
                format!("public/{path}"),
                json!({"size":entry["size"],"sha256":entry["sha256"],"mode":292}),
            )
        })
        .collect();
    snapshot.insert(
        "release.json".into(),
        json!({"size":4,"sha256":"internal","mode":256}),
    );
    let manifest_id = digest(&serde_json::to_vec(&manifest).unwrap());
    let root = format!("/srv/owned/builds/{deploy}");
    let publication = json!({"operation_id":operation,"upload_id":deploy,"manifest_id":manifest_id,"state":"committed",
        "result":"succeeded","expected_generation":14,"generation":15,"prior_release_id":5,
        "release_id":19,"manifest":manifest,"error":null,"attempt":1,"original_evidence":null});
    let before =
        json!({"selection":{"generation":14,"release_id":5},"publications":[],"releases":[]});
    let after = json!({"selection":{"generation":15,"release_id":19,"operation_id":operation,"public_root":format!("{root}/public")},
        "publications":[publication],"releases":[{"release_id":19,"manifest":manifest,"original_evidence":null,
        "build_manifest":manifest,"upload_id":deploy,"operation_id":operation,"root":root,"snapshot":snapshot}]});
    (descriptor, expected, before, after)
}
fn write_private(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}
fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}
fn args(root: &Path) -> Args {
    Args {
        dash_root: root.to_owned(),
        dash_origin: "https://dash.invalid".into(),
        descriptor: root.join("fixture.json"),
        client: root.join("takeoff"),
        run_dir: root.join("run"),
        evidence: root.join("evidence.json"),
        preflight_only: true,
    }
}
fn fixture(args: &Args) -> Value {
    let descriptor = json!({"schema":"dash.takeoff-e2e.fixture","schema_version":3,"protocol_version":1,
        "ownership_id":"owned-fixture","default_branch":"release",
        "identity":{"config_class":"app.config.DevConfig","storage_environment":"dev","dash_root":args.dash_root,"dash_origin":args.dash_origin,"instance":"owned","database":{"name":"dashdb_owned"}},
        "dash_origin":args.dash_origin,"daemon_origin":"http://127.0.0.1:9417","ca_file":null,
        "site_origin":"https://owned.invalid","storage_environment":"dev","branch":"release","site":"owned",
        "site_id":1,"owner_id":2,"branch_id":3,"token_file":args.dash_root.join("token"),
        "provider":{"prefix":"owned/dev/assets-rev/","cdn_origin":"https://cdn.example.com","bucket":"example-public-html"},
        "inspector":{"argv":[args.dash_root.join(".venv/bin/python"),args.dash_root.join("scripts/setup_takeoff_e2e.py"),"inspect","--instance","owned","--database","dashdb_owned","--descriptor",args.descriptor]}});
    bind_ownership(args, &descriptor);
    descriptor
}
fn bind_ownership(args: &Args, descriptor: &Value) {
    let keys = ["schema_version", "protocol_version", "identity", "ownership_id", "site",
        "site_id", "owner_id", "branch", "branch_id", "default_branch", "storage_environment"];
    let record: serde_json::Map<_, _> = keys.iter().map(|key| ((*key).into(), descriptor[*key].clone())).collect();
    write_private(&args.descriptor.parent().unwrap().join("ownership.json"), &Value::Object(record).to_string());
}
fn listing(descriptor: &Value, selection: &Value) -> Value {
    json!({"version":1,"site":descriptor["site"],"branch":descriptor["branch"],
        "release_id":selection["release_id"],"generation":selection["generation"],
        "inspection":{"state":"ready","edge_state":"unverified","edge_release_id":null,
            "pointer_release_id":selection["release_id"],"recorded_release_id":selection["release_id"],
            "generation":selection["generation"],"unresolved_activations":[]},"releases":[]})
}
fn inspection(descriptor: &Value) -> Value {
    json!({"schema":"dash.takeoff-e2e.inspection","schema_version":3,"protocol_version":1,
        "default_branch":descriptor["default_branch"],"read_only":true,"identity":descriptor["identity"],
        "site":"owned","site_id":1,"branch":descriptor["branch"],"branch_id":3,"storage_environment":"dev","provider_prefix":"owned/dev/assets-rev/",
        "selection":{"release_id":null,"generation":0,"operation_id":null,"public_root":null},"publications":[],"releases":[]})
}
fn authenticated_daemon_origin() -> &'static str {
    static ORIGIN: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = [0; 4096];
                let size = stream.read(&mut request).unwrap();
                assert!(size > 0);
                stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        origin
    });
    &ORIGIN
}

fn prepared(root: &Path) -> AttachedRun {
    let mut args = args(root);
    prepare_outputs(&mut args).unwrap();
    let mut descriptor = fixture(&args);
    descriptor["daemon_origin"] = json!(authenticated_daemon_origin());
    write_private(&args.descriptor, &descriptor.to_string());
    write_private(&root.join("token"), "private-token\n");
    let releases = listing(&descriptor, &inspection(&descriptor)["selection"]);
    script(&args.client, &format!("test \"$1\" = releases\ntest -n \"$TAKEOFF_API_TOKEN\"\nprintf '%s\\n' '{releases}'"));
    let overmind = root.join("overmind");
    write_private(
        &root.join("inspection.json"),
        &inspection(&descriptor).to_string(),
    );
    // Use a path relative to the command's recorded checkout, not PATH mutation in concurrent tests.
    script(
        &overmind,
        "test \"${TAKEOFF_API_TOKEN-unset}\" = unset\ntest \"$1\" = run\ncat inspection.json",
    );
    let mut run = AttachedRun::new(args).unwrap();
    run.overmind = overmind;
    run
}

#[test]
fn private_inputs_reject_public_special_modes_symlinks_and_ancestors() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("descriptor");
    fs::write(&path, "{}").unwrap();
    for mode in [0o644, 0o400, 0o1600, 0o4600] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(private_text(&path).is_err(), "{mode:o}");
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(private_text(&path).unwrap(), "{}");
    let link = temporary.path().join("link");
    symlink(&path, &link).unwrap();
    assert!(private_text(&link).is_err());
    let parent_link = temporary.path().join("linked-parent");
    symlink(temporary.path(), &parent_link).unwrap();
    assert!(private_text(&parent_link.join("descriptor")).is_err());
    assert!(private_text(temporary.path()).is_err());
}
#[test]
fn diagnostics_redact_tokens_credentials_and_unsigned_capability_paths() {
    let input = "Bearer private-token https://storage.invalid/capability?X-Amz-Signature=secret token=secret AUTHORIZATION: hidden secret=hidden x-amz-security-token=hidden";
    let result = scrub(input, "private-token");
    for secret in [
        "private-token",
        "https://",
        "capability",
        "Signature",
        "secret ",
        "hidden",
    ] {
        assert!(!result.contains(secret), "{result}");
    }
    assert!(result.contains("[URL REDACTED]"));
    assert!(result.contains("[REDACTED]"));
    assert_eq!(scrub("café 100% ordinary", ""), "café 100% ordinary");
    for input in [
        "Authorization: Bearer provider-capability",
        "authorization=Basic provider-capability",
        "token=\"provider capability\"",
        "secret='provider capability'",
    ] {
        let redacted = scrub(input, "");
        assert!(!redacted.contains("provider"), "{redacted}");
        assert!(!redacted.contains("capability"), "{redacted}");
    }
}
#[test]
fn historical_content_modes_manifests_and_presence_are_immutable() {
    let before = json!({"publications":[],"releases":[{"release_id":8,"snapshot":{"public/a":{"mode":292,"sha256":"old"}},"manifest":{"files":[]}}]});
    assert_history(&before, &before).unwrap();
    for pointer in [
        "/releases/0/snapshot/public~1a/mode",
        "/releases/0/snapshot/public~1a/sha256",
        "/releases/0/manifest",
    ] {
        let mut after = before.clone();
        *after.pointer_mut(pointer).unwrap() = json!("changed");
        assert!(assert_history(&before, &after).is_err());
    }
    assert!(assert_history(&before, &json!({"publications":[],"releases":[]})).is_err());
}
#[test]
fn committed_publications_require_exact_generation_and_unique_new_operation() {
    let (descriptor, expected, before, after) = observation();
    assert_publication(&descriptor, &expected, &before, &after).unwrap();
    for pointer in [
        "/selection/generation",
        "/selection/operation_id",
        "/selection/public_root",
        "/publications/0/expected_generation",
        "/publications/0/prior_release_id",
        "/publications/0/release_id",
        "/publications/0/result",
        "/publications/0/state",
        "/publications/0/manifest_id",
        "/publications/0/manifest/upload_id",
    ] {
        let mut changed = after.clone();
        *changed.pointer_mut(pointer).unwrap() = json!("foreign");
        assert!(
            assert_publication(&descriptor, &expected, &before, &changed).is_err(),
            "{pointer}"
        );
    }
    let mut changed = after.clone();
    let mut competing = changed["publications"][0].clone();
    competing["operation_id"] = json!("other");
    changed["publications"]
        .as_array_mut()
        .unwrap()
        .push(competing);
    assert!(assert_publication(&descriptor, &expected, &before, &changed).is_err());
}

#[test]
fn retained_builds_correlate_original_upload_manifest_and_publication() {
    let (descriptor, expected, before, after) = observation();
    let publication = assert_publication(&descriptor, &expected, &before, &after).unwrap();
    assert_eq!(
        publication["upload_id"],
        publication["manifest"]["upload_id"]
    );
    assert_eq!(after["releases"][0]["upload_id"], publication["upload_id"]);
    assert!(after["releases"][0].get("deploy_id").is_none());
    for field in ["upload_id", "operation_id", "build_manifest", "root"] {
        let mut changed = after.clone();
        changed["releases"][0][field] = json!("foreign");
        assert!(assert_publication(&descriptor, &expected, &before, &changed).is_err());
    }
}

#[test]
fn exact_manifests_and_completed_builds_exclude_unobserved_transfer_plans() {
    let (descriptor, expected, before, after) = observation();
    for pointer in [
        "/publications/0/manifest/files",
        "/publications/0/manifest/private_files",
        "/publications/0/manifest/assets",
    ] {
        let mut changed = after.clone();
        *changed.pointer_mut(pointer).unwrap() = json!([]);
        if pointer.ends_with("private_files") {
            *changed.pointer_mut(pointer).unwrap() = json!([{"path":"secret"}]);
        }
        let changed_manifest = changed["publications"][0]["manifest"].clone();
        changed["publications"][0]["manifest_id"] =
            json!(digest(&serde_json::to_vec(&changed_manifest).unwrap()));
        changed["releases"][0]["manifest"] = changed_manifest.clone();
        changed["releases"][0]["build_manifest"] = changed_manifest;
        assert!(assert_publication(&descriptor, &expected, &before, &changed).is_err());
    }
    let mut changed = after.clone();
    changed["releases"][0]["snapshot"]["token"] = json!({"sha256":"private"});
    assert!(assert_publication(&descriptor, &expected, &before, &changed).is_err());
    let files = after["publications"][0]["manifest"]["files"]
        .as_array()
        .unwrap();
    let mut duplicate = files.clone();
    duplicate.push(files[0].clone());
    assert!(files_by_path(&duplicate).is_err());
    let mut wrong_namespace = descriptor.clone();
    wrong_namespace["provider"]["prefix"] = json!("foreign/dev/assets-rev/");
    assert!(assert_publication(&wrong_namespace, &expected, &before, &after).is_err());
}

#[test]
fn dry_run_deltas_and_real_cli_summary_require_version_and_correlated_ids() {
    let a = expected("A");
    let b = expected("B");
    let mut comparison = delta(&a, &b);
    comparison["version"] = json!(1);
    comparison["missing_bytes"] = json!(0);
    assert_dry(&comparison, &a, &b).unwrap();
    comparison["extra"] = json!(false);
    assert!(assert_dry(&comparison, &a, &b).is_err());
    comparison.as_object_mut().unwrap().remove("extra");
    comparison["changed"] = json!([]);
    assert!(assert_dry(&comparison, &a, &b).is_err());
    let stdout = "published 19 site files (18 blobs uploaded), 4 cdn assets (2 multipart chunks); upload_id: 00000000-0000-4000-8000-000000000001; operation_id: 00000000-0000-4000-8000-000000000002\n";
    let completed = completion(stdout).unwrap();
    assert_eq!(completed.counts, [19, 18, 4, 2]);
    assert_eq!(completed.upload_id, "00000000-0000-4000-8000-000000000001");
    for bad in [
        stdout.replace("published", "staged"),
        stdout.replace("upload_id:", "deploy_id:"),
        stdout.replace("000000000002", "000000000001"),
        stdout.replace("4000", "3000"),
        format!("{stdout} extra"),
        "published 19 site files (18 blobs uploaded), 4 cdn assets (2 multipart chunks)".into(),
    ] {
        assert!(completion(&bad).is_err());
    }
}
#[test]
fn explicit_attachment_rejects_foreign_checkout_origin_environment_and_inspector() {
    let temporary = tempfile::tempdir().unwrap();
    let args = args(temporary.path());
    script(&args.client, "exit 0");
    let descriptor = fixture(&args);
    validate_descriptor(&args, &descriptor).unwrap();
    for pointer in [
        "/identity/dash_root",
        "/identity/dash_origin",
        "/dash_origin",
        "/daemon_origin",
        "/storage_environment",
        "/branch",
        "/provider/prefix",
        "/provider/cdn_origin",
        "/inspector/argv/0",
    ] {
        let mut wrong = descriptor.clone();
        *wrong.pointer_mut(pointer).unwrap() = json!("foreign");
        assert!(validate_descriptor(&args, &wrong).is_err(), "{pointer}");
    }
    for origin in [
        "http://dash.invalid",
        "https://dash.invalid/",
        "https://dash.invalid/v0",
        "https://user@dash.invalid",
        "https://dash.invalid?secret=x",
        "https://dash.invalid#x",
    ] {
        assert!(validate_origin(origin).is_err(), "{origin}");
    }
    validate_origin("http://127.0.0.1:9417").unwrap();
    validate_origin("http://[::1]:9417").unwrap();
    let mut wrong_ca = descriptor.clone();
    wrong_ca["ca_file"] = json!(temporary.path().join("missing.pem"));
    assert!(validate_descriptor(&args, &wrong_ca).is_err());
    for mode in [0o600, 0o644] {
        fs::set_permissions(&args.client, fs::Permissions::from_mode(mode)).unwrap();
        assert!(validate_descriptor(&args, &descriptor).is_err());
    }
}
#[test]
fn inspector_checks_schema_identity_generation_and_selection_runtime_observations() {
    let temporary = tempfile::tempdir().unwrap();
    let descriptor = fixture(&args(temporary.path()));
    let observed = inspection(&descriptor);
    validate_inspection(&descriptor, &observed, Some(0)).unwrap();
    for pointer in [
        "/schema",
        "/schema_version",
        "/protocol_version",
        "/default_branch",
        "/branch",
        "/read_only",
        "/identity/database/name",
        "/site_id",
        "/branch_id",
        "/storage_environment",
        "/provider_prefix",
    ] {
        let mut wrong = observed.clone();
        *wrong.pointer_mut(pointer).unwrap() = json!("foreign");
        assert!(
            validate_inspection(&descriptor, &wrong, None).is_err(),
            "{pointer}"
        );
    }
    assert!(validate_inspection(&descriptor, &observed, Some(1)).is_err());
    let mut wrong = observed.clone();
    wrong["selection"]["release_id"] = json!(19);
    assert!(validate_inspection(&descriptor, &wrong, None).is_err());
    let mut wrong = observed.clone();
    wrong["selection"]
        .as_object_mut()
        .unwrap()
        .remove("public_root");
    assert!(validate_inspection(&descriptor, &wrong, None).is_err());
    assert!(assert_listing(&json!({"release_id":null,"generation":1}), &observed).is_err());
}
#[test]
fn preflight_runs_real_read_only_authority_checks_without_source_or_publication() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.execute().unwrap();
    assert_eq!(run.evidence["status"], "preflight-passed");
    assert_eq!(run.evidence["publication_attempted"], false);
    assert_eq!(run.evidence["commands"].as_array().unwrap().len(), 2);
    assert!(run.evidence.get("inventories").is_none());
    assert!(!run.args.run_dir.join("source").exists());
    assert_eq!(
        run.evidence["external_evidence"]["provider_readiness"]["verified"],
        false
    );
    assert!(run.evidence["limitations"]
        .as_str()
        .unwrap()
        .contains("not verified"));
    let saved = fs::read_to_string(&run.args.evidence).unwrap();
    assert!(!saved.contains("private-token"));
    assert_eq!(
        fs::metadata(&run.args.evidence).unwrap().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&run.args.run_dir).unwrap().mode() & 0o777,
        0o700
    );
}
#[test]
fn missing_or_incompatible_external_inspector_cannot_pass_preflight() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.overmind = temporary.path().join("missing-overmind");
    assert!(run.execute().is_err());
    assert_ne!(run.evidence["status"], "preflight-passed");
    assert_eq!(run.evidence["publication_attempted"], false);
    assert_eq!(run.evidence["commands"].as_array().unwrap().len(), 1);
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    write_private(&temporary.path().join("inspection.json"), "{}");
    assert!(run.execute().is_err());
    assert_eq!(run.evidence["commands"].as_array().unwrap().len(), 1);
    assert!(!run.args.run_dir.join("source").exists());
}
#[test]
fn durable_rollback_identity_precedes_mutation_and_failed_mutation_is_not_retried() {
    for fails in [false, true] {
        let temporary = tempfile::tempdir().unwrap();
        let mut run = prepared(temporary.path());
        run.descriptor = fixture(&run.args);
        run.token = "private-token".into();
        let body = format!("test \"$1\" = rollback\ntest \"$2\" = --release\ntest \"$3\" = 19\ntest \"$4\" = --expected-generation\ntest \"$5\" = 15\ntest \"$6\" = --operation-id\ncase \"$(cat ../evidence.json)\" in *\"$7\"*) ;; *) exit 8 ;; esac\nprintf 'called\\n' >> ../calls\nprintf '{{\"version\":1,\"operation_id\":\"%s\",\"branch\":\"release\",\"release_id\":19,\"expected_generation\":15,\"generation\":16,\"state\":\"committed\",\"original_evidence\":null}}\\n' \"$7\"\nexit {}",if fails {1} else {0});
        script(&run.args.client, &body);
        let outcome = run.rollback(19, 15);
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(&run.args.evidence).unwrap()).unwrap();
        let operation = text(&saved["rollback_intent"], "operation_id").unwrap();
        assert!(uuid::Uuid::parse_str(operation).is_ok());
        assert_eq!(saved["rollback_intent"]["release_id"], 19);
        assert_eq!(saved["rollback_intent"]["expected_generation"], 15);
        assert_eq!(
            fs::read_to_string(temporary.path().join("calls")).unwrap(),
            "called\n"
        );
        assert_eq!(saved["commands"].as_array().unwrap().len(), 1);
        assert_eq!(outcome.is_err(), fails);
        if let Ok((intent, response)) = outcome {
            assert_eq!(intent["operation_id"], response["operation_id"]);
        }
    }
}
#[test]
fn ambiguous_timeouts_preserve_intent_and_never_repeat_the_mutation() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.descriptor = fixture(&run.args);
    run.token = "private-token".into();
    script(
        &run.args.client,
        "printf 'called\\n' >> ../calls\nexec sleep 5",
    );
    run.command_timeout = Duration::from_millis(40);
    let error = run.rollback(19, 15).unwrap_err().to_string();
    assert!(error.contains("ambiguous"));
    assert_eq!(run.evidence["commands"][0]["timeout"], true);
    assert!(run.evidence["rollback_intent"]["operation_id"].is_string());
    assert_eq!(
        fs::read_to_string(temporary.path().join("calls")).unwrap(),
        "called\n"
    );
}
#[test]
fn failure_observation_only_inspects_and_never_retries_or_fakes_provider_evidence() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.descriptor = fixture(&run.args);
    run.inspector = Some(inspector_argv(&run.args, &run.descriptor).unwrap());
    run.pending_before = Some(inspection(&run.descriptor));
    let mut observed = inspection(&run.descriptor);
    observed["publications"] = json!([observation().3["publications"][0]]);
    write_private(
        &temporary.path().join("inspection.json"),
        &observed.to_string(),
    );
    run.evidence["error"] = json!({"message":"original failure"});
    run.failure_diagnostics().unwrap();
    assert_eq!(run.evidence["commands"].as_array().unwrap().len(), 1);
    assert_eq!(run.evidence["failure_observation"]["operation_id"], "00000000-0000-4000-8000-000000000002");
    assert_eq!(
        run.evidence["failure_observation"]["provider_diagnostics"]["verified"],
        false
    );
    assert_eq!(run.evidence["error"]["message"], "original failure");
    assert!(run.evidence.get("failure_provider_observations").is_none());
    assert_eq!(run.evidence["commands"][0]["argv"][1], "run");
    assert!(!run.evidence["commands"][0]["argv"]
        .to_string()
        .contains("push"));
}
#[test]
fn evidence_is_atomic_private_redacted_and_separate_from_public_source() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.descriptor = fixture(&run.args);
    run.token = "private-token".into();
    run.evidence["diagnostics"] = json!({"message":"private-token https://storage.invalid/capability?signature=secret","authorization":"Bearer hidden","token":"hidden"});
    run.save().unwrap();
    let saved = fs::read_to_string(&run.args.evidence).unwrap();
    for secret in ["private-token", "capability", "signature=secret", "hidden"] {
        assert!(!saved.contains(secret));
    }
    assert_eq!(
        serde_json::from_str::<Value>(&saved).unwrap()["schema"],
        "takeoff.attached-dev-evidence"
    );
    fs::set_permissions(&run.args.evidence, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(run.save().is_err());
    assert_eq!(fs::read_to_string(&run.args.evidence).unwrap(), saved);
    assert!(!fs::read_dir(temporary.path()).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".takeoff-evidence-")));
    for mode in ["existing", "source", "symlink", "relative"] {
        let temp = tempfile::tempdir().unwrap();
        let mut args = args(temp.path());
        match mode {
            "existing" => {
                fs::create_dir(&args.run_dir).unwrap();
            }
            "source" => {
                args.evidence = args.run_dir.join("source/evidence.json");
            }
            "symlink" => {
                symlink(temp.path(), temp.path().join("link")).unwrap();
                args.run_dir = temp.path().join("link/fresh");
            }
            "relative" => {
                args.run_dir = PathBuf::from("relative");
            }
            _ => unreachable!(),
        }
        assert!(prepare_outputs(&mut args).is_err(), "{mode}");
    }
}
#[test]
fn command_environment_uses_verified_ca_no_proxy_and_scoped_authentication() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.token = "private-token".into();
    let check = temporary.path().join("environment");
    script(
        &check,
        r#"test "${HTTP_PROXY-unset}" = unset
test "${https_proxy-unset}" = unset
test "$REQUESTS_CA_BUNDLE" = /etc/ssl/certs/ca-certificates.crt
test "$SSL_CERT_FILE" = "$REQUESTS_CA_BUNDLE"
test "$AWS_CA_BUNDLE" = "$REQUESTS_CA_BUNDLE"
test "${DASH_API_TOKEN-unset}" = unset
printf '%s' "${TAKEOFF_API_TOKEN-unset}""#,
    );
    let argv = vec![check.display().to_string()];
    assert_eq!(
        run.command(&argv, temporary.path(), false).unwrap(),
        "unset"
    );
    assert_eq!(
        run.command(&argv, temporary.path(), true).unwrap(),
        "private-token"
    );
    assert!(!fs::read_to_string(&run.args.evidence)
        .unwrap()
        .contains("private-token"));
}

#[test]
fn cli_upload_and_dash_inspection_use_distinct_owned_origins() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.descriptor = fixture(&run.args);
    run.token = "private-token".into();
    script(&run.args.client, "printf '%s\\n' \"$@\"");
    let push = run
        .cli("push", &["source".into(), "--dry-run".into()])
        .unwrap();
    assert!(push.contains("http://127.0.0.1:9417"));
    assert!(!push.contains("https://dash.invalid"));
    let releases = run.cli("releases", &[]).unwrap();
    assert!(releases.contains("https://dash.invalid"));
    assert!(!releases.contains("http://127.0.0.1:9417"));
}

#[test]
fn custom_ca_is_scoped_to_child_environment_without_host_trust_mutation() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.descriptor = fixture(&run.args);
    let ca = temporary.path().join("owned-ca.pem");
    run.descriptor["ca_file"] = json!(ca);
    let check = temporary.path().join("ca-environment");
    script(&check, "test \"$SSL_CERT_FILE\" = \"$REQUESTS_CA_BUNDLE\"\ntest \"$AWS_CA_BUNDLE\" = \"$REQUESTS_CA_BUNDLE\"\nprintf '%s' \"$SSL_CERT_FILE\"");
    assert_eq!(
        run.command(&[check.display().to_string()], temporary.path(), false)
            .unwrap(),
        ca.display().to_string(),
    );
    assert!(!ca.exists());
}

#[test]
fn preflight_rejects_an_unauthenticated_daemon_before_publication() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut descriptor = fixture(&run.args);
    descriptor["daemon_origin"] = json!(format!("http://{}", listener.local_addr().unwrap()));
    write_private(&run.args.descriptor, &descriptor.to_string());
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        let size = stream.read(&mut request).unwrap();
        let request = String::from_utf8_lossy(&request[..size]).to_ascii_lowercase();
        assert!(request.starts_with("get /v1/websites/owned/uploads/"));
        assert!(!request.contains("authorization:"));
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    assert!(run
        .execute()
        .unwrap_err()
        .to_string()
        .contains("missing-token 401"));
    worker.join().unwrap();
    assert_eq!(run.evidence["daemon_missing_token_status"], 200);
    assert_eq!(run.evidence["commands"].as_array().unwrap().len(), 1);
    assert_eq!(run.evidence["publication_attempted"], false);
}

#[test]
fn ordinary_test_config_accepts_only_owned_database_and_loopback_endpoints() {
    let temporary = tempfile::tempdir().unwrap();
    let mut args = args(temporary.path());
    args.dash_origin = "https://127.0.0.1:9443".into();
    script(&args.client, "exit 0");
    let mut descriptor = fixture(&args);
    descriptor["identity"]["config_class"] = json!("app.config.TestConfig");
    descriptor["identity"]["storage_environment"] = json!("test");
    descriptor["identity"]["database"]["name"] = json!("dashdb_test_takeoff_boundary_owned");
    descriptor["storage_environment"] = json!("test");
    descriptor["site_origin"] = json!("https://127.0.0.1:9444");
    descriptor["provider"]["prefix"] = json!("owned/test/assets-rev/");
    descriptor["provider"]["cdn_origin"] = json!("https://127.0.0.1:9445");
    descriptor["inspector"]["argv"] = json!(inspector_argv(&args, &descriptor).unwrap());
    bind_ownership(&args, &descriptor);
    validate_descriptor(&args, &descriptor).unwrap();
    for pointer in [
        "/identity/config_class",
        "/identity/database/name",
        "/storage_environment",
        "/provider/prefix",
    ] {
        let mut invalid = descriptor.clone();
        *invalid.pointer_mut(pointer).unwrap() = json!("foreign");
        assert!(validate_descriptor(&args, &invalid).is_err(), "{pointer}");
    }
    for pointer in ["/site_origin", "/daemon_origin", "/provider/cdn_origin"] {
        let mut invalid = descriptor.clone();
        *invalid.pointer_mut(pointer).unwrap() = json!("https://remote.invalid");
        assert!(validate_descriptor(&args, &invalid).is_err(), "{pointer}");
    }
}

#[test]
fn test_config_preflight_launches_original_inspector_without_overmind_or_dotenv() {
    let temporary = tempfile::tempdir().unwrap();
    let mut run = prepared(temporary.path());
    run.args.dash_origin = "https://127.0.0.1:9443".into();
    let mut descriptor = fixture(&run.args);
    descriptor["identity"]["config_class"] = json!("app.config.TestConfig");
    descriptor["identity"]["storage_environment"] = json!("test");
    descriptor["identity"]["database"]["name"] = json!("dashdb_test_takeoff_boundary_owned");
    descriptor["storage_environment"] = json!("test");
    descriptor["daemon_origin"] = json!(authenticated_daemon_origin());
    descriptor["site_origin"] = json!("https://127.0.0.1:9444");
    descriptor["provider"]["prefix"] = json!("owned/test/assets-rev/");
    descriptor["provider"]["cdn_origin"] = json!("https://127.0.0.1:9445");
    let original_argv = inspector_argv(&run.args, &descriptor).unwrap();
    descriptor["inspector"]["argv"] = json!(original_argv);
    bind_ownership(&run.args, &descriptor);
    write_private(&run.args.descriptor, &descriptor.to_string());
    let mut observed = inspection(&descriptor);
    observed["storage_environment"] = descriptor["storage_environment"].clone();
    observed["provider_prefix"] = descriptor["provider"]["prefix"].clone();
    write_private(
        &temporary.path().join("inspection.json"),
        &observed.to_string(),
    );
    fs::create_dir_all(temporary.path().join(".venv/bin")).unwrap();
    script(
        &temporary.path().join(".venv/bin/python"),
        "test \"$1\" = \"$PWD/scripts/setup_takeoff_e2e.py\"\ntest \"$2\" = inspect\ntest \"$5\" = --database\ntest \"$6\" = dashdb_test_takeoff_boundary_owned\ntest \"${TAKEOFF_API_TOKEN-unset}\" = unset\ncat inspection.json",
    );
    script(&run.overmind, "touch overmind-called\nexit 9");
    run.execute().unwrap();
    assert_eq!(run.evidence["status"], "preflight-passed");
    assert_eq!(run.evidence["commands"][0]["argv"], json!(original_argv));
    assert!(!temporary.path().join("overmind-called").exists());
    assert_eq!(run.evidence["publication_attempted"], false);
}

#[test]
fn incompatible_or_foreign_attachment_fails_before_commands_or_provider_work() {
    for (field, value) in [
        ("schema_version", json!(2)), ("protocol_version", json!(2)),
        ("protocol_version", json!(3)), ("branch", json!("preview")),
        ("default_branch", json!("foreign")), ("branch_id", json!(99)),
        ("site_id", json!(99)), ("owner_id", json!(99)),
        ("ownership_id", json!("foreign")), ("target", json!("live")),
    ] {
        let temporary = tempfile::tempdir().unwrap();
        let mut run = prepared(temporary.path());
        let mut descriptor: Value = serde_json::from_str(&private_text(&run.args.descriptor).unwrap()).unwrap();
        descriptor[field] = value;
        write_private(&run.args.descriptor, &descriptor.to_string());
        assert!(run.execute().is_err(), "{field}");
        assert!(run.evidence["commands"].as_array().unwrap().is_empty(), "{field}");
        assert!(run.evidence.get("daemon_missing_token_status").is_none(), "{field}");
        assert_eq!(run.evidence["publication_attempted"], false);
        assert!(!run.args.run_dir.join("source").exists());
    }
    for field in ["default_branch", "branch", "protocol_version", "branch_id"] {
        let temporary = tempfile::tempdir().unwrap();
        let mut run = prepared(temporary.path());
        let mut descriptor: Value = serde_json::from_str(&private_text(&run.args.descriptor).unwrap()).unwrap();
        descriptor.as_object_mut().unwrap().remove(field);
        write_private(&run.args.descriptor, &descriptor.to_string());
        assert!(run.execute().is_err(), "{field}");
        assert!(run.evidence["commands"].as_array().unwrap().is_empty());
    }
    for (field, value) in [
        ("schema_version", json!(2)), ("protocol_version", json!(2)),
        ("branch", json!("preview")), ("default_branch", json!("foreign")),
        ("branch_id", json!(99)), ("target", json!("live")),
    ] {
        let temporary = tempfile::tempdir().unwrap();
        let mut run = prepared(temporary.path());
        let path = temporary.path().join("ownership.json");
        let mut record: Value = serde_json::from_str(&private_text(&path).unwrap()).unwrap();
        record[field] = value;
        write_private(&path, &record.to_string());
        assert!(run.execute().is_err(), "{field}");
        assert!(run.evidence["commands"].as_array().unwrap().is_empty());
        assert!(run.evidence.get("daemon_missing_token_status").is_none());
    }
}

#[test]
fn non_main_default_and_preview_use_exact_owned_branch_for_every_cli_operation() {
    for branch in ["release", "preview"] {
        let temporary = tempfile::tempdir().unwrap();
        let mut run = prepared(temporary.path());
        run.descriptor = fixture(&run.args);
        run.descriptor["branch"] = json!(branch);
        bind_ownership(&run.args, &run.descriptor);
        script(&run.args.client, "printf '%s\\n' \"$@\"");
        validate_descriptor(&run.args, &run.descriptor).unwrap();
        let observed = inspection(&run.descriptor);
        validate_inspection(&run.descriptor, &observed, None).unwrap();
        for verb in ["push", "releases", "rollback"] {
            let argv = run.cli(verb, &[]).unwrap();
            assert!(argv.ends_with(&format!("--branch\n{branch}\n")), "{argv}");
            assert!(!argv.contains("\nmain\n"));
        }
        for field in ["branch", "default_branch"] {
            let mut foreign = observed.clone();
            foreign[field] = json!("foreign");
            assert!(validate_inspection(&run.descriptor, &foreign, None).is_err());
        }
    }
}

#[test]
fn listing_and_rollback_require_complete_exact_returned_identity() {
    let temporary = tempfile::tempdir().unwrap();
    let descriptor = fixture(&args(temporary.path()));
    let observed = inspection(&descriptor);
    let valid = listing(&descriptor, &observed["selection"]);
    assert_listing(&valid, &observed).unwrap();
    for field in ["site", "branch", "version", "generation", "inspection"] {
        let mut wrong = valid.clone();
        wrong[field] = json!("foreign");
        assert!(assert_listing(&wrong, &observed).is_err(), "{field}");
    }
    let mut mixed = valid.clone();
    mixed["target"] = json!("live");
    assert!(assert_listing(&mixed, &observed).is_err());
    let mut missing = valid.clone();
    missing["releases"] = json!([{"release_id":9,"created_at":"2026-11-18T00:00:00Z","selected":null,"available":true}]);
    assert!(assert_listing(&missing, &observed).is_err());
    missing["releases"][0]["original_evidence"] = Value::Null;
    assert_listing(&missing, &observed).unwrap();
    let operation = "00000000-0000-4000-8000-000000000002";
    let valid = json!({"version":1,"operation_id":operation,"branch":"release","release_id":9,
        "expected_generation":4,"generation":5,"state":"committed","original_evidence":null});
    super::super::publication::check_rollback_outcome(&valid, "release", operation, 9, 4).unwrap();
    for field in ["version", "operation_id", "branch", "release_id", "expected_generation",
        "generation", "state", "original_evidence"] {
        let mut wrong = valid.clone();
        wrong[field] = json!("foreign");
        assert!(super::super::publication::check_rollback_outcome(&wrong, "release", operation, 9, 4).is_err(), "{field}");
        wrong = valid.clone();
        wrong.as_object_mut().unwrap().remove(field);
        assert!(super::super::publication::check_rollback_outcome(&wrong, "release", operation, 9, 4).is_err(), "{field}");
    }
}

#[test]
fn current_publication_requires_nullable_evidence_and_safe_exact_error() {
    let (descriptor, expected, before, after) = observation();
    for field in ["original_evidence", "error", "attempt"] {
        let mut wrong = after.clone();
        wrong["publications"][0].as_object_mut().unwrap().remove(field);
        assert!(assert_publication(&descriptor, &expected, &before, &wrong).is_err(), "{field}");
    }
    let mut wrong = after.clone();
    wrong["releases"][0].as_object_mut().unwrap().remove("original_evidence");
    assert!(assert_publication(&descriptor, &expected, &before, &wrong).is_err());
    let mut failed = after["publications"][0].clone();
    failed["state"] = json!("rejected");
    failed["result"] = json!("failed");
    failed["generation"] = Value::Null;
    failed["error"] = json!({"code":"branch_unavailable","stage":"authorization",
        "message":"Branch unavailable","details":{"reason":"disabled_branch"}});
    validate_observed_publication(&descriptor, &failed).unwrap();
    failed["error"]["target"] = json!("live");
    assert!(validate_observed_publication(&descriptor, &failed).is_err());
}

#[test]
fn historical_inspection_preserves_original_manifest_and_evidence_without_rehashing() {
    let temporary = tempfile::tempdir().unwrap();
    let mut descriptor = fixture(&args(temporary.path()));
    descriptor["branch"] = json!("main");
    descriptor["default_branch"] = json!("main");
    let deploy = "00000000-0000-4000-8000-000000000001";
    let operation = "00000000-0000-4000-8000-000000000002";
    let manifest = json!({"version":1,"site":"owned","target":"live","deploy_id":deploy,
        "files":[],"private_files":[],"assets":[]});
    let evidence = json!({"protocol":"completed_build","version":1,"destination":"live",
        "manifest_id":"a".repeat(64),"request_fingerprint":null,"release_json_sha256":null});
    let mut observed = inspection(&descriptor);
    observed["publications"] = json!([{"operation_id":operation,"upload_id":deploy,
        "manifest_id":"a".repeat(64),"expected_generation":0,"state":"committed","result":"succeeded",
        "release_id":9,"generation":1,"attempt":1,"manifest":manifest,"error":null,
        "original_evidence":evidence}]);
    observed["releases"] = json!([{"release_id":9,"upload_id":deploy,"manifest":manifest,
        "original_evidence":evidence}]);
    let original = observed.clone();
    validate_inspection(&descriptor, &observed, None).unwrap();
    assert_eq!(observed, original);
    for table in ["publications", "releases"] {
        let mut wrong = observed.clone();
        wrong[table][0].as_object_mut().unwrap().remove("original_evidence");
        assert!(validate_inspection(&descriptor, &wrong, None).is_err());
    }
}

#[test]
fn duplicate_attachment_identity_keys_fail_before_commands_or_provider_work() {
    for filename in ["fixture.json", "ownership.json"] {
        for field in ["branch", "default_branch", "schema_version", "protocol_version"] {
            let temporary = tempfile::tempdir().unwrap();
            let mut run = prepared(temporary.path());
            let path = temporary.path().join(filename);
            let original = private_text(&path).unwrap();
            let value: Value = serde_json::from_str(&original).unwrap();
            // Identical values must fail too: last-value-wins parsing would
            // otherwise conceal the duplicate while preserving every binding.
            let duplicate = format!("{},\"{field}\":{}}}",
                original.trim_end().strip_suffix('}').unwrap(), value[field]);
            write_private(&path, &duplicate);
            assert!(run.execute().is_err(), "{filename}: {field}");
            assert!(run.evidence["commands"].as_array().unwrap().is_empty());
            assert!(run.evidence.get("daemon_missing_token_status").is_none());
            assert_eq!(run.evidence["publication_attempted"], false);
            assert!(!run.args.run_dir.join("source").exists());
        }
    }
}

#[test]
fn reserved_localhost_origins_resolve_locally_without_host_rewriting() {
    for origin in ["http://owned.localhost", "https://owned-preview.localhost", "https://localhost",
        "http://127.0.0.1:9417", "https://[::1]"] {
        validate_origin(origin).unwrap();
        assert!(loopback_origin(origin).unwrap(), "{origin}");
    }
    for origin in ["https://owned.localhost.invalid", "https://localhost.example.com",
        "https://owned.127.0.0.1.nip.io", "https://public.invalid", "https://192.0.2.1"] {
        assert!(!loopback_origin(origin).unwrap(), "{origin}");
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("http://owned-preview.localhost:{port}");
    let expected_host = format!("host: owned-preview.localhost:{port}\r\n");
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut bytes = [0; 4096];
        let size = stream.read(&mut bytes).unwrap();
        let request = String::from_utf8_lossy(&bytes[..size]).to_ascii_lowercase();
        assert!(request.starts_with("get / http/1.1"));
        assert!(request.contains(&expected_host), "{request}");
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
    });
    let descriptor = json!({"dash_origin":origin,"daemon_origin":origin,"site_origin":origin,
        "provider":{"cdn_origin":origin}});
    let client = resolve_local_origins(Client::builder().no_proxy()
        .timeout(Duration::from_secs(5)), &descriptor).unwrap().build().unwrap();
    assert_eq!(client.get(&origin).send().unwrap().text().unwrap(), "ok");
    worker.join().unwrap();
}

#[test]
fn preview_storage_namespace_is_independent_of_default_and_config_environment() {
    for (config, environment) in [("app.config.DevConfig", "dev"), ("app.config.TestConfig", "test")] {
        let temporary = tempfile::tempdir().unwrap();
        let mut args = args(temporary.path());
        args.dash_origin = "https://127.0.0.1:9443".into();
        script(&args.client, "exit 0");
        let mut descriptor = fixture(&args);
        descriptor["identity"]["config_class"] = json!(config);
        descriptor["identity"]["storage_environment"] = json!(environment);
        descriptor["identity"]["database"]["name"] = json!("dashdb_test_takeoff_boundary_owned");
        descriptor["branch"] = json!("preview");
        descriptor["default_branch"] = json!("production");
        descriptor["storage_environment"] = json!("independent-store");
        descriptor["site_origin"] = json!("https://owned-preview.localhost");
        descriptor["provider"]["cdn_origin"] = json!("https://cdn.localhost");
        descriptor["provider"]["prefix"] = json!("owned/independent-store/assets-rev/");
        descriptor["inspector"]["argv"] = json!(inspector_argv(&args, &descriptor).unwrap());
        bind_ownership(&args, &descriptor);
        validate_descriptor(&args, &descriptor).unwrap();
        let mut observed = inspection(&descriptor);
        observed["storage_environment"] = descriptor["storage_environment"].clone();
        observed["provider_prefix"] = descriptor["provider"]["prefix"].clone();
        validate_inspection(&descriptor, &observed, None).unwrap();
        for namespace in ["", "../prod", "a/b", "has space", "Capital", &"a".repeat(65)] {
            let mut invalid = descriptor.clone();
            invalid["storage_environment"] = json!(namespace);
            invalid["provider"]["prefix"] = json!(format!("owned/{namespace}/assets-rev/"));
            bind_ownership(&args, &invalid);
            assert!(validate_descriptor(&args, &invalid).is_err(), "{namespace}");
        }
        bind_ownership(&args, &descriptor);
        let mut foreign = descriptor.clone();
        foreign["storage_environment"] = json!(environment);
        assert!(validate_descriptor(&args, &foreign).is_err());
        foreign = descriptor.clone();
        foreign["provider"]["prefix"] = json!(format!("owned/{environment}/assets-rev/"));
        assert!(validate_descriptor(&args, &foreign).is_err());
    }
}
