//! Explicit cross-repository contract: build cdnware locally, then run with
//! CDNWARE_BIN=/absolute/path/to/cdnware cargo test -p deploy-core --test cdnware_contract -- --ignored
use deploy_core::{
    boundary::{StoragePolicy, UploadRequest},
    encode_path,
    transfer::{prepare_inventory, AssetUpload, Inventory},
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path, process::Command};

const HTML: &str = r#"<link href="/static/input/main.css#sheet"><script src="/static/input/app.js"></script><img src="/static/input/caf%C3%A9%20100%25%2B.svg#icon"><a href="/static/input/LICENSE">license</a><a href="/static/input/keep.map">map</a><script src="https://unapproved.invalid/remote.js"></script>"#;

fn write(root: &Path, path: &str, bytes: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn prepare(binary: &std::ffi::OsStr, root: &Path, target: &str) -> BTreeMap<String, String> {
    let output = Command::new(binary)
        .args(["--project"])
        .arg(root.join("project.toml"))
        .args(["--target", target])
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn inventory(root: &Path, environment: &str, bucket_key_prefix: Option<&str>) -> Inventory {
    let mut request = UploadRequest {
        version: 1,
        branch: "main".into(),
        checksum: false,
        files: vec![],
        cdn_blobs: fs::read_dir(root.join("static/revised"))
            .unwrap()
            .map(|file| {
                let file = file.unwrap();
                let bytes = fs::read(file.path()).unwrap();
                let name = file.file_name().into_string().unwrap();
                // Local names must not contain the full publisher digest.
                assert!(!name.contains(&format!("{:x}", Sha256::digest(&bytes))));
                AssetUpload {
                    path: format!("static/revised/{name}"),
                    size: bytes.len() as u64,
                    sha256: None,
                    content_type: "application/octet-stream".into(),
                    parts_sha256: vec![],
                }
            })
            .collect(),
    };
    prepare_inventory(
        "example",
        "00000000-0000-4000-8000-000000000004",
        &mut request,
        &StoragePolicy {
            environment: environment.into(),
            cdn_base_url: format!("https://cdn.example.invalid/example/{environment}/custom%20caf%C3%A9/"),
            bucket_key_prefix: bucket_key_prefix.map(str::to_owned),
        },
    )
    .unwrap()
}

fn assert_contract(root: &Path, environment: &str, manifest: &BTreeMap<String, String>) {
    let override_prefix = (environment == "dev").then_some("example/dev/storage only/");
    let inventory = inventory(root, environment, override_prefix);
    assert_eq!(manifest.len(), 6);
    assert!(!manifest.keys().any(|key| key.contains("_emails") || key.ends_with(".map")));
    let mut actual: Vec<_> = manifest.values().cloned().collect();
    actual.sort();
    actual.dedup();
    assert_eq!(actual, inventory.manifest.assets);
    let html = fs::read_to_string(root.join("index.html")).unwrap();
    for (source, suffix) in [("main.css", "#sheet"), ("app.js", ""), ("café 100%+.svg", "#icon"), ("LICENSE", "")] {
        assert!(html.contains(&format!("{}{}", manifest[&format!("/static/input/{source}")], suffix)), "{html}");
    }
    assert!(html.contains("/static/input/keep.map"));
    assert!(html.contains("https://unapproved.invalid/remote.js"));
    for blob in inventory.cdn_blobs {
        let basename = blob.path.rsplit('/').next().unwrap();
        let default_prefix = format!("example/{environment}/custom café/");
        assert_eq!(blob.key, format!("{}{basename}", override_prefix.unwrap_or(&default_prefix)));
        assert_eq!(blob.url, format!("https://cdn.example.invalid/{}{}", encode_path(&default_prefix), encode_path(basename)));
        let bytes = fs::read(root.join(&blob.path)).unwrap();
        assert_eq!(blob.size, bytes.len() as u64);
        assert!(blob.sha256.is_none());
        if blob.path.ends_with(".css") {
            let css = String::from_utf8(bytes).unwrap();
            if blob.path.contains("main.") {
                assert!(css.contains(&manifest["/static/input/nested/theme.css"]));
            } else {
                assert!(css.contains(&format!("{}#icon", manifest["/static/input/café 100%+.svg"])));
                assert!(css.contains("/static/input/keep.map"));
            }
        } else if blob.path.contains("app.") {
            assert!(String::from_utf8(bytes).unwrap().contains(&manifest["/static/input/helper.js"]));
        }
    }
}

#[test]
#[ignore = "cross-tool contract; set CDNWARE_BIN to a repository-local cdnware build"]
fn cdnware_final_bytes_match_takeoff_inventory() {
    let binary = std::env::var_os("CDNWARE_BIN").expect("set CDNWARE_BIN to a repository-local cdnware binary");
    let root = std::env::temp_dir().join(format!("takeoff-cdnware-contract-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }
    let _cleanup = Cleanup(root.clone());
    write(&root, "project.toml", r#"
[cdnware]
src = "static/input"
dest = "static/revised"
rev_exclude = ["**/*.map"]
[takeoff.default]
directory = "prod output"
cdn_base_url = "https://cdn.example.invalid/example/prod/custom café/"
[takeoff.dev]
directory = "dev output"
cdn_base_url = "https://cdn.example.invalid/example/dev/custom café/"
bucket_key_prefix = "example/dev/storage only/"
"#);
    for directory in ["dev output", "prod output"] {
        let site = root.join(directory);
        write(&site, "index.html", HTML);
        write(&site, "static/input/main.css", r#"@import "./nested/theme.css";"#);
        write(&site, "static/input/nested/theme.css", r#"a{background:url("../caf%C3%A9%20100%25%2B.svg#icon")}b{background:url("../keep.map")}"#);
        write(&site, "static/input/café 100%+.svg", "<svg>original</svg>");
        write(&site, "static/input/LICENSE", "no extension");
        write(&site, "static/input/app.js", r#"import "./helper.js";"#);
        write(&site, "static/input/helper.js", "export default 1;");
        write(&site, "static/input/keep.map", "same origin");
        write(&site, "static/input/_emails/secret.html", "never public");
        write(&site, "_emails/receipt.html", "private input");
    }
    let prod_root = root.join("prod output");
    let prod = prepare(&binary, &root, "default");
    assert_contract(&prod_root, "prod", &prod);
    let prod_html = fs::read(prod_root.join("index.html")).unwrap();
    let dev_root = root.join("dev output");
    let dev = prepare(&binary, &root, "dev");
    assert_contract(&dev_root, "dev", &dev);
    assert!(dev.values().all(|url| url.contains("/example/dev/") && !url.contains("/prod/")));
    assert!(prod.values().all(|url| url.contains("/example/prod/") && !url.contains("/dev/")));
    write(&dev_root, "static/input/café 100%+.svg", "<svg>changed</svg>");
    write(&dev_root, "index.html", HTML);
    let changed = prepare(&binary, &root, "dev");
    assert_contract(&dev_root, "dev", &changed);
    for source in ["café 100%+.svg", "nested/theme.css", "main.css"] {
        let key = format!("/static/input/{source}");
        assert_ne!(changed[&key], dev[&key]);
    }
    assert_eq!(changed["/static/input/LICENSE"], dev["/static/input/LICENSE"]);
    assert_eq!(fs::read(prod_root.join("index.html")).unwrap(), prod_html);
    assert_contract(&prod_root, "prod", &prod);
}
