mod docker_smoke;
mod package_binaries;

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
    /// Package tested Linux/amd64 runtime executables into reproducible assets.
    PackageBinaries {
        #[arg(long)]
        version: String,
        #[arg(long)]
        client_image: String,
        #[arg(long)]
        daemon_image: String,
        #[arg(long)]
        output_dir: std::path::PathBuf,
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
        Command::PackageBinaries {
            version,
            client_image,
            daemon_image,
            output_dir,
        } => package_binaries::run(&version, &client_image, &daemon_image, &output_dir),
        Command::DockerProbe { mode } => docker_smoke::probe(&mode),
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
