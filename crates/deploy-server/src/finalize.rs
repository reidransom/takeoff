use std::{sync::Arc,io::Write};
use axum::{extract::{State,Path},Json,http::StatusCode};
use deploy_core::*;
use crate::{plans::{self,Result,bad,io},storage};
pub async fn finalize(State(state):State<Arc<plans::State>>,Path(id):Path<String>)->Result<Json<ReleaseManifest>> {
 let plan=state.get(&id).await?;
 let _guard=state.writes.lock().await;
 let expected=manifest_for(&id,&plan.request,&plan.response.assets);
 let actual:Vec<_>=storage::inventory(&state.root).map_err(bad)?.into_iter().filter(|p|p!="release.json").collect();
 if actual!=expected.files.iter().map(|f|f.path.clone()).collect::<Vec<_>>() { return Err(StatusCode::BAD_REQUEST); }
 for file in &expected.files { if hash_reader(storage::read(&state.root,&file.path).map_err(bad)?).map_err(io)?!=(file.size,file.sha256.clone()) { return Err(StatusCode::BAD_REQUEST); } }
 for asset in &plan.response.assets { if hash_reader(storage::read(&state.cdn,&asset.key).map_err(bad)?).map_err(io)?!=(asset.size,asset.sha256.clone()) { return Err(StatusCode::BAD_REQUEST); } }
 let mut temp=storage::Temporary::new(&state.staging).map_err(io)?;
 serde_json::to_writer(&mut temp.file,&expected).map_err(io)?; temp.file.write_all(b"\n").map_err(io)?; temp.install(&state.root,"release.json").map_err(bad)?;
 Ok(Json(expected))
}
#[cfg(test)]
mod tests {
 use super::*;
 #[tokio::test] async fn exact_inventory_and_manifest_preservation() { let dir=tempfile::tempdir().unwrap(); let s=Arc::new(plans::State::new(storage::directory(&dir.path().join("root")).unwrap(),storage::directory(&dir.path().join("cdn")).unwrap(),storage::directory(&dir.path().join("stage")).unwrap(),"http://127.0.0.1:1".into()).unwrap()); let request=PlanRequest { site:"test".into(),target:"live".into(),files:vec![FileEntry { path:"index".into(),size:3,sha256:hash_reader(&b"abc"[..]).unwrap().1,role:AssetRole::SiteFile }] }; let p=plans::plan(State(s.clone()),Json(request.clone())).await.unwrap().0; assert!(finalize(State(s.clone()),Path(p.plan_id.clone())).await.is_err()); let mut t=storage::Temporary::new(&s.staging).unwrap(); t.file.write_all(b"abc").unwrap(); t.install(&s.root,"index").unwrap(); let a=finalize(State(s.clone()),Path(p.plan_id.clone())).await.unwrap().0; let manifest=std::fs::read(dir.path().join("root/release.json")).unwrap(); for (path,data) in [("extra",b"abc"),("index",b"bad")] { std::fs::write(dir.path().join("root").join(path),data).unwrap(); assert!(finalize(State(s.clone()),Path(p.plan_id.clone())).await.is_err()); assert_eq!(std::fs::read(dir.path().join("root/release.json")).unwrap(),manifest); if path=="extra" { storage::remove(&s.root,path).unwrap(); } } std::fs::write(dir.path().join("root/index"),b"abc").unwrap(); let b=plans::plan(State(s.clone()),Json(request)).await.unwrap().0; let b=finalize(State(s.clone()),Path(b.plan_id)).await.unwrap().0; assert_eq!(a.files,b.files); assert_eq!(a.assets,b.assets); assert_ne!(a.upload_id,b.upload_id); storage::remove(&s.root,"index").unwrap(); assert!(finalize(State(s.clone()),Path(p.plan_id.clone())).await.is_err()); }
}
