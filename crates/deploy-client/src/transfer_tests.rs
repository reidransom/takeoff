use super::*;
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::atomic::AtomicBool,
    time::Duration,
};

#[test]
fn oversized_non_cdn_file_fails_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a-valid"), b"valid").unwrap();
    let path = dir.path().join("oversized.bin");
    File::create(&path)
        .unwrap()
        .set_len(MAX_SITE_FILE_BYTES + 1)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}/v0", listener.local_addr().unwrap());
    let options = PushOptions {
        site: "local".into(),
        target: "live".into(),
        cdn_prefixes: vec!["assets/".into()],
        concurrency: 4,
    };
    let error = push_directory(dir.path(), &origin, &options).unwrap_err();
    assert_eq!(error.path, PathBuf::from("oversized.bin"));
    assert!(error.to_string().contains("exceeds 16 MiB"));
    assert!(error.to_string().contains("--cdn-prefix"));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[derive(Clone, Copy)]
enum Fault {
    None,
    Foreign,
    WrongSize,
    Duplicate,
    Mutation,
    Growth,
    RejectPut,
    RejectFinalize,
    WrongManifest,
    RetryPut,
    ExhaustPut,
    RetryMutation,
    RetryGrowth,
    RejectFinalizeTransient,
}

fn exercise(fault: Fault, repeat: bool) -> (bool, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a", "alias", "release.json"] {
        std::fs::write(dir.path().join(name), b"abc").unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}/v0", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let source = dir.path().to_owned();
    let server = std::thread::spawn(move || {
        let mut calls = vec![];
        let mut blobs = BTreeSet::new();
        let mut saved = None;
        let mut put_attempts = 0;
        while !stop.load(Ordering::SeqCst) {
            let socket = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut r = BufReader::new(socket);
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            let method = first.split_whitespace().next().unwrap();
            let path = first.split_whitespace().nth(1).unwrap();
            calls.push(format!("{method} {path}"));
            let mut length = 0;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        length = v.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0; length];
            r.read_exact(&mut body).unwrap();
            let mut status = 200;
            let mut response = vec![];
            if path == "/v0/plan" {
                let request: PlanRequest = serde_json::from_slice(&body).unwrap();
                let mut missing = site_blobs(&request.files)
                    .into_iter()
                    .filter(|b| !blobs.contains(&b.sha256))
                    .collect::<Vec<_>>();
                match fault {
                    Fault::Foreign => missing[0].sha256 = "f".repeat(64),
                    Fault::WrongSize => missing[0].size += 1,
                    Fault::Duplicate => missing.push(missing[0].clone()),
                    Fault::Mutation => std::fs::write(source.join("a"), b"bad").unwrap(),
                    Fault::Growth => std::fs::write(source.join("a"), b"long").unwrap(),
                    _ => {}
                }
                saved = Some(request);
                response = serde_json::to_vec(&PlanResponse {
                    plan_id: "plan".into(),
                    missing_blobs: missing,
                    assets: vec![],
                    cdn_uploads: vec![],
                })
                .unwrap();
            } else if method == "PUT" {
                let digest = path.rsplit('/').next().unwrap();
                put_attempts += 1;
                if matches!(
                    fault,
                    Fault::RetryPut | Fault::RetryMutation | Fault::RetryGrowth
                ) && put_attempts == 1
                    || matches!(fault, Fault::ExhaustPut)
                {
                    if matches!(fault, Fault::RetryMutation) {
                        std::fs::write(source.join("a"), b"new").unwrap();
                    }
                    if matches!(fault, Fault::RetryGrowth) {
                        std::fs::write(source.join("a"), b"longer").unwrap();
                    }
                    write!(r.get_mut(), "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    continue;
                }
                if matches!(fault, Fault::RejectPut) || hash_reader(&body[..]).unwrap().1 != digest
                {
                    status = 400;
                } else {
                    blobs.insert(digest.to_owned());
                    status = 204;
                }
            } else if path.ends_with("/finalize") {
                let request = saved.as_ref().unwrap();
                assert!(site_blobs(&request.files)
                    .iter()
                    .all(|b| blobs.contains(&b.sha256)));
                if matches!(
                    fault,
                    Fault::RejectFinalize | Fault::RejectFinalizeTransient
                ) {
                    status = if matches!(fault, Fault::RejectFinalizeTransient) {
                        503
                    } else {
                        400
                    };
                } else {
                    let mut manifest = manifest_for("plan", request, &[]);
                    if matches!(fault, Fault::WrongManifest) {
                        manifest.files[0].sha256 = "f".repeat(64);
                    }
                    response = serde_json::to_vec(&manifest).unwrap();
                }
            } else {
                panic!("unexpected route {path}");
            }
            write!(r.get_mut(), "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n", response.len()).unwrap();
            r.get_mut().write_all(&response).unwrap();
        }
        calls
    });
    let options = PushOptions {
        site: "local".into(),
        target: "live".into(),
        cdn_prefixes: vec![],
        concurrency: 4,
    };
    let result = push_directory(dir.path(), &origin, &options);
    let ok = result.is_ok();
    if let Ok(summary) = result {
        assert_eq!(summary.site_files, 3);
        assert!(!summary.published);
        assert_eq!(summary.site_blobs_uploaded, 1);
        if repeat {
            let second = push_directory(dir.path(), &origin, &options).unwrap();
            assert_eq!(second.site_files, 3);
            assert_eq!(second.site_blobs_uploaded, 0);
        }
    }
    done.store(true, Ordering::SeqCst);
    (ok, server.join().unwrap())
}

#[test]
fn aliases_and_repeated_content_transfer_once() {
    let (ok, calls) = exercise(Fault::None, true);
    assert!(ok);
    assert_eq!(calls.iter().filter(|c| c.starts_with("PUT ")).count(), 1);
    assert_eq!(calls.iter().filter(|c| c.ends_with("/finalize")).count(), 2);
}
#[test]
fn bad_missing_descriptors_stop_before_transfer() {
    for fault in [Fault::Foreign, Fault::WrongSize, Fault::Duplicate] {
        let (ok, calls) = exercise(fault, false);
        assert!(!ok);
        assert_eq!(calls, ["POST /v0/plan"]);
    }
}
#[test]
fn changed_source_or_rejected_upload_never_finalizes() {
    for fault in [Fault::Mutation, Fault::Growth, Fault::RejectPut] {
        let (ok, calls) = exercise(fault, false);
        assert!(!ok);
        assert!(!calls.iter().any(|c| c.ends_with("/finalize")));
    }
}
#[test]
fn rejected_or_inconsistent_finalization_fails_push() {
    for fault in [Fault::RejectFinalize, Fault::WrongManifest] {
        let (ok, calls) = exercise(fault, false);
        assert!(!ok);
        assert!(calls.last().unwrap().ends_with("/finalize"));
    }
}

#[test]
fn site_upload_retries_only_replayable_unchanged_bytes() {
    let (ok, calls) = exercise(Fault::RetryPut, false);
    assert!(ok);
    assert_eq!(
        calls.iter().filter(|call| call.starts_with("PUT")).count(),
        2
    );
    for (fault, expected) in [
        (Fault::ExhaustPut, 3),
        (Fault::RetryMutation, 1),
        (Fault::RetryGrowth, 1),
    ] {
        let (ok, calls) = exercise(fault, false);
        assert!(!ok);
        assert_eq!(
            calls.iter().filter(|call| call.starts_with("PUT")).count(),
            expected
        );
        assert!(!calls.iter().any(|call| call.ends_with("/finalize")));
    }
    let (ok, calls) = exercise(Fault::RejectFinalizeTransient, false);
    assert!(!ok);
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.ends_with("/finalize"))
            .count(),
        1
    );
}
