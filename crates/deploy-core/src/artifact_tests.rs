use crate::artifact::*;
use crate::boundary::UploadRequest;
use sha2::{Digest, Sha256};

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn file(path: &str, bytes: &[u8], content_type: &str) -> ArtifactFile {
    ArtifactFile {
        path: path.into(),
        size: bytes.len() as u64,
        sha256: sha(bytes),
        content_type: content_type.into(),
    }
}

#[test]
fn canonical_manifest_preserves_nested_duplicate_basenames_and_order_invariance() {
    let a = file("assets/themes/index.json", b"{\"a\":1}", "application/json");
    let b = file("assets/other/index.json", b"{\"b\":2}", "application/json");
    let archive = file("theme.tar.gz", b"gzip-bytes", "application/gzip");

    let first = ArtifactManifest::new(
        "theme.tar.gz".into(),
        vec![archive.clone(), a.clone(), b.clone()],
    )
    .unwrap();
    let second = ArtifactManifest::new("theme.tar.gz".into(), vec![b, archive, a]).unwrap();

    assert_eq!(first, second);
    assert_eq!(first.digest().unwrap(), second.digest().unwrap());
    assert_eq!(
        first
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        vec![
            "assets/other/index.json",
            "assets/themes/index.json",
            "theme.tar.gz",
        ]
    );
}

#[test]
fn digest_changes_when_any_bound_field_changes() {
    let base = ArtifactManifest::new(
        "theme.tar.gz".into(),
        vec![
            file("assets/pfly.css", b"body{}", "text/css"),
            file("theme.tar.gz", b"tar", "application/gzip"),
        ],
    )
    .unwrap();
    let base_digest = base.digest().unwrap();

    let diff_marker = ArtifactManifest::new(
        "assets/pfly.css".into(),
        base.files.clone(),
    )
    .unwrap();
    assert_ne!(base_digest, diff_marker.digest().unwrap());

    let diff_mime = ArtifactManifest::new(
        "theme.tar.gz".into(),
        vec![
            file("assets/pfly.css", b"body{}", "text/plain"),
            file("theme.tar.gz", b"tar", "application/gzip"),
        ],
    )
    .unwrap();
    assert_ne!(base_digest, diff_mime.digest().unwrap());
}

#[test]
fn rejects_unsafe_paths_versions_duplicates_and_unknown_fields() {
    for bad_owner in ["", "_manifests", ".reid", "Reid", "reid_1", "a/b", "-reid", "reid-"] {
        assert!(validate_artifact_owner(bad_owner).is_err(), "{bad_owner}");
    }
    assert!(validate_artifact_owner("reid").is_ok());
    assert!(validate_artifact_owner("r2-ware").is_ok());

    for bad_version in ["1.0.0", "v1.0", "v1.0.0-rc1", "v1.0.0/../../x", "v1..0", ""] {
        assert!(validate_artifact_version(bad_version).is_err(), "{bad_version}");
    }
    assert!(validate_artifact_version("v1.0.1").is_ok());

    for bad_path in [
        "",
        "/assets/a.css",
        "../a.css",
        "assets/../a.css",
        ".hidden",
        "assets/.secret",
        "assets/a?b",
        "assets/a#b",
        "assets/a%2fb",
        "assets\\a.css",
    ] {
        assert!(validate_artifact_path(bad_path).is_err(), "{bad_path}");
    }

    let dup_json = br#"{"publish_last":"theme.tar.gz","publish_last":"theme.tar.gz","files":[]}"#;
    assert!(ArtifactManifest::parse_json(dup_json).is_err());

    let unknown_field = br#"{"publish_last":"theme.tar.gz","bucket":"evil","files":[]}"#;
    assert!(ArtifactManifest::parse_json(unknown_field).is_err());

    // Website parser rejects artifact manifest JSON.
    let manifest = ArtifactManifest::new(
        "theme.tar.gz".into(),
        vec![file("theme.tar.gz", b"tar", "application/gzip")],
    )
    .unwrap();
    let wire = manifest.canonical_json().unwrap();
    assert!(serde_json::from_slice::<UploadRequest>(&wire).is_err());
}

#[test]
fn bundle_round_trip_and_tamper_detection() {
    let body_a = b"{\"a\":1}".as_slice();
    let body_b = b"{\"b\":2}".as_slice();
    let body_tar = b"fake-gzip".as_slice();
    let manifest = ArtifactManifest::new(
        "theme.tar.gz".into(),
        vec![
            file("assets/other/index.json", body_b, "application/json"),
            file("assets/themes/index.json", body_a, "application/json"),
            file("theme.tar.gz", body_tar, "application/gzip"),
        ],
    )
    .unwrap();
    let bundle = encode_bundle(&manifest, &[body_b, body_a, body_tar]).unwrap();
    let (decoded, bodies) = decode_bundle(&bundle).unwrap();
    assert_eq!(decoded, manifest);
    assert_eq!(bodies, vec![body_b.to_vec(), body_a.to_vec(), body_tar.to_vec()]);

    // Flipping one payload byte fails SHA-256 check.
    let mut corrupted = bundle.clone();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0xff;
    assert!(decode_bundle(&corrupted).is_err());

    // Trailing bytes are rejected.
    let mut trailing = bundle;
    trailing.push(0);
    assert!(decode_bundle(&trailing).is_err());
}

#[test]
fn decision_validates_destination_boundaries() {
    let decision = ArtifactAuthDecision {
        owner: "reid".into(),
        artifact: "pfly-theme".into(),
        version: "v1.1.0".into(),
        prefix: "reid/pfly-theme/v1.1.0/".into(),
        manifest_key: "_manifests/reid/pfly-theme/v1.1.0.json".into(),
        public_base_url: "https://pkg.pfly.dev/".into(),
        publish_last: "theme.tar.gz".into(),
    };
    decision
        .validate_for("reid", "pfly-theme", "v1.1.0", "theme.tar.gz")
        .unwrap();
    assert_eq!(
        decision.release_url(),
        "https://pkg.pfly.dev/reid/pfly-theme/v1.1.0/"
    );

    let mut bad_owner = decision.clone();
    bad_owner.owner = "other".into();
    assert!(bad_owner
        .validate_for("reid", "pfly-theme", "v1.1.0", "theme.tar.gz")
        .is_err());

    let mut bad_manifest = decision.clone();
    bad_manifest.manifest_key = "reid/pfly-theme/v1.1.0/manifest.json".into();
    assert!(bad_manifest
        .validate_for("reid", "pfly-theme", "v1.1.0", "theme.tar.gz")
        .is_err());

    let mut bad_url = decision;
    bad_url.public_base_url = "http://pkg.pfly.dev/".into();
    assert!(bad_url
        .validate_for("reid", "pfly-theme", "v1.1.0", "theme.tar.gz")
        .is_err());
}
