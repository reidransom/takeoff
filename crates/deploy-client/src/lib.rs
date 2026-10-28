use std::error::Error;
use std::fmt;
use std::fs::File;
use std::path::{Component, Path, PathBuf};

use deploy_core::validate_relative_path;
use reqwest::blocking::Client;
use reqwest::{header::CONTENT_TYPE, redirect::Policy, StatusCode};
use walkdir::WalkDir;

/// A push failure with its source-relative path (or source root for setup errors).
#[derive(Debug)]
pub struct PushError {
    path: PathBuf,
    source: Box<dyn Error + Send + Sync>,
}

impl PushError {
    fn new(path: &Path, source: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self {
            path: path.to_owned(),
            source: source.into(),
        }
    }
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Debug path formatting preserves invalid UTF-8 bytes in diagnostics.
        write!(f, "{:?}: {}", self.path, self.source)?;
        let mut cause = self.source.source();
        while let Some(error) = cause {
            write!(f, ": {error}")?;
            cause = error.source();
        }
        Ok(())
    }
}

impl Error for PushError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Preflight the source tree, then stream each regular file over HTTP in order.
///
/// Local path/type errors are rejected before any upload. HTTP failures stop the
/// push immediately; already-written files remain. Remote deletions are never
/// propagated. The receiver must be a disposable loopback POC, not live storage.
pub fn push_directory(directory: impl AsRef<Path>, base_url: &str) -> Result<usize, PushError> {
    let directory = directory.as_ref();
    let metadata =
        std::fs::symlink_metadata(directory).map_err(|error| PushError::new(directory, error))?;
    if !metadata.is_dir() {
        return Err(PushError::new(
            directory,
            "source must be a directory, not a symlink or file",
        ));
    }

    let mut files = Vec::new();
    for entry in WalkDir::new(directory).follow_links(false) {
        let entry = entry.map_err(|error| {
            let path = error.path().unwrap_or(directory);
            let relative = path.strip_prefix(directory).unwrap_or(path).to_owned();
            PushError::new(&relative, error)
        })?;
        let relative = entry
            .path()
            .strip_prefix(directory)
            .map_err(|error| PushError::new(entry.path(), error))?;
        let kind = entry.file_type();
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            return Err(PushError::new(
                relative,
                "symlinks and special files are not supported",
            ));
        }
        let wire = wire_path(relative)?;
        validate_relative_path(&wire).map_err(|error| PushError::new(relative, error))?;
        files.push((entry.into_path(), wire));
    }

    let client = Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|error| PushError::new(directory, error))?;
    let base_url = base_url.strip_suffix('/').unwrap_or(base_url);
    for (path, wire) in &files {
        let relative = Path::new(wire);
        let file = File::open(path).map_err(|error| PushError::new(relative, error))?;
        let response = client
            .put(upload_url(base_url, wire))
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(file)
            .send()
            .map_err(|error| PushError::new(relative, error))?;
        if response.status() != StatusCode::NO_CONTENT {
            return Err(PushError::new(
                relative,
                format!("HTTP {}", response.status()),
            ));
        }
    }
    Ok(files.len())
}

fn wire_path(relative: &Path) -> Result<String, PushError> {
    let mut wire = String::new();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err(PushError::new(
                relative,
                "source path contains a non-normal component",
            ));
        };
        let component = component
            .to_str()
            .ok_or_else(|| PushError::new(relative, "source path is not UTF-8"))?;
        if !wire.is_empty() {
            wire.push('/');
        }
        wire.push_str(component);
    }
    Ok(wire)
}

fn upload_url(base_url: &str, wire: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut url = String::with_capacity(base_url.len() + "/v0/files/".len() + wire.len());
    url.push_str(base_url);
    url.push_str("/v0/files/");
    for byte in wire.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            url.push(char::from(byte));
        } else {
            url.push('%');
            url.push(char::from(HEX[usize::from(byte >> 4)]));
            url.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    url
}
