//! Preliminary inventory of sensitive builtin spellings (SCS04).
//! This table is not a security boundary: callers must resolve builtin identity,
//! distinguish user-defined names, and reject unclassified native entry points.
use crate::capabilities::{Capability, CapabilitySet};

pub fn known_builtin_capabilities(name: &str) -> Option<CapabilitySet> {
    use Capability::*;
    let caps: &[Capability] = match name {
        "load" | "read_file" | "file_len" | "file_byte" => &[FsRead],
        "path_readable" | "realpath" => &[FsMetadata],
        "write_file" | "file_create" | "write_png" | "mkdir_p" => &[FsWrite],
        "copy_file" | "copy_self" | "gated_copy_self" => &[FsRead, FsWrite],
        "tmp_path" => &[EnvRead, FsMetadata],
        "print" | "print_str" | "eprint_str" | "gated_print_str" => &[StdioWrite],
        "exec_capture" | "exec_compile" | "gated_exec_compile"
        | "clang" | "clang_obj" | "link_objs" => &[ProcessSpawn, FsRead, FsWrite],
        "getenv" | "env_len" | "env_byte" => &[EnvRead],
        "tcp_probe" | "tcp_open" | "tcp_send_byte" | "tcp_recv_byte" | "tcp_close" => &[NetConnect],
        "tcp_listen" | "tcp_accept" | "tcp_server_send_byte" | "tcp_server_recv_byte" | "tcp_server_close" | "tcp_listener_close" => &[NetListen],
        "argv" | "argc" => &[SystemInfo],
        "now_ns" => &[Clock],
        "syscall" => &[UnsafeSyscall],
        "bytes_view_mem" | "str_into_raw" | "bytes_ptr" | "bytes_leak" | "bytes_view" | "bytes_copy" => &[UnsafeMemory],
        _ => return None,
    };
    Some(caps.iter().copied().collect())
}

/// Extern functions are a separate trust boundary, even if they look pure.
pub fn extern_capabilities() -> CapabilitySet {
    [Capability::Ffi].into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use Capability::*;

    #[test]
    fn distinguishes_read_write_and_metadata() {
        let read = known_builtin_capabilities("read_file").unwrap();
        assert!(read.contains(FsRead));
        assert!(!read.contains(FsWrite));
        assert!(known_builtin_capabilities("write_file").unwrap().contains(FsWrite));
        assert!(known_builtin_capabilities("realpath").unwrap().contains(FsMetadata));
    }

    #[test]
    fn compound_operations_require_multiple_capabilities() {
        let copy = known_builtin_capabilities("copy_file").unwrap();
        assert!(copy.contains(FsRead));
        assert!(copy.contains(FsWrite));
        let exec = known_builtin_capabilities("exec_compile").unwrap();
        for cap in [ProcessSpawn, FsRead, FsWrite] {
            assert!(exec.contains(cap));
        }
    }

    #[test]
    fn unknown_is_not_proven_safe() {
        assert_eq!(known_builtin_capabilities("unknown_native"), None);
        assert!(known_builtin_capabilities("syscall").unwrap().contains(UnsafeSyscall));
        assert!(extern_capabilities().contains(Ffi));
    }

    #[test]
    fn environment_clock_and_output_are_distinct() {
        assert!(known_builtin_capabilities("getenv").unwrap().contains(EnvRead));
        assert!(known_builtin_capabilities("now_ns").unwrap().contains(Clock));
        assert!(known_builtin_capabilities("print_str").unwrap().contains(StdioWrite));
    }
}
