"""Build and smoke-test a native self-host archive from an Ellinden checkout."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import zipfile

if sys.version_info < (3, 11, 4):
    sys.exit("Packaging needs Python 3.11.4 or later")

import tomllib  # noqa: E402  (after the version check)

sys.path.insert(0, str(Path(__file__).resolve().parent))
import third_party_notices  # noqa: E402


ROOT = Path(__file__).resolve().parents[1]
ENROUTE = ROOT / "target" / "enroute"
NOTICES = ROOT / "target" / "notices"
BINARIES = ("ellinden", "ellinden-cli", "enroute")
FILES = (
    "LICENSE-APACHE", "vendor/enroute/LICENSE",
    "vendor/enroute/NOTICE", "vendor/enroute/manifest.toml",
    "vendor/enroute/README.md", "vendor/enroute/durable-seal.patch",
    "examples/enroute-local.toml",
)
# Windows gets the client only (ADR-0030): the server's private-file checks
# are Unix-only, and Enroute has not been run on Windows.
WINDOWS_BINARIES = ("ellinden-cli",)
WINDOWS_FILES = ("LICENSE-APACHE",)
# A Linux binary may need glibc's own libraries and the unwinder that Rust's
# standard library links on `*-linux-gnu`, nothing else (ADR-0030).
LINUX_LIBRARIES = frozenset({
    "libc.so.6", "libm.so.6", "libpthread.so.0", "libdl.so.2", "librt.so.1",
    "libresolv.so.2", "libutil.so.1", "libgcc_s.so.1",
    "ld-linux-x86-64.so.2", "ld-linux-aarch64.so.1",
})
NEWEST_GLIBC = (2, 36)
# DLLs that come with the Visual C++ Redistributable, not with Windows: a
# client linked to them does not start on a machine without it.
VC_RUNTIME = re.compile(
    r"(vcruntime|msvcp|msvcr|concrt|vccorlib)[0-9]", re.IGNORECASE)
# The images the container images build in (Dockerfile), one per toolchain.
ELLINDEN_BUILD_IMAGE = "ellinden-build"
ENROUTE_BUILD_IMAGE = "enroute-build"


def is_windows(target: str) -> bool:
    return target.endswith("-windows-msvc")


def contents(target: str) -> tuple[tuple[str, ...], tuple[str, ...]]:
    if is_windows(target):
        return WINDOWS_BINARIES, WINDOWS_FILES
    return BINARIES, FILES


def notices(target: str) -> tuple[str, ...]:
    """Name the generated files, one pair for each Cargo workspace."""
    names = ("ellinden",) if is_windows(target) else ("ellinden", "enroute")
    return tuple(f"{name}{suffix}" for name in names
                 for suffix in (".txt", "-rust.html"))


def about(target: str, revision: str) -> str:
    """State the license and source of every binary in the archive."""
    workspace = tomllib.loads(
        (ROOT / "Cargo.toml").read_text())["workspace"]["package"]
    suffix = ".exe" if is_windows(target) else ""
    text = f"""Ellinden {workspace["version"]} for {target}

{"" if suffix else "bin/ellinden and "}bin/ellinden-cli{suffix} {"is" if suffix else "are"} licensed under the Apache License,
Version 2.0 (LICENSE-APACHE), and built from
{workspace["repository"]} at commit
{revision}.
"""
    if not suffix:
        pin = tomllib.loads((ROOT / "vendor/enroute/manifest.toml").read_text())
        text += f"""
bin/enroute is Enroute as modified by the Ellinden project, version
{pin["version"]}, licensed under the Apache License, Version 2.0
(vendor/enroute/LICENSE and vendor/enroute/NOTICE). It is not an upstream
release. vendor/enroute/durable-seal.patch is the whole change to upstream
commit {pin["upstream_commit"]};
vendor/enroute/README.md describes it. bin/ellinden also contains files copied
from this modified Enroute, which the same NOTICE covers.
"""
    else:
        text += """
It also contains the C runtime of Microsoft's Visual Studio build tools, which
is under Microsoft's license terms.
"""
    return text + """
The binaries also contain third-party crates and the Rust standard library.
Their licenses and notices are in licenses/.
"""


def executable(name: str, target: str) -> str:
    return f"{name}.exe" if is_windows(target) else name


def build_images() -> dict[str, str]:
    """Read the pinned build images from the Dockerfile's stage names."""
    images = dict(
        (stage, image) for image, stage in re.findall(
            r"^FROM (\S+) AS (\S+)$", (ROOT / "Dockerfile").read_text(),
            re.MULTILINE,
        )
    )
    return {
        "ellinden": images[ELLINDEN_BUILD_IMAGE],
        "enroute": images[ENROUTE_BUILD_IMAGE],
    }


def in_container(image: str, directory: Path, command: list[str]) -> list[str]:
    """Run a command in `image`, with the checkout at its own path."""
    return [
        "docker", "run", "--rm", "--volume", f"{ROOT}:{ROOT}",
        "--workdir", str(directory), image, *command,
    ]


def host_target(image: str | None) -> str:
    command = ["rustc", "--print", "host-tuple"]
    if image:
        command = in_container(image, ROOT, command)
    return subprocess.check_output(command, cwd=ROOT, text=True).strip()


def static_crt(target: str) -> list[str]:
    """Link the C runtime into Windows binaries, see check_windows_binary."""
    if not is_windows(target):
        return []
    return ["--config",
            f'target.{target}.rustflags=["-C", "target-feature=+crt-static"]']


def build(target: str, images: dict[str, str] | None) -> None:
    binaries, _ = contents(target)
    packages = [] if is_windows(target) else ["--package", "ellinden-server"]
    packages += ["--package", "ellinden-cli"]
    shutil.rmtree(NOTICES, ignore_errors=True)

    def write_notices(name: str, *selected: str) -> list[str]:
        # In the build's own container, whose crate sources are the ones built.
        return ["python3" if images else sys.executable,
                str(ROOT / "scripts/third_party_notices.py"), "--name", name,
                "--target", target, *selected, "--output", str(NOTICES)]

    steps: list[tuple[str, Path, list[str], list[str]]] = [(
        "ellinden", ROOT,
        ["cargo", "build", "--locked", "--release", *packages, "--bins", "--target", target, "--target-dir", str(ROOT / "target"),
         *static_crt(target)],
        write_notices("ellinden", *packages),
    )]
    if "enroute" in binaries:
        subprocess.run(
            [sys.executable, "scripts/prepare_enroute.py",
             *(["--verify"] if ENROUTE.exists() else [])],
            cwd=ROOT, check=True,
        )
        # Enroute's own working directory selects its pinned Rust toolchain.
        steps.append((
            "enroute", ENROUTE,
            ["cargo", "build", "--locked", "--release", "--bin", "enroute",
             "--target", target, "--target-dir", str(ENROUTE / "target")],
            write_notices("enroute", "--package", "enroute"),
        ))
    try:
        for toolchain, directory, *commands in steps:
            if images:
                # The pinned rust images have python3 only as a dependency.
                script = " && ".join(
                    ["command -v python3", *map(shlex.join, commands)])
                commands = [in_container(
                    images[toolchain], directory, ["sh", "-c", script])]
            for command in commands:
                subprocess.run(command, cwd=directory, check=True)
    finally:
        if images:
            # The containers ran as root under rootful Docker; hand the build
            # output back, even after a failed build.
            subprocess.run(in_container(
                images["ellinden"], ROOT,
                ["chown", "-R", f"{os.getuid()}:{os.getgid()}",
                 str(ROOT / "target")],
            ), cwd=ROOT, check=True)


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


def readelf(option: str, path: Path) -> str:
    # Untranslated output, so that the patterns below match.
    return subprocess.check_output(
        ["readelf", option, "--wide", str(path)], text=True,
        env={**os.environ, "LC_ALL": "C"},
    )


def check_linux_binary(path: Path) -> None:
    """Refuse a Linux binary that would not run on glibc 2.36 (ADR-0030)."""
    needed = set(re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]",
                            readelf("--dynamic", path)))
    if "libc.so.6" not in needed:
        raise ValueError(f"{path.name} is not dynamically linked to glibc")
    if extra := sorted(needed - LINUX_LIBRARIES):
        raise ValueError(f"{path.name} needs shared libraries: {extra}")
    versions = set(re.findall(r"Name: GLIBC_([0-9.]+)",
                              readelf("--version-info", path)))
    if not versions:
        raise ValueError(f"{path.name} names no glibc symbol version")
    for version in versions:
        if tuple(int(part) for part in version.split(".")) > NEWEST_GLIBC:
            raise ValueError(f"{path.name} needs GLIBC_{version}; "
                             "build with --build-in-container")


def windows_imports(path: Path) -> set[str]:
    """Return the DLLs a PE image imports, delay-loaded ones included."""
    data = path.read_bytes()
    header = struct.unpack_from("<I", data, 0x3C)[0]
    if data[:2] != b"MZ" or data[header:header + 4] != b"PE\0\0":
        raise ValueError(f"{path.name} is not a PE image")
    coff = header + 4
    sections = struct.unpack_from("<H", data, coff + 2)[0]
    optional_size = struct.unpack_from("<H", data, coff + 16)[0]
    optional = coff + 20
    magic = struct.unpack_from("<H", data, optional)[0]
    if magic not in (0x10B, 0x20B):
        raise ValueError(f"{path.name} has an unknown optional header")
    directories = optional + (96 if magic == 0x10B else 112)
    spans = []
    for index in range(sections):
        size, address, raw_size, raw = struct.unpack_from(
            "<IIII", data, optional + optional_size + 40 * index + 8)
        spans.append((address, max(size, raw_size), raw))

    def offset(rva: int) -> int:
        for address, size, raw in spans:
            if address <= rva < address + size:
                return rva - address + raw
        raise ValueError(f"{path.name}: address {rva:#x} is in no section")

    names = set()
    count = struct.unpack_from("<I", data, directories - 4)[0]
    # Directory 1 holds 20-byte import descriptors with the name at byte 12;
    # directory 13 holds 32-byte delay-load descriptors with it at byte 4.
    for index, width, field in ((1, 20, 12), (13, 32, 4)):
        if index >= count:
            continue
        rva = struct.unpack_from("<I", data, directories + 8 * index)[0]
        if not rva:
            continue
        entry = offset(rva)
        while any(data[entry:entry + width]):
            start = offset(struct.unpack_from("<I", data, entry + field)[0])
            names.add(data[start:data.index(b"\0", start)].decode("ascii"))
            entry += width
    return names


def check_windows_binary(path: Path) -> None:
    """Refuse a Windows binary that needs the Visual C++ Redistributable."""
    imports = windows_imports(path)
    if "kernel32.dll" not in {name.lower() for name in imports}:
        raise ValueError(f"{path.name} imports no kernel32.dll")
    if runtime := sorted(name for name in imports if VC_RUNTIME.match(name)):
        raise ValueError(f"{path.name} needs the Visual C++ runtime: {runtime}; "
                         "check that no RUSTFLAGS variable or Cargo "
                         "configuration replaces the packaging flags")


def verify_bundle(directory: Path, target: str, revision: str) -> None:
    directory = directory.resolve()
    binaries, files = contents(target)
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())
    enroute = tomllib.loads((ROOT / "vendor/enroute/manifest.toml").read_text())
    for name in binaries:
        version = (enroute["version"] if name == "enroute"
                   else workspace["workspace"]["package"]["version"])
        binary = directory / "bin" / executable(name, target)
        actual = subprocess.check_output(
            [binary, "--version"], cwd=directory, text=True,
        ).strip()
        if actual != f"{name} {version}":
            raise ValueError(f"Unexpected binary version for {name}: {actual}")
        if "-linux-" in target:
            check_linux_binary(binary)
        elif is_windows(target):
            check_windows_binary(binary)
    for name in files:
        if (directory / name).read_bytes() != (ROOT / name).read_bytes():
            raise ValueError(f"Archive member differs from checkout: {name}")
    if (directory / "ABOUT.txt").read_text() != about(target, revision):
        raise ValueError("ABOUT.txt does not describe this build")
    for name in notices(target):
        content = (directory / "licenses" / name).read_bytes()
        if name.endswith(".txt"):
            expected = third_party_notices.title(
                name.removesuffix(".txt"), target).encode() + b"\n"
        else:
            expected = b"<!DOCTYPE html>"
        if not content.startswith(expected):
            raise ValueError(f"Unexpected notices: licenses/{name}")


def source_revision(checkout: Path) -> str:
    inputs = [
        "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo", "crates",
        "Dockerfile", "vendor/enroute", "scripts/package_self_host.py",
        "scripts/prepare_enroute.py", "scripts/third_party_notices.py", *FILES,
    ]
    if subprocess.check_output(
        ["git", "status", "--porcelain", "--untracked-files=all", "--", *inputs],
        cwd=checkout,
    ):
        raise ValueError("Cannot label modified packaging inputs with a commit")
    return subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=checkout, text=True,
    ).strip()


def write_tar(archive: Path, members: dict[str, Path]) -> None:
    with archive.open("wb") as raw, \
            gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed, \
            tarfile.open(fileobj=compressed, mode="w") as bundle:
        for name, path in members.items():
            bundle.add(path, arcname=name, filter=normalized)


def write_zip(archive: Path, members: dict[str, Path]) -> None:
    """Write a zip whose members carry fixed times and modes."""
    with zipfile.ZipFile(archive, "w") as bundle:
        for name, path in members.items():
            info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3  # Unix, so that the mode bits are kept
            info.external_attr = (
                0o100755 if name.endswith(".exe") else 0o100644) << 16
            bundle.writestr(info, path.read_bytes())


def package(output: Path, build_in_container: bool = False) -> Path:
    if build_in_container and platform.system() != "Linux":
        raise ValueError("Container builds run only on a Linux host")
    images = build_images() if build_in_container else None
    target = host_target(images["ellinden"] if images else None)
    revision = source_revision(ROOT)
    build(target, images)
    binaries, files = contents(target)
    version = tomllib.loads(
        (ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    name = f"ellinden-{version}-{target}"
    suffix = ".zip" if is_windows(target) else ".tar.gz"
    output.mkdir(parents=True, exist_ok=True)
    destination = output / f"{name}{suffix}"
    # Build beside the destination so installing the verified archive is atomic.
    with tempfile.TemporaryDirectory(dir=output) as temporary:
        staging = Path(temporary)
        archive = staging / destination.name
        built = {
            binary: (ENROUTE if binary == "enroute" else ROOT)
            / "target" / target / "release" / executable(binary, target)
            for binary in binaries
        }
        require_regular_files(list(built.values()))
        require_regular_files([ROOT / path for path in files], ROOT)
        members = {
            f"{name}/bin/{path.name}": path for path in built.values()
        } | {f"{name}/{path}": ROOT / path for path in files} | {
            f"{name}/licenses/{path}": NOTICES / path
            for path in notices(target)
        } | {f"{name}/ABOUT.txt": staging / "ABOUT.txt"}
        (staging / "ABOUT.txt").write_text(
            about(target, revision), newline="\n")
        require_regular_files([NOTICES / path for path in notices(target)])
        if is_windows(target):
            write_zip(archive, members)
            # Only this process's explicit list of files went into the archive.
            with zipfile.ZipFile(archive) as bundle:
                bundle.extractall(staging)
        else:
            write_tar(archive, members)
            with tarfile.open(archive, "r:gz") as bundle:
                bundle.extractall(staging, filter="data")
        verify_bundle(staging / name, target, revision)
        with archive.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if source_revision(ROOT) != revision:
            raise ValueError("The checkout revision changed during packaging")
        os.replace(archive, destination)
    print(f"{digest}  {destination.name}  (revision {revision})")
    return destination


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_directory", type=Path)
    parser.add_argument(
        "--build-in-container", action="store_true",
        help="On Linux, build in the Debian images the Dockerfile pins",
    )
    args = parser.parse_args()
    package(args.output_directory, args.build_in_container)


if __name__ == "__main__":
    main()
