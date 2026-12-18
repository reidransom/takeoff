//! Shared Dash CLI credentials, kept separate from project configuration.
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const DEFAULT_DASH_URL: &str = "https://r2ware.dev";
const INVALID: &str =
    "invalid ~/.config/dash/credentials.toml: expected api_endpoint and api_key string values";
const GIT_CREDENTIAL_HELPER: &str = "git-credential-r2ware";
const INVALID_HELPER_TOKEN: &str =
    "Dash API key required: git-credential-r2ware returned an invalid token";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenMode {
    Interactive,
    ReadOnly,
}

#[derive(Debug, PartialEq, Eq)]
struct NormalizedOrigin {
    scheme: String,
    host: String,
    origin: String,
}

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

fn is_valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 8192 && token.bytes().all(|b| b.is_ascii_graphic())
}

/// Canonical service origin accepted by the credential helper.
pub fn service_origin(endpoint: &str) -> Option<String> {
    normalize_origin(endpoint).map(|normalized| normalized.origin)
}

fn normalize_origin(origin: &str) -> Option<NormalizedOrigin> {
    let url = reqwest::Url::parse(origin).ok()?;
    let host_str = url.host_str()?;
    let loopback = host_str == "localhost"
        || host_str
            .trim_matches(&['[', ']'][..])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let valid_path = matches!(url.path(), "" | "/") || url.path().trim_end_matches('/') == "/api/v1";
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
    let host = match url.port() {
        Some(port) => format!("{host_str}:{port}"),
        None => host_str.to_owned(),
    };
    let scheme = url.scheme().to_owned();
    let origin = format!("{scheme}://{host}");
    Some(NormalizedOrigin {
        scheme,
        host,
        origin,
    })
}

fn parse_credential_password(stdout: &[u8]) -> Result<Option<String>, String> {
    let text = std::str::from_utf8(stdout).map_err(|_| INVALID_HELPER_TOKEN.to_owned())?;
    let mut password: Option<&str> = None;
    for raw_line in text.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("password=") {
            if password.is_some() {
                return Err(INVALID_HELPER_TOKEN.into());
            }
            password = Some(value);
        }
    }
    match password {
        None => Ok(None),
        Some(value) if is_valid_token(value) => Ok(Some(value.to_owned())),
        Some(_) => Err(INVALID_HELPER_TOKEN.into()),
    }
}

fn git_credential_r2ware_token(origin: &str, mode: TokenMode) -> Result<Option<String>, String> {
    let Some(normalized) = normalize_origin(origin) else {
        return Ok(None);
    };
    if mode == TokenMode::ReadOnly {
        let status = match Command::new(GIT_CREDENTIAL_HELPER)
            .env_remove("R2WARE_PUBLISH_INTENT")
            .args(["whoami", "--json", &normalized.origin])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) => status,
            Err(_) => return Ok(None),
        };
        if !status.success() {
            return Ok(None);
        }
    }
    let mut child = match Command::new(GIT_CREDENTIAL_HELPER)
        .env_remove("R2WARE_PUBLISH_INTENT")
        .arg("get")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(match mode {
            TokenMode::Interactive => Stdio::inherit(),
            TokenMode::ReadOnly => Stdio::null(),
        })
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return Ok(None),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let payload = format!("protocol={}\nhost={}\n\n", normalized.scheme, normalized.host);
        let _ = stdin.write_all(payload.as_bytes());
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(_) => return Ok(None),
    };
    if !output.status.success() {
        return Ok(None);
    }
    parse_credential_password(&output.stdout)
}

/// An approval belongs to the existing Git session. Never fall back to an
/// interactive login or silently override a configured higher-priority key.
pub(crate) fn approved_token(api_key_env: Option<&str>, origin: &str) -> Result<String, String> {
    if api_key_env.is_some()
        || std::env::var_os("DASH_API_TOKEN").is_some()
        || load()?.api_key.is_some()
    {
        return Err("One-time publication requires the approved Git session. Remove api_key_env, DASH_API_TOKEN and the Dash credentials file API key before retrying.".into());
    }
    git_credential_r2ware_token(origin, TokenMode::ReadOnly)?
        .ok_or_else(|| "Approved Git session unavailable. Sign in again and confirm a fresh pfly publish plan.".into())
}

/// Resolve an optional Dash token for `origin`, returning `Ok(None)` when unauthenticated.
///
/// Precedence:
/// 1. Explicit `api_key_env` (required; never falls back).
/// 2. `DASH_API_TOKEN` environment variable.
/// 3. `api_key` in `~/.config/dash/credentials.toml`.
/// 4. `git-credential-r2ware` fallback (guarded by `whoami --json` in `ReadOnly` mode).
pub fn optional_token_for_origin(
    api_key_env: Option<&str>,
    origin: &str,
    mode: TokenMode,
) -> Result<Option<String>, String> {
    if let Some(name) = api_key_env {
        if name == "R2WARE_PUBLISH_INTENT" {
            return Err("A publication intent cannot be used as an API key".into());
        }
        let mut bytes = name.bytes();
        if !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err("invalid api_key_env: expected an environment variable name".into());
        }
        let value = std::env::var(name).map_err(|_| {
            format!("Dash API key required: environment variable {name} must be set to a valid Unicode token")
        })?;
        return if is_valid_token(&value) {
            Ok(Some(value))
        } else {
            Err(format!(
                "Dash API key required: environment variable {name} must contain a nonempty ASCII token of at most 8192 bytes"
            ))
        };
    }

    match std::env::var("DASH_API_TOKEN") {
        Ok(value) => {
            return if is_valid_token(&value) {
                Ok(Some(value))
            } else {
                Err("Dash API key required: DASH_API_TOKEN must contain a nonempty ASCII token of at most 8192 bytes".into())
            };
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("DASH_API_TOKEN must be valid Unicode".into());
        }
        Err(std::env::VarError::NotPresent) => {}
    }

    if let Some(value) = load().map_err(str::to_owned)?.api_key {
        return if is_valid_token(&value) {
            Ok(Some(value))
        } else {
            Err("Dash API key required: api_key in ~/.config/dash/credentials.toml must contain a nonempty ASCII token of at most 8192 bytes".into())
        };
    }

    git_credential_r2ware_token(origin, mode)
}

/// Resolve a required Dash token for `origin` using the configured precedence.
pub fn token_for_origin(
    api_key_env: Option<&str>,
    origin: &str,
    mode: TokenMode,
) -> Result<String, String> {
    optional_token_for_origin(api_key_env, origin, mode)?.ok_or_else(|| {
        "Dash API key required: set api_key in ~/.config/dash/credentials.toml, DASH_API_TOKEN, or sign in with git-credential-r2ware"
            .into()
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

    #[test]
    fn normalizes_origin_for_git_credential_helper() {
        assert_eq!(
            normalize_origin("https://r2ware.dev/api/v1/"),
            Some(NormalizedOrigin {
                scheme: "https".into(),
                host: "r2ware.dev".into(),
                origin: "https://r2ware.dev".into(),
            })
        );
        assert_eq!(
            normalize_origin("https://r2ware.dev:8443/api/v1"),
            Some(NormalizedOrigin {
                scheme: "https".into(),
                host: "r2ware.dev:8443".into(),
                origin: "https://r2ware.dev:8443".into(),
            })
        );
        assert_eq!(
            normalize_origin("http://127.0.0.1:4321"),
            Some(NormalizedOrigin {
                scheme: "http".into(),
                host: "127.0.0.1:4321".into(),
                origin: "http://127.0.0.1:4321".into(),
            })
        );
        for bad in [
            "http://remote.example",
            "https://user:pass@r2ware.dev",
            "https://r2ware.dev/v0",
            "https://r2ware.dev/api/v2",
            "https://r2ware.dev/?x=1",
            "not-a-url",
        ] {
            assert_eq!(normalize_origin(bad), None, "{bad}");
        }
    }

    #[test]
    fn parses_and_validates_git_credential_password_without_leaking_secret() {
        assert_eq!(
            parse_credential_password(b"protocol=https\nhost=r2ware.dev\nusername=u\npassword=secret-token\n\n").unwrap(),
            Some("secret-token".into())
        );
        assert_eq!(
            parse_credential_password(b"protocol=https\r\nhost=r2ware.dev\r\npassword=win-token\r\n\r\n").unwrap(),
            Some("win-token".into())
        );
        assert_eq!(
            parse_credential_password(b"protocol=https\nhost=r2ware.dev\n\n").unwrap(),
            None
        );
        let too_long = format!("password={}\n", "a".repeat(8193));
        for bad in [
            b"password=\n".as_slice(),
            b"password=has space\n".as_slice(),
            b"password=secret\tbad\n".as_slice(),
            b"password=one\npassword=two\n".as_slice(),
            too_long.as_bytes(),
            b"password=\xffsecret\n".as_slice(),
        ] {
            let err = parse_credential_password(bad).unwrap_err();
            assert_eq!(err, INVALID_HELPER_TOKEN);
            assert!(!err.contains("secret"));
            assert!(!err.contains("has space"));
        }
    }
}
