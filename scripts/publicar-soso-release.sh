#!/usr/bin/env bash
# Attach the already verified Soso package to an existing GitHub release.
# Never replace a release asset; identical existing assets are accepted.
set -euo pipefail
version=${1:?version}
source_dir=${2:?verified package directory}
repo=${GITHUB_REPOSITORY:?repository}
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
grep -Fxq "version=$version" "$source_dir/paquete.txt"
grep -Fxq 'nombre=sal' "$source_dir/paquete.txt"
test -s "$source_dir/paquete.pack"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
tag="v$version"
for ext in pack txt; do
    name="sal-$version-soso-x86_64.$ext"
    cp "$source_dir/paquete.$ext" "$stage/$name"
done
assets=$(gh release view "$tag" --repo "$repo" --json assets)
# Check every existing asset before uploading any missing one.
missing=()
mkdir "$stage/existing"
for ext in pack txt; do
    name="sal-$version-soso-x86_64.$ext"
    if jq -e --arg name "$name" '.assets | any(.name == $name)' <<<"$assets" >/dev/null; then
        gh release download "$tag" --repo "$repo" --pattern "$name" --dir "$stage/existing"
        cmp "$stage/$name" "$stage/existing/$name"
    else
        missing+=("$stage/$name")
    fi
done
if (( ${#missing[@]} )); then
    gh release upload "$tag" --repo "$repo" "${missing[@]}"
fi
# Verify what GitHub actually serves, including uploads from this invocation.
mkdir "$stage/published"
for ext in pack txt; do
    name="sal-$version-soso-x86_64.$ext"
    gh release download "$tag" --repo "$repo" --pattern "$name" --dir "$stage/published"
    cmp "$stage/$name" "$stage/published/$name"
done
