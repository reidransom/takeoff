use crate::{
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    storage, streaming,
    upload_sessions::{self, Record, Session, Sessions, UploadState},
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use deploy_core::{boundary::*, validate_relative_path};
use std::sync::Arc;

pub struct Boundary {
    pub dash: Dash,
    pub sessions: Sessions,
    pub provider: Arc<crate::provider::Provider>,
}
impl Boundary {
    /// Every request, including future publication submission, obtains a fresh
    /// applicable Dash decision. Only observational inspection ignores generation.
    pub async fn authorize_bound(
        &self,
        headers: &HeaderMap,
        session: &Session,
        action: Action,
    ) -> Result<()> {
        let b = &session.binding;
        let decision = self
            .dash
            .authorize(headers, &b.website, &b.target, &session.upload_id, action)
            .await?;
        b.check(&decision, action)
    }
}
pub fn router(state: Arc<Boundary>, max_manifest_bytes: usize) -> Router {
    Router::new()
        .route(
            "/v1/websites/{website}/plan",
            post(crate::transfer_inspection::inspect),
        )
        .route("/v1/websites/{website}/uploads", post(create))
        .route(
            "/v1/websites/{website}/uploads/{id}",
            axum::routing::get(status).delete(abort),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/files/{role}/{*path}",
            axum::routing::put(write),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/plan",
            post(crate::transfer_planning::plan),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/finalize",
            post(crate::daemon_publication::finalize),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/recover",
            post(crate::daemon_publication::recover),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/assets/{asset}/single",
            axum::routing::put(crate::provider_transfers::single),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/assets/{asset}/parts/{number}",
            axum::routing::put(crate::provider_transfers::part),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/assets/{asset}/complete",
            post(crate::provider_transfers::complete),
        )
        .fallback(|| async { Error::missing() })
        .layer(axum::extract::DefaultBodyLimit::max(max_manifest_bytes))
        .layer(middleware::from_fn(no_store))
        .with_state(state)
}
async fn no_store(request: axum::extract::Request, next: middleware::Next) -> Response {
    let mut response = next.run(request).await;
    if (response.status().is_client_error() || response.status().is_server_error())
        && !response
            .headers()
            .get("content-type")
            .is_some_and(|v| v == "application/json")
    {
        response = match response.status() {
            StatusCode::PAYLOAD_TOO_LARGE => Error::limit(),
            StatusCode::NOT_FOUND => Error::missing(),
            _ => Error::invalid(),
        }
        .into_response();
    }
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}
async fn create(
    State(state): State<Arc<Boundary>>,
    Path(website): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<impl IntoResponse> {
    Dash::client_header(&headers)?;
    if !headers
        .get("content-type")
        .is_some_and(|v| v == "application/json")
    {
        return Err(Error::invalid());
    }
    let mut request: UploadRequest = strict_json(&bytes).map_err(|_| Error::invalid())?;
    let size = validate_upload(&website, &mut request).map_err(|_| Error::invalid())?;
    let id = upload_sessions::uuid();
    let authorization = state
        .dash
        .authorize(&headers, &website, &request.target, &id, Action::Upload)
        .await?;
    let session = state
        .sessions
        .create(&website, request, authorization, id, size)
        .await?;
    let mut record = session.record.write().await;
    state.pre_upload(&headers, &session, &mut record).await?;
    Ok((StatusCode::CREATED, Json(view(&session, &record)?)))
}
async fn status(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>> {
    Dash::client_header(&headers)?;
    let session = state.sessions.get(&website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Inspect)
        .await?;
    let record = session.record.read().await.clone();
    let mut response = view(&session, &record)?;
    crate::daemon_publication::observe(&state, &record, &mut response).await;
    Ok(Json(response))
}
async fn abort(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    Dash::client_header(&headers)?;
    let session = state.sessions.get(&website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Upload)
        .await?;
    // Revocation and cleanup outlive a disconnected caller, never its token.
    tokio::spawn(async move {
        state
            .sessions
            .begin_close(&session, UploadState::Cancelled)
            .await?;
        crate::provider_transfers::cleanup(&state, &session).await?;
        state.sessions.close(&session, UploadState::Cancelled).await
    })
    .await
    .map_err(Error::storage)??;
    Ok(StatusCode::NO_CONTENT)
}
async fn write(
    State(state): State<Arc<Boundary>>,
    Path((website, id, role, path)): Path<(String, String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode> {
    Dash::client_header(&headers)?;
    let session = state.sessions.get(&website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Upload)
        .await?;
    validate_relative_path(&path).map_err(|_| Error::invalid())?;
    let role = match role.as_str() {
        "public" => FileRole::Public,
        "private" => FileRole::Private,
        _ => return Err(Error::invalid()),
    };
    // Serial installation per session bounds replacement scratch to one file.
    let mut record = session.record.write().await;
    session.open(&record)?;
    state.pre_upload(&headers, &session, &mut record).await?;
    let _permit = state
        .sessions
        .uploads
        .try_acquire()
        .map_err(|_| Error::limit())?;
    let entry = record
        .request
        .files
        .iter()
        .find(|f| f.path == path && f.role == role)
        .ok_or_else(Error::invalid)?;
    let payload = storage::subdirectory(&session.root, "payload").map_err(Error::storage)?;
    let temporary =
        streaming::receive_for_session(&session, &record, body, entry, &payload).await?;
    session.open(&record)?;
    temporary
        .install(&payload, &upload_sessions::file_path(entry))
        .map_err(Error::storage)?;
    Ok(StatusCode::NO_CONTENT)
}
pub(crate) fn view(session: &Session, record: &Record) -> Result<serde_json::Value> {
    let received = if matches!(record.state, UploadState::Held | UploadState::Released) {
        record.request.files.clone()
    } else {
        session.received(record)?
    };
    let missing = record
        .request
        .files
        .iter()
        .filter(|f| !received.contains(f))
        .collect::<Vec<_>>();
    let state =
        if record.state == UploadState::Uploading && record.expires_at <= upload_sessions::now() {
            UploadState::Expired
        } else {
            record.state.clone()
        };
    Ok(
        serde_json::json!({"version":1,"upload_id":record.upload_id,"operation_id":record.operation_id,"inventory_id":record.inventory_id,
        "website_id":record.binding.website_id,"target":record.binding.target,"expected_generation":record.binding.expected_generation,
        "state":state,"expires_at":timestamp(record.expires_at),"reserved_bytes":record.reserved_bytes,
        "received":received,
        "missing_files":missing,
        "inventory":record.inventory,
        "provider":record.provider,
        "publication":null,
        "handoff":if matches!(record.state,UploadState::Held | UploadState::Released) { Some(serde_json::json!({"namespace":record.binding.storage_policy.handoff_namespace,"upload_id":record.upload_id,"inventory_id":record.inventory_id,"state":if record.state == UploadState::Held {"held"}else{"released"}})) }else{None}}),
    )
}
fn timestamp(seconds: u64) -> String {
    // UTC RFC3339 without adding a date-time dependency for persisted deadlines.
    let days = (seconds / 86400) as i64 + 719468;
    let era = days / 146097;
    let doe = days - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}
#[cfg(test)]
mod tests;
