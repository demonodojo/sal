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
lipo -verify_arch "$(uname -m)" smoke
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
cd "$repo"
"$sal" --target "$target" selfhost --out "$tmp/selfhost stage2"
cd "$tmp"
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
echo "Native Darwin bootstrap, selfhost and Standard smoke gate passed ($target)"
