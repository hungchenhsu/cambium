"""Follow the quickstart's connect step against a running Compose deployment.

Runs the documented command, takes the token and the git setup from what it
prints, and then does what the quickstart promises: lists the MCP tools, commits
without a checkout, clones the commit, and imports an existing repository whose
default branch is not main. Git runs in a temporary home directory, so the
caller's own configuration is neither used nor changed.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import tempfile
from typing import Any
import urllib.request
from uuid import uuid4


ROOT = Path(__file__).resolve().parents[1]
CONNECT = ["docker", "compose", "exec", "-T", "ellinden",
           "ellinden", "admin", "connect"]
API = "http://127.0.0.1:8080"


def printed(guide: str, prefix: str) -> list[str]:
    """The commands in the guide that start with a prefix."""
    return [line.strip() for line in guide.splitlines()
            if line.strip().startswith(prefix)]


def rpc(token: str, method: str, params: dict[str, Any]) -> dict[str, Any]:
    """Send one MCP request and return its result."""
    query = urllib.request.Request(
        f"{API}/mcp",
        json.dumps({"jsonrpc": "2.0", "id": 1, "method": method,
                    "params": params}).encode(),
        {"Content-Type": "application/json",
         "Authorization": f"Bearer {token}"},
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(query, timeout=30) as response:
        return json.loads(response.read())["result"]


def call(token: str, tool: str, /, **arguments: Any) -> dict[str, Any]:
    """Call one tool and fail on a structured error."""
    result = rpc(token, "tools/call", {"name": tool, "arguments": arguments})
    if result["isError"]:
        raise RuntimeError(f"{tool}: {result['structuredContent']}")
    return result["structuredContent"]


def main() -> None:
    """Exercise the documented path from nothing to a clone and an import."""
    guide = subprocess.check_output(CONNECT, cwd=ROOT, text=True)
    (export,) = printed(guide, "export ELLINDEN_TOKEN=")
    token = export.partition("=")[2]
    assert guide.count(token) == 1
    assert len(printed(guide, "claude mcp add ")) == 1
    assert len(printed(guide, "codex mcp add ")) == 1
    tools = {tool["name"] for tool in rpc(token, "tools/list", {})["tools"]}
    assert "write_changeset" in tools and "create_identity" not in tools

    name = f"connect-{uuid4().hex[:10]}"
    repository = call(token, "create_repository", name=name)
    commit = call(
        token, "write_changeset", repository_id=repository["repository_id"],
        message="Add a README",
        changes=[{"action": "put", "path": "README.md", "contents": "Hello\n"}],
    )
    imported = call(token, "create_repository", name=f"{name}-import",
                    default_branch="master")

    with tempfile.TemporaryDirectory() as home:
        environment = {
            "PATH": os.environ["PATH"], "HOME": home,
            "GIT_CONFIG_NOSYSTEM": "1", "GIT_TERMINAL_PROMPT": "0",
            "ELLINDEN_TOKEN": token,
        }

        def git(*arguments: str) -> str:
            return subprocess.check_output(
                ["git", *arguments], cwd=home, env=environment, text=True,
            ).strip()

        setup = printed(guide, "git config --global ")
        assert len(setup) == 2
        for line in setup:
            subprocess.run(["sh", "-c", line], cwd=home, env=environment,
                           check=True)
        assert token not in (Path(home) / ".gitconfig").read_text()
        git("clone", "--quiet", repository["git_url"], "clone")
        assert git("-C", "clone", "rev-parse", "HEAD") == commit["commit_id"]

        git("init", "--quiet", "--initial-branch", "master", "existing")
        for key, value in [("user.name", "Someone"),
                           ("user.email", "someone@example.com")]:
            git("-C", "existing", "config", key, value)
        git("-C", "existing", "commit", "--quiet", "--allow-empty",
            "--message", "First")
        git("-C", "existing", "tag", "v1")
        git("-C", "existing", "branch", "topic")
        git("-C", "existing", "remote", "add", "ellinden",
            imported["git_url"])
        git("-C", "existing", "push", "--quiet", "ellinden", "--all")
        git("-C", "existing", "push", "--quiet", "ellinden", "--tags")
        git("clone", "--quiet", imported["git_url"], "again")
        assert git("-C", "again", "branch", "--show-current") == "master"
        assert (git("-C", "again", "rev-parse", "HEAD", "v1", "origin/topic")
                == git("-C", "existing", "rev-parse", "master", "v1", "topic"))
    for item in (repository, imported):
        call(token, "delete_repository", repository_id=item["repository_id"])
    print("The documented connect step works")


if __name__ == "__main__":
    main()
