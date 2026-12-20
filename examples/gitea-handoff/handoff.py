"""Open a local Gitea PR from an agent's checkout-free Ellinden work."""

from __future__ import annotations

import argparse
import asyncio
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from typing import TYPE_CHECKING, Any
from uuid import uuid4

import gitea
from gitea import DemoError

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from ellinden_mcp import OperationError, call, connect, provision

if TYPE_CHECKING:
    from mcp.client.session import ClientSession

MCP = "http://127.0.0.1:8080/mcp"
WORK = "agent-work"


async def write(
    session: ClientSession, repo: str, name: str, branch: str,
    message: str, path: str, contents: str, parent: str | None,
) -> str:
    expected = ({"kind": "at", "object_id": parent} if parent
                else {"kind": "absent"})
    result = await call(session, "write_changeset", {
        "repository_id": repo, "branch": branch, "message": message,
        "expected": expected,
        "changes": [{"action": "put", "path": path, "contents": contents}],
        "provenance": {"session_id": name},
        "idempotency_key": f"{name}-{branch}-{path}",
    })
    return result["commit_id"]


async def experiment(
    session: ClientSession, repo: str, name: str, head: str,
) -> dict[str, Any]:
    branch = await call(session, "create_ephemeral_branch", {
        "repository_id": repo, "name": "scratch", "start_commit": head,
        "ttl_seconds": 10,
    })
    scratch = await write(
        session, repo, name, "scratch", "Try a discarded idea",
        "scratch.txt", "Discard this experiment.\n", head,
    )
    query = {"repository_id": repo, "revision": scratch, "path": "scratch.txt"}
    initial = await call(session, "read_file", query)
    if initial["contents"] != "Discard this experiment.\n":
        raise DemoError("Could not verify the experiment before expiry")

    loop = asyncio.get_running_loop()
    deadline = loop.time() + 90
    while loop.time() < deadline:
        branch = await call(session, "get_branch", {
            "repository_id": repo, "branch_id": branch["branch_id"],
        })
        if branch["state"] == "expired":
            status = await call(session, "get_reclamation", {
                "repository_id": repo,
            })
            compaction = status.get("compaction", {})
            if (compaction.get("stage") == "complete"
                    and status["unreclaimed_expiries"] == 0):
                break
        await asyncio.sleep(0.5)
    else:
        raise DemoError(
            "Expiry or compaction timed out; check the base Compose timings"
        )

    result = await session.call_tool("read_file", query)
    data = result.structured_content or {}
    if not result.is_error or data.get("error", {}).get("code") != "not_found":
        raise DemoError("Expected not_found for scratch after compaction")
    return {
        "branch_id": branch["branch_id"], "state": branch["state"],
        "discarded_commit": scratch, "read_after_compaction": "not_found",
        "active_generation": status["active_generation"],
        "unreclaimed_expiries": status["unreclaimed_expiries"],
        "compaction_stage": compaction["stage"],
    }


async def provenance(
    session: ClientSession, repo: str, agent: str, commits: list[str],
) -> str:
    lines = ["Ellinden provenance for the proposed commits, oldest first.", ""]
    for commit in commits:
        record = await call(session, "get_commit_provenance", {
            "repository_id": repo, "commit_id": commit,
        })
        actor = record["recorded_by"]
        if (record["commit_id"] != commit or actor["identity_id"] != agent
                or actor["kind"] != "agent"):
            raise DemoError("Provenance does not match the commit and agent")
        lines.append(
            f"- `{record['commit_id']}` written by {actor['kind']} "
            f"`{actor['identity_id']}` at {record['recorded_at']}."
        )
        if "session_id" in record["claims"]:
            claim = record["claims"]["session_id"]
            lines.append(f"  Writer-claimed session: `{claim}`.")
    return "\n".join(lines)


def git(
    directory: Path, *args: str, username: str = "", token: str = "",
) -> str:
    env = {
        "PATH": os.environ["PATH"], "HOME": str(directory), "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_ALLOW_PROTOCOL": "http", "GIT_TERMINAL_PROMPT": "0",
    }
    if token:
        helper = Path(__file__).resolve().with_name("git-askpass.sh")
        env.update({
            "GIT_ASKPASS": str(helper),
            "HANDOFF_USERNAME": username, "HANDOFF_TOKEN": token,
        })
    result = subprocess.run(
        ["git", "-c", "http.followRedirects=false", *args],
        cwd=directory, env=env, stdin=subprocess.DEVNULL,
        capture_output=True, text=True, timeout=45,
    )
    if result.returncode:
        raise DemoError(
            f"git {args[0]} failed (exit {result.returncode}). "
            "Check the local Git listeners, token lifetime and repository."
        )
    return result.stdout.strip()


def transfer(
    name: str, source: str, agent_token: str, forge_token: str,
    base: str, commits: list[str],
) -> None:
    if not re.fullmatch(
        rf"http://127\.0\.0\.1:8083/[a-z0-9-]{{1,100}}/{re.escape(name)}\.git",
        source,
    ):
        raise DemoError("Unexpected Ellinden git_url for this local repository")
    target = f"{gitea.ORIGIN}/{gitea.LOGIN}/{name}.git"
    with tempfile.TemporaryDirectory() as tmp:
        bare = Path(tmp)
        git(bare, "init", "--bare", "--template=", "--object-format=sha1", ".")
        refs = ["refs/heads/main", f"refs/heads/{WORK}"]
        git(bare, "fetch", "--no-tags", source, *(f"{r}:{r}" for r in refs),
            username="agent", token=agent_token)
        series = git(bare, "rev-list", "--reverse", f"{refs[0]}..{refs[1]}")
        actual_base = git(bare, "rev-parse", refs[0])
        if actual_base != base or series.splitlines() != commits:
            raise DemoError("Fetched refs do not match the MCP commit list")
        # Establish the empty forge repo's default branch before its topic.
        for ref in refs:
            git(bare, "push", target, f"{ref}:{ref}",
                username=gitea.LOGIN, token=forge_token)


async def run() -> dict[str, Any]:
    credentials = gitea.private_json(gitea.CREDENTIAL)
    gitea.verify_login(credentials)
    forge_token = credentials["token"]
    bootstrap = gitea.private_json(gitea.ROOT / ".ellinden-bootstrap.json")
    name = f"handoff-{uuid4().hex[:16]}"
    async with connect(MCP, bootstrap["token"]) as operator:
        repository, agent, token = await provision(
            operator, bootstrap["identity_id"], name,
        )
    repo = repository["repository_id"]
    async with connect(MCP, token) as session:
        base = await write(session, repo, name, "main", "Seed the review base",
                           "README.md", "# Review example\n", None)
        work = await call(session, "create_ephemeral_branch", {
            "repository_id": repo, "name": WORK, "start_commit": base,
            "ttl_seconds": 300,
        })
        first = await write(session, repo, name, WORK, "Add a greeting",
                            "hello.txt", "Hello from the agent.\n", base)
        head = await write(
            session, repo, name, WORK, "Document the greeting",
            "README.md", "# Review example\n\nSee hello.txt.\n", first,
        )
        await call(session, "promote_branch", {
            "repository_id": repo, "branch_id": work["branch_id"],
        })
        commits = [first, head]
        evidence = await experiment(session, repo, name, head)
        body = await provenance(session, repo, agent, commits)
    gitea.prepare_repository(forge_token, name)
    transfer(name, repository["git_url"], token, forge_token, base, commits)
    gitea.await_push_indexed(forge_token, name)
    url = gitea.open_pull(forge_token, name, body, base, head)
    return {
        "pr_url": url, "repository_id": repo, "agent_identity_id": agent,
        "base_commit": base, "commits": commits, "reclamation": evidence,
    }


def diagnostic(exc: Exception) -> str:
    if isinstance(exc, (DemoError, OperationError, FileNotFoundError)):
        return str(exc)
    if isinstance(exc, ExceptionGroup):
        # The MCP session's task group can wrap an operation error on exit.
        return diagnostic(exc.exceptions[0])
    if isinstance(exc, ModuleNotFoundError):
        return "Run with the quickstart venv and examples/requirements.txt"
    return (
        f"Handoff failed ({type(exc).__name__}). Check the local services, "
        "credential files and installed versions in the walkthrough."
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["init-gitea", "run"])
    args = parser.parse_args()
    try:
        if args.command == "init-gitea":
            gitea.initialize()
            print("Gitea credentials ready in .gitea-handoff.json")
        else:
            print(json.dumps(asyncio.run(run()), indent=2))
    except Exception as exc:
        # SDK/CLI/HTTP exceptions may contain credential-bearing response data.
        raise SystemExit(diagnostic(exc)) from None


if __name__ == "__main__":
    main()
