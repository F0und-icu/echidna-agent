#!/usr/bin/env python3
"""Build and verify the three native, binary-only release archives."""

import argparse
import hashlib
import os
from pathlib import Path
import platform
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parent.parent
TARGETS = {
    "aarch64-apple-darwin": ("Darwin", "arm64"),
    "x86_64-unknown-linux-gnu": ("Linux", "x86_64"),
    "x86_64-pc-windows-msvc": ("Windows", "AMD64"),
}


def version():
    identity = subprocess.check_output(
        ["cargo", "pkgid", "--locked", "--manifest-path", str(ROOT / "Cargo.toml")], text=True
    ).strip()
    return identity.rsplit("#", 1)[1].rsplit("@", 1)[-1]


def verify(directory, target, release_version, require_native=False):
    package = f"echidna-{release_version}-{target}"
    archive = directory / f"{package}.tar.gz"
    binary = "echidna.exe" if target.endswith("windows-msvc") else "echidna"
    with archive.open("rb") as file:
        digest = hashlib.file_digest(file, "sha256").hexdigest()
    expected = f"{digest}  {archive.name}\n"
    if (directory / "SHA256SUMS").read_text(encoding="ascii") != expected:
        raise ValueError("SHA256SUMS does not match the archive")
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        if (len(members) != 2 or members[0].name != package or not members[0].isdir()
                or members[1].name != f"{package}/{binary}" or not members[1].isreg()
                or members[1].mode & 0o111 != 0o111):
            raise ValueError("archive must contain only a directory and executable regular binary")
        data = tar.extractfile(members[1]).read()
    if target == "aarch64-apple-darwin":
        valid = data[:8] == bytes.fromhex("cffaedfe0c000001")
    elif target == "x86_64-unknown-linux-gnu":
        valid = data[:6] == b"\x7fELF\x02\x01" and data[18:20] == b"\x3e\x00"
    else:
        pe = int.from_bytes(data[60:64], "little")
        valid = data[:2] == b"MZ" and data[pe:pe + 6] == b"PE\0\0\x64\x86"
    if not valid:
        raise ValueError(f"archive binary does not match {target}")
    native = (platform.system(), platform.machine()) == TARGETS[target]
    if require_native and not native:
        raise ValueError(f"native runner required for {target} smoke checks")
    if native:
        with tempfile.TemporaryDirectory(prefix="echidna-smoke-") as temporary:
            executable = Path(temporary) / binary
            executable.write_bytes(data)
            executable.chmod(0o755)
            reported = subprocess.check_output([str(executable), "-V"], text=True).strip()
            if reported != f"echidna {release_version}":
                raise ValueError("binary version does not match Cargo metadata")
            subprocess.run([str(executable), "--help"], check=True, stdout=subprocess.DEVNULL)
            subprocess.run([str(executable), "init"], cwd=temporary, check=True,
                           stdout=subprocess.DEVNULL)
            if not (Path(temporary) / ".echidna").is_dir():
                raise ValueError("init did not create the project directory")
    print(f"verified {archive}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", choices=TARGETS)
    parser.add_argument("--print-version", action="store_true")
    parser.add_argument("--verify-only", action="store_true")
    parser.add_argument("output", nargs="?", default="dist")
    args = parser.parse_args()
    release_version = version()
    if args.print_version:
        print(release_version)
        return
    if not args.target:
        parser.error("--target is required")
    output = Path(args.output)
    if not output.is_absolute():
        output = ROOT / output
    if not args.verify_only:
        subprocess.run(["cargo", "build", "--locked", "--release", "--target", args.target],
                       cwd=ROOT, check=True)
        target_dir = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
        if not target_dir.is_absolute():
            target_dir = ROOT / target_dir
        binary = "echidna.exe" if args.target.endswith("windows-msvc") else "echidna"
        source = target_dir / args.target / "release" / binary
        package = f"echidna-{release_version}-{args.target}"
        output.mkdir(parents=True, exist_ok=True)
        archive = output / f"{package}.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            directory = tarfile.TarInfo(package)
            directory.type = tarfile.DIRTYPE
            directory.mode = 0o755
            tar.addfile(directory)
            entry = tarfile.TarInfo(f"{package}/{binary}")
            entry.size = source.stat().st_size
            entry.mode = 0o755
            with source.open("rb") as file:
                tar.addfile(entry, file)
        with archive.open("rb") as file:
            digest = hashlib.file_digest(file, "sha256").hexdigest()
        (output / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
    verify(output, args.target, release_version, require_native=not args.verify_only)


if __name__ == "__main__":
    main()
