"""Check the scripts that assemble and guard a release."""

import argparse
import contextlib
import hashlib
import io
import json
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from scripts import oci_index, release_check, release_compose

ROOT = Path(__file__).resolve().parents[2]
DIGEST = "sha256:" + "a" * 64
VERSION = "0.1.0-pre-alpha.2"


def put(layout: Path, data: bytes) -> dict:
    digest = hashlib.sha256(data).hexdigest()
    blobs = layout / "blobs/sha256"
    blobs.mkdir(parents=True, exist_ok=True)
    (blobs / digest).write_bytes(data)
    return {"digest": f"sha256:{digest}", "size": len(data)}


def image(directory: Path, architecture: str, damaged: bool = False) -> Path:
    """Write a one-image OCI layout such as buildx writes."""
    layout = directory / f"layout-{architecture}-{damaged}"
    layer = put(layout, f"layer {architecture}".encode())
    config = put(layout, json.dumps(
        {"architecture": architecture, "os": "linux"}).encode())
    manifest = put(layout, json.dumps({
        "mediaType": oci_index.MANIFEST,
        "config": {"mediaType": "config", **config},
        "layers": [{"mediaType": "layer", **layer}]}).encode())
    (layout / "index.json").write_text(json.dumps(
        {"manifests": [{"mediaType": oci_index.MANIFEST, **manifest}]}))
    if damaged:
        oci_index.blob_path(layout, layer["digest"]).write_bytes(b"damaged!!!!")
    archive = directory / f"{layout.name}.tar"
    with tarfile.open(archive, "w") as bundle:
        bundle.add(layout, arcname=".")
    return archive


class IndexTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.amd64 = image(self.root, "amd64")
        self.arm64 = image(self.root, "arm64")

    def test_index_holds_both_platforms_in_any_order(self) -> None:
        first = oci_index.assemble(
            self.root / "a", [self.amd64, self.arm64], VERSION, {"k": "v"})
        second = oci_index.assemble(
            self.root / "b", [self.arm64, self.amd64], VERSION, {"k": "v"})
        self.assertEqual(first, second)
        oci_index.check(self.root / "a", first)
        index = json.loads(oci_index.blob_path(self.root / "a", first).read_bytes())
        self.assertEqual(
            [entry["platform"]["architecture"] for entry in index["manifests"]],
            ["amd64", "arm64"])
        self.assertEqual(index["annotations"], {"k": "v"})

    def test_refuses_damaged_or_duplicate_images(self) -> None:
        with self.assertRaisesRegex(ValueError, "mismatch"):
            oci_index.assemble(self.root / "a", [
                self.amd64, image(self.root, "arm64", damaged=True)], VERSION, {})
        with self.assertRaisesRegex(ValueError, "same platform"):
            oci_index.assemble(
                self.root / "b", [self.amd64, self.amd64], VERSION, {})

    def test_check_finds_another_digest_or_a_changed_blob(self) -> None:
        digest = oci_index.assemble(
            self.root / "a", [self.amd64, self.arm64], VERSION, {})
        with self.assertRaisesRegex(ValueError, "does not hold"):
            oci_index.check(self.root / "a", DIGEST)
        layer = "sha256:" + hashlib.sha256(b"layer arm64").hexdigest()
        oci_index.blob_path(self.root / "a", layer).write_bytes(b"layer ARM64")
        with self.assertRaisesRegex(ValueError, "mismatch"):
            oci_index.check(self.root / "a", digest)


    def test_reads_a_file_from_the_topmost_layer(self) -> None:
        layout = self.root / "layered"
        layers = []
        for files in ({"etc/list": b"old", "only": b"below"}, {"./etc/list": b"new"}):
            data = io.BytesIO()
            with tarfile.open(fileobj=data, mode="w:gz") as layer:
                for name, content in files.items():
                    member = tarfile.TarInfo(name)
                    member.size = len(content)
                    layer.addfile(member, io.BytesIO(content))
            layers.append({"mediaType": "layer", **put(layout, data.getvalue())})
        config = put(layout, b'{"architecture": "amd64", "os": "linux"}')
        manifest = put(layout, json.dumps({"config": config, "layers": layers}).encode())
        (layout / "index.json").write_text(json.dumps(
            {"manifests": [{"mediaType": oci_index.MANIFEST, **manifest}]}))
        with tarfile.open(self.root / "layered.tar", "w") as bundle:
            bundle.add(layout, arcname=".")
        for name, content in (("etc/list", b"new"), ("only", b"below")):
            self.assertEqual(
                oci_index.read_file(self.root / "layered.tar", name), content)
        with self.assertRaisesRegex(ValueError, "No absent"):
            oci_index.read_file(self.root / "layered.tar", "absent")


class ComposeTests(unittest.TestCase):
    def test_runs_the_same_services_by_digest(self) -> None:
        source = (ROOT / "compose.yaml").read_text()
        output = release_compose.render(
            source, f"registry/ellinden@{DIGEST}", f"registry/enroute@{DIGEST}",
            VERSION)
        self.assertNotIn("build:", output)
        self.assertNotIn("-local", output)
        self.assertEqual(output.count(f"image: registry/ellinden@{DIGEST}"), 2)
        self.assertEqual(output.count(f"image: registry/enroute@{DIGEST}"), 1)
        dropped = {"build:", "context: .", "target: ellinden", "target: enroute"}
        kept = [line for line in source.splitlines()
                if line.strip() not in dropped and "image:" not in line]
        self.assertEqual(
            [line for line in output.splitlines()[2:] if "image:" not in line], kept)

    def test_refuses_a_tag_or_an_unknown_shape(self) -> None:
        source = (ROOT / "compose.yaml").read_text()
        with self.assertRaisesRegex(ValueError, "Not a digest"):
            release_compose.render(source, "registry/ellinden:tag",
                                   f"registry/enroute@{DIGEST}", VERSION)
        with self.assertRaisesRegex(ValueError, "changed shape"):
            release_compose.render(
                source.replace("ellinden-local:", "other:"),
                f"registry/ellinden@{DIGEST}", f"registry/enroute@{DIGEST}", VERSION)


class VersionTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "release").mkdir()
        self.prepare(VERSION, "# comment\n0.1.0-pre-alpha.1 2027-01-10 stopped\n")
        for name, value in (("ROOT", self.root), ("print", lambda *_: None)):
            patch = mock.patch.object(release_check, name, value, create=True)
            patch.start()
            self.addCleanup(patch.stop)

    def prepare(self, version: str, abandoned: str) -> None:
        (self.root / "Cargo.toml").write_text(
            f'[workspace.package]\nversion = "{version}"\n')
        (self.root / release_check.ABANDONED).write_text(abandoned)

    def test_accepts_only_the_workspace_preview_version(self) -> None:
        release_check.check_version(VERSION, None)
        for version in ("0.1.0", "0.1.0-pre-alpha.0", "0.1.0-pre-alpha.02",
                        "0.1.0-pre-alpha.2\n", "0.1.0-alpha.2", "v" + VERSION):
            # The workspace agrees, so only the form is wrong.
            self.prepare(version.replace("\n", "\\n"), "")
            with self.subTest(version=version), \
                    self.assertRaisesRegex(SystemExit, "is not 0.1.0-pre-alpha.N"):
                release_check.check_version(version, None)
        self.prepare(VERSION, "")
        with self.assertRaisesRegex(SystemExit, "workspace version"):
            release_check.check_version("0.1.0-pre-alpha.3", None)

    def test_refuses_an_abandoned_version_here_or_on_main(self) -> None:
        with mock.patch.object(release_check, "github", return_value=(
                200, {}, f"{VERSION} 2027-01-11 stopped\n".encode())), \
                self.assertRaisesRegex(SystemExit, "abandoned on main"):
            release_check.check_version(VERSION, "owner/repo")
        self.prepare(VERSION, f"{VERSION} 2027-01-11 stopped\n")
        with self.assertRaisesRegex(SystemExit, "abandoned on this commit"):
            release_check.check_version(VERSION, None)

    def test_refuses_whatever_already_exists(self) -> None:
        release = {"id": 1, "tag_name": f"v{VERSION}", "name": "", "draft": True}
        cases = (
            ({"tag": True}, "tag v"), ({"releases": [release]}, "draft release"),
            ({"image": True}, "image tag"), ({}, None),
            ({"releases": [release | {"tag_name": f"v{VERSION}0"}]}, None),
            ({"releases": [release | {"tag_name": "untagged-1",
                                      "name": f"Ellinden {VERSION} (preview)"}]},
             "draft release"),
            ({"releases": [release | {"tag_name": "other",
                                      "name": f"Ellinden {VERSION}0"}]}, None),
        )
        for state, message in cases:
            with self.subTest(state=state), \
                    mock.patch.object(release_check, "tag_exists",
                                      return_value=state.get("tag", False)), \
                    mock.patch.object(release_check, "paginate",
                                      return_value=state.get("releases", [])), \
                    mock.patch.object(release_check, "registry_tag_exists",
                                      return_value=state.get("image", False)):
                context = (self.assertRaisesRegex(SystemExit, message) if message
                           else contextlib.nullcontext())
                with context:
                    release_check.check_absent(VERSION, "o/r", ["r/i"], False)

    def test_the_environment_must_ask_a_reviewer_and_admit_only_main(self) -> None:
        def check(rules: list, custom: bool, branches: list) -> None:
            answers = [
                {"protection_rules": rules,
                 "deployment_branch_policy": {"custom_branch_policies": custom}},
                {"branch_policies": [{"type": kind, "name": name}
                                     for kind, name in branches]}]
            with mock.patch.object(release_check, "github_json", side_effect=answers):
                release_check.check_environment("preview-release", "o/r")

        reviewers = [{"type": "required_reviewers", "reviewers": [{"type": "User"}]}]
        main = [("branch", "main")]
        check(reviewers, True, main)
        for arguments in (([], True, main),
                          ([{"type": "required_reviewers", "reviewers": []}], True, main),
                          (reviewers, False, main), (reviewers, True, []),
                          (reviewers, True, [*main, ("branch", "*")]),
                          (reviewers, True, [("tag", "main")])):
            with self.subTest(arguments=arguments), self.assertRaises(SystemExit):
                check(*arguments)

    def test_an_unclear_registry_answer_is_not_absence(self) -> None:
        def answers(*statuses: int) -> mock.Mock:
            return mock.Mock(side_effect=[
                (status, {}, b'{"token": "t"}') for status in statuses])
        with mock.patch.dict("os.environ", GH_TOKEN="x"):
            for statuses, anonymous, expected in (
                    ((200, 200), False, True), ((200, 404), False, False),
                    ((403,), True, None), ((200, 403), True, None)):
                with mock.patch.object(release_check, "request", answers(*statuses)):
                    self.assertIs(release_check.registry_tag_exists(
                        "ghcr.io/o/i", VERSION, anonymous), expected)
            for statuses, anonymous in (((403,), False), ((200, 403), False),
                                        ((200, 500), True)):
                with mock.patch.object(release_check, "request", answers(*statuses)), \
                        self.assertRaises(SystemExit):
                    release_check.registry_tag_exists("ghcr.io/o/i", VERSION, anonymous)

    def test_notes_fill_every_placeholder(self) -> None:
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            release_check.render_notes(argparse.Namespace(
                version=VERSION, template=ROOT / "release/preview-notes.md",
                ellinden=f"r/ellinden@{DIGEST}", enroute=f"r/enroute@{DIGEST}",
                enroute_version="0.3.0-ellinden.9", revision="b" * 40))
        self.assertNotIn("{{", output.getvalue())
        self.assertIn("before publication: 0.1.0-pre-alpha.1.", output.getvalue())

    def test_draft_must_hold_exactly_the_built_files(self) -> None:
        sums = self.root / "SHA256SUMS"
        sums.write_text(hashlib.sha256(b"asset").hexdigest() + "  asset\n")
        contents = {"asset": b"asset", "SHA256SUMS": sums.read_bytes()}

        def check(files: dict[str, bytes], draft: bool = True,
                  target: str = "c" * 40, tag: bool = False) -> None:
            release = {"id": 7, "tag_name": f"v{VERSION}", "draft": draft,
                       "target_commitish": target, "html_url": "url"}
            assets = [{"name": name, "id": name} for name in files]
            with mock.patch.object(release_check, "paginate",
                                   side_effect=[[release], assets]), \
                    mock.patch.object(release_check, "tag_exists", return_value=tag), \
                    mock.patch.object(
                        release_check, "github",
                        lambda path, accept: (302, {"Location": "https://files/" + path}, b"")), \
                    mock.patch.object(
                        release_check, "request",
                        lambda url, headers: (403 if headers else 200, {},
                                              files[url.rsplit("/", 1)[1]])):
                release_check.check_draft(VERSION, "o/r", sums, "c" * 40)

        check(contents)
        for change in ({"files": {"asset": b"asset"}},
                       {"files": contents | {"extra": b""}},
                       {"files": contents | {"asset": b"other"}},
                       {"files": contents, "draft": False},
                       {"files": contents, "target": "main"},
                       {"files": contents, "tag": True}):
            with self.subTest(change=change), self.assertRaises(SystemExit):
                check(**change)

    def test_the_list_of_abandoned_versions_is_readable(self) -> None:
        release_check.abandoned((ROOT / release_check.ABANDONED).read_text())


if __name__ == "__main__":
    unittest.main()
