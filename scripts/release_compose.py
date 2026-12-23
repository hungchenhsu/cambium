"""Write a release's Compose file that runs published images by digest.

Usage:
  python3 scripts/release_compose.py compose.yaml OUTPUT \
      --ellinden REGISTRY/PATH@sha256:... --enroute REGISTRY/PATH@sha256:... \
      --version VERSION

The output is compose.yaml with every `build:` block removed and the local
image names replaced by the given digest references, so that the release and
the quickstart run the same services, volumes, networks and hardening.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import re

ELLINDEN = re.compile(r"^(\s+)image: ellinden-local:\S+$")
ENROUTE = re.compile(r"^(\s+)image: ellinden-enroute-local:\S+$")
DIGEST_REFERENCE = re.compile(r"^[a-z0-9.:/_-]+@sha256:[0-9a-f]{64}$")
# What compose.yaml holds today; a change there must be reviewed here.
EXPECTED = {"ellinden": 2, "enroute": 1, "build": 3}


def render(source: str, ellinden: str, enroute: str, version: str) -> str:
    for reference in (ellinden, enroute):
        if not DIGEST_REFERENCE.match(reference):
            raise ValueError(f"Not a digest reference: {reference}")
    counts = dict.fromkeys(EXPECTED, 0)
    output = [
        f"# Ellinden {version}: runs the published images by digest.",
        "# See the release notes and docs/quickstart.md before starting it.",
    ]
    skip_indent: int | None = None
    for line in source.splitlines():
        indent = len(line) - len(line.lstrip())
        if skip_indent is not None:
            if line.strip() and indent > skip_indent:
                continue
            skip_indent = None
        if line.strip() == "build:":
            counts["build"] += 1
            skip_indent = indent
            continue
        if match := ELLINDEN.match(line):
            counts["ellinden"] += 1
            line = f"{match[1]}image: {ellinden}"
        elif match := ENROUTE.match(line):
            counts["enroute"] += 1
            line = f"{match[1]}image: {enroute}"
        output.append(line)
    if counts != EXPECTED:
        raise ValueError(f"compose.yaml changed shape: {counts} != {EXPECTED}")
    return "\n".join(output) + "\n"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--ellinden", required=True)
    parser.add_argument("--enroute", required=True)
    parser.add_argument("--version", required=True)
    args = parser.parse_args()
    args.output.write_text(render(args.source.read_text(), args.ellinden,
                                  args.enroute, args.version))


if __name__ == "__main__":
    main()
