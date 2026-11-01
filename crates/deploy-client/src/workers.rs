use super::*;
use std::sync::Mutex;
#[derive(Debug)]
pub(super) struct HttpFailure(pub StatusCode);
impl fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {}", self.0)
    }
}
impl Error for HttpFailure {}

const MAX_ATTEMPTS: usize = 3;
const MAX_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

fn delay(retry: usize) -> std::time::Duration {
    std::time::Duration::from_millis(250)
        .saturating_mul(2u32.saturating_pow(retry as u32))
        .min(MAX_DELAY)
}

pub(super) fn retry<T>(
    operation: impl FnMut(usize) -> Result<T, PushError>,
) -> Result<T, PushError> {
    retry_with(operation, std::thread::sleep)
}

fn retry_with<T>(
    mut operation: impl FnMut(usize) -> Result<T, PushError>,
    mut sleep: impl FnMut(std::time::Duration),
) -> Result<T, PushError> {
    for attempt in 0..MAX_ATTEMPTS {
        match operation(attempt) {
            Ok(value) => return Ok(value),
            Err(error) if attempt + 1 < MAX_ATTEMPTS && transient(&error) => {
                // The operation has returned and dropped its body/response before waiting.
                drop(error);
                sleep(delay(attempt));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}
fn transient(error: &PushError) -> bool {
    if let Some(status) = error.source.downcast_ref::<HttpFailure>() {
        return status.0.is_server_error();
    }
    // Blocking reqwest can lose the socket error when its streaming-body
    // channel disconnects. Local reader failures retain an io::Error source
    // and must not be mistaken for that transport interruption.
    let Some(transport) = error.source.downcast_ref::<reqwest::Error>() else {
        return false;
    };
    let disconnected_body = transport.is_body();
    let mut current = transport.source();
    while let Some(e) = current {
        if let Some(error) = e.downcast_ref::<io::Error>() {
            return error.kind() == io::ErrorKind::ConnectionReset;
        }
        current = e.source();
    }
    disconnected_body
}
fn upload(
    client: &Client,
    path: &Path,
    part: &PresignedPart,
    source_size: u64,
    sha256: &str,
) -> Result<CompletedPart, PushError> {
    let response = put(
        client,
        &part.put_url,
        path,
        SourceSlice {
            offset: part.offset,
            length: part.length,
            source_size,
            sha256,
        },
        StatusCode::OK,
        &part.headers,
        None,
    )
    .map_err(|error| PushError::new(path, format!("part {}: {error}", part.part_number)))?;
    let etag = response
        .headers()
        .get("etag")
        .ok_or_else(|| PushError::new(path, "missing part ETag"))?
        .to_str()
        .map_err(|e| PushError::new(path, e))?
        .to_owned();
    Ok(CompletedPart {
        part_number: part.part_number,
        etag,
    })
}
pub(super) fn multipart_parts(
    client: &Client,
    path: &Path,
    parts: &[PresignedPart],
    concurrency: usize,
    checksums: &[String],
) -> Result<Vec<CompletedPart>, PushError> {
    if concurrency == 0 {
        return Err(PushError::new(path, "concurrency must be positive"));
    }
    if parts.len() != checksums.len() {
        return Err(PushError::new(path, "missing scanned part checksums"));
    }
    let source_size = parts.iter().map(|p| p.offset + p.length).max().unwrap_or(0);
    struct Queue {
        next: usize,
        error: Option<PushError>,
        completed: Vec<CompletedPart>,
    }
    let queue = Mutex::new(Queue {
        next: 0,
        error: None,
        completed: Vec::with_capacity(parts.len()),
    });
    std::thread::scope(|scope| {
        let mut workers = vec![];
        for _ in 0..concurrency.min(parts.len()) {
            let queue = &queue;
            workers.push(scope.spawn(move || loop {
                let index = {
                    let mut q = queue.lock().unwrap();
                    if q.error.is_some() || q.next == parts.len() {
                        break;
                    }
                    let index = q.next;
                    q.next += 1;
                    index
                };
                let result = upload(client, path, &parts[index], source_size, &checksums[index]);
                let mut q = queue.lock().unwrap();
                match result {
                    Ok(part) => q.completed.push(part),
                    Err(error) => {
                        if q.error.is_none() {
                            q.error = Some(error);
                        }
                    }
                }
            }));
        }
        for worker in workers {
            if worker.join().is_err() {
                let mut q = queue.lock().unwrap();
                if q.error.is_none() {
                    q.error = Some(PushError::new(path, "multipart worker panicked"));
                }
            }
        }
    });
    let q = queue.into_inner().unwrap();
    if let Some(error) = q.error {
        return Err(error);
    }
    let mut completed = q.completed;
    completed.sort_by_key(|p| p.part_number);
    Ok(completed)
}
#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    #[test]
    fn backoff_progression_cap_and_exhaustion() {
        use std::time::Duration;
        assert_eq!(
            (0..5).map(delay).collect::<Vec<_>>(),
            [250, 500, 500, 500, 500].map(Duration::from_millis)
        );
        let mut attempts = vec![];
        let mut waits = vec![];
        let result: Result<(), _> = retry_with(
            |attempt| {
                attempts.push(attempt);
                Err(PushError::new(
                    "source",
                    HttpFailure(StatusCode::SERVICE_UNAVAILABLE),
                ))
            },
            |delay| waits.push(delay),
        );
        assert!(result.is_err());
        assert_eq!(attempts, [0, 1, 2]);
        assert_eq!(waits, [250, 500].map(Duration::from_millis));
    }

    #[test]
    fn permanent_errors_never_wait() {
        for code in [400, 401, 403, 404, 409, 422] {
            let mut attempts = 0;
            let result: Result<(), _> = retry_with(
                |_| {
                    attempts += 1;
                    Err(PushError::new(
                        "source",
                        HttpFailure(StatusCode::from_u16(code).unwrap()),
                    ))
                },
                |_| panic!("permanent error waited"),
            );
            assert!(result.is_err());
            assert_eq!(attempts, 1);
        }
        for kind in [
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::InvalidData,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::ConnectionReset,
        ] {
            let result: Result<(), _> = retry_with(
                |_| {
                    Err(PushError::new(
                        "source",
                        io::Error::new(kind, "source failure"),
                    ))
                },
                |_| panic!("local source error waited"),
            );
            assert!(result.is_err());
        }
    }
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{atomic::AtomicUsize, Barrier},
    };
    fn exercise(
        code: u16,
        failures: usize,
        count: usize,
        concurrency: usize,
        expected: usize,
    ) -> (bool, usize, Vec<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let attempts = Arc::new(Mutex::new(vec![0usize; count]));
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(concurrency.min(count)));
        let a = attempts.clone();
        let m = maximum.clone();
        let server = std::thread::spawn(move || {
            std::thread::scope(|scope| {
                for _ in 0..expected {
                    let (socket, _) = listener.accept().unwrap();
                    let a = a.clone();
                    let active = active.clone();
                    let maximum = maximum.clone();
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        socket.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
                        let mut reader = BufReader::new(socket);
                        let mut first = String::new();
                        reader.read_line(&mut first).unwrap();
                        let number: usize = first.split_whitespace().nth(1).unwrap().trim_start_matches('/').parse().unwrap();
                        let mut length = 0;
                        loop {
                            let mut line = String::new();
                            reader.read_line(&mut line).unwrap();
                            if line == "\r\n" { break; }
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") { length = v.trim().parse().unwrap(); }
                            }
                        }
                        let mut data = vec![0; length];
                        reader.read_exact(&mut data).unwrap();
                        assert_eq!(data, vec![number as u8; 3]);
                        let attempt = {
                            let mut a = a.lock().unwrap();
                            a[number - 1] += 1;
                            a[number - 1]
                        };
                        let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                        maximum.fetch_max(n, Ordering::SeqCst);
                        if attempt == 1 { barrier.wait(); }
                        let status = if number == 1 && attempt <= failures { code } else { 200 };
                        // End the measured request before its response permits another request.
                        active.fetch_sub(1, Ordering::SeqCst);
                        if status == 0 {
                            use std::os::fd::AsRawFd;
                            let linger = libc::linger { l_onoff: 1, l_linger: 0 };
                            // Closing with zero linger produces a real TCP reset.
                            assert_eq!(unsafe {
                                libc::setsockopt(reader.get_ref().as_raw_fd(), libc::SOL_SOCKET,
                                    libc::SO_LINGER, (&linger as *const libc::linger).cast(),
                                    std::mem::size_of::<libc::linger>() as libc::socklen_t)
                            }, 0);
                            return;
                        }
                        write!(reader.get_mut(), "HTTP/1.1 {status} Result\r\nContent-Length: 0\r\nConnection: close\r\nETag: \"opaque-{number}\"\r\n\r\n").unwrap();
                    });
                }
            });
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        std::fs::write(
            &path,
            (1..=count).flat_map(|n| [n as u8; 3]).collect::<Vec<_>>(),
        )
        .unwrap();
        let client = Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .unwrap();
        let parts = (1..=count)
            .map(|n| PresignedPart {
                part_number: n as u32,
                offset: ((n - 1) * 3) as u64,
                length: 3,
                put_url: format!("http://{address}/{n}"),
                headers: Default::default(),
            })
            .collect::<Vec<_>>();
        let checksums = (1..=count)
            .map(|n| format!("{:x}", sha2::Sha256::digest([n as u8; 3])))
            .collect::<Vec<_>>();
        let result = multipart_parts(&client, &path, &parts, concurrency, &checksums);
        server.join().unwrap();
        if let Ok(parts) = &result {
            assert_eq!(
                parts.iter().map(|p| p.etag.as_str()).collect::<Vec<_>>(),
                (1..=count)
                    .map(|n| format!("\"opaque-{n}\""))
                    .collect::<Vec<_>>()
            );
        }
        let attempts = attempts.lock().unwrap().clone();
        (result.is_ok(), m.load(Ordering::SeqCst), attempts)
    }
    #[test]
    fn bounded_overlap_and_retry_only_failed_part() {
        let (ok, max, attempts) = exercise(503, 1, 4, 2, 5);
        assert!(ok);
        assert_eq!(max, 2);
        assert_eq!(attempts, vec![2, 1, 1, 1]);
    }
    #[test]
    fn retry_limit() {
        let (ok, _, attempts) = exercise(503, 5, 1, 1, 3);
        assert!(!ok);
        assert_eq!(attempts, vec![3]);
    }
    #[test]
    fn no_retry_on_client_error() {
        let (ok, _, attempts) = exercise(400, 5, 1, 1, 1);
        assert!(!ok);
        assert_eq!(attempts, vec![1]);
    }
    #[test]
    fn retry_connection_reset() {
        let (ok, _, attempts) = exercise(0, 1, 1, 1, 2);
        assert!(ok);
        assert_eq!(attempts, vec![2]);
    }

    #[test]
    fn retry_rechecks_failed_slice_with_controlled_sleeper() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        std::fs::write(&path, b"aaaBBBccc").unwrap();
        let digest = format!("{:x}", sha2::Sha256::digest(b"BBB"));
        let client = Client::new();
        let mut attempts = 0;
        let result: Result<Response, _> = retry_with(
            |attempt| {
                attempts += 1;
                if attempt == 0 {
                    return Err(PushError::new(&path, HttpFailure(StatusCode::BAD_GATEWAY)));
                }
                put_once(
                    &client,
                    "http://127.0.0.1:1/",
                    &path,
                    SourceSlice {
                        offset: 3,
                        length: 3,
                        source_size: 9,
                        sha256: &digest,
                    },
                    StatusCode::OK,
                    &BTreeMap::new(),
                    None,
                    true,
                )
            },
            |_| std::fs::write(&path, b"aaaNEWccc").unwrap(),
        );
        assert_eq!(attempts, 2);
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("source bytes changed"));
    }

    #[test]
    fn streaming_reset_reopens_and_seeks_failed_part() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let bytes = vec![b'x'; 4 * 1024 * 1024];
        let expected = bytes.clone();
        let server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                }
                if attempt == 0 {
                    reader.read_exact(&mut [0; 4096]).unwrap();
                    let linger = libc::linger {
                        l_onoff: 1,
                        l_linger: 0,
                    };
                    assert_eq!(
                        unsafe {
                            libc::setsockopt(
                                reader.get_ref().as_raw_fd(),
                                libc::SOL_SOCKET,
                                libc::SO_LINGER,
                                (&linger as *const libc::linger).cast(),
                                std::mem::size_of::<libc::linger>() as libc::socklen_t,
                            )
                        },
                        0
                    );
                } else {
                    let mut actual = vec![0; expected.len()];
                    reader.read_exact(&mut actual).unwrap();
                    assert_eq!(actual, expected);
                    write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\nETag: exact\r\n\r\n").unwrap();
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        let mut source = b"not-this".to_vec();
        source.extend_from_slice(&bytes);
        std::fs::write(&path, source).unwrap();
        let part = PresignedPart {
            part_number: 2,
            offset: 8,
            length: bytes.len() as u64,
            put_url: format!("http://{address}/2"),
            headers: BTreeMap::new(),
        };
        let client = Client::builder()
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
        let result = put(
            &client,
            &part.put_url,
            &path,
            SourceSlice {
                offset: 8,
                length: bytes.len() as u64,
                source_size: bytes.len() as u64 + 8,
                sha256: &digest,
            },
            StatusCode::OK,
            &BTreeMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(result.headers()["etag"], "exact");
        server.join().unwrap();
    }
}
