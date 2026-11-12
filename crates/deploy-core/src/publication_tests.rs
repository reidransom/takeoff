use crate::{
    boundary::{BoundaryError, BoundaryFile, BoundaryManifest, MAX_SAFE_INTEGER},
    publication::*,
};
use serde_json::{json, Value};

const UPLOAD: &str = "7ce8d243-dbad-4e16-85ba-4c0ff94527f9";
const OPERATION: &str = "a6dc92c0-23f7-4a03-8a58-ad3b7f463045";
const INVENTORY: &str = "3096d774ef57409f5f642406181241fc8958ae9511853f5ac0f2c35ff2310bb5";
fn manifest() -> BoundaryManifest {
    BoundaryManifest {
        version: 1,
        site: "example".into(),
        target: "live".into(),
        upload_id: UPLOAD.into(),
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
fn expectation(manifest: &BoundaryManifest) -> PublicationExpectation<'_> {
    PublicationExpectation {
        operation_id: OPERATION,
        upload_id: UPLOAD,
        website_id: 42,
        target: "live",
        inventory_id: INVENTORY,
        expected_generation: 3,
        namespace: "takeoff-v1",
        manifest,
    }
}
fn committed() -> Value {
    json!({"version":1,"operation_id":OPERATION,"upload_id":UPLOAD,"website_id":42,
        "target":"live","inventory_id":INVENTORY,"expected_generation":3,"state":"committed","result":"succeeded",
        "release_id":101,"generation":4,"manifest":manifest(),"error":null,"attempt":1,
        "handoff":{"namespace":"takeoff-v1","upload_id":UPLOAD,"inventory_id":INVENTORY,"state":"released"}})
}
fn valid(value: &Value) -> bool {
    Publication::parse(&serde_json::to_vec(value).unwrap())
        .is_ok_and(|p| p.validate(&expectation(&manifest())).is_ok())
}
fn safe_error() -> Value {
    json!({"code":"caddy_rejected","stage":"caddy_validate","message":"Edge configuration was rejected",
        "details":{"reason":"configuration_invalid","path":"_emails/receipt.html","field":"body","line":2}})
}

#[test]
fn committed_is_the_only_success_and_round_trips_all_metadata() {
    let value = committed();
    let publication = Publication::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
    publication.validate(&expectation(&manifest())).unwrap();
    assert!(publication.succeeded());
    assert_eq!(serde_json::to_value(publication.clone()).unwrap(), value);
    for state in [
        "prepared",
        "admitted",
        "activating",
        "conflicted",
        "rejected",
    ] {
        let mut value = value.clone();
        value["state"] = state.into();
        assert!(!valid(&value), "{state} is not committed");
    }
    for result in ["pending", "unknown", "failed", "accepted", "queued"] {
        let mut value = committed();
        value["result"] = result.into();
        assert!(!valid(&value), "committed must be succeeded, not {result}");
    }
}

#[test]
fn every_permanent_binding_and_handoff_component_is_checked() {
    let original = committed();
    for (field, replacement) in [
        ("version", json!(2)),
        ("operation_id", json!(UPLOAD)),
        ("upload_id", json!(OPERATION)),
        ("website_id", json!(43)),
        ("target", json!("preview")),
        ("inventory_id", json!("c".repeat(64))),
        ("expected_generation", json!(4)),
    ] {
        let mut value = original.clone();
        value[field] = replacement;
        assert!(!valid(&value), "binding field {field}");
    }
    for (field, replacement) in [
        ("namespace", "other"),
        ("upload_id", OPERATION),
        ("inventory_id", "bad"),
        ("state", "unknown"),
    ] {
        let mut value = original.clone();
        value["handoff"][field] = replacement.into();
        assert!(!valid(&value), "handoff field {field}");
    }
    for invalid in [
        "7CE8D243-DBAD-4E16-85BA-4C0FF94527F9",
        "7ce8d243-dbad-1e16-85ba-4c0ff94527f9",
        "7ce8d243-dbad-4e16-75ba-4c0ff94527f9",
        "not-a-uuid",
    ] {
        assert!(!canonical_uuid(invalid));
    }
    assert!(canonical_uuid(UPLOAD));
}

#[test]
fn canonical_full_manifest_must_match_not_just_digest_or_public_files() {
    for field in [
        "version",
        "site",
        "target",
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
    let mut value = committed();
    value["manifest"]["files"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path":"extra","size":0,"sha256":"a".repeat(64)}));
    assert!(!valid(&value));
}

#[test]
fn pending_unknown_and_definite_failure_never_succeed() {
    for state in ["prepared", "admitted", "activating"] {
        for result in ["pending", "unknown"] {
            let mut value = committed();
            value["state"] = state.into();
            value["result"] = result.into();
            value["generation"] = Value::Null;
            if state == "prepared" {
                value["release_id"] = Value::Null;
                value["manifest"] = Value::Null;
                value["handoff"]["state"] = "held".into();
            }
            assert!(valid(&value), "{state}/{result}");
            let p = Publication::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
            assert!(!p.succeeded());
        }
    }
    let mut failed = committed();
    failed["state"] = "admitted".into();
    failed["result"] = "failed".into();
    failed["generation"] = Value::Null;
    failed["error"] = safe_error();
    assert!(valid(&failed));
    let p = Publication::parse(&serde_json::to_vec(&failed).unwrap()).unwrap();
    assert!(!p.succeeded());
    assert_eq!(
        serde_json::to_value(p.error.unwrap()).unwrap(),
        safe_error()
    );
    failed["error"] = Value::Null;
    assert!(!valid(&failed));
    let mut unknown = committed();
    unknown["state"] = "activating".into();
    unknown["result"] = "unknown".into();
    unknown["generation"] = Value::Null;
    unknown["error"] = json!({"code":"activation_unresolved","stage":"recovery","message":"Publication outcome requires explicit recovery","details":{}});
    assert!(valid(&unknown));
    unknown["state"] = "admitted".into();
    unknown["result"] = "failed".into();
    assert!(!valid(&unknown));
}

#[test]
fn admission_and_terminal_states_require_evidence() {
    for field in ["release_id", "generation", "manifest"] {
        let mut value = committed();
        value[field] = Value::Null;
        assert!(!valid(&value));
    }
    for state in ["rejected", "conflicted"] {
        let mut value = committed();
        value["state"] = state.into();
        value["result"] = "failed".into();
        value["generation"] = Value::Null;
        value["error"] = safe_error();
        assert!(valid(&value));
        value["result"] = "unknown".into();
        assert!(!valid(&value));
    }
    let mut value = committed();
    value["generation"] = json!(5);
    assert!(!valid(&value));
    value = committed();
    value["handoff"]["state"] = "held".into();
    assert!(!valid(&value));
    for field in ["release_id", "website_id", "attempt"] {
        let mut value = committed();
        value[field] = json!(0);
        assert!(!valid(&value));
    }
}

#[test]
fn parsing_rejects_unknown_duplicate_missing_and_non_contract_numbers() {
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
    for pointer in ["/", "/handoff/", "/manifest/", "/manifest/files/0/"] {
        let mut value = committed();
        let parent = if pointer == "/" {
            &mut value
        } else {
            value.pointer_mut(pointer.trim_end_matches('/')).unwrap()
        };
        parent
            .as_object_mut()
            .unwrap()
            .insert("extra".into(), json!(1));
        assert!(Publication::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    }
    for field in [
        "release_id",
        "generation",
        "manifest",
        "error",
        "handoff",
        "attempt",
    ] {
        let mut value = committed();
        value.as_object_mut().unwrap().remove(field);
        assert!(
            Publication::parse(&serde_json::to_vec(&value).unwrap()).is_err(),
            "missing {field}"
        );
    }
    let with_error = original.replace("\"error\":null", &format!("\"error\":{}", safe_error()));
    let duplicate_detail = with_error.replace("\"line\":2", "\"line\":2,\"line\":2");
    assert!(Publication::parse(duplicate_detail.as_bytes()).is_err());
}

#[test]
fn safe_errors_preserve_all_fields_and_reject_unsafe_diagnostics() {
    let error: BoundaryError = serde_json::from_value(safe_error()).unwrap();
    validate_safe_error(&error).unwrap();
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
        let mut error = error.clone();
        error.details.insert(key.into(), value);
        assert!(validate_safe_error(&error).is_err(), "unsafe detail {key}");
    }
    for (field, replacement) in [
        ("code", "native_error"),
        ("stage", "shell"),
        ("message", "Bearer sensitive-token"),
        ("message", "Traceback: /srv/private/input"),
        ("message", "SELECT * FROM credentials"),
    ] {
        let mut value = safe_error();
        value[field] = replacement.into();
        let error: BoundaryError = serde_json::from_value(value).unwrap();
        assert!(validate_safe_error(&error).is_err());
    }
}
