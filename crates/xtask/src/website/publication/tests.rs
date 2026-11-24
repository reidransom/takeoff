use super::*;
use std::os::unix::fs::symlink;

fn state() -> State {
    State {
        selection: json!({"release_id":1,"generation":4,"activation":"before"}),
        rows: [4, 4, 4, 0],
        plans: 4,
        private: BTreeMap::new(),
        objects: json!({"key":"bytes"}),
        multipart: json!({}),
        releases: BTreeMap::from([(1, BTreeMap::new())]),
        pointer_release: 1,
    }
}

#[test]
fn dry_comparison_counts_site_content_and_cdn_basenames() {
    let a = inventory(&contents("A").unwrap());
    let b = inventory(&contents("B").unwrap());
    let rename = inventory(&contents("rename").unwrap());
    let mut known = Known::default();
    let (site, cdn) = known.missing(&a);
    assert_eq!(site.len(), 18);
    assert_eq!(site.values().sum::<u64>(), 16_786_334);
    assert_eq!(cdn.len(), 4);
    assert_eq!(cdn.values().sum::<u64>(), 33_556_481);
    known.retain(&a);
    assert_eq!(
        known.comparison(&a, &a),
        json!({"version":1,"added":[],"removed":[],"changed":[],"missing_bytes":0})
    );
    let mut same_key = a.clone();
    same_key.get_mut("assets/cdn/small-A.bin").unwrap()["sha256"] = json!("different");
    assert!(known.missing(&same_key).1.is_empty());
    let comparison = known.comparison(&a, &b);
    assert_eq!(comparison["missing_bytes"], 16_783_916u64);
    assert!(comparison["added"]
        .as_array()
        .unwrap()
        .contains(&json!("new.html")));
    assert!(comparison["removed"]
        .as_array()
        .unwrap()
        .contains(&json!("obsolete.html")));
    let (site, cdn) = known.missing(&b);
    assert_eq!(site.len(), 4);
    assert_eq!(site.values().sum::<u64>(), 4_651);
    assert_eq!(cdn.values().sum::<u64>(), 16_779_265);
    known.retain(&b);
    let (site, cdn) = known.missing(&rename);
    assert_eq!(site.len(), 1);
    assert_eq!(site.values().sum::<u64>(), 2_630);
    assert!(site.contains_key(rename["downloads.html"]["sha256"].as_str().unwrap()));
    assert!(cdn.is_empty());
    assert!(known.site.contains(
        rename["assets/site/duplicate-renamed.txt"]["sha256"]
            .as_str()
            .unwrap()
    ));
}

#[test]
fn snapshots_detect_real_bytes_inode_mtime_and_reject_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("data");
    fs::write(&file, b"old").unwrap();
    let before = snapshot(root.path()).unwrap();
    assert_eq!(before["data"]["sha256"], digest(b"old"));
    assert_eq!(before, snapshot(root.path()).unwrap());
    fs::write(&file, b"new").unwrap();
    assert_ne!(before, snapshot(root.path()).unwrap());
    fs::write(&file, b"old").unwrap();
    let restored = snapshot(root.path()).unwrap();
    fs::rename(&file, root.path().join("retained")).unwrap();
    fs::write(&file, b"old").unwrap();
    assert_ne!(
        restored["data"]["inode"],
        snapshot(root.path()).unwrap()["data"]["inode"]
    );
    symlink(&file, root.path().join("link")).unwrap();
    assert!(snapshot(root.path()).is_err());
}

#[test]
fn rollback_rejects_uploads_history_mutations_and_generation_races() {
    let before = state();
    let mut after = before.clone();
    after.selection = json!({"release_id":1,"generation":5,"activation":"rollback"});
    after.rows[3] += 1;
    check_rollback(&before, &after, 1).unwrap();
    for change in 0..9 {
        let mut wrong = after.clone();
        match change {
            0 => wrong.selection["generation"] = json!(6),
            1 => wrong.selection["release_id"] = json!(2),
            2 => wrong.pointer_release = 2,
            3 => wrong.rows[0] += 1,
            4 => wrong.plans += 1,
            5 => {
                wrong.private.insert("new".into(), json!({}));
            }
            6 => wrong.objects["key"] = json!("different"),
            7 => wrong.multipart = json!({"pending":true}),
            _ => {
                wrong
                    .releases
                    .get_mut(&1)
                    .unwrap()
                    .insert("public/index.html".into(), json!({"sha256":"mutated"}));
            }
        }
        assert!(
            check_rollback(&before, &wrong, 1).is_err(),
            "change {change}"
        );
        assert_eq!(before, state());
    }
}

#[test]
fn measured_trace_rejects_discovery_upload_diagnostic_confusion() {
    let cdn = BTreeMap::from([
        ("small.bin".into(), 1),
        ("multipart.bin".into(), LIMIT as u64 + 1),
    ]);
    let http = vec![json!({"route":"cdn"}), json!({"route":"site"})];
    let trace = json!({"single_PUT":1,"multipart_create":1,"multipart_part":2,"multipart_complete":1,
        "sdk_retry_attempts":0,"multipart_abort":0,"whole_file_GET":0,"cdn_GET":1,"LIST":1,"targeted_HEAD":2,
        "verification_HEAD":2,"diagnostic_GET":1});
    check_trace(&trace, &cdn, &http, false).unwrap();
    for field in [
        "single_PUT",
        "multipart_create",
        "multipart_part",
        "multipart_complete",
        "sdk_retry_attempts",
        "multipart_abort",
        "whole_file_GET",
        "cdn_GET",
        "LIST",
        "targeted_HEAD",
    ] {
        let mut wrong = trace.clone();
        wrong[field] = json!(wrong[field].as_u64().unwrap() + 1);
        assert!(check_trace(&wrong, &cdn, &http, false).is_err(), "{field}");
    }
    let rollback = json!({"single_PUT":0,"multipart_create":0,"multipart_part":0,"multipart_complete":0,
        "sdk_retry_attempts":0,"multipart_abort":0,"whole_file_GET":0,"cdn_GET":1,"LIST":0,"targeted_HEAD":0});
    check_trace(&rollback, &BTreeMap::new(), &http, true).unwrap();
}

#[test]
fn historical_snapshot_checks_do_not_accept_rewritten_equal_bytes() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("release.json"), b"{}").unwrap();
    let mut before = state();
    before.releases.insert(1, snapshot(root.path()).unwrap());
    let mut after = before.clone();
    before.history(&after).unwrap();
    fs::rename(root.path().join("release.json"), root.path().join("old")).unwrap();
    fs::write(root.path().join("release.json"), b"{}").unwrap();
    after.releases.insert(1, snapshot(root.path()).unwrap());
    assert!(before.history(&after).is_err());
}

#[test]
fn publication_checks_real_envelopes_and_rejects_private_leaks_and_wrong_accounting() {
    let work = tempfile::tempdir().unwrap();
    let source = contents("A").unwrap();
    let expected = inventory(&source);
    let envelope = work.path().join("sealed");
    fs::create_dir_all(&envelope).unwrap();
    for (path, data) in &source {
        if path.starts_with(CDN_PREFIX) {
            continue;
        }
        let destination = envelope.join("public").join(path);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(destination, data).unwrap();
    }
    let assets: Vec<_> = expected
        .iter()
        .filter(|(_, v)| v["route"] == "cdn")
        .map(|(path, _)| {
            let key = format!("assets/{}", path.rsplit('/').next().unwrap());
            json!({"path":path,"key":key,"url":format!("https://cdn.invalid/{key}")})
        })
        .collect();
    let urls: BTreeSet<_> = assets.iter().map(|a| a["url"].as_str().unwrap()).collect();
    let descriptor = json!({"site":"fixture","site_id":1,"branch":"preview","default_branch":"release"});
    let deploy = "00000000-0000-4000-8000-000000000001";
    let operation = "00000000-0000-4000-8000-000000000002";
    let manifest = json!({"version":1,"site":"fixture","branch":descriptor["branch"],"deploy_id":deploy,
        "private_files":[],"assets":urls,"files":public(&expected).iter().map(|(p,v)|json!({"path":p,"size":v["size"],"sha256":v["sha256"]})).collect::<Vec<_>>()});
    let metadata = manifest.clone();
    fs::write(envelope.join("release.json"), serde_json::to_vec(&metadata).unwrap()).unwrap();
    let sealed = snapshot(&envelope).unwrap();
    let known = Known::default();
    let (site, cdn) = known.missing(&expected);
    let unique: BTreeSet<_> = assets.iter().map(|a| a["key"].as_str().unwrap()).collect();
    let uploads: Vec<_> = unique
        .iter()
        .map(|key| json!({"SinglePut":{"key":key}}))
        .collect();
    let before = State {
        selection: json!({"release_id":0,"generation":0}),
        rows: [0; 4],
        plans: 0,
        private: BTreeMap::new(),
        objects: json!({}),
        multipart: json!({}),
        releases: BTreeMap::new(),
        pointer_release: 0,
    };
    let after = State {
        selection: json!({"release_id":1,"generation":1}),
        rows: [1, 1, 1, 0],
        plans: 1,
        private: BTreeMap::new(),
        objects: json!({}),
        multipart: json!({}),
        releases: BTreeMap::from([(1, sealed.clone())]),
        pointer_release: 1,
    };
    let mut publication = Publication {
        plan: json!({"assets":assets,"missing_blobs":site.iter().map(|(sha,size)|json!({"sha256":sha,"size":size})).collect::<Vec<_>>(),"cdn_uploads":uploads}),
        deployment: json!({"version":1,"operation_id":operation,"deploy_id":deploy,"website_id":1,
            "branch":descriptor["branch"],"manifest_id":digest(&serde_json::to_vec(&manifest).unwrap()),
            "expected_generation":0,"state":"committed","result":"succeeded","release_id":1,"generation":1,
            "manifest":manifest,"error":null,"attempt":1,"original_evidence":null}),
        envelopes: [sealed.clone(), sealed.clone(), sealed.clone()],
        metadata: [metadata.clone(), metadata.clone(), metadata],
        sealed_manifest: manifest,
        private_calls: site
            .values()
            .map(|size| json!({"method":"PUT","bytes":size}))
            .collect(),
        trace: json!({"single_PUT":3,"multipart_create":1,"multipart_part":2,"multipart_complete":1,"sdk_retry_attempts":0,"multipart_abort":0,"whole_file_GET":0,"cdn_GET":0,"LIST":1,"targeted_HEAD":4}),
        uploaded_lengths: cdn.values().copied().collect(),
        multipart_lengths: vec![1, LIMIT as u64],
        stdout: "published".into(),
    };
    check_publication(
        &descriptor,
        &expected,
        &known,
        &before,
        &after,
        &publication,
        &[],
    )
    .unwrap();
    for field in ["version", "website_id", "branch", "operation_id", "deploy_id", "manifest_id",
        "expected_generation", "state", "result", "generation", "error", "original_evidence"] {
        let original = publication.deployment.clone();
        publication.deployment[field] = json!("foreign");
        assert!(check_publication(&descriptor, &expected, &known, &before, &after, &publication, &[]).is_err(), "{field}");
        publication.deployment = original;
    }
    for field in ["original_evidence", "result", "attempt"] {
        let original = publication.deployment.clone();
        publication.deployment.as_object_mut().unwrap().remove(field);
        assert!(check_publication(&descriptor, &expected, &known, &before, &after, &publication, &[]).is_err(), "{field}");
        publication.deployment = original;
    }
    publication.envelopes[0].insert("token".into(), json!({"size":6,"sha256":digest(b"secret")}));
    assert!(check_publication(
        &descriptor,
        &expected,
        &known,
        &before,
        &after,
        &publication,
        &[]
    )
    .unwrap_err()
    .to_string()
    .contains("private/configuration"));
    publication.envelopes[0].remove("token");
    publication.uploaded_lengths[0] += 1;
    assert!(check_publication(
        &descriptor,
        &expected,
        &known,
        &before,
        &after,
        &publication,
        &[]
    )
    .unwrap_err()
    .to_string()
    .contains("wire bytes"));
    publication.uploaded_lengths[0] -= 1;
    publication.envelopes[1]
        .get_mut("public/index.html")
        .unwrap()["sha256"] = json!(digest(b"wrong"));
    assert!(check_publication(
        &descriptor,
        &expected,
        &known,
        &before,
        &after,
        &publication,
        &[]
    )
    .unwrap_err()
    .to_string()
    .contains("public bytes"));
}

#[test]
fn dry_run_rejects_real_storage_mutation_and_mutating_requests() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("blob"), b"retained").unwrap();
    let mut before = state();
    before.private = snapshot(root.path()).unwrap();
    let expected = inventory(&contents("A").unwrap());
    let mut known = Known::default();
    known.retain(&expected);
    let comparison = known.comparison(&expected, &expected);
    let mut observed = DryObservation {
        private_calls: vec![json!({"method":"POST","path":"inspect","bytes":0})],
        provider_requests: vec![
            json!({"method":"GET","query":{"list-type":"2"}}),
            json!({"method":"HEAD"}),
        ],
        trace: json!({"whole_file_GET":0,"single_PUT":0,"multipart_create":0,"multipart_part":0,"multipart_complete":0,"multipart_abort":0}),
    };
    check_dry(
        &expected,
        &expected,
        &known,
        &before,
        &before,
        &comparison,
        &observed,
    )
    .unwrap();
    fs::write(root.path().join("blob"), b"mutation").unwrap();
    let mut after = before.clone();
    after.private = snapshot(root.path()).unwrap();
    assert!(check_dry(
        &expected,
        &expected,
        &known,
        &before,
        &after,
        &comparison,
        &observed
    )
    .unwrap_err()
    .to_string()
    .contains("mutated"));
    observed.provider_requests.push(json!({"method":"DELETE"}));
    assert!(check_dry(
        &expected,
        &expected,
        &known,
        &before,
        &before,
        &comparison,
        &observed
    )
    .unwrap_err()
    .to_string()
    .contains("mutating provider"));
    observed.provider_requests.pop();
    let mut wrong = comparison.clone();
    wrong["missing_bytes"] = json!(1);
    assert!(check_dry(&expected, &expected, &known, &before, &before, &wrong, &observed).is_err());
}
