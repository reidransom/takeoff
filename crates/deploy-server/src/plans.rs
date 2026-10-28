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
    pub root: File,
    pub cdn: File,
    pub multipart_root: File,
    pub origin: String,
    pub registry: Mutex<Registry>,
    pub writes: Mutex<()>,
}
#[derive(Default)]
pub struct Registry {
    pub identity: Option<(String, Vec<FileEntry>)>,
    pub plans: HashMap<String, Arc<Plan>>,
}
pub struct Plan {
    pub request: PlanRequest,
    pub response: PlanResponse,
    pub singles: HashMap<String, FileEntry>,
    pub multiparts: HashMap<String, Arc<Multipart>>,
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
    pub fn new(root: File, cdn: File, staging: File, origin: String) -> std::io::Result<Self> {
        let multipart_root = storage::subdirectory(&staging, "multipart")?;
        Ok(Self {
            root,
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
pub async fn plan(
    axum::extract::State(state): axum::extract::State<Arc<State>>,
    Json(mut request): Json<PlanRequest>,
) -> Result<Json<PlanResponse>> {
    request.files = canonical_inventory(&request).map_err(bad)?;
    {
        let registry = state.registry.lock().await;
        if let Some(identity) = &registry.identity {
            if identity.0 != request.site || identity.1 != request.files {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
    }
    let plan_id = id();
    let mut response = PlanResponse {
        plan_id: plan_id.clone(),
        site_uploads: vec![],
        assets: vec![],
        cdn_uploads: vec![],
    };
    let mut singles = HashMap::new();
    let mut multiparts = HashMap::new();
    let mut keys = std::collections::HashSet::new();
    for entry in &request.files {
        if entry.role == AssetRole::SiteFile {
            storage::check(&state.root, &entry.path).map_err(bad)?;
            response.site_uploads.push(entry.path.clone());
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
    });
    let mut registry = state.registry.lock().await;
    if let Some(identity) = &registry.identity {
        if identity.0 != request.site || identity.1 != request.files {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    registry.identity = Some((request.site, request.files));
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
                storage::directory(&dir.join("stage")).unwrap(),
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
    #[tokio::test]
    async fn identity_aliases_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let s = state(dir.path());
        let mut r = request();
        r.site = "INVALID".into();
        assert!(plan(axum::extract::State(s.clone()), Json(r))
            .await
            .is_err());
        assert!(s.registry.lock().await.identity.is_none());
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
        assert!(plan(axum::extract::State(s.clone()), Json(r))
            .await
            .is_err());
    }
}
