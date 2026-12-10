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
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| std::env::home_dir().map(std::path::PathBuf::into_os_string));
    match home {
        Some(home) => Credentials::load(&Path::new(&home).join(".config/dash/credentials.toml")),
        None => Ok(Credentials::default()),
    }
}

fn normalize_endpoint(endpoint: &str) -> String {
    let root = endpoint.trim_end_matches('/');
    root.strip_suffix("/api/v1").unwrap_or(root).to_owned()
}

/// Default Dash root URL from ~/.config/dash/credentials.toml, then the built-in origin.
/// Explicit CLI and project URLs take precedence and should bypass this lookup.
pub fn default_url() -> Result<String, &'static str> {
    let endpoint = load()?.api_endpoint;
    let endpoint = endpoint.as_deref().unwrap_or(DEFAULT_DASH_URL);
    Ok(normalize_endpoint(endpoint))
}

pub(crate) fn token(api_key_env: Option<&str>) -> Result<String, String> {
    let token = if let Some(name) = api_key_env {
        let mut bytes = name.bytes();
        if !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err("invalid api_key_env: expected an environment variable name".into());
        }
        Some(std::env::var(name).map_err(|_| {
            format!("Dash API key required: environment variable {name} must be set to a valid Unicode token")
        })?)
    } else {
        match std::env::var("DASH_API_TOKEN") {
            Ok(token) => Some(token),
            Err(std::env::VarError::NotPresent) => load().map_err(str::to_owned)?.api_key,
            Err(_) => return Err("DASH_API_TOKEN must be valid Unicode".into()),
        }
    };
    token
        .filter(|t| !t.is_empty() && t.len() <= 8192 && t.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| match api_key_env {
            Some(name) => format!(
                "Dash API key required: environment variable {name} must contain a nonempty ASCII token of at most 8192 bytes"
            ),
            None => "Dash API key required: set api_key in ~/.config/dash/credentials.toml or DASH_API_TOKEN".into(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_dash_bare_values_and_toml_strings() {
        for text in [
            "api_endpoint = https://dash.example/api/v1\napi_key = sample-key==\n",
            "# Dash credentials\napi_endpoint = 'https://dash.example/api/v1'\napi_key = \"sample-key==\" # token\n",
        ] {
            let credentials = Credentials::parse(text).unwrap();
            assert_eq!(credentials.api_endpoint.as_deref(), Some("https://dash.example/api/v1"));
            assert_eq!(credentials.api_key.as_deref(), Some("sample-key=="));
        }
    }

    #[test]
    fn normalizes_dash_api_v1_endpoint_only() {
        for (input, expected) in [
            ("https://dash.example", "https://dash.example"),
            ("https://dash.example/", "https://dash.example"),
            ("https://dash.example/api/v1", "https://dash.example"),
            ("https://dash.example/api/v1/", "https://dash.example"),
            ("https://dash.example/api/v2", "https://dash.example/api/v2"),
        ] {
            assert_eq!(normalize_endpoint(input), expected);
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
