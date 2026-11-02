mod collection;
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
    #[command(flatten)]
    limits: plans::Limits,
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
    let listener = tokio::net::TcpListener::bind(cli.listen).await?;
    let max_manifest_bytes = cli.limits.max_manifest_bytes;
    let state = Arc::new(plans::State::with_limits(
        root,
        cdn,
        format!("http://{}", listener.local_addr()?),
        cli.limits,
    )?);
    let app = app(state.clone(), max_manifest_bytes);
    eprintln!("listening on {}", listener.local_addr()?);
    tokio::select! {
        result = async {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await
        } => result?,
        _ = state.expire_plans() => {},
    }
    Ok(())
}
fn app(state: Arc<plans::State>, max_manifest_bytes: usize) -> Router {
    Router::new()
        .route("/v0/inspect", post(plans::inspect))
        .route("/v0/plan", post(plans::plan_http))
        .route("/v0/gc", post(collection::collect))
        .route("/v0/plans/{id}", get(plans::status).delete(plans::delete))
        .route("/v0/plans/{id}/blobs/{sha256}", put(uploads::site))
        .route(
            "/v0/s3/object/{*key}",
            get(uploads::get_object).put(uploads::object),
        )
        .route("/v0/s3/multipart/{id}/{number}", put(multipart::part))
        .route("/v0/multipart/complete", post(multipart::complete))
        .route("/v0/plans/{id}/finalize", post(finalize::finalize))
        .layer(DefaultBodyLimit::max(max_manifest_bytes))
        .with_state(state)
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
                limits: plans::Limits::default(),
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
                cdn_root: d.path().join("cdn"),
                limits: plans::Limits::default(),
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
    #[tokio::test]
    async fn json_body_limit_rejects_before_plan_admission_at_exact_boundary() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let d = tempfile::tempdir().unwrap();
        let state = Arc::new(
            plans::State::new(
                storage::directory(&d.path().join("root")).unwrap(),
                storage::directory(&d.path().join("cdn")).unwrap(),
                "http://127.0.0.1:1".into(),
            )
            .unwrap(),
        );
        let body = br#"{"site":"local","target":"live","files":[]}"#;
        for (limit, expected) in [(body.len() - 1, "413"), (body.len(), "200")] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let router = app(state.clone(), limit);
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            let headers = format!("POST /v0/plan HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                stream.read_to_end(&mut response),
            )
            .await
            .unwrap()
            .unwrap();
            server.abort();
            assert!(String::from_utf8(response)
                .unwrap()
                .starts_with(&format!("HTTP/1.1 {expected}")));
            assert_eq!(
                state.registry.lock().await.plans.len(),
                usize::from(expected == "200")
            );
        }
    }
}
