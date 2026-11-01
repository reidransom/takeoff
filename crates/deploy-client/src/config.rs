use clap::Args;
use deploy_client::PushOptions;
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Args, Default)]
pub(super) struct PushArgs {
    /// Source directory; overrides deploy.directory in ./deploy.toml
    pub directory: Option<PathBuf>,
    /// Dash root URL, or an explicit private /v0 staging URL
    #[arg(long)]
    pub url: Option<String>,
    /// Existing Dash website slug
    #[arg(long)]
    pub site: Option<String>,
    /// Publishing target (defaults to live after config resolution)
    #[arg(long)]
    pub target: Option<String>,
    /// Literal relative-path prefix; explicit values replace the configured list
    #[arg(long)]
    pub cdn_prefix: Vec<String>,
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..))]
    pub concurrency: u32,
    /// Compare with Dash without creating a deployment or upload capabilities
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    #[serde(default)]
    deploy: Deploy,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Deploy {
    url: Option<String>,
    site: Option<String>,
    target: Option<String>,
    directory: Option<PathBuf>,
    cdn_prefixes: Option<Vec<String>>,
}

#[derive(Args, Default)]
pub(super) struct ConnectionArgs {
    #[arg(long)]
    pub url: Option<String>,
    #[arg(long)]
    pub site: Option<String>,
    #[arg(long)]
    pub target: Option<String>,
}
pub(super) struct Connection {
    pub url: String,
    pub site: String,
    pub target: String,
}
impl ConnectionArgs {
    pub fn resolve(self, cwd: &Path) -> Result<Connection, String> {
        let deploy = load_project(cwd)?.deploy;
        Ok(Connection {
            url: self
                .url
                .or(deploy.url)
                .ok_or("URL is required (--url or deploy.url)")?,
            site: self
                .site
                .or(deploy.site)
                .ok_or("site is required (--site or deploy.site)")?,
            target: self
                .target
                .or(deploy.target)
                .unwrap_or_else(|| "live".into()),
        })
    }
}
fn load_project(cwd: &Path) -> Result<Project, String> {
    match std::fs::read_to_string(cwd.join("deploy.toml")) {
        Ok(text) => toml::from_str(&text)
            .map_err(|_| "invalid deploy.toml: expected only supported [deploy] fields".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Project::default()),
        Err(_) => Err("cannot read deploy.toml".into()),
    }
}

pub(super) struct Resolved {
    pub directory: PathBuf,
    pub url: String,
    pub options: PushOptions,
    pub dry_run: bool,
}
impl PushArgs {
    pub fn resolve(self, cwd: &Path) -> Result<Resolved, String> {
        let deploy = load_project(cwd)?.deploy;
        let directory = self
            .directory
            .or(deploy.directory)
            .ok_or("source directory is required (DIRECTORY or deploy.directory)")?;
        if directory.as_os_str().is_empty() {
            return Err("source directory must not be empty".into());
        }
        Ok(Resolved {
            directory: cwd.join(directory),
            url: self
                .url
                .or(deploy.url)
                .ok_or("URL is required (--url or deploy.url)")?,
            options: PushOptions {
                site: self
                    .site
                    .or(deploy.site)
                    .ok_or("site is required (--site or deploy.site)")?,
                target: self
                    .target
                    .or(deploy.target)
                    .unwrap_or_else(|| "live".into()),
                cdn_prefixes: if self.cdn_prefix.is_empty() {
                    deploy.cdn_prefixes.unwrap_or_default()
                } else {
                    self.cdn_prefix
                },
                concurrency: self.concurrency as usize,
            },
            dry_run: self.dry_run,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: PushArgs,
    }
    fn args(values: &[&str]) -> PushArgs {
        Cli::try_parse_from(std::iter::once("push").chain(values.iter().copied()))
            .unwrap()
            .args
    }
    #[test]
    fn config_defaults_and_explicit_overrides() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("deploy.toml"),
            r#"
[deploy]
url = "https://configured.example"
site = "configured"
target = "preview"
directory = "output"
cdn_prefixes = ["assets/", "media/"]
"#,
        )
        .unwrap();
        let resolved = args(&[]).resolve(dir.path()).unwrap();
        assert_eq!(resolved.directory, dir.path().join("output"));
        assert_eq!(resolved.url, "https://configured.example");
        assert_eq!(resolved.options.site, "configured");
        assert_eq!(resolved.options.target, "preview");
        assert_eq!(resolved.options.cdn_prefixes, ["assets/", "media/"]);
        assert_eq!(resolved.options.concurrency, 4);
        let overridden = args(&[
            "other",
            "--url",
            "http://127.0.0.1/v0",
            "--site",
            "other",
            "--target",
            "live",
            "--cdn-prefix",
            "new/",
            "--cdn-prefix",
            "another/",
        ])
        .resolve(dir.path())
        .unwrap();
        assert_eq!(overridden.directory, dir.path().join("other"));
        assert_eq!(overridden.url, "http://127.0.0.1/v0");
        assert_eq!(overridden.options.site, "other");
        assert_eq!(overridden.options.target, "live");
        assert_eq!(overridden.options.cdn_prefixes, ["new/", "another/"]);
    }
    #[test]
    fn no_ancestor_discovery_and_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("deploy.toml"),
            "[deploy]\nsite = 'parent'\n",
        )
        .unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let resolved = args(&[
            ".",
            "--url",
            "https://explicit.example",
            "--site",
            "explicit",
        ])
        .resolve(&child)
        .unwrap();
        assert_eq!(resolved.options.site, "explicit");
        assert_eq!(resolved.options.target, "live");
        assert!(resolved.options.cdn_prefixes.is_empty());
        for values in [
            vec![],
            vec!["."],
            vec![".", "--url", "https://explicit.example"],
        ] {
            assert!(args(&values).resolve(&child).is_err());
        }
    }
    #[test]
    fn inspection_uses_connection_config_without_source_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("deploy.toml"),
            "[deploy]\nurl = 'https://configured.example'\nsite = 'configured'\ntarget = 'preview'\n").unwrap();
        let configured = ConnectionArgs::default().resolve(dir.path()).unwrap();
        assert_eq!(configured.site, "configured");
        assert_eq!(configured.target, "preview");
        let explicit = ConnectionArgs {
            url: Some("https://explicit.example".into()),
            site: Some("explicit".into()),
            target: Some("live".into()),
        }
        .resolve(dir.path())
        .unwrap();
        assert_eq!(explicit.url, "https://explicit.example");
        assert_eq!(explicit.site, "explicit");
        assert_eq!(explicit.target, "live");
    }
    #[test]
    fn invalid_config_never_echoes_values() {
        let dir = tempfile::tempdir().unwrap();
        for text in [
            "[deploy",
            "[deploy]\nsite = 42",
            "[deploy]\nDASH_API_TOKEN = 'secret-value'",
            "[deploy]\ntoken = 'secret-value'",
            "[deploy]\ncdn_prefixes = 'assets/'",
        ] {
            std::fs::write(dir.path().join("deploy.toml"), text).unwrap();
            let error = args(&[
                ".",
                "--url",
                "https://explicit.example",
                "--site",
                "explicit",
            ])
            .resolve(dir.path())
            .err()
            .unwrap();
            assert!(!error.contains("secret-value"));
            assert!(error.contains("invalid deploy.toml"));
        }
    }
}
