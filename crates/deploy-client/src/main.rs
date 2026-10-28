use std::path::PathBuf;

use clap::{Parser, Subcommand};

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
    },
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Push { directory, url } => {
            println!("directory={} url={url}", directory.display());
        }
    }
}
