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
        Command::Push { directory, url } => match deploy_client::push_directory(&directory, &url) {
            Ok(count) => println!("pushed {count} files"),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        },
    }
}
