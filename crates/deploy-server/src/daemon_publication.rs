//! Dash owns execution and recovery; the daemon only submits and observes the
//! original durable correlation. No bearer survives an in-flight request.
use crate::{
    authenticated_uploads::{view, Boundary},
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    server_timing::{self, ServerTiming},
    upload_sessions::{self, Record, Session, UploadState},
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use deploy_core::boundary::Action;
use serde_json::{json, Value};
use std::{sync::Arc, time::Instant};

fn unknown(record: &Record) -> Value {
    json!({"version":1,"operation_id":record.operation_id,"upload_id":record.upload_id,
        "website_id":record.binding.website_id,"branch":record.binding.branch,
        "manifest_id":record.manifest_id,"expected_generation":record.binding.expected_generation,
        "state":"prepared","result":"unknown","release_id":null,"generation":null,
        "manifest":record.inventory.manifest,
        "error":{"code":"publication_unavailable","stage":"build",
        "message":"Publication outcome is not confirmed","details":{}},"attempt":1,
        "original_evidence":null})
}
pub(crate) fn attach_retry_after(
    mut response: Response,
    pending: bool,
    retry_after: Option<u64>,
) -> Response {
    if pending {
        if let Some(seconds) = retry_after.filter(|&n| n <= crate::dash_callbacks::MAX_RETRY_AFTER_SECS) {
            let value = axum::http::HeaderValue::from_str(&seconds.to_string())
                .expect("validated integer seconds form a valid HeaderValue");
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, value);
        }
    }
    response
}

pub async fn observe(state: &Boundary, headers: &HeaderMap, record: &Record, response: &mut Value) -> Option<u64> {
    if record.submission_started {
        match state.dash.publication(headers, record).await {
            Ok(Some(observed)) => {
                response["publication"] =
                    serde_json::to_value(observed.publication).expect("publication serialization");
                return observed.retry_after;
            }
            _ => response["publication"] = unknown(record),
        }
    }
    None
}
async fn submit(
    state: &Boundary,
    headers: &HeaderMap,
    session: &Session,
    timing: &mut ServerTiming,
) -> Result<(Value, Option<u64>)> {
    let snapshot = session.record.read().await.clone();
    if snapshot.submission_started {
        let publish_started = Instant::now();
        let observed = state.dash.publication(headers, &snapshot).await;
        timing.record("dash_publish", publish_started.elapsed());
        match observed {
            Ok(Some(observed)) => {
                return Ok((
                    serde_json::to_value(observed.publication).map_err(Error::storage)?,
                    observed.retry_after,
                ));
            }
            Err(error) if error.body.code == "publication_unavailable" => {
                return Ok((unknown(&snapshot), None))
            }
            Err(error) => return Err(error),
            Ok(None) => {}
        }
    }
    // Authorization cannot be inherited from the completed transfer. Keep the
    // original generation/policy, never silently rebase the submission.
    let auth_started = Instant::now();
    state
        .authorize_bound(headers, session, Action::Publish)
        .await?;
    timing.record("auth", auth_started.elapsed());
    let storage_started = Instant::now();
    let snapshot = {
        let mut record = session.record.write().await;
        if record.state != UploadState::Completed {
            return Err(Error::conflict("build_not_completed"));
        }
        let mut next = record.clone();
        next.submission_started = true;
        upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
        *record = next;
        record.clone()
    };
    timing.record("storage", storage_started.elapsed());
    let publish_started = Instant::now();
    let published = state.dash.publish(headers, &snapshot).await;
    timing.record("dash_publish", publish_started.elapsed());
    match published {
        Ok(published) => {
            timing.extend_dash(&published.server_timing);
            Ok((
                serde_json::to_value(published.publication).map_err(Error::storage)?,
                published.retry_after,
            ))
        }
        Err(error) => {
            let observe_started = Instant::now();
            let observed = state.dash.publication(headers, &snapshot).await;
            timing.record("dash_publish", observe_started.elapsed());
            if let Ok(Some(observed)) = observed {
                return Ok((
                    serde_json::to_value(observed.publication).map_err(Error::storage)?,
                    observed.retry_after,
                ));
            }
            if error.body.code != "publication_unavailable" {
                return Err(error);
            }
            Ok((unknown(&snapshot), None))
        }
    }
}
pub async fn finalize(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let auth_started = Instant::now();
    Dash::client_header(&headers)?;
    let session = state.session(&headers, &website, &id).await?;
    let completed = session.record.read().await.state == UploadState::Completed;
    state
        .authorize_bound(
            &headers,
            &session,
            if completed {
                Action::Inspect
            } else {
                Action::Upload
            },
        )
        .await?;
    server_timing::record("auth", auth_started.elapsed());
    // Finite in-flight work outlives client disconnect, including its live header;
    // it is neither a stored credential nor an unattended mutation retry.
    let (result, timing) = tokio::spawn(async move {
        let mut timing = ServerTiming::new();
        let result = async {
            let seal_started = Instant::now();
            let sealed = crate::build_completion::finalize(&state, &session, &headers).await;
            timing.record("seal", seal_started.elapsed());
            sealed?;
            let (publication, retry_after) = submit(&state, &headers, &session, &mut timing).await?;
            let pending = publication.get("result").and_then(Value::as_str) == Some("pending");
            let storage_started = Instant::now();
            let record = session.record.read().await;
            let mut response = view(&session, &record)?;
            timing.record("storage", storage_started.elapsed());
            response["publication"] = publication;
            Ok(attach_retry_after(
                Json(response).into_response(),
                pending,
                retry_after,
            ))
        }
        .await;
        (result, timing)
    })
    .await
    .map_err(Error::storage)?;
    server_timing::merge(timing);
    result
}
pub async fn recover(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response> {
    let auth_started = Instant::now();
    Dash::client_header(&headers)?;
    let session = state.session(&headers, &website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Recover)
        .await?;
    server_timing::record("auth", auth_started.elapsed());
    let record = session.record.read().await.clone();
    if record.state != UploadState::Completed || !record.submission_started {
        return Err(Error::conflict("publication_not_submitted"));
    }
    let publish_started = Instant::now();
    let recovered = state.dash.recover(&headers, &record).await;
    server_timing::record("dash_publish", publish_started.elapsed());
    let (publication, retry_after) = match recovered {
        Ok(recovered) => (
            serde_json::to_value(recovered.publication).map_err(Error::storage)?,
            recovered.retry_after,
        ),
        Err(error) => {
            if error.body.code != "publication_unavailable" {
                return Err(error);
            }
            let storage_started = Instant::now();
            let mut response = view(&session, &record)?;
            server_timing::record("storage", storage_started.elapsed());
            let observe_started = Instant::now();
            let retry_after = observe(&state, &headers, &record, &mut response).await;
            server_timing::record("dash_publish", observe_started.elapsed());
            let pending =
                response["publication"].get("result").and_then(Value::as_str) == Some("pending");
            return Ok(attach_retry_after(
                Json(response).into_response(),
                pending,
                retry_after,
            ));
        }
    };
    let pending = publication.get("result").and_then(Value::as_str) == Some("pending");
    let storage_started = Instant::now();
    let mut response = view(&session, &record)?;
    server_timing::record("storage", storage_started.elapsed());
    response["publication"] = publication;
    Ok(attach_retry_after(
        Json(response).into_response(),
        pending,
        retry_after,
    ))
}
