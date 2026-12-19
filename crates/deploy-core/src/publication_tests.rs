use crate::{
    boundary::{BoundaryError, BoundaryFile, BoundaryManifest, MAX_SAFE_INTEGER},
    publication::*,
    transfer::manifest_digest,
};
use serde_json::{json, Value};

const DEPLOY: &str = "7ce8d243-dbad-4e16-85ba-4c0ff94527f9";
const OPERATION: &str = "a6dc92c0-23f7-4a03-8a58-ad3b7f463045";

fn manifest() -> BoundaryManifest {
    BoundaryManifest {
        version: 1,
        site: "example".into(),
        branch: "main".into(),
        upload_id: DEPLOY.into(),
        files: vec![BoundaryFile {
            path: "index.html".into(),
            size: 3,
            sha256: "a".repeat(64),
        }],
        private_files: vec![BoundaryFile {
            path: "_emails/receipt.html".into(),
            size: 7,
            sha256: "b".repeat(64),
        }],
        assets: vec!["https://cdn.example.invalid/example/prod/assets-rev/asset".into()],
    }
}

fn expectation<'a>(manifest: &'a BoundaryManifest, digest: &'a str) -> PublicationExpectation<'a> {
    PublicationExpectation {
        operation_id: OPERATION,
        upload_id: DEPLOY,
        website_id: 42,
        branch: "main",
        manifest_id: digest,
        expected_generation: 3,
        manifest,
    }
}

fn committed() -> Value {
    let manifest = manifest();
    json!({"version":1,"operation_id":OPERATION,"upload_id":DEPLOY,"website_id":42,
        "branch":"main","manifest_id":manifest_digest(&manifest),"expected_generation":3,
        "state":"committed","result":"succeeded","release_id":101,"generation":4,
        "manifest":manifest,"error":null,"attempt":1,"original_evidence":null})
}

fn valid(value: &Value) -> bool {
    let manifest = manifest();
    let digest = manifest_digest(&manifest);
    Publication::parse(&serde_json::to_vec(value).unwrap())
        .is_ok_and(|p| p.validate(&expectation(&manifest, &digest)).is_ok())
}

fn safe_error() -> Value {
    json!({"code":"caddy_rejected","stage":"caddy_validate","message":"Edge configuration was rejected",
        "details":{"reason":"configuration_invalid","path":"_emails/receipt.html","field":"body","line":2}})
}

#[test]
fn committed_is_the_only_success_and_round_trips_all_metadata() {
    let value = committed();
    let publication = Publication::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(valid(&value));
    assert!(publication.succeeded());
    assert_eq!(serde_json::to_value(publication).unwrap(), value);
    for state in [
        "prepared",
        "admitted",
        "activating",
        "conflicted",
        "rejected",
    ] {
        let mut changed = value.clone();
        changed["state"] = state.into();
        assert!(!valid(&changed), "{state} is not committed");
    }
    for result in ["pending", "unknown", "failed", "accepted", "queued"] {
        let mut value = committed();
        value["result"] = result.into();
        assert!(!valid(&value), "committed must be succeeded, not {result}");
    }
}

#[test]
fn every_original_publication_identity_component_is_checked() {
    for (field, replacement) in [
        ("version", json!(2)),
        ("operation_id", json!(DEPLOY)),
        ("upload_id", json!(OPERATION)),
        ("website_id", json!(43)),
        ("branch", json!("preview")),
        ("manifest_id", json!("c".repeat(64))),
        ("expected_generation", json!(4)),
    ] {
        let mut value = committed();
        value[field] = replacement;
        assert!(!valid(&value), "binding field {field}");
    }
    for invalid in [
        "7CE8D243-DBAD-4E16-85BA-4C0FF94527F9",
        "7ce8d243-dbad-1e16-85ba-4c0ff94527f9",
        "7ce8d243-dbad-4e16-75ba-4c0ff94527f9",
        "not-a-uuid",
    ] {
        assert!(!canonical_uuid(invalid));
    }
    assert!(canonical_uuid(DEPLOY));
}

#[test]
fn canonical_full_manifest_and_its_own_digest_must_match() {
    for field in [
        "version",
        "site",
        "branch",
        "upload_id",
        "files",
        "private_files",
        "assets",
    ] {
        let mut value = committed();
        value["manifest"][field] = match field {
            "version" => json!(2),
            "files" | "private_files" | "assets" => json!([]),
            _ => json!("wrong"),
        };
        assert!(!valid(&value), "manifest field {field}");
    }
    for (field, replacement) in [
        ("path", json!("changed.html")),
        ("size", json!(4)),
        ("sha256", json!("c".repeat(64))),
    ] {
        let mut value = committed();
        value["manifest"]["files"][0][field] = replacement;
        assert!(!valid(&value));
    }
    let manifest = manifest();
    let wrong_digest = "c".repeat(64);
    let mut value = committed();
    value["manifest_id"] = json!(wrong_digest);
    let p = Publication::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(p.validate(&expectation(&manifest, &wrong_digest)).is_err());
}

#[test]
fn pending_unknown_and_definite_failure_preserve_the_original_manifest() {
    for state in ["prepared", "admitted", "activating"] {
        for result in ["pending", "unknown"] {
            let mut value = committed();
            value["state"] = state.into();
            value["result"] = result.into();
            value["generation"] = Value::Null;
            if state == "prepared" {
                value["release_id"] = Value::Null;
            }
            assert!(valid(&value), "{state}/{result}");
            assert!(!Publication::parse(&serde_json::to_vec(&value).unwrap())
                .unwrap()
                .succeeded());
        }
    }
    for (code, stage, message) in [
        (
            "private_input_invalid",
            "parse",
            "Private input could not be parsed",
        ),
        ("invalid_build", "build", "Completed build is invalid"),
        (
            "symlink_failed",
            "symlink",
            "Publication pointer could not be selected",
        ),
        (
            "caddy_rejected",
            "caddy_load",
            "Edge configuration was rejected",
        ),
    ] {
        let mut value = committed();
        value["state"] = json!(if stage == "parse" || stage == "build" {
            "rejected"
        } else {
            "admitted"
        });
        value["result"] = json!("failed");
        value["generation"] = Value::Null;
        value["error"] = json!({"code":code,"stage":stage,"message":message,"details":{}});
        assert!(valid(&value), "{code}/{stage}");
        let p = Publication::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(!p.succeeded());
        assert_eq!(p.error.unwrap().message, message);
        value["error"] = Value::Null;
        assert!(!valid(&value));
    }
    let mut unknown = committed();
    unknown["state"] = json!("activating");
    unknown["result"] = json!("unknown");
    unknown["generation"] = Value::Null;
    unknown["error"] = json!({"code":"activation_unresolved","stage":"recovery",
        "message":"Publication outcome is not confirmed","details":{}});
    assert!(valid(&unknown));
    unknown["state"] = json!("admitted");
    unknown["result"] = json!("failed");
    assert!(!valid(&unknown));
}

#[test]
fn admission_and_terminal_states_require_consistent_evidence() {
    for field in ["release_id", "generation", "manifest"] {
        let mut value = committed();
        value[field] = Value::Null;
        assert!(!valid(&value));
    }
    for state in ["rejected", "conflicted"] {
        let mut value = committed();
        value["state"] = state.into();
        value["result"] = json!("failed");
        value["generation"] = Value::Null;
        value["error"] = safe_error();
        assert!(valid(&value));
        value["result"] = json!("unknown");
        assert!(!valid(&value));
    }
    let mut value = committed();
    value["generation"] = json!(5);
    assert!(!valid(&value));
    for field in ["release_id", "website_id", "attempt"] {
        let mut value = committed();
        value[field] = json!(0);
        assert!(!valid(&value));
    }
}

#[test]
fn parsing_rejects_obsolete_unknown_duplicate_missing_and_non_contract_fields() {
    let original = serde_json::to_string(&committed()).unwrap();
    for fragment in [
        "\"version\":1,\"version\":1",
        "\"version\":true",
        "\"version\":1.0",
        "\"version\":-1",
        "\"version\":9007199254740992",
        "\"version\":NaN",
    ] {
        assert!(
            Publication::parse(original.replace("\"version\":1", fragment).as_bytes()).is_err()
        );
    }
    for pointer in ["", "/manifest", "/manifest/files/0"] {
        let mut value = committed();
        value
            .pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("extra".into(), json!(1));
        assert!(Publication::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    }
    for field in ["handoff", "deploy_id", "inventory_id"] {
        let mut value = committed();
        value[field] = json!({});
        assert!(Publication::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    }
    for field in [
        "release_id",
        "generation",
        "manifest",
        "error",
        "attempt",
        "upload_id",
        "manifest_id",
        "original_evidence",
    ] {
        let mut value = committed();
        value.as_object_mut().unwrap().remove(field);
        assert!(
            Publication::parse(&serde_json::to_vec(&value).unwrap()).is_err(),
            "missing {field}"
        );
    }
    let with_error = original.replace("\"error\":null", &format!("\"error\":{}", safe_error()));
    assert!(Publication::parse(
        with_error
            .replace("\"line\":2", "\"line\":2,\"line\":2")
            .as_bytes()
    )
    .is_err());
}

#[test]
fn safe_errors_accept_new_public_prose_but_reject_native_diagnostics() {
    let error: BoundaryError = serde_json::from_value(safe_error()).unwrap();
    validate_safe_error(&error).unwrap();
    for message in [
        "Completed build changed during validation",
        "Publication identity conflicts",
        "Publication pointer could not be selected",
        "Publication outcome is not confirmed",
        "Unable to finish publication safely",
        "Public input contains an invalid setting",
    ] {
        let mut changed = error.clone();
        changed.message = message.into();
        validate_safe_error(&changed).unwrap();
    }
    for (key, value) in [
        ("stderr", json!("native diagnostics")),
        ("token", json!("sensitive")),
        ("path", json!("/srv/private/input")),
        ("path", json!("../secret")),
        ("path", json!("C:\\secret")),
        ("reason", json!("Bearer sensitive")),
        ("reason", json!("https://capability.invalid")),
        ("field", json!({"raw":"private"})),
        ("line", json!(true)),
        ("line", json!(-1)),
        ("line", json!(1.5)),
        ("line", json!(MAX_SAFE_INTEGER + 1)),
    ] {
        let mut changed = error.clone();
        changed.details.insert(key.into(), value);
        assert!(
            validate_safe_error(&changed).is_err(),
            "unsafe detail {key}"
        );
    }
    for (field, replacement) in [
        ("code", "native_error"),
        ("stage", "shell"),
        ("stage", "handoff"),
        ("message", "Bearer sensitive-token"),
        ("message", "Traceback: native diagnostic"),
        ("message", "SELECT * FROM credentials"),
        ("message", "private input\nraw contents"),
        ("message", "https://private.invalid"),
        ("message", ""),
    ] {
        let mut value = safe_error();
        value[field] = replacement.into();
        assert!(validate_safe_error(&serde_json::from_value(value).unwrap()).is_err());
    }
}

fn historical_selected() -> Value {
    json!({"version":1,"website_id":42,"branch":"main","generation":7,
        "manifest":{"version":1,"site":"example","target":"live","upload_id":DEPLOY,
            "files":[],"assets":[]},
        "original_evidence":{"protocol":"retained_upload","version":1,"destination":"live",
            "manifest_id":null,"request_fingerprint":null,"release_json_sha256":"a".repeat(64)}})
}

#[test]
fn historical_reads_require_exact_sealed_discriminator_without_inventing_private_files() {
    let original = historical_selected();
    let selected: SelectedManifest = crate::boundary::strict_json(
        &serde_json::to_vec(&original).unwrap()).unwrap();
    selected.validate("example", "main", 42).unwrap();
    assert_eq!(serde_json::to_value(&selected).unwrap(), original);
    assert!(selected.manifest.as_ref().unwrap().current().is_none());
    assert!(selected.validate("example", "preview", 42).is_err());
    assert!(selected.validate("another", "main", 42).is_err());
    for pointer in ["/original_evidence", "/manifest/target", "/manifest/version",
        "/manifest/upload_id", "/original_evidence/destination", "/original_evidence/protocol"] {
        let mut value = original.clone();
        *value.pointer_mut(pointer).unwrap() = Value::Null;
        let parsed = crate::boundary::strict_json::<SelectedManifest>(&serde_json::to_vec(&value).unwrap());
        assert!(parsed.is_err() || parsed.unwrap().validate("example", "main", 42).is_err(), "{pointer}");
    }
    let mut unsupported = original.clone();
    unsupported["version"] = json!(2);
    let parsed: SelectedManifest = crate::boundary::strict_json(
        &serde_json::to_vec(&unsupported).unwrap()).unwrap();
    assert!(parsed.validate("example", "main", 42).is_err());
    let mut current_shape = original.clone();
    current_shape["manifest"] = serde_json::to_value(manifest()).unwrap();
    let parsed: SelectedManifest = crate::boundary::strict_json(
        &serde_json::to_vec(&current_shape).unwrap()).unwrap();
    assert!(parsed.validate("example", "main", 42).is_err());
    let mut mixed = original;
    mixed["manifest"]["branch"] = json!("main");
    let parsed: SelectedManifest = crate::boundary::strict_json(&serde_json::to_vec(&mixed).unwrap()).unwrap();
    assert!(parsed.validate("example", "main", 42).is_err());
}

#[test]
fn historical_publication_is_observational_not_a_current_success_binding() {
    let mut value = committed();
    value["original_evidence"] = json!({"protocol":"completed_build","version":1,
        "destination":"live","manifest_id":value["manifest_id"],"request_fingerprint":null,
        "release_json_sha256":null});
    let current_with_evidence = Publication::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(current_with_evidence.validate_read("example", "main", OPERATION).is_err());
    let original_manifest = value["manifest"].as_object_mut().unwrap();
    original_manifest.remove("branch");
    let id = original_manifest.remove("upload_id").unwrap();
    original_manifest.insert("deploy_id".into(), id);
    original_manifest.insert("target".into(), json!("live"));
    original_manifest.insert("version".into(), json!(1));
    let publication = Publication::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
    publication.validate_read("example", "main", OPERATION).unwrap();
    assert_eq!(serde_json::to_value(&publication).unwrap(), value);
    let current = manifest();
    assert!(publication.validate(&expectation(&current, &manifest_digest(&current))).is_err());
    value["original_evidence"] = Value::Null;
    assert!(Publication::parse(&serde_json::to_vec(&value).unwrap()).is_err());
}

#[test]
fn selected_inventory_and_asset_policy_reject_cross_role_and_namespace_forgery() {
    let policy = crate::boundary::StoragePolicy {
        environment: "prod".into(),
        cdn_base_url: "https://cdn.example.invalid/example/prod/assets-rev/".into(),
        bucket_key_prefix: None,
    };
    let mut current = manifest();
    current.assets = vec![format!("{}caf%C3%A9%20%25.1234.bin", policy.cdn_base_url)];
    let mut selected = SelectedManifest {
        version: 1, website_id: 42, branch: "main".into(), generation: 1,
        manifest: Some(PublicationManifest::Current(current.clone())), original_evidence: None,
    };
    selected.validate("example", "main", 42).unwrap();
    selected.validate_asset_policy(&policy).unwrap();
    for field in ["version", "manifest"] {
        let mut unsupported = serde_json::to_value(&selected).unwrap();
        if field == "manifest" {
            unsupported["manifest"]["version"] = json!(2);
        } else {
            unsupported["version"] = json!(2);
        }
        let parsed: SelectedManifest = crate::boundary::strict_json(
            &serde_json::to_vec(&unsupported).unwrap()).unwrap();
        assert!(parsed.validate("example", "main", 42).is_err());
    }
    for bad in [
        "https://cdn.example.invalid/example/preview/assets-rev/file.bin".into(),
        "https://cdn.example.invalid/example/prod/assets-rev-other/file.bin".into(),
        "https://cdn.other.invalid/example/prod/assets-rev/file.bin".into(),
        format!("{}subdir/file.bin", policy.cdn_base_url),
        format!("{}file%2Fname.bin", policy.cdn_base_url),
        format!("{}file%5Cname.bin", policy.cdn_base_url),
        format!("{}%66ile.bin", policy.cdn_base_url),
        format!("{}caf%c3%a9.bin", policy.cdn_base_url),
        format!("{}file.bin?", policy.cdn_base_url),
        format!("{}file.bin#", policy.cdn_base_url),
        format!("{}%FF.bin", policy.cdn_base_url),
        format!("{}%00.bin", policy.cdn_base_url),
        format!("{}%5Femails", policy.cdn_base_url),
        format!("{}_emails", policy.cdn_base_url),
        format!("{}.", policy.cdn_base_url),
        format!("{}%2E%2E", policy.cdn_base_url),
        format!("{}..", policy.cdn_base_url),
        policy.cdn_base_url.clone(),
    ] {
        let mut changed = current.clone();
        changed.assets = vec![bad];
        selected.manifest = Some(PublicationManifest::Current(changed));
        assert!(selected.validate_asset_policy(&policy).is_err());
    }
    let mut override_policy = policy.clone();
    let mut changed = current.clone();
    changed.assets = vec![format!("{}%C3%A9", policy.cdn_base_url)];
    selected.manifest = Some(PublicationManifest::Current(changed));
    let prefix = "example/prod/";
    let stem = format!("{prefix}{}", "é".repeat((1024 - prefix.len() - 3) / 2));
    override_policy.bucket_key_prefix = Some(format!("{stem}/"));
    selected.validate_asset_policy(&override_policy).unwrap();
    override_policy.bucket_key_prefix = Some(format!("{stem}x/"));
    assert!(selected.validate_asset_policy(&override_policy).is_err());
    override_policy.bucket_key_prefix = Some("example/preview/assets-rev/".into());
    assert!(selected.validate_asset_policy(&override_policy).is_err());
    for path in ["_emails/public.html", "nested/_emails/public.html"] {
        let mut changed = current.clone();
        changed.files[0].path = path.into();
        selected.manifest = Some(PublicationManifest::Current(changed));
        assert!(selected.validate("example", "main", 42).is_err());
    }
    for path in ["private.txt", "_emails/../receipt.html", "_emails/UPPER.html"] {
        let mut changed = current.clone();
        changed.private_files[0].path = path.into();
        selected.manifest = Some(PublicationManifest::Current(changed));
        assert!(selected.validate("example", "main", 42).is_err());
    }
}
