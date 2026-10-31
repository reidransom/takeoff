use crate::{validate_relative_path, PathError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
};

pub const CHUNK_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_SITE_FILE_BYTES: u64 = CHUNK_BYTES;
pub const DEFAULT_PART_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssetRole {
    SiteFile,
    CdnAsset,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub role: AssetRole,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartSpec {
    pub part_number: u32,
    pub offset: u64,
    pub length: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartPlanError(pub &'static str);
impl std::fmt::Display for PartPlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for PartPlanError {}
pub fn plan_parts(size: u64, chunk: u64) -> Result<Vec<PartSpec>, PartPlanError> {
    if chunk == 0 {
        return Err(PartPlanError("zero chunk size"));
    }
    let count = size.div_ceil(chunk);
    if count > u32::MAX as u64 {
        return Err(PartPlanError("too many parts"));
    }
    let mut parts = Vec::new();
    parts
        .try_reserve_exact(count as usize)
        .map_err(|_| PartPlanError("part layout allocation failed"))?;
    let mut offset = 0;
    for index in 0..count {
        let length = chunk.min(size - offset);
        parts.push(PartSpec {
            part_number: (index + 1) as u32,
            offset,
            length,
        });
        offset += length;
    }
    Ok(parts)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanRequest {
    pub site: String,
    pub target: String,
    pub files: Vec<FileEntry>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanResponse {
    pub plan_id: String,
    pub missing_blobs: Vec<Blob>,
    pub assets: Vec<ResolvedAsset>,
    pub cdn_uploads: Vec<CdnUploadPlan>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blob {
    pub sha256: String,
    pub size: u64,
}
/// Unique site content, independent of the paths that reference it.
pub fn site_blobs(files: &[FileEntry]) -> Vec<Blob> {
    files
        .iter()
        .filter(|f| f.role == AssetRole::SiteFile)
        .map(|f| (f.sha256.clone(), f.size))
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .map(|(sha256, size)| Blob { sha256, size })
        .collect()
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedAsset {
    pub path: String,
    pub key: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CdnUploadPlan {
    SinglePut {
        path: String,
        key: String,
        url: String,
        put_url: String,
        size: u64,
        sha256: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    Multipart {
        path: String,
        key: String,
        url: String,
        upload_id: String,
        part_size: u64,
        parts: Vec<PresignedPart>,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresignedPart {
    pub part_number: u32,
    pub offset: u64,
    pub length: u64,
    pub put_url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompleteMultipartRequest {
    pub plan_id: String,
    pub upload_id: String,
    pub key: String,
    pub sha256: String,
    pub parts: Vec<CompletedPart>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletedPart {
    pub part_number: u32,
    pub etag: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: u32,
    pub site: String,
    pub target: String,
    pub upload_id: String,
    pub files: Vec<ManifestFile>,
    pub assets: Vec<String>,
}

pub fn validate_site(site: &str) -> Result<(), PathError> {
    if site.is_empty()
        || site.len() > 64
        || !site.as_bytes()[0].is_ascii_lowercase() && !site.as_bytes()[0].is_ascii_digit()
        || !site
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(PathError("invalid site slug"));
    }
    Ok(())
}
pub fn validate_digest(digest: &str) -> Result<(), PathError> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(PathError("invalid SHA-256"));
    }
    Ok(())
}
pub fn cdn_object_key(site: &str, path: &str, digest: &str) -> Result<String, PathError> {
    validate_site(site)?;
    validate_relative_path(path)?;
    validate_digest(digest)?;
    Ok(format!(
        "{site}/assets-rev/{digest}-{}",
        path.rsplit('/').next().unwrap()
    ))
}
pub fn encode_path(path: &str) -> String {
    let mut out = String::new();
    const HEX: &[u8] = b"0123456789ABCDEF";
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
    out
}
pub fn canonical_inventory(request: &PlanRequest) -> Result<Vec<FileEntry>, PathError> {
    validate_site(&request.site)?;
    validate_site(&request.target).map_err(|_| PathError("invalid target identifier"))?;
    let mut paths = BTreeSet::new();
    let mut sizes = BTreeMap::new();
    for entry in &request.files {
        validate_relative_path(&entry.path)?;
        validate_digest(&entry.sha256)?;
        if !paths.insert(entry.path.as_str()) {
            return Err(PathError("duplicate path"));
        }
        if entry.role == AssetRole::SiteFile && entry.size > MAX_SITE_FILE_BYTES {
            return Err(PathError("oversized site file"));
        }
        if let Some(size) = sizes.insert(&entry.sha256, entry.size) {
            if size != entry.size {
                return Err(PathError("conflicting hash size"));
            }
        }
    }
    for path in &paths {
        for (index, _) in path.match_indices('/') {
            if paths.contains(&path[..index]) {
                return Err(PathError("file/directory conflict"));
            }
        }
    }
    let mut files = request.files.clone();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}
pub fn hash_reader(mut reader: impl Read) -> io::Result<(u64, String)> {
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size = size
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::other("size overflow"))?;
        hash.update(&buf[..n]);
    }
    Ok((size, format!("{:x}", hash.finalize())))
}
pub fn manifest_for(
    plan_id: &str,
    request: &PlanRequest,
    assets: &[ResolvedAsset],
) -> ReleaseManifest {
    let mut files: Vec<_> = request
        .files
        .iter()
        .filter(|f| f.role == AssetRole::SiteFile)
        .map(|f| ManifestFile {
            path: f.path.clone(),
            size: f.size,
            sha256: f.sha256.clone(),
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    ReleaseManifest {
        version: 1,
        site: request.site.clone(),
        target: request.target.clone(),
        upload_id: plan_id.into(),
        files,
        assets: assets
            .iter()
            .map(|a| a.url.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(path: &str) -> FileEntry {
        FileEntry {
            path: path.into(),
            size: 1,
            sha256: "a".repeat(64),
            role: AssetRole::CdnAsset,
        }
    }
    fn req(files: Vec<FileEntry>) -> PlanRequest {
        PlanRequest {
            site: "example-site".into(),
            target: "live".into(),
            files,
        }
    }
    #[test]
    fn layouts() {
        for (size, lengths) in [
            (0, vec![]),
            (1, vec![1]),
            (CHUNK_BYTES, vec![CHUNK_BYTES]),
            (CHUNK_BYTES + 1, vec![CHUNK_BYTES, 1]),
            (2 * CHUNK_BYTES, vec![CHUNK_BYTES, CHUNK_BYTES]),
            (
                40 * 1024 * 1024,
                vec![CHUNK_BYTES, CHUNK_BYTES, 8 * 1024 * 1024],
            ),
        ] {
            let parts = plan_parts(size, CHUNK_BYTES).unwrap();
            let mut offset = 0;
            for (i, (part, len)) in parts.iter().zip(&lengths).enumerate() {
                assert_eq!(
                    *part,
                    PartSpec {
                        part_number: i as u32 + 1,
                        offset,
                        length: *len
                    }
                );
                offset += len;
            }
            assert_eq!(parts.len(), lengths.len());
            assert_eq!(offset, size);
        }
        assert!(plan_parts(0, 0).is_err());
        assert!(plan_parts(u64::MAX, 1).is_err());
    }
    #[test]
    fn inventory_validation() {
        for path in ["a/../b", "../release.json"] {
            assert!(canonical_inventory(&req(vec![entry(path)])).is_err());
        }
        assert!(canonical_inventory(&req(vec![entry("a"), entry("a")])).is_err());
        let mut a = entry("a");
        a.role = AssetRole::SiteFile;
        assert!(canonical_inventory(&req(vec![a.clone(), entry("a/b")])).is_err());
        a.size = CHUNK_BYTES + 1;
        assert!(canonical_inventory(&req(vec![a])).is_err());
        for site in ["", "A", "-bad", "has space"] {
            assert!(validate_site(site).is_err());
        }
        assert!(validate_site(&"a".repeat(65)).is_err());
        for hash in ["A".repeat(64), "g".repeat(64), "a".repeat(63)] {
            assert!(validate_digest(&hash).is_err());
        }
        for target in ["live", "preview", "stage-2"] {
            let mut request = req(vec![entry("asset")]);
            request.target = target.into();
            assert!(canonical_inventory(&request).is_ok());
        }
        for target in ["", "../live", "UPPER", "-preview", "a/b"] {
            let mut request = req(vec![]);
            request.target = target.into();
            assert!(canonical_inventory(&request).is_err());
        }
    }
    #[test]
    fn site_content_aliases_and_boundaries() {
        let mut a = entry("release.json");
        a.role = AssetRole::SiteFile;
        for size in [0, MAX_SITE_FILE_BYTES] {
            a.size = size;
            let mut b = a.clone();
            b.path = "nested/alias".into();
            let r = req(vec![b.clone(), a.clone()]);
            let files = canonical_inventory(&r).unwrap();
            assert_eq!(
                site_blobs(&files),
                vec![Blob {
                    sha256: a.sha256.clone(),
                    size
                }]
            );
            assert_eq!(
                manifest_for("candidate", &r, &[])
                    .files
                    .iter()
                    .map(|f| f.path.as_str())
                    .collect::<Vec<_>>(),
                vec!["nested/alias", "release.json"]
            );
            b.size += 1;
            assert!(canonical_inventory(&req(vec![a.clone(), b.clone()])).is_err());
            b.role = AssetRole::CdnAsset;
            assert!(canonical_inventory(&req(vec![a.clone(), b])).is_err());
        }
        a.size = 0;
        a.path = "release.json/child".into();
        assert_eq!(
            canonical_inventory(&req(vec![a])).unwrap()[0].path,
            "release.json/child"
        );
    }
    #[test]
    fn aliases_and_keys() {
        let a = entry("one/café #%.bin");
        let mut b = entry("two/café #%.bin");
        let key = cdn_object_key("s", &a.path, &a.sha256).unwrap();
        assert_eq!(key, format!("s/assets-rev/{}-café #%.bin", a.sha256));
        assert!(encode_path(&key).ends_with("caf%C3%A9%20%23%25.bin"));
        assert_eq!(
            canonical_inventory(&req(vec![a.clone(), b.clone()])).unwrap(),
            canonical_inventory(&req(vec![b.clone(), a.clone()])).unwrap()
        );
        b.size = 2;
        assert!(canonical_inventory(&req(vec![a, b])).is_err());
    }
    #[test]
    fn streaming_hash() {
        assert_eq!(
            hash_reader(&b"abc"[..]).unwrap(),
            (
                3,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()
            )
        );
    }
}
