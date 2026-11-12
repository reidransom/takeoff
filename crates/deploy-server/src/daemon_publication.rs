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
    json!({"version":1,"operation_id":record.operation_id,"upload_id":record.upload_id,
        "website_id":record.binding.website_id,"target":record.binding.target,
        "inventory_id":record.inventory_id,"expected_generation":record.binding.expected_generation,
        "state":"prepared","result":"unknown","release_id":null,"generation":null,
        "manifest":null,"error":{"code":"publication_unavailable","stage":"handoff",
        "message":"Publication is unavailable","details":{}},"attempt":1,
        "handoff":{"namespace":record.binding.storage_policy.handoff_namespace,
        "upload_id":record.upload_id,"inventory_id":record.inventory_id,
        "state":if record.state == UploadState::Released {"released"} else {"held"}}})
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
            Err(_) => return Ok(unknown(&snapshot)),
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
        if !matches!(record.state, UploadState::Held | UploadState::Released) {
            return Err(Error::conflict("handoff_held"));
        }
        let mut next = record.clone();
        next.submission_started = true;
        upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
        *record = next;
        record.clone()
    };
    match state.dash.site_ready(headers, &snapshot).await {
        Ok(outcome) => serde_json::to_value(outcome).map_err(Error::storage),
        Err(error) => {
            if let Ok(Some(outcome)) = state.dash.publication(&snapshot).await {
                return serde_json::to_value(outcome).map_err(Error::storage);
            }
            if matches!(
                error.body.code.as_str(),
                "invalid_token"
                    | "invalid_service"
                    | "deploy_forbidden"
                    | "generation_conflict"
                    | "policy_changed"
                    | "target_unavailable"
            ) {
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
    let session = state.sessions.get(&website, &id).await?;
    let held = matches!(
        session.record.read().await.state,
        UploadState::Held | UploadState::Released
    );
    state
        .authorize_bound(
            &headers,
            &session,
            if held {
                Action::Inspect
            } else {
                Action::Upload
            },
        )
        .await?;
    // Finite in-flight work outlives client disconnect, including its live header;
    // it is neither a stored credential nor an unattended mutation retry.
    tokio::spawn(async move {
        crate::handoff::finalize(&state, &session, &headers).await?;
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
    let session = state.sessions.get(&website, &id).await?;
    state
        .authorize_bound(&headers, &session, Action::Recover)
        .await?;
    let record = session.record.read().await.clone();
    if !record.submission_started {
        return Err(Error::conflict("publication_not_submitted"));
    }
    let publication = match state.dash.recover(&headers, &record).await {
        Ok(outcome) => serde_json::to_value(outcome).map_err(Error::storage)?,
        Err(error) => {
            if error.body.stage == "authorization" {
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
