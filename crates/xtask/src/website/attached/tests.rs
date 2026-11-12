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
    let descriptor = json!({"site":"owned","provider":{"prefix":"owned/dev/assets-rev/","cdn_origin":"https://cdn.r2ware.dev"}});
    let assets: Vec<_> = expected.iter().filter(|(_,v)| v["route"] == "cdn").map(|(path,v)| {
        let key = format!("owned/dev/assets-rev/{}-{}",v["sha256"].as_str().unwrap(),Path::new(path).file_name().unwrap().to_str().unwrap());
        json!({"path":path,"size":v["size"],"sha256":v["sha256"],"url":format!("https://cdn.r2ware.dev/{key}"),"key":key})
    }).collect();
    let public = public_inventory(&expected, "site");
    let files: Vec<_> = public
        .iter()
        .map(|(p, v)| json!({"path":p,"size":v["size"],"sha256":v["sha256"]}))
        .collect();
    let urls: BTreeSet<_> = assets.iter().map(|a| a["url"].as_str().unwrap()).collect();
    let manifest = json!({"version":1,"site":"owned","target":"live","upload_id":"client-candidate","files":files,"assets":urls});
    let mut snapshot: BTreeMap<_, _> = public
        .iter()
        .map(|(p, v)| {
            (
                format!("public/{p}"),
                json!({"size":v["size"],"sha256":v["sha256"],"mode":292}),
            )
        })
        .collect();
    snapshot.insert(
        "release.json".into(),
        json!({"size":4,"sha256":"internal","mode":292}),
    );
    let deployment = json!({"deployment_id":"deployment","upload_id":"server-upload","state":"committed","expected_generation":14,
        "prior_release_id":5,"admitted_release_id":19,"inventory":{"manifest":manifest,"assets":assets,"cdn_blobs":assets},
        "outcome":{"state":"committed","release_id":19,"manifest":manifest},
        "planned_work":{"accounting":"planned_not_measured_wire_bytes","missing_site_blobs":[],"cdn_uploads":[],"site_bytes":0,"cdn_bytes":0}});
    let before =
        json!({"selection":{"generation":14,"release_id":5},"deployments":[],"releases":[]});
    let after = json!({"selection":{"generation":15,"release_id":19,"deployment_id":"deployment"},"deployments":[deployment],
        "releases":[{"release_id":19,"manifest":manifest,"upload_id":"server-upload","candidate_id":"client-candidate","deployment_id":"deployment","snapshot":snapshot}]});
    (descriptor, expected, before, after)
}
fn cold_work(expected: &Inventory, assets: &[Value]) -> Value {
    let unique: BTreeMap<_, _> = expected
        .values()
        .filter(|v| v["route"] == "site")
        .map(|v| (v["sha256"].as_str().unwrap(), v["size"].as_u64().unwrap()))
        .collect();
    let missing: Vec<_> = unique
        .iter()
        .map(|(sha, size)| json!({"sha256":sha,"size":size}))
        .collect();
    let unique_cdn: BTreeMap<_, _> = assets
        .iter()
        .map(|a| (a["key"].as_str().unwrap(), a))
        .collect();
    let uploads: Vec<_> = unique_cdn.values().map(|a| {
        let multipart = a["size"].as_u64().unwrap() > LIMIT as u64;
        json!({"key":a["key"],"size":a["size"],"sha256":a["sha256"],"kind":if multipart {"Multipart"} else {"SinglePut"},
            "parts":if multipart {json!([{"part_number":1,"offset":0,"length":LIMIT},{"part_number":2,"offset":LIMIT,"length":1}])} else {json!([])}})
    }).collect();
    json!({"accounting":"planned_not_measured_wire_bytes","site_bytes":unique.values().sum::<u64>(),
        "cdn_bytes":uploads.iter().map(|u| u["size"].as_u64().unwrap()).sum::<u64>(),"missing_site_blobs":missing,"cdn_uploads":uploads})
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
    json!({"schema":"dash.takeoff-e2e.fixture","schema_version":1,
        "identity":{"dash_root":args.dash_root,"dash_origin":args.dash_origin,"instance":"owned","database":{"name":"dashdb_owned"}},
        "dash_origin":args.dash_origin,"site_origin":"https://owned.invalid","storage_environment":"dev","target":"live","site":"owned",
        "site_id":1,"owner_id":2,"target_id":3,"token_file":args.dash_root.join("token"),
        "provider":{"prefix":"owned/dev/assets-rev/","cdn_origin":"https://cdn.r2ware.dev","bucket":"r2ware-public-html"},
        "inspector":{"argv":[args.dash_root.join(".venv/bin/python"),args.dash_root.join("scripts/setup_takeoff_e2e.py"),"inspect","--instance","owned","--database","dashdb_owned","--descriptor",args.descriptor]}})
}
fn inspection(descriptor: &Value) -> Value {
    json!({"schema":"dash.takeoff-e2e.inspection","schema_version":1,"read_only":true,"identity":descriptor["identity"],
        "site":"owned","site_id":1,"target":"live","target_id":3,"storage_environment":"dev","provider_prefix":"owned/dev/assets-rev/",
        "selection":{"release_id":null,"generation":0,"deployment_id":null,"public_root":null},"deployments":[],"releases":[]})
}
fn prepared(root: &Path) -> AttachedRun {
    let mut args = args(root);
    prepare_outputs(&mut args).unwrap();
    let descriptor = fixture(&args);
    write_private(&args.descriptor, &descriptor.to_string());
    write_private(&root.join("token"), "private-token\n");
    script(&args.client,"test \"$1\" = releases\ntest -n \"$DASH_API_TOKEN\"\nprintf '%s\\n' '{\"release_id\":null,\"generation\":0,\"releases\":[]}'");
    let overmind = root.join("overmind");
    write_private(
        &root.join("inspection.json"),
        &inspection(&descriptor).to_string(),
    );
    // Use a path relative to the command's recorded checkout, not PATH mutation in concurrent tests.
    script(
        &overmind,
        "test \"${DASH_API_TOKEN-unset}\" = unset\ntest \"$1\" = run\ncat inspection.json",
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
    let before = json!({"releases":[{"release_id":8,"snapshot":{"public/a":{"mode":292,"sha256":"old"}},"manifest":{"files":[]}}]});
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
    assert!(assert_history(&before, &json!({"releases":[]})).is_err());
}
#[test]
fn warm_storage_is_valid_and_competing_generation_or_deployment_fails() {
    let (d, e, b, a) = observation();
    assert_eq!(
        assert_publication(&d, &e, &b, &a).unwrap()["planned_work"]["site_bytes"],
        0
    );
    let mut race = a.clone();
    race["selection"]["generation"] = json!(16);
    assert!(assert_publication(&d, &e, &b, &race)
        .unwrap_err()
        .to_string()
        .contains("generation race"));
    let mut race = a.clone();
    let mut competing = race["deployments"][0].clone();
    competing["deployment_id"] = json!("other");
    race["deployments"].as_array_mut().unwrap().push(competing);
    assert!(assert_publication(&d, &e, &b, &race)
        .unwrap_err()
        .to_string()
        .contains("single-writer race"));
    for pointer in [
        "/deployments/0/expected_generation",
        "/deployments/0/prior_release_id",
        "/deployments/0/admitted_release_id",
        "/selection/deployment_id",
    ] {
        let mut race = a.clone();
        *race.pointer_mut(pointer).unwrap() = json!("foreign");
        assert!(assert_publication(&d, &e, &b, &race).is_err(), "{pointer}");
    }
}
#[test]
fn client_candidate_and_server_upload_identities_are_separate() {
    let (d, e, b, a) = observation();
    let deployment = assert_publication(&d, &e, &b, &a).unwrap();
    assert_ne!(
        deployment["upload_id"],
        deployment["inventory"]["manifest"]["upload_id"]
    );
    for field in ["candidate_id", "upload_id", "deployment_id"] {
        let mut changed = a.clone();
        changed["releases"][0][field] = json!("foreign");
        assert!(assert_publication(&d, &e, &b, &changed)
            .unwrap_err()
            .to_string()
            .contains("client/server upload identity"));
    }
    let mut changed = a.clone();
    changed["deployments"][0]["inventory"]["manifest"]["upload_id"] = json!("");
    assert!(assert_publication(&d, &e, &b, &changed)
        .unwrap_err()
        .to_string()
        .contains("canonical manifest identity"));
}
#[test]
fn exact_manifests_namespaces_sealed_envelopes_and_canonical_urls_are_enforced() {
    let (d, e, b, a) = observation();
    let mut changed = a.clone();
    changed["deployments"][0]["inventory"]["manifest"]["files"]
        .as_array_mut()
        .unwrap()
        .pop();
    assert!(assert_publication(&d, &e, &b, &changed)
        .unwrap_err()
        .to_string()
        .contains("site manifest"));
    let mut changed = a.clone();
    changed["deployments"][0]["inventory"]["assets"][0]["key"] =
        json!("foreign/dev/assets-rev/object");
    assert!(assert_publication(&d, &e, &b, &changed).is_err());
    let mut changed = a.clone();
    changed["deployments"][0]["inventory"]["assets"][0]["url"] =
        json!("https://cdn.r2ware.dev/key?signature=secret");
    assert!(assert_publication(&d, &e, &b, &changed).is_err());
    let mut changed = a.clone();
    changed["releases"][0]["snapshot"]["token"] = json!({"sha256":"private"});
    assert!(assert_publication(&d, &e, &b, &changed)
        .unwrap_err()
        .to_string()
        .contains("private/config"));
    let files = a["deployments"][0]["inventory"]["manifest"]["files"]
        .as_array()
        .unwrap();
    let mut duplicate = files.clone();
    duplicate.push(files[0].clone());
    assert!(files_by_path(&duplicate).is_err());
}
#[test]
fn cold_plans_deduplicate_payload_and_enforce_exact_multipart_accounting() {
    let (d, e, b, mut a) = observation();
    let assets = a["deployments"][0]["inventory"]["assets"]
        .as_array()
        .unwrap();
    let work = cold_work(&e, assets);
    assert_eq!(work["cdn_uploads"].as_array().unwrap().len(), 4);
    assert_eq!(work["missing_site_blobs"].as_array().unwrap().len(), 18);
    a["deployments"][0]["planned_work"] = work.clone();
    assert_publication(&d, &e, &b, &a).unwrap();
    for pointer in ["/site_bytes", "/cdn_bytes", "/accounting"] {
        let mut wrong = work.clone();
        *wrong.pointer_mut(pointer).unwrap() = json!("wrong");
        assert!(assert_work(&e, assets_from(&a), &wrong).is_err());
    }
    let mut wrong = work.clone();
    let uploads = wrong["cdn_uploads"].as_array_mut().unwrap();
    uploads
        .iter_mut()
        .find(|u| u["kind"] == "Multipart")
        .unwrap()["parts"][1]["length"] = json!(2);
    assert!(assert_work(&e, assets_from(&a), &wrong)
        .unwrap_err()
        .to_string()
        .contains("boundary lengths"));
    for field in ["missing_site_blobs", "cdn_uploads"] {
        let mut wrong = work.clone();
        let first = wrong[field][0].clone();
        wrong[field].as_array_mut().unwrap().push(first);
        assert!(assert_work(&e, assets_from(&a), &wrong).is_err());
    }
    let mut wrong = work.clone();
    wrong["cdn_uploads"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|u| u["size"] == LIMIT)
        .unwrap()["kind"] = json!("Multipart");
    assert!(assert_work(&e, assets_from(&a), &wrong).is_err());
}
fn assets_from(value: &Value) -> &[Value] {
    value["deployments"][0]["inventory"]["assets"]
        .as_array()
        .unwrap()
}
#[test]
fn exact_dry_run_deltas_and_cli_completion_cannot_accept_staging() {
    let a = expected("A");
    let b = expected("B");
    let mut comparison = delta(&a, &b);
    comparison["missing_bytes"] = json!(0);
    assert_dry(&comparison, &a, &b).unwrap();
    comparison["extra"] = json!(false);
    assert!(assert_dry(&comparison, &a, &b).is_err());
    comparison.as_object_mut().unwrap().remove("extra");
    comparison["changed"] = json!([]);
    assert!(assert_dry(&comparison, &a, &b).is_err());
    assert_eq!(
        completion(
            "published 19 site files (18 blobs uploaded), 5 cdn assets (2 multipart chunks)\n"
        )
        .unwrap(),
        [19, 18, 5, 2]
    );
    for stdout in [
        "staged 19 site files (18 blobs uploaded), 5 cdn assets (2 multipart chunks)",
        "published 19",
        "published 19 site files (18 blobs uploaded), 5 cdn assets (2 multipart chunks) extra",
    ] {
        assert!(completion(stdout).is_err());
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
        "/storage_environment",
        "/target",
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
        "/read_only",
        "/identity/database/name",
        "/site_id",
        "/target_id",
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
        let body = format!("test \"$1\" = rollback\ntest \"$2\" = --release\ntest \"$3\" = 19\ntest \"$4\" = --expected-generation\ntest \"$5\" = 15\ntest \"$6\" = --operation-id\ncase \"$(cat ../evidence.json)\" in *\"$7\"*) ;; *) exit 8 ;; esac\nprintf 'called\\n' >> ../calls\ncat ../evidence.json\nexit {}",if fails {1} else {0});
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
            assert_eq!(intent, response["rollback_intent"]);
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
    observed["deployments"] = json!([{"deployment_id":"owned"}]);
    write_private(
        &temporary.path().join("inspection.json"),
        &observed.to_string(),
    );
    run.evidence["error"] = json!({"message":"original failure"});
    run.failure_diagnostics().unwrap();
    assert_eq!(run.evidence["commands"].as_array().unwrap().len(), 1);
    assert_eq!(
        run.evidence["failure_observation"]["deployment_id"],
        "owned"
    );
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
    script(&check,"test \"${HTTP_PROXY-unset}\" = unset\ntest \"${https_proxy-unset}\" = unset\ntest \"$REQUESTS_CA_BUNDLE\" = /etc/ssl/certs/ca-certificates.crt\ntest \"$SSL_CERT_FILE\" = \"$REQUESTS_CA_BUNDLE\"\ntest \"$AWS_CA_BUNDLE\" = \"$REQUESTS_CA_BUNDLE\"\nprintf '%s' \"${DASH_API_TOKEN-unset}\"");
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
