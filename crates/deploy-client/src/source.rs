use crate::{PushError, PushOptions};
use deploy_core::{
    boundary::{private_page_path, validate_upload, FileRole, UploadFile, UploadRequest},
    transfer::{AssetUpload, PART_BYTES},
    validate_relative_path, MAX_SITE_FILE_BYTES,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    path::{Component, Path},
};

pub(crate) fn open(path: &Path) -> io::Result<(File, u64)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open the link itself, not its target.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT also covers non-symlink reparse points.
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("source is a reparse point"));
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::other("source is not regular"));
    }
    Ok((file, metadata.len()))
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
fn hash(mut source: File, multipart: bool) -> io::Result<(u64, String, Vec<String>)> {
    if !multipart {
        let (size, digest) = deploy_core::hash_reader(source)?;
        return Ok((size, digest, vec![]));
    }
    let mut whole = Sha256::new();
    let mut part = Sha256::new();
    let mut parts = vec![];
    let mut size = 0u64;
    let mut part_bytes = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = source.read(&mut buffer[..((PART_BYTES - part_bytes) as usize).min(64 * 1024)])?;
        if n == 0 {
            break;
        }
        whole.update(&buffer[..n]);
        part.update(&buffer[..n]);
        size = size
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::other("size overflow"))?;
        part_bytes += n as u64;
        if part_bytes == PART_BYTES {
            parts.push(format!("{:x}", part.finalize_reset()));
            part_bytes = 0;
        }
    }
    if part_bytes > 0 {
        parts.push(format!("{:x}", part.finalize()));
    }
    Ok((size, format!("{:x}", whole.finalize()), parts))
}
pub(crate) fn scan(directory: &Path, options: &PushOptions) -> Result<UploadRequest, PushError> {
    for prefix in &options.cdn_prefixes {
        validate_relative_path(prefix.strip_suffix('/').unwrap_or(prefix))
            .map_err(|_| PushError::new(directory, "invalid literal CDN prefix"))?;
    }
    if options.branch == "live" {
        return Err(PushError::new("branch", "branch_unavailable: obsolete_branch; live is reserved; choose an existing enabled external branch"));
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
    let mut request = UploadRequest {
        version: 1,
        branch: options.branch.clone(),
        checksum: options.checksum,
        files: vec![],
        cdn_blobs: vec![],
    };
    for entry in walkdir::WalkDir::new(directory).follow_links(false) {
        let entry = entry.map_err(|e| PushError::new(directory, e))?;
        if entry.file_type().is_dir() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(directory)
            .map_err(|e| PushError::new(entry.path(), e))?;
        if !entry.file_type().is_file() {
            return Err(PushError::new(
                relative,
                "symlinks and special files are not supported",
            ));
        }
        let path = wire_path(relative)?;
        // Classify protected files before any configured CDN prefix can select them.
        let private = private_page_path(&path) || path == "_emails" || path.starts_with("_emails/");
        let cdn = !private && options.cdn_prefixes.iter().any(|p| path.starts_with(p));
        let (source, size) = open(entry.path()).map_err(|e| PushError::new(relative, e))?;
        if !cdn && size > MAX_SITE_FILE_BYTES {
            if private {
                return Err(PushError::new(relative, "private file exceeds 16 MiB"));
            }
            return Err(PushError::new(relative, "file exceeds 16 MiB and is outside every --cdn-prefix; add a matching --cdn-prefix"));
        }
        if cdn {
            let (size, sha256, parts_sha256) = if options.checksum {
                let (scanned_size, digest, parts) =
                    hash(source, size > PART_BYTES).map_err(|e| PushError::new(relative, e))?;
                if size != scanned_size {
                    return Err(PushError::new(relative, "source size changed while scanning"));
                }
                (scanned_size, Some(digest), parts)
            } else {
                (size, None, vec![])
            };
            request.cdn_blobs.push(AssetUpload {
                content_type: mime_guess::from_path(&path)
                    .first_raw()
                    .unwrap_or("application/octet-stream")
                    .into(),
                path,
                size,
                sha256,
                parts_sha256,
            });
        } else {
            let (size, sha256) =
                deploy_core::hash_reader(source).map_err(|e| PushError::new(relative, e))?;
            request.files.push(UploadFile {
                role: if private {
                    FileRole::Private
                } else {
                    FileRole::Public
                },
                path,
                size,
                sha256,
            });
        }
    }
    validate_upload(&options.site, &mut request).map_err(|e| PushError::new(directory, e))?;
    Ok(request)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_inputs_and_preflight_are_local_and_role_bound() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("_emails")).unwrap();
        std::fs::write(root.path().join("_emails/receipt.html"), "private").unwrap();
        std::fs::write(root.path().join("index.html"), "public").unwrap();
        let options = PushOptions {
            site: "site".into(),
            branch: "main".into(),
            cdn_prefixes: vec!["_emails/".into()],
            checksum: false,
            concurrency: 4,
            credentials: Default::default(),
            target: None,
            timings: false,
        };
        let request = scan(root.path(), &options).unwrap();
        assert_eq!(request.files[0].role, FileRole::Private);
        assert!(request.cdn_blobs.is_empty());
        #[cfg(unix)]
        {
            let link = root.path().join("link");
            std::os::unix::fs::symlink("index.html", &link).unwrap();
            assert!(open(&link).is_err());
            assert!(scan(root.path(), &options).is_err());
        }
    }
    #[test]
    fn private_tree_overrides_cdn_prefixes_and_obeys_site_size_limit() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let options = PushOptions {
            site: "site".into(),
            branch: "main".into(),
            cdn_prefixes: vec!["private".into(), "private/guests/files/".into()],
            checksum: false,
            concurrency: 1,
            credentials: Default::default(),
            target: None,
            timings: false,
        };
        let private = [
            "private/guests/files/guide.pdf",
            "private/guests/index.html",
            "private/index.html",
            "private/staff/index.html",
        ];
        for path in private.into_iter().chain(["privateer/logo.png"]) {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, path).unwrap();
        }
        let pdf = File::create(dir.join(private[0])).unwrap();
        pdf.set_len(MAX_SITE_FILE_BYTES).unwrap();
        let request = scan(dir, &options).unwrap();
        assert_eq!(request.cdn_blobs.len(), 1);
        assert_eq!(request.cdn_blobs[0].path, "privateer/logo.png");
        assert_eq!(request.files.len(), private.len());
        for (file, path) in request.files.iter().zip(private) {
            assert_eq!(file.role, FileRole::Private);
            assert_eq!(file.path, path);
        }

        pdf.set_len(MAX_SITE_FILE_BYTES + 1).unwrap();
        let error = scan(dir, &options).unwrap_err().to_string();
        assert!(error.contains("private file exceeds 16 MiB"));
        pdf.set_len(0).unwrap();
        // Invalid private paths must fail preflight instead of entering another role.
        std::fs::write(dir.join("private/guests/_redirects"), "invalid").unwrap();
        assert!(scan(dir, &options).is_err());
    }

    #[test]
    fn oversized_files_require_explicit_asset_scope() {
        let root = tempfile::tempdir().unwrap();
        File::create(root.path().join("asset"))
            .unwrap()
            .set_len(MAX_SITE_FILE_BYTES + 1)
            .unwrap();
        let mut o = PushOptions {
            site: "site".into(),
            branch: "main".into(),
            cdn_prefixes: vec![],
            checksum: false,
            concurrency: 1,
            credentials: Default::default(),
            target: None,
            timings: false,
        };
        assert!(scan(root.path(), &o).is_err());
        o.cdn_prefixes.push("asset".into());
        let r = scan(root.path(), &o).unwrap();
        assert!(!r.checksum);
        assert_eq!(r.cdn_blobs[0].size, MAX_SITE_FILE_BYTES + 1);
        assert!(r.cdn_blobs[0].sha256.is_none());
        assert!(r.cdn_blobs[0].parts_sha256.is_empty());
        o.checksum = true;
        let r = scan(root.path(), &o).unwrap();
        assert!(r.checksum);
        assert!(r.cdn_blobs[0].sha256.is_some());
        assert_eq!(r.cdn_blobs[0].parts_sha256.len(), 2);
    }
    #[test]
    fn obsolete_live_is_rejected_without_aliasing_main() {
        let root = tempfile::tempdir().unwrap();
        let mut options = PushOptions { site: "site".into(), branch: "live".into(), cdn_prefixes: vec![], checksum: false, concurrency: 1, credentials: Default::default(), target: None, timings: false };
        let error = scan(root.path(), &options).unwrap_err().to_string();
        assert!(error.contains("branch_unavailable") && error.contains("obsolete_branch"));
        options.branch = "main".into();
        assert_eq!(scan(root.path(), &options).unwrap().branch, "main");
    }

    #[test]
    fn cdnware_c3_default_scan_ignores_a_same_name_same_length_change() {
        const FIXTURE: &str = "../deploy-server/tests/fixtures/cdnware-c3/prod";
        const SVG: &str = "published-local/é 100%+#.67f58366.svg";
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("published-local")).unwrap();
        for name in ["index.html", "published-local/app.3cf756ee.css", SVG] {
            std::fs::copy(fixture.join(name), root.path().join(name)).unwrap();
        }
        let mut options = PushOptions {
            site: "example".into(),
            branch: "main".into(),
            cdn_prefixes: vec!["published-local/".into()],
            checksum: false,
            concurrency: 1,
            credentials: Default::default(),
            target: None,
            timings: false,
        };
        let unsigned = scan(root.path(), &options).unwrap();
        assert_eq!(unsigned.files.len(), 1);
        assert_eq!(unsigned.cdn_blobs.len(), 2);
        assert!(unsigned.cdn_blobs.iter().all(|asset|
            asset.sha256.is_none() && asset.parts_sha256.is_empty()));
        options.checksum = true;
        let original = scan(root.path(), &options).unwrap();

        let path = root.path().join(SVG);
        let svg = std::fs::read_to_string(&path).unwrap();
        let changed = svg.replace("M0 0", "M1 1");
        assert_ne!(changed, svg);
        std::fs::write(path, changed.as_bytes()).unwrap();
        let checked = scan(root.path(), &options).unwrap();
        let digest = format!("{:x}", Sha256::digest(changed));
        assert_eq!(checked.cdn_blobs[1].path, SVG);
        assert_eq!(checked.cdn_blobs[1].sha256.as_deref(), Some(digest.as_str()));
        assert_ne!(checked.cdn_blobs[1].sha256, original.cdn_blobs[1].sha256);
        options.checksum = false;
        assert_eq!(
            serde_json::to_value(scan(root.path(), &options).unwrap()).unwrap(),
            serde_json::to_value(unsigned).unwrap(),
        );
    }
}
