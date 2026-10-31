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
    #[arg(
        long,
        help = "Private CAS and candidate storage root (use a fresh root for cutover)"
    )]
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
    let root_path = cli.root.canonicalize()?;
    let cdn_path = cli.cdn_root.canonicalize()?;
    if root_path.starts_with(&cdn_path) || cdn_path.starts_with(&root_path) {
        return Err("root and cdn-root must be disjoint directories".into());
    }
    if storage::inventory(&root)?
        .iter()
        .any(|p| !p.starts_with("blobs/") && !p.starts_with("staging/") && !p.starts_with("work/"))
    {
        return Err("root contains an old mutable tree; use a fresh transfer root".into());
    }
    let listener = tokio::net::TcpListener::bind(cli.listen).await?;
    let state = Arc::new(plans::State::new(
        root,
        cdn,
        format!("http://{}", listener.local_addr()?),
    )?);
    let app = Router::new()
        .route("/v0/inspect", post(plans::inspect))
        .route("/v0/plan", post(plans::plan))
        .route("/v0/plans/{id}/blobs/{sha256}", put(uploads::site))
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

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rejects_overlapping_roots_and_legacy_content() {
        let d = tempfile::tempdir().unwrap();
        for (root, cdn) in [
            (d.path().join("same"), d.path().join("same")),
            (d.path().join("ancestor"), d.path().join("ancestor/cdn")),
            (d.path().join("reverse/root"), d.path().join("reverse")),
        ] {
            let error = run(Cli {
                listen: "127.0.0.1:0".parse().unwrap(),
                root,
                cdn_root: cdn,
            })
            .await
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "root and cdn-root must be disjoint directories"
            );
        }
        let root = d.path().join("legacy");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("release.json"), b"old metadata").unwrap();
        assert_eq!(
            run(Cli {
                listen: "127.0.0.1:0".parse().unwrap(),
                root: root.clone(),
                cdn_root: d.path().join("cdn")
            })
            .await
            .unwrap_err()
            .to_string(),
            "root contains an old mutable tree; use a fresh transfer root"
        );
        assert_eq!(
            std::fs::read(root.join("release.json")).unwrap(),
            b"old metadata"
        );
    }
}
