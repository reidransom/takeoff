//! Takeoff API tokens and service origins.
use crate::PushError;
use std::env::{self, VarError};

const TOKEN_ENV: &str = "TAKEOFF_API_TOKEN";

/// A target selects a credential source without putting any secrets in the project.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum CredentialSource {
    #[default]
    Global,
    Environment(String),
}

impl CredentialSource {
    fn name(&self) -> &str {
        match self {
            Self::Global => TOKEN_ENV,
            Self::Environment(name) => name,
        }
    }

    /// Resolve only the selected source. Site status can run without a token.
    pub(crate) fn optional_token(&self) -> Result<Option<String>, PushError> {
        let name = self.name();
        let mut bytes = name.bytes();
        if !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(PushError::new(
                "credentials",
                "invalid api_key_env: expected an environment variable name",
            ));
        }
        match env::var(name) {
            Ok(value) if is_valid_token(&value) => Ok(Some(value)),
            Ok(_) => Err(PushError::new(
                "credentials",
                format!("{name} must contain 1 to 8192 printable ASCII characters without spaces"),
            )),
            Err(VarError::NotUnicode(_)) => Err(PushError::new(
                "credentials",
                format!("{name} must be valid Unicode"),
            )),
            Err(VarError::NotPresent) => Ok(None),
        }
    }

    pub(crate) fn token(&self) -> Result<String, PushError> {
        self.optional_token()?.ok_or_else(|| {
            PushError::new(
                "credentials",
                format!("Takeoff API token required. Set {}.", self.name()),
            )
        })
    }
}

pub(crate) fn is_valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 8192 && token.bytes().all(|b| b.is_ascii_graphic())
}

/// Canonical service origin, accepting an optional Dash API path.
pub fn service_origin(endpoint: &str) -> Option<String> {
    normalize_origin(endpoint, false)
}

pub(crate) fn normalize_origin(endpoint: &str, daemon: bool) -> Option<String> {
    let url = reqwest::Url::parse(endpoint).ok()?;
    let host = url.host_str()?;
    let loopback = host == "localhost"
        || host
            .trim_matches(&['[', ']'][..])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let valid_path = matches!(url.path(), "" | "/")
        || (!daemon && url.path().trim_end_matches('/') == "/api/v1");
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !valid_path
        || (url.scheme() != "https" && !loopback)
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_service_origin() {
        for (endpoint, expected) in [
            ("https://R2ware.dev:443/api/v1/", "https://r2ware.dev"),
            ("https://r2ware.dev:8443/api/v1", "https://r2ware.dev:8443"),
            ("http://127.0.0.1:4321", "http://127.0.0.1:4321"),
            ("http://[::1]:8080/", "http://[::1]:8080"),
        ] {
            assert_eq!(service_origin(endpoint).as_deref(), Some(expected));
        }
        for bad in [
            "http://remote.example",
            "https://user:pass@r2ware.dev",
            "https://r2ware.dev/v0",
            "https://r2ware.dev/api/v2",
            "https://r2ware.dev/?x=1",
            "https://r2ware.dev/#fragment",
            "not-a-url",
        ] {
            assert_eq!(service_origin(bad), None, "{bad}");
        }
    }

    #[test]
    fn token_must_be_bounded_printable_ascii_without_spaces() {
        assert!(is_valid_token("x"));
        assert!(is_valid_token(&"x".repeat(8192)));
        for bad in ["", "has space", "a\tb", "a\nb", "☃", &"x".repeat(8193)] {
            assert!(!is_valid_token(bad));
        }
    }

    #[test]
    fn invalid_variable_names_fail_even_when_optional() {
        for bad in ["", "3TOKEN", "TOKEN=secret", "TOKEN\0", "API-KEY"] {
            let source = CredentialSource::Environment(bad.into());
            let error = source.optional_token().unwrap_err().to_string();
            assert!(error.contains("api_key_env"));
            assert!(!error.contains("secret"));
        }
    }
}
