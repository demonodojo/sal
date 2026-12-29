#!/usr/bin/env python3
"""Verify four native artifacts and add them to an existing GitHub release.

Never overwrite an asset. All existing assets that collide must have matching
SHA-256 before uploading any missing ones. GitHub uploads are not atomic;
a rerun can complete a partial upload if existing bytes match.
"""
import argparse
import hashlib
import json
import os
import pathlib
import re
import subprocess
import tempfile

PLATFORMS = {
    "macos-x86_64": ".tar.gz",
    "macos-arm64": ".tar.gz",
    "windows-x86_64": ".zip",
    "windows-arm64": ".zip",
}


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def verify_artifacts(root, version, sha):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("invalid version")
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError("invalid source SHA")
    expected_dirs = {"native-package-" + platform for platform in PLATFORMS}
    if {p.name for p in root.iterdir()} != expected_dirs:
        raise ValueError("unexpected or incomplete native artifact matrix")
    verified = {}
    for platform, extension in PLATFORMS.items():
        folder = root / ("native-package-" + platform)
        if not folder.is_dir() or folder.is_symlink():
            raise ValueError(f"{folder}: expected artifact directory")
        name = f"sal-{version}-{platform}{extension}"
        archive = folder / name
        checksum = folder / (name + ".sha256")
        source = folder / "source-sha.txt"
        if {p.name for p in folder.iterdir()} != {archive.name, checksum.name, source.name}:
            raise ValueError(f"{folder}: unexpected artifact contents")
        if any(not p.is_file() or p.is_symlink() for p in (archive, checksum, source)):
            raise ValueError(f"{folder}: expected regular files")
        if source.read_text(encoding="ascii").strip() != sha:
            raise ValueError(f"{folder}: wrong source commit")
        if checksum.read_text(encoding="ascii").split() != [digest(archive), archive.name]:
            raise ValueError(f"{archive}: checksum mismatch")
        verified[archive.name] = archive
        verified[checksum.name] = checksum
    return verified


def gh(*args):
    return subprocess.check_output(["gh", *args], text=True)


def verify_tag(repo, tag, sha):
    # The GitHub commits endpoint resolves annotated tags to their commit.
    actual = gh("api", f"repos/{repo}/commits/{tag}", "--jq", ".sha").strip()
    if actual != sha:
        raise ValueError(f"tag {tag} changed: expected {sha}, got {actual}")


def publish(root, version, sha, repo):
    verified = verify_artifacts(root, version, sha)
    tag = "v" + version
    verify_tag(repo, tag, sha)
    info = json.loads(gh("release", "view", tag, "--repo", repo,
                         "--json", "isDraft,assets"))
    if info["isDraft"]:
        raise ValueError("refusing to update draft release")
    existing = {asset["name"] for asset in info["assets"]}
    missing = []
    with tempfile.TemporaryDirectory(prefix="sal-existing-assets-") as tmp:
        for name, path in verified.items():
            if name in existing:
                # Download and compare even if older releases have no digest metadata.
                gh("release", "download", tag, "--repo", repo,
                   "--pattern", name, "--dir", tmp)
                if digest(pathlib.Path(tmp) / name) != digest(path):
                    raise ValueError(f"existing asset differs: {name}; refusing overwrite")
            else:
                missing.append(path)
    verify_tag(repo, tag, sha)
    if missing:
        subprocess.run(["gh", "release", "upload", tag, "--repo", repo,
                        *map(str, missing)], check=True)
    verify_tag(repo, tag, sha)
    print(f"Native packages: {len(missing)} new assets, {len(verified)-len(missing)} preserved")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifacts", type=pathlib.Path)
    parser.add_argument("version")
    parser.add_argument("sha")
    args = parser.parse_args()
    publish(args.artifacts, args.version, args.sha, os.environ["GITHUB_REPOSITORY"])


if __name__ == "__main__":
    main()
