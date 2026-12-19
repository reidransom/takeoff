mod inspection;
pub mod artifact;
#[cfg(test)]
mod artifact_tests;
pub mod boundary;
#[cfg(test)]
mod boundary_tests;
mod protocol;
pub use protocol::*;
pub mod publication;
#[cfg(test)]
mod publication_tests;
mod storage_policy;

/// Validate a public CDN prefix before using it to rewrite build output.
pub fn validate_cdn_base_url(value: &str) -> Result<(), PathError> {
    storage_policy::public_prefix_path(value).map(drop)
}

pub mod transfer;
#[cfg(test)]
mod transfer_tests;

use std::fmt;

/// A wire path violates the relative-path rules shared by sender and receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathError(&'static str);

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PathError {}

/// Validate a decoded UTF-8 wire path without normalization or percent-decoding.
///
/// This checks strings only; the receiver must separately prevent filesystem
/// traversal through symlinks and special files.
pub fn validate_relative_path(path: &str) -> Result<&str, PathError> {
    if path.is_empty() {
        return Err(PathError("path is empty"));
    }
    if path.contains('\0') {
        return Err(PathError("path contains NUL"));
    }
    if path.contains('\\') {
        return Err(PathError("path contains a backslash"));
    }
    if path.starts_with('/') {
        return Err(PathError("path is absolute"));
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PathError("path has a drive prefix"));
    }
    for component in path.split('/') {
        match component {
            "" => return Err(PathError("path contains an empty component")),
            "." | ".." => return Err(PathError("path contains a dot component")),
            _ => {}
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::validate_relative_path;

    #[test]
    fn rejects_unsafe_paths() {
        for path in [
            "",
            "a\0b",
            "a\\b",
            "/index.html",
            "C:",
            "C:foo",
            "c:/foo",
            "foo//bar",
            "foo/",
            ".",
            "..",
            "a/./b",
            "a/../b",
            "./a",
            "../a",
        ] {
            assert!(validate_relative_path(path).is_err(), "accepted {path:?}");
        }
    }

    #[test]
    fn preserves_valid_paths_verbatim() {
        for path in [
            "index.html",
            "assets/site #1.css",
            "assets/binary.bin",
            "café/文件.txt",
            "cafe\u{301}.txt",
            "foo:bar",
            "assets/C:foo",
            "...",
            " ",
            "a/ /b",
            "%2e%2e/literal.txt",
        ] {
            let validated = validate_relative_path(path).unwrap();
            assert_eq!(validated, path);
            assert!(std::ptr::eq(validated.as_ptr(), path.as_ptr()));
        }
    }
}
