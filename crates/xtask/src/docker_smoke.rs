use crate::Result;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::UnixStream,
    },
    path::{Component, Path},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const LABEL: &str = "dev.takeoff.docker-smoke";
const PORT: u16 = 18763;
const SITE: &str = "docker-smoke";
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
fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

type Files = BTreeMap<String, Vec<u8>>;
fn safe_name(path: &Path) -> Result<String> {
    require(
        !path.is_absolute()
            && !path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }),
        "unsafe Docker archive path",
    )?;
    Ok(path
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_str().ok_or("non UTF-8 archive path"))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join("/"))
}
fn archive_snapshot(raw: &[u8]) -> Result<(Files, BTreeSet<String>)> {
    let mut files = Files::new();
    let mut directories = BTreeSet::new();
    let mut links = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for entry in tar::Archive::new(raw).entries()? {
        let mut entry = entry?;
        let name = safe_name(&entry.path()?)?;
        if name.is_empty() {
            continue;
        }
        require(
            seen.insert(name.clone()),
            format!("duplicate archive entry {name}"),
        )?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            directories.insert(name);
        } else if kind.is_file() {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            files.insert(name, bytes);
        } else if kind.is_hard_link() {
            let target = entry.link_name()?.ok_or("missing hardlink target")?;
            links.insert(name, safe_name(&target)?);
        } else {
            return Err(format!("unexpected archive entry {name}").into());
        }
    }
    while !links.is_empty() {
        let before = links.len();
        links.retain(|name, target| {
            if let Some(bytes) = files.get(target).cloned() {
                files.insert(name.clone(), bytes);
                false
            } else {
                true
            }
        });
        require(links.len() < before, "unresolved Docker archive hardlink")?;
    }
    Ok((files, directories))
}
fn snapshot(container: &str, directory: &str) -> Result<(Files, BTreeSet<String>)> {
    archive_snapshot(&d(&["cp", &format!("{container}:{directory}/."), "-"])?.stdout)
}
fn expected_directories(files: &Files) -> BTreeSet<String> {
    files
        .keys()
        .flat_map(|name| {
            Path::new(name)
                .ancestors()
                .skip(1)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_string_lossy().into_owned())
        })
        .collect()
}

struct Resources {
    owner: String,
    containers: Vec<String>,
    volumes: Vec<String>,
}
impl Resources {
    fn new() -> Self {
        Self {
            owner: Uuid::new_v4().simple().to_string(),
            containers: vec![],
            volumes: vec![],
        }
    }
    fn name(&self, suffix: &str) -> String {
        format!("takeoff-smoke-{}-{suffix}", self.owner)
    }
    fn volume(&mut self, suffix: &str) -> Result<String> {
        let name = self.name(suffix);
        self.volumes.push(name.clone());
        d(&[
            "volume",
            "create",
            "--label",
            &format!("{LABEL}={}", self.owner),
            &name,
        ])?;
        Ok(name)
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
        for (kind, names) in [("container", &self.containers), ("volume", &self.volumes)] {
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
    let transfer = r.volume("transfer")?;
    let cdn = r.volume("cdn")?;
    let run = r.volume("run")?;
    let transfer_mount = format!("type=volume,src={transfer},dst=/transfer");
    let cdn_mount = format!("type=volume,src={cdn},dst=/cdn");
    let run_mount = format!("type=volume,src={run},dst=/run/takeoff");
    let unix = r.create(
        "unix",
        &[
            "--network=none",
            "--mount",
            &transfer_mount,
            "--mount",
            &cdn_mount,
            "--mount",
            &run_mount,
            daemon_image,
        ],
    )?;
    d(&["start", &unix])?;
    print!(
        "{}",
        r.run(
            "unix-probe",
            &[
                "--network=none",
                "--user=1001:1000",
                "--mount",
                &format!("{run_mount},readonly"),
                "--entrypoint=/out/xtask",
                test,
                "docker-probe",
                "unix"
            ]
        )?
    );
    d(&["stop", "--time=5", &unix])?;
    require(
        value(&["inspect", "--format", "{{json .State}}", &unix])?["ExitCode"] == 0,
        "Unix daemon did not stop gracefully with SIGINT",
    )?;
    let address = format!("127.0.0.1:{PORT}");
    let daemon = r.create(
        "tcp",
        &[
            "--network=none",
            "--mount",
            &transfer_mount,
            "--mount",
            &cdn_mount,
            "--mount",
            &run_mount,
            daemon_image,
            "--listen",
            &address,
            "--root",
            "/transfer",
            "--cdn-root",
            "/cdn",
        ],
    )?;
    d(&["start", &daemon])?;
    let network = format!("container:{daemon}");
    print!(
        "{}",
        r.run(
            "tcp-probe",
            &[
                "--network",
                &network,
                "--user=1001:1000",
                "--entrypoint=/out/xtask",
                test,
                "docker-probe",
                "tcp"
            ]
        )?
    );
    let site_files: Files = [
        (
            "index.html",
            b"<!doctype html><title>Takeoff image smoke</title>\n".as_slice(),
        ),
        ("nested/space name.css", b"body { color: navy; }\n"),
        ("release.json", b"{\"kind\":\"ordinary-public-content\"}\n"),
        ("empty.txt", b""),
        (
            "alias.html",
            b"<!doctype html><title>Takeoff image smoke</title>\n",
        ),
    ]
    .into_iter()
    .map(|(name, data)| (name.into(), data.to_vec()))
    .collect();
    let asset_path = "assets/binary #%.bin";
    let asset_data: Vec<u8> = (0..17).flat_map(|_| 0..=255u8).collect();
    let source = r.volume("source")?;
    let source_mount = format!("type=volume,src={source},dst=/work");
    let seed = r.create(
        "seed",
        &["--network=none", "--mount", &source_mount, client, "--help"],
    )?;
    let temporary = tempfile::tempdir()?;
    std::fs::set_permissions(temporary.path(), std::fs::Permissions::from_mode(0o755))?;
    for (name, data) in site_files
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .chain(std::iter::once((asset_path, asset_data.as_slice())))
    {
        let path = temporary.path().join(name);
        let parent = path.parent().ok_or("missing parent")?;
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755))?;
        std::fs::write(&path, data)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    }
    d(&[
        "cp",
        &format!("{}/.", temporary.path().display()),
        &format!("{seed}:/work"),
    ])?;
    let expected_cas: Files = site_files
        .values()
        .map(|data| {
            let hash = digest(data);
            (format!("{}/{hash}", &hash[..2]), data.clone())
        })
        .collect();
    let key = format!("{SITE}/assets-rev/{}-binary #%.bin", digest(&asset_data));
    let expected_cdn: Files = [(key.clone(), asset_data)].into_iter().collect();
    let mut original = Files::new();
    for iteration in 0..2 {
        let summary = r.run(
            &format!("push-{iteration}"),
            &[
                "--network",
                &network,
                "--mount",
                &format!("{source_mount},readonly"),
                client,
                "push",
                "/work",
                "--url",
                &format!("http://{address}/v0"),
                "--site",
                SITE,
                "--target",
                "live",
                "--cdn-prefix",
                "assets/",
            ],
        )?;
        let uploads = if iteration == 0 {
            expected_cas.len()
        } else {
            0
        };
        require(summary.trim() == format!("staged {} site files ({uploads} blobs uploaded), 1 cdn assets (0 multipart chunks)", site_files.len()), format!("unexpected push summary: {summary}"))?;
        let (candidates, directories) = snapshot(&daemon, "/transfer/staging")?;
        let ids: BTreeSet<_> = candidates
            .keys()
            .map(|name| name.split('/').next().unwrap_or(""))
            .collect();
        require(ids.len() == iteration + 1, "unexpected candidate count")?;
        let mut expected = Files::new();
        for id in ids {
            require(
                Uuid::parse_str(id)?.to_string() == id,
                "noncanonical candidate ID",
            )?;
            let path = format!("{id}/release.json");
            let bytes = candidates.get(&path).ok_or("missing candidate manifest")?;
            let manifest: Value = serde_json::from_slice(bytes)?;
            let files: Vec<Value> = site_files.iter().map(|(name, data)| json!({"path": name, "size": data.len(), "sha256": digest(data)})).collect();
            let encoded_key = key
                .replace('%', "%25")
                .replace(' ', "%20")
                .replace('#', "%23");
            require(
                manifest
                    == json!({"version":1,"site":SITE,"target":"live","upload_id":id,"files":files,"assets":[format!("http://{address}/v0/s3/object/{encoded_key}")]}),
                format!("candidate manifest differs: {manifest}"),
            )?;
            expected.insert(path, bytes.clone());
            for (name, data) in &site_files {
                expected.insert(format!("{id}/public/{name}"), data.clone());
            }
        }
        require(
            candidates == expected && directories == expected_directories(&expected),
            "candidate persisted tree differs",
        )?;
        require(
            snapshot(&daemon, "/transfer/blobs/sha256")?.0 == expected_cas,
            "CAS bytes differ or repeat added blobs",
        )?;
        require(
            snapshot(&daemon, "/cdn")?.0 == expected_cdn,
            "CDN bytes differ or repeat added objects",
        )?;
        require(
            original
                .iter()
                .all(|(name, data)| candidates.get(name) == Some(data)),
            "repeat mutated original candidate",
        )?;
        original = candidates;
        println!(
            "Verified push {}: {}; exact candidate envelope, CAS and CDN bytes",
            iteration + 1,
            summary.trim()
        );
    }
    println!("Image smoke passed: private local staging only; no Dash/publication/provider access");
    Ok(())
}

trait Connection: Read + Write {}
impl<T: Read + Write> Connection for T {}
fn inspect(mode: &str) -> Result<()> {
    let mut stream: Box<dyn Connection> = if mode == "unix" {
        let parent = std::fs::metadata("/run/takeoff")?;
        let socket = std::fs::metadata("/run/takeoff/transfer.sock")?;
        require(
            parent.is_dir()
                && parent.mode() & 0o7777 == 0o700
                && parent.uid() == 1001
                && parent.gid() == 1000,
            "Unix parent permissions/ownership differ",
        )?;
        require(
            socket.file_type().is_socket()
                && socket.mode() & 0o7777 == 0o660
                && socket.uid() == 1001
                && socket.gid() == 1000,
            "Unix socket permissions/ownership differ",
        )?;
        let stream = UnixStream::connect("/run/takeoff/transfer.sock")?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        Box::new(stream)
    } else {
        let stream = std::net::TcpStream::connect_timeout(
            &format!("127.0.0.1:{PORT}").parse()?,
            Duration::from_secs(2),
        )?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        Box::new(stream)
    };
    let body = r#"{"site":"docker-smoke","target":"live","files":[]}"#;
    write!(stream, "POST /v0/inspect HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
    let mut response = Vec::new();
    stream.take(1024 * 1024).read_to_end(&mut response)?;
    let boundary = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("invalid HTTP response")?;
    let header = std::str::from_utf8(&response[..boundary])?;
    require(
        header
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            == Some("200"),
        format!("inspect HTTP failure: {header}"),
    )?;
    require(
        serde_json::from_slice::<Value>(&response[boundary + 4..])? == json!({"missing_blobs":[]}),
        "inspect response differs",
    )
}
pub fn probe(mode: &str) -> Result<()> {
    require(matches!(mode, "unix" | "tcp"), "unknown probe transport")?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match inspect(mode) {
            Ok(()) => {
                println!("Verified real {mode} /v0/inspect");
                return Ok(());
            }
            Err(error) if Instant::now() >= deadline => {
                return Err(format!("daemon readiness deadline exceeded: {error}").into())
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_paths_stay_inside_snapshot() {
        for name in ["/escape", "../escape", "ok/../../escape"] {
            assert!(safe_name(Path::new(name)).is_err());
        }
        assert_eq!(
            safe_name(Path::new("./nested/file")).unwrap(),
            "nested/file"
        );
    }
    #[test]
    fn daemon_archive_cannot_escape_or_link_outside() {
        for name in ["/escape", "../escape", "ok/../../escape"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            let mut raw = header.as_bytes().to_vec();
            raw.resize(1536, 0);
            assert!(archive_snapshot(&raw).is_err());
        }
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_entry_type(tar::EntryType::Link);
        header.set_link_name("../escape").unwrap();
        header.set_cksum();
        builder.append_data(&mut header, "link", &b""[..]).unwrap();
        assert!(archive_snapshot(&builder.into_inner().unwrap()).is_err());
    }
    #[test]
    fn snapshot_preserves_bytes_and_hardlinks() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "public/file", &b"abc"[..])
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Link);
        header.set_link_name("public/file").unwrap();
        header.set_cksum();
        builder
            .append_data(&mut header, "public/alias", &b""[..])
            .unwrap();
        let (files, _) = archive_snapshot(&builder.into_inner().unwrap()).unwrap();
        assert_eq!(files["public/file"], b"abc");
        assert_eq!(files["public/alias"], b"abc");
    }
    #[test]
    fn snapshot_rejects_symlinks_and_duplicates() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_link_name("/escape").unwrap();
        header.set_cksum();
        builder.append_data(&mut header, "link", &b""[..]).unwrap();
        assert!(archive_snapshot(&builder.into_inner().unwrap()).is_err());
        let mut builder = tar::Builder::new(Vec::new());
        for _ in 0..2 {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_cksum();
            builder.append_data(&mut header, "same", &b""[..]).unwrap();
        }
        assert!(archive_snapshot(&builder.into_inner().unwrap()).is_err());
    }
}
