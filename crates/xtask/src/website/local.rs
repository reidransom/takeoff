//! Real CLI preflight checks. Publication acceptance belongs to the Dash runtime.
use super::*;
use std::{
    net::TcpListener,
    os::unix::fs::symlink,
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

struct Tripwire {
    origin: String,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Tripwire {
    fn new() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let observed = requests.clone();
        let stopped = stop.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok(_) => {
                        observed.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => panic!("tripwire listener failed: {e}"),
                }
            }
        });
        Ok(Self {
            origin,
            requests,
            stop,
            worker: Some(worker),
        })
    }
}
impl Drop for Tripwire {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn run_command(command: &mut Command) -> Result<Output> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().ok_or("missing client stdout")?;
    let mut stderr = child.stderr.take().ok_or("missing client stderr")?;
    let out = thread::spawn(move || {
        let mut bytes = vec![];
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let err = thread::spawn(move || {
        let mut bytes = vec![];
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("actual client preflight timed out".into());
        }
        thread::sleep(Duration::from_millis(10));
    };
    Ok(Output {
        status,
        stdout: out.join().map_err(|_| "stdout reader panicked")??,
        stderr: err.join().map_err(|_| "stderr reader panicked")??,
    })
}
fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let path = entry?.path();
        let target = destination.join(path.file_name().ok_or("missing filename")?);
        if path.is_dir() {
            copy_tree(&path, &target)?;
        } else {
            fs::copy(path, target)?;
        }
    }
    Ok(())
}
pub fn preflight(client: &Path, evidence: &Path) -> Result<()> {
    let evidence = outside(evidence, &repo().join("takeoff-test"))?;
    let client = client.canonicalize()?;
    require(
        client.is_file(),
        "build the actual takeoff executable first",
    )?;
    let work = tempfile::Builder::new()
        .prefix("takeoff-negative-")
        .tempdir()?;
    let pristine = work.path().join("pristine");
    let expected = generate(&pristine, "A", &work.path().join("inventory.json"))?;
    let tripwire = Tripwire::new()?;
    let requests = tripwire.requests.clone();
    // Exercise target resolution in a directory with no checkout or executable PATH.
    fs::write(
        work.path().join("project.toml"),
        "[takeoff.dev]\nsite = \"takeoff-fixture\"\nbranch = \"preflight\"\napi_key_env = \"FIXTURE_KEY\"\n",
    )?;
    let mut observations = vec![];
    for case in [
        "omitted-prefix",
        "root-symlink",
        "root-file",
        "file-symlink",
        "directory-symlink",
        "fifo",
        "backslash",
    ] {
        let source = work.path().join(case);
        copy_tree(&pristine, &source)?;
        let mut argument = source.clone();
        match case {
            "root-symlink" => {
                argument = work.path().join("linked-root");
                symlink(&source, &argument)?;
            }
            "root-file" => argument = source.join("index.html"),
            "file-symlink" => symlink(pristine.join("index.html"), source.join("linked-file"))?,
            "directory-symlink" => symlink(pristine.join("docs"), source.join("linked-directory"))?,
            "fifo" => {
                let name =
                    std::ffi::CString::new(source.join("pipe").as_os_str().as_encoded_bytes())?;
                require(
                    unsafe { libc::mkfifo(name.as_ptr(), 0o600) } == 0,
                    "mkfifo failed",
                )?;
            }
            "backslash" => fs::write(source.join("unsafe\\name.txt"), b"not a wire path")?,
            _ => {}
        }
        // /v0 is tested only as a rejected endpoint, never as staging authority.
        for (protocol, suffix) in [("authenticated-daemon", ""), ("unsupported-v0", "/v0")] {
            let mut args = vec![
                "push".into(),
                argument.to_string_lossy().into_owned(),
                "--url".into(),
                format!("{}{suffix}", tripwire.origin),
                "--expect-site".into(),
                "takeoff-fixture".into(),
                "--target".into(),
                "dev".into(),
            ];
            if case == "omitted-prefix" {
                args.push("--no-cdn".into());
            } else {
                args.extend(["--cdn-prefix".into(), CDN_PREFIX.into()]);
            }
            let output = run_command(
                Command::new(&client)
                    .args(&args)
                    .current_dir(work.path())
                    .env_clear()
                    .env("PATH", work.path())
                    .env("FIXTURE_KEY", "inert-preflight-token"),
            )?;
            require(
                !output.status.success(),
                format!("invalid source accepted: {case}/{protocol}"),
            )?;
            require(
                requests.load(Ordering::SeqCst) == 0,
                "invalid source reached network",
            )?;
            let stdout = String::from_utf8(output.stdout)?;
            let stderr = String::from_utf8(output.stderr)?;
            require(
                !stdout.contains("inert-preflight-token")
                    && !stderr.contains("inert-preflight-token"),
                "preflight leaked token",
            )?;
            // A target, branch or credential error would also make zero requests.
            let expected_reason = match case {
                "omitted-prefix" => "outside every --cdn-prefix",
                "root-symlink" | "root-file" => "source must be a directory",
                "backslash" => "path contains a backslash",
                _ => "symlinks and special files",
            };
            require(
                stderr.contains(expected_reason),
                format!("invalid source check was not reached: {case}/{protocol}"),
            )?;
            observations.push(json!({"case":case,"protocol":protocol,"command":args,"returncode":output.status.code().unwrap_or(-1),"requests":0,"stderr":stderr.trim()}));
        }
    }
    require(
        scan(&pristine)?.0 == expected,
        "preflight modified pristine source",
    )?;
    drop(tripwire);
    require(
        requests.load(Ordering::SeqCst) == 0,
        "preflight contacted tripwire",
    )?;
    write_json(
        &evidence,
        &json!({"cases":observations,"requests":0,"pristine_unchanged":true,"limitations":"Preflight only; real publication acceptance runs with TestConfig Dash/PostgreSQL/Caddy"}),
    )?;
    println!(
        "Rejected 14 actual CLI cases with zero network requests; evidence: {}",
        evidence.display()
    );
    Ok(())
}
