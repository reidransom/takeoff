//! Correlate observed Dash outcomes with the retained original completed build.
use super::*;

pub(super) fn canonical_assets(descriptor: &Value, expected: &Inventory) -> Result<Vec<Value>> {
    expected.iter().filter(|(_, entry)| entry["route"] == "cdn").map(|(path, entry)| {
        let basename = Path::new(path).file_name().and_then(|name| name.to_str())
            .ok_or("invalid canonical asset basename")?;
        let key = format!("{}{}-{basename}", text(&descriptor["provider"], "prefix")?, text(entry, "sha256")?);
        let url = format!("{}/{}", text(&descriptor["provider"], "cdn_origin")?, encode(&key));
        Ok(json!({"path":path,"key":key,"url":url,"size":entry["size"],"sha256":entry["sha256"]}))
    }).collect()
}

fn assert_completed_build(
    descriptor: &Value,
    public: &BTreeMap<String, Value>,
    publication: &Value,
    selection: &Value,
    release: &Value,
) -> Result<()> {
    let root = Path::new(text(release, "root")?);
    let build = Path::new(text(descriptor, "site")?)
        .join("builds")
        .join(text(publication, "deploy_id")?);
    require(
        root.is_absolute()
            && root.ends_with(build)
            && Path::new(text(selection, "public_root")?) == root.join("public"),
        "Dash did not retain and select the original deploy build",
    )?;
    require(
        ["manifest", "deploy_id", "operation_id"]
            .iter()
            .all(|key| release[*key] == publication[*key])
            && release["build_manifest"] == publication["manifest"],
        "retained build metadata or publication identity mismatch",
    )?;
    let snapshot = release["snapshot"]
        .as_object()
        .ok_or("completed build snapshot missing")?;
    let wanted: BTreeSet<_> = public
        .keys()
        .map(|p| format!("public/{p}"))
        .chain(std::iter::once("release.json".to_owned()))
        .collect();
    require(
        snapshot.keys().cloned().collect::<BTreeSet<_>>() == wanted,
        "completed build contains unexpected private/config bytes",
    )?;
    let actual: BTreeMap<_, _> = snapshot
        .iter()
        .filter_map(|(p, v)| {
            p.strip_prefix("public/")
                .map(|p| (p.to_owned(), json!({"size":v["size"],"sha256":v["sha256"]})))
        })
        .collect();
    require(
        actual == *public,
        "completed public build differs from deterministic inventory",
    )?;
    require(
        snapshot["release.json"]["sha256"] != public["release.json"]["sha256"],
        "build metadata confused with ordinary public release.json",
    )
}

pub(super) fn assert_publication<'a>(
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
    let previous: BTreeSet<_> = array(before, "publications")?
        .iter()
        .map(|value| text(value, "operation_id"))
        .collect::<Result<_>>()?;
    let new: Vec<_> = array(after, "publications")?
        .iter()
        .filter(|value| {
            !value["operation_id"]
                .as_str()
                .is_some_and(|id| previous.contains(id))
        })
        .collect();
    require(
        new.len() == 1,
        "expected exactly one new publication (single-writer race)",
    )?;
    let publication = new[0];
    validate_observed_publication(descriptor, publication)?;
    require(publication["original_evidence"].is_null(), "new publication has historical evidence")?;
    assert_committed_outcome(publication, selection, before)?;
    let manifest = &publication["manifest"];
    require(
        manifest["version"] == 1
            && manifest["site"] == descriptor["site"]
            && manifest["branch"] == descriptor["branch"]
            && manifest["deploy_id"] == publication["deploy_id"]
            && manifest["private_files"] == json!([])
            && text(publication, "manifest_id")? == digest(&serde_json::to_vec(manifest)?),
        "canonical manifest identity mismatch",
    )?;
    let public = public_inventory(expected, "site");
    require(
        files_by_path(array(manifest, "files")?)? == public,
        "exact site manifest mismatch",
    )?;
    let assets = canonical_assets(descriptor, expected)?;
    check_assets(expected, &assets)?;
    let urls: BTreeSet<_> = assets
        .iter()
        .map(|asset| asset["url"].as_str().unwrap())
        .collect();
    require(
        manifest["assets"] == json!(urls),
        "manifest canonical URLs mismatch",
    )?;
    let release = array(after, "releases")?
        .iter()
        .find(|r| r["release_id"] == selection["release_id"])
        .ok_or("selected completed build missing")?;
    require(
        release.get("original_evidence") == Some(&Value::Null),
        "new release original_evidence must be present and null",
    )?;
    assert_completed_build(descriptor, &public, publication, selection, release)?;
    assert_history(before, after)?;
    Ok(publication)
}

fn assert_committed_outcome(publication: &Value, selection: &Value, before: &Value) -> Result<()> {
    require(
        publication["operation_id"] == selection["operation_id"]
            && publication["state"] == "committed"
            && publication["result"] == "succeeded"
            && publication["release_id"] == selection["release_id"]
            && number(selection, "release_id")? > 0
            && publication["generation"] == selection["generation"]
            && publication["expected_generation"] == before["selection"]["generation"]
            && publication["prior_release_id"] == before["selection"]["release_id"]
            && publication.get("error") == Some(&Value::Null),
        "publication does not match recorded committed outcome/selected release",
    )
}

/// Inspector rows add retained-tree evidence, but their publication fields still
/// obey the shared wire validator. Top-level identity is bound by the inspector.
pub(super) fn validate_observed_publication(descriptor: &Value, row: &Value) -> Result<()> {
    let mut envelope = serde_json::Map::new();
    for key in ["operation_id", "deploy_id", "manifest_id", "expected_generation",
        "state", "result", "release_id", "generation", "manifest", "error", "attempt",
        "original_evidence"] {
        envelope.insert(key.into(), row.get(key).ok_or("incomplete inspected publication")?.clone());
    }
    envelope.insert("version".into(), json!(1));
    envelope.insert("website_id".into(), descriptor["site_id"].clone());
    envelope.insert("branch".into(), descriptor["branch"].clone());
    let publication = deploy_core::publication::Publication::parse(&serde_json::to_vec(&envelope)?)?;
    publication.validate_read(text(descriptor, "site")?, text(descriptor, "branch")?,
        text(row, "operation_id")?)?;
    Ok(())
}
