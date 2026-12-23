"""Check that no crate leaves the build without its license text."""

import tempfile
import unittest
from pathlib import Path
from unittest import mock

from scripts import third_party_notices as notices

LICENSE = "Permission is hereby granted. " * 30
APACHE = "MIT OR Apache-2.0"


class NoticesTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def crate(self, name: str, files: dict[str, str],
              license: str = "MIT") -> dict:
        root = self.root / name
        for file, text in files.items():
            (root / file).parent.mkdir(parents=True, exist_ok=True)
            (root / file).write_text(text)
        return {"name": name, "version": "1.0.0", "license": license,
                "manifest_path": str(root / "Cargo.toml")}

    def render(self, *crates: dict) -> str:
        return notices.render("app", "target", list(crates)).decode()

    def test_copies_every_license_and_notice_once(self) -> None:
        output = self.render(
            self.crate("one", {"LICENSE-MIT": LICENSE, "NOTICE.txt": "Notice of one",
                               "vendored/COPYING": "Bundled code"}),
            self.crate("two", {"license.md": LICENSE,
                               "src/license.rs": "source code"}),
            self.crate("three", {"LICENSES/MIT.txt": LICENSE + "3"}))
        self.assertTrue(output.startswith("Third-party crates in app for target\n"))
        self.assertEqual(output.count(LICENSE.strip() + "\n"), 1)
        self.assertIn("one 1.0.0: LICENSE-MIT\ntwo 1.0.0: license.md\n", output)
        for text in ("Notice of one", "Bundled code", "three 1.0.0: LICENSES/MIT.txt"):
            self.assertIn(text, output)
        self.assertNotIn("source code", output)

    def test_refuses_a_crate_without_its_own_license(self) -> None:
        for files in ({"README.md": LICENSE}, {"LICENSE": "MIT"},
                      {"NOTICE": LICENSE}, {"COPYRIGHT": LICENSE}, {"vendored/LICENSE": LICENSE}):
            with self.subTest(files=files), \
                    self.assertRaisesRegex(ValueError, "ships no license text"):
                self.render(self.crate("bare", files))

    def test_uses_the_reviewed_source_of_a_missing_text(self) -> None:
        reviewed = {"standard": "Apache-2.0", "sibling": "crate:parent",
                    "readme": "file:README.md"}
        parent = self.crate("parent", {"LICENSE": LICENSE})
        with mock.patch.object(notices, "REVIEWED", reviewed):
            output = self.render(
                self.crate("standard", {"README.md": ""}, APACHE),
                self.crate("sibling", {"README.md": ""}), parent,
                self.crate("readme", {"README.md": "License in the readme"}))
            self.assertIn("standard 1.0.0: Apache-2.0 (standard text)", output)
            self.assertIn("sibling 1.0.0: LICENSE of parent", output)
            self.assertIn("License in the readme", output)
            with self.assertRaisesRegex(ValueError, "no longer offers"):
                self.render(self.crate("standard", {"README.md": ""},
                                       "Apache-2.0 WITH LLVM-exception"))
            with self.assertRaisesRegex(ValueError, "no LICENSE to use"):
                self.render(self.crate("sibling", {"README.md": ""}))

    def test_reads_the_build_graph(self) -> None:
        crates = notices.shipped_crates(
            ["ellinden-cli"], "x86_64-pc-windows-msvc")
        names = {crate["name"] for crate in crates}
        self.assertIn("clap", names)
        self.assertIn("windows-sys", names)
        self.assertNotIn("ellinden-cli", names)
        self.assertNotIn("sqlx", names)
        # A build dependency and a procedural macro.
        self.assertIn("cc", names)
        self.assertIn("clap_derive", names)
        self.assertNotIn("tempfile", names)  # a dev-dependency


if __name__ == "__main__":
    unittest.main()
