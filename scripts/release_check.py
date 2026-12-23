"""Checks the publish workflow runs before and after the owner's approval.

  version VERSION [--also-main OWNER/REPO]
      The version has the preview form, equals the workspace version, and is
      not listed as abandoned (in this checkout, and on main if asked).
  environment NAME --repository OWNER/REPO
      The environment asks a reviewer and admits only the branch main.
  absent VERSION --repository OWNER/REPO --image REF... [--anonymous-registry]
      No Git tag, release (drafts too when the token can see them) or image
      tag exists for the version. With --anonymous-registry, a registry that
      refuses anonymous reads (a private or missing package) is reported and
      skipped; otherwise anything but a clear "not found" fails.
  notes VERSION --template FILE ...
      Prints the release notes with digests and abandoned versions filled in.
  draft VERSION --repository OWNER/REPO --sums SHA256SUMS --revision SHA
      The draft release targets SHA, holds exactly the listed assets plus
      SHA256SUMS with matching digests, and no Git tag exists for it.

Standard library only; GH_TOKEN authenticates GitHub API and GHCR requests.
"""

from __future__ import annotations

import argparse
import base64
from collections.abc import Mapping
import hashlib
import json
import os
from pathlib import Path
import re
import sys
import tomllib
import urllib.error
import urllib.parse
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
PREVIEW = re.compile(r"0\.1\.0-pre-alpha\.[1-9][0-9]*")
ABANDONED = Path("release/abandoned-versions.txt")
API = "https://api.github.com"
MANIFEST_TYPES = ", ".join([
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.docker.distribution.manifest.v2+json",
])


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):  # noqa: ANN002, ANN003
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def request(url: str, headers: dict[str, str], method: str = "GET"
            ) -> tuple[int, Mapping[str, str], bytes]:
    try:
        with OPENER.open(urllib.request.Request(url, headers=headers, method=method),
                         timeout=60) as response:
            return response.status, response.headers, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers, error.read()


def github(path: str, accept: str = "application/vnd.github+json"
           ) -> tuple[int, Mapping[str, str], bytes]:
    headers = {"Accept": accept, "X-GitHub-Api-Version": "2022-11-28"}
    if token := os.environ.get("GH_TOKEN"):
        headers["Authorization"] = f"Bearer {token}"
    return request(path if path.startswith("https://") else API + path, headers)


def github_json(path: str) -> object:
    status, _, body = github(path)
    if status != 200:
        raise RuntimeError(f"GET {path}: HTTP {status}: {body[:200]!r}")
    return json.loads(body)


def paginate(path: str) -> list[dict]:
    items: list[dict] = []
    page = 1
    while True:
        batch = github_json(f"{path}{'&' if '?' in path else '?'}per_page=100&page={page}")
        assert isinstance(batch, list)
        items += batch
        if len(batch) < 100:
            return items
        page += 1


def abandoned(text: str) -> set[str]:
    versions = set()
    for number, line in enumerate(text.splitlines(), 1):
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        version = line.split()[0]
        if not PREVIEW.fullmatch(version):
            raise ValueError(f"{ABANDONED}:{number}: not a preview version: {version}")
        versions.add(version)
    return versions


def check_version(version: str, also_main: str | None) -> None:
    if not PREVIEW.fullmatch(version):
        raise SystemExit(f"{version!r} is not 0.1.0-pre-alpha.N (ADR-0029, ADR-0030)")
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())
    expected = workspace["workspace"]["package"]["version"]
    if version != expected:
        raise SystemExit(f"Input {version} differs from the workspace version {expected}")
    lists = {"this commit": (ROOT / ABANDONED).read_text()}
    if also_main:
        status, _, body = github(f"/repos/{also_main}/contents/{ABANDONED}?ref=main",
                                 accept="application/vnd.github.raw+json")
        if status != 200:
            raise SystemExit(f"Cannot read {ABANDONED} on main: HTTP {status}")
        lists["main"] = body.decode()
    for where, text in lists.items():
        if version in abandoned(text):
            raise SystemExit(f"{version} is listed as abandoned on {where}")
    print(f"Version {version} accepted")


def check_environment(name: str, repository: str) -> None:
    path = f"/repos/{repository}/environments/{name}"
    environment = github_json(path)
    assert isinstance(environment, dict)
    if not any(rule["type"] == "required_reviewers" and rule.get("reviewers")
               for rule in environment.get("protection_rules", [])):
        raise SystemExit(f"Environment {name} has no required reviewer")
    policy = environment.get("deployment_branch_policy") or {}
    branches = []
    if policy.get("custom_branch_policies"):
        answer = github_json(f"{path}/deployment-branch-policies")
        assert isinstance(answer, dict)
        branches = [(rule.get("type"), rule["name"]) for rule in answer["branch_policies"]]
    if branches != [("branch", "main")]:
        raise SystemExit(f"Environment {name} does not admit only main: {branches}")
    print(f"Environment {name} asks a reviewer and admits only main")


def registry_tag_exists(image: str, tag: str, anonymous: bool) -> bool | None:
    """True or False for a clear answer; None when anonymous reads are refused."""
    host, _, path = image.partition("/")
    scope = f"repository:{path}:pull" + ("" if anonymous else ",push")
    headers = {}
    if not anonymous:
        credential = base64.b64encode(f"token:{os.environ['GH_TOKEN']}".encode()).decode()
        headers["Authorization"] = f"Basic {credential}"
    status, _, body = request(
        f"https://{host}/token?service={host}&scope={urllib.parse.quote(scope)}", headers)
    if status != 200:
        if anonymous:
            return None
        raise SystemExit(f"{host} refused a token for {path}: HTTP {status} {body[:200]!r}")
    token = json.loads(body)["token"]
    status, _, body = request(
        f"https://{host}/v2/{path}/manifests/{tag}",
        {"Authorization": f"Bearer {token}", "Accept": MANIFEST_TYPES}, method="GET")
    if status == 200:
        return True
    if status == 404:
        return False
    if anonymous and status in (401, 403):
        return None
    raise SystemExit(f"Unexpected answer for {image}:{tag}: HTTP {status} {body[:200]!r}")


def tag_exists(repository: str, version: str) -> bool:
    refs = github_json(f"/repos/{repository}/git/matching-refs/tags/v{version}")
    assert isinstance(refs, list)
    return any(ref["ref"] == f"refs/tags/v{version}" for ref in refs)


def check_absent(version: str, repository: str, images: list[str], anonymous: bool) -> None:
    problems = []
    if tag_exists(repository, version):
        problems.append(f"tag v{version} exists")
    named = re.compile(re.escape(version) + r"(?![0-9])")
    for release in paginate(f"/repos/{repository}/releases"):
        if release["tag_name"] == f"v{version}" or named.search(release["name"] or ""):
            kind = "draft release" if release["draft"] else "release"
            problems.append(f"{kind} {release['id']} ({release['tag_name']}) exists")
    for image in images:
        exists = registry_tag_exists(image, version, anonymous)
        if exists is None:
            print(f"::notice::{image} refuses anonymous reads; checked again after approval")
        elif exists:
            problems.append(f"image tag {image}:{version} exists")
    if problems:
        raise SystemExit("Refusing to publish: " + "; ".join(problems))
    print(f"Nothing exists yet for {version}")


def render_notes(args: argparse.Namespace) -> None:
    number = int(args.version.rsplit(".", 1)[1])
    earlier = sorted(
        (v for v in abandoned((ROOT / ABANDONED).read_text())
         if int(v.rsplit(".", 1)[1]) < number),
        key=lambda v: int(v.rsplit(".", 1)[1]))
    values = {
        "VERSION": args.version,
        "REVISION": args.revision,
        "ELLINDEN_IMAGE": args.ellinden,
        "ENROUTE_IMAGE": args.enroute,
        "ENROUTE_VERSION": args.enroute_version,
        "ABANDONED": ", ".join(earlier) if earlier else "none",
    }
    text = Path(args.template).read_text()
    for key, value in values.items():
        text = text.replace("{{" + key + "}}", value)
    if leftover := re.findall(r"\{\{[A-Z_]+\}\}", text):
        raise SystemExit(f"Unfilled placeholders: {leftover}")
    sys.stdout.write(text)


def check_draft(version: str, repository: str, sums: Path, revision: str) -> None:
    drafts = [r for r in paginate(f"/repos/{repository}/releases")
              if r["tag_name"] == f"v{version}"]
    if len(drafts) != 1 or not drafts[0]["draft"]:
        raise SystemExit(f"Expected exactly one draft for v{version}, found {len(drafts)}")
    release = drafts[0]
    if release["target_commitish"] != revision:
        raise SystemExit(f"Draft targets {release['target_commitish']}, not {revision}")
    expected = {}
    for line in sums.read_text().splitlines():
        digest, name = line.split(maxsplit=1)
        expected[name.lstrip("*")] = digest
    expected["SHA256SUMS"] = hashlib.sha256(sums.read_bytes()).hexdigest()
    assets = {a["name"]: a for a in paginate(f"/repos/{repository}/releases/{release['id']}/assets")}
    if set(assets) != set(expected):
        raise SystemExit(f"Draft assets {sorted(assets)} != {sorted(expected)}")
    for name, asset in assets.items():
        status, headers, body = github(f"/repos/{repository}/releases/assets/{asset['id']}",
                                       accept="application/octet-stream")
        if status in (301, 302, 307):
            # The signed download URL must not receive the API token.
            status, _, body = request(headers["Location"], {})
        if status != 200 or hashlib.sha256(body).hexdigest() != expected[name]:
            raise SystemExit(f"Asset {name} does not match SHA256SUMS")
    if tag_exists(repository, version):
        raise SystemExit(f"Tag v{version} exists although only a draft was created")
    print(f"Draft {release['html_url']} matches SHA256SUMS; no tag exists")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    version = commands.add_parser("version")
    version.add_argument("version")
    version.add_argument("--also-main", metavar="OWNER/REPO")
    environment = commands.add_parser("environment")
    environment.add_argument("name")
    environment.add_argument("--repository", required=True)
    absent = commands.add_parser("absent")
    absent.add_argument("version")
    absent.add_argument("--repository", required=True)
    absent.add_argument("--image", action="append", default=[])
    absent.add_argument("--anonymous-registry", action="store_true")
    notes = commands.add_parser("notes")
    notes.add_argument("version")
    for option in ("--template", "--ellinden", "--enroute", "--enroute-version", "--revision"):
        notes.add_argument(option, required=True)
    draft = commands.add_parser("draft")
    draft.add_argument("version")
    draft.add_argument("--repository", required=True)
    draft.add_argument("--sums", type=Path, required=True)
    draft.add_argument("--revision", required=True)
    args = parser.parse_args()
    if args.command == "version":
        check_version(args.version, args.also_main)
    elif args.command == "environment":
        check_environment(args.name, args.repository)
    elif args.command == "absent":
        check_absent(args.version, args.repository, args.image, args.anonymous_registry)
    elif args.command == "notes":
        render_notes(args)
    else:
        check_draft(args.version, args.repository, args.sums, args.revision)


if __name__ == "__main__":
    main()
