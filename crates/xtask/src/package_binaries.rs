use crate::Result;
use flate2::{write::GzEncoder, Compression, GzBuilder};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::{Component, Path, PathBuf},
    process::Output,
};
use uuid::Uuid;

const BINARIES: [&str; 2] = ["takeoff", "takeoffd"];
const LABEL: &str = "dev.takeoff.binary-package";

fn require(ok: bool, message: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(message.into().into())
    }
}

pub(super) fn validate_version(version: &str) -> Result<()> {
    let bytes = version.as_bytes();
    require(
        (2..=128).contains(&bytes.len())
            && bytes[0] == b'v'
            && bytes[1].is_ascii_digit()
            && bytes[2..]
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(c)),
        "version must be a Docker-safe ASCII tag starting with v and a digit (at most 128 characters)",
    )
}

fn validate_output(output: &Path) -> Result<()> {
    require(
        !output.components().any(|c| c == Component::ParentDir),
        "output directory must not contain parent traversal",
    )?;
    for parent in output.ancestors().skip(1) {
        match fs::symlink_metadata(parent) {
            Ok(metadata) => require(
                !metadata.file_type().is_symlink(),
                "output directory must not use symlink parents",
            )?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    match fs::symlink_metadata(output) {
        Ok(_) => return Err("output directory must not already exist".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    require(
        parent.is_dir(),
        "output directory parent must already exist",
    )
}

#[derive(Debug, PartialEq, Eq)]
struct Binary {
    data: Vec<u8>,
    mode: u32,
}

type Binaries = BTreeMap<String, Binary>;

fn validate_binary(name: &str, binary: &Binary) -> Result<()> {
    require(
        binary.mode & 0o111 != 0,
        format!("{name} is not executable in its runtime image"),
    )?;
    let data = &binary.data;
    require(
        data.len() >= 64 && data.starts_with(b"\x7fELF"),
        format!("{name} is not a complete ELF header"),
    )?;
    require(
        data[4..7] == [2, 1, 1],
        format!("{name} must be ELF64 little-endian version 1"),
    )?;
    require(
        matches!(data[7], 0 | 3),
        format!("{name} has an unsupported ELF OS ABI"),
    )?;
    require(
        matches!(u16::from_le_bytes([data[16], data[17]]), 2 | 3),
        format!("{name} is not an ELF executable"),
    )?;
    require(
        u16::from_le_bytes([data[18], data[19]]) == 62,
        format!("{name} is not an amd64 ELF executable"),
    )?;
    require(
        data[20..24] == [1, 0, 0, 0],
        format!("{name} has an unsupported ELF version"),
    )?;
    require(
        data[52..54] == [64, 0],
        format!("{name} has an invalid ELF64 header size"),
    )
}

fn inspected_image(raw: &[u8], image: &str) -> Result<String> {
    let metadata: Value = serde_json::from_slice(raw)?;
    let images = metadata
        .as_array()
        .ok_or("expected an image inspection array")?;
    require(
        images.len() == 1 && images[0].is_object(),
        format!("expected one runtime image for {image}"),
    )?;
    let image_metadata = &images[0];
    require(
        image_metadata["Os"] == "linux" && image_metadata["Architecture"] == "amd64",
        format!("runtime image {image} must be linux/amd64"),
    )?;
    let id = image_metadata["Id"].as_str().unwrap_or("");
    require(
        id.len() == 71
            && id.starts_with("sha256:")
            && id.as_bytes()[7..]
                .iter()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c)),
        "invalid Docker image ID",
    )?;
    Ok(id.to_owned())
}

fn read_binary(raw: &[u8], name: &str) -> Result<Binary> {
    // Read daemon-controlled paths only as bytes; never unpack onto the host.
    let mut archive = tar::Archive::new(raw);
    let mut entries = archive.entries()?;
    let mut entry = entries.next().ok_or("empty Docker copy archive")??;
    require(
        entry.path_bytes().as_ref() == name.as_bytes(),
        format!("unexpected or unsafe Docker archive path for {name}"),
    )?;
    require(
        entry.header().entry_type().is_file(),
        format!("{name} must be a regular file, not a link"),
    )?;
    let mode = entry.header().mode()?;
    let size = entry.size();
    let mut data = Vec::new();
    entry.read_to_end(&mut data)?;
    require(
        data.len() as u64 == size,
        format!("truncated Docker archive bytes for {name}"),
    )?;
    drop(entry);
    require(
        entries.next().transpose()?.is_none(),
        format!("expected only {name} in Docker copy archive"),
    )?;
    let binary = Binary { data, mode };
    validate_binary(name, &binary)?;
    Ok(binary)
}

trait Docker {
    fn invoke(&mut self, args: &[&str], check: bool) -> Result<Output>;
}

struct RunnerDocker;
impl Docker for RunnerDocker {
    fn invoke(&mut self, args: &[&str], check: bool) -> Result<Output> {
        // Reuse the bounded CLI process runner, inheriting context/host/TLS env.
        super::docker_smoke::docker(args, 120, check)
    }
}

struct Containers<'a, D: Docker> {
    docker: &'a mut D,
    owner: String,
    names: Vec<String>,
}

impl<'a, D: Docker> Containers<'a, D> {
    fn new(docker: &'a mut D) -> Self {
        Self {
            docker,
            owner: Uuid::new_v4().simple().to_string(),
            names: Vec::new(),
        }
    }

    fn copy(&mut self, name: &str, image: &str) -> Result<Binary> {
        let container = format!("takeoff-package-{}-{name}", self.owner);
        // Register first, including partially successful create operations.
        self.names.push(container.clone());
        self.docker.invoke(
            &[
                "create",
                "--name",
                &container,
                "--label",
                &format!("{LABEL}={}", self.owner),
                "--platform=linux/amd64",
                "--network=none",
                "--read-only",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges:true",
                image,
            ],
            true,
        )?;
        read_binary(
            &self
                .docker
                .invoke(&["cp", &format!("{container}:/{name}"), "-"], true)?
                .stdout,
            name,
        )
    }

    fn cleanup(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        for name in self.names.drain(..).rev() {
            let result = (|| -> Result<()> {
                let found = self
                    .docker
                    .invoke(&["container", "inspect", &name], false)?;
                if !found.status.success() {
                    let message = String::from_utf8_lossy(&found.stderr);
                    return require(
                        message.contains("No such container") || message.contains("No such object"),
                        format!("could not inspect owned container {name}: {message}"),
                    );
                }
                let metadata: Value = serde_json::from_slice(&found.stdout)?;
                let objects = metadata.as_array().ok_or("invalid container inspection")?;
                require(objects.len() == 1, "expected one inspected container")?;
                require(
                    objects[0]["Config"]["Labels"][LABEL].as_str() == Some(self.owner.as_str()),
                    format!("refusing to remove unowned container {name}"),
                )?;
                let removed = self
                    .docker
                    .invoke(&["container", "rm", "--force", &name], false)?;
                require(
                    removed.status.success(),
                    format!(
                        "could not remove owned container {name}: {}",
                        String::from_utf8_lossy(&removed.stderr)
                    ),
                )
            })();
            if let Err(error) = result {
                errors.push(error.to_string());
            }
        }
        require(
            errors.is_empty(),
            format!("container cleanup failed: {}", errors.join("; ")),
        )
    }
}

impl<D: Docker> Drop for Containers<'_, D> {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("{error}");
        }
    }
}

fn extract_binaries(docker: &mut impl Docker, client: &str, daemon: &str) -> Result<Binaries> {
    // Resolve both refs before creating anything; extraction uses only these IDs.
    let client_id = inspected_image(
        &docker
            .invoke(&["image", "inspect", "--", client], true)?
            .stdout,
        client,
    )?;
    let daemon_id = inspected_image(
        &docker
            .invoke(&["image", "inspect", "--", daemon], true)?
            .stdout,
        daemon,
    )?;
    let mut containers = Containers::new(docker);
    let result: Result<Binaries> = (|| {
        let client = containers.copy("takeoff", &client_id)?;
        let daemon = containers.copy("takeoffd", &daemon_id)?;
        Ok(BTreeMap::from([
            ("takeoff".into(), client),
            ("takeoffd".into(), daemon),
        ]))
    })();
    let cleanup = containers.cleanup();
    match (result, cleanup) {
        (Ok(binaries), Ok(())) => Ok(binaries),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(format!("{error}; {cleanup}").into()),
    }
}

struct HashWriter<'a> {
    file: &'a mut File,
    hash: Sha256,
}

impl Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.file.write(bytes)?;
        self.hash.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn write_archive(file: &mut File, name: &str, binary: &Binary) -> Result<String> {
    let destination = HashWriter {
        file,
        hash: Sha256::new(),
    };
    let compressed: GzEncoder<_> = GzBuilder::new()
        .mtime(0)
        .write(destination, Compression::best());
    let mut archive = tar::Builder::new(compressed);
    let mut header = tar::Header::new_ustar();
    header.set_size(binary.data.len() as u64);
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_username("")?;
    header.set_groupname("")?;
    header.set_entry_type(tar::EntryType::Regular);
    archive.append_data(&mut header, name, binary.data.as_slice())?;
    let destination = archive.into_inner()?.finish()?;
    Ok(format!("{:x}", destination.hash.finalize()))
}

fn package_binaries(version: &str, binaries: &Binaries, output: &Path) -> Result<()> {
    package_with_writer(version, binaries, output, write_archive)
}

fn package_with_writer(
    version: &str,
    binaries: &Binaries,
    output: &Path,
    mut write_archive: impl FnMut(&mut File, &str, &Binary) -> Result<String>,
) -> Result<()> {
    validate_version(version)?;
    require(
        binaries.len() == 2 && BINARIES.iter().all(|name| binaries.contains_key(*name)),
        "exactly takeoff and takeoffd binaries are required",
    )?;
    for name in BINARIES {
        validate_binary(name, &binaries[name])?;
    }
    validate_output(output)?;
    DirBuilder::new().mode(0o755).create(output)?;
    let mut created = Vec::<PathBuf>::new();
    let result = (|| -> Result<()> {
        let mut checksums = String::new();
        for name in BINARIES {
            let filename = format!("{name}-{version}-linux-amd64.tar.gz");
            let path = output.join(&filename);
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            created.push(path);
            let hash = write_archive(&mut file, name, &binaries[name])?;
            checksums.push_str(&format!("{hash}  {filename}\n"));
        }
        let path = output.join("SHA256SUMS");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        created.push(path);
        file.write_all(checksums.as_bytes())?;
        Ok(())
    })();
    if let Err(error) = result {
        // Never recursively delete the output directory or remove collided files.
        let mut cleanup_errors = Vec::new();
        for path in created.iter().rev() {
            if let Err(cleanup) = fs::remove_file(path) {
                cleanup_errors.push(cleanup.to_string());
            }
        }
        if let Err(cleanup) = fs::remove_dir(output) {
            cleanup_errors.push(cleanup.to_string());
        }
        return if cleanup_errors.is_empty() {
            Err(error)
        } else {
            Err(format!(
                "{error}; output cleanup failed: {}",
                cleanup_errors.join("; ")
            )
            .into())
        };
    }
    Ok(())
}

pub(super) fn run(version: &str, client: &str, daemon: &str, output: &Path) -> Result<()> {
    run_with_docker(&mut RunnerDocker, version, client, daemon, output)?;
    println!(
        "Packaged tested runtime binaries for linux/amd64 in {}",
        output.display()
    );
    Ok(())
}

fn run_with_docker(
    docker: &mut impl Docker,
    version: &str,
    client: &str,
    daemon: &str,
    output: &Path,
) -> Result<()> {
    validate_version(version)?;
    validate_output(output)?;
    let binaries = extract_binaries(docker, client, daemon)?;
    package_binaries(version, &binaries, output)
}

#[cfg(test)]
mod tests;
