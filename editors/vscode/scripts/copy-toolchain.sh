#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "$0")/../../.." && pwd)"
ext="$(cd "$(dirname "$0")/.." && pwd)"
arch="$(uname -m)"
case "$arch" in
  x86_64) triplet=linux-x64 ;;
  aarch64) triplet=linux-arm64 ;;
  *)
    echo "copy-toolchain: arquitectura no soportada: $arch" >&2
    exit 1
    ;;
esac
dest="$ext/bin/$triplet"
mkdir -p "$dest"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
cargo build --locked --release --manifest-path "$root/Cargo.toml" --bin sal
cp "$CARGO_TARGET_DIR/release/sal" "$dest/sal"
# El lanzador de Cargo necesita las fuentes del linter en la máquina del usuario.
cd "$root"
"$dest/sal" build "$root/standard/main.sal" --release -o "$dest/standard"
chmod +x "$dest/sal" "$dest/standard"
"$dest/sal" --version
echo "toolchain en $dest"
