use super::*;
use serde_json::json;

const SECRET: &str = "synthetic-service-secret-at-least-32-bytes";
const UPLOAD_ID: &str = "7ce8d243-dbad-4e16-85ba-4c0ff94527f9";
const GRANT_ID: &str = "a6dc92c0-23f7-4a03-8a58-ad3b7f463045";
const FUTURE: &str = "2099-11-12T12:30:00.123456Z";
const FINGERPRINT: &str = "e7661c9dcc6e1d93751059f9e501e0d8a3113384e251f804e74e9e5600c46b82";

#[test]
fn startup_rejects_unsafe_destinations_and_ca_configuration() {
    for url in [
        "http://example.invalid",
        "https://user:password@example.invalid",
        "https://example.invalid/path",
        "https://example.invalid?token=no",
        "file:///tmp/callback",
    ] {
        assert!(Dash::new(url, SECRET, None).is_err());
    }
    assert!(Dash::new("https://example.invalid", SECRET, Some(b"invalid CA")).is_err());
}
#[test]
fn credentials_have_exact_header_scope() {
    let mut headers = HeaderMap::new();
    headers.append("authorization", "Bearer first-token".parse().unwrap());
    headers.append("authorization", "Bearer second-token".parse().unwrap());
    assert!(Dash::client_header(&headers).is_err());
    for value in [
        "Bearer ",
        "Bearer two words",
        "Basic token",
        "Bearer token\t",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", value.parse().unwrap());
        assert!(Dash::client_header(&headers).is_err());
    }
}

#[test]
fn client_cannot_supply_generic_service_headers() {
    for name in [
        "x-dash-service-id",
        "x-dash-service-authorization",
        "x-dash-service-callback",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            "Bearer current-client-token".parse().unwrap(),
        );
        headers.insert(name, "untrusted".parse().unwrap());
        assert_eq!(
            Dash::client_header(&headers).unwrap_err().body.code,
            "invalid_service"
        );
    }
}

#[test]
fn generic_denials_preserve_safe_details_without_pinning_message_text() {
    let body = br#"{"version":1,"error":{"code":"invalid_build","stage":"build","message":"Completed build changed during validation","details":{"reason":"identity_changed"}}}"#;
    let error = safe_denial(StatusCode::UNPROCESSABLE_ENTITY, body).unwrap();
    assert_eq!(
        error.body.message,
        "Completed build changed during validation"
    );
    assert_eq!(error.body.details["reason"], "identity_changed");
    assert!(safe_denial(StatusCode::CONFLICT, body).is_none());
    let unsafe_body = String::from_utf8(body.to_vec()).unwrap().replace(
        "Completed build changed during validation",
        "Bearer sensitive-token",
    );
    assert!(safe_denial(StatusCode::UNPROCESSABLE_ENTITY, unsafe_body.as_bytes()).is_none());
}

fn headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    headers.insert("x-website-protocol-version", "1".parse().unwrap());
    headers
}

#[test]
fn retired_header_is_rejected_even_with_valid_credentials_and_uuid() {
    let mut headers = headers("valid-token");
    headers.insert(GIT_INTENT_HEADER, GRANT_ID.parse().unwrap());
    assert_eq!(
        Dash::client_header(&headers).unwrap_err().body.code,
        "invalid_request"
    );
}

#[test]
fn deadlines_are_real_utc_instants_and_must_be_fresh() {
    assert_eq!(expiry(None).unwrap(), None);
    let deadline = expiry(Some(FUTURE)).unwrap().unwrap();
    let whole = expiry(Some("2099-11-12T12:30:00Z")).unwrap().unwrap();
    assert_eq!(
        deadline.duration_since(whole).unwrap(),
        Duration::from_micros(123456)
    );
    assert_eq!(
        expiry(Some("2000-01-01T00:00:00Z")).unwrap_err().body.code,
        "invalid_token"
    );
    for value in [
        "2099-02-29T12:30:00Z",
        "2099-11-12T12:30:60Z",
        "2099-11-12T12:30:00",
        "2099-11-12T12:30:00.1234567890Z",
        "2099-11-12T12:30:00-05:00",
        "2099-11-12 12:30:00Z",
        "",
    ] {
        assert!(expiry(Some(value)).is_err(), "{value}");
    }
}

fn policy() -> Value {
    json!({
        "environment": "preview",
        "cdn_base_url": "https://cdn.example.com/site/preview/assets-rev/",
        "bucket_key_prefix": "site/preview/custom/",
    })
}

#[test]
fn fingerprint_matches_dash_with_and_without_bucket_override() {
    // Shared with Dash's test_policy_fingerprint_matches_takeoff_with_bucket_override.
    let mut policy: StoragePolicy = serde_json::from_value(policy()).unwrap();
    assert_eq!(policy_fingerprint(&policy), FINGERPRINT);
    policy.bucket_key_prefix = None;
    assert_eq!(
        policy_fingerprint(&policy),
        "7c4318659455a1cbdc927aab529090a072a06a9d15a6b19be6ec20c15038a2e6"
    );
}

#[test]
fn authorization_request_fields_are_exact_for_each_action() {
    let valid = |value: &Value| {
        strict_json::<AuthorizationRequest>(&serde_json::to_vec(value).unwrap()).is_ok_and(
            |request| {
                request.validate().is_ok() && serde_json::to_value(request).unwrap() == *value
            },
        )
    };
    for action in ["plan", "create", "inspect", "upload", "publish", "recover"] {
        let mut value = json!({"version":1, "action":action, "branch":"preview"});
        if action != "plan" {
            value["upload_id"] = json!(UPLOAD_ID);
        }
        if action == "create" {
            value["expected_generation"] = json!(0);
            value["policy_fingerprint"] = json!(FINGERPRINT);
        }
        assert!(valid(&value));
        for key in value.as_object().unwrap().keys() {
            let mut omitted = value.clone();
            omitted.as_object_mut().unwrap().remove(key);
            assert!(!valid(&omitted), "{omitted}");
        }
        for (key, replacement) in [
            ("version", json!(2)),
            ("action", json!("unknown")),
            ("branch", json!("live")),
            ("upload_id", json!(UPLOAD_ID.to_uppercase())),
            ("expected_generation", json!(MAX_SAFE_INTEGER + 1)),
            ("policy_fingerprint", json!(FINGERPRINT.to_uppercase())),
            ("grant_id", json!(GRANT_ID)),
        ] {
            let mut changed = value.clone();
            changed[key] = replacement;
            assert!(!valid(&changed), "{changed}");
            changed[key] = Value::Null;
            assert!(!valid(&changed), "{changed}");
        }
        for (key, extra) in [
            ("upload_id", json!(UPLOAD_ID)),
            ("expected_generation", json!(0)),
            ("policy_fingerprint", json!(FINGERPRINT)),
        ] {
            if value.get(key).is_none() {
                let mut changed = value.clone();
                changed[key] = extra;
                assert!(!valid(&changed), "{changed}");
            }
        }
    }
}

fn decision() -> Value {
    json!({
        "version":1, "user_id":17, "website_id":42, "website":"site",
        "branch":"preview", "action":"plan", "upload_id":null,
        "expected_generation":3, "grant_id":GRANT_ID, "token_expires_at":FUTURE,
        "storage_policy":policy(), "policy_fingerprint":FINGERPRINT,
    })
}

#[test]
fn decisions_require_the_exact_scope_deadline_and_recomputed_policy() {
    let mut request = AuthorizationRequest::plan("preview");
    let decode = |v: &Value, req: &AuthorizationRequest| {
        parse_decision(&serde_json::to_vec(v).unwrap(), req, "site")
    };
    let mut value = decision();
    decode(&value, &request).unwrap();
    for key in value.as_object().unwrap().keys() {
        let mut changed = value.clone();
        changed.as_object_mut().unwrap().remove(key);
        assert!(decode(&changed, &request).is_err(), "{key}");
    }
    for (pointer, replacement) in [
        ("/version", json!(2)),
        ("/user_id", json!(0)),
        ("/website_id", json!(MAX_SAFE_INTEGER + 1)),
        ("/website", json!("other")),
        ("/branch", json!("main")),
        ("/action", json!("upload")),
        ("/action", json!({"plan":null})),
        ("/upload_id", json!(UPLOAD_ID)),
        ("/expected_generation", json!(-1)),
        ("/expected_generation", json!(true)),
        ("/grant_id", json!(GRANT_ID.to_uppercase())),
        ("/token_expires_at", Value::Null),
        ("/token_expires_at", json!("2000-01-01T00:00:00Z")),
        ("/token_expires_at", json!("2099-02-31T00:00:00Z")),
        (
            "/storage_policy/bucket_key_prefix",
            json!("site/preview/other/"),
        ),
        ("/storage_policy/bucket_key_prefix", Value::Null),
        ("/policy_fingerprint", json!("0".repeat(64))),
    ] {
        let mut changed = value.clone();
        *changed.pointer_mut(pointer).unwrap() = replacement;
        assert!(decode(&changed, &request).is_err(), "{pointer}");
    }
    let mut changed = value.clone();
    changed["storage_policy"]["bucket_key_prefix"] = json!("other/preview/custom/");
    changed["policy_fingerprint"] = json!(policy_fingerprint(
        &serde_json::from_value(changed["storage_policy"].clone()).unwrap(),
    ));
    assert!(decode(&changed, &request).is_err());
    let mut changed = value.clone();
    changed["deploy_id"] = json!(UPLOAD_ID);
    assert!(decode(&changed, &request).is_err());
    let duplicate = value.to_string().replace(
        r#""environment":"preview""#,
        r#""environment":"preview","environment":"preview""#,
    );
    assert!(parse_decision(duplicate.as_bytes(), &request, "site").is_err());
    request.action = Action::Upload;
    request.upload_id = Some(UPLOAD_ID.into());
    value["action"] = json!("upload");
    assert!(decode(&value, &request).is_err());
    value["upload_id"] = json!(GRANT_ID);
    assert!(decode(&value, &request).is_err());
    value["upload_id"] = json!(UPLOAD_ID);
    decode(&value, &request).unwrap();
    value["grant_id"] = Value::Null;
    decode(&value, &request).unwrap();
    value["token_expires_at"] = Value::Null;
    decode(&value, &request).unwrap();
}

fn site() -> Value {
    json!({"id":7,"slug":"example","default_branch":"main","live_url":"https://example.test/docs/",
        "branches":[{"name":"main","url":"https://example.test/docs/"},
                    {"name":"preview","url":"https://preview.example.test/docs/"}]})
}

#[test]
fn metadata_has_only_the_requested_site_and_unambiguous_public_addresses() {
    let parse = |v: &Value| site_metadata(&serde_json::to_vec(v).unwrap(), "example");
    for (pointer, replacement) in [
        ("/id", json!(0)),
        ("/slug", json!("other")),
        ("/default_branch", json!("live")),
        ("/live_url", json!("https://user:secret@example.test/")),
        ("/live_url", json!("https://other.test/")),
        ("/branches", Value::Null),
        ("/branches/1/name", json!("main")),
        (
            "/branches/1/url",
            json!("https://example.test/secret?key=value"),
        ),
        ("/branches/1/url", json!("https://example.test/docs/")),
        ("/branches/1/url", json!("file:///tmp/private")),
        ("/branches/1/url", json!("https:///example.test/")),
    ] {
        let mut value = site();
        *value.pointer_mut(pointer).unwrap() = replacement;
        assert!(parse(&value).is_err(), "{pointer}");
    }
    let mut value = site();
    value["git_remote"] = json!("private");
    assert!(parse(&value).is_err());
    let mut value = site();
    value["branches"][0]["secret"] = json!("private");
    assert!(parse(&value).is_err());
}

#[tokio::test]
async fn metadata_uses_both_credentials_and_bounded_narrow_endpoints() {
    use axum::{
        extract::{Path, RawQuery},
        response::IntoResponse,
        routing::get,
        Json, Router,
    };

    fn verify(headers: &HeaderMap, query: Option<String>) {
        assert!(query.is_none());
        assert_eq!(headers["x-website-protocol-version"], "1");
        assert_eq!(
            headers["x-dash-service-authorization"],
            format!("Bearer {SECRET}")
        );
        assert!(!headers.contains_key(GIT_INTENT_HEADER));
    }
    let app = Router::new()
        .route("/api/v1/publications/authenticate",
            get(|headers: HeaderMap, RawQuery(query): RawQuery| async move {
                verify(&headers, query);
                match headers["authorization"].to_str().unwrap() {
                    "Bearer valid-token" => StatusCode::NO_CONTENT.into_response(),
                    "Bearer bad-reply" => Json(json!({"id":1})).into_response(),
                    _ => StatusCode::UNAUTHORIZED.into_response(),
                }
            }))
        .route("/api/v1/sites/{site}/publication-site",
            get(|Path(name): Path<String>, headers: HeaderMap, RawQuery(query): RawQuery| async move {
                verify(&headers, query);
                if headers["authorization"] != "Bearer valid-token" {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                match name.as_str() {
                    "example" => Json(site()).into_response(),
                    "oversized" => {
                        let mut value = site();
                        value["slug"] = json!("oversized");
                        format!("{value}{}", " ".repeat(65536)).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dash = Dash::new(&origin, SECRET, None).unwrap();
    let bad = headers("bad-token");
    assert_eq!(
        dash.authenticate(&bad).await.unwrap_err().body.code,
        "invalid_token"
    );
    assert_eq!(
        dash.website(&bad, "example").await.unwrap_err().body.code,
        "invalid_token"
    );
    assert!(dash.authenticate(&headers("bad-reply")).await.is_err());
    let ok = headers("valid-token");
    dash.authenticate(&ok).await.unwrap();
    assert_eq!(
        dash.website(&ok, "missing").await.unwrap_err().body.code,
        "upload_not_found"
    );
    assert!(dash.website(&ok, "oversized").await.is_err());
    assert_eq!(dash.website(&ok, "example").await.unwrap(), site());
    server.abort();
}
