pub mod operations;
mod production;
mod workers;
use deploy_core::*;
use reqwest::{
    blocking::{Body, Client, Response},
    redirect::Policy,
    StatusCode,
};
use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Take},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use walkdir::WalkDir;
use workers::multipart_parts;
#[derive(Debug)]
pub struct PushError {
    path: PathBuf,
    source: Box<dyn Error + Send + Sync>,
}
impl PushError {
    fn new(path: impl AsRef<Path>, source: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self {
            path: path.as_ref().to_owned(),
            source: source.into(),
        }
    }
}
impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.path, self.source)
    }
}
impl Error for PushError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}
#[derive(Debug)]
pub struct PushSummary {
    pub site_files: usize,
    pub site_blobs_uploaded: usize,
    pub cdn_assets: usize,
    pub multipart_parts: usize,
    pub published: bool,
}
#[derive(Debug)]
pub struct PushOptions {
    pub site: String,
    pub target: String,
    pub cdn_prefixes: Vec<String>,
    pub concurrency: usize,
}
fn role(path: &str, prefixes: &[String]) -> AssetRole {
    if prefixes.iter().any(|p| path.starts_with(p)) {
        AssetRole::CdnAsset
    } else {
        AssetRole::SiteFile
    }
}
fn scan(
    directory: &Path,
    options: &PushOptions,
) -> Result<(PlanRequest, BTreeMap<String, Vec<String>>), PushError> {
    for prefix in &options.cdn_prefixes {
        let path = prefix.strip_suffix('/').unwrap_or(prefix);
        validate_relative_path(path)
            .map_err(|_| PushError::new(directory, "invalid literal CDN prefix"))?;
    }
    if options.concurrency == 0 {
        return Err(PushError::new(directory, "concurrency must be positive"));
    }
    if !std::fs::symlink_metadata(directory)
        .map_err(|e| PushError::new(directory, e))?
        .is_dir()
    {
        return Err(PushError::new(
            directory,
            "source must be a directory, not a symlink",
        ));
    }
    let mut files = vec![];
    let mut checksums = BTreeMap::new();
    for entry in WalkDir::new(directory).follow_links(false) {
        let entry = entry.map_err(|e| PushError::new(directory, e))?;
        let relative = entry
            .path()
            .strip_prefix(directory)
            .map_err(|e| PushError::new(entry.path(), e))?;
        if entry.file_type().is_dir() {
            continue;
        }
        if !entry.file_type().is_file() {
            return Err(PushError::new(
                relative,
                "symlinks and special files are not supported",
            ));
        }
        let path = wire_path(relative)?;
        let role = role(&path, &options.cdn_prefixes);
        let source = open_source(entry.path()).map_err(|e| PushError::new(relative, e))?;
        if role == AssetRole::SiteFile
            && source
                .metadata()
                .map_err(|e| PushError::new(relative, e))?
                .len()
                > MAX_SITE_FILE_BYTES
        {
            return Err(PushError::new(relative, "file exceeds 16 MiB and is outside every --cdn-prefix; add a matching --cdn-prefix to upload it as a CDN asset"));
        }
        let (size, sha256, parts) = production::hash_source(source, role == AssetRole::CdnAsset)
            .map_err(|e| PushError::new(relative, e))?;
        if !parts.is_empty() {
            checksums.insert(path.clone(), parts);
        }
        files.push(FileEntry {
            role,
            path,
            size,
            sha256,
        });
    }
    let mut request = PlanRequest {
        site: options.site.clone(),
        target: options.target.clone(),
        files,
    };
    request.files = canonical_inventory(&request).map_err(|e| PushError::new(directory, e))?;
    Ok((request, checksums))
}
fn open_source(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("source is not regular"));
    }
    Ok(file)
}
fn wire_path(path: &Path) -> Result<String, PushError> {
    let mut out = String::new();
    for component in path.components() {
        let Component::Normal(c) = component else {
            return Err(PushError::new(path, "non-normal component"));
        };
        let c = c
            .to_str()
            .ok_or_else(|| PushError::new(path, "source path is not UTF-8"))?;
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(c);
    }
    validate_relative_path(&out).map_err(|e| PushError::new(path, e))?;
    Ok(out)
}
struct SliceReader {
    reader: Take<File>,
    count: Arc<AtomicU64>,
}
impl SliceReader {
    fn new(path: &Path, offset: u64, length: u64) -> io::Result<(Self, Arc<AtomicU64>)> {
        let mut file = open_source(path)?;
        file.seek(SeekFrom::Start(offset))?;
        let count = Arc::new(AtomicU64::new(0));
        Ok((
            Self {
                reader: file.take(length),
                count: count.clone(),
            },
            count,
        ))
    }
}
impl Read for SliceReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        // Preserve local read failures as terminal, even if a filesystem reports
        // a socket-like error kind. Only upload transport resets are replayable.
        let n = self.reader.read(bytes).map_err(io::Error::other)?;
        if n == 0 && self.reader.limit() > 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source slice shortened",
            ));
        }
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}
fn checked(response: Response, status: StatusCode, path: &Path) -> Result<Response, PushError> {
    if response.status() != status {
        return Err(PushError::new(
            path,
            workers::HttpFailure(response.status()),
        ));
    }
    Ok(response)
}
#[derive(Clone, Copy)]
struct SourceSlice<'a> {
    offset: u64,
    length: u64,
    source_size: u64,
    sha256: &'a str,
}
fn put(
    client: &Client,
    url: &str,
    path: &Path,
    slice: SourceSlice<'_>,
    status: StatusCode,
    headers: &BTreeMap<String, String>,
    token: Option<&str>,
) -> Result<Response, PushError> {
    workers::retry(|attempt| {
        put_once(
            client,
            url,
            path,
            slice,
            status,
            headers,
            token,
            attempt > 0,
        )
    })
}

#[expect(clippy::too_many_arguments)]
fn put_once(
    client: &Client,
    url: &str,
    path: &Path,
    slice: SourceSlice<'_>,
    status: StatusCode,
    headers: &BTreeMap<String, String>,
    token: Option<&str>,
    recheck: bool,
) -> Result<Response, PushError> {
    let SourceSlice {
        offset,
        length,
        source_size,
        sha256,
    } = slice;
    let (mut reader, count) =
        SliceReader::new(path, offset, length).map_err(|e| PushError::new(path, e))?;
    if reader
        .reader
        .get_ref()
        .metadata()
        .map_err(|e| PushError::new(path, e))?
        .len()
        != source_size
    {
        return Err(PushError::new(path, "source size changed after scanning"));
    }
    if recheck {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buffer)
                .map_err(|e| PushError::new(path, e))?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
        }
        if format!("{:x}", digest.finalize()) != sha256 {
            return Err(PushError::new(path, "source bytes changed after scanning"));
        }
        reader
            .reader
            .get_mut()
            .seek(SeekFrom::Start(offset))
            .map_err(|e| PushError::new(path, e))?;
        reader.reader.set_limit(length);
        count.store(0, Ordering::Relaxed);
    }
    let mut upload = client.put(url);
    if !headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("content-type"))
    {
        upload = upload.header("content-type", "application/octet-stream");
    }
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("cookie") {
            return Err(PushError::new(
                path,
                "credential header in storage upload plan",
            ));
        }
        upload = upload.header(name.as_str(), value.as_str());
    }
    if let Some(token) = token {
        upload = upload.bearer_auth(token);
    }
    let response = upload
        .body(Body::sized(reader, length))
        .send()
        .map_err(|e| PushError::new(path, e.without_url()))?;
    let response = checked(response, status, path)?;
    if count.load(Ordering::Relaxed) != length {
        return Err(PushError::new(path, "short source slice"));
    }
    Ok(response)
}
fn validate_manifest(actual: &ReleaseManifest, expected: &ReleaseManifest) -> bool {
    let mut actual = actual.clone();
    actual.files.sort_by(|a, b| a.path.cmp(&b.path));
    actual.assets.sort();
    actual == *expected
}
fn missing_sources<'a>(
    request: &'a PlanRequest,
    plan: &PlanResponse,
) -> Result<Vec<&'a FileEntry>, &'static str> {
    let mut seen = std::collections::BTreeSet::new();
    plan.missing_blobs
        .iter()
        .map(|blob| {
            if !seen.insert(&blob.sha256) {
                return Err("duplicate missing blob");
            }
            request
                .files
                .iter()
                .find(|f| {
                    f.role == AssetRole::SiteFile && f.sha256 == blob.sha256 && f.size == blob.size
                })
                .ok_or("foreign or inconsistent missing blob")
        })
        .collect()
}
/// Compare the source with Dash's selected release without creating upload authority.
#[derive(Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct DryRunSummary {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    pub missing_bytes: u64,
}
pub fn dry_run_directory(
    directory: impl AsRef<Path>,
    base_url: &str,
    options: &PushOptions,
) -> Result<DryRunSummary, PushError> {
    let token = std::env::var("DASH_API_TOKEN").ok();
    dry_run_with_token(directory.as_ref(), base_url, options, token.as_deref())
}
fn dry_run_with_token(
    directory: &Path,
    base_url: &str,
    options: &PushOptions,
    token: Option<&str>,
) -> Result<DryRunSummary, PushError> {
    let (request, checksums) = scan(directory, options)?;
    let endpoint = production::Endpoint::new(base_url, &request.site, token)
        .map_err(|e| PushError::new(directory, e))?;
    if !endpoint.production() {
        return Err(PushError::new(
            directory,
            "--dry-run requires a Dash endpoint, not /v0",
        ));
    }
    let client = Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|e| PushError::new(directory, e))?;
    let upload_id = uuid::Uuid::new_v4().to_string();
    let response = checked(
        endpoint
            .post(&client, &endpoint.inspect_url())
            .json(&production::deployment_request(
                &upload_id, &request, &checksums,
            ))
            .send()
            .map_err(|e| PushError::new(directory, e))?,
        StatusCode::OK,
        directory,
    )?;
    response.json().map_err(|e| PushError::new(directory, e))
}
/// Scan and hash the source, transfer planned content, then validate the committed
/// Dash release or explicitly selected local service's staged manifest.
pub fn push_directory(
    directory: impl AsRef<Path>,
    base_url: &str,
    options: &PushOptions,
) -> Result<PushSummary, PushError> {
    let token = std::env::var("DASH_API_TOKEN").ok();
    push_with_token(directory.as_ref(), base_url, options, token.as_deref())
}
fn push_with_token(
    directory: &Path,
    base_url: &str,
    options: &PushOptions,
    token: Option<&str>,
) -> Result<PushSummary, PushError> {
    let (request, checksums) = scan(directory, options)?;
    let client = Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|e| PushError::new(directory, e))?;
    let endpoint = production::Endpoint::new(base_url, &request.site, token)
        .map_err(|e| PushError::new(directory, e))?;
    let upload_id = uuid::Uuid::new_v4().to_string();
    let planning = endpoint.post(&client, &endpoint.plan_url());
    let planning = if endpoint.production() {
        planning.json(&production::deployment_request(
            &upload_id, &request, &checksums,
        ))
    } else {
        planning.json(&request)
    };
    let response = planning.send().map_err(|e| PushError::new(directory, e))?;
    let status = response.status();
    if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
        return Err(PushError::new(directory, workers::HttpFailure(status)));
    }
    let plan: PlanResponse = response.json().map_err(|e| PushError::new(directory, e))?;
    if endpoint.production() {
        eprintln!(
            "deployment identifier: {}; inspect: deploy-client status --deployment {} {}",
            plan.plan_id,
            plan.plan_id,
            endpoint.command_options()
        );
    }
    production::validate_plan(&request, &checksums, &plan, endpoint.production())
        .map_err(|e| PushError::new(directory, e))?;
    // Resolve every CDN source, including objects omitted from upload work.
    let expected_paths: std::collections::BTreeSet<_> = request
        .files
        .iter()
        .filter(|f| f.role == AssetRole::CdnAsset)
        .map(|f| f.path.as_str())
        .collect();
    if plan.assets.len() != expected_paths.len()
        || plan
            .assets
            .iter()
            .map(|a| a.path.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            != expected_paths
        || plan.assets.iter().any(|a| {
            !request
                .files
                .iter()
                .any(|f| f.path == a.path && f.size == a.size && f.sha256 == a.sha256)
        })
    {
        return Err(PushError::new(
            directory,
            "incomplete or inconsistent asset resolution",
        ));
    }
    let sources = missing_sources(&request, &plan).map_err(|e| PushError::new(directory, e))?;
    for entry in sources {
        put(
            &client,
            &endpoint.blob_url(&plan.plan_id, &entry.sha256),
            &directory.join(&entry.path),
            SourceSlice {
                offset: 0,
                length: entry.size,
                source_size: entry.size,
                sha256: &entry.sha256,
            },
            StatusCode::NO_CONTENT,
            &BTreeMap::new(),
            endpoint.token(),
        )?;
    }
    let mut chunks = 0;
    for upload in &plan.cdn_uploads {
        match upload {
            CdnUploadPlan::SinglePut {
                path,
                put_url,
                size,
                headers,
                sha256,
                ..
            } => {
                put(
                    &client,
                    put_url,
                    &directory.join(path),
                    SourceSlice {
                        offset: 0,
                        length: *size,
                        source_size: *size,
                        sha256,
                    },
                    StatusCode::OK,
                    headers,
                    None,
                )?;
            }
            CdnUploadPlan::Multipart {
                path,
                key,
                upload_id,
                parts,
                ..
            } => {
                let entry = request
                    .files
                    .iter()
                    .find(|f| f.path == *path)
                    .ok_or_else(|| PushError::new(path, "unplanned source"))?;
                let mut completed = multipart_parts(
                    &client,
                    &directory.join(path),
                    parts,
                    options.concurrency,
                    &checksums[path],
                )?;
                completed.sort_by_key(|p| p.part_number);
                chunks += completed.len();
                let body = CompleteMultipartRequest {
                    plan_id: plan.plan_id.clone(),
                    upload_id: upload_id.clone(),
                    key: key.clone(),
                    sha256: entry.sha256.clone(),
                    parts: completed,
                };
                checked(
                    endpoint
                        .post(&client, &endpoint.complete_url(&plan.plan_id))
                        .json(&body)
                        .send()
                        .map_err(|e| PushError::new(path, e))?,
                    StatusCode::OK,
                    Path::new(path),
                )?;
            }
        }
    }
    let committed_value = if endpoint.production() {
        Some(operations::commit(&client, &endpoint, &plan.plan_id)?)
    } else {
        None
    };
    let (actual, manifest_id) = if endpoint.production() {
        let committed: production::CommitResponse =
            serde_json::from_value(committed_value.expect("Dash commit result"))
                .map_err(|e| PushError::new(directory, e))?;
        production::validate_commit(&committed).map_err(|e| PushError::new(directory, e))?;
        (committed.manifest, upload_id.as_str())
    } else {
        (
            checked(
                endpoint
                    .post(&client, &endpoint.commit_url(&plan.plan_id))
                    .send()
                    .map_err(|e| PushError::new(directory, e))?,
                StatusCode::OK,
                directory,
            )?
            .json()
            .map_err(|e| PushError::new(directory, e))?,
            plan.plan_id.as_str(),
        )
    };
    if !validate_manifest(&actual, &manifest_for(manifest_id, &request, &plan.assets)) {
        return Err(PushError::new(
            directory,
            "finalized manifest differs from planned inventory",
        ));
    }
    Ok(PushSummary {
        site_files: request
            .files
            .iter()
            .filter(|f| f.role == AssetRole::SiteFile)
            .count(),
        site_blobs_uploaded: plan.missing_blobs.len(),
        cdn_assets: plan.assets.len(),
        multipart_parts: chunks,
        published: endpoint.production(),
    })
}
#[cfg(test)]
mod production_tests;
#[cfg(test)]
mod transfer_tests;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scan_requires_explicit_cdn_prefix_for_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("asset");
        let source = File::create(&path).unwrap();
        let mut options = PushOptions {
            site: "local".into(),
            target: "live".into(),
            cdn_prefixes: vec![],
            concurrency: 4,
        };
        for size in [0, MAX_SITE_FILE_BYTES] {
            source.set_len(size).unwrap();
            let request = scan(dir.path(), &options).unwrap();
            assert_eq!(request.0.files[0].size, size);
            assert_eq!(request.0.files[0].role, AssetRole::SiteFile);
        }
        source.set_len(MAX_SITE_FILE_BYTES + 1).unwrap();
        for prefixes in [vec![], vec!["other/".into()], vec!["Asset".into()]] {
            options.cdn_prefixes = prefixes;
            let error = scan(dir.path(), &options).unwrap_err();
            assert_eq!(error.path, PathBuf::from("asset"));
            assert!(error.to_string().contains("exceeds 16 MiB"));
            assert!(error.to_string().contains("--cdn-prefix"));
        }
        options.cdn_prefixes = vec!["asset".into()];
        for size in [0, MAX_SITE_FILE_BYTES, MAX_SITE_FILE_BYTES + 1] {
            source.set_len(size).unwrap();
            let request = scan(dir.path(), &options).unwrap();
            assert_eq!(request.0.files[0].size, size);
            assert_eq!(request.0.files[0].role, AssetRole::CdnAsset);
        }
        assert_eq!(
            role("assets/rev/logo", &["assets/rev/".into()]),
            AssetRole::CdnAsset
        );
        assert_eq!(
            role("assets/revision/logo", &["assets/rev/".into()]),
            AssetRole::SiteFile
        );
    }
    #[test]
    fn exact_slices_and_short_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"0123456789").unwrap();
        let (mut r, c) = SliceReader::new(&path, 3, 4).unwrap();
        let mut bytes = vec![];
        r.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"3456");
        assert_eq!(c.load(Ordering::Relaxed), 4);
        let (mut r, _) = SliceReader::new(&path, 8, 4).unwrap();
        assert_eq!(
            r.read_to_end(&mut vec![]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
    #[test]
    fn preflight_rejects_unsafe_sources() {
        let dir = tempfile::tempdir().unwrap();
        let o = PushOptions {
            site: "test".into(),
            target: "live".into(),
            cdn_prefixes: vec![],
            concurrency: 1,
        };
        std::os::unix::fs::symlink("missing", dir.path().join("link")).unwrap();
        assert!(scan(dir.path(), &o).is_err());
        std::fs::remove_file(dir.path().join("link")).unwrap();
        let fifo =
            std::ffi::CString::new(dir.path().join("fifo").as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(scan(dir.path(), &o).is_err());
        std::fs::remove_file(dir.path().join("fifo")).unwrap();
        std::fs::create_dir(dir.path().join("release.json")).unwrap();
        std::fs::write(dir.path().join("release.json/child"), b"user content").unwrap();
        assert_eq!(
            scan(dir.path(), &o).unwrap().0.files[0].path,
            "release.json/child"
        );
    }
    #[test]
    fn manifest_comparison() {
        let m = ReleaseManifest {
            version: 1,
            site: "s".into(),
            target: "live".into(),
            upload_id: "id".into(),
            files: vec![
                ManifestFile {
                    path: "a".into(),
                    size: 1,
                    sha256: "a".repeat(64),
                },
                ManifestFile {
                    path: "b".into(),
                    size: 2,
                    sha256: "b".repeat(64),
                },
            ],
            assets: vec!["http://127.0.0.1/a".into(), "http://127.0.0.1/b".into()],
        };
        let mut reordered = m.clone();
        reordered.files.reverse();
        reordered.assets.reverse();
        assert!(validate_manifest(&reordered, &m));
        let mut bad = m.clone();
        bad.upload_id = "other".into();
        assert!(!validate_manifest(&bad, &m));
        bad = m.clone();
        bad.files.remove(0);
        assert!(!validate_manifest(&bad, &m));
        bad = m.clone();
        bad.files[0].sha256 = "c".repeat(64);
        assert!(!validate_manifest(&bad, &m));
        bad = m.clone();
        bad.assets.pop();
        assert!(!validate_manifest(&bad, &m));
        bad = m.clone();
        bad.assets.push("extra".into());
        assert!(!validate_manifest(&bad, &m));
    }
}
