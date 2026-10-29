use crate::{
    plans::{self, bad, io, Result},
    storage,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use deploy_core::*;
use std::{io::Write, sync::Arc};
pub async fn finalize(
    State(state): State<Arc<plans::State>>,
    Path(id): Path<String>,
) -> Result<Json<ReleaseManifest>> {
    let plan = state.get(&id).await?;
    let mut lifecycle = plan.lifecycle.write().await;
    if let Some(manifest) = lifecycle.as_ref() {
        return Ok(Json(manifest.clone()));
    }
    let _guard = state.writes.lock().await;
    let expected = manifest_for(&id, &plan.request, &plan.response.assets);
    let actual: Vec<_> = storage::inventory(&state.root)
        .map_err(bad)?
        .into_iter()
        .filter(|p| p != "release.json")
        .collect();
    if actual
        != expected
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    for file in &expected.files {
        if hash_reader(storage::read(&state.root, &file.path).map_err(bad)?).map_err(io)?
            != (file.size, file.sha256.clone())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    for asset in &plan.response.assets {
        if hash_reader(storage::read(&state.cdn, &asset.key).map_err(bad)?).map_err(io)?
            != (asset.size, asset.sha256.clone())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    let mut temp = storage::Temporary::new(&state.root).map_err(io)?;
    serde_json::to_writer(&mut temp.file, &expected).map_err(io)?;
    temp.file.write_all(b"\n").map_err(io)?;
    temp.install(&state.root, "release.json").map_err(bad)?;
    *lifecycle = Some(expected.clone());
    Ok(Json(expected))
}
