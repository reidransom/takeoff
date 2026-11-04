use crate::storage;
use axum::{http::StatusCode, Json};
use deploy_core::*;
use std::{
    collections::HashMap,
    fs::File,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::sync::{watch, Mutex, RwLock};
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
#[derive(Clone, Debug, clap::Args)]
pub struct Limits {
    #[arg(long, default_value_t = 2 * 1024 * 1024)]
    pub max_manifest_bytes: usize,
    #[arg(long, default_value_t = 128)]
    pub max_pending_plans: usize,
    #[arg(long, default_value_t = 16)]
    pub max_concurrent_uploads: usize,
    #[arg(long, default_value_t = 10 * 1024 * 1024 * 1024)]
    pub max_temporary_bytes: u64,
    #[arg(long, default_value_t = 3600)]
    pub plan_ttl_seconds: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pending_plans: 128,
            max_manifest_bytes: 2 * 1024 * 1024,
            max_concurrent_uploads: 16,
            max_temporary_bytes: 10 * 1024 * 1024 * 1024,
            plan_ttl_seconds: 3600,
        }
    }
}
#[derive(Default)]
struct Usage {
    bytes: u64,
    plans: usize,
    uploads: usize,
}
pub struct Resources {
    limits: Limits,
    usage: StdMutex<Usage>,
}
pub struct Reservation {
    resources: Arc<Resources>,
    bytes: u64,
    plans: usize,
    uploads: usize,
}
impl Resources {
    fn reserve(self: &Arc<Self>, bytes: u64, plans: usize, uploads: usize) -> Result<Reservation> {
        let mut usage = self.usage.lock().unwrap();
        if plans > self.limits.max_pending_plans.saturating_sub(usage.plans)
            || uploads
                > self
                    .limits
                    .max_concurrent_uploads
                    .saturating_sub(usage.uploads)
        {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        if bytes > self.limits.max_temporary_bytes.saturating_sub(usage.bytes) {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        usage.bytes += bytes;
        usage.plans += plans;
        usage.uploads += uploads;
        Ok(Reservation {
            resources: self.clone(),
            bytes,
            plans,
            uploads,
        })
    }
}
impl Reservation {
    fn add_bytes(&mut self, bytes: u64) -> Result<()> {
        let mut extra = self.resources.reserve(bytes, 0, 0)?;
        self.bytes += extra.bytes;
        extra.bytes = 0;
        Ok(())
    }
    /// A failed unlink must not make still-allocated bytes available again.
    pub fn preserve(mut self) {
        self.bytes = 0;
        self.plans = 0;
        self.uploads = 0;
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut usage = self.resources.usage.lock().unwrap();
        usage.bytes -= self.bytes;
        usage.plans -= self.plans;
        usage.uploads -= self.uploads;
    }
}
pub struct State {
    pub cas: File,
    pub candidates: File,
    pub work: File,
    pub cdn: File,
    pub multipart_root: File,
    pub origin: String,
    pub registry: Mutex<Registry>,
    /// Lock order: collection -> lifecycle -> multipart/writes. GC takes write
    /// and never waits for lifecycle; every CAS reference transition takes read.
    pub collection: RwLock<()>,
    pub writes: Mutex<()>,
    pub resources: Arc<Resources>,
    retained: StdMutex<HashMap<String, Reservation>>,
    cleanup: Mutex<()>,
    /// Declared last so registry cleanup finishes before root ownership unlocks.
    _root: File,
}

/// Owns the physical-byte charge until work is removed or retained as evidence.
pub struct ChargedCandidate<'a> {
    candidate: storage::Candidate,
    reservation: Option<Reservation>,
    state: &'a State,
}
impl ChargedCandidate<'_> {
    pub fn root(&self) -> &File {
        &self.candidate.root
    }
    pub fn publish(mut self, id: &str, deadline: tokio::time::Instant) -> std::io::Result<()> {
        let result = self.candidate.publish(&self.state.candidates, id, deadline);
        // Rename visibility outlives failure of either directory sync.
        if self.candidate.published() {
            self.state
                .retained
                .lock()
                .unwrap()
                .insert(id.to_owned(), self.reservation.take().unwrap());
        }
        result
    }
}
impl Drop for ChargedCandidate<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.candidate.cleanup() {
            eprintln!("candidate cleanup: {error}");
            if let Some(reservation) = self.reservation.take() {
                reservation.preserve();
            }
        }
    }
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
    /// After collection: lifecycle -> multipart gate -> accepted part -> shared writes.
    /// Writers hold a read guard through installation; finalization holds write.
    pub lifecycle: RwLock<Option<ReleaseManifest>>,
    pub expires: tokio::time::Instant,
    closed: watch::Sender<bool>,
    reservation: StdMutex<Option<(Reservation, Reservation)>>,
}
impl Plan {
    pub fn open(&self) -> Result<()> {
        if *self.closed.borrow() || tokio::time::Instant::now() >= self.expires {
            return Err(StatusCode::GONE);
        }
        Ok(())
    }
    pub async fn stopped(&self) {
        let mut closed = self.closed.subscribe();
        if *closed.borrow() {
            return;
        }
        tokio::select! {
            _ = closed.changed() => {},
            _ = tokio::time::sleep_until(self.expires) => {},
        }
    }
    pub async fn pending(
        &self,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, Option<ReleaseManifest>>> {
        self.open()?;
        let guard = self.lifecycle.read().await;
        self.open()?;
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
    parent: File,
    id: String,
}
impl Drop for Multipart {
    fn drop(&mut self) {
        if let Err(error) = storage::remove_tree(&self.parent, &self.id) {
            eprintln!("multipart cleanup: {error}");
        }
    }
}
impl State {
    #[cfg(test)]
    pub fn new(root: File, cdn: File, origin: String) -> std::io::Result<Self> {
        Self::with_limits(root, cdn, origin, Limits::default())
    }
    pub fn with_limits(
        root: File,
        cdn: File,
        origin: String,
        limits: Limits,
    ) -> std::io::Result<Self> {
        if limits.max_manifest_bytes == 0
            || limits.max_pending_plans == 0
            || limits.max_concurrent_uploads == 0
            || limits.max_temporary_bytes == 0
            || limits.plan_ttl_seconds == 0
            || tokio::time::Instant::now()
                .checked_add(Duration::from_secs(limits.plan_ttl_seconds))
                .is_none()
        {
            return Err(std::io::Error::other(
                "resource limits must be positive and TTL representable",
            ));
        }
        storage::lock_transfer_root(&root)?;
        let cas = storage::subdirectory(&root, "blobs/sha256")?;
        let candidates = storage::subdirectory(&root, "staging")?;
        let work = storage::subdirectory(&root, "work")?;
        storage::recover_work(&work)?;
        let multipart_root = storage::subdirectory(&work, "multipart")?;
        let resources = Arc::new(Resources {
            limits,
            usage: StdMutex::new(Usage::default()),
        });
        let mut retained = HashMap::new();
        for (id, bytes) in storage::candidate_bytes(&candidates)? {
            let mut usage = resources.usage.lock().unwrap();
            usage.bytes = usage
                .bytes
                .checked_add(bytes)
                .ok_or_else(|| std::io::Error::other("candidate byte count overflow"))?;
            drop(usage);
            retained.insert(
                id,
                Reservation {
                    resources: resources.clone(),
                    bytes,
                    plans: 0,
                    uploads: 0,
                },
            );
        }
        Ok(Self {
            _root: root,
            cas,
            candidates,
            work,
            cdn,
            multipart_root,
            origin,
            registry: Mutex::new(Registry::default()),
            collection: RwLock::new(()),
            writes: Mutex::new(()),
            resources,
            retained: StdMutex::new(retained),
            cleanup: Mutex::new(()),
        })
    }
    pub async fn get(&self, id: &str) -> Result<Arc<Plan>> {
        let plan = self
            .registry
            .lock()
            .await
            .plans
            .get(id)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?;
        plan.open()?;
        Ok(plan)
    }
    pub fn upload(&self, bytes: u64) -> Result<Reservation> {
        self.resources.reserve(bytes, 0, 1)
    }
    pub fn candidate(&self, bytes: u64) -> Result<ChargedCandidate<'_>> {
        let reservation = self.resources.reserve(bytes, 0, 0)?;
        let candidate = storage::Candidate::new(&self.work).map_err(io)?;
        Ok(ChargedCandidate {
            candidate,
            reservation: Some(reservation),
            state: self,
        })
    }
    /// One service-owned worker bounds expiry bookkeeping independently of how
    /// many plans were created and explicitly closed during their TTL.
    pub async fn expire_plans(&self) {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            self.expire().await;
        }
    }
    async fn expire(&self) {
        let expired = {
            let registry = self.registry.lock().await;
            let now = tokio::time::Instant::now();
            registry
                .plans
                .iter()
                .filter(|(_, plan)| now >= plan.expires)
                .map(|(id, plan)| {
                    // Revoke every expired writer before waiting for any drain.
                    plan.closed.send_replace(true);
                    id.clone()
                })
                .collect::<Vec<_>>()
        };
        for id in expired {
            // Visible candidates belong to Dash, including ambiguous finalizes.
            // Failed local removal keeps the plan and reservation for the next
            // pass; it must not turn a still-allocated payload into free quota.
            if let Err(error) = self.finish(&id, false).await {
                eprintln!("plan expiry: {id}: {error}");
            }
        }
    }
    pub async fn close(&self, id: &str) -> Result<()> {
        self.finish(id, true).await
    }
    async fn finish(&self, id: &str, remove_candidate: bool) -> Result<()> {
        // Set the signal before waiting for readers: stalled bodies must wake.
        let plan = self.registry.lock().await.plans.get(id).cloned();
        if let Some(plan) = &plan {
            plan.closed.send_replace(true);
        }
        let _collection = self.collection.read().await;
        let _cleanup = self.cleanup.lock().await;
        let _lifecycle = match &plan {
            Some(plan) => Some(plan.lifecycle.write().await),
            None => None,
        };
        if remove_candidate {
            storage::remove_tree(&self.candidates, id).map_err(io)?;
            self.retained.lock().unwrap().remove(id);
        }
        if let Some(plan) = &plan {
            for upload in plan.multiparts.values() {
                storage::remove_tree(&self.multipart_root, &upload.id).map_err(io)?;
            }
            plan.reservation.lock().unwrap().take();
        }
        self.registry.lock().await.plans.remove(id);
        Ok(())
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
/// Exact requested UUIDs may clean retained restart evidence; never sweep others.
pub async fn delete(
    axum::extract::State(state): axum::extract::State<Arc<State>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<StatusCode> {
    if uuid::Uuid::parse_str(&id).is_err() {
        return Ok(StatusCode::NO_CONTENT);
    }
    // Cleanup continues even if the caller disconnects while waiting.
    tokio::spawn(async move { state.close(&id).await })
        .await
        .map_err(io)??;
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
    let _collection = state.collection.read().await;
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

pub async fn plan_http(
    axum::extract::State(state): axum::extract::State<Arc<State>>,
    headers: axum::http::HeaderMap,
    Json(request): Json<PlanRequest>,
) -> Result<Json<PlanResponse>> {
    let now = tokio::time::Instant::now();
    let mut expires = now + Duration::from_secs(state.resources.limits.plan_ttl_seconds);
    if let Some(header) = headers.get("x-deploy-expires-at") {
        let seconds: u64 = header.to_str().map_err(bad)?.parse().map_err(bad)?;
        let deadline = std::time::UNIX_EPOCH
            .checked_add(Duration::from_secs(seconds))
            .ok_or(StatusCode::BAD_REQUEST)?;
        let remaining = deadline
            .duration_since(std::time::SystemTime::now())
            .map_err(|_| StatusCode::GONE)?;
        if let Some(deadline) = now.checked_add(remaining) {
            expires = expires.min(deadline);
        }
    }
    create_plan(state, request, expires).await
}
#[cfg(test)]
pub async fn plan(
    axum::extract::State(state): axum::extract::State<Arc<State>>,
    Json(request): Json<PlanRequest>,
) -> Result<Json<PlanResponse>> {
    let expires =
        tokio::time::Instant::now() + Duration::from_secs(state.resources.limits.plan_ttl_seconds);
    create_plan(state, request, expires).await
}
async fn create_plan(
    state: Arc<State>,
    mut request: PlanRequest,
    expires: tokio::time::Instant,
) -> Result<Json<PlanResponse>> {
    let _collection = state.collection.read().await;
    if tokio::time::Instant::now() >= expires {
        return Err(StatusCode::GONE);
    }
    request.files = canonical_inventory(&request).map_err(bad)?;
    let pending = state.resources.reserve(0, 1, 0)?;
    let mut multipart_reservation = state.resources.reserve(0, 0, 0)?;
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
            multipart_reservation.add_bytes(
                entry
                    .size
                    .checked_mul(2)
                    .ok_or(StatusCode::PAYLOAD_TOO_LARGE)?,
            )?;
            let upload_id = id();
            let parts = plan_parts(entry.size, CHUNK_BYTES).map_err(bad)?;
            let parent = state.multipart_root.try_clone().map_err(io)?;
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
                upload_id.clone(),
                Arc::new(Multipart {
                    entry: entry.clone(),
                    key,
                    parts,
                    root,
                    gate: RwLock::new(()),
                    accepted,
                    parent,
                    id: upload_id.clone(),
                }),
            );
        }
    }
    if tokio::time::Instant::now() >= expires {
        return Err(StatusCode::GONE);
    }
    let saved = Arc::new(Plan {
        request: request.clone(),
        response: response.clone(),
        singles,
        multiparts,
        blobs,
        lifecycle: RwLock::new(None),
        expires,
        closed: watch::channel(false).0,
        reservation: StdMutex::new(Some((pending, multipart_reservation))),
    });
    state
        .registry
        .lock()
        .await
        .plans
        .insert(plan_id.clone(), saved);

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
        crate::multipart::part(
            ExtractState(s.clone()),
            Path((upload_id.clone(), 2)),
            axum::body::Body::from("x"),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(
                d.path()
                    .join("site/work/multipart")
                    .join(&upload_id)
                    .join("part-2")
            )
            .unwrap(),
            b"x"
        );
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
    fn limited(dir: &std::path::Path, bytes: u64, plans: usize, uploads: usize) -> Arc<State> {
        Arc::new(
            State::with_limits(
                storage::directory(&dir.join("site")).unwrap(),
                storage::directory(&dir.join("cdn")).unwrap(),
                "http://127.0.0.1:1".into(),
                Limits {
                    max_manifest_bytes: 2 * 1024 * 1024,
                    max_temporary_bytes: bytes,
                    max_pending_plans: plans,
                    max_concurrent_uploads: uploads,
                    plan_ttl_seconds: 60,
                },
            )
            .unwrap(),
        )
    }
    fn usage(state: &State) -> (u64, usize, usize) {
        let usage = state.resources.usage.lock().unwrap();
        (usage.bytes, usage.plans, usage.uploads)
    }
    #[tokio::test]
    async fn pending_and_multipart_admission_is_atomic_and_rolls_back() {
        use axum::extract::{Path, State as Extract};
        let d = tempfile::tempdir().unwrap();
        let s = limited(d.path(), 3, 1, 1);
        let (a, b) = tokio::join!(
            plan(Extract(s.clone()), Json(site_request())),
            plan(Extract(s.clone()), Json(site_request())),
        );
        let accepted = match (a, b) {
            (Ok(p), Err(StatusCode::TOO_MANY_REQUESTS))
            | (Err(StatusCode::TOO_MANY_REQUESTS), Ok(p)) => p.0,
            _ => panic!("exactly one pending plan must be authorized"),
        };
        assert_eq!(usage(&s), (0, 1, 0));
        delete(Extract(s.clone()), Path(accepted.plan_id.clone()))
            .await
            .unwrap();
        delete(Extract(s.clone()), Path(accepted.plan_id))
            .await
            .unwrap();
        assert_eq!(usage(&s), (0, 0, 0));
        let mut request = request();
        request.files[0].size = CHUNK_BYTES + 1;
        assert_eq!(
            plan(Extract(s.clone()), Json(request.clone())).await.err(),
            Some(StatusCode::PAYLOAD_TOO_LARGE)
        );
        assert_eq!(usage(&s), (0, 0, 0));
        assert!(storage::inventory(&s.multipart_root).unwrap().is_empty());
        drop(s);
        let bound = 2 * request.files[0].size;
        let s = limited(d.path(), bound, 1, 1);
        let p = plan(Extract(s.clone()), Json(request)).await.unwrap().0;
        assert_eq!(usage(&s), (bound, 1, 0));
        assert!(s.candidate(1).is_err());
        delete(Extract(s.clone()), Path(p.plan_id)).await.unwrap();
        assert_eq!(usage(&s), (0, 0, 0));
        assert!(storage::inventory(&s.multipart_root).unwrap().is_empty());
    }
    #[tokio::test]
    async fn competing_physical_reservations_hold_exact_capacity() {
        let d = tempfile::tempdir().unwrap();
        let s = limited(d.path(), 3, 2, 2);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        std::thread::scope(|scope| {
            let workers = (0..2)
                .map(|_| {
                    let s = s.clone();
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        let reservation = s.candidate(3);
                        barrier.wait();
                        let accepted = reservation.is_ok();
                        drop(reservation);
                        accepted
                    })
                })
                .collect::<Vec<_>>();
            barrier.wait();
            barrier.wait();
            assert_eq!(
                workers
                    .into_iter()
                    .map(|worker| worker.join().unwrap())
                    .filter(|accepted| *accepted)
                    .count(),
                1
            );
        });
        assert_eq!(usage(&s), (0, 0, 0));
        assert_eq!(s.candidate(4).err(), Some(StatusCode::PAYLOAD_TOO_LARGE));
        assert_eq!(usage(&s), (0, 0, 0));
    }
    #[tokio::test]
    async fn stream_abort_disconnect_overflow_and_delete_release_after_close() {
        use axum::{
            body::Body,
            extract::{Path, State as Extract},
        };
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        let d = tempfile::tempdir().unwrap();
        let s = limited(d.path(), 3, 1, 1);
        let p = plan(Extract(s.clone()), Json(site_request()))
            .await
            .unwrap()
            .0;
        let digest = p.missing_blobs[0].sha256.clone();
        let mut cx = Context::from_waker(Waker::noop());
        let (writer, reader) = tokio::io::duplex(1);
        let mut incoming = Box::pin(crate::uploads::site(
            Extract(s.clone()),
            Path((p.plan_id.clone(), digest.clone())),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        assert_eq!(usage(&s), (3, 1, 1));
        assert_eq!(
            crate::uploads::site(
                Extract(s.clone()),
                Path((p.plan_id.clone(), digest.clone())),
                Body::from("abc")
            )
            .await
            .err(),
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
        drop(incoming); // request-task cancellation, not merely EOF
        drop(writer);
        assert_eq!(usage(&s), (0, 1, 0));
        for (body, expected) in [
            ("ab", StatusCode::BAD_REQUEST),
            ("abcd", StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            assert_eq!(
                crate::uploads::site(
                    Extract(s.clone()),
                    Path((p.plan_id.clone(), digest.clone())),
                    Body::from(body)
                )
                .await
                .err(),
                Some(expected)
            );
            assert_eq!(usage(&s), (0, 1, 0));
        }
        let (writer, reader) = tokio::io::duplex(1);
        let mut incoming = Box::pin(crate::uploads::site(
            Extract(s.clone()),
            Path((p.plan_id.clone(), digest.clone())),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        drop(writer); // disconnected stream is short, never a verified blob
        assert_eq!(incoming.await.err(), Some(StatusCode::BAD_REQUEST));
        assert_eq!(usage(&s), (0, 1, 0));
        let (_writer, reader) = tokio::io::duplex(1);
        let mut incoming = Box::pin(crate::uploads::site(
            Extract(s.clone()),
            Path((p.plan_id.clone(), digest.clone())),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        let mut deleting = Box::pin(s.close(&p.plan_id));
        assert!(deleting.as_mut().poll(&mut cx).is_pending());
        assert_eq!(usage(&s), (3, 1, 1)); // cannot reclaim a live inode
        assert_eq!(incoming.await.err(), Some(StatusCode::GONE));
        deleting.await.unwrap();
        assert_eq!(usage(&s), (0, 0, 0));
        assert!(storage::blob(&s.cas, &digest, 3).unwrap().is_none());
        assert_eq!(s.get(&p.plan_id).await.err(), Some(StatusCode::NOT_FOUND));
        let next = plan(Extract(s.clone()), Json(site_request()))
            .await
            .unwrap()
            .0;
        assert_eq!(
            crate::uploads::site(
                Extract(s.clone()),
                Path((next.plan_id.clone(), digest.clone())),
                Body::from("abc")
            )
            .await
            .unwrap(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(usage(&s), (0, 1, 0));
        s.close(&next.plan_id).await.unwrap();
        assert!(storage::blob(&s.cas, &digest, 3).unwrap().is_some());
    }
    fn multipart_request() -> PlanRequest {
        let mut request = request();
        let mut large = request.files[0].clone();
        large.path = "large".into();
        large.size = CHUNK_BYTES + 1;
        large.sha256 = hash_reader(&b"large"[..]).unwrap().1;
        request.files.push(large);
        request
    }
    #[tokio::test(start_paused = true)]
    async fn periodic_expiry_drains_parts_drops_capabilities_and_preserves_live_writer() {
        use axum::{
            body::Body,
            extract::{Path, Query, State as Extract},
        };
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        let d = tempfile::tempdir().unwrap();
        let bound = 2 * (CHUNK_BYTES + 1);
        let s = limited(d.path(), 2 * bound, 2, 2);
        let expired = plan(Extract(s.clone()), Json(multipart_request()))
            .await
            .unwrap()
            .0;
        let saved = s.get(&expired.plan_id).await.unwrap();
        let weak = Arc::downgrade(&saved);
        drop(saved);
        let mut other = multipart_request();
        other.site = "neighbor".into();
        let live = create_plan(
            s.clone(),
            other,
            tokio::time::Instant::now() + Duration::from_secs(120),
        )
        .await
        .unwrap()
        .0;
        let CdnUploadPlan::Multipart { upload_id, .. } = &expired.cdn_uploads[1] else {
            panic!("expected multipart");
        };
        let CdnUploadPlan::Multipart {
            upload_id: live_id, ..
        } = &live.cdn_uploads[1]
        else {
            panic!("expected multipart");
        };
        let CdnUploadPlan::SinglePut { key, put_url, .. } = &expired.cdn_uploads[0] else {
            panic!("expected single capability");
        };
        let token = put_url.split_once("upload_token=").unwrap().1.to_owned();
        let (_writer, reader) = tokio::io::duplex(1);
        let mut incoming = Box::pin(crate::multipart::part(
            Extract(s.clone()),
            Path((upload_id.clone(), 2)),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        assert_eq!(usage(&s), (2 * bound, 2, 1));
        let mut expiry = Box::pin(s.expire_plans());
        assert!(expiry.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(expiry.as_mut().poll(&mut cx).is_pending());
        assert!(s.get(&expired.plan_id).await.is_ok());
        assert!(storage::open_directory(&s.multipart_root, upload_id).is_ok());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(expiry.as_mut().poll(&mut cx).is_pending());
        assert_eq!(usage(&s), (2 * bound, 2, 1)); // wait for the live inode
        assert_eq!(incoming.await.err(), Some(StatusCode::GONE));
        assert!(expiry.as_mut().poll(&mut cx).is_pending());
        assert_eq!(usage(&s), (bound, 1, 0));
        assert!(weak.upgrade().is_none()); // inventory, tokens and parts are gone
        assert_eq!(
            s.get(&expired.plan_id).await.err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert!(storage::open_directory(&s.multipart_root, upload_id).is_err());
        assert_eq!(
            crate::uploads::object(
                Extract(s.clone()),
                Path(key.clone()),
                Query(HashMap::from([("upload_token".into(), token)])),
                Body::from("abc"),
            )
            .await
            .err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            crate::multipart::part(
                Extract(s.clone()),
                Path((upload_id.clone(), 2)),
                Body::from("x"),
            )
            .await
            .err(),
            Some(StatusCode::NOT_FOUND)
        );
        crate::multipart::part(
            Extract(s.clone()),
            Path((live_id.clone(), 2)),
            Body::from("x"),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(
                d.path()
                    .join("site/work/multipart")
                    .join(live_id)
                    .join("part-2")
            )
            .unwrap(),
            b"x"
        );
        s.close(&expired.plan_id).await.unwrap();
        s.close(&expired.plan_id).await.unwrap();
        assert_eq!(usage(&s), (bound, 1, 0));
        assert!(s.get(&live.plan_id).await.is_ok());
        s.close(&live.plan_id).await.unwrap();
        assert_eq!(usage(&s), (0, 0, 0));
    }
    #[tokio::test(start_paused = true)]
    async fn failed_expiry_is_revoked_charged_and_retried_without_sweeping_neighbors() {
        use axum::extract::State as Extract;
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let bound = 2 * (CHUNK_BYTES + 1);
        let s = limited(d.path(), bound, 2, 1);
        let expired = plan(Extract(s.clone()), Json(multipart_request()))
            .await
            .unwrap()
            .0;
        let clean = plan(Extract(s.clone()), Json(site_request()))
            .await
            .unwrap()
            .0;
        let CdnUploadPlan::Multipart { upload_id, .. } = &expired.cdn_uploads[1] else {
            panic!("expected multipart");
        };
        let multipart = d.path().join("site/work/multipart");
        let owned = multipart.join(upload_id);
        let held = d.path().join("held");
        std::fs::rename(&owned, &held).unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"neighbor").unwrap();
        symlink(&outside, &owned).unwrap();
        let unknown = multipart.join("unknown");
        std::fs::create_dir(&unknown).unwrap();
        std::fs::write(unknown.join("part"), b"not authorized by a plan").unwrap();
        tokio::time::advance(Duration::from_secs(60)).await;
        for _ in 0..2 {
            s.expire().await;
            assert_eq!(usage(&s), (bound, 1, 0));
            assert_eq!(s.get(&expired.plan_id).await.err(), Some(StatusCode::GONE));
            assert_eq!(
                s.get(&clean.plan_id).await.err(),
                Some(StatusCode::NOT_FOUND)
            );
            assert_eq!(s.candidate(1).err(), Some(StatusCode::PAYLOAD_TOO_LARGE));
            assert_eq!(
                std::fs::read(outside.join("sentinel")).unwrap(),
                b"neighbor"
            );
        }
        std::fs::remove_file(&owned).unwrap();
        std::fs::rename(&held, &owned).unwrap();
        s.expire().await;
        s.expire().await;
        assert_eq!(usage(&s), (0, 0, 0));
        assert!(s.registry.lock().await.plans.is_empty());
        assert!(!owned.exists());
        assert_eq!(
            std::fs::read(unknown.join("part")).unwrap(),
            b"not authorized by a plan"
        );
        s.close(&expired.plan_id).await.unwrap();
        assert_eq!(usage(&s), (0, 0, 0));
    }
    #[tokio::test(start_paused = true)]
    async fn failed_exact_candidate_cleanup_preserves_expired_evidence_and_charge() {
        use axum::{
            body::Body,
            extract::{Path, State as Extract},
        };
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let s = limited(d.path(), 1024, 1, 1);
        let p = plan(Extract(s.clone()), Json(site_request()))
            .await
            .unwrap()
            .0;
        crate::uploads::site(
            Extract(s.clone()),
            Path((p.plan_id.clone(), p.missing_blobs[0].sha256.clone())),
            Body::from("abc"),
        )
        .await
        .unwrap();
        let finalized = crate::finalize::finalize(Extract(s.clone()), Path(p.plan_id.clone()))
            .await
            .unwrap();
        assert_eq!(finalized.0.files.len(), 1);
        let charged = usage(&s).0;
        assert!(charged > 3);
        let owned = d.path().join("site/staging").join(&p.plan_id);
        let held = d.path().join("held");
        std::fs::rename(&owned, &held).unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"neighbor").unwrap();
        symlink(&outside, &owned).unwrap();
        assert_eq!(
            delete(Extract(s.clone()), Path(p.plan_id.clone()))
                .await
                .err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(usage(&s), (charged, 1, 0));
        assert_eq!(s.get(&p.plan_id).await.err(), Some(StatusCode::GONE));
        tokio::time::advance(Duration::from_secs(60)).await;
        s.expire().await;
        assert_eq!(usage(&s), (charged, 0, 0));
        assert!(s.registry.lock().await.plans.is_empty());
        assert_eq!(
            delete(Extract(s.clone()), Path(p.plan_id.clone()))
                .await
                .err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(usage(&s), (charged, 0, 0));
        assert_eq!(
            std::fs::read(outside.join("sentinel")).unwrap(),
            b"neighbor"
        );
        std::fs::remove_file(&owned).unwrap();
        std::fs::rename(&held, &owned).unwrap();
        for _ in 0..2 {
            delete(Extract(s.clone()), Path(p.plan_id.clone()))
                .await
                .unwrap();
            assert_eq!(usage(&s), (0, 0, 0));
        }
        assert!(!owned.exists());
        assert!(storage::blob(&s.cas, &p.missing_blobs[0].sha256, 3)
            .unwrap()
            .is_some());
    }
    #[tokio::test(start_paused = true)]
    async fn expiry_closes_stalled_upload_and_waiting_finalize() {
        use axum::{
            body::Body,
            extract::{Path, State as Extract},
        };
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        let d = tempfile::tempdir().unwrap();
        let s = limited(d.path(), 1024, 1, 1);
        let p = plan(Extract(s.clone()), Json(site_request()))
            .await
            .unwrap()
            .0;
        let (_writer, reader) = tokio::io::duplex(1);
        let mut incoming = Box::pin(crate::uploads::site(
            Extract(s.clone()),
            Path((p.plan_id.clone(), p.missing_blobs[0].sha256.clone())),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        let mut finalizing = Box::pin(crate::finalize::finalize(
            Extract(s.clone()),
            Path(p.plan_id.clone()),
        ));
        assert!(finalizing.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(incoming.await.err(), Some(StatusCode::GONE));
        assert_eq!(finalizing.await.err(), Some(StatusCode::GONE));
        s.expire().await;
        assert_eq!(usage(&s), (0, 0, 0));
        assert!(storage::inventory(&s.candidates).unwrap().is_empty());
    }
    #[tokio::test(start_paused = true)]
    async fn candidate_exact_boundary_restart_and_expiry_preserve_physical_charge() {
        use axum::{
            body::Body,
            extract::{Path, State as Extract},
        };
        let d = tempfile::tempdir().unwrap();
        let mut request = site_request();
        let mut alias = request.files[0].clone();
        alias.path = "alias".into();
        request.files.push(alias);
        request.files = canonical_inventory(&request).unwrap();
        let manifest = manifest_for("00000000-0000-0000-0000-000000000000", &request, &[]);
        let bound = 6 + serde_json::to_vec(&manifest).unwrap().len() as u64 + 1;
        let s = limited(d.path(), bound - 1, 2, 1);
        let p = plan(Extract(s.clone()), Json(request.clone()))
            .await
            .unwrap()
            .0;
        crate::uploads::site(
            Extract(s.clone()),
            Path((p.plan_id.clone(), p.missing_blobs[0].sha256.clone())),
            Body::from("abc"),
        )
        .await
        .unwrap();
        assert_eq!(usage(&s), (0, 1, 0)); // durable CAS, one hash for both aliases
        assert_eq!(
            crate::finalize::finalize(Extract(s.clone()), Path(p.plan_id.clone()))
                .await
                .err(),
            Some(StatusCode::PAYLOAD_TOO_LARGE)
        );
        assert_eq!(usage(&s), (0, 1, 0));
        assert!(storage::inventory(&s.work).unwrap().is_empty());
        drop(s);
        let s = limited(d.path(), bound, 2, 1);
        let p = plan(Extract(s.clone()), Json(request)).await.unwrap().0;
        assert!(p.missing_blobs.is_empty());
        let finalized = crate::finalize::finalize(Extract(s.clone()), Path(p.plan_id.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(finalized.files.len(), 2);
        assert_eq!(usage(&s), (bound, 1, 0));
        tokio::time::advance(Duration::from_secs(60)).await;
        s.expire().await;
        assert_eq!(usage(&s), (bound, 0, 0));
        assert!(storage::open_directory(&s.candidates, &p.plan_id).is_ok());
        drop(s);
        let other = "00000000-0000-0000-0000-000000000001";
        let incomplete = d.path().join("site/staging").join(other);
        std::fs::create_dir(&incomplete).unwrap();
        std::fs::write(incomplete.join("release.json"), b"{").unwrap();
        let s = limited(d.path(), bound - 1, 2, 1);
        assert_eq!(usage(&s), (bound + 1, 0, 0)); // includes truncated restart evidence
        assert_eq!(s.candidate(1).err(), Some(StatusCode::PAYLOAD_TOO_LARGE));
        assert!(s.get(&p.plan_id).await.is_err()); // accounting is not authorization
        delete(Extract(s.clone()), Path(p.plan_id.clone()))
            .await
            .unwrap();
        delete(Extract(s.clone()), Path(p.plan_id)).await.unwrap();
        assert_eq!(usage(&s), (1, 0, 0));
        assert_eq!(
            std::fs::read(incomplete.join("release.json")).unwrap(),
            b"{"
        );
        delete(Extract(s.clone()), Path(other.into()))
            .await
            .unwrap();
        assert_eq!(usage(&s), (0, 0, 0));
        assert!(storage::inventory(&s.candidates).unwrap().is_empty());
    }
    #[tokio::test]
    async fn post_rename_sync_failure_retains_charge_until_exact_cleanup() {
        use axum::{
            body::Body,
            extract::{Path, State as Extract},
        };
        use std::os::unix::fs::OpenOptionsExt;

        let d = tempfile::tempdir().unwrap();
        let request = site_request();
        let manifest = manifest_for("00000000-0000-0000-0000-000000000000", &request, &[]);
        let bound = 3 + serde_json::to_vec(&manifest).unwrap().len() as u64 + 1;
        let mut s = limited(d.path(), bound, 2, 1);
        let p = plan(Extract(s.clone()), Json(request)).await.unwrap().0;
        crate::uploads::site(
            Extract(s.clone()),
            Path((p.plan_id.clone(), p.missing_blobs[0].sha256.clone())),
            Body::from("abc"),
        )
        .await
        .unwrap();

        // O_PATH supports openat/renameat2 directory lookup but rejects fsync.
        // This deterministically fails after the real rename, without a global hook.
        let path_only = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(d.path().join("site/staging"))
            .unwrap();
        let normal = std::mem::replace(&mut Arc::get_mut(&mut s).unwrap().candidates, path_only);
        assert_eq!(
            crate::finalize::finalize(Extract(s.clone()), Path(p.plan_id.clone()))
                .await
                .err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(usage(&s), (bound, 1, 0));
        assert!(s.candidate(1).is_err());
        assert!(s
            .get(&p.plan_id)
            .await
            .unwrap()
            .lifecycle
            .read()
            .await
            .is_none());
        let visible = storage::open_directory(&s.candidates, &p.plan_id).unwrap();
        crate::finalize::verify(
            &visible,
            &manifest_for(&p.plan_id, &s.get(&p.plan_id).await.unwrap().request, &[]),
        )
        .unwrap();
        Arc::get_mut(&mut s).unwrap().candidates = normal;

        // An unrelated exact cleanup must not release this candidate's charge.
        delete(
            Extract(s.clone()),
            Path("00000000-0000-0000-0000-000000000001".into()),
        )
        .await
        .unwrap();
        assert_eq!(usage(&s), (bound, 1, 0));
        delete(Extract(s.clone()), Path(p.plan_id.clone()))
            .await
            .unwrap();
        assert_eq!(usage(&s), (0, 0, 0));
        assert!(storage::open_directory(&s.candidates, &p.plan_id).is_err());
    }

    #[test]
    fn unpublished_candidate_cleanup_releases_or_preserves_charge() {
        use std::io::Write;
        for fail_cleanup in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let s = limited(d.path(), 3, 1, 1);
            let candidate = s.candidate(3).unwrap();
            let mut file = storage::Temporary::new(candidate.root()).unwrap();
            file.file.write_all(b"abc").unwrap();
            file.install(candidate.root(), "content").unwrap();
            assert_eq!(usage(&s), (3, 0, 0));
            if fail_cleanup {
                // Move this attempt out of its recorded parent before drop:
                // contents are cleared, but its exact unlink must fail.
                let attempt = std::fs::read_dir(d.path().join("site/work"))
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| {
                        p.file_name()
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .starts_with("candidate-")
                    })
                    .unwrap();
                std::fs::rename(attempt, d.path().join("moved-attempt")).unwrap();
            }
            drop(candidate);
            assert_eq!(usage(&s), (if fail_cleanup { 3 } else { 0 }, 0, 0));
            if fail_cleanup {
                assert!(s.candidate(1).is_err());
            } else {
                assert!(s.candidate(3).is_ok());
            }
        }
    }

    #[tokio::test]
    async fn private_deadline_header_is_capped_and_expired_admission_has_no_effects() {
        use axum::{extract::State as Extract, http::HeaderMap};
        let d = tempfile::tempdir().unwrap();
        let s = limited(d.path(), 1024, 1, 1);
        let mut headers = HeaderMap::new();
        headers.insert("x-deploy-expires-at", "1".parse().unwrap());
        assert_eq!(
            plan_http(Extract(s.clone()), headers, Json(site_request()))
                .await
                .err(),
            Some(StatusCode::GONE)
        );
        assert_eq!(usage(&s), (0, 0, 0));
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let mut headers = HeaderMap::new();
        headers.insert("x-deploy-expires-at", future.to_string().parse().unwrap());
        let start = tokio::time::Instant::now();
        let p = plan_http(Extract(s.clone()), headers, Json(site_request()))
            .await
            .unwrap()
            .0;
        let expires = s.get(&p.plan_id).await.unwrap().expires;
        assert!(expires <= tokio::time::Instant::now() + Duration::from_secs(60));
        assert!(expires >= start + Duration::from_secs(59));
    }
}
