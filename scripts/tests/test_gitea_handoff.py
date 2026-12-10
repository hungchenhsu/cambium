"""Exercise the local handoff without Docker, sockets or the MCP SDK."""

from contextlib import asynccontextmanager
import io
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
from types import SimpleNamespace
from typing import Any, AsyncIterator
import unittest
from unittest.mock import AsyncMock, Mock, patch

ROOT = Path(__file__).resolve().parents[2]
EXAMPLE = ROOT / "examples/gitea-handoff"
sys.path.insert(0, str(EXAMPLE))

import gitea
import handoff

TOKEN = "a" * 40
AGENT = "agent-secret-fixture"
BASE, FIRST, HEAD, SCRATCH = [letter * 40 for letter in "bcde"]
NAME = "handoff-test"
REPO = f"{gitea.LOGIN}/{NAME}"
COMMITS = [FIRST, HEAD]
CONTENTS = "Discard this experiment.\n"
SPEC = json.loads((ROOT / "docs/api/openapi.json").read_text())


class Response(io.BytesIO):
    def __init__(self, status: int, data: dict[str, Any]) -> None:
        super().__init__(json.dumps(data).encode())
        self.status = status


class ForgeTests(unittest.TestCase):
    def setUp(self) -> None:
        connection = patch.object(gitea.http.client, "HTTPConnection")
        self.http = connection.start()
        self.addCleanup(connection.stop)
        self.conn = self.http.return_value

    def test_create_then_open_pr(self) -> None:
        url = f"{gitea.ORIGIN}/{REPO}/pulls/7"
        self.conn.getresponse.side_effect = [
            Response(404, {}),
            Response(201, {"full_name": REPO, "empty": True}),
            Response(201, {"number": 7, "html_url": url, "base": {"sha": BASE},
                           "head": {"sha": HEAD}}),
        ]
        gitea.prepare_repository(TOKEN, NAME)
        actual = gitea.open_pull(TOKEN, NAME, "summary", BASE, HEAD)
        self.assertEqual(actual, url)
        requests = self.conn.request.call_args_list
        self.assertEqual([r.args for r in requests], [
            ("GET", f"/api/v1/repos/{REPO}"), ("POST", "/api/v1/user/repos"),
            ("POST", f"/api/v1/repos/{REPO}/pulls"),
        ])
        self.assertEqual(json.loads(requests[1].kwargs["body"]), {
            "name": NAME, "default_branch": "main",
            "auto_init": False, "private": False,
        })
        self.assertEqual(json.loads(requests[2].kwargs["body"]), {
            "head": "agent-work", "base": "main",
            "title": "Review the agent update", "body": "summary",
        })
        for request in requests:
            body = request.kwargs["body"]
            headers = request.kwargs["headers"]
            self.assertNotIn(TOKEN, repr((request.args, body)))
            self.assertEqual(headers["Authorization"], "token " + TOKEN)
        self.http.assert_called_with("127.0.0.1", 3000, timeout=15)

    def test_existing_repo_and_http_failures(self) -> None:
        for status, empty, accepted in [
            (200, True, True), (200, False, False), (401, False, False),
            (302, False, False), (500, False, False),
        ]:
            with self.subTest(status=status, empty=empty):
                self.conn.reset_mock()
                self.conn.getresponse.return_value = Response(status, {
                    "full_name": REPO, "empty": empty, "message": TOKEN,
                })
                if accepted:
                    gitea.prepare_repository(TOKEN, NAME)
                else:
                    with self.assertRaises(gitea.DemoError) as failure:
                        gitea.prepare_repository(TOKEN, NAME)
                    self.assertNotIn(TOKEN, str(failure.exception))
                self.conn.request.assert_called_once()

    def test_unexpected_pr_tip_or_url(self) -> None:
        pairs = [(FIRST, "unused"), (HEAD, "http://elsewhere.invalid")]
        for head, url in pairs:
            self.conn.getresponse.return_value = Response(201, {
                "number": 1, "html_url": url, "base": {"sha": BASE},
                "head": {"sha": head},
            })
            with self.assertRaises(gitea.DemoError):
                gitea.open_pull(TOKEN, NAME, "body", BASE, HEAD)

    def test_pr_waits_until_the_push_is_indexed(self) -> None:
        self.conn.getresponse.side_effect = [
            Response(200, {"empty": True}), Response(200, {"empty": False}),
        ]
        with patch.object(gitea.time, "sleep") as sleep:
            gitea.await_push_indexed(TOKEN, NAME)
        sleep.assert_called_once_with(0.5)
        requests = self.conn.request.call_args_list
        self.assertEqual([r.args for r in requests],
                         [("GET", f"/api/v1/repos/{REPO}")] * 2)

        self.conn.getresponse.side_effect = None
        self.conn.getresponse.return_value = Response(200, {"empty": True})
        clock = patch.object(gitea.time, "monotonic", side_effect=[0, 30])
        with clock, patch.object(gitea.time, "sleep") as sleep:
            with self.assertRaisesRegex(gitea.DemoError, "empty"):
                gitea.await_push_indexed(TOKEN, NAME)
        sleep.assert_not_called()

    def test_remote_docker_context_cannot_provision_an_admin(self) -> None:
        remote = subprocess.CompletedProcess([], 0, "ssh://remote.invalid")
        with (
            patch.dict(os.environ, {"DOCKER_CONTEXT": "example"}),
            patch.object(subprocess, "run", return_value=remote) as run,
            self.assertRaisesRegex(gitea.DemoError, "local Docker engine"),
        ):
            gitea.local_engine()
        run.assert_called_once()
        self.assertEqual(run.call_args.args[0][:3],
                         ["docker", "context", "inspect"])

    def test_initialize_and_repeat_with_private_file(self) -> None:
        self.conn.getresponse.side_effect = [
            Response(200, {"login": gitea.LOGIN}) for _ in range(2)
        ]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / ".gitea-handoff.json"
            with (
                patch.object(gitea.subprocess, "run") as run,
                patch.dict(os.environ, {"DOCKER_CONTEXT": "",
                                        "DOCKER_HOST": "unix:///demo.sock"}),
            ):
                run.side_effect = [
                    subprocess.CompletedProcess([], 0, stdout=value)
                    for value in ("ID Username", None, TOKEN)
                ]
                gitea.initialize(path)
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
                self.assertEqual(gitea.private_json(path), {
                    "username": gitea.LOGIN, "token": TOKEN,
                })
                gitea.initialize(path)
                self.assertEqual(run.call_count, 3)
                for call in run.call_args_list:
                    self.assertEqual(call.args[0][:3],
                                     ["docker", "--host", "unix:///demo.sock"])
                    self.assertNotIn(TOKEN, repr(call.args))
                    self.assertEqual(call.kwargs["stderr"], subprocess.DEVNULL)
                create = run.call_args_list[1]
                self.assertIn("--random-password", create.args[0])
                self.assertEqual(create.kwargs["stdout"], subprocess.DEVNULL)
                path.chmod(0o644)
                with self.assertRaisesRegex(gitea.DemoError, "0600"):
                    gitea.initialize(path)


class GitTests(unittest.TestCase):
    def test_separate_git_credentials_and_clean_config(self) -> None:
        # Exercise bare init and askpass with stubbed network commands.
        real_run = subprocess.run
        seen = []
        source = f"http://127.0.0.1:8083/demo/{NAME}.git"
        target = f"{gitea.ORIGIN}/{REPO}.git"

        def intercept(cmd: list[str], **kwargs: Any) -> Any:
            cwd, env = kwargs["cwd"], kwargs["env"]
            args = cmd[3:]
            for secret in (TOKEN, AGENT):
                self.assertNotIn(secret, repr(cmd))
            self.assertNotIn("GIT_TRACE_CURL", env)
            self.assertNotIn("http_proxy", env)
            seen.append(args)
            if args[0] == "init":
                return real_run(cmd, **kwargs)
            config = (cwd / "config").read_text()
            self.assertNotRegex(config, rf"{TOKEN}|{AGENT}|extraHeader|remote")
            if args[0] in ("push", "fetch"):
                token, login = (AGENT, "agent")
                if args[0] == "push":
                    token, login = TOKEN, gitea.LOGIN
                prompts = [("Password", token), ("Username", login)]
                for prompt, expected in prompts:
                    reply = real_run(
                        [env["GIT_ASKPASS"], prompt], env=env,
                        text=True, capture_output=True, check=True,
                    )
                    self.assertEqual(reply.stdout.strip(), expected)
                self.assertNotIn(AGENT if token == TOKEN else TOKEN, repr(env))
            else:
                self.assertNotIn("HANDOFF_TOKEN", env)
            outputs = {"rev-list": f"{FIRST}\n{HEAD}\n", "rev-parse": BASE}
            output = outputs.get(args[0], "")
            return subprocess.CompletedProcess(cmd, 0, output)

        ambient = {"GIT_TRACE_CURL": "1", "http_proxy": "bad"}
        with patch.dict(os.environ, ambient):
            with patch.object(handoff.subprocess, "run", intercept):
                handoff.transfer(NAME, source, AGENT, TOKEN, BASE, COMMITS)
        refs = ["refs/heads/main:refs/heads/main",
                "refs/heads/agent-work:refs/heads/agent-work"]
        self.assertIn(["fetch", "--no-tags", source, *refs], seen)
        self.assertEqual(seen[-2:], [["push", target, ref] for ref in refs])

    def test_remote_urls_and_unverified_refs_never_reach_push(self) -> None:
        for source in ["https://forge.invalid/demo/x.git",
                       f"http://user:{TOKEN}@127.0.0.1:8083/demo/{NAME}.git"]:
            with patch.object(handoff, "git") as git:
                with self.assertRaises(gitea.DemoError) as failure:
                    handoff.transfer(NAME, source, AGENT, TOKEN, BASE, COMMITS)
                self.assertNotIn(TOKEN, str(failure.exception))
                git.assert_not_called()
        source = f"http://127.0.0.1:8083/demo/{NAME}.git"
        replies = ["", "", FIRST, BASE]
        with patch.object(handoff, "git", side_effect=replies) as git:
            with self.assertRaisesRegex(gitea.DemoError, "commit list"):
                handoff.transfer(NAME, source, AGENT, TOKEN, BASE, COMMITS)
            self.assertNotIn("push", [c.args[1] for c in git.call_args_list])

    def test_failed_git_does_not_echo_subprocess_output(self) -> None:
        reply = subprocess.CompletedProcess([], 128, TOKEN, TOKEN)
        with (
            patch.object(subprocess, "run", return_value=reply),
            self.assertRaisesRegex(gitea.DemoError, "git fetch") as failure,
        ):
            handoff.git(Path("."), "fetch", token=TOKEN)
        self.assertNotIn(TOKEN, str(failure.exception))


def result(body: dict[str, Any], error: bool = False) -> SimpleNamespace:
    return SimpleNamespace(is_error=error, structured_content=body)


class McpTests(unittest.IsolatedAsyncioTestCase):
    async def test_two_runs_and_all_mcp_request_shapes(self) -> None:
        names = []
        writes = []
        scratch_reads = 0
        identity = "idn_fixture"

        @asynccontextmanager
        async def connect(url: str, token: str) -> AsyncIterator[Mock]:
            self.assertEqual(url, "http://127.0.0.1:8080/mcp")

            async def tool(op: str, args: dict[str, Any]) -> SimpleNamespace:
                nonlocal scratch_reads
                post = SPEC["paths"][f"/v1/operations/{op}"]["post"]
                entry = post["requestBody"]
                ref = entry["content"]["application/json"]["schema"]["$ref"]
                schema = SPEC["components"]["schemas"][ref.split("/")[-1]]
                self.assertTrue(set(schema.get("required", [])) <= args.keys())
                self.assertTrue(args.keys() <= schema["properties"].keys())
                admin_ops = ("create_repository", "create_identity",
                             "mint_token")
                admin = op in admin_ops
                self.assertEqual(token, "operator" if admin else AGENT)
                if op == "create_repository":
                    names.append(args["name"])
                    return result({"repository_id": "rep_fixture",
                                   "git_url": "fixture"})
                if op == "create_identity":
                    self.assertEqual(args["kind"], "agent")
                    self.assertEqual(args["owner_id"], "human")
                    return result({"identity_id": identity})
                if op == "mint_token":
                    self.assertEqual(args, {
                        "repositories": ["rep_fixture"], "ttl_seconds": 300,
                        "scope": "repo:write", "identity_id": identity,
                    })
                    return result({"token": AGENT})
                self.assertEqual(args["repository_id"], "rep_fixture")
                if op == "write_changeset":
                    i = len(writes) % 4
                    parents = [None, BASE, FIRST, HEAD]
                    expected = {"kind": "absent"} if i == 0 else {
                        "kind": "at", "object_id": parents[i],
                    }
                    self.assertEqual(args["expected"], expected)
                    self.assertEqual(args["provenance"],
                                     {"session_id": names[-1]})
                    writes.append(args["branch"])
                    ids = [BASE, FIRST, HEAD, SCRATCH]
                    return result({"commit_id": ids[i]})
                if op == "create_ephemeral_branch":
                    start = HEAD if args["name"] == "scratch" else BASE
                    ttl = 10 if args["name"] == "scratch" else 300
                    self.assertEqual(args["ttl_seconds"], ttl)
                    self.assertEqual(args["start_commit"], start)
                    return result({"branch_id": args["name"]})
                if op == "promote_branch":
                    self.assertEqual(args["branch_id"], "agent-work")
                    return result({"state": "promoted"})
                if op == "get_branch":
                    self.assertEqual(args["branch_id"], "scratch")
                    return result({"state": "expired", "branch_id": "scratch"})
                if op == "get_reclamation":
                    return result({
                        "compaction": {"stage": "complete"},
                        "active_generation": 2, "unreclaimed_expiries": 0,
                    })
                if op == "read_file":
                    self.assertEqual(args["revision"], SCRATCH)
                    self.assertEqual(args["path"], "scratch.txt")
                    scratch_reads += 1
                    if scratch_reads % 2:
                        return result({"contents": CONTENTS})
                    return result({"error": {"code": "not_found"}}, True)
                self.assertEqual(op, "get_commit_provenance")
                self.assertIn(args["commit_id"], (FIRST, HEAD))
                return result({
                    "recorded_by": {"kind": "agent", "identity_id": identity},
                    "commit_id": args["commit_id"],
                    "recorded_at": "2026-10-01T00:00:00Z",
                    "claims": {"session_id": "session-fixture"},
                })

            yield Mock(call_tool=tool)

        with (
            patch.object(handoff, "connect", connect),
            patch.object(gitea, "private_json", side_effect=lambda path:
                         {"token": TOKEN} if path == gitea.CREDENTIAL else
                         {"token": "operator", "identity_id": "human"}),
            patch.object(gitea, "verify_login"),
            patch.object(gitea, "prepare_repository") as prepare,
            patch.object(handoff, "transfer") as transfer,
            patch.object(gitea, "await_push_indexed") as indexed,
            patch.object(gitea, "open_pull", return_value="pr") as pull,
        ):
            order = Mock()
            order.attach_mock(transfer, "transfer")
            order.attach_mock(indexed, "indexed")
            order.attach_mock(pull, "pull")
            for _ in range(2):
                output = await handoff.run()
                self.assertEqual(output["commits"], [FIRST, HEAD])
                evidence = output["reclamation"]
                self.assertEqual(evidence["discarded_commit"], SCRATCH)
                self.assertNotRegex(json.dumps(output), rf"{TOKEN}|{AGENT}")
                prepare.assert_called_with(TOKEN, names[-1])
                transfer.assert_called_with(
                    names[-1], "fixture", AGENT, TOKEN, BASE, COMMITS,
                )
                indexed.assert_called_with(TOKEN, names[-1])
                self.assertEqual(
                    [step[0] for step in order.mock_calls[-3:]],
                    ["transfer", "indexed", "pull"],
                )
                body = pull.call_args.args[2]
                self.assertIn(f"`{FIRST}` written by agent `{identity}`", body)
                self.assertLess(body.index(FIRST), body.index(HEAD))
                claim = "Writer-claimed session: `session-fixture`"
                self.assertIn(claim, body)
                self.assertNotIn(SCRATCH, body)
                self.assertNotIn("model", body)
        self.assertNotEqual(names[0], names[1])
        branches = ["main", "agent-work", "agent-work", "scratch"]
        self.assertEqual(writes, branches * 2)

    async def test_provenance_must_be_available_and_match(self) -> None:
        for record in [
            result({"error": {"code": "not_found", "message": TOKEN}}, True),
            result({"commit_id": FIRST, "recorded_by": {
                "identity_id": "other", "kind": "agent",
            }}),
        ]:
            session = Mock(call_tool=AsyncMock(return_value=record))
            errors = (handoff.OperationError, gitea.DemoError)
            with self.assertRaises(errors) as failure:
                await handoff.provenance(session, "repo", "expected", [FIRST])
            self.assertNotIn(TOKEN, str(failure.exception))

    async def test_reclamation_requires_absence_by_object_id(self) -> None:
        for final_read in [
            result({"contents": "still here"}),
            result({"error": {"code": "unauthenticated"}}, True),
        ]:
            session = Mock(call_tool=AsyncMock(side_effect=[
                result({"branch_id": "scratch"}),
                result({"commit_id": SCRATCH}),
                result({"contents": CONTENTS}),
                result({"state": "expired", "branch_id": "scratch"}),
                result({"compaction": {"stage": "complete"},
                        "active_generation": 2, "unreclaimed_expiries": 0}),
                final_read,
            ]))
            with self.assertRaisesRegex(gitea.DemoError, "not_found"):
                await handoff.experiment(session, "repo", NAME, HEAD)


class OverlayTests(unittest.TestCase):
    def test_single_loopback_port_and_isolated_service(self) -> None:
        overlay = (EXAMPLE / "compose.gitea.yaml").read_text()
        sections = overlay.partition("services:\n")[2]
        services = sections.partition("\nnetworks:")[0]
        names = re.findall(r"^  ([\w-]+):$", services, re.M)
        self.assertEqual(names, ["gitea"])
        ports = re.search(r"^    ports:\n((?:      .*\n)+)", services, re.M)
        self.assertIsNotNone(ports)
        self.assertEqual(ports[1].strip(), '- "127.0.0.1:3000:3000"')
        for setting in (
            'GITEA__service__DISABLE_REGISTRATION: "true"',
            "GITEA__database__DB_TYPE: sqlite3", "networks: [forge]",
            "cap_drop: [ALL]", 'security_opt: ["no-new-privileges:true"]',
        ):
            self.assertIn(setting, services)
        image = r"image: gitea/gitea:\d+\.\d+\.\d+-rootless@sha256:[0-9a-f]{64}\n"
        self.assertRegex(services, image)
