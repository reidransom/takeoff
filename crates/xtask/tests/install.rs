#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use flate2::{write::GzEncoder, Compression};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const TAG: &str = "v1.2.3";
const FILENAME: &str = "takeoff-v1.2.3-linux-amd64.tar.gz";
const PAYLOAD: &[u8] = b"#!/bin/sh\nexit 23\n";
const OLD: &[u8] = b"old executable";
const CURL: &str = r#"#!/bin/sh
set -eu
output=
write_out=
url=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output) output=$2; shift 2 ;;
        --write-out) write_out=$2; shift 2 ;;
        --proto|--proto-redir) shift 2 ;;
        https://*) url=$1; shift ;;
        *) shift ;;
    esac
done
source=$INSTALL_TEST_REMOTE/${url#https://github.com/}
[ -f "$source" ] || exit 22
if [ -n "$write_out" ]; then cat "$source"; else cp "$source" "$output"; fi
"#;

fn package(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for &(name, kind, payload) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644); // Installation, not the archive, supplies executable permissions.
        header.set_entry_type(tar::EntryType::new(kind));
        header.set_size(if kind == b'0' {
            payload.len() as u64
        } else {
            0
        });
        header.set_link_name("outside").unwrap();
        // Deliberately bypass path validation to exercise hostile archive names.
        header.as_mut_bytes()[..100].fill(0);
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        archive
            .append(&header, if kind == b'0' { payload } else { &[] })
            .unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap()
}

struct Fixture {
    root: TempDir,
    assets: PathBuf,
    metadata: PathBuf,
    bin: PathBuf,
    home: PathBuf,
    work: PathBuf,
    destination: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("takeoff-installer-test-")
            .tempdir()
            .unwrap();
        let remote = root.path().join("remote");
        let assets = remote.join(format!("reidransom/takeoff/releases/download/{TAG}"));
        fs::create_dir_all(&assets).unwrap();
        let metadata = remote.join("reidransom/takeoff/releases/latest");
        fs::write(
            &metadata,
            format!("https://github.com/reidransom/takeoff/releases/tag/{TAG}"),
        )
        .unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::write(bin.join("curl"), CURL).unwrap();
        fs::set_permissions(bin.join("curl"), fs::Permissions::from_mode(0o755)).unwrap();
        for tool in [
            "sh",
            "uname",
            "mktemp",
            "tar",
            "gzip",
            "sha256sum",
            "mkdir",
            "chmod",
            "mv",
            "rm",
            "cat",
            "cp",
        ] {
            let source = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|directory| directory.join(tool))
                .find(|path| {
                    fs::metadata(path)
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                })
                .unwrap_or_else(|| panic!("required installer test utility missing: {tool}"));
            symlink(fs::canonicalize(source).unwrap(), bin.join(tool)).unwrap();
        }
        let home = root.path().join("home");
        let work = root.path().join("tmp");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&work).unwrap();
        let destination = home.join(".local/bin/takeoff");
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(&destination, OLD).unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o751)).unwrap();
        let fixture = Self {
            root,
            assets,
            metadata,
            bin,
            home,
            work,
            destination,
        };
        fixture.write_package(&package(&[("takeoff", b'0', PAYLOAD)]));
        fixture
    }

    fn write_package(&self, bytes: &[u8]) {
        fs::write(self.assets.join(FILENAME), bytes).unwrap();
        fs::write(
            self.assets.join("SHA256SUMS"),
            format!("{:x}  {FILENAME}\n", Sha256::digest(bytes)),
        )
        .unwrap();
    }

    fn select_platform(&self, os: &str, machine: &str, platform: &str) {
        let uname = self.bin.join("uname");
        fs::remove_file(&uname).unwrap();
        fs::write(
            &uname,
            format!(
                "#!/bin/sh\ncase \"$1\" in -s) echo {os};; -m) echo {machine};; *) exit 1;; esac\n"
            ),
        )
        .unwrap();
        fs::set_permissions(uname, fs::Permissions::from_mode(0o755)).unwrap();
        let filename = format!("takeoff-{TAG}-{platform}.tar.gz");
        let bytes = fs::read(self.assets.join(FILENAME)).unwrap();
        fs::rename(self.assets.join(FILENAME), self.assets.join(&filename)).unwrap();
        fs::write(
            self.assets.join("SHA256SUMS"),
            format!("{:x}  {filename}\n", Sha256::digest(bytes)),
        )
        .unwrap();

        if os == "Darwin" {
            let sha256sum = self.bin.join("sha256sum");
            let gnu_sha256sum = fs::read_link(&sha256sum).unwrap();
            fs::remove_file(sha256sum).unwrap();
            let shasum = self.bin.join("shasum");
            fs::write(
                &shasum,
                format!(
                    "#!/bin/sh\n[ \"$*\" = '-a 256 -c -' ] || exit 1\nexec '{}' -c -\n",
                    gnu_sha256sum.display()
                ),
            )
            .unwrap();
            fs::set_permissions(shasum, fs::Permissions::from_mode(0o755)).unwrap();

            let mv = self.bin.join("mv");
            let gnu_mv = fs::read_link(&mv).unwrap();
            fs::remove_file(&mv).unwrap();
            fs::write(
                &mv,
                format!(
                    "#!/bin/sh\n[ \"$1\" = -fh ] || exit 1\nshift\nexec '{}' -fT \"$@\"\n",
                    gnu_mv.display()
                ),
            )
            .unwrap();
            fs::set_permissions(mv, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn run(&self, args: &[&OsStr]) -> Output {
        let mut child = Command::new(self.bin.join("sh"))
            .args(["-s", "--"])
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("TMPDIR", &self.work)
            .env("PATH", &self.bin)
            .env("LC_ALL", "C")
            .env("INSTALL_TEST_REMOTE", self.root.path().join("remote"))
            .current_dir(self.root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(include_bytes!("../../../install.sh"))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                let output = child.wait_with_output().unwrap();
                panic!("installer timed out: {output:?}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        child.wait_with_output().unwrap()
    }

    fn clean(&self) {
        assert_eq!(fs::read_dir(&self.work).unwrap().count(), 0);
        assert_eq!(
            fs::read_dir(self.destination.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
        assert!(!self.root.path().join("outside").exists());
    }

    fn preserved(&self, output: Output) {
        assert!(!output.status.success(), "unexpected success: {output:?}");
        assert_eq!(fs::read(&self.destination).unwrap(), OLD);
        assert_eq!(
            fs::metadata(&self.destination)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o751
        );
        self.clean();
    }

    fn installed(&self, path: &Path) {
        assert_eq!(fs::read(path).unwrap(), PAYLOAD);
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            Command::new(path).env_clear().status().unwrap().code(),
            Some(23)
        );
        self.clean();
    }
}

#[test]
fn latest_atomically_replaces_client_and_sets_executable_permissions() {
    let fixture = Fixture::new();
    let mut previous = File::open(&fixture.destination).unwrap();
    let output = fixture.run(&[]);
    assert!(output.status.success(), "{output:?}");
    fixture.installed(&fixture.destination);
    let mut bytes = Vec::new();
    previous.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, OLD, "replacement must not overwrite the old inode");
}

#[test]
fn selects_baseline_archive_for_each_supported_unix_platform() {
    for (os, machine, platform) in [
        ("Linux", "aarch64", "linux-arm64"),
        ("Linux", "armv5tel", "linux-armv5"),
        ("Linux", "armv6l", "linux-armv6"),
        ("Linux", "armv7l", "linux-armv7"),
        ("Linux", "riscv64", "linux-riscv64"),
        ("Darwin", "x86_64", "darwin-amd64"),
        ("Darwin", "arm64", "darwin-arm64"),
    ] {
        let fixture = Fixture::new();
        fixture.select_platform(os, machine, platform);
        let output = fixture.run(&[]);
        assert!(output.status.success(), "{os}/{machine}: {output:?}");
        fixture.installed(&fixture.destination);
    }
}

#[test]
fn unsupported_platforms_do_not_replace_the_client() {
    for (os, machine) in [
        ("Darwin", "riscv64"),
        ("Windows", "x86_64"),
        ("Linux", "i686"),
    ] {
        let fixture = Fixture::new();
        fixture.select_platform(os, machine, "unused");
        let output = fixture.run(&[]);
        assert!(String::from_utf8_lossy(&output.stderr).contains("support"));
        fixture.preserved(output);
    }
}

#[test]
fn pinned_release_needs_no_latest_metadata_and_supports_spaces() {
    let fixture = Fixture::new();
    fs::remove_file(&fixture.metadata).unwrap();
    let directory = fixture.root.path().join("custom directory");
    let output = fixture.run(&[
        OsStr::new("--version"),
        OsStr::new(TAG),
        OsStr::new("--install-dir"),
        directory.as_os_str(),
    ]);
    assert!(output.status.success(), "{output:?}");
    fixture.installed(&directory.join("takeoff"));
    assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    assert_eq!(fs::read(&fixture.destination).unwrap(), OLD);
    assert_eq!(
        fs::metadata(&fixture.destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o751
    );
}

#[test]
fn corrupt_or_missing_downloads_preserve_client() {
    let fixture = Fixture::new();
    let archive = fixture.assets.join(FILENAME);
    let original = fs::read(&archive).unwrap();
    let mut corrupt = original.clone();
    corrupt.extend_from_slice(b"corruption");
    fs::write(&archive, corrupt).unwrap();
    fixture.preserved(fixture.run(&[]));
    fs::write(&archive, original).unwrap();
    for name in [FILENAME, "SHA256SUMS"] {
        let path = fixture.assets.join(name);
        let content = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        fixture.preserved(fixture.run(&[]));
        fs::write(path, content).unwrap();
    }
}

#[test]
fn missing_duplicate_and_malformed_checksums_preserve_client() {
    let fixture = Fixture::new();
    let path = fixture.assets.join("SHA256SUMS");
    let checksum = fs::read_to_string(&path).unwrap();
    for content in [
        String::new(),
        checksum.repeat(2),
        format!("not-a-hash  {FILENAME}\n"),
        format!("{}  {FILENAME}\n", "a".repeat(63)),
        format!("{}  {FILENAME} extra\n", "a".repeat(64)),
    ] {
        fs::write(&path, content).unwrap();
        fixture.preserved(fixture.run(&[]));
    }
}

#[test]
fn unsafe_and_invalid_archives_preserve_client_and_cannot_escape() {
    let fixture = Fixture::new();
    let absolute = fixture.root.path().join("outside");
    let valid = ("takeoff", b'0', PAYLOAD);
    for entries in [
        vec![("../outside", b'0', PAYLOAD)],
        vec![(absolute.to_str().unwrap(), b'0', PAYLOAD)],
        vec![("/takeoff", b'0', PAYLOAD)],
        vec![("takeoff", b'2', &[][..])],
        vec![("takeoff", b'1', &[][..])],
        vec![("takeoff", b'5', &[][..])],
        vec![("takeoff", b'0', &[][..])],
        vec![valid, ("other", b'0', PAYLOAD)],
        vec![valid, valid],
        vec![],
    ] {
        fixture.write_package(&package(&entries));
        fixture.preserved(fixture.run(&[]));
    }
    fixture.write_package(b"not a gzip archive");
    fixture.preserved(fixture.run(&[]));
    let mut truncated = package(&[valid]);
    truncated.truncate(truncated.len() / 2);
    fixture.write_package(&truncated);
    fixture.preserved(fixture.run(&[]));
}

#[test]
fn invalid_tags_and_unexpected_latest_redirects_preserve_client() {
    let fixture = Fixture::new();
    for tag in [
        "../v1".to_owned(),
        "v1/other".to_owned(),
        "v1;id".to_owned(),
        "1.2.3".to_owned(),
        format!("v1{}", "x".repeat(127)),
    ] {
        fixture.preserved(fixture.run(&[OsStr::new("--version"), OsStr::new(&tag)]));
    }
    for metadata in [
        "",
        "https://github.com/reidransom/takeoff/releases/latest",
        "https://github.com/another/repo/releases/tag/v1",
        "https://github.com/reidransom/takeoff/releases/tag/../v1",
    ] {
        fs::write(&fixture.metadata, metadata).unwrap();
        fixture.preserved(fixture.run(&[]));
    }
}
