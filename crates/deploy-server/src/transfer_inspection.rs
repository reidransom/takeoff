//! Read-only authenticated transfer comparison: no sessions or provider writes.
use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    server_timing::ServerTiming,
    transfer_planning::{probe_reusable, sources},
    upload_sessions::Binding,
};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
    response::Response,
    Json,
};
use deploy_core::{
    boundary::{strict_json, Action, BoundaryManifest},
    publication::{PublicationManifest, SelectedManifest},
    transfer::{prepare_inventory, Inventory},
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Instant,
};

fn entries(manifest: &BoundaryManifest) -> BTreeMap<String, Value> {
    manifest
        .files
        .iter()
        .map(|f| (f.path.clone(), json!(["public", f.size, f.sha256])))
        .chain(
            manifest
                .private_files
                .iter()
                .map(|f| (f.path.clone(), json!(["private", f.size, f.sha256]))),
        )
        .collect()
}
fn add_assets(entries: &mut BTreeMap<String, Value>, inventory: &Inventory) {
    for blob in &inventory.cdn_blobs {
        entries.insert(
            blob.path.clone(),
            json!(["asset", blob.size, blob.sha256, blob.content_type]),
        );
    }
}

fn changed(previous: &Value, current: &Value) -> bool {
    if previous[0] == "asset" && current[0] == "asset" {
        previous[1] != current[1]
            || previous[3] != current[3]
            || (!previous[2].is_null() && !current[2].is_null() && previous[2] != current[2])
    } else {
        previous != current
    }
}
pub async fn inspect(
    State(state): State<Arc<Boundary>>,
    Path(website): Path<String>,
    headers: HeaderMap,
    bytes: std::result::Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Response> {
    let mut timing = ServerTiming::new();
    let auth_started = Instant::now();
    let credential = Dash::client_header(&headers)?;
    let (mut request, a, _, id) = state
        .upload_request(&headers, &website, bytes, Action::Inspect)
        .await?;
    let inventory = prepare_inventory(&website, &id, &mut request, &a.storage_policy)
        .map_err(|_| Error::invalid())?;
    let response = state
        .dash
        .client
        .get(
            state
                .dash
                .origin
                .join(&format!("api/v2/websites/{website}/manifest"))
                .map_err(|_| Error::unavailable())?,
        )
        .header("authorization", credential)
        .header("x-website-protocol-version", "1")
        .header(
            "x-dash-service-authorization",
            &state.dash.service_authorization,
        )
        .query(&[("branch", &request.branch)])
        .send()
        .await
        .map_err(|_| Error::unavailable())?;
    let status = response.status();
    let bytes = crate::dash_callbacks::bounded_response_bytes(response).await?;
    timing.record("auth", auth_started.elapsed());
    if status != reqwest::StatusCode::OK {
        return Err(crate::dash_authorization::safe_denial(status, &bytes)
            .unwrap_or_else(Error::unavailable));
    }
    let selection: SelectedManifest = strict_json(&bytes).map_err(|_| Error::unavailable())?;
    selection.validate(&website, &a.branch, a.website_id).map_err(|_| Error::unavailable())?;
    selection.validate_asset_policy(&a.storage_policy).map_err(|_| Error::unavailable())?;
    if selection.generation != a.expected_generation
    {
        return Err(Error::unavailable());
    }
    let binding = Binding {
        user_id: a.user_id,
        website_id: a.website_id,
        website,
        branch: a.branch,
        expected_generation: a.expected_generation,
        storage_policy: a.storage_policy,
    };
    let storage_started = Instant::now();
    let prior = previous(&state, &binding, selection.manifest.as_ref()).await;
    let mut current = entries(&inventory.manifest);
    add_assets(&mut current, &inventory);
    let reusable = sources(&state, &binding, &request.files, "").await?;
    timing.record("storage", storage_started.elapsed());
    let mut seen = BTreeSet::new();
    let mut missing_bytes = 0u64;
    for file in &request.files {
        if seen.insert((file.size, file.sha256.clone()))
            && !reusable
                .iter()
                .any(|(f, _)| f.size == file.size && f.sha256 == file.sha256)
        {
            missing_bytes += file.size;
        }
    }
    let provider_started = Instant::now();
    let targets = inventory
        .cdn_blobs
        .iter()
        .enumerate()
        .map(|(i, blob)| (i, blob.clone()))
        .collect();
    for (i, available) in probe_reusable(&state.provider, targets).await? {
        if !available {
            missing_bytes += inventory.cdn_blobs[i].size;
        }
    }
    if !inventory.cdn_blobs.is_empty() {
        timing.record("provider", provider_started.elapsed());
    }
    Ok(timing.into_response(Json(
        json!({"version":1,"added":current.keys().filter(|p| !prior.contains_key(*p)).collect::<Vec<_>>(),"changed":current.iter().filter(|(path, entry)| prior.get(*path).is_some_and(|old| changed(old, entry))).map(|(path, _)| path).collect::<Vec<_>>(),"removed":prior.keys().filter(|p| !current.contains_key(*p)).collect::<Vec<_>>(),"missing_bytes":missing_bytes}),
    )))
}
async fn previous(
    state: &Boundary,
    binding: &Binding,
    manifest: Option<&PublicationManifest>,
) -> BTreeMap<String, Value> {
    let manifest = match manifest {
        None => return BTreeMap::new(),
        Some(PublicationManifest::Current(manifest)) => manifest,
        Some(PublicationManifest::Historical(value)) => {
            // Project known inventory only. Never manufacture a revision-1
            // manifest, fill missing private inventory, or recompute old hashes.
            let mut known = BTreeMap::new();
            for (key, role) in [("files", "public"), ("private_files", "private")] {
                if let Some(files) = value[key].as_array() {
                    for file in files {
                        known.insert(file["path"].as_str().expect("validated historical path").into(),
                            json!([role, file["size"], file["sha256"]]));
                    }
                }
            }
            return known;
        }
    };
    let mut previous = entries(manifest);
    let sessions = state
        .sessions
        .entries
        .lock()
        .await
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for session in sessions {
        if session.upload_id != manifest.deploy_id
            || session.binding.user_id != binding.user_id
            || session.binding.website_id != binding.website_id
            || session.binding.branch != binding.branch
            || session.binding.storage_policy != binding.storage_policy
        {
            continue;
        }
        let record = session.record.read().await;
        if record.inventory.manifest == *manifest {
            add_assets(&mut previous, &record.inventory);
        }
    }
    previous
}
