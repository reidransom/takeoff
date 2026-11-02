mod config;
use clap::{Args, Parser, Subcommand};
use deploy_client::{dry_run_directory, operations, push_directory};

#[derive(Parser)]
#[command(name = "takeoff")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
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
    match Cli::parse().command {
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
