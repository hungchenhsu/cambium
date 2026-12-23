"""Combine single-platform OCI layouts into one multi-platform OCI layout.

Usage:
  python3 scripts/oci_index.py OUTPUT_DIR --ref-name TAG [--annotation K=V ...] LAYOUT.tar ...
  python3 scripts/oci_index.py --check LAYOUT_DIR sha256:DIGEST
  python3 scripts/oci_index.py --print-file LAYOUT.tar PATH

Each input is an OCI layout tarball written by `docker buildx build
--output type=oci` with provenance and SBOM disabled, so that it holds exactly
one image manifest. The output layout holds every blob, plus an image index
that lists one manifest per platform and carries the given annotations. The
script prints the index digest, which is the digest the images are pushed,
tested, attested and documented by (ADR-0030). Nothing is pushed.
--print-file writes one file of a single-platform image to standard output.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import sys
import tarfile
import tempfile

INDEX = "application/vnd.oci.image.index.v1+json"
MANIFEST = "application/vnd.oci.image.manifest.v1+json"


def blob_path(layout: Path, digest: str) -> Path:
    algorithm, _, value = digest.partition(":")
    if algorithm != "sha256" or len(value) != 64 or not all(
            c in "0123456789abcdef" for c in value):
        raise ValueError(f"Unsupported digest {digest!r}")
    return layout / "blobs" / "sha256" / value


def read_blob(layout: Path, descriptor: dict) -> bytes:
    data = blob_path(layout, descriptor["digest"]).read_bytes()
    if len(data) != descriptor["size"]:
        raise ValueError(f"Size mismatch for {descriptor['digest']}")
    if "sha256:" + hashlib.sha256(data).hexdigest() != descriptor["digest"]:
        raise ValueError(f"Digest mismatch for {descriptor['digest']}")
    return data


def single_manifest(layout: Path) -> tuple[dict, dict, list[dict]]:
    """Return the layout's only image manifest descriptor, its platform and blobs."""
    index = json.loads((layout / "index.json").read_text())
    manifests = index.get("manifests", [])
    if len(manifests) != 1 or manifests[0].get("mediaType") != MANIFEST:
        raise ValueError(
            f"{layout} must hold exactly one image manifest; build with "
            "--provenance=false --sbom=false")
    descriptor = {k: manifests[0][k] for k in ("mediaType", "digest", "size")}
    manifest = json.loads(read_blob(layout, descriptor))
    config = json.loads(read_blob(layout, manifest["config"]))
    platform = {"architecture": config["architecture"], "os": config["os"]}
    if config.get("variant"):
        platform["variant"] = config["variant"]
    blobs = [descriptor, manifest["config"], *manifest["layers"]]
    return descriptor, platform, blobs


def assemble(output: Path, inputs: list[Path], ref_name: str,
             annotations: dict[str, str]) -> str:
    if output.exists():
        raise ValueError(f"{output} already exists")
    entries = []
    with tempfile.TemporaryDirectory() as temporary:
        staging = output.with_name(output.name + ".partial")
        (staging / "blobs" / "sha256").mkdir(parents=True)
        for number, archive in enumerate(inputs):
            layout = Path(temporary) / str(number)
            with tarfile.open(archive) as bundle:
                bundle.extractall(layout, filter="data")
            descriptor, platform, blobs = single_manifest(layout)
            for blob in blobs:
                read_blob(layout, blob)  # verify before copying
                shutil.copyfile(blob_path(layout, blob["digest"]),
                                blob_path(staging, blob["digest"]))
            entries.append({**descriptor, "platform": platform})
        platforms = [json.dumps(e["platform"], sort_keys=True) for e in entries]
        if len(set(platforms)) != len(platforms):
            raise ValueError("Two inputs have the same platform")
        entries.sort(key=lambda e: json.dumps(e["platform"], sort_keys=True))
        index = {"schemaVersion": 2, "mediaType": INDEX, "manifests": entries}
        if annotations:
            index["annotations"] = annotations
        data = json.dumps(index, sort_keys=True, separators=(",", ":")).encode()
        digest = "sha256:" + hashlib.sha256(data).hexdigest()
        blob_path(staging, digest).write_bytes(data)
        (staging / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}')
        (staging / "index.json").write_text(json.dumps({
            "schemaVersion": 2, "mediaType": INDEX,
            "manifests": [{
                "mediaType": INDEX, "digest": digest, "size": len(data),
                "annotations": {"org.opencontainers.image.ref.name": ref_name},
            }],
        }, sort_keys=True, separators=(",", ":")))
        staging.rename(output)
    return digest


def check(layout: Path, digest: str) -> None:
    """Fail unless the layout's root is the index `digest` and every blob verifies."""
    root = json.loads((layout / "index.json").read_text())["manifests"]
    if len(root) != 1 or root[0]["digest"] != digest:
        raise ValueError(f"{layout} does not hold {digest}")
    index = json.loads(read_blob(layout, root[0]))
    for entry in index["manifests"]:
        manifest = json.loads(read_blob(layout, entry))
        for blob in [manifest["config"], *manifest["layers"]]:
            read_blob(layout, blob)


def read_file(archive: Path, path: str) -> bytes:
    """Return a file from the topmost layer that has it."""
    with tempfile.TemporaryDirectory() as temporary:
        layout = Path(temporary)
        with tarfile.open(archive) as bundle:
            bundle.extractall(layout, filter="data")
        _, _, (_, _, *layers) = single_manifest(layout)
        for layer in reversed(layers):
            read_blob(layout, layer)
            with tarfile.open(blob_path(layout, layer["digest"])) as contents:
                for member in contents:
                    if member.isfile() and member.name.removeprefix("./") == path:
                        return contents.extractfile(member).read()
    raise ValueError(f"No {path} in {archive}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--check", nargs=2, metavar=("LAYOUT", "DIGEST"))
    parser.add_argument("--print-file", nargs=2, metavar=("LAYOUT", "PATH"))
    parser.add_argument("output", nargs="?", type=Path)
    parser.add_argument("inputs", nargs="*", type=Path)
    parser.add_argument("--ref-name")
    parser.add_argument("--annotation", action="append", default=[])
    args = parser.parse_intermixed_args()
    if args.check:
        check(Path(args.check[0]), args.check[1])
        return
    if args.print_file:
        sys.stdout.buffer.write(read_file(Path(args.print_file[0]), args.print_file[1]))
        return
    if not args.output or len(args.inputs) < 2 or not args.ref_name:
        parser.error("OUTPUT, --ref-name and at least two layouts are required")
    annotations = dict(item.split("=", 1) for item in args.annotation)
    if len(annotations.get("org.opencontainers.image.description", "")) > 512:
        sys.exit("GHCR shows at most 512 characters of a description")
    print(assemble(args.output, args.inputs, args.ref_name, annotations))


if __name__ == "__main__":
    main()
