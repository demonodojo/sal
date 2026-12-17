//! Independently exercise the actual native mediator, without relying on SAL
//! lowering or LLVM. The only network traffic stays on loopback.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

#[test]
fn native_tcp_session_table_rejects_foreign_endpoint_stale_and_exhausted_handles() {
    use std::{fs, process::Command};
    let cc = "clang";
    if !Command::new(cc).arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping native mediator test: clang unavailable");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("test.c");
    let binary = dir.path().join("test");
    let harness = r#"
#include <assert.h>
#include <errno.h>
#include <unistd.h>
#include <sys/socket.h>
#include <netinet/in.h>
#include <poll.h>

int main(void) {
    int listener = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (listener < 0 && (errno == EACCES || errno == EPERM)) return 77;
    assert(listener >= 0);
    struct sockaddr_in local = {0};
    local.sin_family = AF_INET;
    local.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    int bound = bind(listener, (struct sockaddr *)&local, sizeof(local));
    if (bound < 0 && (errno == EACCES || errno == EPERM)) return 77;
    assert(bound == 0);
    socklen_t size = sizeof(local);
    assert(getsockname(listener, (struct sockaddr *)&local, &size) == 0);
    assert(listen(listener, 32) == 0);
    struct scs_endpoint app = {0};
    app.owner = 1; app.length = 16;
    for (unsigned i = 0; i < 16; ++i) app.address[i] = ((unsigned char *)&local)[i];
    struct scs_endpoint lib = app;
    lib.owner = 2;
    struct scs_endpoint other = app;
    other.address[3] ^= 1;
    i64 id = scs_tcp_session(&app, 0, 0, 0);
    assert(id > 0);
    struct pollfd ready = {listener, POLLIN, 0};
    assert(poll(&ready, 1, 2000) == 1);
    int peer = accept(listener, 0, 0);
    assert(peer >= 0);
    assert(scs_tcp_session(&lib, 1, id, 42) == -1);
    assert(scs_tcp_session(&other, 2, id, 0) == -1);
    assert(scs_tcp_session(&lib, 3, id, 0) == -1);
    assert(scs_tcp_session(&app, 1, id, 256) == -1);
    assert(scs_tcp_session(&app, 1, id, 42) == 0);
    ready.fd = peer; ready.events = POLLIN; ready.revents = 0;
    assert(poll(&ready, 1, 2000) == 1);
    unsigned char byte = 0;
    assert(read(peer, &byte, 1) == 1 && byte == 42);
    byte = 255;
    assert(write(peer, &byte, 1) == 1);
    assert(scs_tcp_session(&app, 2, id, 0) == 255);
    assert(shutdown(peer, SHUT_WR) == 0);
    assert(scs_tcp_session(&app, 2, id, 0) == -2);
    assert(scs_tcp_session(&app, 3, id, 0) == 0);
    assert(scs_tcp_session(&app, 3, id, 0) == -1);
    close(peer);
    i64 ids[8];
    for (unsigned i = 0; i < 8; ++i) {
        ids[i] = scs_tcp_session(&app, 0, 0, 0);
        assert(ids[i] > id);
    }
    assert(scs_tcp_session(&app, 0, 0, 0) == -1);
    i64 lib_id = scs_tcp_session(&lib, 0, 0, 0);
    assert(lib_id > 0);
    assert(scs_tcp_session(&app, 3, lib_id, 0) == -1);
    assert(scs_tcp_session(&lib, 3, lib_id, 0) == 0);
    for (unsigned i = 0; i < 8; ++i) assert(scs_tcp_session(&app, 3, ids[i], 0) == 0);
    assert(scs_tcp_session(&app, 2, id, 0) == -1);
    close(listener);
    return 0;
}
"#;
    fs::write(&source, format!("{}\n{harness}", include_str!("../runtime/scs_file_scalar.c"))).unwrap();
    let compiled = Command::new(cc).args(["-std=c11", "-O2"])
        .arg(&source).arg("-o").arg(&binary).output().unwrap();
    assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stderr));
    let output = Command::new(&binary).output().unwrap();
    if output.status.code() == Some(77) {
        eprintln!("skipping native mediator test: loopback sockets unavailable");
        return;
    }
    assert!(output.status.success(), "{:?}: {}", output.status, String::from_utf8_lossy(&output.stderr));
}
