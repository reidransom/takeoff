use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread,
};

const ID: &str = "53cbe9ca-2ea4-4e43-8fea-f64b3726d516";
const TOKEN: &str = "test-secret-never-persisted";

// Fixed-length scripts, bounded socket IO, and channel-free join: no race sleeps.
fn scripted<T>(
    script: Vec<Option<(u16, Value)>>,
    run: impl FnOnce(&Client, &Endpoint<'_>) -> T,
) -> (T, Vec<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut calls = Vec::new();
        for reply in script {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let first = line.trim().to_owned();
            let mut length = 0;
            let mut auth = false;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                let (key, value) = line.split_once(':').unwrap();
                if key.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
                if key.eq_ignore_ascii_case("authorization") {
                    auth = value.trim() == format!("Bearer {TOKEN}");
                }
            }
            assert!(auth);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            calls.push((first, serde_json::from_slice(&body).unwrap_or(Value::Null)));
            if let Some((status, value)) = reply {
                let body = value.to_string();
                write!(reader.get_mut(), "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{body}", body.len()).unwrap();
            }
        }
        calls
    });
    let endpoint = endpoint(&origin, "site", Some(TOKEN)).unwrap();
    let output = run(&client().unwrap(), &endpoint);
    (output, server.join().unwrap())
}
fn success() -> Value {
    json!({"state": "committed", "release_id": 42, "generation": 3, "operation_id": ID, "target": "live"})
}
#[test]
fn lost_commit_response_queries_recorded_success_without_second_commit() {
    let (value, calls) = scripted(vec![None, Some((200, success()))], |c, e| {
        commit(c, e, ID).unwrap()
    });
    assert_eq!(value["release_id"], 42);
    assert!(calls[0].0.contains(&format!(
        "POST /api/v2/websites/site/sync/deployments/{ID}/commit"
    )));
    assert!(calls[1].0.starts_with("GET "));
    assert!(calls.iter().all(|(path, _)| path.contains(ID)));
}
#[test]
fn unprocessed_commit_retries_only_same_deployment_after_status() {
    let (_, calls) = scripted(
        vec![
            None,
            Some((200, json!({"state":"planned"}))),
            Some((200, success())),
        ],
        |c, e| commit(c, e, ID).unwrap(),
    );
    assert_eq!(calls[0], calls[2]);
    assert!(calls
        .iter()
        .all(|(path, _)| !path.ends_with("/deployments HTTP/1.1")));
}
#[test]
fn unprocessed_rollback_reuses_entire_request_and_operation_identity() {
    let request = RollbackRequest {
        operation_id: ID,
        target: "live",
        release_id: 42,
        expected_generation: 2,
    };
    let (_, calls) = scripted(
        vec![
            None,
            Some((404, json!({"error":{"code":"unknown_rollback"}}))),
            Some((200, success())),
        ],
        |c, e| mutate(c, e, "operation", ID, Some(&request)).unwrap(),
    );
    assert_eq!(calls[0], calls[2]);
    assert_eq!(calls[0].1, serde_json::to_value(&request).unwrap());
}
#[test]
fn unavailable_or_revoked_status_preserves_unknown_and_actionable_identity() {
    for status in [401, 403, 503] {
        let (error, calls) = scripted(
            vec![
                None,
                Some((status, json!({"error":{"code":"unavailable"}}))),
            ],
            |c, e| commit(c, e, ID).unwrap_err().to_string(),
        );
        assert!(error.contains("unknown/unresolved"));
        assert!(error.contains(&format!("status --deployment {ID}")));
        assert!(!error.contains(TOKEN));
        assert_eq!(calls.len(), 2);
    }
}
#[test]
fn terminal_rejection_and_persisted_conflict_expiry_do_not_retry() {
    for status in [401, 403, 409, 410] {
        let (error, calls) = scripted(
            vec![Some((status, json!({"error":{"code":"terminal"}})))],
            |c, e| commit(c, e, ID).unwrap_err().to_string(),
        );
        assert!(error.contains("terminal"));
        assert_eq!(calls.len(), 1);
    }
    for code in ["generation_conflict", "deployment_expired", "transfer_lost"] {
        let (error, calls) = scripted(
            vec![None, Some((409, json!({"error":{"code":code}})))],
            |c, e| commit(c, e, ID).unwrap_err().to_string(),
        );
        assert!(error.contains(code));
        assert_eq!(calls.len(), 2);
    }
}
#[test]
fn repeated_uncertainty_is_bounded_and_keeps_identifier() {
    let (error, calls) = scripted(
        vec![
            None,
            Some((200, json!({"state":"admitted"}))),
            None,
            Some((200, json!({"state":"admitted"}))),
        ],
        |c, e| commit(c, e, ID).unwrap_err().to_string(),
    );
    assert!(error.contains("unknown/unresolved"));
    assert!(error.contains(ID));
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0], calls[2]);
}
#[test]
fn historical_outcome_is_distinct_from_newer_or_unavailable_selection() {
    let (value, _) = scripted(
        vec![Some((
            200,
            json!({"release_id":99,"generation":4,"target":"live","releases":[]}),
        ))],
        |c, e| result(c, e, "operation", ID, "live", success()),
    );
    assert_eq!(value.historical_outcome["release_id"], 42);
    assert_eq!(value.current_selection.unwrap()["release_id"], 99);
    let (value, _) = scripted(vec![Some((503, Value::Null))], |c, e| {
        result(c, e, "operation", ID, "live", success())
    });
    assert_eq!(value.historical_outcome["state"], "committed");
    assert!(value.current_selection.is_none());
}
#[test]
fn private_or_invalid_inspection_configuration_fails_locally() {
    assert!(endpoint("http://127.0.0.1:1/v0", "site", Some(TOKEN)).is_err());
    assert!(endpoint("http://127.0.0.1:1", "../site", Some(TOKEN)).is_err());
    assert!(identifier("../x").is_err());
}
