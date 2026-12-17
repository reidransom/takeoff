use crate::boundary::{
    strict_json, validate_upload, FileRole, StoragePolicy, UploadFile, UploadRequest,
    MAX_SAFE_INTEGER,
};
use crate::transfer::*;

const ID: &str = "7ce8d243-dbad-4e16-85ba-4c0ff94527f9";

fn policy() -> StoragePolicy {
    StoragePolicy {
        environment: "prod".into(),
        cdn_base_url: "https://cdn.example.invalid/example/prod/custom%20caf%C3%A9/".into(),
        bucket_key_prefix: None,
    }
}
fn asset(path: &str, size: u64) -> AssetUpload {
    AssetUpload {
        path: path.into(),
        size,
        sha256: Some("a".repeat(64)),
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
        branch: "main".into(),
        checksum: true,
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
        "example/prod/custom café/café 100%.bin"
    );
    assert_eq!(
        blob.url,
        "https://cdn.example.invalid/example/prod/custom%20caf%C3%A9/caf%C3%A9%20100%25.bin"
    );
    assert_eq!(inventory.manifest.assets, vec![blob.url.clone()]);
    assert_eq!(
        inventory_digest(&inventory),
        "112b5e0fa6091a9c42853d0d55884fa02191945f82e10a77bbdd67332814e24c"
    );
    let encoded = serde_json::to_vec(&inventory).unwrap();
    assert_eq!(strict_json::<Inventory>(&encoded).unwrap(), inventory);
}

#[test]
fn sorts_flat_destinations_without_losing_source_paths() {
    let mut input = request(vec![
        asset("z/unique.bin", 3),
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
        vec!["a/same.bin", "renamed.bin", "z/unique.bin"]
    );
    assert_eq!(first.cdn_blobs[2].key, "example/prod/custom café/unique.bin");
    assert_eq!(first.manifest.assets.len(), 3);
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
fn scoped_override_only_changes_storage_and_preserves_reserved_bytes() {
    let mut input = request(vec![asset("assets/C: café+%#?.bin", 3), asset("assets/%2E%2E", 3)]);
    let default = prepare(&mut input).unwrap();
    let mut destination = policy();
    destination.bucket_key_prefix = Some("example/prod/bucket café/".into());
    let overridden = prepare_inventory("example", ID, &mut input, &destination).unwrap();
    assert_eq!(overridden.manifest, default.manifest);
    assert_eq!(overridden.cdn_blobs[0].key, "example/prod/bucket café/%2E%2E");
    assert_eq!(overridden.cdn_blobs[0].url, format!("{}%252E%252E", destination.cdn_base_url));
    assert_eq!(overridden.cdn_blobs[1].key, "example/prod/bucket café/C: café+%#?.bin");
    assert_eq!(overridden.cdn_blobs[1].url, format!("{}C%3A%20caf%C3%A9%2B%25%23%3F.bin", destination.cdn_base_url));
    for prefix in [
        "example/dev/assets/", "other/prod/assets/", "example-other/prod/assets/",
        "example/production/assets/", "", "/example/prod/", "example/prod",
        "example/prod/../", "example/prod/./", "example/prod//", "example/prod/back\\slash/",
    ] {
        destination.bucket_key_prefix = Some(prefix.into());
        assert!(prepare_inventory("example", ID, &mut input, &destination).is_err(), "{prefix:?}");
    }
}

#[test]
fn validates_canonical_full_url_before_mapping() {
    let mut destination = policy();
    let mut input = request(vec![asset("assets/file.bin", 3)]);
    for url in [
        "https://cdn.example.com/example/prod/caf%C3%A9%20%2B/~/",
        "https://cdn.example.com/example/prod/a%20b%2Bc%40%23%3F%25/",
        "http://127.0.0.1:9/example/prod/assets/",
        "http://[::1]:9/example/prod/assets/",
    ] {
        destination.cdn_base_url = url.into();
        assert!(prepare_inventory("example", ID, &mut input, &destination).is_ok(), "{url}");
    }
    for url in [
        "http://cdn.example.com/example/prod/",
        "https:///example/prod/",
        "https://cdn.example.com",
        "https://cdn.example.com/",
        "https://cdn.example.com/example/prod",
        "https://user:secret@cdn.example.com/example/prod/",
        "https://@cdn.example.com/example/prod/",
        "https://cdn.example.com/example/prod/?secret",
        "https://cdn.example.com/example/prod/?",
        "https://cdn.example.com/example/prod/#secret",
        "https://cdn.example.com/example/prod/#",
        "https://cdn.example.com/example/prod/./assets/",
        "https://cdn.example.com/example/prod/../prod/",
        "https://cdn.example.com/example/prod/%2e./assets/",
        "https://cdn.example.com/example/prod/pub%2Fassets/",
        "https://cdn.example.com/example/prod%2F",
        "https://cdn.example.com/example/prod/pub%5Cassets/",
        r"https://cdn.example.com/example/prod/pub\assets/",
        "https://cdn.example.com/example/prod/pub//assets/",
        "https://cdn.example.com//example/prod/",
        "https://cdn.example.com/example/prod/%6/",
        "https://cdn.example.com/example/prod/%FF/",
        "https://cdn.example.com/example/prod/%00/",
        "https://cdn.example.com/example/prod/café%20%2b/%7e/",
        "https://cdn.example.com/example/prod/plain%20under%5Fscore/",
        "https://cdn.example.com/example/dev/assets/",
        "https://cdn.example.com/other/prod/assets/",
    ] {
        destination.cdn_base_url = url.into();
        assert!(prepare_inventory("example", ID, &mut input, &destination).is_err(), "{url}");
    }
}

#[test]
fn binds_every_transfer_field_to_inventory_digest() {
    let original = prepare(&mut request(vec![asset("a.bin", PART_BYTES + 1)])).unwrap();
    let original_digest = inventory_digest(&original);
    for field in [
        "path",
        "entry_id",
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
        "private/guests/plan.pdf",
        "Private/lost",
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
fn rejects_duplicate_keys_even_for_identical_content_and_preserves_digest_checks() {
    let first = asset("a/same.bin", 3);
    let mut alias = asset("b/same.bin", 3);
    assert!(validate_upload("example", &mut request(vec![first.clone(), alias.clone()])).is_err());
    alias.sha256 = Some("b".repeat(64));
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
        entry.sha256 = Some(digest.clone());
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
    let stem = format!("example/prod/{}", "é".repeat((1024 - "example/prod/".len() - 3) / 2));
    let mut input = request(vec![asset("é", 3)]);
    destination.cdn_base_url = format!("https://cdn.example.invalid/{}", crate::encode_path(&format!("{stem}/")));
    let inventory = prepare_inventory("example", ID, &mut input, &destination).unwrap();
    assert_eq!(inventory.cdn_blobs[0].key.len(), 1024);
    assert!(inventory.cdn_blobs[0].url.len() > 1024);
    destination.bucket_key_prefix = Some(format!("{stem}x/"));
    assert!(prepare_inventory("example", ID, &mut input, &destination).is_err());
}

#[test]
fn strict_request_defaults_assets_but_never_accepts_client_provider_identity() {
    let input: UploadRequest = strict_json(br#"{"version":1,"branch":"main","files":[]}"#).unwrap();
    assert!(input.cdn_blobs.is_empty());
    assert!(!input.checksum);
    for value in [
        serde_json::json!(true),
        serde_json::json!(1.5),
        serde_json::json!(-1),
    ] {
        let mut input = serde_json::to_value(request(vec![asset("a.bin", 3)])).unwrap();
        input["cdn_blobs"][0]["size"] = value;
        assert!(strict_json::<UploadRequest>(&serde_json::to_vec(&input).unwrap()).is_err());
    }
    for field in ["entry_id", "key", "url", "put_url", "provider_profile"] {
        let mut input = serde_json::to_value(request(vec![asset("a.bin", 3)])).unwrap();
        input["cdn_blobs"][0][field] = serde_json::json!("client-selected");
        assert!(strict_json::<UploadRequest>(&serde_json::to_vec(&input).unwrap()).is_err());
    }
    let mut without_parts = serde_json::to_value(request(vec![asset("a.bin", PART_BYTES + 1)])).unwrap();
    without_parts["cdn_blobs"][0].as_object_mut().unwrap().remove("parts_sha256");
    let mut input = strict_json::<UploadRequest>(&serde_json::to_vec(&without_parts).unwrap()).unwrap();
    assert!(prepare(&mut input).is_err());
}

#[test]
fn checksum_mode_changes_transfer_evidence_but_not_asset_identity_or_manifest() {
    let mut checked = request(vec![asset("a.bin", PART_BYTES + 1)]);
    let signed = prepare(&mut checked).unwrap();
    let mut unchecked = checked.clone();
    unchecked.checksum = false;
    assert!(prepare(&mut unchecked).is_err());
    unchecked.cdn_blobs[0].sha256 = None;
    assert!(prepare(&mut unchecked).is_err());
    unchecked.cdn_blobs[0].parts_sha256.clear();
    let plain = prepare(&mut unchecked).unwrap();
    assert_eq!(signed.cdn_blobs[0].entry_id, plain.cdn_blobs[0].entry_id);
    assert_eq!(signed.manifest, plain.manifest);
    assert_ne!(inventory_digest(&signed), inventory_digest(&plain));
    let mut inserted = unchecked.clone();
    let mut earlier = unchecked.cdn_blobs[0].clone();
    earlier.path = "0.bin".into();
    inserted.cdn_blobs.push(earlier);
    let shifted = prepare(&mut inserted).unwrap();
    assert_eq!(plain.cdn_blobs[0].entry_id, shifted.cdn_blobs[1].entry_id);
    assert_ne!(shifted.cdn_blobs[0].entry_id, shifted.cdn_blobs[1].entry_id);
    let mut toggled = plain.clone();
    toggled.checksum = true;
    assert_ne!(inventory_digest(&plain), inventory_digest(&toggled));

    for (input, inventory, checksum) in [(checked, signed, true), (unchecked, plain, false)] {
        let request_wire = serde_json::to_value(input).unwrap();
        let inventory_wire = serde_json::to_value(&inventory).unwrap();
        for wire in [&request_wire, &inventory_wire] {
            assert_eq!(wire["checksum"], checksum);
            let blob = &wire["cdn_blobs"][0];
            assert_eq!(blob.get("sha256").is_some(), checksum);
            assert_eq!(blob.get("parts_sha256").is_some(), checksum);
        }
        assert!(request_wire["cdn_blobs"][0].get("entry_id").is_none());
        let blob = &inventory.cdn_blobs[0];
        assert_eq!(blob.part(0).unwrap().0, PART_BYTES);
        assert_eq!(blob.part(1).unwrap().0, 1);
        assert_eq!(blob.part(1).unwrap().1.is_some(), checksum);
        assert!(blob.part(2).is_none());
    }
}
