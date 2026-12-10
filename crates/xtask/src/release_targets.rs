#[derive(Clone, Copy)]
pub(super) enum Executable {
    Elf { machine: u16, class: u8 },
    MachO(u32),
    Pe(u16),
}

pub(super) struct Package {
    pub binary: &'static str,
    pub platform: &'static str,
    pub executable: Executable,
    // The Docker export supplies the baseline Linux amd64 binaries.
    pub target: Option<&'static str>,
    pub cpu: Option<&'static str>,
}

impl Package {
    pub fn is_windows(&self) -> bool {
        matches!(self.executable, Executable::Pe(_))
    }

    pub fn filename(&self, version: &str) -> String {
        let extension = if self.is_windows() { "zip" } else { "tar.gz" };
        let Self {
            binary, platform, ..
        } = self;
        format!("{binary}-{version}-{platform}.{extension}")
    }

    pub fn entry(&self) -> &'static str {
        if self.is_windows() {
            "takeoff.exe"
        } else {
            self.binary
        }
    }
}

const AMD64_ELF: Executable = Executable::Elf {
    machine: 62,
    class: 2,
};
const ARM_ELF: Executable = Executable::Elf {
    machine: 40,
    class: 1,
};
const AMD64_MACH: Executable = Executable::MachO(0x0100_0007);
const AMD64_PE: Executable = Executable::Pe(0x8664);

const fn baseline(binary: &'static str) -> Package {
    Package {
        binary,
        platform: "linux-amd64",
        executable: AMD64_ELF,
        target: None,
        cpu: None,
    }
}

const fn client(
    platform: &'static str,
    executable: Executable,
    target: &'static str,
    cpu: Option<&'static str>,
) -> Package {
    Package {
        binary: "takeoff",
        platform,
        executable,
        target: Some(target),
        cpu,
    }
}

const LINUX_AMD64: &str = "x86_64-unknown-linux-musl";
const DARWIN_AMD64: &str = "x86_64-apple-darwin";
const WINDOWS_AMD64: &str = "x86_64-pc-windows-gnullvm";
const V2: Option<&str> = Some("x86-64-v2");
const V3: Option<&str> = Some("x86-64-v3");

pub(super) const PACKAGES: &[Package] = &[
    baseline("takeoff"),
    baseline("takeoffd"),
    client("linux-amd64v2", AMD64_ELF, LINUX_AMD64, V2),
    client("linux-amd64v3", AMD64_ELF, LINUX_AMD64, V3),
    client(
        "linux-arm64",
        Executable::Elf {
            machine: 183,
            class: 2,
        },
        "aarch64-unknown-linux-musl",
        None,
    ),
    client(
        "linux-armv5",
        ARM_ELF,
        "armv5te-unknown-linux-musleabi",
        Some("arm926ej-s"),
    ),
    client("linux-armv6", ARM_ELF, "arm-unknown-linux-musleabi", None),
    client(
        "linux-armv7",
        ARM_ELF,
        "armv7-unknown-linux-musleabihf",
        None,
    ),
    client(
        "linux-riscv64",
        Executable::Elf {
            machine: 243,
            class: 2,
        },
        "riscv64gc-unknown-linux-musl",
        None,
    ),
    client("darwin-amd64", AMD64_MACH, DARWIN_AMD64, None),
    client("darwin-amd64v2", AMD64_MACH, DARWIN_AMD64, V2),
    client("darwin-amd64v3", AMD64_MACH, DARWIN_AMD64, V3),
    client(
        "darwin-arm64",
        Executable::MachO(0x0100_000c),
        "aarch64-apple-darwin",
        None,
    ),
    client("windows-amd64", AMD64_PE, WINDOWS_AMD64, None),
    client("windows-amd64v2", AMD64_PE, WINDOWS_AMD64, V2),
    client("windows-amd64v3", AMD64_PE, WINDOWS_AMD64, V3),
    client(
        "windows-arm64",
        Executable::Pe(0xaa64),
        "aarch64-pc-windows-gnullvm",
        None,
    ),
];
