#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
# Empaqueta sal para linux: bin/ (sal, standard) junto a los ficheros que el compilador busca
# a su lado (runtime/, std/, standard/; ver src/install.rs). Es lo que instala mise.
#
# Uso: scripts/paquete-linux.sh <dir con sal y standard> <salida.tar.gz>
set -euo pipefail

bins=$(cd "$1" && pwd)
out=$(realpath -m "$2")
repo=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT

top="$tmp/$(basename "$out" .tar.gz)"
mkdir -p "$top/bin"
install -m 755 "$bins/sal" "$bins/standard" "$top/bin/"
cp "$repo/LICENSE.txt" "$repo/NOTICE" "$top/"
# Solo lo que está en git: sin cachés ni salidas de compilación.
git -C "$repo" ls-files -z runtime std standard | tar -C "$repo" --null -T - -cf - | tar -C "$top" -xf -
tar -C "$tmp" --owner=0 --group=0 --numeric-owner -czf "$out" "$(basename "$top")"
