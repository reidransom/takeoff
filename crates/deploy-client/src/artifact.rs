//! Immutable versioned artifact publisher and client-side public verification.
use crate::{
    credentials::{self, CredentialSource},
    endpoint, PushError,
};
use deploy_core::{
    artifact::{
        encode_bundle, validate_artifact_name, validate_artifact_owner, validate_artifact_path,
        validate_artifact_version, ArtifactFile, ArtifactManifest, ArtifactPublishResponse,
        ARTIFACT_BUNDLE_CONTENT_TYPE, MAX_ARTIFACT_FILE_BYTES,
    },
    encode_path,
};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::Path,
};

#[derive(Debug)]
pub struct ArtifactPublishOptions {
    pub owner: String,
    pub artifact: String,
    pub version: String,
    pub publish_last: String,
    pub credentials: CredentialSource,
}

pub fn parse_artifact_spec(spec: &str) -> Result<(String, String), PushError> {
    let Some((owner, artifact)) = spec.split_once('/') else {
        return Err(PushError::new(
            "package",
            "expected <owner>/<name> (for example, reid/pfly-theme)",
        ));
    };
    if artifact.contains('/') {
        return Err(PushError::new(
            "package",
            "expected <owner>/<name> (for example, reid/pfly-theme)",
        ));
    }
    validate_artifact_owner(owner).map_err(|e| PushError::new("owner", e))?;
    validate_artifact_name(artifact).map_err(|e| PushError::new("artifact", e))?;
    Ok((owner.to_owned(), artifact.to_owned()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn media_type(path: &str, publish_last: &str) -> String {
    if path == publish_last && path.ends_with(".gz") {
        return "application/gzip".into();
    }
    if path.ends_with(".gz") {
        return "application/gzip".into();
    }
    if path.ends_with(".js") || path.ends_with(".mjs") {
        return "text/javascript".into();
    }
    if path.ends_with(".woff2") {
        return "font/woff2".into();
    }
    if path.ends_with(".svg") {
        return "image/svg+xml".into();
    }
    if path.ends_with(".json") {
        return "application/json".into();
    }
    if path.ends_with(".css") {
        return "text/css".into();
    }
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("text/plain")
        .to_owned()
}

pub fn scan_artifact_directory(
    directory: &Path,
    publish_last: &str,
) -> Result<(ArtifactManifest, Vec<Vec<u8>>), PushError> {
    validate_artifact_path(publish_last).map_err(|e| PushError::new("publish_last", e))?;
    let root_meta = fs::symlink_metadata(directory)
        .map_err(|e| PushError::new(directory, format!("cannot inspect source directory: {e}")))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(PushError::new(
            directory,
            "artifact source must be a regular directory",
        ));
    }
    let mut collected: Vec<(ArtifactFile, Vec<u8>)> = Vec::new();
    collect_dir(directory, "", publish_last, &mut collected)?;
    collected.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    let files: Vec<ArtifactFile> = collected.iter().map(|(f, _)| f.clone()).collect();
    let bodies: Vec<Vec<u8>> = collected.into_iter().map(|(_, b)| b).collect();
    let manifest = ArtifactManifest::new(publish_last.to_owned(), files)
        .map_err(|e| PushError::new(directory, e))?;
    Ok((manifest, bodies))
}

fn collect_dir(
    root: &Path,
    rel_dir: &str,
    publish_last: &str,
    out: &mut Vec<(ArtifactFile, Vec<u8>)>,
) -> Result<(), PushError> {
    let dir = if rel_dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir)
    };
    let entries = fs::read_dir(&dir)
        .map_err(|e| PushError::new(&dir, format!("cannot read directory: {e}")))?;
    for entry in entries {
        let entry = entry.map_err(|e| PushError::new(&dir, e))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| PushError::new(&dir, "artifact paths must be valid UTF-8"))?;
        let rel = if rel_dir.is_empty() {
            name
        } else {
            format!("{rel_dir}/{name}")
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| PushError::new(&path, format!("cannot inspect file: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(PushError::new(&path, "symlinks are not allowed in artifacts"));
        }
        validate_artifact_path(&rel).map_err(|e| PushError::new(&path, e))?;
        if meta.is_dir() {
            collect_dir(root, &rel, publish_last, out)?;
            continue;
        }
        if !meta.is_file() {
            return Err(PushError::new(&path, "only regular files are allowed in artifacts"));
        }
        if meta.len() > MAX_ARTIFACT_FILE_BYTES {
            return Err(PushError::new(
                &path,
                format!("file exceeds {MAX_ARTIFACT_FILE_BYTES} bytes"),
            ));
        }
        let bytes = fs::read(&path)
            .map_err(|e| PushError::new(&path, format!("cannot read file: {e}")))?;
        if bytes.len() as u64 > MAX_ARTIFACT_FILE_BYTES {
            return Err(PushError::new(
                &path,
                format!("file exceeds {MAX_ARTIFACT_FILE_BYTES} bytes"),
            ));
        }
        let file = ArtifactFile {
            content_type: media_type(&rel, publish_last),
            size: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
            path: rel,
        };
        out.push((file, bytes));
    }
    Ok(())
}

pub fn publish_artifact(
    directory: impl AsRef<Path>,
    base_url: &str,
    options: &ArtifactPublishOptions,
) -> Result<ArtifactPublishResponse, PushError> {
    validate_artifact_owner(&options.owner).map_err(|e| PushError::new("owner", e))?;
    validate_artifact_name(&options.artifact).map_err(|e| PushError::new("artifact", e))?;
    validate_artifact_version(&options.version).map_err(|e| PushError::new("version", e))?;
    validate_artifact_path(&options.publish_last).map_err(|e| PushError::new("publish_last", e))?;
    let origin = credentials::normalize_origin(base_url, true).ok_or_else(|| {
        PushError::new(
            "endpoint",
            "use an HTTPS service origin (loopback HTTP permitted), without credentials, query or fragment",
        )
    })?;

    let (manifest, bodies) = scan_artifact_directory(directory.as_ref(), &options.publish_last)?;
    let body_refs: Vec<&[u8]> = bodies.iter().map(Vec::as_slice).collect();
    let bundle = encode_bundle(&manifest, &body_refs)
        .map_err(|e| PushError::new(directory.as_ref(), e))?;

    let token = options.credentials.token()?;
    let client = endpoint::client()?;
    let url = format!(
        "{origin}/v1/artifacts/{}/{}/{}",
        options.owner, options.artifact, options.version
    );
    let response = client
        .post(&url)
        .bearer_auth(&token)
        .header("content-type", ARTIFACT_BUNDLE_CONTENT_TYPE)
        .body(bundle)
        .send()
        .map_err(|_| PushError::new("HTTP", "transport unavailable or timed out"))?;

    let status = response.status();
    let mut raw = Vec::new();
    response
        .take(4 * 1024 * 1024)
        .read_to_end(&mut raw)
        .map_err(|_| PushError::new("HTTP", "response interrupted"))?;

    if status != StatusCode::OK {
        return Err(format_error_response(status, &raw));
    }

    let reply: ArtifactPublishResponse = serde_json::from_slice(&raw)
        .map_err(|_| PushError::new("takeoffd", "invalid artifact publish response"))?;
    reply
        .validate_for(
            &options.owner,
            &options.artifact,
            &options.version,
            &options.publish_last,
        )
        .map_err(|e| PushError::new("takeoffd", e))?;
    if reply.files != manifest.files {
        return Err(PushError::new(
            "takeoffd",
            "returned artifact inventory does not match uploaded files",
        ));
    }

    verify_public_release(&client, &reply)?;
    Ok(reply)
}

fn format_error_response(status: StatusCode, raw: &[u8]) -> PushError {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(raw) {
        if let Some(error) = value.get("error") {
            let code = error.get("code").and_then(|v| v.as_str()).unwrap_or("error");
            let message = error
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("artifact publication failed");
            if let Some(url) = error
                .get("details")
                .and_then(|d| d.get("url"))
                .and_then(|u| u.as_str())
            {
                return PushError::new("takeoffd", format!("{code}: {message} ({url})"));
            }
            return PushError::new("takeoffd", format!("{code}: {message}"));
        }
    }
    PushError::new(
        "takeoffd",
        format!("artifact publication failed with HTTP {}", status.as_u16()),
    )
}

fn response_media_type(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let raw = headers.get("content-type")?.to_str().ok()?;
    let media = raw.split(';').next()?.trim().to_ascii_lowercase();
    (!media.is_empty()).then_some(media)
}

fn verify_public_release(
    client: &reqwest::blocking::Client,
    reply: &ArtifactPublishResponse,
) -> Result<(), PushError> {
    for file in &reply.files {
        let url = format!("{}{}", reply.url, encode_path(&file.path));
        let response = client
            .get(&url)
            .send()
            .map_err(|_| PushError::new("verify", format!("failed to fetch public URL {url}")))?;
        if response.status() != StatusCode::OK {
            return Err(PushError::new(
                "verify",
                format!(
                    "expected HTTP 200 at {url}, received HTTP {}",
                    response.status().as_u16()
                ),
            ));
        }
        let actual_mime = response_media_type(response.headers());
        if actual_mime.as_deref() != Some(file.content_type.to_ascii_lowercase().as_str()) {
            return Err(PushError::new(
                "verify",
                format!(
                    "unexpected MIME type at {url}: expected {}, got {}",
                    file.content_type,
                    actual_mime.as_deref().unwrap_or("<missing>")
                ),
            ));
        }
        let mut bytes = Vec::new();
        response
            .take(file.size + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| PushError::new("verify", format!("failed reading {url}")))?;
        if bytes.len() as u64 != file.size || sha256_hex(&bytes) != file.sha256 {
            return Err(PushError::new(
                "verify",
                format!("public bytes differ at {url}"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_expected_media_types() {
        assert_eq!(media_type("theme.tar.gz", "theme.tar.gz"), "application/gzip");
        assert_eq!(media_type("assets/color-mode.js", "theme.tar.gz"), "text/javascript");
        assert_eq!(media_type("assets/fonts/space-grotesk.woff2", "theme.tar.gz"), "font/woff2");
        assert_eq!(media_type("assets/themes/index.json", "theme.tar.gz"), "application/json");
        assert_eq!(media_type("assets/pfly.css", "theme.tar.gz"), "text/css");
        assert_eq!(media_type("assets/vendor/LICENSE", "theme.tar.gz"), "text/plain");
    }

    #[test]
    fn scans_nested_duplicate_basenames_and_rejects_symlinks_and_hidden_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("assets/themes")).unwrap();
        fs::create_dir_all(dir.path().join("assets/other")).unwrap();
        fs::write(dir.path().join("assets/themes/index.json"), b"{\"a\":1}").unwrap();
        fs::write(dir.path().join("assets/other/index.json"), b"{\"b\":2}").unwrap();
        fs::write(dir.path().join("theme.tar.gz"), b"gzip").unwrap();

        let (manifest, bodies) = scan_artifact_directory(dir.path(), "theme.tar.gz").unwrap();
        assert_eq!(manifest.files.len(), 3);
        assert_eq!(bodies.len(), 3);
        assert_eq!(manifest.files[0].path, "assets/other/index.json");
        assert_eq!(manifest.files[1].path, "assets/themes/index.json");
        assert_eq!(manifest.files[2].path, "theme.tar.gz");

        // Missing publish_last rejected.
        assert!(scan_artifact_directory(dir.path(), "missing.tar.gz").is_err());

        // Hidden file rejected.
        fs::write(dir.path().join(".hidden"), b"x").unwrap();
        assert!(scan_artifact_directory(dir.path(), "theme.tar.gz").is_err());
        fs::remove_file(dir.path().join(".hidden")).unwrap();

        // Symlink rejected.
        std::os::unix::fs::symlink(
            dir.path().join("theme.tar.gz"),
            dir.path().join("assets/link.gz"),
        )
        .unwrap();
        assert!(scan_artifact_directory(dir.path(), "theme.tar.gz").is_err());
    }
}
