"""Local Gitea account provisioning and the REST calls used by the handoff."""

from __future__ import annotations

import http.client
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import time
from typing import Any
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[2]
CREDENTIAL = ROOT / ".gitea-handoff.json"
LOGIN = "handoff-operator"
ORIGIN = "http://127.0.0.1:3000"


class DemoError(Exception):
    """A diagnostic safe to print without including a server or CLI dump."""


def private_json(path: Path) -> dict[str, Any]:
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW)) as source:
        mode = os.fstat(source.fileno()).st_mode
        if not stat.S_ISREG(mode) or stat.S_IMODE(mode) != 0o600:
            raise DemoError(f"{path.name} must be a regular 0600 file")
        return json.load(source)


def local_engine() -> str:
    endpoint = os.environ.get("DOCKER_HOST")
    if os.environ.get("DOCKER_CONTEXT") or not endpoint:
        result = subprocess.run(
            ["docker", "context", "inspect", "--format",
             "{{.Endpoints.docker.Host}}"],
            capture_output=True, text=True, timeout=10,
        )
        if result.returncode:
            raise DemoError("Cannot inspect the current Docker context")
        endpoint = result.stdout.strip()
    if (not endpoint.startswith("unix:///")
            and not re.fullmatch(r"tcp://127\.0\.0\.1:[0-9]+", endpoint)):
        raise DemoError("Select a local Docker engine for Gitea initialization")
    return endpoint


def admin(endpoint: str, *args: str, capture: bool = True) -> str:
    command = [
        "docker", "--host", endpoint, "compose", "-f", "compose.yaml", "-f",
        "examples/gitea-handoff/compose.gitea.yaml", "exec", "-T", "gitea",
        "gitea", "--config", "/etc/gitea/app.ini", "admin", "user", *args,
    ]
    result = subprocess.run(
        command, cwd=ROOT, stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
        stderr=subprocess.DEVNULL, text=True, timeout=30,
    )
    if result.returncode:
        raise DemoError(
            f"Gitea admin user {args[0]} failed (exit {result.returncode}). "
            "Check that the local overlay is healthy and its volumes writable."
        )
    return (result.stdout or "").strip()


def initialize(path: Path = CREDENTIAL) -> None:
    if path.exists():
        verify_login(private_json(path))
        return
    # Resume after account creation if token generation was interrupted.
    endpoint = local_engine()
    users = (line.split() for line in admin(endpoint, "list").splitlines())
    if not any(len(row) >= 2 and row[1] == LOGIN for row in users):
        admin(
            endpoint, "create", "--username", LOGIN,
            "--email", "handoff@example.invalid",
            "--admin", "--random-password", "--must-change-password=false",
            capture=False,
        )
    token = admin(
        endpoint, "generate-access-token", "--username", LOGIN, "--token-name",
        f"handoff-{uuid4().hex}", "--scopes", "write:user,write:repository",
        "--raw",
    )
    if not re.fullmatch(r"[a-fA-F0-9]{40}", token):
        raise DemoError("Gitea CLI did not return a raw access token")
    credentials = {"username": LOGIN, "token": token}
    # Publish a complete 0600 file without overwriting an existing credential.
    with tempfile.NamedTemporaryFile(
        mode="w", dir=path.parent, prefix=".gitea-handoff-", suffix=".json",
    ) as staged:
        os.fchmod(staged.fileno(), 0o600)
        json.dump(credentials, staged)
        staged.flush()
        os.link(staged.name, path)
    verify_login(credentials)


def request(
    token: str, method: str, path: str, payload: dict[str, Any] | None = None,
    *, allow_missing: bool = False,
) -> dict[str, Any] | None:
    # A fixed connection has no proxy, redirect handler, or remote host option.
    connection = http.client.HTTPConnection("127.0.0.1", 3000, timeout=15)
    try:
        connection.request(
            method, "/api/v1" + path,
            body=json.dumps(payload) if payload is not None else None,
            headers={"Authorization": f"token {token}",
                     "Content-Type": "application/json"},
        )
        response = connection.getresponse()
        if allow_missing and response.status == 404:
            return None
        if response.status != (201 if method == "POST" else 200):
            raise DemoError(
                f"Gitea {method} {path} returned HTTP {response.status}"
            )
        try:
            data = json.load(response)
        except ValueError:
            message = f"Gitea {method} {path} returned invalid JSON"
            raise DemoError(message) from None
        if not isinstance(data, dict):
            raise DemoError(f"Gitea {method} {path} returned invalid data")
        return data
    except (OSError, http.client.HTTPException):
        raise DemoError(
            f"Gitea {method} {path} failed to reach the local HTTP service"
        ) from None
    finally:
        connection.close()


def verify_login(credentials: dict[str, Any]) -> None:
    user = request(credentials["token"], "GET", "/user")
    if (credentials["username"] != LOGIN or not user
            or user.get("login") != LOGIN):
        raise DemoError("Gitea credentials do not identify the demo operator")


def prepare_repository(token: str, name: str) -> None:
    path = f"/repos/{LOGIN}/{name}"
    repo = request(token, "GET", path, allow_missing=True)
    if repo is None:
        repo = request(token, "POST", "/user/repos", {
            "name": name, "auto_init": False, "default_branch": "main",
            "private": False,
        })
    if (not repo or repo.get("full_name") != f"{LOGIN}/{name}"
            or repo.get("empty") is not True):
        raise DemoError("Expected an empty Gitea demo repository; rerun")


def await_push_indexed(
    token: str, name: str, wait_seconds: float = 30,
) -> None:
    """Wait until Gitea records the push; an empty repository rejects PRs.

    Gitea clears a repository's ``empty`` flag from a queue after the push
    returns, and answers 404 to a pull request opened before that.
    """
    deadline = time.monotonic() + wait_seconds
    while True:
        repo = request(token, "GET", f"/repos/{LOGIN}/{name}")
        if repo and repo.get("empty") is False:
            return
        if time.monotonic() >= deadline:
            raise DemoError("Gitea still reports the pushed repository empty")
        time.sleep(0.5)


def open_pull(
    token: str, name: str, body: str, base: str, head: str,
) -> str:
    pull = request(token, "POST", f"/repos/{LOGIN}/{name}/pulls", {
        "base": "main", "head": "agent-work",
        "title": "Review the agent update", "body": body,
    })
    if not pull or pull["base"]["sha"] != base or pull["head"]["sha"] != head:
        raise DemoError("Gitea returned unexpected PR base or head commits")
    number = pull.get("number")
    if type(number) is not int or number < 1:
        raise DemoError("Gitea did not return a PR number")
    url = f"{ORIGIN}/{LOGIN}/{name}/pulls/{number}"
    if pull.get("html_url", url) != url:
        raise DemoError("Gitea returned an unexpected PR URL; check ROOT_URL")
    return url
