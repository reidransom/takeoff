use super::*;
use std::os::unix::fs::symlink;

fn golden(revision: &str) -> &'static str {
    match revision {
        "A" => include_str!("../../fixtures/website/inventory-A.json"),
        "B" => include_str!("../../fixtures/website/inventory-B.json"),
        "rename" => include_str!("../../fixtures/website/inventory-rename.json"),
        _ => unreachable!(),
    }
}
fn small_tree(root: &Path, revision: &str) {
    fs::create_dir_all(root).unwrap();
    for (path, bytes) in contents(revision).unwrap() {
        if !path.ends_with(".bin") {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
    }
}
#[test]
fn exact_revision_bytes_inventories_and_canonical_json() {
    let temp = tempfile::tempdir().unwrap();
    for revision in ["A", "B", "rename"] {
        let files = contents(revision).unwrap();
        let actual = inventory(&files);
        let expected: Value = serde_json::from_str(golden(revision)).unwrap();
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            expected["files"],
            "{revision}"
        );
        assert_eq!(files.len(), 24);
        for (path, label, size) in [
            (
                "assets/boundaries/site-exact-16m.bin",
                "takeoff-site-boundary",
                LIMIT,
            ),
            ("assets/cdn/exact-16m.bin", "takeoff-cdn-boundary", LIMIT),
            (
                "assets/cdn/multipart.bin",
                if revision == "A" {
                    "takeoff-multipart-A"
                } else {
                    "takeoff-multipart-B"
                },
                LIMIT + 1,
            ),
        ] {
            let block = format!("{label}\n").into_bytes();
            let bytes = &files[path];
            assert_eq!(bytes.len(), size);
            for chunk in bytes.chunks(block.len()) {
                assert_eq!(chunk, &block[..chunk.len()]);
            }
        }
        assert_eq!(
            actual["assets/cdn/small.bin"],
            actual["assets/cdn/aliases/small.bin"]
        );
        assert_eq!(
            actual["assets/cdn/small.bin"],
            actual["assets/cdn/renamed-small.bin"]
        );
        assert_eq!(actual["assets/site/empty.txt"]["size"], 0);
        let duplicate = if revision == "rename" {
            "assets/site/duplicate-renamed.txt"
        } else {
            "assets/site/duplicate-b.txt"
        };
        assert_eq!(actual["assets/site/duplicate-a.txt"], actual[duplicate]);
        let output = temp.path().join(format!("{revision}.json"));
        write_json(
            &output,
            &json!({"revision":revision,"cdn_prefix":CDN_PREFIX,"files":actual}),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(output).unwrap(), golden(revision));
    }
}
fn unquote(url: &str) -> String {
    let mut bytes = Vec::new();
    let mut cursor = url.as_bytes().iter().copied();
    while let Some(byte) = cursor.next() {
        if byte == b'%' {
            let hex = [cursor.next().unwrap(), cursor.next().unwrap()];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap());
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).unwrap()
}
// The fixture uses a deliberately tiny SVG/XML vocabulary: no declarations,
// entities, comments, CDATA, or mixed quoting. Parse every tag and attribute,
// rather than merely checking a suffix, and require a balanced namespace root.
fn svg_document(text: &str) {
    let mut remaining = text.trim();
    let mut stack = Vec::new();
    let mut root_seen = false;
    while !remaining.is_empty() {
        let start = remaining.find('<').unwrap();
        assert!(!remaining[..start].contains(['&', '>']));
        remaining = &remaining[start + 1..];
        let end = remaining.find('>').unwrap();
        let tag = &remaining[..end];
        remaining = &remaining[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(stack.pop(), Some(name));
            continue;
        }
        let self_closing = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let name_end = tag.find(char::is_whitespace).unwrap_or(tag.len());
        let name = &tag[..name_end];
        assert!(!name.is_empty());
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric()));
        let mut attrs = tag[name_end..].trim();
        let mut names = BTreeSet::new();
        let mut xmlns = None;
        while !attrs.is_empty() {
            let equal = attrs.find('=').unwrap();
            let key = attrs[..equal].trim();
            assert!(names.insert(key));
            assert!(key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
            attrs = &attrs[equal + 1..];
            assert!(attrs.starts_with('"'));
            attrs = &attrs[1..];
            let close = attrs.find('"').unwrap();
            let value = &attrs[..close];
            assert!(!value.contains(['<', '&']));
            if key == "xmlns" {
                xmlns = Some(value);
            }
            attrs = attrs[close + 1..].trim();
        }
        if !root_seen {
            assert_eq!(name, "svg");
            assert_eq!(xmlns, Some("http://www.w3.org/2000/svg"));
            root_seen = true;
        } else {
            assert!(!stack.is_empty());
        }
        if !self_closing {
            stack.push(name);
        }
    }
    assert!(root_seen);
    assert!(stack.is_empty());
}
#[test]
fn html_links_encoded_existing_site_local_and_json_svg_valid() {
    for revision in ["A", "B", "rename"] {
        let files = contents(revision).unwrap();
        for (path, bytes) in &files {
            if path.ends_with(".json") {
                serde_json::from_slice::<Value>(bytes).unwrap();
            }
            if path.ends_with(".svg") {
                svg_document(std::str::from_utf8(bytes).unwrap());
            }
            if !path.ends_with(".html") {
                continue;
            }
            let text = std::str::from_utf8(bytes).unwrap();
            let mut links = 0;
            for attribute in ["href=\"", "src=\""] {
                for tail in text.split(attribute).skip(1) {
                    let url = tail.split('"').next().unwrap();
                    assert!(!url.contains("://"));
                    let decoded = unquote(url);
                    assert_eq!(encode(&decoded), url, "{path}: {url}");
                    let mut target = Path::new(path).parent().unwrap().to_path_buf();
                    for component in Path::new(&decoded).components() {
                        match component {
                            Component::ParentDir => {
                                assert!(target.pop());
                            }
                            Component::Normal(part) => target.push(part),
                            _ => panic!("nonlocal link"),
                        }
                    }
                    let target = target.to_str().unwrap();
                    assert!(files.contains_key(target), "{path}: {url}");
                    assert!(!target.starts_with(CDN_PREFIX));
                    links += 1;
                }
            }
            assert!(links >= 7);
        }
    }
}
#[test]
fn generated_tree_replacement_transitions_and_rename_reuse() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("public");
    let output = temp.path().join("inventory.json");
    let mut previous = Inventory::new();
    for revision in ["A", "B", "rename", "A", "A"] {
        let result = generate(&root, revision, &output).unwrap();
        assert_eq!(result, reference_inventory(revision));
        assert_eq!(scan(&root).unwrap().0, result);
        assert!(fs::read_dir(&root).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with('.')));
        if revision == "B" {
            let changed: BTreeSet<_> = result
                .iter()
                .filter(|(path, item)| previous.get(*path).is_some_and(|old| old != *item))
                .map(|(path, _)| path.as_str())
                .collect();
            assert_eq!(
                changed,
                BTreeSet::from([
                    "index.html",
                    "assets/site/data.json",
                    "downloads.html",
                    "assets/cdn/small.bin",
                    "assets/cdn/aliases/small.bin",
                    "assets/cdn/renamed-small.bin",
                    "assets/cdn/multipart.bin"
                ])
            );
            assert!(!result.contains_key("obsolete.html"));
            assert!(result.contains_key("new.html"));
        }
        if revision == "rename" {
            assert_eq!(
                result["assets/site/duplicate-renamed.txt"],
                previous["assets/site/duplicate-b.txt"]
            );
            assert!(!result.contains_key("assets/site/duplicate-b.txt"));
        }
        previous = result;
    }
    assert_eq!(
        fs::read_dir(temp.path()).unwrap().count(),
        2,
        "replacement scratch directories leaked"
    );
}
#[test]
fn pristine_checkout_adoption_requires_every_small_file_and_all_or_no_binaries() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("public");
    let output = temp.path().join("inventory.json");
    for revision in ["A", "B", "rename"] {
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        small_tree(&root, revision);
        check_owned(&root).unwrap();
        assert_eq!(
            generate(&root, revision, &output).unwrap(),
            reference_inventory(revision)
        );
    }
    fs::remove_file(root.join("assets/cdn/small.bin")).unwrap();
    assert!(generate(&root, "A", &output).is_err());
    fs::remove_dir_all(&root).unwrap();
    small_tree(&root, "A");
    fs::remove_file(root.join("about.html")).unwrap();
    assert!(generate(&root, "A", &output).is_err());
    let empty = temp.path().join("empty");
    fs::create_dir(&empty).unwrap();
    assert!(generate(&empty, "A", &output).is_err());
}
#[test]
fn refuses_edits_unowned_entries_special_files_and_inventory_overlap_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("public");
    let output = temp.path().join("inventory.json");
    small_tree(&root, "A");
    let index = root.join("index.html");
    let original = fs::read(&index).unwrap();
    fs::write(&index, b"user edit").unwrap();
    assert!(generate(&root, "B", &output).is_err());
    assert_eq!(fs::read(&index).unwrap(), b"user edit");
    assert!(!output.exists());
    fs::write(&index, original).unwrap();
    for name in [
        "private-token.txt",
        "unexpected-directory",
        "assets/site/unexpected-directory",
    ] {
        let path = root.join(name);
        if name.ends_with("directory") {
            fs::create_dir(&path).unwrap();
        } else {
            fs::write(&path, b"keep").unwrap();
        }
        assert!(generate(&root, "A", &output).is_err());
        assert!(path.exists());
        if path.is_dir() {
            fs::remove_dir(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }
    for inventory_path in [
        root.clone(),
        root.join("inventory.json"),
        temp.path().to_path_buf(),
    ] {
        assert!(generate(&root, "A", &inventory_path).is_err());
    }
    let root_file = temp.path().join("file");
    fs::write(&root_file, b"keep").unwrap();
    assert!(generate(&root_file, "A", &output).is_err());
    assert_eq!(fs::read(root_file).unwrap(), b"keep");
    let fifo = root.join("pipe");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(generate(&root, "A", &output).is_err());
    assert!(fs::symlink_metadata(fifo).is_ok());
}
#[test]
fn rejects_destination_inventory_and_nested_symlinks_including_dangling_ancestors() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("public");
    let output = temp.path().join("inventory.json");
    small_tree(&root, "A");
    let link = temp.path().join("linked");
    symlink(&root, &link).unwrap();
    for destination in [
        link.clone(),
        link.join("child"),
        link.join("..").join("another"),
    ] {
        assert!(generate(&destination, "A", &output).is_err());
    }
    let dangling = temp.path().join("dangling");
    symlink(temp.path().join("absent"), &dangling).unwrap();
    assert!(generate(&dangling, "A", &output).is_err());
    assert!(generate(&dangling.join("child"), "A", &output).is_err());
    assert!(generate(&root, "A", &link.join("inventory.json")).is_err());
    assert!(generate(&root, "A", &dangling.join("inventory.json")).is_err());
    symlink(temp.path().join("outside"), &output).unwrap();
    assert!(generate(&root, "A", &output).is_err());
    fs::remove_file(&output).unwrap();
    let nested = root.join("assets/site/link");
    symlink(&output, &nested).unwrap();
    assert!(generate(&root, "A", &output).is_err());
    assert!(fs::symlink_metadata(nested)
        .unwrap()
        .file_type()
        .is_symlink());
}
#[test]
fn shared_assertions_check_mime_hashes_and_canonical_aliases() {
    let expected = reference_inventory("A");
    let bytes = b"Identical site bytes, distinct paths.\n";
    check_bytes(
        "assets/site/duplicate-a.txt",
        bytes,
        &expected["assets/site/duplicate-a.txt"],
        "text/plain; charset=utf-8",
    )
    .unwrap();
    assert!(check_bytes(
        "assets/site/duplicate-a.txt",
        bytes,
        &expected["assets/site/duplicate-a.txt"],
        "application/octet-stream"
    )
    .is_err());
    assert!(check_bytes(
        "assets/site/duplicate-a.txt",
        b"wrong",
        &expected["assets/site/duplicate-a.txt"],
        "text/plain"
    )
    .is_err());
    let assets:Vec<_>=expected.iter().filter(|(_,item)|item["route"]=="cdn").map(|(path,item)|json!({"path":path,"key":format!("{}-{}",item["sha256"].as_str().unwrap(),Path::new(path).file_name().unwrap().to_string_lossy()),"url":"http://127.0.0.1/canonical"})).collect();
    check_assets(&expected, &assets).unwrap();
    let mut broken = assets.clone();
    broken[0]["key"] = json!("different");
    assert!(check_assets(&expected, &broken).is_err());
    assert!(check_assets(&expected, &assets[..4]).is_err());
}
