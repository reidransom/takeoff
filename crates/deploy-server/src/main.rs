mod finalize;
mod multipart;
mod plans;
mod storage;
mod uploads;
use axum::{
    extract::DefaultBodyLimit,
    routing::{get, post, put},
    Router,
};
use clap::Parser;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
#[derive(Parser)]
struct Cli {
    #[arg(long)]
    listen: SocketAddr,
    #[arg(long)]
    root: PathBuf,
    #[arg(long)]
    cdn_root: PathBuf,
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
    let root = storage::directory(&cli.root)?;
    let cdn = storage::directory(&cli.cdn_root)?;
    let stage = cli.root.with_file_name(format!(
        "{}.staging",
        cli.root
            .file_name()
            .ok_or("root must have a name")?
            .to_string_lossy()
    ));
    let listener = tokio::net::TcpListener::bind(cli.listen).await?;
    let state = Arc::new(plans::State::new(
        root,
        cdn,
        storage::directory(&stage)?,
        format!("http://{}", listener.local_addr()?),
    )?);
    let app = Router::new()
        .route("/v0/plan", post(plans::plan))
        .route("/v0/files/{*path}", put(uploads::site))
        .route(
            "/v0/s3/object/{*key}",
            get(uploads::get_object).put(uploads::object),
        )
        .route("/v0/s3/multipart/{id}/{number}", put(multipart::part))
        .route("/v0/multipart/complete", post(multipart::complete))
        .route("/v0/plans/{id}/finalize", post(finalize::finalize))
        .layer(DefaultBodyLimit::disable())
        .with_state(state);
    eprintln!("listening on {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
