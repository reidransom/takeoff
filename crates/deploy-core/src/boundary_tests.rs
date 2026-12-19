use crate::boundary::*;
use crate::transfer::manifest_digest;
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
        branch: "main".into(),
        checksum: false,
        files: vec![
            file(FileRole::Private, "_emails/receipt.html"),
            file(FileRole::Public, "index.html"),
        ],
        cdn_blobs: vec![],
    };
    assert_eq!(validate_upload("example", &mut request).unwrap(), 6);
    let manifest = upload_manifest("example", "7ce8d243-dbad-4e16-85ba-4c0ff94527f9", &request);
    assert_eq!(manifest.private_files[0].path, "_emails/receipt.html");
    assert_eq!(manifest.files[0].path, "index.html");
    assert_eq!(manifest.upload_id, "7ce8d243-dbad-4e16-85ba-4c0ff94527f9");
    assert_eq!(manifest_digest(&manifest).len(), 64);
}
#[test]
fn matches_agreed_canonical_empty_manifest_digest() {
    let manifest = upload_manifest(
        "example",
        "7ce8d243-dbad-4e16-85ba-4c0ff94527f9",
        &UploadRequest {
            version: 1,
            branch: "main".into(),
            checksum: false,
            files: vec![],
            cdn_blobs: vec![],
        },
    );
    assert_eq!(
        manifest_digest(&manifest),
        "ce282e28ac9d8edabd6f27aa00f313bc15e862957a758a363970a0c992cef587"
    );
}
#[test]
fn rejects_ambiguous_json_and_inventory() {
    for bytes in [
        r#"{"version":1,"version":1,"branch":"main","files":[]}"#,
        r#"{"version":true,"branch":"main","files":[]}"#,
        r#"{"version":1.0,"branch":"main","files":[]}"#,
        r#"{"version":9007199254740992,"branch":"main","files":[]}"#,
        r#"{"version":1,"branch":"main","files":[],"callback":"https://evil.invalid"}"#,
        r#"{"version":1,"branch":"main","target":"live","files":[]}"#,
        r#"{"version":1,"target":"live","files":[]}"#,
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
                branch: "main".into(),
                checksum: false,
                files,
                cdn_blobs: vec![],
            }
        )
        .is_err());
    }
    assert!(strict_json::<serde_json::Value>(br#"{"nested":{"n":1,"n":2}}"#).is_err());
}

#[test]
fn reserves_build_layout_names_only_at_private_tree_root() {
    for path in [
        "release.json",
        "release.json/child",
        "public",
        "public/index.html",
    ] {
        let mut request = UploadRequest {
            version: 1,
            branch: "main".into(),
            checksum: false,
            files: vec![file(FileRole::Private, path)],
            cdn_blobs: vec![],
        };
        assert!(validate_upload("example", &mut request).is_err(), "{path}");
    }
    for (role, path) in [
        (FileRole::Public, "release.json"),
        (FileRole::Public, "public/index.html"),
        (FileRole::Private, "nested/release.json"),
        (FileRole::Private, "nested/public/index.html"),
        (FileRole::Private, "_emails/receipt.html"),
    ] {
        let mut request = UploadRequest {
            version: 1,
            branch: "main".into(),
            checksum: false,
            files: vec![file(role, path)],
            cdn_blobs: vec![],
        };
        assert!(validate_upload("example", &mut request).is_ok(), "{path}");
    }
}

#[test]
fn branch_identity_and_revision_are_digest_inputs_not_aliases() {
    let mut request = UploadRequest {
        version: 1, branch: "main".into(), checksum: false, files: vec![], cdn_blobs: vec![],
    };
    let main = upload_manifest("example", "7ce8d243-dbad-4e16-85ba-4c0ff94527f9", &request);
    request.branch = "preview".into();
    let preview = upload_manifest("example", &main.upload_id, &request);
    assert_ne!(manifest_digest(&main), manifest_digest(&preview));
    for branch in ["live", "", "Main", "1main", "-main", "main-", "a/b"] {
        request.branch = branch.into();
        assert!(validate_upload("example", &mut request).is_err(), "{branch}");
    }
    request.branch = "main".into();
    for version in [0, 2, 3, MAX_SAFE_INTEGER] {
        request.version = version;
        assert!(validate_upload("example", &mut request).is_err(), "{version}");
    }
    let unsupported = BoundaryManifest { version: 2, ..main.clone() };
    assert_ne!(manifest_digest(&unsupported), manifest_digest(&main));
    let original = br#"{"assets":[],"deploy_id":"7ce8d243-dbad-4e16-85ba-4c0ff94527f9","files":[],"private_files":[],"site":"example","target":"live","version":1}"#;
    assert_eq!(format!("{:x}", Sha256::digest(original)),
        "522923944c7bbb794324ddc20a0c64e58547eb415e6ce90be7c12e71174816d0");
    assert!(strict_json::<BoundaryManifest>(original).is_err());
}

#[test]
fn private_pages_have_distinct_roots_and_no_email_quota() {
    let mut request = UploadRequest {
        version: 1,
        branch: "main".into(),
        checksum: false,
        files: vec![
            file(FileRole::Private, "_emails/receipt.html"),
            file(FileRole::Private, "private/staff/index.html"),
            file(FileRole::Private, "private/guests/index.html"),
            file(FileRole::Private, "private/guests/files/plan.pdf"),
            file(FileRole::Public, "privateer/index.html"),
        ],
        cdn_blobs: vec![],
    };
    let id = "7ce8d243-dbad-4e16-85ba-4c0ff94527f9";
    validate_upload("example", &mut request).unwrap();
    let manifest = upload_manifest("example", id, &request);
    assert_eq!(manifest.private_files.len(), 4);
    crate::inspection::validate_manifest_inventory(&manifest).unwrap();
    assert_eq!(manifest_digest(&manifest), "22190228539bfd97a2c692e4e851743501f10bd94587871ab558e048c1f14eb9");
    for i in 0..101 {
        request.files.push(file(FileRole::Private, &format!("private/guests/{i}.html")));
    }
    validate_upload("example", &mut request).unwrap();
    crate::inspection::validate_manifest_inventory(&upload_manifest("example", id, &request)).unwrap();
    for (role, name) in [
        (FileRole::Public, "private/staff/report"),
        (FileRole::Private, "Private/staff/data"),
        (FileRole::Private, "private/staff/.env"),
        (FileRole::Private, "private/a/%2F"),
        (FileRole::Private, "private/guests/_emails/receipt.html"),
    ] {
        request.files = vec![file(role, name)];
        assert!(validate_upload("example", &mut request).is_err());
        assert!(crate::inspection::validate_manifest_inventory(&upload_manifest("example", id, &request)).is_err());
    }
}
