//! Target and toolchain configuration, shared by the CLI and library clients.
use sha2::{Digest, Sha256};
use std::{io::Read, path::{Path, PathBuf}, process::Command};

/// CPU architecture, independently of the operating system and C ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Architecture {
    X86_64,
    Aarch64,
}

/// Supported or planned operating systems. Describing a platform does not
/// imply that its compiler, runtime or SDK has been implemented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperatingSystem {
    Linux,
    Soso,
    MacOs,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Abi {
    Gnu,
    Freestanding,
    Darwin,
    Msvc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectFormat {
    Elf,
    MachO,
    Coff,
}

/// Valid platform combinations for the native ports. The public Target
/// remains the set of enabled compilation targets until each port is tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Platform {
    arch: Architecture,
    os: OperatingSystem,
    abi: Abi,
}

impl Platform {
    pub const LINUX_X86_64: Self = Self { arch: Architecture::X86_64, os: OperatingSystem::Linux, abi: Abi::Gnu };
    pub const SOSO_X86_64: Self = Self { arch: Architecture::X86_64, os: OperatingSystem::Soso, abi: Abi::Freestanding };
    pub const MACOS_X86_64: Self = Self { arch: Architecture::X86_64, os: OperatingSystem::MacOs, abi: Abi::Darwin };
    pub const MACOS_AARCH64: Self = Self { arch: Architecture::Aarch64, os: OperatingSystem::MacOs, abi: Abi::Darwin };
    pub const WINDOWS_X86_64: Self = Self { arch: Architecture::X86_64, os: OperatingSystem::Windows, abi: Abi::Msvc };
    pub const WINDOWS_AARCH64: Self = Self { arch: Architecture::Aarch64, os: OperatingSystem::Windows, abi: Abi::Msvc };

    pub const fn architecture(self) -> Architecture { self.arch }
    pub const fn os(self) -> OperatingSystem { self.os }
    pub const fn abi(self) -> Abi { self.abi }

    pub const fn object_format(self) -> ObjectFormat {
        match self.os {
            OperatingSystem::Linux | OperatingSystem::Soso => ObjectFormat::Elf,
            OperatingSystem::MacOs => ObjectFormat::MachO,
            OperatingSystem::Windows => ObjectFormat::Coff,
        }
    }

    pub const fn executable_suffix(self) -> &'static str {
        match self.os {
            OperatingSystem::Windows => ".exe",
            _ => "",
        }
    }

    pub const fn triple(self) -> &'static str {
        match (self.os, self.arch, self.abi) {
            (OperatingSystem::Linux, Architecture::X86_64, Abi::Gnu) => "x86_64-unknown-linux-gnu",
            (OperatingSystem::Soso, Architecture::X86_64, Abi::Freestanding) => "x86_64-unknown-none-elf",
            (OperatingSystem::MacOs, Architecture::X86_64, Abi::Darwin) => "x86_64-apple-darwin",
            (OperatingSystem::MacOs, Architecture::Aarch64, Abi::Darwin) => "arm64-apple-darwin",
            (OperatingSystem::Windows, Architecture::X86_64, Abi::Msvc) => "x86_64-pc-windows-msvc",
            (OperatingSystem::Windows, Architecture::Aarch64, Abi::Msvc) => "aarch64-pc-windows-msvc",
            _ => unreachable!(),
        }
    }

    /// The actual host, not a Linux fallback on a different operating system.
    pub fn host() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") if cfg!(target_env = "gnu") => Some(Self::LINUX_X86_64),
            ("soso", "x86_64") => Some(Self::SOSO_X86_64),
            ("macos", "x86_64") => Some(Self::MACOS_X86_64),
            ("macos", "aarch64") => Some(Self::MACOS_AARCH64),
            ("windows", "x86_64") if cfg!(target_env = "msvc") => Some(Self::WINDOWS_X86_64),
            ("windows", "aarch64") if cfg!(target_env = "msvc") => Some(Self::WINDOWS_AARCH64),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Target {
    #[default]
    Linux,
    Soso,
    /// Experimental native macOS Intel bootstrap.
    #[value(name = "macos-x86-64")]
    MacOsX86_64,
    /// Experimental native macOS Apple Silicon bootstrap.
    #[value(name = "macos-arm64")]
    MacOsAarch64,
    /// Experimental native Windows x86-64 bootstrap (MSVC ABI).
    #[value(name = "windows-x86-64")]
    WindowsX86_64,
    /// Experimental native Windows ARM64 bootstrap (MSVC ABI).
    #[value(name = "windows-arm64")]
    WindowsAarch64,
}

impl Target {
    pub fn host() -> Self {
        match Platform::host() {
            Some(Platform::SOSO_X86_64) => Self::Soso,
            Some(Platform::MACOS_X86_64) => Self::MacOsX86_64,
            Some(Platform::MACOS_AARCH64) => Self::MacOsAarch64,
            Some(Platform::WINDOWS_X86_64) => Self::WindowsX86_64,
            Some(Platform::WINDOWS_AARCH64) => Self::WindowsAarch64,
            _ => Self::Linux,
        }
    }
    pub const fn platform(self) -> Platform {
        match self {
            Self::Linux => Platform::LINUX_X86_64,
            Self::Soso => Platform::SOSO_X86_64,
            Self::MacOsX86_64 => Platform::MACOS_X86_64,
            Self::MacOsAarch64 => Platform::MACOS_AARCH64,
            Self::WindowsX86_64 => Platform::WINDOWS_X86_64,
            Self::WindowsAarch64 => Platform::WINDOWS_AARCH64,
        }
    }

    pub fn triple(self) -> &'static str {
        self.platform().triple()
    }

    pub const fn is_darwin(self) -> bool {
        matches!(self, Self::MacOsX86_64 | Self::MacOsAarch64)
    }

    pub const fn is_windows(self) -> bool {
        matches!(self, Self::WindowsX86_64 | Self::WindowsAarch64)
    }

    pub const fn is_experimental_native(self) -> bool {
        self.is_darwin() || self.is_windows()
    }

    /// The new native ports are deliberately not cross compilation targets:
    /// host headers, libraries, Rust staticlibs and SDK must agree.
    pub fn native_platform_available(self) -> bool {
        self.is_experimental_native() && Platform::host() == Some(self.platform())
    }

    pub fn native_darwin_available(self) -> bool {
        self.is_darwin() && self.native_platform_available()
    }
}

/// Resolve a tool without depending on the external Unix `which` program.
pub(crate) fn resolve_tool(tool: &Path) -> Option<PathBuf> {
    fn executable(path: &Path) -> bool {
        let Ok(meta) = path.metadata() else { return false };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return false;
            }
        }
        true
    }

    fn candidate(path: &Path) -> Option<PathBuf> {
        if executable(path) {
            return Some(path.to_path_buf());
        }
        #[cfg(windows)]
        if path.extension().is_none() {
            let path = path.with_extension("exe");
            if executable(&path) {
                return Some(path);
            }
        }
        None
    }

    if tool.is_absolute() || tool.components().count() > 1 {
        return candidate(tool);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| candidate(&dir.join(tool)))
}

#[derive(Debug, Clone)]
pub struct Toolchain {
    pub target: Target,
    pub cc: PathBuf,
    pub linker: PathBuf,
    pub sdk: PathBuf,
}

impl Default for Toolchain {
    fn default() -> Self {
        Self::new(Target::host())
    }
}

impl Toolchain {
    pub fn new(target: Target) -> Self {
        let native = cfg!(target_os = "soso");
        Self {
            target,
            cc: std::env::var_os("SAL_CC")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    if native {
                        "/lib/sal/bin/sal-llc".into()
                    } else {
                        "clang".into()
                    }
                }),
            linker: std::env::var_os("SAL_LD")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    if native {
                        "/bin/wild-soso".into()
                    } else {
                        "rust-lld".into()
                    }
                }),
            sdk: std::env::var_os("SAL_SDK")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/lib/sal".into()),
        }
    }

    /// Computed once per build. SDK manifest includes hashes of all runtime artifacts.
    pub fn identity(&self) -> String {
        let mut h = Sha256::new();
        h.update(format!("sal-target-v1:{self:?}"));
        for tool in [&self.cc, &self.linker] {
            // Native tools may be rebuilt without changing their version string.
            // Hash explicitly configured regular files even before they are
            // executable; identity must change when their contents change.
            // Discovery for actual invocation still requires an executable.
            let path = if tool.is_file() {
                Some(tool.clone())
            } else {
                resolve_tool(tool)
            };
            if let Some(mut file) = path.and_then(|p| std::fs::File::open(p).ok()) {
                let mut buffer = [0u8; 32768];
                loop {
                    match file.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => h.update(&buffer[..n]),
                    }
                }
            }
            if let Ok(out) = Command::new(tool).arg("--version").output() {
                h.update(&out.stdout);
                h.update(&out.stderr);
            }
        }
        if self.target == Target::Soso {
            h.update(std::fs::read(self.sdk.join("manifest.txt")).unwrap_or_default());
        }
        hex::encode(h.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_explicit_executable_and_rejects_directory() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(resolve_tool(&exe).as_deref(), Some(exe.as_path()));
        assert!(resolve_tool(exe.parent().unwrap()).is_none());
        assert!(resolve_tool(&exe.with_file_name("sal-nonexistent-tool-347922")).is_none());
        #[cfg(windows)]
        assert_eq!(resolve_tool(&exe.with_extension("")).as_deref(), Some(exe.as_path()));
    }

    #[test]
    fn enabled_targets_keep_their_abi() {
        assert_eq!(Target::Linux.triple(), "x86_64-unknown-linux-gnu");
        assert_eq!(Target::Soso.triple(), "x86_64-unknown-none-elf");
        assert_eq!(Target::Soso.platform().abi(), Abi::Freestanding);
        assert_eq!(Target::Linux.platform().object_format(), ObjectFormat::Elf);
        assert_eq!(Target::MacOsX86_64.triple(), "x86_64-apple-darwin");
        assert_eq!(Target::MacOsAarch64.triple(), "arm64-apple-darwin");
        assert!(Target::MacOsAarch64.is_darwin());
        assert!(!Target::Linux.is_darwin());
        assert_eq!(Target::WindowsX86_64.triple(), "x86_64-pc-windows-msvc");
        assert_eq!(Target::WindowsAarch64.triple(), "aarch64-pc-windows-msvc");
        assert!(Target::WindowsAarch64.is_windows());
        assert!(Target::WindowsX86_64.is_experimental_native());
        assert!(!Target::Soso.is_experimental_native());
        assert_eq!(Target::WindowsX86_64.platform().executable_suffix(), ".exe");
    }

    #[test]
    fn planned_native_platforms_have_distinct_triples() {
        let cases = [
            (Platform::MACOS_X86_64, Architecture::X86_64, "x86_64-apple-darwin", ObjectFormat::MachO, ""),
            (Platform::MACOS_AARCH64, Architecture::Aarch64, "arm64-apple-darwin", ObjectFormat::MachO, ""),
            (Platform::WINDOWS_X86_64, Architecture::X86_64, "x86_64-pc-windows-msvc", ObjectFormat::Coff, ".exe"),
            (Platform::WINDOWS_AARCH64, Architecture::Aarch64, "aarch64-pc-windows-msvc", ObjectFormat::Coff, ".exe"),
        ];
        for (platform, arch, triple, format, suffix) in cases {
            assert_eq!(platform.architecture(), arch);
            assert_eq!(platform.triple(), triple);
            assert_eq!(platform.object_format(), format);
            assert_eq!(platform.executable_suffix(), suffix);
        }
    }
}
