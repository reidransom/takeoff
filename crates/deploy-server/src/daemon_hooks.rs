//! Fixed upload-bound callbacks, not a plugin system or publication state machine.
use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    upload_sessions::{self, Record, Session},
};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    pub site_event_id: String,
    pub files_event_id: String,
    pub post_event_id: String,
    pub pre_site: bool,
    pub pre_files: bool,
    pub post_files: bool,
}
impl Hooks {
    pub fn new() -> Self {
        Self {
            site_event_id: upload_sessions::uuid(),
            files_event_id: upload_sessions::uuid(),
            post_event_id: upload_sessions::uuid(),
            pre_site: false,
            pre_files: false,
            post_files: false,
        }
    }
    pub fn valid(&self) -> bool {
        let ids = [
            &self.site_event_id,
            &self.files_event_id,
            &self.post_event_id,
        ];
        ids.iter().all(|id| upload_sessions::valid_uuid(id))
            && ids[0] != ids[1]
            && ids[0] != ids[2]
            && ids[1] != ids[2]
            && (!self.pre_files || self.pre_site)
            && (!self.post_files || self.pre_files)
    }
}
fn files(record: &Record) -> Vec<Value> {
    let mut files = record
        .request
        .files
        .iter()
        .map(|f| serde_json::to_value(f).expect("file serialization"))
        .collect::<Vec<_>>();
    files.extend(
        record
            .inventory
            .cdn_blobs
            .iter()
            .map(|b| json!({"role":"asset","path":b.path,"size":b.size,"sha256":b.sha256})),
    );
    files
}
fn checkpoint(session: &Session, record: &mut Record, hooks: Hooks) -> Result<()> {
    let mut next = record.clone();
    next.hooks = hooks;
    upload_sessions::save(&session.root, &next).map_err(Error::storage)?;
    *record = next;
    Ok(())
}
impl Boundary {
    /// Must run before local spooling/reuse or any provider effect. Persisted
    /// acknowledgement avoids re-delivering successful events, never authorization.
    pub async fn pre_upload(
        &self,
        headers: &HeaderMap,
        session: &Session,
        record: &mut Record,
    ) -> Result<()> {
        if !record.hooks.pre_site {
            self.dash
                .hook(
                    headers,
                    record,
                    "site.pre_upload",
                    &record.hooks.site_event_id,
                    None,
                )
                .await?;
            let mut hooks = record.hooks.clone();
            hooks.pre_site = true;
            checkpoint(session, record, hooks)?;
        }
        if !record.hooks.pre_files {
            let files = files(record);
            if !files.is_empty() {
                self.dash
                    .hook(
                        headers,
                        record,
                        "files.pre_upload",
                        &record.hooks.files_event_id,
                        Some(&files),
                    )
                    .await?;
            }
            let mut hooks = record.hooks.clone();
            hooks.pre_files = true;
            checkpoint(session, record, hooks)?;
        }
        Ok(())
    }
    /// The caller holds the writer lock and has proved every mixed input and
    /// provider object complete. One immutable batch covers reused content too.
    pub async fn post_upload(
        &self,
        headers: &HeaderMap,
        session: &Session,
        record: &mut Record,
    ) -> Result<()> {
        if !record.hooks.post_files {
            let files = files(record);
            if !files.is_empty() {
                self.dash
                    .hook(
                        headers,
                        record,
                        "files.post_upload",
                        &record.hooks.post_event_id,
                        Some(&files),
                    )
                    .await?;
            }
            let mut hooks = record.hooks.clone();
            hooks.post_files = true;
            checkpoint(session, record, hooks)?;
        }
        Ok(())
    }
}
