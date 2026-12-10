use super::*;
use flate2::read::GzDecoder;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    os::unix::fs::symlink,
};
use tempfile::TempDir;

const BINARIES: [&str; 2] = ["takeoff", "takeoffd"];
type Binaries = BTreeMap<String, Binary>;

fn package_binaries(version: &str, binaries: &Binaries, output: &Path) -> Result<()> {
    package_with_writer(
        version,
        &PACKAGES[..2],
        output,
        |package| Ok(&binaries[package.binary]),
        write_package,
    )
}

fn elf(payload: &[u8]) -> Vec<u8> {
    // Synthetic headers, not runnable stand-ins for either application.
    let mut bytes = vec![0; 64];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn binaries() -> Binaries {
    BTreeMap::from([
        (
            "takeoff".into(),
            Binary {
                data: elf(b"client\0\xff"),
                mode: 0o755,
            },
        ),
        (
            "takeoffd".into(),
            Binary {
                data: elf(b"daemon\0\xfe"),
                mode: 0o711,
            },
        ),
    ])
}

fn assert_rejected_before_output(version: &str, binaries: &Binaries, output: &Path) {
    assert!(package_binaries(version, binaries, output).is_err());
    assert!(!output.exists());
}

#[test]
fn exact_assets_payload_metadata_checksums_and_determinism() {
    let root = TempDir::new().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    let mut equivalent = binaries();
    equivalent.get_mut("takeoff").unwrap().mode = 0o777;
    equivalent.get_mut("takeoffd").unwrap().mode = 0o001;
    let binaries = binaries();
    package_binaries("v1.2.3-rc.1", &binaries, &first).unwrap();
    package_binaries("v1.2.3-rc.1", &equivalent, &second).unwrap();
    let expected: BTreeSet<_> = [
        "takeoff-v1.2.3-rc.1-linux-amd64.tar.gz",
        "takeoffd-v1.2.3-rc.1-linux-amd64.tar.gz",
        "SHA256SUMS",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let actual: BTreeSet<_> = fs::read_dir(&first)
        .unwrap()
        .map(|p| p.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(actual, expected);
    let mut checksums = String::new();
    for name in BINARIES {
        let filename = format!("{name}-v1.2.3-rc.1-linux-amd64.tar.gz");
        let compressed = fs::read(first.join(&filename)).unwrap();
        assert_eq!(compressed, fs::read(second.join(&filename)).unwrap());
        assert_eq!(&compressed[..8], b"\x1f\x8b\x08\0\0\0\0\0");
        assert_eq!(compressed[8], 2); // Maximum compression; no original filename.
        let mut raw = Vec::new();
        GzDecoder::new(compressed.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(&raw[257..263], b"ustar\0");
        assert_eq!(&raw[263..265], b"00");
        let mut archive = tar::Archive::new(raw.as_slice());
        let mut entries = archive.entries().unwrap().raw(true);
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path_bytes().as_ref(), name.as_bytes());
        let header = entry.header();
        assert_eq!(header.entry_type(), tar::EntryType::Regular);
        assert_eq!(header.mode().unwrap(), 0o755);
        assert_eq!(header.uid().unwrap(), 0);
        assert_eq!(header.gid().unwrap(), 0);
        assert_eq!(header.mtime().unwrap(), 0);
        assert_eq!(header.username().unwrap(), Some(""));
        assert_eq!(header.groupname().unwrap(), Some(""));
        assert_eq!(header.size().unwrap(), binaries[name].data.len() as u64);
        let mut payload = Vec::new();
        entry.read_to_end(&mut payload).unwrap();
        assert_eq!(payload, binaries[name].data);
        drop(entry);
        assert!(entries.next().is_none());
        checksums.push_str(&format!("{:x}  {filename}\n", Sha256::digest(&compressed)));
    }
    assert_eq!(
        fs::read(first.join("SHA256SUMS")).unwrap(),
        checksums.as_bytes()
    );
    assert_eq!(
        fs::read(second.join("SHA256SUMS")).unwrap(),
        checksums.as_bytes()
    );
    // Output files keep ordinary creation permissions rather than executable bits.
    assert_eq!(
        fs::metadata(first.join("SHA256SUMS"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
}

#[test]
fn existing_output_is_untouched_even_when_empty() {
    let root = TempDir::new().unwrap();
    for populated in [false, true] {
        let output = root.path().join(populated.to_string());
        fs::create_dir(&output).unwrap();
        if populated {
            fs::write(output.join("unrelated"), b"do not touch").unwrap();
        }
        assert!(package_binaries("v1", &binaries(), &output).is_err());
        assert_eq!(
            fs::read_dir(&output).unwrap().count(),
            usize::from(populated)
        );
        if populated {
            assert_eq!(fs::read(output.join("unrelated")).unwrap(), b"do not touch");
        }
    }
}

#[test]
fn output_rejects_files_symlinks_missing_parents_and_traversal() {
    let root = TempDir::new().unwrap();
    let existing = root.path().join("file");
    fs::write(&existing, b"untouched").unwrap();
    let dangling = root.path().join("dangling");
    symlink(root.path().join("absent"), &dangling).unwrap();
    let parent_link = root.path().join("parent-link");
    symlink(root.path(), &parent_link).unwrap();
    let deeper_link = root.path().join("deeper-link");
    symlink(root.path(), &deeper_link).unwrap();
    fs::create_dir(root.path().join("real-parent")).unwrap();
    for output in [
        existing.clone(),
        dangling.clone(),
        parent_link.join("child"),
        deeper_link.join("real-parent/child"),
        root.path().join("missing/child"),
        root.path().join("../child"),
        root.path().join("new/../child"),
    ] {
        assert!(
            package_binaries("v1", &binaries(), &output).is_err(),
            "{}",
            output.display()
        );
    }
    assert_eq!(fs::read(existing).unwrap(), b"untouched");
    assert!(fs::symlink_metadata(dangling)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!root.path().join("child").exists());
    assert!(!root.path().join("real-parent/child").exists());
}

#[test]
fn version_grammar_is_ascii_and_bounded() {
    let root = TempDir::new().unwrap();
    let output = root.path().join("output");
    for version in [
        "",
        "1.0",
        "v",
        "vnext",
        "v1/escape",
        "v1\\escape",
        "v1\n",
        "v1:tag",
        "v1+build",
        "v1é",
        &format!("v1{}", "a".repeat(127)),
    ] {
        assert_rejected_before_output(version, &binaries(), &output);
    }
    for version in ["v0", "v1.2.3-rc_1", &format!("v1{}", "a".repeat(126))] {
        validate_version(version).unwrap();
    }
}

fn executable_header(kind: Executable) -> Vec<u8> {
    match kind {
        Executable::Elf { machine, class } => {
            let mut data = elf(b"");
            data[4] = class;
            data[18..20].copy_from_slice(&machine.to_le_bytes());
            if class == 1 {
                data.truncate(52);
                data[40] = 52;
            }
            data
        }
        Executable::MachO(cpu) => {
            let mut data = vec![0; 32];
            data[..4].copy_from_slice(b"\xcf\xfa\xed\xfe");
            data[4..8].copy_from_slice(&cpu.to_le_bytes());
            data[12] = 2;
            data
        }
        Executable::Pe(cpu) => {
            let mut data = vec![0; 90];
            data[..2].copy_from_slice(b"MZ");
            data[60] = 64;
            data[64..68].copy_from_slice(b"PE\0\0");
            data[68..70].copy_from_slice(&cpu.to_le_bytes());
            data[86] = 2;
            data[88..90].copy_from_slice(&[0x0b, 0x02]);
            data
        }
    }
}

#[test]
fn invalid_elf_and_non_executable_inputs_do_not_create_output() {
    let root = TempDir::new().unwrap();
    let output = root.path().join("output");
    let mut invalid = vec![b"not ELF".to_vec(), elf(b"")[..63].to_vec()];
    for (index, value) in [
        (0, 0),
        (4, 1),
        (5, 2),
        (6, 0),
        (7, 9),
        (16, 1),
        (17, 1),
        (18, 183),
        (19, 1),
        (20, 0),
        (23, 1),
        (52, 32),
        (53, 1),
    ] {
        let mut data = elf(b"");
        data[index] = value;
        invalid.push(data);
    }
    for data in invalid {
        let mut binaries = binaries();
        binaries.get_mut("takeoffd").unwrap().data = data;
        assert_rejected_before_output("v1", &binaries, &output);
    }
    for mode in [0, 0o644, 0o666] {
        let mut binaries = binaries();
        binaries.get_mut("takeoff").unwrap().mode = mode;
        assert_rejected_before_output("v1", &binaries, &output);
    }
}

#[test]
fn accepted_elf_variants_preserve_bytes_without_static_linking_checks() {
    let root = TempDir::new().unwrap();
    for abi in [0, 3] {
        for kind in [2u16, 3] {
            for mode in [0o100, 0o010, 0o001, 0o755] {
                let mut binaries = binaries();
                let binary = binaries.get_mut("takeoff").unwrap();
                binary.data[7] = abi;
                binary.data[16..18].copy_from_slice(&kind.to_le_bytes());
                // Program-header offsets and payloads are intentionally unrestricted.
                binary.data[32..40].copy_from_slice(&64u64.to_le_bytes());
                binary.mode = mode;
                let output = root.path().join(format!("{abi}-{kind}-{mode}"));
                package_binaries("v1", &binaries, &output).unwrap();
                let compressed = fs::read(output.join("takeoff-v1-linux-amd64.tar.gz")).unwrap();
                let mut archive = tar::Archive::new(GzDecoder::new(compressed.as_slice()));
                let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
                let mut data = Vec::new();
                entry.read_to_end(&mut data).unwrap();
                assert_eq!(data, binaries["takeoff"].data);
            }
        }
    }
}

#[test]
fn exported_files_must_include_both_regular_executables() {
    let root = TempDir::new().unwrap();
    let directory = root.path().join("export");
    let output = root.path().join("assets");
    fs::create_dir(&directory).unwrap();
    let files = binaries();
    let client = directory.join("takeoff");
    let daemon = directory.join("takeoffd");
    fs::write(&client, &files["takeoff"].data).unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o755)).unwrap();
    for package in &PACKAGES[2..] {
        let path = directory.join(package.platform);
        fs::create_dir(&path).unwrap();
        let path = path.join(package.entry());
        fs::write(&path, executable_header(package.executable)).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(run("v1", &directory, &output).is_err());
    symlink(&client, &daemon).unwrap();
    assert!(run("v1", &directory, &output).is_err());
    fs::remove_file(&daemon).unwrap();
    fs::write(&daemon, &files["takeoffd"].data).unwrap();
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(run("v1", &directory, &output).is_err());
    assert!(!output.exists());
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
    let arm64 = directory.join("darwin-arm64/takeoff");
    let original = fs::read(&arm64).unwrap();
    fs::copy(directory.join("darwin-amd64/takeoff"), &arm64).unwrap();
    assert!(run("v1", &directory, &output).is_err());
    assert!(!output.exists());
    fs::write(arm64, original).unwrap();
    run("v1", &directory, &output).unwrap();
    for name in BINARIES {
        let file = File::open(output.join(format!("{name}-v1-linux-amd64.tar.gz"))).unwrap();
        let mut archive = tar::Archive::new(GzDecoder::new(file));
        let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        assert_eq!(data, files[name].data);
    }
    let path = "takeoff-v1-windows-arm64.zip";
    let bytes = fs::read(output.join(path)).unwrap();
    let sums = fs::read_to_string(output.join("SHA256SUMS")).unwrap();
    assert!(sums
        .lines()
        .any(|line| line == format!("{:x}  {path}", Sha256::digest(&bytes))));
    let mut archive = zip::ZipArchive::new(io::Cursor::new(bytes)).unwrap();
    assert_eq!(archive.len(), 1);
    let mut entry = archive.by_name("takeoff.exe").unwrap();
    let mut data = Vec::new();
    entry.read_to_end(&mut data).unwrap();
    assert_eq!(
        data,
        fs::read(directory.join("windows-arm64/takeoff.exe")).unwrap()
    );
}

#[test]
fn output_failure_removes_only_created_files_and_owned_empty_directory() {
    let root = TempDir::new().unwrap();
    let output = root.path().join("output");
    let mut count = 0;
    let binaries = binaries();
    let result = package_with_writer(
        "v1",
        &PACKAGES[..2],
        &output,
        |p| Ok(&binaries[p.binary]),
        |file, package, binary| {
            count += 1;
            if count == 2 {
                file.write_all(b"partial archive")?;
                return Err("injected write failure".into());
            }
            write_package(file, package, binary)
        },
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("injected write failure"));
    assert!(!output.exists());
}

#[test]
fn output_failure_preserves_unrelated_files_and_colliding_assets() {
    let root = TempDir::new().unwrap();
    for collision in ["unrelated", "takeoffd-v1-linux-amd64.tar.gz", "SHA256SUMS"] {
        let output = root.path().join(collision);
        let binaries = binaries();
        let result = package_with_writer(
            "v1",
            &PACKAGES[..2],
            &output,
            |p| Ok(&binaries[p.binary]),
            |file, package, binary| {
                if package.binary == "takeoff" {
                    fs::write(output.join(collision), b"unrelated bytes")?;
                }
                if collision == "unrelated" {
                    return Err("injected failure".into());
                }
                write_package(file, package, binary)
            },
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read(output.join(collision)).unwrap(),
            b"unrelated bytes"
        );
        assert_eq!(fs::read_dir(&output).unwrap().count(), 1);
    }
}
