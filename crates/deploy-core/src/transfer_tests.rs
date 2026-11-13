use crate::boundary::{
    strict_json, validate_upload, FileRole, StoragePolicy, UploadFile, UploadRequest,
    MAX_SAFE_INTEGER,
};
use crate::transfer::*;

const ID: &str = "7ce8d243-dbad-4e16-85ba-4c0ff94527f9";

fn policy() -> StoragePolicy {
    StoragePolicy {
        provider_profile: "default".into(),
        environment: "prod".into(),
        asset_prefix: "example/prod/assets-rev/".into(),
        cdn_base_url: "https://cdn.example.invalid".into(),
    }
}
fn asset(path: &str, size: u64) -> AssetUpload {
    AssetUpload {
        path: path.into(),
        size,
        sha256: "a".repeat(64),
        content_type: "application/octet-stream".into(),
        parts_sha256: if size > PART_BYTES && size <= PART_BYTES * 10_000 {
            vec!["d".repeat(64); size.div_ceil(PART_BYTES) as usize]
        } else {
            vec![]
        },
    }
}
fn request(assets: Vec<AssetUpload>) -> UploadRequest {
    UploadRequest {
        version: 1,
        target: "live".into(),
        files: vec![],
        cdn_blobs: assets,
    }
}
fn prepare(request: &mut UploadRequest) -> Result<Inventory, crate::PathError> {
    prepare_inventory("example", ID, request, &policy())
}
fn file(role: FileRole, path: &str, size: u64, digit: char) -> UploadFile {
    UploadFile {
        role,
        path: path.into(),
        size,
        sha256: digit.to_string().repeat(64),
    }
}

#[test]
fn derives_exact_policy_keys_escaped_urls_and_canonical_hash() {
    let mut input = request(vec![asset("assets/café 100%.bin", 3)]);
    input.files = vec![
        file(FileRole::Public, "index.html", 3, 'b'),
        file(FileRole::Private, "_emails/receipt.html", 2, 'c'),
    ];
    assert_eq!(validate_upload("example", &mut input).unwrap(), 8);
    let inventory = prepare(&mut input).unwrap();
    let blob = &inventory.cdn_blobs[0];
    assert_eq!(
        blob.key,
        format!("example/prod/assets-rev/{}-café 100%.bin", "a".repeat(64))
    );
    assert_eq!(
        blob.url,
        format!(
            "https://cdn.example.invalid/example/prod/assets-rev/{}-caf%C3%A9%20100%25.bin",
            "a".repeat(64)
        )
    );
    assert_eq!(inventory.manifest.assets, vec![blob.url.clone()]);
    assert_eq!(
        inventory_digest(&inventory),
        "450a6483f1ef228006e47122d7deea9410303eda0d94bd2a94cd9b1d3706482a"
    );
    let encoded = serde_json::to_vec(&inventory).unwrap();
    assert_eq!(strict_json::<Inventory>(&encoded).unwrap(), inventory);
}

#[test]
fn preserves_alias_paths_and_deduplicates_only_exact_provider_urls() {
    let mut input = request(vec![
        asset("z/same.bin", 3),
        asset("a/same.bin", 3),
        asset("renamed.bin", 3),
    ]);
    input.files = vec![
        file(FileRole::Public, "z.txt", 1, 'b'),
        file(FileRole::Public, "a.txt", 1, 'c'),
    ];
    assert_eq!(validate_upload("example", &mut input).unwrap(), 11);
    let first = prepare(&mut input).unwrap();
    assert_eq!(
        first
            .cdn_blobs
            .iter()
            .map(|a| a.path.as_str())
            .collect::<Vec<_>>(),
        vec!["a/same.bin", "renamed.bin", "z/same.bin"]
    );
    assert_eq!(first.cdn_blobs[0].key, first.cdn_blobs[2].key);
    assert_ne!(first.cdn_blobs[0].key, first.cdn_blobs[1].key);
    assert_eq!(first.manifest.assets.len(), 2);
    assert!(first
        .manifest
        .assets
        .windows(2)
        .all(|pair| pair[0] < pair[1]));
    assert_eq!(first.manifest.files[0].path, "a.txt");
    input.files.reverse();
    input.cdn_blobs.reverse();
    let reordered = prepare(&mut input).unwrap();
    assert_eq!(first, reordered);
    assert_eq!(inventory_digest(&first), inventory_digest(&reordered));
}

#[test]
fn binds_every_transfer_field_to_inventory_digest() {
    let original = prepare(&mut request(vec![asset("a.bin", PART_BYTES + 1)])).unwrap();
    let original_digest = inventory_digest(&original);
    for field in [
        "path",
        "size",
        "sha256",
        "content_type",
        "parts_sha256",
        "key",
        "url",
    ] {
        let mut changed = serde_json::to_value(&original).unwrap();
        let entry = &mut changed["cdn_blobs"][0][field];
        *entry = match field {
            "size" => serde_json::json!(PART_BYTES + 2),
            "parts_sha256" => serde_json::json!(["e".repeat(64), "d".repeat(64)]),
            _ => serde_json::json!("different"),
        };
        let changed: Inventory = serde_json::from_value(changed).unwrap();
        assert_ne!(inventory_digest(&changed), original_digest, "{field}");
    }
    let mut reversed = original.clone();
    reversed.cdn_blobs[0].parts_sha256 = vec!["d".repeat(64), "e".repeat(64)];
    let before = inventory_digest(&reversed);
    reversed.cdn_blobs[0].parts_sha256.reverse();
    assert_ne!(before, inventory_digest(&reversed));
    assert_eq!(
        manifest_digest(&original.manifest),
        manifest_digest(&reversed.manifest)
    );
    let mut changed_manifest = original.manifest.clone();
    changed_manifest.assets.clear();
    assert_ne!(
        manifest_digest(&original.manifest),
        manifest_digest(&changed_manifest)
    );
}

#[test]
fn enforces_exact_single_and_multipart_boundaries() {
    for size in [
        0,
        PART_BYTES - 1,
        PART_BYTES,
        PART_BYTES + 1,
        PART_BYTES * 2,
        PART_BYTES * 2 + 1,
        PART_BYTES * 10_000,
    ] {
        let mut input = request(vec![asset("a.bin", size)]);
        let inventory = prepare(&mut input).unwrap();
        let expected = if size > PART_BYTES {
            size.div_ceil(PART_BYTES) as usize
        } else {
            0
        };
        assert_eq!(inventory.cdn_blobs[0].parts_sha256.len(), expected);
    }
    for size in [0, PART_BYTES, PART_BYTES + 1, PART_BYTES * 2 + 1] {
        let mut entry = asset("a.bin", size);
        entry.parts_sha256.push("a".repeat(64));
        assert!(prepare(&mut request(vec![entry])).is_err());
    }
    let mut missing = asset("a.bin", PART_BYTES + 1);
    missing.parts_sha256.pop();
    assert!(prepare(&mut request(vec![missing])).is_err());
    assert!(prepare(&mut request(vec![asset("a.bin", PART_BYTES * 10_000 + 1)])).is_err());
}

#[test]
fn rejects_unsafe_paths_and_cross_role_directory_collisions() {
    for path in [
        "",
        "/a",
        "a//b",
        "a/./b",
        "a/../b",
        "a\\b",
        "C:a",
        "a\0b",
        "_emails",
        "_emails/body.html",
        "nested/_emails/body.html",
    ] {
        assert!(
            prepare(&mut request(vec![asset(path, 3)])).is_err(),
            "{path:?}"
        );
    }
    assert!(prepare(&mut request(vec![asset("a", 3), asset("a", 3)])).is_err());
    assert!(prepare(&mut request(vec![asset("a", 3), asset("a/b", 3)])).is_err());
    for role in [FileRole::Public, FileRole::Private] {
        for (site_path, asset_path) in [("a", "a"), ("a", "a/b"), ("a/b", "a")] {
            let mut input = request(vec![asset(asset_path, 3)]);
            input.files.push(file(role, site_path, 3, 'b'));
            assert!(prepare(&mut input).is_err());
        }
    }
}

#[test]
fn rejects_conflicting_digest_sizes_and_provider_key_metadata() {
    let first = asset("a/same.bin", 3);
    let mut alias = asset("b/same.bin", 3);
    alias.size = 4;
    assert!(prepare(&mut request(vec![first.clone(), alias.clone()])).is_err());
    alias.size = 3;
    alias.content_type = "text/plain".into();
    assert!(validate_upload("example", &mut request(vec![first.clone(), alias])).is_err());
    let first = asset("a/same.bin", PART_BYTES + 1);
    let mut alias = asset("b/same.bin", PART_BYTES + 1);
    alias.parts_sha256[1] = "e".repeat(64);
    assert!(prepare(&mut request(vec![first, alias])).is_err());
    let mut input = request(vec![asset("asset.bin", 3)]);
    input
        .files
        .push(file(FileRole::Public, "index.html", 4, 'a'));
    assert!(validate_upload("example", &mut input).is_err());
    let mut different_name = asset("different.bin", 4);
    assert!(prepare(&mut request(vec![
        asset("a.bin", 3),
        different_name.clone()
    ]))
    .is_err());
    different_name.size = 3;
    different_name.content_type = "text/plain".into();
    assert!(prepare(&mut request(vec![asset("a.bin", 3), different_name])).is_ok());
}

#[test]
fn enforces_digest_mime_and_safe_size_rules() {
    for digest in [
        "A".repeat(64),
        "a".repeat(63),
        "g".repeat(64),
        String::new(),
    ] {
        let mut entry = asset("a.bin", 3);
        entry.sha256 = digest.clone();
        assert!(prepare(&mut request(vec![entry])).is_err());
        let mut entry = asset("a.bin", PART_BYTES + 1);
        entry.parts_sha256[0] = digest;
        assert!(prepare(&mut request(vec![entry])).is_err());
    }
    for mime in [
        "",
        "text",
        "text/",
        "/plain",
        "text/plain/extra",
        "text/plain;",
        "text/plain\r\nx: y",
        "text/☃",
        " text/plain",
        "text/plain ",
    ] {
        let mut entry = asset("a.bin", 3);
        entry.content_type = mime.into();
        assert!(prepare(&mut request(vec![entry])).is_err(), "{mime:?}");
    }
    for mime in [
        "text/html; charset=utf-8",
        "image/svg+xml",
        "application/x.a!#$&^_+-",
    ] {
        let mut entry = asset("a.bin", 3);
        entry.content_type = mime.into();
        assert!(prepare(&mut request(vec![entry])).is_ok(), "{mime:?}");
    }
    let mut entry = asset("a.bin", 3);
    entry.content_type = format!("text/{}", "a".repeat(251));
    assert!(prepare(&mut request(vec![entry])).is_err());
    for size in [MAX_SAFE_INTEGER + 1, u64::MAX] {
        assert!(validate_upload("example", &mut request(vec![asset("a.bin", size)])).is_err());
    }
}

#[test]
fn rejects_overlong_utf8_keys_without_truncation() {
    let mut destination = policy();
    destination.asset_prefix = "x".repeat(1024 - 64 - 1 - 2);
    let mut input = request(vec![asset("é", 3)]);
    let inventory = prepare_inventory("example", ID, &mut input, &destination).unwrap();
    assert_eq!(inventory.cdn_blobs[0].key.len(), 1024);
    destination.asset_prefix.push('x');
    assert!(prepare_inventory("example", ID, &mut input, &destination).is_err());
}

#[test]
fn strict_request_defaults_assets_but_never_accepts_client_provider_identity() {
    let input: UploadRequest = strict_json(br#"{"version":1,"target":"live","files":[]}"#).unwrap();
    assert!(input.cdn_blobs.is_empty());
    for value in [
        serde_json::json!(true),
        serde_json::json!(1.5),
        serde_json::json!(-1),
    ] {
        let mut input = serde_json::to_value(request(vec![asset("a.bin", 3)])).unwrap();
        input["cdn_blobs"][0]["size"] = value;
        assert!(strict_json::<UploadRequest>(&serde_json::to_vec(&input).unwrap()).is_err());
    }
    for field in ["key", "url", "put_url", "provider_profile"] {
        let mut input = serde_json::to_value(request(vec![asset("a.bin", 3)])).unwrap();
        input["cdn_blobs"][0][field] = serde_json::json!("client-selected");
        assert!(strict_json::<UploadRequest>(&serde_json::to_vec(&input).unwrap()).is_err());
    }
    let mut input = serde_json::to_value(request(vec![asset("a.bin", 3)])).unwrap();
    input["cdn_blobs"][0]
        .as_object_mut()
        .unwrap()
        .remove("parts_sha256");
    assert!(strict_json::<UploadRequest>(&serde_json::to_vec(&input).unwrap()).is_err());
}
