use crate::{
    endpoint::{self, Endpoint, DEADLINE},
    upload::View,
    PushError,
};
use deploy_core::publication::{canonical_uuid, Publication};
use reqwest::blocking::Client;
use std::time::{Duration, Instant};

/// Include only validated identifiers from the requested transfer. In particular,
/// never echo arbitrary response fields when reporting an invalid binding.
pub(crate) fn with_upload(error: PushError, upload_id: &str, view: Option<&View>) -> PushError {
    if !canonical_uuid(upload_id) {
        return error;
    }
    let mut message = format!("{}; upload_id: {upload_id}", error.source);
    if let Some(view) = view.filter(|view| view.upload_id == upload_id) {
        if canonical_uuid(&view.operation_id) && view.operation_id != upload_id {
            message.push_str(&format!("; operation_id: {}", view.operation_id));
        }
        if deploy_core::validate_digest(&view.manifest_id).is_ok() {
            message.push_str(&format!("; manifest_id: {}", view.manifest_id));
        }
    }
    PushError::new(error.path, message)
}

pub(crate) fn hint(options: &str, view: &View) -> String {
    let branch = endpoint::shell_quote(&view.branch);
    let executable = endpoint::executable();
    format!("inspect: {executable} status {options} --branch {branch} --upload {}; standalone recovery requires an API token: {executable} recover {options} --branch {branch} --upload {}", view.upload_id, view.upload_id)
}
pub(crate) fn unresolved(site: &str, view: &View, result: &str) -> PushError {
    PushError::new(
        "publication",
        format!(
            "{result}; operation_id: {}; upload_id: {}; manifest_id: {}; {}",
            view.operation_id,
            view.upload_id,
            view.manifest_id,
            hint(site, view)
        ),
    )
}
pub(crate) fn require_success(publication: &Publication) -> Result<(), PushError> {
    if publication.succeeded() {
        return Ok(());
    }
    let details = publication
        .error
        .as_ref()
        .map(|e| serde_json::to_string(e).expect("safe JSON"))
        .unwrap_or_default();
    Err(PushError::new(
        "publication",
        format!(
            "{}; operation_id: {}; {}",
            publication.result, publication.operation_id, details
        ),
    ))
}
#[derive(Debug)]
pub(crate) struct MutateOutcome {
    pub publication: Publication,
    pub polls: usize,
    pub sleep: Duration,
}
pub(crate) fn mutate(
    client: &Client,
    endpoint: &Endpoint<'_>,
    original: &View,
    suffix: &str,
) -> Result<Publication, PushError> {
    mutate_timed(client, endpoint, original, suffix, false).map(|outcome| outcome.publication)
}
pub(crate) fn finalize(
    client: &Client,
    endpoint: &Endpoint<'_>,
    original: &View,
    timings: bool,
) -> Result<MutateOutcome, PushError> {
    mutate_timed(client, endpoint, original, "/finalize", timings)
}
fn mutate_timed(
    client: &Client,
    endpoint: &Endpoint<'_>,
    original: &View,
    suffix: &str,
    timings: bool,
) -> Result<MutateOutcome, PushError> {
    // Submit once; a lost reply permits observation only, not another mutation.
    let first = endpoint::timed_json_reply::<View>(
        endpoint.post(client, &original.route(suffix)),
        timings.then_some("finalize response"),
    );
    let observe = |remaining| {
        endpoint::timed_json_reply(
            endpoint.get(client, &original.route("")).timeout(remaining),
            timings.then_some("poll response"),
        )
    };
    let first = match first {
        Ok(reply) => reply,
        Err(error) if error.uncertain_transport() => observe(DEADLINE)
            .map_err(|error| observation_error(&endpoint.options, original, error))?,
        Err(error) => return Err(unresolved(&endpoint.options, original, &error.to_string())),
    };
    follow(
        &endpoint.options,
        original,
        first,
        DEADLINE,
        observe,
        std::thread::sleep,
    )
}
fn observation_error(options: &str, original: &View, error: PushError) -> PushError {
    if error.uncertain_transport() {
        unresolved(options, original, "unknown")
    } else {
        unresolved(options, original, &format!("unknown ({error})"))
    }
}
const INITIAL_POLL_BACKOFF: Duration = Duration::from_millis(200);
const MAX_POLL_BACKOFF: Duration = Duration::from_secs(1);

fn follow(
    site: &str,
    original: &View,
    mut reply: endpoint::Reply<View>,
    budget: Duration,
    mut observe: impl FnMut(Duration) -> Result<endpoint::Reply<View>, PushError>,
    mut sleep: impl FnMut(Duration),
) -> Result<MutateOutcome, PushError> {
    let deadline = Instant::now() + budget;
    let mut polls = 0usize;
    let mut sleep_total = Duration::ZERO;
    let mut backoff = INITIAL_POLL_BACKOFF;
    loop {
        reply
            .value
            .validate(Some(original), None)
            .map_err(|_| unresolved(site, original, "unknown (invalid bound response)"))?;
        let Some(publication) = reply.value.publication else {
            return Err(unresolved(site, original, "unknown"));
        };
        match publication.result.as_str() {
            "succeeded" => {
                require_success(&publication)?;
                return Ok(MutateOutcome {
                    publication,
                    polls,
                    sleep: sleep_total,
                });
            }
            "failed" => {
                return Err(unresolved(site, original, &require_success(&publication).unwrap_err().to_string()));
            }
            "unknown" => {
                let details = publication
                    .error
                    .as_ref()
                    .map(|e| serde_json::to_string(e).expect("safe JSON"))
                    .unwrap_or_default();
                return Err(unresolved(site, original, &format!("unknown {details}")));
            }
            "pending" => {}
            _ => return Err(unresolved(site, original, "unknown")),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait = match reply.retry_after {
            Some(wait) => wait.max(Duration::from_millis(1)),
            None => {
                let wait = backoff;
                backoff = backoff.saturating_mul(2).min(MAX_POLL_BACKOFF);
                wait
            }
        };
        if remaining <= wait {
            return Err(unresolved(site, original, "pending"));
        }
        sleep(wait);
        sleep_total += wait;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(unresolved(site, original, "pending"));
        }
        polls += 1;
        reply = observe(remaining).map_err(|error| observation_error(site, original, error))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deploy_core::{
        boundary::BoundaryManifest,
        transfer::{inventory_digest, Inventory},
    };
    use serde_json::json;
    fn view(result: &str) -> View {
        let upload = "00000000-0000-4000-8000-000000000001";
        let operation = "00000000-0000-4000-8000-000000000002";
        let inventory = Inventory {
            checksum: false,
            manifest: BoundaryManifest {
                version: 1,
                site: "site".into(),
                branch: "main".into(),
                upload_id: upload.into(),
                files: vec![],
                private_files: vec![],
                assets: vec![],
            },
            cdn_blobs: vec![],
        };
        let digest = inventory_digest(&inventory);
        serde_json::from_value(json!({
            "version":1,"upload_id":upload,"operation_id":operation,"inventory_id":digest,"manifest_id":deploy_core::transfer::manifest_digest(&inventory.manifest),"website_id":1,"branch":"main","expected_generation":0,"state":"completed","expires_at":"2099-01-01T00:00:00Z","reserved_bytes":0,"received":[],"missing_files":[],"inventory":inventory,"provider":[],
            "publication":{"version":1,"operation_id":operation,"upload_id":upload,"website_id":1,"branch":"main","manifest_id":deploy_core::transfer::manifest_digest(&inventory.manifest),"expected_generation":0,"state":if result=="succeeded" {"committed"} else {"prepared"},"result":result,
            "release_id":if result=="succeeded" {json!(1)}else{json!(null)},"generation":if result=="succeeded" {json!(1)}else{json!(null)},
            "manifest":inventory.manifest,"error":null,"attempt":1,"original_evidence":null}
        })).unwrap()
    }
    fn reply(result: &str, retry_after: Option<Duration>) -> endpoint::Reply<View> {
        endpoint::Reply {
            value: view(result),
            retry_after,
        }
    }
    #[test]
    fn pending_follows_same_identity_and_honors_explicit_retry_after_verbatim() {
        let original = view("pending");
        let mut observations = 0;
        let mut waits = vec![];
        let outcome = follow(
            "site",
            &original,
            reply("pending", Some(Duration::from_secs(2))),
            Duration::from_secs(5),
            |_| {
                observations += 1;
                if observations == 1 {
                    Ok(reply("pending", Some(Duration::ZERO)))
                } else {
                    Ok(reply("succeeded", None))
                }
            },
            |wait| waits.push(wait),
        )
        .unwrap();
        assert_eq!(observations, 2);
        assert_eq!(outcome.polls, 2);
        assert_eq!(
            outcome.sleep,
            Duration::from_secs(2) + Duration::from_millis(1)
        );
        assert_eq!(waits, [Duration::from_secs(2), Duration::from_millis(1)]);
    }
    #[test]
    fn absent_retry_after_uses_fast_bounded_backoff() {
        let original = view("pending");
        let mut observations = 0;
        let mut waits = vec![];
        let outcome = follow(
            "site",
            &original,
            reply("pending", None),
            DEADLINE,
            |_| {
                observations += 1;
                if observations < 5 {
                    Ok(reply("pending", None))
                } else {
                    Ok(reply("succeeded", None))
                }
            },
            |wait| waits.push(wait),
        )
        .unwrap();
        assert_eq!(observations, 5);
        assert_eq!(outcome.polls, 5);
        assert_eq!(
            waits,
            [
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(800),
                Duration::from_millis(1000),
                Duration::from_millis(1000),
            ]
        );
        assert_eq!(outcome.sleep, Duration::from_millis(3400));
    }
    #[test]
    fn exhausted_pending_unknown_and_invalid_success_cannot_succeed() {
        let original = view("pending");
        let error = follow(
            "site",
            &original,
            reply("pending", Some(Duration::from_secs(30))),
            Duration::ZERO,
            |_| panic!("must not observe"),
            |_| panic!("must not wait"),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("pending")
                && error.to_string().contains(&original.operation_id)
        );
        let error = follow(
            "site",
            &original,
            reply("unknown", Some(Duration::ZERO)),
            DEADLINE,
            |_| panic!("unknown never retries"),
            |_| panic!("unknown never waits"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown") && error.to_string().contains("recover"));
        let mut invalid = view("succeeded");
        invalid.publication.as_mut().unwrap().generation = Some(9);
        assert!(follow(
            "site",
            &original,
            endpoint::Reply {
                value: invalid,
                retry_after: Some(Duration::ZERO),
            },
            DEADLINE,
            |_| panic!("invalid response"),
            |_| panic!("invalid response")
        )
        .is_err());
    }
    #[test]
    fn completion_and_acceptance_never_replace_publication_success() {
        let original = view("pending");
        let mut completed = view("pending");
        completed.publication = None;
        let error = follow(
            "site",
            &original,
            endpoint::Reply {
                value: completed,
                retry_after: Some(Duration::ZERO),
            },
            DEADLINE,
            |_| panic!("no publication to follow"),
            |_| panic!("no publication to follow"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown"));
        assert!(error.to_string().contains(&original.operation_id));
        let mut premature = view("succeeded");
        premature.state = "finalizing".into();
        assert!(premature.validate(Some(&original), None).is_err());
        let mut changed = view("succeeded");
        changed.manifest_id = "f".repeat(64);
        assert!(changed.validate(Some(&original), None).is_err());
    }
    #[test]
    fn old_mixed_and_missing_evidence_responses_fail_closed() {
        let original = view("succeeded");
        let value = serde_json::json!({"version":1,"target":"live"});
        assert!(deploy_core::boundary::strict_json::<View>(&serde_json::to_vec(&value).unwrap()).is_err());
        let mut mixed = serde_json::to_value(original.publication.as_ref().unwrap()).unwrap();
        mixed["target"] = json!("live");
        assert!(serde_json::from_value::<Publication>(mixed).is_err());
        let mut missing = serde_json::to_value(original.publication.as_ref().unwrap()).unwrap();
        missing.as_object_mut().unwrap().remove("original_evidence");
        assert!(serde_json::from_value::<Publication>(missing).is_err());
        let mut legacy = serde_json::to_value(original.publication.as_ref().unwrap()).unwrap();
        legacy["version"] = json!(2);
        let legacy: Publication = serde_json::from_value(legacy).unwrap();
        assert!(original.validate_publication(&legacy).is_err());
    }
    #[test]
    fn historical_manifest_is_preserved_without_current_rehash_or_success() {
        let current = view("succeeded");
        let mut value = serde_json::to_value(current.publication.as_ref().unwrap()).unwrap();
        let manifest = value["manifest"].as_object_mut().unwrap();
        manifest.remove("branch");
        let original_id = manifest.remove("upload_id").unwrap();
        manifest.insert("deploy_id".into(), original_id);
        manifest.insert("target".into(), json!("live"));
        manifest.insert("version".into(), json!(1));
        value["manifest_id"] = json!("a".repeat(64));
        value["original_evidence"] = json!({"protocol":"completed_build","version":1,"destination":"live","manifest_id":"a".repeat(64),"request_fingerprint":null,"release_json_sha256":null});
        let historical: Publication = serde_json::from_value(value.clone()).unwrap();
        historical.validate_read("site", "main", &current.operation_id).unwrap();
        assert_eq!(serde_json::to_value(&historical).unwrap(), value);
        assert!(current.validate_publication(&historical).is_err());
    }
}
