mod docker_smoke;
mod package_binaries;
mod publish_release;
mod release_targets;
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
    /// Smoke the locally built server image (requires Docker).
    DockerSmoke {
        #[arg(long)]
        daemon_image: String,
        #[arg(long)]
        test_image: String,
    },
    /// Print the client cross-build matrix for the release builder.
    ReleaseTargets,
    /// Package the complete standalone release into reproducible assets.
    PackageBinaries {
        #[arg(long)]
        version: String,
        #[arg(long)]
        binaries_dir: std::path::PathBuf,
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
}

fn main() {
    let result = match Cli::parse().command {
        Command::DockerSmoke {
            daemon_image,
            test_image,
        } => docker_smoke::run(&daemon_image, &test_image),
        Command::ReleaseTargets => {
            for package in release_targets::PACKAGES
                .iter()
                .filter(|p| p.target.is_some())
            {
                println!(
                    "{} {} {} {}",
                    package.platform,
                    package.target.unwrap(),
                    package.cpu.unwrap_or("-"),
                    package.binary
                );
            }
            Ok(())
        }
        Command::PackageBinaries {
            version,
            binaries_dir,
            output_dir,
        } => package_binaries::run(&version, &binaries_dir, &output_dir),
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
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
