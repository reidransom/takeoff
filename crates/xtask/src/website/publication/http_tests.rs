use super::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

struct Edge {
    origin: String,
    assets: Vec<Value>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Edge {
    fn new(corrupt: bool, wrong_mime: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let source = contents("A").unwrap();
        let mut served = BTreeMap::new();
        let mut assets = Vec::new();
        for (path, data) in source {
            if path.starts_with(CDN_PREFIX) {
                let key = format!(
                    "canonical/{}-{}",
                    digest(&data),
                    Path::new(&path).file_name().unwrap().to_str().unwrap()
                );
                assets
                    .push(json!({"path":path,"key":key,"url":format!("{origin}/{}",encode(&key))}));
                served.insert(
                    format!("/{}", encode(&key)),
                    (data, mime(&path).unwrap().to_owned()),
                );
            } else {
                let content_type = if wrong_mime {
                    "application/wrong"
                } else {
                    mime(&path).unwrap_or("application/octet-stream")
                };
                let bytes = if corrupt { b"wrong".to_vec() } else { data };
                if path == "index.html" {
                    served.insert("/".into(), (bytes.clone(), content_type.into()));
                }
                served.insert(format!("/{}", encode(&path)), (bytes, content_type.into()));
            }
        }
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let worker = thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).unwrap() == 0 {
                        break;
                    }
                    request.push(byte[0]);
                }
                let raw = String::from_utf8(request).unwrap();
                let path = raw.split_whitespace().nth(1).unwrap().to_owned();
                observed
                    .lock()
                    .unwrap()
                    .push((path.clone(), raw.to_ascii_lowercase()));
                let (status, data, kind) = match served.get(&path) {
                    Some((data, kind)) => ("200 OK", data.as_slice(), kind.as_str()),
                    None => ("404 Not Found", &b"missing"[..], "text/plain"),
                };
                write!(stream,"HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: {kind}\r\nConnection: close\r\n\r\n",data.len()).unwrap();
                let _ = stream.write_all(data);
            }
        });
        Self {
            origin,
            assets,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Edge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn real_http_checks_public_private_removed_index_canonical_bytes_and_header_isolation() {
    let edge = Edge::new(false, false);
    let expected = inventory(&contents("A").unwrap());
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-site-only", "private-site-marker".parse().unwrap());
    headers.insert("authorization", "Bearer private-token".parse().unwrap());
    let checked = check_http(&client, &edge.origin, &headers, &expected, &edge.assets).unwrap();
    assert_eq!(checked.iter().filter(|r| r["route"] == "cdn").count(), 5);
    for path in [
        "project.toml",
        "public/index.html",
        "_emails/secret.txt",
        "staging/release.json",
        "inventory-A.json",
        "evidence.json",
        "fixture.json",
        "token",
        "new.html",
        "assets/site/duplicate-renamed.txt",
    ] {
        assert!(
            checked
                .iter()
                .any(|r| r["path"] == path && r["status"] == 404),
            "{path}"
        );
    }
    assert!(checked.iter().any(|r| r["path"] == ""
        && r["status"] == 200
        && r["sha256"] == expected["index.html"]["sha256"]));
    for (path, headers) in edge.requests.lock().unwrap().iter() {
        if path.starts_with("/canonical/") {
            assert!(!headers.contains("private-site-marker"));
            assert!(!headers.contains("private-token"));
        } else {
            assert!(headers.contains("private-site-marker"));
        }
    }
}

#[test]
fn real_http_rejects_wrong_payload_and_mime_without_accepting_partial_evidence() {
    let expected = inventory(&contents("A").unwrap());
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    for (corrupt, mime_error, message) in [(true, false, "length/hash"), (false, true, "MIME")] {
        let edge = Edge::new(corrupt, mime_error);
        let error = check_http(
            &client,
            &edge.origin,
            &reqwest::header::HeaderMap::new(),
            &expected,
            &edge.assets,
        )
        .unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
}
