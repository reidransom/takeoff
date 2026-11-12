mod authenticated_uploads;
mod boundary_error;
mod collection;
mod daemon_hooks;
mod daemon_publication;
mod dash_authorization;
mod dash_callbacks;
mod finalize;
mod handoff;
mod multipart;
mod plans;
mod provider;
mod provider_transfers;
mod session_cleanup;
mod session_recovery;
mod storage;
mod transfer_inspection;
mod transfer_planning;
mod upload_sessions;
mod uploads;
use axum::{
    extract::DefaultBodyLimit,
    routing::{get, post, put},
    Router,
};
use clap::Parser;
use std::{
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};
#[derive(Parser)]
#[command(name = "takeoffd")]
#[command(group(clap::ArgGroup::new("listener").required(true).args(["listen", "socket"])))]
struct Cli {
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// Private Unix HTTP socket, created in an operator-provisioned directory.
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(
        long,
        help = "Private CAS and candidate storage root (use a fresh root for cutover)"
    )]
    root: PathBuf,
    #[arg(long)]
    cdn_root: PathBuf,
    #[command(flatten)]
    limits: plans::Limits,
    #[command(flatten)]
    authorization: dash_authorization::Configuration,
    #[command(flatten)]
    provider: provider::Configuration,
}
#[tokio::main]
async fn main() {
    if let Err(error) = run(Cli::parse()).await {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    if cli
        .listen
        .is_some_and(|address| !address.ip().is_loopback())
    {
        return Err("listen address must be loopback".into());
    }
    let root = storage::directory(&cli.root)?;
    let cdn = storage::directory(&cli.cdn_root)?;
    let root_path = cli.root.canonicalize()?;
    let cdn_path = cli.cdn_root.canonicalize()?;
    if root_path.starts_with(&cdn_path) || cdn_path.starts_with(&root_path) {
        return Err("root and cdn-root must be disjoint directories".into());
    }
    if let Some(path) = &cli.socket {
        if !path.is_absolute() {
            return Err("socket path must be absolute".into());
        }
        let parent = path
            .parent()
            .ok_or("socket requires a parent directory")?
            .canonicalize()?;
        if parent.starts_with(&root_path) || parent.starts_with(&cdn_path) {
            return Err("socket directory must be outside storage roots".into());
        }
    }
    let max_manifest_bytes = cli.limits.max_manifest_bytes;
    let provider = Arc::new(provider::Provider::from_configuration(cli.provider)?);
    match (cli.listen, cli.socket) {
        (Some(address), None) => {
            let listener = tokio::net::TcpListener::bind(address).await?;
            let state = Arc::new(plans::State::with_limits(
                root.try_clone()?,
                cdn,
                format!("http://{}", listener.local_addr()?),
                cli.limits.clone(),
            )?);
            let dash = dash_authorization::Dash::from_configuration(cli.authorization)?;
            dash.preflight().await?;
            let sessions =
                upload_sessions::Sessions::open(&root, cli.limits.clone(), dash.service_id())?;
            let boundary = Arc::new(authenticated_uploads::Boundary {
                dash,
                sessions,
                provider,
            });
            let router = authenticated_uploads::router(boundary.clone(), max_manifest_bytes);
            eprintln!("listening on {}", listener.local_addr()?);
            tokio::select! {
                result = axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown()) => result?,
                _ = state.expire_plans() => {},
                _ = boundary.cleanup_worker() => {},
            }
        }
        (None, Some(path)) => {
            let state = Arc::new(plans::State::with_limits(
                root.try_clone()?,
                cdn,
                "http://localhost".into(),
                cli.limits.clone(),
            )?);
            let dash = dash_authorization::Dash::from_configuration(cli.authorization)?;
            dash.preflight().await?;
            let sessions = upload_sessions::Sessions::open(&root, cli.limits, dash.service_id())?;
            let boundary = Arc::new(authenticated_uploads::Boundary {
                dash,
                sessions,
                provider,
            });
            let router = app(state.clone(), max_manifest_bytes).merge(
                authenticated_uploads::router(boundary.clone(), max_manifest_bytes),
            );
            let listener = unix_listener(&path)?;
            eprintln!("listening on {}", path.display());
            tokio::select! {
                result = axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown()) => result?,
                _ = state.expire_plans() => {},
                _ = boundary.cleanup_worker() => {},
            }
        }
        _ => return Err("exactly one of --listen or --socket is required".into()),
    }
    Ok(())
}
async fn shutdown() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = terminate.recv() => {},
    }
}
fn unix_listener(path: &Path) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    if !path.is_absolute() {
        return Err(std::io::Error::other("socket path must be absolute"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("socket requires a parent directory"))?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o007 != 0
    {
        return Err(std::io::Error::other(
            "socket directory must be owned and private",
        ));
    }
    // State already holds the exclusive transfer-root lock. Never remove a
    // foreign, live, or non-socket entry while recovering a stale own socket.
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
                return Err(std::io::Error::other("unsafe existing socket path"));
            }
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => return Err(std::io::Error::other("socket is already in use")),
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path)?;
                }
                Err(error) => return Err(error),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    Ok(listener)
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
    fn authorization(directory: &Path) -> dash_authorization::Configuration {
        let secret = directory.join("service-secret");
        std::fs::write(&secret, b"synthetic-service-secret-at-least-32-bytes").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        dash_authorization::Configuration {
            dash_origin: "http://127.0.0.1:9".into(),
            dash_service_id: "takeoff-test".into(),
            dash_service_secret_file: secret,
            provider_profile: "default".into(),
            handoff_namespace: "takeoff-v1".into(),
            dash_ca_file: None,
        }
    }
    #[tokio::test]
    async fn rejects_overlapping_roots_and_legacy_content() {
        let d = tempfile::tempdir().unwrap();
        for (root, cdn) in [
            (d.path().join("same"), d.path().join("same")),
            (d.path().join("ancestor"), d.path().join("ancestor/cdn")),
            (d.path().join("reverse/root"), d.path().join("reverse")),
        ] {
            let error = run(Cli {
                listen: Some("127.0.0.1:0".parse().unwrap()),
                socket: None,
                root,
                cdn_root: cdn,
                limits: plans::Limits::default(),
                authorization: authorization(d.path()),
                provider: provider::test_configuration(d.path()),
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
                listen: Some("127.0.0.1:0".parse().unwrap()),
                socket: None,
                root: root.clone(),
                cdn_root: d.path().join("cdn"),
                limits: plans::Limits::default(),
                authorization: authorization(d.path()),
                provider: provider::test_configuration(d.path()),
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
    async fn rejects_socket_inside_storage_before_starting() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let error = run(Cli {
            listen: None,
            socket: Some(root.join("private.sock")),
            root: root.clone(),
            cdn_root: d.path().join("cdn"),
            limits: plans::Limits::default(),
            authorization: authorization(d.path()),
            provider: provider::test_configuration(d.path()),
        })
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "socket directory must be outside storage roots"
        );
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }
    #[tokio::test]
    async fn unix_socket_serves_private_http_and_recovers_only_stale_owned_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = d.path().join("private.sock");
        std::fs::write(&path, b"sentinel").unwrap();
        assert!(unix_listener(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"sentinel");
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(d.path().join("missing"), &path).unwrap();
        assert!(unix_listener(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(unix_listener(Path::new("relative.sock")).is_err());
        let listener = unix_listener(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o660
        );
        assert!(unix_listener(&path).is_err());
        drop(listener);
        let exposed = d.path().join("exposed");
        std::fs::create_dir(&exposed).unwrap();
        std::fs::set_permissions(&exposed, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unix_listener(&exposed.join("private.sock")).is_err());
        assert!(!exposed.join("private.sock").exists());
        let listener = unix_listener(&path).unwrap();
        let state = Arc::new(
            plans::State::new(
                storage::directory(&d.path().join("root")).unwrap(),
                storage::directory(&d.path().join("cdn")).unwrap(),
                "http://localhost".into(),
            )
            .unwrap(),
        );
        let server =
            tokio::spawn(async move { axum::serve(listener, app(state, 4096)).await.unwrap() });
        let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
        let body = br#"{"site":"local","target":"live","files":[]}"#;
        stream.write_all(format!(
            "POST /v0/inspect HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len(),
        ).as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.ends_with(r#"{"missing_blobs":[]}"#));
        server.abort();
    }
    #[test]
    fn listener_configuration_requires_one_explicit_transport() {
        let roots = [
            "--root",
            "/transfer",
            "--cdn-root",
            "/cdn",
            "--dash-origin",
            "http://127.0.0.1:9",
            "--dash-service-id",
            "daemon",
            "--dash-service-secret-file",
            "/run/secret",
            "--provider-profile",
            "local",
            "--handoff-namespace",
            "takeoff-v1",
            "--provider-endpoint",
            "http://127.0.0.1:9",
            "--provider-bucket",
            "local",
            "--provider-region",
            "test",
            "--provider-credentials-file",
            "/run/provider-secret",
        ];
        assert!(Cli::try_parse_from(["takeoffd"].into_iter().chain(roots)).is_err());
        assert!(Cli::try_parse_from(
            [
                "takeoffd",
                "--listen",
                "127.0.0.1:1",
                "--socket",
                "/run/private.sock"
            ]
            .into_iter()
            .chain(roots)
        )
        .is_err());
        assert!(Cli::try_parse_from(
            ["takeoffd", "--socket", "/run/private.sock"]
                .into_iter()
                .chain(roots)
        )
        .is_ok());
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
