#!/usr/bin/env bash
# Publish only the already tested standalone Standard ELF; never clobber.
set -euo pipefail
version=${1:?version}
binary=${2:?verified Standard binary}
repo=${GITHUB_REPOSITORY:?repository}
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
test -s "$binary"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
name="standard-$version-soso-x86_64"
tag="v$version"
cp "$binary" "$stage/$name"
assets=$(gh release view "$tag" --repo "$repo" --json assets)
if ! jq -e --arg name "$name" '.assets | any(.name == $name)' <<<"$assets" >/dev/null; then
    gh release upload "$tag" --repo "$repo" "$stage/$name"
fi
mkdir "$stage/published"
gh release download "$tag" --repo "$repo" --pattern "$name" --dir "$stage/published"
cmp "$stage/$name" "$stage/published/$name"
