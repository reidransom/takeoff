mod config;
use clap::{parser::ValueSource, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use deploy_client::{dry_run_directory, operations, push_directory};

#[derive(Parser)]
#[command(
    name = "takeoff",
    about = "Deploy a site using a named environment and the current Git branch",
    after_help = "Settings: CLI flags override [takeoff.<target>] in ./project.toml; --target defaults to default. --branch defaults to the configured branch, then the current Git branch. Authentication: configured api_key_env selects a required token variable; otherwise DASH_API_TOKEN overrides api_key in ~/.config/dash/credentials.toml. With no subcommand, deploy using push."
)]
struct Cli {
    #[command(flatten)]
    push: config::PushArgs,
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
        let mut command = Self::command();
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

    fn into_command(self) -> Command {
        self.command.unwrap_or(Command::Push(self.push))
    }
}
#[derive(Subcommand)]
enum Command {
    /// Deploy using flags, project.toml [takeoff.<target>] settings, or built-in defaults
    Push(config::PushArgs),
    /// Inspect retained releases and the current selection/generation snapshot
    Releases(config::ConnectionArgs),
    /// Observe a historical Dash publication or rollback; never performs recovery
    Status(StatusArgs),
    /// Explicitly recover the same Dash publication without scanning or uploading
    Recover(RecoverArgs),
    /// Select an explicit retained release using a generation-bound operation UUID
    Rollback(RollbackArgs),
}
#[derive(Args)]
#[group(required = true, multiple = false)]
struct IdentifierArgs {
    #[arg(long)]
    publication: Option<uuid::Uuid>,
    #[arg(long)]
    operation: Option<uuid::Uuid>,
    #[arg(long)]
    upload: Option<uuid::Uuid>,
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
    #[arg(long, requires_all = ["deploy", "manifest"])]
    publication: Option<uuid::Uuid>,
    /// Recover through takeoffd using the original transfer identity
    #[arg(
        long,
        required_unless_present = "publication",
        conflicts_with = "publication"
    )]
    upload: Option<uuid::Uuid>,
    /// Original completed build identity for direct Dash recovery
    #[arg(long, requires = "publication")]
    deploy: Option<uuid::Uuid>,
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
fn print_json(value: &impl serde::Serialize) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    match Cli::parse().into_command() {
        Command::Push(args) => {
            let resolved = args.resolve(&cwd)?;
            if resolved.dry_run {
                print_json(&dry_run_directory(
                    &resolved.directory,
                    &resolved.url,
                    &resolved.options,
                )?)?;
            } else {
                let summary =
                    push_directory(&resolved.directory, &resolved.url, &resolved.options)?;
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
        Command::Releases(args) => {
            let c = args.resolve(&cwd)?;
            print_json(&operations::releases(
                &c.url,
                &c.site,
                &c.branch,
                c.api_key_env.as_deref(),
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
                    &upload.to_string(),
                    c.api_key_env.as_deref(),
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
                    c.api_key_env.as_deref(),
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
                        deploy_id: &args.deploy.expect("required deploy").to_string(),
                        manifest_id: args.manifest.as_deref().expect("required manifest"),
                    },
                    c.api_key_env.as_deref(),
                    c.target.as_deref(),
                )?)?;
            } else {
                print_json(&operations::recover_upload(
                    &c.url,
                    &c.site,
                    &c.branch,
                    &args.upload.expect("required upload").to_string(),
                    c.api_key_env.as_deref(),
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
                c.api_key_env.as_deref(),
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
            "--target=dev",
            "--branch=main",
            "--directory=output",
            "--url=https://dash.dev.example",
            "--cdn-prefix=media/",
            "--dry-run",
            "--checksum",
            "--timings",
        ])
        .unwrap()
        .into_command() else {
            panic!("root deployment flags must dispatch push");
        };
        assert_eq!(args.site.as_deref(), Some("example"));
        assert_eq!(args.target.as_deref(), Some("dev"));
        assert_eq!(args.branch.as_deref(), Some("main"));
        assert_eq!(
            args.directory.as_deref(),
            Some(std::path::Path::new("output"))
        );
        assert_eq!(args.url.as_deref(), Some("https://dash.dev.example"));
        assert_eq!(args.cdn_prefix, ["media/"]);
        assert!(args.dry_run);
        assert!(args.checksum);
        assert!(args.timings);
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
            assert_eq!(
                args.positional_directory.as_deref(),
                Some(std::path::Path::new("output"))
            );
            assert_eq!(args.site.as_deref(), Some("example"));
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
            parse(&[
                "recover",
                "--publication",
                id,
                "--deploy",
                id,
                "--manifest",
                &"a".repeat(64)
            ])
            .unwrap()
            .into_command(),
            Command::Recover(_)
        ));
        assert!(matches!(
            parse(&["rollback", "--release", "1", "--expected-generation", "0"])
                .unwrap()
                .into_command(),
            Command::Rollback(_)
        ));
    }

    #[test]
    fn daemon_inspection_and_recovery_require_unambiguous_identity() {
        let id = "00000000-0000-4000-8000-000000000001";
        assert!(matches!(
            parse(&["status", "--upload", id]).unwrap().into_command(),
            Command::Status(_)
        ));
        assert!(matches!(
            parse(&["recover", "--upload", id]).unwrap().into_command(),
            Command::Recover(_)
        ));
        for values in [
            vec!["status", "--upload", id, "--publication", id],
            vec!["recover", "--publication", id, "--upload", id],
            vec!["recover", "--upload", id, "--manifest", "digest"],
            vec!["commit", "--deployment", id],
        ] {
            assert!(parse(&values).is_err());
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
        ] {
            assert!(parse(&values).is_err(), "{values:?}");
        }
    }

    #[test]
    fn deployment_source_and_cdn_conflicts_are_rejected() {
        for prefix in [vec![], vec!["push"]] {
            for conflicting in [
                vec!["output", "--directory", "other"],
                vec!["--directory", "other", "output"],
                vec!["--no-cdn", "--cdn-prefix", "assets/"],
                vec!["--cdn-prefix", "assets/", "--no-cdn"],
            ] {
                let values: Vec<_> = prefix.iter().chain(&conflicting).copied().collect();
                let error = parse(&values).err().unwrap();
                assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{values:?}");
            }
        }
    }

    #[test]
    fn root_and_subcommand_help_remain_available() {
        for values in [
            vec!["--help"],
            vec!["push", "--help"],
            vec!["help", "push"],
            vec!["releases", "--help"],
            vec!["status", "--help"],
            vec!["recover", "--help"],
            vec!["rollback", "--help"],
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
            let resolved = args.resolve(cwd.path()).unwrap();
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
            let resolved = args.resolve(cwd.path()).unwrap();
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
