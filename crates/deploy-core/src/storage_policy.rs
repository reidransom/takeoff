use crate::{
    boundary::StoragePolicy,
    protocol::{append_encoded_path, unreserved},
    PathError,
};
use std::borrow::Cow;
use url::{Host, Url};

const MAX_KEY_BYTES: usize = 1024;

pub(crate) struct AssetNamespace<'a> {
    public: &'a str,
    key_prefix: Cow<'a, str>,
}

impl StoragePolicy {
    /// Check the effective bucket scope of a policy received from Dash.
    pub fn validate_for_site(&self, site: &str) -> Result<(), PathError> {
        self.asset_namespace(site).map(drop)
    }

    pub(crate) fn asset_namespace(&self, site: &str) -> Result<AssetNamespace<'_>, PathError> {
        let environment = self.environment.as_str();
        if environment.is_empty()
            || environment.len() > 64
            || !environment.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
            })
        {
            return Err(PathError("invalid storage environment"));
        }
        let public_path = public_prefix_path(&self.cdn_base_url)?;
        let key_prefix = self.bucket_key_prefix.as_deref().map_or(public_path, Cow::Borrowed);
        let mut parts = key_prefix.split('/');
        if !valid_prefix_path(&key_prefix)
            || parts.next() != Some(site)
            || parts.next() != Some(environment)
            || key_prefix.len() >= MAX_KEY_BYTES
        {
            return Err(PathError("bucket key prefix outside authorized site and environment"));
        }
        Ok(AssetNamespace { public: &self.cdn_base_url, key_prefix })
    }
}

impl AssetNamespace<'_> {
    fn check_key_length(&self, basename: &str) -> Result<(), PathError> {
        if basename.len() > MAX_KEY_BYTES - self.key_prefix.len() {
            return Err(PathError("asset object key exceeds 1024 bytes"));
        }
        Ok(())
    }

    pub(crate) fn destination(&self, basename: &str) -> Result<(String, String), PathError> {
        self.check_key_length(basename)?;
        let key = format!("{}{basename}", self.key_prefix);
        let mut url = String::with_capacity(self.public.len() + basename.len());
        url.push_str(self.public);
        append_encoded_path(&mut url, basename);
        Ok((key, url))
    }

    pub(crate) fn validate_url(&self, url: &str) -> Result<(), PathError> {
        let name = url.strip_prefix(self.public)
            .ok_or(PathError("asset URL outside authorized policy"))?;
        let basename = decode_canonical(name, false)?;
        validate_basename(&basename)?;
        self.check_key_length(&basename)
    }
}

pub(crate) fn validate_basename(name: &str) -> Result<(), PathError> {
    if matches!(name, "" | "." | ".." | "_emails")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(PathError("invalid CDN asset basename"));
    }
    Ok(())
}

pub(crate) fn public_prefix_path(value: &str) -> Result<Cow<'_, str>, PathError> {
    let invalid = PathError("invalid canonical CDN base URL");
    // Inspect the original path, not a URL parser's dot-normalized path.
    let (scheme, rest) = value.split_once("://").ok_or(invalid)?;
    if !matches!(scheme, "https" | "http") {
        return Err(invalid);
    }
    let (authority, path) = rest.split_once('/').ok_or(invalid)?;
    if authority.is_empty() || authority.contains(['@', '\\', '?', '#'])
        || authority.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(invalid);
    }
    let origin = Url::parse(&value[..scheme.len() + 3 + authority.len()]).map_err(|_| invalid)?;
    let Some(host) = origin.host() else { return Err(invalid); };
    let loopback = match host {
        Host::Domain(name) => name == "localhost",
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    };
    if scheme == "http" && !loopback {
        return Err(invalid);
    }
    let decoded = decode_canonical(path, true).map_err(|_| invalid)?;
    if !valid_prefix_path(&decoded) {
        return Err(invalid);
    }
    Ok(decoded)
}

fn valid_prefix_path(path: &str) -> bool {
    path.strip_suffix('/').is_some_and(|stem| {
        !stem.split('/').any(|part| matches!(part, "" | "." | ".."))
            && !stem.contains('\\')
            && !stem.chars().any(char::is_control)
    })
}

fn decode_canonical(encoded: &str, allow_slash: bool) -> Result<Cow<'_, str>, PathError> {
    let literal = |b| unreserved(b) || allow_slash && b == b'/';
    let Some(first) = encoded.bytes().position(|b| !literal(b)) else {
        return Ok(Cow::Borrowed(encoded));
    };
    let invalid = PathError("noncanonical CDN path encoding");
    if encoded.as_bytes()[first] != b'%' {
        return Err(invalid);
    }
    let mut decoded = Vec::with_capacity(encoded.len());
    decoded.extend_from_slice(&encoded.as_bytes()[..first]);
    let mut bytes = encoded[first..].bytes();
    while let Some(b) = bytes.next() {
        if literal(b) {
            decoded.push(b);
        } else if b == b'%' {
            let hex = |b| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            let high = bytes.next().and_then(hex).ok_or(invalid)?;
            let low = bytes.next().and_then(hex).ok_or(invalid)?;
            let byte = high * 16 + low;
            if unreserved(byte) || matches!(byte, b'/' | b'\\') || byte.is_ascii_control() {
                return Err(invalid);
            }
            decoded.push(byte);
        } else {
            return Err(invalid);
        }
    }
    String::from_utf8(decoded).map(Cow::Owned).map_err(|_| invalid)
}
