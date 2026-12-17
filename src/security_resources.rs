//! Resource mediation primitives for a future runtime bridge.
//! A lexical grant is checked before opening a file. Linux path resolution
//! prohibits symlinks, magic links and mount crossing. Other platforms deny.
//! This module is not yet called from generated SAL code.
use crate::capabilities::Capability;
use crate::security_scopes::{ScopedCapability, ScopedSet};
use std::fs::File;
use std::io;

/// Immutable, bounded byte snapshot. No raw address or mutable backing
/// buffer is exposed through this API. A future native ABI must use checked
/// handles, not the Rust object's address.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceBytes(std::sync::Arc<[u8]>);

impl ResourceBytes {
    pub const MAX_BYTES: usize = 1024 * 1024;
    pub(crate) fn new(bytes: Vec<u8>) -> io::Result<Self> {
        if bytes.len() > Self::MAX_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "resource exceeds snapshot limit"));
        }
        Ok(Self(bytes.into()))
    }
    pub fn len(&self) -> usize { self.0.len() }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
    pub fn byte(&self, index: usize) -> Option<u8> { self.0.get(index).copied() }
    pub fn utf8(&self) -> Result<&str, std::str::Utf8Error> { std::str::from_utf8(&self.0) }
}

pub struct ResourceGuard<'a> {
    grants: &'a ScopedSet,
}
impl<'a> ResourceGuard<'a> {
    pub fn new(grants: &'a ScopedSet) -> Self { Self { grants } }
    fn authorize(&self, request: ScopedCapability) -> io::Result<()> {
        if self.grants.covers(&request) { Ok(()) }
        else { Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("denied: {request}"))) }
    }
    /// Attenuate authority explicitly. Delegation cannot invent permissions,
    /// and the returned guard is tied to both the original and requested grants.
    pub fn delegate<'b>(&'b self, requested: &'b ScopedSet) -> io::Result<ResourceGuard<'b>> {
        if !requested.is_subset_of(self.grants) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                "delegation would expand resource authority"));
        }
        Ok(ResourceGuard::new(requested))
    }

    /// Opens a regular file for reading. No check-then-reopen by pathname.
    pub fn open_read(&self, path: &str) -> io::Result<File> {
        let request = ScopedCapability::path(Capability::FsRead, path)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.authorize(request)?;
        if path.ends_with('/') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected file"));
        }
        let file = open_no_links(path)?;
        if !safe_regular_file(&file)? {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "not a regular file"));
        }
        Ok(file)
    }
    /// Read at most MAX_BYTES + 1 from the already authorized descriptor.
    /// Oversized inputs fail rather than returning a silently truncated value.
    pub fn read_snapshot(&self, path: &str) -> io::Result<ResourceBytes> {
        use std::io::Read;
        let file = self.open_read(path)?;
        let mut bytes = Vec::new();
        file.take((ResourceBytes::MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        ResourceBytes::new(bytes)
    }

    /// Metadata-only access uses an O_PATH descriptor, so checking a FIFO
    /// or device never opens it for data I/O. No path is reopened.
    pub fn file_metadata(&self, path: &str) -> io::Result<std::fs::Metadata> {
        let request = ScopedCapability::path(Capability::FsMetadata, path)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.authorize(request)?;
        if path.ends_with('/') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected file"));
        }
        let file = open_metadata_no_links(path)?;
        if !safe_regular_file(&file)? {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "not a single-link regular file"));
        }
        file.metadata()
    }

    /// Create a new regular file, exclusively; never truncate an existing
    /// inode or follow a link. Existing-file mutation needs a stronger model.
    pub fn create_file(&self, path: &str) -> io::Result<File> {
        let request = ScopedCapability::path(Capability::FsWrite, path)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.authorize(request)?;
        if path.ends_with('/') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected file"));
        }
        create_no_links(path)
    }

    /// Bind exactly the authorized literal IP and port, without DNS.
    pub fn listen(&self, address: std::net::SocketAddr) -> io::Result<std::net::TcpListener> {
        let request = ScopedCapability::endpoint(Capability::NetListen, &address.ip().to_string(), address.port())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.authorize(request)?;
        reject_ipv6_scope(address)?;
        std::net::TcpListener::bind(address)
    }

    pub fn read_env(&self, name: &str) -> io::Result<Option<std::ffi::OsString>> {
        let request = ScopedCapability::environment(Capability::EnvRead, name)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.authorize(request)?;
        Ok(std::env::var_os(name))
    }
    /// Preserve OS bytes, including non-UTF-8 values, without modifying
    /// process-global environment state. Missing and empty remain distinct.
    #[cfg(unix)]
    pub fn env_snapshot(&self, name: &str) -> io::Result<Option<ResourceBytes>> {
        use std::os::unix::ffi::OsStringExt;
        self.read_env(name)?.map(|value| ResourceBytes::new(value.into_vec())).transpose()
    }

    /// Only literal socket addresses are supported; no implicit DNS resolution.
    pub fn connect(&self, address: std::net::SocketAddr) -> io::Result<std::net::TcpStream> {
        let request = ScopedCapability::endpoint(Capability::NetConnect, &address.ip().to_string(), address.port())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.authorize(request)?;
        reject_ipv6_scope(address)?;
        std::net::TcpStream::connect(address)
    }
}
#[cfg(target_os = "linux")]
fn safe_regular_file(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    // Refuse existing multiply-linked inodes: a pathname grant must not
    // authorize reading through an obvious hard-link alias.
    Ok(meta.is_file() && meta.nlink() == 1)
}
#[cfg(not(target_os = "linux"))]
fn safe_regular_file(_: &File) -> io::Result<bool> { Ok(false) }

fn reject_ipv6_scope(address: std::net::SocketAddr) -> io::Result<()> {
    if let std::net::SocketAddr::V6(v6) = address {
        if v6.scope_id() != 0 || v6.flowinfo() != 0 || v6.ip().to_ipv4_mapped().is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "scoped or IPv4-mapped IPv6 addresses are not supported"));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_no_links(path: &str) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;
    // Pin and inspect the inode before opening it for data. In particular,
    // a device's open handler must never run during the initial lookup.
    let pinned = open_metadata_no_links(path)?;
    let before = pinned.metadata()?;
    if !before.is_file() || before.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "not a single-link regular file"));
    }
    // This is a trusted procfs descriptor lookup, not a second lookup of
    // the attacker-controlled pathname. Refuse non-procfs mounts.
    let proc = File::open("/proc/self/fd")?;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(proc.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { info.assume_init() }.f_type as u64 != 0x9fa0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "trusted procfs required"));
    }
    let name = std::ffi::CString::new(pinned.as_raw_fd().to_string()).unwrap();
    let fd = unsafe { libc::openat(proc.as_raw_fd(), name.as_ptr(),
        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    let file = unsafe { File::from_raw_fd(fd) };
    let after = file.metadata()?;
    if !after.is_file() || after.nlink() != 1
        || before.dev() != after.dev() || before.ino() != after.ino() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "file identity changed"));
    }
    Ok(file)
}
#[cfg(target_os = "linux")]
fn open_metadata_no_links(path: &str) -> io::Result<File> {
    open_linux(path, libc::O_PATH, 0)
}
#[cfg(not(target_os = "linux"))]
fn open_metadata_no_links(_: &str) -> io::Result<File> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "safe metadata mediation unavailable"))
}

#[cfg(target_os = "linux")]
fn create_no_links(path: &str) -> io::Result<File> {
    open_linux(path, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOCTTY, 0o600)
}
#[cfg(target_os = "linux")]
fn open_linux(path: &str, flags: i32, mode: u64) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // openat2 uses a stable Linux UAPI structure. Do not fall back to open().
    #[repr(C)]
    struct OpenHow { flags: u64, mode: u64, resolve: u64 }
    let root = File::open("/")?;
    let relative = std::ffi::CString::new(path.trim_start_matches('/'))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"))?;
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC) as u64,
        mode,
        // RESOLVE_NO_XDEV | NO_MAGICLINKS | NO_SYMLINKS | BENEATH
        resolve: 0x01 | 0x02 | 0x04 | 0x08,
    };
    let fd = unsafe { libc::syscall(libc::SYS_openat2, root.as_raw_fd(), relative.as_ptr(),
        &how as *const OpenHow, std::mem::size_of::<OpenHow>()) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}
#[cfg(not(target_os = "linux"))]
fn open_no_links(_: &str) -> io::Result<File> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "safe path mediation unavailable"))
}

#[cfg(not(target_os = "linux"))]
fn create_no_links(_: &str) -> io::Result<File> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "safe path mediation unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn immutable_snapshots_bound_size_and_index() {
        let data = ResourceBytes::new(vec![0, 255, 42]).unwrap();
        assert_eq!(data.len(), 3);
        assert_eq!(data.byte(1), Some(255));
        assert_eq!(data.byte(3), None);
        assert_eq!(data.byte(usize::MAX), None);
        assert!(data.utf8().is_err());
        assert_eq!(data.clone(), data);
        assert!(ResourceBytes::new(vec![0; ResourceBytes::MAX_BYTES + 1]).is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn file_snapshot_is_immutable_and_bounded_after_open() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data");
        std::fs::write(&file, [0, 1, 255]).unwrap();
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::path(Capability::FsRead, file.to_str().unwrap()).unwrap());
        let guard = ResourceGuard::new(&grants);
        let first = match guard.read_snapshot(file.to_str().unwrap()) {
            Ok(data) => data,
            Err(e) if matches!(e.raw_os_error(), Some(libc::EXDEV) | Some(libc::ENOSYS)) => return,
            Err(e) => panic!("read snapshot: {e}"),
        };
        assert_eq!(first.byte(2), Some(255));
        std::fs::write(&file, b"changed").unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(first.byte(2), Some(255));
        assert_eq!(guard.read_snapshot(file.to_str().unwrap()).unwrap().utf8().unwrap(), "changed");
        std::fs::write(&file, vec![0; ResourceBytes::MAX_BYTES + 1]).unwrap();
        assert_eq!(guard.read_snapshot(file.to_str().unwrap()).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn snapshot_operations_require_resource_authority() {
        let grants = ScopedSet::default();
        let guard = ResourceGuard::new(&grants);
        assert_eq!(guard.read_snapshot("/data/a").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        #[cfg(unix)]
        assert_eq!(guard.env_snapshot("PATH").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
    #[test]
    fn delegation_can_only_attenuate_authority() {
        let mut parent = ScopedSet::default();
        parent.insert(ScopedCapability::path(Capability::FsRead, "/data/").unwrap());
        let guard = ResourceGuard::new(&parent);
        let mut narrower = ScopedSet::default();
        narrower.insert(ScopedCapability::path(Capability::FsRead, "/data/sub/").unwrap());
        let child = guard.delegate(&narrower).unwrap();
        assert!(child.authorize(ScopedCapability::path(Capability::FsRead, "/data/sub/file").unwrap()).is_ok());
        assert!(child.authorize(ScopedCapability::path(Capability::FsRead, "/data/other").unwrap()).is_err());
        assert!(child.delegate(&parent).is_err());
        let mut writes = ScopedSet::default();
        writes.insert(ScopedCapability::path(Capability::FsWrite, "/data/sub/").unwrap());
        assert!(guard.delegate(&writes).is_err());
    }
    #[test]
    fn missing_grants_fail_before_resource_access() {
        let grants = ScopedSet::default();
        let guard = ResourceGuard::new(&grants);
        assert_eq!(guard.open_read("/etc/passwd").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(guard.create_file("/tmp/sal-denied").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(guard.listen("127.0.0.1:12345".parse().unwrap()).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(guard.read_env("PATH").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(guard.connect("127.0.0.1:9".parse().unwrap()).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn read_guard_refuses_fifo_before_data_open() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::path(Capability::FsRead, path.to_str().unwrap()).unwrap());
        assert!(ResourceGuard::new(&grants).open_read(path.to_str().unwrap()).is_err());
    }
    #[test]
    fn metadata_permission_does_not_grant_read_or_write() {
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::path(Capability::FsMetadata, "/data/").unwrap());
        let guard = ResourceGuard::new(&grants);
        assert!(guard.authorize(ScopedCapability::path(Capability::FsMetadata, "/data/a").unwrap()).is_ok());
        assert_eq!(guard.open_read("/data/a").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(guard.create_file("/data/a").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(guard.file_metadata("/other/a").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn metadata_guard_rejects_symlinks_and_special_files() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
        let fifo = dir.path().join("fifo");
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::path(Capability::FsMetadata,
            &format!("{}/", dir.path().display())).unwrap());
        let guard = ResourceGuard::new(&grants);
        assert!(guard.file_metadata(link.to_str().unwrap()).is_err());
        assert!(guard.file_metadata(fifo.to_str().unwrap()).is_err());
    }
    #[test]
    fn rejects_mapped_and_scoped_ipv6() {
        assert!(reject_ipv6_scope("[::ffff:127.0.0.1]:80".parse().unwrap()).is_err());
        let addr = std::net::SocketAddrV6::new("fe80::1".parse().unwrap(), 80, 0, 1);
        assert!(reject_ipv6_scope(addr.into()).is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn existing_files_cannot_be_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing");
        std::fs::write(&path, "unchanged").unwrap();
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::path(Capability::FsWrite,
            &format!("{}/", dir.path().display())).unwrap());
        assert!(ResourceGuard::new(&grants).create_file(path.to_str().unwrap()).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "unchanged");
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn rejects_existing_hard_link_alias() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        let alias = dir.path().join("alias");
        std::fs::write(&original, "private").unwrap();
        std::fs::hard_link(&original, &alias).unwrap();
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::path(Capability::FsRead, alias.to_str().unwrap()).unwrap());
        assert!(ResourceGuard::new(&grants).open_read(alias.to_str().unwrap()).is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::path(Capability::FsRead,
            &format!("{}/", dir.path().display())).unwrap());
        assert!(ResourceGuard::new(&grants).open_read(link.to_str().unwrap()).is_err());
    }
}
