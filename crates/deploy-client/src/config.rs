mod targets;
pub(super) use targets::TargetCommand;

use clap::Args;
use deploy_client::{credentials::CredentialSource, PushOptions};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const DEFAULT_URL: &str = "https://r2ware.dev";

#[derive(Args, Default)]
pub(super) struct TransferArgs {
    /// Configured target name or source directory (use ./NAME to force a path)
    #[arg(value_name = "TARGET_OR_DIRECTORY")]
    pub positional: Option<PathBuf>,
    /// Source directory override (default ./_site)
    #[arg(long, value_name = "DIRECTORY")]
    pub directory: Option<PathBuf>,
    #[command(flatten)]
    pub connection: ConnectionArgs,
    /// Repeat to replace the list of relative path prefixes (default assets/)
    #[arg(long)]
    pub cdn_prefix: Vec<String>,
    /// Disable CDN assets, overriding the configured or default prefix list
    #[arg(long, conflicts_with = "cdn_prefix")]
    pub no_cdn: bool,
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..))]
    pub concurrency: u32,
    /// Compute CDN asset and multipart SHA-256 checksums
    #[arg(long)]
    pub checksum: bool,
    /// Print per-phase timing breakdown and Server-Timing headers to stderr
    #[arg(long)]
    pub timings: bool,
    /// Emit a single compact JSON object on success
    #[arg(long)]
    pub json: bool,
}

#[derive(Default, Deserialize)]
struct Project {
    #[serde(default, deserialize_with = "deserialize_table")]
    takeoff: BTreeMap<String, Target>,
    #[serde(default, deserialize_with = "deserialize_table")]
    tool: ProjectTools,
    #[serde(default)]
    cdnware: Option<Table<CdnwareConfig>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Target {
    Short(Destination),
    Expanded(Table<TakeoffConfig>),
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
struct Destination {
    origin: String,
    site: Option<String>,
}

impl TryFrom<String> for Destination {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        const INVALID: &str = "expected an HTTPS origin (HTTP allowed on loopback) optionally followed by one site slug";
        // Inspect the raw path before URL parsing can normalize away dot segments.
        let (scheme, rest) = value.split_once("://").ok_or(INVALID)?;
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            || authority.is_empty()
            || authority.ends_with(':')
            || value.contains(['@', '\\', '?', '#'])
            || value.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(INVALID);
        }
        let origin = deploy_client::credentials::service_origin(&format!("{scheme}://{authority}"))
            .ok_or(INVALID)?;
        let site = if path.is_empty() {
            None
        } else {
            let slug = path.strip_suffix('/').unwrap_or(path);
            deploy_core::validate_site(slug).map_err(|_| INVALID)?;
            Some(slug.to_owned())
        };
        Ok(Self { origin, site })
    }
}

#[derive(Default, Deserialize)]
struct ProjectTools {
    takeoff: Option<serde::de::IgnoredAny>,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeoffConfig {
    url: Option<String>,
    site: Option<String>,
    branch: Option<String>,
    directory: Option<PathBuf>,
    cdn_prefixes: Option<Vec<String>>,
    api_key_env: Option<String>,
    // Shared CDN hints are parsed for type checking, never used as provider policy.
    #[allow(dead_code)]
    cdn_base_url: Option<String>,
    #[allow(dead_code)]
    bucket_key_prefix: Option<String>,
}

// Parse the shared schema even though only dest affects the uploader.
#[allow(dead_code)]
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CdnwareConfig {
    #[serde(default, deserialize_with = "deserialize_asset_directory")]
    src: Option<String>,
    #[serde(default, deserialize_with = "deserialize_asset_directory")]
    dest: Option<String>,
    rev_include: Option<Vec<String>>,
    rev_exclude: Option<Vec<String>>,
    rewrite_extensions: Option<Vec<String>>,
    external_hosts: Option<Vec<String>>,
    google_fonts: Option<bool>,
}

fn deserialize_asset_directory<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use std::path::Component;

    let value = String::deserialize(deserializer)?;
    let mut normalized = String::new();
    for component in Path::new(&value).components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => {
                if !normalized.is_empty() {
                    normalized.push('/');
                }
                normalized.push_str(name.to_str().ok_or_else(|| {
                    serde::de::Error::custom("asset directory must be UTF-8")
                })?);
            }
            _ => return Err(serde::de::Error::custom("expected a relative asset directory")),
        }
    }
    deploy_core::validate_relative_path(&normalized).map_err(serde::de::Error::custom)?;
    Ok(Some(normalized))
}

struct Table<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Table<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_table(deserializer).map(Self)
    }
}

impl Project {
    fn select(mut self, target: Option<&str>) -> Result<TakeoffConfig, String> {
        let name = target.unwrap_or("default");
        match self.takeoff.remove(name) {
            Some(Target::Short(destination)) => Ok(TakeoffConfig {
                url: Some(destination.origin),
                site: destination.site,
                ..TakeoffConfig::default()
            }),
            Some(Target::Expanded(config)) => Ok(config.0),
            None if name == "default" => Ok(TakeoffConfig::default()),
            None => Err(format!(
                "unknown takeoff target {name:?}. Run takeoff target list to see configured targets"
            )),
        }
    }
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
pub(super) struct ArtifactConnectionArgs {
    /// Takeoff service origin or API URL (defaults to https://r2ware.dev)
    #[arg(long)]
    pub url: Option<String>,
    /// Named target in ./project.toml (defaults to "default")
    #[arg(long)]
    pub target: Option<String>,
    /// Read the API token from this variable, overriding api_key_env and TAKEOFF_API_TOKEN
    #[arg(long, value_name = "NAME")]
    pub api_key_env: Option<String>,
}

pub(super) struct ArtifactConnection {
    pub url: String,
    pub credentials: CredentialSource,
}

impl ArtifactConnectionArgs {
    pub fn resolve(self, cwd: &Path) -> Result<ArtifactConnection, String> {
        let config = load_project(cwd)?.select(self.target.as_deref())?;
        Ok(ArtifactConnection {
            url: self
                .url
                .or(config.url)
                .unwrap_or_else(|| DEFAULT_URL.into()),
            credentials: self
                .api_key_env
                .or(config.api_key_env)
                .map(CredentialSource::Environment)
                .unwrap_or_default(),
        })
    }
}

#[derive(Args, Default)]
pub(super) struct ConnectionArgs {
    /// Takeoff service origin or API URL (defaults to https://r2ware.dev)
    #[arg(long)]
    pub url: Option<String>,
    /// Override the target's website slug (defaults to the working directory name)
    #[arg(long)]
    pub site: Option<String>,
    /// Require the selected target's site to match this slug
    #[arg(long, value_name = "SLUG")]
    pub expect_site: Option<String>,
    /// Named target in ./project.toml (defaults to "default")
    #[arg(long)]
    pub target: Option<String>,
    /// Publication branch (required unless configured on the target or using site-status)
    #[arg(long)]
    pub branch: Option<String>,
    /// Read the API token from this variable, overriding api_key_env and TAKEOFF_API_TOKEN
    #[arg(long, value_name = "NAME")]
    pub api_key_env: Option<String>,
}

pub(super) struct Connection<Branch> {
    pub url: String,
    pub site: String,
    pub branch: Branch,
    pub credentials: CredentialSource,
    pub target: Option<String>,
}

impl Connection<Option<String>> {
    fn require_branch(self) -> Result<Connection<String>, String> {
        let branch = self.branch.ok_or(
            "missing publication branch. Use --branch or set branch on the target in project.toml",
        )?;
        deploy_core::validate_branch(&branch).map_err(|_| {
            "invalid publication branch. Check --branch or the target in project.toml"
        })?;
        Ok(Connection {
            url: self.url,
            site: self.site,
            branch,
            credentials: self.credentials,
            target: self.target,
        })
    }
}

impl ConnectionArgs {
    pub fn resolve(self, cwd: &Path) -> Result<Connection<String>, String> {
        self.resolve_optional_branch(cwd)?.require_branch()
    }

    pub fn resolve_optional_branch(self, cwd: &Path) -> Result<Connection<Option<String>>, String> {
        let config = load_project(cwd)?.select(self.target.as_deref())?;
        self.resolve_with(cwd, config)
    }

    fn resolve_with(
        self,
        cwd: &Path,
        config: TakeoffConfig,
    ) -> Result<Connection<Option<String>>, String> {
        // An explicit --site must never conceal a misconfigured target.
        let site = if let Some(expected) = &self.expect_site {
            if self.site.as_ref().is_some_and(|site| site != expected) {
                return Err("--site conflicts with --expect-site".into());
            }
            config.site
        } else {
            self.site.or(config.site)
        };
        let site = match site {
            Some(site) => site,
            None => cwd
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("cannot infer site from working directory. Use --site")?
                .to_owned(),
        };
        deploy_core::validate_site(&site)
            .map_err(|_| "invalid site slug. Use --site with a valid website slug")?;
        if self.expect_site.is_some_and(|expected| expected != site) {
            return Err("the selected target's site does not match --expect-site".into());
        }
        Ok(Connection {
            url: self
                .url
                .or(config.url)
                .unwrap_or_else(|| DEFAULT_URL.into()),
            site,
            branch: self
                .branch
                .or(config.branch)
                .filter(|branch| !branch.is_empty()),
            credentials: self
                .api_key_env
                .or(config.api_key_env)
                .map(CredentialSource::Environment)
                .unwrap_or_default(),
            target: self.target,
        })
    }
}

fn parse_project(text: &str) -> Result<Project, String> {
    let project: Project = toml::from_str(text).map_err(|_| {
        "invalid project.toml: expected target URLs or settings tables under [takeoff] and supported [cdnware] fields".to_owned()
    })?;
    if project
        .takeoff
        .keys()
        .any(|name| name.trim().is_empty() || name.chars().any(char::is_control))
    {
        return Err("expected non-empty target names without control characters".into());
    }
    if project.tool.takeoff.is_some() {
        return Err(
            "obsolete [tool.takeoff] configuration; use [takeoff.default] and branch instead of target"
                .into(),
        );
    }
    Ok(project)
}

fn load_project(cwd: &Path) -> Result<Project, String> {
    parse_project(&read_project(cwd)?)
}

fn read_project(cwd: &Path) -> Result<String, String> {
    match std::fs::read_to_string(cwd.join("project.toml")) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err("cannot read project.toml".into()),
    }
}

pub(super) struct Resolved {
    pub directory: PathBuf,
    pub url: String,
    pub options: PushOptions,
    pub json: bool,
}
impl TransferArgs {
    fn resolve_positional(&mut self, cwd: &Path, project: &Project) -> Result<(), String> {
        let Some(arg) = self.positional.take() else {
            return Ok(());
        };
        // Compare the original spelling so ./dev, dev/ and non-UTF-8 paths stay paths.
        let bare = arg.to_str().filter(|_| {
            self.connection.target.is_none() && arg.file_name() == Some(arg.as_os_str())
        });
        if let Some(name) = bare {
            let directory = match std::fs::metadata(cwd.join(&arg)) {
                Ok(metadata) => metadata.is_dir(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(format!("cannot check source directory {name:?}: {e}")),
            };
            match (project.takeoff.contains_key(name), directory) {
                (true, true) => return Err(format!(
                    "{name:?} is both a target and a directory. Use takeoff push --target {name} or takeoff push ./{name}"
                )),
                (true, false) => {
                    self.connection.target = Some(name.to_owned());
                    return Ok(());
                }
                (false, false) => return Err(format!(
                    "no target or directory named {name:?}. Run takeoff target list to see configured targets"
                )),
                (false, true) => {}
            }
        }
        if self.directory.is_some() {
            return Err("cannot combine a positional source directory with --directory".into());
        }
        self.directory = Some(arg);
        Ok(())
    }

    pub fn resolve(mut self, cwd: &Path) -> Result<Resolved, String> {
        let mut project = load_project(cwd)?;
        self.resolve_positional(cwd, &project)?;
        let shared = project.cdnware.take();
        let mut config = project.select(self.connection.target.as_deref())?;
        let directory = self
            .directory
            .or(config.directory.take())
            .unwrap_or_else(|| PathBuf::from("./_site"));
        if directory.as_os_str().is_empty() {
            return Err("source directory must not be empty".into());
        }
        let cdn_prefixes = if self.no_cdn {
            Vec::new()
        } else if self.cdn_prefix.is_empty() {
            config.cdn_prefixes.take().unwrap_or_else(|| {
                vec![match shared {
                    Some(config) => format!("{}/", config.0.dest.as_deref().unwrap_or("assets-rev")),
                    None => "assets/".into(),
                }]
            })
        } else {
            self.cdn_prefix
        };
        let connection = self
            .connection
            .resolve_with(cwd, config)?
            .require_branch()?;
        Ok(Resolved {
            directory: cwd.join(directory),
            url: connection.url,
            options: PushOptions {
                site: connection.site,
                branch: connection.branch,
                cdn_prefixes,
                checksum: self.checksum,
                concurrency: self.concurrency as usize,
                credentials: connection.credentials,
                target: connection.target,
                timings: self.timings,
            },
            json: self.json,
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
        args: TransferArgs,
    }

    #[derive(Parser)]
    struct InspectionCli {
        #[command(flatten)]
        args: ConnectionArgs,
    }

    fn args(values: &[&str]) -> TransferArgs {
        Cli::try_parse_from(std::iter::once("push").chain(values.iter().copied()))
            .unwrap()
            .args
    }

    fn connection_args(values: &[&str]) -> ConnectionArgs {
        InspectionCli::try_parse_from(std::iter::once("inspect").chain(values.iter().copied()))
            .unwrap()
            .args
    }

    fn project() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project-name");
        std::fs::create_dir(&cwd).unwrap();
        (root, cwd)
    }

    fn config(cwd: &Path, text: &str) {
        std::fs::write(cwd.join("project.toml"), text).unwrap();
    }

    #[test]
    fn compact_targets_match_expanded_settings_for_all_connections() {
        let (_root, cwd) = project();
        for entries in [
            r#"[takeoff]
default = "https://r2ware.dev/expfly"
dev = "https://r2ware.smart.r2box.dev:8444/expfly/""#,
            r#"[takeoff.default]
url = "https://r2ware.dev/"
site = "expfly"
directory = "./_site"
[takeoff.dev]
url = "https://r2ware.smart.r2box.dev:8444/"
site = "expfly"
directory = "./_site""#,
        ] {
            let text = format!("{entries}\n[cdnware]\nsrc = 'assets'\ndest = 'assets-rev'\n");
            config(&cwd, &text);
            for (flags, origin) in [
                (&["--branch", "preview"][..], "https://r2ware.dev"),
                (
                    &["--target", "dev", "--branch", "preview"][..],
                    "https://r2ware.smart.r2box.dev:8444",
                ),
            ] {
                let push = args(flags).resolve(&cwd).unwrap();
                assert_eq!(push.url.trim_end_matches('/'), origin);
                assert_eq!(push.options.site, "expfly");
                assert_eq!(push.options.branch, "preview");
                assert_eq!(push.directory, cwd.join("_site"));
                assert_eq!(push.options.cdn_prefixes, ["assets-rev/"]);
                let required = connection_args(flags).resolve(&cwd).unwrap();
                let optional = connection_args(flags)
                    .resolve_optional_branch(&cwd)
                    .unwrap();
                assert_eq!(required.url, push.url);
                assert_eq!(optional.url, push.url);
                assert_eq!(required.site, push.options.site);
                assert_eq!(optional.site, push.options.site);
                assert_eq!(required.branch, push.options.branch);
                assert_eq!(optional.branch.as_deref(), Some("preview"));
            }
            assert_eq!(
                std::fs::read_to_string(cwd.join("project.toml")).unwrap(),
                text
            );
        }
    }

    #[test]
    fn mixed_targets_resolve_independently_with_per_field_overrides() {
        let (_root, cwd) = project();
        config(
            &cwd,
            r#"[takeoff]
default = { url = "https://example.com/api/v1", site = "prod", directory = "out", branch = "main" }
dev = "http://[::1]:8123/"
test = "http://localhost:8080/other"
"#,
        );
        let default = args(&[]).resolve(&cwd).unwrap();
        assert_eq!(default.url, "https://example.com/api/v1");
        assert_eq!(default.directory, cwd.join("out"));
        let dev = args(&["--target", "dev", "--branch", "preview"])
            .resolve(&cwd)
            .unwrap();
        assert_eq!(dev.url, "http://[::1]:8123");
        assert_eq!(dev.options.site, "project-name");
        assert_eq!(dev.options.branch, "preview");
        assert_eq!(dev.directory, cwd.join("_site"));
        let test = args(&[
            "--target",
            "test",
            "--url",
            "https://override.example",
            "--branch",
            "preview",
        ])
        .resolve(&cwd)
        .unwrap();
        assert_eq!(test.options.site, "other");
        assert_eq!(test.url, "https://override.example");
        let test = connection_args(&["--target", "test", "--site", "override"])
            .resolve_optional_branch(&cwd)
            .unwrap();
        assert_eq!(test.url, "http://localhost:8080");
        assert_eq!(test.site, "override");
    }

    #[test]
    fn invalid_destinations_are_rejected_before_path_normalization_or_selection() {
        for value in [
            "http://example.com/site",
            "ftp://localhost/site",
            "https:///site",
            "https://host:/site",
            "https://host:99999/site",
            "https://host//",
            "https://host/site//",
            "https://host/site/sub",
            "https://host/site/..",
            "https://host/%2e/site",
            "https://host/./site",
            "https://host/UPPER",
            "https://host/site%2Fother",
            "https://host/site?token=secret",
            "https://secret@host/site",
            "https://@host",
            "https://host/#secret",
            r"https://host\site",
            " https://host",
            "https://host/site ",
        ] {
            let text = format!("[takeoff]\ndev = '{value}'");
            let error = parse_project(&text).err().expect(value);
            assert!(!error.contains(value));
            assert!(!error.contains("secret"));
        }
    }

    #[test]
    fn shared_settings_parse_without_consuming_unrelated_tables_or_tokens() {
        let (_root, cwd) = project();
        let text = r#"
[notifuse]
api_key_env = "NOTIFUSE_TOKEN"
templates = ["welcome"]
[cdnware]
src = "./static/input"
dest = "./static/revised/"
rev_include = ["**/*.js"]
rev_exclude = ["**/*.map"]
rewrite_extensions = [".js", ".css"]
external_hosts = ["fonts.example"]
google_fonts = true
[takeoff.default]
url = "https://production.example"
branch = "main"
directory = "./_site"
cdn_base_url = "https://cdn.example.com/site/prod/assets-rev/"
api_key_env = "PRODUCTION_TOKEN"
[takeoff.dev]
url = "http://localhost:9876"
branch = "main"
directory = "./_site-dev"
cdn_base_url = "https://cdn.example.com/site/dev/assets-rev/"
bucket_key_prefix = "site/dev/storage/"
api_key_env = "DEVELOPMENT_TOKEN"
"#;
        config(&cwd, text);
        let project = load_project(&cwd).unwrap();
        let shared = &project.cdnware.as_ref().unwrap().0;
        assert_eq!(shared.src.as_deref(), Some("static/input"));
        assert_eq!(shared.dest.as_deref(), Some("static/revised"));
        assert_eq!(shared.rev_include.as_ref().unwrap(), &["**/*.js"]);
        assert_eq!(shared.rev_exclude.as_ref().unwrap(), &["**/*.map"]);
        assert_eq!(shared.rewrite_extensions.as_ref().unwrap(), &[".js", ".css"]);
        assert_eq!(shared.external_hosts.as_ref().unwrap(), &["fonts.example"]);
        assert_eq!(shared.google_fonts, Some(true));
        for (target, directory, url, prefix, key_prefix, token) in [
            ("default", "./_site", "https://production.example", "https://cdn.example.com/site/prod/assets-rev/", None, "PRODUCTION_TOKEN"),
            ("dev", "./_site-dev", "http://localhost:9876", "https://cdn.example.com/site/dev/assets-rev/", Some("site/dev/storage/"), "DEVELOPMENT_TOKEN"),
        ] {
            let selected = load_project(&cwd).unwrap().select(Some(target)).unwrap();
            assert_eq!(selected.cdn_base_url.as_deref(), Some(prefix));
            assert_eq!(selected.bucket_key_prefix.as_deref(), key_prefix);
            let resolved = args(&["--target", target]).resolve(&cwd).unwrap();
            assert_eq!(resolved.directory, cwd.join(directory));
            assert_eq!(resolved.url, url);
            assert_eq!(resolved.options.cdn_prefixes, ["static/revised/"]);
            assert_eq!(resolved.options.credentials, CredentialSource::Environment(token.into()));
        }
        assert_eq!(std::fs::read_to_string(cwd.join("project.toml")).unwrap(), text);
    }

    #[test]
    fn shared_routing_defaults_do_not_override_explicit_routing() {
        let (_root, cwd) = project();
        for (shared, expected) in [
            ("", "assets/"),
            ("[cdnware]\n", "assets-rev/"),
            ("[cdnware]\ndest = './custom/rev/'\n", "custom/rev/"),
        ] {
            // Preparation-only CDN hints are not required by the publisher.
            config(&cwd, &format!("{shared}[takeoff.default]\nbranch = 'main'\n"));
            assert_eq!(args(&[]).resolve(&cwd).unwrap().options.cdn_prefixes, [expected]);
            assert!(args(&["--no-cdn"]).resolve(&cwd).unwrap().options.cdn_prefixes.is_empty());
            assert_eq!(
                args(&["--cdn-prefix", "explicit/"]).resolve(&cwd).unwrap().options.cdn_prefixes,
                ["explicit/"]
            );
            for prefixes in ["[]", "['explicit/']"] {
                config(&cwd, &format!("{shared}[takeoff.default]\nbranch = 'main'\ncdn_prefixes = {prefixes}\n"));
                let resolved = args(&[]).resolve(&cwd).unwrap();
                assert_eq!(resolved.options.cdn_prefixes.is_empty(), prefixes == "[]");
                if prefixes != "[]" {
                    assert_eq!(resolved.options.cdn_prefixes, ["explicit/"]);
                }
            }
        }
    }

    #[test]
    fn environment_selection_and_cli_overrides_apply_to_push_and_inspection() {
        let (_root, cwd) = project();
        config(
            &cwd,
            r#"
name = "shared-project"
version = 42
[project]
description = "metadata owned by another tool"
[tool.formatter]
unknown = { nested = true }
[takeoff.default]
url = "https://production.example"
site = "production"
branch = "main"
directory = "production-output"
cdn_prefixes = ["production/"]
[takeoff.dev]
url = "https://development.example"
site = "development"
branch = "preview"
directory = "development-output"
cdn_prefixes = ["media/", "scripts/"]
"#,
        );
        for (flags, url, site, branch, directory, prefixes) in [
            (
                vec![],
                "https://production.example",
                "production",
                "main",
                "production-output",
                vec!["production/"],
            ),
            (
                vec!["--target", "default"],
                "https://production.example",
                "production",
                "main",
                "production-output",
                vec!["production/"],
            ),
            (
                vec!["--target", "dev"],
                "https://development.example",
                "development",
                "preview",
                "development-output",
                vec!["media/", "scripts/"],
            ),
        ] {
            let resolved = args(&flags).resolve(&cwd).unwrap();
            assert_eq!(resolved.url, url);
            assert_eq!(resolved.options.site, site);
            assert_eq!(resolved.options.branch, branch);
            assert_eq!(resolved.directory, cwd.join(directory));
            assert_eq!(resolved.options.cdn_prefixes, prefixes);
            let connection = connection_args(&flags).resolve(&cwd).unwrap();
            assert_eq!(connection.url, url);
            assert_eq!(connection.site, site);
            assert_eq!(connection.branch, branch);
        }
        let flags = [
            "--target",
            "dev",
            "--url",
            "http://localhost/v0",
            "--site",
            "explicit",
            "--branch",
            "release",
        ];
        let connection = connection_args(&flags).resolve(&cwd).unwrap();
        assert_eq!(connection.url, "http://localhost/v0");
        assert_eq!(connection.site, "explicit");
        assert_eq!(connection.branch, "release");
        let mut push_flags = flags.to_vec();
        push_flags.extend(["output", "--cdn-prefix", "one/", "--cdn-prefix", "two/"]);
        let resolved = args(&push_flags).resolve(&cwd).unwrap();
        assert_eq!(resolved.url, connection.url);
        assert_eq!(resolved.options.site, connection.site);
        assert_eq!(resolved.options.branch, connection.branch);
        assert_eq!(resolved.directory, cwd.join("output"));
        assert_eq!(resolved.options.cdn_prefixes, ["one/", "two/"]);
    }

    #[test]
    fn selected_environment_never_inherits_default_environment() {
        let (_root, cwd) = project();
        config(
            &cwd,
            r#"
[takeoff.default]
url = "https://production.example"
site = "production"
branch = "main"
directory = "production-output"
cdn_prefixes = ["production/"]
api_key_env = "PRODUCTION_TOKEN"
cdn_base_url = "https://cdn.production.example/production/prod/assets-rev/"
bucket_key_prefix = "production/prod/storage/"
[takeoff.dev]
"#,
        );
        let selected = load_project(&cwd).unwrap().select(Some("dev")).unwrap();
        assert!(selected.cdn_base_url.is_none());
        assert!(selected.bucket_key_prefix.is_none());
        assert!(selected.api_key_env.is_none());
        assert!(args(&["--target", "dev"]).resolve(&cwd).is_err());
        let flags = ["--target", "dev", "--branch", "preview"];
        let resolved = args(&flags).resolve(&cwd).unwrap();
        assert_eq!(resolved.url, "https://r2ware.dev");
        assert_eq!(resolved.options.site, "project-name");
        assert_eq!(resolved.options.branch, "preview");
        assert_eq!(resolved.directory, cwd.join("./_site"));
        assert_eq!(resolved.options.cdn_prefixes, ["assets/"]);
        assert_eq!(resolved.options.credentials, CredentialSource::Global);
        let connection = connection_args(&flags).resolve(&cwd).unwrap();
        assert_eq!(connection.url, resolved.url);
        assert_eq!(connection.site, resolved.options.site);
        assert_eq!(connection.branch, resolved.options.branch);
    }

    #[test]
    fn absent_default_environment_is_the_same_when_selected_explicitly() {
        let (_root, cwd) = project();
        for text in [
            "",
            "name = 'shared-project'\n[tool.other]\nurl = 42\n",
            "[takeoff.dev]\nurl = 'https://development.example'\nbranch = 'preview'\n",
        ] {
            config(&cwd, text);
            assert!(args(&[]).resolve(&cwd).is_err());
            let flags = ["--target", "default", "--branch", "preview"];
            let implicit = args(&["--branch", "preview"]).resolve(&cwd).unwrap();
            let explicit = args(&flags).resolve(&cwd).unwrap();
            assert_eq!(explicit.url, implicit.url);
            assert_eq!(explicit.directory, implicit.directory);
            assert_eq!(explicit.options.site, implicit.options.site);
            assert_eq!(explicit.options.branch, "preview");
            assert_eq!(explicit.options.cdn_prefixes, implicit.options.cdn_prefixes);
            let connection = connection_args(&flags).resolve(&cwd).unwrap();
            assert_eq!(connection.url, implicit.url);
            assert_eq!(connection.site, implicit.options.site);
            assert_eq!(connection.branch, implicit.options.branch);
        }
    }

    #[test]
    fn unknown_environment_errors_even_with_all_cli_overrides() {
        let (_root, cwd) = project();
        config(&cwd, "[takeoff.default]\nbranch = 'main'\n");
        let flags = [
            "--target",
            "missing",
            "--url",
            "https://explicit.example",
            "--site",
            "explicit",
            "--branch",
            "release",
        ];
        let error = args(&flags).resolve(&cwd).err().unwrap();
        assert!(error.contains("unknown takeoff target"));
        assert!(error.contains("missing"));
        assert_eq!(connection_args(&flags).resolve(&cwd).err().unwrap(), error);
    }

    #[test]
    fn branch_and_token_precedence_are_shared_by_push_and_inspection() {
        let (_root, cwd) = project();
        config(
            &cwd,
            "[takeoff.default]\nbranch = 'preview'\napi_key_env = 'CONFIG_TOKEN'\n",
        );
        for (flags, branch, token) in [
            (&[][..], "preview", "CONFIG_TOKEN"),
            (
                &["--branch", "staging", "--api-key-env", "CLI_TOKEN"][..],
                "staging",
                "CLI_TOKEN",
            ),
        ] {
            let expected = CredentialSource::Environment(token.into());
            let push = args(flags).resolve(&cwd).unwrap().options;
            let required = connection_args(flags).resolve(&cwd).unwrap();
            let optional = connection_args(flags)
                .resolve_optional_branch(&cwd)
                .unwrap();
            assert_eq!(push.branch, branch);
            assert_eq!(required.branch, branch);
            assert_eq!(optional.branch.as_deref(), Some(branch));
            assert_eq!(push.credentials, expected);
            assert_eq!(required.credentials, expected);
            assert_eq!(optional.credentials, expected);
        }
    }

    #[test]
    fn missing_or_invalid_publication_branch_is_rejected_before_connecting() {
        let (_root, cwd) = project();
        let optional = ConnectionArgs::default()
            .resolve_optional_branch(&cwd)
            .unwrap();
        assert_eq!(optional.branch, None);
        assert_eq!(optional.credentials, CredentialSource::Global);
        for text in [
            "",
            "[takeoff.default]\nbranch = ''",
            "[takeoff.default]\nbranch = 'live'",
        ] {
            config(&cwd, text);
            let error = args(&[]).resolve(&cwd).err().unwrap();
            assert!(error.contains("--branch"));
            assert_eq!(
                ConnectionArgs::default().resolve(&cwd).err().unwrap(),
                error
            );
            let flags = ["--branch", "preview"];
            assert_eq!(
                args(&flags).resolve(&cwd).unwrap().options.branch,
                "preview"
            );
            assert_eq!(
                connection_args(&flags).resolve(&cwd).unwrap().branch,
                "preview"
            );
        }
        config(&cwd, "[takeoff.default]\nbranch = 'main'");
        for invalid in ["", " ", "live", "a/b"] {
            let flags = ["--branch", invalid];
            assert!(args(&flags).resolve(&cwd).is_err());
            assert!(connection_args(&flags).resolve(&cwd).is_err());
        }
    }

    #[test]
    fn expected_site_checks_the_selected_target_before_any_override() {
        let (_root, cwd) = project();
        config(
            &cwd,
            "[takeoff]\ndefault = 'https://example.com/prod'\ndev = { site = 'test' }\nlocal = {}",
        );
        for (target, site) in [
            ("default", "prod"),
            ("dev", "test"),
            ("local", "project-name"),
        ] {
            let mut flags = vec![
                "--target",
                target,
                "--branch",
                "preview",
                "--expect-site",
                site,
            ];
            for explicit in [false, true] {
                if explicit {
                    flags.extend(["--site", site]);
                }
                assert_eq!(args(&flags).resolve(&cwd).unwrap().options.site, site);
                assert_eq!(connection_args(&flags).resolve(&cwd).unwrap().site, site);
                assert_eq!(
                    connection_args(&flags)
                        .resolve_optional_branch(&cwd)
                        .unwrap()
                        .site,
                    site
                );
            }
        }
        for extra in [
            vec!["--expect-site", "prod"],
            vec!["--expect-site", "prod", "--site", "prod"],
            vec!["--expect-site", "test", "--site", "prod"],
            vec!["--expect-site", ""],
        ] {
            let mut flags = vec!["--target", "dev", "--branch", "preview"];
            flags.extend(extra);
            let error = args(&flags).resolve(&cwd).err().unwrap();
            assert!(error.contains("--expect-site"));
            assert_eq!(connection_args(&flags).resolve(&cwd).err().unwrap(), error);
            assert_eq!(
                connection_args(&flags)
                    .resolve_optional_branch(&cwd)
                    .err()
                    .unwrap(),
                error
            );
        }
    }

    #[test]
    fn ancestor_config_is_not_discovered() {
        let (_root, parent) = project();
        config(
            &parent,
            "[takeoff.default]\nsite = 'parent'\nbranch = 'main'\ndirectory = 'parent-output'\ncdn_prefixes = []\n",
        );
        let cwd = parent.join("nested-site");
        std::fs::create_dir(&cwd).unwrap();
        assert!(args(&[]).resolve(&cwd).is_err());
        let resolved = args(&["--branch", "preview"]).resolve(&cwd).unwrap();
        assert_eq!(resolved.options.site, "nested-site");
        assert_eq!(resolved.directory, cwd.join("./_site"));
        assert_eq!(resolved.options.cdn_prefixes, ["assets/"]);
        let connection = ConnectionArgs::default()
            .resolve_optional_branch(&cwd)
            .unwrap();
        assert_eq!(connection.site, "nested-site");
        assert_eq!(connection.branch, None);
    }

    #[test]
    fn source_path_does_not_choose_site_or_config() {
        let (_root, cwd) = project();
        let output = cwd.join("different-site");
        std::fs::create_dir(&output).unwrap();
        config(
            &output,
            "[takeoff.default]\nsite = 'output'\nbranch = 'main'\n",
        );
        for values in [
            vec!["different-site", "--branch", "preview"],
            vec!["--directory", "different-site", "--branch", "preview"],
        ] {
            let resolved = args(&values).resolve(&cwd).unwrap();
            assert_eq!(resolved.directory, output);
            assert_eq!(resolved.options.site, "project-name");
            assert_eq!(resolved.options.branch, "preview");
        }
    }

    #[test]
    fn directory_flag_and_positional_override_selected_environment() {
        let (_root, cwd) = project();
        config(
            &cwd,
            "[takeoff.dev]\nbranch = 'preview'\ndirectory = 'configured'\n",
        );
        for values in [
            vec!["--target", "dev", "explicit"],
            vec!["--target", "dev", "--directory", "explicit"],
        ] {
            assert_eq!(
                args(&values).resolve(&cwd).unwrap().directory,
                cwd.join("explicit")
            );
        }
        assert!(args(&["one", "--directory", "two"]).resolve(&cwd).is_err());
    }

    #[test]
    fn cdn_empty_config_and_cli_overrides_replace_prefix_list() {
        let (_root, cwd) = project();
        for prefixes in ["[]", "['configured/']"] {
            config(
                &cwd,
                &format!("[takeoff.default]\nbranch = 'main'\ncdn_prefixes = {prefixes}\n"),
            );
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
        assert!(Cli::try_parse_from(["push", "--no-cdn", "--cdn-prefix", "one/"]).is_err());
    }

    #[test]
    fn invalid_cwd_site_requires_explicit_valid_slug() {
        let root = tempfile::tempdir().unwrap();
        for basename in ["Uppercase", "has space", "-leading", "trailing."] {
            let cwd = root.path().join(basename);
            std::fs::create_dir(&cwd).unwrap();
            config(&cwd, "[takeoff.default]\nbranch = 'main'\n");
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
        config(&cwd, "[takeoff.default]\nbranch = 'main'\n");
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
        for field in ["site", "directory"] {
            config(
                &cwd,
                &format!("[takeoff.default]\nbranch = 'main'\n{field} = ''\n"),
            );
            assert!(args(&[]).resolve(&cwd).is_err());
            assert!(args(&["--site", "valid", "--directory", "output"])
                .resolve(&cwd)
                .is_ok());
        }
        config(
            &cwd,
            "[takeoff.default]\nbranch = 'main'\nsite = 'configured'\n",
        );
        assert!(connection_args(&["--site", ""]).resolve(&cwd).is_err());
        assert!(args(&["--site", ""]).resolve(&cwd).is_err());
        for values in [vec!["--directory", ""], vec![""]] {
            let result = Cli::try_parse_from(std::iter::once("push").chain(values))
                .map(|cli| cli.args.resolve(&cwd));
            assert!(!matches!(result, Ok(Ok(_))));
        }
        assert_eq!(args(&["--url", ""]).resolve(&cwd).unwrap().url, "");
        assert_eq!(
            connection_args(&["--url", ""]).resolve(&cwd).unwrap().url,
            ""
        );
    }

    #[test]
    fn missing_source_is_reported_by_scan_not_config_resolution() {
        use std::error::Error;

        let (_root, cwd) = project();
        config(&cwd, "[takeoff.default]\nbranch = 'main'\n");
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
    fn obsolete_namespace_is_rejected_instead_of_ignored_or_merged() {
        let (_root, cwd) = project();
        for text in [
            "[tool.takeoff]\n",
            "[tool.takeoff]\nbranch = 'secret-value'\n",
            "[tool]\ntakeoff = []\n",
            "[tool.takeoff]\ntarget = 'old'\n[takeoff.default]\nbranch = 'main'\n",
        ] {
            config(&cwd, text);
            let error = args(&["--branch", "explicit"]).resolve(&cwd).err().unwrap();
            assert!(error.contains("obsolete [tool.takeoff]"));
            assert!(error.contains("[takeoff.default]"));
            assert!(!error.contains("secret-value"));
            assert_eq!(
                ConnectionArgs::default().resolve(&cwd).err().unwrap(),
                error
            );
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
            let resolved = args(&["--branch", "preview"]).resolve(&cwd).unwrap();
            assert_eq!(resolved.options.site, "project-name");
            assert_eq!(resolved.options.branch, "preview");
            assert_eq!(
                ConnectionArgs::default()
                    .resolve_optional_branch(&cwd)
                    .unwrap()
                    .site,
                "project-name"
            );
        }
    }

    #[test]
    fn invalid_config_never_echoes_values_or_accepts_obsolete_target_field() {
        let (_root, cwd) = project();
        for text in [
            "[takeoff.default",
            "takeoff = 'secret-value'",
            "takeoff = []",
            "[takeoff]\ndefault = []",
            "[takeoff]\ndefault = [[], [], [], [], []]",
            "[takeoff]\ndefault = 'secret-value'",
            "[[takeoff]]\ndefault = { site = 'secret-value' }",
            "[[takeoff.default]]\nsite = 'secret-value'",
            "[takeoff.default]\nurl = ['secret-value']",
            "[takeoff.default]\nsite = 42",
            "[takeoff.default]\nbranch = { secret = 'secret-value' }",
            "[takeoff.default]\ntarget = 'secret-value'",
            "[takeoff.default]\ndirectory = false",
            "[takeoff.default]\nTAKEOFF_API_TOKEN = 'secret-value'",
            "[takeoff.default]\ntoken = 'secret-value'",
            "[takeoff.default]\ncdn_prefixes = 'secret-value'",
            "[takeoff.default]\ncdn_base_url = ['secret-value']",
            "[takeoff.default]\nbucket_key_prefix = 42",
            "[takeoff.default]\nasset_prefix = 'obsolete/'",
            "cdnware = 'secret-value'",
            "cdnware = []",
            "[[cdnware]]\nsrc = 'assets'",
            "[cdnware]\nsrc = 42",
            "[cdnware]\nsrc = ''",
            "[cdnware]\ndest = '/absolute'",
            "[cdnware]\ndest = '../outside'",
            "[cdnware]\ndest = '.'",
            "[cdnware]\ndest = false",
            "[cdnware]\nrev_include = '**/*.js'",
            "[cdnware]\nrev_exclude = [42]",
            "[cdnware]\nrewrite_extensions = false",
            "[cdnware]\nexternal_hosts = [42]",
            "[cdnware]\ngoogle_fonts = 'true'",
            "[cdnware]\nunknown = 'secret-value'",
            "[takeoff.default]\ncdn_prefixes = ['assets/', 42]",
            "[takeoff.default]\nsite = 'secret-value'\nsite = 'duplicate'",
            "[takeoff]\nurl = 'secret-value'",
        ] {
            config(&cwd, text);
            let error = args(&[
                "--url",
                "https://explicit.example",
                "--site",
                "explicit",
                "--branch",
                "explicit",
            ])
            .resolve(&cwd)
            .err()
            .unwrap();
            assert_eq!(
                error,
                "invalid project.toml: expected target URLs or settings tables under [takeoff] and supported [cdnware] fields"
            );
            assert_eq!(
                ConnectionArgs::default().resolve(&cwd).err().unwrap(),
                error
            );
        }
    }
}
