#!/usr/bin/env python3
"""Packaging metadata regression, independent of the native build runners."""
import importlib.util
import os
import pathlib
import tempfile
import unittest
from unittest.mock import patch
import tarfile
import zipfile

spec = importlib.util.spec_from_file_location(
    "native_package", pathlib.Path(__file__).with_name("package-native.py"))
pkg = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pkg)


class ArchiveTests(unittest.TestCase):
    def test_identical_bytes_across_mtimes_and_modes(self):
        for extension, suffix in ((".zip", ".exe"), (".tar.gz", "")):
            with self.subTest(extension=extension), tempfile.TemporaryDirectory() as tmp:
                root = pathlib.Path(tmp)
                stage = root / "sal-test"
                (stage / "bin").mkdir(parents=True)
                binary = stage / "bin" / ("sal" + suffix)
                binary.write_bytes(b"fixture")
                (stage / "readme").write_bytes(b"hello")
                first = root / ("first" + extension)
                second = root / ("second" + extension)
                epoch = 1700000000
                pkg.write_archive(first, stage, extension, epoch)
                for path in (stage, *stage.rglob("*")):
                    os.utime(path, (epoch + 100, epoch + 100))
                    if path.is_file():
                        path.chmod(0o600)
                pkg.write_archive(second, stage, extension, epoch)
                self.assertEqual(first.read_bytes(), second.read_bytes())
                if extension == ".zip":
                    with zipfile.ZipFile(first) as z:
                        self.assertEqual(z.read("sal-test/bin/sal.exe"), b"fixture")
                        self.assertEqual((z.getinfo("sal-test/bin/sal.exe").external_attr >> 16) & 0o777, 0o755)
                else:
                    with tarfile.open(first) as t:
                        self.assertEqual(t.getmember("sal-test/bin/sal").mode, 0o755)
                        self.assertTrue(all(m.mtime == epoch for m in t.getmembers()))

    def test_invalid_epoch(self):
        for value in ("-1", "x", "4294967296"):
            with patch.dict(os.environ, {"SOURCE_DATE_EPOCH": value}):
                with self.assertRaises(ValueError):
                    pkg.archive_epoch()


if __name__ == "__main__":
    unittest.main()
