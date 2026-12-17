//! SCS12: resource scope algebra. These are policy descriptors, not runtime
//! authorization checks. Filesystem resolution and socket mediation are required
//! before any scoped capability can authorize a real operation.
use crate::capabilities::Capability;
use std::net::IpAddr;

#[derive(Clone, Debug, Eq, PartialEq)]
enum Scope {
    All,
    Directory(Vec<String>),
    File(Vec<String>),
    Host(String, u16),
    Environment(String),
    Executable(Vec<String>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedCapability {
    capability: Capability,
    scope: Scope,
}

fn path_components(path: &str) -> Result<Vec<String>, String> {
    // Deliberately POSIX only; reject ambiguous syntax rather than normalize
    // traversal, Windows paths, or platform-specific aliases.
    if !path.starts_with('/') || path.starts_with("//") || path.contains('\\')
        || path.chars().any(|c| c.is_control()) {
        return Err("expected an absolute POSIX path".into());
    }
    let body = path.trim_end_matches('/').trim_start_matches('/');
    if body.is_empty() { return Ok(Vec::new()); }
    body.split('/').map(|part| {
        if part.is_empty() || part == "." || part == ".." {
            Err("ambiguous path component".into())
        } else { Ok(part.to_owned()) }
    }).collect()
}

fn host_name(host: &str) -> Result<String, String> {
    if let Ok(ip) = host.parse::<IpAddr>() { return Ok(ip.to_string()); }
    let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if name.is_empty() || name.len() > 253 || name.split('.').any(|label|
        label.is_empty() || label.len() > 63 || label.starts_with('-') ||
        label.ends_with('-') || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
        return Err("expected literal IP or ASCII DNS hostname".into());
    }
    // Disallow ambiguous numeric host spellings interpreted differently by resolvers.
    if name.split('.').all(|label| {
        label.bytes().all(|b| b.is_ascii_digit())
            || label.strip_prefix("0x").is_some_and(|hex|
                !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    }) {
        return Err("ambiguous numeric hostname".into());
    }
    Ok(name)
}

impl std::fmt::Display for ScopedCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.capability.name())?;
        match &self.scope {
            Scope::All => Ok(()),
            Scope::Directory(parts) => {
                let path = if parts.is_empty() { "/".to_owned() } else { format!("/{}/", parts.join("/")) };
                write!(f, "({})", serde_json::to_string(&path).map_err(|_| std::fmt::Error)?)
            }
            Scope::File(parts) | Scope::Executable(parts) => {
                write!(f, "({})", serde_json::to_string(&format!("/{}", parts.join("/"))).map_err(|_| std::fmt::Error)?)
            }
            Scope::Host(host, port) => write!(f, "({}, {})", serde_json::to_string(host).map_err(|_| std::fmt::Error)?, port),
            Scope::Environment(name) => write!(f, "({})", serde_json::to_string(name).map_err(|_| std::fmt::Error)?),
        }
    }
}

impl ScopedCapability {
    pub fn unrestricted(capability: Capability) -> Self {
        Self { capability, scope: Scope::All }
    }

    pub fn path(capability: Capability, path: &str) -> Result<Self, String> {
        use Capability::*;
        let parts = path_components(path)?;
        let scope = match capability {
            FsRead | FsWrite | FsDelete | FsMetadata => {
                if path.ends_with('/') { Scope::Directory(parts) }
                else { Scope::File(parts) }
            }
            ProcessSpawn if !path.ends_with('/') && !parts.is_empty() => Scope::Executable(parts),
            _ => return Err("capability does not accept this path scope".into()),
        };
        Ok(Self { capability, scope })
    }

    pub fn endpoint(capability: Capability, host: &str, port: u16) -> Result<Self, String> {
        if !matches!(capability, Capability::NetConnect | Capability::NetListen) || port == 0 {
            return Err("expected connect/listen capability and nonzero port".into());
        }
        Ok(Self { capability, scope: Scope::Host(host_name(host)?, port) })
    }

    pub fn environment(capability: Capability, name: &str) -> Result<Self, String> {
        if !matches!(capability, Capability::EnvRead | Capability::EnvWrite)
            || name.is_empty() || name.contains('=') || name.chars().any(|c| c.is_control()) {
            return Err("invalid environment capability scope".into());
        }
        Ok(Self { capability, scope: Scope::Environment(name.to_owned()) })
    }

    pub fn capability(&self) -> Capability { self.capability }

    /// Exact POSIX file path only; directory and unrestricted grants do not
    /// identify a concrete runtime operand.
    pub(crate) fn exact_file_path(&self) -> Option<String> {
        match &self.scope {
            Scope::File(parts) => Some(format!("/{}", parts.join("/"))),
            _ => None,
        }
    }


    /// No resolver, scope ID or IPv4-mapped alias at the native boundary.
    pub(crate) fn literal_socket_address(&self) -> Option<std::net::SocketAddr> {
        let Scope::Host(host, port) = &self.scope else { return None };
        let ip = host.parse::<IpAddr>().ok()?;
        if matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some() || v6.is_unicast_link_local()) {
            return None;
        }
        // An unspecified destination can be interpreted as a local address.
        if ip.is_unspecified() || ip.is_multicast() { return None; }
        Some(std::net::SocketAddr::new(ip, *port))
    }

    pub(crate) fn exact_environment_name(&self) -> Option<&str> {
        match &self.scope {
            Scope::Environment(name) => Some(name),
            _ => None,
        }
    }

    /// Whether this request is covered by the grant. No cross-operation implication.
    pub fn is_subset_of(&self, grant: &Self) -> bool {
        if self.capability != grant.capability { return false; }
        match (&self.scope, &grant.scope) {
            (_, Scope::All) => true,
            (Scope::Directory(child), Scope::Directory(parent)) |
            (Scope::File(child), Scope::Directory(parent)) => child.starts_with(parent),
            (left, right) => left == right,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScopedSet(Vec<ScopedCapability>);

impl ScopedSet {
    pub fn insert(&mut self, cap: ScopedCapability) -> bool {
        if self.0.contains(&cap) { return false; }
        self.0.push(cap);
        true
    }

    pub fn iter(&self) -> impl Iterator<Item = &ScopedCapability> {
        self.0.iter()
    }

    pub fn covers(&self, request: &ScopedCapability) -> bool {
        self.0.iter().any(|grant| request.is_subset_of(grant))
    }

    pub fn is_subset_of(&self, allowed: &Self) -> bool {
        self.0.iter().all(|request| allowed.covers(request))
    }

    pub fn missing_from<'a>(&'a self, allowed: &Self) -> Vec<&'a ScopedCapability> {
        self.0.iter().filter(|request| !allowed.covers(request)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Capability::*;

    #[test]
    fn directory_inclusion_is_component_based() {
        let grant = ScopedCapability::path(FsRead, "/tmp/images/").unwrap();
        assert!(ScopedCapability::path(FsRead, "/tmp/images/a.png").unwrap().is_subset_of(&grant));
        assert!(!ScopedCapability::path(FsRead, "/tmp/images-private/a.png").unwrap().is_subset_of(&grant));
        assert!(!ScopedCapability::path(FsWrite, "/tmp/images/a.png").unwrap().is_subset_of(&grant));
        assert!(!ScopedCapability::unrestricted(FsRead).is_subset_of(&grant));
        assert!(grant.is_subset_of(&ScopedCapability::unrestricted(FsRead)));
    }

    #[test]
    fn rejects_ambiguous_paths() {
        for p in ["relative", "/tmp/../secret", "/tmp/./a", "//tmp/a", "/tmp//a", "/tmp\\a"] {
            assert!(ScopedCapability::path(FsRead, p).is_err(), "{p}");
        }
    }

    #[test]
    fn endpoints_match_exact_host_and_port() {
        let grant = ScopedCapability::endpoint(NetConnect, "EXAMPLE.com.", 443).unwrap();
        assert!(ScopedCapability::endpoint(NetConnect, "example.com", 443).unwrap().is_subset_of(&grant));
        assert!(!ScopedCapability::endpoint(NetConnect, "example.com", 80).unwrap().is_subset_of(&grant));
        assert!(!ScopedCapability::endpoint(NetConnect, "sub.example.com", 443).unwrap().is_subset_of(&grant));
        assert!(ScopedCapability::endpoint(NetConnect, "*.example.com", 443).is_err());
        assert!(ScopedCapability::endpoint(NetConnect, "127.1", 443).is_err());
        assert!(ScopedCapability::endpoint(NetConnect, "0x7f000001", 443).is_err());
        assert!(ScopedCapability::endpoint(NetConnect, "0x7f.0.0.1", 443).is_err());
    }

    #[test]
    fn environment_and_executable_scopes_are_exact() {
        let grant = ScopedCapability::environment(EnvRead, "TOKEN").unwrap();
        assert!(!ScopedCapability::environment(EnvRead, "TOKEN_OTHER").unwrap().is_subset_of(&grant));
        assert!(ScopedCapability::environment(EnvRead, "X=Y").is_err());
        let exe = ScopedCapability::path(ProcessSpawn, "/usr/bin/git").unwrap();
        assert!(!ScopedCapability::path(ProcessSpawn, "/usr/bin/gitea").unwrap().is_subset_of(&exe));
    }

    #[test]
    fn sets_deny_by_default() {
        let mut requested = ScopedSet::default();
        let mut allowed = ScopedSet::default();
        let cap = ScopedCapability::path(FsRead, "/tmp/a").unwrap();
        assert!(requested.insert(cap.clone()));
        assert!(!requested.insert(cap));
        assert!(!requested.is_subset_of(&allowed));
        assert_eq!(requested.missing_from(&allowed).len(), 1);
        allowed.insert(ScopedCapability::path(FsRead, "/tmp/").unwrap());
        assert!(requested.is_subset_of(&allowed));
    }
}
