use crate::storage;
use axum::{http::StatusCode, Json};
use deploy_core::*;
use std::{collections::HashMap, fs::File, sync::Arc};
use tokio::sync::{Mutex, RwLock};
pub type Result<T, E = StatusCode> = std::result::Result<T, E>;
pub fn bad(_: impl std::fmt::Display) -> StatusCode {
    StatusCode::BAD_REQUEST
}
pub fn io(e: impl std::fmt::Display) -> StatusCode {
    eprintln!("storage: {e}");
    StatusCode::INTERNAL_SERVER_ERROR
}
pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub struct State {
    /// Keeps the exclusive ownership lock alive until all request state is gone.
    _root: File,
    pub cas: File,
    pub candidates: File,
    pub work: File,
    pub cdn: File,
    pub multipart_root: File,
    pub origin: String,
    pub registry: Mutex<Registry>,
    pub writes: Mutex<()>,
}
#[derive(Default)]
pub struct Registry {
    pub plans: HashMap<String, Arc<Plan>>,
}
pub struct Plan {
    pub request: PlanRequest,
    pub response: PlanResponse,
    pub singles: HashMap<String, FileEntry>,
    pub multiparts: HashMap<String, Arc<Multipart>>,
    pub blobs: std::collections::BTreeMap<String, u64>,
    /// Lock order: lifecycle -> multipart gate -> accepted part -> shared writes.
    /// Writers hold a read guard through installation; finalization holds write.
    pub lifecycle: RwLock<Option<ReleaseManifest>>,
}
impl Plan {
    pub async fn pending(
        &self,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, Option<ReleaseManifest>>> {
        let guard = self.lifecycle.read().await;
        if guard.is_some() {
            return Err(StatusCode::CONFLICT);
        }
        Ok(guard)
    }
}
pub struct Multipart {
    pub entry: FileEntry,
    pub key: String,
    pub parts: Vec<PartSpec>,
    pub root: File,
    pub gate: RwLock<()>,
    pub accepted: Vec<Mutex<Option<String>>>,
}
impl State {
    pub fn new(root: File, cdn: File, origin: String) -> std::io::Result<Self> {
        storage::lock_transfer_root(&root)?;
        let cas = storage::subdirectory(&root, "blobs/sha256")?;
        let candidates = storage::subdirectory(&root, "staging")?;
        let work = storage::subdirectory(&root, "work")?;
        storage::recover_work(&work)?;
        let multipart_root = storage::subdirectory(&work, "multipart")?;
        Ok(Self {
            _root: root,
            cas,
            candidates,
            work,
            cdn,
            multipart_root,
            origin,
            registry: Mutex::new(Registry::default()),
            writes: Mutex::new(()),
        })
    }
    pub async fn get(&self, id: &str) -> Result<Arc<Plan>> {
        self.registry
            .lock()
            .await
            .plans
            .get(id)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)
    }
}
/// Registration, not candidate visibility, is the authority for live transfers.
pub async fn status(
    axum::extract::State(state): axum::extract::State<Arc<State>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<StatusCode> {
    state.get(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(serde::Serialize)]
pub struct InspectResponse {
    pub missing_blobs: Vec<Blob>,
}

fn missing_blobs(
    state: &State,
    blobs: &std::collections::BTreeMap<String, u64>,
) -> Result<Vec<Blob>> {
    let mut missing = Vec::new();
    for (sha256, size) in blobs {
        if storage::blob(&state.cas, sha256, *size)
            .map_err(bad)?
            .is_none()
        {
            missing.push(Blob {
                sha256: sha256.clone(),
                size: *size,
            });
        }
    }
    Ok(missing)
}

pub async fn inspect(
    axum::extract::State(state): axum::extract::State<Arc<State>>,
    Json(mut request): Json<PlanRequest>,
) -> Result<Json<InspectResponse>> {
    request.files = canonical_inventory(&request).map_err(bad)?;
    if request
        .files
        .iter()
        .any(|entry| entry.role != AssetRole::SiteFile)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let blobs = site_blobs(&request.files)
        .into_iter()
        .map(|blob| (blob.sha256, blob.size))
        .collect();
    Ok(Json(InspectResponse {
        missing_blobs: missing_blobs(&state, &blobs)?,
    }))
}

pub async fn plan(
    axum::extract::State(state): axum::extract::State<Arc<State>>,
    Json(mut request): Json<PlanRequest>,
) -> Result<Json<PlanResponse>> {
    request.files = canonical_inventory(&request).map_err(bad)?;
    let plan_id = id();
    let mut response = PlanResponse {
        plan_id: plan_id.clone(),
        missing_blobs: vec![],
        assets: vec![],
        cdn_uploads: vec![],
    };
    let blobs: std::collections::BTreeMap<_, _> = site_blobs(&request.files)
        .into_iter()
        .map(|blob| (blob.sha256, blob.size))
        .collect();
    response.missing_blobs = missing_blobs(&state, &blobs)?;
    let mut singles = HashMap::new();
    let mut multiparts = HashMap::new();
    let mut keys = std::collections::HashSet::new();
    for entry in &request.files {
        if entry.role == AssetRole::SiteFile {
            continue;
        }
        let key = cdn_object_key(&request.site, &entry.path, &entry.sha256).map_err(bad)?;
        storage::check(&state.cdn, &key).map_err(bad)?;
        let url = format!("{}/v0/s3/object/{}", state.origin, encode_path(&key));
        response.assets.push(ResolvedAsset {
            path: entry.path.clone(),
            key: key.clone(),
            url: url.clone(),
            size: entry.size,
            sha256: entry.sha256.clone(),
        });
        if !keys.insert(key.clone()) {
            continue;
        }
        match storage::read(&state.cdn, &key) {
            Ok(file) => {
                if hash_reader(file).map_err(io)? == (entry.size, entry.sha256.clone()) {
                    continue;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(bad(e)),
        }
        if entry.size <= CHUNK_BYTES {
            let token = id();
            response.cdn_uploads.push(CdnUploadPlan::SinglePut {
                path: entry.path.clone(),
                key,
                url: url.clone(),
                put_url: format!("{url}?upload_token={token}"),
                size: entry.size,
                sha256: entry.sha256.clone(),
                headers: Default::default(),
            });
            singles.insert(token, entry.clone());
        } else {
            let upload_id = id();
            let parts = plan_parts(entry.size, CHUNK_BYTES).map_err(bad)?;
            let root = storage::subdirectory(&state.multipart_root, &upload_id).map_err(io)?;
            let urls = parts
                .iter()
                .map(|p| PresignedPart {
                    part_number: p.part_number,
                    offset: p.offset,
                    length: p.length,
                    put_url: format!(
                        "{}/v0/s3/multipart/{upload_id}/{}",
                        state.origin, p.part_number
                    ),
                    headers: Default::default(),
                })
                .collect();
            let accepted = parts.iter().map(|_| Mutex::new(None)).collect();
            response.cdn_uploads.push(CdnUploadPlan::Multipart {
                path: entry.path.clone(),
                key: key.clone(),
                url,
                upload_id: upload_id.clone(),
                part_size: CHUNK_BYTES,
                parts: urls,
            });
            multiparts.insert(
                upload_id,
                Arc::new(Multipart {
                    entry: entry.clone(),
                    key,
                    parts,
                    root,
                    gate: RwLock::new(()),
                    accepted,
                }),
            );
        }
    }
    let saved = Arc::new(Plan {
        request: request.clone(),
        response: response.clone(),
        singles,
        multiparts,
        blobs,
        lifecycle: RwLock::new(None),
    });
    let mut registry = state.registry.lock().await;
    registry.plans.insert(plan_id, saved);
    Ok(Json(response))
}
#[cfg(test)]
mod tests {
    use super::*;
    fn state(dir: &std::path::Path) -> Arc<State> {
        Arc::new(
            State::new(
                storage::directory(&dir.join("site")).unwrap(),
                storage::directory(&dir.join("cdn")).unwrap(),
                "http://127.0.0.1:1".into(),
            )
            .unwrap(),
        )
    }
    fn request() -> PlanRequest {
        PlanRequest {
            site: "test".into(),
            target: "live".into(),
            files: vec![FileEntry {
                path: "a/logo".into(),
                size: 3,
                sha256: hash_reader(&b"abc"[..]).unwrap().1,
                role: AssetRole::CdnAsset,
            }],
        }
    }
    struct TestConfig {
        directory: tempfile::TempDir,
        state: Arc<State>,
    }
    impl TestConfig {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let state = state(directory.path());
            Self { directory, state }
        }
        fn snapshot(&self) -> std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
            fn visit(
                root: &std::path::Path,
                path: &std::path::Path,
                entries: &mut std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
            ) {
                for entry in std::fs::read_dir(path).unwrap() {
                    let path = entry.unwrap().path();
                    let relative = path.strip_prefix(root).unwrap().to_owned();
                    if path.is_dir() {
                        entries.insert(relative, None);
                        visit(root, &path, entries);
                    } else {
                        entries.insert(relative, Some(std::fs::read(path).unwrap()));
                    }
                }
            }
            let mut entries = std::collections::BTreeMap::new();
            visit(self.directory.path(), self.directory.path(), &mut entries);
            entries
        }
    }
    fn site_request() -> PlanRequest {
        let mut request = request();
        request.files[0].role = AssetRole::SiteFile;
        request
    }
    #[tokio::test]
    async fn restart_loses_capabilities_preserves_candidates_and_reuses_verified_blobs() {
        use axum::extract::{Path, Query, State as ExtractState};
        let d = tempfile::tempdir().unwrap();
        let s = state(d.path());
        let site = site_request();
        let digest = site.files[0].sha256.clone();
        let p = plan(ExtractState(s.clone()), Json(site.clone()))
            .await
            .unwrap()
            .0;
        crate::uploads::site(
            ExtractState(s.clone()),
            Path((p.plan_id.clone(), digest.clone())),
            axum::body::Body::from("abc"),
        )
        .await
        .unwrap();
        let initial_manifest =
            crate::finalize::finalize(ExtractState(s.clone()), Path(p.plan_id.clone()))
                .await
                .unwrap()
                .0;
        let mut cdn = request();
        let mut large = cdn.files[0].clone();
        large.path = "large".into();
        large.size = CHUNK_BYTES + 1;
        large.sha256 = hash_reader(&b"large"[..]).unwrap().1;
        cdn.files.push(large);
        let uploads = plan(ExtractState(s.clone()), Json(cdn)).await.unwrap().0;
        let (key, token) = match &uploads.cdn_uploads[0] {
            CdnUploadPlan::SinglePut { key, put_url, .. } => (
                key.clone(),
                put_url.split_once("upload_token=").unwrap().1.to_owned(),
            ),
            _ => panic!("expected single capability"),
        };
        let upload_id = match &uploads.cdn_uploads[1] {
            CdnUploadPlan::Multipart { upload_id, .. } => upload_id.clone(),
            _ => panic!("expected multipart capability"),
        };
        let work = d.path().join("site/work");
        std::fs::create_dir_all(work.join("candidate-interrupted/public")).unwrap();
        std::fs::write(work.join("candidate-interrupted/public/partial"), b"bad").unwrap();
        let unknown = d.path().join("site/staging/unresolved");
        std::fs::create_dir_all(&unknown).unwrap();
        std::fs::write(unknown.join("release.json"), b"{").unwrap();
        let completed = d.path().join("site/staging").join(&p.plan_id);
        let metadata = std::fs::read(completed.join("release.json")).unwrap();
        // A second process cannot clean roots owned by still-live sessions.
        assert!(State::new(
            storage::directory(&d.path().join("site")).unwrap(),
            storage::directory(&d.path().join("cdn")).unwrap(),
            "http://127.0.0.1:1".into(),
        )
        .is_err());
        assert!(work.join("candidate-interrupted/public/partial").exists());
        drop(s);
        let s = state(d.path());
        assert_eq!(
            status(ExtractState(s.clone()), Path(p.plan_id.clone()))
                .await
                .err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            crate::finalize::finalize(ExtractState(s.clone()), Path(p.plan_id.clone()))
                .await
                .err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            crate::uploads::site(
                ExtractState(s.clone()),
                Path((p.plan_id, digest)),
                axum::body::Body::from("abc")
            )
            .await
            .err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            crate::uploads::object(
                ExtractState(s.clone()),
                Path(key),
                Query(HashMap::from([("upload_token".into(), token)])),
                axum::body::Body::from("abc"),
            )
            .await
            .err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            crate::multipart::part(
                ExtractState(s.clone()),
                Path((upload_id, 1)),
                axum::body::Body::from("abc")
            )
            .await
            .err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            std::fs::read(completed.join("release.json")).unwrap(),
            metadata
        );
        assert_eq!(
            std::fs::read(completed.join("public/a/logo")).unwrap(),
            b"abc"
        );
        assert_eq!(std::fs::read(unknown.join("release.json")).unwrap(), b"{");
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 1); // fresh empty multipart/
        assert_eq!(
            std::fs::read_dir(work.join("multipart")).unwrap().count(),
            0
        );
        let fresh = plan(ExtractState(s.clone()), Json(site)).await.unwrap().0;
        assert!(fresh.missing_blobs.is_empty());
        assert_eq!(
            status(ExtractState(s.clone()), Path(fresh.plan_id.clone()))
                .await
                .unwrap(),
            StatusCode::NO_CONTENT
        );
        let fresh_manifest = crate::finalize::finalize(ExtractState(s), Path(fresh.plan_id))
            .await
            .unwrap()
            .0;
        assert_eq!(fresh_manifest.files, initial_manifest.files);
    }
    #[tokio::test]
    async fn inspect_verifies_missing_cas_without_plans_or_filesystem_changes() {
        use std::io::Write;
        let config = TestConfig::new();
        let mut request = site_request();
        let mut alias = request.files[0].clone();
        alias.path = "alias".into();
        request.files.push(alias);
        let missing = FileEntry {
            path: "missing".into(),
            size: 3,
            sha256: hash_reader(&b"xyz"[..]).unwrap().1,
            role: AssetRole::SiteFile,
        };
        request.files.push(missing.clone());
        let before = config.snapshot();
        for _ in 0..2 {
            let inspected = inspect(
                axum::extract::State(config.state.clone()),
                Json(request.clone()),
            )
            .await
            .unwrap()
            .0;
            assert_eq!(inspected.missing_blobs, site_blobs(&request.files));
            assert!(config.state.registry.lock().await.plans.is_empty());
            assert_eq!(config.snapshot(), before);
        }
        let mut temporary = storage::Temporary::new(&config.state.cas).unwrap();
        temporary.file.write_all(b"abc").unwrap();
        storage::install_blob(temporary, &config.state.cas, &request.files[0].sha256, 3).unwrap();
        let existing = plan(
            axum::extract::State(config.state.clone()),
            Json(PlanRequest {
                site: "existing".into(),
                target: "live".into(),
                files: vec![],
            }),
        )
        .await
        .unwrap()
        .0;
        let saved = config.state.get(&existing.plan_id).await.unwrap();
        let before = config.snapshot();
        request.site = "another-site".into();
        request.target = "preview".into();
        let inspected = inspect(axum::extract::State(config.state.clone()), Json(request))
            .await
            .unwrap()
            .0;
        assert_eq!(
            inspected.missing_blobs,
            vec![Blob {
                sha256: missing.sha256,
                size: 3
            }]
        );
        assert_eq!(
            serde_json::to_value(&inspected)
                .unwrap()
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["missing_blobs"],
        );
        let registry = config.state.registry.lock().await;
        assert_eq!(registry.plans.len(), 1);
        assert!(Arc::ptr_eq(
            registry.plans.get(&existing.plan_id).unwrap(),
            &saved
        ));
        drop(registry);
        assert_eq!(config.snapshot(), before);
    }
    #[tokio::test]
    async fn inspect_rejects_cdn_and_invalid_inventory_without_side_effects() {
        let config = TestConfig::new();
        let before = config.snapshot();
        let mut invalid = vec![request()];
        let mut large_cdn = request();
        large_cdn.files[0].size = CHUNK_BYTES + 1;
        invalid.push(large_cdn);
        let mut site = site_request();
        site.site = "INVALID".into();
        invalid.push(site);
        let mut target = site_request();
        target.target = "../live".into();
        invalid.push(target);
        let mut path = site_request();
        path.files[0].path = "../unsafe".into();
        invalid.push(path);
        let mut duplicate = site_request();
        duplicate.files.push(duplicate.files[0].clone());
        invalid.push(duplicate);
        let mut oversized = site_request();
        oversized.files[0].size = CHUNK_BYTES + 1;
        invalid.push(oversized);
        for request in invalid {
            assert_eq!(
                inspect(axum::extract::State(config.state.clone()), Json(request))
                    .await
                    .err(),
                Some(StatusCode::BAD_REQUEST),
            );
            assert!(config.state.registry.lock().await.plans.is_empty());
            assert_eq!(config.snapshot(), before);
        }
    }
    #[tokio::test]
    async fn inspect_rejects_corrupt_existing_cas_without_mutation() {
        use std::io::Write;
        let config = TestConfig::new();
        let request = site_request();
        let digest = &request.files[0].sha256;
        let mut temporary = storage::Temporary::new(&config.state.cas).unwrap();
        temporary.file.write_all(b"abc").unwrap();
        storage::install_blob(temporary, &config.state.cas, digest, 3).unwrap();
        std::fs::write(
            config
                .directory
                .path()
                .join("site/blobs/sha256")
                .join(storage::blob_path(digest).unwrap()),
            b"bad",
        )
        .unwrap();
        let before = config.snapshot();
        assert_eq!(
            inspect(axum::extract::State(config.state.clone()), Json(request))
                .await
                .err(),
            Some(StatusCode::BAD_REQUEST),
        );
        assert!(config.state.registry.lock().await.plans.is_empty());
        assert_eq!(config.snapshot(), before);
    }
    #[tokio::test]
    async fn identity_aliases_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let s = state(dir.path());
        let mut r = request();
        r.site = "INVALID".into();
        assert!(plan(axum::extract::State(s.clone()), Json(r))
            .await
            .is_err());
        assert!(s.registry.lock().await.plans.is_empty());
        let mut r = request();
        let mut alias = r.files[0].clone();
        alias.path = "b/logo".into();
        r.files.push(alias);
        let a = plan(axum::extract::State(s.clone()), Json(r.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(a.assets.len(), 2);
        assert_eq!(a.cdn_uploads.len(), 1);
        r.files.reverse();
        let b = plan(axum::extract::State(s.clone()), Json(r.clone()))
            .await
            .unwrap()
            .0;
        assert_ne!(a.plan_id, b.plan_id);
        let mut t = storage::Temporary::new(&s.cdn).unwrap();
        std::io::Write::write_all(&mut t.file, b"bad").unwrap();
        t.install(&s.cdn, &a.assets[0].key).unwrap();
        assert_eq!(
            plan(axum::extract::State(s.clone()), Json(r.clone()))
                .await
                .unwrap()
                .0
                .cdn_uploads
                .len(),
            1
        );
        let mut t = storage::Temporary::new(&s.cdn).unwrap();
        std::io::Write::write_all(&mut t.file, b"abc").unwrap();
        t.install(&s.cdn, &a.assets[0].key).unwrap();
        let c = plan(axum::extract::State(s.clone()), Json(r.clone()))
            .await
            .unwrap()
            .0;
        assert!(c.cdn_uploads.is_empty());
        assert_eq!(c.assets.len(), 2);
        r.files.pop();
        assert!(plan(axum::extract::State(s.clone()), Json(r)).await.is_ok());
        let mut foreign = request();
        foreign.site = "other".into();
        foreign.target = "preview".into();
        let other = plan(axum::extract::State(s.clone()), Json(foreign))
            .await
            .unwrap()
            .0;
        assert_ne!(a.assets[0].key, other.assets[0].key);
        let saved = s.get(&other.plan_id).await.unwrap();
        assert_eq!(saved.request.site, "other");
        assert_eq!(saved.request.target, "preview");
    }
    #[tokio::test]
    async fn changing_site_inventories_and_verified_cas() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let s = state(dir.path());
        let mut r = request();
        r.files[0].role = AssetRole::SiteFile;
        let mut alias = r.files[0].clone();
        alias.path = "alias".into();
        r.files.push(alias);
        let a = plan(axum::extract::State(s.clone()), Json(r.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(
            a.missing_blobs,
            vec![Blob {
                sha256: r.files[0].sha256.clone(),
                size: 3
            }]
        );
        let mut t = storage::Temporary::new(&s.cas).unwrap();
        t.file.write_all(b"abc").unwrap();
        storage::install_blob(t, &s.cas, &r.files[0].sha256, 3).unwrap();
        r.files.remove(0);
        let b = plan(axum::extract::State(s.clone()), Json(r.clone()))
            .await
            .unwrap()
            .0;
        assert!(b.missing_blobs.is_empty());
        assert_eq!(s.get(&a.plan_id).await.unwrap().request.files.len(), 2);
        assert_eq!(s.get(&b.plan_id).await.unwrap().request.files.len(), 1);
        r.files.clear();
        assert!(plan(axum::extract::State(s.clone()), Json(r))
            .await
            .unwrap()
            .0
            .missing_blobs
            .is_empty());
        let blob = &a.missing_blobs[0];
        std::fs::write(
            dir.path()
                .join("site/blobs/sha256")
                .join(storage::blob_path(&blob.sha256).unwrap()),
            b"bad",
        )
        .unwrap();
        let mut r = request();
        r.files[0].role = AssetRole::SiteFile;
        assert_eq!(
            plan(axum::extract::State(s), Json(r)).await.err(),
            Some(StatusCode::BAD_REQUEST)
        );
    }
}
