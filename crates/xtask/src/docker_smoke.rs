use crate::Result;
use serde_json::Value;
use std::{
    io::Read,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const LABEL: &str = "dev.takeoff.docker-smoke";
fn require(ok: bool, message: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(message.into().into())
    }
}

// Inherit the CLI environment, including remote daemon/context/TLS settings.
pub(super) fn docker(args: &[&str], timeout: u64, check: bool) -> Result<Output> {
    let mut child = Command::new("docker")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().ok_or("missing stdout")?;
    let mut stderr = child.stderr.take().ok_or("missing stderr")?;
    // Drain both pipes concurrently: archives can exceed the pipe capacity.
    let out = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let err = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut expired = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            expired = true;
            child.kill()?;
            break child.wait()?;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let output = Output {
        status,
        stdout: out.join().map_err(|_| "stdout reader panicked")??,
        stderr: err.join().map_err(|_| "stderr reader panicked")??,
    };
    require(!expired, format!("docker {} timed out", args.join(" ")))?;
    require(
        !check || status.success(),
        format!(
            "docker {} failed ({status}):\n{}{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    Ok(output)
}
fn d(args: &[&str]) -> Result<Output> {
    docker(args, 120, true)
}
fn value(args: &[&str]) -> Result<Value> {
    Ok(serde_json::from_slice(&d(args)?.stdout)?)
}
struct Resources {
    owner: String,
    containers: Vec<String>,
}
impl Resources {
    fn new() -> Self {
        Self {
            owner: Uuid::new_v4().simple().to_string(),
            containers: vec![],
        }
    }
    fn name(&self, suffix: &str) -> String {
        format!("takeoff-smoke-{}-{suffix}", self.owner)
    }
    fn create(&mut self, suffix: &str, args: &[&str]) -> Result<String> {
        let name = self.name(suffix);
        self.containers.push(name.clone());
        let label = format!("{LABEL}={}", self.owner);
        let mut command = vec![
            "create",
            "--name",
            &name,
            "--label",
            &label,
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
        ];
        command.extend_from_slice(args);
        d(&command)?;
        Ok(name)
    }
    fn run(&mut self, suffix: &str, args: &[&str]) -> Result<String> {
        let name = self.create(suffix, args)?;
        let output = docker(&["start", "--attach", &name], 120, true)?;
        let state = value(&["inspect", "--format", "{{json .State}}", &name])?;
        require(
            state["ExitCode"] == 0,
            format!("{name} failed: {}", String::from_utf8_lossy(&output.stderr)),
        )?;
        Ok(String::from_utf8(output.stdout)?)
    }
    fn owned(&self, kind: &str, name: &str) -> Result<bool> {
        let found = docker(&[kind, "inspect", name], 120, false)?;
        if !found.status.success() {
            return Ok(false);
        }
        let items: Value = serde_json::from_slice(&found.stdout)?;
        let labels = if kind == "container" {
            &items[0]["Config"]["Labels"]
        } else {
            &items[0]["Labels"]
        };
        require(
            labels[LABEL].as_str() == Some(&self.owner),
            format!("refusing unowned {kind} {name}"),
        )?;
        Ok(true)
    }
    fn diagnostics(&self) {
        for name in &self.containers {
            if matches!(self.owned("container", name), Ok(true)) {
                if let Ok(output) = docker(&["logs", "--tail=30", name], 120, false) {
                    eprintln!(
                        "Logs {name}:\n{}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
        }
    }
    fn cleanup(&self) -> Result<()> {
        let mut errors = Vec::new();
        for (kind, names) in [("container", &self.containers)] {
            for name in names.iter().rev() {
                let result: Result<()> = (|| {
                    if self.owned(kind, name)? {
                        let args = if kind == "container" {
                            vec![kind, "rm", "--force", name]
                        } else {
                            vec![kind, "rm", name]
                        };
                        d(&args)?;
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    errors.push(format!("{error}"));
                }
            }
        }
        require(
            errors.is_empty(),
            format!("cleanup failed: {}", errors.join("; ")),
        )
    }
}

pub fn run(client: &str, daemon: &str, test: &str) -> Result<()> {
    let mut resources = Resources::new();
    println!("Smoke ownership: {LABEL}={}", resources.owner);
    let result = smoke(client, daemon, test, &mut resources);
    if result.is_err() {
        resources.diagnostics();
    }
    let cleanup = resources.cleanup();
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => Err(format!("{error}; {cleanup}").into()),
        (Err(error), _) => Err(error),
        (_, cleanup) => cleanup,
    }
}

fn smoke(client: &str, daemon_image: &str, test: &str, r: &mut Resources) -> Result<()> {
    for (image, runtime) in [(client, true), (daemon_image, true), (test, false)] {
        let metadata = value(&["image", "inspect", image])?;
        println!(
            "Image {image}: ID={} RepoDigests={}",
            metadata[0]["Id"], metadata[0]["RepoDigests"]
        );
        if runtime {
            let user = metadata[0]["Config"]["User"].as_str().unwrap_or("");
            require(
                !user.is_empty() && !matches!(user.split(':').next(), Some("0" | "root")),
                "runtime image must default to nonroot",
            )?;
        }
    }
    for (suffix, image, command) in [
        ("client-help", client, "takeoff"),
        ("daemon-help", daemon_image, "takeoffd"),
    ] {
        let help = r.run(suffix, &["--network=none", image, "--help"])?;
        require(
            help.contains(command) && help.contains("Usage:"),
            "unexpected runtime help",
        )?;
    }
    println!("Image packaging smoke passed: nonroot metadata and executable help only; authenticated publication requires the local boundary fixture");
    Ok(())
}
