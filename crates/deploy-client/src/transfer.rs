use crate::{
    endpoint::{self, Endpoint},
    source, PushError,
};
use reqwest::{
    blocking::{Body, Client},
    StatusCode,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Take},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

#[derive(Clone)]
pub(crate) struct Slice<'a> {
    pub path: &'a str,
    pub route: String,
    pub offset: u64,
    pub length: u64,
    pub size: u64,
    pub digest: Option<&'a str>,
}
struct Reader {
    file: Take<File>,
    complete: Arc<AtomicBool>,
}
impl Read for Reader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(bytes).map_err(io::Error::other)?;
        if n == 0 && self.file.limit() > 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source slice shortened",
            ));
        }
        if self.file.limit() == 0 {
            self.complete.store(true, Ordering::Relaxed);
        }
        Ok(n)
    }
}
fn once(
    client: &Client,
    endpoint: &Endpoint<'_>,
    directory: &Path,
    slice: &Slice<'_>,
    phase: Option<&str>,
) -> Result<(), PushError> {
    let path = directory.join(slice.path);
    let (mut file, size) = source::open(&path).map_err(|e| PushError::new(slice.path, e))?;
    if size != slice.size {
        return Err(PushError::new(
            slice.path,
            "source size changed after scanning",
        ));
    }
    file.seek(SeekFrom::Start(slice.offset))
        .map_err(|e| PushError::new(slice.path, e))?;
    let mut reader = file.take(slice.length);
    if let Some(digest) = slice.digest {
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buffer)
                .map_err(|e| PushError::new(slice.path, e))?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        if reader.limit() != 0 || format!("{:x}", hash.finalize()) != digest {
            return Err(PushError::new(
                slice.path,
                "source bytes changed after scanning",
            ));
        }
        reader
            .get_mut()
            .seek(SeekFrom::Start(slice.offset))
            .map_err(|e| PushError::new(slice.path, e))?;
        reader.set_limit(slice.length);
    }
    let complete = Arc::new(AtomicBool::new(slice.length == 0));
    let response = client
        .put(endpoint.route(&slice.route))
        .bearer_auth(endpoint.token)
        .header("X-Website-Protocol-Version", "1")
        .header("content-type", "application/octet-stream")
        .body(Body::sized(
            Reader {
                file: reader,
                complete: Arc::clone(&complete),
            },
            slice.length,
        ))
        .send()
        .map_err(|e| PushError::new(slice.path, e.without_url()))?;
    endpoint::report_timing(response.headers(), phase);
    if response.status() != StatusCode::NO_CONTENT {
        let status = response.status();
        return Err(PushError::new(slice.path, HttpFailure(status, crate::endpoint::response_error(response))));
    }
    if !complete.load(Ordering::Relaxed) {
        return Err(PushError::new(slice.path, "short source slice"));
    }
    Ok(())
}
#[derive(Debug)]
struct HttpFailure(StatusCode, PushError);
impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.1)
    }
}
impl std::error::Error for HttpFailure {}
fn retryable(error: &PushError) -> bool {
    if let Some(http) = error.source.downcast_ref::<HttpFailure>() {
        return http.0.is_server_error();
    }
    error
        .source
        .downcast_ref::<reqwest::Error>()
        .is_some_and(|e| e.is_connect() || e.is_timeout() || e.is_body() || e.is_request())
}
pub(crate) fn send(
    client: &Client,
    endpoint: &Endpoint<'_>,
    directory: &Path,
    slice: &Slice<'_>,
    phase: Option<&str>,
) -> Result<(), PushError> {
    for attempt in 0..3 {
        match once(client, endpoint, directory, slice, phase) {
            Err(e) if attempt < 2 && retryable(&e) => {
                std::thread::sleep(std::time::Duration::from_millis(250 << attempt))
            }
            result => return result,
        }
    }
    unreachable!()
}
pub(crate) fn parallel(
    client: &Client,
    endpoint: &Endpoint<'_>,
    directory: &Path,
    jobs: &[Slice<'_>],
    concurrency: usize,
    phase: Option<&str>,
) -> Result<(), PushError> {
    let queue = Mutex::new((0usize, None));
    std::thread::scope(|scope| {
        let mut workers = vec![];
        for _ in 0..concurrency.min(jobs.len()) {
            let queue = &queue;
            workers.push(scope.spawn(move || loop {
                let index = {
                    let mut q = queue.lock().unwrap();
                    if q.1.is_some() || q.0 == jobs.len() {
                        break;
                    }
                    let index = q.0;
                    q.0 += 1;
                    index
                };
                if let Err(error) = send(client, endpoint, directory, &jobs[index], phase) {
                    queue.lock().unwrap().1.get_or_insert(error);
                }
            }));
        }
        for worker in workers {
            if worker.join().is_err() {
                queue
                    .lock()
                    .unwrap()
                    .1
                    .get_or_insert_with(|| PushError::new(directory, "transfer worker panicked"));
            }
        }
    });
    match queue.into_inner().unwrap().1 {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
