use crate::boundary::*;
use sha2::{Digest, Sha256};
fn file(role: FileRole, path: &str) -> UploadFile {
    UploadFile {
        role,
        path: path.into(),
        size: 3,
        sha256: format!("{:x}", Sha256::digest(b"abc")),
    }
}
#[test]
fn validates_mixed_inputs_without_losing_private_role() {
    let mut request = UploadRequest {
        version: 1,
        target: "live".into(),
        files: vec![
            file(FileRole::Private, "_emails/receipt.html"),
            file(FileRole::Public, "index.html"),
        ],
    };
    assert_eq!(validate_upload("example", &mut request).unwrap(), 6);
    let manifest = upload_manifest("example", "7ce8d243-dbad-4e16-85ba-4c0ff94527f9", &request);
    assert_eq!(manifest.private_files[0].path, "_emails/receipt.html");
    assert_eq!(manifest.files[0].path, "index.html");
    assert_eq!(inventory_id(&manifest).len(), 64);
}
#[test]
fn matches_agreed_canonical_empty_inventory_digest() {
    let manifest = upload_manifest(
        "example",
        "7ce8d243-dbad-4e16-85ba-4c0ff94527f9",
        &UploadRequest {
            version: 1,
            target: "live".into(),
            files: vec![],
        },
    );
    assert_eq!(
        inventory_id(&manifest),
        "3096d774ef57409f5f642406181241fc8958ae9511853f5ac0f2c35ff2310bb5"
    );
}
#[test]
fn rejects_ambiguous_json_and_inventory() {
    for bytes in [
        r#"{"version":1,"version":1,"target":"live","files":[]}"#,
        r#"{"version":true,"target":"live","files":[]}"#,
        r#"{"version":1.0,"target":"live","files":[]}"#,
        r#"{"version":9007199254740992,"target":"live","files":[]}"#,
        r#"{"version":1,"target":"live","files":[],"callback":"https://evil.invalid"}"#,
    ] {
        assert!(strict_json::<UploadRequest>(bytes.as_bytes()).is_err());
    }
    for files in [
        vec![file(FileRole::Public, "_emails/body.html")],
        vec![file(FileRole::Public, "../bad")],
        vec![file(FileRole::Public, "a"), file(FileRole::Private, "a/b")],
        vec![file(FileRole::Public, "a"), file(FileRole::Private, "a")],
    ] {
        assert!(validate_upload(
            "example",
            &mut UploadRequest {
                version: 1,
                target: "live".into(),
                files
            }
        )
        .is_err());
    }
    assert!(strict_json::<serde_json::Value>(br#"{"nested":{"n":1,"n":2}}"#).is_err());
}
