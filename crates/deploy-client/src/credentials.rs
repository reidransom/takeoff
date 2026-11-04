//! Shared Dash CLI credentials, kept separate from project configuration.
use std::path::Path;

const DEFAULT_DASH_URL: &str = "https://r2ware.dev";
const INVALID: &str =
    "invalid ~/.config/dash/credentials.toml: expected api_endpoint and api_key string values";

#[derive(Default)]
struct Credentials {
    api_endpoint: Option<String>,
    api_key: Option<String>,
}

impl Credentials {
    fn parse(text: &str) -> Result<Self, &'static str> {
        let mut credentials = Self::default();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, raw) = line.split_once('=').ok_or(INVALID)?;
            let slot = match key.trim() {
                "api_endpoint" => &mut credentials.api_endpoint,
                "api_key" => &mut credentials.api_key,
                _ => return Err(INVALID),
            };
            if slot.is_some() {
                return Err(INVALID);
            }
            let raw = raw.trim();
            let value = if raw.starts_with(['\'', '"']) {
                let table: toml::Table = toml::from_str(line).map_err(|_| INVALID)?;
                table
                    .get(key.trim())
                    .and_then(toml::Value::as_str)
                    .ok_or(INVALID)?
                    .to_owned()
            } else {
                // Dash also writes these two values as unquoted key/value lines.
                if raw.chars().any(char::is_whitespace) {
                    return Err(INVALID);
                }
                raw.to_owned()
            };
            if value.trim().is_empty() || value.chars().any(char::is_control) {
                return Err(INVALID);
            }
            *slot = Some(value);
        }
        Ok(credentials)
    }

    fn load(path: &Path) -> Result<Self, &'static str> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(_) => Err("cannot read ~/.config/dash/credentials.toml"),
        }
    }
}

fn load() -> Result<Credentials, &'static str> {
    match std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        Some(home) => Credentials::load(&Path::new(&home).join(".config/dash/credentials.toml")),
        None => Ok(Credentials::default()),
    }
}

/// Default Dash root URL from ~/.config/dash/credentials.toml, then the built-in origin.
/// Explicit CLI and project URLs take precedence and should bypass this lookup.
pub fn default_url() -> Result<String, &'static str> {
    let endpoint = load()?.api_endpoint;
    let endpoint = endpoint.as_deref().unwrap_or(DEFAULT_DASH_URL);
    let root = endpoint.trim_end_matches('/');
    Ok(root.strip_suffix("/api/v2").unwrap_or(root).to_owned())
}

pub(crate) fn token(url: &str) -> Result<Option<String>, &'static str> {
    if reqwest::Url::parse(url).is_ok_and(|url| url.path().trim_end_matches('/').ends_with("/v0")) {
        return Ok(None);
    }
    match std::env::var("DASH_API_TOKEN") {
        Ok(token) => Ok(Some(token)),
        Err(std::env::VarError::NotPresent) => Ok(load()?.api_key),
        Err(_) => Err("DASH_API_TOKEN must be valid Unicode"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_dash_bare_values_and_toml_strings() {
        for text in [
            "api_endpoint = https://dash.example/api/v2\napi_key = sample-key==\n",
            "# Dash credentials\napi_endpoint = 'https://dash.example/api/v2'\napi_key = \"sample-key==\" # token\n",
        ] {
            let credentials = Credentials::parse(text).unwrap();
            assert_eq!(credentials.api_endpoint.as_deref(), Some("https://dash.example/api/v2"));
            assert_eq!(credentials.api_key.as_deref(), Some("sample-key=="));
        }
    }

    #[test]
    fn rejects_malformed_or_ambiguous_credentials_without_echoing_values() {
        for text in [
            "api_key = 'private-value",
            "api_key = private-value\napi_key = another-value",
            "api_key = private value",
            "api_key = ''",
            "api_key = \"private\\nvalue\"",
            "unexpected = private-value",
            "private-value",
        ] {
            assert_eq!(Credentials::parse(text).err(), Some(INVALID));
        }
    }

    #[test]
    fn missing_file_is_optional_but_unreadable_file_fails_safely() {
        let root = tempfile::tempdir().unwrap();
        assert!(Credentials::load(&root.path().join("missing"))
            .unwrap()
            .api_key
            .is_none());
        assert_eq!(
            Credentials::load(root.path()).err(),
            Some("cannot read ~/.config/dash/credentials.toml")
        );
        let path = root.path().join("credentials.toml");
        std::fs::write(&path, "api_key = sample-key").unwrap();
        assert_eq!(
            Credentials::load(&path).unwrap().api_key.as_deref(),
            Some("sample-key")
        );
    }
}
