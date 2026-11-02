use crate::{
    plans::{self, bad, io, Result},
    storage, uploads,
};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    Json,
};
use deploy_core::*;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    sync::Arc,
};
async fn find(state: &plans::State, id: &str) -> Result<(Arc<plans::Plan>, Arc<plans::Multipart>)> {
    state
        .registry
        .lock()
        .await
        .plans
        .values()
        .find_map(|p| {
            p.multiparts
                .get(id)
                .map(|upload| (p.clone(), upload.clone()))
        })
        .ok_or(StatusCode::NOT_FOUND)
}
pub async fn part(
    State(state): State<Arc<plans::State>>,
    Path((id, number)): Path<(String, u32)>,
    body: Body,
) -> Result<(StatusCode, HeaderMap)> {
    let (plan, upload) = find(&state, &id).await?;
    let _pending = plan.pending().await?;
    let index = number.checked_sub(1).ok_or(StatusCode::BAD_REQUEST)? as usize;
    let spec = upload.parts.get(index).ok_or(StatusCode::BAD_REQUEST)?;
    let _gate = upload.gate.read().await;
    let mut accepted = upload.accepted[index].lock().await;
    let _reservation = state.upload(0)?;
    let (temp, etag) =
        uploads::receive_for_plan(&plan, body, spec.length, None, &upload.root).await?;
    plan.open()?;
    temp.install(&upload.root, &format!("part-{number}"))
        .map_err(bad)?;
    *accepted = Some(etag.clone());
    let mut headers = HeaderMap::new();
    headers.insert("etag", HeaderValue::from_str(&etag).map_err(io)?);
    Ok((StatusCode::OK, headers))
}
pub async fn complete(
    State(state): State<Arc<plans::State>>,
    Json(request): Json<CompleteMultipartRequest>,
) -> Result<StatusCode> {
    let plan = state.get(&request.plan_id).await?;
    let _pending = plan.pending().await?;
    let upload = plan
        .multiparts
        .get(&request.upload_id)
        .ok_or(StatusCode::BAD_REQUEST)?;
    if upload.key != request.key || upload.entry.sha256 != request.sha256 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let _gate = upload.gate.write().await;
    if request.parts.len() != upload.parts.len() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let _reservation = state.upload(0)?;
    plan.open()?;
    let mut temp = storage::Temporary::new(&state.cdn).map_err(io)?;
    let mut full = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    for (index, (spec, submitted)) in upload.parts.iter().zip(&request.parts).enumerate() {
        if submitted.part_number != spec.part_number
            || upload.accepted[index].lock().await.as_ref() != Some(&submitted.etag)
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut part =
            storage::read(&upload.root, &format!("part-{}", spec.part_number)).map_err(bad)?;
        let mut hash = Sha256::new();
        let mut length = 0;
        loop {
            let n = part.read(&mut buffer).map_err(io)?;
            if n == 0 {
                break;
            }
            length += n as u64;
            plan.open()?;
            if length > spec.length {
                return Err(StatusCode::BAD_REQUEST);
            }
            hash.update(&buffer[..n]);
            full.update(&buffer[..n]);
            temp.file.write_all(&buffer[..n]).map_err(io)?;
        }
        if length != spec.length || format!("\"{:x}\"", hash.finalize()) != submitted.etag {
            return Err(StatusCode::BAD_REQUEST);
        }
        total += length;
    }
    if total != upload.entry.size || format!("{:x}", full.finalize()) != upload.entry.sha256 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let _writes = state.writes.lock().await;
    plan.open()?;
    temp.install(&state.cdn, &upload.key).map_err(bad)?;
    for spec in &upload.parts {
        storage::remove(&upload.root, &format!("part-{}", spec.part_number)).map_err(io)?;
    }
    storage::remove_directory(&state.multipart_root, &request.upload_id).map_err(io)?;
    Ok(StatusCode::OK)
}
#[cfg(test)]
mod tests {
    use super::*;
    async fn setup() -> (tempfile::TempDir, Arc<plans::State>, PlanResponse, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let s = Arc::new(
            plans::State::new(
                storage::directory(&dir.path().join("root")).unwrap(),
                storage::directory(&dir.path().join("cdn")).unwrap(),
                "http://127.0.0.1:1".into(),
            )
            .unwrap(),
        );
        let data = vec![7; CHUNK_BYTES as usize + 1];
        let r = PlanRequest {
            site: "test".into(),
            target: "live".into(),
            files: vec![FileEntry {
                path: "video".into(),
                size: data.len() as u64,
                sha256: hash_reader(&data[..]).unwrap().1,
                role: AssetRole::CdnAsset,
            }],
        };
        let p = plans::plan(State(s.clone()), Json(r)).await.unwrap().0;
        (dir, s, p, data)
    }
    #[tokio::test]
    async fn completion_integrity_and_failed_retry() {
        let (_dir, s, p, data) = setup().await;
        let CdnUploadPlan::Multipart { upload_id, key, .. } = &p.cdn_uploads[0] else {
            panic!()
        };
        let mut completed = vec![];
        for number in [2, 1] {
            let start = (number - 1) as usize * CHUNK_BYTES as usize;
            let end = (start + CHUNK_BYTES as usize).min(data.len());
            let (_, h) = part(
                State(s.clone()),
                Path((upload_id.clone(), number)),
                Body::from(data[start..end].to_vec()),
            )
            .await
            .unwrap();
            completed.push(CompletedPart {
                part_number: number,
                etag: h["etag"].to_str().unwrap().into(),
            });
        }
        assert!(part(
            State(s.clone()),
            Path((upload_id.clone(), 2)),
            Body::empty()
        )
        .await
        .is_err());
        let mut req = CompleteMultipartRequest {
            plan_id: p.plan_id.clone(),
            upload_id: upload_id.clone(),
            key: key.clone(),
            sha256: hash_reader(&data[..]).unwrap().1,
            parts: completed,
        };
        assert_eq!(
            complete(State(s.clone()), Json(req.clone())).await.err(),
            Some(StatusCode::BAD_REQUEST)
        );
        req.parts.sort_by_key(|p| p.part_number);
        let mut wrong = req.clone();
        wrong.parts[0].etag = "wrong".into();
        assert!(complete(State(s.clone()), Json(wrong)).await.is_err());
        assert!(storage::read(&s.cdn, key).is_err());
        assert_eq!(
            complete(State(s.clone()), Json(req.clone())).await.unwrap(),
            StatusCode::OK
        );
        assert_eq!(
            hash_reader(storage::read(&s.cdn, key).unwrap()).unwrap(),
            (data.len() as u64, hash_reader(&data[..]).unwrap().1)
        );
        assert!(storage::inventory(&s.multipart_root).unwrap().is_empty());
        let saved = s.get(&p.plan_id).await.unwrap();
        *saved.lifecycle.write().await = Some(manifest_for(&p.plan_id, &saved.request, &p.assets));
        assert_eq!(
            part(
                State(s.clone()),
                Path((upload_id.clone(), 1)),
                Body::from("x")
            )
            .await
            .err(),
            Some(StatusCode::CONFLICT)
        );
        assert_eq!(
            complete(State(s.clone()), Json(req)).await.err(),
            Some(StatusCode::CONFLICT)
        );
    }
    #[tokio::test]
    async fn completion_waits_for_inflight_part() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        use tokio::io::AsyncWriteExt;
        let (_d, state, plan, data) = setup().await;
        let CdnUploadPlan::Multipart { upload_id, key, .. } = &plan.cdn_uploads[0] else {
            panic!()
        };
        let (_, headers) = part(
            State(state.clone()),
            Path((upload_id.clone(), 1)),
            Body::from(data[..CHUNK_BYTES as usize].to_vec()),
        )
        .await
        .unwrap();
        let (mut writer, reader) = tokio::io::duplex(1);
        let body = Body::from_stream(tokio_util::io::ReaderStream::new(reader));
        let mut incoming = std::pin::pin!(part(
            State(state.clone()),
            Path((upload_id.clone(), 2)),
            body
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(incoming.as_mut().poll(&mut cx).is_pending());
        let request = CompleteMultipartRequest {
            plan_id: plan.plan_id.clone(),
            upload_id: upload_id.clone(),
            key: key.clone(),
            sha256: hash_reader(&data[..]).unwrap().1,
            parts: vec![
                CompletedPart {
                    part_number: 1,
                    etag: headers["etag"].to_str().unwrap().into(),
                },
                CompletedPart {
                    part_number: 2,
                    etag: format!(
                        "\"{}\"",
                        hash_reader(&data[CHUNK_BYTES as usize..]).unwrap().1
                    ),
                },
            ],
        };
        let mut completing = std::pin::pin!(complete(State(state.clone()), Json(request)));
        assert!(completing.as_mut().poll(&mut cx).is_pending());
        let mut finishing = Box::pin(crate::finalize::finalize(
            State(state.clone()),
            Path(plan.plan_id.clone()),
        ));
        assert!(finishing.as_mut().poll(&mut cx).is_pending());
        writer
            .write_all(&data[CHUNK_BYTES as usize..])
            .await
            .unwrap();
        writer.shutdown().await.unwrap();
        assert_eq!(incoming.await.unwrap().0, StatusCode::OK);
        assert_eq!(completing.await.unwrap(), StatusCode::OK);
        assert_eq!(
            finishing.await.unwrap().0.assets,
            plan.assets
                .iter()
                .map(|a| a.url.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            part(
                State(state.clone()),
                Path((upload_id.clone(), 2)),
                Body::from("x")
            )
            .await
            .err(),
            Some(StatusCode::CONFLICT)
        );
        assert_eq!(
            hash_reader(storage::read(&state.cdn, key).unwrap()).unwrap(),
            (data.len() as u64, hash_reader(&data[..]).unwrap().1)
        );
    }
}
