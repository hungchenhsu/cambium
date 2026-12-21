"""Catch incomplete native self-host bundles before they leave the build."""

import os
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import unittest
import zipfile
from pathlib import Path
from unittest import mock

from scripts import package_self_host as packaging

# Targets whose bundles are checked without the Linux library check.
NATIVE = "aarch64-apple-darwin"


class BundleTests(unittest.TestCase):
    def test_rejects_a_missing_notice_or_wrong_binary(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "bin").mkdir()
            workspace = tomllib.loads((packaging.ROOT / "Cargo.toml").read_text())
            backend = tomllib.loads(
                (packaging.ROOT / "vendor/enroute/manifest.toml").read_text()
            )
            for name in packaging.BINARIES:
                executable = root / "bin" / name
                version = (backend["version"] if name == "enroute"
                           else workspace["workspace"]["package"]["version"])
                executable.write_text(f"#!/bin/sh\necho '{name} {version}'\n")
                executable.chmod(0o755)
            for name in packaging.FILES:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(packaging.ROOT / name, path)
            packaging.verify_bundle(Path(os.path.relpath(root)), NATIVE)
            notice = root / "vendor/enroute/NOTICE"
            notice.write_bytes(b"unexpected notice")
            with self.assertRaisesRegex(ValueError, "NOTICE"):
                packaging.verify_bundle(root, NATIVE)
            notice.unlink()
            with self.assertRaises(FileNotFoundError):
                packaging.verify_bundle(root, NATIVE)
            shutil.copyfile(packaging.ROOT / "vendor/enroute/NOTICE", notice)
            (root / "bin/enroute").write_text("#!/bin/sh\necho wrong\n")
            with self.assertRaisesRegex(ValueError, "version for enroute"):
                packaging.verify_bundle(root, NATIVE)
            (root / "bin/enroute").chmod(0o644)
            with self.assertRaises(PermissionError):
                packaging.verify_bundle(root, NATIVE)

    def test_modified_input_cannot_reuse_a_clean_revision(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            checkout = Path(directory)
            subprocess.run(["git", "init", "-q"], cwd=checkout, check=True)
            config = checkout / "examples/enroute-local.toml"
            config.parent.mkdir()
            config.write_text("original")
            subprocess.run(["git", "add", "examples/enroute-local.toml"],
                           cwd=checkout, check=True)
            subprocess.run(
                ["git", "-c", "user.name=Fixture", "-c",
                 "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false",
                 "commit", "-qm", "fixture"], cwd=checkout, check=True,
            )
            self.assertEqual(len(packaging.source_revision(checkout)), 40)
            config.write_text("modified")
            with self.assertRaisesRegex(ValueError, "modified packaging inputs"):
                packaging.source_revision(checkout)

    def test_rejects_symlinked_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            notice = root / "LICENSE-LINK"
            (root / "LICENSE-APACHE").write_text("apache")
            notice.symlink_to("LICENSE-APACHE")
            with self.assertRaisesRegex(ValueError, "not a regular file"):
                packaging.require_regular_files([notice])
            with self.assertRaisesRegex(ValueError, "not a regular file"):
                packaging.require_regular_files([root / "missing"])
            packaging.require_regular_files([root / "LICENSE-APACHE"])
            (root / "real").mkdir()
            (root / "real/NOTICE").write_text("notice")
            (root / "linked").symlink_to("real")
            with self.assertRaisesRegex(ValueError, "not a regular file"):
                packaging.require_regular_files([root / "linked/NOTICE"], root)
            # Outside a checkout only the file itself must not be a link,
            # so a symlinked build directory still works.
            packaging.require_regular_files([root / "linked/NOTICE"])

    def test_members_carry_no_owner_or_time(self) -> None:
        member = tarfile.TarInfo("ellinden/bin/ellinden")
        member.uid, member.gid, member.uname, member.gname = 501, 20, "builder", "staff"
        member.mtime = 1_700_000_000
        member.mode = 0o775
        member = packaging.normalized(member)
        self.assertEqual((member.uid, member.gid, member.uname, member.gname, member.mtime),
                         (0, 0, "", "", 0))
        self.assertEqual(member.mode, 0o755)
        notice = tarfile.TarInfo("ellinden/NOTICE")
        notice.mode = 0o664
        self.assertEqual(packaging.normalized(notice).mode, 0o644)


class PlatformTests(unittest.TestCase):
    def test_windows_ships_the_client_only(self) -> None:
        binaries, files = packaging.contents("x86_64-pc-windows-msvc")
        self.assertEqual(binaries, ("ellinden-cli",))
        self.assertEqual(files, ("LICENSE-APACHE",))
        self.assertEqual(
            packaging.executable("ellinden-cli", "x86_64-pc-windows-msvc"),
            "ellinden-cli.exe")
        for target in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu",
                       NATIVE):
            self.assertEqual(packaging.contents(target),
                             (packaging.BINARIES, packaging.FILES))
            self.assertEqual(packaging.executable("enroute", target), "enroute")

    def test_build_images_come_from_the_dockerfile(self) -> None:
        # An image on another toolchain would make rustup download the pinned
        # one inside the container, and the image pin would mean nothing.
        images = packaging.build_images()
        channel = tomllib.loads(
            (packaging.ROOT / "rust-toolchain.toml").read_text()
        )["toolchain"]["channel"]
        self.assertTrue(images["ellinden"].startswith(f"rust:{channel}-bookworm@sha256:"))
        self.assertRegex(images["enroute"], r"^rust:[0-9.]+-bookworm@sha256:[0-9a-f]{64}$")

    def test_zip_members_carry_no_time_and_fixed_modes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "tool.exe").write_bytes(b"binary")
            (root / "LICENSE").write_bytes(b"license")
            archive = root / "bundle.zip"
            packaging.write_zip(archive, {
                "bundle/bin/tool.exe": root / "tool.exe",
                "bundle/LICENSE": root / "LICENSE",
            })
            with zipfile.ZipFile(archive) as bundle:
                infos = {info.filename: info for info in bundle.infolist()}
                self.assertEqual(bundle.read("bundle/LICENSE"), b"license")
            self.assertEqual(sorted(infos), ["bundle/LICENSE", "bundle/bin/tool.exe"])
            for info in infos.values():
                self.assertEqual(info.date_time, (1980, 1, 1, 0, 0, 0))
            self.assertEqual(infos["bundle/bin/tool.exe"].external_attr >> 16, 0o100755)
            self.assertEqual(infos["bundle/LICENSE"].external_attr >> 16, 0o100644)


DYNAMIC = """
 0x0000000000000001 (NEEDED)             Shared library: [libgcc_s.so.1]
 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]
"""
VERSIONS = """
  0x0010: Name: GLIBC_2.2.5  Flags: none  Version: 3
  0x0020: Name: GLIBC_2.34  Flags: none  Version: 4
  0x0030: Name: GLIBC_PRIVATE  Flags: none  Version: 5
"""


class LinuxBinaryTests(unittest.TestCase):
    @staticmethod
    def readelf(dynamic: str, versions: str):
        def run(command: list[str], text: bool, env: dict[str, str]) -> str:
            assert env["LC_ALL"] == "C"
            return dynamic if "--dynamic" in command else versions
        return mock.patch.object(packaging.subprocess, "check_output", run)

    def test_accepts_glibc_and_the_unwinder(self) -> None:
        with self.readelf(DYNAMIC, VERSIONS):
            packaging.check_linux_binary(Path("ellinden"))

    def test_rejects_another_shared_library(self) -> None:
        extra = DYNAMIC + " 0x1 (NEEDED)             Shared library: [libssl.so.3]\n"
        with self.readelf(extra, VERSIONS), \
                self.assertRaisesRegex(ValueError, "libssl.so.3"):
            packaging.check_linux_binary(Path("enroute"))

    def test_rejects_a_newer_glibc(self) -> None:
        newer = VERSIONS + "  0x0040: Name: GLIBC_2.39  Flags: none  Version: 6\n"
        with self.readelf(DYNAMIC, newer), \
                self.assertRaisesRegex(ValueError, "GLIBC_2.39"):
            packaging.check_linux_binary(Path("ellinden"))

    def test_rejects_output_it_cannot_read(self) -> None:
        # Translated or static output must fail, not pass with nothing found.
        with self.readelf("", VERSIONS), \
                self.assertRaisesRegex(ValueError, "not dynamically linked"):
            packaging.check_linux_binary(Path("ellinden"))
        with self.readelf(DYNAMIC, ""), \
                self.assertRaisesRegex(ValueError, "no glibc symbol version"):
            packaging.check_linux_binary(Path("ellinden"))

    def test_linux_bundles_are_checked(self) -> None:
        checked: list[str] = []
        with tempfile.TemporaryDirectory() as directory, \
                mock.patch.object(packaging, "check_linux_binary",
                                  lambda path: checked.append(path.name)), \
                mock.patch.object(packaging.subprocess, "check_output",
                                  self.version_of):
            root = Path(directory)
            (root / "bin").mkdir()
            for name in packaging.FILES:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(packaging.ROOT / name, path)
            packaging.verify_bundle(root, "x86_64-unknown-linux-gnu")
            self.assertEqual(checked, list(packaging.BINARIES))
            checked.clear()
            packaging.verify_bundle(root, NATIVE)
            self.assertEqual(checked, [])

    @staticmethod
    def version_of(command: list[Path], cwd: Path, text: bool) -> str:
        name = Path(command[0]).name
        workspace = tomllib.loads((packaging.ROOT / "Cargo.toml").read_text())
        backend = tomllib.loads(
            (packaging.ROOT / "vendor/enroute/manifest.toml").read_text())
        version = (backend["version"] if name == "enroute"
                   else workspace["workspace"]["package"]["version"])
        return f"{name} {version}\n"


class ContainerTests(unittest.TestCase):
    def test_containers_mount_the_checkout_at_its_own_path(self) -> None:
        command = packaging.in_container("image", packaging.ENROUTE, ["cargo"])
        self.assertEqual(command[:2], ["docker", "run"])
        self.assertIn(f"{packaging.ROOT}:{packaging.ROOT}", command)
        self.assertEqual(command[command.index("--workdir") + 1],
                         str(packaging.ENROUTE))
        self.assertEqual(command[-2:], ["image", "cargo"])

    def test_container_builds_need_linux(self) -> None:
        with mock.patch.object(packaging.platform, "system", lambda: "Darwin"), \
                self.assertRaisesRegex(ValueError, "Linux host"):
            packaging.package(Path("unused"), build_in_container=True)
