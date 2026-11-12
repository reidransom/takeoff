use super::*;
use flate2::read::GzDecoder;
use serde_json::json;
use std::{
    collections::BTreeSet,
    os::unix::{
        fs::{symlink, PermissionsExt},
        process::ExitStatusExt,
    },
};
use tempfile::TempDir;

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

fn copy_archive(entries: &[(&str, u8, u32, &[u8])]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for &(name, kind, mode, data) in entries {
        let mut header = tar::Header::new_ustar();
        // Write the raw name to construct intentionally unsafe input paths.
        header.as_mut_bytes()[..100].fill(0);
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(tar::EntryType::new(kind));
        header.set_mode(mode);
        header.set_size(data.len() as u64);
        if matches!(kind, b'1' | b'2') {
            header.set_link_name("takeoff").unwrap();
        }
        header.set_cksum();
        archive.append(&header, data).unwrap();
    }
    archive.into_inner().unwrap()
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

#[test]
fn exact_binary_set_is_required() {
    let root = TempDir::new().unwrap();
    let output = root.path().join("output");
    let mut missing = binaries();
    missing.remove("takeoffd");
    let mut extra = binaries();
    extra.insert(
        "other".into(),
        Binary {
            data: elf(b""),
            mode: 0o755,
        },
    );
    for binaries in [BTreeMap::new(), missing, extra] {
        assert_rejected_before_output("v1", &binaries, &output);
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
                let mut raw = Vec::new();
                GzDecoder::new(compressed.as_slice())
                    .read_to_end(&mut raw)
                    .unwrap();
                assert_eq!(
                    read_binary(&raw, "takeoff").unwrap().data,
                    binaries["takeoff"].data
                );
            }
        }
    }
}

#[test]
fn docker_archive_reads_exact_bytes_without_filesystem_extraction() {
    let root = TempDir::new().unwrap();
    let binaries = binaries();
    for name in BINARIES {
        let binary = &binaries[name];
        let raw = copy_archive(&[(name, b'0', binary.mode, &binary.data)]);
        assert_eq!(read_binary(&raw, name).unwrap(), *binary);
    }
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn docker_archive_rejects_unsafe_names_links_extra_entries_and_truncation() {
    let root = TempDir::new().unwrap();
    let data = elf(b"payload");
    let good = ("takeoff", b'0', 0o755, data.as_slice());
    let mut invalid = vec![
        copy_archive(&[]),
        copy_archive(&[good, good]),
        copy_archive(&[good, ("extra", b'0', 0o755, &data)]),
    ];
    for name in [
        "/takeoff",
        "../takeoff",
        "dir/takeoff",
        "./takeoff",
        "takeoff/../takeoff",
    ] {
        invalid.push(copy_archive(&[(name, b'0', 0o755, &data)]));
    }
    for kind in *b"125634" {
        invalid.push(copy_archive(&[("takeoff", kind, 0o755, b"")]));
    }
    invalid.push(copy_archive(&[("takeoff", b'0', 0o644, &data)]));
    invalid.push(copy_archive(&[("takeoff", b'0', 0o755, b"not ELF")]));
    let raw = copy_archive(&[good]);
    invalid.push(raw[..511].to_vec());
    invalid.push(raw[..512 + data.len() - 1].to_vec());
    let mut damaged_header = raw;
    damaged_header[0] ^= 1;
    invalid.push(damaged_header);
    for raw in invalid {
        assert!(read_binary(&raw, "takeoff").is_err());
    }
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

fn image_metadata(id: char) -> Value {
    json!({"Os": "linux", "Architecture": "amd64", "Id": format!("sha256:{}", id.to_string().repeat(64))})
}

#[test]
fn image_inspection_requires_exactly_one_linux_amd64_immutable_image() {
    let valid = image_metadata('a');
    assert_eq!(
        inspected_image(&serde_json::to_vec(&json!([valid])).unwrap(), "runtime:tag").unwrap(),
        format!("sha256:{}", "a".repeat(64))
    );
    for value in [
        json!([]),
        json!([valid, valid]),
        json!({}),
        json!([null]),
        json!(["image"]),
    ] {
        assert!(inspected_image(&serde_json::to_vec(&value).unwrap(), "runtime:tag").is_err());
    }
    assert!(inspected_image(b"not json", "runtime:tag").is_err());
    for (os, architecture) in [
        (json!("linux"), json!("arm64")),
        (json!("windows"), json!("amd64")),
        (json!("darwin"), json!("amd64")),
        (json!("linux"), Value::Null),
    ] {
        let mut invalid = valid.clone();
        invalid["Os"] = os;
        invalid["Architecture"] = architecture;
        assert!(inspected_image(
            &serde_json::to_vec(&json!([invalid])).unwrap(),
            "runtime:tag"
        )
        .is_err());
    }
    for id in [
        json!(""),
        json!("runtime:tag"),
        json!(format!("sha256:{}", "a".repeat(63))),
        json!(format!("sha256:{}", "A".repeat(64))),
        Value::Null,
        json!(42),
    ] {
        let mut invalid = valid.clone();
        invalid["Id"] = id;
        assert!(inspected_image(
            &serde_json::to_vec(&json!([invalid])).unwrap(),
            "runtime:tag"
        )
        .is_err());
    }
}

#[test]
fn output_failure_removes_only_created_files_and_owned_empty_directory() {
    let root = TempDir::new().unwrap();
    let output = root.path().join("output");
    let mut count = 0;
    let result = package_with_writer("v1", &binaries(), &output, |file, name, binary| {
        count += 1;
        if count == 2 {
            file.write_all(b"partial archive")?;
            return Err("injected write failure".into());
        }
        write_archive(file, name, binary)
    });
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
        let result = package_with_writer("v1", &binaries(), &output, |file, name, binary| {
            if name == "takeoff" {
                fs::write(output.join(collision), b"unrelated bytes")?;
            }
            if collision == "unrelated" {
                return Err("injected failure".into());
            }
            write_archive(file, name, binary)
        });
        assert!(result.is_err());
        assert_eq!(
            fs::read(output.join(collision)).unwrap(),
            b"unrelated bytes"
        );
        assert_eq!(fs::read_dir(&output).unwrap().count(), 1);
    }
}

#[derive(Default)]
struct MemoryDocker {
    calls: Vec<Vec<String>>,
    containers: BTreeMap<String, String>,
    image_inspections: usize,
    copies: usize,
    bad_second_image: bool,
    fail_create: bool,
    fail_copy: usize,
    corrupt_copy: usize,
    unowned: Option<String>,
    inspect_failure: bool,
    remove_failure: bool,
}

fn output(ok: bool, stdout: Vec<u8>, stderr: &str) -> Output {
    Output {
        status: std::process::ExitStatus::from_raw(if ok { 0 } else { 256 }),
        stdout,
        stderr: stderr.as_bytes().to_vec(),
    }
}

impl Docker for MemoryDocker {
    fn invoke(&mut self, args: &[&str], check: bool) -> Result<Output> {
        self.calls
            .push(args.iter().map(|s| (*s).to_owned()).collect());
        let result = match args {
            ["image", "inspect", "--", _] => {
                self.image_inspections += 1;
                let mut metadata = image_metadata(if self.image_inspections == 1 {
                    'a'
                } else {
                    'b'
                });
                if self.bad_second_image && self.image_inspections == 2 {
                    metadata["Architecture"] = json!("arm64");
                }
                output(true, serde_json::to_vec(&json!([metadata]))?, "")
            }
            ["create", "--name", name, "--label", label, ..] => {
                self.containers.insert(
                    (*name).into(),
                    label.strip_prefix(&format!("{LABEL}=")).unwrap().into(),
                );
                output(
                    !self.fail_create,
                    Vec::new(),
                    "injected partial create failure",
                )
            }
            ["cp", source, "-"] => {
                self.copies += 1;
                let name = source.split(":/").nth(1).unwrap();
                let data = if self.corrupt_copy == self.copies {
                    b"not ELF".to_vec()
                } else {
                    elf(name.as_bytes())
                };
                output(
                    self.fail_copy != self.copies,
                    copy_archive(&[(name, b'0', 0o755, &data)]),
                    "injected extraction failure",
                )
            }
            ["container", "inspect", name] => {
                if self.inspect_failure {
                    output(false, Vec::new(), "daemon unavailable")
                } else if let Some(owner) = self.containers.get(*name) {
                    let owner = if self
                        .unowned
                        .as_ref()
                        .is_some_and(|suffix| name.ends_with(suffix.as_str()))
                    {
                        "someone-else"
                    } else {
                        owner
                    };
                    output(
                        true,
                        serde_json::to_vec(&json!([{"Config": {"Labels": {LABEL: owner}}}]))?,
                        "",
                    )
                } else {
                    output(false, Vec::new(), "No such container")
                }
            }
            ["container", "rm", "--force", name] => {
                if !self.remove_failure {
                    self.containers.remove(*name);
                }
                output(!self.remove_failure, Vec::new(), "injected removal failure")
            }
            _ => panic!("unexpected Docker operation: {args:?}"),
        };
        if check && !result.status.success() {
            Err(String::from_utf8_lossy(&result.stderr).into_owned().into())
        } else {
            Ok(result)
        }
    }
}

#[test]
fn extraction_pins_both_images_and_uses_only_hardened_never_started_containers() {
    let root = TempDir::new().unwrap();
    let output = root.path().join("output");
    let mut docker = MemoryDocker::default();
    run_with_docker(&mut docker, "v1", "client:tag", "daemon:tag", &output).unwrap();
    assert_eq!(docker.image_inspections, 2);
    assert_eq!(docker.calls[0], ["image", "inspect", "--", "client:tag"]);
    assert_eq!(docker.calls[1], ["image", "inspect", "--", "daemon:tag"]);
    let creates: Vec<_> = docker.calls.iter().filter(|c| c[0] == "create").collect();
    assert_eq!(creates.len(), 2);
    for (create, id) in creates.iter().zip(['a', 'b']) {
        assert_eq!(
            create.last().unwrap(),
            &format!("sha256:{}", id.to_string().repeat(64))
        );
        for option in [
            "--platform=linux/amd64",
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
        ] {
            assert!(create.iter().any(|arg| arg == option));
        }
    }
    assert!(!docker
        .calls
        .iter()
        .any(|call| matches!(call[0].as_str(), "start" | "run")));
    assert!(docker.containers.is_empty());
    assert!(output.join("SHA256SUMS").is_file());
}

#[test]
fn validation_failures_do_not_create_output_or_extraction_containers() {
    let root = TempDir::new().unwrap();
    let output = root.path().join("output");
    let mut docker = MemoryDocker::default();
    assert!(run_with_docker(&mut docker, "vnext", "client", "daemon", &output).is_err());
    assert!(docker.calls.is_empty());
    fs::create_dir(&output).unwrap();
    assert!(run_with_docker(&mut docker, "v1", "client", "daemon", &output).is_err());
    assert!(docker.calls.is_empty());
    fs::remove_dir(&output).unwrap();
    docker.bad_second_image = true;
    assert!(run_with_docker(&mut docker, "v1", "client", "daemon", &output).is_err());
    assert_eq!(docker.calls.len(), 2);
    assert!(!output.exists());
}

#[test]
fn partial_create_and_extraction_failures_clean_up_only_owned_containers() {
    let root = TempDir::new().unwrap();
    for (fail_create, fail_copy, corrupt_copy) in [
        (true, 0, 0),
        (false, 1, 0),
        (false, 2, 0),
        (false, 0, 1),
        (false, 0, 2),
    ] {
        let mut docker = MemoryDocker {
            fail_create,
            fail_copy,
            corrupt_copy,
            ..Default::default()
        };
        docker
            .containers
            .insert("unrelated".into(), "another-owner".into());
        let output = root.path().join("output");
        assert!(run_with_docker(&mut docker, "v1", "client", "daemon", &output).is_err());
        assert_eq!(
            docker.containers,
            BTreeMap::from([("unrelated".into(), "another-owner".into())])
        );
        assert!(!output.exists());
    }
}

#[test]
fn cleanup_refuses_unowned_containers_but_continues_other_owned_cleanup() {
    let mut docker = MemoryDocker {
        unowned: Some("takeoffd".into()),
        ..Default::default()
    };
    let error = extract_binaries(&mut docker, "client", "daemon")
        .unwrap_err()
        .to_string();
    assert!(error.contains("refusing to remove unowned container"));
    assert_eq!(docker.containers.len(), 1);
    assert!(docker
        .containers
        .keys()
        .next()
        .unwrap()
        .ends_with("takeoffd"));
    assert!(!docker
        .calls
        .iter()
        .any(|c| c[0] == "container" && c[1] == "rm" && c.last().unwrap().ends_with("takeoffd")));
}

#[test]
fn cleanup_reports_inspection_and_removal_failures_and_tolerates_missing_owned_names() {
    for (inspect_failure, remove_failure) in [(true, false), (false, true)] {
        let mut docker = MemoryDocker {
            inspect_failure,
            remove_failure,
            ..Default::default()
        };
        assert!(extract_binaries(&mut docker, "client", "daemon")
            .unwrap_err()
            .to_string()
            .contains("container cleanup failed"));
        assert_eq!(docker.containers.len(), 2);
    }
    let mut docker = MemoryDocker::default();
    let mut containers = Containers::new(&mut docker);
    containers.names.push("already-absent-owned-name".into());
    containers.cleanup().unwrap();
}
