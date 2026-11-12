//! Explicit, real-binary loopback scenarios; never run by default workspace tests.
use super::*;
use reqwest::blocking::Client;
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::{symlink, MetadataExt},
    process::{Child, Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

fn http_client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()?)
}
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}
struct Response {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}
fn read_request(stream: &mut TcpStream) -> Result<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let parts: Vec<_> = line.split_whitespace().collect();
    require(parts.len() == 3, "malformed local HTTP request")?;
    let method = parts[0].to_owned();
    let path = parts[1].to_owned();
    let mut headers = Vec::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        require(reader.read_line(&mut line)? > 0, "truncated HTTP headers")?;
        if line == "\r\n" {
            break;
        }
        let (name, value) = line
            .trim_end()
            .split_once(':')
            .ok_or("malformed HTTP header")?;
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse::<usize>()?;
        }
        require(
            !name.eq_ignore_ascii_case("transfer-encoding"),
            "unexpected chunked local request",
        )?;
        headers.push((name.to_owned(), value.trim().to_owned()));
        require(headers.len() < 128, "too many local headers")?;
    }
    require(length <= 64 * 1024 * 1024, "oversized local request")?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Request {
        method,
        path,
        headers,
        body,
    })
}
struct LocalServer {
    base: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    errors: Arc<Mutex<Vec<String>>>,
}
impl LocalServer {
    fn start(handler: impl Fn(Request) -> Result<Response> + Send + 'static) -> Result<Self> {
        Self::listen(Some(handler), None)
    }
    fn tripwire(count: Arc<AtomicUsize>) -> Result<Self> {
        Self::listen(None::<fn(Request) -> Result<Response>>, Some(count))
    }
    fn listen<F: Fn(Request) -> Result<Response> + Send + 'static>(
        handler: Option<F>,
        count: Option<Arc<AtomicUsize>>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let base = format!("http://{}", listener.local_addr()?);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let errors = Arc::new(Mutex::new(Vec::new()));
        let failures = errors.clone();
        let thread = thread::spawn(move || loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if let Some(count) = &count {
                        count.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    let result: Result<()> = (|| {
                        let response = handler.as_ref().unwrap()(read_request(&mut stream)?)?;
                        write!(stream,"HTTP/1.1 {} Local\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",response.status,response.content_type,response.body.len())?;
                        stream.write_all(&response.body)?;
                        Ok(())
                    })();
                    if let Err(error) = result {
                        failures.lock().unwrap().push(error.to_string());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => {
                    failures.lock().unwrap().push(error.to_string());
                    break;
                }
            }
        });
        Ok(Self {
            base,
            stop,
            thread: Some(thread),
            errors,
        })
    }
    fn check(&self) -> Result<()> {
        let errors = self.errors.lock().unwrap();
        require(errors.is_empty(), format!("local HTTP errors: {errors:?}"))
    }
}
impl Drop for LocalServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
struct Process {
    child: Child,
    readers: Vec<JoinHandle<std::io::Result<Vec<u8>>>>,
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }
}
fn run_command(command: &mut Command, timeout: u64) -> Result<Output> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().ok_or("missing client stdout")?;
    let mut stderr = child.stderr.take().ok_or("missing client stderr")?;
    let mut process = Process {
        child,
        readers: vec![
            thread::spawn(move || {
                let mut bytes = Vec::new();
                stdout.read_to_end(&mut bytes)?;
                Ok(bytes)
            }),
            thread::spawn(move || {
                let mut bytes = Vec::new();
                stderr.read_to_end(&mut bytes)?;
                Ok(bytes)
            }),
        ],
    };
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let status = loop {
        if let Some(status) = process.child.try_wait()? {
            break status;
        }
        require(Instant::now() < deadline, "actual client timed out")?;
        thread::sleep(Duration::from_millis(10));
    };
    let stdout = process
        .readers
        .remove(0)
        .join()
        .map_err(|_| "stdout reader panicked")??;
    let stderr = process
        .readers
        .remove(0)
        .join()
        .map_err(|_| "stderr reader panicked")??;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}
fn executable(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize().map_err(|error| {
        format!(
            "missing actual executable {}: {error}; run cargo build --locked --workspace",
            path.display()
        )
    })?;
    require(
        path.is_file(),
        format!("not an executable file: {}", path.display()),
    )?;
    Ok(path)
}
fn daemon(server: &Path, work: &Path) -> Result<(Process, String, Vec<String>)> {
    let args = vec![
        server.to_string_lossy().into_owned(),
        "--listen".into(),
        "127.0.0.1:0".into(),
        "--root".into(),
        work.join("transfer").to_string_lossy().into_owned(),
        "--cdn-root".into(),
        work.join("cdn").to_string_lossy().into_owned(),
    ];
    let mut child = Command::new(server)
        .args(&args[1..])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take().ok_or("missing daemon stderr")?;
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let _ = sender.send(line);
        let mut remaining = Vec::new();
        reader.read_to_end(&mut remaining)?;
        Ok(remaining)
    });
    let process = Process {
        child,
        readers: vec![reader],
    };
    let line = receiver
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| "daemon failed to announce its loopback port within 15 seconds")?;
    let address = line
        .trim()
        .strip_prefix("listening on ")
        .ok_or_else(|| format!("unexpected daemon announcement: {line}"))?;
    let socket: std::net::SocketAddr = address.parse()?;
    require(
        socket.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) && socket.port() != 0,
        "daemon announced non-loopback address",
    )?;
    Ok((process, format!("http://{socket}"), args))
}
fn fetch(client: &Client, url: &str) -> Result<(Vec<u8>, String)> {
    let parsed = reqwest::Url::parse(url)?;
    require(
        matches!(
            parsed.host_str(),
            Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
        ),
        format!("refusing non-loopback HTTP: {url}"),
    )?;
    let response = client.get(parsed).send()?;
    require(
        response.status().is_success(),
        format!("HTTP failed for {url}: {}", response.status()),
    )?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    Ok((response.bytes()?.to_vec(), content_type))
}
type Snapshot = BTreeMap<String, (u64, u64, i64, i64)>;
fn snapshot(root: &Path) -> Result<Snapshot> {
    fn walk(root: &Path, path: &Path, result: &mut Snapshot) -> Result<()> {
        for entry in fs::read_dir(path)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                walk(root, &path, result)?;
            } else {
                require(metadata.is_file(), "nonregular storage entry")?;
                result.insert(
                    path.strip_prefix(root)?.to_string_lossy().into_owned(),
                    (
                        metadata.ino(),
                        metadata.len(),
                        metadata.mtime(),
                        metadata.mtime_nsec(),
                    ),
                );
            }
        }
        Ok(())
    }
    let mut result = Snapshot::new();
    walk(root, root, &mut result)?;
    Ok(result)
}
fn decode(path: &str) -> Result<String> {
    let mut out = Vec::new();
    let bytes = path.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            require(i + 2 < bytes.len(), "truncated URL escape")?;
            out.push(u8::from_str_radix(
                std::str::from_utf8(&bytes[i + 1..i + 3])?,
                16,
            )?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(String::from_utf8(out)?)
}
#[derive(Default)]
struct Recording {
    requests: Vec<Value>,
    plans: Vec<Value>,
}
pub fn smoke(source: &Path, evidence: &Path, client: &Path, server: &Path) -> Result<()> {
    let source = safe_path(source)?;
    let evidence = outside(evidence, &source)?;
    let expected = inventory(&contents("A")?);
    require(scan(&source)?.0==expected,"smoke source must be the complete exact revision A fixture; run website-generate in a disposable destination")?;
    let client = executable(client)?;
    let server = executable(server)?;
    let work = tempfile::Builder::new()
        .prefix("takeoff-website-smoke-")
        .tempdir()?;
    let (_daemon, upstream, server_command) = daemon(&server, work.path())?;
    let recording = Arc::new(Mutex::new(Recording::default()));
    let recorded = recording.clone();
    let forwarding = http_client()?;
    let proxy = LocalServer::start(move |request| {
        let mut builder = forwarding.request(
            reqwest::Method::from_bytes(request.method.as_bytes())?,
            format!("{upstream}{}", request.path),
        );
        for (name, value) in &request.headers {
            if !["host", "connection", "content-length"]
                .contains(&name.to_ascii_lowercase().as_str())
            {
                builder = builder.header(name.as_str(), value.as_str());
            }
        }
        let request_bytes = request.body.len();
        let response = builder.body(request.body).send()?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let body = response.bytes()?.to_vec();
        let mut records = recorded.lock().unwrap();
        records.requests.push(json!({"method":request.method,"path":request.path,"bytes":request_bytes,"status":status}));
        if request.path == "/v0/plan" && status == 200 {
            records.plans.push(serde_json::from_slice(&body)?);
        }
        Ok(Response {
            status,
            content_type,
            body,
        })
    })?;
    let push = vec![
        client.to_string_lossy().into_owned(),
        "push".into(),
        source.to_string_lossy().into_owned(),
        "--url".into(),
        format!("{}/v0", proxy.base),
        "--site".into(),
        "takeoff-fixture".into(),
        "--cdn-prefix".into(),
        CDN_PREFIX.into(),
    ];
    let http = http_client()?;
    let mut summaries = Vec::new();
    let mut manifests = Vec::new();
    let mut storage_before = None;
    let site_expected: Inventory = expected
        .iter()
        .filter(|(_, v)| v["route"] == "site")
        .map(|(p, v)| (p.clone(), v.clone()))
        .collect();
    for iteration in 0..2 {
        let output = run_command(
            Command::new(&client)
                .args(&push[1..])
                .current_dir(work.path())
                .env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("ALL_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("all_proxy"),
            120,
        )?;
        require(
            output.status.success(),
            format!(
                "actual push failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )?;
        let summary = String::from_utf8(output.stdout)?.trim().to_owned();
        require(
            summary.starts_with("staged "),
            format!("expected staging summary: {summary}"),
        )?;
        let plans = recording.lock().unwrap().plans.clone();
        require(
            plans.len() == iteration + 1,
            "expected one real plan per push",
        )?;
        let plan = &plans[iteration];
        let plan_id = plan["plan_id"].as_str().ok_or("missing plan ID")?;
        require(
            !plan_id.is_empty()
                && Path::new(plan_id).components().count() == 1
                && !matches!(
                    Path::new(plan_id).components().next(),
                    Some(Component::ParentDir | Component::RootDir)
                ),
            "unsafe plan ID",
        )?;
        let staging = work.path().join("transfer/staging");
        require(
            fs::read_dir(&staging)?.count() == iteration + 1,
            "unexpected staging inventory",
        )?;
        let envelope = staging.join(plan_id);
        let names: BTreeSet<_> = fs::read_dir(&envelope)?
            .map(|p| p.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<_>>()?;
        require(
            names == BTreeSet::from(["public".into(), "release.json".into()]),
            "unexpected envelope entries",
        )?;
        require(
            scan(&envelope.join("public"))?.0 == site_expected,
            "candidate public tree mismatch",
        )?;
        let manifest: Value = serde_json::from_slice(&fs::read(envelope.join("release.json"))?)?;
        let manifest_files = manifest["files"]
            .as_array()
            .ok_or("manifest files missing")?;
        let manifest_site: BTreeMap<_, _> = manifest_files
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap_or("").to_owned(),
                    json!({"size":f["size"],"sha256":f["sha256"],"route":"site"}),
                )
            })
            .collect();
        require(
            manifest_files.len() == site_expected.len() && manifest_site == site_expected,
            "manifest file inventory mismatch",
        )?;
        require(
            serde_json::from_slice::<Value>(&fs::read(envelope.join("public/release.json"))?)?
                ["kind"]
                == "ordinary-public-content",
            "ordinary public JSON lost",
        )?;
        let assets = plan["assets"].as_array().ok_or("plan assets missing")?;
        check_assets(&expected, assets)?;
        let wanted: BTreeSet<_> = assets
            .iter()
            .map(|a| a["url"].as_str().unwrap_or(""))
            .collect();
        let manifest_assets = manifest["assets"]
            .as_array()
            .ok_or("manifest assets missing")?;
        require(
            manifest_assets.len() == 4
                && manifest_assets
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<BTreeSet<_>>()
                    == wanted,
            "manifest canonical asset URLs mismatch",
        )?;
        // The private daemon supplies bytes/length, not a published CDN MIME policy.
        for asset in assets {
            let path = asset["path"].as_str().ok_or("missing asset path")?;
            let (bytes, _) = fetch(&http, asset["url"].as_str().ok_or("missing canonical URL")?)?;
            check_payload(path, &bytes, &expected[path])?;
        }
        let storage = (
            snapshot(&work.path().join("transfer/blobs"))?,
            snapshot(&work.path().join("cdn"))?,
        );
        let missing = plan["missing_blobs"]
            .as_array()
            .ok_or("missing blob list")?;
        let uploads = plan["cdn_uploads"]
            .as_array()
            .ok_or("missing upload list")?;
        if iteration == 0 {
            let unique: BTreeSet<_> = site_expected
                .values()
                .map(|v| v["sha256"].as_str().unwrap())
                .collect();
            require(
                unique.len() == 18 && missing.len() == 18,
                "expected 18 unique initial site blobs",
            )?;
            require(
                missing
                    .iter()
                    .filter_map(|b| b["sha256"].as_str())
                    .collect::<BTreeSet<_>>()
                    == unique,
                "initial missing blob hashes mismatch",
            )?;
            require(
                uploads.len() == 4
                    && uploads
                        .iter()
                        .filter(|u| u.get("SinglePut").is_some())
                        .count()
                        == 3
                    && uploads
                        .iter()
                        .filter(|u| u.get("Multipart").is_some())
                        .count()
                        == 1,
                "initial CDN upload classes mismatch",
            )?;
            let keys: BTreeSet<_> = uploads
                .iter()
                .filter_map(|u| u.as_object()?.values().next()?.get("key")?.as_str())
                .collect();
            require(keys.len() == 4, "initial upload keys mismatch")?;
            let multipart = uploads
                .iter()
                .find_map(|u| u.get("Multipart"))
                .ok_or("missing multipart upload")?;
            require(
                multipart["parts"]
                    .as_array()
                    .ok_or("missing multipart parts")?
                    .iter()
                    .map(|p| p["length"].as_u64().unwrap_or(0))
                    .collect::<Vec<_>>()
                    == vec![LIMIT as u64, 1],
                "multipart lengths mismatch",
            )?;
            require(
                summary.contains("(2 multipart chunks)"),
                "initial multipart summary mismatch",
            )?;
            storage_before = Some(storage);
        } else {
            require(
                missing.is_empty() && uploads.is_empty(),
                "repeat planned upload work",
            )?;
            require(
                summary.contains("(0 blobs uploaded)") && summary.contains("(0 multipart chunks)"),
                "repeat upload summary mismatch",
            )?;
            require(
                storage_before.as_ref() == Some(&storage),
                "repeat changed CAS/CDN inode, length, or mtime",
            )?;
        }
        summaries.push(summary);
        manifests.push(manifest);
    }
    let preview_root = source.clone();
    let preview = LocalServer::start(move |request| {
        require(request.method == "GET", "preview only supports GET")?;
        let decoded = decode(request.path.split('?').next().unwrap_or(""))?;
        let relative = decoded.trim_start_matches('/');
        let relative = if relative.is_empty() {
            "index.html"
        } else {
            relative
        };
        require(
            Path::new(relative)
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
            "unsafe preview path",
        )?;
        let path = preview_root.join(relative);
        let body = fs::read(path)?;
        let content_type = if relative.ends_with(".js") {
            "text/javascript"
        } else {
            mime(relative).unwrap_or("application/octet-stream")
        };
        Ok(Response {
            status: 200,
            content_type: content_type.into(),
            body,
        })
    })?;
    let mut responses = Vec::new();
    for (path, item) in &site_expected {
        let (data, content_type) = fetch(&http, &format!("{}/{}", preview.base, encode(path)))?;
        check_bytes(path, &data, item, &content_type)?;
        responses.push(json!({"path":path,"bytes":data.len(),"content_type":content_type}));
    }
    require(
        fetch(&http, &format!("{}/", preview.base))?.0 == fs::read(source.join("index.html"))?,
        "preview index mismatch",
    )?;
    preview.check()?;
    proxy.check()?;
    let records = recording.lock().unwrap();
    let first = &records.plans[0];
    let result = json!({"scope":"private local staging, not Dash publication","push_command":push,"server_command":server_command,"summaries":summaries,"files":expected.len(),"source_bytes":expected.values().map(|v|v["size"].as_u64().unwrap()).sum::<u64>(),"site_files":site_expected.len(),"site_bytes":site_expected.values().map(|v|v["size"].as_u64().unwrap()).sum::<u64>(),"first_missing_site_blobs":first["missing_blobs"].as_array().unwrap().len(),"first_missing_site_bytes":first["missing_blobs"].as_array().unwrap().iter().map(|v|v["size"].as_u64().unwrap()).sum::<u64>(),"first_cdn_single_puts":3,"first_cdn_multipart_parts":[LIMIT,1],"repeat_missing_site_blobs":0,"repeat_cdn_upload_plans":0,"repeat_storage_unchanged":true,"preview_responses":responses,"plans":records.plans.iter().map(|p|json!({"plan_id":p["plan_id"],"assets":p["assets"]})).collect::<Vec<_>>(),"manifests":manifests,"proxied_requests":records.requests,"limitations":["Visual appearance unverified; no browser opened","No Dash publication or cloud/provider proof","Proxy records control/site requests, CDN upload URLs go directly to Rust"]});
    write_json(&evidence, &result)?;
    for summary in summaries {
        println!("{summary}");
    }
    println!("Verified {} source-preview files plus /; all 5 CDN associations and exact candidate trees; repeat zero upload plans. Evidence: {}",site_expected.len(),evidence.display());
    Ok(())
}
fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let path = entry?.path();
        let target = destination.join(path.file_name().ok_or("missing filename")?);
        if path.is_dir() {
            copy_tree(&path, &target)?;
        } else {
            fs::copy(path, target)?;
        }
    }
    Ok(())
}
pub fn preflight(client: &Path, evidence: &Path) -> Result<()> {
    let evidence = outside(evidence, &repo().join("takeoff-test"))?;
    let client = executable(client)?;
    let work = tempfile::Builder::new()
        .prefix("takeoff-negative-")
        .tempdir()?;
    let pristine = work.path().join("pristine");
    let expected = generate(&pristine, "A", &work.path().join("inventory.json"))?;
    let requests = Arc::new(AtomicUsize::new(0));
    let boundary = LocalServer::tripwire(requests.clone())?;
    let mut observations = Vec::new();
    for case in [
        "omitted-prefix",
        "root-symlink",
        "root-file",
        "file-symlink",
        "directory-symlink",
        "fifo",
        "backslash",
    ] {
        let source = work.path().join(case);
        copy_tree(&pristine, &source)?;
        let mut argument = source.clone();
        match case {
            "root-symlink" => {
                argument = work.path().join("linked-root");
                symlink(&source, &argument)?;
            }
            "root-file" => argument = source.join("index.html"),
            "file-symlink" => symlink(pristine.join("index.html"), source.join("linked-file"))?,
            "directory-symlink" => symlink(pristine.join("docs"), source.join("linked-directory"))?,
            "fifo" => {
                let name =
                    std::ffi::CString::new(source.join("pipe").as_os_str().as_encoded_bytes())?;
                require(
                    unsafe { libc::mkfifo(name.as_ptr(), 0o600) } == 0,
                    format!("mkfifo failed: {}", std::io::Error::last_os_error()),
                )?;
            }
            "backslash" => fs::write(source.join("unsafe\\name.txt"), b"not a wire path")?,
            _ => {}
        }
        for (protocol, suffix) in [("Dash", ""), ("private", "/v0")] {
            let mut args = vec![
                client.to_string_lossy().into_owned(),
                "push".into(),
                argument.to_string_lossy().into_owned(),
                "--url".into(),
                format!("{}{suffix}", boundary.base),
                "--site".into(),
                "takeoff-fixture".into(),
            ];
            if case == "omitted-prefix" {
                args.push("--no-cdn".into());
            } else {
                args.extend(["--cdn-prefix".into(), CDN_PREFIX.into()]);
            }
            let mut command = Command::new(&client);
            command
                .args(&args[1..])
                .current_dir(work.path())
                .env_clear();
            for key in ["PATH", "HOME", "USER", "LANG", "LC_ALL"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            command.env("DASH_API_TOKEN", "inert-preflight-token");
            let output = run_command(&mut command, 15)?;
            require(
                !output.status.success(),
                format!("invalid source accepted: {case}/{protocol}"),
            )?;
            require(
                requests.load(Ordering::SeqCst) == 0,
                format!("invalid source reached network: {case}/{protocol}"),
            )?;
            let stdout = String::from_utf8(output.stdout)?;
            let stderr = String::from_utf8(output.stderr)?;
            require(
                !stdout.contains("inert-preflight-token")
                    && !stderr.contains("inert-preflight-token"),
                "preflight leaked inert token",
            )?;
            observations.push(json!({"case":case,"protocol":protocol,"command":args,"returncode":output.status.code().unwrap_or(-1),"requests":0,"stderr":stderr.trim()}));
        }
    }
    require(
        scan(&pristine)?.0 == expected,
        "preflight modified pristine source",
    )?;
    // Close and join the listener before accepting zero as the final connection count.
    boundary.check()?;
    drop(boundary);
    require(
        requests.load(Ordering::SeqCst) == 0,
        "preflight contacted tripwire",
    )?;
    require(
        observations.len() == 14,
        "expected all fourteen preflight cases",
    )?;
    write_json(
        &evidence,
        &json!({"cases":observations,"requests":0,"pristine_unchanged":true,"limitations":"Preflight only; publication/admission use existing Dash regressions"}),
    )?;
    println!(
        "Rejected 14 actual CLI cases with zero network requests; evidence: {}",
        evidence.display()
    );
    Ok(())
}
