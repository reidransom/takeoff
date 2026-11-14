use crate::{
    endpoint::{self, Endpoint, DEADLINE},
    upload::View,
    PushError,
};
use deploy_core::publication::Publication;
use reqwest::blocking::Client;
use std::time::{Duration, Instant};

pub(crate) fn hint(options: &str, view: &View) -> String {
    let target = endpoint::shell_quote(&view.target);
    format!("inspect: takeoff status {options} --branch {target} --upload {}; explicit recovery: takeoff recover {options} --branch {target} --upload {}", view.upload_id, view.upload_id)
}
pub(crate) fn unresolved(site: &str, view: &View, result: &str) -> PushError {
    PushError::new(
        "publication",
        format!(
            "{result}; operation_id: {}; upload_id: {}; {}",
            view.operation_id,
            view.upload_id,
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
pub(crate) fn mutate(
    client: &Client,
    endpoint: &Endpoint<'_>,
    original: &View,
    suffix: &str,
) -> Result<Publication, PushError> {
    // Submit once; a lost reply permits observation only, not another mutation.
    let first = endpoint::json_reply::<View>(endpoint.post(client, &original.route(suffix)));
    let first = match first {
        Ok(reply) => reply,
        Err(_) => endpoint::json_reply(endpoint.get(client, &original.route("")))
            .map_err(|_| unresolved(&endpoint.options, original, "unknown"))?,
    };
    follow(
        &endpoint.options,
        original,
        first,
        DEADLINE,
        |remaining| {
            endpoint::json_reply(endpoint.get(client, &original.route("")).timeout(remaining))
        },
        std::thread::sleep,
    )
}
fn follow(
    site: &str,
    original: &View,
    mut reply: (View, Duration),
    budget: Duration,
    mut observe: impl FnMut(Duration) -> Result<(View, Duration), PushError>,
    mut sleep: impl FnMut(Duration),
) -> Result<Publication, PushError> {
    let deadline = Instant::now() + budget;
    loop {
        reply
            .0
            .validate(Some(original), None)
            .map_err(|_| unresolved(site, original, "unknown (invalid bound response)"))?;
        let Some(publication) = reply.0.publication else {
            return Err(unresolved(site, original, "unknown"));
        };
        match publication.result.as_str() {
            "succeeded" => {
                require_success(&publication)?;
                return Ok(publication);
            }
            "failed" => {
                return Err(require_success(&publication).unwrap_err());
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
        let wait = reply.1.max(Duration::from_millis(1));
        if remaining <= wait {
            return Err(unresolved(site, original, "pending"));
        }
        sleep(wait);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(unresolved(site, original, "pending"));
        }
        reply = observe(remaining).map_err(|_| unresolved(site, original, "unknown"))?;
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
            manifest: BoundaryManifest {
                version: 1,
                site: "site".into(),
                target: "live".into(),
                deploy_id: upload.into(),
                files: vec![],
                private_files: vec![],
                assets: vec![],
            },
            cdn_blobs: vec![],
        };
        let digest = inventory_digest(&inventory);
        serde_json::from_value(json!({
            "version":1,"upload_id":upload,"operation_id":operation,"inventory_id":digest,"manifest_id":deploy_core::transfer::manifest_digest(&inventory.manifest),"website_id":1,"target":"live","expected_generation":0,"state":"completed","expires_at":"2099-01-01T00:00:00Z","reserved_bytes":0,"received":[],"missing_files":[],"inventory":inventory,"provider":[],
            "publication":{"version":1,"operation_id":operation,"deploy_id":upload,"website_id":1,"target":"live","manifest_id":deploy_core::transfer::manifest_digest(&inventory.manifest),"expected_generation":0,"state":if result=="succeeded" {"committed"} else {"prepared"},"result":result,
            "release_id":if result=="succeeded" {json!(1)}else{json!(null)},"generation":if result=="succeeded" {json!(1)}else{json!(null)},
            "manifest":inventory.manifest,"error":null,"attempt":1}
        })).unwrap()
    }
    #[test]
    fn pending_follows_same_identity_and_honors_retry_after() {
        let original = view("pending");
        let mut observations = 0;
        let mut waits = vec![];
        follow(
            "site",
            &original,
            (view("pending"), Duration::from_secs(2)),
            Duration::from_secs(3),
            |_| {
                observations += 1;
                Ok((view("succeeded"), Duration::from_secs(1)))
            },
            |wait| waits.push(wait),
        )
        .unwrap();
        assert_eq!(observations, 1);
        assert_eq!(waits, [Duration::from_secs(2)]);
    }
    #[test]
    fn exhausted_pending_unknown_and_invalid_success_cannot_succeed() {
        let original = view("pending");
        let error = follow(
            "site",
            &original,
            (view("pending"), Duration::from_secs(30)),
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
            (view("unknown"), Duration::ZERO),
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
            (invalid, Duration::ZERO),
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
            (completed, Duration::ZERO),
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
}
