//! Resource mediation primitives for a future runtime bridge.
//! A lexical grant is checked before opening a file. Linux path resolution
//! prohibits symlinks, magic links and mount crossing. Other platforms deny.
//! This module is not yet called from generated SAL code.
use crate::capabilities::Capability;
use crate::security_scopes::{ScopedCapability, ScopedSet};
use std::fs::File;
use std::io;

pub struct ResourceGuard<'a> {
    grants: &'a ScopedSet,
}
impl<'a> ResourceGuard<'a> {
    pub fn new(grants: &'a ScopedSet) -> Self { Self { grants } }
    fn authorize(&self, request: ScopedCapability) -> io::Result<()> {
        if self.grants.covers(&request) { Ok(()) }
        else { Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("denied: {request}"))) }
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
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "not a regular file"));
        }
        Ok(file)
    }
    pub fn read_env(&self, name: &str) -> io::Result<Option<std::ffi::OsString>> {
        let request = ScopedCapability::environment(Capability::EnvRead, name)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.authorize(request)?;
        Ok(std::env::var_os(name))
    }
    /// Only literal socket addresses are supported; no implicit DNS resolution.
    pub fn connect(&self, address: std::net::SocketAddr) -> io::Result<std::net::TcpStream> {
        let request = ScopedCapability::endpoint(Capability::NetConnect, &address.ip().to_string(), address.port())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.authorize(request)?;
        std::net::TcpStream::connect(address)
    }
}
#[cfg(target_os = "linux")]
fn open_no_links(path: &str) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // openat2 uses a stable Linux UAPI structure. Do not fall back to open().
    #[repr(C)]
    struct OpenHow { flags: u64, mode: u64, resolve: u64 }
    let root = File::open("/")?;
    let relative = std::ffi::CString::new(path.trim_start_matches('/'))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"))?;
    let how = OpenHow {
        flags: (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY) as u64,
        mode: 0,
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_grants_fail_before_resource_access() {
        let grants = ScopedSet::default();
        let guard = ResourceGuard::new(&grants);
        assert_eq!(guard.open_read("/etc/passwd").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(guard.read_env("PATH").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(guard.connect("127.0.0.1:9".parse().unwrap()).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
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
