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
fn transient(error: &PushError) -> bool {
    if let Some(status) = error.source.downcast_ref::<HttpFailure>() {
        return status.0.is_server_error();
    }
    let mut current = error.source.source();
    while let Some(e) = current {
        if e.downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::ConnectionReset)
        {
            return true;
        }
        current = e.source();
    }
    false
}
fn upload(
    client: &Client,
    path: &Path,
    part: &PresignedPart,
    source_size: u64,
) -> Result<CompletedPart, PushError> {
    for attempt in 0..3 {
        match put(
            client,
            &part.put_url,
            path,
            SourceSlice {
                offset: part.offset,
                length: part.length,
                source_size,
            },
            StatusCode::OK,
            &part.headers,
            None,
        ) {
            Ok(response) => {
                let etag = response
                    .headers()
                    .get("etag")
                    .ok_or_else(|| PushError::new(path, "missing part ETag"))?
                    .to_str()
                    .map_err(|e| PushError::new(path, e))?
                    .to_owned();
                return Ok(CompletedPart {
                    part_number: part.part_number,
                    etag,
                });
            }
            Err(error) if attempt < 2 && transient(&error) => continue,
            Err(error) => {
                return Err(PushError::new(
                    path,
                    format!("part {}: {error}", part.part_number),
                ))
            }
        }
    }
    unreachable!()
}
pub(super) fn multipart_parts(
    client: &Client,
    path: &Path,
    parts: &[PresignedPart],
    concurrency: usize,
) -> Result<Vec<CompletedPart>, PushError> {
    if concurrency == 0 {
        return Err(PushError::new(path, "concurrency must be positive"));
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
                let result = upload(client, path, &parts[index], source_size);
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
                        assert_eq!(data, vec![number as u8]);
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
        std::fs::write(&path, (1..=count).map(|n| n as u8).collect::<Vec<_>>()).unwrap();
        let client = Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .unwrap();
        let parts = (1..=count)
            .map(|n| PresignedPart {
                part_number: n as u32,
                offset: (n - 1) as u64,
                length: 1,
                put_url: format!("http://{address}/{n}"),
                headers: Default::default(),
            })
            .collect::<Vec<_>>();
        let result = multipart_parts(&client, &path, &parts, concurrency);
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
}
