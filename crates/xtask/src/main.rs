mod docker_smoke;

use clap::{Parser, Subcommand};
type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

#[derive(Parser)]
#[command(about = "Non-shipping Takeoff development tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Smoke actual locally built images (requires Docker).
    DockerSmoke {
        #[arg(long)]
        client_image: String,
        #[arg(long)]
        daemon_image: String,
        #[arg(long)]
        test_image: String,
    },
    #[command(hide = true)]
    DockerProbe { mode: String },
}

fn main() {
    let result = match Cli::parse().command {
        Command::DockerSmoke {
            client_image,
            daemon_image,
            test_image,
        } => docker_smoke::run(&client_image, &daemon_image, &test_image),
        Command::DockerProbe { mode } => docker_smoke::probe(&mode),
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
