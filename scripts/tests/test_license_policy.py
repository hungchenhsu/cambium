"""Exercise the real Cargo graph and cargo-deny with isolated local crates."""

from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class LicensePolicyTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fresh()

    def fresh(self) -> None:
        """Start an empty fixture workspace."""
        self.temporary = tempfile.TemporaryDirectory(
            prefix="ellinden-licenses-"
        )
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        (self.root / "Cargo.toml").write_text(
            '[workspace]\nmembers = ["crates/*"]\n'
            'exclude = ["external"]\nresolver = "3"\n',
            encoding="utf-8",
        )

    def crate(
        self,
        name: str,
        license_name: str | None,
        dependencies: str = "",
        external: bool = False,
    ) -> None:
        directory = self.root / ("external" if external else "crates") / name
        directory.mkdir(parents=True)
        manifest = (
            f'[package]\nname = "{name}"\nversion = "0.1.0"\n'
            'edition = "2024"\npublish = false\n'
        )
        if license_name is not None:
            manifest += f'license = "{license_name}"\n'
        manifest += dependencies
        if external:
            manifest += "\n[workspace]\n"
        (directory / "Cargo.toml").write_text(manifest, encoding="utf-8")
        (directory / "src").mkdir()
        (directory / "src/lib.rs").write_text("", encoding="utf-8")

    def run_policy(self, success: bool, message: str = "") -> None:
        subprocess.run(
            [
                "cargo", "generate-lockfile", "--offline",
                "--manifest-path", str(self.root / "Cargo.toml"),
            ],
            cwd=ROOT,
            check=True,
            capture_output=True,
        )
        result = subprocess.run(
            [
                sys.executable, str(ROOT / "scripts/check_licenses.py"),
                "--manifest-path", str(self.root / "Cargo.toml"), "--offline",
            ],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode == 0, success, output)
        self.assertIn(message, output)

    def external(self, license_name: str) -> str:
        self.crate("dependency", license_name, external=True)
        return 'dependency = { path = "../../external/dependency" }\n'

    def test_apache_workspace_is_accepted(self) -> None:
        self.crate("protocol", "Apache-2.0")
        self.crate("server", "Apache-2.0",
                   '\n[dependencies]\nprotocol = { path = "../protocol" }\n')
        self.run_policy(True)

    def test_missing_license_is_rejected_even_when_unpublished(self) -> None:
        self.crate("protocol", None)
        self.run_policy(False, "declare license explicitly")

    def test_other_workspace_licenses_are_rejected(self) -> None:
        for name in ("MIT", "AGPL-3.0-only", "MIT OR Apache-2.0"):
            with self.subTest(license=name):
                self.fresh()
                self.crate("protocol", name)
                self.run_policy(False, "declare license explicitly")

    def test_unlisted_third_party_licenses_are_rejected(self) -> None:
        for name in ("GPL-2.0-only", "GPL-3.0-only", "LGPL-3.0-only",
                     "AGPL-3.0-only", "MPL-2.0", "0BSD"):
            with self.subTest(license=name):
                self.fresh()
                self.crate("server", "Apache-2.0",
                           "\n[dependencies]\n" + self.external(name))
                self.run_policy(False, "error[rejected]")

    def test_transitive_third_party_license_is_rejected(self) -> None:
        self.crate("leaf", "GPL-3.0-only", external=True)
        self.crate("dependency", "MIT",
                   '\n[dependencies]\nleaf = { path = "../leaf" }\n',
                   external=True)
        self.crate(
            "server", "Apache-2.0",
            '\n[dependencies]\n'
            'dependency = { path = "../../external/dependency" }\n',
        )
        self.run_policy(False, "error[rejected]")

    def test_optional_and_other_target_dependency_is_checked(self) -> None:
        self.crate(
            "client", "Apache-2.0",
            '\n[target.\'cfg(target_os = "windows")\'.dependencies]\n'
            'dependency = { path = "../../external/dependency", '
            'optional = true }\n',
        )
        self.crate("dependency", "GPL-3.0-only", external=True)
        self.run_policy(False, "error[rejected]")

    def test_build_and_dev_dependencies_are_checked(self) -> None:
        for kind in ("build", "dev"):
            with self.subTest(kind=kind):
                self.fresh()
                self.crate(
                    "client", "Apache-2.0",
                    f"\n[{kind}-dependencies]\n"
                    + self.external("GPL-3.0-only"),
                )
                self.run_policy(False, "error[rejected]")

    def test_dual_license_permissive_alternative_is_accepted(self) -> None:
        self.crate("client", "Apache-2.0",
                   "\n[dependencies]\n" + self.external("MIT OR GPL-3.0-only"))
        self.run_policy(True)


if __name__ == "__main__":
    unittest.main()
