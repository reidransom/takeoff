mod destination;
mod storage;
mod plans;

use std::fs::{File, OpenOptions};
use std::net::SocketAddr;
use std::os::fd::IntoRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::routing::put;
use axum::Router;
use clap::Parser;
use deploy_core::validate_relative_path;
use http_body_util::BodyExt;
use tokio::io::AsyncWriteExt;

const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Parser)]
struct Cli {
    #[arg(long)]
    listen: SocketAddr,
    #[arg(long)]
    cdn_root: PathBuf,
    #[arg(long)]
    root: PathBuf,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run(Cli::parse()).await {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    if !cli.listen.ip().is_loopback() {
        return Err("listen address must be loopback".into());
    }
    // Only this operator-supplied path may use path-based filesystem operations.
    std::fs::create_dir_all(&cli.root)?;
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(&cli.root)?;
    let cdn = storage::directory(&cli.cdn_root)?;
    let staging_path = cli.root.with_file_name(format!("{}.staging", cli.root.file_name().ok_or("root must have a name")?.to_string_lossy()));
    let staging = storage::directory(&staging_path)?;
    let listener = tokio::net::TcpListener::bind(cli.listen).await?;
    let state = Arc::new(plans::State::new(root, cdn, staging, format!("http://{}", listener.local_addr()?))?);
    let app = Router::new()
        .route("/v0/plan", axum::routing::post(plans::plan))
        .layer(DefaultBodyLimit::disable())
        .with_state(state);
    eprintln!("listening on {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                eprintln!("failed to install Ctrl-C handler: {error}");
            }
        })
        .await?;
    Ok(())
}

async fn receive(
    State(root): State<Arc<File>>,
    Path(path): Path<String>,
    mut body: Body,
) -> Result<StatusCode, StatusCode> {
    validate_relative_path(&path).map_err(|_| StatusCode::BAD_REQUEST)?;
    let file = tokio::task::spawn_blocking(move || destination::open(&root, &path))
        .await
        .map_err(io_failure)?
        .map_err(|error| match error {
            destination::OpenError::Unsafe => StatusCode::BAD_REQUEST,
            destination::OpenError::Io(error) => io_failure(error),
        })?;
    let mut file = tokio::fs::File::from_std(file);
    let mut received = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(io_failure)?;
        if let Ok(chunk) = frame.into_data() {
            if chunk.len() > MAX_FILE_BYTES - received {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            received += chunk.len();
            file.write_all(&chunk).await.map_err(io_failure)?;
        }
    }
    // Tokio writes can still be pending when write_all returns. Flush before
    // converting back, then close explicitly before acknowledging the upload.
    file.flush().await.map_err(io_failure)?;
    let fd = file.into_std().await.into_raw_fd();
    // SAFETY: into_raw_fd transfers sole ownership; close is attempted once.
    if unsafe { libc::close(fd) } == -1 {
        return Err(io_failure(std::io::Error::last_os_error()));
    }
    Ok(StatusCode::NO_CONTENT)
}

fn io_failure(error: impl std::fmt::Display) -> StatusCode {
    eprintln!("receiver I/O failure: {error}");
    StatusCode::INTERNAL_SERVER_ERROR
}
