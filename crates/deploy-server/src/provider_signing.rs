use axum::http::{HeaderMap, HeaderValue};
use quick_xml::{events::Event, Reader};
use reqwest::{Method, Url};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 15) as usize] as char);
    }
    output
}
pub(super) fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}
pub(super) fn checksum(digest: &str) -> Option<String> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digest[index * 2..index * 2 + 2], 16).ok()?;
    }
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(44);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        encoded.push(TABLE[((n >> 18) & 63) as usize] as char);
        encoded.push(TABLE[((n >> 12) & 63) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    Some(encoded)
}
pub(super) fn encode(value: &str, slash: bool) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || slash && byte == b'/'
        {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(DIGITS[(byte >> 4) as usize] as char);
            out.push(DIGITS[(byte & 15) as usize] as char);
        }
    }
    out
}
fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut padded = [0u8; 64];
    if key.len() > 64 {
        padded[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(padded.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(padded.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}
pub(super) struct Signing {
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
}
impl Signing {
    pub fn sign(
        &self,
        method: &Method,
        url: &Url,
        headers: &mut HeaderMap,
        payload: &str,
    ) -> Result<(), ()> {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| ())?
            .as_secs();
        let seconds = libc::time_t::try_from(seconds).map_err(|_| ())?;
        let mut utc = std::mem::MaybeUninit::<libc::tm>::uninit();
        if unsafe { libc::gmtime_r(&seconds, utc.as_mut_ptr()) }.is_null() {
            return Err(());
        }
        let utc = unsafe { utc.assume_init() };
        let date = format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
            utc.tm_year + 1900,
            utc.tm_mon + 1,
            utc.tm_mday,
            utc.tm_hour,
            utc.tm_min,
            utc.tm_sec
        );
        self.sign_at(method, url, headers, payload, &date)
    }
    pub fn sign_at(
        &self,
        method: &Method,
        url: &Url,
        headers: &mut HeaderMap,
        payload: &str,
        date: &str,
    ) -> Result<(), ()> {
        let authority = url.as_str().split_once("://").ok_or(())?.1;
        let host = authority.split('/').next().ok_or(())?;
        headers.insert("host", HeaderValue::from_str(host).map_err(|_| ())?);
        headers.insert("x-amz-date", HeaderValue::from_str(date).map_err(|_| ())?);
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_str(payload).map_err(|_| ())?,
        );
        let sorted = headers
            .iter()
            .map(|(name, value)| {
                Ok((
                    name.as_str(),
                    value
                        .to_str()
                        .map_err(|_| ())?
                        .split_ascii_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                ))
            })
            .collect::<Result<BTreeMap<_, _>, ()>>()?;
        let names = sorted.keys().copied().collect::<Vec<_>>().join(";");
        let canonical_headers = sorted
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect::<String>();
        let canonical = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            method,
            url.path(),
            url.query().unwrap_or(""),
            canonical_headers,
            names,
            payload
        );
        let day = date.get(..8).ok_or(())?;
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
            hash(canonical.as_bytes())
        );
        let day_key = hmac(
            format!("AWS4{}", self.secret_key).as_bytes(),
            day.as_bytes(),
        );
        let region_key = hmac(&day_key, self.region.as_bytes());
        let service_key = hmac(&region_key, b"s3");
        let signing_key = hmac(&service_key, b"aws4_request");
        let mut auth = HeaderValue::from_str(&format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}",
            self.access_key,
            hex(&hmac(&signing_key, to_sign.as_bytes()))
        ))
        .map_err(|_| ())?;
        auth.set_sensitive(true);
        headers.insert("authorization", auth);
        Ok(())
    }
}
pub(super) fn etag(value: &str) -> bool {
    value.len() >= 3
        && value.len() <= 256
        && value.starts_with('"')
        && value.ends_with('"')
        && value[1..value.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'<' | b'>' | b'&'))
}
pub(super) fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
// Only direct scalar children are returned; DTDs and unknown entity references are rejected.
pub(super) fn xml(bytes: &[u8], root: &str) -> Result<BTreeMap<String, String>, ()> {
    let mut reader = Reader::from_reader(bytes);
    let mut stack = Vec::new();
    let mut fields = BTreeMap::new();
    let mut current = String::new();
    let mut seen_root = false;
    loop {
        match reader.read_event().map_err(|_| ())? {
            Event::Start(tag) => {
                for attribute in tag.attributes() {
                    attribute.map_err(|_| ())?;
                }
                let name = std::str::from_utf8(tag.local_name().as_ref())
                    .map_err(|_| ())?
                    .to_owned();
                if stack.is_empty() {
                    if seen_root || name != root {
                        return Err(());
                    }
                    seen_root = true;
                }
                if stack.len() >= 2 {
                    return Err(());
                }
                stack.push(name);
                current.clear();
            }
            Event::Empty(tag) => {
                for attribute in tag.attributes() {
                    attribute.map_err(|_| ())?;
                }
                if stack.len() != 1 {
                    return Err(());
                }
                let name = std::str::from_utf8(tag.local_name().as_ref())
                    .map_err(|_| ())?
                    .to_owned();
                if fields.insert(name, String::new()).is_some() {
                    return Err(());
                }
            }
            Event::Text(text) => {
                let text = text.decode().map_err(|_| ())?;
                if stack.len() == 2 {
                    current.push_str(&text);
                } else if !text.trim().is_empty() {
                    return Err(());
                }
            }
            Event::CData(text) => {
                if stack.len() != 2 {
                    return Err(());
                }
                current.push_str(&text.decode().map_err(|_| ())?);
            }
            Event::GeneralRef(reference) => {
                if stack.len() != 2 {
                    return Err(());
                }
                if let Some(ch) = reference.resolve_char_ref().map_err(|_| ())? {
                    current.push(ch);
                } else {
                    current.push(match reference.as_ref() {
                        b"amp" => '&',
                        b"lt" => '<',
                        b"gt" => '>',
                        b"quot" => '"',
                        b"apos" => '\'',
                        _ => return Err(()),
                    });
                }
            }
            Event::End(_) => {
                let name = stack.pop().ok_or(())?;
                if stack.len() == 1 && fields.insert(name, std::mem::take(&mut current)).is_some() {
                    return Err(());
                }
            }
            Event::Decl(_) | Event::Comment(_) => {}
            Event::Eof => break,
            _ => return Err(()),
        }
    }
    if seen_root && stack.is_empty() {
        Ok(fields)
    } else {
        Err(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hmac_known_vector() {
        assert_eq!(
            hex(&hmac(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            checksum(&hash(b"abc")).unwrap(),
            "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="
        );
    }
    #[test]
    fn xml_handles_references_and_rejects_ambiguous_documents() {
        let value = xml(b"<?xml version=\"1.0\"?><r xmlns=\"s3\"><UploadId>a&amp;b&#47;c<![CDATA[+]]></UploadId></r>", "r").unwrap();
        assert_eq!(value["UploadId"], "a&b/c+");
        for document in [
            "<r><x>1</x><x>2</x></r>",
            "<r><x>&secret;</x></r>",
            "<!DOCTYPE r><r/>",
            "<Error><Code>Denied</Code></Error>",
            "<r><x>1</r>",
        ] {
            assert!(xml(document.as_bytes(), "r").is_err());
        }
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::*;
    #[test]
    fn canonical_path_and_query_encode_every_non_unreserved_byte() {
        assert_eq!(
            encode("assets/a b+é.bin", true),
            "assets/a%20b%2B%C3%A9.bin"
        );
        assert_eq!(encode("opaque/+&=?", false), "opaque%2F%2B%26%3D%3F");
        assert!(checksum(&"é".repeat(32)).is_none());
        assert!(checksum(&"F".repeat(64)).is_none());
    }
}
