use super::*;
use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

struct Edge {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Drop for Edge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}
fn unquote(path: &str) -> String {
    let mut bytes = Vec::new();
    let mut cursor = path.as_bytes().iter().copied();
    while let Some(byte) = cursor.next() {
        if byte == b'%' {
            let hex = [cursor.next().unwrap(), cursor.next().unwrap()];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap());
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).unwrap()
}

#[test]
fn published_http_checks_aliases_mime_encoded_paths_privacy_and_digest() {
    let (_, expected, _, after) = super::observation();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let mut assets = after["deployments"][0]["inventory"]["assets"]
        .as_array()
        .unwrap()
        .clone();
    for asset in &mut assets {
        asset["url"] = json!(format!("{origin}/cdn/{}", asset["key"].as_str().unwrap()));
    }
    let files = contents("A").unwrap();
    let cdn: BTreeMap<_, _> = assets
        .iter()
        .map(|a| {
            (
                format!("cdn/{}", a["key"].as_str().unwrap()),
                a["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let corrupt = Arc::new(AtomicBool::new(false));
    let records = Arc::new(Mutex::new(Vec::new()));
    let (thread_stop, thread_corrupt, thread_records) =
        (stop.clone(), corrupt.clone(), records.clone());
    let worker = thread::spawn(move || {
        while !thread_stop.load(Ordering::Relaxed) {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("{error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = unquote(
                line.split_whitespace()
                    .nth(1)
                    .unwrap()
                    .trim_start_matches('/'),
            );
            let mut authorization = None;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        authorization = Some(value.trim().to_owned());
                    }
                }
            }
            thread_records
                .lock()
                .unwrap()
                .push((path.clone(), authorization));
            let is_cdn = path.starts_with("cdn/");
            let source = if is_cdn {
                cdn.get(&path).map(String::as_str)
            } else if path.is_empty() {
                Some("index.html")
            } else if path.starts_with(CDN_PREFIX) {
                None
            } else {
                Some(path.as_str())
            };
            let body = source.and_then(|source| files.get(source));
            let status = if body.is_some() {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let data = if is_cdn && thread_corrupt.load(Ordering::Relaxed) {
                b"wrong".as_slice()
            } else {
                body.map(Vec::as_slice).unwrap_or_default()
            };
            let content_type = if is_cdn {
                "application/octet-stream"
            } else {
                source.and_then(mime).unwrap_or("application/octet-stream")
            };
            write!(stream,"HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n",data.len()).unwrap();
            stream.write_all(data).unwrap();
        }
    });
    let _edge = Edge {
        stop,
        worker: Some(worker),
    };
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_static("Bearer site-only"),
    );
    let checked = check_http(&client, &origin, &headers, &expected, &assets).unwrap();
    assert_eq!(checked.iter().filter(|r| r["route"] == "cdn").count(), 5);
    assert!(checked
        .iter()
        .any(|r| r["path"] == "assets/site/names/café 100%.txt" && r["status"] == 200));
    assert!(checked
        .iter()
        .any(|r| r["path"] == "_emails/secret.txt" && r["status"] == 404));
    for (path, auth) in records.lock().unwrap().iter() {
        if path.starts_with("cdn/") {
            assert!(auth.is_none());
        } else {
            assert_eq!(auth.as_deref(), Some("Bearer site-only"));
        }
    }
    corrupt.store(true, Ordering::Relaxed);
    assert!(check_http(&client, &origin, &headers, &expected, &assets).is_err());
}
