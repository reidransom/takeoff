use crate::{package_binaries::validate_version, release_targets::PACKAGES, Result};
use flate2::read::GzDecoder;
use reqwest::{blocking::Client, header, redirect::Policy, Method, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{self, Read},
    net::IpAddr,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};
use uuid::Uuid;

// Keep archive order stable so an interrupted publication resumes predictably.
type Assets = Vec<(String, Vec<u8>)>;

fn require(ok: bool, message: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn regular_bytes(path: &Path) -> Result<Vec<u8>> {
    let read = || -> io::Result<Vec<u8>> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read().map_err(|_| "cannot read a regular package file".into())
}

fn validate_archive(bytes: &[u8], binary: &str) -> Result<()> {
    let check = || -> Result<()> {
        let mut archive = tar::Archive::new(GzDecoder::new(bytes));
        {
            let mut entries = archive.entries()?;
            {
                let mut entry = entries.next().ok_or("empty archive")??;
                let kind = entry.header().entry_type();
                require(
                    entry.path_bytes().as_ref() == binary.as_bytes()
                        && (kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse())
                        && entry.header().mode()? == 0o755
                        && entry.size() > 0,
                    "archive must contain only its root executable, mode 0755",
                )?;
                let size = entry.size();
                require(
                    io::copy(&mut entry, &mut io::sink())? == size,
                    "truncated package executable",
                )?;
            }
            require(
                entries.next().is_none(),
                "archive must contain only its root executable, mode 0755",
            )?;
        }
        // Consume the gzip trailer too, detecting truncated/corrupt compressed input.
        io::copy(&mut archive.into_inner(), &mut io::sink())?;
        Ok(())
    };
    check().map_err(|_| "invalid package archive".into())
}

fn validate_zip(bytes: &[u8], binary: &str) -> Result<()> {
    let check = || -> Result<()> {
        let mut archive = zip::ZipArchive::new(io::Cursor::new(bytes))?;
        require(
            archive.len() == 1,
            "ZIP must contain only its root executable",
        )?;
        let mut entry = archive.by_index(0)?;
        let size = entry.size();
        require(
            entry.name_raw() == binary.as_bytes()
                && entry.is_file()
                && !entry.is_symlink()
                && size > 0,
            "ZIP must contain only its root executable",
        )?;
        require(
            io::copy(&mut entry, &mut io::sink())? == size,
            "truncated package executable",
        )
    };
    check().map_err(|_| "invalid package archive".into())
}

fn load_assets(directory: &Path, tag: &str) -> Result<Assets> {
    let snapshot = || -> Result<Assets> {
        require(
            fs::symlink_metadata(directory)?.is_dir(),
            "assets directory must be a real directory",
        )?;
        let mut names: Vec<_> = PACKAGES
            .iter()
            .map(|package| package.filename(tag))
            .collect();
        names.push("SHA256SUMS".into());
        let actual = fs::read_dir(directory)?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<io::Result<BTreeSet<_>>>()?;
        require(
            actual == names.iter().map(std::ffi::OsString::from).collect(),
            "assets directory must contain exactly the versioned release archives and SHA256SUMS",
        )?;
        let assets = names
            .iter()
            .map(|name| Ok((name.clone(), regular_bytes(&directory.join(name))?)))
            .collect::<Result<Assets>>()?;
        let sums = &assets.last().unwrap().1;
        require(sums.is_ascii(), "SHA256SUMS must be ASCII")?;
        let mut checksums = BTreeMap::new();
        for line in std::str::from_utf8(sums)
            .map_err(|_| "SHA256SUMS must be ASCII")?
            .lines()
        {
            let (digest, name) = line.split_once("  ").ok_or("invalid SHA256SUMS entry")?;
            require(
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
                "invalid SHA256SUMS entry",
            )?;
            require(
                names[..PACKAGES.len()]
                    .iter()
                    .any(|expected| expected == name)
                    && !checksums.contains_key(name),
                "unexpected or duplicate checksum filename",
            )?;
            checksums.insert(name, digest);
        }
        require(
            checksums.len() == PACKAGES.len(),
            "SHA256SUMS must cover every release archive exactly",
        )?;
        for ((name, bytes), package) in assets.iter().zip(PACKAGES) {
            require(
                format!("{:x}", Sha256::digest(bytes)) == checksums[name.as_str()],
                "package SHA256 does not match SHA256SUMS",
            )?;
            // Publication validates layout and bytes, not executable headers.
            if package.is_windows() {
                validate_zip(bytes, package.entry())?;
            } else {
                validate_archive(bytes, package.entry())?;
            }
        }
        Ok(assets)
    };
    snapshot().map_err(|error| {
        if error.downcast_ref::<io::Error>().is_some() {
            "cannot read the assets directory".into()
        } else {
            error
        }
    })
}

fn safe_url(raw: &str) -> Result<Url> {
    require(
        raw.bytes().all(|c| (33..=126).contains(&c)),
        "unsafe API or download URL",
    )?;
    let url = Url::parse(raw).map_err(|_| "invalid API or download URL")?;
    // Checking the authority also rejects an explicitly empty username (`https://@host`).
    let authority = raw
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .unwrap_or("");
    require(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && !authority.contains('@')
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "unsafe API or download URL",
    )?;
    Ok(url)
}

struct Forgejo {
    base: Url,
    token: String,
    client: Client,
}

impl Forgejo {
    fn new(api_url: &str, repository: &str, token: &str) -> Result<Self> {
        let raw = api_url.trim_end_matches('/');
        let url = safe_url(raw)?;
        require(
            url.query().is_none() && url.path().ends_with("/api/v1"),
            "API URL must end in /api/v1 without query, fragment, or credentials",
        )?;
        if url.scheme() == "http" {
            let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
            require(
                host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()),
                "HTTP is allowed only for loopback API tests",
            )?;
        }
        let components: Vec<_> = repository.split('/').collect();
        require(
            components.len() == 2
                && components.iter().all(|component| {
                    !component.is_empty()
                        && !matches!(*component, "." | "..")
                        && component
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
                }),
            "repository must be owner/repo",
        )?;
        require(
            !token.is_empty() && token.bytes().all(|c| (33..=126).contains(&c)),
            "FORGEJO_TOKEN must contain a nonempty token",
        )?;
        let base =
            Url::parse(&format!("{raw}/repos/{repository}")).map_err(|_| "invalid API URL")?;
        let builder = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(60));
        // Loopback HTTP fixtures must stay local even on runners with proxy variables.
        let builder = if url.scheme() == "http" {
            builder.no_proxy()
        } else {
            builder
        };
        let client = builder
            .build()
            .map_err(|_| "Forgejo transport failed; details suppressed")?;
        Ok(Self {
            base,
            token: token.into(),
            client,
        })
    }

    fn request(
        &self,
        method: Method,
        mut url: Url,
        mut data: Option<Vec<u8>>,
        content_type: Option<&str>,
        missing_ok: bool,
        download: bool,
    ) -> Result<Option<Vec<u8>>> {
        for hop in 0..=5 {
            safe_url(url.as_str())?;
            require(
                url.origin() == self.base.origin(),
                "cross-origin API/download URL refused",
            )?;
            let mut request = self
                .client
                .request(method.clone(), url.clone())
                .bearer_auth(&self.token)
                .header(
                    header::ACCEPT,
                    if download {
                        "application/octet-stream"
                    } else {
                        "application/json"
                    },
                );
            if let Some(content_type) = content_type {
                request = request.header(header::CONTENT_TYPE, content_type);
            }
            // Only GET downloads can redirect; the mutation body is consumed once.
            if let Some(body) = data.take() {
                request = request.body(body);
            }
            let response = request
                .send()
                .map_err(|_| "Forgejo transport failed; details suppressed")?;
            let status = response.status().as_u16();
            if status == 404 && missing_ok {
                return Ok(None);
            }
            if download && matches!(status, 301 | 302 | 303 | 307 | 308) {
                if let Some(location) = response.headers().get(header::LOCATION) {
                    require(hop < 5, "too many asset download redirects")?;
                    let location = location
                        .to_str()
                        .map_err(|_| "unsafe API or download URL")?;
                    require(
                        location.bytes().all(|c| (33..=126).contains(&c)),
                        "unsafe API or download URL",
                    )?;
                    // Validate absolute URLs before URL joining can normalize credentials away.
                    if Url::parse(location).is_ok() {
                        safe_url(location)?;
                    }
                    url = url
                        .join(location)
                        .map_err(|_| "invalid API or download URL")?;
                    continue;
                }
            }
            let expected = if method == Method::POST { 201 } else { 200 };
            if status != expected {
                return Err(format!(
                    "Forgejo request failed (HTTP {status}); response details suppressed"
                )
                .into());
            }
            return response
                .bytes()
                .map(|bytes| Some(bytes.to_vec()))
                .map_err(|_| "Forgejo transport failed; details suppressed".into());
        }
        Err("too many asset download redirects".into())
    }

    fn json(
        &self,
        method: Method,
        path: &str,
        payload: Option<Value>,
        missing_ok: bool,
    ) -> Result<Option<Value>> {
        let url = Url::parse(&format!("{}{path}", self.base)).map_err(|_| "invalid API URL")?;
        let data = payload
            .map(|value| serde_json::to_vec(&value))
            .transpose()
            .map_err(|_| "invalid request JSON")?;
        self.request(
            method,
            url,
            data,
            Some("application/json"),
            missing_ok,
            false,
        )?
        .map(|bytes| {
            serde_json::from_slice(&bytes).map_err(|_| "Forgejo returned invalid JSON".into())
        })
        .transpose()
    }

    fn verify_tag(&self, tag: &str, commit: &str) -> Result<()> {
        let result = self
            .json(Method::GET, &format!("/tags/{tag}"), None, false)?
            .ok_or("missing tag")?;
        require(
            result["name"] == tag && result["commit"]["sha"] == commit,
            "existing repository tag does not match the requested commit",
        )
    }

    fn verify_asset(&self, asset: &Value, name: &str, expected: &[u8]) -> Result<()> {
        require(
            asset.is_object()
                && asset["name"] == name
                && asset["id"].as_u64().is_some_and(|id| id > 0)
                && asset.get("type").is_none_or(|kind| kind == "attachment")
                && asset["size"].as_u64() == Some(expected.len() as u64),
            "conflicting release asset metadata",
        )?;
        let url = asset["browser_download_url"]
            .as_str()
            .filter(|url| !url.is_empty())
            .ok_or("asset has no download URL")?;
        let actual = self
            .request(Method::GET, safe_url(url)?, None, None, false, true)?
            .ok_or("missing asset bytes")?;
        require(
            Sha256::digest(&actual) == Sha256::digest(expected),
            "conflicting release asset bytes",
        )
    }

    fn upload(&self, release_id: u64, name: &str, payload: &[u8]) -> Result<Value> {
        let boundary = format!("takeoff-{}", Uuid::new_v4().simple());
        let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"attachment\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
        body.reserve(payload.len() + boundary.len() + 8);
        body.extend_from_slice(payload);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let mut url = Url::parse(&format!("{}/releases/{release_id}/assets", self.base))
            .map_err(|_| "invalid API URL")?;
        url.query_pairs_mut().append_pair("name", name);
        let bytes = self
            .request(
                Method::POST,
                url,
                Some(body),
                Some(&format!("multipart/form-data; boundary={boundary}")),
                false,
                false,
            )?
            .ok_or("missing upload response")?;
        let result =
            serde_json::from_slice(&bytes).map_err(|_| "Forgejo returned invalid upload JSON")?;
        self.verify_asset(&result, name, payload)?;
        Ok(result)
    }
}

fn release_identity(release: &Value, tag: &str, commit: &str) -> Result<u64> {
    require(
        release.is_object()
            && release["tag_name"] == tag
            && release["target_commitish"] == commit
            && release["id"].as_u64().is_some_and(|id| id > 0)
            && release["draft"].is_boolean(),
        "release tag/commit identity does not match the requested publication",
    )?;
    release["id"]
        .as_u64()
        .ok_or_else(|| "invalid release identity".into())
}

fn asset_index(items: Value) -> Result<BTreeMap<String, Value>> {
    let Value::Array(items) = items else {
        return Err("invalid release asset list".into());
    };
    let mut result = BTreeMap::new();
    for item in items {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .ok_or("invalid release asset entry")?
            .to_owned();
        require(
            result.insert(name, item).is_none(),
            "duplicate release asset names",
        )?;
    }
    Ok(result)
}

fn publish(api: &Forgejo, tag: &str, commit: &str, assets: &Assets) -> Result<()> {
    api.verify_tag(tag, commit)?;
    let tag_path = format!("/releases/tags/{tag}");
    let release = match api.json(Method::GET, &tag_path, None, true)? {
        Some(release) => release,
        None => {
            let release = api.json(Method::POST, "/releases", Some(json!({"tag_name": tag, "target_commitish": commit, "name": tag, "draft": true, "prerelease": false})), false)?.ok_or("missing new release")?;
            require(
                release["draft"] == true,
                "new release was not created as a draft",
            )?;
            release
        }
    };
    let id = release_identity(&release, tag, commit)?;
    let draft = release["draft"] == true;
    let path = format!("/releases/{id}");
    let existing = asset_index(
        api.json(Method::GET, &format!("{path}/assets"), None, false)?
            .ok_or("missing assets")?,
    )?;
    require(
        draft || assets.iter().all(|(name, _)| existing.contains_key(name)),
        "published release is missing required assets; refusing to modify it",
    )?;
    let mut verified = BTreeMap::new();
    // Every existing required attachment is checked before the first upload.
    for (name, bytes) in assets {
        if let Some(asset) = existing.get(name) {
            api.verify_asset(asset, name, bytes)?;
            verified.insert(name.as_str(), asset.clone());
        }
    }
    for (name, bytes) in assets {
        if !existing.contains_key(name) {
            verified.insert(name.as_str(), api.upload(id, name, bytes)?);
        }
    }
    let current = asset_index(
        api.json(Method::GET, &format!("{path}/assets"), None, false)?
            .ok_or("missing assets")?,
    )?;
    require(
        assets.iter().all(|(name, _)| {
            current.get(name).is_some_and(|asset| {
                ["id", "uuid", "name", "size", "type"]
                    .iter()
                    .all(|field| asset.get(*field) == verified[name.as_str()].get(*field))
            })
        }),
        "release assets changed during publication",
    )?;
    api.verify_tag(tag, commit)?;
    let current_release = api
        .json(Method::GET, &tag_path, None, false)?
        .ok_or("missing release")?;
    require(
        release_identity(&current_release, tag, commit)? == id
            && current_release["draft"] == release["draft"],
        "release changed during publication",
    )?;
    if draft {
        let published = api
            .json(Method::PATCH, &path, Some(json!({"draft": false})), false)?
            .ok_or("missing finalized release")?;
        require(
            release_identity(&published, tag, commit)? == id && published["draft"] == false,
            "Forgejo did not finalize the release",
        )?;
    }
    Ok(())
}

fn run_with_token(
    api_url: &str,
    repository: &str,
    tag: &str,
    commit: &str,
    directory: &Path,
    token: &str,
) -> Result<()> {
    validate_version(tag)?;
    require(
        commit.len() == 40
            && commit
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
        "commit must be a full lowercase SHA-1",
    )?;
    let assets = load_assets(directory, tag)?;
    let api = Forgejo::new(api_url, repository, token)?;
    publish(&api, tag, commit, &assets)
}

pub(super) fn run(
    api_url: &str,
    repository: &str,
    tag: &str,
    commit: &str,
    directory: &Path,
) -> Result<()> {
    let token = std::env::var("FORGEJO_TOKEN").unwrap_or_default();
    run_with_token(api_url, repository, tag, commit, directory, &token)
        .map_err(|error| format!("Release publication refused: {error}"))?;
    println!(
        "Verified release {tag}: {} archives and SHA256SUMS",
        PACKAGES.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
