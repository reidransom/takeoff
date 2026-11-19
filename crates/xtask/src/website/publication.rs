//! Native publication scenarios. Runtime observations are supplied by the actual owner
//! of Dash's fixture; this module never implements or simulates a Dash host.
use super::*;
use std::os::unix::fs::MetadataExt;

#[cfg(test)]
mod http_tests;
#[cfg(test)]
mod tests;

pub type Snapshot = BTreeMap<String, Value>;
pub type SiteWork = BTreeMap<String, u64>;
pub type CdnWork = BTreeMap<(String, String), u64>;

/// Capture real sealed bytes and filesystem identity; reject links and special files.
pub fn snapshot(root: &Path) -> Result<Snapshot> {
    let (files, _) = scan(root)?;
    files.into_iter().map(|(path, entry)| {
        let stat = fs::symlink_metadata(root.join(&path))?;
        Ok((path, json!({"size":entry["size"],"sha256":entry["sha256"],"inode":stat.ino(),"mtime_ns":i128::from(stat.mtime()) * 1_000_000_000 + i128::from(stat.mtime_nsec())})))
    }).collect()
}

fn array<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    v[key]
        .as_array()
        .ok_or_else(|| format!("missing array: {key}").into())
}
fn number(v: &Value, key: &str) -> Result<u64> {
    v[key]
        .as_u64()
        .filter(|n| *n <= deploy_core::boundary::MAX_SAFE_INTEGER)
        .ok_or_else(|| format!("missing number: {key}").into())
}
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing text: {key}").into())
}
fn public(expected: &Inventory) -> Inventory {
    expected
        .iter()
        .filter(|(_, v)| v["route"] == "site")
        .map(|(p, v)| (p.clone(), json!({"size":v["size"],"sha256":v["sha256"]})))
        .collect()
}
fn files(rows: &[Value]) -> Result<Inventory> {
    let mut result = Inventory::new();
    for row in rows {
        let path = text(row, "path")?;
        number(row, "size")?;
        text(row, "sha256")?;
        require(
            result
                .insert(
                    path.into(),
                    json!({"size":row["size"],"sha256":row["sha256"]}),
                )
                .is_none(),
            "duplicate manifest path",
        )?;
    }
    Ok(result)
}

#[derive(Default)]
pub struct Known {
    site: BTreeSet<String>,
    cdn: BTreeSet<(String, String)>,
}
impl Known {
    pub fn missing(&self, expected: &Inventory) -> (SiteWork, CdnWork) {
        let mut site = BTreeMap::new();
        let mut cdn = BTreeMap::new();
        for (path, entry) in expected {
            let sha = entry["sha256"]
                .as_str()
                .expect("generated inventory hash")
                .to_owned();
            let size = entry["size"].as_u64().expect("generated inventory size");
            if entry["route"] == "site" {
                if !self.site.contains(&sha) {
                    site.insert(sha, size);
                }
            } else {
                let key = (
                    Path::new(path)
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned(),
                    sha,
                );
                if !self.cdn.contains(&key) {
                    cdn.insert(key, size);
                }
            }
        }
        (site, cdn)
    }
    pub fn comparison(&self, previous: &Inventory, expected: &Inventory) -> Value {
        let (site, cdn) = self.missing(expected);
        json!({"version":1,"added":expected.keys().filter(|p| !previous.contains_key(*p)).collect::<Vec<_>>(),
            "removed":previous.keys().filter(|p| !expected.contains_key(*p)).collect::<Vec<_>>(),
            "changed":expected.iter().filter(|(p,v)|previous.get(*p).is_some_and(|old|old != *v)).map(|(p,_)|p).collect::<Vec<_>>(),
            "missing_bytes":site.values().chain(cdn.values()).sum::<u64>()})
    }
    pub fn retain(&mut self, expected: &Inventory) {
        for (path, entry) in expected {
            let sha = entry["sha256"].as_str().unwrap().to_owned();
            if entry["route"] == "site" {
                self.site.insert(sha);
            } else {
                self.cdn.insert((
                    Path::new(path)
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .into(),
                    sha,
                ));
            }
        }
    }
}

/// Complete fixture observations, not only the selected release. Equality therefore
/// checks dry-run database rows, private bytes/identity and provider storage too.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub selection: Value,
    pub rows: [u64; 4],
    pub plans: usize,
    pub private: Snapshot,
    pub objects: Value,
    pub multipart: Value,
    pub releases: BTreeMap<u64, Snapshot>,
    pub pointer_release: u64,
}
impl State {
    fn selected(&self) -> Result<u64> {
        number(&self.selection, "release_id")
    }
    fn generation(&self) -> Result<u64> {
        number(&self.selection, "generation")
    }
    fn history(&self, next: &Self) -> Result<()> {
        for (id, old) in &self.releases {
            require(
                next.releases.get(id) == Some(old),
                "historical bytes/inodes/mtimes changed or disappeared",
            )?;
        }
        Ok(())
    }
}

/// Trace counters keep discovery, verification and public diagnostics separate.
/// The Dash-owned runtime supplies measured requests, never planned byte estimates.
pub fn check_trace(
    trace: &Value,
    cdn: &BTreeMap<(String, String), u64>,
    http: &[Value],
    rollback: bool,
) -> Result<()> {
    let singles = cdn.values().filter(|&&n| n <= LIMIT as u64).count() as u64;
    let multi = cdn.len() as u64 - singles;
    for (key, wanted) in [
        ("single_PUT", singles),
        ("multipart_create", multi),
        ("multipart_part", multi * 2),
        ("multipart_complete", multi),
        ("sdk_retry_attempts", 0),
        ("multipart_abort", 0),
        ("whole_file_GET", 0),
        (
            "cdn_GET",
            http.iter().filter(|r| r["route"] == "cdn").count() as u64,
        ),
        ("LIST", if rollback { 0 } else { 1 }),
        ("targeted_HEAD", cdn.len() as u64),
    ] {
        require(
            number(trace, key)? == wanted,
            format!("request trace mismatch: {key}"),
        )?;
    }
    Ok(())
}

pub struct Publication {
    pub plan: Value,
    pub deployment: Value,
    /// Three real envelopes: deployment staging, sealed release, private staging.
    pub envelopes: [Snapshot; 3],
    pub metadata: [Value; 3],
    pub sealed_manifest: Value,
    pub private_calls: Vec<Value>,
    pub trace: Value,
    pub uploaded_lengths: Vec<u64>,
    pub multipart_lengths: Vec<u64>,
    pub stdout: String,
}

pub fn check_publication(
    descriptor: &Value,
    expected: &Inventory,
    known: &Known,
    before: &State,
    after: &State,
    observed: &Publication,
    http: &[Value],
) -> Result<()> {
    require(
        after.generation()?
            == before
                .generation()?
                .checked_add(1)
                .ok_or("generation overflow")?,
        "publication generation must advance once",
    )?;
    require(
        after.pointer_release == after.selected()? && after.selected()? > 0,
        "public pointer differs from selected sealed release",
    )?;
    require(
        after.rows
            == [
                before.rows[0] + 1,
                before.rows[1] + 1,
                before.rows[2] + 1,
                before.rows[3],
            ]
            && after.plans == before.plans + 1,
        "publication row/plan transitions differ",
    )?;
    require(
        after.multipart.as_object().is_some_and(|v| v.is_empty()),
        "publication left an active multipart upload",
    )?;
    let publication = deploy_core::publication::Publication::parse(&serde_json::to_vec(&observed.deployment)?)?;
    publication.validate_read(text(descriptor, "site")?, text(descriptor, "branch")?,
        text(&observed.deployment, "operation_id")?)?;
    require(
        publication.succeeded() && publication.website_id == number(descriptor, "site_id")?
            && publication.release_id == Some(after.selected()?)
            && publication.expected_generation == before.generation()?
            && publication.generation == Some(after.generation()?)
            && publication.original_evidence.is_none(),
        "deployment not durably committed/succeeded with bound identity",
    )?;
    let manifest = &observed.deployment["manifest"];
    let expected_public = public(expected);
    require(
        files(array(manifest, "files")?)? == expected_public,
        "exact canonical site inventory mismatch",
    )?;
    let assets = array(&observed.plan, "assets")?;
    check_assets(expected, assets)?;
    let urls: BTreeSet<_> = assets
        .iter()
        .map(|v| text(v, "url"))
        .collect::<Result<_>>()?;
    require(
        urls.len() == 4 && observed.sealed_manifest["assets"] == json!(urls),
        "sealed canonical CDN URL set differs",
    )?;
    require(
        observed.sealed_manifest == *manifest
            && observed.sealed_manifest["site"] == descriptor["site"]
            && observed.sealed_manifest["branch"] == descriptor["branch"]
            && observed.sealed_manifest["private_files"] == json!([]),
        "sealed canonical manifest identity differs",
    )?;
    let wanted: BTreeSet<_> = expected_public
        .keys()
        .map(|p| format!("public/{p}"))
        .chain(std::iter::once("release.json".into()))
        .collect();
    for (envelope, metadata) in observed.envelopes.iter().zip(&observed.metadata) {
        require(
            envelope.keys().cloned().collect::<BTreeSet<_>>() == wanted,
            "private/configuration path in release envelope",
        )?;
        require(
            envelope["release.json"]["sha256"] != expected["release.json"]["sha256"],
            "internal release envelope contains ordinary public metadata",
        )?;
        for (path, item) in &expected_public {
            let actual = &envelope[&format!("public/{path}")];
            require(
                actual["size"] == item["size"] && actual["sha256"] == item["sha256"],
                "envelope public bytes differ",
            )?;
        }
        require(
            *metadata == observed.sealed_manifest
                && *metadata != json!({"kind":"ordinary-public-content","name":"Takeoff fixture"}),
            "internal metadata confused with public release.json",
        )?;
    }
    let sealed = after
        .releases
        .get(&after.selected()?)
        .ok_or("selected snapshot missing")?;
    require(
        sealed == &observed.envelopes[1],
        "sealed snapshot observation mismatch",
    )?;
    let (missing, cdn) = known.missing(expected);
    let mut planned = BTreeMap::new();
    for row in array(&observed.plan, "missing_blobs")? {
        require(
            planned
                .insert(text(row, "sha256")?.to_owned(), number(row, "size")?)
                .is_none(),
            "duplicate missing blob",
        )?;
    }
    require(planned == missing, "deduplicated missing site bytes differ")?;
    let puts: Vec<_> = observed
        .private_calls
        .iter()
        .filter(|r| r["method"] == "PUT")
        .collect();
    require(
        puts.len() == missing.len()
            && puts
                .iter()
                .map(|r| number(r, "bytes"))
                .collect::<Result<Vec<_>>>()?
                .iter()
                .sum::<u64>()
                == missing.values().sum::<u64>(),
        "measured site upload bytes/count differ",
    )?;
    let uploads = array(&observed.plan, "cdn_uploads")?;
    let mut keys = BTreeSet::new();
    for upload in uploads {
        let object = upload
            .as_object()
            .filter(|v| v.len() == 1)
            .ok_or("invalid CDN upload variant")?
            .values()
            .next()
            .unwrap();
        require(
            keys.insert(text(object, "key")?),
            "duplicate planned CDN upload key",
        )?;
        require(
            assets.iter().any(|asset| {
                asset["key"] == object["key"]
                    && cdn.contains_key(&(
                        Path::new(asset["path"].as_str().unwrap())
                            .file_name()
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .to_owned(),
                        expected[asset["path"].as_str().unwrap()]["sha256"]
                            .as_str()
                            .unwrap()
                            .to_owned(),
                    ))
            }),
            "CDN upload is not missing canonical content",
        )?;
    }
    require(
        uploads.len() == cdn.len(),
        "missing CDN upload count differs",
    )?;
    require(
        observed.uploaded_lengths.iter().sum::<u64>() == cdn.values().sum::<u64>(),
        "measured CDN wire bytes differ",
    )?;
    let mut parts = observed.multipart_lengths.clone();
    parts.sort_unstable();
    let mut wanted_parts = Vec::new();
    for size in cdn.values().filter(|&&n| n > LIMIT as u64) {
        wanted_parts.extend([1, *size - 1]);
    }
    wanted_parts.sort_unstable();
    require(parts == wanted_parts, "multipart measured lengths differ")?;
    check_trace(&observed.trace, &cdn, http, false)?;
    before.history(after)
}

pub struct DryObservation {
    pub private_calls: Vec<Value>,
    pub provider_requests: Vec<Value>,
    pub trace: Value,
}

pub fn check_dry(
    previous: &Inventory,
    expected: &Inventory,
    known: &Known,
    before: &State,
    after: &State,
    comparison: &Value,
    observed: &DryObservation,
) -> Result<()> {
    require(
        *comparison == known.comparison(previous, expected),
        "dry-run exact comparison differs",
    )?;
    require(
        before == after,
        "dry-run mutated rows/selection/private storage/provider objects",
    )?;
    require(
        observed
            .provider_requests
            .iter()
            .all(|r| r["method"] == "GET" || r["method"] == "HEAD"),
        "dry-run made a mutating provider request",
    )?;
    require(
        observed.private_calls == vec![json!({"method":"POST","path":"inspect","bytes":0})],
        "dry-run private calls differ",
    )?;
    for key in [
        "whole_file_GET",
        "single_PUT",
        "multipart_create",
        "multipart_part",
        "multipart_complete",
        "multipart_abort",
    ] {
        require(
            number(&observed.trace, key)? == 0,
            format!("dry-run performed provider body read or mutation: {key}"),
        )?;
    }
    Ok(())
}

/// Internal orchestration contract, not an invented external Dash command or ABI.
/// Implementors must perform real operations and return full measured observations.
pub trait Runtime {
    fn state(&mut self) -> Result<State>;
    fn cli(&mut self, arguments: &[String]) -> Result<String>;
    fn publication(&mut self) -> Result<Publication>;
    fn http(&mut self, expected: &Inventory, assets: &[Value]) -> Result<Vec<Value>>;
    fn dry_observations(&mut self) -> Result<DryObservation>;
    fn rollback_observations(&mut self) -> Result<(Vec<Value>, Value)>;
}

fn cli(runtime: &mut impl Runtime, args: &[String], token: &str, descriptor: &Value) -> Result<String> {
    let mut args = args.to_vec();
    args.extend(["--site".into(), text(descriptor, "site")?.into(),
        "--branch".into(), text(descriptor, "branch")?.into()]);
    let stdout = runtime.cli(&args)?;
    require(
        !stdout.contains(token),
        "client output exposed fixture token",
    )?;
    Ok(stdout)
}

pub fn scenarios(
    runtime: &mut impl Runtime,
    descriptor: &Value,
    source: &Path,
    work: &Path,
    token: &str,
) -> Result<Value> {
    require(!token.is_empty(), "fixture token missing")?;
    deploy_core::validate_branch(text(descriptor, "branch")?)?;
    deploy_core::validate_branch(text(descriptor, "default_branch")?)?;
    require(number(descriptor, "site_id")? > 0, "missing website identity")?;
    let mut evidence = json!({"scenarios":[],"inventories":{}});
    let mut known = Known::default();
    let mut previous = Inventory::new();
    let mut initial: Option<(Inventory, Vec<Value>, Value)> = None;
    let mut current = runtime.state()?;
    require(
        current.generation()? == 0
            && current.rows == [0; 4]
            && current.plans == 0
            && current.releases.is_empty(),
        "isolated lifecycle requires empty disposable fixture",
    )?;
    for (label, revision) in [
        ("initial-A", "A"),
        ("unchanged-A", "A"),
        ("revision-B", "B"),
        ("rename", "rename"),
    ] {
        let expected = generate(
            source,
            revision,
            &work.join(format!("inventory-{revision}.json")),
        )?;
        evidence["inventories"][revision] = json!(expected);
        let before = runtime.state()?;
        require(before == current, "fixture changed between scenarios")?;
        if revision == "B" {
            let comparison: Value = serde_json::from_str(&cli(
                runtime,
                &[
                    "push".into(),
                    source.display().to_string(),
                    "--cdn-prefix".into(),
                    CDN_PREFIX.into(),
                    "--dry-run".into(),
                ],
                token,
                descriptor,
            )?)?;
            let after = runtime.state()?;
            let observed = runtime.dry_observations()?;
            check_dry(
                &previous,
                &expected,
                &known,
                &before,
                &after,
                &comparison,
                &observed,
            )?;
            let (a, assets, _) = initial.as_ref().ok_or("initial A missing")?;
            let http = runtime.http(a, assets)?;
            require(runtime.state()? == before, "dry-run readback race")?;
            evidence["scenarios"].as_array_mut().unwrap().push(json!({"scenario":"dry-run-B","comparison":comparison,"selection":before.selection,"rows":before.rows,"trace":observed.trace,"private_calls":observed.private_calls,"http":http}));
        }
        let stdout = cli(
            runtime,
            &[
                "push".into(),
                source.display().to_string(),
                "--cdn-prefix".into(),
                CDN_PREFIX.into(),
            ],
            token,
            descriptor,
        )?;
        let observed = runtime.publication()?;
        require(
            stdout == observed.stdout,
            "CLI stdout differs from publication observation",
        )?;
        let after = runtime.state()?;
        let assets = array(&observed.plan, "assets")?;
        let http = runtime.http(&expected, assets)?;
        check_publication(descriptor, &expected, &known, &before, &after, &observed, &http)?;
        let completed = super::attached::completion(&stdout)?;
        require(completed.deploy_id == text(&observed.deployment, "deploy_id")?
            && completed.operation_id == text(&observed.deployment, "operation_id")?
            && completed.counts[0] == public(&expected).len() as u64,
            "CLI completion differs from recorded publication")?;
        require(runtime.state()? == after, "publication readback race")?;
        let (missing, cdn) = known.missing(&expected);
        if label == "unchanged-A" {
            require(
                missing.is_empty()
                    && cdn.is_empty()
                    && stdout.contains("0 blobs uploaded")
                    && stdout.contains("0 multipart chunks"),
                "repeat A uploaded content",
            )?;
        }
        if revision == "rename" {
            require(
                missing.len() == 1
                    && missing.contains_key(expected["downloads.html"]["sha256"].as_str().unwrap())
                    && cdn.is_empty()
                    && known.site.contains(
                        expected["assets/site/duplicate-renamed.txt"]["sha256"]
                            .as_str()
                            .unwrap(),
                    ),
                "rename did not reuse existing bytes",
            )?;
        }
        evidence["scenarios"].as_array_mut().unwrap().push(json!({"scenario":label,"selection":after.selection,"stdout":stdout.trim(),"site_upload_blobs":missing.len(),"site_upload_bytes":missing.values().sum::<u64>(),"cdn_upload_bytes":observed.uploaded_lengths.iter().sum::<u64>(),"multipart_lengths":observed.multipart_lengths,"assets":assets,"http":http,"trace":observed.trace,"private_calls":observed.private_calls,"rows":after.rows}));
        if initial.is_none() {
            initial = Some((expected.clone(), assets.clone(), after.selection.clone()));
        }
        known.retain(&expected);
        previous = expected;
        current = after;
    }
    let (a, assets, selection) = initial.ok_or("initial A missing")?;
    let listing: Value = serde_json::from_str(&cli(runtime, &["releases".into()], token, descriptor)?)?;
    check_listing(&listing, text(descriptor, "site")?, text(descriptor, "branch")?, &current.selection)?;
    require(
        listing["release_id"] == current.selection["release_id"]
            && listing["generation"] == current.selection["generation"]
            && array(&listing, "releases")?
                .iter()
                .any(|r| r["release_id"] == selection["release_id"]),
        "retained A/current selection missing from listing",
    )?;
    let before = runtime.state()?;
    require(before == current, "fixture changed before rollback")?;
    let operation = uuid::Uuid::new_v4().to_string();
    let intent = json!({"version":1,"operation_id":operation,"branch":descriptor["branch"],
        "release_id":selection["release_id"],"expected_generation":before.generation()?});
    super::attached::atomic_evidence(&outside(&work.join("rollback-intent.json"), source)?, &intent)?;
    let rolled: Value = serde_json::from_str(&cli(
        runtime,
        &[
            "rollback".into(),
            "--release".into(),
            number(&selection, "release_id")?.to_string(),
            "--expected-generation".into(),
            current.generation()?.to_string(),
            "--operation-id".into(),
            operation.clone(),
        ],
        token,
        descriptor,
    )?)?;
    check_rollback_outcome(&rolled, text(descriptor, "branch")?, &operation,
        number(&selection, "release_id")?, before.generation()?)?;
    let after = runtime.state()?;
    check_rollback(&before, &after, number(&selection, "release_id")?)?;
    let http = runtime.http(&a, &assets)?;
    let (calls, trace) = runtime.rollback_observations()?;
    require(calls.is_empty(), "rollback called private transfer service")?;
    check_trace(&trace, &BTreeMap::new(), &http, true)?;
    require(runtime.state()? == after, "rollback readback race")?;
    evidence["scenarios"].as_array_mut().unwrap().push(json!({"scenario":"rollback-A","selection":after.selection,"outcome":rolled,"http":http,"trace":trace,"private_calls":calls,"rows":after.rows}));
    require(
        !serde_json::to_string(&evidence)?.contains(token),
        "evidence exposed fixture token",
    )?;
    Ok(evidence)
}

fn exact(value: &Value, fields: &[&str]) -> Result<()> {
    let object = value.as_object().ok_or("response must be an object")?;
    require(object.len() == fields.len() && fields.iter().all(|key| object.contains_key(*key)),
        "incomplete or mixed revision-1 response")
}

pub(super) fn check_listing(listing: &Value, site: &str, branch: &str, selection: &Value) -> Result<()> {
    exact(listing, &["version", "site", "branch", "release_id", "generation", "inspection", "releases"])?;
    require(listing["version"] == 1 && listing["site"] == site && listing["branch"] == branch
        && listing["release_id"] == selection["release_id"]
        && listing["generation"] == selection["generation"],
        "authenticated release identity/selection mismatch")?;
    let inspection = &listing["inspection"];
    exact(inspection, &["state", "edge_state", "edge_release_id", "pointer_release_id",
        "recorded_release_id", "generation", "unresolved_activations"])?;
    require(inspection["state"] == "ready" && inspection["edge_state"] == "unverified"
        && inspection["edge_release_id"].is_null()
        && inspection["pointer_release_id"] == selection["release_id"]
        && inspection["recorded_release_id"] == selection["release_id"]
        && inspection["generation"] == selection["generation"]
        && inspection["unresolved_activations"] == json!([]), "release inspection not ready or mismatched")?;
    let mut ids = BTreeSet::new();
    for release in array(listing, "releases")? {
        exact(release, &["release_id", "created_at", "selected", "available", "original_evidence"])?;
        require(number(release, "release_id")? > 0 && ids.insert(number(release, "release_id")?)
            && release["created_at"].as_str().is_some_and(|s| s.ends_with('Z'))
            && (release["selected"].is_boolean() || release["selected"].is_null())
            && release["available"].is_boolean(), "invalid retained release")?;
        if !release["original_evidence"].is_null() {
            let evidence: deploy_core::publication::OriginalEvidence =
                serde_json::from_value(release["original_evidence"].clone())?;
            evidence.validate(branch)?;
        }
    }
    Ok(())
}

pub(super) fn check_rollback_outcome(value: &Value, branch: &str, operation: &str,
    release: u64, expected: u64) -> Result<()> {
    exact(value, &["version", "operation_id", "branch", "release_id", "expected_generation",
        "generation", "state", "original_evidence"])?;
    require(value["version"] == 1 && value["operation_id"] == operation
        && deploy_core::publication::canonical_uuid(operation) && value["branch"] == branch
        && value["release_id"] == release && value["expected_generation"] == expected
        && value["generation"].as_u64() == expected.checked_add(1)
        && value["state"] == "committed" && value["original_evidence"].is_null(),
        "rollback did not return bound committed revision-1 outcome")
}

pub fn check_rollback(before: &State, after: &State, release: u64) -> Result<()> {
    require(
        after.selected()? == release
            && after.pointer_release == release
            && after.generation()?
                == before
                    .generation()?
                    .checked_add(1)
                    .ok_or("generation overflow")?,
        "rollback selection/generation/pointer differs",
    )?;
    require(
        after.rows
            == [
                before.rows[0],
                before.rows[1],
                before.rows[2],
                before.rows[3].checked_add(1).ok_or("row overflow")?,
            ]
            && after.plans == before.plans
            && after.private == before.private
            && after.objects == before.objects
            && after.multipart == before.multipart
            && after.releases == before.releases,
        "rollback uploaded or mutated sealed/private/provider state",
    )?;
    before.history(after)
}
