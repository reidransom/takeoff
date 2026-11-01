mod config;
use clap::{Parser, Subcommand};
use deploy_client::{dry_run_directory, push_directory};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Push(config::PushArgs),
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let Command::Push(args) = Cli::parse().command;
    let resolved = args.resolve(&std::env::current_dir()?)?;
    if resolved.dry_run {
        let summary = dry_run_directory(&resolved.directory, &resolved.url, &resolved.options)?;
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        let summary = push_directory(&resolved.directory, &resolved.url, &resolved.options)?;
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
    }
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
