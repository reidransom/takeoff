//! Deterministic public fixture and reusable inventory/HTTP assertions.
use crate::Result;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

pub mod attached;
pub mod local;
pub mod publication;
#[cfg(test)]
mod tests;
pub const LIMIT: usize = 16 * 1024 * 1024;
pub const CDN_PREFIX: &str = "assets/cdn/";
pub type Files = BTreeMap<String, Vec<u8>>;
pub type Inventory = BTreeMap<String, Value>;
pub fn repo() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(root) = cwd
            .ancestors()
            .find(|path| path.join("crates/xtask/Cargo.toml").is_file())
        {
            return root.to_path_buf();
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
pub fn require(ok: bool, message: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(message.into().into())
    }
}
pub fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn payload(label: &str, size: usize) -> Vec<u8> {
    let block = format!("{label}\n").into_bytes();
    let mut result = vec![0; size];
    for chunk in result.chunks_mut(block.len()) {
        chunk.copy_from_slice(&block[..chunk.len()]);
    }
    result
}
pub fn encode(path: &str) -> String {
    let mut out = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
fn page(title: &str, body: &str, revision: &str, nested: bool) -> Vec<u8> {
    let prefix = if nested { "../" } else { "" };
    let nav = [
        ("index.html", "Home"),
        ("about.html", "About"),
        ("docs/index.html", "Docs"),
        ("downloads.html", "Downloads"),
    ]
    .map(|(path, name)| format!("<a href=\"{prefix}{path}\">{name}</a>"))
    .join(" · ");
    format!("<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{title} — Takeoff fixture</title><link rel=\"icon\" href=\"{prefix}favicon.svg\" type=\"image/svg+xml\">\n<link rel=\"stylesheet\" href=\"{prefix}assets/site/style.css\"><script defer src=\"{prefix}assets/site/app.js\"></script></head>\n<body><header><img src=\"{prefix}assets/site/logo.svg\" alt=\"Takeoff paper plane\" width=\"96\" height=\"64\">\n<p class=\"revision\">Fixture revision {revision}</p><nav aria-label=\"Main\">{nav}</nav></header>\n<main><h1>{title}</h1>{body}</main><footer>Local deterministic deployment fixture. No external dependencies.</footer></body></html>\n").into_bytes()
}
fn commas(n: usize) -> String {
    let text = n.to_string();
    text.chars()
        .enumerate()
        .map(|(i, c)| {
            if i > 0 && (text.len() - i).is_multiple_of(3) {
                format!(",{c}")
            } else {
                c.to_string()
            }
        })
        .collect()
}
pub fn contents(revision: &str) -> Result<Files> {
    require(["A", "B", "rename"].contains(&revision), "unknown revision")?;
    let changed = revision != "A";
    let mark = if changed { "B" } else { "A" };
    let mut files = Files::new();
    for (path, label, size) in [
        (
            "assets/boundaries/site-exact-16m.bin",
            "takeoff-site-boundary".to_owned(),
            LIMIT,
        ),
        (
            "assets/cdn/exact-16m.bin",
            "takeoff-cdn-boundary".to_owned(),
            LIMIT,
        ),
        (
            "assets/cdn/multipart.bin",
            format!("takeoff-multipart-{mark}"),
            LIMIT + 1,
        ),
        (
            "assets/cdn/small.bin",
            format!("takeoff-cdn-small-{mark}"),
            1024,
        ),
        (
            "assets/cdn/aliases/small.bin",
            format!("takeoff-cdn-small-{mark}"),
            1024,
        ),
        (
            "assets/cdn/renamed-small.bin",
            format!("takeoff-cdn-small-{mark}"),
            1024,
        ),
    ] {
        files.insert(path.into(), payload(&label, size));
    }
    for (path, data) in [
        ("assets/site/empty.txt", ""),
        ("assets/site/duplicate-a.txt", "Identical site bytes, distinct paths.\n"),
        ("assets/site/duplicate-b.txt", "Identical site bytes, distinct paths.\n"),
        ("assets/site/names/café 100%.txt", "UTF-8 café, a space, and a literal percent.\n"),
        ("assets/site/names/MixedCase.txt", "Case is preserved.\n"),
        ("release.json", "{\"kind\":\"ordinary-public-content\",\"name\":\"Takeoff fixture\"}\n"),
        ("robots.txt", "User-agent: *\nDisallow: /\n"),
        ("favicon.svg", "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 32 32\"><rect width=\"32\" height=\"32\" rx=\"6\" fill=\"#123b53\"/><path d=\"M5 16 27 5 19 27 15 18Z\" fill=\"#fff\"/></svg>\n"),
        ("assets/site/logo.svg", "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 96 64\" role=\"img\"><title>Takeoff paper plane</title><rect width=\"96\" height=\"64\" rx=\"12\" fill=\"#123b53\"/><path d=\"M12 32 82 9 59 55 46 37Z\" fill=\"#fff\"/><path d=\"m46 37 36-28\" stroke=\"#68c9df\" stroke-width=\"3\"/></svg>\n"),
        ("assets/site/style.css", "body{max-width:58rem;margin:2rem auto;padding:0 1rem;font:1.05rem/1.6 system-ui,sans-serif;color:#163448;background:#f5f9fb}a{color:#075f83}header,footer{padding:1rem 0}nav{margin:1rem 0}.revision{font-weight:700;border-left:5px solid #075f83;padding-left:.8rem}table{border-collapse:collapse;width:100%}th,td{border:1px solid #9db4c1;padding:.5rem;text-align:left;overflow-wrap:anywhere}code{font-size:.9em}footer{margin-top:2rem;border-top:1px solid #9db4c1}.table-scroll{overflow-x:auto}\n"),
        ("assets/site/app.js", "\"use strict\";\n// Optional enhancement; all content and links are already in HTML.\ndocument.documentElement.dataset.enhanced = \"true\";\n"),
    ] { files.insert(path.into(), data.as_bytes().to_vec()); }
    files.insert(
        "assets/site/data.json".into(),
        format!("{{\"revision\": \"{mark}\", \"values\": [1, 2, 3]}}\n").into_bytes(),
    );
    files.insert("index.html".into(), page("Takeoff deployment laboratory", &format!("<p>This is revision {mark}: {}.</p><p>Use this small site to inspect ordinary pages, exact upload boundaries, duplicate content, and encoded paths. All navigation works without JavaScript.</p><p>Read the <a href=\"docs/details.html\">fixture details</a> or inspect ordinary <a href=\"release.json\">public JSON</a>.</p>", if changed { "updated content" } else { "the initial release" }), mark, false));
    files.insert("about.html".into(), page("About this fixture", "<p>A readable, framework-free website for repeatable local deployment checks. It has no application backend, remote fonts, analytics, or external images.</p><p>Files under <code>assets/cdn/</code> are routed separately. Takeoff does not rewrite page references.</p>", "A", false));
    files.insert("docs/index.html".into(), page("Fixture documentation", "<p>This nested page shares local styling and navigation.</p><p><a href=\"details.html\">Details in this directory</a> · <a href=\"../downloads.html\">Ordinary downloads</a></p>", "A", true));
    files.insert("docs/details.html".into(), page("Boundary and routing details", "<p>Site files stop at 16,777,216 bytes. CDN files at that size use a single PUT; 16,777,217 bytes uses two multipart parts.</p><p>CDN URLs come from the deployment manifest, not from their original source paths.</p><p><a href=\"index.html\">Back to nested documentation</a></p>", "A", true));
    let mut downloads = [
        "assets/site/empty.txt",
        "assets/site/duplicate-a.txt",
        "assets/site/duplicate-b.txt",
        "assets/site/names/café 100%.txt",
        "assets/site/names/MixedCase.txt",
        "assets/site/data.json",
        "assets/boundaries/site-exact-16m.bin",
    ];
    if revision == "rename" {
        let bytes = files.remove("assets/site/duplicate-b.txt").unwrap();
        files.insert("assets/site/duplicate-renamed.txt".into(), bytes);
        downloads[2] = "assets/site/duplicate-renamed.txt";
    }
    let rows: String = downloads
        .iter()
        .map(|path| {
            format!(
                "<tr><td><a href=\"{}\">{path}</a></td><td>{}</td></tr>",
                encode(path),
                commas(files[*path].len())
            )
        })
        .collect();
    let cdn_rows: String = files
        .iter()
        .filter(|(path, _)| path.starts_with(CDN_PREFIX))
        .map(|(path, data)| {
            format!(
                "<tr><td><code>{path}</code></td><td>{}</td><td><code>{}</code></td></tr>",
                commas(data.len()),
                digest(data)
            )
        })
        .collect();
    files.insert("downloads.html".into(), page("Downloads and content boundaries", &format!("<h2>Ordinary site downloads</h2><table><tr><th>File</th><th>Bytes</th></tr>{rows}</table><h2>CDN inventory (not source-path links)</h2><p>Use the canonical URLs returned by the deployment manifest. The two small.bin paths share bytes and basename; renamed-small.bin shares bytes but has a different basename/key. Multipart uploads send whole parts, not binary deltas.</p><div class=\"table-scroll\"><table><tr><th>Source path</th><th>Bytes</th><th>SHA-256</th></tr>{cdn_rows}</table></div>"), "A", false));
    if changed {
        files.insert(
            "new.html".into(),
            page(
                "New in revision B",
                "<p>This page was added in revision B.</p>",
                "B",
                false,
            ),
        );
    } else {
        files.insert(
            "obsolete.html".into(),
            page(
                "Revision A only",
                "<p>This page is intentionally removed in revision B.</p>",
                "A",
                false,
            ),
        );
    }
    Ok(files)
}
pub fn inventory(files: &Files) -> Inventory {
    files.iter().map(|(path,data)| (path.clone(), json!({"size":data.len(), "sha256":digest(data), "route":if path.starts_with(CDN_PREFIX) {"cdn"} else {"site"}}))).collect()
}
pub fn safe_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    // Inspect before lexical normalization too: link/../target must not hide a link.
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
        if let Ok(metadata) = fs::symlink_metadata(&normalized) {
            require(
                !metadata.file_type().is_symlink(),
                format!("symlinked destination: {}", normalized.display()),
            )?;
        }
    }
    Ok(normalized)
}
pub fn outside(path: &Path, public: &Path) -> Result<PathBuf> {
    let path = safe_path(path)?;
    let public = safe_path(public)?;
    require(
        !path.starts_with(&public) && !public.starts_with(&path),
        "inventory/evidence must be outside and cannot contain the public fixture",
    )?;
    Ok(path)
}
pub fn write_json(path: &Path, value: &Value) -> Result<()> {
    let path = safe_path(path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        require(metadata.is_file(), "JSON output must be a regular file")?;
    }
    // Match Python's canonical indent=2, sort_keys=True, ensure_ascii=True output.
    let text = serde_json::to_string_pretty(value)?;
    let mut ascii = String::with_capacity(text.len() + 1);
    for character in text.chars() {
        if character.is_ascii() {
            ascii.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                ascii.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    ascii.push('\n');
    fs::write(path, ascii)?;
    Ok(())
}
pub fn scan(root: &Path) -> Result<(Inventory, BTreeSet<String>)> {
    require(
        fs::symlink_metadata(root)?.is_dir(),
        "fixture destination must be a directory",
    )?;
    fn walk(
        root: &Path,
        dir: &Path,
        files: &mut Inventory,
        dirs: &mut BTreeSet<String>,
    ) -> Result<()> {
        for item in fs::read_dir(dir)? {
            let path = item?.path();
            let metadata = fs::symlink_metadata(&path)?;
            let name = path
                .strip_prefix(root)?
                .to_str()
                .ok_or("non UTF-8 fixture path")?
                .to_owned();
            if metadata.is_dir() {
                dirs.insert(name);
                walk(root, &path, files, dirs)?;
            } else {
                require(
                    metadata.is_file(),
                    format!("nonregular fixture entry: {}", path.display()),
                )?;
                let mut file = fs::File::open(&path)?;
                let mut hash = Sha256::new();
                let mut buffer = [0; 65536];
                loop {
                    let n = file.read(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    hash.update(&buffer[..n]);
                }
                files.insert(name.clone(), json!({"size":metadata.len(),"sha256":format!("{:x}",hash.finalize()),"route":if name.starts_with(CDN_PREFIX) {"cdn"} else {"site"}}));
            }
        }
        Ok(())
    }
    let mut files = Inventory::new();
    let mut dirs = BTreeSet::new();
    walk(root, root, &mut files, &mut dirs)?;
    Ok((files, dirs))
}
fn reference_inventory(revision: &str) -> Inventory {
    let text = match revision {
        "A" => include_str!("../fixtures/website/inventory-A.json"),
        "B" => include_str!("../fixtures/website/inventory-B.json"),
        "rename" => include_str!("../fixtures/website/inventory-rename.json"),
        _ => unreachable!("known revision"),
    };
    serde_json::from_value(
        serde_json::from_str::<Value>(text).expect("checked-in inventory JSON")["files"].clone(),
    )
    .expect("checked-in inventory schema")
}
pub fn check_owned(root: &Path) -> Result<()> {
    let (actual, dirs) = scan(root)?;
    for revision in ["A", "B", "rename"] {
        let expected = reference_inventory(revision);
        let allowed: BTreeSet<_> = expected
            .keys()
            .flat_map(|path| {
                Path::new(path)
                    .ancestors()
                    .skip(1)
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .collect();
        if dirs.is_subset(&allowed)
            && (actual == expected
                || actual
                    == expected
                        .into_iter()
                        .filter(|(path, _)| !path.ends_with(".bin"))
                        .collect())
        {
            return Ok(());
        }
    }
    Err(
        "refusing unowned or modified fixture; preserve edits and choose a fresh destination"
            .into(),
    )
}
pub fn generate(destination: &Path, revision: &str, inventory_path: &Path) -> Result<Inventory> {
    let destination = safe_path(destination)?;
    let inventory_path = outside(inventory_path, &destination)?;
    if let Ok(metadata) = fs::symlink_metadata(&inventory_path) {
        require(metadata.is_file(), "inventory must be a regular file")?;
    }
    require(["A", "B", "rename"].contains(&revision), "unknown revision")?;
    if destination.exists() {
        check_owned(&destination)?;
    }
    let files = contents(revision)?;
    let parent = destination.parent().ok_or("destination has no parent")?;
    fs::create_dir_all(parent)?;
    let temporary = tempfile::Builder::new()
        .prefix(".takeoff-fixture-")
        .tempdir_in(parent)?;
    let new = temporary.path().join("new");
    fs::create_dir(&new)?;
    for (path, data) in &files {
        let target = new.join(path);
        fs::create_dir_all(target.parent().unwrap())?;
        fs::write(target, data)?;
    }
    let old = temporary.path().join("old");
    if destination.exists() {
        fs::rename(&destination, &old)?;
    }
    if let Err(error) = fs::rename(&new, &destination) {
        if old.exists() {
            if let Err(restore) = fs::rename(&old, &destination) {
                let kept = temporary.keep();
                return Err(format!("replacement failed: {error}; restore failed: {restore}; prior tree retained at {}",kept.join("old").display()).into());
            }
        }
        return Err(error.into());
    }
    let result = inventory(&files);
    write_json(
        &inventory_path,
        &json!({"revision":revision,"cdn_prefix":CDN_PREFIX,"files":result}),
    )?;
    Ok(result)
}
pub fn generate_command(destination: &Path, revision: &str, inventory_path: &Path) -> Result<()> {
    let files = generate(destination, revision, inventory_path)?;
    println!(
        "Generated {revision}: {} files, {} bytes; inventory: {}",
        files.len(),
        files
            .values()
            .map(|v| v["size"].as_u64().unwrap())
            .sum::<u64>(),
        inventory_path.display()
    );
    Ok(())
}
/// Shared consumer-visible MIME policy, including JavaScript MIME variants.
pub fn mime(path: &str) -> Option<&'static str> {
    match Path::new(path).extension()?.to_str()? {
        "html" => Some("text/html"),
        "css" => Some("text/css"),
        "js" => Some("javascript"),
        "svg" => Some("image/svg+xml"),
        "json" => Some("application/json"),
        "txt" => Some("text/plain"),
        "bin" => Some("application/octet-stream"),
        _ => None,
    }
}
pub fn check_payload(path: &str, data: &[u8], item: &Value) -> Result<()> {
    require(
        item["size"].as_u64() == Some(data.len() as u64)
            && item["sha256"].as_str() == Some(&digest(data)),
        format!("length/hash mismatch: {path}"),
    )
}
pub fn check_bytes(path: &str, data: &[u8], item: &Value, content_type: &str) -> Result<()> {
    check_payload(path, data, item)?;
    if let Some(expected) = mime(path) {
        require(
            content_type.contains(expected),
            format!("MIME mismatch for {path}: {content_type}"),
        )?;
    }
    Ok(())
}
/// Full published-edge assertions for later native lifecycle runners. Canonical CDN URLs
/// are supplied by the service; authentication is only attached to site requests.
#[allow(dead_code)]
pub fn check_http(
    client: &reqwest::blocking::Client,
    origin: &str,
    headers: &reqwest::header::HeaderMap,
    expected: &Inventory,
    assets: &[Value],
) -> Result<Vec<Value>> {
    let mut checked = Vec::new();
    let mut fetch = |path: &str,
                     entry: Option<&Value>,
                     url: Option<&str>,
                     status: u16,
                     route: &str|
     -> Result<Vec<u8>> {
        let target = url
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}/{}", origin.trim_end_matches('/'), encode(path)));
        let response = client
            .get(target)
            .headers(if url.is_some() {
                reqwest::header::HeaderMap::new()
            } else {
                headers.clone()
            })
            .send()?;
        require(
            response.status().as_u16() == status,
            format!("unexpected HTTP status for {path}: {}", response.status()),
        )?;
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let data = response.bytes()?.to_vec();
        let mut record = json!({"path":path,"route":route,"status":status});
        if let Some(item) = entry {
            check_bytes(path, &data, item, &content_type)?;
            record["bytes"] = json!(data.len());
            record["sha256"] = json!(digest(&data));
            record["content_type"] = json!(content_type);
        }
        checked.push(record);
        Ok(data)
    };
    for (path, item) in expected {
        if item["route"] == "cdn" {
            fetch(path, None, None, 404, "site")?;
        } else {
            fetch(path, Some(item), None, 200, "site")?;
        }
    }
    fetch("", Some(&expected["index.html"]), None, 200, "site")?;
    for path in [
        "obsolete.html",
        "new.html",
        "assets/site/duplicate-b.txt",
        "assets/site/duplicate-renamed.txt",
    ] {
        if !expected.contains_key(path) {
            fetch(path, None, None, 404, "site")?;
        }
    }
    for path in [
        "public/index.html",
        "project.toml",
        "_emails/secret.txt",
        "staging/release.json",
        "inventory-A.json",
        "evidence.json",
        "fixture.json",
        "token",
    ] {
        fetch(path, None, None, 404, "site")?;
    }
    require(
        serde_json::from_slice::<Value>(&fetch("release.json", None, None, 200, "site")?)?
            == json!({"kind":"ordinary-public-content","name":"Takeoff fixture"}),
        "public release.json mismatch",
    )?;
    check_assets(expected, assets)?;
    for asset in assets {
        let path = asset["path"].as_str().ok_or("asset path missing")?;
        fetch(
            path,
            Some(&expected[path]),
            Some(asset["url"].as_str().ok_or("asset URL missing")?),
            200,
            "cdn",
        )?;
    }
    Ok(checked)
}
pub fn check_assets(expected: &Inventory, assets: &[Value]) -> Result<()> {
    let paths: BTreeSet<_> = assets.iter().filter_map(|a| a["path"].as_str()).collect();
    let wanted: BTreeSet<_> = expected
        .iter()
        .filter(|(_, v)| v["route"] == "cdn")
        .map(|(p, _)| p.as_str())
        .collect();
    require(
        assets.len() == 5 && paths == wanted,
        "CDN associations mismatch",
    )?;
    let by_path: BTreeMap<_, _> = assets
        .iter()
        .map(|a| (a["path"].as_str().unwrap(), a))
        .collect();
    require(
        by_path["assets/cdn/small.bin"]["key"] == by_path["assets/cdn/aliases/small.bin"]["key"]
            && by_path["assets/cdn/small.bin"]["key"]
                != by_path["assets/cdn/renamed-small.bin"]["key"],
        "CDN alias key mismatch",
    )?;
    require(
        assets
            .iter()
            .map(|a| a["key"].to_string())
            .collect::<BTreeSet<_>>()
            .len()
            == 4,
        "expected four CDN keys",
    )
}
