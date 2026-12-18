//! Takeoff API tokens and origin-specific Git credentials.
use std::{
    io::Write,
    process::{Command, Stdio},
};

const TOKEN_ENV: &str = "TAKEOFF_API_TOKEN";
const INVALID_HELPER_TOKEN: &str = "Git credential helper returned an invalid token";

/// A target selects a credential source without putting any secrets in the project.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum CredentialSource {
    #[default]
    Global,
    Environment(String),
    Helper(GitHelper),
}

/// Allow only a Git credential helper executable name on PATH. Project files
/// must not be able to supply paths, shell commands or extra arguments.
#[derive(Debug, PartialEq, Eq)]
pub struct GitHelper(String);

impl TryFrom<String> for GitHelper {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = value.strip_prefix("git-credential-").is_some_and(|name| {
            name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
        if !valid {
            return Err("invalid credential_helper in project.toml. Use a git-credential-<name> executable without a path or arguments");
        }
        Ok(Self(value))
    }
}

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
    let valid_path =
        matches!(url.path(), "" | "/") || url.path().trim_end_matches('/') == "/api/v1";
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

fn git_credential_token(
    helper: &GitHelper,
    origin: &str,
    mode: TokenMode,
) -> Result<Option<String>, String> {
    let Some(normalized) = normalize_origin(origin) else {
        return Ok(None);
    };
    let command = || {
        let mut cmd = Command::new(&helper.0);
        cmd.env_remove("R2WARE_PUBLISH_INTENT")
            .env_remove(TOKEN_ENV);
        cmd
    };
    let launch_error = |_| "Cannot run the configured Git credential helper. Check your PATH.";
    if mode == TokenMode::ReadOnly {
        let status = command()
            .args(["whoami", "--json", &normalized.origin])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(launch_error)?;
        if !status.success() {
            return Ok(None);
        }
    }
    let mut child = command()
        .arg("get")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(match mode {
            TokenMode::Interactive => Stdio::inherit(),
            TokenMode::ReadOnly => Stdio::null(),
        })
        .spawn()
        .map_err(launch_error)?;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = format!(
            "protocol={}\nhost={}\n\n",
            normalized.scheme, normalized.host
        );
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
pub(crate) fn approved_token(source: &CredentialSource, origin: &str) -> Result<String, String> {
    if matches!(source, CredentialSource::Environment(_)) || std::env::var_os(TOKEN_ENV).is_some() {
        return Err("One-time publication requires the approved Git session. Remove api_key_env and unset TAKEOFF_API_TOKEN before retrying.".into());
    }
    let CredentialSource::Helper(helper) = source else {
        return Err("One-time publication requires the approved Git session. Configure credential_helper on the selected target in project.toml.".into());
    };
    git_credential_token(helper, origin, TokenMode::ReadOnly)?.ok_or_else(|| {
        "Approved Git session unavailable. Sign in again and confirm a fresh pfly publish plan."
            .into()
    })
}

/// Resolve only the selected source. Never retry with a different identity.
pub fn optional_token_for_origin(
    source: &CredentialSource,
    origin: &str,
    mode: TokenMode,
) -> Result<Option<String>, String> {
    let name = match source {
        CredentialSource::Helper(helper) => return git_credential_token(helper, origin, mode),
        CredentialSource::Environment(name) => name.as_str(),
        CredentialSource::Global => TOKEN_ENV,
    };
    if name.eq_ignore_ascii_case("R2WARE_PUBLISH_INTENT") {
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
    match std::env::var(name) {
        Ok(value) if is_valid_token(&value) => Ok(Some(value)),
        Ok(_) => Err(format!(
            "{name} must contain 1 to 8192 printable ASCII characters without spaces"
        )),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} must be valid Unicode")),
        Err(std::env::VarError::NotPresent)
            if matches!(source, CredentialSource::Environment(_)) =>
        {
            Err(format!("Takeoff API token required. Set {name}."))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
    }
}

/// Resolve a required Takeoff token for the selected service.
pub fn token_for_origin(
    source: &CredentialSource,
    origin: &str,
    mode: TokenMode,
) -> Result<String, String> {
    optional_token_for_origin(source, origin, mode)?.ok_or_else(|| {
        match source {
            CredentialSource::Helper(_) => "No token available from credential_helper. Check your sign-in for this server.",
            _ => "Set TAKEOFF_API_TOKEN or configure credential_helper on the target in project.toml.",
        }.into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            parse_credential_password(
                b"protocol=https\nhost=r2ware.dev\nusername=u\npassword=secret-token\n\n"
            )
            .unwrap(),
            Some("secret-token".into())
        );
        assert_eq!(
            parse_credential_password(
                b"protocol=https\r\nhost=r2ware.dev\r\npassword=win-token\r\n\r\n"
            )
            .unwrap(),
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
