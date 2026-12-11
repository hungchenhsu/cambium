"""Exercise clone verification without running the network benchmark."""

import tempfile
import unittest
from pathlib import Path

from scripts.benchmark_backends import fixture, run, verify_clone


class CloneVerificationTests(unittest.TestCase):
    def test_detached_head_does_not_hide_a_stale_main(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            source, seed, tip = fixture(Path(directory))
            run(source, "git", "checkout", "--detach", "-q", tip)
            run(source, "git", "update-ref", "refs/remotes/origin/main", seed)
            run(source, "git", "update-ref", "refs/remotes/origin/trial", seed)
            with self.assertRaisesRegex(RuntimeError, "origin/main"):
                verify_clone(source, tip, seed)
            run(source, "git", "update-ref", "refs/remotes/origin/main", tip)
            verify_clone(source, tip, seed)
