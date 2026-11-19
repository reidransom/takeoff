//! Dash owns execution and recovery; the daemon only submits and observes the
//! original durable correlation. No bearer survives an in-flight request.
use crate::{
    authenticated_uploads::{view, Boundary},
    boundary_error::{Error, Result},
    dash_authorization::Dash,
    upload_sessions::{self, Record, Session, UploadState},
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use deploy_core::boundary::Action;
use serde_json::{json, Value};
use std::sync::Arc;

fn unknown(record: &Record) -> Value {
    json!({"version":1,"operation_id":record.operation_id,"deploy_id":record.upload_id,
        "website_id":record.binding.website_id,"branch":record.binding.branch,
        "manifest_id":record.manifest_id,"expected_generation":record.binding.expected_generation,
        "state":"prepared","result":"unknown","release_id":null,"generation":null,
        "manifest":record.inventory.manifest,
        "error":{"code":"publication_unavailable","stage":"build",
        "message":"Publication outcome is not confirmed","details":{}},"attempt":1,
        "original_evidence":null})
}
pub async fn observe(state: &Boundary, record: &Record, response: &mut Value) {
    if record.submission_started {
        response["publication"] = match state.dash.publication(record).await {
            Ok(Some(outcome)) => serde_json::to_value(outcome).expect("publication serialization"),
            _ => unknown(record),
        };
    }
}
async fn submit(state: &Boundary, headers: &HeaderMap, session: &Session) -> Result<Value> {
    let snapshot = session.record.read().await.clone();
    if snapshot.submission_started {
        match state.dash.publication(&snapshot).await {
            Ok(Some(outcome)) => return serde_json::to_value(outcome).map_err(Error::storage),
            Err(error) if error.body.code == "publication_unavailable" => {
                return Ok(unknown(&snapshot))
            }
            Err(error) => return Err(error),
            Ok(None) => {}
        }
    }
    // Authorization cannot be inherited from the completed transfer. Keep the
    // original generation/policy, never silently rebase the submission.
    state
        .authorize_bound(headers, session, Action::Publish)
        .await?;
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
    match state.dash.publish(headers, &snapshot).await {
        Ok(outcome) => serde_json::to_value(outcome).map_err(Error::storage),
        Err(error) => {
            if let Ok(Some(outcome)) = state.dash.publication(&snapshot).await {
                return serde_json::to_value(outcome).map_err(Error::storage);
            }
            if error.body.code != "publication_unavailable" {
                return Err(error);
            }
            Ok(unknown(&snapshot))
        }
    }
}
pub async fn finalize(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>> {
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
    // Finite in-flight work outlives client disconnect, including its live header;
    // it is neither a stored credential nor an unattended mutation retry.
    tokio::spawn(async move {
        crate::build_completion::finalize(&state, &session).await?;
        let publication = submit(&state, &headers, &session).await?;
        let record = session.record.read().await;
        let mut response = view(&session, &record)?;
        response["publication"] = publication;
        Ok(Json(response))
    })
    .await
    .map_err(Error::storage)?
}
pub async fn recover(
    State(state): State<Arc<Boundary>>,
    Path((website, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    Dash::client_header(&headers)?;
    let session = state.session(&headers, &website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Recover)
        .await?;
    let record = session.record.read().await.clone();
    if record.state != UploadState::Completed || !record.submission_started {
        return Err(Error::conflict("publication_not_submitted"));
    }
    let publication = match state.dash.recover(&headers, &record).await {
        Ok(outcome) => serde_json::to_value(outcome).map_err(Error::storage)?,
        Err(error) => {
            if error.body.code != "publication_unavailable" {
                return Err(error);
            }
            let mut response = view(&session, &record)?;
            observe(&state, &record, &mut response).await;
            return Ok(Json(response));
        }
    };
    let mut response = view(&session, &record)?;
    response["publication"] = publication;
    Ok(Json(response))
}
