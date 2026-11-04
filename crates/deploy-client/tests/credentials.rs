use std::{
    io::{Read, Write},
    net::TcpListener,
    process::Command,
    thread,
    time::{Duration, Instant},
};

fn request(
    endpoint: impl FnOnce(&str) -> String,
    token: Option<&str>,
    project_url: bool,
    explicit_url: bool,
    dry_run: bool,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".config/dash");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("credentials.toml"),
        format!(
            "api_endpoint = {}\napi_key = file-token\n",
            endpoint(&origin)
        ),
    )
    .unwrap();
    if project_url {
        std::fs::write(
            home.path().join("project.toml"),
            format!(
                "[tool.takeoff]\nurl = '{}/api/v2'\n",
                if explicit_url {
                    "https://unused-project.example"
                } else {
                    &origin
                }
            ),
        )
        .unwrap();
    }
    std::fs::create_dir(home.path().join("_site")).unwrap();
    std::fs::write(home.path().join("_site/index.html"), "hello").unwrap();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "CLI never connected");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let n = stream.read(&mut buffer).unwrap();
            assert_ne!(n, 0, "incomplete request");
            bytes.extend_from_slice(&buffer[..n]);
            if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]);
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if bytes.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let body = if dry_run {
            r#"{"added":["index.html"],"changed":[],"removed":[],"missing_bytes":5}"#
        } else {
            r#"{"releases":[],"generation":0}"#
        };
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        String::from_utf8(bytes).unwrap()
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_takeoff"));
    command
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("DASH_API_TOKEN");
    if let Some(token) = token {
        command.env("DASH_API_TOKEN", token);
    }
    if dry_run {
        command.args(["--dry-run", "--no-cdn"]);
    } else {
        command.arg("releases");
    }
    command.args(["--site", "example"]);
    if explicit_url {
        command.args(["--url", &format!("{origin}/api/v2/")]);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    for secret in ["file-token", "environment-token"] {
        assert!(!stdout.contains(secret) && !stderr.contains(secret));
    }
    if dry_run {
        let summary: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(summary["added"], serde_json::json!(["index.html"]));
        assert_eq!(summary["missing_bytes"], 5);
    }
    server.join().unwrap()
}

#[test]
fn file_credentials_authenticate_planning_and_inspection_at_api_endpoint() {
    for dry_run in [true, false] {
        let received = request(
            |origin| format!("{origin}/api/v2"),
            None,
            false,
            false,
            dry_run,
        );
        let route = if dry_run {
            "plan"
        } else {
            "releases?target=live"
        };
        assert!(received.starts_with(&format!(
            "{} /api/v2/websites/example/sync/{route} HTTP/1.1\r\n",
            if dry_run { "POST" } else { "GET" }
        )));
        assert!(received
            .to_ascii_lowercase()
            .contains("authorization: bearer file-token\r\n"));
    }
}

#[test]
fn project_and_cli_urls_override_credentials_and_environment_overrides_key() {
    for (project, explicit) in [(true, false), (false, true), (true, true)] {
        let received = request(
            |_| "https://unused.example/api/v2".into(),
            Some("environment-token"),
            project,
            explicit,
            false,
        );
        assert!(received
            .starts_with("GET /api/v2/websites/example/sync/releases?target=live HTTP/1.1\r\n"));
        assert!(received
            .to_ascii_lowercase()
            .contains("authorization: bearer environment-token\r\n"));
        assert!(!received.contains("file-token"));
    }
}

#[test]
fn malformed_credentials_do_not_block_explicit_local_staging_or_leak_secrets() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".config/dash");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("credentials.toml"),
        "api_key = 'private-malformed-value",
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_takeoff"))
            .current_dir(home.path())
            .env("HOME", home.path())
            .env_remove("DASH_API_TOKEN")
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&["releases", "--site", "example"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("invalid ~/.config/dash/credentials.toml"));
    assert!(!stderr.contains("private-malformed-value"));
    let output = run(&[
        "releases",
        "--site",
        "example",
        "--url",
        "http://127.0.0.1/v0",
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("inspection and recovery require Dash, not /v0"));
    let output = Command::new(env!("CARGO_BIN_EXE_takeoff"))
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("DASH_API_TOKEN", "environment-token")
        .args(["releases", "--site", "example", "--url", "not-a-url"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("invalid endpoint URL"));
    assert!(!stderr.contains("credentials.toml"));
}
