"""Tests for git_guard.py. Run: python3 -I plugins/git-guards/tests/test_git_guard.py

Goal: both gates (fork-pr, pre-push) have a case that fails when the gate breaks, and
the 3-denial counter escalates and resets. Method: in-process calls into a loaded copy
of the script, with every git/gh subprocess faked so no real repository is touched.
"""

from __future__ import annotations

import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import ModuleType
from typing import cast
from unittest import mock

HERE = Path(__file__).resolve().parent
SCRIPTS = HERE.parent / "scripts"
GUARD = Path(os.environ.get("GIT_GUARD_PATH", str(SCRIPTS / "git_guard.py")))

Record = dict[str, object]


def load_guard() -> ModuleType:
    loader = importlib.machinery.SourceFileLoader("git_guard_under_test", str(GUARD))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None, GUARD
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    loader.exec_module(module)
    return module


class GitGuard(unittest.TestCase):
    """A faked git/gh environment: subprocesses are answered from a table."""

    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.repo = Path(self.temp.name) / "repo"
        self.repo.mkdir()
        self.guard = load_guard()
        self.run_log: list[list[str]] = []
        self.answers: dict[str, tuple[int, str]] = {}
        self.session = "imagine-a-session-id"
        self.clear_denials()

    def tearDown(self) -> None:
        self.temp.cleanup()

    def clear_denials(self) -> None:
        path = self.guard.denial_path(self.session)
        path.parent.mkdir(parents=True, exist_ok=True)
        if path.exists():
            path.unlink()

    def answer(self, prefix: tuple[str, ...], status: int, out: str) -> None:
        self.answers[" ".join(prefix)] = (status, out)

    def fake_run(self, command: list[str], _cwd: str) -> tuple[int, str]:
        """The one place this suite fakes the world; every subprocess lands here."""
        self.run_log.append(command)
        for key, answer in self.answers.items():
            if tuple(command) == tuple(key.split()):
                return answer
        return 1, ""  # an unanswered command fails closed, like a missing binary

    def check(self, command: str) -> tuple[int, str]:
        setattr(self.guard, "run", self.fake_run)  # noqa: B010 -- a ModuleType
        # attribute visible only at runtime; plain access fails type check
        try:
            self.guard.check_fork_pr(self.session, command, str(self.repo))
            self.guard.check_pre_push(self.session, command, str(self.repo))
            return 0, ""
        except self.guard.Refusal as refusal:
            return 2, str(refusal)

    def subcommands(self) -> set[str]:
        """Every git/gh word sequence the check actually ran."""
        return {" ".join(command) for command in self.run_log}

    # 1. a plain bash command neither gate touches, and not one subprocess spawns

    def test_other_commands_exit_without_subprocesses(self) -> None:
        status, stderr = self.check("ls -la && cargo build --release")
        self.assertEqual((status, stderr), (0, ""))
        status, _ = self.check("grep -rn 'gh pr' README.md")
        self.assertEqual(status, 0)
        self.assertEqual(self.run_log, [])

    # 2-5. fork-pr: one remote allows, two refuse, --repo and GH_FORK_OK pass

    def git_remote(self, remotes: list[str]) -> None:
        self.answer(("git", "-C", str(self.repo), "remote"), 0, "\n".join(remotes) + "\n")

    def test_gh_pr_in_one_remote_repo_allowed(self) -> None:
        self.git_remote(["origin"])
        status, stderr = self.check("gh pr view 111")
        self.assertEqual((status, stderr), (0, ""))

    def test_gh_pr_in_two_remote_repo_without_default_refused(self) -> None:
        self.git_remote(["origin", "fork"])
        status, stderr = self.check("gh pr view 111")
        self.assertEqual(status, 2)
        self.assertIn("no gh default repo is set", stderr)
        self.assertIn("gh repo set-default", stderr)

    def test_gh_pr_with_repo_flag_allowed(self) -> None:
        self.git_remote(["origin", "fork"])
        status, _ = self.check("gh pr checks 111 --repo upstream/kit")
        self.assertEqual(status, 0)

    def test_gh_pr_with_fork_ok_allowed(self) -> None:
        self.git_remote(["origin", "fork"])
        status, stderr = self.check("GH_FORK_OK=1 gh pr view 111")
        self.assertEqual((status, stderr), (0, ""))

    # 6-9. pre-push: main passes, upstreamed passes, first push needs the stamp,
    #      --no-verify needs REVIEW_DONE=1

    def git_head(self, head: str = "abc123def4567890") -> None:
        self.answer(("git", "-C", str(self.repo), "rev-parse", "HEAD"), 0, head + "\n")
        self.answer(
            ("git", "-C", str(self.repo), "rev-parse", "--abbrev-ref", "HEAD"), 0, "topic\n"
        )
        self.answer(
            ("git", "-C", str(self.repo), "rev-parse", "--git-dir"),
            0,
            str(self.repo / ".git") + "\n",
        )
        self.answer(
            (
                "git",
                "-C",
                str(self.repo),
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "topic@{upstream}",
            ),
            1,
            "",
        )

    def git_stamp(self, head: str) -> None:
        stamp = self.repo / ".git" / "review-stamp"
        stamp.parent.mkdir(exist_ok=True)
        stamp.write_text(head)

    def test_push_to_main_allowed(self) -> None:
        status, stderr = self.check("git push origin main")
        self.assertEqual((status, stderr), (0, ""))

    def test_push_of_upstreamed_branch_allowed(self) -> None:
        self.git_head()
        self.answer(
            (
                "git",
                "-C",
                str(self.repo),
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "topic@{upstream}",
            ),
            0,
            "origin/topic\n",
        )
        status, stderr = self.check("git push origin topic")
        self.assertEqual((status, stderr), (0, ""))

    def test_first_push_refused_without_stamp_allowed_with_it_refused_on_new_head(self) -> None:
        self.git_head()
        status, stderr = self.check("git push origin topic")
        self.assertEqual(status, 2)
        self.assertIn("no review stamp for HEAD (abc123de)", stderr)
        self.git_stamp("abc123def4567890")
        status, stderr = self.check("git push origin topic")
        self.assertEqual((status, stderr), (0, ""), stderr)
        # a commit after the review voids the stamp: back to refused
        self.git_head("ffffffffffffffff")
        self.git_stamp("abc123def4567890")
        status, stderr = self.check("git push origin topic")
        self.assertEqual(status, 2)
        self.assertIn("no review stamp for HEAD (ffffffff)", stderr)

    def test_no_verify_push_refused_until_review_done(self) -> None:
        status, stderr = self.check("git push --no-verify origin topic")
        self.assertEqual(status, 2)
        self.assertIn("skips review and repo hooks", stderr)
        status, stderr = self.check("REVIEW_DONE=1 git push --no-verify origin topic")
        self.assertEqual((status, stderr), (0, ""))

    def test_dry_run_push_allowed_and_compound_commit_n_cannot_bypass(self) -> None:
        self.git_head()
        # -n on git push means --dry-run (not --no-verify) and pushes nothing
        status, stderr = self.check("git push -n origin topic")
        self.assertEqual((status, stderr), (0, ""))
        status, stderr = self.check("git push --dry-run origin topic")
        self.assertEqual((status, stderr), (0, ""))
        # compound command: -n on git commit must NOT bypass the subsequent git push
        status, stderr = self.check("git commit -n -m 'wip' && git push origin topic")
        self.assertEqual(status, 2)
        self.assertIn("no review stamp for HEAD (abc123de)", stderr)
        # compound command: dry-run followed by real push must still refuse the real push
        status, stderr = self.check("git push -n origin topic && git push origin topic")
        self.assertEqual(status, 2)
        self.assertIn("no review stamp for HEAD (abc123de)", stderr)

    # 10. the 3rd consecutive denial names the bypass and resets after a pass

    def test_third_denial_escalates_and_resets_after_a_pass(self) -> None:
        self.git_remote(["origin", "fork"])
        for _ in range(2):
            status, _ = self.check("gh pr view 111")
            self.assertEqual(status, 2)
        third = self.check("gh pr view 111")
        self.assertIn("3rd consecutive denial", third[1])
        self.assertIn("GH_FORK_OK=1", third[1])
        counts = json.loads(cast(str, self.guard.denial_path(self.session).read_text()))
        self.assertEqual(counts["counts"]["fork_pr"], 3)
        # a --repo command never trips the gate, so the counter stands at 3
        status, _ = self.check("gh pr view 111 --repo up/kit")
        self.assertEqual(status, 0)
        counts = json.loads(cast(str, self.guard.denial_path(self.session).read_text()))
        self.assertEqual(counts["counts"]["fork_pr"], 3)

    def test_escalation_done_right(self) -> None:
        # the reset-on-allow behavior, directly: an allow of the gate clears its counter
        self.git_remote(["origin", "fork"])
        self.check("gh pr view 111")
        self.check("gh pr view 111")
        self.answer(("gh", "repo", "set-default", "--view"), 0, "upstream/kit\n")
        status, _ = self.check("gh pr view 111")
        self.assertEqual(status, 0)
        counts = json.loads(cast(str, self.guard.denial_path(self.session).read_text()))
        self.assertEqual(counts["counts"]["fork_pr"], 0)
        fourth = self.check("gh pr view 111")  # default check fails again
        self.assertNotIn("3rd consecutive denial", fourth[1])

    # 11. Antigravity (--harness agy) protocol: exit 0 + strict protojson, toolCall.args.Cwd

    def check_agy(
        self, payload: object, harness_flag: bool = True
    ) -> tuple[int, dict[str, object], str]:
        raw = payload if isinstance(payload, str) else json.dumps(payload)
        stdin = mock.Mock(buffer=io.BytesIO(raw.encode("utf-8")))
        stdout, stderr = io.StringIO(), io.StringIO()
        argv = ["--harness", "agy"] if harness_flag else []
        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.object(sys, "stdin", stdin))
            stack.enter_context(mock.patch.object(sys, "stdout", stdout))
            stack.enter_context(mock.patch.object(sys, "stderr", stderr))
            status = cast(int, self.guard.main(argv))
        return (
            status,
            cast("dict[str, object]", json.loads(stdout.getvalue().strip())),
            stderr.getvalue(),
        )

    def test_agy_allow_deny_and_cross_repo_cwd(self) -> None:
        seen_cwds: list[str] = []

        def fake_run(command: list[str], cwd: str) -> tuple[int, str]:
            seen_cwds.append(cwd)
            if command[:3] == ["git", "-C", "/other/repo"] and command[3:] == ["remote"]:
                return 0, "origin\nupstream\n"
            return 1, ""

        with mock.patch.object(self.guard, "run", side_effect=fake_run):
            status, out, _ = self.check_agy(
                {
                    "conversationId": self.session,
                    "cwd": "/main/workspace",
                    "workspacePaths": ["/main/workspace"],
                    "toolCall": {
                        "name": "run_command",
                        "args": {"CommandLine": "gh pr view 5", "Cwd": "/other/repo"},
                    },
                }
            )
        self.assertEqual(status, 0)
        self.assertEqual(out.get("decision"), "deny")
        self.assertIn("git-guard: refused:", str(out.get("reason")))
        self.assertIn("/other/repo", seen_cwds)

        # allow path emits empty JSON object + exit 0
        status, out, _ = self.check_agy(
            {
                "conversationId": self.session,
                "cwd": "/main/workspace",
                "toolCall": {"name": "run_command", "args": {"CommandLine": "pytest"}},
            }
        )
        self.assertEqual((status, out), (0, {}))

    def test_agy_malformed_stdin_emits_protojson_deny(self) -> None:
        status, out, _ = self.check_agy("{broken json", harness_flag=True)
        self.assertEqual(status, 0)
        self.assertEqual(out.get("decision"), "deny")
        self.assertIn("not JSON", str(out.get("reason")))


if __name__ == "__main__":
    unittest.main()
