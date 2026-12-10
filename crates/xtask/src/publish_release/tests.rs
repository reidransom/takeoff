use super::*;
use flate2::{write::GzEncoder, Compression};
use std::{
    io::Write,
    net::{TcpListener, TcpStream},
    os::unix::fs::symlink,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};
use tempfile::TempDir;

const TAG: &str = "v1.2.3";
const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TOKEN: &str = "local-test-secret";
const CAPABILITY: &str = "private-capability";
const CLIENT: &str = "takeoff-v1.2.3-linux-amd64.tar.gz";
const DAEMON: &str = "takeoffd-v1.2.3-linux-amd64.tar.gz";

fn archive(entries: &[(&str, u8, u32, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for &(name, kind, mode, bytes) in entries {
        // Raw names intentionally allow traversal test cases.
        let mut header = tar::Header::new_gnu();
        header.as_mut_bytes()[..100].fill(0);
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_mode(mode);
        header.set_entry_type(tar::EntryType::new(kind));
        header.set_size(bytes.len() as u64);
        header.set_uid(123);
        header.set_mtime(123456789); // Publisher must not demand deterministic headers.
        header.set_cksum();
        tar.append(&header, bytes).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn zip_archive(name: &str, bytes: &[u8], symlink: bool) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    if symlink {
        writer.add_symlink(name, "outside", options).unwrap();
    } else {
        writer.start_file(name, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn write_packages(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut expected = BTreeMap::new();
    for package in PACKAGES {
        let binary = package.entry();
        // Binary MIME round-tripping, deliberately not a native executable.
        let payload: Vec<_> = binary.bytes().chain(0..=255).collect();
        let bytes = if package.is_windows() {
            zip_archive(binary, &payload, false)
        } else {
            archive(&[(binary, b'0', 0o755, &payload)])
        };
        expected.insert(package.filename(TAG), bytes);
    }
    write_checksums(root, &mut expected);
    expected
}

fn write_checksums(root: &Path, expected: &mut BTreeMap<String, Vec<u8>>) {
    let mut sums = String::new();
    for (name, bytes) in expected
        .iter()
        .filter(|(name, _)| name.as_str() != "SHA256SUMS")
    {
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(bytes)));
        fs::write(root.join(name), bytes).unwrap();
    }
    fs::write(root.join("SHA256SUMS"), &sums).unwrap();
    expected.insert("SHA256SUMS".into(), sums.into_bytes());
}

#[derive(Clone)]
struct Event {
    method: String,
    target: String,
}

struct State {
    origin: String,
    prefix: String,
    release: Option<Value>,
    assets: BTreeMap<String, Value>,
    payloads: BTreeMap<String, Vec<u8>>,
    expected: BTreeMap<String, Vec<u8>>,
    downloads: BTreeMap<String, usize>,
    events: Vec<Event>,
    errors: Vec<String>,
    tag_commit: String,
    fail_upload: Option<String>,
    corrupt_upload: Option<String>,
    api_redirect: Option<String>,
    download_redirect: Option<String>,
    same_origin_redirect: bool,
    redirect_chain: usize,
    asset_lists: usize,
    tag_reads: usize,
    release_reads: usize,
    change_asset_on_relist: bool,
    change_tag_on_recheck: bool,
    change_release_on_recheck: bool,
    refuse_finalization: bool,
    create_published: bool,
    invalid_json: bool,
    wrong_status: bool,
}

impl State {
    fn seed_release(&mut self, draft: bool) {
        self.release = Some(
            json!({"id": 17, "tag_name": TAG, "target_commitish": COMMIT,
            "name": "Retain administrator title", "body": "Retain administrator notes",
            "prerelease": false, "draft": draft}),
        );
    }

    fn add_asset(&mut self, name: &str, payload: Vec<u8>) -> Value {
        let id = self.assets.len() + 1;
        let asset = json!({"id": id, "uuid": format!("fixture-uuid-{id}"), "name": name,
            "size": payload.len(), "type": "attachment", "download_count": 0,
            "browser_download_url": format!("{}/downloads/{name}", self.origin)});
        self.assets.insert(name.into(), asset.clone());
        self.payloads.insert(name.into(), payload);
        asset
    }

    fn complete(&mut self, draft: bool) {
        self.seed_release(draft);
        for (name, bytes) in self.expected.clone() {
            self.add_asset(&name, bytes);
        }
    }

    fn mutations(&self) -> Vec<String> {
        self.events
            .iter()
            .filter(|event| event.method != "GET")
            .map(|event| format!("{} {}", event.method, event.target))
            .collect()
    }

    fn route(&mut self, request: Request) -> Response {
        self.events.push(Event {
            method: request.method.clone(),
            target: request.target.clone(),
        });
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer local-test-secret")
        );
        let parsed = Url::parse(&format!("http://fixture{}", request.target)).unwrap();
        let path = parsed.path();
        let repo = format!("{}/api/v1/repos/owner/takeoff", self.prefix);
        if path.starts_with(&repo) {
            assert_eq!(
                request.headers.get("accept").map(String::as_str),
                Some("application/json")
            );
        } else {
            assert_eq!(
                request.headers.get("accept").map(String::as_str),
                Some("application/octet-stream")
            );
        }
        if self.invalid_json {
            return Response::bytes(
                200,
                b"not json local-test-secret private-capability".to_vec(),
            );
        }
        if self.wrong_status {
            return Response::bytes(202, b"local-test-secret private-capability".to_vec());
        }
        if request.method == "GET" && path == format!("{repo}/tags/{TAG}") {
            self.tag_reads += 1;
            if let Some(location) = &self.api_redirect {
                return Response::redirect(location);
            }
            let commit = if self.change_tag_on_recheck && self.tag_reads > 1 {
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            } else {
                &self.tag_commit
            };
            return Response::json(200, json!({"name": TAG, "commit": {"sha": commit}}));
        }
        if request.method == "GET" && path == format!("{repo}/releases/tags/{TAG}") {
            self.release_reads += 1;
            if self.change_release_on_recheck && self.release_reads > 1 {
                self.release.as_mut().unwrap()["draft"] = json!(false);
            }
            return match &self.release {
                Some(release) => Response::json(200, release.clone()),
                None => Response::bytes(404, b"missing".to_vec()),
            };
        }
        if request.method == "POST" && path == format!("{repo}/releases") {
            assert!(self.release.is_none());
            assert_eq!(
                request.headers.get("content-type").unwrap(),
                "application/json"
            );
            let mut payload: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                payload,
                json!({"tag_name": TAG, "target_commitish": COMMIT, "name": TAG, "draft": true, "prerelease": false})
            );
            payload["id"] = json!(17);
            if self.create_published {
                payload["draft"] = json!(false);
            }
            self.release = Some(payload.clone());
            return Response::json(201, payload);
        }
        if request.method == "GET" && path == format!("{repo}/releases/17/assets") {
            assert!(self.release.is_some());
            self.asset_lists += 1;
            if self.change_asset_on_relist && self.asset_lists > 1 {
                self.assets.get_mut(CLIENT).unwrap()["uuid"] = json!("changed-identity");
            }
            return Response::json(200, Value::Array(self.assets.values().cloned().collect()));
        }
        if request.method == "POST" && path == format!("{repo}/releases/17/assets") {
            assert_eq!(self.release.as_ref().unwrap()["draft"], true);
            let query: Vec<_> = parsed.query_pairs().collect();
            assert_eq!(query.len(), 1);
            assert_eq!(query[0].0, "name");
            let name = query[0].1.as_ref();
            assert!(!self.assets.contains_key(name));
            let content_type = request.headers.get("content-type").unwrap();
            let boundary = content_type
                .strip_prefix("multipart/form-data; boundary=")
                .unwrap();
            assert!(!boundary.is_empty());
            let start = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"attachment\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n");
            let end = format!("\r\n--{boundary}--\r\n");
            let mut payload = request
                .body
                .strip_prefix(start.as_bytes())
                .unwrap()
                .strip_suffix(end.as_bytes())
                .unwrap()
                .to_vec();
            // Independent expected bytes prove this is exactly one binary field.
            assert_eq!(Some(&payload), self.expected.get(name));
            if self.fail_upload.as_deref() == Some(name) {
                return Response::bytes(
                    500,
                    format!("{TOKEN} https://storage.invalid/?signature={CAPABILITY}").into_bytes(),
                );
            }
            if self.corrupt_upload.as_deref() == Some(name) {
                payload[0] ^= 1;
            }
            let mut asset = self.add_asset(name, payload);
            asset["browser_download_url"] = json!(format!(
                "{}/attachments/{}",
                self.origin,
                asset["uuid"].as_str().unwrap()
            ));
            return Response::json(201, asset);
        }
        if request.method == "GET"
            && (path.starts_with("/downloads/")
                || path.starts_with("/attachments/")
                || path.starts_with("/hop/"))
        {
            if let Some(location) = &self.download_redirect {
                return Response::redirect(location);
            }
            if self.redirect_chain > 0 && !path.starts_with("/hop/") {
                let name = if let Some(name) = path.strip_prefix("/downloads/") {
                    name.to_owned()
                } else {
                    self.assets
                        .iter()
                        .find(|(_, value)| {
                            value["uuid"].as_str() == path.strip_prefix("/attachments/")
                        })
                        .unwrap()
                        .0
                        .clone()
                };
                return Response::redirect(&format!("/hop/1/{name}"));
            }
            let name = if let Some(rest) = path.strip_prefix("/hop/") {
                let (hop, name) = rest.split_once('/').unwrap();
                let hop: usize = hop.parse().unwrap();
                if hop < self.redirect_chain {
                    return Response::redirect(&format!("/hop/{}/{name}", hop + 1));
                }
                name.to_owned()
            } else if let Some(name) = path.strip_prefix("/downloads/") {
                if self.same_origin_redirect {
                    return Response::redirect(&format!(
                        "/attachments/{}",
                        self.assets[name]["uuid"].as_str().unwrap()
                    ));
                }
                name.to_owned()
            } else {
                let uuid = path.strip_prefix("/attachments/").unwrap();
                self.assets
                    .iter()
                    .find(|(_, value)| value["uuid"] == uuid)
                    .unwrap()
                    .0
                    .clone()
            };
            *self.downloads.entry(name.clone()).or_default() += 1;
            return Response::bytes(200, self.payloads[&name].clone());
        }
        if request.method == "PATCH" && path == format!("{repo}/releases/17") {
            assert_eq!(self.release.as_ref().unwrap()["draft"], true);
            assert_eq!(
                request.headers.get("content-type").unwrap(),
                "application/json"
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&request.body).unwrap(),
                json!({"draft": false})
            );
            for (name, expected) in &self.expected {
                assert_eq!(self.payloads.get(name), Some(expected));
                assert!(self.downloads.get(name).copied().unwrap_or_default() > 0);
            }
            assert!(self.asset_lists >= 2 && self.tag_reads >= 2 && self.release_reads >= 2);
            if !self.refuse_finalization {
                self.release.as_mut().unwrap()["draft"] = json!(false);
            }
            return Response::json(200, self.release.clone().unwrap());
        }
        panic!("unexpected method/path");
    }
}

struct Request {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> io::Result<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut bytes = Vec::new();
    let split = loop {
        let mut buffer = [0; 8192];
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            return Err(io::Error::other("incomplete fixture request"));
        }
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let header = std::str::from_utf8(&bytes[..split]).unwrap();
    let mut lines = header.split("\r\n");
    let mut first = lines.next().unwrap().split_whitespace();
    let method = first.next().unwrap().to_owned();
    let target = first.next().unwrap().to_owned();
    let headers: BTreeMap<_, _> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    assert!(!headers.contains_key("transfer-encoding"));
    let length: usize = headers
        .get("content-length")
        .map(|length| length.parse().unwrap())
        .unwrap_or(0);
    while bytes.len() - split < length {
        let mut buffer = [0; 8192];
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            return Err(io::Error::other("incomplete fixture body"));
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    Ok(Request {
        method,
        target,
        headers,
        body: bytes[split..split + length].to_vec(),
    })
}

struct Response {
    status: u16,
    body: Vec<u8>,
    location: Option<String>,
}
impl Response {
    fn bytes(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            body,
            location: None,
        }
    }
    fn json(status: u16, value: Value) -> Self {
        Self::bytes(status, serde_json::to_vec(&value).unwrap())
    }
    fn redirect(location: &str) -> Self {
        Self {
            status: 302,
            body: Vec::new(),
            location: Some(location.into()),
        }
    }
    fn send(self, stream: &mut TcpStream) -> io::Result<()> {
        write!(
            stream,
            "HTTP/1.1 {} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.status,
            self.body.len()
        )?;
        if let Some(location) = self.location {
            write!(stream, "Location: {location}\r\n")?;
        }
        stream.write_all(b"\r\n")?;
        stream.write_all(&self.body)
    }
}

struct Fixture {
    directory: TempDir,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    api_url: String,
}

impl Fixture {
    fn new() -> Self {
        Self::with_prefix("")
    }
    fn with_prefix(prefix: &str) -> Self {
        let directory = TempDir::new().unwrap();
        let expected = write_packages(directory.path());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let api_url = format!("{origin}{prefix}/api/v1");
        let state = Arc::new(Mutex::new(State {
            origin,
            prefix: prefix.into(),
            release: None,
            assets: BTreeMap::new(),
            payloads: BTreeMap::new(),
            expected,
            downloads: BTreeMap::new(),
            events: Vec::new(),
            errors: Vec::new(),
            tag_commit: COMMIT.into(),
            fail_upload: None,
            corrupt_upload: None,
            api_redirect: None,
            download_redirect: None,
            same_origin_redirect: false,
            redirect_chain: 0,
            asset_lists: 0,
            tag_reads: 0,
            release_reads: 0,
            change_asset_on_relist: false,
            change_tag_on_recheck: false,
            change_release_on_recheck: false,
            refuse_finalization: false,
            create_published: false,
            invalid_json: false,
            wrong_status: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let server_state = Arc::clone(&state);
        let server_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_request(&mut stream).unwrap();
                        let mut state = server_state.lock().unwrap();
                        let response =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                state.route(request)
                            }))
                            .unwrap_or_else(|_| {
                                state.errors.push("fixture contract violation".into());
                                Response::bytes(500, b"fixture contract violation".to_vec())
                            });
                        response.send(&mut stream).unwrap();
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(error) => panic!("fixture listener failed: {error}"),
                }
            }
        });
        Self {
            directory,
            state,
            stop,
            thread: Some(thread),
            api_url,
        }
    }

    fn invoke(&self) -> Result<()> {
        self.invoke_args(&self.api_url, "owner/takeoff", TAG, COMMIT, TOKEN)
    }
    fn invoke_args(
        &self,
        url: &str,
        repository: &str,
        tag: &str,
        commit: &str,
        token: &str,
    ) -> Result<()> {
        let result = run_with_token(url, repository, tag, commit, self.directory.path(), token);
        let state = self.state.lock().unwrap();
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        if let Err(error) = &result {
            let diagnostic = error.to_string();
            for secret in [
                TOKEN,
                CAPABILITY,
                self.directory.path().to_str().unwrap(),
                &state.origin,
            ] {
                assert!(!diagnostic.contains(secret), "unredacted diagnostic");
            }
        }
        result
    }
    fn unchanged(&self) {
        assert!(self.state.lock().unwrap().mutations().is_empty());
    }
    fn no_network(&self) {
        assert!(self.state.lock().unwrap().events.is_empty());
    }
    fn draft(&self) {
        assert_eq!(
            self.state.lock().unwrap().release.as_ref().unwrap()["draft"],
            true
        );
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

#[test]
fn first_publication_checks_binary_multipart_downloads_and_finalization() {
    let fixture = Fixture::new();
    fixture.invoke().unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.release.as_ref().unwrap()["draft"], false);
    assert_eq!(state.payloads, state.expected);
    let mutations = state.mutations();
    assert_eq!(mutations.len(), state.expected.len() + 2);
    assert!(mutations[0].ends_with("/releases"));
    assert!(mutations.last().unwrap().starts_with("PATCH "));
}

#[test]
fn partial_failure_leaves_draft_and_identical_rerun_resumes_without_retry() {
    let fixture = Fixture::new();
    fixture.state.lock().unwrap().fail_upload = Some(DAEMON.into());
    let error = fixture.invoke().unwrap_err().to_string();
    assert!(error.contains("HTTP 500"));
    fixture.draft();
    {
        let mut state = fixture.state.lock().unwrap();
        assert_eq!(state.assets.keys().collect::<Vec<_>>(), vec![CLIENT]);
        assert_eq!(state.mutations().len(), 3); // create, successful upload, one failed upload
        state.fail_upload = None;
        state.events.clear();
    }
    fixture.invoke().unwrap();
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.release.as_ref().unwrap()["draft"], false);
    assert_eq!(state.payloads, state.expected);
    assert_eq!(state.mutations().len(), state.expected.len()); // one upload already done, then finalize
}

#[test]
fn complete_published_rerun_is_read_only_and_preserves_administrator_metadata() {
    let fixture = Fixture::new();
    let before;
    {
        let mut state = fixture.state.lock().unwrap();
        state.complete(false);
        state.add_asset("administrator.txt", b"unrelated".to_vec());
        before = state.release.clone();
    }
    fixture.invoke().unwrap();
    fixture.unchanged();
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.release, before);
    assert_eq!(state.payloads["administrator.txt"], b"unrelated");
    assert!(state.expected.keys().all(|name| state.downloads[name] == 1));
    assert!(!state.downloads.contains_key("administrator.txt"));
}

#[test]
fn existing_draft_preserves_title_notes_and_unrelated_assets() {
    let fixture = Fixture::new();
    let mut before;
    {
        let mut state = fixture.state.lock().unwrap();
        state.seed_release(true);
        state.add_asset("administrator.txt", b"keep this".to_vec());
        before = state.release.clone().unwrap();
    }
    fixture.invoke().unwrap();
    before["draft"] = json!(false);
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.release, Some(before));
    assert_eq!(state.payloads["administrator.txt"], b"keep this");
}

#[test]
fn equal_size_existing_conflict_prevents_all_missing_uploads() {
    let fixture = Fixture::new();
    {
        let mut state = fixture.state.lock().unwrap();
        state.seed_release(true);
        let mut payload = state.expected[DAEMON].clone();
        payload[0] ^= 1;
        state.add_asset(DAEMON, payload);
    }
    assert!(fixture
        .invoke()
        .unwrap_err()
        .to_string()
        .contains("conflicting release asset bytes"));
    fixture.unchanged();
    fixture.draft();
}

#[test]
fn corrupt_upload_is_not_finalized_or_rolled_back() {
    let fixture = Fixture::new();
    fixture.state.lock().unwrap().corrupt_upload = Some(CLIENT.into());
    assert!(fixture.invoke().is_err());
    fixture.draft();
    let state = fixture.state.lock().unwrap();
    assert_eq!(state.assets.len(), 1);
    assert_eq!(state.mutations().len(), 2);
}

#[test]
fn wrong_remote_tag_release_identity_or_incomplete_published_state_is_read_only() {
    for fault in [
        "tag",
        "commit",
        "release-tag",
        "id",
        "draft-type",
        "published-incomplete",
    ] {
        let fixture = Fixture::new();
        {
            let mut state = fixture.state.lock().unwrap();
            state.seed_release(fault != "published-incomplete");
            match fault {
                "tag" => state.tag_commit = "b".repeat(40),
                "commit" => {
                    state.release.as_mut().unwrap()["target_commitish"] = json!("b".repeat(40))
                }
                "release-tag" => state.release.as_mut().unwrap()["tag_name"] = json!("v9.9.9"),
                "id" => state.release.as_mut().unwrap()["id"] = json!(true),
                "draft-type" => state.release.as_mut().unwrap()["draft"] = json!(1),
                _ => (),
            }
        }
        assert!(fixture.invoke().is_err(), "{fault}");
        fixture.unchanged();
    }
}

#[test]
fn relisted_asset_tag_or_release_changes_prevent_finalization() {
    for fault in ["asset", "tag", "release"] {
        let fixture = Fixture::new();
        {
            let mut state = fixture.state.lock().unwrap();
            state.change_asset_on_relist = fault == "asset";
            state.change_tag_on_recheck = fault == "tag";
            state.change_release_on_recheck = fault == "release";
        }
        assert!(fixture.invoke().is_err(), "{fault}");
        assert!(!fixture
            .state
            .lock()
            .unwrap()
            .mutations()
            .iter()
            .any(|event| event.starts_with("PATCH ")));
    }
}

#[test]
fn draft_creation_and_finalization_responses_must_confirm_state() {
    for create in [true, false] {
        let fixture = Fixture::new();
        {
            let mut state = fixture.state.lock().unwrap();
            state.create_published = create;
            state.refuse_finalization = !create;
        }
        assert!(fixture.invoke().is_err());
        if create {
            assert_eq!(fixture.state.lock().unwrap().mutations().len(), 1);
        } else {
            fixture.draft();
        }
    }
}

#[test]
fn malformed_asset_metadata_and_duplicate_names_are_conflicts() {
    for (field, value) in [
        ("id", json!(true)),
        ("id", json!(0)),
        ("size", json!(1)),
        ("type", json!("external")),
        ("browser_download_url", json!(null)),
    ] {
        let fixture = Fixture::new();
        {
            let mut state = fixture.state.lock().unwrap();
            state.complete(true);
            state.assets.get_mut(CLIENT).unwrap()[field] = value;
        }
        assert!(fixture.invoke().is_err(), "{field}");
        fixture.unchanged();
    }
    assert!(asset_index(json!([{"name": "same"}, {"name": "same"}])).is_err());
    assert!(asset_index(json!({})).is_err());
    assert!(asset_index(json!([{"name": 1}])).is_err());
}

#[test]
fn local_identifiers_tokens_and_api_urls_are_validated_before_network() {
    let fixture = Fixture::new();
    for (repository, tag, commit, token) in [
        ("owner/takeoff", "v1\ninjection", COMMIT, TOKEN),
        ("owner/takeoff", TAG, "main", TOKEN),
        (
            "owner/takeoff",
            TAG,
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            TOKEN,
        ),
        ("owner/takeoff", TAG, COMMIT, ""),
        ("owner/takeoff", TAG, COMMIT, "bad token"),
        ("owner/takeoff", TAG, COMMIT, "secret\nvalue"),
        ("../takeoff", TAG, COMMIT, TOKEN),
        ("owner/takeoff/other", TAG, COMMIT, TOKEN),
        ("owner/%74akeoff", TAG, COMMIT, TOKEN),
    ] {
        assert!(fixture
            .invoke_args(&fixture.api_url, repository, tag, commit, token)
            .is_err());
    }
    for url in [
        "http://example.test/api/v1",
        "https://user:secret@example.test/api/v1",
        "https://@example.test/api/v1",
        "https://example.test/api/v1?secret=value",
        "https://example.test/api/v1#secret",
        "https://example.test/api/v2",
        "https://example.test/\napi/v1",
        "file:///api/v1",
    ] {
        assert!(fixture
            .invoke_args(url, "owner/takeoff", TAG, COMMIT, TOKEN)
            .is_err());
    }
    fixture.no_network();
}

#[test]
fn archive_layout_mode_type_payload_and_checksums_fail_before_network() {
    for entries in [
        vec![("../takeoff", b'0', 0o755, &b"x"[..])],
        vec![("./takeoff", b'0', 0o755, &b"x"[..])],
        vec![("takeoff", b'0', 0o644, &b"x"[..])],
        vec![("takeoff", b'2', 0o755, &b""[..])],
        vec![("takeoff", b'5', 0o755, &b""[..])],
        vec![("takeoff", b'0', 0o755, &b""[..])],
        vec![
            ("takeoff", b'0', 0o755, &b"x"[..]),
            ("extra", b'0', 0o755, &b"y"[..]),
        ],
    ] {
        let fixture = Fixture::new();
        let mut expected = fixture.state.lock().unwrap().expected.clone();
        expected.insert(CLIENT.into(), archive(&entries));
        write_checksums(fixture.directory.path(), &mut expected);
        assert!(fixture.invoke().is_err());
        fixture.no_network();
    }
    for fault in [
        "checksum",
        "duplicate-sum",
        "missing-sum",
        "uppercase-sum",
        "non-ascii",
        "truncated",
        "not-gzip",
        "extra-file",
        "missing-file",
        "wrong-version",
    ] {
        let fixture = Fixture::new();
        let root = fixture.directory.path();
        match fault {
            "checksum" => fs::write(root.join(CLIENT), b"not checksummed").unwrap(),
            "duplicate-sum" => {
                let mut sums = fs::read(root.join("SHA256SUMS")).unwrap();
                sums.extend_from_within(..);
                fs::write(root.join("SHA256SUMS"), sums).unwrap();
            }
            "missing-sum" => fs::write(root.join("SHA256SUMS"), b"").unwrap(),
            "uppercase-sum" => {
                let sums = fs::read_to_string(root.join("SHA256SUMS"))
                    .unwrap()
                    .to_uppercase();
                fs::write(root.join("SHA256SUMS"), sums).unwrap();
            }
            "non-ascii" => fs::write(root.join("SHA256SUMS"), b"\xff").unwrap(),
            "truncated" | "not-gzip" => {
                let mut expected = fixture.state.lock().unwrap().expected.clone();
                let data = expected.get_mut(CLIENT).unwrap();
                if fault == "truncated" {
                    data.truncate(data.len() / 2);
                } else {
                    *data = b"not gzip".to_vec();
                }
                write_checksums(root, &mut expected);
            }
            "extra-file" => fs::write(root.join("extra"), b"x").unwrap(),
            "missing-file" => fs::remove_file(root.join(CLIENT)).unwrap(),
            _ => (),
        }
        let tag = if fault == "wrong-version" {
            "v2.0.0"
        } else {
            TAG
        };
        assert!(
            fixture
                .invoke_args(&fixture.api_url, "owner/takeoff", tag, COMMIT, TOKEN)
                .is_err(),
            "{fault}"
        );
        fixture.no_network();
    }
}

#[test]
fn windows_zip_rejects_wrong_entry_symlink_and_empty_payload() {
    for bytes in [
        zip_archive("../takeoff.exe", b"x", false),
        zip_archive("takeoff.exe", b"x", true),
        zip_archive("takeoff.exe", b"", false),
    ] {
        let fixture = Fixture::new();
        let mut expected = fixture.state.lock().unwrap().expected.clone();
        expected.insert("takeoff-v1.2.3-windows-arm64.zip".into(), bytes);
        write_checksums(fixture.directory.path(), &mut expected);
        assert!(fixture.invoke().is_err());
        fixture.no_network();
    }
}

#[test]
fn no_follow_and_nonblocking_regular_file_validation() {
    for kind in ["symlink", "fifo", "directory", "socket"] {
        let fixture = Fixture::new();
        let path = fixture.directory.path().join(CLIENT);
        fs::remove_file(&path).unwrap();
        let mut socket = None;
        match kind {
            "symlink" => symlink("SHA256SUMS", &path).unwrap(),
            "fifo" => {
                use std::os::unix::ffi::OsStrExt;
                let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
                // SAFETY: path is a valid NUL-terminated local test path.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }
            "directory" => fs::create_dir(&path).unwrap(),
            "socket" => socket = Some(std::os::unix::net::UnixListener::bind(&path).unwrap()),
            _ => unreachable!(),
        }
        let start = std::time::Instant::now();
        assert!(fixture.invoke().is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        fixture.no_network();
        drop(socket);
    }
    let fixture = Fixture::new();
    let temporary = TempDir::new().unwrap();
    let link = temporary.path().join("assets");
    symlink(fixture.directory.path(), &link).unwrap();
    assert!(run_with_token(&fixture.api_url, "owner/takeoff", TAG, COMMIT, &link, TOKEN).is_err());
    fixture.no_network();
}

#[test]
fn api_and_direct_or_redirected_cross_origin_downloads_never_forward_credentials() {
    for kind in [
        "api-cross",
        "api-same",
        "direct",
        "download-redirect",
        "scheme",
        "userinfo",
    ] {
        let fixture = Fixture::new();
        let other = Fixture::new();
        {
            let mut state = fixture.state.lock().unwrap();
            let foreign = format!(
                "{}/stolen?signature={CAPABILITY}",
                other.state.lock().unwrap().origin
            );
            match kind {
                "api-cross" => state.api_redirect = Some(foreign),
                "api-same" => {
                    state.api_redirect =
                        Some(format!("{}/stolen?signature={CAPABILITY}", state.origin))
                }
                "download-redirect" => state.download_redirect = Some(foreign),
                _ => {
                    state.complete(true);
                    let url = match kind {
                        "scheme" => format!(
                            "https://{}/stolen",
                            state.origin.strip_prefix("http://").unwrap()
                        ),
                        "userinfo" => format!(
                            "http://{TOKEN}@{}/stolen",
                            state.origin.strip_prefix("http://").unwrap()
                        ),
                        _ => foreign,
                    };
                    state.assets.get_mut(CLIENT).unwrap()["browser_download_url"] = json!(url);
                }
            }
        }
        assert!(fixture.invoke().is_err(), "{kind}");
        other.no_network();
        let state = fixture.state.lock().unwrap();
        assert!(!state
            .events
            .iter()
            .any(|event| event.target.starts_with("/stolen")));
        assert!(!state
            .mutations()
            .iter()
            .any(|event| event.starts_with("PATCH ")));
    }
}

#[test]
fn same_origin_relative_download_redirects_and_five_hops_work_but_six_fail() {
    for count in [0, 5, 6] {
        let fixture = Fixture::new();
        {
            let mut state = fixture.state.lock().unwrap();
            state.complete(true);
            state.same_origin_redirect = count == 0;
            state.redirect_chain = count;
        }
        if count <= 5 {
            fixture.invoke().unwrap();
        } else {
            assert!(fixture
                .invoke()
                .unwrap_err()
                .to_string()
                .contains("too many asset download redirects"));
            fixture.unchanged();
            fixture.draft();
        }
    }
}

#[test]
fn instance_prefix_and_trailing_api_slash_are_supported() {
    let fixture = Fixture::with_prefix("/forgejo");
    fixture
        .invoke_args(
            &format!("{}/", fixture.api_url),
            "owner/takeoff",
            TAG,
            COMMIT,
            TOKEN,
        )
        .unwrap();
    assert_eq!(
        fixture.state.lock().unwrap().release.as_ref().unwrap()["draft"],
        false
    );
}

#[test]
fn response_status_json_and_transport_diagnostics_are_redacted() {
    for fault in ["invalid-json", "unexpected-status"] {
        let fixture = Fixture::new();
        {
            let mut state = fixture.state.lock().unwrap();
            state.invalid_json = fault == "invalid-json";
            state.wrong_status = fault == "unexpected-status";
        }
        assert!(fixture.invoke().is_err());
        fixture.unchanged();
    }
    let fixture = Fixture::new();
    // A reserved then closed loopback port guarantees no remote request.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let error = fixture
        .invoke_args(
            &format!("http://{address}/api/v1"),
            "owner/takeoff",
            TAG,
            COMMIT,
            TOKEN,
        )
        .unwrap_err()
        .to_string();
    assert_eq!(error, "Forgejo transport failed; details suppressed");
    assert!(!error.contains(&address.to_string()));
    let missing = fixture
        .directory
        .path()
        .join("secret-path-private-capability");
    let error = run_with_token(
        &fixture.api_url,
        "owner/takeoff",
        TAG,
        COMMIT,
        &missing,
        TOKEN,
    )
    .unwrap_err()
    .to_string();
    assert_eq!(error, "cannot read the assets directory");
    fixture.no_network();
}
