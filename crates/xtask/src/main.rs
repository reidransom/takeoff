mod docker_smoke;
mod package_binaries;
mod publish_release;
use xtask::website;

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
    /// Verify and publish packages to an existing Forgejo version tag.
    PublishRelease {
        #[arg(long)]
        api_url: String,
        #[arg(long)]
        repository: String,
        #[arg(long)]
        tag: String,
        #[arg(long)]
        commit: String,
        #[arg(long)]
        assets_dir: std::path::PathBuf,
    },
    /// Generate an exact, ownership-checked public website fixture.
    WebsiteGenerate {
        #[arg(long, default_value = "A", value_parser = ["A", "B", "rename"])]
        revision: String,
        #[arg(long, default_value_os_t = website::repo().join("takeoff-test"))]
        destination: std::path::PathBuf,
        #[arg(long)]
        inventory: std::path::PathBuf,
    },
    /// Exercise real client/daemon staging and source-preview HTTP on loopback.
    WebsiteSmoke {
        #[arg(long, default_value_os_t = website::repo().join("takeoff-test"))]
        source: std::path::PathBuf,
        #[arg(long, default_value_os_t = website::repo().join("target/debug/takeoff"))]
        client: std::path::PathBuf,
        #[arg(long, default_value_os_t = website::repo().join("target/debug/takeoffd"))]
        server: std::path::PathBuf,
        #[arg(long)]
        evidence: std::path::PathBuf,
    },
    /// Reject fourteen invalid sources with the real client and zero connections.
    WebsitePreflight {
        #[arg(long, default_value_os_t = website::repo().join("target/debug/takeoff"))]
        client: std::path::PathBuf,
        #[arg(long)]
        evidence: std::path::PathBuf,
    },
    /// Exercise one explicitly owned, already-running Dash development fixture.
    WebsiteDevInstance {
        #[arg(long)]
        dash_root: std::path::PathBuf,
        #[arg(long)]
        dash_origin: String,
        #[arg(long)]
        descriptor: std::path::PathBuf,
        #[arg(long)]
        client: std::path::PathBuf,
        #[arg(long)]
        run_dir: std::path::PathBuf,
        #[arg(long)]
        evidence: std::path::PathBuf,
        #[arg(long)]
        preflight_only: bool,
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
        Command::PublishRelease {
            api_url,
            repository,
            tag,
            commit,
            assets_dir,
        } => publish_release::run(&api_url, &repository, &tag, &commit, &assets_dir),
        Command::WebsiteGenerate {
            revision,
            destination,
            inventory,
        } => website::generate_command(&destination, &revision, &inventory),
        Command::WebsiteSmoke {
            source,
            client,
            server,
            evidence,
        } => website::local::smoke(&source, &evidence, &client, &server),
        Command::WebsitePreflight { client, evidence } => {
            website::local::preflight(&client, &evidence)
        }
        Command::WebsiteDevInstance {
            dash_root,
            dash_origin,
            descriptor,
            client,
            run_dir,
            evidence,
            preflight_only,
        } => website::attached::run(website::attached::Args {
            dash_root,
            dash_origin,
            descriptor,
            client,
            run_dir,
            evidence,
            preflight_only,
        }),
        Command::DockerProbe { mode } => docker_smoke::probe(&mode),
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
