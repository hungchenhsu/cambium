"""Measure a fixed Git workload against three disposable loopback servers."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import signal
import socket
import statistics
import subprocess
import tempfile
import time
import tomllib
import urllib.request
from collections.abc import Callable, Iterator
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from types import FrameType
from typing import Any, NoReturn, TypeVar

ROOT = Path(__file__).resolve().parents[1]
# The labels keep the code name so results stay comparable (ADR-0027).
SEED_BYTES = hashlib.shake_256(b"cambium-benchmark-seed-v1").digest(65536)
WRITE_BYTES = hashlib.shake_256(b"cambium-benchmark-write-v1").digest(1024)
BRANCH = "refs/heads/trial"
T = TypeVar("T")


def environment() -> dict[str, str]:
    return {
        "PATH": os.environ["PATH"],
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_TERMINAL_PROMPT": "0",
        "NO_PROXY": "127.0.0.1",
    }


def run(cwd: Path, *args: str, env: dict[str, str] | None = None) -> bytes:
    return subprocess.run(
        args, cwd=cwd, env=environment() | (env or {}), capture_output=True,
        check=True, timeout=60,
    ).stdout


def require(condition: bool, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


@contextmanager
def service(
    cwd: Path, *args: str, env: dict[str, str] | None = None,
) -> Iterator[subprocess.Popen[bytes]]:
    process = subprocess.Popen(
        args, cwd=cwd, env=environment() | (env or {}),
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        yield process
    finally:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def ports(count: int) -> list[int]:
    with ExitStack() as stack:
        sockets = [stack.enter_context(socket.socket()) for _ in range(count)]
        for listener in sockets:
            listener.bind(("127.0.0.1", 0))
        return [listener.getsockname()[1] for listener in sockets]


def ready(process: subprocess.Popen[bytes], port: int) -> None:
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        require(process.poll() is None, "server exited during startup")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError("server did not listen within 20 seconds")


def start_enroute(
    stack: ExitStack, root: Path, binary: str, endpoints: list[int],
    hook: str = "", key: str = "",
) -> None:
    root.mkdir()
    grpc, git, internal = endpoints
    config = root / "enroute.toml"
    contents = (
        '[bucket]\nuri = "${BENCH_BUCKET}"\n'
        '[node]\ndata_dir = "${BENCH_NODE}"\ncpu_threads = 2\n'
        f'internal_listen = "127.0.0.1:{internal}"\n[listen]\n'
        f'api = "127.0.0.1:{grpc}"\ngit = "127.0.0.1:{git}"\n'
        '[git]\ncreate_on_push = false\n'
    )
    variables = {
        "BENCH_BUCKET": (root / "objects").as_uri(),
        "BENCH_NODE": str(root / "node"),
    }
    if hook:
        contents += (
            '[hooks]\nenabled = ["authorize","visible_refs","pre_receive","post_receive"]\n'
            f'endpoint_url = "{hook}"\n'
            'signing_key = "${BENCH_SIGNING_KEY}"\n'
        )
        variables["BENCH_SIGNING_KEY"] = key
    config.write_text(contents)
    process = stack.enter_context(
        service(root, binary, "--config", config.as_uri(), "serve", env=variables)
    )
    ready(process, grpc)
    if not hook:
        run(root, binary, "repo", "list", "--api", f"http://127.0.0.1:{grpc}", "--json")


@dataclass
class Api:
    base: str
    token: str = field(repr=False)

    def operation(self, operation: str, **body: Any) -> dict[str, Any]:
        request = urllib.request.Request(
            f"{self.base}/v1/operations/{operation}", data=json.dumps(body).encode(),
            headers={"Authorization": f"Bearer {self.token}",
                     "Content-Type": "application/json"},
        )
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(request, timeout=30) as response:
            return json.load(response)


def setup(
    stack: ExitStack, root: Path, ellinden: str, enroute: str,
) -> tuple[Api, str, str, str]:
    api, hooks, *others = ports(9)
    signed, standalone, daemon = others[:3], others[3:6], others[6]
    private = root / "private"
    command = [ellinden, "--data-dir", str(private)]
    run(root, *command, "init")
    endpoint = f"http://127.0.0.1:{hooks}/api/enroute/hooks"
    signed_git = f"http://127.0.0.1:{signed[1]}/"
    (private / "ellinden.toml").write_text(
        f'api_listen = "127.0.0.1:{api}"\nhooks_listen = "127.0.0.1:{hooks}"\n'
        f'hook_endpoint = "{endpoint}"\n'
        f'backend_endpoint = "http://127.0.0.1:{signed[0]}"\n'
        f'backend_git_url = "{signed_git}"\npublic_git_url = "{signed_git}"\n'
    )
    principal = json.loads(run(
        root, *command, "--json", "admin", "bootstrap",
        "--tenant-slug", "bench", "--human-name", "Benchmark",
    ))
    start_enroute(stack, root / "signed", enroute, signed, endpoint,
                  (private / "hook-signing.pem").read_text())
    public = stack.enter_context(service(root, *command, "serve"))
    ready(public, api)
    start_enroute(stack, root / "standalone", enroute, standalone)
    stock = root / "stock"
    stock.mkdir()
    gitd = stack.enter_context(service(
        root, "git", "daemon", "--listen=127.0.0.1", f"--port={daemon}",
        f"--base-path={stock}", "--export-all", "--enable=receive-pack", str(stock),
    ))
    ready(gitd, daemon)
    return (Api(f"http://127.0.0.1:{api}", principal["token"]),
            f"http://127.0.0.1:{standalone[0]}", f"http://127.0.0.1:{standalone[1]}",
            f"git://127.0.0.1:{daemon}")


def fixture(root: Path) -> tuple[Path, str, str]:
    source = root / "source"
    run(root, "git", "init", "-q", "-b", "main", str(source))
    ids = []
    for name, content in [("seed", SEED_BYTES), ("write", WRITE_BYTES)]:
        (source / name).write_bytes(content)
        run(source, "git", "add", name)
        date = "2000-01-01T00:00:00+00:00"
        run(source, "git", "-c", "user.name=Benchmark",
            "-c", "user.email=bench@example.invalid", "commit", "-qm", name,
            env={"GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date})
        ids.append(run(source, "git", "rev-parse", "HEAD").decode().strip())
    return source, ids[0], ids[1]


def timed(operation: Callable[[], T]) -> tuple[T, float]:
    start = time.perf_counter_ns()
    value = operation()
    return value, (time.perf_counter_ns() - start) / 1_000_000


def sample(
    root: Path, source: Path, seed: str, tip: str, kind: str, name: str,
    api: Api, enroute: str, grpc: str, direct: str, stock: str,
) -> dict[str, float]:
    git_env: dict[str, str] = {}
    repository = ""
    if kind == "ellinden":
        created = api.operation("create_repository", name=name, idempotency_key=name)
        repository, url = created["repository_id"], created["git_url"]
        git_env = {"GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "http.extraHeader",
                   "GIT_CONFIG_VALUE_0": f"Authorization: Bearer {api.token}"}
    elif kind == "enroute":
        run(root, enroute, "repo", "create", name, "--api", grpc, "--json")
        url = f"{direct}/{name}.git"
    else:
        run(root, "git", "init", "--bare", "-q", "-b", "main",
            str(root / "stock" / f"{name}.git"))
        url = f"{stock}/{name}.git"

    def git(*args: str) -> bytes:
        return run(source, "git", *args, env=git_env)

    git("push", url, f"{seed}:refs/heads/main")
    if kind == "ellinden":
        branch, branch_ms = timed(lambda: api.operation(
            "create_ephemeral_branch", repository_id=repository, name="trial",
            start_commit=seed, ttl_seconds=600, idempotency_key=f"{name}-branch",
        ))
        status = api.operation("get_branch", repository_id=repository,
                               branch_id=branch["branch_id"])
        require(status["state"] == "active" and bool(status["expires_at"]),
                "ephemeral branch is not active with a deadline")
    else:
        _, branch_ms = timed(lambda: git("push", url, f"{seed}:{BRANCH}"))
    require(git("ls-remote", url, BRANCH).split() == [seed.encode(), BRANCH.encode()],
            "created branch tip differs from seed")
    _, write_ms = timed(lambda: git("push", url, f"{tip}:refs/heads/main"))
    clone = root / f"clone-{kind}-{name}"
    _, clone_ms = timed(lambda: git("clone", "--no-checkout", url, str(clone)))
    verify_clone(clone, tip, seed)
    return {"branch_ms": branch_ms, "write_ms": write_ms, "clone_ms": clone_ms}


def verify_clone(clone: Path, tip: str, seed: str) -> None:
    for ref, expected in [("HEAD", tip), ("refs/remotes/origin/main", tip),
                          ("refs/remotes/origin/trial", seed)]:
        require(run(clone, "git", "rev-parse", ref).decode().strip() == expected,
                f"clone has the wrong {ref}")
    for name, expected_bytes in [("seed", SEED_BYTES), ("write", WRITE_BYTES)]:
        require(run(clone, "git", "show", f"HEAD:{name}") == expected_bytes,
                "clone has incorrect file contents")


def terminate(signum: int, _frame: FrameType | None) -> NoReturn:
    raise SystemExit(128 + signum)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--trusted-local-host", action="store_true", required=True,
        help="confirm all processes on this host or isolated VM are trusted",
    )
    parser.add_argument("--runs", type=int, default=9)
    parser.add_argument("--ellinden", type=Path, default=ROOT / "target/debug/ellinden")
    parser.add_argument("--enroute", type=Path,
                        default=ROOT / "target/enroute/target/debug/enroute")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    ellinden, enroute = str(args.ellinden.resolve()), str(args.enroute.resolve())
    kinds = ["ellinden", "enroute", "stock"]
    rows = []
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        root = Path(directory).resolve()
        api, grpc, direct, stock = setup(stack, root, ellinden, enroute)
        source, seed, tip = fixture(root)
        for i in range(args.runs + 1):
            offset = i % len(kinds)
            order = kinds[offset:] + kinds[:offset]
            for kind in order:
                result = sample(root, source, seed, tip, kind, f"trial-{i}",
                                api, enroute, grpc, direct, stock)
                if i:
                    rows.append({"run": i, "server": kind, **result})
    medians = {}
    for kind in kinds:
        samples = [row for row in rows if row["server"] == kind]
        medians[kind] = {
            key: statistics.median(row[key] for row in samples)
            for key in ("branch_ms", "write_ms", "clone_ms")
        }
    binaries = {}
    for label, path in [("ellinden", ellinden), ("enroute", enroute)]:
        with Path(path).open("rb") as artifact:
            binaries[label] = hashlib.file_digest(artifact, "sha256").hexdigest()
    manifest = tomllib.loads((ROOT / "vendor/enroute/manifest.toml").read_text())
    print(json.dumps({
        "date_utc": datetime.now(UTC).isoformat(),
        "machine": f"{platform.system()} {platform.release()} {platform.machine()}",
        "logical_cpus": os.cpu_count(),
        "ellinden_commit": run(ROOT, "git", "rev-parse", "HEAD").decode().strip(),
        "source_dirty": bool(run(ROOT, "git", "status", "--porcelain")),
        "enroute_revision": manifest["upstream_commit"],
        "enroute_patch_sha256": manifest["patch_sha256"],
        "binary_sha256": binaries,
        "git": run(ROOT, "git", "--version").decode().strip(),
        "runs_per_server": args.runs, "warmups_per_server": 1,
        "seed_commit": seed, "write_commit": tip, "median_ms": medians, "samples": rows,
    }, indent=2))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    main()
