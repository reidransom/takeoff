use crate::PathError;
use sha2::{Digest, Sha256};
use std::io::{self, Read};

pub const CHUNK_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_SITE_FILE_BYTES: u64 = CHUNK_BYTES;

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

/// External publication identity, deliberately distinct from a site slug.
pub fn validate_branch(branch: &str) -> Result<(), PathError> {
    let bytes = branch.as_bytes();
    if branch == "live"
        || bytes.is_empty()
        || bytes.len() > 32
        || !bytes[0].is_ascii_lowercase()
        || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
        || !bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(PathError("invalid publication branch"));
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

pub(crate) fn unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

pub fn encode_path(path: &str) -> String {
    let mut out = String::new();
    append_encoded_path(&mut out, path);
    out
}

pub(crate) fn append_encoded_path(out: &mut String, path: &str) {
    const HEX: &[u8] = b"0123456789ABCDEF";
    for b in path.bytes() {
        if unreserved(b) || b == b'/' {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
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
