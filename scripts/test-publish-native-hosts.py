#!/usr/bin/env python3
"""Offline tests of the release verifier. No GitHub writes or network."""
import importlib.util
import pathlib
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = pathlib.Path(__file__).with_name("publish-native-hosts.py")
SPEC = importlib.util.spec_from_file_location("publish_native_hosts", SCRIPT)
publisher = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(publisher)

VERSION = "1.2.3"
SHA = "a" * 40


class NativeArtifactTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name)
        for platform, extension in publisher.PLATFORMS.items():
            folder = self.root / ("native-package-" + platform)
            folder.mkdir()
            archive = folder / f"sal-{VERSION}-{platform}{extension}"
            archive.write_bytes(platform.encode("ascii"))
            archive.with_name(archive.name + ".sha256").write_text(
                f"{publisher.digest(archive)}  {archive.name}\n", encoding="ascii"
            )
            (folder / "source-sha.txt").write_text(SHA + "\n", encoding="ascii")

    def test_complete_matrix(self):
        result = publisher.verify_artifacts(self.root, VERSION, SHA)
        self.assertEqual(len(result), 8)
        self.assertEqual(sum(name.endswith(".sha256") for name in result), 4)

    def test_wrong_commit(self):
        (self.root / "native-package-windows-arm64" / "source-sha.txt").write_text(
            "b" * 40, encoding="ascii"
        )
        with self.assertRaisesRegex(ValueError, "wrong source commit"):
            publisher.verify_artifacts(self.root, VERSION, SHA)

    def test_tampered_archive(self):
        archive = self.root / "native-package-macos-arm64" / f"sal-{VERSION}-macos-arm64.tar.gz"
        archive.write_bytes(b"modified")
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            publisher.verify_artifacts(self.root, VERSION, SHA)

    def test_missing_platform(self):
        (self.root / "native-package-macos-arm64").rename(self.root / "unexpected")
        with self.assertRaisesRegex(ValueError, "artifact matrix"):
            publisher.verify_artifacts(self.root, VERSION, SHA)

    def test_extra_file(self):
        (self.root / "native-package-windows-arm64" / "extra").write_text("extra")
        with self.assertRaisesRegex(ValueError, "unexpected artifact contents"):
            publisher.verify_artifacts(self.root, VERSION, SHA)

    def test_reject_before_network(self):
        (self.root / "native-package-windows-arm64" / "source-sha.txt").write_text("wrong")
        with patch.object(publisher, "gh") as gh, patch.object(publisher.subprocess, "run") as run:
            with self.assertRaises(ValueError):
                publisher.publish(self.root, VERSION, SHA, "owner/repo")
            gh.assert_not_called()
            run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
