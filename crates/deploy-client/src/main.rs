mod config;
use clap::{parser::ValueSource, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use deploy_client::{dry_run_directory, operations, push_directory};

#[derive(Parser)]
#[command(
    name = "takeoff",
    about = "Deploy a built site to a publication branch",
    after_help = "To deploy from an archive or CI job, set TAKEOFF_API_TOKEN and run
  takeoff target add default https://r2ware.dev/example
  takeoff push --branch preview --expect-site example

Running takeoff alone pushes ./_site to the default target. Set branch in
./project.toml or pass --branch. To select a different token, set api_key_env
on the target or override it with --api-key-env CI_DEPLOY_TOKEN."
)]
struct Cli {
    #[command(flatten)]
    push: PushArgs,
    #[command(subcommand)]
    command: Option<Command>,
}
impl Cli {
    fn parse() -> Self {
        Self::try_parse_from(std::env::args_os()).unwrap_or_else(|error| error.exit())
    }

    fn try_parse_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        // Only subcommands can use a positional target with --directory.
        let mut command = Self::command().mut_arg("positional", |arg| {
            arg.value_name("DIRECTORY")
                .help("Source directory (default ./_site)")
                .conflicts_with("directory")
        });
        let matches = command.try_get_matches_from_mut(args)?;
        // Clap's args_conflicts_with_subcommands stops recognizing subcommands after
        // root flags, allowing their names to be consumed as DIRECTORY instead.
        if matches.subcommand().is_some()
            && command.get_arguments().any(|arg| {
                matches.value_source(arg.get_id().as_str()) == Some(ValueSource::CommandLine)
            })
        {
            return Err(command.error(
                clap::error::ErrorKind::ArgumentConflict,
                "root deployment arguments cannot be combined with a subcommand",
            ));
        }
        Self::from_arg_matches(&matches)
    }

    fn into_command(mut self) -> Command {
        // Without a subcommand the positional argument is always a directory.
        let transfer = &mut self.push.transfer;
        if transfer.directory.is_none() {
            transfer.directory = transfer.positional.take();
        }
        self.command.unwrap_or(Command::Push(self.push))
    }
}
#[derive(Subcommand)]
enum Command {
    /// Deploy a source directory to a named target
    #[command(
        after_help = "Run takeoff push dev --branch preview to deploy ./_site to the dev target.
Use --directory dist to deploy dist. If dev is both a target and a directory,
use --target dev for the target or ./dev for the directory."
    )]
    Push(PushArgs),
    /// Upload files and print the transfer UUID without publishing
    Upload(config::TransferArgs),
    /// Publish a completed upload without scanning local files
    Finalize(FinalizeArgs),
    /// Manage deployment targets in ./project.toml
    #[command(
        subcommand,
        after_help = "Run takeoff target add dev https://example.com/site to add a local target.
Omit the site slug to use the working directory name. These commands only
manage settings in the current directory."
    )]
    Target(config::TargetCommand),
    /// Check the deployment destination and provision only a missing preview
    PrepareDeploy(UrlArgs),
    /// Print the selected branch's authorized CDN base URL
    CdnUrl(UrlArgs),
    /// Report local preview, shared preview, and live website status
    #[command(
        after_help = "Use --branch draft to prefer an enabled draft preview over the standard preview.
Without a token, Takeoff still reports any local preview supplied via --local-preview."
    )]
    SiteStatus(SiteStatusArgs),
    /// Inspect retained releases and the current selection/generation snapshot
    Releases(config::ConnectionArgs),
    /// Inspect an upload, publication or rollback without performing recovery
    Status(StatusArgs),
    /// Recover the same publication using an API token, without uploading again
    Recover(RecoverArgs),
    /// Select an explicit retained release using a generation-bound operation UUID
    Rollback(RollbackArgs),
    /// Publish immutable versioned artifact directories
    #[command(subcommand)]
    Artifact(ArtifactCommand),
}
#[derive(Subcommand)]
enum ArtifactCommand {
    /// Publish a versioned directory through takeoffd and verify its public URLs
    Publish(ArtifactPublishArgs),
}
#[derive(Args)]
struct ArtifactPublishArgs {
    /// Owner-scoped artifact package (for example, reid/pfly-theme)
    package: String,
    /// Release version (vMAJOR.MINOR.PATCH)
    version: String,
    /// Prepared local directory to publish
    directory: std::path::PathBuf,
    /// File within the directory to write last as the release marker
    #[arg(long)]
    publish_last: String,
    #[command(flatten)]
    connection: config::ArtifactConnectionArgs,
}
#[derive(Args)]
struct PushArgs {
    #[command(flatten)]
    transfer: config::TransferArgs,
    /// Compare through takeoffd without creating an upload or publication
    #[arg(long)]
    dry_run: bool,
}

fn upload_id(raw: &str) -> Result<String, &'static str> {
    if deploy_core::publication::canonical_uuid(raw) {
        Ok(raw.to_owned())
    } else {
        Err("expected a canonical lowercase upload UUID")
    }
}

#[derive(Args)]
struct FinalizeArgs {
    #[command(flatten)]
    connection: config::ConnectionArgs,
    /// Original UUID returned by takeoff upload
    #[arg(long, value_parser = upload_id)]
    upload: String,
    /// Emit the published destination and transfer identifiers as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct UrlArgs {
    #[command(flatten)]
    connection: config::ConnectionArgs,
    /// Emit a single JSON object instead of a bare URL
    #[arg(long)]
    json: bool,
}
#[derive(Args)]
struct SiteStatusArgs {
    #[command(flatten)]
    connection: config::ConnectionArgs,
    /// Emit a single compact JSON object on stdout
    #[arg(long)]
    json: bool,
    /// Inspect an original upload independently of the current branch
    #[arg(long, value_parser = upload_id)]
    upload: Option<String>,
    /// Path to local preview status JSON (use '-' to read from stdin)
    #[arg(long, value_name = "PATH")]
    local_preview: Option<std::path::PathBuf>,
}
#[derive(Args)]
#[group(required = true, multiple = false)]
struct IdentifierArgs {
    #[arg(long)]
    publication: Option<uuid::Uuid>,
    #[arg(long)]
    operation: Option<uuid::Uuid>,
    #[arg(long, value_parser = upload_id)]
    upload: Option<String>,
}
#[derive(Args)]
struct StatusArgs {
    #[command(flatten)]
    connection: config::ConnectionArgs,
    #[command(flatten)]
    identifier: IdentifierArgs,
}
#[derive(Args)]
struct RecoverArgs {
    #[command(flatten)]
    connection: config::ConnectionArgs,
    /// Original transfer UUID (recover through takeoffd by default)
    #[arg(long, value_parser = upload_id)]
    upload: String,
    /// Original operation UUID for direct Dash recovery with --manifest
    #[arg(long, requires = "manifest")]
    publication: Option<uuid::Uuid>,
    /// Original manifest digest for direct Dash recovery with --publication
    #[arg(long, requires = "publication")]
    manifest: Option<String>,
}
#[derive(Args)]
struct RollbackArgs {
    #[command(flatten)]
    connection: config::ConnectionArgs,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=i64::MAX as u64))]
    release: u64,
    #[arg(long, value_parser = clap::value_parser!(u64).range(..i64::MAX as u64))]
    expected_generation: u64,
    /// Reuse this UUID with exactly the same request to recover a lost response
    #[arg(long)]
    operation_id: Option<uuid::Uuid>,
}
const MAX_LOCAL_PREVIEW_BYTES: u64 = 1024 * 1024;

fn read_local_preview(
    path: &std::path::Path,
) -> Result<operations::LocalPreviewStatus, Box<dyn std::error::Error>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    if path == std::path::Path::new("-") {
        std::io::stdin()
            .take(MAX_LOCAL_PREVIEW_BYTES + 1)
            .read_to_end(&mut bytes)?;
    } else {
        std::fs::File::open(path)?
            .take(MAX_LOCAL_PREVIEW_BYTES + 1)
            .read_to_end(&mut bytes)?;
    }
    if bytes.len() as u64 > MAX_LOCAL_PREVIEW_BYTES {
        return Err("local preview JSON exceeds 1 MiB limit".into());
    }
    let text =
        String::from_utf8(bytes).map_err(|_| "local preview input must be valid UTF-8 JSON")?;
    Ok(operations::parse_local_preview(&text)?)
}

fn format_remote_env(label: &str, env: Option<&operations::RemoteEnvironmentStatus>) -> String {
    match env {
        Some(status) => {
            let deployed = if status.deployed {
                "deployed"
            } else {
                "not deployed"
            };
            match &status.deployed_at {
                Some(ts) => format!(
                    "{label}: {} ({}) — {deployed} ({}, at {ts})",
                    status.branch, status.url, status.state
                ),
                None => format!(
                    "{label}: {} ({}) — {deployed} ({})",
                    status.branch, status.url, status.state
                ),
            }
        }
        None => format!("{label}: unavailable"),
    }
}

fn print_json(value: &impl serde::Serialize) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    match Cli::parse().into_command() {
        Command::Target(command) => command.run(&cwd)?,
        Command::Artifact(ArtifactCommand::Publish(args)) => {
            let (owner, artifact) = deploy_client::artifact::parse_artifact_spec(&args.package)?;
            let c = args.connection.resolve(&cwd)?;
            let summary = deploy_client::artifact::publish_artifact(
                &args.directory,
                &c.url,
                &deploy_client::artifact::ArtifactPublishOptions {
                    owner,
                    artifact,
                    version: args.version,
                    publish_last: args.publish_last,
                    credentials: c.credentials,
                },
            )?;
            println!("{}", summary.url);
        }
        Command::Push(args) => {
            let resolved = args.transfer.resolve(&cwd)?;
            if args.dry_run {
                let summary =
                    dry_run_directory(&resolved.directory, &resolved.url, &resolved.options)?;
                if resolved.json {
                    println!("{}", serde_json::to_string(&summary)?);
                } else {
                    print_json(&summary)?;
                }
            } else {
                let summary =
                    push_directory(&resolved.directory, &resolved.url, &resolved.options)?;
                if resolved.json {
                    println!("{}", serde_json::to_string(&summary.json_output())?);
                } else {
                    println!(
                        "published site: {}; branch: {}; release: {}; live URL: {}; CDN uploaded: {}; reused: {}; upload_id: {}; operation_id: {}",
                        summary.site,
                        summary.branch,
                        summary.release_id,
                        summary.live_url,
                        summary.cdn_uploaded,
                        summary.cdn_reused,
                        summary.upload_id,
                        summary.operation_id,
                    );
                }
            }
        }
        Command::Upload(args) => {
            let resolved = args.resolve(&cwd)?;
            let id = deploy_client::upload_directory(
                &resolved.directory,
                &resolved.url,
                &resolved.options,
            )?;
            if resolved.json {
                println!("{}", serde_json::json!({ "upload_id": id }));
            } else {
                println!("{id}");
            }
        }
        Command::Finalize(args) => {
            let c = args.connection.resolve(&cwd)?;
            let summary = deploy_client::finalize_upload(
                &c.url,
                &c.site,
                &c.branch,
                &args.upload,
                &c.credentials,
                c.target.as_deref(),
            )?;
            if args.json {
                println!("{}", serde_json::to_string(&summary)?);
            } else {
                println!(
                    "Published {} at {} (upload {}, operation {}, manifest {})",
                    summary.branch,
                    summary.url,
                    summary.upload_id,
                    summary.operation_id,
                    summary.manifest_id
                );
            }
        }
        Command::PrepareDeploy(args) => {
            let c = args.connection.resolve(&cwd)?;
            let cdn =
                deploy_client::prepare::prepare_deploy(&c.url, &c.site, &c.branch, &c.credentials)?;
            if args.json {
                println!("{}", serde_json::json!({ "cdn_url": cdn }));
            } else {
                println!("{cdn}");
            }
        }
        Command::CdnUrl(args) => {
            let c = args.connection.resolve(&cwd)?;
            let cdn_base_url =
                deploy_client::prepare::cdn_url(&c.url, &c.site, &c.branch, &c.credentials)?;
            if args.json {
                #[derive(serde::Serialize)]
                struct CdnUrlJson<'a> {
                    branch: &'a str,
                    cdn_base_url: &'a str,
                }
                println!(
                    "{}",
                    serde_json::to_string(&CdnUrlJson {
                        branch: &c.branch,
                        cdn_base_url: &cdn_base_url,
                    })?
                );
            } else {
                println!("{cdn_base_url}");
            }
        }
        Command::SiteStatus(args) => {
            let c = args.connection.resolve_optional_branch(&cwd)?;
            let local_preview = match args.local_preview.as_deref() {
                Some(path) => Some(read_local_preview(path)?),
                None => None,
            };
            let report = operations::site_status(
                &c.url,
                &c.site,
                c.branch.as_deref(),
                &c.credentials,
                c.target.as_deref(),
                local_preview,
                args.upload.as_deref(),
            )?;
            if let Some(warning) = &report.warning {
                eprintln!("warning: {warning}");
            }
            if args.json {
                println!("{}", serde_json::to_string(&report.status)?);
            } else {
                if let Some(local) = &report.status.local_preview {
                    match (local.running, &local.url) {
                        (true, Some(url)) => println!("local preview: running ({url})"),
                        (true, None) => println!("local preview: running"),
                        (false, _) => println!("local preview: stopped"),
                    }
                }
                println!(
                    "{}",
                    format_remote_env("shared preview", report.status.shared_preview.as_ref())
                );
                println!(
                    "{}",
                    format_remote_env("live website", report.status.live_website.as_ref())
                );
                if let Some(original) = report.status.outcome {
                    println!(
                        "Original upload {} on {}: {} ({})",
                        original.upload_id, original.branch, original.result, original.state
                    );
                    if let Some(id) = original.operation_id {
                        println!("Publication operation {id}");
                    }
                }
            }
        }
        Command::Releases(args) => {
            let c = args.resolve(&cwd)?;
            print_json(&operations::releases(
                &c.url,
                &c.site,
                &c.branch,
                &c.credentials,
                c.target.as_deref(),
            )?)?;
        }
        Command::Status(args) => {
            let c = args.connection.resolve(&cwd)?;
            if let Some(upload) = args.identifier.upload {
                print_json(&operations::upload_status(
                    &c.url,
                    &c.site,
                    &c.branch,
                    &upload,
                    &c.credentials,
                    c.target.as_deref(),
                )?)?;
            } else {
                let rollback = args.identifier.operation.is_some();
                let id = args
                    .identifier
                    .operation
                    .or(args.identifier.publication)
                    .expect("required identifier");
                print_json(&operations::status(
                    &c.url,
                    &c.site,
                    &c.branch,
                    &id.to_string(),
                    rollback,
                    &c.credentials,
                    c.target.as_deref(),
                )?)?;
            }
        }
        Command::Recover(args) => {
            let c = args.connection.resolve(&cwd)?;
            if let Some(publication) = args.publication {
                print_json(&operations::recover(
                    &c.url,
                    &c.site,
                    &operations::RecoveryRequest {
                        branch: &c.branch,
                        operation_id: &publication.to_string(),
                        upload_id: &args.upload,
                        manifest_id: args.manifest.as_deref().expect("required manifest"),
                    },
                    &c.credentials,
                    c.target.as_deref(),
                )?)?;
            } else {
                print_json(&operations::recover_upload(
                    &c.url,
                    &c.site,
                    &c.branch,
                    &args.upload,
                    &c.credentials,
                    c.target.as_deref(),
                )?)?;
            }
        }
        Command::Rollback(args) => {
            let c = args.connection.resolve(&cwd)?;
            let id = args
                .operation_id
                .unwrap_or_else(uuid::Uuid::new_v4)
                .to_string();
            print_json(&operations::rollback(
                &c.url,
                &c.site,
                &operations::RollbackRequest {
                    version: 1,
                    operation_id: &id,
                    branch: &c.branch,
                    release_id: args.release,
                    expected_generation: args.expected_generation,
                },
                &c.credentials,
                c.target.as_deref(),
            )?)?;
        }
    }
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    fn parse(values: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("takeoff").chain(values.iter().copied()))
    }

    #[test]
    fn split_deployment_commands_require_their_own_inputs() {
        let id = "ba8b34c1-5609-4b36-b707-410346acfaa0";
        let Command::Upload(args) = parse(&[
            "upload",
            "dev",
            "--branch",
            "preview",
            "--directory",
            "dist",
            "--checksum",
            "--concurrency",
            "8",
            "--json",
        ])
        .unwrap()
        .into_command() else {
            panic!("expected upload")
        };
        assert_eq!(
            args.positional.as_deref(),
            Some(std::path::Path::new("dev"))
        );
        assert_eq!(
            args.directory.as_deref(),
            Some(std::path::Path::new("dist"))
        );
        assert_eq!(args.concurrency, 8);
        assert!(args.checksum && args.json);
        assert!(parse(&["upload", "--dry-run"]).is_err());
        assert!(parse(&["finalize"]).is_err());
        assert!(parse(&["finalize", "--upload", id, "--directory", "dist"]).is_err());
        for command in ["finalize", "site-status", "status", "recover"] {
            assert!(parse(&[command, "--upload", id]).is_ok());
            for malformed in [
                "invalid",
                &id.to_uppercase(),
                &id.replace('-', ""),
                "00000000-0000-0000-0000-000000000000",
            ] {
                assert!(parse(&[command, "--upload", malformed]).is_err());
            }
        }
    }

    #[test]
    fn bare_root_dispatches_push() {
        assert!(matches!(
            parse(&[]).unwrap().into_command(),
            Command::Push(_)
        ));
    }

    #[test]
    fn root_flags_dispatch_push_without_subcommand() {
        let Command::Push(args) = parse(&[
            "--site=example",
            "--expect-site=example",
            "--api-key-env=CI_DEPLOY_TOKEN",
            "--target=dev",
            "--branch=main",
            "--directory=output",
            "--url=https://dash.dev.example",
            "--cdn-prefix=media/",
            "--dry-run",
            "--checksum",
            "--timings",
            "--json",
        ])
        .unwrap()
        .into_command() else {
            panic!("root deployment flags must dispatch push");
        };
        assert!(args.dry_run);
        let args = args.transfer;
        let connection = args.connection;
        assert_eq!(connection.site.as_deref(), Some("example"));
        assert_eq!(connection.expect_site.as_deref(), Some("example"));
        assert_eq!(connection.api_key_env.as_deref(), Some("CI_DEPLOY_TOKEN"));
        assert_eq!(connection.target.as_deref(), Some("dev"));
        assert_eq!(connection.branch.as_deref(), Some("main"));
        assert_eq!(
            args.directory.as_deref(),
            Some(std::path::Path::new("output"))
        );
        assert_eq!(connection.url.as_deref(), Some("https://dash.dev.example"));
        assert_eq!(args.cdn_prefix, ["media/"]);
        assert!(args.checksum);
        assert!(args.timings);
        assert!(args.json);
    }

    #[test]
    fn explicit_push_and_positional_source_remain_supported() {
        for values in [
            vec!["output", "--site", "example"],
            vec!["push", "output", "--site", "example"],
        ] {
            let Command::Push(args) = parse(&values).unwrap().into_command() else {
                panic!("source directory must dispatch push");
            };
            let args = args.transfer;
            assert_eq!(
                args.directory.or(args.positional).as_deref(),
                Some(std::path::Path::new("output"))
            );
            assert_eq!(args.connection.site.as_deref(), Some("example"));
        }
    }

    #[test]
    fn inspection_and_mutation_subcommands_remain_supported() {
        let id = "00000000-0000-4000-8000-000000000001";
        assert!(matches!(
            parse(&["releases", "--site", "example"])
                .unwrap()
                .into_command(),
            Command::Releases(_)
        ));
        assert!(matches!(
            parse(&["status", "--publication", id])
                .unwrap()
                .into_command(),
            Command::Status(_)
        ));
        assert!(matches!(
            parse(&["status", "--operation", id])
                .unwrap()
                .into_command(),
            Command::Status(_)
        ));
        assert!(matches!(
            parse(&["rollback", "--release", "1", "--expected-generation", "0"])
                .unwrap()
                .into_command(),
            Command::Rollback(_)
        ));
        let Command::CdnUrl(cdn_args) = parse(&["cdn-url", "--site", "example", "--json"])
            .unwrap()
            .into_command()
        else {
            panic!("cdn-url must dispatch CdnUrl");
        };
        assert_eq!(cdn_args.connection.site.as_deref(), Some("example"));
        assert!(cdn_args.json);
        let Command::SiteStatus(status_args) =
            parse(&["site-status", "--json", "--local-preview", "-"])
                .unwrap()
                .into_command()
        else {
            panic!("site-status must dispatch SiteStatus");
        };
        assert!(status_args.json);
        assert_eq!(
            status_args.local_preview.as_deref(),
            Some(std::path::Path::new("-"))
        );
    }

    #[test]
    fn recovery_requires_an_upload_and_both_or_neither_dash_identifiers() {
        let id = "00000000-0000-4000-8000-000000000001";
        let operation = "00000000-0000-4000-8000-000000000002";
        let manifest = "a".repeat(64);
        assert!(matches!(
            parse(&["status", "--upload", id]).unwrap().into_command(),
            Command::Status(_)
        ));
        for direct in [false, true] {
            let mut values = vec!["recover", "--upload", id];
            if direct {
                values.extend(["--publication", operation, "--manifest", manifest.as_str()]);
            }
            let Command::Recover(args) = parse(&values).unwrap().into_command() else {
                panic!("recover must dispatch Recover");
            };
            assert_eq!(args.upload, id);
            assert_eq!(args.publication, direct.then(|| operation.parse().unwrap()));
            assert_eq!(
                args.manifest.as_deref(),
                direct.then_some(manifest.as_str())
            );
        }
        for values in [
            vec!["status", "--upload", id, "--publication", id],
            vec!["recover"],
            vec![
                "recover",
                "--publication",
                operation,
                "--manifest",
                &manifest,
            ],
            vec!["recover", "--publication", id, "--upload", id],
            vec!["recover", "--upload", id, "--manifest", &manifest],
        ] {
            assert!(parse(&values).is_err(), "{values:?}");
        }
    }

    #[test]
    fn root_push_arguments_cannot_be_mixed_with_subcommands() {
        for values in [
            vec!["--site", "example", "releases"],
            vec!["--target", "dev", "push"],
            vec!["--branch", "main", "push"],
            vec!["--url", "https://dash.dev.example", "releases"],
            vec!["--directory", "output", "releases"],
            vec!["output", "releases"],
            vec!["--cdn-prefix", "assets/", "push"],
            vec!["--no-cdn", "push"],
            vec!["--dry-run", "push"],
            vec!["--timings", "push"],
            vec!["--timings", "releases"],
            vec!["--concurrency", "4", "push"],
            vec!["--json", "cdn-url"],
            vec!["--expect-site", "example", "site-status"],
        ] {
            assert!(parse(&values).is_err(), "{values:?}");
        }
    }

    #[test]
    fn positional_push_distinguishes_names_from_paths() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(
            cwd.join("project.toml"),
            r#"
[takeoff]
default = "https://prod.example/site"
dev = "https://dev.example/site"
"#,
        )
        .unwrap();
        let resolve = |values: &[&str]| {
            let mut values = values.to_vec();
            values.extend(["--branch", "main"]);
            let Command::Push(args) = parse(&values).unwrap().into_command() else {
                panic!("expected push");
            };
            args.transfer.resolve(cwd)
        };
        let check = |values: &[&str], target: Option<&str>, directory: &str| {
            let push = resolve(values).unwrap();
            assert_eq!(push.options.target.as_deref(), target, "{values:?}");
            assert_eq!(push.directory, cwd.join(directory), "{values:?}");
        };
        check(&["push"], None, "_site");
        check(&["dev"], None, "dev");
        check(&["push", "dev"], Some("dev"), "_site");
        check(&["push", "dev", "--directory", "out"], Some("dev"), "out");
        assert!(resolve(&["push", "missing"])
            .err()
            .unwrap()
            .contains("missing"));

        std::fs::create_dir(cwd.join("out")).unwrap();
        check(&["push", "out"], None, "out");
        std::fs::create_dir(cwd.join("dev")).unwrap();
        assert!(resolve(&["push", "dev"])
            .err()
            .unwrap()
            .contains("--target dev"));
        check(&["push", "--target", "dev"], Some("dev"), "_site");
        check(&["push", "--target", "dev", "dev"], Some("dev"), "dev");
        check(&["push", "./dev"], None, "dev");
        check(&["push", "dev/"], None, "dev");
        for args in [
            ["push", "out", "--directory", "other"],
            ["push", "--directory", "other", "out"],
        ] {
            assert!(resolve(&args).err().unwrap().contains("--directory"));
        }
    }

    #[test]
    fn deployment_source_and_cdn_conflicts_are_rejected() {
        for values in [
            vec!["output", "--directory", "other"],
            vec!["--directory", "other", "output"],
            vec!["--no-cdn", "--cdn-prefix", "assets/"],
            vec!["--cdn-prefix", "assets/", "--no-cdn"],
            vec!["push", "--no-cdn", "--cdn-prefix", "assets/"],
            vec!["push", "--cdn-prefix", "assets/", "--no-cdn"],
        ] {
            let error = parse(&values).err().unwrap();
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{values:?}");
        }
    }

    #[test]
    fn root_and_subcommand_help_remain_available() {
        for values in [
            vec!["--help"],
            vec!["push", "--help"],
            vec!["help", "push"],
            vec!["target", "--help"],
            vec!["target", "add", "--help"],
            vec!["target", "list", "--help"],
            vec!["target", "rename", "--help"],
            vec!["target", "set-url", "--help"],
            vec!["target", "remove", "--help"],
            vec!["releases", "--help"],
            vec!["status", "--help"],
            vec!["recover", "--help"],
            vec!["rollback", "--help"],
            vec!["cdn-url", "--help"],
            vec!["prepare-deploy", "--help"],
            vec!["site-status", "--help"],
        ] {
            assert_eq!(
                parse(&values).err().unwrap().kind(),
                ErrorKind::DisplayHelp,
                "{values:?}"
            );
        }
    }

    #[test]
    fn root_push_and_releases_use_namespaced_config_and_cli_overrides() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(
            cwd.path().join("project.toml"),
            "[takeoff.default]\nurl = 'https://configured.example'\nsite = 'configured'\nbranch = 'preview'\ndirectory = 'output'\ncdn_prefixes = ['media/']\n",
        )
        .unwrap();
        for prefix in [vec![], vec!["push"]] {
            let Command::Push(args) = parse(&prefix).unwrap().into_command() else {
                panic!("root and push must both dispatch push");
            };
            let resolved = args.transfer.resolve(cwd.path()).unwrap();
            assert_eq!(resolved.url, "https://configured.example");
            assert_eq!(resolved.options.site, "configured");
            assert_eq!(resolved.options.branch, "preview");
            assert_eq!(resolved.directory, cwd.path().join("output"));
            assert_eq!(resolved.options.cdn_prefixes, ["media/"]);

            let mut values = prefix;
            values.extend([
                "--url",
                "https://explicit.example",
                "--site",
                "explicit",
                "--branch",
                "main",
                "--directory",
                "explicit-output",
                "--no-cdn",
            ]);
            let Command::Push(args) = parse(&values).unwrap().into_command() else {
                panic!("root and push flags must both dispatch push");
            };
            let resolved = args.transfer.resolve(cwd.path()).unwrap();
            assert_eq!(resolved.url, "https://explicit.example");
            assert_eq!(resolved.options.site, "explicit");
            assert_eq!(resolved.options.branch, "main");
            assert_eq!(resolved.directory, cwd.path().join("explicit-output"));
            assert!(resolved.options.cdn_prefixes.is_empty());
        }
        for (values, url, site, target) in [
            (
                vec!["releases"],
                "https://configured.example",
                "configured",
                "preview",
            ),
            (
                vec![
                    "releases",
                    "--url",
                    "https://explicit.example",
                    "--site",
                    "explicit",
                    "--branch",
                    "main",
                ],
                "https://explicit.example",
                "explicit",
                "main",
            ),
        ] {
            let Command::Releases(args) = parse(&values).unwrap().into_command() else {
                panic!("releases must retain its connection arguments");
            };
            let connection = args.resolve(cwd.path()).unwrap();
            assert_eq!(connection.url, url);
            assert_eq!(connection.site, site);
            assert_eq!(connection.branch, target);
        }
    }
}
