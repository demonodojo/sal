#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
# Experimental native Darwin bootstrap gate. Run on both Intel and arm64.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"
[[ "$(uname -s)" == Darwin ]] || { echo "requires native Darwin host" >&2; exit 1; }
case "$(uname -m)" in
  x86_64) target=macos-x86-64; triple=x86_64-apple-darwin ;;
  arm64) target=macos-arm64; triple=arm64-apple-darwin ;;
  *) echo "unsupported Darwin CPU" >&2; exit 1 ;;
esac
xcrun --find clang
cargo test --locked --lib target::tests
cargo build --locked --bin sal --bin standard
sal="$repo/target/debug/sal"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
cat > smoke.sal <<'SAL'
fn main() -> Int
    match "native"
        r"^nat" => 12
        _ => 1
SAL
"$sal" --target "$target" emit llvm smoke.sal > smoke.ll
grep -F "target triple = \"$triple\"" smoke.ll
"$sal" --target "$target" -o smoke build smoke.sal
file smoke | grep -F 'Mach-O'
lipo smoke -verify_arch "$(uname -m)"
status=0
./smoke || status=$?
[[ "$status" == 12 ]]
# Exercise default host selection as well as explicit target.
status=0
"$sal" run smoke.sal || status=$?
[[ "$status" == 12 ]]
cat > invalid.sal <<'SAL'
fn main() -> Int
    match "x"
        r"(" => 1
        _ => 0
SAL
if "$sal" check invalid.sal > invalid.log 2>&1; then
    echo "invalid regex unexpectedly accepted" >&2
    exit 1
fi
grep -F E_TYPE invalid.log
# Exercise selfhost on a multi-module fixture and an output path with spaces.
clang "$repo/tests/platform/link_argv.c" -o link_argv
./link_argv
clang -std=c11 "$repo/tests/platform/alloc_size.c" -o alloc_size
./alloc_size
clang "$repo/tests/platform/posix_spawn.c" "$repo/runtime/soso/linux_host_syscall.c" -o spawn
./spawn
clang -std=c11 "$repo/tests/platform/timeout_budget.c" -o timeout_budget
./timeout_budget
clang "$repo/tests/platform/posix_fd_inheritance.c" "$repo/runtime/soso/linux_host_syscall.c" -o fd_inheritance
./fd_inheritance
clang -pthread "$repo/tests/platform/posix_dirs.c" "$repo/runtime/soso/linux_host_syscall.c" -o posix_dirs
./posix_dirs
clang "$repo/tests/platform/capture_child.c" -o "capture child"
cd "$repo"
"$sal" --target "$target" -o "$tmp/capture-bootstrap" build tests/platform/capture_stdout.sal
"$tmp/capture-bootstrap" "$tmp/capture child"
"$sal" --target "$target" selfhost --out "$tmp/selfhost stage2"
SAL_RUNTIME="$repo/runtime" "$tmp/selfhost stage2" tests/platform/capture_stdout.sal -o "$tmp/capture-stage2"
"$tmp/capture-stage2" "$tmp/capture child"
cd "$tmp"
# Preserve real CRLF bytes even on Unix: blank lines must not dedent blocks.
printf 'fn main() -> Int\r\n    if true\r\n        x = 12\r\n  \r\n        # comment\r\n        x\r\n    else\r\n        0\r\n' > crlf.sal
"$sal" --target "$target" -o crlf-bootstrap build crlf.sal
SAL_RUNTIME="$repo/runtime" "./selfhost stage2" crlf.sal -o crlf-stage2
for bin in crlf-bootstrap crlf-stage2; do
    status=0
    "./$bin" || status=$?
    [[ "$status" == 12 ]]
done
cat > "single file.sal" <<'SAL'
fn main() -> Int
    12
SAL
SAL_RUNTIME="$repo/runtime" "./selfhost stage2" "single file.sal" -o "single binary"
status=0
"./single binary" || status=$?
[[ "$status" == 12 ]]
cat > helper.sal <<'SAL'
fn answer() -> Int
    12
SAL
cat > graph.sal <<'SAL'
import helper
fn main() -> Int
    answer()
SAL
SAL_RUNTIME="$repo/runtime" "./selfhost stage2" graph.sal -o "graph binary"
status=0
"./graph binary" || status=$?
[[ "$status" == 12 ]]
"$repo/target/debug/standard" check graph.sal
# Fresh Cargo artifacts and subsequent cached metadata, from paths with spaces.
mkdir "$tmp/ffi project"
cp -R "$repo/tests/platform/ffi-space/." "$tmp/ffi project/"
cd "$tmp/ffi project"
export SAL_RUNTIME="$repo/runtime"
for source in main.sal graph.sal; do
    "$sal" --target "$target" -o "$tmp/ffi bootstrap" build "$source"
    status=0
    "$tmp/ffi bootstrap" || status=$?
    [[ "$status" == 12 ]]
    "$tmp/selfhost stage2" "$source" -o "$tmp/ffi selfhost"
    status=0
    "$tmp/ffi selfhost" || status=$?
    [[ "$status" == 12 ]]
done
python3 "$repo/scripts/test-native-ownership.py" "$sal" "$tmp/selfhost stage2"
echo "Native Darwin bootstrap, selfhost, Rust FFI and Standard smoke gate passed ($target)"
