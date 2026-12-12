use crate::{
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    server_timing,
    streaming,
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
use std::{sync::Arc, time::Instant};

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
        if Dash::intent_digest(headers)? != b.intent_digest {
            return Err(Error::new(
                StatusCode::FORBIDDEN,
                "deploy_forbidden",
                "authorization",
                "Publication approval does not match the upload",
            ));
        }
        let decision = self
            .dash
            .authorize(headers, &b.website, &b.branch, &session.upload_id, action)
            .await?;
        b.check(&decision, action)
    }
    /// A long stream or lock wait can outlive a short-lived approval.
    pub async fn recheck_upload(&self, headers: &HeaderMap, session: &Session) -> Result<()> {
        if session.binding.intent_digest.is_some() {
            self.authorize_bound(headers, session, Action::Upload).await?;
        }
        Ok(())
    }
    pub async fn session(&self, headers: &HeaderMap, website: &str, id: &str) -> Result<Arc<Session>> {
        Dash::client_header(headers)?;
        match self.sessions.get(website, id).await {
            Ok(session) => Ok(session),
            Err(error) => {
                self.dash.authenticate(headers).await?;
                Dash::protocol(headers)?;
                Err(error)
            }
        }
    }
    pub async fn upload_request(
        &self,
        headers: &HeaderMap,
        website: &str,
        bytes: std::result::Result<Bytes, axum::extract::rejection::BytesRejection>,
        action: Action,
    ) -> Result<(UploadRequest, Authorization, u64, String)> {
        Dash::client_header(headers)?;
        let parsed = bytes.as_ref().map_err(|error| {
            if error.status() == StatusCode::PAYLOAD_TOO_LARGE { Error::limit() } else { Error::invalid() }
        })
            .and_then(|bytes| strict_json::<UploadRequest>(bytes).map_err(|_| Error::invalid()));
        let content_type = headers.get("content-type").is_some_and(|v| v == "application/json");
        if !content_type || !parsed.as_ref().is_ok_and(|request| {
            request.version == 1 && deploy_core::validate_branch(&request.branch).is_ok()
        }) {
            self.dash.authenticate(headers).await?;
            Dash::protocol(headers)?;
            if !content_type {
                return Err(Error::invalid());
            }
            // Version declarations precede typed field admission, including an
            // otherwise obsolete destination shape. Duplicate/malformed JSON
            // still fails the shared strict decoder rather than declaring a revision.
            if bytes.as_ref().ok()
                .and_then(|bytes| strict_json::<serde_json::Value>(bytes).ok())
                .and_then(|value| value.get("version").and_then(serde_json::Value::as_u64))
                .is_some_and(|version| version != 1)
            {
                return Err(Error::protocol());
            }
            let request = parsed?;
            if request.version > MAX_SAFE_INTEGER {
                return Err(Error::invalid());
            }
            if request.version != 1 {
                return Err(Error::protocol());
            }
            return Err(if request.branch == "live" { Error::obsolete_branch() } else { Error::invalid() });
        }
        let mut request = parsed?;
        let id = upload_sessions::uuid();
        // Do not bind an approval to an invalid inventory.
        let validate = |request: &mut UploadRequest| {
            validate_upload(website, request).map_err(|_| Error::invalid())
        };
        let checked = headers.contains_key(PUBLISH_INTENT)
            .then(|| validate(&mut request)).transpose()?;
        let authorization = self.dash.authorize(headers, website, &request.branch, &id, action).await?;
        let size = match checked {
            Some(size) => size,
            None => validate(&mut request)?,
        };
        Ok((request, authorization, size, id))
    }
}
pub fn router(state: Arc<Boundary>, max_manifest_bytes: usize) -> Router {
    Router::new()
        .route("/v1/websites/{website}", axum::routing::get(website))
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
            "/v1/websites/{website}/uploads/{id}/assets/{entry_id}/single",
            axum::routing::put(crate::provider_transfers::single),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/assets/{entry_id}/parts/{number}",
            axum::routing::put(crate::provider_transfers::part),
        )
        .route(
            "/v1/websites/{website}/uploads/{id}/assets/{entry_id}/complete",
            post(crate::provider_transfers::complete),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), request_gate))
        .fallback(|| async { Error::missing() })
        .layer(axum::extract::DefaultBodyLimit::max(max_manifest_bytes))
        .layer(middleware::from_fn(no_store))
        .layer(middleware::from_fn(server_timing::trace))
        .with_state(state)
}
async fn request_gate(
    State(state): State<Arc<Boundary>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    use axum::body::HttpBody;
    let path = request.uri().path();
    let bodyless = request.method() != axum::http::Method::PUT
        && !(request.method() == axum::http::Method::POST && path.split('/').count() == 5);
    let invalid_shape = request.uri().query().is_some()
        || bodyless && request.body().size_hint().upper() != Some(0);
    if Dash::protocol(request.headers()).is_err() || invalid_shape {
        let result = state.dash.authenticate(request.headers()).await
            .and_then(|_| Dash::protocol(request.headers()));
        return match result {
            Err(error) => error.into_response(),
            Ok(()) => Error::invalid().into_response(),
        };
    }
    next.run(request).await
}
async fn no_store(request: axum::extract::Request, next: middleware::Next) -> Response {
    let mut response = next.run(request).await;
    if (response.status().is_client_error() || response.status().is_server_error())
        && response
            .headers()
            .get("content-type")
            .is_none_or(|v| v != "application/json")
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
async fn website(
    State(state): State<Arc<Boundary>>,
    Path(website): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    let started = Instant::now();
    let value = state.dash.website(&headers, &website).await?;
    server_timing::record("auth", started.elapsed());
    Ok(Json(value).into_response())
}

async fn create(
    State(state): State<Arc<Boundary>>,
    Path(website): Path<String>,
    headers: HeaderMap,
    bytes: std::result::Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Response> {
    let auth_started = Instant::now();
    let (request, authorization, size, id) = state
        .upload_request(&headers, &website, bytes, Action::Upload)
        .await?;
    server_timing::record("auth", auth_started.elapsed());
    let storage_started = Instant::now();
    let session = state
        .sessions
        .create(&website, request, authorization, Dash::intent_digest(&headers)?, id, size)
        .await?;
    let record = session.record.read().await;
    let body = view(&session, &record)?;
    server_timing::record("storage", storage_started.elapsed());
    Ok((StatusCode::CREATED, Json(body)).into_response())
}
async fn status(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let auth_started = Instant::now();
    Dash::client_header(&headers)?;
    let session = state.session(&headers, &website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Inspect)
        .await?;
    server_timing::record("auth", auth_started.elapsed());
    let storage_started = Instant::now();
    let record = session.record.read().await.clone();
    let mut response = view(&session, &record)?;
    server_timing::record("storage", storage_started.elapsed());
    let mut retry_after = None;
    if record.submission_started {
        let publish_started = Instant::now();
        retry_after = crate::daemon_publication::observe(&state, &headers, &record, &mut response).await;
        server_timing::record("dash_publish", publish_started.elapsed());
    }
    let pending = response["publication"]
        .get("result")
        .and_then(serde_json::Value::as_str)
        == Some("pending");
    Ok(crate::daemon_publication::attach_retry_after(
        Json(response).into_response(),
        pending,
        retry_after,
    ))
}
async fn abort(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let auth_started = Instant::now();
    Dash::client_header(&headers)?;
    let session = state.session(&headers, &website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Upload)
        .await?;
    server_timing::record("auth", auth_started.elapsed());
    // Revocation and cleanup outlive a disconnected caller, never its token.
    let storage_started = Instant::now();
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
    server_timing::record("storage", storage_started.elapsed());
    Ok(StatusCode::NO_CONTENT.into_response())
}
async fn write(
    State(state): State<Arc<Boundary>>,
    Path((website, id, role, path)): Path<(String, String, String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let auth_started = Instant::now();
    Dash::client_header(&headers)?;
    let session = state.session(&headers, &website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Upload)
        .await?;
    server_timing::record("auth", auth_started.elapsed());
    validate_relative_path(&path).map_err(|_| Error::invalid())?;
    let role = match role.as_str() {
        "public" => FileRole::Public,
        "private" => FileRole::Private,
        _ => return Err(Error::invalid()),
    };
    let storage_started = Instant::now();
    // Allow concurrent file body streaming per session while bounding scratch
    // storage via `uploads` permits and serializing the final atomic install.
    let _active = session.active_writes.read().await;
    let (entry, expires_at, payload) = {
        let record = session.record.read().await;
        session.open(&record)?;
        let entry = record
            .request
            .files
            .iter()
            .find(|f| f.path == path && f.role == role)
            .cloned()
            .ok_or_else(Error::invalid)?;
        let payload = session.build()?;
        (entry, record.expires_at, payload)
    };
    let _permit = state
        .sessions
        .uploads
        .try_acquire()
        .map_err(|_| Error::limit())?;
    let (temporary, _) = streaming::receive_until_stopped(
        &session,
        expires_at,
        body,
        entry.size,
        Some(&entry.sha256),
        &payload,
    )
    .await?;
    let record = session.record.write().await;
    state.recheck_upload(&headers, &session).await?;
    session.open(&record)?;
    let payload = session.build()?;
    temporary
        .install_build_file(&payload, &upload_sessions::file_path(&entry))
        .map_err(Error::storage)?;
    drop(record);
    server_timing::record("storage", storage_started.elapsed());
    Ok(StatusCode::NO_CONTENT.into_response())
}
pub(crate) fn view(session: &Session, record: &Record) -> Result<serde_json::Value> {
    let received = if record.state == UploadState::Completed {
        record.request.files.clone()
    } else {
        session.received(record)?
    };
    Ok(view_with_received(record, received))
}
pub(crate) fn view_with_received(record: &Record, received: Vec<UploadFile>) -> serde_json::Value {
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
    serde_json::json!({"version":1,"upload_id":record.upload_id,"operation_id":record.operation_id,"inventory_id":record.inventory_id,"manifest_id":record.manifest_id,
        "website_id":record.binding.website_id,"branch":record.binding.branch,"expected_generation":record.binding.expected_generation,
        "state":state,"expires_at":timestamp(record.expires_at),"reserved_bytes":record.reserved_bytes,
        "received":received,
        "missing_files":missing,
        "inventory":record.inventory,
        "provider":record.provider,
        "publication":null})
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
