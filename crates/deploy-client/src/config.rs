use clap::Args;
use deploy_client::PushOptions;
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[cfg(test)]
const DEFAULT_DASH_URL: &str = "https://r2ware.dev";

#[derive(Args, Default)]
pub(super) struct PushArgs {
    /// Source directory; overrides tool.takeoff.directory (default ./_site)
    #[arg(value_name = "DIRECTORY")]
    pub positional_directory: Option<PathBuf>,
    /// Source directory; alternative to positional DIRECTORY (default ./_site)
    #[arg(
        long,
        value_name = "DIRECTORY",
        conflicts_with = "positional_directory"
    )]
    pub directory: Option<PathBuf>,
    /// Dash root or API URL (default: Dash credentials file, then https://r2ware.dev)
    #[arg(long)]
    pub url: Option<String>,
    /// Existing Dash website slug (default: current working-directory basename)
    #[arg(long)]
    pub site: Option<String>,
    /// Publishing target (defaults to live after config resolution)
    #[arg(long)]
    pub target: Option<String>,
    /// Literal relative-path prefix; repeat to replace the list (default assets/)
    #[arg(long)]
    pub cdn_prefix: Vec<String>,
    /// Disable CDN assets, overriding the configured or default prefix list
    #[arg(long, conflicts_with = "cdn_prefix")]
    pub no_cdn: bool,
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..))]
    pub concurrency: u32,
    /// Compare with Dash without creating a deployment or upload capabilities
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Default, Deserialize)]
struct Project {
    #[serde(default, deserialize_with = "deserialize_table")]
    tool: ProjectTools,
}
#[derive(Default, Deserialize)]
struct ProjectTools {
    #[serde(default, deserialize_with = "deserialize_table")]
    takeoff: TakeoffConfig,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeoffConfig {
    url: Option<String>,
    site: Option<String>,
    target: Option<String>,
    directory: Option<PathBuf>,
    cdn_prefixes: Option<Vec<String>>,
}

// Serde's derived structs also accept sequences; these namespaces must be TOML tables.
fn deserialize_table<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct TableVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for TableVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a TOML table")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(TableVisitor(std::marker::PhantomData))
}

#[derive(Args, Default)]
pub(super) struct ConnectionArgs {
    /// Dash root or API URL (default: Dash credentials file, then https://r2ware.dev)
    #[arg(long)]
    pub url: Option<String>,
    /// Existing Dash website slug (default: current working-directory basename)
    #[arg(long)]
    pub site: Option<String>,
    /// Publishing target (default live)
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
        self.resolve_with(cwd, load_project(cwd)?.tool.takeoff)
    }

    fn resolve_with(self, cwd: &Path, config: TakeoffConfig) -> Result<Connection, String> {
        let site = match self.site.or(config.site) {
            Some(site) => site,
            None => cwd
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("cannot infer site from working directory; use --site")?
                .to_owned(),
        };
        deploy_core::validate_site(&site)
            .map_err(|_| "invalid site slug; use --site with a valid website slug")?;
        Ok(Connection {
            url: match self.url.or(config.url) {
                Some(url) => url,
                None => deploy_client::credentials::default_url().map_err(str::to_owned)?,
            },
            site,
            target: self
                .target
                .or(config.target)
                .unwrap_or_else(|| "live".into()),
        })
    }
}
fn load_project(cwd: &Path) -> Result<Project, String> {
    match std::fs::read_to_string(cwd.join("project.toml")) {
        Ok(text) => toml::from_str(&text).map_err(|_| {
            "invalid project.toml: expected supported [tool.takeoff] fields".to_owned()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Project::default()),
        Err(_) => Err("cannot read project.toml".into()),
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
        let mut config = load_project(cwd)?.tool.takeoff;
        let directory = self
            .directory
            .or(self.positional_directory)
            .or(config.directory.take())
            .unwrap_or_else(|| PathBuf::from("./_site"));
        if directory.as_os_str().is_empty() {
            return Err("source directory must not be empty".into());
        }
        let cdn_prefixes = if self.no_cdn {
            Vec::new()
        } else if self.cdn_prefix.is_empty() {
            config
                .cdn_prefixes
                .take()
                .unwrap_or_else(|| vec!["assets/".into()])
        } else {
            self.cdn_prefix
        };
        let connection = ConnectionArgs {
            url: self.url,
            site: self.site,
            target: self.target,
        }
        .resolve_with(cwd, config)?;
        Ok(Resolved {
            directory: cwd.join(directory),
            url: connection.url,
            options: PushOptions {
                site: connection.site,
                target: connection.target,
                cdn_prefixes,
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
    fn project() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project-name");
        std::fs::create_dir(&cwd).unwrap();
        (root, cwd)
    }

    #[test]
    fn no_config_uses_project_defaults_for_push_and_connection() {
        let (_root, cwd) = project();
        let resolved = args(&[]).resolve(&cwd).unwrap();
        assert_eq!(resolved.directory, cwd.join("./_site"));
        assert_eq!(resolved.url, DEFAULT_DASH_URL);
        assert_eq!(resolved.options.site, "project-name");
        assert_eq!(resolved.options.target, "live");
        assert_eq!(resolved.options.cdn_prefixes, ["assets/"]);
        let connection = ConnectionArgs::default().resolve(&cwd).unwrap();
        assert_eq!(connection.url, resolved.url);
        assert_eq!(connection.site, resolved.options.site);
        assert_eq!(connection.target, resolved.options.target);
    }

    #[test]
    fn shared_project_without_takeoff_settings_uses_defaults() {
        let (_root, cwd) = project();
        for text in [
            "",
            "name = 'shared-project'\nversion = 42\n",
            "[project]\nname = 'shared-project'\n",
            "[tool]\n",
            "[tool]\nother = 'not-takeoff-settings'\n",
            "[tool.other]\nurl = 42\nunknown = { nested = [true, 'anything'] }\n",
            "[deploy]\nsite = 'not-a-takeoff-config'\n",
        ] {
            std::fs::write(cwd.join("project.toml"), text).unwrap();
            let resolved = args(&[]).resolve(&cwd).unwrap();
            assert_eq!(resolved.directory, cwd.join("./_site"));
            assert_eq!(resolved.url, DEFAULT_DASH_URL);
            assert_eq!(resolved.options.site, "project-name");
            assert_eq!(resolved.options.target, "live");
            assert_eq!(resolved.options.cdn_prefixes, ["assets/"]);
            let connection = ConnectionArgs::default().resolve(&cwd).unwrap();
            assert_eq!(connection.url, resolved.url);
            assert_eq!(connection.site, resolved.options.site);
            assert_eq!(connection.target, resolved.options.target);
        }
    }

    #[test]
    fn legacy_filename_is_never_read_or_used_as_fallback() {
        let (_root, cwd) = project();
        for legacy in [
            "[deploy]\nsite = 'legacy'\nurl = 'https://legacy.example'\n",
            "[tool.takeoff]\nsite = 'legacy'\n",
            "not valid TOML = [",
        ] {
            std::fs::write(cwd.join("deploy.toml"), legacy).unwrap();
            assert_eq!(
                args(&[]).resolve(&cwd).unwrap().options.site,
                "project-name"
            );
            assert_eq!(
                ConnectionArgs::default().resolve(&cwd).unwrap().url,
                DEFAULT_DASH_URL
            );
        }
        for text in [
            "[tool.other]\nsite = 'other'\n",
            "[tool.takeoff]\ntarget = 'preview'\n",
        ] {
            std::fs::write(cwd.join("project.toml"), text).unwrap();
            let resolved = args(&[]).resolve(&cwd).unwrap();
            assert_eq!(resolved.options.site, "project-name");
            assert_eq!(resolved.url, DEFAULT_DASH_URL);
            assert_eq!(
                ConnectionArgs::default().resolve(&cwd).unwrap().site,
                "project-name"
            );
        }
    }

    #[test]
    fn partial_configs_override_only_present_fields() {
        let (_root, cwd) = project();
        for text in [
            "[tool.takeoff]\n",
            "[tool.takeoff]\ntarget = 'preview'\n",
            "[tool.takeoff]\ndirectory = 'generated'\n",
            "[tool.takeoff]\nurl = 'https://dash.dev.example'\n",
            "[tool.takeoff]\nsite = 'configured'\n",
            "[tool.takeoff]\ncdn_prefixes = ['media/']\n",
        ] {
            std::fs::write(cwd.join("project.toml"), text).unwrap();
            let configured = toml::from_str::<Project>(text).unwrap().tool.takeoff;
            let resolved = args(&[]).resolve(&cwd).unwrap();
            assert_eq!(
                resolved.url,
                configured.url.as_deref().unwrap_or(DEFAULT_DASH_URL)
            );
            assert_eq!(
                resolved.options.site,
                configured.site.as_deref().unwrap_or("project-name")
            );
            assert_eq!(
                resolved.options.target,
                configured.target.as_deref().unwrap_or("live")
            );
            assert_eq!(
                resolved.directory,
                cwd.join(configured.directory.unwrap_or_else(|| "./_site".into()))
            );
            assert_eq!(
                resolved.options.cdn_prefixes,
                configured
                    .cdn_prefixes
                    .unwrap_or_else(|| vec!["assets/".into()])
            );
            let connection = ConnectionArgs::default().resolve(&cwd).unwrap();
            assert_eq!(connection.url, resolved.url);
            assert_eq!(connection.site, resolved.options.site);
            assert_eq!(connection.target, resolved.options.target);
        }
    }
    #[test]
    fn url_precedence_is_explicit_then_project_then_builtin() {
        for (configured, explicit, expected) in [
            (None, None, "https://r2ware.dev"),
            (
                Some("https://project.example"),
                None,
                "https://project.example",
            ),
            (
                Some("https://project.example"),
                Some("https://cli.example"),
                "https://cli.example",
            ),
            (
                None,
                Some("http://127.0.0.1:8788/v0"),
                "http://127.0.0.1:8788/v0",
            ),
            (Some(""), None, ""),
            (Some("https://project.example"), Some(""), ""),
        ] {
            let dir = tempfile::tempdir().unwrap();
            if let Some(url) = configured {
                std::fs::write(
                    dir.path().join("project.toml"),
                    format!("[tool.takeoff]\nurl = {url:?}\n"),
                )
                .unwrap();
            }
            let mut push = args(&[".", "--site", "example"]);
            push.url = explicit.map(str::to_owned);
            assert_eq!(push.resolve(dir.path()).unwrap().url, expected);
            let connection = ConnectionArgs {
                url: explicit.map(str::to_owned),
                site: Some("example".into()),
                target: None,
            };
            assert_eq!(connection.resolve(dir.path()).unwrap().url, expected);
        }
    }
    #[test]
    fn config_defaults_and_explicit_overrides() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("project.toml"),
            r#"
name = "shared-project"
version = 42

[project]
description = "metadata owned by another tool"

[tool]
other = ["arbitrary", { site = false }]

[tool.formatter]
url = 42
unknown = { nested = true }

[tool.takeoff]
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
    fn no_ancestor_discovery_uses_cwd_basename() {
        let (_root, cwd) = project();
        std::fs::write(
            cwd.parent().unwrap().join("project.toml"),
            "[tool.takeoff]\nsite = 'parent'\ntarget = 'preview'\ndirectory = 'parent-output'\ncdn_prefixes = []\n",
        )
        .unwrap();
        let resolved = args(&[]).resolve(&cwd).unwrap();
        assert_eq!(resolved.options.site, "project-name");
        assert_eq!(resolved.options.target, "live");
        assert_eq!(resolved.options.cdn_prefixes, ["assets/"]);
        assert_eq!(resolved.directory, cwd.join("./_site"));
        assert_eq!(
            ConnectionArgs::default().resolve(&cwd).unwrap().site,
            "project-name"
        );
    }

    #[test]
    fn source_path_does_not_choose_site_or_config() {
        let (_root, cwd) = project();
        let output = cwd.join("different-site");
        std::fs::create_dir(&output).unwrap();
        std::fs::write(
            output.join("project.toml"),
            "[tool.takeoff]\nsite = 'output'\n",
        )
        .unwrap();
        for values in [
            vec!["different-site"],
            vec!["--directory", "different-site"],
        ] {
            let resolved = args(&values).resolve(&cwd).unwrap();
            assert_eq!(resolved.directory, output);
            assert_eq!(resolved.options.site, "project-name");
        }
    }

    #[test]
    fn directory_flag_and_positional_override_config() {
        let (_root, cwd) = project();
        std::fs::write(
            cwd.join("project.toml"),
            "[tool.takeoff]\ndirectory = 'configured'\n",
        )
        .unwrap();
        for values in [vec!["explicit"], vec!["--directory", "explicit"]] {
            assert_eq!(
                args(&values).resolve(&cwd).unwrap().directory,
                cwd.join("explicit")
            );
        }
    }

    #[test]
    fn cdn_empty_config_and_no_cdn_disable_defaults() {
        let (_root, cwd) = project();
        assert!(args(&["--no-cdn"])
            .resolve(&cwd)
            .unwrap()
            .options
            .cdn_prefixes
            .is_empty());
        for prefixes in ["[]", "['configured/']"] {
            std::fs::write(
                cwd.join("project.toml"),
                format!("[tool.takeoff]\ncdn_prefixes = {prefixes}\n"),
            )
            .unwrap();
            let configured = args(&[]).resolve(&cwd).unwrap();
            assert_eq!(configured.options.cdn_prefixes.is_empty(), prefixes == "[]");
            assert!(args(&["--no-cdn"])
                .resolve(&cwd)
                .unwrap()
                .options
                .cdn_prefixes
                .is_empty());
            assert_eq!(
                args(&["--cdn-prefix", "one/", "--cdn-prefix", "two/"])
                    .resolve(&cwd)
                    .unwrap()
                    .options
                    .cdn_prefixes,
                ["one/", "two/"]
            );
        }
    }

    #[test]
    fn invalid_cwd_site_requires_explicit_valid_slug() {
        let root = tempfile::tempdir().unwrap();
        for basename in ["Uppercase", "has space", "-leading", "trailing."] {
            let cwd = root.path().join(basename);
            std::fs::create_dir(&cwd).unwrap();
            assert!(args(&[]).resolve(&cwd).err().unwrap().contains("--site"));
            assert!(ConnectionArgs::default().resolve(&cwd).is_err());
            assert_eq!(
                args(&["--site", "valid-site"])
                    .resolve(&cwd)
                    .unwrap()
                    .options
                    .site,
                "valid-site"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_cwd_requires_explicit_site() {
        use std::os::unix::ffi::OsStringExt;

        let root = tempfile::tempdir().unwrap();
        let cwd = root
            .path()
            .join(std::ffi::OsString::from_vec(vec![b'a', 0xff]));
        std::fs::create_dir(&cwd).unwrap();
        assert!(args(&[]).resolve(&cwd).is_err());
        assert!(ConnectionArgs::default().resolve(&cwd).is_err());
        assert_eq!(
            args(&["--site", "explicit"])
                .resolve(&cwd)
                .unwrap()
                .options
                .site,
            "explicit"
        );
    }

    #[test]
    fn explicit_empty_values_do_not_fall_back() {
        let (_root, cwd) = project();
        for text in [
            "[tool.takeoff]\nsite = ''\n",
            "[tool.takeoff]\ndirectory = ''\n",
        ] {
            std::fs::write(cwd.join("project.toml"), text).unwrap();
            assert!(args(&[]).resolve(&cwd).is_err());
            assert!(args(&["--site", "valid", "--directory", "output"])
                .resolve(&cwd)
                .is_ok());
        }
        std::fs::write(
            cwd.join("project.toml"),
            "[tool.takeoff]\nsite = 'configured'\n",
        )
        .unwrap();
        let connection = ConnectionArgs {
            site: Some(String::new()),
            ..ConnectionArgs::default()
        };
        assert!(connection.resolve(&cwd).is_err());
        assert!(args(&["--site", ""]).resolve(&cwd).is_err());
        for values in [vec!["--directory", ""], vec![""]] {
            let result = Cli::try_parse_from(std::iter::once("push").chain(values))
                .map(|cli| cli.args.resolve(&cwd));
            assert!(!matches!(result, Ok(Ok(_))));
        }
    }

    #[test]
    fn missing_source_is_reported_by_scan_not_config_resolution() {
        use std::error::Error;

        let (_root, cwd) = project();
        let resolved = args(&[]).resolve(&cwd).unwrap();
        let error =
            deploy_client::dry_run_directory(&resolved.directory, &resolved.url, &resolved.options)
                .unwrap_err();
        assert_eq!(
            error
                .source()
                .unwrap()
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }
    #[test]
    fn inspection_uses_connection_config_without_source_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("project.toml"),
            "[tool.takeoff]\nurl = 'https://configured.example'\nsite = 'configured'\ntarget = 'preview'\n").unwrap();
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
            "[tool.takeoff",
            "tool = 'secret-value'",
            "tool = []",
            "[tool]\ntakeoff = []",
            "[tool]\ntakeoff = [[], [], [], [], []]",
            "[tool]\ntakeoff = 'secret-value'",
            "[[tool]]\ntakeoff = { site = 'secret-value' }",
            "[[tool.takeoff]]\nsite = 'secret-value'",
            "[tool.takeoff]\nurl = ['secret-value']",
            "[tool.takeoff]\nsite = 42",
            "[tool.takeoff]\ntarget = { secret = 'secret-value' }",
            "[tool.takeoff]\ndirectory = false",
            "[tool.takeoff]\nDASH_API_TOKEN = 'secret-value'",
            "[tool.takeoff]\ntoken = 'secret-value'",
            "[tool.takeoff]\ncdn_prefixes = 'secret-value'",
            "[tool.takeoff]\ncdn_prefixes = ['assets/', 42]",
            "[tool.takeoff]\nsite = 'secret-value'\nsite = 'duplicate'",
        ] {
            std::fs::write(dir.path().join("project.toml"), text).unwrap();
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
            assert_eq!(
                error,
                "invalid project.toml: expected supported [tool.takeoff] fields"
            );
            assert_eq!(
                ConnectionArgs::default().resolve(dir.path()).err().unwrap(),
                error
            );
        }
    }
}
