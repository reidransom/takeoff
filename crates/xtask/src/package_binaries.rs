use crate::{
    release_targets::{Executable, Package, PACKAGES},
    Result,
};
use flate2::{write::GzEncoder, Compression, GzBuilder};
use sha2::{Digest, Sha256};
use std::{
    borrow::Borrow,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Seek, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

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

fn validate_binary(package: &Package, binary: &Binary) -> Result<()> {
    let name = package.entry();
    require(
        package.is_windows() || binary.mode & 0o111 != 0,
        format!("{name} is not executable"),
    )?;
    let data = binary.data.as_slice();
    let valid = match package.executable {
        Executable::Elf { machine, class } => {
            let (size, size_offset) = if class == 1 { (52, 40) } else { (64, 52) };
            data.len() >= size
                && data.starts_with(b"\x7fELF")
                && data[4..7] == [class, 1, 1]
                && matches!(data[7], 0 | 3)
                && matches!(data[16..18], [2 | 3, 0])
                && data[18..20] == machine.to_le_bytes()
                && data[20..24] == [1, 0, 0, 0]
                && data[size_offset..size_offset + 2] == (size as u16).to_le_bytes()
        }
        Executable::MachO(cpu) => {
            data.len() >= 32
                && data.starts_with(b"\xcf\xfa\xed\xfe")
                && data[4..8] == cpu.to_le_bytes()
                && data[12..16] == [2, 0, 0, 0] // MH_EXECUTE
        }
        Executable::Pe(machine) => {
            data.starts_with(b"MZ")
                && data.get(60..64).is_some_and(|offset| {
                    let offset = u32::from_le_bytes(offset.try_into().unwrap()) as usize;
                    offset >= 64
                        && data.get(offset..).is_some_and(|header| {
                            header.len() >= 26
                                && header.starts_with(b"PE\0\0")
                                && header[4..6] == machine.to_le_bytes()
                                && u16::from_le_bytes([header[22], header[23]]) & 0x2002 == 0x0002
                                && header[24..26] == [0x0b, 0x02] // PE32+
                        })
                })
        }
    };
    require(
        valid,
        format!("{name} is not a {} executable", package.platform),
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

fn write_package(file: &mut File, package: &Package, binary: &Binary) -> Result<String> {
    if !package.is_windows() {
        return write_archive(file, package.entry(), binary);
    }
    let mut zip = zip::ZipWriter::new(&mut *file);
    zip.start_file(
        package.entry(),
        zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated),
    )?;
    zip.write_all(&binary.data)?;
    zip.finish()?;
    file.rewind()?;
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn package_with_writer<B: Borrow<Binary>>(
    version: &str,
    packages: &[Package],
    output: &Path,
    mut load: impl FnMut(&Package) -> Result<B>,
    mut write_package: impl FnMut(&mut File, &Package, &Binary) -> Result<String>,
) -> Result<()> {
    validate_version(version)?;
    validate_output(output)?;
    DirBuilder::new().mode(0o755).create(output)?;
    let mut created = Vec::<PathBuf>::new();
    let result = (|| -> Result<()> {
        let mut checksums = String::new();
        for package in packages {
            let binary = load(package)?;
            let binary = binary.borrow();
            validate_binary(package, binary)?;
            let filename = package.filename(version);
            let path = output.join(&filename);
            let mut file = OpenOptions::new()
                .read(package.is_windows())
                .write(true)
                .create_new(true)
                .open(&path)?;
            created.push(path);
            let hash = write_package(&mut file, package, binary)?;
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
    package_with_writer(
        version,
        PACKAGES,
        output,
        |package| {
            let directory = if package.target.is_some() {
                directory.join(package.platform)
            } else {
                directory.to_path_buf()
            };
            read_binary(&directory, package.entry())
        },
        write_package,
    )?;
    println!(
        "Packaged {} standalone archives in {}",
        PACKAGES.len(),
        output.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
