"""Write the license texts and notices of the crates a release binary contains.

Run it in the Cargo workspace that builds the binaries, with the toolchain that
built them:

  python3 scripts/third_party_notices.py --name ellinden --target T \
      --package ellinden-server --package ellinden-cli --output DIR

It writes DIR/NAME.txt, which copies the crates' own files word for word, and
DIR/NAME-rust.html, the toolchain's notices for the Rust standard library. A
crate that ships no license text stops the run until REVIEWED says where its
text comes from (ADR-0031). Which licenses are allowed is cargo-deny's job.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import shutil
import subprocess

APACHE = Path(__file__).resolve().parents[1] / "vendor/enroute/LICENSE"
NOTICE_FILE = re.compile(
    r"(licen[cs]e|copying|copyright|notice|unlicense|third[-_]?party|patents"
    r"|authors)", re.IGNORECASE)
LICENSE_DIRECTORY = re.compile(r"licen[cs]es?", re.IGNORECASE)
SOURCE_CODE = frozenset({
    ".c", ".cc", ".go", ".h", ".json", ".pl", ".py", ".rs", ".sh", ".toml",
})
LICENSE_FILE = re.compile(r"licen[cs]e|copying|unlicense", re.IGNORECASE)
INTRODUCTION = """\
The texts below are copied from the crates as published, except where one is
marked as a standard text. Where a crate offers a choice of licenses, Ellinden
uses it under a permissive one. If a text below is the GNU GPL, it is either a
choice that Ellinden does not use, or it covers files that are not part of the
program, such as a bundled library's own tools and tests.
"""
# Shorter files only point to a license; the shortest license texts are longer.
SHORTEST_LICENSE = 500
# Crates that were checked by hand and ship no license text. The value is the
# standard Apache-2.0 text, for a crate that offers that license; another crate
# from the same repository that has the text; or a file that holds it.
REVIEWED = {
    "fluent-langneg": "Apache-2.0",
    "fxhash": "Apache-2.0",
    "intl_pluralrules": "Apache-2.0",
    "objc2-core-foundation": "Apache-2.0",
    "objc2-system-configuration": "Apache-2.0",
    "opentelemetry": "Apache-2.0",
    "opentelemetry-http": "Apache-2.0",
    "opentelemetry-otlp": "Apache-2.0",
    "opentelemetry-proto": "Apache-2.0",
    "opentelemetry_sdk": "Apache-2.0",
    "prometheus-static-metric": "Apache-2.0",
    "protobuf-build": "Apache-2.0",
    "protobuf-src": "Apache-2.0",
    "raft-proto": "Apache-2.0",
    "tonic-prost": "crate:tonic",
    "tonic-prost-build": "crate:tonic",
    "varint-rs": "file:README.md",
}


def cargo(*arguments: str) -> str:
    return subprocess.run(["cargo", *arguments], check=True,
                          stdout=subprocess.PIPE, encoding="utf-8").stdout


def shipped_crates(packages: list[str], target: str) -> list[dict]:
    """Return the third-party packages in a build of `packages`."""
    metadata = json.loads(cargo(
        "metadata", "--locked", "--format-version", "1",
        "--filter-platform", target))
    known = {(p["name"], p["version"]): p for p in metadata["packages"]}
    tree = cargo(
        "tree", "--locked", "--edges", "normal,build", "--prefix", "none",
        "--format", "{p}", "--target", target,
        *(word for package in packages for word in ("--package", package)))
    used = set()
    for line in filter(None, tree.splitlines()):
        name, version = line.split()[:2]
        used.add((name, version.removeprefix("v")))
    # A workspace member has no source.
    return [known[key] for key in sorted(used) if known[key]["source"]]


def is_notice(relative: Path) -> bool:
    if relative.suffix.lower() in SOURCE_CODE:
        return False
    return bool(NOTICE_FILE.match(relative.name)
                or LICENSE_DIRECTORY.fullmatch(relative.parent.name))


def own_texts(root: Path) -> dict[str, bytes]:
    """Return a crate's license and notice files, bundled code's included."""
    return {
        path.relative_to(root).as_posix(): path.read_bytes()
        for path in sorted(root.rglob("*"))
        if path.is_file() and is_notice(path.relative_to(root))
    }


def has_license(texts: dict[str, bytes]) -> bool:
    """Whether a text covers the crate itself, not only code it bundles."""
    return any(
        len(text) >= SHORTEST_LICENSE
        and (len(parts := Path(name).parts) == 1
             or len(parts) == 2 and LICENSE_DIRECTORY.fullmatch(parts[0]))
        and (len(parts) == 2 or LICENSE_FILE.match(parts[0]))
        for name, text in texts.items())


def reviewed_text(crate: dict, crates: list[dict]) -> tuple[str, bytes]:
    name = crate["name"]
    source = REVIEWED.get(name)
    if source is None:
        raise ValueError(f"{name} {crate['version']} ships no license text; "
                         "find it and add the crate to REVIEWED")
    if source == "Apache-2.0":
        if source not in re.split(r"[/()]| OR ", crate["license"] or ""):
            raise ValueError(f"{name} no longer offers Apache-2.0")
        return "Apache-2.0 (standard text)", APACHE.read_bytes()
    kind, _, value = source.partition(":")
    if kind == "file":
        return value, (crate_root(crate) / value).read_bytes()
    for other in crates:
        if (other["name"], other["version"]) == (value, crate["version"]):
            texts = own_texts(crate_root(other))
            if has_license(texts) and "LICENSE" in texts:
                return f"LICENSE of {value}", texts["LICENSE"]
    raise ValueError(f"{name}: {value} {crate['version']} has no LICENSE to use")


def crate_root(crate: dict) -> Path:
    return Path(crate["manifest_path"]).parent


def render(name: str, target: str, crates: list[dict]) -> bytes:
    """List the crates, then each distinct text with the files that hold it."""
    texts: dict[bytes, list[str]] = {}
    lines = [title(name, target), "", INTRODUCTION, "Crates:", ""]
    for crate in crates:
        label = f"{crate['name']} {crate['version']}"
        lines.append(f"  {label} ({crate['license'] or 'see its license file'})")
        found = own_texts(crate_root(crate))
        if not has_license(found):
            origin, text = reviewed_text(crate, crates)
            found[origin] = text
        for file, text in found.items():
            texts.setdefault(text, []).append(f"{label}: {file}")
    output = "\n".join(lines).encode() + b"\n"
    for text, users in texts.items():
        output += b"\n" + b"=" * 78 + b"\n"
        output += "".join(f"{user}\n" for user in users).encode()
        output += b"-" * 78 + b"\n" + text.rstrip() + b"\n"
    return output


def title(name: str, target: str) -> str:
    return f"Third-party crates in {name} for {target}"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--name", required=True)
    parser.add_argument("--target", help="defaults to the host")
    parser.add_argument("--package", action="append", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    target = args.target or subprocess.check_output(
        ["rustc", "--print", "host-tuple"], text=True).strip()
    crates = shipped_crates(args.package, target)
    if not crates:
        raise ValueError("The build has no third-party crates")
    args.output.mkdir(parents=True, exist_ok=True)
    (args.output / f"{args.name}.txt").write_bytes(
        render(args.name, target, crates))
    sysroot = subprocess.check_output(
        ["rustc", "--print", "sysroot"], text=True).strip()
    shutil.copyfile(Path(sysroot) / "share/doc/rust/COPYRIGHT-library.html",
                    args.output / f"{args.name}-rust.html")
    print(f"{args.name}: notices for {len(crates)} crates")


if __name__ == "__main__":
    main()
