//! Attach to an explicitly owned, already running Dash fixture. Never provision or reset it.
use super::*;
use reqwest::blocking::Client;
use std::{
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

const CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
const DEFERRED: &str = "Dash-internal readiness/provider diagnostics deferred, not verified";

pub struct Args {
    pub dash_root: PathBuf,
    pub dash_origin: String,
    pub descriptor: PathBuf,
    pub client: PathBuf,
    pub run_dir: PathBuf,
    pub evidence: PathBuf,
    pub preflight_only: bool,
}

fn array<'a>(value: &'a Value, field: &str) -> Result<&'a Vec<Value>> {
    value[field]
        .as_array()
        .ok_or_else(|| format!("missing/invalid {field} array").into())
}
fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing/invalid {field}").into())
}
fn number(value: &Value, field: &str) -> Result<u64> {
    value[field]
        .as_u64()
        .ok_or_else(|| format!("missing/invalid {field}").into())
}
fn generation(value: &Value) -> Result<u64> {
    number(&value["selection"], "generation")
}
fn next_generation(value: &Value) -> Result<u64> {
    generation(value)?
        .checked_add(1)
        .ok_or_else(|| "generation overflow".into())
}

fn private_text(path: &Path) -> Result<String> {
    let path = safe_path(path)?;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    require(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o7777 == 0o600,
        "private input must be owned regular mode 0600",
    )?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// Diagnostics need no URLs, even unsigned ones (paths can contain capabilities).
fn scrub(input: &str, token: &str) -> String {
    let input = if token.is_empty() {
        input.to_owned()
    } else {
        input.replace(token, "[REDACTED]")
    };
    let mut output = String::with_capacity(input.len());
    let lowercase = input.to_ascii_lowercase();
    let mut cursor = 0;
    while cursor < input.len() {
        let rest = &input[cursor..];
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let length = rest
                .find(|c: char| c.is_whitespace() || "\"'<>".contains(c))
                .unwrap_or(rest.len());
            output.push_str("[URL REDACTED]");
            cursor += length;
            continue;
        }
        let lower = &lowercase[cursor..];
        let boundary = cursor == 0
            || !input.as_bytes()[cursor - 1].is_ascii_alphanumeric()
                && !matches!(input.as_bytes()[cursor - 1], b'-' | b'_');
        let bearer = boundary
            && lower.starts_with("bearer")
            && rest.as_bytes().get(6).is_some_and(u8::is_ascii_whitespace);
        let key_end = if boundary {
            rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(rest.len())
        } else {
            0
        };
        let key = &lower[..key_end];
        let credential = boundary
            && (matches!(key, "authorization" | "secret" | "token") || key.starts_with("x-amz-"))
            && rest
                .as_bytes()
                .get(key_end)
                .is_some_and(|b| matches!(b, b'=' | b':'));
        if bearer || credential {
            let prefix = if bearer { 6 } else { key_end + 1 };
            let spaces = rest[prefix..].len() - rest[prefix..].trim_start().len();
            let start = prefix + spaces;
            let value = &rest[start..];
            let length = if let Some(quote @ ('"' | '\'')) = value.chars().next() {
                value[1..].find(quote).map_or(value.len(), |end| end + 2)
            } else if key == "authorization"
                && ["bearer ", "basic "]
                    .iter()
                    .any(|scheme| lower[start..].starts_with(scheme))
            {
                let scheme = value.find(char::is_whitespace).unwrap();
                let credential_start = value.len() - value[scheme..].trim_start().len();
                credential_start
                    + value[credential_start..]
                        .find(char::is_whitespace)
                        .unwrap_or(value.len() - credential_start)
            } else {
                value.find(char::is_whitespace).unwrap_or(value.len())
            };
            output.push_str(&rest[..start]);
            output.push_str("[REDACTED]");
            cursor += start + length;
            continue;
        }
        let character = rest.chars().next().unwrap();
        output.push(character);
        cursor += character.len_utf8();
    }
    output
}

fn public_inventory(expected: &Inventory, route: &str) -> BTreeMap<String, Value> {
    expected
        .iter()
        .filter(|(_, v)| v["route"] == route)
        .map(|(p, v)| (p.clone(), json!({"size":v["size"],"sha256":v["sha256"]})))
        .collect()
}
fn files_by_path(files: &[Value]) -> Result<BTreeMap<String, Value>> {
    let mut result = BTreeMap::new();
    for entry in files {
        let path = text(entry, "path")?;
        number(entry, "size")?;
        text(entry, "sha256")?;
        require(
            result
                .insert(
                    path.to_owned(),
                    json!({"size":entry["size"],"sha256":entry["sha256"]}),
                )
                .is_none(),
            "duplicate manifest paths",
        )?;
    }
    Ok(result)
}
fn assert_history(before: &Value, after: &Value) -> Result<()> {
    let mut retained = BTreeMap::new();
    for row in array(after, "releases")? {
        require(
            retained.insert(number(row, "release_id")?, row).is_none(),
            "duplicate sealed release identity",
        )?;
    }
    for row in array(before, "releases")? {
        require(
            retained.get(&number(row, "release_id")?).copied() == Some(row),
            "historical sealed release changed or disappeared",
        )?;
    }
    Ok(())
}

fn assert_publication<'a>(
    descriptor: &Value,
    expected: &Inventory,
    before: &Value,
    after: &'a Value,
) -> Result<&'a Value> {
    require(
        generation(after)? == next_generation(before)?,
        "publication generation race: expected exactly one increment",
    )?;
    let selection = &after["selection"];
    let previous: BTreeSet<_> = array(before, "deployments")?
        .iter()
        .map(|v| text(v, "deployment_id"))
        .collect::<Result<_>>()?;
    let new: Vec<_> = array(after, "deployments")?
        .iter()
        .filter(|v| {
            !v["deployment_id"]
                .as_str()
                .is_some_and(|id| previous.contains(id))
        })
        .collect();
    require(
        new.len() == 1,
        "expected exactly one new fixture deployment (single-writer race)",
    )?;
    let deployment = new[0];
    text(deployment, "deployment_id")?;
    text(deployment, "upload_id")?;
    require(
        deployment["deployment_id"] == selection["deployment_id"]
            && deployment["state"] == "committed"
            && deployment["admitted_release_id"] == selection["release_id"]
            && number(selection, "release_id")? > 0
            && deployment["expected_generation"] == before["selection"]["generation"]
            && deployment["prior_release_id"] == before["selection"]["release_id"],
        "publication does not match inspected intent/selected admitted release",
    )?;
    let inventory = &deployment["inventory"];
    let manifest = &inventory["manifest"];
    require(
        manifest["version"] == 1
            && manifest["site"] == descriptor["site"]
            && manifest["target"] == "live"
            && manifest["upload_id"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
        "canonical manifest identity mismatch",
    )?;
    let public = public_inventory(expected, "site");
    require(
        files_by_path(array(manifest, "files")?)? == public,
        "exact site manifest mismatch",
    )?;
    let blobs = array(inventory, "cdn_blobs")?;
    require(
        files_by_path(blobs)? == public_inventory(expected, "cdn"),
        "exact CDN inventory mismatch",
    )?;
    let assets = array(inventory, "assets")?;
    check_assets(expected, assets)?;
    for asset in assets {
        let path = text(asset, "path")?;
        let entry = expected.get(path).ok_or("unknown canonical asset")?;
        let key = format!(
            "{}{}-{}",
            text(&descriptor["provider"], "prefix")?,
            text(entry, "sha256")?,
            Path::new(path)
                .file_name()
                .ok_or("invalid canonical asset basename")?
                .to_str()
                .ok_or("non-UTF8 asset basename")?
        );
        let url = format!(
            "{}/{}",
            text(&descriptor["provider"], "cdn_origin")?,
            encode(&key)
        );
        require(
            *asset
                == json!({"path":path,"key":key,"url":url,"size":entry["size"],"sha256":entry["sha256"]}),
            "canonical association escaped approved prefix or differs from inventory",
        )?;
    }
    let urls: BTreeSet<_> = assets.iter().map(|a| a["url"].as_str().unwrap()).collect();
    require(
        manifest["assets"] == json!(urls),
        "manifest canonical URLs mismatch",
    )?;
    require(
        deployment["outcome"]
            == json!({"state":"committed","release_id":selection["release_id"],"manifest":manifest}),
        "committed outcome differs from exact canonical manifest",
    )?;
    let release = array(after, "releases")?
        .iter()
        .find(|r| r["release_id"] == selection["release_id"])
        .ok_or("selected sealed release missing")?;
    require(
        release["manifest"] == *manifest
            && release["candidate_id"] == manifest["upload_id"]
            && release["upload_id"] == deployment["upload_id"]
            && release["deployment_id"] == deployment["deployment_id"],
        "sealed manifest or client/server upload identity does not match deployment",
    )?;
    let snapshot = release["snapshot"]
        .as_object()
        .ok_or("sealed snapshot missing")?;
    let wanted: BTreeSet<_> = public
        .keys()
        .map(|p| format!("public/{p}"))
        .chain(std::iter::once("release.json".to_owned()))
        .collect();
    require(
        snapshot.keys().cloned().collect::<BTreeSet<_>>() == wanted,
        "private/config bytes leaked into sealed envelope",
    )?;
    let actual: BTreeMap<_, _> = snapshot
        .iter()
        .filter_map(|(p, v)| {
            p.strip_prefix("public/")
                .map(|p| (p.to_owned(), json!({"size":v["size"],"sha256":v["sha256"]})))
        })
        .collect();
    require(
        actual == public,
        "sealed public tree differs from deterministic inventory",
    )?;
    require(
        snapshot["release.json"]["sha256"] != expected["release.json"]["sha256"],
        "internal envelope confused with ordinary public release.json",
    )?;
    assert_work(expected, assets, &deployment["planned_work"])?;
    assert_history(before, after)?;
    Ok(deployment)
}

fn assert_work(expected: &Inventory, assets: &[Value], work: &Value) -> Result<()> {
    require(
        work["accounting"] == "planned_not_measured_wire_bytes",
        "unknown accounting contract",
    )?;
    let missing = array(work, "missing_site_blobs")?;
    let allowed: BTreeMap<_, _> = expected
        .values()
        .filter(|v| v["route"] == "site")
        .map(|v| (v["sha256"].as_str().unwrap(), &v["size"]))
        .collect();
    let mut seen = BTreeSet::new();
    let mut bytes = 0u64;
    for blob in missing {
        let sha = text(blob, "sha256")?;
        require(
            seen.insert(sha) && allowed.get(sha).copied() == Some(&blob["size"]),
            "invalid planned site work",
        )?;
        bytes = bytes
            .checked_add(number(blob, "size")?)
            .ok_or("planned site bytes overflow")?;
    }
    require(
        number(work, "site_bytes")? == bytes,
        "invalid planned site bytes",
    )?;
    let by_key: BTreeMap<_, _> = assets
        .iter()
        .map(|a| (a["key"].as_str().unwrap(), a))
        .collect();
    let mut keys = BTreeSet::new();
    bytes = 0;
    for upload in array(work, "cdn_uploads")? {
        let key = text(upload, "key")?;
        require(keys.insert(key), "duplicate CDN work")?;
        let asset = by_key.get(key).ok_or("unknown CDN work key")?;
        require(
            upload["size"] == asset["size"] && upload["sha256"] == asset["sha256"],
            "CDN work mismatch",
        )?;
        let size = number(upload, "size")?;
        let multipart = size > LIMIT as u64;
        require(
            upload["kind"] == if multipart { "Multipart" } else { "SinglePut" },
            "wrong upload boundary",
        )?;
        let parts = if multipart {
            json!([{"part_number":1,"offset":0,"length":LIMIT},{"part_number":2,"offset":LIMIT,"length":1}])
        } else {
            json!([])
        };
        require(upload["parts"] == parts, "wrong multipart boundary lengths")?;
        bytes = bytes
            .checked_add(size)
            .ok_or("planned CDN bytes overflow")?;
    }
    require(
        number(work, "cdn_bytes")? == bytes,
        "invalid planned CDN bytes",
    )
}

fn validate_origin(origin: &str) -> Result<()> {
    let url = reqwest::Url::parse(origin)?;
    require(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/"
            && !origin.ends_with('/'),
        "requires trusted Dash ROOT origin, never /v0",
    )
}
fn inspector_argv(args: &Args, descriptor: &Value) -> Result<Vec<String>> {
    Ok(vec![
        args.dash_root
            .join(".venv/bin/python")
            .display()
            .to_string(),
        args.dash_root
            .join("scripts/setup_takeoff_e2e.py")
            .display()
            .to_string(),
        "inspect".into(),
        "--instance".into(),
        text(&descriptor["identity"], "instance")?.into(),
        "--database".into(),
        text(&descriptor["identity"]["database"], "name")?.into(),
        "--descriptor".into(),
        args.descriptor.display().to_string(),
    ])
}
fn validate_descriptor(args: &Args, descriptor: &Value) -> Result<Vec<String>> {
    require(
        descriptor["schema"] == "dash.takeoff-e2e.fixture" && descriptor["schema_version"] == 1,
        "unsupported private descriptor",
    )?;
    for path in [&args.dash_root, &args.client, &args.descriptor] {
        require(
            path.is_absolute() && safe_path(path)? == *path,
            "Dash root, client and descriptor paths must be absolute, normalized and not symlinked",
        )?;
    }
    require(
        descriptor["identity"]["dash_root"]
            == args.dash_root.to_str().ok_or("non-UTF8 Dash root")?
            && descriptor["dash_origin"] == args.dash_origin
            && descriptor["identity"]["dash_origin"] == args.dash_origin
            && descriptor["storage_environment"] == "dev"
            && descriptor["target"] == "live"
            && descriptor["provider"]["prefix"]
                == format!("{}/dev/assets-rev/", text(descriptor, "site")?)
            && descriptor["provider"]["cdn_origin"] == "https://cdn.r2ware.dev",
        "explicit attachment differs from owned dev descriptor",
    )?;
    validate_origin(&args.dash_origin)?;
    validate_origin(text(descriptor, "site_origin")?)?;
    for field in ["site_id", "owner_id", "target_id"] {
        require(
            number(descriptor, field)? > 0,
            "invalid owned fixture resource identity",
        )?;
    }
    text(&descriptor["provider"], "bucket")?;
    let metadata = fs::metadata(&args.client)?;
    require(
        metadata.is_file() && metadata.mode() & 0o111 != 0,
        "explicit current takeoff executable unavailable",
    )?;
    let argv = inspector_argv(args, descriptor)?;
    require(
        descriptor["inspector"]["argv"] == json!(argv),
        "descriptor inspector invocation mismatch",
    )?;
    Ok(argv)
}
fn validate_inspection(
    descriptor: &Value,
    value: &Value,
    expected_generation: Option<u64>,
) -> Result<()> {
    require(
        value["schema"] == "dash.takeoff-e2e.inspection"
            && value["schema_version"] == 1
            && value["read_only"] == true
            && value["identity"] == descriptor["identity"]
            && [
                "site",
                "site_id",
                "target",
                "target_id",
                "storage_environment",
            ]
            .iter()
            .all(|k| value[*k] == descriptor[*k])
            && value["provider_prefix"] == descriptor["provider"]["prefix"],
        "inspector identity/schema mismatch",
    )?;
    let observed = generation(value)?;
    if let Some(expected) = expected_generation {
        require(observed == expected, "inspector expected-generation race")?;
    }
    let releases = array(value, "releases")?;
    let deployments = array(value, "deployments")?;
    require(
        ["release_id", "deployment_id", "public_root"]
            .iter()
            .all(|key| value["selection"].get(*key).is_some()),
        "inspector selection observation incomplete",
    )?;
    let mut ids = BTreeSet::new();
    for row in deployments {
        require(
            ids.insert(text(row, "deployment_id")?),
            "duplicate fixture deployment identity",
        )?;
    }
    let mut release_ids = BTreeSet::new();
    for row in releases {
        let id = number(row, "release_id")?;
        require(
            id > 0 && release_ids.insert(id),
            "invalid/duplicate fixture release identity",
        )?;
    }
    if !value["selection"]["release_id"].is_null() {
        let id = number(&value["selection"], "release_id")?;
        let selected = releases
            .iter()
            .find(|row| row["release_id"] == id)
            .ok_or("selected release not retained by inspector")?;
        require(
            selected["deployment_id"] == value["selection"]["deployment_id"]
                && value["selection"]["public_root"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
            "selected release/pointer observation missing or inconsistent",
        )?;
    }
    Ok(())
}

fn delta(previous: &Inventory, expected: &Inventory) -> Value {
    json!({"added":expected.keys().filter(|p| !previous.contains_key(*p)).collect::<Vec<_>>(),
        "removed":previous.keys().filter(|p| !expected.contains_key(*p)).collect::<Vec<_>>(),
        "changed":expected.iter().filter(|(p,v)| previous.get(*p).is_some_and(|old| old != *v)).map(|(p,_)| p).collect::<Vec<_>>()})
}
fn assert_dry(comparison: &Value, previous: &Inventory, expected: &Inventory) -> Result<()> {
    let wanted = delta(previous, expected);
    let keys: BTreeSet<_> = comparison
        .as_object()
        .ok_or("dry-run comparison missing")?
        .keys()
        .map(String::as_str)
        .collect();
    require(
        keys == BTreeSet::from(["added", "removed", "changed", "missing_bytes"])
            && ["added", "removed", "changed"]
                .iter()
                .all(|k| comparison[*k] == wanted[*k]),
        "dry-run exact path delta mismatch",
    )?;
    number(comparison, "missing_bytes")?;
    Ok(())
}
fn completion(stdout: &str) -> Result<[u64; 4]> {
    let words: Vec<_> = stdout.split_whitespace().collect();
    require(
        words.len() == 13
            && words[0] == "published"
            && words[2..4] == ["site", "files"]
            && words[5..7] == ["blobs", "uploaded),"]
            && words[8..10] == ["cdn", "assets"]
            && words[11..13] == ["multipart", "chunks)"],
        "CLI did not acknowledge published success (staged is not acceptance)",
    )?;
    Ok([
        words[1].parse()?,
        words[4]
            .strip_prefix('(')
            .ok_or("missing blob count")?
            .parse()?,
        words[7].parse()?,
        words[10]
            .strip_prefix('(')
            .ok_or("missing multipart count")?
            .parse()?,
    ])
}
fn kinds<'a>(rows: impl Iterator<Item = &'a Value>) -> Result<BTreeSet<String>> {
    let mut result = BTreeSet::new();
    for row in rows.filter(|d| d["state"] == "committed") {
        for upload in array(&row["planned_work"], "cdn_uploads")? {
            result.insert(text(upload, "kind")?.to_owned());
        }
    }
    Ok(result)
}

struct Umask(libc::mode_t);
impl Umask {
    fn private() -> Self {
        Self(unsafe { libc::umask(0o077) })
    }
}
impl Drop for Umask {
    fn drop(&mut self) {
        unsafe {
            libc::umask(self.0);
        }
    }
}

fn prepare_outputs(args: &mut Args) -> Result<()> {
    require(
        args.run_dir.is_absolute() && args.evidence.is_absolute(),
        "run/evidence paths must be absolute",
    )?;
    args.run_dir = safe_path(&args.run_dir)?;
    args.evidence = outside(&args.evidence, &args.run_dir.join("source"))?;
    require(
        !args.run_dir.exists() && !args.evidence.exists(),
        "run directory and evidence must be fresh",
    )?;
    let repository = repo();
    let fixture = repository.join("takeoff-test");
    require(
        args.run_dir != repository
            && !args.run_dir.starts_with(&fixture)
            && !args.evidence.starts_with(&fixture),
        "never mutate committed fixture tree",
    )?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(args.run_dir.parent().ok_or("run directory has no parent")?)?;
    fs::DirBuilder::new().mode(0o700).create(&args.run_dir)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(args.evidence.parent().ok_or("evidence has no parent")?)?;
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&args.evidence)?
        .sync_all()?;
    Ok(())
}

fn atomic_evidence(path: &Path, value: &Value) -> Result<()> {
    let path = safe_path(path)?;
    if path.exists() {
        let metadata = fs::metadata(&path)?;
        require(
            metadata.is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o7777 == 0o600,
            "evidence must remain owned regular mode 0600",
        )?;
    }
    let parent = path.parent().ok_or("evidence parent missing")?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".takeoff-evidence-")
        .tempfile_in(parent)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    serde_json::to_writer_pretty(temporary.as_file_mut(), value)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary.persist(&path).map_err(|e| e.error)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

struct AttachedRun {
    args: Args,
    token: String,
    descriptor: Value,
    overmind: PathBuf,
    inspector: Option<Vec<String>>,
    pending_before: Option<Value>,
    evidence: Value,
    http: Client,
    command_timeout: Duration,
}
impl AttachedRun {
    fn new(args: Args) -> Result<Self> {
        Ok(Self {
            args,
            token: String::new(),
            descriptor: Value::Null,
            inspector: None,
            pending_before: None,
            overmind: PathBuf::from("overmind"),
            evidence: json!({"schema":"takeoff.attached-dev-evidence","schema_version":1,"status":"running","phase":"inputs","commands":[],"scenarios":[],
                "accounting":"planned_not_measured_wire_bytes; CLI completed upload counts; not packet capture", "publication_attempted":false,
                "external_evidence":{"runtime_readiness":{"status":"deferred","verified":false},"provider_readiness":{"status":"deferred","verified":false},"provider_failure_diagnostics":{"status":"deferred","verified":false}},"limitations":DEFERRED}),
            http: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(60))
                .build()?,
            command_timeout: Duration::from_secs(600),
        })
    }
    fn save(&self) -> Result<()> {
        // Exact observations remain in memory for comparisons; persisted diagnostics cannot leak capabilities.
        fn redact(value: &Value, token: &str, descriptor: &Value) -> Value {
            match value {
                Value::String(s) => {
                    let safe_origin = s == "https://cdn.r2ware.dev"
                        || ["dash_origin", "site_origin"]
                            .iter()
                            .any(|k| descriptor[*k].as_str() == Some(s));
                    let canonical =
                        descriptor["provider"]["prefix"]
                            .as_str()
                            .is_some_and(|prefix| {
                                let base = format!("https://cdn.r2ware.dev/{}", encode(prefix));
                                s.strip_prefix(&base).is_some_and(|tail| {
                                    tail.get(..64).is_some_and(|sha| {
                                        sha.as_bytes().iter().all(u8::is_ascii_hexdigit)
                                    }) && tail.get(64..).is_some_and(|name| {
                                        [
                                            "-small.bin",
                                            "-renamed-small.bin",
                                            "-exact-16m.bin",
                                            "-multipart.bin",
                                        ]
                                        .contains(&name)
                                    })
                                })
                            });
                    json!(if safe_origin || canonical {
                        if token.is_empty() {
                            s.clone()
                        } else {
                            s.replace(token, "[REDACTED]")
                        }
                    } else {
                        scrub(s, token)
                    })
                }
                Value::Array(values) => Value::Array(
                    values
                        .iter()
                        .map(|v| redact(v, token, descriptor))
                        .collect(),
                ),
                Value::Object(values) => Value::Object(
                    values
                        .iter()
                        .map(|(k, v)| {
                            let private = matches!(
                                k.to_ascii_lowercase().as_str(),
                                "authorization"
                                    | "secret"
                                    | "token"
                                    | "headers"
                                    | "credentials"
                                    | "signed_url"
                            );
                            (
                                k.clone(),
                                if private {
                                    json!("[REDACTED]")
                                } else {
                                    redact(v, token, descriptor)
                                },
                            )
                        })
                        .collect(),
                ),
                _ => value.clone(),
            }
        }
        atomic_evidence(
            &self.args.evidence,
            &redact(&self.evidence, &self.token, &self.descriptor),
        )
    }
    fn phase(&mut self, phase: &str) -> Result<()> {
        self.evidence["phase"] = json!(phase);
        self.save()
    }
    fn command(&mut self, argv: &[String], cwd: &Path, authenticated: bool) -> Result<String> {
        let mut command = Command::new(argv.first().ok_or("empty command")?);
        command
            .args(&argv[1..])
            .current_dir(cwd)
            .env_remove("DASH_API_TOKEN");
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ] {
            command.env_remove(key);
        }
        for key in ["REQUESTS_CA_BUNDLE", "SSL_CERT_FILE", "AWS_CA_BUNDLE"] {
            command.env(key, CA_BUNDLE);
        }
        if authenticated {
            command.env("DASH_API_TOKEN", &self.token);
        }
        let mut child = match command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                self.evidence["commands"].as_array_mut().unwrap().push(json!({"argv":argv,"spawn_failed":true,"error":scrub(&error.to_string(),&self.token)}));
                self.save()?;
                return Err("command prerequisite unavailable; see scrubbed diagnostics".into());
            }
        };
        let mut stdout = child.stdout.take().ok_or("missing stdout")?;
        let mut stderr = child.stderr.take().ok_or("missing stderr")?;
        let out = thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).map(|_| bytes)
        });
        let err = thread::spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).map(|_| bytes)
        });
        let deadline = Instant::now() + self.command_timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        if status.is_none() {
            // Do not wait on pipes a child of the timed-out command may still hold.
            self.evidence["commands"]
                .as_array_mut()
                .unwrap()
                .push(json!({"argv":argv,"timeout":true}));
            self.save()?;
            return Err("command timed out; outcome may be ambiguous; inspect recorded operation, do not repeat mutation".into());
        }
        let stdout = String::from_utf8_lossy(&out.join().map_err(|_| "stdout reader panicked")??)
            .into_owned();
        let stderr = String::from_utf8_lossy(&err.join().map_err(|_| "stderr reader panicked")??)
            .into_owned();
        let status = status.unwrap();
        self.evidence["commands"].as_array_mut().unwrap().push(json!({"argv":argv,"returncode":status.code(),"stdout":scrub(&stdout,&self.token),"stderr":scrub(&stderr,&self.token)}));
        self.save()?;
        require(
            status.success(),
            "command failed; see scrubbed command diagnostics; no runner retry attempted",
        )?;
        Ok(stdout)
    }
    fn inspect(&mut self, expected: Option<u64>) -> Result<Value> {
        let mut argv = vec![self.overmind.display().to_string(), "run".to_owned()];
        argv.extend(
            self.inspector
                .as_ref()
                .ok_or("inspector unavailable")?
                .iter()
                .cloned(),
        );
        if let Some(generation) = expected {
            argv.extend(["--expected-generation".to_owned(), generation.to_string()]);
        }
        let cwd = self.args.dash_root.clone();
        let value: Value = serde_json::from_str(&self.command(&argv, &cwd, false)?)?;
        validate_inspection(&self.descriptor, &value, expected)?;
        if self.evidence.get("inspections").is_none() {
            self.evidence["inspections"] = json!([]);
        }
        self.evidence["inspections"]
            .as_array_mut()
            .unwrap()
            .push(value.clone());
        self.save()?;
        Ok(value)
    }
    fn cli(&mut self, verb: &str, arguments: &[String]) -> Result<String> {
        let mut argv = vec![self.args.client.display().to_string(), verb.to_owned()];
        argv.extend_from_slice(arguments);
        argv.extend([
            "--url".into(),
            self.args.dash_origin.clone(),
            "--site".into(),
            text(&self.descriptor, "site")?.to_owned(),
            "--target".into(),
            "live".into(),
        ]);
        let cwd = self.args.run_dir.clone();
        self.command(&argv, &cwd, true)
    }
    fn rollback(&mut self, release: u64, expected_generation: u64) -> Result<(Value, Value)> {
        let operation = uuid::Uuid::new_v4().to_string();
        let intent = json!({"operation_id":operation,"release_id":release,"expected_generation":expected_generation});
        self.evidence["rollback_intent"] = intent.clone();
        self.save()?; // File and parent directory fsync complete BEFORE the mutation is launched.
        let outcome = serde_json::from_str(&self.cli(
            "rollback",
            &[
                "--release".into(),
                release.to_string(),
                "--expected-generation".into(),
                expected_generation.to_string(),
                "--operation-id".into(),
                operation,
            ],
        )?)?;
        Ok((intent, outcome))
    }
    fn http(&self, expected: &Inventory, assets: &[Value]) -> Result<Vec<Value>> {
        check_http(
            &self.http,
            text(&self.descriptor, "site_origin")?,
            &reqwest::header::HeaderMap::new(),
            expected,
            assets,
        )
        .map_err(|error| scrub(&error.to_string(), &self.token).into())
    }
    fn failure_diagnostics(&mut self) -> Result<()> {
        if self.inspector.is_none() {
            return Ok(());
        }
        let observed = self.inspect(None)?;
        if let Some(before) = &self.pending_before {
            let previous: BTreeSet<_> = array(before, "deployments")?
                .iter()
                .map(|d| text(d, "deployment_id"))
                .collect::<Result<_>>()?;
            let new: Vec<_> = array(&observed, "deployments")?
                .iter()
                .filter(|d| {
                    !d["deployment_id"]
                        .as_str()
                        .is_some_and(|id| previous.contains(id))
                })
                .collect();
            self.evidence["failure_observation"] = json!({"read_only":true,"new_deployment_count":new.len(),"deployment_id":if new.len()==1 { new[0]["deployment_id"].clone() } else { Value::Null },"provider_diagnostics":{"status":"deferred","verified":false,"reason":DEFERRED}});
        }
        Ok(())
    }
    fn execute(&mut self) -> Result<()> {
        self.descriptor = serde_json::from_str(&private_text(&self.args.descriptor)?)?;
        let inspector = validate_descriptor(&self.args, &self.descriptor)?;
        self.token = match std::env::var("DASH_API_TOKEN") {
            Ok(token) if !token.is_empty() => token,
            _ => private_text(Path::new(text(&self.descriptor, "token_file")?))?
                .trim()
                .to_owned(),
        };
        require(!self.token.is_empty(), "fixture token missing")?;
        self.inspector = Some(inspector);
        let mut fixture = serde_json::Map::new();
        for key in [
            "site",
            "site_id",
            "owner_id",
            "target_id",
            "target",
            "storage_environment",
            "dash_origin",
            "site_origin",
        ] {
            fixture.insert(key.into(), self.descriptor[key].clone());
        }
        self.evidence["fixture"] = Value::Object(fixture);
        self.evidence["provider"] = json!({"prefix":self.descriptor["provider"]["prefix"],"bucket":self.descriptor["provider"]["bucket"],"cdn_origin":self.descriptor["provider"]["cdn_origin"]});
        self.evidence["client"] = json!(self.args.client);
        self.evidence["client_sha256"] = json!(digest(&fs::read(&self.args.client)?));
        self.phase("preflight")?;
        let mut current = self.inspect(None)?;
        let listing: Value = serde_json::from_str(&self.cli("releases", &[])?)?;
        assert_listing(&listing, &current)?;
        // The existing inspector verifies owned dev configuration, retained selection, and served pointer.
        // External runtime/provider import-based checks have no supported native entrypoint yet.
        self.evidence["preflight"] = json!({"inspector_identity":"verified","authenticated_selection":"verified","runtime_provider_diagnostics":{"status":"deferred","verified":false,"reason":DEFERRED}});
        if self.args.preflight_only {
            self.evidence["status"] = json!("preflight-passed");
            self.evidence["selection"] = current["selection"].clone();
            self.save()?;
            return Ok(());
        }
        let source = self.args.run_dir.join("source");
        let mut known_site = BTreeSet::new();
        let mut known_cdn = BTreeSet::new();
        let mut initial_a: Option<(Inventory, Vec<Value>, Value)> = None;
        let mut dry_comparison = Value::Null;
        let mut previous_expected = Inventory::new();
        for (label, revision) in [
            ("initial-A", "A"),
            ("repeat-A", "A"),
            ("revision-B", "B"),
            ("rename", "rename"),
        ] {
            self.phase(label)?;
            let expected = generate(
                &source,
                revision,
                &self.args.run_dir.join(format!("inventory-{revision}.json")),
            )?;
            self.evidence["inventories"][revision] = json!(expected);
            let before = self.inspect(Some(generation(&current)?))?;
            require(before == current, "fixture changed between phases")?;
            if revision == "B" {
                self.phase("dry-run-B")?;
                dry_comparison = serde_json::from_str(&self.cli(
                    "push",
                    &[
                        source.display().to_string(),
                        "--cdn-prefix".into(),
                        CDN_PREFIX.into(),
                        "--dry-run".into(),
                    ],
                )?)?;
                assert_dry(&dry_comparison, &previous_expected, &expected)?;
                let after = self.inspect(Some(generation(&before)?))?;
                require(
                    before == after,
                    "dry run changed fixture selection/deployments/sealed releases",
                )?;
                let (a, assets, _) = initial_a.as_ref().ok_or("initial A missing")?;
                let http = self.http(a, assets)?;
                require(
                    self.inspect(Some(generation(&before)?))? == before,
                    "dry-run/readback race",
                )?;
                self.evidence["scenarios"].as_array_mut().unwrap().push(json!({"scenario":"dry-run-B","comparison":dry_comparison,"selection":after["selection"],"http":http}));
                self.phase(label)?;
            }
            self.pending_before = Some(before.clone());
            self.evidence["publication_attempted"] = json!(true);
            self.save()?;
            let stdout = self.cli(
                "push",
                &[
                    source.display().to_string(),
                    "--cdn-prefix".into(),
                    CDN_PREFIX.into(),
                ],
            )?;
            let completed = completion(&stdout)?;
            let after = self.inspect(Some(next_generation(&before)?))?;
            let deployment = assert_publication(&self.descriptor, &expected, &before, &after)?;
            let work = &deployment["planned_work"];
            let missing = array(work, "missing_site_blobs")?;
            let uploads = array(work, "cdn_uploads")?;
            let parts: usize = uploads
                .iter()
                .map(|u| u["parts"].as_array().map_or(0, Vec::len))
                .sum();
            require(
                completed
                    == [
                        public_inventory(&expected, "site").len() as u64,
                        missing.len() as u64,
                        5,
                        parts as u64,
                    ],
                "CLI completion counts differ from canonical planned work",
            )?;
            require(
                !missing
                    .iter()
                    .any(|b| known_site.contains(b["sha256"].as_str().unwrap()))
                    && !uploads
                        .iter()
                        .any(|u| known_cdn.contains(u["key"].as_str().unwrap())),
                "already verified content uploaded again",
            )?;
            if label == "repeat-A" {
                require(
                    work["site_bytes"] == 0
                        && work["cdn_bytes"] == 0
                        && missing.is_empty()
                        && uploads.is_empty(),
                    "repeat uploaded file payload",
                )?;
            }
            if revision == "B" {
                require(
                    number(&dry_comparison, "missing_bytes")?
                        == number(work, "site_bytes")? + number(work, "cdn_bytes")?,
                    "dry-run missing bytes differ from actual stored plan",
                )?;
            }
            if revision == "rename" {
                require(
                    missing
                        .iter()
                        .all(|b| b["sha256"] == expected["downloads.html"]["sha256"])
                        && uploads.is_empty(),
                    "rename uploaded reused content",
                )?;
            }
            let assets = array(&deployment["inventory"], "assets")?;
            let http = self.http(&expected, assets)?;
            require(
                self.inspect(Some(generation(&after)?))? == after,
                "publication/readback race",
            )?;
            self.evidence["scenarios"].as_array_mut().unwrap().push(json!({"scenario":label,"selection":after["selection"],"deployment_id":deployment["deployment_id"],"stdout":stdout.trim(),"planned_work":work,"http":http}));
            self.save()?;
            known_site.extend(
                expected
                    .values()
                    .filter(|v| v["route"] == "site")
                    .map(|v| v["sha256"].as_str().unwrap().to_owned()),
            );
            known_cdn.extend(assets.iter().map(|a| a["key"].as_str().unwrap().to_owned()));
            if initial_a.is_none() {
                initial_a = Some((expected.clone(), assets.clone(), after["selection"].clone()));
            }
            previous_expected = expected;
            current = after;
            self.pending_before = None;
        }
        self.phase("rollback-A")?;
        let (a, assets, selection) = initial_a.ok_or("initial A missing")?;
        let listing: Value = serde_json::from_str(&self.cli("releases", &[])?)?;
        assert_listing(&listing, &current)?;
        require(
            array(&listing, "releases")?
                .iter()
                .any(|r| r["release_id"] == selection["release_id"]),
            "retained-A/current generation mismatch",
        )?;
        let before = self.inspect(Some(generation(&current)?))?;
        require(before == current, "fixture changed before rollback")?;
        self.pending_before = Some(before.clone());
        let (intent, rolled) =
            self.rollback(number(&selection, "release_id")?, generation(&current)?)?;
        let after = self.inspect(Some(next_generation(&before)?))?;
        require(
            after["selection"]["release_id"] == intent["release_id"],
            "rollback did not select retained A",
        )?;
        require(
            after["deployments"] == before["deployments"]
                && after["releases"] == before["releases"],
            "rollback created upload/release work or changed sealed history",
        )?;
        let http = self.http(&a, &assets)?;
        require(
            self.inspect(Some(generation(&after)?))? == after,
            "rollback/readback race",
        )?;
        self.evidence["scenarios"].as_array_mut().unwrap().push(json!({"scenario":"rollback-A","intent":intent,"selection":after["selection"],"outcome":rolled,"http":http,"new_deployments":0,"new_releases":0,"upload_payload":0,"upload_accounting":"retained selection only; unchanged fixture deployment/release observations; not packet capture"}));
        let run_ids: BTreeSet<_> = self.evidence["scenarios"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["deployment_id"].as_str())
            .collect();
        let deployments = array(&after, "deployments")?;
        let this_run = kinds(deployments.iter().filter(|d| {
            d["deployment_id"]
                .as_str()
                .is_some_and(|id| run_ids.contains(id))
        }))?;
        let historical = kinds(deployments.iter())?;
        self.evidence["provider_transfer_coverage"] = json!({"this_run_committed_plan_kinds":this_run,"fixture_historical_committed_plan_kinds":historical,"warm_reuse_allowed":true});
        require(
            historical == BTreeSet::from(["Multipart".to_owned(), "SinglePut".to_owned()]),
            "provider single-PUT/multipart prerequisite remains unproven in this owned fixture",
        )?;
        self.evidence["status"] = json!("passed");
        self.phase("complete")
    }
}
fn assert_listing(listing: &Value, current: &Value) -> Result<()> {
    number(listing, "generation")?;
    require(
        ["release_id", "generation"]
            .iter()
            .all(|k| listing[*k] == current["selection"][*k]),
        "authenticated release selection mismatch",
    )
}

pub fn run(mut args: Args) -> Result<()> {
    let _umask = Umask::private();
    prepare_outputs(&mut args)?;
    let mut run = AttachedRun::new(args)?;
    if let Err(error) = run.execute() {
        run.evidence["status"] = json!("failed");
        run.evidence["error"] =
            json!({"type":"AttachedRunError","message":scrub(&error.to_string(),&run.token)});
        if let Err(diagnostic) = run.failure_diagnostics() {
            run.evidence["failure_diagnostics_unavailable"] =
                json!(scrub(&diagnostic.to_string(), &run.token));
        }
        run.save()?;
        return Err(format!(
            "attached-dev failed in {}; diagnostics: {}",
            run.evidence["phase"].as_str().unwrap_or("unknown"),
            run.args.evidence.display()
        )
        .into());
    }
    println!(
        "attached-dev {}: {} ({DEFERRED})",
        run.evidence["status"].as_str().unwrap_or("unknown"),
        run.args.evidence.display()
    );
    Ok(())
}
