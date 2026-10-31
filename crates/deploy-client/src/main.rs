use clap::{Parser, Subcommand};
use deploy_client::{push_directory, PushOptions};
use std::path::PathBuf;
#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Push {
        directory: PathBuf,
        #[arg(long)]
        url: String,
        #[arg(long)]
        site: String,
        #[arg(long, default_value = "live")]
        target: String,
        #[arg(long)]
        cdn_prefix: Vec<String>,
        #[arg(long,default_value_t=4,value_parser=clap::value_parser!(u32).range(1..))]
        concurrency: u32,
    },
}
fn main() {
    match Cli::parse().command {
        Command::Push {
            directory,
            url,
            site,
            target,
            cdn_prefix,
            concurrency,
        } => match push_directory(
            directory,
            &url,
            &PushOptions {
                site,
                target,
                cdn_prefixes: cdn_prefix,
                concurrency: concurrency as usize,
            },
        ) {
            Ok(summary) => println!(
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
            ),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        },
    }
}
