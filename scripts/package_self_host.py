"""Build and smoke-test a native self-host archive from a Cambium checkout."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

if sys.version_info < (3, 11, 4):
    sys.exit("Packaging needs Python 3.11.4 or later")

import tomllib  # noqa: E402  (after the version check)


ROOT = Path(__file__).resolve().parents[1]
ENROUTE = ROOT / "target" / "enroute"
BINARIES = ("cambium", "cambium-cli", "enroute")
FILES = (
    "LICENSE-APACHE", "LICENSE-AGPL", "vendor/enroute/LICENSE",
    "vendor/enroute/NOTICE", "vendor/enroute/manifest.toml",
    "examples/enroute-local.toml",
)


def build(host: str) -> None:
    subprocess.run(
        [sys.executable, "scripts/prepare_enroute.py",
         *(["--verify"] if ENROUTE.exists() else [])],
        cwd=ROOT, check=True,
    )
    subprocess.run(
        ["cargo", "build", "--locked", "--release",
         "-p", "cambium-server", "-p", "cambium-cli", "--bins",
         "--target", host, "--target-dir", str(ROOT / "target")],
        cwd=ROOT, check=True,
    )
    # Enroute's own working directory selects its pinned Rust toolchain.
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "--bin", "enroute",
         "--target", host, "--target-dir", str(ENROUTE / "target")],
        cwd=ENROUTE, check=True,
    )


def normalized(member: tarfile.TarInfo) -> tarfile.TarInfo:
    """Drop the builder's account and timestamps from an archive member."""
    member.uid = member.gid = 0
    member.uname = member.gname = ""
    member.mtime = 0
    member.mode = 0o755 if member.mode & 0o111 else 0o644
    return member


def require_regular_files(paths: list[Path], root: Path | None = None) -> None:
    # A symlinked notice would compare equal to its target on both sides.
    # Under `root`, a symlinked parent directory is refused as well.
    for path in paths:
        linked = (path.resolve() != root.resolve() / path.relative_to(root)
                  if root else path.is_symlink())
        if linked or not path.is_file():
            raise ValueError(f"Packaging input is not a regular file: {path}")


def verify_bundle(directory: Path) -> None:
    directory = directory.resolve()
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())
    enroute = tomllib.loads((ROOT / "vendor/enroute/manifest.toml").read_text())
    for name in BINARIES:
        version = (enroute["version"] if name == "enroute"
                   else workspace["workspace"]["package"]["version"])
        actual = subprocess.check_output(
            [directory / "bin" / name, "--version"], cwd=directory, text=True,
        ).strip()
        if actual != f"{name} {version}":
            raise ValueError(f"Unexpected binary version for {name}: {actual}")
    for name in FILES:
        if (directory / name).read_bytes() != (ROOT / name).read_bytes():
            raise ValueError(f"Archive member differs from checkout: {name}")


def source_revision(checkout: Path) -> str:
    inputs = [
        "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo", "crates",
        "vendor/enroute", "scripts/package_self_host.py",
        "scripts/prepare_enroute.py", *FILES,
    ]
    if subprocess.check_output(
        ["git", "status", "--porcelain", "--untracked-files=all", "--", *inputs],
        cwd=checkout,
    ):
        raise ValueError("Cannot label modified packaging inputs with a commit")
    return subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=checkout, text=True,
    ).strip()


def package(output: Path) -> Path:
    host = subprocess.check_output(
        ["rustc", "--print", "host-tuple"], cwd=ROOT, text=True,
    ).strip()
    revision = source_revision(ROOT)
    build(host)
    name = f"cambium-{revision[:12]}-{host}"
    output.mkdir(parents=True, exist_ok=True)
    destination = output / f"{name}.tar.gz"
    # Build beside the destination so installing the verified archive is atomic.
    with tempfile.TemporaryDirectory(dir=output) as temporary:
        staging = Path(temporary)
        archive = staging / destination.name
        binaries = {
            binary: (ENROUTE if binary == "enroute" else ROOT)
            / "target" / host / "release" / binary
            for binary in BINARIES
        }
        require_regular_files(list(binaries.values()))
        require_regular_files([ROOT / path for path in FILES], ROOT)
        with archive.open("wb") as raw, \
                gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed, \
                tarfile.open(fileobj=compressed, mode="w") as bundle:
            for binary, path in binaries.items():
                bundle.add(path, arcname=f"{name}/bin/{binary}", filter=normalized)
            for path in FILES:
                bundle.add(ROOT / path, arcname=f"{name}/{path}", filter=normalized)
        # Only this process's explicit list of files went into the archive.
        with tarfile.open(archive, "r:gz") as bundle:
            bundle.extractall(staging, filter="data")
        verify_bundle(staging / name)
        with archive.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if source_revision(ROOT) != revision:
            raise ValueError("The checkout revision changed during packaging")
        os.replace(archive, destination)
    print(f"{digest}  {destination.name}")
    return destination


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_directory", type=Path)
    args = parser.parse_args()
    package(args.output_directory)


if __name__ == "__main__":
    main()
