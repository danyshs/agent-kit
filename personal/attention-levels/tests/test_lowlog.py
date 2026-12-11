"""Tests for lowlog.py. Run: python3 -I claude/hooks/test_lowlog.py

Each case runs the script as a subprocess with HOME in a temp dir and git repos made there.
LOWLOG_PATH points the suite at a mutant copy.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
LOWLOG = Path(os.environ.get("LOWLOG_PATH", str(HERE.parent / "scripts" / "lowlog.py")))
MEGABYTE = 1024 * 1024


class LowLogTest(unittest.TestCase):
    def setUp(self) -> None:
        self.home = tempfile.TemporaryDirectory()
        self.root = Path(self.home.name).resolve()
        self.repo = self.make_repo(self.root / "a" / "proj")

    def tearDown(self) -> None:
        self.home.cleanup()

    def make_repo(self, path: Path) -> Path:
        path.mkdir(parents=True)
        subprocess.run(["git", "init", "-q", str(path)], check=True, timeout=10)
        return path

    def args(self, repo_path: Path, **override: str) -> list[str]:
        values = {
            "repo": str(repo_path),
            "session": "s1",
            "ask-point": "design fork",
            "options": "A or B",
            "choice": "A",
            "reason": "simpler",
            "spec-edited": "no",
            "product-facing": "yes",
        }
        values.update({k.replace("_", "-"): v for k, v in override.items()})
        out = ["append"]
        for name, value in values.items():
            if value != "<omit>":
                out += [f"--{name}", value]
        return out

    def run_log(self, argv: list[str], path: str = "") -> subprocess.CompletedProcess[str]:
        env = dict(os.environ, HOME=str(self.root))
        if path:
            env["PATH"] = path
        return subprocess.run(
            [sys.executable, "-I", str(LOWLOG)] + argv,
            capture_output=True,
            text=True,
            env=env,
            timeout=20,
            check=False,
        )

    def logs(self) -> list[Path]:
        folder = self.root / ".claude" / "lowlog"
        return sorted(folder.glob("*.jsonl")) if folder.exists() else []

    def test_one_append_one_line(self) -> None:
        done = self.run_log(self.args(self.repo))
        self.assertEqual(done.returncode, 0, done.stderr)
        [log] = self.logs()
        self.assertTrue(log.name.startswith("proj-"))
        [line] = log.read_text(encoding="utf-8").splitlines()
        record = json.loads(line)
        self.assertEqual(record["choice"], "A")
        self.assertIs(record["product_facing"], True)
        self.assertIs(record["spec_edited"], False)

    def test_two_appends_two_lines(self) -> None:
        self.run_log(self.args(self.repo))
        self.run_log(self.args(self.repo, choice="B"))
        [log] = self.logs()
        self.assertEqual(len(log.read_text(encoding="utf-8").splitlines()), 2)

    def test_bad_fields_exit_2_and_write_nothing(self) -> None:
        cases = [
            {"reason": "<omit>"},
            {"reason": "  "},
            {"reason": "x" * 2001},
            {"spec_edited": "maybe"},
            {"repo": str(self.repo / "sub")},
        ]
        (self.repo / "sub").mkdir()
        for override in cases:
            done = self.run_log(self.args(self.repo, **override))
            self.assertEqual(done.returncode, 2, override)
            self.assertIn("usage:", done.stderr)
        self.assertEqual(self.logs(), [])

    def test_full_log_exits_3_unchanged(self) -> None:
        self.run_log(self.args(self.repo))
        [log] = self.logs()
        with log.open("a", encoding="utf-8") as handle:
            handle.write("x" * (MEGABYTE + 1))
        size = log.stat().st_size
        done = self.run_log(self.args(self.repo))
        self.assertEqual(done.returncode, 3)
        self.assertIn("delete it to clear", done.stderr)
        self.assertEqual(log.stat().st_size, size)

    def assert_failed_one_line(self, done: subprocess.CompletedProcess[str], text: str) -> None:
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertNotIn("Traceback", done.stderr)
        [line] = done.stderr.splitlines()
        self.assertTrue(line.startswith("lowlog: ") and text in line, line)

    def test_git_missing_exits_1(self) -> None:
        empty = self.root / "empty-bin"
        empty.mkdir()
        done = self.run_log(self.args(self.repo), path=str(empty))
        self.assert_failed_one_line(done, "could not run git")
        self.assertEqual(self.logs(), [])

    def test_git_timeout_exits_1(self) -> None:
        fake = self.root / "slow-bin"
        fake.mkdir()
        (fake / "git").write_text("#!/bin/sh\nexec sleep 30\n", encoding="utf-8")
        (fake / "git").chmod(0o755)
        done = self.run_log(self.args(self.repo), path=f"{fake}:/bin:/usr/bin")
        self.assert_failed_one_line(done, "timed out")
        self.assertEqual(self.logs(), [])

    def test_unwritable_log_dir_exits_1(self) -> None:
        (self.root / ".claude").write_text("not a folder", encoding="utf-8")
        done = self.run_log(self.args(self.repo))
        self.assert_failed_one_line(done, "could not write the log")

    def test_same_folder_name_two_files(self) -> None:
        other = self.make_repo(self.root / "b" / "proj")
        self.run_log(self.args(self.repo))
        self.run_log(self.args(other))
        self.assertEqual(len(self.logs()), 2)


if __name__ == "__main__":
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(LowLogTest)
    print(f"cases: {suite.countTestCases()}")
    result = unittest.TextTestRunner(verbosity=1).run(suite)
    sys.exit(0 if result.wasSuccessful() else 1)
