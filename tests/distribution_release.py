#!/usr/bin/env python3
"""Offline archive verifier regressions using synthetic executable headers."""

import hashlib
import importlib.util
import io
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("packager", ROOT / "scripts/package-release.py")
packager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(packager)


class DistributionTest(unittest.TestCase):
    def test_targets_and_rejections(self):
        pe = bytearray(128)
        pe[:2] = b"MZ"
        pe[60:64] = (64).to_bytes(4, "little")
        pe[64:70] = b"PE\0\0\x64\x86"
        elf = bytearray(64)
        elf[:6] = b"\x7fELF\x02\x01"
        elf[18:20] = b"\x3e\x00"
        headers = {
            "aarch64-apple-darwin": bytes.fromhex("cffaedfe0c000001"),
            "x86_64-unknown-linux-gnu": bytes(elf),
            "x86_64-pc-windows-msvc": bytes(pe),
        }
        with tempfile.TemporaryDirectory() as temp, patch.object(packager.platform, "system", return_value="fixture"):
            directory = Path(temp)
            for target, header in headers.items():
                with self.subTest(target=target):
                    name = f"echidna-0.0.1-{target}"
                    binary = "echidna.exe" if target.endswith("windows-msvc") else "echidna"
                    archive = directory / f"{name}.tar.gz"

                    def fixture(data, extra=False, link=False):
                        with tarfile.open(archive, "w:gz") as tar:
                            folder = tarfile.TarInfo(name)
                            folder.type = tarfile.DIRTYPE
                            tar.addfile(folder)
                            entry = tarfile.TarInfo(f"{name}/{binary}")
                            entry.mode = 0o755
                            entry.size = len(data)
                            if link:
                                entry.type = tarfile.SYMTYPE
                                entry.linkname = "/tmp/other"
                                entry.size = 0
                            tar.addfile(entry, None if link else io.BytesIO(data))
                            if extra:
                                tar.addfile(tarfile.TarInfo(f"{name}/local.log"))
                        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                        (directory / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n")

                    fixture(header)
                    packager.verify(directory, target, "0.0.1")
                    with self.assertRaises(ValueError):
                        packager.verify(directory, target, "0.0.1", require_native=True)
                    for data, extra, link in [(b"wrong", False, False), (header, True, False),
                                              (header, False, True)]:
                        fixture(data, extra, link)
                        with self.assertRaises(ValueError):
                            packager.verify(directory, target, "0.0.1")
                    fixture(header)
                    (directory / "SHA256SUMS").write_text("0" * 64 + f"  {archive.name}\n")
                    with self.assertRaises(ValueError):
                        packager.verify(directory, target, "0.0.1")


if __name__ == "__main__":
    unittest.main()
