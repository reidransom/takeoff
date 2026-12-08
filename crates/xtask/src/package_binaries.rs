use crate::Result;
use flate2::{write::GzEncoder, Compression, GzBuilder};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

const BINARIES: [&str; 2] = ["takeoff", "takeoffd"];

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
        format!("{name} is not executable"),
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

fn read_binary(directory: &Path, name: &str) -> Result<Binary> {
    let path = directory.join(name);
    let metadata = fs::symlink_metadata(&path)?;
    require(
        metadata.is_file(),
        format!("{name} must be a regular file, not a link"),
    )?;
    Ok(Binary {
        data: fs::read(path)?,
        mode: metadata.permissions().mode(),
    })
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

pub(super) fn run(version: &str, directory: &Path, output: &Path) -> Result<()> {
    let binaries = BINARIES
        .into_iter()
        .map(|name| Ok((name.into(), read_binary(directory, name)?)))
        .collect::<Result<Binaries>>()?;
    package_binaries(version, &binaries, output)?;
    println!(
        "Packaged standalone binaries for linux/amd64 in {}",
        output.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
