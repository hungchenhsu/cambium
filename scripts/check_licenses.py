#!/usr/bin/env python3
"""Enforce ADR-0024 for all workspace crates and resolved dependencies."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import subprocess
import sys
import tomllib
from typing import Any


ROOT = Path(__file__).resolve().parents[1]
CARGO_DENY_VERSION = "0.20.2"
WORKSPACE_LICENSE = "Apache-2.0"


def structural_errors(metadata: dict[str, Any]) -> list[str]:
    """Require every workspace member to declare the workspace license."""
    packages = {package["id"]: package for package in metadata["packages"]}
    errors = []
    for member in sorted(metadata["workspace_members"]):
        package = packages[member]
        manifest = Path(package["manifest_path"])
        with manifest.open("rb") as source:
            declared = tomllib.load(source)["package"].get("license")
        if declared != WORKSPACE_LICENSE:
            errors.append(
                f"{package['name']}: declare license explicitly as "
                f"{WORKSPACE_LICENSE} in Cargo.toml"
            )
    return errors


def check(manifest: Path, offline: bool) -> int:
    """Check all targets and features, including build and dev dependencies."""
    flags = ["--locked", "--all-features"]
    if offline:
        flags.append("--offline")
    result = subprocess.run(
        [
            "cargo", "metadata", "--format-version", "1",
            "--manifest-path", str(manifest), *flags,
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    metadata = json.loads(result.stdout)
    errors = structural_errors(metadata)
    if errors:
        for error in errors:
            print(error, file=sys.stderr)
        return 1

    version = subprocess.run(
        ["cargo", "deny", "--version"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    if version != f"cargo-deny {CARGO_DENY_VERSION}":
        print(
            f"Expected cargo-deny {CARGO_DENY_VERSION}; got {version}",
            file=sys.stderr,
        )
        return 1

    print("License check: workspace (deny.toml)", flush=True)
    subprocess.run(
        [
            "cargo", "deny", "--manifest-path", str(manifest),
            "--config", str(ROOT / "deny.toml"), *flags, "--workspace",
            "check", "licenses",
        ],
        check=True,
    )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--manifest-path", type=Path, default=ROOT / "Cargo.toml"
    )
    parser.add_argument("--offline", action="store_true")
    args = parser.parse_args()
    try:
        return check(args.manifest_path.resolve(), args.offline)
    except subprocess.CalledProcessError as error:
        if error.stderr:
            print(error.stderr, file=sys.stderr)
        return 1
    except (OSError, ValueError, KeyError) as error:
        print(f"License check failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
