use crate::{
    authenticated_uploads::Boundary,
    boundary_error::{Error, Result},
    storage,
    upload_sessions::{now, save, Session, Sessions, UploadState},
};
impl Sessions {
    pub async fn begin_close(&self, session: &Session, state: UploadState) -> Result<()> {
        session.closed.send_replace(true);
        let mut record = session.record.write().await;
        if record.cleanup_complete {
            return Ok(());
        }
        let mut closing = record.clone();
        if matches!(closing.state, UploadState::Finalizing | UploadState::Held) {
            return Err(Error::conflict("handoff_held"));
        }
        if closing.state == UploadState::Uploading {
            closing.state = state;
        }
        save(&session.root, &closing).map_err(Error::storage)?;
        *record = closing;
        Ok(())
    }
    pub async fn close(&self, session: &Session, state: UploadState) -> Result<()> {
        self.begin_close(session, state).await?;
        let mut record = session.record.write().await;
        if record.provider.iter().any(|op| !op.cleanable()) {
            return Err(Error::conflict("provider_unresolved"));
        }
        storage::remove_tree(&session.root, "payload").map_err(Error::storage)?;
        storage::remove_tree(&session.root, "spool").map_err(Error::storage)?;
        storage::remove_tree(&session.root, "handoff-work").map_err(Error::storage)?;
        session.root.sync_all().map_err(Error::storage)?;
        let mut cleaned = record.clone();
        cleaned.reserved_bytes = 0;
        cleaned.cleanup_complete = true;
        save(&session.root, &cleaned).map_err(Error::storage)?;
        *session.charge.lock().unwrap() = (0, true);
        *record = cleaned;
        Ok(())
    }
}
impl Boundary {
    pub async fn cleanup_once(&self) {
        let entries = self
            .sessions
            .entries
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for session in entries {
            let record = session.record.read().await.clone();
            if record.cleanup_complete {
                continue;
            }
            if record.state == UploadState::Held {
                if let Ok(Some(ack)) = self.dash.handoff_ack(&record).await {
                    let _ = self.sessions.acknowledge(&session, &ack).await;
                }
            } else if record.state == UploadState::Released {
                let ack = crate::handoff::Acknowledgement {
                    namespace: record.binding.storage_policy.handoff_namespace.clone(),
                    upload_id: record.upload_id.clone(),
                    inventory_id: record.inventory_id.clone(),
                    state: "released".into(),
                };
                let _ = self.sessions.acknowledge(&session, &ack).await;
            } else if record.state != UploadState::Finalizing
                && (record.expires_at <= now() || record.state != UploadState::Uploading)
                && self
                    .sessions
                    .begin_close(&session, UploadState::Expired)
                    .await
                    .is_ok()
                && crate::provider_transfers::cleanup(self, &session)
                    .await
                    .is_ok()
            {
                let _ = self.sessions.close(&session, UploadState::Expired).await;
            }
        }
    }
    pub async fn cleanup_worker(&self) {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            interval.tick().await;
            self.cleanup_once().await;
        }
    }
}
