mod config;
use clap::{parser::ValueSource, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use deploy_client::{dry_run_directory, operations, push_directory};

#[derive(Parser)]
#[command(
    name = "takeoff",
    about = "Deploy a site (defaults: ./_site, current directory's site slug, live, assets/ CDN)",
    after_help = "Settings: CLI flags override [tool.takeoff] in ./project.toml, then built-in defaults. Dash credentials: ~/.config/dash/credentials.toml (DASH_API_TOKEN overrides api_key). With no subcommand, deploy using push."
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
    /// Deploy using flags, project.toml [tool.takeoff] settings, or built-in defaults
    Push(config::PushArgs),
    /// Inspect retained releases and the current selection/generation snapshot
    Releases(config::ConnectionArgs),
    /// Inspect a historical deployment or rollback operation; not proof it is still selected
    Status(StatusArgs),
    /// Retry commit of the same deployment without scanning or uploading
    Commit(CommitArgs),
    /// Select an explicit retained release using a generation-bound operation UUID
    Rollback(RollbackArgs),
}
#[derive(Args)]
#[group(required = true, multiple = false)]
struct IdentifierArgs {
    #[arg(long)]
    deployment: Option<uuid::Uuid>,
    #[arg(long)]
    operation: Option<uuid::Uuid>,
}
#[derive(Args)]
struct StatusArgs {
    #[command(flatten)]
    connection: config::ConnectionArgs,
    #[command(flatten)]
    identifier: IdentifierArgs,
}
#[derive(Args)]
struct CommitArgs {
    #[command(flatten)]
    connection: config::ConnectionArgs,
    #[arg(long)]
    deployment: uuid::Uuid,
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
                    "{} {} site files ({} blobs uploaded), {} cdn assets ({} multipart chunks)",
                    if summary.published {
                        "published"
                    } else {
                        "staged"
                    },
                    summary.site_files,
                    summary.site_blobs_uploaded,
                    summary.cdn_assets,
                    summary.multipart_parts
                );
                if summary.published {
                    eprintln!("Recorded publication success; inspect `takeoff releases` with the same URL/site/target options for current selection.");
                }
            }
        }
        Command::Releases(args) => {
            let c = args.resolve(&cwd)?;
            print_json(&operations::releases(&c.url, &c.site, &c.target)?)?;
        }
        Command::Status(args) => {
            let c = args.connection.resolve(&cwd)?;
            let rollback = args.identifier.operation.is_some();
            let id = args
                .identifier
                .operation
                .or(args.identifier.deployment)
                .expect("required identifier");
            print_json(&operations::status(
                &c.url,
                &c.site,
                &c.target,
                &id.to_string(),
                rollback,
            )?)?;
        }
        Command::Commit(args) => {
            let c = args.connection.resolve(&cwd)?;
            print_json(&operations::retry_commit(
                &c.url,
                &c.site,
                &c.target,
                &args.deployment.to_string(),
            )?)?;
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
                    operation_id: &id,
                    target: &c.target,
                    release_id: args.release,
                    expected_generation: args.expected_generation,
                },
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
            "--target=live",
            "--directory=output",
            "--url=https://dash.dev.example",
            "--cdn-prefix=media/",
            "--dry-run",
        ])
        .unwrap()
        .into_command() else {
            panic!("root deployment flags must dispatch push");
        };
        assert_eq!(args.site.as_deref(), Some("example"));
        assert_eq!(args.target.as_deref(), Some("live"));
        assert_eq!(
            args.directory.as_deref(),
            Some(std::path::Path::new("output"))
        );
        assert_eq!(args.url.as_deref(), Some("https://dash.dev.example"));
        assert_eq!(args.cdn_prefix, ["media/"]);
        assert!(args.dry_run);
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
            parse(&["status", "--deployment", id])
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
            parse(&["commit", "--deployment", id])
                .unwrap()
                .into_command(),
            Command::Commit(_)
        ));
        assert!(matches!(
            parse(&["rollback", "--release", "1", "--expected-generation", "0"])
                .unwrap()
                .into_command(),
            Command::Rollback(_)
        ));
    }

    #[test]
    fn root_push_arguments_cannot_be_mixed_with_subcommands() {
        for values in [
            vec!["--site", "example", "releases"],
            vec!["--target", "live", "push"],
            vec!["--url", "https://dash.dev.example", "releases"],
            vec!["--directory", "output", "releases"],
            vec!["output", "releases"],
            vec!["--cdn-prefix", "assets/", "push"],
            vec!["--no-cdn", "push"],
            vec!["--dry-run", "push"],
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
            vec!["commit", "--help"],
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
            "[tool.takeoff]\nurl = 'https://configured.example'\nsite = 'configured'\ntarget = 'preview'\ndirectory = 'output'\ncdn_prefixes = ['media/']\n",
        )
        .unwrap();
        for prefix in [vec![], vec!["push"]] {
            let Command::Push(args) = parse(&prefix).unwrap().into_command() else {
                panic!("root and push must both dispatch push");
            };
            let resolved = args.resolve(cwd.path()).unwrap();
            assert_eq!(resolved.url, "https://configured.example");
            assert_eq!(resolved.options.site, "configured");
            assert_eq!(resolved.options.target, "preview");
            assert_eq!(resolved.directory, cwd.path().join("output"));
            assert_eq!(resolved.options.cdn_prefixes, ["media/"]);

            let mut values = prefix;
            values.extend([
                "--url",
                "https://explicit.example",
                "--site",
                "explicit",
                "--target",
                "live",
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
            assert_eq!(resolved.options.target, "live");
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
                    "--target",
                    "live",
                ],
                "https://explicit.example",
                "explicit",
                "live",
            ),
        ] {
            let Command::Releases(args) = parse(&values).unwrap().into_command() else {
                panic!("releases must retain its connection arguments");
            };
            let connection = args.resolve(cwd.path()).unwrap();
            assert_eq!(connection.url, url);
            assert_eq!(connection.site, site);
            assert_eq!(connection.target, target);
        }
    }
}
